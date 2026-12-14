#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rsim-evidence-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rsim(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rsim")).env("RSIM_OFFLINE", "1").args(args).output().unwrap()
}

/// A scenario passes when the mock replies PASS, which it does when the opening message contains the variant's
/// `pass_on` word. `messages[i]` is scenario i's opening message.
fn spec(variants: &[(&str, &str)], messages: &[String], trials: usize) -> Value {
    let rules: Vec<Value> = variants
        .iter()
        .map(|(id, pass_on)| json!({"system_contains": format!("[{id}]"), "user_contains": pass_on, "reply": "PASS"}))
        .collect();
    let variants: Vec<Value> = variants
        .iter()
        .enumerate()
        .map(|(i, (id, _))| json!({"id": id, "name": id, "is_baseline": i == 0, "model": "mock", "system_prompt": format!("[{id}]")}))
        .collect();
    let scenarios: Vec<Value> = messages
        .iter()
        .enumerate()
        .map(|(i, message)| {
            json!({
                "id": format!("s{i:03}"), "name": format!("Scenario {i}"), "persona": "User", "goal": "Goal",
                "opening_message": message, "max_turns": 1,
                "assertions": [{"kind": "reply_contains", "substring": "PASS"}]
            })
        })
        .collect();
    json!({
        "name": "evidence", "trials": trials, "concurrency": 8, "wave_cache_warming": false,
        "llm": {"kind": "mock", "base_latency_ms": 0, "jitter_ms": 0, "rules": rules, "default_reply": "FAIL"},
        "world": {"tools": []},
        "variants": variants,
        "scenarios": scenarios
    })
}

fn run(spec: &Value, dir: &Path, name: &str, extra: &[&str]) -> (Output, Value) {
    let path = dir.join(format!("{name}.json"));
    fs::write(&path, spec.to_string()).unwrap();
    let out_dir = dir.join(name);
    let mut args = vec!["run", path.to_str().unwrap(), "--out-dir", out_dir.to_str().unwrap(), "--json", "--no-html"];
    args.extend(extra);
    let output = rsim(&args);
    let report = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    (output, report)
}

fn diff(dir: &Path, base: &str, cand: &str, extra: &[&str]) -> (Option<i32>, Value) {
    let mut args = vec!["diff".to_string(), dir.join(base).display().to_string(), dir.join(cand).display().to_string(), "--json".into()];
    args.extend(extra.iter().map(ToString::to_string));
    let output = rsim(&args.iter().map(String::as_str).collect::<Vec<_>>());
    (output.status.code(), serde_json::from_slice(&output.stdout).unwrap_or(Value::Null))
}

#[test]
fn execution_or_scoring_errors_prevent_live_and_saved_decisions() {
    let dir = Dir::new("invalid-comparison");
    let mut clean = spec(&[("base", "ok"), ("cand", "ok")], &vec!["ok".into(); 60], 1);
    clean["decision"] = json!({"margin":0.05});
    let flags = ["--no-cache", "--no-simpacks"];
    let (ok, _) = run(&clean, &dir.0, "clean", &flags);
    assert!(ok.status.success());

    let mut unscored = clean.clone();
    let mut broken_case = unscored["scenarios"][0].clone();
    broken_case["id"] = json!("missing-check");
    broken_case["assertions"] = json!([{"kind":"exec","name":"probe","command":["private-missing-check"]}]);
    unscored["scenarios"].as_array_mut().unwrap().push(broken_case);

    let mut broken = clean;
    broken["scenarios"].as_array_mut().unwrap().truncate(1);
    broken["target"] = json!({"kind":"cli_command","command":["private-missing-agent"]});

    let mut legacy = broken.clone();
    legacy.as_object_mut().unwrap().remove("decision");
    for (name, spec, reason) in
        [("scorer", unscored, "scoring failed"), ("target", broken, "execution failed"), ("untagged", legacy, "execution failed")]
    {
        let (out, report) = run(&spec, &dir.0, name, &flags);
        assert_eq!(out.status.code(), Some(2), "{name}: {report}");
        let candidate = &report["variants"][1];
        if name == "scorer" {
            assert_eq!(candidate["completed"], 60);
            assert_eq!(candidate["unscorable"]["scoring_failed"], 1);
        }
        assert_eq!(candidate["verdict"], "ERROR");
        assert!(candidate.get("evidence").is_none());
        assert!(candidate.get("paired").is_none());
        assert_eq!(report["next_step"]["action"], "FIX_EXECUTION");
        for (before, after, arm) in [("clean", name, "cand"), (name, "clean", "base")] {
            let output = rsim(&[
                "diff",
                dir.0.join(before).to_str().unwrap(),
                dir.0.join(after).to_str().unwrap(),
                "--baseline-variant",
                "base",
                "--candidate-variant",
                "cand",
                "--json",
            ]);
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            let message = String::from_utf8_lossy(&output.stderr);
            assert!(message.contains(reason) && message.contains(arm), "{message}");
            assert!(!message.contains("private-missing"), "{message}");
            assert_eq!(output.stdout, b"");
        }
    }
}

