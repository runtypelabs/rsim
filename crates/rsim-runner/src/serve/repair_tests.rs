use super::{tests::test_state, *};

#[test]
fn native_repair_inference_requires_explicit_capabilities_and_an_isolated_grant() {
    use rsim_core::inference::{INFERENCE_OPERATION_ID, MODEL_GATEWAY};
    let mut request = repair_request();
    request["requiredCapabilities"].as_array_mut().unwrap().extend([json!(INFERENCE_OPERATION_ID), json!("native-repair-inference/v1")]);
    request["providerApiKeys"] = json!({"OPENAI_API_KEY":format!("run_retry.{}", "a".repeat(64))});
    request["spec"]["llm"] = json!({"kind":"open_ai","base_url":MODEL_GATEWAY,"api_key_env":"OPENAI_API_KEY"});
    request["spec"]["budget_usd"] = json!(2.0);
    request["spec"]["episode_budget_usd"] = json!(0.1);
    for cell in request["repair"]["cells"].as_array_mut().unwrap() {
        cell["priorSpendMicrousd"] = json!(700);
    }
    let admit = |body: JsonValue| -> anyhow::Result<bool> {
        let mut req = serde_json::from_value(body)?;
        validate_repair(&req)?;
        let grant = crate::inference::bind(&mut req)?;
        assert!(req.provider_api_keys.is_empty());
        Ok(grant.is_some())
    };
    if std::env::var_os("RSIM_OFFLINE").is_none() {
        assert!(admit(request.clone()).unwrap());
    } else {
        assert!(admit(request.clone()).is_err());
    }
    assert!(HOSTED_CAPABILITIES.contains(&"native-repair-inference/v1"));
    for cap in ["native-repair-inference/v1", INFERENCE_OPERATION_ID, "bound-stream/v1", "execution-contract/v1", EPISODE_REPAIR] {
        let mut invalid = request.clone();
        invalid["requiredCapabilities"].as_array_mut().unwrap().retain(|c| c != cap);
        assert!(admit(invalid).is_err(), "{cap}");
    }
    for cap in [TARGET_TURNS, FROZEN_USER, TARGET_STATE, BOUND_REGRADE, RUN_JUDGE_CACHE, SETTLED_COSTS] {
        let mut invalid = request.clone();
        invalid["requiredCapabilities"].as_array_mut().unwrap().push(json!(cap));
        assert!(admit(invalid).is_err(), "{cap}");
    }
    for (field, value) in [
        ("/spec/llm/base_url", json!("http://other.invalid/v1")),
        ("/providerApiKeys", json!({"OPENAI_API_KEY":format!("other.{}", "a".repeat(64))})),
        ("/providerApiKeys", json!({})),
        ("/spec/episode_budget_usd", json!(0)),
        ("/repair/cells/0/priorSpendMicrousd", json!(100000)),
        ("/repair/cells/1/priorSpendMicrousd", json!(null)),
        ("/useCache", json!(true)),
    ] {
        let mut invalid = request.clone();
        *invalid.pointer_mut(field).unwrap() = value;
        assert!(admit(invalid).is_err(), "{field}");
    }
    let mut extra = request.clone();
    extra["providerApiKeys"]["OTHER"] = json!("synthetic");
    assert!(admit(extra).is_err());
    request.as_object_mut().unwrap().remove("repair");
    request["requiredCapabilities"].as_array_mut().unwrap().retain(|c| c != EPISODE_REPAIR);
    assert!(admit(request).is_err());
}

