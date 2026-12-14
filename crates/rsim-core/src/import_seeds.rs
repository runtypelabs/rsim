use crate::json::JsonExt;
use crate::trace_replay::{RecordedModelCall, RecordedOutcomeSeed, RecordedToolCallSeed, TraceSeedSpec};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

struct Span {
    id: String,
    operation: String,
    start: Option<i64>,
    input: Value,
    system_instructions: Option<String>,
    output: Option<Value>,
    raw_request: Value,
    raw_response: Value,
    tool: Option<String>,
    call_id: Option<String>,
    failed: bool,
    truncated: bool,
}

type Traces = BTreeMap<String, Vec<Span>>;

pub fn read_exports(paths: &[PathBuf]) -> Result<Vec<TraceSeedSpec>> {
    let mut traces = Traces::new();
    for path in paths {
        let mut import = || -> Result<()> {
            let file = std::fs::File::open(path)?;
            let doc = serde_json::from_reader(std::io::BufReader::new(file))
                .context("expected one JSON trace export per file; for existing replay seeds use rsim step-replay <spec> --seeds <file>")?;
            collect(&doc, &mut traces)
        };
        import().with_context(|| format!("import trace export {}", path.display()))?;
    }
    ensure!(!traces.is_empty(), "no gen_ai spans or Runtype traces in export");
    traces.into_iter().map(|(id, spans)| build_seed(&id, spans).with_context(|| format!("trace {id}"))).collect()
}

fn collect(doc: &Value, traces: &mut Traces) -> Result<()> {
    let tree = doc.get("data").unwrap_or(doc);
    if let Some(root) = tree.get("root") {
        let entry = &root["entry"];
        let id =
            entry["executionSessionId"].as_str().or(entry["id"].as_str()).context("Runtype trace has no root execution or entry ID")?;
        ensure!(!traces.contains_key(id), "duplicate Runtype trace {id}");
        let cut = tree["contentUnavailable"] == true || !tree["truncation"].is_null() || !tree["childTruncation"].is_null();
        return tree_spans(root, traces.entry(id.into()).or_default(), false, cut);
    }
    let resources = doc["resourceSpans"].as_array().context(
        "expected OTLP resourceSpans or Runtype root.entry, not a transcript or seed. Capture model requests and responses with rsim proxy, or pass existing seeds to rsim step-replay <spec> --seeds <file>",
    )?;
    for resource in resources {
        for scope in resource["scopeSpans"].as_array().context("OTLP resource is missing scopeSpans")? {
            for s in scope["spans"].as_array().context("OTLP scope is missing spans")? {
                let attrs = attributes(&s["attributes"])?;
                let op =
                    attrs.text("gen_ai.operation.name").unwrap_or_else(|| s["name"].as_str().unwrap_or("").split(' ').next().unwrap_or(""));
                if !matches!(op, "invoke_agent" | "chat" | "generate_content" | "text_completion" | "execute_tool") {
                    continue;
                }
                let trace = s["traceId"].as_str().filter(|v| !v.is_empty()).context("missing OTLP traceId")?;
                let id = s["spanId"].as_str().filter(|v| !v.is_empty()).context("missing OTLP spanId")?;
                let field = |key: &str| attrs.get(key).map(decode_json);
                let tool = op == "execute_tool";
                let input = field(if tool { "gen_ai.tool.call.arguments" } else { "gen_ai.input.messages" });
                let output = field(if tool { "gen_ai.tool.call.result" } else { "gen_ai.output.messages" });
                let req = field("input.value").unwrap_or(Value::Null);
                let res = field("output.value");
                let start = s.get("startTimeUnixNano").map(|v| integer(v).context("invalid startTimeUnixNano")).transpose()?;
                let cut_message_json = ["gen_ai.input.messages", "gen_ai.output.messages"]
                    .iter()
                    .any(|key| attrs.get(*key).and_then(Value::as_str).is_some_and(|text| serde_json::from_str::<Value>(text).is_err()));
                let cut = ["gen_ai.system_instructions", "gen_ai.tool.definitions"].iter().filter_map(|k| attrs.get(*k)).any(content_cut)
                    || cut_message_json
                    || attrs.get("gen_ai.content.truncated") == Some(&Value::Bool(true))
                    || attrs.get("runtype.content.truncated") == Some(&Value::Bool(true))
                    || integer(&s["droppedAttributesCount"]).is_some_and(|v| v > 0);
                traces.entry(trace.into()).or_default().push(Span {
                    id: id.into(),
                    operation: op.into(),
                    start,
                    input: input.unwrap_or_else(|| req.clone()),
                    system_instructions: system_instructions(attrs.get("gen_ai.system_instructions"))?,
                    output: output.or_else(|| res.clone()),
                    raw_request: req,
                    raw_response: res.unwrap_or(Value::Null),
                    tool: attrs.text("gen_ai.tool.name").map(str::to_owned),
                    call_id: attrs.text("gen_ai.tool.call.id").map(str::to_owned),
                    failed: s.pointer("/status/code").is_some_and(|c| c == 2 || c == "STATUS_CODE_ERROR"),
                    truncated: cut,
                });
            }
        }
    }
    Ok(())
}

