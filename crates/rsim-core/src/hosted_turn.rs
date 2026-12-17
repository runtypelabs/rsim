//! A hosted target owns its context, credentials, tools and side effects. Only a new user
//! message crosses this boundary. Unlike CLI target reports, these are authoritative deltas.

use crate::intercept::{EpisodeIntercept, RecordedToolCall, ReplayAnswerSource};
use crate::spec::{AssertionSpec, RunSpec, budget_microusd};
use crate::sync::LockExt;
use crate::target::{TurnRequest, TurnResponse};
use anyhow::{Result, ensure};
use futures::future::BoxFuture;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::Ordering;
use std::time::Duration;

pub(crate) mod observations;
mod process;
pub use observations::TARGET_OBSERVATIONS;
pub(crate) use process::NameMatch;
pub use process::{ProcessEvidence, TARGET_NAMES, TARGET_PROCESS};

pub const TARGET_TURNS: &str = "target-turns/v1";
pub const TARGET_STUB_GRADING: &str = "target-turns/stub-grading-v1";
pub const TARGET_PRIVATE_TRACE: &str = "target-turns/private-trace-v1";
pub const TARGET_GRADING_EVIDENCE: &str = "target-turns/grading-evidence-v1";
pub const TARGET_REPLAY_BRANCH: &str = "target-turns/replay-branch-v1";
pub const TARGET_REPLAY_REPLY: &str = "target-turns/replay-reply-v1";
pub const TARGET_REPLAY_TOOLS: &str = "target-turns/replay-tools-v1";
pub const TARGET_BUDGET: &str = "target-turns/budget-v1";

#[derive(Debug)]
pub struct UnsentEpisode;

impl std::fmt::Display for UnsentEpisode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the host refused the episode before dispatch")
    }
}

impl std::error::Error for UnsentEpisode {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetRequest<'a> {
    pub run_id: &'a str,
    pub variant_id: &'a str,
    pub scenario_id: &'a str,
    pub trial_index: usize,
}

debug_fields!(BudgetRequest<'_>, trial_index);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BudgetReceipt {
    pub run_id: String,
    pub variant_id: String,
    pub scenario_id: String,
    pub trial_index: usize,
    pub episode_limit_microusd: u64,
}

debug_fields!(BudgetReceipt, trial_index, episode_limit_microusd);

impl BudgetReceipt {
    pub(crate) fn verified_limit(self, request: &BudgetRequest<'_>, ceiling: u64) -> Result<u64> {
        ensure!(
            self.run_id == request.run_id
                && self.variant_id == request.variant_id
                && self.scenario_id == request.scenario_id
                && self.trial_index == request.trial_index
                && (1..=ceiling).contains(&self.episode_limit_microusd),
            "invalid bound episode budget"
        );
        Ok(self.episode_limit_microusd)
    }
}

pub const TARGET_SCENARIO_ORDER: &str = "target-turns/scenario-order-v1";
pub const TARGET_VARIANT_ORDER: &str = "target-turns/variant-order-v1";

/// A host may assign a budget at admission. Queue order then affects which cells can be funded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostedOrder {
    Scenario,
    Variant,
}

impl HostedOrder {
    pub fn validate(self, spec: &RunSpec, deferred: bool) -> Result<()> {
        ensure!(
            spec.target.is_hosted_turn() && spec.decision.is_none() && spec.strategy == crate::spec::SearchStrategy::Full,
            "custom order requires a full hosted schedule"
        );
        ensure!(self != Self::Variant || !deferred, "variant order cannot split deferred pairs");
        Ok(())
    }
}

/// An explicit runner-only binding, never inferred from a spec, provider key or environment variable in the simulation library.
pub trait HostedTurnBinding: Send + Sync {
    fn episode_order(&self) -> Option<HostedOrder> {
        None
    }

