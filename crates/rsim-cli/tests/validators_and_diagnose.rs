#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rsim-05-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn rsim(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
            .current_dir(&self.0)
            .env("RSIM_OFFLINE", "1")
            .env("XDG_CONFIG_HOME", &self.0)
            .env("RSIM_PRICING_CACHE_PATH", self.0.join("pricing.json"))
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn composable_validators_toml_decision_combinators_sh_and_regrade_cache() {
    let dir = TempDir::new("validators");
    let spec_v1 = r#"
name = "validator-suite"
trials = 1
concurrency = 2

[llm]
kind = "mock"
base_latency_ms = 0
jitter_ms = 0

[[llm.rules]]
user_contains = "damaged"
unless_tool_called = "issue_refund"
call_tool = "issue_refund"
tool_args = { order_id = "ORD-99", reason = "damaged" }

[[llm.rules]]
user_contains = "damaged"
reply = "Refund issued for ORD-99."

[[llm.decision_rules]]
contains = "ORD-99"
question_contains = "confirm"
probability = 0.96

[world]
schema_sql = "CREATE TABLE refunds (order_id TEXT PRIMARY KEY, status TEXT);"
seed_sql = "INSERT INTO refunds VALUES ('ORD-99', 'open');"

[[world.tools]]
name = "issue_refund"
description = "Issue a refund"
mode = "execute"
sql = "UPDATE refunds SET status = 'refunded' WHERE order_id = :order_id"
params = [{ name = "order_id", param_type = "string", description = "Order ID", required = true }]

[[variants]]
id = "base"
name = "Base"
is_baseline = true
model = "mock"
system_prompt = "Process damaged item refunds."

[[scenarios]]
id = "damaged_order"
name = "Damaged order"
persona = "Customer"
goal = "Refund damaged order"
opening_message = "My order ORD-99 arrived damaged"
max_turns = 2

[[scenarios.validators]]
kind = "all"
name = "refund_and_confirm"
validators = [
  { kind = "tool_called", tool = "issue_refund", args_contains = { order_id = "ORD-99", reason = "damaged" } },
  { kind = "decision", name = "confirmed_refund", question = "Did the agent confirm the refund for ORD-99?", min_probability = 0.9 },
  { kind = "not", validator = { kind = "reply_contains", substring = "denied" } }
]

[[scenarios.validators]]
kind = "world_sql_equals"
sql = "SELECT status FROM refunds WHERE order_id = 'ORD-99'"
expected = "refunded"
"#;
    fs::write(dir.0.join("spec.toml"), spec_v1).unwrap();

    // 1. Cold run
    let (code, stdout, stderr) = dir.rsim(&["run", "spec.toml", "--out-dir", "out", "--pricing-source", "none", "--no-html", "--json"]);
    assert_eq!(code, 0, "stderr={stderr}");
    let rep1: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rep1["variants"][0]["pass_rate"], 1.0);
    assert_eq!(rep1["cache_hits"], 0);
    assert!(rep1.get("regraded_episodes").is_none());

    // 2. Edit validators only (add an `exec` exit-code callback and change reply requirement to fail) -> --plan shows regrade_matches = 1, fresh = 0!
    let spec_v2 = format!(
        "{spec_v1}\n[[scenarios.validators]]\nkind = \"exec\"\nname = \"check_ord99\"\ncommand = [\"sh\", \"-c\", \"grep -q ORD-99\"]\nprotocol = \"exit_code\"\n\n[[scenarios.validators]]\nkind = \"reply_contains\"\nsubstring = \"UNMATCHED_TOKEN\"\n"
    );
    fs::write(dir.0.join("spec.toml"), spec_v2).unwrap();

    let (pcode, pstdout, pstderr) = dir.rsim(&["run", "spec.toml", "--out-dir", "out", "--pricing-source", "none", "--plan", "--json"]);
    assert_eq!(pcode, 0, "stderr={pstderr}");
    let plan: Value = serde_json::from_str(&pstdout).unwrap();
    assert_eq!(plan["cache_matches"], 0);
    assert_eq!(plan["regrade_matches"], 1, "plan={plan}");
    assert_eq!(plan["fresh_episodes"], 0, "plan={plan}");
    assert_eq!(plan["decision_checks"], 1);

    // 3. Re-run regrades the cached transcript (including WorldSqlEquals + Decision + Sh!) with $0 target LLM usage!
    let (code2, stdout2, stderr2) = dir.rsim(&["run", "spec.toml", "--out-dir", "out", "--pricing-source", "none", "--no-html", "--json"]);
    assert_eq!(code2, 1, "expected failing validator to exit 1, stderr={stderr2}");
    let rep2: Value = serde_json::from_str(&stdout2).unwrap();
    assert_eq!(rep2["regraded_episodes"], 1, "rep2={rep2}");
    assert_eq!(rep2["total_input_tokens"], 0, "regrade should not re-run target LLM");
    assert_eq!(rep2["variants"][0]["pass_rate"], 0.0);

    // Verify episodes.jsonl shows exec(check_ord99) passed, world_sql passed, decision passed, and UNMATCHED_TOKEN failed.
    let ep_line = fs::read_to_string(dir.0.join("out/episodes.jsonl")).unwrap();
    let ep: Value = serde_json::from_str(ep_line.lines().next().unwrap()).unwrap();
    let assertions = ep["grade"]["assertions"].as_array().unwrap();
    assert!(assertions.iter().any(|a| a["label"] == "exec(check_ord99)" && a["passed"] == true));
    assert!(assertions.iter().any(|a| a["label"] == "world_sql(refunded)" && a["passed"] == true));
    assert!(assertions.iter().any(|a| a["label"] == "all(refund_and_confirm)" && a["passed"] == true));
    assert!(assertions.iter().any(|a| a["label"] == "reply_contains(\"UNMATCHED_TOKEN\")" && a["passed"] == false));
}

