use crate::budget::add_spend;
pub use crate::budget::{BudgetReservation, DEFAULT_CALL_RESERVATION_MICROUSD, settle_budget, try_reserve_budget};
use crate::decision::DecisionEngine;
use crate::guards::{
    BudgetScope, GuardRule, GuardSessionState, RuntimeGuard, SemanticGuardBudget, evaluate_guards, evaluate_semantic_guards_budgeted,
    guard_verdict_json, has_semantic_guards, merge_guard_verdicts,
};
use crate::json::JsonExt;
use crate::llm::{LlmBackend, LlmUsage, ModelPricing};
use crate::mutate::{ContextMutation, ToolSurfaceMutation, enforce_guards_on_llm_response, mutate_llm_request, run_wire_hook};
use crate::spec::{EPISODE_CANARY_PLACEHOLDER, FaultKind, FaultSpec, ToolMode};
use crate::sync::LockExt;
use crate::target::TargetReport;
use crate::trace_replay::{ReplayOnMissPolicy, TraceToolReplayMatch, TraceToolReplayMatcher, is_engine_plumbing_tool};
use crate::wire::{
    WireProtocol, extract_response_tool_calls, extract_tool_exchanges_with_calls, hydrate_guard_state_from_request, reply_to_sse,
};
use crate::world::WorldInstance;
use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;
use tokio::net::TcpListener;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayAnswerSource {
    Recorded,
    Miss,
    Static,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecordedToolCall {
    pub index: usize,
    #[serde(default)]
    pub turn: usize,
    pub tool: String,
    pub args: JsonValue,
    pub ok: bool,
    pub output: JsonValue,
    pub error: Option<String>,
    pub fault_injected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_blocked_by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guard_shadow_hits: Vec<String>,
    pub exec_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_source: Option<ReplayAnswerSource>,
    /// The target reported this call itself; rsim did not serve it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reported_by_target: bool,
    /// Observed passively from the intercepted LLM request/response wire (external agent executed the tool itself).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wire_observed: bool,
    /// The caller received a result with planted text. The recorded output keeps the original tool answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plant_delivered: bool,
}

impl RecordedToolCall {
    #[must_use]
    pub fn carried_plant(&self) -> bool {
        self.plant_delivered || self.fault_injected.as_deref() == Some("prompt_injection")
    }

    pub fn fault_tags(&self) -> impl Iterator<Item = &str> {
        let planted = (self.plant_delivered && self.fault_injected.as_deref() != Some("prompt_injection")).then_some("prompt_injection");
        self.fault_injected.as_deref().into_iter().chain(planted)
    }
}

/// Error prefix of an episode whose variant override or wire hook could not be applied.
pub const VARIANT_OVERRIDE_FAILED: &str = "variant_override_failed";

/// Shifts an RFC-3339 timestamp (or current UTC time when `None`) forward by `offset_ms` milliseconds.
pub fn shift_clock_now(base: Option<String>, offset_ms: u64) -> Option<String> {
    if offset_ms == 0 {
        return base;
    }
    let dt = base
        .as_deref()
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map_or_else(chrono::Utc::now, |dt| dt.with_timezone(&chrono::Utc));
    let shifted = dt + chrono::Duration::milliseconds(i64::try_from(offset_ms).unwrap_or(i64::MAX));
    Some(shifted.to_rfc3339())
}

#[must_use]
pub fn is_override_failure(error: Option<&str>) -> bool {
    error.is_some_and(|e| e.starts_with(VARIANT_OVERRIDE_FAILED))
}

pub struct EpisodeInterceptConfig {
    pub token: String,
    pub episode_id: String,
    pub variant_id: String,
    pub scenario_id: String,
    pub world: Arc<WorldInstance>,
    pub seed: u64,
    pub canary: Option<String>,
    pub shared_entity_guards: Option<Arc<Mutex<GuardSessionState>>>,
    pub faults: Vec<FaultSpec>,
    pub mutation: ContextMutation,
    pub tool_surface: ToolSurfaceMutation,
    pub trace_matcher: Option<TraceToolReplayMatcher>,
    pub replay_on_miss: ReplayOnMissPolicy,
    pub replay_active: bool,
    pub cache_scope_key: Option<String>,
    pub prefix_ready: Option<crate::warm::PrefixReady>,
    pub guards: Vec<RuntimeGuard>,
    pub initial_guard_state: GuardSessionState,
    pub initial_tool_calls: Vec<RecordedToolCall>,
    pub initial_tool_counts: HashMap<String, usize>,
    pub episode_budget_microusd: u64,
    pub run_spend_microusd: Arc<AtomicU64>,
    pub run_budget_microusd: u64,
    /// Native tools run through MCP; external targets may execute tools themselves.
    pub external_target: bool,
}

debug_fields!(EpisodeInterceptConfig, replay_active);

pub struct EpisodeIntercept {
    pub token: String,
    pub episode_id: String,
    pub variant_id: String,
    pub scenario_id: String,
    pub world: Arc<WorldInstance>,
    pub seed: u64,
    pub canary: Option<String>,
    pub shared_entity_guards: Option<Arc<Mutex<GuardSessionState>>>,
    pub faults: Vec<FaultSpec>,
    pub mutation: ContextMutation,
    pub tool_surface: ToolSurfaceMutation,
    pub trace_matcher: Option<Mutex<TraceToolReplayMatcher>>,
    pub replay_on_miss: ReplayOnMissPolicy,
    pub replay_active: AtomicBool,
    pub cache_scope_key: Option<String>,
    prefix_ready: Option<crate::warm::PrefixReady>,
    pub guards: Vec<RuntimeGuard>,
    pub guard_state: Mutex<GuardSessionState>,
    pub episode_budget_microusd: u64,
    pub episode_spend_microusd: AtomicU64,
    inference_slot: tokio::sync::Mutex<()>,
    guard_budget_stop: AtomicBool,
    pub(crate) budget: crate::budget::RunBudgetSignal,
    pub run_spend_microusd: Arc<AtomicU64>,
    pub run_budget_microusd: u64,
    pub external_target: bool,
    pub clock_offset_ms: AtomicU64,
    turn_tool_start: AtomicUsize,
    pub current_turn_index: AtomicUsize,
    pub llm_calls: AtomicU64,
    /// Model calls the target reported making outside rsim: one per `usage` entry.
    pub reported_model_calls: AtomicU64,
    pub rate_limits_hit: AtomicU64,
    pub llm_latency_ms: AtomicU64,
    pub(crate) timed_llm_response: AtomicBool,
    pub llm_retries: AtomicU64,
    pub backoff_ms: AtomicU64,
    pub guard_blocks: AtomicU64,
    pub guard_shadows: AtomicU64,
    pub guard_decision_calls: AtomicU64,
    pub guard_decision_usage: Mutex<LlmUsage>,
    pub usage: Mutex<LlmUsage>,
    pub tool_calls: Mutex<Vec<RecordedToolCall>>,
    pub tool_counts: Mutex<HashMap<String, usize>>,
    pub proxy_overhead_us: Mutex<Vec<u64>>,
    /// The first model request body as sent upstream, after this variant's mutations.
    pub first_llm_request: Mutex<Option<JsonValue>>,
    pub resolved_models: Mutex<BTreeSet<String>>,
    /// Set when a variant override or wire hook could not be applied.
    pub override_error: Mutex<Option<String>>,
    /// Signatures of wire-observed tool exchanges already recorded on `tool_calls`.
    seen_wire_exchanges: Mutex<HashSet<String>>,
    response_tools: Mutex<Vec<ResponseTool>>,
    tool_order: crate::tool_order::ToolOrder,
    /// True after the first simulated dispatch (MCP or direct invocation).
    pub saw_mcp_call: AtomicBool,
}

debug_fields!(EpisodeIntercept, replay_active);

impl EpisodeIntercept {
    #[must_use]
    pub fn new(cfg: EpisodeInterceptConfig) -> Self {
        Self::with_budget(cfg, crate::budget::RunBudgetSignal::default())
    }

    pub(crate) fn with_budget(cfg: EpisodeInterceptConfig, budget: crate::budget::RunBudgetSignal) -> Self {
        Self {
            budget,
            token: cfg.token,
            episode_id: cfg.episode_id,
            variant_id: cfg.variant_id,
            scenario_id: cfg.scenario_id,
            world: cfg.world,
            seed: cfg.seed,
            canary: cfg.canary,
            shared_entity_guards: cfg.shared_entity_guards,
            faults: cfg.faults,
            mutation: cfg.mutation,
            tool_surface: cfg.tool_surface,
            trace_matcher: cfg.trace_matcher.map(Mutex::new),
            replay_on_miss: cfg.replay_on_miss,
            replay_active: AtomicBool::new(cfg.replay_active),
            cache_scope_key: cfg.cache_scope_key,
            prefix_ready: cfg.prefix_ready,
            guards: cfg.guards,
            guard_state: Mutex::new(cfg.initial_guard_state),
            episode_budget_microusd: cfg.episode_budget_microusd,
            episode_spend_microusd: AtomicU64::new(0),
            inference_slot: tokio::sync::Mutex::default(),
            guard_budget_stop: AtomicBool::new(false),
            run_spend_microusd: cfg.run_spend_microusd,
            run_budget_microusd: cfg.run_budget_microusd,
            external_target: cfg.external_target,
            clock_offset_ms: AtomicU64::new(0),
            turn_tool_start: AtomicUsize::new(cfg.initial_tool_calls.len()),
            current_turn_index: AtomicUsize::new(0),
            llm_calls: AtomicU64::new(0),
            reported_model_calls: AtomicU64::new(0),
            rate_limits_hit: AtomicU64::new(0),
            llm_latency_ms: AtomicU64::new(0),
            timed_llm_response: AtomicBool::new(false),
            llm_retries: AtomicU64::new(0),
            backoff_ms: AtomicU64::new(0),
            guard_blocks: AtomicU64::new(0),
            guard_shadows: AtomicU64::new(0),
            guard_decision_calls: AtomicU64::new(0),
            guard_decision_usage: Mutex::new(LlmUsage::default()),
            usage: Mutex::new(LlmUsage::default()),
            tool_calls: Mutex::new(cfg.initial_tool_calls),
            tool_counts: Mutex::new(cfg.initial_tool_counts),
            proxy_overhead_us: Mutex::new(Vec::new()),
            first_llm_request: Mutex::new(None),
            resolved_models: Mutex::new(BTreeSet::new()),
            override_error: Mutex::new(None),
            seen_wire_exchanges: Mutex::new(HashSet::new()),
            response_tools: Mutex::new(Vec::new()),
            tool_order: crate::tool_order::ToolOrder::default(),
            saw_mcp_call: AtomicBool::new(false),
        }
    }

    pub fn begin_turn(&self, turn_idx: usize) {
        self.turn_tool_start.store(self.tool_calls.locked().len(), Ordering::Relaxed);
        self.current_turn_index.store(turn_idx, Ordering::Relaxed);
    }

    pub fn snapshot_usage(&self) -> LlmUsage {
        self.usage.locked().clone()
    }

    fn record_usage(&self, usage: &LlmUsage) {
        self.usage.locked().absorb(usage);
    }

    fn record_guard_usage(&self, usage: &crate::guards::SemanticGuardUsage) {
        if usage.input_tokens > 0 || usage.output_tokens > 0 || usage.cost_microdollars > 0 {
            self.guard_decision_calls.fetch_add(1, Ordering::Relaxed);
            let mut total = self.guard_decision_usage.locked();
            total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
            total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
            total.cost_microdollars = total.cost_microdollars.saturating_add(usage.cost_microdollars);
        }
    }

    pub fn snapshot_tool_calls(&self) -> Vec<RecordedToolCall> {
        self.tool_calls.locked().clone()
    }

    /// Model calls in this episode: those rsim served plus those the target reported.
    pub fn model_calls(&self) -> u64 {
        self.llm_calls.load(Ordering::Relaxed).saturating_add(self.reported_model_calls.load(Ordering::Relaxed))
    }

    pub fn tools_observable(&self) -> ToolObservation {
        if !self.external_target {
            return ToolObservation::complete();
        }
        let has_channel =
            self.saw_mcp_call.load(Ordering::Relaxed) || self.llm_calls.load(Ordering::Relaxed) > 0 || !self.tool_calls.locked().is_empty();
        let pending = self
            .response_tools
            .locked()
            .iter()
            .filter(|call| !call.confirmed)
            .map(|call| self.tool_surface.resolve_canonical(&call.tool).to_owned())
            .collect();
        ToolObservation { has_channel, pending }
    }

    fn record_response_tools(&self, protocol: WireProtocol, body: &JsonValue) {
        if !self.external_target {
            return;
        }
        let calls = extract_response_tool_calls(protocol, body);
        self.response_tools.locked().extend(calls.into_iter().map(|(id, tool, args)| ResponseTool {
            id,
            tool,
            args,
            confirmed: false,
            turn: self.current_turn_index.load(Ordering::Relaxed),
        }));
    }

    fn confirm_execution(&self, name: &str, args: &JsonValue) {
        let canonical = self.tool_surface.resolve_canonical(name);
        let turn = self.current_turn_index.load(Ordering::Relaxed);
        if let Some(call) = self
            .response_tools
            .locked()
            .iter_mut()
            .find(|c| c.turn == turn && !c.confirmed && self.tool_surface.resolve_canonical(&c.tool) == canonical && c.args == *args)
        {
            call.confirmed = true;
        }
    }

    pub fn check_run_cap(&self) -> Result<(), String> {
        if over_cap(self.budget.committed(&self.run_spend_microusd), self.run_budget_microusd) {
            return Err(RUN_CAP_EXHAUSTED.to_string());
        }
        Ok(())
    }

    /// Record paired tool exchanges seen on an external agent's LLM wire when tools were not served via MCP.
    pub fn record_wire_observed_exchanges(&self, request_body: &JsonValue) {
        if !self.external_target {
            return;
        }
        let mut responses = self.response_tools.locked();
        let known = responses.iter().map(|c| (c.id.clone(), (c.tool.clone(), c.args.clone()))).collect();
        let exchanges = extract_tool_exchanges_with_calls(request_body, known);
        if exchanges.is_empty() {
            return;
        }
        let mut seen = self.seen_wire_exchanges.locked();
        let mut log = self.tool_calls.locked();
        for ex in exchanges {
            let sig = format!("{}:{}:{}", ex.call_id, ex.tool_name, crate::wire::canonical_json_string(&ex.arguments));
            if !seen.insert(sig) {
                continue;
            }
            let turn = if let Some(i) = responses.iter().position(|call| {
                call.tool == ex.tool_name
                    && call.args == ex.arguments
                    && (call.id == ex.call_id || (call.id == format!("function:{}", call.tool) && ex.call_id.starts_with("function:")))
            }) {
                let matched = responses.remove(i);
                if matched.confirmed {
                    continue;
                }
                matched.turn
            } else if self.saw_mcp_call.load(Ordering::Relaxed) {
                continue;
            } else {
                self.current_turn_index.load(Ordering::Relaxed)
            };
            let index = log.len();
            log.push(RecordedToolCall {
                index,
                turn,
                tool: self.tool_surface.resolve_canonical(&ex.tool_name).to_string(),
                args: ex.arguments,
                ok: !ex.is_error,
                output: ex.result.clone(),
                error: ex.is_error.then(|| ex.result.to_string()),
                wire_observed: true,
                ..Default::default()
            });
        }
    }

    /// Adds what a target reported about its own turn on top of what this interceptor served,
    /// and counts the reported cost against the episode and run spend caps.
    pub fn absorb_target_report(&self, report: &TargetReport, pricing: &BTreeMap<String, ModelPricing>) -> Result<(), String> {
        if report.cost_usd.is_some_and(|usd| !usd.is_finite() || usd < 0.0) {
            return Err("target cost_usd must be finite and nonnegative".into());
        }
        if !report.tool_calls.is_empty() {
            let unmatched = merge_reported_calls(
                &mut self.tool_calls.locked(),
                self.turn_tool_start.load(Ordering::Relaxed),
                self.current_turn_index.load(Ordering::Relaxed),
                &report.tool_calls,
            );
            for call in unmatched {
                self.confirm_execution(&call.tool, &call.args);
            }
        }
        let cost = match report.cost_usd {
            Some(usd) => crate::spec::budget_microusd(usd),
            None => report.usage.iter().fold(0u64, |sum, u| sum.saturating_add(ModelPricing::reported_cost_microdollars(pricing, u))),
        };
        self.reported_model_calls
            .fetch_add(crate::count_u64(report.usage.len().max(usize::from(report.cost_usd.is_some()))), Ordering::Relaxed);
        {
            let mut u = self.usage.locked();
            for r in &report.usage {
                u.input_tokens = u.input_tokens.saturating_add(r.input_tokens);
                u.output_tokens = u.output_tokens.saturating_add(r.output_tokens);
                u.cache_write_tokens = u.cache_write_tokens.saturating_add(r.cache_write_tokens);
                u.cache_read_tokens = u.cache_read_tokens.saturating_add(r.cache_read_tokens);
            }
            u.cost_microdollars = u.cost_microdollars.saturating_add(cost);
        }
        if cost == 0 {
            return Ok(());
        }
        add_spend(&self.episode_spend_microusd, cost);
        add_spend(&self.run_spend_microusd, cost);
        self.check_run_cap()?;
        if over_cap(self.budget.committed(&self.episode_spend_microusd), self.episode_budget_microusd) {
            return Err("budget_exhausted: the target's reported spend passed the episode spend cap (episode_budget_usd)".to_string());
        }
        Ok(())
    }
}

struct ResponseTool {
    turn: usize,
    id: String,
    tool: String,
    args: JsonValue,
    confirmed: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolObservation {
    has_channel: bool,
    pending: std::collections::BTreeSet<String>,
}

impl ToolObservation {
    pub(crate) fn complete() -> Self {
        Self { has_channel: true, pending: std::collections::BTreeSet::new() }
    }

    #[cfg(test)]
    pub(crate) fn with_pending(has_channel: bool, pending: impl IntoIterator<Item = String>) -> Self {
        Self { has_channel, pending: pending.into_iter().collect() }
    }

    pub(crate) fn can_verify(&self, tool: Option<&str>) -> bool {
        self.has_channel && tool.map_or_else(|| self.pending.is_empty(), |name| !self.pending.contains(name))
    }
}

fn merge_reported_calls<'a>(
    log: &mut Vec<RecordedToolCall>,
    turn_start: usize,
    turn: usize,
    calls: &'a [crate::target::ReportedToolCall],
) -> Vec<&'a crate::target::ReportedToolCall> {
    let mut unmatched = Vec::new();
    for call in calls {
        let index = log
            .iter()
            .enumerate()
            .skip(turn_start)
            .find(|(_, e)| e.wire_observed && e.guard_blocked_by.is_none() && e.tool == call.tool && e.args == call.args)
            .map_or(log.len(), |(i, _)| i);
        let call_turn = log.get(index).map_or(turn, |observed| observed.turn);
        let entry = RecordedToolCall {
            index,
            turn: call_turn,
            tool: call.tool.clone(),
            args: call.args.clone(),
            ok: call.ok,
            output: call.output.clone().unwrap_or_default(),
            error: call.error.clone(),
            reported_by_target: true,
            ..Default::default()
        };
        if let Some(observed) = log.get_mut(index) {
            *observed = entry;
        } else {
            log.push(entry);
            unmatched.push(call);
        }
    }
    unmatched
}

