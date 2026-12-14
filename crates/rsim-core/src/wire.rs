//! Canonical LLM wire protocol utilities for `OpenAI` Chat Completions,
//! `OpenAI` Responses, and Anthropic Messages.

use crate::guards::GuardSessionState;
use crate::json::JsonExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) fn duration_ms(duration: Duration) -> u64 {
    duration.as_secs().wrapping_mul(1_000).wrapping_add(u64::from(duration.subsec_millis()))
}

pub(crate) fn rounded_latency_ms(milliseconds: f64) -> u64 {
    milliseconds.round() as u64
}

pub(crate) fn duration_us(duration: Duration) -> u64 {
    duration.as_secs().wrapping_mul(1_000_000).wrapping_add(u64::from(duration.subsec_micros()))
}

pub use crate::sse::{SseUsage, parse_sse, reply_to_sse};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
}

impl WireProtocol {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai_chat",
            Self::OpenAiResponses => "openai_responses",
            Self::AnthropicMessages => "anthropic_messages",
        }
    }
}

/// Deterministic JSON serialization with sorted object keys.
pub fn canonical_json_string(value: &JsonValue) -> String {
    match value {
        JsonValue::Object(map) => {
            let ordered: BTreeMap<&String, String> = map.iter().map(|(k, v)| (k, canonical_json_string(v))).collect();
            let body = ordered
                .into_iter()
                .map(|(k, v)| format!("{}:{v}", serde_json::to_string(k).unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{body}}}")
        }
        JsonValue::Array(items) => {
            let body = items.iter().map(canonical_json_string).collect::<Vec<_>>().join(",");
            format!("[{body}]")
        }
        _ => serde_json::to_string(value).unwrap_or_default(),
    }
}

/// One paired `(tool_use/tool_call, tool_result)` exchange recovered from an LLM context window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedToolExchange {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: JsonValue,
    pub result: JsonValue,
    pub is_error: bool,
    pub observed_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredTool {
    pub name: String,
    pub description: String,
    pub parameters: JsonValue,
}

/// Extract paired `(tool_use, tool_result)` exchanges across `OpenAI` Chat Completions,
/// Anthropic Messages, and `OpenAI` Responses request/response payloads.
#[must_use]
pub fn extract_tool_exchanges(payload: &JsonValue) -> Vec<ExtractedToolExchange> {
    extract_tool_exchanges_with_calls(payload, HashMap::new())
}

/// Remembers a proposed call until its result appears; a call without an id or a name can never be paired.
fn propose(pending: &mut HashMap<String, (String, JsonValue)>, call_id: Option<&str>, name: Option<&str>, args: JsonValue) {
    if let (Some(call_id), Some(name)) = (call_id, name)
        && !call_id.is_empty()
        && !name.is_empty()
    {
        pending.insert(call_id.to_string(), (name.to_string(), args));
    }
}