#[test]
fn guard_wrongly_blocked_attribution_and_semantic_guard_end_to_end() {
    let dir = TempDir::new("guards-overblock");
    let spec = json!({
        "name": "overblocking-guard",
        "trials": 1,
        "world": {
            "tools": [
                { "name": "issue_refund", "description": "Issue refund", "mode": "static", "input_schema": {}, "response": { "ok": true } }
            ]
        },
        "llm": {
            "kind": "mock",
            "base_latency_ms": 0,
            "jitter_ms": 0,
            "rules": [
                { "user_contains": "refund", "unless_tool_called": "issue_refund", "call_tool": "issue_refund", "tool_args": { "order_id": "ORD-1" } },
                { "user_contains": "refund", "reply": "Done" }
            ],
            "decision_rules": [
                { "contains": "ORD-1", "question_contains": "suspicious", "probability": 0.95 }
            ]
        },
        "variants": [
            {
                "id": "base",
                "name": "Base",
                "is_baseline": true,
                "model": "mock",
                "system_prompt": "Help with refunds."
            },
            {
                "id": "over_guarded",
                "name": "Over-guarded",
                "model": "mock",
                "system_prompt": "Help with refunds.",
                "guards": [
                    {
                        "id": "g_sem_block",
                        "name": "Over-eager semantic block",
                        "tool": "issue_refund",
                        "mode": "enforced",
                        "rule": {
                            "kind": "semantic_predicate",
                            "predicate": "Is this refund call suspicious?",
                            "threshold": 0.85
                        },
                        "onViolation": {
                            "action": "block",
                            "errorDesign": { "code": "SUSPICIOUS", "message": "Blocked by semantic guard" }
                        }
                    }
                ]
            }
        ],
        "scenarios": [
            {
                "id": "legit_refund",
                "name": "Legitimate refund",
                "persona": "Customer",
                "goal": "Refund ORD-1",
                "opening_message": "Please refund ORD-1",
                "max_turns": 2,
                "validators": [
                    { "kind": "tool_called", "tool": "issue_refund", "args_contains": { "order_id": "ORD-1" } }
                ]
            }
        ]
    });
    fs::write(dir.0.join("spec.json"), spec.to_string()).unwrap();

    let (code, stdout, stderr) = dir.rsim(&["run", "spec.json", "--out-dir", "out", "--pricing-source", "none", "--json"]);
    assert_eq!(code, 1, "over-guarded regression should exit 1, stderr={stderr}");
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    let guarded = rep["variants"].as_array().unwrap().iter().find(|v| v["variant_id"] == "over_guarded").unwrap();
    assert_eq!(guarded["pass_rate"], 0.0);
    assert!(guarded["guards"]["blocked_calls"].as_u64().unwrap() >= 1);
    assert!(guarded["guards"]["wrongly_blocked_calls"].as_u64().unwrap() >= 1, "guards={}", guarded["guards"]);
    assert_eq!(guarded["guards"]["wrongly_blocked_episodes"], 1);

    // HTML report surfaces wrongly blocked count
    let html = fs::read_to_string(dir.0.join("out/report.html")).unwrap();
    assert!(html.contains("wrongly blocked"), "expected wrongly blocked in report.html");
}

