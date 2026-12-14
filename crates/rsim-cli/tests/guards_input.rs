#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("rsim-guards-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("guards.json"), include_str!("../../../examples/refund_guards.json")).unwrap();
        Self(dir)
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsim"));
        cmd.current_dir(&self.0).env("RSIM_OFFLINE", "1");
        cmd
    }

    fn episode(&self) -> String {
        let spec = json!({
            "name":"guards", "trials":1, "concurrency":1,
            "llm":{"kind":"mock","base_latency_ms":0,"jitter_ms":0},
            "world":{"tools":[]},
            "variants":[{"id":"control","name":"Control","system_prompt":"Hi","is_baseline":true}],
            "scenarios":[{"id":"s1","name":"S","persona":"U","goal":"G","opening_message":"go",
                          "max_turns":1,"assertions":[{"kind":"max_turns","max":1}]}]
        });
        fs::write(self.0.join("spec.json"), spec.to_string()).unwrap();
        let out = self.cli().args(["run", "spec.json", "--out-dir", "out", "--no-cache", "--no-html"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let episode = fs::read_to_string(self.0.join("out/episodes.jsonl")).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&episode).unwrap()["tool_calls"], json!([]));
        episode.trim().to_owned()
    }

    fn verify(&self, traces: Option<&str>, json: bool, code: i32) -> Output {
        let mut cmd = self.cli();
        cmd.args(["guards", "guards.json"]);
        if let Some(data) = traces {
            fs::write(self.0.join("input.jsonl"), data).unwrap();
            cmd.args(["--traces", "input.jsonl"]);
        }
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{}", String::from_utf8_lossy(&out.stderr));
        out
    }

    fn reject(&self, traces: &str, diagnostic: &str) {
        for json in [true, false] {
            let out = self.verify(Some(traces), json, 2);
            assert_eq!(out.stdout, Vec::<u8>::new());
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(error.contains("input.jsonl") && error.contains(diagnostic), "{error}");
            assert!(!error.contains("private-value"));
        }
    }
}

#[test]
fn malformed_trace_is_an_input_error() {
    Fixture::new().reject("{private-value", "line 1");
}

#[test]
fn bad_episode_after_valid_input_reports_physical_line_without_echoing_data() {
    let f = Fixture::new();
    f.reject(&format!("{}\n\n  \n\"private-value\"", f.episode()), "line 4");
}

#[test]
fn explicit_traces_require_at_least_one_episode() {
    let f = Fixture::new();
    for data in ["", "  \n\t\r\n"] {
        f.reject(data, "episode");
    }
}

#[test]
fn blank_lines_are_ignored_but_zero_tool_episodes_are_checked() {
    let f = Fixture::new();
    let episode = f.episode();
    let traces = format!("\n{episode}\n \n{episode}\n\n");
    f.verify(Some(&traces), false, 0);
    let out = f.verify(Some(&traces), true, 0);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let checks = report["traceChecks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert!(checks.iter().all(|check| check["caught"] == false));
}

#[test]
fn static_checks_still_distinguish_safe_and_unsafe_guards() {
    let f = Fixture::new();
    f.verify(None, false, 0);
    let out = f.verify(None, true, 0);
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["traceChecks"], json!([]));
    let path = f.0.join("guards.json");
    let mut rules: Vec<Value> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    rules.push(rules[0].clone());
    fs::write(path, serde_json::to_vec(&rules).unwrap()).unwrap();
    f.verify(None, false, 1);
    let out = f.verify(None, true, 1);
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["valid"], false);
}
