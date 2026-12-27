#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Command};
use uuid::Uuid;

struct Fixture(PathBuf, Value);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("rsim-scheduler-{}", Uuid::new_v4()));
        fs::create_dir_all(dir.join("spec")).unwrap();
        Self(
            dir,
            json!({
                "name":"regression", "trials":1, "concurrency":1,
                "llm":{"kind":"mock","base_latency_ms":0,"jitter_ms":0},
                "world":{"tools":[]},
                "variants":[{"id":"candidate","name":"Candidate","system_prompt":"Hi"},
                            {"id":"control","name":"Control","system_prompt":"Hi","is_baseline":true}],
                "scenarios":[{"id":"s1","name":"S","persona":"U","goal":"G","opening_message":"go",
                              "max_turns":1,"assertions":[{"kind":"max_turns","max":1}]}]
            }),
        )
    }
    fn run(&self) -> std::process::Output {
        self.run_with(&[])
    }
    fn run_with(&self, args: &[&str]) -> std::process::Output {
        let path = self.0.join("spec/spec.json");
        fs::write(&path, self.1.to_string()).unwrap();
        Command::new(env!("CARGO_BIN_EXE_rsim"))
            .current_dir(&self.0)
            .env("RSIM_OFFLINE", "1")
            .args(["run", path.to_str().unwrap(), "--out-dir", "out", "--json", "--no-html"])
            .args(args)
            .output()
            .unwrap()
    }
    fn report(&self) -> Value {
        let out = self.run();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn episodes(&self) -> Vec<Value> {
        fs::read_to_string(self.0.join("out/episodes.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
    fn rebuild_html(&self) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_rsim")).current_dir(&self.0).args(["report", "out"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        fs::read_to_string(self.0.join("out/report.html")).unwrap()
    }
}

#[test]
fn invalid_designs_stop_before_running_episodes() {
    for (field, bad_value, diagnostic) in [
        ("strategy", json!("early_stop"), "a decision requires the full strategy"),
        ("strategy", json!("halving"), "a decision requires the full strategy"),
        ("trials", json!(0), "trials must be at least 1"),
        ("max_scenarios", json!(0), "max_scenarios must be at least 1"),
        ("variants", json!([]), "requires a variant"),
        ("scenarios", json!([]), "requires a scenario"),
    ] {
        let mut fixture = Fixture::new();
        fixture.1["decision"] = json!({"margin":0.05});
        fixture.1[field] = bad_value;
        let result = fixture.run();
        assert_eq!(result.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&result.stderr).contains(diagnostic), "{result:?}");
        assert!(!fixture.0.join("out/episodes.jsonl").exists());
    }
    for field in ["variants", "scenarios"] {
        let mut fixture = Fixture::new();
        let duplicate = fixture.1[field][0].clone();
        fixture.1[field].as_array_mut().unwrap().push(duplicate);
        let result = fixture.run();
        assert_eq!(result.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&result.stderr).contains("duplicate"), "{result:?}");
    }
    let mut fixture = Fixture::new();
    fixture.1["decision"] = json!({"margin":0.05});
    fixture.1["variants"].as_array_mut().unwrap().pop();
    let result = fixture.run();
    assert_eq!(result.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&result.stderr).contains("baseline and at least one candidate"), "{result:?}");
}

#[test]
fn a_partially_graded_pilot_does_not_trim_the_matrix() {
    let mut f = Fixture::new();
    f.1["trials"] = json!(4);
    f.1["decision"] = json!({"margin":0.05, "pilot_trials":2});
    let mut ungraded = f.1["scenarios"][0].clone();
    ungraded["id"] = json!("ungraded");
    ungraded["assertions"] = json!([]);
    f.1["scenarios"].as_array_mut().unwrap().push(ungraded);
    let out = f.run();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["completed_episodes"], 16);
    assert_eq!(report["pruned_episodes"], 0);
    assert!(report["warnings"].to_string().contains("Pilot has missing or unscored results"));
}

