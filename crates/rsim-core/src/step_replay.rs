use crate::decision::DecisionEngine;
use crate::evidence::{Contract, Evidence, assess_with_request, check_margin};
use crate::grader::{AssertionOutcome, GradingServices, evaluate_single_validator};
use crate::intercept::{RecordedToolCall, ToolObservation};
use crate::is_default as is_zero_usize;
use crate::json::JsonExt;
use crate::judge::JudgeEngine;
use crate::llm::LlmBackend;
use crate::mutate::WireProtocol;
use crate::spec::{AssertionSpec, LlmSpec, RunSpec, ScenarioSpec, WorldSpec, budget_microusd};
use crate::stats::Observation;
use crate::trace_replay::{RecordedModelCall, TraceSeedSpec};
use crate::world::{WorldInstance, WorldTemplate};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Call {
    name: String,
    arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Action {
    ToolCalls { calls: Vec<Call> },
    Reply { text: String },
}

impl Action {
    fn same_tool_names(&self, other: &Action) -> Option<bool> {
        match (self, other) {
            (Self::ToolCalls { calls: a }, Self::ToolCalls { calls: b }) => {
                Some(a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.name == y.name))
            }
            (Self::ToolCalls { .. }, Self::Reply { .. }) => Some(false),
            _ => None,
        }
    }
}

/// Options for repeated exact-action comparisons with the recorded prefix.
#[derive(Debug, Clone)]
pub struct StepReplayOptions {
    pub samples: usize,
    pub baseline_model: Option<String>,
    pub include_logprobs: bool,
    /// Optional non-inferiority loss margin (e.g. `0.05`) evaluated via `evidence::assess` clustered by seed/conversation.
    pub margin: Option<f64>,
    /// Optional composable validator evaluated on every replayed step (supports presets, `decision`, `all`/`any`/`not`, `sh`, `exec`, `llm_rubric`).
    pub validator: Option<AssertionSpec>,
}

