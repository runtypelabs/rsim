use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rsim-engine-deepening-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rsim_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rsim"))
}

fn run_rsim(args: &[&str], cwd: &Path) -> Output {
    let mut cmd = Command::new(rsim_bin());
    cmd.args(args)
        .current_dir(cwd)
        .env("RSIM_OFFLINE", "1")
        .env("XDG_CONFIG_HOME", cwd)
        .env("RSIM_PRICING_CACHE_PATH", cwd.join("pricing-cache.json"));
    if args.first() == Some(&"run") {
        cmd.args(["--pricing-source", "none"]);
    }
    cmd.output().expect("spawn rsim")
}

fn read_episodes(out_dir: &Path) -> Vec<Value> {
    let raw = fs::read_to_string(out_dir.join("episodes.jsonl")).expect("read episodes.jsonl");
    raw.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).expect("parse episode json")).collect()
}

fn two_turn_handler_spec(apply_sql: &str, unused_desc: &str, unused_resp: &str, guards: &Value) -> Value {
    json!({
        "name": "causal-prefix-parity",
        "trials": 1,
        "concurrency": 2,
        "world": {
            "schema_sql": "CREATE TABLE accounts (id TEXT PRIMARY KEY, balance INTEGER NOT NULL);",
            "seed_sql": "INSERT INTO accounts (id, balance) VALUES ('acct-1', 100);",
            "tools": [
                {
                    "name": "lookup_balance",
                    "description": "Look up current account balance.",
                    "read_only": true,
                    "mode": "query_one",
                    "sql": "SELECT id, balance FROM accounts WHERE id = :id",
                    "params": [{"name": "id", "param_type": "string", "required": true}]
                },
                {
                    "name": "apply_credit",
                    "description": "Apply a credit adjustment to the account.",
                    "read_only": false,
                    "mode": "execute",
                    "sql": apply_sql,
                    "params": [{"name": "id", "param_type": "string", "required": true}]
                },
                {
                    "name": "unused_tool",
                    "description": unused_desc,
                    "read_only": true,
                    "mode": "static",
                    "input_schema": {"type": "object", "properties": {}},
                    "response": {"status": unused_resp}
                }
            ]
        },
        "llm": {
            "kind": "mock",
            "base_latency_ms": 2,
            "jitter_ms": 0,
            "rules": [
                {
                    "user_contains": "apply credit",
                    "unless_tool_called": "apply_credit",
                    "call_tool": "apply_credit",
                    "tool_args": {"id": "acct-1"}
                },
                {
                    "user_contains": "apply credit",
                    "reply": "Credit step complete."
                },
                {
                    "user_contains": "check balance",
                    "unless_tool_called": "lookup_balance",
                    "call_tool": "lookup_balance",
                    "tool_args": {"id": "acct-1"}
                },
                {
                    "user_contains": "check balance",
                    "reply": "Balance checked."
                },
                {
                    "reply": "Done."
                }
            ]
        },
        "variants": [
            {
                "id": "v1",
                "name": "V1",
                "is_baseline": true,
                "model": "mock-priced",
                "system_prompt": "Follow user instructions carefully.",
                "guards": guards
            }
        ],
        "model_pricing": {
            "mock-priced": {
                "input_per_m": 1.0,
                "output_per_m": 2.0,
                "cache_read_per_m": 0.1,
                "cache_write_per_m": 1.25
            }
        },
        "scenarios": [
            {
                "id": "s1",
                "name": "Check then credit",
                "persona": "customer",
                "goal": "check balance then credit",
                "opening_message": "Please check balance for acct-1",
                "follow_ups": ["Now apply credit to acct-1"],
                "max_turns": 2,
                "assertions": [
                    {"kind": "tool_called", "tool": "lookup_balance"},
                    {"kind": "tool_called", "tool": "apply_credit"},
                    {"kind": "reply_contains", "substring": "Credit step complete"}
                ]
            }
        ]
    })
}

