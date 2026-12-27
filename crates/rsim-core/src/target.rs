use crate::json::JsonExt;
use crate::spec::{CliIo, NativeAgentConfig, NativeClientProtocol, TargetSpec};
use crate::tool_order::{Place, TOOL_ORDER_HEADER};
use anyhow::{Context, Result, anyhow};
use futures::StreamExt;
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, VecDeque};
use std::net::TcpListener as StdTcpListener;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRequest {
    pub episode_token: String,
    pub scenario_id: String,
    pub variant_id: String,
    pub trial: usize,
    pub openai_base_url: String,
    pub anthropic_base_url: String,
    pub mcp_url: String,
    pub model: String,
    pub system_prompt: String,
    pub messages: Vec<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_now: Option<String>,
    #[serde(skip)]
    pub recorded_turn: Option<Arc<crate::recorded_turn::RecordedTurn>>,
    /// Zero-based index of this turn within the episode.
    #[serde(default)]
    pub turn_index: usize,
    /// The `state` the target returned on the previous turn of this episode; null on the first.
    #[serde(default)]
    pub state: JsonValue,
}

impl TurnRequest {
    fn tool_url(&self) -> String {
        format!("{}/tools/invoke", self.anthropic_base_url.trim_end_matches('/'))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnResponse {
    pub reply: String,
    pub messages: Vec<JsonValue>,
    pub tool_rounds: usize,
    #[serde(skip)]
    pub stop_reason: Option<String>,
    #[serde(flatten)]
    pub report: TargetReport,
}

impl TurnResponse {
    pub(crate) fn new(reply: String, messages: Vec<JsonValue>, tool_rounds: usize) -> Self {
        Self { reply, messages, tool_rounds, stop_reason: None, report: TargetReport::default() }
    }

    /// A turn that ends with `reply`, which is also appended to `messages` as the assistant's message.
    pub(crate) fn replied(reply: String, mut messages: Vec<JsonValue>, tool_rounds: usize) -> Self {
        messages.push(json!({"role": "assistant", "content": reply}));
        Self::new(reply, messages, tool_rounds)
    }
}

/// What a target reports about its own turn, for work that did not pass through rsim.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetReport {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ReportedToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage: Vec<ReportedUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "JsonValue::is_null")]
    pub state: JsonValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportedToolCall {
    pub tool: String,
    pub args: JsonValue,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `input_tokens` counts all input, including the cache read and cache write tokens.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportedUsage {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

pub struct TargetRuntime {
    kind: TargetKind,
    turn_timeout: Duration,
}

debug_fields!(TargetRuntime, turn_timeout);

enum TargetKind {
    HostedTurn(Arc<dyn crate::hosted_turn::HostedTurnBinding>),
    Native { http: reqwest::Client, config: NativeAgentConfig },
    ProcessPool(ProcessAgentPool),
    HttpEndpoint { http: reqwest::Client, url: String, method: String, headers: BTreeMap<String, String>, reply_pointer: Option<String> },
    CliCommand { command: Vec<String>, cwd: Option<std::path::PathBuf>, io: CliIo },
}

pub struct ProcessAgentPool {
    workers: Vec<Worker>,
    next_idx: AtomicUsize,
    http: reqwest::Client,
    pub boot_ms: u64,
    turn_report: bool,
}

debug_fields!(ProcessAgentPool, boot_ms, turn_report);

/// A `/turn` response from a process agent that has not opted into `turn_report`; any other
/// keys are ignored, as they always were.
#[derive(Deserialize)]
struct PlainTurnResponse {
    reply: String,
    messages: Vec<JsonValue>,
    tool_rounds: usize,
}

/// Per-request bound on worker `/health` probes, so a worker that accepts but never answers
/// cannot stall boot past the 15 s readiness deadline.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Episode error text for a turn that hit `turn_timeout_secs`.
#[must_use]
pub fn turn_timeout_message(limit: Duration) -> String {
    format!(
        "turn_timeout: target did not finish the turn within {}s (turn_timeout_secs); raise it with --turn-timeout-secs on `rsim run` or `rsim fork`, or turn_timeout_secs in the run spec",
        limit.as_secs()
    )
}

const STDERR_LIMIT: usize = 4096;

/// Largest `cost_usd` one turn may report; far above any real turn, well inside the spend counters.
const MAX_REPORTED_COST_USD: f64 = 1_000_000.0;

/// Largest token count one reported `usage` entry may carry in any field, for the same reason.
const MAX_REPORTED_TOKENS: u64 = 1_000_000_000;

struct Worker {
    endpoint: String,
    pid: Option<u32>,
    child: Mutex<Child>,
    stderr: Option<Mutex<Option<JoinHandle<String>>>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        untrack_child(self.pid);
        if let Some(task) = self.stderr.as_mut().and_then(|slot| slot.get_mut().take()) {
            task.abort();
        }
    }
}

async fn stderr_tail(mut stream: impl AsyncRead + Unpin) -> String {
    let mut buf = [0u8; 1024];
    let mut tail = VecDeque::with_capacity(STDERR_LIMIT);
    while let Ok(n) = stream.read(&mut buf).await {
        if n == 0 {
            break;
        }
        tail.drain(..(tail.len() + n).saturating_sub(STDERR_LIMIT));
        tail.extend(&buf[..n]);
    }
    String::from_utf8_lossy(tail.make_contiguous()).chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

impl Worker {
    /// Kills the worker and reaps it.
    async fn stop(&self) {
        let mut child = self.child.lock().await;
        let _ = child.start_kill();
        let _ = wait_and_untrack(&mut child, self.pid).await;
    }

    fn stderr_hint(&self) -> &'static str {
        if self.stderr.is_some() { "" } else { "; set RSIM_PROCESS_STDERR=1 to see the worker's stderr on exit" }
    }

    async fn exited_within(&self, limit: Duration) -> Result<Option<String>> {
        let deadline = Instant::now() + limit;
        loop {
            let exited = self.exited().await?;
            if exited.is_some() || Instant::now() >= deadline {
                return Ok(exited);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn exited(&self) -> Result<Option<String>> {
        let Some(status) = try_reap(&mut *self.child.lock().await, self.pid)? else {
            return Ok(None);
        };
        if let Some(stderr) = &self.stderr
            && let Some(mut task) = stderr.lock().await.take()
        {
            match tokio::time::timeout(Duration::from_millis(200), &mut task).await {
                Ok(Ok(tail)) if !tail.is_empty() => {
                    eprintln!("external agent at {} stderr (last {STDERR_LIMIT} bytes): {tail}", self.endpoint);
                }
                _ => task.abort(),
            }
        }
        Ok(Some(format!("external agent at {} exited ({status})", self.endpoint)))
    }
}

const EXIT_AFTER_DISCONNECT: Duration = Duration::from_millis(500);

impl TargetRuntime {
    pub(crate) fn hosted(binding: Arc<dyn crate::hosted_turn::HostedTurnBinding>, turn_timeout: Duration) -> Arc<Self> {
        Arc::new(Self { kind: TargetKind::HostedTurn(binding), turn_timeout })
    }

    pub(crate) fn turn_binding(&self) -> Option<(&dyn crate::hosted_turn::HostedTurnBinding, Duration)> {
        match &self.kind {
            TargetKind::HostedTurn(binding) => Some((binding.as_ref(), self.turn_timeout)),
            _ => None,
        }
    }

    pub async fn start(spec: &TargetSpec, turn_timeout: Duration) -> Result<Arc<Self>> {
        Self::start_in_dir(spec, None, turn_timeout).await
    }

    /// Boots the target. `turn_timeout` bounds each whole `run_turn` call (every HTTP request,
    /// tool round and child process inside it), not individual requests.
    pub async fn start_in_dir(spec: &TargetSpec, cwd: Option<&Path>, turn_timeout: Duration) -> Result<Arc<Self>> {
        let http = reqwest::Client::builder().pool_max_idle_per_host(256).build().context("build target http client")?;

        let kind = match spec {
            TargetSpec::HostedTurn(_) => anyhow::bail!("hosted_turn requires an authenticated runner binding"),
            TargetSpec::NativeAgent {
                max_tool_rounds,
                parallel_tool_calls,
                stream,
                protocol,
                max_identical_tool_repeats,
                strict_tool_args,
                max_history_messages,
            } => TargetKind::Native {
                http,
                config: NativeAgentConfig {
                    max_tool_rounds: (*max_tool_rounds).max(1),
                    parallel_tool_calls: *parallel_tool_calls,
                    stream: *stream,
                    protocol: *protocol,
                    max_identical_tool_repeats: *max_identical_tool_repeats,
                    strict_tool_args: *strict_tool_args,
                    max_history_messages: *max_history_messages,
                },
            },
            TargetSpec::ProcessAgent { command, pool_size, turn_report } => {
                let mut pool = ProcessAgentPool::spawn(command, (*pool_size).max(1), http, cwd).await?;
                pool.turn_report = *turn_report;
                TargetKind::ProcessPool(pool)
            }
            TargetSpec::HttpEndpoint { url, method, headers, reply_pointer } => TargetKind::HttpEndpoint {
                http,
                url: url.clone(),
                method: method.clone(),
                headers: headers.clone(),
                reply_pointer: reply_pointer.clone(),
            },
            TargetSpec::CliCommand { command, io } => {
                TargetKind::CliCommand { command: command.clone(), cwd: cwd.map(std::path::Path::to_path_buf), io: *io }
            }
        };
        Ok(Arc::new(Self { kind, turn_timeout: turn_timeout.max(Duration::from_secs(1)) }))
    }

    pub fn is_native(&self) -> bool {
        matches!(self.kind, TargetKind::Native { .. })
    }

    pub fn boot_ms(&self) -> u64 {
        match &self.kind {
            TargetKind::ProcessPool(p) => p.boot_ms,
            _ => 0,
        }
    }

    pub async fn run_turn(&self, req: &TurnRequest) -> Result<TurnResponse> {
        let resp = match tokio::time::timeout(self.turn_timeout, self.run_turn_unbounded(req)).await {
            Ok(res) => res?,
            Err(_) => return Err(anyhow!(turn_timeout_message(self.turn_timeout))),
        };
        if let Some(cost) = resp.report.cost_usd
            && !(cost.is_finite() && (0.0..=MAX_REPORTED_COST_USD).contains(&cost))
        {
            return Err(anyhow!("target reported cost_usd {cost}; it must be a number from 0 to {MAX_REPORTED_COST_USD} for one turn"));
        }
        for (i, u) in resp.report.usage.iter().enumerate() {
            let fields = [
                ("input_tokens", u.input_tokens),
                ("output_tokens", u.output_tokens),
                ("cache_read_tokens", u.cache_read_tokens),
                ("cache_write_tokens", u.cache_write_tokens),
            ];
            if let Some((field, n)) = fields.into_iter().find(|(_, n)| *n > MAX_REPORTED_TOKENS) {
                return Err(anyhow!(
                    "target reported usage[{i}].{field} {n}; it must be at most {MAX_REPORTED_TOKENS} for one usage entry"
                ));
            }
        }
        Ok(resp)
    }

    async fn run_turn_unbounded(&self, req: &TurnRequest) -> Result<TurnResponse> {
        match &self.kind {
            TargetKind::HostedTurn(_) => anyhow::bail!("hosted_turn requires a bound episode"),
            TargetKind::Native { http, config } => run_native_turn(http, config, req).await,
            TargetKind::ProcessPool(pool) => pool.run_turn(req).await,
            TargetKind::HttpEndpoint { http, url, method, headers, reply_pointer } => {
                run_http_endpoint_turn(http, url, method, headers, reply_pointer.as_deref(), req).await
            }
            TargetKind::CliCommand { command, cwd, io } => run_cli_command_turn(command, cwd.as_deref(), *io, req).await,
        }
    }

    pub async fn shutdown(&self) {
        if let TargetKind::ProcessPool(pool) = &self.kind {
            for worker in &pool.workers {
                worker.stop().await;
            }
        }
    }
}

impl ProcessAgentPool {
    async fn spawn(command: &[String], pool_size: usize, http: reqwest::Client, cwd: Option<&Path>) -> Result<Self> {
        if command.is_empty() {
            return Err(anyhow!("process_agent command cannot be empty"));
        }
        let start = Instant::now();
        let mut workers = Vec::with_capacity(pool_size);
        let debug_stderr = std::env::var("RSIM_PROCESS_STDERR").as_deref() == Ok("1");

        for _worker_idx in 0..pool_size {
            let port = pick_free_port()?;
            let mut cmd = target_command(command, cwd);
            cmd.env("PORT", port.to_string())
                .stdout(Stdio::null())
                .stderr(if debug_stderr { Stdio::piped() } else { Stdio::null() })
                .kill_on_drop(true);
            let mut child = cmd.spawn().with_context(|| format!("spawn external agent process {:?}", command[0]))?;
            let stderr = child.stderr.take().map(|s| Mutex::new(Some(tokio::spawn(stderr_tail(s)))));
            track_child(child.id(), false);
            workers.push(Worker { endpoint: format!("http://127.0.0.1:{port}"), pid: child.id(), child: Mutex::new(child), stderr });
        }

        // Wait until every worker passes /health (boot ONCE for the whole run!)
        for worker in &workers {
            let endpoint = &worker.endpoint;
            let health_url = format!("{endpoint}/health");
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Some(msg) = worker.exited().await? {
                    return Err(anyhow!("{msg} before passing /health{}", worker.stderr_hint()));
                }
                if let Ok(resp) = http.get(&health_url).timeout(HEALTH_PROBE_TIMEOUT).send().await
                    && resp.status().is_success()
                {
                    break;
                }
                if Instant::now() > deadline {
                    worker.stop().await;
                    let _ = worker.exited().await;
                    return Err(anyhow!("external agent worker at {endpoint} failed health check within 15s{}", worker.stderr_hint()));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        Ok(Self { workers, next_idx: AtomicUsize::new(0), http, boot_ms: crate::wire::duration_ms(start.elapsed()), turn_report: false })
    }

    async fn run_turn(&self, req: &TurnRequest) -> Result<TurnResponse> {
        let idx = self.next_idx.fetch_add(1, Ordering::Relaxed) % self.workers.len();
        let worker = &self.workers[idx];
        let url = format!("{}/turn", worker.endpoint);
        let result = async {
            let resp = self
                .http
                .post(&url)
                .header("X-Rsim-Tool-Url", req.tool_url())
                .json(req)
                .send()
                .await
                .with_context(|| format!("external agent POST {url} failed"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(anyhow!("external agent HTTP {status}: {text}"));
            }
            if self.turn_report {
                return resp.json::<TurnResponse>().await.context("decode external agent TurnResponse");
            }
            let PlainTurnResponse { reply, messages, tool_rounds } = resp.json().await.context("decode external agent TurnResponse")?;
            Ok(TurnResponse::new(reply, messages, tool_rounds))
        }
        .await;
        // INVARIANT: a dying worker closes its connection a moment before it can be reaped.
        let limit = |err: &anyhow::Error| if err.is::<reqwest::Error>() { EXIT_AFTER_DISCONNECT } else { Duration::ZERO };
        if let Err(err) = &result
            && let Some(msg) = worker.exited_within(limit(err)).await?
        {
            return Err(anyhow!("{msg} during /turn{}", worker.stderr_hint()));
        }
        result
    }
}

/// `command` must not be empty; both callers reject that first with their own message.
fn target_command(command: &[String], cwd: Option<&Path>) -> Command {
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd
}

fn pick_free_port() -> Result<u16> {
    let listener = StdTcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments_raw: String,
}

#[derive(Debug, Clone)]
struct ParsedLlmTurn {
    content: String,
    tool_calls: Vec<ParsedToolCall>,
}

fn compact_history(messages: &mut Vec<JsonValue>, max_messages: usize) {
    if max_messages < 2 || messages.len() <= max_messages {
        return;
    }
    let role_at = |index: usize| messages.get(index).and_then(|m| m.text("role"));
    let prefix_len = match (role_at(0), role_at(1)) {
        (Some("system"), Some("user")) => 2,
        (Some("system" | "user"), _) => 1,
        _ => 0,
    };

    if max_messages <= prefix_len {
        return;
    }
    let tail_budget = max_messages - prefix_len;
    let mut tail_start = messages.len().saturating_sub(tail_budget);
    // INVARIANT: Never orphan a trailing tool result message from its assistant tool_calls turn.
    while tail_start > prefix_len && messages[tail_start].text("role") == Some("tool") {
        tail_start -= 1;
    }
    if tail_start > prefix_len {
        let mut compacted = Vec::with_capacity(prefix_len + (messages.len() - tail_start));
        compacted.extend_from_slice(&messages[..prefix_len]);
        compacted.extend_from_slice(&messages[tail_start..]);
        *messages = compacted;
    }
}

pub(crate) fn canonical_tool_batch_signature(calls: &[ParsedToolCall]) -> String {
    let mut parts: Vec<String> = calls
        .iter()
        .map(|c| {
            let norm_args = serde_json::from_str::<JsonValue>(&c.arguments_raw)
                .map_or_else(|_| c.arguments_raw.trim().to_string(), |v| canonical_json_string(&v));
            format!("{}({})", c.name, norm_args)
        })
        .collect();
    parts.sort();
    parts.join("|")
}

use crate::wire::canonical_json_string;

fn process_sse_line(
    line_bytes: &[u8],
    content: &mut String,
    saw_done: &mut bool,
    tool_map: &mut std::collections::BTreeMap<usize, ParsedToolCall>,
) -> Result<()> {
    let line = String::from_utf8_lossy(line_bytes).trim().to_string();
    if !line.starts_with("data:") {
        return Ok(());
    }
    let payload = line[5..].trim();
    if payload == "[DONE]" {
        *saw_done = true;
        return Ok(());
    }
    if payload.is_empty() {
        return Ok(());
    }
    let val: JsonValue = serde_json::from_str(payload).with_context(|| format!("decode SSE JSON chunk: {payload}"))?;
    let Some(delta) = val.pointer("/choices/0/delta") else {
        return Ok(());
    };
    if let Some(text) = delta.text("content") {
        content.push_str(text);
    }
    for tc in delta.list("tool_calls") {
        let idx = tc.stream_index();
        let entry = tool_map.entry(idx).or_insert_with(|| ParsedToolCall {
            id: format!("call_sse_{idx}"),
            name: String::new(),
            arguments_raw: String::new(),
        });
        if let Some(id) = tc.text("id")
            && !id.is_empty()
        {
            entry.id = id.to_string();
        }
        if let Some(name) = tc.text("/function/name") {
            entry.name.push_str(name);
        }
        if let Some(args) = tc.text("/function/arguments") {
            entry.arguments_raw.push_str(args);
        }
    }
    Ok(())
}

async fn parse_openai_sse_response(resp: reqwest::Response) -> Result<ParsedLlmTurn> {
    let mut stream = resp.bytes_stream();
    let mut byte_buf: Vec<u8> = Vec::new();
    let mut content = String::new();
    let mut saw_done = false;
    let mut tool_map: std::collections::BTreeMap<usize, ParsedToolCall> = std::collections::BTreeMap::new();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.context("read SSE chunk from LLM proxy")?;
        byte_buf.extend_from_slice(&chunk);
        while let Some(nl) = byte_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = byte_buf.drain(..=nl).collect();
            process_sse_line(&line_bytes, &mut content, &mut saw_done, &mut tool_map)?;
        }
    }
    if !byte_buf.is_empty() {
        process_sse_line(&byte_buf, &mut content, &mut saw_done, &mut tool_map)?;
    }

    if !saw_done {
        return Err(anyhow!("llm_stream_cut: SSE stream ended before [DONE]"));
    }

    Ok(ParsedLlmTurn { content, tool_calls: tool_map.into_values().collect() })
}

/// Renders each MCP tool in one provider's tool format; `shape` receives its name, description and input schema.
fn provider_tools(mcp_tools: &[JsonValue], shape: impl Fn(JsonValue, JsonValue, JsonValue) -> JsonValue) -> Vec<JsonValue> {
    let parts = |t: &JsonValue| {
        (t.or("name", JsonValue::Null), t.or("description", JsonValue::Null), t.or("inputSchema", json!({"type": "object"})))
    };
    mcp_tools.iter().map(parts).map(|(name, description, schema)| shape(name, description, schema)).collect()
}

fn messages_to_anthropic_payload(model: &str, messages: &[JsonValue], mcp_tools: &[JsonValue]) -> JsonValue {
    let mut system_parts = Vec::new();
    let mut anth_messages: Vec<JsonValue> = Vec::new();
    for m in messages {
        match m.text("role").unwrap_or("user") {
            "system" | "developer" => system_parts.extend(m.text("content")),
            "assistant" => anth_messages.push(json!({"role": "assistant", "content": crate::llm::anthropic_blocks(m)})),
            "tool" => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": m.or("tool_call_id", "toolu_0"),
                    "content": m.text("content").unwrap_or(""),
                });
                let open_user_turn = anth_messages.last_mut().filter(|prev| prev.text("role") == Some("user"));
                match open_user_turn.and_then(|prev| prev.get_mut("content")).and_then(|c| c.as_array_mut()) {
                    Some(blocks) => blocks.push(block),
                    None => anth_messages.push(json!({"role": "user", "content": [block]})),
                }
            }
            _ => anth_messages.push(json!({"role": "user", "content": m.or("content", "")})),
        }
    }

    let tools =
        provider_tools(mcp_tools, |name, description, schema| json!({"name": name, "description": description, "input_schema": schema}));

    let mut payload = json!({
        "model": model,
        "max_tokens": 2048,
        "messages": anth_messages,
        "tools": tools,
    });
    if !system_parts.is_empty() {
        payload["system"] = JsonValue::String(system_parts.join("\n\n"));
    }
    payload
}

fn messages_to_responses_payload(model: &str, messages: &[JsonValue], mcp_tools: &[JsonValue]) -> JsonValue {
    let mut instructions = Vec::new();
    let mut input = Vec::new();
    for m in messages {
        match m.text("role").unwrap_or("user") {
            "system" | "developer" => instructions.extend(m.text("content")),
            "assistant" => {
                if let Some(text) = m.text("content").filter(|t| !t.is_empty()) {
                    input.push(json!({"role": "assistant", "content": text}));
                }
                input.extend(m.list("tool_calls").iter().map(|tc| {
                    json!({
                        "type": "function_call",
                        "call_id": tc.or("id", "call_0"),
                        "name": tc.or("/function/name", ""),
                        "arguments": tc.or("/function/arguments", "{}"),
                    })
                }));
            }
            "tool" => input.push(json!({
                "type": "function_call_output",
                "call_id": m.or("tool_call_id", "call_0"),
                "output": m.text("content").unwrap_or(""),
            })),
            _ => input.push(json!({"role": "user", "content": m.or("content", "")})),
        }
    }

    let tools = provider_tools(
        mcp_tools,
        |name, description, schema| json!({"type": "function", "name": name, "description": description, "parameters": schema}),
    );

    let mut payload = json!({
        "model": model,
        "input": input,
        "tools": tools,
    });
    if !instructions.is_empty() {
        payload["instructions"] = JsonValue::String(instructions.join("\n\n"));
    }
    payload
}

/// Sends one Anthropic Messages request through the interceptor, authenticated as the episode.
pub(crate) async fn post_anthropic_messages(http: &reqwest::Client, req: &TurnRequest, body: &JsonValue) -> Result<reqwest::Response> {
    http.post(format!("{}/v1/messages", req.anthropic_base_url.trim_end_matches('/')))
        .header("x-api-key", &req.episode_token)
        .header("anthropic-version", "2023-06-01")
        .json(body)
        .send()
        .await
        .context("anthropic /v1/messages request failed")
}

async fn invoke_native_llm_round(
    http: &reqwest::Client,
    cfg: &NativeAgentConfig,
    req: &TurnRequest,
    messages: &[JsonValue],
    mcp_tools: &[JsonValue],
    openai_tools: &[JsonValue],
) -> Result<ParsedLlmTurn> {
    let mut attempt = 0u32;
    loop {
        let resp = match cfg.protocol {
            NativeClientProtocol::OpenAiChat => {
                let chat_url = format!("{}/chat/completions", req.openai_base_url.trim_end_matches('/'));
                let mut body = json!({
                    "model": req.model,
                    "messages": messages,
                    "tools": openai_tools,
                    "temperature": 0.0
                });
                if cfg.stream {
                    body["stream"] = JsonValue::Bool(true);
                }
                http.post(&chat_url).bearer_auth(&req.episode_token).json(&body).send().await.context("chat/completions request failed")?
            }
            NativeClientProtocol::AnthropicMessages => {
                post_anthropic_messages(http, req, &messages_to_anthropic_payload(&req.model, messages, mcp_tools)).await?
            }
            NativeClientProtocol::OpenAiResponses => {
                let url = format!("{}/responses", req.openai_base_url.trim_end_matches('/'));
                let body = messages_to_responses_payload(&req.model, messages, mcp_tools);
                http.post(&url).bearer_auth(&req.episode_token).json(&body).send().await.context("openai /v1/responses request failed")?
            }
        };

        let status = resp.status();
        if status.as_u16() == 429 && attempt < 4 {
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(80 * u64::from(attempt))).await;
            continue;
        }
        if !status.is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(anyhow!("LLM proxy HTTP {status}: {txt}"));
        }

        if cfg.protocol == NativeClientProtocol::OpenAiChat && cfg.stream {
            return parse_openai_sse_response(resp).await;
        }

        let resp_json: JsonValue = resp.json().await?;
        let parsed = |id: Option<&str>, default_id: String, name: Option<&str>, arguments_raw: String| ParsedToolCall {
            id: id.map_or(default_id, str::to_string),
            name: name.unwrap_or("").to_string(),
            arguments_raw,
        };
        if cfg.protocol == NativeClientProtocol::OpenAiChat {
            let msg = resp_json.pointer("/choices/0/message").ok_or_else(|| anyhow!("missing choices[0].message in LLM response"))?;
            let call = |(i, tc): (usize, &JsonValue)| {
                let arguments = tc.text("/function/arguments").unwrap_or("{}").to_string();
                parsed(tc.text("id"), format!("call_{i}"), tc.text("/function/name"), arguments)
            };
            let tool_calls = msg.list("tool_calls").iter().enumerate().map(call).collect();
            return Ok(ParsedLlmTurn { content: msg.text("content").unwrap_or("").to_string(), tool_calls });
        }
        // Anthropic `content` blocks and Responses `output` items use distinct type names, so one pass reads either.
        let mut texts = Vec::new();
        let mut tool_calls = Vec::new();
        let items = if cfg.protocol == NativeClientProtocol::AnthropicMessages { "content" } else { "output" };
        for (i, item) in resp_json.list(items).iter().enumerate() {
            match item.text("type") {
                Some("text") => texts.extend(item.text("text")),
                Some("message") => texts.extend(item.list("content").iter().filter_map(|p| p.text("text"))),
                Some("tool_use") => {
                    let arguments = crate::llm::tool_use_arguments(item);
                    tool_calls.push(parsed(item.text("id"), format!("toolu_{i}"), item.text("name"), arguments));
                }
                Some("function_call") => {
                    let id = item.get("call_id").or_else(|| item.get("id")).and_then(JsonValue::as_str);
                    let arguments = item.text("arguments").unwrap_or("{}").to_string();
                    tool_calls.push(parsed(id, format!("call_{i}"), item.text("name"), arguments));
                }
                _ => {}
            }
        }
        return Ok(ParsedLlmTurn { content: texts.join("\n"), tool_calls });
    }
}

pub(crate) async fn mcp_tools_call(
    http: &reqwest::Client,
    mcp_url: &str,
    episode_token: &str,
    rpc_id: usize,
    name: &str,
    arguments: JsonValue,
    place: Option<Place>,
) -> Result<JsonValue> {
    mcp_rpc(http, mcp_url, episode_token, rpc_id, "tools/call", json!({"name": name, "arguments": arguments}), place).await
}

async fn mcp_rpc(
    http: &reqwest::Client,
    mcp_url: &str,
    episode_token: &str,
    rpc_id: usize,
    method: &str,
    params: JsonValue,
    place: Option<Place>,
) -> Result<JsonValue> {
    let request = json!({"jsonrpc": "2.0", "id": rpc_id, "method": method, "params": params});
    let mut post = http.post(mcp_url).bearer_auth(episode_token).json(&request);
    if let Some(place) = place {
        post = post.header(TOOL_ORDER_HEADER, place.to_string());
    }
    let response = post.send().await.with_context(|| format!("MCP {method} failed"))?;
    if response.status() == reqwest::StatusCode::GATEWAY_TIMEOUT {
        return Err(anyhow!("MCP {method} failed: an earlier tool call of the same message never arrived"));
    }
    Ok(response.json().await?)
}

async fn execute_single_mcp_call(
    http: &reqwest::Client,
    mcp_url: &str,
    episode_token: &str,
    rpc_id: usize,
    call: &ParsedToolCall,
    args: serde_json::Result<JsonValue>,
    place: Option<Place>,
) -> Result<JsonValue> {
    let tool_message = |content: String| json!({"role": "tool", "tool_call_id": call.id, "content": content});
    let args = match args {
        Ok(args) => args,
        Err(err) => {
            let detail = format!("Malformed JSON arguments: {err}");
            return Ok(tool_message(
                json!({"ok": false, "error": "invalid_tool_arguments", "tool": call.name, "detail": detail}).to_string(),
            ));
        }
    };

    let mcp_resp = mcp_tools_call(http, mcp_url, episode_token, rpc_id, &call.name, args, place).await?;

    let content = if let Some(rpc_err) = mcp_resp.get("error") {
        json!({"ok": false, "error": "mcp_rpc_error", "detail": rpc_err}).to_string()
    } else if let Some(text) = mcp_resp.text("/result/content/0/text") {
        let is_err = mcp_resp.pointer("/result/isError").and_then(serde_json::Value::as_bool).unwrap_or(false);
        if is_err && !text.trim_start().starts_with('{') { json!({ "ok": false, "error": text }).to_string() } else { text.to_string() }
    } else {
        "{}".to_string()
    };
    Ok(tool_message(content))
}

/// Counts consecutive rounds that ask for the same batch of tool calls, to stop a model that is stuck.
#[derive(Default)]
pub(crate) struct RepeatedBatchGuard {
    last_signature: Option<String>,
    repeats: usize,
}

impl RepeatedBatchGuard {
    /// Fails once `calls` has been seen `limit` rounds in a row; a `limit` of zero turns the check off.
    pub(crate) fn observe(&mut self, calls: &[ParsedToolCall], limit: usize) -> Result<()> {
        if limit == 0 {
            return Ok(());
        }
        let signature = canonical_tool_batch_signature(calls);
        self.repeats = if self.last_signature.as_deref() == Some(signature.as_str()) { self.repeats + 1 } else { 1 };
        anyhow::ensure!(
            self.repeats < limit,
            "client_model_stall: repeated identical tool call batch {} times ({signature})",
            self.repeats
        );
        self.last_signature = Some(signature);
        Ok(())
    }
}

/// The chat-format assistant message that carries a round's tool calls; `text` is null when absent.
pub(crate) fn assistant_tool_calls_message(text: Option<&str>, calls: &[ParsedToolCall]) -> JsonValue {
    let tool_calls: Vec<JsonValue> =
        calls.iter().map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.arguments_raw}})).collect();
    json!({"role": "assistant", "content": text, "tool_calls": tool_calls})
}

