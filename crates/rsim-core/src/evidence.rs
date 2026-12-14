use crate::grader::AssertionOutcome;
use crate::is_default as is_false;
use crate::stats::{
    MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT, MIN_PAIRED_OBSERVATIONS_FOR_VERDICT, MIN_SOURCES_FOR_INTERVAL, Observation, SourceReading,
    binomial_lower_tail, binomial_tail_limit, effective_cluster_count, matched_diffs, normal_quantile, paired_cluster_diffs, round4,
    zero_event_bound,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

/// Family-wise error rate of a decision, split evenly across the candidates of a run.
pub const DECISION_ALPHA: f64 = 0.05;
/// Chance that a planned run settles the decision when the assumed difference is the true one.
pub const PLAN_POWER: f64 = 0.80;
/// Share of scenarios assumed to change outcome between arms when a run has too little data to measure it.
pub const ASSUMED_CHANGED_SHARE: f64 = 0.20;
/// A plan asking for more trials per scenario than this recommends scenarios instead.
const MAX_PLANNED_TRIALS: usize = 50;
/// A distance to the threshold smaller than this (half a point) has no useful plan.
const MIN_PLANNED_GAP: f64 = 0.005;

/// The `[decision]` table of a spec.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(try_from = "RawDecisionSpec")]
pub struct DecisionSpec {
    /// Largest pass-rate loss the candidate may have, as a fraction (`0.05` is five points).
    /// Unset, the candidate must beat the baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin: Option<f64>,
    /// Trials to run before planning the rest: later trials run only as far as the decision needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pilot_trials: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDecisionSpec {
    #[serde(default)]
    margin: Option<f64>,
    #[serde(default)]
    pilot_trials: Option<usize>,
}

impl TryFrom<RawDecisionSpec> for DecisionSpec {
    type Error = String;

    fn try_from(raw: RawDecisionSpec) -> Result<Self, Self::Error> {
        if let Some(m) = raw.margin {
            check_margin(m)?;
        }
        match raw.pilot_trials {
            Some(p) if p < 2 => return Err("decision.pilot_trials must be at least 2".into()),
            Some(_) if raw.margin.is_none() => return Err("decision.pilot_trials needs decision.margin".into()),
            _ => {}
        }
        Ok(Self { margin: raw.margin, pilot_trials: raw.pilot_trials })
    }
}

/// A margin is a fraction of the pass rate strictly between 0 and 1.
pub fn check_margin(margin: f64) -> Result<(), String> {
    if margin.is_finite() && margin > 0.0 && margin < 1.0 {
        Ok(())
    } else {
        Err(format!("margin must be a fraction between 0 and 1 (0.05 is five points), got {margin}"))
    }
}

/// What a candidate has to show, and the error rate allowed for it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Contract {
    pub margin: Option<f64>,
    pub alpha: f64,
}

impl Contract {
    /// The contract of one of `candidates` compared with the same baseline.
    #[must_use]
    pub fn new(margin: Option<f64>, candidates: usize) -> Self {
        Self { margin, alpha: crate::stats::mean_from_total(DECISION_ALPHA, candidates.max(1)) }
    }

    /// A pilot can choose the final sample size only when it precedes the planned last trial.
    pub(crate) fn for_run(decision: Option<DecisionSpec>, variants: usize, trials: Option<usize>) -> Self {
        let contract = Self::new(decision.and_then(|d| d.margin), variants.saturating_sub(1));
        if decision.and_then(|d| d.pilot_trials).is_some_and(|pilot| trials.is_none_or(|n| pilot < n)) {
            contract.with_adaptive_pilot()
        } else {
            contract
        }
    }

    #[must_use]
    pub fn with_adaptive_pilot(self) -> Self {
        Self { alpha: self.alpha * 0.5, ..self }
    }

    /// Error rate of each bound: a margin is one-sided, beating the baseline is two-sided.
    fn tail(self) -> f64 {
        if self.margin.is_some() { self.alpha } else { self.alpha / 2.0 }
    }

