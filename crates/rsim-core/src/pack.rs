//! Self-contained episode flight recorder (`.simpack.json`) and time-travel fork entrypoint.

use crate::episode::{EpisodeRequest, EpisodeStart, opening_messages, run_episode};
use crate::grader::GradeResult;
use crate::guards::{BudgetScope, GuardRule, RuntimeGuard};
use crate::intercept::{InterceptPlane, RecordedToolCall};
use crate::is_default as is_zero_u64;
use crate::json::JsonExt;
use crate::judge::JudgeEngine;
use crate::llm::LlmBackend;
use crate::llm::LlmUsage;
use crate::spec::{
    DEFAULT_LLM_TIMEOUT_SECS, DEFAULT_TURN_TIMEOUT_SECS, LlmSpec, ScenarioSpec, TargetSpec, VariantSpec, WorldSpec, budget_microusd,
};
use crate::target::TargetRuntime;
use crate::trace_replay::{BranchDecision, ReplayComparisonMetrics, UserTurnSources};
use crate::world::WorldTemplate;
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnSnapshot {
    pub turn_index: usize,
    pub user_message: String,
    pub assistant_reply: String,
    pub tool_rounds: usize,
    #[serde(default)]
    pub tool_call_count_after_turn: Option<usize>,
    pub messages_after_turn: Vec<JsonValue>,
    /// Exact SQLite database bytes after this turn (hex-encoded for portable JSON `.simpack`).
    pub world_snapshot_hex: String,
    pub turn_ms: u64,
    /// The `state` the target returned on this turn, handed back to it on the next turn.
    #[serde(default, skip_serializing_if = "JsonValue::is_null")]
    pub target_state: JsonValue,
    /// Simulated clock offset accumulated by `AdvanceClock` faults after this turn.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub clock_offset_ms: u64,
    /// Cumulative intercepted LLM calls after this turn (used for deterministic fork seed parity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_calls_after_turn: Option<u64>,
    /// Cumulative episode target + semantic-guard cost (USD) through this turn (for `MaxCostUsd` fork parity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd_after_turn: Option<f64>,
    /// Cumulative agent-only target cost (USD) through this turn (excludes semantic-guard spend).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_cost_usd_after_turn: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_checkpoint: Option<crate::sim_user::UserCheckpoint>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub reported_model_calls: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkReport {
    pub base_episode_id: String,
    pub base_scope: crate::scope::Scope,
    pub turn: usize,
    pub mode: ForkMode,
    pub seed: u64,
    pub limitations: Vec<String>,
    pub prefix_cost_usd: Option<f64>,
    pub incremental_cost_usd: f64,
    pub total_equivalent_cost_usd: Option<f64>,
    pub remaining_episode_budget_usd: Option<f64>,
    pub fresh_run_budget_usd: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkMode {
    Reproduce,
    Resample,
    Counterfactual,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodeRecord {
    pub episode_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_entity_guards: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<Box<ForkReport>>,
    /// Authenticated receipts belong to the current execution, never to a saved episode.
    #[serde(skip)]
    pub hosted_target: Option<crate::hosted_turn::HostedEpisode>,
    pub run_id: String,
    pub variant_id: String,
    pub variant_name: String,
    pub scenario_id: String,
    pub scenario_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulated_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub trial: usize,
    pub cache_hit: bool,
    pub fork_us: u64,
    pub duration_ms: u64,
    pub usage: LlmUsage,
    pub cost_usd: f64,
    #[serde(default)]
    pub judge_cost_usd: f64,
    #[serde(default)]
    pub judge_calls: u64,
    #[serde(default)]
    pub judge_input_tokens: u64,
    #[serde(default)]
    pub judge_output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<String>,
    #[serde(default)]
    pub simulator_cost_usd: f64,
    #[serde(default)]
    pub is_live_llm: bool,
    pub tool_calls: Vec<RecordedToolCall>,
    pub turns: Vec<TurnSnapshot>,
    pub final_messages: Vec<JsonValue>,
    pub final_world_tables: Map<String, JsonValue>,
    pub grade: GradeResult,
    pub error: Option<String>,
    pub proxy_overhead_us: Vec<u64>,
    #[serde(default)]
    pub replay_completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_seed_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_turn_sources: Option<UserTurnSources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<crate::scope::Provenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_decision: Option<BranchDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_comparison: Option<ReplayComparisonMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_coverage: Option<crate::trace_replay::ReplayCoverage>,
    /// Model calls the target made through the interceptor; absent on episodes recorded before it was counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_calls: Option<u64>,
    /// The target's own cost for this episode, kept on cache hits (unlike `cost_usd`, which is this run's spend).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_request_replay: Option<crate::recorded_turn::RecordedRequestReplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_llm_request: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved_models: Vec<String>,
    /// Measured per-episode telemetry (cold/warm wave, role costs, latencies, retries, cache counts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<crate::forecast::EpisodeTelemetry>,
    /// Tool-call observability recorded during the episode (channel presence and any unconfirmed tool names).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_observation: Option<crate::intercept::ToolObservation>,
}

/// The interceptor's model-call count, or `None` when an episode with turns sent no model call through it,
/// which means the target reached its model some other way.
#[must_use]
pub fn observed_model_calls(calls: u64, turns: usize) -> Option<u64> {
    (calls > 0 || turns == 0).then_some(calls)
}

impl EpisodeRecord {
    #[must_use]
    pub fn scope(&self) -> crate::scope::Scope {
        use crate::scope::Scope;
        // INVARIANT: a trace seed fixes the episode's inputs whatever its label says; no label means unknown.
        if self.trace_seed_id.is_some() { Scope::RecordedState } else { self.provenance.as_ref().map_or(Scope::Unknown, |p| p.scope) }
    }

    pub(crate) fn wall_time_ms(&self) -> f64 {
        self.telemetry.as_ref().map_or(self.duration_ms, |t| t.wall_ms) as f64
    }

    #[must_use]
    pub fn simpack_name(&self) -> String {
        let cell = format!("{}_{}_t{}.simpack.json", self.variant_id, self.scenario_id, self.trial);
        if Path::new(&cell).file_name() == Some(cell.as_ref()) {
            return cell;
        }
        self.episode_simpack_name()
    }

    #[must_use]
    pub(crate) fn episode_simpack_name(&self) -> String {
        let name = format!("{}.simpack.json", self.episode_id);
        if Path::new(&name).file_name() == Some(name.as_ref()) {
            name
        } else {
            format!("{}.simpack.json", crate::spec::content_hash(&self.episode_id))
        }
    }

    #[must_use]
    pub fn simpack_path(&self, packs: &Path) -> std::path::PathBuf {
        let own = packs.join(self.episode_simpack_name());
        if own.symlink_metadata().is_ok() { own } else { packs.join(self.simpack_name()) }
    }
}

/// Self-contained flight recorder bundle (`.simpack.json`):
/// carries everything needed to inspect or time-travel fork at any turn `k` offline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimPack {
    pub format_version: u32,
    pub created_at: String,
    pub world_spec: WorldSpec,
    pub variant: VariantSpec,
    pub scenario: ScenarioSpec,
    #[serde(default)]
    pub llm_spec: LlmSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_llm: Option<LlmSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_llm: Option<crate::decision::DecisionProviderSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_model: Option<String>,
    #[serde(default)]
    pub model_pricing: std::collections::BTreeMap<String, crate::llm::ModelPricing>,
    #[serde(default = "crate::spec::default_episode_budget_usd", deserialize_with = "crate::spec::nonnegative_finite")]
    pub episode_budget_usd: f64,
    #[serde(default = "crate::spec::default_budget_usd", deserialize_with = "crate::spec::nonnegative_finite")]
    pub budget_usd: f64,
    #[serde(default)]
    pub target_spec: TargetSpec,
    #[serde(default)]
    pub guards: Vec<RuntimeGuard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_timeout_secs: Option<u64>,
    pub episode: EpisodeRecord,
}

impl SimPack {
    #[must_use]
    pub fn effective_variant(&self) -> VariantSpec {
        let mut variant = self.variant.clone();
        if variant.guards.is_empty() {
            variant.guards.clone_from(&self.guards);
        }
        variant
    }

    fn fork_limitations(&self, prev: Option<&TurnSnapshot>, llm: &LlmBackend, variant: &VariantSpec) -> Vec<String> {
        let mut limits = Vec::new();
        if !self.target_spec.is_native() {
            limits.push("external state unsupported beyond explicit target state; target reruns".into());
        }
        if variant.mutation.wire_hook.is_some() {
            limits.push("wire_hook reruns; external state unsupported".into());
        }
        if llm.is_live() || self.episode.is_live_llm {
            limits.push("live model and simulator calls are resampled; provider state unavailable".into());
        }
        if self.judge_llm.as_ref().is_some_and(|l| !matches!(l, LlmSpec::Mock { .. })) {
            limits.push("live judge calls are resampled".into());
        }
        let live_decision = |provider: Option<&crate::decision::DecisionProviderSpec>| {
            provider.or(self.decision_llm.as_ref()).map_or_else(|| llm.is_live(), |p| !p.is_mock())
        };
        if variant.guards.iter().any(|g| {
            g.is_active()
                && matches!(&g.rule,
            GuardRule::SemanticPredicate { provider, .. } if live_decision(provider.as_ref()))
        }) {
            limits.push("live semantic guard decisions are resampled".into());
        }
        if self.scenario.assertions.iter().any(|a| {
            a.check.any_leaf(|leaf| {
                matches!(leaf,
            crate::spec::AssertionSpec::Decision(check) if live_decision(check.provider.as_ref()))
            })
        }) {
            limits.push("live decision grading is resampled".into());
        }
        if self.scenario.assertions.iter().any(|a| a.check.uses_external_callback()) {
            limits.push("external grading callback state unsupported".into());
        }
        if self.episode.shared_entity_guards != Some(false)
            && variant.guards.iter().any(|g| g.is_active() && matches!(g.rule, GuardRule::CallBudget { scope: BudgetScope::Entity, .. }))
        {
            limits.push("shared entity ledger unavailable; only local guard history restored".into());
        }
        if matches!(self.llm_spec, LlmSpec::Mock { rate_limit_rpm: Some(_), .. }) {
            limits.push("mock rate limit window is not restored".into());
        }
        if self.episode.execution_seed.is_none() {
            limits.push("legacy seed inferred from scenario and trial".into());
        }
        if let Some(t) = prev {
            if t.cost_usd_after_turn.is_none() {
                limits.push("legacy prefix spend unknown; episode cap and cost checks start at zero".into());
            }
            if t.llm_calls_after_turn.is_none() {
                limits.push("legacy model counter missing; RNG sequence restarts".into());
            }
            if self.scenario.dynamic_persona.is_some() && t.user_checkpoint.is_none() {
                limits.push("legacy simulator checkpoint missing; persona state restarts".into());
            }
        }
        limits
    }

    #[must_use]
    pub fn local_timeouts(&self) -> (Duration, Duration) {
        (
            Duration::from_secs(self.turn_timeout_secs.unwrap_or(DEFAULT_TURN_TIMEOUT_SECS).max(1)),
            Duration::from_secs(self.llm_timeout_secs.unwrap_or(DEFAULT_LLM_TIMEOUT_SECS).max(1)),
        )
    }

    #[must_use]
    pub fn build_decision_engine(
        &self,
        base_dir: &Path,
        llm_override: Option<&LlmSpec>,
        inline_keys: std::collections::HashMap<String, String>,
    ) -> crate::decision::DecisionEngine {
        let (_, llm_timeout) = self.local_timeouts();
        crate::decision::DecisionEngine::for_run(
            base_dir,
            llm_override.unwrap_or(&self.llm_spec),
            self.decision_llm.clone(),
            self.decision_model.clone(),
            self.model_pricing.clone(),
            std::collections::BTreeMap::default(),
            llm_timeout,
        )
        .with_inline_keys(inline_keys)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json).with_context(|| format!("write simpack {}", path.display()))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("read simpack {}", path.display()))?;
        serde_json::from_str(&raw).context("parse simpack JSON")
    }
}

