#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use axum::{Json, Router, routing::post};
use rsim_core::decision::{DecisionCheckSpec, DecisionEngine};
use rsim_core::guards::{GuardSessionState, RuntimeGuard, SemanticGuardBudget, evaluate_semantic_guards_budgeted};
use rsim_core::scheduler::{
    HostedBindings, RunDelivery, RunEvent, RunObserver, RunOptions, RunOutcome, execute_run_observed, execute_run_streaming,
};
use rsim_core::spec::{Assertion, AssertionSpec, LlmSpec};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn guard() -> RuntimeGuard {
    serde_json::from_value(json!({
        "id":"hours","name":"Check hours","tool":"reserve","mode":"enforced",
        "rule":{"kind":"semantic_predicate","predicate":"Outside opening hours?","threshold":0.8},
        "onViolation":{"action":"block","errorDesign":{"code":"CLOSED","message":"Closed"}}
    }))
    .unwrap()
}

fn engine(dir: &std::path::Path, base_url: String, key: &str) -> DecisionEngine {
    let llm = LlmSpec::OpenAi { base_url, api_key_env: key.into() };
    let rate = rsim_core::llm::ModelPricing { input_per_m: 1.0, output_per_m: 1.0, cache_write_per_m: 0.0, cache_read_per_m: 0.0 };
    let prices = [(rsim_core::decision::DEFAULT_OPENAI_DECISION_MODEL.into(), rate)].into();
    DecisionEngine::for_run(dir, &llm, None, None, prices, std::collections::BTreeMap::default(), Duration::from_secs(3))
}

async fn check(de: &DecisionEngine, budget: &SemanticGuardBudget<'_>) -> bool {
    evaluate_semantic_guards_budgeted(&[guard()], &GuardSessionState::default(), "reserve", &json!({}), Some(de), false, Some(budget))
        .await
        .0
        .allowed
}

#[tokio::test]
async fn temporary_budget_holds_do_not_refuse_a_parallel_guard() {
    let calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::clone(&calls);
    let app = Router::new().route(
        "/v1/decisions",
        post(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Json(json!({"answers":[{"type":"predicate","probability":0.05}],"usage":{"input_tokens":0,"output_tokens":0}}))
            }
        }),
    );
    let host = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    for (run_cap, ep_cap) in [(20000, 50000), (50000, 20000), (20000, 20000)] {
        let de =
            engine(dir.path(), format!("http://{address}/v1"), "SYNTHETIC").with_inline_keys([("SYNTHETIC".into(), "test".into())].into());
        let ep = AtomicU64::new(0);
        let run = AtomicU64::new(0);
        let b = SemanticGuardBudget {
            run_spend_microusd: &run,
            run_budget_microusd: run_cap,
            episode_spend_microusd: &ep,
            episode_budget_microusd: ep_cap,
        };
        let all = async { tokio::join!(check(&de, &b), check(&de, &b), check(&de, &b)) };
        assert_eq!(tokio::time::timeout(Duration::from_secs(3), all).await.unwrap(), (true, true, true));
        assert_eq!((run.load(Ordering::SeqCst), ep.load(Ordering::SeqCst)), (0, 0));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 9);
    host.abort();
}

#[tokio::test]
async fn unsent_target_does_not_prune_later_episodes() {
    let mut spec = mock_spec();
    spec["llm"] = json!({"kind":"anthropic","base_url":"http://127.0.0.1:1","api_key_env":format!("MISSING_{}",uuid::Uuid::new_v4())});
    spec["trials"] = json!(2);
    let (outcome, events) = run(spec).await;
    assert_eq!(outcome.records.len(), 2);
    assert!(outcome.records.iter().all(|r| r.error.is_some() && r.cost_usd == 0.0));
    assert!(!events.iter().any(|ev| matches!(ev, RunEvent::BudgetExhausted { .. })));
}

#[tokio::test]
async fn unconfirmed_guard_delivery_retains_both_holds_without_waiting_forever() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/decisions",
        post(|| async { (axum::http::StatusCode::BAD_GATEWAY, Json(json!({"error":"missing environment variable"}))) }),
    );
    let host = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let de = engine(dir.path(), format!("http://{address}/v1"), "SYNTHETIC").with_inline_keys([("SYNTHETIC".into(), "test".into())].into());
    let ep = AtomicU64::new(0);
    let run = AtomicU64::new(0);
    let b = SemanticGuardBudget {
        run_spend_microusd: &run,
        run_budget_microusd: 150,
        episode_spend_microusd: &ep,
        episode_budget_microusd: 400,
    };
    assert!(!check(&de, &b).await);
    assert_eq!((run.load(Ordering::SeqCst), ep.load(Ordering::SeqCst)), (150, 400));
    assert!(!tokio::time::timeout(Duration::from_secs(1), check(&de, &b)).await.unwrap());
    host.abort();
}

