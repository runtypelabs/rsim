use super::*;

fn observed(rules: &JsonValue, turns: usize) -> RsimExecuteRunRequest {
    let mut req = request();
    bind_frozen(&mut req);
    req.required_capabilities.push(TARGET_OBSERVATIONS.into());
    let scenario = &mut req.spec.scenarios[0];
    scenario.max_turns = turns;
    scenario.assertions.clear();
    let checks = rules.as_array().unwrap().iter().enumerate().map(|(i, rule)| json!({"id":i.to_string(),"rule":rule})).collect::<Vec<_>>();
    scenario.frozen_grading = Some(
        serde_json::from_value(json!({
            "version": FROZEN_GRADING, "observations":"v1", "accepted_terminations":["max_turns", "replay_completed"], "checks":checks
        }))
        .unwrap(),
    );
    req
}

fn response(index: usize, reply: &str, observations: JsonValue) -> JsonValue {
    let mut result = fixture()["response"].clone();
    result["turnIndex"] = json!(index);
    result["reply"] = json!(reply);
    result["messages"] = json!([{"role":"assistant", "content":reply}]);
    result["tool_calls"] = json!([]);
    result["tool_rounds"] = json!(0);
    result["observations"] = observations;
    result
}

#[tokio::test]
async fn observations_require_an_explicit_capability_and_a_bounded_check_before_dispatch() {
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(TARGET_OBSERVATIONS)));
    let Json(disabled) = handle_health(State(test_state())).await;
    assert!(!disabled["capabilities"].as_array().unwrap().contains(&json!(TARGET_OBSERVATIONS)));
    let mut missing = observed(&json!([{"kind":"completed"}]), 1);
    missing.required_capabilities.retain(|v| v != TARGET_OBSERVATIONS);
    let mut extra = request();
    extra.required_capabilities.push(TARGET_OBSERVATIONS.into());
    let mut profile = observed(&json!([{"kind":"no_error"}]), 1);
    let mut policy = serde_json::to_value(profile.spec.scenarios[0].frozen_grading.take()).unwrap();
    policy.as_object_mut().unwrap().remove("observations");
    profile.spec.scenarios[0].frozen_grading = Some(serde_json::from_value(policy).unwrap());
    profile.required_capabilities.retain(|v| v != TARGET_OBSERVATIONS);
    for req in [
        missing,
        extra,
        profile,
        observed(&json!([]), 1),
        observed(&json!([{"kind":"latency","max_ms":0}]), 1),
        observed(&json!([{"kind":"trace_cost","max_usd":"0"}]), 1),
        observed(&json!([{"kind":"step_order","slots":[]}]), 1),
        observed(&json!([{"kind":"step_order","slots":[1]}]), 1),
        observed(&json!([{"kind":"step_order","slots":[0,1024]}]), 1),
        observed(&json!([{"kind":"step_order","slots":vec![0;4097]}]), 1),
    ] {
        assert_eq!(execute(&host.state, req).await.status(), StatusCode::BAD_REQUEST);
    }
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn grades_only_selected_facts_preserving_turn_order_and_raw_messages() {
    let host = host(|input| {
        let i = usize::try_from(input["turnIndex"].as_u64().unwrap()).unwrap();
        let reply = if i == 0 { "\u{feff} 😀\u{a0}" } else { " \t" };
        Json(response(
            i,
            reply,
            json!({
                "reply_from_end":i+1,"completed":i==1,"errored":false,
                "latency_ms":if i==0 {"0.75"} else {"1.25"},
                "trace_cost":{"usd":if i==0 {"0.1"} else {"0.2"}},
                "step_hits":if i==0 {json!([[0,1,2]])} else {json!([[1],[0]])}
            }),
        ))
        .into_response()
    })
    .await;
    let req = observed(
        &json!([
            {"kind":"reply_length","minimum":2,"maximum":2},
            {"kind":"completed"},
            {"kind":"no_error"},
            {"kind":"latency","max_ms":2},
            {"kind":"latency","max_ms":1},
            {"kind":"trace_cost","max_usd":"0.3"},
            {"kind":"trace_cost","max_usd":"0.30000000000000004"},
            {"kind":"step_order","slots":[2,1,0]},
            {"kind":"step_order","slots":[1,2]},
            {"kind":"step_order","slots":[1,1]},
            {"kind":"step_order","slots":[1,1,1]},
        ]),
        2,
    );
    let output = frames(execute(&host.state, req).await).await;
    let ep = &output[1]["episode"];
    let results = ep["scores"].as_array().unwrap().iter().map(|v| v["passed"].as_bool().unwrap()).collect::<Vec<_>>();
    assert_eq!(results, [true, true, true, true, false, false, true, true, false, true, false]);
    assert_eq!(ep["messages"][1]["content"], "\u{feff} 😀\u{a0}");
    assert_eq!(ep["messages"][3]["content"], " \t");
    let raw = serde_json::to_string(&output).unwrap();
    for field in ["observations", "reply_from_end", "step_hits", "trace_cost", "latency_ms"] {
        assert!(!raw.contains(&format!("\"{field}\":")), "{field} escaped grading");
    }
}