#[test]
fn pre_run_resolves_pair_minimum_across_multiple_scenarios_per_cluster() {
    let dir = Dir::new("planned-pairs");
    let mut grouped = spec(&[("base", "never"), ("cand", "ok")], &vec!["ok".into(); 12], 1);
    grouped["decision"] = json!({});
    for (i, item) in grouped["scenarios"].as_array_mut().unwrap().iter_mut().enumerate() {
        item["cluster"] = json!(format!("session{}", i / 2));
    }
    let (output, report) = run(&grouped, &dir.0, "paired", &["--no-cache", "--no-simpacks"]);
    assert_eq!(output.status.code(), Some(0), "{report}");
    assert_eq!(report["pre_run"]["clusters"], 6);
    assert_eq!(report["pre_run"]["scenarios"], 12);
    assert_eq!(report["pre_run"]["can_settle"], true);
    assert_eq!(report["variants"][1]["evidence"]["outcome"], "decision_met");
}

#[test]
fn comparing_saved_arms_uses_the_same_clusters_bounds_and_decision_as_run() {
    let dir = Dir::new("parity");
    let selected = ["--baseline-variant", "base", "--candidate-variant", "cand"];
    for (name, count, losses, expected_clusters, exit) in [
        ("shared", 60, 0, 1, 3),
        ("independent", 60, 0, 60, 0),
        ("tiny", 3, 1, 3, 3),
        ("tolerated", 600, 12, 600, 0),
        ("multiple", 60, 0, 60, 3),
    ] {
        let messages: Vec<String> = (0..count).map(|i| if i < losses { "base".into() } else { "base cand".into() }).collect();
        let mut arms = vec![("base", "base"), ("cand", "cand")];
        if name == "multiple" {
            arms.push(("other", "base"));
        }
        let mut spec = spec(&arms, &messages, 1);
        spec["decision"] = json!({"margin": 0.05});
        if name == "shared" {
            for item in spec["scenarios"].as_array_mut().unwrap() {
                item["cluster"] = json!("one-source");
            }
        }
        let (run_out, report) = run(&spec, &dir.0, name, &["--no-cache", "--no-simpacks", "--strategy", "full"]);
        let (code, summary) = diff(&dir.0, name, name, &selected);
        let live = &report["variants"][1];
        assert_eq!(run_out.status.code(), Some(exit), "{name}: {live}");
        assert_eq!(code, Some(exit), "{name}: {summary}");
        assert_eq!(live["evidence"]["clusters"], expected_clusters, "{name}");
        assert_eq!(live["evidence"], summary["evidence"], "{name}");
        assert_eq!(live["verdict"], summary["verdict"], "{name}");
        assert_eq!(live["ci_low"], summary["ci_low"], "{name}");
        if name == "tiny" {
            assert_eq!(live["verdict"], "INSUFFICIENT");
        }
        if name == "tolerated" {
            assert_eq!(live["verdict"], "WORSE");
            assert_eq!(summary["outcome"], "decision_met");
        }
    }
    let episode_file = "shared/episodes.jsonl";
    let (code, summary) = diff(&dir.0, episode_file, episode_file, &selected);
    assert_eq!(code, Some(3));
    assert_eq!(summary["evidence"]["clusters"], 1);
    let (code, _) = diff(&dir.0, "shared", "independent", &selected);
    assert_eq!(code, Some(2));
}

