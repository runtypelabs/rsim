//! Read-only execution preview. No provider, judge, agent, hook, or SQLite world is started.

use crate::cache::EpisodeCache;
use crate::evidence::{PreRunEstimate, pre_run_line};
use crate::forecast::{CellForecast, EpisodeCacheStatus, ExecutionForecast, build_execution_forecast};
use crate::is_default as is_zero_usize;
use crate::judge::{JudgeConfig, JudgeEngine};
use crate::prefix_reuse::{PrefixReuseDecision, plan_causal_prefix_reuse};
use crate::scheduler::{RunOptions, pre_run_estimate_for, prepare_spec};
use crate::spec::{LlmSpec, RunSpec, ScenarioSpec, SearchStrategy, VariantSpec, content_hash};
use anyhow::{Context, Result};
use serde::Serialize;
use std::fmt::{self, Display, Formatter};

/// Hash each large input once, rather than once per episode in the cross product.
pub(crate) struct CacheKeys {
    common: String,
    gen_common: String,
    prefix_common: String,
    guards_decision_digest: String,
    /// `(full_variant_hash, surface_hash, full_or_gen_eligible)`
    variants: Vec<(String, String, bool)>,
    /// `(full_scenario_hash, generation_only_hash, full_cache_eligible, prefix_eligible)`
    scenarios: Vec<(String, String, bool, bool)>,
    target_is_native: bool,
}

pub(crate) fn adaptive_design(strategy: SearchStrategy, variants: usize, pilot: Option<usize>, trials: Option<usize>) -> bool {
    (strategy != SearchStrategy::Full && variants != 1) || pilot.is_some_and(|p| trials.is_none_or(|n| p < n))
}

pub(crate) fn search_only(spec: &RunSpec, unverified_inputs: bool) -> bool {
    unverified_inputs || adaptive_design(spec.strategy, spec.variants.len(), spec.decision.and_then(|d| d.pilot_trials), Some(spec.trials))
}

impl CacheKeys {
    pub(crate) fn new(spec: &RunSpec, judge: &JudgeConfig, search: bool) -> Self {
        // Everything a generation depends on besides the variant and scenario; the two keys differ in which world hash they see.
        let generation_hash = |version: &str, world: String| {
            content_hash(&(
                version,
                world,
                &spec.llm,
                &spec.model_pricing,
                &spec.catalog_pricing,
                spec.episode_budget_usd,
                spec.turn_timeout(),
                spec.llm_timeout(),
                spec.target.code_fingerprint(None),
            ))
        };
        let gen_common = generation_hash(if search { "gen-v3-search" } else { "gen-v3-fixed" }, spec.world_hash());
        let prefix_common = generation_hash(if search { "prefix-v2-search" } else { "prefix-v2-fixed" }, spec.world.surface_hash());
        let guards_decision_digest = content_hash(&(&spec.decision_llm, &spec.decision_model));
        let common = content_hash(&("v9", &gen_common, &spec.judge_llm, &spec.decision_llm, &spec.decision_model, judge));
        let variants = spec
            .variants
            .iter()
            .map(|v| {
                let eligible = !spec.shared_entity_guards && v.mutation.wire_hook.is_none();
                let has_semantic_guard =
                    v.guards.iter().any(|g| g.is_active() && matches!(g.rule, crate::guards::GuardRule::SemanticPredicate { .. }));
                let hash = if has_semantic_guard {
                    content_hash(&(serde_json::json!(v), &spec.decision_llm, &spec.decision_model))
                } else {
                    content_hash(&serde_json::json!(v))
                };
                (hash, v.surface_hash(), eligible)
            })
            .collect();
        let scenarios = spec
            .scenarios
            .iter()
            .map(|s| {
                let eligible = !s.assertions.iter().any(|a| a.check.uses_external_callback());
                let prefix_ok = s.dynamic_persona.is_none();
                (spec.scenario_hash(s), spec.scenario_generation_hash(s), eligible, prefix_ok)
            })
            .collect();
        Self { common, gen_common, prefix_common, guards_decision_digest, variants, scenarios, target_is_native: spec.target.is_native() }
    }

