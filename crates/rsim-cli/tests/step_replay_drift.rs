#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::fs;
use std::process::Command;

const RECORDED: &str = "Upgrade to Pro. Basic does not include audit logs.";
const OPPOSITE: &str = "Stay on Basic. It includes audit logs.";

fn replay(candidate: &str, baseline: &str, budget: f64, partial: bool) -> (i32, Value) {
    let dir = std::env::temp_dir().join(format!("rsim-drift-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let spec = json!({
        "name": "plan selection", "budget_usd": budget,
        "llm": {"kind":"mock", "base_latency_ms":0, "jitter_ms":0, "rules":[
            {"model_contains":"candidate", "reply":candidate},
            {"model_contains":"baseline", "reply":baseline}
        ]},
        "world": {"tools":[]}, "variants":[], "scenarios":[]
    });
    let call = json!({
        "protocol": "openai_chat",
        "request": {"model":"recorded","messages":[{"role":"user","content":"Do I need to upgrade to get audit logs?"}]},
        "response": {"choices":[{"message":{"role":"assistant","content":RECORDED},"finish_reason":"stop"}]}
    });
    let mut calls = vec![call.clone()];
    if partial {
        let mut truncated = call;
        truncated["truncated"] = json!(true);
        calls.push(truncated);
    }
    fs::write(dir.join("spec.json"), spec.to_string()).unwrap();
    fs::write(dir.join("seeds.json"), json!([{"id":"plan","recordedModelCalls":calls}]).to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .current_dir(&dir)
        .env("RSIM_OFFLINE", "1")
        .args([
            "step-replay",
            "spec.json",
            "--seeds",
            "seeds.json",
            "--model",
            "candidate",
            "--samples",
            "5",
            "--baseline-model",
            "baseline",
            "--json",
        ])
        .output()
        .unwrap();
    fs::remove_dir_all(&dir).unwrap();
    let report = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code().unwrap(), report)
}

#[test]
fn opposite_replies_are_drift_even_when_all_draws_are_identical() {
    let (code, report) = replay(OPPOSITE, RECORDED, 1.0, false);
    assert_eq!(code, 1);
    assert_eq!(report["actions_matched"], 0);
    assert_eq!(report["reply_pairs"], 1);
    assert_eq!(report["exact_reply_text_matches"], 0);
    assert_eq!(report["steps"][0]["action_matched"], false);
    assert_eq!(report["steps"][0]["stability"]["recorded_match_rate"], 0.0);
    assert_eq!(report["steps"][0]["stability"]["baseline_recorded_match_rate"], 1.0);
    assert_eq!(report["mean_modal_agreement"], 1.0);
    assert_eq!(report["paired_steps"], 1);
    assert_eq!(report["candidate_recorded_match_rate"], 0.0);
    assert_eq!(report["baseline_recorded_match_rate"], 1.0);
}

#[test]
fn baseline_consistency_is_not_baseline_agreement_with_the_recording() {
    let (code, report) = replay(RECORDED, OPPOSITE, 1.0, false);
    assert_eq!(code, 0);
    assert_eq!(report["candidate_recorded_match_rate"], 1.0);
    assert_eq!(report["baseline_recorded_match_rate"], 0.0);
}

#[test]
fn malformed_draws_are_not_counted_in_either_arm() {
    for (candidate, baseline, role) in [(RECORDED, "", "baseline"), ("", RECORDED, "candidate")] {
        let (code, report) = replay(candidate, baseline, 1.0, false);
        assert_eq!(code, 2);
        assert_eq!(report["calls_compared"], 0);
        assert_eq!(report["steps"][0]["status"], format!("invalid_{role}"));
        assert_eq!(report["paired_steps"], 0);
        assert!(report.get("baseline_recorded_match_rate").is_none());
    }
}

