//! Concurrent simulation scheduler, paired-scenario wave planner, early-stop/halving pruner,
//! local SQLite cache, and statistical run aggregator.

mod artifacts;
mod summary;
use crate::cache::{CachedGeneration, CachedPrefix, EpisodeCache};
use crate::comparison::{
    CarriedEpisode, ComparisonInputs, PruneReason, compare_sets_measured, compare_variants_measured, complete_results,
    identical_measure_warnings, scenario_index,
};
use crate::decision::DecisionEngine;
use crate::episode::{EpisodeObserver, EpisodeRequest, EpisodeStart, regrade_cached_generation, run_episode_with_meta};
use crate::evidence::{Contract, PreRunEstimate, assess, pre_run_estimate, pre_run_line, trials_to_settle};
use crate::forecast::{CellTelemetry, EpisodeCacheStatus, ForecastBacktest, backtest_forecast};
use crate::grader::GradeStatus;
use crate::guards::GuardSessionState;
use crate::intercept::InterceptPlane;
use crate::is_default as is_zero_usize;
use crate::judge::JudgeEngine;
use crate::llm::{LlmBackend, LlmUsage};
use crate::pack::{EpisodeRecord, SimPack};
use crate::prefix_reuse::{PrefixReuseDecision, plan_causal_prefix_reuse};
use crate::rate_limit::RateLimitTelemetry;
use crate::repair::{RegradeServices, RepairBatch};
use crate::spec::{RunSpec, SearchStrategy, TargetSpec, VariantSpec, WorldSpec, budget_microusd};
use crate::stats::{
    MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT, NextStepRecommendation, VariantComparison, percentile_u64, select_next_step,
    should_prune_candidate_clustered_with_looks,
};
use crate::target::TargetRuntime;
use crate::trace_replay::{RecordedBaselineSummary, derive_cache_scope_key, summarize_outcomes};
use crate::warm::WarmGate;
use crate::world::WorldTemplate;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use summary::Summary;
pub use summary::{BoundedFinalization, BoundedVariant};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone)]
pub struct RunOptions {
    pub use_cache: bool,
    pub save_simpacks: bool,
    pub output_dir: PathBuf,
    pub quiet: bool,
    pub spec_dir: Option<PathBuf>,
    pub cancel: Option<CancellationToken>,
    pub unused_scenarios: usize,
    /// When enabled, reuses cached episode prefixes up to the first changed tool handler or guard
    /// invocation on isolated-world native runs whose turn-0 causal surface is unchanged.
    pub causal_prefix_reuse: bool,
}

impl std::fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunOptions")
            .field("use_cache", &self.use_cache)
            .field("save_simpacks", &self.save_simpacks)
            .field("output_dir", &self.output_dir)
            .field("quiet", &self.quiet)
            .field("spec_dir", &self.spec_dir)
            .field("unused_scenarios", &self.unused_scenarios)
            .field("causal_prefix_reuse", &self.causal_prefix_reuse)
            .finish_non_exhaustive()
    }
}

