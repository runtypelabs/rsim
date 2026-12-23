use crate::evidence::{
    Contract, CriticalChecks, DecisionSpec, Evidence, MissingPairs, Outcome, RELEASE_ASSUMPTIONS, RELEASE_METHOD, ReleaseStatus, Schedule,
    Slot, assess_scheduled, critical_checks, critical_line, evidence_line, failed_critical, missing_line, missing_pairs,
    next_sentence_with_unused, observed_line, release_line,
};
use crate::grader::GradeStatus;
use crate::pack::EpisodeRecord;
use crate::scope::{Scope, ScopeCounts};
use crate::spec::{RunSpec, ScenarioSpec, SearchStrategy};
use crate::stats::{
    ArmObserved, GuardActivity, MIN_DISCORDANT_PAIRS_FOR_TEST, MetricDiff, Observation, PairedConclusion, Unscorable, VariantComparison,
    matched_pairs, matched_scenarios, paired_metric_diff, paired_test, percentile_u64, round4, source_reading, trial_noise, verdict_label,
};
use crate::trace_replay::summarize_variant_replay_metrics;
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultStatus {
    Passed,
    Failed,
    Ungraded,
    ScoringFailed,
    NotComparable,
    Errored,
}

/// One finished episode of the run, with the fields reports pair and group on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioResult {
    pub variant_id: String,
    pub scenario_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<String>,
    pub cluster: String,
    pub trial: usize,
    pub status: ResultStatus,
    /// `None` when the episode was left out of the pass rate.
    pub passed: Option<bool>,
    /// The episode ended on an execution error; its counts are cut short, so metric differences leave it out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub errored: bool,
    pub tool_calls: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_calls: Option<u64>,
    /// The target's own cost; `None` when unpriced or when a cached episode predates recording it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms_per_turn: Option<f64>,
}

/// Guard counts preserved on a carried-over episode so incremental runs keep `GuardActivity`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CarriedGuardStats {
    pub blocked_calls: usize,
    pub shadow_hit: bool,
    /// Counted before releasing tool arguments. Older inputs use the call lists below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrongly_blocked_calls: Option<usize>,
    /// `(tool_name, args)` pairs for blocked calls so over-blocking can be attributed against scenario requirements.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_tool_calls: Vec<(String, serde_json::Value)>,
    /// `(tool_name, args)` pairs for executed (unblocked) calls so optional `any` tool clauses know whether an alternative ran.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub executed_tool_calls: Vec<(String, serde_json::Value)>,
}

impl CarriedGuardStats {
    pub fn from_calls<'a>(
        scenario: Option<&ScenarioSpec>,
        shadow_hit: bool,
        executed: impl Iterator<Item = (&'a str, &'a serde_json::Value)> + Clone,
        blocked: impl Iterator<Item = (&'a str, &'a serde_json::Value)> + Clone,
    ) -> Self {
        let blocked_calls = blocked.clone().count();
        let wrongly_blocked_calls = if blocked_calls == 0 {
            0
        } else {
            let clauses = scenario_positive_tool_requirements(scenario);
            let executed_calls = executed;
            count_wrongly_blocked(&clauses, &executed_calls, blocked)
        };
        Self { blocked_calls, shadow_hit, wrongly_blocked_calls: Some(wrongly_blocked_calls), ..Default::default() }
    }
}

impl ScenarioResult {
    pub(crate) fn measured(record: &EpisodeRecord, scenarios: &HashMap<&str, &ScenarioSpec>) -> Self {
        let scenario = scenarios.get(record.scenario_id.as_str());
        Self::from_record(
            record,
            scenario.and_then(|sc| sc.set.clone()),
            scenario.map_or_else(|| record.scenario_id.clone(), |sc| sc.cluster_key().to_owned()),
        )
    }

    pub(crate) fn from_record(r: &EpisodeRecord, set: Option<String>, cluster: String) -> Self {
        let passed = r.grade.passed && r.error.is_none();
        let status = match r.grade.status {
            _ if crate::intercept::is_override_failure(r.error.as_deref()) => ResultStatus::Errored,
            GradeStatus::Graded if passed => ResultStatus::Passed,
            GradeStatus::Graded => ResultStatus::Failed,
            GradeStatus::Ungraded => ResultStatus::Ungraded,
            GradeStatus::ScoringFailed => ResultStatus::ScoringFailed,
            GradeStatus::NotComparable => ResultStatus::NotComparable,
        };
        Self {
            variant_id: r.variant_id.clone(),
            scenario_id: r.scenario_id.clone(),
            set,
            cluster,
            trial: r.trial,
            status,
            passed: (r.grade.status == GradeStatus::Graded).then_some(passed),
            errored: r.error.is_some(),
            tool_calls: r.tool_calls.len(),
            model_calls: r.model_calls,
            cost_usd: r.target_cost_usd,
            latency_ms_per_turn: (!r.turns.is_empty()).then(|| crate::stats::mean_from_total(r.duration_ms as f64, r.turns.len())),
        }
    }
}

pub struct CarriedEpisode {
    pub row: ScenarioResult,
    pub score: f64,
    pub latency_ms: u64,
    pub replay_coverage: Option<crate::trace_replay::ReplayCoverage>,
    pub replay_comparison: Option<crate::trace_replay::ReplayComparisonMetrics>,
    pub has_trace_seed: bool,
    pub replay_incomplete: bool,
    pub guard_stats: Option<CarriedGuardStats>,
}

debug_fields!(CarriedEpisode, latency_ms, has_trace_seed, replay_incomplete);

impl CarriedEpisode {
    #[must_use]
    pub fn scope(&self) -> Scope {
        if self.has_trace_seed { Scope::RecordedState } else { Scope::Unknown }
    }

    #[must_use]
    pub fn observation(&self) -> Option<Observation> {
        Some(Observation {
            variant_id: self.row.variant_id.clone(),
            scenario_id: self.row.scenario_id.clone(),
            trial: self.row.trial,
            passed: self.row.passed?,
            score: self.score,
            cost_usd: self.row.cost_usd.unwrap_or(0.0),
            latency_ms: self.latency_ms,
        })
    }
}

/// The variant rows again, computed over the scenarios of one named set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetSummary {
    pub set: String,
    pub scenarios: usize,
    pub clusters: usize,
    pub variants: Vec<VariantComparison>,
}

/// Count metrics compared per scenario, in report order; `metric_values` follows the same order.
pub const METRICS: [&str; 4] = ["tool_calls", "model_calls", "cost_usd", "latency_ms_per_turn"];

#[must_use]
pub fn metric_values(r: &ScenarioResult) -> [Option<f64>; 4] {
    [Some(r.tool_calls as f64), r.model_calls.map(|c| c as f64), r.cost_usd, r.latency_ms_per_turn]
}

/// Paired differences of every count metric between two sets of rows (`after` minus `before`), errored episodes left out.
#[must_use]
pub fn metric_diffs(before: &[&ScenarioResult], after: &[&ScenarioResult]) -> Vec<MetricDiff> {
    fn values<'a>(rows: &[&'a ScenarioResult], idx: usize) -> Vec<(&'a str, f64)> {
        rows.iter().filter_map(|r| metric_values(r)[idx].map(|v| (r.scenario_id.as_str(), v))).collect()
    }
    let before: Vec<&ScenarioResult> = before.iter().copied().filter(|r| !r.errored).collect();
    let after: Vec<&ScenarioResult> = after.iter().copied().filter(|r| !r.errored).collect();
    let clusters: HashMap<&str, &str> = before.iter().chain(&after).map(|r| (r.scenario_id.as_str(), r.cluster.as_str())).collect();
    let before_ids: HashSet<&str> = before.iter().map(|r| r.scenario_id.as_str()).collect();
    let in_both = after.iter().map(|r| r.scenario_id.as_str()).filter(|id| before_ids.contains(id)).collect::<HashSet<_>>().len();
    let cluster_of = |id: &str| clusters.get(id).map_or_else(|| id.to_string(), std::string::ToString::to_string);
    METRICS
        .iter()
        .enumerate()
        .filter_map(|(idx, name)| {
            let mut diff = paired_metric_diff(name, &values(&before, idx), &values(&after, idx), cluster_of)?;
            diff.left_out = in_both - diff.pairs;
            Some(diff)
        })
        .collect()
}

/// Scenarios by id, built once per report.
#[must_use]
pub fn scenario_index(spec: &RunSpec) -> HashMap<&str, &ScenarioSpec> {
    spec.scenarios.iter().map(|s| (s.id.as_str(), s)).collect()
}

/// Every finished episode in a stable order.
#[must_use]
pub fn scenario_results(spec: &RunSpec, records: &[EpisodeRecord], carried: &[CarriedEpisode]) -> Vec<ScenarioResult> {
    let index = scenario_index(spec);
    let rows = records.iter().map(|r| ScenarioResult::measured(r, &index)).collect();
    complete_results(&index, rows, carried)
}

pub(crate) fn complete_results(
    index: &HashMap<&str, &ScenarioSpec>,
    mut rows: Vec<ScenarioResult>,
    carried: &[CarriedEpisode],
) -> Vec<ScenarioResult> {
    let labels = |scenario_id: &str| {
        let sc = index.get(scenario_id);
        (sc.and_then(|s| s.set.clone()), sc.map_or_else(|| scenario_id.to_string(), |s| s.cluster_key().to_string()))
    };
    for e in carried {
        let (set, cluster) = labels(&e.row.scenario_id);
        rows.push(ScenarioResult { set, cluster, ..e.row.clone() });
    }
    rows.sort_by(|a, b| (&a.variant_id, &a.scenario_id, a.trial).cmp(&(&b.variant_id, &b.scenario_id, b.trial)));
    rows
}

fn unscorable_of(rows: &[&ScenarioResult]) -> Unscorable {
    let count = |s: ResultStatus| rows.iter().filter(|r| r.status == s).count();
    let mut u = Unscorable {
        ungraded: count(ResultStatus::Ungraded),
        scoring_failed: count(ResultStatus::ScoringFailed),
        not_comparable: count(ResultStatus::NotComparable),
        errored: count(ResultStatus::Errored),
        share: 0.0,
    };
    if !rows.is_empty() {
        u.share = round4(crate::stats::count_ratio(u.total(), rows.len()));
    }
    u
}

pub enum PruneReason {
    Statistical(String),
    Halving(String),
}

impl std::fmt::Debug for PruneReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Statistical(..) => f.write_str("Statistical(..)"),
            Self::Halving(..) => f.write_str("Halving(..)"),
        }
    }
}

pub struct ComparisonInputs<'a> {
    pub scheduled_trials: usize,
    pub spec: &'a RunSpec,
    pub scenarios: HashMap<&'a str, &'a ScenarioSpec>,
    pub baseline_id: &'a str,
    pub observations: &'a HashMap<String, Vec<Observation>>,
    pub records: &'a [EpisodeRecord],
    pub carried: &'a [CarriedEpisode],
    pub results: &'a [ScenarioResult],
    pub pruned: &'a HashMap<String, PruneReason>,
}

debug_fields!(ComparisonInputs<'_>, scheduled_trials);

pub(crate) fn apply_design_veto(evidence: &mut Option<Evidence>, search_only: bool, budget_stopped: bool) {
    let Some(ev) = evidence else { return };
    if let Some(why) = ev.conditional_scope() {
        ev.release.supported = false;
        ev.withhold(&why);
    }
    if search_only || budget_stopped {
        ev.withdraw_interval();
    }
    if search_only {
        ev.release.supported = false;
        ev.withhold("adaptive or unknown design; rerun a fixed-horizon full comparison with fresh data");
    }
    if budget_stopped {
        ev.withhold("the run budget stopped the run before it finished");
    }
}

type Reused<'a> = HashSet<(&'a str, usize)>;

fn pair_reuse(base: &[Observation], cand: &[Observation], base_reused: &Reused, cand_reused: &Reused) -> (usize, usize) {
    let scored: HashSet<(&str, usize)> = base.iter().map(|o| (o.scenario_id.as_str(), o.trial)).collect();
    let pairs = cand.iter().map(|o| (o.scenario_id.as_str(), o.trial)).filter(|slot| scored.contains(slot));
    let (reused, fresh): (Vec<_>, Vec<_>) = pairs.partition(|slot| base_reused.contains(slot) || cand_reused.contains(slot));
    (fresh.len(), reused.len())
}

type Scopes<'a> = HashMap<(&'a str, usize), Scope>;