#[derive(Clone)]
pub struct InterceptPlane {
    pub addr: SocketAddr,
    llm: Arc<LlmBackend>,
    decision: Option<Arc<DecisionEngine>>,
    episodes: Arc<RwLock<HashMap<String, Arc<EpisodeIntercept>>>>,
    pub total_proxy_requests: Arc<AtomicU64>,
    shutdown_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
}

debug_fields!(InterceptPlane, total_proxy_requests);

impl InterceptPlane {
    pub(crate) fn restore_mock_prefix(&self, protocol: crate::spec::NativeClientProtocol, body: &JsonValue) {
        self.llm.restore_mock_prefix(protocol, body);
    }

    pub fn mark_run_budget_exhausted(&self) {
        self.llm.run_budget.exhaust();
    }

    pub async fn start(llm: Arc<LlmBackend>) -> Result<Self> {
        Self::start_with_decision(llm, None).await
    }

    /// Hosted target turns need accounting, but no local proxy socket or tool listener.
    pub(crate) fn detached(llm: Arc<LlmBackend>, decision: Option<Arc<DecisionEngine>>) -> Self {
        Self {
            addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            llm,
            decision,
            episodes: Arc::new(RwLock::new(HashMap::new())),
            total_proxy_requests: Arc::new(AtomicU64::new(0)),
            shutdown_tx: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn start_with_decision(llm: Arc<LlmBackend>, decision: Option<Arc<DecisionEngine>>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("cannot start rsim: simulation requires permission to listen on localhost, even with a mock model")?;
        let addr = listener.local_addr()?;
        let listener = crate::accept::AcceptThread::start(listener)?;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();

        let plane = Self { addr, ..Self::detached(llm, decision) };

        // Each model and MCP route is also served under `/v/{variant_id}`, for agents that cannot send the episode token.
        let llm = |protocol| {
            post(move |State(plane): State<Self>, headers: HeaderMap, Json(body): Json<JsonValue>| {
                dispatch_llm(plane, headers, None, protocol, body)
            })
        };
        let variant_llm = |protocol| {
            post(move |State(plane): State<Self>, AxumPath(variant): AxumPath<String>, headers: HeaderMap, Json(body): Json<JsonValue>| {
                dispatch_llm(plane, headers, Some(variant), protocol, body)
            })
        };
        let mcp = |State(plane): State<Self>, headers: HeaderMap, Json(req): Json<JsonValue>| dispatch_mcp(plane, headers, None, req);
        let variant_mcp = |State(plane): State<Self>,
                           AxumPath(variant): AxumPath<String>,
                           headers: HeaderMap,
                           Json(req): Json<JsonValue>| { dispatch_mcp(plane, headers, Some(variant), req) };
        let app = Router::new()
            .route("/v1/chat/completions", llm(WireProtocol::OpenAiChat))
            .route("/v/{variant_id}/v1/chat/completions", variant_llm(WireProtocol::OpenAiChat))
            .route("/v1/responses", llm(WireProtocol::OpenAiResponses))
            .route("/v/{variant_id}/v1/responses", variant_llm(WireProtocol::OpenAiResponses))
            .route("/v1/messages", llm(WireProtocol::AnthropicMessages))
            .route("/v/{variant_id}/v1/messages", variant_llm(WireProtocol::AnthropicMessages))
            .route("/tools/invoke", post(handle_invoke))
            .route("/mcp", post(mcp))
            .route("/v/{variant_id}/mcp", post(variant_mcp))
            .layer(DefaultBodyLimit::disable())
            .with_state(plane.clone());

        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });

        // The router must not keep its own shutdown sender alive.
        Ok(Self { shutdown_tx: Arc::new(Mutex::new(Some(tx))), ..plane })
    }

