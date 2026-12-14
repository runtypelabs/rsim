use super::*;

fn user(mode: &str, opening: bool, max: usize) -> RsimExecuteRunRequest {
    let mut req = request();
    req.required_capabilities.push(FROZEN_USER.into());
    let scenario = &mut req.spec.scenarios[0];
    scenario.follow_ups.clear();
    scenario.max_turns = max;
    scenario.frozen_user = Some(
        serde_json::from_value(json!({
            "mode":mode, "generate_opening":opening, "hold_open_questions":true
        }))
        .unwrap(),
    );
    if opening {
        scenario.opening_message.clear();
    }
    req
}

fn private_replay(mode: &str) -> RsimExecuteRunRequest {
    let mut req = user("fused", false, 2);
    bind_frozen(&mut req);
    req.required_capabilities.extend([TARGET_REPLAY_TOOLS.into(), TARGET_REPLAY_REPLY.into(), "target-turns/replay-branch-v1".into()]);
    let sc = &mut req.spec.scenarios[0];
    sc.assertions.clear();
    sc.frozen_grading = Some(
        serde_json::from_value(json!({
            "version":FROZEN_GRADING,"replay_tools":"v1",
            "accepted_terminations":["goal_met","replay_completed"],
            "checks":[{"id":"answer","rule":{"kind":"contains","value":"opens"}}]
        }))
        .unwrap(),
    );
    sc.trace_seed = Some(
        serde_json::from_value(json!({
            "id":"demo","mode":mode,"recordedFollowUpTurns":[{"nextUserMessage":"Wednesday"}],
            "recordedOutcome":{"finalOutput":"","toolNames":["read_schedule"],
            "replyCommitment":{"scope":"8e4ddd52a35cb3bcb9e3fcfb97e929941a1133a8cea759ae0e0133cfea1c5fe6",
            "digest":"3fb0fad2909afbfad9e50e5529c2f755a384489bfcc68866926aa8416fbf767b"}}
        }))
        .unwrap(),
    );
    req
}