    /// The difference the low bound must clear.
    fn threshold(self) -> f64 {
        -self.margin.unwrap_or(0.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    DecisionMet,
    Regression,
    InsufficientEvidence,
}

impl Outcome {
    #[must_use]
    pub fn words(self) -> &'static str {
        match self {
            Outcome::DecisionMet => "decision met",
            Outcome::Regression => "regression",
            Outcome::InsufficientEvidence => "insufficient evidence",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlanAction {
    AddScenarios,
    AddTrials,
}

/// The cheapest design expected to settle an undecided comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub action: PlanAction,
    /// Independent scenarios and trials of each in the planned run.
    pub scenarios: usize,
    pub trials: usize,
    /// Episodes the plan adds to this run, both arms counted.
    pub extra_episodes: usize,
    /// Cost of those episodes at this run's price per episode; `None` when the run was not priced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// The true difference the plan assumes.
    pub assumed_difference: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SourceCounts {
    pub total: usize,
    pub any_loss: usize,
    pub all_wins: usize,
    pub any_win: usize,
    pub all_losses: usize,
}

impl SourceCounts {
    pub(crate) fn of(clusters: &[Vec<f64>]) -> Self {
        let count = |pick: fn(&[f64]) -> bool| clusters.iter().filter(|c| pick(c)).count();
        Self {
            total: clusters.len(),
            any_loss: count(|c| c.contains(&-1.0)),
            all_wins: count(|c| c.iter().all(|d| *d == 1.0)),
            any_win: count(|c| c.contains(&1.0)),
            all_losses: count(|c| c.iter().all(|d| *d == -1.0)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Observed {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_pairs: Option<usize>,
    pub comparable_pairs: usize,
    pub wins: usize,
    pub losses: usize,
    pub ties: usize,
    pub scenarios: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<SourceCounts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_mean: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_pairs: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_pairs: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_pairs: Option<crate::scope::ScopeCounts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<MissingPairs>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ArmGaps {
    pub unscored: usize,
    pub absent: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WorstCase {
    pub total: usize,
    pub any_loss: usize,
    pub all_wins: usize,
    pub unobserved: usize,
    #[serde(default)]
    pub min_effective_sources: f64,
    pub approve_p: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct MissingPairs {
    pub candidate_only: usize,
    pub baseline_only: usize,
    pub both: usize,
    pub unlocated: usize,
    pub baseline: ArmGaps,
    pub candidate: ArmGaps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_case: Option<WorstCase>,
}

impl MissingPairs {
    #[must_use]
    pub fn pairs(&self) -> usize {
        self.candidate_only + self.baseline_only + self.both + self.unlocated
    }
}

pub(crate) type Slot<'a> = (&'a str, usize);

pub(crate) struct Schedule<'a> {
    pub scheduled: Option<usize>,
    pub slots: &'a HashSet<Slot<'a>>,
    pub baseline_finished: &'a HashSet<Slot<'a>>,
    pub candidate_finished: &'a HashSet<Slot<'a>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum IntervalMethod {
    #[serde(rename = "source-mean-bound/v1")]
    SourceMeanBound,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ConfidenceInterval {
    pub low: f64,
    pub high: f64,
    pub nominal_confidence: f64,
    #[serde(default)]
    pub method: IntervalMethod,
}

impl ConfidenceInterval {
    #[must_use]
    pub fn bound_confidence(&self) -> f64 {
        f64::midpoint(1.0, self.nominal_confidence)
    }
}

fn current_interval<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<ConfidenceInterval>, D::Error> {
    Ok(Option::<ConfidenceInterval>::deserialize(deserializer)?.filter(|i| i.method == IntervalMethod::SourceMeanBound))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseStatus {
    Approved,
    Blocked,
    #[default]
    Abstained,
    NotRequested,
}

impl ReleaseStatus {
    pub fn words(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Blocked => "blocked",
            Self::Abstained => "abstained",
            Self::NotRequested => "not requested",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseRule {
    #[default]
    SignTest,
    HarmIncidence,
    MeanLossProduct,
}

pub const RELEASE_METHOD: &str = "source-rule/v1";

pub const RELEASE_ASSUMPTIONS: [&str; 5] = [
    "Precommit the fixed-horizon design, candidate family and margin. Sources (clusters) are independent, identically distributed draws; reuse must not select outcomes.",
    "Every source counts once, whatever its number of scenarios or trials; a source is harmed if the baseline alone passed any of its pairs and improved only if the candidate alone passed all of them.",
    "A margin concerns equal-source mean loss. Only the binomial branch also tests harm incidence; the product bound does not.",
    "A scheduled pair without a comparable result is taken as a loss unless the baseline failed or the candidate passed it, and approval must hold even if only some results are restored: no share of missing results is assumed harmless. Without a known schedule nothing is approved. A regression is read on comparable pairs only.",
    "Critical failures, run errors and budget stops veto approval. The confidence interval neither approves nor vetoes.",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Release {
    #[serde(default)]
    pub requested: bool,
    #[serde(default)]
    pub supported: bool,
    pub status: ReleaseStatus,
    pub rule: ReleaseRule,
    pub error_rate: f64,
    pub approve_p: f64,
    pub block_p: f64,
    pub reason: String,
}

impl Release {
    pub fn approved(&self) -> bool {
        self.requested && self.supported && self.status == ReleaseStatus::Approved
    }
}

impl Default for Release {
    fn default() -> Self {
        Self {
            requested: false,
            supported: false,
            status: ReleaseStatus::Abstained,
            rule: ReleaseRule::default(),
            error_rate: 0.0,
            approve_p: 1.0,
            block_p: 1.0,
            reason: "This comparison was saved without a release reading. Compare the saved runs again to apply the rule.".into(),
        }
    }
}

/// A candidate's result against its decision, and what the run's data can resolve.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin: Option<f64>,
    /// Paired pass-rate difference, candidate minus baseline, with the bounds the decision was read from.
    pub difference: f64,
    pub bound_low: f64,
    pub bound_high: f64,
    /// Independent scenarios (clusters) and the mean number of paired trials of each.
    pub clusters: usize,
    /// Kish's effective cluster count when cluster sizes are imbalanced (`None` when balanced).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_clusters: Option<f64>,
    pub trials_per_cluster: f64,
    #[serde(default)]
    pub matched_scenarios: usize,
    /// Variance of the paired difference between scenarios, and between trials of one scenario.
    pub var_between: f64,
    pub var_within: f64,
    /// Half-width of the bounds: a true difference smaller than this is not resolved by this run.
    pub detectable_difference: f64,
    /// The half-width no number of trials can beat at this scenario count.
    pub trial_floor: f64,
    /// True when `DecisionMet` was downgraded to `InsufficientEvidence` because differential or incomplete
    /// missingness could flip the verdict under worst-case imputation.
    #[serde(default, skip_serializing_if = "is_false")]
    pub missingness_downgraded: bool,
    #[serde(skip)]
    pub(crate) incomplete_scope_downgraded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Observed>,
    #[serde(default, deserialize_with = "current_interval", skip_serializing_if = "Option::is_none")]
    pub interval: Option<ConfidenceInterval>,
    #[serde(default)]
    pub release: Release,
}

impl Evidence {
    pub fn record_reuse(&mut self, fresh: usize, reused: usize) {
        if let Some(observed) = &mut self.observed {
            observed.fresh_pairs = Some(fresh);
            observed.reused_pairs = Some(reused);
        }
    }

    #[must_use]
    pub fn direction_confidence(&self) -> Option<f64> {
        self.interval.map(|i| if self.margin.is_some() { i.bound_confidence() } else { i.nominal_confidence })
    }

    pub(crate) fn withdraw_interval(&mut self) {
        self.interval = None;
        if self.release.reason.ends_with(INTERVAL_CLEARS) {
            self.release.reason.truncate(self.release.reason.len() - INTERVAL_CLEARS.len());
        }
        (self.bound_low, self.bound_high, self.detectable_difference, self.trial_floor) = (-1.0, 1.0, 1.0, 1.0);
    }

    pub(crate) fn without_sources(&mut self) {
        if let Some(observed) = &mut self.observed {
            observed.sources = None;
            observed.source_mean = None;
            if let Some(missing) = &mut observed.missing {
                missing.worst_case = None;
            }
        }
        self.withdraw_interval();
        self.plan = None;
        if self.outcome == Outcome::DecisionMet {
            self.outcome = Outcome::InsufficientEvidence;
        }
        self.release = Release {
            requested: true,
            status: if self.outcome == Outcome::Regression { ReleaseStatus::Blocked } else { ReleaseStatus::Abstained },
            reason: if self.outcome == Outcome::Regression {
                "The observed regression blocks release. Independent sources unknown; compare saved runs with cluster metadata on both arms."
            } else {
                "Independent sources unknown. Compare saved runs with cluster metadata on both arms."
            }
            .into(),
            ..Release::default()
        };
    }

    pub fn record_scope(&mut self, pairs: crate::scope::ScopeCounts) {
        if let Some(observed) = &mut self.observed {
            observed.scope_pairs = Some(pairs);
        }
    }

    #[must_use]
    pub fn conditional_scope(&self) -> Option<String> {
        self.observed.as_ref()?.scope_pairs?.release_veto()
    }

    pub fn step_agreement_only(&mut self) {
        self.release.supported = false;
        if self.release.status == ReleaseStatus::Approved {
            self.release.status = ReleaseStatus::Abstained;
        }
        self.release.reason = format!("{}. {}", crate::scope::STEP_AGREEMENT_RELEASE, self.release.reason);
    }

    fn read_missing(&mut self, contract: Contract) {
        let Some(observed) = &self.observed else { return };
        let Some(scheduled) = observed.scheduled_pairs else {
            self.release.supported = false;
            self.withhold("the schedule is unknown, so missing results cannot be bounded");
            return;
        };
        let Some((missing, worst)) = observed.missing.and_then(|m| Some((m.pairs(), m.worst_case?))) else { return };
        if self.outcome != Outcome::DecisionMet {
            return;
        }
        let gaps =
            format!("{missing} of {scheduled} scheduled pairs {} missing a comparable result", if missing == 1 { "is" } else { "are" });
        if !crate::stats::has_enough_clusters(worst.min_effective_sources, MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT) {
            self.release.supported = false;
            self.withhold(&format!("{gaps}; the lower bound across partial restorations is {:.2} effective sources (need {MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT} after rounding)", worst.min_effective_sources));
            self.missingness_downgraded = true;
            return;
        }
        let p = p_words(worst.approve_p);
        if worst.approve_p <= contract.tail() {
            let _ = write!(self.release.reason, " {gaps}; the rule is still met even for partial restorations (bound: {p}).");
            return;
        }
        self.withhold(&format!(
            "{gaps}; up to {} of {} could be harmed with only {} improved on every pair (bound across partial restorations: {p})",
            worst.any_loss,
            plural(worst.total, "source"),
            worst.all_wins
        ));
        self.missingness_downgraded = true;
    }

    pub fn withhold(&mut self, why: &str) {
        if self.outcome != Outcome::DecisionMet {
            return;
        }
        self.outcome = Outcome::InsufficientEvidence;
        if self.release.status == ReleaseStatus::Approved {
            self.release.status = ReleaseStatus::Abstained;
        }
        self.release.reason = format!("Withheld: {why}. {}", self.release.reason);
    }

    pub fn demote_to_breakdown(&mut self) {
        self.release.requested = false;
        if self.release.status != ReleaseStatus::NotRequested {
            self.release.status = ReleaseStatus::NotRequested;
            self.release.reason =
                format!("A breakdown of the run: the release decision is read on the whole run only. {}", self.release.reason);
        }
    }

    pub fn block_on_critical(&mut self, critical: &CriticalChecks) {
        if critical.failed == 0 {
            return;
        }
        self.release.status = ReleaseStatus::Blocked;
        self.release.reason = format!(
            "A critical check failed in {} of {}, which blocks the candidate whatever the comparison shows.",
            critical.failed,
            plural(critical.episodes, "episode")
        );
    }
}

pub(crate) fn sign_tail(successes: usize, failures: usize) -> f64 {
    binomial_lower_tail(successes + failures, 0.5, failures)
}

fn approval_test(n: usize, contract: Contract) -> ReleaseRule {
    match contract.margin {
        None => ReleaseRule::SignTest,
        Some(m) if binomial_lower_tail(n, m, 0) <= contract.tail() => ReleaseRule::HarmIncidence,
        Some(_) => ReleaseRule::MeanLossProduct,
    }
}

fn approval_p(s: SourceCounts, contract: Contract) -> f64 {
    match (approval_test(s.total, contract), contract.margin) {
        (_, None) => sign_tail(s.all_wins, s.any_loss),
        (ReleaseRule::HarmIncidence, Some(m)) => binomial_lower_tail(s.total, m, s.any_loss),
        (_, Some(m)) if s.any_loss == 0 => product_bound(s.total, -m, s.all_wins),
        _ => 1.0,
    }
}

fn partial_approval_bound(worst: SourceCounts, observed: usize, at_risk: usize, contract: Contract) -> f64 {
    match approval_test(observed, contract) {
        ReleaseRule::SignTest => approval_p(worst, contract),
        ReleaseRule::HarmIncidence => {
            // INVARIANT: adding a harmed source raises the binomial tail; adding a harmless one lowers it.
            approval_p(SourceCounts { total: at_risk, ..worst }, contract)
        }
        ReleaseRule::MeanLossProduct => {
            let product = approval_p(SourceCounts { total: observed, ..worst }, contract);
            // INVARIANT: with no possible harm a switch to the binomial test can raise p, but not above the tail.
            if approval_test(worst.total, contract) == ReleaseRule::HarmIncidence { product.max(contract.tail()) } else { product }
        }
    }
}

fn product_bound(n: usize, margin: f64, extreme: usize) -> f64 {
    (n as f64 * margin.ln_1p() - extreme as f64 * std::f64::consts::LN_2).min(0.0).exp()
}

fn block_p(s: SourceCounts, margin: Option<f64>) -> f64 {
    match margin {
        None => sign_tail(s.all_losses, s.any_win),
        Some(m) if s.any_win == 0 => product_bound(s.total, m, s.all_losses),
        Some(_) => 1.0,
    }
}

fn p_words(p: f64) -> String {
    if p < 0.0001 { "p<0.0001".to_string() } else { format!("p={p:.4}") }
}

fn approval_needs(s: SourceCounts, contract: Contract) -> String {
    let tail = contract.tail();
    match contract.margin {
        Some(m) => match binomial_tail_limit(s.total, m, tail) {
            Some(k) => format!("Approval needs at most {k} harmed of {}.", plural(s.total, "source")),
            None => format!(
                "Approval needs no harmed source among at least {} independent sources, or enough sources improved on every pair.",
                (tail.ln() / (-m).ln_1p()).ceil() as usize
            ),
        },
        None => "Approval needs more sources improved on every pair relative to those harmed (one-sided sign test).".into(),
    }
}

const INTERVAL_CLEARS: &str =
    " The confidence bound clears the threshold, but only the source rule approves: a second route would add to the error rate.";

fn release(s: SourceCounts, contract: Contract, enough: bool, pairs: usize, interval_clears: bool, requested: bool) -> (Outcome, Release) {
    let tail = contract.tail();
    let (approve, block) = (approval_p(s, contract), block_p(s, contract.margin));
    let outcome = if enough && approve <= tail {
        Outcome::DecisionMet
    } else if enough && block <= tail {
        Outcome::Regression
    } else {
        Outcome::InsufficientEvidence
    };
    let counted = match (contract.margin, outcome) {
        (Some(m), Outcome::Regression) => format!(
            "{} of {} lost every pair and none gained, which puts the loss beyond the {:.1}-point margin ({}).",
            s.all_losses,
            plural(s.total, "independent source"),
            m * 100.0,
            p_words(block)
        ),
        (Some(m), _) => format!(
            "{} of {} harmed and {} improved on every pair, against a {:.1}-point margin ({}).",
            s.any_loss,
            plural(s.total, "independent source"),
            s.all_wins,
            m * 100.0,
            p_words(approve)
        ),
        (None, Outcome::Regression) => format!(
            "{} of {} lost every pair against {} with any gain ({}).",
            s.all_losses,
            plural(s.total, "independent source"),
            s.any_win,
            p_words(block)
        ),
        (None, _) => format!(
            "{} of {} improved on every pair against {} harmed ({}).",
            s.all_wins,
            plural(s.total, "independent source"),
            s.any_loss,
            p_words(approve)
        ),
    };
    let rule = approval_test(s.total, contract);
    let method = match (rule, outcome) {
        (ReleaseRule::SignTest, _) => "Exact sign test",
        (ReleaseRule::MeanLossProduct, _) | (_, Outcome::Regression) => "Conservative mean-loss product bound",
        _ => "Exact binomial harm-incidence test",
    };
    let mut reason = format!("{method} at a {:.2}% error rate: {counted}", tail * 100.0);
    if outcome == Outcome::InsufficientEvidence {
        reason.push(' ');
        reason.push_str(&if enough {
            approval_needs(s, contract)
        } else if s.total >= MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT && pairs >= MIN_PAIRED_OBSERVATIONS_FOR_VERDICT {
            format!(
                "A decision needs at least {MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT} independent sources of comparable size; these {} are too uneven to count as that many.",
                s.total
            )
        } else {
            format!(
                "A decision needs at least {MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT} independent sources and {MIN_PAIRED_OBSERVATIONS_FOR_VERDICT} comparable pairs; this comparison has {} and {pairs}.",
                s.total
            )
        });
        if interval_clears {
            reason.push_str(INTERVAL_CLEARS);
        }
    }
    let status = match outcome {
        _ if !requested => {
            reason.insert_str(0, "No release decision was requested, so nothing is approved. ");
            ReleaseStatus::NotRequested
        }
        Outcome::DecisionMet => ReleaseStatus::Approved,
        Outcome::Regression => ReleaseStatus::Blocked,
        Outcome::InsufficientEvidence => ReleaseStatus::Abstained,
    };
    (outcome, Release { requested, supported: enough, status, rule, error_rate: tail, approve_p: approve, block_p: block, reason })
}

struct TrialPanel {
    clusters: Vec<Vec<f64>>,
    scenarios: usize,
    balanced: bool,
}

fn trial_panel(baseline: &[Observation], candidate: &[Observation], cluster_of: impl Fn(&str) -> String) -> TrialPanel {
    #[derive(Default)]
    struct Source<'a> {
        scenarios: HashSet<&'a str>,
        trials: BTreeMap<usize, (f64, usize)>,
    }
    let mut sources = BTreeMap::<String, Source<'_>>::new();
    for (o, d) in matched_diffs(baseline, candidate) {
        let source = sources.entry(cluster_of(&o.scenario_id)).or_default();
        source.scenarios.insert(&o.scenario_id);
        let (sum, count) = source.trials.entry(o.trial).or_default();
        *sum += d;
        *count += 1;
    }
    let mut panel = TrialPanel { clusters: Vec::with_capacity(sources.len()), scenarios: 0, balanced: true };
    for source in sources.into_values() {
        panel.scenarios += source.scenarios.len();
        let complete = source.trials.values().all(|&(_, n)| n == source.scenarios.len());
        let trials = source.trials.into_values();
        if complete {
            let means: Vec<_> = trials.map(|(sum, n)| crate::stats::mean_from_total(sum, n)).collect();
            panel.balanced &= panel.clusters.first().is_none_or(|c| c.len() == means.len());
            panel.clusters.push(means);
        } else {
            // WHY: varying scenario membership can move the mean without any repeat noise.
            panel.balanced = false;
            let (sum, count) = trials.fold((0.0, 0), |(s, n), (d, m)| (s + d, n + m));
            panel.clusters.push(vec![crate::stats::mean_from_total(sum, count)]);
        }
    }
    panel
}

#[derive(Clone, Copy)]
struct Spread {
    var_between: f64,
    var_within: f64,
    trials: f64,
}

fn sample_variance(values: &[f64], mean: f64) -> Option<f64> {
    (values.len() > 1).then(|| values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (values.len() as f64 - 1.0))
}

/// Splits the variance of the per-cluster mean difference into the part more scenarios average away and the
/// part more trials average away. With one pair per cluster the two cannot be told apart, so all of it counts
/// as between scenarios.
fn spread(clusters: &[Vec<f64>]) -> Spread {
    let means: Vec<f64> = clusters.iter().map(|c| crate::stats::mean(c)).collect();
    let grand = crate::stats::mean(&means);
    let s2_means = sample_variance(&means, grand).unwrap_or_default();
    let within: Vec<f64> = clusters.iter().zip(&means).filter_map(|(c, &m)| sample_variance(c, m)).collect();
    let var_within = if within.is_empty() { 0.0 } else { crate::stats::mean(&within) };
    let inverse_trials = clusters.iter().map(|c| crate::stats::count_ratio(1, c.len())).sum();
    let mean_inverse_trials = crate::stats::mean_from_total(inverse_trials, clusters.len());
    Spread {
        var_between: (s2_means - var_within * mean_inverse_trials).max(0.0),
        var_within,
        trials: crate::stats::count_ratio(clusters.iter().map(Vec::len).sum(), clusters.len()),
    }
}

/// Paired scenarios needed to detect a difference `d` when a share `changed` of scenarios changes outcome
/// between the arms (the sample-size formula of the paired exact test).
#[must_use]
pub fn paired_scenarios_needed(changed: f64, d: f64, tail: f64, power: f64) -> usize {
    let d = d.abs().max(1e-6);
    let changed = changed.max(d * d);
    let weighted_spread = normal_quantile(1.0 - tail) * changed.sqrt() + normal_quantile(power) * (changed - d * d).sqrt();
    crate::stats::required_samples(weighted_spread.powi(2), d * d)
}

/// Smallest true difference `clusters` paired scenarios have an 80% chance to settle when a share `changed`
/// of scenarios changes outcome. Inverts `paired_scenarios_needed` and respects the zero-event floor.
#[must_use]
pub fn prior_detectable_difference(clusters: usize, changed: f64, tail: f64, power: f64) -> f64 {
    if clusters == 0 {
        return 1.0;
    }
    let floor = zero_event_bound(clusters, tail);
    let mut lo = 1e-4_f64;
    let mut hi = 1.0_f64;
    for _ in 0..32 {
        let mid = lo.midpoint(hi);
        if paired_scenarios_needed(changed, mid, tail, power) <= clusters {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    round4(hi.max(floor).min(1.0))
}

/// Up-front statistical power preview before running episodes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PreRunEstimate {
    pub clusters: usize,
    #[serde(default)]
    pub scenarios: usize,
    pub trials: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin: Option<f64>,
    /// Allowance for an unseen regression if all pairs tie.
    pub clean_floor: f64,
    /// Smallest true difference this scenario count has an 80% chance to settle when 20% of scenarios change.
    pub typical_detectable: f64,
    /// Independent scenarios needed for all ties to clear a margin, or the minimum sample with no margin.
    pub min_clean_scenarios: usize,
    /// Independent scenarios needed for an 80% chance to settle a margin when 20% of scenarios change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typical_scenarios: Option<usize>,
    /// With a margin, whether all ties would clear it. A large improvement may decide with fewer examples.
    pub can_settle: bool,
}

/// Computes what a configured `(clusters, trials)` matrix can and cannot conclude before any model call runs.
#[must_use]
pub fn pre_run_estimate(clusters: usize, scenarios: usize, trials: usize, contract: Contract) -> PreRunEstimate {
    let tail = contract.tail();
    let clean_floor = if clusters == 0 { 1.0 } else { round4(zero_event_bound(clusters, tail)) };
    let typical_detectable = prior_detectable_difference(clusters, ASSUMED_CHANGED_SHARE, tail, PLAN_POWER);
    let min_clean_scenarios = match contract.margin {
        Some(m) => ((tail.ln() / (-m).ln_1p()).floor() as usize).saturating_add(1).max(MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT),
        None => MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT,
    };
    let typical_scenarios =
        contract.margin.map(|m| paired_scenarios_needed(ASSUMED_CHANGED_SHARE, m, tail, PLAN_POWER).max(min_clean_scenarios));
    let can_settle = clusters >= min_clean_scenarios && scenarios.saturating_mul(trials) >= MIN_PAIRED_OBSERVATIONS_FOR_VERDICT;
    PreRunEstimate {
        clusters,
        scenarios,
        trials,
        margin: contract.margin,
        clean_floor,
        typical_detectable,
        min_clean_scenarios,
        typical_scenarios,
        can_settle,
    }
}

/// One line printed before a multi-variant run starts: what the configured matrix can resolve and whether unused scenarios exist.
#[must_use]
pub fn pre_run_line(est: &PreRunEstimate, unused_scenarios: usize) -> String {
    let unused = if unused_scenarios > 0 {
        format!(" │ {} unused in spec/seeds", plural(unused_scenarios, "independent source"))
    } else {
        String::new()
    };
    let sample = if est.scenarios > est.clusters {
        format!("{} in {}", plural(est.scenarios, "scenario"), plural(est.clusters, "cluster"))
    } else {
        plural(est.clusters, "scenario")
    };
    if est.can_settle {
        format!(
            "plan: {} × {} │ unseen loss bound if all pairs tie: {:.2} pts; estimated resolution ±{:.2} pts at {:.0}% power if 20% change{unused}",
            sample,
            plural(est.trials, "trial"),
            est.clean_floor * 100.0,
            est.typical_detectable * 100.0,
            PLAN_POWER * 100.0
        )
    } else {
        match (est.margin, est.typical_scenarios) {
            (Some(m), Some(typ)) => format!(
                "plan: {} × {} is too small for equal outcomes to clear a {:.1}-pt margin (unseen loss bound {:.2} pts; need {} independent scenarios and at least {MIN_PAIRED_OBSERVATIONS_FOR_VERDICT} pairs, ~{typ} scenarios if 20% change){unused}",
                sample,
                plural(est.trials, "trial"),
                m * 100.0,
                est.clean_floor * 100.0,
                est.min_clean_scenarios
            ),
            _ => format!(
                "plan: {} × {} cannot reach a verdict (needs at least {} independent scenarios and {} paired episodes); running for regression check{unused}",
                sample,
                plural(est.trials, "trial"),
                est.min_clean_scenarios,
                MIN_PAIRED_OBSERVATIONS_FOR_VERDICT
            ),
        }
    }
}

/// Mean cost of one matched pair of episodes, from the episodes that were billed; `None` when none was.
fn pair_cost(baseline: &[Observation], candidate: &[Observation]) -> Option<f64> {
    let arm = |obs: &[Observation]| {
        let billed: Vec<f64> = obs.iter().map(|o| o.cost_usd).filter(|c| *c > 0.0).collect();
        if billed.is_empty() { 0.0 } else { crate::stats::mean(&billed) }
    };
    let cost = arm(baseline) + arm(candidate);
    (cost > 0.0).then_some(cost)
}

struct PlanInputs {
    contract: Contract,
    difference: f64,
    clusters: usize,
    scenarios: usize,
    pairs: usize,
    balanced: bool,
    spread: Spread,
    /// No scenario moved against the result the plan aims for.
    opposing_unseen: bool,
    pair_cost: Option<f64>,
}

fn unit_variance_for_samples(samples: usize, target_variance: f64) -> f64 {
    samples as f64 * target_variance
}

fn plan(p: &PlanInputs) -> Option<Plan> {
    let tail = p.contract.tail();
    // WHY: a gain seen in a small run is not assumed to hold, a loss is.
    let assumed = if p.contract.margin.is_some() { p.difference.min(0.0) } else { p.difference };
    let gap = assumed - p.contract.threshold();
    if gap < MIN_PLANNED_GAP {
        return None;
    }
    let z = normal_quantile(1.0 - tail) + normal_quantile(PLAN_POWER);
    let target_variance = (gap / z).powi(2);
    let k = p.clusters;
    let trials = crate::stats::rounded_sample_count(p.spread.trials).max(1);
    let measured = k >= 2;
    let unit_variance = |t: usize| {
        if measured {
            p.spread.var_between + crate::stats::variance_of_mean(p.spread.var_within, t)
        } else {
            paired_unit_variance(gap, tail, target_variance)
        }
    };
    let unseen_floor = if p.opposing_unseen { crate::stats::required_samples(tail.ln(), (1.0 - gap.min(0.999)).ln()) } else { 0 };
    let floor = |t: usize| {
        let remaining = MIN_PAIRED_OBSERVATIONS_FOR_VERDICT.saturating_sub(p.pairs);
        unseen_floor.max(MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT).max(k + remaining.div_ceil(t))
    };

    // More scenarios, at the trial count (up to this run's) that adds the fewest episodes: when scenarios
    // differ more than trials do, many scenarios run once beat few scenarios run often.
    let (by_scenarios, scenarios, scenario_trials) = (1..=trials)
        .rev()
        .map(|t| {
            let mut scenarios = crate::stats::required_samples(unit_variance(t), target_variance).max(floor(t)).max(k);
            if scenarios == k {
                // The variance says this size is enough and the run still fell short, so plan a modest step up.
                scenarios = k + k.div_ceil(4).max(1);
            }
            let new_cases = ((scenarios - k) * p.scenarios).div_ceil(k);
            (new_cases * t, scenarios, t)
        })
        .min_by_key(|(extra_pairs, ..)| *extra_pairs)?;

    let headroom = unit_variance_for_samples(k, target_variance) - p.spread.var_between;
    let by_trials = (p.balanced && measured && k >= floor(trials) && headroom > 0.0 && p.spread.var_within > 0.0)
        .then(|| crate::stats::required_samples(p.spread.var_within, headroom).max(trials + 1))
        .filter(|t| *t <= MAX_PLANNED_TRIALS)
        .map(|t| (t, p.scenarios * (t - trials)));

    let (action, scenarios, trials, extra_pairs) = match by_trials {
        Some((t, pairs)) if pairs <= by_scenarios => (PlanAction::AddTrials, k, t, pairs),
        _ => (PlanAction::AddScenarios, scenarios, scenario_trials, by_scenarios),
    };
    Some(Plan {
        action,
        scenarios,
        trials,
        extra_episodes: extra_pairs * 2,
        cost_usd: p.pair_cost.map(|c| crate::stats::total_from_mean(c, extra_pairs)),
        assumed_difference: assumed,
    })
}

/// Per-scenario variance implied by `ASSUMED_CHANGED_SHARE`, for a run too small to measure its own.
fn paired_unit_variance(gap: f64, tail: f64, target_variance: f64) -> f64 {
    unit_variance_for_samples(paired_scenarios_needed(ASSUMED_CHANGED_SHARE, gap, tail, PLAN_POWER), target_variance)
}

/// Reads matched observations against `contract`. `None` when the two arms share no (scenario, trial) pair.
pub fn assess(
    baseline: &[Observation],
    candidate: &[Observation],
    contract: Contract,
    cluster_of: impl Fn(&str) -> String,
) -> Option<Evidence> {
    assess_with_request(baseline, candidate, contract, cluster_of, false)
}

pub(crate) fn assess_with_request(
    baseline: &[Observation],
    candidate: &[Observation],
    contract: Contract,
    cluster_of: impl Fn(&str) -> String,
    requested: bool,
) -> Option<Evidence> {
    let tail = contract.tail();
    let raw_clusters = paired_cluster_diffs(baseline, candidate, &cluster_of);
    let reading = SourceReading::of(&raw_clusters)?;
    let (difference, k, pairs) = (reading.pair_delta, reading.counts.total, reading.pairs());
    let interval = reading.interval(tail);
    let (low, high) = interval.map_or((-1.0, 1.0), |i| (i.low, i.high));
    let k_eff = effective_cluster_count(&raw_clusters);
    let panel = trial_panel(baseline, candidate, cluster_of);
    let spread = spread(&panel.clusters);

    let enough =
        crate::stats::has_enough_clusters(k_eff, MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT) && pairs >= MIN_PAIRED_OBSERVATIONS_FOR_VERDICT;
    let (outcome, release) = release(reading.counts, contract, enough, pairs, enough && low > contract.threshold(), requested);

    let aims_up = contract.margin.is_some() || difference >= 0.0;
    let opposing_unseen = !panel.clusters.iter().any(|c| if aims_up { crate::stats::mean(c) < 0.0 } else { crate::stats::mean(c) > 0.0 });
    let trial_floor = if k < MIN_SOURCES_FOR_INTERVAL { 1.0 } else { zero_event_bound(k, tail / 2.0) };
    let plan = (outcome == Outcome::InsufficientEvidence)
        .then(|| {
            plan(&PlanInputs {
                contract,
                difference,
                clusters: k,
                scenarios: panel.scenarios,
                pairs,
                balanced: panel.balanced,
                spread,
                opposing_unseen,
                pair_cost: pair_cost(baseline, candidate),
            })
        })
        .flatten();

    let effective_clusters = if (k as f64 - k_eff).abs() > 0.05 { Some(round4(k_eff)) } else { None };
    Some(Evidence {
        outcome,
        margin: contract.margin,
        difference: round4(difference),
        bound_low: low,
        bound_high: high,
        clusters: k,
        effective_clusters,
        trials_per_cluster: round4(spread.trials),
        matched_scenarios: panel.scenarios,
        var_between: round4(spread.var_between),
        var_within: round4(spread.var_within),
        detectable_difference: (high - low) / 2.0,
        trial_floor,
        missingness_downgraded: false,
        incomplete_scope_downgraded: false,
        plan,
        observed: Some(Observed {
            scheduled_pairs: None,
            comparable_pairs: pairs,
            wins: reading.wins,
            losses: reading.losses,
            ties: reading.ties,
            scenarios: panel.scenarios,
            sources: Some(reading.counts),
            source_mean: Some(round4(reading.source_mean())),
            fresh_pairs: None,
            reused_pairs: None,
            scope_pairs: None,
            missing: None,
        }),
        interval: interval.map(|i| ConfidenceInterval {
            low: i.low,
            high: i.high,
            nominal_confidence: 1.0 - 2.0 * tail,
            method: IntervalMethod::SourceMeanBound,
        }),
        release,
    })
}

pub(crate) fn assess_scheduled(
    baseline: &[Observation],
    candidate: &[Observation],
    contract: Contract,
    cluster_of: impl Fn(&str) -> String,
    schedule: &Schedule<'_>,
    requested: bool,
) -> Option<Evidence> {
    let mut evidence = assess_with_request(baseline, candidate, contract, &cluster_of, requested)?;
    let (located, missing) = missing_pairs(baseline, candidate, contract, cluster_of, schedule);
    if let Some(observed) = &mut evidence.observed {
        observed.scheduled_pairs = schedule.scheduled.map(|n| n.max(located));
        observed.missing = missing;
    }
    evidence.read_missing(contract);
    Some(evidence)
}

pub(crate) fn missing_pairs(
    baseline: &[Observation],
    candidate: &[Observation],
    contract: Contract,
    cluster_of: impl Fn(&str) -> String,
    schedule: &Schedule<'_>,
) -> (usize, Option<MissingPairs>) {
    fn scored(arm: &[Observation]) -> HashMap<Slot<'_>, bool> {
        arm.iter().map(|o| ((o.scenario_id.as_str(), o.trial), o.passed)).collect()
    }
    let (base, cand) = (scored(baseline), scored(candidate));
    let located: HashSet<Slot<'_>> = [schedule.slots, schedule.baseline_finished, schedule.candidate_finished]
        .into_iter()
        .flatten()
        .chain(base.keys())
        .chain(cand.keys())
        .copied()
        .collect();
    let mut missing = MissingPairs::default();
    let mut observed_sources = HashSet::new();
    let mut filled = BTreeMap::<String, Vec<f64>>::new();
    for slot in &located {
        let source = cluster_of(slot.0);
        let (b, c) = (base.get(slot).copied(), cand.get(slot).copied());
        let difference = match (b, c) {
            (Some(b), Some(c)) => {
                observed_sources.insert(source.clone());
                f64::from(u8::from(c)) - f64::from(u8::from(b))
            }
            _ => {
                match (b.is_some(), c.is_some()) {
                    (true, false) => missing.candidate_only += 1,
                    (false, true) => missing.baseline_only += 1,
                    _ => missing.both += 1,
                }
                for (score, finished, gaps) in
                    [(b, schedule.baseline_finished, &mut missing.baseline), (c, schedule.candidate_finished, &mut missing.candidate)]
                {
                    match score {
                        Some(_) => {}
                        None if finished.contains(slot) => gaps.unscored += 1,
                        None => gaps.absent += 1,
                    }
                }
                if b == Some(false) || c == Some(true) { 0.0 } else { -1.0 }
            }
        };
        filled.entry(source).or_default().push(difference);
    }
    let comparable = located.len() - missing.pairs();
    missing.unlocated = schedule.scheduled.map_or(0, |n| n.saturating_sub(located.len()));
    if missing.pairs() == 0 {
        return (located.len(), None);
    }
    missing.worst_case = schedule.scheduled.map(|_| {
        let at_risk = filled.iter().filter(|(id, pairs)| observed_sources.contains(*id) || pairs.contains(&-1.0)).count();
        let filled: Vec<Vec<f64>> = filled.into_values().collect();
        let known = SourceCounts::of(&filled);
        let worst = SourceCounts {
            any_loss: (known.any_loss + missing.unlocated).min(known.total),
            all_wins: known.all_wins.saturating_sub(missing.unlocated),
            ..known
        };
        WorstCase {
            total: worst.total,
            any_loss: worst.any_loss,
            all_wins: worst.all_wins,
            unobserved: worst.total - observed_sources.len(),
            min_effective_sources: crate::stats::minimum_effective_clusters(&filled, missing.unlocated, comparable),
            approve_p: partial_approval_bound(worst, observed_sources.len(), at_risk, contract),
        }
    });
    (located.len(), Some(missing))
}

/// Trials per scenario that settle a margin decision at this scenario count, from the variance alone and
/// capped at `max`. `None` when no number of trials can: the scenarios are too few or differ too much.
#[must_use]
pub fn trials_to_settle(e: &Evidence, alpha: f64, max: usize) -> Option<usize> {
    let margin = e.margin?;
    let k_eff = e.effective_clusters.unwrap_or(e.clusters as f64);
    if !crate::stats::has_enough_clusters(k_eff, MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT) {
        return None;
    }
    if e.difference <= -margin {
        return None;
    }
    let gap = if e.difference < 0.0 { (margin + e.difference).max(MIN_PLANNED_GAP) } else { margin };
    let z = normal_quantile(1.0 - alpha) + normal_quantile(PLAN_POWER);
    let headroom = k_eff * (gap / z).powi(2) - e.var_between;
    if headroom <= 0.0 {
        return None;
    }
    let minimum = MIN_PAIRED_OBSERVATIONS_FOR_VERDICT.div_ceil(e.matched_scenarios.max(e.clusters)).max(1);
    Some(crate::stats::required_samples(e.var_within, headroom).max(minimum).min(max))
}

/// What the decision asks of the candidate.
#[must_use]
pub fn contract_words(margin: Option<f64>) -> String {
    match margin {
        Some(m) => format!("within {:.1} points of the baseline", m * 100.0),
        None => "better than the baseline".to_string(),
    }
}

/// One line: the outcome, the difference with its bounds, and what this run can and cannot resolve.
#[must_use]
pub fn evidence_line(e: &Evidence) -> String {
    if e.observed.as_ref().is_some_and(|o| o.sources.is_none()) {
        return format!("difference {:+.1} pts │ independent sources unknown", e.difference * 100.0);
    }
    let bound = if e.outcome == Outcome::Regression {
        format!("at best {:+.2}", e.bound_high * 100.0)
    } else {
        format!("at worst {:+.2}", e.bound_low * 100.0)
    };
    let source_mean = e.observed.as_ref().and_then(|o| o.source_mean);
    let interval = match e.interval {
        Some(i) => format!(
            " │ source mean {}, {bound} ({}% bound) │ interval half-width {:.2} pts",
            source_mean.map_or_else(|| "unavailable".to_string(), |mean| format!("{:+.1} pts", mean * 100.0)),
            percent(i.bound_confidence()),
            e.detectable_difference * 100.0
        ),
        None if e.clusters < MIN_SOURCES_FOR_INTERVAL => " │ no interval below two independent sources".to_string(),
        None => " │ no interval for an adaptive, stopped, unknown or older saved design".to_string(),
    };
    let limit = if e.clusters < MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT {
        format!(" │ a decision needs at least {MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT} independent sources, this run has {}", e.clusters)
    } else if e.interval.is_some() {
        format!(" │ floor with more trials: ±{:.2} pts with {}", e.trial_floor * 100.0, plural(e.clusters, "independent source"))
    } else {
        String::new()
    };
    format!(
        "{} │ needs {} │ difference {:+.1} pts{interval}{limit}",
        if e.outcome == Outcome::DecisionMet && !e.release.approved() { "comparison only" } else { e.outcome.words() },
        contract_words(e.margin),
        e.difference * 100.0
    )
}

/// The plan as a sentence: what to add, how much it is, and what it assumes.
#[must_use]
pub fn plan_sentence(e: &Evidence, plan: &Plan) -> String {
    let what = match plan.action {
        PlanAction::AddScenarios => {
            let grouping = if e.matched_scenarios > e.clusters { " at the current average cases per source" } else { "" };
            format!(
                "Add scenarios to reach {}{grouping}, with {} per new case.",
                plural(plan.scenarios, "independent source"),
                plural(plan.trials, "trial")
            )
        }
        PlanAction::AddTrials => {
            format!("Raise trials to {} on the same {}.", plan.trials, plural(e.matched_scenarios.max(e.clusters), "scenario"))
        }
    };
    let cost = plan.cost_usd.map_or_default(|c| format!(", about ${c:.2}"));
    let assumed = if plan.assumed_difference == 0.0 {
        "there is no true difference".to_string()
    } else {
        format!("the true difference is {:+.1} points", plan.assumed_difference * 100.0)
    };
    format!(
        "{what} That is {} more {}{cost}, a normal-approximation planning estimate with an {:.0}% chance of separating the result from the threshold if {assumed}. The confidence interval and the release rule are stricter, and approval still needs the release rule.",
        plan.extra_episodes,
        if plan.extra_episodes == 1 { "episode" } else { "episodes" },
        PLAN_POWER * 100.0
    )
}

pub fn observed_line(o: &Observed) -> String {
    let scheduled = o.scheduled_pairs.map_or_else(|| "schedule unknown".to_string(), |n| format!("of {n} scheduled"));
    let reuse = match (o.fresh_pairs, o.reused_pairs) {
        (Some(fresh), Some(reused)) => format!("{fresh} fresh, {reused} reused"),
        _ => "fresh or reused unknown".to_string(),
    };
    let (sources, counts) = o.sources.map_or_else(
        || ("sources unknown".into(), "unknown".into()),
        |s| (plural(s.total, "independent source"), format!("{} improved on every pair, {} harmed", s.all_wins, s.any_loss)),
    );
    let scope = o.scope_pairs.map_or_default(|pairs| format!(" │ scope: {}", pairs.pairs_words()));
    format!(
        "observed: {} {scheduled} │ {}, {} │ pairs: {} better, {} worse, {} same │ sources: {counts} │ {reuse}{scope}",
        plural(o.comparable_pairs, "comparable pair"),
        sources,
        plural(o.scenarios, "scenario"),
        o.wins,
        o.losses,
        o.ties
    )
}

pub fn missing_line(o: &Observed) -> Option<String> {
    Some(o.missing?.line(o.scheduled_pairs))
}

impl MissingPairs {
    pub fn line(&self, scheduled: Option<usize>) -> String {
        let pairs = match scheduled {
            Some(scheduled) => format!("{} of {scheduled} scheduled pairs", self.pairs()),
            None => format!("{}, schedule unknown", plural(self.pairs(), "pair")),
        };
        let unlocated = if self.unlocated > 0 {
            format!(", not in the log {} │ arm counts for located pairs only", self.unlocated)
        } else {
            String::new()
        };
        let worst = self.worst_case.map_or_else(
            || "not bounded".to_string(),
            |w| {
                format!(
                    "{} harmed, {} improved of {} (bound across partial restorations: {})",
                    w.any_loss,
                    w.all_wins,
                    plural(w.total, "source"),
                    p_words(w.approve_p)
                )
            },
        );
        format!(
            "missing: {pairs} │ candidate only {}, baseline only {}, both arms {}{unlocated} │ baseline: {} unscored, {} not run │ candidate: {} unscored, {} not run │ worst case: {worst}",
            self.candidate_only,
            self.baseline_only,
            self.both,
            self.baseline.unscored,
            self.baseline.absent,
            self.candidate.unscored,
            self.candidate.absent
        )
    }
}

pub fn release_line(e: &Evidence) -> String {
    format!("release: {} │ {}", e.release.status.words(), e.release.reason)
}

/// What to do about an undecided comparison: the plan, or why there is none. `None` once it is decided.
#[must_use]
pub fn next_sentence(e: &Evidence) -> Option<String> {
    next_sentence_with_unused(e, 0)
}

/// What to do about an undecided comparison, noting any already-available unused scenarios when adding scenarios is planned.
#[must_use]
pub fn next_sentence_with_unused(e: &Evidence, unused_scenarios: usize) -> Option<String> {
    if e.outcome != Outcome::InsufficientEvidence || e.plan.is_none() && !e.release.supported {
        return None;
    }
    Some(match (&e.plan, e.margin) {
        _ if e.missingness_downgraded => {
            "Rerun so that every scheduled pair is scored on both arms; a missing result is counted against the candidate.".to_string()
        }
        (Some(plan), _) => {
            let mut s = plan_sentence(e, plan);
            if plan.action == PlanAction::AddScenarios && unused_scenarios > 0 {
                let _ = write!(s, " ({} unused in this spec; include them first.)", plural(unused_scenarios, "independent source"));
            }
            s
        }
        (None, None) if e.difference < 0.0 => "The candidate is behind the baseline, so no run size would show it is better. \
             Fix the regression, or state a margin if checking non-inferiority."
            .to_string(),
        (None, None) if e.difference > 0.0 => {
            "The measured gain is too small to plan a practical run size. To check that it is no worse, state a margin.".to_string()
        }
        (None, None) => "The two arms scored the same, so no run size would show the candidate is better. \
                         To check that it is no worse, state a margin."
            .to_string(),
        (None, Some(margin)) if e.difference <= -margin => {
            "The measured difference is at or below the margin, so no run size assuming it would meet the margin.".to_string()
        }
        (None, Some(_)) => "The measured difference sits on the margin, so more data may not settle it.".to_string(),
    })
}

#[must_use]
pub fn percent(share: f64) -> f64 {
    (share * 10_000.0).round() / 100.0
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}

/// Checks marked `critical` over one arm's episodes. A failure blocks the candidate whatever the paired result.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CriticalChecks {
    /// Episodes that scored at least one critical check, and those where one failed.
    pub episodes: usize,
    pub failed: usize,
    /// With no failure: the 95% upper bound for seeing any failure in a source cluster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_rate_upper: Option<f64>,
}

/// True when the episode failed a critical check that was scored.
#[must_use]
pub fn failed_critical(assertions: &[AssertionOutcome]) -> bool {
    assertions.iter().any(|a| a.critical && !a.passed && !a.not_scored())
}

/// Summarizes the critical checks of one arm; `None` when its episodes scored none.
pub fn critical_checks<'a>(episodes: impl Iterator<Item = (String, &'a [AssertionOutcome])>) -> Option<CriticalChecks> {
    summarize_critical(episodes.filter_map(|(cluster, assertions)| critical_failure(assertions).map(|failed| (cluster, failed))))
}

pub(crate) fn critical_failure(assertions: &[AssertionOutcome]) -> Option<bool> {
    assertions.iter().any(|a| a.critical && !a.not_scored()).then(|| failed_critical(assertions))
}

pub(crate) fn summarize_critical(episodes: impl Iterator<Item = (String, bool)>) -> Option<CriticalChecks> {
    let (mut scored, mut failed) = (0usize, 0usize);
    let mut clusters = std::collections::HashSet::new();
    for (cluster, failure) in episodes {
        clusters.insert(cluster);
        scored += 1;
        failed += usize::from(failure);
    }
    (scored > 0).then(|| CriticalChecks {
        episodes: scored,
        failed,
        failure_rate_upper: (failed == 0).then(|| round4(zero_event_bound(clusters.len(), DECISION_ALPHA))),
    })
}

/// One line for an arm's critical checks.
#[must_use]
pub fn critical_line(name: &str, c: &CriticalChecks) -> String {
    match c.failure_rate_upper {
        Some(upper) => format!(
            "{name}: critical checks passed in all {} │ the share of independent sources with a failure could still be up to {:.1}%",
            plural(c.episodes, "episode"),
            upper * 100.0
        ),
        None => format!("{name}: critical checks FAILED in {} of {}", c.failed, plural(c.episodes, "episode")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(scenario: &str, trial: usize, passed: bool) -> Observation {
        Observation { variant_id: "v".into(), scenario_id: scenario.into(), trial, passed, score: 0.0, cost_usd: 0.01, latency_ms: 1 }
    }

    /// `outcomes[s][t]` is (baseline passed, candidate passed) for scenario `s`, trial `t`.
    fn arms(outcomes: &[Vec<(bool, bool)>]) -> (Vec<Observation>, Vec<Observation>) {
        let mut base = Vec::new();
        let mut cand = Vec::new();
        for (s, trials) in outcomes.iter().enumerate() {
            for (t, (b, c)) in trials.iter().enumerate() {
                base.push(obs(&format!("s{s}"), t, *b));
                cand.push(obs(&format!("s{s}"), t, *c));
            }
        }
        (base, cand)
    }

    fn by_scenario(s: &str) -> String {
        s.to_string()
    }

    #[test]
    fn siblings_do_not_turn_fixed_scenario_differences_into_repeat_noise() {
        let outcomes: Vec<_> = (0..12).map(|s| vec![if s % 2 == 0 { (false, true) } else { (true, false) }; 2]).collect();
        let (base, mut cand) = arms(&outcomes);
        let by_source = |id: &str| (id[1..].parse::<usize>().unwrap() / 2).to_string();
        let contract = Contract::new(Some(0.05), 1);
        let e = assess(&base, &cand, contract, by_source).unwrap();
        assert_eq!((e.clusters, e.matched_scenarios, e.trials_per_cluster), (6, 12, 2.0));
        assert_eq!(e.var_within, 0.0);
        assert_eq!(e.plan.unwrap().action, PlanAction::AddScenarios);

        cand.pop();
        let partial = assess(&base, &cand, contract, by_source).unwrap();
        assert_eq!(partial.var_within, 0.0);
        assert_eq!(partial.trials_per_cluster, 1.8333);
    }

    #[test]
    fn adding_independent_sources_projects_the_observed_scenarios_per_source() {
        let (base, cand) = arms(&vec![vec![(true, true); 2]; 8]);
        let e = assess(&base, &cand, Contract::new(Some(0.05), 1), |id| (id[1..].parse::<usize>().unwrap() / 2).to_string()).unwrap();
        let plan = e.plan.unwrap();
        assert_eq!((plan.scenarios, plan.trials), (59, 1));
        assert_eq!(plan.extra_episodes, (59 - 4) * 2 * 2);
        assert_eq!(plan.cost_usd, Some(2.2));
    }

    #[test]
    fn sizing_repeats_bills_every_scenario_in_each_source() {
        let plan = plan(&PlanInputs {
            contract: Contract::new(Some(0.10), 1),
            difference: 0.0,
            clusters: 19,
            scenarios: 20,
            pairs: 40,
            balanced: true,
            spread: Spread { trials: 2.0, var_between: 0.0, var_within: 0.092 },
            opposing_unseen: false,
            pair_cost: Some(0.02),
        })
        .unwrap();
        assert_eq!(plan.action, PlanAction::AddTrials);
        assert_eq!((plan.trials, plan.extra_episodes, plan.cost_usd), (3, 40, Some(0.4)));
    }

    #[test]
    fn variance_components_and_plan_match_a_hand_calculation() {
        // Six scenarios, four trials. Per-trial differences: s0..s2 are (+1, 0, 0, 0), s3 is (-1, 0, 0, 0),
        // s4 and s5 never differ.
        let row = |d: [i8; 4]| -> Vec<(bool, bool)> {
            d.iter()
                .map(|d| match d {
                    1 => (false, true),
                    -1 => (true, false),
                    _ => (true, true),
                })
                .collect()
        };
        let (base, cand) =
            arms(&[row([1, 0, 0, 0]), row([1, 0, 0, 0]), row([1, 0, 0, 0]), row([-1, 0, 0, 0]), row([0, 0, 0, 0]), row([0, 0, 0, 0])]);
        let e = assess(&base, &cand, Contract::new(Some(0.05), 1), by_scenario).unwrap();

        // Cluster means: 0.25 x3, -0.25, 0, 0. Mean 1/12; sum of squares 0.25 - 6/144 = 0.208333; s2 = 0.0416667.
        // Within: four clusters at 0.25, two at 0: mean 1/6. var_between = max(0, 0.0416667 - (1/6)/4) = 0.
        assert_eq!((e.clusters, e.trials_per_cluster), (6, 4.0));
        assert_eq!(e.var_between, 0.0);
        assert_eq!(e.var_within, 0.1667);
        assert_eq!(e.difference, 0.0833);
        assert_eq!(e.trial_floor, 1.0 - 0.025_f64.powf(1.0 / 6.0));
        assert!(e.detectable_difference >= e.trial_floor, "{e:?}");
        assert_eq!(e.outcome, Outcome::InsufficientEvidence);

        // z = 1.6449 + 0.8416 = 2.4865; target variance (0.05 / 2.4865)^2 = 0.00040435.
        // More trials: var_within / (6 * 0.00040435) = 68.7, above the cap of 50.
        // More scenarios at 4 trials: (1/6)/4 / 0.00040435 = 103.04, so 104.
        let plan = e.plan.clone().unwrap();
        assert_eq!((plan.action, plan.scenarios, plan.trials), (PlanAction::AddScenarios, 104, 4));
        assert_eq!(plan.extra_episodes, (104 - 6) * 4 * 2);
        assert!((plan.cost_usd.unwrap() - 0.02 * 392.0).abs() < 1e-9);
        assert_eq!(plan.assumed_difference, 0.0);
    }

    #[test]
    fn scenarios_that_differ_set_a_floor_trials_cannot_beat() {
        // Twelve scenarios, each the same on both of its trials: half improved, half regressed.
        let outcomes: Vec<Vec<(bool, bool)>> = (0..12).map(|s| vec![if s % 2 == 0 { (false, true) } else { (true, false) }; 2]).collect();
        let (base, cand) = arms(&outcomes);
        let e = assess(&base, &cand, Contract::new(Some(0.05), 1), by_scenario).unwrap();
        assert_eq!(e.var_within, 0.0);
        assert!((e.var_between - 12.0 / 11.0).abs() < 1e-3, "{}", e.var_between);
        assert_eq!(e.trial_floor, 1.0 - 0.025_f64.powf(1.0 / 12.0));
        assert!(e.trial_floor > 0.26 && e.detectable_difference >= e.trial_floor, "{e:?}");
        assert_eq!((e.bound_low, e.bound_high), (-(2.0 * 40.0_f64.ln() / 12.0).sqrt(), (2.0 * 40.0_f64.ln() / 12.0).sqrt()));
        assert_eq!(e.plan.as_ref().unwrap().action, PlanAction::AddScenarios);
        assert_eq!(trials_to_settle(&e, 0.05, 8), None);
    }

    #[test]
    fn scenarios_that_differ_are_cheapest_run_once() {
        // Same twelve scenarios, three trials: the trials add nothing, so the plan drops to one each.
        let outcomes: Vec<Vec<(bool, bool)>> = (0..12).map(|s| vec![if s % 2 == 0 { (false, true) } else { (true, false) }; 3]).collect();
        let (base, cand) = arms(&outcomes);
        let plan = assess(&base, &cand, Contract::new(Some(0.10), 1), by_scenario).unwrap().plan.unwrap();
        // Target variance (0.10 / 2.4865)^2 = 0.0016174; 1.0909 / 0.0016174 = 674.5, so 675 scenarios.
        assert_eq!((plan.action, plan.scenarios, plan.trials), (PlanAction::AddScenarios, 675, 1));
        assert_eq!(plan.extra_episodes, (675 - 12) * 2);
    }

    #[test]
    fn trial_noise_alone_is_settled_by_more_trials() {
        // Twenty scenarios whose four trials each net to zero: all the variance is between trials.
        let outcomes: Vec<Vec<(bool, bool)>> = (0..20).map(|_| vec![(false, true), (true, false), (true, true), (true, true)]).collect();
        let (base, cand) = arms(&outcomes);
        let e = assess(&base, &cand, Contract::new(Some(0.10), 1), by_scenario).unwrap();
        assert_eq!(e.var_between, 0.0);
        assert!((e.var_within - 2.0 / 3.0).abs() < 1e-3);
        // Target variance (0.10 / 2.4865)^2 = 0.0016174; (2/3) / (20 * 0.0016174) = 20.6, so 21 trials.
        assert_eq!(trials_to_settle(&e, 0.05, 50), Some(21));
        assert_eq!(trials_to_settle(&e, 0.05, 8), Some(8));
    }

    #[test]
    fn identical_arms_need_enough_scenarios_to_rule_out_an_unseen_regression() {
        let (base, cand) = arms(&vec![vec![(true, true); 2]; 8]);
        let e = assess(&base, &cand, Contract::new(Some(0.05), 1), by_scenario).unwrap();
        assert_eq!(e.outcome, Outcome::InsufficientEvidence);
        assert_eq!(e.bound_low, -(1.0 - 0.025_f64.powf(1.0 / 8.0)));
        assert!((e.bound_low + 0.3694).abs() < 1e-4, "{}", e.bound_low);
        assert_eq!(e.trial_floor, -e.bound_low);
        // ln(0.05) / ln(0.95) = 58.4: fifty-nine clean scenarios bound the unseen rate under five points.
        let plan = e.plan.unwrap();
        assert_eq!((plan.action, plan.scenarios), (PlanAction::AddScenarios, 59));

        let (base, cand) = arms(&vec![vec![(true, true); 2]; 59]);
        assert_eq!(assess(&base, &cand, Contract::new(Some(0.05), 1), by_scenario).unwrap().outcome, Outcome::DecisionMet);
    }

    #[test]
    fn clean_floor_shows_the_difference_between_58_and_59_independent_sources() {
        let contract = Contract::new(Some(0.05), 1);
        for (n, expected, rule, bound) in [(58, Outcome::InsufficientEvidence, "5.03", "6.16"), (59, Outcome::DecisionMet, "4.95", "6.06")]
        {
            let (base, cand) = arms(&vec![vec![(true, true); 2]; n]);
            let e = assess(&base, &cand, contract, by_scenario).unwrap();
            assert_eq!(e.outcome, expected);
            assert_eq!(format!("{:.2}", (1.0 - 0.025_f64.powf(1.0 / n as f64)) * 100.0), bound);
            let line = evidence_line(&e);
            assert!(line.contains(&format!("source mean +0.0 pts, at worst -{bound} (95% bound)")), "{line}");
            assert!(line.contains(&format!("floor with more trials: ±{bound}")), "{line}");
            assert!(pre_run_line(&pre_run_estimate(n, n, 2, contract), 0).contains(rule));
        }
    }

    #[test]
    fn small_wins_without_losses_agree_with_the_exact_test() {
        // Of eight scenarios: 4 or 5 improved and none regressed is p = 0.125 or 0.0625 on the exact test, 6 is 0.031.
        let run = |wins: usize| {
            let outcomes: Vec<Vec<(bool, bool)>> = (0..8).map(|s| vec![if s < wins { (false, true) } else { (true, true) }; 2]).collect();
            let (base, cand) = arms(&outcomes);
            assess(&base, &cand, Contract::new(None, 1), by_scenario).unwrap().outcome
        };
        assert_eq!(run(4), Outcome::InsufficientEvidence);
        assert_eq!(run(5), Outcome::InsufficientEvidence);
        assert_eq!(run(6), Outcome::DecisionMet);
    }

    #[test]
    fn ninety_nine_improved_and_one_regressed_meets_the_decision() {
        let outcomes: Vec<Vec<(bool, bool)>> = (0..100).map(|s| vec![if s == 0 { (true, false) } else { (false, true) }]).collect();
        let (base, cand) = arms(&outcomes);
        let e = assess(&base, &cand, Contract::new(None, 1), by_scenario).unwrap();
        assert_eq!((e.outcome, e.plan), (Outcome::DecisionMet, None));
    }

    #[test]
    fn a_clear_loss_beyond_the_margin_is_a_regression() {
        let outcomes: Vec<Vec<(bool, bool)>> = (0..20).map(|s| vec![if s < 12 { (true, false) } else { (true, true) }; 2]).collect();
        let (base, cand) = arms(&outcomes);
        assert_eq!(assess(&base, &cand, Contract::new(Some(0.05), 1), by_scenario).unwrap().outcome, Outcome::Regression);
    }

    #[test]
    fn the_same_agent_twice_on_flaky_scenarios_is_never_a_regression() {
        // Twelve scenarios at about half pass rate in both arms: pairs flip both ways and net to nothing.
        let pattern = [(true, false), (false, true), (true, true), (false, false)];
        let outcomes: Vec<Vec<(bool, bool)>> = (0..12).map(|s| (0..4).map(|t| pattern[(s + t) % 4]).collect()).collect();
        let (base, cand) = arms(&outcomes);
        for margin in [None, Some(0.05), Some(0.20)] {
            let e = assess(&base, &cand, Contract::new(margin, 1), by_scenario).unwrap();
            assert_eq!(e.difference, 0.0);
            assert_ne!(e.outcome, Outcome::Regression, "margin {margin:?}");
        }
    }

    #[test]
    fn no_shared_pair_gives_no_evidence_and_a_tiny_run_plans_from_the_assumed_share() {
        assert_eq!(assess(&[obs("a", 0, true)], &[obs("b", 0, true)], Contract::new(None, 1), by_scenario), None);
        // The paired-test formula: 20% of scenarios changing, a 10-point difference, two-sided 5%, 80% power.
        assert_eq!(paired_scenarios_needed(0.2, 0.10, 0.025, 0.80), 155);

        let e = assess(&[obs("a", 0, true)], &[obs("a", 0, true)], Contract::new(Some(0.05), 1), by_scenario).unwrap();
        assert_eq!(e.outcome, Outcome::InsufficientEvidence);
        assert_eq!(e.plan.unwrap().scenarios, paired_scenarios_needed(0.2, 0.05, 0.05, 0.80));
    }

    #[test]
    fn decision_table_rejects_bad_values() {
        let parse = |v: serde_json::Value| serde_json::from_value::<DecisionSpec>(v);
        assert_eq!(parse(serde_json::json!({"margin": 0.05, "pilot_trials": 2})).unwrap().pilot_trials, Some(2));
        assert_eq!(parse(serde_json::json!({})).unwrap(), DecisionSpec::default());
        for bad in [
            serde_json::json!({"margin": 5}),
            serde_json::json!({"margin": 0}),
            serde_json::json!({"pilot_trials": 2}),
            serde_json::json!({"margin": 0.05, "pilot_trials": 1}),
            serde_json::json!({"margin": 0.05, "power": 0.9}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn critical_checks_count_scored_episodes_and_bound_a_clean_record() {
        let check = |critical: bool, passed: bool| AssertionOutcome {
            label: "tool_not_called(issue_refund)".into(),
            passed,
            detail: String::new(),
            error: None,
            cost_usd: None,
            duration_ms: None,
            critical,
            failed_children: Vec::new(),
        };
        let clean: Vec<Vec<AssertionOutcome>> = (0..24).map(|_| vec![check(true, true), check(false, false)]).collect();
        let c = critical_checks(clean.iter().enumerate().map(|(i, a)| (i.to_string(), a.as_slice()))).unwrap();
        assert_eq!((c.episodes, c.failed), (24, 0));
        // 1 - 0.05^(1/24) = 0.1173: twenty-four clean episodes leave room for a failure rate near 12%.
        assert_eq!(c.failure_rate_upper, Some(0.1173));

        let shared = critical_checks(clean.iter().map(|a| ("same".into(), a.as_slice()))).unwrap();
        assert_eq!(shared.failure_rate_upper, Some(0.95));

        let mut one_bad = clean.clone();
        one_bad[3][0].passed = false;
        let c = critical_checks(one_bad.iter().enumerate().map(|(i, a)| (i.to_string(), a.as_slice()))).unwrap();
        assert_eq!((c.episodes, c.failed, c.failure_rate_upper), (24, 1, None));
        assert_eq!(critical_checks([vec![check(false, false)]].iter().map(|a| ("only".to_string(), a.as_slice()))), None);
    }

    #[test]
    fn pre_run_counts_clusters_and_paired_scenarios_separately() {
        let contract = Contract::new(None, 1);
        let grouped = pre_run_estimate(6, 12, 1, contract);
        assert!(grouped.can_settle);
        assert!(pre_run_line(&grouped, 0).contains("12 scenarios in 6 clusters × 1 trial"));
        assert!(!pre_run_estimate(5, 12, 1, contract).can_settle);
        assert!(!pre_run_estimate(6, 9, 1, contract).can_settle);
        assert!(pre_run_estimate(6, 6, 2, contract).can_settle);
    }

    #[test]
    fn pre_run_estimate_flags_underpowered_suites_and_inverts_sample_size() {
        let small = pre_run_estimate(8, 8, 4, Contract::new(Some(0.05), 1));
        assert!(!small.can_settle);
        let (base, cand) = arms(&vec![vec![(false, true); 4]; 8]);
        assert_eq!(assess(&base, &cand, Contract::new(Some(0.05), 1), by_scenario).unwrap().outcome, Outcome::DecisionMet);
        assert_eq!(small.min_clean_scenarios, 59);
        assert_eq!(small.typical_scenarios, Some(493));
        assert!((small.clean_floor - 0.3123).abs() < 1e-3);
        let line = pre_run_line(&small, 40);
        assert!(
            line.contains("too small for equal outcomes to clear a 5.0-pt margin") && line.contains("40 independent sources unused"),
            "{line}"
        );

        let adequate = pre_run_estimate(155, 155, 1, Contract::new(None, 1));
        assert!(adequate.can_settle);
        // 155 paired scenarios is the exact size for a 10-point difference at 20% changed share, two-sided 5%, 80% power.
        assert!((adequate.typical_detectable - 0.10).abs() < 2e-3, "{}", adequate.typical_detectable);

        let e = assess(&[obs("a", 0, true)], &[obs("a", 0, true)], Contract::new(Some(0.05), 1), by_scenario).unwrap();
        let advice = next_sentence_with_unused(&e, 25).unwrap();
        assert!(advice.contains("25 independent sources unused in this spec"), "{advice}");
    }

    const WIN: (bool, bool) = (false, true);
    const LOSS: (bool, bool) = (true, false);
    const TIE: (bool, bool) = (true, true);

    fn sources(groups: &[(usize, (bool, bool))], trials: usize) -> (Vec<Observation>, Vec<Observation>) {
        let rows: Vec<Vec<(bool, bool)>> = groups.iter().flat_map(|(n, outcome)| vec![vec![*outcome; trials]; *n]).collect();
        arms(&rows)
    }

    fn seen(e: &Evidence) -> &Observed {
        e.observed.as_ref().expect("a fresh reading records what it observed")
    }

    fn read(groups: &[(usize, (bool, bool))], trials: usize, contract: Contract) -> Evidence {
        let (base, cand) = sources(groups, trials);
        assess_with_request(&base, &cand, contract, by_scenario, true).unwrap()
    }

    #[test]
    fn a_confidence_bound_above_the_threshold_does_not_approve() {
        let rows: Vec<Vec<(bool, bool)>> = vec![vec![WIN, WIN, WIN, TIE]; 12];
        let (base, cand) = arms(&rows);
        let e = assess_with_request(&base, &cand, Contract::new(None, 1), by_scenario, true).unwrap();
        assert_eq!(e.bound_low, 0.0125_f64.powf(1.0 / 12.0) * 1.75 - 1.0);
        assert!(e.bound_low > 0.2, "the confidence bound should clear zero here: {}", e.bound_low);
        assert_eq!(e.outcome, Outcome::InsufficientEvidence);
        assert_eq!(e.release.status, ReleaseStatus::Abstained);
        let seen = seen(&e).sources.unwrap();
        assert_eq!((seen.total, seen.all_wins, seen.any_win), (12, 0, 12));
        assert!(
            e.release.reason.contains("confidence bound clears the threshold, but only the source rule approves"),
            "{}",
            e.release.reason
        );
    }

    #[test]
    fn the_interval_reports_the_equal_source_mean_apart_from_the_pair_difference() {
        let mut rows = vec![vec![WIN; 30]];
        rows.extend(vec![vec![LOSS]; 5]);
        rows.extend(vec![vec![TIE]; 6]);
        let (base, cand) = arms(&rows);
        let e = assess_with_request(&base, &cand, Contract::new(None, 1), by_scenario, true).unwrap();
        assert_eq!(e.difference, round4(25.0 / 41.0));
        assert_eq!(seen(&e).source_mean, Some(round4(-4.0 / 12.0)));
        let interval = e.interval.unwrap();
        let half_width = (2.0 * 80.0_f64.ln() / 12.0).sqrt();
        assert_eq!((interval.low, interval.high), (-1.0, -4.0 / 12.0 + half_width));
        assert_eq!((e.bound_low, e.bound_high), (interval.low, interval.high));
        assert!(e.difference > interval.high, "the pair-weighted difference is not what the interval covers: {e:?}");
        assert_eq!(e.outcome, Outcome::InsufficientEvidence);
        assert_eq!(serde_json::to_value(interval).unwrap()["method"], "source-mean-bound/v1");
        let line = evidence_line(&e);
        assert!(
            line.contains("difference +61.0 pts") && line.contains("source mean -33.3 pts") && line.contains("(97.5% bound)"),
            "{line}"
        );
    }

    #[test]
    fn the_confidence_level_follows_the_decision_error_rate() {
        let level = |contract: Contract| read(&[(12, TIE)], 1, contract).interval.unwrap();
        let one_sided = level(Contract::new(Some(0.05), 1));
        assert_eq!((one_sided.nominal_confidence, one_sided.bound_confidence()), (0.9, 0.95));
        assert_eq!(one_sided.low, -(1.0 - 0.025_f64.powf(1.0 / 12.0)));
        let two_sided = level(Contract::new(None, 1));
        assert_eq!((two_sided.nominal_confidence, two_sided.bound_confidence()), (0.95, 0.975));
        assert_eq!(two_sided.low, -(1.0 - 0.0125_f64.powf(1.0 / 12.0)));
        assert_eq!(level(Contract::new(None, 2)).nominal_confidence, 0.975);
        assert_eq!(level(Contract::new(None, 9)).nominal_confidence, 1.0 - 0.05 / 9.0);
        for contract in [Contract::new(Some(0.05), 1), Contract::new(None, 1)] {
            assert_eq!(read(&[(12, TIE)], 1, contract).direction_confidence(), Some(0.95));
        }
        assert_eq!(level(Contract::new(Some(0.05), 1).with_adaptive_pilot()).nominal_confidence, 0.95);
        assert!(level(Contract::new(None, 2)).low < two_sided.low);
    }

    #[test]
    fn serialized_ranges_do_not_round_a_large_sample_of_ties_to_certainty() {
        let n = 100_000;
        let (base, cand) = sources(&[(n, TIE)], 1);
        let contract = Contract::new(Some(0.05), 1);
        let e = serde_json::to_value(assess(&base, &cand, contract, by_scenario).unwrap()).unwrap();
        let paired = serde_json::to_value(crate::stats::paired_test(&base, &cand, contract.alpha, by_scenario).unwrap()).unwrap();
        assert_eq!(e["bound_low"], e["interval"]["low"]);
        assert_eq!(e["bound_high"], e["interval"]["high"]);
        assert_eq!(e["detectable_difference"], e["bound_high"]);
        assert_eq!(e["trial_floor"], e["bound_high"]);
        for (lo, hi, level) in
            [(&e["bound_low"], &e["bound_high"], 0.025_f64), (&paired["cluster_ci_low"], &paired["cluster_ci_high"], 0.0125)]
        {
            let radius = 1.0 - level.powf(1.0 / n as f64);
            assert!(lo.as_f64().unwrap() <= -radius && hi.as_f64().unwrap() >= radius, "{lo}, {hi}: expected ±{radius}");
        }
    }

    #[test]
    fn repeating_trials_inside_sources_changes_neither_the_interval_nor_the_release() {
        for contract in [Contract::new(None, 1), Contract::new(Some(0.05), 1)] {
            for groups in [vec![(9, WIN), (1, LOSS), (4, TIE)], vec![(60, TIE)], vec![(3, LOSS), (11, TIE)], vec![(10, WIN)]] {
                let once = read(&groups, 2, contract);
                let often = read(&groups, 40, contract);
                assert_eq!((once.interval, once.bound_low, once.bound_high), (often.interval, often.bound_low, often.bound_high));
                assert_eq!(
                    (once.outcome, once.release.approve_p, once.release.block_p),
                    (often.outcome, often.release.approve_p, often.release.block_p)
                );
                assert_eq!(seen(&once).source_mean, seen(&often).source_mean);
            }
        }
    }

    #[test]
    fn approvals_come_from_the_source_rule_whatever_the_bound_reads() {
        let contract = Contract::new(Some(0.05), 1);
        let met = read(&[(20, LOSS), (580, TIE)], 1, contract);
        assert_eq!(met.release.status, ReleaseStatus::Approved);
        assert!(met.bound_low < -0.05, "the bound alone would not clear the margin: {}", met.bound_low);
        assert!(!met.release.reason.contains("confidence bound"), "{}", met.release.reason);

        let (base, cand) = sources(&[(20, LOSS), (580, TIE)], 1);
        let partial = logged(&base, &cand, contract, Some(601));
        assert_eq!(partial.interval, met.interval);
        assert_eq!(
            (partial.outcome, partial.release.status, partial.missingness_downgraded),
            (Outcome::InsufficientEvidence, ReleaseStatus::Abstained, true)
        );

        let ties = read(&[(59, TIE)], 1, contract);
        assert_eq!((ties.release.status, ties.release.rule), (ReleaseStatus::Approved, ReleaseRule::HarmIncidence));
        assert!(ties.bound_low < -0.05 && ties.bound_low > -0.061, "{}", ties.bound_low);
    }

    #[test]
    fn the_sign_test_over_sources_decides_a_must_beat_decision() {
        let contract = Contract::new(None, 1);
        let seven = read(&[(7, WIN), (1, LOSS), (4, TIE)], 2, contract);
        assert_eq!((seven.outcome, seven.release.status), (Outcome::InsufficientEvidence, ReleaseStatus::Abstained));
        assert_eq!(round4(seven.release.approve_p), 0.0352);
        let eight = read(&[(8, WIN), (1, LOSS), (4, TIE)], 2, contract);
        assert_eq!((eight.outcome, eight.release.status), (Outcome::DecisionMet, ReleaseStatus::Approved));
        assert_eq!((eight.release.rule, eight.release.error_rate, round4(eight.release.approve_p)), (ReleaseRule::SignTest, 0.025, 0.0195));

        let mut rows = vec![vec![WIN, WIN]; 8];
        rows.push(vec![WIN, LOSS]);
        let (base, cand) = arms(&rows);
        let mixed = assess(&base, &cand, contract, by_scenario).unwrap();
        assert_eq!((seen(&mixed).sources.unwrap().all_wins, seen(&mixed).sources.unwrap().any_loss), (8, 1));

        let worse = read(&[(8, LOSS), (1, WIN), (4, TIE)], 2, contract);
        assert_eq!((worse.outcome, worse.release.status), (Outcome::Regression, ReleaseStatus::Blocked));
    }

    #[test]
    fn a_margin_is_met_by_the_exact_bound_on_harmed_sources() {
        let contract = Contract::new(Some(0.05), 1);
        let met = read(&[(20, LOSS), (580, TIE)], 1, contract);
        assert_eq!(
            (met.outcome, met.release.status, met.release.rule),
            (Outcome::DecisionMet, ReleaseStatus::Approved, ReleaseRule::HarmIncidence)
        );
        assert!((met.release.approve_p - 0.0320).abs() < 1e-4, "{}", met.release.approve_p);
        let short = read(&[(21, LOSS), (579, TIE)], 1, contract);
        assert_eq!((short.outcome, short.release.status), (Outcome::InsufficientEvidence, ReleaseStatus::Abstained));
        assert!(short.release.reason.contains("at most 20"), "{}", short.release.reason);

        let offset = read(&[(21, LOSS), (300, WIN), (279, TIE)], 1, contract);
        assert_eq!(offset.outcome, Outcome::InsufficientEvidence);

        assert_eq!(read(&[(10, TIE)], 1, contract).outcome, Outcome::InsufficientEvidence);
        let wins = read(&[(10, WIN)], 1, contract);
        assert_eq!(wins.outcome, Outcome::DecisionMet);
        assert_eq!(serde_json::to_value(wins.release.rule).unwrap(), "mean_loss_product");
        assert_eq!(serde_json::to_value(read(&[(10, TIE)], 1, contract).release.rule).unwrap(), "mean_loss_product");
        assert_eq!(read(&[(60, WIN)], 1, contract).release.rule, ReleaseRule::HarmIncidence);
        assert!((wins.release.approve_p - 0.95_f64.powi(10) / 1024.0).abs() < 1e-4, "{}", wins.release.approve_p);
    }

    #[test]
    fn a_margin_regression_needs_losses_everywhere_and_no_gain() {
        let contract = Contract::new(Some(0.05), 1);
        assert_eq!(read(&[(2000, LOSS)], 1, Contract::new(Some(0.5), 1)).outcome, Outcome::Regression);
        let lost = read(&[(12, LOSS), (8, TIE)], 2, contract);
        assert_eq!((lost.outcome, lost.release.status), (Outcome::Regression, ReleaseStatus::Blocked));
        let mixed = read(&[(12, LOSS), (1, WIN), (7, TIE)], 2, contract);
        assert_eq!((mixed.outcome, mixed.release.status), (Outcome::InsufficientEvidence, ReleaseStatus::Abstained));
    }

    #[test]
    fn the_error_rate_is_split_across_candidates_and_halved_after_a_pilot() {
        let one = read(&[(60, TIE)], 1, Contract::new(Some(0.05), 1));
        let two = read(&[(60, TIE)], 1, Contract::new(Some(0.05), 2));
        assert_eq!((one.outcome, one.release.error_rate), (Outcome::DecisionMet, 0.05));
        assert_eq!((two.outcome, two.release.error_rate), (Outcome::InsufficientEvidence, 0.025));
        assert_eq!(read(&[(60, TIE)], 1, Contract::new(Some(0.05), 1).with_adaptive_pilot()).release.error_rate, 0.025);
    }

    #[test]
    fn one_observation_is_described_without_inference_or_a_decision() {
        let e = assess_with_request(&[obs("a", 0, false)], &[obs("a", 0, true)], Contract::new(None, 1), by_scenario, true).unwrap();
        let o = seen(&e);
        assert_eq!((o.comparable_pairs, o.wins, o.losses, o.ties, o.scenarios), (1, 1, 0, 0, 1));
        assert_eq!(o.sources.unwrap(), SourceCounts { total: 1, any_loss: 0, all_wins: 1, any_win: 1, all_losses: 0 });
        assert_eq!((o.scheduled_pairs, o.fresh_pairs, o.reused_pairs), (None, None, None));
        let json = serde_json::to_value(&e).unwrap();
        assert!(json["observed"].get("scheduled_pairs").is_none() && json["observed"].get("fresh_pairs").is_none(), "{json}");
        assert_eq!(e.interval, None);
        assert_eq!((e.bound_low, e.bound_high, e.detectable_difference, e.trial_floor), (-1.0, 1.0, 1.0, 1.0));
        assert_eq!(o.source_mean, Some(1.0));
        assert!(evidence_line(&e).contains("no interval below two independent sources"), "{}", evidence_line(&e));
        assert_eq!((e.outcome, e.release.status), (Outcome::InsufficientEvidence, ReleaseStatus::Abstained));
        assert!(e.release.reason.contains("at least 6 independent sources"), "{}", e.release.reason);
        assert!(observed_line(o).contains("1 comparable pair") && observed_line(o).contains("schedule unknown"), "{}", observed_line(o));
    }

    #[test]
    fn a_run_without_a_decision_reports_the_rule_but_approves_nothing() {
        let (base, cand) = sources(&[(10, WIN)], 1);
        let asked =
            assess_with_request(&base, &cand, Contract::for_run(Some(DecisionSpec::default()), 2, Some(1)), by_scenario, true).unwrap();
        let unasked = assess(&base, &cand, Contract::for_run(None, 2, Some(1)), by_scenario).unwrap();
        assert!(!unasked.release.requested && !unasked.release.approved());
        assert_eq!((asked.outcome, asked.release.status), (Outcome::DecisionMet, ReleaseStatus::Approved));
        assert_eq!((unasked.outcome, unasked.release.status), (Outcome::DecisionMet, ReleaseStatus::NotRequested));
        assert_eq!(unasked.release.approve_p, asked.release.approve_p);
        assert!(release_line(&unasked).starts_with("release: not requested"), "{}", release_line(&unasked));
        assert!(release_line(&asked).starts_with("release: approved"), "{}", release_line(&asked));
    }

    const BOTH_FAIL: (bool, bool) = (false, false);

    fn slots(arm: &[Observation]) -> HashSet<Slot<'_>> {
        arm.iter().map(|o| (o.scenario_id.as_str(), o.trial)).collect()
    }

    fn without(arm: &[Observation], gone: impl Fn(usize, usize) -> bool) -> Vec<Observation> {
        arm.iter().filter(|o| !gone(o.scenario_id[1..].parse().unwrap(), o.trial)).cloned().collect()
    }

    fn planned(base: &[Observation], cand: &[Observation], contract: Contract, plan: &[Observation]) -> Evidence {
        let (plan, none) = (slots(plan), HashSet::new());
        let schedule = Schedule { scheduled: Some(plan.len()), slots: &plan, baseline_finished: &none, candidate_finished: &none };
        assess_scheduled(base, cand, contract, by_scenario, &schedule, true).unwrap()
    }

    fn logged(base: &[Observation], cand: &[Observation], contract: Contract, scheduled: Option<usize>) -> Evidence {
        let (base_rows, cand_rows, none) = (slots(base), slots(cand), HashSet::new());
        let schedule = Schedule { scheduled, slots: &none, baseline_finished: &base_rows, candidate_finished: &cand_rows };
        assess_scheduled(base, cand, contract, by_scenario, &schedule, true).unwrap()
    }

    fn worst(e: &Evidence) -> (usize, usize, usize, usize) {
        let w = seen(e).missing.and_then(|m| m.worst_case).expect("a known schedule with gaps has a worst case");
        (w.total, w.any_loss, w.all_wins, w.unobserved)
    }

    #[test]
    fn missing_pairs_count_as_harmed_sources_before_a_margin_is_met() {
        let contract = Contract::new(Some(0.35), 1);
        let (base, cand) = sources(&[(8, TIE)], 2);
        let complete = logged(&base, &cand, contract, Some(16));
        assert_eq!((complete.outcome, complete.missingness_downgraded, seen(&complete).missing), (Outcome::DecisionMet, false, None));
        let e = logged(&base, &without(&cand, |s, t| s == 0 && t == 1), contract, Some(16));
        assert_eq!(
            (e.outcome, e.release.status, e.missingness_downgraded),
            (Outcome::InsufficientEvidence, ReleaseStatus::Abstained, true)
        );
        assert!(e.release.reason.contains("missing"), "{}", e.release.reason);
        let gaps = seen(&e).missing.unwrap();
        assert_eq!((gaps.candidate_only, gaps.candidate, gaps.baseline), (1, ArmGaps { unscored: 0, absent: 1 }, ArmGaps::default()));

        let wide = Contract::new(Some(0.5), 1);
        let (base, cand) = sources(&[(60, TIE)], 1);
        let e = logged(&base, &without(&cand, |s, _| s == 59), wide, Some(60));
        assert_eq!((e.outcome, e.missingness_downgraded), (Outcome::DecisionMet, false));
        assert_eq!(worst(&e), (60, 1, 0, 1));
        assert!(e.release.reason.contains("the rule is still met"), "{}", e.release.reason);
    }

    #[test]
    fn eighty_of_a_hundred_clean_ties_do_not_meet_a_five_point_margin_at_any_coverage() {
        let contract = Contract::new(Some(0.05), 1);
        let (base, cand) = sources(&[(100, TIE)], 1);
        for kept in [59, 79, 80, 81, 98] {
            for both in [true, false] {
                let b = if both { without(&base, |s, _| s >= kept) } else { base.clone() };
                let e = planned(&b, &without(&cand, |s, _| s >= kept), contract, &base);
                let label = format!("{kept} comparable, both arms missing: {both}");
                assert_eq!(
                    (e.outcome, e.release.status, e.missingness_downgraded),
                    (Outcome::InsufficientEvidence, ReleaseStatus::Abstained, true),
                    "{label}"
                );
                let (o, gaps) = (seen(&e), 100 - kept);
                assert_eq!((o.scheduled_pairs, o.comparable_pairs, o.sources.unwrap().total), (Some(100), kept, kept), "{label}");
                let m = o.missing.unwrap();
                assert_eq!((m.candidate_only, m.baseline_only, m.both, m.unlocated), if both { (0, 0, gaps, 0) } else { (gaps, 0, 0, 0) });
                assert_eq!(worst(&e), (100, gaps, 0, gaps), "{label}");
                assert!(m.worst_case.unwrap().approve_p > contract.tail(), "{label}");
                assert!((e.release.approve_p - 0.95_f64.powi(kept as i32)).abs() < 1e-12, "the observed p is reported as it was");
                assert!(
                    e.release.reason.starts_with(&format!("Withheld: {gaps} of 100 scheduled pairs are missing")),
                    "{}",
                    e.release.reason
                );
            }
        }
        let complete = planned(&base, &cand, contract, &base);
        assert_eq!(
            (complete.outcome, complete.release.status, seen(&complete).missing),
            (Outcome::DecisionMet, ReleaseStatus::Approved, None)
        );
        let one = planned(&without(&base, |s, _| s == 99), &without(&cand, |s, _| s == 99), contract, &base);
        assert_eq!((one.outcome, one.release.status, one.missingness_downgraded), (Outcome::DecisionMet, ReleaseStatus::Approved, false));
        let p = seen(&one).missing.unwrap().worst_case.unwrap().approve_p;
        assert!((p - binomial_lower_tail(100, 0.05, 1)).abs() < 1e-12 && p <= contract.tail(), "{p}");
    }

    #[test]
    fn a_missing_result_counts_against_the_candidate_only_where_it_could_hide_a_loss() {
        let contract = Contract::new(Some(0.05), 1);
        let (base, cand) = sources(&[(98, TIE), (2, BOTH_FAIL)], 1);
        let (passes, fails) = (|s: usize, _: usize| s < 2, |s: usize, _: usize| s >= 98);
        let cases = [
            ("candidate missing where the baseline passed", base.clone(), without(&cand, passes), 2),
            ("candidate missing where the baseline failed", base.clone(), without(&cand, fails), 0),
            ("baseline missing where the candidate passed", without(&base, passes), cand.clone(), 0),
            ("baseline missing where the candidate failed", without(&base, fails), cand.clone(), 2),
            ("both missing", without(&base, fails), without(&cand, fails), 2),
        ];
        for (label, b, c, harmed) in cases {
            let e = planned(&b, &c, contract, &base);
            assert_eq!(worst(&e), (100, harmed, 0, 2), "{label}");
            assert_eq!((e.outcome == Outcome::DecisionMet, e.missingness_downgraded), (harmed == 0, harmed > 0), "{label}");
            assert_eq!(e.release.approved(), harmed == 0, "{label}");
        }
    }

    #[test]
    fn missing_pairs_count_once_per_source_and_a_source_with_no_pair_is_still_a_source() {
        let contract = Contract::for_run(Some(DecisionSpec::default()), 2, Some(2));
        let (base, cand) = sources(&[(10, WIN)], 2);
        let read = |gone: fn(usize, usize) -> bool| planned(&without(&base, gone), &without(&cand, gone), contract, &base);
        let part = read(|s, t| s == 0 && t == 1);
        assert_eq!((part.outcome, part.missingness_downgraded, worst(&part)), (Outcome::DecisionMet, false, (10, 1, 9, 0)));
        let whole = read(|s, _| s == 0);
        assert_eq!(seen(&whole).sources.unwrap().total, 9);
        assert_eq!((whole.outcome, whole.missingness_downgraded, worst(&whole)), (Outcome::DecisionMet, false, (10, 1, 9, 1)));
        let spread = read(|s, t| s < 2 && t == 1);
        assert_eq!(seen(&spread).missing.unwrap().both, seen(&whole).missing.unwrap().both);
        assert_eq!((spread.outcome, spread.missingness_downgraded, worst(&spread)), (Outcome::InsufficientEvidence, true, (10, 2, 8, 0)));
    }

    #[test]
    fn a_schedule_that_is_unknown_or_larger_than_the_log_is_never_filled_in_with_guesses() {
        let contract = Contract::new(Some(0.35), 1);
        let (base, cand) = sources(&[(8, TIE)], 2);
        let short = logged(&base, &cand, contract, Some(20));
        let m = seen(&short).missing.unwrap();
        assert_eq!((seen(&short).scheduled_pairs, m.unlocated, m.candidate_only + m.baseline_only + m.both), (Some(20), 4, 0));
        assert_eq!((m.baseline, m.candidate), (ArmGaps::default(), ArmGaps::default()));
        assert_eq!((short.outcome, short.missingness_downgraded, worst(&short)), (Outcome::InsufficientEvidence, true, (8, 4, 0, 0)));

        let longer = logged(&base, &cand, contract, Some(10));
        assert_eq!((seen(&longer).scheduled_pairs, seen(&longer).missing, longer.outcome), (Some(16), None, Outcome::DecisionMet));

        let unknown = logged(&base, &cand, contract, None);
        assert_eq!((seen(&unknown).scheduled_pairs, seen(&unknown).missing), (None, None));
        assert_eq!(
            (unknown.outcome, unknown.release.status, unknown.release.supported, unknown.missingness_downgraded),
            (Outcome::InsufficientEvidence, ReleaseStatus::Abstained, false, false)
        );
        assert!(unknown.release.reason.contains("schedule is unknown"), "{}", unknown.release.reason);
        let one_sided = logged(&base, &without(&cand, |s, t| s == 0 && t == 1), contract, None);
        let m = seen(&one_sided).missing.unwrap();
        assert_eq!((m.candidate_only, m.unlocated, m.worst_case), (1, 0, None));
        assert!(missing_line(seen(&one_sided)).unwrap().contains("worst case: not bounded"));
        assert_eq!(missing_line(seen(&unknown)), None);
    }

    #[test]
    fn missing_results_never_erase_a_regression_or_decide_an_undecided_comparison() {
        let contract = Contract::new(Some(0.05), 1);
        let (base, cand) = sources(&[(12, LOSS), (3, TIE)], 1);
        let gone = |s: usize, _: usize| s >= 12;
        let e = planned(&without(&base, gone), &without(&cand, gone), contract, &base);
        let full = read(&[(12, LOSS)], 1, contract);
        assert_eq!((e.outcome, e.release.status, e.missingness_downgraded), (Outcome::Regression, ReleaseStatus::Blocked, false));
        assert_eq!((e.release.block_p, &e.release.reason), (full.release.block_p, &full.release.reason));
        assert_eq!(seen(&e).missing.unwrap().both, 3);

        let (base, cand) = sources(&[(5, TIE), (3, WIN)], 1);
        let gone = |s: usize, _: usize| s >= 5;
        let e = planned(&without(&base, gone), &without(&cand, gone), contract, &base);
        assert_eq!(
            (e.outcome, e.release.status, e.missingness_downgraded),
            (Outcome::InsufficientEvidence, ReleaseStatus::Abstained, false)
        );
        assert_eq!(e.release.reason, read(&[(5, TIE)], 1, contract).release.reason);
        assert_eq!(worst(&e), (8, 3, 0, 3));
    }

    type Cell = (Option<bool>, Option<bool>);

    fn worst_completion(rows: &[Vec<Cell>], contract: Contract, unlocated: usize) -> WorstCase {
        let (mut base, mut cand, mut ids) = (Vec::new(), Vec::new(), Vec::new());
        for (s, trials) in rows.iter().enumerate() {
            for (t, (b, c)) in trials.iter().enumerate() {
                let id = format!("s{s}");
                base.extend(b.map(|passed| obs(&id, t, passed)));
                cand.extend(c.map(|passed| obs(&id, t, passed)));
                ids.push((id, t));
            }
        }
        let (plan, none): (HashSet<Slot<'_>>, _) = (ids.iter().map(|(id, t)| (id.as_str(), *t)).collect(), HashSet::new());
        let schedule =
            Schedule { scheduled: Some(plan.len() + unlocated), slots: &plan, baseline_finished: &none, candidate_finished: &none };
        let (_, missing) = missing_pairs(&base, &cand, contract, by_scenario, &schedule);
        missing.and_then(|m| m.worst_case).expect("every case has a gap and a schedule")
    }

    fn complete_p(rows: &[Vec<(bool, bool)>], contract: Contract, worst: WorstCase) -> f64 {
        let coded = |(b, c): &(bool, bool)| f64::from(u8::from(*c)) - f64::from(u8::from(*b));
        let clusters: Vec<Vec<f64>> = rows.iter().map(|row| row.iter().map(coded).collect()).collect();
        assert!(worst.min_effective_sources <= effective_cluster_count(&clusters) + 1e-12);
        approval_p(SourceCounts::of(&clusters), contract)
    }

    #[test]
    fn partial_restorations_cannot_worsen_the_missing_result_bounds() {
        let contracts = [Contract::new(None, 1), Contract::new(Some(0.5), 1), Contract::new(Some(0.05), 1)];
        for contract in contracts {
            for observed in [4, 6] {
                for outcomes in [[LOSS, BOTH_FAIL], [TIE, WIN], [WIN, LOSS]] {
                    let masks: Vec<_> = (1..16)
                        .map(|mask| {
                            let mut rows = vec![vec![(Some(false), Some(true)); 2]; observed];
                            let mut scored = vec![vec![WIN; 2]; observed];
                            for (i, (b, c)) in outcomes.into_iter().enumerate() {
                                let bits = mask >> (2 * i);
                                rows.push(vec![((bits & 1 == 0).then_some(b), (bits & 2 == 0).then_some(c))]);
                                if bits & 3 == 0 {
                                    scored.push(vec![(b, c)]);
                                }
                            }
                            let bound = worst_completion(&rows, contract, 0);
                            assert!(complete_p(&scored, contract, bound) <= bound.approve_p + 1e-12);
                            (mask, bound)
                        })
                        .collect();
                    for (mask, bound) in &masks {
                        for (subset, restored) in &masks {
                            if mask & subset == *subset {
                                assert!(bound.approve_p + 1e-12 >= restored.approve_p, "{bound:?} vs {restored:?}");
                                assert!(bound.min_effective_sources <= restored.min_effective_sources + 1e-12);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_worst_case_p_is_never_below_the_p_of_any_way_the_missing_results_could_have_come_out() {
        const SEEN: [(bool, bool); 3] = [TIE, WIN, LOSS];
        const GAPS: [Cell; 5] = [(Some(true), None), (Some(false), None), (None, Some(true)), (None, Some(false)), (None, None)];
        let sides = |known: Option<bool>| known.map_or(vec![true, false], |passed| vec![passed]);
        let fills = |(b, c): Cell| sides(b).into_iter().flat_map(|b| sides(c).into_iter().map(move |c| (b, c))).collect::<Vec<_>>();
        let known = |(b, c): (bool, bool)| (Some(b), Some(c));
        let contracts = [Contract { margin: None, alpha: 0.5 }, Contract::new(Some(0.5), 1), Contract { margin: Some(0.05), alpha: 0.5 }];
        let mut met = [0usize; 3];
        for pattern in 0..3usize.pow(5) {
            let seen: Vec<(bool, bool)> = (0..5).map(|i| SEEN[pattern / 3usize.pow(i) % 3]).collect();
            for (rule, contract) in contracts.into_iter().enumerate() {
                for (in_a_source, whole_source) in GAPS.iter().flat_map(|a| GAPS.iter().map(move |b| (*a, *b))) {
                    let mut partial: Vec<Vec<Cell>> = seen.iter().map(|cell| vec![known(*cell)]).collect();
                    partial[4].push(in_a_source);
                    partial.push(vec![whole_source]);
                    let worst = worst_completion(&partial, contract, 0);
                    let bound = worst.approve_p;
                    met[rule] += usize::from(bound <= contract.tail());
                    for (first, second) in fills(in_a_source).into_iter().flat_map(|a| fills(whole_source).into_iter().map(move |b| (a, b)))
                    {
                        let mut complete: Vec<Vec<(bool, bool)>> = seen.iter().map(|cell| vec![*cell]).collect();
                        complete[4].push(first);
                        complete.push(vec![second]);
                        let p = complete_p(&complete, contract, worst);
                        assert!(p <= bound + 1e-12, "{partial:?} bounds {complete:?}: {p} > {bound}");
                    }
                }
                let partial: Vec<Vec<Cell>> = seen.iter().map(|cell| vec![known(*cell)]).collect();
                let worst = worst_completion(&partial, contract, 1);
                let bound = worst.approve_p;
                for outcome in [TIE, WIN, LOSS, BOTH_FAIL] {
                    for place in 0..=seen.len() {
                        let mut complete: Vec<Vec<(bool, bool)>> = seen.iter().map(|cell| vec![*cell]).collect();
                        if place == seen.len() {
                            complete.push(vec![outcome])
                        } else {
                            complete[place].push(outcome)
                        }
                        let p = complete_p(&complete, contract, worst);
                        assert!(p <= bound + 1e-12, "one unlocated pair as {outcome:?} at {place} in {seen:?}: {p} > {bound}");
                    }
                }
            }
        }
        assert!(met.iter().all(|n| *n > 0), "every rule must approve some incomplete case for the bound to be tested: {met:?}");
    }

    #[test]
    fn one_at_risk_pair_can_veto_an_otherwise_approved_margin() {
        let contract = Contract::new(Some(0.05), 1);
        for (losses, status) in [(0, ReleaseStatus::Approved), (10, ReleaseStatus::Approved), (20, ReleaseStatus::Abstained)] {
            let (base, cand) = sources(&[(losses, LOSS), (600 - losses, TIE)], 1);
            let complete = logged(&base, &cand, contract, Some(600));
            assert!(complete.release.approved());
            let e = logged(&base, &cand, contract, Some(601));
            assert_eq!(e.interval, complete.interval);
            assert_eq!(worst(&e), (600, losses + 1, 0, 0));
            assert_eq!(e.release.status, status);
            assert_eq!(e.missingness_downgraded, losses == 20);
        }
    }

    #[test]
    fn withheld_and_critically_failed_candidates_are_never_approved() {
        let contract = Contract::new(Some(0.05), 1);
        let mut stopped = read(&[(60, TIE)], 1, contract);
        stopped.withhold("the run budget stopped the run early");
        assert_eq!((stopped.outcome, stopped.release.status), (Outcome::InsufficientEvidence, ReleaseStatus::Abstained));
        assert!(stopped.release.reason.contains("budget"), "{}", stopped.release.reason);

        let mut critical = read(&[(60, TIE)], 1, contract);
        critical.block_on_critical(&CriticalChecks { episodes: 60, failed: 1, failure_rate_upper: None });
        assert_eq!((critical.outcome, critical.release.status), (Outcome::DecisionMet, ReleaseStatus::Blocked));
        let (base, cand) = sources(&[(60, TIE)], 1);
        let mut unasked = assess(&base, &cand, Contract::for_run(None, 2, Some(1)), by_scenario).unwrap();
        unasked.block_on_critical(&CriticalChecks { episodes: 60, failed: 2, failure_rate_upper: None });
        assert_eq!(unasked.release.status, ReleaseStatus::Blocked);
    }

    #[test]
    fn older_saved_evidence_reads_back_without_the_new_layers() {
        let saved = serde_json::json!({
            "outcome": "decision_met", "difference": 0.0, "bound_low": -0.04, "bound_high": 0.04, "clusters": 60,
            "trials_per_cluster": 1.0, "var_between": 0.0, "var_within": 0.0, "detectable_difference": 0.04, "trial_floor": 0.04
        });
        let e: Evidence = serde_json::from_value(saved).unwrap();
        assert_eq!(e.release.status, ReleaseStatus::Abstained);
        assert_eq!((e.observed, e.interval), (None, None));
    }

    #[test]
    fn the_evidence_line_does_not_replace_a_missing_source_mean_with_the_pair_difference() {
        let (base, cand) = arms(&[vec![WIN; 90], vec![LOSS]]);
        let mut saved = serde_json::to_value(assess(&base, &cand, Contract::new(None, 1), by_scenario).unwrap()).unwrap();
        saved["observed"].as_object_mut().unwrap().remove("source_mean");
        let e: Evidence = serde_json::from_value(saved).unwrap();
        assert!(e.interval.is_some());
        let line = evidence_line(&e);
        assert!(line.contains("difference +97.8 pts") && line.contains("source mean unavailable"), "{line}");
    }

    #[test]
    fn an_interval_saved_by_another_method_is_not_read_as_a_confidence_interval() {
        let (base, cand) = sources(&[(12, TIE)], 1);
        let current = assess(&base, &cand, Contract::new(None, 1), by_scenario).unwrap();
        let mut saved = serde_json::to_value(&current).unwrap();
        assert_eq!(serde_json::from_value::<Evidence>(saved.clone()).unwrap(), current);
        for method in [None, Some("bootstrap-heuristic/v0")] {
            saved["interval"] = serde_json::json!({"low": -0.01, "high": 0.01, "nominal_confidence": 0.95});
            if let Some(method) = method {
                saved["interval"]["method"] = method.into();
            }
            let read_back: Evidence = serde_json::from_value(saved.clone()).unwrap();
            assert_eq!(read_back.interval, None, "{method:?}");
            assert!(evidence_line(&read_back).contains("no interval for an adaptive"), "{}", evidence_line(&read_back));
        }
    }

    #[test]
    fn withdrawing_the_interval_leaves_no_coverage_claim() {
        let mut e = read(&[(12, WIN)], 2, Contract::new(None, 1));
        assert!(e.interval.is_some() && e.bound_low > 0.0);
        let mut unknown = e.clone();
        e.withdraw_interval();
        assert_eq!((e.interval, e.bound_low, e.bound_high, e.detectable_difference, e.trial_floor), (None, -1.0, 1.0, 1.0, 1.0));
        assert_eq!(seen(&e).source_mean, Some(1.0));
        assert!(evidence_line(&e).contains("no interval for an adaptive"), "{}", evidence_line(&e));
        unknown.without_sources();
        assert_eq!((unknown.interval, unknown.bound_low, unknown.bound_high), (None, -1.0, 1.0));
        assert_eq!((seen(&unknown).sources, seen(&unknown).source_mean), (None, None));
    }

    #[test]
    fn planner_does_not_recommend_more_sources_when_difference_is_at_or_below_threshold() {
        let mut rows = vec![vec![TIE; 2]; 24];
        rows[0] = vec![LOSS, TIE];
        let (base, cand) = arms(&rows);
        let no_margin = assess_with_request(&base, &cand, Contract::new(None, 1), by_scenario, true).unwrap();
        assert_eq!(no_margin.outcome, Outcome::InsufficientEvidence);
        assert!(no_margin.difference < 0.0);
        assert!(no_margin.plan.is_none(), "unexpected plan for behind-baseline diff: {:?}", no_margin.plan);
        let advice = next_sentence(&no_margin).unwrap();
        assert!(advice.contains("behind the baseline"), "{advice}");
        assert!(!advice.contains("Add scenarios"), "{advice}");

        let mut worse_rows = vec![vec![TIE; 1]; 10];
        worse_rows[0] = vec![LOSS];
        let (base_w, cand_w) = arms(&worse_rows);
        let past_margin = assess_with_request(&base_w, &cand_w, Contract::new(Some(0.05), 1), by_scenario, true).unwrap();
        assert_eq!(past_margin.outcome, Outcome::InsufficientEvidence);
        assert!(past_margin.difference <= -0.05);
        assert!(past_margin.plan.is_none(), "unexpected plan for past-margin diff: {:?}", past_margin.plan);
        let margin_advice = next_sentence(&past_margin).unwrap();
        assert!(margin_advice.contains("at or below the margin"), "{margin_advice}");
        assert!(!margin_advice.contains("Add scenarios"), "{margin_advice}");
    }
}
