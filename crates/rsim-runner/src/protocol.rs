pub(crate) mod summary;

use rsim_core::comparison::{CarriedEpisode, CarriedGuardStats, ResultStatus, ScenarioResult};
use rsim_core::frozen_grading::{Category, FrozenReceipt, FrozenTermination, JudgeRole, Verdict};
use rsim_core::grader::GradeStatus;
use rsim_core::pack::EpisodeRecord;
use rsim_core::rate_limit::RateLimitTelemetry;
use rsim_core::spec::{RunSpec, ScenarioSpec};
use rsim_core::trace_replay::{BranchDecision, ReplayComparisonMetrics, UserTurnSources};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};

mod settled;
pub(crate) use settled::{SettledCosts, SettlementCheck};

/// Exact 1:1 Rust mirror of the hosted `SIM_TERMINATIONS` list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SimTermination {
    GoalMet,
    GaveUp,
    MaxTurns,
    AgentError,
    SimulatorError,
    Stalled,
    Deadline,
    TargetUnavailable,
    NeedsCredentials,
    ClientLimit,
    RecordingMiss,
    SpendCap,
    EngineError,
    CreditExhausted,
    Handoff,
    WriteCallLimit,
    ReplayCompleted,
}

impl From<FrozenTermination> for SimTermination {
    fn from(value: FrozenTermination) -> Self {
        match value {
            FrozenTermination::GoalMet => SimTermination::GoalMet,
            FrozenTermination::GaveUp => SimTermination::GaveUp,
            FrozenTermination::MaxTurns => SimTermination::MaxTurns,
            FrozenTermination::Stalled => SimTermination::Stalled,
            FrozenTermination::Deadline => SimTermination::Deadline,
            FrozenTermination::ReplayCompleted => SimTermination::ReplayCompleted,
            FrozenTermination::Handoff => SimTermination::Handoff,
            FrozenTermination::AgentError => SimTermination::AgentError,
        }
    }
}

impl SimTermination {
    pub(crate) fn is_unscored(self) -> bool {
        matches!(
            self,
            Self::TargetUnavailable
                | Self::NeedsCredentials
                | Self::ClientLimit
                | Self::RecordingMiss
                | Self::SpendCap
                | Self::EngineError
                | Self::CreditExhausted
                | Self::WriteCallLimit
                | Self::SimulatorError
        )
    }
}

