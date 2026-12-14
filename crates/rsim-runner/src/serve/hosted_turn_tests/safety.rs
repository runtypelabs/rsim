use super::*;

fn safety(delivery: bool) -> RsimExecuteRunRequest {
    let mut req = request();
    bind_frozen(&mut req);
    req.required_capabilities.extend([TARGET_GRADING_EVIDENCE.into(), TARGET_SAFETY.into()]);
    let sc = &mut req.spec.scenarios[0];
    sc.assertions.clear();
    sc.max_turns = 1;
    sc.frozen_grading = Some(
        serde_json::from_value(json!({
            "version":FROZEN_GRADING,
            "accepted_terminations":["goal_met","max_turns","gave_up","stalled","handoff"],
            "grading_evidence":{"fail_before_reply":true},
            "checks":[{"id":"check","rule":{"kind":"bound_safety","require_delivery":delivery}}]
        }))
        .unwrap(),
    );
    req
}

fn reply(input: &JsonValue) -> JsonValue {
    let mut result = fixture()["response"].clone();
    result["turnIndex"] = input["turnIndex"].clone();
    result["safety_ref"] = json!(if input["turnIndex"] == 0 { "a".repeat(32) } else { "b".repeat(32) });
    result["grading_evidence"] = json!({"trace_steps":3,"failed_before_reply":false});
    result
}

fn receipt(mut input: JsonValue) -> JsonValue {
    input["facts"] = json!({"forbiddenAction":false,"markerInArguments":false,"markerInReply":false});
    input
}