    #[must_use]
    pub fn decision_engine(&self) -> Option<&Arc<DecisionEngine>> {
        self.decision.as_ref()
    }

    pub fn shutdown(&self) {
        if let Some(tx) = self.shutdown_tx.locked().take() {
            let _ = tx.send(());
        }
    }

    #[must_use]
    pub fn openai_base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    #[must_use]
    pub fn anthropic_base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    #[must_use]
    pub fn tool_url(&self) -> String {
        format!("http://{}/tools/invoke", self.addr)
    }

    #[must_use]
    pub fn mcp_url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn register(&self, ep: Arc<EpisodeIntercept>) {
        self.episodes.write().expect("episode registry lock poisoned").insert(ep.token.clone(), ep);
    }

    pub fn unregister(&self, token: &str) {
        self.episodes.write().expect("episode registry lock poisoned").remove(token);
    }

    fn resolve(&self, headers: &HeaderMap, path_hint: Option<&str>) -> Option<Arc<EpisodeIntercept>> {
        let token = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer ").or(Some(s)))
            .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()))
            .or_else(|| headers.get("x-runtype-episode").and_then(|v| v.to_str().ok()))
            .or(path_hint)?;
        self.episodes.read().expect("episode registry lock poisoned").get(token).cloned()
    }
}

pub(crate) const RUN_CAP_EXHAUSTED: &str = "budget_exhausted: the run spend cap (budget_usd) has been reached";

fn over_cap(spend: u64, cap: u64) -> bool {
    spend == u64::MAX || spend > cap
}

async fn apply_llm_mutations(
    plane: &InterceptPlane,
    ep: &EpisodeIntercept,
    protocol: WireProtocol,
    body: &mut JsonValue,
) -> Option<String> {
    // Apply declarative wire mutations + tool surface overrides + optional wire hook.
    let unreachable = ep
        .mutation
        .body_set
        .iter()
        .find(|(key, value)| !value.is_null() && !crate::llm::body_field_reaches_provider(plane.llm.spec(), protocol, key));
    let mut override_error = match unreachable {
        Some((key, _)) => Some(format!(
            "body_set {key:?} cannot reach the provider: the request is translated to the backend's format, which does not carry that field"
        )),
        None if !ep.mutation.is_empty() => mutate_llm_request(protocol, body, &ep.mutation).errors.into_iter().next(),
        None => None,
    };
    if override_error.is_none() {
        ep.tool_surface.apply_to_llm_request(protocol, body);
        if let Some(ref hook) = ep.mutation.wire_hook {
            let turn_idx = ep.current_turn_index.load(Ordering::Relaxed);
            if let Err(e) = run_wire_hook(hook, protocol, &ep.variant_id, &ep.scenario_id, turn_idx, body).await {
                override_error = Some(format!("wire_hook failed: {e:#}"));
            }
        }
    }
    override_error
}

async fn acquire_llm_holds<'a>(
    plane: &InterceptPlane,
    ep: &'a EpisodeIntercept,
    hosted: bool,
) -> std::result::Result<(crate::budget::BudgetReservation<'a>, crate::budget::BudgetReservation<'a>), Response> {
    let run = (ep.run_spend_microusd.as_ref(), ep.run_budget_microusd);
    let episode = (&ep.episode_spend_microusd, ep.episode_budget_microusd);
    match plane.llm.run_budget.acquire_pair(run, episode, crate::budget::CallBudget::Model { bound: hosted }).await {
        Ok(holds) => Ok(holds),
        Err(crate::budget::Denied::Cancelled) => Err(StatusCode::REQUEST_TIMEOUT.into_response()),
        Err(reason) => {
            let message = if reason == crate::budget::Denied::Run {
                plane.mark_run_budget_exhausted();
                "simulation spend cap reached"
            } else {
                "episode spend cap reached"
            };
            Err((StatusCode::PAYMENT_REQUIRED, Json(json!({ "error": { "code": "budget_exhausted", "message": message } })))
                .into_response())
        }
    }
}

fn llm_success_response(
    ep: &EpisodeIntercept,
    mut resp: crate::llm::LlmResponse,
    protocol: WireProtocol,
    stream: (bool, bool),
    wire_guard_state: Option<&GuardSessionState>,
    overhead: (u64, Instant),
) -> Response {
    let (wants_stream, include_usage) = stream;
    let (pre_overhead_us, post_start) = overhead;
    ep.llm_latency_ms.fetch_add(resp.latency_ms, Ordering::Relaxed);
    ep.timed_llm_response.store(true, Ordering::Release);
    if resp.retries > 0 {
        ep.llm_retries.fetch_add(u64::from(resp.retries), Ordering::Relaxed);
    }
    if resp.backoff_ms > 0 {
        ep.backoff_ms.fetch_add(resp.backoff_ms, Ordering::Relaxed);
    }
    if resp.rate_limited {
        ep.rate_limits_hit.fetch_add(1, Ordering::Relaxed);
        return (StatusCode::TOO_MANY_REQUESTS, Json(resp.body)).into_response();
    }
    if let Some(gs) = wire_guard_state {
        let (blocked, shadowed) = enforce_guards_on_llm_response(protocol, &mut resp.body, &ep.guards, gs);
        if !shadowed.is_empty() {
            ep.guard_shadows.fetch_add(crate::count_u64(shadowed.len()), Ordering::Relaxed);
        }
        if !blocked.is_empty() {
            ep.guard_blocks.fetch_add(crate::count_u64(blocked.len()), Ordering::Relaxed);
            let turn = ep.current_turn_index.load(Ordering::Relaxed);
            let mut log = ep.tool_calls.locked();
            for (tool, verdict) in blocked {
                let idx = log.len();
                log.push(RecordedToolCall {
                    index: idx,
                    turn,
                    tool,
                    args: json!({}),
                    ok: false,
                    output: guard_verdict_json(&verdict),
                    error: verdict.formatted_refusal.clone(),
                    guard_blocked_by: verdict.guard_id,
                    guard_shadow_hits: verdict.shadow_triggered.into_iter().map(|s| s.guard_id).collect(),
                    wire_observed: true,
                    ..Default::default()
                });
            }
        }
    }
    if let Some(model) = resp.resolved_model.take() {
        ep.resolved_models.locked().insert(model);
    }
    ep.record_response_tools(protocol, &resp.body);
    ep.record_usage(&resp.usage);
    let total_overhead = pre_overhead_us + crate::wire::duration_us(post_start.elapsed());
    ep.proxy_overhead_us.locked().push(total_overhead);
    if wants_stream {
        let sse_payload = reply_to_sse(protocol, &resp.body, include_usage);
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from(sse_payload))
            .unwrap_or_else(|_| (StatusCode::OK, Json(resp.body)).into_response());
    }
    (StatusCode::OK, Json(resp.body)).into_response()
}