/// Pure core streaming events emitted during a run (consumed by `rsim-cli` or `rsim-runner`).
#[derive(Debug, Clone)]
pub enum RunEvent {
    EpisodeComplete { record: Box<EpisodeRecord>, completed: usize, planned: usize },
    VariantPruned { variant_id: String, reason: String },
    BudgetExhausted { spent_usd: f64, budget_usd: f64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub run_id: String,
    pub spec_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    pub strategy: SearchStrategy,
    #[serde(default)]
    pub search_only: bool,
    pub wave_cache_warming: bool,
    pub concurrency: usize,
    pub planned_episodes: usize,
    /// Slots used to judge matched coverage, excluding trials a pilot chose not to schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_per_variant: Option<usize>,
    /// Includes previously completed episodes carried into this run.
    pub completed_episodes: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub carried_episodes: usize,
    pub cache_hits: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub regraded_episodes: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub causal_prefix_reused_episodes: usize,
    pub pruned_episodes: usize,
    /// Local run cap refused work or was exceeded, including during the final episode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub budget_exhausted: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub budget_skipped_episodes: usize,
    pub wall_ms: u64,
    pub world_compile_us: u64,
    pub target_boot_ms: u64,
    /// Sum of timed target-model responses through the interceptor, not target wall time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_llm_ms: Option<u64>,
    /// Sum of timed simulated-user model responses, excluding scripted replies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulator_ms: Option<u64>,
    /// Sum of timed simulated tool dispatches, including guard checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_exec_ms: Option<u64>,
    /// Sum of grading time on this run's episodes, including regrades.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grading_ms: Option<u64>,
    pub episodes_per_sec: f64,
    pub total_tool_calls: usize,
    pub total_guard_blocks: usize,
    pub tool_calls_per_sec: f64,
    pub fork_p50_us: u64,
    pub fork_p99_us: u64,
    pub proxy_p50_us: u64,
    pub proxy_p99_us: u64,
    pub total_input_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cache_write_tokens: u64,
    pub total_output_tokens: u64,
    pub cache_read_ratio: f64,
    /// Spend incurred in this run only. Per-variant totals include carried costs.
    pub total_cost_usd: f64,
    pub judge_cache_hits: usize,
    pub judge_cache_misses: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub decision_cache_hits: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub decision_cache_misses: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<NextStepRecommendation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<crate::comparison::RunRelease>,
    /// The spec's `[decision]` table; when present the candidates' outcomes set the exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<crate::evidence::DecisionSpec>,
    /// Up-front statistical power preview for multi-variant runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_run: Option<PreRunEstimate>,
    /// Independent scenarios available in the spec/seeds that were excluded by `--scenario` or `max_scenarios`.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unused_scenarios: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_baseline: Option<RecordedBaselineSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_coverage: Option<crate::trace_replay::ReplayCoverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::scope::ScopeCounts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_fidelity: Option<crate::recorded_turn::RequestFidelitySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<RateLimitTelemetry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cell_telemetry: Vec<CellTelemetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast_backtest: Option<ForecastBacktest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<crate::stamp::RunStamp>,
    pub variants: Vec<VariantComparison>,
    pub run_dir: Option<String>,
    pub html_report: Option<String>,
    pub sample_failure_simpack: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sets: Vec<crate::comparison::SetSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scenario_results: Vec<crate::comparison::ScenarioResult>,
}

impl RunReport {
    /// The report as sent off this machine (e.g. hosted runner stream): per-episode rows stay in local `report.json`.
    #[must_use]
    pub fn without_scenario_results(self) -> Self {
        Self { scenario_results: Vec::new(), ..self }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunDelivery {
    /// Keep complete records and replay snapshots in the run outcome.
    Records,
    /// Transfer episodes to the observer and return all report rows.
    Report,
    /// Transfer episodes to the observer and omit per-scenario report rows.
    Compact,
    /// Ordinary hosted runs only. Keep scalar counters and bounded variant receipts instead of analytical rows.
    Bounded,
}

/// An awaited consumer applies backpressure to the scheduler. Streaming
/// deliveries include final messages and tool data, but may not contain
/// intermediate replay snapshots when caching and artifacts are off.
pub struct RunObserver {
    pub on_event: Box<dyn Fn(RunEvent) -> futures::future::BoxFuture<'static, ()> + Send + Sync>,
    pub delivery: RunDelivery,
    pub on_episode_progress: Option<EpisodeObserver>,
}

debug_fields!(RunObserver, delivery);

pub struct RunOutcome {
    pub report: RunReport,
    pub records: Vec<EpisodeRecord>,
    pub rate_limits: RateLimitTelemetry,
    /// Only for `RunDelivery::Bounded`. In this mode the report omits comparisons and per-cell analytics.
    pub bounded: Option<BoundedFinalization>,
}

debug_fields!(RunOutcome);

/// A measured interval may round to zero. No samples means no claim about that phase.
#[derive(Default)]
struct PhaseTotals {
    agent_ms: Option<u64>,
    simulator_ms: Option<u64>,
    tool_us: Option<u64>,
    grading_us: Option<u64>,
}

impl PhaseTotals {
    fn observe(&mut self, rec: &EpisodeRecord, meta: Option<&crate::episode::EpisodeExecutionMeta>) {
        fn add(total: &mut Option<u64>, sample: u64) {
            *total = Some(total.unwrap_or(0).saturating_add(sample));
        }
        let Some(timing) = &rec.telemetry else { return };
        if timing.cache_status == EpisodeCacheStatus::EpisodeCacheHit {
            return;
        }
        add(&mut self.grading_us, rec.grade.grade_us);
        let Some(meta) = meta else { return };
        if meta.timed_llm_response {
            add(&mut self.agent_ms, timing.agent_llm_ms);
        }
        if timing.simulator_calls > 0 {
            add(&mut self.simulator_ms, timing.simulator_ms);
        }
        for call in rec.tool_calls.iter().skip(meta.retained_tools) {
            if !call.reported_by_target && !call.wire_observed {
                add(&mut self.tool_us, call.exec_us);
            }
        }
    }
}

#[derive(Clone)]
struct PlannedEpisode {
    variant_idx: usize,
    scenario_idx: usize,
    trial: usize,
    cache_key: String,
    gen_key: String,
    prefix_key: String,
    seed: u64,
}

/// Where a finished episode is stored for reuse, each with its key.
#[derive(Default)]
struct CacheSlots {
    episode: Option<(Arc<EpisodeCache>, String)>,
    generation: Option<(Arc<EpisodeCache>, String)>,
    prefix: Option<(Arc<EpisodeCache>, String, VariantSpec)>,
    warms_prefix: bool,
}

pub fn prepare_spec(spec: &mut RunSpec, spec_dir: Option<&Path>) -> Result<usize> {
    spec.materialize_trace_seeds(spec_dir)?;
    anyhow::ensure!(!spec.variants.is_empty(), "simulation requires a variant");
    anyhow::ensure!(!spec.scenarios.is_empty(), "simulation requires a scenario or a recorded trace");
    anyhow::ensure!(spec.trials > 0, "trials must be at least 1");
    anyhow::ensure!(spec.max_scenarios != Some(0), "max_scenarios must be at least 1");
    if spec.decision.is_some() {
        anyhow::ensure!(spec.variants.iter().filter(|v| v.is_baseline).count() <= 1, "mark at most one variant as the baseline");
        anyhow::ensure!(spec.variants.len() >= 2, "a decision requires a baseline and at least one candidate");
        anyhow::ensure!(
            spec.strategy == SearchStrategy::Full,
            "a decision requires the full strategy; pruning can discard qualifying candidates"
        );
    }
    validate_ids("variant", spec.variants.iter().map(|v| v.id.as_str()))?;
    validate_ids("scenario", spec.scenarios.iter().map(|s| s.id.as_str()))?;
    crate::frozen_grading::FrozenGrading::validate_spec(spec)?;
    anyhow::ensure!(!crate::hosted_state::required(spec) || spec.target.is_hosted_turn(), "grading needs a state reader");
    let mut unused_scenarios = 0;
    if let Some(max_sc) = spec.max_scenarios
        && spec.scenarios.len() > max_sc
    {
        let total_clusters = spec.distinct_cluster_count();
        spec.scenarios.truncate(max_sc);
        unused_scenarios = total_clusters - spec.distinct_cluster_count();
    }
    for variant in &mut spec.variants {
        variant.guards = variant.resolved_guards(spec_dir)?;
        variant.guards_file = None;
    }
    Ok(unused_scenarios)
}

#[must_use]
pub fn grid_size(spec: &RunSpec) -> Option<usize> {
    spec.trials.checked_mul(spec.scenarios.len())?.checked_mul(spec.variants.len())
}

fn validate_ids<'a>(kind: &str, ids: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = HashSet::new();
    for id in ids {
        anyhow::ensure!(!id.trim().is_empty(), "{kind} id must not be blank");
        anyhow::ensure!(seen.insert(id), "duplicate {kind} id: {id}");
    }
    Ok(())
}

#[must_use]
pub fn pre_run_estimate_for(spec: &RunSpec) -> Option<PreRunEstimate> {
    (spec.variants.len() > 1).then(|| {
        let contract = Contract::new(spec.decision.and_then(|d| d.margin), spec.variants.len().saturating_sub(1));
        pre_run_estimate(spec.distinct_cluster_count(), spec.scenarios.len(), spec.trials, contract)
    })
}

pub async fn execute_run(spec: &RunSpec, opts: &RunOptions) -> Result<RunOutcome> {
    execute_run_streaming(spec, opts, None, None, HashMap::new(), &[]).await
}

pub async fn execute_run_streaming(
    spec: &RunSpec,
    opts: &RunOptions,
    run_id_override: Option<String>,
    event_tx: Option<tokio::sync::mpsc::UnboundedSender<RunEvent>>,
    inline_keys: HashMap<String, String>,
    carried: &[CarriedEpisode],
) -> Result<RunOutcome> {
    execute_run_streaming_with_bindings(spec, opts, run_id_override, event_tx, inline_keys, carried, HostedBindings::default()).await
}

/// Opt-in alternatives disable persistent verdict reuse, including semantic guards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerdictCache {
    #[default]
    Legacy,
    Disabled,
    RunLocalRubrics,
}

/// The runner supplies run-scoped capabilities outside the spec. Saved packs and the CLI never supply them.
#[derive(Default)]
pub struct HostedBindings {
    /// Verify receipts against the independent per-call budget before declaring completion.
    pub require_settlement: bool,
    pub verdicts: VerdictCache,
    pub repair: Option<RepairBatch>,
    pub cell_selection: Option<crate::cell_selection::CellSelection>,
    pub target: Option<Arc<dyn crate::hosted_turn::HostedTurnBinding>>,
    pub inference: Option<crate::inference::InferenceGrant>,
}

debug_fields!(HostedBindings, require_settlement);

pub async fn execute_run_streaming_with_bindings(
    spec: &RunSpec,
    opts: &RunOptions,
    run_id_override: Option<String>,
    event_tx: Option<tokio::sync::mpsc::UnboundedSender<RunEvent>>,
    inline_keys: HashMap<String, String>,
    carried: &[CarriedEpisode],
    bindings: HostedBindings,
) -> Result<RunOutcome> {
    let observer = event_tx.map(|tx| RunObserver {
        on_event: Box::new(move |ev| {
            let _ = tx.send(ev);
            Box::pin(std::future::ready(()))
        }),
        delivery: RunDelivery::Records,
        on_episode_progress: None,
    });
    execute_run_observed(spec, opts, run_id_override, observer, inline_keys, carried, bindings).await
}

pub async fn execute_run_observed(
    spec: &RunSpec,
    opts: &RunOptions,
    run_id_override: Option<String>,
    observer: Option<RunObserver>,
    inline_keys: HashMap<String, String>,
    carried: &[CarriedEpisode],
    bindings: HostedBindings,
) -> Result<RunOutcome> {
    let HostedBindings { target: binding, cell_selection, repair, verdicts, require_settlement, inference } = bindings;
    let regrade_only = spec.target.is_hosted_turn() && repair.is_some();
    anyhow::ensure!(!regrade_only || (binding.is_none() && inline_keys.is_empty()), "bound regrading cannot use target credentials");
    anyhow::ensure!(inline_keys.is_empty() || binding.is_none(), "hosted turns cannot use local model keys");
    anyhow::ensure!(
        regrade_only || binding.is_some() || !spec.scenarios.iter().any(|s| s.frozen_user.is_some()),
        "a frozen user requires a hosted target"
    );
    anyhow::ensure!(
        spec.target.is_hosted_turn() == (binding.is_some() || regrade_only),
        "hosted_turn requires an authenticated runner binding"
    );
    anyhow::ensure!(
        !crate::hosted_state::required(spec) || binding.as_ref().is_some_and(|b| b.supports_state()),
        "grading needs a bound state reader"
    );
    anyhow::ensure!(
        !crate::frozen_grading::FrozenGrading::requires_process_evidence(spec) || binding.as_ref().is_some_and(|b| b.supports_process()),
        "grading needs bound process evidence"
    );
    anyhow::ensure!(
        !crate::frozen_grading::FrozenGrading::requires_tool_aliases(spec) || binding.as_ref().is_some_and(|b| b.supports_tool_aliases()),
        "grading needs bound tool alias evidence"
    );
    anyhow::ensure!(
        regrade_only
            || !crate::frozen_grading::FrozenGrading::requires_grading_evidence(spec)
            || binding.as_ref().is_some_and(|b| b.supports_grading_evidence()),
        "grading needs bound turn evidence"
    );
    anyhow::ensure!(
        !crate::frozen_grading::FrozenGrading::requires_private_trace(spec)
            || (!regrade_only && binding.as_ref().is_some_and(|b| b.supports_private_trace())),
        "grading needs a fresh private trace"
    );
    anyhow::ensure!(
        regrade_only
            || !crate::frozen_grading::FrozenGrading::requires_observations(spec)
            || binding.as_ref().is_some_and(|b| b.supports_observations()),
        "grading needs bound turn observations"
    );
    anyhow::ensure!(
        !crate::frozen_grading::FrozenGrading::requires_safety(spec) || binding.as_ref().is_some_and(|b| b.supports_safety()),
        "grading needs a bound safety reader"
    );
    let fresh_uncached_run = run_id_override.as_ref().is_some_and(|id| !id.trim().is_empty())
        && !opts.use_cache
        && !opts.save_simpacks
        && !opts.causal_prefix_reuse
        && carried.is_empty();
    let episode_order = binding.as_ref().and_then(|host| host.episode_order());
    if let Some(order) = episode_order {
        order.validate(spec, cell_selection.as_ref().is_some_and(|cells| cells.deferred.is_some()))?;
    }
    if binding.is_some() || regrade_only {
        anyhow::ensure!(fresh_uncached_run, "hosted_turn requires a fresh, uncached run");
        crate::hosted_turn::validate_hosted_target(spec)?;
    }
    let attempt_cache = opts.use_cache && verdicts == VerdictCache::Disabled;
    if attempt_cache {
        anyhow::ensure!(
            require_settlement
                && run_id_override.as_ref().is_some_and(|id| !id.trim().is_empty())
                && !opts.save_simpacks
                && !opts.causal_prefix_reuse
                && carried.is_empty()
                && repair.is_none()
                && cell_selection.is_none()
                && binding.is_none()
                && spec.target.is_native()
                && spec.variants.iter().all(|v| v.effective_target(&spec.target).is_native())
                && !spec.shared_entity_guards
                && spec.decision.is_none()
                && !crate::frozen_grading::FrozenGrading::required(spec),
            "a private episode cache requires a fresh native run with settlement"
        );
    } else {
        anyhow::ensure!(!opts.use_cache || (verdicts == VerdictCache::Legacy && inference.is_none()), "incompatible persistent cache");
    }
    let use_judge_cache = opts.use_cache && !attempt_cache;
    let wall_start = Instant::now();
    let hosted = run_id_override.is_some();
    let selection = if let Some(cells) = &cell_selection {
        anyhow::ensure!(fresh_uncached_run && repair.is_none(), "incompatible cell selection options");
        Some(cells.coordinates(spec)?.map(|cell| (cell, (None, None))).collect())
    } else if let Some(batch) = repair.as_ref() {
        anyhow::ensure!(fresh_uncached_run && binding.is_none(), "incompatible repair options");
        Some(batch.select(spec, run_id_override.as_deref().context("missing repair run")?)?)
    } else {
        None
    };
    let needs_target = selection.as_ref().is_none_or(|cells| cells.values().any(|(grade, _)| grade.is_none()));
    anyhow::ensure!(!regrade_only || !needs_target, "bound regrading cannot execute a target");
    let write_artifacts = !hosted || opts.save_simpacks;
    let delivery = observer.as_ref().map_or(RunDelivery::Records, |o| o.delivery);
    let bounded = delivery == RunDelivery::Bounded;
    anyhow::ensure!(
        !bounded || (!write_artifacts && carried.is_empty() && spec.decision.is_none() && selection.is_none() && binding.is_none()),
        "bounded delivery is limited to ordinary hosted runs without artifacts or carried results"
    );
    let run_id = run_id_override.unwrap_or_else(|| format!("run_{}", &Uuid::new_v4().simple().to_string()[..10]));
    let mut run_dir = if hosted { opts.output_dir.join("runs").join(Uuid::new_v4().simple().to_string()) } else { opts.output_dir.clone() };
    if write_artifacts {
        std::fs::create_dir_all(&run_dir).with_context(|| format!("create output dir {}", run_dir.display()))?;
        run_dir = std::fs::canonicalize(&run_dir).unwrap_or(run_dir);
    }
    if opts.save_simpacks {
        std::fs::create_dir_all(run_dir.join("packs"))?;
    }

    // 1. Materialize optional trace_seeds_file into scenarios and apply optional max_scenarios cap
    let mut owned_spec = spec.clone();
    let unused_scenarios = opts.unused_scenarios + prepare_spec(&mut owned_spec, opts.spec_dir.as_deref())?;
    let spec = &owned_spec;
    let baseline = spec.variants.iter().find(|v| v.is_baseline).unwrap_or(&spec.variants[0]);
    let baseline_id = baseline.id.clone();
    let cancel = opts.cancel.clone().unwrap_or_default();
    let pre_run = if !bounded && selection.is_none() { pre_run_estimate_for(spec) } else { None };
    if !opts.quiet
        && let Some(ref est) = pre_run
    {
        let line = pre_run_line(est, unused_scenarios);
        let p = crate::comparison::Palette::stderr();
        if p.is_enabled() {
            if let Some(rest) = line.strip_prefix("plan: ") {
                eprintln!("  {} {}", p.dim_cyan("plan:"), p.dim(rest));
            } else {
                eprintln!("  {}", p.dim(&line));
            }
        } else {
            eprintln!("  {line}");
        }
    }

    // 2. Compile SQLite world template once
    let world_compile_start = Instant::now();
    let world_template =
        Arc::new(if needs_target { WorldTemplate::compile(&spec.world)? } else { WorldTemplate::compile(&WorldSpec::default())? });
    let world_compile_us = crate::wire::duration_us(world_compile_start.elapsed());

    // 3. Build LLM backend (applying inline hosted keys + custom pricing + timeout) and JudgeEngine
    let decision_inline_keys = inline_keys.clone();
    let mut llm = LlmBackend::with_keys_and_timeout(spec.llm.clone(), inline_keys, spec.llm_timeout())
        .with_model_pricing(spec.model_pricing.clone())
        .with_catalog_pricing(spec.catalog_pricing.clone());
    llm.run_budget = crate::budget::RunBudgetSignal::new(cancel.clone());
    llm.retry_timeouts = !require_settlement;
    let inference = inference.map(|grant| crate::inference::InferenceClient::bind(grant, &llm, cancel.clone(), spec.llm_timeout()));
    if llm.is_live() {
        llm.inference = inference.clone();
    }
    if crate::frozen_grading::FrozenGrading::needs_gateway(spec) {
        anyhow::ensure!(binding.is_some() || regrade_only, "model checks require a bound target");
        llm.judge_inference = Some(inference.clone().context("missing judge operation grant")?);
    }
    let llm = Arc::new(llm);
    let mut judge = JudgeEngine::for_spec(&opts.output_dir, spec, &baseline.model)?;
    if require_settlement {
        judge.disable_timeout_retries();
    }
    if verdicts == VerdictCache::RunLocalRubrics {
        judge.enable_run_cache();
    }
    let judge = Arc::new(judge);
    let mut decision_engine = DecisionEngine::for_spec(&opts.output_dir, spec).with_inline_keys(decision_inline_keys);
    decision_engine.run_budget = llm.run_budget.clone();
    decision_engine.cache_disabled = verdicts != VerdictCache::Legacy;
    decision_engine.inference = inference.clone();
    let uncertain = || inference.as_ref().is_some_and(|client| client.uncertain());
    let decision_engine = Arc::new(decision_engine);

    // 4. Start InterceptPlane and per-variant TargetRuntimes
    let (runtime, target_boot_ms) = if needs_target {
        let plane = Arc::new(if binding.is_some() {
            InterceptPlane::detached(Arc::clone(&llm), Some(Arc::clone(&decision_engine)))
        } else {
            InterceptPlane::start_with_decision(Arc::clone(&llm), Some(Arc::clone(&decision_engine))).await?
        });
        let target_boot_start = Instant::now();
        let target = match binding {
            Some(binding) => TargetRuntime::hosted(binding, spec.turn_timeout()),
            None => TargetRuntime::start(&spec.target, spec.turn_timeout()).await?,
        };
        (Some((plane, target)), crate::wire::duration_ms(target_boot_start.elapsed()))
    } else {
        (None, 0)
    };

    // 5. Open local SQLite episode cache if enabled
    let cache = if attempt_cache {
        Some(Arc::new(EpisodeCache::attempt()?))
    } else {
        (opts.use_cache && !spec.shared_entity_guards && !crate::frozen_grading::FrozenGrading::required(spec))
            .then(|| EpisodeCache::open(&opts.output_dir.join(".rsim-cache.sqlite")).ok().map(Arc::new))
            .flatten()
    };

    // 6. Build paired episode plan (grouped by trial -> scenario -> variant so paired observations complete together)
    let search_only = crate::plan::search_only(spec, selection.is_some() || !carried.is_empty());
    let cache_keys = selection.is_none().then(|| crate::plan::CacheKeys::new(spec, judge.config(), search_only));
    let carried_keys: HashSet<_> =
        carried.iter().map(|ep| (ep.row.variant_id.as_str(), ep.row.scenario_id.as_str(), ep.row.trial)).collect();
    let scheduled = match &selection {
        Some(cells) => cells.len(),
        None => grid_size(spec).context("too many episodes")?,
    };
    let mut plan: Vec<PlannedEpisode> = Vec::new();
    plan.try_reserve_exact(scheduled).with_context(|| format!("cannot plan {scheduled} episodes"))?;
    let mut plan_cell = |trial, s_idx: usize, v_idx| {
        let (cache_key, gen_key, prefix_key) = cache_keys.as_ref().filter(|_| cache.is_some()).map_or_default(|keys| {
            (keys.key(v_idx, s_idx, trial), keys.generation_key(v_idx, s_idx, trial), keys.prefix_key(v_idx, s_idx, trial))
        });
        let seed = stable_seed(&spec.scenarios[s_idx].id, trial);
        plan.push(PlannedEpisode { variant_idx: v_idx, scenario_idx: s_idx, trial, cache_key, gen_key, prefix_key, seed });
    };
    if let Some(cells) = &selection {
        for &(trial, s_idx, v_idx) in cells.keys() {
            plan_cell(trial, s_idx, v_idx);
        }
    } else {
        'grid: for trial in 0..spec.trials {
            for (s_idx, sc) in spec.scenarios.iter().enumerate() {
                if cancel.is_cancelled() {
                    break 'grid;
                }
                for (v_idx, var) in spec.variants.iter().enumerate() {
                    if !carried_keys.contains(&(var.id.as_str(), sc.id.as_str(), trial)) {
                        plan_cell(trial, s_idx, v_idx);
                    }
                }
            }
        }
    }