fn pair_scopes(base: &[Observation], cand: &[Observation], base_scopes: &Scopes, cand_scopes: &Scopes) -> ScopeCounts {
    let scored: HashSet<(&str, usize)> = base.iter().map(|o| (o.scenario_id.as_str(), o.trial)).collect();
    let side = |scopes: &Scopes, slot: &(&str, usize)| scopes.get(slot).copied().unwrap_or_default();
    let mut counts = ScopeCounts::default();
    for slot in cand.iter().map(|o| (o.scenario_id.as_str(), o.trial)).filter(|slot| scored.contains(slot)) {
        // INVARIANT: a pair is only as strong as its weaker side; a slot without a known scope counts as unknown.
        counts.add(side(base_scopes, &slot).max(side(cand_scopes, &slot)));
    }
    counts
}

fn record_comparison_scope(
    evidence: &mut Evidence,
    base: &[Observation],
    cand: &[Observation],
    base_scopes: &Scopes,
    cand_scopes: &Scopes,
    schedule: &Schedule,
) {
    let pairs = pair_scopes(base, cand, base_scopes, cand_scopes);
    evidence.record_scope(pairs);
    if !pairs.all_end_to_end() || evidence.observed.as_ref().is_none_or(|o| o.missing.is_none()) {
        return;
    }
    let conditional = [(schedule.baseline_finished, base_scopes), (schedule.candidate_finished, cand_scopes)]
        .into_iter()
        .any(|(slots, scopes)| slots.iter().any(|slot| scopes.get(slot) != Some(&Scope::EndToEnd)));
    if conditional {
        evidence.release.supported = false;
        evidence.incomplete_scope_downgraded = evidence.outcome == Outcome::DecisionMet;
        evidence.withhold("an incomplete pair includes an episode from a recorded state or of unknown scope; rerun end to end");
    }
}

fn record_scopes<'a>(episodes: &'a [EpisodeRecord], variant: &str) -> Scopes<'a> {
    episodes.iter().filter(|e| e.variant_id == variant).map(|e| ((e.scenario_id.as_str(), e.trial), e.scope())).collect()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRelease {
    pub requested: bool,
    pub supported: bool,
    pub status: ReleaseStatus,
    pub reason: String,
    pub method: String,
    pub assumptions: Vec<String>,
}

impl Default for RunRelease {
    fn default() -> Self {
        Self {
            requested: false,
            supported: false,
            status: ReleaseStatus::Abstained,
            reason: "No saved release reading.".into(),
            method: String::new(),
            assumptions: Vec::new(),
        }
    }
}

pub fn run_release(variants: &[VariantComparison], requested: bool, budget_stopped: bool) -> RunRelease {
    let candidates: Vec<&VariantComparison> =
        if variants.len() == 1 { variants.iter().collect() } else { variants.iter().filter(|v| !v.is_baseline).collect() };
    let status_of = |v: &VariantComparison| {
        if v.critical.is_some_and(|c| c.failed > 0) {
            ReleaseStatus::Blocked
        } else {
            v.evidence.as_ref().map_or(ReleaseStatus::Abstained, |e| e.release.status)
        }
    };
    let supported = !candidates.is_empty() && candidates.iter().all(|v| v.evidence.as_ref().is_some_and(|e| e.release.supported));
    let blocked = candidates.iter().find(|v| status_of(v) == ReleaseStatus::Blocked);
    let undecided = candidates.iter().find(|v| !v.evidence.as_ref().is_some_and(|e| e.release.approved()));
    let why = |v: &VariantComparison| match (&v.evidence, v.critical.filter(|c| c.failed > 0)) {
        (_, Some(c)) => format!("'{}' failed a critical check in {} of {} episodes.", v.variant_name, c.failed, c.episodes),
        (Some(e), None) => format!("'{}': {}", v.variant_name, e.release.reason),
        (None, None) if v.verdict == "ERROR" => format!("'{}' was not compared: execution or scoring failed.", v.variant_name),
        (None, None) => format!("'{}' has no comparable pairs with the baseline.", v.variant_name),
    };
    let (status, reason) = match (blocked, undecided) {
        (Some(v), _) => (ReleaseStatus::Blocked, why(v)),
        (None, _) if !requested && budget_stopped => (
            ReleaseStatus::NotRequested,
            "No release decision was requested, and the run budget stopped the run before it finished.".to_string(),
        ),
        (None, _) if !requested => (ReleaseStatus::NotRequested, unrequested_reason(variants)),
        (None, Some(v)) => (ReleaseStatus::Abstained, why(v)),
        (None, None) if candidates.is_empty() => (ReleaseStatus::Abstained, "No candidates to compare.".into()),
        (None, None) if budget_stopped => (ReleaseStatus::Abstained, "The run budget stopped the run before it finished.".to_string()),
        (None, None) => (ReleaseStatus::Approved, "Every candidate met the source rule and no critical check failed.".to_string()),
    };
    RunRelease {
        requested,
        supported,
        status,
        reason,
        method: RELEASE_METHOD.to_string(),
        assumptions: RELEASE_ASSUMPTIONS.iter().map(|a| a.to_string()).collect(),
    }
}

fn unrequested_reason(variants: &[VariantComparison]) -> String {
    if variants.iter().any(|v| v.verdict == "ERROR") {
        return "No release decision was requested; execution or scoring failed.".to_string();
    }
    if let [only] = variants {
        let failed = only.observed.as_ref().map_or(only.completed > 0 && only.pass_rate < 1.0, |o| o.passed < o.scored);
        return if failed {
            "No release decision was requested; one or more checks failed.".to_string()
        } else {
            "No release decision was requested. A zero exit status means all scored checks passed; it is not approval.".to_string()
        };
    }
    let regressed =
        variants.iter().filter(|v| !v.is_baseline).any(|v| matches!(v.verdict.as_str(), "WORSE" | "PRUNED (WORSE)" | "REGRESSION FAIL"));
    if regressed {
        "No release decision was requested; a candidate regressed against the baseline.".to_string()
    } else {
        "No release decision was requested. A zero exit status means the run finished and no candidate regressed; it is not approval."
            .to_string()
    }
}

pub fn run_release_line(release: &RunRelease) -> String {
    format!("release decision: {} │ {}", release.status.words(), release.reason)
}

pub(crate) fn apply_design_vetoes(variants: &mut [VariantComparison], search_only: bool, budget_stopped: bool) {
    for variant in variants {
        apply_design_veto(&mut variant.evidence, search_only, budget_stopped);
        if search_only || budget_stopped {
            (variant.ci_low, variant.ci_high) = (None, None);
            if let Some(paired) = &mut variant.paired {
                (paired.cluster_ci_low, paired.cluster_ci_high) = (None, None);
            }
        }
    }
}

/// Values needed after the episode has been delivered. In particular, a
/// guard's effect depends on argument matching, not just the count of calls.
pub(crate) struct EpisodeMeasure {
    variant_id: String,
    scenario_id: String,
    trial: usize,
    cache_hit: bool,
    scope: Scope,
    cost_usd: f64,
    duration_ms: u64,
    replay_comparison: Option<crate::trace_replay::ReplayComparisonMetrics>,
    critical_failure: Option<bool>,
    guards: Option<GuardImpact>,
    fingerprint: Option<[u8; 32]>,
}

fn reused_episode(e: &EpisodeRecord) -> bool {
    e.cache_hit || e.telemetry.as_ref().is_some_and(|t| t.cache_status != crate::forecast::EpisodeCacheStatus::Fresh)
}

impl EpisodeMeasure {
    pub(crate) fn from_record(r: &EpisodeRecord, scenarios: &HashMap<&str, &ScenarioSpec>, fingerprint: bool) -> Self {
        Self {
            variant_id: r.variant_id.clone(),
            scenario_id: r.scenario_id.clone(),
            trial: r.trial,
            cache_hit: reused_episode(r),
            scope: r.scope(),
            cost_usd: r.cost_usd,
            duration_ms: r.duration_ms,
            replay_comparison: r.replay_comparison.clone().filter(|_| r.grade.status != GradeStatus::NotComparable && r.error.is_none()),
            critical_failure: crate::evidence::critical_failure(&r.grade.assertions),
            guards: GuardImpact::measure(r, scenarios),
            fingerprint: if fingerprint { trace_fingerprint(r) } else { None },
        }
    }
}

fn finished_slots<'a>(rows: impl IntoIterator<Item = &'a ScenarioResult>) -> HashSet<Slot<'a>> {
    rows.into_iter().map(|r| (r.scenario_id.as_str(), r.trial)).collect()
}

pub(crate) fn compare_variants_measured(
    input: &ComparisonInputs<'_>,
    records: &[EpisodeMeasure],
    set: Option<&str>,
) -> Vec<VariantComparison> {
    let spec = input.spec;
    let in_scope: HashSet<&str> =
        spec.scenarios.iter().filter(|s| set.is_none() || s.set.as_deref() == set).map(|s| s.id.as_str()).collect();
    let in_set = |scenario_id: &str| set.is_none() || in_scope.contains(scenario_id);
    let scoped = |variant_id: &str| -> Vec<Observation> {
        input.observations.get(variant_id).map_or_else(Vec::new, |o| o.iter().filter(|o| in_set(&o.scenario_id)).cloned().collect())
    };
    let cluster_of =
        |scenario_id: &str| input.scenarios.get(scenario_id).map_or_else(|| scenario_id.to_string(), |s| s.cluster_key().to_string());
    let rows_of = |variant_id: &str| -> Vec<&ScenarioResult> {
        input.results.iter().filter(|r| r.variant_id == variant_id && in_set(&r.scenario_id)).collect()
    };

    let base_obs = scoped(input.baseline_id);
    let base_rows = rows_of(input.baseline_id);
    let base_finished = finished_slots(base_rows.iter().copied());
    fn errors<'a>(rows: &[&'a ScenarioResult]) -> HashSet<Slot<'a>> {
        rows.iter()
            .filter(|r| r.errored || matches!(r.status, ResultStatus::ScoringFailed | ResultStatus::Errored))
            .map(|r| (r.scenario_id.as_str(), r.trial))
            .collect()
    }
    let baseline_errors = errors(&base_rows);
    let planned_per_variant = in_scope.len() * spec.trials;
    let scheduled_per_variant = in_scope.len() * input.scheduled_trials;
    let slots: HashSet<Slot<'_>> = in_scope.iter().flat_map(|id| (0..input.scheduled_trials).map(move |trial| (*id, trial))).collect();
    let contract = Contract::for_run(spec.decision, spec.variants.len(), Some(spec.trials));
    let reused_of = |variant_id: &str| -> Reused {
        let cached = records.iter().filter(|r| r.variant_id == variant_id && r.cache_hit).map(|r| (r.scenario_id.as_str(), r.trial));
        let carried = input.carried.iter().filter(|e| e.row.variant_id == variant_id).map(|e| (e.row.scenario_id.as_str(), e.row.trial));
        cached.chain(carried).collect()
    };
    let base_reused = reused_of(input.baseline_id);
    let scopes_of = |variant_id: &str| -> Scopes {
        let measured = records.iter().filter(|r| r.variant_id == variant_id).map(|r| ((r.scenario_id.as_str(), r.trial), r.scope));
        let carried =
            input.carried.iter().filter(|e| e.row.variant_id == variant_id).map(|e| ((e.row.scenario_id.as_str(), e.row.trial), e.scope()));
        measured.chain(carried).collect()
    };
    let base_scopes = scopes_of(input.baseline_id);
    let mut variant_comparisons = Vec::new();

    for v in &spec.variants {
        let obs = scoped(&v.id);
        let v_records = || records.iter().filter(|r| r.variant_id == v.id && in_set(&r.scenario_id));
        let v_carried = || input.carried.iter().filter(|e| e.row.variant_id == v.id && in_set(&e.row.scenario_id));
        let VariantMeasure { completed, pass_count, pass_rate, mean_score, v_cost, p50_lat } =
            variant_measure(&obs, v_records(), v_carried());
        let is_baseline = v.id == input.baseline_id;
        let cause = input.pruned.get(&v.id);
        let prune_reason = cause.map(|cause| match cause {
            PruneReason::Statistical(reason) | PruneReason::Halving(reason) => reason.clone(),
        });
        let pruned = prune_reason.is_some();

        let rows = rows_of(&v.id);
        let unscorable = unscorable_of(&rows);
        let arm_errors = errors(&rows);
        let broken = !baseline_errors.is_empty() || !arm_errors.is_empty();
        let compare = !is_baseline && !broken;

        let status = if broken {
            VariantStatus::Broken { is_baseline, base_errors: &baseline_errors, arm_errors: &arm_errors }
        } else if is_baseline {
            VariantStatus::Baseline
        } else {
            VariantStatus::Compare
        };
        let VariantOutcome { paired_delta, ci_low, ci_high, wins, losses, ties, distinct_scenarios, verdict } =
            variant_outcome(&base_obs, &obs, contract.alpha, cluster_of, status, cause, spec.decision);

        let t_noise = if spec.trials > 1 { trial_noise(&obs) } else { None };
        let pass_all_trials_rate =
            t_noise.as_ref().filter(|n| n.rate_per_trial.len() == input.scheduled_trials).map(|n| n.all_trials_share);
        let guards = if v_carried().any(|e| e.row.passed.is_some() && e.guard_stats.is_none()) {
            None
        } else {
            summarize_guard_activity(v_records(), v_carried(), &input.scenarios, completed, pass_count)
        };
        let critical = variant_critical(v_records(), cluster_of);
        let reused = reused_of(&v.id);
        let evidence = if compare {
            let candidate_finished = finished_slots(rows.iter().copied());
            let schedule = Schedule {
                scheduled: Some(scheduled_per_variant),
                slots: &slots,
                baseline_finished: &base_finished,
                candidate_finished: &candidate_finished,
            };
            assess_scheduled(&base_obs, &obs, contract, cluster_of, &schedule, spec.decision.is_some()).map(|mut e| {
                let (fresh, reused) = pair_reuse(&base_obs, &obs, &base_reused, &reused);
                e.record_reuse(fresh, reused);
                record_comparison_scope(&mut e, &base_obs, &obs, &base_scopes, &scopes_of(&v.id), &schedule);
                if set.is_some() {
                    e.demote_to_breakdown();
                }
                if let Some(c) = &critical {
                    e.block_on_critical(c);
                }
                e
            })
        } else {
            None
        };
        let observed = ArmObserved {
            scheduled: scheduled_per_variant,
            finished: rows.len(),
            scored: completed,
            passed: pass_count,
            independent_sources: obs.iter().map(|o| cluster_of(&o.scenario_id)).collect::<HashSet<_>>().len(),
            scenarios: obs.iter().map(|o| o.scenario_id.as_str()).collect::<HashSet<_>>().len(),
            fresh: rows.iter().filter(|r| !reused.contains(&(r.scenario_id.as_str(), r.trial))).count(),
            reused: rows.iter().filter(|r| reused.contains(&(r.scenario_id.as_str(), r.trial))).count(),
        };

        variant_comparisons.push(VariantComparison {
            variant_id: v.id.clone(),
            variant_name: v.name.clone(),
            is_baseline,
            completed,
            planned: planned_per_variant,
            pruned,
            prune_reason,
            pruned_episodes: 0,
            pass_rate,
            mean_score,
            paired_delta,
            ci_low,
            ci_high,
            wins,
            losses,
            ties,
            distinct_scenarios,
            ungraded: unscorable.total(),
            verdict,
            total_cost_usd: v_cost,
            p50_latency_ms: p50_lat,
            replay_metrics: variant_replay_metrics(v_records(), v_carried()),
            unscorable: Some(unscorable),
            paired: if compare { paired_test(&base_obs, &obs, contract.alpha, cluster_of) } else { None },
            trial_noise: t_noise,
            metric_diffs: if compare { metric_diffs(&base_rows, &rows) } else { Vec::new() },
            evidence,
            critical,
            pass_all_trials_rate,
            guards,
            observed: Some(observed),
        });
    }
    variant_comparisons
}