fn tree_spans(node: &Value, spans: &mut Vec<Span>, in_model: bool, cut: bool) -> Result<()> {
    let entry = node.get("entry").context("Runtype node is missing entry")?;
    let op = match entry["type"].as_str() {
        Some("model") => "chat",
        Some("tool") => "execute_tool",
        Some("agent") => "invoke_agent",
        _ => "",
    };
    let model = op == "chat";
    if !op.is_empty() && (!in_model || !model) {
        let attrs = &entry["metadata"]["otlpAttributes"];
        let input = entry.get("input").filter(|v| !v.is_null()).or(node.pointer("/startEntry/input")).map_or(Value::Null, decode_json);
        let output = entry.get("output").map(decode_json);
        spans.push(Span {
            id: entry["otlpSpanId"].as_str().or(entry["id"].as_str()).context("Runtype span missing ID")?.into(),
            operation: op.into(),
            start: node["startedAt"]
                .as_str()
                .or(entry["timestamp"].as_str())
                .map(DateTime::parse_from_rfc3339)
                .transpose()?
                .and_then(|t| t.timestamp_nanos_opt()),
            raw_request: input.clone(),
            raw_response: output.clone().unwrap_or_default(),
            input,
            system_instructions: system_instructions(
                entry["metadata"].get("systemInstructions").filter(|v| !v.is_null()).or(attrs.get("gen_ai.system_instructions")),
            )?,
            output,
            tool: entry["toolName"].as_str().or(attrs["gen_ai.tool.name"].as_str()).map(str::to_owned),
            call_id: entry["toolCallId"].as_str().or(attrs["gen_ai.tool.call.id"].as_str()).map(str::to_owned),
            failed: node["failed"] == true || entry["status"] == "failed",
            truncated: cut
                || content_cut(&entry["metadata"]["systemInstructions"])
                || content_cut(&attrs["gen_ai.system_instructions"])
                || content_cut(&entry["metadata"]["toolDefinitions"]),
        });
    }
    if let Some(children) = node["children"].as_array() {
        for child in children {
            tree_spans(child, spans, model || in_model, cut)?;
        }
    }
    Ok(())
}

fn integer(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

fn attributes(v: &Value) -> Result<Map<String, Value>> {
    if v.is_null() {
        return Ok(Map::new());
    }
    v.as_array()
        .context("expected OTLP attribute array")?
        .iter()
        .map(|a| Ok((a["key"].as_str().context("missing attribute key")?.into(), any_value(&a["value"])?)))
        .collect()
}

fn any_value(v: &Value) -> Result<Value> {
    for key in ["stringValue", "boolValue", "doubleValue", "bytesValue"] {
        if let Some(val) = v.get(key) {
            return Ok(val.clone());
        }
    }
    if let Some(val) = v.get("intValue") {
        return Ok(json!(integer(val).context("invalid OTLP intValue")?));
    }
    if let Some(arr) = v.pointer("/arrayValue/values").and_then(Value::as_array) {
        return arr.iter().map(any_value).collect::<Result<Vec<_>>>().map(Value::Array);
    }
    if let Some(kv) = v.get("kvlistValue") {
        return Ok(Value::Object(attributes(&kv["values"])?));
    }
    if v.get("arrayValue").is_some() {
        return Ok(json!([]));
    }
    bail!("unsupported OTLP attribute value");
}

fn decode_json(v: &Value) -> Value {
    v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| v.clone())
}

