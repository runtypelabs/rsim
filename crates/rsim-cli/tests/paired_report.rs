#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MARKUP_SET: &str = "<b>billing</b>";

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rsim-{tag}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn rsim(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rsim")).env("RSIM_PRICING_SOURCE", "none").args(args).output().unwrap()
}

fn run_json(spec: &Value, dir: &Path) -> Value {
    let path = dir.join("spec.json");
    fs::write(&path, spec.to_string()).unwrap();
    let out_dir = dir.join("out");
    let output = rsim(&["run", path.to_str().unwrap(), "--no-cache", "--out-dir", out_dir.to_str().unwrap(), "--json"]);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)))
}

/// Clean generic mock spec with 2 variants (`baseline` vs `improved`), 8 scenarios,
/// where `improved` system prompt triggers the compliant reply rule on all 8 scenarios while `baseline` misses half.
fn mock_spec(with_sets_and_clusters: bool, trials: usize) -> Value {
    let scenarios: Vec<Value> = (0..8)
        .map(|i| {
            let id = format!("sc_{i}");
            let is_hard = i % 2 == 1;
            let mut sc = json!({
                "id": id,
                "name": format!("Scenario {i}"),
                "persona": "User",
                "goal": "Get verified answer",
                "opening_message": if is_hard { format!("hard_case_{i}") } else { format!("easy_case_{i}") },
                "max_turns": 1,
                "assertions": [
                    { "kind": "tool_called", "tool": "lookup_item" },
                    { "kind": "reply_contains", "substring": if is_hard { "VERIFIED_OK" } else { "FOUND" } }
                ]
            });
            if with_sets_and_clusters {
                sc["set"] = json!(if i < 4 { MARKUP_SET } else { "general" });
                if i < 2 {
                    sc["cluster"] = json!("shared-cluster-1");
                }
            }
            sc
        })
        .collect();

    json!({
        "name": "paired-stats-test",
        "trials": trials,
        "concurrency": 4,
        "wave_cache_warming": false,
        "llm": {
            "kind": "mock",
            "base_latency_ms": 0,
            "jitter_ms": 0,
            "rules": [
                { "unless_tool_called": "lookup_item", "call_tool": "lookup_item", "call_args": { "id": "1" } },
                { "system_contains": "STRICT_VERIFY", "user_contains": "hard_case", "reply": "VERIFIED_OK FOUND" },
                { "user_contains": "hard_case", "reply": "UNVERIFIED" },
                { "user_contains": "easy_case", "reply": "FOUND" }
            ],
            "default_reply": "DONE"
        },
        "world": {
            "schema_sql": "CREATE TABLE items(id TEXT PRIMARY KEY, status TEXT);",
            "seed_sql": "INSERT INTO items VALUES ('1', 'active');",
            "tools": [
                {
                    "name": "lookup_item",
                    "description": "Look up an item by id",
                    "mode": "query_one",
                    "sql": "SELECT id, status FROM items WHERE id = :id",
                    "params": [{ "name": "id", "param_type": "string", "required": true }]
                }
            ]
        },
        "variants": [
            { "id": "baseline", "name": "Baseline", "is_baseline": true, "model": "mock", "system_prompt": "Answer queries." },
            { "id": "improved", "name": "Improved", "is_baseline": false, "model": "mock", "system_prompt": "STRICT_VERIFY all answers." }
        ],
        "scenarios": scenarios
    })
}