fn repair_request() -> JsonValue {
    json!({
        "runId":"run_retry", "useCache":false,
        "executionContractDigest":"a".repeat(64), "requiredCapabilities":["execution-contract/v1","bound-stream/v1","episode-repair/v1"],
        "attemptId":uuid::Uuid::new_v4().to_string(), "expectedEngineVersion":env!("CARGO_PKG_VERSION"),
        "spec":{
            "name":"Repair", "trials":3, "strategy":"full", "world":{}, "llm":{"kind":"mock","rules":[{"reply":"fresh"}]},
            "variants":[{"id":"a","name":"A","system_prompt":"Help"},{"id":"b","name":"B","system_prompt":"Help"}],
            "scenarios":[
                {"id":"x","name":"Ask","persona":"Guest","goal":"Read","opening_message":"Hi","assertions":[{"kind":"reply_contains","substring":"kept"}]},
                {"id":"y","name":"Tell","persona":"Guest","goal":"Tell","opening_message":"Bye","assertions":[{"kind":"reply_contains","substring":"fresh"}]}
            ]
        },
        "repair":{"cells":[
            {"action":"regrade","variantId":"b","scenarioId":"x","trialIndex":2,"turns":1,"termination":"max_turns",
             "messages":[{"role":"user","content":"Hi"},{"role":"assistant","content":"kept"}]},
            {"action":"replay","variantId":"a","scenarioId":"y","trialIndex":1}
        ]}
    })
}

async fn run(req: JsonValue) -> Vec<JsonValue> {
    let state = test_state();
    let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(serde_json::from_value(req).unwrap())).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let frames: Vec<JsonValue> = std::str::from_utf8(&bytes).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(frames.last().unwrap()["event"], "run_completed", "{frames:?}");
    assert_eq!(frames.last().unwrap()["execution_contract_digest"], "a".repeat(64));
    assert_eq!(frames.last().unwrap()["termination"], "completed");
    assert!(frames.last().unwrap()["report"]["run_dir"].is_null());
    if state.data_dir.exists() {
        std::fs::remove_dir_all(state.data_dir).unwrap();
    }
    frames
}

#[tokio::test]
async fn bound_sparse_repair_reports_selected_counts_and_the_full_trial_dimension() {
    let mut req = repair_request();
    req["attemptId"] = json!(uuid::Uuid::new_v4().to_string());
    req["expectedEngineVersion"] = json!(env!("CARGO_PKG_VERSION"));
    req["requiredCapabilities"] =
        json!(["execution-contract/v1", "bound-stream/v1", "episode-repair/v1", "compact-summary/v1", EPISODE_PROGRESS]);
    let frames = run(req.clone()).await;
    assert_eq!(frames[0]["planned_episodes"], 2);
    assert_eq!(frames[0]["trials"], 3);
    let progress: Vec<_> = frames.iter().filter(|f| f["event"] == "episode_progress").collect();
    assert_ne!(progress.len(), 0);
    for (turn, frame) in progress.iter().enumerate() {
        assert_eq!(frame["turns_completed"], turn);
        assert_eq!(frame["variant_id"], "a");
        assert_eq!(frame["scenario_id"], "y");
        assert_eq!(frame["trial_index"], 1);
    }
    let terminal = frames.last().unwrap();
    assert_eq!(terminal["report"]["planned_episodes"], 2);
    assert_eq!(terminal["report"]["completed_episodes"], 2);
    for frame in [&frames[0], terminal] {
        assert_eq!(frame["attempt_id"], req["attemptId"]);
        assert_eq!(frame["execution_contract_digest"], req["executionContractDigest"]);
        assert_eq!(frame["engine_version"], req["expectedEngineVersion"]);
        assert_eq!(frame["run_id"], req["runId"]);
    }
}

