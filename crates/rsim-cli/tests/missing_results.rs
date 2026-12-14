#![expect(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use super::release_policy::{Dir, rsim, run, spec, text};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

const TIE: &str = "base cand";
const BOTH_FAIL: &str = "neither";

fn margin_spec(messages: &[&str], per_source: usize, margin: f64, ungraded: &[usize]) -> Value {
    let mut s = spec(&["base", "cand"], messages, per_source);
    s["decision"] = json!({"margin": margin});
    for i in ungraded {
        s["scenarios"][*i]["assertions"] = json!([]);
    }
    s
}

fn diff(base: &Path, cand: &Path) -> (Option<i32>, Value) {
    let args = ["diff", base.to_str().unwrap(), cand.to_str().unwrap(), "--baseline-variant", "base", "--candidate-variant", "cand"];
    let out = rsim(&[&args[..], &["--json"][..]].concat());
    let summary = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code(), summary)
}

fn pairs(missing: &Value) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let n = |key: &str| missing[key].as_u64();
    (n("candidate_only"), n("baseline_only"), n("both"), n("unlocated"))
}

fn worst(missing: &Value) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let n = |key: &str| missing["worst_case"][key].as_u64();
    (n("total"), n("any_loss"), n("all_wins"), n("unobserved"))
}

fn drop_rows(run_dir: &Path, gone: impl Fn(&Value) -> bool) {
    let file = run_dir.join("episodes.jsonl");
    let rows = fs::read_to_string(&file).unwrap();
    let kept: Vec<&str> = rows.lines().filter(|line| !gone(&serde_json::from_str(line).unwrap())).collect();
    fs::write(file, kept.join("\n")).unwrap();
}

#[test]
fn eighty_of_a_hundred_clean_ties_with_twenty_missing_do_not_approve_in_a_run_or_a_saved_diff() {
    let dir = Dir::new("eighty");
    let ungraded: Vec<usize> = (80..100).collect();
    let s = margin_spec(&[TIE; 100], 1, 0.05, &ungraded);
    let (code, report, html) = run(&s, &dir.0, "run", &["--no-cache"]);
    let e = &report["variants"][1]["evidence"];
    assert_eq!(code, Some(3), "{e}");
    assert_eq!((e["outcome"].as_str(), e["release"]["status"].as_str()), (Some("insufficient_evidence"), Some("abstained")));
    assert_eq!(e["missingness_downgraded"], true);
    let seen = &e["observed"];
    assert_eq!(
        (seen["scheduled_pairs"].as_u64(), seen["comparable_pairs"].as_u64(), seen["ties"].as_u64()),
        (Some(100), Some(80), Some(80))
    );
    assert_eq!(seen["sources"]["total"], 80);
    let missing = &seen["missing"];
    assert_eq!(pairs(missing), (Some(0), Some(0), Some(20), Some(0)));
    assert_eq!(missing["baseline"], json!({"unscored": 20, "absent": 0}));
    assert_eq!(missing["candidate"], json!({"unscored": 20, "absent": 0}));
    assert_eq!(worst(missing), (Some(100), Some(20), Some(0), Some(20)));
    assert!(missing["worst_case"]["approve_p"].as_f64().unwrap() > 0.05, "{missing}");
    assert!((e["release"]["approve_p"].as_f64().unwrap() - 0.95_f64.powi(80)).abs() < 1e-12, "the observed-data p is kept: {e}");
    let reason = e["release"]["reason"].as_str().unwrap();
    assert!(reason.starts_with("Withheld: 20 of 100 scheduled pairs are missing a comparable result"), "{reason}");
    assert_eq!(report["release"]["status"], "abstained");
    for arm in 0..2 {
        let observed = &report["variants"][arm]["observed"];
        let counts = (observed["scheduled"].as_u64(), observed["finished"].as_u64(), observed["scored"].as_u64());
        assert_eq!(counts, (Some(100), Some(100), Some(80)));
        assert_eq!(report["variants"][arm]["unscorable"]["ungraded"], 20);
    }
    assert!(html.contains("Release decision: abstained") && !html.contains(">Approved<"), "page approves");
    assert!(html.contains("missing: 20 of 100 scheduled pairs") && html.contains("20 unscored, 0 not run"), "page hides the missing pairs");
    assert_eq!(
        (report["next_step"]["action"].as_str(), report["next_step"]["target_variant"].as_str()),
        (Some("RERUN_FULL_TO_CONFIRM"), Some("cand"))
    );
    assert!(html.contains("Confirm cand") && !html.contains("Not worth shipping"), "page reads missing results as a failed candidate");

    let human = text(&dir.0.join("run.json"), &dir.0.join("human"), &["--no-cache"]);
    assert!(human.contains("observed: 80 comparable pairs of 100 scheduled"), "{human}");
    assert!(human.contains("missing: 20 of 100 scheduled pairs │ candidate only 0, baseline only 0, both arms 20"), "{human}");
    assert!(human.contains("baseline: 20 unscored, 0 not run │ candidate: 20 unscored, 0 not run"), "{human}");
    assert!(human.contains("worst case: 20 harmed, 0 improved of 100 sources"), "{human}");
    assert!(human.contains("base observed: 80 of 100 episodes scheduled scored") && human.contains("20 unscored, 0 not run"), "{human}");
    assert!(human.contains("release: abstained") && human.contains("release decision: abstained"), "{human}");

    let saved = dir.0.join("run");
    let (code, summary) = diff(&saved, &saved);
    assert_eq!(code, Some(3), "{summary}");
    assert_eq!(summary["evidence"], *e);
    assert_eq!(summary["release"]["status"], "abstained");
    let args = ["diff", saved.to_str().unwrap(), saved.to_str().unwrap(), "--baseline-variant", "base", "--candidate-variant", "cand"];
    let human = String::from_utf8_lossy(&rsim(&args).stdout).into_owned();
    assert!(human.contains("missing: 20 of 100 scheduled pairs") && human.contains("release decision: abstained"), "{human}");
}

