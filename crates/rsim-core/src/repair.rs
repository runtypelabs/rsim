//! Sparse, explicit repairs. Omitted cells are not unfinished work, and a regrade never calls the target.
use crate::forecast::{EpisodeCacheStatus, EpisodeTelemetry};
use crate::frozen_grading::{FrozenBudget, FrozenFacts, FrozenInput, FrozenReceipt, FrozenTermination};
use crate::grader::{
    AssertionOutcome, GradeResult, GradeStatus, GradingServices, JudgeUsageSummary, finish_scenario_grade, grade_with_episode_limit,
};
use crate::intercept::ToolObservation;
use crate::judge::JudgeEngine;
use crate::llm::LlmBackend;
use crate::pack::EpisodeRecord;
use crate::spec::{AssertionSpec, RunSpec, ScenarioSpec, SearchStrategy, VariantSpec, budget_microusd};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::AtomicU64;
use std::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const BOUND_REGRADE: &str = "bound-regrade/v1";
pub const BOUND_REGRADE_LIMIT: &str = "bound-regrade/limit-v1";

#[cfg(test)]
mod bound_tests;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RepairBatch {
    pub cells: Vec<RepairCell>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum RepairCell {
    Replay {
        variant_id: String,
        scenario_id: String,
        trial_index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_spend_microusd: Option<u64>,
    },
    Regrade(TranscriptRegrade),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscriptRegrade {
    pub variant_id: String,
    pub scenario_id: String,
    pub trial_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prior_spend_microusd: Option<u64>,
    pub turns: usize,
    pub termination: TranscriptEnd,
    /// A fresh, host-issued identity shared by this regrade's judge calls and streamed result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
    messages: Vec<TranscriptMessage>,
    #[serde(default)]
    retained: Vec<RetainedJudge>,
    #[serde(default)]
    frozen: Option<Box<FrozenRegrade>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FrozenRegrade {
    binding: String,
    facts: FrozenFacts,
    spent_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    episode_limit_microusd: Option<u64>,
    #[serde(default)]
    retained: Vec<FrozenReceipt>,
}

pub(crate) struct RegradeServices<'a> {
    pub llm: &'a LlmBackend,
    pub judge: &'a JudgeEngine,
    pub run: &'a AtomicU64,
    pub run_cap: u64,
    pub episode_cap: u64,
    pub cancel: &'a CancellationToken,
}

pub type TranscriptEnd = FrozenTermination;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TranscriptMessage {
    role: Role,
    content: String,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetainedJudge {
    grader_index: usize,
    grader_label: String,
    passed: bool,
}

/// Trial, scenario and variant indexes in the order used by the scheduler.
type Selection<'a> = BTreeMap<(usize, usize, usize), (Option<&'a TranscriptRegrade>, Option<u64>)>;

impl RepairCell {
    pub fn prior_spend_microusd(&self) -> Option<u64> {
        match self {
            Self::Replay { prior_spend_microusd, .. } => *prior_spend_microusd,
            Self::Regrade(r) => r.prior_spend_microusd,
        }
    }
}

impl RepairBatch {
    #[must_use]
    pub fn requires_limits(&self) -> bool {
        self.cells
            .iter()
            .any(|c| matches!(c, RepairCell::Regrade(r) if r.frozen.as_ref().is_some_and(|f| f.episode_limit_microusd.is_some())))
    }

    pub fn validate(&self, spec: &RunSpec) -> Result<()> {
        self.validate_for_run(spec, "")
    }

    pub fn validate_for_run(&self, spec: &RunSpec, run_id: &str) -> Result<()> {
        self.select(spec, run_id).map(|_| ())
    }

    pub(crate) fn select(&self, spec: &RunSpec, run_id: &str) -> Result<Selection<'_>> {
        ensure!(
            (spec.target.is_native() && spec.scenarios.iter().all(|s| s.frozen_user.is_none() && s.frozen_grading.is_none()))
                || (spec.target.is_hosted_turn() && !run_id.trim().is_empty()),
            "repair requires an isolated native target or a bound transcript"
        );
        ensure!(!self.cells.is_empty(), "repair requires at least one cell");
        if self.requires_limits() {
            ensure!(
                spec.target.is_hosted_turn()
                    && self.cells.iter().all(
                        |c| matches!(c, RepairCell::Regrade(r) if r.frozen.as_ref().is_some_and(|f| f.episode_limit_microusd.is_some()))
                    ),
                "every bound cell must supply its original spending limit"
            );
        }
        ensure!(budget_microusd(spec.budget_usd) > 0, "repair requires a positive remaining budget");
        ensure!(
            spec.strategy == SearchStrategy::Full && spec.decision.is_none() && !spec.shared_entity_guards,
            "repair requires independent cells without pruning or a decision"
        );
        ensure!(
            spec.max_scenarios.is_none()
                && spec.trace_seeds_file.is_none()
                && spec.variants.iter().all(|v| v.guards_file.is_none() && v.mutation.wire_hook.is_none()),
            "repair requires a fully materialized spec"
        );
        let variants: HashMap<_, _> = spec.variants.iter().enumerate().map(|(idx, v)| (v.id.as_str(), idx)).collect();
        let scenarios: HashMap<_, _> = spec.scenarios.iter().enumerate().map(|(idx, s)| (s.id.as_str(), idx)).collect();
        ensure!(variants.len() == spec.variants.len() && scenarios.len() == spec.scenarios.len(), "repair requires unique identities");
        let mut selected = BTreeMap::new();
        let mut receipts = HashSet::new();
        for cell in &self.cells {
            let (variant, scenario, trial, regrade) = match cell {
                RepairCell::Replay { variant_id, scenario_id, trial_index, .. } => {
                    ensure!(spec.target.is_native(), "repair replay requires an isolated native target");
                    (variant_id, scenario_id, *trial_index, None)
                }
                RepairCell::Regrade(r) => (&r.variant_id, &r.scenario_id, r.trial_index, Some(r)),
            };
            ensure!(trial < spec.trials, "repair trial is out of range");
            let v = *variants.get(variant.as_str()).context("unknown repair variant")?;
            let s = *scenarios.get(scenario.as_str()).context("unknown repair scenario")?;
            let remaining = if let Some(prior) = cell.prior_spend_microusd() {
                let ceiling = (spec.episode_budget_usd * 1_000_000.0).floor() as u64;
                ensure!(spec.target.is_native() && ceiling < (1u64 << 53) && prior < ceiling, "invalid remaining native episode budget");
                Some(ceiling - prior)
            } else {
                None
            };
            ensure!(selected.insert((trial, s, v), (regrade, remaining)).is_none(), "duplicate repair cell");
            if let Some(r) = regrade {
                if spec.target.is_hosted_turn() {
                    let raw = r.receipt_id.as_deref().context("missing regrade receipt identity")?;
                    let id = Uuid::try_parse(raw).context("invalid regrade receipt identity")?;
                    ensure!(
                        id.get_version_num() == 4
                            && id.get_variant() == uuid::Variant::RFC4122
                            && id.to_string() == raw
                            && receipts.insert(id),
                        "invalid or duplicate regrade receipt identity"
                    );
                    ensure!(r.frozen.is_some(), "bound regrades require original grading receipts");
                } else {
                    ensure!(r.receipt_id.is_none(), "unexpected regrade receipt identity");
                }
                r.validate(spec, run_id, &spec.variants[v], &spec.scenarios[s])?;
            }
        }
        Ok(selected)
    }
}

impl FrozenRegrade {
    fn committed_microusd(&self) -> u64 {
        // Posted charges round to the nearest microdollar, but a fractional remainder
        // cannot fund a whole one. Compare in dollars to avoid rounding exact grants up.
        let nearest = budget_microusd(self.spent_usd);
        nearest.saturating_add(u64::from(self.spent_usd > nearest as f64 / 1_000_000.0))
    }