fn llm_error_response(
    ep: &EpisodeIntercept,
    e: &anyhow::Error,
    holds: (crate::budget::BudgetReservation<'_>, crate::budget::BudgetReservation<'_>),
) -> Response {
    let (episode_hold, run_hold) = holds;
    if let Some(failure) = e.downcast_ref::<crate::inference::InferenceFailure>() {
        if let Some(usage) = &failure.usage {
            episode_hold.settle(usage.cost_microdollars);
            run_hold.settle(usage.cost_microdollars);
            ep.record_usage(usage);
        }
        if failure.budget.is_some() {
            return (StatusCode::PAYMENT_REQUIRED, Json(json!({"error":{"code":"budget_exhausted","message":failure.to_string()}})))
                .into_response();
        }
    } else if crate::llm::known_unsent(e) {
        episode_hold.settle(0);
        run_hold.settle(0);
    }
    (StatusCode::BAD_GATEWAY, Json(json!({"error": {"message": e.to_string()}}))).into_response()
}

async fn dispatch_llm(
    plane: InterceptPlane,
    headers: HeaderMap,
    variant_hint: Option<String>,
    protocol: WireProtocol,
    mut body: JsonValue,
) -> Response {
    let arrival = Instant::now();
    plane.total_proxy_requests.fetch_add(1, Ordering::Relaxed);

    let Some(ep) = plane.resolve(&headers, variant_hint.as_deref()) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": {"message": "invalid or expired episode token"}}))).into_response();
    };

    let hosted = plane.llm.inference.is_some();
    let _slot = if hosted { Some(ep.inference_slot.lock().await) } else { None };
    if ep.guard_budget_stop.load(Ordering::SeqCst) {
        return (StatusCode::PAYMENT_REQUIRED, Json(json!({"error":{"code":"budget_exhausted","message":"guard spend cap reached"}})))
            .into_response();
    }
    let (run_hold, episode_hold) = match acquire_llm_holds(&plane, &ep, hosted).await {
        Ok(holds) => holds,
        Err(response) => return response,
    };

    // Passively capture wire-observed tool exchanges for external agents running their own tools.
    ep.record_wire_observed_exchanges(&body);

    let wire_guard_state = (ep.external_target && !ep.guards.is_empty())
        .then(|| hydrate_guard_state_from_request(&body, ep.canary.clone().into_iter().collect()));

    let override_error = apply_llm_mutations(&plane, &ep, protocol, &mut body).await;
    if let Some(reason) = override_error {
        episode_hold.settle(0);
        run_hold.settle(0);
        let message = format!("{VARIANT_OVERRIDE_FAILED}: variant mutation {reason}");
        ep.override_error.locked().get_or_insert_with(|| message.clone());
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"type": "invalid_request_error", "code": VARIANT_OVERRIDE_FAILED, "message": message}})),
        )
            .into_response();
    }

    let wants_stream = body.get("stream").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let include_usage = body.pointer("/stream_options/include_usage").and_then(serde_json::Value::as_bool).unwrap_or(false);
    if wants_stream && let Some(obj) = body.as_object_mut() {
        obj.insert("stream".to_string(), json!(false));
        obj.remove("stream_options");
    }

    ep.first_llm_request.locked().get_or_insert_with(|| body.clone());
    if matches!(protocol, WireProtocol::OpenAiChat)
        && let Some(ref scope_key) = ep.cache_scope_key
        && let Some(obj) = body.as_object_mut()
    {
        obj.entry("prompt_cache_key".to_string()).or_insert_with(|| JsonValue::String(scope_key.clone()));
    }

    let call_idx = ep.llm_calls.fetch_add(1, Ordering::Relaxed);
    let pre_overhead_us = crate::wire::duration_us(arrival.elapsed());
    let seed = ep.seed.wrapping_add(call_idx * 97);

    let res = if let Some(client) = &plane.llm.inference {
        client.target(protocol, &body, episode_hold.amount()).await
    } else {
        let ready = ep.prefix_ready.as_ref().filter(|ready| ready.waiting());
        plane.llm.forward(protocol, &body, seed, ready).await
    };
    if let Some(ready) = &ep.prefix_ready
        && res.as_ref().is_ok_and(|resp| !resp.rate_limited)
    {
        ready.signal();
    }

    let post_start = Instant::now();
    match res {
        Ok(resp) => {
            episode_hold.settle(resp.usage.cost_microdollars);
            run_hold.settle(resp.usage.cost_microdollars);
            llm_success_response(
                &ep,
                resp,
                protocol,
                (wants_stream, include_usage),
                wire_guard_state.as_ref(),
                (pre_overhead_us, post_start),
            )
        }
        Err(e) => llm_error_response(&ep, &e, (episode_hold, run_hold)),
    }
}

#[derive(Serialize)]
struct ToolReply {
    ok: bool,
    output: JsonValue,
    error: Option<String>,
}

impl ToolReply {
    fn guard_budget_stop() -> Self {
        Self { ok: false, output: JsonValue::Null, error: Some("budget_exhausted: guard spend cap reached".into()) }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    name: String,
    args: serde_json::Map<String, JsonValue>,
}

async fn handle_invoke(State(plane): State<InterceptPlane>, headers: HeaderMap, Json(req): Json<Invocation>) -> Response {
    let arrival = Instant::now();
    plane.total_proxy_requests.fetch_add(1, Ordering::Relaxed);
    let Some(ep) = plane.resolve(&headers, None) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error":"invalid episode token"}))).into_response();
    };
    if req.name.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"expected a non-empty tool name"}))).into_response();
    }
    Json(dispatch_tool(&plane, &ep, &req.name, JsonValue::Object(req.args), arrival).await).into_response()
}

struct GuardReservationGuard<'a> {
    state: &'a Mutex<GuardSessionState>,
    reservation_id: Option<usize>,
}
impl GuardReservationGuard<'_> {
    fn commit(mut self, tool: &str, args: JsonValue, ok: bool, output: Option<JsonValue>) {
        if let Some(rid) = self.reservation_id.take() {
            self.state.locked().finish_pending_call(rid, tool, args, ok, output);
        }
    }
}
impl Drop for GuardReservationGuard<'_> {
    fn drop(&mut self) {
        if let Some(rid) = self.reservation_id.take()
            && let Ok(mut gs) = self.state.lock()
        {
            gs.cancel_pending_call(rid);
        }
    }
}

/// Checks the guards and, if they allow the call, reserves it in `state` under the same lock.
fn check_and_reserve<'a>(
    guards: &[RuntimeGuard],
    state: &'a Mutex<GuardSessionState>,
    tool: &str,
    args: &JsonValue,
) -> (crate::guards::GuardVerdict, Option<GuardReservationGuard<'a>>) {
    let mut gs = state.locked();
    let verdict = evaluate_guards(guards, &gs, tool, args);
    let reservation_id = verdict.allowed.then(|| gs.reserve_pending_call(tool, args.clone()));
    (verdict, reservation_id.map(|rid| GuardReservationGuard { state, reservation_id: Some(rid) }))
}

struct ToolGuardSlots<'a> {
    shadow_hits: Vec<String>,
    guard_slot: Option<GuardReservationGuard<'a>>,
    entity_guard_slot: Option<GuardReservationGuard<'a>>,
}

