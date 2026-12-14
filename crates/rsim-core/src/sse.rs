//! Server-sent event framing for complete model replies, and usage read back from a relayed stream.

use crate::json::JsonExt;
use crate::mutate::WireProtocol;
use serde_json::{Map, Value as JsonValue, json};

/// Renders a complete, non-streamed reply as the event stream the provider would have sent for it.
#[must_use]
pub fn reply_to_sse(protocol: WireProtocol, reply: &JsonValue, include_usage: bool) -> String {
    match protocol {
        WireProtocol::AnthropicMessages => anthropic_events(reply),
        WireProtocol::OpenAiChat => chat_events(reply, include_usage),
        WireProtocol::OpenAiResponses => responses_events(reply),
    }
}

fn event(out: &mut String, name: Option<&str>, data: &JsonValue) {
    if let Some(name) = name {
        out.push_str("event: ");
        out.push_str(name);
        out.push('\n');
    }
    out.push_str("data: ");
    out.push_str(&data.to_string());
    out.push_str("\n\n");
}

fn anthropic_events(reply: &JsonValue) -> String {
    let mut out = String::new();
    let usage = reply.or("usage", json!({}));
    let mut start_usage = usage.clone();
    if let Some(u) = start_usage.as_object_mut() {
        u.insert("output_tokens".into(), json!(0));
    }
    let mut message = reply.clone();
    if let Some(m) = message.as_object_mut() {
        m.insert("content".into(), json!([]));
        m.insert("stop_reason".into(), JsonValue::Null);
        m.insert("stop_sequence".into(), JsonValue::Null);
        m.insert("usage".into(), start_usage);
    }
    event(&mut out, Some("message_start"), &json!({"type": "message_start", "message": message}));
    let blocks = reply.get("content").and_then(JsonValue::as_array).cloned().unwrap_or_default();
    for (index, block) in blocks.iter().enumerate() {
        let kind = block.text("type").unwrap_or("");
        let (start, deltas) = match kind {
            "text" => {
                let mut start = block.clone();
                start["text"] = json!("");
                let mut deltas = vec![json!({"type": "text_delta", "text": block.get("text").cloned().unwrap_or(json!(""))})];
                if let Some(citations) = block.get("citations").and_then(JsonValue::as_array) {
                    start["citations"] = json!([]);
                    deltas.extend(citations.iter().map(|citation| json!({"type": "citations_delta", "citation": citation})));
                }
                (start, deltas)
            }
            "tool_use" | "server_tool_use" => {
                let mut start = block.clone();
                start["input"] = json!({});
                let input = block.or("input", json!({}));
                (start, vec![json!({"type": "input_json_delta", "partial_json": input.to_string()})])
            }
            "thinking" => {
                let mut deltas = vec![json!({"type": "thinking_delta", "thinking": block.get("thinking").cloned().unwrap_or(json!(""))})];
                if let Some(signature) = block.get("signature") {
                    deltas.push(json!({"type": "signature_delta", "signature": signature}));
                }
                (json!({"type": "thinking", "thinking": ""}), deltas)
            }
            _ => (block.clone(), vec![]),
        };
        event(&mut out, Some("content_block_start"), &json!({"type": "content_block_start", "index": index, "content_block": start}));
        for delta in deltas {
            event(&mut out, Some("content_block_delta"), &json!({"type": "content_block_delta", "index": index, "delta": delta}));
        }
        event(&mut out, Some("content_block_stop"), &json!({"type": "content_block_stop", "index": index}));
    }
    event(
        &mut out,
        Some("message_delta"),
        &json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": reply.or("stop_reason", JsonValue::Null),
                "stop_sequence": reply.or("stop_sequence", JsonValue::Null),
            },
            "usage": usage,
        }),
    );
    event(&mut out, Some("message_stop"), &json!({"type": "message_stop"}));
    out
}

