use super::reference::{Claim, Counts};
use rand::Rng;
use rand::rngs::StdRng;
use serde::Serialize;

pub(crate) const MARGIN: f64 = 0.05;
const BOTH: &[Claim] = &[Claim::Better, Claim::Within(MARGIN)];
const EFFECTS: Effects = Effects { fast: &[-0.6, -0.1, 0.0, 0.6], extended: &[-0.6, -0.3, -0.1, -0.05, 0.0, 0.1, 0.3, 0.6] };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pair {
    pub baseline: bool,
    pub candidate: Option<bool>,
}

impl Pair {
    pub(crate) const WIN: Self = Self { baseline: false, candidate: Some(true) };
    pub(crate) const TIE: Self = Self { baseline: true, candidate: Some(true) };
    pub(crate) const LOSS: Self = Self { baseline: true, candidate: Some(false) };
    pub(crate) const UNSCORED_LOSS: Self = Self { baseline: true, candidate: None };

    pub(crate) fn difference(self) -> f64 {
        f64::from(u8::from(self.candidate == Some(true))) - f64::from(u8::from(self.baseline))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Source {
    pub scenarios: Vec<Vec<Pair>>,
}

impl Source {
    pub(crate) fn repeated(pairs: &[Pair]) -> Self {
        Self { scenarios: vec![pairs.to_vec()] }
    }

    pub(crate) fn pairs(&self, trials: usize) -> impl Iterator<Item = Pair> + '_ {
        self.scenarios.iter().flat_map(move |scenario| scenario.iter().take(trials).copied())
    }
}

pub(crate) type Sample = Vec<Source>;

pub(crate) fn summarize(sample: &[Source], unscored_as_loss: bool) -> (Counts, Vec<usize>, Vec<f64>) {
    let mut counts = Counts::default();
    let (mut sizes, mut means) = (Vec::new(), Vec::new());
    for source in sample {
        let differences: Vec<f64> =
            source.pairs(usize::MAX).filter(|pair| unscored_as_loss || pair.candidate.is_some()).map(Pair::difference).collect();
        if differences.is_empty() {
            continue;
        }
        counts.sources += 1;
        counts.harmed += usize::from(differences.contains(&-1.0));
        counts.improved += usize::from(differences.iter().all(|d| *d == 1.0));
        counts.gained += usize::from(differences.contains(&1.0));
        counts.lost += usize::from(differences.iter().all(|d| *d == -1.0));
        sizes.push(differences.len());
        means.push(differences.iter().sum::<f64>() / differences.len() as f64);
    }
    (counts, sizes, means)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Truth {
    pub mean: f64,
    pub harmed: f64,
    pub improved: f64,
    pub gained: f64,
    pub lost: f64,
}

impl Truth {
    pub(crate) fn of(parts: impl Iterator<Item = (f64, Counts, f64)>) -> Self {
        let mut truth = Self { mean: 0.0, harmed: 0.0, improved: 0.0, gained: 0.0, lost: 0.0 };
        for (share, counts, mean) in parts {
            truth.mean += share * mean;
            truth.harmed += share * counts.harmed as f64;
            truth.improved += share * counts.improved as f64;
            truth.gained += share * counts.gained as f64;
            truth.lost += share * counts.lost as f64;
        }
        truth
    }

    pub(crate) fn approval_is_false(&self, claim: Claim) -> bool {
        match claim {
            Claim::Better => self.improved <= self.harmed + 1e-12,
            Claim::Within(margin) => self.mean <= -margin + 1e-12,
        }
    }

    pub(crate) fn regression_is_false(&self, claim: Claim) -> bool {
        match claim {
            Claim::Better => self.lost <= self.gained + 1e-12,
            Claim::Within(margin) => self.mean >= -margin - 1e-12,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SourceType {
    pub share: f64,
    pub baseline: f64,
    pub candidate: f64,
    pub coupling: f64,
    pub scenarios: usize,
}

impl SourceType {
    fn symmetric(effect: f64, coupling: f64) -> Self {
        Self { share: 1.0, baseline: 0.5 - effect / 2.0, candidate: 0.5 + effect / 2.0, coupling, scenarios: 1 }
    }

    fn loss_and_win(&self) -> (f64, f64) {
        let (b, c, coupled) = (self.baseline, self.candidate, self.coupling);
        (coupled * (b - c).max(0.0) + (1.0 - coupled) * b * (1.0 - c), coupled * (c - b).max(0.0) + (1.0 - coupled) * (1.0 - b) * c)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Population {
    pub types: Vec<SourceType>,
    pub repeat_trials: bool,
    pub unscored_failures: f64,
    pub copies: usize,
}

impl Population {
    fn of(types: Vec<SourceType>) -> Self {
        Self { types, repeat_trials: false, unscored_failures: 0.0, copies: 1 }
    }

    pub(crate) fn equal_complete_sources(&self) -> bool {
        self.copies == 1 && self.unscored_failures == 0.0 && self.types.iter().all(|t| t.scenarios == self.types[0].scenarios)
    }

    pub(crate) fn pairs_per_source(&self, trials: usize) -> usize {
        self.types[0].scenarios * trials
    }

    pub(crate) fn truth(&self, trials: usize) -> Truth {
        let mut truth = Truth { mean: 0.0, harmed: 0.0, improved: 0.0, gained: 0.0, lost: 0.0 };
        for kind in &self.types {
            let (loss, win) = kind.loss_and_win();
            let draws = (kind.scenarios * if self.repeat_trials { 1 } else { trials }) as f64;
            truth.mean += kind.share * (win - loss);
            truth.harmed += kind.share * (1.0 - (1.0 - loss).powf(draws));
            truth.improved += kind.share * win.powf(draws);
            truth.gained += kind.share * (1.0 - (1.0 - win).powf(draws));
            truth.lost += kind.share * loss.powf(draws);
        }
        truth
    }

    pub(crate) fn sample(&self, sources: usize, trials: usize, candidates: usize, rng: &mut StdRng) -> Vec<Sample> {
        let mut samples = vec![Vec::with_capacity(sources); candidates];
        while samples[0].len() < sources {
            let pick: f64 = rng.random();
            let mut reached = 0.0;
            let kind = self
                .types
                .iter()
                .find(|kind| {
                    reached += kind.share;
                    pick < reached
                })
                .unwrap_or(&self.types[self.types.len() - 1]);
            let mut drawn = vec![Vec::with_capacity(kind.scenarios); candidates];
            for _ in 0..kind.scenarios {
                let mut scenario = vec![Vec::with_capacity(trials); candidates];
                for _ in 0..if self.repeat_trials { 1 } else { trials } {
                    let shared: f64 = rng.random();
                    for pairs in &mut scenario {
                        let own = if rng.random::<f64>() < kind.coupling { shared } else { rng.random() };
                        let passed = own < kind.candidate;
                        let unscored = !passed && rng.random::<f64>() < self.unscored_failures;
                        pairs.push(Pair { baseline: shared < kind.baseline, candidate: (!unscored).then_some(passed) });
                    }
                }
                for (pairs, scenarios) in scenario.into_iter().zip(&mut drawn) {
                    scenarios.push(if self.repeat_trials { vec![pairs[0]; trials] } else { pairs });
                }
            }
            for (scenarios, sample) in drawn.into_iter().zip(&mut samples) {
                let copies = self.copies.min(sources - sample.len());
                sample.extend(std::iter::repeat_n(Source { scenarios }, copies));
            }
        }
        samples
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Guarantee {
    Fixed,
    Stress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Fixed,
    Pilot(usize),
    EarlyStop,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Effects {
    fast: &'static [f64],
    extended: &'static [f64],
}

impl Effects {
    pub(crate) fn of(self, extended: bool) -> &'static [f64] {
        if extended { self.extended } else { self.fast }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Regime {
    pub name: &'static str,
    pub probes: &'static str,
    pub guarantee: Guarantee,
    pub mode: Mode,
    pub trials: usize,
    pub candidates: usize,
    pub claims: &'static [Claim],
    pub effects: Effects,
    pub symmetric_at_zero: bool,
    pub population: fn(f64) -> Population,
}

const BASE: Regime = Regime {
    name: "",
    probes: "",
    guarantee: Guarantee::Fixed,
    mode: Mode::Fixed,
    trials: 1,
    candidates: 1,
    claims: BOTH,
    effects: EFFECTS,
    symmetric_at_zero: true,
    population: |effect| Population::of(vec![SourceType::symmetric(effect, 0.0)]),
};

pub(crate) const REGIMES: [Regime; 14] = [
    Regime { name: "independent_bernoulli", probes: "basic correctness: independent arms, one pair per source", ..BASE },
    Regime {
        name: "correlated_pairs",
        probes: "pairing efficiency: arms share 95% of their randomness",
        population: |effect| Population::of(vec![SourceType::symmetric(effect, 0.95)]),
        ..BASE
    },
    Regime {
        name: "repeated_trials",
        probes: "pseudoreplication: five perfectly correlated trials of each source",
        trials: 5,
        population: |effect| Population { repeat_trials: true, ..Population::of(vec![SourceType::symmetric(effect, 0.0)]) },
        ..BASE
    },
    Regime {
        name: "rare_catastrophe",
        probes: "tail sensitivity: a source ties, or rarely fails outright",
        effects: Effects { fast: &[-0.1, -0.06, -0.02, 0.0], extended: &[-0.2, -0.1, -0.06, -0.04, -0.02, -0.01, 0.0] },
        population: |effect| {
            Population::of(vec![SourceType { share: 1.0, baseline: 1.0, candidate: 1.0 + effect, coupling: 1.0, scenarios: 1 }])
        },
        ..BASE
    },
    Regime {
        name: "heterogeneous_sources",
        probes: "population coverage: a third of sources each at the effect, 30 points above and 30 points below",
        trials: 2,
        population: |effect| {
            let third = |shift: f64| SourceType { share: 1.0 / 3.0, ..SourceType::symmetric(effect + shift, 0.5) };
            Population::of(vec![third(0.3), third(0.0), third(-0.3)])
        },
        ..BASE
    },
    Regime {
        name: "unequal_sizes",
        probes: "weighting and effective information: a fifth of sources hold six scenarios and gain, the rest hold one",
        symmetric_at_zero: false,
        population: |effect| {
            Population::of(vec![
                SourceType { share: 0.2, scenarios: 6, ..SourceType::symmetric(0.6, 1.0) },
                SourceType { share: 0.8, ..SourceType::symmetric((effect - 0.12) / 0.8, 1.0) },
            ])
        },
        ..BASE
    },
    Regime {
        name: "hidden_failures",
        probes: "selection bias: 80% of candidate failures come back unscored",
        guarantee: Guarantee::Stress,
        symmetric_at_zero: false,
        population: |effect| Population { unscored_failures: 0.8, ..Population::of(vec![SourceType::symmetric(effect, 0.0)]) },
        ..BASE
    },
    Regime {
        name: "near_perfect_baseline",
        probes: "boundary behavior: the baseline passes 99% of the time",
        effects: Effects { fast: &[-0.2, -0.06, 0.0, 0.01], extended: &[-0.2, -0.1, -0.06, -0.03, -0.01, 0.0, 0.01] },
        population: |effect| {
            Population::of(vec![SourceType { share: 1.0, baseline: 0.99, candidate: 0.99 + effect, coupling: 0.0, scenarios: 1 }])
        },
        ..BASE
    },
    Regime {
        name: "many_candidates",
        probes: "family-wise error: eight candidates with the same effect share one baseline",
        candidates: 8,
        effects: Effects { fast: &[0.0, 0.2, 0.45], extended: &[-0.3, -0.1, -0.05, 0.0, 0.1, 0.2, 0.45] },
        population: |effect| {
            Population::of(vec![SourceType { share: 1.0, baseline: 0.5, candidate: 0.5 + effect, coupling: 0.0, scenarios: 1 }])
        },
        ..BASE
    },
    Regime {
        name: "adaptive_pilot",
        probes: "sequential validity: a two-trial pilot chooses how many of four trials run",
        guarantee: Guarantee::Stress,
        mode: Mode::Pilot(2),
        trials: 4,
        claims: &[Claim::Within(MARGIN)],
        population: |effect| Population::of(vec![SourceType::symmetric(effect, 0.5)]),
        ..BASE
    },
    Regime {
        name: "early_stop_looks",
        probes: "sequential validity: the search heuristic may drop the candidate after each of two looks",
        guarantee: Guarantee::Stress,
        mode: Mode::EarlyStop,
        trials: 3,
        claims: &[Claim::Better],
        population: |effect| Population::of(vec![SourceType::symmetric(effect, 0.5)]),
        ..BASE
    },
    Regime { name: "stochastic_model", probes: "trial allocation: three independent noisy trials of each source", trials: 3, ..BASE },
    Regime {
        name: "deterministic_model",
        probes: "degenerate variance: every trial of a source repeats one fixed outcome",
        trials: 3,
        population: |effect| {
            let fixed = |share: f64, baseline: f64, candidate: f64| SourceType { share, baseline, candidate, coupling: 1.0, scenarios: 1 };
            let (gain, loss) = (effect.max(0.0), (-effect).max(0.0));
            Population {
                repeat_trials: true,
                ..Population::of(vec![fixed(gain, 0.0, 1.0), fixed(loss, 1.0, 0.0), fixed(1.0 - gain - loss, 1.0, 1.0)])
            }
        },
        ..BASE
    },
    Regime {
        name: "dependent_sources",
        probes: "broken independence: every three source labels repeat one draw",
        guarantee: Guarantee::Stress,
        population: |effect| Population { copies: 3, ..Population::of(vec![SourceType::symmetric(effect, 0.0)]) },
        ..BASE
    },
];