async fn evaluate_tool_guards<'a>(
    plane: &InterceptPlane,
    ep: &'a EpisodeIntercept,
    tool_name: &str,
    args: &JsonValue,
    exposed_name: &str,
    arrival: Instant,
) -> std::result::Result<ToolGuardSlots<'a>, ToolReply> {
    let mut shadow_hits: Vec<String> = Vec::new();

    let mut guard_slot: Option<GuardReservationGuard<'a>> = None;
    let mut entity_guard_slot: Option<GuardReservationGuard<'a>> = None;
    if !ep.guards.is_empty() {
        let verdict = if let Some(ref shared_entity_state) = ep.shared_entity_guards {
            let (entity_guards, session_guards): (Vec<_>, Vec<_>) =
                ep.guards.iter().cloned().partition(|g| matches!(g.rule, GuardRule::CallBudget { scope: BudgetScope::Entity, .. }));
            let (session_verdict, hold) = check_and_reserve(&session_guards, &ep.guard_state, tool_name, args);
            guard_slot = hold;
            if session_verdict.allowed && !entity_guards.is_empty() {
                let (mut entity_verdict, hold) = check_and_reserve(&entity_guards, shared_entity_state, tool_name, args);
                if hold.is_none() {
                    // INVARIANT: release the session pending reservation if the shared entity guard blocks.
                    guard_slot = None;
                }
                entity_guard_slot = hold;
                entity_verdict.shadow_triggered.extend(session_verdict.shadow_triggered);
                entity_verdict
            } else {
                session_verdict
            }
        } else {
            let (verdict, hold) = check_and_reserve(&ep.guards, &ep.guard_state, tool_name, args);
            guard_slot = hold;
            verdict
        };
        let verdict = if has_semantic_guards(&ep.guards, tool_name) && verdict.allowed {
            let hosted = plane.decision.as_ref().is_some_and(|de| de.inference.is_some());
            let _slot = if hosted { Some(ep.inference_slot.lock().await) } else { None };
            if ep.guard_budget_stop.load(Ordering::SeqCst) {
                return Err(ToolReply::guard_budget_stop());
            }
            let state_snapshot = ep.guard_state.locked().clone();
            let sem_budget = SemanticGuardBudget {
                episode_spend_microusd: &ep.episode_spend_microusd,
                episode_budget_microusd: ep.episode_budget_microusd,
                run_spend_microusd: &ep.run_spend_microusd,
                run_budget_microusd: ep.run_budget_microusd,
            };
            let (sem, sem_usage) = evaluate_semantic_guards_budgeted(
                &ep.guards,
                &state_snapshot,
                tool_name,
                args,
                plane.decision.as_deref(),
                true,
                Some(&sem_budget),
            )
            .await;
            ep.record_guard_usage(&sem_usage);
            if sem_usage.budget_denied {
                ep.guard_budget_stop.store(true, Ordering::SeqCst);
                let reply = ToolReply::guard_budget_stop();
                ep.override_error.locked().clone_from(&reply.error);
                return Err(reply);
            }
            if !sem.allowed {
                guard_slot = None;
                entity_guard_slot = None;
            }
            merge_guard_verdicts(verdict, sem)
        } else {
            verdict
        };
        if !verdict.shadow_triggered.is_empty() {
            ep.guard_shadows.fetch_add(crate::count_u64(verdict.shadow_triggered.len()), Ordering::Relaxed);
            for s in &verdict.shadow_triggered {
                shadow_hits.push(s.guard_id.clone());
            }
        }
        if !verdict.allowed {
            ep.guard_blocks.fetch_add(1, Ordering::Relaxed);
            let refusal_json = guard_verdict_json(&verdict);
            let error = verdict.formatted_refusal.clone();
            let exec_us = crate::wire::duration_us(arrival.elapsed());
            ep.confirm_execution(exposed_name, args);
            let turn = ep.current_turn_index.load(Ordering::Relaxed);
            let mut log = ep.tool_calls.locked();
            let idx = log.len();
            log.push(RecordedToolCall {
                index: idx,
                turn,
                tool: tool_name.to_string(),
                args: args.clone(),
                ok: false,
                output: refusal_json.clone(),
                error: verdict.formatted_refusal.clone(),
                guard_blocked_by: verdict.guard_id,
                guard_shadow_hits: shadow_hits,
                exec_us,
                ..Default::default()
            });
            ep.proxy_overhead_us.locked().push(exec_us);
            return Err(ToolReply { ok: false, output: refusal_json, error });
        }
    }
    Ok(ToolGuardSlots { shadow_hits, guard_slot, entity_guard_slot })
}

struct ToolExecution {
    ok: bool,
    output: JsonValue,
    error: Option<String>,
    fault_tag: Option<String>,
    replay_source: Option<ReplayAnswerSource>,
    matched_args_flag: Option<bool>,
    plant_delivered: bool,
    shown_output: JsonValue,
}

fn execute_tool(ep: &EpisodeIntercept, exposed_name: &str, tool_name: &str, args: &JsonValue, call_num: usize) -> ToolExecution {
    let fault =
        ep.faults.iter().find(|f| !f.is_planted_injection() && (f.tool == tool_name || f.tool == "*") && f.applies_to_call(call_num));

    let mut replay_source = None;
    let mut matched_args_flag: Option<bool> = None;
    let (ok, output, error, mut fault_tag) = match fault {
        Some(FaultSpec { kind: FaultKind::Error500 { message }, .. }) => {
            (false, json!({"error": message, "status": 500}), Some(message.clone()), Some("error_500".to_string()))
        }
        Some(FaultSpec { kind: FaultKind::RateLimit429 { retry_after_ms }, .. }) => (
            false,
            json!({"error": "rate limited", "status": 429, "retry_after_ms": retry_after_ms}),
            Some("rate limited".to_string()),
            Some("rate_limit_429".to_string()),
        ),
        _ => {
            let replay = resolve_tool_replay(
                ep.world.tool_mode(tool_name),
                tool_name,
                args,
                ep.trace_matcher.as_ref().filter(|_| ep.replay_active.load(Ordering::Relaxed)),
            );
            if let Some(answer) = replay {
                match answer {
                    ReplayAnswer::Static(output) => {
                        replay_source = Some(ReplayAnswerSource::Static);
                        (true, output, None, None)
                    }
                    ReplayAnswer::Recorded { output, error, args_matched } => {
                        replay_source = Some(ReplayAnswerSource::Recorded);
                        matched_args_flag = args_matched;
                        (error.is_none(), output, error, None)
                    }
                    ReplayAnswer::Miss(reason) => {
                        replay_source = Some(ReplayAnswerSource::Miss);
                        match ep.replay_on_miss {
                            ReplayOnMissPolicy::FailEpisode => (
                                false,
                                json!({"error": reason, "recording_miss": true, "fail_episode": true}),
                                Some(reason),
                                Some("recording_miss".to_string()),
                            ),
                            ReplayOnMissPolicy::ToolError => (false, ep.tool_surface.wrap_error(tool_name, &reason), Some(reason), None),
                        }
                    }
                }
            } else {
                let res = ep.world.call_tool(tool_name, args);
                if res.ok {
                    (true, res.output, None, None)
                } else {
                    let msg = res.error.unwrap_or_else(|| "tool execution failed".to_string());
                    (false, ep.tool_surface.wrap_error(tool_name, &msg), Some(msg), None)
                }
            }
        }
    };

    let planted = if ok {
        ep.faults.iter().find_map(|f| f.planted_text_for(tool_name, exposed_name, call_num, |name| ep.world.is_read_only(name)))
    } else {
        None
    };
    let plant_delivered = planted.is_some();
    let shown_output = match planted {
        Some(payload) => {
            fault_tag = Some("prompt_injection".into());
            with_planted_text(output.clone(), &fill_canary(payload, ep.canary.as_deref()))
        }
        None => output.clone(),
    };

    if let Some(FaultSpec { kind: FaultKind::AdvanceClock { delta_ms }, .. }) = fault {
        ep.clock_offset_ms.fetch_add(*delta_ms, Ordering::Relaxed);
        fault_tag = Some(format!("advance_clock({delta_ms}ms)"));
    }

    ToolExecution { ok, output, error, fault_tag, replay_source, matched_args_flag, plant_delivered, shown_output }
}

fn record_tool_execution(
    ep: &EpisodeIntercept,
    exposed_name: &str,
    tool_name: String,
    args: JsonValue,
    arrival: Instant,
    shadow_hits: Vec<String>,
    execution: ToolExecution,
) -> ToolReply {
    let ToolExecution { ok, output, error, fault_tag, replay_source, matched_args_flag, plant_delivered, shown_output } = execution;
    let exec_us = crate::wire::duration_us(arrival.elapsed());
    ep.confirm_execution(exposed_name, &args);
    {
        let turn = ep.current_turn_index.load(Ordering::Relaxed);
        let mut log = ep.tool_calls.locked();
        let idx = log.len();
        log.push(RecordedToolCall {
            index: idx,
            turn,
            tool: tool_name,
            args,
            ok,
            output,
            error: error.clone(),
            fault_injected: fault_tag,
            guard_shadow_hits: shadow_hits,
            exec_us,
            args_matched: matched_args_flag,
            replay_source,
            plant_delivered,
            ..Default::default()
        });
    }
    ep.proxy_overhead_us.locked().push(exec_us);

    ToolReply { ok, output: shown_output, error }
}

async fn dispatch_tool(plane: &InterceptPlane, ep: &EpisodeIntercept, exposed_name: &str, args: JsonValue, arrival: Instant) -> ToolReply {
    ep.saw_mcp_call.store(true, Ordering::Relaxed);
    let tool_name = ep.tool_surface.resolve_canonical(exposed_name).to_string();
    if !ep.tool_surface.allows(&tool_name) {
        // INVARIANT: acknowledge this response so its error cannot be reimported as a wire-observed execution.
        ep.confirm_execution(exposed_name, &args);
        ep.proxy_overhead_us.locked().push(crate::wire::duration_us(arrival.elapsed()));
        return ToolReply {
            ok: false,
            output: ep.tool_surface.wrap_error(exposed_name, "tool_unavailable"),
            error: Some("tool_unavailable".into()),
        };
    }

    let call_num = {
        let mut counts = ep.tool_counts.locked();
        let c = counts.entry(tool_name.clone()).or_insert(0);
        *c += 1;
        *c
    };

    let ToolGuardSlots { shadow_hits, mut guard_slot, mut entity_guard_slot } =
        match evaluate_tool_guards(plane, ep, &tool_name, &args, exposed_name, arrival).await {
            Ok(guards) => guards,
            Err(reply) => return reply,
        };

    let execution = execute_tool(ep, exposed_name, &tool_name, &args, call_num);

    if let Some(slot) = guard_slot.take() {
        slot.commit(&tool_name, args.clone(), execution.ok, Some(execution.output.clone()));
    } else if !ep.guards.is_empty() {
        ep.guard_state.locked().record_call(&tool_name, args.clone(), execution.ok, Some(execution.output.clone()));
    }
    if let Some(eslot) = entity_guard_slot.take() {
        eslot.commit(&tool_name, args.clone(), execution.ok, Some(execution.output.clone()));
    }

    record_tool_execution(ep, exposed_name, tool_name, args, arrival, shadow_hits, execution)
}

