#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use rsim_core::spec::{LlmSpec, RunSpec};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn import(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rsim")).env("RSIM_OFFLINE", "1").current_dir(dir).arg("import").args(args).output().unwrap()
}

#[test]
fn imported_draft_is_explicitly_mock_and_does_not_grade_against_production() {
    let dir = std::env::temp_dir().join(format!("rsim-import-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("trace.json"), include_str!("fixtures/import-runtype.json")).unwrap();
    let plain = import(&dir, &["trace.json", "--spec-out", "draft.toml"]);
    assert!(plain.status.success(), "{}", String::from_utf8_lossy(&plain.stderr));
    let mut spec = RunSpec::load(&dir.join("draft.toml")).unwrap();
    spec.materialize_trace_seeds(Some(&dir)).unwrap();
    let json = import(&dir, &["trace.json", "--spec-out", "draft.json", "--json"]);
    let summary: Value = serde_json::from_slice(&json.stdout).unwrap();
    fs::remove_dir_all(dir).unwrap();
    let stdout = String::from_utf8_lossy(&plain.stdout);
    assert!(stdout.contains("mock") && stdout.contains("ungraded"), "{stdout}");
    assert!(matches!(spec.llm, LlmSpec::Mock { .. }));
    assert!(!spec.grade_trace_seeds);
    assert_eq!(spec.scenarios.len(), 1);
    assert!(spec.scenarios[0].assertions.is_empty());
    assert_eq!(summary["draft"]["llm"], "mock");
    assert_eq!(summary["draft"]["grade_trace_seeds"], false);
}

#[test]
fn import_points_transcripts_and_seed_files_to_the_right_commands() {
    let dir = std::env::temp_dir().join(format!("rsim-import-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("messages.json"), r#"{"messages":[{"role":"user","content":"Hello"}]}"#).unwrap();
    fs::write(dir.join("provided.jsonl"), "{\"id\":\"a\"}\n{\"id\":\"b\"}\n").unwrap();
    let help = import(&dir, &["--help"]);
    let messages = import(&dir, &["messages.json"]);
    let seeds = import(&dir, &["provided.jsonl"]);
    assert!(!dir.join("seeds.jsonl").exists());
    fs::remove_dir_all(dir).unwrap();
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("resourceSpans") && stdout.contains("root.entry"), "{stdout}");
    assert_eq!(messages.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&messages.stderr).contains("rsim proxy"));
    assert_eq!(seeds.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&seeds.stderr).contains("--seeds"));
}