#[test]
fn forecast_backtest_and_per_cell_telemetry_leave_unknowns_blank() {
    let dir = TempDir::new().unwrap();
    let spec_path = dir.path().join("spec.json");
    let out_dir = dir.path().join("out");

    // 1. Cold run with 2 trials populates cache with real measured costs and latencies.
    let mut spec = two_turn_handler_spec("UPDATE accounts SET balance = balance + 25 WHERE id = :id", "Unused helper.", "v1", &json!([]));
    spec["trials"] = json!(2);
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

    let run1 = run_rsim(&["run", spec_path.to_str().unwrap(), "--out-dir", out_dir.to_str().unwrap(), "--no-html", "--json"], dir.path());
    assert!(run1.status.success(), "stderr={}", String::from_utf8_lossy(&run1.stderr));
    let report1: Value = serde_json::from_slice(&run1.stdout).unwrap();
    assert!(report1["rate_limits"].is_object());
    let cells1 = report1["cell_telemetry"].as_array().expect("cell_telemetry");
    assert_eq!(cells1.len(), 1);
    assert_eq!(cells1[0]["fresh_episodes"], 2);
    assert!(cells1[0]["agent_cost_usd"].as_f64().unwrap() > 0.0);
    // Cold pre-run had 0 cached observations, so forecast backtest records unknown cells instead of inventing guesses.
    assert_eq!(report1["forecast_backtest"]["cells_unknown"], 1);
    assert!(report1["forecast_backtest"]["predicted_cost_usd"].is_null());

    let eps1 = read_episodes(&out_dir);
    assert_eq!(eps1.len(), 2);
    assert_eq!(eps1[0]["telemetry"]["cache_status"], "fresh");
    assert!(eps1[0]["telemetry"]["agent_cost_usd"].as_f64().unwrap() > 0.0);
    let llm_ms: u64 = eps1.iter().map(|e| e["telemetry"]["agent_llm_ms"].as_u64().unwrap()).sum();
    let tool_us: u64 = eps1.iter().flat_map(|e| e["tool_calls"].as_array().unwrap()).map(|t| t["exec_us"].as_u64().unwrap()).sum();
    let grade_us: u64 = eps1.iter().map(|e| e["grade"]["grade_us"].as_u64().unwrap()).sum();
    assert_eq!(report1["agent_llm_ms"], llm_ms);
    assert_eq!(report1["tool_exec_ms"], tool_us / 1_000);
    assert_eq!(report1["grading_ms"], grade_us / 1_000);
    assert!(report1.get("simulator_ms").is_none(), "scripted turns did not invoke a model");
    let report: rsim_core::scheduler::RunReport = serde_json::from_value(report1.clone()).unwrap();
    let compact = serde_json::to_value(report.without_scenario_results()).unwrap();
    assert!(compact.get("scenario_results").is_none());
    for field in ["agent_llm_ms", "tool_exec_ms", "grading_ms", "simulator_ms"] {
        assert_eq!(compact.get(field), report1.get(field));
    }

    // 2. Scale trials 2 -> 4: --plan now has priced observations and forecasts the 2 fresh trials.
    spec["trials"] = json!(4);
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
    let plan2 = run_rsim(&["run", spec_path.to_str().unwrap(), "--out-dir", out_dir.to_str().unwrap(), "--plan", "--json"], dir.path());
    assert!(plan2.status.success(), "stderr={}", String::from_utf8_lossy(&plan2.stderr));
    let preview2: Value = serde_json::from_slice(&plan2.stdout).unwrap();
    assert_eq!(preview2["cache_matches"], 2);
    assert_eq!(preview2["fresh_episodes"], 2);
    assert!(preview2["forecast"]["predicted_total_cost_usd"].as_f64().unwrap() > 0.0);
    assert!(preview2["forecast"]["predicted_wall_ms"].is_u64());
    assert_eq!(preview2["forecast"]["unknown_cells"], 0);

    // Execute the 4-trial run and verify forecast_backtest evaluates actual vs. predicted!
    let run2 = run_rsim(&["run", spec_path.to_str().unwrap(), "--out-dir", out_dir.to_str().unwrap(), "--no-html", "--json"], dir.path());
    assert!(run2.status.success(), "stderr={}", String::from_utf8_lossy(&run2.stderr));
    let report2: Value = serde_json::from_slice(&run2.stdout).unwrap();
    assert_eq!(report2["cache_hits"], 2);
    assert_eq!(report2["forecast_backtest"]["cells_evaluated"], 1);
    assert_eq!(report2["forecast_backtest"]["cells_unknown"], 0);
    assert!(report2["forecast_backtest"]["cost_error_usd"].is_f64());
    assert!(report2["forecast_backtest"]["wall_ms_error"].is_i64());
    let fresh_llm_ms: u64 = read_episodes(&out_dir).iter().map(|e| e["telemetry"]["agent_llm_ms"].as_u64().unwrap()).sum();
    assert_eq!(report2["agent_llm_ms"], fresh_llm_ms);
    let cached = run_rsim(&["run", spec_path.to_str().unwrap(), "--out-dir", out_dir.to_str().unwrap(), "--no-html", "--json"], dir.path());
    assert!(cached.status.success());
    let cached: Value = serde_json::from_slice(&cached.stdout).unwrap();
    assert_eq!(cached["cache_hits"], 4);
    for field in ["agent_llm_ms", "tool_exec_ms", "grading_ms", "simulator_ms"] {
        assert!(cached.get(field).is_none(), "a replayed result must not report a fresh {field}");
    }

    // 3. Add a brand-new uncached variant: run-level forecast must stay null (unknown_cells == 1).
    spec["variants"].as_array_mut().unwrap().push(json!({
        "id": "v2",
        "name": "V2",
        "model": "mock-priced",
        "system_prompt": "Completely new prompt."
    }));
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
    let plan3 = run_rsim(&["run", spec_path.to_str().unwrap(), "--out-dir", out_dir.to_str().unwrap(), "--plan", "--json"], dir.path());
    assert!(plan3.status.success());
    let preview3: Value = serde_json::from_slice(&plan3.stdout).unwrap();
    assert_eq!(preview3["forecast"]["unknown_cells"], 1);
    assert!(preview3["forecast"]["predicted_total_cost_usd"].is_null());
    assert!(preview3["forecast"]["predicted_wall_ms"].is_null());
}