impl Default for StepReplayOptions {
    fn default() -> Self {
        Self { samples: 1, baseline_model: None, include_logprobs: false, margin: None, validator: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepStability {
    pub samples: usize,
    pub distinct_actions: usize,
    pub modal_action_share: f64,
    pub flipped: bool,
    pub recorded_match_rate: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_recorded_match_rate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepLogprobs {
    pub tokens: usize,
    pub mean_token_prob: f64,
    pub min_token_prob: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_token_margin: Option<f64>,
}

#[derive(Serialize)]
pub struct Step {
    pub seed_id: String,
    pub call_index: usize,
    #[serde(flatten)]
    result: StepResult,
}

impl Step {
    #[must_use]
    pub fn request_error_reason(&self) -> Option<&str> {
        match &self.result {
            StepResult::RequestFailed { reason, .. } => Some(reason.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn invalid_response_reason(&self) -> Option<&str> {
        match &self.result {
            StepResult::InvalidCandidate { reason, .. } | StepResult::InvalidBaseline { reason, .. } => Some(reason.as_str()),
            _ => None,
        }
    }
}

debug_fields!(Step, call_index);

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum StepResult {
    Skipped {
        reason: String,
    },
    InvalidCandidate {
        reason: String,
        recorded: Action,
    },
    InvalidBaseline {
        reason: String,
        recorded: Action,
    },
    RequestFailed {
        role: String,
        reason: String,
        recorded: Action,
    },
    Compared {
        recorded: Action,
        candidate: Action,
        action_matched: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_names_matched: Option<bool>,
        reply_text_matched: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stability: Option<StepStability>,
        #[serde(skip_serializing_if = "Option::is_none")]
        logprobs: Option<StepLogprobs>,
        #[serde(skip_serializing_if = "Option::is_none")]
        validator_outcome: Option<Box<AssertionOutcome>>,
    },
}

#[derive(Default, Serialize)]
pub struct Report {
    pub scope: crate::scope::Scope,
    pub sources: Vec<crate::scope::Source>,
    pub model: String,
    pub simulated: bool,
    pub samples_per_call: usize,
    pub calls_discovered: usize,
    pub calls_compared: usize,
    pub actions_matched: usize,
    pub tool_steps_compared: usize,
    pub tool_calls_matched: usize,
    pub tool_names_matched: usize,
    pub reply_pairs: usize,
    pub exact_reply_text_matches: usize,
    pub calls_skipped: usize,
    pub invalid_candidate_responses: usize,
    pub invalid_baseline_responses: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub request_errors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unstable_steps: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_flip_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_modal_agreement: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_model: Option<String>,
    pub paired_steps: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_recorded_match_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_recorded_match_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validator_passed: Option<usize>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub validator_errors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
    pub cost_usd: f64,
    pub seeds_without_model_calls: Vec<String>,
    pub steps: Vec<Step>,
}

debug_fields!(Report, simulated, samples_per_call, calls_discovered, calls_compared);

fn parse_call(name: Option<&Value>, args: Option<&Value>) -> Result<Call> {
    let name = name.and_then(Value::as_str).filter(|s| !s.is_empty()).context("missing tool name")?.to_owned();
    let arguments = match args.context("missing tool arguments")? {
        Value::String(text) => serde_json::from_str(text).context("incomplete tool arguments")?,
        value => value.clone(),
    };
    ensure!(arguments.is_object(), "tool arguments must be an object");
    Ok(Call { name, arguments })
}

#[cfg(test)]
fn action(protocol: WireProtocol, body: &Value) -> Result<Action> {
    Ok(action_with_text(protocol, body)?.0)
}

enum ActionParseError {
    Truncated(String),
    Invalid(anyhow::Error),
}

fn action_with_text(protocol: WireProtocol, body: &Value) -> Result<(Action, Option<String>)> {
    parse_action_with_text(protocol, body).map_err(|err| match err {
        ActionParseError::Truncated(reason) => anyhow!("incomplete response: {reason}"),
        ActionParseError::Invalid(err) => err,
    })
}

fn parse_action_with_text(protocol: WireProtocol, body: &Value) -> std::result::Result<(Action, Option<String>), ActionParseError> {
    let mut calls = Vec::new();
    let mut texts = Vec::new();
    match protocol {
        WireProtocol::OpenAiChat => {
            let choices = body["choices"].as_array().context("missing choices").map_err(ActionParseError::Invalid)?;
            if choices.len() != 1 {
                return Err(ActionParseError::Invalid(anyhow!("expected exactly one choice")));
            }
            let choice = &choices[0];
            if let Some(reason @ ("length" | "content_filter")) = choice["finish_reason"].as_str() {
                return Err(ActionParseError::Truncated(format!("finish_reason={reason}")));
            }
            let msg = &choice["message"];
            if msg["role"] != "assistant" {
                return Err(ActionParseError::Invalid(anyhow!("missing assistant response")));
            }
            if let Some(list) = msg["tool_calls"].as_array() {
                for c in list {
                    if c["type"] != "function" {
                        return Err(ActionParseError::Invalid(anyhow!("unsupported tool call type")));
                    }
                    calls.push(
                        parse_call(c.pointer("/function/name"), c.pointer("/function/arguments")).map_err(ActionParseError::Invalid)?,
                    );
                }
            }
            if let Some(f) = msg.get("function_call").filter(|v| !v.is_null()) {
                calls.push(parse_call(f.get("name"), f.get("arguments")).map_err(ActionParseError::Invalid)?);
            }
            if let Some(text) = msg["content"].as_str() {
                texts.push(text);
            }
        }
        WireProtocol::AnthropicMessages => {
            if let Some(reason @ ("max_tokens" | "pause_turn" | "model_context_window_exceeded")) = body["stop_reason"].as_str() {
                return Err(ActionParseError::Truncated(format!("stop_reason={reason}")));
            }
            for block in body["content"].as_array().context("missing message content").map_err(ActionParseError::Invalid)? {
                match block["type"].as_str() {
                    Some("tool_use") => calls.push(parse_call(block.get("name"), block.get("input")).map_err(ActionParseError::Invalid)?),
                    Some("text") => texts.push(block["text"].as_str().context("missing text").map_err(ActionParseError::Invalid)?),
                    Some("thinking" | "redacted_thinking") => {}
                    _ => return Err(ActionParseError::Invalid(anyhow!("unsupported response block"))),
                }
            }
        }
        WireProtocol::OpenAiResponses => {
            if !body["status"].is_null() && body["status"] != "completed" {
                let status = body["status"].as_str().unwrap_or("incomplete");
                return Err(ActionParseError::Truncated(format!("status={status}")));
            }
            for item in body["output"].as_array().context("missing response output").map_err(ActionParseError::Invalid)? {
                match item["type"].as_str() {
                    Some("function_call") => {
                        calls.push(parse_call(item.get("name"), item.get("arguments")).map_err(ActionParseError::Invalid)?)
                    }
                    Some("message") if item["role"] == "assistant" => {
                        for block in item["content"].as_array().context("missing output content").map_err(ActionParseError::Invalid)? {
                            if block["type"] != "output_text" {
                                return Err(ActionParseError::Invalid(anyhow!("unsupported output content")));
                            }
                            texts.push(block["text"].as_str().context("missing output text").map_err(ActionParseError::Invalid)?);
                        }
                    }
                    Some("reasoning") => {}
                    _ => return Err(ActionParseError::Invalid(anyhow!("unsupported response item"))),
                }
            }
        }
    }
    let text = texts.concat();
    if calls.is_empty() {
        if text.is_empty() {
            return Err(ActionParseError::Invalid(anyhow!("no comparable next action")));
        }
        Ok((Action::Reply { text }, None))
    } else {
        let companion = (!text.is_empty()).then_some(text);
        Ok((Action::ToolCalls { calls }, companion))
    }
}

/// The seed was flagged truncated without saying which model call lost content.
pub(crate) fn unknown_truncation(seed: &TraceSeedSpec) -> bool {
    seed.truncated && !seed.recorded_model_calls.iter().any(|c| c.truncated)
}

fn prepare(call: &RecordedModelCall, model: &str, backend: &LlmSpec) -> Result<(WireProtocol, Value, Action, Option<String>)> {
    let (protocol, request) = prepare_request(call, model, backend)?;
    ensure!(call.response.is_object(), "missing recorded response body");
    let (act, companion_text) = action_with_text(protocol, &call.response)?;
    Ok((protocol, request, act, companion_text))
}

/// Checks that a recorded request can be sent again on its own, and returns it with only the
/// model and streaming transport changed.
pub(crate) fn prepare_request(call: &RecordedModelCall, model: &str, backend: &LlmSpec) -> Result<(WireProtocol, Value)> {
    ensure!(!call.truncated, "exporter truncated this model call");
    ensure!(call.request.is_object(), "missing recorded request body");
    let protocol = match call.protocol.as_str() {
        "openai_chat" => WireProtocol::OpenAiChat,
        "openai_responses" => WireProtocol::OpenAiResponses,
        "anthropic_messages" => WireProtocol::AnthropicMessages,
        _ => bail!("unknown wire protocol"),
    };
    ensure!(
        matches!(
            (protocol, backend),
            (_, LlmSpec::Mock { .. })
                | (WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses, LlmSpec::OpenAi { .. })
                | (WireProtocol::AnthropicMessages, LlmSpec::Anthropic { .. })
        ),
        "candidate backend does not natively accept this wire protocol"
    );
    let req = &call.request;
    let context_present = match protocol {
        WireProtocol::OpenAiResponses => req["input"].as_str().is_some() || req["input"].as_array().is_some_and(|items| !items.is_empty()),
        _ => req["messages"].as_array().is_some_and(|messages| !messages.is_empty()),
    };
    ensure!(context_present, "missing recorded conversation context");
    ensure!(
        ["previous_response_id", "conversation", "prompt", "mcp_servers", "container", "web_search_options", "plugins"]
            .iter()
            .all(|key| req[*key].is_null()),
        "server-managed context or tools cannot be replayed independently"
    );
    if matches!(protocol, WireProtocol::OpenAiResponses) {
        ensure!(req["background"] != true, "background responses cannot be compared synchronously");
        ensure!(
            !req["input"].as_array().is_some_and(|items| items.iter().any(|item| item["type"] == "item_reference")),
            "recorded input references server-managed context"
        );
    }
    if let Some(tools) = req.get("tools").filter(|t| !t.is_null()) {
        for tool in tools.as_array().context("invalid recorded tool definitions")? {
            let local = match protocol {
                WireProtocol::AnthropicMessages => {
                    (tool["type"].is_null() || tool["type"] == "custom") && tool["name"].is_string() && tool["input_schema"].is_object()
                }
                WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses => tool["type"] == "function",
            };
            ensure!(local, "cannot independently replay server-managed or unknown tool types");
        }
    }
    let mut request = req.clone();
    request["model"] = Value::String(model.into());
    if request["stream"] == true {
        request["stream"] = Value::Bool(false);
        if let Some(object) = request.as_object_mut() {
            object.remove("stream_options");
        }
    }
    Ok((protocol, request))
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// Extracts geometric-mean token confidence, minimum token probability, and first-token margin when `OpenAI` Chat
/// `choices[0].logprobs.content` is present in a response body.
pub fn extract_logprobs(protocol: WireProtocol, body: &Value) -> Option<StepLogprobs> {
    if !matches!(protocol, WireProtocol::OpenAiChat) {
        return None;
    }
    let content = body.pointer("/choices/0/logprobs/content")?.as_array()?;
    let lps: Vec<f64> = content.iter().filter_map(|item| item.get("logprob").and_then(Value::as_f64)).filter(|v| v.is_finite()).collect();
    if lps.is_empty() {
        return None;
    }
    let tokens = lps.len();
    let mean_lp = crate::stats::mean(&lps);
    let min_lp = lps.iter().copied().fold(f64::INFINITY, f64::min);
    let first_token_margin = content.first().and_then(|first| first.get("top_logprobs").and_then(Value::as_array)).and_then(|tops| {
        let mut vals: Vec<f64> = tops.iter().filter_map(|t| t.get("logprob").and_then(Value::as_f64)).filter(|v| v.is_finite()).collect();
        if vals.len() < 2 {
            return None;
        }
        vals.sort_by(|a, b| b.total_cmp(a));
        Some(round4((vals[0].exp() - vals[1].exp()).clamp(0.0, 1.0)))
    });
    Some(StepLogprobs {
        tokens,
        mean_token_prob: round4(mean_lp.exp().clamp(0.0, 1.0)),
        min_token_prob: round4(min_lp.exp().clamp(0.0, 1.0)),
        first_token_margin,
    })
}

/// Use the first observed action among tied modes; the full sample match rate is a separate measure.
fn modal_decision(draws: &[Action]) -> (Action, usize, f64) {
    let mut buckets: Vec<(&Action, usize)> = Vec::new();
    for d in draws {
        if let Some((_, count)) = buckets.iter_mut().find(|(rep, _)| *rep == d) {
            *count += 1;
        } else {
            buckets.push((d, 1));
        }
    }
    let distinct = buckets.len();
    let (modal, max_count) = buckets.into_iter().rev().max_by_key(|(_, c)| *c).expect("non-empty draws");
    (modal.clone(), distinct, round4(crate::stats::count_ratio(max_count, draws.len())))
}

async fn send_once(llm: &LlmBackend, protocol: WireProtocol, request: &Value, nonce: u64) -> Result<crate::llm::LlmResponse> {
    match protocol {
        WireProtocol::OpenAiChat => llm.chat_completions(request, nonce).await,
        WireProtocol::OpenAiResponses => llm.openai_responses(request, nonce).await,
        WireProtocol::AnthropicMessages => llm.anthropic_messages(request, nonce).await,
    }
}

pub async fn run(spec: &RunSpec, model: &str, seeds: Vec<TraceSeedSpec>) -> Result<Report> {
    run_with_options(spec, model, seeds, &StepReplayOptions::default()).await
}

fn request_messages(protocol: WireProtocol, request: &Value) -> Vec<Value> {
    match protocol {
        WireProtocol::OpenAiChat => request.get("messages").and_then(Value::as_array).cloned().unwrap_or_default(),
        WireProtocol::AnthropicMessages => {
            let mut msgs = Vec::new();
            if let Some(sys) = request.get("system") {
                if let Some(s) = sys.as_str() {
                    msgs.push(json!({"role": "system", "content": s}));
                } else if let Some(arr) = sys.as_array() {
                    let text: String = arr.iter().filter_map(|b| b.text("text")).collect::<Vec<_>>().join("\n");
                    if !text.is_empty() {
                        msgs.push(json!({"role": "system", "content": text}));
                    }
                }
            }
            if let Some(arr) = request.get("messages").and_then(Value::as_array) {
                msgs.extend(arr.iter().cloned());
            }
            msgs
        }
        WireProtocol::OpenAiResponses => match request.get("input") {
            Some(Value::String(s)) => vec![json!({"role": "user", "content": s})],
            Some(Value::Array(arr)) => arr.clone(),
            _ => Vec::new(),
        },
    }
}

fn action_to_eval_inputs(
    protocol: WireProtocol,
    request: &Value,
    act: &Action,
    companion_text: Option<&str>,
) -> (Vec<Value>, Vec<RecordedToolCall>) {
    let mut messages = request_messages(protocol, request);
    let mut tool_calls = Vec::new();
    match act {
        Action::Reply { text } => {
            messages.push(json!({"role": "assistant", "content": text}));
        }
        Action::ToolCalls { calls } => {
            let wire_calls: Vec<Value> = calls
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    json!({
                        "id": format!("step_call_{i}"),
                        "type": "function",
                        "function": {
                            "name": c.name,
                            "arguments": serde_json::to_string(&c.arguments).unwrap_or_else(|_| "{}".to_string()),
                        }
                    })
                })
                .collect();
            // Always append the current assistant message so `valid_json` / `last_reply` never reads an earlier turn.
            messages.push(json!({
                "role": "assistant",
                "content": companion_text.unwrap_or(""),
                "tool_calls": wire_calls,
            }));
            for (i, c) in calls.iter().enumerate() {
                let (tool, args) = (c.name.clone(), c.arguments.clone());
                tool_calls.push(RecordedToolCall { index: i, tool, args, ok: true, ..Default::default() });
            }
        }
    }
    (messages, tool_calls)
}

fn synthetic_step_scenario(seed_id: &str, call_index: usize) -> ScenarioSpec {
    ScenarioSpec {
        frozen_grading: None,
        simulated_user_id: None,
        task_id: None,
        set: None,
        cluster: Some(seed_id.to_string()),
        id: format!("{seed_id}#{call_index}"),
        name: format!("{seed_id} step {call_index}"),
        persona: "step-replay".to_string(),
        goal: String::new(),
        opening_message: String::new(),
        follow_ups: Vec::new(),
        frozen_user: None,
        dynamic_persona: None,
        trace_seed: None,
        max_turns: 1,
        canary: None,
        fault_injections: Vec::new(),
        assertions: Vec::new(),
    }
}

/// Spend against the run cap and the cap of the seed being replayed.
struct Spend {
    run: u64,
    run_cap: u64,
    episode: u64,
    episode_cap: u64,
}

impl Spend {
    fn exhausted(&self) -> bool {
        self.run >= self.run_cap || self.episode >= self.episode_cap
    }

    fn add(&mut self, microusd: u64) {
        self.run = self.run.saturating_add(microusd);
        self.episode = self.episode.saturating_add(microusd);
    }
}

/// One sampled action with the text that accompanied it.
type Draw = (Action, Option<String>);

struct StepValidator<'a> {
    check: &'a AssertionSpec,
    scenario: ScenarioSpec,
    protocol: WireProtocol,
    request: &'a Value,
    world: &'a WorldInstance,
    llm: &'a LlmBackend,
    judge: Option<&'a JudgeEngine>,
    decision: Option<&'a DecisionEngine>,
}

impl StepValidator<'_> {
    /// Returns the outcome and its verdict, which is `None` (and counted in `errors`) when the check could not be scored.
    async fn eval(
        &self,
        act: &Action,
        companion_text: Option<&str>,
        spend: &mut Spend,
        errors: &mut usize,
    ) -> std::result::Result<(AssertionOutcome, Option<bool>), String> {
        if (self.check.uses_llm_judge() || self.check.uses_decision_model()) && spend.exhausted() {
            return Err("budget exhausted before validator call".to_string());
        }
        let (msgs, tcs) = action_to_eval_inputs(self.protocol, self.request, act, companion_text);
        let effective_cap = spend.run_cap.min(spend.run.saturating_add(spend.episode_cap.saturating_sub(spend.episode)));
        let counter = std::sync::atomic::AtomicU64::new(spend.run);
        let services = GradingServices {
            judge: self.judge,
            decision: self.decision,
            llm: Some(self.llm),
            use_judge_cache: true,
            budget: Some((&counter, effective_cap)),
            tools_observable: ToolObservation::complete(),
        };
        let tables = serde_json::Map::new();
        let (out, usage) =
            evaluate_single_validator(self.check, false, &self.scenario, &msgs, &tcs, self.world, &tables, 1, 0.0, &services).await;
        spend.add(crate::spec::budget_microusd(usage.cost_usd));
        let verdict = (out.error.is_none() && !out.not_scored()).then_some(out.passed);
        *errors += usize::from(verdict.is_none());
        Ok((out, verdict))
    }

    /// Scores every draw against its paired baseline draw, or against the recording when no baseline model ran.
    /// Yields `(trial, baseline passed, candidate passed)` for the trials where both sides were scored.
    async fn eval_pairs(
        &self,
        draws: &[Draw],
        baseline_draws: &[Draw],
        recorded: Option<(&Action, Option<&str>)>,
        modal: (&Action, Option<&str>, Option<bool>),
        spend: &mut Spend,
        errors: &mut usize,
    ) -> std::result::Result<Vec<(usize, bool, bool)>, String> {
        let recorded_pass = match recorded {
            Some((act, text)) => self.eval(act, text, spend, errors).await?.1,
            None => None,
        };
        let mut pairs = Vec::new();
        for (trial, (draw, text)) in draws.iter().enumerate() {
            let cand_passed = if *draw == *modal.0 && text.as_deref() == modal.1 {
                modal.2
            } else {
                self.eval(draw, text.as_deref(), spend, errors).await?.1
            };
            let base_passed = match baseline_draws.get(trial) {
                Some((draw, text)) => self.eval(draw, text.as_deref(), spend, errors).await?.1,
                None => recorded_pass,
            };
            if let (Some(bp), Some(cp)) = (base_passed, cand_passed) {
                pairs.push((trial, bp, cp));
            }
        }
        Ok(pairs)
    }
}

fn observation(variant_id: &str, scenario_id: &str, trial: usize, passed: bool) -> Observation {
    Observation {
        variant_id: variant_id.into(),
        scenario_id: scenario_id.into(),
        trial,
        passed,
        score: if passed { 1.0 } else { 0.0 },
        cost_usd: 0.0,
        latency_ms: 0,
    }
}

fn validate_step_options(model: &str, opts: &StepReplayOptions) -> Result<()> {
    ensure!(!model.trim().is_empty(), "candidate model is empty");
    ensure!(opts.samples >= 1, "--samples must be at least 1");
    if let Some(m) = opts.margin {
        check_margin(m).map_err(|e| anyhow!("{e}"))?;
    }
    if let Some(ref bm) = opts.baseline_model {
        ensure!(!bm.trim().is_empty(), "--baseline-model cannot be empty");
        ensure!(opts.samples >= 2, "--baseline-model requires --samples >= 2 to compare both models against the recording");
    }
    Ok(())
}

struct Sampled {
    protocol: WireProtocol,
    request: Value,
    recorded: Action,
    recorded_companion: Option<String>,
    draws: Vec<Draw>,
    baseline_draws: Vec<Draw>,
    first_logprobs: Option<StepLogprobs>,
    baseline_matches: usize,
}

struct StepRun<'a> {
    spec: &'a RunSpec,
    model: &'a str,
    samples: usize,
    opts: &'a StepReplayOptions,
    llm: LlmBackend,
    decision_engine: Option<DecisionEngine>,
    judge_engine: Option<JudgeEngine>,
    empty_world: Option<WorldInstance>,
}

impl<'a> StepRun<'a> {
    fn new(spec: &'a RunSpec, model: &'a str, opts: &'a StepReplayOptions) -> Result<Self> {
        let samples = opts.samples;
        let llm = LlmBackend::with_keys_and_timeout(spec.llm.clone(), HashMap::default(), spec.llm_timeout())
            .with_model_pricing(spec.model_pricing.clone())
            .with_catalog_pricing(spec.catalog_pricing.clone());
        let scratch = std::env::temp_dir();
        let decision_engine = opts.validator.as_ref().map(|_| DecisionEngine::for_spec(&scratch, spec));
        let needs_judge = opts.validator.as_ref().is_some_and(AssertionSpec::uses_llm_judge);
        let judge_engine = needs_judge.then(|| JudgeEngine::for_spec(&scratch, spec, model)).transpose()?;
        let empty_world =
            opts.validator.as_ref().map(|_| WorldTemplate::compile(&WorldSpec::default()).and_then(|tpl| tpl.fork())).transpose()?;
        Ok(Self { spec, model, samples, opts, llm, decision_engine, judge_engine, empty_world })
    }

    async fn replay_call(
        &self,
        acc: &mut StepAccumulator,
        seed: &TraceSeedSpec,
        idx: usize,
        call: &RecordedModelCall,
        cluster_id: &str,
        unknown_truncation: bool,
    ) -> Result<StepResult> {
        match self.sample_draws(acc, seed, idx, call, unknown_truncation).await? {
            Ok(sampled) => Ok(self.compare_draws(acc, seed, idx, cluster_id, sampled).await),
            Err(result) => Ok(result),
        }
    }

    async fn sample_draws(
        &self,
        acc: &mut StepAccumulator,
        seed: &TraceSeedSpec,
        idx: usize,
        call: &RecordedModelCall,
        unknown_truncation: bool,
    ) -> Result<std::result::Result<Sampled, StepResult>> {
        let prepared = if unknown_truncation {
            Err(anyhow!("exporter truncated this seed without identifying an affected model call"))
        } else if acc.spend.exhausted() {
            Err(anyhow!("budget exhausted"))
        } else {
            prepare(call, self.model, &self.spec.llm)
        };
        let (protocol, mut request, recorded, recorded_companion) = match prepared {
            Err(e) => {
                acc.report.calls_skipped += 1;
                return Ok(Err(StepResult::Skipped { reason: e.to_string() }));
            }
            Ok(value) => value,
        };
        if self.samples > 1
            && let Some(obj) = request.as_object_mut()
        {
            obj.remove("seed");
        }
        if self.opts.include_logprobs && matches!(protocol, WireProtocol::OpenAiChat) {
            request["logprobs"] = Value::Bool(true);
            if request["top_logprobs"].is_null() {
                request["top_logprobs"] = Value::from(5);
            }
        }
        let mut draws: Vec<Draw> = Vec::new();
        let mut baseline_draws: Vec<Draw> = Vec::new();
        let mut first_logprobs = None;
        let mut baseline_matches = 0;
        for (arm_index, name) in std::iter::once(self.model).chain(self.opts.baseline_model.as_deref()).enumerate() {
            let baseline = arm_index == 1;
            let role = if baseline { "baseline" } else { "candidate" };
            request["model"] = Value::String(name.to_owned());
            for draw_index in 0..self.samples {
                if acc.spend.exhausted() {
                    acc.report.calls_skipped += 1;
                    return Ok(Err(StepResult::Skipped {
                        reason: format!("budget exhausted after {draw_index} of {} {role} draws", self.samples),
                    }));
                }
                let nonce = ((crate::count_u64(acc.report.calls_discovered) - 1) << 32)
                    ^ (crate::count_u64(draw_index) << 1)
                    ^ crate::count_u64(arm_index);
                let response = match send_once(&self.llm, protocol, &request, nonce).await {
                    Ok(response) if response.rate_limited => {
                        acc.report.request_errors += 1;
                        return Ok(Err(StepResult::RequestFailed {
                            role: role.to_string(),
                            reason: format!("{role} rate limited: seed {}, call {}", seed.id, idx),
                            recorded,
                        }));
                    }
                    Ok(response) => response,
                    Err(err) => {
                        acc.report.request_errors += 1;
                        return Ok(Err(StepResult::RequestFailed {
                            role: role.to_string(),
                            reason: format!("{role} request failed: seed {}, call {}: {err:#}", seed.id, idx),
                            recorded,
                        }));
                    }
                };
                acc.spend.add(response.usage.cost_microdollars);
                let (act, companion) = match parse_action_with_text(protocol, &response.body) {
                    Ok(pair) => pair,
                    Err(ActionParseError::Truncated(reason)) => {
                        acc.report.calls_skipped += 1;
                        return Ok(Err(StepResult::Skipped { reason: format!("{role} reply truncated ({reason})") }));
                    }
                    Err(ActionParseError::Invalid(e)) if baseline => {
                        acc.report.invalid_baseline_responses += 1;
                        return Ok(Err(StepResult::InvalidBaseline { reason: e.to_string(), recorded }));
                    }
                    Err(ActionParseError::Invalid(e)) => {
                        acc.report.invalid_candidate_responses += 1;
                        return Ok(Err(StepResult::InvalidCandidate { reason: e.to_string(), recorded }));
                    }
                };
                if baseline {
                    baseline_matches += usize::from(act == recorded);
                    baseline_draws.push((act, companion));
                } else {
                    if draw_index == 0 {
                        first_logprobs = extract_logprobs(protocol, &response.body);
                    }
                    draws.push((act, companion));
                }
            }
        }
        Ok(Ok(Sampled { protocol, request, recorded, recorded_companion, draws, baseline_draws, first_logprobs, baseline_matches }))
    }

    async fn validate_step(
        &self,
        acc: &mut StepAccumulator,
        seed: &TraceSeedSpec,
        idx: usize,
        sampled: &Sampled,
        candidate: &Action,
        candidate_companion: Option<&str>,
    ) -> std::result::Result<(Option<AssertionOutcome>, bool, Vec<(usize, bool, bool)>), String> {
        let mut pairs = Vec::new();
        let mut validator_outcome: Option<AssertionOutcome> = None;
        let mut modal_validator_passed = false;
        let report = &mut acc.report;
        let spend = &mut acc.spend;
        if let (Some(check), Some(world)) = (&self.opts.validator, &self.empty_world) {
            let validator = StepValidator {
                check,
                scenario: synthetic_step_scenario(&seed.id, idx),
                protocol: sampled.protocol,
                request: &sampled.request,
                world,
                llm: &self.llm,
                judge: self.judge_engine.as_ref(),
                decision: self.decision_engine.as_ref(),
            };
            let errors = &mut report.validator_errors;
            let validated = async {
                let (outcome, verdict) = validator.eval(candidate, candidate_companion, spend, errors).await?;
                if self.opts.margin.is_some() {
                    let recorded = self.opts.baseline_model.is_none().then_some((&sampled.recorded, sampled.recorded_companion.as_deref()));
                    let selected_pair = (candidate, candidate_companion, verdict);
                    pairs = validator.eval_pairs(&sampled.draws, &sampled.baseline_draws, recorded, selected_pair, spend, errors).await?;
                }
                Ok((outcome, verdict))
            };
            match validated.await {
                Ok((outcome, verdict)) => {
                    modal_validator_passed = verdict == Some(true);
                    validator_outcome = Some(outcome);
                }
                Err(reason) => {
                    report.calls_skipped += 1;
                    return Err(reason);
                }
            }
        } else if self.opts.margin.is_some() {
            pairs.extend(sampled.draws.iter().enumerate().map(|(trial, (draw, _))| {
                (trial, sampled.baseline_draws.get(trial).is_none_or(|(b, _)| *b == sampled.recorded), *draw == sampled.recorded)
            }));
        }
        Ok((validator_outcome, modal_validator_passed, pairs))
    }

    async fn compare_draws(
        &self,
        acc: &mut StepAccumulator,
        seed: &TraceSeedSpec,
        idx: usize,
        cluster_id: &str,
        sampled: Sampled,
    ) -> StepResult {
        let draw_actions: Vec<Action> = sampled.draws.iter().map(|(a, _)| a.clone()).collect();
        let (candidate, distinct_actions, modal_action_share) = modal_decision(&draw_actions);
        let candidate_companion = sampled.draws.iter().find(|(a, _)| *a == candidate).and_then(|(_, text)| text.as_deref());
        let step_scenario_id = format!("{}#{idx}", seed.id);

        let validated = self.validate_step(acc, seed, idx, &sampled, &candidate, candidate_companion).await;
        let (validator_outcome, modal_validator_passed, pairs) = match validated {
            Ok(values) => values,
            Err(reason) => return StepResult::Skipped { reason },
        };

        let action_matched = sampled.recorded == candidate;
        let reply_text_matched =
            matches!((&sampled.recorded, &candidate), (Action::Reply { .. }, Action::Reply { .. })).then_some(action_matched);
        let tool_names_matched = sampled.recorded.same_tool_names(&candidate);
        acc.report.calls_compared += 1;
        acc.report.actions_matched += usize::from(action_matched);
        if modal_validator_passed && let Some(ref mut vp) = acc.report.validator_passed {
            *vp += 1;
        }
        if matches!(sampled.recorded, Action::ToolCalls { .. }) {
            acc.report.tool_steps_compared += 1;
            acc.report.tool_calls_matched += usize::from(action_matched);
            acc.report.tool_names_matched += usize::from(tool_names_matched == Some(true));
        }
        if let Some(exact) = reply_text_matched {
            acc.report.reply_pairs += 1;
            acc.report.exact_reply_text_matches += usize::from(exact);
        }
        for (trial, base_passed, cand_passed) in pairs {
            acc.base_obs.push(observation("baseline", &step_scenario_id, trial, base_passed));
            acc.cand_obs.push(observation(self.model, &step_scenario_id, trial, cand_passed));
        }
        acc.step_clusters.insert(step_scenario_id, cluster_id.to_string());

        let stability = (self.samples >= 2).then(|| {
            let flipped = distinct_actions > 1;
            acc.unstable_count += usize::from(flipped);
            acc.modal_share_sum += modal_action_share;
            let matched_draws = sampled.draws.iter().filter(|(d, _)| *d == sampled.recorded).count();
            let baseline_recorded_match_rate = self.opts.baseline_model.as_ref().map(|_| {
                acc.report.paired_steps += 1;
                acc.paired_candidate_matches += matched_draws;
                acc.paired_baseline_matches += sampled.baseline_matches;
                round4(crate::stats::count_ratio(sampled.baseline_matches, self.samples))
            });
            StepStability {
                samples: self.samples,
                distinct_actions,
                modal_action_share,
                flipped,
                recorded_match_rate: round4(crate::stats::count_ratio(matched_draws, self.samples)),
                baseline_recorded_match_rate,
            }
        });
        StepResult::Compared {
            recorded: sampled.recorded,
            candidate,
            action_matched,
            tool_names_matched,
            reply_text_matched,
            stability,
            logprobs: sampled.first_logprobs,
            validator_outcome: validator_outcome.map(Box::new),
        }
    }
}

struct StepAccumulator {
    report: Report,
    spend: Spend,
    unstable_count: usize,
    modal_share_sum: f64,
    paired_candidate_matches: usize,
    paired_baseline_matches: usize,
    base_obs: Vec<Observation>,
    cand_obs: Vec<Observation>,
    step_clusters: HashMap<String, String>,
}

impl StepAccumulator {
    fn new(spec: &RunSpec, llm: &LlmBackend, model: &str, opts: &StepReplayOptions) -> Self {
        let samples = opts.samples;
        Self {
            report: Report {
                scope: crate::scope::Scope::StepAgreement,
                model: model.into(),
                simulated: !llm.is_live(),
                samples_per_call: samples,
                baseline_model: opts.baseline_model.clone(),
                validator_passed: opts.validator.as_ref().map(|_| 0),
                ..Default::default()
            },
            spend: Spend {
                run: 0,
                run_cap: budget_microusd(spec.budget_usd),
                episode: 0,
                episode_cap: budget_microusd(spec.episode_budget_usd),
            },
            unstable_count: 0,
            modal_share_sum: 0.0,
            paired_candidate_matches: 0,
            paired_baseline_matches: 0,
            base_obs: Vec::new(),
            cand_obs: Vec::new(),
            step_clusters: HashMap::new(),
        }
    }

    fn finish(self, opts: &StepReplayOptions) -> Report {
        let StepAccumulator {
            mut report,
            spend,
            unstable_count,
            modal_share_sum,
            paired_candidate_matches,
            paired_baseline_matches,
            base_obs,
            cand_obs,
            step_clusters,
        } = self;
        let samples = report.samples_per_call;
        if samples >= 2 && report.calls_compared > 0 {
            report.unstable_steps = Some(unstable_count);
            report.step_flip_rate = Some(round4(crate::stats::count_ratio(unstable_count, report.calls_compared)));
            report.mean_modal_agreement = Some(round4(crate::stats::mean_from_total(modal_share_sum, report.calls_compared)));
            if report.paired_steps > 0 {
                let paired_draws = report.paired_steps as f64 * samples as f64;
                let match_rate = |matches: usize| round4(matches as f64 / paired_draws);
                report.candidate_recorded_match_rate = Some(match_rate(paired_candidate_matches));
                report.baseline_recorded_match_rate = Some(match_rate(paired_baseline_matches));
            }
        }
        if let Some(margin) = opts.margin
            && report.validator_errors == 0
            && report.request_errors == 0
            && report.invalid_candidate_responses == 0
            && report.invalid_baseline_responses == 0
            && !cand_obs.is_empty()
        {
            let contract = Contract::new(Some(margin), 1);
            let cluster_of = |scenario_id: &str| step_clusters.get(scenario_id).cloned().unwrap_or_else(|| scenario_id.to_string());
            report.evidence = assess_with_request(&base_obs, &cand_obs, contract, cluster_of, true);
            if let Some(evidence) = &mut report.evidence {
                evidence.step_agreement_only();
            }
            if let Some(evidence) = &mut report.evidence
                && (report.calls_skipped > 0 || !report.seeds_without_model_calls.is_empty())
            {
                evidence.release.supported = false;
                evidence.withhold("incomplete replay coverage");
            }
        }
        report.cost_usd = crate::budget::usd_from_micros(spend.run);
        report
    }
}

pub async fn run_with_options(spec: &RunSpec, model: &str, seeds: Vec<TraceSeedSpec>, opts: &StepReplayOptions) -> Result<Report> {
    validate_step_options(model, opts)?;
    let run = StepRun::new(spec, model, opts)?;
    let mut acc = StepAccumulator::new(spec, &run.llm, model, opts);
    for seed in seeds {
        if seed.recorded_model_calls.is_empty() {
            acc.report.seeds_without_model_calls.push(seed.id);
            continue;
        }
        let cluster_id = seed.source_conversation_id.clone().unwrap_or_else(|| seed.id.clone());
        acc.report.sources.push(crate::scope::Source::trace_seed(&seed));
        let unknown_truncation = unknown_truncation(&seed);
        acc.spend.episode = 0;
        for (idx, call) in seed.recorded_model_calls.iter().enumerate() {
            acc.report.calls_discovered += 1;
            let result = run.replay_call(&mut acc, &seed, idx, call, &cluster_id, unknown_truncation).await?;
            acc.report.steps.push(Step { seed_id: seed.id.clone(), call_index: idx, result });
        }
    }
    Ok(acc.finish(opts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::{Outcome, ReleaseStatus};
    use serde_json::json;

    fn fixture() -> Vec<TraceSeedSpec> {
        serde_json::from_str(include_str!("../../../examples/step-replay-seeds.json")).unwrap()
    }

    fn spec() -> RunSpec {
        serde_json::from_value(json!({
            "name": "step replay", "world": {"schema_sql": "not SQL", "seed_sql": "", "tools": []},
            "llm": {"kind": "simulated", "base_latency_ms": 0, "jitter_ms": 0},
            "scenarios": [], "variants": []
        }))
        .unwrap()
    }

    #[test]
    fn only_model_and_stream_transport_change() {
        let mut calls = fixture().pop().unwrap().recorded_model_calls;
        let call = calls.last_mut().unwrap();
        call.request["stream"] = json!(true);
        call.request["stream_options"] = json!({"include_usage": true});
        let (_, request, _, _) = prepare(call, "candidate", &spec().llm).unwrap();
        let mut expected = call.request.clone();
        expected["model"] = json!("candidate");
        expected["stream"] = json!(false);
        expected.as_object_mut().unwrap().remove("stream_options");
        assert_eq!(request, expected);
    }

    #[tokio::test]
    async fn candidate_divergence_never_changes_later_context() {
        let mut seeds = fixture();
        seeds[0].recorded_model_calls[0].request["messages"][1]["content"] = json!("Where is ORD-999?");
        let report = run(&spec(), "simulated", seeds).await.unwrap();
        assert_eq!((report.calls_discovered, report.calls_compared, report.actions_matched), (2, 2, 0));
        assert!(matches!(report.steps[0].result, StepResult::Compared { action_matched: false, .. }));
        assert!(matches!(report.steps[1].result, StepResult::Compared { action_matched: false, reply_text_matched: Some(false), .. }));
    }

    #[tokio::test]
    async fn excludes_partial_or_unsupported_calls_without_billing_them() {
        let mut seeds = fixture();
        let mut call = seeds[0].recorded_model_calls[0].clone();
        seeds[0].recorded_model_calls[0].truncated = true;
        seeds[0].recorded_model_calls[1].request = Value::Null;
        call.request["tools"] = json!([{"type": "mcp", "server_url": "https://example.invalid/"}]);
        seeds[0].recorded_model_calls.push(call);
        seeds.push(serde_json::from_value(json!({"id":"old-seed"})).unwrap());
        let report = run(&spec(), "simulated", seeds).await.unwrap();
        assert_eq!((report.calls_compared, report.calls_skipped), (0, 3));
        assert_eq!(report.seeds_without_model_calls, vec!["old-seed"]);
        assert_eq!(report.cost_usd, 0.);
    }

    #[tokio::test]
    async fn budget_exhaustion_prevents_further_calls() {
        let mut s = spec();
        s.episode_budget_usd = 0.000_001;
        let report = run(&s, "simulated", fixture()).await.unwrap();
        assert_eq!((report.calls_compared, report.calls_skipped), (1, 1));
        s.budget_usd = 0.;
        let report = run(&s, "simulated", fixture()).await.unwrap();
        assert_eq!(report.cost_usd, 0.);
        assert_eq!(report.calls_skipped, 2);
    }

    #[tokio::test]
    async fn incomplete_replay_cannot_approve_the_comparable_subset() {
        let mut seeds: Vec<_> = (0..10)
            .map(|i| {
                let mut seed = fixture().remove(0);
                seed.id = format!("seed-{i}");
                seed.source_conversation_id = None;
                seed
            })
            .collect();
        let opts = StepReplayOptions { margin: Some(0.4), baseline_model: Some("simulated".into()), samples: 2, ..Default::default() };
        let complete = run_with_options(&spec(), "simulated", seeds.clone(), &opts).await.unwrap();
        assert_eq!((complete.scope, complete.sources.len()), (crate::scope::Scope::StepAgreement, 10));
        let agreed = complete.evidence.unwrap();
        assert_eq!(agreed.outcome, Outcome::DecisionMet);
        assert_eq!((agreed.release.approved(), agreed.release.supported, agreed.release.status), (false, false, ReleaseStatus::Abstained));
        assert!(agreed.release.reason.starts_with(crate::scope::STEP_AGREEMENT_RELEASE), "{}", agreed.release.reason);
        seeds.push(serde_json::from_value(json!({"id":"unavailable"})).unwrap());
        let partial = run_with_options(&spec(), "simulated", seeds, &opts).await.unwrap();
        let withheld = partial.evidence.unwrap();
        assert_eq!(withheld.outcome, Outcome::InsufficientEvidence);
        assert!(!withheld.release.approved());
        assert!(!withheld.release.supported);
    }

    #[test]
    fn exact_reply_modes_do_not_group_different_words_together() {
        let yes = Action::Reply { text: "Yes".to_string() };
        let no = Action::Reply { text: "No".to_string() };
        assert_eq!(modal_decision(&[yes.clone(), no.clone()]), (yes.clone(), 2, 0.5));
        assert_eq!(modal_decision(&[yes, no.clone(), no.clone()]), (no, 2, 0.6667));
    }

    #[test]
    fn compares_all_parallel_calls_without_ids_or_json_key_order() {
        let choice = json!({"choices":[{"message":{"role":"assistant","tool_calls":[
            {"id":"a","type":"function","function":{"name":"one","arguments":"{\"x\":1,\"y\":2}"}},
            {"id":"b","type":"function","function":{"name":"two","arguments":"{}"}}
        ]}}]});
        let anthropic = json!({"content":[{"type":"thinking","thinking":"metadata"},
            {"id":"abc","type":"tool_use","name":"one","input":{"y":2,"x":1}},
            {"id":"def","type":"tool_use","name":"two","input":{}}
        ]});
        let mut responses = json!({"output":[{"type":"function_call","name":"one","arguments":"{\"y\":2,\"x\":1}"},
            {"type":"function_call","name":"two","arguments":"{}"}]});
        let reference = action(WireProtocol::OpenAiChat, &choice).unwrap();
        assert_eq!(reference, action(WireProtocol::AnthropicMessages, &anthropic).unwrap());
        assert_eq!(reference, action(WireProtocol::OpenAiResponses, &responses).unwrap());
        responses["output"].as_array_mut().unwrap().reverse();
        assert_ne!(reference, action(WireProtocol::OpenAiResponses, &responses).unwrap());
    }

    #[tokio::test]
    async fn resampling_maps_unstable_turns_and_exact_baseline_agreement() {
        let s: RunSpec = serde_json::from_value(json!({
            "name": "instability",
            "world": {"schema_sql": "", "seed_sql": "", "tools": []},
            "llm": {
                "kind": "mock",
                "base_latency_ms": 0,
                "jitter_ms": 0,
                "rules": [
                    {
                        "model_contains": "flaky-haiku",
                        "unless_tool_called": "lookup_order",
                        "probability": 0.5,
                        "call_tool": "lookup_order",
                        "call_args": {"order_id": "ORD-456"}
                    },
                    {
                        "model_contains": "flaky-haiku",
                        "unless_tool_called": "lookup_order",
                        "call_tool": "lookup_order",
                        "call_args": {"order_id": "WRONG-ID"}
                    },
                    {
                        "model_contains": "steady-sonnet",
                        "unless_tool_called": "lookup_order",
                        "call_tool": "lookup_order",
                        "call_args": {"order_id": "ORD-456"}
                    }
                ]
            },
            "scenarios": [],
            "variants": []
        }))
        .unwrap();

        let opts = StepReplayOptions { samples: 12, baseline_model: Some("steady-sonnet".into()), ..Default::default() };
        let report = run_with_options(&s, "flaky-haiku", fixture(), &opts).await.unwrap();
        assert_eq!(report.samples_per_call, 12);
        assert_eq!(report.tool_steps_compared, 1);
        assert_eq!(report.tool_names_matched, 1);
        assert_eq!(report.reply_pairs, 1);
        assert_eq!(report.unstable_steps, Some(1));
        assert_eq!(report.step_flip_rate, Some(0.5));
        assert_eq!(report.paired_steps, 2);
        assert_eq!(report.baseline_recorded_match_rate, Some(0.5));
        assert!(report.candidate_recorded_match_rate.unwrap() < 0.5);
        assert!(report.mean_modal_agreement.unwrap() < 1.0);
    }

    #[test]
    fn extracts_openai_token_logprobs_and_first_token_margin() {
        let body = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": "OK"},
                "logprobs": {
                    "content": [
                        {
                            "token": "OK",
                            "logprob": -0.105_360_515_657_826_28,
                            "top_logprobs": [
                                {"token": "OK", "logprob": -0.105_360_515_657_826_28},
                                {"token": "NO", "logprob": -2.302_585_092_994_045_5}
                            ]
                        },
                        {
                            "token": "!",
                            "logprob": -0.223_143_551_314_209_7
                        }
                    ]
                }
            }]
        });
        let lp = extract_logprobs(WireProtocol::OpenAiChat, &body).unwrap();
        assert_eq!(lp.tokens, 2);
        // exp((-0.10536 - 0.22314)/2) = exp(-0.16425) = 0.8485; min = exp(-0.22314) = 0.8000; margin = 0.90 - 0.10 = 0.80.
        assert!((lp.mean_token_prob - 0.8485).abs() < 1e-3);
        assert!((lp.min_token_prob - 0.8000).abs() < 1e-3);
        assert_eq!(lp.first_token_margin, Some(0.8));
    }

    #[test]
    fn tool_call_step_appends_current_assistant_message_instead_of_grading_prior_turn() {
        let req = json!({
            "model": "mock",
            "messages": [
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "{\"old\": true}"},
                {"role": "user", "content": "now call tool"}
            ]
        });
        let act = Action::ToolCalls { calls: vec![Call { name: "lookup".into(), arguments: json!({"id": "1"}) }] };
        let (msgs, tcs) = action_to_eval_inputs(WireProtocol::OpenAiChat, &req, &act, None);
        assert_eq!(tcs.len(), 1);
        let last = msgs.last().unwrap();
        assert_eq!(last["role"], "assistant");
        assert_eq!(last["content"], "");
        assert_eq!(last["tool_calls"][0]["function"]["name"], "lookup");
    }
}