#[test]
fn a_bound_transcript_cannot_authorize_a_turn_user_or_state_callback() {
    let mut state = test_state();
    assert!(!capabilities(&state).contains(&BOUND_REGRADE));
    state.hosted_turns.enabled = true;
    assert!(capabilities(&state).contains(&BOUND_REGRADE));
    assert!(capabilities(&state).contains(&BOUND_REGRADE_LIMIT));
    let mut req = repair_request();
    req["spec"]["target"] = json!({"kind":"hosted_turn"});
    req["repair"]["cells"].as_array_mut().unwrap().truncate(1);
    req["repair"]["cells"][0]["receiptId"] = json!(uuid::Uuid::new_v4().to_string());
    req["attemptId"] = json!(uuid::Uuid::new_v4().to_string());
    req["providerApiKeys"] = json!({"OPENAI_API_KEY":format!("run_retry.{}", "a".repeat(64))});
    let caps = [
        "execution-contract/v1",
        "bound-stream/v1",
        "episode-repair/v1",
        FROZEN_GRADING,
        BOUND_REGRADE,
        rsim_core::inference::INFERENCE_OPERATION_ID,
    ];
    req["requiredCapabilities"] = json!(caps);
    let rejection = |body: JsonValue| validate_repair(&serde_json::from_value(body).unwrap()).unwrap_err().to_string();
    // The scope is now valid, but no previous grading evidence has been attached.
    assert_eq!(rejection(req.clone()), "bound regrades require original grading receipts");
    let mut no_limits = req.clone();
    no_limits["requiredCapabilities"].as_array_mut().unwrap().push(json!(BOUND_REGRADE_LIMIT));
    assert!(rejection(no_limits).contains("limit capability mismatch"));
    for operation in [TARGET_TURNS, TARGET_STATE, TARGET_PROCESS, TARGET_NAMES, TARGET_BUDGET, TARGET_GRADING_EVIDENCE, FROZEN_USER] {
        let mut invalid = req.clone();
        invalid["requiredCapabilities"].as_array_mut().unwrap().push(json!(operation));
        assert!(rejection(invalid).contains("only an authenticated grading route"));
    }
    for missing in caps {
        let mut invalid = req.clone();
        invalid["requiredCapabilities"].as_array_mut().unwrap().retain(|value| value != missing);
        assert!(!rejection(invalid).contains("original grading receipts"));
    }
    let mut invalid = req.clone();
    invalid["providerApiKeys"]["RSIM_TARGET_TOKEN"] = json!("forbidden");
    assert!(rejection(invalid).contains("only an authenticated grading route"));
    req["repair"]["cells"][0]["receiptId"] = req["attemptId"].clone();
    assert!(rejection(req).contains("only an authenticated grading route"));
}

#[tokio::test]
async fn repair_executes_only_the_named_cells_without_renumbering_trials() {
    let frames = run(repair_request()).await;
    assert_eq!(frames.len(), 4);
    assert_eq!(frames[0]["planned_episodes"], 2);
    assert_eq!(frames[0]["trials"], 3);
    let cell = |variant: &str| frames[1..3].iter().map(|frame| &frame["episode"]).find(|ep| ep["variantId"] == variant).unwrap();
    let replay = cell("a");
    assert_eq!(replay["variantId"], "a");
    assert_eq!(replay["scenarioId"], "y");
    assert_eq!(replay["trialIndex"], 1);
    assert_eq!(replay["passed"], true);
    let regrade = cell("b");
    assert_eq!(regrade["variantId"], "b");
    assert_eq!(regrade["scenarioId"], "x");
    assert_eq!(regrade["trialIndex"], 2);
    assert_eq!(regrade["turns"], 1);
    assert_eq!(regrade["termination"], "max_turns");
    assert_eq!(regrade["passed"], true);
    assert_eq!(regrade["metrics"]["targetCostUsd"], 0.0);
    assert!(regrade["metrics"]["roles"]["target"].is_null());
    assert_eq!(regrade["metrics"]["simulatorCostUsd"], 0.0);
    assert_eq!(regrade["metrics"]["toolCalls"], 0);
    assert_eq!(regrade["messages"][0], json!({"role":"system","content":"Help"}));
    assert_eq!(regrade["messages"][2]["content"], "kept");
    let report = &frames[3]["report"];
    assert_eq!(report["planned_episodes"], 2);
    assert_eq!(report["completed_episodes"], 2);
    assert_eq!(report["regraded_episodes"], 1);
    assert_eq!(report["pruned_episodes"], 0);
    assert!(report["forecast_backtest"].is_null());
    assert!(report["pre_run"].is_null());
    assert!(report["next_step"].is_null());
    assert_eq!(report["variants"], json!([]));
    assert!(report["warnings"].as_array().unwrap().iter().any(|s| s.as_str().is_some_and(|text| text.contains("repair"))));
}

