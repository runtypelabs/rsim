use super::*;
use std::time::Duration;

mod bounded;

fn request() -> JsonValue {
    let mut req = hosted_request_json();
    req["requiredCapabilities"] = json!(["execution-contract/v1", "bound-stream/v1"]);
    req["attemptId"] = json!(uuid::Uuid::new_v4().to_string());
    req["expectedEngineVersion"] = json!(env!("CARGO_PKG_VERSION"));
    req
}

async fn start(state: &ServeState, body: &JsonValue) -> Response {
    handle_execute_run(State(state.clone()), HeaderMap::new(), Json(serde_json::from_value(body.clone()).unwrap())).await
}

async fn frames(response: Response) -> Vec<JsonValue> {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
    std::str::from_utf8(&bytes).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

async fn cancel(state: &ServeState, req: &JsonValue) -> JsonValue {
    let body = json!({"runId":req["runId"], "attemptId":req["attemptId"]});
    let response = handle_cancel(State(state.clone()), HeaderMap::new(), Json(serde_json::from_value(body).unwrap())).await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
}

fn assert_identity(frame: &JsonValue, req: &JsonValue) {
    assert_eq!(frame["run_id"], req["runId"]);
    assert_eq!(frame["attempt_id"], req["attemptId"]);
    assert_eq!(frame["engine_version"], req["expectedEngineVersion"]);
    assert_eq!(frame["execution_contract_digest"], req["executionContractDigest"]);
}

#[tokio::test]
async fn health_and_identity_are_checked_before_claiming_a_run() {
    let state = test_state();
    let Json(health) = handle_health(State(state.clone())).await;
    let caps = health["capabilities"].as_array().unwrap();
    assert!(caps.contains(&json!("bound-stream/v1")));
    assert!(caps.contains(&json!("compact-summary/v1")));
    let valid = request();
    for (field, value) in [
        ("attemptId", JsonValue::Null),
        ("attemptId", json!("ordinary-token")),
        ("attemptId", json!("AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA")),
        ("attemptId", json!("aaaaaaaa-aaaa-1aaa-8aaa-aaaaaaaaaaaa")),
        ("attemptId", json!("aaaaaaaa-aaaa-4aaa-1aaa-aaaaaaaaaaaa")),
        ("runId", JsonValue::Null),
        ("runId", json!(" ")),
        ("runId", json!(" leading-space")),
        ("runId", json!("a".repeat(129))),
        ("executionContractDigest", JsonValue::Null),
        ("executionContractDigest", json!("X".repeat(64))),
        ("expectedEngineVersion", JsonValue::Null),
        ("expectedEngineVersion", json!("other")),
        ("requiredCapabilities", json!(["bound-stream/v1"])),
        ("requiredCapabilities", json!(["execution-contract/v1", "compact-summary/v1"])),
        ("requiredCapabilities", json!(["execution-contract/v1"])),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = value;
        assert_eq!(start(&state, &invalid).await.status(), StatusCode::BAD_REQUEST, "{field}");
    }
    let mut unbound = hosted_request_json();
    for field in ["expectedEngineVersion", "attemptId"] {
        let mut partial = unbound.clone();
        partial[field] = valid[field].clone();
        assert_eq!(start(&state, &partial).await.status(), StatusCode::BAD_REQUEST);
    }
    unbound["requiredCapabilities"] = json!(["execution-contract/v1", "compact-summary/v1"]);
    assert_eq!(start(&state, &unbound).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
    assert_eq!(frames(start(&state, &valid).await).await.len(), 3);
}

#[tokio::test]
async fn full_bound_stream_echoes_both_edges_and_does_not_replay_a_finished_attempt() {
    let state = test_state();
    let req = request();
    let rows = frames(start(&state, &req).await).await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["event"], "run_started");
    assert_eq!(rows[1]["event"], "episode_completed");
    assert_eq!(rows[2]["event"], "run_completed");
    assert_identity(&rows[0], &req);
    assert_identity(&rows[2], &req);
    assert_eq!(rows[2]["report"]["scenario_results"].as_array().unwrap().len(), 1);
    assert_eq!(start(&state, &req).await.status(), StatusCode::CONFLICT);
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 1);
    assert_eq!(state.total_episodes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn unread_stream_applies_backpressure_and_disconnect_releases_the_run() {
    for progress in [false, true] {
        let state = test_state();
        let mut req = request();
        req["requiredCapabilities"].as_array_mut().unwrap().push(json!("compact-summary/v1"));
        if progress {
            req["requiredCapabilities"].as_array_mut().unwrap().push(json!("episode-progress/v1"));
        }
        req["spec"]["trials"] = json!(24);
        req["spec"]["concurrency"] = json!(4);
        let response = start(&state, &req).await;
        assert_eq!(response.status(), StatusCode::OK);
        let retired = || async {
            while state.active_runs.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        assert!(tokio::time::timeout(Duration::from_millis(500), retired()).await.is_err());
        let token = state.active_cancels.lock().unwrap().token("run_a").unwrap();
        drop(response);
        tokio::time::timeout(Duration::from_secs(3), retired()).await.unwrap();
        assert!(token.is_cancelled());
        assert!(state.active_cancels.lock().unwrap().token("run_a").is_none());
    }
}

#[tokio::test]
async fn cancelling_an_unread_stream_retires_the_owner_without_losing_finished_cells() {
    for mode in ["completed", "progress", "carried"] {
        let state = test_state();
        let mut req = request();
        if mode == "progress" {
            req["requiredCapabilities"].as_array_mut().unwrap().push(json!("episode-progress/v1"));
        }
        if mode == "carried" {
            let fresh = frames(start(&test_state(), &request()).await).await;
            req["carriedEpisodes"] = json!([fresh[1]["episode"]]);
        }
        let response = start(&state, &req).await;
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(cancel(&state, &req).await["cancelled"], true);
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.active_runs.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the unread response must not own the cancelled run");
        assert_eq!(start(&state, &req).await.status(), StatusCode::CONFLICT);
        let next = frames(start(&state, &request()).await).await;
        assert_eq!(next.last().unwrap()["termination"], "completed");
        let old = frames(response).await;
        let terminal = old.last().unwrap();
        assert_identity(terminal, &req);
        assert_eq!(terminal["termination"], "cancelled");
        let delivered = old.iter().filter(|row| row["event"] == "episode_completed").count();
        assert_eq!(terminal["report"]["completed_episodes"], delivered);
        if mode == "carried" {
            assert_eq!(delivered, 1);
            assert_eq!(old[1]["episode"], req["carriedEpisodes"][0]);
        }
        if mode == "progress" {
            assert_eq!(delivered, 0);
        }
    }
}

#[tokio::test]
async fn paused_progress_consumers_do_not_exhaust_first_or_later_turns() {
    async fn paused(first_delivered: bool) {
        let state = test_state();
        let mut req = request();
        req["requiredCapabilities"].as_array_mut().unwrap().push(json!("episode-progress/v1"));
        req["spec"]["turn_timeout_secs"] = json!(1);
        req["spec"]["scenarios"][0]["max_turns"] = json!(2);
        req["spec"]["scenarios"][0]["follow_ups"] = json!(["Synthetic follow-up"]);
        let mut body = start(&state, &req).await.into_body().into_data_stream();
        if first_delivered {
            let _ = body.next().await.unwrap().unwrap();
        }
        tokio::time::sleep(Duration::from_millis(5500)).await;
        let mut turns = Vec::new();
        while let Some(chunk) = body.next().await {
            let frame: JsonValue = serde_json::from_slice(&chunk.unwrap()).unwrap();
            if frame["event"] == "episode_completed" {
                assert_eq!(frame["episode"]["status"], "completed");
                assert_eq!(frame["episode"]["turns"], 2);
            }
            if frame["event"] == "episode_progress" {
                turns.push(frame["turns_completed"].as_u64().unwrap());
            }
        }
        assert_eq!(turns, [0, 1, 2]);
        assert_eq!(state.total_episodes.load(Ordering::Relaxed), 1);
    }
    tokio::join!(paused(false), paused(true));
}

#[tokio::test]
async fn compact_summary_retains_numeric_counts_and_explains_actual_halving() {
    let state = test_state();
    let mut req = request();
    req["requiredCapabilities"].as_array_mut().unwrap().push(json!("compact-summary/v1"));
    req["requiredCapabilities"].as_array_mut().unwrap().push(json!("episode-progress/v1"));
    req["spec"]["strategy"] = json!("halving");
    req["spec"]["trials"] = json!(2);
    for name in ["a", "b", "c"] {
        let mut variant = req["spec"]["variants"][0].clone();
        variant["id"] = json!(name);
        variant["is_baseline"] = json!(false);
        req["spec"]["variants"].as_array_mut().unwrap().push(variant);
    }
    let rows = frames(start(&state, &req).await).await;
    let done = rows.last().unwrap();
    assert_identity(&rows[0], &req);
    assert_identity(done, &req);
    assert_eq!(done["event"], "run_completed");
    assert_eq!(done["termination"], "completed");
    let report = &done["report"];
    assert!(report.get("scenario_results").is_none());
    assert_eq!(report["variants"].as_array().unwrap().len(), 4);
    assert_eq!(report["planned_episodes"], 8);
    assert_eq!(report["pruned_episodes"], 2);
    assert_eq!(report["completed_episodes"], 6);
    assert_eq!(rows.iter().filter(|r| r["event"] == "episode_completed").count(), 6);
    let starts: HashSet<&str> = rows
        .iter()
        .filter(|r| r["event"] == "episode_progress" && r["turns_completed"] == 0)
        .map(|r| r["episode_id"].as_str().unwrap())
        .collect();
    assert_eq!(starts.len(), 6);
    for row in rows.iter().filter(|r| r["event"] == "episode_completed") {
        assert!(starts.contains(row["episode"]["id"].as_str().unwrap()));
    }
    assert!(report["agent_llm_ms"].is_u64());
    assert!(report["grading_ms"].is_u64());
    assert!(report.get("simulator_ms").is_none());
    assert!(report["total_cost_usd"].is_number());
    assert!(done["rate_limiter"].is_object());
}

#[tokio::test]
async fn cancellation_is_attempt_specific_and_a_pre_cancelled_attempt_cannot_start() {
    let state = test_state();
    let early = request();
    assert_eq!(cancel(&state, &early).await["cancelled"], false);
    assert_eq!(start(&state, &early).await.status(), StatusCode::CONFLICT);
    let req = request();
    let response = start(&state, &req).await;
    let malformed = CancelBody { run_id: "run_a".into(), attempt_id: Some("malformed".into()) };
    assert_eq!(handle_cancel(State(state.clone()), HeaderMap::new(), Json(malformed)).await.status(), StatusCode::BAD_REQUEST);
    assert!(!state.active_cancels.lock().unwrap().token("run_a").unwrap().is_cancelled());
    assert_eq!(start(&state, &request()).await.status(), StatusCode::CONFLICT);
    assert_eq!(cancel(&state, &json!({"runId": req["runId"]})).await["cancelled"], false);
    assert_eq!(cancel(&state, &early).await["cancelled"], false);
    assert_eq!(cancel(&state, &req).await["cancelled"], true);
    let rows = frames(response).await;
    let done = rows.last().unwrap();
    assert_identity(done, &req);
    assert_eq!(done["termination"], "cancelled");
    assert_eq!(start(&state, &req).await.status(), StatusCode::CONFLICT);
    let next = request();
    let response = start(&state, &next).await;
    assert_eq!(cancel(&state, &req).await["cancelled"], false);
    let rows = frames(response).await;
    let done = rows.last().unwrap();
    assert_identity(done, &next);
    assert_eq!(done["termination"], "completed");
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn a_disconnected_start_is_retired_without_starting_the_scheduler() {
    let state = test_state();
    let mut req = request();
    req["saveSimpacks"] = json!(true);
    let response = start(&state, &req).await;
    let token = state.active_cancels.lock().unwrap().token("run_a").unwrap();
    drop(response);
    assert!(token.is_cancelled());
    assert_eq!(start(&state, &req).await.status(), StatusCode::CONFLICT);
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.active_runs.load(Ordering::Relaxed) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(start(&state, &req).await.status(), StatusCode::CONFLICT);
    assert_eq!(state.total_episodes.load(Ordering::Relaxed), 0);
    let started = state.data_dir.join("runs").exists();
    let _ = std::fs::remove_dir_all(state.data_dir);
    assert!(!started);
}

#[tokio::test]
async fn an_unauthorized_cancellation_cannot_retire_an_attempt() {
    let mut state = test_state();
    state.bearer_secret = Some(uuid::Uuid::new_v4().to_string());
    let req = request();
    let body = json!({"runId":req["runId"], "attemptId":req["attemptId"]});
    let response = handle_cancel(State(state.clone()), HeaderMap::new(), Json(serde_json::from_value(body).unwrap())).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    state.bearer_secret = None;
    let rows = frames(start(&state, &req).await).await;
    assert_eq!(rows.last().unwrap()["termination"], "completed");
}

#[tokio::test]
async fn failures_after_admission_are_bound_and_not_replayable() {
    let state = test_state();
    let mut req = request();
    req["spec"]["world"]["schema_sql"] = json!("not valid SQL");
    let rows = frames(start(&state, &req).await).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["event"], "run_error");
    assert_identity(&rows[0], &req);
    assert_identity(&rows[1], &req);
    assert_eq!(start(&state, &req).await.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn legacy_frames_keep_their_shape_and_reject_attempt_specific_cancellation() {
    let state = test_state();
    let req = hosted_request_json();
    let response = start(&state, &req).await;
    assert_eq!(cancel(&state, &request()).await["cancelled"], false);
    let rows = frames(response).await;
    let started = &rows[0];
    let done = rows.last().unwrap();
    assert!(started.get("engine_version").is_none());
    assert!(started.get("execution_contract_digest").is_none());
    assert!(started.get("attempt_id").is_none());
    assert!(done.get("attempt_id").is_none());
    assert!(done.get("run_id").is_none());
    assert_eq!(done["termination"], "completed");
    assert_eq!(done["execution_contract_digest"], req["executionContractDigest"]);
    assert_eq!(frames(start(&state, &req).await).await.len(), 3);
}