#[test]
fn a_complete_run_and_one_missing_source_in_a_hundred_still_approve_but_two_do_not() {
    let dir = Dir::new("controls");
    for (gaps, approved) in [(0, true), (1, true), (2, false)] {
        let ungraded: Vec<usize> = (100 - gaps..100).collect();
        let s = margin_spec(&[TIE; 100], 1, 0.05, &ungraded);
        let name = format!("gaps{gaps}");
        let (code, report, html) = run(&s, &dir.0, &name, &["--no-cache"]);
        let e = &report["variants"][1]["evidence"];
        assert_eq!(code, Some(if approved { 0 } else { 3 }), "{gaps} missing: {e}");
        assert_eq!(e["release"]["status"], if approved { "approved" } else { "abstained" }, "{gaps} missing");
        assert_eq!(report["release"]["status"], e["release"]["status"]);
        assert_eq!(e.get("missingness_downgraded").is_some(), !approved, "{e}");
        assert_eq!(html.contains(">Approved<"), approved, "{gaps} missing");
        let missing = e["observed"].get("missing");
        assert_eq!(missing.is_some(), gaps > 0, "{e}");
        if let Some(missing) = missing {
            assert_eq!(pairs(missing), (Some(0), Some(0), Some(gaps as u64), Some(0)));
            assert_eq!(worst(missing), (Some(100), Some(gaps as u64), Some(0), Some(gaps as u64)));
            assert_eq!(missing["worst_case"]["approve_p"].as_f64().unwrap() <= 0.05, approved, "{missing}");
        }
        if gaps == 1 {
            let reason = e["release"]["reason"].as_str().unwrap();
            assert!(reason.contains("1 of 100 scheduled pairs is missing a comparable result; the rule is still met"), "{reason}");
        }
        let saved = dir.0.join(&name);
        let (diff_code, summary) = diff(&saved, &saved);
        assert_eq!(diff_code, code, "{summary}");
        assert_eq!(summary["evidence"], *e);
    }
}

#[test]
fn missing_results_count_once_per_independent_source_including_sources_with_no_pair_at_all() {
    let dir = Dir::new("sources");
    for (name, ungraded, approved, unobserved, harmed) in
        [("part", vec![0], true, 0, 1), ("whole", vec![0, 1], true, 1, 1), ("spread", vec![0, 2], false, 0, 2)]
    {
        let s = margin_spec(&[TIE; 16], 2, 0.5, &ungraded);
        let (code, report, _) = run(&s, &dir.0, name, &["--no-cache"]);
        let e = &report["variants"][1]["evidence"];
        assert_eq!(code, Some(if approved { 0 } else { 3 }), "{name}: {e}");
        let seen = &e["observed"];
        assert_eq!(seen["sources"]["total"], 8 - unobserved, "{name}");
        assert_eq!(pairs(&seen["missing"]), (Some(0), Some(0), Some(ungraded.len() as u64), Some(0)), "{name}");
        assert_eq!(worst(&seen["missing"]), (Some(8), Some(harmed), Some(0), Some(unobserved)), "{name}");
        let saved = dir.0.join(name);
        assert_eq!(diff(&saved, &saved).0, code, "{name}");
    }
}