    fn execute<'a>(&'a self, input: &'a HostedTurnRequest<'a>) -> BoxFuture<'a, Result<HostedTurn>>;

    /// Only an explicitly negotiated binding can narrow the episode limit. The host also
    /// enforces this limit and remaining run headroom before each individual operation.
    fn budget<'a>(&'a self, _input: &'a BudgetRequest<'a>) -> BoxFuture<'a, Result<Option<BudgetReceipt>>> {
        Box::pin(async { Ok(None) })
    }

    fn simulate<'a>(&'a self, _input: &'a crate::frozen_user::UserRequest<'a>) -> BoxFuture<'a, Result<crate::frozen_user::UserReceipt>> {
        Box::pin(async { anyhow::bail!("missing frozen-user binding") })
    }

    fn supports_state(&self) -> bool {
        false
    }

    fn supports_process(&self) -> bool {
        false
    }

    fn supports_tool_aliases(&self) -> bool {
        false
    }

    fn supports_grading_evidence(&self) -> bool {
        false
    }

    fn supports_private_trace(&self) -> bool {
        false
    }

    fn supports_observations(&self) -> bool {
        false
    }

    fn supports_safety(&self) -> bool {
        false
    }

    fn read_safety<'a>(
        &'a self,
        _input: &'a crate::hosted_safety::SafetyRequest<'a>,
    ) -> BoxFuture<'a, Result<crate::hosted_safety::SafetyReceipt>> {
        Box::pin(async { anyhow::bail!("missing safety reader binding") })
    }

    fn read_state<'a>(
        &'a self,
        _input: &'a crate::hosted_state::StateRequest<'a>,
    ) -> BoxFuture<'a, Result<crate::hosted_state::StateReceipt>> {
        Box::pin(async { anyhow::bail!("missing state reader binding") })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostedTurnRequest<'a> {
    pub run_id: &'a str,
    pub variant_id: &'a str,
    pub scenario_id: &'a str,
    pub trial_index: usize,
    pub turn_index: usize,
    pub content: &'a str,
}

debug_fields!(HostedTurnRequest<'_>, trial_index, turn_index);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostedTermination {
    AgentError,
    EngineError,
    CreditExhausted,
    NeedsCredentials,
    TargetUnavailable,
    ClientLimit,
    SpendCap,
    RecordingMiss,
    WriteCallLimit,
    Handoff,
    // The target may stop a conversation but cannot claim a scheduler or user decision.
    #[serde(skip_deserializing)]
    MaxTurns,
    #[serde(skip_deserializing)]
    ReplayCompleted,
    #[serde(skip_deserializing)]
    Deadline,
    #[serde(skip_deserializing)]
    GoalMet,
    #[serde(skip_deserializing)]
    GaveUp,
    #[serde(skip_deserializing)]
    Stalled,
    #[serde(skip_deserializing)]
    SimulatorError,
}

impl HostedTermination {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentError => "agent_error",
            Self::EngineError => "engine_error",
            Self::CreditExhausted => "credit_exhausted",
            Self::NeedsCredentials => "needs_credentials",
            Self::TargetUnavailable => "target_unavailable",
            Self::ClientLimit => "client_limit",
            Self::SpendCap => "spend_cap",
            Self::RecordingMiss => "recording_miss",
            Self::WriteCallLimit => "write_call_limit",
            Self::Handoff => "handoff",
            Self::MaxTurns => "max_turns",
            Self::ReplayCompleted => "replay_completed",
            Self::Deadline => "deadline",
            Self::GoalMet => "goal_met",
            Self::GaveUp => "gave_up",
            Self::Stalled => "stalled",
            Self::SimulatorError => "simulator_error",
        }
    }

    #[must_use]
    pub fn is_unscored(self) -> bool {
        !matches!(
            self,
            Self::AgentError
                | Self::Handoff
                | Self::MaxTurns
                | Self::ReplayCompleted
                | Self::Deadline
                | Self::GoalMet
                | Self::GaveUp
                | Self::Stalled
        )
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Isolation {
    Guaranteed,
    Verified,
    Unverifiable,
    LiveTools,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    tool: String,
    args: Value,
    ok: bool,
    #[serde(default)]
    output: Value,
    error: Option<String>,
    #[serde(default)]
    exec_us: u64,
    args_matched: Option<bool>,
    replay_source: Option<ReplayAnswerSource>,
    #[serde(default)]
    plant_delivered: bool,
    #[serde(default)]
    stubbed: bool,
}

// Missing is not the same as explicitly unpriced or explicitly nonterminal.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Usage {
    model: String,
    calls: u64,
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    cache_read_tokens: u64,
    #[serde(default)]
    cache_write_tokens: u64,
    #[serde(deserialize_with = "nullable")]
    cost_usd: Option<f64>,
}

