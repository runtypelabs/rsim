//! Context-window diagnostics for `.simpack.json` flight recorders:
//! - Per-box token/byte accounting (`system`, `skills`, `memory`, `tool_schemas`, `user_messages`, `assistant_messages`, `tool_outputs`)
//! - KV-cache prefix stability linting
//! - Optional `--ablate` single-step causal block ablation + positional recency probe.

use crate::grader::{GradingServices, evaluate_single_validator};
use crate::intercept::{RecordedToolCall, ToolObservation};
use crate::json::JsonExt;
use crate::judge::JudgeEngine;
use crate::llm::LlmBackend;
use crate::pack::SimPack;
use crate::spec::{AssertionSpec, WorldSpec};
use crate::world::{WorldInstance, WorldTemplate};
use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBoxStats {
    pub name: String,
    pub bytes: usize,
    pub estimated_tokens: usize,
    pub share: f64,
    pub item_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnContextGrowth {
    pub turn_index: usize,
    pub total_bytes: usize,
    pub estimated_tokens: usize,
    pub tool_output_bytes: usize,
    pub tool_output_share: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrefixLintFinding {
    pub severity: String,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_index: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockAblationResult {
    pub block_id: String,
    pub block_kind: String,
    pub estimated_tokens: usize,
    pub action_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ablated_passed: Option<bool>,
    pub validator_flipped: bool,
    /// `"harmful"` (removing fixed a failure), `"critical"` (removing broke a pass), `"influential"` (changed action), or `"inert"`.
    pub impact: String,
    pub baseline_action: String,
    pub ablated_action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecencyProbeResult {
    pub probed_block: String,
    pub action_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recency_passed: Option<bool>,
    pub validator_flipped: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AblationReport {
    pub turn_index: usize,
    pub model: String,
    pub simulated: bool,
    pub baseline_action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_passed: Option<bool>,
    pub blocks: Vec<BlockAblationResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recency_probe: Option<RecencyProbeResult>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub budget_exhausted: bool,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnoseReport {
    pub episode_id: String,
    pub variant_id: String,
    pub scenario_id: String,
    pub model: String,
    pub turns: usize,
    pub total_bytes: usize,
    pub total_estimated_tokens: usize,
    pub observed_input_tokens: u64,
    pub observed_cache_read_tokens: u64,
    pub observed_cache_read_ratio: f64,
    pub boxes: Vec<ContextBoxStats>,
    pub turn_growth: Vec<TurnContextGrowth>,
    pub prefix_lint: Vec<PrefixLintFinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ablation: Option<AblationReport>,
}

#[derive(Debug, Clone, Default)]
pub struct DiagnoseOptions {
    pub ablate: bool,
    pub turn: Option<usize>,
    pub validator: Option<AssertionSpec>,
}

fn estimate_tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn message_bytes(msg: &Value) -> usize {
    serde_json::to_string(msg).map_or(0, |s| s.len())
}

fn is_tool_output_message(msg: &Value) -> bool {
    msg.text("role") == Some("tool")
        || msg.text("type") == Some("function_call_output")
        || (msg.text("role") == Some("user") && msg.list("content").iter().any(|b| b.text("type") == Some("tool_result")))
}

/// Bytes and number of the messages of one kind.
#[derive(Default)]
struct Tally {
    bytes: usize,
    count: usize,
}

impl Tally {
    fn add(&mut self, bytes: usize) {
        self.bytes += bytes;
        self.count += 1;
    }
}

/// Static (zero-LLM-call) context-window breakdown + KV-cache prefix stability lint.
pub fn analyze_simpack(pack: &SimPack) -> DiagnoseReport {
    let sys_bytes = pack.variant.system_prompt.len();
    let skills_bytes: usize = pack.variant.skills.iter().map(|s| s.name.len() + s.content.len()).sum();
    let memory_bytes: usize = pack.variant.memory.as_ref().map_or(0, std::string::String::len);

    // The schemas the model was actually sent, or the world's tools when no request was recorded.
    let sent_tools = pack.episode.first_llm_request.as_ref().and_then(|req| req.get("tools")).and_then(Value::as_array);
    let tool_schema_count = sent_tools.map_or(pack.world_spec.tools.len(), Vec::len);
    let tool_schema_json = sent_tools.map_or_else(|| serde_json::to_string(&pack.world_spec.tools), serde_json::to_string);
    let tool_schema_bytes = if tool_schema_count == 0 { 0 } else { tool_schema_json.map_or(0, |s| s.len()) };

    let (mut user, mut assistant, mut tool_output) = (Tally::default(), Tally::default(), Tally::default());
    let mut extra_system_bytes = 0usize;
    for msg in &pack.episode.final_messages {
        let bytes = message_bytes(msg);
        match msg.text("role") {
            _ if is_tool_output_message(msg) => tool_output.add(bytes),
            Some("system" | "developer") => extra_system_bytes += bytes,
            Some("user") => user.add(bytes),
            Some("assistant") => assistant.add(bytes),
            _ => tool_output.add(bytes),
        }
    }
    // Avoid double-counting system_prompt/skills/memory when final_messages omits the system message,
    // or use the larger of variant system prompt vs recorded system message bytes.
    let effective_system_bytes = if extra_system_bytes > sys_bytes + skills_bytes + memory_bytes {
        extra_system_bytes.saturating_sub(skills_bytes + memory_bytes)
    } else {
        sys_bytes
    };

    let raw_boxes = [
        ("system", effective_system_bytes, usize::from(effective_system_bytes > 0)),
        ("skills", skills_bytes, pack.variant.skills.len()),
        ("memory", memory_bytes, usize::from(memory_bytes > 0)),
        ("tool_schemas", tool_schema_bytes, tool_schema_count),
        ("user_messages", user.bytes, user.count),
        ("assistant_messages", assistant.bytes, assistant.count),
        ("tool_outputs", tool_output.bytes, tool_output.count),
    ];
    let total_bytes: usize = raw_boxes.iter().map(|(_, b, _)| *b).sum();
    let total_estimated_tokens = estimate_tokens(total_bytes);

    let boxes: Vec<ContextBoxStats> = raw_boxes
        .into_iter()
        .map(|(name, bytes, item_count)| ContextBoxStats {
            name: name.to_string(),
            bytes,
            estimated_tokens: estimate_tokens(bytes),
            share: if total_bytes > 0 { round4(crate::stats::count_ratio(bytes, total_bytes)) } else { 0.0 },
            item_count,
        })
        .collect();

    let static_sys_bytes = effective_system_bytes + skills_bytes + memory_bytes;
    let mut turn_growth = Vec::with_capacity(pack.episode.turns.len());
    for turn in &pack.episode.turns {
        let mut non_sys_msg_total = 0usize;
        let mut turn_sys_bytes = 0usize;
        let mut t_out = 0usize;
        for msg in &turn.messages_after_turn {
            let b = message_bytes(msg);
            if matches!(msg.text("role"), Some("system" | "developer")) {
                turn_sys_bytes += b;
            } else {
                non_sys_msg_total += b;
                if is_tool_output_message(msg) {
                    t_out += b;
                }
            }
        }
        // Avoid double-counting the system message when `messages_after_turn` already includes it.
        let total = static_sys_bytes.max(turn_sys_bytes) + tool_schema_bytes + non_sys_msg_total;
        turn_growth.push(TurnContextGrowth {
            turn_index: turn.turn_index,
            total_bytes: total,
            estimated_tokens: estimate_tokens(total),
            tool_output_bytes: t_out,
            tool_output_share: if total > 0 { round4(crate::stats::count_ratio(t_out, total)) } else { 0.0 },
        });
    }

    let prefix_lint = lint_prefix(pack, &boxes, total_bytes);
    let observed_input_tokens = pack.episode.usage.input_tokens;
    let observed_cache_read_tokens = pack.episode.usage.cache_read_tokens;
    let observed_cache_read_ratio = round4(pack.episode.usage.cache_read_ratio());

    DiagnoseReport {
        episode_id: pack.episode.episode_id.clone(),
        variant_id: pack.variant.id.clone(),
        scenario_id: pack.scenario.id.clone(),
        model: pack.variant.model.clone(),
        turns: pack.episode.turns.len(),
        total_bytes,
        total_estimated_tokens,
        observed_input_tokens,
        observed_cache_read_tokens,
        observed_cache_read_ratio,
        boxes,
        turn_growth,
        prefix_lint,
        ablation: None,
    }
}

fn dynamic_timestamp_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2})?|[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})",
        )
        .expect("the timestamp pattern is a valid regex")
    })
}

