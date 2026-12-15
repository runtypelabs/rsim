//! Measured per-episode / per-cell cost and latency telemetry, honest pre-run forecasts,
//! and forecast-vs-actual backtesting on matched workloads.
//!
//! Forecast invariant: leave unknown cells blank (`None`) rather than inventing provider savings
//! from prefix matches alone; warm-vs-cold predictions are used only when warm trials were
//! actually observed for that cell.

use crate::pack::EpisodeRecord;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeCacheStatus {
    #[default]
    Fresh,
    EpisodeCacheHit,
    Regraded,
    CausalPrefixReused,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodeTelemetry {
    #[serde(default)]
    pub wave_index: usize,
    #[serde(default)]
    pub is_warming_wave: bool,
    #[serde(default)]
    pub cache_status: EpisodeCacheStatus,
    #[serde(default)]
    pub reused_prefix_turns: usize,
    #[serde(default)]
    pub agent_cost_usd: f64,
    #[serde(default)]
    pub judge_cost_usd: f64,
    #[serde(default)]
    pub decision_cost_usd: f64,
    /// Current-attempt counter, never restored from historical evidence.
    #[serde(skip)]
    pub decision_budget_microusd: u64,
    #[serde(default)]
    pub simulator_cost_usd: f64,
    #[serde(default)]
    pub guard_decision_cost_usd: f64,
    #[serde(default)]
    pub decision_calls: u64,
    #[serde(default)]
    pub simulator_calls: u64,
    #[serde(default)]
    pub guard_decision_calls: u64,
    #[serde(default)]
    pub wall_ms: u64,
    #[serde(default)]
    pub agent_llm_ms: u64,
    #[serde(default)]
    pub tool_exec_ms: u64,
    #[serde(default)]
    pub simulator_ms: u64,
    #[serde(default)]
    pub grading_ms: u64,
    #[serde(default)]
    pub backoff_ms: u64,
    #[serde(default)]
    pub llm_retries: u32,
    #[serde(default)]
    pub rate_limits_hit: u32,
    #[serde(default)]
    pub judge_cache_hits: u32,
    #[serde(default)]
    pub judge_cache_misses: u32,
    #[serde(default)]
    pub decision_cache_hits: u32,
    #[serde(default)]
    pub decision_cache_misses: u32,
    #[serde(default)]
    pub kv_cache_read_tokens: u64,
    #[serde(default)]
    pub kv_cache_write_tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CellTelemetry {
    pub variant_id: String,
    pub scenario_id: String,
    pub episodes: usize,
    pub fresh_episodes: usize,
    pub cache_hit_episodes: usize,
    pub regraded_episodes: usize,
    pub prefix_reused_episodes: usize,
    pub cold_episodes: usize,
    pub warm_episodes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_mean_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_mean_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_mean_latency_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_mean_latency_ms: Option<f64>,
    pub total_cost_usd: f64,
    pub agent_cost_usd: f64,
    pub judge_cost_usd: f64,
    pub decision_cost_usd: f64,
    pub simulator_cost_usd: f64,
    pub guard_decision_cost_usd: f64,
    pub total_retries: u32,
    pub total_rate_limits: u32,
    pub total_backoff_ms: u64,
    pub total_kv_cache_read_tokens: u64,
    pub total_kv_cache_write_tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CellForecast {
    pub variant_id: String,
    pub scenario_id: String,
    pub planned_trials: usize,
    pub cache_hits: usize,
    pub regrade_matches: usize,
    pub prefix_reuse_matches: usize,
    pub fresh_episodes: usize,
    pub observed_cold_samples: usize,
    pub observed_warm_samples: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_mean_latency_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_regrade_latency_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecutionForecast {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_total_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_wall_ms: Option<u64>,
    pub forecasted_cells: usize,
    pub unknown_cells: usize,
    pub cells: Vec<CellForecast>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CellBacktest {
    pub variant_id: String,
    pub scenario_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_cost_usd: Option<f64>,
    pub actual_cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_error_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_rel_error: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_mean_latency_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_mean_latency_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_error_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_rel_error: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ForecastBacktest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_cost_usd: Option<f64>,
    pub actual_cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_error_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_abs_error_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_rel_error: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_wall_ms: Option<u64>,
    pub actual_wall_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms_error: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms_rel_error: Option<f64>,
    pub cells_evaluated: usize,
    pub cells_unknown: usize,
    pub cells: Vec<CellBacktest>,
}

/// Aggregates measured episode records into per-cell `(variant_id, scenario_id)` telemetry.
#[must_use]
pub fn aggregate_cell_telemetry(records: &[EpisodeRecord]) -> Vec<CellTelemetry> {
    let mut cells = CellAccumulator::default();
    for r in records {
        cells.record(r);
    }
    cells.finish()
}

#[derive(Default)]
pub(crate) struct CellAccumulator(BTreeMap<(String, String), CellTotals>);

#[derive(Default)]
struct CellTotals {
    cell: CellTelemetry,
    cold_cost_sum: f64,
    warm_cost_sum: f64,
    cold_lat_sum: f64,
    warm_lat_sum: f64,
}
impl CellAccumulator {
    pub(crate) fn record(&mut self, r: &EpisodeRecord) {
        let entry = self.0.entry((r.variant_id.clone(), r.scenario_id.clone())).or_insert_with(|| CellTotals {
            cell: CellTelemetry { variant_id: r.variant_id.clone(), scenario_id: r.scenario_id.clone(), ..Default::default() },
            ..Default::default()
        });
        let c = &mut entry.cell;
        c.episodes += 1;
        c.total_cost_usd += r.cost_usd;

        if let Some(ref t) = r.telemetry {
            match t.cache_status {
                EpisodeCacheStatus::Fresh => c.fresh_episodes += 1,
                EpisodeCacheStatus::EpisodeCacheHit => c.cache_hit_episodes += 1,
                EpisodeCacheStatus::Regraded => c.regraded_episodes += 1,
                EpisodeCacheStatus::CausalPrefixReused => c.prefix_reused_episodes += 1,
            }
            c.agent_cost_usd += t.agent_cost_usd;
            c.judge_cost_usd += t.judge_cost_usd;
            c.decision_cost_usd += t.decision_cost_usd;
            c.simulator_cost_usd += t.simulator_cost_usd;
            c.guard_decision_cost_usd += t.guard_decision_cost_usd;
            c.total_retries = c.total_retries.saturating_add(t.llm_retries);
            c.total_rate_limits = c.total_rate_limits.saturating_add(t.rate_limits_hit);
            c.total_backoff_ms = c.total_backoff_ms.saturating_add(t.backoff_ms);
            c.total_kv_cache_read_tokens = c.total_kv_cache_read_tokens.saturating_add(t.kv_cache_read_tokens);
            c.total_kv_cache_write_tokens = c.total_kv_cache_write_tokens.saturating_add(t.kv_cache_write_tokens);
            if matches!(t.cache_status, EpisodeCacheStatus::Fresh) {
                let latency_ms = r.wall_time_ms();
                if t.is_warming_wave || t.wave_index == 0 {
                    c.cold_episodes += 1;
                    entry.cold_cost_sum += r.cost_usd;
                    entry.cold_lat_sum += latency_ms;
                } else {
                    c.warm_episodes += 1;
                    entry.warm_cost_sum += r.cost_usd;
                    entry.warm_lat_sum += latency_ms;
                }
            }
        } else {
            if r.cache_hit {
                c.cache_hit_episodes += 1;
            } else {
                c.fresh_episodes += 1;
                c.cold_episodes += 1;
                entry.cold_cost_sum += r.cost_usd;
                entry.cold_lat_sum += r.wall_time_ms();
            }
            c.agent_cost_usd += r.target_cost_usd.unwrap_or(0.0);
            c.judge_cost_usd += r.judge_cost_usd;
            c.simulator_cost_usd += r.simulator_cost_usd;
            c.total_kv_cache_read_tokens = c.total_kv_cache_read_tokens.saturating_add(r.usage.cache_read_tokens);
            c.total_kv_cache_write_tokens = c.total_kv_cache_write_tokens.saturating_add(r.usage.cache_write_tokens);
        }
    }

    pub(crate) fn finish(self) -> Vec<CellTelemetry> {
        self.0
            .into_values()
            .map(|mut acc| {
                let c = &mut acc.cell;
                if c.cold_episodes > 0 {
                    c.cold_mean_cost_usd = Some(crate::stats::mean_from_total(acc.cold_cost_sum, c.cold_episodes));
                    c.cold_mean_latency_ms = Some(crate::stats::mean_from_total(acc.cold_lat_sum, c.cold_episodes));
                }
                if c.warm_episodes > 0 {
                    c.warm_mean_cost_usd = Some(crate::stats::mean_from_total(acc.warm_cost_sum, c.warm_episodes));
                    c.warm_mean_latency_ms = Some(crate::stats::mean_from_total(acc.warm_lat_sum, c.warm_episodes));
                }
                acc.cell
            })
            .collect()
    }
}

/// Longest-Processing-Time makespan for one parallel wave of `durations` on `concurrency` workers.
fn lpt_wave_ms(durations: &[f64], concurrency: usize) -> f64 {
    if durations.is_empty() {
        return 0.0;
    }
    let workers = concurrency.max(1).min(durations.len());
    let mut sorted = durations.to_vec();
    sorted.sort_by(|a, b| b.total_cmp(a));
    let mut loads = vec![0.0_f64; workers];
    for d in sorted {
        let min_idx = loads.iter().enumerate().min_by(|(_, a), (_, b)| a.total_cmp(b)).map_or(0, |(idx, _)| idx);
        loads[min_idx] += d;
    }
    loads.into_iter().fold(0.0_f64, f64::max)
}

/// Builds an honest execution forecast from per-cell observed samples.
///
/// Rules:
/// - A cell with 0 fresh episodes, 0 prefix reuses, and 0 regrade matches forecasts `$0.0` cost and `0ms` latency.
/// - A cell needing fresh, forked, or model-regraded episodes requires measured samples for cost and latency;
///   if absent, that prediction stays `None` ("leave unknowns blank").
#[must_use]
pub fn build_execution_forecast(
    cells: Vec<CellForecast>,
    concurrency: usize,
    warm_share: Option<f64>,
    trial_barriers: bool,
) -> ExecutionForecast {
    let conc = concurrency.max(1);
    let mut total_cost = Some(0.0_f64);
    let mut latency_known = true;
    let mut forecasted_cells = 0usize;
    let mut unknown_cells = 0usize;

    let mut warm_wave_durs: Vec<f64> = Vec::new();
    let mut warmed_variants: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut trial_waves: Vec<Vec<f64>> = Vec::new();

    for cell in &cells {
        let needs_work = cell.fresh_episodes + cell.regrade_matches + cell.prefix_reuse_matches;
        if needs_work == 0 {
            forecasted_cells += 1;
            continue;
        }
        if let Some(c) = cell.predicted_cost_usd {
            total_cost = total_cost.map(|acc| acc + c);
            forecasted_cells += 1;
        } else {
            total_cost = None;
            unknown_cells += 1;
        }

        let exec_count = cell.fresh_episodes + cell.prefix_reuse_matches;
        let regrade_count = cell.regrade_matches;
        // A latency the cell needs but has no sample for leaves the whole wall-time forecast unknown.
        let mut needed = |episodes: usize, predicted: Option<f64>| {
            latency_known &= episodes == 0 || predicted.is_some();
            predicted.filter(|_| episodes > 0)
        };
        let exec_lat = needed(exec_count, cell.predicted_mean_latency_ms);
        let regrade_lat = needed(regrade_count, cell.predicted_regrade_latency_ms);

        if !latency_known {
            continue;
        }

        let mut remaining_exec = exec_count;
        let mut wave_cursor = 0usize;
        if let Some(share) = warm_share
            && remaining_exec > 0
            && warmed_variants.insert(cell.variant_id.as_str())
        {
            if let Some(lat) = exec_lat {
                warm_wave_durs.push(lat * share);
                if trial_waves.is_empty() {
                    trial_waves.push(Vec::new());
                }
                trial_waves[0].push(lat * (1.0 - share));
                wave_cursor = usize::from(trial_barriers);
            }
            remaining_exec -= 1;
        }

        for (lat, episodes) in [(exec_lat, remaining_exec), (regrade_lat, regrade_count)] {
            let Some(lat) = lat else { continue };
            for _ in 0..episodes {
                if trial_waves.len() <= wave_cursor {
                    trial_waves.push(Vec::new());
                }
                trial_waves[wave_cursor].push(lat);
                wave_cursor += usize::from(trial_barriers);
            }
        }
    }

    let predicted_wall_ms = latency_known.then(|| {
        let wall = trial_waves.iter().fold(lpt_wave_ms(&warm_wave_durs, conc), |wall, w| wall + lpt_wave_ms(w, conc));
        crate::wire::rounded_latency_ms(wall)
    });

    ExecutionForecast { predicted_total_cost_usd: total_cost, predicted_wall_ms, forecasted_cells, unknown_cells, cells }
}

/// Relative error of a cost forecast. Predicting nothing for a cost of nothing is an exact hit; any other
/// forecast of a zero cost has no meaningful ratio.
fn cost_rel_error(predicted: f64, actual: f64) -> Option<f64> {
    if actual > 1e-12 {
        Some((predicted - actual).abs() / actual)
    } else if predicted.abs() <= 1e-12 {
        Some(0.0)
    } else {
        None
    }
}

/// Computes forecast-vs-actual backtest errors comparing an `ExecutionForecast` against measured
/// `CellTelemetry` and actual run totals.
pub fn backtest_forecast(
    forecast: &ExecutionForecast,
    actual_cells: &[CellTelemetry],
    actual_total_cost_usd: f64,
    actual_wall_ms: u64,
) -> ForecastBacktest {
    let actual_map: BTreeMap<(&str, &str), &CellTelemetry> =
        actual_cells.iter().map(|c| ((c.variant_id.as_str(), c.scenario_id.as_str()), c)).collect();

    let mut cell_backtests = Vec::with_capacity(forecast.cells.len());
    let mut cells_evaluated = 0usize;
    let mut cells_unknown = 0usize;

    for fc in &forecast.cells {
        let actual = actual_map.get(&(fc.variant_id.as_str(), fc.scenario_id.as_str())).copied();
        let actual_cost = actual.map_or(0.0, |c| c.total_cost_usd);
        let actual_mean_lat = actual.and_then(|c| {
            let n = c.cold_episodes + c.warm_episodes;
            if n == 0 {
                return None;
            }
            let sum = crate::stats::total_from_mean(c.cold_mean_latency_ms.unwrap_or(0.0), c.cold_episodes)
                + crate::stats::total_from_mean(c.warm_mean_latency_ms.unwrap_or(0.0), c.warm_episodes);
            Some(crate::stats::mean_from_total(sum, n))
        });

        let (cost_err, cost_rel) = if let Some(pred) = fc.predicted_cost_usd {
            cells_evaluated += 1;
            (Some(pred - actual_cost), cost_rel_error(pred, actual_cost))
        } else {
            cells_unknown += 1;
            (None, None)
        };

        let (lat_err, lat_rel) = match (fc.predicted_mean_latency_ms, actual_mean_lat) {
            (Some(pred), Some(act)) => {
                let err = pred - act;
                let rel = if act > 1e-9 { Some(err.abs() / act) } else { None };
                (Some(err), rel)
            }
            _ => (None, None),
        };

        cell_backtests.push(CellBacktest {
            variant_id: fc.variant_id.clone(),
            scenario_id: fc.scenario_id.clone(),
            predicted_cost_usd: fc.predicted_cost_usd,
            actual_cost_usd: actual_cost,
            cost_error_usd: cost_err,
            cost_rel_error: cost_rel,
            predicted_mean_latency_ms: fc.predicted_mean_latency_ms,
            actual_mean_latency_ms: actual_mean_lat,
            latency_error_ms: lat_err,
            latency_rel_error: lat_rel,
        });
    }

    let cost_error_usd = forecast.predicted_total_cost_usd.map(|pred| pred - actual_total_cost_usd);

    let (wall_ms_error, wall_ms_rel_error) = match forecast.predicted_wall_ms {
        Some(pred) => {
            let err = pred.cast_signed() - actual_wall_ms.cast_signed();
            let rel = if actual_wall_ms > 0 { Some((err.abs() as f64) / actual_wall_ms as f64) } else { None };
            (Some(err), rel)
        }
        None => (None, None),
    };

    ForecastBacktest {
        predicted_cost_usd: forecast.predicted_total_cost_usd,
        actual_cost_usd: actual_total_cost_usd,
        cost_error_usd,
        cost_abs_error_usd: cost_error_usd.map(f64::abs),
        cost_rel_error: forecast.predicted_total_cost_usd.and_then(|pred| cost_rel_error(pred, actual_total_cost_usd)),
        predicted_wall_ms: forecast.predicted_wall_ms,
        actual_wall_ms,
        wall_ms_error,
        wall_ms_rel_error,
        cells_evaluated,
        cells_unknown,
        cells: cell_backtests,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_cell_keeps_run_forecast_blank_and_never_invents_prefix_savings() {
        let forecast = build_execution_forecast(
            vec![
                CellForecast {
                    variant_id: "v1".into(),
                    scenario_id: "s1".into(),
                    planned_trials: 4,
                    cache_hits: 2,
                    fresh_episodes: 2,
                    observed_cold_samples: 2,
                    predicted_cost_usd: Some(0.04),
                    predicted_mean_latency_ms: Some(120.0),
                    ..Default::default()
                },
                CellForecast {
                    variant_id: "v2".into(),
                    scenario_id: "s1".into(),
                    planned_trials: 4,
                    fresh_episodes: 4,
                    predicted_cost_usd: None,
                    predicted_mean_latency_ms: None,
                    ..Default::default()
                },
            ],
            2,
            Some(1.0),
            true,
        );
        assert_eq!(forecast.predicted_total_cost_usd, None);
        assert_eq!(forecast.predicted_wall_ms, None);
        assert_eq!(forecast.forecasted_cells, 1);
        assert_eq!(forecast.unknown_cells, 1);
    }

    #[test]
    fn backtest_measures_exact_signed_and_relative_cost_and_latency_errors() {
        let forecast = build_execution_forecast(
            vec![CellForecast {
                variant_id: "v1".into(),
                scenario_id: "s1".into(),
                planned_trials: 4,
                cache_hits: 1,
                fresh_episodes: 3,
                observed_cold_samples: 1,
                predicted_cost_usd: Some(0.06),
                predicted_mean_latency_ms: Some(200.0),
                ..Default::default()
            }],
            2,
            None,
            true,
        );
        assert_eq!(forecast.predicted_total_cost_usd, Some(0.06));
        // 3 sequential trial waves for a single cell (200ms each) take 600ms regardless of concurrency=2.
        assert_eq!(forecast.predicted_wall_ms, Some(600));

        let actual_cells = vec![CellTelemetry {
            variant_id: "v1".into(),
            scenario_id: "s1".into(),
            episodes: 4,
            fresh_episodes: 3,
            cache_hit_episodes: 1,
            cold_episodes: 1,
            warm_episodes: 2,
            cold_mean_cost_usd: Some(0.025),
            warm_mean_cost_usd: Some(0.015),
            cold_mean_latency_ms: Some(240.0),
            warm_mean_latency_ms: Some(180.0),
            total_cost_usd: 0.055,
            ..Default::default()
        }];
        let bt = backtest_forecast(&forecast, &actual_cells, 0.055, 320);
        assert_eq!(bt.cells_evaluated, 1);
        assert_eq!(bt.cells_unknown, 0);
        assert!((bt.cost_error_usd.unwrap() - 0.005).abs() < 1e-9);
        assert!((bt.cost_rel_error.unwrap() - (0.005 / 0.055)).abs() < 1e-9);
        assert_eq!(bt.wall_ms_error, Some(280));
        assert!((bt.cells[0].actual_mean_latency_ms.unwrap() - 200.0).abs() < 1e-9);
        assert!(bt.cells[0].latency_error_ms.unwrap().abs() < 1e-9);
    }

    #[test]
    fn sequential_trial_waves_cap_parallelism_per_wave() {
        // 1 cell, 10 fresh trials @ 100ms each, concurrency 100 -> 10 sequential waves = 1,000ms.
        let fc = build_execution_forecast(
            vec![CellForecast {
                variant_id: "v1".into(),
                scenario_id: "s1".into(),
                planned_trials: 10,
                fresh_episodes: 10,
                predicted_cost_usd: Some(0.10),
                predicted_mean_latency_ms: Some(100.0),
                ..Default::default()
            }],
            100,
            None,
            true,
        );
        assert_eq!(fc.predicted_wall_ms, Some(1_000));
        for (concurrency, wall_ms) in [(100, 100), (4, 300)] {
            let overlapping = build_execution_forecast(fc.cells.clone(), concurrency, None, false);
            assert_eq!(overlapping.predicted_wall_ms, Some(wall_ms));
        }
        for (warm_share, trial_barriers, wall_ms) in [(1.0, false, 200), (0.25, false, 125), (1.0, true, 1_000), (0.25, true, 1_000)] {
            let warmed = build_execution_forecast(fc.cells.clone(), 100, Some(warm_share), trial_barriers);
            assert_eq!(warmed.predicted_wall_ms, Some(wall_ms), "share {warm_share}, barriers {trial_barriers}");
        }

        // Regrade-only cell with unknown judge latency keeps wall_ms unknown (None), never 0ms.
        let fc_regrade = build_execution_forecast(
            vec![CellForecast {
                variant_id: "v1".into(),
                scenario_id: "s1".into(),
                planned_trials: 4,
                regrade_matches: 4,
                predicted_cost_usd: None,
                predicted_mean_latency_ms: Some(0.0),
                predicted_regrade_latency_ms: None,
                ..Default::default()
            }],
            4,
            None,
            true,
        );
        assert_eq!(fc_regrade.predicted_wall_ms, None);
    }
}