pub(crate) struct EvidenceScope<'a> {
    pub detect_stall: bool,
    pub replay_tools: bool,
    pub alignment: bool,
    pub process: Option<&'a BTreeSet<String>>,
    pub aliases: &'a [String],
    pub grading: Option<crate::frozen_grading::GradingEvidencePolicy>,
    pub observations: Option<&'a observations::Scope>,
    pub safety: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayTool {
    name: String,
    #[serde(default, deserialize_with = "observations::present")]
    args_matched: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GradingEvidence {
    trace_steps: usize,
    #[serde(default, deserialize_with = "observations::present")]
    trace_tool_calls: Option<usize>,
    failed_before_reply: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedTurn {
    #[serde(rename = "runId")]
    run_id: String,
    #[serde(rename = "scenarioId")]
    scenario_id: String,
    #[serde(rename = "variantId")]
    variant_id: String,
    #[serde(rename = "trialIndex")]
    trial_index: usize,
    #[serde(rename = "turnIndex")]
    turn_index: usize,
    #[serde(rename = "episodeId")]
    episode_id: String,
    reply: String,
    messages: Vec<Value>,
    tool_rounds: usize,
    tool_calls: Vec<Call>,
    process_evidence: Option<process::TurnEvidence>,
    tool_aliases: Option<Vec<process::CallLabels>>,
    #[serde(default, deserialize_with = "observations::present")]
    replay_tools: Option<Vec<ReplayTool>>,
    #[serde(default, deserialize_with = "observations::present")]
    replay_alignment: Option<crate::frozen_user::ReplayAlignment>,
    grading_evidence: Option<GradingEvidence>,
    #[serde(default, deserialize_with = "observations::present")]
    observations: Option<observations::TurnObservations>,
    #[serde(default, deserialize_with = "observations::present")]
    safety_ref: Option<String>,
    usage: Vec<Usage>,
    #[serde(deserialize_with = "nullable")]
    cost_usd: Option<f64>,
    #[serde(deserialize_with = "nullable")]
    termination: Option<HostedTermination>,
    isolation: Isolation,
    overlay: bool,
    #[serde(rename = "progressKey")]
    progress_key: Option<String>,
}

debug_fields!(HostedTurn, trial_index, turn_index, tool_rounds);

#[derive(Clone, Copy)]
enum IdleStreak {
    Clear,
    Started,
}

impl IdleStreak {
    fn observe(&mut self, idle: bool) -> Option<HostedTermination> {
        let stalled = idle && matches!(self, Self::Started);
        *self = if idle { Self::Started } else { Self::Clear };
        stalled.then_some(HostedTermination::Stalled)
    }
}

impl std::fmt::Debug for IdleStreak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        matches!(self, Self::Started).fmt(f)
    }
}

#[derive(Debug, Clone)]
pub struct HostedEpisode {
    pub(crate) process: Option<ProcessEvidence>,
    pub episode_id: String,
    pub termination: Option<HostedTermination>,
    pub overlay: bool,
    pub models: BTreeSet<String>,
    pub unpriced_models: BTreeSet<String>,
    pub stubbed: BTreeSet<usize>,
    pub known_cost_usd: f64,
    pub fully_priced: bool,
    has_observation: bool,
    pub run_budget_exhausted: bool,
    pub simulator: crate::frozen_user::UserUsage,
    pub(crate) replay_alignment: Option<crate::frozen_user::ReplayAlignment>,
    progress: HashSet<String>,
    idle: IdleStreak,
    pub(crate) grade_on_stubs: bool,
    isolation: Isolation,
}