    match episode_order {
        Some(crate::hosted_turn::HostedOrder::Scenario) => plan.sort_by_key(|cell| (cell.scenario_idx, cell.trial, cell.variant_idx)),
        Some(crate::hosted_turn::HostedOrder::Variant) => plan.sort_by_key(|cell| (cell.variant_idx, cell.trial, cell.scenario_idx)),
        None => {}
    }
    if let Some(deferred) = cell_selection.as_ref().and_then(|cells| cells.deferred.as_deref()) {
        // A stable partition never changes coordinates, seeds, membership or the order between pairs.
        for group in plan.chunk_by_mut(|a, b| a.trial == b.trial && a.scenario_idx == b.scenario_idx) {
            group.sort_by_key(|cell| {
                let index = (cell.trial * spec.scenarios.len() + cell.scenario_idx) * spec.variants.len() + cell.variant_idx;
                deferred.binary_search(&index).is_ok()
            });
        }
    }

    let mut last_planned = vec![None; spec.variants.len()];
    for item in &plan {
        last_planned[item.variant_idx] = Some(item.trial);
    }
    let planned_episodes = if cancel.is_cancelled() { scheduled.max(plan.len() + carried.len()) } else { plan.len() + carried.len() };
    let run_spend_microusd = Arc::new(AtomicU64::new(0));
    let run_budget_microusd = budget_microusd(spec.budget_usd);
    let episode_budget_microusd = budget_microusd(spec.episode_budget_usd);
    let model_pricing_map = Arc::new(spec.model_pricing.clone());