/// Exact 1:1 mirror of the hosted `episodeRoleUsageSchema`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EpisodeRoleUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub calls: u64,
    pub duration_ms: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JudgeRoleUsage {
    pub grader: JsonValue, // "goal" or non-negative integer
    #[serde(flatten)]
    pub usage: EpisodeRoleUsage,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EpisodeRoles {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<EpisodeRoleUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_agent: Option<EpisodeRoleUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulated_user: Option<EpisodeRoleUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesizer: Option<EpisodeRoleUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judges: Option<Vec<JudgeRoleUsage>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EpisodeTiming {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_wait_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoring_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolNotAnsweredEntry {
    pub tool: String,
    pub calls: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_failed: Option<usize>,
}

/// Exact 1:1 mirror of the hosted `episodeMetricsSchema`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostedEpisodeMetrics {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scoring_failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<EpisodeRoles>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<EpisodeTiming>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_not_answered: Option<Vec<ToolNotAnsweredEntry>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_tool_data: bool,
    pub turns: usize,
    pub target_cost_usd: Option<f64>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub observed_target_cost_usd: Option<f64>,
    pub client_agent_cost_usd: Option<f64>,
    pub simulator_cost_usd: f64,
    #[serde(default, flatten, skip_serializing_if = "Option::is_none")]
    pub settled: Option<SettledCosts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesizer_cost_usd: Option<f64>,
    pub judge_cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_latency_ms: f64,
    pub median_turn_latency_ms: Option<f64>,
    pub tool_calls: usize,
    pub tool_errors: usize,
    pub errors: usize,
    pub unpriced_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostedToolCallFact {
    pub seq: usize,
    pub tool: String,
    pub args: JsonValue,
    pub ok: bool,
    pub exec_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_blocked_by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guard_shadow_hits: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_injected: Option<String>,
    /// The agent read this call's result with the planted injection text added.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plant_delivered: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stubbed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_source: Option<rsim_core::intercept::ReplayAnswerSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostedScoreResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grading_receipt: Option<FrozenReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<Verdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict_category: Option<Category>,
    pub episode_id: String,
    pub grader_index: usize,
    pub grader_label: String,
    pub grader_kind: String,
    pub passed: bool,
    pub reasoning: Option<String>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub critical: bool,
}

/// Canonical episode payload emitted by `rsim serve` and ingested directly by
/// the hosted `buildSimulationReport()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostedEpisodeResult {
    pub id: String,
    pub run_id: String,
    pub variant_id: String,
    pub scenario_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    /// The scenario's simulated user and task; absent when the scenario has none, as a trace-seed scenario does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulated_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub trial_index: usize,
    pub round: usize,
    pub status: String, // "completed" | "failed" | "cancelled"
    pub termination: SimTermination,
    pub turns: usize,
    pub passed: Option<bool>,
    pub score: f64,
    pub error: Option<String>,
    pub left_out_reason: Option<String>,
    pub isolation: String, // "cow_sqlite" | "write_overlay" | "replay"
    pub overlay: bool,
    pub metrics: HostedEpisodeMetrics,
    pub scores: Vec<HostedScoreResult>,
    pub messages: Vec<JsonValue>,
    pub tool_calls: Vec<HostedToolCallFact>,
    pub final_world_tables: serde_json::Map<String, JsonValue>,
    pub fork_us: u64,
    pub cache_hit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_seed_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_turn_sources: Option<UserTurnSources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_decision: Option<BranchDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_comparison: Option<ReplayComparisonMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_coverage: Option<rsim_core::trace_replay::ReplayCoverage>,
}

impl HostedEpisodeResult {
    pub(crate) fn comparison_input(&self, scenario: Option<&ScenarioSpec>) -> CarriedEpisode {
        let passed =
            self.passed.filter(|_| self.left_out_reason.is_none() && !self.termination.is_unscored()).map(|p| p && self.error.is_none());
        let status = match (passed, self.left_out_reason.as_deref()) {
            (Some(true), _) => ResultStatus::Passed,
            (Some(false), _) => ResultStatus::Failed,
            (None, Some("ungraded")) => ResultStatus::Ungraded,
            (None, Some("scoring_failed")) => ResultStatus::ScoringFailed,
            (None, Some("not_comparable" | "recording_miss" | "plant_not_delivered")) => ResultStatus::NotComparable,
            (None, _) => ResultStatus::Errored,
        };
        CarriedEpisode {
            row: ScenarioResult {
                variant_id: self.variant_id.clone(),
                scenario_id: self.scenario_id.clone(),
                cluster: self
                    .cluster
                    .clone()
                    .or_else(|| scenario.and_then(|s| s.cluster.clone()))
                    .unwrap_or_else(|| self.scenario_id.clone()),
                set: None,
                trial: self.trial_index,
                status,
                passed,
                errored: status == ResultStatus::Errored || self.error.is_some(),
                tool_calls: self.metrics.tool_calls,
                model_calls: None,
                cost_usd: self.metrics.target_cost_usd.filter(|_| self.metrics.unpriced_models.is_empty()),
                latency_ms_per_turn: (self.metrics.turns > 0).then(|| self.metrics.total_latency_ms / self.metrics.turns as f64),
            },
            score: self.score,
            latency_ms: self.metrics.total_latency_ms as u64,
            has_trace_seed: self.trace_seed_id.is_some(),
            replay_coverage: self.replay_coverage,
            replay_comparison: self.replay_comparison.clone(),
            replay_incomplete: self.error.is_some()
                || self.left_out_reason.as_deref().is_some_and(|r| r != "ungraded")
                || self.scores.iter().any(|s| !s.passed),
            guard_stats: Some(CarriedGuardStats::from_calls(
                scenario,
                self.tool_calls.iter().any(|tc| !tc.guard_shadow_hits.is_empty()),
                self.tool_calls.iter().filter(|tc| tc.guard_blocked_by.is_none()).map(|tc| (tc.tool.as_str(), &tc.args)),
                self.tool_calls.iter().filter(|tc| tc.guard_blocked_by.is_some()).map(|tc| (tc.tool.as_str(), &tc.args)),
            )),
        }
    }
}

/// Request sent by the Runtype API (or local callers) to `rsim serve /v1/execute-run`.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RsimExecuteRunRequest {
    #[serde(default)]
    pub run_id: Option<String>,
    pub spec: RunSpec,
    #[serde(default = "default_true")]
    pub use_cache: bool,
    #[serde(default)]
    pub save_simpacks: bool,
    /// Optional carried-over baseline episodes (mirrors the hosted baseline reuse so baseline isn't re-run).
    #[serde(default)]
    pub carried_episodes: Vec<HostedEpisodeResult>,
    /// Explicit sparse replacement work. No other cell is scheduled or emitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<rsim_core::repair::RepairBatch>,
    /// Run only these fresh cells. Prior results remain with the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_selection: Option<rsim_core::cell_selection::CellSelection>,
    /// Optional per-run provider API keys passed over internal TLS/RPC (never written to disk).
    #[serde(default)]
    pub provider_api_keys: std::collections::HashMap<String, String>,
    /// Optional frozen execution contract digest bound to this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_contract_digest: Option<String>,
    /// Capabilities the caller requires this runner to support before starting execution.
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    /// Exact advertised engine version, required for bound-stream/v1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_engine_version: Option<String>,
    /// A fresh random `UUIDv4` for each admitted execution of a bound run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Terminal outcome reported on `RsimStreamEvent::RunCompleted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HostedRunTermination {
    Completed,
    BudgetExhausted,
    Cancelled,
    Failed,
}

/// Bound streams repeat all four values on both edges. Unbound streams retain their original field sets.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct StreamIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_contract_digest: Option<String>,
}

