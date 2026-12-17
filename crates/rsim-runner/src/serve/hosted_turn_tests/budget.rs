use super::*;

const CAPABILITY: &str = "target-turns/budget-v1";

fn authorized() -> RsimExecuteRunRequest {
    let mut req = request();
    req.required_capabilities.push(CAPABILITY.to_owned());
    req
}

fn coordinates() -> JsonValue {
    json!({"runId":"run_demo", "variantId":"variant_a", "scenarioId":"scenario_a", "trialIndex":0})
}

fn cap(limit: u64) -> JsonValue {
    let mut response = coordinates();
    response["episodeLimitMicrousd"] = json!(limit);
    response
}

#[tokio::test]
async fn refused_admission_drains_the_other_active_episode_before_failing_the_run() {
    let refused = tokio_util::sync::CancellationToken::new();
    let mut host = host(move |mut body| {
        if body["trialIndex"] == 0 {
            // INVARIANT: Drop the open body only once the runner has received and rejected the response headers.
            let guard = refused.clone().drop_guard();
            let stream = futures::stream::once(async move {
                let _guard = guard;
                std::future::pending::<Result<String, std::io::Error>>().await
            });
            return (StatusCode::SERVICE_UNAVAILABLE, [("x-rsim-pre-dispatch", "true")], Body::from_stream(stream)).into_response();
        }
        if body.get("turnIndex").is_none() {
            body["episodeLimitMicrousd"] = json!(3400);
            return Json(body).into_response();
        }
        let mut response = fixture()["response"].clone();
        response["trialIndex"] = body["trialIndex"].clone();
        let ready = refused.clone();
        Response::new(Body::from_stream(futures::stream::once(async move {
            ready.cancelled().await;
            Ok::<_, std::io::Error>(response.to_string())
        })))
    })
    .await;
    let mut req = authorized();
    req.spec.trials = 3;
    req.spec.concurrency = 2;
    let events = frames(execute(&host.state, req).await).await;
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[1]["episode"]["trialIndex"], 1);
    assert_eq!(events[2]["event"], "run_error");
    let mut calls = Vec::new();
    while let Ok(body) = host.requests.try_recv() {
        calls.push((body["trialIndex"].as_u64().unwrap(), body["turnIndex"].as_u64()));
    }
    calls.sort();
    assert_eq!(calls, [(0, None), (1, None), (1, Some(0))]);
}