    pub(crate) fn eligible(&self, variant: usize, scenario: usize) -> bool {
        self.variants[variant].2 && self.scenarios[scenario].2
    }

    pub(crate) fn generation_eligible(&self, variant: usize) -> bool {
        self.variants[variant].2
    }

    pub(crate) fn prefix_eligible(&self, variant: usize, scenario: usize) -> bool {
        self.target_is_native && self.variants[variant].2 && self.scenarios[scenario].3
    }

    pub(crate) fn guards_decision_digest(&self) -> &str {
        &self.guards_decision_digest
    }

    pub(crate) fn key(&self, variant: usize, scenario: usize, trial: usize) -> String {
        content_hash(&(&self.common, &self.variants[variant].0, &self.scenarios[scenario].0, trial))
    }

    pub(crate) fn generation_key(&self, variant: usize, scenario: usize, trial: usize) -> String {
        content_hash(&(&self.gen_common, &self.variants[variant].0, &self.scenarios[scenario].1, trial))
    }

    pub(crate) fn prefix_key(&self, variant: usize, scenario: usize, trial: usize) -> String {
        content_hash(&(&self.prefix_common, &self.variants[variant].1, &self.scenarios[scenario].1, trial))
    }
}

#[derive(Serialize)]
pub struct ExecutionPlan {
    pub format_version: u8,
    pub baseline: String,
    pub variants: Vec<VariantPlan>,
    pub strategy: SearchStrategy,
    pub scenarios: usize,
    pub clusters: usize,
    pub unused_clusters: usize,
    pub trials: usize,
    pub pilot_trials: Option<usize>,
    pub planned_episodes: usize,
    pub cache_matches: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub regrade_matches: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub prefix_reuse_matches: usize,
    pub fresh_episodes: usize,
    pub estimated_fresh_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast: Option<ExecutionForecast>,
    pub concurrency: usize,
    pub budget_usd: f64,
    pub episode_budget_usd: f64,
    pub warm_first_wave: bool,
    pub judge_checks: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub decision_checks: usize,
    pub critical_checks: usize,
    pub ungraded_scenarios: usize,
    pub pre_run_estimate: Option<PreRunEstimate>,
    pub warnings: Vec<String>,
}

debug_fields!(ExecutionPlan, format_version, scenarios, clusters, trials);

#[derive(Serialize)]
pub struct VariantPlan {
    pub id: String,
    pub changes: Vec<&'static str>,
    pub cache_matches: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub regrade_matches: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub prefix_reuse_matches: usize,
    pub fresh_episodes: usize,
}

debug_fields!(VariantPlan, cache_matches, regrade_matches, prefix_reuse_matches, fresh_episodes);

fn changes(base: &VariantSpec, other: &VariantSpec) -> Vec<&'static str> {
    [
        (base.model != other.model, "model"),
        (base.agent_version != other.agent_version, "agent version"),
        (base.system_prompt != other.system_prompt, "system prompt"),
        (base.memory != other.memory, "injected memory"),
        (base.skills != other.skills, "injected skills"),
        (serde_json::json!(base.tool_surface) != serde_json::json!(other.tool_surface), "tool surface"),
        (serde_json::json!(base.mutation) != serde_json::json!(other.mutation), "wire mutation"),
        (serde_json::json!(base.guards) != serde_json::json!(other.guards), "guards"),
    ]
    .into_iter()
    .filter_map(|(changed, name)| changed.then_some(name))
    .collect()
}