fn chat_events(reply: &JsonValue, include_usage: bool) -> String {
    let mut out = String::new();
    let chunk = |choices: JsonValue| {
        let mut chunk = json!({
            "id": reply.get("id").cloned().unwrap_or(json!("chatcmpl-rsim")),
            "object": "chat.completion.chunk",
            "created": reply.get("created").cloned().unwrap_or(json!(0)),
            "model": reply.or("model", JsonValue::Null),
            "choices": choices,
        });
        for key in ["system_fingerprint", "service_tier"] {
            if let Some(value) = reply.get(key).filter(|v| !v.is_null()) {
                chunk[key] = value.clone();
            }
        }
        chunk
    };
    let choices = reply.get("choices").and_then(JsonValue::as_array).cloned().unwrap_or_default();
    for (position, choice) in choices.iter().enumerate() {
        let index = choice.get("index").cloned().unwrap_or(json!(position));
        let message = choice.or("message", json!({}));
        let mut delta = Map::new();
        delta.insert("role".into(), message.get("role").cloned().unwrap_or(json!("assistant")));
        for key in ["content", "refusal", "function_call", "audio", "annotations"] {
            if let Some(value) = message.get(key).filter(|v| !v.is_null()) {
                delta.insert(key.into(), value.clone());
            }
        }
        if let Some(calls) = message.get("tool_calls").and_then(JsonValue::as_array) {
            let calls: Vec<JsonValue> = calls
                .iter()
                .enumerate()
                .map(|(i, call)| {
                    let mut call = call.clone();
                    call["index"] = json!(i);
                    call
                })
                .collect();
            delta.insert("tool_calls".into(), JsonValue::Array(calls));
        }
        let logprobs = choice.or("logprobs", JsonValue::Null);
        event(&mut out, None, &chunk(json!([{"index": index, "delta": delta, "logprobs": logprobs, "finish_reason": null}])));
        let finish = choice.get("finish_reason").cloned().unwrap_or(json!("stop"));
        event(&mut out, None, &chunk(json!([{"index": index, "delta": {}, "finish_reason": finish}])));
    }
    if include_usage && let Some(usage) = reply.get("usage") {
        let mut last = chunk(json!([]));
        last["usage"] = usage.clone();
        event(&mut out, None, &last);
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn responses_events(reply: &JsonValue) -> String {
    let mut out = String::new();
    let mut sequence = 0u64;
    let mut emit = |out: &mut String, mut data: JsonValue| {
        data["sequence_number"] = json!(sequence);
        sequence += 1;
        let name = data["type"].as_str().unwrap_or("").to_string();
        event(out, Some(&name), &data);
    };
    // An event addressed to one place in the output: the address, then the type, then the payload.
    let addressed = |at: &JsonValue, kind: &str, payload: JsonValue| {
        let mut data = at.clone();
        data["type"] = json!(kind);
        for (k, v) in payload.as_object().into_iter().flatten() {
            data[k] = v.clone();
        }
        data
    };
    let mut created = reply.clone();
    created["status"] = json!("in_progress");
    created["output"] = json!([]);
    emit(&mut out, json!({"type": "response.created", "response": created}));
    let items = reply.get("output").and_then(JsonValue::as_array).cloned().unwrap_or_default();
    for (output_index, item) in items.iter().enumerate() {
        let item_id = item.or("id", json!(format!("item_{output_index}")));
        let kind = item.text("type").unwrap_or("");
        let mut added = item.clone();
        if kind == "message" {
            added["content"] = json!([]);
        } else if kind == "function_call" {
            added["arguments"] = json!("");
        }
        emit(&mut out, json!({"type": "response.output_item.added", "output_index": output_index, "item": added}));
        if kind == "message" {
            let parts = item.get("content").and_then(JsonValue::as_array).cloned().unwrap_or_default();
            for (content_index, part) in parts.iter().enumerate() {
                let at = json!({"item_id": item_id, "output_index": output_index, "content_index": content_index});
                let mut empty = part.clone();
                let text = part.get("text").cloned();
                if text.is_some() {
                    empty["text"] = json!("");
                }
                emit(&mut out, addressed(&at, "response.content_part.added", json!({"part": empty})));
                if let Some(text) = text.filter(|_| part.text("type") == Some("output_text")) {
                    emit(&mut out, addressed(&at, "response.output_text.delta", json!({"delta": text})));
                    emit(&mut out, addressed(&at, "response.output_text.done", json!({"text": text})));
                }
                emit(&mut out, addressed(&at, "response.content_part.done", json!({"part": part})));
            }
        } else if kind == "function_call" {
            let arguments = item.get("arguments").cloned().unwrap_or(json!(""));
            let at = json!({"item_id": item_id, "output_index": output_index});
            emit(&mut out, addressed(&at, "response.function_call_arguments.delta", json!({"delta": arguments})));
            emit(&mut out, addressed(&at, "response.function_call_arguments.done", json!({"arguments": arguments})));
        }
        emit(&mut out, json!({"type": "response.output_item.done", "output_index": output_index, "item": item}));
    }
    let last = match reply.text("status") {
        Some("incomplete") => "response.incomplete",
        Some("failed") => "response.failed",
        _ => "response.completed",
    };
    emit(&mut out, json!({"type": last, "response": reply}));
    out
}

/// Splits an event stream into `(event name, data)` pairs.
#[must_use]
pub fn parse_sse(text: &str) -> Vec<(Option<String>, String)> {
    let normalized = text.replace("\r\n", "\n");
    normalized
        .split("\n\n")
        .filter_map(|frame| {
            let mut name = None;
            let mut data = Vec::new();
            for line in frame.lines() {
                if let Some(rest) = line.strip_prefix("event:") {
                    name = Some(rest.trim().to_string());
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data.push(rest.strip_prefix(' ').unwrap_or(rest));
                }
            }
            (!data.is_empty()).then(|| (name, data.join("\n")))
        })
        .collect()
}

/// Reads the token usage out of a relayed stream, shaped like the `usage` of the matching non-streamed reply.
#[cfg(test)]
#[must_use]
pub fn usage_from_sse(protocol: WireProtocol, text: &str) -> Option<JsonValue> {
    let mut reader = SseUsage::new(protocol);
    reader.push(text.as_bytes());
    reader.finish()
}

/// Follows a relayed stream chunk by chunk, keeping only an unfinished frame and the latest usage.
pub struct SseUsage {
    protocol: WireProtocol,
    pending: Vec<u8>,
    usage: Option<JsonValue>,
    ended: bool,
    final_usage: bool,
}

debug_fields!(SseUsage, ended, final_usage);

impl SseUsage {
    #[must_use]
    pub fn new(protocol: WireProtocol) -> Self {
        Self { protocol, pending: Vec::new(), usage: None, ended: false, final_usage: false }
    }

    /// Whether the stream's final event has been read.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Whether the stream's final usage report has been read; before it, Anthropic usage lacks the output.
    #[must_use]
    pub fn usage_complete(&self) -> bool {
        self.final_usage
    }

    /// The usage seen so far, shaped like `{"usage": ...}` of a non-streamed reply.
    #[must_use]
    pub fn usage(&self) -> Option<JsonValue> {
        self.usage.clone().map(|usage| json!({"usage": usage}))
    }

    pub fn push(&mut self, chunk: &[u8]) {
        // A raw carriage return only ever separates lines; JSON escapes it inside strings.
        self.pending.extend(chunk.iter().copied().filter(|b| *b != b'\r'));
        while let Some(end) = self.pending.windows(2).position(|w| w == b"\n\n") {
            let frame: Vec<u8> = self.pending.drain(..end + 2).collect();
            self.read_frame(&String::from_utf8_lossy(&frame));
        }
    }

    /// The usage seen, shaped like `{"usage": ...}` of a non-streamed reply.
    pub fn finish(&mut self) -> Option<JsonValue> {
        let rest = std::mem::take(&mut self.pending);
        self.read_frame(&String::from_utf8_lossy(&rest));
        self.usage()
    }

    fn read_frame(&mut self, frame: &str) {
        for (_, data) in parse_sse(frame) {
            if self.protocol == WireProtocol::OpenAiChat && data.trim() == "[DONE]" {
                self.ended = true;
            }
            let Ok(value) = serde_json::from_str::<JsonValue>(&data) else {
                continue;
            };
            match self.protocol {
                WireProtocol::AnthropicMessages => {
                    self.ended |= value["type"] == "message_stop";
                    let found = value
                        .pointer("/message/usage")
                        .or_else(|| (value["type"] == "message_delta").then(|| value.get("usage")).flatten());
                    if let Some(found) = found.and_then(JsonValue::as_object) {
                        self.final_usage |= value["type"] == "message_delta";
                        let merged = self.usage.get_or_insert_with(|| json!({}));
                        for (k, v) in found {
                            if !v.is_null() {
                                merged[k] = v.clone();
                            }
                        }
                    }
                }
                WireProtocol::OpenAiChat => {
                    if let Some(found) = value.get("usage").filter(|u| u.is_object()) {
                        self.usage = Some(found.clone());
                        self.final_usage = true;
                    }
                }
                WireProtocol::OpenAiResponses => {
                    let last = matches!(value["type"].as_str(), Some("response.completed" | "response.incomplete" | "response.failed"));
                    self.ended |= last;
                    if last && let Some(found) = value.pointer("/response/usage").filter(|u| u.is_object()) {
                        self.usage = Some(found.clone());
                        self.final_usage = true;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(stream: &str) -> Vec<JsonValue> {
        parse_sse(stream).into_iter().filter(|(_, d)| d != "[DONE]").map(|(_, d)| serde_json::from_str(&d).unwrap()).collect()
    }

    #[test]
    fn anthropic_stream_rebuilds_the_reply_and_its_usage() {
        let reply = json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": [
                {"type": "thinking", "thinking": "plan", "signature": "sig"},
                {"type": "text", "text": "Looking it up."},
                {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"id": 7}}
            ],
            "stop_reason": "tool_use", "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 3}
        });
        let stream = reply_to_sse(WireProtocol::AnthropicMessages, &reply, false);
        let mut blocks: Vec<JsonValue> = vec![];
        let mut json_parts: Vec<String> = vec![];
        let mut stop_reason = JsonValue::Null;
        for (name, d) in parse_sse(&stream) {
            let v: JsonValue = serde_json::from_str(&d).unwrap();
            assert_eq!(name.as_deref(), v["type"].as_str());
            match v["type"].as_str().unwrap() {
                "content_block_start" => {
                    blocks.push(v["content_block"].clone());
                    json_parts.push(String::new());
                }
                "content_block_delta" => {
                    let i = usize::try_from(v["index"].as_u64().unwrap()).unwrap();
                    let delta = &v["delta"];
                    match delta["type"].as_str().unwrap() {
                        "text_delta" => {
                            blocks[i]["text"] =
                                json!(format!("{}{}", blocks[i]["text"].as_str().unwrap(), delta["text"].as_str().unwrap()));
                        }
                        "thinking_delta" => blocks[i]["thinking"] = delta["thinking"].clone(),
                        "signature_delta" => blocks[i]["signature"] = delta["signature"].clone(),
                        "input_json_delta" => json_parts[i].push_str(delta["partial_json"].as_str().unwrap()),
                        other => panic!("{other}"),
                    }
                }
                "content_block_stop" => {
                    let i = usize::try_from(v["index"].as_u64().unwrap()).unwrap();
                    if !json_parts[i].is_empty() {
                        blocks[i]["input"] = serde_json::from_str(&json_parts[i]).unwrap();
                    }
                }
                "message_delta" => stop_reason = v["delta"]["stop_reason"].clone(),
                _ => {}
            }
        }
        assert_eq!(JsonValue::Array(blocks), reply["content"]);
        assert_eq!(stop_reason, "tool_use");
        assert_eq!(usage_from_sse(WireProtocol::AnthropicMessages, &stream).unwrap()["usage"], reply["usage"]);
    }

    #[test]
    fn chat_stream_carries_text_tool_calls_and_requested_usage() {
        let reply = json!({
            "id": "c1", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {"role": "assistant", "content": "ok",
                "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": "{\"id\":7}"}}]}}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 2}
        });
        let stream = reply_to_sse(WireProtocol::OpenAiChat, &reply, true);
        assert!(stream.ends_with("data: [DONE]\n\n"));
        let chunks = data(&stream);
        assert!(chunks.iter().all(|c| c["object"] == "chat.completion.chunk"));
        assert_eq!(chunks[0]["choices"][0]["delta"]["content"], "ok");
        assert_eq!(chunks[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"], "lookup");
        assert_eq!(chunks[1]["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(usage_from_sse(WireProtocol::OpenAiChat, &stream).unwrap()["usage"], reply["usage"]);
        assert!(data(&reply_to_sse(WireProtocol::OpenAiChat, &reply, false)).iter().all(|c| c.get("usage").is_none()));
    }

    #[test]
    fn responses_stream_ends_with_the_complete_reply() {
        let reply = json!({"id": "r1", "object": "response", "status": "completed", "output": [
            {"type": "message", "id": "m1", "role": "assistant", "content": [{"type": "output_text", "text": "hi", "annotations": []}]},
            {"type": "function_call", "id": "f1", "call_id": "c1", "name": "lookup", "arguments": "{}"}
        ], "usage": {"input_tokens": 3, "output_tokens": 1}});
        let stream = reply_to_sse(WireProtocol::OpenAiResponses, &reply, false);
        let events = data(&stream);
        assert_eq!(events.last().unwrap()["response"], reply);
        assert!(events.iter().any(|e| e["type"] == "response.output_text.delta" && e["delta"] == "hi"));
        assert!(events.iter().enumerate().all(|(i, e)| e["sequence_number"] == json!(i)));
        assert_eq!(usage_from_sse(WireProtocol::OpenAiResponses, &stream).unwrap()["usage"], reply["usage"]);
    }

    #[test]
    fn responses_stream_ends_with_the_event_for_its_status_and_keeps_its_usage() {
        for (status, last) in [("incomplete", "response.incomplete"), ("failed", "response.failed"), ("completed", "response.completed")] {
            let reply =
                json!({"id": "r1", "object": "response", "status": status, "output": [], "usage": {"input_tokens": 3, "output_tokens": 1}});
            let stream = reply_to_sse(WireProtocol::OpenAiResponses, &reply, false);
            assert_eq!(data(&stream).last().unwrap()["type"], last);
            assert_eq!(usage_from_sse(WireProtocol::OpenAiResponses, &stream).unwrap()["usage"], reply["usage"], "{status}");
        }
    }

    #[test]
    fn anthropic_stream_keeps_text_citations() {
        let citation = json!({"type": "char_location", "cited_text": "Refunds within 30 days", "document_index": 0, "start_char_index": 0, "end_char_index": 22});
        let reply = json!({"id": "m", "type": "message", "role": "assistant", "model": "m", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "You have 30 days.", "citations": [citation]}], "usage": {"input_tokens": 1, "output_tokens": 1}});
        let events = data(&reply_to_sse(WireProtocol::AnthropicMessages, &reply, false));
        let start = events.iter().find(|e| e["type"] == "content_block_start").unwrap();
        assert_eq!(start["content_block"], json!({"type": "text", "text": "", "citations": []}));
        let cited: Vec<&JsonValue> =
            events.iter().filter(|e| e["delta"]["type"] == "citations_delta").map(|e| &e["delta"]["citation"]).collect();
        assert_eq!(cited, [&citation]);
    }

    #[test]
    fn usage_reader_keeps_only_the_unfinished_frame() {
        let reply = json!({"id": "c1", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 2}});
        let stream = reply_to_sse(WireProtocol::OpenAiChat, &reply, true).replace('\n', "\r\n");
        let mut reader = SseUsage::new(WireProtocol::OpenAiChat);
        for byte in stream.as_bytes() {
            reader.push(std::slice::from_ref(byte));
            assert!(reader.pending.len() < 400);
        }
        assert_eq!(reader.pending, Vec::<u8>::new());
        assert_eq!(reader.finish().unwrap()["usage"], reply["usage"]);
    }
}