#[test]
fn reused_prefix_counts_target_cost_once_against_the_episode_limit() {
    let dir = TempDir::new().unwrap();
    let spec_path = dir.path().join("spec.json");
    let seed = dir.path().join("seed");
    let full = dir.path().join("full");
    let reused = dir.path().join("reused");
    let mut spec = two_turn_handler_spec("UPDATE accounts SET balance = balance + 25 WHERE id = :id", "Unused helper.", "v1", &json!([]));
    let pricing = &mut spec["model_pricing"]["mock-priced"];
    pricing["cache_read_per_m"] = json!(1.0);
    pricing["cache_write_per_m"] = json!(1.0);
    let run = |input: &Value, out: &Path, flag: &str| {
        fs::write(&spec_path, serde_json::to_vec(input).unwrap()).unwrap();
        let mut args = vec!["run", spec_path.to_str().unwrap(), "--out-dir", out.to_str().unwrap(), "--no-html", "--json"];
        if !flag.is_empty() {
            args.push(flag);
        }
        let result = run_rsim(&args, dir.path());
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        read_episodes(out).remove(0)
    };
    let cost = run(&spec, &seed, "--no-cache")["cost_usd"].as_f64().unwrap();
    spec["episode_budget_usd"] = json!(cost + 0.000_001);
    let baseline = run(&spec, &reused, "");
    spec["world"]["tools"][1]["sql"] = json!("UPDATE accounts SET balance = balance + 75 WHERE id = :id");
    let expected = run(&spec, &full, "--no-cache");
    let actual = run(&spec, &reused, "--causal-prefix-reuse");
    assert_eq!(actual["telemetry"]["reused_prefix_turns"], 1);
    assert_eq!(actual["grade"]["passed"], true);
    assert_eq!(actual["final_world_tables"], expected["final_world_tables"]);
    let prefix = baseline["turns"][0]["cost_usd_after_turn"].as_f64().unwrap();
    assert!(prefix > 0.0);
    assert!((actual["cost_usd"].as_f64().unwrap() + prefix - expected["cost_usd"].as_f64().unwrap()).abs() < 1e-9);
}