    let retain = write_artifacts || delivery == RunDelivery::Records;
    let lean = write_artifacts && observer.as_ref().is_none_or(|o| o.delivery != RunDelivery::Records);
    let mut summary = Summary::new(spec, planned_episodes, carried, retain, lean, bounded);
    let mut episode_log = write_artifacts.then(|| artifacts::EpisodeLog::new(&run_dir, &run_id));
    let save_episode = |log: &mut artifacts::EpisodeLog, episode: EpisodeRecord| -> Result<EpisodeRecord> {
        log.append(&episode)?;
        if !opts.save_simpacks {
            return Ok(episode);
        }
        let variant = spec.variants.iter().find(|v| v.id == episode.variant_id).context("saved episode has an unknown variant")?;
        let scenario = spec.scenarios.iter().find(|s| s.id == episode.scenario_id).context("saved episode has an unknown scenario")?;
        let pack = SimPack {
            format_version: 2,
            created_at: chrono::Utc::now().to_rfc3339(),
            world_spec: spec.world.clone(),
            variant: variant.clone(),
            scenario: scenario.clone(),
            llm_spec: spec.llm.clone(),
            judge_llm: spec.judge_llm.clone(),
            judge_model: Some(judge.config().model.clone()),
            decision_llm: spec.decision_llm.clone(),
            decision_model: spec.decision_model.clone(),
            model_pricing: decision_engine.pack_pricing(&scenario.assertions, variant.guards.iter().map(|g| &g.rule)),
            episode_budget_usd: spec.episode_budget_usd,
            budget_usd: spec.budget_usd,
            target_spec: spec.target.clone(),
            guards: variant.guards.clone(),
            turn_timeout_secs: spec.turn_timeout_secs,
            llm_timeout_secs: spec.llm_timeout_secs,
            episode,
        };
        log.save_pack(&pack)?;
        Ok(pack.episode)
    };
    let entity_guards: Vec<_> =
        spec.variants.iter().map(|_| spec.shared_entity_guards.then(|| Arc::new(Mutex::new(GuardSessionState::default())))).collect();
    let mut pruned_variants = HashMap::new();
    let mut pruned_episodes_by_variant: HashMap<String, usize> = HashMap::new();
    let mut halving_attempted = false;
    let mut halving_note = None;
    let mut phases = PhaseTotals::default();
    let mut resolved_models: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    let mut cache_hits = 0usize;
    let mut regraded_episodes = 0usize;
    let mut causal_prefix_reused_episodes = 0usize;
    let mut pruned_episodes = 0usize;
    let mut budget_skipped_episodes = 0usize;

    let do_warm =
        episode_order.is_none() && selection.is_none() && spec.wave_cache_warming && llm.is_live() && plan.len() > spec.variants.len();
    let trial_barriers = episode_order.is_none() && crate::plan::needs_complete_trials(spec, !carried.is_empty());
    let pre_run_forecast = cache_keys.as_ref().filter(|_| !bounded && !cancel.is_cancelled()).map(|keys| {
        crate::plan::compute_plan_forecast(
            spec,
            cache.as_deref().zip(Some(keys)),
            &cancel,
            opts.causal_prefix_reuse,
            do_warm,
            trial_barriers,
        )
        .1
    });
    // INVARIANT: a scan that a cancellation cut short saw only part of the cache.
    let pre_run_forecast = pre_run_forecast.filter(|_| !cancel.is_cancelled());
    let world_handler_digests = Arc::new(spec.world.tool_handler_digests());
    let guards_decision_digest = cache_keys.as_ref().map_or_default(|keys| keys.guards_decision_digest().to_string());
    let mut waves: Vec<(Option<usize>, Vec<PlannedEpisode>)> = Vec::new();
    if episode_order.is_some() {
        // Keep the requested order across trial boundaries. Pilot and pruning strategies need complete trial waves.
        waves.push((None, plan));
    } else {
        let mut by_trial: BTreeMap<usize, Vec<PlannedEpisode>> = BTreeMap::new();
        for item in plan {
            by_trial.entry(item.trial).or_default().push(item);
        }
        if trial_barriers {
            waves.extend(by_trial.into_iter().map(|(trial, items)| (Some(trial), items)));
        } else {
            waves.push((None, by_trial.into_values().flatten().collect()));
        }
    }