#[test]
fn rebuild_rejects_mixed_or_duplicate_canonical_episodes_but_accepts_legacy_logs() {
    let f = Fixture::new();
    f.report();
    let path = f.0.join("out/episodes.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    let mut extra = f.episodes().remove(0);
    for stale in [false, true] {
        if stale {
            extra["run_id"] = json!("older-run");
        }
        fs::write(&path, format!("{original}\n{extra}\n")).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_rsim")).current_dir(&f.0).args(["report", "out"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(!f.0.join("out/report.html").exists());
    }
    fs::rename(&path, f.0.join("out/events.jsonl")).unwrap();
    f.rebuild_html();
}

#[test]
fn only_matching_run_packs_rebuild_a_report_in_a_reused_directory() {
    let mut f = Fixture::new();
    f.1["scenarios"][0]["name"] = json!("Previous scenario");
    f.report();
    f.1["scenarios"][0]["id"] = json!("s2");
    f.1["scenarios"][0]["name"] = json!("Current scenario");
    f.report();
    fs::remove_file(f.0.join("out/episodes.jsonl")).unwrap();
    let html = f.rebuild_html();
    assert!(html.contains("Current scenario") && html.contains("control_s2_t0.simpack.json"));
    assert!(!html.contains("Previous scenario"));
    assert!(f.0.join("out/packs/control_s1_t0.simpack.json").is_file());
}

#[test]
fn no_simpacks_run_does_not_link_an_older_pack_for_the_same_cell() {
    let f = Fixture::new();
    f.report();
    let run = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .current_dir(&f.0)
        .env("RSIM_OFFLINE", "1")
        .args(["run", "spec/spec.json", "--out-dir", "out", "--no-html", "--no-simpacks"])
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert!(!f.rebuild_html().contains("Replay this conversation"));
}

#[test]
fn tagged_baseline_takes_precedence_over_order() {
    let f = Fixture::new();
    let r = f.report();
    let base = r["variants"].as_array().unwrap().iter().find(|v| v["is_baseline"] == true).unwrap();
    assert_eq!(base["variant_id"], "control");
}

fn losing_scenarios(f: &mut Fixture, count: usize) {
    f.1["variants"][1]["system_prompt"] = json!("control prompt");
    f.1["llm"]["rules"] = json!([{"system_contains":"control prompt","reply":"pass"}, {"reply":"fail"}]);
    f.1["scenarios"] = json!(
        (0..count)
            .map(|i| {
                let mut scenario = f.1["scenarios"][0].clone();
                scenario["id"] = json!(format!("s{i}"));
                scenario["assertions"] = json!([{"kind":"reply_contains","substring":"pass"}]);
                scenario
            })
            .collect::<Vec<_>>()
    );
}

#[test]
fn only_designs_that_need_complete_trials_wait_between_them() {
    for (strategy, shared_entity_guards, waves) in [("full", false, 1), ("full", true, 4), ("early_stop", false, 4), ("halving", false, 4)]
    {
        let mut f = Fixture::new();
        f.1["trials"] = json!(4);
        f.1["concurrency"] = json!(8);
        f.1["strategy"] = json!(strategy);
        f.1["shared_entity_guards"] = json!(shared_entity_guards);
        assert_eq!(f.report()["completed_episodes"], 8);
        let seen: std::collections::BTreeSet<_> = f.episodes().iter().map(|ep| ep["telemetry"]["wave_index"].as_u64().unwrap()).collect();
        assert_eq!(seen.len(), waves, "{strategy}, shared guards: {shared_entity_guards}");
    }
}

#[test]
fn repeated_losses_from_one_source_do_not_trigger_early_stop() {
    let mut f = Fixture::new();
    f.1["trials"] = json!(12);
    f.1["strategy"] = json!("early_stop");
    losing_scenarios(&mut f, 1);
    let out = f.run();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((report["completed_episodes"].as_u64(), report["pruned_episodes"].as_u64()), (Some(24), Some(0)));
    assert!(report["variants"].as_array().unwrap().iter().all(|v| !v["pruned"].as_bool().unwrap()));
}

#[test]
fn pruning_a_regression_still_returns_failure_and_reports_actual_savings_as_unknown() {
    let mut f = Fixture::new();
    f.1["trials"] = json!(3);
    f.1["strategy"] = json!("early_stop");
    losing_scenarios(&mut f, 10);
    for (i, sc) in f.1["scenarios"].as_array_mut().unwrap().iter_mut().enumerate() {
        sc["set"] = json!(if i < 5 { "left" } else { "right" });
    }
    let out = f.run();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let candidate = report["variants"].as_array().unwrap().iter().find(|v| v["variant_id"] == "candidate").unwrap();
    assert_eq!(candidate["verdict"], "PRUNED (WORSE)");
    assert_eq!(candidate["pruned_episodes"], 20);
    assert_eq!(report["pruned_episodes"], 20);
    assert_eq!(report["completed_episodes"], 40);
    assert!(candidate["prune_reason"].as_str().unwrap().contains("search-only"));
    assert!(candidate.get("pruned_cost_savings_usd").is_none(), "unobserved episodes have no knowable counterfactual cost");
    assert!(report["search_only"].as_bool().unwrap());
    assert_eq!(report["sets"].as_array().unwrap().len(), 2);
    for set in report["sets"].as_array().unwrap() {
        assert!(set["variants"].as_array().unwrap().iter().all(|v| v.get("pruned_episodes").is_none()));
    }
    assert!(f.rebuild_html().contains("20 episodes skipped; saved cost unknown"));
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn early_stop_does_not_mark_a_candidate_pruned_after_the_final_wave() {
    let mut f = Fixture::new();
    f.1["strategy"] = json!("early_stop");
    losing_scenarios(&mut f, 8);
    let out = f.run();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((report["completed_episodes"].as_u64(), report["pruned_episodes"].as_u64()), (Some(16), Some(0)));
    assert!(
        report["variants"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| { !v["pruned"].as_bool().unwrap() && v["prune_reason"].is_null() && v.get("pruned_episodes").is_none() })
    );
}

#[test]
fn hits_get_fresh_ids_and_no_usage_and_limits_invalidate_them() {
    let mut f = Fixture::new();
    f.report();
    let original = f.episodes();
    assert_eq!(f.report()["cache_hits"], 2);
    for row in f.episodes() {
        assert!(!original.iter().any(|old| old["episode_id"] == row["episode_id"]));
        assert_eq!(row["usage"]["input_tokens"], 0);
        assert_eq!(row["usage"]["output_tokens"], 0);
    }
    f.1["turn_timeout_secs"] = json!(123);
    assert_eq!(f.report()["cache_hits"], 0);
}

#[test]
fn file_guards_are_required_and_included_in_packs_and_cache_keys() {
    let mut f = Fixture::new();
    f.1["variants"][0]["guards_file"] = json!("rules.json");
    assert!(!f.run().status.success());
    let path = f.0.join("spec/rules.json");
    fs::write(&path, "[]").unwrap();
    f.report();
    fs::write(&path, r#"[{"id":"g","name":"One call","tool":"ping","mode":"enforced","rule":{"kind":"call_budget","scope":"session","maxCalls":1},"onViolation":{"action":"block","errorDesign":{"code":"LIMIT","message":"Limit"}}}]"#).unwrap();
    assert_eq!(f.report()["cache_hits"], 1);
    let pack: Value = serde_json::from_slice(&fs::read(f.0.join("out/packs/candidate_s1_t0.simpack.json")).unwrap()).unwrap();
    assert_eq!(pack["guards"][0]["id"], "g");
}

#[cfg(unix)]
#[test]
fn relative_agent_command_runs_in_invocation_directory() {
    let mut f = Fixture::new();
    fs::write(f.0.join("agent.sh"), "echo project-agent").unwrap();
    f.1["target"] = json!({"kind":"cli_command","command":["sh","agent.sh"]});
    f.1["scenarios"][0]["assertions"] = json!([{"kind":"reply_contains","substring":"project-agent"}]);
    assert!(f.report()["scenario_results"].as_array().unwrap().iter().all(|row| row["status"] == "passed"));
    fs::write(f.0.join("agent.sh"), "echo project-agent-updated").unwrap();
    assert_eq!(f.report()["cache_hits"], 0);
}

#[test]
fn required_artifact_write_errors_fail_the_run() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("out/episodes.jsonl")).unwrap();
    assert!(!f.run().status.success());
}

#[test]
fn a_budget_stop_is_not_pruning_or_a_successful_run() {
    let mut seed = Fixture::new();
    seed.1["variants"].as_array_mut().unwrap().pop();
    let cost = seed.report()["total_cost_usd"].clone();
    assert!(cost.as_f64().unwrap() > 0.0);
    for variants in [1, 2] {
        let mut f = Fixture::new();
        f.1["variants"].as_array_mut().unwrap().truncate(variants);
        f.1["trials"] = json!(2);
        f.1["budget_usd"] = cost.clone();
        let out = f.run();
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["completed_episodes"], 1);
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(report["budget_exhausted"], true);
        assert_eq!(report["budget_skipped_episodes"], 2 * variants - 1);
        assert_eq!(report["pruned_episodes"], 0);
        assert!(report["warnings"].to_string().contains("Run budget exhausted"));
    }
}

