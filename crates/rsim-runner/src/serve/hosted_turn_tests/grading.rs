use super::*;

fn request_with_evidence(early: bool, checks: &JsonValue) -> RsimExecuteRunRequest {
    let mut req = request();
    bind_frozen(&mut req);
    req.required_capabilities.push(TARGET_GRADING_EVIDENCE.into());
    let scenario = &mut req.spec.scenarios[0];
    scenario.assertions.clear();
    scenario.max_turns = 1;
    scenario.frozen_grading = Some(
        serde_json::from_value(json!({
            "version":FROZEN_GRADING,
            "accepted_terminations":["max_turns","replay_completed"],
            "grading_evidence":{"fail_before_reply":early},
            "checks":checks
        }))
        .unwrap(),
    );
    req
}

fn policy() -> RsimExecuteRunRequest {
    request_with_evidence(true, &json!([{"id":"answer","rule":{"kind":"contains","value":"opens"}}]))
}

fn profiled(rule: &JsonValue) -> RsimExecuteRunRequest {
    let mut req = request();
    bind_frozen(&mut req);
    req.required_capabilities.push(TEXT_CAPABILITY.into());
    let scenario = &mut req.spec.scenarios[0];
    scenario.assertions.clear();
    scenario.max_turns = 1;
    scenario.frozen_grading = Some(
        serde_json::from_value(json!({
            "version":FROZEN_GRADING,
            "text_profile":"utf16",
            "accepted_terminations":["max_turns"],
            "checks":[{"id":"answer","rule":rule}]
        }))
        .unwrap(),
    );
    req
}

#[tokio::test]
async fn text_profiles_must_be_explicit_and_compatible_before_target_work() {
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(TEXT_CAPABILITY)));
    let Json(disabled) = handle_health(State(test_state())).await;
    assert!(!disabled["capabilities"].as_array().unwrap().contains(&json!(TEXT_CAPABILITY)));
    let mut unbound = profiled(&json!({"kind":"valid_json"}));
    unbound.required_capabilities.retain(|name| name != "bound-stream/v1");
    unbound.expected_engine_version = None;
    unbound.attempt_id = None;
    assert_eq!(execute(&host.state, unbound).await.status(), StatusCode::BAD_REQUEST);
    let mut missing = profiled(&json!({"kind":"valid_json"}));
    missing.required_capabilities.retain(|name| name != TEXT_CAPABILITY);
    let mut extra = policy();
    extra.required_capabilities.push(TEXT_CAPABILITY.into());
    for req in [
        missing,
        extra,
        profiled(&json!({"kind":"contains","value":"hello"})),
        profiled(&json!({"kind":"regex","pattern":"("})),
        profiled(&json!({"kind":"regex","pattern":"x","flags":"i"})),
        profiled(&json!({"kind":"regex","pattern":"x".repeat(8193)})),
    ] {
        assert_eq!(execute(&host.state, req).await.status(), StatusCode::BAD_REQUEST);
    }
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn profiled_patterns_refuse_inline_mode_changes_before_work() {
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    for pattern in
        ["(?i)foo", "(?m)^y$", "(?s:.)", "(?:a(?-m:^b))", "(?x)abc", r"\\(?i)foo", "[a-z&&[a-c]](?u:foo)", "[]](?i)foo", "[-](?m)x"]
    {
        let req = profiled(&json!({"kind":"regex","pattern":pattern}));
        assert_eq!(execute(&host.state, req).await.status(), StatusCode::BAD_REQUEST, "{pattern}");
    }
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn match_units_and_json_syntax_only_under_the_selected_profile() {
    for (text, rule, expected) in [
        ("😀", json!({"kind":"regex","pattern":"^.$"}), false),
        ("(?i)", json!({"kind":"regex","pattern":r"^\(\?i\)$"}), true),
        ("(", json!({"kind":"regex","pattern":"^(?:[(?i)])$"}), true),
        ("]", json!({"kind":"regex","pattern":"^[](?i)]$"}), true),
        ("x", json!({"kind":"regex","pattern":"^[^](?i)]$"}), true),
        ("😀", json!({"kind":"regex","pattern":"^..$"}), true),
        ("😀", json!({"kind":"regex","pattern":r"^\x{1003d}\x{10600}$"}), true),
        ("x\u{2029}y", json!({"kind":"regex","pattern":"^y$","flags":"m"}), true),
        ("x\ry", json!({"kind":"regex","pattern":"^y$","flags":"m"}), true),
        ("1e500", json!({"kind":"valid_json"}), true),
        ("\u{a0}{}", json!({"kind":"valid_json"}), false),
    ] {
        let host = host(move |_| {
            let mut reply = fixture()["response"].clone();
            reply["reply"] = json!(text);
            reply["messages"] = json!([{"role":"assistant","content":text}]);
            reply["tool_calls"] = json!([]);
            reply["tool_rounds"] = json!(0);
            Json(reply).into_response()
        })
        .await;
        let events = frames(execute(&host.state, profiled(&rule)).await).await;
        let episode = &events[1]["episode"];
        assert_eq!(episode["passed"], expected);
        assert_eq!(episode["scores"][0]["passed"], expected);
        assert_eq!(episode["messages"][1]["content"], text);
    }
}

fn evidence(count: usize, failed: bool) -> JsonValue {
    json!({"trace_steps":count,"failed_before_reply":failed})
}

fn failed_reply() -> JsonValue {
    let mut reply = fixture()["response"].clone();
    reply["reply"] = json!("");
    reply["messages"] = json!([]);
    reply["tool_rounds"] = json!(0);
    reply["tool_calls"] = json!([]);
    reply["termination"] = json!("agent_error");
    reply["grading_evidence"] = evidence(3, true);
    reply
}

#[tokio::test]
async fn grading_evidence_requires_an_advertised_and_requested_bound_capability() {
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(TARGET_GRADING_EVIDENCE)));
    let Json(disabled) = handle_health(State(test_state())).await;
    assert!(!disabled["capabilities"].as_array().unwrap().contains(&json!(TARGET_GRADING_EVIDENCE)));
    let mut missing = policy();
    missing.required_capabilities.retain(|cap| cap != TARGET_GRADING_EVIDENCE);
    assert_eq!(execute(&host.state, missing).await.status(), StatusCode::BAD_REQUEST);
    let mut extra = request();
    extra.required_capabilities.push(TARGET_GRADING_EVIDENCE.into());
    assert_eq!(execute(&host.state, extra).await.status(), StatusCode::BAD_REQUEST);
    assert!(host.requests.try_recv().is_err());
}

