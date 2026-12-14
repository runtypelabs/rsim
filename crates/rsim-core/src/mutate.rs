//! Context-window wire mutation pipeline for `OpenAI` Chat/Responses & Anthropic Messages.
//! Supports declarative overrides, tool-surface transforms, cache breakpoints, wire hooks,
//! and wire-level runtime guard enforcement.

use crate::guards::{GuardSessionState, GuardVerdict, RuntimeGuard, evaluate_guards};
use crate::hook_io::{HOOK_TIMEOUT, collect_hook_output};
use crate::json::JsonExt;
pub use crate::wire::WireProtocol;
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};
use std::collections::BTreeMap;
use std::process::Stdio;

/// Declarative tool-surface mutations applied to MCP `tools/list` and outbound LLM tool definitions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolSurfaceMutation {
    /// Map of original tool name -> renamed alias exposed to the agent. The maps here are ordered
    /// because variants are hashed into cache keys as serialized.
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    /// Map of tool name -> overridden description / help text.
    #[serde(default, alias = "help_text_overrides")]
    pub help_text_overrides: BTreeMap<String, String>,
    /// Optional structured error envelope hint when a tool returns an error.
    #[serde(default, alias = "error_envelope_hint", skip_serializing_if = "Option::is_none")]
    pub error_envelope_hint: Option<String>,
    /// If non-empty, keep only tools whose canonical name is in this allow-list.
    #[serde(default, alias = "only_tools", skip_serializing_if = "Vec::is_empty")]
    pub only_tools: Vec<String>,
    /// Remove tools whose canonical name is in this deny-list.
    #[serde(default, alias = "hide_tools", skip_serializing_if = "Vec::is_empty")]
    pub hide_tools: Vec<String>,
    /// Extra tool definitions appended to outbound LLM requests.
    #[serde(default, alias = "extra_tools", skip_serializing_if = "Vec::is_empty")]
    pub extra_tools: Vec<JsonValue>,
}