struct VariantOutcome {
    paired_delta: Option<f64>,
    ci_low: Option<f64>,
    ci_high: Option<f64>,
    wins: usize,
    losses: usize,
    ties: usize,
    distinct_scenarios: usize,
    verdict: String,
}

enum VariantStatus<'a> {
    Broken { is_baseline: bool, base_errors: &'a HashSet<Slot<'a>>, arm_errors: &'a HashSet<Slot<'a>> },
    Baseline,
    Compare,
}

fn variant_outcome(
    base_obs: &[Observation],
    obs: &[Observation],
    alpha: f64,
    cluster_of: impl Fn(&str) -> String,
    status: VariantStatus<'_>,
    cause: Option<&PruneReason>,
    decision: Option<DecisionSpec>,
) -> VariantOutcome {
    if let VariantStatus::Broken { is_baseline, base_errors, arm_errors } = status {
        let (mut wins, mut losses, mut ties) = (0, 0, 0);
        let mut scenarios = HashSet::new();
        if !is_baseline {
            for (o, b) in matched_pairs(base_obs, obs) {
                let slot = (o.scenario_id.as_str(), o.trial);
                if base_errors.contains(&slot) || arm_errors.contains(&slot) {
                    continue;
                }
                scenarios.insert(slot.0);
                match (b, o.passed) {
                    (false, true) => wins += 1,
                    (true, false) => losses += 1,
                    _ => ties += 1,
                }
            }
        }
        return VariantOutcome {
            paired_delta: None,
            ci_low: None,
            ci_high: None,
            wins,
            losses,
            ties,
            distinct_scenarios: scenarios.len(),
            verdict: "ERROR".to_string(),
        };
    }
    if matches!(status, VariantStatus::Baseline) {
        let sc_cnt: HashSet<&str> = obs.iter().map(|o| o.scenario_id.as_str()).collect();
        return VariantOutcome {
            paired_delta: None,
            ci_low: None,
            ci_high: None,
            wins: 0,
            losses: 0,
            ties: 0,
            distinct_scenarios: sc_cnt.len(),
            verdict: "BASELINE".to_string(),
        };
    }
    let Some(reading) = source_reading(base_obs, obs, cluster_of) else {
        return VariantOutcome {
            paired_delta: None,
            ci_low: None,
            ci_high: None,
            wins: 0,
            losses: 0,
            ties: 0,
            distinct_scenarios: 0,
            verdict: "INSUFFICIENT".to_string(),
        };
    };
    let verdict = if decision.is_none() && matches!(cause, Some(PruneReason::Statistical(_))) {
        "PRUNED (WORSE)"
    } else {
        verdict_label(&reading, alpha, decision.is_none())
    };
    let interval = reading.interval(alpha / 2.0);
    VariantOutcome {
        paired_delta: Some(reading.pair_delta),
        ci_low: interval.map(|i| i.low),
        ci_high: interval.map(|i| i.high),
        wins: reading.wins,
        losses: reading.losses,
        ties: reading.ties,
        distinct_scenarios: matched_scenarios(base_obs, obs),
        verdict: verdict.to_string(),
    }
}

struct VariantMeasure {
    completed: usize,
    pass_count: usize,
    pass_rate: f64,
    mean_score: f64,
    v_cost: f64,
    p50_lat: u64,
}

fn variant_measure<'a>(
    obs: &[Observation],
    records: impl Iterator<Item = &'a EpisodeMeasure> + Clone,
    carried: impl Iterator<Item = &'a CarriedEpisode> + Clone,
) -> VariantMeasure {
    let completed = obs.len();
    let pass_count = obs.iter().filter(|o| o.passed).count();
    let pass_rate = if completed > 0 { crate::stats::count_ratio(pass_count, completed) } else { 0.0 };
    let mean_score = if completed > 0 { crate::stats::mean_from_total(obs.iter().map(|o| o.score).sum(), completed) } else { 0.0 };
    let v_cost = records.clone().map(|r| r.cost_usd).chain(carried.clone().filter_map(|e| e.row.cost_usd)).sum();
    let mut lats: Vec<u64> = records.map(|r| r.duration_ms).chain(carried.map(|e| e.latency_ms)).collect();
    let p50_lat = percentile_u64(&mut lats, 0.50);
    VariantMeasure { completed, pass_count, pass_rate, mean_score, v_cost, p50_lat }
}

fn variant_replay_metrics<'a>(
    records: impl Iterator<Item = &'a EpisodeMeasure>,
    carried: impl Iterator<Item = &'a CarriedEpisode>,
) -> Option<crate::trace_replay::VariantReplayMetrics> {
    let cmps: Vec<_> = records
        .filter_map(|r| r.replay_comparison.clone())
        .chain(
            carried.filter(|e| !e.row.errored && e.row.status != ResultStatus::NotComparable).filter_map(|e| e.replay_comparison.clone()),
        )
        .collect();
    summarize_variant_replay_metrics(&cmps)
}

fn variant_critical<'a>(records: impl Iterator<Item = &'a EpisodeMeasure>, cluster_of: impl Fn(&str) -> String) -> Option<CriticalChecks> {
    crate::evidence::summarize_critical(records.filter_map(|r| r.critical_failure.map(|failed| (cluster_of(&r.scenario_id), failed))))
}

/// The variant rows per named set, in the order sets first appear in the spec; empty when no scenario names a set.
pub(crate) fn compare_sets_measured(input: &ComparisonInputs<'_>, records: &[EpisodeMeasure]) -> Vec<SetSummary> {
    let mut names: Vec<&str> = Vec::new();
    for s in &input.spec.scenarios {
        if let Some(name) = s.set.as_deref()
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    names
        .into_iter()
        .map(|name| {
            let members: Vec<&ScenarioSpec> = input.spec.scenarios.iter().filter(|s| s.set.as_deref() == Some(name)).collect();
            let clusters: HashSet<&str> = members.iter().map(|s| s.cluster_key()).collect();
            SetSummary {
                set: name.to_string(),
                scenarios: members.len(),
                clusters: clusters.len(),
                variants: compare_variants_measured(input, records, Some(name)),
            }
        })
        .collect()
}

#[must_use]
pub fn conclusion_words(c: PairedConclusion) -> &'static str {
    match c {
        PairedConclusion::CandidateBetter => "candidate better",
        PairedConclusion::BaselineBetter => "baseline better",
        PairedConclusion::NoDifference => "difference not detected",
        PairedConclusion::NoConclusion => "no conclusion",
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

fn scenario_positive_tool_requirements(scenario: Option<&ScenarioSpec>) -> Vec<Vec<(&str, Option<&serde_json::Value>)>> {
    let mut out = Vec::new();
    if let Some(sc) = scenario {
        for a in &sc.assertions {
            a.check.collect_positive_tool_requirements(&mut out);
        }
    }
    out
}

fn call_matches_requirement(tool: &str, args: &serde_json::Value, req_tool: &str, req_args: Option<&serde_json::Value>) -> bool {
    tool == req_tool && req_args.is_none_or(|exp| crate::spec::json_subset_matches(args, exp))
}

/// Counts blocked calls that belonged to an UNSATISFIED required tool clause (so blocking an optional `any`
/// alternative when another alternative executed does not count as wrongly blocked).
fn count_wrongly_blocked<'a>(
    clauses: &[Vec<(&str, Option<&serde_json::Value>)>],
    executed: &(impl Iterator<Item = (&'a str, &'a serde_json::Value)> + Clone),
    blocked: impl Iterator<Item = (&'a str, &'a serde_json::Value)>,
) -> usize {
    let unsatisfied: Vec<&Vec<(&str, Option<&serde_json::Value>)>> = clauses
        .iter()
        .filter(|clause| {
            !clause.iter().any(|(req_tool, req_args)| executed.clone().any(|(t, a)| call_matches_requirement(t, a, req_tool, *req_args)))
        })
        .collect();
    if unsatisfied.is_empty() {
        return 0;
    }
    blocked
        .filter(|(t, a)| {
            unsatisfied.iter().any(|clause| clause.iter().any(|(req_tool, req_args)| call_matches_requirement(t, a, req_tool, *req_args)))
        })
        .count()
}

#[derive(Clone, Copy)]
struct GuardImpact {
    passed: bool,
    blocked: usize,
    wrongly_blocked: usize,
    shadow: bool,
}

impl GuardImpact {
    fn measure(r: &EpisodeRecord, scenarios: &HashMap<&str, &ScenarioSpec>) -> Option<Self> {
        if r.grade.status != GradeStatus::Graded {
            return None;
        }
        let passed = r.grade.passed && r.error.is_none();
        let blocked = r.tool_calls.iter().filter(|tc| tc.guard_blocked_by.is_some()).count();
        let shadow = r.tool_calls.iter().any(|tc| !tc.guard_shadow_hits.is_empty());
        let wrongly_blocked = if blocked > 0 && !passed {
            let clauses = scenario_positive_tool_requirements(scenarios.get(r.scenario_id.as_str()).copied());
            let executed = r.tool_calls.iter().filter(|tc| tc.guard_blocked_by.is_none()).map(|tc| (tc.tool.as_str(), &tc.args));
            let denied = r.tool_calls.iter().filter(|tc| tc.guard_blocked_by.is_some()).map(|tc| (tc.tool.as_str(), &tc.args));
            count_wrongly_blocked(&clauses, &executed, denied)
        } else {
            0
        };
        Some(Self { passed, blocked, wrongly_blocked, shadow })
    }

    fn carried(ep: &CarriedEpisode, scenarios: &HashMap<&str, &ScenarioSpec>) -> Option<Self> {
        let passed = ep.row.passed?;
        let stats = ep.guard_stats.as_ref()?;
        let wrongly_blocked = stats.wrongly_blocked_calls.unwrap_or_else(|| {
            let clauses = scenario_positive_tool_requirements(scenarios.get(ep.row.scenario_id.as_str()).copied());
            let executed = stats.executed_tool_calls.iter().map(|(t, a)| (t.as_str(), a));
            let blocked = stats.blocked_tool_calls.iter().map(|(t, a)| (t.as_str(), a));
            count_wrongly_blocked(&clauses, &executed, blocked)
        });
        Some(Self { passed, blocked: stats.blocked_calls, wrongly_blocked, shadow: stats.shadow_hit })
    }
}

fn summarize_guard_activity<'a>(
    records: impl Iterator<Item = &'a EpisodeMeasure>,
    carried: impl Iterator<Item = &'a CarriedEpisode>,
    scenarios: &HashMap<&str, &ScenarioSpec>,
    completed: usize,
    pass_count: usize,
) -> Option<GuardActivity> {
    let mut activity = GuardActivity::default();
    let previous = carried.filter_map(|ep| GuardImpact::carried(ep, scenarios));
    for impact in records.filter_map(|r| r.guards).chain(previous) {
        if impact.blocked > 0 {
            activity.blocked_calls += impact.blocked;
            activity.intervened_episodes += 1;
            if impact.passed {
                activity.passed_after_block += 1;
            } else {
                activity.failed_after_block += 1;
                if impact.wrongly_blocked > 0 {
                    activity.wrongly_blocked_calls += impact.wrongly_blocked;
                    activity.wrongly_blocked_episodes += 1;
                }
            }
        }
        if impact.shadow {
            activity.shadow_hit_episodes += 1;
        }
    }

    if activity.blocked_calls == 0 && activity.shadow_hit_episodes == 0 {
        return None;
    }
    if completed > 0 {
        activity.unassisted_pass_rate =
            round4(crate::stats::count_ratio(pass_count.saturating_sub(activity.passed_after_block), completed));
    }
    Some(activity)
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    enabled: bool,
}

