//! The `rsim` integration tests, compiled as one binary.
//!
//! Cargo builds and links every file directly under `tests/` as its own crate. Listing
//! them here as modules links `rsim-core` once, not once per file, which is most of the
//! time a test rebuild takes. `autotests = false` in `Cargo.toml` turns the per-file
//! discovery off, so a new test file runs only when it is added to this list. The test
//! at the bottom fails when one is missing.

mod engine_deepening;
mod episode_continuation;
mod evaluation_scope;
mod evidence_budget;
mod execution_plan;
mod file_limit;
mod guards_input;
mod import_draft;
mod missing_results;
mod paired_report;
mod regrade;
mod release_policy;
mod replay_cli;
mod replay_reporting;
mod report_stamp;
mod run_events;
mod scheduler_regressions;
mod sigterm;
mod statistical_validation;
mod step_replay_drift;
mod unix_primitives;
mod validators_and_diagnose;
mod warm_release;

#[test]
fn every_test_file_is_listed_as_a_module() {
    let listed = include_str!("it.rs");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("read the tests directory") {
        let path = entry.expect("read a tests directory entry").path();
        let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default().to_string();
        if path.extension().is_some_and(|ext| ext == "rs") && stem != "it" && !listed.contains(&format!("mod {stem};")) {
            missing.push(stem);
        }
    }
    assert!(missing.is_empty(), "add `mod <name>;` to tests/it.rs for: {missing:?}");
}