#[test]
fn a_budget_refusal_during_the_only_episode_preserves_the_error_exit() {
    let mut f = Fixture::new();
    f.1["variants"].as_array_mut().unwrap().pop();
    f.1["budget_usd"] = json!(0);
    let out = f.run();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(report["budget_exhausted"], true);
    assert_eq!(report["pruned_episodes"], 0);
}

#[test]
fn halving_warns_once_when_trial_zero_is_unscored() {
    let mut f = Fixture::new();
    f.1["strategy"] = json!("halving");
    f.1["trials"] = json!(3);
    for id in ["third", "fourth"] {
        f.1["variants"].as_array_mut().unwrap().push(json!({"id":id,"name":id,"system_prompt":"Hi"}));
    }
    f.1["scenarios"][0]["assertions"] = json!([]);
    let report = f.report();
    assert_eq!(report["completed_episodes"], 12);
    assert_eq!(report["pruned_episodes"], 0);
    assert_eq!(report["warnings"].to_string().matches("Skipped halving").count(), 1);
}

#[test]
fn halving_keeps_the_baseline_and_top_candidate_after_the_first_round() {
    let mut f = Fixture::new();
    f.1["strategy"] = json!("halving");
    f.1["trials"] = json!(3);
    let variants = f.1["variants"].as_array_mut().unwrap();
    for id in ["third", "fourth"] {
        variants.push(json!({"id":id,"name":id,"system_prompt":"Hi"}));
    }
    let report = f.report();
    assert_eq!(report["completed_episodes"], 8);
    let rows = report["variants"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["verdict"] != "PRUNED (WORSE)"));
    assert_eq!(rows.iter().filter(|r| r["pruned"] == true).count(), 2);
    assert_eq!(rows.iter().find(|r| r["is_baseline"] == true).unwrap()["completed"], 3);
}

