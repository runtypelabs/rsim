use super::exact;
use super::population::{Guarantee, MARGIN, Mode, Population, REGIMES, Regime, Truth};
use super::procedure::{Design, Label, Procedure, Reading, arms, source_of};
use super::reference::{self, Claim, Verdict, binomial_cdf, binomial_masses, binomial_sf};
use super::report::{
    CellResult, Check, ControlResult, Coverage, CoverageSide, DETECTION_POWER, ExactResult, POWER_FLOOR, PathCoverage, Policy, Rate,
    RegimeSummary, SUITE_FALSE_ALARM, Summary, Tier, VALIDATION_SCHEMA, ValidationConfig, ValidationReport,
};
use crate::comparison::run_release;
use crate::evidence::{Evidence, ReleaseStatus};
use crate::stats::{Observation, VariantComparison, paired_metric_diff};
use rand::SeedableRng;
use rand::rngs::StdRng;
use std::sync::atomic::{AtomicUsize, Ordering};

const CONTROL_SOURCES: usize = 60;

pub(crate) fn parallel_map<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(1, std::num::NonZero::get).min(items.len().max(1));
    let mut done: Vec<(usize, R)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    while let Some((index, item)) = Some(next.fetch_add(1, Ordering::Relaxed)).and_then(|i| Some((i, items.get(i)?))) {
                        mine.push((index, work(item)));
                    }
                    mine
                })
            })
            .collect();
        handles.into_iter().flat_map(|handle| handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
    });
    done.sort_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, result)| result).collect()
}

pub(crate) fn detectable_rate(replications: usize, allowed: f64, level: f64) -> f64 {
    let masses = binomial_masses(replications, allowed);
    let mut beyond = 0.0;
    let mut critical = None;
    for count in (0..=replications).rev() {
        beyond += masses[count];
        if beyond >= level {
            break;
        }
        critical = Some(count);
    }
    let Some(critical) = critical else { return 1.0 };
    let (mut low, mut high) = (allowed, 1.0);
    for _ in 0..40 {
        let middle = f64::midpoint(low, high);
        if binomial_sf(replications, critical, middle) < DETECTION_POWER { low = middle } else { high = middle }
    }
    high
}

fn rate_check(name: &str, rule: &str, count: usize, replications: usize, bound: f64, p_value: f64, level: f64) -> Check {
    Check {
        name: name.into(),
        gating: true,
        passed: p_value >= level,
        rule: rule.into(),
        bound: Some(bound),
        observed: Some(count as f64 / replications.max(1) as f64),
        p_value: Some(p_value),
        detectable: None,
    }
}

pub(crate) fn at_most(name: &str, count: usize, replications: usize, allowed: f64, level: f64) -> Check {
    let p_value = binomial_sf(replications, count, allowed);
    Check {
        detectable: Some(detectable_rate(replications, allowed, level)),
        ..rate_check(name, "at_most", count, replications, allowed, p_value, level)
    }
}

pub(crate) fn at_least(name: &str, count: usize, replications: usize, floor: f64, level: f64) -> Check {
    rate_check(name, "at_least", count, replications, floor, binomial_cdf(replications, count, floor), level)
}

fn matches(name: &str, count: usize, replications: usize, expected: f64, level: f64) -> Check {
    let p_value = (2.0 * binomial_cdf(replications, count, expected).min(binomial_sf(replications, count, expected))).min(1.0);
    rate_check(name, "equals_reference", count, replications, expected, p_value, level)
}

pub(crate) struct CellSpec {
    pub id: String,
    pub regime: Regime,
    pub claim: Claim,
    pub sources: usize,
    pub effect: f64,
    pub population: Population,
    pub truth: Truth,
    pub nominal: f64,
    pub reference: Option<(f64, f64)>,
    pub labels: bool,
    pub bootstrap: bool,
}

impl CellSpec {
    fn claim_name(&self) -> String {
        if self.regime.mode == Mode::EarlyStop { "search".into() } else { self.claim.name() }
    }

