use rsim_core::forecast::EpisodeCacheStatus;
use rsim_core::pack::EpisodeRecord;
use rsim_core::scheduler::RunReport;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CacheDisposition {
    Fresh,
    EpisodeHit,
    Regraded,
    PrefixReused,
}

/// Only this attempt's incremental spend. The ordinary target cost can include historical work.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettledCosts {
    settled_target_cost_usd: f64,
    settled_judge_cost_usd: f64,
    settled_simulator_cost_usd: f64,
    guard_decision_cost_usd: f64,
    settled_cost_usd: f64,
    cache_disposition: CacheDisposition,
}

fn exact_cost_match(calculated: f64, reported: f64) -> bool {
    calculated.is_finite() && calculated.partial_cmp(&reported) == Some(std::cmp::Ordering::Equal)
}

impl SettledCosts {
    fn from_record(rec: &EpisodeRecord) -> Option<Self> {
        let timing = rec.telemetry.as_ref()?;
        let target = timing.agent_cost_usd;
        let guard = timing.guard_decision_cost_usd;
        // Judge usage includes grading decisions. Semantic guards are charged separately.
        let judge = rec.judge_cost_usd;
        let simulator = rec.simulator_cost_usd;
        let total = rec.cost_usd;
        if [target, guard, judge, simulator, total].iter().any(|cost| !cost.is_finite() || *cost < 0.0)
            || !exact_cost_match(target + guard + judge + simulator, total)
        {
            return None;
        }
        let cache_disposition = match timing.cache_status {
            EpisodeCacheStatus::Fresh if !rec.cache_hit => CacheDisposition::Fresh,
            EpisodeCacheStatus::CausalPrefixReused if !rec.cache_hit => CacheDisposition::PrefixReused,
            EpisodeCacheStatus::EpisodeCacheHit if rec.cache_hit && total == 0.0 => CacheDisposition::EpisodeHit,
            EpisodeCacheStatus::Regraded if rec.cache_hit && target == 0.0 && guard == 0.0 && simulator == 0.0 => {
                CacheDisposition::Regraded
            }
            _ => return None,
        };
        Some(Self {
            settled_target_cost_usd: target,
            settled_judge_cost_usd: judge,
            settled_simulator_cost_usd: simulator,
            guard_decision_cost_usd: guard,
            settled_cost_usd: total,
            cache_disposition,
        })
    }
}

/// The scheduler emits results in the same order it accumulated them. Do not round individual calls.
#[derive(Default)]
pub(crate) struct SettlementCheck {
    completed: usize,
    total: f64,
    invalid: bool,
}

impl SettlementCheck {
    pub(crate) fn observe(&mut self, record: &EpisodeRecord) -> Option<SettledCosts> {
        let Some(receipt) = SettledCosts::from_record(record) else {
            self.invalid = true;
            return None;
        };
        self.completed += 1;
        self.total += receipt.settled_cost_usd;
        Some(receipt)
    }

    pub(crate) fn agrees(&self, report: &RunReport, carried: usize) -> bool {
        !self.invalid
            && exact_cost_match(self.total, report.total_cost_usd)
            && report.completed_episodes.checked_sub(carried) == Some(self.completed)
    }
}