fn winning_scenarios(f: &mut Fixture) {
    f.1["llm"]["rules"] = json!([{"system_contains":"control prompt","reply":"no"}, {"reply":"pass"}]);
    let mut scenario = f.1["scenarios"][0].clone();
    scenario["assertions"] = json!([{"kind":"reply_contains","substring":"pass"}]);
    f.1["scenarios"] = json!(
        (0..10)
            .map(|i| {
                let mut sc = scenario.clone();
                sc["id"] = json!(format!("s{i}"));
                sc
            })
            .collect::<Vec<_>>()
    );
}

#[test]
fn confirmation_does_not_reuse_search_or_pilot_episodes() {
    for strategy in ["early_stop", "full"] {
        let mut f = Fixture::new();
        f.1["variants"][1]["system_prompt"] = json!("control prompt");
        winning_scenarios(&mut f);
        f.1["trials"] = json!(3);
        f.1["strategy"] = json!(strategy);
        if strategy == "full" {
            f.1["decision"] = json!({"margin":0.4,"pilot_trials":2});
        }
        let out = f.run();
        assert_eq!(out.status.code(), Some(if strategy == "full" { 3 } else { 0 }));
        f.1["strategy"] = json!("full");
        f.1["decision"] = json!({"margin":0.4});
        let fixed = f.report();
        assert_eq!(fixed["cache_hits"], 0);
        assert_eq!(fixed["regraded_episodes"].as_u64().unwrap_or_default(), 0);
        assert_eq!(fixed["completed_episodes"], 60);
        assert_eq!(fixed["variants"][0]["evidence"]["outcome"], "decision_met");
    }
}

#[test]
fn a_search_strategy_with_one_variant_stays_a_fixed_horizon_run() {
    let mut f = Fixture::new();
    f.1["strategy"] = json!("early_stop");
    f.1["variants"][1]["system_prompt"] = json!("control prompt");
    winning_scenarios(&mut f);
    let both = f.1["variants"].clone();
    for (arm, dir) in [(1, "base"), (0, "cand")] {
        f.1["variants"] = json!([both[arm]]);
        fs::write(f.0.join("spec/spec.json"), f.1.to_string()).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
            .current_dir(&f.0)
            .env("RSIM_OFFLINE", "1")
            .args(["run", "spec/spec.json", "--out-dir", dir, "--json", "--no-html"])
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["strategy"], "early_stop");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .current_dir(&f.0)
        .env("RSIM_OFFLINE", "1")
        .args(["diff", "base", "cand", "--json"])
        .output()
        .unwrap();
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((out.status.code(), summary["outcome"].as_str()), (Some(0), Some("decision_met")), "{summary}");
    assert!(summary["search_only"] == false);
}

