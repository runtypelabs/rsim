use crate::evidence::{CriticalChecks, Evidence, Outcome, PlanAction, ReleaseStatus, SourceCounts, sign_tail};
use crate::is_default as is_zero;
use crate::trace_replay::VariantReplayMetrics;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(crate) fn count_ratio(count: usize, total: usize) -> f64 {
    mean_from_total(count as f64, total)
}

pub(crate) fn count_percentage(count: usize, total: usize) -> f64 {
    mean_from_total(100.0 * count as f64, total)
}

pub(crate) fn required_samples(target: f64, per_sample: f64) -> usize {
    (target / per_sample).ceil() as usize
}

pub(crate) fn variance_of_mean(unit_variance: f64, samples: usize) -> f64 {
    unit_variance / samples as f64
}

pub(crate) fn mean_from_total(sum: f64, count: usize) -> f64 {
    sum / count as f64
}

pub(crate) fn total_from_mean(mean: f64, count: usize) -> f64 {
    mean * count as f64
}

pub(crate) fn mean(values: &[f64]) -> f64 {
    mean_from_total(values.iter().sum(), values.len())
}

pub(crate) fn rounded_sample_count(estimate: f64) -> usize {
    estimate.round() as usize
}

pub(crate) fn has_enough_clusters(effective: f64, minimum: usize) -> bool {
    rounded_sample_count(effective) >= minimum
}

pub const MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT: usize = 6;
pub const MIN_PAIRED_OBSERVATIONS_FOR_VERDICT: usize = 10;
pub const MIN_SOURCES_FOR_INTERVAL: usize = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub variant_id: String,
    pub scenario_id: String,
    pub trial: usize,
    pub passed: bool,
    pub score: f64,
    pub cost_usd: f64,
    pub latency_ms: u64,
}

impl Observation {
    /// The scored outcome of one episode. Only a graded episode has one; the caller checks that.
    pub(crate) fn of_record(r: &crate::pack::EpisodeRecord) -> Self {
        Self {
            variant_id: r.variant_id.clone(),
            scenario_id: r.scenario_id.clone(),
            trial: r.trial,
            passed: r.grade.passed && r.error.is_none(),
            score: r.grade.score,
            cost_usd: r.cost_usd,
            latency_ms: r.duration_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariantComparison {
    pub variant_id: String,
    pub variant_name: String,
    pub is_baseline: bool,
    pub completed: usize,
    pub planned: usize,
    pub pruned: bool,
    pub prune_reason: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pruned_episodes: usize,
    pub pass_rate: f64,
    pub mean_score: f64,
    pub paired_delta: Option<f64>,
    pub ci_low: Option<f64>,
    pub ci_high: Option<f64>,
    pub wins: usize,
    pub losses: usize,
    pub ties: usize,
    #[serde(default)]
    pub distinct_scenarios: usize,
    #[serde(default)]
    pub ungraded: usize,
    pub verdict: String,
    pub total_cost_usd: f64,
    pub p50_latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_metrics: Option<VariantReplayMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unscorable: Option<Unscorable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired: Option<PairedTest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial_noise: Option<TrialNoise>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metric_diffs: Vec<MetricDiff>,
    /// The decision this candidate was read against and what the run can resolve; absent on the baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
    /// Checks marked `critical`; absent when the arm scored none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critical: Option<CriticalChecks>,
    /// Share passing all k trials among scenarios scored in all k trials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_all_trials_rate: Option<f64>,
    /// Guard activity on scored episodes; absent when no guard fired or activity is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guards: Option<GuardActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<ArmObserved>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmObserved {
    pub scheduled: usize,
    pub finished: usize,
    pub scored: usize,
    pub passed: usize,
    pub independent_sources: usize,
    pub scenarios: usize,
    pub fresh: usize,
    pub reused: usize,
}

impl ArmObserved {
    #[must_use]
    pub fn gaps(&self) -> Option<String> {
        let (unscored, absent) = (self.finished.saturating_sub(self.scored), self.scheduled.saturating_sub(self.finished));
        (unscored + absent > 0).then(|| format!("{unscored} unscored, {absent} not run"))
    }

    pub fn line(&self, name: &str) -> String {
        let count = |n: usize, word: &str| if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") };
        let gaps = self.gaps().map_or_default(|gaps| format!(" │ {gaps}"));
        format!(
            "{name} observed: {} of {} scheduled scored │ {} passed, {} failed │ {}, {} │ {} fresh, {} reused{gaps}",
            self.scored,
            count(self.scheduled, "episode"),
            self.passed,
            self.scored - self.passed,
            count(self.independent_sources, "independent source"),
            count(self.scenarios, "scenario"),
            self.fresh,
            self.reused
        )
    }
}

/// Observed guard activity, not an estimate of what would happen without the guard.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct GuardActivity {
    /// Tool calls blocked or steered by an enforced runtime guard across this arm's scored episodes.
    pub blocked_calls: usize,
    /// Scored episodes where at least one tool call was blocked by an enforced guard.
    pub intervened_episodes: usize,
    /// Scored episodes that passed after an enforced guard blocked an attempted tool call.
    #[serde(alias = "rescued_episodes")]
    pub passed_after_block: usize,
    /// Scored episodes that failed even after an enforced guard blocked a tool call.
    pub failed_after_block: usize,
    /// Share of scored episodes that passed without any enforced guard block.
    pub unassisted_pass_rate: f64,
    /// Scored episodes that triggered a shadow-mode guard.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub shadow_hit_episodes: usize,
    /// Enforced guard blocks on a tool call positively required by the scenario in a failing episode.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub wrongly_blocked_calls: usize,
    /// Scored failing episodes where an enforced guard blocked a tool call positively required by the scenario.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub wrongly_blocked_episodes: usize,
}

/// Episodes left out of the pass rate, by reason. Their sum is the row's `ungraded`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Unscorable {
    pub ungraded: usize,
    pub scoring_failed: usize,
    pub not_comparable: usize,
    pub errored: usize,
    /// Share of the arm's finished episodes that were left out.
    pub share: f64,
}

impl Unscorable {
    #[must_use]
    pub fn total(&self) -> usize {
        self.ungraded + self.scoring_failed + self.not_comparable + self.errored
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairedConclusion {
    CandidateBetter,
    BaselineBetter,
    NoDifference,
    NoConclusion,
}

/// Paired comparison of a candidate with the baseline. The exact test counts clusters, not trials:
/// each cluster is reduced to one outcome per arm, the majority of its matched trials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedTest {
    /// Matched (scenario, trial) pairs where both arms passed or both failed; shown, not tested.
    pub both_pass: usize,
    pub both_fail: usize,
    #[serde(default)]
    pub baseline_only_clusters: usize,
    #[serde(default)]
    pub candidate_only_clusters: usize,
    pub mcnemar_p: Option<f64>,
    pub conclusion: PairedConclusion,
    pub clusters: usize,
    pub cluster_ci_low: Option<f64>,
    pub cluster_ci_high: Option<f64>,
}

/// How much one arm's result moves between trials of the same scenarios.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrialNoise {
    pub rate_per_trial: Vec<f64>,
    pub spread_points: f64,
    /// Scenarios scored in every observed trial; the two shares below are of these.
    pub scenarios: usize,
    pub flipped_share: f64,
    pub all_trials_share: f64,
}

/// Per-scenario difference of a count metric, candidate minus baseline (or after minus before).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricDiff {
    pub metric: String,
    pub pairs: usize,
    pub mean_diff: f64,
    pub median_diff: f64,
    pub up: usize,
    pub same: usize,
    pub down: usize,
    /// Interval of the mean difference from a bootstrap that resamples clusters; `None` below two clusters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_low: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_high: Option<f64>,
    /// Scenarios run by both sides but missing this metric on one of them, so left out of `pairs`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub left_out: usize,
}

