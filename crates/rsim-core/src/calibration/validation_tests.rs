use super::benchmark::{at_least, at_most, detectable_rate};
use super::exact;
use super::procedure::Procedure;
use super::reference::{
    Claim, Counts, Verdict, approval_p, binomial_cdf, binomial_sf, clopper_pearson, mean_interval, regression_p, tail, verdict,
};
use super::*;

fn near(got: f64, want: f64, tolerance: f64) {
    assert!((got - want).abs() <= tolerance, "{got} != {want}");
}

fn case<'a>(results: &'a [ExactResult], name: &str) -> &'a ExactResult {
    results.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("no exact case named {name}"))
}

fn point(result: &ExactResult, label: &str) -> ExactPoint {
    result.points.iter().find(|p| p.label == label).unwrap_or_else(|| panic!("{} has no point {label}", result.name)).clone()
}

fn failed(checks: &[Check]) -> Vec<&str> {
    checks.iter().filter(|c| c.gating && !c.passed).map(|c| c.name.as_str()).collect()
}

fn fast() -> ValidationConfig {
    ValidationConfig::new(Tier::Fast)
}

#[test]
fn reference_binomial_tails_match_hand_computed_values_and_the_production_tails() {
    near(binomial_cdf(6, 0, 0.5), 1.0 / 64.0, 1e-12);
    near(binomial_cdf(10, 1, 0.5), 11.0 / 1024.0, 1e-12);
    near(binomial_sf(10, 9, 0.5), 11.0 / 1024.0, 1e-12);
    near(binomial_cdf(59, 0, 0.05), 0.95_f64.powi(59), 1e-12);
    near(binomial_cdf(100, 1, 0.05), 0.95_f64.powi(100) + 100.0 * 0.05 * 0.95_f64.powi(99), 1e-12);
    near(binomial_cdf(100, 1, 0.05), 0.037_081, 1e-6);
    near(binomial_cdf(12, 5, 0.6), 1.0 - 0.841_788, 1e-6);
    assert_eq!((binomial_cdf(5, 5, 0.3), binomial_cdf(5, 2, 0.0), binomial_cdf(5, 2, 1.0), binomial_sf(5, 0, 0.3)), (1.0, 1.0, 0.0, 1.0));
    for n in [1, 6, 12, 59, 60, 250, 1_000] {
        for p in [0.01, 0.05, 0.3, 0.5, 0.95] {
            for k in [0, 1, n / 20, n / 2, n - 1] {
                let (reference, production) = (binomial_cdf(n, k, p), crate::stats::binomial_lower_tail(n, p, k));
                assert!((reference - production).abs() <= 1e-9 * reference.max(1e-300), "n={n} p={p} k={k}: {reference} {production}");
            }
        }
    }
}

#[test]
fn reference_confidence_bounds_match_closed_forms() {
    let (low, high) = clopper_pearson(0, 100, 0.05);
    assert_eq!(low, 0.0);
    near(high, 1.0 - 0.025_f64.powf(0.01), 1e-9);
    let (low, high) = clopper_pearson(100, 100, 0.05);
    near(low, 0.025_f64.powf(0.01), 1e-9);
    assert_eq!(high, 1.0);
    let (low, high) = clopper_pearson(15, 300, 0.05);
    near(binomial_sf(300, 15, low), 0.025, 1e-9);
    near(binomial_cdf(300, 15, high), 0.025, 1e-9);
    assert!(low < 0.05 && 0.05 < high);
}

