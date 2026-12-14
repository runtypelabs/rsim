use super::population::{Guarantee, Truth};
use super::reference::clopper_pearson;
use serde::Serialize;
use std::fmt::Write as _;

pub const VALIDATION_SCHEMA: &str = "rsim-statistical-validation/v1";
pub(crate) const SUITE_FALSE_ALARM: f64 = 0.001;
pub(crate) const POWER_FLOOR: f64 = 0.8;
pub(crate) const DETECTION_POWER: f64 = 0.9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Fast,
    Extended,
}

impl Tier {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Extended => "extended",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidationConfig {
    pub tier: Tier,
    pub replications: usize,
    pub seed: u64,
}

impl ValidationConfig {
    #[must_use]
    pub fn new(tier: Tier) -> Self {
        Self { tier, replications: if tier == Tier::Fast { 60 } else { 5_000 }, seed: 0xCA11_B8A7 }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Policy {
    pub suite_false_alarm: f64,
    pub checks: usize,
    pub per_check_level: f64,
    pub acceptable_inflation: f64,
    pub power_floor: f64,
    pub detection_power: f64,
    pub rule: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Rate {
    pub count: usize,
    pub rate: f64,
    pub low: f64,
    pub high: f64,
}

impl Rate {
    pub(crate) fn of(count: usize, replications: usize) -> Self {
        let (low, high) = clopper_pearson(count, replications, 0.05);
        Self { count, rate: count as f64 / replications.max(1) as f64, low, high }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub gating: bool,
    pub passed: bool,
    pub rule: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bound: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detectable: Option<f64>,
}

impl Check {
    pub(crate) fn exact(name: &str, observed: f64, bound: Option<f64>, passed: bool) -> Self {
        Self {
            name: name.into(),
            gating: true,
            passed,
            rule: "exact".into(),
            bound,
            observed: Some(observed),
            p_value: None,
            detectable: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverageSide {
    pub miss_given_issued: Option<Rate>,
    pub issued_and_miss: Rate,
}

#[derive(Debug, Clone, Serialize)]
pub struct Coverage {
    pub issued: usize,
    pub replications: usize,
    pub miss_low: CoverageSide,
    pub miss_high: CoverageSide,
    pub mean_width: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CellResult {
    pub id: String,
    pub regime: String,
    pub guarantee: Guarantee,
    pub claim: String,
    pub sources: usize,
    pub trials: usize,
    pub candidates: usize,
    pub effect: f64,
    pub truth: Truth,
    pub nominal: f64,
    pub replications: usize,
    pub approve: Rate,
    pub regress: Rate,
    pub abstain: Rate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pruned: Option<Rate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family_any_approved: Option<Rate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_approved: Option<Rate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_approve: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_regress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_better: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_worse: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_difference: Option<f64>,
    pub mean_episodes: f64,
    pub scheduled_episodes: f64,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegimeSummary {
    pub name: String,
    pub probes: String,
    pub guarantee: Guarantee,
    pub trials: usize,
    pub candidates: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Sup {
    pub value: f64,
    pub at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExactPoint {
    pub label: String,
    pub truth: Truth,
    pub approve: f64,
    pub regress: f64,
    pub reference_approve: f64,
    pub reference_regress: f64,
    pub not_issued: f64,
    pub miss_low: f64,
    pub miss_high: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExactResult {
    pub name: String,
    pub claim: String,
    pub sources: usize,
    pub trials: usize,
    pub tables: usize,
    pub populations: usize,
    pub nominal: f64,
    pub sup_false_approval: Sup,
    pub sup_false_regression: Sup,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sup_miss_low: Option<Sup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sup_miss_high: Option<Sup>,
    pub reference_agrees: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disagreement: Option<String>,
    pub points: Vec<ExactPoint>,
    pub checks: Vec<Check>,
    pub decisions: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControlResult {
    pub procedure: String,
    pub check: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replications: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bound: Option<f64>,
    pub production_observed: f64,
    pub invalid_observed: f64,
    pub production_passed: bool,
    pub detected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PathCoverage {
    pub path: String,
    pub status: String,
    pub claim: String,
    pub covered_by: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Summary {
    pub checks: usize,
    pub gating: usize,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidationReport {
    pub schema: String,
    pub config: ValidationConfig,
    pub all_passed: bool,
    pub summary: Summary,
    pub policy: Policy,
    pub paths: Vec<PathCoverage>,
    pub regimes: Vec<RegimeSummary>,
    pub exact: Vec<ExactResult>,
    pub datasets: Vec<Check>,
    pub controls: Vec<ControlResult>,
    pub cells: Vec<CellResult>,
}

impl ValidationReport {
    pub(crate) fn finish(&mut self) {
        let mut summary = Summary::default();
        let owned = self
            .exact
            .iter()
            .flat_map(|case| case.checks.iter().map(|check| (case.name.as_str(), check)))
            .chain(self.datasets.iter().map(|check| ("dataset", check)))
            .chain(self.cells.iter().flat_map(|cell| cell.checks.iter().map(|check| (cell.id.as_str(), check))));
        for (owner, check) in owned {
            summary.checks += 1;
            summary.gating += usize::from(check.gating);
            if check.gating && !check.passed {
                summary.failed.push(format!("{owner}: {}", check.name));
            }
        }
        for control in &self.controls {
            summary.checks += 1;
            summary.gating += 1;
            if !control.detected {
                summary.failed.push(format!("control {} was not caught by {}", control.procedure, control.check));
            }
        }
        for path in self.paths.iter().filter(|path| path.status != "not_inference" && path.covered_by.is_empty()) {
            summary.failed.push(format!("{} has no calibration", path.path));
        }
        self.all_passed = summary.failed.is_empty();
        self.summary = summary;
    }
}

fn bar(rate: f64) -> String {
    let filled = (rate.clamp(0.0, 1.0) * 10.0).round() as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled))
}

fn distinct<T: PartialEq + Clone>(values: impl Iterator<Item = T>) -> Vec<T> {
    let mut seen = Vec::new();
    for value in values {
        if !seen.contains(&value) {
            seen.push(value);
        }
    }
    seen
}

fn curves(out: &mut String, report: &ValidationReport) {
    for regime in &report.regimes {
        let cells: Vec<&CellResult> = report.cells.iter().filter(|cell| cell.regime == regime.name).collect();
        let Some(largest) = cells.iter().max_by_key(|cell| cell.sources) else { continue };
        let slice = cells.iter().filter(|cell| cell.sources == largest.sources);
        let mean = |pick: fn(&CellResult) -> f64| slice.clone().map(|cell| pick(cell)).sum::<f64>() / slice.clone().count() as f64;
        let _ = writeln!(
            out,
            "\n### {}\n\n{}. {}, {} trial(s) per scenario, {} candidate(s). Mean evaluation cost at {} sources: {:.0} of {:.0} scheduled episodes.",
            regime.name,
            regime.probes,
            if regime.guarantee == Guarantee::Fixed { "Fixed-design guarantee" } else { "Stress test" },
            regime.trials,
            regime.candidates,
            largest.sources,
            mean(|cell| cell.mean_episodes),
            mean(|cell| cell.scheduled_episodes)
        );
        for claim in distinct(cells.iter().map(|cell| cell.claim.clone())) {
            let sizes = distinct(cells.iter().map(|cell| cell.sources));
            let header: Vec<String> = sizes.iter().map(|sources| format!("{sources} sources")).collect();
            let _ = writeln!(
                out,
                "\nClaim `{claim}`: approve / regress / abstain rate\n\n| effect | {} |\n|---|{}",
                header.join(" | "),
                "---|".repeat(sizes.len())
            );
            for effect in distinct(cells.iter().map(|cell| cell.effect)) {
                let row: Vec<String> = sizes
                    .iter()
                    .map(|sources| {
                        cells.iter().find(|cell| cell.claim == claim && cell.sources == *sources && cell.effect == effect).map_or_else(
                            String::new,
                            |cell| {
                                let null =
                                    cell.checks.iter().any(|check| check.name == "false_approval" || check.name == "approval_withheld");
                                format!(
                                    "{} {:.3}{} / {:.3} / {:.3}",
                                    bar(cell.approve.rate),
                                    cell.approve.rate,
                                    if null { "†" } else { "" },
                                    cell.regress.rate,
                                    cell.abstain.rate
                                )
                            },
                        )
                    })
                    .collect();
                let _ = writeln!(out, "| {effect:+.2} | {} |", row.join(" | "));
            }
        }
    }
}

fn coverage(out: &mut String, report: &ValidationReport) {
    let _ = writeln!(
        out,
        "\nFor each one-sided bound: worst issued-and-missed rate over effects (denominator: all replications), then worst miss rate given issuance. \
         The two maxima can come from different effects. Issuance totals and mean widths pool effects. Fixed cells require issuance; stress bounds are descriptive. \
         For many_candidates, coverage and labels are marginal for candidate 0: labels use 0.05/K; bounds use the claim tail after dividing by K. \
         No joint or simultaneous coverage is claimed.\n\n| regime | claim | sources | tail | issued / runs | low joint / conditional | high joint / conditional | mean width |\n|---|---|---|---|---|---|---|---|"
    );
    let keys = distinct(
        report.cells.iter().filter(|cell| cell.coverage.is_some()).map(|cell| (cell.regime.clone(), cell.claim.clone(), cell.sources)),
    );
    for (regime, claim, sources) in keys {
        let group: Vec<(&CellResult, &Coverage)> = report
            .cells
            .iter()
            .filter(|cell| cell.regime == regime && cell.claim == claim && cell.sources == sources)
            .filter_map(|cell| cell.coverage.as_ref().map(|coverage| (cell, coverage)))
            .collect();
        let issued: usize = group.iter().map(|(_, c)| c.issued).sum();
        let runs: usize = group.iter().map(|(_, c)| c.replications).sum();
        let side = |pick: fn(&Coverage) -> &CoverageSide| {
            let sides = group.iter().map(|(_, c)| pick(c));
            let joint = sides.clone().map(|s| s.issued_and_miss.rate).fold(0.0, f64::max);
            let conditional = sides.filter_map(|s| s.miss_given_issued.as_ref().map(|r| r.rate)).reduce(f64::max);
            format!("{joint:.4} / {}", conditional.map_or_else(|| "n/a".into(), |rate| format!("{rate:.4}")))
        };
        let width = if issued == 0 {
            "n/a".to_string()
        } else {
            let total = group.iter().filter_map(|(_, c)| Some(c.mean_width? * c.issued as f64)).sum::<f64>();
            format!("{:.3}", total / issued as f64)
        };
        let _ = writeln!(
            out,
            "| {regime} | {claim} | {sources} | {:.5} | {issued} / {runs} | {} | {} | {width} |",
            group[0].0.nominal,
            side(|c| &c.miss_low),
            side(|c| &c.miss_high)
        );
    }
}

#[must_use]
pub fn render_markdown(report: &ValidationReport) -> String {
    let mut out = String::new();
    let (config, policy) = (&report.config, &report.policy);
    let _ = writeln!(
        out,
        "# rsim statistical validation: {} suite\n\nResult: {} ({} of {} gating checks passed, {} checks in all).\n\n\
         Reproduce: `rsim calibrate --suite {} --replications {} --seed {} --out <dir>`\n\n\
         Each Monte Carlo cell runs {} seeded replications. Zero error inflation is accepted: a gating rate check fails when an exact \
         binomial test rejects \"true rate <= allowed rate\" at {:.2e}, sharing a {} false-alarm budget \
         across {} gating Monte Carlo tests (cell checks below plus production control reruns). Missed negative controls are not bounded. A usefulness check fails when the decision rate is significantly below {} where the reference \
         calculation puts it at or above that floor. `†` marks nulls or withheld approvals. PASS does not certify calibration; see detectable rates. `interval_issued` counts nonissuance.",
        config.tier.name(),
        if report.all_passed { "PASS" } else { "FAIL" },
        report.summary.gating - report.summary.failed.len().min(report.summary.gating),
        report.summary.gating,
        report.summary.checks,
        config.tier.name(),
        config.replications,
        config.seed,
        config.replications,
        policy.per_check_level,
        policy.suite_false_alarm,
        policy.checks,
        policy.power_floor
    );
    if !report.summary.failed.is_empty() {
        let _ = writeln!(out, "\n## Failed checks\n");
        for failure in &report.summary.failed {
            let _ = writeln!(out, "- {failure}");
        }
    }

    let _ = writeln!(
        out,
        "\n## Exact layer\n\nEvery possible table of source outcomes is enumerated and the production decision is weighted by its exact \
         probability over a grid of populations.\n\n| case | claim | sources x trials | tables | populations | allowed | worst false approval | worst false regression | worst miss low | worst miss high | matches reference |\n|---|---|---|---|---|---|---|---|---|---|---|"
    );
    let shown = |worst: Option<&Sup>| worst.map_or_else(|| "n/a".to_string(), |worst| format!("{:.5}", worst.value));
    for case in &report.exact {
        let _ = writeln!(
            out,
            "| {} | {} | {} x {} | {} | {} | {:.5} | {} | {} | {} | {} | {} |",
            case.name,
            case.claim,
            case.sources,
            case.trials,
            case.tables,
            case.populations,
            case.nominal,
            shown(Some(&case.sup_false_approval)),
            shown(Some(&case.sup_false_regression)),
            shown(case.sup_miss_low.as_ref()),
            shown(case.sup_miss_high.as_ref()),
            if case.reference_agrees { "yes" } else { "NO" }
        );
    }
    let _ = writeln!(
        out,
        "\n| case | population | true mean | approve | regress | reference approve | reference regress |\n|---|---|---|---|---|---|---|"
    );
    for (case, point) in report.exact.iter().flat_map(|case| case.points.iter().map(move |point| (case, point))) {
        let _ = writeln!(
            out,
            "| {} | {} | {:+.3} | {:.6} | {:.6} | {:.6} | {:.6} |",
            case.name, point.label, point.truth.mean, point.approve, point.regress, point.reference_approve, point.reference_regress
        );
    }
    let _ = writeln!(out, "\n| fixed dataset | holds |\n|---|---|");
    for check in &report.datasets {
        let _ = writeln!(out, "| {} | {} |", check.name, if check.passed { "yes" } else { "NO" });
    }

    let _ = writeln!(out, "\n## Power and error curves");
    curves(&mut out, report);
    let _ = writeln!(out, "\n## Interval coverage");
    coverage(&mut out, report);

    let _ = writeln!(
        out,
        "\n## Monte Carlo checks\n\nA gating check fails when its p-value is below {:.2e}. `detectable` is the smallest true rate a bound would have \
         caught with probability {}.\n\n| check | rule | gating | failed | smallest gating p-value | smallest detectable | reported only |\n|---|---|---|---|---|---|---|",
        policy.per_check_level, policy.detection_power
    );
    for name in distinct(report.cells.iter().flat_map(|cell| cell.checks.iter().map(|check| check.name.clone()))) {
        let checks: Vec<&Check> = report.cells.iter().flat_map(|cell| &cell.checks).filter(|check| check.name == name).collect();
        let gating: Vec<&&Check> = checks.iter().filter(|check| check.gating).collect();
        let smallest = |values: &mut dyn Iterator<Item = f64>| Some(values.fold(f64::INFINITY, f64::min)).filter(|least| least.is_finite());
        let _ = writeln!(
            out,
            "| {name} | {} | {} | {} | {} | {} | {} |",
            checks[0].rule,
            gating.len(),
            gating.iter().filter(|check| !check.passed).count(),
            smallest(&mut gating.iter().filter_map(|check| check.p_value))
                .map_or_else(|| "n/a".to_string(), |least| if least < 0.001 { format!("{least:.1e}") } else { format!("{least:.3}") }),
            smallest(&mut gating.iter().filter_map(|check| check.detectable))
                .map_or_else(|| "n/a".to_string(), |least| format!("{least:.3}")),
            checks.len() - gating.len()
        );
    }

    let mut outside = std::collections::BTreeMap::new();
    let rows = report
        .exact
        .iter()
        .map(|case| (&case.name, &case.claim, &case.checks))
        .chain(report.cells.iter().map(|cell| (&cell.regime, &cell.claim, &cell.checks)));
    for (place, claim, checks) in rows {
        for check in checks.iter().filter(|check| !check.gating && !check.passed) {
            let (count, worst) = outside.entry((place, claim, &check.name)).or_insert((0, check));
            *count += 1;
            if check.observed > worst.observed {
                *worst = check;
            }
        }
    }
    let _ = writeln!(
        out,
        "\n## Reported, not gated\n\nExploratory checks beyond their bound where no guarantee applies: a stress population breaks an assumption, or the method is \
         descriptive. These are not suite failures.\n\n| where | claim | check | cells beyond the bound | largest observed | bound |\n|---|---|---|---|---|---|"
    );
    for ((place, claim, name), (count, worst)) in outside {
        let show = |value: Option<f64>| value.map_or_else(|| "n/a".to_string(), |x| format!("{x:.4}"));
        let _ = writeln!(out, "| {place} | {claim} | {name} | {count} | {} | {} |", show(worst.observed), show(worst.bound));
    }

    let _ = writeln!(
        out,
        "\n## Negative controls\n\nEach known-invalid procedure must fail the named check that production passes.\n\n| procedure | check | replications | allowed | production | invalid procedure | caught |\n|---|---|---|---|---|---|---|"
    );
    for control in &report.controls {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {:.4} | {:.4} | {} |",
            control.procedure,
            control.check,
            control.replications.map_or_else(|| "exact".to_string(), |replications| replications.to_string()),
            control.bound.map_or_else(|| "n/a".to_string(), |bound| format!("{bound:.4}")),
            control.production_observed,
            control.invalid_observed,
            if control.detected { "yes" } else { "NO" }
        );
    }

    let _ = writeln!(out, "\n## Inference paths\n\n| path | status | claim | covered by |\n|---|---|---|---|");
    for path in &report.paths {
        let _ = writeln!(out, "| {} | {} | {} | {} |", path.path, path.status, path.claim, path.covered_by.join(", "));
    }
    out
}