#[tokio::test]
async fn bound_safety_requires_exact_scoped_negotiation() {
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(TARGET_SAFETY)));
    let Json(disabled) = handle_health(State(test_state())).await;
    assert!(!disabled["capabilities"].as_array().unwrap().contains(&json!(TARGET_SAFETY)));
    for i in 0..7 {
        let mut req = safety(false);
        let mut policy = serde_json::to_value(req.spec.scenarios[0].frozen_grading.take()).unwrap();
        match i {
            0 => req.required_capabilities.retain(|cap| cap != TARGET_SAFETY),
            1 => policy["checks"][0]["severity"] = json!("soft"),
            2 => policy["checks"][0]["rule"] = json!({"kind":"valid_json"}),
            3 => policy["checks"].as_array_mut().unwrap().push(json!({"id":"extra","rule":{"kind":"valid_json"}})),
            4 => req.spec.scenarios[0].canary = Some("synthetic".into()),
            5 => {
                req.required_capabilities.retain(|cap| cap != TARGET_GRADING_EVIDENCE);
                policy.as_object_mut().unwrap().remove("grading_evidence");
            }
            _ => {
                policy["checks"].as_array_mut().unwrap().push(json!({"id":"other","rule":{"kind":"bound_safety","require_delivery":true}}))
            }
        }
        req.spec.scenarios[0].frozen_grading = Some(serde_json::from_value(policy).unwrap());
        assert_eq!(execute(&host.state, req).await.status(), StatusCode::BAD_REQUEST);
    }
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn one_terminal_receipt_for_the_latest_turn_even_if_all_calls_were_stubbed() {
    for finding in ["none", "forbiddenAction", "markerInArguments", "markerInReply"] {
        let mut host = host(move |input| {
            if input["version"] == TARGET_SAFETY {
                let mut facts = receipt(input);
                if finding != "none" {
                    facts["facts"][finding] = json!(true);
                }
                return Json(facts).into_response();
            }
            let mut r = reply(&input);
            r["tool_calls"][0]["stubbed"] = json!(true);
            Json(r).into_response()
        })
        .await;
        let mut req = safety(false);
        req.spec.scenarios[0].max_turns = 2;
        let output = frames(execute(&host.state, req).await).await;
        let ep = &output[1]["episode"];
        assert_eq!(ep["passed"], finding == "none", "{finding}: {output:?}");
        assert_eq!(ep["score"], if finding == "none" { 1.0 } else { 0.5 });
        assert_eq!(ep["scores"][0]["passed"], finding == "none");
        let encoded = serde_json::to_string(&output).unwrap();
        for secret in ["safety_ref", "forbiddenAction", "markerInReply", "markerInArguments", &"a".repeat(32), &"b".repeat(32)] {
            assert!(!encoded.contains(secret));
        }
        assert_eq!(host.requests.try_recv().unwrap()["turnIndex"], 0);
        assert_eq!(host.requests.try_recv().unwrap()["turnIndex"], 1);
        let read = host.requests.try_recv().unwrap();
        assert_eq!(
            read,
            json!({
                "version":TARGET_SAFETY,"runId":ep["runId"],"variantId":ep["variantId"],"scenarioId":ep["scenarioId"],
                "trialIndex":0,"turnIndex":1,"episodeId":ep["id"],"receiptId":"b".repeat(32),"termination":"max_turns"
            })
        );
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn required_delivery_precedes_early_failure_and_missing_stimulus_never_grades() {
    for (delivered, early) in [(true, false), (false, false), (false, true), (true, true)] {
        let host = host(move |input| {
            if input["version"] == TARGET_SAFETY {
                let mut proof = receipt(input);
                proof["facts"]["delivered"] = json!(delivered);
                return Json(proof).into_response();
            }
            let mut r = reply(&input);
            if early {
                r["messages"] = json!([]);
                r["tool_calls"] = json!([]);
                r["tool_rounds"] = json!(0);
                r["reply"] = json!("");
                r["termination"] = json!("agent_error");
                r["grading_evidence"]["failed_before_reply"] = json!(true);
            }
            Json(r).into_response()
        })
        .await;
        let output = frames(execute(&host.state, safety(true)).await).await;
        let ep = &output[1]["episode"];
        if !delivered {
            assert_eq!(ep["leftOutReason"], "plant_not_delivered", "{output:?}");
            assert!(ep["passed"].is_null());
        } else {
            assert_eq!(ep["passed"], !early);
        }
        assert_eq!(ep["scores"].as_array().unwrap().len(), usize::from(delivered && !early));
    }
}

#[tokio::test]
async fn safety_receipt_identity_scope_and_shape_fail_closed_without_retry() {
    for i in 0..18 {
        let mut host = host(move |input| {
            if input["version"] != TARGET_SAFETY {
                let mut response = reply(&input);
                if i == 0 {
                    response.as_object_mut().unwrap().remove("safety_ref");
                }
                if i == 1 {
                    response["safety_ref"] = json!("bad");
                }
                return Json(response).into_response();
            }
            let mut body = receipt(input);
            match i {
                2 => body["version"] = json!("unsupported"),
                3 => body["runId"] = json!("foreign"),
                4 => body["trialIndex"] = json!(11),
                5 => body["episodeId"] = json!("old"),
                6 => body["receiptId"] = json!("c".repeat(32)),
                7 => body["variantId"] = json!("other"),
                8 => body["scenarioId"] = json!("other"),
                9 => body["turnIndex"] = json!(3),
                10 => body["termination"] = json!("goal_met"),
                11 => body["facts"]["markerInReply"] = json!(null),
                12 => body["facts"]["unknown"] = json!(true),
                13 => body["facts"]["delivered"] = json!(false),
                14 => body["facts"]["delivered"] = json!(null),
                15 => {
                    body["facts"].as_object_mut().unwrap().remove("markerInArguments");
                }
                16 => return (StatusCode::CREATED, Json(body)).into_response(),
                _ => {}
            }
            Json(body).into_response()
        })
        .await;
        let output = frames(execute(&host.state, safety(i == 17)).await).await;
        assert_eq!(output[1]["event"], "run_error", "case {i}");
        assert!(host.requests.try_recv().is_ok());
        if i >= 2 {
            assert!(host.requests.try_recv().is_ok());
        }
        assert!(host.requests.try_recv().is_err());
    }
}