#[test]
fn truncated_coverage_or_budget_limited_draws_cannot_pass() {
    let (code, report) = replay(RECORDED, RECORDED, 1.0, true);
    assert_eq!(code, 3);
    assert_eq!(report["calls_skipped"], 1);
    assert_eq!(report["paired_steps"], 1);
    let (code, report) = replay(RECORDED, RECORDED, 0.000_001, false);
    assert_eq!(code, 3);
    assert_eq!(report["paired_steps"], 0);
    assert!(report.get("baseline_recorded_match_rate").is_none());
    assert!(report.get("step_flip_rate").is_none());
    assert!(report["cost_usd"].as_f64().unwrap() > 0.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_replay_writes_partial_report_on_upstream_error_and_handles_truncation_consistently() {
    use axum::{Json, Router, http::StatusCode, routing::post};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let hits = Arc::clone(&hits_c);
            async move {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                let model = body["model"].as_str().unwrap_or("");
                if model == "truncate-model" && n == 1 {
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "cut off"}}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 10}
                        })),
                    );
                }
                if model == "error-model" && n == 1 {
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": {"message": "upstream boom"}})));
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": RECORDED}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    })),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = std::env::temp_dir().join(format!("rsim-step-partial-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let spec = json!({
        "name": "partial-step-replay",
        "world": {"tools": []},
        "llm": {"kind": "open_ai", "base_url": base_url, "api_key_env": "RSIM_TEST_KEY"},
        "variants": [{"id": "base", "name": "base", "is_baseline": true, "model": "error-model", "system_prompt": "s"}],
        "scenarios": []
    });
    let call = json!({
        "protocol": "openai_chat",
        "request": {"model": "rec", "messages": [{"role": "user", "content": "go"}]},
        "response": {"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": RECORDED}}]}
    });
    let seeds = json!([
        {"id": "s1", "sourceConversationId": "c1", "openingMessages": [{"role": "user", "content": "go"}], "recordedModelCalls": [call]},
        {"id": "s2", "sourceConversationId": "c2", "openingMessages": [{"role": "user", "content": "go"}], "recordedModelCalls": [call]}
    ]);
    let spec_path = dir.join("spec.json");
    let seeds_path = dir.join("seeds.json");
    fs::write(&spec_path, spec.to_string()).unwrap();
    fs::write(&seeds_path, seeds.to_string()).unwrap();

    let out_err = dir.join("partial-err.json");
    let err_run = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("NO_PROXY", "127.0.0.1")
        .env("RSIM_PRICING_SOURCE", "none")
        .env("RSIM_TEST_KEY", "sk-test")
        .args([
            "step-replay",
            spec_path.to_str().unwrap(),
            "--seeds",
            seeds_path.to_str().unwrap(),
            "--model",
            "error-model",
            "--margin",
            "0.1",
            "--out",
            out_err.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(err_run.status.code(), Some(2), "{err_run:?}");
    let err_stdout = String::from_utf8_lossy(&err_run.stdout);
    assert!(!err_stdout.contains("insufficient evidence"), "{err_stdout}");
    assert!(err_stdout.contains("request error"), "{err_stdout}");
    assert!(err_stdout.contains("upstream boom"), "{err_stdout}");
    let partial: Value = serde_json::from_str(&fs::read_to_string(&out_err).unwrap()).unwrap();
    assert_eq!(partial["calls_compared"], 1);
    assert_eq!(partial["request_errors"], 1);
    assert_eq!(partial["steps"][1]["status"], "request_failed");
    assert!(partial["evidence"].is_null());

    hits.store(0, Ordering::SeqCst);
    let out_trunc = dir.join("partial-trunc.json");
    let trunc_run = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("NO_PROXY", "127.0.0.1")
        .env("RSIM_PRICING_SOURCE", "none")
        .env("RSIM_TEST_KEY", "sk-test")
        .args([
            "step-replay",
            spec_path.to_str().unwrap(),
            "--seeds",
            seeds_path.to_str().unwrap(),
            "--model",
            "truncate-model",
            "--margin",
            "0.1",
            "--out",
            out_trunc.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(trunc_run.status.code(), Some(3), "{trunc_run:?}");
    let trunc_stdout = String::from_utf8_lossy(&trunc_run.stdout);
    assert!(trunc_stdout.contains("insufficient evidence"), "{trunc_stdout}");
    let trunc_report: Value = serde_json::from_str(&fs::read_to_string(&out_trunc).unwrap()).unwrap();
    assert_eq!(trunc_report["calls_compared"], 1);
    assert_eq!(trunc_report["calls_skipped"], 1);
    assert_eq!(trunc_report["invalid_candidate_responses"], 0);
    assert_eq!(trunc_report["steps"][1]["status"], "skipped");

    server.abort();
    let _ = fs::remove_dir_all(dir);
}
