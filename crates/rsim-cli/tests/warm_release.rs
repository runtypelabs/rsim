#![allow(clippy::unwrap_used, reason = "test helpers panic on failure by design; clippy only exempts #[test] functions")]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use std::{fs, process::Command, thread};

const TRIALS: u64 = 4;

#[derive(Default)]
struct Seen {
    calls: usize,
    openings: usize,
    openings_before_release: Option<usize>,
    overlapped: Option<bool>,
    leader_streamed: Option<bool>,
    other_streamed: bool,
}

#[derive(Clone, Default)]
struct Provider(Arc<(Mutex<Seen>, Condvar)>);

impl Provider {
    fn note(&self, change: impl FnOnce(&mut Seen)) {
        change(&mut self.0.0.lock().unwrap());
        self.0.1.notify_all();
    }

    fn arrive(&self, body: &Value) -> usize {
        let opening = body["messages"].as_array().unwrap().iter().all(|m| m["role"] != "assistant");
        let streamed = body["stream"] == true;
        let mut seen = self.0.0.lock().unwrap();
        seen.calls += 1;
        seen.openings += usize::from(opening);
        if seen.calls == 1 {
            seen.leader_streamed = Some(streamed);
        } else {
            seen.other_streamed |= streamed;
        }
        self.0.1.notify_all();
        seen.calls
    }

    fn settle_before_release(&self) {
        thread::sleep(Duration::from_millis(250));
        self.note(|seen| seen.openings_before_release = Some(seen.openings));
    }

    fn wait_for_overlap(&self) {
        let seen = self.0.0.lock().unwrap();
        let (mut seen, _) = self.0.1.wait_timeout_while(seen, Duration::from_secs(10), |seen| seen.openings < 2).unwrap();
        seen.overlapped = Some(seen.openings >= 2);
    }
}

fn read_body(stream: &TcpStream) -> Option<Value> {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().ok()?;
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn head(stream: &mut TcpStream, status: &str, content_type: &str) {
    write!(stream, "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\nconnection: close\r\n\r\n").unwrap();
}

fn send_json(stream: &mut TcpStream, status: &str, body: &Value) {
    head(stream, status, "application/json");
    write!(stream, "{body}").unwrap();
}

fn send_event(stream: &mut TcpStream, event: &Value) {
    write!(stream, "event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()).unwrap();
    stream.flush().unwrap();
}

fn run(provider: &Provider, handle: fn(&Provider, &mut TcpStream, &Value), configure: impl FnOnce(&mut Value, &str)) -> Vec<Value> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let shared = provider.clone();
    thread::spawn(move || {
        for mut stream in listener.incoming().map_while(Result::ok) {
            let provider = shared.clone();
            thread::spawn(move || {
                if let Some(body) = read_body(&stream) {
                    handle(&provider, &mut stream, &body);
                }
            });
        }
    });
    let mut spec = json!({
        "name":"warm release","trials":TRIALS,"concurrency":8,
        "world":{"tools":[]},
        "variants":[{"id":"v","name":"v","model":"test-model","system_prompt":"Help"}],
        "scenarios":[{"id":"s","name":"s","persona":"p","goal":"g","opening_message":"opening","max_turns":1,
            "assertions":[{"kind":"reply_contains","substring":"answer"}]}]
    });
    configure(&mut spec, &url);
    let dir = std::env::temp_dir().join(format!("rsim-warm-release-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("spec.json"), spec.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rsim"))
        .env("RSIM_PRICING_SOURCE", "none")
        .env("RSIM_WARM_KEY", "loopback")
        .current_dir(&dir)
        .args(["run", "spec.json", "--out-dir", "out", "--no-cache", "--no-html", "--json"])
        .output()
        .unwrap();
    let episodes = fs::read_to_string(dir.join("out/episodes.jsonl"));
    fs::remove_dir_all(&dir).unwrap();
    let episodes: Vec<Value> = episodes
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(episodes.len() as u64, TRIALS);
    let leaders: Vec<_> = episodes.iter().filter(|ep| ep["telemetry"]["is_warming_wave"] == true).collect();
    assert_eq!(leaders.len(), 1);
    assert_eq!(leaders[0]["telemetry"]["wave_index"], 0);
    episodes
}

fn chat_reply() -> Value {
    json!({"id":"c","object":"chat.completion","model":"test-model",
        "choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":10,"completion_tokens":2}})
}

