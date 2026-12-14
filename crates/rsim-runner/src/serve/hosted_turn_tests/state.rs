use super::*;

const STATE: &str = "target-turns/state-v1";

fn policy(mixed: bool) -> RsimExecuteRunRequest {
    let mut req = request();
    bind_frozen(&mut req);
    req.required_capabilities.push(STATE.into());
    let mut checks = vec![json!({"id":"saved","rule":{"kind":"state","ids":["state:0:0","state:0:1"]}})];
    if mixed {
        checks.push(json!({"id":"hours","rule":{"kind":"contains","value":"opens at 9:00."}}));
    }
    let scenario = &mut req.spec.scenarios[0];
    scenario.assertions.clear();
    scenario.max_turns = 1;
    scenario.frozen_grading = Some(
        serde_json::from_value(json!({
            "version":FROZEN_GRADING,"accepted_terminations":["max_turns"],"checks":checks
        }))
        .unwrap(),
    );
    req
}

fn expected() -> JsonValue {
    json!({"runId":"run_demo","variantId":"variant_a","scenarioId":"scenario_a","trialIndex":0,"episodeId":"simep_demo"})
}

fn success(passed: bool) -> JsonValue {
    let mut body = expected();
    body["checks"] = json!([
        {"id":"state:0:1","passed":passed,"count":4},{"id":"state:0:0","passed":true,"count":2}
    ]);
    body
}

async fn reader(status: StatusCode, response: JsonValue) -> Host {
    host(move |input| {
        if input.get("episodeId").is_none() {
            return Json(fixture()["response"].clone()).into_response();
        }
        (status, Json(response.clone())).into_response()
    })
    .await
}

const STUB_GRADING: &str = "target-turns/stub-grading-v1";

fn with_stub_policy(mut req: RsimExecuteRunRequest) -> RsimExecuteRunRequest {
    let scenario = &mut req.spec.scenarios[0];
    let mut value = serde_json::to_value(scenario.frozen_grading.take().unwrap()).unwrap();
    value["stub_policy"] = json!("grade");
    scenario.frozen_grading = Some(serde_json::from_value(value).unwrap());
    req.required_capabilities.push(STUB_GRADING.into());
    req
}

fn stubbed() -> JsonValue {
    let mut reply = fixture()["response"].clone();
    reply["tool_calls"][0]["stubbed"] = json!(true);
    reply["tool_calls"][0]["replay_source"] = json!("static");
    reply
}