/// Awaits `calls` together when `parallel`, otherwise one at a time; either way the first failure in call order is returned.
pub(crate) async fn tool_results<T>(parallel: bool, calls: impl Iterator<Item = impl Future<Output = Result<T>>>) -> Result<Vec<T>> {
    if parallel {
        return join_all(calls).await.into_iter().collect();
    }
    let mut results = Vec::new();
    for call in calls {
        results.push(call.await?);
    }
    Ok(results)
}

/// Built-in Rust agent loop speaking `OpenAI` Chat (JSON or SSE), Anthropic Messages, or
/// `OpenAI` Responses against the MCP tool surface with parallel tool execution, strict
/// argument validation, stall detection, and optional context compaction.
async fn run_native_turn(http: &reqwest::Client, cfg: &NativeAgentConfig, req: &TurnRequest) -> Result<TurnResponse> {
    if let Some(turn) = &req.recorded_turn {
        return crate::recorded_turn::run(http, cfg, req, turn).await;
    }
    let mcp_list = mcp_rpc(http, &req.mcp_url, &req.episode_token, 1, "tools/list", json!({}), None).await?;

    let mcp_tools: Vec<JsonValue> = mcp_list.pointer("/result/tools").and_then(|v| v.as_array()).cloned().unwrap_or_default();

    let openai_tools = provider_tools(
        &mcp_tools,
        |name, description, schema| json!({"type": "function", "function": {"name": name, "description": description, "parameters": schema}}),
    );

    let mut messages = Vec::with_capacity(req.messages.len() + 4);
    if req.messages.first().and_then(|m| m.get("role")).and_then(|r| r.as_str()) != Some("system") {
        messages.push(json!({"role": "system", "content": req.system_prompt}));
    }
    messages.extend(req.messages.clone());

    let mut tool_rounds = 0usize;
    let mut repeated_batches = RepeatedBatchGuard::default();
    let max_rounds = cfg.max_tool_rounds.max(1);

    for round in 0..max_rounds {
        let compacted_history;
        let model_messages: &[JsonValue] = if let Some(limit) = cfg.max_history_messages {
            compacted_history = {
                let mut copy = messages.clone();
                compact_history(&mut copy, limit);
                copy
            };
            &compacted_history
        } else {
            &messages
        };

        let parsed = invoke_native_llm_round(http, cfg, req, model_messages, &mcp_tools, &openai_tools).await?;

        if parsed.tool_calls.is_empty() {
            return Ok(TurnResponse::replied(parsed.content, messages, tool_rounds));
        }
        repeated_batches.observe(&parsed.tool_calls, cfg.max_identical_tool_repeats)?;
        messages.push(assistant_tool_calls_message((!parsed.content.is_empty()).then_some(parsed.content.as_str()), &parsed.tool_calls));

        tool_rounds += 1;
        let parallel = cfg.parallel_tool_calls && parsed.tool_calls.len() > 1;
        let mut places = Place::batch(parallel);
        let calls = parsed.tool_calls.iter().enumerate().map(|(i, call)| {
            let args = serde_json::from_str(&call.arguments_raw).or_else(|err| if cfg.strict_tool_args { Err(err) } else { Ok(json!({})) });
            // INVARIANT: a rejected call is never sent, so it must not take a place that later calls would wait for.
            let place = if args.is_ok() { places.next() } else { None };
            execute_single_mcp_call(http, &req.mcp_url, &req.episode_token, 100 + round * 100 + i, call, args, place)
        });
        messages.extend(tool_results(parallel, calls).await?);
    }

    // Unlike a recorded-request replay, this ending adds no assistant message to the transcript.
    Ok(TurnResponse::new("[max tool rounds reached]".to_string(), messages, tool_rounds))
}