#[test]
fn the_reference_rule_and_interval_match_worked_examples() {
    let counts = |sources, harmed, improved| Counts { sources, harmed, improved, gained: improved, lost: 0 };
    near(tail(Claim::Better, 1, false), 0.025, 1e-12);
    near(tail(Claim::Within(0.05), 1, false), 0.05, 1e-12);
    near(tail(Claim::Better, 2, false), 0.0125, 1e-12);
    near(tail(Claim::Within(0.05), 4, true), 0.00625, 1e-12);

    near(approval_p(Claim::Better, 0.025, counts(6, 0, 6)), 1.0 / 64.0, 1e-12);
    assert_eq!(verdict(Claim::Better, 0.025, counts(6, 0, 6), true), Verdict::Approve);
    assert_eq!(verdict(Claim::Better, 0.0125, counts(6, 0, 6), true), Verdict::Abstain);
    assert_eq!(verdict(Claim::Better, 0.025, counts(6, 0, 6), false), Verdict::Abstain);
    assert_eq!(verdict(Claim::Better, 0.025, counts(100, 1, 99), true), Verdict::Approve);

    let margin = Claim::Within(0.05);
    near(approval_p(margin, 0.05, counts(59, 0, 0)), 0.95_f64.powi(59), 1e-12);
    assert_eq!(verdict(margin, 0.05, counts(59, 0, 0), true), Verdict::Approve);
    assert_eq!(verdict(margin, 0.05, counts(58, 0, 0), true), Verdict::Abstain);
    near(approval_p(margin, 0.05, counts(58, 0, 0)), 0.95_f64.powi(58), 1e-12);
    near(approval_p(margin, 0.05, counts(12, 0, 4)), 0.95_f64.powi(12) / 16.0, 1e-12);
    assert_eq!(verdict(margin, 0.05, counts(12, 0, 4), true), Verdict::Approve);
    assert_eq!(approval_p(margin, 0.05, counts(12, 1, 11)), 1.0);
    assert_eq!(verdict(margin, 0.05, counts(100, 1, 0), true), Verdict::Approve);
    assert_eq!(verdict(margin, 0.05, counts(100, 2, 0), true), Verdict::Abstain);

    let lost = Counts { sources: 12, harmed: 12, improved: 0, gained: 0, lost: 6 };
    near(regression_p(margin, lost), 1.05_f64.powi(12) / 64.0, 1e-12);
    assert_eq!(verdict(margin, 0.05, lost, true), Verdict::Regress);
    assert_eq!(verdict(margin, 0.05, Counts { gained: 1, ..lost }, true), Verdict::Abstain);
    assert_eq!(verdict(Claim::Better, 0.025, Counts { lost: 12, ..lost }, true), Verdict::Regress);

    let (low, high) = mean_interval(&[0.0; 59], 0.05).unwrap();
    near(low, 0.025_f64.powf(1.0 / 59.0) - 1.0, 1e-12);
    near(high, 1.0 - 0.025_f64.powf(1.0 / 59.0), 1e-12);
    let split = [[1.0; 15], [-1.0; 15]].concat();
    let (low, high) = mean_interval(&split, 0.025).unwrap();
    near(high, (2.0 * 80.0_f64.ln() / 30.0).sqrt(), 1e-12);
    near(low, -high, 1e-12);
    assert_eq!(mean_interval(&[1.0], 0.05), None);
}

#[test]
fn the_smoke_tolerance_is_sampling_error_only() {
    near(monte_carlo_allowance(0.05, 300), 0.05 + 3.0 * (0.05 * 0.95 / 300.0_f64).sqrt(), 1e-12);
    assert!(monte_carlo_allowance(0.05, 4_000) < 0.05 + 0.025, "the allowance must keep shrinking below the removed 2.5-point floor");
    assert!(monte_carlo_allowance(0.05, 1_000_000) < 0.051);
    let report = run_calibration_suite(&CalibrationConfig { replications: 40, ..CalibrationConfig::default() });
    for regime in &report.regimes {
        near(regime.max_allowed_error, monte_carlo_allowance(0.05, 40), 1e-12);
    }
}