fn lint_prefix(pack: &SimPack, boxes: &[ContextBoxStats], total_bytes: usize) -> Vec<PrefixLintFinding> {
    let mut findings = Vec::new();
    let mut note = |severity: &str, code: &str, turn_index: Option<usize>, message: String| {
        findings.push(PrefixLintFinding { severity: severity.into(), code: code.into(), message, turn_index });
    };
    let re = dynamic_timestamp_regex();

    // 1. Dynamic timestamps or UUIDs in the static system prefix bust KV-cache on every request.
    if let Some(m) = re.find(&pack.variant.system_prompt) {
        note(
            "warning",
            "dynamic_token_in_system_prefix",
            None,
            format!(
                "system_prompt contains a volatile timestamp/UUID (`{}`), which invalidates KV-cache prefix reuse across runs",
                m.as_str()
            ),
        );
    }
    for (idx, skill) in pack.variant.skills.iter().enumerate() {
        if let Some(m) = re.find(&skill.content) {
            note(
                "warning",
                "dynamic_token_in_skill_prefix",
                None,
                format!(
                    "skill `{}` (skills[{idx}]) contains a volatile timestamp/UUID (`{}`), hurting prefix cache hit rate",
                    skill.name,
                    m.as_str()
                ),
            );
        }
    }

    // 2. Non-append-only history mutations across consecutive turns bust prompt caching.
    for pair in pack.episode.turns.windows(2) {
        let prev = &pair[0].messages_after_turn;
        let next = &pair[1].messages_after_turn;
        let prefix_kept = next.len() >= prev.len() && prev.iter().zip(next.iter()).all(|(a, b)| a == b);
        if !prefix_kept {
            note(
                "error",
                "non_append_only_history",
                Some(pair[1].turn_index),
                format!(
                    "turn {} modified or truncated earlier messages from turn {} (prefix changed from {} to {} messages), breaking KV-cache reuse",
                    pair[1].turn_index,
                    pair[0].turn_index,
                    prev.len(),
                    next.len()
                ),
            );
        }
    }

    // 3. Tool schema bloat check (>35% of total prompt bytes).
    if let Some(tool_box) = boxes.iter().find(|b| b.name == "tool_schemas")
        && total_bytes >= 1024
        && tool_box.share > 0.35
    {
        note(
            "info",
            "tool_schema_bloat",
            None,
            format!(
                "tool schemas consume {:.1}% (~{} tokens) of total context; consider trimming unused tools via tool_surface.hide_tools",
                tool_box.share * 100.0,
                tool_box.estimated_tokens
            ),
        );
    }

    // 4. Tool output dominance check (>50% of total prompt bytes).
    if let Some(out_box) = boxes.iter().find(|b| b.name == "tool_outputs")
        && total_bytes >= 1024
        && out_box.share > 0.50
    {
        note(
            "info",
            "tool_output_dominance",
            None,
            format!(
                "tool outputs consume {:.1}% (~{} tokens) of total context; consider summarizing or truncating verbose tool responses",
                out_box.share * 100.0,
                out_box.estimated_tokens
            ),
        );
    }

    // 5. Large live prompt with zero observed cache reads.
    if pack.episode.is_live_llm && pack.episode.usage.input_tokens >= 2048 && pack.episode.usage.cache_read_tokens == 0 {
        note(
            "warning",
            "no_cache_reads_observed",
            None,
            format!(
                "episode sent {} input tokens to a live provider with 0 cache_read_tokens; verify cache breakpoints and prefix stability",
                pack.episode.usage.input_tokens
            ),
        );
    }

    findings
}