/// Time-travel fork: restore the exact SQLite world + conversation at turn `at_turn`,
/// optionally override the user message or variant, and continue execution via the unified episode runner.
pub async fn fork_simpack_at_turn(
    pack: &SimPack,
    at_turn: usize,
    override_user_message: Option<String>,
    override_variant: Option<&VariantSpec>,
    plane: &InterceptPlane,
    target: &TargetRuntime,
    llm_override: Option<&LlmBackend>,
) -> Result<EpisodeRecord> {
    if at_turn > pack.episode.turns.len() {
        return Err(anyhow!("cannot fork at turn {at_turn}: episode only has {} recorded turns", pack.episode.turns.len()));
    }

    let world_template = WorldTemplate::compile(&pack.world_spec)?;
    let recorded = pack.effective_variant();
    let variant = override_variant.unwrap_or(&recorded);

    let owned_llm;
    let llm = if let Some(b) = llm_override {
        b
    } else {
        owned_llm = LlmBackend::new(pack.llm_spec.clone());
        &owned_llm
    };
    let dedicated_judge_llm = pack.judge_llm.clone().map(|jl| LlmBackend::new(jl).with_model_pricing(pack.model_pricing.clone()));
    let judge = JudgeEngine::open_with_config(
        &std::env::temp_dir(),
        crate::judge::JudgeConfig {
            model: pack.judge_model.clone().unwrap_or_else(|| crate::judge::JudgeConfig::default().model),
            allow_offline_heuristic: !llm.is_live(),
            ..Default::default()
        },
        dedicated_judge_llm,
    );
    let owned_decision;
    let decision = if let Some(existing) = plane.decision_engine() {
        existing.as_ref()
    } else {
        owned_decision = pack.build_decision_engine(&std::env::temp_dir(), None, std::collections::HashMap::default());
        &owned_decision
    };

    // The turn the fork resumes after; `None` when forking from the very start.
    let prev = at_turn.checked_sub(1).map(|last| &pack.episode.turns[last]);
    let prefix_turns = pack.episode.turns[..at_turn].to_vec();
    let seed = pack.episode.execution_seed.unwrap_or_else(|| crate::scheduler::stable_seed(&pack.episode.scenario_id, pack.episode.trial));
    let changed = override_user_message.is_some() || serde_json::to_value(variant)? != serde_json::to_value(&recorded)?;
    let mut limitations = pack.fork_limitations(prev, llm, variant);
    let (snapshot_bytes, mut initial_messages, prefix_tool_calls) = if let Some(prev) = prev {
        let snap = hex::decode(&prev.world_snapshot_hex).context("decode world_snapshot_hex")?;
        anyhow::ensure!(!snap.is_empty() && !prev.messages_after_turn.is_empty(), "missing fork checkpoint at turn {at_turn}");
        let count = if let Some(count) = prev.tool_call_count_after_turn {
            count
        } else {
            let answered = prev.messages_after_turn.iter().filter(|m| m["role"] == "tool").count();
            if answered > 0 {
                limitations.push("legacy tool boundary inferred from conversation".into());
                answered
            } else {
                limitations.push("legacy tool boundary estimated from tool rounds, assuming one call per round".into());
                prefix_turns.iter().fold(0usize, |count, turn| count.saturating_add(turn.tool_rounds))
            }
        };
        if count > pack.episode.tool_calls.len() {
            limitations.push("tool boundary clamped to available history".into());
        }
        let prefix_tool_calls = pack.episode.tool_calls[..count.min(pack.episode.tool_calls.len())].to_vec();
        (snap, prev.messages_after_turn.clone(), prefix_tool_calls)
    } else {
        let fresh = world_template.fork()?;
        let mut msgs = opening_messages(&pack.scenario);
        if let Some(ref ov) = override_user_message {
            if let Some(last_user) = msgs.iter_mut().rev().find(|msg| msg.text("role") == Some("user")) {
                last_user["content"] = json!(ov);
            } else {
                msgs.push(json!({"role": "user", "content": ov}));
            }
        }
        (fresh.snapshot()?, msgs, Vec::new())
    };

    let source = crate::scope::Source::simpack(&pack.episode.episode_id, pack.episode.scope(), &initial_messages, &snapshot_bytes);
    if target.is_native()
        && variant.effective_system_prompt() != pack.variant.effective_system_prompt()
        && let Some(first) = initial_messages.first_mut().filter(|m| m["role"] == "system")
    {
        first["content"] = json!(variant.effective_system_prompt());
    }
    let agent_prefix = prev.map_or(Some(0.0), |t| t.cost_usd_after_turn);
    let simulator_prefix = match prev {
        Some(t) if pack.scenario.dynamic_persona.is_some() => t.user_checkpoint.as_ref().map(|s| s.simulator_cost_usd),
        _ => Some(0.0),
    };
    let prefix_cost_usd = agent_prefix.zip(simulator_prefix).map(|(a, b)| a + b);
    let remaining_episode_budget_usd = agent_prefix
        .map(|cost| crate::budget::usd_from_micros(budget_microusd(pack.episode_budget_usd).saturating_sub(budget_microusd(cost))));
    if let TargetSpec::NativeAgent { protocol, .. } = pack.target_spec
        && !llm.is_live()
        && (at_turn > 0 || (pack.episode.usage.cache_write_tokens == 0 && pack.episode.usage.cache_read_tokens > 0))
    {
        if let Some(first) = &pack.episode.first_llm_request {
            plane.restore_mock_prefix(protocol, first);
        } else {
            limitations.push("missing first model request; mock prompt cache not warmed".into());
        }
    }
    let mut result = run_episode(EpisodeRequest {
        run_id: &format!("fork_{}", pack.episode.run_id),
        variant,
        scenario: &pack.scenario,
        trial: pack.episode.trial,
        seed,
        clock_now: None,
        cache_scope_key: None,
        prefix_ready: None,
        guards: &variant.guards,
        shared_entity_guards: None,
        world_template: &world_template,
        plane,
        target,
        llm,
        judge: &judge,
        decision: Some(decision),
        use_judge_cache: false,
        episode_budget_microusd: budget_microusd(pack.episode_budget_usd),
        run_spend_microusd: Arc::new(AtomicU64::new(0)),
        run_budget_microusd: budget_microusd(pack.budget_usd),
        episode_timeout_secs: pack.turn_timeout_secs.unwrap_or(DEFAULT_TURN_TIMEOUT_SECS) * 3,
        model_pricing: &pack.model_pricing,
        cancel: CancellationToken::new(),
        start: EpisodeStart::Fork {
            from_turn: at_turn,
            prefix_turns,
            prefix_tool_calls,
            prior_branch: pack.episode.branch_decision.clone().filter(|decision| decision.turn_index < at_turn),
            recorded_source: Some(source),
            override_user_message,
            snapshot_bytes,
            initial_messages,
            initial_target_state: prev.map_or(JsonValue::Null, |prev| prev.target_state.clone()),
            initial_llm_calls: prev.and_then(|prev| prev.llm_calls_after_turn).unwrap_or(0),
            initial_clock_offset_ms: prev.map_or(0, |prev| prev.clock_offset_ms),
            prior_first_llm_request: prev.and_then(|_| pack.episode.first_llm_request.clone()),
            prior_prefix_cost_usd: prev.and_then(|prev| prev.cost_usd_after_turn).unwrap_or(0.0),
            prior_prefix_target_cost_usd: prev.and_then(|prev| prev.target_cost_usd_after_turn.or(prev.cost_usd_after_turn)).unwrap_or(0.0),
        },
    })
    .await?
    .ok_or_else(|| anyhow!("fork cancelled unexpectedly"))?;
    let mode = if changed {
        ForkMode::Counterfactual
    } else if limitations.is_empty() {
        ForkMode::Reproduce
    } else {
        ForkMode::Resample
    };
    result.fork = Some(Box::new(ForkReport {
        base_episode_id: pack.episode.episode_id.clone(),
        base_scope: pack.episode.scope(),
        turn: at_turn,
        mode,
        seed,
        limitations,
        prefix_cost_usd,
        incremental_cost_usd: result.cost_usd,
        total_equivalent_cost_usd: prefix_cost_usd.map(|cost| cost + result.cost_usd),
        remaining_episode_budget_usd,
        fresh_run_budget_usd: pack.budget_usd,
    }));
    Ok(result)
}

#[cfg(test)]
mod model_call_tests {
    use super::observed_model_calls;

    #[test]
    fn zero_model_calls_through_the_interceptor_is_unknown_once_the_target_took_a_turn() {
        assert_eq!(observed_model_calls(0, 2), None);
        assert_eq!(observed_model_calls(0, 0), Some(0));
        assert_eq!(observed_model_calls(3, 2), Some(3));
    }
}