#[test]
fn the_monte_carlo_policy_separates_sampling_error_from_inflation() {
    let level = 1e-5;
    let on_target = at_most("false_approval", 250, 5_000, 0.05, level);
    assert!(on_target.passed && on_target.gating);
    near(on_target.p_value.unwrap(), binomial_sf(5_000, 250, 0.05), 1e-12);
    assert!(!at_most("false_approval", 320, 5_000, 0.05, level).passed, "6.4% over 5,000 replications is inflation, not noise");
    assert!(at_most("false_approval", 30, 300, 0.05, level).passed, "10% over 300 replications is within sampling error");
    assert!(!at_most("false_approval", 30, 300, 0.05, 0.01).passed);
    assert!(at_most("false_approval", 0, 300, 0.0, level).passed);
    assert!(!at_most("false_approval", 1, 300, 0.0, level).passed, "a guarantee of zero has no sampling allowance");

    let resolvable: Vec<f64> = [300, 5_000, 80_000].iter().map(|n| detectable_rate(*n, 0.05, level)).collect();
    assert!(resolvable.windows(2).all(|w| w[1] < w[0]) && resolvable[2] < 0.056 && resolvable[0] > 0.10, "{resolvable:?}");
    assert_eq!(on_target.detectable, Some(resolvable[1]));

    assert!(at_least("power", 250, 300, 0.8, level).passed);
    assert!(at_least("power", 232, 300, 0.8, level).passed, "77% over 300 replications does not contradict 80% power");
    assert!(!at_least("power", 0, 300, 0.8, level).passed && !at_least("power", 150, 300, 0.8, level).passed);
}

#[test]
fn exact_enumeration_keeps_every_decision_within_its_error_rate_and_matches_the_reference_rule() {
    let results = exact::run(Procedure::Production);
    for result in &results {
        assert!(result.reference_agrees, "{}: production and the reference rule disagree on {:?}", result.name, result.disagreement);
        assert_eq!(failed(&result.checks), Vec::<&str>::new(), "{}: {:?}", result.name, result.checks);
        assert!(result.tables > 0 && result.populations > 0, "{} enumerated nothing", result.name);
    }
    for name in
        ["sign/sources=6", "sign/sources=12", "sign/sources=24", "sign/two-trials", "margin/harm-incidence", "margin/mean-loss-product"]
    {
        let result = case(&results, name);
        assert!(result.populations > 100, "{name} must search a grid of populations, not a single point");
        assert!(result.sup_false_approval.value <= result.nominal + 1e-12, "{name}: {:?}", result.sup_false_approval);
        assert!(result.sup_false_regression.value <= result.nominal + 1e-12, "{name}: {:?}", result.sup_false_regression);
        let (low, high) = (result.sup_miss_low.as_ref().unwrap(), result.sup_miss_high.as_ref().unwrap());
        assert!(low.value <= result.nominal + 1e-12 && high.value <= result.nominal + 1e-12, "{name}: {low:?} {high:?}");
    }
    assert!(case(&results, "sign/sources=12").sup_false_approval.value > 0.01, "the grid must reach nulls where an approval can happen");
    assert!(case(&results, "margin/harm-incidence").sup_false_approval.value > 0.04, "the binomial branch is nearly exact at its boundary");

    let power = point(case(&results, "sign/sources=12"), "60% improved, none harmed");
    near(power.approve, 0.841_788, 1e-6);
    near(power.approve, power.reference_approve, 1e-12);
    let harm = point(case(&results, "sign/sources=12"), "60% harmed, none improved");
    near(harm.regress, 0.841_788, 1e-6);
    let margin_power = point(case(&results, "margin/mean-loss-product"), "60% improved, none harmed");
    near(margin_power.approve, 1.0 - binomial_cdf(12, 3, 0.6), 1e-9);
    let margin_harm = point(case(&results, "margin/mean-loss-product"), "60% harmed, none improved");
    near(margin_harm.regress, 0.841_788, 1e-6);
}