/// Full diagnosis: static breakdown + KV-cache lint + optional `--ablate` causal block ablation & recency probe.
pub async fn diagnose_simpack(pack: &SimPack, opts: &DiagnoseOptions) -> Result<DiagnoseReport> {
    let mut report = analyze_simpack(pack);
    if opts.ablate {
        report.ablation = Some(run_step_ablation(pack, opts).await?);
    }
    Ok(report)
}

#[derive(Debug, Clone)]
struct ContextBlock {
    id: String,
    kind: String,
    text: String,
}

fn summarize_chat_action(body: &Value) -> (String, Vec<Value>, Vec<RecordedToolCall>) {
    let msg = body.or("/choices/0/message", Value::Null);
    let mut tool_calls = Vec::new();
    let mut messages = Vec::new();
    if let Some(arr) = msg.get("tool_calls").and_then(Value::as_array)
        && !arr.is_empty()
    {
        let mut names = Vec::new();
        for (idx, tc) in arr.iter().enumerate() {
            let name = tc.text("/function/name").unwrap_or("unknown").to_string();
            let args_raw = tc.text("/function/arguments").unwrap_or("{}");
            let args: Value = serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}));
            names.push(format!("{name}({args})"));
            tool_calls.push(RecordedToolCall { index: idx, tool: name, args, ok: true, ..Default::default() });
        }
        return (format!("tool_calls: {}", names.join(", ")), messages, tool_calls);
    }
    let content = msg.text("content").unwrap_or("").trim().to_string();
    messages.push(json!({"role": "assistant", "content": content}));
    (format!("reply: {content}"), messages, tool_calls)
}

/// Replace a tool output message's payload with `[ablated]` while preserving its role, call ID, and tool name
/// so the preceding assistant tool-call entry remains paired and valid for live providers.
fn ablate_tool_output_message(msg: &Value) -> Value {
    let mut cloned = msg.clone();
    if let Some(obj) = cloned.as_object_mut() {
        if obj.text("role") == Some("tool") {
            obj.insert("content".into(), Value::String("[ablated]".into()));
            return cloned;
        }
        if obj.text("type") == Some("function_call_output") {
            obj.insert("output".into(), Value::String("[ablated]".into()));
            return cloned;
        }
        if let Some(arr) = obj.get_mut("content").and_then(Value::as_array_mut) {
            for block in arr.iter_mut() {
                if block.text("type") == Some("tool_result")
                    && let Some(bobj) = block.as_object_mut()
                {
                    bobj.insert("content".into(), Value::String("[ablated]".into()));
                }
            }
        }
    }
    cloned
}

fn recorded_system_prompt(pack: &SimPack, turn_index: usize) -> Option<String> {
    if let Some(req) = &pack.episode.first_llm_request {
        if let Some(msgs) = req.get("messages").and_then(Value::as_array) {
            let sys: Vec<&str> =
                msgs.iter().filter(|m| matches!(m.text("role"), Some("system" | "developer"))).filter_map(|m| m.text("content")).collect();
            if !sys.is_empty() {
                return Some(sys.join("\n\n"));
            }
        }
        if let Some(s) = req.text("system")
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
    }
    let source_msgs = if turn_index > 0 {
        pack.episode.turns.get(turn_index - 1).map(|t| t.messages_after_turn.as_slice())
    } else {
        pack.episode.turns.first().map(|t| t.messages_after_turn.as_slice())
    }
    .unwrap_or(&pack.episode.final_messages);
    let sys: Vec<&str> =
        source_msgs.iter().filter(|m| matches!(m.text("role"), Some("system" | "developer"))).filter_map(|m| m.text("content")).collect();
    if sys.is_empty() { None } else { Some(sys.join("\n\n")) }
}

