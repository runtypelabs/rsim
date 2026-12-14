//! Only the explicitly negotiated bounded representation has a size guarantee.
use super::RsimExecuteRunRequest;
use rsim_core::scheduler::{BoundedFinalization, BoundedVariant, RunReport};
use rsim_core::spec::SearchStrategy;
use serde::{Deserialize, Serialize};
use std::time::Instant;

pub(crate) const BOUNDED: &str = "bounded-summary/v1";
pub(crate) const MAX_FRAME_BYTES: usize = 1 << 20;
const MAX_ID_BYTES: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SummaryMode {
    Full,
    Compact,
    Bounded,
}

impl SummaryMode {
    pub(crate) fn admit(req: &RsimExecuteRunRequest) -> Result<Self, &'static str> {
        let requires = |name| req.required_capabilities.iter().any(|c| c == name);
        let compact = requires("compact-summary/v1");
        if !requires(BOUNDED) {
            return Ok(if compact || req.execution_contract_digest.is_none() { Self::Compact } else { Self::Full });
        }

        if !compact || !requires("bound-stream/v1") || !requires("execution-contract/v1") {
            return Err("bounded-summary/v1 requires a bound compact stream");
        }
        let spec = &req.spec;
        if req.repair.is_some()
            || spec.target.is_hosted_turn()
            || requires("rsim-paired/v1")
            || spec.decision.is_some()
            || !req.carried_episodes.is_empty()
            || req.save_simpacks
        {
            return Err("bounded-summary/v1 requires an ordinary run without carried results or saved artifacts");
        }
        if req.use_cache && !requires("settled-costs/v1") {
            return Err("caching in bounded-summary/v1 requires settled-costs/v1");
        }
        if spec.max_scenarios.is_some_and(|max| max < spec.scenarios.len()) || spec.variants.iter().filter(|v| v.is_baseline).count() > 1 {
            return Err("bounded-summary/v1 requires the complete grid and at most one baseline");
        }
        // Even a six-byte JSON escape per byte leaves ample space for the fixed counters and numeric cut reasons.
        let planned = spec.trials.saturating_mul(spec.scenarios.len()).saturating_mul(spec.variants.len());
        if planned > 50_000 || spec.variants.len() > 64 {
            return Err("bounded-summary/v1 supports up to 50,000 episodes and 64 variants");
        }
        if spec.name.trim().is_empty()
            || spec.name.len() > MAX_ID_BYTES
            || spec.variants.iter().any(|v| v.id.len() > MAX_ID_BYTES)
            || spec.scenarios.iter().any(|s| {
                [
                    Some(&s.id),
                    s.task_id.as_ref(),
                    s.simulated_user_id.as_ref(),
                    s.trace_seed.as_ref().map(|seed| &seed.id),
                    s.cluster.as_ref(),
                ]
                .into_iter()
                .flatten()
                .any(|id| id.len() > MAX_ID_BYTES)
            })
        {
            return Err("bounded-summary/v1 requires a nonblank spec name and identifiers of at most 1024 bytes");
        }
        Ok(Self::Bounded)
    }

    pub(crate) fn project(self, report: RunReport, bounded: Option<BoundedFinalization>) -> Option<StreamReport> {
        match (self, bounded) {
            (Self::Full, None) => Some(StreamReport::Detailed(Box::new(report))),
            (Self::Compact, None) => Some(StreamReport::Detailed(Box::new(report.without_scenario_results()))),
            (Self::Bounded, Some(facts)) => Some(StreamReport::Bounded(Box::new(BoundedReport::new(report, facts)))),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum StreamReport {
    Detailed(Box<RunReport>),
    Bounded(Box<BoundedReport>),
}

// Deliberately an allowlist: new analytical fields in RunReport must not silently enter the terminal frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BoundedReport {
    summary_mode: String,
    run_id: String,
    spec_name: String,
    strategy: SearchStrategy,
    search_only: bool,
    concurrency: usize,
    planned_episodes: usize,
    completed_episodes: usize,
    pruned_episodes: usize,
    cache_hits: usize,
    regraded_episodes: usize,
    causal_prefix_reused_episodes: usize,
    judge_cache_hits: usize,
    judge_cache_misses: usize,
    decision_cache_hits: usize,
    decision_cache_misses: usize,
    wall_ms: u64,
    finalization_ms: u64,
    world_compile_us: u64,
    target_boot_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_llm_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    simulator_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_exec_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grading_ms: Option<u64>,
    total_tool_calls: usize,
    total_guard_blocks: usize,
    total_input_tokens: u64,
    total_output_tokens: u64,
    total_cache_read_tokens: u64,
    total_cache_write_tokens: u64,
    total_cost_usd: f64,
    variants: Vec<BoundedVariant>,
}

impl BoundedReport {
    fn new(r: RunReport, facts: BoundedFinalization) -> Self {
        let projected = Instant::now();
        let elapsed_ms = |since| {
            let duration = projected.duration_since(since);
            duration.as_secs().wrapping_mul(1_000).wrapping_add(u64::from(duration.subsec_millis()))
        };
        Self {
            summary_mode: BOUNDED.into(),
            run_id: r.run_id,
            spec_name: r.spec_name,
            strategy: r.strategy,
            search_only: r.search_only,
            concurrency: r.concurrency,
            planned_episodes: r.planned_episodes,
            completed_episodes: r.completed_episodes,
            pruned_episodes: r.pruned_episodes,
            cache_hits: r.cache_hits,
            regraded_episodes: r.regraded_episodes,
            causal_prefix_reused_episodes: r.causal_prefix_reused_episodes,
            judge_cache_hits: r.judge_cache_hits,
            judge_cache_misses: r.judge_cache_misses,
            decision_cache_hits: r.decision_cache_hits,
            decision_cache_misses: r.decision_cache_misses,
            wall_ms: elapsed_ms(facts.started_at),
            finalization_ms: elapsed_ms(facts.closing_at),
            world_compile_us: r.world_compile_us,
            target_boot_ms: r.target_boot_ms,
            agent_llm_ms: r.agent_llm_ms,
            simulator_ms: r.simulator_ms,
            tool_exec_ms: r.tool_exec_ms,
            grading_ms: r.grading_ms,
            total_tool_calls: r.total_tool_calls,
            total_guard_blocks: r.total_guard_blocks,
            total_input_tokens: r.total_input_tokens,
            total_output_tokens: r.total_output_tokens,
            total_cache_read_tokens: r.total_cache_read_tokens,
            total_cache_write_tokens: r.total_cache_write_tokens,
            total_cost_usd: r.total_cost_usd,
            variants: facts.variants,
        }
    }
}