#[test]
fn exact_counterexamples_from_the_review_hold_in_the_production_engine() {
    let results = exact::run(Procedure::Production);

    let (five_hundred, five_ten) = (case(&results, "duplication/500-pairs"), case(&results, "duplication/510-pairs"));
    for result in [five_hundred, five_ten] {
        let null = point(result, "coin-flip sources");
        near(null.approve, 11.0 / 1024.0, 1e-12);
        near(null.regress, 11.0 / 1024.0, 1e-12);
    }
    assert_eq!((five_hundred.sources, five_hundred.trials, five_ten.trials), (10, 50, 51));
    assert_eq!(five_hundred.decisions, five_ten.decisions, "ten more duplicated pairs must change no decision");
    assert_eq!(five_hundred.decisions.len(), 66);
    assert!(five_hundred.decisions.contains('A') && five_hundred.decisions.contains('R') && five_hundred.decisions.contains('-'));

    let small = point(case(&results, "rare-harm/sources=30"), "6% of sources fail");
    assert_eq!(small.approve, 0.0);
    let large = point(case(&results, "rare-harm/sources=60"), "6% of sources fail");
    near(large.approve, 0.94_f64.powi(60), 1e-12);
    assert!(large.approve <= 0.05 && large.truth.mean < -0.05);
    let masked = point(case(&results, "margin/mean-loss-product"), "10% harmed, 90% improved");
    near(masked.approve, 0.9_f64.powi(12), 1e-12);
    assert!(masked.truth.harmed > 0.05 && masked.truth.mean > 0.0, "the product branch claims mean loss, never harm incidence");

    let skew = case(&results, "skewed-severity");
    let (severe, mild) = (point(skew, "4% of sources lose every pair"), point(skew, "8% of sources lose one pair in two"));
    near(severe.truth.mean, mild.truth.mean, 1e-12);
    near(severe.approve, 0.96_f64.powi(60), 1e-12);
    near(mild.approve, 0.92_f64.powi(60), 1e-12);
    near(point(skew, "6% of sources lose every pair").approve, 0.94_f64.powi(60), 1e-12);
    assert!(skew.sup_miss_low.as_ref().unwrap().value <= 0.05);

    let missing = case(&results, "missing-loss");
    near(point(missing, "5% of sources lose, every loss unscored").approve, binomial_cdf(100, 1, 0.05), 1e-12);
    assert!(point(missing, "20% of sources lose, every loss unscored").approve < 1e-8);

    let pruning = case(&results, "pruning/single-look");
    near(point(pruning, "coin-flip sources").regress, 1.0 / 256.0, 1e-12);
    near(point(pruning, "every source loses").regress, 1.0, 1e-12);
    assert!(pruning.sup_false_regression.value <= 0.05);

    let datasets = exact::datasets(Procedure::Production);
    assert_eq!(failed(&datasets), Vec::<&str>::new(), "{datasets:?}");
    let names: Vec<&str> = datasets.iter().map(|c| c.name.as_str()).collect();
    for expected in [
        "family/alone-approves",
        "family/of-two-abstains",
        "pruning/strictly-better-kept",
        "eligibility/uneven-sources-abstain",
        "critical/zero-event-bound",
    ] {
        assert!(names.contains(&expected), "{names:?}");
    }
}

#[test]
fn validation_suite_rejects_zero_replications() {
    for tier in [Tier::Fast, Tier::Extended] {
        let config = ValidationConfig { replications: 0, ..ValidationConfig::new(tier) };
        let error = run_validation_suite(&config).expect_err("zero replications must fail");
        assert!(error.to_string().contains("replications"), "{tier:?}: {error}");
    }
}