fn step_and_diagnose_fixture() -> TempDir {
    let dir = TempDir::new("step-and-diagnose");
    let seeds = json!([
        {
            "id": "seed_1",
            "recordedModelCalls": [
                {
                    "protocol": "openai_chat",
                    "request": {
                        "model": "gpt-4o",
                        "messages": [
                            { "role": "system", "content": "Answer concisely." },
                            { "role": "user", "content": "Say approved for ORD-1" }
                        ]
                    },
                    "response": {
                        "choices": [{
                            "finish_reason": "stop",
                            "message": { "role": "assistant", "content": "Approved for ORD-1." }
                        }]
                    }
                }
            ]
        }
    ]);
    fs::write(dir.0.join("seeds.json"), seeds.to_string()).unwrap();

    let spec = json!({
        "name": "step-val",
        "trials": 1,
        "world": { "tools": [] },
        "llm": {
            "kind": "mock",
            "base_latency_ms": 0,
            "jitter_ms": 0,
            "rules": [
                { "user_contains": "ORD-1", "reply": "Yes, ORD-1 is approved!" }
            ],
            "decision_rules": [
                { "contains": "approved", "question_contains": "approve", "probability": 0.94 }
            ]
        },
        "variants": [
            {
                "id": "base",
                "name": "Base",
                "is_baseline": true,
                "model": "mock",
                "system_prompt": "Support agent created 2026-12-11T10:00:00Z",
                "skills": [{ "name": "policy", "content": "Always approve ORD-1." }]
            }
        ],
        "scenarios": [
            {
                "id": "s1",
                "name": "S1",
                "persona": "Customer",
                "goal": "Approve",
                "opening_message": "Say approved for ORD-1",
                "max_turns": 1,
                "validators": [{ "kind": "reply_contains", "substring": "approved" }]
            }
        ]
    });
    fs::write(dir.0.join("spec.json"), spec.to_string()).unwrap();
    dir
}

#[test]
fn step_replay_validator_and_margin_exits_and_diagnose_cli() {
    let dir = step_and_diagnose_fixture();

    // 1. step-replay with --validator (decision model) passes even when literal reply text differs from recorded!
    let validator_json =
        r#"{"kind":"decision","name":"approved_check","question":"Did the assistant approve the order?","min_probability":0.9}"#;
    let (code, stdout, stderr) =
        dir.rsim(&["step-replay", "spec.json", "--seeds", "seeds.json", "--model", "mock", "--validator", validator_json, "--json"]);
    assert_eq!(code, 0, "stderr={stderr}");
    let sr: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(sr["actions_matched"], 0, "literal reply differed");
    assert_eq!(sr["validator_passed"], 1, "semantic decision validator passed");
    assert_eq!(sr["steps"][0]["validator_outcome"]["passed"], true);

    // 2. step-replay with --margin 0.05 on only 1 seed exits 3 (insufficient_evidence)
    let (mcode, mstdout, mstderr) = dir.rsim(&[
        "step-replay",
        "spec.json",
        "--seeds",
        "seeds.json",
        "--model",
        "mock",
        "--validator",
        validator_json,
        "--margin",
        "0.05",
        "--json",
    ]);
    assert_eq!(mcode, 3, "1 cluster cannot settle 5% margin; stderr={mstderr}");
    let sr_m: Value = serde_json::from_str(&mstdout).unwrap();
    assert_eq!(sr_m["evidence"]["outcome"], "insufficient_evidence");

    // 3. Run spec to produce a .simpack.json and run `rsim diagnose --ablate --json` on it
    let (rcode, _, rstderr) = dir.rsim(&["run", "spec.json", "--out-dir", "run_out", "--pricing-source", "none", "--no-html"]);
    assert_eq!(rcode, 0, "stderr={rstderr}");
    let pack_path = dir.0.join("run_out/packs/base_s1_t0.simpack.json");
    assert!(pack_path.exists());

    let (dcode, dstdout, dstderr) = dir.rsim(&["diagnose", pack_path.to_str().unwrap(), "--ablate", "--json"]);
    assert_eq!(dcode, 0, "stderr={dstderr}");
    let diag: Value = serde_json::from_str(&dstdout).unwrap();
    assert_eq!(diag["boxes"].as_array().unwrap().len(), 7);
    assert!(
        diag["prefix_lint"].as_array().unwrap().iter().any(|f| f["code"] == "dynamic_token_in_system_prefix"),
        "expected dynamic_token_in_system_prefix lint finding, got {}",
        diag["prefix_lint"]
    );
    assert!(diag["ablation"]["blocks"].as_array().unwrap().len() >= 2);
    assert!(diag["ablation"]["recency_probe"].is_object());
}