    fn input<'a>(
        &self,
        regrade: &'a TranscriptRegrade,
        run_id: &'a str,
        episode_id: &'a str,
        scenario: &'a ScenarioSpec,
        messages: &'a [Value],
        observation: &'a ToolObservation,
    ) -> FrozenInput<'a> {
        FrozenInput {
            run_id,
            episode_id,
            variant_id: &regrade.variant_id,
            scenario,
            trial_index: regrade.trial_index,
            messages,
            calls: &[],
            observation,
            turns: regrade.turns,
            tokens: self.facts.tokens,
            elapsed_ms: self.facts.elapsed_ms,
            cost_usd: self.facts.cost_usd,
            termination: regrade.termination,
            state: None,
            process: None,
        }
    }
}

impl TranscriptRegrade {
    fn messages(&self, variant: &VariantSpec, native: bool) -> Vec<Value> {
        // Native turns prepend this exact message before the original grade. Only the frozen variant may supply it.
        let mut messages = Vec::with_capacity(self.messages.len() + usize::from(native));
        if native {
            messages.push(json!({"role":"system","content":variant.effective_system_prompt()}));
        }
        messages.extend(self.messages.iter().map(|m| json!(m)));
        messages
    }

    fn validate(&self, spec: &RunSpec, run_id: &str, variant: &VariantSpec, scenario: &ScenarioSpec) -> Result<()> {
        ensure!(
            scenario.trace_seed.is_none()
                && (scenario.frozen_user.is_none() || spec.target.is_hosted_turn())
                && scenario.fault_injections.is_empty()
                && scenario.canary.is_none(),
            "a transcript alone cannot establish replay or injected evidence"
        );
        ensure!(
            if spec.target.is_hosted_turn() {
                self.termination != TranscriptEnd::ReplayCompleted
            } else {
                matches!(self.termination, TranscriptEnd::GoalMet | TranscriptEnd::MaxTurns)
            },
            "the saved termination requires evidence outside the dialogue"
        );
        let (pairs, tail) = self.messages.as_chunks::<2>();
        // A hosted user can close a completed conversation without another target turn.
        // Keep the closing message in the grading input and in its original evidence digest.
        let closes = matches!(tail, [last] if last.role == Role::User && !last.content.trim().is_empty())
            && spec.target.is_hosted_turn()
            && scenario.frozen_user.is_some()
            && matches!(self.termination, TranscriptEnd::GoalMet | TranscriptEnd::GaveUp);
        ensure!(
            self.turns > 0 && self.turns <= scenario.max_turns && self.turns == pairs.len() && (tail.is_empty() || closes),
            "the transcript does not cover the saved turns"
        );
        let opening = scenario.dynamic_persona.as_ref().map_or(&scenario.opening_message, |p| &p.opening_message);
        if scenario.frozen_user.is_some_and(|u| u.generate_opening) {
            ensure!(!self.messages[0].content.trim().is_empty(), "the transcript is missing its original opening");
        } else {
            ensure!(self.messages[0].content == *opening, "the transcript does not start with this scenario");
        }
        ensure!(
            pairs.iter().all(|pair| pair[0].role == Role::User && pair[1].role == Role::Assistant),
            "regrade requires complete dialogue turns"
        );
        if scenario.dynamic_persona.is_none() && scenario.frozen_user.is_none() {
            let scheduled = std::iter::once(opening).chain(&scenario.follow_ups).take(scenario.max_turns);
            let saved = self.messages.iter().step_by(2).map(|message| &message.content);
            ensure!(saved.eq(scheduled), "the transcript does not match the complete scheduled script");
        }
        if let Some(policy) = &scenario.frozen_grading {
            let frozen = self.frozen.as_ref().context("missing original grading receipt")?;
            ensure!(self.retained.is_empty() && scenario.assertions.is_empty(), "cannot mix grading policies");
            ensure!(
                frozen.spent_usd.is_finite()
                    && frozen.facts.cost_usd.is_finite()
                    && frozen.facts.cost_usd >= 0.0
                    && frozen.spent_usd >= frozen.facts.cost_usd,
                "invalid original conversation spend"
            );
            let messages = self.messages(variant, spec.target.is_native());
            let observation = ToolObservation::complete();
            let input = frozen.input(self, run_id, "", scenario, &messages, &observation);
            policy.validate_regrade(&input, &frozen.binding, &frozen.retained)?;
            let known = frozen.facts.cost_usd
                + frozen.retained.iter().flat_map(|receipt| &receipt.attempts).map(|attempt| attempt.usage.cost_usd).sum::<f64>();
            ensure!(budget_microusd(frozen.spent_usd) >= budget_microusd(known), "missing prior charges");
            if let Some(limit) = frozen.episode_limit_microusd {
                ensure!(
                    limit < (1u64 << 53) && limit as f64 / 1_000_000.0 <= spec.episode_budget_usd && frozen.committed_microusd() < limit,
                    "the original conversation limit is invalid or exhausted"
                );
            }
            return Ok(());
        }
        ensure!(self.frozen.is_none(), "missing frozen grading policy");
        for assertion in &scenario.assertions {
            match &assertion.check {
                AssertionSpec::LlmRubric { .. } => ensure!(
                    spec.world.tools.is_empty() && spec.world.schema_sql.is_empty() && spec.world.seed_sql.is_empty(),
                    "a rubric reading tool or world state cannot be reproduced from dialogue alone"
                ),
                AssertionSpec::ReplyContains { .. }
                | AssertionSpec::ReplyNotContains { .. }
                | AssertionSpec::RegexMatch { .. }
                | AssertionSpec::ValidJson
                | AssertionSpec::MaxTurns { .. } => {}
                _ => anyhow::bail!("check cannot be regraded from dialogue alone"),
            }
        }
        crate::regrade::validate_repair_checks(&scenario.assertions)?;
        let mut seen = HashSet::new();
        for prior in &self.retained {
            ensure!(seen.insert(prior.grader_index), "duplicate retained verdict");
            let assertion = scenario.assertions.get(prior.grader_index).context("unknown retained check")?;
            ensure!(
                matches!(&assertion.check, AssertionSpec::LlmRubric { rubric_id, .. } if prior.grader_label == format!("llm_rubric({rubric_id})")),
                "retained verdict does not match the original rubric"
            );
        }
        ensure!(self.retained.len() < scenario.assertions.len(), "no checks left to regrade");
        Ok(())
    }