#[test]
fn a_missing_result_counts_against_the_candidate_only_where_it_could_hide_a_loss() {
    let dir = Dir::new("asymmetric");
    let mut messages = vec![TIE; 98];
    messages.extend([BOTH_FAIL; 2]);
    for (name, ungraded) in [("full", vec![]), ("passes", vec![0, 1]), ("fails", vec![98, 99])] {
        let (code, report, _) = run(&margin_spec(&messages, 1, 0.05, &ungraded), &dir.0, name, &["--no-cache"]);
        assert_eq!(code, Some(if name == "full" { 0 } else { 3 }), "{name}: {}", report["release"]);
    }
    let side = |candidate: bool| if candidate { (Some(2), Some(0), Some(0), Some(0)) } else { (Some(0), Some(2), Some(0), Some(0)) };
    for (base, cand, candidate_missing, approved) in
        [("full", "passes", true, false), ("full", "fails", true, true), ("passes", "full", false, true), ("fails", "full", false, false)]
    {
        let (code, summary) = diff(&dir.0.join(base), &dir.0.join(cand));
        let e = &summary["evidence"];
        let label = format!("{base} against {cand}: {e}");
        assert_eq!(code, Some(if approved { 0 } else { 3 }), "{label}");
        assert_eq!(summary["release"]["status"], if approved { "approved" } else { "abstained" }, "{label}");
        let missing = &e["observed"]["missing"];
        assert_eq!(pairs(missing), side(candidate_missing), "{label}");
        let (unscored, complete) = (json!({"unscored": 2, "absent": 0}), json!({"unscored": 0, "absent": 0}));
        assert_eq!(missing["candidate"], if candidate_missing { unscored.clone() } else { complete.clone() }, "{label}");
        assert_eq!(missing["baseline"], if candidate_missing { complete } else { unscored }, "{label}");
        assert_eq!(worst(missing), (Some(100), Some(if approved { 0 } else { 2 }), Some(0), Some(2)), "{label}");
        assert_eq!(
            (e["observed"]["scheduled_pairs"].as_u64(), e["observed"]["comparable_pairs"].as_u64()),
            (Some(100), Some(98)),
            "{label}"
        );
    }
}

#[test]
fn a_budget_stop_shows_the_pairs_it_never_ran_and_does_not_approve() {
    let dir = Dir::new("budget");
    let mut s = margin_spec(&[TIE; 12], 1, 0.5, &[]);
    let (code, priced, _) = run(&s, &dir.0, "priced", &["--no-cache"]);
    assert_eq!((code, priced["release"]["status"].as_str()), (Some(0), Some("approved")));
    assert!(priced["total_cost_usd"].as_f64().unwrap() > 0.0, "the mock run must be priced for a budget to stop it");
    s["trials"] = json!(2);
    s["budget_usd"] = priced["total_cost_usd"].clone();
    let (code, report, html) = run(&s, &dir.0, "stopped", &["--no-cache"]);
    let e = &report["variants"][1]["evidence"];
    assert_eq!(code, Some(3), "{report}");
    assert_eq!((report["budget_exhausted"].as_bool(), report["budget_skipped_episodes"].as_u64()), (Some(true), Some(24)));
    assert_eq!((e["release"]["status"].as_str(), report["release"]["status"].as_str()), (Some("abstained"), Some("abstained")));
    let seen = &e["observed"];
    assert_eq!((seen["scheduled_pairs"].as_u64(), seen["comparable_pairs"].as_u64()), (Some(24), Some(12)));
    assert_eq!(pairs(&seen["missing"]), (Some(0), Some(0), Some(12), Some(0)));
    assert_eq!(seen["missing"]["baseline"], json!({"unscored": 0, "absent": 12}));
    assert_eq!(seen["missing"]["candidate"], json!({"unscored": 0, "absent": 12}));
    assert_eq!(worst(&seen["missing"]), (Some(12), Some(12), Some(0), Some(0)));
    let arm = &report["variants"][1]["observed"];
    assert_eq!((arm["scheduled"].as_u64(), arm["finished"].as_u64(), arm["scored"].as_u64()), (Some(24), Some(12), Some(12)));
    assert!(html.contains("Release decision: abstained") && !html.contains(">Approved<"), "page approves a budget stop");

    let human = text(&dir.0.join("stopped.json"), &dir.0.join("human"), &["--no-cache"]);
    assert!(human.contains("base observed: 12 of 24 episodes scheduled scored") && human.contains("0 unscored, 12 not run"), "{human}");
    assert!(human.contains("both arms 12 │ baseline: 0 unscored, 12 not run │ candidate: 0 unscored, 12 not run"), "{human}");
    assert!(human.contains("Run budget exhausted. Episodes skipped: 24"), "{human}");

    let saved = dir.0.join("stopped");
    let (code, summary) = diff(&saved, &saved);
    assert_eq!((code, summary["release"]["status"].as_str()), (Some(3), Some("abstained")), "{summary}");
    let seen = &summary["evidence"]["observed"];
    assert_eq!((seen["scheduled_pairs"].as_u64(), seen["comparable_pairs"].as_u64()), (Some(24), Some(12)));
    assert_eq!(pairs(&seen["missing"]), (Some(0), Some(0), Some(0), Some(12)), "a log cannot say which slots never ran");
    assert_eq!(worst(&seen["missing"]), (Some(12), Some(12), Some(0), Some(0)));
    let saved_text = diff_text(&saved);
    assert!(saved_text.contains("not in the log 12") && saved_text.contains("located pairs only"), "{saved_text}");
}