/// Below this many discordant clusters the exact test reports no p-value and no conclusion.
pub const MIN_DISCORDANT_PAIRS_FOR_TEST: usize = 10;
/// Two arms whose unscorable shares differ by more than this many points are not compared like for like.
pub const UNSCORABLE_SHARE_WARNING_POINTS: f64 = 10.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EstimateInterval {
    pub estimate: f64,
    pub low: f64,
    pub high: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NextStepRecommendation {
    pub action: String,
    pub target_variant: Option<String>,
    pub rationale: String,
}

pub(crate) fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// Wilson 95% confidence interval for a binomial proportion k / n.
#[must_use]
pub fn wilson_interval(successes: usize, total: usize) -> Option<EstimateInterval> {
    if total == 0 {
        return None;
    }
    let n = total as f64;
    let p = count_ratio(successes, total);
    let z = 1.959_963_984_540_054_f64;
    let z2 = z * z;
    let denom = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denom;
    let half = (z * ((p * (1.0 - p) + z2 / (4.0 * n)) / n).sqrt()) / denom;
    Some(EstimateInterval { estimate: round4(p), low: round4((center - half).max(0.0)), high: round4((center + half).min(1.0)) })
}

/// Decision-theoretic next-step recommendation selector.
#[must_use]
pub fn select_next_step(variants: &[VariantComparison]) -> NextStepRecommendation {
    let step = |action: &str, target: Option<&VariantComparison>, rationale: String| NextStepRecommendation {
        action: action.to_string(),
        target_variant: target.map(|v| v.variant_id.clone()),
        rationale,
    };
    if variants.iter().any(|v| v.verdict == "ERROR") {
        return step("FIX_EXECUTION", None, "Fix execution or scoring errors and rerun before comparing outcomes.".into());
    }

    if let Some((v, c)) = variants.iter().filter(|v| !v.is_baseline).find_map(|v| v.critical.filter(|c| c.failed > 0).map(|c| (v, c))) {
        let rationale = format!(
            "'{}' failed a critical check in {} of {} episodes. Fix that before reading the comparison.",
            v.variant_name, c.failed, c.episodes
        );
        return step("CRITICAL_CHECK_FAILED", Some(v), rationale);
    }

    // Check if every variant had ungraded / scoring_failed episodes with zero scored outcomes
    let any_scored = variants.iter().any(|v| v.completed > 0);
    if !any_scored {
        let rationale = "No scored episodes completed (ungraded or scoring_failed). Add assertions or fix judge errors before evaluating.";
        return step("FIX_SCORING_OR_ASSERTIONS", None, rationale.into());
    }

    if variants.len() == 1 {
        return step("REVIEW_SINGLE_VARIANT", None, "Inspect the scored episodes and their assertions.".into());
    }

    let clean = |v: &&VariantComparison| !v.is_baseline && !v.pruned && v.critical.is_none_or(|c| c.failed == 0);
    let advisable = |e: &Evidence| {
        e.outcome == Outcome::DecisionMet
            && (e.release.approved() || (e.release.supported && !e.release.requested && e.release.status == ReleaseStatus::NotRequested))
    };
    let best_better = variants
        .iter()
        .filter(clean)
        .filter(|v| v.evidence.as_ref().is_some_and(|e| e.margin.is_none() && advisable(e)))
        .max_by(|a, b| a.pass_rate.total_cmp(&b.pass_rate));

    if let Some(winner) = best_better
        && let Some(e) = &winner.evidence
    {
        let delta_pts = winner.paired_delta.unwrap_or(0.0) * 100.0;
        return NextStepRecommendation {
            action: "SHIP_WINNER".to_string(),
            target_variant: Some(winner.variant_id.clone()),
            rationale: format!(
                "Review '{}'. Advice alone is not release approval. {} ({:+.1}pp paired difference over {} scenarios, {}W/{}L/{}T, cost ${:.4}).",
                winner.variant_name,
                e.release.reason,
                delta_pts,
                winner.distinct_scenarios,
                winner.wins,
                winner.losses,
                winner.ties,
                winner.total_cost_usd
            ),
        };
    }

    // A candidate inside the stated margin meets the decision without beating the baseline.
    let within_margin = variants
        .iter()
        .filter(clean)
        .filter(|v| v.evidence.as_ref().is_some_and(|e| e.margin.is_some() && advisable(e)))
        .min_by(|a, b| a.total_cost_usd.total_cmp(&b.total_cost_usd));
    if let Some(v) = within_margin
        && let Some(e) = &v.evidence
    {
        return NextStepRecommendation {
            action: "DECISION_MET".to_string(),
            target_variant: Some(v.variant_id.clone()),
            rationale: format!("Review '{}'. Advice alone is not release approval. {}", v.variant_name, e.release.reason),
        };
    }

    // Small-sample regression pass: candidate fixed >=1 failure with 0 losses, but <6 independent scenarios
    let regression_pass = variants
        .iter()
        .filter(|v| {
            !v.is_baseline && !v.pruned && v.wins > 0 && v.losses == 0 && v.distinct_scenarios < MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT
        })
        .max_by_key(|v| v.wins);
    if let Some(reg) = regression_pass {
        let rationale = format!(
            "'{}' passed regression check ({}W/0L across {} scenario(s)), but at least {} independent scenarios & {} pairs are required before calling a ship winner.",
            reg.variant_name, reg.wins, reg.distinct_scenarios, MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT, MIN_PAIRED_OBSERVATIONS_FOR_VERDICT,
        );
        return step("REGRESSION_PASSED_NEED_MORE_SCENARIOS", Some(reg), rationale);
    }

    // An undecided candidate with a plan: say whether scenarios or trials settle it, and how many.
    let undecided = variants
        .iter()
        .filter(|v| !v.is_baseline && !v.pruned)
        .filter_map(|v| {
            let e = v.evidence.as_ref().filter(|e| e.outcome == Outcome::InsufficientEvidence)?;
            Some((v, e, e.plan.as_ref()?))
        })
        .max_by(|a, b| a.0.paired_delta.unwrap_or(0.0).total_cmp(&b.0.paired_delta.unwrap_or(0.0)));
    if let Some((v, e, plan)) = undecided {
        let action = match plan.action {
            PlanAction::AddScenarios => "ADD_SCENARIOS",
            PlanAction::AddTrials => "ADD_TRIALS",
        };
        return step(action, Some(v), format!("'{}' is undecided. {}", v.variant_name, crate::evidence::plan_sentence(e, plan)));
    }

    if let Some(v) = variants.iter().filter(clean).find(|v| v.evidence.as_ref().is_some_and(|e| e.missingness_downgraded)) {
        let rationale = format!(
            "'{}' met the rule on its comparable pairs, but its missing results could hide a loss. Rerun so that every scheduled pair is scored on both arms.",
            v.variant_name
        );
        return step("RERUN_FULL_TO_CONFIRM", Some(v), rationale);
    }

    if let Some(v) = variants.iter().filter(clean).find(|v| v.evidence.as_ref().is_some_and(|e| e.incomplete_scope_downgraded)) {
        let rationale = format!(
            "'{}' met the rule on its comparable pairs, but an incomplete pair used a recorded state or has unknown scope. Rerun end to end without recorded histories before shipping.",
            v.variant_name
        );
        return step("CONFIRM_END_TO_END", Some(v), rationale);
    }

    let rationale = "No candidate met the source rule against the baseline. Use `rsim fork <pack> --guards ...` to fix top failure modes.";
    step("KEEP_BASELINE_AND_FORK_FAILURES", None, rationale.into())
}

#[must_use]
pub fn sequential_worse_e_value(wins: usize, losses: usize) -> f64 {
    let n = wins + losses;
    if n == 0 {
        return 1.0;
    }
    let p_alt = 0.78_f64;
    let p_null = 0.50_f64;
    let log_likelihood_ratio = |count: usize, alt: f64, null: f64| count as f64 * (alt / null).ln();
    let log_e = log_likelihood_ratio(losses, p_alt, p_null) + log_likelihood_ratio(wins, 1.0 - p_alt, 1.0 - p_null);
    log_e.exp()
}

pub fn should_prune_candidate(baseline_obs: &[Observation], candidate_obs: &[Observation], min_pairs: usize) -> Option<String> {
    if count_paired_outcomes(baseline_obs, candidate_obs).2 < min_pairs {
        return None;
    }
    let sources = baseline_obs.iter().map(|o| &o.scenario_id).collect::<HashSet<_>>().len();
    should_prune_candidate_clustered(baseline_obs, candidate_obs, MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT, sources, 1, str::to_string)
}

pub fn should_prune_candidate_clustered(
    baseline_obs: &[Observation],
    candidate_obs: &[Observation],
    min_clusters: usize,
    total_spec_clusters: usize,
    num_candidates: usize,
    cluster_of: impl Fn(&str) -> String,
) -> Option<String> {
    should_prune_candidate_clustered_with_looks(
        baseline_obs,
        candidate_obs,
        min_clusters,
        total_spec_clusters,
        num_candidates,
        1,
        cluster_of,
    )
}

pub fn should_prune_candidate_clustered_with_looks(
    baseline_obs: &[Observation],
    candidate_obs: &[Observation],
    min_clusters: usize,
    total_spec_clusters: usize,
    num_candidates: usize,
    max_looks: usize,
    cluster_of: impl Fn(&str) -> String,
) -> Option<String> {
    if total_spec_clusters < min_clusters || max_looks == 0 {
        return None;
    }
    let clusters = paired_cluster_diffs(baseline_obs, candidate_obs, cluster_of);
    if clusters.len() < min_clusters || effective_cluster_count(&clusters) < min_clusters as f64 {
        return None;
    }
    let total_diff: f64 = clusters.iter().flatten().sum();
    if total_diff >= 0.0 {
        return None;
    }
    let threshold = 20.0 * num_candidates.max(1) as f64 * max_looks as f64;
    let log_score: f64 = clusters
        .iter()
        .map(|c| {
            let mean = mean(c);
            (1.0 - 0.5 * mean).ln()
        })
        .sum();
    (log_score >= threshold.ln()).then(|| {
        let pairs: usize = clusters.iter().map(Vec::len).sum();
        format!(
            "search-only heuristic: log cluster score {log_score:.2} >= {:.2} ({max_looks} planned looks; delta={:+.1}pp across {} clusters)",
            threshold.ln(),
            mean_from_total(100.0 * total_diff, pairs),
            clusters.len()
        )
    })
}

/// Each candidate observation that has a baseline observation of the same (scenario, trial), with whether that baseline passed.
pub(crate) fn matched_pairs<'a>(
    baseline: &'a [Observation],
    candidate: &'a [Observation],
) -> impl Iterator<Item = (&'a Observation, bool)> {
    let base_map: HashMap<(&str, usize), bool> = baseline.iter().map(|o| ((o.scenario_id.as_str(), o.trial), o.passed)).collect();
    candidate.iter().filter_map(move |o| Some((o, *base_map.get(&(o.scenario_id.as_str(), o.trial))?)))
}

#[must_use]
pub fn count_paired_outcomes(baseline_obs: &[Observation], candidate_obs: &[Observation]) -> (usize, usize, usize) {
    let (mut wins, mut losses, mut pairs) = (0usize, 0usize, 0usize);
    for (o, b_pass) in matched_pairs(baseline_obs, candidate_obs) {
        pairs += 1;
        match (b_pass, o.passed) {
            (false, true) => wins += 1,
            (true, false) => losses += 1,
            _ => {}
        }
    }
    (wins, losses, pairs)
}

/// Differences (candidate minus baseline: 1, 0 or -1) of matched (scenario, trial) pairs, grouped by cluster in
/// cluster order.
pub fn paired_cluster_diffs(
    baseline_obs: &[Observation],
    candidate_obs: &[Observation],
    cluster_of: impl Fn(&str) -> String,
) -> Vec<Vec<f64>> {
    let mut by_cluster: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for (o, d) in matched_diffs(baseline_obs, candidate_obs) {
        by_cluster.entry(cluster_of(&o.scenario_id)).or_default().push(d);
    }
    by_cluster.into_values().collect()
}