fn assert_fixed_reuse(f: &Fixture, out: std::process::Output, field: &str, action: &Value) {
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report[field], 20);
    assert_eq!(report["release"]["status"], "approved");
    assert_eq!(report["variants"][0]["observed"]["reused"], 10);
    assert_eq!(report["variants"][0]["evidence"]["observed"]["reused_pairs"], 10);
    assert_eq!(out.status.code(), Some(0), "{field}: {} / {}", report["search_only"], report["next_step"]["action"]);
    assert_eq!(report["search_only"], false);
    assert_eq!(report["variants"][0]["evidence"]["outcome"], "decision_met");
    assert_eq!(&report["next_step"]["action"], action);
    assert!(report["warnings"].to_string().contains("not independent"));
    assert!(f.rebuild_html().contains("not independent"));
    let diff = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .current_dir(&f.0)
        .env("RSIM_OFFLINE", "1")
        .args(["diff", "out", "out", "--baseline-variant", "control", "--candidate-variant", "candidate", "--json"])
        .output()
        .unwrap();
    let summary: Value = serde_json::from_slice(&diff.stdout).unwrap();
    assert_eq!(diff.status.code(), Some(0), "{summary}");
    assert_eq!(summary["search_only"], false);
    assert_eq!(summary["includes_reuse"], true);
    assert_eq!(summary["release"]["status"], "approved");
    assert_eq!(summary["evidence"]["observed"]["reused_pairs"], 10);
    assert_eq!(summary["outcome"], "decision_met");
}

#[test]
fn fixed_cached_and_regraded_episodes_retain_confirmation() {
    let mut f = Fixture::new();
    f.1["variants"][1]["system_prompt"] = json!("control prompt");
    winning_scenarios(&mut f);
    f.1["decision"] = json!({"margin":0.4});
    let first = f.report();
    assert_eq!(first["variants"][0]["evidence"]["outcome"], "decision_met");
    let action = &first["next_step"]["action"];
    assert_fixed_reuse(&f, f.run(), "cache_hits", action);
    for sc in f.1["scenarios"].as_array_mut().unwrap() {
        sc["assertions"][0]["substring"] = json!("pas");
    }
    assert_fixed_reuse(&f, f.run(), "regraded_episodes", action);
}

#[test]
fn fixed_prefix_reuse_is_isolated_from_search() {
    let mut f = Fixture::new();
    f.1["variants"][1]["system_prompt"] = json!("control prompt");
    winning_scenarios(&mut f);
    f.1["world"]["tools"] = json!([{"name":"unused","description":"Unused helper.","read_only":true,"mode":"static",
        "input_schema":{"type":"object","properties":{}},"response":{"status":"v1"}}]);
    f.1["strategy"] = json!("early_stop");
    assert_eq!(f.report()["search_only"], true);
    f.1["strategy"] = json!("full");
    f.1["decision"] = json!({"margin":0.4});
    f.1["world"]["tools"][0]["response"]["status"] = json!("v2");
    let out = f.run_with(&["--causal-prefix-reuse"]);
    let fixed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(fixed["causal_prefix_reused_episodes"].as_u64().unwrap_or_default(), 0);
    assert_eq!(fixed["variants"][0]["evidence"]["outcome"], "decision_met");
    f.1["world"]["tools"][0]["response"]["status"] = json!("v3");
    assert_fixed_reuse(&f, f.run_with(&["--causal-prefix-reuse"]), "causal_prefix_reused_episodes", &fixed["next_step"]["action"]);
}

#[test]
fn a_budget_stop_at_a_wave_boundary_is_not_an_elimination() {
    let mut seed = Fixture::new();
    losing_scenarios(&mut seed, 10);
    let full: Value = serde_json::from_slice(&seed.run().stdout).unwrap();
    let mut f = Fixture::new();
    f.1 = seed.1.clone();
    f.1["trials"] = json!(3);
    f.1["strategy"] = json!("early_stop");
    f.1["budget_usd"] = full["total_cost_usd"].clone();
    let report: Value = serde_json::from_slice(&f.run().stdout).unwrap();
    assert_eq!(report["budget_exhausted"], true);
    assert_eq!(report["completed_episodes"], 20);
    assert_eq!(report["pruned_episodes"], 0);
    assert_eq!(report["budget_skipped_episodes"], 40);
    assert!(report["variants"].as_array().unwrap().iter().all(|v| v["pruned"] == false));
}

#[test]
fn two_planned_looks_require_more_than_eight_sources() {
    let mut f = Fixture::new();
    f.1["trials"] = json!(3);
    f.1["strategy"] = json!("early_stop");
    losing_scenarios(&mut f, 8);
    let out = f.run();
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["completed_episodes"], 48);
    assert_eq!(report["pruned_episodes"], 0);
}