impl HostedEpisode {
    pub(crate) fn new(episode_id: String, isolation: Isolation, overlay: bool) -> Self {
        Self {
            episode_id,
            process: None,
            termination: None,
            isolation,
            overlay,
            models: BTreeSet::new(),
            unpriced_models: BTreeSet::new(),
            stubbed: BTreeSet::new(),
            known_cost_usd: 0.0,
            fully_priced: true,
            has_observation: false,
            run_budget_exhausted: false,
            simulator: crate::frozen_user::UserUsage::default(),
            replay_alignment: None,
            progress: HashSet::new(),
            idle: IdleStreak::Clear,
            grade_on_stubs: false,
        }
    }

    /// Known component of an incomplete total. It is not evidence of the complete price.
    pub fn observed_subtotal(&self) -> Option<f64> {
        (!self.fully_priced && self.has_observation).then_some(self.known_cost_usd)
    }

    // Opening and check operations know only the prepared fallback. Once the
    // target runs, fold its actual isolation across turns, never the fallback.
    fn observe_turn(&mut self, turn: &HostedTurn, detect_stall: bool) {
        if turn.turn_index == 0 {
            self.isolation = turn.isolation;
            self.overlay = turn.overlay;
        } else {
            self.isolation = self.isolation.max(turn.isolation);
            self.overlay |= turn.overlay;
        }
        if !detect_stall {
            self.termination = turn.termination;
            return;
        }
        let key = turn.progress_key.as_ref().map_or_else(
            || {
                let text = turn
                    .messages
                    .iter()
                    .filter(|m| m["role"] == "assistant")
                    .filter_map(|m| m["content"].as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                crate::frozen_user::normalize(&text)
            },
            |digest| format!("#{digest}"),
        );
        let fresh = !key.is_empty() && self.progress.insert(key);
        let idle = !fresh
            && turn.tool_calls.is_empty()
            && !turn.messages.iter().any(|m| m["role"] == "tool" || m["tool_calls"].as_array().is_some_and(|list| !list.is_empty()));
        self.termination = turn.termination.or(self.idle.observe(idle));
    }

    #[must_use]
    pub fn isolation(&self) -> &'static str {
        match self.isolation {
            Isolation::Guaranteed => "guaranteed",
            Isolation::Verified => "verified",
            Isolation::Unverifiable => "unverifiable",
            Isolation::LiveTools => "live_tools",
        }
    }

    pub(crate) fn unscored_reason(&self, scenario: &crate::spec::ScenarioSpec, calls: usize) -> Option<&'static str> {
        fn needs_price(check: &AssertionSpec) -> bool {
            match check {
                AssertionSpec::MaxCostUsd { .. } => true,
                AssertionSpec::All { validators, .. } | AssertionSpec::Any { validators, .. } => validators.iter().any(needs_price),
                AssertionSpec::Not { validator, .. } => needs_price(validator),
                _ => false,
            }
        }
        if let Some(reason) = self.termination.filter(|t| t.is_unscored()) {
            return Some(reason.as_str());
        }
        if self.no_tool_data(calls) {
            return Some("no_tool_data");
        }
        (!self.fully_priced && scenario.assertions.iter().any(|a| needs_price(&a.check))).then_some("unknown target cost")
    }

    // A completed final operation may consume the last unit of budget. A
    // subsequent operation requires remaining headroom even at exact equality.
    pub(crate) fn over_budget(&mut self, accounts: &EpisodeIntercept, denied: bool) -> bool {
        let run = accounts.budget.committed(&accounts.run_spend_microusd);
        self.run_budget_exhausted |= run > accounts.run_budget_microusd || (denied && run == accounts.run_budget_microusd);
        self.run_budget_exhausted || accounts.budget.committed(&accounts.episode_spend_microusd) > accounts.episode_budget_microusd
    }

    pub(crate) async fn budget_stop(&mut self, intercept: &EpisodeIntercept) -> bool {
        match intercept.budget.available((&intercept.run_spend_microusd, intercept.run_budget_microusd)).await {
            Ok(()) => {}
            Err(crate::budget::Denied::Cancelled) => return true,
            Err(_) => self.run_budget_exhausted = true,
        }
        self.run_budget_exhausted || intercept.budget.committed(&intercept.episode_spend_microusd) >= intercept.episode_budget_microusd
    }

    #[must_use]
    pub fn no_tool_data(&self, calls: usize) -> bool {
        !self.grade_on_stubs && calls > 0 && calls == self.stubbed.len()
    }
}