#[tokio::test]
async fn a_selected_trial_never_reserves_a_budget_for_an_omitted_cell() {
    use rsim_core::cell_selection::CellSelection;
    let mut host = host(|mut request| {
        if request.get("turnIndex").is_none() {
            request["episodeLimitMicrousd"] = json!(3400);
            return Json(request).into_response();
        }
        let mut response = fixture()["response"].clone();
        response["trialIndex"] = request["trialIndex"].clone();
        Json(response).into_response()
    })
    .await;
    let mut req = authorized();
    req.spec.trials = 4;
    req.attempt_id = Some(uuid::Uuid::new_v4().to_string());
    req.expected_engine_version = Some(env!("CARGO_PKG_VERSION").into());
    req.required_capabilities.extend(["bound-stream/v1".to_owned(), CELL_SELECTION.to_owned()]);
    let indices = vec![2];
    let digest = CellSelection::digest_for(&req.spec, "run_demo", req.attempt_id.as_deref().unwrap(), &"5".repeat(64), &indices).unwrap();
    req.cell_selection = Some(CellSelection { indices, digest, deferred: None });
    let events = frames(execute(&host.state, req).await).await;
    assert_eq!(events[0]["planned_episodes"], 1);
    assert_eq!(events[1]["episode"]["trialIndex"], 2);
    assert_eq!(events[2]["report"]["total_cost_usd"], 0.0034);
    for _ in 0..2 {
        assert_eq!(host.requests.try_recv().unwrap()["trialIndex"], 2);
    }
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn cancelling_a_pending_companion_never_reserves_its_deferred_member() {
    use rsim_core::cell_selection::CellSelection;
    let mut host = host(|_| Response::new(Body::from_stream(futures::stream::pending::<Result<String, std::io::Error>>()))).await;
    let mut req = authorized();
    let mut companion = req.spec.variants[0].clone();
    companion.id = "variant_b".into();
    companion.name = "Companion".into();
    req.spec.variants.push(companion);
    req.spec.concurrency = 1;
    let attempt_id = uuid::Uuid::new_v4().to_string();
    req.attempt_id = Some(attempt_id.clone());
    req.expected_engine_version = Some(env!("CARGO_PKG_VERSION").into());
    req.required_capabilities.extend(["bound-stream/v1".to_owned(), CELL_SELECTION.to_owned(), CELL_DEFER.to_owned()]);
    let indices = vec![0, 1];
    let base = CellSelection::digest_for(&req.spec, "run_demo", &attempt_id, &"5".repeat(64), &indices).unwrap();
    let digest = CellSelection::deferred_digest(&base, &[0]).unwrap();
    req.cell_selection = Some(CellSelection { indices, digest: digest.clone(), deferred: Some(vec![0]) });
    let response = execute(&host.state, req).await;
    assert_eq!(response.status(), StatusCode::OK);
    let first = tokio::time::timeout(Duration::from_secs(2), host.requests.recv()).await.unwrap().unwrap();
    assert_eq!(first["variantId"], "variant_b");
    let cancelled = handle_cancel(
        State(host.state.clone()),
        HeaderMap::new(),
        Json(CancelBody { run_id: "run_demo".into(), attempt_id: Some(attempt_id.clone()) }),
    )
    .await;
    assert_eq!(cancelled.status(), StatusCode::OK);
    let events = frames(response).await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["termination"], "cancelled");
    for event in &events {
        assert_eq!(event["attempt_id"], attempt_id);
        assert_eq!(event["selection_digest"], digest);
    }
    assert_eq!(host.state.total_episodes.load(Ordering::Relaxed), 0);
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn narrower_grant_is_required_before_any_turn_and_stops_at_exact_equality() {
    let mut host = host(|body| {
        let reply = if body == coordinates() { cap(3400) } else { fixture()["response"].clone() };
        Json(reply).into_response()
    })
    .await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(CAPABILITY)));
    let events = frames(execute(&host.state, authorized()).await).await;
    assert_eq!(events[1]["episode"]["termination"], "spend_cap", "{events:#?}");
    assert_eq!(events[1]["episode"]["metrics"]["targetCostUsd"], 0.0034);
    assert_eq!(events[2]["termination"], "completed");
    assert_eq!(host.requests.try_recv().unwrap(), coordinates());
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn each_trial_uses_its_own_grant_without_changing_the_run_ceiling() {
    let mut host = host(|mut body| {
        let trial = body["trialIndex"].as_u64().unwrap();
        if body.get("turnIndex").is_none() {
            body["episodeLimitMicrousd"] = json!(3400 + trial * 100);
            return Json(body).into_response();
        }
        let mut response = fixture()[if body["turnIndex"] == 0 { "response" } else { "secondResponse" }].clone();
        response["trialIndex"] = json!(trial);
        response["episodeId"] = json!(format!("trial_{trial}"));
        Json(response).into_response()
    })
    .await;
    let mut req = authorized();
    req.spec.concurrency = 1;
    req.spec.trials = 2;
    req.spec.budget_usd = 0.007;
    let events = frames(execute(&host.state, req).await).await;
    let mut results = events
        .iter()
        .filter_map(|e| e.get("episode"))
        .map(|ep| (ep["trialIndex"].as_u64().unwrap(), ep["turns"].as_u64().unwrap()))
        .collect::<Vec<_>>();
    results.sort_unstable();
    assert_eq!(results, [(0, 1), (1, 2)], "{events:?}");
    assert_eq!(events.last().unwrap()["termination"], "completed");
    let mut calls = Vec::new();
    while let Ok(body) = host.requests.try_recv() {
        calls.push((body["trialIndex"].as_u64().unwrap(), body["turnIndex"].as_u64()));
    }
    calls.sort();
    assert_eq!(calls, [(0, None), (0, Some(0)), (1, None), (1, Some(0)), (1, Some(1))]);
}

#[tokio::test]
async fn rejects_widening_invalid_identity_and_unknown_terms_before_turns() {
    let mut cases = vec![cap(0), coordinates(), cap(3501)];
    for (name, value) in [
        ("runId", json!("other")),
        ("variantId", json!("other")),
        ("scenarioId", json!("other")),
        ("trialIndex", json!(1)),
        ("episodeLimitMicrousd", json!(1.5)),
        ("episodeLimitMicrousd", json!(-1)),
        ("unused", json!("unexpected")),
    ] {
        let mut reply = cap(3400);
        reply[name] = value;
        cases.push(reply);
    }
    for reply in cases {
        for run_limit in [false, true] {
            let copy = reply.clone();
            let mut host = host(move |_| Json(copy.clone()).into_response()).await;
            let mut req = authorized();
            if run_limit {
                req.spec.budget_usd = 0.0035;
            } else {
                req.spec.episode_budget_usd = 0.0035;
            }
            let events = frames(execute(&host.state, req).await).await;
            assert_eq!(events[1]["event"], "run_error", "{reply:#?}");
            assert_eq!(host.requests.try_recv().unwrap(), coordinates());
            assert!(host.requests.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn no_implicit_call_no_retry_and_no_unbound_activation() {
    let disabled = test_state();
    let Json(health) = handle_health(State(disabled.clone())).await;
    assert!(!health["capabilities"].as_array().unwrap().contains(&json!(CAPABILITY)));
    let mut host = host(|_| StatusCode::SERVICE_UNAVAILABLE.into_response()).await;
    let mut req = authorized();
    req.required_capabilities.retain(|cap| cap != TARGET_TURNS);
    req.spec.target = serde_json::from_value(json!({"kind":"native_agent"})).unwrap();
    req.provider_api_keys.clear();
    assert_eq!(execute(&host.state, req).await.status(), StatusCode::BAD_REQUEST);
    assert!(host.requests.try_recv().is_err());
    let events = frames(execute(&host.state, authorized()).await).await;
    assert_eq!(events[1]["event"], "run_error");
    assert_eq!(host.requests.try_recv().unwrap(), coordinates());
    assert!(host.requests.try_recv().is_err());
    let events = frames(execute(&host.state, request()).await).await;
    assert_eq!(events[1]["event"], "run_error");
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert!(host.requests.try_recv().is_err());
}