    let max_looks = waves.iter().filter(|(trial, _)| trial.is_some()).count().saturating_sub(1);

    // A pilot plans the remaining trials from its variance: the run stops at the trial count the decision
    // needs, or at the pilot when no trial count can settle it.
    let pilot = crate::plan::pilot_trials(spec, !carried.is_empty());
    let mut trial_limit: Option<usize> = None;
    let mut pilot_note: Option<String> = None;

    let concurrency = spec.concurrency.max(1);
    // Near the limit, wait for in-flight holds to settle instead of failing
    // otherwise affordable episodes against a temporarily empty balance.
    let affordable_concurrency = || {
        let available = run_budget_microusd.saturating_sub(run_spend_microusd.load(Ordering::Relaxed));
        let slots = available / crate::budget::DEFAULT_CALL_RESERVATION_MICROUSD;
        usize::try_from(slots).unwrap_or(concurrency).clamp(1, concurrency)
    };
    let episode_timeout_secs = spec.turn_timeout_secs.unwrap_or(crate::spec::DEFAULT_TURN_TIMEOUT_SECS) * 3;

    let search_budget_left = || !llm.run_budget.exhausted() && llm.run_budget.committed(&run_spend_microusd) < run_budget_microusd;
    let mut task_error = None;
    let mut refusal = None;
    let mut warm_gate = WarmGate::new(spec.variants.len(), do_warm);
    for (wave_idx, (wave_trial, wave)) in (usize::from(do_warm)..).zip(waves) {
        if cancel.is_cancelled() || uncertain() {
            break;
        }
        if let (Some(limit), Some(trial)) = (trial_limit, wave_trial)
            && trial >= limit
        {
            pruned_episodes += wave.len();
            continue;
        }
        if spec.strategy == SearchStrategy::Halving
            && search_budget_left()
            && !halving_attempted
            && spec.variants.len() >= 4
            && wave.first().is_some_and(|item| item.trial > 0)
        {
            halving_attempted = true;
            let obs = &summary.observations;
            let rates: Option<Vec<_>> = spec
                .variants
                .iter()
                .enumerate()
                .filter(|(_, v)| !pruned_variants.contains_key(&v.id))
                .map(|(index, v)| {
                    let first: HashMap<_, _> =
                        obs.get(&v.id)?.iter().filter(|o| o.trial == 0).map(|o| (o.scenario_id.as_str(), o.passed)).collect();
                    let passed =
                        spec.scenarios.iter().map(|s| first.get(s.id.as_str()).copied().map(usize::from)).sum::<Option<usize>>()?;
                    Some((index, passed))
                })
                .collect();
            if let Some(mut rates) = rates {
                rates.retain(|(idx, _)| spec.variants[*idx].id != baseline_id);
                rates.sort_by_key(|(_, passed)| std::cmp::Reverse(*passed));
                let keep = (rates.len() / 2).max(1);
                for (idx, passed) in rates.into_iter().skip(keep) {
                    if last_planned[idx].is_none_or(|last| last < wave[0].trial) {
                        continue;
                    }
                    let id = &spec.variants[idx].id;
                    let reason = format!(
                        "halving round 1 cut (pass rate {:.0}%; search-only heuristic)",
                        crate::stats::count_percentage(passed, spec.scenarios.len())
                    );
                    pruned_variants.insert(id.clone(), PruneReason::Halving(reason));
                }
            } else if !hosted {
                halving_note = Some("Skipped halving: trial 0 has missing or unscored results.".to_string());
            }
        }
        let mut futs = JoinSet::new();
        let spawn_regrade = |futs: &mut JoinSet<_>, item: &PlannedEpisode, cell_cache: Option<&Arc<EpisodeCache>>, cached_gen| {
            let slots = CacheSlots { episode: cell_cache.map(|c| (Arc::clone(c), item.cache_key.clone())), ..Default::default() };
            let run_id = run_id.clone();
            let variant = spec.variants[item.variant_idx].clone();
            let scenario = spec.scenarios[item.scenario_idx].clone();
            let world = Arc::clone(&world_template);
            let (llm, judge, decision) = (Arc::clone(&llm), Arc::clone(&judge), Arc::clone(&decision_engine));
            let spend = Arc::clone(&run_spend_microusd);
            futs.spawn(async move {
                let res = regrade_cached_generation(
                    &run_id,
                    &variant,
                    &scenario,
                    cached_gen,
                    &world,
                    &llm,
                    &judge,
                    Some(&decision),
                    use_judge_cache,
                    spend,
                    run_budget_microusd,
                )
                .await;
                (slots, res.map(|rec| Some((rec, None))))
            });
        };
        let mut pending = VecDeque::from(wave);
        loop {
            warm_gate.drain();
            while task_error.is_none()
                && refusal.is_none()
                && futs.len() < affordable_concurrency()
                && !cancel.is_cancelled()
                && !uncertain()
                && let Some(item) = warm_gate.next(&mut pending, |item| item.variant_idx)
            {
                let variant = &spec.variants[item.variant_idx];
                if let Some(PruneReason::Statistical(reason) | PruneReason::Halving(reason)) = pruned_variants.get(&variant.id) {
                    pruned_episodes += 1;
                    let count = pruned_episodes_by_variant.entry(variant.id.clone()).or_default();
                    *count += 1;
                    if *count == 1
                        && let Some(obs) = &observer
                    {
                        (obs.on_event)(RunEvent::VariantPruned { variant_id: variant.id.clone(), reason: reason.clone() }).await;
                    }
                    continue;
                }
                // Local SQLite cache check:
                // 1) Full episode_cache hit -> $0 generation and $0 grading.
                let cell_cache =
                    cache.as_ref().filter(|_| cache_keys.as_ref().is_some_and(|keys| keys.eligible(item.variant_idx, item.scenario_idx)));
                if let Some(c) = cell_cache
                    && let Some(mut cached) = c.get(&item.cache_key)
                {
                    cached.run_id = run_id.clone();
                    cached.episode_id = format!("ep_{}", &Uuid::new_v4().simple().to_string()[..12]);
                    cached.variant_id = variant.id.clone();
                    cached.variant_name = variant.name.clone();
                    cached.cost_usd = 0.0;
                    cached.judge_cost_usd = 0.0;
                    cached.simulator_cost_usd = 0.0;
                    cached.usage = LlmUsage::default();
                    cached.judge_input_tokens = 0;
                    cached.judge_output_tokens = 0;
                    cached.judge_calls = 0;
                    cached.telemetry = Some(crate::forecast::EpisodeTelemetry {
                        wave_index: wave_idx,
                        cache_status: EpisodeCacheStatus::EpisodeCacheHit,
                        ..Default::default()
                    });
                    cache_hits += 1;
                    let cached = match episode_log.as_mut() {
                        Some(log) => save_episode(log, cached),
                        None => Ok(cached),
                    };
                    let cached = match cached {
                        Ok(episode) => episode,
                        Err(error) => {
                            if task_error.is_none() {
                                task_error = Some(error);
                                futs.abort_all();
                            }
                            continue;
                        }
                    };
                    summary.complete(cached, observer.as_ref()).await?;
                    continue;
                }

                // 2) Generation cache hit -> reuse transcript & world snapshots, regrade only ($0 target LLM cost).
                let gen_cache =
                    cache.as_ref().filter(|_| cache_keys.as_ref().is_some_and(|keys| keys.generation_eligible(item.variant_idx)));
                if let Some(gc) = gen_cache
                    && let Some(cached_gen) = gc.get_generation(&item.gen_key)
                {
                    regraded_episodes += 1;
                    spawn_regrade(&mut futs, &item, cell_cache, cached_gen);
                    continue;
                }

                // 3) Optional causal prefix reuse: when turn-0 surface matches and only invocation-time
                //    tool handlers, guards, or error envelopes changed, either regrade in full or branch
                //    from the TurnSnapshot immediately before the first affected tool invocation.
                let prefix_cache_opt = cache
                    .as_ref()
                    .filter(|_| cache_keys.as_ref().is_some_and(|keys| keys.prefix_eligible(item.variant_idx, item.scenario_idx)));
                let mut episode_start = EpisodeStart::Fresh;
                if opts.causal_prefix_reuse
                    && let Some(pc) = prefix_cache_opt
                    && let Some(prior_prefix) = pc.get_prefix(&item.prefix_key)
                {
                    match plan_causal_prefix_reuse(
                        spec,
                        variant,
                        &spec.scenarios[item.scenario_idx],
                        &variant.guards,
                        &guards_decision_digest,
                        prior_prefix,
                    ) {
                        PrefixReuseDecision::ReuseFullGeneration(cached_gen) => {
                            regraded_episodes += 1;
                            causal_prefix_reused_episodes += 1;
                            spawn_regrade(&mut futs, &item, cell_cache, *cached_gen);
                            continue;
                        }
                        PrefixReuseDecision::ForkAtTurn {
                            from_turn,
                            prefix_turns,
                            prefix_tool_calls,
                            prior_branch,
                            snapshot_bytes,
                            initial_messages,
                            initial_target_state,
                            initial_llm_calls,
                            initial_clock_offset_ms,
                            prior_first_llm_request,
                            prior_prefix_cost_usd,
                            prior_prefix_target_cost_usd,
                        } => {
                            causal_prefix_reused_episodes += 1;
                            episode_start = EpisodeStart::Fork {
                                from_turn,
                                prefix_turns,
                                prefix_tool_calls,
                                prior_branch,
                                recorded_source: None,
                                override_user_message: None,
                                snapshot_bytes,
                                initial_messages,
                                initial_target_state,
                                initial_llm_calls,
                                initial_clock_offset_ms,
                                prior_first_llm_request,
                                prior_prefix_cost_usd,
                                prior_prefix_target_cost_usd,
                            };
                        }
                        PrefixReuseDecision::RestartFromTurn0 => {}
                    }
                }

                if run_budget_microusd > 0
                    && let Err(reason) = llm.run_budget.available((&run_spend_microusd, run_budget_microusd)).await
                {
                    if reason == crate::budget::Denied::Cancelled {
                        break;
                    }
                    llm.run_budget.exhaust();
                    if hosted {
                        // The hosted protocol reports the reason separately via RunEvent.
                        pruned_episodes += 1;
                    } else {
                        budget_skipped_episodes += 1;
                    }
                    continue;
                }

                let run_id_c = run_id.clone();
                let variant_c = variant.clone();
                let scenario_c = spec.scenarios[item.scenario_idx].clone();
                let llm_c = Arc::clone(&llm);
                let judge_c = Arc::clone(&judge);
                let decision_c = Arc::clone(&decision_engine);
                let run_spend_c = Arc::clone(&run_spend_microusd);
                let pricing_c = Arc::clone(&model_pricing_map);
                let cancel_c = cancel.clone();
                let (regrade, remaining) = match &selection {
                    Some(cells) => *cells.get(&(item.trial, item.scenario_idx, item.variant_idx)).context("missing repair selection")?,
                    None => (None, None),
                };
                let episode_budget_microusd = remaining.unwrap_or(episode_budget_microusd);
                if let Some(regrade) = regrade {
                    let regrade = regrade.clone();
                    let native = spec.target.is_native();
                    regraded_episodes += 1;
                    futs.spawn(async move {
                        let services = RegradeServices {
                            llm: &llm_c,
                            judge: &judge_c,
                            run: &run_spend_c,
                            run_cap: run_budget_microusd,
                            episode_cap: episode_budget_microusd,
                            cancel: &cancel_c,
                        };
                        let res = tokio::select! {
                            biased;
                            () = cancel_c.cancelled() => Ok(None),
                            rec = regrade.execute(run_id_c, (variant_c, native), scenario_c, services) => rec.map(|r| Some((r, None))),
                        };
                        (CacheSlots::default(), res)
                    });
                    continue;
                }
                let (plane, target) = runtime.as_ref().context("missing target for reply generation")?;
                let world_tpl = Arc::clone(&world_template);
                let plane_c = Arc::clone(plane);
                let target_c = Arc::clone(target);
                let ready = warm_gate.lead(item.variant_idx);
                let slots = CacheSlots {
                    warms_prefix: ready.is_some(),
                    episode: cell_cache.cloned().map(|c| (c, item.cache_key.clone())),
                    generation: gen_cache.cloned().map(|c| (c, item.gen_key.clone())),
                    prefix: prefix_cache_opt.cloned().map(|c| (c, item.prefix_key.clone(), variant.clone())),
                };
                let shared_entity_guards = entity_guards[item.variant_idx].clone();
                let cache_scope = Some(derive_cache_scope_key(
                    variant_c.agent_version.as_deref().unwrap_or(&variant_c.id),
                    &variant_c.execution_hash(),
                    scenario_c.trace_seed.as_ref().and_then(|t| t.source_conversation_id.as_deref()),
                    None,
                    None,
                ));

                let progress = observer.as_ref().and_then(|obs| obs.on_episode_progress.clone());
                futs.spawn(async move {
                    let snapshots = retain || slots.episode.is_some() || slots.generation.is_some() || slots.prefix.is_some();
                    let request = EpisodeRequest {
                        run_id: &run_id_c,
                        variant: &variant_c,
                        scenario: &scenario_c,
                        trial: item.trial,
                        seed: item.seed,
                        clock_now: None,
                        cache_scope_key: cache_scope,
                        prefix_ready: ready.clone(),
                        guards: &variant_c.guards,
                        shared_entity_guards,
                        world_template: &world_tpl,
                        plane: &plane_c,
                        target: &target_c,
                        llm: &llm_c,
                        judge: &judge_c,
                        decision: Some(&decision_c),
                        use_judge_cache,
                        episode_budget_microusd,
                        run_spend_microusd: run_spend_c,
                        run_budget_microusd,
                        episode_timeout_secs,
                        model_pricing: &pricing_c,
                        cancel: cancel_c,
                        start: episode_start,
                    };
                    let res = run_episode_with_meta(request, progress.as_ref(), snapshots)
                        .await
                        .map(|opt| opt.map(|(rec, meta)| (rec, Some(meta))));
                    if let Some(ready) = ready {
                        ready.signal();
                    }
                    (slots, res)
                });
            }

            let joined = tokio::select! {
                biased;
                joined = futs.join_next() => joined,
                () = warm_gate.released() => continue,
            };
            let Some(joined) = joined else {
                break;
            };
            let result: (CacheSlots, _) = match joined.map_err(anyhow::Error::from) {
                Ok((_, Err(error))) if hosted && error.is::<crate::hosted_turn::UnsentEpisode>() => {
                    refusal.get_or_insert(error);
                    continue;
                }
                Err(error) | Ok((_, Err(error))) => {
                    if task_error.is_none() {
                        task_error = Some(error);
                        futs.abort_all();
                    }
                    continue;
                }
                Ok(_) if hosted && task_error.is_some() => continue,
                Ok(result) => result,
            };
            let (slots, Ok(Some((mut rec, meta_opt)))) = result else {
                continue;
            };
            if uncertain() {
                continue;
            }
            phases.observe(&rec, meta_opt.as_ref());
            if !rec.resolved_models.is_empty() {
                resolved_models.entry(rec.variant_id.clone()).or_default().extend(rec.resolved_models.iter().cloned());
            }
            if let Some(ref mut tel) = rec.telemetry {
                tel.wave_index = if slots.warms_prefix { 0 } else { wave_idx };
                tel.is_warming_wave = slots.warms_prefix;
            }
            if rec.error.is_none()
                && rec.grade.status != GradeStatus::NotComparable
                && (slots.generation.is_some() || slots.prefix.is_some())
                && let Some(meta) = meta_opt
            {
                let cached_gen = CachedGeneration { record: rec.clone(), tools_observable: meta.tools_observable };
                if let Some((cache, key)) = &slots.generation {
                    cache.put_generation(key, &cached_gen);
                }
                if let Some((cache, key, variant)) = &slots.prefix
                    && !rec.turns.is_empty()
                {
                    let prefix = CachedPrefix {
                        handler_digests: (*world_handler_digests).clone(),
                        guards: variant.guards.clone(),
                        guards_decision_digest: guards_decision_digest.clone(),
                        error_envelope_hint: variant.tool_surface.error_envelope_hint.clone(),
                        generation: cached_gen,
                    };
                    cache.put_prefix(key, &prefix);
                }
            }
            if rec.error.is_none()
                && rec.grade.status == GradeStatus::Graded
                && let Some((cache, key)) = &slots.episode
            {
                cache.put(key, &rec);
            }
            let rec = match episode_log.as_mut() {
                Some(log) => save_episode(log, rec),
                None => Ok(rec),
            };
            let rec = match rec {
                Ok(episode) => episode,
                Err(error) => {
                    if task_error.is_none() {
                        task_error = Some(error);
                        futs.abort_all();
                    }
                    continue;
                }
            };
            summary.complete(rec, observer.as_ref()).await?;
        }
        if task_error.is_some() || refusal.is_some() {
            break;
        }

        if let Some(completed_trial) = wave_trial
            && !cancel.is_cancelled()
            && !uncertain()
            && search_budget_left()
            && matches!(spec.strategy, SearchStrategy::EarlyStop | SearchStrategy::Halving)
            && spec.variants.len() > 1
        {
            let obs_guard = &summary.observations;
            let base_obs = obs_guard.get(&baseline_id).cloned().unwrap_or_default();
            let scenarios_idx = scenario_index(spec);
            let cluster_of = |id: &str| scenarios_idx.get(id).map_or_else(|| id.to_string(), |s| s.cluster_key().to_string());
            let total_spec_clusters = spec.scenarios.iter().map(super::spec::ScenarioSpec::cluster_key).collect::<HashSet<_>>().len();
            let num_candidates = spec.variants.len().saturating_sub(1).max(1);
            for (variant_idx, v) in spec.variants.iter().enumerate() {
                if v.id == baseline_id
                    || pruned_variants.contains_key(&v.id)
                    || last_planned[variant_idx].is_none_or(|last| last <= completed_trial)
                {
                    continue;
                }
                let cand_obs = obs_guard.get(&v.id).cloned().unwrap_or_default();
                if let Some(reason) = should_prune_candidate_clustered_with_looks(
                    &base_obs,
                    &cand_obs,
                    MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT,
                    total_spec_clusters,
                    num_candidates,
                    max_looks,
                    cluster_of,
                ) {
                    pruned_variants.insert(v.id.clone(), PruneReason::Statistical(reason));
                }
            }
        }

        if let Some(pilot_trials) = pilot
            && wave_trial == Some(pilot_trials - 1)
        {
            if summary.completed() != pilot_trials * spec.scenarios.len() * spec.variants.len() || summary.unscored {
                pilot_note = Some("Pilot has missing or unscored results. Kept the planned trial count.".to_string());
                continue;
            }
            let obs_guard = &summary.observations;
            let scenarios = scenario_index(spec);
            let cluster_of = |id: &str| scenarios.get(id).map_or_else(|| id.to_string(), |s| s.cluster_key().to_string());
            let contract = Contract::new(spec.decision.and_then(|d| d.margin), spec.variants.len() - 1);
            let none = Vec::new();
            let base_obs = obs_guard.get(&baseline_id).unwrap_or(&none);
            let needs: Vec<Option<usize>> = spec
                .variants
                .iter()
                .filter(|v| v.id != baseline_id)
                .map(|v| {
                    let evidence = assess(base_obs, obs_guard.get(&v.id).unwrap_or(&none), contract, cluster_of)?;
                    trials_to_settle(&evidence, contract.alpha, spec.trials)
                })
                .collect();
            let limit = needs.iter().flatten().max().copied().unwrap_or(pilot_trials).max(pilot_trials);
            trial_limit = Some(limit);
            if limit < spec.trials {
                pilot_note = Some(if needs.iter().all(Option::is_none) {
                    format!(
                        "Stopped after the {pilot_trials}-trial pilot: the estimated variance calls for more independent scenarios rather than more trials."
                    )
                } else {
                    format!("Ran {limit} of {} trials based on the pilot variance estimate.", spec.trials)
                });
            }
        }
    }

