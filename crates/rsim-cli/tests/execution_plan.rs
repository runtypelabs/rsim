#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("rsim-plan-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn run(&self, spec: &Value, extra: &[&str]) -> (i32, Value) {
        self.run_with_pricing(spec, extra, None)
    }

    fn run_with_pricing(&self, spec: &Value, extra: &[&str], pricing_url: Option<&str>) -> (i32, Value) {
        fs::write(self.0.join("spec.json"), spec.to_string()).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsim"));
        cmd.current_dir(&self.0).env("XDG_CONFIG_HOME", &self.0).env("RSIM_PRICING_CACHE_PATH", self.0.join("pricing.json"));
        cmd.args(["run", "spec.json", "--json", "--out-dir", "out", "--no-html", "--no-simpacks"]);
        if let Some(url) = pricing_url {
            cmd.env("RSIM_OFFLINE", "0").env("NO_PROXY", "127.0.0.1").args(["--pricing-source", "auto", "--pricing-url", url]);
        } else {
            cmd.env("RSIM_OFFLINE", "1").args(["--pricing-source", "none"]);
        }
        let out = cmd.args(extra).output().unwrap();
        (
            out.status.code().unwrap(),
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr))),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn experiment() -> Value {
    json!({
        "name":"planning","trials":2,"world":{"tools":[]},
        "llm":{"kind":"mock","base_latency_ms":0,"jitter_ms":0,"rules":[{"user_contains":"why","reply":"Included"}]},
        "variants":[
            {"id":"base","name":"Base","model":"mock","system_prompt":"Explain"},
            {"id":"edit","name":"Edit","model":"mock","system_prompt":"Explain","skills":[{"name":"policy","content":"private skill text"}]}
        ],
        "scenarios":[{"id":"s","name":"Plan","persona":"User","goal":"Choose","opening_message":"why",
                      "assertions":[{"kind":"reply_contains","substring":"Included","critical":true}]}]
    })
}

#[test]
fn plan_never_runs_a_process_or_creates_run_artifacts() {
    let tmp = Fixture::new();
    let mut spec = experiment();
    spec["target"] = json!({"kind":"cli_command","command":["missing-executable"]});
    spec["variants"][0]["mutation"] = json!({"wire_hook":["missing-hook"]});
    spec["scenarios"][0]["assertions"][0] = json!({"kind":"llm_rubric","rubric_id":"explains","criterion":"private criterion"});
    let (code, plan) = tmp.run(&spec, &["--plan", "--margin", "0.05"]);
    assert_eq!(code, 0);
    assert_eq!(plan["planned_episodes"], 4);
    assert_eq!(plan["judge_checks"], 4);
    assert_eq!(plan["pre_run_estimate"]["clusters"], 1);
    assert_eq!(plan["variants"][1]["changes"], json!(["injected skills", "wire mutation"]));
    assert!(plan["estimated_fresh_cost_usd"].is_null());
    assert!(plan["warnings"].to_string().contains("Mock judge"));
    assert!(plan["warnings"].to_string().contains("external target still runs and may incur real costs"));
    assert!(!plan["warnings"].to_string().contains("Mock target:"));
    assert!(!plan.to_string().contains("private"));
    assert!(!tmp.0.join("out").exists());
}

#[test]
fn grouping_labels_reuse_cached_episodes_but_relabel_the_results() {
    let tmp = Fixture::new();
    let mut spec = experiment();
    let (_, cold) = tmp.run(&spec, &[]);
    assert_eq!(cold["cache_hits"], 0);
    spec["scenarios"][0]["set"] = json!("support");
    spec["scenarios"][0]["cluster"] = json!("shared-source");
    let (_, plan) = tmp.run(&spec, &["--plan"]);
    assert_eq!(plan["cache_matches"], 4);
    assert_eq!(plan["fresh_episodes"], 0);
    let (_, warm) = tmp.run(&spec, &[]);
    assert_eq!(warm["cache_hits"], 4);
    assert_eq!(warm["sets"][0]["set"], "support");
    assert_eq!(warm["scenario_results"][0]["cluster"], "shared-source");
}

#[test]
fn a_new_run_budget_does_not_charge_for_completed_trials_again() {
    let tmp = Fixture::new();
    let mut spec = experiment();
    let (_, cold) = tmp.run(&spec, &[]);
    assert!(cold["total_cost_usd"].as_f64().unwrap() > 0.0);
    let (_, plan) = tmp.run(&spec, &["--budget", "0.001", "--plan"]);
    assert_eq!(plan["cache_matches"], 4);
    let (_, warm) = tmp.run(&spec, &["--budget", "0.001"]);
    assert_eq!(warm["cache_hits"], 4);
    assert_eq!(warm["total_cost_usd"], 0.0);
    spec["episode_budget_usd"] = json!(0.001);
    let (_, changed) = tmp.run(&spec, &["--budget", "0.001", "--plan"]);
    assert_eq!(changed["cache_matches"], 0);
}