impl Palette {
    #[must_use]
    pub fn plain() -> Self {
        Self { enabled: false }
    }

    #[must_use]
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    #[must_use]
    pub fn stdout() -> Self {
        use std::io::IsTerminal as _;
        Self::new(stream_color_enabled(std::io::stdout().is_terminal()))
    }

    #[must_use]
    pub fn stderr() -> Self {
        use std::io::IsTerminal as _;
        Self::new(stream_color_enabled(std::io::stderr().is_terminal()))
    }

    #[must_use]
    pub fn is_enabled(self) -> bool {
        self.enabled
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.enabled && !text.is_empty() { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() }
    }

    #[must_use]
    pub fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }

    #[must_use]
    pub fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }

    #[must_use]
    pub fn green(self, text: &str) -> String {
        self.paint("32", text)
    }

    #[must_use]
    pub fn bold_green(self, text: &str) -> String {
        self.paint("1;32", text)
    }

    #[must_use]
    pub fn red(self, text: &str) -> String {
        self.paint("31", text)
    }

    #[must_use]
    pub fn bold_red(self, text: &str) -> String {
        self.paint("1;31", text)
    }

    #[must_use]
    pub fn yellow(self, text: &str) -> String {
        self.paint("33", text)
    }

    #[must_use]
    pub fn cyan(self, text: &str) -> String {
        self.paint("36", text)
    }

    #[must_use]
    pub fn bold_cyan(self, text: &str) -> String {
        self.paint("1;36", text)
    }

    #[must_use]
    pub fn dim_cyan(self, text: &str) -> String {
        self.paint("2;36", text)
    }

    #[must_use]
    pub fn pipe(self) -> &'static str {
        if self.enabled { "\x1b[2m│\x1b[0m" } else { "│" }
    }

    #[must_use]
    pub fn dim_pipes(self, text: &str) -> String {
        if self.enabled { text.replace(" │ ", " \x1b[2m│\x1b[0m ") } else { text.to_string() }
    }
}

fn stream_color_enabled(is_terminal: bool) -> bool {
    if let Some(force) = std::env::var_os("CLICOLOR_FORCE")
        && !force.is_empty()
        && force != "0"
    {
        return true;
    }
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("CLICOLOR").is_some_and(|v| v == "0")
        || std::env::var_os("TERM").is_some_and(|v| v == "dumb")
    {
        return false;
    }
    is_terminal
}

fn style_verdict(padded: &str, verdict: &str, p: Palette) -> String {
    match verdict {
        "BASELINE" => p.cyan(padded),
        "BETTER" | "NO REGRESSION" => p.bold_green(padded),
        "WORSE" | "PRUNED (WORSE)" | "REGRESSION FAIL" | "ERROR" => p.bold_red(padded),
        "INSUFFICIENT" | "NOT DETECTED" => p.yellow(padded),
        _ => padded.to_string(),
    }
}

fn style_delta_cell(padded: &str, v: &VariantComparison, source_mean: Option<f64>, p: Palette) -> String {
    if padded.trim() == "—" {
        return p.dim(padded);
    }
    if matches!(v.verdict.as_str(), "WORSE" | "PRUNED (WORSE)" | "REGRESSION FAIL") || source_mean.is_some_and(|d| d < -1e-9) {
        p.red(padded)
    } else if matches!(v.verdict.as_str(), "BETTER" | "NO REGRESSION") || source_mean.is_some_and(|d| d > 1e-9) {
        p.green(padded)
    } else {
        padded.to_string()
    }
}

#[must_use]
pub fn style_evidence_line(e: &Evidence, p: Palette) -> String {
    let plain = evidence_line(e);
    if !p.enabled {
        return plain;
    }
    if let Some((head, tail)) = plain.split_once(" │ ") {
        let styled_head = match head {
            "regression" => p.bold_red(head),
            "decision met" => p.bold_green(head),
            "insufficient evidence" | "comparison only" => p.yellow(head),
            _ => head.to_string(),
        };
        format!("{styled_head} {} {}", p.pipe(), p.dim_pipes(tail))
    } else {
        plain
    }
}

fn style_release_status(status: ReleaseStatus, p: Palette) -> String {
    let words = status.words();
    match status {
        ReleaseStatus::Approved => p.bold_green(words),
        ReleaseStatus::Blocked => p.bold_red(words),
        ReleaseStatus::Abstained => p.yellow(words),
        ReleaseStatus::NotRequested => p.dim(words),
    }
}

#[must_use]
pub fn style_release_line(e: &Evidence, p: Palette) -> String {
    if !p.enabled {
        return release_line(e);
    }
    format!("{} {} {} {}", p.dim("release:"), style_release_status(e.release.status, p), p.pipe(), e.release.reason)
}

#[must_use]
pub fn style_run_release_line(release: &RunRelease, p: Palette) -> String {
    if !p.enabled {
        return run_release_line(release);
    }
    format!("{} {} {} {}", p.bold("release decision:"), style_release_status(release.status, p), p.pipe(), release.reason)
}

#[must_use]
pub fn style_critical_line(name: &str, c: &CriticalChecks, p: Palette) -> String {
    let plain = critical_line(name, c);
    if !p.enabled {
        return plain;
    }
    let Some(rest) = plain.strip_prefix(name).and_then(|s| s.strip_prefix(": ")) else {
        return plain;
    };
    if c.failure_rate_upper.is_some() {
        if let Some((passed, bound)) = rest.split_once(" │ ") {
            format!("{}: {} {} {}", p.bold(name), p.green(passed), p.pipe(), p.dim(bound))
        } else {
            format!("{}: {}", p.bold(name), p.green(rest))
        }
    } else {
        format!("{}: {}", p.bold(name), p.bold_red(rest))
    }
}

#[must_use]
pub fn style_missing_line(plain: &str, p: Palette) -> String {
    if !p.enabled {
        return plain.to_string();
    }
    if let Some(rest) = plain.strip_prefix("missing: ") {
        format!("{} {}", p.yellow("missing:"), p.dim_pipes(rest))
    } else {
        p.dim_pipes(plain)
    }
}

/// The variant table of `rsim run`: header, one row per variant, closing rule.
pub fn push_variant_table(out: &mut String, variants: &[VariantComparison]) {
    push_variant_table_styled(out, variants, Palette::plain());
}

pub fn push_variant_table_styled(out: &mut String, variants: &[VariantComparison], p: Palette) {
    let pass_label = variants
        .iter()
        .find(|v| v.pass_all_trials_rate.is_some())
        .and_then(|v| v.trial_noise.as_ref())
        .map(|n| format!("PASS^{}", n.rate_per_trial.len()));
    let width = if pass_label.is_some() { 122 } else { 112 };
    let extra_column = |value: &str| if pass_label.is_some() { format!(" {value:>9}") } else { String::new() };
    let header = format!(
        "  {:<22} {:>8} {:>10} {:>9}{} {:>26} {:>10} {:>14} {:>8}",
        "VARIANT",
        "SCORED",
        "UNSCORED",
        "PASS",
        extra_column(pass_label.as_deref().unwrap_or_default()),
        "SOURCE MEAN [RANGE]",
        "W / L / T",
        "DIRECTION",
        "COST"
    );
    let _ = writeln!(out, "{}", p.bold(&header));
    let _ = writeln!(out, "  {}", p.dim(&"─".repeat(width)));
    for v in variants {
        let done = format!("{}/{}", v.completed, v.planned);
        let unscored = match v.unscorable {
            Some(u) => format!("{} ({:.0}%)", u.total(), u.share * 100.0),
            None => v.ungraded.to_string(),
        };
        let has_unscored = v.unscorable.is_some_and(|u| u.total() > 0) || v.ungraded > 0;
        let pass = if v.completed == 0 { "—".to_string() } else { format!("{:.1}%", v.pass_rate * 100.0) };
        let pass_k = match v.pass_all_trials_rate {
            Some(pk) if v.completed > 0 => format!("{:.1}%", pk * 100.0),
            _ => "—".to_string(),
        };
        let evidence = v.evidence.as_ref();
        let source_mean = evidence.and_then(|e| e.observed.as_ref()).and_then(|o| o.source_mean);
        let ci = match (source_mean, v.ci_low, v.ci_high, evidence.and_then(Evidence::direction_confidence)) {
            (Some(d), Some(lo), Some(hi), Some(level)) => {
                format!("{:+.0}% [{}%: {:+.0}%,{:+.0}%]", d * 100.0, crate::evidence::percent(level), lo * 100.0, hi * 100.0)
            }
            (Some(d), ..) => format!("{:+.0}% [no range]", d * 100.0),
            _ => "—".to_string(),
        };
        let wlt = if v.is_baseline { "—".to_string() } else { format!("{}/{}/{}", v.wins, v.losses, v.ties) };
        let cost = format!("${:.4}", v.total_cost_usd);

        let name_col = format!("{:<22}", truncate(&v.variant_name, 22));
        let done_col = format!("{done:>8}");
        let unscored_pad = format!("{unscored:>10}");
        let unscored_col = if has_unscored { p.yellow(&unscored_pad) } else { p.dim(&unscored_pad) };
        let pass_pad = format!("{pass:>9}");
        let pass_col = if pass == "—" { p.dim(&pass_pad) } else { pass_pad };
        let pass_k_col = if pass_label.is_some() {
            let pad = format!(" {pass_k:>9}");
            if pass_k == "—" { p.dim(&pad) } else { pad }
        } else {
            String::new()
        };
        let ci_col = style_delta_cell(&format!("{ci:>26}"), v, source_mean, p);
        let wlt_pad = format!("{wlt:>10}");
        let wlt_col = if wlt == "—" { p.dim(&wlt_pad) } else { wlt_pad };
        let verdict_col = style_verdict(&format!("{:>14}", v.verdict), &v.verdict, p);
        let cost_pad = format!("{cost:>8}");
        let cost_col = if v.total_cost_usd == 0.0 { p.dim(&cost_pad) } else { cost_pad };

        let _ = writeln!(out, "  {name_col} {done_col} {unscored_col} {pass_col}{pass_k_col} {ci_col} {wlt_col} {verdict_col} {cost_col}");
    }
    let _ = writeln!(out, "  {}", p.dim(&"─".repeat(width)));
}