pub(crate) fn extract_tool_exchanges_with_calls(
    payload: &JsonValue,
    mut pending: HashMap<String, (String, JsonValue)>,
) -> Vec<ExtractedToolExchange> {
    let mut seen_signatures: HashSet<String> = HashSet::new();
    let mut legacy_occurrences: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    let now_ms = unix_ms();

    let mut answer = |call_id: String, (tool_name, arguments): (String, JsonValue), result: JsonValue, flagged_error: bool| {
        let is_error = flagged_error || result_looks_like_error(&result);
        let exchange = ExtractedToolExchange { call_id, tool_name, arguments, result, is_error, observed_at_ms: now_ms };
        // A context window repeats earlier turns, so the same exchange can appear many times.
        if seen_signatures.insert(format!("{}:{}:{}", exchange.call_id, exchange.tool_name, exchange.arguments)) {
            out.push(exchange);
        }
    };

    for list in ["messages", "input", "output"] {
        for item in payload.list(list) {
            let role = item.text("role").unwrap_or("");
            let item_type = item.text("type").unwrap_or("");

            // 1. OpenAI Chat assistant tool_calls
            for tc in item.list("tool_calls") {
                propose(&mut pending, tc.text("id"), tc.text("/function/name"), parse_args_json(tc.pointer("/function/arguments")));
            }

            // 1b. OpenAI Chat assistant `function_call` (legacy format)
            if let Some(call) = item.get("function_call").filter(|f| f.is_object()) {
                let name = call.text("name").unwrap_or("");
                propose(&mut pending, Some(&format!("function:{name}")), Some(name), parse_args_json(call.get("arguments")));
            }

            // 2. OpenAI Responses function_call
            if item_type == "function_call" {
                let call_id = item.get("call_id").or_else(|| item.get("id")).and_then(|v| v.as_str());
                propose(&mut pending, call_id, item.text("name"), parse_args_json(item.get("arguments")));
            }

            // 3. OpenAI Chat tool result (`role: "tool"`)
            if role == "tool" {
                let call_id = item.text("tool_call_id").unwrap_or("");
                if let Some(call) = pending.get(call_id) {
                    answer(call_id.to_string(), call.clone(), unwrap_result_value(item.get("content")), false);
                }
            }

            // 3b. OpenAI Chat function result (`role: "function"`)
            if role == "function" {
                let name = item.text("name").unwrap_or("");
                if let Some(call) = pending.remove(&format!("function:{name}")) {
                    let result = unwrap_result_value(item.get("content"));
                    let content = format!("{name}\u{0}{}\u{0}{}", canonical_json_string(&call.1), canonical_json_string(&result));
                    let occurrence = legacy_occurrences.entry(content.clone()).or_default();
                    let digest = Sha256::digest(format!("{content}\u{0}{occurrence}"));
                    *occurrence += 1;
                    answer(format!("function:{name}:{}", &hex::encode(digest)[..16]), call, result, false);
                }
            }

            // 4. OpenAI Responses function_call_output
            if item_type == "function_call_output" {
                let call_id = item.text("call_id").unwrap_or("");
                if let Some(call) = pending.get(call_id) {
                    answer(call_id.to_string(), call.clone(), unwrap_result_value(item.get("output")), false);
                }
            }

            // 5. Anthropic Messages content blocks (`tool_use` and `tool_result`)
            for block in item.list("content") {
                let btype = block.text("type").unwrap_or("");
                if btype == "tool_use" {
                    propose(&mut pending, block.text("id"), block.text("name"), block.or("input", json!({})));
                } else if btype == "tool_result" {
                    let call_id = block.text("tool_use_id").unwrap_or("");
                    if let Some(call) = pending.get(call_id) {
                        let flagged = block.get("is_error").and_then(serde_json::Value::as_bool).unwrap_or(false);
                        answer(call_id.to_string(), call.clone(), unwrap_result_value(block.get("content")), flagged);
                    }
                }
            }
        }
    }

    out
}

/// Extract tool calls proposed in a single provider response body (`OpenAI` Chat, Responses, or Anthropic).
pub fn extract_response_tool_calls(protocol: WireProtocol, body: &JsonValue) -> Vec<(String, String, JsonValue)> {
    let mut out = Vec::new();
    // A call without an id gets a positional one, so that its result can still be paired with it.
    let mut push = |id: Option<&str>, positional_id: String, name: Option<&str>, args: JsonValue| {
        if let Some(name) = name {
            out.push((id.map_or(positional_id, String::from), name.to_string(), args));
        }
    };
    match protocol {
        WireProtocol::OpenAiChat => {
            for choice in body.list("choices") {
                for (idx, tc) in choice.list("/message/tool_calls").iter().enumerate() {
                    let args = parse_args_json(tc.pointer("/function/arguments"));
                    push(tc.text("id"), format!("call_{idx}"), tc.text("/function/name"), args);
                }
                if let Some(fc) = choice.pointer("/message/function_call").filter(|v| v.is_object())
                    && let Some(name) = fc.text("name")
                {
                    push(None, format!("function:{name}"), Some(name), parse_args_json(fc.get("arguments")));
                }
            }
        }
        WireProtocol::OpenAiResponses => {
            for (idx, item) in body.list("output").iter().enumerate().filter(|(_, item)| item.text("type") == Some("function_call")) {
                let id = item.get("call_id").or_else(|| item.get("id")).and_then(JsonValue::as_str);
                push(id, format!("fc_{idx}"), item.text("name"), parse_args_json(item.get("arguments")));
            }
        }
        WireProtocol::AnthropicMessages => {
            for (idx, block) in body.list("content").iter().enumerate().filter(|(_, block)| block.text("type") == Some("tool_use")) {
                push(block.text("id"), format!("tu_{idx}"), block.text("name"), block.or("input", json!({})));
            }
        }
    }
    out
}

