use super::population::{MARGIN, Mode, Pair, Source, Truth, summarize};
use super::procedure::{Design, Procedure, reference_prunes, reference_verdict};
use super::reference::{self, Claim, Verdict, compositions, log_multinomial_coefficient, multinomial_mass};
use super::report::{Check, ExactPoint, ExactResult, POWER_FLOOR, Sup};
use crate::evidence::{DECISION_ALPHA, summarize_critical};

const W: Pair = Pair::WIN;
const T: Pair = Pair::TIE;
const L: Pair = Pair::LOSS;
const SLACK: f64 = 1e-12;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Release,
    Prune,
}

struct Case {
    name: &'static str,
    claim: Claim,
    sources: usize,
    patterns: Vec<(&'static str, Vec<Pair>)>,
    resolution: usize,
    points: Vec<(&'static str, Vec<f64>)>,
    approves_at: Option<&'static str>,
    regresses_at: Option<&'static str>,
    kind: Kind,
}

fn outcomes(trials: usize) -> Vec<(&'static str, Vec<Pair>)> {
    vec![("win", vec![W; trials]), ("tie", vec![T; trials]), ("loss", vec![L; trials])]
}

fn cases() -> Vec<Case> {
    let within = Claim::Within(MARGIN);
    let base = |name: &'static str, claim: Claim, sources: usize, patterns: Vec<(&'static str, Vec<Pair>)>| Case {
        name,
        claim,
        sources,
        resolution: if patterns.len() == 2 { 100 } else { 20 },
        patterns,
        points: vec![("coin-flip sources", vec![0.5, 0.0, 0.5])],
        approves_at: None,
        regresses_at: None,
        kind: Kind::Release,
    };
    let gains = ("60% improved, none harmed", vec![0.6, 0.4, 0.0]);
    let harms = ("60% harmed, none improved", vec![0.0, 0.4, 0.6]);
    let duplicated = |name: &'static str, trials: usize| base(name, Claim::Better, 10, outcomes(trials));
    let rare = |name: &'static str, sources: usize| Case {
        points: vec![("6% of sources fail", vec![0.94, 0.06])],
        ..base(name, within, sources, vec![("tie", vec![T]), ("loss", vec![L])])
    };
    vec![
        base("sign/sources=6", Claim::Better, 6, outcomes(2)),
        Case {
            points: vec![("coin-flip sources", vec![0.5, 0.0, 0.5]), gains.clone(), harms.clone()],
            approves_at: Some(gains.0),
            regresses_at: Some(harms.0),
            ..base("sign/sources=12", Claim::Better, 12, outcomes(1))
        },
        base("sign/sources=24", Claim::Better, 24, outcomes(1)),
        Case {
            resolution: 5,
            points: vec![("coin-flip trials", vec![0.25, 0.0, 0.5, 0.0, 0.0, 0.25])],
            ..base(
                "sign/two-trials",
                Claim::Better,
                8,
                vec![
                    ("win-win", vec![W, W]),
                    ("win-tie", vec![W, T]),
                    ("win-loss", vec![W, L]),
                    ("tie-tie", vec![T, T]),
                    ("tie-loss", vec![T, L]),
                    ("loss-loss", vec![L, L]),
                ],
            )
        },
        Case {
            points: vec![("no source harmed", vec![0.0, 1.0, 0.0]), ("5% of sources harmed", vec![0.0, 0.95, 0.05])],
            approves_at: Some("no source harmed"),
            ..base("margin/harm-incidence", within, 60, outcomes(1))
        },
        Case {
            points: vec![gains.clone(), harms.clone(), ("10% harmed, 90% improved", vec![0.9, 0.0, 0.1])],
            approves_at: Some(gains.0),
            regresses_at: Some(harms.0),
            ..base("margin/mean-loss-product", within, 12, outcomes(1))
        },
        duplicated("duplication/500-pairs", 50),
        duplicated("duplication/510-pairs", 51),
        rare("rare-harm/sources=30", 30),
        rare("rare-harm/sources=60", 60),
        Case {
            points: vec![
                ("4% of sources lose every pair", vec![0.96, 0.0, 0.04]),
                ("8% of sources lose one pair in two", vec![0.92, 0.08, 0.0]),
                ("6% of sources lose every pair", vec![0.94, 0.0, 0.06]),
            ],
            ..base("skewed-severity", within, 60, vec![("tie", vec![T, T]), ("one loss in two", vec![L, T]), ("two losses", vec![L, L])])
        },
        Case {
            points: vec![
                ("5% of sources lose, every loss unscored", vec![0.95, 0.05]),
                ("20% of sources lose, every loss unscored", vec![0.8, 0.2]),
            ],
            ..base("missing-loss", within, 100, vec![("tie", vec![T]), ("unscored loss", vec![Pair::UNSCORED_LOSS])])
        },
        Case {
            points: vec![("coin-flip sources", vec![0.5, 0.0, 0.5]), ("every source loses", vec![0.0, 0.0, 1.0])],
            kind: Kind::Prune,
            ..base("pruning/single-look", Claim::Better, 8, outcomes(1))
        },
    ]
}

