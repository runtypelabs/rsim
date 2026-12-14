use super::{tests::test_state, *};
use rsim_core::cell_selection::CellSelection;

const DIGEST: &str = "82b806abae6854ec5b9f182066006ccf147ecdbfa8716e83eade7e97a326ee37";

fn request() -> RsimExecuteRunRequest {
    serde_json::from_value(json!({
        "runId":"job", "attemptId":"12345678-1234-4abc-9123-123456789abc",
        "expectedEngineVersion":env!("CARGO_PKG_VERSION"), "executionContractDigest":"a".repeat(64),
        "requiredCapabilities":["execution-contract/v1","bound-stream/v1",CELL_SELECTION,"compact-summary/v1",EPISODE_PROGRESS],
        "useCache":false, "cellSelection":{"indices":[1,4,11],"digest":DIGEST},
        "spec":{
            "name":"Independent cells","trials":3,"strategy":"full","world":{},"llm":{"kind":"mock","rules":[{"reply":"Yes"}]},
            "variants":[{"id":"a","name":"A","system_prompt":"Hello"},{"id":"b","name":"B","system_prompt":"Hello"}],
            "scenarios":[
                {"id":"x","name":"Ask","persona":"Reader","goal":"Find","opening_message":"When?","max_turns":1},
                {"id":"y","name":"Tell","persona":"Reader","goal":"Tell","opening_message":"Why?","max_turns":1}
            ]
        }
    }))
    .unwrap()
}

fn bind(request: &mut RsimExecuteRunRequest, indices: Vec<usize>) {
    let digest = CellSelection::digest_for(
        &request.spec,
        request.run_id.as_deref().unwrap(),
        request.attempt_id.as_deref().unwrap(),
        request.execution_contract_digest.as_deref().unwrap(),
        &indices,
    )
    .unwrap();
    request.cell_selection = Some(CellSelection { indices, digest, deferred: None });
}

async fn send(state: &ServeState, request: RsimExecuteRunRequest) -> Response {
    handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request)).await
}