#[test]
fn preview_with_missing_auto_pricing_never_fetches_or_quotes_warm_trials() {
    let tmp = Fixture::new();
    let spec = experiment();
    let (_, cold) = tmp.run(&spec, &[]);
    assert!(cold["total_cost_usd"].as_f64().unwrap() > 0.0);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/pricing", listener.local_addr().unwrap());
    let (code, plan) = tmp.run_with_pricing(&spec, &["--plan", "--trials", "4"], Some(&url));
    assert_eq!(code, 0);
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    assert!(!tmp.0.join("pricing.json").exists());
    assert_eq!(plan["cache_matches"], 4);
    assert_eq!(plan["fresh_episodes"], 4);
    assert_eq!(plan.get("estimated_fresh_cost_usd"), Some(&Value::Null));
    assert!(plan["warnings"].to_string().contains("Pricing needs a refresh"));
    let (_, pinned) = tmp.run_with_pricing(&spec, &["--plan", "--trials", "4", "--no-pricing-fetch"], Some(&url));
    assert!(pinned["estimated_fresh_cost_usd"].as_f64().unwrap() > 0.0);
}

#[test]
fn a_critical_limit_still_blocks_an_otherwise_ungraded_single_variant_replay() {
    let tmp = Fixture::new();
    let mut spec = experiment();
    spec["scenarios"][0]["trace_seed"] = json!({"id":"recording","openingMessages":[{"role":"user","content":"why"}]});
    for (limit, expected_exit) in [(0, 1), (1, 0)] {
        spec["scenarios"][0]["assertions"] = json!([{"kind":"max_turns","max":limit,"critical":true}]);
        let (code, report) = tmp.run(&spec, &["--variant", "base", "--trials", "1"]);
        assert_eq!(code, expected_exit, "{report}");
        assert_eq!(report["scenario_results"][0]["status"], "ungraded");
        assert_eq!(report["variants"][0]["critical"]["episodes"], 1);
        assert_eq!(report["variants"][0]["critical"]["failed"], expected_exit);
    }
}

#[test]
fn preview_matches_warm_run_and_invalidates_only_the_changed_variant() {
    let tmp = Fixture::new();
    let mut spec = experiment();
    let (code, cold) = tmp.run(&spec, &["--margin", "0.05"]);
    assert_eq!(code, 3);
    assert_eq!(cold["cache_hits"], 0);
    let saved = fs::read(tmp.0.join("out/report.json")).unwrap();
    let (_, warm) = tmp.run(&spec, &["--plan", "--trials", "4"]);
    assert_eq!(warm["cache_matches"], 4);
    assert_eq!(warm["fresh_episodes"], 4);
    assert!(warm["estimated_fresh_cost_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(saved, fs::read(tmp.0.join("out/report.json")).unwrap());
    let (_, forced) = tmp.run(&spec, &["--plan", "--no-cache"]);
    assert_eq!(forced["cache_matches"], 0);
    spec["variants"][1]["skills"][0]["content"] = json!("new policy");
    let (_, plan) = tmp.run(&spec, &["--plan"]);
    assert_eq!(plan["cache_matches"], 2);
    assert_eq!(plan["variants"][1]["fresh_episodes"], 2);
    assert!(plan["estimated_fresh_cost_usd"].is_null());
    let (_, after) = tmp.run(&spec, &[]);
    assert_eq!(plan["cache_matches"], after["cache_hits"]);
}

#[test]
fn preview_and_execution_warn_when_a_tool_is_missing() {
    let tmp = Fixture::new();
    let mut spec = experiment();
    spec["variants"][1]["tool_surface"] = json!({"hide_tools":["missing_tool"]});
    for args in [&["--plan"][..], &[][..]] {
        let (_, result) = tmp.run(&spec, args);
        assert!(result["warnings"].to_string().contains("missing_tool"));
    }
}

#[test]
fn promoting_candidate_to_baseline_and_adding_unrelated_pricing_reuses_cache() {
    let tmp = Fixture::new();
    let mut spec = experiment();
    let (_, cold) = tmp.run(&spec, &[]);
    assert_eq!(cold["cache_hits"], 0);

    spec["model_pricing"] = json!({
        "unused-model": { "input_per_m": 1.0, "output_per_m": 2.0, "cache_write_per_m": 0.0, "cache_read_per_m": 0.0 }
    });
    let promoted = spec["variants"][1].clone();
    spec["variants"] = json!([
        {
            "id": promoted["id"],
            "name": "Promoted Baseline",
            "is_baseline": true,
            "model": promoted["model"],
            "system_prompt": promoted["system_prompt"],
            "skills": promoted["skills"]
        }
    ]);
    let (_, warm_plan) = tmp.run(&spec, &["--plan"]);
    assert_eq!(warm_plan["cache_matches"], 2);
    assert_eq!(warm_plan["fresh_episodes"], 0);
    let (_, warm_run) = tmp.run(&spec, &[]);
    assert_eq!(warm_run["cache_hits"], 2);
    let episodes = fs::read_to_string(tmp.0.join("out/episodes.jsonl")).unwrap();
    for line in episodes.lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        assert_eq!(row["variant_id"], promoted["id"]);
        assert_eq!(row["variant_name"], "Promoted Baseline");
    }
}