    fn family_error_rate(&self) -> f64 {
        reference::tail(Claim::Within(MARGIN), self.regime.candidates, matches!(self.regime.mode, Mode::Pilot(_)))
    }
}

fn sizes(tier: Tier) -> &'static [usize] {
    if tier == Tier::Fast { &[12, 60] } else { &[12, 30, 60, 120] }
}

pub(crate) fn specs(config: &ValidationConfig) -> Vec<CellSpec> {
    let mut grid = Vec::new();
    for regime in REGIMES {
        for claim in regime.claims {
            for sources in sizes(config.tier) {
                grid.extend(regime.effects.of(config.tier == Tier::Extended).iter().map(|effect| (regime, *claim, *sources, *effect)));
            }
        }
    }
    parallel_map(&grid, |(regime, claim, sources, effect)| {
        let population = (regime.population)(*effect);
        let truth = population.truth(regime.trials);
        let nominal = reference::tail(*claim, regime.candidates, matches!(regime.mode, Mode::Pilot(_)));
        let reference = (regime.mode == Mode::Fixed && population.equal_complete_sources()).then(|| {
            let shares = [truth.harmed, truth.improved, truth.gained, truth.lost];
            reference::decision_probabilities(*claim, nominal, *sources, population.pairs_per_source(regime.trials), shares)
        });
        CellSpec {
            id: format!("{}/{}/sources={sources}/effect={effect:+.2}", regime.name, claim.name()),
            regime: *regime,
            claim: *claim,
            sources: *sources,
            effect: *effect,
            labels: claim == regime.claims.first().unwrap_or(claim),
            bootstrap: regime.name == "independent_bernoulli" && *claim == Claim::Better && *sources == sizes(config.tier)[0],
            population,
            truth,
            nominal,
            reference,
        }
    })
}

#[derive(Debug, Clone, Copy)]
enum Count {
    Approve,
    Regress,
    Pruned,
    NotIssued,
    MissLow,
    MissHigh,
    Better,
    Worse,
    Paired,
    FamilyAny,
    RunApproved,
    MetricMiss,
}

#[derive(Debug, Clone, Copy)]
enum Bar {
    AtMost(f64),
    AtLeast(f64),
    Matches(f64),
}

struct Planned {
    name: &'static str,
    count: Count,
    bar: Bar,
    gating: bool,
}