#[tokio::test]
async fn private_replay_preserves_user_sources_and_the_branch_threshold() {
    for (mode, facts, reason) in [
        ("branch", None, None),
        ("hybrid_branch", Some(json!({"kind":"unscored"})), Some("prefix_exhausted")),
        (
            "hybrid_branch",
            Some(json!({"kind":"compared","similarity_milli":200,"negation_changed":false,"new_question":false})),
            Some("prefix_exhausted"),
        ),
        (
            "hybrid_branch",
            Some(json!({"kind":"compared","similarity_milli":199,"negation_changed":false,"new_question":false})),
            Some("agent_diverged"),
        ),
        (
            "hybrid_branch",
            Some(json!({"kind":"compared","similarity_milli":1,"negation_changed":false,"new_question":true})),
            Some("new_question"),
        ),
        (
            "hybrid_branch",
            Some(json!({"kind":"compared","similarity_milli":987,"negation_changed":true,"new_question":true})),
            Some("agent_diverged"),
        ),
    ] {
        let sample = facts.clone();
        let mut host = host(move |input| {
            if !input["kind"].is_null() {
                let result =
                    if input["turnIndex"] == 1 { json!({"status":"continue","message":"Next Tuesday"}) } else { json!({"done":true}) };
                return Json(receipt(input, result)).into_response();
            }
            let mut value = target(&input);
            value["replay_tools"] = json!([{"name":"read_schedule","args_matched":true}]);
            if input["turnIndex"] == 0
                && let Some(facts) = &sample
            {
                value["replay_alignment"] = facts.clone();
            }
            Json(value).into_response()
        })
        .await;
        let response = execute(&host.state, private_replay(mode)).await;
        assert_eq!(response.status(), StatusCode::OK, "{mode}");
        let events = frames(response).await;
        let ep = &events[1]["episode"];
        assert_eq!(ep["turns"], 2, "{events:?}");
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        let aligned = reason == Some("prefix_exhausted");
        if aligned {
            assert_eq!(ep["termination"], "replay_completed");
            assert_eq!(ep["userTurnSources"], json!({"recorded":2,"simulated":0}));
            assert_eq!(host.requests.try_recv().unwrap()["content"], "Wednesday");
        } else {
            assert_eq!(ep["termination"], "goal_met");
            assert_eq!(ep["userTurnSources"], json!({"recorded":1,"simulated":1}));
            assert_eq!(host.requests.try_recv().unwrap(), request_for("fused", 1, None));
            assert_eq!(host.requests.try_recv().unwrap()["content"], "Next Tuesday");
            assert_eq!(host.requests.try_recv().unwrap(), request_for("fused", 2, None));
        }
        if let Some(reason) = reason {
            assert_eq!(ep["branchDecision"]["reason"], reason);
            assert_eq!(ep["branchDecision"]["turnIndex"], if aligned { 2 } else { 1 });
            if !aligned {
                assert_eq!(ep["branchDecision"]["similarity"], facts.unwrap()["similarity_milli"].as_f64().unwrap() / 1000.0);
            }
        } else {
            assert!(ep["branchDecision"].is_null());
        }
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn private_replay_rejects_ambiguous_contracts_before_dispatch() {
    for problem in ["no_capability", "no_user", "captured", "wrong_mode", "no_commitment"] {
        let mut req = private_replay("hybrid_branch");
        let scenario = &mut req.spec.scenarios[0];
        let seed = scenario.trace_seed.as_mut().unwrap();
        match problem {
            "no_capability" => req.required_capabilities.retain(|cap| cap != "target-turns/replay-branch-v1"),
            "no_user" => scenario.frozen_user = None,
            "captured" => seed.recorded_follow_up_turns[0].recorded_assistant_reply = Some("example".into()),
            "wrong_mode" => {
                seed.mode = rsim_core::trace_replay::TraceSeedMode::Replay;
                scenario.frozen_user = None;
                req.required_capabilities.retain(|cap| cap != FROZEN_USER);
            }
            _ => {
                seed.recorded_outcome.reply_commitment = None;
                req.required_capabilities.retain(|cap| cap != TARGET_REPLAY_REPLY);
            }
        }
        let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
        assert_eq!(execute(&host.state, req).await.status(), StatusCode::BAD_REQUEST, "{problem}");
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn private_replay_rejects_missing_extra_or_invalid_evidence_before_followup() {
    for problem in ["missing", "null", "overflow", "raw", "extra"] {
        let mut host = host(move |input| {
            let mut reply = target(&input);
            reply["replay_tools"] = json!([{"name":"read_schedule","args_matched":true}]);
            match problem {
                "missing" => (),
                "null" => reply["replay_alignment"] = json!(null),
                "overflow" => {
                    reply["replay_alignment"] =
                        json!({"kind":"compared","similarity_milli":1001,"negation_changed":false,"new_question":false})
                }
                "raw" => reply["replay_alignment"] = json!({"kind":"unscored","reply":"not permitted"}),
                _ => reply["replay_alignment"] = json!({"kind":"unscored"}),
            }
            Json(reply).into_response()
        })
        .await;
        let req = private_replay(if problem == "extra" { "branch" } else { "hybrid_branch" });
        let response = execute(&host.state, req).await;
        assert_eq!(response.status(), StatusCode::OK, "{problem}");
        let events = frames(response).await;
        assert_eq!(events[1]["event"], "run_error", "{problem}");
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        assert!(host.requests.try_recv().is_err());
    }
}

fn request_for(kind: &str, turn: usize, retry: Option<&str>) -> JsonValue {
    let mut body = json!({
        "runId":"run_demo","variantId":"variant_a","scenarioId":"scenario_a","trialIndex":0,
        "turnIndex":turn, "kind":kind, "attempt":usize::from(retry.is_some())
    });
    if let Some(retry) = retry {
        body["retryReason"] = json!(retry);
    }
    body
}

fn receipt(mut body: JsonValue, result: JsonValue) -> JsonValue {
    body.as_object_mut().unwrap().remove("retryReason");
    body["episodeId"] = fixture()["response"]["episodeId"].clone();
    body["isolation"] = json!("guaranteed");
    body["overlay"] = json!(false);
    body["result"] = result;
    body["usage"] = json!({
        "model":"reader", "calls":1, "input_tokens":15, "output_tokens":4, "cost_usd":0.0002, "duration_ms":2.5,
        "cache_read_tokens":4, "cache_write_tokens":2
    });
    body
}

fn target(input: &JsonValue) -> JsonValue {
    let mut value = fixture()["response"].clone();
    value["turnIndex"] = input["turnIndex"].clone();
    value["progressKey"] = json!("b".repeat(64));
    value
}

#[tokio::test]
async fn negotiates_user_and_target_together_only() {
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(FROZEN_USER)));
    let mut nonhost = user("reply", false, 2);
    nonhost.spec.target = rsim_core::spec::TargetSpec::default();
    nonhost.required_capabilities.retain(|cap| cap != TARGET_TURNS);
    nonhost.provider_api_keys.clear();
    let mut unused = request();
    unused.required_capabilities.push(FROZEN_USER.into());
    let mut conflict = user("reply", true, 1);
    conflict.spec.scenarios[0].opening_message = "override".into();
    let mut script = user("fused", false, 1);
    script.spec.scenarios[0].follow_ups.push("overwrite".into());
    for bad in [nonhost, unused, conflict, script] {
        assert_eq!(execute(&host.state, bad).await.status(), StatusCode::BAD_REQUEST);
    }
    host.state.hosted_turns.frozen_user = false;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(!health["capabilities"].as_array().unwrap().contains(&json!(FROZEN_USER)));
    assert_eq!(execute(&host.state, user("reply", false, 2)).await.status(), StatusCode::BAD_REQUEST);
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn requests_only_bound_operations_and_counts_known_retry_cost_without_a_final_extra_turn() {
    let mut host = host(|input| {
        let fixture = fixture();
        let result = match input["kind"].as_str() {
            None => return Json(target(&input)).into_response(),
            Some("opening") => json!({"status":"continue","message":fixture["request"]["content"]}),
            Some("check") => json!({"done":input["turnIndex"] == 2}),
            Some("reply") if input["attempt"] == 0 => json!({"problem":"role_flip"}),
            Some("reply") => json!({"status":"continue","message":fixture["secondRequest"]["content"]}),
            _ => return StatusCode::BAD_REQUEST.into_response(),
        };
        Json(receipt(input, result)).into_response()
    })
    .await;
    let events = frames(execute(&host.state, user("check_then_reply", true, 2)).await).await;
    let fixture = fixture();
    for expected in [
        request_for("opening", 0, None),
        fixture["request"].clone(),
        request_for("check", 1, None),
        request_for("reply", 1, None),
        request_for("reply", 1, Some("role_flip")),
        fixture["secondRequest"].clone(),
        request_for("check", 2, None),
    ] {
        assert_eq!(host.requests.try_recv().unwrap(), expected);
    }
    assert!(host.requests.try_recv().is_err());
    let ep = &events[1]["episode"];
    assert_eq!(ep["id"], fixture["response"]["episodeId"]);
    assert_eq!(ep["turns"], 2);
    assert_eq!(ep["termination"], "goal_met");
    assert_eq!(ep["messages"].as_array().unwrap().len(), 8);
    assert_eq!(ep["messages"][4]["content"], fixture["secondRequest"]["content"]);
    assert_eq!(
        ep["metrics"]["roles"]["simulatedUser"],
        json!({
            "model":"reader","calls":5,"inputTokens":75,"outputTokens":20,"cacheReadTokens":20,"cacheWriteTokens":10,
            "costUsd":0.001,"durationMs":12.5
        })
    );
    assert_eq!(ep["metrics"]["roles"]["target"]["calls"], 4);
    assert_eq!(ep["metrics"]["targetCostUsd"], 0.0068);
    assert_eq!(ep["metrics"]["simulatorCostUsd"], 0.001);
    assert!((events[2]["report"]["total_cost_usd"].as_f64().unwrap() - 0.0078).abs() < 1e-12);
}

#[tokio::test]
async fn generated_openings_announce_the_confirmed_identity_even_when_no_target_turn_runs() {
    for opened in [true, false] {
        let host = host(move |input| {
            if input["kind"] == "opening" {
                let result = if opened {
                    json!({"status":"continue", "message":fixture()["request"]["content"]})
                } else {
                    json!({"problem":"credit_exhausted"})
                };
                return Json(receipt(input, result)).into_response();
            }
            let mut reply = target(&input);
            reply["termination"] = json!("handoff");
            Json(reply).into_response()
        })
        .await;
        let mut req = user("fused", true, 1);
        req.required_capabilities.extend(["bound-stream/v1".into(), EPISODE_PROGRESS.into()]);
        req.attempt_id = Some(uuid::Uuid::new_v4().to_string());
        req.expected_engine_version = Some(env!("CARGO_PKG_VERSION").into());
        let rows = frames(execute(&host.state, req).await).await;
        let turns = usize::from(opened);
        assert_eq!(rows.len(), turns + 4);
        let ep = &rows[turns + 2]["episode"];
        assert_eq!(ep["turns"], turns);
        assert_eq!(ep["id"], fixture()["response"]["episodeId"]);
        for (i, p) in rows[1..turns + 2].iter().enumerate() {
            assert_eq!(p["event"], "episode_progress");
            assert_eq!(p["turns_completed"], i);
            assert_eq!(p["episode_id"], ep["id"]);
        }
    }
}

#[tokio::test]
async fn generated_opening_is_inside_the_same_authorized_episode_limit() {
    let mut req = user("fused", true, 1);
    req.required_capabilities.push(TARGET_BUDGET.into());
    let mut host = host(|mut input| {
        if input.get("turnIndex").is_none() {
            input["episodeLimitMicrousd"] = json!(200);
            return Json(input).into_response();
        }
        Json(receipt(input, json!({"status":"continue","message":"What time?"}))).into_response()
    })
    .await;
    let events = frames(execute(&host.state, req).await).await;
    assert_eq!(events[1]["episode"]["turns"], 0, "{events:?}");
    assert_eq!(events[1]["episode"]["termination"], "spend_cap");
    assert_eq!(events[1]["episode"]["metrics"]["simulatorCostUsd"], 0.0002);
    assert!(host.requests.try_recv().unwrap().get("turnIndex").is_none());
    assert_eq!(host.requests.try_recv().unwrap(), request_for("opening", 0, None));
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn failed_openings_do_not_fabricate_a_target_call_or_score() {
    for (result, attempts, termination) in [
        (json!({"problem":"malformed"}), 2, "simulator_error"),
        (json!({"problem":"unavailable"}), 1, "simulator_error"),
        (json!({"status":"goal_met","message":"already done"}), 1, "simulator_error"),
        (json!({"problem":"credit_exhausted"}), 1, "credit_exhausted"),
        (json!({"problem":"spend_cap"}), 1, "spend_cap"),
    ] {
        let mut host = host(move |input| Json(receipt(input, result.clone())).into_response()).await;
        let events = frames(execute(&host.state, user("fused", true, 1)).await).await;
        let ep = &events[1]["episode"];
        assert_eq!(ep["turns"], 0, "{events:?}");
        assert_eq!(ep["termination"], termination);
        assert_eq!(ep["leftOutReason"], termination);
        assert!(ep["passed"].is_null() && ep["scores"] == json!([]));
        assert_eq!(ep["messages"], json!([]));
        assert_eq!(ep["metrics"]["roles"]["simulatedUser"]["calls"], attempts);
        assert!(ep["metrics"]["targetCostUsd"].is_null() && ep["metrics"]["roles"].get("target").is_none());
        assert_eq!(host.requests.try_recv().unwrap(), request_for("opening", 0, None));
        if attempts == 2 {
            assert_eq!(host.requests.try_recv().unwrap(), request_for("opening", 0, Some("malformed")));
        }
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn final_verdict_never_synthesizes_another_target_call() {
    for (result, termination, len) in [
        (json!({"done":true}), "goal_met", 4),
        (json!({"status":"goal_met","message":"Thanks!","openQuestion":true}), "goal_met", 5),
        (json!({"status":"gave_up","message":"Goodbye"}), "gave_up", 5),
        (json!({"status":"continue","message":"More?"}), "max_turns", 4),
    ] {
        let mut host = host(move |input| {
            if input["kind"].is_null() {
                return Json(target(&input)).into_response();
            }
            Json(receipt(input, result.clone())).into_response()
        })
        .await;
        let events = frames(execute(&host.state, user("fused", false, 1)).await).await;
        let ep = &events[1]["episode"];
        assert_eq!(ep["termination"], termination);
        assert_eq!(ep["messages"].as_array().unwrap().len(), len);
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        assert_eq!(host.requests.try_recv().unwrap(), request_for("fused", 1, None));
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn unavailable_or_malformed_receipts_are_unknown_not_permission_to_retry() {
    for problem in ["503", "429", "stale", "cost", "mixed", "kind", "empty", "echo", "grant", "calls", "progress"] {
        let mut host = host(move |input| {
            if problem == "progress" {
                let mut value = target(&input);
                value["progressKey"] = json!("invalid");
                return Json(value).into_response();
            }
            let mut value = receipt(input, json!({"status":"continue","message":"Monday?"}));
            match problem {
                "503" => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "429" => return StatusCode::TOO_MANY_REQUESTS.into_response(),
                "stale" => value["trialIndex"] = json!(1),
                "cost" => value["usage"]["cost_usd"] = json!(-1),
                "mixed" => value["result"]["done"] = json!(true),
                "kind" => value["kind"] = json!("reply"),
                "empty" => value["result"]["message"] = json!(" "),
                "echo" => value["history"] = json!([]),
                "grant" => value["result"]["message"] = json!(grant()),
                "calls" => value["usage"]["calls"] = json!(0),
                _ => unreachable!(),
            }
            Json(value).into_response()
        })
        .await;
        let events = frames(execute(&host.state, user("reply", problem != "progress", 2)).await).await;
        assert_eq!(events[1]["event"], "run_error", "unexpected acceptance of {problem}");
        assert!(host.requests.try_recv().is_ok() && host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn actual_target_activity_replaces_simulators_prepared_isolation() {
    let host = host(|input| {
        if input["kind"].is_null() {
            return Json(target(&input)).into_response();
        }
        let result = if input["kind"] == "opening" { json!({"status":"continue","message":"Open?"}) } else { json!({"done":true}) };
        let mut value = receipt(input, result);
        value["isolation"] = json!("live_tools");
        value["overlay"] = json!(true);
        Json(value).into_response()
    })
    .await;
    let events = frames(execute(&host.state, user("fused", true, 1)).await).await;
    let ep = &events[1]["episode"];
    assert_eq!(ep["isolation"], "guaranteed");
    assert_eq!(ep["overlay"], false);
}

#[tokio::test]
async fn two_idle_target_turns_only_stop_a_negotiated_user() {
    for (policy, termination, turns, callbacks) in
        [("script", "max_turns", 4, 4), ("replay", "replay_completed", 4, 4), ("user", "stalled", 3, 5)]
    {
        let mut host = host(|input| {
            if input["kind"].is_null() {
                let mut value = target(&input);
                value["tool_rounds"] = json!(0);
                value["tool_calls"] = json!([]);
                value["messages"] = json!([{"role":"assistant","content":value["reply"]}]);
                return Json(value).into_response();
            }
            let result = json!({"status":"continue","message":format!("And {}?",input["turnIndex"])});
            Json(receipt(input, result)).into_response()
        })
        .await;
        let mut req = if policy == "user" { user("reply", false, 4) } else { request() };
        req.spec.scenarios[0].max_turns = 4;
        if policy == "script" {
            req.spec.scenarios[0].follow_ups.push("And Friday?".into());
        }
        if policy == "replay" {
            req.spec.scenarios[0].follow_ups.clear();
            req.spec.scenarios[0].trace_seed = Some(
                serde_json::from_value(json!({
                    "id":"trace","mode":"replay","recordedFollowUpTurns":[
                        {"nextUserMessage":"Monday?"},{"nextUserMessage":"Tuesday?"},{"nextUserMessage":"And Friday?"}
                    ]
                }))
                .unwrap(),
            );
        }
        let events = frames(execute(&host.state, req).await).await;
        let ep = &events[1]["episode"];
        assert_eq!(ep["turns"], turns, "{policy}");
        assert_eq!(ep["termination"], termination, "{policy}");
        assert_eq!(ep["status"], "completed");
        assert_eq!(std::iter::from_fn(|| host.requests.try_recv().ok()).count(), callbacks);
    }
}

#[tokio::test]
async fn retries_only_a_known_bad_reply_or_held_question() {
    for (held, termination, count) in [(false, "stalled", 4), (true, "goal_met", 5)] {
        let mut host = host(move |input| {
            if input["kind"].is_null() {
                return Json(target(&input)).into_response();
            }
            let result = if input["attempt"] == 1 {
                json!({"problem":"malformed"})
            } else {
                json!({"status":if held {"goal_met"} else {"continue"}, "message":"WHEN does the library OPEN?", "openQuestion":held})
            };
            Json(receipt(input, result)).into_response()
        })
        .await;
        let events = frames(execute(&host.state, user("reply", false, 3)).await).await;
        let ep = &events[1]["episode"];
        assert_eq!(ep["termination"], termination);
        assert_eq!(ep["messages"].as_array().unwrap().len(), count);
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        assert_eq!(host.requests.try_recv().unwrap(), request_for("reply", 1, None));
        if held {
            assert_eq!(host.requests.try_recv().unwrap(), request_for("reply", 1, Some("open_question")));
        }
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn a_capped_hybrid_cannot_branch_or_grade_an_unfinished_recording() {
    let mut host = host(|input| Json(target(&input)).into_response()).await;
    let mut req = user("fused", false, 1);
    req.spec.scenarios[0].trace_seed = Some(
        serde_json::from_value(json!({
            "id":"sample", "mode":"hybrid_branch", "recordedFollowUpTurns":[
                {"recordedAssistantReply":fixture()["response"]["reply"], "nextUserMessage":"Wednesday"}
            ]
        }))
        .unwrap(),
    );
    let events = frames(execute(&host.state, req).await).await;
    let ep = &events[1]["episode"];
    assert_eq!(ep["termination"], "max_turns");
    assert_eq!(ep["turns"], 1);
    assert!(ep["passed"].is_null());
    assert!(ep["branchDecision"].is_null());
    assert_eq!(ep["userTurnSources"], json!({"recorded":1,"simulated":0}));
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn hybrid_replay_tracks_aligned_recordings_and_switches_on_new_questions() {
    for diverged in [false, true] {
        let mut host = host(move |input| {
            if input["kind"].is_null() {
                let mut value = target(&input);
                if diverged && input["turnIndex"] == 0 {
                    value["reply"] = json!("Which day would you like?");
                    value["messages"][2]["content"] = value["reply"].clone();
                }
                return Json(value).into_response();
            }
            let verdict =
                if input["turnIndex"] == 1 { json!({"status":"continue","message":"Next Tuesday"}) } else { json!({"done":true}) };
            Json(receipt(input, verdict)).into_response()
        })
        .await;
        let mut req = user("fused", false, 2);
        req.spec.scenarios[0].trace_seed = Some(
            serde_json::from_value(json!({
                "id":"sample", "mode":"hybrid_branch", "recordedFollowUpTurns":[
                    {"recordedAssistantReply":fixture()["response"]["reply"], "nextUserMessage":"Wednesday"}
                ]
            }))
            .unwrap(),
        );
        let events = frames(execute(&host.state, req).await).await;
        let ep = &events[1]["episode"];
        assert_eq!(ep["turns"], 2, "{events:?}");
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        if diverged {
            assert_eq!(ep["termination"], "goal_met");
            assert_eq!(ep["userTurnSources"], json!({"recorded":1,"simulated":1}));
            assert_eq!(ep["branchDecision"]["turnIndex"], 1);
            assert_eq!(ep["branchDecision"]["reason"], "new_question");
            assert_eq!(host.requests.try_recv().unwrap(), request_for("fused", 1, None));
            assert_eq!(host.requests.try_recv().unwrap()["content"], "Next Tuesday");
            assert_eq!(host.requests.try_recv().unwrap(), request_for("fused", 2, None));
        } else {
            assert_eq!(ep["termination"], "replay_completed");
            assert_eq!(ep["userTurnSources"], json!({"recorded":2,"simulated":0}));
            assert_eq!(ep["branchDecision"]["turnIndex"], 2);
            assert_eq!(ep["branchDecision"]["reason"], "prefix_exhausted");
            assert_eq!(host.requests.try_recv().unwrap()["content"], "Wednesday");
        }
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn zero_usage_can_reuse_a_shared_user_result_but_never_charge_it_twice() {
    let host = host(|input| {
        if input["kind"].is_null() {
            return Json(target(&input)).into_response();
        }
        let mut value = receipt(input, json!({"done":true}));
        value["usage"] = json!({"model":"reader","calls":0,"duration_ms":0,"input_tokens":0,"output_tokens":0,"cost_usd":0});
        Json(value).into_response()
    })
    .await;
    let events = frames(execute(&host.state, user("fused", false, 1)).await).await;
    let ep = &events[1]["episode"];
    assert_eq!(ep["termination"], "goal_met");
    assert_eq!(ep["metrics"]["simulatorCostUsd"], 0.0);
    assert!(ep["metrics"]["roles"].get("simulatedUser").is_none());
    assert_eq!(events[2]["report"]["total_cost_usd"], ep["metrics"]["targetCostUsd"]);
}

#[tokio::test]
async fn paid_check_cannot_authorize_an_over_budget_reply() {
    let mut host = host(|input| {
        if input["kind"].is_null() {
            return Json(target(&input)).into_response();
        }
        Json(receipt(input, json!({"done":false}))).into_response()
    })
    .await;
    let mut req = user("check_then_reply", false, 2);
    req.spec.episode_budget_usd = 0.0036;
    let events = frames(execute(&host.state, req).await).await;
    let ep = &events[1]["episode"];
    assert_eq!(ep["termination"], "spend_cap");
    assert_eq!(ep["metrics"]["simulatorCostUsd"], 0.0002);
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert_eq!(host.requests.try_recv().unwrap(), request_for("check", 1, None));
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn opening_cancel_and_timeout_drop_the_pending_operation_without_retry() {
    for cancel in [true, false] {
        let mut host = host(|_| Response::new(Body::from_stream(futures::stream::pending::<Result<String, std::io::Error>>()))).await;
        let mut req = user("reply", true, 1);
        req.spec.llm_timeout_secs = Some(1);
        let response = execute(&host.state, req).await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), host.requests.recv()).await.unwrap().unwrap(),
            request_for("opening", 0, None)
        );
        if cancel {
            let cancelled = handle_cancel(
                State(host.state.clone()),
                HeaderMap::new(),
                Json(CancelBody { run_id: "run_demo".into(), attempt_id: None }),
            )
            .await;
            assert_eq!(cancelled.status(), StatusCode::OK);
        }
        let events = frames(response).await;
        assert_eq!(events.len(), 2);
        if cancel {
            assert_eq!(events[1]["termination"], "cancelled");
        } else {
            assert_eq!(events[1]["event"], "run_error");
        }
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn simulator_final_verdict_preserves_exact_budget_but_not_an_overrun() {
    for (budget, termination) in [(0.0036, "goal_met"), (0.0035, "spend_cap")] {
        let host = host(|input| {
            if input["kind"].is_null() {
                return Json(target(&input)).into_response();
            }
            Json(receipt(input, json!({"done":true}))).into_response()
        })
        .await;
        let mut req = user("fused", false, 1);
        req.spec.episode_budget_usd = budget;
        let events = frames(execute(&host.state, req).await).await;
        assert_eq!(events[1]["episode"]["termination"], termination);
        assert_eq!(events[1]["episode"]["metrics"]["simulatorCostUsd"], 0.0002);
    }
}
