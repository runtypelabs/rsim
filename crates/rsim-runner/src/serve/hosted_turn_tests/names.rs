use super::*;

fn policy(labels: &JsonValue, turns: usize) -> RsimExecuteRunRequest {
    let mut req = request();
    bind_frozen(&mut req);
    req.required_capabilities.push(TARGET_NAMES.into());
    let scenario = &mut req.spec.scenarios[0];
    scenario.assertions.clear();
    scenario.max_turns = turns;
    scenario.frozen_grading = Some(
        serde_json::from_value(json!({
            "version":FROZEN_GRADING,
            "accepted_terminations":["max_turns"],
            "alias_labels":labels,
            "checks":[
                {"id":"any","rule":{"kind":"calls","tool":"catalog","minimum":1}},
                {"id":"once","rule":{"kind":"calls","tool":"catalog","minimum":1,"maximum":1}},
                {"id":"absent","rule":{"kind":"calls","tool":"catalog","minimum":0,"maximum":0}},
                {"id":"order","rule":{"kind":"tool_order","tools":["catalog","catalog"]}},
                {"id":"shown","rule":{"kind":"calls","tool":"hours","minimum":1}}
            ]
        }))
        .unwrap(),
    );
    req
}

fn row(matches: &[usize], uncertain: &[usize]) -> JsonValue {
    json!([{"index":0,"matches":matches,"uncertain":uncertain}])
}

#[tokio::test]
async fn visible_aliases_require_negotiated_bound_and_declared_labels() {
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(TARGET_NAMES)));
    let Json(disabled) = handle_health(State(test_state())).await;
    assert!(!disabled["capabilities"].as_array().unwrap().contains(&json!(TARGET_NAMES)));
    let mut req = policy(&json!(["catalog"]), 1);
    req.required_capabilities.retain(|c| c != TARGET_NAMES);
    assert_eq!(execute(&host.state, req).await.status(), StatusCode::BAD_REQUEST);
    for bad in [json!([]), json!(["catalog", "catalog"]), json!(["unrequested"]), json!([""])] {
        assert_eq!(execute(&host.state, policy(&bad, 1)).await.status(), StatusCode::BAD_REQUEST);
    }
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn names_resolve_per_ordinal_not_per_spelling_and_ambiguous_calls_never_prove_absence() {
    let yes = row(&[0], &[]);
    let maybe = row(&[], &[0]);
    let no = row(&[], &[]);
    for (first, second, expected) in [
        (yes.clone(), yes.clone(), [true, false, false, true, true]),
        (yes.clone(), no.clone(), [true, true, false, false, true]),
        (no.clone(), yes.clone(), [true, true, false, false, true]),
        (yes, maybe.clone(), [true, false, false, false, true]),
        (maybe, no.clone(), [false, false, false, false, true]),
        (no.clone(), no, [false, false, true, false, true]),
    ] {
        let host = host(move |body| {
            let mut reply = fixture()["response"].clone();
            reply["turnIndex"] = body["turnIndex"].clone();
            reply["tool_aliases"] = if body["turnIndex"] == 0 { first.clone() } else { second.clone() };
            Json(reply).into_response()
        })
        .await;
        let events = frames(execute(&host.state, policy(&json!(["catalog"]), 2)).await).await;
        let scores = events[1]["episode"]["scores"].as_array().unwrap();
        assert_eq!(scores.iter().map(|s| s["passed"].as_bool().unwrap()).collect::<Vec<_>>(), expected);
        let text = serde_json::to_string(&events).unwrap();
        assert!(!text.contains("tool_aliases") && !text.contains("catalog"));
    }
}

#[tokio::test]
async fn reject_missing_reordered_widened_or_conflicting_name_claims_before_grading() {
    for aliases in [
        JsonValue::Null,
        json!([]),
        row(&[0, 0], &[]),
        row(&[0], &[0]),
        row(&[1], &[]),
        row(&[], &[2]),
        json!([{"index":1,"matches":[0],"uncertain":[]}]),
        json!([{"index":0,"matches":[0],"uncertain":[],"prompt":"extra"}]),
        json!([{"index":0,"matches":[0]}]),
    ] {
        let mut host = host(move |_| {
            let mut reply = fixture()["response"].clone();
            if !aliases.is_null() {
                reply["tool_aliases"] = aliases.clone();
            }
            Json(reply).into_response()
        })
        .await;
        let events = frames(execute(&host.state, policy(&json!(["catalog", "hours"]), 1)).await).await;
        assert_eq!(events[1]["event"], "run_error", "{events:#?}");
        assert!(host.requests.try_recv().is_ok());
        assert!(host.requests.try_recv().is_err());
    }
    let host = host(|_| {
        let mut reply = fixture()["response"].clone();
        reply["tool_aliases"] = row(&[], &[]);
        Json(reply).into_response()
    })
    .await;
    let events = frames(execute(&host.state, request()).await).await;
    assert_eq!(events[1]["event"], "run_error");
}
