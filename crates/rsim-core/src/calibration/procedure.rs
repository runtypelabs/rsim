use super::population::{Mode, Source, summarize};
use super::reference::{self, Claim, Verdict};
use crate::comparison::apply_design_veto;
use crate::evidence::{
    Contract, DecisionSpec, Evidence, ReleaseStatus, Schedule, Slot, assess, assess_scheduled, assess_with_request, trials_to_settle,
};
use crate::plan::adaptive_design;
use crate::spec::SearchStrategy;
use crate::stats::{
    MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT, Observation, PairedConclusion, normal_quantile, paired_test,
    should_prune_candidate_clustered_with_looks, source_reading, verdict_label,
};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Procedure {
    Production,
    NoInterval(Claim),
    AlwaysAbstain,
    PooledPairs,
    WaldInterval,
    CompleteCase,
    UnadjustedFamily,
    Peeking,
    SignCountPruning,
}

impl Procedure {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::NoInterval(_) => "no_interval",
            Self::AlwaysAbstain => "always_abstain",
            Self::PooledPairs => "pooled_pairs",
            Self::WaldInterval => "wald_interval",
            Self::CompleteCase => "complete_case",
            Self::UnadjustedFamily => "unadjusted_family",
            Self::Peeking => "peeking",
            Self::SignCountPruning => "sign_count_pruning",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Design {
    pub claim: Claim,
    pub candidates: usize,
    pub mode: Mode,
    pub trials: usize,
    pub labels: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Label {
    Better,
    Worse,
    Neither,
}

#[derive(Debug, Clone)]
pub(crate) struct Reading {
    pub verdict: Verdict,
    pub interval: Option<(f64, f64)>,
    pub label: Label,
    pub paired: Option<PairedConclusion>,
    pub pruned: bool,
    pub pairs_run: usize,
    pub evidence: Option<Evidence>,
}

pub(crate) struct Arms {
    pub baseline: Vec<Observation>,
    pub candidate: Vec<Observation>,
}

pub(crate) fn source_of(scenario: &str) -> String {
    scenario.split('/').next().unwrap_or(scenario).to_string()
}

fn own_source(scenario: &str) -> String {
    scenario.to_string()
}

pub(crate) fn arms(sample: &[Source], trials: usize, pooled: bool) -> Arms {
    let observation = |scenario: &str, trial: usize, passed: bool| Observation {
        variant_id: String::new(),
        scenario_id: scenario.to_string(),
        trial,
        passed,
        score: f64::from(u8::from(passed)),
        cost_usd: 0.0,
        latency_ms: 0,
    };
    let (mut baseline, mut candidate) = (Vec::new(), Vec::new());
    for (source, drawn) in sample.iter().enumerate() {
        for (scenario, pairs) in drawn.scenarios.iter().enumerate() {
            for (trial, pair) in pairs.iter().take(trials).enumerate() {
                let (id, trial) =
                    if pooled { (format!("{source:05}/{scenario}/{trial}"), 0) } else { (format!("{source:05}/{scenario}"), trial) };
                baseline.push(observation(&id, trial, pair.baseline));
                candidate.extend(pair.candidate.map(|passed| observation(&id, trial, passed)));
            }
        }
    }
    Arms { baseline, candidate }
}

pub(crate) fn decision_spec(claim: Claim, mode: Mode) -> DecisionSpec {
    DecisionSpec { margin: claim.margin(), pilot_trials: if let Mode::Pilot(pilot) = mode { Some(pilot) } else { None } }
}

impl Procedure {
    fn idle(sample: &[Source], design: &Design) -> Reading {
        Reading {
            verdict: Verdict::Abstain,
            interval: None,
            label: Label::Neither,
            paired: None,
            pruned: false,
            pairs_run: sample.iter().map(|source| source.pairs(design.trials).count()).sum(),
            evidence: None,
        }
    }

    pub(crate) fn read(self, sample: &[Source], design: &Design) -> Reading {
        match (self, design.mode) {
            (Self::NoInterval(claim), _) if design.claim == claim => Reading { interval: None, ..Self::Production.read(sample, design) },
            (Self::AlwaysAbstain, _) => Self::idle(sample, design),
            (Self::WaldInterval, _) => Self::wald(sample, design),
            (Self::Peeking, _) => {
                let tail = reference::tail(design.claim, design.candidates, false);
                let stop = (1..sample.len()).find(|seen| reference_verdict(&sample[..*seen], design.claim, tail) == Verdict::Approve);
                Self::Production.fixed(&sample[..stop.unwrap_or(sample.len())], design, design.trials, false)
            }
            (_, Mode::Fixed) => self.fixed(sample, design, design.trials, false),
            (_, Mode::Pilot(pilot)) => {
                let contract = Contract::new(design.claim.margin(), design.candidates);
                let first = arms(sample, pilot, false);
                let needs = assess(&first.baseline, &first.candidate, contract, source_of)
                    .and_then(|evidence| trials_to_settle(&evidence, contract.alpha, design.trials));
                let search_only = adaptive_design(SearchStrategy::Full, design.candidates + 1, Some(pilot), Some(design.trials));
                self.fixed(sample, design, needs.unwrap_or(pilot).max(pilot), search_only)
            }
            (_, Mode::EarlyStop) => {
                let looks = design.trials.saturating_sub(1);
                let dropped = (1..=looks).find(|seen| self.prunes(sample, *seen, design.candidates, looks));
                let search_only = adaptive_design(SearchStrategy::EarlyStop, design.candidates + 1, None, Some(design.trials));
                let mut reading = self.fixed(sample, design, dropped.unwrap_or(design.trials), search_only);
                reading.pruned = dropped.is_some();
                reading
            }
        }
    }

    pub(crate) fn prunes(self, sample: &[Source], trials: usize, candidates: usize, looks: usize) -> bool {
        match self {
            Self::AlwaysAbstain => false,
            Self::SignCountPruning => {
                let (counts, ..) = summarize(sample, false);
                counts.harmed > counts.improved
            }
            _ => {
                let seen = arms(sample, trials, false);
                should_prune_candidate_clustered_with_looks(
                    &seen.baseline,
                    &seen.candidate,
                    MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT,
                    sample.len(),
                    candidates,
                    looks,
                    source_of,
                )
                .is_some()
            }
        }
    }

    fn fixed(self, sample: &[Source], design: &Design, trials: usize, search_only: bool) -> Reading {
        let pooled = self == Self::PooledPairs;
        let seen = arms(sample, trials, pooled);
        let cluster_of: fn(&str) -> String = if pooled { own_source } else { source_of };
        let variants = if self == Self::UnadjustedFamily { 2 } else { design.candidates + 1 };
        let contract = Contract::for_run(Some(decision_spec(design.claim, design.mode)), variants, Some(design.trials));
        let slots: HashSet<Slot<'_>> = seen.baseline.iter().map(|o| (o.scenario_id.as_str(), o.trial)).collect();
        let schedule = Schedule { scheduled: Some(slots.len()), slots: &slots, baseline_finished: &slots, candidate_finished: &slots };
        let mut evidence = if self == Self::CompleteCase {
            assess_with_request(&seen.baseline, &seen.candidate, contract, cluster_of, true)
        } else {
            assess_scheduled(&seen.baseline, &seen.candidate, contract, cluster_of, &schedule, true)
        };
        apply_design_veto(&mut evidence, search_only, false);
        let described = if design.labels { source_reading(&seen.baseline, &seen.candidate, cluster_of) } else { None };
        let label = match described.map(|reading| verdict_label(&reading, contract.alpha, false)) {
            Some("BETTER") => Label::Better,
            Some("WORSE") => Label::Worse,
            _ => Label::Neither,
        };
        let paired = if design.labels { paired_test(&seen.baseline, &seen.candidate, contract.alpha, cluster_of) } else { None };
        Reading {
            verdict: match evidence.as_ref().map(|e| e.release.status) {
                Some(ReleaseStatus::Approved) => Verdict::Approve,
                Some(ReleaseStatus::Blocked) => Verdict::Regress,
                _ => Verdict::Abstain,
            },
            interval: evidence.as_ref().and_then(|e| e.interval.as_ref()).map(|i| (i.low, i.high)),
            label,
            paired: paired.map(|p| p.conclusion),
            pruned: false,
            pairs_run: seen.baseline.len(),
            evidence,
        }
    }

    fn wald(sample: &[Source], design: &Design) -> Reading {
        let (_, sizes, means) = summarize(sample, false);
        let n = means.len() as f64;
        let mut reading = Self::idle(sample, design);
        if !reference::eligible(&sizes) {
            return reading;
        }
        let tail = reference::tail(design.claim, design.candidates, false);
        let mean = means.iter().sum::<f64>() / n;
        let deviation = (means.iter().map(|m| (m - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
        let reach = normal_quantile(1.0 - tail) * deviation / n.sqrt();
        let threshold = -design.claim.margin().unwrap_or(0.0);
        reading.interval = Some((mean - reach, mean + reach));
        reading.verdict = if mean - reach > threshold {
            Verdict::Approve
        } else if mean + reach < threshold {
            Verdict::Regress
        } else {
            Verdict::Abstain
        };
        reading
    }
}

pub(crate) fn reference_verdict(sample: &[Source], claim: Claim, tail: f64) -> Verdict {
    let (scored, sizes, _) = summarize(sample, false);
    let seen = reference::verdict(claim, tail, scored, reference::eligible(&sizes));
    let (filled, ..) = summarize(sample, true);
    if seen == Verdict::Approve && filled != scored && reference::approval_p(claim, tail, filled) > tail { Verdict::Abstain } else { seen }
}

pub(crate) fn reference_prunes(sample: &[Source], candidates: usize, looks: usize) -> bool {
    let (_, sizes, means) = summarize(sample, false);
    reference::prunes(&means, &sizes, candidates, looks)
}
