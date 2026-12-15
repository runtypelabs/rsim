#![cfg(unix)]

use std::fs;
use std::process::Command;

#[test]
fn a_run_raises_a_low_open_file_limit_for_its_agents() {
    let dir = std::env::temp_dir().join(format!("rsim-file-limit-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let spec = serde_json::json!({
        "name": "limit", "trials": 1,
        "llm": {"kind": "mock", "base_latency_ms": 0, "jitter_ms": 0},
        "target": {"kind": "cli_command", "command": ["sh", "-c", "ulimit -n"]},
        "world": {"tools": []},
        "variants": [{"id": "a", "name": "A", "system_prompt": "Hi", "is_baseline": true}],
        "scenarios": [{"id": "s", "name": "S", "persona": "U", "goal": "G", "opening_message": "go", "max_turns": 1,
                       "assertions": [{"kind": "max_turns", "max": 1}]}]
    });
    fs::write(dir.join("spec.json"), spec.to_string()).unwrap();
    let run = Command::new("sh")
        .current_dir(&dir)
        .env("RSIM_OFFLINE", "1")
        .args(["-c", "ulimit -S -n 200 && exec \"$0\" run spec.json --out-dir out --json --no-html", env!("CARGO_BIN_EXE_rsim")])
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    let episode: serde_json::Value = serde_json::from_str(&fs::read_to_string(dir.join("out/episodes.jsonl")).unwrap()).unwrap();
    let limit = episode["turns"][0]["assistant_reply"].as_str().unwrap().trim();
    assert!(limit == "unlimited" || limit.parse::<u64>().unwrap() > 200, "{limit}");
    fs::remove_dir_all(dir).unwrap();
}