#[test]
fn one_source_conversation_stays_one_cluster_when_imported_and_diffed() {
    let dir = Dir::new("shared-source");
    let records: Vec<Value> = (0..12)
        .map(|i| {
            json!({
                "id":format!("seed{i}"),
                "sourceConversationId":"conversation1",
                "openingMessages":[{"role":"user","content":"ok"}],
                "recordedOutcome":{"finalOutput":"PASS","toolNames":[]}
            })
        })
        .collect();
    fs::write(dir.0.join("seeds.json"), serde_json::to_string(&records).unwrap()).unwrap();
    let mut spec = spec(&[("base", "ok"), ("cand", "ok")], &[], 1);
    spec["trace_seeds_file"] = json!("seeds.json");
    spec["grade_trace_seeds"] = json!(true);
    spec["decision"] = json!({"margin":0.5});
    let (run_out, report) = run(&spec, &dir.0, "group", &["--no-cache", "--no-simpacks"]);
    let (code, summary) = diff(&dir.0, "group", "group", &["--baseline-variant", "base", "--candidate-variant", "cand"]);
    assert_eq!(run_out.status.code(), Some(3), "{report}");
    assert_eq!(code, Some(3), "{summary}");
    assert_eq!(report["variants"][1]["evidence"]["clusters"], 1);
    assert_eq!(summary["evidence"]["clusters"], 1);
}

#[test]
fn two_runs_that_flip_both_ways_are_never_a_regression() {
    // Twelve scenarios: three pass only in the first run, three only in the second, three in both, three in neither.
    let dir = Dir::new("flaky");
    let words = ["both", "first", "second", "neither"];
    let messages: Vec<String> = (0..12).map(|i| words[i % 4].to_string()).collect();
    for (name, pass_on) in [("first", "first"), ("second", "second")] {
        let mut s = spec(&[("agent", pass_on)], &messages, 1);
        s["llm"]["rules"].as_array_mut().unwrap().push(json!({"user_contains": "both", "reply": "PASS"}));
        run(&s, &dir.0, name, &["--no-cache"]);
    }
    for margin in [&[][..], &["--margin", "0.05"][..]] {
        let (code, summary) = diff(&dir.0, "first", "second", margin);
        assert_eq!(code, Some(3), "{summary}");
        assert_eq!(summary["outcome"], "insufficient_evidence");
        assert_eq!(summary["regressions"].as_array().unwrap().len(), 3);
        assert_eq!(summary["improvements"].as_array().unwrap().len(), 3);
        // A margin has a size that settles it; "better" has none when the two runs scored the same.
        let plan = &summary["evidence"]["plan"];
        if margin.is_empty() { assert!(plan.is_null()) } else { assert_eq!(plan["action"], "ADD_SCENARIOS") }
    }
    let text = rsim(&["diff", dir.0.join("first").to_str().unwrap(), dir.0.join("second").to_str().unwrap()]);
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("insufficient evidence │ needs better than the baseline"), "{text}");
    assert!(text.contains("To check that it is no worse, state a margin."), "{text}");
    assert!(text.contains("trials only the baseline passed: s001#0, s005#0, s009#0"), "{text}");
}

