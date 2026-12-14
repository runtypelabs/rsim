use super::*;

const SCENARIO: &str = "target-turns/scenario-order-v1";
const VARIANT: &str = "target-turns/variant-order-v1";

fn ordered(order: Option<&str>) -> RsimExecuteRunRequest {
    let mut req = request();
    if let Some(name) = order {
        req.required_capabilities.push(name.to_owned());
    }
    req.spec.trials = 2;
    req.spec.concurrency = 1;
    req.spec.scenarios[0].max_turns = 1;
    req.spec.scenarios[0].follow_ups.clear();
    let mut second = req.spec.scenarios[0].clone();
    second.id = "scenario_b".into();
    second.name = "Weekend".into();
    req.spec.scenarios.push(second);
    let mut candidate = req.spec.variants[0].clone();
    candidate.id = "variant_b".into();
    candidate.name = "Candidate".into();
    req.spec.variants.push(candidate);
    req
}

fn coordinate(req: &JsonValue) -> usize {
    4 * req["trialIndex"].as_u64().unwrap() as usize
        + 2 * usize::from(req["scenarioId"] == "scenario_b")
        + usize::from(req["variantId"] == "variant_b")
}

fn reply(mut body: JsonValue) -> Response {
    if body.get("turnIndex").is_none() {
        body["episodeLimitMicrousd"] = json!(3400);
        return Json(body).into_response();
    }
    let mut response = fixture()["response"].clone();
    response["episodeId"] = json!(format!("simep_cell{}", coordinate(&body)));
    for key in ["variantId", "scenarioId", "trialIndex"] {
        response[key] = body[key].clone();
    }
    Json(response).into_response()
}

#[tokio::test]
async fn requested_order_preserves_coordinates_and_budget_admission() {
    for (order, expected) in
        [(None, [0, 1, 2, 3, 4, 5, 6, 7]), (Some(SCENARIO), [0, 1, 4, 5, 2, 3, 6, 7]), (Some(VARIANT), [0, 2, 4, 6, 1, 3, 5, 7])]
    {
        let mut host = host(reply).await;
        let mut req = ordered(order);
        req.required_capabilities.push(TARGET_BUDGET.into());
        let events = frames(execute(&host.state, req).await).await;
        assert_eq!(events[0]["planned_episodes"], 8);
        assert_eq!(events.len(), 10);
        for (pos, cell) in expected.into_iter().enumerate() {
            let budget = host.requests.try_recv().unwrap();
            assert!(budget.get("turnIndex").is_none());
            assert_eq!(coordinate(&budget), cell);
            assert_eq!(coordinate(&host.requests.try_recv().unwrap()), cell);
            assert_eq!(coordinate(&events[pos + 1]["episode"]), cell);
        }
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn requested_order_preserves_a_sparse_selection() {
    use rsim_core::cell_selection::CellSelection;
    let mut host = host(reply).await;
    let mut req = ordered(Some(SCENARIO));
    let attempt = uuid::Uuid::new_v4().to_string();
    req.attempt_id = Some(attempt.clone());
    req.expected_engine_version = Some(env!("CARGO_PKG_VERSION").into());
    req.required_capabilities.extend(["bound-stream/v1".to_owned(), CELL_SELECTION.to_owned()]);
    let indices = vec![0, 2, 5, 7];
    let digest = CellSelection::digest_for(&req.spec, "run_demo", &attempt, &"5".repeat(64), &indices).unwrap();
    req.cell_selection = Some(CellSelection { indices, digest, deferred: None });
    let events = frames(execute(&host.state, req).await).await;
    assert_eq!(events[0]["planned_episodes"], 4);
    for cell in [0, 5, 2, 7] {
        assert_eq!(coordinate(&host.requests.try_recv().unwrap()), cell);
    }
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn requested_order_is_negotiated_once_and_requires_a_fresh_full_schedule() {
    let mut host = host(reply).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    let Json(disabled) = handle_health(State(test_state())).await;
    for name in [SCENARIO, VARIANT] {
        assert!(health["capabilities"].as_array().unwrap().contains(&json!(name)));
        assert!(!disabled["capabilities"].as_array().unwrap().contains(&json!(name)));
        let mut duplicate = ordered(Some(SCENARIO));
        duplicate.required_capabilities.push(name.to_owned());
        assert_eq!(execute(&host.state, duplicate).await.status(), StatusCode::BAD_REQUEST);
        let mut no_target = ordered(Some(name));
        no_target.required_capabilities.retain(|cap| cap != TARGET_TURNS);
        assert_eq!(execute(&host.state, no_target).await.status(), StatusCode::BAD_REQUEST);
        let mut halving = ordered(Some(name));
        halving.spec.strategy = rsim_core::spec::SearchStrategy::Halving;
        assert_eq!(execute(&host.state, halving).await.status(), StatusCode::BAD_REQUEST);
    }
    assert!(host.requests.try_recv().is_err());
}