#[test]
fn the_fast_suite_passes_reproducibly_catches_known_invalid_procedures_and_reports_its_curves() {
    let mut report = run_validation_suite(&fast()).unwrap();
    assert!(report.all_passed, "{:?}", report.summary.failed);
    assert_eq!(report.schema, "rsim-statistical-validation/v1");
    let subset = |seed: u64| {
        let cells = benchmark::run_cells(&ValidationConfig { seed, ..fast() }, Procedure::Production, |spec| {
            spec.regime.name == "correlated_pairs"
        });
        serde_json::to_string(&cells).unwrap()
    };
    let published: Vec<&CellResult> = report.cells.iter().filter(|c| c.regime == "correlated_pairs").collect();
    assert_eq!(subset(fast().seed), serde_json::to_string(&published).unwrap(), "the same seed must reproduce every count");
    assert_ne!(subset(7), subset(fast().seed), "another seed must draw other samples");

    let regimes: std::collections::BTreeSet<&str> = report.cells.iter().map(|c| c.regime.as_str()).collect();
    for regime in [
        "independent_bernoulli",
        "correlated_pairs",
        "repeated_trials",
        "rare_catastrophe",
        "heterogeneous_sources",
        "unequal_sizes",
        "hidden_failures",
        "near_perfect_baseline",
        "many_candidates",
        "adaptive_pilot",
        "early_stop_looks",
        "stochastic_model",
        "deterministic_model",
        "dependent_sources",
    ] {
        assert!(regimes.contains(regime), "{regime} is missing from {regimes:?}");
        let cells: Vec<&CellResult> = report.cells.iter().filter(|c| c.regime == regime).collect();
        let sizes: std::collections::BTreeSet<usize> = cells.iter().map(|c| c.sources).collect();
        let effects: std::collections::BTreeSet<String> = cells.iter().map(|c| format!("{:.3}", c.effect)).collect();
        assert!(sizes.len() >= 2 && effects.len() >= 3, "{regime}: sizes {sizes:?}, effects {effects:?}");
    }
    for cell in &report.cells {
        assert_eq!(cell.approve.count + cell.regress.count + cell.abstain.count, cell.replications, "{}", cell.id);
        assert!(cell.mean_episodes > 0.0 && cell.nominal > 0.0, "{}", cell.id);
        let stress = ["hidden_failures", "adaptive_pilot", "early_stop_looks", "dependent_sources"].contains(&cell.regime.as_str());
        assert_eq!(cell.guarantee == Guarantee::Stress, stress, "{}", cell.id);
        let gated: Vec<&str> = cell.checks.iter().filter(|c| c.gating).map(|c| c.name.as_str()).collect();
        match cell.regime.as_str() {
            "dependent_sources" => assert!(gated.is_empty(), "{}: {gated:?}", cell.id),
            "hidden_failures" => assert!(gated.iter().all(|name| *name == "false_approval"), "{}: {gated:?}", cell.id),
            "adaptive_pilot" | "early_stop_looks" => {
                assert!(
                    gated.contains(&"approval_withheld") && gated.iter().all(|name| ["approval_withheld", "false_prune"].contains(name))
                );
            }
            _ => assert!(gated.contains(&"coverage_low") && gated.contains(&"coverage_high"), "{}: {gated:?}", cell.id),
        }
    }
    let exercised = |claim: &str, pick: fn(&CellResult) -> &Rate| report.cells.iter().any(|c| c.claim == claim && pick(c).rate >= 0.8);
    assert!(exercised("better", |c| &c.approve) && exercised("better", |c| &c.regress));
    assert!(exercised("within_5pp", |c| &c.approve) && exercised("within_5pp", |c| &c.regress));
    let powered = |claim: &str| report.cells.iter().filter(|c| c.claim == claim && c.checks.iter().any(|k| k.name == "power")).count();
    assert!(powered("better") >= 2 && powered("within_5pp") >= 2, "both methods need gated usefulness benchmarks");
    assert!(
        report
            .cells
            .iter()
            .filter(|c| c.guarantee == Guarantee::Fixed)
            .all(|c| c.coverage.as_ref().is_some_and(|v| v.issued == c.replications && v.mean_width.is_some_and(|width| width > 0.0)))
    );
    assert!(report.cells.iter().filter(|c| c.regime == "adaptive_pilot").all(|c| c.approve.count == 0));
    let early_losses = report.cells.iter().filter(|c| c.regime == "early_stop_looks" && c.truth.mean < 0.0);
    assert!(
        early_losses.clone().count() > 0 && early_losses.clone().all(|c| c.checks.iter().all(|k| k.name != "false_regression")),
        "a true loss is no false regression"
    );
    let unguarded = |c: &&CellResult| c.checks.iter().any(|k| !k.gating && !k.passed && k.name != "metric_interval_miss");
    assert!(
        report.cells.iter().filter(unguarded).all(|c| c.guarantee == Guarantee::Stress),
        "only a stress population may exceed a bound unpunished"
    );
    let pilot_cost = report.cells.iter().filter(|c| c.regime == "adaptive_pilot").map(|c| c.mean_episodes / c.scheduled_episodes);
    assert!(
        pilot_cost.clone().all(|share| share <= 1.0) && pilot_cost.clone().any(|share| share < 1.0),
        "a pilot must save episodes somewhere"
    );

    let cell_checks = report.cells.iter().flat_map(|c| &c.checks).filter(|c| c.gating).count();
    let control_checks = report.controls.iter().filter(|c| c.replications.is_some()).count();
    assert_eq!(report.policy.checks, cell_checks + control_checks);
    assert!(report.summary.gating > report.policy.checks && report.summary.checks > report.summary.gating);
    near(report.policy.per_check_level, report.policy.suite_false_alarm / report.policy.checks as f64, 1e-18);
    for path in &report.paths {
        assert!(path.status == "not_inference" || !path.covered_by.is_empty(), "{} has no calibration", path.path);
        for name in &path.covered_by {
            let known = report.exact.iter().any(|e| &e.name == name)
                || report.datasets.iter().any(|d| &d.name == name)
                || report.cells.iter().any(|c| &c.regime == name || c.checks.iter().any(|k| &k.name == name));
            assert!(known, "{} cites {name}, which the suite did not run", path.path);
        }
    }
    let paths: Vec<&str> = report.paths.iter().map(|p| p.path.as_str()).collect();
    for path in [
        "release/sign-test",
        "release/harm-incidence",
        "release/mean-loss-product",
        "release/regression",
        "release/eligibility",
        "release/missing-results",
        "release/family",
        "release/adaptive-veto",
        "interval/source-mean-bound",
        "label/direction",
        "paired/cluster-sign-test",
        "search/pruning",
        "critical/zero-event-bound",
        "metrics/cluster-bootstrap",
        "plan/normal-approximation",
    ] {
        assert!(paths.contains(&path), "{path} is not listed in {paths:?}");
    }

    let detected: Vec<(&str, &str, bool)> = report.controls.iter().map(|c| (c.procedure.as_str(), c.check.as_str(), c.detected)).collect();
    for (procedure, check) in [
        ("no_interval", "margin/harm-incidence reference_agreement"),
        ("no_interval", "independent_bernoulli interval_issued"),
        ("pooled_pairs", "duplication/500-pairs false_approval"),
        ("pooled_pairs", "repeated_trials false_approval"),
        ("wald_interval", "rare-harm/sources=30 false_approval"),
        ("wald_interval", "skewed-severity coverage_low"),
        ("complete_case", "missing-loss false_approval"),
        ("complete_case", "hidden_failures false_approval"),
        ("unadjusted_family", "many_candidates family_false_approval"),
        ("peeking", "independent_bernoulli false_approval"),
        ("sign_count_pruning", "pruning/strictly-better-kept"),
        ("always_abstain", "deterministic_model power"),
        ("always_abstain", "sign/sources=12 power"),
    ] {
        assert!(detected.contains(&(procedure, check, true)), "{procedure} must fail {check}: {:?}", report.controls);
    }
    for control in &report.controls {
        assert!(control.production_passed && control.detected, "{control:?}");
        assert!(control.invalid_observed != control.production_observed, "{control:?}");
    }

    let page = render_markdown(&report);
    let headings = [
        "## Exact layer",
        "## Power and error curves",
        "## Interval coverage",
        "## Monte Carlo checks",
        "## Reported, not gated",
        "## Negative controls",
        "## Inference paths",
    ];
    for heading in headings {
        assert!(page.contains(heading), "missing {heading}");
    }
    assert!(page.contains("deterministic_model") && page.contains("Result: PASS") && page.contains("--seed"), "{page}");
    report.cells[0].checks.push(at_most("false_approval", 60, 60, 0.05, 1e-6));
    report.finish();
    assert!(!report.all_passed && report.summary.failed.iter().any(|f| f.contains("false_approval")), "{:?}", report.summary);
    assert!(render_markdown(&report).contains("Result: FAIL"));
}