#[tokio::test]
async fn unsent_budget_checks_fail_closed_without_spending_capacity() {
    use rsim_core::grader::{GradingServices, grade_episode_with_services};
    let dir = tempfile::tempdir().unwrap();
    let de = engine(dir.path(), "http://127.0.0.1:1/v1".into(), &format!("MISSING_{}", uuid::Uuid::new_v4()));
    let ep = AtomicU64::new(17);
    let spent = AtomicU64::new(23);
    let budget = SemanticGuardBudget {
        run_spend_microusd: &spent,
        run_budget_microusd: 20000,
        episode_spend_microusd: &ep,
        episode_budget_microusd: 20000,
    };
    assert!(!check(&de, &budget).await);
    assert_eq!((spent.load(Ordering::SeqCst), ep.load(Ordering::SeqCst)), (23, 17));
    let services = GradingServices { decision: Some(&de), budget: Some((&spent, 20000)), ..Default::default() };
    for question in ["Was it helpful?", ""] {
        let mut spec: rsim_core::spec::RunSpec = serde_json::from_value(mock_spec()).unwrap();
        let check: DecisionCheckSpec = serde_json::from_value(json!({"question":question,"min_probability":0.5})).unwrap();
        spec.scenarios[0].assertions = vec![Assertion::from(AssertionSpec::Decision(Box::new(check)))];
        let (grade, usage) =
            grade_episode_with_services(&spec.scenarios[0], &[], &[], None, &serde_json::Map::default(), 1, 0.0, &services).await;
        assert!(!grade.passed);
        assert_eq!(usage.cost_usd, 0.0);
        assert_eq!(spent.load(Ordering::SeqCst), 23);
    }
}