fn content_cut(v: &Value) -> bool {
    match v {
        Value::String(s) => {
            s.contains("[runtype: text omitted, ")
                || s.contains(" earlier messages omitted]")
                || s.contains("[runtype: truncated, ")
                || s.contains("…[truncated ")
                || s.contains("...[truncated ")
                || s.ends_with("[truncated at ingest]")
        }
        Value::Object(m) => m.values().any(content_cut),
        Value::Array(arr) => arr.iter().any(content_cut),
        _ => false,
    }
}

fn wire_protocol(req: &Value, res: &Value) -> Option<&'static str> {
    if !req["model"].is_string() {
        return None;
    }
    if req.get("input").is_some() && res["output"].is_array() {
        return Some("openai_responses");
    }
    if req["messages"].is_array() {
        if res["choices"].is_array() {
            return Some("openai_chat");
        }
        if res["type"] == "message" && res["content"].is_array() {
            return Some("anthropic_messages");
        }
    }
    None
}

fn is_text_block(part: &Value) -> bool {
    matches!(part["type"].as_str(), Some("text" | "input_text" | "output_text"))
}

fn text_content(m: &Value) -> Option<String> {
    if let Some(s) = m["content"].as_str() {
        return Some(s.into());
    }
    let parts = m["parts"].as_array().or(m["content"].as_array())?;
    let texts: Vec<_> = parts.iter().filter(|p| is_text_block(p)).filter_map(|p| p["content"].as_str().or(p["text"].as_str())).collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

fn block_text(part: &Value) -> Result<&str> {
    ensure!(is_text_block(part), "cannot replay non-text content block in opening conversation");
    part["text"].as_str().or(part["content"].as_str()).context("missing text content")
}

fn text_or_blocks(content: &Value) -> Result<String> {
    if let Some(s) = content.as_str() {
        return Ok(s.to_owned());
    }
    let blocks = content.as_array().context("expected text or text blocks")?;
    Ok(blocks.iter().map(block_text).collect::<Result<Vec<_>>>()?.join("\n"))
}

fn system_instructions(raw: Option<&Value>) -> Result<Option<String>> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let text = if let Some(s) = raw.as_str() {
        match serde_json::from_str::<Value>(s) {
            Ok(Value::String(decoded)) => decoded,
            Ok(parts @ Value::Array(_)) => text_or_blocks(&parts).unwrap_or_else(|_| s.to_owned()),
            _ => s.to_owned(),
        }
    } else {
        text_or_blocks(raw).context("invalid exported system instructions")?
    };
    Ok((!text.is_empty()).then_some(text))
}

fn tool_call(id: &Value, name: &Value, args: &Value) -> Result<Value> {
    let id = id.as_str().filter(|s| !s.is_empty()).context("missing tool call ID")?;
    let name = name.as_str().filter(|s| !s.is_empty()).context("missing tool name")?;
    let args = decode_json(args);
    ensure!(args.is_object(), "missing or invalid tool arguments");
    Ok(json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}))
}

fn tool_result(id: &Value, content: &str) -> Result<Value> {
    Ok(json!({"role":"tool","tool_call_id":id.as_str().filter(|s| !s.is_empty()).context("missing tool result ID")?,"content":content}))
}

