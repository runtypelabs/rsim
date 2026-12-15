//! Capture terminal report inputs while the full episode is available.
//! A compact stream passes ownership of the record to its consumer.
use super::{RunEvent, RunObserver};
use crate::comparison::{CarriedEpisode, EpisodeMeasure, PruneReason, ScenarioResult, scenario_index};
use crate::forecast::CellAccumulator;
use crate::forecast::EpisodeTelemetry;
use crate::frozen_grading::FrozenResult;
use crate::grader::GradeStatus;
use crate::llm::LlmUsage;
use crate::pack::EpisodeRecord;
use crate::recorded_turn::RequestFidelitySummary;
use crate::scope::ScopeCounts;
use crate::spec::{RunSpec, ScenarioSpec, SearchStrategy};
use crate::stats::Observation;
use crate::trace_replay::ReplayCoverage;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Instant;

impl EpisodeTelemetry {
    pub(crate) fn settled_microusd(&self, cost_usd: f64, hosted: bool, grading: Option<&FrozenResult>) -> Option<u64> {
        use crate::spec::budget_microusd;
        if !hosted && grading.is_none() {
            return budget_microusd(cost_usd - self.decision_cost_usd).checked_add(self.decision_budget_microusd);
        }
        // Target and simulator settle separate running totals. Each judge attempt settles its own hold.
        // Check the unrounded report in the same order as the episode, independently of the budget.
        let mut total = self.agent_cost_usd + self.guard_decision_cost_usd;
        total += self.judge_cost_usd + self.decision_cost_usd;
        total += self.simulator_cost_usd;
        if total != cost_usd {
            return None;
        }
        let judge = if let Some(grading) = grading {
            let mut usd = 0.0;
            let mut charged = 0_u64;
            for receipt in grading.receipts.iter().filter(|r| !r.retained) {
                usd += receipt.usage().cost_usd;
                for attempt in &receipt.attempts {
                    charged = charged.checked_add(budget_microusd(attempt.usage.cost_usd))?;
                }
            }
            if usd != self.judge_cost_usd {
                return None;
            }
            charged
        } else {
            budget_microusd(self.judge_cost_usd)
        };
        budget_microusd(self.agent_cost_usd)
            .checked_add(budget_microusd(self.guard_decision_cost_usd))?
            .checked_add(budget_microusd(self.simulator_cost_usd))?
            .checked_add(judge)?
            .checked_add(self.decision_budget_microusd)
    }
}

/// Completion evidence for a bounded stream; no per-cell rows or secondary analyses.
pub struct BoundedFinalization {
    pub started_at: Instant,
    pub closing_at: Instant,
    pub variants: Vec<BoundedVariant>,
}

debug_fields!(BoundedFinalization, started_at, closing_at);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoundedVariant {
    pub variant_id: String,
    pub is_baseline: bool,
    pub planned: usize,
    /// As in `VariantComparison`, only graded observations count here.
    pub completed: usize,
    pub ungraded: usize,
    pub pruned: bool,
    pub prune_reason: Option<String>,
    #[serde(default, skip_serializing_if = "super::is_zero_usize")]
    pub pruned_episodes: usize,
    pub total_cost_usd: f64,
}

#[derive(Default)]
struct Tally {
    graded: usize,
    ungraded: usize,
    cost_usd: f64,
}

struct CollectionPolicy {
    retain: bool,
    lean: bool,
    fingerprint: bool,
    collect_observations: bool,
}

pub(super) struct Summary<'a> {
    policy: CollectionPolicy,
    planned: usize,
    completed: usize,
    tallies: Option<HashMap<&'a str, Tally>>,
    pub scenarios: HashMap<&'a str, &'a ScenarioSpec>,
    pub observations: HashMap<String, Vec<Observation>>,
    pub records: Vec<EpisodeRecord>,
    pub measures: Vec<EpisodeMeasure>,
    pub rows: Vec<ScenarioResult>,
    pub cells: CellAccumulator,
    pub coverage: Option<ReplayCoverage>,
    pub scope: ScopeCounts,
    pub fidelity: RequestFidelitySummary,
    pub unscored: bool,
    pub incomplete: bool,
    pub usage: LlmUsage,
    pub total_cost_usd: f64,
    pub receipt_microusd: Option<u64>,
    pub tool_calls: usize,
    pub guard_blocks: usize,
    pub fork_times: Vec<u64>,
    pub proxy_times: Vec<u64>,
}