async fn run(spec: Value) -> (RunOutcome, Vec<RunEvent>) {
    let dir = tempfile::tempdir().unwrap();
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: false,
        output_dir: dir.path().to_path_buf(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let spec = serde_json::from_value(spec).unwrap();
    let keys = [("TEST_MODEL".into(), "test".into())].into();
    let outcome = execute_run_streaming(&spec, &opts, Some("budget".into()), Some(tx), keys, &[]).await.unwrap();
    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    (outcome, events)
}

fn mock_spec() -> Value {
    json!({
        "name":"test","trials":1,"concurrency":8,"wave_cache_warming":false,"budget_usd":0.001,
        "llm":{"kind":"mock","base_latency_ms":30,"jitter_ms":0,"rules":[{"reply":"ok"}]},
        "world":{"tools":[]},
        "variants":[{"id":"base","model":"low","name":"Base","system_prompt":"Hi","is_baseline":true}],
        "model_pricing":{"low":{"input_per_m":0.01,"output_per_m":0.01,"cache_read_per_m":0.01,"cache_write_per_m":0.01}},
        "scenarios":[{"id":"s1","name":"Test","persona":"Caller","goal":"Ask","opening_message":"go",
                      "max_turns":1,"assertions":[{"kind":"max_turns","max":1}]}]
    })
}

#[tokio::test]
async fn hosted_budget_stop_vetoes_release_but_finishing_at_the_cap_does_not() {
    use rsim_core::comparison::diff_run_dirs;
    use rsim_core::evidence::{Outcome, ReleaseStatus};

    let dir = tempfile::tempdir().unwrap();
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: true,
        output_dir: dir.path().to_path_buf(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let mut spec = mock_spec();
    spec["decision"] = json!({});
    spec["concurrency"] = json!(1);
    spec["model_pricing"]["low"] = json!({"input_per_m":0,"output_per_m":1,"cache_read_per_m":0,"cache_write_per_m":0});
    spec["llm"] = json!({"kind":"mock", "base_latency_ms":0,"jitter_ms":0,
        "rules":[{"system_contains":"candidate","reply":"PASS"},{"reply":"FAIL"}]});
    spec["variants"].as_array_mut().unwrap().push(json!({"id":"cand","model":"low","name":"Candidate","system_prompt":"candidate"}));
    for (count, cap, status, outcome) in [
        (20, 0.0014, ReleaseStatus::Approved, Outcome::DecisionMet),
        (20, 0.001399, ReleaseStatus::Abstained, Outcome::InsufficientEvidence),
        (21, 0.0014, ReleaseStatus::Abstained, Outcome::InsufficientEvidence),
    ] {
        spec["budget_usd"] = json!(cap);
        spec["scenarios"] = (0..count)
            .map(|i| {
                json!({
                    "id":format!("s{i}"),"name":"Case","set":"core","persona":"User","goal":"Ask","opening_message":"go","max_turns":1,
                    "assertions":[{"kind":"reply_contains","substring":"PASS"}]
                })
            })
            .collect();
        let spec = serde_json::from_value(spec.clone()).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let run =
            execute_run_streaming(&spec, &opts, Some(format!("budget{count}-{cap}")), Some(tx), Default::default(), &[]).await.unwrap();
        let report = run.report;
        let stopped = status == ReleaseStatus::Abstained;
        assert!((report.total_cost_usd - 0.0014).abs() < 1e-12);
        assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).any(|e| matches!(e, RunEvent::BudgetExhausted { .. })), stopped);
        assert_eq!(report.completed_episodes, 40);
        assert_eq!(report.pruned_episodes, count * 2 - 40);
        assert!(!report.budget_exhausted && report.budget_skipped_episodes == 0);
        let streamed = serde_json::to_value(&report).unwrap();
        assert!(streamed.get("budget_exhausted").is_none() && streamed.get("budget_skipped_episodes").is_none());
        assert_eq!(report.release.as_ref().unwrap().status, status);
        let candidate = report.variants[1].evidence.as_ref().unwrap();
        assert_eq!(candidate.release.status, status);
        assert_eq!(candidate.outcome, outcome);
        assert_eq!(report.sets[0].variants[1].evidence.as_ref().unwrap().outcome, outcome);
        assert_eq!(report.next_step.as_ref().unwrap().action, if stopped { "BUDGET_EXHAUSTED" } else { "SHIP_WINNER" });
        let path = std::path::Path::new(report.run_dir.as_ref().unwrap());
        let saved: Value = serde_json::from_slice(&std::fs::read(path.join("report.json")).unwrap()).unwrap();
        assert_eq!(saved["budget_exhausted"].as_bool().unwrap_or(false), stopped);
        let diff = diff_run_dirs(path, path, Some("base"), Some("cand"), None).unwrap();
        assert_eq!(diff.wins, 20);
        if count == 20 {
            assert!(!diff.search_only);
        }
        assert_eq!(diff.release.status, status);
        assert_eq!(diff.outcome, outcome);
    }
}

#[tokio::test]
async fn small_budget_waits_for_in_flight_reservations_before_starting_more_cells() {
    let mut spec = mock_spec();
    spec["variants"].as_array_mut().unwrap().push(json!({"id":"b","model":"low","name":"B","system_prompt":"Hi"}));
    let (outcome, events) = run(spec).await;
    assert_eq!(outcome.records.len(), 2);
    assert!(outcome.records.iter().all(|r| r.error.is_none()));
    assert!(outcome.report.total_cost_usd > 0.0 && outcome.report.total_cost_usd < 0.001);
    assert!(!events.iter().any(|ev| matches!(ev, RunEvent::BudgetExhausted { .. })));
}

#[tokio::test]
async fn exhausted_run_does_not_send_a_simulated_user_or_judge_request() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    [("x-runtype-cost-microusd", "1000")],
                    Json(json!({"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut spec = mock_spec();
    spec["llm"] = json!({"kind":"open_ai","base_url":format!("http://{addr}/v1"),"api_key_env":"TEST_MODEL"});
    spec["scenarios"][0]["dynamic_persona"] =
        json!({"name":"Caller","goal":"Ask","opening_message":"go","use_llm_driver":true,"max_turns":2});
    spec["scenarios"][0]["max_turns"] = json!(2);
    spec["scenarios"][0]["assertions"] = json!([{"kind":"llm_rubric","rubric_id":"follow","criterion":"answered"}]);
    let (outcome, events) = run(spec).await;
    server.abort();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.report.total_cost_usd, 0.001);
    assert!(outcome.records[0].error.as_ref().is_some_and(|error| error.contains("budget_exhausted")));
    let spend: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            RunEvent::BudgetExhausted { spent_usd, .. } => Some(*spent_usd),
            _ => None,
        })
        .collect();
    assert_eq!(spend, [0.001]);
}