#[tokio::test]
async fn native_regrade_reconstructs_the_original_judge_input_without_another_target_call() {
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let model = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<JsonValue>| {
            let tx = tx.clone();
            async move {
                let content = if body["model"] == "judge" { r#"{"score":1.0,"reasoning":"Done"}"# } else { "kept" };
                tx.send(body).unwrap();
                Json(json!({"choices":[{"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
                            "usage":{"prompt_tokens":1,"completion_tokens":1}}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
    let mut req = repair_request();
    req["providerApiKeys"] = json!({"OPENAI_API_KEY":"local-only"});
    req["spec"]["llm"] = json!({"kind":"open_ai","base_url":endpoint});
    req["spec"]["judge_model"] = json!("judge");
    req["spec"]["trials"] = json!(1);
    req["spec"]["scenarios"].as_array_mut().unwrap().truncate(1);
    req["spec"]["scenarios"][0]["max_turns"] = json!(1);
    req["spec"]["scenarios"][0]["assertions"] = json!([{"kind":"llm_rubric","rubric_id":"one","criterion":"Done"}]);
    req["spec"]["variants"].as_array_mut().unwrap().remove(0);
    req["spec"]["variants"][0]["system_prompt"] = json!("Answer in one sentence.");
    req["repair"]["cells"].as_array_mut().unwrap().truncate(1);
    req["repair"]["cells"][0]["trialIndex"] = json!(0);
    let mut original = req.clone();
    original.as_object_mut().unwrap().remove("repair");
    original["requiredCapabilities"] = json!(["execution-contract/v1", "bound-stream/v1"]);
    let original_frames = run(original).await;
    let repaired = run_with_local_judge(req).await;
    server.abort();
    let target = requests.try_recv().unwrap();
    assert_eq!(target["messages"][0]["content"], "Answer in one sentence.");
    let initial = requests.try_recv().unwrap();
    let retried = requests.try_recv().unwrap();
    assert_eq!(initial["model"], "judge");
    assert_eq!(retried, initial);
    assert!(requests.try_recv().is_err());
    assert_eq!(repaired["messages"], original_frames[1]["episode"]["messages"]);
    assert_eq!(repaired["passed"], true);
}

// The deployed HTTP handler must never accept a loopback judge endpoint. Test the scheduler directly.
async fn run_with_local_judge(req: JsonValue) -> JsonValue {
    let request: RsimExecuteRunRequest = serde_json::from_value(req).unwrap();
    request.repair.as_ref().unwrap().validate(&request.spec).unwrap();
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: false,
        quiet: true,
        output_dir: test_state().data_dir,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let outcome = rsim_core::scheduler::execute_run_streaming_with_bindings(
        &request.spec,
        &opts,
        request.run_id,
        None,
        request.provider_api_keys,
        &[],
        HostedBindings { repair: request.repair, ..Default::default() },
    )
    .await
    .unwrap();
    std::fs::remove_dir_all(&opts.output_dir).unwrap();
    assert_eq!(outcome.records.len(), 1);
    serde_json::to_value(episode_record_to_hosted(outcome.records.into_iter().next().unwrap(), "model", 1, false, true)).unwrap()
}

#[tokio::test]
async fn repair_regrade_keeps_settled_judges_and_never_boots_the_target() {
    let mut req = repair_request();
    req["repair"]["cells"].as_array_mut().unwrap().truncate(1);
    req["spec"]["scenarios"][0]["assertions"] = json!([
        {"kind":"llm_rubric","rubric_id":"fixed","criterion":"Done"},
        {"kind":"reply_contains","substring":"kept"},
        {"kind":"llm_rubric","rubric_id":"missing","criterion":"Done"}
    ]);
    req["repair"]["cells"][0]["retained"] = json!([{"graderIndex":0, "graderLabel":"llm_rubric(fixed)", "passed":false}]);
    let frames = run(req).await;
    let ep = &frames[1]["episode"];
    assert_eq!(ep["passed"], false);
    assert_eq!(ep["scores"][0]["passed"], false);
    assert_eq!(ep["scores"][1]["passed"], true);
    assert_eq!(ep["messages"][0]["role"], "system");
    assert_eq!(ep["messages"][0]["content"], "Help");
    assert_eq!(ep["messages"][1]["role"], "user");
    assert_eq!(ep["scores"][2]["graderLabel"], "llm_rubric(missing)");
    assert_eq!(ep["metrics"]["roles"]["judges"][0]["calls"], 1);
    assert_eq!(frames[2]["report"]["target_boot_ms"], 0);
}

#[test]
fn only_bound_dialogue_can_use_hosted_terminations() {
    for end in ["gave_up", "handoff", "stalled", "deadline", "agent_error", "replay_completed"] {
        let mut req = repair_request();
        req["repair"]["cells"][0]["termination"] = json!(end);
        assert!(validate_repair(&serde_json::from_value(req).unwrap()).is_err(), "{end}");
        let saved: rsim_core::repair::TranscriptEnd = serde_json::from_value(json!(end)).unwrap();
        assert_eq!(serde_json::to_value(crate::protocol::SimTermination::from(saved)).unwrap(), json!(end));
    }
}

#[tokio::test]
async fn scripted_regrade_requires_all_and_only_the_scheduled_user_turns() {
    for end in ["max_turns", "goal_met"] {
        for (users, max, accepted) in [
            (vec!["Hi"], 3, false),
            (vec!["Hi", "Changed", "Third"], 3, false),
            (vec!["Hi", "Second", "Third", "Extra"], 4, false),
            (vec!["Hi", "Second", "Third"], 4, true),
            (vec!["Hi", "Second"], 2, true),
        ] {
            let mut req = repair_request();
            let scenario = &mut req["spec"]["scenarios"][0];
            scenario["max_turns"] = json!(max);
            scenario["follow_ups"] = json!(["Second", "Third"]);
            let cell = &mut req["repair"]["cells"][0];
            cell["turns"] = json!(users.len());
            cell["termination"] = json!(end);
            cell["messages"] = JsonValue::Array(
                users
                    .iter()
                    .flat_map(|user| [json!({"role":"user","content":user}), json!({"role":"assistant","content":"kept"})])
                    .collect(),
            );
            if accepted {
                run(req).await;
            } else {
                let state = test_state();
                let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(serde_json::from_value(req).unwrap())).await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{end} {users:?}");
                assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
            }
        }
    }
}

#[tokio::test]
async fn repair_rejects_ambiguous_or_unsupported_inputs_before_start() {
    let state = test_state();
    for (path, value) in [
        ("/repair/cells", json!([])),
        ("/repair/cells/1", repair_request()["repair"]["cells"][0].clone()),
        ("/repair/cells/1/variantId", json!("missing")),
        ("/repair/cells/0/scenarioId", json!("missing")),
        ("/repair/cells/1/trialIndex", json!(3)),
        ("/repair/cells/0/turns", json!(2)),
        ("/repair/cells/0/messages/0/content", json!("unrelated")),
        ("/repair/cells/0/messages/1/role", json!("user")),
        ("/spec/scenarios/0/assertions", json!([{"kind":"tool_not_called","tool":"write"}])),
        ("/spec/scenarios/0/assertions", json!([{"kind":"max_cost_usd","max":1.0}])),
        ("/spec/scenarios/0/assertions", json!([{"kind":"not","validator":{"kind":"tool_not_called","tool":"write"}}])),
        ("/spec/strategy", json!("early_stop")),
        ("/spec/budget_usd", json!(0)),
        ("/requiredCapabilities", json!(["execution-contract/v1", "bound-stream/v1", "episode-repair/v1", SETTLED_COSTS])),
        ("/requiredCapabilities", json!(["execution-contract/v1", "bound-stream/v1", "episode-repair/v1", "compact-summary/v1", BOUNDED])),
        ("/requiredCapabilities", json!([])),
        ("/executionContractDigest", json!(null)),
        ("/useCache", json!(true)),
        ("/repair", json!(null)),
    ] {
        let mut req = repair_request();
        req["spec"]["budget_usd"] = json!(1);
        *req.pointer_mut(path).unwrap() = value;
        let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(serde_json::from_value(req).unwrap())).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }
    for invalid in [
        json!({"graderIndex":0,"graderLabel":"llm_rubric(fixed)","passed":true}),
        json!({"graderIndex":1,"graderLabel":"llm_rubric(other)","passed":true}),
    ] {
        let mut req = repair_request();
        req["spec"]["scenarios"][0]["assertions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"kind":"llm_rubric","rubric_id":"fixed","criterion":"Done"}));
        req["repair"]["cells"][0]["retained"] = json!([invalid]);
        let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(serde_json::from_value(req).unwrap())).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
    assert!(state.active_cancels.lock().unwrap().token("run_retry").is_none());
}

#[test]
fn repair_never_drops_unrepresentable_transcript_fields_or_actions() {
    for invalid in [
        json!({"role":"assistant","content":"answer","tool_calls":[]}),
        json!({"role":"system","content":"message"}),
        json!({"role":"assistant","content":[{"type":"text","text":"Hi"}]}),
    ] {
        let mut req = repair_request();
        req["repair"]["cells"][0]["messages"][1] = invalid;
        assert!(serde_json::from_value::<RsimExecuteRunRequest>(req).is_err());
    }
    let mut req = repair_request();
    req["repair"]["cells"][1]["action"] = json!("run_more");
    assert!(serde_json::from_value::<RsimExecuteRunRequest>(req).is_err());
}

#[tokio::test]
async fn repair_requires_isolated_replay_and_dialogue_only_regrade() {
    let state = test_state();
    for mode in 0..6 {
        let mut req = repair_request();
        match mode {
            0 => req["spec"]["target"] = json!({"kind":"http_endpoint","url":"https://invalid.example"}),
            1 => req["spec"]["variants"][0]["mutation"] = json!({"wire_hook":["not-an-allowed-hook"]}),
            2 => req["spec"]["scenarios"][0]["canary"] = json!("sample"),
            3 => req["spec"]["variants"][0]["guards_file"] = json!("rules.json"),
            4 => {
                req["spec"]["world"]["schema_sql"] = json!("CREATE TABLE balance (id int)");
                req["spec"]["scenarios"][0]["assertions"] = json!([{"kind":"llm_rubric","rubric_id":"balance","criterion":"Read"}]);
            }
            _ => req["spec"]["shared_entity_guards"] = json!(true),
        }
        let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(serde_json::from_value(req).unwrap())).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "mode {mode}");
    }
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn repair_cannot_dispatch_hosted_operations_or_run_outside_its_bound_attempt() {
    let state = test_state();
    for mode in 0..10 {
        let mut req = repair_request();
        match mode {
            0 => {
                req["requiredCapabilities"] = json!(["execution-contract/v1", EPISODE_REPAIR]);
                req["attemptId"] = JsonValue::Null;
                req["expectedEngineVersion"] = JsonValue::Null;
            }
            1 => req["spec"]["target"] = json!({"kind":"hosted_turn"}),
            2 => req["spec"]["scenarios"][0]["frozen_user"] = json!({"mode":"reply","generate_opening":true,"hold_open_questions":false}),
            3 => req["providerApiKeys"] = json!({"OPENAI_API_KEY":"forbidden"}),
            4 => req["spec"]["llm"] = json!({"kind":"open_ai","base_url":"http://localhost:0/v1"}),
            5 => req["spec"]["judge_llm"] = json!({"kind":"open_ai","base_url":"http://localhost:0/v1"}),
            6 => req["spec"]["decision_llm"] = json!({"kind":"mock","rules":[]}),
            7 => req["repair"]["cells"][0]["messages"].as_array_mut().unwrap().push(json!({"role":"user","content":"Extra."})),
            8 => req["saveSimpacks"] = json!(true),
            _ => req["spec"]["max_scenarios"] = json!(1),
        }
        let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(serde_json::from_value(req).unwrap())).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "mode {mode}");
    }
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
}