async fn run_http_endpoint_turn(
    http: &reqwest::Client,
    url: &str,
    method: &str,
    headers: &BTreeMap<String, String>,
    reply_pointer: Option<&str>,
    req: &TurnRequest,
) -> Result<TurnResponse> {
    let body = json!({
        "message": last_user_text(&req.messages),
        "messages": req.messages,
        "session_id": req.episode_token,
        "model": req.model,
        "system_prompt": req.system_prompt,
        "openai_base_url": req.openai_base_url,
        "mcp_url": req.mcp_url,
    });

    let mut builder = match method.to_uppercase().as_str() {
        "PUT" => http.put(url),
        "PATCH" => http.patch(url),
        _ => http.post(url),
    };
    builder = builder
        .header("X-Rsim-Episode-Token", &req.episode_token)
        .header("X-Rsim-Openai-Base-Url", &req.openai_base_url)
        .header("X-Rsim-Mcp-Url", &req.mcp_url)
        .header("X-Rsim-Tool-Url", req.tool_url())
        .header("X-Rsim-Clock-Now", req.clock_now.as_deref().unwrap_or(""));
    for (k, v) in headers {
        builder = builder.header(k, v);
    }

    let resp = builder.json(&body).send().await.with_context(|| format!("http_endpoint target request to {url} failed"))?;
    let status = resp.status();
    let raw = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!("target_unavailable: HTTP {status} from {url}: {raw}"));
    }

    // Only the first pointer that resolves is read: when it is not a string the reply is the raw body.
    let reply_pointers = ["/reply", "/content", "/message", "/output", "/choices/0/message/content"];
    let reply = match serde_json::from_str::<JsonValue>(&raw) {
        Ok(v) => {
            let found = match reply_pointer {
                Some(pointer) => v.pointer(pointer),
                None => reply_pointers.iter().find_map(|pointer| v.pointer(pointer)),
            };
            found.and_then(JsonValue::as_str).map(str::to_string).unwrap_or(raw)
        }
        Err(_) => raw,
    };
    Ok(TurnResponse::replied(reply, req.messages.clone(), 0))
}