fn planned(spec: &CellSpec) -> Vec<Planned> {
    let (regime, truth, nominal) = (spec.regime, spec.truth, spec.nominal);
    let fixed = regime.guarantee == Guarantee::Fixed;
    let independent = spec.population.copies == 1;
    let family = spec.family_error_rate();
    let mut plans = Vec::new();
    let mut plan = |applies: bool, name: &'static str, count: Count, bar: Bar, gating: bool| {
        if applies {
            plans.push(Planned { name, count, bar, gating });
        }
    };
    let approval_is_false = truth.approval_is_false(spec.claim);
    if regime.mode == Mode::Fixed {
        plan(approval_is_false, "false_approval", Count::Approve, Bar::AtMost(nominal), independent);
        if let Some((approve, regress)) = spec.reference {
            plan(true, "matches_reference_approval", Count::Approve, Bar::Matches(approve), fixed);
            plan(true, "matches_reference_regression", Count::Regress, Bar::Matches(regress), fixed);
            plan(approve >= POWER_FLOOR, "power", Count::Approve, Bar::AtLeast(POWER_FLOOR), fixed);
            plan(regress >= POWER_FLOOR, "regression_power", Count::Regress, Bar::AtLeast(POWER_FLOOR), fixed);
        }
        let whole_family = nominal * regime.candidates as f64;
        plan(regime.candidates > 1 && approval_is_false, "family_false_approval", Count::FamilyAny, Bar::AtMost(whole_family), fixed);
        plan(regime.candidates > 1 && approval_is_false, "run_false_approval", Count::RunApproved, Bar::AtMost(whole_family), fixed);
    } else {
        plan(true, "approval_withheld", Count::Approve, Bar::AtMost(0.0), true);
        let prune_rate = 1.0 / reference::PRUNE_ODDS / regime.candidates as f64;
        plan(regime.mode == Mode::EarlyStop && truth.mean >= -1e-12, "false_prune", Count::Pruned, Bar::AtMost(prune_rate), true);
    }
    // INVARIANT: an adaptive design runs a data-dependent trial count, so only the mean null is defined for it.
    let regression_is_false = if regime.mode == Mode::Fixed {
        truth.regression_is_false(spec.claim)
    } else {
        truth.mean >= -spec.claim.margin().unwrap_or(0.0) - 1e-12
    };
    plan(regression_is_false, "false_regression", Count::Regress, Bar::AtMost(nominal), fixed);
    plan(fixed && regime.mode == Mode::Fixed, "interval_issued", Count::NotIssued, Bar::AtMost(0.0), true);
    plan(regime.mode == Mode::Fixed, "coverage_low", Count::MissLow, Bar::AtMost(nominal), fixed);
    plan(regime.mode == Mode::Fixed, "coverage_high", Count::MissHigh, Bar::AtMost(nominal), fixed);
    plan(spec.labels && truth.mean <= 1e-12, "label_false_better", Count::Better, Bar::AtMost(family), fixed);
    plan(spec.labels && truth.mean >= -1e-12, "label_false_worse", Count::Worse, Bar::AtMost(family), fixed);
    plan(
        spec.labels && regime.symmetric_at_zero && spec.effect == 0.0,
        "paired_false_difference",
        Count::Paired,
        Bar::AtMost(family),
        fixed,
    );
    plan(spec.bootstrap, "metric_interval_miss", Count::MetricMiss, Bar::AtMost(0.05), false);
    plans
}

#[derive(Debug, Clone, Default)]
struct Tally {
    replications: usize,
    approve: usize,
    regress: usize,
    pruned: usize,
    intervals: usize,
    miss_low: usize,
    miss_high: usize,
    width: f64,
    better: usize,
    worse: usize,
    paired: usize,
    family_any: usize,
    run_approved: usize,
    metric_intervals: usize,
    metric_miss: usize,
    episodes: f64,
    scheduled: f64,
}

fn row(name: &str, is_baseline: bool, evidence: Option<Evidence>) -> VariantComparison {
    VariantComparison {
        variant_id: name.to_string(),
        variant_name: name.to_string(),
        is_baseline,
        completed: 0,
        planned: 0,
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
        distinct_scenarios: 0,
        ungraded: 0,
        verdict: String::new(),
        total_cost_usd: 0.0,
        p50_latency_ms: 0,
        replay_metrics: None,
        unscorable: None,
        paired: None,
        trial_noise: None,
        metric_diffs: Vec::new(),
        evidence,
        critical: None,
        pass_all_trials_rate: None,
        guards: None,
        observed: None,
    }
}

pub(crate) fn run_status(readings: &[Reading]) -> ReleaseStatus {
    let candidates =
        readings.iter().enumerate().map(|(index, reading)| row(&format!("candidate-{index}"), false, reading.evidence.clone()));
    let rows: Vec<VariantComparison> = std::iter::once(row("baseline", true, None)).chain(candidates).collect();
    run_release(&rows, true, false).status
}

fn seed_of(seed: u64, id: &str) -> u64 {
    id.bytes().fold(seed ^ 0xCBF2_9CE4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3))
}

fn scores(arm: &[Observation]) -> Vec<(&str, f64)> {
    arm.iter().map(|o| (o.scenario_id.as_str(), o.score)).collect()
}