fn opening(input: &Value) -> Result<Option<Vec<Value>>> {
    let mut msgs = Vec::new();
    for field in ["previous_response_id", "conversation", "prompt"] {
        ensure!(
            input[field].is_null() || input.get("input").is_none(),
            "opening uses server-managed {field}; export the full conversation"
        );
    }
    if let Some(sys) = input.get("system").or(input.get("instructions")).filter(|v| !v.is_null()) {
        msgs.push(json!({"role":"system","content":text_or_blocks(sys)?}));
    }
    if let Some(prompt) = input["input"].as_str() {
        msgs.push(json!({"role":"user","content":prompt}));
        return Ok(Some(msgs));
    }
    let Some(arr) = input.as_array().or(input["messages"].as_array()).or(input["input"].as_array()) else {
        return Ok(None);
    };
    for m in arr {
        match m["type"].as_str() {
            Some("function_call") => {
                let call = tool_call(&m["call_id"], &m["name"], &m["arguments"])?;
                if let Some(last) = msgs.last_mut().and_then(|last| last.get_mut("tool_calls")).and_then(Value::as_array_mut) {
                    last.push(call);
                } else {
                    msgs.push(json!({"role":"assistant","content":null,"tool_calls":[call]}));
                }
                continue;
            }
            Some("function_call_output") => {
                msgs.push(tool_result(&m["call_id"], &text_or_blocks(&m["output"])?)?);
                continue;
            }
            None | Some("message") => {}
            Some(kind) => bail!("unsupported opening conversation item: {kind}"),
        }
        let role = m["role"].as_str().context("opening message has no role")?;
        ensure!(matches!(role, "user" | "system" | "developer" | "assistant" | "tool"), "unsupported opening role: {role}");
        let Some(parts) = m["parts"].as_array().or(m["content"].as_array()) else {
            ensure!(
                m["content"].is_string() || (role == "assistant" && m["tool_calls"].is_array()),
                "opening message has no readable content"
            );
            let mut msg = m.clone();
            if let Some(object) = msg.as_object_mut() {
                for field in ["type", "id", "status"] {
                    object.remove(field);
                }
            }
            msgs.push(msg);
            continue;
        };
        let mut calls = Vec::new();
        let mut text = Vec::new();
        for part in parts {
            match part["type"].as_str() {
                Some("text" | "input_text" | "output_text") => text.push(block_text(part)?),
                Some("tool_use" | "tool_call") if role == "assistant" => {
                    calls.push(tool_call(&part["id"], &part["name"], part.get("input").unwrap_or(&part["arguments"]))?);
                }
                Some("tool_result" | "tool_call_response") if role == "user" || role == "tool" => {
                    ensure!(text.is_empty(), "tool results follow user text in opening conversation");
                    let result = if let Some(v) = part.get("response") {
                        v.as_str().map_or_else(|| v.to_string(), str::to_owned)
                    } else {
                        text_or_blocks(&part["content"])?
                    };
                    let content = if part["is_error"] == true { json!({"error": result}).to_string() } else { result };
                    msgs.push(tool_result(part.get("tool_use_id").unwrap_or(&part["id"]), &content)?);
                }
                _ => bail!("unsupported content block in {role} opening message"),
            }
        }
        if !text.is_empty() || !calls.is_empty() {
            let mut msg = json!({"role":role,"content":text.join("\n")});
            if !calls.is_empty() {
                msg["tool_calls"] = Value::Array(calls);
            } else if let Some(existing) = m.get("tool_calls") {
                msg["tool_calls"] = existing.clone();
            }
            if let Some(id) = m.get("tool_call_id") {
                msg["tool_call_id"] = id.clone();
            }
            msgs.push(msg);
        }
    }
    Ok(msgs.iter().any(|m| m["role"] == "user").then_some(msgs))
}

fn final_answer(output: &Value) -> Option<String> {
    if let Some(s) = output.as_str() {
        return Some(s.into());
    }
    if let Some(m) = output.pointer("/choices/0/message") {
        return text_content(m);
    }
    if let Some(arr) = output.as_array().or(output["output"].as_array()) {
        return arr.iter().rev().filter(|m| m["role"] == "assistant").find_map(text_content);
    }
    text_content(output)
}

fn opening_instructions(root: Option<&Span>, first_model: Option<&Span>) -> Result<Vec<Value>> {
    let instruction_row = |s: &str| vec![json!({"role":"system","content":s})];
    if let Some(span) = first_model {
        for input in [&span.raw_request, &span.input] {
            if let Some(messages) = opening(input)? {
                let prefix: Vec<_> =
                    messages.into_iter().take_while(|m| matches!(m["role"].as_str(), Some("system" | "developer"))).collect();
                if !prefix.is_empty() {
                    return Ok(prefix);
                }
            }
            if span.raw_request == span.input {
                break;
            }
        }
        if let Some(s) = &span.system_instructions {
            return Ok(instruction_row(s));
        }
    }
    Ok(root.and_then(|s| s.system_instructions.as_deref()).map_or_default(instruction_row))
}

