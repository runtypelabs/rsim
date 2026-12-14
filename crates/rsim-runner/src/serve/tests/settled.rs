use super::*;
use rsim_core::forecast::EpisodeCacheStatus;
use rsim_core::pack::EpisodeRecord;

fn request(name: &str) -> RsimExecuteRunRequest {
    let mut req = hosted_request();
    req.run_id = Some(name.into());
    req.spec.llm = serde_json::from_value(json!({"kind":"mock","rules":[{"reply":"Resolved."}]})).unwrap();
    req.spec.scenarios[0].assertions =
        serde_json::from_value(json!([{"kind":"llm_rubric","rubric_id":"r","criterion":"Resolves the issue."}])).unwrap();
    req.required_capabilities.push(SETTLED_COSTS.into());
    req
}

#[tokio::test]
async fn bounded_summary_matches_only_the_wire_settlements_in_all_cache_modes() {
    let state = test_state();
    let mut req = request("paired-receipts");
    req.required_capabilities.extend(["bound-stream/v1".into(), "compact-summary/v1".into(), "bounded-summary/v1".into()]);
    req.expected_engine_version = Some(env!("CARGO_PKG_VERSION").into());
    for (n, disposition) in ["fresh", "episode_hit", "regraded", "fresh"].into_iter().enumerate() {
        req.attempt_id = Some(uuid::Uuid::new_v4().to_string());
        req.run_id = Some(format!("receipts-{n}"));
        req.use_cache = n < 3;
        if n == 2 {
            req.spec.scenarios[0].assertions =
                serde_json::from_value(json!([{"kind":"llm_rubric","rubric_id":"r","criterion":"Different."}])).unwrap();
        }
        if n == 3 {
            req.spec.trials = 2;
            req.required_capabilities.push(RUN_JUDGE_CACHE.into());
        }
        let events = run(&state, req.clone()).await;
        let report = &events.last().unwrap()["report"];
        assert_eq!(report["summary_mode"], "bounded-summary/v1");
        let receipts = &events[1..events.len() - 1];
        assert_eq!(receipts.len(), req.spec.trials);
        let sum = receipts
            .iter()
            .map(|e| {
                let m = &e["episode"]["metrics"];
                assert_eq!(m["cacheDisposition"], disposition);
                m["settledCostUsd"].as_f64().unwrap()
            })
            .sum::<f64>();
        assert_eq!(sum, report["total_cost_usd"].as_f64().unwrap());
        if n == 3 {
            assert_eq!(report["judge_cache_hits"], 1);
            assert_eq!(report["judge_cache_misses"], 1);
            assert_eq!(report["cache_hits"], 0);
        }
    }
    std::fs::remove_dir_all(&state.data_dir).unwrap();
}

async fn run(state: &ServeState, request: RsimExecuteRunRequest) -> Vec<JsonValue> {
    let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let events: Vec<JsonValue> = std::str::from_utf8(&bytes).unwrap().lines().map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(events.last().unwrap()["event"], "run_completed", "{events:?}");
    events
}

#[tokio::test]
async fn the_capability_is_required_and_carried_receipts_never_count_again() {
    let state = test_state();
    let mut legacy = request("plain");
    legacy.required_capabilities.clear();
    let events = run(&state, legacy).await;
    let old = &events[1]["episode"]["metrics"];
    for field in [
        "settledTargetCostUsd",
        "settledJudgeCostUsd",
        "settledSimulatorCostUsd",
        "guardDecisionCostUsd",
        "settledCostUsd",
        "cacheDisposition",
    ] {
        assert!(old.get(field).is_none());
    }
    let fresh = run(&state, request("source")).await;
    let historical = &fresh[1]["episode"];
    let m = &historical["metrics"];
    assert_eq!(m["cacheDisposition"], "fresh");
    assert_eq!(m["settledTargetCostUsd"], m["targetCostUsd"]);
    assert_eq!(m["settledCostUsd"], fresh[2]["report"]["total_cost_usd"]);
    assert!(m["settledCostUsd"].as_f64().unwrap() > 0.0);
    let mut next = request("reuse");
    next.carried_episodes = vec![serde_json::from_value(historical.clone()).unwrap()];
    next.required_capabilities.extend(["bound-stream/v1".into(), "compact-summary/v1".into()]);
    next.attempt_id = Some(uuid::Uuid::new_v4().to_string());
    next.expected_engine_version = Some(env!("CARGO_PKG_VERSION").into());
    let carried = run(&state, next.clone()).await;
    assert_eq!(carried[1]["episode"], *historical);
    assert_eq!(carried[2]["report"]["total_cost_usd"], 0.0);
    next.run_id = Some("older".into());
    next.required_capabilities.clear();
    next.attempt_id = None;
    next.expected_engine_version = None;
    assert!(run(&state, next).await[1]["episode"]["metrics"].get("settledCostUsd").is_none());
    std::fs::remove_dir_all(&state.data_dir).unwrap();
}