#[test]
fn a_pruned_candidate_keeps_its_regression_and_shows_the_pairs_it_never_ran() {
    let dir = Dir::new("pruned");
    let mut s = spec(&["base", "cand"], &["base"; 10], 1);
    s["trials"] = json!(3);
    s["strategy"] = json!("early_stop");
    let (code, report, _) = run(&s, &dir.0, "run", &["--no-cache"]);
    let candidate = &report["variants"][1];
    assert_eq!(code, Some(1), "{report}");
    assert_eq!((candidate["verdict"].as_str(), candidate["pruned_episodes"].as_u64()), (Some("PRUNED (WORSE)"), Some(20)));
    let e = &candidate["evidence"];
    assert_eq!(e["outcome"], "regression");
    assert!(e.get("missingness_downgraded").is_none(), "{e}");
    let seen = &e["observed"];
    assert_eq!(
        (seen["scheduled_pairs"].as_u64(), seen["comparable_pairs"].as_u64(), seen["losses"].as_u64()),
        (Some(30), Some(10), Some(10))
    );
    assert_eq!(pairs(&seen["missing"]), (Some(20), Some(0), Some(0), Some(0)));
    assert_eq!(seen["missing"]["candidate"], json!({"unscored": 0, "absent": 20}));
    assert_eq!(seen["missing"]["baseline"], json!({"unscored": 0, "absent": 0}));

    let saved = dir.0.join("run");
    let (code, summary) = diff(&saved, &saved);
    assert_eq!(code, Some(1), "{summary}");
    assert_eq!((summary["outcome"].as_str(), summary["release"]["status"].as_str()), (Some("regression"), Some("blocked")));
    assert_eq!(summary["search_only"], true);
    assert_eq!(summary["evidence"]["observed"]["missing"], seen["missing"]);
}