#[test]
fn a_budget_stop_cannot_clear_a_decision_or_recommend_shipping() {
    let mut seed = Fixture::new();
    seed.1["variants"][1]["system_prompt"] = json!("control prompt");
    seed.1["decision"] = json!({"margin":0.05});
    winning_scenarios(&mut seed);
    let full = seed.report();
    assert_eq!(full["variants"][0]["evidence"]["outcome"], "decision_met");
    let mut f = Fixture::new();
    f.1 = seed.1.clone();
    let mut extra = f.1["scenarios"][0].clone();
    extra["id"] = json!("extra");
    f.1["scenarios"].as_array_mut().unwrap().push(extra);
    f.1["budget_usd"] = full["total_cost_usd"].clone();
    let out = f.run();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(report["variants"][0]["evidence"]["outcome"], "insufficient_evidence");
    assert_eq!(report["next_step"]["action"], "BUDGET_EXHAUSTED");
}

#[test]
fn adaptive_search_keeps_a_candidate_for_fixed_horizon_confirmation_without_shipping_it() {
    let mut f = Fixture::new();
    f.1["strategy"] = json!("halving");
    f.1["trials"] = json!(2);
    f.1["variants"][1]["system_prompt"] = json!("control prompt");
    for id in ["third", "fourth"] {
        f.1["variants"].as_array_mut().unwrap().push(json!({"id":id,"name":id,"system_prompt":"Hi"}));
    }
    winning_scenarios(&mut f);
    let report = f.report();
    assert_eq!(report["next_step"]["action"], "RERUN_FULL_TO_CONFIRM");
    assert!(f.rebuild_html().contains("Confirm Candidate"));
    assert_eq!(report["next_step"]["target_variant"], "candidate");
    assert!(report["next_step"]["rationale"].as_str().unwrap().contains("fixed-horizon full"));
    assert!(report["search_only"].as_bool().unwrap());
}

#[test]
fn the_last_wave_marks_no_fully_completed_candidate_as_pruned() {
    let mut f = Fixture::new();
    f.1["strategy"] = json!("halving");
    for id in ["third", "fourth"] {
        f.1["variants"].as_array_mut().unwrap().push(json!({"id":id,"name":id,"system_prompt":"Hi"}));
    }
    let report = f.report();
    assert_eq!(report["pruned_episodes"], 0);
    assert!(report["variants"].as_array().unwrap().iter().all(|v| v["pruned"] == false));
}

#[cfg(unix)]
#[tokio::test]
async fn streams_first_episode_while_later_work_is_blocked() {
    use rsim_core::scheduler::{RunEvent, RunOptions, execute_run_streaming};
    use std::time::Duration;
    let mut f = Fixture::new();
    f.1["variants"].as_array_mut().unwrap().push(json!({"id":"third","name":"Third","system_prompt":"Hi"}));
    let marker = f.0.join("entered");
    let release = f.0.join("release");
    f.1["target"] = json!({"kind":"cli_command","command":["sh","-c",
        r#"if ! mkdir "$1" 2>/dev/null; then while [ ! -f "$2" ]; do sleep 0.02; done; fi; echo ok"#,
        "sh",marker,release]});
    let spec = serde_json::from_value(f.1.clone()).unwrap();
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: false,
        output_dir: f.0.join("out"),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        execute_run_streaming(&spec, &opts, Some("run_stream".into()), Some(tx), std::collections::HashMap::default(), &[]).await
    });
    let first = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await;
    fs::write(release, "").unwrap();
    task.await.unwrap().unwrap();
    assert!(matches!(first, Ok(Some(RunEvent::EpisodeComplete { completed: 1, planned: 3, .. }))));
}

#[cfg(unix)]
#[tokio::test]
async fn freed_slots_start_later_trials_while_an_earlier_episode_is_blocked() {
    use rsim_core::scheduler::{RunEvent, RunOptions, execute_run_streaming};
    use std::time::Duration;
    let mut f = Fixture::new();
    f.1["trials"] = json!(4);
    f.1["concurrency"] = json!(2);
    let marker = f.0.join("entered");
    let release = f.0.join("release");
    f.1["target"] = json!({"kind":"cli_command","command":["sh","-c",
        r#"if mkdir "$1" 2>/dev/null; then while [ ! -f "$2" ]; do sleep 0.02; done; fi; echo ok"#,
        "sh",marker,release]});
    let spec = serde_json::from_value(f.1.clone()).unwrap();
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: false,
        output_dir: f.0.join("out"),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        execute_run_streaming(&spec, &opts, Some("run_overlap".into()), Some(tx), std::collections::HashMap::default(), &[]).await
    });
    let mut trials = Vec::new();
    while trials.len() < 7
        && let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await
    {
        if let RunEvent::EpisodeComplete { record, .. } = event {
            trials.push(record.trial);
        }
    }
    fs::write(release, "").unwrap();
    task.await.unwrap().unwrap();
    trials.sort_unstable();
    assert_eq!(trials, [0, 1, 1, 2, 2, 3, 3], "every other episode finishes while the first one is blocked");
}