#[test]
fn an_always_abstaining_procedure_fails_the_usefulness_benchmarks() {
    let config = fast();
    let cells = benchmark::run_cells(&config, Procedure::AlwaysAbstain, |_| true);
    let level = benchmark::policy(&config).per_check_level;
    assert!(cells.iter().all(|c| c.approve.count == 0 && c.regress.count == 0));
    let failing: Vec<&CellResult> = cells.iter().filter(|c| c.checks.iter().any(|k| k.name == "power" && !k.passed)).collect();
    assert!(failing.iter().any(|c| c.claim == "better") && failing.iter().any(|c| c.claim == "within_5pp"), "{}", failing.len());
    assert!(cells.iter().all(|c| c.checks.iter().filter(|k| k.name == "power").all(|k| !k.passed && k.p_value.unwrap() < level)));
    assert!(
        cells.iter().all(|c| c.checks.iter().filter(|k| k.name == "false_approval").all(|k| k.passed)),
        "abstaining is valid, only useless"
    );
    let exact = exact::run(Procedure::AlwaysAbstain);
    assert!(failed(&case(&exact, "sign/sources=12").checks).contains(&"power"));
    assert!(failed(&case(&exact, "margin/harm-incidence").checks).contains(&"power"));
}

#[test]
fn exact_interval_loss_fails_even_with_identical_decisions() {
    let production = exact::run(Procedure::Production);
    let mutant = exact::run(Procedure::NoInterval(Claim::Within(0.05)));
    let within = mutant.iter().filter(|row| row.claim == "within_5pp");
    assert!(within.clone().count() >= 6);
    for row in within {
        let original = case(&production, &row.name);
        assert_eq!(row.decisions, original.decisions);
        assert!(original.reference_agrees);
        assert!(failed(&row.checks).contains(&"reference_agreement"), "{}", row.name);
        for point in &row.points {
            near(serde_json::to_value(point).unwrap()["not_issued"].as_f64().unwrap(), 1.0, 1e-10);
        }
    }
}

