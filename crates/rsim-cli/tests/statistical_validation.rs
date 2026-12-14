use super::release_policy::{Dir, rsim, run, spec};
use serde_json::{Value, json};
use std::fs;

fn release(report: &Value, variant: usize) -> &Value {
    &report["variants"][variant]["evidence"]["release"]
}

fn near(value: &Value, want: f64) {
    let got = value.as_f64().unwrap_or(f64::NAN);
    assert!((got - want).abs() <= 1e-12, "{got} != {want}");
}

#[test]
fn the_fast_validation_suite_passes_and_writes_machine_readable_results_and_curves() {
    let dir = Dir::new("validation");
    let out = dir.0.join("validation");
    let output = rsim(&["calibrate", "--suite", "fast", "--replications", "10", "--seed", "11", "--json", "--out", out.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let saved: Value = serde_json::from_str(&fs::read_to_string(out.join("validation.json")).unwrap()).unwrap();
    assert_eq!(saved, report, "the saved results must be the reported results");
    assert_eq!(report["schema"], "rsim-statistical-validation/v1");
    assert_eq!((report["all_passed"].as_bool(), report["config"]["tier"].as_str()), (Some(true), Some("fast")));
    assert_eq!((report["config"]["replications"].as_u64(), report["config"]["seed"].as_u64()), (Some(10), Some(11)));
    assert_eq!(report["summary"]["failed"], json!([]));
    assert_eq!(report["policy"]["acceptable_inflation"].as_f64(), Some(0.0));
    for section in ["exact", "datasets", "controls", "cells", "paths", "regimes"] {
        assert!(report[section].as_array().is_some_and(|rows| !rows.is_empty()), "{section} is empty");
    }
    assert_eq!(report["regimes"].as_array().unwrap().len(), 14);
    assert!(report["controls"].as_array().unwrap().iter().all(|control| control["detected"] == true), "{}", report["controls"]);
    let duplicated = report["exact"].as_array().unwrap().iter().find(|case| case["name"] == "duplication/510-pairs").unwrap();
    near(&duplicated["points"][0]["approve"], 11.0 / 1024.0);

    let page = fs::read_to_string(out.join("validation.md")).unwrap();
    for heading in [
        "Result: PASS",
        "## Exact layer",
        "## Power and error curves",
        "## Interval coverage",
        "## Negative controls",
        "## Inference paths",
    ] {
        assert!(page.contains(heading), "validation.md lacks {heading}");
    }
    assert!(page.contains("rsim calibrate --suite fast --replications 10 --seed 11"), "the page must say how to reproduce it");
}

#[test]
fn calibrate_rejects_options_that_do_not_apply_to_the_chosen_suite() {
    let dir = Dir::new("validation-usage");
    let out = dir.0.join("out");
    for args in [
        &["calibrate", "--suite", "fast", "--margin", "0.1"][..],
        &["calibrate", "--suite", "extended", "--alpha", "0.1"],
        &["calibrate", "--suite", "fast", "--replications", "0"],
        &["calibrate", "--out", out.to_str().unwrap()],
        &["calibrate", "--suite", "nightly"],
    ] {
        let output = rsim(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        assert!(output.stdout.is_empty() && !out.exists(), "{args:?} must not report or write anything");
    }
    let help = String::from_utf8_lossy(&rsim(&["calibrate", "--help"]).stdout).into_owned();
    assert!(help.contains("--suite") && help.contains("extended") && help.contains("--out"), "{help}");
}

#[test]
fn duplicating_trials_changes_no_release_decision_end_to_end() {
    let dir = Dir::new("validation-duplication");
    let sources = |wins: usize| -> Vec<&'static str> { (0..10).map(|i| if i < wins { "cand" } else { "base" }).collect() };
    for (wins, code, status, approve_p) in [(9, 0, "approved", 11.0 / 1024.0), (8, 3, "abstained", 56.0 / 1024.0)] {
        for trials in [1, 5] {
            let mut s = spec(&["base", "cand"], &sources(wins), 1);
            s["trials"] = json!(trials);
            s["decision"] = json!({});
            let (exit, report, _) = run(&s, &dir.0, &format!("wins{wins}-trials{trials}"), &["--no-cache"]);
            assert_eq!(exit, Some(code), "{wins} wins, {trials} trials: {report}");
            assert_eq!(release(&report, 1)["status"], status, "{wins} wins, {trials} trials");
            near(&release(&report, 1)["approve_p"], approve_p);
            let observed = &report["variants"][1]["evidence"]["observed"];
            assert_eq!((observed["comparable_pairs"].as_u64(), observed["sources"]["total"].as_u64()), (Some(10 * trials), Some(10)));
        }
    }
}

#[test]
fn a_second_candidate_halves_the_error_rate_each_candidate_may_use_end_to_end() {
    let dir = Dir::new("validation-family");
    let mut alone = spec(&["base", "cand"], &["cand other"; 12], 2);
    alone["decision"] = json!({});
    let (code, report, _) = run(&alone, &dir.0, "alone", &["--no-cache"]);
    assert_eq!((code, release(&report, 1)["status"].as_str()), (Some(0), Some("approved")), "{report}");
    near(&release(&report, 1)["approve_p"], 1.0 / 64.0);
    near(&release(&report, 1)["error_rate"], 0.025);

    let mut family = spec(&["base", "cand", "other"], &["cand other"; 12], 2);
    family["decision"] = json!({});
    let (code, report, _) = run(&family, &dir.0, "family", &["--no-cache"]);
    assert_eq!(code, Some(3), "{report}");
    for candidate in [1, 2] {
        assert_eq!(release(&report, candidate)["status"], "abstained", "{report}");
        near(&release(&report, candidate)["approve_p"], 1.0 / 64.0);
        near(&release(&report, candidate)["error_rate"], 0.0125);
    }
    assert_eq!(report["release"]["status"], "abstained");
}

#[test]
fn the_margin_rule_changes_its_answer_exactly_where_the_binomial_tail_crosses_the_error_rate() {
    let dir = Dir::new("validation-margin");
    let ties = |sources: usize, harmed: usize| -> Vec<&'static str> {
        (0..sources).map(|i| if i < harmed { "base" } else { "base cand" }).collect()
    };
    for (name, messages, code, status, approve_p) in [
        ("clean59", ties(59, 0), 0, "approved", 0.95_f64.powi(59)),
        ("clean58", ties(58, 0), 3, "abstained", 0.95_f64.powi(58)),
        ("harmed1of60", ties(60, 1), 3, "abstained", 0.95_f64.powi(60) + 60.0 * 0.05 * 0.95_f64.powi(59)),
    ] {
        let mut s = spec(&["base", "cand"], &messages, 1);
        s["decision"] = json!({"margin": 0.05});
        let (exit, report, _) = run(&s, &dir.0, name, &["--no-cache"]);
        assert_eq!((exit, release(&report, 1)["status"].as_str()), (Some(code), Some(status)), "{name}: {report}");
        near(&release(&report, 1)["approve_p"], approve_p);
    }
}
