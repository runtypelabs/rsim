use super::*;
use rsim_core::spec::LlmSpec;
use rsim_core::target::TargetRuntime;
use std::time::Duration;

mod budget;
mod frozen_user;
mod grading;
mod names;
mod observations;
mod order;
mod process;
mod safety;
mod state;

#[tokio::test]
async fn hosted_turn_specs_have_no_inline_transport_or_local_fallback() {
    let target: rsim_core::spec::TargetSpec = serde_json::from_value(json!({"kind": "hosted_turn"})).unwrap();
    for key in ["url", "auth", "headers", "command", "model"] {
        let with_override = json!({"kind": "hosted_turn", (key): "unused"});
        assert!(serde_json::from_value::<rsim_core::spec::TargetSpec>(with_override).is_err());
    }
    assert!(TargetRuntime::start(&target, Duration::from_secs(1)).await.is_err());
}

use super::tests::test_state;
use crate::hosted_turn::HostedTurns;
use tokio::sync::mpsc;

fn grant() -> String {
    format!("run_demo.{}", "b".repeat(64))
}

fn fixture() -> JsonValue {
    serde_json::from_str(include_str!("hosted_turns.json")).unwrap()
}

fn request() -> RsimExecuteRunRequest {
    let fixture = fixture();
    serde_json::from_value(json!({
        "runId": "run_demo",
        "providerApiKeys": {"RSIM_TARGET_TOKEN": grant()},
        "useCache": false,
        "executionContractDigest": "5".repeat(64),
        "requiredCapabilities": [TARGET_TURNS, "execution-contract/v1"],
        "spec": {
            "name": "library", "trials": 1, "world": {}, "target": {"kind": "hosted_turn"},
            "llm": {"kind": "mock"},
            "variants": [{"id": "variant_a", "name": "Reader", "system_prompt": ""}],
            "scenarios": [{
                "id": "scenario_a", "name": "Hours", "persona": "Reader", "goal": "Check opening times",
                "opening_message": fixture["request"]["content"], "max_turns": 3, "follow_ups": [fixture["secondRequest"]["content"], "More?"],
                "assertions": [{"kind": "tool_called", "tool": "hours"}],
            }]
        }
    }))
    .unwrap()
}

async fn execute(state: &ServeState, req: RsimExecuteRunRequest) -> Response {
    handle_execute_run(State(state.clone()), HeaderMap::new(), Json(req)).await
}

async fn frames(response: Response) -> Vec<JsonValue> {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = tokio::time::timeout(Duration::from_secs(5), axum::body::to_bytes(response.into_body(), 1_000_000)).await.unwrap().unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(!text.contains(&grant()));
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

struct Host {
    state: ServeState,
    requests: mpsc::UnboundedReceiver<JsonValue>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.state.data_dir);
    }
}

