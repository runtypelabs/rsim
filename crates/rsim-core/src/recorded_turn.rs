//! Runs the first turn of an Anthropic replay seed from its recorded request body.

use crate::is_default as is_zero;
use crate::json::JsonExt;
use crate::spec::{LlmSpec, NativeAgentConfig, VariantSpec};
use crate::target::{
    ParsedToolCall, RepeatedBatchGuard, TurnRequest, TurnResponse, assistant_tool_calls_message, mcp_tools_call, post_anthropic_messages,
    tool_results,
};
use crate::trace_replay::{RecordedToolCallSeed, TraceSeedMode, TraceSeedSpec};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

const MAX_RETRIES: u32 = 4;
const RETRY_BASE_MS: u64 = 250;

/// The prepared first request of a seed's recorded Anthropic call, and the tools that end its turn.
#[derive(Debug)]
pub struct RecordedTurn {
    request: JsonValue,
    recorded_request: JsonValue,
    terminal_tools: HashSet<String>,
    ignored_variant_fields: Vec<String>,
}

/// Per-episode evidence that a replay started from the recorded request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordedRequestReplay {
    /// `None` when no request reached the model.
    pub first_request_matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub differing_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Variant fields this path does not apply, so they cannot change the request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_variant_fields: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFidelitySummary {
    pub matched: usize,
    pub episodes: usize,
    /// Resumed episodes from an earlier attempt, whose first request was not kept.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub carried_not_checked: usize,
    /// Variant id to the variant fields that recorded-request replays did not apply.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ignored_variant_fields: BTreeMap<String, Vec<String>>,
}

impl RequestFidelitySummary {
    pub fn from_records<'a>(
        records: impl IntoIterator<Item = (&'a str, &'a RecordedRequestReplay)>,
        carried_not_checked: usize,
    ) -> Option<Self> {
        let mut summary = Self { carried_not_checked, ..Self::default() };
        for (variant_id, record) in records {
            summary.record(variant_id, record);
        }
        summary.finish()
    }

    pub(crate) fn record(&mut self, variant_id: &str, record: &RecordedRequestReplay) {
        if let Some(matched) = record.first_request_matched {
            self.episodes += 1;
            self.matched += usize::from(matched);
        }
        if !record.ignored_variant_fields.is_empty() {
            self.ignored_variant_fields.insert(variant_id.to_string(), record.ignored_variant_fields.clone());
        }
    }

    pub(crate) fn finish(self) -> Option<Self> {
        (self.episodes > 0 || self.carried_not_checked > 0).then_some(self)
    }

    #[must_use]
    pub fn description(&self) -> String {
        let carried = match self.carried_not_checked {
            0 => String::new(),
            n => format!(" ({n} carried episodes not checked)"),
        };
        if self.episodes == 0 {
            return format!("First request was not checked in any replay episode{carried}");
        }
        format!("First request matched the recording in {} of {} replay episodes{carried}", self.matched, self.episodes)
    }

    #[must_use]
    pub fn ignored_description(&self) -> Option<String> {
        (!self.ignored_variant_fields.is_empty()).then(|| {
            let parts: Vec<String> = self.ignored_variant_fields.iter().map(|(v, f)| format!("{v} ({})", f.join(", "))).collect();
            format!("Variant fields not applied to recorded requests: {}", parts.join("; "))
        })
    }
}