/// The host reconstructs the frozen target. Never silently drop local target behavior or
/// use an isolated scratch world to "verify" the host's side effects.
pub fn validate_hosted_target(spec: &RunSpec) -> Result<()> {
    ensure!(spec.target.is_hosted_turn(), "expected a hosted_turn target");
    ensure!(
        matches!(spec.llm, crate::spec::LlmSpec::Mock { .. })
            && matches!(spec.decision_llm, None | Some(crate::decision::DecisionProviderSpec::Mock { .. }))
            && spec.judge_llm.is_none(),
        "hosted turns cannot use a local model provider"
    );
    ensure!(budget_microusd(spec.budget_usd) > 0 && budget_microusd(spec.episode_budget_usd) > 0, "hosted turns require positive budgets");
    ensure!(
        spec.world.tools.is_empty()
            && spec.world.schema_sql.is_empty()
            && spec.world.seed_sql.is_empty()
            && !spec.shared_entity_guards
            && spec.trace_seeds_file.is_none(),
        "hosted turns require an empty local world and inline scenarios"
    );
    for v in &spec.variants {
        ensure!(
            v.guards_file.is_none()
                && v.guards.is_empty()
                && v.system_prompt.is_empty()
                && v.memory.is_none()
                && v.skills.is_empty()
                && v.mutation.is_empty()
                && v.mutation.cache_key_scope.is_none()
                && v.tool_surface.is_empty(),
            "hosted turns require the host to freeze target configuration"
        );
    }
    for s in &spec.scenarios {
        ensure!(s.max_turns > 0, "hosted turns require a positive turn limit");
        ensure!(s.dynamic_persona.is_none(), "bound users cannot fall back to a local persona");
        if let Some(seed) = &s.trace_seed {
            ensure!(!seed.truncated && !seed.recorded_tool_calls.iter().any(|c| c.truncated), "incomplete recording");
            ensure!(
                (seed.mode == crate::trace_replay::TraceSeedMode::Replay) != s.frozen_user.is_some(),
                "a branching replay requires a frozen user, a pure replay does not"
            );
        }
        if let Some(policy) = s.frozen_user {
            ensure!(s.follow_ups.is_empty(), "a frozen user cannot be combined with scripted follow-ups");
            if policy.generate_opening {
                ensure!(s.trace_seed.is_none() && s.opening_message.is_empty(), "a generated opening cannot replace a seeded message");
            } else {
                ensure!(s.trace_seed.is_some() || !s.opening_message.is_empty(), "missing user opening");
            }
        } else {
            ensure!(
                s.trace_seed.is_some() || s.max_turns <= s.follow_ups.len() + 1,
                "a hosted script must supply every requested user turn"
            );
        }
        ensure!(s.fault_injections.is_empty(), "hosted turns require the host to freeze tool faults");
        ensure!(
            !s.assertions.iter().any(|a| local_only(&a.check)),
            "hosted turns cannot evaluate local callbacks, world state or model checks"
        );
        let messages = crate::episode::opening_messages(s);
        ensure!(
            messages.last().is_some_and(|m| m["role"] == "user" && m["content"].is_string()),
            "hosted turns require an opening user message"
        );
    }
    Ok(())
}

