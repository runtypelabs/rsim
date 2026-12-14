#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::json;
use std::path::Path;
use std::time::{Duration, Instant};

fn read_pids(path: &Path, deadline: Instant) -> Vec<i32> {
    loop {
        let pids: Vec<i32> = std::fs::read_to_string(path).unwrap_or_default().split_whitespace().filter_map(|s| s.parse().ok()).collect();
        if !pids.is_empty() {
            return pids;
        }
        assert!(Instant::now() < deadline, "the target never started ({})", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Runs a `cli_command` target whose `sh -c` script writes the pids to stop into `$PIDS`, sends SIGTERM to rsim
/// once they exist (plus `settle`), and checks rsim exits promptly and every pid is gone.
fn sigterm_stops(script: &str, settle: Duration) {
    let dir = std::env::temp_dir().join(format!("rsim-sigterm-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let pids_file = dir.join("pids");
    let script = format!(r#"printf "%s" "$RSIM_MESSAGES_FILE" > "${{PIDS%/*}}/history-path"; {script}"#);
    let spec = json!({
        "name": "sigterm-test",
        "trials": 1,
        "concurrency": 1,
        "llm": { "kind": "mock", "base_latency_ms": 0, "jitter_ms": 0 },
        "target": { "kind": "cli_command", "command": ["sh", "-c", script] },
        "world": { "schema_sql": "", "seed_sql": "", "tools": [] },
        "variants": [{ "id": "base", "name": "Base", "is_baseline": true, "model": "mock", "system_prompt": "Test" }],
        "scenarios": [{
            "id": "s1", "name": "S1", "persona": "User", "goal": "Wait",
            "opening_message": "x".repeat(4 * 1024 * 1024), "max_turns": 1, "assertions": []
        }]
    });
    let spec_path = dir.join("sim.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();

    let mut rsim = std::process::Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_PRICING_SOURCE", "none")
        .args(["run", spec_path.to_str().unwrap(), "--no-cache", "--out-dir", dir.join("out").to_str().unwrap(), "--json"])
        .env("TMPDIR", &dir)
        .env("PIDS", &pids_file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pids = read_pids(&pids_file, Instant::now() + Duration::from_secs(30));
    std::thread::sleep(settle);

    // SAFETY: sends SIGTERM to the rsim process this test spawned.
    unsafe { libc::kill(rsim.id().cast_signed(), libc::SIGTERM) };
    let sent = Instant::now();
    let status = loop {
        if let Some(status) = rsim.try_wait().unwrap() {
            break status;
        }
        assert!(sent.elapsed() < Duration::from_secs(5), "rsim ignored SIGTERM");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(sent.elapsed() < Duration::from_millis(1000), "rsim took {:?} to exit", sent.elapsed());
    assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(libc::SIGTERM));

    let gone = Instant::now() + Duration::from_secs(2);
    while pids.iter().any(|&p| alive(p)) && Instant::now() < gone {
        std::thread::sleep(Duration::from_millis(20));
    }
    for pid in pids {
        assert!(!alive(pid), "process {pid} started by the target survived SIGTERM");
    }
    let spill = std::fs::read_to_string(dir.join("history-path")).unwrap();
    assert_ne!(spill.trim(), "");
    assert!(!Path::new(spill.trim()).exists(), "interrupted target leaked its transcript");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn sigterm_stops_cli_command_targets_and_exits_promptly() {
    sigterm_stops(r#"sleep 60 & echo "$$ $!" > "$PIDS"; wait"#, Duration::ZERO);
}

#[test]
fn sigterm_stops_a_command_that_closed_its_output_and_kept_running() {
    sigterm_stops(r#"echo $$ > "$PIDS"; exec sleep 60 >/dev/null 2>&1 </dev/null"#, Duration::from_millis(300));
}