#[test]
fn causal_prefix_reuse_matches_forced_full_and_restarts_on_surface_changes() {
    let dir = TempDir::new().unwrap();
    let spec_path = dir.path().join("spec.json");
    let reuse_out = dir.path().join("reuse_out");
    let full_out = dir.path().join("full_out");

    // Populate prefix_cache with baseline handler (+25).
    let base_spec = two_turn_handler_spec("UPDATE accounts SET balance = balance + 25 WHERE id = :id", "Unused helper.", "v1", &json!([]));
    fs::write(&spec_path, serde_json::to_string_pretty(&base_spec).unwrap()).unwrap();
    let seed_run =
        run_rsim(&["run", spec_path.to_str().unwrap(), "--out-dir", reuse_out.to_str().unwrap(), "--no-html", "--json"], dir.path());
    assert!(seed_run.status.success(), "stderr={}", String::from_utf8_lossy(&seed_run.stderr));

    // Case A: Handler-only SQL change on turn-1 tool `apply_credit` (+25 -> +75).
    let handler_changed =
        two_turn_handler_spec("UPDATE accounts SET balance = balance + 75 WHERE id = :id", "Unused helper.", "v1", &json!([]));
    fs::write(&spec_path, serde_json::to_string_pretty(&handler_changed).unwrap()).unwrap();

    // Preview detects 1 causal prefix reuse!
    assert_handler_change_reuses_prefix(&dir, &spec_path, &reuse_out, &full_out);

    // Case B: Handler-only change on an UNUSED tool (`unused_tool` response v1 -> v2) -> full generation reuse ($0 target LLM).
    let unused_handler_changed = two_turn_handler_spec(
        "UPDATE accounts SET balance = balance + 75 WHERE id = :id",
        "Unused helper.",
        "v2-never-invoked",
        &json!([]),
    );
    fs::write(&spec_path, serde_json::to_string_pretty(&unused_handler_changed).unwrap()).unwrap();
    let run_b = run_rsim(
        &["run", spec_path.to_str().unwrap(), "--out-dir", reuse_out.to_str().unwrap(), "--causal-prefix-reuse", "--no-html", "--json"],
        dir.path(),
    );
    assert!(run_b.status.success(), "stderr={}", String::from_utf8_lossy(&run_b.stderr));
    let report_b: Value = serde_json::from_slice(&run_b.stdout).unwrap();
    assert_eq!(report_b["regraded_episodes"], 1);
    assert_eq!(report_b["causal_prefix_reused_episodes"], 1);
    assert_eq!(report_b["total_cost_usd"], 0.0);

    // Case C: Add an enforced CallBudget(0) guard on turn-1 tool `apply_credit` -> forks at turn 1 and matches forced-full!
    let guard_spec = two_turn_handler_spec(
        "UPDATE accounts SET balance = balance + 75 WHERE id = :id",
        "Unused helper.",
        "v2-never-invoked",
        &json!([{
            "id": "block-credit",
            "name": "Block credit",
            "tool": "apply_credit",
            "mode": "enforced",
            "rule": {"kind": "call_budget", "maxCalls": 0, "scope": "session"},
            "onViolation": {
                "action": "block",
                "errorDesign": {"code": "BLOCKED", "message": "Credits require manual approval."}
            }
        }]),
    );
    fs::write(&spec_path, serde_json::to_string_pretty(&guard_spec).unwrap()).unwrap();
    assert_added_guard_forks_and_matches_full(&dir, &spec_path, &reuse_out, &full_out);

    // Case D: Surface/catalog change (`unused_tool` description changed) MUST invalidate prefix reuse and restart from turn 0!
    let desc_changed = two_turn_handler_spec(
        "UPDATE accounts SET balance = balance + 75 WHERE id = :id",
        "CHANGED DESCRIPTION VISIBLE AT TURN 0.",
        "v2-never-invoked",
        &json!([]),
    );
    fs::write(&spec_path, serde_json::to_string_pretty(&desc_changed).unwrap()).unwrap();
    let plan_d = run_rsim(
        &["run", spec_path.to_str().unwrap(), "--out-dir", reuse_out.to_str().unwrap(), "--plan", "--causal-prefix-reuse", "--json"],
        dir.path(),
    );
    assert!(plan_d.status.success());
    let preview_d: Value = serde_json::from_slice(&plan_d.stdout).unwrap();
    assert_eq!(preview_d["cache_matches"], 0);
    assert_eq!(preview_d["regrade_matches"].as_u64().unwrap_or(0), 0);
    assert_eq!(preview_d["prefix_reuse_matches"].as_u64().unwrap_or(0), 0);
    assert_eq!(preview_d["fresh_episodes"], 1);
}