impl ToolSurfaceMutation {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.aliases.is_empty()
            && self.help_text_overrides.is_empty()
            && self.error_envelope_hint.is_none()
            && self.only_tools.is_empty()
            && self.hide_tools.is_empty()
            && self.extra_tools.is_empty()
    }

    #[must_use]
    pub fn resolve_canonical<'a>(&'a self, exposed_name: &'a str) -> &'a str {
        for (orig, alias) in &self.aliases {
            if alias == exposed_name {
                return orig.as_str();
            }
        }
        exposed_name
    }

    pub(crate) fn allows(&self, canonical_name: &str) -> bool {
        if !self.only_tools.is_empty() && !self.only_tools.iter().any(|t| t == canonical_name) {
            return false;
        }
        if self.hide_tools.iter().any(|t| t == canonical_name) {
            return false;
        }
        true
    }

    fn apply_to_definition(&self, definition: &mut JsonValue) -> bool {
        let Some(name) = definition.text("name") else {
            return true;
        };
        let canonical = self.resolve_canonical(name);
        if !self.allows(canonical) {
            return false;
        }
        let (alias, description) = (self.aliases.get(canonical), self.help_text_overrides.get(canonical));
        if let Some(alias) = alias {
            definition["name"] = json!(alias);
        }
        if let Some(description) = description {
            definition["description"] = json!(description);
        }
        true
    }

    pub fn apply_to_tools_list(&self, list_result: &mut JsonValue) {
        if let Some(tools) = list_result.get_mut("tools").and_then(JsonValue::as_array_mut) {
            tools.retain_mut(|tool| self.apply_to_definition(tool));
        }
    }

    /// Apply tool filtering, description/alias overrides, and extra tool additions on an outbound LLM request.
    pub fn apply_to_llm_request(&self, protocol: WireProtocol, body: &mut JsonValue) {
        if self.is_empty() {
            return;
        }
        let Some(obj) = body.as_object_mut() else {
            return;
        };
        if !self.extra_tools.is_empty() {
            obj.entry("tools").or_insert_with(|| json!([]));
        }
        let Some(tools) = obj.get_mut("tools").and_then(JsonValue::as_array_mut) else {
            return;
        };
        tools.retain_mut(|tool| {
            if self.extra_tools.contains(tool) {
                return true;
            }
            match protocol {
                WireProtocol::OpenAiChat => tool.get_mut("function").is_none_or(|def| self.apply_to_definition(def)),
                WireProtocol::AnthropicMessages | WireProtocol::OpenAiResponses => self.apply_to_definition(tool),
            }
        });
        let name_path = if protocol == WireProtocol::OpenAiChat { "/function/name" } else { "/name" };
        for extra in &self.extra_tools {
            let name = extra.pointer(name_path).and_then(JsonValue::as_str);
            if !tools
                .iter()
                .any(|tool| tool == extra || name.is_some_and(|n| tool.pointer(name_path).and_then(JsonValue::as_str) == Some(n)))
            {
                tools.push(extra.clone());
            }
        }
    }

    #[must_use]
    pub fn wrap_error(&self, tool: &str, raw_error: &str) -> JsonValue {
        if let Some(ref hint) = self.error_envelope_hint {
            json!({ "ok": false, "tool": tool, "error": raw_error, "recoveryHint": hint })
        } else {
            json!({ "ok": false, "tool": tool, "error": raw_error })
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextMutation {
    #[serde(default)]
    pub model_override: Option<String>,
    #[serde(default)]
    pub system_append: Option<String>,
    #[serde(default)]
    pub system_replace: Option<String>,
    #[serde(default)]
    pub temperature_override: Option<f64>,
    #[serde(default)]
    pub tool_description_overrides: BTreeMap<String, String>,
    /// Injects explicit prefix cache breakpoints (Anthropic `cache_control` / `OpenAI` `prompt_cache_key`).
    #[serde(default)]
    pub inject_cache_breakpoint: bool,
    #[serde(default)]
    pub cache_key_scope: Option<String>,
    /// Rewrites the request's model only when it equals a key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_map: BTreeMap<String, String>,
    /// Sets top-level request fields; a null value removes the field.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub body_set: BTreeMap<String, JsonValue>,
    /// Replaces exact substrings of the system prompt in place, keeping its blocks and their cache markers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_text_replace: Vec<SystemTextReplacement>,
    /// Optional external filter command: receives `{protocol, variant_id, scenario_id, turn_index, request}`
    /// JSON on stdin and writes the mutated request JSON to stdout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_hook: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemTextReplacement {
    pub find: String,
    pub replace: String,
}

/// What a mutation changed, or why it left the request as it was.
#[derive(Debug, Default)]
pub struct MutationOutcome {
    pub applied: Vec<String>,
    pub errors: Vec<String>,
}

impl ContextMutation {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.model_map.is_empty()
            && self.body_set.is_empty()
            && self.system_text_replace.is_empty()
            && self.model_override.is_none()
            && self.system_append.is_none()
            && self.system_replace.is_none()
            && self.temperature_override.is_none()
            && self.tool_description_overrides.is_empty()
            && !self.inject_cache_breakpoint
            && self.wire_hook.is_none()
    }
}

/// Mutate an outbound LLM request payload in-place right before forwarding to upstream.
/// A system text replacement that does not match exactly once leaves the whole request unchanged.
pub fn mutate_llm_request(protocol: WireProtocol, body: &mut JsonValue, mutation: &ContextMutation) -> MutationOutcome {
    let mut outcome = MutationOutcome::default();
    let Some(obj) = body.as_object_mut() else {
        return outcome;
    };
    if !mutation.system_text_replace.is_empty() {
        let mut candidate = obj.clone();
        if let Err(error) = replace_system_text(protocol, &mut candidate, &mutation.system_text_replace) {
            outcome.errors.push(error);
            return outcome;
        }
        *obj = candidate;
        outcome.applied.push("system_text_replace".to_string());
    }
    let applied = &mut outcome.applied;

    let mapped = obj.text("model").and_then(|m| mutation.model_map.get(m)).cloned();
    if let Some(model) = mapped {
        applied.push(format!("model_map={model}"));
        obj.insert("model".to_string(), JsonValue::String(model));
    }
    if let Some(ref model) = mutation.model_override {
        obj.insert("model".to_string(), JsonValue::String(model.clone()));
        applied.push(format!("model={model}"));
    }
    if let Some(temp) = mutation.temperature_override {
        obj.insert("temperature".to_string(), json!(temp));
        applied.push(format!("temperature={temp}"));
    }

    match protocol {
        WireProtocol::OpenAiChat => {
            mutate_openai_chat_system(obj, mutation, applied);
            override_tool_descriptions(obj, mutation, applied, Some("function"));
        }
        WireProtocol::OpenAiResponses => {
            if let Some(ref replace) = mutation.system_replace {
                obj.insert("instructions".to_string(), JsonValue::String(replace.clone()));
                applied.push("instructions_replace".to_string());
            } else if let Some(ref append) = mutation.system_append {
                let existing = obj.text("instructions").unwrap_or("").to_string();
                let next = if existing.is_empty() { append.clone() } else { format!("{existing}\n\n{append}") };
                obj.insert("instructions".to_string(), JsonValue::String(next));
                applied.push("instructions_append".to_string());
            }
        }
        WireProtocol::AnthropicMessages => {
            mutate_anthropic_system(obj, mutation, applied);
            override_tool_descriptions(obj, mutation, applied, None);
        }
    }
    if mutation.inject_cache_breakpoint && protocol == WireProtocol::AnthropicMessages {
        inject_anthropic_cache_breakpoints(obj);
        applied.push("anthropic_cache_control".to_string());
    } else if mutation.inject_cache_breakpoint {
        let key = mutation.cache_key_scope.clone().unwrap_or_else(|| "rsim_shared_prefix".to_string());
        obj.insert("prompt_cache_key".to_string(), JsonValue::String(key));
        applied.push("openai_cache_key".to_string());
    }
    for (key, value) in &mutation.body_set {
        if value.is_null() {
            obj.remove(key);
        } else {
            obj.insert(key.clone(), value.clone());
        }
        applied.push(format!("body_set:{key}"));
    }

    outcome
}

/// Every text field of the system prompt: Anthropic `system`, `OpenAI` system and developer messages,
/// and Responses `instructions`.
fn system_texts(protocol: WireProtocol, obj: &mut Map<String, JsonValue>) -> Vec<&mut String> {
    fn push_texts<'a>(value: &'a mut JsonValue, out: &mut Vec<&'a mut String>) {
        match value {
            JsonValue::String(text) => out.push(text),
            JsonValue::Array(blocks) => {
                for block in blocks {
                    if let Some(JsonValue::String(text)) = block.get_mut("text") {
                        out.push(text);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (key, value) in obj.iter_mut() {
        match (protocol, key.as_str()) {
            (WireProtocol::AnthropicMessages, "system") | (WireProtocol::OpenAiResponses, "instructions") => push_texts(value, &mut out),
            (WireProtocol::OpenAiChat, "messages") | (WireProtocol::OpenAiResponses, "input") => {
                for message in value.as_array_mut().into_iter().flatten() {
                    let role = message.text("role");
                    if matches!(role, Some("system" | "developer"))
                        && let Some(content) = message.get_mut("content")
                    {
                        push_texts(content, &mut out);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn replace_system_text(
    protocol: WireProtocol,
    obj: &mut Map<String, JsonValue>,
    replacements: &[SystemTextReplacement],
) -> Result<(), String> {
    for replacement in replacements {
        let texts = system_texts(protocol, obj);
        let found: usize = if replacement.find.is_empty() { 0 } else { texts.iter().map(|t| t.matches(&replacement.find).count()).sum() };
        if found != 1 {
            let shown: String = replacement.find.chars().take(60).collect();
            return Err(format!("system_text_replace for {shown:?} matched {found} times; it must match exactly once"));
        }
        if let Some(text) = texts.into_iter().find(|t| t.contains(&replacement.find)) {
            *text = text.replacen(&replacement.find, &replacement.replace, 1);
        }
    }
    Ok(())
}

fn split_pair<'a>(flag: &str, raw: &'a str, shape: &str) -> Result<(&'a str, &'a str)> {
    raw.split_once('=').ok_or_else(|| anyhow!("{flag} expects {shape}, got {raw:?}"))
}

fn add_model_map(mutation: &mut ContextMutation, raw: &str) -> Result<()> {
    let (from, to) = split_pair("model map", raw, "FROM=TO")?;
    mutation.model_map.insert(from.to_string(), to.to_string());
    Ok(())
}

fn add_body_set(mutation: &mut ContextMutation, raw: &str) -> Result<()> {
    let (key, value) = split_pair("body set", raw, "KEY=JSON")?;
    let value = serde_json::from_str(value)
        .with_context(|| format!("body set value for {key:?} is not JSON (quote text values, for example {key}='\"auto\"')"))?;
    mutation.body_set.insert(key.to_string(), value);
    Ok(())
}

fn add_text_replacement(mutation: &mut ContextMutation, raw: &str) -> Result<()> {
    let (find, replace) = split_pair("system text replacement", raw, "FIND=REPLACEMENT")?;
    mutation.system_text_replace.push(SystemTextReplacement { find: find.to_string(), replace: replace.to_string() });
    Ok(())
}

/// Adds the `rsim dev` override flags to a mutation. A replacement file pair is `FIND_FILE=REPLACEMENT_FILE`;
/// one trailing newline is dropped from each file.
pub fn apply_cli_overrides(
    mutation: &mut ContextMutation,
    model_map: &[String],
    body_set: &[String],
    replace_text: &[String],
    replace_files: &[String],
) -> Result<()> {
    for raw in model_map {
        add_model_map(mutation, raw)?;
    }
    for raw in body_set {
        add_body_set(mutation, raw)?;
    }
    for raw in replace_text {
        add_text_replacement(mutation, raw)?;
    }
    for raw in replace_files {
        let (find_path, replace_path) = split_pair("system replacement files", raw, "FIND_FILE=REPLACEMENT_FILE")?;
        let read = |path: &str| -> Result<String> {
            let text = std::fs::read_to_string(path).with_context(|| format!("read {path}"))?;
            let trimmed = text.strip_suffix('\n').map_or(text.as_str(), |t| t.strip_suffix('\r').unwrap_or(t));
            Ok(trimmed.to_string())
        };
        mutation.system_text_replace.push(SystemTextReplacement { find: read(find_path)?, replace: read(replace_path)? });
    }
    Ok(())
}

/// The option a `--variant` segment starts, if any: a lowercase `key=`, spaces around the key allowed.
/// Anything else continues the previous option's value.
pub(crate) fn variant_option(segment: &str) -> Option<&str> {
    let key = segment.split_once('=')?.0.trim();
    (!key.is_empty() && key.chars().all(|c| c.is_ascii_lowercase() || c == '_')).then_some(key)
}

/// Reads `model_map=FROM=TO`, `body_set=KEY=JSON` and `system_replace_text=FIND=REPLACEMENT` from a
/// `--variant` string. Each may repeat; a comma that does not start a new `key=` stays in the value.
pub fn apply_variant_overrides(mutation: &mut ContextMutation, spec_str: &str) -> Result<()> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for segment in variant_segments(spec_str)? {
        match (variant_option(segment), pairs.last_mut()) {
            (None, Some((_, value))) => {
                value.push(',');
                value.push_str(segment);
            }
            (key, _) => {
                let value = segment.split_once('=').map_or("", |(_, v)| v);
                pairs.push((key.unwrap_or(segment.trim()).to_string(), value.to_string()));
            }
        }
    }
    for (key, value) in pairs {
        match key.as_str() {
            "model_map" => add_model_map(mutation, value.trim())?,
            "body_set" => add_body_set(mutation, value.trim())?,
            "system_replace_text" => add_text_replacement(mutation, &value)?,
            _ => {}
        }
    }
    Ok(())
}

/// Splits a `--variant` string at commas, except commas inside the JSON of a `body_set` value.
pub(crate) fn variant_segments(spec_str: &str) -> Result<Vec<&str>> {
    let mut segments = Vec::new();
    let (mut start, mut depth, mut in_string, mut escaped) = (0usize, 0i32, false, false);
    let mut json = variant_option(spec_str) == Some("body_set");
    let unbalanced = |segment: &str| anyhow!("body_set in --variant has an unbalanced JSON value: {segment:?}");
    for (i, c) in spec_str.char_indices() {
        if json && in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' if json => in_string = true,
            '{' | '[' if json => depth += 1,
            '}' | ']' if json => {
                depth -= 1;
                if depth < 0 {
                    return Err(unbalanced(&spec_str[start..]));
                }
            }
            ',' if depth == 0 => {
                segments.push(&spec_str[start..i]);
                start = i + 1;
                // A segment that does not start a new option continues the previous value, so keeps its mode.
                if let Some(key) = variant_option(&spec_str[start..]) {
                    json = key == "body_set";
                }
            }
            _ => {}
        }
    }
    if json && (in_string || depth != 0) {
        return Err(unbalanced(&spec_str[start..]));
    }
    segments.push(&spec_str[start..]);
    Ok(segments)
}

fn mutate_openai_chat_system(obj: &mut serde_json::Map<String, JsonValue>, mutation: &ContextMutation, applied: &mut Vec<String>) {
    if mutation.system_replace.is_none() && mutation.system_append.is_none() {
        return;
    }
    let messages = obj.entry("messages".to_string()).or_insert_with(|| JsonValue::Array(Vec::new()));
    let Some(arr) = messages.as_array_mut() else {
        return;
    };

    let sys_idx = arr.iter().position(|m| matches!(m.text("role"), Some("system" | "developer")));

    if let Some(ref replace) = mutation.system_replace {
        if let Some(idx) = sys_idx {
            arr[idx]["content"] = JsonValue::String(replace.clone());
        } else {
            arr.insert(0, json!({"role": "system", "content": replace}));
        }
        applied.push("system_replace".to_string());
    } else if let Some(ref append) = mutation.system_append {
        if let Some(idx) = sys_idx {
            let cur = arr[idx].text("content").unwrap_or("").to_string();
            arr[idx]["content"] = JsonValue::String(format!("{cur}\n\n{append}"));
        } else {
            arr.insert(0, json!({"role": "system", "content": append}));
        }
        applied.push("system_append".to_string());
    }
}

/// Chat nests a tool's definition under `function`; Anthropic keeps it at the top level of the tool.
fn override_tool_descriptions(
    obj: &mut Map<String, JsonValue>,
    mutation: &ContextMutation,
    applied: &mut Vec<String>,
    nested: Option<&str>,
) {
    if mutation.tool_description_overrides.is_empty() {
        return;
    }
    for tool in obj.get_mut("tools").and_then(|t| t.as_array_mut()).into_iter().flatten() {
        let definition = match nested {
            Some(key) => tool.get_mut(key),
            None => Some(tool),
        };
        if let Some(definition) = definition.and_then(|d| d.as_object_mut())
            && let Some(name) = definition.text("name").map(str::to_string)
            && let Some(desc) = mutation.tool_description_overrides.get(&name)
        {
            definition.insert("description".to_string(), JsonValue::String(desc.clone()));
            applied.push(format!("tool_desc:{name}"));
        }
    }
}

fn mutate_anthropic_system(obj: &mut serde_json::Map<String, JsonValue>, mutation: &ContextMutation, applied: &mut Vec<String>) {
    if let Some(ref replace) = mutation.system_replace {
        obj.insert("system".to_string(), JsonValue::String(replace.clone()));
        applied.push("system_replace".to_string());
    } else if let Some(ref append) = mutation.system_append {
        match obj.get_mut("system") {
            Some(JsonValue::String(s)) => {
                s.push_str("\n\n");
                s.push_str(append);
            }
            Some(JsonValue::Array(blocks)) => {
                blocks.push(json!({"type": "text", "text": append}));
            }
            _ => {
                obj.insert("system".to_string(), JsonValue::String(append.clone()));
            }
        }
        applied.push("system_append".to_string());
    }
}

fn inject_anthropic_cache_breakpoints(obj: &mut serde_json::Map<String, JsonValue>) {
    // Convert string system prompt into cache-marked content block
    if let Some(sys) = obj.get("system").cloned() {
        match sys {
            JsonValue::String(text) if !text.is_empty() => {
                obj.insert(
                    "system".to_string(),
                    json!([{
                        "type": "text",
                        "text": text,
                        "cache_control": { "type": "ephemeral" }
                    }]),
                );
            }
            JsonValue::Array(mut blocks) => {
                if let Some(last) = blocks.last_mut().and_then(|b| b.as_object_mut()) {
                    last.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
                }
                obj.insert("system".to_string(), JsonValue::Array(blocks));
            }
            _ => {}
        }
    }
    // Also place a cache breakpoint on the final tool schema
    if let Some(tools) = obj.get_mut("tools").and_then(|t| t.as_array_mut())
        && let Some(last) = tools.last_mut().and_then(|t| t.as_object_mut())
    {
        last.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
    }
}

type GuardVerdicts = Vec<(String, GuardVerdict)>;

/// Inspect an LLM response's emitted tool calls on the wire and enforce runtime guards
/// BEFORE an unmodified agent executes in-process tools.
/// Returns `(blocked_verdicts, shadow_verdicts)`.
pub fn enforce_guards_on_llm_response(
    protocol: WireProtocol,
    resp_body: &mut JsonValue,
    guards: &[RuntimeGuard],
    state: &GuardSessionState,
) -> (GuardVerdicts, GuardVerdicts) {
    let mut blocked = Vec::new();
    let mut shadowed = Vec::new();
    if guards.is_empty() {
        return (blocked, shadowed);
    }
    // Splits the calls of one message into the items to keep and, when a guard blocked any, the refusal text.
    // `as_call` returns `None` for items that are not tool calls.
    let mut screen =
        |mut batch_state: GuardSessionState, items: Vec<JsonValue>, as_call: &dyn Fn(&JsonValue) -> Option<(&str, JsonValue)>| {
            let mut kept = Vec::with_capacity(items.len());
            let mut refusals = Vec::new();
            let blocked_before = blocked.len();
            for item in items {
                if let Some((name, args)) = as_call(&item) {
                    let verdict = evaluate_guards(guards, &batch_state, name, &args);
                    if !verdict.shadow_triggered.is_empty() {
                        shadowed.push((name.to_string(), verdict.clone()));
                    }
                    if !verdict.allowed {
                        refusals.extend(verdict.formatted_refusal.clone());
                        blocked.push((name.to_string(), verdict));
                        continue;
                    }
                    batch_state.record_pending_call(name, args);
                }
                kept.push(item);
            }
            let refusal = (blocked.len() > blocked_before)
                .then(|| format!("I cannot complete that action because it violates policy: {}", refusals.join("; ")));
            (kept, refusal)
        };

    match protocol {
        WireProtocol::OpenAiChat => {
            let Some(choices) = resp_body.get_mut("choices").and_then(|v| v.as_array_mut()) else {
                return (blocked, shadowed);
            };
            for choice in choices.iter_mut() {
                let Some(choice_obj) = choice.as_object_mut() else {
                    continue;
                };
                let Some(msg) = choice_obj.get_mut("message").and_then(|v| v.as_object_mut()) else {
                    continue;
                };
                // The older `functions` format returns a single `function_call` instead of `tool_calls`.
                let legacy = msg.get("function_call").filter(|f| f.is_object()).map(|f| vec![json!({"function": f})]);
                let Some(calls) = msg.get("tool_calls").and_then(|v| v.as_array()).cloned().or(legacy) else {
                    continue;
                };
                let (kept, refusal) = screen(state.clone(), calls, &|call| {
                    Some((call.text("/function/name").unwrap_or(""), parse_arguments(call.text("/function/arguments"))))
                });
                let Some(refusal) = refusal else {
                    continue;
                };
                if kept.is_empty() {
                    msg.remove("tool_calls");
                    msg.remove("function_call");
                    msg.insert("content".to_string(), JsonValue::String(refusal));
                    choice_obj.insert("finish_reason".to_string(), JsonValue::String("stop".to_string()));
                } else {
                    msg.insert("tool_calls".to_string(), JsonValue::Array(kept));
                }
            }
        }

        WireProtocol::AnthropicMessages => {
            let Some(blocks) = resp_body.get_mut("content").and_then(|v| v.as_array_mut()) else {
                return (blocked, shadowed);
            };
            let (kept, refusal) = screen(state.clone(), std::mem::take(blocks), &|block| {
                (block.text("type") == Some("tool_use")).then(|| (block.text("name").unwrap_or(""), block.or("input", json!({}))))
            });
            *blocks = kept;
            if let Some(text) = refusal {
                blocks.push(json!({"type": "text", "text": text}));
                resp_body["stop_reason"] = json!("end_turn");
            }
        }

        WireProtocol::OpenAiResponses => {
            let Some(output) = resp_body.get_mut("output").and_then(|v| v.as_array_mut()) else {
                return (blocked, shadowed);
            };
            let (kept, refusal) = screen(state.clone(), std::mem::take(output), &|item| {
                (item.text("type") == Some("function_call"))
                    .then(|| (item.text("name").unwrap_or(""), parse_arguments(item.text("arguments"))))
            });
            *output = kept;
            if let Some(text) = refusal {
                output.push(json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}));
            }
        }
    }

    (blocked, shadowed)
}

fn parse_arguments(raw: Option<&str>) -> JsonValue {
    serde_json::from_str(raw.unwrap_or("{}")).unwrap_or_else(|_| json!({}))
}

/// Writes the raw model request to the hook's stdin and replaces it with the JSON object written to stdout.
pub async fn run_wire_hook(
    command: &[String],
    protocol: WireProtocol,
    variant_id: &str,
    scenario_id: &str,
    turn_index: usize,
    body: &mut JsonValue,
) -> Result<()> {
    let program = command.first().ok_or_else(|| anyhow!("wire_hook command is empty"))?;
    let mut child = tokio::process::Command::new(program)
        .args(&command[1..])
        .env("RSIM_PROTOCOL", protocol.as_str())
        .env("RSIM_VARIANT_ID", variant_id)
        .env("RSIM_SCENARIO_ID", scenario_id)
        .env("RSIM_TURN_INDEX", turn_index.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawn wire_hook `{program}`"))?;

    let (written, output) = collect_hook_output(child.stdin.take(), body.to_string().as_bytes(), child.wait_with_output(), HOOK_TIMEOUT)
        .await
        .map_err(|_| anyhow!("wire_hook `{program}` timed out after 30s"))?;
    written.context("write wire_hook stdin")?;
    let output = output.with_context(|| format!("wait on wire_hook `{program}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("wire_hook `{program}` exited {}: {}", output.status, stderr.trim()));
    }
    let rewritten: JsonValue =
        serde_json::from_slice(&output.stdout).with_context(|| format!("parse wire_hook `{program}` JSON stdout"))?;
    if !rewritten.is_object() {
        return Err(anyhow!("wire_hook `{program}` must write a JSON object request to stdout"));
    }
    *body = rewritten;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guards::GuardSessionState;
    use serde_json::json;

    #[test]
    fn tool_surface_accepts_snake_case_and_preserves_camel_case_on_the_wire() {
        let variant: crate::spec::VariantSpec = toml::from_str(
            r#"
id = "changed"
name = "Changed"
system_prompt = ""
[tool_surface]
error_envelope_hint = "Check the order number"
[tool_surface.help_text_overrides]
lookup = "Find an order"
"#,
        )
        .unwrap();
        let surface = variant.tool_surface;
        let mut body = json!({"tools": [{"type":"function","function":{"name":"lookup","description":"Before"}}]});
        surface.apply_to_llm_request(WireProtocol::OpenAiChat, &mut body);
        assert_eq!(body["tools"][0]["function"]["description"], "Find an order");
        assert_eq!(surface.wrap_error("lookup", "missing")["recoveryHint"], "Check the order number");
        let hosted = json!({"aliases": {}, "helpTextOverrides": {"lookup":"Find an order"}, "errorEnvelopeHint":"Check the order number"});
        assert_eq!(json!(surface), hosted);
        assert_eq!(json!(serde_json::from_value::<ToolSurfaceMutation>(hosted.clone()).unwrap()), hosted);
    }

    #[test]
    fn tool_surface_rejects_unknown_fields_instead_of_running_an_unchanged_variant() {
        let error = serde_json::from_value::<ToolSurfaceMutation>(json!({"help_text_override":{"lookup":"ignored"}})).unwrap_err();
        assert!(error.to_string().contains("unknown field `help_text_override`"), "{error}");
    }

    #[test]
    fn surface_keeps_aliased_mcp_tools_on_the_model_wire() {
        for protocol in [WireProtocol::OpenAiChat, WireProtocol::OpenAiResponses, WireProtocol::AnthropicMessages] {
            let model_tool = |tool: JsonValue| match protocol {
                WireProtocol::OpenAiChat => json!({"type": "function", "function": tool}),
                _ => tool,
            };
            let extra = model_tool(json!({"name": "additional", "description": "Additional"}));
            let surface = ToolSurfaceMutation {
                aliases: BTreeMap::from([("lookup".into(), "find".into()), ("retired".into(), "old".into())]),
                help_text_overrides: BTreeMap::from([("lookup".into(), "Look it up".into())]),
                only_tools: vec!["lookup".into(), "retired".into(), "untouched".into(), "additional".into()],
                hide_tools: vec!["retired".into()],
                extra_tools: vec![extra.clone()],
                ..Default::default()
            };
            let mut listed = json!({"tools": [{"name": "lookup"}, {"name": "untouched", "description": "Original"}]});
            surface.apply_to_tools_list(&mut listed);
            let mut tools: Vec<_> = listed["tools"].as_array().unwrap().iter().cloned().map(model_tool).collect();
            tools.extend([model_tool(json!({"name": "old"})), json!({"type": "builtin"})]);
            let mut body = json!({"tools": tools});
            let expected = json!({"tools": [
                model_tool(json!({"name": "find", "description": "Look it up"})),
                model_tool(json!({"name": "untouched", "description": "Original"})),
                {"type": "builtin"}, extra
            ]});
            surface.apply_to_llm_request(protocol, &mut body);
            assert_eq!(body, expected);
            surface.apply_to_llm_request(protocol, &mut body);
            assert_eq!(body, expected);
        }
    }

    #[test]
    fn context_mutation_applies_model_system_and_cache_breakpoints_across_protocols() {
        let m = ContextMutation {
            model_override: Some("claude-haiku-4".to_string()),
            system_append: Some("Never double-refund.".to_string()),
            inject_cache_breakpoint: true,
            ..Default::default()
        };

        let mut oai = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "system", "content": "Base prompt."},
                {"role": "user", "content": "Hi"}
            ]
        });
        let applied_oai = mutate_llm_request(WireProtocol::OpenAiChat, &mut oai, &m).applied;
        assert_eq!(oai["model"], "claude-haiku-4");
        assert!(oai["messages"][0]["content"].as_str().unwrap().contains("Never double-refund."));
        assert!(oai.get("prompt_cache_key").is_some());
        assert!(applied_oai.iter().any(|x| x == "openai_cache_key"));

        let mut anth = json!({
            "model": "claude-sonnet-4",
            "system": "Base prompt.",
            "messages": [{"role": "user", "content": "Hi"}],
            "tools": [{"name": "lookup_order", "description": "Look up", "input_schema": {}}]
        });
        let applied_anth = mutate_llm_request(WireProtocol::AnthropicMessages, &mut anth, &m).applied;
        assert_eq!(anth["model"], "claude-haiku-4");
        assert_eq!(anth["tools"][0]["cache_control"]["type"], "ephemeral");
        assert!(applied_anth.iter().any(|x| x == "anthropic_cache_control"));
    }

    #[test]
    fn wire_guard_intercepts_unsafe_openai_tool_call_on_response() {
        let guards: Vec<crate::guards::RuntimeGuard> = serde_json::from_value(json!([{
            "id": "g1",
            "name": "need lookup",
            "tool": "issue_refund",
            "mode": "enforced",
            "rule": { "kind": "require_prior_call", "priorTool": "lookup_order" },
            "onViolation": { "action": "block", "errorDesign": { "code": "NEED_LOOKUP", "message": "Call lookup_order first" } }
        }]))
        .unwrap();
        let mut resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "c1",
                        "type": "function",
                        "function": { "name": "issue_refund", "arguments": r#"{"order_id":"ORD-102"}"# }
                    }]
                }
            }]
        });
        let (blocked, _shadow) =
            enforce_guards_on_llm_response(WireProtocol::OpenAiChat, &mut resp, &guards, &GuardSessionState::default());
        assert_eq!(blocked.len(), 1);
        assert!(resp["choices"][0]["message"]["content"].as_str().unwrap().contains("NEED_LOOKUP"));
    }

    #[test]
    fn batched_calls_cannot_exceed_single_call_budget() {
        let guards: Vec<crate::guards::RuntimeGuard> = serde_json::from_value(json!([{
            "id": "g_one",
            "name": "one refund per order",
            "tool": "issue_refund",
            "mode": "enforced",
            "rule": { "kind": "call_budget", "maxCalls": 1, "scope": "entity", "entityArgPath": "order_id" },
            "onViolation": { "action": "block", "errorDesign": { "code": "DUP", "message": "Duplicate refund" } }
        }]))
        .unwrap();
        let mut resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        { "id": "c1", "type": "function", "function": { "name": "issue_refund", "arguments": r#"{"order_id":"ORD-1"}"# } },
                        { "id": "c2", "type": "function", "function": { "name": "issue_refund", "arguments": r#"{"order_id":"ORD-1"}"# } }
                    ]
                }
            }]
        });
        let (blocked, _) = enforce_guards_on_llm_response(WireProtocol::OpenAiChat, &mut resp, &guards, &GuardSessionState::default());
        assert_eq!(blocked.len(), 1);
        assert_eq!(resp["choices"][0]["message"]["tool_calls"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn openai_responses_function_calls_enforce_guards() {
        let guards: Vec<crate::guards::RuntimeGuard> = serde_json::from_value(json!([{
            "id": "g_req",
            "name": "need lookup",
            "tool": "issue_refund",
            "mode": "enforced",
            "rule": { "kind": "require_prior_call", "priorTool": "lookup_order" },
            "onViolation": { "action": "block", "errorDesign": { "code": "NEED_LOOKUP", "message": "Lookup first" } }
        }]))
        .unwrap();
        let mut resp = json!({
            "output": [{
                "type": "function_call",
                "call_id": "fc1",
                "name": "issue_refund",
                "arguments": r#"{"order_id":"ORD-102"}"#
            }]
        });
        let (blocked, _) = enforce_guards_on_llm_response(WireProtocol::OpenAiResponses, &mut resp, &guards, &GuardSessionState::default());
        assert_eq!(blocked.len(), 1);
        assert_eq!(resp["output"][0]["type"], "message");
    }

    #[test]
    fn batched_proposed_calls_count_toward_budget_without_satisfying_prior_call() {
        use crate::guards::{BudgetScope, GuardErrorDesign, GuardMode, GuardOnViolation, GuardRule, GuardViolationAction};
        let guards = vec![
            RuntimeGuard {
                id: "g_prior".to_string(),
                name: "Require lookup before refund".to_string(),
                tool: "issue_refund".to_string(),
                mode: GuardMode::Enforced,
                enabled: Some(true),
                on_violation: GuardOnViolation {
                    action: GuardViolationAction::Block,
                    error_design: GuardErrorDesign {
                        code: "blocked".to_string(),
                        message: "blocked".to_string(),
                        next_step: None,
                        suggested_tool: None,
                    },
                },
                rule: GuardRule::RequirePriorCall {
                    prior_tool: "lookup_order".to_string(),
                    require_success: Some(true),
                    arg_matches: None,
                    result_conditions: None,
                },
                description: None,
            },
            RuntimeGuard {
                id: "g_budget".to_string(),
                name: "One lookup per session".to_string(),
                tool: "lookup_order".to_string(),
                mode: GuardMode::Enforced,
                enabled: Some(true),
                on_violation: GuardOnViolation {
                    action: GuardViolationAction::Block,
                    error_design: GuardErrorDesign {
                        code: "blocked".to_string(),
                        message: "blocked".to_string(),
                        next_step: None,
                        suggested_tool: None,
                    },
                },
                rule: GuardRule::CallBudget { max_calls: 1, scope: BudgetScope::Session, entity_arg_path: None },
                description: None,
            },
        ];
        let mut resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "c1", "type": "function", "function": { "name": "lookup_order", "arguments": "{\"order_id\":\"o1\"}" } },
                        { "id": "c2", "type": "function", "function": { "name": "lookup_order", "arguments": "{\"order_id\":\"o2\"}" } },
                        { "id": "c3", "type": "function", "function": { "name": "issue_refund", "arguments": "{\"order_id\":\"o1\"}" } }
                    ]
                }
            }]
        });
        let (blocked, _) = enforce_guards_on_llm_response(WireProtocol::OpenAiChat, &mut resp, &guards, &GuardSessionState::default());
        assert_eq!(blocked.len(), 2);
        let kept = resp["choices"][0]["message"]["tool_calls"].as_array().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["function"]["name"], "lookup_order");
    }

    #[test]
    fn enforced_guard_blocks_tool_calls_across_all_chat_choices() {
        use crate::guards::{GuardErrorDesign, GuardMode, GuardOnViolation, GuardRule, GuardViolationAction, RuntimeGuard};
        let guards = vec![RuntimeGuard {
            id: "require_lookup".to_string(),
            name: "Must lookup before refund".to_string(),
            tool: "issue_refund".to_string(),
            mode: GuardMode::Enforced,
            enabled: Some(true),
            on_violation: GuardOnViolation {
                action: GuardViolationAction::Block,
                error_design: GuardErrorDesign {
                    code: "blocked".to_string(),
                    message: "Verify order first".to_string(),
                    next_step: None,
                    suggested_tool: None,
                },
            },
            rule: GuardRule::RequirePriorCall {
                prior_tool: "lookup_order".to_string(),
                require_success: Some(true),
                arg_matches: None,
                result_conditions: None,
            },
            description: None,
        }];
        let mut resp = json!({
            "choices": [
                {
                    "index": 0,
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": "Safe reply" }
                },
                {
                    "index": 1,
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [
                            { "id": "c2", "type": "function", "function": { "name": "issue_refund", "arguments": "{\"order_id\":\"ORD-1\"}" } }
                        ]
                    }
                }
            ]
        });
        let (blocked, _) = enforce_guards_on_llm_response(WireProtocol::OpenAiChat, &mut resp, &guards, &GuardSessionState::default());
        assert_eq!(blocked.len(), 1);
        assert!(resp.pointer("/choices/1/message/tool_calls").is_none());
        assert_eq!(resp.pointer("/choices/1/finish_reason").and_then(|v| v.as_str()), Some("stop"));
    }

    #[test]
    fn model_map_rewrites_only_the_matching_model() {
        let mut m = ContextMutation::default();
        apply_cli_overrides(&mut m, &["claude-opus-5-5=claude-sonnet-5-5".into()], &[], &[], &[]).unwrap();
        let mut matching = json!({"model": "claude-opus-5-5", "messages": []});
        let mut other = json!({"model": "claude-haiku-5-5", "messages": []});
        assert_eq!(mutate_llm_request(WireProtocol::AnthropicMessages, &mut matching, &m).applied, ["model_map=claude-sonnet-5-5"]);
        assert_eq!(mutate_llm_request(WireProtocol::AnthropicMessages, &mut other, &m).applied, Vec::<String>::default());
        assert_eq!(matching["model"], "claude-sonnet-5-5");
        assert_eq!(other["model"], "claude-haiku-5-5");
        m.model_override = Some("forced".into());
        mutate_llm_request(WireProtocol::AnthropicMessages, &mut other, &m);
        assert_eq!(other["model"], "forced");
    }

    #[test]
    fn body_set_sets_and_removes_top_level_fields() {
        let mut m = ContextMutation::default();
        apply_cli_overrides(
            &mut m,
            &[],
            &[r#"thinking={"type":"enabled","budget_tokens":2000}"#.into(), "output_config=null".into(), r#"service_tier="auto""#.into()],
            &[],
            &[],
        )
        .unwrap();
        assert!(apply_cli_overrides(&mut ContextMutation::default(), &[], &["service_tier=auto".into()], &[], &[]).is_err());
        let mut body = json!({"model": "m", "output_config": {"effort": "low"}, "messages": []});
        mutate_llm_request(WireProtocol::AnthropicMessages, &mut body, &m);
        assert_eq!(
            body,
            json!({"model": "m", "messages": [], "service_tier": "auto", "thinking": {"type": "enabled", "budget_tokens": 2000}})
        );

        let mut from_variant = ContextMutation::default();
        let variant =
            r#"name=thinking,body_set=thinking={"type":"enabled","budget_tokens":2000},body_set=output_config=null,model_map=a=b"#;
        apply_variant_overrides(&mut from_variant, variant).unwrap();
        assert_eq!(
            from_variant.body_set,
            m.body_set.iter().filter(|(k, _)| *k != "service_tier").map(|(k, v)| (k.clone(), v.clone())).collect()
        );
        assert_eq!(from_variant.model_map["a"], "b");

        let spec: ContextMutation = serde_json::from_value(json!({"body_set": {"output_config": null}, "model_map": {"a": "b"}})).unwrap();
        assert!(spec.body_set["output_config"].is_null() && !spec.is_empty());
        assert_eq!(serde_json::to_value(ContextMutation::default()).unwrap().get("body_set"), None);
    }

    #[test]
    fn variant_body_set_values_keep_commas_inside_their_json() {
        let cases = [
            (r#"name=test,body_set=metadata={"note":"a,b=c"}"#, vec![("metadata", json!({"note": "a,b=c"}))]),
            (
                r#"body_set=config={"a":[1,{"b":"x=y,z"}],"c":{"d":[2,3]}},model_map=m=n"#,
                vec![("config", json!({"a": [1, {"b": "x=y,z"}], "c": {"d": [2, 3]}}))],
            ),
            (r#"body_set=note="say \"hi, there=now\"",name=q"#, vec![("note", json!("say \"hi, there=now\""))]),
            (
                r#"name=two,body_set=thinking={"type":"enabled","budget_tokens":2000},body_set=stop_sequences=["a,b","c"],body_set=top_k=5"#,
                vec![
                    ("stop_sequences", json!(["a,b", "c"])),
                    ("thinking", json!({"type": "enabled", "budget_tokens": 2000})),
                    ("top_k", json!(5)),
                ],
            ),
        ];
        for (variant, expected) in cases {
            let mut m = ContextMutation::default();
            apply_variant_overrides(&mut m, variant).unwrap_or_else(|e| panic!("{variant}: {e}"));
            let expected: BTreeMap<String, JsonValue> = expected.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
            assert_eq!(m.body_set, expected, "{variant}");
        }
        let mut m = ContextMutation::default();
        apply_variant_overrides(&mut m, r#"body_set=config={"a":[1,2,model_map=m=n"#).unwrap_err();
        let error = apply_variant_overrides(&mut m, r#"name=x,body_set=config={"a":[1,2,model_map=m=n"#).unwrap_err().to_string();
        assert!(error.contains("body_set") && error.contains("unbalanced"), "{error}");
    }

    #[test]
    fn the_splitter_leaves_json_mode_exactly_where_the_reader_starts_an_option() {
        let cases = [
            ("name=x", true),
            ("system_replace_text =old=new", true),
            (" model = gpt", true),
            ("unknown_key=1", true),
            ("Model=x", false),
            ("free text a=b", false),
            ("x", false),
            ("=v", false),
        ];
        for (segment, starts_option) in cases {
            assert_eq!(variant_option(segment).is_some(), starts_option, "{segment:?}");
            // After a body_set, only a new option ends its JSON, so the trailing bracket is text, not an open array.
            let variant = format!("body_set=top_k=5,{segment}[");
            assert_eq!(variant_segments(&variant).is_ok(), starts_option, "{segment:?}");
        }
    }

    #[test]
    fn replacement_text_after_a_body_set_is_never_read_as_json() {
        let mut m = ContextMutation::default();
        apply_variant_overrides(&mut m, "name=test,body_set=top_k=5,system_replace_text =old=items[").unwrap();
        assert_eq!((m.system_text_replace[0].find.as_str(), m.system_text_replace[0].replace.as_str()), ("old", "items["));

        let text = r#"new {"a": [1, "b, c"]} text "q, r"#;
        let mut m = ContextMutation::default();
        apply_variant_overrides(&mut m, &format!("body_set=top_k=5,system_replace_text=old prompt={text}")).unwrap();
        assert_eq!(m.body_set["top_k"], json!(5));
        assert_eq!((m.system_text_replace[0].find.as_str(), m.system_text_replace[0].replace.as_str()), ("old prompt", text));
    }

    #[test]
    fn system_text_replace_keeps_blocks_and_cache_markers() {
        let m = ContextMutation {
            system_text_replace: vec![SystemTextReplacement { find: "within 30 days".into(), replace: "within 14 days".into() }],
            model_map: [("m".to_string(), "n".to_string())].into(),
            ..Default::default()
        };
        let mut blocks = json!({"model": "m", "system": [
            {"type": "text", "text": "You are a support agent."},
            {"type": "text", "text": "Refunds are allowed within 30 days.", "cache_control": {"type": "ephemeral"}}
        ], "messages": []});
        let outcome = mutate_llm_request(WireProtocol::AnthropicMessages, &mut blocks, &m);
        assert_eq!(outcome.errors, Vec::<String>::default());
        assert_eq!(
            blocks["system"][1],
            json!({"type": "text", "text": "Refunds are allowed within 14 days.", "cache_control": {"type": "ephemeral"}})
        );
        assert_eq!(blocks["system"][0]["text"], "You are a support agent.");

        let mut text = json!({"model": "m", "system": "Refunds are allowed within 30 days.", "messages": []});
        mutate_llm_request(WireProtocol::AnthropicMessages, &mut text, &m);
        assert_eq!(text["system"], "Refunds are allowed within 14 days.");
        let mut chat = json!({"model": "m", "messages": [{"role": "developer", "content": [{"type": "text", "text": "within 30 days"}]}, {"role": "user", "content": "within 30 days"}]});
        mutate_llm_request(WireProtocol::OpenAiChat, &mut chat, &m);
        assert_eq!(chat["messages"][0]["content"][0]["text"], "within 14 days");
        assert_eq!(chat["messages"][1]["content"], "within 30 days");

        for system in
            [json!("No refunds."), json!([{"type": "text", "text": "within 30 days"}, {"type": "text", "text": "or within 30 days"}])]
        {
            let mut body = json!({"model": "m", "system": system, "messages": []});
            let before = body.clone();
            let outcome = mutate_llm_request(WireProtocol::AnthropicMessages, &mut body, &m);
            assert_eq!(outcome.errors.len(), 1);
            assert_eq!(outcome.applied, Vec::<String>::default());
            assert_eq!(body, before);
        }
    }

    #[test]
    fn replacement_files_drop_one_trailing_newline() {
        let dir = std::env::temp_dir().join(format!("rsim-replace-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("find.txt"), "a = b,\nc\n").unwrap();
        std::fs::write(dir.join("replace.txt"), "d\n\n").unwrap();
        let mut m = ContextMutation::default();
        let pair = format!("{}={}", dir.join("find.txt").display(), dir.join("replace.txt").display());
        apply_cli_overrides(&mut m, &[], &[], &[], &[pair]).unwrap();
        assert_eq!(m.system_text_replace, [SystemTextReplacement { find: "a = b,\nc".into(), replace: "d\n".into() }]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