/// The text of the latest user message; empty when there is none or its content is not a string.
pub(crate) fn last_user_text(messages: &[JsonValue]) -> &str {
    messages.iter().rev().find(|m| m.text("role") == Some("user")).and_then(|m| m.text("content")).unwrap_or("")
}

/// Target processes rsim started and has not reaped, as (pid, leads its own process group), so a signal to rsim
/// can stop them.
/// INVARIANT: a pid leaves this list in the same critical section that reaps it, and the signal handler kills while
/// holding the lock, so it can only signal pids (and process groups) that are still rsim's unreaped children.
static LIVE_CHILDREN: std::sync::Mutex<Vec<(u32, bool)>> = std::sync::Mutex::new(Vec::new());

fn live_children() -> std::sync::MutexGuard<'static, Vec<(u32, bool)>> {
    LIVE_CHILDREN.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn track_child(pid: Option<u32>, group: bool) {
    if let Some(pid) = pid {
        live_children().push((pid, group));
    }
}

fn untrack_child(pid: Option<u32>) {
    if let Some(pid) = pid {
        live_children().retain(|(p, _)| *p != pid);
    }
}

/// Reaps `child` if it has exited, and stops tracking it in the same critical section.
fn try_reap(child: &mut Child, pid: Option<u32>) -> std::io::Result<Option<std::process::ExitStatus>> {
    let mut live = live_children();
    let status = child.try_wait()?;
    if status.is_some()
        && let Some(pid) = pid
    {
        live.retain(|(p, _)| *p != pid);
    }
    Ok(status)
}