async fn host(reply: impl Fn(JsonValue) -> Response + Send + Sync + 'static) -> Host {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut state = test_state();
    state.hosted_turns = HostedTurns::for_test(listener.local_addr().unwrap());
    let (tx, requests) = mpsc::unbounded_channel();
    let reply = Arc::new(reply);
    let app = Router::new().route(
        "/v1/target/{route}",
        post(move |axum::extract::Path(route): axum::extract::Path<String>, headers: HeaderMap, Json(body): Json<JsonValue>| {
            let valid = headers.get("authorization").is_some_and(|v| v == format!("Bearer {}", grant()).as_str())
                && route
                    == if body.get("kind").is_some() {
                        "user"
                    } else if body.get("receiptId").is_some() {
                        "safety"
                    } else if body.get("episodeId").is_some() {
                        "state"
                    } else if body.get("turnIndex").is_none() {
                        "budget"
                    } else {
                        "turn"
                    };
            tx.send(body.clone()).unwrap();
            let reply = Arc::clone(&reply);
            async move {
                if !valid {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                reply(body)
            }
        }),
    );
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Host { state, requests, task }
}

#[tokio::test]
async fn rejects_cache_keys_local_overrides_and_unbound_runs_before_dispatch() {
    let disabled = test_state();
    let Json(health) = handle_health(State(disabled.clone())).await;
    assert!(!health["capabilities"].as_array().unwrap().contains(&json!(TARGET_TURNS)));
    assert_eq!(execute(&disabled, request()).await.status(), StatusCode::BAD_REQUEST);
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(TARGET_TURNS)));
    let mut correct = request();
    let binding = crate::hosted_turn::bind(&mut correct, &host.state.hosted_turns).unwrap();
    assert!(binding.is_some());
    assert!(correct.provider_api_keys.is_empty());

    let mut variants = Vec::new();
    let mut invalid = |change: fn(&mut RsimExecuteRunRequest)| {
        let mut req = request();
        change(&mut req);
        variants.push(req);
    };
    invalid(|r| r.required_capabilities.clear());
    invalid(|r| r.required_capabilities.push(SETTLED_COSTS.into()));
    invalid(|r| r.required_capabilities.extend(["compact-summary/v1".to_string(), BOUNDED.to_string()]));
    invalid(|r| r.run_id = None);
    invalid(|r| r.run_id = Some("other".into()));
    invalid(|r| r.provider_api_keys.clear());
    invalid(|r| r.provider_api_keys = HashMap::from([("RSIM_TARGET_TOKEN".into(), "invalid".into())]));
    invalid(|r| {
        r.provider_api_keys.insert("OPENAI_API_KEY".into(), grant());
    });
    invalid(|r| r.execution_contract_digest = None);
    invalid(|r| r.execution_contract_digest = Some("A".repeat(64)));
    invalid(|r| r.use_cache = true);
    invalid(|r| r.save_simpacks = true);
    invalid(|r| r.spec.target = rsim_core::spec::TargetSpec::default());
    invalid(|r| r.spec.variants[0].system_prompt = "replaced".into());
    invalid(|r| r.spec.variants[0].mutation.wire_hook = Some(vec!["unused".into()]));
    invalid(|r| r.spec.variants[0].guards_file = Some("unused".into()));
    invalid(|r| {
        r.spec.scenarios[0].assertions[0].check = AssertionSpec::Not {
            name: None,
            validator: Box::new(AssertionSpec::WorldSqlEquals { sql: "SELECT 1".into(), expected: "1".into() }),
        }
    });
    invalid(|r| r.spec.world.seed_sql = "SELECT 1".into());
    invalid(|r| r.spec.llm = LlmSpec::OpenAi { base_url: "https://example.invalid".into(), api_key_env: "RSIM_TARGET_TOKEN".into() });
    invalid(|r| r.spec.budget_usd = 0.0);
    invalid(|r| {
        r.spec.llm = LlmSpec::OpenAi { base_url: "http://rsim-model.internal/v1".into(), api_key_env: "OPENAI_API_KEY".into() };
        r.provider_api_keys.insert("OPENAI_API_KEY".into(), format!("run_demo.{}", "c".repeat(64)));
    });
    invalid(|r| {
        r.spec.scenarios[0].assertions[0].check =
            AssertionSpec::LlmRubric { rubric_id: "clarity".into(), criterion: "Clear?".into(), min_score: 0.5 };
    });
    for req in variants {
        let response = execute(&host.state, req).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(!std::str::from_utf8(&text).unwrap().contains(&grant()));
    }
    assert_eq!(host.state.total_runs.load(Ordering::Relaxed), 0);
    assert!(host.requests.try_recv().is_err());
}

fn bind_frozen(req: &mut RsimExecuteRunRequest) {
    req.required_capabilities.extend([FROZEN_GRADING.into(), "bound-stream/v1".into()]);
    req.expected_engine_version = Some(env!("CARGO_PKG_VERSION").into());
    req.attempt_id = Some(uuid::Uuid::new_v4().to_string());
}