pub(crate) fn experiment_warnings(spec: &RunSpec) -> Vec<String> {
    let mut warnings = Vec::new();
    if spec.variants.iter().filter(|v| v.is_baseline).count() > 1 {
        warnings.push("Multiple variants are marked as baseline. Using the first marked variant for this legacy comparison.".into());
    }
    if matches!(spec.llm, LlmSpec::Mock { .. }) {
        if spec.target.is_native() {
            warnings.push("Mock target: replies and target costs are simulated, not measurements of a live model.".into());
        } else {
            warnings.push("Only intercepted model calls are mocked. Your external target still runs and may incur real costs.".into());
        }
        if spec.judge_llm.as_ref().is_none_or(|j| matches!(j, LlmSpec::Mock { .. }))
            && spec.scenarios.iter().any(|s| s.assertions.iter().any(|a| a.check.uses_llm_judge()))
        {
            warnings.push("Mock judge: heuristic scores test wiring only, not the meaning or correctness of a reply.".into());
        }
    }
    if spec.variants.iter().any(|v| !v.skills.is_empty() || v.memory.is_some()) {
        warnings.push("Injected blocks test context, not skill discovery or memory retrieval.".into());
    }
    if spec.target.is_native() {
        let recorded_system = spec
            .scenarios
            .iter()
            .filter_map(|s| s.trace_seed.as_ref())
            .filter(|seed| seed.opening_messages.first().is_some_and(|m| m["role"] == "system"))
            .count();
        if recorded_system > 0 && spec.variants.iter().any(|v| !v.effective_system_prompt().is_empty()) {
            warnings.push(format!("In {recorded_system} scenarios the recording supplies a system message. It can replace the variant prompt and injected blocks. Verify the first request or use a wire mutation."));
        }
        if spec.scenarios.iter().all(|s| s.trace_seed.is_none()) {
            for v in &spec.variants {
                let surface = &v.tool_surface;
                let unknown: std::collections::BTreeSet<_> = surface
                    .hide_tools
                    .iter()
                    .chain(&surface.only_tools)
                    .chain(surface.aliases.keys())
                    .chain(surface.help_text_overrides.keys())
                    .filter(|name| !spec.world.tools.iter().any(|t| &t.name == *name))
                    .collect();
                if !unknown.is_empty() {
                    warnings
                        .push(format!("{} references tools absent from the world: {unknown:?}. Check which tools reach the model.", v.id));
                }
            }
        }
    }
    warnings
}

/// Computes per-cell cache/regrade/prefix-reuse counts and an honest [`ExecutionForecast`]
/// from the local cache without executing any target, judge, or provider calls.
pub(crate) fn compute_plan_forecast(
    spec: &RunSpec,
    cache: Option<&EpisodeCache>,
    keys: Option<&CacheKeys>,
    causal_prefix_reuse: bool,
    warm_first_wave: bool,
) -> (Vec<(usize, usize, usize)>, ExecutionForecast, Option<f64>) {
    let mut variant_counts = Vec::with_capacity(spec.variants.len());
    let mut cell_forecasts = Vec::with_capacity(spec.variants.len() * spec.scenarios.len());
    let mut estimated_fresh_cost_usd = Some(0.0);

    for (vi, variant) in spec.variants.iter().enumerate() {
        let mut v_matches = 0usize;
        let mut v_regrades = 0usize;
        let mut v_prefix_reuses = 0usize;
        for (si, scenario) in spec.scenarios.iter().enumerate() {
            let scan = scan_cell_cache(spec, variant, scenario, cache, keys, causal_prefix_reuse, (vi, si));

            v_matches += scan.seen;
            v_regrades += scan.regraded;
            v_prefix_reuses += scan.prefix_reused;
            let fresh_here = spec.trials.saturating_sub(scan.seen + scan.regraded + scan.prefix_reused);
            let uses_model_grading = scenario.assertions.iter().any(|a| a.check.uses_llm_judge() || a.check.uses_decision_model());

            let prediction = scan.predict(fresh_here, uses_model_grading, warm_first_wave, &mut estimated_fresh_cost_usd);

            cell_forecasts.push(CellForecast {
                variant_id: variant.id.clone(),
                scenario_id: scenario.id.clone(),
                planned_trials: spec.trials,
                cache_hits: scan.seen,
                regrade_matches: scan.regraded,
                prefix_reuse_matches: scan.prefix_reused,
                fresh_episodes: fresh_here,
                observed_cold_samples: scan.cold_costs.len(),
                observed_warm_samples: scan.warm_costs.len(),
                predicted_cost_usd: prediction.cost_usd,
                predicted_mean_latency_ms: prediction.mean_latency_ms,
                predicted_regrade_latency_ms: prediction.regrade_latency_ms,
            });
        }
        variant_counts.push((v_matches, v_regrades, v_prefix_reuses));
    }

    let forecast = build_execution_forecast(cell_forecasts, spec.concurrency.max(1), warm_first_wave);
    (variant_counts, forecast, estimated_fresh_cost_usd)
}