#[test]
fn fixed_cells_detect_lost_intervals_independently_of_misses() {
    let cells = benchmark::run_cells(&fast(), Procedure::NoInterval(Claim::Within(0.05)), |s| {
        s.regime.guarantee == Guarantee::Fixed && s.claim == Claim::Within(0.05)
    });
    assert!(!cells.is_empty());
    for cell in cells {
        assert!(failed(&cell.checks).contains(&"interval_issued"), "{}", cell.id);
        let json = serde_json::to_value(cell).unwrap();
        assert_eq!(json["coverage"]["issued"], 0);
        assert!(json["coverage"]["miss_low"]["miss_given_issued"].is_null());
    }
}

#[test]
fn missing_grades_have_two_denominators_and_no_unmeasured_labels() {
    let cells = benchmark::run_cells(&fast(), Procedure::Production, |s| s.id == "hidden_failures/within_5pp/sources=12/effect=-0.60");
    let cell = serde_json::to_value(&cells[0]).unwrap();
    for key in ["label_better", "label_worse", "paired_difference"] {
        assert!(cell.get(key).is_none(), "{key}");
    }
    let coverage = &cell["coverage"];
    assert_eq!(coverage["issued"], 57);
    assert_eq!(coverage["replications"], 60);
    let low = &coverage["miss_low"];
    near(low["miss_given_issued"]["rate"].as_f64().unwrap(), 2.0 / 57.0, 1e-12);
    near(low["issued_and_miss"]["rate"].as_f64().unwrap(), 2.0 / 60.0, 1e-12);
}

#[test]
fn reported_extremes_keep_their_own_bounds_and_costs_average_like_for_like() {
    let mut report = run_validation_suite(&ValidationConfig { replications: 1, ..fast() }).unwrap();
    report.cells.retain(|cell| cell.regime == "unequal_sizes" && cell.sources == 60 && cell.effect == 0.0);
    assert_eq!(report.cells.len(), 2);
    for (cell, (count, episodes)) in report.cells.iter_mut().zip([(10, 400.0), (62, 600.0)]) {
        cell.mean_episodes = episodes;
        cell.scheduled_episodes = episodes;
        cell.checks = vec![Check { gating: false, ..at_most("coverage_low", count, 100, cell.nominal, 0.05) }];
    }
    let page = render_markdown(&report);
    assert!(page.contains("| unequal_sizes | within_5pp | coverage_low | 1 | 0.6200 | 0.0500 |"));
    assert!(page.contains("| unequal_sizes | better | coverage_low | 1 | 0.1000 | 0.0250 |"));
    assert!(page.contains("500 of 500 scheduled episodes"));
}