pub(crate) fn matched_diffs<'a>(baseline: &'a [Observation], candidate: &'a [Observation]) -> impl Iterator<Item = (&'a Observation, f64)> {
    matched_pairs(baseline, candidate).map(|(o, b_pass)| (o, f64::from(u8::from(o.passed)) - f64::from(u8::from(b_pass))))
}

/// Kish's effective number of independent clusters `(\sum n_c)^2 / (\sum n_c^2)`.
/// Equals `clusters.len()` for balanced cluster sizes and shrinks toward 1 when a single cluster dominates.
#[must_use]
pub fn effective_cluster_count(clusters: &[Vec<f64>]) -> f64 {
    minimum_effective_clusters(clusters, 0, clusters.iter().map(Vec::len).sum())
}

pub(crate) fn minimum_effective_clusters(clusters: &[Vec<f64>], unlocated: usize, comparable: usize) -> f64 {
    let (squares, largest) = clusters.iter().fold((0.0, 0.0_f64), |(squares, largest), cluster| {
        let size = cluster.len() as f64;
        (squares + size.powi(2), largest.max(size))
    });
    // INVARIANT: adding every unlocated slot to the largest source maximizes the sum of squared sizes.
    let extra = unlocated as f64;
    let sq_sum = squares + extra * (2.0 * largest + extra);
    // INVARIANT: every partial restoration has at least the observed pair count and at most the full sum of squares.
    if sq_sum <= 0.0 { 0.0 } else { (comparable as f64).powi(2) / sq_sum }
}

/// One-sided upper bound, at level `tail`, on the rate of an event never seen in `n` independent draws
/// (near `3 / n` at 5%).
#[must_use]
pub fn zero_event_bound(n: usize, tail: f64) -> f64 {
    zero_event_bound_f64(n as f64, tail)
}

fn binomial_log_masses(n: usize, p: f64) -> impl Iterator<Item = f64> {
    let p = p.clamp(1e-12, 1.0 - 1e-12);
    let (log_p, log_q) = (p.ln(), (-p).ln_1p());
    let mut log_mass = n as f64 * log_q;
    (0..=n).map(move |i| {
        if i > 0 {
            log_mass += ((n - i + 1) as f64).ln() - (i as f64).ln() + log_p - log_q;
        }
        log_mass
    })
}

fn log_add(a: f64, b: f64) -> f64 {
    let (high, low) = if a > b { (a, b) } else { (b, a) };
    if low == f64::NEG_INFINITY { high } else { high + (low - high).exp().ln_1p() }
}

pub fn binomial_lower_tail(n: usize, p: f64, k: usize) -> f64 {
    if k >= n {
        return 1.0;
    }
    binomial_log_masses(n, p).take(k + 1).fold(f64::NEG_INFINITY, log_add).exp().min(1.0)
}

pub fn binomial_tail_limit(n: usize, p: f64, tail: f64) -> Option<usize> {
    let limit = tail.ln();
    let mut log_tail = f64::NEG_INFINITY;
    binomial_log_masses(n, p)
        .take(n)
        .take_while(|mass| {
            log_tail = log_add(log_tail, *mass);
            log_tail <= limit
        })
        .count()
        .checked_sub(1)
}

