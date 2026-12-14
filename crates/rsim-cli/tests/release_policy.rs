#![expect(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub(super) struct Dir(pub(super) PathBuf);

impl Dir {
    pub(super) fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rsim-release-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn rsim(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rsim")).env("RSIM_OFFLINE", "1").args(args).output().unwrap()
}

pub(super) fn spec(variants: &[&str], messages: &[&str], per_source: usize) -> Value {
    let rules: Vec<Value> =
        variants.iter().map(|id| json!({"system_contains": format!("[{id}]"), "user_contains": id, "reply": "PASS"})).collect();
    let variants: Vec<Value> = variants
        .iter()
        .enumerate()
        .map(|(i, id)| json!({"id": id, "name": id, "is_baseline": i == 0, "model": "mock", "system_prompt": format!("[{id}]")}))
        .collect();
    let scenarios: Vec<Value> = messages
        .iter()
        .enumerate()
        .map(|(i, message)| {
            json!({
                "id": format!("s{i:03}"), "name": format!("Scenario {i}"), "persona": "User", "goal": "Goal",
                "cluster": format!("source{:03}", i / per_source),
                "opening_message": message, "max_turns": 1,
                "assertions": [{"kind": "reply_contains", "substring": "PASS"}]
            })
        })
        .collect();
    json!({
        "name": "release", "trials": 1, "concurrency": 8, "wave_cache_warming": false,
        "llm": {"kind": "mock", "base_latency_ms": 0, "jitter_ms": 0, "rules": rules, "default_reply": "FAIL"},
        "world": {"tools": []},
        "variants": variants,
        "scenarios": scenarios
    })
}

pub(super) fn run(spec: &Value, dir: &Path, name: &str, extra: &[&str]) -> (Option<i32>, Value, String) {
    let path = dir.join(format!("{name}.json"));
    fs::write(&path, spec.to_string()).unwrap();
    let out_dir = dir.join(name);
    let mut args = vec!["run", path.to_str().unwrap(), "--out-dir", out_dir.to_str().unwrap(), "--json", "--no-simpacks"];
    args.extend(extra);
    let output = rsim(&args);
    let report = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    (output.status.code(), report, fs::read_to_string(out_dir.join("report.html")).unwrap())
}

pub(super) fn text(spec_path: &Path, out_dir: &Path, extra: &[&str]) -> String {
    let mut args = vec!["run", spec_path.to_str().unwrap(), "--out-dir", out_dir.to_str().unwrap(), "--no-simpacks"];
    args.extend(extra);
    String::from_utf8_lossy(&rsim(&args).stdout).into_owned()
}

#[test]
fn one_observation_is_described_and_exits_cleanly_without_being_an_approval() {
    let dir = Dir::new("single");
    let (code, report, html) = run(&spec(&["agent"], &["agent"], 1), &dir.0, "one", &["--no-cache"]);
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(
        report["variants"][0]["observed"],
        json!({"scheduled": 1, "finished": 1, "scored": 1, "passed": 1, "independent_sources": 1, "scenarios": 1, "fresh": 1, "reused": 0})
    );
    let release = &report["release"];
    assert_eq!((release["requested"].as_bool(), release["supported"].as_bool()), (Some(false), Some(false)));
    assert_eq!(release["status"], "not_requested");
    assert_eq!(release["method"], "source-rule/v1");
    assert!(release["assumptions"].as_array().is_some_and(|a| !a.is_empty()), "{release}");
    assert!(report["variants"][0].get("evidence").is_none());
    assert!(html.contains("Release decision: not requested") && html.contains("it is not approval"), "page lacks the release note");

    let human = text(&dir.0.join("one.json"), &dir.0.join("human"), &["--no-cache"]);
    assert!(human.contains("agent observed: 1 of 1 episode scheduled scored │ 1 passed, 0 failed"), "{human}");
    assert!(human.contains("1 independent source, 1 scenario │ 1 fresh, 0 reused"), "{human}");
    assert!(human.contains("release decision: not requested") && human.contains("it is not approval"), "{human}");

    let mut asked = spec(&["agent"], &["agent"], 1);
    asked["decision"] = json!({});
    fs::write(dir.0.join("asked.json"), asked.to_string()).unwrap();
    let refused = rsim(&["run", dir.0.join("asked.json").to_str().unwrap(), "--out-dir", dir.0.join("asked").to_str().unwrap()]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("a decision requires a baseline and at least one candidate"));
}

#[test]
fn one_pair_reports_its_counts_but_no_interval_and_no_decision() {
    let dir = Dir::new("pair");
    let mut s = spec(&["base", "cand"], &["cand"], 1);
    s["decision"] = json!({});
    let (code, report, _) = run(&s, &dir.0, "pair", &["--no-cache"]);
    assert_eq!(code, Some(3), "{report}");
    let e = &report["variants"][1]["evidence"];
    assert_eq!(
        e["observed"],
        json!({
            "scheduled_pairs": 1, "comparable_pairs": 1, "wins": 1, "losses": 0, "ties": 0, "scenarios": 1,
            "sources": {"total": 1, "any_loss": 0, "all_wins": 1, "any_win": 1, "all_losses": 0},
            "fresh_pairs": 1, "reused_pairs": 0, "source_mean": 1.0,
            "scope_pairs": {"end_to_end": 1, "recorded_state": 0, "unknown": 0}
        })
    );
    assert!(e.get("interval").is_none(), "one source cannot support an interval: {e}");
    assert_eq!((e["bound_low"].as_f64(), e["bound_high"].as_f64()), (Some(-1.0), Some(1.0)), "{e}");
    assert!(report["variants"][1]["ci_low"].is_null() && report["variants"][1]["ci_high"].is_null(), "{report}");
    assert_eq!((e["outcome"].as_str(), e["release"]["status"].as_str()), (Some("insufficient_evidence"), Some("abstained")));
    assert!(e["release"]["reason"].as_str().unwrap().contains("at least 6 independent sources"), "{e}");
    let release = &report["release"];
    assert_eq!((release["requested"].as_bool(), release["supported"].as_bool()), (Some(true), Some(false)));
    assert_eq!(release["status"], "abstained");

    let human = text(&dir.0.join("pair.json"), &dir.0.join("human"), &["--no-cache"]);
    assert!(human.contains("observed: 1 comparable pair of 1 scheduled │ 1 independent source, 1 scenario"), "{human}");
    assert!(human.contains("pairs: 1 better, 0 worse, 0 same") && human.contains("1 fresh, 0 reused"), "{human}");
    assert!(human.contains("release: abstained") && human.contains("release decision: abstained"), "{human}");
}

#[test]
fn a_leaning_interval_and_direction_label_neither_approve_nor_recommend_shipping() {
    let dir = Dir::new("leaning");
    let half: Vec<&str> = (0..24).map(|i| if i % 2 == 0 { "cand" } else { "base cand" }).collect();
    let mut s = spec(&["base", "cand"], &half, 2);
    s["decision"] = json!({});
    let (code, report, html) = run(&s, &dir.0, "leaning", &["--no-cache"]);
    let candidate = &report["variants"][1];
    let e = &candidate["evidence"];
    assert!(e["bound_low"].as_f64().unwrap() > 0.0 && e["interval"]["low"].as_f64().unwrap() > 0.0, "{e}");
    assert_eq!(
        (e["interval"]["method"].as_str(), e["interval"]["nominal_confidence"].as_f64()),
        (Some("source-mean-bound/v1"), Some(0.95))
    );
    assert_eq!((e["observed"]["source_mean"].as_f64(), e["difference"].as_f64()), (Some(0.5), Some(0.5)), "{e}");
    let expected = 1.5 * 0.0125_f64.powf(1.0 / 12.0) - 1.0;
    assert!((e["interval"]["low"].as_f64().unwrap() - expected).abs() < 1e-12, "twelve sources at +0.5 each: {e}");
    assert_eq!(candidate["ci_low"], e["interval"]["low"]);
    assert_eq!(candidate["ci_high"], e["interval"]["high"]);
    assert_eq!(candidate["verdict"], "BETTER");
    assert_eq!(code, Some(3), "{report}");
    assert_eq!((e["outcome"].as_str(), e["release"]["status"].as_str()), (Some("insufficient_evidence"), Some("abstained")));
    assert!(
        e["release"]["reason"].as_str().unwrap().contains("confidence bound clears the threshold, but only the source rule approves"),
        "{e}"
    );
    assert_eq!(report["release"]["status"], "abstained");
    assert_ne!(report["next_step"]["action"], "SHIP_WINNER");
    assert!(html.contains("Leans better") && html.contains("95% confidence range"), "page lacks the direction and range wording");
    assert!(!html.contains("Worth shipping") && !html.contains(">Better<") && !html.contains(">Approved<"), "page shows an approval");

    let clean = vec!["cand"; 24];
    let mut s = spec(&["base", "cand"], &clean, 2);
    s["decision"] = json!({});
    let (code, report, html) = run(&s, &dir.0, "clean", &["--no-cache"]);
    let e = &report["variants"][1]["evidence"];
    assert_eq!(code, Some(0), "{report}");
    assert_eq!((e["outcome"].as_str(), e["release"]["status"].as_str()), (Some("decision_met"), Some("approved")));
    assert_eq!((e["release"]["rule"].as_str(), e["release"]["error_rate"].as_f64()), (Some("sign_test"), Some(0.025)));
    assert_eq!((report["release"]["status"].as_str(), report["next_step"]["action"].as_str()), (Some("approved"), Some("SHIP_WINNER")));
    assert!(html.contains("Worth shipping") && html.contains(">Approved<"), "page lacks the approval");

    s.as_object_mut().unwrap().remove("decision");
    let (code, report, html) = run(&s, &dir.0, "unasked", &["--no-cache"]);
    let e = &report["variants"][1]["evidence"];
    assert_eq!(code, Some(0), "{report}");
    assert_eq!((e["outcome"].as_str(), e["release"]["status"].as_str()), (Some("decision_met"), Some("not_requested")));
    assert_eq!(report["release"]["status"], "not_requested");
    assert_eq!(report["next_step"]["action"], "SHIP_WINNER");
    let human = text(&dir.0.join("unasked.json"), &dir.0.join("human"), &["--no-cache"]);
    for view in [html.as_str(), human.as_str()] {
        for word in ["Worth shipping", "Ship ", ">Better<", ">Approved<", "Promote "] {
            assert!(!view.contains(word), "plain run says {word}");
        }
        assert!(view.contains("Advice alone is not release approval"));
    }
    assert!(html.contains("Release decision: not requested") && !html.contains(">Approved<"), "an unasked run shows an approval");
}

#[test]
fn a_margin_is_approved_by_the_exact_rule_in_run_and_diff_and_reuse_is_counted() {
    let dir = Dir::new("margin");
    let ties = vec!["base cand"; 60];
    let mut s = spec(&["base", "cand"], &ties, 1);
    s["decision"] = json!({"margin": 0.05});
    for scenario in s["scenarios"].as_array_mut().unwrap() {
        scenario["set"] = json!("core");
    }
    let (code, fresh, _) = run(&s, &dir.0, "kept", &[]);
    let e = &fresh["variants"][1]["evidence"];
    assert_eq!(code, Some(0), "{fresh}");
    let part = &fresh["sets"][0]["variants"][1]["evidence"];
    assert_eq!((part["outcome"].as_str(), part["release"]["status"].as_str()), (Some("decision_met"), Some("not_requested")));
    assert!(part["release"]["reason"].as_str().unwrap().starts_with("A breakdown of the run"), "{part}");
    assert_eq!(part["observed"], e["observed"]);
    assert_eq!((e["release"]["status"].as_str(), e["release"]["rule"].as_str()), (Some("approved"), Some("harm_incidence")));
    assert!((e["release"]["approve_p"].as_f64().unwrap() - 0.95_f64.powi(60)).abs() < 1e-12);
    assert_eq!((e["observed"]["fresh_pairs"].as_u64(), e["observed"]["reused_pairs"].as_u64()), (Some(60), Some(0)));
    assert_eq!(e["interval"]["nominal_confidence"], 0.9);
    let candidate = &fresh["variants"][1];
    assert!(candidate["ci_low"].as_f64().unwrap() < e["interval"]["low"].as_f64().unwrap());
    assert_eq!(candidate["ci_low"], candidate["paired"]["cluster_ci_low"]);
    assert_eq!(candidate["ci_high"], candidate["paired"]["cluster_ci_high"]);
    assert_eq!(fresh["release"]["status"], "approved");
    assert!(fresh["next_step"]["rationale"].as_str().unwrap().contains(e["release"]["reason"].as_str().unwrap()));

    let (code, cached, _) = run(&s, &dir.0, "kept", &[]);
    let e = &cached["variants"][1]["evidence"];
    assert_eq!((code, cached["cache_hits"].as_u64()), (Some(0), Some(120)));
    assert_eq!((e["observed"]["fresh_pairs"].as_u64(), e["observed"]["reused_pairs"].as_u64()), (Some(0), Some(60)));
    assert_eq!(
        (cached["variants"][0]["observed"]["fresh"].as_u64(), cached["variants"][0]["observed"]["reused"].as_u64()),
        (Some(0), Some(60))
    );

    let kept = dir.0.join("kept");
    let selected = ["--baseline-variant", "base", "--candidate-variant", "cand"];
    let saved = rsim(&[&["diff", kept.to_str().unwrap(), kept.to_str().unwrap(), "--json"][..], &selected[..]].concat());
    let summary: Value = serde_json::from_slice(&saved.stdout).unwrap();
    assert_eq!(saved.status.code(), Some(0), "{summary}");
    assert_eq!(summary["evidence"], *e);
    assert_eq!((summary["release"]["requested"].as_bool(), summary["release"]["status"].as_str()), (Some(true), Some("approved")));
    assert_eq!(summary["release"]["method"], "source-rule/v1");

    let bare = dir.0.join("bare");
    fs::create_dir_all(&bare).unwrap();
    fs::copy(kept.join("episodes.jsonl"), bare.join("episodes.jsonl")).unwrap();
    let args = [&["diff", bare.to_str().unwrap(), bare.to_str().unwrap(), "--margin", "0.05"][..], &selected[..]].concat();
    let summary: Value = serde_json::from_slice(&rsim(&[&args[..], &["--json"][..]].concat()).stdout).unwrap();
    assert!(summary["evidence"]["observed"].get("scheduled_pairs").is_none(), "{summary}");
    assert_eq!(summary["evidence"]["observed"]["comparable_pairs"], 60);
    let human = String::from_utf8_lossy(&rsim(&args).stdout).into_owned();
    assert!(human.contains("observed: 60 comparable pairs schedule unknown"), "{human}");
    assert!(human.contains("release decision: abstained"), "{human}");
    assert_eq!(rsim(&args).status.code(), Some(3));
    let observed = &summary["evidence"]["observed"];
    for key in ["sources", "fresh_pairs", "reused_pairs"] {
        assert!(observed.get(key).is_none(), "{observed}");
    }
    assert!(summary["evidence"].get("interval").is_none());
    assert_eq!(summary["release"]["supported"], false);
    let grouped = spec(&["base", "cand"], &ties, 60);
    let (_, report, _) = run(&grouped, &dir.0, "grouped", &["--no-cache", "--margin", "0.05"]);
    assert_eq!(report["variants"][1]["evidence"]["observed"]["sources"]["total"], 1);
    assert_eq!(report["release"]["status"], "abstained");
    fs::copy(dir.0.join("grouped/episodes.jsonl"), bare.join("episodes.jsonl")).unwrap();
    assert_eq!(rsim(&args).status.code(), Some(3));
}

#[test]
fn a_failed_critical_check_blocks_the_release_even_when_the_rule_is_met() {
    let dir = Dir::new("critical");
    let mut messages = vec!["cand"; 12];
    messages.push("base");
    let mut s = spec(&["base", "cand"], &messages, 1);
    s["decision"] = json!({});
    let (code, report, _) = run(&s, &dir.0, "plain", &["--no-cache"]);
    assert_eq!((code, report["release"]["status"].as_str()), (Some(0), Some("approved")));

    s["scenarios"][12]["assertions"][0]["critical"] = json!(true);
    let (code, report, html) = run(&s, &dir.0, "critical", &["--no-cache"]);
    let e = &report["variants"][1]["evidence"];
    assert_eq!(code, Some(1), "{report}");
    assert_eq!((e["outcome"].as_str(), e["release"]["status"].as_str()), (Some("decision_met"), Some("blocked")));
    assert!(e["release"]["reason"].as_str().unwrap().contains("critical check failed"), "{e}");
    assert_eq!(report["release"]["status"], "blocked");
    assert_eq!(report["next_step"]["action"], "CRITICAL_CHECK_FAILED");
    assert!(html.contains("Release decision: blocked") && !html.contains(">Approved<"), "page does not show the block");

    let path = dir.0.join("critical");
    let p = path.to_str().unwrap();
    let diff = || rsim(&["diff", p, p, "--baseline-variant", "base", "--candidate-variant", "cand", "--json"]);
    assert_eq!(diff().status.code(), Some(1));
    let file = path.join("episodes.jsonl");
    let rows = fs::read_to_string(&file).unwrap();
    fs::write(file, rows.lines().filter(|l| !l.contains("s012")).collect::<Vec<_>>().join("\n")).unwrap();
    let inconsistent = diff();
    assert_eq!(inconsistent.status.code(), Some(2));
    assert!(inconsistent.stdout.is_empty());
    assert!(String::from_utf8_lossy(&inconsistent.stderr).contains("critical"));
}

#[test]
fn equal_source_approval_can_have_a_negative_pair_weighted_difference() {
    let dir = Dir::new("unequal");
    let mut messages = vec!["cand"; 30];
    messages.extend(["base"; 36]);
    let mut s = spec(&["base", "cand"], &messages, 1);
    s["decision"] = json!({});
    for i in 30..66 {
        s["scenarios"][i]["cluster"] = json!(format!("large{}", (i - 30) / 6));
    }
    let (code, report, html) = run(&s, &dir.0, "unequal", &["--no-cache"]);
    assert_eq!(code, Some(0));
    assert_eq!(report["release"]["status"], "approved");
    assert_eq!(report["next_step"]["action"], "SHIP_WINNER");
    assert!(report["variants"][1]["paired_delta"].as_f64().unwrap() < 0.0);
    assert!(!html.contains("above the baseline"));
    assert!(html.contains("equal weight") && html.contains("pair-weighted difference was −9 points"));
}

#[cfg(unix)]
#[test]
fn a_scoring_error_on_the_baseline_or_both_arms_vetoes_a_margin_pass() {
    let dir = Dir::new("scoring");
    for (name, command) in [("baseline", r#"grep -q PASS && echo '{"passed":true,"detail":"ok"}'"#), ("both", "exit 1")] {
        let mut s = spec(&["base", "cand"], &["base cand"; 60], 1);
        s["decision"] = json!({"margin":0.05});
        s["scenarios"][0]["opening_message"] = json!("cand");
        s["scenarios"][0]["assertions"] = json!([{"kind":"exec", "name":"probe", "command":["sh", "-c", command]}]);
        let (code, report, html) = run(&s, &dir.0, name, &["--no-cache"]);
        assert_eq!(code, Some(2));
        assert_eq!(report["variants"][0]["completed"], 59);
        assert_eq!(report["variants"][1]["completed"], if name == "both" { 59 } else { 60 });
        assert_eq!(report["release"]["status"], "abstained");
        assert_eq!(report["release"]["supported"], false);
        assert_eq!(report["next_step"]["action"], "FIX_EXECUTION");
        assert!(html.contains("Release decision: abstained") && !html.contains(">Approved<"));
        let path = dir.0.join(name);
        let p = path.to_str().unwrap();
        let diff = || rsim(&["diff", p, p, "--baseline-variant", "base", "--candidate-variant", "cand", "--json"]);
        let intact = diff();
        assert_eq!(intact.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&intact.stderr).contains("scoring failed"));
        let file = path.join("episodes.jsonl");
        let rows = fs::read_to_string(&file).unwrap();
        fs::write(file, rows.lines().filter(|l| !l.contains("s000")).collect::<Vec<_>>().join("\n")).unwrap();
        let truncated = diff();
        assert_eq!(truncated.status.code(), Some(2));
        assert!(truncated.stdout.is_empty());
    }
}

#[test]
fn dropping_a_scored_pair_cannot_turn_an_abstention_into_approval() {
    let dir = Dir::new("scored");
    let mut messages = vec!["cand"; 12];
    messages.extend(["base"; 16]);
    let mut s = spec(&["base", "cand"], &messages, 1);
    s["decision"] = json!({});
    for i in 12..27 {
        s["scenarios"][i]["cluster"] = json!(format!("large{}", (i - 12) / 5));
    }
    let (code, report, _) = run(&s, &dir.0, "run", &["--no-cache"]);
    assert_eq!((code, report["release"]["status"].as_str()), (Some(3), Some("abstained")));
    let path = dir.0.join("run");
    let p = path.to_str().unwrap();
    let diff = || rsim(&["diff", p, p, "--baseline-variant", "base", "--candidate-variant", "cand", "--json"]);
    assert_eq!(diff().status.code(), Some(3));
    let file = path.join("episodes.jsonl");
    let rows = fs::read_to_string(&file).unwrap();
    for keep in ["neither", "base", "cand"] {
        let retained: Vec<_> = rows
            .lines()
            .filter(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                row["scenario_id"] != "s027" || row["variant_id"] == keep
            })
            .collect();
        fs::write(&file, retained.join("\n")).unwrap();
        let truncated = diff();
        let summary: Value = serde_json::from_slice(&truncated.stdout).unwrap();
        assert_eq!(truncated.status.code(), Some(3), "kept {keep}");
        assert_eq!(summary["paired_episodes"], 27);
        assert_eq!(summary["outcome"], "insufficient_evidence");
        assert_eq!(summary["release"]["status"], "abstained");
        assert_eq!(summary["release"]["supported"], false);
        let e = &summary["evidence"];
        assert!(e.get("interval").is_none(), "kept {keep}: {e}");
        assert_eq!((e["bound_low"].as_f64(), e["bound_high"].as_f64()), (Some(-1.0), Some(1.0)));
        assert!(summary["ci_low"].is_null() && summary["ci_high"].is_null());
    }
}

