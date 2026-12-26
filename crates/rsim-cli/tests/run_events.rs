use crate::release_policy::{Dir, rsim, spec};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Output, Stdio};

const MESSAGES: [&str; 6] = ["base cand", "cand 1", "cand 2", "cand 3", "cand 4", "cand 5"];

fn run(spec: &Value, dir: &Path, extra: &[&str]) -> Output {
    let path = dir.join("spec.json");
    fs::write(&path, spec.to_string()).expect("write the spec");
    let out = dir.join("out");
    let mut args = vec!["run", path.to_str().expect("utf-8 path"), "--out-dir", out.to_str().expect("utf-8 path"), "--no-simpacks"];
    args.extend(extra);
    rsim(&args)
}

fn lines(output: &Output) -> Vec<Value> {
    let text = std::str::from_utf8(&output.stdout).expect("utf-8 stdout");
    text.lines().map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"))).collect()
}

fn of<'a>(events: &'a [Value], name: &str) -> Vec<&'a Value> {
    events.iter().filter(|event| event["event"] == name).collect()
}

#[test]
fn events_follow_the_run_and_agree_with_the_saved_report() {
    let dir = Dir::new("events");
    let output = run(&spec(&["base", "cand"], &MESSAGES, 1), &dir.0, &["--events", "--trials", "2"]);
    let events = lines(&output);
    assert_eq!(
        events[0],
        json!({"event": "run_started", "format": "rsim.run-events/v1", "spec_name": "release",
            "planned_episodes": 24, "variants": 2, "scenarios": 6, "trials": 2})
    );
    let episodes = of(&events, "episode_completed");
    assert_eq!(events.len(), 26);
    assert_eq!(episodes.iter().map(|e| e["completed_episodes"].as_u64()).collect::<Vec<_>>(), (1..=24).map(Some).collect::<Vec<_>>());
    assert!(episodes.iter().all(|e| e["planned_episodes"] == 24));

    let saved = fs::read_to_string(dir.0.join("out/episodes.jsonl")).expect("saved episodes");
    let mut expected: Vec<Value> = saved
        .lines()
        .map(|line| {
            let row: Value = serde_json::from_str(line).expect("episode JSON");
            let outcome = if row["grade"]["passed"] == true { "passed" } else { "failed" };
            json!([row["episode_id"], row["variant_id"], row["scenario_id"], row["trial"], outcome, row["cost_usd"]])
        })
        .collect();
    let mut seen: Vec<Value> = episodes
        .iter()
        .map(|e| json!([e["episode_id"], e["variant_id"], e["scenario_id"], e["trial"], e["outcome"], e["cost_usd"]]))
        .collect();
    expected.sort_by_key(Value::to_string);
    seen.sort_by_key(Value::to_string);
    assert_eq!(seen, expected);
    assert!(seen.iter().any(|e| e[4] == "failed") && seen.iter().any(|e| e[4] == "passed"));

    let report_path = dir.0.join("out/report.json");
    let report: Value = serde_json::from_slice(&fs::read(&report_path).expect("saved report")).expect("report JSON");
    assert_eq!(
        events[25],
        json!({"event": "run_completed", "run_id": report["run_id"], "exit_code": output.status.code(),
            "release_status": report["release"]["status"], "next_action": report["next_step"]["action"],
            "completed_episodes": 24, "planned_episodes": 24, "total_cost_usd": report["total_cost_usd"],
            "report": report_path.to_str()})
    );
}

#[test]
fn events_do_not_change_the_saved_run() {
    let spec = spec(&["base", "cand"], &MESSAGES, 1);
    let saved = |extra: &[&str]| {
        let dir = Dir::new("events-same");
        let output = run(&spec, &dir.0, extra);
        let text = fs::read_to_string(dir.0.join("out/episodes.jsonl")).expect("saved episodes");
        let mut rows: Vec<Value> = text.lines().map(|line| serde_json::from_str(line).expect("episode JSON")).collect();
        for row in &mut rows {
            let row = row.as_object_mut().expect("episode object");
            row.retain(|key, _| matches!(key.as_str(), "variant_id" | "scenario_id" | "trial" | "grade" | "final_messages" | "tool_calls"));
            row["grade"].as_object_mut().expect("episode grade").remove("grade_us");
        }
        rows.sort_by_key(Value::to_string);
        let report: Value = serde_json::from_slice(&fs::read(dir.0.join("out/report.json")).expect("saved report")).expect("report JSON");
        (
            output.status.code(),
            rows,
            report["release"].clone(),
            report["next_step"].clone(),
            report["scenario_results"].as_array().map(Vec::len),
        )
    };
    assert_eq!(saved(&["--events"]), saved(&["--quiet"]));
}

