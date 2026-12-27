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
use tokio_util::sync::CancellationToken;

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
        let target_is_native = spec.target.is_native();
        let llm_pricing_for = |model: &str| {
            spec.model_pricing.get(model).copied().or_else(|| crate::pricing::lookup_catalog_pricing(&spec.catalog_pricing, model))
        };
        let decision_pricing_for = |model: &str| {
            crate::pricing::lookup_catalog_pricing(&spec.model_pricing, model)
                .or_else(|| crate::pricing::lookup_catalog_pricing(&spec.catalog_pricing, model))
        };
        let generation_hash = |version: &str, world: String| {
            let external_pricing = (!target_is_native).then_some((&spec.model_pricing, &spec.catalog_pricing));
            content_hash(&(
                version,
                world,
                &spec.llm,
                external_pricing,
                spec.episode_budget_usd,
                spec.turn_timeout(),
                spec.llm_timeout(),
                spec.target.code_fingerprint(None),
            ))
        };
        let gen_common = generation_hash(if search { "gen-v4-search" } else { "gen-v4-fixed" }, spec.world_hash());
        let prefix_common = generation_hash(if search { "prefix-v3-search" } else { "prefix-v3-fixed" }, spec.world.surface_hash());
        let guards_decision_digest = content_hash(&(&spec.decision_llm, &spec.decision_model));
        let judge_pricing = llm_pricing_for(&judge.model);
        let default_decision_pricing = spec.decision_model.as_deref().map(&decision_pricing_for);
        let common = content_hash(&(
            "v10",
            &gen_common,
            &spec.judge_llm,
            &spec.decision_llm,
            &spec.decision_model,
            judge,
            judge_pricing,
            default_decision_pricing,
        ));
        let llm_override_model = match &spec.llm {
            crate::spec::LlmSpec::Google { model_override, .. } | crate::spec::LlmSpec::CloudflareAi { model_override, .. } => {
                model_override.as_deref()
            }
            _ => None,
        };
        let variants = spec
            .variants
            .iter()
            .map(|v| {
                let eligible = !spec.shared_entity_guards && v.mutation.wire_hook.is_none();
                let has_semantic_guard =
                    v.guards.iter().any(|g| g.is_active() && matches!(g.rule, crate::guards::GuardRule::SemanticPredicate { .. }));
                let mut variant_models = std::collections::BTreeSet::new();
                variant_models.insert(v.effective_model(&spec.llm));
                if let Some(m) = llm_override_model {
                    variant_models.insert(m.to_string());
                }
                if let Some(m) = &v.mutation.model_override {
                    variant_models.insert(m.clone());
                }
                for mapped in v.mutation.model_map.values() {
                    variant_models.insert(mapped.clone());
                }
                let mut guard_models = std::collections::BTreeSet::new();
                for g in v.guards.iter().filter(|g| g.is_active()) {
                    if let crate::guards::GuardRule::SemanticPredicate { model, provider, .. } = &g.rule {
                        let resolved = model
                            .as_deref()
                            .or(spec.decision_model.as_deref())
                            .or_else(|| {
                                provider.as_ref().or(spec.decision_llm.as_ref()).map(crate::decision::DecisionProviderSpec::default_model)
                            })
                            .unwrap_or(crate::decision::DEFAULT_OPENAI_DECISION_MODEL);
                        guard_models.insert(resolved.to_string());
                    }
                }
                let surface_prices: std::collections::BTreeMap<&str, Option<crate::llm::ModelPricing>> =
                    variant_models.iter().map(|m| (m.as_str(), llm_pricing_for(m))).collect();
                let guard_prices: std::collections::BTreeMap<&str, Option<crate::llm::ModelPricing>> =
                    guard_models.iter().map(|m| (m.as_str(), decision_pricing_for(m))).collect();
                let exec_hash = v.execution_hash();
                let hash = if has_semantic_guard {
                    content_hash(&(&exec_hash, &surface_prices, &guard_prices, &spec.decision_llm, &spec.decision_model))
                } else {
                    content_hash(&(&exec_hash, &surface_prices))
                };
                let surface = content_hash(&(v.surface_hash(), &surface_prices));
                (hash, surface, eligible)
            })
            .collect();
        let scenarios = spec
            .scenarios
            .iter()
            .map(|s| {
                let eligible = !s.assertions.iter().any(|a| a.check.uses_external_callback());
                let prefix_ok = s.dynamic_persona.is_none();
                let driver_price = s.dynamic_persona.as_ref().filter(|p| p.use_llm_driver).map(|p| {
                    let model = p.driver_model.as_deref().unwrap_or_else(|| spec.llm.default_model_id());
                    llm_pricing_for(model)
                });
                let mut check_models = std::collections::BTreeSet::new();
                for assertion in &s.assertions {
                    collect_decision_models(
                        &assertion.check,
                        spec.decision_llm.as_ref(),
                        spec.decision_model.as_deref(),
                        &mut check_models,
                    );
                }
                let check_prices: std::collections::BTreeMap<&str, Option<crate::llm::ModelPricing>> =
                    check_models.iter().map(|m| (m.as_str(), decision_pricing_for(m))).collect();
                let sc_hash = content_hash(&(spec.scenario_hash(s), &driver_price, &check_prices));
                let sc_gen_hash = content_hash(&(spec.scenario_generation_hash(s), &driver_price));
                (sc_hash, sc_gen_hash, eligible, prefix_ok)
            })
            .collect();
        Self { common, gen_common, prefix_common, guards_decision_digest, variants, scenarios, target_is_native }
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