#[test]
fn paired_run_computes_pass_rates_verdicts_and_metric_diffs() {
    let dir = temp_dir("paired");
    let report = run_json(&mock_spec(false, 2), &dir);
    let variants = report["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 2);
    assert_eq!(variants[0]["variant_id"], "baseline");
    assert!((variants[0]["pass_rate"].as_f64().unwrap() - 0.5).abs() < 1e-4);
    assert_eq!(variants[0]["verdict"], "BASELINE");

    assert_eq!(variants[1]["variant_id"], "improved");
    assert!((variants[1]["pass_rate"].as_f64().unwrap() - 1.0).abs() < 1e-4);
    assert_eq!(variants[1]["wins"], 8);
    assert_eq!(variants[1]["losses"], 0);
    assert_eq!(variants[1]["ties"], 8);
    assert!(report.get("sets").is_none());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn grouped_run_reports_sets_clusters_trial_noise_and_escapes_html() {
    let dir = temp_dir("grouped");
    let report = run_json(&mock_spec(true, 3), &dir);

    let rows = report["scenario_results"].as_array().unwrap();
    assert_eq!(rows.len(), 2 * 8 * 3);
    let sc0: Vec<&Value> = rows.iter().filter(|r| r["scenario_id"] == "sc_0").collect();
    assert!(sc0.iter().all(|r| r["cluster"] == "shared-cluster-1" && r["set"] == MARKUP_SET));
    assert!(rows.iter().all(|r| r["model_calls"].as_u64().is_some_and(|n| n > 0)));

    let sets = report["sets"].as_array().unwrap();
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[0]["set"], MARKUP_SET);
    assert_eq!(sets[0]["clusters"], 3); // sc_0 & sc_1 share a cluster -> 3 clusters across 4 scenarios

    let html = fs::read_to_string(report["html_report"].as_str().unwrap()).unwrap();
    assert!(!html.contains(MARKUP_SET), "set name must be HTML-escaped");
    assert!(html.contains("&lt;b&gt;billing&lt;/b&gt;"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn diff_compares_two_saved_run_directories() {
    let dir = temp_dir("diff");
    let base_dir = dir.join("base");
    let cand_dir = dir.join("cand");
    fs::create_dir_all(&base_dir).unwrap();
    fs::create_dir_all(&cand_dir).unwrap();

    run_json(&mock_spec(false, 1), &base_dir);
    run_json(&mock_spec(false, 1), &cand_dir);

    let diff_out = rsim(&[
        "diff",
        base_dir.join("out").to_str().unwrap(),
        cand_dir.join("out").to_str().unwrap(),
        "--baseline-variant",
        "baseline",
        "--candidate-variant",
        "improved",
        "--json",
    ]);
    // Four of eight scenarios improved and none regressed: p = 0.125 on the exact test, so not yet a decision.
    assert_eq!(diff_out.status.code(), Some(3), "{}", String::from_utf8_lossy(&diff_out.stderr));
    let summary: Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert_eq!(summary["paired_episodes"], 8);
    assert_eq!(summary["wins"], 4);
    assert_eq!(summary["losses"], 0);
    assert_eq!(summary["improvements"].as_array().unwrap().len(), 4);
    assert_eq!(*summary["regressions"].as_array().unwrap(), Vec::<Value>::new());
    assert_eq!(summary["outcome"], "insufficient_evidence");
    assert_eq!(summary["evidence"]["plan"]["action"], "ADD_SCENARIOS");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn diff_rejects_each_ambiguous_arm_instead_of_using_episode_order() {
    let dir = temp_dir("ambiguous");
    run_json(&mock_spec(false, 1), &dir);
    let out = dir.join("out");
    let path = out.to_str().unwrap();
    for (flag, variant, missing) in
        [("--baseline-variant", "baseline", "--candidate-variant"), ("--candidate-variant", "improved", "--baseline-variant")]
    {
        let result = rsim(&["diff", path, path, flag, variant, "--json"]);
        assert_eq!(result.status.code(), Some(2));
        assert_eq!(result.stdout, Vec::<u8>::new());
        assert!(String::from_utf8_lossy(&result.stderr).contains(missing));
    }
    fs::remove_dir_all(dir).unwrap();
}

fn diff_saved(dir: &Path, code: i32) -> Value {
    let out = dir.join("out");
    let path = out.to_str().unwrap();
    let result = rsim(&["diff", path, path, "--baseline-variant", "baseline", "--candidate-variant", "improved", "--json"]);
    assert_eq!(result.status.code(), Some(code), "{result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn adaptive_pilots_remain_exploratory_in_the_run_and_saved_diff() {
    let dir = temp_dir("diff-pilot");
    let mut spec = mock_spec(false, 6);
    spec["variants"][1]["system_prompt"] = json!("Answer queries.");
    spec["decision"] = json!({"margin": 0.40, "pilot_trials": 2});
    let report = run_json(&spec, &dir);
    let candidate = &report["variants"][1];
    assert!(report["search_only"].as_bool().unwrap());
    assert_eq!(candidate["evidence"]["outcome"], "insufficient_evidence");
    assert!(report["warnings"].to_string().contains("cannot confirm"));
    let mut legacy_report = report.clone();
    legacy_report.as_object_mut().unwrap().remove("search_only");
    fs::write(dir.join("out/report.json"), legacy_report.to_string()).unwrap();
    let summary = diff_saved(&dir, 3);
    assert_eq!(summary["paired_episodes"], 16);
    assert_eq!(summary["evidence"], candidate["evidence"]);
    assert_eq!(summary["ci_low"], candidate["ci_low"]);
    assert!(candidate["evidence"].get("interval").is_none() && candidate["ci_low"].is_null(), "an adaptive pilot carries no interval");
    assert_eq!(report["scheduled_per_variant"], 16);
    assert!(summary["search_only"].as_bool().unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn saved_diff_does_not_confirm_a_candidate_selected_by_adaptive_search() {
    let dir = temp_dir("diff-search-only");
    let mut spec = mock_spec(false, 2);
    spec["strategy"] = json!("early_stop");
    let report = run_json(&spec, &dir);
    assert!(report["search_only"].as_bool().unwrap());
    let mut legacy_report = report.clone();
    legacy_report.as_object_mut().unwrap().remove("search_only");
    fs::write(dir.join("out/report.json"), legacy_report.to_string()).unwrap();
    let out = dir.join("out");
    let result = rsim(&[
        "diff",
        out.to_str().unwrap(),
        out.to_str().unwrap(),
        "--baseline-variant",
        "baseline",
        "--candidate-variant",
        "improved",
        "--margin",
        "0.40",
        "--json",
    ]);
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    let summary: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(summary["evidence"]["outcome"], "insufficient_evidence");
    assert!(summary["search_only"].as_bool().unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn detached_episodes_cannot_confirm_but_can_show_a_regression() {
    let dir = temp_dir("diff-detached");
    let mut spec = mock_spec(false, 3);
    spec["variants"][0]["system_prompt"] = json!("STRICT_VERIFY");
    spec["variants"][1]["system_prompt"] = json!("noncompliant");
    for sc in spec["scenarios"].as_array_mut().unwrap() {
        sc["opening_message"] = json!("hard_case");
        sc["assertions"][1]["substring"] = json!("VERIFIED_OK");
    }
    spec["strategy"] = json!("early_stop");
    run_json(&spec, &dir);
    let searched = diff_saved(&dir, 1);
    assert_eq!(searched["search_only"], true);
    assert_eq!(searched["outcome"], "regression");
    assert_eq!(searched["verdict"], "WORSE");
    fs::remove_file(dir.join("out/report.json")).unwrap();
    let result = diff_saved(&dir, 1);
    assert_eq!(result["outcome"], "regression");
    assert_eq!(result["verdict"], "WORSE");
    let path = dir.join("out");
    let path = path.to_str().unwrap();
    let out = rsim(&["diff", path, path, "--baseline-variant", "improved", "--candidate-variant", "baseline", "--json"]);
    assert_eq!(out.status.code(), Some(3));
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["search_only"], true);
    assert_eq!(summary["outcome"], "insufficient_evidence");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fixed_horizon_full_runs_remain_eligible_for_confirmation() {
    let dir = temp_dir("diff-fixed-full");
    let mut spec = mock_spec(false, 2);
    spec["variants"][1]["system_prompt"] = json!("Answer queries.");
    spec["decision"] = json!({"margin": 0.40});
    let report = run_json(&spec, &dir);
    assert!(!report["search_only"].as_bool().unwrap());
    assert_eq!(report["variants"][1]["evidence"]["outcome"], "decision_met");
    let mut legacy_report = report.clone();
    legacy_report.as_object_mut().unwrap().remove("search_only");
    fs::write(dir.join("out/report.json"), legacy_report.to_string()).unwrap();
    let summary = diff_saved(&dir, 0);
    assert_eq!(summary["evidence"]["outcome"], "decision_met");
    assert!(!summary["search_only"].as_bool().unwrap());
    for field in ["carried_episodes", "cache_hits", "regraded_episodes", "causal_prefix_reused_episodes", "pruned_episodes"] {
        let mut reused = legacy_report.clone();
        reused[field] = json!(1);
        fs::write(dir.join("out/report.json"), reused.to_string()).unwrap();
        assert_eq!(diff_saved(&dir, 3)["search_only"], true, "{field}");
    }
    for field in ["carried_episodes", "pruned_episodes"] {
        let mut inconsistent = report.clone();
        inconsistent[field] = json!(1);
        fs::write(dir.join("out/report.json"), inconsistent.to_string()).unwrap();
        assert_eq!(diff_saved(&dir, 3)["search_only"], true, "{field}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn diff_downgrades_ties_when_saved_pairs_are_missing() {
    let dir = temp_dir("diff-partial");
    let mut spec = mock_spec(false, 2);
    spec["variants"][1]["system_prompt"] = json!("Answer queries.");
    spec["decision"] = json!({"margin": 0.35});
    let report = run_json(&spec, &dir);
    assert_eq!(report["variants"][1]["evidence"]["outcome"], "decision_met");
    let path = dir.join("out/episodes.jsonl");
    let episodes = fs::read_to_string(&path).unwrap();
    // One missing candidate at high coverage, then four absent pairs at low coverage.
    for (both, pairs) in [(false, 15), (true, 12)] {
        let kept: Vec<_> = episodes
            .lines()
            .filter(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                let affected = if both {
                    matches!(row["scenario_id"].as_str(), Some("sc_0" | "sc_1" | "sc_2" | "sc_3"))
                } else {
                    row["scenario_id"] == "sc_0" && row["variant_id"] == "improved"
                };
                row["trial"] == 0 || !affected
            })
            .collect();
        fs::write(&path, kept.join("\n")).unwrap();
        let summary = diff_saved(&dir, 3);
        assert_eq!(summary["paired_episodes"], pairs);
        assert_eq!(summary["evidence"]["missingness_downgraded"], true);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn diff_does_not_approve_a_budget_stopped_run() {
    let dir = temp_dir("diff-budget");
    let mut report = run_json(&mock_spec(false, 2), &dir);
    report["decision"] = json!({"margin": 0.50});
    report["budget_exhausted"] = json!(true);
    fs::write(dir.join("out/report.json"), report.to_string()).unwrap();
    let summary = diff_saved(&dir, 3);
    assert_eq!(summary["outcome"], "insufficient_evidence");
    assert_eq!(summary["evidence"]["outcome"], "insufficient_evidence");
    fs::remove_dir_all(dir).unwrap();
}