#[test]
fn detached_logs_keep_regressions_blocked_without_claiming_source_support() {
    let dir = Dir::new("detached");
    for (name, message, critical, status, code) in [
        ("win", "cand", false, "abstained", 3),
        ("critical", "base", true, "blocked", 1),
        ("tie", "neither", true, "blocked", 1),
        ("loss", "base", false, "blocked", 1),
    ] {
        let mut s = spec(&["base", "cand"], &[message; 20], 1);
        s["scenarios"][0]["assertions"][0]["critical"] = json!(critical);
        run(&s, &dir.0, name, &["--no-cache"]);
        let path = dir.0.join(name).join("episodes.jsonl");
        fs::remove_file(dir.0.join(name).join("report.json")).unwrap();
        let p = path.to_str().unwrap();
        let diff = || rsim(&["diff", p, p, "--baseline-variant", "base", "--candidate-variant", "cand", "--json"]);
        let output = diff();
        assert_eq!(output.status.code(), Some(code));
        let summary: Value = serde_json::from_slice(&output.stdout).unwrap();
        let e = &summary["evidence"];
        assert_eq!(summary["outcome"], if message == "base" { "regression" } else { "insufficient_evidence" });
        assert!(e["observed"]["sources"].is_null() && e["interval"].is_null() && e["plan"].is_null());
        for release in [&summary["release"], &e["release"]] {
            assert_eq!(release["supported"], false);
            assert_eq!(release["status"], status);
            assert_eq!(release["reason"].as_str().unwrap().contains("critical"), critical);
        }
        if critical {
            let rows = fs::read_to_string(&path).unwrap();
            let (first, rest) = rows.split_once('\n').unwrap();
            let mut row: Value = serde_json::from_str(first).unwrap();
            row["error"] = json!("execution failed");
            fs::write(&path, format!("{row}\n{rest}")).unwrap();
            assert_eq!(diff().status.code(), Some(2));
        }
    }
}