#[test]
fn anthropic_warm_up_releases_the_run_at_the_first_output_token() {
    let provider = Provider::default();
    let episodes = run(
        &provider,
        |provider, stream, body| {
            let usage = json!({"input_tokens":10,"output_tokens":2});
            if provider.arrive(body) > 1 {
                let reply = json!({"id":"m","type":"message","role":"assistant","model":"test-model",
                    "content":[{"type":"text","text":"answer"}],"stop_reason":"end_turn","stop_sequence":null,"usage":usage});
                return send_json(stream, "200 OK", &reply);
            }
            head(stream, "200 OK", "text/event-stream");
            send_event(
                stream,
                &json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"test-model",
                    "content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
            );
            send_event(stream, &json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}));
            provider.settle_before_release();
            send_event(stream, &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ans"}}));
            provider.wait_for_overlap();
            send_event(stream, &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"wer"}}));
            send_event(stream, &json!({"type":"content_block_stop","index":0}));
            send_event(stream, &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}));
            send_event(stream, &json!({"type":"message_stop"}));
        },
        |spec, url| spec["llm"] = json!({"kind":"anthropic","base_url":url,"api_key_env":"RSIM_WARM_KEY"}),
    );
    assert_released_at_first_token(&provider, &episodes);
}

fn send_chunk(stream: &mut TcpStream, chunk: &Value) {
    write!(stream, "data: {chunk}\n\n").unwrap();
    stream.flush().unwrap();
}

fn stream_chat_leader(provider: &Provider, stream: &mut TcpStream, body: &Value) {
    if provider.arrive(body) > 1 {
        return send_json(stream, "200 OK", &chat_reply());
    }
    assert_eq!(body["stream_options"]["include_usage"], true);
    head(stream, "200 OK", "text/event-stream");
    send_chunk(stream, &json!({"choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}));
    provider.settle_before_release();
    send_chunk(stream, &json!({"choices":[{"index":0,"delta":{"content":"ans"}}]}));
    provider.wait_for_overlap();
    send_chunk(stream, &json!({"choices":[{"index":0,"delta":{"content":"wer"},"finish_reason":"stop"}]}));
    send_chunk(stream, &json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}}));
    write!(stream, "data: [DONE]\n\n").unwrap();
}

fn assert_released_at_first_token(provider: &Provider, episodes: &[Value]) {
    for episode in episodes {
        assert_eq!(episode["turns"][0]["assistant_reply"], "answer");
        assert_eq!((&episode["usage"]["input_tokens"], &episode["usage"]["output_tokens"]), (&json!(10), &json!(2)));
    }
    let seen = provider.0.0.lock().unwrap();
    assert_eq!((seen.openings_before_release, seen.overlapped), (Some(1), Some(true)));
    assert_eq!((seen.leader_streamed, seen.other_streamed), (Some(true), false));
}

#[test]
fn chat_warm_up_releases_the_run_at_the_first_output_token() {
    let provider = Provider::default();
    let episodes = run(&provider, stream_chat_leader, |spec, url| {
        spec["llm"] = json!({"kind":"open_ai","base_url":url,"api_key_env":"RSIM_WARM_KEY"});
    });
    assert_released_at_first_token(&provider, &episodes);
}

#[test]
fn an_external_agent_releases_the_run_at_its_first_output_token() {
    let provider = Provider::default();
    let episodes = run(&provider, stream_chat_leader, |spec, url| {
        spec["llm"] = json!({"kind":"open_ai","base_url":url,"api_key_env":"RSIM_WARM_KEY"});
        let program = r"
            const reply = await fetch(`${process.env.OPENAI_BASE_URL}/chat/completions`, {
                method: 'POST',
                headers: { 'content-type': 'application/json', authorization: `Bearer ${process.env.RSIM_EPISODE_TOKEN}` },
                body: JSON.stringify({ model: 'test-model', messages: [{ role: 'user', content: 'go' }] }),
            }).then((response) => response.json());
            console.log(reply.choices[0].message.content);
        ";
        spec["target"] = json!({"kind":"cli_command","command":["node","--input-type=module","-e",program]});
    });
    assert_released_at_first_token(&provider, &episodes);
}

#[test]
fn a_provider_that_rejects_streaming_gets_the_plain_request() {
    let provider = Provider::default();
    let episodes = run(
        &provider,
        |provider, stream, body| {
            provider.arrive(body);
            if body["stream"] == true {
                return send_json(stream, "400 Bad Request", &json!({"error":{"message":"stream is not supported"}}));
            }
            send_json(stream, "200 OK", &chat_reply());
        },
        |spec, url| spec["llm"] = json!({"kind":"open_ai","base_url":url,"api_key_env":"RSIM_WARM_KEY"}),
    );
    assert!(episodes.iter().all(|ep| ep["turns"][0]["assistant_reply"] == "answer"));
    assert_eq!(provider.0.0.lock().unwrap().calls as u64, TRIALS + 1);
}

#[test]
fn a_failed_warm_up_still_releases_the_run() {
    let provider = Provider::default();
    let episodes = run(
        &provider,
        |provider, stream, body| {
            if provider.arrive(body) <= 2 {
                return send_json(stream, "400 Bad Request", &json!({"error":{"message":"rejected"}}));
            }
            send_json(stream, "200 OK", &chat_reply());
        },
        |spec, url| spec["llm"] = json!({"kind":"open_ai","base_url":url,"api_key_env":"RSIM_WARM_KEY"}),
    );
    assert_eq!(episodes.iter().filter(|ep| ep["turns"][0]["assistant_reply"] == "answer").count() as u64, TRIALS - 1);
}