fn simulate(spec: &CellSpec, procedure: Procedure, replications: usize, seed: u64, every_reading: bool) -> Tally {
    let regime = spec.regime;
    let labels = spec.labels && every_reading;
    let design = Design { claim: spec.claim, candidates: regime.candidates, mode: regime.mode, trials: regime.trials, labels };
    let mut rng = StdRng::seed_from_u64(seed_of(seed, &spec.id));
    let mut tally = Tally { replications, ..Tally::default() };
    let mean = spec.truth.mean;
    for _ in 0..replications {
        let samples = spec.population.sample(spec.sources, regime.trials, regime.candidates, &mut rng);
        let readings: Vec<Reading> = samples.iter().map(|sample| procedure.read(sample, &design)).collect();
        let first = &readings[0];
        tally.approve += usize::from(first.verdict == Verdict::Approve);
        tally.regress += usize::from(first.verdict == Verdict::Regress);
        tally.pruned += usize::from(first.pruned);
        if let Some((low, high)) = first.interval {
            tally.intervals += 1;
            tally.miss_low += usize::from(low > mean + 1e-12);
            tally.miss_high += usize::from(high < mean - 1e-12);
            tally.width += high - low;
        }
        tally.better += usize::from(first.label == Label::Better);
        tally.worse += usize::from(first.label == Label::Worse);
        tally.paired += usize::from(matches!(
            first.paired,
            Some(crate::stats::PairedConclusion::CandidateBetter | crate::stats::PairedConclusion::BaselineBetter)
        ));
        if regime.candidates > 1 {
            tally.family_any += usize::from(readings.iter().any(|reading| reading.verdict == Verdict::Approve));
            tally.run_approved += usize::from(every_reading && run_status(&readings) == ReleaseStatus::Approved);
        }
        let scheduled: usize = samples[0].iter().map(|source| source.pairs(regime.trials).count()).sum();
        let candidate_pairs: usize = readings.iter().map(|reading| reading.pairs_run).sum();
        let baseline_pairs =
            if regime.mode == Mode::EarlyStop { scheduled } else { readings.iter().map(|r| r.pairs_run).max().unwrap_or(0) };
        tally.episodes += (baseline_pairs + candidate_pairs) as f64;
        tally.scheduled += (scheduled * (regime.candidates + 1)) as f64;
        if spec.bootstrap && every_reading {
            let seen = arms(&samples[0], regime.trials, false);
            let bounds = paired_metric_diff("pass", &scores(&seen.baseline), &scores(&seen.candidate), source_of)
                .and_then(|d| d.ci_low.zip(d.ci_high));
            if let Some((low, high)) = bounds {
                tally.metric_intervals += 1;
                tally.metric_miss += usize::from(low > mean + 5e-5 || high < mean - 5e-5);
            }
        }
    }
    tally
}

fn judge(spec: &CellSpec, tally: &Tally, level: f64) -> Vec<Check> {
    planned(spec)
        .into_iter()
        .map(|plan| {
            let (count, replications) = match plan.count {
                Count::Approve => (tally.approve, tally.replications),
                Count::Regress => (tally.regress, tally.replications),
                Count::Pruned => (tally.pruned, tally.replications),
                Count::NotIssued => (tally.replications - tally.intervals, tally.replications),
                Count::MissLow => (tally.miss_low, tally.replications),
                Count::MissHigh => (tally.miss_high, tally.replications),
                Count::Better => (tally.better, tally.replications),
                Count::Worse => (tally.worse, tally.replications),
                Count::Paired => (tally.paired, tally.replications),
                Count::FamilyAny => (tally.family_any, tally.replications),
                Count::RunApproved => (tally.run_approved, tally.replications),
                Count::MetricMiss => (tally.metric_miss, tally.metric_intervals),
            };
            let check = match plan.bar {
                Bar::AtMost(allowed) => at_most(plan.name, count, replications, allowed, level),
                Bar::AtLeast(floor) => at_least(plan.name, count, replications, floor, level),
                Bar::Matches(expected) => matches(plan.name, count, replications, expected, level),
            };
            Check { gating: plan.gating, ..check }
        })
        .collect()
}