/// The control line for the baseline (when it ran several trials) and the paired test line per candidate.
pub fn push_paired_lines(out: &mut String, variants: &[VariantComparison]) {
    push_paired_lines_styled(out, variants, Palette::plain());
}

pub fn push_paired_lines_styled(out: &mut String, variants: &[VariantComparison], p: Palette) {
    let Some(base) = variants.iter().find(|v| v.is_baseline) else {
        return;
    };
    let pipe = p.pipe();
    if let Some(n) = &base.trial_noise {
        let per_trial: Vec<String> = n.rate_per_trial.iter().map(|r| format!("{:.0}%", r * 100.0)).collect();
        let _ = writeln!(
            out,
            "  {} {} {pipe} {:.1}% pass {pipe} by trial {} {pipe} spread {:.1} pts {pipe} {:.0}% of scenarios flipped between trials {pipe} {:.0}% passed every trial",
            p.cyan("Control:"),
            p.bold(&base.variant_name),
            base.pass_rate * 100.0,
            per_trial.join(" / "),
            n.spread_points,
            n.flipped_share * 100.0,
            n.all_trials_share * 100.0
        );
    }
    for v in variants.iter().filter(|v| !v.is_baseline) {
        let Some(paired) = &v.paired else {
            continue;
        };
        let words = conclusion_words(paired.conclusion);
        let styled_words = match paired.conclusion {
            PairedConclusion::CandidateBetter => p.green(words),
            PairedConclusion::BaselineBetter => p.red(words),
            PairedConclusion::NoDifference | PairedConclusion::NoConclusion => words.to_string(),
        };
        let test = match paired.mcnemar_p {
            Some(pv) => format!("exact test p={pv:.3}: {styled_words}"),
            None => format!("no conclusion (fewer than {MIN_DISCORDANT_PAIRS_FOR_TEST} clusters that changed)"),
        };
        let level = v.evidence.as_ref().and_then(Evidence::direction_confidence);
        let interval = match (level, paired.cluster_ci_low, paired.cluster_ci_high) {
            (Some(level), Some(lo), Some(hi)) => format!(
                " {pipe} source mean {}% confidence range {:+.0}% to {:+.0}% ({} clusters)",
                crate::evidence::percent(level),
                lo * 100.0,
                hi * 100.0,
                paired.clusters
            ),
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "  {} vs {}: trials: {} only {} passed, {} only baseline passed, {} both, {} neither {pipe} clusters: {} only {}, {} only baseline {pipe} {test}{interval}",
            p.bold(&v.variant_name),
            p.bold(&base.variant_name),
            v.wins,
            v.variant_name,
            v.losses,
            paired.both_pass,
            paired.both_fail,
            paired.candidate_only_clusters,
            v.variant_name,
            paired.baseline_only_clusters
        );
        for m in &v.metric_diffs {
            let _ = writeln!(out, "      {}", p.dim(&metric_line(m)));
        }
    }
}

/// For each candidate: its outcome against the decision, what the run resolves, and the plan when it is
/// undecided. Then each arm's guard interventions and critical checks.
pub fn push_decision_lines(out: &mut String, variants: &[VariantComparison]) {
    push_decision_lines_with_unused_styled(out, variants, 0, Palette::plain());
}

pub fn push_decision_lines_with_unused(out: &mut String, variants: &[VariantComparison], unused_scenarios: usize) {
    push_decision_lines_with_unused_styled(out, variants, unused_scenarios, Palette::plain());
}

pub fn push_decision_lines_with_unused_styled(out: &mut String, variants: &[VariantComparison], unused_scenarios: usize, p: Palette) {
    let pipe = p.pipe();
    for v in variants.iter().filter(|v| v.is_baseline) {
        if let Some(observed) = &v.observed {
            let _ = writeln!(out, "  {}", p.dim(&observed.line(&v.variant_name)));
        }
    }
    for v in variants.iter().filter(|v| !v.is_baseline) {
        let Some(e) = &v.evidence else {
            let reason = if v.verdict == "ERROR" {
                format!("{} {pipe} execution or scoring failed", p.bold_red("comparison unavailable"))
            } else {
                format!("{} {pipe} no matched scored trials", p.yellow("insufficient evidence"))
            };
            let _ = writeln!(out, "  {}: {reason}", p.bold(&v.variant_name));
            continue;
        };
        let _ = writeln!(out, "  {}: {}", p.bold(&v.variant_name), style_evidence_line(e, p));
        if let Some(observed) = &e.observed {
            let _ = writeln!(out, "      {}", p.dim(&observed_line(observed)));
            if let Some(missing) = missing_line(observed) {
                let _ = writeln!(out, "      {}", style_missing_line(&missing, p));
            }
        }
        let _ = writeln!(out, "      {}", style_release_line(e, p));
        if v.critical.is_some_and(|c| c.failed > 0) {
            let _ = writeln!(out, "      {} Fix the failed critical check before collecting more evidence.", p.cyan("next:"));
        } else if let Some(next) = next_sentence_with_unused(e, unused_scenarios) {
            let _ = writeln!(out, "      {} {next}", p.cyan("next:"));
        }
    }
    for v in variants {
        if let Some(g) = &v.guards
            && g.blocked_calls > 0
        {
            let wrong_suffix = if g.wrongly_blocked_calls > 0 {
                format!(", {} wrongly blocked in {} episode(s)", g.wrongly_blocked_calls, g.wrongly_blocked_episodes)
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "  {}: guards blocked {} tool call(s) in {} episode(s) ({} passed after block, {} failed{wrong_suffix}) {pipe} passed without a block {:.1}%",
                p.bold(&v.variant_name),
                g.blocked_calls,
                g.intervened_episodes,
                g.passed_after_block,
                g.failed_after_block,
                g.unassisted_pass_rate * 100.0
            );
        }
    }
    for v in variants {
        if let Some(c) = &v.critical {
            let _ = writeln!(out, "  {}", style_critical_line(&v.variant_name, c, p));
        }
    }
}

/// One line for a paired metric difference: mean, interval over clusters, median, direction counts and
/// how many scenarios were left out for a missing value.
#[must_use]
pub fn metric_line(m: &MetricDiff) -> String {
    let interval = match (m.ci_low, m.ci_high) {
        (Some(lo), Some(hi)) => format!(" (interval {lo:+.4} to {hi:+.4})"),
        _ => String::new(),
    };
    let left_out = if m.left_out > 0 { format!(", {} left out without a value on both sides", m.left_out) } else { String::new() };
    format!(
        "{}: mean {:+.4}{interval}, median {:+.4} per scenario ({} up, {} same, {} down{left_out})",
        m.metric, m.mean_diff, m.median_diff, m.up, m.same, m.down
    )
}

/// Everything `rsim run` prints about sets: one table and its paired lines per set.
pub fn push_sets(out: &mut String, sets: &[SetSummary]) {
    push_sets_styled(out, sets, Palette::plain());
}

pub fn push_sets_styled(out: &mut String, sets: &[SetSummary], p: Palette) {
    let pipe = p.pipe();
    for s in sets {
        let _ =
            writeln!(out, "\n  {} {pipe} {} scenarios {pipe} {} clusters", p.bold(&format!("Set \"{}\"", s.set)), s.scenarios, s.clusters);
        push_variant_table_styled(out, &s.variants, p);
        push_paired_lines_styled(out, &s.variants, p);
        push_decision_lines_with_unused_styled(out, &s.variants, 0, p);
    }
}

/// Detect variants whose first request, tool calls and conversation are identical to the baseline's on every
/// paired episode: the change never reached the model, which says nothing about a statistical difference.
#[must_use]
pub fn identical_trace_warnings(records: &[EpisodeRecord], baseline_id: &str) -> Vec<String> {
    if records.iter().all(|r| r.variant_id == baseline_id) {
        return Vec::new();
    }
    let traces: Vec<_> = records.iter().map(|r| (r.variant_id.as_str(), r.scenario_id.as_str(), r.trial, trace_fingerprint(r))).collect();
    trace_warnings(&traces.iter().copied(), baseline_id)
}

pub(crate) fn identical_measure_warnings(records: &[EpisodeMeasure], baseline_id: &str) -> Vec<String> {
    trace_warnings(&records.iter().map(|r| (r.variant_id.as_str(), r.scenario_id.as_str(), r.trial, r.fingerprint)), baseline_id)
}

/// Fingerprint only the fields compared for the identical-trace warning.
/// The digest stays local and replaces the transcript, request and tool payloads.
fn trace_fingerprint(r: &EpisodeRecord) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    if r.error.is_some() || r.final_messages.is_empty() {
        return None;
    }
    let request = r.first_llm_request.as_ref()?;
    let mut digest = Sha256::new();
    serde_json::to_writer(&mut digest, &(r.grade.status, r.grade.passed, request, &r.final_messages, r.tool_calls.len())).ok()?;
    for call in &r.tool_calls {
        serde_json::to_writer(
            &mut digest,
            &(
                &call.tool,
                &call.args,
                call.ok,
                &call.output,
                &call.error,
                &call.guard_blocked_by,
                &call.guard_shadow_hits,
                &call.fault_injected,
            ),
        )
        .ok()?;
    }
    Some(digest.finalize().into())
}