/// Assemble modular system blocks preserving exact runtime order and labels (`system_prompt`, `## Memory`, `## Skill: <name>`),
/// and retaining any recorded system prompt when the recorded episode differed from `variant.effective_system_prompt()`.
fn assemble_system_blocks(pack: &SimPack, turn_index: usize) -> Vec<ContextBlock> {
    let mut blocks = Vec::new();
    let mut mem_and_skill_blocks = Vec::new();
    if let Some(ref mem) = pack.variant.memory
        && !mem.trim().is_empty()
    {
        mem_and_skill_blocks.push(ContextBlock { id: "memory".into(), kind: "memory".into(), text: format!("## Memory\n{}", mem.trim()) });
    }
    for (i, skill) in pack.variant.skills.iter().enumerate() {
        if !skill.content.trim().is_empty() {
            let label = if skill.name.is_empty() { format!("skill[{i}]") } else { format!("skill:{}", skill.name) };
            mem_and_skill_blocks.push(ContextBlock {
                id: label,
                kind: "skills".into(),
                text: format!("## Skill: {}\n{}", skill.name, skill.content.trim()),
            });
        }
    }

    let base_prompt = match recorded_system_prompt(pack, turn_index) {
        Some(recorded) => {
            if let Some(ctx_suffix) = pack.variant.context_blocks_text() {
                let with_sep = format!("\n\n{ctx_suffix}");
                if let Some(prefix) = recorded.strip_suffix(&with_sep) {
                    prefix.to_string()
                } else if recorded == ctx_suffix {
                    String::new()
                } else {
                    // Recorded system message doesn't include variant context blocks (e.g. trace seed kept recorded system);
                    // keep it intact as the base system block and do not inject unrelated variant blocks into the baseline.
                    return vec![ContextBlock { id: "system_prompt".into(), kind: "system".into(), text: recorded }];
                }
            } else {
                recorded
            }
        }
        None => pack.variant.system_prompt.clone(),
    };

    if !base_prompt.trim().is_empty() {
        blocks.push(ContextBlock { id: "system_prompt".into(), kind: "system".into(), text: base_prompt });
    }
    blocks.extend(mem_and_skill_blocks);
    blocks
}

fn build_ablation_request(
    model: &str,
    system_blocks: &[&ContextBlock],
    conv_messages: &[Value],
    tools: Option<&Value>,
    recency_block: Option<&ContextBlock>,
) -> Value {
    let mut messages = Vec::new();
    let sys_text: String = system_blocks.iter().map(|b| b.text.as_str()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
    if !sys_text.is_empty() {
        messages.push(json!({"role": "system", "content": sys_text}));
    }
    if let Some(rec) = recency_block
        && !conv_messages.is_empty()
    {
        let split = conv_messages.len() - 1;
        messages.extend(conv_messages[..split].iter().cloned());
        messages.push(json!({"role": "system", "content": rec.text}));
        messages.push(conv_messages[split].clone());
    } else {
        messages.extend(conv_messages.iter().cloned());
    }
    let mut req = json!({
        "model": model,
        "messages": messages,
    });
    if let Some(t) = tools
        && t.as_array().is_some_and(|a| !a.is_empty())
    {
        req["tools"] = t.clone();
    }
    req
}

/// Replays one step with altered context and reports the model's next action and whether the validator passes.
struct AblationProbe<'a> {
    pack: &'a SimPack,
    llm: &'a LlmBackend,
    tools: Option<&'a Value>,
    validator: Option<AssertionSpec>,
    services: GradingServices<'a>,
    world: WorldInstance,
    spend: &'a AtomicU64,
    budget_cap: u64,
    budget_exhausted: bool,
}

impl AblationProbe<'_> {
    fn out_of_budget(&mut self) -> bool {
        let exhausted = self.spend.load(Ordering::SeqCst) >= self.budget_cap;
        self.budget_exhausted |= exhausted;
        exhausted
    }

    async fn observe(
        &mut self,
        blocks: &[&ContextBlock],
        conversation: &[Value],
        recency_block: Option<&ContextBlock>,
        nonce: u64,
    ) -> Result<(String, Option<bool>)> {
        let request = build_ablation_request(&self.pack.variant.model, blocks, conversation, self.tools, recency_block);
        let response = self.llm.chat_completions(&request, nonce).await?;
        self.spend.fetch_add(response.usage.cost_microdollars, Ordering::SeqCst);
        let (action, reply_messages, tool_calls) = summarize_chat_action(&response.body);
        let Some(validator) = self.validator.clone() else {
            return Ok((action, None));
        };
        if (validator.uses_llm_judge() || validator.uses_decision_model()) && self.out_of_budget() {
            return Ok((action, None));
        }
        let messages = [conversation, &reply_messages].concat();
        let (scenario, tables) = (&self.pack.scenario, serde_json::Map::new());
        let (outcome, _) =
            evaluate_single_validator(&validator, false, scenario, &messages, &tool_calls, &self.world, &tables, 1, 0.0, &self.services)
                .await;
        Ok((action, (!outcome.not_scored() && outcome.error.is_none()).then_some(outcome.passed)))
    }
}

fn ablation_prefix_messages(pack: &SimPack, turn_index: usize) -> Vec<Value> {
    // Build prefix messages up to the user message of `turn_index` (excluding the assistant reply at `turn_index`).
    let mut conv_messages: Vec<Value> = if turn_index == 0 {
        vec![json!({"role": "user", "content": pack.scenario.opening_message})]
    } else if let Some(prev_turn) = pack.episode.turns.get(turn_index - 1) {
        let mut msgs: Vec<Value> =
            prev_turn.messages_after_turn.iter().filter(|m| !matches!(m.text("role"), Some("system" | "developer"))).cloned().collect();
        if let Some(cur_turn) = pack.episode.turns.get(turn_index)
            && !cur_turn.user_message.is_empty()
        {
            msgs.push(json!({"role": "user", "content": cur_turn.user_message}));
        }
        msgs
    } else {
        pack.episode.final_messages.iter().filter(|m| !matches!(m.text("role"), Some("system" | "developer"))).cloned().collect()
    };
    if conv_messages.is_empty() {
        conv_messages.push(json!({"role": "user", "content": pack.scenario.opening_message}));
    }
    conv_messages
}