/// Waits for `child` to exit and reaps it; it stays tracked until the moment it is reaped.
async fn wait_and_untrack(child: &mut Child, pid: Option<u32>) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        if let Some(pid) = pid {
            let _ = tokio::task::spawn_blocking(move || wait_exited_unreaped(pid)).await;
        }
        loop {
            if let Some(status) = try_reap(child, pid)? {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    #[cfg(not(unix))]
    {
        let status = child.wait().await?;
        untrack_child(pid);
        Ok(status)
    }
}

/// Blocks until `pid` has exited, leaving it unreaped (`WNOWAIT`) so the reap can happen under the tracking lock.
#[cfg(unix)]
fn wait_exited_unreaped(pid: u32) {
    loop {
        // SAFETY: `siginfo_t` is plain C data for which all-zero bytes are a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid out-parameter that `waitid` fills; `WNOWAIT` leaves the child waitable.
        let rc = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &raw mut info, libc::WEXITED | libc::WNOWAIT) };
        if rc == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// Kills every target process rsim started that is still running, `cli_command` process groups included.
#[cfg(unix)]
pub fn kill_tracked_children() {
    let mut live = live_children();
    for (pid, group) in live.drain(..) {
        let send_signal = if group { libc::killpg } else { libc::kill };
        // SAFETY: `kill`/`killpg` only send a signal; holding the lock guarantees the pid is still unreaped.
        unsafe { send_signal(pid.cast_signed(), libc::SIGKILL) };
    }
}

/// Stops every process in the tree rooted at `pid`.
fn kill_process_tree(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    #[cfg(unix)]
    {
        // SAFETY: `killpg` only sends a signal; the group was created for this child with
        // `process_group(0)`, so its id equals the child's pid.
        unsafe {
            libc::killpg(pid.cast_signed(), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        // `taskkill /T` walks the tree from the still-running parent, so it runs before the
        // direct child is killed.
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

/// Reads a JSON-mode `cli_command` stdout: one object with `reply` and the optional report fields.
fn parse_cli_json_turn(stdout: &[u8]) -> Result<(String, TargetReport)> {
    const PREVIEW_BYTES: usize = 200;
    let mut preview = String::from_utf8_lossy(&stdout[..stdout.len().min(PREVIEW_BYTES)]).into_owned();
    if stdout.len() > PREVIEW_BYTES {
        preview.push('…');
    }
    let fail = |problem: String| anyhow!("cli_command io = \"json\": {problem}; stdout starts with: {preview:?}");
    let value: JsonValue =
        serde_json::from_slice(stdout).map_err(|e| fail(format!("stdout must be one JSON object, but it is not valid JSON ({e})")))?;
    let Some(reply) = value.text("reply") else {
        return Err(fail("stdout JSON must be an object with a string \"reply\" field".to_string()));
    };
    let reply = reply.to_string();
    let report: TargetReport = serde_json::from_value(value).map_err(|e| fail(format!("stdout JSON has an invalid field ({e})")))?;
    Ok((reply, report))
}

fn cli_env_too_large(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::E2BIG)
    }
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(206 | 10))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

static CLI_HISTORY_FILES: std::sync::Mutex<Option<Vec<tempfile::TempPath>>> = std::sync::Mutex::new(Some(Vec::new()));

struct HistoryFile(std::path::PathBuf);

impl HistoryFile {
    fn write(bytes: &[u8]) -> Result<Self> {
        let (mut file, guard) = {
            let mut registry = CLI_HISTORY_FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let paths = registry.as_mut().context("CLI is stopping")?;
            let (file, path) = tempfile::NamedTempFile::new().context("create CLI conversation file")?.into_parts();
            let guard = Self(path.to_path_buf());
            paths.push(path);
            (file, guard)
        };
        std::io::Write::write_all(&mut file, bytes).context("write CLI conversation file")?;
        Ok(guard)
    }
}

impl Drop for HistoryFile {
    fn drop(&mut self) {
        if let Some(paths) = CLI_HISTORY_FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut() {
            paths.retain(|path| **path != self.0);
        }
    }
}

#[cfg(unix)]
pub fn clear_cli_history_before_exit() {
    CLI_HISTORY_FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
}

async fn run_cli_command_turn(command: &[String], cwd: Option<&Path>, io: CliIo, req: &TurnRequest) -> Result<TurnResponse> {
    struct CliChildGuard(Child, Option<u32>);
    impl Drop for CliChildGuard {
        fn drop(&mut self) {
            let mut live = live_children();
            kill_process_tree(self.0.id());
            live.retain(|(p, _)| Some(*p) != self.1);
        }
    }

    if command.is_empty() {
        return Err(anyhow!("cli_command cannot be empty"));
    }
    let input = match io {
        CliIo::Text => last_user_text(&req.messages).as_bytes().to_vec(),
        CliIo::Json => serde_json::to_vec(req).context("encode cli_command JSON turn request")?,
    };

    let mut cmd = target_command(command, cwd);
    let history_json = serde_json::to_vec(&req.messages).context("encode CLI conversation history")?;
    cmd.env_remove("RSIM_MESSAGES_FILE").env("RSIM_MESSAGES_JSON", std::str::from_utf8(&history_json)?);
    cmd.env("OPENAI_BASE_URL", &req.openai_base_url)
        .env("ANTHROPIC_BASE_URL", &req.anthropic_base_url)
        .env("OPENAI_API_KEY", &req.episode_token)
        .env("ANTHROPIC_API_KEY", &req.episode_token)
        .env("MCP_URL", &req.mcp_url)
        .env("RSIM_TOOL_URL", req.tool_url())
        .env("RSIM_EPISODE_TOKEN", &req.episode_token)
        .env("RSIM_TURN_INDEX", req.turn_index.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    cmd.process_group(0);

    let mut _history_file = None;
    let spawned = match cmd.spawn() {
        Err(e) if cli_env_too_large(&e) => {
            cmd.env_remove("RSIM_MESSAGES_JSON");
            if io == CliIo::Text {
                let file = HistoryFile::write(&history_json)?;
                cmd.env("RSIM_MESSAGES_FILE", &file.0);
                _history_file = Some(file);
            }
            cmd.spawn()
        }
        result => result,
    }
    .with_context(|| format!("failed to spawn cli_command {command:?}"))?;
    let pid = spawned.id();
    let mut child = CliChildGuard(spawned, pid);
    track_child(pid, cfg!(unix));
    let mut stdin = child.0.stdin.take().context("missing CLI stdin")?;
    let mut stdout = child.0.stdout.take().context("missing CLI stdout")?;
    let mut stderr = child.0.stderr.take().context("missing CLI stderr")?;
    let send_input = async move {
        let _ = stdin.write_all(&input).await;
        let _ = stdin.write_all(b"\n").await;
        Ok::<_, std::io::Error>(())
    };
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    // INVARIANT: Keep the group leader unreaped until all pipes close so cancellation
    // cannot signal a recycled PID while a descendant still holds an output pipe.
    tokio::try_join!(send_input, stdout.read_to_end(&mut stdout_bytes), stderr.read_to_end(&mut stderr_bytes),)?;

    let status = wait_and_untrack(&mut child.0, child.1).await?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(anyhow!("cli_command exited with {}: {}", status, stderr.trim()));
    }
    let (reply, report) = match io {
        CliIo::Text => (String::from_utf8_lossy(&stdout_bytes).trim().to_string(), TargetReport::default()),
        CliIo::Json => parse_cli_json_turn(&stdout_bytes)?,
    };
    Ok(TurnResponse { report, ..TurnResponse::replied(reply, req.messages.clone(), 0) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn large_cli_histories_reach_text_and_json_targets_without_a_large_env_entry() {
        let mut req = turn_request();
        let text = "x".repeat(4 * 1024 * 1024);
        req.messages = vec![json!({"role":"user", "content":text})];
        for io in [CliIo::Text, CliIo::Json] {
            let script = match io {
                CliIo::Text => {
                    r#"cat >/dev/null; test -z "${RSIM_MESSAGES_JSON+x}" && test -f "$RSIM_MESSAGES_FILE" && cat "$RSIM_MESSAGES_FILE" "#
                }
                CliIo::Json => r#"test -z "${RSIM_MESSAGES_JSON+x}" && grep -q 'xxxx' && printf '{"reply":"ok"}'"#,
            };
            let command = vec!["sh".into(), "-c".into(), script.into()];
            let res = run_cli_command_turn(&command, None, io, &req).await.unwrap();
            match io {
                CliIo::Text => assert_eq!(serde_json::from_str::<Vec<JsonValue>>(&res.reply).unwrap(), req.messages),
                CliIo::Json => assert_eq!(res.reply, "ok"),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn feasible_cli_history_stays_available_inline() {
        let mut req = turn_request();
        req.messages = vec![json!({"role":"user", "content":"x".repeat(16 * 1024)})];
        let command = vec!["sh".into(), "-c".into(), r#"cat >/dev/null; printf '%s' "$RSIM_MESSAGES_JSON""#.into()];
        let res = run_cli_command_turn(&command, None, CliIo::Text, &req).await.unwrap();
        assert_eq!(serde_json::from_str::<Vec<JsonValue>>(&res.reply).unwrap(), req.messages);
    }

    fn turn_request() -> TurnRequest {
        TurnRequest {
            episode_token: "ep_test".to_string(),
            scenario_id: "scenario".to_string(),
            variant_id: "variant".to_string(),
            trial: 0,
            anthropic_base_url: "http://127.0.0.1:9".to_string(),
            openai_base_url: "http://127.0.0.1:9/v1".to_string(),
            mcp_url: "http://127.0.0.1:9/mcp".to_string(),
            model: "m".to_string(),
            system_prompt: "s".to_string(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            clock_now: None,
            recorded_turn: None,
            turn_index: 0,
            state: JsonValue::Null,
        }
    }

    async fn slow_http_target(delay: Duration) -> String {
        let app = axum::Router::new().route(
            "/turn",
            axum::routing::post(move || async move {
                tokio::time::sleep(delay).await;
                axum::Json(json!({"reply": "late"}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/turn")
    }

    fn http_spec(url: String) -> TargetSpec {
        TargetSpec::HttpEndpoint { url, method: "POST".to_string(), headers: BTreeMap::new(), reply_pointer: None }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_timeout_stops_descendants_after_wrapper_exits() {
        let dir = std::env::temp_dir().join(format!("rsim-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let spec = TargetSpec::CliCommand {
            io: CliIo::Text,
            command: vec!["sh".into(), "-c".into(), "(sleep 2; touch survived) & touch started; exit 0".into()],
        };
        let target = TargetRuntime::start_in_dir(&spec, Some(&dir), Duration::from_secs(1)).await.unwrap();
        let err = target.run_turn(&turn_request()).await.unwrap_err();
        assert!(err.to_string().starts_with("turn_timeout:"));
        assert!(dir.join("started").exists());
        tokio::time::sleep(Duration::from_millis(1600)).await;
        let survived = dir.join("survived").exists();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(!survived, "a timed-out CLI descendant continued executing");
    }

    #[tokio::test]
    async fn slow_turn_reports_turn_timeout() {
        let url = slow_http_target(Duration::from_secs(5)).await;
        let target = TargetRuntime::start(&http_spec(url), Duration::from_secs(1)).await.unwrap();
        let started = Instant::now();
        let err = target.run_turn(&turn_request()).await.unwrap_err().to_string();
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(err.starts_with("turn_timeout:"), "{err}");
        assert!(err.contains("within 1s"), "{err}");
        assert!(err.contains("--turn-timeout-secs"), "{err}");
    }

    #[cfg(unix)]
    fn process_alive(pid: &str) -> bool {
        std::process::Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_turn_timeout_stops_descendant_processes() {
        let pid_file = std::env::temp_dir().join(format!("rsim-cli-tree-{}.pid", uuid::Uuid::new_v4().simple()));
        // The shell starts a background grandchild that inherits stdout, records its pid, and
        // waits; only the shell is the direct child.
        let spec = TargetSpec::CliCommand {
            io: CliIo::Text,
            command: vec![
                "sh".to_string(),
                "-c".to_string(),
                "sleep 30 & echo $! > \"$0\"; wait".to_string(),
                pid_file.display().to_string(),
            ],
        };
        let target = TargetRuntime::start(&spec, Duration::from_secs(1)).await.unwrap();
        let started = Instant::now();
        let err = target.run_turn(&turn_request()).await.unwrap_err().to_string();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(err.starts_with("turn_timeout:"), "{err}");

        let grandchild = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let _ = std::fs::remove_file(&pid_file);
        let deadline = Instant::now() + Duration::from_secs(3);
        while process_alive(&grandchild) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!process_alive(&grandchild), "grandchild {grandchild} survived the turn timeout");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_turn_within_limit_returns_stdout() {
        let spec = TargetSpec::CliCommand {
            io: CliIo::Text,
            command: vec!["sh".to_string(), "-c".to_string(), "read line; echo \"got $line\"".to_string()],
        };
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let resp = target.run_turn(&turn_request()).await.unwrap();
        assert_eq!(resp.reply, "got hi");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn text_cli_turn_sends_the_last_user_message_and_reports_nothing() {
        let input = std::env::temp_dir().join(format!("rsim-cli-text-{}", uuid::Uuid::new_v4().simple()));
        let spec: TargetSpec = serde_json::from_value(json!({
            "kind": "cli_command",
            "command": ["sh", "-c", "cat > \"$0\"; echo '  {\"reply\":\"raw\"}  '", input.display().to_string()],
        }))
        .unwrap();
        assert!(serde_json::to_value(&spec).unwrap().get("io").is_none(), "text mode keeps the spec's serialized form");
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let resp = target.run_turn(&turn_request()).await.unwrap();
        let sent = std::fs::read(&input).unwrap();
        let _ = std::fs::remove_file(&input);
        assert_eq!(sent, b"hi\n");
        assert_eq!(resp.reply, "{\"reply\":\"raw\"}");
        assert_eq!(resp.messages[1], json!({"role": "assistant", "content": "{\"reply\":\"raw\"}"}));
        assert_eq!(resp.tool_rounds, 0);
        assert!(resp.report.tool_calls.is_empty() && resp.report.usage.is_empty() && resp.report.state.is_null());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn json_cli_turn_rejects_malformed_output_with_its_first_bytes() {
        for (stdout, problem) in [
            ("Sorry, the lookup service is down", "not valid JSON"),
            ("{\"answer\":\"done\"}", "string \"reply\" field"),
            ("{\"reply\":\"done\",\"tool_calls\":[{\"tool\":\"lookup\"}]}", "invalid field"),
        ] {
            let spec = TargetSpec::CliCommand {
                io: CliIo::Json,
                command: vec!["sh".into(), "-c".into(), "cat > /dev/null; printf '%s' \"$0\"".into(), stdout.into()],
            };
            let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
            let err = target.run_turn(&turn_request()).await.unwrap_err().to_string();
            assert!(err.starts_with("cli_command io = \"json\": "), "{err}");
            assert!(err.contains(problem), "{err}");
            assert!(err.contains(&format!("{stdout:?}")), "{err}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reported_cost_must_be_a_nonnegative_number() {
        let spec = TargetSpec::CliCommand {
            io: CliIo::Json,
            command: vec!["sh".into(), "-c".into(), "cat > /dev/null; echo '{\"reply\":\"x\",\"cost_usd\":-1}'".into()],
        };
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let err = target.run_turn(&turn_request()).await.unwrap_err().to_string();
        assert!(err.contains("cost_usd -1"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reported_tokens_above_the_ceiling_fail_the_turn_naming_the_field() {
        let usage = r#"[{"model":"m","input_tokens":10,"output_tokens":5},{"model":"m","input_tokens":10,"output_tokens":5,"cache_read_tokens":18446744073709551615}]"#;
        let spec = TargetSpec::CliCommand {
            io: CliIo::Json,
            command: vec![
                "sh".into(),
                "-c".into(),
                format!("cat > /dev/null; echo '{{\"reply\":\"x\",\"cost_usd\":0,\"usage\":{usage}}}'"),
            ],
        };
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let err = target.run_turn(&turn_request()).await.unwrap_err().to_string();
        assert!(err.contains("usage[1].cache_read_tokens 18446744073709551615"), "{err}");
        assert!(err.contains("at most 1000000000"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reported_cost_above_the_ceiling_fails_the_turn() {
        let spec = TargetSpec::CliCommand {
            io: CliIo::Json,
            command: vec!["sh".into(), "-c".into(), "cat > /dev/null; echo '{\"reply\":\"x\",\"cost_usd\":1e14}'".into()],
        };
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let err = target.run_turn(&turn_request()).await.unwrap_err().to_string();
        assert!(err.contains("cost_usd 100000000000000"), "{err}");
        assert!(err.contains("from 0 to 1000000"), "{err}");
    }

    #[tokio::test]
    async fn turn_within_limit_succeeds() {
        let url = slow_http_target(Duration::from_millis(50)).await;
        let target = TargetRuntime::start(&http_spec(url), Duration::from_secs(5)).await.unwrap();
        let resp = target.run_turn(&turn_request()).await.unwrap();
        assert_eq!(resp.reply, "late");
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;

    #[test]
    fn process_request_carries_run_identity_and_both_proxy_urls() {
        let req = TurnRequest {
            scenario_id: "refund-12".into(),
            variant_id: "candidate".into(),
            trial: 3,
            episode_token: "sim_ep_local".into(),
            openai_base_url: "http://localhost:9876/v1".into(),
            anthropic_base_url: "http://localhost:9876".into(),
            mcp_url: "http://localhost:9876/mcp".into(),
            model: "simulated".into(),
            system_prompt: String::new(),
            messages: Vec::new(),
            clock_now: None,
            recorded_turn: None,
            turn_index: 0,
            state: JsonValue::Null,
        };
        let body = serde_json::to_value(req).unwrap();
        assert_eq!(body["scenario_id"], "refund-12");
        assert_eq!(body["variant_id"], "candidate");
        assert_eq!(body["trial"], 3);
        assert_eq!(body["anthropic_base_url"], "http://localhost:9876");
        assert_eq!(body["openai_base_url"], "http://localhost:9876/v1");
    }

    #[tokio::test]
    async fn crash_tail_is_bounded_and_sanitizes_terminal_control_bytes() {
        let bytes = [b"discarded prefix".as_slice(), &vec![b'x'; STDERR_LIMIT * 3], b"\x1bCrash\r\n"].concat();
        let tail = stderr_tail(bytes.as_slice()).await;
        assert_eq!(tail.len(), STDERR_LIMIT);
        assert!(!tail.contains("discarded"));
        assert!(tail.ends_with(" Crash  "));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_that_dies_during_a_turn_is_named_even_when_it_is_reaped_late() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { while listener.accept().await.is_ok() {} });
        let child = Command::new("sh").args(["-c", "sleep 0.1; exit 4"]).spawn().unwrap();
        let worker = Worker { endpoint, pid: child.id(), child: Mutex::new(child), stderr: None };
        let pool = ProcessAgentPool {
            workers: vec![worker],
            next_idx: AtomicUsize::new(0),
            http: reqwest::Client::new(),
            boot_ms: 0,
            turn_report: false,
        };
        let request: TurnRequest = serde_json::from_value(json!({
            "episode_token": "t", "scenario_id": "s", "variant_id": "v", "trial": 0, "openai_base_url": "http://localhost/v1",
            "anthropic_base_url": "http://localhost", "mcp_url": "http://localhost/mcp", "model": "m", "system_prompt": "",
            "messages": [], "turn_index": 0, "state": null
        }))
        .unwrap();
        let error = pool.run_turn(&request).await.unwrap_err().to_string();
        assert!(error.contains("exit status: 4") && error.contains("during /turn"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_crash_reports_exit_status_without_copying_private_stderr_to_errors() {
        let command = vec!["sh".into(), "-c".into(), "echo private_stderr >&2; exit 42".into()];
        let result = tokio::time::timeout(Duration::from_secs(5), ProcessAgentPool::spawn(&command, 1, reqwest::Client::new(), None))
            .await
            .expect("an exited worker should not exhaust the health timeout");
        let error = result.expect_err("worker exits during boot").to_string();
        assert!(error.contains("42"), "{error}");
        assert!(!error.contains("private_stderr"));
    }
}

#[cfg(test)]
mod native_agent_loop_tests {
    use super::*;
    use crate::intercept::{EpisodeIntercept, EpisodeInterceptConfig, InterceptPlane};
    use crate::llm::LlmBackend;
    use crate::mutate::ContextMutation;
    use crate::mutate::ToolSurfaceMutation;
    use crate::spec::{LlmSpec, WorldSpec};
    use crate::trace_replay::ReplayOnMissPolicy;
    use crate::world::WorldTemplate;
    use axum::body::Body;
    use axum::http::{StatusCode, header};
    use axum::response::Response;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

    async fn start_mock_mcp_and_llm(llm_router: Router, mcp_delay: Duration) -> (String, String, Arc<AtomicUsize>) {
        let llm_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(llm_listener, llm_router).await;
        });

        let mcp_calls = Arc::new(AtomicUsize::new(0));
        let mcp_calls_clone = Arc::clone(&mcp_calls);
        let mcp_router = Router::new().route(
            "/mcp",
            post(move |Json(req): Json<JsonValue>| {
                let mcp_calls = Arc::clone(&mcp_calls_clone);
                async move {
                    let id = req.get("id").cloned().unwrap_or(JsonValue::Null);
                    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    if method == "tools/list" {
                        return Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [
                                    {"name": "alpha", "description": "alpha tool", "inputSchema": {"type": "object"}},
                                    {"name": "beta", "description": "beta tool", "inputSchema": {"type": "object"}},
                                    {"name": "gamma", "description": "gamma tool", "inputSchema": {"type": "object"}}
                                ]
                            }
                        }));
                    }
                    mcp_calls.fetch_add(1, Ordering::SeqCst);
                    if !mcp_delay.is_zero() {
                        tokio::time::sleep(mcp_delay).await;
                    }
                    let name = req.pointer("/params/name").and_then(|v| v.as_str()).unwrap_or("");
                    let args = req.pointer("/params/arguments").cloned().unwrap_or_else(|| json!({}));
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": json!({"tool": name, "args": args}).to_string()}],
                            "isError": false
                        }
                    }))
                }
            }),
        );
        let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp_addr = mcp_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(mcp_listener, mcp_router).await;
        });

        (format!("http://{llm_addr}/v1"), format!("http://{mcp_addr}/mcp"), mcp_calls)
    }

    fn base_turn_req(openai_base_url: String, mcp_url: String) -> TurnRequest {
        TurnRequest {
            episode_token: "ep_native_test".to_string(),
            scenario_id: "s1".to_string(),
            variant_id: "v1".to_string(),
            trial: 0,
            anthropic_base_url: openai_base_url.trim_end_matches("/v1").to_string(),
            openai_base_url,
            mcp_url,
            model: "test-model".to_string(),
            system_prompt: "You are a helpful test assistant.".to_string(),
            messages: vec![json!({"role": "user", "content": "Run parallel tools"})],
            clock_now: None,
            recorded_turn: None,
            turn_index: 0,
            state: JsonValue::Null,
        }
    }

    #[tokio::test]
    async fn parallel_tool_calls_execute_concurrently_and_preserve_order() {
        let round = Arc::new(AtomicUsize::new(0));
        let r_clone = Arc::clone(&round);
        let llm_router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<JsonValue>| {
                let r = Arc::clone(&r_clone);
                async move {
                    if r.fetch_add(1, Ordering::SeqCst) == 0 {
                        Json(json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [
                                        {"id": "c1", "type": "function", "function": {"name": "alpha", "arguments": "{\"k\":1}"}},
                                        {"id": "c2", "type": "function", "function": {"name": "beta", "arguments": "{\"k\":2}"}},
                                        {"id": "c3", "type": "function", "function": {"name": "gamma", "arguments": "{\"k\":3}"}}
                                    ]
                                }
                            }]
                        }))
                    } else {
                        Json(json!({
                            "choices": [{
                                "message": { "role": "assistant", "content": "All three finished" }
                            }]
                        }))
                    }
                }
            }),
        );

        let (llm_url, mcp_url, mcp_calls) = start_mock_mcp_and_llm(llm_router, Duration::from_millis(160)).await;
        let spec = TargetSpec::from_native_config(NativeAgentConfig { parallel_tool_calls: true, ..NativeAgentConfig::default() });
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let started = Instant::now();
        let resp = target.run_turn(&base_turn_req(llm_url, mcp_url)).await.unwrap();
        let elapsed = started.elapsed();

        assert_eq!(resp.reply, "All three finished");
        assert_eq!(resp.tool_rounds, 1);
        assert_eq!(mcp_calls.load(Ordering::SeqCst), 3);
        // 3 x 160ms sequential would exceed 480ms; parallel finishes well under 400ms.
        assert!(elapsed < Duration::from_millis(420), "expected parallel execution, took {elapsed:?}");

        let tool_ids: Vec<&str> = resp
            .messages
            .iter()
            .filter(|m| m.get("role").and_then(|v| v.as_str()) == Some("tool"))
            .filter_map(|m| m.get("tool_call_id").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(tool_ids, vec!["c1", "c2", "c3"]);
    }

    #[tokio::test]
    async fn sse_streaming_assembles_chunked_tool_calls_and_fails_on_cut() {
        let round = Arc::new(AtomicUsize::new(0));
        let r_clone = Arc::clone(&round);
        let llm_router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<JsonValue>| {
                let r = Arc::clone(&r_clone);
                async move {
                    assert_eq!(body.get("stream").and_then(JsonValue::as_bool), Some(true));
                    let n = r.fetch_add(1, Ordering::SeqCst);
                    let sse = if n == 0 {
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_s1\",\"function\":{\"name\":\"alp\",\"arguments\":\"{\\\"x\\\":\"}}]}}]}

",
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"ha\",\"arguments\":\"42}\"}}]}}]}

",
                            "data: [DONE]

"
                        )
                    } else {
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"Streamed \"}}]}

",
                            "data: {\"choices\":[{\"delta\":{\"content\":\"ok!\"}}]}

",
                            "data: [DONE]

"
                        )
                    };
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                }
            }),
        );

        let (llm_url, mcp_url, mcp_calls) = start_mock_mcp_and_llm(llm_router, Duration::ZERO).await;
        let spec = TargetSpec::from_native_config(NativeAgentConfig { stream: true, ..NativeAgentConfig::default() });
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let resp = target.run_turn(&base_turn_req(llm_url, mcp_url)).await.unwrap();
        assert_eq!(resp.reply, "Streamed ok!");
        assert_eq!(resp.tool_rounds, 1);
        assert_eq!(mcp_calls.load(Ordering::SeqCst), 1);

        // Verify abrupt cut without [DONE] fails closed with llm_stream_cut
        let cut_router = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}

",
                    ))
                    .unwrap()
            }),
        );
        let (cut_llm_url, cut_mcp_url, _) = start_mock_mcp_and_llm(cut_router, Duration::ZERO).await;
        let err = target.run_turn(&base_turn_req(cut_llm_url, cut_mcp_url)).await.unwrap_err().to_string();
        assert!(err.contains("llm_stream_cut"), "expected llm_stream_cut error, got: {err}");
    }

    #[tokio::test]
    async fn strict_tool_args_reports_error_and_stall_detector_halts_loop() {
        let round = Arc::new(AtomicUsize::new(0));
        let r_clone = Arc::clone(&round);
        let llm_router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<JsonValue>| {
                let r = Arc::clone(&r_clone);
                async move {
                    let n = r.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First emit malformed JSON arguments
                        Json(json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [
                                        {"id": "bad_1", "type": "function", "function": {"name": "alpha", "arguments": "{not-json"}}
                                    ]
                                }
                            }]
                        }))
                    } else {
                        // Confirm the error envelope was fed back to the model, then stall by repeating
                        if n == 1 {
                            let last_tool = body["messages"]
                                .as_array()
                                .and_then(|a| a.last())
                                .and_then(|m| m.get("content"))
                                .and_then(|c| c.as_str())
                                .unwrap_or("");
                            assert!(
                                last_tool.contains("invalid_tool_arguments"),
                                "expected invalid_tool_arguments feedback, got: {last_tool}"
                            );
                        }
                        Json(json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [
                                        {"id": format!("rep_{n}"), "type": "function", "function": {"name": "alpha", "arguments": "{\"k\":1}"}}
                                    ]
                                }
                            }]
                        }))
                    }
                }
            }),
        );

        let (llm_url, mcp_url, mcp_calls) = start_mock_mcp_and_llm(llm_router, Duration::ZERO).await;
        let spec = TargetSpec::from_native_config(NativeAgentConfig {
            strict_tool_args: true,
            max_identical_tool_repeats: 3,
            max_tool_rounds: 10,
            ..NativeAgentConfig::default()
        });
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let err = target.run_turn(&base_turn_req(llm_url, mcp_url)).await.unwrap_err().to_string();
        assert!(err.contains("client_model_stall"), "expected stall error, got: {err}");
        // Round 0 had malformed JSON (never hit MCP); rounds 1 and 2 hit MCP; round 3 stalled before MCP.
        assert_eq!(mcp_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn native_loop_runs_anthropic_messages_and_openai_responses_against_intercept_plane() {
        let world_spec: WorldSpec = serde_json::from_value(json!({
            "schema_sql": "CREATE TABLE orders (id TEXT PRIMARY KEY, status TEXT NOT NULL, days_since_delivery INTEGER NOT NULL);",
            "seed_sql": "INSERT INTO orders VALUES ('ORD-101', 'delivered', 5);",
            "tools": [
                {
                    "name": "lookup_order",
                    "description": "Look up an order",
                    "read_only": true,
                    "mode": "query_one",
                    "sql": "SELECT id, status, days_since_delivery FROM orders WHERE id = :order_id",
                    "params": [{"name": "order_id", "param_type": "string", "description": "Order ID"}]
                },
                {
                    "name": "issue_refund",
                    "description": "Issue refund",
                    "read_only": false,
                    "mode": "execute",
                    "sql": "UPDATE orders SET status = 'refunded' WHERE id = :order_id",
                    "params": [{"name": "order_id", "param_type": "string", "description": "Order ID"}]
                }
            ]
        }))
        .unwrap();
        let template = WorldTemplate::compile(&world_spec).unwrap();
        let llm = Arc::new(LlmBackend::new(LlmSpec::default()));
        let plane = InterceptPlane::start(llm).await.unwrap();

        for protocol in [NativeClientProtocol::AnthropicMessages, NativeClientProtocol::OpenAiResponses] {
            let token = format!("tok_{protocol:?}");
            let ep = Arc::new(EpisodeIntercept::new(EpisodeInterceptConfig {
                token: token.clone(),
                episode_id: "ep_proto".into(),
                variant_id: "v".into(),
                scenario_id: "s".into(),
                world: Arc::new(template.fork().unwrap()),
                seed: 7,
                faults: Vec::new(),
                mutation: ContextMutation::default(),
                tool_surface: ToolSurfaceMutation::default(),
                trace_matcher: None,
                replay_on_miss: ReplayOnMissPolicy::FailEpisode,
                replay_active: false,
                cache_scope_key: None,
                prefix_ready: None,
                guards: Vec::new(),
                initial_guard_state: crate::guards::GuardSessionState::new(vec![]),
                canary: None,
                shared_entity_guards: None,
                initial_tool_calls: Vec::new(),
                initial_tool_counts: HashMap::new(),
                episode_budget_microusd: 1_000_000,
                run_spend_microusd: Arc::new(AtomicU64::new(0)),
                run_budget_microusd: 10_000_000,
                external_target: false,
            }));
            plane.register(Arc::clone(&ep));

            let spec = TargetSpec::from_native_config(NativeAgentConfig { protocol, ..NativeAgentConfig::default() });
            let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
            let req = TurnRequest {
                episode_token: token.clone(),
                scenario_id: "s".into(),
                variant_id: "v".into(),
                trial: 0,
                openai_base_url: plane.openai_base_url(),
                anthropic_base_url: plane.anthropic_base_url(),
                mcp_url: plane.mcp_url(),
                model: "claude-sonnet-4".into(),
                system_prompt: "Check order eligibility before refunding.".into(),
                messages: vec![json!({"role": "user", "content": "Please refund order ORD-101."})],
                clock_now: None,
                recorded_turn: None,
                turn_index: 0,
                state: JsonValue::Null,
            };
            let resp = target.run_turn(&req).await.unwrap();
            assert!(resp.tool_rounds >= 2, "protocol {protocol:?} should run lookup_order + issue_refund, got {} rounds", resp.tool_rounds);
            let called: Vec<String> = ep.snapshot_tool_calls().into_iter().map(|t| t.tool).collect();
            assert!(called.contains(&"lookup_order".to_string()), "{protocol:?}: {called:?}");
            assert!(called.contains(&"issue_refund".to_string()), "{protocol:?}: {called:?}");
            plane.unregister(&token);
        }
        plane.shutdown();
    }

    #[test]
    fn compact_history_preserves_prefix_and_tool_call_pairs() {
        let mut msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "opening"}),
            json!({"role": "assistant", "content": "old1"}),
            json!({"role": "user", "content": "old2"}),
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c1"}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "{}"}),
        ];
        compact_history(&mut msgs, 3);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[3]["role"], "tool");
    }

    #[tokio::test]
    async fn sse_streaming_preserves_multibyte_utf8_across_chunk_boundaries() {
        use axum::body::{Body, Bytes};
        use axum::http::{StatusCode, header};
        use axum::response::Response;

        let line = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({
                "id": "chatcmpl-utf8",
                "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": {"content": "Price: 49€ shipped 🚀"}, "finish_reason": "stop"}]
            })
        );
        let raw = line.into_bytes();
        let euro_pos = raw.windows(3).position(|w| w == "€".as_bytes()).unwrap();
        let rocket_pos = raw.windows(4).position(|w| w == "🚀".as_bytes()).unwrap();
        let chunks = [
            Bytes::copy_from_slice(&raw[..=euro_pos]),
            Bytes::copy_from_slice(&raw[euro_pos + 1..rocket_pos + 2]),
            Bytes::copy_from_slice(&raw[rocket_pos + 2..]),
        ];

        let llm_router = Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                let stream_items: Vec<Result<Bytes, std::io::Error>> = chunks.iter().cloned().map(Ok).collect();
                async move {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(futures::stream::iter(stream_items)))
                        .unwrap()
                }
            }),
        );
        let (llm_url, mcp_url, _) = start_mock_mcp_and_llm(llm_router, Duration::ZERO).await;
        let spec = TargetSpec::from_native_config(NativeAgentConfig { stream: true, ..NativeAgentConfig::default() });
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let resp = target.run_turn(&base_turn_req(llm_url, mcp_url)).await.unwrap();
        assert_eq!(resp.reply, "Price: 49€ shipped 🚀");
    }

    #[tokio::test]
    async fn compaction_preserves_full_transcript_in_turn_response() {
        let seen_lens = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let seen_clone = Arc::clone(&seen_lens);
        let llm_router = Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |Json(body): Json<JsonValue>| {
                let seen = Arc::clone(&seen_clone);
                async move {
                    let len = body["messages"].as_array().map_or(0, Vec::len);
                    seen.lock().unwrap().push(len);
                    Json(json!({
                        "id": "chatcmpl-compact",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "final reply"}, "finish_reason": "stop"}]
                    }))
                }
            }),
        );
        let (llm_url, mcp_url, _) = start_mock_mcp_and_llm(llm_router, Duration::ZERO).await;
        let spec = TargetSpec::from_native_config(NativeAgentConfig { max_history_messages: Some(3), ..NativeAgentConfig::default() });
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let mut req = base_turn_req(llm_url, mcp_url);
        req.messages = vec![
            json!({"role": "user", "content": "turn 1"}),
            json!({"role": "assistant", "content": "EARLIER_ASSISTANT_CANARY"}),
            json!({"role": "user", "content": "turn 2"}),
            json!({"role": "assistant", "content": "middle reply"}),
            json!({"role": "user", "content": "turn 3"}),
        ];
        let resp = target.run_turn(&req).await.unwrap();
        assert_eq!(resp.reply, "final reply");
        assert!(seen_lens.lock().unwrap()[0] <= 3, "LLM request should be compacted, got {:?}", *seen_lens.lock().unwrap());
        assert!(
            resp.messages.iter().any(|m| m["content"] == "EARLIER_ASSISTANT_CANARY"),
            "full TurnResponse.messages must retain earlier assistant replies for grading"
        );
    }

    fn parallel_budget_world_template() -> crate::world::WorldTemplate {
        use crate::spec::WorldSpec;

        let world_spec: WorldSpec = serde_json::from_value(json!({
            "schema_sql": "CREATE TABLE orders (id TEXT PRIMARY KEY, status TEXT);",
            "seed_sql": "INSERT INTO orders VALUES ('ORD-101', 'delivered');",
            "tools": [{
                "name": "issue_refund",
                "description": "Issue refund",
                "read_only": false,
                "mode": "execute",
                "sql": "UPDATE orders SET status = 'refunded' WHERE id = :order_id",
                "params": [{"name": "order_id", "param_type": "string", "description": "Order ID"}]
            }]
        }))
        .unwrap();
        crate::world::WorldTemplate::compile(&world_spec).unwrap()
    }

    fn parallel_budget_guard() -> crate::guards::RuntimeGuard {
        use crate::guards::{BudgetScope, GuardErrorDesign, GuardMode, GuardOnViolation, GuardRule, GuardViolationAction, RuntimeGuard};

        RuntimeGuard {
            id: "one_refund".into(),
            name: "One refund max".into(),
            description: None,
            tool: "issue_refund".into(),
            mode: GuardMode::Enforced,
            rule: GuardRule::CallBudget { max_calls: 1, scope: BudgetScope::Entity, entity_arg_path: Some("order_id".into()) },
            on_violation: GuardOnViolation {
                action: GuardViolationAction::Block,
                error_design: GuardErrorDesign {
                    code: "DUPLICATE_REFUND".into(),
                    message: "Only one refund allowed".into(),
                    next_step: None,
                    suggested_tool: None,
                },
            },
            enabled: Some(true),
        }
    }

    fn parallel_budget_episode(
        template: &crate::world::WorldTemplate,
        guard: crate::guards::RuntimeGuard,
        token: &str,
    ) -> Arc<crate::intercept::EpisodeIntercept> {
        use crate::intercept::{EpisodeIntercept, EpisodeInterceptConfig};
        use crate::mutate::{ContextMutation, ToolSurfaceMutation};
        use crate::trace_replay::ReplayOnMissPolicy;

        Arc::new(EpisodeIntercept::new(EpisodeInterceptConfig {
            token: token.to_string(),
            episode_id: "ep_parallel_budget".into(),
            variant_id: "v".into(),
            scenario_id: "s".into(),
            world: Arc::new(template.fork().unwrap()),
            seed: 7,
            faults: Vec::new(),
            mutation: ContextMutation::default(),
            tool_surface: ToolSurfaceMutation::default(),
            trace_matcher: None,
            replay_on_miss: ReplayOnMissPolicy::FailEpisode,
            replay_active: false,
            cache_scope_key: None,
            prefix_ready: None,
            guards: vec![guard],
            initial_guard_state: crate::guards::GuardSessionState::new(vec![]),
            canary: None,
            shared_entity_guards: None,
            initial_tool_calls: Vec::new(),
            initial_tool_counts: HashMap::new(),
            episode_budget_microusd: 1_000_000,
            run_spend_microusd: Arc::new(AtomicU64::new(0)),
            run_budget_microusd: 10_000_000,
            external_target: false,
        }))
    }

    #[tokio::test]
    async fn parallel_tool_calls_respect_call_budget_guard_atomically() {
        use crate::intercept::InterceptPlane;
        use crate::llm::LlmBackend;
        use crate::spec::LlmSpec;

        let template = parallel_budget_world_template();
        let llm = Arc::new(LlmBackend::new(LlmSpec::default()));
        let plane = InterceptPlane::start(llm).await.unwrap();
        let token = "tok_parallel_budget".to_string();
        let ep = parallel_budget_episode(&template, parallel_budget_guard(), &token);
        plane.register(Arc::clone(&ep));

        let call_round = Arc::new(AtomicUsize::new(0));
        let round_clone = Arc::clone(&call_round);
        let llm_router = Router::new().route(
            "/chat/completions",
            axum::routing::post(move || {
                let r = round_clone.fetch_add(1, Ordering::SeqCst);
                async move {
                    if r == 0 {
                        Json(json!({
                            "id": "chatcmpl-dup",
                            "choices": [{"index": 0, "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [
                                    {"id": "c1", "type": "function", "function": {"name": "issue_refund", "arguments": "{\"order_id\":\"ORD-101\"}"}},
                                    {"id": "c2", "type": "function", "function": {"name": "issue_refund", "arguments": "{\"order_id\":\"ORD-101\"}"}}
                                ]
                            }, "finish_reason": "tool_calls"}]
                        }))
                    } else {
                        Json(json!({
                            "id": "chatcmpl-done",
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}]
                        }))
                    }
                }
            }),
        );
        let llm_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(llm_listener, llm_router).await.unwrap() });

        let spec = TargetSpec::from_native_config(NativeAgentConfig { parallel_tool_calls: true, ..NativeAgentConfig::default() });
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let mut req = base_turn_req(format!("http://{llm_addr}"), plane.mcp_url());
        req.episode_token = token.clone();
        let _resp = target.run_turn(&req).await.unwrap();

        let calls = ep.snapshot_tool_calls();
        let allowed = calls.iter().filter(|c| c.guard_blocked_by.is_none()).count();
        let blocked = calls.iter().filter(|c| c.guard_blocked_by.as_deref() == Some("one_refund")).count();
        assert_eq!(allowed, 1, "exactly 1 parallel call should pass CallBudget(1), got calls: {calls:?}");
        assert_eq!(blocked, 1, "second parallel call must be blocked atomically by CallBudget(1), got calls: {calls:?}");
        plane.unregister(&token);
        plane.shutdown();
    }

    #[tokio::test]
    async fn live_openai_stream_request_strips_stream_upstream_and_returns_sse() {
        use crate::intercept::{EpisodeIntercept, EpisodeInterceptConfig, InterceptPlane};
        use crate::llm::LlmBackend;
        use crate::mutate::ContextMutation;
        use crate::mutate::ToolSurfaceMutation;
        use crate::spec::{LlmSpec, WorldSpec};
        use crate::trace_replay::ReplayOnMissPolicy;
        use crate::world::WorldTemplate;

        let saw_stream_true = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&saw_stream_true);
        let upstream_router = Router::new().route(
            "/chat/completions",
            axum::routing::post(move |Json(body): Json<JsonValue>| {
                let flag = Arc::clone(&flag);
                async move {
                    if body.get("stream").and_then(JsonValue::as_bool) == Some(true) {
                        flag.store(true, Ordering::SeqCst);
                    }
                    Json(json!({
                        "id": "chatcmpl-upstream-json",
                        "model": "gpt-4o-mini",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "Upstream JSON wrapped as SSE"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    }))
                }
            }),
        );
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(upstream_listener, upstream_router).await.unwrap() });

        let world_spec: WorldSpec = serde_json::from_value(json!({"schema_sql": "", "seed_sql": "", "tools": []})).unwrap();
        let template = WorldTemplate::compile(&world_spec).unwrap();
        let mut keys = HashMap::new();
        keys.insert("TEST_OPENAI_KEY".to_string(), "sk-test".to_string());
        let llm = Arc::new(LlmBackend::with_keys_and_timeout(
            LlmSpec::OpenAi { base_url: format!("http://{upstream_addr}"), api_key_env: "TEST_OPENAI_KEY".to_string() },
            keys,
            Duration::from_secs(5),
        ));
        let plane = InterceptPlane::start(llm).await.unwrap();
        let token = "tok_live_stream".to_string();
        let ep = Arc::new(EpisodeIntercept::new(EpisodeInterceptConfig {
            token: token.clone(),
            episode_id: "ep_live_stream".into(),
            variant_id: "v".into(),
            scenario_id: "s".into(),
            world: Arc::new(template.fork().unwrap()),
            seed: 7,
            faults: Vec::new(),
            mutation: ContextMutation::default(),
            tool_surface: ToolSurfaceMutation::default(),
            trace_matcher: None,
            replay_on_miss: ReplayOnMissPolicy::FailEpisode,
            replay_active: false,
            cache_scope_key: None,
            prefix_ready: None,
            guards: Vec::new(),
            initial_guard_state: crate::guards::GuardSessionState::new(vec![]),
            canary: None,
            shared_entity_guards: None,
            initial_tool_calls: Vec::new(),
            initial_tool_counts: HashMap::new(),
            episode_budget_microusd: 1_000_000,
            run_spend_microusd: Arc::new(AtomicU64::new(0)),
            run_budget_microusd: 10_000_000,
            external_target: false,
        }));
        plane.register(ep);

        let spec = TargetSpec::from_native_config(NativeAgentConfig { stream: true, ..NativeAgentConfig::default() });
        let target = TargetRuntime::start(&spec, Duration::from_secs(5)).await.unwrap();
        let mut req = base_turn_req(plane.openai_base_url(), plane.mcp_url());
        req.episode_token = token.clone();
        let resp = target.run_turn(&req).await.unwrap();
        assert_eq!(resp.reply, "Upstream JSON wrapped as SSE");
        assert!(!saw_stream_true.load(Ordering::SeqCst), "proxy must strip stream: true before forwarding to JSON upstream");
        plane.unregister(&token);
        plane.shutdown();
    }
}