struct CellCacheScan {
    seen: usize,
    fresh_samples_seen: usize,
    regraded: usize,
    prefix_reused: usize,
    fresh_total_cost: f64,
    cold_costs: Vec<f64>,
    warm_costs: Vec<f64>,
    cold_lats: Vec<f64>,
    warm_lats: Vec<f64>,
    fork_costs: Vec<f64>,
    fork_lats: Vec<f64>,
    grading_costs: Vec<f64>,
    grading_lats: Vec<f64>,
    cold_trial_0_cached: bool,
}

struct CellPrediction {
    cost_usd: Option<f64>,
    mean_latency_ms: Option<f64>,
    regrade_latency_ms: Option<f64>,
}

fn scan_cell_cache(
    spec: &RunSpec,
    variant: &VariantSpec,
    scenario: &ScenarioSpec,
    cache: Option<&EpisodeCache>,
    keys: Option<&CacheKeys>,
    causal_prefix_reuse: bool,
    indices: (usize, usize),
) -> CellCacheScan {
    let (vi, si) = indices;
    let mut seen = 0usize;
    let mut fresh_samples_seen = 0usize;
    let mut regraded = 0usize;
    let mut prefix_reused = 0usize;
    let mut fresh_total_cost = 0.0_f64;
    let mut cold_costs = Vec::new();
    let mut warm_costs = Vec::new();
    let mut cold_lats = Vec::new();
    let mut warm_lats = Vec::new();
    let mut fork_costs = Vec::new();
    let mut fork_lats = Vec::new();
    let mut grading_costs = Vec::new();
    let mut grading_lats = Vec::new();
    let mut cold_trial_0_cached = false;

    if let (Some(cache), Some(keys)) = (cache, keys) {
        for t in 0..spec.trials {
            if keys.eligible(vi, si)
                && let Some(episode) = cache.get(&keys.key(vi, si, t))
            {
                seen += 1;
                grading_costs.push(episode.judge_cost_usd);
                // Legacy cache entry without `telemetry`: treat as full fresh observation.
                let tel = episode.telemetry.as_ref();
                let wall_ms = episode.wall_time_ms();
                grading_lats.push(tel.map_or(episode.grade.grade_us / 1_000, |tel| tel.grading_ms) as f64);
                match tel.map_or(EpisodeCacheStatus::Fresh, |tel| tel.cache_status) {
                    EpisodeCacheStatus::Fresh => {
                        fresh_samples_seen += 1;
                        fresh_total_cost += episode.cost_usd;
                        cold_trial_0_cached |= t == 0;
                        if tel.is_none_or(|tel| tel.is_warming_wave || tel.wave_index == 0) {
                            cold_costs.push(episode.cost_usd);
                            cold_lats.push(wall_ms);
                        } else {
                            warm_costs.push(episode.cost_usd);
                            warm_lats.push(wall_ms);
                        }
                    }
                    EpisodeCacheStatus::CausalPrefixReused => {
                        fork_costs.push(episode.cost_usd);
                        fork_lats.push(wall_ms);
                    }
                    EpisodeCacheStatus::Regraded => grading_lats.push(wall_ms),
                    EpisodeCacheStatus::EpisodeCacheHit => {}
                }
            } else if keys.generation_eligible(vi) && cache.has_generation(&keys.generation_key(vi, si, t)) {
                regraded += 1;
            } else if causal_prefix_reuse
                && keys.prefix_eligible(vi, si)
                && let Some(prior) = cache.get_prefix(&keys.prefix_key(vi, si, t))
            {
                match plan_causal_prefix_reuse(spec, variant, scenario, &variant.guards, keys.guards_decision_digest(), prior) {
                    PrefixReuseDecision::ReuseFullGeneration(_) => regraded += 1,
                    PrefixReuseDecision::ForkAtTurn { .. } => prefix_reused += 1,
                    PrefixReuseDecision::RestartFromTurn0 => {}
                }
            }
        }
    }

    CellCacheScan {
        seen,
        fresh_samples_seen,
        regraded,
        prefix_reused,
        fresh_total_cost,
        cold_costs,
        warm_costs,
        cold_lats,
        warm_lats,
        fork_costs,
        fork_lats,
        grading_costs,
        grading_lats,
        cold_trial_0_cached,
    }
}