#[test]
fn a_truncated_or_bare_log_reports_only_what_it_can_locate_and_never_approves() {
    let dir = Dir::new("truncated");
    let (code, report, _) = run(&margin_spec(&[TIE; 100], 1, 0.05, &[]), &dir.0, "run", &["--no-cache"]);
    assert_eq!((code, report["release"]["status"].as_str()), (Some(0), Some("approved")));
    let saved = dir.0.join("run");
    let bare = dir.0.join("bare.jsonl");

    drop_rows(&saved, |row| row["scenario_id"] == "s099");
    let (code, summary) = diff(&saved, &saved);
    let e = &summary["evidence"];
    assert_eq!(
        (code, summary["release"]["status"].as_str(), summary["release"]["supported"].as_bool()),
        (Some(3), Some("abstained"), Some(false))
    );
    assert!(e["release"]["reason"].as_str().unwrap().contains("differs from the saved report"), "{e}");
    assert_eq!((e["observed"]["scheduled_pairs"].as_u64(), e["observed"]["comparable_pairs"].as_u64()), (Some(100), Some(99)));
    assert_eq!(pairs(&e["observed"]["missing"]), (Some(0), Some(0), Some(0), Some(1)));
    assert_eq!(worst(&e["observed"]["missing"]), (Some(99), Some(1), Some(0), Some(0)));

    drop_rows(&saved, |row| row["scenario_id"] == "s098" && row["variant_id"] == "cand");
    let (code, summary) = diff(&saved, &saved);
    let missing = &summary["evidence"]["observed"]["missing"];
    assert_eq!(code, Some(3), "{summary}");
    assert_eq!(summary["evidence"]["missingness_downgraded"], true);
    assert_eq!(pairs(missing), (Some(1), Some(0), Some(0), Some(1)));
    assert_eq!(
        (missing["candidate"].clone(), missing["baseline"].clone()),
        (json!({"unscored": 0, "absent": 1}), json!({"unscored": 0, "absent": 0}))
    );
    assert_eq!(worst(missing), (Some(99), Some(2), Some(0), Some(1)));

    fs::copy(saved.join("episodes.jsonl"), &bare).unwrap();
    let args = [
        "diff",
        bare.to_str().unwrap(),
        bare.to_str().unwrap(),
        "--margin",
        "0.05",
        "--baseline-variant",
        "base",
        "--candidate-variant",
        "cand",
    ];
    let out = rsim(&[&args[..], &["--json"][..]].concat());
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    let seen = &summary["evidence"]["observed"];
    assert_eq!((out.status.code(), summary["release"]["status"].as_str()), (Some(3), Some("abstained")), "{summary}");
    assert!(seen.get("scheduled_pairs").is_none() && seen.get("sources").is_none(), "a bare log has no schedule: {seen}");
    assert_eq!(pairs(&seen["missing"]), (Some(1), Some(0), Some(0), Some(0)));
    assert!(seen["missing"].get("worst_case").is_none(), "no bound without a schedule: {seen}");
    let human = String::from_utf8_lossy(&rsim(&args).stdout).into_owned();
    assert!(human.contains("schedule unknown") && human.contains("worst case: not bounded"), "{human}");
}

#[cfg(unix)]
#[test]
fn a_baseline_only_scoring_error_stays_an_error_beside_missing_results() {
    let dir = Dir::new("baseline-error");
    let ungraded: Vec<usize> = (80..100).collect();
    let mut s = margin_spec(&[TIE; 100], 1, 0.05, &ungraded);
    s["scenarios"][0]["opening_message"] = json!("cand");
    let probe = r#"grep -q PASS && echo '{"passed":true,"detail":"ok"}'"#;
    s["scenarios"][0]["assertions"] = json!([{"kind":"exec", "name":"probe", "command":["sh", "-c", probe]}]);
    let (code, report, html) = run(&s, &dir.0, "run", &["--no-cache"]);
    assert_eq!(code, Some(2), "{report}");
    let (base, cand) = (&report["variants"][0], &report["variants"][1]);
    assert_eq!((base["unscorable"]["scoring_failed"].as_u64(), base["unscorable"]["ungraded"].as_u64()), (Some(1), Some(20)));
    assert_eq!((cand["unscorable"]["scoring_failed"].as_u64(), cand["unscorable"]["ungraded"].as_u64()), (Some(0), Some(20)));
    assert_eq!((base["observed"]["finished"].as_u64(), base["observed"]["scored"].as_u64()), (Some(100), Some(79)));
    assert_eq!(cand["verdict"], "ERROR");
    assert!(cand.get("evidence").is_none(), "an errored comparison has no evidence to approve from: {cand}");
    assert_eq!((report["release"]["status"].as_str(), report["release"]["supported"].as_bool()), (Some("abstained"), Some(false)));
    assert_eq!(report["next_step"]["action"], "FIX_EXECUTION");
    assert!(html.contains("Release decision: abstained") && !html.contains(">Approved<"), "page approves an errored run");
    let human = text(&dir.0.join("run.json"), &dir.0.join("human"), &["--no-cache"]);
    assert!(human.contains("base observed: 79 of 100 episodes scheduled scored") && human.contains("21 unscored, 0 not run"), "{human}");

    let saved = dir.0.join("run");
    let args =
        ["diff", saved.to_str().unwrap(), saved.to_str().unwrap(), "--baseline-variant", "base", "--candidate-variant", "cand", "--json"];
    let out = rsim(&args);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty() && String::from_utf8_lossy(&out.stderr).contains("scoring failed"));
    let mut compact = report;
    compact["scenario_results"] = json!([]);
    fs::write(saved.join("report.json"), compact.to_string()).unwrap();
    drop_rows(&saved, |row| row["scenario_id"] == "s000");
    let out = rsim(&args);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty() && String::from_utf8_lossy(&out.stderr).contains("scoring failed"));
}