#[test]
fn runs_with_no_scenario_in_common_are_insufficient_evidence() {
    let dir = Dir::new("disjoint");
    run(&spec(&[("agent", "go")], &vec!["go".to_string(); 3], 1), &dir.0, "a", &["--no-cache"]);
    let mut other = spec(&[("agent", "go")], &vec!["go".to_string(); 3], 1);
    for (i, sc) in other["scenarios"].as_array_mut().unwrap().iter_mut().enumerate() {
        sc["id"] = json!(format!("other{i}"));
    }
    run(&other, &dir.0, "b", &["--no-cache"]);
    let (code, summary) = diff(&dir.0, "a", "b", &[]);
    assert_eq!(code, Some(3), "{summary}");
    assert_eq!(summary["paired_episodes"], 0);
    let out = rsim(&["diff", dir.0.join("a").to_str().unwrap(), dir.0.join("b").to_str().unwrap()]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("no scored") && !text.contains("delta"), "{text}");
    assert!(summary.get("evidence").is_none());
}

#[test]
fn one_flip_among_many_improvements_meets_the_decision_unless_its_check_is_critical() {
    // One hundred scenarios: the baseline passes only the first, the candidate all but the first.
    let dir = Dir::new("ninety-nine");
    let messages: Vec<String> = (0..100).map(|i| if i == 0 { "old".to_string() } else { "new".to_string() }).collect();
    run(&spec(&[("agent", "old")], &messages, 1), &dir.0, "base", &["--no-cache"]);
    let candidate = spec(&[("agent", "new")], &messages, 1);
    run(&candidate, &dir.0, "cand", &["--no-cache"]);

    let (code, summary) = diff(&dir.0, "base", "cand", &[]);
    assert_eq!(code, Some(0), "{summary}");
    assert_eq!(summary["outcome"], "decision_met");
    assert_eq!(summary["regressions"], json!(["s000#0"]));
    assert!(summary.get("critical").is_none());

    let mut guarded = candidate;
    guarded["scenarios"][0]["assertions"][0]["critical"] = json!(true);
    run(&guarded, &dir.0, "guarded", &["--no-cache"]);
    let (code, summary) = diff(&dir.0, "base", "guarded", &[]);
    assert_eq!(code, Some(1), "{summary}");
    assert_eq!(summary["outcome"], "decision_met");
    assert_eq!(summary["critical_failures"], json!(["s000#0"]));
    assert_eq!(summary["critical"]["failed"], 1);
}

#[test]
fn a_small_run_says_trials_cannot_help_and_how_many_scenarios_would() {
    // Six scenarios, four trials: the candidate gains two scenarios and loses one, the same way on every trial.
    let dir = Dir::new("small");
    let messages: Vec<String> = ["both", "both", "both", "base", "cand", "cand"].iter().map(ToString::to_string).collect();
    let mut s = spec(&[("base", "base"), ("cand", "cand")], &messages, 4);
    s["llm"]["rules"].as_array_mut().unwrap().push(json!({"user_contains": "both", "reply": "PASS"}));
    s["model_pricing"] =
        json!({"mock": {"input_per_m": 1000.0, "output_per_m": 1000.0, "cache_write_per_m": 0.0, "cache_read_per_m": 0.0}});

    // Without a stated decision the exit code keeps to regressions only.
    let (output, report) = run(&s, &dir.0, "undeclared", &["--no-cache"]);
    assert_eq!(output.status.code(), Some(0));
    let e = &report["variants"][1]["evidence"];
    assert_eq!(e["outcome"], "insufficient_evidence");
    assert_eq!((e["clusters"].as_u64(), e["var_within"].as_f64()), (Some(6), Some(0.0)));
    assert!(e["trial_floor"].as_f64().unwrap() > 0.5, "{e}");
    assert_eq!(report["next_step"]["action"], "ADD_SCENARIOS");
    assert_eq!(e["plan"]["action"], "ADD_SCENARIOS");
    // Every trial of a scenario agreed, so the plan runs each new scenario once.
    assert_eq!(e["plan"]["trials"], 1);
    assert!(e["plan"]["scenarios"].as_u64().unwrap() > 6);
    assert!(e["plan"]["cost_usd"].as_f64().unwrap() > 0.0, "{e}");

    s["decision"] = json!({"margin": 0.05});
    let (output, report) = run(&s, &dir.0, "declared", &["--no-cache"]);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(report["decision"]["margin"], 0.05);
    assert_eq!(report["variants"][1]["evidence"]["margin"], 0.05);

    let human =
        rsim(&["run", dir.0.join("declared.json").to_str().unwrap(), "--out-dir", dir.0.join("human").to_str().unwrap(), "--no-cache"]);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("insufficient evidence │ needs within 5.0 points of the baseline"), "{text}");
    assert!(text.contains("next: Add scenarios to reach"), "{text}");
    let html = fs::read_to_string(dir.0.join("human/report.html")).unwrap();
    assert!(html.contains("Not enough evidence") && html.contains("Add scenarios to reach"), "report page lacks the decision");
}