    // 8. Shut down targets and intercept plane
    let closing_at = bounded.then(Instant::now);
    if let Some((plane, target)) = runtime {
        target.shutdown().await;
        plane.shutdown();
    }
    if let Some(error) = task_error.or(refusal) {
        return Err(match episode_log {
            Some(log) => log.abandon(error),
            None => error,
        });
    }
    let rate_limits = llm.rate_limit_telemetry();
    if inference.as_ref().is_some_and(|client| client.unresolved()) {
        anyhow::bail!("hosted inference outcome unresolved; reconcile before resuming");
    }

    // 9. Aggregate metrics, statistical comparisons, warnings, and write canonical artifacts
    let wall_ms = crate::wire::duration_ms(wall_start.elapsed().max(std::time::Duration::from_millis(1)));
    let wall_seconds = wall_ms as f64 / 1_000.0;
    let per_second = |count: usize| count as f64 / wall_seconds;
    let completed_episodes = summary.completed();
    let total_tool_calls = summary.tool_calls;
    let total_guard_blocks = summary.guard_blocks;
    let (fork_p50_us, fork_p99_us, proxy_p50_us, proxy_p99_us) = if bounded {
        (0, 0, 0, 0)
    } else {
        (
            percentile_u64(&mut summary.fork_times, 0.50),
            percentile_u64(&mut summary.fork_times, 0.99),
            percentile_u64(&mut summary.proxy_times, 0.50),
            percentile_u64(&mut summary.proxy_times, 0.99),
        )
    };
    let total_input_tokens = summary.usage.input_tokens;
    let total_cache_read_tokens = summary.usage.cache_read_tokens;
    let total_cache_write_tokens = summary.usage.cache_write_tokens;
    let total_output_tokens = summary.usage.output_tokens;
    let cache_read_ratio = summary.usage.cache_read_ratio();
    let total_cost_usd = summary.total_cost_usd;
    if require_settlement || inference.is_some() {
        let settled = llm.run_budget.close(&run_spend_microusd);
        anyhow::ensure!(
            total_cost_usd.is_finite()
                && total_cost_usd >= 0.0
                && total_cost_usd * 1_000_000.0 < 9_007_199_254_740_992.0
                && settled.is_some()
                && settled == summary.receipt_microusd,
            "simulation costs could not be verified"
        );
    }
    // A refusal can happen during the final episode, even when no work was
    // pruned. Report settled usage, not reservations still awaiting an outcome.
    let budget_exhausted = llm.run_budget.exhausted() || llm.run_budget.committed(&run_spend_microusd) > run_budget_microusd;
    if let Some(obs) = observer.as_ref()
        && budget_exhausted
    {
        (obs.on_event)(RunEvent::BudgetExhausted { spent_usd: total_cost_usd, budget_usd: spec.budget_usd }).await;
    }
    let local_budget_stop = !hosted && budget_exhausted;
    pruned_variants.retain(|variant_id, _| pruned_episodes_by_variant.get(variant_id).is_some_and(|count| *count > 0));
    let (judge_cache_hits, judge_cache_misses) = judge.stats();
    let (decision_cache_hits, decision_cache_misses) = decision_engine.stats();

