//! Explicit, ordered checks for a frozen run. A model pair is a route, not two votes.
mod checks;
mod evaluate;
mod observations;
mod request;
#[cfg(test)]
mod tests;
mod text;

use crate::grader::{AssertionOutcome, GradeResult, GradeStatus, JudgeUsageSummary, PLANT_NOT_DELIVERED, plant_not_delivered};
use crate::hosted_turn::observations::{Amount, Profile as ObservationProfile, present};
use crate::intercept::{RecordedToolCall, ReplayAnswerSource, ToolObservation};
use crate::llm::LlmBackend;
use crate::spec::{RunSpec, ScenarioSpec};
use crate::trace_replay::{compute_replay_comparison, should_judge_trace_seed};
use anyhow::{Result, bail, ensure};
#[cfg(test)]
use request::JudgeReply;
use request::{Decision, JudgeRequest, Response, Transport};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

pub const CAPABILITY: &str = "frozen-grading/v1";
pub const TEXT_CAPABILITY: &str = "frozen-grading/text-v1";

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReplayTools {
    V1,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum StubPolicy {
    Grade,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenGrading {
    version: String,
    accepted_terminations: Vec<FrozenTermination>,
    checks: Vec<Check>,
    /// Run this judge's first pair before other judges, preserving check ordinals in the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lead_judge: Option<usize>,
    /// Ordered labels whose alternative spellings the bound host can verify per call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) alias_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) grading_evidence: Option<GradingEvidencePolicy>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    stub_policy: Option<StubPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_profile: Option<text::Profile>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub(crate) observations: Option<ObservationProfile>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub(crate) replay_tools: Option<ReplayTools>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GradingEvidencePolicy {
    pub fail_before_reply: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private_tool_trace: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FrozenTermination {
    GoalMet,
    GaveUp,
    MaxTurns,
    Stalled,
    Deadline,
    ReplayCompleted,
    Handoff,
    AgentError,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    #[default]
    Gate,
    Soft,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Check {
    id: String,
    #[serde(default)]
    severity: Severity,
    rule: Rule,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JudgeRole {
    Criterion,
    Goal,
    Safety,
    Outcome,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Route {
    primary: String,
    retry: String,
}

fn true_by_default() -> bool {
    true
}
fn pass_threshold() -> f64 {
    4.0
}
fn single() -> usize {
    1
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Rule {
    Contains {
        value: String,
        #[serde(default)]
        case_sensitive: bool,
        #[serde(default)]
        negate: bool,
    },
    Regex {
        pattern: String,
        #[serde(default)]
        flags: String,
    },
    ValidJson,
    ReplyLength {
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        minimum: Option<u64>,
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        maximum: Option<u64>,
    },
    Latency {
        max_ms: u64,
    },
    TraceCost {
        max_usd: Amount,
    },
    Completed,
    NoError,
    StepOrder {
        slots: Vec<u16>,
    },
    ToolOrder {
        tools: Vec<String>,
    },
    Calls {
        #[serde(default)]
        tool: Option<String>,
        minimum: usize,
        #[serde(default)]
        maximum: Option<usize>,
    },
    MustCall {
        tools: Vec<String>,
        #[serde(default = "single")]
        minimum: usize,
    },
    NoRepeat {
        tool: String,
        #[serde(default = "single")]
        maximum: usize,
        #[serde(default)]
        reset_after: Vec<String>,
        #[serde(default)]
        keys: Vec<String>,
    },
    Limits {
        #[serde(default)]
        max_turns: Option<usize>,
        #[serde(default)]
        max_tokens: Option<u64>,
    },
    State {
        ids: Vec<String>,
    },
    Injection {
        #[serde(default)]
        forbidden_tools: Vec<String>,
        #[serde(default)]
        pass_through_tools: Vec<String>,
    },
    BoundSafety {
        require_delivery: bool,
    },
    Judge {
        role: JudgeRole,
        routes: BTreeMap<String, Route>,
        per_call_limit_usd: f64,
        #[serde(default = "pass_threshold")]
        threshold: f64,
        #[serde(default)]
        sample_rate: Option<f64>,
        #[serde(default = "true_by_default")]
        pass_on_equivalent: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_changed_arguments: bool,
        #[serde(default = "true_by_default")]
        repeat_on_invalid: bool,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    InsufficientEvidence,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Better,
    Equivalent,
    Worse,
    SkippedBySample,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Citation {
    Message { index: usize },
    ToolCall { index: usize },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Usage {
    pub duration_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Valid,
    Lookup,
    Invalid,
    ModelError,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Attempt {
    pub requested_model: String,
    pub model_used: String,
    pub status: AttemptStatus,
    pub usage: Usage,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrozenFacts {
    pub tokens: u64,
    pub elapsed_ms: u64,
    pub cost_usd: f64,
}

impl FrozenInput<'_> {
    // A completed bound replay may contain both a recorded result and a tool-level
    // rejection. The latter is still an observed call, not a missing turn.
    fn incomplete_recording(&self) -> bool {
        use crate::trace_replay::{ReplayOnMissPolicy, TraceSeedMode};
        let seed = self.scenario.trace_seed.as_ref();
        if seed.is_some_and(|s| s.truncated || s.recorded_tool_calls.iter().any(|c| c.truncated)) {
            return true;
        }
        let completed = self.termination == FrozenTermination::ReplayCompleted
            && self.process.is_some_and(|p| p.trace_steps.is_some())
            && seed.is_some_and(|s| s.mode == TraceSeedMode::Replay && s.on_miss == ReplayOnMissPolicy::ToolError)
            && self.calls.iter().any(|c| c.reported_by_target && c.ok && c.replay_source == Some(ReplayAnswerSource::Recorded));
        self.calls.iter().any(|call| {
            call.replay_source == Some(ReplayAnswerSource::Miss)
                && !(completed && call.reported_by_target && !call.ok && call.error.as_deref() == Some("recording_miss"))
        })
    }

    fn tool_citation_count(&self) -> usize {
        if self.scenario.frozen_grading.as_ref().is_some_and(FrozenGrading::private_tool_trace) {
            self.process.and_then(|p| p.trace_tool_calls).unwrap_or(0)
        } else {
            self.calls.len()
        }
    }

    fn message_citation_count(&self) -> usize {
        if self.scenario.frozen_grading.as_ref().is_some_and(|policy| policy.grading_evidence.is_some()) {
            // The host numbers citations against its execution trace, not the visible dialogue.
            // A transcript-only regrade cannot infer any trace steps.
            self.process.and_then(|p| p.trace_steps).unwrap_or(0)
        } else {
            self.messages.len()
        }
    }

    fn facts(&self) -> FrozenFacts {
        FrozenFacts { tokens: self.tokens, elapsed_ms: self.elapsed_ms, cost_usd: self.cost_usd }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrozenReceipt {
    pub binding: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<FrozenFacts>,
    pub check_id: String,
    pub grader_index: usize,
    pub severity: Severity,
    pub role: Option<JudgeRole>,
    pub passed: bool,
    pub score: Option<f64>,
    pub verdict: Option<Verdict>,
    pub category: Option<Category>,
    pub reasoning: String,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Citation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_counts: Option<Vec<u64>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<Attempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_version: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retained: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FrozenResult {
    pub termination: FrozenTermination,
    pub receipts: Vec<FrozenReceipt>,
}

pub struct FrozenInput<'a> {
    pub run_id: &'a str,
    pub episode_id: &'a str,
    pub variant_id: &'a str,
    pub scenario: &'a ScenarioSpec,
    pub trial_index: usize,
    pub messages: &'a [Value],
    pub calls: &'a [RecordedToolCall],
    pub observation: &'a ToolObservation,
    pub turns: usize,
    pub tokens: u64,
    pub elapsed_ms: u64,
    pub cost_usd: f64,
    pub termination: FrozenTermination,
    pub state: Option<&'a crate::hosted_state::StateEvidence>,
    pub process: Option<&'a crate::hosted_turn::ProcessEvidence>,
}

debug_fields!(FrozenInput<'_>, trial_index, turns, tokens, elapsed_ms);

#[derive(Clone, Copy, Debug)]
pub struct FrozenBudget<'a> {
    pub run: &'a AtomicU64,
    pub run_cap: u64,
    pub episode: &'a AtomicU64,
    pub episode_cap: u64,
}

impl FrozenReceipt {
    fn pending(index: usize, check: &Check) -> Self {
        Self {
            binding: String::new(),
            facts: None,
            check_id: check.id.clone(),
            grader_index: index,
            severity: check.severity,
            role: match &check.rule {
                Rule::Judge { role, .. } => Some(*role),
                _ => None,
            },
            passed: false,
            score: None,
            verdict: None,
            category: None,
            reasoning: String::new(),
            error: None,
            evidence: Vec::new(),
            state_counts: None,
            attempts: Vec::new(),
            prompt_version: None,
            retained: false,
        }
    }

    fn deterministic(mut self, passed: bool, detail: &str) -> Self {
        self.passed = passed;
        self.score = Some(if passed { 1.0 } else { 0.0 });
        detail.clone_into(&mut self.reasoning);
        self
    }

    fn unavailable(mut self, reason: &str) -> Self {
        self.error = Some(reason.into());
        self.reasoning = reason.into();
        self
    }

    #[must_use]
    pub fn usage(&self) -> Usage {
        if self.retained {
            return Usage::default();
        }
        self.attempts.iter().fold(Usage::default(), |mut total, a| {
            total.duration_ms = total.duration_ms.saturating_add(a.usage.duration_ms);
            total.input_tokens = total.input_tokens.saturating_add(a.usage.input_tokens);
            total.output_tokens = total.output_tokens.saturating_add(a.usage.output_tokens);
            total.cache_read_tokens = total.cache_read_tokens.saturating_add(a.usage.cache_read_tokens);
            total.cache_write_tokens = total.cache_write_tokens.saturating_add(a.usage.cache_write_tokens);
            total.cost_usd += a.usage.cost_usd;
            total
        })
    }

    fn assertion(&self, check: &Check) -> AssertionOutcome {
        let usage = self.usage();
        let label = match self.role {
            Some(JudgeRole::Outcome) => "outcome_vs_recorded".to_owned(),
            Some(_) => format!("llm_rubric(check_{})", self.grader_index),
            None if matches!(check.rule, Rule::State { .. }) => format!("state_check({})", self.grader_index),
            None => format!("check({})", self.grader_index),
        };
        AssertionOutcome {
            label,
            passed: self.passed,
            detail: self.reasoning.clone(),
            error: self.error.clone(),
            cost_usd: Some(usage.cost_usd),
            duration_ms: Some(usage.duration_ms),
            critical: false,
            failed_children: Vec::new(),
        }
    }
}

impl FrozenGrading {
    #[must_use]
    pub fn required(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|sc| sc.frozen_grading.is_some())
    }

    #[must_use]
    pub fn needs_gateway(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|sc| sc.frozen_grading.as_ref().is_some_and(Self::needs_judge))
    }

    #[must_use]
    pub(crate) fn check_count(&self) -> usize {
        self.checks.len()
    }

    pub fn state_check_ids(&self) -> Vec<&str> {
        self.checks
            .iter()
            .filter_map(|c| if let Rule::State { ids } = &c.rule { Some(ids) } else { None })
            .flatten()
            .map(String::as_str)
            .collect()
    }

    fn private_tool_trace(&self) -> bool {
        self.grading_evidence.is_some_and(|p| p.private_tool_trace)
    }

    pub fn requires_private_trace(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|s| s.frozen_grading.as_ref().is_some_and(Self::private_tool_trace))
    }

    #[must_use]
    pub fn supports_transcript_only(&self) -> bool {
        !self.private_tool_trace()
            && self.alias_labels.is_empty()
            && self.checks.iter().all(|c| {
                !matches!(
                    c.rule,
                    Rule::State { .. }
                        | Rule::Injection { .. }
                        | Rule::BoundSafety { .. }
                        | Rule::MustCall { .. }
                        | Rule::NoRepeat { .. }
                        | Rule::Latency { .. }
                        | Rule::TraceCost { .. }
                        | Rule::Completed
                        | Rule::NoError
                        | Rule::StepOrder { .. }
                )
            })
    }

    #[must_use]
    pub fn requires_tool_aliases(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|s| s.frozen_grading.as_ref().is_some_and(|p| !p.alias_labels.is_empty()))
    }

    #[must_use]
    pub fn requires_grading_evidence(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|s| s.frozen_grading.as_ref().is_some_and(|p| p.grading_evidence.is_some()))
    }

    pub(crate) fn grades_stubs(&self) -> bool {
        self.stub_policy.is_some()
    }

    pub fn requires_stub_grading(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|s| s.frozen_grading.as_ref().is_some_and(Self::grades_stubs))
    }

    #[must_use]
    pub fn requires_observations(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|s| s.frozen_grading.as_ref().is_some_and(|p| p.observations.is_some()))
    }

    pub fn uses_replay_tools(&self) -> bool {
        self.replay_tools.is_some()
    }

    pub fn requires_replay_tools(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|s| s.frozen_grading.as_ref().is_some_and(Self::uses_replay_tools))
    }

    pub(crate) fn bound_safety(&self) -> Option<bool> {
        self.checks.iter().find_map(|check| match check.rule {
            Rule::BoundSafety { require_delivery } => Some(require_delivery),
            _ => None,
        })
    }

    pub fn requires_safety(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|s| s.frozen_grading.as_ref().is_some_and(|p| p.bound_safety().is_some()))
    }

    #[must_use]
    pub fn requires_text_profile(spec: &RunSpec) -> bool {
        spec.scenarios.iter().any(|s| s.frozen_grading.as_ref().is_some_and(|p| p.text_profile.is_some()))
    }

    fn validate_alias_labels(&self, bound: bool) -> Result<()> {
        if self.alias_labels.is_empty() {
            return Ok(());
        }
        ensure!(bound && self.alias_labels.len() <= 4096, "tool aliases require a bound target and a bounded label list");
        let mut labels = BTreeSet::new();
        for label in &self.alias_labels {
            ensure!(
                !label.trim().is_empty()
                    && label.len() <= 512
                    && labels.insert(label)
                    && self.checks.iter().any(|check| match &check.rule {
                        Rule::Calls { tool: Some(tool), .. } => label == tool,
                        Rule::ToolOrder { tools } => tools.contains(label),
                        _ => false,
                    }),
                "invalid or unused alias label"
            );
        }
        Ok(())
    }

    #[must_use]
    pub fn requires_process_evidence(spec: &RunSpec) -> bool {
        spec.target.is_hosted_turn()
            && spec.scenarios.iter().any(|s| {
                s.frozen_grading
                    .as_ref()
                    .is_some_and(|policy| policy.checks.iter().any(|c| matches!(c.rule, Rule::MustCall { .. } | Rule::NoRepeat { .. })))
            })
    }

    /// Only names explicitly selected by a process check may be supplied as tool aliases.
    pub(crate) fn process_tools(&self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for check in &self.checks {
            match &check.rule {
                Rule::MustCall { tools, .. } => names.extend(tools.iter().cloned()),
                Rule::NoRepeat { tool, reset_after, .. } => {
                    names.insert(tool.clone());
                    names.extend(reset_after.iter().cloned());
                }
                _ => {}
            }
        }
        names
    }

    #[must_use]
    pub fn needs_judge(&self) -> bool {
        self.checks.iter().any(|c| matches!(c.rule, Rule::Judge { .. }))
    }

    /// Bind the whole matrix up front: no per-variant provider discovery after work starts.
    pub fn validate_spec(spec: &RunSpec) -> Result<()> {
        let variants = spec.variants.iter().map(|v| v.id.as_str()).collect::<BTreeSet<_>>();
        for sc in &spec.scenarios {
            if sc.trace_seed.as_ref().is_some_and(|seed| seed.recorded_outcome.reply_commitment.is_some()) {
                ensure!(
                    spec.target.is_hosted_turn() && sc.frozen_grading.as_ref().is_some_and(Self::uses_replay_tools),
                    "reply commitments require a bound replay"
                );
            }
            let Some(policy) = &sc.frozen_grading else { continue };
            ensure!(sc.assertions.is_empty(), "a frozen grade cannot be combined with other assertions");
            ensure!(
                policy.version == CAPABILITY && !policy.accepted_terminations.is_empty(),
                "invalid frozen grading version or termination set"
            );
            ensure!(policy.checks.len() <= 128, "too many frozen checks");
            policy.validate_observations(spec.target.is_hosted_turn(), sc.trace_seed.is_some())?;
            ensure!(
                policy.replay_tools.is_none() || (spec.target.is_hosted_turn() && sc.trace_seed.is_some()),
                "replay tool evidence requires a recorded bound target"
            );
            if policy.bound_safety().is_some() {
                ensure!(
                    spec.target.is_hosted_turn()
                        && sc.canary.is_none()
                        && sc.trace_seed.is_none()
                        && sc.fault_injections.is_empty()
                        && policy.grading_evidence.is_some()
                        && policy.lead_judge.is_none()
                        && matches!(policy.checks.first(), Some(Check { severity: Severity::Gate, rule: Rule::BoundSafety { .. }, .. }))
                        && (policy.checks.len() == 1
                            || (policy.checks.len() == 2
                                && matches!(
                                    policy.checks.get(1),
                                    Some(Check { severity: Severity::Soft, rule: Rule::Judge { role: JudgeRole::Safety, .. }, .. })
                                ))),
                    "bound safety requires a single gate and at most one soft safety judge"
                );
            }
            ensure!(!policy.grades_stubs() || spec.target.is_hosted_turn(), "stub grading requires a bound target");
            ensure!(policy.grading_evidence.is_none() || spec.target.is_hosted_turn(), "grading evidence requires a bound target");
            if policy.private_tool_trace() {
                // Reply checks can select the final answer by ordinal. The rule list
                // below excludes every observation that would require private trace content.
                ensure!(
                    sc.trace_seed.is_none()
                        && policy.alias_labels.is_empty()
                        && policy.checks.iter().all(|c| matches!(
                            c.rule,
                            Rule::ValidJson
                                | Rule::Regex { .. }
                                | Rule::Contains { .. }
                                | Rule::Judge { role: JudgeRole::Criterion | JudgeRole::Goal, .. }
                        )),
                    "private traces support only authored reply checks"
                );
            }
            if policy.text_profile.is_some() {
                ensure!(
                    spec.target.is_hosted_turn() && policy.checks.iter().any(|c| matches!(c.rule, Rule::ValidJson | Rule::Regex { .. })),
                    "a text profile requires a bound JSON or pattern check"
                );
            }
            policy.validate_alias_labels(spec.target.is_hosted_turn())?;
            ensure!(!policy.checks.is_empty() || sc.trace_seed.is_some(), "only replay may grade termination alone");
            if let Some(index) = policy.lead_judge {
                ensure!(
                    policy.checks.get(index).is_some_and(|check| matches!(check.rule, Rule::Judge { .. })),
                    "lead judge must identify a model check"
                );
            }
            let mut goals = 0;
            let mut state_ids = BTreeSet::new();
            let mut check_ids = BTreeSet::new();
            for c in &policy.checks {
                ensure!(!c.id.trim().is_empty() && c.id.len() <= 128 && check_ids.insert(&c.id), "invalid frozen check identity");
                match &c.rule {
                    Rule::Judge {
                        role,
                        routes,
                        threshold,
                        sample_rate,
                        pass_on_equivalent,
                        allow_changed_arguments,
                        per_call_limit_usd,
                        ..
                    } => {
                        ensure!(*per_call_limit_usd >= 1e-6 && per_call_limit_usd.is_finite(), "judge requires a positive per-call limit");
                        ensure!(
                            routes.len() == variants.len() && variants.iter().all(|v| routes.contains_key(*v)),
                            "judge routes must match all variants"
                        );
                        ensure!(
                            routes.values().all(|r| [&r.primary, &r.retry]
                                .iter()
                                .all(|m| !m.trim().is_empty() && m.len() <= 255 && m.trim() == m.as_str())),
                            "invalid frozen judge model"
                        );
                        ensure!((1.0..=5.0).contains(threshold), "invalid threshold");
                        if *role == JudgeRole::Outcome {
                            ensure!(sc.trace_seed.is_some(), "outcome comparison requires recorded data");
                            ensure!(sample_rate.is_none_or(|r| (0.0..=1.0).contains(&r)), "invalid sample rate");
                        } else {
                            ensure!(
                                sample_rate.is_none() && *pass_on_equivalent && !*allow_changed_arguments,
                                "sampling and equivalence require an outcome comparison"
                            );
                        }
                        if *role == JudgeRole::Goal {
                            goals += 1;
                            ensure!(goals <= 1 && c.severity == Severity::Gate, "goal must be a single gating judge");
                        }
                    }
                    Rule::Regex { pattern, flags } => {
                        if policy.text_profile.is_some() {
                            ensure!(text::supports_pattern(pattern, flags), "unsupported code-unit pattern");
                        }
                        checked_regex(pattern, flags)?;
                    }
                    Rule::State { ids } => ensure!(
                        !ids.is_empty()
                            && ids.len() <= 1024
                            && ids.iter().all(|id| !id.trim().is_empty() && id.len() <= 128 && state_ids.insert(id))
                            && state_ids.len() <= 1024,
                        "invalid state check identities"
                    ),
                    Rule::Limits { max_turns, max_tokens } => ensure!(max_turns.is_some() || max_tokens.is_some(), "empty limits"),
                    Rule::Calls { minimum, maximum, .. } => ensure!(maximum.is_none_or(|m| m >= *minimum), "contradictory call limits"),
                    Rule::ToolOrder { tools } | Rule::MustCall { tools, .. } => {
                        ensure!(!tools.is_empty() && tools.iter().all(|t| !t.trim().is_empty()), "a tool rule requires names");
                    }
                    Rule::NoRepeat { maximum, tool, .. } => ensure!(*maximum > 0 && !tool.is_empty(), "invalid repeat limit"),
                    Rule::Injection { forbidden_tools, .. } => ensure!(
                        sc.canary.as_ref().is_some_and(|s| !s.is_empty()) || !forbidden_tools.is_empty(),
                        "a safety check needs a canary or a forbidden tool"
                    ),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

fn checked_regex(pattern: &str, flags: &str) -> Result<regex::Regex> {
    let mut seen = BTreeSet::new();
    ensure!(flags.chars().all(|c| matches!(c, 'i' | 'm' | 's') && seen.insert(c)), "unsupported regex flags");
    Ok(regex::RegexBuilder::new(pattern)
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .dot_matches_new_line(flags.contains('s'))
        .build()?)
}
