use super::*;

fn policy(turns: usize) -> RsimExecuteRunRequest {
    let mut req = request();
    bind_frozen(&mut req);
    req.required_capabilities.push(TARGET_PROCESS.into());
    let scenario = &mut req.spec.scenarios[0];
    scenario.assertions.clear();
    scenario.max_turns = turns;
    scenario.frozen_grading = Some(
        serde_json::from_value(json!({
            "version":FROZEN_GRADING,"accepted_terminations":["max_turns"],
            "checks":[
                {"id":"required","rule":{"kind":"must_call","tools":["catalog"]}},
                {"id":"once","rule":{"kind":"no_repeat","tool":"catalog"}},
                {"id":"visible","rule":{"kind":"calls","tool":"catalog","minimum":0,"maximum":0}}
            ]
        }))
        .unwrap(),
    );
    req
}

fn mapped() -> JsonValue {
    json!({"aliases":[{"shown":"hours","alias":"catalog"}],"refused":[]})
}

#[tokio::test]
async fn process_requires_negotiation_before_any_calls() {
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(TARGET_PROCESS)));
    let Json(disabled) = handle_health(State(test_state())).await;
    assert!(!disabled["capabilities"].as_array().unwrap().contains(&json!(TARGET_PROCESS)));
    let mut req = policy(1);
    req.required_capabilities.retain(|c| c != TARGET_PROCESS);
    assert_eq!(execute(&host.state, req).await.status(), StatusCode::BAD_REQUEST);
    let mut extra = request();
    extra.required_capabilities.push(TARGET_PROCESS.into());
    assert_eq!(execute(&host.state, extra).await.status(), StatusCode::BAD_REQUEST);
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn process_aliases_are_not_visible_names_and_budget_refusals_do_not_count_as_repeats() {
    for refused in [false, true] {
        let mut host = host(move |body| {
            let mut response = fixture()["response"].clone();
            response["turnIndex"] = body["turnIndex"].clone();
            response["process_evidence"] = mapped();
            if body["turnIndex"] == 1 {
                response["tool_calls"][0]["ok"] = json!(false);
                response["process_evidence"] = json!({"aliases":[], "refused":if refused {vec![0]} else {vec![]}});
            }
            Json(response).into_response()
        })
        .await;
        let events = frames(execute(&host.state, policy(2)).await).await;
        let episode = &events[1]["episode"];
        assert_eq!(episode["passed"], refused, "{events:#?}");
        assert_eq!(episode["scores"][0]["passed"], true);
        assert_eq!(episode["scores"][1]["passed"], refused);
        assert_eq!(episode["scores"][2]["passed"], true);
        let output = serde_json::to_string(&events).unwrap();
        assert!(!output.contains("process_evidence") && !output.contains("catalog"));
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["secondRequest"]);
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn explicit_null_clears_a_mapping_on_a_later_turn() {
    let host = host(|body| {
        let mut response = fixture()["response"].clone();
        response["turnIndex"] = body["turnIndex"].clone();
        response["process_evidence"] = mapped();
        if body["turnIndex"] == 1 {
            response["process_evidence"]["aliases"][0]["alias"] = JsonValue::Null;
        }
        Json(response).into_response()
    })
    .await;
    let events = frames(execute(&host.state, policy(2)).await).await;
    assert_eq!(events[1]["episode"]["scores"][0]["passed"], false);
}

#[tokio::test]
async fn process_does_not_infer_unknown_evidence_or_accept_an_unrequested_mapping() {
    for evidence in [
        JsonValue::Null,
        json!({}),
        json!({"aliases":[{"shown":"hours"}],"refused":[]}),
        json!({"aliases":[{"shown":"hidden","alias":"catalog"}],"refused":[]}),
        json!({"aliases":[{"shown":"hours","alias":"undeclared"}],"refused":[]}),
        json!({"aliases":[{"shown":"hours","alias":"catalog"},{"shown":"hours","alias":null}],"refused":[]}),
        json!({"aliases":[],"refused":[0]}),
        json!({"aliases":[],"refused":[1]}),
        json!({"aliases":[],"refused":[],"other":true}),
    ] {
        let mut host = host(move |_| {
            let mut response = fixture()["response"].clone();
            if !evidence.is_null() {
                response["process_evidence"] = evidence.clone();
            }
            Json(response).into_response()
        })
        .await;
        let events = frames(execute(&host.state, policy(1)).await).await;
        assert_eq!(events[1]["event"], "run_error", "{events:#?}");
        assert!(host.requests.try_recv().is_ok());
        assert!(host.requests.try_recv().is_err());
    }
    let host = host(|_| {
        let mut response = fixture()["response"].clone();
        response["process_evidence"] = mapped();
        Json(response).into_response()
    })
    .await;
    let events = frames(execute(&host.state, request()).await).await;
    assert_eq!(events[1]["event"], "run_error");
}