    let bounded_receipt = closing_at
        .zip(summary.bounded_variants(spec, &baseline_id, &pruned_variants, &pruned_episodes_by_variant))
        .map(|(closing_at, variants)| BoundedFinalization { started_at: wall_start, closing_at, variants });
    let records = summary.records;
    let results = if bounded { Vec::new() } else { complete_results(&summary.scenarios, summary.rows, carried) };
    let replay_coverage = summary.coverage;
    let scope = summary.scope;
    let request_fidelity = summary.fidelity.finish();
    let (variants, sets, warnings, recorded_baseline, next_step) = if bounded {
        (Vec::new(), Vec::new(), Vec::new(), None, None)
    } else if selection.is_some() {
        (
            Vec::new(),
            Vec::new(),
            vec![if cell_selection.is_some() {
                "Only selected cells are included; combine the full grid before comparing variants.".to_string()
            } else {
                "Only selected repair cells are included; combine them with the original results before comparing variants.".to_string()
            }],
            None,
            None,
        )
    } else {
        let inputs = ComparisonInputs {
            scheduled_trials: trial_limit.unwrap_or(spec.trials),
            spec,
            scenarios: summary.scenarios,
            baseline_id: &baseline_id,
            observations: &summary.observations,
            records: &records,
            carried,
            results: &results,
            pruned: &pruned_variants,
        };
        let mut variants = compare_variants_measured(&inputs, &summary.measures, None);
        for variant in &mut variants {
            variant.pruned_episodes = pruned_episodes_by_variant.get(&variant.variant_id).copied().unwrap_or_default();
        }
        let mut sets = compare_sets_measured(&inputs, &summary.measures);
        let mut warnings = crate::stats::trial_noise_warnings(&variants, None);
        warnings.extend(crate::stats::unscorable_share_warnings(&variants));
        warnings.extend(crate::plan::experiment_warnings(spec));
        warnings.extend(identical_measure_warnings(&summary.measures, &baseline_id));
        warnings.extend(pilot_note);
        warnings.extend(halving_note);
        if search_only {
            warnings.push(
                "Adaptive search, pilot sizing or unknown input design cannot confirm a decision or ship recommendation; rerun a fixed-horizon full comparison with fresh data (--no-cache)."
                    .to_string(),
            );
        } else if cache_hits > 0 || regraded_episodes > 0 || causal_prefix_reused_episodes > 0 {
            warnings.push("Reused fixed-horizon data are not independent new evidence. Use --no-cache for fresh episodes.".into());
        }
        if local_budget_stop {
            warnings.push(format!("Run budget exhausted. Episodes skipped: {budget_skipped_episodes}. Check budget_usd before rerunning."));
        }
        if carried.iter().any(|c| c.guard_stats.is_none()) {
            warnings.push("Carried episodes lack guard and critical-check details. Guard activity is omitted on affected variants; critical counts reflect new episodes only.".to_string());
        } else if !carried.is_empty() {
            warnings.push("Carried episodes lack per-check critical details; critical counts reflect new episodes only.".to_string());
        }

        let baseline = summarize_outcomes(spec.scenarios.iter().filter_map(|s| s.trace_seed.as_ref().map(|t| &t.recorded_outcome)));
        let recorded_baseline = (baseline.seed_count > 0).then_some(baseline);
        let replay_only = !spec.scenarios.is_empty() && spec.scenarios.iter().all(crate::grader::replay_without_outcome_grading);
        let next_step = Some(
            if variants.iter().any(|v| v.verdict == "ERROR" || (!v.is_baseline && v.critical.is_some_and(|c| c.failed > 0))) {
                select_next_step(&variants)
            } else if budget_exhausted {
                NextStepRecommendation {
                    action: "BUDGET_EXHAUSTED".into(),
                    target_variant: None,
                    rationale: "Check the run budget and rerun before deciding.".into(),
                }
            } else if replay_only {
                let incomplete = completed_episodes < planned_episodes || summary.incomplete;
                NextStepRecommendation {
                    action: if incomplete { "REPLAY_INCOMPLETE" } else { "NO_OUTCOME_GRADING" }.into(),
                    target_variant: None,
                    rationale: if incomplete {
                        "No outcome grading configured. Inspect incomplete recordings, execution errors or failed limits."
                    } else {
                        "No outcome grading configured."
                    }
                    .into(),
                }
            } else if replay_coverage.as_ref().is_some_and(|c| c.episodes_with_misses > 0) && variants.iter().all(|v| v.completed == 0) {
                NextStepRecommendation {
                    action: "CHECK_REPLAY_COVERAGE".into(),
                    target_variant: None,
                    rationale: "No scored episodes. Check recording misses before comparing outcomes.".into(),
                }
            } else {
                let mut recommendation = select_next_step(&variants);
                if matches!(recommendation.action.as_str(), "SHIP_WINNER" | "DECISION_MET") {
                    let target = variants.iter().find(|v| Some(&v.variant_id) == recommendation.target_variant.as_ref());
                    let name = target.map_or("the selected candidate", |v| v.variant_name.as_str());
                    if search_only {
                        recommendation.rationale = format!(
                            "'{name}' needs confirmation. Rerun it in a fixed-horizon full comparison with fresh data (--no-cache) before shipping."
                        );
                        recommendation.action = "RERUN_FULL_TO_CONFIRM".to_string();
                    } else if let Some(pairs) = target.and_then(|v| v.evidence.as_ref()?.observed.as_ref()?.scope_pairs)
                        && let Some(reason) = pairs.release_veto()
                    {
                        let limit = if pairs.recorded_state == pairs.total() { " from recorded states only" } else { "" };
                        recommendation.rationale = format!(
                            "'{name}' met the comparison{limit}. {reason}. Run it end to end without recorded histories before shipping."
                        );
                        recommendation.action = "CONFIRM_END_TO_END".to_string();
                    }
                }
                recommendation
            },
        );
        crate::comparison::apply_design_vetoes(&mut variants, search_only, budget_exhausted);
        for set in &mut sets {
            crate::comparison::apply_design_vetoes(&mut set.variants, search_only, budget_exhausted);
        }
        (variants, sets, warnings, recorded_baseline, next_step)
    };