fn result(spec: &CellSpec, tally: &Tally, level: f64) -> CellResult {
    let n = tally.replications;
    let rate = |count: usize| Rate::of(count, n);
    let share = |count: usize| count as f64 / n.max(1) as f64;
    let issued = tally.intervals;
    let side = |misses| CoverageSide { miss_given_issued: (issued > 0).then(|| Rate::of(misses, issued)), issued_and_miss: rate(misses) };
    let family = (spec.regime.candidates > 1).then_some(());
    CellResult {
        id: spec.id.clone(),
        regime: spec.regime.name.to_string(),
        guarantee: spec.regime.guarantee,
        claim: spec.claim_name(),
        sources: spec.sources,
        trials: spec.regime.trials,
        candidates: spec.regime.candidates,
        effect: spec.effect,
        truth: spec.truth,
        nominal: spec.nominal,
        replications: n,
        approve: rate(tally.approve),
        regress: rate(tally.regress),
        abstain: rate(n - tally.approve - tally.regress),
        pruned: (spec.regime.mode == Mode::EarlyStop).then(|| rate(tally.pruned)),
        family_any_approved: family.map(|()| rate(tally.family_any)),
        run_approved: family.map(|()| rate(tally.run_approved)),
        reference_approve: spec.reference.map(|(approve, _)| approve),
        reference_regress: spec.reference.map(|(_, regress)| regress),
        coverage: Some(Coverage {
            issued,
            replications: n,
            miss_low: side(tally.miss_low),
            miss_high: side(tally.miss_high),
            mean_width: (issued > 0).then(|| tally.width / issued as f64),
        }),
        label_better: spec.labels.then(|| share(tally.better)),
        label_worse: spec.labels.then(|| share(tally.worse)),
        paired_difference: spec.labels.then(|| share(tally.paired)),
        mean_episodes: tally.episodes / n.max(1) as f64,
        scheduled_episodes: tally.scheduled / n.max(1) as f64,
        checks: judge(spec, tally, level),
    }
}

fn policy_of(specs: &[CellSpec]) -> Policy {
    let cells = specs.iter().flat_map(planned).filter(|plan| plan.gating).count();
    let controls = CONTROLS.iter().filter(|(_, target)| matches!(target, Target::Cell { .. })).count();
    let checks = cells + controls;
    Policy {
        suite_false_alarm: SUITE_FALSE_ALARM,
        checks,
        per_check_level: SUITE_FALSE_ALARM / checks.max(1) as f64,
        acceptable_inflation: 0.0,
        power_floor: POWER_FLOOR,
        detection_power: DETECTION_POWER,
        rule: "a gating check fails when an exact binomial test rejects its bound at per_check_level".into(),
    }
}

#[cfg(test)]
pub(crate) fn policy(config: &ValidationConfig) -> Policy {
    policy_of(&specs(config))
}

fn cells(config: &ValidationConfig, specs: &[CellSpec], procedure: Procedure, level: f64) -> Vec<CellResult> {
    parallel_map(specs, |spec| result(spec, &simulate(spec, procedure, config.replications, config.seed, true), level))
}

#[cfg(test)]
pub(crate) fn run_cells(config: &ValidationConfig, procedure: Procedure, keep: impl Fn(&CellSpec) -> bool) -> Vec<CellResult> {
    let all = specs(config);
    let level = policy_of(&all).per_check_level;
    let kept: Vec<CellSpec> = all.into_iter().filter(keep).collect();
    cells(config, &kept, procedure, level)
}