/// Continuous version of [`zero_event_bound`] accepting effective cluster counts.
#[must_use]
pub fn zero_event_bound_f64(n: f64, tail: f64) -> f64 {
    if !n.is_finite() || n <= 0.0 { 1.0 } else { 1.0 - tail.clamp(1e-9, 1.0).powf(1.0 / n) }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SourceReading {
    pub pair_delta: f64,
    pub wins: usize,
    pub losses: usize,
    pub ties: usize,
    pub means: Vec<f64>,
    pub counts: SourceCounts,
}

impl SourceReading {
    #[must_use]
    pub fn of(clusters: &[Vec<f64>]) -> Option<Self> {
        let pairs: usize = clusters.iter().map(Vec::len).sum();
        if pairs == 0 {
            return None;
        }
        let wins = clusters.iter().flatten().filter(|d| **d > 0.0).count();
        let losses = clusters.iter().flatten().filter(|d| **d < 0.0).count();
        Some(Self {
            pair_delta: mean_from_total(wins as f64 - losses as f64, pairs),
            wins,
            losses,
            ties: pairs - wins - losses,
            means: clusters.iter().map(|c| mean(c)).collect(),
            counts: SourceCounts::of(clusters),
        })
    }

    #[must_use]
    pub fn pairs(&self) -> usize {
        self.wins + self.losses + self.ties
    }

    #[must_use]
    pub fn source_mean(&self) -> f64 {
        mean(&self.means)
    }

    #[must_use]
    pub fn interval(&self, tail: f64) -> Option<MeanInterval> {
        bounded_mean_interval(&self.means, tail)
    }
}

pub fn source_reading(
    baseline_obs: &[Observation],
    candidate_obs: &[Observation],
    cluster_of: impl Fn(&str) -> String,
) -> Option<SourceReading> {
    SourceReading::of(&paired_cluster_diffs(baseline_obs, candidate_obs, cluster_of))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeanInterval {
    pub estimate: f64,
    pub low: f64,
    pub high: f64,
}

#[must_use]
pub fn bounded_mean_interval(values: &[f64], tail: f64) -> Option<MeanInterval> {
    let n = values.len();
    if n < MIN_SOURCES_FOR_INTERVAL {
        return None;
    }
    // INVARIANT: values are independent and lie in [-1, 1]; each side errs at most `tail`, half per bound.
    let log_level = (tail.clamp(1e-12, 1.0) / 2.0).ln();
    let estimate = mean(values);
    let hoeffding = (-2.0 * log_level / n as f64).sqrt();
    let product = |sign: f64| {
        let log_sum: f64 = values.iter().map(|d| (sign * d.clamp(-1.0, 1.0)).ln_1p()).sum();
        mean_from_total(log_level + log_sum, n).exp()
    };
    Some(MeanInterval {
        estimate,
        low: (estimate - hoeffding).max(product(1.0) - 1.0).clamp(-1.0, estimate),
        high: (estimate + hoeffding).min(1.0 - product(-1.0)).clamp(estimate, 1.0),
    })
}

/// Distinct scenarios with at least one (scenario, trial) pair scored in both arms.
#[must_use]
pub fn matched_scenarios(baseline_obs: &[Observation], candidate_obs: &[Observation]) -> usize {
    let base: HashSet<(&str, usize)> = baseline_obs.iter().map(|o| (o.scenario_id.as_str(), o.trial)).collect();
    candidate_obs
        .iter()
        .filter(|o| base.contains(&(o.scenario_id.as_str(), o.trial)))
        .map(|o| o.scenario_id.as_str())
        .collect::<HashSet<_>>()
        .len()
}

#[must_use]
pub fn verdict_label(reading: &SourceReading, alpha: f64, legacy_check: bool) -> &'static str {
    let SourceCounts { total, any_loss, all_wins, any_win, all_losses } = reading.counts;
    if total < MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT || reading.pairs() < MIN_PAIRED_OBSERVATIONS_FOR_VERDICT {
        return if legacy_check && reading.wins > 0 && reading.losses == 0 {
            "NO REGRESSION"
        } else if legacy_check && reading.losses > 0 && reading.wins == 0 {
            "REGRESSION FAIL"
        } else {
            "INSUFFICIENT"
        };
    }
    let tail = alpha / 2.0;
    let interval = reading.interval(tail);
    if interval.is_some_and(|i| i.low > 0.0) || sign_tail(all_wins, any_loss) <= tail {
        "BETTER"
    } else if interval.is_some_and(|i| i.high < 0.0) || sign_tail(all_losses, any_win) <= tail {
        "WORSE"
    } else {
        "NOT DETECTED"
    }
}

pub fn percentile_u64(values: &mut [u64], pct: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let idx = (((values.len() - 1) as f64) * pct).round() as usize;
    values[idx.min(values.len() - 1)]
}

/// Exact two-sided `McNemar` test: twice the binomial(n, 1/2) tail at the smaller discordant count.
/// `None` when there are fewer than `MIN_DISCORDANT_PAIRS_FOR_TEST` discordant pairs.
pub fn mcnemar_exact_p(baseline_only: usize, candidate_only: usize) -> Option<f64> {
    let n = baseline_only + candidate_only;
    if n < MIN_DISCORDANT_PAIRS_FOR_TEST {
        return None;
    }
    // WHY: 0.5^n underflows past ~1,000 pairs, so the terms are summed in log space.
    let log_half_n = -(n as f64) * std::f64::consts::LN_2;
    let mut log_choose = 0.0;
    let mut log_terms = Vec::with_capacity(baseline_only.min(candidate_only) + 1);
    for i in 0..=baseline_only.min(candidate_only) {
        if i > 0 {
            log_choose += ((n - i + 1) as f64).ln() - (i as f64).ln();
        }
        log_terms.push(log_choose + log_half_n);
    }
    let max = log_terms.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let tail = max.exp() * log_terms.iter().map(|t| (t - max).exp()).sum::<f64>();
    Some((2.0 * tail).min(1.0))
}

#[must_use]
pub fn paired_conclusion(baseline_only: usize, candidate_only: usize, p: Option<f64>, alpha: f64) -> PairedConclusion {
    match p {
        None => PairedConclusion::NoConclusion,
        Some(p) if p < alpha && candidate_only > baseline_only => PairedConclusion::CandidateBetter,
        Some(p) if p < alpha && baseline_only > candidate_only => PairedConclusion::BaselineBetter,
        Some(_) => PairedConclusion::NoDifference,
    }
}

/// Both-pass, both-fail, baseline-only and candidate-only counts over matched (scenario, trial) pairs.
#[must_use]
pub fn paired_cells(baseline_obs: &[Observation], candidate_obs: &[Observation]) -> (usize, usize, usize, usize) {
    let (mut both_pass, mut both_fail, mut baseline_only, mut candidate_only) = (0, 0, 0, 0);
    for (o, b_pass) in matched_pairs(baseline_obs, candidate_obs) {
        match (b_pass, o.passed) {
            (true, true) => both_pass += 1,
            (false, false) => both_fail += 1,
            (true, false) => baseline_only += 1,
            (false, true) => candidate_only += 1,
        }
    }
    (both_pass, both_fail, baseline_only, candidate_only)
}

/// Reduces matched pairs `(cluster, baseline passed, candidate passed)` to one outcome per arm per cluster,
/// the majority of its pairs (a tie has none), and counts clusters where only the baseline or only the
/// candidate passed.
pub fn discordant_clusters(pairs: impl IntoIterator<Item = (String, bool, bool)>) -> (usize, usize) {
    let mut net: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for (cluster, base, cand) in pairs {
        let e = net.entry(cluster).or_default();
        e.0 += if base { 1 } else { -1 };
        e.1 += if cand { 1 } else { -1 };
    }
    let baseline_only = net.values().filter(|(b, c)| *b > 0 && *c < 0).count();
    let candidate_only = net.values().filter(|(b, c)| *b < 0 && *c > 0).count();
    (baseline_only, candidate_only)
}

pub fn paired_test(
    baseline_obs: &[Observation],
    candidate_obs: &[Observation],
    alpha: f64,
    cluster_of: impl Fn(&str) -> String,
) -> Option<PairedTest> {
    let (both_pass, both_fail, baseline_only, candidate_only) = paired_cells(baseline_obs, candidate_obs);
    if both_pass + both_fail + baseline_only + candidate_only == 0 {
        return None;
    }
    let matched = matched_pairs(baseline_obs, candidate_obs).map(|(o, b_pass)| (cluster_of(&o.scenario_id), b_pass, o.passed));
    let (baseline_only_clusters, candidate_only_clusters) = discordant_clusters(matched);
    let mcnemar_p = mcnemar_exact_p(baseline_only_clusters, candidate_only_clusters);
    let reading = source_reading(baseline_obs, candidate_obs, cluster_of);
    let interval = reading.as_ref().and_then(|r| r.interval(alpha / 2.0));
    Some(PairedTest {
        both_pass,
        both_fail,
        baseline_only_clusters,
        candidate_only_clusters,
        mcnemar_p: mcnemar_p.map(round4),
        conclusion: paired_conclusion(baseline_only_clusters, candidate_only_clusters, mcnemar_p, alpha),
        clusters: reading.map_or(0, |r| r.counts.total),
        cluster_ci_low: interval.map(|i| i.low),
        cluster_ci_high: interval.map(|i| i.high),
    })
}

/// Trial-to-trial movement of one arm; `None` unless it was scored in at least two trials.
pub fn trial_noise(obs: &[Observation]) -> Option<TrialNoise> {
    let mut by_trial: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    let mut by_scenario: BTreeMap<&str, (usize, HashSet<usize>, usize)> = BTreeMap::new();
    for o in obs {
        let t = by_trial.entry(o.trial).or_default();
        t.0 += usize::from(o.passed);
        t.1 += 1;
        let s = by_scenario.entry(o.scenario_id.as_str()).or_default();
        s.0 += usize::from(o.passed);
        s.1.insert(o.trial);
        s.2 += 1;
    }
    if by_trial.len() < 2 {
        return None;
    }
    let rate_per_trial: Vec<f64> = by_trial.values().map(|(p, n)| round4(count_ratio(*p, *n))).collect();
    let max = rate_per_trial.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let min = rate_per_trial.iter().copied().fold(f64::INFINITY, f64::min);
    let repeated: Vec<(usize, usize)> = by_scenario
        .values()
        .filter(|(_, trials, n)| trials.len() == by_trial.len() && *n == by_trial.len())
        .map(|(p, _, n)| (*p, *n))
        .collect();
    if repeated.is_empty() {
        return None;
    }
    let share = |count: usize| round4(count_ratio(count, repeated.len()));
    Some(TrialNoise {
        spread_points: round1((max - min) * 100.0),
        rate_per_trial,
        scenarios: repeated.len(),
        flipped_share: share(repeated.iter().filter(|(p, n)| *p > 0 && p < n).count()),
        all_trials_share: share(repeated.iter().filter(|(p, n)| p == n).count()),
    })
}

/// Per-scenario difference of a metric: each side is averaged over its trials, then paired by scenario id.
/// The interval resamples clusters of scenarios (`cluster_of` maps a scenario to its cluster).
pub fn paired_metric_diff(
    metric: &str,
    baseline: &[(&str, f64)],
    candidate: &[(&str, f64)],
    cluster_of: impl Fn(&str) -> String,
) -> Option<MetricDiff> {
    let mean_by_scenario = |values: &[(&str, f64)]| {
        let mut sums: BTreeMap<String, (f64, usize)> = BTreeMap::new();
        for (scenario, v) in values {
            let e = sums.entry(scenario.to_string()).or_default();
            e.0 += v;
            e.1 += 1;
        }
        sums.into_iter().map(|(k, (sum, n))| (k, mean_from_total(sum, n))).collect::<BTreeMap<_, _>>()
    };
    let base = mean_by_scenario(baseline);
    let cand = mean_by_scenario(candidate);
    let mut by_cluster: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for (k, c) in &cand {
        if let Some(b) = base.get(k) {
            by_cluster.entry(cluster_of(k)).or_default().push(c - b);
        }
    }
    let mut diffs: Vec<f64> = by_cluster.values().flatten().copied().collect();
    if diffs.is_empty() {
        return None;
    }
    diffs.sort_by(f64::total_cmp);
    let n = diffs.len();
    let middle = n / 2;
    let median = if n % 2 == 1 { diffs[middle] } else { mean_from_total(diffs[middle - 1] + diffs[middle], 2) };
    let eps = 1e-9;
    let interval = cluster_mean_interval(&by_cluster.into_values().collect::<Vec<_>>(), 2_000, 0.05);
    Some(MetricDiff {
        metric: metric.to_string(),
        pairs: n,
        mean_diff: round4(mean(&diffs)),
        median_diff: round4(median),
        up: diffs.iter().filter(|d| **d > eps).count(),
        same: diffs.iter().filter(|d| d.abs() <= eps).count(),
        down: diffs.iter().filter(|d| **d < -eps).count(),
        ci_low: interval.map(|i| round4(i.0)),
        ci_high: interval.map(|i| round4(i.1)),
        left_out: 0,
    })
}

/// Sorted means of `resamples` seeded resamples, each drawing as many whole clusters as there are.
/// The fixed seed keeps every interval repeatable run to run.
fn bootstrap_cluster_means(clusters: &[Vec<f64>], resamples: usize) -> Vec<f64> {
    let k = clusters.len();
    let mut rng = StdRng::seed_from_u64(0x51A7_5EED);
    let mut boots = Vec::with_capacity(resamples);
    for _ in 0..resamples {
        let (mut sum, mut count) = (0.0, 0usize);
        for _ in 0..k {
            let c = &clusters[rng.random_range(0..k)];
            sum += c.iter().sum::<f64>();
            count += c.len();
        }
        boots.push(if count > 0 { mean_from_total(sum, count) } else { 0.0 });
    }
    boots.sort_by(f64::total_cmp);
    boots
}

fn bootstrap_ranks(resamples: usize, tail: f64) -> (usize, f64) {
    let n = resamples as f64;
    ((n * tail).floor() as usize, (n * (1.0 - tail)).ceil())
}

/// Percentile bootstrap interval of the mean of all values, resampling whole clusters; `None` below two clusters.
fn cluster_mean_interval(clusters: &[Vec<f64>], resamples: usize, alpha: f64) -> Option<(f64, f64)> {
    let k = clusters.len();
    if k < 2 || resamples == 0 {
        return None;
    }
    let boots = bootstrap_cluster_means(clusters, resamples);
    let (low_idx, upper_rank) = bootstrap_ranks(resamples, alpha / 2.0);
    let high_idx = (upper_rank as usize).min(resamples - 1);
    Some((boots[low_idx], boots[high_idx]))
}

/// One warning for each candidate whose change from the baseline is smaller than the larger of the two arms'
/// spread between repeat trials. `set` names the set the rows were computed over.
#[must_use]
pub fn trial_noise_warnings(variants: &[VariantComparison], set: Option<&str>) -> Vec<String> {
    let Some(base) = variants.iter().find(|v| v.is_baseline) else {
        return Vec::new();
    };
    let where_ = set.map_or_default(|s| format!("In set \"{s}\", "));
    variants
        .iter()
        .filter(|v| !v.is_baseline)
        .filter_map(|v| {
            let delta = v.paired_delta? * 100.0;
            let noise = base.trial_noise.as_ref()?.spread_points.max(v.trial_noise.as_ref()?.spread_points);
            (noise > 0.0 && delta.abs() < noise).then(|| {
                format!(
                    "{where_}{} differs from {} by {delta:+.1} points, less than the {noise:.1}-point spread between repeat trials.",
                    v.variant_name, base.variant_name
                )
            })
        })
        .collect()
}

/// One warning for each pair of arms whose unscorable shares differ by more than the warning threshold.
#[must_use]
pub fn unscorable_share_warnings(variants: &[VariantComparison]) -> Vec<String> {
    let rows: Vec<(&str, f64)> = variants.iter().filter_map(|v| v.unscorable.map(|u| (v.variant_name.as_str(), u.share))).collect();
    let mut warnings = Vec::new();
    for (i, (a, a_share)) in rows.iter().enumerate() {
        for (b, b_share) in &rows[i + 1..] {
            if round1((a_share - b_share).abs() * 100.0) > UNSCORABLE_SHARE_WARNING_POINTS {
                warnings.push(format!(
                    "{a} left {:.1}% of its episodes unscored and {b} left {:.1}%, so their pass rates cover different conversations.",
                    a_share * 100.0,
                    b_share * 100.0
                ));
            }
        }
    }
    warnings
}

/// Acklam rational approximation of the standard normal quantile Φ⁻¹(p).
pub(crate) fn normal_quantile(p: f64) -> f64 {
    let p = p.clamp(1e-9, 1.0 - 1e-9);
    let center_num = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    let center_den =
        [-5.447_609_879_822_406e1, 1.615_858_368_580_409e2, -1.556_989_798_598_866e2, 6.680_131_188_771_972e1, -1.328_068_155_288_572e1];
    let tail_num = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    let tail_den = [7.784_695_709_041_462e-3, 3.224_671_290_700_398e-1, 2.445_134_137_142_996, 3.754_408_661_907_416];
    let p_low = 0.02425;
    let p_high = 1.0 - p_low;
    if p < p_low {
        let q = (-2.0 * p.ln()).sqrt();
        (((((tail_num[0] * q + tail_num[1]) * q + tail_num[2]) * q + tail_num[3]) * q + tail_num[4]) * q + tail_num[5])
            / ((((tail_den[0] * q + tail_den[1]) * q + tail_den[2]) * q + tail_den[3]) * q + 1.0)
    } else if p <= p_high {
        let q = p - 0.5;
        let r = q * q;
        (((((center_num[0] * r + center_num[1]) * r + center_num[2]) * r + center_num[3]) * r + center_num[4]) * r + center_num[5]) * q
            / (((((center_den[0] * r + center_den[1]) * r + center_den[2]) * r + center_den[3]) * r + center_den[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((tail_num[0] * q + tail_num[1]) * q + tail_num[2]) * q + tail_num[3]) * q + tail_num[4]) * q + tail_num[5])
            / ((((tail_den[0] * q + tail_den[1]) * q + tail_den[2]) * q + tail_den[3]) * q + 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_counts_round_at_half_and_saturate_at_the_limits() {
        assert_eq!(rounded_sample_count(0.49), 0);
        assert_eq!(rounded_sample_count(0.5), 1);
        assert_eq!(rounded_sample_count(1.5), 2);
        assert_eq!(rounded_sample_count(-1.0), 0);
        assert_eq!(rounded_sample_count(f64::NAN), 0);
        assert_eq!(rounded_sample_count(f64::INFINITY), usize::MAX);
    }

    fn obs(variant: &str, scenario: &str, trial: usize, passed: bool) -> Observation {
        Observation {
            variant_id: variant.to_string(),
            scenario_id: scenario.to_string(),
            trial,
            passed,
            score: if passed { 1.0 } else { 0.0 },
            cost_usd: 0.001,
            latency_ms: 50,
        }
    }

    #[test]
    fn single_scenario_win_never_produces_narrow_ci_or_ship_winner() {
        let base = vec![obs("base", "expired_refund", 0, false)];
        let cand = vec![obs("cand", "expired_refund", 0, true)];
        let reading = source_reading(&base, &cand, str::to_string).unwrap();
        assert_eq!(reading.pair_delta, 1.0);
        assert_eq!(reading.counts.total, 1);
        assert_eq!((reading.wins, reading.losses, reading.ties), (1, 0, 0));
        assert_eq!(reading.interval(0.025), None, "one source must not carry any interval");
        assert_eq!(verdict_label(&reading, 0.05, false), "INSUFFICIENT");

        let v_base = VariantComparison {
            variant_id: "base".to_string(),
            variant_name: "Base".to_string(),
            is_baseline: true,
            completed: 1,
            planned: 1,
            pruned: false,
            prune_reason: None,
            pruned_episodes: 0,
            pass_rate: 0.0,
            mean_score: 0.0,
            paired_delta: None,
            ci_low: None,
            ci_high: None,
            wins: 0,
            losses: 0,
            ties: 0,
            distinct_scenarios: 1,
            ungraded: 0,
            verdict: "BASELINE".to_string(),
            total_cost_usd: 0.001,
            p50_latency_ms: 50,
            replay_metrics: None,
            unscorable: None,
            paired: None,
            trial_noise: None,
            metric_diffs: vec![],
            evidence: None,
            critical: None,
            pass_all_trials_rate: None,
            guards: None,
            observed: None,
        };
        let v_cand = VariantComparison {
            variant_id: "cand".to_string(),
            variant_name: "Guarded".to_string(),
            is_baseline: false,
            completed: 1,
            planned: 1,
            pruned: false,
            prune_reason: None,
            pruned_episodes: 0,
            pass_rate: 1.0,
            mean_score: 1.0,
            paired_delta: Some(1.0),
            ci_low: None,
            ci_high: None,
            wins: 1,
            losses: 0,
            ties: 0,
            distinct_scenarios: 1,
            ungraded: 0,
            verdict: "INSUFFICIENT".to_string(),
            total_cost_usd: 0.001,
            p50_latency_ms: 50,
            replay_metrics: None,
            unscorable: None,
            paired: None,
            trial_noise: None,
            metric_diffs: vec![],
            evidence: None,
            critical: None,
            pass_all_trials_rate: None,
            guards: None,
            observed: None,
        };
        let rec = select_next_step(&[v_base, v_cand]);
        assert_ne!(rec.action, "SHIP_WINNER");
        assert_eq!(rec.action, "REGRESSION_PASSED_NEED_MORE_SCENARIOS");
    }

    fn pass_pair(diff: i8) -> (bool, bool) {
        match diff {
            1 => (false, true),
            -1 => (true, false),
            _ => (true, true),
        }
    }

    fn paired(sources: &[Vec<i8>]) -> (Vec<Observation>, Vec<Observation>) {
        let mut arms = (Vec::new(), Vec::new());
        for (s, diffs) in sources.iter().enumerate() {
            for (t, diff) in diffs.iter().enumerate() {
                let (b, c) = pass_pair(*diff);
                arms.0.push(obs("base", &format!("s{s:05}"), t, b));
                arms.1.push(obs("cand", &format!("s{s:05}"), t, c));
            }
        }
        arms
    }

    fn read(sources: &[Vec<i8>]) -> SourceReading {
        let (base, cand) = paired(sources);
        source_reading(&base, &cand, str::to_string).unwrap()
    }

    fn groups(parts: &[(usize, &[i8])]) -> Vec<Vec<i8>> {
        parts.iter().flat_map(|(n, diffs)| vec![diffs.to_vec(); *n]).collect()
    }

    fn near(got: f64, want: f64) {
        assert!((got - want).abs() < 1e-9, "{got} != {want}");
    }

    fn hoeffding_half_width(n: usize, tail: f64) -> f64 {
        (2.0 * (2.0 / tail).ln() / n as f64).sqrt()
    }

    #[test]
    fn the_interval_matches_hand_computed_hoeffding_and_product_bounds() {
        let split = bounded_mean_interval(&[[1.0; 15], [-1.0; 15]].concat(), 0.025).unwrap();
        near(split.estimate, 0.0);
        near(split.low, -(2.0 * 80.0_f64.ln() / 30.0).sqrt());
        near(split.high, (2.0 * 80.0_f64.ln() / 30.0).sqrt());
        assert!((split.high - 0.5405).abs() < 1e-4, "{}", split.high);

        let gains = bounded_mean_interval(&[0.5; 12], 0.025).unwrap();
        near(gains.low, 0.0125_f64.powf(1.0 / 12.0) * 1.5 - 1.0);
        near(gains.high, 1.0 - 0.0125_f64.powf(1.0 / 12.0) * 0.5);
        assert!((gains.low - 0.0411).abs() < 1e-4 && (gains.high - 0.6530).abs() < 1e-4, "{gains:?}");

        let ties = bounded_mean_interval(&[0.0; 59], 0.05).unwrap();
        near(ties.low, -zero_event_bound(59, 0.025));
        near(ties.high, zero_event_bound(59, 0.025));
        assert!((ties.low + 0.0606).abs() < 1e-4, "{}", ties.low);

        let six = bounded_mean_interval(&[1.0; 6], 0.025).unwrap();
        let seven = bounded_mean_interval(&[1.0; 7], 0.025).unwrap();
        near(six.low, 0.8_f64.powf(1.0 / 6.0) - 1.0);
        near(seven.low, 1.6_f64.powf(1.0 / 7.0) - 1.0);
        assert!(six.low < 0.0 && seven.low > 0.0 && six.high == 1.0 && seven.high == 1.0, "{six:?} {seven:?}");

        let values = [0.75, -0.25, 0.0, 0.5, 1.0, 0.25, -0.5, 0.0, 0.5];
        let mirrored: Vec<f64> = values.iter().map(|v| -v).collect();
        let (a, b) = (bounded_mean_interval(&values, 0.05).unwrap(), bounded_mean_interval(&mirrored, 0.05).unwrap());
        near(a.low, -b.high);
        near(a.high, -b.low);
        near(a.estimate, -b.estimate);
    }

    #[test]
    fn rare_failures_few_sources_and_large_samples_stay_inside_the_bounds() {
        let rare = read(&groups(&[(12, &[-1]), (588, &[0])]));
        let interval = rare.interval(0.025).unwrap();
        near(interval.estimate, -0.02);
        near(interval.low, -0.02 - hoeffding_half_width(600, 0.025));
        near(interval.high, 1.0 - (0.0125_f64 * 4096.0).powf(1.0 / 600.0));
        assert!(interval.high < 0.0 && interval.low < -0.14, "{interval:?}");

        let mild = bounded_mean_interval(&[vec![-0.5], vec![0.0; 599]].concat(), 0.025).unwrap();
        near(mild.low, (0.0125_f64 * 0.5).powf(1.0 / 600.0) - 1.0);
        near(mild.high, 1.0 - (0.0125_f64 * 1.5).powf(1.0 / 600.0));
        assert!(mild.low > -0.0085 && mild.high < 0.0067, "{mild:?}");

        let two = bounded_mean_interval(&[1.0, 1.0], 0.025).unwrap();
        near(two.low, 0.05_f64.sqrt() - 1.0);
        assert_eq!(two.high, 1.0);
        assert_eq!(bounded_mean_interval(&[1.0], 0.025), None);
        assert_eq!(bounded_mean_interval(&[], 0.025), None);
        let vacuous = bounded_mean_interval(&[1.0, -1.0, 0.0], 0.025).unwrap();
        assert_eq!((vacuous.low, vacuous.high), (-1.0, 1.0));

        let large = read(&groups(&[(1_000, &[1]), (400, &[-1]), (18_600, &[0])]));
        let interval = large.interval(0.025).unwrap();
        near(interval.estimate, 0.03);
        near(interval.low, 0.03 - hoeffding_half_width(20_000, 0.025));
        near(interval.high, 0.03 + hoeffding_half_width(20_000, 0.025));
        assert_eq!(verdict_label(&large, 0.05, false), "BETTER");
    }

    #[test]
    fn the_interval_has_no_pair_count_cliff() {
        let width = |sources: usize, trials: usize| {
            let row: Vec<i8> = (0..trials).map(|t| i8::from(t % 10 >= 5 && t % 10 < 8)).collect();
            let reading = read(&vec![row; sources]);
            assert_eq!(reading.pairs(), sources * trials);
            near(reading.pair_delta, 0.3);
            let interval = reading.interval(0.025).unwrap();
            near(interval.low, 0.0125_f64.powf(1.0 / sources as f64) * 1.3 - 1.0);
            near(interval.high, 1.0 - 0.0125_f64.powf(1.0 / sources as f64) * 0.7);
            interval.high - interval.low
        };
        let widths: Vec<f64> = (45..=55).map(|sources| width(sources, 10)).collect();
        assert!(widths.windows(2).all(|w| w[1] < w[0] && w[0] - w[1] < 0.01), "{widths:?}");
        near(width(60, 10), width(60, 100));
        assert!((width(60, 10) - (0.3493 - 0.2084)).abs() < 1e-3);
    }

    #[test]
    fn repeating_trials_inside_a_source_never_adds_evidence() {
        let sources = groups(&[(1, &[1, 1]), (5, &[0, 0])]);
        let once = read(&sources);
        let mut repeated = sources.clone();
        repeated[0] = vec![1; 400];
        let many = read(&repeated);
        assert_eq!((once.means.clone(), once.counts), (many.means.clone(), many.counts));
        assert_eq!(once.interval(0.025), many.interval(0.025));
        assert!(many.pair_delta > 0.97 && (once.pair_delta - 1.0 / 6.0).abs() < 1e-12);
        assert_eq!((verdict_label(&once, 0.05, false), verdict_label(&many, 0.05, false)), ("NOT DETECTED", "NOT DETECTED"));

        let mixed = groups(&[(4, &[1, 0, -1]), (3, &[0, 0, 1]), (5, &[-1, 0, 0])]);
        let base = read(&mixed);
        for copies in [2, 7, 50] {
            let all: Vec<Vec<i8>> = mixed.iter().map(|row| row.repeat(copies)).collect();
            let some: Vec<Vec<i8>> = mixed.iter().enumerate().map(|(i, row)| row.repeat(if i % 2 == 0 { copies } else { 1 })).collect();
            for copy in [read(&all), read(&some)] {
                let (a, b) = (base.interval(0.025).unwrap(), copy.interval(0.025).unwrap());
                near(a.low, b.low);
                near(a.high, b.high);
                assert_eq!(base.counts, copy.counts);
                assert_eq!(verdict_label(&base, 0.05, false), verdict_label(&copy, 0.05, false));
            }
        }
    }

    #[test]
    fn unequal_sources_count_once_and_keep_the_pair_delta_separate() {
        let mut sources = vec![vec![1; 90]];
        sources.extend(vec![vec![-1]; 11]);
        let reading = read(&sources);
        near(reading.pair_delta, 79.0 / 101.0);
        near(reading.source_mean(), -10.0 / 12.0);
        let interval = reading.interval(0.025).unwrap();
        near(interval.estimate, -10.0 / 12.0);
        near(interval.high, -10.0 / 12.0 + hoeffding_half_width(12, 0.025));
        assert_eq!(interval.low, -1.0);
        assert_eq!(verdict_label(&reading, 0.05, false), "WORSE");
    }

    #[test]
    fn direction_labels_have_positive_and_negative_controls() {
        let label = |parts: &[(usize, &[i8])]| verdict_label(&read(&groups(parts)), 0.05, false);
        assert_eq!(label(&[(12, &[1, 0])]), "BETTER");
        assert_eq!(label(&[(12, &[-1, 0])]), "WORSE");
        assert_eq!(label(&[(12, &[0, 0])]), "NOT DETECTED");
        assert_eq!(label(&[(6, &[1, 1])]), "BETTER");
        assert_eq!(label(&[(6, &[-1, -1])]), "WORSE");
        assert_eq!(label(&[(5, &[1, 1]), (1, &[0, 0])]), "NOT DETECTED");
        assert_eq!(label(&[(6, &[1])]), "INSUFFICIENT");
        assert_eq!(label(&[(30, &[-1]), (5, &[1]), (565, &[0])]), "WORSE");
        assert_eq!(label(&[(30, &[1]), (5, &[-1]), (565, &[0])]), "BETTER");
        assert_eq!(label(&[(20, &[1]), (20, &[-1]), (560, &[0])]), "NOT DETECTED");
        assert_eq!(label(&[(12, &[-1]), (588, &[0])]), "WORSE");
        assert_eq!(label(&[(6, &[1, 0]), (6, &[-1, 0])]), "NOT DETECTED");
        assert_eq!(verdict_label(&read(&groups(&[(6, &[1, 1])])), 0.05 / 4.0, false), "NOT DETECTED");
    }

    fn compositions(n: usize, parts: usize) -> Vec<Vec<usize>> {
        if parts == 1 {
            return vec![vec![n]];
        }
        (0..=n).flat_map(|first| compositions(n - first, parts - 1).into_iter().map(move |rest| [vec![first], rest].concat())).collect()
    }

    fn multinomial(counts: &[usize], probabilities: &[f64]) -> f64 {
        let log_factorial = |k: usize| (1..=k).map(|i| (i as f64).ln()).sum::<f64>();
        let log_ways = log_factorial(counts.iter().sum()) - counts.iter().map(|k| log_factorial(*k)).sum::<f64>();
        counts.iter().zip(probabilities).fold(log_ways.exp(), |mass, (k, p)| mass * p.powi(*k as i32))
    }

    fn miss_rates(n: usize, support: &[f64], probabilities: &[f64], tail: f64) -> (f64, f64) {
        let truth: f64 = support.iter().zip(probabilities).map(|(v, p)| v * p).sum();
        let mut missed = (0.0, 0.0);
        for counts in compositions(n, support.len()) {
            let values: Vec<f64> = counts.iter().zip(support).flat_map(|(k, v)| vec![*v; *k]).collect();
            let interval = bounded_mean_interval(&values, tail).unwrap();
            let mass = multinomial(&counts, probabilities);
            if interval.low > truth + 1e-12 {
                missed.0 += mass;
            }
            if interval.high < truth - 1e-12 {
                missed.1 += mass;
            }
        }
        missed
    }

    #[test]
    fn exact_enumeration_keeps_each_side_within_its_error_rate() {
        let mut worst = 0.0_f64;
        for tail in [0.05, 0.025, 0.0125] {
            for n in [2, 3, 5, 8, 13, 24] {
                for losses in 0..=20 {
                    for wins in 0..=20 - losses {
                        let (lose, win) = (f64::from(losses) / 20.0, f64::from(wins) / 20.0);
                        let (low, high) = miss_rates(n, &[-1.0, 0.0, 1.0], &[lose, 1.0 - lose - win, win], tail);
                        assert!(low <= tail && high <= tail, "n={n} tail={tail} P(-1)={lose} P(+1)={win}: {low} {high}");
                        worst = worst.max(low).max(high);
                    }
                }
            }
            for n in [2, 4, 7] {
                for weights in compositions(5, 5) {
                    let probabilities: Vec<f64> = weights.iter().map(|w| *w as f64 / 5.0).collect();
                    let (low, high) = miss_rates(n, &[-1.0, -0.5, 0.0, 0.5, 1.0], &probabilities, tail);
                    assert!(low <= tail && high <= tail, "n={n} tail={tail} {probabilities:?}: {low} {high}");
                    worst = worst.max(low).max(high);
                }
            }
        }
        assert!(worst > 0.0, "the enumeration must reach cases where a bound can miss");
    }

    #[test]
    fn exact_enumeration_covers_sources_that_are_not_identically_distributed() {
        let support = [-1.0, 0.0, 1.0];
        let grid = [0.0, 0.25, 0.5, 0.75, 1.0];
        let kinds: Vec<[f64; 3]> =
            grid.iter().flat_map(|l| grid.iter().filter(move |w| *l + **w <= 1.0).map(move |w| [*l, 1.0 - l - w, *w])).collect();
        let n = 6;
        for odd in &kinds {
            for even in &kinds {
                let truth = (odd[2] - odd[0] + even[2] - even[0]) / 2.0;
                let mut missed = (0.0, 0.0);
                for outcome in 0..3_usize.pow(n) {
                    let picks: Vec<usize> = (0..n).map(|i| outcome / 3_usize.pow(i) % 3).collect();
                    let mass: f64 = picks.iter().enumerate().map(|(i, pick)| if i % 2 == 0 { even[*pick] } else { odd[*pick] }).product();
                    let values: Vec<f64> = picks.iter().map(|pick| support[*pick]).collect();
                    let interval = bounded_mean_interval(&values, 0.05).unwrap();
                    if interval.low > truth + 1e-12 {
                        missed.0 += mass;
                    }
                    if interval.high < truth - 1e-12 {
                        missed.1 += mass;
                    }
                }
                assert!(missed.0 <= 0.05 && missed.1 <= 0.05, "{odd:?} {even:?}: {missed:?}");
            }
        }
    }

    #[test]
    fn zero_event_bounds_and_small_sample_labels_match_tables() {
        let close = |got: f64, want: f64| assert!((got - want).abs() < 2e-3 * want.abs().max(1.0), "{got} != {want}");
        close(zero_event_bound(24, 0.05), 0.1173);
        close(zero_event_bound(59, 0.05), 0.0495);
        let mixed = read(&groups(&[(5, &[1]), (5, &[-1]), (2, &[0, 0, 0, 0, 0])]));
        assert_eq!((mixed.wins, mixed.losses, mixed.ties, mixed.counts.total), (5, 5, 10, 12));
        assert_eq!(verdict_label(&mixed, 0.05, false), "NOT DETECTED");
        let (gains, harms) = (read(&groups(&[(5, &[1])])), read(&groups(&[(5, &[-1])])));
        assert_eq!(verdict_label(&gains, 0.05, true), "NO REGRESSION");
        assert_eq!(verdict_label(&harms, 0.05, true), "REGRESSION FAIL");
        assert_eq!(verdict_label(&gains, 0.05, false), "INSUFFICIENT");
        assert_eq!(verdict_label(&harms, 0.05, false), "INSUFFICIENT");
    }

    #[test]
    fn exact_test_matches_binomial_tails_and_needs_ten_discordant_pairs() {
        let close = |got: Option<f64>, want: f64| assert!((got.unwrap() - want).abs() < 1e-12, "{got:?} != {want}");
        close(mcnemar_exact_p(0, 10), 2.0 / 1024.0);
        close(mcnemar_exact_p(10, 0), 2.0 / 1024.0);
        close(mcnemar_exact_p(2, 8), 2.0 * 56.0 / 1024.0);
        close(mcnemar_exact_p(3, 9), 2.0 * 299.0 / 4096.0);
        close(mcnemar_exact_p(5, 5), 1.0);
        let large = mcnemar_exact_p(500, 620).unwrap();
        assert!(large > 0.0 && large < 0.01, "{large}");
        for (b, c) in [(0, 0), (0, 9), (4, 5), (9, 0)] {
            assert_eq!(mcnemar_exact_p(b, c), None, "{b}+{c} discordant pairs must not get a p-value");
        }

        assert_eq!(paired_conclusion(0, 10, mcnemar_exact_p(0, 10), 0.05), PairedConclusion::CandidateBetter);
        assert_eq!(paired_conclusion(10, 0, mcnemar_exact_p(10, 0), 0.05), PairedConclusion::BaselineBetter);
        assert_eq!(paired_conclusion(2, 8, mcnemar_exact_p(2, 8), 0.05), PairedConclusion::NoDifference);
        assert_eq!(paired_conclusion(0, 9, mcnemar_exact_p(0, 9), 0.05), PairedConclusion::NoConclusion);
    }

    #[test]
    fn trial_noise_reports_rate_per_trial_spread_and_scenario_stability() {
        let outcomes = [("a", [true, true, true]), ("b", [true, false, true]), ("c", [false, false, false]), ("d", [true, true, false])];
        let observations: Vec<Observation> =
            outcomes.iter().flat_map(|(s, trials)| trials.iter().enumerate().map(|(t, p)| obs("v", s, t, *p))).collect();
        let noise = trial_noise(&observations).unwrap();
        assert_eq!(noise.rate_per_trial, vec![0.75, 0.5, 0.5]);
        assert_eq!(noise.spread_points, 25.0);
        assert_eq!(noise.scenarios, 4);
        assert_eq!(noise.flipped_share, 0.5);
        assert_eq!(noise.all_trials_share, 0.25);

        let partial: Vec<_> = observations.iter().filter(|o| o.scenario_id != "a" || o.trial != 2).cloned().collect();
        let partial = trial_noise(&partial).unwrap();
        assert_eq!(partial.scenarios, 3);
        assert_eq!(partial.all_trials_share, 0.0);
        let one_trial: Vec<Observation> = observations.into_iter().filter(|o| o.trial == 0).collect();
        assert_eq!(trial_noise(&one_trial), None);
    }

    #[test]
    fn fewer_independent_sources_widen_the_interval_and_are_counted() {
        let mut base = Vec::new();
        let mut cand = Vec::new();
        for s in 0..12 {
            for t in 0..2 {
                let scenario = format!("s{s}");
                let (b, c) = pass_pair([1, 0, -1][s % 3]);
                base.push(obs("base", &scenario, t, b));
                cand.push(obs("cand", &scenario, t, c));
            }
        }
        let by_three = |s: &str| format!("c{}", s.trim_start_matches('s').parse::<usize>().unwrap() % 3);
        let scenarios = source_reading(&base, &cand, str::to_string).unwrap();
        let clusters = source_reading(&base, &cand, by_three).unwrap();
        assert_eq!((scenarios.counts.total, clusters.counts.total), (12, 3));
        assert_eq!(clusters.pair_delta, scenarios.pair_delta);
        let (by_scenario, by_cluster) = (scenarios.interval(0.025).unwrap(), clusters.interval(0.025).unwrap());
        near(by_scenario.high, hoeffding_half_width(12, 0.025));
        assert_eq!((by_cluster.low, by_cluster.high), (-1.0, 1.0));
        assert!(by_cluster.high - by_cluster.low > by_scenario.high - by_scenario.low);

        let test = paired_test(&base, &cand, 0.05, by_three).unwrap();
        assert_eq!((test.both_pass, test.both_fail, test.clusters), (8, 0, 3));
        assert_eq!(test.conclusion, PairedConclusion::NoConclusion);
        assert_eq!((test.cluster_ci_low, test.cluster_ci_high), (Some(-1.0), Some(1.0)));
        let one = paired_test(&base, &cand, 0.05, |_| "all".into()).unwrap();
        assert_eq!((one.clusters, one.cluster_ci_low, one.cluster_ci_high), (1, None, None));
    }

    #[test]
    fn metric_difference_pairs_scenario_means() {
        let base = [("s1", 2.0), ("s1", 4.0), ("s2", 1.0), ("s3", 5.0), ("s4", 0.0)];
        let cand = [("s1", 5.0), ("s2", 1.0), ("s3", 2.0), ("s4", 1.0), ("s5", 9.0)];
        let d = paired_metric_diff("tool_calls", &base, &cand, ToString::to_string).unwrap();
        assert_eq!(d.pairs, 4);
        assert_eq!(d.mean_diff, 0.0);
        assert_eq!(d.median_diff, 0.5);
        assert_eq!((d.up, d.same, d.down), (2, 1, 1));
        assert_eq!(paired_metric_diff("tool_calls", &base, &[("s9", 1.0)], ToString::to_string), None);
    }

    #[test]
    fn metric_difference_interval_resamples_clusters() {
        // Every scenario moved by +1 or +3; per scenario the interval spans both, one cluster gives none.
        let base: Vec<(String, f64)> = (0..20).map(|i| (format!("s{i}"), 0.0)).collect();
        let cand: Vec<(String, f64)> = (0..20).map(|i| (format!("s{i}"), if i < 10 { 1.0 } else { 3.0 })).collect();
        let base: Vec<(&str, f64)> = base.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        let cand: Vec<(&str, f64)> = cand.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        let d = paired_metric_diff("tool_calls", &base, &cand, ToString::to_string).unwrap();
        let (lo, hi) = (d.ci_low.unwrap(), d.ci_high.unwrap());
        assert!(lo > 1.0 && lo < 2.0 && hi > 2.0 && hi < 3.0, "{lo} {hi}");
        // Two clusters split on the size of the move: the interval reaches both ends.
        let two =
            paired_metric_diff("tool_calls", &base, &cand, |s| if s[1..].parse::<usize>().unwrap() < 10 { "a".into() } else { "b".into() })
                .unwrap();
        assert_eq!((two.ci_low, two.ci_high), (Some(1.0), Some(3.0)));
        let one = paired_metric_diff("tool_calls", &base, &cand, |_| "all".into()).unwrap();
        assert_eq!((one.ci_low, one.ci_high), (None, None));
    }

    #[test]
    fn ten_trials_of_one_scenario_are_one_cluster_and_no_conclusion() {
        let base: Vec<Observation> = (0..10).map(|t| obs("base", "s1", t, false)).collect();
        let cand: Vec<Observation> = (0..10).map(|t| obs("cand", "s1", t, true)).collect();
        let test = paired_test(&base, &cand, 0.05, ToString::to_string).unwrap();
        assert_eq!((test.baseline_only_clusters, test.candidate_only_clusters), (0, 1));
        assert_eq!(test.mcnemar_p, None);
        assert_eq!(test.conclusion, PairedConclusion::NoConclusion);
    }

    #[test]
    fn a_cluster_counts_once_by_its_majority_and_a_tie_does_not_count() {
        let pairs = [
            // c1: candidate passed 2 of 3 trials, baseline 0 of 3.
            ("c1", false, true),
            ("c1", false, true),
            ("c1", false, false),
            // c2: baseline even split, so no outcome for that arm.
            ("c2", true, false),
            ("c2", false, false),
            // c3: baseline passed most, candidate failed most.
            ("c3", true, false),
        ];
        assert_eq!(discordant_clusters(pairs.iter().map(|(c, b, a)| (c.to_string(), *b, *a))), (1, 1));
        let ten: Vec<(String, bool, bool)> = (0..10).map(|i| (format!("c{i}"), false, true)).collect();
        let (b, c) = discordant_clusters(ten);
        assert_eq!(paired_conclusion(b, c, mcnemar_exact_p(b, c), 0.05), PairedConclusion::CandidateBetter);
    }

    fn pruning_observation(scenario: &str, trial: usize, baseline_passed: bool, candidate_passed: bool) -> (Observation, Observation) {
        let observation = |variant_id: &str, passed| Observation {
            variant_id: variant_id.into(),
            scenario_id: scenario.into(),
            trial,
            passed,
            score: f64::from(passed),
            cost_usd: 0.0,
            latency_ms: 0,
        };
        (observation("base", baseline_passed), observation("candidate", candidate_passed))
    }

    #[test]
    fn pruning_never_falls_back_to_correlated_pairs_from_few_sources() {
        let mut baseline = Vec::new();
        let mut candidate = Vec::new();
        for trial in 0..200 {
            let (base, cand) = pruning_observation("only-source", trial, true, false);
            baseline.push(base);
            candidate.push(cand);
        }
        assert_eq!(should_prune_candidate_clustered(&baseline, &candidate, 6, 1, 1, |s| s.to_string()), None);

        assert_eq!(should_prune_candidate(&baseline, &candidate, 8), None);
        let (base, cand) = pruning_observation("only-source", 0, true, true);
        assert_eq!(
            should_prune_candidate_clustered(&[base], &[cand], 6, 1, 1, |s| s.to_string()),
            None,
            "identical null outcomes cannot support elimination"
        );
    }

    #[test]
    fn pruning_adjusts_for_candidates_and_planned_looks_and_tolerates_ties() {
        let check = |n, losses, candidates, looks| {
            let (b, c): (Vec<_>, Vec<_>) = (0..n).map(|i| pruning_observation(&format!("s{i}"), 0, true, i >= losses)).unzip();
            assert!(should_prune_candidate_clustered(&b, &c, 6, n, candidates, |_| "same-source".into()).is_none());
            should_prune_candidate_clustered_with_looks(&b, &c, 6, n, candidates, looks, str::to_string)
        };
        assert!(check(8, 8, 1, 1).is_some());
        assert!(check(8, 8, 1, 2).is_none());
        assert!(check(8, 8, 2, 1).is_none());
        assert!(check(10, 10, 1, 2).is_some());
        assert!(check(20, 16, 1, 2).is_some());
    }

    #[test]
    fn pruning_is_rare_in_a_seeded_correlated_null() {
        let mut rng = StdRng::seed_from_u64(0x5EA2_C4ED);
        for (n, looks, candidates) in [(8, 1, 1), (12, 5, 1), (24, 5, 3)] {
            let mut stopped = 0;
            for _ in 0..2000 {
                let directions: Vec<bool> = (0..n).map(|_| rng.random()).collect();
                let (mut b, mut c) = (Vec::new(), Vec::new());
                for trial in 0..looks {
                    for (i, &wins) in directions.iter().enumerate() {
                        let tie = rng.random::<f64>() < 0.1;
                        let (base, cand) = pruning_observation(&format!("s{i}"), trial, tie || !wins, tie || wins);
                        b.push(base);
                        c.push(cand);
                    }
                    if should_prune_candidate_clustered_with_looks(&b, &c, 6, n, candidates, looks, str::to_string).is_some() {
                        stopped += 1;
                        break;
                    }
                }
            }
            assert!(stopped * candidates <= 100, "{n} sources over {looks} looks: {stopped} cuts");
        }
    }

    #[test]
    fn pruning_uses_one_conservative_cluster_mean_per_source() {
        let clustered = |trials: usize| {
            let mut baseline = Vec::new();
            let mut candidate = Vec::new();
            for source in 0..8 {
                for trial in 0..trials {
                    let (base, cand) = pruning_observation(&format!("source-{source}"), trial, true, false);
                    baseline.push(base);
                    candidate.push(cand);
                }
            }
            should_prune_candidate_clustered(&baseline, &candidate, 6, 8, 1, |s| s.to_string())
        };
        let once = clustered(1).expect("eight unanimously negative sources can feed exploratory elimination");
        assert!(once.contains("search-only") && !once.contains("always-valid"), "{once}");
        assert_eq!(clustered(200), Some(once), "correlated retries must not inflate the pruning statistic");

        let mut baseline = Vec::new();
        let mut candidate = Vec::new();
        for source in 0..6 {
            let improves = source % 2 == 0;
            let (base, cand) = pruning_observation(&format!("source-{source}"), 0, !improves, improves);
            baseline.push(base);
            candidate.push(cand);
        }
        assert_eq!(
            should_prune_candidate_clustered(&baseline, &candidate, 6, 6, 1, |s| s.to_string()),
            None,
            "a large loss in one source must not outweigh improvements in others"
        );
    }

    #[test]
    fn trial_noise_warning_fires_when_the_change_is_inside_the_spread() {
        let row = |name: &str, baseline: bool, delta: Option<f64>, spread: f64| -> VariantComparison {
            serde_json::from_value(serde_json::json!({
                "variant_id": name, "variant_name": name, "is_baseline": baseline, "completed": 1, "planned": 1,
                "pruned": false, "prune_reason": null, "pass_rate": 0.0, "mean_score": 0.0, "paired_delta": delta,
                "ci_low": null, "ci_high": null, "wins": 0, "losses": 0, "ties": 0, "verdict": "INSUFFICIENT",
                "total_cost_usd": 0.0, "p50_latency_ms": 0,
                "trial_noise": {"rate_per_trial": [0.5, 0.6], "spread_points": spread, "scenarios": 4, "flipped_share": 0.5, "all_trials_share": 0.25}
            }))
            .unwrap()
        };
        let run = [row("Control", true, None, 12.0), row("Small", false, Some(0.05), 4.0), row("Large", false, Some(-0.15), 4.0)];
        let warnings = trial_noise_warnings(&run, None);
        assert_eq!(warnings, ["Small differs from Control by +5.0 points, less than the 12.0-point spread between repeat trials."]);
        let in_set = trial_noise_warnings(&run, Some("refunds"));
        assert!(in_set[0].starts_with("In set \"refunds\", Small"), "{}", in_set[0]);
    }

    #[test]
    fn unscorable_share_warning_fires_only_above_ten_points() {
        let row = |name: &str, share: f64| -> VariantComparison {
            serde_json::from_value(serde_json::json!({
                "variant_id": name, "variant_name": name, "is_baseline": false, "completed": 1, "planned": 1,
                "pruned": false, "prune_reason": null, "pass_rate": 0.0, "mean_score": 0.0, "paired_delta": null,
                "ci_low": null, "ci_high": null, "wins": 0, "losses": 0, "ties": 0, "verdict": "INSUFFICIENT",
                "total_cost_usd": 0.0, "p50_latency_ms": 0,
                "unscorable": {"ungraded": 0, "scoring_failed": 0, "not_comparable": 0, "errored": 0, "share": share}
            }))
            .unwrap()
        };
        assert_eq!(unscorable_share_warnings(&[row("Control", 0.20), row("Candidate", 0.10)]), Vec::<String>::new());
        let warnings = unscorable_share_warnings(&[row("Control", 0.21), row("Candidate", 0.10)]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("Control left 21.0%") && warnings[0].contains("Candidate left 10.0%"), "{}", warnings[0]);
    }

    #[test]
    fn binomial_lower_tail_matches_hand_computed_tables() {
        let close = |got: f64, want: f64| assert!((got - want).abs() < 1e-12 * want.max(1e-300) + 1e-15, "{got} != {want}");
        close(binomial_lower_tail(59, 0.05, 0), 0.95_f64.powi(59));
        close(binomial_lower_tail(8, 0.35, 1), 0.65_f64.powi(8) + 8.0 * 0.35 * 0.65_f64.powi(7));
        close(binomial_lower_tail(10, 0.5, 1), 11.0 / 1024.0);
        close(binomial_lower_tail(6, 0.5, 0), 1.0 / 64.0);
        close(binomial_lower_tail(0, 0.5, 0), 1.0);
        assert_eq!(binomial_lower_tail(5, 0.2, 5), 1.0);
        assert_eq!(binomial_lower_tail(5, 0.2, 9), 1.0);
        let large = binomial_lower_tail(20_000, 0.05, 900);
        assert!(large > 0.0 && large < 1e-3, "{large}");
        assert!((0..40).all(|k| binomial_lower_tail(600, 0.05, k) <= binomial_lower_tail(600, 0.05, k + 1)));
        assert_eq!(binomial_tail_limit(600, 0.05, 0.05), Some(20));
        assert_eq!((binomial_tail_limit(59, 0.05, 0.05), binomial_tail_limit(58, 0.05, 0.05)), (Some(0), None));
        assert_eq!(binomial_tail_limit(0, 0.05, 0.05), None);
    }

    #[test]
    fn a_favourable_interval_or_direction_label_alone_never_recommends_shipping() {
        let row = |baseline: bool, verdict: &str, evidence: serde_json::Value| -> VariantComparison {
            serde_json::from_value(serde_json::json!({
                "variant_id": if baseline { "base" } else { "cand" }, "variant_name": if baseline { "Base" } else { "Cand" },
                "is_baseline": baseline, "completed": 48, "planned": 48, "pruned": false, "prune_reason": null,
                "pass_rate": if baseline { 0.5 } else { 0.9 }, "mean_score": 0.0,
                "paired_delta": if baseline { serde_json::Value::Null } else { serde_json::json!(0.4) },
                "ci_low": if baseline { serde_json::Value::Null } else { serde_json::json!(0.2) },
                "ci_high": if baseline { serde_json::Value::Null } else { serde_json::json!(0.6) },
                "wins": if baseline { 0 } else { 19 }, "losses": 0, "ties": if baseline { 0 } else { 29 },
                "distinct_scenarios": 24, "verdict": verdict, "total_cost_usd": 0.0, "p50_latency_ms": 0, "evidence": evidence
            }))
            .unwrap()
        };
        let evidence = |outcome: &str| {
            serde_json::json!({
                "outcome": outcome, "difference": 0.4, "bound_low": 0.2, "bound_high": 0.6, "clusters": 12, "trials_per_cluster": 4.0,
                "var_between": 0.0, "var_within": 0.0, "detectable_difference": 0.2, "trial_floor": 0.1
            })
        };
        let leaning = [row(true, "BASELINE", serde_json::Value::Null), row(false, "BETTER", evidence("insufficient_evidence"))];
        assert_ne!(select_next_step(&leaning).action, "SHIP_WINNER");
        let met = [row(true, "BASELINE", serde_json::Value::Null), row(false, "NOT DETECTED", evidence("decision_met"))];
        assert!(!matches!(select_next_step(&met).action.as_str(), "SHIP_WINNER" | "DECISION_MET"));
        let mut current = evidence("decision_met");
        current["release"] = serde_json::json!({"status":"approved", "requested":true, "supported":true, "rule":"sign_test", "error_rate":0.025, "approve_p":0.01, "block_p":1.0, "reason":"exact sign test"});
        let step = select_next_step(&[row(true, "BASELINE", serde_json::Value::Null), row(false, "NOT DETECTED", current)]);
        assert_eq!((step.action.as_str(), step.target_variant.as_deref()), ("SHIP_WINNER", Some("cand")));
        assert!(step.rationale.contains("exact"), "{}", step.rationale);
    }
}