#[tokio::test]
async fn frozen_judge_grant_is_distinct_and_consumed_before_work() {
    use rsim_core::inference::INFERENCE_OPERATION_ID;
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let mut req = request();
    bind_frozen(&mut req);
    req.required_capabilities.push(INFERENCE_OPERATION_ID.into());
    let scenario = &mut req.spec.scenarios[0];
    scenario.assertions.clear();
    scenario.frozen_grading = Some(
        serde_json::from_value(json!({
            "version":FROZEN_GRADING, "accepted_terminations":["handoff"],
            "checks":[{"id":"hours","rule":{"kind":"judge","role":"goal",
                "routes":{"variant_a":{"primary":"one","retry":"two"}},"per_call_limit_usd":0.01}}]
        }))
        .unwrap(),
    );
    for key in [None, Some(grant()), Some(format!("other.{}", "c".repeat(64)))] {
        let mut bad = req.clone();
        if let Some(key) = key {
            bad.provider_api_keys.insert("OPENAI_API_KEY".into(), key);
        }
        assert_eq!(execute(&host.state, bad).await.status(), StatusCode::BAD_REQUEST);
    }
    req.provider_api_keys.insert("OPENAI_API_KEY".into(), format!("run_demo.{}", "c".repeat(64)));
    let mut unbound = req.clone();
    unbound.required_capabilities.retain(|s| s != INFERENCE_OPERATION_ID);
    assert_eq!(execute(&host.state, unbound).await.status(), StatusCode::BAD_REQUEST);
    assert!(host.requests.try_recv().is_err());
    assert!(crate::hosted_turn::bind(&mut req, &host.state.hosted_turns).unwrap().is_some());
    assert_eq!(req.provider_api_keys.len(), 1);
    let model = crate::inference::bind(&mut req);
    if std::env::var_os("RSIM_OFFLINE").is_some() {
        assert!(model.is_err());
    } else {
        assert!(model.unwrap().is_some());
        assert!(req.provider_api_keys.is_empty());
    }
}

#[tokio::test]
async fn frozen_grading_gates_the_termination_from_confirmed_hosted_facts() {
    for reason in ["handoff", "agent_error", "needs_credentials"] {
        let mut host = host(move |_| {
            let mut reply = fixture()["response"].clone();
            reply["termination"] = json!(reason);
            Json(reply).into_response()
        })
        .await;
        let mut req = request();
        bind_frozen(&mut req);
        let scenario = &mut req.spec.scenarios[0];
        scenario.assertions.clear();
        scenario.frozen_grading = Some(
            serde_json::from_value(json!({
                "version":FROZEN_GRADING,"accepted_terminations":["handoff"],
                "checks":[{"id":"hours","rule":{"kind":"contains","value":"opens at 9:00."}}]
            }))
            .unwrap(),
        );
        let events = frames(execute(&host.state, req).await).await;
        let episode = &events.iter().find(|e| e["event"] == "episode_completed").unwrap()["episode"];
        assert_eq!(episode["termination"], reason);
        if reason == "needs_credentials" {
            assert!(episode["passed"].is_null());
        } else {
            assert_eq!(episode["passed"], reason == "handoff", "{events:#?}");
            assert_eq!(episode["scores"][0]["gradingReceipt"]["passed"], true);
        }
        assert!(host.requests.try_recv().is_ok());
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn bound_progress_has_only_the_confirmed_episode_identity() {
    for accepted in [true, false] {
        let host = host(move |body| {
            if !accepted {
                return StatusCode::FORBIDDEN.into_response();
            }
            let reply = if body["turnIndex"] == 0 { "response" } else { "secondResponse" };
            Json(fixture()[reply].clone()).into_response()
        })
        .await;
        let mut req = request();
        req.required_capabilities.extend(["bound-stream/v1".into(), EPISODE_PROGRESS.into()]);
        req.attempt_id = Some(uuid::Uuid::new_v4().to_string());
        req.expected_engine_version = Some(env!("CARGO_PKG_VERSION").into());
        let rows = frames(execute(&host.state, req).await).await;
        if !accepted {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1]["event"], "run_error");
            continue;
        }
        assert_eq!(rows.len(), 6);
        let episode = &rows[4]["episode"];
        assert_eq!(episode["id"], fixture()["response"]["episodeId"]);
        for (i, row) in rows[1..4].iter().enumerate() {
            assert_eq!(row["event"], "episode_progress");
            assert_eq!(row["episode_id"], episode["id"]);
            assert_eq!(row["turns_completed"], i);
        }
    }
}

#[tokio::test]
async fn an_escaped_grant_cannot_be_echoed_in_an_episode() {
    let host = host(|_| {
        let mut receipt = fixture()["response"].clone();
        receipt["episodeId"] = json!(grant());
        receipt["termination"] = json!("handoff");
        let body = receipt.to_string().replace("run_demo.", r"run_demo\u002e");
        Response::new(Body::from(body))
    })
    .await;
    let rows = frames(execute(&host.state, request()).await).await;
    assert_eq!(rows[1]["event"], "run_error");
}