impl RecordedTurn {
    /// Applies only when the turn's opening is the recorded conversation unchanged.
    #[must_use]
    pub fn from_seed(seed: &TraceSeedSpec, variant: &VariantSpec, backend: &LlmSpec) -> Option<Self> {
        let recorded_opening = seed.mode == TraceSeedMode::Replay
            && seed.override_user_message.is_none()
            && seed.branch_turn_index.unwrap_or(0) == 0
            && !seed.opening_messages.is_empty();
        if !recorded_opening || !matches!(backend, LlmSpec::Anthropic { .. }) || crate::step_replay::unknown_truncation(seed) {
            return None;
        }
        let first = seed.recorded_model_calls.first().filter(|c| c.protocol == "anthropic_messages")?;
        let (_, mut request) = crate::step_replay::prepare_request(first, &variant.model, backend).ok()?;
        // The surface mutation works on name/description pairs, which Anthropic tool definitions share with MCP.
        if let Some(tools) = request.get_mut("tools").filter(|t| t.is_array()) {
            let mut list = json!({"tools": tools.take()});
            variant.tool_surface.apply_to_tools_list(&mut list);
            *tools = list["tools"].take();
        }
        // Forced tool choices and earlier tool calls must name the tools as the request declares them.
        let aliases = &variant.tool_surface.aliases;
        if !aliases.is_empty()
            && let Some(fields) = request.as_object_mut()
        {
            let mut named: Vec<&mut JsonValue> = Vec::new();
            for (key, value) in fields.iter_mut() {
                match key.as_str() {
                    "tool_choice" => named.push(value),
                    "messages" => named.extend(
                        value
                            .as_array_mut()
                            .into_iter()
                            .flatten()
                            .filter_map(|m| m.get_mut("content").and_then(JsonValue::as_array_mut))
                            .flatten()
                            .filter(|b| b["type"] == "tool_use"),
                    ),
                    _ => {}
                }
            }
            for named in named {
                if let Some(alias) = named["name"].as_str().and_then(|n| aliases.get(n)) {
                    named["name"] = JsonValue::String(alias.clone());
                }
            }
        }
        let terminal_tools = terminal_tools(seed)
            .into_iter()
            .map(|name| variant.tool_surface.aliases.get(name).map_or(name, String::as_str).to_string())
            .collect();
        let ignored_variant_fields = if variant.system_prompt.is_empty() { Vec::new() } else { vec!["system_prompt".to_string()] };
        Some(Self { request, recorded_request: first.request.clone(), terminal_tools, ignored_variant_fields })
    }

    /// Compares the first request the interceptor sent upstream with the recording.
    #[must_use]
    pub fn fidelity(&self, sent: Option<&JsonValue>) -> RecordedRequestReplay {
        let ignored_variant_fields = self.ignored_variant_fields.clone();
        let Some(sent) = sent else {
            return RecordedRequestReplay { ignored_variant_fields, ..RecordedRequestReplay::default() };
        };
        let differing_keys = differing_request_keys(sent, &self.recorded_request);
        RecordedRequestReplay {
            first_request_matched: Some(differing_keys.is_empty()),
            differing_keys,
            stop_reason: None,
            ignored_variant_fields,
        }
    }
}

/// Names of the tools called in the last recorded response whose call has no recorded result.
/// A call is identified by its `tool_use` id when the recording keeps ids, otherwise by its
/// position among recorded calls of the same tool, the order the replay matcher serves them in.
/// At run time any call to one of these names ends the turn.
fn terminal_tools(seed: &TraceSeedSpec) -> HashSet<&str> {
    let mut terminal = HashSet::new();
    let Some(last_idx) = seed.recorded_model_calls.len().checked_sub(1) else {
        return terminal;
    };
    let has_result = |c: &&RecordedToolCallSeed| c.output.is_some() || c.is_error;
    let ids_recorded = seed.recorded_tool_calls.iter().any(|c| c.source_tool_execution_id.is_some());
    let mut ordinal: HashMap<&str, usize> = HashMap::new();
    for (i, call) in seed.recorded_model_calls.iter().enumerate() {
        for block in call.response["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use") {
            let Some(name) = block["name"].as_str() else { continue };
            let position = *ordinal.entry(name).and_modify(|n| *n += 1).or_insert(0);
            if i != last_idx || call.truncated {
                continue;
            }
            let answered = if ids_recorded {
                seed.recorded_tool_calls.iter().filter(has_result).any(|c| c.source_tool_execution_id.as_deref() == block["id"].as_str())
            } else {
                seed.recorded_tool_calls.iter().filter(|c| c.tool_name == name).nth(position).is_some_and(|c| has_result(&c))
            };
            if !answered {
                terminal.insert(name);
            }
        }
    }
    terminal
}