impl CellCacheScan {
    fn predict(
        &self,
        fresh_here: usize,
        uses_model_grading: bool,
        warm_first_wave: bool,
        estimated_fresh_cost_usd: &mut Option<f64>,
    ) -> CellPrediction {
        let mean = |xs: &[f64]| if xs.is_empty() { None } else { Some(crate::stats::mean(xs)) };
        let all_fresh_cost_mean = if self.fresh_samples_seen > 0 && self.fresh_total_cost > 0.0 {
            Some(crate::stats::mean_from_total(self.fresh_total_cost, self.fresh_samples_seen))
        } else {
            None
        };
        let cold_cost_mean = mean(&self.cold_costs).filter(|c| *c > 0.0).or(all_fresh_cost_mean);
        let warm_cost_mean = mean(&self.warm_costs).filter(|c| *c > 0.0);
        let cold_lat_mean = mean(&self.cold_lats);
        let warm_lat_mean = mean(&self.warm_lats);
        let fork_cost_mean = mean(&self.fork_costs).filter(|c| *c > 0.0).or(cold_cost_mean);
        let fork_lat_mean = mean(&self.fork_lats).or(warm_lat_mean).or(cold_lat_mean);

        let fresh_cost_opt = if fresh_here == 0 {
            Some(0.0)
        } else {
            match (cold_cost_mean, warm_cost_mean) {
                (Some(cold), Some(warm)) if warm_first_wave => {
                    let cold_needed = usize::from(!self.cold_trial_0_cached).min(fresh_here);
                    let warm_needed = fresh_here.saturating_sub(cold_needed);
                    Some(crate::stats::total_from_mean(cold, cold_needed) + crate::stats::total_from_mean(warm, warm_needed))
                }
                (cold, warm) => cold.or(warm).map(|unit| crate::stats::total_from_mean(unit, fresh_here)),
            }
        };
        let fork_cost_opt =
            if self.prefix_reused == 0 { Some(0.0) } else { fork_cost_mean.map(|u| crate::stats::total_from_mean(u, self.prefix_reused)) };
        let regrade_cost_opt = if self.regraded == 0 || !uses_model_grading {
            Some(0.0)
        } else {
            mean(&self.grading_costs).map(|g| crate::stats::total_from_mean(g, self.regraded))
        };
        let predicted_cost_usd = fresh_cost_opt.zip(fork_cost_opt).zip(regrade_cost_opt).map(|((f, k), r)| f + k + r);

        let predicted_mean_latency_ms = if fresh_here > 0 {
            warm_lat_mean.or(cold_lat_mean)
        } else if self.prefix_reused > 0 {
            fork_lat_mean
        } else {
            Some(0.0)
        };
        let predicted_regrade_latency_ms = if self.regraded == 0 {
            None
        } else if !uses_model_grading {
            Some(mean(&self.grading_lats).unwrap_or(0.0))
        } else {
            mean(&self.grading_lats)
        };

        if fresh_here > 0 {
            *estimated_fresh_cost_usd = (*estimated_fresh_cost_usd)
                .filter(|_| self.fresh_samples_seen > 0 && self.fresh_total_cost > 0.0)
                .map(|cost| cost + crate::stats::mean_from_total(fresh_here as f64 * self.fresh_total_cost, self.fresh_samples_seen));
        }

        CellPrediction {
            cost_usd: predicted_cost_usd,
            mean_latency_ms: predicted_mean_latency_ms,
            regrade_latency_ms: predicted_regrade_latency_ms,
        }
    }
}