#[tokio::test]
async fn isolated_rubric_cache_does_not_read_or_write_semantic_guard_results() {
    let state = test_state();
    let mut req = hosted_request();
    req.spec.variants[0].guards = serde_json::from_value(json!([{
        "id":"hours","name":"Check hours","tool":"get_order","mode":"enforced",
        "rule":{"kind":"semantic_predicate","predicate":"Outside opening hours?","threshold":0.8},
        "onViolation":{"action":"block","errorDesign":{"code":"CLOSED","message":"Closed"}}
    }]))
    .unwrap();
    // The legacy lane caches semantic decisions even with useCache:false.
    let legacy = run(&state, req.clone()).await;
    assert!(legacy.last().unwrap()["report"]["decision_cache_misses"].as_u64().unwrap() > 0);
    let cache = state.data_dir.join("decision-cache");
    assert!(std::fs::read_dir(&cache).unwrap().count() > 0);
    req.required_capabilities.extend([SETTLED_COSTS.into(), RUN_JUDGE_CACHE.into()]);
    req.run_id = Some("isolated".into());
    let isolated = run(&state, req.clone()).await;
    assert!(isolated.last().unwrap()["report"].get("decision_cache_hits").is_none());
    assert!(isolated.last().unwrap()["report"]["decision_cache_misses"].as_u64().unwrap() > 0);
    std::fs::remove_dir_all(&cache).unwrap();
    req.run_id = Some("isolated-again".into());
    run(&state, req).await;
    assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
    std::fs::remove_dir_all(&state.data_dir).unwrap();
}

#[tokio::test]
async fn generation_regrade_and_full_cache_hit_preserve_historical_target_without_rebilling() {
    let state = test_state();
    let mut req = request("first");
    req.use_cache = true;
    let fresh = run(&state, req.clone()).await;
    let historical = &fresh[1]["episode"]["metrics"]["targetCostUsd"];
    req.run_id = Some("hit".into());
    let hit = run(&state, req.clone()).await;
    req.run_id = Some("regrade".into());
    req.spec.scenarios[0].assertions =
        serde_json::from_value(json!([{"kind":"llm_rubric","rubric_id":"r","criterion":"Revised question."}])).unwrap();
    let regraded = run(&state, req).await;
    for (events, disposition) in [(hit, "episode_hit"), (regraded, "regraded")] {
        let m = &events[1]["episode"]["metrics"];
        assert_eq!(events[1]["episode"]["cacheHit"], true);
        assert_eq!(m["cacheDisposition"], disposition);
        assert_eq!(m["targetCostUsd"], *historical);
        assert_eq!(m["settledTargetCostUsd"], 0.0);
        assert_eq!(m["settledCostUsd"], m["settledJudgeCostUsd"]);
        assert_eq!(m["settledCostUsd"], events[2]["report"]["total_cost_usd"]);
    }
    std::fs::remove_dir_all(&state.data_dir).unwrap();
}