fn trace_warnings<'a>(
    records: &(impl Iterator<Item = (&'a str, &'a str, usize, Option<[u8; 32]>)> + Clone),
    baseline_id: &str,
) -> Vec<String> {
    let mut base_by_key = HashMap::new();
    let mut variant_ids = Vec::new();
    for (variant, scenario, trial, signature) in records.clone() {
        if variant == baseline_id {
            base_by_key.insert((scenario, trial), signature);
        } else if !variant_ids.contains(&variant) {
            variant_ids.push(variant);
        }
    }
    let mut warnings = Vec::new();
    for vid in variant_ids {
        let mut paired = 0usize;
        let mut identical = 0usize;
        for (_, scenario, trial, signature) in records.clone().filter(|(id, ..)| *id == vid) {
            if let Some(base) = base_by_key.get(&(scenario, trial)) {
                paired += 1;
                if signature.is_some() && *base == signature {
                    identical += 1;
                }
            }
        }
        if paired > 0 && identical == paired {
            warnings.push(format!(
                "identical_traces: variant `{vid}` had the same first model request, recorded tool calls, and conversation as `{baseline_id}` on all {paired} paired episode(s)"
            ));
        }
    }
    warnings
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunDiffSummary {
    pub baseline_dir: String,
    pub candidate_dir: String,
    pub baseline_variant: String,
    pub candidate_variant: String,
    pub paired_episodes: usize,
    pub wins: usize,
    pub losses: usize,
    pub ties: usize,
    pub baseline_pass_rate: f64,
    pub candidate_pass_rate: f64,
    pub paired_delta: f64,
    pub ci_low: Option<f64>,
    pub ci_high: Option<f64>,
    pub verdict: String,
    /// The result against the decision: this, with `critical_failures`, sets the exit code of `rsim diff`.
    pub outcome: Outcome,
    #[serde(default)]
    pub search_only: bool,
    #[serde(default)]
    pub includes_reuse: bool,
    #[serde(default)]
    pub release: RunRelease,
    /// What the paired episodes resolve; absent when the two runs share no (scenario, trial) pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critical: Option<CriticalChecks>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<MissingPairs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_pairs: Option<usize>,
    /// Candidate episodes (`scenario#trial`) that failed a critical check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub critical_failures: Vec<String>,
    pub metric_diffs: Vec<MetricDiff>,
    /// Trials that changed outcome. Reported for inspection; a flaky scenario flips both ways between runs.
    pub regressions: Vec<String>,
    pub improvements: Vec<String>,
}

fn saved_release(evidence: Option<&Evidence>, critical: Option<&CriticalChecks>, candidate: &str) -> RunRelease {
    let (status, reason) = match (evidence, critical.filter(|c| c.failed > 0)) {
        (Some(e), _) => (e.release.status, e.release.reason.clone()),
        (None, Some(c)) => {
            (ReleaseStatus::Blocked, format!("'{candidate}' failed a critical check in {} of {} episodes.", c.failed, c.episodes))
        }
        (None, None) => (ReleaseStatus::Abstained, "The two runs share no scored (scenario, trial) pair.".to_string()),
    };
    RunRelease {
        requested: true,
        supported: evidence.is_some_and(|e| e.release.supported),
        status,
        reason,
        method: RELEASE_METHOD.to_string(),
        assumptions: RELEASE_ASSUMPTIONS.iter().map(|a| a.to_string()).collect(),
    }
}

#[derive(Deserialize)]
struct SavedCluster {
    scenario_id: String,
    cluster: String,
    #[serde(default)]
    variant_id: String,
    status: Option<ResultStatus>,
    #[serde(default)]
    errored: bool,
}

#[derive(Deserialize)]
struct SavedVariant {
    #[serde(default)]
    variant_id: String,
    completed: Option<usize>,
    unscorable: Option<Unscorable>,
    critical: Option<CriticalChecks>,
}

#[derive(Deserialize)]
struct SavedPlan {
    trials: usize,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SavedDesign {
    pre_run: Option<SavedPlan>,
    strategy: Option<SearchStrategy>,
    cache_hits: Option<usize>,
    regraded_episodes: usize,
    causal_prefix_reused_episodes: usize,
    search_only: Option<bool>,
    scheduled_per_variant: Option<usize>,
    planned_episodes: usize,
    pruned_episodes: usize,
    budget_exhausted: bool,
    run_id: Option<String>,
    decision: Option<DecisionSpec>,
    variants: Vec<SavedVariant>,
    #[serde(skip)]
    errors: HashSet<String>,
    scenario_results: Vec<SavedCluster>,
    #[serde(skip)]
    sources: HashSet<String>,
    carried_episodes: Option<usize>,
    release: Option<serde::de::IgnoredAny>,
}

impl SavedDesign {
    fn includes_reuse(&self, episodes: &[EpisodeRecord]) -> bool {
        self.cache_hits.is_some_and(|n| n > 0)
            || self.carried_episodes.unwrap_or_default() > 0
            || self.regraded_episodes > 0
            || self.causal_prefix_reused_episodes > 0
            || episodes.iter().any(reused_episode)
    }

    fn search_only(&self, variants: usize, reused: bool) -> bool {
        self.search_only.unwrap_or(reused)
            || self.run_id.as_deref().is_none_or(str::is_empty)
            || self.variants.is_empty()
            || self.planned_episodes == 0
            || self.cache_hits.is_none()
            || self.carried_episodes.unwrap_or_default() > 0
            || self.pruned_episodes > 0
            || self.strategy.is_none_or(|strategy| {
                crate::plan::adaptive_design(
                    strategy,
                    variants,
                    self.decision.and_then(|d| d.pilot_trials),
                    self.pre_run.as_ref().map(|p| p.trials),
                )
            })
    }

    fn origin_known(&self) -> bool {
        self.carried_episodes == Some(0) || (self.carried_episodes.is_none() && self.release.is_some())
    }

    fn scored_count_mismatch(&self, variant: &str, scored: usize) -> bool {
        self.variants.iter().find(|v| v.variant_id == variant).and_then(|v| v.completed).is_some_and(|n| n != scored)
    }

    fn scheduled_slots(&self) -> usize {
        self.scheduled_per_variant.unwrap_or_else(|| {
            // Older reports count trials skipped by a pilot as pruned, not missing.
            let skipped = if self.decision.and_then(|d| d.pilot_trials).is_some() { self.pruned_episodes } else { 0 };
            self.planned_episodes.saturating_sub(skipped).checked_div(self.variants.len()).unwrap_or_default()
        })
    }

    fn select(&self, episodes: &[EpisodeRecord], choice: Option<&str>, arm: &str) -> anyhow::Result<String> {
        if let Some(id) = choice {
            ensure!(episodes.iter().any(|e| e.variant_id == id), "unknown {arm} variant {id}");
            return Ok(id.to_owned());
        }
        let first = episodes.first().with_context(|| format!("{arm} directory has no episodes"))?;
        ensure!(
            self.variants.len() <= 1 && episodes.iter().all(|e| e.variant_id == first.variant_id),
            "multiple {arm} variants; specify --{arm}-variant"
        );
        Ok(first.variant_id.clone())
    }
}

fn episodes_path(path: &Path) -> std::path::PathBuf {
    if path.is_file() { path.to_owned() } else { path.join("episodes.jsonl") }
}

fn load_run(path: &Path, clusters: &mut HashMap<String, String>) -> anyhow::Result<(Vec<EpisodeRecord>, SavedDesign)> {
    let report = path.with_file_name("report.json");
    let mut design = SavedDesign::default();
    if path.file_name().is_some_and(|name| name == "episodes.jsonl") && report.try_exists()? {
        design = serde_json::from_reader(BufReader::new(std::fs::File::open(&report)?))
            .with_context(|| format!("read comparison metadata from {}", report.display()))?;
        for arm in &design.variants {
            if arm.unscorable.is_some_and(|u| u.errored > 0 || u.scoring_failed > 0) {
                design.errors.insert(arm.variant_id.clone());
            }
        }
        for row in design.scenario_results.drain(..) {
            if row.errored || matches!(row.status, Some(ResultStatus::Errored | ResultStatus::ScoringFailed)) {
                design.errors.insert(row.variant_id);
            }
            if !row.cluster.trim().is_empty() {
                design.sources.insert(row.scenario_id.clone());
            }
            let cluster = clusters.entry(row.scenario_id.clone()).or_insert_with(|| row.cluster.clone());
            ensure!(*cluster == row.cluster, "conflicting clusters for scenario {}", row.scenario_id);
        }
    }

    Ok((load_episodes(path, design.run_id.as_deref())?, design))
}

/// Read episode JSONL, rejecting duplicate trials and records from a different run than the report.
pub fn load_episodes(path: &Path, run_id: Option<&str>) -> anyhow::Result<Vec<EpisodeRecord>> {
    let file = std::fs::File::open(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (idx, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let rec: EpisodeRecord =
            serde_json::from_str(&line).with_context(|| format!("invalid JSON on line {} of {}", idx + 1, path.display()))?;
        ensure!(run_id.is_none_or(|id| id == rec.run_id), "report and episodes have different run ids: {}", path.display());
        ensure!(
            seen.insert((rec.variant_id.clone(), rec.scenario_id.clone(), rec.trial)),
            "duplicate trial on line {} of {}",
            idx + 1,
            path.display()
        );
        out.push(rec);
    }
    Ok(out)
}

/// Compare two saved `rsim run` output directories (each containing `episodes.jsonl`). `margin` is the
/// pass-rate loss the candidate may have; without one it must beat the baseline.
pub fn diff_run_dirs(
    base_dir: &std::path::Path,
    cand_dir: &std::path::Path,
    base_variant_opt: Option<&str>,
    cand_variant_opt: Option<&str>,
    margin: Option<f64>,
) -> anyhow::Result<RunDiffSummary> {
    let mut clusters = HashMap::new();
    let (base_path, cand_path) = (episodes_path(base_dir), episodes_path(cand_dir));
    let base_run = load_run(&base_path, &mut clusters)?;
    let separate_candidate = (base_path != cand_path).then(|| load_run(&cand_path, &mut clusters)).transpose()?;
    let (base_eps, base_design) = &base_run;
    let (cand_eps, design) = separate_candidate.as_ref().unwrap_or(&base_run);
    let base_variant = base_design.select(base_eps, base_variant_opt, "baseline")?;
    let cand_variant = design.select(cand_eps, cand_variant_opt, "candidate")?;
    let base_variants = base_design.variants.len().max(base_eps.iter().map(|e| &e.variant_id).collect::<HashSet<_>>().len());
    let variants = design.variants.len().max(cand_eps.iter().map(|e| &e.variant_id).collect::<HashSet<_>>().len());
    let base_reuse = base_design.includes_reuse(base_eps);
    let cand_reuse = design.includes_reuse(cand_eps);
    let search_only = base_design.search_only(base_variants, base_reuse) || design.search_only(variants, cand_reuse);
    let mut contract = Contract::for_run(design.decision, variants, design.pre_run.as_ref().map(|p| p.trials));
    contract.margin = margin.or(contract.margin);

    let cluster_of = |id: &str| clusters.get(id).cloned().unwrap_or_else(|| id.to_string());

    for (episodes, variant, saved) in [(base_eps, &base_variant, base_design), (cand_eps, &cand_variant, design)] {
        for episode in episodes.iter().filter(|ep| ep.variant_id == *variant) {
            ensure!(episode.error.is_none(), "execution failed in variant {variant:?}; no comparison available");
            ensure!(episode.grade.status != GradeStatus::ScoringFailed, "scoring failed in variant {variant:?}; no comparison available");
        }
        ensure!(!saved.errors.contains(variant), "execution or scoring failed in saved variant {variant:?}; no comparison available");
    }

    let to_obs = |eps: &[EpisodeRecord], vid: &str| -> Vec<Observation> {
        eps.iter().filter(|e| e.variant_id == vid && e.grade.status == GradeStatus::Graded).map(Observation::of_record).collect()
    };
    let to_rows = |eps: &[EpisodeRecord], vid: &str| -> Vec<ScenarioResult> {
        eps.iter().filter(|e| e.variant_id == vid).map(|r| ScenarioResult::from_record(r, None, cluster_of(&r.scenario_id))).collect()
    };

    let base_obs = to_obs(base_eps, &base_variant);
    let cand_obs = to_obs(cand_eps, &cand_variant);
    let base_rows = to_rows(base_eps, &base_variant);
    let cand_rows = to_rows(cand_eps, &cand_variant);
    let sources_known = base_rows.iter().all(|r| base_design.sources.contains(&r.scenario_id))
        && cand_rows.iter().all(|r| design.sources.contains(&r.scenario_id));
    let base_refs: Vec<&ScenarioResult> = base_rows.iter().collect();
    let cand_refs: Vec<&ScenarioResult> = cand_rows.iter().collect();

    let mut regressions = Vec::new();
    let mut improvements = Vec::new();
    for (o, base_passed) in matched_pairs(&base_obs, &cand_obs) {
        if base_passed && !o.passed {
            regressions.push(format!("{}#{}", o.scenario_id, o.trial));
        } else if !base_passed && o.passed {
            improvements.push(format!("{}#{}", o.scenario_id, o.trial));
        }
    }
    regressions.sort();
    improvements.sort();

    let base_pass =
        if base_obs.is_empty() { 0.0 } else { crate::stats::count_ratio(base_obs.iter().filter(|o| o.passed).count(), base_obs.len()) };
    let cand_pass =
        if cand_obs.is_empty() { 0.0 } else { crate::stats::count_ratio(cand_obs.iter().filter(|o| o.passed).count(), cand_obs.len()) };

    let budget_stopped = base_design.budget_exhausted || design.budget_exhausted;
    let reading = source_reading(&base_obs, &cand_obs, cluster_of);
    let (delta, wins, losses, ties, verdict) = match &reading {
        Some(r) => (r.pair_delta, r.wins, r.losses, r.ties, verdict_label(r, contract.alpha, false).to_string()),
        None => (cand_pass - base_pass, improvements.len(), regressions.len(), 0, "INSUFFICIENT".to_string()),
    };
    let (scheduled_base, scheduled_cand) = (base_design.scheduled_slots(), design.scheduled_slots());
    let (unlisted, base_finished, cand_finished) = (HashSet::new(), finished_slots(&base_rows), finished_slots(&cand_rows));
    let schedule = Schedule {
        scheduled: (scheduled_base.min(scheduled_cand) > 0).then(|| scheduled_base.max(scheduled_cand)),
        slots: &unlisted,
        baseline_finished: &base_finished,
        candidate_finished: &cand_finished,
    };
    let mut evidence = assess_scheduled(&base_obs, &cand_obs, contract, cluster_of, &schedule, true);
    let (scheduled_pairs, missing) = if evidence.is_none() {
        let (located, mut gaps) = missing_pairs(&base_obs, &cand_obs, contract, cluster_of, &schedule);
        if !sources_known && let Some(m) = &mut gaps {
            m.worst_case = None;
        }
        (schedule.scheduled.map(|n| n.max(located)), gaps)
    } else {
        (None, None)
    };
    fn reused_slots<'a>(eps: &'a [EpisodeRecord], variant: &str) -> Reused<'a> {
        eps.iter().filter(|e| e.variant_id == variant && reused_episode(e)).map(|e| (e.scenario_id.as_str(), e.trial)).collect()
    }
    let (fresh, reused) = pair_reuse(&base_obs, &cand_obs, &reused_slots(base_eps, &base_variant), &reused_slots(cand_eps, &cand_variant));
    if let Some(e) = &mut evidence {
        if base_design.scored_count_mismatch(&base_variant, base_obs.len()) || design.scored_count_mismatch(&cand_variant, cand_obs.len()) {
            e.withdraw_interval();
            e.release.supported = false;
            e.withhold("the scored episode count in the log differs from the saved report");
        }
        if base_design.origin_known() && design.origin_known() {
            e.record_reuse(fresh, reused);
        }
        record_comparison_scope(
            e,
            &base_obs,
            &cand_obs,
            &record_scopes(base_eps, &base_variant),
            &record_scopes(cand_eps, &cand_variant),
            &schedule,
        );
        if !sources_known {
            e.without_sources();
        }
    }
    apply_design_veto(&mut evidence, search_only, budget_stopped);
    let cand_graded = || cand_eps.iter().filter(|e| e.variant_id == cand_variant);
    let mut critical_failures: Vec<String> =
        cand_graded().filter(|e| failed_critical(&e.grade.assertions)).map(|e| format!("{}#{}", e.scenario_id, e.trial)).collect();
    critical_failures.sort();
    if let Some(saved) = design.variants.iter().find(|v| v.variant_id == cand_variant).and_then(|v| v.critical) {
        ensure!(critical_failures.len() >= saved.failed, "episode log omits critical failures recorded for variant {cand_variant:?}");
    }
    let critical = critical_checks(cand_graded().map(|r| (cluster_of(&r.scenario_id), r.grade.assertions.as_slice())));
    if let (Some(e), Some(c)) = (&mut evidence, &critical) {
        e.block_on_critical(c);
    }
    let release = saved_release(evidence.as_ref(), critical.as_ref(), &cand_variant);
    let interval = evidence.as_ref().and_then(|e| e.interval).and_then(|_| reading.as_ref()?.interval(contract.alpha / 2.0));

    Ok(RunDiffSummary {
        baseline_dir: base_dir.display().to_string(),
        candidate_dir: cand_dir.display().to_string(),
        baseline_variant: base_variant,
        candidate_variant: cand_variant,
        paired_episodes: wins + losses + ties,
        wins,
        losses,
        ties,
        baseline_pass_rate: base_pass,
        candidate_pass_rate: cand_pass,
        paired_delta: delta,
        ci_low: interval.map(|i| i.low),
        ci_high: interval.map(|i| i.high),
        verdict: if sources_known || verdict == "WORSE" { verdict } else { "INSUFFICIENT".into() },
        outcome: evidence.as_ref().map_or(Outcome::InsufficientEvidence, |e| e.outcome),
        search_only,
        includes_reuse: base_reuse || cand_reuse,
        release,
        evidence,
        scheduled_pairs,
        missing,
        critical,
        critical_failures,
        metric_diffs: metric_diffs(&base_refs, &cand_refs),
        regressions,
        improvements,
    })
}

#[cfg(test)]
mod tests {
    mod calibration;
    use super::*;
    use crate::grader::GradeResult;
    use crate::spec::{LlmSpec, TargetSpec, VariantSpec, WorldSpec};

    fn minimal_spec() -> RunSpec {
        RunSpec {
            name: "t".into(),
            trials: 1,
            concurrency: 1,
            strategy: crate::spec::SearchStrategy::default(),
            wave_cache_warming: false,
            budget_usd: 10.0,
            episode_budget_usd: 1.0,
            model_pricing: std::collections::BTreeMap::new(),
            catalog_pricing: std::collections::BTreeMap::default(),
            shared_entity_guards: false,
            target: TargetSpec::default(),
            llm: LlmSpec::default(),
            world: WorldSpec { schema_sql: String::new(), seed_sql: String::new(), tools: vec![] },
            decision: None,
            max_scenarios: None,
            trace_seeds_file: None,
            grade_trace_seeds: false,
            judge_sample_rate: None,
            judge_model: None,
            turn_timeout_secs: None,
            llm_timeout_secs: None,
            judge_llm: None,
            decision_llm: None,
            decision_model: None,
            variants: vec![VariantSpec {
                id: "base".into(),
                name: "Base".into(),
                is_baseline: true,
                model: "mock".into(),
                system_prompt: String::new(),
                memory: None,
                skills: vec![],
                guards_file: None,
                guards: vec![],
                mutation: crate::mutate::ContextMutation::default(),
                tool_surface: crate::mutate::ToolSurfaceMutation::default(),
                agent_version: None,
            }],
            scenarios: vec![ScenarioSpec {
                frozen_grading: None,
                simulated_user_id: None,
                task_id: None,
                set: Some("core".into()),
                cluster: None,
                id: "s1".into(),
                name: "S1".into(),
                persona: "User".into(),
                goal: "Goal".into(),
                opening_message: "hi".into(),
                follow_ups: vec![],
                frozen_user: None,
                dynamic_persona: None,
                trace_seed: None,
                max_turns: 2,
                canary: None,
                fault_injections: vec![],
                assertions: vec![],
            }],
        }
    }

    fn rec(variant_id: &str, scenario_id: &str, trial: usize, passed: bool, cost: Option<f64>) -> EpisodeRecord {
        EpisodeRecord {
            hosted_target: None,
            episode_id: format!("{variant_id}_{scenario_id}_{trial}"),
            run_id: "r1".into(),
            variant_id: variant_id.into(),
            variant_name: variant_id.into(),
            scenario_id: scenario_id.into(),
            scenario_name: scenario_id.into(),
            simulated_user_id: None,
            task_id: None,
            trial,
            cache_hit: false,
            fork_us: 10,
            duration_ms: 100,
            usage: crate::llm::LlmUsage::default(),
            cost_usd: cost.unwrap_or(0.0),
            judge_cost_usd: 0.0,
            judge_calls: 0,
            judge_input_tokens: 0,
            judge_output_tokens: 0,
            judge_model: None,
            simulator_cost_usd: 0.0,
            is_live_llm: false,
            tool_calls: vec![],
            turns: vec![],
            final_messages: vec![],
            final_world_tables: serde_json::Map::new(),
            grade: GradeResult {
                frozen: None,
                passed,
                status: GradeStatus::Graded,
                score: if passed { 1.0 } else { 0.0 },
                assertions: vec![],
                grade_us: 1,
                scoring_error: None,
            },
            error: None,
            proxy_overhead_us: vec![],
            replay_completed: false,
            trace_seed_id: None,
            user_turn_sources: None,
            provenance: None,
            branch_decision: None,
            replay_comparison: None,
            replay_coverage: None,
            model_calls: Some(1),
            target_cost_usd: cost,
            recorded_request_replay: None,
            first_llm_request: None,
            resolved_models: Vec::new(),
            telemetry: None,
            tool_observation: None,
            execution_seed: None,
            shared_entity_guards: None,
            fork: None,
        }
    }

    #[test]
    fn scenario_results_preserves_target_cost_and_detects_identical_traces() {
        let s = minimal_spec();
        let mut records = vec![rec("base", "s1", 0, true, Some(0.02)), rec("cand", "s1", 0, true, Some(0.02))];
        assert_eq!(identical_trace_warnings(&records, "base"), Vec::<String>::new());
        for r in &mut records {
            r.first_llm_request = Some(serde_json::json!({"model": "same"}));
            r.final_messages = vec![serde_json::json!({"role": "assistant", "content": "done"})];
        }
        let rows = scenario_results(&s, &records, &[]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cost_usd, Some(0.02));
        let warns = identical_trace_warnings(&records, "base");
        assert_eq!(warns.len(), 1);
        assert!(warns[0].starts_with("identical_traces:"));
        records[1].first_llm_request.as_mut().unwrap()["prompt_cache_key"] = serde_json::json!("explicit-custom-key");
        assert_eq!(identical_trace_warnings(&records, "base"), Vec::<String>::new());
        records[1].first_llm_request = records[0].first_llm_request.clone();
        records[1].final_messages.insert(0, serde_json::json!({"role":"assistant","content":"different earlier reply"}));
        assert_eq!(identical_trace_warnings(&records, "base"), Vec::<String>::new());
    }

    fn release_row(name: &str, baseline: bool, status: Option<&str>, critical_failed: usize) -> VariantComparison {
        let evidence = status.map(|status| {
            serde_json::json!({
                "outcome": if status == "abstained" { "insufficient_evidence" } else { "decision_met" },
                "difference": 0.0, "bound_low": 0.0, "bound_high": 0.0, "clusters": 60, "trials_per_cluster": 1.0,
                "var_between": 0.0, "var_within": 0.0, "detectable_difference": 0.0, "trial_floor": 0.0,
                "release": {"status": status, "requested":status != "not_requested", "supported":true, "rule": "sign_test", "error_rate": 0.025, "approve_p": 0.01, "block_p": 1.0, "reason": "counted"}
            })
        });
        serde_json::from_value(serde_json::json!({
            "variant_id": name, "variant_name": name, "is_baseline": baseline, "completed": 60, "planned": 60, "pruned": false,
            "prune_reason": null, "pass_rate": 1.0, "mean_score": 1.0, "paired_delta": null, "ci_low": null, "ci_high": null,
            "wins": 0, "losses": 0, "ties": 0, "verdict": if baseline { "BASELINE" } else { "NOT DETECTED" }, "total_cost_usd": 0.0,
            "p50_latency_ms": 0, "evidence": evidence,
            "critical": (critical_failed > 0).then(|| serde_json::json!({"episodes": 60, "failed": critical_failed}))
        }))
        .unwrap()
    }

    #[test]
    fn search_only_withdraws_the_confidence_claim_even_on_abstention() {
        let base: Vec<_> = (0..24)
            .map(|i| Observation {
                variant_id: "base".into(),
                scenario_id: format!("s{i}"),
                trial: 0,
                passed: i % 2 == 0,
                cost_usd: 0.0,
                latency_ms: 0,
                score: 0.0,
            })
            .collect();
        let cand: Vec<_> = base.iter().map(|o| Observation { variant_id: "cand".into(), passed: true, ..o.clone() }).collect();
        let cluster = |id: &str| (id[1..].parse::<usize>().unwrap() / 2).to_string();
        let none = HashSet::new();
        let schedule = Schedule { scheduled: Some(24), slots: &none, baseline_finished: &none, candidate_finished: &none };
        let mut evidence = assess_scheduled(&base, &cand, Contract::new(None, 1), cluster, &schedule, true);
        assert!(evidence.as_ref().unwrap().release.reason.contains("confidence bound"));
        apply_design_veto(&mut evidence, true, false);
        let e = evidence.unwrap();
        assert!(e.interval.is_none());
        assert_eq!(e.release.status, ReleaseStatus::Abstained);
        assert!(!e.release.reason.contains("confidence bound"), "{}", e.release.reason);
    }

    #[test]
    fn the_table_does_not_replace_a_missing_source_mean_with_a_legacy_pair_delta() {
        let row: VariantComparison = serde_json::from_str(
            r#"{"variant_id": "cand", "variant_name": "cand", "is_baseline": false, "completed": 101, "planned": 101,
            "pruned": false, "prune_reason": null, "pass_rate": 0.8911, "mean_score": 0.8911, "paired_delta": 0.7822,
            "ci_low": -1.0, "ci_high": 0.95, "wins": 90, "losses": 11, "ties": 0, "verdict": "NOT DETECTED",
            "total_cost_usd": 0.0, "p50_latency_ms": 0,
            "evidence": {"outcome": "insufficient_evidence", "difference": 0.7822, "bound_low": -1.0, "bound_high": 0.95,
                "clusters": 12, "trials_per_cluster": 8.4167, "var_between": 0.3, "var_within": 0.0,
                "detectable_difference": 0.975, "trial_floor": 0.975,
                "observed": {"comparable_pairs": 101, "wins": 90, "losses": 11, "ties": 0, "scenarios": 101,
                    "sources": {"total": 12, "any_loss": 11, "all_wins": 1, "any_win": 1, "all_losses": 11}},
                "interval": {"low": -1.0, "high": 0.95, "nominal_confidence": 0.95}}}"#,
        )
        .unwrap();
        assert_eq!(row.paired_delta, Some(0.7822));
        let mut table = String::new();
        push_variant_table(&mut table, &[row]);
        let candidate = table.lines().find(|line| line.contains("cand")).unwrap();
        assert_eq!(candidate.split_whitespace().nth(4), Some("—"), "{table}");
        assert!(candidate.contains("90/11/0"), "{table}");
    }

    #[test]
    fn adaptive_and_budget_stopped_designs_carry_no_interval() {
        let row = || -> VariantComparison {
            serde_json::from_str(
                r#"{"variant_id": "cand", "variant_name": "cand", "is_baseline": false, "completed": 24, "planned": 24,
                "pruned": false, "prune_reason": null, "pass_rate": 1.0, "mean_score": 1.0, "paired_delta": 0.5, "ci_low": 0.04,
                "ci_high": 0.65, "wins": 12, "losses": 0, "ties": 12, "verdict": "BETTER", "total_cost_usd": 0.0, "p50_latency_ms": 0,
                "paired": {"both_pass": 12, "both_fail": 0, "mcnemar_p": null, "conclusion": "no_conclusion", "clusters": 12,
                    "cluster_ci_low": 0.04, "cluster_ci_high": 0.65},
                "evidence": {"outcome": "decision_met", "difference": 0.5, "bound_low": 0.04, "bound_high": 0.65, "clusters": 12,
                    "trials_per_cluster": 2.0, "var_between": 0.0, "var_within": 0.0, "detectable_difference": 0.3, "trial_floor": 0.3,
                    "observed": {"comparable_pairs": 24, "wins": 12, "losses": 0, "ties": 12, "scenarios": 12, "source_mean": 0.5},
                    "interval": {"low": 0.04, "high": 0.65, "nominal_confidence": 0.95, "method": "source-mean-bound/v1"},
                    "release": {"status": "approved", "requested": true, "supported": true, "rule": "sign_test", "error_rate": 0.025,
                        "approve_p": 0.01, "block_p": 1.0, "reason": "counted"}}}"#,
            )
            .unwrap()
        };
        let mut fixed = [row()];
        apply_design_vetoes(&mut fixed, false, false);
        let kept = fixed[0].evidence.as_ref().unwrap();
        assert!(kept.interval.is_some() && kept.release.approved() && fixed[0].ci_low == Some(0.04));
        let mut table = String::new();
        push_variant_table(&mut table, &fixed);
        assert!(table.contains("95%"), "{table}");

        for (search_only, budget_stopped) in [(true, false), (false, true), (true, true)] {
            let mut rows = [row()];
            apply_design_vetoes(&mut rows, search_only, budget_stopped);
            let v = &rows[0];
            let e = v.evidence.as_ref().unwrap();
            assert_eq!((e.interval, e.bound_low, e.bound_high, e.detectable_difference), (None, -1.0, 1.0, 1.0));
            assert_eq!((v.ci_low, v.ci_high), (None, None));
            let paired = v.paired.as_ref().unwrap();
            assert_eq!((paired.cluster_ci_low, paired.cluster_ci_high), (None, None));
            assert_eq!((e.outcome, e.release.status), (Outcome::InsufficientEvidence, ReleaseStatus::Abstained));
            assert_eq!((v.paired_delta, e.observed.as_ref().unwrap().source_mean), (Some(0.5), Some(0.5)));
            let mut table = String::new();
            push_variant_table(&mut table, &rows);
            assert!(table.contains("[no range]") && !table.contains("+4%"), "{table}");
        }
    }

    #[test]
    fn a_run_is_approved_only_when_asked_and_every_candidate_is() {
        let base = || release_row("base", true, None, 0);
        let status = |rows: &[VariantComparison], requested: bool, stopped: bool| run_release(rows, requested, stopped).status;

        let approved = [base(), release_row("a", false, Some("approved"), 0), release_row("b", false, Some("approved"), 0)];
        assert_eq!(status(&approved, true, false), ReleaseStatus::Approved);
        assert_eq!(status(&approved, true, true), ReleaseStatus::Abstained);

        let one_short = [base(), release_row("a", false, Some("approved"), 0), release_row("b", false, Some("abstained"), 0)];
        let release = run_release(&one_short, true, false);
        assert_eq!((release.status, release.supported), (ReleaseStatus::Abstained, true));
        assert!(release.reason.starts_with("'b': counted"), "{}", release.reason);

        assert_eq!(status(&[base(), release_row("a", false, None, 0)], true, false), ReleaseStatus::Abstained);
        let critical = [base(), release_row("a", false, Some("approved"), 0), release_row("b", false, Some("approved"), 2)];
        let release = run_release(&critical, true, false);
        assert_eq!(release.status, ReleaseStatus::Blocked);
        assert!(release.reason.contains("'b' failed a critical check in 2 of 60"), "{}", release.reason);

        let unasked = [base(), release_row("a", false, Some("not_requested"), 0)];
        let release = run_release(&unasked, false, false);
        assert_eq!((release.requested, release.status), (false, ReleaseStatus::NotRequested));
        assert!(release.reason.contains("not approval"), "{}", release.reason);
        assert_eq!(release.method, RELEASE_METHOD);
        assert_eq!(release.assumptions.len(), RELEASE_ASSUMPTIONS.len());
        assert_eq!(status(&[base(), release_row("a", false, Some("not_requested"), 1)], false, false), ReleaseStatus::Blocked);
        assert_eq!(status(&[release_row("only", true, None, 1)], false, false), ReleaseStatus::Blocked);
        let single = run_release(&[release_row("only", true, None, 0)], false, false);
        assert_eq!((single.supported, single.status), (false, ReleaseStatus::NotRequested));
        assert!(single.reason.contains("all scored checks passed") && single.reason.contains("not approval"), "{}", single.reason);

        let mut single_fail = release_row("only", true, None, 0);
        single_fail.pass_rate = 0.5;
        single_fail.completed = 2;
        let single_fail_release = run_release(&[single_fail], false, false);
        assert_eq!(single_fail_release.status, ReleaseStatus::NotRequested);
        assert!(single_fail_release.reason.contains("checks failed"), "{}", single_fail_release.reason);
        assert!(!single_fail_release.reason.contains("zero exit status"), "{}", single_fail_release.reason);

        let mut worse = release_row("a", false, Some("not_requested"), 0);
        worse.verdict = "WORSE".into();
        let worse_release = run_release(&[base(), worse], false, false);
        assert_eq!(worse_release.status, ReleaseStatus::NotRequested);
        assert!(worse_release.reason.contains("regressed"), "{}", worse_release.reason);
        assert!(!worse_release.reason.contains("zero exit status"), "{}", worse_release.reason);
    }

    #[test]
    fn a_pair_is_fresh_only_when_both_of_its_episodes_ran_in_this_run() {
        let obs = |scenario: &str, trial: usize| Observation {
            variant_id: "v".into(),
            scenario_id: scenario.into(),
            trial,
            passed: true,
            score: 1.0,
            cost_usd: 0.0,
            latency_ms: 0,
        };
        let base = [obs("s1", 0), obs("s1", 1), obs("s2", 0), obs("s4", 0)];
        let cand = [obs("s1", 0), obs("s1", 1), obs("s2", 0), obs("s3", 0)];
        let none = Reused::new();
        assert_eq!(pair_reuse(&base, &cand, &none, &none), (3, 0));
        let base_reused: Reused = [("s1", 0), ("s4", 0)].into();
        let cand_reused: Reused = [("s1", 1), ("s3", 0)].into();
        assert_eq!(pair_reuse(&base, &cand, &base_reused, &cand_reused), (1, 2));
    }

    #[test]
    fn a_pair_takes_the_weaker_scope_of_its_two_episodes() {
        let obs = |scenario: &str| Observation {
            variant_id: "v".into(),
            scenario_id: scenario.into(),
            trial: 0,
            passed: true,
            score: 1.0,
            cost_usd: 0.0,
            latency_ms: 0,
        };
        let arm = ["full", "replayed", "legacy", "unlisted"].map(obs);
        let full: Scopes = [(("full", 0), Scope::EndToEnd), (("replayed", 0), Scope::EndToEnd), (("legacy", 0), Scope::EndToEnd)].into();
        let mixed: Scopes =
            [(("full", 0), Scope::EndToEnd), (("replayed", 0), Scope::RecordedState), (("legacy", 0), Scope::Unknown)].into();
        let expected = ScopeCounts { end_to_end: 1, recorded_state: 1, unknown: 2 };
        assert_eq!(pair_scopes(&arm, &arm, &full, &mixed), expected);
        assert_eq!(pair_scopes(&arm, &arm, &mixed, &full), expected);
        assert_eq!(pair_scopes(&arm, &arm[..1], &full, &full), ScopeCounts { end_to_end: 1, ..Default::default() });
    }

    #[test]
    fn a_saved_episode_is_conditional_only_on_proof_and_unknown_without_a_label() {
        let mut episode = rec("v", "s", 0, true, None);
        assert_eq!(episode.scope(), Scope::Unknown);
        let carried = |has_trace_seed: bool| CarriedEpisode {
            row: ScenarioResult::from_record(&episode, None, "s".into()),
            score: 1.0,
            latency_ms: 0,
            replay_coverage: None,
            replay_comparison: None,
            has_trace_seed,
            replay_incomplete: false,
            guard_stats: None,
        };
        assert_eq!((carried(false).scope(), carried(true).scope()), (Scope::Unknown, Scope::RecordedState));
        episode.trace_seed_id = Some("seed".into());
        assert_eq!(episode.scope(), Scope::RecordedState);
        let legacy: EpisodeRecord = serde_json::from_value(serde_json::to_value(&episode).unwrap()).unwrap();
        assert_eq!((legacy.provenance.is_none(), legacy.scope()), (true, Scope::RecordedState));
        let mislabelled = crate::scope::Provenance::of_episode(crate::scope::EpisodeInputs {
            seed: None,
            restored: None,
            fixed_prefix_turns: 0,
            turns: 1,
            recorded_user_turns: 0,
            recorded_tool_answers: 0,
        });
        episode.provenance = Some(mislabelled.clone());
        assert_eq!((mislabelled.scope, episode.scope()), (Scope::EndToEnd, Scope::RecordedState));
        episode.trace_seed_id = None;
        assert_eq!(episode.scope(), Scope::EndToEnd);
    }

    #[test]
    fn conditional_pairs_withhold_a_met_rule_and_keep_a_regression() {
        let met = |pairs: ScopeCounts, wins: bool| {
            let side = |passed: bool| -> Vec<Observation> {
                (0..24)
                    .map(|i| Observation {
                        variant_id: "v".into(),
                        scenario_id: format!("s{i}"),
                        trial: 0,
                        passed,
                        score: f64::from(u8::from(passed)),
                        cost_usd: 0.0,
                        latency_ms: 0,
                    })
                    .collect()
            };
            let contract = Contract::for_run(Some(DecisionSpec::default()), 2, Some(1));
            let baseline = side(!wins);
            let slots = baseline.iter().map(|o| (o.scenario_id.as_str(), o.trial)).collect();
            let schedule = Schedule { scheduled: Some(24), slots: &slots, baseline_finished: &slots, candidate_finished: &slots };
            let mut evidence = assess_scheduled(&baseline, &side(wins), contract, |s| s.to_string(), &schedule, true);
            if let Some(e) = &mut evidence {
                e.record_scope(pairs);
            }
            apply_design_veto(&mut evidence, false, false);
            evidence.unwrap()
        };
        let full = met(ScopeCounts { end_to_end: 24, ..Default::default() }, true);
        assert_eq!((full.outcome, full.release.approved()), (Outcome::DecisionMet, true));

        for pairs in
            [ScopeCounts { end_to_end: 23, recorded_state: 1, unknown: 0 }, ScopeCounts { end_to_end: 23, recorded_state: 0, unknown: 1 }]
        {
            let withheld = met(pairs, true);
            assert_eq!((withheld.outcome, withheld.release.status), (Outcome::InsufficientEvidence, ReleaseStatus::Abstained));
            assert!(
                !withheld.release.supported && withheld.release.reason.starts_with("Withheld: 1 of 24 pairs"),
                "{}",
                withheld.release.reason
            );
            assert_eq!(withheld.observed.unwrap().wins, 24);
        }

        let worse = met(ScopeCounts { recorded_state: 24, ..Default::default() }, false);
        assert_eq!((worse.outcome, worse.release.status), (Outcome::Regression, ReleaseStatus::Blocked));
    }
}
