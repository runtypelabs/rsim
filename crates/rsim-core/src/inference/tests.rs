use super::*;
use crate::decision::{DecisionCheckSpec, DecisionEngine};
use crate::spec::LlmSpec;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

struct Host {
    requests: Arc<Mutex<Vec<(String, HeaderMap)>>>,
    address: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Host {
    async fn start(reply: impl Fn(usize) -> Response + Send + Sync + 'static) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let reply = Arc::new(reply);
        let server = Router::new().fallback(post(move |uri: Uri, headers: HeaderMap| {
            let mut log = log.lock().unwrap();
            log.push((uri.path().to_owned(), headers));
            let response = reply(log.len());
            async move { response }
        }));
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        Self { requests, address, task }
    }

    fn grant(&self) -> InferenceGrant {
        let mut grant = InferenceGrant::new("synthetic-grant").unwrap();
        grant.loopback = Some(self.address);
        grant
    }

    fn backend(&self) -> LlmBackend {
        let mut llm = LlmBackend::new(LlmSpec::OpenAi { base_url: "http://127.0.0.1:1/v1".into(), api_key_env: "SYNTHETIC_ONLY".into() });
        llm.inference = Some(InferenceClient::bind(self.grant(), &llm, CancellationToken::new(), Duration::from_secs(3)));
        llm
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run(host: &Host) -> (anyhow::Result<crate::scheduler::RunOutcome>, Vec<crate::scheduler::RunEvent>) {
    use crate::scheduler::{HostedBindings, RunOptions, execute_run_streaming_with_bindings};
    let dir = tempfile::tempdir().unwrap();
    let options = RunOptions {
        use_cache: false,
        save_simpacks: false,
        output_dir: dir.path().to_owned(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let spec = serde_json::from_value(json!({
        "name":"library", "trials":1, "concurrency":1, "world":{}, "budget_usd":0.2, "episode_budget_usd":0.02,
        "llm":{"kind":"open_ai","base_url":"http://127.0.0.1:1/v1","api_key_env":"SYNTHETIC_ONLY"},
        "variants":[{"id":"a","name":"reader","model":"reader","system_prompt":""}],
        "scenarios":[{"id":"s","name":"hours","persona":"reader","goal":"check","opening_message":"when?",
          "follow_ups":["and tomorrow?"],"max_turns":2,"assertions":[{"kind":"max_turns","max":2}]}]
    }))
    .unwrap();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let result = execute_run_streaming_with_bindings(
        &spec,
        &options,
        Some("library".into()),
        Some(sender),
        HashMap::default(),
        &[],
        HostedBindings { inference: Some(host.grant()), ..Default::default() },
    )
    .await;
    (result, std::iter::from_fn(|| events.try_recv().ok()).collect())
}

#[tokio::test]
async fn attempt_episode_cache_never_reuses_a_previous_charge() {
    use crate::scheduler::{HostedBindings, RunOptions, VerdictCache, execute_run_streaming_with_bindings};
    let dir = tempfile::tempdir().unwrap();
    let options = RunOptions {
        use_cache: true,
        save_simpacks: false,
        output_dir: dir.path().to_owned(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let host = Host::start(|_| {
        (
            [(COST, "73")],
            Json(json!({"choices":[{"message":{"content":"open"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":4,"completion_tokens":2}})),
        )
            .into_response()
    })
    .await;
    let spec = serde_json::from_value(json!({
        "name":"library", "trials":1, "concurrency":1, "world":{}, "budget_usd":0.2, "episode_budget_usd":0.02,
        "llm":{"kind":"open_ai","base_url":"http://127.0.0.1:1/v1","api_key_env":"SYNTHETIC_ONLY"},
        "variants":[{"id":"a","name":"reader","model":"reader","system_prompt":"Read."}],
        "scenarios":[{"id":"s","name":"hours","persona":"reader","goal":"check","opening_message":"when?",
          "max_turns":1,"assertions":[{"kind":"max_turns","max":1}]}]
    }))
    .unwrap();
    for (attempt, settlement) in [(0, false), (1, true), (2, true)] {
        let result = execute_run_streaming_with_bindings(
            &spec,
            &options,
            Some("library".into()),
            None,
            Default::default(),
            &[],
            HostedBindings {
                inference: Some(host.grant()),
                require_settlement: settlement,
                verdicts: VerdictCache::Disabled,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(host.requests.lock().unwrap().len(), attempt);
        if !settlement {
            assert!(result.is_err());
            continue;
        }
        let outcome = result.unwrap();
        assert_eq!(outcome.report.cache_hits, 0);
        assert_eq!(outcome.report.completed_episodes, 1);
        assert_eq!(crate::spec::budget_microusd(outcome.report.total_cost_usd), 73);
        assert!(!dir.path().join(".rsim-cache.sqlite").exists());
    }
}

#[tokio::test]
async fn native_repair_inference_only_charges_the_requested_operation() {
    use crate::scheduler::{HostedBindings, RunOptions, VerdictCache, execute_run_streaming_with_bindings};
    for checks in [0, 1, 3] {
        let regrade = checks != 0;
        let host = Host::start(move |index| {
            let content = if regrade { r#"{"score":1.0,"reasoning":"verified"}"# } else { "open" };
            (
                [(COST, if index == 1 { "73" } else { "47" })],
                Json(json!({"choices":[{"message":{"content":content},"finish_reason":"stop"}],
              "usage":{"prompt_tokens":4,"completion_tokens":2}})),
            )
                .into_response()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let options = RunOptions {
            use_cache: false,
            save_simpacks: false,
            output_dir: dir.path().to_owned(),
            quiet: true,
            spec_dir: None,
            cancel: None,
            unused_scenarios: 0,
            causal_prefix_reuse: false,
        };
        let assertions = if regrade {
            (0..checks).map(|i| json!({"kind":"llm_rubric","rubric_id":format!("check{i}"),"criterion":"Opening time"})).collect::<Vec<_>>()
        } else {
            vec![json!({"kind":"reply_contains","substring":"open"})]
        };
        let spec = serde_json::from_value(json!({
            "name":"repair","strategy":"full","trials":3,"concurrency":1,"world":{},"budget_usd":0.3,"episode_budget_usd":0.1,
            "llm":{"kind":"open_ai","base_url":"http://127.0.0.1:1/v1","api_key_env":"SYNTHETIC_ONLY"},"judge_model":"reviewer",
            "variants":[{"id":"a","name":"reader","model":"reader","system_prompt":"Read."}],
            "scenarios":[{"id":"s","name":"hours","persona":"reader","goal":"check","opening_message":"when?",
              "max_turns":1,"assertions":assertions}]
        }))
        .unwrap();
        let mut cell = if regrade {
            json!({"action":"regrade","variantId":"a","scenarioId":"s","trialIndex":2,"turns":1,"termination":"max_turns",
                "messages":[{"role":"user","content":"when?"},{"role":"assistant","content":"open"}]})
        } else {
            json!({"action":"replay","variantId":"a","scenarioId":"s","trialIndex":2})
        };
        cell["priorSpendMicrousd"] = json!(99880);
        let repair = serde_json::from_value(json!({"cells":[cell]})).unwrap();
        let outcome = execute_run_streaming_with_bindings(
            &spec,
            &options,
            Some("library".into()),
            None,
            Default::default(),
            &[],
            HostedBindings { inference: Some(host.grant()), repair: Some(repair), verdicts: VerdictCache::Disabled, ..Default::default() },
        )
        .await
        .unwrap();
        let calls = host.requests.lock().unwrap();
        let expected = if checks == 3 { 0.000120 } else { 0.000073 };
        assert_eq!(calls.len(), if checks == 3 { 2 } else { 1 });
        if checks == 3 {
            assert_eq!(calls[1].1["x-rsim-max-cost-microusd"], "47");
        }
        assert_eq!(calls[0].1.get("x-rsim-max-cost-microusd").and_then(|v| v.to_str().ok()), Some("120"));
        assert_eq!(outcome.records.len(), 1);
        assert_eq!(outcome.records[0].trial, 2);
        assert_eq!(outcome.records[0].judge_calls, checks.min(2));
        assert_eq!(
            crate::spec::budget_microusd(outcome.records[0].judge_cost_usd),
            if regrade { crate::spec::budget_microusd(expected) } else { 0 }
        );
        assert_eq!(outcome.report.completed_episodes, 1);
        assert!((outcome.report.total_cost_usd - expected).abs() < 1e-12);
    }
}

#[tokio::test]
async fn unknown_work_is_not_published_as_a_completed_or_free_episode() {
    for status in [StatusCode::TOO_MANY_REQUESTS, StatusCode::CONFLICT, StatusCode::OK] {
        let host = Host::start(move |_| (status, "private-error").into_response()).await;
        let (result, events) = run(&host).await;
        assert_eq!(result.err().unwrap().to_string(), "hosted inference outcome unresolved; reconcile before resuming");
        assert!(events.is_empty());
        assert_eq!(host.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn target_charges_reduce_the_next_episode_ceiling_and_last_denial_has_typed_scope() {
    use crate::scheduler::RunEvent;
    for scope in ["run", "episode"] {
        let host = Host::start(move |n| match n {
            1 => ([(COST, "950")], Json(json!({"choices":[{"message":{"content":"ok"}}]}))).into_response(),
            _ if scope == "run" => denied("run", "budget_exhausted"),
            _ => denied("episode", "episode_budget_exhausted"),
        })
        .await;
        let (result, events) = run(&host).await;
        let result = result.unwrap();
        assert_eq!(result.report.total_cost_usd, 0.000_950);
        assert_eq!(events.iter().any(|e| matches!(e, RunEvent::BudgetExhausted { .. })), scope == "run");
        let err = result.records[0].error.as_ref().unwrap();
        assert!(err.contains("budget_exhausted") && !err.contains("private-error"));
        let log = host.requests.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].1["x-rsim-max-cost-microusd"], "20000");
        assert_eq!(log[1].1["x-rsim-max-cost-microusd"], "19050");
    }
}

#[tokio::test]
async fn denied_guard_releases_holds_without_invoking_a_second_check() {
    use crate::guards::{GuardSessionState, SemanticGuardBudget, evaluate_semantic_guards_budgeted};
    use std::sync::atomic::{AtomicU64, Ordering};
    let host = Host::start(|_| denied("episode", "episode_budget_exhausted")).await;
    let llm = host.backend();
    let dir = tempfile::tempdir().unwrap();
    let mut de =
        DecisionEngine::for_run(dir.path(), llm.spec(), None, None, BTreeMap::default(), BTreeMap::default(), Duration::from_secs(3));
    de.inference = llm.inference.clone();
    let guards = ["g1", "g2"].map(|id| {
        serde_json::from_value(json!({
            "id":id,"name":"Check hours","tool":"hours","mode":"enforced",
            "rule":{"kind":"semantic_predicate","predicate":"Outside opening hours?","threshold":0.8},
            "onViolation":{"action":"block","errorDesign":{"code":"CLOSED","message":"Closed"}}
        }))
        .unwrap()
    });
    let episode = AtomicU64::new(4);
    let run = AtomicU64::new(9);
    let budget = SemanticGuardBudget {
        episode_spend_microusd: &episode,
        episode_budget_microusd: 20000,
        run_spend_microusd: &run,
        run_budget_microusd: 60000,
    };
    let (verdict, _) =
        evaluate_semantic_guards_budgeted(&guards, &GuardSessionState::default(), "hours", &json!({}), Some(&de), true, Some(&budget))
            .await;
    assert!(!verdict.allowed && !llm.run_budget.exhausted());
    assert_eq!((episode.load(Ordering::SeqCst), run.load(Ordering::SeqCst)), (4, 9));
    let log = host.requests.lock().unwrap();
    assert_eq!(log[0].1["x-rsim-max-cost-microusd"], "19996");
    assert_eq!(log.len(), 1);
}

#[tokio::test]
async fn refused_simulator_never_substitutes_an_offline_turn_or_misplaces_a_charge() {
    use crate::sim_user::DynamicSimUser;
    use std::sync::atomic::{AtomicU64, Ordering};
    for actual in [0_u32, 94] {
        let host = Host::start(
            move |_| if actual == 0 { denied("run", "budget_exhausted") } else { ([(COST, "94")], "malformed").into_response() },
        )
        .await;
        let mut user = DynamicSimUser::new(
            serde_json::from_value(json!({
                "name":"reader","goal":"check","opening_message":"when?","max_turns":3,"use_llm_driver":true
            }))
            .unwrap(),
        );
        let spent = AtomicU64::new(0);
        let episode = AtomicU64::new(9);
        let reply = user.next_turn_budgeted(0, "hi", &[], &host.backend(), Some((&spent, 150)), Some((&episode, 111))).await;
        assert!(reply.is_err());
        assert_eq!(episode.load(Ordering::SeqCst), 9 + u64::from(actual));
        assert_eq!(host.requests.lock().unwrap()[0].1["x-rsim-max-cost-microusd"], "102");
        assert_eq!(spent.load(Ordering::SeqCst), u64::from(actual));
        assert_eq!(user.simulator_cost_usd, f64::from(actual) / 1_000_000.0);
    }
}

fn busy() -> Response {
    (StatusCode::TOO_MANY_REQUESTS, [("x-rsim-pre-dispatch", "true"), ("retry-after-ms", "0")], "private-error").into_response()
}

fn denied(scope: &str, code: &str) -> Response {
    (
        StatusCode::PAYMENT_REQUIRED,
        [("x-rsim-pre-dispatch", "true"), ("x-rsim-budget-scope", scope)],
        Json(json!({"error":{"code":code,"message":"private-error"}})),
    )
        .into_response()
}

#[tokio::test]
async fn operation_ids_cover_all_routes_and_persist_only_across_pre_dispatch_retries() {
    let host = Host::start(|n| match n {
        1 => busy(),
        2 => ([(COST, "321")], Json(json!({"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":9,"completion_tokens":2}})))
            .into_response(),
        3 => ([(COST, "0")], Json(json!({"output":[],"usage":{"input_tokens":8,"output_tokens":3}}))).into_response(),
        _ => (
            [(COST, "194")],
            Json(json!({"answers":[{"type":"predicate","probability":0.9}],"usage":{"input_tokens":7,"output_tokens":4}})),
        )
            .into_response(),
    })
    .await;
    let llm = host.backend();
    let body = json!({"model":"reader","messages":[]});
    let chat = llm.chat_completions(&body, 0).await.unwrap();
    assert_eq!((chat.usage.cost_microdollars, chat.usage.input_tokens, chat.retries), (321, 9, 1));
    let responses = llm.openai_responses(&body, 0).await.unwrap();
    assert_eq!((responses.usage.cost_microdollars, responses.usage.output_tokens), (0, 3));
    let dir = tempfile::tempdir().unwrap();
    let mut de =
        DecisionEngine::for_run(dir.path(), llm.spec(), None, None, BTreeMap::default(), BTreeMap::default(), Duration::from_secs(3));
    de.inference = llm.inference.clone();
    let check: DecisionCheckSpec = serde_json::from_value(json!({"question":"Was the answer helpful?", "min_probability":0.7})).unwrap();
    for _ in 0..2 {
        let verdict = de.evaluate_evidence(&check, &json!("example"), true).await.unwrap();
        assert_eq!((verdict.cost_usd, verdict.input_tokens, verdict.cache_hit), (0.000_194, 7, false));
    }
    let log = host.requests.lock().unwrap();
    assert_eq!(
        log.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        ["/v1/chat/completions", "/v1/chat/completions", "/v1/responses", "/v1/decisions", "/v1/decisions"]
    );
    let ids: Vec<_> = log
        .iter()
        .map(|(_, h)| {
            assert_eq!(h[AUTHORIZATION], "Bearer synthetic-grant");
            Uuid::parse_str(h["x-rsim-operation-id"].to_str().unwrap()).unwrap()
        })
        .collect();
    assert_eq!(ids[0], ids[1]);
    assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), 4);
}

#[tokio::test]
async fn uncertain_statuses_are_not_replayed_or_exposed() {
    for status in [302, 307, 402, 408, 409, 429, 499, 502, 503, 504, 529] {
        let host =
            Host::start(move |_| (StatusCode::from_u16(status).unwrap(), [("location", "/v1/new")], "private-error").into_response()).await;
        let llm = host.backend();
        let failure = llm.inference.unwrap().send(Route::Chat, &json!({"input":"private-input"}), None).await.unwrap_err();
        assert!(failure.usage.is_none() && failure.budget.is_none() && !llm.run_budget.exhausted());
        assert_eq!(failure.to_string(), "hosted inference failed");
        assert_eq!(host.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn only_consistent_scoped_denials_release_capacity() {
    for (scope, code, expected) in [
        ("run", "budget_exhausted", Some(BudgetScope::Run)),
        ("episode", "episode_budget_exhausted", Some(BudgetScope::Episode)),
        ("episode", "budget_exhausted", None),
        ("run", "other", None),
    ] {
        let host = Host::start(move |_| denied(scope, code)).await;
        let llm = host.backend();
        let failure = llm.inference.unwrap().send(Route::Decisions, &json!({}), Some(43)).await.unwrap_err();
        assert_eq!(failure.budget, expected);
        assert_eq!(failure.usage.map(|u| u.cost_microdollars), expected.map(|_| 0));
        assert_eq!(llm.run_budget.exhausted(), expected == Some(BudgetScope::Run));
        assert_eq!(host.requests.lock().unwrap()[0].1["x-rsim-max-cost-microusd"], "43");
    }
}

#[tokio::test]
async fn invalid_or_missing_cost_never_falls_back_to_estimates_or_zero() {
    for bad in ["", "3.2", "+1", "-1", "9007199254740992", "duplicate", "missing"] {
        let host = Host::start(move |_| {
            let mut response = Json(json!({"choices":[]})).into_response();
            if bad == "duplicate" {
                response.headers_mut().append(COST, HeaderValue::from_static("1"));
                response.headers_mut().append(COST, HeaderValue::from_static("1"));
            } else if bad != "missing" {
                response.headers_mut().append(COST, HeaderValue::from_static(bad));
            }
            response
        })
        .await;
        let failure = host.backend().inference.unwrap().send(Route::Chat, &json!({}), None).await.unwrap_err();
        assert!(failure.usage.is_none());
        assert_eq!(host.requests.lock().unwrap().len(), 1);
    }
    let host = Host::start(|_| ([(COST, "23")], "private-error").into_response()).await;
    let failure = host.backend().inference.unwrap().send(Route::Responses, &json!({}), None).await.unwrap_err();
    assert_eq!(failure.usage.unwrap().cost_microdollars, 23);
}

#[tokio::test]
async fn retries_are_bounded_and_a_cancel_during_backoff_never_dispatches_again() {
    let host = Host::start(|_| busy()).await;
    let failure = host.backend().inference.unwrap().send(Route::Chat, &json!({}), None).await.unwrap_err();
    assert_eq!(failure.usage.unwrap().cost_microdollars, 0);
    let log = host.requests.lock().unwrap().clone();
    assert_eq!(log.len(), 4);
    assert!(log.iter().all(|(_, headers)| headers["x-rsim-operation-id"] == log[0].1["x-rsim-operation-id"]));
    let signal = Arc::new(tokio::sync::Notify::new());
    let notify = Arc::clone(&signal);
    let host = Host::start(move |_| {
        notify.notify_one();
        (StatusCode::TOO_MANY_REQUESTS, [("x-rsim-pre-dispatch", "true"), ("retry-after", "5")]).into_response()
    })
    .await;
    let client = host.backend().inference.unwrap();
    let cancel = client.cancel.clone();
    let task = tokio::spawn(async move { client.send(Route::Chat, &json!({}), None).await });
    tokio::time::timeout(Duration::from_secs(1), signal.notified()).await.unwrap();
    cancel.cancel();
    assert!(tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap().is_err());
    assert_eq!(host.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn reflected_model_grants_never_reach_an_episode_but_the_charge_is_known() {
    for echo in [
        r#"{"choices":[{"message":{"content":"Bearer synthetic-grant"}}]}"#,
        r#"{"choices":[{"message":{"content":"synthetic\u002dgrant"}}]}"#,
        r#"{"nested":{"synthetic-grant":"unused"}}"#,
    ] {
        let host = Host::start(move |_| ([(COST, "17")], echo).into_response()).await;
        let client = host.backend().inference.unwrap();
        let result = client.send(Route::Chat, &json!({}), Some(100)).await;
        assert!(result.is_err(), "a reflected grant was accepted as a model response");
        let err = result.err().unwrap();
        assert!(!err.to_string().contains("synthetic-grant"));
        assert_eq!(err.usage.unwrap().cost_microdollars, 17);
        assert_eq!(host.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn nested_json_cannot_restore_a_grant_in_judge_reasoning_or_tool_arguments() {
    let verdict = r#"{"score":1,"reasoning":"synthetic\u002dgrant"}"#;
    let fenced = format!("```json\n{verdict}\n```");
    assert_eq!(crate::judge::parse_strict_judge_json(&fenced).unwrap().1, "synthetic-grant");
    for reply in [
        json!({"choices":[{"message":{"content":verdict}}]}),
        json!({"choices":[{"message":{"content":fenced}}]}),
        json!({"choices":[{"message":{"tool_calls":[{"function":{"arguments":r#"{"synthetic\u002Dgrant":"x"}"#}}]}}]}),
        json!({"output":[{"arguments":r#"{"ref":"synthetic\u005cu002dgrant"}"#}]}),
    ] {
        let host = Host::start(move |_| ([(COST, "17")], Json(reply.clone())).into_response()).await;
        let client = host.backend().inference.unwrap();
        let result = client.send(Route::Chat, &json!({}), Some(100)).await;
        assert!(result.is_err(), "a nested grant was accepted");
        assert_eq!(result.err().unwrap().usage.unwrap().cost_microdollars, 17);
        assert_eq!(host.requests.lock().unwrap().len(), 1);
        assert!(!client.unresolved());
    }
    let ordinary = json!({"choices":[{"message":{"content":r#"{"score":1,"reasoning":"safe\u002Dreply"}"#}}]});
    let reply = ordinary.clone();
    let host = Host::start(move |_| ([(COST, "17")], Json(reply.clone())).into_response()).await;
    let response = host.backend().inference.unwrap().send(Route::Chat, &json!({}), None).await.unwrap();
    assert_eq!(response.body, ordinary);
}