#[tokio::test]
async fn guard_spend_prefix_tail_and_paid_regrade_are_exact_and_inconsistent_results_fail_closed() {
    let state = test_state();
    let mut req = request("record");
    req.save_simpacks = true;
    let events = run(&state, req).await;
    let dir = PathBuf::from(events[2]["report"]["run_dir"].as_str().unwrap());
    let mut rec: EpisodeRecord = serde_json::from_str(&std::fs::read_to_string(dir.join("episodes.jsonl")).unwrap()).unwrap();
    let mut report: rsim_core::scheduler::RunReport = serde_json::from_value(events[2]["report"].clone()).unwrap();
    let mut original = SettlementCheck::default();
    assert!(original.observe(&rec).is_some());
    assert!(original.agrees(&report, 0));
    assert!(!original.agrees(&report, 1));
    let recorded_total = report.total_cost_usd;
    report.total_cost_usd = recorded_total.next_up();
    assert!(!original.agrees(&report, 0));
    report.total_cost_usd = recorded_total;
    report.total_cost_usd += 0.000_001;
    assert!(!original.agrees(&report, 0));
    let mut check = SettlementCheck::default();
    rec.target_cost_usd = Some(3.0);
    let mut timing = rec.telemetry.take().unwrap();
    timing.cache_status = EpisodeCacheStatus::CausalPrefixReused;
    timing.agent_cost_usd = 0.000_000_51;
    timing.guard_decision_cost_usd = 0.000_000_49;
    rec.judge_cost_usd = 0.001;
    rec.simulator_cost_usd = 0.002;
    rec.cost_usd = timing.agent_cost_usd + timing.guard_decision_cost_usd + rec.judge_cost_usd + rec.simulator_cost_usd;
    rec.telemetry = Some(timing);
    let receipt = serde_json::to_value(check.observe(&rec).unwrap()).unwrap();
    assert_eq!(
        receipt,
        json!({
            "cacheDisposition":"prefix_reused", "settledTargetCostUsd":0.000_000_51, "guardDecisionCostUsd":0.000_000_49,
            "settledJudgeCostUsd":0.001, "settledSimulatorCostUsd":0.002, "settledCostUsd":rec.cost_usd,
        })
    );
    rec.cache_hit = true;
    rec.telemetry = Some(rsim_core::forecast::EpisodeTelemetry { cache_status: EpisodeCacheStatus::Regraded, ..Default::default() });
    rec.simulator_cost_usd = 0.0;
    rec.cost_usd = rec.judge_cost_usd;
    let regrade = serde_json::to_value(check.observe(&rec).unwrap()).unwrap();
    assert_eq!(regrade["cacheDisposition"], "regraded");
    assert_eq!(regrade["settledTargetCostUsd"], 0.0);
    assert_eq!(regrade["settledCostUsd"], 0.001);
    for amount in [0.0, -1.0, 0.000_999, rec.judge_cost_usd.next_up(), f64::NAN, f64::INFINITY] {
        rec.cost_usd = amount;
        assert!(check.observe(&rec).is_none());
    }
    rec.judge_cost_usd = 0.0;
    rec.cost_usd = -0.0;
    let mut zero = SettlementCheck::default();
    assert!(zero.observe(&rec).is_some());
    report.total_cost_usd = -0.0;
    assert!(zero.agrees(&report, 0));
    rec.telemetry = None;
    assert!(check.observe(&rec).is_none());
    std::fs::remove_dir_all(&state.data_dir).unwrap();
}

#[tokio::test]
async fn rubric_reuse_requires_explicit_isolation_and_expires_between_runs() {
    let state = test_state();
    for (receipts, persistent) in [(false, false), (false, true), (true, true)] {
        let mut req = request("invalid");
        if !receipts {
            req.required_capabilities.clear();
        }
        req.use_cache = persistent;
        req.required_capabilities.push(RUN_JUDGE_CACHE.into());
        let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(req)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
    for (id, cache) in [("off", false), ("first", true), ("second", true)] {
        let mut req = request(id);
        req.spec.trials = 2;
        req.spec.concurrency = 2;
        if cache {
            req.required_capabilities.push(RUN_JUDGE_CACHE.into());
        }
        let events = run(&state, req).await;
        let report = &events.last().unwrap()["report"];
        assert_eq!(report["judge_cache_hits"], usize::from(cache));
        assert_eq!(report["judge_cache_misses"], 2 - usize::from(cache));
        let mut total = 0.0;
        for frame in &events[1..3] {
            assert_eq!(frame["episode"]["cacheHit"], false);
            let m = &frame["episode"]["metrics"];
            assert_eq!(m["cacheDisposition"], "fresh");
            total += m["settledCostUsd"].as_f64().unwrap();
        }
        assert_eq!(total, report["total_cost_usd"].as_f64().unwrap());
    }
    assert!(!state.data_dir.join(".rsim-cache.sqlite").exists());
    for cache in ["judge-cache", "decision-cache"] {
        assert_eq!(std::fs::read_dir(state.data_dir.join(cache)).unwrap().count(), 0);
    }
    std::fs::remove_dir_all(&state.data_dir).unwrap();
}