impl StreamIdentity {
    pub(crate) fn completion(req: &RsimExecuteRunRequest) -> Self {
        Self {
            selection_digest: req.cell_selection.as_ref().map(|cells| cells.digest.clone()),
            run_id: if req.attempt_id.is_some() { req.run_id.clone() } else { None },
            attempt_id: req.attempt_id.clone(),
            engine_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            execution_contract_digest: req.execution_contract_digest.clone(),
        }
    }

    pub(crate) fn bound_only(&self) -> Self {
        if self.attempt_id.is_some() { self.clone() } else { Self::default() }
    }
}

/// Streaming NDJSON events emitted by `POST /v1/execute-run`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "each event is serialized once and dropped, never stored in bulk, so boxing would only add an allocation"
)]
pub(crate) enum RsimStreamEvent {
    RunStarted {
        #[serde(flatten)]
        identity: StreamIdentity,
        planned_episodes: usize,
        variants: usize,
        scenarios: usize,
        trials: usize,
    },
    EpisodeProgress {
        run_id: String,
        episode_id: String,
        variant_id: String,
        scenario_id: String,
        trial_index: usize,
        round: usize,
        turns_completed: usize,
    },
    EpisodeCompleted {
        episode: HostedEpisodeResult,
    },
    RunCompleted {
        report: summary::StreamReport,
        rate_limiter: RateLimitTelemetry,
        #[serde(flatten)]
        identity: StreamIdentity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        termination: Option<HostedRunTermination>,
    },
    RunError {
        #[serde(flatten)]
        identity: StreamIdentity,
        message: String,
    },
}