#[test]
fn saved_regressions_survive_missing_results_budget_stops_and_critical_failures() {
    let dir = Dir::new("regression");
    for (name, budget, critical) in [("missing", false, false), ("budget", true, false), ("critical", false, true)] {
        let mut s = spec(&["base", "cand"], &["base"; 21], 1);
        s["decision"] = json!({});
        s["scenarios"][0]["assertions"][0]["critical"] = json!(critical);
        let (code, mut report, _) = run(&s, &dir.0, name, &["--no-cache"]);
        assert_eq!(code, Some(1));
        let path = dir.0.join(name);
        let file = path.join("episodes.jsonl");
        let rows: Vec<_> = fs::read_to_string(&file)
            .unwrap()
            .lines()
            .filter(|l| {
                let row: Value = serde_json::from_str(l).unwrap();
                row["scenario_id"] != "s020" || row["variant_id"] != "cand"
            })
            .map(str::to_owned)
            .collect();
        fs::write(file, rows.join("\n")).unwrap();
        report["budget_exhausted"] = json!(budget);
        report["carried_episodes"] = json!(1);
        fs::write(path.join("report.json"), report.to_string()).unwrap();
        let p = path.to_str().unwrap();
        let diff = rsim(&["diff", p, p, "--baseline-variant", "base", "--candidate-variant", "cand", "--json"]);
        assert_eq!(diff.status.code(), Some(1));
        let summary: Value = serde_json::from_slice(&diff.stdout).unwrap();
        assert_eq!(summary["outcome"], "regression");
        assert_eq!(summary["release"]["status"], "blocked");
        assert_eq!(summary["losses"], 20);
        assert_eq!(summary["critical_failures"].as_array().is_some_and(|f| !f.is_empty()), critical);
        let pairs = &summary["evidence"]["observed"];
        assert!(pairs.get("fresh_pairs").is_none() && pairs.get("reused_pairs").is_none());
    }
}