pub fn execution_plan(spec: &mut RunSpec, opts: &RunOptions) -> Result<ExecutionPlan> {
    let unused_clusters = opts.unused_scenarios + prepare_spec(spec, opts.spec_dir.as_deref())?;
    let base = spec.variants.iter().find(|v| v.is_baseline).unwrap_or(&spec.variants[0]);
    let judge = JudgeEngine::config_for_run(&spec.llm, spec.judge_llm.as_ref(), spec.judge_model.as_deref(), Some(&base.model))?;
    let per_variant = spec.scenarios.len().checked_mul(spec.trials).context("too many trials")?;
    let planned_episodes = per_variant.checked_mul(spec.variants.len()).context("too many episodes")?;
    let mut warnings = experiment_warnings(spec);
    let cache = if opts.use_cache && !spec.shared_entity_guards {
        let path = opts.output_dir.join(".rsim-cache.sqlite");
        let cache = EpisodeCache::existing(&path);
        if cache.is_none() && path.exists() {
            warnings.push("Could not read the local episode cache. Counting every episode as fresh.".into());
        }
        cache
    } else {
        None
    };
    let keys = cache.as_ref().map(|_| CacheKeys::new(spec, &judge, search_only(spec, false)));
    let mut variants = Vec::new();
    let mut cache_matches = 0;
    let mut regrade_matches = 0;
    let mut prefix_reuse_matches = 0;
    let mut judge_checks = 0;
    let mut decision_checks = 0;
    let mut critical_checks = 0;
    let mut ungraded_scenarios = 0;
    for scenario in &spec.scenarios {
        ungraded_scenarios += usize::from(scenario.assertions.is_empty() || crate::grader::replay_without_outcome_grading(scenario));
        let max_checks = spec.trials * spec.variants.len();
        for assertion in &scenario.assertions {
            critical_checks += max_checks * usize::from(assertion.critical);
            judge_checks += max_checks * usize::from(assertion.check.uses_llm_judge());
            decision_checks += max_checks * usize::from(assertion.check.uses_decision_model());
        }
    }
    let warm_first_wave = spec.wave_cache_warming && !matches!(spec.llm, LlmSpec::Mock { .. }) && per_variant > 1;
    let (variant_counts, forecast, estimated_fresh_cost_usd) =
        compute_plan_forecast(spec, cache.as_ref(), keys.as_ref(), opts.causal_prefix_reuse, warm_first_wave);
    for (variant, (matches, regrades, prefix_reuses)) in spec.variants.iter().zip(variant_counts) {
        let changes = changes(base, variant);
        if variant.id != base.id && changes.is_empty() {
            warnings.push(format!("{} has no declared behavior change from {}.", variant.id, base.id));
        }
        cache_matches += matches;
        regrade_matches += regrades;
        prefix_reuse_matches += prefix_reuses;
        variants.push(VariantPlan {
            id: variant.id.clone(),
            changes,
            cache_matches: matches,
            regrade_matches: regrades,
            prefix_reuse_matches: prefix_reuses,
            fresh_episodes: per_variant.saturating_sub(matches + regrades + prefix_reuses),
        });
    }
    if ungraded_scenarios > 0 {
        warnings.push(format!("{ungraded_scenarios} scenarios have no outcome checks. Execution alone does not establish quality."));
    }
    if spec.scenarios.iter().any(|s| s.trace_seed.is_some()) {
        warnings.push("Recorded tools may not cover a different action. Check replay coverage and applied fields after the run.".into());
    }
    if !spec.target.is_native() {
        warnings.push(
            "External targets must expose the changed inputs. Use a new agent_version or --no-cache when external code changes.".into(),
        );
    }
    let pilot_trials = spec.decision.and_then(|d| d.pilot_trials).filter(|p| *p < spec.trials);
    Ok(ExecutionPlan {
        format_version: 1,
        baseline: base.id.clone(),
        variants,
        strategy: spec.strategy,
        scenarios: spec.scenarios.len(),
        clusters: spec.distinct_cluster_count(),
        unused_clusters,
        trials: spec.trials,
        pilot_trials,
        planned_episodes,
        cache_matches,
        regrade_matches,
        prefix_reuse_matches,
        fresh_episodes: planned_episodes.saturating_sub(cache_matches + regrade_matches + prefix_reuse_matches),
        estimated_fresh_cost_usd,
        forecast: Some(forecast),
        concurrency: spec.concurrency.max(1),
        budget_usd: spec.budget_usd,
        episode_budget_usd: spec.episode_budget_usd,
        warm_first_wave,
        judge_checks,
        decision_checks,
        critical_checks,
        ungraded_scenarios,
        pre_run_estimate: pre_run_estimate_for(spec),
        warnings,
    })
}