fn private_trace_request(checks: &JsonValue) -> RsimExecuteRunRequest {
    let mut req = request_with_evidence(true, checks);
    let mut value = serde_json::to_value(&req.spec.scenarios[0].frozen_grading).unwrap();
    value["grading_evidence"]["private_tool_trace"] = json!(true);
    req.spec.scenarios[0].frozen_grading = Some(serde_json::from_value(value).unwrap());
    req.required_capabilities.push("target-turns/private-trace-v1".into());
    req
}

fn private_trace() -> RsimExecuteRunRequest {
    private_trace_request(&json!([{"id":"answer","rule":{"kind":"contains","value":"opens"}}]))
}

fn private_reply() -> JsonValue {
    let mut reply = failed_reply();
    reply["reply"] = json!("It opens at 9.");
    reply["messages"] = json!([{"role":"assistant","content":"It opens at 9."}]);
    reply["termination"] = JsonValue::Null;
    reply["grading_evidence"] = json!({"trace_steps":0,"trace_tool_calls":4,"failed_before_reply":false});
    reply
}

#[tokio::test]
async fn private_trace_is_not_tool_activity_and_requires_a_matching_bound_request() {
    let cap = "target-turns/private-trace-v1";
    assert!(!capabilities(&test_state()).contains(&cap));
    let mut server = host(|_| Json(private_reply()).into_response()).await;
    assert!(capabilities(&server.state).contains(&cap));
    let mut missing = private_trace();
    missing.required_capabilities.retain(|c| c != cap);
    let mut extra = policy();
    extra.required_capabilities.push(cap.into());
    for invalid in [missing, extra, private_trace_request(&json!([{"id":"count","rule":{"kind":"calls","minimum":0}}]))] {
        assert_eq!(execute(&server.state, invalid).await.status(), StatusCode::BAD_REQUEST);
    }
    assert!(server.requests.try_recv().is_err());
    let events = frames(execute(&server.state, private_trace()).await).await;
    let ep = &events[1]["episode"];
    assert_eq!(ep["passed"], true, "{events:?}");
    assert_eq!(ep["toolCalls"], json!([]));
    assert_eq!(ep["metrics"]["toolCalls"], 0);
    assert!(!serde_json::to_string(&events).unwrap().contains("trace_tool_calls"));
}