#[test]
fn an_incomplete_saved_pilot_cannot_approve() {
    let dir = Dir::new("pilot");
    let mut s = spec(&["base", "cand"], &["cand"; 20], 1);
    s["trials"] = json!(3);
    s["decision"] = json!({"pilot_trials":2, "margin":0.05});
    let (code, report, html) = run(&s, &dir.0, "pilot", &["--no-cache"]);
    assert_eq!(code, Some(3));
    assert_eq!(report["release"]["status"], "abstained");
    assert_eq!(report["release"]["supported"], false);
    assert_eq!(report["next_step"]["action"], "RERUN_FULL_TO_CONFIRM");
    assert!(html.contains("Release decision: abstained") && !html.contains("Within tolerance"));
    s["decision"] = json!({"margin":0.05});
    let (code, fixed, _) = run(&s, &dir.0, "fixed", &["--no-cache"]);
    assert_eq!(code, Some(0));
    assert_eq!(fixed["release"]["status"], "approved");
    let path = dir.0.join("pilot");
    let file = path.join("episodes.jsonl");
    let rows = fs::read_to_string(&file).unwrap();
    fs::write(file, rows.lines().filter(|l| !l.contains("s019")).collect::<Vec<_>>().join("\n")).unwrap();
    let p = path.to_str().unwrap();
    let diff = rsim(&["diff", p, p, "--baseline-variant", "base", "--candidate-variant", "cand", "--json"]);
    assert_eq!(diff.status.code(), Some(3));
    let summary: Value = serde_json::from_slice(&diff.stdout).unwrap();
    assert_eq!(summary["release"]["supported"], false);
    assert_eq!(summary["release"]["status"], "abstained");
}