#[tokio::test]
async fn sends_only_the_current_user_message_and_preserves_tool_order_spend_and_terminal_failure() {
    let mut host = host(|input| {
        let reply = if input["turnIndex"] == 0 { "response" } else { "secondResponse" };
        Json(fixture()[reply].clone()).into_response()
    })
    .await;
    let events = frames(execute(&host.state, request()).await).await;
    assert_eq!(events.len(), 3, "{events:#?}");
    let fixture = fixture();
    assert_eq!(host.requests.try_recv().unwrap(), fixture["request"]);
    assert_eq!(host.requests.try_recv().unwrap(), fixture["secondRequest"]);
    assert!(host.requests.try_recv().is_err());
    let episode = &events[1]["episode"];
    let messages = episode["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5);
    assert_eq!(&messages[1..4], fixture["response"]["messages"].as_array().unwrap().as_slice());
    assert_eq!(messages[4]["content"], "And Wednesday?");
    assert_eq!(episode["id"], fixture["response"]["episodeId"]);
    assert_eq!(episode["turns"], 2);
    assert_eq!(episode["toolCalls"][0]["seq"], 0);
    assert_eq!(episode["toolCalls"][0]["execUs"], 1500);
    assert_eq!(episode["toolCalls"][0]["replaySource"], "recorded");
    assert_eq!(episode["toolCalls"][0]["argsMatched"], true);
    assert_eq!(episode["toolCalls"][1]["seq"], 1);
    assert_eq!(episode["toolCalls"][1]["replaySource"], "miss");
    assert_eq!(episode["termination"], "recording_miss");
    assert_eq!(episode["leftOutReason"], "recording_miss");
    assert_eq!(episode["status"], "failed");
    assert!(episode["passed"].is_null());
    assert_eq!(episode["scores"].as_array().unwrap().len(), 0);
    assert_eq!(episode["isolation"], "guaranteed");
    let metrics = &episode["metrics"];
    assert_eq!(metrics["toolCalls"], 2);
    assert_eq!(metrics["toolErrors"], 1);
    let role = &metrics["roles"]["target"];
    assert_eq!(role["calls"], 3);
    assert_eq!(role["inputTokens"], 89);
    assert_eq!(role["outputTokens"], 24);
    assert_eq!(role["cacheReadTokens"], 11);
    assert_eq!(role["cacheWriteTokens"], 1);
    assert_eq!(role["model"], "example-model");
    assert_eq!(role["costUsd"], metrics["targetCostUsd"]);
    assert!((metrics["targetCostUsd"].as_f64().unwrap() - 0.0035).abs() < 1e-12);
    assert_eq!(events[2]["report"]["total_cost_usd"], metrics["targetCostUsd"]);
    assert_eq!(events[2]["report"]["cache_hits"], 0);
    assert_eq!(events[2]["report"]["completed_episodes"], 1);
    assert!(host.state.active_cancels.lock().unwrap().token("run_demo").is_none());
}

#[tokio::test]
async fn observed_cost_is_separate_from_unknown_totals_and_only_emitted_on_request() {
    let cap = "target-turns/observed-cost-v1";
    for (turns, requested, observed) in [
        ([Some(0.3), None], false, None),
        ([Some(0.3), None], true, Some(0.3)),
        ([None, Some(0.05)], true, Some(0.05)),
        ([Some(0.0), None], true, Some(0.0)),
        ([None, None], true, None),
        ([Some(0.25), Some(0.25)], true, None),
    ] {
        let host = host(move |input| {
            let i = usize::from(input["turnIndex"] != 0);
            let mut reply = fixture()[["response", "secondResponse"][i]].clone();
            reply["cost_usd"] = json!(turns[i]);
            reply["usage"][0]["cost_usd"] = json!(turns[i]);
            Json(reply).into_response()
        })
        .await;
        let mut req = request();
        if requested {
            req.required_capabilities.push(cap.into());
        }
        let result = frames(execute(&host.state, req).await).await;
        let metrics = &result[1]["episode"]["metrics"];
        let total: Option<f64> = turns.iter().copied().sum();
        assert_eq!(metrics["targetCostUsd"], json!(total));
        assert_eq!(metrics["roles"]["target"]["costUsd"], json!(total));
        assert_eq!(metrics.get("observedTargetCostUsd").cloned(), observed.map(|amount| json!(amount)));
        assert_eq!(result[2]["report"]["total_cost_usd"], json!(turns.into_iter().flatten().sum::<f64>()));
    }
}

#[tokio::test]
async fn observed_cost_from_priced_components_does_not_make_the_total_known() {
    let host = host(|_| {
        let mut reply = fixture()["response"].clone();
        reply["cost_usd"] = JsonValue::Null;
        let mut unknown = reply["usage"][0].clone();
        unknown["model"] = json!("unpriced-model");
        unknown["cost_usd"] = JsonValue::Null;
        reply["usage"].as_array_mut().unwrap().push(unknown);
        Json(reply).into_response()
    })
    .await;
    let mut req = request();
    req.required_capabilities.push(crate::hosted_turn::OBSERVED_COST.into());
    req.spec.scenarios[0].max_turns = 1;
    req.spec.scenarios[0].assertions[0].check = AssertionSpec::MaxCostUsd { max: 1.0 };
    let events = frames(execute(&host.state, req).await).await;
    let episode = &events[1]["episode"];
    assert!(episode["passed"].is_null());
    assert!(episode["metrics"]["targetCostUsd"].is_null());
    assert_eq!(episode["metrics"]["unpricedModels"], json!(["unpriced-model"]));
    assert_eq!(episode["metrics"]["observedTargetCostUsd"], json!(0.0034));
    assert_eq!(events[2]["report"]["total_cost_usd"], json!(0.0034));
}

#[tokio::test]
async fn observed_cost_requires_an_enabled_fresh_target() {
    let cap = "target-turns/observed-cost-v1";
    assert!(!capabilities(&test_state()).contains(&cap));
    let mut host = host(|_| panic!("unexpected dispatch")).await;
    assert!(capabilities(&host.state).contains(&cap));
    let mut req = request();
    req.spec.target = Default::default();
    req.provider_api_keys.clear();
    req.required_capabilities = vec![cap.into(), "execution-contract/v1".into()];
    assert!(crate::hosted_turn::bind(&mut req, &host.state.hosted_turns).is_err());
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn distinguishes_a_capped_replay_from_a_completed_recording() {
    for (follow_ups, expected) in
        [(json!([]), "replay_completed"), (json!([{"nextUserMessage":"And Wednesday?"},{"nextUserMessage":"More?"}]), "max_turns")]
    {
        let mut host = host(|_| Json(fixture()["response"].clone()).into_response()).await;
        let mut req = request();
        let scenario = &mut req.spec.scenarios[0];
        scenario.max_turns = 1;
        scenario.follow_ups.clear();
        scenario.trace_seed = Some(
            serde_json::from_value(json!({
                "id":"seed_a", "mode":"replay", "recordedFollowUpTurns":follow_ups,
            }))
            .unwrap(),
        );
        let events = frames(execute(&host.state, req).await).await;
        let episode = &events[1]["episode"];
        assert_eq!(episode["termination"], expected);
        if expected == "max_turns" {
            assert!(episode["passed"].is_null());
        }
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn scores_trusted_facts_with_the_hosts_episode_identity_without_repricing() {
    let mut host = host(|_| {
        let mut reply = fixture()["response"].clone();
        reply["cost_usd"] = JsonValue::Null;
        reply["usage"][0]["cost_usd"] = JsonValue::Null;
        reply["tool_calls"][0]["plant_delivered"] = json!(true);
        reply["isolation"] = json!("verified");
        reply["overlay"] = json!(true);
        Json(reply).into_response()
    })
    .await;
    let mut req = request();
    req.spec.scenarios[0].max_turns = 1;
    let events = frames(execute(&host.state, req).await).await;
    let ep = &events[1]["episode"];
    assert_eq!(ep["passed"], true, "{events:#?}");
    assert_eq!(ep["termination"], "max_turns");
    assert_eq!(ep["scores"][0]["episodeId"], fixture()["response"]["episodeId"]);
    assert!(ep["metrics"]["targetCostUsd"].is_null());
    assert!(ep["metrics"]["roles"]["target"]["costUsd"].is_null());
    assert_eq!(ep["metrics"]["unpricedModels"], json!(["example-model"]));
    assert_eq!(ep["toolCalls"][0]["plantDelivered"], true);
    assert_eq!(ep["isolation"], "verified");
    assert_eq!(ep["overlay"], true);
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn refuses_unknown_outcomes_without_redirect_retry_or_trusted_results() {
    for status in [307, 400, 403, 409, 413, 429, 503] {
        let mut host = host(move |_| {
            Response::builder().status(status).header("location", "/v1/target/turn").body(Body::from("sensitive diagnostic")).unwrap()
        })
        .await;
        let events = frames(execute(&host.state, request()).await).await;
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["event"], "run_error");
        assert!(!events[1]["message"].as_str().unwrap().contains("sensitive"));
        assert!(host.requests.try_recv().is_ok());
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn refuses_malformed_or_stale_turns_without_paying_for_another() {
    for (pointer, value) in [
        ("/runId", json!("other")),
        ("/scenarioId", json!("other")),
        ("/variantId", json!("other")),
        ("/trialIndex", json!(1)),
        ("/turnIndex", json!(1)),
        ("/episodeId", json!("")),
        ("/messages/1/role", json!("system")),
        ("/messages/1/tool_call_id", json!("mismatch")),
        ("/cost_usd", json!(-0.1)),
        ("/usage/0/input_tokens", json!(1)),
        ("/usage/0/calls", json!(0)),
        ("/termination", json!("unknown")),
        ("/isolation", json!("unknown")),
        ("/reply", json!("not the delta")),
        ("/tool_calls/0/output", json!(grant())),
    ] {
        let mut host = host(move |_| {
            let mut reply = fixture()["response"].clone();
            *reply.pointer_mut(pointer).unwrap() = value.clone();
            Json(reply).into_response()
        })
        .await;
        let events = frames(execute(&host.state, request()).await).await;
        assert_eq!(events[1]["event"], "run_error", "{pointer}: {events:#?}");
        assert!(host.requests.try_recv().is_ok());
        assert!(host.requests.try_recv().is_err());
    }
    let mut host = host(|body| {
        let mut resp = fixture()["response"].clone();
        resp["turnIndex"] = body["turnIndex"].clone();
        if body["turnIndex"] == 1 {
            resp["episodeId"] = json!("other");
        }
        Json(resp).into_response()
    })
    .await;
    let events = frames(execute(&host.state, request()).await).await;
    assert_eq!(events[1]["event"], "run_error");
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["secondRequest"]);
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn bounds_slow_receipts_and_propagates_cancel() {
    for (cancel, budget) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut host = host(|_| Response::new(Body::from_stream(futures::stream::pending::<Result<String, std::io::Error>>()))).await;
        let mut req = request();
        if budget {
            req.required_capabilities.push(TARGET_BUDGET.into());
        }
        req.spec.turn_timeout_secs = Some(1);
        let response = execute(&host.state, req).await;
        let first = tokio::time::timeout(Duration::from_secs(2), host.requests.recv()).await.unwrap().unwrap();
        if budget {
            assert!(first.get("turnIndex").is_none());
        } else {
            assert_eq!(first, fixture()["request"]);
        }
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
            assert!(events[1]["message"].as_str().unwrap().contains("timed out"));
        }
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn preserves_each_target_termination_without_charging_or_grading_another_turn() {
    for reason in [
        "credit_exhausted",
        "needs_credentials",
        "target_unavailable",
        "client_limit",
        "spend_cap",
        "recording_miss",
        "write_call_limit",
        "engine_error",
        "handoff",
        "agent_error",
    ] {
        let mut host = host(move |_| {
            let mut reply = fixture()["response"].clone();
            reply["termination"] = json!(reason);
            Json(reply).into_response()
        })
        .await;
        let events = frames(execute(&host.state, request()).await).await;
        let episode = &events[1]["episode"];
        assert_eq!(episode["termination"], reason);
        assert_eq!(episode["metrics"]["targetCostUsd"], 0.0034);
        assert_eq!(episode["turns"], 1);
        match reason {
            "handoff" => assert_eq!(episode["passed"], true),
            "agent_error" => assert_eq!(episode["passed"], false),
            _ => {
                assert!(episode["passed"].is_null());
                assert_eq!(episode["status"], "failed");
                assert_eq!(episode["leftOutReason"], reason);
            }
        }
        assert!(host.requests.try_recv().is_ok());
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn preserves_stub_evidence_and_blocks_fictitious_passes() {
    let host = host(|_| {
        let mut reply = fixture()["response"].clone();
        reply["tool_calls"][0]["stubbed"] = json!(true);
        reply["tool_calls"][0]["replay_source"] = json!("static");
        Json(reply).into_response()
    })
    .await;
    let mut req = request();
    req.spec.scenarios[0].max_turns = 1;
    let events = frames(execute(&host.state, req).await).await;
    let ep = &events[1]["episode"];
    assert_eq!(ep["toolCalls"][0]["stubbed"], true);
    assert_eq!(ep["metrics"]["noToolData"], true);
    assert_eq!(ep["leftOutReason"], "no_tool_data");
    assert!(ep["passed"].is_null());
}

#[tokio::test]
async fn last_target_spend_cap_stops_the_run_only_for_run_scope() {
    for run_scope in [true, false] {
        let host = host(|_| {
            let mut reply = fixture()["response"].clone();
            reply["termination"] = json!("spend_cap");
            Json(reply).into_response()
        })
        .await;
        let mut req = request();
        if run_scope {
            req.spec.budget_usd = 0.0034;
        } else {
            req.spec.episode_budget_usd = 0.0034;
        }
        let events = frames(execute(&host.state, req).await).await;
        assert_eq!(events[1]["episode"]["termination"], "spend_cap");
        assert_eq!(events[2]["termination"], if run_scope { "budget_exhausted" } else { "completed" });
    }
}

#[tokio::test]
async fn preserves_fractional_prices_multiple_models_and_exact_budget_boundary() {
    let mut host = host(|_| {
        let mut reply = fixture()["response"].clone();
        reply["cost_usd"] = json!(0.003_400_000_000_000_000_2);
        let mut extra = reply["usage"][0].clone();
        extra["model"] = json!("other");
        extra["cost_usd"] = json!(0);
        reply["usage"].as_array_mut().unwrap().push(extra);
        Json(reply).into_response()
    })
    .await;
    let mut req = request();
    req.spec.episode_budget_usd = 0.0034;
    let events = frames(execute(&host.state, req).await).await;
    let ep = &events[1]["episode"];
    assert_eq!(ep["termination"], "spend_cap");
    assert_eq!(ep["metrics"]["roles"]["target"]["calls"], 4);
    assert!(ep["metrics"]["roles"]["target"].get("model").is_none());
    assert_eq!(ep["metrics"]["targetCostUsd"].as_f64().unwrap(), 0.003_400_000_000_000_000_2);
    assert!(host.requests.try_recv().is_ok());
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn rejects_incomplete_receipts_and_untrusted_claims_of_success() {
    for field in [
        "cost_usd",
        "termination",
        "usage",
        "tool_calls",
        "overlay",
        "isolation",
        "reply",
        "messages",
        "max_turns",
        "replay_completed",
        "goal_met",
    ] {
        let host = host(move |_| {
            let mut reply = fixture()["response"].clone();
            if reply.as_object_mut().unwrap().remove(field).is_none() {
                reply["termination"] = json!(field);
            }
            Json(reply).into_response()
        })
        .await;
        let events = frames(execute(&host.state, request()).await).await;
        assert_eq!(events[1]["event"], "run_error", "unexpected acceptance of {field}");
    }
}

#[tokio::test]
async fn frozen_users_require_separate_negotiation_before_any_turn() {
    let mut host = host(|_| StatusCode::FORBIDDEN.into_response()).await;
    let mut req = request();
    let mut spec = serde_json::to_value(&req.spec).unwrap();
    spec["scenarios"][0]["frozen_user"] = json!({"mode":"fused", "generate_opening":false, "hold_open_questions":true});
    req.spec = serde_json::from_value(spec).unwrap();
    let response = execute(&host.state, req).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(host.state.total_runs.load(Ordering::Relaxed), 0);
    assert!(host.requests.try_recv().is_err());
}