#[test]
fn the_planned_count_respects_filters_and_caps() {
    for (extra, planned) in [(["--max-scenarios", "2"], 4), (["--scenario", "s001"], 2), (["--variant", "cand"], 6)] {
        let dir = Dir::new("events-planned");
        let events = lines(&run(&spec(&["base", "cand"], &MESSAGES, 1), &dir.0, &[&["--events"][..], &extra[..]].concat()));
        assert_eq!(events[0]["planned_episodes"], planned, "{extra:?}");
        assert_eq!(events[events.len() - 1]["planned_episodes"], planned, "{extra:?}");
    }
}

#[test]
fn a_stopped_budget_and_a_dropped_variant_are_reported() {
    let dir = Dir::new("events-budget");
    let mut limited = spec(&["base", "cand"], &MESSAGES, 1);
    limited["concurrency"] = json!(1);
    let output = run(&limited, &dir.0, &["--events", "--budget", "0.004"]);
    let events = lines(&output);
    let stopped = of(&events, "budget_exhausted");
    assert_eq!((stopped.len(), &stopped[0]["budget_usd"]), (1, &json!(0.004)));
    let last = &events[events.len() - 1];
    assert!(last["completed_episodes"].as_u64() < last["planned_episodes"].as_u64());
    assert_eq!(of(&events, "episode_completed").len() as u64, last["completed_episodes"]);

    let dir = Dir::new("events-pruned");
    let messages: Vec<String> = (0..12).map(|i| format!("cand {i}")).collect();
    let mut worse = spec(&["cand", "base"], &messages.iter().map(String::as_str).collect::<Vec<_>>(), 1);
    worse["concurrency"] = json!(1);
    let events = lines(&run(&worse, &dir.0, &["--events", "--strategy", "early-stop", "--trials", "6"]));
    let pruned = of(&events, "variant_pruned");
    assert_eq!((pruned.len(), &pruned[0]["variant_id"]), (1, &json!("base")));
    assert!(pruned[0]["reason"].as_str().is_some_and(|reason| !reason.is_empty()));
}

#[test]
fn an_agent_that_cannot_be_reached_is_an_error_outcome() {
    let dir = Dir::new("events-error");
    let mut spec = spec(&["base", "cand"], &MESSAGES[..1], 1);
    spec["target"] = json!({"kind": "cli_command", "command": ["rsim-test-no-such-command"]});
    let output = run(&spec, &dir.0, &["--events"]);
    let events = lines(&output);
    let episodes = of(&events, "episode_completed");
    assert_eq!(episodes.len(), 2);
    assert!(episodes.iter().all(|e| e["outcome"] == "error"));
    assert_eq!((output.status.code(), &events[events.len() - 1]["exit_code"]), (Some(2), &json!(2)));
}

#[test]
fn a_run_that_cannot_start_prints_no_events() {
    for (trials, reason) in [("0", "trials must be at least 1"), ("18446744073709551615", "too many episodes")] {
        let dir = Dir::new("events-invalid");
        let output = run(&spec(&["base", "cand"], &MESSAGES, 1), &dir.0, &["--events", "--trials", trials]);
        assert_eq!((output.status.code(), output.stdout.len()), (Some(2), 0), "{trials}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason), "{trials}");
    }
}

#[test]
fn events_cannot_be_combined_with_another_stdout_format() {
    for other in ["--json", "--plan"] {
        let dir = Dir::new("events-conflict");
        let output = run(&spec(&["base", "cand"], &MESSAGES, 1), &dir.0, &["--events", other]);
        assert_eq!((output.status.code(), output.stdout.len()), (Some(2), 0), "{other}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"), "{other}");
    }
}

#[test]
fn events_arrive_during_the_run_and_a_closed_reader_does_not_stop_it() {
    let dir = Dir::new("events-live");
    let mut slow = spec(&["base", "cand"], &MESSAGES, 1);
    slow["concurrency"] = json!(1);
    slow["llm"]["base_latency_ms"] = json!(100);
    let path = dir.0.join("spec.json");
    fs::write(&path, slow.to_string()).expect("write the spec");
    let out = dir.0.join("out");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_OFFLINE", "1")
        .args(["run", path.to_str().expect("utf-8 path"), "--events", "--no-simpacks", "--out-dir", out.to_str().expect("utf-8 path")])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start rsim");
    let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut line = String::new();
    for expected in ["run_started", "episode_completed"] {
        line.clear();
        reader.read_line(&mut line).expect("read an event");
        let event: Value = serde_json::from_str(&line).expect("event JSON");
        assert_eq!(event["event"], expected);
    }
    assert!(!out.join("report.json").exists(), "the first episode arrived only after the run ended");
    drop(reader);
    assert_ne!(child.wait().expect("wait for rsim").code(), Some(2));
    let report: Value = serde_json::from_slice(&fs::read(out.join("report.json")).expect("saved report")).expect("report JSON");
    assert_eq!(report["completed_episodes"], 12);
}