impl Display for ExecutionPlan {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Execution plan (no calls): {} scenarios in {} clusters × {} variants × {} trials",
            self.scenarios,
            self.clusters,
            self.variants.len(),
            self.trials
        )?;
        // A count that only earns a clause in the line when it is nonzero.
        let clause = |count: usize, label: &str| if count > 0 { format!("{count} {label}, ") } else { String::new() };
        writeln!(
            f,
            "  {} episodes before stopping rules: {} local cache matches, {}{} fresh",
            self.planned_episodes,
            self.cache_matches,
            clause(self.regrade_matches, "transcript regrades ($0 target LLM)"),
            self.fresh_episodes
        )?;
        for v in &self.variants {
            let label = if v.id == self.baseline {
                "baseline".to_string()
            } else if v.changes.is_empty() {
                "unchanged".to_string()
            } else {
                v.changes.join(", ")
            };
            let regraded = clause(v.regrade_matches, "regraded");
            writeln!(f, "  {} ({label}): {} cached, {regraded}{} fresh", v.id, v.cache_matches, v.fresh_episodes)?;
        }
        writeln!(f, "  {:?}, concurrency {}, warm first wave: {}", self.strategy, self.concurrency, self.warm_first_wave)?;
        if let Some(pilot) = self.pilot_trials {
            writeln!(f, "  pilot: {pilot} trials per scenario before sizing the remainder")?;
        }
        writeln!(
            f,
            "  {} judge checks, {}{} critical checks before reuse; checks are not provider call counts",
            self.judge_checks,
            clause(self.decision_checks, "decision checks"),
            self.critical_checks
        )?;
        writeln!(f, "  configured budgets: ${} total, ${} per episode (not a spend estimate)", self.budget_usd, self.episode_budget_usd)?;
        if let Some(estimate) = self.estimated_fresh_cost_usd {
            writeln!(f, "  estimated fresh spend: ${estimate:.4} from matching cached trials before early stopping")?;
        } else {
            writeln!(f, "  spend unknown: not all fresh cases have a matching priced trial")?;
        }
        if let Some(est) = &self.pre_run_estimate {
            writeln!(f, "  {}", pre_run_line(est, self.unused_clusters))?;
        }
        for warning in &self.warnings {
            writeln!(f, "  warning: {warning}")?;
        }
        Ok(())
    }
}