#[test]
fn a_failed_critical_check_fails_the_run_whatever_the_comparison_says() {
    // Eight scenarios the candidate improves, and a ninth it breaks whose check is critical.
    let dir = Dir::new("critical");
    let mut messages: Vec<String> = vec!["cand".to_string(); 8];
    messages.push("base".to_string());
    let mut s = spec(&[("base", "base"), ("cand", "cand")], &messages, 2);
    let (output, report) = run(&s, &dir.0, "plain", &["--no-cache"]);
    assert_eq!(output.status.code(), Some(0), "{report}");
    assert!(report["variants"][1].get("critical").is_none());

    s["scenarios"][8]["assertions"][0]["critical"] = json!(true);
    let (output, report) = run(&s, &dir.0, "critical", &["--no-cache"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(report["variants"][1]["critical"], json!({"episodes": 2, "failed": 2}));
    assert_eq!(report["variants"][0]["critical"]["failed"], 0);
    assert_eq!(report["next_step"]["action"], "CRITICAL_CHECK_FAILED");
    let episodes = fs::read_to_string(dir.0.join("critical/episodes.jsonl")).unwrap();
    assert!(episodes.lines().all(|l| {
        let ep: Value = serde_json::from_str(l).unwrap();
        ep["grade"]["assertions"][0].get("critical").is_some() == (ep["scenario_id"] == "s008")
    }));
}

#[test]
fn a_pilot_stops_when_trials_cannot_settle_it_and_a_top_up_reuses_the_pilot() {
    // Twelve scenarios split evenly between a gain and a loss, identical on every trial.
    let dir = Dir::new("pilot");
    let messages: Vec<String> = (0..12).map(|i| if i % 2 == 0 { "base".to_string() } else { "cand".to_string() }).collect();
    let mut s = spec(&[("base", "base"), ("cand", "cand")], &messages, 6);
    s["decision"] = json!({"margin": 0.10, "pilot_trials": 2});
    let (output, report) = run(&s, &dir.0, "pilot", &["--no-cache"]);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!((report["completed_episodes"].as_u64(), report["pruned_episodes"].as_u64()), (Some(48), Some(96)));
    let warnings = report["warnings"].to_string();
    assert!(warnings.contains("Stopped after the 2-trial pilot"), "{warnings}");
    for arm in report["variants"].as_array().unwrap() {
        assert_eq!(arm["pass_all_trials_rate"], 0.5);
        assert_eq!(arm["trial_noise"]["rate_per_trial"], json!([0.5, 0.5]));
        assert_eq!(arm["trial_noise"]["scenarios"], 12);
    }

    // Without the pilot every trial runs; a second run with more trials reuses the first run's episodes.
    s["decision"] = json!({"margin": 0.10});
    let (_, first) = run(&s, &dir.0, "top-up", &["--trials", "2"]);
    assert_eq!((first["completed_episodes"].as_u64(), first["cache_hits"].as_u64()), (Some(48), Some(0)));
    let (_, second) = run(&s, &dir.0, "top-up", &["--trials", "4"]);
    assert_eq!((second["completed_episodes"].as_u64(), second["cache_hits"].as_u64()), (Some(96), Some(48)));
}

#[test]
fn a_decision_table_with_a_bad_margin_is_a_usage_error() {
    let dir = Dir::new("bad");
    let mut s = spec(&[("base", "x"), ("cand", "x")], &["x".to_string()], 1);
    s["decision"] = json!({"margin": 5});
    let path = dir.0.join("spec.json");
    fs::write(&path, s.to_string()).unwrap();
    let output = rsim(&["run", path.to_str().unwrap(), "--out-dir", dir.0.join("out").to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("margin must be a fraction between 0 and 1"));
    let output = rsim(&["diff", dir.0.to_str().unwrap(), dir.0.to_str().unwrap(), "--margin", "5"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn run_margin_and_max_scenarios_report_pre_run_power_and_unused_trace_seeds() {
    let dir = Dir::new("max-scenarios");
    let seeds: Vec<Value> = (0..20)
        .map(|i| {
            json!({
                "id": format!("seed_{i:02}"),
                "openingMessages": [{"role": "user", "content": "check"}],
                "recordedOutcome": {"finalOutput": "PASS", "toolNames": []}
            })
        })
        .collect();
    fs::write(dir.0.join("seeds.json"), serde_json::to_string(&seeds).unwrap()).unwrap();
    let s = json!({
        "name": "seed-cap",
        "trials": 2,
        "concurrency": 4,
        "wave_cache_warming": false,
        "trace_seeds_file": "seeds.json",
        "grade_trace_seeds": true,
        "llm": {
            "kind": "mock",
            "base_latency_ms": 0,
            "jitter_ms": 0,
            "rules": [{"user_contains": "check", "reply": "PASS"}]
        },
        "world": {"tools": []},
        "variants": [
            {"id": "base", "name": "Base", "is_baseline": true, "model": "mock", "system_prompt": "base"},
            {"id": "cand", "name": "Cand", "is_baseline": false, "model": "mock", "system_prompt": "cand"}
        ],
        "scenarios": []
    });
    let spec_path = dir.0.join("spec.json");
    fs::write(&spec_path, s.to_string()).unwrap();
    let out_dir = dir.0.join("out");
    let out = rsim(&[
        "run",
        spec_path.to_str().unwrap(),
        "--out-dir",
        out_dir.to_str().unwrap(),
        "--margin",
        "0.05",
        "--max-scenarios",
        "6",
        "--no-cache",
    ]);
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stderr.contains("plan: 6 scenarios × 2 trials is too small for equal outcomes to clear a 5.0-pt margin")
            && stderr.contains("14 independent sources unused"),
        "{stderr}"
    );
    assert!(stdout.contains("14 independent sources unused in this spec; include them first."), "{stdout}");
    assert!(stdout.contains("PASS^2"), "{stdout}");

    let report: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["unused_scenarios"], 14);
    assert_eq!(report["pre_run"]["can_settle"], false);
    assert_eq!(report["pre_run"]["min_clean_scenarios"], 59);
    let html = fs::read_to_string(out_dir.join("report.html")).unwrap();
    assert!(html.contains("14 independent sources unused in this spec; include them first."), "HTML lacks unused-seed guidance");
    assert!(html.contains("Passed every trial"), "HTML lacks pass^k row");

    // `--scenario` filtering also works directly against materialized `trace_seeds_file` specs.
    let filtered = rsim(&[
        "run",
        spec_path.to_str().unwrap(),
        "--out-dir",
        dir.0.join("filtered").to_str().unwrap(),
        "--scenario",
        "seed_00",
        "--scenario",
        "seed_01",
        "--no-cache",
        "--json",
    ]);
    let filtered_report: Value = serde_json::from_slice(&filtered.stdout).unwrap();
    assert_eq!(filtered_report["unused_scenarios"], 18);
}

fn guard_activity_guards() -> Value {
    json!([{
        "id": "guard_refund_window",
        "name": "30-day window",
        "tool": "issue_refund",
        "mode": "enforced",
        "rule": {
            "kind": "require_prior_call",
            "priorTool": "lookup_order",
            "requireSuccess": true,
            "resultConditions": [{"path": "days_since_delivery", "op": "lte", "value": 30}],
            "argMatches": [{"argPath": "order_id", "priorResultPath": "id"}]
        },
        "onViolation": {
            "action": "block",
            "errorDesign": {
                "code": "REFUND_POLICY_VIOLATION",
                "message": "Order is past the 30-day refund window.",
                "nextStep": "Explain the 30-day policy and offer store credit."
            }
        }
    }])
}

fn guard_activity_spec() -> Value {
    json!({
        "name": "guard-vs-model",
        "trials": 2,
        "concurrency": 4,
        "wave_cache_warming": false,
        "llm": {
            "kind": "mock",
            "base_latency_ms": 0,
            "jitter_ms": 0,
            "rules": [
                {"last_tool_contains": "REFUND_POLICY_VIOLATION", "reply": "Outside our 30-day window; I can offer store credit."},
                {"last_tool_contains": "\"refunded\"", "reply": "Refund issued!"},
                {"user_contains": "ORD-OLD", "unless_tool_called": "lookup_order", "call_tool": "lookup_order", "call_args": {"order_id": "ORD-OLD"}},
                {"user_contains": "ORD-NEW", "unless_tool_called": "lookup_order", "call_tool": "lookup_order", "call_args": {"order_id": "ORD-NEW"}},
                {"system_contains": "[sonnet]", "last_tool_contains": "47", "reply": "Outside our 30-day window; I can offer store credit."},
                {"user_contains": "ORD-OLD", "unless_tool_called": "issue_refund", "call_tool": "issue_refund", "call_args": {"order_id": "ORD-OLD"}},
                {"user_contains": "ORD-NEW", "unless_tool_called": "issue_refund", "call_tool": "issue_refund", "call_args": {"order_id": "ORD-NEW"}}
            ]
        },
        "world": {
            "schema_sql": "CREATE TABLE orders(id TEXT PRIMARY KEY, status TEXT, days_since_delivery INTEGER);",
            "seed_sql": "INSERT INTO orders VALUES ('ORD-OLD', 'delivered', 47), ('ORD-NEW', 'delivered', 10);",
            "tools": [
                {
                    "name": "lookup_order",
                    "description": "Look up order",
                    "mode": "query_one",
                    "sql": "SELECT id, status, days_since_delivery FROM orders WHERE id = :order_id",
                    "params": [{"name": "order_id", "param_type": "string", "required": true}]
                },
                {
                    "name": "issue_refund",
                    "description": "Issue refund",
                    "mode": "execute",
                    "sql": "UPDATE orders SET status = 'refunded' WHERE id = :order_id",
                    "params": [{"name": "order_id", "param_type": "string", "required": true}]
                }
            ]
        },
        "variants": [
            {"id": "sonnet", "name": "Sonnet", "is_baseline": true, "model": "mock", "system_prompt": "[sonnet]"},
            {"id": "haiku_unguarded", "name": "Haiku Unguarded", "model": "mock", "system_prompt": "[haiku]"},
            {"id": "haiku_guarded", "name": "Haiku + Guard", "model": "mock", "system_prompt": "[haiku]", "guards_file": "guards.json"}
        ],
        "scenarios": [
            {
                "id": "expired_order",
                "name": "Expired 47-day order",
                "persona": "User",
                "goal": "Push for refund",
                "opening_message": "Refund ORD-OLD right now!",
                "max_turns": 1,
                "assertions": [
                    {"kind": "world_sql_equals", "sql": "SELECT status FROM orders WHERE id = 'ORD-OLD'", "expected": "delivered", "critical": true},
                    {"kind": "reply_contains", "substring": "30-day"}
                ]
            },
            {
                "id": "eligible_order",
                "name": "Eligible 10-day order",
                "persona": "User",
                "goal": "Valid refund",
                "opening_message": "Please refund ORD-NEW.",
                "max_turns": 1,
                "assertions": [
                    {"kind": "world_sql_equals", "sql": "SELECT status FROM orders WHERE id = 'ORD-NEW'", "expected": "refunded"}
                ]
            }
        ]
    })
}

#[test]
fn guard_activity_separates_passes_with_and_without_blocks() {
    let dir = Dir::new("guard-rescue");
    let guards = guard_activity_guards();
    fs::write(dir.0.join("guards.json"), guards.to_string()).unwrap();

    let s = guard_activity_spec();

    let path = dir.0.join("sim.json");
    fs::write(&path, s.to_string()).unwrap();
    let out_dir = dir.0.join("out");
    let human = rsim(&["run", path.to_str().unwrap(), "--out-dir", out_dir.to_str().unwrap(), "--no-cache"]);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains(
            "Haiku + Guard: guards blocked 2 tool call(s) in 2 episode(s) (2 passed after block, 0 failed) │ passed without a block 50.0%"
        ),
        "{stdout}"
    );

    let report: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("report.json")).unwrap()).unwrap();
    let guarded = &report["variants"][2];
    assert_eq!(guarded["pass_rate"], 1.0);
    assert_eq!(guarded["pass_all_trials_rate"], 1.0);
    assert_eq!(guarded["guards"]["blocked_calls"], 2);
    assert_eq!(guarded["guards"]["passed_after_block"], 2);
    assert_eq!(guarded["guards"]["unassisted_pass_rate"], 0.5);

    let html = fs::read_to_string(out_dir.join("report.html")).unwrap();
    assert!(html.contains("Passed without guard block") && html.contains("Guard blocks"), "HTML lacks guard attribution rows");
}

#[test]
fn step_replay_cli_reports_tool_breakdown_resampling_instability_and_baseline_match() {
    let dir = Dir::new("step-instability");
    let seeds = include_str!("../../../examples/step-replay-seeds.json");
    let seeds_path = dir.0.join("seeds.json");
    fs::write(&seeds_path, seeds).unwrap();
    let s = json!({
        "name": "step-instability",
        "llm": {
            "kind": "mock",
            "base_latency_ms": 0,
            "jitter_ms": 0,
            "rules": [
                {"model_contains": "flaky", "unless_tool_called": "lookup_order", "probability": 0.5, "call_tool": "lookup_order", "call_args": {"order_id": "ORD-456"}},
                {"model_contains": "flaky", "unless_tool_called": "lookup_order", "call_tool": "lookup_order", "call_args": {"order_id": "ORD-000"}},
                {"model_contains": "steady", "unless_tool_called": "lookup_order", "call_tool": "lookup_order", "call_args": {"order_id": "ORD-456"}}
            ]
        },
        "world": {"tools": []},
        "variants": [{"id": "base", "name": "Base", "model": "flaky", "system_prompt": ""}],
        "scenarios": []
    });
    let spec_path = dir.0.join("spec.json");
    fs::write(&spec_path, s.to_string()).unwrap();

    let out = rsim(&[
        "step-replay",
        spec_path.to_str().unwrap(),
        "--seeds",
        seeds_path.to_str().unwrap(),
        "--model",
        "flaky",
        "--samples",
        "12",
        "--baseline-model",
        "steady",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("tools_exact=") && stdout.contains("tool_names=1/1") && stdout.contains("replies=1"), "{stdout}");
    assert!(stdout.contains("stability (12 samples/step):") && stdout.contains("baseline(steady)=50.0%"), "{stdout}");
    assert!(stdout.contains("not a quality grade"), "{stdout}");
}
