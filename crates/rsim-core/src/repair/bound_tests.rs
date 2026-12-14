use super::*;
use crate::inference::InferenceGrant;
use crate::scheduler::{HostedBindings, RunOptions, execute_run_streaming_with_bindings};
use axum::Json;
use axum::routing::post;
use sha2::{Digest, Sha256};

fn fixture(closed: bool) -> (RunSpec, Value) {
    ended(if closed { FrozenTermination::GoalMet } else { FrozenTermination::MaxTurns }, closed)
}

fn ended(termination: FrozenTermination, closed: bool) -> (RunSpec, Value) {
    let spec: RunSpec = serde_json::from_value(json!({
        "name":"Library","trials":2,"concurrency":1,"strategy":"full",
        "budget_usd":0.05,"episode_budget_usd":0.01,"world":{},
        "target":{"kind":"hosted_turn"},
        "llm":{"kind":"mock"},
        "variants":[{"id":"a","name":"reader","system_prompt":""}],
        "scenarios":[{
            "id":"s","name":"hours","persona":"reader","goal":"check hours","opening_message":"","max_turns":(if closed { 2 } else { 1 }),
            "frozen_user":{"mode":"reply","generate_opening":true,"hold_open_questions":false},
            "frozen_grading":{"version":"frozen-grading/v1","accepted_terminations":[termination],
                "checks":[{"id":"answer","rule":{"kind":"judge","role":"criterion","per_call_limit_usd":0.002,
                "routes":{"a":{"primary":"reader","retry":"backup"}}}},
                {"id":"goal","rule":{"kind":"judge","role":"goal","per_call_limit_usd":0.002,
                "routes":{"a":{"primary":"check","retry":"backup"}}}}]}
        }]
    }))
    .unwrap();
    let mut messages = json!([{"role":"user","content":"When?"},{"role":"assistant","content":"Noon."}]);
    if closed {
        messages.as_array_mut().unwrap().push(json!({"role":"user","content":"Got it."}));
    }
    let facts = FrozenFacts { tokens: 45, elapsed_ms: 89, cost_usd: 0.001 };
    let binding = hex::encode(Sha256::digest(
        serde_json::to_vec(&(
            "job",
            "a",
            "s",
            1,
            spec.scenarios[0].frozen_grading.as_ref().unwrap(),
            termination,
            &messages,
            json!([]),
            1,
            &facts,
        ))
        .unwrap(),
    ));
    let cell = json!({"action":"regrade","variantId":"a","scenarioId":"s","trialIndex":1,
        "receiptId":Uuid::new_v4().to_string(),"turns":1,"termination":termination,"messages":messages,
        "frozen":{"binding":binding,"facts":facts,"spentUsd":0.002}});
    (spec, cell)
}

#[test]
fn regrade_identity_must_be_unique_and_match_the_frozen_history() {
    let (spec, cell) = fixture(false);
    let check = |cells: Value| serde_json::from_value::<RepairBatch>(json!({"cells":cells})).unwrap().validate_for_run(&spec, "job");
    check(json!([cell])).unwrap();
    let original: RepairBatch = serde_json::from_value(json!({"cells":[cell]})).unwrap();
    assert!(original.validate_for_run(&spec, "other").is_err());
    assert!(original.validate(&spec).is_err());
    let mut another = cell.clone();
    another["trialIndex"] = json!(0);
    assert!(check(json!([cell, another])).unwrap_err().to_string().contains("duplicate"));
    for (field, value) in [
        ("/receiptId", json!(null)),
        ("/receiptId", json!("plain")),
        ("/receiptId", json!(Uuid::nil().to_string())),
        ("/messages/0/content", json!("Changed opening.")),
        ("/frozen/facts/tokens", json!(99)),
        ("/frozen/facts/elapsedMs", json!(1)),
        ("/frozen/facts/costUsd", json!(0.0002)),
        ("/frozen/spentUsd", json!(0.0009)),
        ("/frozen/binding", json!("b".repeat(64))),
        ("/frozen", json!(null)),
    ] {
        let mut invalid = cell.clone();
        *invalid.pointer_mut(field).unwrap() = value;
        assert!(check(json!([invalid])).is_err(), "{field}");
    }
    assert!(check(json!([cell,{"action":"replay","variantId":"a","scenarioId":"s","trialIndex":0}])).is_err());
}