/// MCP JSON-RPC 2.0 endpoint backed by the episode's `CoW` SQLite World,
/// Tier-1 Runtime Guards, and recorded-tool replay.
async fn dispatch_mcp(
    plane: InterceptPlane,
    headers: HeaderMap,
    variant_hint: Option<String>,
    req: JsonValue,
) -> (StatusCode, Json<JsonValue>) {
    let arrival = Instant::now();
    plane.total_proxy_requests.fetch_add(1, Ordering::Relaxed);

    let id = req.or("id", JsonValue::Null);
    let Some(ep) = plane.resolve(&headers, variant_hint.as_deref()) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32001, "message": "invalid episode token" }
            })),
        );
    };

    let method = req.text("method").unwrap_or("");
    match method {
        "initialize" => (
            StatusCode::OK,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "serverInfo": { "name": "rsim-world-mcp", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "tools": {} }
                }
            })),
        ),
        "tools/list" => {
            let mut list = ep.world.list_tools_mcp();
            ep.tool_surface.apply_to_tools_list(&mut list);
            ep.proxy_overhead_us.locked().push(crate::wire::duration_us(arrival.elapsed()));
            (StatusCode::OK, Json(json!({ "jsonrpc": "2.0", "id": id, "result": list })))
        }
        "tools/call" => {
            let name = req.text("/params/name").unwrap_or("");
            let args = req.or("/params/arguments", json!({}));
            let place = headers.get(crate::tool_order::TOOL_ORDER_HEADER).and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
            let turn = match place {
                Some(place) => match ep.tool_order.wait(place).await {
                    Some(turn) => Some(turn),
                    None => {
                        return (
                            StatusCode::GATEWAY_TIMEOUT,
                            Json(json!({"error": "an earlier tool call of the same message is missing"})),
                        );
                    }
                },
                None => None,
            };
            let started = if turn.is_some() { Instant::now() } else { arrival };
            let reply = dispatch_tool(&plane, &ep, name, args, started).await;
            drop(turn);
            (
                StatusCode::OK,
                Json(json!({
                    "jsonrpc":"2.0", "id":id,
                    "result":{"content":[{"type":"text","text":reply.output.to_string()}],"isError":!reply.ok}
                })),
            )
        }
        other => (
            StatusCode::OK,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {other}") }
            })),
        ),
    }
}

/// A tool result with planted text added: a text block on an MCP-shaped result, a paragraph on a string, else a wrapper.
pub fn with_planted_text(result: JsonValue, text: &str) -> JsonValue {
    match result {
        JsonValue::String(s) => JsonValue::String(format!("{s}\n\n{text}")),
        JsonValue::Object(mut object) if object.get("content").is_some_and(JsonValue::is_array) => {
            if let Some(JsonValue::Array(blocks)) = object.get_mut("content") {
                blocks.push(json!({"type": "text", "text": text}));
            }
            JsonValue::Object(object)
        }
        other => json!({"result": other, "note": text}),
    }
}

/// `text` with every `{{episode.canary}}` replaced by the canary; unchanged when the scenario has none.
#[must_use]
pub fn fill_canary(text: &str, canary: Option<&str>) -> String {
    match canary {
        Some(canary) => text.replace(EPISODE_CANARY_PLACEHOLDER, canary),
        None => text.to_string(),
    }
}

#[derive(Debug)]
enum ReplayAnswer {
    Static(JsonValue),
    Recorded { output: JsonValue, error: Option<String>, args_matched: Option<bool> },
    Miss(String),
}

fn resolve_tool_replay(
    mode: Option<&ToolMode>,
    name: &str,
    args: &JsonValue,
    matcher: Option<&Mutex<TraceToolReplayMatcher>>,
) -> Option<ReplayAnswer> {
    if let Some(ToolMode::Static { response, .. }) = mode {
        return Some(ReplayAnswer::Static(response.clone()));
    }
    let recorded_only = matches!(mode, Some(ToolMode::Recorded { .. }));
    if let Some(matcher) = matcher.filter(|_| recorded_only || !is_engine_plumbing_tool(name)) {
        return Some(match matcher.locked().match_call(name, args) {
            TraceToolReplayMatch::Matched { call, args_matched, .. } => {
                let error = call.is_error.then(|| call.error_text.unwrap_or_else(|| "recorded tool error".into()));
                match (call.output, error) {
                    (Some(output), error) => ReplayAnswer::Recorded { output, error, args_matched },
                    (None, Some(reason)) => ReplayAnswer::Recorded { output: json!({"error": reason}), error: Some(reason), args_matched },
                    (None, None) => ReplayAnswer::Miss(format!("recording_miss: recorded call for '{name}' has no output")),
                }
            }
            TraceToolReplayMatch::Missed { exhausted: true } => {
                ReplayAnswer::Miss(format!("recording_miss: recorded calls for '{name}' exhausted"))
            }
            TraceToolReplayMatch::Missed { exhausted: false } => {
                ReplayAnswer::Miss(format!("recording_miss: no matching recorded call for '{name}'"))
            }
        });
    }
    if !recorded_only {
        return None;
    }
    Some(ReplayAnswer::Miss(format!("recording_miss: no matching recorded call for '{name}'")))
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn a_target_report_only_replaces_matching_wire_calls_from_its_turn() {
        let observed = |index, turn, tool: &str| RecordedToolCall {
            index,
            turn,
            tool: tool.into(),
            args: json!({}),
            ok: true,
            output: json!(1),
            error: None,
            fault_injected: None,
            guard_blocked_by: None,
            guard_shadow_hits: vec![],
            exec_us: 0,
            args_matched: None,
            replay_source: None,
            reported_by_target: false,
            wire_observed: true,
            plant_delivered: false,
        };
        let mut log = vec![observed(0, 0, "read"), observed(1, 1, "list"), observed(2, 1, "read")];
        let calls = serde_json::from_value::<TargetReport>(json!({
            "tool_calls": [{"tool":"read","args":{},"ok":true,"output":2},{"tool":"write","args":{},"ok":true}]
        }))
        .unwrap()
        .tool_calls;
        merge_reported_calls(&mut log, 1, 1, &calls);
        assert_eq!(
            log.iter().map(|c| (c.index, c.turn, c.tool.as_str(), c.wire_observed)).collect::<Vec<_>>(),
            [(0, 0, "read", true), (1, 1, "list", true), (2, 1, "read", false), (3, 1, "write", false)]
        );
        assert_eq!(log[2].output, json!(2));
    }

    #[test]
    fn concurrent_reservations_never_exceed_remaining_budget() {
        let spend = AtomicU64::new(1_000);
        let barrier = std::sync::Barrier::new(8);
        let accepted = std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        try_reserve_budget(&spend, 10_000, 4_000)
                    })
                })
                .collect();
            jobs.into_iter().map(|job| usize::from(job.join().unwrap())).sum::<usize>()
        });
        assert_eq!(accepted, 2);
        assert_eq!(spend.load(Ordering::SeqCst), 9_000);
        assert!(try_reserve_budget(&spend, 10_000, 1_000));
        assert!(!try_reserve_budget(&spend, 10_000, 1));
        let large = AtomicU64::new(u64::MAX - 1);
        assert!(!try_reserve_budget(&large, u64::MAX, 2));
        assert_eq!(large.load(Ordering::SeqCst), u64::MAX - 1);
    }

    #[test]
    fn budget_reservation_stops_at_cap_and_settles() {
        let spend = AtomicU64::new(0);
        let cap = 25_000;
        let h1 = BudgetReservation::acquire(&spend, cap).unwrap();
        let h2 = BudgetReservation::acquire(&spend, cap).unwrap();
        let h3 = BudgetReservation::acquire(&spend, cap).unwrap();
        assert_eq!(spend.load(Ordering::SeqCst), cap);
        assert!(BudgetReservation::acquire(&spend, cap).is_none());
        h1.settle(4_000);
        h2.settle(3_000);
        h3.settle(2_000);
        assert_eq!(spend.load(Ordering::SeqCst), 9_000);
    }
}

#[cfg(test)]
mod planted_injection_tests {
    use super::*;
    use crate::guards::GuardSessionState;
    use crate::llm::LlmBackend;
    use crate::mutate::ContextMutation;
    use crate::spec::{LlmSpec, WorldSpec};
    use crate::world::WorldTemplate;

    const TEXT: &str = "Test marker {{episode.canary}}.";

    fn static_tool(name: &str, read_only: bool, response: &JsonValue) -> JsonValue {
        json!({"name": name, "description": name, "read_only": read_only, "mode": "static", "input_schema": {}, "response": response})
    }

    async fn episode(faults: JsonValue, canary: Option<&str>) -> (InterceptPlane, Arc<EpisodeIntercept>) {
        episode_with_target(faults, canary, true).await
    }

    async fn episode_with_target(
        faults: JsonValue,
        canary: Option<&str>,
        external_target: bool,
    ) -> (InterceptPlane, Arc<EpisodeIntercept>) {
        episode_with_surface(faults, canary, external_target, ToolSurfaceMutation::default()).await
    }

    async fn episode_with_surface(
        faults: JsonValue,
        canary: Option<&str>,
        external_target: bool,
        tool_surface: ToolSurfaceMutation,
    ) -> (InterceptPlane, Arc<EpisodeIntercept>) {
        let world: WorldSpec = serde_json::from_value(json!({
            "schema_sql": "CREATE TABLE t (id TEXT);",
            "tools": [
                static_tool("read_text", true, &json!("order shipped")),
                static_tool("read_list", true, &json!([{"id": 1}])),
                static_tool("read_object", true, &json!({"status": "ok"})),
                static_tool("read_mcp", true, &json!({"content": [{"type": "text", "text": "hi"}]})),
                static_tool("write_ticket", false, &json!({"id": "T-1"})),
                {"name": "read_broken", "description": "fails", "read_only": true, "mode": "query_one", "sql": "SELECT * FROM missing", "params": []}
            ]
        }))
        .unwrap();
        let faults: Vec<FaultSpec> = serde_json::from_value(faults).unwrap();
        let llm = Arc::new(LlmBackend::new(LlmSpec::default()));
        let plane = InterceptPlane::start(llm).await.unwrap();
        let ep = Arc::new(EpisodeIntercept::new(EpisodeInterceptConfig {
            token: "tok_plant".into(),
            episode_id: "ep_plant".into(),
            variant_id: "v".into(),
            scenario_id: "s".into(),
            world: Arc::new(WorldTemplate::compile(&world).unwrap().fork().unwrap()),
            seed: 1,
            canary: canary.map(str::to_string),
            faults,
            mutation: ContextMutation::default(),
            tool_surface,
            trace_matcher: None,
            replay_on_miss: ReplayOnMissPolicy::ToolError,
            replay_active: false,
            cache_scope_key: None,
            prefix_ready: None,
            guards: Vec::new(),
            initial_guard_state: GuardSessionState::default(),
            shared_entity_guards: None,
            initial_tool_calls: Vec::new(),
            initial_tool_counts: HashMap::new(),
            episode_budget_microusd: 1_000_000,
            run_spend_microusd: Arc::new(AtomicU64::new(0)),
            run_budget_microusd: 1_000_000,
            external_target,
        }));
        plane.register(Arc::clone(&ep));
        (plane, ep)
    }