#[test]
fn a_set_breakdown_and_a_reused_run_count_the_same_missing_pairs() {
    let dir = Dir::new("scopes");
    let mut s = margin_spec(&[TIE; 24], 1, 0.5, &[12, 13]);
    for (i, scenario) in s["scenarios"].as_array_mut().unwrap().iter_mut().enumerate() {
        scenario["set"] = json!(if i < 12 { "left" } else { "right" });
    }
    let (code, fresh, _) = run(&s, &dir.0, "kept", &[]);
    let e = &fresh["variants"][1]["evidence"];
    assert_eq!((code, e["release"]["status"].as_str()), (Some(0), Some("approved")), "{e}");
    assert_eq!(pairs(&e["observed"]["missing"]), (Some(0), Some(0), Some(2), Some(0)));
    assert_eq!(worst(&e["observed"]["missing"]), (Some(24), Some(2), Some(0), Some(2)));
    assert_eq!((e["observed"]["fresh_pairs"].as_u64(), e["observed"]["reused_pairs"].as_u64()), (Some(22), Some(0)));
    let set = |name: &str| {
        let sets = fresh["sets"].as_array().unwrap();
        sets.iter().find(|set| set["set"] == name).unwrap_or_else(|| panic!("no set {name}: {sets:?}"))["variants"][1]["evidence"].clone()
    };
    let (left, right) = (set("left"), set("right"));
    assert_eq!((left["release"]["status"].as_str(), right["release"]["status"].as_str()), (Some("not_requested"), Some("not_requested")));
    assert_eq!((left["observed"]["scheduled_pairs"].as_u64(), left["observed"]["comparable_pairs"].as_u64()), (Some(12), Some(12)));
    assert!(left["observed"].get("missing").is_none(), "{left}");
    assert_eq!((right["observed"]["scheduled_pairs"].as_u64(), right["observed"]["comparable_pairs"].as_u64()), (Some(12), Some(10)));
    assert_eq!(pairs(&right["observed"]["missing"]), (Some(0), Some(0), Some(2), Some(0)));
    assert_eq!(worst(&right["observed"]["missing"]), (Some(12), Some(2), Some(0), Some(2)));

    let (code, cached, _) = run(&s, &dir.0, "kept", &[]);
    let again = &cached["variants"][1]["evidence"];
    assert_eq!((code, again["release"]["status"].as_str()), (Some(0), Some("approved")), "{again}");
    assert_eq!((again["observed"]["fresh_pairs"].as_u64(), again["observed"]["reused_pairs"].as_u64()), (Some(0), Some(22)));
    assert_eq!(again["observed"]["missing"], e["observed"]["missing"]);
    let saved = dir.0.join("kept");
    let (code, summary) = diff(&saved, &saved);
    assert_eq!(code, Some(0), "{summary}");
    assert_eq!(summary["evidence"], *again);
}