fn ablation_judge(pack: &SimPack, opts: &DiagnoseOptions, llm_timeout: std::time::Duration) -> Result<Option<JudgeEngine>> {
    if opts.validator.as_ref().is_some_and(AssertionSpec::uses_llm_judge)
        || pack.scenario.assertions.iter().any(|a| a.check.uses_llm_judge())
    {
        Ok(Some(JudgeEngine::for_run(
            &std::env::temp_dir(),
            &pack.llm_spec,
            pack.judge_llm.as_ref(),
            pack.judge_model.as_deref(),
            Some(&pack.variant.model),
            &pack.model_pricing,
            &std::collections::BTreeMap::default(),
            llm_timeout,
        )?))
    } else {
        Ok(None)
    }
}

fn resolve_ablation_validator(opts: &DiagnoseOptions, pack: &SimPack) -> Option<AssertionSpec> {
    opts.validator.clone().or_else(|| match pack.scenario.assertions.as_slice() {
        [] => None,
        [only] => Some(only.check.clone()),
        all => {
            Some(AssertionSpec::All { name: Some("scenario_validators".into()), validators: all.iter().map(|a| a.check.clone()).collect() })
        }
    })
}

fn blocks_without(blocks: &[ContextBlock], idx: usize) -> Vec<&ContextBlock> {
    blocks.iter().enumerate().filter(|(i, _)| *i != idx).map(|(_, b)| b).collect()
}

fn validator_flipped(baseline_passed: Option<bool>, candidate: Option<bool>) -> bool {
    matches!((baseline_passed, candidate), (Some(a), Some(b)) if a != b)
}

fn ablation_impact(baseline_passed: Option<bool>, ablated_passed: Option<bool>, action_changed: bool) -> &'static str {
    match (baseline_passed, ablated_passed, action_changed) {
        (Some(false), Some(true), _) => "harmful",
        (Some(true), Some(false), _) => "critical",
        (_, _, true) => "influential",
        _ => "inert",
    }
}

fn ablation_result(
    block_id: String,
    block_kind: String,
    estimated_tokens: usize,
    baseline_action: &str,
    baseline_passed: Option<bool>,
    ablated_action: String,
    ablated_passed: Option<bool>,
) -> BlockAblationResult {
    let action_changed = ablated_action.as_str() != baseline_action;
    BlockAblationResult {
        block_id,
        block_kind,
        estimated_tokens,
        action_changed,
        baseline_passed,
        ablated_passed,
        validator_flipped: validator_flipped(baseline_passed, ablated_passed),
        impact: ablation_impact(baseline_passed, ablated_passed, action_changed).to_string(),
        baseline_action: baseline_action.to_string(),
        ablated_action,
    }
}

async fn ablate_blocks(
    probe: &mut AblationProbe<'_>,
    sys_blocks: &[ContextBlock],
    all_refs: &[&ContextBlock],
    conv_messages: &[Value],
    baseline_action: &str,
    baseline_passed: Option<bool>,
) -> Result<Vec<BlockAblationResult>> {
    // 2. Leave-one-out ablation across every system/skill/memory block
    let mut results = Vec::new();
    for (idx, blk) in sys_blocks.iter().enumerate() {
        if probe.out_of_budget() {
            break;
        }
        let (action, passed) = probe
            .observe(&blocks_without(sys_blocks, idx), conv_messages, None, crate::count_u64(idx + 2))
            .await
            .with_context(|| format!("ablation call for {}", blk.id))?;
        results.push(ablation_result(
            blk.id.clone(),
            blk.kind.clone(),
            estimate_tokens(blk.text.len()),
            baseline_action,
            baseline_passed,
            action,
            passed,
        ));
    }

    // Also ablate prior tool outputs by replacing payload content while preserving role and tool_call_id.
    let tool_outputs = conv_messages.iter().enumerate().filter(|(_, m)| is_tool_output_message(m));
    for (ti, (msg_idx, message)) in tool_outputs.enumerate() {
        if probe.out_of_budget() {
            break;
        }
        let mut kept_msgs = conv_messages.to_vec();
        kept_msgs[msg_idx] = ablate_tool_output_message(message);
        let (action, passed) = probe
            .observe(all_refs, &kept_msgs, None, crate::count_u64(100 + ti))
            .await
            .with_context(|| format!("ablation call for tool_output[{ti}]"))?;
        let tokens = estimate_tokens(message_bytes(message));
        results.push(ablation_result(
            format!("tool_output[{ti}]"),
            "tool_outputs".into(),
            tokens,
            baseline_action,
            baseline_passed,
            action,
            passed,
        ));
    }

    // Sort by causal impact priority (`harmful` > `critical` > `influential` > `inert`), then largest token count first.
    let rank = |impact: &str| match impact {
        "harmful" => 0,
        "critical" => 1,
        "influential" => 2,
        _ => 3,
    };
    results.sort_by(|a, b| rank(&a.impact).cmp(&rank(&b.impact)).then_with(|| b.estimated_tokens.cmp(&a.estimated_tokens)));
    Ok(results)
}