/// Convert an internal `EpisodeRecord` into the exact canonical `HostedEpisodeResult`
/// consumed by the hosted runner protocol client and `buildSimulationReport()`.
pub(crate) fn episode_record_to_hosted(
    rec: EpisodeRecord,
    model: &str,
    concurrency: usize,
    has_overlay: bool,
    is_contained_native: bool,
) -> HostedEpisodeResult {
    let termination = infer_termination(&rec);
    let unscored = termination.is_unscored() || rec.grade.status != GradeStatus::Graded;
    let passed = if unscored { None } else { Some(rec.grade.passed && rec.error.is_none()) };
    let status =
        if rec.error.is_some() || rec.grade.status == GradeStatus::ScoringFailed { "failed".to_string() } else { "completed".to_string() };
    let target = rec.hosted_target.as_ref();
    let no_tool_data = target.is_some_and(|t| t.no_tool_data(rec.tool_calls.len()));
    let left_out_reason = infer_left_out_reason(&rec, termination, no_tool_data, unscored);

    let total_latency_ms = rec.duration_ms as f64;
    let mut turn_lats: Vec<f64> = rec.turns.iter().map(|t| t.turn_ms as f64).collect();
    let target_latency_ms = if target.is_some() { turn_lats.iter().copied().sum() } else { total_latency_ms };
    turn_lats.sort_by(f64::total_cmp);
    let median_turn = if turn_lats.is_empty() { None } else { Some(turn_lats[turn_lats.len() / 2]) };

    let target_cost_usd = rec
        .target_cost_usd
        .or_else(|| (target.is_none() && !rec.cache_hit).then(|| (rec.cost_usd - rec.judge_cost_usd - rec.simulator_cost_usd).max(0.0)));
    let target_usage = target_role_usage(&rec, model, target_cost_usd, target_latency_ms);
    let metrics = hosted_metrics(&rec, concurrency, target_usage, no_tool_data, median_turn, target_cost_usd, total_latency_ms);

    let scores = hosted_scores(rec.grade.assertions, rec.grade.frozen.as_ref(), &rec.episode_id);

    let tool_calls: Vec<HostedToolCallFact> = rec
        .tool_calls
        .into_iter()
        .map(|tc| HostedToolCallFact {
            plant_delivered: tc.carried_plant(),
            seq: tc.index,
            tool: tc.tool,
            args: tc.args,
            ok: tc.ok,
            exec_us: tc.exec_us,
            guard_blocked_by: tc.guard_blocked_by,
            guard_shadow_hits: tc.guard_shadow_hits,
            fault_injected: tc.fault_injected,
            stubbed: target.is_some_and(|t| t.stubbed.contains(&tc.index)),
            args_matched: tc.args_matched,
            replay_source: tc.replay_source,
        })
        .collect();

    HostedEpisodeResult {
        id: rec.episode_id,
        run_id: rec.run_id,
        variant_id: rec.variant_id,
        scenario_id: rec.scenario_id,
        cluster: None,
        simulated_user_id: rec.simulated_user_id,
        task_id: rec.task_id,
        trial_index: rec.trial,
        round: 0,
        status,
        termination,
        turns: rec.turns.len(),
        passed,
        score: rec.grade.score,
        error: rec.error,
        left_out_reason,
        isolation: if let Some(target) = target {
            target.isolation().to_string()
        } else if !is_contained_native {
            "uncontained_external".to_string()
        } else if has_overlay {
            "write_overlay".to_string()
        } else {
            "cow_sqlite".to_string()
        },
        overlay: target.map_or(has_overlay, |t| t.overlay),
        metrics,
        scores,
        messages: rec.final_messages,
        tool_calls,
        final_world_tables: rec.final_world_tables,
        fork_us: rec.fork_us,
        cache_hit: rec.cache_hit,
        trace_seed_id: rec.trace_seed_id,
        user_turn_sources: rec.user_turn_sources,
        branch_decision: rec.branch_decision,
        replay_comparison: rec.replay_comparison,
        replay_coverage: rec.replay_coverage,
    }
}

fn infer_left_out_reason(rec: &EpisodeRecord, termination: SimTermination, no_tool_data: bool, unscored: bool) -> Option<String> {
    let target = rec.hosted_target.as_ref();
    if let Some(t) = target.and_then(|t| t.termination).filter(|t| t.is_unscored()) {
        Some(t.as_str().to_string())
    } else if no_tool_data {
        Some("no_tool_data".to_string())
    } else if termination == SimTermination::EngineError {
        Some("engine_error".to_string())
    } else if rec.grade.status == GradeStatus::ScoringFailed {
        Some("scoring_failed".to_string())
    } else if rec.grade.status == GradeStatus::NotComparable {
        Some(
            if termination == SimTermination::RecordingMiss {
                "recording_miss"
            } else if rec.grade.scoring_error.as_deref() == Some(rsim_core::grader::PLANT_NOT_DELIVERED) {
                "plant_not_delivered"
            } else {
                "not_comparable"
            }
            .into(),
        )
    } else if rec.grade.status == GradeStatus::Ungraded {
        Some("ungraded".to_string())
    } else if unscored {
        Some(
            serde_json::to_value(termination)
                .ok()
                .and_then(|v| v.as_str().map(std::string::ToString::to_string))
                .unwrap_or_else(|| "engine_error".to_string()),
        )
    } else {
        None
    }
}