async fn frames(response: Response) -> Vec<JsonValue> {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
    std::str::from_utf8(&bytes).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[tokio::test]
async fn selected_cells_retain_coordinates_progress_and_only_their_own_usage() {
    let state = test_state();
    let req = request();
    let events = frames(send(&state, req.clone()).await).await;
    assert_eq!(events[0]["planned_episodes"], 3);
    assert_eq!(events[0]["trials"], 3);
    let terminal = events.last().unwrap();
    assert_eq!(terminal["event"], "run_completed");
    assert_eq!(terminal["termination"], "completed");
    for event in [&events[0], terminal] {
        assert_eq!(event["selection_digest"], DIGEST);
        assert_eq!(event["attempt_id"], req.attempt_id.as_deref().unwrap());
    }
    let report = &terminal["report"];
    assert_eq!(report["planned_episodes"], 3);
    assert_eq!(report["completed_episodes"], 3);
    assert_eq!(report["pruned_episodes"], 0);
    let mut results = HashSet::new();
    let mut progress = HashSet::new();
    for event in &events {
        if event["event"] == "episode_completed" {
            let ep = &event["episode"];
            assert!(results.insert((
                ep["variantId"].as_str().unwrap(),
                ep["scenarioId"].as_str().unwrap(),
                ep["trialIndex"].as_u64().unwrap()
            )));
        }
        if event["event"] == "episode_progress" {
            progress.insert((
                event["variant_id"].as_str().unwrap(),
                event["scenario_id"].as_str().unwrap(),
                event["trial_index"].as_u64().unwrap(),
            ));
        }
    }
    assert_eq!(results, HashSet::from([("b", "x", 0), ("a", "x", 1), ("b", "y", 2)]));
    assert_eq!(progress, results);
    assert_ne!(send(&state, req.clone()).await.status(), StatusCode::OK);
    let mut next = req;
    next.attempt_id = Some(uuid::Uuid::new_v4().to_string());
    assert_eq!(send(&state, next.clone()).await.status(), StatusCode::BAD_REQUEST);
    bind(&mut next, vec![5]);
    let followup = frames(send(&state, next).await).await;
    assert_ne!(followup[0]["selection_digest"], DIGEST);
    assert_eq!(followup[0]["planned_episodes"], 1);
    let _ = std::fs::remove_dir_all(state.data_dir);
}

#[tokio::test]
async fn conflicting_or_stale_selection_never_claims_an_attempt() {
    let state = test_state();
    for mode in 0..18 {
        let mut req = request();
        match mode {
            0 => req.spec.variants.reverse(),
            1 => req.spec.scenarios.reverse(),
            2 => req.spec.trials += 1,
            3 => {
                req.cell_selection.as_mut().unwrap().indices.remove(0);
            }
            4 => req.execution_contract_digest = Some("c".repeat(64)),
            5 => req.attempt_id = Some(uuid::Uuid::new_v4().to_string()),
            6 => req.required_capabilities.retain(|c| c != CELL_SELECTION),
            7 => req.required_capabilities.retain(|c| c != "bound-stream/v1"),
            8 => req.cell_selection = None,
            9 => req.use_cache = true,
            10 => req.save_simpacks = true,
            11 => bind(&mut req, vec![1, 1]),
            12 => bind(&mut req, vec![4, 1]),
            13 => bind(&mut req, vec![12]),
            14 => bind(&mut req, vec![]),
            15 => req.spec.shared_entity_guards = true,
            16 => req.spec.max_scenarios = Some(1),
            _ => req.required_capabilities.push(BOUNDED.into()),
        }
        assert_eq!(send(&state, req).await.status(), StatusCode::BAD_REQUEST, "mode {mode}");
    }
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
}

const DEFERRED_DIGEST: &str = "8c49cc0a7e8a5d85c18fd6e7204512e83e52bc2386ac3607e160176817333ef7";

fn paired_request() -> RsimExecuteRunRequest {
    let mut req = request();
    req.spec.concurrency = 1;
    req.required_capabilities.push("cell-selection/defer-v1".into());
    req.cell_selection = Some(
        serde_json::from_value(json!({
            "digest": DEFERRED_DIGEST,
            "indices": [0,1,2,3,5,6,7,8,9,10],
            "deferred": [0,6,9]
        }))
        .unwrap(),
    );
    req
}

#[tokio::test]
async fn deferred_members_run_after_their_selected_companions_and_keep_original_coordinates() {
    let state = test_state();
    let events = frames(send(&state, paired_request()).await).await;
    let mut order = Vec::new();
    for event in &events {
        if event["event"] == "episode_completed" {
            let ep = &event["episode"];
            let scenario = match ep["scenarioId"].as_str().unwrap() {
                "x" => 0,
                "y" => 1,
                other => panic!("unexpected scenario {other}"),
            };
            let variant = match ep["variantId"].as_str().unwrap() {
                "a" => 0,
                "b" => 1,
                other => panic!("unexpected variant {other}"),
            };
            order.push((ep["trialIndex"].as_u64().unwrap() * 2 + scenario) * 2 + variant);
        }
    }
    let terminal = events.last().unwrap();
    for event in [&events[0], terminal] {
        assert_eq!(event["selection_digest"], DEFERRED_DIGEST);
    }
    assert_eq!(order, vec![1, 0, 2, 3, 5, 7, 6, 8, 9, 10]);
    assert_eq!(terminal["report"]["planned_episodes"], 10);
    assert_eq!(terminal["report"]["completed_episodes"], 10);
    let mut plain = paired_request();
    plain.attempt_id = Some(uuid::Uuid::new_v4().to_string());
    plain.required_capabilities.retain(|cap| cap != CELL_DEFER);
    bind(&mut plain, vec![0, 1, 2, 3, 5, 6, 7, 8, 9, 10]);
    let ordinary = frames(send(&state, plain).await).await;
    assert!(terminal["report"]["total_cost_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(terminal["report"]["total_cost_usd"], ordinary.last().unwrap()["report"]["total_cost_usd"]);
    let _ = std::fs::remove_dir_all(state.data_dir);
}

fn defer(req: &mut RsimExecuteRunRequest, indices: Vec<usize>, deferred: Vec<usize>) {
    bind(req, indices);
    let cells = req.cell_selection.as_mut().unwrap();
    cells.digest = CellSelection::deferred_digest(&cells.digest, &deferred).unwrap();
    cells.deferred = Some(deferred);
}

#[tokio::test]
async fn deferral_is_bound_to_the_selected_set_not_a_way_to_nominate_more_work() {
    let state = test_state();
    for mode in 0..13 {
        let mut req = paired_request();
        match mode {
            0 => req.required_capabilities.retain(|cap| cap != CELL_DEFER),
            1 => req.required_capabilities.retain(|cap| cap != CELL_SELECTION),
            2 => bind(&mut req, vec![0, 1]),
            3 => req.cell_selection.as_mut().unwrap().deferred = Some(vec![6]),
            4 => req.attempt_id = Some(uuid::Uuid::new_v4().to_string()),
            5 => req.spec.scenarios.reverse(),
            6 => req.spec.variants.reverse(),
            7 => defer(&mut req, vec![0, 1, 2], vec![2]),
            8 => defer(&mut req, vec![0, 1, 2], vec![0, 1]),
            9 => defer(&mut req, vec![0, 1, 2, 3], vec![2, 0]),
            10 => defer(&mut req, vec![0, 1, 2], vec![0, 0]),
            11 => defer(&mut req, vec![0, 1, 2], vec![3]),
            _ => defer(&mut req, vec![0, 1], vec![]),
        }
        assert_eq!(send(&state, req).await.status(), StatusCode::BAD_REQUEST, "mode {mode}");
    }
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
    for value in [json!(null), json!([1.5]), json!([-1]), json!(["0"])] {
        assert!(serde_json::from_value::<CellSelection>(json!({"digest":DIGEST,"indices":[0,1],"deferred":value})).is_err());
    }
}

#[tokio::test]
async fn multiple_deferred_members_keep_relative_order_within_each_group() {
    let state = test_state();
    let mut req = paired_request();
    for id in ["c", "d"] {
        let mut v = req.spec.variants[0].clone();
        v.id = id.to_owned();
        v.name = id.to_owned();
        req.spec.variants.push(v);
    }
    defer(&mut req, vec![0, 1, 2, 3, 4, 6], vec![0, 2, 4]);
    let events = frames(send(&state, req).await).await;
    let order: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "episode_completed")
        .map(|event| event["episode"]["variantId"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["b", "d", "a", "c", "c", "a"]);
    let _ = std::fs::remove_dir_all(state.data_dir);
}

#[test]
fn offsets_cannot_include_unbound_inputs() {
    for indices in [json!([1.5]), json!([-1]), json!(["0"])] {
        assert!(serde_json::from_value::<CellSelection>(json!({"digest":DIGEST,"indices":indices})).is_err());
    }
    assert!(serde_json::from_value::<CellSelection>(json!({"digest":DIGEST,"indices":[1],"extra":true})).is_err());
}