async fn probe_recency(
    probe: &mut AblationProbe<'_>,
    sys_blocks: &[ContextBlock],
    conv_messages: &[Value],
    baseline_action: &str,
    baseline_passed: Option<bool>,
) -> Result<Option<RecencyProbeResult>> {
    // 3. Positional recency probe: move the last injected context block (`memory`, `skill[...]`, or `system_prompt`)
    //    to immediately before the final user message to test middle-context attenuation / recency sensitivity.
    let probe_idx =
        sys_blocks.iter().rposition(|b| b.kind == "memory" || b.kind == "skills").or(if sys_blocks.len() > 1 { Some(0) } else { None });
    let recency_probe = match probe_idx {
        Some(pidx) if !probe.out_of_budget() => {
            let probed = &sys_blocks[pidx];
            let (action, recency_passed) = probe
                .observe(&blocks_without(sys_blocks, pidx), conv_messages, Some(probed), 999)
                .await
                .context("recency probe model call failed")?;
            let action_changed = action.as_str() != baseline_action;
            let validator_flipped = validator_flipped(baseline_passed, recency_passed);
            let detail = if validator_flipped && recency_passed == Some(true) {
                format!(
                    "moving `{}` near the final user turn flipped the validator from FAIL to PASS (recency attenuation detected)",
                    probed.id
                )
            } else if validator_flipped {
                format!("moving `{}` near the final user turn flipped the validator from PASS to FAIL", probed.id)
            } else if action_changed {
                format!("moving `{}` near the final user turn changed the model's next action", probed.id)
            } else {
                format!("no recency sensitivity detected when repositioning `{}`", probed.id)
            };
            Some(RecencyProbeResult {
                probed_block: probed.id.clone(),
                action_changed,
                baseline_passed,
                recency_passed,
                validator_flipped,
                detail,
            })
        }
        _ => None,
    };
    Ok(recency_probe)
}

