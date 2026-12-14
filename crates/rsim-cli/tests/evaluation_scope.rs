#![expect(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const PRIVATE: &str = "private-order-7741";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rsim-scope-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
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

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn parsed(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)))
}

fn comparison(passing: &str, scenarios: usize, recorded: bool) -> Value {
    let variants = ["base", "cand"];
    let rules: Vec<Value> =
        variants.iter().map(|id| json!({"system_contains": format!("[{id}]"), "user_contains": id, "reply": "PASS"})).collect();
    let variants: Vec<Value> = variants
        .iter()
        .map(|id| json!({"id": id, "name": id, "is_baseline": *id == "base", "model": "mock", "system_prompt": format!("[{id}]")}))
        .collect();
    let scenarios: Vec<Value> = (0..scenarios)
        .map(|i| {
            let message = format!("{passing} {PRIVATE}");
            let mut scenario = json!({
                "id": format!("s{i:03}"), "name": format!("Scenario {i}"), "persona": "User", "goal": "Goal",
                "opening_message": message, "max_turns": 1,
                "assertions": [{"kind": "reply_contains", "substring": "PASS"}]
            });
            if recorded {
                scenario["trace_seed"] = json!({"id": format!("seed{i:03}"), "openingMessages": [{"role": "user", "content": message}]});
            }
            scenario
        })
        .collect();
    json!({
        "name": "scope", "trials": 1, "concurrency": 8, "wave_cache_warming": false, "decision": {},
        "llm": {"kind": "mock", "base_latency_ms": 0, "jitter_ms": 0, "rules": rules, "default_reply": "FAIL"},
        "world": {"tools": []},
        "variants": variants,
        "scenarios": scenarios
    })
}

fn run(spec: &Value, dir: &Dir, name: &str) -> (Option<i32>, Value) {
    let path = dir.path(&format!("{name}.json"));
    fs::write(&path, spec.to_string()).unwrap();
    let output = rsim(&["run", &path, "--out-dir", &dir.path(name), "--json", "--no-simpacks", "--no-cache"]);
    (output.status.code(), parsed(&output))
}

fn episodes(dir: &Dir, name: &str) -> Vec<Value> {
    let log = fs::read_to_string(dir.0.join(name).join("episodes.jsonl")).unwrap();
    log.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn rewrite_episodes(dir: &Dir, name: &str, change: impl Fn(&mut Value)) {
    let rows: Vec<String> = episodes(dir, name)
        .into_iter()
        .map(|mut row| {
            change(&mut row);
            row.to_string()
        })
        .collect();
    fs::write(dir.0.join(name).join("episodes.jsonl"), rows.join("\n")).unwrap();
}

fn diff(dir: &Dir, name: &str, extra: &[&str]) -> Output {
    let run_dir = dir.path(name);
    let mut args = vec!["diff", run_dir.as_str(), run_dir.as_str(), "--baseline-variant", "base", "--candidate-variant", "cand"];
    args.extend(extra);
    rsim(&args)
}

#[test]
fn an_end_to_end_run_is_labelled_and_can_still_be_approved() {
    let dir = Dir::new("full");
    let (code, report) = run(&comparison("cand", 24, false), &dir, "full");
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["scope"], json!({"end_to_end": 48, "recorded_state": 0, "unknown": 0}));
    let evidence = &report["variants"][1]["evidence"];
    assert_eq!(evidence["observed"]["scope_pairs"], json!({"end_to_end": 24, "recorded_state": 0, "unknown": 0}));
    assert_eq!((evidence["release"]["status"].as_str(), report["release"]["status"].as_str()), (Some("approved"), Some("approved")));
    for episode in episodes(&dir, "full") {
        assert_eq!(
            episode["provenance"],
            json!({"scope": "end_to_end", "fixed_prefix_turns": 0, "evaluated_turns": 1, "recorded_user_turns": 0, "recorded_tool_answers": 0})
        );
    }
    let saved = diff(&dir, "full", &["--json"]);
    assert_eq!((saved.status.code(), parsed(&saved)["release"]["status"].as_str()), (Some(0), Some("approved")));
}