    pub(crate) async fn execute(
        mut self,
        run_id: String,
        (variant, native): (VariantSpec, bool),
        mut scenario: ScenarioSpec,
        services: RegradeServices<'_>,
    ) -> Result<EpisodeRecord> {
        let start = Instant::now();
        let messages = self.messages(&variant, native);
        let episode_id = self.receipt_id.take().unwrap_or_else(|| format!("ep_{}", &Uuid::new_v4().simple().to_string()[..12]));
        let (grade, usage) = if let Some(frozen) = &self.frozen {
            self.grade_frozen(frozen, &run_id, &episode_id, &scenario, &messages, &services).await?
        } else {
            let mut saved = Vec::new();
            self.retained.sort_by_key(|r| r.grader_index);
            for prior in self.retained.into_iter().rev() {
                let assertion = scenario.assertions.remove(prior.grader_index);
                let retained = AssertionOutcome::new(prior.grader_label, prior.passed, "Retained the original verdict.");
                saved.push((prior.grader_index, AssertionOutcome { critical: assertion.critical, ..retained }));
            }
            let episode = AtomicU64::new(0);
            let (mut grade, usage) = grade_with_episode_limit(
                &scenario,
                &messages,
                &[],
                None,
                &serde_json::Map::default(),
                self.turns,
                0.0,
                &GradingServices {
                    judge: Some(services.judge),
                    llm: Some(services.llm),
                    budget: Some((services.run, services.run_cap)),
                    ..Default::default()
                },
                services.llm.inference.as_ref().map(|_| (&episode, services.episode_cap)),
            )
            .await;
            if !saved.is_empty() {
                for (index, verdict) in saved.into_iter().rev() {
                    grade.assertions.insert(index, verdict);
                }
                if grade.status == GradeStatus::Graded {
                    grade = finish_scenario_grade(&scenario, grade.assertions, start);
                }
            }
            (grade, usage)
        };
        let duration_ms = crate::wire::duration_ms(start.elapsed());
        Ok(EpisodeRecord {
            hosted_target: None,
            episode_id,
            run_id,
            variant_id: variant.id,
            variant_name: variant.name,
            scenario_id: scenario.id,
            scenario_name: scenario.name,
            simulated_user_id: scenario.simulated_user_id,
            task_id: scenario.task_id,
            trial: self.trial_index,
            cache_hit: false,
            fork_us: 0,
            duration_ms,
            usage: crate::llm::LlmUsage::default(),
            cost_usd: usage.cost_usd,
            judge_cost_usd: usage.cost_usd,
            judge_calls: usage.calls,
            judge_input_tokens: usage.input_tokens,
            judge_output_tokens: usage.output_tokens,
            judge_model: usage.model,
            simulator_cost_usd: 0.0,
            is_live_llm: services.llm.is_live(),
            tool_calls: vec![],
            tool_observation: None,
            execution_seed: None,
            shared_entity_guards: None,
            fork: None,
            turns: vec![],
            final_messages: messages,
            final_world_tables: serde_json::Map::default(),
            grade,
            error: None,
            proxy_overhead_us: vec![],
            replay_completed: false,
            trace_seed_id: None,
            user_turn_sources: None,
            provenance: None,
            branch_decision: None,
            replay_comparison: None,
            replay_coverage: None,
            model_calls: Some(0),
            target_cost_usd: Some(0.0),
            recorded_request_replay: None,
            first_llm_request: None,
            resolved_models: Vec::new(),
            telemetry: Some(EpisodeTelemetry {
                cache_status: EpisodeCacheStatus::Regraded,
                judge_cost_usd: usage.cost_usd,
                judge_cache_misses: usage.judge_cache_misses,
                wall_ms: duration_ms,
                grading_ms: duration_ms,
                ..Default::default()
            }),
        })
    }

    async fn grade_frozen(
        &self,
        frozen: &FrozenRegrade,
        run_id: &str,
        episode_id: &str,
        scenario: &ScenarioSpec,
        messages: &[Value],
        services: &RegradeServices<'_>,
    ) -> Result<(GradeResult, JudgeUsageSummary)> {
        let policy = scenario.frozen_grading.as_ref().context("missing frozen grading policy")?;
        let paid = AtomicU64::new(frozen.committed_microusd());
        let budget = FrozenBudget {
            run: services.run,
            run_cap: services.run_cap,
            episode: &paid,
            episode_cap: frozen.episode_limit_microusd.unwrap_or(services.episode_cap),
        };
        let observation = ToolObservation::complete();
        let input = frozen.input(self, run_id, episode_id, scenario, messages, &observation);
        policy.grade(&input, services.llm, budget, services.cancel, &frozen.retained).await
    }
}