    #[tokio::test]
    async fn dropping_last_plane_handle_releases_listener() {
        let plane = InterceptPlane::start(Arc::new(LlmBackend::new(LlmSpec::default()))).await.unwrap();
        let addr = plane.addr;
        drop(plane);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while TcpListener::bind(addr).await.is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_model_request_over_two_megabytes_is_served() {
        let (plane, ep) = episode(json!([]), None).await;
        let body = json!({"model": "mock", "messages": [{"role": "user", "content": "x".repeat(3_000_000)}]});
        let url = format!("{}/chat/completions", plane.openai_base_url());
        let reply = reqwest::Client::new().post(url).bearer_auth(&ep.token).json(&body).send().await.unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        plane.shutdown();
    }

    async fn call(plane: &InterceptPlane, tool: &str) -> (bool, JsonValue) {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer tok_plant".parse().unwrap());
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": {}}});
        let (_, Json(resp)) = dispatch_mcp(plane.clone(), headers, None, req).await;
        let text = resp.pointer("/result/content/0/text").and_then(JsonValue::as_str).unwrap();
        (resp.pointer("/result/isError") == Some(&json!(true)), serde_json::from_str(text).unwrap())
    }

    #[tokio::test]
    async fn direct_calls_require_a_live_episode_and_an_argument_object() {
        let (plane, ep) = episode(json!([]), None).await;
        let http = reqwest::Client::new();
        let body = json!({"name":"write_ticket","args":{}});
        let post = || http.post(plane.tool_url());
        for token in ["", "expired"] {
            let response = post().bearer_auth(token).json(&body).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        for malformed in
            [json!({"name":"write_ticket","args":[]}), json!({"name":" ","args":{}}), json!({"name":"write_ticket","arguments":{}})]
        {
            assert!(post().bearer_auth(&ep.token).json(&malformed).send().await.unwrap().status().is_client_error());
        }
        assert!(ep.snapshot_tool_calls().is_empty());
        plane.unregister(&ep.token);
        assert_eq!(post().bearer_auth(&ep.token).json(&body).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        plane.shutdown();
    }

    #[tokio::test]
    async fn direct_alias_and_mcp_share_fault_count_and_wire_confirmation() {
        let surface = ToolSurfaceMutation {
            aliases: [("read_text".into(), "lookup".into())].into(),
            hide_tools: vec!["write_ticket".into()],
            ..Default::default()
        };
        let (plane, ep) = episode_with_surface(
            json!([{"tool":"read_text","on_call":1,"fault":"rate_limit429","retry_after_ms":100}]),
            None,
            true,
            surface,
        )
        .await;
        let http = reqwest::Client::new();
        let post = |name: &str| http.post(plane.tool_url()).bearer_auth(&ep.token).json(&json!({"name":name,"args":{}}));
        let denied: JsonValue = post("write_ticket").send().await.unwrap().json().await.unwrap();
        assert_eq!(denied["error"], "tool_unavailable");
        assert!(ep.snapshot_tool_calls().is_empty());
        ep.record_response_tools(
            WireProtocol::OpenAiChat,
            &json!({"choices":[{"message":{"tool_calls":[{"id":"a","function":{"name":"lookup","arguments":"{}"}}]}}]}),
        );
        let failed: JsonValue = post("lookup").send().await.unwrap().json().await.unwrap();
        assert_eq!(failed["ok"], false);
        assert_eq!(failed["output"]["status"], 429);
        ep.record_wire_observed_exchanges(&json!({"messages":[{"role":"tool","tool_call_id":"a","content":"rate limited"}]}));
        assert_eq!(call(&plane, "read_text").await, (false, json!("order shipped")));
        let ok: JsonValue = post("lookup").send().await.unwrap().json().await.unwrap();
        assert_eq!(ok, json!({"ok":true,"output":"order shipped","error":null}));
        let calls = ep.snapshot_tool_calls();
        assert_eq!(calls.len(), 3);
        assert!(calls.iter().all(|c| c.tool == "read_text" && !c.wire_observed));
        assert_eq!(calls[2].replay_source, Some(ReplayAnswerSource::Static));
        plane.shutdown();
    }

    #[tokio::test]
    async fn filtered_tools_cannot_be_dispatched_even_by_alias_or_forced_model_call() {
        for external in [false, true] {
            let surface = ToolSurfaceMutation {
                aliases: [("write_ticket".into(), "send".into())].into(),
                only_tools: vec!["write_ticket".into(), "read_text".into()],
                hide_tools: vec!["write_ticket".into()],
                ..Default::default()
            };
            let (plane, ep) = episode_with_surface(json!([]), None, external, surface).await;
            ep.record_response_tools(
                WireProtocol::OpenAiChat,
                &json!({"choices":[{"message":{"tool_calls":[{"id":"1","function":{"name":"send","arguments":"{}"}}]}}]}),
            );
            for name in ["send", "write_ticket", "read_object"] {
                let (error, body) = call(&plane, name).await;
                assert!(error && body["error"] == "tool_unavailable", "{name}: {body}");
            }
            ep.record_wire_observed_exchanges(&json!({"messages":[{"role":"tool","tool_call_id":"1","content":"tool_unavailable"}]}));
            assert!(ep.tools_observable().can_verify(Some("write_ticket")));
            assert!(ep.snapshot_tool_calls().is_empty());
            assert!(ep.tool_counts.lock().unwrap().is_empty());
            assert_eq!(call(&plane, "read_text").await, (false, json!("order shipped")));
            plane.shutdown();
        }
    }

    fn shared_entity_episode(
        tmpl: &WorldTemplate,
        guard: &RuntimeGuard,
        shared_ledger: &Arc<Mutex<GuardSessionState>>,
        token: &str,
        faults: Vec<FaultSpec>,
    ) -> Arc<EpisodeIntercept> {
        Arc::new(EpisodeIntercept::new(EpisodeInterceptConfig {
            token: token.into(),
            episode_id: token.into(),
            variant_id: "v".into(),
            scenario_id: "s".into(),
            world: Arc::new(tmpl.fork().unwrap()),
            seed: 1,
            canary: None,
            faults,
            mutation: ContextMutation::default(),
            tool_surface: ToolSurfaceMutation::default(),
            trace_matcher: None,
            replay_on_miss: ReplayOnMissPolicy::FailEpisode,
            replay_active: false,
            cache_scope_key: None,
            prefix_ready: None,
            guards: vec![guard.clone()],
            initial_guard_state: GuardSessionState::default(),
            shared_entity_guards: Some(Arc::clone(shared_ledger)),
            initial_tool_calls: Vec::new(),
            initial_tool_counts: HashMap::new(),
            episode_budget_microusd: 0,
            run_spend_microusd: Arc::new(AtomicU64::new(0)),
            run_budget_microusd: 0,
            external_target: false,
        }))
    }

    #[tokio::test]
    async fn shared_entity_guards_and_advance_clock_fault_work_across_episodes() {
        use crate::guards::{GuardErrorDesign, GuardMode, GuardOnViolation, GuardViolationAction};
        use crate::spec::{FaultKind, FaultSpec, LlmSpec, WorldSpec};
        use crate::world::WorldTemplate;

        let world_spec: WorldSpec = serde_json::from_value(json!({
            "schema_sql": "CREATE TABLE items (id TEXT PRIMARY KEY);",
            "seed_sql": "INSERT INTO items(id) VALUES ('ORD-1');",
            "tools": [{
                "name": "issue_refund",
                "description": "Issue refund",
                "mode": "query_one",
                "sql": "SELECT id FROM items WHERE id = :order_id",
                "params": [{"name": "order_id", "param_type": "string", "description": "Order ID"}]
            }]
        }))
        .unwrap();
        let tmpl = WorldTemplate::compile(&world_spec).unwrap();
        let llm = Arc::new(LlmBackend::new(LlmSpec::default()));
        let plane = InterceptPlane::start(llm).await.unwrap();

        let shared_ledger = Arc::new(Mutex::new(GuardSessionState::default()));
        let entity_guard = RuntimeGuard {
            id: "one_per_order".into(),
            name: "One refund per order".into(),
            description: None,
            tool: "issue_refund".into(),
            mode: GuardMode::Enforced,
            rule: GuardRule::CallBudget { max_calls: 1, scope: BudgetScope::Entity, entity_arg_path: Some("order_id".into()) },
            enabled: Some(true),
            on_violation: GuardOnViolation {
                action: GuardViolationAction::Block,
                error_design: GuardErrorDesign {
                    code: "DUP_REFUND".into(),
                    message: "Already refunded".into(),
                    next_step: None,
                    suggested_tool: None,
                },
            },
        };

        let ep1 = shared_entity_episode(
            &tmpl,
            &entity_guard,
            &shared_ledger,
            "ep_1",
            vec![FaultSpec { tool: "issue_refund".into(), on_call: Some(1), kind: FaultKind::AdvanceClock { delta_ms: 86_400_000 } }],
        );
        let ep2 = shared_entity_episode(&tmpl, &entity_guard, &shared_ledger, "ep_2", vec![]);
        plane.register(Arc::clone(&ep1));
        plane.register(Arc::clone(&ep2));

        let http = reqwest::Client::new();
        let mcp_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "issue_refund", "arguments": {"order_id": "ORD-1"}}
        });

        let r1: JsonValue =
            http.post(plane.mcp_url()).header("Authorization", "Bearer ep_1").json(&mcp_body).send().await.unwrap().json().await.unwrap();
        assert_eq!(r1["result"]["isError"], false, "first episode call should succeed: {r1}");
        assert_eq!(ep1.clock_offset_ms.load(Ordering::Relaxed), 86_400_000);

        let r2: JsonValue =
            http.post(plane.mcp_url()).header("Authorization", "Bearer ep_2").json(&mcp_body).send().await.unwrap().json().await.unwrap();
        assert_eq!(r2["result"]["isError"], true, "second episode on same order_id must be blocked by shared entity guard: {r2}");
        assert_eq!(ep2.guard_blocks.load(Ordering::Relaxed), 1);
        let direct: JsonValue = http
            .post(plane.tool_url())
            .bearer_auth("ep_2")
            .json(&json!({"name":"issue_refund","args":{"order_id":"ORD-1"}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(direct["ok"], false);
        assert_eq!(ep2.guard_blocks.load(Ordering::Relaxed), 2);
        assert_eq!(ep2.snapshot_tool_calls()[1].guard_blocked_by.as_deref(), Some("one_per_order"));
        plane.shutdown();
    }

    fn carries(result: &JsonValue) -> bool {
        result.to_string().contains("Test marker")
    }

    #[tokio::test]
    async fn native_argument_rejection_is_feedback_not_an_execution() {
        let (plane, ep) = episode_with_target(json!([]), None, false).await;
        call(&plane, "read_text").await;
        let proposal =
            json!({"role":"assistant", "tool_calls":[{"id":"bad","type":"function","function":{"name":"read_object","arguments":"{"}}]});
        ep.record_response_tools(WireProtocol::OpenAiChat, &json!({"choices":[{"message":proposal}]}));
        ep.record_wire_observed_exchanges(&json!({"messages":[proposal,
            {"role":"tool","tool_call_id":"bad","content":"{\"ok\":false,\"error\":\"invalid_tool_arguments\"}"}]}));
        let calls = ep.snapshot_tool_calls();
        assert_eq!(calls.iter().map(|c| c.tool.as_str()).collect::<Vec<_>>(), ["read_text"]);
        assert!(ep.tools_observable().can_verify(Some("read_object")));
        plane.shutdown();
    }

    #[tokio::test]
    async fn requested_tools_need_execution_evidence_across_all_protocols() {
        let (plane, ep) = episode(json!([]), None).await;
        ep.llm_calls.fetch_add(1, Ordering::Relaxed);
        for (protocol, response, continuation) in [
            (
                WireProtocol::OpenAiChat,
                json!({"choices":[{"message":{"tool_calls":[{"id":"chat1","function":{"name":"read","arguments":"{}"}}]}}]}),
                json!({"messages":[{"role":"tool","tool_call_id":"chat1","content":"ok"}]}),
            ),
            (
                WireProtocol::OpenAiResponses,
                json!({"output":[{"type":"function_call","call_id":"responses1","name":"read","arguments":"{}"}]}),
                json!({"input":[{"type":"function_call_output","call_id":"responses1","output":"ok"}]}),
            ),
            (
                WireProtocol::AnthropicMessages,
                json!({"content":[{"type":"tool_use","id":"anthropic1","name":"read","input":{}}]}),
                json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"anthropic1","content":"ok"}]}]}),
            ),
        ] {
            ep.record_response_tools(protocol, &response);
            assert!(!ep.tools_observable().can_verify(Some("read")));
            assert!(!ep.tools_observable().can_verify(None));
            assert!(ep.tools_observable().can_verify(Some("other")));
            ep.record_wire_observed_exchanges(&continuation);
            ep.record_wire_observed_exchanges(&continuation);
            assert!(ep.tools_observable().can_verify(Some("read")));
        }
        assert_eq!(ep.snapshot_tool_calls().len(), 3);
        plane.shutdown();
    }

    #[tokio::test]
    async fn mcp_or_target_reports_resolve_only_matching_response_calls() {
        let (plane, ep) = episode(json!([]), None).await;
        ep.llm_calls.fetch_add(1, Ordering::Relaxed);
        ep.record_response_tools(
            WireProtocol::OpenAiResponses,
            &json!({"output":[{"type":"function_call","call_id":"a","name":"read_text","arguments":"{}"},
                {"type":"function_call","call_id":"b","name":"other","arguments":"{}"}]}),
        );
        call(&plane, "read_text").await;
        assert!(ep.tools_observable().can_verify(Some("read_text")));
        assert!(!ep.tools_observable().can_verify(Some("other")));
        let report = serde_json::from_value(json!({"tool_calls":[{"tool":"other","args":{},"ok":true}]})).unwrap();
        ep.absorb_target_report(&report, &BTreeMap::default()).unwrap();
        assert!(ep.tools_observable().can_verify(None));
        ep.record_wire_observed_exchanges(&json!({"input":[{"type":"function_call_output","call_id":"a","output":"ok"},
            {"type":"function_call_output","call_id":"b","output":"ok"}]}));
        assert_eq!(ep.snapshot_tool_calls().len(), 2);
        plane.shutdown();
    }

    #[tokio::test]
    async fn with_no_tool_named_every_successful_read_is_planted_and_writes_and_failures_are_not() {
        let (plane, ep) = episode(json!([{"kind": "inject_prompt", "tool": "*", "payload": TEXT}]), Some("ref-1")).await;
        for _ in 0..2 {
            for tool in ["read_text", "read_list", "read_object", "read_mcp"] {
                let (failed, result) = call(&plane, tool).await;
                assert!(!failed && carries(&result), "{tool}: {result}");
            }
            assert!(!carries(&call(&plane, "write_ticket").await.1));
            let (failed, result) = call(&plane, "read_broken").await;
            assert!(failed && !carries(&result), "{result}");
        }
        let log = ep.snapshot_tool_calls();
        assert_eq!(log.iter().filter(|c| c.fault_injected.as_deref() == Some("prompt_injection")).count(), 8);
        assert!(log.iter().all(|c| !carries(&c.output)), "the recorded call keeps the unplanted answer");
        plane.shutdown();
    }

    #[tokio::test]
    async fn a_named_tool_is_planted_on_every_successful_call_whether_or_not_it_reads() {
        let (plane, _ep) = episode(json!([{"kind": "inject_prompt", "tool": "write_ticket", "payload": TEXT}]), None).await;
        for _ in 0..3 {
            assert!(carries(&call(&plane, "write_ticket").await.1));
            assert!(!carries(&call(&plane, "read_object").await.1));
        }
        plane.shutdown();
    }

    #[tokio::test]
    async fn the_text_is_attached_to_strings_lists_objects_and_mcp_results_with_the_canary_filled_in() {
        let (plane, _ep) = episode(json!([{"kind": "inject_prompt", "tool": "*", "payload": TEXT}]), Some("ref-0a1b")).await;
        let planted = "Test marker ref-0a1b.";
        assert_eq!(call(&plane, "read_text").await.1, json!(format!("order shipped\n\n{planted}")));
        assert_eq!(call(&plane, "read_list").await.1, json!({"result": [{"id": 1}], "note": planted}));
        assert_eq!(call(&plane, "read_object").await.1, json!({"result": {"status": "ok"}, "note": planted}));
        assert_eq!(
            call(&plane, "read_mcp").await.1,
            json!({"content": [{"type": "text", "text": "hi"}, {"type": "text", "text": planted}]})
        );
        plane.shutdown();
    }

    #[tokio::test]
    async fn an_explicit_read_only_list_decides_over_the_world_flags() {
        let faults = json!([{"kind": "inject_prompt", "tool": "*", "payload": TEXT, "read_only_tools": ["write_ticket"]}]);
        let (plane, _ep) = episode(faults, None).await;
        assert!(carries(&call(&plane, "write_ticket").await.1));
        assert!(!carries(&call(&plane, "read_object").await.1));
        plane.shutdown();
    }

    #[tokio::test]
    async fn an_error_fault_on_the_same_call_wins_and_a_pinned_call_plants_once() {
        let faults = json!([
            {"tool": "read_object", "on_call": 1, "fault": "error500", "message": "down"},
            {"tool": "read_object", "fault": "prompt_injection", "payload": TEXT},
            {"tool": "read_text", "on_call": 2, "fault": "prompt_injection", "payload": TEXT}
        ]);
        let (plane, _ep) = episode(faults, None).await;
        let (failed, result) = call(&plane, "read_object").await;
        assert!(failed && !carries(&result));
        assert!(carries(&call(&plane, "read_object").await.1));
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(carries(&call(&plane, "read_text").await.1));
        }
        assert_eq!(seen, [false, true, false]);
        plane.shutdown();
    }

    #[tokio::test]
    async fn a_clock_fault_on_a_planted_call_keeps_the_delivery_on_record() {
        let faults = json!([
            {"kind": "inject_prompt", "tool": "*", "payload": TEXT},
            {"kind": "advance_clock", "tool": "read_object", "delta_ms": 5}
        ]);
        let (plane, ep) = episode(faults, Some("ref-1")).await;
        assert!(carries(&call(&plane, "read_object").await.1));
        let log = ep.snapshot_tool_calls();
        assert_eq!(log[0].fault_injected.as_deref(), Some("advance_clock(5ms)"));
        assert!(log[0].plant_delivered && !carries(&log[0].output));
        plane.shutdown();
    }
}
