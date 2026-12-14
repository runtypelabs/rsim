#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use rsim_core::comparison::{CarriedGuardStats, scenario_results};
use rsim_core::forecast::aggregate_cell_telemetry;
use rsim_core::pack::{EpisodeRecord, SimPack};
use rsim_core::scheduler::{HostedBindings, RunDelivery, RunEvent, RunObserver, RunOptions, RunOutcome, execute_run_observed};
use rsim_core::spec::RunSpec;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

fn fixture() -> RunSpec {
    let mut spec: RunSpec = toml::from_str(include_str!("../../../examples/showcase.toml")).unwrap();
    spec.scenarios[0].set = Some("refund".into());
    spec.scenarios[0].assertions[1].critical = true;
    spec
}

async fn stream(spec: &RunSpec, dir: &Path, delivery: RunDelivery, cache: bool, packs: bool) -> (RunOutcome, Vec<EpisodeRecord>) {
    let opts = RunOptions {
        use_cache: cache,
        save_simpacks: packs,
        output_dir: dir.into(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    let observer = RunObserver {
        delivery,
        on_episode_progress: None,
        on_event: Box::new(move |event| {
            let sink = Arc::clone(&sink);
            Box::pin(async move {
                tokio::task::yield_now().await;
                let RunEvent::EpisodeComplete { record, completed, planned } = event else { panic!("unexpected control event") };
                let mut records = sink.lock().unwrap();
                records.push(*record);
                assert_eq!(completed, records.len());
                assert_eq!(planned, 4);
            })
        }),
    };
    let bindings = HostedBindings::default();
    let outcome =
        execute_run_observed(spec, &opts, Some("stream".into()), Some(observer), HashMap::default(), &[], bindings).await.unwrap();
    let records = Arc::try_unwrap(received).unwrap().into_inner().unwrap();
    assert_eq!(records.len(), 4);
    (outcome, records)
}

#[tokio::test]
async fn upgrade_ignores_generations_prefixes_and_episodes_without_provenance() {
    use rsim_core::plan::execution_plan;
    use rsim_core::scheduler::execute_run;
    use rsim_core::scope::Scope;

    let dir = tempfile::tempdir().unwrap();
    let opts = RunOptions {
        use_cache: true,
        save_simpacks: false,
        output_dir: dir.path().into(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: true,
    };
    let mut spec = fixture();
    let cold = execute_run(&spec, &opts).await.unwrap();
    assert_eq!(cold.report.completed_episodes, 4);
    let db = rusqlite::Connection::open(dir.path().join(".rsim-cache.sqlite")).unwrap();

    let no_prefix = RunOptions { causal_prefix_reuse: false, ..opts.clone() };
    assert_eq!(db.execute("DELETE FROM episode_cache", []).unwrap(), 4);
    let strip = "UPDATE generation_cache SET payload_json = json_remove(payload_json, '$.record.provenance')";
    assert_eq!(db.execute(strip, []).unwrap(), 4);
    let plan = execution_plan(&mut spec, &no_prefix).unwrap();
    let fresh = execute_run(&spec, &no_prefix).await.unwrap();
    assert_eq!((plan.fresh_episodes, fresh.report.regraded_episodes, fresh.report.scope.unwrap().unknown), (4, 0, 0));
    assert_eq!(db.execute("DELETE FROM episode_cache", []).unwrap(), 4);
    let plan = execution_plan(&mut spec, &no_prefix).unwrap();
    let regraded = execute_run(&spec, &no_prefix).await.unwrap();
    assert_eq!((plan.regrade_matches, regraded.report.regraded_episodes), (4, 4));
    assert!(regraded.records.iter().all(|r| r.scope() == Scope::EndToEnd));
    assert_eq!(db.execute("DELETE FROM generation_cache", []).unwrap(), 4);
    assert_eq!(db.execute("DELETE FROM episode_cache", []).unwrap(), 4);
    let strip = "UPDATE prefix_cache SET payload_json = json_remove(payload_json, '$.generation.record.provenance')";
    assert_eq!(db.execute(strip, []).unwrap(), 4);
    let plan = execution_plan(&mut spec, &opts).unwrap();
    let upgraded = execute_run(&spec, &opts).await.unwrap();
    assert_eq!((plan.fresh_episodes, upgraded.report.causal_prefix_reused_episodes), (4, 0));
    assert_eq!(upgraded.report.regraded_episodes, 0);
    assert!(upgraded.records.iter().all(|r| r.scope() == Scope::EndToEnd));

    assert_eq!(db.execute("DELETE FROM generation_cache", []).unwrap(), 4);
    let strip = "UPDATE episode_cache SET payload_json = json_remove(payload_json, '$.provenance')";
    assert_eq!(db.execute(strip, []).unwrap(), 4);
    let plan = execution_plan(&mut spec, &opts).unwrap();
    let repaired = execute_run(&spec, &opts).await.unwrap();
    assert_eq!((plan.cache_matches, repaired.report.cache_hits), (0, 0));
    assert_eq!((plan.regrade_matches, repaired.report.causal_prefix_reused_episodes), (4, 4));
    assert!(repaired.records.iter().all(|r| r.scope() == Scope::EndToEnd));
    let warm = execute_run(&spec, &opts).await.unwrap();
    assert_eq!(warm.report.cache_hits, 4);
    assert!(warm.records.iter().all(|r| r.scope() == Scope::EndToEnd));
}

#[tokio::test]
async fn streaming_keeps_controls_and_evidence_but_not_episode_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let spec = fixture();
    for delivery in [RunDelivery::Compact, RunDelivery::Report] {
        let (outcome, records) = stream(&spec, dir.path(), delivery, false, false).await;
        assert!(outcome.bounded.is_none());
        assert!(outcome.records.is_empty());
        let report = outcome.report;
        assert!(report.run_dir.is_none());
        assert_eq!((report.planned_episodes, report.completed_episodes, report.pruned_episodes), (4, 4, 0));
        assert_eq!(report.total_tool_calls, 6);
        let mut forks: Vec<_> = records.iter().map(|record| record.fork_us).collect();
        let mut proxies: Vec<_> = records.iter().flat_map(|record| record.proxy_overhead_us.iter().copied()).collect();
        let percentile = rsim_core::stats::percentile_u64;
        assert_eq!(report.fork_p50_us, percentile(&mut forks, 0.50));
        assert_eq!(report.fork_p99_us, percentile(&mut forks, 0.99));
        assert_eq!(report.proxy_p50_us, percentile(&mut proxies, 0.50));
        assert_eq!(report.proxy_p99_us, percentile(&mut proxies, 0.99));
        assert!(report.agent_llm_ms.is_some() && report.grading_ms.is_some() && report.tool_exec_ms.is_some());
        assert!(report.simulator_ms.is_none());
        for ep in &records {
            assert!(ep.error.is_none() && !ep.cache_hit);
            assert_eq!(ep.turns.len(), 1);
            assert!(ep.turns[0].world_snapshot_hex.is_empty() && ep.turns[0].messages_after_turn.is_empty());
            assert_eq!(ep.final_messages.last().unwrap()["role"], "assistant");
            assert!(!ep.final_world_tables.is_empty());
            assert_eq!(ep.tool_calls[0].tool, "get_order");
        }
        assert_eq!(report.total_input_tokens, records.iter().map(|ep| ep.usage.input_tokens).sum::<u64>());
        assert_eq!(report.total_output_tokens, records.iter().map(|ep| ep.usage.output_tokens).sum::<u64>());
        assert_eq!(report.total_cost_usd, records.iter().map(|ep| ep.cost_usd).sum::<f64>());
        assert_eq!(json!(report.cell_telemetry), json!(aggregate_cell_telemetry(&records)));
        assert_eq!(report.sets.len(), 1);
        assert_eq!(report.sets[0].set, "refund");
        for variants in [&report.variants, &report.sets[0].variants] {
            assert_eq!(variants[0].pass_rate, 0.0);
            assert_eq!(variants[0].critical.unwrap().failed, 2);
            assert_eq!(variants[1].pass_rate, 1.0);
            assert_eq!(variants[1].critical.unwrap().failed, 0);
            assert_ne!(variants[1].metric_diffs, Vec::<rsim_core::stats::MetricDiff>::new());
        }
        if delivery == RunDelivery::Compact {
            assert!(report.scenario_results.is_empty());
        } else {
            assert_eq!(json!(report.scenario_results), json!(scenario_results(&spec, &records, &[])));
        }
    }
}

#[tokio::test]
async fn bounded_stream_skips_analytics_and_retains_actual_fresh_and_cached_totals() {
    let dir = tempfile::tempdir().unwrap();
    let spec = fixture();
    for (cache, hits) in [(false, 0), (true, 0), (true, 4)] {
        let (outcome, records) = stream(&spec, dir.path(), RunDelivery::Bounded, cache, false).await;
        let bounded = outcome.bounded.expect("bounded receipt");
        assert!(bounded.started_at <= bounded.closing_at && bounded.closing_at <= std::time::Instant::now());
        assert_eq!(bounded.variants.len(), spec.variants.len());
        let report = outcome.report;
        assert!(outcome.records.is_empty() && report.scenario_results.is_empty());
        assert!(report.variants.is_empty() && report.sets.is_empty() && report.cell_telemetry.is_empty());
        assert!(report.forecast_backtest.is_none() && report.pre_run.is_none() && report.next_step.is_none());
        assert_eq!([report.fork_p50_us, report.fork_p99_us, report.proxy_p50_us, report.proxy_p99_us], [0; 4]);
        assert_eq!(report.total_cost_usd, records.iter().map(|ep| ep.cost_usd).sum::<f64>());
        assert_eq!(report.total_input_tokens, records.iter().map(|ep| ep.usage.input_tokens).sum::<u64>());
        assert_eq!(report.total_output_tokens, records.iter().map(|ep| ep.usage.output_tokens).sum::<u64>());
        assert_eq!(report.cache_hits, hits);
        assert_eq!(report.agent_llm_ms.is_some(), hits == 0);
        assert_eq!(report.tool_exec_ms.is_some(), hits == 0);
        assert_eq!(report.grading_ms.is_some(), hits == 0);
        assert_eq!(report.total_tool_calls, 6);
        assert_eq!(report.completed_episodes, 4);
        for (v, receipt) in spec.variants.iter().zip(&bounded.variants) {
            assert_eq!(receipt.variant_id, v.id);
            assert_eq!(receipt.is_baseline, v.is_baseline);
            assert_eq!((receipt.planned, receipt.completed, receipt.ungraded), (2, 2, 0));
            assert!(!receipt.pruned && receipt.prune_reason.is_none());
            let spent = records.iter().filter(|ep| ep.variant_id == v.id).map(|ep| ep.cost_usd).sum::<f64>();
            assert_eq!(receipt.total_cost_usd, spent);
        }
    }
}

#[tokio::test]
async fn compact_stream_preserves_generation_cache_and_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let spec = fixture();
    for hits in [0, 4] {
        let (outcome, records) = stream(&spec, dir.path(), RunDelivery::Compact, true, false).await;
        assert!(outcome.records.is_empty() && outcome.report.scenario_results.is_empty());
        assert_eq!(outcome.report.cache_hits, hits);
        assert_eq!(outcome.report.agent_llm_ms.is_some(), hits == 0);
        assert_eq!(outcome.report.tool_exec_ms.is_some(), hits == 0);
        assert_eq!(outcome.report.grading_ms.is_some(), hits == 0);
        for ep in records {
            assert_ne!(ep.turns[0].world_snapshot_hex, "");
            assert_eq!(ep.turns[0].messages_after_turn, ep.final_messages);
            assert_eq!(ep.cache_hit, hits == 4);
            if ep.cache_hit {
                assert_eq!(ep.cost_usd, 0.0);
            }
        }
    }
    let (outcome, records) = stream(&spec, dir.path(), RunDelivery::Compact, false, true).await;
    let path = Path::new(outcome.report.run_dir.as_deref().unwrap());
    assert_eq!(outcome.records.len(), 4);
    let report: serde_json::Value = serde_json::from_slice(&std::fs::read(path.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["scenario_results"].as_array().unwrap().len(), 4);
    for ep in records {
        let pack = SimPack::load(&path.join("packs").join(ep.simpack_name())).unwrap();
        assert_eq!(pack.episode.turns[0].messages_after_turn, ep.final_messages);
        assert_ne!(pack.episode.turns[0].world_snapshot_hex, "");
    }
}

#[test]
fn carried_guard_evidence_counts_only_unsatisfied_requirements_without_retaining_args() {
    let mut spec = fixture();
    let scenario = &mut spec.scenarios[0];
    scenario.assertions = serde_json::from_value(json!([{"kind":"any","validators":[
        {"kind":"tool_called","tool":"lookup","args_contains":{"id":5}},
        {"kind":"tool_called","tool":"fallback"}
    ]}]))
    .unwrap();
    let args = json!({"id":5,"description":"payload".repeat(1024)});
    for alternative in [false, true] {
        let executed = alternative.then_some(("fallback", &args)).into_iter();
        let blocked = [("lookup", &args), ("lookup", &json!({"id":42}))];
        let stats = CarriedGuardStats::from_calls(Some(scenario), true, executed, blocked.into_iter());
        assert_eq!(stats.blocked_calls, 2);
        assert_eq!(stats.wrongly_blocked_calls, Some(usize::from(!alternative)));
        assert!(stats.shadow_hit && stats.blocked_tool_calls.is_empty() && stats.executed_tool_calls.is_empty());
    }
}
