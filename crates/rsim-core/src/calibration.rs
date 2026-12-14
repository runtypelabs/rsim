//! Monte Carlo decision-coverage calibration for `rsim` statistical decision rules.
//!
//! Simulates identical arms, boundary/near-margin losses, unequal cluster sizes, differential
//! missingness, and adaptive two-stage pilots under known distributions to verify that
//! empirical false-approval and false-rejection rates respect the configured family-wise error rate.

mod benchmark;
mod exact;
pub(crate) mod population;
pub(crate) mod procedure;
#[cfg(test)]
pub(crate) use benchmark::run_status;
mod reference;
mod report;
#[cfg(test)]
mod validation_tests;

pub use benchmark::run_validation_suite;
pub use population::{Guarantee, Truth};
pub use report::{
    CellResult, Check, ControlResult, Coverage, CoverageSide, ExactPoint, ExactResult, PathCoverage, Policy, Rate, RegimeSummary, Summary,
    Sup, Tier, VALIDATION_SCHEMA, ValidationConfig, ValidationReport, render_markdown,
};

use crate::evidence::{Contract, Evidence, Outcome, Schedule, Slot, assess, assess_scheduled, trials_to_settle};
use crate::stats::Observation;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationConfig {
    pub replications: usize,
    pub seed: u64,
    pub margin: f64,
    pub alpha: f64,
}

