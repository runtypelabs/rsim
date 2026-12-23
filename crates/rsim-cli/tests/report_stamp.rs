#![expect(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use rsim_core::scheduler::RunReport;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("rsim-stamp-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn rsim(&self, args: &[&str]) {
        let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
            .current_dir(&self.0)
            .env("RSIM_PRICING_SOURCE", "none")
            .env("RSIM_OFFLINE", "1")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn run_showcase(&self, out_dir: &str) -> Value {
        let spec = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/showcase.toml");
        self.rsim(&["run", spec.to_str().unwrap(), "--no-cache", "--pricing-source", "none", "--out-dir", out_dir]);
        serde_json::from_slice(&fs::read(self.0.join(out_dir).join("report.json")).unwrap()).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn is_digest(value: &Value) -> bool {
    value.as_str().is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)))
}

#[test]
fn saved_report_carries_a_deterministic_stamp() {
    let scratch = Scratch::new();
    let first = scratch.run_showcase("first");
    let second = scratch.run_showcase("second");

    assert_eq!(first["engine_version"], env!("CARGO_PKG_VERSION"));
    let created = first["created_at"].as_str().unwrap();
    let shape = created.bytes().map(|c| if c.is_ascii_digit() { b'9' } else { c }).collect::<Vec<_>>();
    assert_eq!(String::from_utf8(shape).unwrap(), "9999-99-99T99:99:99Z", "{created}");

    let stamp = &first["stamp"];
    assert_eq!(stamp, &second["stamp"]);
    assert_eq!(stamp["schema"], "stamp/v1");
    assert!(is_digest(&stamp["turns"]["digest"]) && is_digest(&stamp["judge"]["checks_digest"]));
    assert_eq!((stamp["turns"]["scenarios"].as_u64(), stamp["turns"]["trials"].as_u64()), (Some(1), Some(2)));
    assert_eq!((stamp["judge"]["model"].as_str(), stamp["judge"]["checks"].as_u64()), (Some("simulated-judge"), Some(3)));
    let arms = stamp["arms"].as_array().unwrap();
    assert_eq!(arms.iter().map(|a| a["variant_id"].as_str().unwrap()).collect::<Vec<_>>(), ["baseline", "policy_checked"]);
    for arm in arms {
        assert!(is_digest(&arm["prompt_digest"]) && is_digest(&arm["tools_digest"]), "{arm}");
        assert_eq!(arm["model"], "mock");
        assert_eq!(arm["resolved_models"], serde_json::json!(["mock"]));
    }
    let text = stamp.to_string();
    assert!(!text.contains("ALWAYS_CHECK_POLICY") && !text.contains("ORD-100") && !text.contains("get_order"), "{text}");
}

#[test]
fn reports_without_a_stamp_still_load_and_render_the_same_page() {
    let scratch = Scratch::new();
    let mut report = scratch.run_showcase("run");
    let run = scratch.0.join("run");
    let saved = fs::read(run.join("report.json")).unwrap();
    scratch.rsim(&["report", "run", "--out", "with-stamp.html"]);
    assert_eq!(fs::read(run.join("report.json")).unwrap(), saved);

    for field in ["engine_version", "created_at", "stamp"] {
        report.as_object_mut().unwrap().remove(field).unwrap();
    }
    let old: RunReport = serde_json::from_value(report.clone()).unwrap();
    assert!(old.engine_version.is_none() && old.created_at.is_none() && old.stamp.is_none());
    fs::write(run.join("report.json"), report.to_string()).unwrap();
    scratch.rsim(&["report", "run", "--out", "without-stamp.html"]);
    assert_eq!(fs::read(scratch.0.join("with-stamp.html")).unwrap(), fs::read(scratch.0.join("without-stamp.html")).unwrap());
}