async fn assert_unsettled(cancel_after_turn: bool) {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let call = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if call > 0 {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
                (
                    [("x-runtype-cost-microusd", "420")],
                    Json(json!({"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut spec = mock_spec();
    spec["llm"] = json!({"kind":"open_ai","base_url":format!("http://{addr}/v1"),"api_key_env":"TEST_MODEL"});
    spec["llm_timeout_secs"] = json!(1);
    spec["budget_usd"] = json!(1);
    if cancel_after_turn {
        spec["scenarios"][0]["max_turns"] = json!(2);
        spec["scenarios"][0]["dynamic_persona"] =
            json!({"name":"Caller","goal":"Ask","opening_message":"go","use_llm_driver":true,"max_turns":2});
    } else {
        spec["scenarios"][0]["assertions"] = json!([{"kind":"llm_rubric","rubric_id":"follow","criterion":"answered"}]);
    }
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: false,
        output_dir: dir.path().to_path_buf(),
        quiet: true,
        spec_dir: None,
        cancel: Some(cancel.clone()),
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let observer = RunObserver {
        on_episode_progress: Some(Arc::new(move |progress| {
            if cancel_after_turn && progress.turns_completed == 1 {
                cancel.cancel();
            }
            Box::pin(std::future::ready(()))
        })),
        delivery: RunDelivery::Compact,
        on_event: Box::new(|_| Box::pin(std::future::ready(()))),
    };
    let spec = serde_json::from_value(spec).unwrap();
    let keys = [("TEST_MODEL".into(), "test".into())].into();
    let result = execute_run_observed(
        &spec,
        &opts,
        Some("budget".into()),
        Some(observer),
        keys,
        &[],
        HostedBindings { require_settlement: true, ..Default::default() },
    )
    .await;
    server.abort();
    assert_eq!(calls.load(Ordering::SeqCst), if cancel_after_turn { 1 } else { 2 });
    if let Ok(outcome) = &result {
        panic!("accepted {} episodes and {} USD without all charges", outcome.report.completed_episodes, outcome.report.total_cost_usd);
    }
    assert_eq!(result.err().unwrap().to_string(), "simulation costs could not be verified");
}

#[tokio::test]
async fn settlement_refuses_to_drop_a_charged_turn_on_cancel() {
    assert_unsettled(true).await;
}

#[tokio::test]
async fn settlement_refuses_an_unresolved_rubric_call_after_a_charged_turn() {
    assert_unsettled(false).await;
}
#[tokio::test]
async fn settlement_keeps_fractional_decisions_and_reconciles_their_individual_holds() {
    use rsim_core::scheduler::execute_run_streaming_with_bindings;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let app = Router::new().route(
        "/v1/decisions",
        post(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async { Json(json!({"answers":[{"type":"predicate","probability":0.95}],"usage":{"input_tokens":1,"output_tokens":0}})) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for price in [0.2, 0.6] {
        let mut spec = mock_spec();
        spec["decision_llm"] = json!({"kind":"open_ai","base_url":format!("http://{addr}/v1"),"api_key_env":"TEST_MODEL"});
        spec["decision_model"] = json!("fractional");
        spec["model_pricing"]["fractional"] =
            json!({"input_per_m":price,"output_per_m":0.0,"cache_read_per_m":0.0,"cache_write_per_m":0.0});
        spec["scenarios"][0]["assertions"] =
            json!((0..3).map(|i| json!({"kind":"decision","question":format!("Check {i}?"),"min_probability":0.5})).collect::<Vec<_>>());
        let dir = tempfile::tempdir().unwrap();
        let opts = RunOptions {
            use_cache: false,
            save_simpacks: false,
            output_dir: dir.path().to_path_buf(),
            quiet: true,
            spec_dir: None,
            cancel: None,
            unused_scenarios: 0,
            causal_prefix_reuse: false,
        };
        let spec = serde_json::from_value(spec).unwrap();
        let keys = [("TEST_MODEL".into(), "test".into())].into();
        let result = execute_run_streaming_with_bindings(
            &spec,
            &opts,
            Some("fractional".into()),
            None,
            keys,
            &[],
            HostedBindings { require_settlement: true, ..Default::default() },
        )
        .await;
        assert_eq!(calls.swap(0, Ordering::SeqCst), 3);
        let outcome = result.unwrap();
        let record = &outcome.records[0];
        assert!(record.grade.passed);
        assert!((record.judge_cost_usd - price * 3.0 / 1_000_000.0).abs() < 1e-15);
        assert_eq!(outcome.report.total_cost_usd, record.cost_usd);
    }
    server.abort();
}