#[tokio::test]
async fn completed_trace_and_error_status_are_distinct_and_unmeasured_cost_is_not_free() {
    for (cost, expected) in [(JsonValue::Null, false), (json!("0"), true)] {
        let host = host(move |_| {
            Json(response(
                0,
                "ok",
                json!({
                    "completed":false,"errored":false,"trace_cost":{"usd":cost}
                }),
            ))
            .into_response()
        })
        .await;
        let req = observed(&json!([{"kind":"completed"},{"kind":"no_error"},{"kind":"trace_cost","max_usd":"1e-7"}]), 1);
        let output = frames(execute(&host.state, req).await).await;
        let rows = output[1]["episode"]["scores"].as_array().unwrap();
        assert_eq!(rows[0]["passed"], false);
        assert_eq!(rows[1]["passed"], true);
        assert_eq!(rows[2]["passed"], expected);
    }
}

#[tokio::test]
async fn blank_actions_stop_selection_but_blank_text_does_not() {
    for (ordinal, required) in [(0, 0), (2, 3)] {
        let host = host(move |input| {
            let first = input["turnIndex"] == 0;
            let reply = if first { "\u{85}a\u{85}" } else { "\n" };
            Json(response(usize::from(!first), reply, json!({"reply_from_end":if first {1} else {ordinal}}))).into_response()
        })
        .await;
        let req = observed(&json!([{"kind":"reply_length","minimum":required,"maximum":required}]), 2);
        let output = frames(execute(&host.state, req).await).await;
        assert_eq!(output[1]["episode"]["scores"][0]["passed"], true);
    }
}

#[tokio::test]
async fn invalid_or_out_of_scope_observations_abort_without_retry() {
    for patch in [
        json!(null),
        json!({}),
        json!({"completed":null}),
        json!({"completed":"yes"}),
        json!({"reply_from_end":0}),
        json!({"reply_from_end":2}),
        json!({"reply_from_end":null}),
        json!({"latency_ms":"-1"}),
        json!({"latency_ms":"NaN"}),
        json!({"latency_ms":"1e500"}),
        json!({"step_hits":[[0,0]]}),
        json!({"step_hits":[[1]]}),
        json!({"step_hits":[[]]}),
        json!({"trace_cost":{"usd":"0"}}),
        json!({"name":"unexpected"}),
    ] {
        let mut reply = response(0, "ok", json!({"completed":true,"reply_from_end":1,"latency_ms":"1","step_hits":[[0]]}));
        if let Some(map) = patch.as_object().filter(|m| !m.is_empty()) {
            reply["observations"].as_object_mut().unwrap().extend(map.clone());
        } else if patch.is_null() {
            reply["observations"] = JsonValue::Null;
        } else {
            reply.as_object_mut().unwrap().remove("observations");
        }
        let mut host = host(move |_| Json(reply.clone()).into_response()).await;
        let req = observed(
            &json!([{"kind":"completed"},{"kind":"valid_json"},{"kind":"latency","max_ms":3},{"kind":"step_order","slots":[0]}]),
            1,
        );
        let output = frames(execute(&host.state, req).await).await;
        assert_eq!(output[1]["event"], "run_error", "invalid {patch}");
        assert!(host.requests.try_recv().is_ok());
        assert!(host.requests.try_recv().is_err());
    }
}
