#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use axum::{Json, Router, extract::State, routing::post};
use serde_json::{Value, json};
use std::fs;
use std::process::Command;
use std::sync::{Arc, Mutex};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rsim-unix-{tag}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn exec_check_hook_grades_episode_and_fails_closed_on_nonzero_exit() {
    let dir = temp_dir("exec-hook");
    let spec = json!({
        "name": "exec-hook-test",
        "trials": 1,
        "concurrency": 1,
        "llm": { "kind": "mock", "base_latency_ms": 0, "rules": [{ "reply": "HELLO_HOOK" }] },
        "world": { "schema_sql": "", "seed_sql": "", "tools": [] },
        "variants": [{ "id": "v1", "name": "V1", "is_baseline": true, "model": "mock", "system_prompt": "Hi" }],
        "scenarios": [{
            "id": "pass_case", "name": "Pass", "persona": "U", "goal": "G",
            "opening_message": "go", "max_turns": 1,
            "assertions": [{
                "kind": "exec",
                "name": "contains_hello",
                "command": ["sh", "-c", "grep -q HELLO_HOOK && echo '{\"passed\":true,\"detail\":\"matched\"}' || echo '{\"passed\":false,\"detail\":\"missing\"}'"]
            }]
        }]
    });
    let spec_path = dir.join("spec.json");
    fs::write(&spec_path, spec.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_PRICING_SOURCE", "none")
        .args(["run", spec_path.to_str().unwrap(), "--no-cache", "--no-html", "--out-dir", dir.join("out").to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["variants"][0]["pass_rate"], 1.0);

    // Non-zero exit from check hook must fail closed as scoring_failed (exit code 2).
    let mut bad_spec = spec;
    bad_spec["scenarios"][0]["assertions"][0]["command"] = json!(["sh", "-c", "exit 7"]);
    fs::write(&spec_path, bad_spec.to_string()).unwrap();
    let out_bad = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_PRICING_SOURCE", "none")
        .args(["run", spec_path.to_str().unwrap(), "--no-cache", "--no-html", "--out-dir", dir.join("out2").to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(out_bad.status.code(), Some(2));
    let report_bad: Value = serde_json::from_slice(&out_bad.stdout).unwrap();
    assert_eq!(report_bad["scenario_results"][0]["status"], "scoring_failed");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn blind_external_target_fails_closed_as_not_observable_on_tool_assertions() {
    let dir = temp_dir("not-observable");
    let spec = json!({
        "name": "blind-target-test",
        "trials": 1,
        "concurrency": 1,
        "target": { "kind": "cli_command", "command": ["sh", "-c", "echo 'I did not call any tool'"] },
        "llm": { "kind": "mock", "base_latency_ms": 0 },
        "world": { "schema_sql": "", "seed_sql": "", "tools": [] },
        "variants": [{ "id": "v1", "name": "V1", "is_baseline": true, "model": "mock", "system_prompt": "Hi" }],
        "scenarios": [{
            "id": "s1", "name": "S1", "persona": "U", "goal": "G",
            "opening_message": "go", "max_turns": 1,
            "assertions": [{ "kind": "tool_not_called", "tool": "delete_db" }]
        }]
    });
    let spec_path = dir.join("spec.json");
    fs::write(&spec_path, spec.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_PRICING_SOURCE", "none")
        .args(["run", spec_path.to_str().unwrap(), "--no-cache", "--no-html", "--out-dir", dir.join("out").to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    // Must NOT vacuously pass! Must fail closed as scoring_failed (exit code 2).
    assert_eq!(out.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["scenario_results"][0]["status"], "scoring_failed");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn wire_hook_and_tool_surface_filters_mutate_requests_on_the_wire() {
    let dir = temp_dir("wire-hook");
    let seen: Arc<Mutex<Vec<Value>>> = Arc::<Mutex<Vec<Value>>>::default();
    let seen_c = Arc::clone(&seen);
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |State(s): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                s.lock().unwrap().push(body);
                Json(json!({
                    "choices": [{ "message": { "role": "assistant", "content": "OK" } }],
                    "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
                }))
            }),
        )
        .with_state(seen_c);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let hook_script = dir.join("hook.sh");
    fs::write(&hook_script, "sed 's/BASE_PROMPT/HOOKED_PROMPT/g'\n").unwrap();

    let spec = json!({
        "name": "wire-mutation-test",
        "trials": 1,
        "concurrency": 1,
        "llm": { "kind": "open_ai", "base_url": base_url, "api_key_env": "RSIM_TEST_KEY" },
        "world": {
            "schema_sql": "",
            "seed_sql": "",
            "tools": [
                { "name": "keep_me", "description": "kept", "mode": "static", "response": {}, "input_schema": { "type": "object" } },
                { "name": "hide_me", "description": "hidden", "mode": "static", "response": {}, "input_schema": { "type": "object" } }
            ]
        },
        "variants": [{
            "id": "v1", "name": "V1", "is_baseline": true, "model": "gpt-4o-mini",
            "system_prompt": "BASE_PROMPT",
            "mutation": { "wire_hook": ["sh", hook_script.to_str().unwrap()] },
            "tool_surface": { "hide_tools": ["hide_me"] }
        }],
        "scenarios": [{
            "id": "s1", "name": "S1", "persona": "U", "goal": "G",
            "opening_message": "hello", "max_turns": 1,
            "assertions": [{ "kind": "reply_contains", "substring": "OK" }]
        }]
    });
    let spec_path = dir.join("spec.json");
    fs::write(&spec_path, spec.to_string()).unwrap();

    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_PRICING_SOURCE", "none")
        .args(["run", spec_path.to_str().unwrap(), "--no-cache", "--no-html", "--out-dir", dir.join("out").to_str().unwrap(), "--json"])
        .env("RSIM_TEST_KEY", "test-key")
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let captured = seen.lock().unwrap();
    assert_eq!(captured.len(), 1);
    let body_str = captured[0].to_string();
    assert!(body_str.contains("HOOKED_PROMPT"), "wire_hook did not rewrite request: {body_str}");
    let tool_names: Vec<&str> = captured[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
    assert_eq!(tool_names, vec!["keep_me"]);

    server.abort();
    fs::remove_dir_all(dir).unwrap();
}
