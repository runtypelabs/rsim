#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("rsim-regrade-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn cli(&self, args: &[&str], expected: i32) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
            .current_dir(&self.0)
            .env("RSIM_OFFLINE", "1")
            .env("NO_PROXY", "127.0.0.1")
            .env("RSIM_TEST_PROVIDER", "fixture")
            .env("XDG_CONFIG_HOME", &self.0)
            .env("RSIM_PRICING_CACHE_PATH", self.0.join("prices.json"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(expected), "{args:?}: {out:?}");
        out
    }

    fn run(&self, spec: &Value) {
        fs::write(self.0.join("spec.json"), spec.to_string()).unwrap();
        self.cli(&["run", "spec.json", "--out-dir", "run", "--no-html", "--pricing-source", "none", "--json"], 0);
    }

    fn regrade(&self, checks: &Value, args: &[&str], expected: i32) -> Value {
        fs::write(self.0.join("checks.json"), checks.to_string()).unwrap();
        let mut cmd = vec!["regrade", "run", "--checks", "checks.json", "--json"];
        cmd.extend(args);
        let out = self.cli(&cmd, expected);
        if expected == 2 && out.stdout.is_empty() {
            assert_ne!(out.stderr, Vec::<u8>::new());
            return Value::Null;
        }
        serde_json::from_slice(&out.stdout).unwrap_or_else(|err| panic!("{err}: {out:?}"))
    }

    fn read(&self, file: &str) -> Vec<u8> {
        fs::read(self.0.join(file)).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn experiment() -> Value {
    json!({
        "name":"Frozen answers", "trials":1, "world":{"tools":[]},
        "llm":{"kind":"mock","base_latency_ms":0,"jitter_ms":0,"rules":[
            {"system_contains":"explain","reply":"Yes, because the plan includes it."},
            {"reply":"Yes."}
        ]},
        "variants":[
            {"id":"base","name":"Base","model":"original","system_prompt":"Be concise."},
            {"id":"edit","name":"Edit","model":"original","system_prompt":"Please explain."}
        ],
        "scenarios":[{"id":"plan","name":"Plan","persona":"User","goal":"Decide","opening_message":"Does the plan include it?",
            "assertions":[{"kind":"reply_contains","substring":"Yes"}]}]
    })
}

#[test]
fn compares_frozen_answers_to_original_and_previous_grades_without_replacing_the_run() {
    let f = Fixture::new();
    f.run(&experiment());
    let paths = ["run/report.json", "run/episodes.jsonl", "run/packs/base_plan_t0.simpack.json", "run/packs/edit_plan_t0.simpack.json"];
    let saved = paths.map(|path| f.read(path));
    let checks = json!({"assertions":[{"kind":"reply_contains","substring":"because","critical":true}]});
    let first = f.regrade(&checks, &["--out", "first.json"], 1);
    assert_eq!(first["episodes"], 2);
    assert_eq!(first["failed"], 1);
    assert_eq!(first["scoring_failed"], 0);
    let rows = first["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let base = rows.iter().find(|row| row["variant_id"] == "base").unwrap();
    assert_eq!(base["passed"], false);
    assert_eq!(base["critical_failed"], true);
    assert_eq!(base["changed"], true);
    let prior = f.read("first.json");
    assert_eq!(serde_json::from_slice::<Value>(&prior).unwrap(), first);
    let repeat = f.regrade(&checks, &["--against", "first.json"], 1);
    assert_eq!(repeat["changed"], 0);
    let loose = json!({"assertions":[{"kind":"reply_contains","substring":"Yes"}]});
    let next = f.regrade(&loose, &["--against", "first.json"], 0);
    assert!(first["source_digest"].is_string());
    assert_eq!(first["source_digest"], next["source_digest"]);
    assert_ne!(first["checks_digest"], next["checks_digest"]);
    assert_eq!(next["failed"], 0);
    assert_eq!(next["changed"], 1);
    assert_eq!(next["rows"].as_array().unwrap().iter().filter(|row| row["changed"] == true).count(), 1);
    let mut mismatched = first.clone();
    mismatched["rows"][0]["trial"] = json!(99);
    fs::write(f.0.join("mismatched.json"), mismatched.to_string()).unwrap();
    f.regrade(&checks, &["--against", "mismatched.json"], 2);
    f.regrade(&checks, &["--against", "first.json", "--variant", "base"], 2);
    f.regrade(&loose, &["--out", "first.json"], 2);
    f.regrade(&loose, &["--out", "run/report.json"], 2);
    f.regrade(&loose, &["--out", "run/receipt.json"], 2);
    assert!(!f.0.join("run/receipt.json").exists());
    assert_eq!(prior, f.read("first.json"));
    assert_eq!(saved, paths.map(|path| f.read(path)));
    f.run(&experiment());
    f.regrade(&checks, &["--against", "first.json"], 2);
}

#[test]
fn requires_matching_snapshots_known_filters_and_supported_frozen_checks() {
    let f = Fixture::new();
    f.run(&experiment());
    let checks = json!({"assertions":[{"kind":"reply_contains","substring":"Yes"}]});
    let selected = f.regrade(&checks, &["--variant", "base", "--scenario", "plan"], 0);
    assert_eq!(selected["episodes"], 1);
    assert_eq!(selected["rows"][0]["variant_id"], "base");
    f.regrade(&checks, &["--variant", "absent"], 2);
    f.regrade(&checks, &["--scenario", "absent"], 2);
    f.regrade(&json!({"assertions":[]}), &["--plan"], 2);
    f.regrade(&json!({"assertions":[{"kind":"world_sql_equals","sql":"select 1","expected":"1"}]}), &["--plan"], 2);

    let pack = "run/packs/edit_plan_t0.simpack.json";
    let mut modified: Value = serde_json::from_slice(&f.read(pack)).unwrap();
    modified["episode"]["final_messages"][0]["content"] = json!("A different transcript");
    fs::write(f.0.join(pack), modified.to_string()).unwrap();
    f.regrade(&checks, &["--out", "tampered.json"], 2);
    assert!(!f.0.join("tampered.json").exists());
    fs::remove_file(f.0.join(pack)).unwrap();
    f.regrade(&checks, &["--plan"], 2);
}

#[test]
fn a_complete_ungraded_recording_can_be_scored_after_the_run() {
    let f = Fixture::new();
    let mut spec = experiment();
    spec["variants"].as_array_mut().unwrap().truncate(1);
    spec["scenarios"][0]["trace_seed"] = json!({"id":"seed","openingMessages":[{"role":"user","content":"Does the plan include it?"}]});
    spec["scenarios"][0]["assertions"] = json!([]);
    f.run(&spec);
    let original: Value = serde_json::from_slice(&f.read("run/episodes.jsonl")).unwrap();
    assert_eq!(original["grade"]["status"], "ungraded");
    let graded = f.regrade(&json!({"assertions":[{"kind":"reply_contains","substring":"Yes"}]}), &[], 0);
    assert_eq!(graded["changed"], 1);
    assert_eq!(graded["rows"][0]["status"], "graded");
    assert_eq!(graded["rows"][0]["passed"], true);
    for (max, exit) in [(1, 0), (0, 1)] {
        let limit = f.regrade(&json!({"assertions":[{"kind":"max_turns","max":max}]}), &[], exit);
        assert_eq!(limit["rows"][0]["status"], "graded");
        assert_eq!(limit["rows"][0]["passed"], max == 1);
        assert_eq!(limit["scoring_failed"], 0);
    }
}

#[test]
fn fractional_score_does_not_change_when_read_from_a_receipt() {
    let f = Fixture::new();
    f.run(&experiment());
    let mut assertions = vec![json!({"kind":"reply_contains","substring":"Yes"}); 10];
    assertions.push(json!({"kind":"reply_contains","substring":"missing"}));
    let checks = json!({"assertions":assertions});
    let first = f.regrade(&checks, &["--out", "fraction.json"], 1);
    assert!((first["rows"][0]["score"].as_f64().unwrap() - 10.0 / 11.0).abs() < 1e-12);
    let repeat = f.regrade(&checks, &["--against", "fraction.json"], 1);
    assert_eq!(repeat["changed"], 0);
    assert!(repeat["rows"].as_array().unwrap().iter().all(|row| row["changed"] == false));
}

#[test]
fn rubric_requires_an_explicit_judge_and_accepts_offline_toml() {
    let f = Fixture::new();
    f.run(&experiment());
    let checks = json!({"assertions":[{"kind":"llm_rubric","rubric_id":"why","criterion":"Give a reason"}]});
    f.regrade(&checks, &["--plan"], 2);
    fs::write(
        f.0.join("checks.toml"),
        r#"
judge_model = "simulated-judge"
[judge_llm]
kind = "mock"
[[assertions]]
kind = "llm_rubric"
rubric_id = "why"
criterion = "Give a reason"
min_score = 0.0
"#,
    )
    .unwrap();
    let result = f.cli(&["regrade", "run", "--checks", "checks.toml", "--json", "--concurrency", "1"], 0);
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["episodes"], 2);
    assert_eq!(receipt["judge_cache_misses"], 2);
    assert_eq!(receipt["scoring_failed"], 0);
}

#[cfg(unix)]
#[test]
fn preview_does_not_run_a_hook_and_execution_never_runs_the_saved_hook() {
    let f = Fixture::new();
    let mut spec = experiment();
    spec["scenarios"][0]["assertions"] =
        json!([{"kind":"exec","name":"original","command":["sh","-c",r#"cat >/dev/null; echo old >> saved.log; echo '{"passed":true}'"#]}]);
    f.run(&spec);
    let saved = f.read("saved.log");
    let checks = json!({"assertions":[{"kind":"exec","name":"new","command":["sh","-c",
        r#"cat >> transcript.log; echo '{"passed":true}'"#]}]});
    let plan = f.regrade(&checks, &["--plan"], 0);
    assert_eq!(plan["external_checks"], 2);
    assert!(!f.0.join("transcript.log").exists());
    f.regrade(&checks, &["--out", "checks.json"], 2);
    assert!(!f.0.join("transcript.log").exists());
    f.regrade(&checks, &["--variant", "edit"], 0);
    let payload: Value = serde_json::from_slice(&f.read("transcript.log")).unwrap();
    assert_eq!(payload["scenario_id"], "plan");
    assert_eq!(payload["messages"].as_array().unwrap().last().unwrap()["content"], "Yes, because the plan includes it.");
    let secret = "synthetic-private-hook-diagnostic";
    let command = format!("cat >/dev/null; echo {secret} >&2; exit 7");
    let broken = json!({"assertions":[{"kind":"exec","name":"broken","command":["sh","-c",command]}]});
    fs::write(f.0.join("broken.json"), broken.to_string()).unwrap();
    for extra in [&["--out", "error-receipt.json"][..], &["--json"][..]] {
        let mut args = vec!["regrade", "run", "--checks", "broken.json"];
        args.extend(extra);
        let out = f.cli(&args, 2);
        assert!(!String::from_utf8_lossy(&out.stdout).contains(secret));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(secret));
    }
    let receipt = f.read("error-receipt.json");
    assert!(!String::from_utf8_lossy(&receipt).contains(secret));
    let errors: Value = serde_json::from_slice(&receipt).unwrap();
    assert_eq!(errors["scoring_failed"], 2);
    assert_eq!(f.read("saved.log"), saved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_rubric_calls_only_the_judge_and_a_threshold_edit_reuses_the_score() {
    let f = Fixture::new();
    let calls: Arc<Mutex<Vec<Value>>> = Arc::<Mutex<Vec<Value>>>::default();
    let seen = Arc::clone(&calls);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        json!({"kind":"open_ai","api_key_env":"RSIM_TEST_PROVIDER","base_url":format!("http://{}/v1", listener.local_addr().unwrap())});
    let app = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
        let seen = Arc::clone(&seen);
        async move {
            let content = if body["model"] == "original" { "Yes, saved response." } else { r#"{"score":0.7,"reasoning":"Useful"}"# };
            seen.lock().unwrap().push(body);
            Json(json!({"choices":[{"message":{"role":"assistant","content":content}}],"usage":{"prompt_tokens":100,"completion_tokens":20}}))
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut spec = experiment();
    spec["variants"].as_array_mut().unwrap().truncate(1);
    spec["llm"] = provider.clone();
    f.run(&spec);
    assert_eq!(calls.lock().unwrap().len(), 1);
    let mut checks = json!({"judge_llm":provider,"judge_model":"separate-judge",
        "assertions":[{"kind":"llm_rubric","rubric_id":"why","criterion":"Explains the answer","min_score":0.6}]});
    let preview = f.regrade(&checks, &["--plan"], 0);
    assert_eq!(preview["judge_checks"], 1);
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert!(!f.0.join("run/regrade-cache").exists());
    let paid = f.regrade(&checks, &["--out", "initial.json"], 0);
    assert_eq!(paid["judge_cache_misses"], 1);
    assert!(paid["judge_cost_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(calls.lock().unwrap().len(), 2);
    checks["assertions"][0]["min_score"] = json!(0.8);
    let cached = f.regrade(&checks, &["--against", "initial.json"], 1);
    assert_eq!(cached["changed"], 1);
    assert_eq!(cached["judge_cache_hits"], 1);
    assert_eq!(cached["judge_cost_usd"], 0.0);
    assert_eq!(calls.lock().unwrap().len(), 2);
    checks["assertions"][0]["criterion"] = json!("Explains the choice");
    f.regrade(&checks, &[], 1);
    f.regrade(&checks, &["--no-cache"], 1);
    let observed = calls.lock().unwrap();
    assert_eq!(observed.len(), 4);
    assert_eq!(observed[0]["model"], "original");
    for request in &observed[1..] {
        assert_eq!(request["model"], "separate-judge");
        assert!(request["messages"][1]["content"].as_str().unwrap().contains("Yes, saved response."));
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_judge_that_thinks_first_has_room_for_its_verdict() {
    let f = Fixture::new();
    let mut spec = experiment();
    spec["variants"].as_array_mut().unwrap().truncate(1);
    f.run(&spec);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let judge =
        json!({"kind":"anthropic","api_key_env":"RSIM_TEST_PROVIDER","base_url":format!("http://{}", listener.local_addr().unwrap())});
    let app = Router::new().fallback(post(|Json(body): Json<Value>| async move {
        let verdict = json!({"type":"text","text":r#"{"score":0.9,"reasoning":"Useful"}"#});
        let fits = body["max_tokens"].as_u64().unwrap() > 4000;
        Json(json!({"id":"m","type":"message","role":"assistant","model":body["model"],
            "content":if fits { json!([verdict]) } else { json!([]) },
            "stop_reason":if fits { "end_turn" } else { "max_tokens" },
            "usage":{"input_tokens":100,"output_tokens":20}}))
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let checks = json!({"judge_llm":judge,"judge_model":"separate-judge",
        "assertions":[{"kind":"llm_rubric","rubric_id":"why","criterion":"Explains the answer","min_score":0.6}]});
    let receipt = f.regrade(&checks, &[], 0);
    assert_eq!(receipt["scoring_failed"], 0);
    assert_eq!(receipt["rows"][0]["passed"], true);
    server.abort();
}

#[test]
fn supports_composable_validators_and_explicit_decision_checks_on_frozen_runs() {
    let f = Fixture::new();
    f.run(&experiment());

    // Decision check without explicit decision_llm must be rejected (never inherits from SimPack).
    let missing_provider = json!({
        "validators": [{
            "kind": "decision",
            "name": "explains",
            "question": "Did the reply explain why?"
        }]
    });
    f.regrade(&missing_provider, &["--plan"], 2);

    // Composable all/not + mock decision_llm evaluates cleanly and caches verdicts.
    let checks = json!({
        "decision_llm": {
            "kind": "mock",
            "rules": [
                { "contains": "because", "probability": 0.96 },
                { "probability": 0.10 }
            ]
        },
        "decision_model": "mock-decision",
        "validators": [{
            "kind": "all",
            "name": "explained_and_affirmative",
            "validators": [
                { "kind": "not", "validator": { "kind": "reply_contains", "substring": "sorry" } },
                { "kind": "decision", "name": "has_reason", "question": "Did it give a reason?", "min_probability": 0.85 }
            ]
        }]
    });
    let plan = f.regrade(&checks, &["--plan"], 0);
    assert_eq!(plan["judge_checks"], 2);
    assert_eq!(plan["simulated_judge"], true);

    let first = f.regrade(&checks, &["--out", "dec.json"], 1);
    assert_eq!(first["episodes"], 2);
    assert_eq!(first["failed"], 1);
    assert_eq!(first["scoring_failed"], 0);
    assert_eq!(first["judge_cache_misses"], 2);
    let rows = first["rows"].as_array().unwrap();
    assert_eq!(rows.iter().find(|r| r["variant_id"] == "edit").unwrap()["passed"], true);
    let base_row = rows.iter().find(|r| r["variant_id"] == "base").unwrap();
    assert_eq!(base_row["passed"], false);
    assert_eq!(base_row["failed_checks"], json!(["all(explained_and_affirmative) > decision(has_reason)"]));

    // Repeating against the same frozen run hits decision cache.
    let repeat = f.regrade(&checks, &["--against", "dec.json"], 1);
    assert_eq!(repeat["changed"], 0);
    assert_eq!(repeat["judge_cache_hits"], 2);
    assert_eq!(repeat["judge_cache_misses"], 0);

    // Per-check mock provider nested inside `all` without top-level `decision_llm` still flags `simulated_judge`.
    let per_check_mock = json!({
        "validators": [{
            "kind": "all",
            "name": "nested_per_check_mock",
            "validators": [{
                "kind": "decision",
                "name": "has_reason",
                "question": "Did it give a reason?",
                "min_probability": 0.85,
                "provider": {
                    "kind": "mock",
                    "rules": [
                        { "contains": "because", "probability": 0.96 },
                        { "probability": 0.10 }
                    ]
                }
            }]
        }]
    });
    let per_check_plan = f.regrade(&per_check_mock, &["--plan"], 0);
    assert_eq!(per_check_plan["simulated_judge"], true);
    let per_check_receipt = f.regrade(&per_check_mock, &[], 1);
    assert_eq!(per_check_receipt["simulated_judge"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn regrade_decision_pricing_plan_wording_and_nested_failures() {
    let f = Fixture::new();
    let mut spec = experiment();
    spec["variants"].as_array_mut().unwrap().truncate(1);
    f.run(&spec);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/decisions",
        post(|| async {
            Json(json!({
                "answers": [{ "type": "predicate", "probability": 0.95 }],
                "usage": { "input_tokens": 50, "output_tokens": 5 }
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let checks = json!({
        "decision_llm": { "kind": "open_ai", "base_url": base_url, "api_key_env": "RSIM_TEST_PROVIDER" },
        "decision_model": "custom-decider",
        "validators": [{
            "kind": "all",
            "name": "outer",
            "validators": [{
                "kind": "decision",
                "name": "has_reason",
                "question": "Did it explain?",
                "min_probability": 0.8
            }]
        }]
    });
    fs::write(f.0.join("dec-checks.json"), checks.to_string()).unwrap();

    let run_live_regrade = |extra: &[&str], expected: i32| {
        let mut cmd = vec!["regrade", "run", "--checks", "dec-checks.json", "--pricing-source", "none"];
        cmd.extend(extra);
        let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
            .current_dir(&f.0)
            .env_remove("RSIM_OFFLINE")
            .env("NO_PROXY", "127.0.0.1")
            .env("RSIM_TEST_PROVIDER", "fixture")
            .env("XDG_CONFIG_HOME", &f.0)
            .env("RSIM_PRICING_CACHE_PATH", f.0.join("prices.json"))
            .args(&cmd)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(expected), "{cmd:?}: {out:?}");
        out
    };

    let plan_human = run_live_regrade(&["--plan"], 0);
    let plan_text = String::from_utf8_lossy(&plan_human.stdout);
    assert!(plan_text.contains("configured judge budget cap"), "{plan_text}");
    assert!(plan_text.contains("not a spend estimate"), "{plan_text}");
    assert!(!plan_text.contains("estimated judge budget"), "{plan_text}");
    assert!(plan_text.contains("custom-decider"), "{plan_text}");

    let missing_pricing_out = run_live_regrade(&["--json"], 2);
    let missing_receipt: Value = serde_json::from_slice(&missing_pricing_out.stdout).unwrap();
    let row = &missing_receipt["rows"][0];
    assert_eq!(row["failed_checks"], json!(["all(outer) > decision(has_reason)"]));
    let err = row["scoring_error"].as_str().unwrap();
    assert!(err.contains("Missing pricing for the decision model"), "{err}");

    fs::write(
        f.0.join("prices.toml"),
        "[model_pricing.\"custom-decider\"]\ninput_per_m = 1.0\noutput_per_m = 2.0\ncache_write_per_m = 0.0\ncache_read_per_m = 0.0\n",
    )
    .unwrap();
    let priced_out = run_live_regrade(&["--pricing-file", "prices.toml", "--json"], 0);
    let priced_receipt: Value = serde_json::from_slice(&priced_out.stdout).unwrap();
    assert_eq!(priced_receipt["scoring_failed"], 0);
    assert_eq!(priced_receipt["rows"][0]["passed"], true);
    assert!(priced_receipt["rows"][0]["judge_input_tokens"].as_u64().unwrap() > 0);
    assert!(priced_receipt["judge_cost_usd"].as_f64().unwrap() > 0.0);

    let secret = "synthetic-nested-exec-secret";
    let nested_exec = json!({
        "assertions": [{
            "kind": "all",
            "name": "wrapped",
            "validators": [{
                "kind": "exec",
                "name": "broken",
                "command": ["sh", "-c", format!("cat >/dev/null; echo {secret} >&2; exit 7")]
            }]
        }]
    });
    let receipt = f.regrade(&nested_exec, &[], 2);
    let nested_row = &receipt["rows"][0];
    assert_eq!(nested_row["failed_checks"], json!(["all(wrapped) > exec(broken)"]));
    let err = nested_row["scoring_error"].as_str().unwrap();
    assert!(err.contains("External check failed"), "{err}");
    assert!(!receipt.to_string().contains(secret));

    server.abort();
}