#[test]
fn a_replay_win_is_a_conditional_comparison_and_never_a_release_approval() {
    let dir = Dir::new("replay");
    let spec = comparison("cand", 24, true);
    let (code, report) = run(&spec, &dir, "replay");
    assert_eq!(code, Some(3), "{report}");
    assert_eq!(report["scope"], json!({"end_to_end": 0, "recorded_state": 48, "unknown": 0}));
    let candidate = &report["variants"][1];
    let evidence = &candidate["evidence"];
    assert_eq!((candidate["wins"].as_u64(), candidate["losses"].as_u64()), (Some(24), Some(0)), "the comparison is kept");
    assert_eq!(evidence["observed"]["scope_pairs"], json!({"end_to_end": 0, "recorded_state": 24, "unknown": 0}));
    assert_eq!(evidence["outcome"], "insufficient_evidence");
    assert_eq!((evidence["release"]["supported"].as_bool(), evidence["release"]["status"].as_str()), (Some(false), Some("abstained")));
    let reason = evidence["release"]["reason"].as_str().unwrap();
    assert!(reason.contains("24 of 24 pairs started from a recorded state"), "{reason}");
    assert!(reason.contains("not whether it reaches that state"), "{reason}");
    assert_eq!((report["release"]["supported"].as_bool(), report["release"]["status"].as_str()), (Some(false), Some("abstained")));
    assert_eq!(report["next_step"]["action"], "CONFIRM_END_TO_END");
    assert!(report["next_step"]["rationale"].as_str().unwrap().contains("from recorded states only"), "{report}");

    let rows = episodes(&dir, "replay");
    let provenance = |variant: &str, scenario: &str| {
        rows.iter().find(|e| e["variant_id"] == variant && e["scenario_id"] == scenario).unwrap()["provenance"].clone()
    };
    let first = provenance("cand", "s000");
    assert_eq!(first["scope"], "recorded_state");
    assert_eq!((first["source"]["kind"].as_str(), first["source"]["id"].as_str()), (Some("trace_seed"), Some("seed000")));
    assert_eq!((first["fixed_prefix_turns"].as_u64(), first["evaluated_turns"].as_u64()), (Some(0), Some(1)));
    assert_eq!(first["recorded_user_turns"], 1);
    let digest = first["source"]["digest"].as_str().unwrap();
    assert!(digest.strip_prefix("sha256:").is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())), "{digest}");
    assert_eq!(provenance("base", "s000")["source"], first["source"], "both arms name the same recording");
    assert_ne!(provenance("cand", "s001")["source"]["digest"], first["source"]["digest"]);
    for row in &rows {
        assert!(!row["provenance"].to_string().contains(PRIVATE), "provenance repeats recorded content");
    }
    assert!(!report["scope"].to_string().contains(PRIVATE) && !evidence.to_string().contains(PRIVATE));

    let human = stdout(&rsim(&["run", &dir.path("replay.json"), "--out-dir", &dir.path("human"), "--no-simpacks", "--no-cache"]));
    assert!(human.contains("scope: 48 of 48 episodes started from a recorded state"), "{human}");
    assert!(human.contains("release decision: abstained"), "{human}");
    assert!(human.contains(&format!("advice: {}", report["next_step"]["rationale"].as_str().unwrap())), "{human}");
    assert!(!human.contains(PRIVATE), "{human}");
    let html = fs::read_to_string(dir.0.join("replay").join("report.html")).unwrap();
    assert!(html.contains("started from a recorded state") && !html.contains(">Approved<"), "page does not show the scope");

    let saved = diff(&dir, "replay", &["--json"]);
    let summary = parsed(&saved);
    assert_eq!(saved.status.code(), Some(3), "{summary}");
    assert_eq!(summary["evidence"]["observed"]["scope_pairs"]["recorded_state"], 24);
    assert_eq!(summary["release"]["status"], "abstained");
    let text = stdout(&diff(&dir, "replay", &[]));
    assert!(text.contains("24 from a recorded state"), "{text}");
}