fn assert_handler_change_reuses_prefix(dir: &TempDir, spec_path: &Path, reuse_out: &Path, full_out: &Path) {
    let plan_a = run_rsim(
        &[
            "run",
            spec_path.to_str().expect("UTF-8 test path"),
            "--out-dir",
            reuse_out.to_str().expect("UTF-8 test path"),
            "--plan",
            "--causal-prefix-reuse",
            "--json",
        ],
        dir.path(),
    );
    assert!(plan_a.status.success());
    let preview_a: Value = serde_json::from_slice(&plan_a.stdout).expect("valid JSON output");
    assert_eq!(preview_a["prefix_reuse_matches"], 1);

    let reused_run = run_rsim(
        &[
            "run",
            spec_path.to_str().expect("UTF-8 test path"),
            "--out-dir",
            reuse_out.to_str().expect("UTF-8 test path"),
            "--causal-prefix-reuse",
            "--no-html",
            "--json",
        ],
        dir.path(),
    );
    assert!(reused_run.status.success(), "stderr={}", String::from_utf8_lossy(&reused_run.stderr));
    let reused_report: Value = serde_json::from_slice(&reused_run.stdout).expect("valid JSON output");
    assert_eq!(reused_report["causal_prefix_reused_episodes"], 1);

    // Forced-full baseline for exact parity check.
    let full_run = run_rsim(
        &[
            "run",
            spec_path.to_str().expect("UTF-8 test path"),
            "--out-dir",
            full_out.to_str().expect("UTF-8 test path"),
            "--no-cache",
            "--no-html",
            "--json",
        ],
        dir.path(),
    );
    assert!(full_run.status.success(), "stderr={}", String::from_utf8_lossy(&full_run.stderr));

    let ep_reused = &read_episodes(reuse_out)[0];
    let ep_full = &read_episodes(full_out)[0];
    assert_eq!(ep_reused["telemetry"]["cache_status"], "causal_prefix_reused");
    assert_eq!(ep_reused["telemetry"]["reused_prefix_turns"], 1);
    // Exact parity: messages, world state (balance=175), tool calls, and grade match forced-full!
    assert_eq!(ep_reused["final_messages"], ep_full["final_messages"]);
    assert_eq!(ep_reused["final_world_tables"], ep_full["final_world_tables"]);
    assert_eq!(ep_reused["final_world_tables"]["accounts"][0]["balance"], 175);
    assert_eq!(ep_reused["grade"]["passed"], ep_full["grade"]["passed"]);
    let tool_sig = |ep: &Value| -> Vec<(String, Value, bool, Value)> {
        ep["tool_calls"]
            .as_array()
            .expect("expected test fixture value")
            .iter()
            .map(|tc| {
                (
                    tc["tool"].as_str().expect("tool name").to_string(),
                    tc["args"].clone(),
                    tc["ok"].as_bool().expect("tool success flag"),
                    tc["output"].clone(),
                )
            })
            .collect()
    };
    assert_eq!(tool_sig(ep_reused), tool_sig(ep_full));
}

fn assert_added_guard_forks_and_matches_full(dir: &TempDir, spec_path: &Path, reuse_out: &Path, full_out: &Path) {
    let guard_reused = run_rsim(
        &[
            "run",
            spec_path.to_str().expect("UTF-8 test path"),
            "--out-dir",
            reuse_out.to_str().expect("UTF-8 test path"),
            "--causal-prefix-reuse",
            "--no-html",
            "--json",
        ],
        dir.path(),
    );
    assert_eq!(guard_reused.status.code(), Some(1)); // assertion tool_called(apply_credit) fails because guard blocked it!
    let guard_report: Value = serde_json::from_slice(&guard_reused.stdout).expect("valid JSON output");
    assert_eq!(guard_report["causal_prefix_reused_episodes"], 1);

    let guard_full = run_rsim(
        &[
            "run",
            spec_path.to_str().expect("UTF-8 test path"),
            "--out-dir",
            full_out.to_str().expect("UTF-8 test path"),
            "--no-cache",
            "--no-html",
            "--json",
        ],
        dir.path(),
    );
    assert_eq!(guard_full.status.code(), Some(1));
    let ep_guard_reused = &read_episodes(reuse_out)[0];
    let ep_guard_full = &read_episodes(full_out)[0];
    assert_eq!(ep_guard_reused["telemetry"]["reused_prefix_turns"], 1);
    assert_eq!(ep_guard_reused["final_world_tables"], ep_guard_full["final_world_tables"]);
    assert_eq!(ep_guard_reused["final_world_tables"]["accounts"][0]["balance"], 100);
    assert_eq!(ep_guard_reused["grade"]["passed"], ep_guard_full["grade"]["passed"]);
}

#[test]
fn calibrate_cli_verifies_decision_coverage_across_all_regimes() {
    let dir = TempDir::new().unwrap();
    let out = run_rsim(&["calibrate", "--replications", "60", "--json"], dir.path());
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["all_passed"], true);
    let regimes = report["regimes"].as_array().expect("regimes");
    assert_eq!(regimes.len(), 6);
    for r in regimes {
        assert_eq!(r["passed"], true, "regime failed: {r}");
    }
}