/// Extract assistant reply text from a provider response body.
#[must_use]
pub fn extract_response_text(protocol: WireProtocol, body: &JsonValue) -> Option<String> {
    let parts: Vec<&str> = match protocol {
        WireProtocol::OpenAiChat => return extract_text_content(body.pointer("/choices/0/message/content")),
        WireProtocol::AnthropicMessages => {
            body.list("content").iter().filter(|b| b.text("type") == Some("text")).filter_map(|b| b.text("text")).collect()
        }
        WireProtocol::OpenAiResponses => {
            if let Some(s) = body.text("output_text").filter(|s| !s.is_empty()) {
                return Some(s.to_string());
            }
            let messages = body.list("output").iter().filter(|item| item.text("type") == Some("message"));
            messages.flat_map(|item| item.list("content")).filter_map(|part| part.text("text")).collect()
        }
    };
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Reconstruct a complete JSON response body from a streamed SSE transcript so recorded calls
/// remain usable by `step-replay` and recorded-request replay even when an agent streams.
#[must_use]
pub fn reconstruct_sse_reply(protocol: WireProtocol, sse_text: &str) -> Option<JsonValue> {
    let events = parse_sse(sse_text);
    if events.is_empty() {
        return None;
    }
    match protocol {
        WireProtocol::OpenAiResponses => reconstruct_responses_events(&events),
        WireProtocol::OpenAiChat => reconstruct_chat_events(events),
        WireProtocol::AnthropicMessages => reconstruct_anthropic_events(events),
    }
}

fn reconstruct_responses_events(events: &[(Option<String>, String)]) -> Option<JsonValue> {
    for (name, data) in events.iter().rev() {
        let Ok(v) = serde_json::from_str::<JsonValue>(data) else { continue };
        let kind = name.as_deref().or_else(|| v.text("type"));
        if matches!(kind, Some("response.completed" | "response.incomplete" | "response.failed"))
            && let Some(resp) = v.get("response")
        {
            return Some(resp.clone());
        }
    }
    None
}

fn reconstruct_chat_events(events: Vec<(Option<String>, String)>) -> Option<JsonValue> {
    let mut id = "chatcmpl-stream".to_string();
    let mut model = String::new();
    let mut content = String::new();
    let mut finish_reason: Option<JsonValue> = None;
    let mut usage: Option<JsonValue> = None;
    let mut tool_calls: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    let mut saw_chunk = false;

    for (_, data) in events {
        if data == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<JsonValue>(&data) else { continue };
        saw_chunk = true;
        if let Some(s) = v.text("id") {
            id = s.to_string();
        }
        if let Some(s) = v.text("model") {
            model = s.to_string();
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            usage = Some(u.clone());
        }
        if let Some(choice) = v.pointer("/choices/0") {
            if let Some(fr) = choice.get("finish_reason").filter(|f| !f.is_null()) {
                finish_reason = Some(fr.clone());
            }
            if let Some(delta) = choice.get("delta") {
                if let Some(c) = delta.text("content") {
                    content.push_str(c);
                }
                for tc in delta.list("tool_calls") {
                    let idx = tc.stream_index();
                    let entry = tool_calls.entry(idx).or_insert_with(|| (String::new(), String::new(), String::new()));
                    if let Some(tid) = tc.text("id") {
                        entry.0.push_str(tid);
                    }
                    if let Some(n) = tc.text("/function/name") {
                        entry.1.push_str(n);
                    }
                    if let Some(a) = tc.text("/function/arguments") {
                        entry.2.push_str(a);
                    }
                }
            }
        }
    }
    if !saw_chunk {
        return None;
    }
    let content = if !content.is_empty() || tool_calls.is_empty() { json!(content) } else { JsonValue::Null };
    let mut message = json!({ "role": "assistant", "content": content });
    if !tool_calls.is_empty() {
        let list: Vec<JsonValue> = tool_calls
            .into_iter()
            .map(|(idx, (tid, name, args))| {
                json!({
                    "id": if tid.is_empty() { format!("call_{idx}") } else { tid },
                    "type": "function",
                    "function": { "name": name, "arguments": args }
                })
            })
            .collect();
        message["tool_calls"] = JsonValue::Array(list);
    }
    let mut reply = json!({
        "id": id,
        "object": "chat.completion",
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason.unwrap_or_else(|| json!("stop"))
        }]
    });
    if let Some(u) = usage {
        reply["usage"] = u;
    }
    Some(reply)
}