#[test]
fn a_mixed_win_reports_the_actual_pair_counts() {
    let dir = Dir::new("mixed");
    let mut spec = comparison("cand", 24, true);
    spec["scenarios"][0].as_object_mut().unwrap().remove("trace_seed");
    let (code, report) = run(&spec, &dir, "mixed");
    assert_eq!(code, Some(3), "{report}");
    assert_eq!(report["release"]["status"], "abstained");
    assert_eq!(report["variants"][1]["evidence"]["observed"]["scope_pairs"], json!({"end_to_end": 1, "recorded_state": 23, "unknown": 0}));
    let advice = &report["next_step"];
    assert_eq!(advice["action"], "CONFIRM_END_TO_END");
    let rationale = advice["rationale"].as_str().unwrap();
    assert!(!rationale.contains("recorded states only") && rationale.contains("23 of 24 pairs"), "{rationale}");
}

#[test]
fn matching_the_recorded_reply_can_fail_the_scenario() {
    let dir = Dir::new("wrong");
    let mut spec = comparison("cand", 1, true);
    spec.as_object_mut().unwrap().remove("decision");
    spec["variants"].as_array_mut().unwrap().truncate(1);
    spec["llm"]["rules"] = json!([{"reply": "Refund approved."}]);
    spec["scenarios"][0]["trace_seed"]["recordedOutcome"] = json!({"finalOutput": "Refund approved."});
    spec["scenarios"][0]["assertions"] = json!([{"kind": "reply_contains", "substring": "denied"}]);
    let (code, report) = run(&spec, &dir, "wrong");
    assert_eq!(code, Some(1), "{report}");
    let row = &episodes(&dir, "wrong")[0];
    assert_eq!(row["provenance"]["scope"], "recorded_state");
    assert_eq!(row["replay_comparison"]["sameText"], true);
    assert_eq!(row["grade"]["passed"], false);
}

#[test]
fn cached_runs_keep_their_end_to_end_provenance() {
    let dir = Dir::new("cache");
    fs::write(dir.path("spec.json"), comparison("cand", 24, false).to_string()).unwrap();
    for hits in [0, 48] {
        let output = rsim(&["run", &dir.path("spec.json"), "--out-dir", &dir.path("cached"), "--no-html", "--no-simpacks", "--json"]);
        let report = parsed(&output);
        assert_eq!(output.status.code(), Some(0), "{report}");
        assert_eq!(report["cache_hits"], hits);
        assert_eq!(report["scope"]["end_to_end"], 48);
        assert!(episodes(&dir, "cached").iter().all(|e| e["provenance"]["scope"] == "end_to_end"));
    }
}

#[test]
fn rebuilding_a_saved_approval_without_scope_never_recommends_shipping() {
    let dir = Dir::new("historical");
    let (code, mut report) = run(&comparison("cand", 24, false), &dir, "historical");
    assert_eq!(code, Some(0));
    assert_eq!(report["release"]["status"], "approved");
    let original = fs::read_to_string(dir.path("historical/report.html")).unwrap();
    assert!(original.contains(">Approved<") && original.contains("Ship cand"));
    report.as_object_mut().unwrap().remove("scope");
    let path = dir.path("historical/report.json");
    fs::write(&path, report.to_string()).unwrap();
    let rebuilt = rsim(&["report", &dir.path("historical")]);
    assert!(rebuilt.status.success(), "{}", String::from_utf8_lossy(&rebuilt.stderr));
    let html = fs::read_to_string(dir.path("historical/report.html")).unwrap();
    for claim in [">Approved<", "Ship cand", "Worth shipping", ">Better<", "Release decision: approved"] {
        assert!(!html.contains(claim), "unscoped report rendered as {claim}");
    }
    assert!(html.contains("Saved decision (scope not recorded): approved"));
    assert_eq!(fs::read_to_string(path).unwrap(), report.to_string());
}

#[test]
fn a_replay_regression_still_fails() {
    let dir = Dir::new("regression");
    let (code, report) = run(&comparison("base", 24, true), &dir, "worse");
    let evidence = &report["variants"][1]["evidence"];
    assert_eq!(code, Some(1), "{report}");
    assert_eq!((evidence["outcome"].as_str(), evidence["release"]["status"].as_str()), (Some("regression"), Some("blocked")));
    assert_eq!(evidence["observed"]["scope_pairs"]["recorded_state"], 24);
    assert_eq!(report["release"]["status"], "blocked");
    assert_eq!(diff(&dir, "worse", &["--json"]).status.code(), Some(1));
}