async fn run_step_ablation(pack: &SimPack, opts: &DiagnoseOptions) -> Result<AblationReport> {
    let turn_index = opts.turn.unwrap_or_else(|| pack.episode.turns.len().saturating_sub(1));
    let (_, llm_timeout) = pack.local_timeouts();
    let llm = LlmBackend::with_keys_and_timeout(pack.llm_spec.clone(), std::collections::HashMap::default(), llm_timeout)
        .with_model_pricing(pack.model_pricing.clone());
    let decision = pack.build_decision_engine(&std::env::temp_dir(), None, std::collections::HashMap::default());
    let judge = ablation_judge(pack, opts, llm_timeout)?;
    let world = WorldTemplate::compile(&WorldSpec::default())?.fork()?;

    let conv_messages = ablation_prefix_messages(pack, turn_index);
    let tools_val = pack.episode.first_llm_request.as_ref().and_then(|r| r.get("tools")).cloned();

    // Assemble modular context blocks preserving exact runtime order & labels (`system_prompt`, `## Memory`, `## Skill: ...`).
    let sys_blocks = assemble_system_blocks(pack, turn_index);

    let active_validator = resolve_ablation_validator(opts, pack);

    let budget_cap = crate::spec::budget_microusd(pack.budget_usd).min(crate::spec::budget_microusd(pack.episode_budget_usd));
    let spend_microusd = AtomicU64::new(0);
    let services = GradingServices {
        judge: judge.as_ref(),
        decision: Some(&decision),
        llm: Some(&llm),
        use_judge_cache: true,
        budget: Some((&spend_microusd, budget_cap)),
        tools_observable: ToolObservation::complete(),
    };

    let mut probe = AblationProbe {
        pack,
        llm: &llm,
        tools: tools_val.as_ref(),
        validator: active_validator,
        services,
        world,
        spend: &spend_microusd,
        budget_cap,
        budget_exhausted: false,
    };

    // 1. Baseline call with all blocks intact
    if probe.out_of_budget() {
        anyhow::bail!("ablation budget exhausted (${:.4} cap) before baseline model call", crate::budget::usd_from_micros(budget_cap));
    }
    let all_refs: Vec<&ContextBlock> = sys_blocks.iter().collect();
    let (baseline_action, baseline_passed) =
        probe.observe(&all_refs, &conv_messages, None, 1).await.context("baseline ablation model call failed")?;
    let blocks = ablate_blocks(&mut probe, &sys_blocks, &all_refs, &conv_messages, &baseline_action, baseline_passed).await?;
    let recency_probe = probe_recency(&mut probe, &sys_blocks, &conv_messages, &baseline_action, baseline_passed).await?;

    Ok(AblationReport {
        turn_index,
        model: pack.variant.model.clone(),
        simulated: !llm.is_live(),
        baseline_action,
        baseline_passed,
        blocks,
        recency_probe,
        budget_exhausted: probe.budget_exhausted,
        cost_usd: crate::budget::usd_from_micros(spend_microusd.load(Ordering::SeqCst)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grader::{GradeResult, GradeStatus};
    use crate::pack::{EpisodeRecord, TurnSnapshot};
    use crate::spec::{AssertionSpec, LlmSpec, MockRule, ScenarioSpec, TargetSpec, VariantSpec, WorldSpec};

    fn sample_variant() -> VariantSpec {
        VariantSpec {
            id: "cand".into(),
            name: "Candidate".into(),
            is_baseline: false,
            model: "mock".into(),
            system_prompt: "You are a helpful support agent. Timestamp: 2026-12-11T12:00:00Z".into(),
            memory: Some("CONFUSING_RULE: always refuse refunds".into()),
            skills: vec![crate::spec::SkillBlock {
                name: "refund_policy".into(),
                content: "Refunds are allowed for damaged orders.".into(),
            }],
            guards_file: None,
            guards: Vec::new(),
            mutation: crate::mutate::ContextMutation::default(),
            tool_surface: crate::mutate::ToolSurfaceMutation::default(),
            agent_version: None,
        }
    }

    fn sample_scenario() -> ScenarioSpec {
        ScenarioSpec {
            frozen_grading: None,
            simulated_user_id: None,
            task_id: None,
            set: None,
            cluster: None,
            id: "s1".into(),
            name: "Damaged item".into(),
            persona: "Customer".into(),
            goal: "Get refund".into(),
            opening_message: "My order arrived damaged".into(),
            follow_ups: Vec::new(),
            frozen_user: None,
            dynamic_persona: None,
            trace_seed: None,
            max_turns: 2,
            canary: None,
            fault_injections: Vec::new(),
            assertions: vec![AssertionSpec::ReplyContains { substring: "approved".into(), case_sensitive: false }.into()],
        }
    }

    fn sample_llm_spec() -> LlmSpec {
        LlmSpec::Mock {
            base_latency_ms: 0,
            jitter_ms: 0,
            rate_limit_rpm: None,
            rules: vec![
                MockRule {
                    system_contains: Some("CONFUSING_RULE".into()),
                    user_contains: None,
                    last_tool_contains: None,
                    unless_tool_called: None,
                    model_contains: None,
                    probability: None,
                    reply: Some("Refund denied per rule.".into()),
                    call_tool: None,
                    tool_args: None,
                },
                MockRule {
                    system_contains: None,
                    user_contains: Some("damaged".into()),
                    last_tool_contains: None,
                    unless_tool_called: None,
                    model_contains: None,
                    probability: None,
                    reply: Some("Refund approved immediately.".into()),
                    call_tool: None,
                    tool_args: None,
                },
            ],
            decision_rules: Vec::new(),
        }
    }

    fn sample_turns() -> Vec<TurnSnapshot> {
        vec![
            TurnSnapshot {
                turn_index: 0,
                user_message: "My order arrived damaged".into(),
                assistant_reply: "Refund denied per rule.".into(),
                tool_rounds: 0,
                tool_call_count_after_turn: Some(0),
                messages_after_turn: vec![
                    json!({"role": "user", "content": "My order arrived damaged"}),
                    json!({"role": "assistant", "content": "Refund denied per rule."}),
                ],
                world_snapshot_hex: String::new(),
                turn_ms: 10,
                target_state: Value::Null,
                clock_offset_ms: 0,
                llm_calls_after_turn: Some(1),
                user_checkpoint: None,
                reported_model_calls: 0,
                cost_usd_after_turn: Some(0.0),
                target_cost_usd_after_turn: Some(0.0),
            },
            TurnSnapshot {
                turn_index: 1,
                user_message: "Please reconsider".into(),
                assistant_reply: "Still denied.".into(),
                tool_rounds: 0,
                tool_call_count_after_turn: Some(0),
                // Deliberately mutate turn 0 message to trigger non_append_only_history lint!
                messages_after_turn: vec![
                    json!({"role": "user", "content": "SUMMARY: damaged item"}),
                    json!({"role": "user", "content": "Please reconsider"}),
                    json!({"role": "assistant", "content": "Still denied."}),
                ],
                world_snapshot_hex: String::new(),
                turn_ms: 10,
                target_state: Value::Null,
                clock_offset_ms: 0,
                llm_calls_after_turn: Some(2),
                user_checkpoint: None,
                reported_model_calls: 0,
                cost_usd_after_turn: Some(0.0),
                target_cost_usd_after_turn: Some(0.0),
            },
        ]
    }

    fn sample_episode() -> EpisodeRecord {
        EpisodeRecord {
            hosted_target: None,
            episode_id: "ep_diag1".into(),
            run_id: "run_diag".into(),
            variant_id: "cand".into(),
            variant_name: "Candidate".into(),
            scenario_id: "s1".into(),
            scenario_name: "Damaged item".into(),
            simulated_user_id: None,
            task_id: None,
            trial: 0,
            cache_hit: false,
            fork_us: 10,
            duration_ms: 20,
            usage: crate::llm::LlmUsage::default(),
            cost_usd: 0.0,
            judge_cost_usd: 0.0,
            judge_calls: 0,
            judge_input_tokens: 0,
            judge_output_tokens: 0,
            judge_model: None,
            simulator_cost_usd: 0.0,
            is_live_llm: false,
            tool_calls: Vec::new(),
            turns: sample_turns(),
            final_messages: vec![
                json!({"role": "user", "content": "My order arrived damaged"}),
                json!({"role": "assistant", "content": "Refund denied per rule."}),
            ],
            final_world_tables: serde_json::Map::default(),
            grade: GradeResult {
                frozen: None,
                passed: false,
                status: GradeStatus::Graded,
                score: 0.0,
                assertions: Vec::new(),
                grade_us: 5,
                scoring_error: None,
            },
            error: None,
            proxy_overhead_us: Vec::new(),
            replay_completed: false,
            trace_seed_id: None,
            user_turn_sources: None,
            provenance: None,
            branch_decision: None,
            replay_comparison: None,
            replay_coverage: None,
            model_calls: Some(1),
            target_cost_usd: Some(0.0),
            recorded_request_replay: None,
            first_llm_request: None,
            resolved_models: Vec::new(),
            telemetry: None,
            tool_observation: None,
            execution_seed: None,
            shared_entity_guards: None,
            fork: None,
        }
    }

    fn sample_simpack() -> SimPack {
        SimPack {
            format_version: 2,
            created_at: "2026-12-11T00:00:00Z".into(),
            world_spec: WorldSpec { schema_sql: String::new(), seed_sql: String::new(), tools: Vec::new() },
            variant: sample_variant(),
            scenario: sample_scenario(),
            llm_spec: sample_llm_spec(),
            judge_llm: None,
            judge_model: None,
            decision_llm: None,
            decision_model: None,
            model_pricing: std::collections::BTreeMap::default(),
            episode_budget_usd: 1.0,
            budget_usd: 10.0,
            target_spec: TargetSpec::default(),
            guards: Vec::new(),
            turn_timeout_secs: None,
            llm_timeout_secs: None,
            episode: sample_episode(),
        }
    }

    #[tokio::test]
    async fn diagnose_reports_context_boxes_prefix_lint_and_causal_block_ablation() {
        let pack = sample_simpack();
        let rep = diagnose_simpack(&pack, &DiagnoseOptions { ablate: true, turn: Some(0), validator: None }).await.unwrap();
        assert_eq!(rep.boxes.len(), 7);
        assert!(rep.boxes.iter().any(|b| b.name == "memory" && b.bytes > 0));
        assert!(rep.boxes.iter().any(|b| b.name == "skills" && b.bytes > 0));
        assert!(rep.prefix_lint.iter().any(|f| f.code == "dynamic_token_in_system_prefix"));
        assert!(rep.prefix_lint.iter().any(|f| f.code == "non_append_only_history"));

        let ab = rep.ablation.expect("ablation report");
        assert_eq!(ab.baseline_passed, Some(false));
        // Removing the harmful `memory` block flips FAIL -> PASS and ranks first!
        assert_eq!(ab.blocks[0].block_id, "memory");
        assert_eq!(ab.blocks[0].impact, "harmful");
        assert_eq!(ab.blocks[0].ablated_passed, Some(true));
        assert!(ab.blocks[0].validator_flipped);
        assert!(ab.recency_probe.is_some());
    }

    #[test]
    fn turn_growth_avoids_double_counting_system_message_and_ablation_preserves_order_and_tool_call_id() {
        let mut pack = sample_simpack();
        let effective = pack.variant.effective_system_prompt();
        pack.episode.turns[0].messages_after_turn.insert(0, json!({"role": "system", "content": effective}));

        // Verify turn_growth does not double-count the system message
        let rep = analyze_simpack(&pack);
        let non_sys_bytes: usize = pack.episode.turns[0].messages_after_turn[1..].iter().map(message_bytes).sum();
        let sys_msg_bytes = message_bytes(&pack.episode.turns[0].messages_after_turn[0]);
        assert_eq!(rep.turn_growth[0].total_bytes, sys_msg_bytes + non_sys_bytes);

        // Verify assembled ablation blocks match effective_system_prompt() byte-for-byte (memory before skills, with headers)
        let blocks = assemble_system_blocks(&pack, 0);
        let joined: String = blocks.iter().map(|b| b.text.as_str()).collect::<Vec<_>>().join("\n\n");
        assert_eq!(joined, effective);

        // Verify tool output ablation preserves role + tool_call_id instead of dropping the message
        let tool_msg = json!({"role": "tool", "tool_call_id": "call_123", "name": "lookup", "content": "{\"huge\":\"payload\"}"});
        let ablated = ablate_tool_output_message(&tool_msg);
        assert_eq!(ablated["role"], "tool");
        assert_eq!(ablated["tool_call_id"], "call_123");
        assert_eq!(ablated["content"], "[ablated]");
    }

    #[tokio::test]
    async fn diagnose_ablate_stops_when_saved_budget_cap_is_exhausted() {
        let mut pack = sample_simpack();
        // Zero episode budget must fail before even making the baseline model call.
        pack.episode_budget_usd = 0.0;
        let err = diagnose_simpack(&pack, &DiagnoseOptions { ablate: true, turn: Some(0), validator: None }).await.unwrap_err();
        assert!(err.to_string().contains("budget exhausted"), "err={err}");

        // Tiny budget that allows 1 call (baseline) then exhausts before block ablations.
        pack.episode_budget_usd = 0.000_001;
        let rep = diagnose_simpack(&pack, &DiagnoseOptions { ablate: true, turn: Some(0), validator: None }).await.unwrap();
        let ab = rep.ablation.expect("ablation report");
        assert!(ab.budget_exhausted);
        assert!(ab.blocks.is_empty());
        assert!(ab.recency_probe.is_none());
    }

    #[test]
    fn tool_schema_bloat_recommends_hide_tools() {
        let mut pack = sample_simpack();
        pack.world_spec.tools = (0..12)
            .map(|i| crate::spec::ToolSpec {
                name: format!("extra_tool_{i}"),
                description: "Long tool description ".repeat(12),
                read_only: true,
                mode: crate::spec::ToolMode::Static { input_schema: serde_json::Map::new(), response: json!({"ok": true}) },
            })
            .collect();
        let rep = analyze_simpack(&pack);
        let bloat = rep.prefix_lint.iter().find(|f| f.code == "tool_schema_bloat").expect("tool_schema_bloat finding");
        assert!(bloat.message.contains("tool_surface.hide_tools"), "{}", bloat.message);
        assert!(!bloat.message.contains("tool_surface.exclude"), "{}", bloat.message);
    }
}