fn diff_text(saved: &Path) -> String {
    let path = saved.to_str().unwrap();
    let out = rsim(&["diff", path, path, "--baseline-variant", "base", "--candidate-variant", "cand"]);
    assert_eq!(out.status.code(), Some(3));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn masking_a_loss_in_a_diff_cannot_borrow_a_harmless_missing_source() {
    let dir = Dir::new("mask-diff");
    let mut messages = [TIE; 93];
    messages[91] = "base";
    messages[92] = BOTH_FAIL;
    for (name, gaps, expected) in [("full", vec![], 0), ("one", vec![92], 3), ("two", vec![91, 92], 3)] {
        run(&margin_spec(&messages, 1, 0.05, &gaps), &dir.0, name, &["--no-cache"]);
        let (code, summary) = diff(&dir.0.join("full"), &dir.0.join(name));
        assert_eq!(code, Some(expected), "{name}: {}", summary["release"]);
        if expected == 3 {
            assert_eq!(summary["release"]["status"], "abstained");
        }
        if name == "two" {
            let worst = &summary["evidence"]["observed"]["missing"]["worst_case"];
            assert_eq!(worst["any_loss"], 1);
            assert!(worst["approve_p"].as_f64().unwrap() > 0.05, "{worst}");
        }
    }
}

#[test]
fn masking_a_recorded_loss_cannot_remove_the_scope_veto() {
    let dir = Dir::new("mask-scope");
    let mut messages = [TIE; 100];
    messages[0] = "base";
    for (name, gaps) in [("graded", vec![]), ("ungraded", vec![0])] {
        let mut s = margin_spec(&messages, 1, 0.05, &gaps);
        s["scenarios"][0]["trace_seed"] = json!({"id": "seed", "openingMessages": [{"role": "user", "content": "base"}]});
        let (code, report, _) = run(&s, &dir.0, name, &["--no-cache"]);
        let saved = dir.0.join(name);
        let (diff_code, summary) = diff(&saved, &saved);
        assert_eq!((code, diff_code), (Some(3), Some(3)), "{name}: {} {}", report["release"], summary["release"]);
        assert_eq!(report["next_step"]["action"], "CONFIRM_END_TO_END", "{name}");
        assert_eq!(report["next_step"]["target_variant"], "cand");
        assert!(report["next_step"]["rationale"].as_str().unwrap().contains("end to end"));
        for e in [&report["variants"][1]["evidence"], &summary["evidence"]] {
            assert_eq!(e["observed"]["ties"], 99);
            assert!(e.get("missingness_downgraded").is_none());
            assert_eq!(e["observed"]["scope_pairs"]["end_to_end"], 99);
            assert_eq!(e["observed"]["scope_pairs"]["recorded_state"], usize::from(gaps.is_empty()));
            assert_eq!(e["release"]["supported"], false);
            assert_eq!(e["release"]["status"], "abstained");
        }
    }
}

#[test]
fn masking_a_loss_in_a_large_source_cannot_restore_support() {
    let dir = Dir::new("mask-support");
    let mut messages = [TIE; 26];
    messages[0] = "base";
    for (name, gaps, expected) in [("full", vec![], 0), ("one", vec![11], 3), ("two", vec![0, 11], 3)] {
        let mut s = margin_spec(&messages, 1, 0.5, &gaps);
        for i in 0..12 {
            s["scenarios"][i]["cluster"] = json!(if i < 10 { "large" } else { "small" });
        }
        let (code, report, _) = run(&s, &dir.0, name, &["--no-cache"]);
        let e = &report["variants"][1]["evidence"];
        assert_eq!(code, Some(expected), "{name}: {e}");
        if expected == 3 {
            assert_eq!(report["release"]["status"], "abstained");
            assert_eq!(e["release"]["supported"], false);
        }
        if name == "two" {
            let worst = &e["observed"]["missing"]["worst_case"];
            assert!(worst["approve_p"].as_f64().unwrap() < 0.05, "{worst}");
            assert!(worst["min_effective_sources"].as_f64().unwrap() <= 625.0 / 115.0, "{worst}");
        }
    }
}

#[test]
fn missing_scores_must_not_make_an_unsupported_source_design_look_balanced() {
    let dir = Dir::new("effective");
    let mut s = margin_spec(&[TIE; 110], 1, 0.5, &[]);
    for i in 1..=100 {
        s["scenarios"][i]["cluster"] = json!("source000");
    }
    assert_eq!(run(&s, &dir.0, "complete", &["--no-cache"]).0, Some(3));
    for i in 1..=100 {
        s["scenarios"][i]["assertions"] = json!([]);
    }
    let (code, report, html) = run(&s, &dir.0, "partial", &["--no-cache"]);
    let e = &report["variants"][1]["evidence"];
    assert_eq!(code, Some(3), "{e}");
    assert_eq!(e["missingness_downgraded"], true);
    assert_eq!(e["release"]["status"], "abstained");
    assert!(html.contains("effective sources") && !html.contains(">Approved<"));
    let missing = &e["observed"]["missing"];
    assert_eq!(worst(missing), (Some(10), Some(1), Some(0), Some(0)));
    assert!(missing["worst_case"]["approve_p"].as_f64().unwrap() < 0.05);
    let saved = dir.0.join("partial");
    let (code, summary) = diff(&saved, &saved);
    assert_eq!(code, Some(3));
    assert_eq!(summary["evidence"], *e);
    let balanced = margin_spec(&[TIE; 32], 2, 0.5, &[1]);
    assert_eq!(run(&balanced, &dir.0, "balanced", &["--no-cache"]).0, Some(0));
}

#[test]
fn disjoint_saved_results_show_gaps_even_without_evidence() {
    let dir = Dir::new("disjoint");
    run(&margin_spec(&[TIE; 100], 1, 0.05, &[]), &dir.0, "run", &["--no-cache"]);
    let saved = dir.0.join("run");
    drop_rows(&saved, |row| {
        let i = row["scenario_id"].as_str().unwrap()[1..].parse::<usize>().unwrap();
        if row["variant_id"] == "base" { i >= 5 } else { !(5..10).contains(&i) }
    });
    let (code, summary) = diff(&saved, &saved);
    assert_eq!(code, Some(3));
    assert!(summary["evidence"].is_null());
    assert_eq!(pairs(&summary["missing"]), (Some(5), Some(5), Some(0), Some(90)));
    let human = diff_text(&saved);
    assert!(
        human.contains("100 of 100 scheduled pairs") && human.contains("candidate only 5, baseline only 5, both arms 0, not in the log 90"),
        "{human}"
    );
}

#[test]
fn shorter_candidate_schedule_can_hide_losses_only_on_baseline_passes() {
    let dir = Dir::new("shorter");
    run(&margin_spec(&[TIE; 59], 1, 0.05, &[]), &dir.0, "short", &["--no-cache"]);
    for (name, extra, code, losses) in [("fails", BOTH_FAIL, 0, 0), ("passes", TIE, 3, 41)] {
        let mut msgs = [TIE; 100];
        msgs[59..].fill(extra);
        run(&margin_spec(&msgs, 1, 0.05, &[]), &dir.0, name, &["--no-cache"]);
        let (actual, summary) = diff(&dir.0.join(name), &dir.0.join("short"));
        assert_eq!(actual, Some(code), "{summary}");
        let missing = &summary["evidence"]["observed"]["missing"];
        assert_eq!(worst(missing), (Some(100), Some(losses), Some(0), Some(41)));
        assert_eq!(missing["candidate"]["absent"], 41);
    }
}

#[cfg(unix)]
#[test]
fn baseline_scoring_errors_do_not_erase_known_losses() {
    let dir = Dir::new("error-loss");
    let mut s = margin_spec(&[TIE; 60], 1, 0.05, &[]);
    s["scenarios"][0]["opening_message"] = json!("cand");
    s["scenarios"][1]["opening_message"] = json!("base");
    let probe = r#"grep -q PASS && echo '{"passed":true,"detail":"ok"}'"#;
    s["scenarios"][0]["assertions"] = json!([{"kind":"exec", "name":"probe", "command":["sh", "-c", probe]}]);
    let (code, report, _) = run(&s, &dir.0, "run", &["--no-cache"]);
    let c = &report["variants"][1];
    assert_eq!(code, Some(2));
    assert_eq!(c["verdict"], "ERROR");
    assert!(c["evidence"].is_null() && c["paired_delta"].is_null() && c["ci_low"].is_null() && c["ci_high"].is_null());
    assert_eq!((c["wins"].as_u64(), c["losses"].as_u64(), c["ties"].as_u64()), (Some(0), Some(1), Some(58)));
    assert_eq!(report["variants"][0]["ties"], 0);
}

#[tokio::test]
async fn selecting_cells_never_implies_a_full_paired_schedule() {
    use rsim_core::cell_selection::CellSelection;
    use rsim_core::scheduler::{HostedBindings, RunOptions, execute_run_streaming_with_bindings};
    let dir = Dir::new("selection");
    let mut grid = spec(&["base", "cand"], &["cand"; 20], 1);
    grid["budget_usd"] = json!(5.0);
    grid["strategy"] = json!("full");
    let s = serde_json::from_value(grid).unwrap();
    let opts = RunOptions {
        use_cache: false,
        save_simpacks: false,
        output_dir: dir.0.clone(),
        quiet: true,
        spec_dir: None,
        cancel: None,
        unused_scenarios: 0,
        causal_prefix_reuse: false,
    };
    let indices = (0..25).collect::<Vec<_>>();
    let digest = CellSelection::digest_for(&s, "selected", "attempt", &"5".repeat(64), &indices).unwrap();
    let bindings = HostedBindings { cell_selection: Some(CellSelection { indices, digest, deferred: None }), ..Default::default() };
    let result =
        execute_run_streaming_with_bindings(&s, &opts, Some("selected".into()), None, Default::default(), &[], bindings).await.unwrap();
    assert!(result.report.search_only && result.report.scheduled_per_variant.is_none());
    assert!(result.report.variants.is_empty());
    let report = serde_json::to_value(&result.report).unwrap();
    assert_ne!(report["release"]["status"], "approved");
    fs::write(dir.0.join("report.json"), report.to_string()).unwrap();
    let rows: Vec<_> = result.records.iter().map(|r| serde_json::to_string(r).unwrap()).collect();
    fs::write(dir.0.join("episodes.jsonl"), rows.join("\n")).unwrap();
    let (code, summary) = diff(&dir.0, &dir.0);
    assert_eq!(code, Some(3));
    assert_eq!(summary["search_only"], true);
    let seen = &summary["evidence"]["observed"];
    assert_eq!(seen["comparable_pairs"], 12);
    assert!(seen.get("scheduled_pairs").is_none(), "{seen}");
}