struct Table {
    log_coefficient: f64,
    counts: Vec<usize>,
    verdict: Verdict,
    expected: Verdict,
    interval: Option<(f64, f64)>,
}

fn sample_of(counts: &[usize], patterns: &[(&'static str, Vec<Pair>)]) -> Vec<Source> {
    counts.iter().zip(patterns).flat_map(|(count, (_, pairs))| std::iter::repeat_n(Source::repeated(pairs), *count)).collect()
}

fn run_case(case: &Case, procedure: Procedure) -> ExactResult {
    let trials = case.patterns[0].1.len();
    let design = Design { claim: case.claim, candidates: 1, mode: Mode::Fixed, trials, labels: false };
    let tail = reference::tail(case.claim, 1, false);
    let nominal = if case.kind == Kind::Prune { 1.0 / reference::PRUNE_ODDS } else { tail };
    let mut disagreement = None;
    let tables: Vec<Table> = compositions(case.sources, case.patterns.len())
        .into_iter()
        .map(|counts| {
            let sample = sample_of(&counts, &case.patterns);
            let dropped = |pruned: bool| if pruned { Verdict::Regress } else { Verdict::Abstain };
            let (verdict, expected, interval) = if case.kind == Kind::Prune {
                (dropped(procedure.prunes(&sample, trials, 1, 1)), dropped(reference_prunes(&sample, 1, 1)), None)
            } else {
                let reading = procedure.read(&sample, &design);
                let bounds = reference::mean_interval(&summarize(&sample, false).2, tail);
                let agree = |got: f64, want: f64| (got - want).abs() <= 1e-9;
                let agrees = match (reading.interval, bounds) {
                    (Some(got), Some(want)) => agree(got.0, want.0) && agree(got.1, want.1),
                    (None, None) => true,
                    _ => false,
                };
                if !agrees {
                    disagreement.get_or_insert_with(|| format!("{counts:?}: interval {:?}, reference {bounds:?}", reading.interval));
                }
                (reading.verdict, reference_verdict(&sample, case.claim, tail), reading.interval)
            };
            if verdict != expected {
                disagreement.get_or_insert_with(|| format!("{counts:?}: decided {verdict:?}, reference {expected:?}"));
            }
            Table { log_coefficient: log_multinomial_coefficient(&counts), counts, verdict, expected, interval }
        })
        .collect();

    let kinds: Vec<_> = case
        .patterns
        .iter()
        .map(|(_, pairs)| {
            let (counts, _, means) = summarize(&[Source::repeated(pairs)], true);
            (counts, means[0])
        })
        .collect();
    let evaluate = |label: &str, shares: &[f64]| {
        let truth = Truth::of(kinds.iter().zip(shares).map(|((counts, mean), share)| (*share, *counts, *mean)));
        let mut point = ExactPoint {
            label: label.to_string(),
            truth,
            approve: 0.0,
            regress: 0.0,
            reference_approve: 0.0,
            reference_regress: 0.0,
            not_issued: 0.0,
            miss_low: 0.0,
            miss_high: 0.0,
        };
        for table in &tables {
            let mass = multinomial_mass(table.log_coefficient, &table.counts, shares);
            let add = |total: &mut f64, counted: bool| *total += if counted { mass } else { 0.0 };
            add(&mut point.approve, table.verdict == Verdict::Approve);
            add(&mut point.regress, table.verdict == Verdict::Regress);
            add(&mut point.reference_approve, table.expected == Verdict::Approve);
            add(&mut point.reference_regress, table.expected == Verdict::Regress);
            add(&mut point.not_issued, table.interval.is_none());
            add(&mut point.miss_low, table.interval.is_some_and(|(low, _)| low > truth.mean + SLACK));
            add(&mut point.miss_high, table.interval.is_some_and(|(_, high)| high < truth.mean - SLACK));
        }
        point
    };

    let mut sup: [Sup; 4] = std::array::from_fn(|_| Sup { value: 0.0, at: String::new() });
    let grid = compositions(case.resolution, case.patterns.len());
    for steps in &grid {
        let shares: Vec<f64> = steps.iter().map(|step| *step as f64 / case.resolution as f64).collect();
        let point = evaluate("", &shares);
        let regression_is_false =
            if case.kind == Kind::Prune { point.truth.mean >= -SLACK } else { point.truth.regression_is_false(case.claim) };
        let candidates = [
            (point.truth.approval_is_false(case.claim), point.approve),
            (regression_is_false, point.regress),
            (true, point.miss_low),
            (true, point.miss_high),
        ];
        for (worst, (applies, value)) in sup.iter_mut().zip(candidates) {
            if applies && (value > worst.value || worst.at.is_empty()) {
                let mix: Vec<String> = case.patterns.iter().zip(&shares).map(|((name, _), share)| format!("{name} {share:.2}")).collect();
                *worst = Sup { value, at: mix.join(", ") };
            }
        }
    }
    let [false_approval, false_regression, miss_low, miss_high] = sup;
    let points: Vec<ExactPoint> = case.points.iter().map(|(label, shares)| evaluate(label, shares)).collect();
    let at = |label: Option<&str>| points.iter().find(|point| Some(point.label.as_str()) == label);
    let bounded = |name: &str, worst: &Sup| Check::exact(name, worst.value, Some(nominal), worst.value <= nominal + SLACK);
    let mut checks = vec![
        Check::exact("reference_agreement", f64::from(u8::from(disagreement.is_some())), None, disagreement.is_none()),
        bounded("false_approval", &false_approval),
        bounded("false_regression", &false_regression),
    ];
    let has_intervals = case.kind == Kind::Release;
    if has_intervals {
        let all_scored = case.patterns.iter().all(|(_, pairs)| pairs.iter().all(|pair| pair.candidate.is_some()));
        checks.extend(
            [bounded("coverage_low", &miss_low), bounded("coverage_high", &miss_high)].map(|check| Check { gating: all_scored, ..check }),
        );
    }
    checks.extend(at(case.approves_at).map(|p| Check::exact("power", p.approve, Some(POWER_FLOOR), p.approve >= POWER_FLOOR)));
    checks.extend(at(case.regresses_at).map(|p| Check::exact("regression_power", p.regress, Some(POWER_FLOOR), p.regress >= POWER_FLOOR)));
    ExactResult {
        name: case.name.to_string(),
        claim: if case.kind == Kind::Prune { "search".into() } else { case.claim.name() },
        sources: case.sources,
        trials,
        tables: tables.len(),
        populations: grid.len(),
        nominal,
        sup_false_approval: false_approval,
        sup_false_regression: false_regression,
        sup_miss_low: has_intervals.then_some(miss_low),
        sup_miss_high: has_intervals.then_some(miss_high),
        reference_agrees: disagreement.is_none(),
        disagreement,
        points,
        checks,
        decisions: tables
            .iter()
            .map(|table| match table.verdict {
                Verdict::Approve => 'A',
                Verdict::Regress => 'R',
                Verdict::Abstain => '-',
            })
            .collect(),
    }
}

pub(crate) fn run(procedure: Procedure) -> Vec<ExactResult> {
    super::benchmark::parallel_map(&cases(), |case| run_case(case, procedure))
}

pub(crate) fn run_one(name: &str, procedure: Procedure) -> Option<ExactResult> {
    cases().iter().find(|case| case.name == name).map(|case| run_case(case, procedure))
}

pub(crate) fn datasets(procedure: Procedure) -> Vec<Check> {
    let better = |candidates| Design { claim: Claim::Better, candidates, mode: Mode::Fixed, trials: 2, labels: false };
    let clean_sweep = vec![Source::repeated(&[W, W]); 6];
    let approved = |candidates| procedure.read(&clean_sweep, &better(candidates)).verdict == Verdict::Approve;
    let flag = |happened: bool| f64::from(u8::from(happened));

    let mut one_gain = vec![Source::repeated(&[vec![L], vec![T; 99]].concat()); 19];
    one_gain.push(Source::repeated(&[W; 100]));
    let pruned = procedure.prunes(&one_gain, 100, 1, 1);

    let mut uneven = vec![Source::repeated(&[W]); 6];
    uneven.push(Source::repeated(&[W; 50]));
    let uneven_decided = procedure.read(&uneven, &Design { trials: 50, ..better(1) }).verdict != Verdict::Abstain;

    let bound_gap = [1_usize, 6, 59, 300]
        .into_iter()
        .map(|sources| {
            let clean = (0..sources).flat_map(|source| (0..2).map(move |_| (format!("c{source}"), false)));
            let bound = summarize_critical(clean).and_then(|checks| checks.failure_rate_upper);
            bound.map_or(1.0, |bound| (bound - reference::zero_failure_bound(sources, DECISION_ALPHA)).abs())
        })
        .fold(0.0, f64::max);
    let failed_once = summarize_critical([("c0".to_string(), true), ("c1".to_string(), false)].into_iter());
    let bound_withdrawn = failed_once.is_some_and(|checks| checks.failed == 1 && checks.failure_rate_upper.is_none());

    vec![
        Check::exact("family/alone-approves", flag(approved(1)), None, approved(1)),
        Check::exact("family/of-two-abstains", flag(approved(2)), None, !approved(2)),
        Check::exact("pruning/strictly-better-kept", flag(pruned), None, !pruned),
        Check::exact("eligibility/uneven-sources-abstain", flag(uneven_decided), None, !uneven_decided),
        Check::exact("critical/zero-event-bound", bound_gap, Some(5e-5), bound_gap <= 5e-5 && bound_withdrawn),
    ]
}