fn local_only(check: &AssertionSpec) -> bool {
    match check {
        AssertionSpec::WorldSqlEquals { .. } => true,
        AssertionSpec::All { validators, .. } | AssertionSpec::Any { validators, .. } => validators.iter().any(local_only),
        AssertionSpec::Not { validator, .. } => local_only(validator),
        _ => check.uses_external_callback() || check.uses_llm_judge() || check.uses_decision_model(),
    }
}

fn valid_delta(messages: &[Value], reply: &str, interrupted: bool) -> bool {
    let mut pending = HashSet::new();
    for message in messages {
        let Some(fields) = message.as_object() else { return false };
        match message["role"].as_str() {
            Some("assistant") if pending.is_empty() => {
                if !fields.keys().all(|k| matches!(k.as_str(), "role" | "content" | "tool_calls"))
                    || !fields.contains_key("content")
                    || !(message["content"].is_string() || message["content"].is_null())
                {
                    return false;
                }
                if let Some(calls) = fields.get("tool_calls") {
                    let Some(calls) = calls.as_array() else { return false };
                    for call in calls {
                        let Some(id) = call["id"].as_str() else { return false };
                        if id.is_empty()
                            || !pending.insert(id)
                            || call.as_object().is_none_or(|c| c.len() != 3)
                            || call["type"] != "function"
                            || call["function"].as_object().is_none_or(|f| f.len() != 2)
                            || !call["function"]["name"].is_string()
                            || !call["function"]["arguments"].is_string()
                        {
                            return false;
                        }
                    }
                }
            }
            Some("tool") => {
                if !fields.keys().all(|k| matches!(k.as_str(), "role" | "content" | "tool_call_id"))
                    || !message["content"].is_string()
                    || !message["tool_call_id"].as_str().is_some_and(|id| pending.remove(id))
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    let last = messages.iter().rev().find(|m| m["role"] == "assistant");
    let last_text = last.and_then(|m| m["content"].as_str()).unwrap_or_default();
    last_text == reply && (interrupted || (pending.is_empty() && messages.last().is_some_and(|m| m["role"] == "assistant")))
}

impl HostedTurn {
    fn validate_replay_tools(&self, required: bool) -> Result<()> {
        ensure!(self.replay_tools.is_some() == required, "replay tool evidence mismatch");
        if let Some(rows) = &self.replay_tools {
            // Runtime-only calls may have no server dispatch. Never lose a recorded call or its argument evidence.
            ensure!(
                rows.len() <= self.tool_calls.len()
                    && rows.len() >= self.tool_calls.iter().filter(|c| c.replay_source.is_some()).count()
                    && rows.iter().all(|r| !r.name.trim().is_empty() && r.name.len() <= 4096)
                    && rows.iter().filter_map(|r| r.args_matched).eq(self.tool_calls.iter().filter_map(|c| c.args_matched)),
                "invalid replay tool sequence"
            );
        }
        Ok(())
    }

    fn validate_grading(&self, policy: Option<crate::frozen_grading::GradingEvidencePolicy>) -> Result<()> {
        let Some(evidence) = &self.grading_evidence else {
            ensure!(policy.is_none(), "missing grading evidence");
            return Ok(());
        };
        let policy = policy.ok_or_else(|| anyhow::anyhow!("unexpected grading evidence"))?;
        ensure!(evidence.trace_steps <= 1_000_000, "invalid trace count");
        ensure!(evidence.trace_tool_calls.is_some() == policy.private_tool_trace, "private trace mismatch");
        if let Some(count) = evidence.trace_tool_calls {
            ensure!(
                count <= 1_000_000
                    && (!evidence.failed_before_reply || count == 0)
                    && self.tool_calls.is_empty()
                    && self.tool_rounds == 0
                    && self.messages.iter().all(|message| message["role"] == "assistant" && message.get("tool_calls").is_none()),
                "invalid private trace"
            );
        }
        if evidence.failed_before_reply {
            ensure!(
                policy.fail_before_reply
                    && self.termination == Some(HostedTermination::AgentError)
                    && self.turn_index == 0
                    && self.tool_calls.is_empty()
                    && self.messages.is_empty()
                    && self.reply.is_empty(),
                "inconsistent early failure evidence"
            );
        }
        Ok(())
    }

    fn validate(&self, input: &HostedTurnRequest<'_>, previous: Option<&HostedEpisode>) -> Result<()> {
        ensure!(
            self.run_id == input.run_id
                && self.variant_id == input.variant_id
                && self.scenario_id == input.scenario_id
                && self.trial_index == input.trial_index
                && self.turn_index == input.turn_index
                && !self.episode_id.trim().is_empty()
                && previous.is_none_or(|p| p.episode_id == self.episode_id && p.termination.is_none()),
            "hosted turn identity mismatch"
        );
        ensure!(valid_delta(&self.messages, &self.reply, self.termination.is_some()), "invalid hosted message delta");
        ensure!(
            self.tool_calls.iter().all(|call| !call.tool.trim().is_empty() && call.exec_us <= 1_000_000_000),
            "invalid hosted target tool fact"
        );
        ensure!(self.tool_rounds <= 1_000_000, "invalid hosted tool rounds");
        ensure!(
            self.progress_key
                .as_deref()
                .is_none_or(|key| key.len() == 64 && key.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))),
            "invalid progress key"
        );
        let valid_cost = |cost: f64| (0.0..=1_000_000.0).contains(&cost);
        ensure!(self.cost_usd.is_none_or(valid_cost), "invalid hosted turn cost");
        let mut models = HashSet::new();
        for u in &self.usage {
            ensure!(
                !u.model.trim().is_empty()
                    && models.insert(&u.model)
                    && (1..=1_000_000).contains(&u.calls)
                    && u.input_tokens <= 1_000_000_000
                    && u.output_tokens <= 1_000_000_000
                    && u.cache_read_tokens.saturating_add(u.cache_write_tokens) <= u.input_tokens
                    && u.cost_usd.is_none_or(valid_cost),
                "invalid hosted target usage"
            );
        }
        ensure!(self.cost_usd.is_some() || valid_cost(self.usage.iter().filter_map(|u| u.cost_usd).sum()), "invalid partial target cost");
        Ok(())
    }

    fn record(
        self,
        receipt: &mut Option<HostedEpisode>,
        intercept: &EpisodeIntercept,
        mut messages: Vec<Value>,
        detect_stall: bool,
    ) -> TurnResponse {
        let episode = receipt.get_or_insert_with(|| HostedEpisode::new(self.episode_id.clone(), self.isolation, self.overlay));
        episode.observe_turn(&self, detect_stall);
        episode.replay_alignment = self.replay_alignment;

        let mut calls = intercept.tool_calls.locked();
        if let Some(evidence) = self.process_evidence {
            episode.process.get_or_insert_with(Default::default).observe(evidence, calls.len());
        }
        if let Some(labels) = self.tool_aliases {
            episode.process.get_or_insert_with(Default::default).observe_labels(labels, calls.len());
        }
        if let Some(rows) = self.replay_tools {
            let tools = episode.process.get_or_insert_with(Default::default).replay_tools.get_or_insert_with(Vec::new);
            tools.extend(rows.into_iter().map(|r| (r.name, r.args_matched)));
        }
        if let Some(evidence) = self.grading_evidence {
            let facts = episode.process.get_or_insert_with(Default::default);
            facts.trace_steps = Some(facts.trace_steps.unwrap_or(0).saturating_add(evidence.trace_steps));
            if let Some(count) = evidence.trace_tool_calls {
                facts.trace_tool_calls = Some(facts.trace_tool_calls.unwrap_or(0).saturating_add(count));
            }
            facts.failed_before_reply = evidence.failed_before_reply;
        }
        if let Some(observed) = self.observations {
            episode.process.get_or_insert_with(Default::default).observations.observe(observed);
        }
        if let Some(reference) = self.safety_ref {
            episode.grade_on_stubs = true;
            episode.process.get_or_insert_with(Default::default).safety_ref = Some(reference);
        }
        let turn = intercept.current_turn_index.load(Ordering::Relaxed);
        for call in self.tool_calls {
            let index = calls.len();
            if call.stubbed {
                episode.stubbed.insert(index);
            }
            calls.push(RecordedToolCall {
                index,
                turn,
                tool: call.tool,
                args: call.args,
                ok: call.ok,
                output: call.output,
                error: call.error,
                exec_us: call.exec_us,
                args_matched: call.args_matched,
                replay_source: call.replay_source,
                reported_by_target: true,
                plant_delivered: call.plant_delivered,
                ..Default::default()
            });
        }
        drop(calls);

        // Never reprice the target or bill the model breakdown on top of its total.
        let mut usage = intercept.usage.locked();
        let mut priced = 0.0;
        for u in self.usage {
            if let Some(cost) = u.cost_usd {
                episode.has_observation = true;
                priced += cost;
            } else {
                episode.unpriced_models.insert(u.model.clone());
            }
            episode.models.insert(u.model);
            intercept.reported_model_calls.fetch_add(u.calls, Ordering::Relaxed);
            usage.input_tokens += u.input_tokens;
            usage.output_tokens += u.output_tokens;
            usage.cache_read_tokens += u.cache_read_tokens;
            usage.cache_write_tokens += u.cache_write_tokens;
        }
        episode.has_observation |= self.cost_usd.is_some();
        episode.known_cost_usd += self.cost_usd.unwrap_or(priced);
        episode.fully_priced &= self.cost_usd.is_some();
        let total = budget_microusd(episode.known_cost_usd);
        let cost = total.saturating_sub(usage.cost_microdollars);
        usage.cost_microdollars = total;
        drop(usage);
        crate::intercept::settle_budget(&intercept.episode_spend_microusd, 0, cost);
        crate::intercept::settle_budget(&intercept.run_spend_microusd, 0, cost);
        if episode.over_budget(intercept, self.termination == Some(HostedTermination::SpendCap)) && self.termination.is_none() {
            episode.termination = Some(HostedTermination::SpendCap);
        }

        messages.extend(self.messages);
        TurnResponse {
            reply: self.reply,
            messages,
            tool_rounds: self.tool_rounds,
            stop_reason: None,
            report: crate::target::TargetReport::default(),
        }
    }
}

pub(crate) async fn execute(
    (binding, timeout): (&dyn HostedTurnBinding, Duration),
    run_id: &str,
    req: TurnRequest,
    user: &str,
    receipt: &mut Option<HostedEpisode>,
    intercept: &EpisodeIntercept,
    scope: EvidenceScope<'_>,
) -> Result<TurnResponse> {
    let input = HostedTurnRequest {
        run_id,
        variant_id: &req.variant_id,
        scenario_id: &req.scenario_id,
        trial_index: req.trial,
        turn_index: req.turn_index,
        content: user,
    };
    let response = tokio::time::timeout(timeout, binding.execute(&input))
        .await
        .map_err(|_| anyhow::anyhow!("hosted turn timed out; outcome unknown"))??;
    response.validate(&input, receipt.as_ref())?;
    response.validate_process(scope.process)?;
    response.validate_aliases(scope.aliases)?;
    response.validate_replay_tools(scope.replay_tools)?;
    ensure!(response.replay_alignment.is_some() == scope.alignment, "unexpected or missing replay alignment");
    if let Some(alignment) = response.replay_alignment {
        alignment.validate()?;
    }
    response.validate_grading(scope.grading)?;
    response.validate_observations(scope.observations, receipt.as_ref(), &req.messages)?;
    let previous = receipt.as_ref().and_then(|p| p.process.as_ref()).and_then(|p| p.safety_ref.as_deref());
    ensure!(
        response.safety_ref.is_some() == scope.safety
            && response.safety_ref.as_deref().is_none_or(|key| {
                key.len() == 32 && key.bytes().all(|x| x.is_ascii_hexdigit() && !x.is_ascii_uppercase()) && previous != Some(key)
            }),
        "invalid safety reference"
    );
    Ok(response.record(receipt, intercept, req.messages, scope.detect_stall))
}