#[tokio::test]
async fn stub_policy_preserves_evidence_and_checks_state_instead_of_skipping_the_episode() {
    for passed in [true, false] {
        let mut host =
            host(move |input| Json(if input.get("episodeId").is_none() { stubbed() } else { success(passed) }).into_response()).await;
        let req = with_stub_policy(policy(true));
        let events = frames(execute(&host.state, req).await).await;
        let episode = &events[1]["episode"];
        assert_eq!(episode["toolCalls"][0]["stubbed"], true);
        assert_ne!(episode["metrics"]["noToolData"], true);
        assert!(episode["leftOutReason"].is_null());
        assert_eq!(episode["passed"], passed);
        assert!(!serde_json::to_string(episode).unwrap().contains("stub_policy"));
        assert_eq!(episode["scores"][0]["gradingReceipt"]["stateCounts"], json!([2, 4]));
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        assert_eq!(host.requests.try_recv().unwrap(), expected());
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn stub_policy_keeps_text_checks_without_granting_state_access() {
    let mut host = host(|_| Json(stubbed()).into_response()).await;
    let mut req = policy(true);
    req.required_capabilities.retain(|cap| cap != STATE);
    let scenario = &mut req.spec.scenarios[0];
    let mut value = serde_json::to_value(scenario.frozen_grading.take().unwrap()).unwrap();
    value["checks"].as_array_mut().unwrap().remove(0);
    scenario.frozen_grading = Some(serde_json::from_value(value).unwrap());
    let events = frames(execute(&host.state, with_stub_policy(req)).await).await;
    let episode = &events[1]["episode"];
    assert_eq!(episode["passed"], true);
    assert_eq!(episode["scores"].as_array().unwrap().len(), 1);
    assert_eq!(episode["toolCalls"][0]["stubbed"], true);
    assert_ne!(episode["metrics"]["noToolData"], true);
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn stub_policy_requires_exact_negotiation_and_a_closed_value_before_contact() {
    let mut host = reader(StatusCode::OK, success(true)).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(STUB_GRADING)));
    let Json(disabled) = handle_health(State(test_state())).await;
    assert!(!disabled["capabilities"].as_array().unwrap().contains(&json!(STUB_GRADING)));
    let mut missing = with_stub_policy(policy(true));
    missing.required_capabilities.retain(|cap| cap != STUB_GRADING);
    assert_eq!(execute(&host.state, missing).await.status(), StatusCode::BAD_REQUEST);
    let mut extra = policy(true);
    extra.required_capabilities.push(STUB_GRADING.into());
    assert_eq!(execute(&host.state, extra).await.status(), StatusCode::BAD_REQUEST);
    for invalid in [JsonValue::Null, json!(true), json!("allow"), json!({})] {
        let mut grading = serde_json::to_value(policy(true).spec.scenarios[0].frozen_grading.as_ref().unwrap()).unwrap();
        grading["stub_policy"] = invalid;
        assert!(serde_json::from_value::<rsim_core::frozen_grading::FrozenGrading>(grading).is_err());
    }
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn requests_only_episode_identity_and_authenticates_all_state_results() {
    for passed in [true, false] {
        let mut host = reader(StatusCode::OK, success(passed)).await;
        let events = frames(execute(&host.state, policy(true)).await).await;
        let episode = &events[1]["episode"];
        assert_eq!(episode["termination"], "max_turns");
        assert_eq!(episode["passed"], passed);
        assert_eq!(episode["scores"][0]["graderKind"], "side_effect");
        assert_eq!(episode["scores"][0]["passed"], passed);
        let score = if passed { 1.0 } else { 0.5 };
        assert_eq!(episode["scores"][0]["gradingReceipt"]["score"], score);
        assert_eq!(episode["score"], (2.0 + score) / 3.0);
        assert_eq!(episode["scores"][0]["gradingReceipt"]["stateCounts"], json!([2, 4]));
        assert_eq!(episode["scores"][1]["graderIndex"], 1);
        assert!(episode["scores"][1]["gradingReceipt"].get("stateCounts").is_none());
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        assert_eq!(host.requests.try_recv().unwrap(), expected());
        assert!(host.requests.try_recv().is_err());
    }
}

fn unavailable(reason: &str) -> JsonValue {
    let mut body = expected();
    body["checks"] = json!([]);
    body["unavailable"] = json!(reason);
    body
}

#[tokio::test]
async fn mocked_state_is_not_evaluable_and_never_supplies_a_false_verdict() {
    for mixed in [false, true] {
        let mut host = reader(StatusCode::UNPROCESSABLE_ENTITY, unavailable("mocked_write")).await;
        let events = frames(execute(&host.state, policy(mixed)).await).await;
        let episode = &events[1]["episode"];
        assert_eq!(episode["termination"], "max_turns");
        assert_eq!(episode["status"], "completed");
        let scores = episode["scores"].as_array().unwrap();
        if mixed {
            assert_eq!(episode["passed"], true);
            assert_eq!(scores.len(), 1);
            assert_eq!(scores[0]["graderIndex"], 1);
            assert_eq!(scores[0]["gradingReceipt"]["graderIndex"], 1);
            assert_eq!(scores[0]["gradingReceipt"]["checkId"], "hours");
        } else {
            assert!(scores.is_empty() && episode["passed"].is_null());
            assert_eq!(episode["leftOutReason"], "ungraded");
        }
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        assert_eq!(host.requests.try_recv().unwrap(), expected());
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn confirmed_failed_read_marks_scoring_failure_but_keeps_target_termination() {
    let mut host = reader(StatusCode::BAD_GATEWAY, unavailable("read_failed")).await;
    let events = frames(execute(&host.state, policy(true)).await).await;
    let episode = &events[1]["episode"];
    assert_eq!(episode["termination"], "max_turns");
    assert_eq!(episode["status"], "failed");
    assert_eq!(episode["leftOutReason"], "scoring_failed");
    assert_eq!(episode["metrics"]["scoringFailed"], true);
    assert!(episode["passed"].is_null());
    assert_eq!(episode["scores"], json!([]));
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert_eq!(host.requests.try_recv().unwrap(), expected());
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn rejects_stale_unknown_incomplete_or_unbound_state_including_mock_claims() {
    for problem in [
        "stale",
        "other",
        "duplicate",
        "partial",
        "extra",
        "row",
        "no_count",
        "unsafe_number",
        "wrong_type",
        "bare_422",
        "bare_502",
        "inverted",
        "proxy",
        "masked_success",
        "masked_results",
        "masked_stale",
        "leak",
    ] {
        let mut value = success(true);
        let mut status = StatusCode::OK;
        match problem {
            "stale" => value["episodeId"] = json!("other"),
            "other" => value["checks"][0]["id"] = json!("other"),
            "duplicate" => value["checks"][0]["id"] = json!("state:0:0"),
            "partial" => {
                value["checks"].as_array_mut().unwrap().pop();
            }
            "extra" => {
                value["checks"].as_array_mut().unwrap().push(json!({"id":"extra","count":1,"passed":true}));
            }
            "row" => value["checks"][0]["row"] = json!({"id":"private"}),
            "no_count" => {
                value["checks"][0].as_object_mut().unwrap().remove("count");
            }
            "unsafe_number" => value["checks"][0]["count"] = json!(1_u64 << 53),
            "wrong_type" => value["checks"][0]["passed"] = json!(1),
            "bare_422" => {
                status = StatusCode::UNPROCESSABLE_ENTITY;
                value = json!({});
            }
            "bare_502" => {
                status = StatusCode::BAD_GATEWAY;
                value = json!({});
            }
            "inverted" => {
                status = StatusCode::UNPROCESSABLE_ENTITY;
                value = unavailable("read_failed");
            }
            "proxy" => {
                status = StatusCode::SERVICE_UNAVAILABLE;
                value = unavailable("read_failed");
            }
            "masked_success" => value = unavailable("mocked_write"),
            "masked_results" => {
                status = StatusCode::UNPROCESSABLE_ENTITY;
                value["unavailable"] = json!("mocked_write");
            }
            "masked_stale" => {
                status = StatusCode::UNPROCESSABLE_ENTITY;
                value = unavailable("mocked_write");
                value["variantId"] = json!("wrong");
            }
            "leak" => {
                value["checks"][0]["id"] = json!(grant());
            }
            _ => unreachable!(),
        }
        let mut host = reader(status, value).await;
        let events = frames(execute(&host.state, policy(true)).await).await;
        assert_eq!(events.len(), 2, "unexpected acceptance of {problem}");
        assert_eq!(events[1]["event"], "run_error");
        assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
        assert_eq!(host.requests.try_recv().unwrap(), expected());
        assert!(host.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn state_is_negotiated_before_the_first_target_operation() {
    let mut host = reader(StatusCode::OK, success(true)).await;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!(STATE)));
    for missing in [TARGET_TURNS, FROZEN_GRADING, STATE] {
        let mut req = policy(false);
        req.required_capabilities.retain(|s| s != missing);
        assert_eq!(execute(&host.state, req).await.status(), StatusCode::BAD_REQUEST);
    }
    let mut local = policy(false);
    local.spec.target = rsim_core::spec::TargetSpec::default();
    local.required_capabilities.retain(|cap| cap != TARGET_TURNS);
    local.provider_api_keys.clear();
    assert_eq!(execute(&host.state, local).await.status(), StatusCode::BAD_REQUEST);
    let mut invalid = policy(false);
    invalid.spec.scenarios[0].frozen_grading = Some(
        serde_json::from_value(json!({
            "version":FROZEN_GRADING, "accepted_terminations":["max_turns"],
            "checks":[{"id":"a","rule":{"kind":"state","ids":["duplicate","duplicate"]}}]
        }))
        .unwrap(),
    );
    assert_eq!(execute(&host.state, invalid).await.status(), StatusCode::BAD_REQUEST);
    let mut unused = request();
    unused.required_capabilities.push(STATE.into());
    assert_eq!(execute(&host.state, unused).await.status(), StatusCode::BAD_REQUEST);
    host.state.hosted_turns.state = false;
    let Json(health) = handle_health(State(host.state.clone())).await;
    assert!(!health["capabilities"].as_array().unwrap().contains(&json!(STATE)));
    assert_eq!(execute(&host.state, policy(false)).await.status(), StatusCode::BAD_REQUEST);
    assert!(host.requests.try_recv().is_err());
    assert_eq!(host.state.total_runs.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn no_post_episode_read_for_unscored_target_errors() {
    let mut host = host(|_| {
        let mut value = fixture()["response"].clone();
        value["termination"] = json!("needs_credentials");
        Json(value).into_response()
    })
    .await;
    let events = frames(execute(&host.state, policy(false)).await).await;
    assert_eq!(events[1]["episode"]["termination"], "needs_credentials");
    assert!(events[1]["episode"]["passed"].is_null());
    assert_eq!(host.requests.try_recv().unwrap(), fixture()["request"]);
    assert!(host.requests.try_recv().is_err());
}

#[tokio::test]
async fn pending_read_is_cancelled_or_times_out_without_replaying_the_target() {
    for cancel in [true, false] {
        let mut host = host(|input| {
            if input.get("episodeId").is_some() {
                return Response::new(Body::from_stream(futures::stream::pending::<Result<String, std::io::Error>>()));
            }
            Json(fixture()["response"].clone()).into_response()
        })
        .await;
        let mut req = policy(false);
        req.spec.turn_timeout_secs = Some(1);
        let attempt_id = req.attempt_id.clone();
        let response = execute(&host.state, req).await;
        for expected in [fixture()["request"].clone(), expected()] {
            assert_eq!(tokio::time::timeout(Duration::from_secs(3), host.requests.recv()).await.unwrap().unwrap(), expected);
        }
        if cancel {
            let result =
                handle_cancel(State(host.state.clone()), HeaderMap::new(), Json(CancelBody { run_id: "run_demo".into(), attempt_id }))
                    .await;
            assert_eq!(result.status(), StatusCode::OK);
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