fn differing_request_keys(sent: &JsonValue, recorded: &JsonValue) -> Vec<String> {
    let keys: BTreeSet<&String> = sent.as_object().into_iter().chain(recorded.as_object()).flat_map(|o| o.keys()).collect();
    keys.into_iter()
        .filter(|k| !matches!(k.as_str(), "model" | "stream" | "stream_options"))
        .filter(|k| sent.get(k.as_str()) != recorded.get(k.as_str()))
        .cloned()
        .collect()
}

fn last_block(messages: &mut [JsonValue]) -> Option<&mut serde_json::Map<String, JsonValue>> {
    messages.last_mut()?.get_mut("content")?.as_array_mut()?.last_mut()?.as_object_mut()
}

async fn post_messages(http: &reqwest::Client, req: &TurnRequest, body: &JsonValue) -> Result<JsonValue> {
    let mut attempt = 0u32;
    loop {
        let resp = post_anthropic_messages(http, req, body).await?;
        let status = resp.status();
        if (status.as_u16() == 429 || status.as_u16() == 529 || status.is_server_error()) && attempt < MAX_RETRIES {
            tokio::time::sleep(Duration::from_millis(RETRY_BASE_MS << attempt)).await;
            attempt += 1;
            continue;
        }
        if !status.is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(anyhow!("LLM proxy HTTP {status}: {txt}"));
        }
        return resp.json().await.context("decode /v1/messages response");
    }
}

async fn tool_result(
    http: &reqwest::Client,
    req: &TurnRequest,
    rpc_id: usize,
    call: &ParsedToolCall,
    input: &JsonValue,
    place: Option<crate::tool_order::Place>,
) -> Result<JsonValue> {
    let resp = mcp_tools_call(http, &req.mcp_url, &req.episode_token, rpc_id, &call.name, input.clone(), place).await?;
    let (content, is_error) = if let Some(rpc_err) = resp.get("error") {
        (json!({"ok": false, "error": "mcp_rpc_error", "detail": rpc_err}).to_string(), true)
    } else {
        let text = resp.text("/result/content/0/text").unwrap_or("{}");
        // The interceptor serialises every output as JSON, so a recorded string arrives quoted.
        let content = match serde_json::from_str::<JsonValue>(text) {
            Ok(JsonValue::String(raw)) => raw,
            _ => text.to_string(),
        };
        (content, resp.pointer("/result/isError").and_then(serde_json::Value::as_bool).unwrap_or(false))
    };
    let mut block = json!({"type": "tool_result", "tool_use_id": call.id, "content": content});
    if is_error {
        block["is_error"] = JsonValue::Bool(true);
    }
    Ok(block)
}

/// Every ending of a recorded-request turn names its stop reason and adds the reply to the transcript.
fn ended(reply: String, transcript: Vec<JsonValue>, tool_rounds: usize, stop_reason: &str) -> TurnResponse {
    TurnResponse { stop_reason: Some(stop_reason.to_string()), ..TurnResponse::replied(reply, transcript, tool_rounds) }
}

