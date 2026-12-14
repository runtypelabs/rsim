use serde_json::{Value, json};
use std::fs;
use std::process::Command;

#[test]
fn native_replay_reports_misses_and_argument_substitutions_without_fake_passes() {
    let dir = std::env::temp_dir().join(format!("rsim-report-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("spec.json");
    let seeds = dir.join("seeds.json");
    let mut spec = json!({
        "name":"replay reporting","trials":1,"concurrency":1,"wave_cache_warming":false,"llm":{"kind":"mock","base_latency_ms":0,"rules":[{"unless_tool_called":"lookup_order","user_contains":"ORD-123","call_tool":"lookup_order","call_args":{"order_id":"ORD-123"}},{"user_contains":"ORD-123","reply":"Order delivered."}],"default_reply":"Order delivered."},
        "world":{"tools":[{"name":"lookup_order","description":"lookup","mode":"recorded","input_schema":{"type":"object"}}]},
        "variants":[{"id":"base","name":"baseline","system_prompt":"Help with orders."}],
        "scenarios":[], "trace_seeds_file":"seeds.json", "grade_trace_seeds":false
    });
    let covered = json!({"id":"covered","openingMessages":[{"role":"user","content":"Check order ORD-123"}],
        "recordedToolCalls":[{"callIndex":0,"toolName":"lookup_order","input":{"order_id":"other"},"output":{"status":"delivered"}}]});
    let missing = json!({"id":"missing","openingMessages":[{"role":"user","content":"Check order ORD-123"}]});
    let run = |spec: &Value, seeds_value: Value, expected_status: i32| {
        fs::write(&path, spec.to_string()).unwrap();
        fs::write(&seeds, seeds_value.to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_rsim"))
            .env("RSIM_PRICING_SOURCE", "none")
            .arg("run")
            .arg(&path)
            .args(["--no-cache", "--out-dir"])
            .arg(&dir)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(expected_status), "{}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let ungraded = run(&spec, json!([covered]), 0);
    assert_eq!(ungraded["variants"][0]["completed"], 0);
    assert_eq!(ungraded["next_step"]["action"], "NO_OUTCOME_GRADING");
    assert_eq!(ungraded["replay_coverage"]["differentArgs"], 1);
    let html = fs::read_to_string(ungraded["html_report"].as_str().unwrap()).unwrap();
    assert!(html.contains("No outcome grading configured"));
    assert!(html.contains("Served for different arguments"));
    spec["grade_trace_seeds"] = json!(true);
    let report = run(&spec, json!([covered, missing]), 0);
    assert_eq!(report["replay_coverage"]["episodesWithMisses"], 1);
    assert_eq!(report["variants"][0]["completed"], 1);
    assert_eq!(report["variants"][0]["ungraded"], 1);
    assert_eq!(report["variants"][0]["replay_metrics"]["episodes"], 1);
    assert_eq!(report["next_step"]["action"], "REVIEW_SINGLE_VARIANT");
    let html = fs::read_to_string(report["html_report"].as_str().unwrap()).unwrap();
    assert!(html.contains("Recorded-answer coverage: 1/2 (50.0%)"));
    assert!(html.contains("Not comparable"));
    fs::remove_dir_all(dir).unwrap();
}