#[tokio::test]
async fn private_trace_preserves_bound_reply_selection_and_refuses_extra_observations() {
    for extra in [false, true] {
        let mut req = private_trace();
        req.required_capabilities.push(TARGET_OBSERVATIONS.into());
        let mut value = serde_json::to_value(&req.spec.scenarios[0].frozen_grading).unwrap();
        value["observations"] = json!("v1");
        req.spec.scenarios[0].frozen_grading = Some(serde_json::from_value(value).unwrap());
        let server = host(move |_| {
            let mut reply = private_reply();
            reply["observations"] = json!({"reply_from_end":1});
            if extra {
                reply["observations"]["trace_cost"] = json!({"usd":1.0});
            }
            Json(reply).into_response()
        })
        .await;
        let events = frames(execute(&server.state, req).await).await;
        if extra {
            assert_eq!(events[1]["event"], "run_error");
        } else {
            assert_eq!(events[1]["episode"]["passed"], true);
        }
    }
}

#[tokio::test]
async fn private_trace_cannot_hide_execution_or_invent_evidence() {
    for index in 0..8 {
        let mut reply = private_reply();
        let mut req = private_trace();
        match index {
            0 => {
                reply["grading_evidence"].as_object_mut().unwrap().remove("trace_tool_calls");
            }
            1 => reply["grading_evidence"]["trace_tool_calls"] = json!(1_000_001),
            2 => reply["grading_evidence"]["trace_tool_calls"] = JsonValue::Null,
            3 => reply["tool_calls"] = fixture()["response"]["tool_calls"].clone(),
            4 => reply["tool_rounds"] = json!(1),
            5 => reply["messages"] = fixture()["response"]["messages"].clone(),
            6 => {
                reply = failed_reply();
                reply["grading_evidence"]["trace_tool_calls"] = json!(1);
            }
            _ => req = policy(),
        }
        let mut server = host(move |_| Json(reply.clone()).into_response()).await;
        let events = frames(execute(&server.state, req).await).await;
        assert_eq!(events[1]["event"], "run_error", "case {index}: {events:?}");
        assert!(server.requests.try_recv().is_ok());
        assert!(server.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn confirmed_failure_before_reply_fails_without_scheduling_any_checks_or_state_reads() {
    let mut host = host(|_| Json(failed_reply()).into_response()).await;
    let mut req = request_with_evidence(true, &json!([{"id":"saved","rule":{"kind":"state","ids":["state:0:0"]}}]));
    req.required_capabilities.push(TARGET_STATE.into());
    let events = frames(execute(&host.state, req).await).await;
    let ep = &events[1]["episode"];
    assert_eq!(ep["termination"], "agent_error", "{events:#?}");
    assert_eq!(ep["status"], "failed");
    assert_eq!(ep["passed"], false);
    assert_eq!(ep["score"], 0.0);
    assert_eq!(ep["scores"], json!([]));
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert!(host.requests.try_recv().is_err());
    let output = serde_json::to_string(&events).unwrap();
    assert!(!output.contains("grading_evidence") && !output.contains("trace_steps") && !output.contains("failed_before_reply"));
}

#[tokio::test]
async fn an_empty_but_present_reply_still_runs_checks() {
    let host = host(|_| {
        let mut reply = failed_reply();
        reply["messages"] = json!([{"role":"assistant","content":""}]);
        reply["grading_evidence"] = evidence(1, false);
        Json(reply).into_response()
    })
    .await;
    let events = frames(execute(&host.state, policy()).await).await;
    assert_eq!(events[1]["episode"]["scores"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn malformed_or_inconsistent_grading_evidence_never_downgrades_to_ordinary_grading() {
    for i in 0..10 {
        let mut req = policy();
        let mut reply = failed_reply();
        match i {
            0 => {
                reply.as_object_mut().unwrap().remove("grading_evidence");
            }
            1 => reply["grading_evidence"] = json!({"trace_steps":0}),
            2 => reply["grading_evidence"] = evidence(1_000_001, true),
            3 => reply["grading_evidence"]["text"] = json!("extra"),
            4 => reply["messages"] = json!([{"role":"assistant","content":""}]),
            5 => reply["termination"] = JsonValue::Null,
            6 => reply["termination"] = json!("credentials_missing"),
            7 => reply["tool_calls"] = fixture()["response"]["tool_calls"].clone(),
            8 => req = request_with_evidence(false, &json!([{"id":"answer","rule":{"kind":"valid_json"}}])),
            _ => req = request(),
        }
        let mut host = host(move |_| Json(reply.clone()).into_response()).await;
        let events = frames(execute(&host.state, req).await).await;
        assert_eq!(events[1]["event"], "run_error", "case {i}: {events:#?}");
        assert!(host.requests.try_recv().is_ok());
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn replay_reply_commitments_are_scoped_and_checked_before_dispatch() {
    for case in [
        "same",
        "different",
        "old_runner",
        "missing",
        "other_scope",
        "invalid",
        "plain",
        "mixed",
        "captured",
        "tool_output",
        "opening",
        "partial_tools",
    ] {
        let mut req = policy();
        req.required_capabilities.push(TARGET_REPLAY_TOOLS.into());
        if case != "old_runner" {
            req.required_capabilities.push(TARGET_REPLAY_REPLY.into());
        }
        let sc = &mut req.spec.scenarios[0];
        sc.follow_ups.clear();
        let mut policy = serde_json::to_value(&sc.frozen_grading).unwrap();
        policy["replay_tools"] = json!("v1");
        sc.frozen_grading = Some(serde_json::from_value(policy).unwrap());
        let mut seed = json!({
            "id":"demo","mode":"replay","recordedOutcome":{"finalOutput":"","toolNames":["read_schedule"],
            "replyCommitment":{"scope":"8e4ddd52a35cb3bcb9e3fcfb97e929941a1133a8cea759ae0e0133cfea1c5fe6",
            "digest":"3fb0fad2909afbfad9e50e5529c2f755a384489bfcc68866926aa8416fbf767b"}}
        });
        let outcome = &mut seed["recordedOutcome"];
        match case {
            "different" => outcome["replyCommitment"]["digest"] = json!("b".repeat(64)),
            "missing" => outcome["replyCommitment"] = json!(null),
            "other_scope" => outcome["replyCommitment"]["scope"] = json!("a".repeat(64)),
            "invalid" => outcome["replyCommitment"]["digest"] = json!("not a digest"),
            "plain" => outcome["finalOutput"] = json!("plaintext"),
            "tool_output" => seed["recordedToolCalls"] = json!([{"callIndex":0,"toolName":"hours","output":"example"}]),
            "opening" => seed["openingMessages"] = json!([{"role":"user","content":"Hours?","toolResults":["example"]}]),
            "captured" => seed["recordedModelCalls"] = json!([{"protocol":"chat","response":{"content":"example"}}]),
            "mixed" => seed["recordedFollowUpTurns"] = json!([{"recordedAssistantReply":"example","nextUserMessage":"And tomorrow?"}]),
            _ => {}
        }
        sc.trace_seed = Some(serde_json::from_value(seed).unwrap());
        if case == "partial_tools" {
            let mut other = sc.clone();
            other.id.push_str("_other");
            let mut grading = serde_json::to_value(&other.frozen_grading).unwrap();
            grading.as_object_mut().unwrap().remove("replay_tools");
            other.frozen_grading = Some(serde_json::from_value(grading).unwrap());
            req.spec.scenarios.push(other);
            assert!(crate::hosted_turn::validate_replay_replies(&req).is_err());
            continue;
        }
        let mut host = host(|_| {
            let mut reply = fixture()["response"].clone();
            reply["grading_evidence"] = evidence(0, false);
            reply["replay_tools"] = json!([{"name":"read_schedule","args_matched":true}]);
            Json(reply).into_response()
        })
        .await;
        let response = execute(&host.state, req).await;
        if matches!(case, "same" | "different") {
            let events = frames(response).await;
            assert_eq!(events[1]["episode"]["replayComparison"]["sameText"], case == "same", "{case}");
        } else {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{case}");
            assert!(host.requests.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn replay_tools_are_negotiated_separately_and_never_change_visible_names() {
    let cap = "target-turns/replay-tools-v1";
    for case in ["valid", "not_requested", "not_configured", "missing", "unrelated", "invalid", "forged_args", "extra"] {
        let mut req = policy();
        let scenario = &mut req.spec.scenarios[0];
        scenario.follow_ups.clear();
        if case != "unrelated" {
            scenario.trace_seed = Some(
                serde_json::from_value(json!({
                    "id":"demo","mode":"replay","recordedOutcome":{"finalOutput":"opens","toolNames":["read_schedule"]}
                }))
                .unwrap(),
            );
        }
        if case != "not_requested" {
            req.required_capabilities.push(cap.into());
        }
        if case != "not_configured" {
            let mut policy = serde_json::to_value(&scenario.frozen_grading).unwrap();
            policy["replay_tools"] = json!("v1");
            scenario.frozen_grading = Some(serde_json::from_value(policy).unwrap());
        }
        let mut host = host(move |_| {
            let mut reply = fixture()["response"].clone();
            reply["grading_evidence"] = evidence(0, false);
            if case != "missing" {
                reply["replay_tools"] = json!([{"name":"read_schedule","args_matched":true}]);
                if case == "invalid" {
                    reply["replay_tools"][0]["name"] = json!("");
                }
                if case == "forged_args" {
                    reply["replay_tools"][0]["args_matched"] = json!(false);
                }
                if case == "extra" {
                    reply["replay_tools"][0]["args"] = json!({});
                }
            }
            Json(reply).into_response()
        })
        .await;
        let response = execute(&host.state, req).await;
        if matches!(case, "not_requested" | "not_configured" | "unrelated") {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{case}");
            assert!(host.requests.try_recv().is_err());
            continue;
        }
        let events = frames(response).await;
        if case == "valid" {
            assert_eq!(events[1]["episode"]["toolCalls"][0]["tool"], "hours", "{events:#?}");
            assert_eq!(events[1]["episode"]["replayComparison"]["toolSequenceMatch"], true);
            assert!(!serde_json::to_string(&events[1]["episode"]["toolCalls"]).unwrap().contains("read_schedule"));
        } else {
            assert_eq!(events[1]["event"], "run_error", "{case}");
        }
    }
}

#[tokio::test]
async fn only_completed_bound_replays_with_an_answer_can_grade_explicit_tool_level_misses() {
    for i in 0..7 {
        let mut req = request_with_evidence(
            true,
            &json!([
                {"id":"both","rule":{"kind":"must_call","tools":["hours","directory"]}},
                {"id":"once","rule":{"kind":"no_repeat","tool":"hours"}}
            ]),
        );
        req.required_capabilities.push(TARGET_PROCESS.into());
        let scenario = &mut req.spec.scenarios[0];
        scenario.follow_ups.clear();
        scenario.trace_seed = Some(
            serde_json::from_value(json!({
                "id":"demo","mode":"replay","onMiss":if i==1 {"fail_episode"} else {"tool_error"}, "truncated":i==2
            }))
            .unwrap(),
        );
        let host = host(move |_| {
            let mut reply = fixture()["response"].clone();
            reply["grading_evidence"] = evidence(0, false);
            reply["process_evidence"] = json!({"aliases":[],"refused":[]});
            reply["tool_calls"].as_array_mut().unwrap().push(json!({
                "tool":"directory","args":{},"ok":false,"output":null,"exec_us":12,
                "error":if i==3 {"tool_error"} else {"recording_miss"},"replay_source":"miss"
            }));
            match i {
                4 => reply["tool_calls"][0]["replay_source"] = json!("static"),
                5 => reply["termination"] = json!("recording_miss"),
                6 => {
                    for call in reply["tool_calls"].as_array_mut().unwrap() {
                        call["stubbed"] = json!(true);
                    }
                }
                _ => {}
            }
            Json(reply).into_response()
        })
        .await;
        let response = execute(&host.state, req).await;
        if i == 2 {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            continue;
        }
        let events = frames(response).await;
        let ep = &events[1]["episode"];
        if i == 0 {
            assert_eq!(ep["termination"], "replay_completed", "{events:#?}");
            assert_eq!(ep["passed"], true, "{ep:#?}");
            assert_eq!(ep["score"], 1.0);
            assert_eq!(ep["scores"].as_array().unwrap().len(), 2);
        } else {
            assert!(ep["passed"].is_null(), "case {i}: {ep:#?}");
            assert_eq!(ep["scores"], json!([]), "case {i}: {events:#?}");
        }
    }
}