#[test]
fn hosted_regrades_preserve_the_recorded_end_without_inventing_replay_evidence() {
    use FrozenTermination::{AgentError, Deadline, GaveUp, GoalMet, Handoff, MaxTurns, ReplayCompleted, Stalled};
    for end in [GoalMet, GaveUp, Handoff, Stalled, Deadline, AgentError, MaxTurns, ReplayCompleted] {
        for closing in [true, false] {
            let (spec, cell) = ended(end, closing);
            let batch: RepairBatch = serde_json::from_value(json!({"cells":[cell]})).unwrap();
            let accepted = end != ReplayCompleted && (!closing || matches!(end, GoalMet | GaveUp));
            assert_eq!(batch.validate_for_run(&spec, "job").is_ok(), accepted, "{end:?} with closing user: {closing}");
        }
    }
}

#[test]
fn a_closing_user_is_bound_but_never_counted_as_an_extra_target_turn() {
    let (spec, cell) = fixture(true);
    let check = |input: &Value| serde_json::from_value::<RepairBatch>(json!({"cells":[input]})).unwrap().validate_for_run(&spec, "job");
    check(&cell).unwrap();
    for (path, bad) in [
        ("/termination", json!("max_turns")),
        ("/messages/2/role", json!("assistant")),
        ("/messages/2/content", json!("   ")),
        ("/messages/2/content", json!("Changed.")),
        ("/turns", json!(2)),
    ] {
        let mut changed = cell.clone();
        *changed.pointer_mut(path).unwrap() = bad;
        assert!(check(&changed).is_err());
    }
    let mut truncated = cell;
    truncated["messages"].as_array_mut().unwrap().pop();
    assert!(check(&truncated).is_err());
}

#[test]
fn a_prior_conversation_limit_is_never_replaced_by_the_run_ceiling() {
    let (spec, mut cell) = fixture(false);
    let check = |input: &Value| serde_json::from_value::<RepairBatch>(json!({"cells":[input]})).unwrap().validate_for_run(&spec, "job");
    for bad in [0, 1999, 2000, 10001] {
        cell["frozen"]["episodeLimitMicrousd"] = json!(bad);
        assert!(check(&cell).is_err());
    }
    let mut rounded = cell.clone();
    rounded["frozen"]["spentUsd"] = json!(0.0020004);
    rounded["frozen"]["episodeLimitMicrousd"] = json!(2001);
    assert!(check(&rounded).is_err());
    rounded["frozen"]["episodeLimitMicrousd"] = json!(2002);
    check(&rounded).unwrap();
    let mut narrower = spec.clone();
    narrower.episode_budget_usd = 0.0020019;
    let batch: RepairBatch = serde_json::from_value(json!({"cells":[rounded]})).unwrap();
    assert!(batch.validate_for_run(&narrower, "job").is_err());
    cell["frozen"]["episodeLimitMicrousd"] = json!(4000);
    check(&cell).unwrap();
    let (_, plain) = fixture(false);
    let mixed: RepairBatch = serde_json::from_value(json!({"cells":[cell,plain]})).unwrap();
    assert!(mixed.validate_for_run(&spec, "job").unwrap_err().to_string().contains("every bound cell"));
}

fn judge_endpoint() -> (axum::Router, tokio::sync::mpsc::UnboundedReceiver<Value>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let router = axum::Router::new().route(
        "/v1/judge",
        post(move |Json(body): Json<Value>| {
            tx.send(body.clone()).unwrap();
            async move {
                (
                    [("x-runtype-cost-microusd", "200")],
                    Json(json!({
                        "requestId":body["requestId"],"requestedModel":body["model"],"modelUsed":body["model"],
                        "usage":{"inputTokens":12,"outputTokens":3,"durationMs":4,"costUsd":0.0002},
                        "outcome":{"kind":"verdict","verdict":"pass","reasoning":"Verified","promptVersion":1,"evidence":[]}
                    })),
                )
            }
        }),
    );
    (router, rx)
}

fn run_options(output_dir: std::path::PathBuf) -> RunOptions {
    RunOptions {
        use_cache: false,
        save_simpacks: false,
        quiet: true,
        spec_dir: None,
        output_dir,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    }
}