#[test]
fn cells_that_share_a_pack_name_each_keep_their_pack() {
    for (variants, scenarios) in [(["a_b", "a"], ["c", "b_c"]), (["v", "V"], ["s", "S"]), (["v", "w"], ["\u{e9}", "e\u{301}"])] {
        let mut f = Fixture::new();
        let scenario = f.1["scenarios"][0].clone();
        f.1["scenarios"] = json!([scenario, scenario]);
        for i in 0..2 {
            f.1["variants"][i]["id"] = json!(variants[i]);
            f.1["scenarios"][i]["id"] = json!(scenarios[i]);
        }
        assert_eq!(f.report()["completed_episodes"], 4);
        assert_eq!(f.episodes().len(), 4);
        assert_eq!(fs::read_dir(f.0.join("out/packs")).unwrap().count(), 4, "{variants:?} {scenarios:?}");
        let cell = format!("out/packs/{}_{}_t0.simpack.json", variants[0], scenarios[1]);
        assert!(f.0.join(cell).is_file(), "the first of a shared name and every other cell keep the documented name");
        assert_eq!(f.rebuild_html().matches("Replay this conversation").count(), 4);
    }
}

#[test]
fn hundreds_of_episodes_may_start_at_once() {
    let mut f = Fixture::new();
    f.1["trials"] = json!(150);
    f.1["concurrency"] = json!(300);
    f.1["llm"]["base_latency_ms"] = json!(20);
    let out = f.run_with(&["--no-simpacks", "--no-cache"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let errors: Vec<Value> = f.episodes().into_iter().map(|e| e["error"].clone()).filter(|e| !e.is_null()).collect();
    assert_eq!(errors, Vec::<Value>::new());
}

#[test]
fn a_run_too_large_to_plan_is_refused() {
    let mut f = Fixture::new();
    for trials in [1_000_000_000_000_000_u64, u64::MAX / 2, u64::MAX] {
        f.1["trials"] = json!(trials);
        let out = f.run();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("episodes"), "{out:?}");
    }
}

#[tokio::test]
async fn a_cancelled_run_stops_planning_and_reports_its_full_size() {
    use rsim_core::scheduler::{RunOptions, execute_run};
    let mut f = Fixture::new();
    f.1["trials"] = json!(400_000);
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let opts = RunOptions {
        use_cache: true,
        save_simpacks: false,
        output_dir: f.0.join("out"),
        quiet: true,
        spec_dir: None,
        cancel: Some(cancel),
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let spec = serde_json::from_value(f.1.clone()).unwrap();
    let started = std::time::Instant::now();
    let report = execute_run(&spec, &opts).await.unwrap().report;
    assert!(started.elapsed() < std::time::Duration::from_secs(3), "{:?}", started.elapsed());
    assert_eq!((report.planned_episodes, report.completed_episodes), (800_000, 0));
}

#[tokio::test]
async fn a_failed_write_stops_the_episodes_still_running() {
    use rsim_core::scheduler::{RunDelivery, RunObserver, RunOptions, execute_run_observed};
    let mut f = Fixture::new();
    f.1["concurrency"] = json!(2);
    let spec = serde_json::from_value(f.1.clone()).unwrap();
    let out = f.0.join("out");
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: true,
        output_dir: out.clone(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let blocked = out.clone();
    let observer = RunObserver {
        delivery: RunDelivery::Records,
        on_event: Box::new(|_| Box::pin(std::future::ready(()))),
        on_episode_progress: Some(std::sync::Arc::new(move |progress| {
            if progress.variant_id == "candidate" {
                return Box::pin(std::future::pending());
            }
            let pack = format!("packs.{}.partial/control_s1_t0.simpack.json", progress.run_id);
            fs::create_dir_all(blocked.join(pack)).unwrap();
            Box::pin(std::future::ready(()))
        })),
    };
    let bindings = rsim_core::scheduler::HostedBindings::default();
    let run = execute_run_observed(&spec, &opts, None, Some(observer), Default::default(), &[], bindings);
    let result = tokio::time::timeout(std::time::Duration::from_secs(20), run).await.expect("the stuck episode must be stopped");
    assert!(format!("{:#}", result.expect_err("the write should fail the run")).contains("write simpack"));
    assert!(!out.join("episodes.jsonl").exists());
    assert_eq!(fs::read_dir(out.join("packs")).unwrap().count(), 0);
    assert!(fs::read_dir(&out).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with("packs.")));
}

#[tokio::test]
async fn finished_episodes_reach_disk_before_the_run_ends_and_leave_memory() {
    use rsim_core::scheduler::{RunDelivery, RunEvent, RunObserver, RunOptions, execute_run_observed};
    let mut f = Fixture::new();
    f.1["trials"] = json!(3);
    let spec: rsim_core::spec::RunSpec = serde_json::from_value(f.1.clone()).unwrap();
    let out = f.0.join("out");
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: true,
        output_dir: out.clone(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let seen = out.clone();
    let observer = RunObserver {
        delivery: RunDelivery::Report,
        on_event: Box::new(move |event| {
            if let RunEvent::EpisodeComplete { record, completed, .. } = event {
                let partial = fs::read_to_string(seen.join(format!("episodes.{}.partial.jsonl", record.run_id))).unwrap();
                assert_eq!(partial.lines().count(), completed);
                assert_eq!(serde_json::from_str::<Value>(partial.lines().last().unwrap()).unwrap(), serde_json::to_value(&record).unwrap());
                assert!(!seen.join("episodes.jsonl").exists());
            }
            Box::pin(std::future::ready(()))
        }),
        on_episode_progress: None,
    };
    let bindings = rsim_core::scheduler::HostedBindings::default();
    let outcome = execute_run_observed(&spec, &opts, None, Some(observer), Default::default(), &[], bindings).await.unwrap();
    let saved = rsim_core::comparison::load_episodes(&out.join("episodes.jsonl"), Some(&outcome.report.run_id)).unwrap();
    assert_eq!((saved.len(), outcome.records.len()), (6, 6));
    for (full, lean) in saved.iter().zip(&outcome.records) {
        assert_eq!(full.episode_id, lean.episode_id);
        assert!(!full.final_messages.is_empty() && !full.turns[0].messages_after_turn.is_empty());
        assert!(lean.final_messages.is_empty() && lean.turns[0].messages_after_turn.is_empty());
        let pack = rsim_core::pack::SimPack::load(&out.join("packs").join(full.simpack_name())).unwrap();
        assert_eq!(serde_json::to_value(&pack.episode).unwrap(), serde_json::to_value(full).unwrap());
    }
    assert_eq!(
        rsim_report::render_html_report(&outcome.report, &saved),
        rsim_report::render_html_report(&outcome.report, &outcome.records)
    );
    let leftovers = fs::read_dir(&out).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".partial"));
    assert_eq!(leftovers.count(), 0);
}

#[tokio::test]
async fn task_panic_preserves_completed_episodes_without_replacing_prior_artifacts() {
    use rsim_core::scheduler::{RunDelivery, RunObserver, RunOptions, execute_run_observed};
    let mut f = Fixture::new();
    f.1["trials"] = json!(2);
    let spec = serde_json::from_value(f.1.clone()).unwrap();
    let out = f.0.join("out");
    fs::create_dir(&out).unwrap();
    fs::write(out.join("episodes.jsonl"), "prior episodes").unwrap();
    fs::write(out.join("report.json"), "prior report").unwrap();
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: true,
        output_dir: out.clone(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let observer = RunObserver {
        delivery: RunDelivery::Records,
        on_event: Box::new(|_| Box::pin(std::future::ready(()))),
        on_episode_progress: Some(std::sync::Arc::new(|progress| {
            assert_ne!(progress.variant_id, "control", "control task failed");
            Box::pin(std::future::ready(()))
        })),
    };
    let result = execute_run_observed(
        &spec,
        &opts,
        None,
        Some(observer),
        std::collections::HashMap::default(),
        &[],
        rsim_core::scheduler::HostedBindings::default(),
    )
    .await;
    let error = result.expect_err("the control task should fail the run");
    assert!(format!("{error:#}").contains("control task failed"));
    assert_eq!(fs::read_to_string(out.join("episodes.jsonl")).unwrap(), "prior episodes");
    assert_eq!(fs::read_to_string(out.join("report.json")).unwrap(), "prior report");
    let partial = fs::read_dir(&out).unwrap().map(|e| e.unwrap().path()).find(|p| p.to_string_lossy().ends_with(".partial.jsonl")).unwrap();
    let record: rsim_core::pack::EpisodeRecord = serde_json::from_slice(&fs::read(&partial).unwrap()).unwrap();
    assert_eq!(record.variant_id, "candidate");
    assert_eq!(partial, out.join(format!("episodes.{}.partial.jsonl", record.run_id)));
    assert!(error.to_string().contains(&partial.canonicalize().unwrap().display().to_string()));
    assert_eq!(fs::read_dir(out.join("packs")).unwrap().count(), 0);
    assert!(!out.join(format!("packs.{}.partial", record.run_id)).exists());
}