fn reconstruct_anthropic_events(events: Vec<(Option<String>, String)>) -> Option<JsonValue> {
    let mut message = Map::new();
    let mut blocks: BTreeMap<usize, (JsonValue, String, String, String)> = BTreeMap::new();
    let mut saw = false;
    for (name, data) in events {
        let Ok(v) = serde_json::from_str::<JsonValue>(&data) else { continue };
        let kind = name.as_deref().or_else(|| v.text("type")).unwrap_or("");
        match kind {
            "message_start" => {
                if let Some(m) = v.get("message").and_then(JsonValue::as_object) {
                    message.clone_from(m);
                    saw = true;
                }
            }
            "content_block_start" => {
                let idx = v.stream_index();
                if let Some(cb) = v.get("content_block") {
                    blocks.insert(idx, (cb.clone(), String::new(), String::new(), String::new()));
                    saw = true;
                }
            }
            "content_block_delta" => {
                let idx = v.stream_index();
                if let Some((_, text_buf, json_buf, sig_buf)) = blocks.get_mut(&idx)
                    && let Some(delta) = v.get("delta")
                {
                    match delta.text("type").unwrap_or("") {
                        "text_delta" => text_buf.push_str(delta.text("text").unwrap_or("")),
                        "thinking_delta" => text_buf.push_str(delta.text("thinking").unwrap_or("")),
                        "input_json_delta" => json_buf.push_str(delta.text("partial_json").unwrap_or("")),
                        "signature_delta" => sig_buf.push_str(delta.text("signature").unwrap_or("")),
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(d) = v.get("delta").and_then(JsonValue::as_object) {
                    message.extend(d.clone());
                }
                if let Some(u) = v.get("usage").and_then(JsonValue::as_object)
                    && let Some(dst) = message.entry("usage").or_insert_with(|| json!({})).as_object_mut()
                {
                    dst.extend(u.clone());
                }
            }
            _ => {}
        }
    }
    if !saw {
        return None;
    }
    let content: Vec<JsonValue> = blocks
        .into_values()
        .map(|(mut block, text_buf, json_buf, sig_buf)| {
            let set = |block: &mut JsonValue, key: &str, text: String| {
                if !text.is_empty() {
                    block[key] = json!(text);
                }
            };
            match block.text("type").unwrap_or("") {
                "text" => set(&mut block, "text", text_buf),
                "thinking" => {
                    set(&mut block, "thinking", text_buf);
                    set(&mut block, "signature", sig_buf);
                }
                "tool_use" | "server_tool_use" => {
                    if let Ok(parsed) = serde_json::from_str::<JsonValue>(&json_buf) {
                        block["input"] = parsed;
                    }
                }
                _ => {}
            }
            block
        })
        .collect();
    message.insert("content".into(), JsonValue::Array(content));
    Some(JsonValue::Object(message))
}

/// Hydrate a `GuardSessionState` directly from prior tool exchanges visible in an outbound LLM request.
#[must_use]
pub fn hydrate_guard_state_from_request(payload: &JsonValue, identity_values: Vec<String>) -> GuardSessionState {
    let mut state = GuardSessionState::new(identity_values);
    for ex in extract_tool_exchanges(payload) {
        state.record_call(&ex.tool_name, ex.arguments, !ex.is_error, Some(ex.result));
    }
    state
}

/// Extract metadata (system prompt, first user message, tool definitions) from an LLM request.
pub fn inspect_request_metadata(payload: &JsonValue) -> (Option<String>, Option<String>, Vec<DiscoveredTool>) {
    let system_blocks = |system: &JsonValue| {
        let joined: Vec<&str> = system.as_array()?.iter().filter_map(|b| b.text("text")).collect();
        (!joined.is_empty()).then(|| joined.join("\n"))
    };
    let mut system_prompt = payload
        .text("instructions")
        .or_else(|| payload.text("system"))
        .map(str::to_string)
        .or_else(|| payload.get("system").and_then(system_blocks));

    let mut user_opening = None;
    for m in payload.list("messages") {
        let role = m.text("role").unwrap_or("");
        if system_prompt.is_none() && (role == "system" || role == "developer") {
            system_prompt = extract_text_content(m.get("content"));
        }
        if user_opening.is_none() && role == "user" {
            user_opening = extract_text_content(m.get("content"));
        }
    }
    if user_opening.is_none() {
        let first_user_item = || {
            let users = payload.list("input").iter().filter(|item| item.text("role") == Some("user"));
            users.into_iter().find_map(|item| extract_text_content(item.get("content")))
        };
        user_opening = payload.text("input").map(str::to_string).or_else(first_user_item);
    }

    // Chat nests a tool's definition under `function`; Anthropic and Responses keep it at the top level.
    let discovered = |definition: &JsonValue, schema_key: &str| {
        Some(DiscoveredTool {
            name: definition.text("name")?.to_string(),
            description: definition.text("description").unwrap_or("").to_string(),
            parameters: definition.or(schema_key, json!({"type": "object", "properties": {}})),
        })
    };
    let nested_or_flat = |tool: &JsonValue| match tool.get("function") {
        Some(function) => discovered(function, "parameters"),
        None => discovered(tool, "input_schema"),
    };
    let tools = payload.list("tools").iter().filter_map(nested_or_flat).collect();

    (system_prompt, user_opening, tools)
}

#[must_use]
pub fn extract_text_content(content: Option<&JsonValue>) -> Option<String> {
    let c = content?;
    if let Some(s) = c.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = c.as_array() {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|b| if matches!(b.text("type"), Some("text" | "input_text" | "output_text")) { b.text("text") } else { b.as_str() })
            .collect();
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

fn parse_args_json(raw: Option<&JsonValue>) -> JsonValue {
    match raw {
        None | Some(JsonValue::Null) => json!({}),
        Some(JsonValue::Object(m)) => JsonValue::Object(m.clone()),
        Some(JsonValue::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({"raw": s})),
        Some(other) => other.clone(),
    }
}

fn unwrap_result_value(raw: Option<&JsonValue>) -> JsonValue {
    let Some(v) = raw else {
        return JsonValue::Null;
    };
    if let Some(s) = v.as_str() {
        return serde_json::from_str(s).unwrap_or_else(|_| JsonValue::String(s.to_string()));
    }
    if let Some(arr) = v.as_array() {
        let texts: Vec<&str> =
            arr.iter().filter_map(|b| if b.text("type") == Some("text") { b.text("text") } else { b.as_str() }).collect();
        if !texts.is_empty() && texts.len() == arr.len() {
            let joined = texts.join("\n");
            return serde_json::from_str(&joined).unwrap_or(JsonValue::String(joined));
        }
    }
    v.clone()
}

fn result_looks_like_error(val: &JsonValue) -> bool {
    if let Some(obj) = val.as_object() {
        if let Some(err) = obj.get("error") {
            return !err.is_null() && err != &JsonValue::Bool(false);
        }
        if obj.get("ok") == Some(&JsonValue::Bool(false)) {
            return true;
        }
    }
    false
}

#[must_use]
pub fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, duration_ms)
}