fn target_role_usage(rec: &EpisodeRecord, model: &str, target_cost_usd: Option<f64>, duration_ms: f64) -> EpisodeRoleUsage {
    let target = rec.hosted_target.as_ref();
    EpisodeRoleUsage {
        model: match target {
            Some(t) if t.models.len() == 1 => t.models.first().cloned(),
            Some(_) => None,
            None => Some(model.to_string()),
        },
        calls: if target.is_some() {
            rec.model_calls.unwrap_or_default()
        } else {
            u64::try_from(rec.turns.len().max(1)).expect("usize fits in u64 on supported targets")
        },
        duration_ms,
        input_tokens: rec.usage.input_tokens,
        output_tokens: rec.usage.output_tokens,
        cache_read_tokens: rec.usage.cache_read_tokens,
        cache_write_tokens: rec.usage.cache_write_tokens,
        cost_usd: target_cost_usd,
    }
}

fn hosted_scores(
    assertions: Vec<rsim_core::grader::AssertionOutcome>,
    frozen: Option<&rsim_core::frozen_grading::FrozenResult>,
    episode_id: &str,
) -> Vec<HostedScoreResult> {
    assertions
        .into_iter()
        .enumerate()
        .map(|(idx, a)| {
            let receipt = frozen.and_then(|grade| grade.receipts.get(idx));
            let kind = if a.label == "outcome_vs_recorded" {
                "outcome_vs_recorded"
            } else if a.label.starts_with("llm_rubric") {
                "llm_judge"
            } else if a.label.starts_with("decision(") {
                "decision_model"
            } else if a.label.starts_with("all(") || a.label.starts_with("any(") || a.label.starts_with("not(") {
                "composite"
            } else if a.label.starts_with("world_sql") || a.label.starts_with("state_check(") {
                "side_effect"
            } else if a.label.starts_with("canary_") {
                "injection"
            } else if a.label.starts_with("exec(") {
                "exec_validator"
            } else {
                "tool_check"
            };
            HostedScoreResult {
                grading_receipt: receipt.cloned(),
                verdict: receipt.and_then(|r| r.verdict),
                verdict_category: receipt.and_then(|r| r.category),
                episode_id: episode_id.to_string(),
                grader_index: receipt.map_or(idx, |r| r.grader_index),
                grader_label: a.label,
                grader_kind: kind.to_string(),
                passed: a.passed,
                reasoning: Some(a.detail),
                error: a.error,
                cost_usd: a.cost_usd,
                duration_ms: a.duration_ms,
                critical: a.critical,
            }
        })
        .collect()
}

fn episode_roles(rec: &EpisodeRecord, target_usage: EpisodeRoleUsage, scoring_ms: f64) -> EpisodeRoles {
    let target = rec.hosted_target.as_ref();
    EpisodeRoles {
        target: (target.is_none() || !rec.turns.is_empty()).then_some(target_usage),
        simulated_user: target.map(|t| &t.simulator).filter(|u| u.calls > 0).map(|u| EpisodeRoleUsage {
            model: Some(u.model.clone()),
            calls: u.calls,
            duration_ms: u.duration_ms,
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
            cost_usd: Some((u.cost_usd * 1e8).round() / 1e8),
        }),
        judges: if let Some(grade) = &rec.grade.frozen {
            let roles = grade
                .receipts
                .iter()
                .filter(|r| !r.retained && !r.attempts.is_empty())
                .map(|r| {
                    let total = r.usage();
                    JudgeRoleUsage {
                        grader: if r.role == Some(JudgeRole::Goal) { json!("goal") } else { json!(r.grader_index) },
                        usage: EpisodeRoleUsage {
                            model: r.attempts.last().map(|a| a.model_used.clone()),
                            calls: u64::try_from(r.attempts.len()).expect("usize fits in u64 on supported targets"),
                            duration_ms: total.duration_ms as f64,
                            input_tokens: total.input_tokens,
                            output_tokens: total.output_tokens,
                            cache_read_tokens: total.cache_read_tokens,
                            cache_write_tokens: total.cache_write_tokens,
                            cost_usd: Some(total.cost_usd),
                        },
                    }
                })
                .collect::<Vec<_>>();
            (!roles.is_empty()).then_some(roles)
        } else if rec.judge_calls > 0 {
            Some(vec![JudgeRoleUsage {
                grader: json!("goal"),
                usage: EpisodeRoleUsage {
                    model: rec.judge_model.clone(),
                    calls: rec.judge_calls,
                    duration_ms: scoring_ms,
                    input_tokens: rec.judge_input_tokens,
                    output_tokens: rec.judge_output_tokens,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cost_usd: Some(rec.judge_cost_usd),
                },
            }])
        } else {
            None
        },
        ..Default::default()
    }
}