fn build_seed(id: &str, mut spans: Vec<Span>) -> Result<TraceSeedSpec> {
    ensure!(!spans.is_empty(), "trace has no supported spans");
    spans.sort_by_key(|s| s.start);
    let mut ids = HashSet::new();
    ensure!(spans.iter().all(|s| ids.insert(&s.id)), "duplicate span ID in trace; check export batches");
    let mut envelopes = spans.iter().filter(|s| s.operation == "invoke_agent");
    let root = envelopes.next();
    ensure!(envelopes.next().is_none(), "multiple agent invocations in one trace; export one invocation at a time");
    let models: Vec<_> = spans.iter().filter(|s| !matches!(s.operation.as_str(), "invoke_agent" | "execute_tool")).collect();
    let opening_messages = seed_opening_messages(root, &models)?;
    ensure_stable_user_history(&models)?;
    let final_output = recorded_final_output(root, &models);
    let mut truncated = final_output.trim().is_empty();
    let mut recorded_tool_calls = vec![];
    let mut recorded_model_calls = vec![];
    let explicit_ids: HashSet<_> = spans.iter().filter_map(|s| s.call_id.as_deref()).collect();
    let unnamed_call_id_tools: HashSet<_> = spans.iter().filter(|s| s.call_id.is_none()).filter_map(|s| s.tool.as_deref()).collect();
    let exchanges = |messages: &[Value]| crate::wire::extract_tool_exchanges(&json!({"messages": messages}));
    let historical: HashSet<_> = exchanges(&opening_messages).into_iter().map(|ex| ex.call_id).collect();
    let mut seen_calls = HashSet::<String>::new();
    for s in &spans {
        let cut = s.truncated
            || content_cut(&s.input)
            || s.output.as_ref().is_some_and(content_cut)
            || content_cut(&s.raw_request)
            || content_cut(&s.raw_response);
        truncated |= cut;
        match s.operation.as_str() {
            "invoke_agent" => {}
            "execute_tool" => {
                let call = execute_tool_seed(s, cut, &mut seen_calls, recorded_tool_calls.len())?;
                truncated |= call.is_none();
                recorded_tool_calls.extend(call);
            }
            _ => {
                if let Some(messages) = opening(&s.input)? {
                    for ex in exchanges(&messages) {
                        if unnamed_call_id_tools.contains(ex.tool_name.as_str())
                            || historical.contains(&ex.call_id)
                            || explicit_ids.contains(ex.call_id.as_str())
                            || !seen_calls.insert(ex.call_id.clone())
                        {
                            continue;
                        }
                        let input = ex.arguments.as_object().cloned();
                        if input.is_none() {
                            truncated = true;
                            continue;
                        }
                        recorded_tool_calls.push(RecordedToolCallSeed {
                            call_index: recorded_tool_calls.len(),
                            tool_name: ex.tool_name,
                            input,
                            truncated: content_cut(&ex.result) || content_cut(&ex.arguments),
                            output: Some(ex.result),
                            is_error: ex.is_error,
                            source_tool_execution_id: Some(ex.call_id),
                            ..Default::default()
                        });
                    }
                }
                let protocol = wire_protocol(&s.raw_request, &s.raw_response);
                recorded_model_calls.push(RecordedModelCall {
                    protocol: protocol.unwrap_or("unknown").into(),
                    request: protocol.map_or(Value::Null, |_| s.raw_request.clone()),
                    response: protocol.map_or(Value::Null, |_| s.raw_response.clone()),
                    truncated: cut,
                });
            }
        }
    }
    let recorded_at = spans.iter().filter_map(|s| s.start).min().map(|nanos| DateTime::<Utc>::from_timestamp_nanos(nanos).to_rfc3339());
    let outcome = RecordedOutcomeSeed {
        final_output,
        tool_names: recorded_tool_calls.iter().map(|c| c.tool_name.clone()).collect(),
        ..Default::default()
    };
    Ok(TraceSeedSpec {
        id: format!("simseed_{}", &hex::encode(Sha256::digest(id.as_bytes()))[..24]),
        source_conversation_id: Some(id.into()),
        truncated,
        recorded_at,
        opening_messages,
        recorded_model_calls,
        recorded_tool_calls,
        recorded_outcome: outcome,
        ..Default::default()
    })
}

fn seed_opening_messages(root: Option<&Span>, models: &[&Span]) -> Result<Vec<Value>> {
    let root_opening = root.map(|s| opening(&s.input)).transpose()?.flatten();
    let mut messages = match root_opening {
        Some(messages) => Some(messages),
        None => models.first().map(|s| opening(&s.input)).transpose()?.flatten(),
    }
    .context("no usable opening conversation on root or first model span; enable message content capture")?;
    if !messages.iter().any(|m| matches!(m["role"].as_str(), Some("system" | "developer"))) {
        messages.splice(0..0, opening_instructions(root, models.first().copied())?);
    }
    Ok(messages)
}

