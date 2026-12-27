//! Transparent local MITM wire proxy (`rsim proxy`).
//! Relays `OpenAI` Chat, `OpenAI` Responses, and Anthropic Messages traffic with optional spend caps,
//! recording full wire bodies into canonical `TraceSeedSpec` JSONL usable by `rsim step-replay` and `rsim run`.

use crate::json::JsonExt;
use crate::llm::{LlmBackend, LlmUsage};
use crate::mutate::{ContextMutation, ToolSurfaceMutation};
use crate::spec::{LlmSpec, RunSpec, ScenarioSpec, SearchStrategy, TargetSpec, ToolMode, ToolSpec, VariantSpec, WorldSpec};
use crate::sync::LockExt;
use crate::trace_replay::{
    RecordedModelCall, RecordedOutcomeSeed, RecordedToolCallSeed, ReplayArgMismatchPolicy, ReplayOnMissPolicy, TraceSeedFollowUpTurn,
    TraceSeedMode, TraceSeedSpec,
};
use crate::wire::{
    DiscoveredTool, ExtractedToolExchange, SseUsage, WireProtocol, extract_response_text, extract_text_content, extract_tool_exchanges,
    inspect_request_metadata, reconstruct_sse_reply, unix_ms,
};
use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures::StreamExt;
use serde_json::{Map, Value as JsonValue, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

#[derive(Debug, Clone, Default)]
pub struct ModelSpend {
    pub calls: u64,
    pub usage: LlmUsage,
}

#[derive(Debug, Clone)]
pub struct CapturedCall {
    pub session_id: String,
    pub protocol: WireProtocol,
    pub model: String,
    pub request: JsonValue,
    pub response: Option<JsonValue>,
    pub system_prompt: Option<String>,
    pub user_opening: Option<String>,
    pub discovered_tools: Vec<DiscoveredTool>,
    pub exchanges: Vec<ExtractedToolExchange>,
    pub status: u16,
    pub latency_ms: u64,
    pub captured_at_ms: u64,
    pub usage: Option<LlmUsage>,
    pub unmetered: bool,
    pub truncated: bool,
}

fn captured_follow_ups(call: &CapturedCall) -> Vec<TraceSeedFollowUpTurn> {
    let field = if call.protocol == WireProtocol::OpenAiResponses { "input" } else { "messages" };
    let mut seen_opening = false;
    let mut replies = Vec::new();
    let mut turns = Vec::new();
    for message in call.request[field].as_array().into_iter().flatten() {
        let Some(role @ ("user" | "assistant")) = message["role"].as_str() else { continue };
        let Some(text) = extract_text_content(message.get("content")) else { continue };
        match role {
            "assistant" if seen_opening && !text.is_empty() => replies.push(text),
            "user" if seen_opening => {
                turns.push(TraceSeedFollowUpTurn {
                    recorded_assistant_reply: (!replies.is_empty()).then(|| replies.join("\n")),
                    next_user_message: text,
                    recorded_at: None,
                });
                replies.clear();
            }
            "user" => seen_opening = true,
            _ => {}
        }
    }
    turns
}

fn is_proxy_session_id(id: &str) -> bool {
    id.strip_prefix("sess_").is_some_and(|s| s.len() == 10 && s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')))
}

fn captured_seed_id(session_id: &str, opening: &str, digest_chars: usize) -> String {
    let mut h = Sha256::new();
    h.update(session_id.as_bytes());
    h.update(opening.as_bytes());
    format!("simseed_{}", &hex::encode(h.finalize())[..digest_chars])
}

fn captured_seed_id_indexed(session_id: &str, opening: &str, index: usize, digest_chars: usize) -> String {
    let mut h = Sha256::new();
    h.update((session_id.len() as u64).to_be_bytes());
    h.update(session_id.as_bytes());
    h.update((opening.len() as u64).to_be_bytes());
    h.update(opening.as_bytes());
    h.update((index as u64).to_be_bytes());
    format!("simseed_{}", &hex::encode(h.finalize())[..digest_chars])
}

fn conversation_messages(call: &CapturedCall) -> &[JsonValue] {
    let field = if call.protocol == WireProtocol::OpenAiResponses { "input" } else { "messages" };
    call.request[field].as_array().map_or(&[], Vec::as_slice)
}

fn is_opening_turn(call: &CapturedCall) -> bool {
    !conversation_messages(call).iter().any(|m| {
        matches!(m["role"].as_str(), Some("assistant" | "tool"))
            || matches!(m["type"].as_str(), Some("function_call" | "function_call_output"))
    })
}

fn response_tool_call_ids(protocol: WireProtocol, response: &JsonValue) -> Vec<String> {
    let mut ids = Vec::new();
    match protocol {
        WireProtocol::OpenAiChat => {
            if let Some(calls) = response["choices"][0]["message"]["tool_calls"].as_array() {
                for c in calls {
                    if let Some(id) = c["id"].as_str().filter(|s| !s.is_empty()) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
        WireProtocol::AnthropicMessages => {
            if let Some(blocks) = response["content"].as_array() {
                for b in blocks {
                    if b["type"].as_str() == Some("tool_use")
                        && let Some(id) = b["id"].as_str().filter(|s| !s.is_empty())
                    {
                        ids.push(id.to_string());
                    }
                }
            }
        }
        WireProtocol::OpenAiResponses => {
            if let Some(items) = response["output"].as_array() {
                for item in items {
                    if item["type"].as_str() == Some("function_call")
                        && let Some(id) = item["call_id"].as_str().or_else(|| item["id"].as_str()).filter(|s| !s.is_empty())
                    {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }
    ids
}

fn suffix_tool_call_ids(protocol: WireProtocol, messages: &[JsonValue]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for m in messages {
        match protocol {
            WireProtocol::OpenAiChat => {
                if let Some(calls) = m["tool_calls"].as_array() {
                    for c in calls {
                        if let Some(id) = c["id"].as_str().filter(|s| !s.is_empty()) {
                            ids.insert(id.to_string());
                        }
                    }
                }
                if let Some(id) = m["tool_call_id"].as_str().filter(|s| !s.is_empty()) {
                    ids.insert(id.to_string());
                }
            }
            WireProtocol::AnthropicMessages => {
                if let Some(blocks) = m["content"].as_array() {
                    for b in blocks {
                        if b["type"].as_str() == Some("tool_use")
                            && let Some(id) = b["id"].as_str().filter(|s| !s.is_empty())
                        {
                            ids.insert(id.to_string());
                        }
                        if b["type"].as_str() == Some("tool_result")
                            && let Some(id) = b["tool_use_id"].as_str().filter(|s| !s.is_empty())
                        {
                            ids.insert(id.to_string());
                        }
                    }
                }
            }
            WireProtocol::OpenAiResponses => {
                if matches!(m["type"].as_str(), Some("function_call" | "function_call_output"))
                    && let Some(id) = m["call_id"].as_str().or_else(|| m["id"].as_str()).filter(|s| !s.is_empty())
                {
                    ids.insert(id.to_string());
                }
            }
        }
    }
    ids
}

fn response_continuation_match(prev: &CapturedCall, next_suffix: &[JsonValue]) -> Option<u8> {
    let Some(ref resp) = prev.response else {
        return Some(1);
    };
    let prev_ids = response_tool_call_ids(prev.protocol, resp);
    if !prev_ids.is_empty() {
        let next_ids = suffix_tool_call_ids(prev.protocol, next_suffix);
        if !next_ids.is_empty() {
            if prev_ids.iter().all(|id| next_ids.contains(id)) {
                return Some(2);
            }
            if prev_ids.iter().any(|id| next_ids.contains(id)) {
                return Some(1);
            }
            return None;
        }
    }
    if let Some(prev_text) = extract_response_text(prev.protocol, resp).filter(|t| !t.is_empty()) {
        let assistant_texts: Vec<String> = next_suffix
            .iter()
            .filter(|m| m["role"].as_str() == Some("assistant"))
            .filter_map(|m| extract_text_content(m.get("content")))
            .filter(|t| !t.is_empty())
            .collect();
        if !assistant_texts.is_empty() {
            return Some(if assistant_texts.iter().any(|t| t == &prev_text) { 2 } else { 0 });
        }
    }
    Some(1)
}

fn continues_chain(prev: &CapturedCall, next: &CapturedCall) -> Option<(bool, u8, usize)> {
    if prev.protocol != next.protocol {
        return None;
    }
    if next.protocol == WireProtocol::OpenAiResponses
        && let Some(linked_id) = next.request["previous_response_id"].as_str().filter(|s| !s.is_empty())
    {
        if prev.response.as_ref().and_then(|r| r["id"].as_str()) == Some(linked_id) {
            return Some((true, 3, usize::MAX));
        }
        return (prev.request == next.request && !(prev.response.is_some() && (200..300).contains(&prev.status))).then_some((false, 1, 0));
    }
    if prev.system_prompt != next.system_prompt || prev.discovered_tools.is_empty() != next.discovered_tools.is_empty() {
        return None;
    }
    let prev_msgs = conversation_messages(prev);
    let next_msgs = conversation_messages(next);
    if prev_msgs.is_empty() && !next_msgs.is_empty() {
        if prev.protocol == WireProtocol::OpenAiResponses && prev.request["input"].is_string() && !is_opening_turn(next) {
            let resp_match = response_continuation_match(prev, next_msgs)?;
            return Some((true, resp_match, 1));
        }
        return None;
    }
    if prev_msgs.is_empty() || next_msgs.is_empty() {
        let succeeded = prev.response.is_some() && (200..300).contains(&prev.status);
        return (!succeeded).then_some((false, 1, 0));
    }
    if next_msgs.len() > prev_msgs.len() {
        if next_msgs[..prev_msgs.len()] == *prev_msgs {
            let resp_match = response_continuation_match(prev, &next_msgs[prev_msgs.len()..])?;
            Some((true, resp_match, prev_msgs.len()))
        } else {
            None
        }
    } else if next_msgs.len() == prev_msgs.len() && next_msgs == prev_msgs {
        let completed_opening = is_opening_turn(prev) && prev.response.is_some() && (200..300).contains(&prev.status);
        (!completed_opening).then_some((false, 1, prev_msgs.len()))
    } else {
        None
    }
}

fn captured_follow_ups_for_chain(group: &[&CapturedCall]) -> Vec<TraceSeedFollowUpTurn> {
    let has_linked = group
        .iter()
        .skip(1)
        .any(|c| c.protocol == WireProtocol::OpenAiResponses && c.request["previous_response_id"].as_str().is_some_and(|s| !s.is_empty()));
    if !has_linked {
        return group.iter().rev().find(|c| !conversation_messages(c).is_empty()).map_or_else(Vec::new, |c| captured_follow_ups(c));
    }
    let mut turns = captured_follow_ups(group[0]);
    let mut pending_replies = Vec::new();
    if let Some(reply) = group[0].response.as_ref().and_then(|r| extract_response_text(group[0].protocol, r)).filter(|t| !t.is_empty()) {
        pending_replies.push(reply);
    }
    for pair in group.windows(2) {
        let (prev, call) = (pair[0], pair[1]);
        if call.request == prev.request {
            if let Some(reply) = call.response.as_ref().and_then(|r| extract_response_text(call.protocol, r)).filter(|t| !t.is_empty()) {
                pending_replies.clear();
                pending_replies.push(reply);
            }
            continue;
        }
        if call.protocol == WireProtocol::OpenAiResponses && call.request["previous_response_id"].as_str().is_some_and(|s| !s.is_empty()) {
            if let Some(text) = call.request["input"].as_str().filter(|t| !t.is_empty()) {
                turns.push(TraceSeedFollowUpTurn {
                    recorded_assistant_reply: (!pending_replies.is_empty()).then(|| pending_replies.join("\n")),
                    next_user_message: text.to_string(),
                    recorded_at: None,
                });
                pending_replies.clear();
            } else if let Some(items) = call.request["input"].as_array() {
                for item in items {
                    let Some(role @ ("user" | "assistant")) = item["role"].as_str() else { continue };
                    let Some(text) = extract_text_content(item.get("content")).filter(|t| !t.is_empty()) else { continue };
                    match role {
                        "assistant" => pending_replies.push(text),
                        "user" => {
                            turns.push(TraceSeedFollowUpTurn {
                                recorded_assistant_reply: (!pending_replies.is_empty()).then(|| pending_replies.join("\n")),
                                next_user_message: text,
                                recorded_at: None,
                            });
                            pending_replies.clear();
                        }
                        _ => {}
                    }
                }
            }
        } else {
            turns = captured_follow_ups(call);
            pending_replies.clear();
        }
        if let Some(reply) = call.response.as_ref().and_then(|r| extract_response_text(call.protocol, r)).filter(|t| !t.is_empty()) {
            pending_replies.push(reply);
        }
    }
    turns
}

fn partition_conversation_chains<'a>(group: Vec<&'a CapturedCall>) -> Vec<Vec<&'a CapturedCall>> {
    let mut chains: Vec<Vec<&'a CapturedCall>> = Vec::new();
    for call in group {
        let best = chains
            .iter()
            .enumerate()
            .filter_map(|(idx, chain)| chain.last().and_then(|prev| continues_chain(prev, call)).map(|score| (idx, score)))
            .max_by(|(idx_a, score_a), (idx_b, score_b)| score_a.cmp(score_b).then_with(|| idx_b.cmp(idx_a)));
        if let Some((idx, _)) = best {
            chains[idx].push(call);
        } else {
            chains.push(vec![call]);
        }
    }
    chains
}

/// Old local exports stamped the entire capture with one session ID. Only split a complete,
/// matching batch: a shared source alone is normally a genuine conversation.
pub(crate) fn legacy_proxy_session(seeds: &[TraceSeedSpec]) -> bool {
    let Some(session) = seeds.first().and_then(|seed| seed.source_conversation_id.as_deref()) else {
        return false;
    };
    seeds.len() > 1
        && is_proxy_session_id(session)
        && seeds.iter().all(|seed| {
            let user = match seed.opening_messages.as_slice() {
                [user] => user,
                [system, user] if system["role"] == "system" && system["content"].is_string() => user,
                _ => return false,
            };
            seed.source_conversation_id.as_deref() == Some(session)
                && seed.mode == TraceSeedMode::Replay
                && seed.branch_turn_index.is_none()
                && seed.override_user_message.is_none()
                && seed.recorded_at.as_deref().is_some_and(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).is_ok())
                && seed.recorded_outcome.stop_reason.as_deref() == Some("completed")
                && seed.recorded_outcome.cost_usd.is_some()
                && seed.recorded_outcome.latency_ms.is_some()
                && user["role"] == "user"
                && user["content"].as_str().is_some_and(|opening| !opening.is_empty() && seed.id == captured_seed_id(session, opening, 12))
        })
}

#[derive(Clone)]
pub struct ProxyConfig {
    /// Prices captured calls; carries any `--model-pricing` overrides.
    pub meter: Arc<LlmBackend>,
    pub budget_usd: Option<f64>,
    unknown_spend: Arc<AtomicBool>,
    pub openai_upstream: String,
    pub anthropic_upstream: String,
    pub session_id: String,
    pub http: reqwest::Client,
    pub captured_requests: Arc<AtomicU64>,
    pub extracted_exchanges: Arc<AtomicU64>,
    pub unmetered_streams: Arc<AtomicU64>,
    pub partial_streams: Arc<AtomicU64>,
    pub spend: Arc<Mutex<BTreeMap<String, ModelSpend>>>,
    pub open_streams: Arc<AtomicU64>,
    pub calls: Arc<Mutex<Vec<CapturedCall>>>,
}

debug_fields!(ProxyConfig, captured_requests, extracted_exchanges, unmetered_streams);

impl ProxyConfig {
    #[must_use]
    pub fn new(openai_upstream: String, anthropic_upstream: String) -> Self {
        Self {
            meter: Arc::new(LlmBackend::new(LlmSpec::default())),
            budget_usd: None,
            unknown_spend: Arc::default(),
            openai_upstream,
            anthropic_upstream,
            session_id: format!("sess_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
            http: reqwest::Client::builder().redirect(crate::llm::same_origin_redirects()).build().expect("reqwest client"),
            captured_requests: Arc::new(AtomicU64::new(0)),
            extracted_exchanges: Arc::new(AtomicU64::new(0)),
            unmetered_streams: Arc::new(AtomicU64::new(0)),
            partial_streams: Arc::new(AtomicU64::new(0)),
            spend: Arc::new(Mutex::new(BTreeMap::new())),
            open_streams: Arc::new(AtomicU64::new(0)),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[must_use]
    pub fn total_cost_usd(&self) -> f64 {
        let map = self.spend.locked();
        crate::budget::usd_from_micros(map.values().fold(0u64, |sum, s| sum.saturating_add(s.usage.cost_microdollars)))
    }
    /// Waits up to `limit` for relayed streams to finish recording so exit summaries and output files include them.
    pub async fn wait_for_open_streams(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while self.open_streams.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[must_use]
    pub fn spend_report(&self) -> String {
        let spend = self.spend.locked();
        let total = spend.values().fold(0u64, |sum, s| sum.saturating_add(s.usage.cost_microdollars));
        let calls = spend.values().fold(0u64, |sum, s| sum.saturating_add(s.calls));
        let mut out = format!("  [spend] total=${:.4} over {calls} metered call(s)\n", crate::budget::usd_from_micros(total));
        for (model, s) in spend.iter() {
            let u = &s.usage;
            let _ = writeln!(
                out,
                "  [spend]   {model}: {} call(s), {} input tokens ({} cache write, {} cache read), {} output tokens, ${:.4}",
                s.calls,
                u.input_tokens,
                u.cache_write_tokens,
                u.cache_read_tokens,
                u.output_tokens,
                crate::budget::usd_from_micros(u.cost_microdollars)
            );
        }
        let unmetered = self.unmetered_streams.load(Ordering::Relaxed);
        if unmetered > 0 {
            let _ = writeln!(out, "  [spend] {unmetered} streamed call(s) returned no usage and are not in the total");
        }
        let partial = self.partial_streams.load(Ordering::Relaxed);
        if partial > 0 {
            let _ = writeln!(out, "  [spend] {partial} streamed call(s) ended before their final usage report; excluded from total");
        }
        for model in self.meter.unpriced_models() {
            let _ = writeln!(
                out,
                "  [spend] warning: no built-in price for model {model:?}; the generic rate was used. Pass --model-pricing for accurate costs."
            );
        }
        out
    }

    /// Export captured calls as canonical `TraceSeedSpec` records (preserving full wire bodies
    /// so both `rsim step-replay` and `rsim run` work on local captures).
    #[must_use]
    pub fn export_trace_seeds(&self) -> Vec<TraceSeedSpec> {
        let calls = self.calls.locked();
        let mut response_opening: HashMap<(&str, &str), String> = HashMap::new();
        let mut groups: BTreeMap<(String, String), Vec<&CapturedCall>> = BTreeMap::new();
        for call in calls.iter() {
            let inherited = (call.protocol == WireProtocol::OpenAiResponses)
                .then(|| call.request["previous_response_id"].as_str())
                .flatten()
                .and_then(|prev_id| response_opening.get(&(call.session_id.as_str(), prev_id)))
                .cloned();
            let opening = inherited.unwrap_or_else(|| call.user_opening.clone().unwrap_or_default());
            if call.protocol == WireProtocol::OpenAiResponses
                && let Some(resp_id) = call.response.as_ref().and_then(|r| r["id"].as_str())
                && !resp_id.is_empty()
            {
                response_opening.insert((call.session_id.as_str(), resp_id), opening.clone());
            }
            groups.entry((call.session_id.clone(), opening)).or_default().push(call);
        }

        let mut seeds = Vec::new();
        for ((session_id, opening), raw_group) in groups {
            let chains = partition_conversation_chains(raw_group);
            for (chain_idx, group) in chains.into_iter().enumerate() {
                let first = group[0];
                // WHY: a caller-specified route resembling an old capture ID must not trigger the legacy split.
                let digest_chars = if session_id != self.session_id && is_proxy_session_id(&session_id) { 24 } else { 12 };
                let id = captured_seed_id_indexed(&session_id, &opening, chain_idx, digest_chars);

                let mut seen_ex = HashSet::new();
                let mut recorded_tool_calls = Vec::new();
                let mut recorded_model_calls = Vec::new();

                for c in &group {
                    for ex in &c.exchanges {
                        let sig = format!("{}:{}:{}", ex.call_id, ex.tool_name, ex.arguments);
                        if seen_ex.insert(sig) {
                            let call_index = recorded_tool_calls.len();
                            recorded_tool_calls.push(RecordedToolCallSeed {
                                call_index,
                                tool_name: ex.tool_name.clone(),
                                input: ex.arguments.as_object().cloned(),
                                output: if ex.is_error { None } else { Some(ex.result.clone()) },
                                is_error: ex.is_error,
                                error_text: if ex.is_error { Some(ex.result.to_string()) } else { None },
                                pre_branch: false,
                                truncated: false,
                                source_tool_execution_id: Some(ex.call_id.clone()),
                                duration_ms: None,
                            });
                        }
                    }
                    if let Some(ref resp) = c.response {
                        recorded_model_calls.push(RecordedModelCall {
                            protocol: c.protocol.as_str().to_string(),
                            request: c.request.clone(),
                            response: resp.clone(),
                            truncated: c.truncated,
                        });
                    }
                }

                let final_output = group
                    .iter()
                    .rev()
                    .find_map(|c| c.response.as_ref().and_then(|r| extract_response_text(c.protocol, r)))
                    .unwrap_or_default();
                let total_cost: f64 =
                    group.iter().filter_map(|c| c.usage.as_ref()).map(|u| crate::budget::usd_from_micros(u.cost_microdollars)).sum();
                let total_ms: f64 = group.iter().map(|c| c.latency_ms as f64).sum();
                let tool_names: Vec<String> = recorded_tool_calls.iter().map(|c| c.tool_name.clone()).collect();

                let mut opening_messages = Vec::new();
                if let Some(ref sys) = first.system_prompt
                    && !sys.is_empty()
                {
                    opening_messages.push(json!({"role": "system", "content": sys}));
                }
                if !opening.is_empty() {
                    opening_messages.push(json!({"role": "user", "content": opening}));
                }

                seeds.push(TraceSeedSpec {
                    id,
                    truncated: group.iter().any(|c| c.truncated),
                    mode: TraceSeedMode::Replay,
                    source_conversation_id: (session_id != self.session_id).then_some(session_id.clone()),
                    recorded_at: Some(chrono::Utc::now().to_rfc3339()),
                    branch_turn_index: None,
                    override_user_message: None,
                    opening_messages,
                    recorded_follow_up_turns: captured_follow_ups_for_chain(&group),
                    recorded_tool_calls,
                    recorded_model_calls,
                    recorded_outcome: RecordedOutcomeSeed {
                        final_output,
                        reply_commitment: None,
                        stop_reason: Some("completed".to_string()),
                        tool_names,
                        cost_usd: Some(total_cost),
                        latency_ms: Some(total_ms),
                    },
                    arg_mismatch_policy: ReplayArgMismatchPolicy::default(),
                    on_miss: ReplayOnMissPolicy::default(),
                    tool_arg_defaults: HashMap::default(),
                    ignored_argument_names: Vec::new(),
                });
            }
        }
        seeds
    }

    /// Write captured trace seeds as JSONL (`.jsonl`) or JSON array (`.json`).
    pub fn write_seeds(&self, out_path: &Path) -> Result<usize> {
        let seeds = self.export_trace_seeds();
        create_parent_dir(out_path)?;
        let is_jsonl = out_path.extension().and_then(|e| e.to_str()) == Some("jsonl");
        let text = if is_jsonl { seeds_as_jsonl(&seeds)? } else { serde_json::to_string_pretty(&seeds)? };
        std::fs::write(out_path, text).with_context(|| format!("write seeds {}", out_path.display()))?;
        Ok(seeds.len())
    }

    /// Draft a clean, runnable `RunSpec` from captured traffic—using the actual provider captured,
    /// zero demo traits, and `Recorded` tool definitions matching captured schemas.
    pub fn draft_spec(&self, name: &str, seeds_file: Option<&str>) -> RunSpec {
        let calls = self.calls.locked();
        let first = calls.first();
        let captured_protocol = first.map_or(WireProtocol::OpenAiChat, |c| c.protocol);
        let model = first.map_or_else(|| "claude-sonnet-5-5".to_string(), |c| c.model.clone());
        let system_prompt =
            calls.iter().find_map(|c| c.system_prompt.clone()).unwrap_or_else(|| "You are a helpful assistant.".to_string());

        let llm = if captured_protocol == WireProtocol::AnthropicMessages {
            LlmSpec::Anthropic { base_url: self.anthropic_upstream.clone(), api_key_env: "ANTHROPIC_API_KEY".to_string() }
        } else {
            LlmSpec::OpenAi { base_url: self.openai_upstream.clone(), api_key_env: "OPENAI_API_KEY".to_string() }
        };

        let mut tool_map: BTreeMap<String, DiscoveredTool> = BTreeMap::new();
        for c in calls.iter() {
            for t in &c.discovered_tools {
                tool_map.entry(t.name.clone()).or_insert_with(|| t.clone());
            }
        }
        let tools: Vec<ToolSpec> = tool_map
            .into_values()
            .map(|t| {
                let input_schema = t.parameters.as_object().cloned().unwrap_or_else(Map::new);
                ToolSpec { name: t.name, description: t.description, read_only: false, mode: ToolMode::Recorded { input_schema } }
            })
            .collect();
        drop(calls);

        let scenarios = if seeds_file.is_some() { Vec::new() } else { self.captured_scenarios() };

        RunSpec {
            name: name.to_string(),
            trials: 1,
            concurrency: 16,
            strategy: SearchStrategy::Full,
            wave_cache_warming: true,
            budget_usd: 25.0,
            episode_budget_usd: 2.0,
            model_pricing: BTreeMap::new(),
            catalog_pricing: BTreeMap::new(),
            shared_entity_guards: false,
            target: TargetSpec::native_default(),
            llm,
            world: WorldSpec { schema_sql: String::new(), seed_sql: String::new(), tools },
            decision: None,
            max_scenarios: None,
            trace_seeds_file: seeds_file.map(String::from),
            grade_trace_seeds: false,
            judge_sample_rate: None,
            judge_model: None,
            turn_timeout_secs: None,
            llm_timeout_secs: None,
            judge_llm: None,
            decision_llm: None,
            decision_model: None,
            variants: vec![VariantSpec {
                id: "baseline".to_string(),
                name: "Baseline".to_string(),
                is_baseline: true,
                model,
                system_prompt,
                memory: None,
                skills: Vec::new(),
                guards_file: None,
                guards: Vec::new(),
                mutation: ContextMutation::default(),
                tool_surface: ToolSurfaceMutation::default(),
                agent_version: None,
            }],
            scenarios,
        }
    }

    fn captured_scenarios(&self) -> Vec<ScenarioSpec> {
        self.export_trace_seeds()
            .into_iter()
            .enumerate()
            .map(|(i, seed)| {
                let opening = seed
                    .opening_messages
                    .iter()
                    .find(|m| m.text("role") == Some("user"))
                    .and_then(|m| m.text("content"))
                    .unwrap_or("Hello")
                    .to_string();
                ScenarioSpec {
                    frozen_grading: None,
                    id: format!("captured_{}", i + 1),
                    name: format!("Captured #{}", i + 1),
                    simulated_user_id: None,
                    task_id: None,
                    set: None,
                    cluster: seed.source_conversation_id.clone(),
                    persona: "Captured user".to_string(),
                    goal: opening.clone(),
                    opening_message: opening,
                    follow_ups: Vec::new(),
                    frozen_user: None,
                    dynamic_persona: None,
                    max_turns: seed.recorded_follow_up_turns.len() + 1,
                    trace_seed: Some(seed),
                    canary: None,
                    fault_injections: Vec::new(),
                    assertions: Vec::new(),
                }
            })
            .collect()
    }
}

pub async fn start_proxy(port: u16, cfg: ProxyConfig) -> Result<SocketAddr> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;

    let relay = |protocol: WireProtocol| {
        post(move |State(cfg): State<ProxyConfig>, headers: HeaderMap, Json(body): Json<JsonValue>| {
            handle_proxy_llm(cfg, headers, protocol, body)
        })
    };
    let app = Router::new()
        .route("/v1/chat/completions", relay(WireProtocol::OpenAiChat))
        .route("/v1/responses", relay(WireProtocol::OpenAiResponses))
        .route("/v1/messages", relay(WireProtocol::AnthropicMessages))
        .with_state(cfg);

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    Ok(addr)
}

/// Request headers that describe the client's connection to the proxy; the upstream request sets its own.
const REQUEST_ONLY_HEADERS: &[&str] = &["host", "content-length", "accept-encoding"];

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn connection_scoped(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .collect()
}

/// Copies headers across the proxy, leaving out the hop-by-hop ones, those the `Connection` header names, and `also_dropped`.
fn relay_headers(from: &HeaderMap, also_dropped: &[&str]) -> HeaderMap {
    let mut out = HeaderMap::new();
    let scoped = connection_scoped(from);
    for (name, value) in from {
        let name_str = name.as_str();
        if !HOP_BY_HOP_HEADERS.contains(&name_str) && !also_dropped.contains(&name_str) && !scoped.iter().any(|s| s == name_str) {
            out.append(name.clone(), value.clone());
        }
    }
    out
}

/// The body is relayed re-framed, so the upstream's own length never applies.
fn proxy_response(status: StatusCode, upstream_headers: &HeaderMap, body: Body) -> Response {
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    *resp.headers_mut() = relay_headers(upstream_headers, &["content-length"]);
    resp
}

fn upstream_request(cfg: &ProxyConfig, protocol: WireProtocol, incoming: &HeaderMap) -> (String, reqwest::RequestBuilder) {
    let mut headers = relay_headers(incoming, REQUEST_ONLY_HEADERS);
    let env_value = |var: &str, prefix: &str| {
        std::env::var(var).ok().filter(|v| !v.is_empty()).and_then(|v| HeaderValue::from_str(&format!("{prefix}{v}")).ok())
    };
    let url = match protocol {
        WireProtocol::OpenAiChat => format!("{}/chat/completions", cfg.openai_upstream.trim_end_matches('/')),
        WireProtocol::OpenAiResponses => format!("{}/responses", cfg.openai_upstream.trim_end_matches('/')),
        WireProtocol::AnthropicMessages => format!("{}/v1/messages", cfg.anthropic_upstream.trim_end_matches('/')),
    };
    if protocol == WireProtocol::AnthropicMessages {
        if !headers.contains_key("x-api-key")
            && !headers.contains_key(header::AUTHORIZATION)
            && let Some(key) = env_value("ANTHROPIC_API_KEY", "")
        {
            headers.insert("x-api-key", key);
        }
        if !headers.contains_key("anthropic-version") {
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        }
    } else if !headers.contains_key(header::AUTHORIZATION)
        && let Some(key) = env_value("OPENAI_API_KEY", "Bearer ")
    {
        headers.insert(header::AUTHORIZATION, key);
    }
    let request = cfg.http.post(&url).headers(headers);
    (url, request)
}

struct PendingCapture {
    req_num: u64,
    start: Instant,
    session_id: String,
    protocol: WireProtocol,
    model: String,
    request: JsonValue,
    system_prompt: Option<String>,
    user_opening: Option<String>,
    discovered_tools: Vec<DiscoveredTool>,
    exchanges: Vec<ExtractedToolExchange>,
}

impl PendingCapture {
    /// Records a call that got no usable upstream answer and tells the client why.
    fn bad_gateway(self, cfg: &ProxyConfig, error: &str) -> Response {
        self.finish(cfg, StatusCode::BAD_GATEWAY.as_u16(), None, None, false, true);
        (StatusCode::BAD_GATEWAY, Json(json!({"error": error}))).into_response()
    }

    fn finish(
        self,
        cfg: &ProxyConfig,
        status: u16,
        response: Option<JsonValue>,
        usage: Option<LlmUsage>,
        unmetered: bool,
        truncated: bool,
    ) {
        let latency_ms = crate::wire::duration_ms(self.start.elapsed());
        if unmetered && cfg.budget_usd.is_some() && (200..300).contains(&status) {
            cfg.unknown_spend.store(true, Ordering::Release);
        }
        let exchange_count = self.exchanges.len();
        let cost = match usage.as_ref() {
            Some(_) if unmetered => " usage=partial".to_string(),
            Some(u) => format!(" cost=${:.6}", crate::budget::usd_from_micros(u.cost_microdollars)),
            None => String::new(),
        };
        if let Some(ref usage) = usage
            && !unmetered
        {
            let mut spend = cfg.spend.locked();
            let entry = spend.entry(self.model.clone()).or_default();
            entry.calls = entry.calls.saturating_add(1);
            entry.usage.absorb(usage);
        }
        let call = CapturedCall {
            session_id: self.session_id,
            protocol: self.protocol,
            model: self.model.clone(),
            request: self.request,
            response,
            system_prompt: self.system_prompt,
            user_opening: self.user_opening,
            discovered_tools: self.discovered_tools,
            exchanges: self.exchanges,
            status,
            latency_ms,
            captured_at_ms: unix_ms(),
            usage,
            unmetered,
            truncated,
        };
        cfg.calls.locked().push(call);
        eprintln!(
            "  [proxy #{}] {} model={} status={status} {latency_ms}ms exchanges={exchange_count}{cost}",
            self.req_num,
            self.protocol.as_str(),
            self.model,
        );
    }
}

const MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct CapturedStream {
    bytes: Vec<u8>,
    truncated: bool,
}

impl CapturedStream {
    fn push(&mut self, chunk: &[u8]) {
        let keep = chunk.len().min(MAX_CAPTURE_BYTES - self.bytes.len());
        self.bytes.extend_from_slice(&chunk[..keep]);
        self.truncated |= keep < chunk.len();
    }
}

fn record_stream(
    cfg: &ProxyConfig,
    capture: PendingCapture,
    protocol: WireProtocol,
    status: StatusCode,
    reader: &SseUsage,
    raw_sse: &CapturedStream,
) {
    let usage = reader.usage().map(|reply| cfg.meter.meter(protocol, &capture.model, &reply));
    let unmetered = !reader.usage_complete();
    if usage.is_none() {
        cfg.unmetered_streams.fetch_add(1, Ordering::Relaxed);
    } else if unmetered {
        cfg.partial_streams.fetch_add(1, Ordering::Relaxed);
    }
    let text = std::str::from_utf8(&raw_sse.bytes);
    let truncated = !reader.ended() || raw_sse.truncated || text.is_err();
    let reconstructed = text.ok().and_then(|s| reconstruct_sse_reply(protocol, s));
    capture.finish(cfg, status.as_u16(), reconstructed, usage, unmetered, truncated);
}

fn relay_stream(
    cfg: ProxyConfig,
    capture: PendingCapture,
    protocol: WireProtocol,
    status: StatusCode,
    upstream: reqwest::Response,
) -> Response {
    let headers = upstream.headers().clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<axum::body::Bytes, std::io::Error>>(16);
    cfg.open_streams.fetch_add(1, Ordering::AcqRel);
    tokio::spawn(async move {
        let mut chunks = upstream.bytes_stream();
        let mut usage_reader = SseUsage::new(protocol);
        let mut raw_sse = CapturedStream::default();
        let mut capture = Some(capture);
        loop {
            let next = tokio::select! {
                next = chunks.next() => next,
                () = tx.closed() => None,
            };
            let Some(chunk) = next else { break };
            match chunk {
                Ok(bytes) => {
                    usage_reader.push(&bytes);
                    raw_sse.push(&bytes);
                    if usage_reader.ended()
                        && let Some(capture) = capture.take()
                    {
                        record_stream(&cfg, capture, protocol, status, &usage_reader, &raw_sse);
                    }
                    if tx.send(Ok(bytes)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    break;
                }
            }
        }
        drop(chunks);
        if let Some(capture) = capture.take() {
            usage_reader.finish();
            record_stream(&cfg, capture, protocol, status, &usage_reader, &raw_sse);
        }
        cfg.open_streams.fetch_sub(1, Ordering::AcqRel);
        drop(tx);
    });
    let body = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) });
    proxy_response(status, &headers, Body::from_stream(body))
}

async fn handle_proxy_llm(cfg: ProxyConfig, headers: HeaderMap, protocol: WireProtocol, mut body: JsonValue) -> Response {
    if let Some(cap) = cfg.budget_usd {
        if cfg.unknown_spend.load(Ordering::Acquire) {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error": "cannot enforce the proxy budget: an earlier request returned no final usage"})),
            )
                .into_response();
        }
        if cfg.total_cost_usd() >= cap {
            return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": "proxy budget exhausted"}))).into_response();
        }
    }
    let start = Instant::now();
    let req_num = cfg.captured_requests.fetch_add(1, Ordering::Relaxed) + 1;

    let (system_prompt, user_opening, discovered_tools) = inspect_request_metadata(&body);
    let exchanges = extract_tool_exchanges(&body);
    if !exchanges.is_empty() {
        cfg.extracted_exchanges.fetch_add(crate::count_u64(exchanges.len()), Ordering::Relaxed);
    }

    let model = body.text("model").unwrap_or("unknown").to_string();
    let is_stream = body.get("stream").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let capture = PendingCapture {
        req_num,
        start,
        session_id: cfg.session_id.clone(),
        protocol,
        model: model.clone(),
        request: body.clone(),
        system_prompt,
        user_opening,
        discovered_tools,
        exchanges,
    };

    if cfg.budget_usd.is_some() && is_stream && protocol == WireProtocol::OpenAiChat {
        if body["stream_options"].is_null() {
            body["stream_options"] = json!({});
        }
        if let Some(options) = body["stream_options"].as_object_mut() {
            options.insert("include_usage".into(), JsonValue::Bool(true));
        }
    }
    let (url, request) = upstream_request(&cfg, protocol, &headers);
    let upstream = match request.json(&body).send().await {
        Ok(upstream) => upstream,
        Err(e) if e.is_redirect() => {
            return capture.bad_gateway(&cfg, &format!("upstream {url} failed: {}", crate::llm::REFUSED_REDIRECT));
        }
        Err(e) => return capture.bad_gateway(&cfg, &format!("upstream {url} failed: {e}")),
    };
    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if is_stream && status.is_success() {
        return relay_stream(cfg, capture, protocol, status, upstream);
    }

    let upstream_headers = upstream.headers().clone();
    let bytes = match upstream.bytes().await {
        Ok(bytes) => bytes,
        Err(e) => return capture.bad_gateway(&cfg, &format!("read upstream {url}: {e}")),
    };
    let parsed = if status.is_success() { serde_json::from_slice::<JsonValue>(&bytes).ok() } else { None };
    let response = proxy_response(status, &upstream_headers, Body::from(bytes));
    match parsed {
        Some(reply) => {
            let usage = cfg.meter.meter(protocol, &model, &reply);
            let unmetered = !reply.get("usage").is_some_and(JsonValue::is_object);
            capture.finish(&cfg, status.as_u16(), Some(reply), Some(usage), unmetered, false);
        }
        None => capture.finish(&cfg, status.as_u16(), None, None, status.is_success(), status.is_success()),
    }
    response
}

/// Write a slice of canonical `TraceSeedSpec` records as JSONL.
pub fn write_trace_seeds_jsonl(out_path: &Path, seeds: &[TraceSeedSpec]) -> Result<usize> {
    create_parent_dir(out_path)?;
    std::fs::write(out_path, seeds_as_jsonl(seeds)?)?;
    Ok(seeds.len())
}

fn create_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn seeds_as_jsonl(seeds: &[TraceSeedSpec]) -> Result<String> {
    let mut lines = String::new();
    for seed in seeds {
        lines.push_str(&serde_json::to_string(seed)?);
        lines.push('\n');
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(cfg: &ProxyConfig, protocol: WireProtocol, request: JsonValue, response: JsonValue) {
        let (system_prompt, user_opening, discovered_tools) = inspect_request_metadata(&request);
        cfg.calls.lock().unwrap().push(CapturedCall {
            session_id: "test".into(),
            protocol,
            model: "mock".into(),
            exchanges: extract_tool_exchanges(&request),
            request,
            response: Some(response),
            system_prompt,
            user_opening,
            discovered_tools,
            status: 200,
            latency_ms: 0,
            captured_at_ms: 0,
            usage: None,
            unmetered: false,
            truncated: false,
        });
    }

    #[test]
    fn proxy_session_is_not_a_shared_source_conversation() {
        let mut cfg = ProxyConfig::new(String::new(), String::new());
        cfg.session_id = "test".into();
        for opening in ["Hi", "Hello"] {
            capture(&cfg, WireProtocol::OpenAiChat, json!({"messages":[{"role":"user", "content":opening}]}), json!({}));
        }
        let spec = cfg.draft_spec("recorded", None);
        assert_eq!(spec.distinct_cluster_count(), 2);
        for call in cfg.calls.lock().unwrap().iter_mut() {
            call.session_id = "shared-conversation".into();
        }
        assert_eq!(cfg.draft_spec("recorded", None).distinct_cluster_count(), 1);
    }

    #[test]
    fn legacy_local_proxy_jsonl_groups_by_opening_only_for_verified_captures() {
        let cfg = ProxyConfig::new(String::new(), String::new());
        let dir = std::env::temp_dir().join(format!("rsim-proxy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("seeds.jsonl");
        let count = |seeds: &[TraceSeedSpec]| {
            write_trace_seeds_jsonl(&path, seeds).unwrap();
            let mut spec = cfg.draft_spec("legacy", Some(path.to_str().unwrap()));
            spec.materialize_trace_seeds(None).unwrap();
            assert_eq!(spec.scenarios[0].trace_seed.as_ref().unwrap().source_conversation_id, seeds[0].source_conversation_id);
            spec.distinct_cluster_count()
        };
        let seed = |id: &str, opening: &str| -> TraceSeedSpec {
            serde_json::from_value(json!({
                "id": id, "mode": "replay", "sourceConversationId": "sess_0123abcdef", "recordedAt": "2026-12-11T00:00:00+00:00",
                "openingMessages": [{"role":"user", "content":opening}],
                "recordedOutcome": {"finalOutput":"Hello", "stopReason":"completed", "costUsd":0, "latencyMs":50}
            }))
            .unwrap()
        };
        let a = seed("simseed_9f414f33b519", "Welcome");
        let mut b = seed("simseed_bc723e53dd3e", "Hello");
        b.opening_messages.insert(0, json!({"role":"system","content":"Be helpful"}));
        assert_eq!(count(&[a.clone(), b.clone()]), 2);
        let mut edited = b.clone();
        edited.opening_messages[1]["content"] = json!("different");
        assert_eq!(count(&[a.clone(), edited]), 1);
        let mut incomplete = b.clone();
        incomplete.recorded_outcome.stop_reason = None;
        assert_eq!(count(&[a.clone(), incomplete]), 1);
        assert_eq!(count(&[a, b, seed("unrelated", "Third")]), 1);
        for opening in ["Welcome", "Hello"] {
            capture(&cfg, WireProtocol::OpenAiChat, json!({"messages":[{"role":"user", "content":opening}]}), json!({}));
        }
        for call in cfg.calls.lock().unwrap().iter_mut() {
            call.session_id = "sess_0123abcdef".into();
        }
        assert_eq!(count(&cfg.export_trace_seeds()), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cumulative_proxy_captures_keep_follow_ups_without_replaying_tool_results_as_user_turns() {
        let cfg = ProxyConfig::new(String::new(), String::new());
        let start = json!({"role":"user","content":"check the order"});
        let tool = json!({"role":"assistant","content":[{"type":"tool_use","id":"c1","name":"lookup","input":{"id":7}}]});
        let result = json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":"ready"}]});
        let answer = json!({"role":"assistant","content":[{"type":"text","text":"It is ready."}]});
        let ask = json!({"role":"user","content":[{"type":"text","text":"check again"}]});
        let repeated = json!({"role":"assistant","content":"Still ready."});
        let history = [start, tool, result, answer, ask.clone(), repeated, ask];
        for prefix in [1, 3, 5, 5, 7] {
            capture(
                &cfg,
                WireProtocol::AnthropicMessages,
                json!({"messages": &history[..prefix]}),
                json!({"content":[{"type":"text","text":format!("reply to {prefix}")}]}),
            );
        }
        let seeds = cfg.export_trace_seeds();
        assert_eq!(seeds.len(), 1);
        let seed = &seeds[0];
        let turns: Vec<_> =
            seed.recorded_follow_up_turns.iter().map(|t| (t.next_user_message.as_str(), t.recorded_assistant_reply.as_deref())).collect();
        assert_eq!(turns, [("check again", Some("It is ready.")), ("check again", Some("Still ready."))]);
        assert_eq!(seed.recorded_outcome.final_output, "reply to 7");
        assert_eq!(seed.recorded_model_calls.len(), 5);
        assert_eq!(seed.recorded_tool_calls.len(), 1);
        assert_eq!(cfg.draft_spec("recorded", None).scenarios[0].max_turns, 3);
    }

    #[test]
    fn proxy_replay_reads_openai_chat_messages_and_responses_input_items() {
        for (protocol, field) in [(WireProtocol::OpenAiChat, "messages"), (WireProtocol::OpenAiResponses, "input")] {
            let cfg = ProxyConfig::new(String::new(), String::new());
            let history = [
                json!({"role":"user","content":"Hi"}),
                json!({"role":"assistant","content":[{"type":"output_text","text":"Hello"}]}),
                json!({"type":"function_call_output","call_id":"c1","output":"ok"}),
                json!({"role":"user","content":[{"type":"input_text","text":"Bye"}]}),
            ];
            capture(&cfg, protocol, json!({field: &history[..1]}), json!({}));
            capture(&cfg, protocol, json!({field: history}), json!({}));
            let seeds = cfg.export_trace_seeds();
            assert_eq!(seeds[0].recorded_follow_up_turns.len(), 1);
            let follow = &seeds[0].recorded_follow_up_turns[0];
            assert_eq!(follow.next_user_message, "Bye");
            assert_eq!(follow.recorded_assistant_reply.as_deref(), Some("Hello"));
        }
    }

    #[test]
    fn stream_capture_keeps_fragmented_utf8_and_marks_bytes_beyond_the_limit() {
        let mut capture = CapturedStream::default();
        let bytes = "👍".as_bytes();
        capture.push(&bytes[..2]);
        capture.push(&bytes[2..]);
        assert_eq!(std::str::from_utf8(&capture.bytes).unwrap(), "👍");
        assert!(!capture.truncated);
        capture.push(&vec![b' '; MAX_CAPTURE_BYTES]);
        assert!(capture.truncated);
        assert_eq!(capture.bytes.len(), MAX_CAPTURE_BYTES);
    }

    #[test]
    fn a_proxy_without_calls_has_spent_positive_zero() {
        assert_eq!(ProxyConfig::new(String::new(), String::new()).total_cost_usd().to_bits(), 0.0_f64.to_bits());
    }

    async fn serve(app: axum::Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    #[tokio::test]
    async fn provider_keys_do_not_follow_a_redirect_to_another_origin() {
        use axum::response::Redirect;
        let seen = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&seen);
        let elsewhere = serve(axum::Router::new().fallback(move || {
            count.fetch_add(1, Ordering::SeqCst);
            async { "{}" }
        }))
        .await;
        let answer = |headers: HeaderMap| async move { Json(json!({"key": headers["x-api-key"].to_str().unwrap()})) };
        let provider = serve(
            axum::Router::new()
                .route("/away/v1/messages", post(move || async move { Redirect::temporary(&elsewhere) }))
                .route("/moved/v1/messages", post(|| async { Redirect::temporary("/v1/messages") }))
                .route("/loop/v1/messages", post(|| async { Redirect::temporary("/loop/v1/messages") }))
                .route("/v1/messages", post(answer)),
        )
        .await;
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("synthetic"));
        for (path, status) in [("away", StatusCode::BAD_GATEWAY), ("loop", StatusCode::BAD_GATEWAY), ("moved", StatusCode::OK)] {
            let cfg = ProxyConfig::new(String::new(), format!("{provider}/{path}"));
            let reply = handle_proxy_llm(cfg, headers.clone(), WireProtocol::AnthropicMessages, json!({"model": "m"})).await;
            assert_eq!(reply.status(), status, "{path}");
            let body = axum::body::to_bytes(reply.into_body(), 10_000).await.unwrap();
            let expected = if path == "moved" { "synthetic" } else { "another origin" };
            assert!(String::from_utf8_lossy(&body).contains(expected), "{path}: {body:?}");

            let spec = LlmSpec::Anthropic { base_url: format!("{provider}/{path}"), api_key_env: "SYNTHETIC".into() };
            let llm = LlmBackend::with_keys(spec, [("SYNTHETIC".into(), "synthetic".into())].into());
            let request = json!({"model": "m", "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]});
            let direct = llm.forward(WireProtocol::AnthropicMessages, &request, 1, None).await;
            assert_eq!(direct.is_ok(), path == "moved", "{path}");
        }
        assert_eq!(seen.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn exhausted_cap_rejects_streaming_and_nonstreaming_requests_before_forwarding() {
        let mut cfg = ProxyConfig::new(String::new(), String::new());
        cfg.budget_usd = Some(1.0);
        cfg.spend.lock().unwrap().entry("example".into()).or_default().usage.cost_microdollars = 1_000_000;
        for stream in [true, false] {
            let resp = handle_proxy_llm(cfg.clone(), HeaderMap::new(), WireProtocol::OpenAiChat, json!({"stream":stream})).await;
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        }
        assert!(cfg.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn repeated_trials_split_into_distinct_seeds_and_auxiliary_no_tools_calls_do_not_clobber_final_output() {
        let cfg = ProxyConfig::new(String::new(), String::new());
        let tools = json!([{"type": "function", "function": {"name": "lookup_order", "description": "Look up order", "parameters": {"type": "object"}}}]);
        let sys = json!({"role": "system", "content": "You are a support agent."});
        let user = json!({"role": "user", "content": "check order ORD-100"});
        let tool_call = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "lookup_order", "arguments": "{\"id\":\"ORD-100\"}"}}]
        });
        let tool_res = json!({"role": "tool", "tool_call_id": "c1", "content": "{\"status\":\"delivered\"}"});

        capture(
            &cfg,
            WireProtocol::OpenAiChat,
            json!({"model": "m", "tools": tools, "messages": [&sys, &user]}),
            json!({"choices": [{"message": tool_call}]}),
        );
        capture(
            &cfg,
            WireProtocol::OpenAiChat,
            json!({"model": "m", "tools": tools, "messages": [&sys, &user, &tool_call, &tool_res]}),
            json!({"choices": [{"message": {"role": "assistant", "content": "Trial 1: delivered."}}]}),
        );
        capture(
            &cfg,
            WireProtocol::OpenAiChat,
            json!({"model": "m", "messages": [{"role": "system", "content": "Classify intent"}, &user]}),
            json!({"choices": [{"message": {"role": "assistant", "content": "AUXILIARY_LABEL"}}]}),
        );

        capture(
            &cfg,
            WireProtocol::OpenAiChat,
            json!({"model": "m", "tools": tools, "messages": [&sys, &user]}),
            json!({"choices": [{"message": tool_call}]}),
        );
        capture(
            &cfg,
            WireProtocol::OpenAiChat,
            json!({"model": "m", "tools": tools, "messages": [&sys, &user, &tool_call, &tool_res]}),
            json!({"choices": [{"message": {"role": "assistant", "content": "Trial 2: delivered."}}]}),
        );

        let seeds = cfg.export_trace_seeds();
        let tool_seeds: Vec<&TraceSeedSpec> = seeds.iter().filter(|s| !s.recorded_tool_calls.is_empty()).collect();
        assert_eq!(tool_seeds.len(), 2, "repeated trials should export as distinct seeds");
        assert_ne!(tool_seeds[0].id, tool_seeds[1].id);
        assert_eq!(tool_seeds[0].recorded_model_calls.len(), 2);
        assert_eq!(tool_seeds[1].recorded_model_calls.len(), 2);
        assert_eq!(tool_seeds[0].recorded_outcome.final_output, "Trial 1: delivered.");
        assert_eq!(tool_seeds[1].recorded_outcome.final_output, "Trial 2: delivered.");
        assert!(!tool_seeds.iter().any(|s| s.recorded_outcome.final_output == "AUXILIARY_LABEL"));

        let one_turn = ProxyConfig::new(String::new(), String::new());
        for reply in ["first run", "second run"] {
            capture(
                &one_turn,
                WireProtocol::OpenAiChat,
                json!({"model": "m", "messages": [&sys, &user]}),
                json!({"choices": [{"message": {"role": "assistant", "content": reply}}]}),
            );
        }
        let repeated_one_turn = one_turn.export_trace_seeds();
        assert_eq!(repeated_one_turn.len(), 2);
        assert_ne!(repeated_one_turn[0].id, repeated_one_turn[1].id);
        assert_eq!(repeated_one_turn[0].recorded_outcome.final_output, "first run");
        assert_eq!(repeated_one_turn[1].recorded_outcome.final_output, "second run");

        let chained = ProxyConfig::new(String::new(), String::new());
        capture(
            &chained,
            WireProtocol::OpenAiResponses,
            json!({"model": "m", "instructions": "Be brief.", "input": [{"role": "user", "content": "hello"}]}),
            json!({"id": "resp_1", "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "step 1"}]}]}),
        );
        capture(
            &chained,
            WireProtocol::OpenAiResponses,
            json!({"model": "m", "previous_response_id": "resp_1", "input": "next"}),
            json!({"id": "resp_2", "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "step 2"}]}]}),
        );
        let chained_seeds = chained.export_trace_seeds();
        assert_eq!(chained_seeds.len(), 1);
        assert_eq!(chained_seeds[0].recorded_model_calls.len(), 2);
        assert_eq!(chained_seeds[0].recorded_outcome.final_output, "step 2");
        assert_eq!(chained_seeds[0].recorded_follow_up_turns.len(), 1);
        assert_eq!(chained_seeds[0].recorded_follow_up_turns[0].next_user_message, "next");
        assert_eq!(chained_seeds[0].recorded_follow_up_turns[0].recorded_assistant_reply.as_deref(), Some("step 1"));
        assert_eq!(chained.draft_spec("chained", None).scenarios[0].max_turns, 2);

        let overlapped = ProxyConfig::new(String::new(), String::new());
        let tc1 = json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c_trial_1", "type": "function", "function": {"name": "lookup_order", "arguments": "{\"id\":\"1\"}"}}]});
        let tc2 = json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c_trial_2", "type": "function", "function": {"name": "lookup_order", "arguments": "{\"id\":\"2\"}"}}]});
        let tr1 = json!({"role": "tool", "tool_call_id": "c_trial_1", "content": "{\"status\":\"t1\"}"});
        let tr2 = json!({"role": "tool", "tool_call_id": "c_trial_2", "content": "{\"status\":\"t2\"}"});
        capture(
            &overlapped,
            WireProtocol::OpenAiChat,
            json!({"model": "m", "tools": tools, "messages": [&sys, &user]}),
            json!({"choices": [{"message": tc1}]}),
        );
        capture(
            &overlapped,
            WireProtocol::OpenAiChat,
            json!({"model": "m", "tools": tools, "messages": [&sys, &user]}),
            json!({"choices": [{"message": tc2}]}),
        );
        capture(
            &overlapped,
            WireProtocol::OpenAiChat,
            json!({"model": "m", "tools": tools, "messages": [&sys, &user, &tc2, &tr2]}),
            json!({"choices": [{"message": {"role": "assistant", "content": "Done 2"}}]}),
        );
        capture(
            &overlapped,
            WireProtocol::OpenAiChat,
            json!({"model": "m", "tools": tools, "messages": [&sys, &user, &tc1, &tr1]}),
            json!({"choices": [{"message": {"role": "assistant", "content": "Done 1"}}]}),
        );
        let overlapped_seeds = overlapped.export_trace_seeds();
        assert_eq!(overlapped_seeds.len(), 2);
        assert_eq!(overlapped_seeds[0].recorded_tool_calls[0].source_tool_execution_id.as_deref(), Some("c_trial_1"));
        assert_eq!(overlapped_seeds[0].recorded_outcome.final_output, "Done 1");
        assert_eq!(overlapped_seeds[1].recorded_tool_calls[0].source_tool_execution_id.as_deref(), Some("c_trial_2"));
        assert_eq!(overlapped_seeds[1].recorded_outcome.final_output, "Done 2");

        assert_ne!(captured_seed_id_indexed("s", "hello", 1, 12), captured_seed_id_indexed("s", "hello#1", 0, 12));
    }
}