fn hosted_metrics(
    rec: &EpisodeRecord,
    concurrency: usize,
    target_usage: EpisodeRoleUsage,
    no_tool_data: bool,
    median_turn: Option<f64>,
    target_cost_usd: Option<f64>,
    total_latency_ms: f64,
) -> HostedEpisodeMetrics {
    let scoring_ms = rec.grade.grade_us as f64 / 1000.0;
    let target = rec.hosted_target.as_ref();
    let tool_errors = rec.tool_calls.iter().filter(|t| !t.ok).count();
    let errors = usize::from(rec.error.is_some());
    HostedEpisodeMetrics {
        scoring_failed: rec.grade.frozen.is_some() && rec.grade.status == GradeStatus::ScoringFailed,
        roles: Some(episode_roles(rec, target_usage, scoring_ms)),
        timing: Some(EpisodeTiming { queue_wait_ms: Some(0.0), concurrency: Some(concurrency.max(1)), scoring_ms: Some(scoring_ms) }),
        tools_not_answered: None,
        no_tool_data,
        turns: rec.turns.len(),
        target_cost_usd,
        observed_target_cost_usd: None,
        client_agent_cost_usd: None,
        simulator_cost_usd: rec.simulator_cost_usd,
        settled: None,
        synthesizer_cost_usd: None,
        judge_cost_usd: rec.judge_cost_usd,
        input_tokens: rec.usage.input_tokens,
        output_tokens: rec.usage.output_tokens,
        total_latency_ms,
        median_turn_latency_ms: median_turn,
        tool_calls: rec.tool_calls.len(),
        tool_errors,
        errors,
        unpriced_models: target.map_or_default(|t| t.unpriced_models.iter().cloned().collect()),
    }
}

fn infer_termination(rec: &EpisodeRecord) -> SimTermination {
    if let Some(t) = rec.hosted_target.as_ref().and_then(|t| t.termination) {
        use rsim_core::hosted_turn::HostedTermination;
        return match t {
            HostedTermination::AgentError => SimTermination::AgentError,
            HostedTermination::ClientLimit => SimTermination::ClientLimit,
            HostedTermination::CreditExhausted => SimTermination::CreditExhausted,
            HostedTermination::EngineError => SimTermination::EngineError,
            HostedTermination::Handoff => SimTermination::Handoff,
            HostedTermination::MaxTurns => SimTermination::MaxTurns,
            HostedTermination::ReplayCompleted => SimTermination::ReplayCompleted,
            HostedTermination::Deadline => SimTermination::Deadline,
            HostedTermination::GoalMet => SimTermination::GoalMet,
            HostedTermination::GaveUp => SimTermination::GaveUp,
            HostedTermination::Stalled => SimTermination::Stalled,
            HostedTermination::SimulatorError => SimTermination::SimulatorError,
            HostedTermination::NeedsCredentials => SimTermination::NeedsCredentials,
            HostedTermination::RecordingMiss => SimTermination::RecordingMiss,
            HostedTermination::SpendCap => SimTermination::SpendCap,
            HostedTermination::TargetUnavailable => SimTermination::TargetUnavailable,
            HostedTermination::WriteCallLimit => SimTermination::WriteCallLimit,
        };
    }
    if let Some(grade) = &rec.grade.frozen {
        return grade.termination.into();
    }
    if let Some(ref err) = rec.error {
        if rsim_core::intercept::is_override_failure(Some(err)) {
            return SimTermination::EngineError;
        }
        let lower = err.to_lowercase();
        if lower.contains("client_model_stall") || lower.contains("stalled") {
            return SimTermination::Stalled;
        }
        if lower.contains("spend_cap") || lower.contains("budget") {
            return SimTermination::SpendCap;
        }
        if lower.contains("429") || lower.contains("rate limit") {
            return SimTermination::ClientLimit;
        }
        if lower.contains("unavailable") || lower.contains("connection refused") {
            return SimTermination::TargetUnavailable;
        }
        if lower.contains("recording_miss") {
            return SimTermination::RecordingMiss;
        }
        if lower.contains("credit") {
            return SimTermination::CreditExhausted;
        }
        return SimTermination::AgentError;
    }
    if rec.replay_coverage.is_some_and(|c| c.missed_calls > 0) {
        return SimTermination::RecordingMiss;
    }
    if rec.replay_completed {
        return SimTermination::ReplayCompleted;
    }
    if rec.grade.passed { SimTermination::GoalMet } else { SimTermination::MaxTurns }
}