#[test]
fn a_changed_upstream_call_is_answered_from_the_recording_and_stays_conditional() {
    let dir = Dir::new("upstream");
    let mut spec = comparison("cand", 1, true);
    spec.as_object_mut().unwrap().remove("decision");
    spec["world"]["tools"] =
        json!([{"name": "lookup_order", "description": "lookup", "mode": "recorded", "input_schema": {"type": "object"}}]);
    spec["llm"]["rules"] = json!([
        {"unless_tool_called": "lookup_order", "system_contains": "[cand]", "call_tool": "lookup_order", "call_args": {"order_id": "changed"}},
        {"unless_tool_called": "lookup_order", "call_tool": "lookup_order", "call_args": {"order_id": "recorded"}},
        {"reply": "PASS"}
    ]);
    spec["scenarios"][0]["trace_seed"]["recordedToolCalls"] =
        json!([{"callIndex": 0, "toolName": "lookup_order", "input": {"order_id": "recorded"}, "output": {"status": PRIVATE}}]);
    let (code, report) = run(&spec, &dir, "upstream");
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["scope"]["recorded_state"], 2);
    let rows = episodes(&dir, "upstream");
    let candidate = rows.iter().find(|e| e["variant_id"] == "cand").unwrap();
    assert_eq!(candidate["grade"]["passed"], true, "the recorded answer hides the changed request");
    assert_eq!(candidate["replay_coverage"]["differentArgs"], 1);
    assert_eq!(
        (candidate["provenance"]["scope"].as_str(), candidate["provenance"]["recorded_tool_answers"].as_u64()),
        (Some("recorded_state"), Some(1))
    );
    assert!(!candidate["provenance"].to_string().contains(PRIVATE));
    assert_eq!(report["release"]["status"], "not_requested");
}