fn assert_first_judge_requests(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Value>, cell: &Value) {
    for model in ["reader", "check"] {
        let request = rx.try_recv().unwrap();
        assert_eq!(request["model"], model);
        assert_eq!(request["episodeId"], cell["receiptId"]);
        assert_eq!(request["trialIndex"], 1);
        assert_eq!(request["messages"], json!([]));
        assert_eq!(request["toolCalls"], json!([]));
    }
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn only_the_authorized_judge_receives_the_fresh_identity() {
    let (spec, cell) = fixture(true);
    let (router, mut rx) = judge_endpoint();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let grant = || {
        let mut grant = InferenceGrant::new("local-only").unwrap();
        grant.loopback = Some(address);
        Some(grant)
    };
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let opts = run_options(dir.path().to_owned());
    let run = |cell: &Value, inference| {
        let batch = serde_json::from_value(json!({"cells":[cell]})).unwrap();
        execute_run_streaming_with_bindings(
            &spec,
            &opts,
            Some("job".into()),
            None,
            HashMap::new(),
            &[],
            HostedBindings { repair: Some(batch), inference, ..Default::default() },
        )
    };
    let at_limit = |limit| {
        let mut selected = cell.clone();
        selected["frozen"]["episodeLimitMicrousd"] = json!(limit);
        selected
    };
    assert!(run(&at_limit(4000), None).await.is_err());
    let denied = run(&at_limit(3999), grant()).await.unwrap();
    assert_eq!(denied.records[0].judge_calls, 0);
    assert_eq!(denied.records[0].cost_usd, 0.0);
    assert!(rx.try_recv().is_err());
    let mut fractional = at_limit(4000);
    fractional["frozen"]["spentUsd"] = json!(0.0020004);
    let not_affordable = run(&fractional, grant()).await.unwrap();
    assert_eq!(not_affordable.records[0].judge_calls, 0);
    assert_eq!(not_affordable.records[0].cost_usd, 0.0);
    assert!(rx.try_recv().is_err());
    let partial = run(&at_limit(4000), grant()).await.unwrap();
    assert_eq!(partial.records[0].judge_calls, 1);
    assert_eq!(partial.records[0].cost_usd, 0.0002);
    assert!(!partial.records[0].grade.passed);
    assert_eq!(rx.try_recv().unwrap()["model"], "reader");
    assert!(rx.try_recv().is_err());
    let result = run(&at_limit(4200), grant()).await.unwrap();
    assert_eq!(result.records.len(), 1);
    let episode = &result.records[0];
    assert!(episode.grade.passed);
    assert_eq!(episode.episode_id, cell["receiptId"]);
    assert_eq!(episode.final_messages, cell["messages"].as_array().unwrap().to_owned());
    assert_eq!((episode.cost_usd, episode.target_cost_usd, episode.simulator_cost_usd), (0.0004, Some(0.0), 0.0));
    assert_eq!(result.report.target_boot_ms, 0);
    assert_first_judge_requests(&mut rx, &cell);

    let receipts = &episode.grade.frozen.as_ref().unwrap().receipts;
    let mut retry = cell.clone();
    retry["receiptId"] = json!(Uuid::new_v4().to_string());
    retry["frozen"]["retained"] = json!([receipts[0]]);
    retry["frozen"]["spentUsd"] = json!(0.0024);

    for (path, changed) in [
        ("/frozen/retained/0/facts/tokens", json!(7)),
        ("/frozen/retained/0/attempts/0/requestedModel", json!("unlisted")),
        ("/frozen/retained", json!([receipts[0], receipts[0]])),
        ("/frozen/retained", json!(receipts)),
        ("/frozen/spentUsd", json!(0.001)),
    ] {
        let mut invalid = retry.clone();
        *invalid.pointer_mut(path).unwrap() = changed;
        assert!(run(&invalid, grant()).await.is_err(), "{path}");
    }
    let mut forged = retry.clone();
    forged["frozen"]["retained"][0]["stateCounts"] = json!([1]);
    assert!(run(&forged, grant()).await.is_err());
    assert!(rx.try_recv().is_err());
    let mut capped = retry.clone();
    capped["frozen"]["spentUsd"] = json!(0.0099);
    let denied = run(&capped, grant()).await.unwrap();
    assert_eq!(denied.records.len(), 1);
    assert_eq!(denied.records[0].cost_usd, 0.0);
    assert!(!denied.records[0].grade.passed);
    assert!(rx.try_recv().is_err());
    let retried = run(&retry, grant()).await.unwrap();
    let record = &retried.records[0];
    let rows = &record.grade.frozen.as_ref().unwrap().receipts;
    assert!(rows[0].retained && !rows[1].retained);
    assert_eq!(rows[0].binding, receipts[0].binding);
    assert_eq!(record.cost_usd, 0.0002);
    assert_eq!(record.episode_id, retry["receiptId"]);
    let remaining = rx.try_recv().unwrap();
    assert_eq!(remaining["model"], "check");
    assert_eq!(remaining["episodeId"], retry["receiptId"]);
    assert!(rx.try_recv().is_err());
    server.abort();
}