    let sample_failure_simpack = episode_log.map(artifacts::EpisodeLog::publish).transpose()?.flatten();

    let cell_telemetry = summary.cells.finish();
    let forecast_backtest = pre_run_forecast.map(|forecast| backtest_forecast(&forecast, &cell_telemetry, total_cost_usd, wall_ms));
    let mut report = RunReport {
        run_id: run_id.clone(),
        spec_name: spec.name.clone(),
        engine_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        created_at: Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        strategy: spec.strategy,
        search_only,
        wave_cache_warming: do_warm,
        concurrency,
        planned_episodes,
        scheduled_per_variant: selection.is_none().then(|| spec.scenarios.len() * trial_limit.unwrap_or(spec.trials)),
        completed_episodes,
        carried_episodes: carried.len(),
        cache_hits,
        regraded_episodes,
        causal_prefix_reused_episodes,
        pruned_episodes,
        budget_exhausted,
        budget_skipped_episodes,
        wall_ms,
        world_compile_us,
        target_boot_ms,
        agent_llm_ms: phases.agent_ms,
        simulator_ms: phases.simulator_ms,
        tool_exec_ms: phases.tool_us.map(|us| us / 1_000),
        grading_ms: phases.grading_us.map(|us| us / 1_000),
        episodes_per_sec: per_second(completed_episodes - carried.len()),
        total_tool_calls,
        total_guard_blocks,
        tool_calls_per_sec: per_second(total_tool_calls),
        fork_p50_us,
        fork_p99_us,
        proxy_p50_us,
        proxy_p99_us,
        total_input_tokens,
        total_cache_read_tokens,
        total_cache_write_tokens,
        total_output_tokens,
        cache_read_ratio,
        total_cost_usd,
        judge_cache_hits,
        judge_cache_misses,
        decision_cache_hits,
        decision_cache_misses,
        next_step,
        release: (!variants.is_empty()).then(|| crate::comparison::run_release(&variants, spec.decision.is_some(), budget_exhausted)),
        decision: spec.decision,
        pre_run,
        unused_scenarios,
        recorded_baseline,
        replay_coverage,
        scope: Some(scope),
        request_fidelity,
        rate_limits: Some(rate_limits.clone()),
        cell_telemetry,
        forecast_backtest,
        stamp: Some(crate::stamp::stamp_run(spec, &judge.config().model, &resolved_models)),
        variants,
        run_dir: write_artifacts.then(|| run_dir.display().to_string()),
        html_report: None,
        sample_failure_simpack,
        sets,
        warnings,
        scenario_results: if delivery == RunDelivery::Compact && !write_artifacts { Vec::new() } else { results },
    };

    if write_artifacts {
        let report_path = run_dir.join("report.json");
        std::fs::write(&report_path, serde_json::to_vec_pretty(&report)?).with_context(|| format!("write {}", report_path.display()))?;
    }

    // INVARIANT: hosted streams use termination for the stop, but saved comparisons need the flag in report.json.
    report.budget_exhausted = local_budget_stop;
    Ok(RunOutcome { report, records, rate_limits, bounded: bounded_receipt })
}

pub(crate) fn stable_seed(scenario_id: &str, trial: usize) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in scenario_id.as_bytes().iter().chain(&trial.to_le_bytes()) {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Helper for `TargetSpec` defaults in tests.
fn _assert_target_spec(_: &TargetSpec, _: &VariantSpec) {}