#[test]
fn single_variant_failure_and_help_and_tool_call_turns() {
    let dir = Dir::new("wave1");
    let (code, report, _) = run(&spec(&["agent"], &["neither"], 1), &dir.0, "fail", &["--no-cache"]);
    assert_eq!(code, Some(1), "{report}");
    let reason = report["release"]["reason"].as_str().unwrap();
    assert!(reason.contains("checks failed"), "{reason}");
    assert!(!reason.contains("did not regress") && !reason.contains("zero exit status"), "{reason}");

    let diagnose_help = String::from_utf8_lossy(&rsim(&["diagnose", "--help"]).stdout).into_owned();
    assert!(diagnose_help.contains("single model step"), "{diagnose_help}");
    let fork_help = String::from_utf8_lossy(&rsim(&["fork", "--help"]).stdout).into_owned();
    assert!(fork_help.contains("full agent and tool loop"), "{fork_help}");

    let multi_turn = json!({
        "name": "tool-turns",
        "trials": 1,
        "world": {
            "tools": [
                {"name": "lookup", "description": "Look up order", "mode": "static", "input_schema": {}, "response": {"ok": true}},
                {"name": "confirm", "description": "Confirm action", "mode": "static", "input_schema": {}, "response": {"ok": true}}
            ]
        },
        "llm": {
            "kind": "mock",
            "rules": [
                {"user_contains": "turn zero", "unless_tool_called": "lookup", "call_tool": "lookup"},
                {"user_contains": "turn one", "unless_tool_called": "confirm", "call_tool": "confirm"},
                {"user_contains": "turn one", "reply": "confirmed"},
                {"user_contains": "turn zero", "reply": "looked up"}
            ]
        },
        "variants": [{"id": "agent", "name": "agent", "is_baseline": true, "model": "mock", "system_prompt": "test"}],
        "scenarios": [{
            "id": "two_turns",
            "name": "two_turns",
            "persona": "user",
            "goal": "call tools across turns",
            "opening_message": "turn zero",
            "follow_ups": ["turn one"],
            "max_turns": 2,
            "assertions": [
                {"kind": "tool_called", "tool": "lookup"},
                {"kind": "tool_called", "tool": "confirm"}
            ]
        }]
    });
    let (code, _, _) = run(&multi_turn, &dir.0, "turns", &["--no-cache"]);
    assert_eq!(code, Some(0));
    let raw = fs::read_to_string(dir.0.join("turns/episodes.jsonl")).unwrap();
    let row: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
    let calls: Vec<(&str, Option<u64>)> =
        row["tool_calls"].as_array().unwrap().iter().map(|c| (c["tool"].as_str().unwrap(), c["turn"].as_u64())).collect();
    assert_eq!(calls, vec![("lookup", Some(0)), ("confirm", Some(1))]);
}