fn collect_decision_models(
    spec: &crate::spec::AssertionSpec,
    default_provider: Option<&crate::decision::DecisionProviderSpec>,
    default_model: Option<&str>,
    out: &mut std::collections::BTreeSet<String>,
) {
    match spec {
        crate::spec::AssertionSpec::Decision(check) => {
            let resolved = check
                .model
                .as_deref()
                .filter(|m| !m.trim().is_empty())
                .or_else(|| default_model.filter(|m| !m.trim().is_empty()))
                .or_else(|| check.provider.as_ref().or(default_provider).map(crate::decision::DecisionProviderSpec::default_model))
                .unwrap_or(crate::decision::DEFAULT_OPENAI_DECISION_MODEL);
            out.insert(resolved.to_string());
        }
        crate::spec::AssertionSpec::All { validators, .. } | crate::spec::AssertionSpec::Any { validators, .. } => {
            for child in validators {
                collect_decision_models(child, default_provider, default_model, out);
            }
        }
        crate::spec::AssertionSpec::Not { validator, .. } => {
            collect_decision_models(validator, default_provider, default_model, out);
        }
        _ => {}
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

pub(crate) fn pilot_trials(spec: &RunSpec, carried: bool) -> Option<usize> {
    spec.decision.and_then(|d| d.pilot_trials).filter(|p| *p < spec.trials && !carried)
}

pub(crate) fn needs_complete_trials(spec: &RunSpec, carried: bool) -> bool {
    spec.strategy != SearchStrategy::Full || pilot_trials(spec, carried).is_some() || spec.shared_entity_guards
}

/// Computes per-cell cache/regrade/prefix-reuse counts and an honest [`ExecutionForecast`]
/// from the local cache without executing any target, judge, or provider calls.
pub(crate) fn compute_plan_forecast(
    spec: &RunSpec,
    cached: Option<(&EpisodeCache, &CacheKeys)>,
    cancel: &CancellationToken,
    causal_prefix_reuse: bool,
    warm_first_wave: bool,
    trial_barriers: bool,
) -> (Vec<(usize, usize, usize)>, ExecutionForecast, Option<f64>) {
    let mut variant_counts = Vec::with_capacity(spec.variants.len());
    let mut cell_forecasts = Vec::with_capacity(spec.variants.len() * spec.scenarios.len());
    let mut estimated_fresh_cost_usd = Some(0.0);
    let mut first_response_shares = Vec::new();

    for (vi, variant) in spec.variants.iter().enumerate() {
        let mut v_matches = 0usize;
        let mut v_regrades = 0usize;
        let mut v_prefix_reuses = 0usize;
        for (si, scenario) in spec.scenarios.iter().enumerate() {
            let scan = scan_cell_cache(spec, variant, scenario, cached, cancel, causal_prefix_reuse, (vi, si));

            first_response_shares.extend_from_slice(&scan.first_response_shares);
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

    let warm_share =
        warm_first_wave.then(|| if first_response_shares.is_empty() { 1.0 } else { crate::stats::mean(&first_response_shares) });
    let forecast = build_execution_forecast(cell_forecasts, spec.concurrency.max(1), warm_share, trial_barriers);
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
    first_response_shares: Vec<f64>,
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
    cached: Option<(&EpisodeCache, &CacheKeys)>,
    cancel: &CancellationToken,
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
    let mut first_response_shares = Vec::new();

    if let Some((cache, keys)) = cached {
        for t in (0..spec.trials).take_while(|_| !cancel.is_cancelled()) {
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
                        let calls = episode.turns.last().and_then(|turn| turn.llm_calls_after_turn).filter(|calls| *calls > 0);
                        if let (Some(tel), Some(calls)) = (tel, calls)
                            && tel.agent_llm_ms > 0
                            && wall_ms > 0.0
                        {
                            first_response_shares.push((tel.agent_llm_ms as f64 / calls as f64 / wall_ms).min(1.0));
                        }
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
        first_response_shares,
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
    let trial_barriers = needs_complete_trials(spec, false);
    let (variant_counts, forecast, estimated_fresh_cost_usd) = compute_plan_forecast(
        spec,
        cache.as_ref().zip(keys.as_ref()),
        &CancellationToken::new(),
        opts.causal_prefix_reuse,
        warm_first_wave,
        trial_barriers,
    );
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
    let pilot_trials = pilot_trials(spec, false);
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
            writeln!(f, "  spend unknown: no matching cached trials to estimate fresh token counts from")?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ModelPricing;
    use crate::spec::{LlmSpec, RunSpec, VariantSpec, WorldSpec};

    fn two_variant_spec() -> RunSpec {
        serde_json::from_value(serde_json::json!({
            "name": "cache-precision",
            "trials": 1,
            "llm": { "kind": "mock" },
            "world": { "tools": [] },
            "variants": [
                { "id": "base", "name": "Base", "is_baseline": true, "model": "model-a", "system_prompt": "a" },
                { "id": "cand", "name": "Cand", "is_baseline": false, "model": "model-b", "system_prompt": "b" }
            ],
            "scenarios": [
                { "id": "s1", "name": "S1", "persona": "u", "goal": "g", "opening_message": "hi" }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn cache_keys_scope_pricing_ignore_timeouts_and_survive_baseline_promotion() {
        let base_spec = two_variant_spec();
        let judge = JudgeConfig { model: "judge-m".into(), prompt_version: "v2".into(), allow_offline_heuristic: true };
        let k0 = CacheKeys::new(&base_spec, &judge, false);

        let mut added_unrelated_price = base_spec.clone();
        added_unrelated_price
            .model_pricing
            .insert("model-c".into(), ModelPricing { input_per_m: 1.0, output_per_m: 2.0, cache_write_per_m: 0.0, cache_read_per_m: 0.0 });
        let k_unrelated = CacheKeys::new(&added_unrelated_price, &judge, false);
        assert_eq!(k0.key(0, 0, 0), k_unrelated.key(0, 0, 0));
        assert_eq!(k0.key(1, 0, 0), k_unrelated.key(1, 0, 0));
        assert_eq!(k0.generation_key(0, 0, 0), k_unrelated.generation_key(0, 0, 0));
        assert_eq!(k0.prefix_key(0, 0, 0), k_unrelated.prefix_key(0, 0, 0));

        let mut repriced_b = base_spec.clone();
        repriced_b
            .model_pricing
            .insert("model-b".into(), ModelPricing { input_per_m: 3.0, output_per_m: 4.0, cache_write_per_m: 0.0, cache_read_per_m: 0.0 });
        let k_repriced_b = CacheKeys::new(&repriced_b, &judge, false);
        assert_eq!(k0.key(0, 0, 0), k_repriced_b.key(0, 0, 0));
        assert_ne!(k0.key(1, 0, 0), k_repriced_b.key(1, 0, 0));
        assert_ne!(k0.generation_key(1, 0, 0), k_repriced_b.generation_key(1, 0, 0));

        let mut promoted = base_spec.clone();
        promoted.variants[1].is_baseline = true;
        promoted.variants[1].name = "Promoted Baseline".into();
        let k_promoted = CacheKeys::new(&promoted, &judge, false);
        assert_eq!(k0.key(1, 0, 0), k_promoted.key(1, 0, 0));
        assert_eq!(k0.generation_key(1, 0, 0), k_promoted.generation_key(1, 0, 0));
        assert_eq!(k0.prefix_key(1, 0, 0), k_promoted.prefix_key(1, 0, 0));
        let _ = (LlmSpec::default(), WorldSpec::default(), VariantSpec::execution_hash);
    }

    #[test]
    fn target_price_hash_matches_backend_exact_override_before_catalog_order() {
        let mut spec = two_variant_spec();
        spec.variants[0].model = "openai/gpt-4o-mini".into();
        spec.model_pricing.insert(
            "gpt-4o-mini".into(),
            ModelPricing { input_per_m: 9.0, output_per_m: 9.0, cache_write_per_m: 0.0, cache_read_per_m: 0.0 },
        );
        spec.catalog_pricing.insert(
            "openai/gpt-4o-mini".into(),
            ModelPricing { input_per_m: 0.15, output_per_m: 0.60, cache_write_per_m: 0.0, cache_read_per_m: 0.0 },
        );
        let judge = JudgeConfig { model: "judge-m".into(), prompt_version: "v2".into(), allow_offline_heuristic: true };
        let k_before = CacheKeys::new(&spec, &judge, false);

        spec.catalog_pricing.insert(
            "openai/gpt-4o-mini".into(),
            ModelPricing { input_per_m: 0.30, output_per_m: 1.20, cache_write_per_m: 0.0, cache_read_per_m: 0.0 },
        );
        let k_after = CacheKeys::new(&spec, &judge, false);
        assert_ne!(k_before.key(0, 0, 0), k_after.key(0, 0, 0));
        assert_ne!(k_before.generation_key(0, 0, 0), k_after.generation_key(0, 0, 0));
        assert_ne!(k_before.prefix_key(0, 0, 0), k_after.prefix_key(0, 0, 0));
    }
}