impl<'a> Summary<'a> {
    pub(super) fn new(spec: &'a RunSpec, planned: usize, carried: &[CarriedEpisode], retain: bool, lean: bool, bounded: bool) -> Self {
        let mut observations: HashMap<_, Vec<_>> = HashMap::new();
        for observation in carried.iter().filter_map(CarriedEpisode::observation) {
            observations.entry(observation.variant_id.clone()).or_default().push(observation);
        }
        Self {
            planned,
            completed: carried.len(),
            tallies: bounded.then(|| spec.variants.iter().map(|v| (v.id.as_str(), Tally::default())).collect()),
            policy: CollectionPolicy {
                retain,
                lean,
                fingerprint: spec.variants.len() > 1,
                collect_observations: !bounded || spec.strategy != SearchStrategy::Full,
            },
            scenarios: if bounded { HashMap::new() } else { scenario_index(spec) },
            observations,
            records: if retain { Vec::with_capacity(planned) } else { Vec::new() },
            measures: Vec::with_capacity(if bounded { 0 } else { planned }),
            rows: Vec::with_capacity(if bounded { 0 } else { planned }),
            cells: CellAccumulator::default(),
            coverage: carried.iter().filter_map(|c| c.replay_coverage).reduce(ReplayCoverage::merge),
            scope: carried.iter().fold(ScopeCounts::default(), |mut counts, episode| {
                counts.add(episode.scope());
                counts
            }),
            fidelity: RequestFidelitySummary {
                carried_not_checked: carried.iter().filter(|ep| ep.has_trace_seed).count(),
                ..Default::default()
            },
            unscored: false,
            incomplete: carried.iter().any(|ep| ep.replay_incomplete),
            usage: LlmUsage::default(),
            total_cost_usd: 0.0,
            receipt_microusd: Some(0),
            tool_calls: 0,
            guard_blocks: 0,
            fork_times: Vec::new(),
            proxy_times: Vec::new(),
        }
    }

    pub(super) fn completed(&self) -> usize {
        self.completed
    }

    pub(super) fn bounded_variants(
        &self,
        spec: &RunSpec,
        baseline: &str,
        pruned: &HashMap<String, PruneReason>,
        pruned_episodes: &HashMap<String, usize>,
    ) -> Option<Vec<BoundedVariant>> {
        let tallies = self.tallies.as_ref()?;
        Some(
            spec.variants
                .iter()
                .map(|variant| {
                    let count = &tallies[variant.id.as_str()];
                    let reason = pruned.get(&variant.id).map(|cause| match cause {
                        PruneReason::Statistical(value) | PruneReason::Halving(value) => value.clone(),
                    });
                    BoundedVariant {
                        variant_id: variant.id.clone(),
                        is_baseline: variant.id == baseline,
                        planned: spec.scenarios.len() * spec.trials,
                        completed: count.graded,
                        ungraded: count.ungraded,
                        pruned: reason.is_some(),
                        prune_reason: reason,
                        pruned_episodes: pruned_episodes.get(&variant.id).copied().unwrap_or(0),
                        total_cost_usd: count.cost_usd,
                    }
                })
                .collect(),
        )
    }

    pub(super) async fn complete(&mut self, mut r: EpisodeRecord, observer: Option<&RunObserver>) -> anyhow::Result<()> {
        self.completed += 1;
        self.scope.add(r.scope());
        if self.policy.collect_observations && r.grade.status == GradeStatus::Graded {
            self.observations.entry(r.variant_id.clone()).or_default().push(Observation::of_record(&r));
        }
        self.unscored |= r.error.is_some() || r.grade.status != GradeStatus::Graded;
        self.incomplete |=
            r.error.is_some() || r.grade.status == GradeStatus::NotComparable || r.grade.assertions.iter().any(|a| !a.passed);
        self.tool_calls += r.tool_calls.len();
        self.guard_blocks += r.tool_calls.iter().filter(|tc| tc.guard_blocked_by.is_some()).count();
        if self.tallies.is_none() && !r.cache_hit {
            self.fork_times.push(r.fork_us);
            self.proxy_times.extend_from_slice(&r.proxy_overhead_us);
        }
        self.usage.input_tokens = self.usage.input_tokens.saturating_add(r.usage.input_tokens);
        self.usage.output_tokens = self.usage.output_tokens.saturating_add(r.usage.output_tokens);
        self.usage.cache_read_tokens = self.usage.cache_read_tokens.saturating_add(r.usage.cache_read_tokens);
        self.usage.cache_write_tokens = self.usage.cache_write_tokens.saturating_add(r.usage.cache_write_tokens);
        self.total_cost_usd += r.cost_usd;
        self.receipt_microusd = self.receipt_microusd.and_then(|sum| {
            let timing = r.telemetry.as_ref()?;
            sum.checked_add(timing.settled_microusd(r.cost_usd, r.hosted_target.is_some(), r.grade.frozen.as_ref())?)
        });
        if let Some(tallies) = &mut self.tallies {
            let count = tallies.get_mut(r.variant_id.as_str()).ok_or_else(|| anyhow::anyhow!("result outside the scheduled variants"))?;
            count.cost_usd += r.cost_usd;
            if r.grade.status == GradeStatus::Graded {
                count.graded += 1;
            } else {
                count.ungraded += 1;
            }
        } else {
            if let Some(c) = r.replay_coverage {
                self.coverage = Some(self.coverage.unwrap_or_default().merge(c));
            }
            if let Some(replay) = &r.recorded_request_replay {
                self.fidelity.record(&r.variant_id, replay);
            }
            self.cells.record(&r);
            self.measures.push(EpisodeMeasure::from_record(&r, &self.scenarios, self.policy.fingerprint));
            self.rows.push(ScenarioResult::measured(&r, &self.scenarios));
        }

        let item = if self.policy.retain {
            let copy = observer.map(|_| Box::new(r.clone()));
            if self.policy.lean {
                super::artifacts::drop_replay_payload(&mut r);
            }
            self.records.push(r);
            copy
        } else {
            Some(Box::new(r))
        };
        if let (Some(obs), Some(record)) = (observer, item) {
            (obs.on_event)(RunEvent::EpisodeComplete { record, completed: self.completed(), planned: self.planned }).await;
        }
        Ok(())
    }
}
