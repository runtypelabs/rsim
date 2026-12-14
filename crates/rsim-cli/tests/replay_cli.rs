#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{Arc, Mutex},
};

type Requests = Arc<Mutex<Vec<(String, Value)>>>;

async fn completions(State(seen): State<Requests>, headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
    let auth = headers["authorization"].to_str().unwrap().to_owned();
    seen.lock().unwrap().push((auth, body.clone()));
    let msg = if body["model"] == "independent-judge" {
        json!({"role":"assistant","content":r#"{"score":1,"reasoning":"Compared against alternate arguments."}"#})
    } else if body["messages"].as_array().unwrap().last().unwrap()["role"] == "tool" {
        json!({"role":"assistant","content":"Finished."})
    } else {
        json!({"role":"assistant","content":null,"tool_calls":[{
            "type":"function","id":"1","function":{"name":"lookup","arguments":r#"{"ids":[22]}"#}
        }]})
    };
    Json(json!({"choices":[{"message":msg}], "usage":{"prompt_tokens":50,"completion_tokens":10}}))
}

#[test]
fn local_replay_refuses_a_commitment_in_place_of_the_judges_reference() {
    let dir = std::env::temp_dir().join(format!("rsim-cli-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let seed = json!({
        "id":"demo","openingMessages":[{"role":"user","content":"Opening hours?"}],
        "recordedOutcome":{"finalOutput":"","replyCommitment":{"scope":"a".repeat(64),"digest":"b".repeat(64)}}
    });
    fs::write(dir.join("seeds.json"), json!([seed]).to_string()).unwrap();
    for file in [true, false] {
        let mut spec = json!({
            "name":"local replay","trials":1,"concurrency":1,"llm":{"kind":"mock"},
            "world":{"tools":[]},"variants":[{"id":"baseline","name":"Baseline","model":"mock","system_prompt":"Answer briefly."}],
            "scenarios":[],"grade_trace_seeds":true
        });
        if file {
            spec["trace_seeds_file"] = json!("seeds.json");
        } else {
            spec["scenarios"] = json!([{
                "id":"demo","name":"Hours","goal":"hours","persona":"reader","opening_message":"Opening hours?","trace_seed":seed
            }]);
        }
        fs::write(dir.join("spec.json"), spec.to_string()).unwrap();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rsim"))
            .env("RSIM_PRICING_SOURCE", "none")
            .arg("run")
            .arg(dir.join("spec.json"))
            .arg("--out-dir")
            .arg(&dir)
            .arg("--no-cache")
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && message.contains("reply commitments require a bound replay"), "{file}: {message}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn recording_coverage_and_judge_provenance_survive_the_native_agent_loop() {
    let dir = std::env::temp_dir().join(format!("rsim-cli-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let requests: Requests = Requests::default();
    let app = Router::new().route("/v1/chat/completions", post(completions)).with_state(Arc::clone(&requests));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let schema = json!({"type":"object","properties":{"ids":{"type":"array","items":{"type":"integer"}}},"required":["ids"]});
    let tool = json!({"name":"lookup","description":"Look up items","mode":"recorded","input_schema":schema});
    fs::write(dir.join("tools.json"), json!([tool]).to_string()).unwrap();
    fs::write(dir.join("prompt.txt"), "Look up items.").unwrap();
    let scenario = |id: &str, recorded: Value| {
        json!({
            "id":id,"name":id,"persona":"customer","goal":"lookup","opening_message":"Look up the items.",
            "trace_seed":{"id":id,"recordedToolCalls":recorded,"recordedOutcome":{"finalOutput":"Finished.","toolNames":["lookup"]}},
            "assertions":[{"kind":"outcome_vs_recorded"}]
        })
    };
    let spec = json!({
        "name":"fixture","concurrency":1,"trials":1,
        "judge_model":"independent-judge",
        "llm":{"kind":"open_ai","api_key_env":"RSIM_FAKE_TARGET","base_url":url},
        "judge_llm":{"kind":"open_ai","api_key_env":"RSIM_FAKE_JUDGE","base_url":url},
        "world":{"tools_file":"tools.json"},
        "variants":[{"id":"only","name":"Only","model":"candidate","system_prompt_file":"prompt.txt"}],
        "scenarios":[scenario("substituted", json!([{"toolName":"lookup","callIndex":0,"input":{"ids":[11]},"output":{"name":"Recorded"}}])),
                     scenario("missing", json!([]))]
    });
    fs::write(dir.join("spec.json"), spec.to_string()).unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_PRICING_SOURCE", "none")
        .arg("run")
        .arg(dir.join("spec.json"))
        .arg("--out-dir")
        .arg(&dir)
        .args(["--no-cache", "--json"])
        .env("RSIM_FAKE_TARGET", "target-test")
        .env("RSIM_FAKE_JUDGE", "judge-test")
        .output()
        .await
        .unwrap();
    let report: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    let coverage = &report["replay_coverage"];
    assert_eq!(coverage["episodes"], 2);
    assert_eq!(coverage["recordedCalls"], 1);
    assert_eq!(coverage["differentArgs"], 1);
    assert_eq!(coverage["episodesWithMisses"], 1);
    assert_eq!(report["variants"][0]["completed"], 1);
    assert_eq!(report["variants"][0]["ungraded"], 1);

    let requests = requests.lock().unwrap();
    let judged: Vec<_> = requests.iter().filter(|(auth, _)| auth == "Bearer judge-test").collect();
    assert_eq!(judged.len(), 1, "the miss is excluded; the substituted answer requires a judge");
    assert_eq!(judged[0].1["model"], "independent-judge");
    assert!(judged[0].1["messages"][1]["content"].as_str().unwrap().contains(r#""args_matched":false"#));
    let (_, target) = requests.iter().find(|(auth, _)| auth == "Bearer target-test").unwrap();
    assert_eq!(target["tools"][0]["function"]["parameters"], schema);
    assert_eq!(target["messages"][0]["content"], "Look up items.");
    server.abort();
    fs::remove_dir_all(dir).unwrap();
}

#[derive(Clone, Default)]
struct FakeAnthropic {
    seen: Arc<Mutex<Vec<Value>>>,
    overloaded: Arc<std::sync::atomic::AtomicUsize>,
}

fn first_text(body: &Value) -> String {
    let content = &body["messages"][0]["content"];
    content.as_str().or_else(|| content[0]["text"].as_str()).unwrap_or_default().to_owned()
}

fn order_of(text: &str) -> &'static str {
    if text.contains("ORD-2") { "ORD-2" } else { "ORD-1" }
}

fn lookup_response(order: &str) -> Value {
    json!({"content":[
        {"type":"thinking","thinking":format!("Look up {order}."),"signature":"sig-lookup"},
        {"type":"tool_use","id":"toolu_1","name":"lookup_order","input":{"order_id":order}}
    ],"stop_reason":"tool_use"})
}

fn answer_response() -> Value {
    json!({"content":[
        {"type":"redacted_thinking","data":"opaque"},
        {"type":"tool_use","id":"toolu_2","name":"submit_answer","input":{"answer":"Shipped"}}
    ],"stop_reason":"tool_use"})
}

async fn anthropic_messages(State(fake): State<FakeAnthropic>, Json(body): Json<Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let turns = body["messages"].as_array().unwrap().len();
    if body.get("thinking").is_some() && turns == 1 && fake.overloaded.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
        let status = axum::http::StatusCode::from_u16(529).unwrap();
        return (status, Json(json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}}))).into_response();
    }
    fake.seen.lock().unwrap().push(body.clone());
    let text = first_text(&body);
    let reply = if text.contains("Legacy") || text.contains("instead") {
        json!({"content":[{"type":"text","text":"Legacy reply."}],"stop_reason":"end_turn"})
    } else if turns == 1 {
        lookup_response(order_of(&text))
    } else {
        answer_response()
    };
    let mut reply = reply;
    reply["type"] = json!("message");
    reply["role"] = json!("assistant");
    reply["model"] = body["model"].clone();
    reply["usage"] = json!({"input_tokens":10,"output_tokens":5});
    Json(reply).into_response()
}

fn recorded_request(order: &str) -> Value {
    json!({
        "model":"claude-recorded-1","max_tokens":4096,"stream":true,
        "system":[{"type":"text","text":"You answer order questions.","cache_control":{"type":"ephemeral"}},{"type":"text","text":"Be brief."}],
        "tools":[
            {"name":"lookup_order","description":"Look up an order","cache_control":{"type":"ephemeral"},
             "input_schema":{"type":"object","properties":{"order_id":{"type":"string"}},"required":["order_id"]}},
            {"name":"submit_answer","description":"Submit the final answer",
             "input_schema":{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"]}}
        ],
        "thinking":{"type":"enabled","budget_tokens":2048},
        "output_config":{"effort":"medium"},
        "tool_choice":{"type":"auto"},
        "metadata":{"user_id":"user-123"},
        "messages":[{"role":"user","content":[{"type":"text","text":format!("Where is order {order}?"),"cache_control":{"type":"ephemeral"}}]}]
    })
}

async fn start_fake_anthropic() -> (std::path::PathBuf, FakeAnthropic, String, tokio::task::JoinHandle<()>) {
    let dir = std::env::temp_dir().join(format!("rsim-recorded-request-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let fake = FakeAnthropic::default();
    let app = Router::new().route("/v1/messages", post(anthropic_messages)).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (dir, fake, url, server)
}

fn write_recorded_request_fixture(dir: &std::path::Path, url: &str) {
    let seed = |id: &str, order: &str, tool_calls: Value| {
        let calls = json!([
            {"protocol":"anthropic_messages","request":recorded_request(order),"response":lookup_response(order)},
            {"protocol":"anthropic_messages","request":recorded_request(order),"response":answer_response()}
        ]);
        json!({"id":id,"openingMessages":[{"role":"user","content":format!("Where is order {order}?")}],
            "recordedModelCalls":calls,"recordedToolCalls":tool_calls,
            "recordedOutcome":{"finalOutput":"Shipped","toolNames":["lookup_order"]}})
    };
    let seeds = json!([
        seed("recorded", "ORD-1", json!([{"callIndex":0,"toolName":"lookup_order","input":{"order_id":"ORD-1"},"output":"Order ORD-1 shipped on Monday."}])),
        seed("unrecorded", "ORD-2", json!([])),
        {"id":"legacy","openingMessages":[{"role":"user","content":"Legacy question about ORD-1"}]}
    ]);
    let mut overridden = seeds[0].clone();
    overridden["id"] = json!("overridden");
    overridden["mode"] = json!("branch");
    overridden["overrideUserMessage"] = json!("Where is order ORD-3 instead?");
    let seeds = json!([seeds[0], seeds[1], seeds[2], overridden]);
    fs::write(dir.join("seeds.json"), seeds.to_string()).unwrap();
    let spec = json!({
        "name":"recorded request","trials":1,"concurrency":1,"wave_cache_warming":false,
        "llm":{"kind":"anthropic","base_url":url,"api_key_env":"RSIM_FAKE_ANTHROPIC"},
        "world":{"tools":[{"name":"remember","description":"Acknowledge a note","mode":"static","input_schema":{"type":"object"},"response":{"ok":true}}]},
        "variants":[
            {"id":"control","name":"Control","model":"claude-recorded-1","system_prompt":"Variant prompt."},
            {"id":"candidate","name":"Candidate","model":"claude-candidate-2","system_prompt":"Variant prompt.",
             "mutation":{"system_append":"Mention the carrier."},
             "tool_surface":{"helpTextOverrides":{"lookup_order":"Find an order"}}}
        ],
        "scenarios":[],"trace_seeds_file":"seeds.json","grade_trace_seeds":false
    });
    fs::write(dir.join("spec.json"), spec.to_string()).unwrap();
}

fn rsim_run_command(dir: &std::path::Path, json_output: bool) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_rsim"));
    cmd.env("RSIM_PRICING_SOURCE", "none")
        .arg("run")
        .arg(dir.join("spec.json"))
        .arg("--out-dir")
        .arg(dir)
        .arg("--no-cache")
        .env("RSIM_FAKE_ANTHROPIC", "test-key");
    if json_output {
        cmd.arg("--json");
    }
    cmd
}

fn find_requests(requests: &[Value], model: &str, order: &str, turns: usize) -> Vec<Value> {
    requests
        .iter()
        .filter(|b| b["model"] == model && b["messages"].as_array().unwrap().len() == turns && first_text(b).contains(order))
        .filter(|b| !first_text(b).contains("Legacy"))
        .cloned()
        .collect()
}

fn assert_replay_report(report: &Value, run_dir: &std::path::Path, output: &std::process::Output) {
    assert_eq!((&report["request_fidelity"]["matched"], &report["request_fidelity"]["episodes"]), (&json!(2), &json!(4)));
    assert_eq!(report["replay_coverage"]["episodesWithMisses"], 2);
    let episodes: Vec<Value> =
        fs::read_to_string(run_dir.join("episodes.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let saved: Value = serde_json::from_str(&fs::read_to_string(run_dir.join("report.json")).unwrap()).unwrap();
    for ep in &episodes {
        let (variant, scenario) = (ep["variant_id"].as_str().unwrap(), ep["scenario_id"].as_str().unwrap());
        assert!(ep["error"].is_null(), "{variant}/{scenario}: {}", ep["error"]);
        let replay = &ep["recorded_request_replay"];
        match (variant, scenario) {
            (_, "legacy" | "overridden") => assert!(replay.is_null()),
            ("control", _) => assert_eq!(replay["first_request_matched"], true),
            _ => assert_eq!((&replay["first_request_matched"], &replay["differing_keys"]), (&json!(false), &json!(["system", "tools"]))),
        }
        if !replay.is_null() {
            assert_eq!(replay["ignored_variant_fields"], json!(["system_prompt"]));
        }
        if scenario == "recorded" {
            assert_eq!(ep["turns"][0]["assistant_reply"], r#"{"answer":"Shipped"}"#);
            assert_eq!(replay["stop_reason"], "terminal_tool");
        }
        if scenario == "unrecorded" {
            assert_eq!(ep["grade"]["status"], "not_comparable");
        } // A recorded turn never runs a reporting target: its statistics come from the interceptor alone.
        if !replay.is_null() {
            assert!(ep["tool_calls"].as_array().unwrap().iter().all(|c| c.get("reported_by_target").is_none()));
            let intercepted_cost = ep["usage"]["cost_microdollars"].as_f64().unwrap() / 1_000_000.0;
            assert!((ep["target_cost_usd"].as_f64().unwrap() - intercepted_cost).abs() < 1e-12, "{variant}/{scenario}");
            let row =
                saved["scenario_results"].as_array().unwrap().iter().find(|r| r["variant_id"] == variant && r["scenario_id"] == scenario);
            let row = row.unwrap_or_else(|| panic!("{variant}/{scenario} has a scenario_results row"));
            assert_eq!(row["model_calls"], ep["model_calls"]);
            assert_eq!(row["cost_usd"], ep["target_cost_usd"]);
            assert_eq!(
                row["tool_calls"].as_u64(),
                Some(u64::try_from(ep["tool_calls"].as_array().unwrap().len()).expect("usize fits in u64 on supported targets"))
            );
            assert!(ep["model_calls"].as_u64().is_some_and(|n| n > 0), "{variant}/{scenario}");
        }
    }
    let html = fs::read_to_string(report["html_report"].as_str().unwrap()).unwrap();
    assert!(html.contains("First request matched the recording in 2 of 4 replay episodes."));
    assert!(html.contains("First request differed from the recording in: system, tools"));
    let ignored = "Variant fields not applied to recorded requests: candidate (system_prompt); control (system_prompt)";
    assert!(html.contains(ignored));
    assert_eq!(String::from_utf8_lossy(&output.stderr).matches(ignored).count(), 1, "one warning per run");
}

#[tokio::test]
async fn anthropic_replay_starts_from_the_recorded_request() {
    let (dir, fake, url, server) = start_fake_anthropic().await;
    write_recorded_request_fixture(&dir, &url);
    let output = rsim_run_command(&dir, true).output().await.unwrap();
    let report: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));

    let requests = fake.seen.lock().unwrap().clone();
    let mut expected = recorded_request("ORD-1");
    expected["stream"] = json!(false);
    let control_first = &find_requests(&requests, "claude-recorded-1", "ORD-1", 1)[0];
    assert_eq!(control_first, &expected, "the control sends the recorded request apart from the streaming transport");
    assert!(fake.overloaded.load(std::sync::atomic::Ordering::SeqCst) > 1, "an overloaded response was retried");

    let mut candidate_expected = expected.clone();
    candidate_expected["model"] = json!("claude-candidate-2");
    candidate_expected["system"].as_array_mut().unwrap().push(json!({"type":"text","text":"Mention the carrier."}));
    candidate_expected["tools"][0]["description"] = json!("Find an order");
    assert_eq!(find_requests(&requests, "claude-candidate-2", "ORD-1", 1)[0], candidate_expected);

    let second = find_requests(&requests, "claude-recorded-1", "ORD-1", 3);
    assert_eq!(second.len(), 1);
    assert_eq!(find_requests(&requests, "claude-recorded-1", "ORD-1", 5).len(), 0, "the terminal tool ended the turn");
    let second = &second[0];
    for (key, value) in second.as_object().unwrap() {
        if key != "messages" {
            assert_eq!(&control_first[key], value, "{key} is kept from the recorded request");
        }
    }
    assert_eq!(second["messages"][0], json!({"role":"user","content":[{"type":"text","text":"Where is order ORD-1?"}]}));
    assert_eq!(second["messages"][1], json!({"role":"assistant","content":lookup_response("ORD-1")["content"]}));
    assert_eq!(
        second["messages"][2],
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"Order ORD-1 shipped on Monday.","cache_control":{"type":"ephemeral"}}]})
    );
    let missed = &find_requests(&requests, "claude-recorded-1", "ORD-2", 3)[0]["messages"][2]["content"][0];
    assert_eq!(missed["is_error"], true);

    let overridden = requests.iter().filter(|b| first_text(b).contains("ORD-3 instead")).collect::<Vec<_>>();
    assert_eq!(overridden.len(), 2, "a branch seed with an override sends the override");
    assert!(overridden.iter().all(|b| b.get("thinking").is_none()));
    let legacy = requests.iter().find(|b| first_text(b).contains("Legacy")).unwrap();
    assert!(legacy.get("thinking").is_none());
    assert!(legacy["system"].to_string().contains("Variant prompt."), "{legacy}");

    let run_dir = std::path::Path::new(report["run_dir"].as_str().unwrap());
    assert_replay_report(&report, run_dir, &output);
    let before = fake.seen.lock().unwrap().iter().filter(|b| **b == expected).count();
    let fork = tokio::process::Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_PRICING_SOURCE", "none")
        .arg("fork")
        .arg(run_dir.join("packs").join("control_recorded_t0.simpack.json"))
        .args(["--at-turn", "0"])
        .env("RSIM_FAKE_ANTHROPIC", "test-key")
        .output()
        .await
        .unwrap();
    assert!(fork.status.success(), "{}", String::from_utf8_lossy(&fork.stderr));
    let after = fake.seen.lock().unwrap().iter().filter(|b| **b == expected).count();
    assert_eq!(after, before + 1, "a fork at turn 0 sends the recorded request again");
    let table = rsim_run_command(&dir, false).output().await.unwrap();
    assert!(String::from_utf8_lossy(&table.stdout).contains("First request matched the recording in 2 of 4 replay episodes."));
    server.abort();
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn variant_overrides_apply_to_the_recorded_request_or_error_the_episode() {
    let dir = std::env::temp_dir().join(format!("rsim-recorded-overrides-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let fake = FakeAnthropic::default();
    let app = Router::new().route("/v1/messages", post(anthropic_messages)).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let calls = json!([
        {"protocol":"anthropic_messages","request":recorded_request("ORD-1"),"response":lookup_response("ORD-1")},
        {"protocol":"anthropic_messages","request":recorded_request("ORD-1"),"response":answer_response()}
    ]);
    let seeds = json!([{"id":"recorded","openingMessages":[{"role":"user","content":"Where is order ORD-1?"}],
        "recordedModelCalls":calls,
        "recordedToolCalls":[{"callIndex":0,"toolName":"lookup_order","input":{"order_id":"ORD-1"},"output":"Order ORD-1 shipped on Monday."}],
        "recordedOutcome":{"finalOutput":"Shipped","toolNames":["lookup_order"]}}]);
    fs::write(dir.join("seeds.json"), seeds.to_string()).unwrap();
    let replace = |find: &str| json!([{"find": find, "replace": "Be thorough."}]);
    let spec = json!({
        "name":"recorded overrides","trials":1,"concurrency":1,"wave_cache_warming":false,
        "llm":{"kind":"anthropic","base_url":url,"api_key_env":"RSIM_FAKE_ANTHROPIC"},
        "world":{"tools":[{"name":"remember","description":"Acknowledge a note","mode":"static","input_schema":{"type":"object"},"response":{"ok":true}}]},
        "variants":[
            {"id":"control","name":"Control","model":"claude-recorded-1","system_prompt":""},
            {"id":"overrides","name":"Overrides","model":"claude-recorded-1","system_prompt":"","mutation":{
                "model_map":{"claude-recorded-1":"claude-mapped-3"},
                "body_set":{"output_config":{"effort":"high"}},
                "system_text_replace":replace("Be brief.")}},
            {"id":"broken","name":"Broken","model":"claude-recorded-1","system_prompt":"","mutation":{"system_text_replace":replace("Not in the recording.")}}
        ],
        "scenarios":[],"trace_seeds_file":"seeds.json","grade_trace_seeds":false
    });
    fs::write(dir.join("spec.json"), spec.to_string()).unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_PRICING_SOURCE", "none")
        .arg("run")
        .arg(dir.join("spec.json"))
        .arg("--out-dir")
        .arg(&dir)
        .args(["--no-cache", "--json"])
        .env("RSIM_FAKE_ANTHROPIC", "test-key")
        .output()
        .await
        .unwrap();
    let report: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));

    let seen = fake.seen.lock().unwrap().clone();
    let mapped: Vec<&Value> = seen.iter().filter(|b| b["model"] == "claude-mapped-3").collect();
    assert_eq!(mapped.len(), 2, "every request of the overridden variant carries its overrides");
    for body in mapped {
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        assert_eq!(body["system"][1]["text"], "Be thorough.");
        assert_eq!(body["system"][0]["text"], "You answer order questions.");
    }
    assert!(seen.iter().all(|b| b["model"] != "claude-recorded-1" || b["system"][1]["text"] == "Be brief."));

    let run_dir = std::path::Path::new(report["run_dir"].as_str().unwrap());
    let episodes: Vec<Value> =
        fs::read_to_string(run_dir.join("episodes.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    for ep in &episodes {
        let replay = &ep["recorded_request_replay"];
        match ep["variant_id"].as_str().unwrap() {
            "control" => assert_eq!((&ep["error"], &replay["first_request_matched"]), (&Value::Null, &json!(true))),
            "overrides" => {
                assert!(ep["error"].is_null(), "{}", ep["error"]);
                assert_eq!(replay["differing_keys"], json!(["output_config", "system"]));
            }
            _ => {
                let error = ep["error"].as_str().unwrap();
                assert!(error.starts_with("variant_override_failed:") && error.contains("matched 0 times"), "{error}");
                assert_eq!(ep["grade"]["status"], "ungraded");
            }
        }
    }
    server.abort();
    fs::remove_dir_all(dir).unwrap();
}