fn two_turn_pack(dir: &Dir) -> Value {
    let spec = json!({
        "name": "fork", "trials": 1,
        "llm": {"kind": "mock", "base_latency_ms": 0, "jitter_ms": 0, "rules": [
            {"user_contains": "finish", "reply": "DONE"},
            {"system_contains": "[careful]", "user_contains": "start", "reply": "verified"},
            {"reply": "skipped"}
        ]},
        "world": {"schema_sql": "", "seed_sql": "", "tools": []},
        "variants": [{"id": "v", "name": "v", "model": "mock", "system_prompt": "[careful]"}],
        "scenarios": [{"id": "s", "name": "s", "persona": "p", "goal": "finish", "opening_message": format!("start {PRIVATE}"),
            "max_turns": 2, "follow_ups": ["finish"], "assertions": [{"kind": "reply_contains", "substring": "DONE"}]}]
    });
    fs::write(dir.0.join("spec.json"), spec.to_string()).unwrap();
    let output = rsim(&["run", &dir.path("spec.json"), "--out-dir", &dir.path("out"), "--no-cache", "--no-html", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&fs::read(dir.0.join("out/packs/v_s_t0.simpack.json")).unwrap()).unwrap()
}

#[test]
fn a_fork_from_a_state_the_new_version_would_not_reach_is_marked_conditional() {
    let dir = Dir::new("fork");
    let pack = two_turn_pack(&dir);
    assert_eq!(pack["episode"]["provenance"]["scope"], "end_to_end");
    let pack_path = dir.path("out/packs/v_s_t0.simpack.json");
    let fork = |turn: &str, extra: &[&str]| {
        let mut args = vec!["fork", pack_path.as_str(), "--turn", turn, "--system-prompt", "[reckless]"];
        args.extend(extra);
        rsim(&args)
    };

    let output = fork("1", &["--json"]);
    let result = parsed(&output);
    assert_eq!(output.status.code(), Some(0), "{result}");
    assert_eq!((result["scope"].as_str(), result["forked_passed"].as_bool()), (Some("recorded_state"), Some(true)));
    let episode = &result["forked_episode"];
    assert_eq!(episode["turns"][0]["assistant_reply"], "verified", "the fixed prefix is the recording, not this version's own turn");
    let provenance = &episode["provenance"];
    assert_eq!(provenance["scope"], "recorded_state");
    assert_eq!((provenance["fixed_prefix_turns"].as_u64(), provenance["evaluated_turns"].as_u64()), (Some(1), Some(1)));
    assert_eq!(provenance["source"]["kind"], "simpack");
    assert_eq!(provenance["source"]["id"], pack["episode"]["episode_id"]);
    assert!(provenance["source"]["digest"].as_str().unwrap().starts_with("sha256:"));
    assert!(!provenance.to_string().contains(PRIVATE));

    let human = stdout(&fork("1", &[]));
    assert!(human.contains("scope: recorded state │ 1 turn fixed from the recording, 1 evaluated"), "{human}");
    assert!(human.contains("not whether it reaches that state"), "{human}");

    let restart = parsed(&fork("0", &["--json"]));
    assert_eq!(restart["forked_episode"]["turns"][0]["assistant_reply"], "skipped", "on its own this version never reaches that state");
    assert_eq!(restart["scope"], "end_to_end");
    assert_eq!(restart["forked_episode"]["provenance"]["fixed_prefix_turns"], 0);
    assert!(restart["forked_episode"]["provenance"].get("source").is_none());

    let mut legacy = pack;
    legacy["episode"].as_object_mut().unwrap().remove("provenance");
    fs::write(&pack_path, legacy.to_string()).unwrap();
    let legacy_fork = parsed(&fork("1", &["--json"]));
    let child = &legacy_fork["forked_episode"]["provenance"];
    assert_eq!(child["scope"], "recorded_state");
    assert_eq!(child["fixed_prefix_turns"], 1);
    assert_eq!(child["source"]["digest"], provenance["source"]["digest"]);
    assert_eq!(child["source"]["parent_scope"], "unknown");
    assert_eq!(provenance["source"]["parent_scope"], "end_to_end");
}

#[test]
fn saved_episodes_without_provenance_are_unknown_and_cannot_approve() {
    let dir = Dir::new("legacy");
    let (code, _) = run(&comparison("cand", 24, false), &dir, "legacy");
    assert_eq!(code, Some(0));
    rewrite_episodes(&dir, "legacy", |row| {
        if row["scenario_id"] == "s000" && row["variant_id"] == "cand" {
            row.as_object_mut().unwrap().remove("provenance");
        }
    });
    let mixed = parsed(&diff(&dir, "legacy", &["--json"]));
    assert_eq!(mixed["evidence"]["observed"]["scope_pairs"], json!({"end_to_end": 23, "recorded_state": 0, "unknown": 1}));
    assert!(mixed["release"]["reason"].as_str().unwrap().contains("1 of 24 pairs had no recorded scope"));

    rewrite_episodes(&dir, "legacy", |row| {
        row.as_object_mut().unwrap().remove("provenance");
    });
    let saved = diff(&dir, "legacy", &["--json"]);
    let summary = parsed(&saved);
    assert_eq!(saved.status.code(), Some(3), "{summary}");
    assert_eq!(summary["evidence"]["observed"]["scope_pairs"], json!({"end_to_end": 0, "recorded_state": 0, "unknown": 24}));
    assert_eq!((summary["wins"].as_u64(), summary["release"]["status"].as_str()), (Some(24), Some("abstained")));
    assert_eq!(summary["release"]["supported"], false);
    assert!(summary["release"]["reason"].as_str().unwrap().contains("24 of 24 pairs had no recorded scope"), "{summary}");
    let text = stdout(&diff(&dir, "legacy", &[]));
    assert!(text.contains("24 of unknown scope"), "{text}");

    rewrite_episodes(&dir, "legacy", |row| {
        row["trace_seed_id"] = json!("seed");
    });
    let seeded = parsed(&diff(&dir, "legacy", &["--json"]));
    assert_eq!(seeded["evidence"]["observed"]["scope_pairs"], json!({"end_to_end": 0, "recorded_state": 24, "unknown": 0}));
}

fn step_replay(dir: &Dir, seeds: usize, reply: &str, extra: &[&str]) -> Output {
    let spec = json!({
        "name": "refund steps",
        "llm": {"kind": "mock", "base_latency_ms": 0, "jitter_ms": 0, "rules": [{"reply": reply}]},
        "world": {"tools": []}, "variants": [], "scenarios": []
    });
    let seeds: Vec<Value> = (0..seeds)
        .map(|i| {
            json!({"id": format!("refund{i:03}"), "recordedModelCalls": [{
                "protocol": "openai_chat",
                "request": {"model": "recorded", "messages": [{"role": "user", "content": format!("Refund {PRIVATE} #{i}?")}]},
                "response": {"choices": [{"message": {"role": "assistant", "content": "Refund approved."}, "finish_reason": "stop"}]}
            }]})
        })
        .collect();
    fs::write(dir.0.join("steps.json"), spec.to_string()).unwrap();
    fs::write(dir.0.join("seeds.json"), Value::from(seeds).to_string()).unwrap();
    let (spec, seeds) = (dir.path("steps.json"), dir.path("seeds.json"));
    let mut args = vec!["step-replay", spec.as_str(), "--seeds", seeds.as_str(), "--model", "candidate"];
    args.extend(extra);
    rsim(&args)
}

#[test]
fn the_same_action_as_the_recording_is_agreement_not_a_correct_outcome() {
    let dir = Dir::new("steps");
    let agreed = step_replay(&dir, 1, "Refund approved.", &["--json"]);
    let report = parsed(&agreed);
    assert_eq!(agreed.status.code(), Some(0), "{report}");
    assert_eq!((report["actions_matched"].as_u64(), report["calls_compared"].as_u64()), (Some(1), Some(1)));
    assert_eq!(report["scope"], "step_agreement");
    let source = &report["sources"][0];
    assert_eq!((source["kind"].as_str(), source["id"].as_str()), (Some("trace_seed"), Some("refund000")));
    assert!(source["digest"].as_str().unwrap().starts_with("sha256:"));
    assert!(!report["sources"].to_string().contains(PRIVATE));

    let checked = step_replay(&dir, 1, "Refund approved.", &["--json", "--validator", r#"{"kind":"reply_contains","substring":"denied"}"#]);
    let report = parsed(&checked);
    assert_eq!(checked.status.code(), Some(1), "the agreed action fails the outcome check: {report}");
    assert_eq!((report["actions_matched"].as_u64(), report["validator_passed"].as_u64()), (Some(1), Some(0)));
    assert_eq!(report["scope"], "step_agreement");

    let human = stdout(&step_replay(&dir, 1, "Refund approved.", &[]));
    assert!(human.contains("scope: step agreement │ each next action was regenerated from a recorded history"), "{human}");
    assert!(human.contains("agreement with the recording is not correctness"), "{human}");
    assert!(!human.contains(PRIVATE), "{human}");
}

#[test]
fn step_agreement_within_the_margin_matches_without_approving_a_release() {
    let dir = Dir::new("margin");
    let output = step_replay(&dir, 60, "Refund approved.", &["--json", "--margin", "0.05"]);
    let report = parsed(&output);
    let evidence = &report["evidence"];
    assert_eq!(output.status.code(), Some(0), "{report}");
    assert_eq!(evidence["outcome"], "decision_met");
    assert_eq!((evidence["release"]["supported"].as_bool(), evidence["release"]["status"].as_str()), (Some(false), Some("abstained")));
    assert!(evidence["release"]["reason"].as_str().unwrap().contains("Step agreement cannot approve a release"), "{evidence}");
    let human = stdout(&step_replay(&dir, 60, "Refund approved.", &["--margin", "0.05"]));
    assert!(human.contains("comparison only") && human.contains("release: abstained"), "{human}");

    let drifted = step_replay(&dir, 60, "Refund denied.", &["--json", "--margin", "0.05"]);
    assert_eq!(drifted.status.code(), Some(1), "{}", parsed(&drifted));
}
