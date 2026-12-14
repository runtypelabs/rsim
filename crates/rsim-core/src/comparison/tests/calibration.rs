use super::*;
use crate::calibration::population::{Mode, REGIMES, Sample};
use crate::calibration::procedure::{Design, Label, Procedure, Reading};
use crate::calibration::run_status;
use rand::{SeedableRng, rngs::StdRng};

struct Panel {
    spec: RunSpec,
    observations: HashMap<String, Vec<Observation>>,
    measures: Vec<EpisodeMeasure>,
}

impl Panel {
    fn new(design: &Design) -> Self {
        let mut spec = minimal_spec();
        spec.trials = design.trials;
        spec.decision = Some(DecisionSpec {
            margin: design.claim.margin(),
            pilot_trials: match design.mode {
                Mode::Pilot(n) => Some(n),
                _ => None,
            },
        });
        if design.mode == Mode::EarlyStop {
            spec.strategy = SearchStrategy::EarlyStop;
        }
        for i in 0..design.candidates {
            let mut arm = spec.variants[0].clone();
            arm.id = format!("candidate-{i}");
            arm.name.clone_from(&arm.id);
            arm.is_baseline = false;
            spec.variants.push(arm);
        }
        Self { spec, observations: HashMap::new(), measures: Vec::new() }
    }

    fn pair(&mut self, trial: usize, outcomes: impl Iterator<Item = Option<bool>>) {
        let scenario_id = &self.spec.scenarios.last().unwrap().id;
        for (arm, pass) in self.spec.variants.iter().zip(outcomes) {
            let Some(passed) = pass else { continue };
            self.measures.push(EpisodeMeasure {
                variant_id: arm.id.clone(),
                scenario_id: scenario_id.clone(),
                trial,
                cache_hit: false,
                scope: Scope::EndToEnd,
                cost_usd: 0.01,
                duration_ms: 1,
                replay_comparison: None,
                critical_failure: None,
                guards: None,
                fingerprint: None,
            });
            self.observations.entry(arm.id.clone()).or_default().push(Observation {
                variant_id: arm.id.clone(),
                scenario_id: scenario_id.clone(),
                trial,
                passed,
                score: f64::from(passed),
                cost_usd: 0.01,
                latency_ms: 1,
            });
        }
    }

    fn report(mut self, samples: &[Sample], readings: &[Reading]) -> (Vec<VariantComparison>, ReleaseStatus) {
        let template = self.spec.scenarios.pop().unwrap();
        let scenarios: usize = samples[0].iter().map(|s| s.scenarios.len()).sum();
        let completed = readings[0].pairs_run / scenarios;
        let scheduled_trials = if readings[0].pruned { self.spec.trials } else { completed };
        for (cluster, source) in samples[0].iter().enumerate() {
            for (index, trials) in source.scenarios.iter().enumerate() {
                let mut scenario = template.clone();
                scenario.id = format!("s{}", self.spec.scenarios.len());
                scenario.cluster = Some(format!("g{cluster:05}"));
                self.spec.scenarios.push(scenario);
                for (trial, pair) in trials.iter().take(scheduled_trials).enumerate() {
                    let outcomes = samples.iter().take(if trial < completed { samples.len() } else { 0 }).map(|sample| {
                        let observation = &sample[cluster].scenarios[index][trial];
                        assert_eq!(pair.baseline, observation.baseline);
                        observation.candidate
                    });
                    self.pair(trial, std::iter::once(Some(pair.baseline)).chain(outcomes));
                }
            }
        }
        let mut pruned = HashMap::new();
        if readings[0].pruned {
            pruned.insert(self.spec.variants[1].id.clone(), PruneReason::Statistical("early stop".into()));
        }
        let inputs = ComparisonInputs {
            scheduled_trials,
            spec: &self.spec,
            scenarios: scenario_index(&self.spec),
            baseline_id: "base",
            observations: &self.observations,
            records: &[],
            carried: &[],
            results: &[],
            pruned: &pruned,
        };
        let mut rows = compare_variants_measured(&inputs, &self.measures, None);
        apply_design_vetoes(&mut rows, crate::plan::search_only(&self.spec, false), false);
        let status = run_release(&rows, true, false).status;
        (rows, status)
    }
}

#[test]
fn calibration_matches_measured_variants_and_run_release() {
    let mut rng = StdRng::seed_from_u64(71);
    let mut pruned = false;
    for regime in REGIMES {
        for &claim in regime.claims {
            let design = Design { claim, candidates: regime.candidates, mode: regime.mode, trials: regime.trials, labels: true };
            for &effect in regime.effects.of(false) {
                let samples = (regime.population)(effect).sample(60, design.trials, design.candidates, &mut rng);
                let readings: Vec<_> = samples.iter().map(|sample| Procedure::Production.read(sample, &design)).collect();
                let (rows, status) = Panel::new(&design).report(&samples, &readings);
                let case = format!("{} {claim:?} {effect}", regime.name);
                assert_eq!(status, run_status(&readings), "{case}");
                assert_eq!(rows.len(), readings.len() + 1);
                for (row, reading) in rows.iter().skip(1).zip(readings) {
                    pruned |= reading.pruned;
                    assert_eq!(reading.pruned, row.pruned, "{case}");
                    let expected = row.evidence.as_ref().unwrap();
                    let actual = reading.evidence.as_ref().unwrap();
                    assert_eq!(expected.release.status, actual.release.status, "{case}");
                    assert_eq!(expected.release.error_rate, actual.release.error_rate, "{case}");
                    assert_eq!(expected.release.approve_p, actual.release.approve_p, "{case}");
                    assert_eq!(expected.clusters, actual.clusters, "{case}");
                    assert_eq!(expected.interval.as_ref().map(|i| (i.low, i.high)), reading.interval, "{case}");
                    assert_eq!(row.paired.as_ref().map(|p| p.conclusion), reading.paired, "{case}");
                    let label = match row.verdict.as_str() {
                        "BETTER" => Label::Better,
                        "WORSE" => Label::Worse,
                        _ => Label::Neither,
                    };
                    assert_eq!(label, reading.label, "{case}");
                }
            }
        }
    }
    assert!(pruned);
}