#[derive(Clone, Copy)]
enum Target {
    Exact(&'static str, &'static str),
    Dataset(&'static str),
    Cell { claim: Claim, regime: &'static str, effect: f64, check: &'static str, replications: usize },
}

const CONTROLS: &[(Procedure, Target)] = &[
    (Procedure::NoInterval(Claim::Within(MARGIN)), Target::Exact("margin/harm-incidence", "reference_agreement")),
    (
        Procedure::NoInterval(Claim::Within(MARGIN)),
        Target::Cell {
            claim: Claim::Within(MARGIN),
            regime: "independent_bernoulli",
            effect: 0.0,
            check: "interval_issued",
            replications: 60,
        },
    ),
    (Procedure::PooledPairs, Target::Exact("duplication/500-pairs", "false_approval")),
    (
        Procedure::PooledPairs,
        Target::Cell { claim: Claim::Better, regime: "repeated_trials", effect: 0.0, check: "false_approval", replications: 300 },
    ),
    (Procedure::WaldInterval, Target::Exact("rare-harm/sources=30", "false_approval")),
    (Procedure::WaldInterval, Target::Exact("skewed-severity", "coverage_low")),
    (Procedure::CompleteCase, Target::Exact("missing-loss", "false_approval")),
    (
        Procedure::CompleteCase,
        Target::Cell { claim: Claim::Better, regime: "hidden_failures", effect: 0.0, check: "false_approval", replications: 60 },
    ),
    (
        Procedure::UnadjustedFamily,
        Target::Cell { claim: Claim::Better, regime: "many_candidates", effect: 0.0, check: "family_false_approval", replications: 960 },
    ),
    (
        Procedure::Peeking,
        Target::Cell { claim: Claim::Better, regime: "independent_bernoulli", effect: 0.0, check: "false_approval", replications: 2_400 },
    ),
    (Procedure::SignCountPruning, Target::Dataset("pruning/strictly-better-kept")),
    (
        Procedure::AlwaysAbstain,
        Target::Cell { claim: Claim::Better, regime: "deterministic_model", effect: 0.6, check: "power", replications: 60 },
    ),
    (Procedure::AlwaysAbstain, Target::Exact("sign/sources=12", "power")),
];

fn controls_of(config: &ValidationConfig, specs: &[CellSpec], level: f64, exact: &[ExactResult], datasets: &[Check]) -> Vec<ControlResult> {
    parallel_map(CONTROLS, |(procedure, target)| {
        let named = |checks: &[Check], name: &str| checks.iter().find(|check| check.name == name).cloned();
        let replications = if let Target::Cell { replications, .. } = *target { Some(replications) } else { None };
        let (label, production, invalid) = match *target {
            Target::Exact(case, check) => {
                let production = exact.iter().find(|result| result.name == case).and_then(|result| named(&result.checks, check));
                (format!("{case} {check}"), production, exact::run_one(case, *procedure).and_then(|result| named(&result.checks, check)))
            }
            Target::Dataset(name) => (name.to_string(), named(datasets, name), named(&exact::datasets(*procedure), name)),
            Target::Cell { claim, regime, effect, check, replications } => {
                let spec = specs.iter().find(|spec| {
                    spec.regime.name == regime && spec.claim == claim && spec.sources == CONTROL_SOURCES && spec.effect == effect
                });
                let run = |procedure| {
                    spec.and_then(|spec| named(&judge(spec, &simulate(spec, procedure, replications, config.seed, false), level), check))
                };
                (format!("{regime} {check}"), run(Procedure::Production), run(*procedure))
            }
        };
        let observed = |check: &Option<Check>| check.as_ref().and_then(|check| check.observed).unwrap_or(f64::NAN);
        let production_passed = production.as_ref().is_some_and(|check| check.passed);
        ControlResult {
            procedure: procedure.name().to_string(),
            check: label,
            replications,
            bound: production.as_ref().and_then(|check| check.bound),
            production_observed: observed(&production),
            invalid_observed: observed(&invalid),
            production_passed,
            detected: production_passed && invalid.as_ref().is_some_and(|check| !check.passed),
        }
    })
}

const PATHS: [(&str, &str, &str, &[&str]); 15] = [
    (
        "release/sign-test",
        "guaranteed",
        "sign: false approval at most the tail when no more sources improve on every pair than are harmed on any",
        &[
            "sign/sources=6",
            "sign/sources=12",
            "sign/sources=24",
            "sign/two-trials",
            "duplication/500-pairs",
            "duplication/510-pairs",
            "false_approval",
        ],
    ),
    (
        "release/harm-incidence",
        "guaranteed",
        "mean: false approval at most the tail when the equal-source mean loss reaches the margin",
        &["margin/harm-incidence", "rare-harm/sources=60", "skewed-severity", "rare_catastrophe"],
    ),
    (
        "release/mean-loss-product",
        "guaranteed",
        "mean: as above for fewer sources; makes no claim about harm incidence",
        &["margin/mean-loss-product", "rare-harm/sources=30", "deterministic_model"],
    ),
    (
        "release/regression",
        "guaranteed",
        "false regression at most the tail under the opposite null of each claim",
        &["sign/sources=12", "margin/mean-loss-product", "false_regression", "regression_power"],
    ),
    (
        "release/eligibility",
        "guaranteed",
        "abstains below six effective sources or ten pairs",
        &["eligibility/uneven-sources-abstain", "unequal_sizes"],
    ),
    (
        "release/missing-results",
        "safeguard",
        "an unscored pair counts as a loss, so missing results never add approvals",
        &["missing-loss", "hidden_failures"],
    ),
    (
        "release/family",
        "guaranteed",
        "precommitted family: any false approval among the candidates at most the family tail",
        &["family/alone-approves", "family/of-two-abstains", "family_false_approval", "run_false_approval"],
    ),
    (
        "release/adaptive-veto",
        "safeguard",
        "a pilot or early-stop design never approves",
        &["adaptive_pilot", "early_stop_looks", "approval_withheld"],
    ),
    (
        "interval/source-mean-bound",
        "guaranteed",
        "candidate 0: each one-sided bound misses the equal-source mean at most the tail",
        &["interval_issued", "coverage_low", "coverage_high", "skewed-severity"],
    ),
    (
        "label/direction",
        "guaranteed",
        "mean: BETTER when the mean is not above zero, or WORSE when it is not below, at most the family error rate each",
        &["label_false_better", "label_false_worse"],
    ),
    (
        "paired/cluster-sign-test",
        "guaranteed",
        "a difference between exchangeable arms is declared at most the family error rate",
        &["paired_false_difference"],
    ),
    (
        "search/pruning",
        "guaranteed",
        "search only: a candidate whose mean is not below zero is dropped at most 1 time in 20 across all looks",
        &["pruning/single-look", "pruning/strictly-better-kept", "false_prune"],
    ),
    (
        "critical/zero-event-bound",
        "guaranteed",
        "with no failure in n sources the 95% upper bound is 1 - 0.05^(1/n)",
        &["critical/zero-event-bound"],
    ),
    (
        "metrics/cluster-bootstrap",
        "descriptive",
        "percentile bootstrap of metric differences: coverage is measured, no rate is promised",
        &["metric_interval_miss"],
    ),
    ("plan/normal-approximation", "not_inference", "sample-size planning only; it never decides or bounds anything", &[]),
];

pub fn run_validation_suite(config: &ValidationConfig) -> anyhow::Result<ValidationReport> {
    anyhow::ensure!(config.replications > 0, "replications must be at least 1");
    let specs = specs(config);
    let policy = policy_of(&specs);
    let exact = exact::run(Procedure::Production);
    let datasets = exact::datasets(Procedure::Production);
    let mut report = ValidationReport {
        schema: VALIDATION_SCHEMA.to_string(),
        config: config.clone(),
        all_passed: false,
        summary: Summary::default(),
        regimes: REGIMES
            .iter()
            .map(|regime| RegimeSummary {
                name: regime.name.to_string(),
                probes: regime.probes.to_string(),
                guarantee: regime.guarantee,
                trials: regime.trials,
                candidates: regime.candidates,
            })
            .collect(),
        paths: PATHS
            .iter()
            .map(|(path, status, claim, covered_by)| PathCoverage {
                path: (*path).to_string(),
                status: (*status).to_string(),
                claim: (*claim).to_string(),
                covered_by: covered_by.iter().map(|name| (*name).to_string()).collect(),
            })
            .collect(),
        controls: controls_of(config, &specs, policy.per_check_level, &exact, &datasets),
        cells: cells(config, &specs, Procedure::Production, policy.per_check_level),
        exact,
        datasets,
        policy,
    };
    report.finish();
    Ok(report)
}