impl Default for CalibrationConfig {
    fn default() -> Self {
        Self { replications: 300, seed: 0xCA11_B8A7, margin: 0.05, alpha: 0.05 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationRegimeResult {
    pub name: String,
    pub description: String,
    pub replications: usize,
    pub decision_met_count: usize,
    pub regression_count: usize,
    pub insufficient_count: usize,
    pub false_approval_rate: Option<f64>,
    pub false_rejection_rate: Option<f64>,
    pub power: Option<f64>,
    pub max_allowed_error: f64,
    pub passed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationReport {
    pub config: CalibrationConfig,
    pub regimes: Vec<CalibrationRegimeResult>,
    pub all_passed: bool,
}

fn obs(variant: &str, scenario: &str, trial: usize, passed: bool) -> Observation {
    Observation {
        variant_id: variant.to_string(),
        scenario_id: scenario.to_string(),
        trial,
        passed,
        score: if passed { 1.0 } else { 0.0 },
        cost_usd: 0.01,
        latency_ms: 10,
    }
}

/// Samples a correlated pair `(baseline_pass, candidate_pass)` for a scenario whose latent
/// baseline difficulty is `p_base`, applying shift `delta` to the candidate pass probability.
fn sample_paired_arm(
    rng: &mut StdRng,
    cluster_sizes: &[usize],
    trials: usize,
    mean_p_base: f64,
    cluster_spread: f64,
    true_delta: f64,
) -> (Vec<Observation>, Vec<Observation>, Vec<(String, String)>) {
    let mut base = Vec::new();
    let mut cand = Vec::new();
    let mut cluster_map = Vec::new();
    let mut scenario_idx = 0usize;

    for (c_idx, &size) in cluster_sizes.iter().enumerate() {
        let cluster_id = format!("c{c_idx}");
        let jitter: f64 = rng.random_range(-cluster_spread..=cluster_spread);
        let min_pb = (0.02 + (-true_delta).max(0.0)).min(0.95);
        let max_pb = (0.98 - true_delta.max(0.0)).max(min_pb);
        let p_b = (mean_p_base + jitter).clamp(min_pb, max_pb);
        let p_c = (p_b + true_delta).clamp(0.0, 1.0);
        for _ in 0..size {
            let sid = format!("s{scenario_idx}");
            scenario_idx += 1;
            cluster_map.push((sid.clone(), cluster_id.clone()));
            for t in 0..trials {
                // Exact uniform marginals with positive within-pair coupling (rho = 0.7):
                // P(u_b < p_b) == p_b and P(u_c < p_c) == p_c exactly, so E[cand - base] == true_delta.
                let (u_b, u_c) = if rng.random::<f64>() < 0.70 {
                    let u: f64 = rng.random();
                    (u, u)
                } else {
                    (rng.random::<f64>(), rng.random::<f64>())
                };
                base.push(obs("base", &sid, t, u_b < p_b));
                cand.push(obs("cand", &sid, t, u_c < p_c));
            }
        }
    }
    (base, cand, cluster_map)
}

fn monte_carlo_allowance(alpha: f64, replications: usize) -> f64 {
    alpha + 3.0 * crate::stats::variance_of_mean(alpha * (1.0 - alpha), replications.max(1)).sqrt()
}

fn lookup_cluster(map: &[(String, String)], scenario_id: &str) -> String {
    map.iter().find(|(s, _)| s == scenario_id).map_or_else(|| scenario_id.to_string(), |(_, c)| c.clone())
}

/// Runs the full decision-coverage calibration suite across identical arms, boundary/near-margin
/// losses, unequal cluster sizes, differential missingness, and adaptive two-stage pilots.
#[must_use]
pub fn run_calibration_suite(config: &CalibrationConfig) -> CalibrationReport {
    let reps = config.replications.max(1);
    let mut rng = StdRng::seed_from_u64(config.seed);
    let contract = Contract { margin: Some(config.margin), alpha: config.alpha };
    let max_err = monte_carlo_allowance(config.alpha, reps);

    let mut regimes = Vec::new();
    // Runs one regime. A wrong approval is the error under test unless `identical`, where a wrong rejection is.
    let mut regime = |name: &str, description: String, identical: bool, trial: &mut dyn FnMut(&mut StdRng) -> Option<Evidence>| {
        let (mut met, mut reg, mut ins) = (0usize, 0usize, 0usize);
        for _ in 0..reps {
            match trial(&mut rng).map(|e| e.outcome) {
                Some(Outcome::DecisionMet) => met += 1,
                Some(Outcome::Regression) => reg += 1,
                _ => ins += 1,
            }
        }
        let met_rate = crate::stats::count_ratio(met, reps);
        let error_rate = if identical { crate::stats::count_ratio(reg, reps) } else { met_rate };
        regimes.push(CalibrationRegimeResult {
            name: name.into(),
            description,
            replications: reps,
            decision_met_count: met,
            regression_count: reg,
            insufficient_count: ins,
            false_approval_rate: (!identical).then_some(error_rate),
            false_rejection_rate: identical.then_some(error_rate),
            power: identical.then_some(met_rate),
            max_allowed_error: max_err,
            passed: error_rate <= max_err,
        });
    };

    // 1. Identical arms (true delta = 0.0, well inside margin): verify false-rejection rate <= alpha.
    regime("identical_arms", "64 clusters x 2 trials, true delta=0.0 vs 5pp margin".into(), true, &mut |rng| {
        let (base, cand, cmap) = sample_paired_arm(rng, &[1; 64], 2, 0.85, 0.12, 0.0);
        assess(&base, &cand, contract, |s| lookup_cluster(&cmap, s))
    });

    // 2. Exact boundary loss (true delta = -margin): verify false-approval rate <= alpha.
    let description = "40 clusters x 4 trials, true delta=-margin (non-inferiority boundary)".into();
    regime("boundary_loss_exact_margin", description, false, &mut |rng| {
        let (base, cand, cmap) = sample_paired_arm(rng, &[1; 40], 4, 0.85, 0.10, -config.margin);
        assess(&base, &cand, contract, |s| lookup_cluster(&cmap, s))
    });

    // 3. Sparse / rare cluster regression (10 clusters x 10 trials):
    // scale the generated loss strictly past `config.margin` so larger `--margin` values still
    // test a genuine regression beyond the requested boundary.
    let target_loss = (config.margin * 1.6).max(config.margin + 0.03).min(config.margin.midpoint(1.0));
    let regressing_share = (target_loss / 0.80).clamp(0.05, 0.95);
    let per_trial_loss = (target_loss / regressing_share).clamp(0.05, 1.0);
    let description = format!(
        "10 clusters x 10 trials, {:.0}% clusters regress sharply (true delta=-{:.1}pp < -{:.1}pp margin)",
        regressing_share * 100.0,
        target_loss * 100.0,
        config.margin * 100.0
    );
    regime("sparse_cluster_regression", description, false, &mut |rng| {
        let mut base = Vec::new();
        let mut cand = Vec::new();
        for c in 0..10 {
            let sid = format!("s{c}");
            let regressing_cluster = rng.random::<f64>() < regressing_share;
            for t in 0..10 {
                base.push(obs("base", &sid, t, true));
                cand.push(obs("cand", &sid, t, !regressing_cluster || rng.random::<f64>() >= per_trial_loss));
            }
        }
        assess(&base, &cand, contract, std::string::ToString::to_string)
    });

    // 4. Unequal cluster sizes: 1 dominant cluster of 25 scenarios + 5 singleton clusters, true delta = -0.08.
    let description = "6 clusters sized [25,1,1,1,1,1] (k_eff=1.42) at true delta=-0.08".into();
    regime("unequal_cluster_sizes", description, false, &mut |rng| {
        let (base, cand, cmap) = sample_paired_arm(rng, &[25, 1, 1, 1, 1, 1], 2, 0.85, 0.10, -(config.margin + 0.03));
        assess(&base, &cand, contract, |s| lookup_cluster(&cmap, s))
    });

    // 5. Differential informative missingness: candidate drops hard failures as NotComparable.
    let description = "60 clusters x 2 trials, true delta=-0.10 with 80% of candidate losses dropped as NotComparable".into();
    regime("differential_missingness", description, false, &mut |rng| {
        let (base, mut cand, cmap) = sample_paired_arm(rng, &[1; 60], 2, 0.85, 0.10, -(config.margin + 0.05));
        // Informative missingness: 80% of candidate losses become NotComparable.
        let mut base_passed = base.iter().map(|b| b.passed);
        cand.retain(|c| !(base_passed.next() == Some(true) && !c.passed && rng.random::<f64>() < 0.80));
        let rows: std::collections::HashSet<Slot<'_>> = base.iter().map(|o| (o.scenario_id.as_str(), o.trial)).collect();
        let schedule = Schedule { scheduled: Some(rows.len()), slots: &rows, baseline_finished: &rows, candidate_finished: &rows };
        assess_scheduled(&base, &cand, contract, |s| lookup_cluster(&cmap, s), &schedule, false)
    });

    // 6. Adaptive two-stage pilot at the exact non-inferiority boundary (true delta = -margin).
    let description = "40 clusters, pilot_trials=3..10 at true delta=-margin with two-stage alpha spending".into();
    regime("adaptive_pilot_boundary", description, false, &mut |rng| {
        let (pilot_trials, max_trials) = (3usize, 10usize);
        let (base, cand, cmap) = sample_paired_arm(rng, &[1; 40], max_trials, 0.85, 0.08, -config.margin);
        let first = |obs: &[Observation], trials| -> Vec<Observation> { obs.iter().filter(|o| o.trial < trials).cloned().collect() };
        let cluster_of = |s: &str| lookup_cluster(&cmap, s);
        let pilot = assess(&first(&base, pilot_trials), &first(&cand, pilot_trials), contract, cluster_of);
        let trials = pilot.and_then(|e| trials_to_settle(&e, contract.alpha, max_trials)).unwrap_or(pilot_trials).max(pilot_trials);
        assess(&first(&base, trials), &first(&cand, trials), contract.with_adaptive_pilot(), cluster_of)
    });

    let all_passed = regimes.iter().all(|r| r.passed);
    CalibrationReport { config: config.clone(), regimes, all_passed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_coverage_calibration_passes_all_regimes() {
        let report = run_calibration_suite(&CalibrationConfig { replications: 80, seed: 0xCA11_B8A7, margin: 0.05, alpha: 0.05 });
        for r in &report.regimes {
            assert!(
                r.passed,
                "regime `{}` failed calibration: far={:?} frr={:?} max_allowed={:.4} (met={}, reg={}, ins={})",
                r.name,
                r.false_approval_rate,
                r.false_rejection_rate,
                r.max_allowed_error,
                r.decision_met_count,
                r.regression_count,
                r.insufficient_count
            );
        }
        assert!(report.all_passed);
    }

    #[test]
    fn zero_event_bound_is_monotone_when_single_mild_loss_appears() {
        let mut base = Vec::new();
        let mut cand = Vec::new();
        for c in 0..10 {
            for t in 0..10 {
                base.push(obs("b", &format!("s{c}"), t, true));
                cand.push(obs("c", &format!("s{c}"), t, true));
            }
        }
        let contract = Contract::new(Some(0.05), 1);
        let clean = assess(&base, &cand, contract, ToString::to_string).unwrap();
        assert_eq!(clean.outcome, Outcome::InsufficientEvidence);

        // Flip 1 of 10 trials in 1 of 10 clusters: strictly worse sample must never jump to DecisionMet!
        cand[0].passed = false;
        let one_loss = assess(&base, &cand, contract, ToString::to_string).unwrap();
        assert!(
            one_loss.bound_low <= clean.bound_low,
            "lower bound jumped up on a worse sample: clean={} vs one_loss={}",
            clean.bound_low,
            one_loss.bound_low
        );
        assert_eq!(one_loss.outcome, Outcome::InsufficientEvidence);
    }

    #[test]
    fn calibrate_supports_large_margins_and_cluster_pruning_preserves_magnitudes() {
        let report = run_calibration_suite(&CalibrationConfig { replications: 30, seed: 0xCA11_B8A7, margin: 0.50, alpha: 0.05 });
        assert!(report.all_passed, "large margin calibration failed: {:?}", report.regimes);

        // 20 clusters x 100 pairs: 19 clusters have 1 loss each (-0.01), 1 cluster has 100 wins (+1.0).
        // Candidate is strictly better (+81 pairs) and must NEVER be pruned.
        let mut base = Vec::new();
        let mut cand = Vec::new();
        for c in 0..20 {
            let sid = format!("c{c}");
            for t in 0..100 {
                if c == 0 {
                    base.push(obs("b", &sid, t, false));
                    cand.push(obs("c", &sid, t, true));
                } else {
                    let lose = t == 0;
                    base.push(obs("b", &sid, t, true));
                    cand.push(obs("c", &sid, t, !lose));
                }
            }
        }
        assert_eq!(crate::stats::should_prune_candidate_clustered(&base, &cand, 6, 20, 1, ToString::to_string), None);
    }
}