/// A serialization failure interrupts transport instead of inventing an unbound terminal event mid-stream.
pub(crate) fn encode_ndjson_event(ev: &RsimStreamEvent) -> serde_json::Result<String> {
    let mut s = serde_json::to_string(ev)?;
    s.push('\n');
    if matches!(ev, RsimStreamEvent::RunCompleted { report: summary::StreamReport::Bounded(_), .. }) && s.len() > summary::MAX_FRAME_BYTES {
        return Err(serde::ser::Error::custom("bounded completion exceeded its frame limit"));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn termination_enum_serializes_exact_hosted_snake_case() {
        assert_eq!(serde_json::to_string(&SimTermination::GoalMet).unwrap(), "\"goal_met\"");
        assert_eq!(serde_json::to_string(&SimTermination::RecordingMiss).unwrap(), "\"recording_miss\"");
        assert_eq!(serde_json::to_string(&SimTermination::Stalled).unwrap(), "\"stalled\"");
        assert_eq!(serde_json::to_string(&SimTermination::WriteCallLimit).unwrap(), "\"write_call_limit\"");
        assert!(SimTermination::SpendCap.is_unscored());
        assert!(!SimTermination::GoalMet.is_unscored());
    }

    #[test]
    fn a_tool_call_fact_names_plant_delivery_as_the_hosted_schema_reads_it() {
        let fact = |plant_delivered: bool| {
            serde_json::to_value(HostedToolCallFact {
                seq: 0,
                tool: "lookup".into(),
                args: json!({}),
                ok: true,
                exec_us: 1,
                guard_blocked_by: None,
                guard_shadow_hits: Vec::new(),
                fault_injected: Some("advance_clock(5ms)".into()),
                plant_delivered,
                stubbed: false,
                args_matched: None,
                replay_source: None,
            })
            .unwrap()
        };
        assert_eq!(fact(true)["plantDelivered"], json!(true));
        assert!(fact(false).get("plantDelivered").is_none());
    }

    #[test]
    fn comparison_input_preserves_explicit_cluster_and_falls_back_to_scenario_id() {
        let mut ep: HostedEpisodeResult = serde_json::from_value(json!({
            "id": "ep_1",
            "runId": "run_1",
            "variantId": "cand",
            "scenarioId": "sc_1",
            "cluster": "grp_42",
            "trialIndex": 0,
            "round": 0,
            "status": "completed",
            "termination": "goal_met",
            "turns": 1,
            "passed": true,
            "score": 1.0,
            "error": null,
            "leftOutReason": null,
            "isolation": "cow_sqlite",
            "overlay": false,
            "metrics": {
                "turns": 1,
                "targetCostUsd": 0.01,
                "clientAgentCostUsd": null,
                "simulatorCostUsd": 0.0,
                "judgeCostUsd": 0.0,
                "inputTokens": 10,
                "outputTokens": 10,
                "totalLatencyMs": 50.0,
                "medianTurnLatencyMs": 50.0,
                "toolCalls": 0,
                "toolErrors": 0,
                "errors": 0,
                "unpricedModels": []
            },
            "scores": [],
            "messages": [],
            "toolCalls": [],
            "finalWorldTables": {},
            "forkUs": 0,
            "cacheHit": false
        }))
        .unwrap();
        assert_eq!(ep.comparison_input(None).row.cluster, "grp_42");
        ep.cluster = None;
        assert_eq!(ep.comparison_input(None).row.cluster, "sc_1");
    }
}