fn ensure_stable_user_history(models: &[&Span]) -> Result<()> {
    let mut initial_users = None;
    for model in models {
        if let Some(messages) = opening(&model.input)? {
            let users: Vec<_> = messages.into_iter().filter(|m| m["role"] == "user").collect();
            if !users.is_empty() {
                ensure!(
                    initial_users.get_or_insert_with(|| users.clone()) == &users,
                    "user history changes between model calls; export one user turn per trace"
                );
            }
        }
    }
    Ok(())
}

fn recorded_final_output(root: Option<&Span>, models: &[&Span]) -> String {
    root.and_then(|s| s.output.as_ref())
        .and_then(final_answer)
        .or_else(|| models.last()?.output.as_ref().and_then(final_answer))
        .unwrap_or_default()
}

fn execute_tool_seed(s: &Span, cut: bool, seen_calls: &mut HashSet<String>, call_index: usize) -> Result<Option<RecordedToolCallSeed>> {
    let name = s.tool.as_deref().context("tool span is missing its name")?;
    let call_id = s.call_id.as_deref().unwrap_or(&s.id);
    ensure!(seen_calls.insert(call_id.to_owned()), "duplicate execution for tool call {call_id}");
    if s.output.is_none() || !s.input.is_object() {
        return Ok(None);
    }
    Ok(Some(RecordedToolCallSeed {
        call_index,
        tool_name: name.into(),
        input: s.input.as_object().cloned(),
        output: s.output.clone(),
        is_error: s.failed,
        truncated: cut,
        source_tool_execution_id: Some(call_id.into()),
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn import(doc: &str) -> Result<TraceSeedSpec> {
        let mut traces = Traces::new();
        collect(&serde_json::from_str(doc)?, &mut traces)?;
        let (id, spans) = traces.into_iter().next().context("no spans")?;
        build_seed(&id, spans)
    }

    #[test]
    fn otlp_orders_spans_and_flags_elided_results_without_leaking_the_recorded_answer() {
        let seed = import(include_str!("../../rsim-cli/tests/fixtures/import-otlp.json")).unwrap();
        assert_eq!(seed.opening_messages, vec![json!({"role":"user","content":"Check item 7"})]);
        assert_eq!(seed.recorded_outcome.final_output, "Found item 7");
        assert!(seed.truncated);
        let tool = &seed.recorded_tool_calls[0];
        assert!(tool.truncated);
        assert_eq!(tool.source_tool_execution_id.as_deref(), Some("c_7"));
        assert_eq!(tool.input.as_ref().unwrap()["item"], 7);
        assert_eq!(seed.recorded_model_calls.len(), 2);
        assert!(seed.recorded_model_calls[0].request.is_null());
        assert!(!seed.recorded_model_calls[0].truncated);
        assert!(seed.recorded_model_calls[1].truncated);
    }

    #[test]
    fn native_openings_normalize_to_chat_without_modifying_step_bodies() {
        let expected = json!([
            {"role":"system","content":"Use the lookup tool."},
            {"role":"user","content":"Check item"},
            {"role":"assistant","content":"","tool_calls":[{"type":"function","id":"c","function":{"name":"lookup","arguments":"{\"id\":7}"}}]},
            {"role":"tool","tool_call_id":"c","content":"Found"}
        ]);
        let cases = [
            (
                json!({"model":"native","system":[{"type":"text","text":"Use the lookup tool."}],
                "messages":[{"role":"user","content":[{"type":"text","text":"Check item"}]},
                    {"role":"assistant","content":[{"type":"tool_use","id":"c","name":"lookup","input":{"id":7}}]},
                    {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[{"type":"text","text":"Found"}]}]}]}),
                json!({"type":"message","role":"assistant","content":[{"type":"text","text":"OK"}]}),
            ),
            (
                json!({"model":"native","instructions":"Use the lookup tool.","input":[
                {"type":"message","role":"user","content":[{"type":"input_text","text":"Check item"}]},
                {"type":"function_call","call_id":"c","name":"lookup","arguments":"{\"id\":7}"},
                {"type":"function_call_output","call_id":"c","output":"Found"}]}),
                json!({"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}]}),
            ),
        ];
        for (req, resp) in cases {
            let seed = import(&json!({"root":{"entry":{"type":"model","id":"span","input":req,"output":resp}}}).to_string()).unwrap();
            let mut got = Value::Array(seed.opening_messages);
            if got[2]["content"].is_null() {
                got[2]["content"] = json!("");
            }
            assert_eq!(got, expected);
            assert_eq!(seed.recorded_model_calls[0].request, req);
            assert_eq!(seed.recorded_model_calls[0].response, resp);
            assert!(seed.recorded_tool_calls.is_empty(), "historical exchanges in the opening must not be replayed again");
        }
    }

    #[test]
    fn imports_exported_system_instructions_without_overwriting_messages_or_wire_bodies() {
        let expected = json!({"role":"system","content":"Be accurate.\nUse tools."});
        let mut tree: Value = serde_json::from_str(include_str!("../../rsim-cli/tests/fixtures/import-runtype.json")).unwrap();
        let model = &mut tree["data"]["root"]["children"][0]["entry"];
        let wire = model["input"].clone();
        model["metadata"] = json!({"systemInstructions":"Be accurate.\nUse tools."});
        let seed = import(&tree.to_string()).unwrap();
        assert_eq!(seed.opening_messages[0], expected);
        assert_eq!(seed.recorded_model_calls[0].request, wire);
        let root_messages = tree["data"]["root"]["entry"]["input"].as_array_mut().unwrap();
        root_messages.insert(0, expected.clone());
        assert_eq!(import(&tree.to_string()).unwrap().opening_messages, seed.opening_messages);

        let mut otlp: Value = serde_json::from_str(include_str!("../../rsim-cli/tests/fixtures/import-otlp.json")).unwrap();
        let spans = otlp["resourceSpans"][0]["scopeSpans"][0]["spans"].as_array_mut().unwrap();
        let attrs = spans[1]["attributes"].as_array_mut().unwrap();
        attrs.push(json!({"key":"gen_ai.system_instructions","value":{"stringValue":
            json!([{"type":"text","content":"Be accurate."},{"type":"text","content":"Use tools."}]).to_string()}}));
        assert_eq!(import(&otlp.to_string()).unwrap().opening_messages[0], expected);
    }

    #[test]
    fn root_user_opening_inherits_only_the_first_model_instruction_prefix() {
        let user = json!({"role":"user","content":"Say hello"});
        let sys = json!({"role":"system","content":"First instruction"});
        let dev = json!({"role":"developer","content":"Second instruction"});
        let request_bodies = [
            (json!({"model":"native","system":"First instruction","messages":[user]}), vec![sys.clone(), user.clone()]),
            (json!({"model":"native","instructions":"First instruction","input":"Say hello"}), vec![sys.clone(), user.clone()]),
            (json!({"model":"native","messages":[sys,dev,user]}), vec![sys.clone(), dev, user]),
        ];
        for (request, expected) in request_bodies {
            let mut tree: Value = serde_json::from_str(include_str!("../../rsim-cli/tests/fixtures/import-runtype.json")).unwrap();
            tree["data"]["root"]["entry"]["metadata"] = json!({"systemInstructions":"Root summary"});
            let model = &mut tree["data"]["root"]["children"][0]["entry"];
            model["input"] = request;
            model["metadata"] = json!({"systemInstructions":"First instruction"});
            let seed = import(&tree.to_string()).unwrap();
            assert_eq!(seed.opening_messages, expected);
        }
    }

    #[test]
    fn explicit_null_tool_output_is_preserved_but_omitted_output_is_incomplete() {
        let mut tree: Value = serde_json::from_str(include_str!("../../rsim-cli/tests/fixtures/import-runtype.json")).unwrap();
        tree["data"]["root"]["children"].as_array_mut().unwrap().push(json!({"entry":{
            "type":"tool","id":"read","toolName":"lookup","input":{"id":7},"output":null
        }}));
        let seed = import(&tree.to_string()).unwrap();
        assert!(!seed.truncated);
        assert_eq!(seed.recorded_tool_calls[0].output, Some(Value::Null));
        assert_eq!(serde_json::to_value(&seed).unwrap()["recordedToolCalls"][0].get("output"), Some(&Value::Null));
        tree["data"]["root"]["children"][1]["entry"].as_object_mut().unwrap().remove("output");
        let partial = import(&tree.to_string()).unwrap();
        assert!(partial.truncated && partial.recorded_tool_calls.is_empty());
    }

    #[test]
    fn refuses_unrepresentable_provider_openings_instead_of_altering_context() {
        for input in [
            json!({"previous_response_id":"resp_parent","input":"Continue"}),
            json!({"input":[{"type":"item_reference","id":"msg_stored"},{"role":"user","content":"Continue"}]}),
            json!({"messages":[{"role":"user","content":[{"type":"text","text":"Describe this"},{"type":"image","source":{}}]}]}),
        ] {
            assert!(opening(&input).is_err());
        }
    }

    #[test]
    fn runtype_tree_with_raw_bodies_preserves_exact_model_input_and_output() {
        let seed = import(include_str!("../../rsim-cli/tests/fixtures/import-runtype.json")).unwrap();
        assert!(!seed.truncated);
        assert_eq!(seed.recorded_outcome.final_output, "hello");
        let model = &seed.recorded_model_calls[0];
        assert_eq!(model.protocol, "openai_chat");
        assert_eq!(model.request["temperature"], 0.25);
        assert_eq!(model.response["choices"][0]["message"]["content"], "hello");
        let mut tree: Value = serde_json::from_str(include_str!("../../rsim-cli/tests/fixtures/import-runtype.json")).unwrap();
        tree["data"]["contentUnavailable"] = json!(true);
        let partial = import(&tree.to_string()).unwrap();
        assert!(partial.truncated && partial.recorded_model_calls[0].truncated);
    }

    #[test]
    fn recovers_chat_only_answer_by_call_id_without_reusing_historical_exchanges() {
        let mut doc: Value = serde_json::from_str(include_str!("../../rsim-cli/tests/fixtures/import-otlp.json")).unwrap();
        let spans = doc["resourceSpans"][0]["scopeSpans"][0]["spans"].as_array_mut().unwrap();
        spans.pop();
        let seed = import(&doc.to_string()).unwrap();
        assert_eq!(seed.recorded_tool_calls.len(), 1);
        assert_eq!(seed.recorded_tool_calls[0].tool_name, "lookup");
        assert_eq!(seed.recorded_tool_calls[0].source_tool_execution_id.as_deref(), Some("c_7"));
        doc["resourceSpans"][0]["scopeSpans"][0]["spans"].as_array_mut().unwrap().pop();
        assert!(import(&doc.to_string()).unwrap().recorded_tool_calls.is_empty());
    }

    #[test]
    fn flags_missing_outcome_and_rejects_cross_turn_comparison() {
        let mut tree: Value = serde_json::from_str(include_str!("../../rsim-cli/tests/fixtures/import-runtype.json")).unwrap();
        tree["data"]["root"]["entry"]["output"] = Value::Null;
        tree["data"]["root"]["children"][0]["entry"]["output"] = Value::Null;
        assert!(import(&tree.to_string()).unwrap().truncated);

        let mut doc: Value = serde_json::from_str(include_str!("../../rsim-cli/tests/fixtures/import-otlp.json")).unwrap();
        let attrs = doc["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["attributes"].as_array_mut().unwrap();
        let input = attrs.iter_mut().find(|a| a["key"] == "gen_ai.input.messages").unwrap();
        let mut history = decode_json(&input["value"]["stringValue"]);
        history.as_array_mut().unwrap().push(json!({"role":"user","parts":[{"type":"text","content":"One more question"}]}));
        input["value"]["stringValue"] = Value::String(history.to_string());
        assert!(import(&doc.to_string()).unwrap_err().to_string().contains("one user turn"));
    }

    #[test]
    fn refuses_no_content_and_ambiguous_invocations() {
        let doc = json!({"root":{"entry":{"id":"r","type":"agent"},"children":[]}});
        assert!(import(&doc.to_string()).unwrap_err().to_string().contains("no usable opening"));
        let mut doc: Value = serde_json::from_str(include_str!("../../rsim-cli/tests/fixtures/import-runtype.json")).unwrap();
        doc["data"]["root"]["children"][0]["entry"]["type"] = json!("agent");
        assert!(import(&doc.to_string()).unwrap_err().to_string().contains("multiple agent"));
    }
}