/// Replays the recorded request, extending only `messages` with each response and its tool results.
pub async fn run(http: &reqwest::Client, cfg: &NativeAgentConfig, req: &TurnRequest, turn: &RecordedTurn) -> Result<TurnResponse> {
    let mut body = turn.request.clone();
    let trailing_marker = body["messages"].as_array_mut().and_then(|m| last_block(m)).and_then(|b| b.get("cache_control").cloned());
    let mut transcript = req.messages.clone();
    let mut tool_rounds = 0usize;
    let mut repeated_batches = RepeatedBatchGuard::default();

    for round in 0..cfg.max_tool_rounds.max(1) {
        let resp = post_messages(http, req, &body).await?;
        let content = resp.get("content").and_then(|c| c.as_array()).cloned().unwrap_or_default();
        let text = content.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
        let tool_uses: Vec<&JsonValue> = content.iter().filter(|b| b["type"] == "tool_use").collect();
        let calls: Vec<ParsedToolCall> = tool_uses
            .iter()
            .enumerate()
            .map(|(i, b)| ParsedToolCall {
                id: b["id"].as_str().map_or_else(|| format!("toolu_{i}"), str::to_string),
                name: b["name"].as_str().unwrap_or("").to_string(),
                arguments_raw: crate::llm::tool_use_arguments(b),
            })
            .collect();

        let stop_reason = match resp["stop_reason"].as_str() {
            Some(reason @ ("max_tokens" | "refusal")) => Some(reason),
            _ if calls.is_empty() => Some("end_turn"),
            _ => None,
        };
        if let Some(stop_reason) = stop_reason {
            return Ok(ended(text, transcript, tool_rounds, stop_reason));
        }
        let is_terminal = |b: &JsonValue| b["name"].as_str().is_some_and(|n| turn.terminal_tools.contains(n));
        let terminal_reply = tool_uses
            .iter()
            .copied()
            .find(|b| is_terminal(b))
            .map(|b| if text.is_empty() { b.get("input").map_or_default(std::string::ToString::to_string) } else { text.clone() });
        // The other calls of a response that ends the turn still run, so their answers are recorded.
        let (tool_uses, calls): (Vec<&JsonValue>, Vec<ParsedToolCall>) =
            tool_uses.into_iter().zip(calls).filter(|(b, _)| terminal_reply.is_none() || !is_terminal(b)).unzip();

        if terminal_reply.is_none() {
            repeated_batches.observe(&calls, cfg.max_identical_tool_repeats)?;
        }

        let inputs: Vec<JsonValue> = tool_uses.iter().map(|b| b.or("input", json!({}))).collect();
        let mut places = crate::tool_order::Place::batch(cfg.parallel_tool_calls && calls.len() > 1);
        let futs = calls
            .iter()
            .zip(&inputs)
            .enumerate()
            .map(|(i, (call, input))| tool_result(http, req, 100 + round * 100 + i, call, input, places.next()));
        let mut results = tool_results(cfg.parallel_tool_calls, futs).await?;
        if !calls.is_empty() {
            tool_rounds += 1;
            let shown_text = (!text.is_empty() && terminal_reply.is_none()).then_some(text.as_str());
            transcript.push(assistant_tool_calls_message(shown_text, &calls));
            for (call, result) in calls.iter().zip(&results) {
                transcript.push(json!({"role": "tool", "tool_call_id": call.id, "content": result["content"]}));
            }
        }
        if let Some(reply) = terminal_reply {
            return Ok(ended(reply, transcript, tool_rounds, "terminal_tool"));
        }

        let messages = body["messages"].as_array_mut().context("recorded request has no messages")?;
        if trailing_marker.is_some()
            && let Some(block) = last_block(messages)
        {
            block.remove("cache_control");
        }
        messages.push(json!({"role": "assistant", "content": content}));
        if let Some(marker) = &trailing_marker
            && let Some(block) = results.last_mut().and_then(|b| b.as_object_mut())
        {
            block.insert("cache_control".into(), marker.clone());
        }
        messages.push(json!({"role": "user", "content": results}));
    }

    Ok(ended("[max tool rounds reached]".to_string(), transcript, tool_rounds, "max_tool_rounds"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_replay::RecordedModelCall;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::{Arc, Mutex};

    fn seed(response: &JsonValue, tool_calls: &JsonValue) -> TraceSeedSpec {
        let tools = json!([{"name": "lookup", "description": "Look up", "input_schema": {"type": "object"}}]);
        serde_json::from_value(json!({
            "id": "s",
            "openingMessages": [{"role": "user", "content": "hi"}],
            "recordedModelCalls": [
                {"protocol": "anthropic_messages",
                 "request": {"model": "m", "max_tokens": 10, "tools": tools, "messages": [{"role": "user", "content": "hi"}]},
                 "response": {"content": [{"type": "text", "text": "x"}], "stop_reason": "end_turn"}},
                {"protocol": "anthropic_messages", "request": {"model": "m", "messages": [{"role": "user", "content": "hi"}]}, "response": response}
            ],
            "recordedToolCalls": tool_calls,
        }))
        .unwrap()
    }

    fn variant(extra: &JsonValue) -> VariantSpec {
        let mut v = json!({"id": "v", "name": "v", "model": "c", "system_prompt": ""});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        serde_json::from_value(v).unwrap()
    }

    fn anthropic() -> LlmSpec {
        LlmSpec::Anthropic { base_url: "http://127.0.0.1:9".into(), api_key_env: "UNSET".into() }
    }

    #[test]
    fn terminal_tools_are_last_response_tools_without_recorded_results() {
        let last = json!({"content": [
            {"type": "tool_use", "id": "a", "name": "lookup", "input": {}},
            {"type": "tool_use", "id": "b", "name": "finish", "input": {}}
        ], "stop_reason": "tool_use"});
        let mut s = seed(&last, &json!([{"callIndex": 0, "toolName": "lookup", "output": "ok"}]));
        let turn = RecordedTurn::from_seed(&s, &variant(&json!({})), &anthropic()).unwrap();
        assert_eq!(turn.terminal_tools, HashSet::from(["finish".to_string()]));
        assert_eq!(turn.request["model"], "c");
        let aliased = variant(&json!({"tool_surface": {"aliases": {"finish": "done"}}}));
        assert_eq!(RecordedTurn::from_seed(&s, &aliased, &anthropic()).unwrap().terminal_tools, HashSet::from(["done".to_string()]));
        s.recorded_model_calls[1].truncated = true;
        assert!(RecordedTurn::from_seed(&s, &variant(&json!({})), &anthropic()).unwrap().terminal_tools.is_empty());
    }

    #[test]
    fn applies_only_to_an_unchanged_untruncated_anthropic_opening_on_an_anthropic_backend() {
        let s = seed(&json!({"content": []}), &json!([]));
        let v = variant(&json!({}));
        assert!(RecordedTurn::from_seed(&s, &v, &anthropic()).is_some());
        let simulated = LlmSpec::default();
        assert!(RecordedTurn::from_seed(&s, &v, &simulated).is_none());
        let mut truncated = s.clone();
        truncated.recorded_model_calls[0].truncated = true;
        assert!(RecordedTurn::from_seed(&truncated, &v, &anthropic()).is_none());
        let unknown = TraceSeedSpec { truncated: true, ..s.clone() };
        assert!(RecordedTurn::from_seed(&unknown, &v, &anthropic()).is_none());
        let mut located = unknown.clone();
        located.recorded_model_calls[1].truncated = true;
        assert!(RecordedTurn::from_seed(&located, &v, &anthropic()).is_some());
        let mut openai = s.clone();
        openai.recorded_model_calls[0] = RecordedModelCall { protocol: "openai_chat".into(), ..openai.recorded_model_calls[0].clone() };
        assert!(RecordedTurn::from_seed(&openai, &v, &anthropic()).is_none());
        for changed in [
            TraceSeedSpec { mode: TraceSeedMode::Branch, ..s.clone() },
            TraceSeedSpec { override_user_message: Some("other".into()), ..s.clone() },
            TraceSeedSpec { branch_turn_index: Some(1), ..s.clone() },
            TraceSeedSpec { opening_messages: vec![], ..s.clone() },
            TraceSeedSpec { recorded_model_calls: vec![], ..s },
        ] {
            assert!(RecordedTurn::from_seed(&changed, &v, &anthropic()).is_none());
        }
    }

    #[test]
    fn applies_the_tool_surface_and_names_the_variant_fields_it_ignores() {
        let s = seed(&json!({"content": []}), &json!([]));
        let v = variant(
            &json!({"system_prompt": "unused", "tool_surface": {"aliases": {"lookup": "find"}, "helpTextOverrides": {"lookup": "Find it"}}}),
        );
        let turn = RecordedTurn::from_seed(&s, &v, &anthropic()).unwrap();
        assert_eq!(turn.request["tools"], json!([{"name": "find", "description": "Find it", "input_schema": {"type": "object"}}]));
        let fidelity = turn.fidelity(Some(&turn.request));
        assert_eq!(fidelity.differing_keys, vec!["tools".to_string()]);
        assert_eq!(fidelity.ignored_variant_fields, vec!["system_prompt".to_string()]);
        assert_eq!(RecordedTurn::from_seed(&s, &variant(&json!({})), &anthropic()).unwrap().ignored_variant_fields, Vec::<String>::new());
    }

    #[test]
    fn aliases_rename_a_forced_tool_and_earlier_calls_in_the_recorded_request() {
        let mut s = seed(&json!({"content": []}), &json!([]));
        let request = &mut s.recorded_model_calls[0].request;
        request["tool_choice"] = json!({"type": "tool", "name": "lookup"});
        request["messages"] = json!([
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "a", "name": "lookup", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": "ok"}]}
        ]);
        let turn = RecordedTurn::from_seed(&s, &variant(&json!({"tool_surface": {"aliases": {"lookup": "find"}}})), &anthropic()).unwrap();
        assert_eq!(turn.request["tool_choice"], json!({"type": "tool", "name": "find"}));
        assert_eq!(turn.request["messages"][1]["content"][0]["name"], "find");
        assert_eq!(turn.request["tools"][0]["name"], "find");
    }

    #[test]
    fn summary_counts_checked_episodes_and_names_carried_ones() {
        let checked = RecordedRequestReplay { first_request_matched: Some(true), ..Default::default() };
        let ignored = RecordedRequestReplay {
            first_request_matched: Some(false),
            ignored_variant_fields: vec!["system_prompt".into()],
            ..Default::default()
        };
        let summary =
            RequestFidelitySummary::from_records([("a", &checked), ("b", &ignored), ("b", &RecordedRequestReplay::default())], 3).unwrap();
        assert_eq!(summary.description(), "First request matched the recording in 1 of 2 replay episodes (3 carried episodes not checked)");
        assert_eq!(summary.ignored_description().unwrap(), "Variant fields not applied to recorded requests: b (system_prompt)");
        assert!(RequestFidelitySummary::from_records([("a", &RecordedRequestReplay::default())], 0).is_none());
        let carried_only = RequestFidelitySummary::from_records([("a", &RecordedRequestReplay::default())], 2).unwrap();
        assert_eq!(carried_only.description(), "First request was not checked in any replay episode (2 carried episodes not checked)");
    }

    #[test]
    fn an_incomplete_recorded_response_does_not_block_the_request() {
        let mut s = seed(&json!({"content": []}), &json!([]));
        s.recorded_model_calls[0].response = json!({"content": [{"type": "text", "text": "cut"}], "stop_reason": "max_tokens"});
        assert!(RecordedTurn::from_seed(&s, &variant(&json!({})), &anthropic()).is_some());
    }

    #[test]
    fn a_repeated_tool_is_terminal_when_its_last_call_has_no_result() {
        let use_block = |id: &str| json!({"type": "tool_use", "id": id, "name": "lookup", "input": {}});
        let mut s = seed(&json!({"content": [use_block("b")], "stop_reason": "tool_use"}), &json!([]));
        s.recorded_model_calls[0].response = json!({"content": [use_block("a")], "stop_reason": "tool_use"});
        let with = |calls: JsonValue| {
            let s = TraceSeedSpec { recorded_tool_calls: serde_json::from_value(calls).unwrap(), ..s.clone() };
            terminal_tools(&s).into_iter().map(str::to_string).collect::<Vec<_>>()
        };
        assert_eq!(with(json!([{"callIndex": 0, "toolName": "lookup", "output": "ok"}])), vec!["lookup"]);
        assert_eq!(with(json!([{"callIndex": 0, "toolName": "lookup", "output": "ok", "sourceToolExecutionId": "a"}])), vec!["lookup"]);
        assert_eq!(
            with(json!([{"callIndex": 0, "toolName": "lookup", "output": "ok", "sourceToolExecutionId": "b"}])),
            Vec::<String>::new()
        );
        assert_eq!(
            with(json!([{"callIndex": 0, "toolName": "lookup", "output": "1"}, {"callIndex": 1, "toolName": "lookup", "output": "2"}])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn fidelity_ignores_model_and_streaming_only() {
        let recorded = json!({"model": "a", "stream": true, "system": "s", "max_tokens": 5});
        assert_eq!(
            differing_request_keys(&json!({"model": "b", "stream": false, "system": "s", "max_tokens": 5}), &recorded),
            Vec::<String>::new()
        );
        assert_eq!(
            differing_request_keys(&json!({"model": "a", "system": "t", "max_tokens": 5, "temperature": 0}), &recorded),
            vec!["system".to_string(), "temperature".to_string()]
        );
    }

    async fn serve(responses: Vec<JsonValue>) -> (String, Arc<Mutex<Vec<JsonValue>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let responses = Arc::new(responses);
        let app = Router::new()
            .route(
                "/v1/messages",
                post(move |Json(body): Json<JsonValue>| {
                    let seen = Arc::clone(&seen_clone);
                    let responses = Arc::clone(&responses);
                    async move {
                        let mut s = seen.lock().unwrap();
                        s.push(body);
                        Json(responses[(s.len() - 1).min(responses.len() - 1)].clone())
                    }
                }),
            )
            .route(
                "/mcp",
                post(|Json(rpc): Json<JsonValue>| async move {
                    Json(json!({"jsonrpc": "2.0", "id": rpc["id"], "result": {"content": [{"type": "text", "text": "{}"}], "isError": false}}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    fn request(base: &str) -> TurnRequest {
        TurnRequest {
            episode_token: "t".into(),
            scenario_id: "s".into(),
            variant_id: "v".into(),
            trial: 0,
            openai_base_url: format!("{base}/v1"),
            anthropic_base_url: base.into(),
            mcp_url: format!("{base}/mcp"),
            model: "c".into(),
            system_prompt: String::new(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            clock_now: None,
            recorded_turn: None,
            turn_index: 0,
            state: serde_json::Value::Null,
        }
    }

    #[tokio::test]
    async fn other_calls_run_before_a_terminal_tool_ends_the_turn() {
        let last =
            json!({"content": [{"type": "tool_use", "id": "f", "name": "finish", "input": {"answer": "done"}}], "stop_reason": "tool_use"});
        let turn = RecordedTurn::from_seed(&seed(&last, &json!([])), &variant(&json!({})), &anthropic()).unwrap();
        let (base, seen) = serve(vec![json!({"content": [
            {"type": "tool_use", "id": "a", "name": "lookup", "input": {}},
            {"type": "tool_use", "id": "f", "name": "finish", "input": {"answer": "done"}}
        ], "stop_reason": "tool_use"})])
        .await;
        let resp = run(&reqwest::Client::new(), &NativeAgentConfig::default(), &request(&base), &turn).await.unwrap();
        assert_eq!(
            (resp.reply.as_str(), resp.stop_reason.as_deref(), resp.tool_rounds),
            (r#"{"answer":"done"}"#, Some("terminal_tool"), 1)
        );
        let ran: Vec<&JsonValue> = resp.messages.iter().filter(|m| m["role"] == "tool").map(|m| &m["tool_call_id"]).collect();
        assert_eq!(ran, vec![&json!("a")]);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn stops_on_max_tokens_and_refusal_and_at_the_round_limit() {
        let turn = RecordedTurn::from_seed(&seed(&json!({"content": []}), &json!([])), &variant(&json!({})), &anthropic()).unwrap();
        let cfg = NativeAgentConfig { max_tool_rounds: 2, max_identical_tool_repeats: 0, ..NativeAgentConfig::default() };
        for reason in ["max_tokens", "refusal"] {
            let (base, seen) = serve(vec![json!({"content": [{"type": "text", "text": "partial"}], "stop_reason": reason})]).await;
            let resp = run(&reqwest::Client::new(), &cfg, &request(&base), &turn).await.unwrap();
            assert_eq!((resp.reply.as_str(), resp.stop_reason.as_deref()), ("partial", Some(reason)));
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
        let tool = json!({"content": [{"type": "tool_use", "id": "a", "name": "lookup", "input": {}}], "stop_reason": "tool_use"});
        let (base, seen) = serve(vec![tool]).await;
        let resp = run(&reqwest::Client::new(), &cfg, &request(&base), &turn).await.unwrap();
        assert_eq!(resp.stop_reason.as_deref(), Some("max_tool_rounds"));
        assert_eq!((resp.tool_rounds, seen.lock().unwrap().len()), (2, 2));
    }
}
