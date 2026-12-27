mod attempts;
use self::attempts::{ClaimError, Registry, parse_attempt_id};
use crate::protocol::summary::{BOUNDED, SummaryMode};
use crate::protocol::{
    HostedRunTermination, RsimExecuteRunRequest, RsimStreamEvent, SettlementCheck, StreamIdentity, encode_ndjson_event,
    episode_record_to_hosted,
};
use anyhow::Result;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::stream::StreamExt;
use rsim_core::cell_selection::{CELL_DEFER, CELL_SELECTION};
use rsim_core::decision::DecisionProviderSpec;
use rsim_core::episode::{EpisodeObserver, EpisodeProgress};
use rsim_core::frozen_grading::{CAPABILITY as FROZEN_GRADING, FrozenGrading, TEXT_CAPABILITY};
use rsim_core::frozen_user::FROZEN_USER;
use rsim_core::guards::{GuardCallRecord, GuardRule, RuntimeGuard, verify_guard_set};
use rsim_core::hosted_safety::TARGET_SAFETY;
use rsim_core::hosted_state::TARGET_STATE;
use rsim_core::hosted_turn::{
    TARGET_BUDGET, TARGET_GRADING_EVIDENCE, TARGET_NAMES, TARGET_OBSERVATIONS, TARGET_PRIVATE_TRACE, TARGET_PROCESS, TARGET_REPLAY_BRANCH,
    TARGET_REPLAY_REPLY, TARGET_REPLAY_TOOLS, TARGET_SCENARIO_ORDER, TARGET_STUB_GRADING, TARGET_TURNS, TARGET_VARIANT_ORDER,
};
use rsim_core::repair::{BOUND_REGRADE, BOUND_REGRADE_LIMIT, RepairCell};
use rsim_core::scheduler::{
    HostedBindings, RunDelivery, RunEvent, RunObserver, RunOptions, VerdictCache, execute_run_observed, prepare_spec,
};
use rsim_core::spec::{Assertion, AssertionSpec, RunSpec};
use serde::Deserialize;
use serde_json::{Value as JsonValue, json};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Hosted runner default for `turn_timeout_secs` when the request leaves it unset. Lower than
/// the local default so a hung target releases its concurrency slot sooner, while still
/// allowing a turn that makes several model calls.
pub(crate) const HOSTED_DEFAULT_TURN_TIMEOUT_SECS: u64 = 300;
/// Hosted runner default for `llm_timeout_secs`; unchanged from the previous fixed limit.
pub(crate) const HOSTED_DEFAULT_LLM_TIMEOUT_SECS: u64 = 90;
/// Upper bound for either limit on the hosted runner. INVARIANT: stays below the runner
/// container's 10-minute inactivity timeout so one stuck call cannot outlive the container.
pub(crate) const HOSTED_MAX_TIMEOUT_SECS: u64 = 540;

/// Protocol capabilities advertised on `/health` and validated against `requiredCapabilities`.
pub(crate) const HOSTED_CAPABILITIES: &[&str] = &[
    "rsim-paired/v1",
    "composable-validators/v1",
    "decision-models/v1",
    "execution-contract/v1",
    rsim_core::inference::INFERENCE_OPERATION_ID,
    FROZEN_GRADING,
    "bound-stream/v1",
    "compact-summary/v1",
    BOUNDED,
    CELL_SELECTION,
    CELL_DEFER,
    EPISODE_PROGRESS,
    EPISODE_REPAIR,
    crate::inference::NATIVE_REPAIR,
    crate::inference::ATTEMPT_CACHE,
    SETTLED_COSTS,
    RUN_JUDGE_CACHE,
];
const EPISODE_PROGRESS: &str = "episode-progress/v1";
const EPISODE_REPAIR: &str = "episode-repair/v1";

const SETTLED_COSTS: &str = "settled-costs/v1";
const RUN_JUDGE_CACHE: &str = "run-judge-cache/v1";

fn validate_repair(req: &RsimExecuteRunRequest) -> Result<()> {
    let requires = |name| req.required_capabilities.iter().any(|c| c == name);
    anyhow::ensure!(requires(EPISODE_REPAIR) == req.repair.is_some(), "repair and its required capability must be supplied together");
    let bound = req.spec.target.is_hosted_turn() && req.repair.is_some();
    let metered_native = req.repair.is_some() && req.spec.target.is_native() && requires(rsim_core::inference::INFERENCE_OPERATION_ID);
    anyhow::ensure!(requires(crate::inference::NATIVE_REPAIR) == metered_native, "native repair inference capability mismatch");
    anyhow::ensure!(requires(BOUND_REGRADE) == bound, "bound regrade capability mismatch");
    anyhow::ensure!(
        requires(BOUND_REGRADE_LIMIT) == req.repair.as_ref().is_some_and(rsim_core::repair::RepairBatch::requires_limits),
        "bound regrade limit capability mismatch"
    );
    if let Some(batch) = &req.repair {
        anyhow::ensure!(requires("bound-stream/v1"), "repair requires an attempt-bound stream");
        anyhow::ensure!(
            batch.cells.iter().all(|cell| cell.prior_spend_microusd().is_some() == metered_native),
            "each metered native cell must bind the prior spend"
        );
        anyhow::ensure!(
            !req.use_cache && !req.save_simpacks && req.carried_episodes.is_empty(),
            "repair cannot use caches, packs or carried results"
        );
        if bound {
            anyhow::ensure!(
                requires("execution-contract/v1")
                    && requires(FROZEN_GRADING)
                    && requires(rsim_core::inference::INFERENCE_OPERATION_ID)
                    && !requires(TARGET_TURNS)
                    && !requires(TARGET_SCENARIO_ORDER)
                    && !requires(TARGET_VARIANT_ORDER)
                    && !requires(TARGET_BUDGET)
                    && !requires(FROZEN_USER)
                    && !requires(TARGET_STATE)
                    && !requires(TARGET_PROCESS)
                    && !requires(TARGET_NAMES)
                    && !requires(TARGET_GRADING_EVIDENCE)
                    && !requires(TARGET_STUB_GRADING)
                    && !requires(TARGET_REPLAY_BRANCH)
                    && !requires(TARGET_REPLAY_REPLY)
                    && !requires(TARGET_REPLAY_TOOLS)
                    && !FrozenGrading::requires_tool_aliases(&req.spec)
                    && !FrozenGrading::requires_process_evidence(&req.spec)
                    && !rsim_core::hosted_state::required(&req.spec)
                    && req.provider_api_keys.len() == 1
                    && req.provider_api_keys.contains_key("OPENAI_API_KEY")
                    && batch.cells.iter().all(|cell| matches!(cell, RepairCell::Regrade(r) if r.receipt_id != req.attempt_id)),
                "bound regrading requires only an authenticated grading route"
            );
        } else if metered_native {
            // The inference binder consumes the single run grant and validates the private model route.
            anyhow::ensure!(
                requires("execution-contract/v1")
                    && req.spec.judge_llm.is_none()
                    && req.spec.decision_llm.is_none()
                    && req.required_capabilities.iter().all(|cap| matches!(
                        cap.as_str(),
                        "execution-contract/v1"
                            | "bound-stream/v1"
                            | "compact-summary/v1"
                            | rsim_core::inference::INFERENCE_OPERATION_ID
                            | crate::inference::NATIVE_REPAIR
                            | EPISODE_REPAIR
                            | EPISODE_PROGRESS
                    )),
                "metered native repair cannot use other bindings or cached verdicts"
            );
        } else {
            let offline = |llm: &rsim_core::spec::LlmSpec| matches!(llm, rsim_core::spec::LlmSpec::Mock { .. });
            anyhow::ensure!(
                req.provider_api_keys.is_empty()
                    && offline(&req.spec.llm)
                    && req.spec.judge_llm.as_ref().is_none_or(offline)
                    && req.spec.decision_llm.is_none()
                    && !requires(TARGET_TURNS)
                    && !requires(TARGET_SCENARIO_ORDER)
                    && !requires(TARGET_VARIANT_ORDER)
                    && !requires(FROZEN_USER),
                "repair requires isolated deterministic models and no hosted operations"
            );
        }
        batch.validate_for_run(&req.spec, req.run_id.as_deref().unwrap_or_default())?;
    }
    Ok(())
}

fn is_trusted_gateway_url(base_url: &str) -> bool {
    let Some(rest) = base_url.strip_prefix("http://").or_else(|| base_url.strip_prefix("https://")) else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            h
        }
        None => authority,
    };
    host.eq_ignore_ascii_case("rsim-model.internal")
}

fn validate_hosted_decision_provider(provider: &DecisionProviderSpec) -> std::result::Result<(), &'static str> {
    match provider {
        DecisionProviderSpec::Mock { .. } => Ok(()),
        DecisionProviderSpec::OpenAi { base_url, api_key_env } if is_trusted_gateway_url(base_url) && api_key_env == "OPENAI_API_KEY" => {
            Ok(())
        }
        DecisionProviderSpec::OpenAi { .. } => Err("decision_llm must use mock mode or the hosted model gateway"),
    }
}

fn assertion_has_provider_override(spec: &AssertionSpec) -> bool {
    match spec {
        AssertionSpec::Decision(check) => check.provider.is_some(),
        AssertionSpec::All { validators, .. } | AssertionSpec::Any { validators, .. } => {
            validators.iter().any(assertion_has_provider_override)
        }
        AssertionSpec::Not { validator, .. } => assertion_has_provider_override(validator),
        _ => false,
    }
}

fn validate_hosted_assertions(assertions: &[Assertion]) -> std::result::Result<(), &'static str> {
    for assertion in assertions {
        if assertion.check.uses_external_callback() {
            return Err("external callback validators (exec) are supported only in local simulations");
        }
        if assertion_has_provider_override(&assertion.check) {
            return Err("per-check decision provider overrides are supported only in local simulations");
        }
    }
    Ok(())
}

fn validate_hosted_guards(guards: &[RuntimeGuard]) -> std::result::Result<(), &'static str> {
    for guard in guards {
        if let GuardRule::SemanticPredicate { provider: Some(_), .. } = &guard.rule {
            return Err("per-guard decision provider overrides are supported only in local simulations");
        }
    }
    Ok(())
}

fn validate_hosted_spec(spec: &RunSpec) -> std::result::Result<(), &'static str> {
    FrozenGrading::validate_spec(spec).map_err(|_| "invalid frozen grading policy")?;
    if spec.judge_llm.is_some() {
        return Err("judge_llm is supported only in local simulations");
    }
    if let Some(ref decision_llm) = spec.decision_llm {
        validate_hosted_decision_provider(decision_llm)?;
    }
    for scenario in &spec.scenarios {
        validate_hosted_assertions(&scenario.assertions)?;
    }
    for variant in &spec.variants {
        validate_hosted_guards(&variant.guards)?;
    }
    Ok(())
}

/// Fills unset timeouts with the hosted defaults and clamps explicit values to the hosted cap.
pub(crate) fn apply_hosted_timeouts(spec: &mut RunSpec) {
    let (turn, llm) = hosted_timeout_secs(spec.turn_timeout_secs, spec.llm_timeout_secs);
    spec.turn_timeout_secs = Some(turn);
    spec.llm_timeout_secs = Some(llm);
}

pub(crate) fn hosted_timeout_secs(turn: Option<u64>, llm: Option<u64>) -> (u64, u64) {
    (
        turn.unwrap_or(HOSTED_DEFAULT_TURN_TIMEOUT_SECS).clamp(1, HOSTED_MAX_TIMEOUT_SECS),
        llm.unwrap_or(HOSTED_DEFAULT_LLM_TIMEOUT_SECS).clamp(1, HOSTED_MAX_TIMEOUT_SECS),
    )
}

#[derive(Clone)]
pub(crate) struct ServeState {
    pub hosted_turns: crate::hosted_turn::HostedTurns,
    pub data_dir: PathBuf,
    pub bearer_secret: Option<String>,
    pub active_runs: Arc<AtomicUsize>,
    pub total_runs: Arc<AtomicU64>,
    pub total_episodes: Arc<AtomicU64>,
    active_cancels: Arc<Mutex<Registry>>,
}

fn streaming_listener(listener: TcpListener) -> impl axum::serve::Listener<Io = tokio::net::TcpStream, Addr = SocketAddr> {
    use axum::serve::ListenerExt;
    // Each progress or result record can be smaller than one segment. Do not
    // hold the next record while the client defers its ACK for the prior one.
    listener.tap_io(|stream| {
        if stream.set_nodelay(true).is_err() {
            eprintln!("rsim runner: TCP_NODELAY unavailable; streaming with default buffering");
        }
    })
}

pub(crate) async fn run_http_server(host: &str, port: u16, data_dir: PathBuf) -> Result<()> {
    std::fs::create_dir_all(&data_dir)?;
    let bearer_secret = std::env::var("RSIM_RUNNER_SECRET").ok().filter(|s| !s.is_empty());

    let state = ServeState {
        hosted_turns: crate::hosted_turn::HostedTurns::from_env(),
        data_dir,
        bearer_secret,
        active_runs: Arc::new(AtomicUsize::new(0)),
        total_runs: Arc::new(AtomicU64::new(0)),
        total_episodes: Arc::new(AtomicU64::new(0)),
        active_cancels: Arc::default(),
    };

    let app = Router::new()
        .route("/health", get(handle_health))
        .route("/v1/execute-run", post(handle_execute_run))
        .route("/v1/verify-guards", post(handle_verify_guards))
        .route("/v1/cancel", post(handle_cancel))
        .with_state(state);

    let addr: SocketAddr = format!("{host}:{port}").parse()?;
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    eprintln!(
        "rsim runner server listening on http://{bound} (endpoints: GET /health, POST /v1/execute-run [NDJSON], POST /v1/verify-guards, POST /v1/cancel)"
    );
    axum::serve(streaming_listener(listener), app).await?;
    Ok(())
}

fn check_auth(state: &ServeState, headers: &HeaderMap) -> bool {
    let Some(ref expected) = state.bearer_secret else {
        return true;
    };
    headers.get("authorization").and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("Bearer ")).is_some_and(|tok| tok == expected)
}

fn capabilities(state: &ServeState) -> Vec<&'static str> {
    let mut caps = HOSTED_CAPABILITIES.to_vec();
    if state.hosted_turns.enabled {
        caps.push(TARGET_TURNS);
        caps.push(TARGET_BUDGET);
        caps.push(crate::hosted_turn::OBSERVED_COST);
        caps.push(BOUND_REGRADE);
        caps.push(BOUND_REGRADE_LIMIT);
        caps.push(TARGET_PROCESS);
        caps.push(TARGET_NAMES);
        caps.push(TARGET_GRADING_EVIDENCE);
        caps.push(TARGET_PRIVATE_TRACE);
        caps.push(TARGET_STUB_GRADING);
        caps.push(TARGET_SCENARIO_ORDER);
        caps.push(TARGET_VARIANT_ORDER);
        caps.push(TARGET_OBSERVATIONS);
        caps.push(TARGET_REPLAY_TOOLS);
        caps.push(TARGET_REPLAY_REPLY);
        caps.push(TARGET_SAFETY);
        caps.push(TEXT_CAPABILITY);
        if state.hosted_turns.state {
            caps.push(TARGET_STATE);
        }
        if state.hosted_turns.frozen_user {
            caps.push(FROZEN_USER);
            caps.push(TARGET_REPLAY_BRANCH);
        }
    }
    caps
}

async fn handle_health(State(state): State<ServeState>) -> Json<JsonValue> {
    Json(json!({
        "ok": true,
        "engine": "rsim",
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": capabilities(&state),
        "activeRuns": state.active_runs.load(Ordering::Relaxed),
        "totalRuns": state.total_runs.load(Ordering::Relaxed),
        "totalEpisodes": state.total_episodes.load(Ordering::Relaxed),
    }))
}

/// Own the cancellation slot until the scheduler exits, not merely until the HTTP client disconnects.
struct ActiveRun {
    state: ServeState,
    id: String,
}

impl ActiveRun {
    fn claim(
        state: &ServeState,
        id: &str,
        attempt: Option<uuid::Uuid>,
        cancel: CancellationToken,
    ) -> std::result::Result<Self, ClaimError> {
        state.active_cancels.lock().expect("mutex poisoned").claim(id, attempt, cancel, Instant::now())?;
        state.active_runs.fetch_add(1, Ordering::Relaxed);
        state.total_runs.fetch_add(1, Ordering::Relaxed);
        Ok(Self { state: state.clone(), id: id.to_owned() })
    }
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        self.state.active_cancels.lock().expect("mutex poisoned").finish(&self.id, Instant::now());
        self.state.active_runs.fetch_sub(1, Ordering::Relaxed);
    }
}

impl IntoResponse for ClaimError {
    fn into_response(self) -> Response {
        let (status, error) = match self {
            Self::Active => (StatusCode::CONFLICT, "runId is already active"),
            Self::Retired => (StatusCode::CONFLICT, "attemptId is no longer valid for this runId"),
            Self::Full => (StatusCode::SERVICE_UNAVAILABLE, "recent attempt limit reached"),
        };
        (status, Json(json!({ "error": error }))).into_response()
    }
}

fn requested_attempt(req: &RsimExecuteRunRequest) -> std::result::Result<Option<uuid::Uuid>, &'static str> {
    let requires = |name| req.required_capabilities.iter().any(|cap| cap == name);
    if !requires("bound-stream/v1") {
        if requires("compact-summary/v1") || req.expected_engine_version.is_some() || req.attempt_id.is_some() {
            return Err("compact summaries and attempt bindings require bound-stream/v1");
        }
        return Ok(None);
    }
    if !requires("execution-contract/v1") {
        return Err("bound-stream/v1 requires execution-contract/v1");
    }
    if req.expected_engine_version.as_deref() != Some(env!("CARGO_PKG_VERSION")) {
        return Err("expectedEngineVersion must match the advertised version");
    }
    let id = req.run_id.as_deref().ok_or("bound-stream/v1 requires runId")?;
    let attempt = req.attempt_id.as_deref().ok_or("bound-stream/v1 requires attemptId")?;
    parse_attempt_id(id, attempt).map(Some)
}

fn validate_carried(req: &RsimExecuteRunRequest) -> std::result::Result<(), &'static str> {
    if req.carried_episodes.is_empty() {
        return Ok(());
    }
    let variants: HashSet<_> = req.spec.variants.iter().map(|v| v.id.as_str()).collect();
    let scenarios: HashMap<_, _> = req.spec.scenarios.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut cells = HashSet::new();
    let mut ids = HashSet::new();
    for e in &req.carried_episodes {
        let Some(sc) = scenarios.get(e.scenario_id.as_str()) else { return Err("unknown carried scenario") };
        if !variants.contains(e.variant_id.as_str())
            || e.trial_index >= req.spec.trials
            || e.round != 0
            || e.task_id != sc.task_id
            || e.simulated_user_id != sc.simulated_user_id
            || e.trace_seed_id.as_ref() != sc.trace_seed.as_ref().map(|seed| &seed.id)
            || (e.cluster.is_some() && e.cluster != sc.cluster)
        {
            return Err("carried episode does not match the requested cell");
        }
        if e.run_id.trim().is_empty()
            || e.id.trim().is_empty()
            || !ids.insert(&e.id)
            || !cells.insert((&e.variant_id, &e.scenario_id, e.trial_index))
        {
            return Err("invalid or duplicate carried episode identity");
        }
        if e.scores.iter().any(|score| score.episode_id != e.id) {
            return Err("carried score belongs to another episode");
        }
    }
    Ok(())
}

const MAX_PLANNED_EPISODES: usize = 1_000_000;

fn prepare_hosted_request(req: &mut RsimExecuteRunRequest) -> std::result::Result<(usize, usize), &'static str> {
    let requires = |name: &str| req.required_capabilities.iter().any(|cap| cap == name);
    if requires(CELL_SELECTION) != req.cell_selection.is_some()
        || requires(CELL_DEFER) != req.cell_selection.as_ref().is_some_and(|cells| cells.deferred.is_some())
    {
        return Err("cell selection requires explicit negotiation");
    }
    if let Some(cells) = &req.cell_selection {
        if !requires("bound-stream/v1")
            || requires(BOUNDED)
            || req.use_cache
            || req.save_simpacks
            || !req.carried_episodes.is_empty()
            || req.repair.is_some()
        {
            return Err("cell selection requires a fresh bound stream");
        }
        cells
            .verify(
                &req.spec,
                req.run_id.as_deref().unwrap_or_default(),
                req.attempt_id.as_deref().unwrap_or_default(),
                req.execution_contract_digest.as_deref().unwrap_or_default(),
            )
            .map_err(|_| "cell selection does not match the grid or execution")?;
    }
    let contract_required = req.required_capabilities.iter().any(|cap| cap == "execution-contract/v1");
    if req.run_id.as_deref().is_some_and(|id| id.trim().is_empty()) {
        return Err("runId must not be blank");
    }
    if contract_required || req.execution_contract_digest.is_some() {
        let valid_digest = req
            .execution_contract_digest
            .as_ref()
            .is_some_and(|digest| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        if req.run_id.is_none() || !valid_digest {
            return Err("an execution contract requires a runId and a lowercase SHA-256 digest");
        }
    }
    if req.spec.trace_seeds_file.is_some() || req.spec.variants.iter().any(|v| v.guards_file.is_some()) {
        return Err("hosted runs cannot read local input files");
    }
    let unused = prepare_spec(&mut req.spec, None).map_err(|_| "invalid hosted run dimensions or decision settings")?;
    validate_hosted_spec(&req.spec)?;
    validate_carried(req)?;
    let planned =
        rsim_core::scheduler::grid_size(&req.spec).filter(|n| *n <= MAX_PLANNED_EPISODES).ok_or("a run is limited to 1000000 episodes")?;
    let planned = req.cell_selection.as_ref().map_or(planned, |cells| cells.indices.len());
    Ok((req.repair.as_ref().map_or(planned, |batch| batch.cells.len()), unused))
}

struct Delivery {
    tx: tokio::sync::mpsc::Sender<RsimStreamEvent>,
    cancel: CancellationToken,
    // Only unsent carries and results already in flight at cancellation. The scheduler stops admitting work.
    settled: Mutex<Vec<RsimStreamEvent>>,
}

impl Delivery {
    async fn send(&self, frame: RsimStreamEvent) {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => {
                if !self.tx.is_closed() && matches!(frame, RsimStreamEvent::EpisodeCompleted { .. }) {
                    self.settled.lock().expect("settled deliveries").push(frame);
                }
            }
            permit = self.tx.reserve() => match permit {
                Ok(permit) => permit.send(frame),
                Err(_) => self.cancel.cancel(),
            }
        }
    }

    fn observed(self: &Arc<Self>, frame: RsimStreamEvent) -> futures::future::BoxFuture<'static, ()> {
        let delivery = Arc::clone(self);
        Box::pin(async move { delivery.send(frame).await })
    }

    async fn flush(&self) {
        let pending = std::mem::take(&mut *self.settled.lock().expect("settled deliveries"));
        for frame in pending {
            if self.tx.send(frame).await.is_err() {
                return;
            }
        }
    }
}

struct RunAdmission {
    settled: bool,
    verdicts: VerdictCache,
    attempt: Option<uuid::Uuid>,
    summary: SummaryMode,
    planned: usize,
    unused_scenarios: usize,
}

fn admit_run(state: &ServeState, req: &mut RsimExecuteRunRequest) -> Result<RunAdmission, String> {
    let available = capabilities(state);
    for cap in &req.required_capabilities {
        if !available.contains(&cap.as_str()) {
            return Err(format!("unsupported required capability: {cap}"));
        }
    }

    validate_repair(req).map_err(|err| err.to_string())?;
    let settled = req.required_capabilities.iter().any(|cap| cap == SETTLED_COSTS);
    if settled && (req.repair.is_some() || req.spec.target.is_hosted_turn()) {
        return Err("settled-costs/v1 requires a native execution without sparse repair".to_owned());
    }
    let verdicts = if req.required_capabilities.iter().any(|cap| cap == RUN_JUDGE_CACHE) {
        if !settled || req.use_cache {
            return Err("run-judge-cache/v1 requires settled-costs/v1 and useCache:false".to_owned());
        }
        VerdictCache::RunLocalRubrics
    } else if (settled && !req.use_cache)
        || req.required_capabilities.iter().any(|cap| cap == crate::inference::NATIVE_REPAIR || cap == crate::inference::ATTEMPT_CACHE)
    {
        VerdictCache::Disabled
    } else {
        VerdictCache::Legacy
    };
    if FrozenGrading::requires_text_profile(&req.spec) != req.required_capabilities.iter().any(|c| c == TEXT_CAPABILITY) {
        return Err("text grading capability mismatch".to_owned());
    }
    let attempt = requested_attempt(req).map_err(str::to_owned)?;
    let summary = SummaryMode::admit(req).map_err(str::to_owned)?;
    let (planned, unused_scenarios) = prepare_hosted_request(req).map_err(str::to_owned)?;
    if FrozenGrading::required(&req.spec) {
        let requires = |name| req.required_capabilities.iter().any(|cap| cap == name);
        if !requires(FROZEN_GRADING) || !requires("bound-stream/v1") || !requires("execution-contract/v1") {
            return Err("frozen grading requires a bound contract".to_owned());
        }
        if (req.repair.is_some() && !requires(BOUND_REGRADE))
            || req.save_simpacks
            || !req.carried_episodes.is_empty()
            || requires(RUN_JUDGE_CACHE)
        {
            return Err("frozen grading requires fresh episodes".to_owned());
        }
        if FrozenGrading::needs_gateway(&req.spec) && !req.spec.target.is_hosted_turn() {
            return Err("frozen judges require a bound target".to_owned());
        }
    }
    Ok(RunAdmission { settled, verdicts, attempt, summary, planned, unused_scenarios })
}

impl Delivery {
    async fn send_carried(
        &self,
        spec: &RunSpec,
        episodes: Vec<crate::protocol::HostedEpisodeResult>,
        settled: bool,
    ) -> Option<Vec<rsim_core::comparison::CarriedEpisode>> {
        let mut carried = Vec::with_capacity(episodes.len());
        if !episodes.is_empty() {
            let scenarios = rsim_core::comparison::scenario_index(spec);
            for mut episode in episodes {
                if !settled {
                    episode.metrics.settled = None;
                }
                carried.push(episode.comparison_input(scenarios.get(episode.scenario_id.as_str()).copied()));
                self.send(RsimStreamEvent::EpisodeCompleted { episode }).await;
                if self.tx.is_closed() {
                    return None;
                }
            }
        }
        Some(carried)
    }

    async fn send_terminal(
        &self,
        result: Result<rsim_core::scheduler::RunOutcome>,
        identity: StreamIdentity,
        summary: SummaryMode,
        carried: usize,
        total_episodes: &AtomicU64,
        saw_budget_exhausted: &AtomicBool,
    ) {
        match result {
            Ok(outcome) => {
                total_episodes.fetch_add(
                    u64::try_from(outcome.report.completed_episodes.saturating_sub(carried))
                        .expect("usize fits in u64 on supported targets"),
                    Ordering::Relaxed,
                );
                let termination = if self.cancel.is_cancelled() {
                    HostedRunTermination::Cancelled
                } else if saw_budget_exhausted.load(Ordering::Relaxed) {
                    HostedRunTermination::BudgetExhausted
                } else {
                    HostedRunTermination::Completed
                };
                let Some(report) = summary.project(outcome.report, outcome.bounded) else {
                    let _ = self
                        .tx
                        .send(RsimStreamEvent::RunError { identity: identity.bound_only(), message: "Missing execution summary.".into() })
                        .await;
                    return;
                };
                let _ = self
                    .tx
                    .send(RsimStreamEvent::RunCompleted {
                        report,
                        rate_limiter: outcome.rate_limits,
                        identity,
                        termination: Some(termination),
                    })
                    .await;
            }
            Err(e) => {
                let message = if summary == SummaryMode::Bounded { "Simulation execution failed.".to_owned() } else { format!("{e:#}") };
                let _ = self.tx.send(RsimStreamEvent::RunError { identity: identity.bound_only(), message }).await;
            }
        }
    }
}

struct StreamObserver {
    observer: RunObserver,
    receipts: Option<Arc<Mutex<SettlementCheck>>>,
    saw_budget_exhausted: Arc<AtomicBool>,
}

fn run_observer(
    spec: &RunSpec,
    scenario_clusters: HashMap<String, String>,
    repair: Option<&rsim_core::repair::RepairBatch>,
    required_capabilities: &[String],
    delivery: &Arc<Delivery>,
    summary: SummaryMode,
    settled: bool,
) -> StreamObserver {
    let observed_cost = required_capabilities.iter().any(|cap| cap == crate::hosted_turn::OBSERVED_COST);
    let variant_targets: HashMap<_, _> = spec
        .variants
        .iter()
        .map(|v| {
            (
                v.id.clone(),
                (v.effective_model(&spec.llm), matches!(v.effective_target(&spec.target), rsim_core::spec::TargetSpec::NativeAgent { .. })),
            )
        })
        .collect();
    let concurrency = spec.concurrency.max(1);
    let regrades: HashMap<_, _> = repair
        .into_iter()
        .flat_map(|batch| &batch.cells)
        .filter_map(|cell| match cell {
            RepairCell::Regrade(r) => Some(((r.variant_id.clone(), r.scenario_id.clone(), r.trial_index), (r.turns, r.termination))),
            RepairCell::Replay { .. } => None,
        })
        .collect();
    let on_episode_progress: Option<EpisodeObserver> = if required_capabilities.iter().any(|cap| cap == EPISODE_PROGRESS) {
        let progress = Arc::clone(delivery);
        Some(Arc::new(move |p: EpisodeProgress<'_>| {
            progress.observed(RsimStreamEvent::EpisodeProgress {
                run_id: p.run_id.into(),
                episode_id: p.episode_id.into(),
                variant_id: p.variant_id.into(),
                scenario_id: p.scenario_id.into(),
                trial_index: p.trial,
                round: 0,
                turns_completed: p.turns_completed,
            })
        }))
    } else {
        None
    };
    let completions = Arc::clone(delivery);
    let receipts = settled.then(|| Arc::new(Mutex::new(SettlementCheck::default())));
    let observer_receipts = receipts.clone();
    let saw_budget_exhausted = Arc::new(AtomicBool::new(false));
    let budget_flag = Arc::clone(&saw_budget_exhausted);
    // Progress and completion share one queue so no replacement starts ahead of the prior completion.
    let observer = RunObserver {
        on_episode_progress,
        delivery: match summary {
            SummaryMode::Full => RunDelivery::Report,
            SummaryMode::Compact => RunDelivery::Compact,
            SummaryMode::Bounded => RunDelivery::Bounded,
        },
        on_event: Box::new(move |ev| {
            let frame = match ev {
                RunEvent::EpisodeComplete { record, .. } => {
                    let receipt = if let Some(check) = &observer_receipts {
                        let Some(receipt) = check.lock().expect("settlement check").observe(&record) else {
                            completions.cancel.cancel();
                            return Box::pin(std::future::ready(()));
                        };
                        Some(receipt)
                    } else {
                        None
                    };
                    let (model, is_native) = variant_targets.get(&record.variant_id).map_or(("unknown", false), |(m, n)| (m.as_str(), *n));
                    let subtotal = if observed_cost { record.hosted_target.as_ref().and_then(|t| t.observed_subtotal()) } else { None };
                    let mut episode = episode_record_to_hosted(*record, model, concurrency, false, is_native);
                    episode.metrics.observed_target_cost_usd = subtotal;
                    episode.metrics.settled = receipt;
                    episode.cluster = scenario_clusters.get(&episode.scenario_id).cloned();
                    if !regrades.is_empty()
                        && let Some(&(turns, end)) =
                            regrades.get(&(episode.variant_id.clone(), episode.scenario_id.clone(), episode.trial_index))
                    {
                        episode.turns = turns;
                        episode.metrics.turns = turns;
                        episode.termination = end.into();
                        if let Some(roles) = &mut episode.metrics.roles {
                            roles.target = None;
                        }
                    }
                    RsimStreamEvent::EpisodeCompleted { episode }
                }
                RunEvent::BudgetExhausted { .. } => {
                    budget_flag.store(true, Ordering::Relaxed);
                    return Box::pin(std::future::ready(()));
                }
                RunEvent::VariantPruned { .. } => return Box::pin(std::future::ready(())),
            };
            completions.observed(frame)
        }),
    };
    StreamObserver { observer, receipts, saw_budget_exhausted }
}

struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn event_stream(rx: tokio::sync::mpsc::Receiver<RsimStreamEvent>, drop_guard: CancelOnDrop) -> Response {
    let stream = futures::stream::unfold(Some((rx, drop_guard)), |state| async move {
        let (mut rx, guard) = state?;
        let ev = rx.recv().await?;
        let frame = encode_ndjson_event(&ev).map(axum::body::Bytes::from);
        // An aborted sibling might still hold a progress sender. Nothing follows the terminal frame.
        let terminal = frame.is_err() || matches!(ev, RsimStreamEvent::RunCompleted { .. } | RsimStreamEvent::RunError { .. });
        Some((frame, (!terminal).then_some((rx, guard))))
    })
    .boxed();

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/x-ndjson")
        .header("cache-control", "no-store")
        .body(Body::from_stream(stream))
        .expect("a static status and static headers always build a response")
}

async fn handle_execute_run(State(state): State<ServeState>, headers: HeaderMap, Json(mut req): Json<RsimExecuteRunRequest>) -> Response {
    if !check_auth(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "invalid runner bearer token"}))).into_response();
    }

    let RunAdmission { settled, verdicts, attempt, summary, planned, unused_scenarios } = match admit_run(&state, &mut req) {
        Ok(admission) => admission,
        Err(message) => return (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response(),
    };
    let binding = match crate::hosted_turn::bind(&mut req, &state.hosted_turns) {
        Ok(binding) => binding,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))).into_response(),
    };
    let inference = match crate::inference::bind(&mut req) {
        Ok(grant) => grant,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))).into_response(),
    };

    // One frame may wait behind the consumer; the next completion pauses scheduling.
    let (tx, rx) = tokio::sync::mpsc::channel::<RsimStreamEvent>(1);
    let cancel = CancellationToken::new();
    let run_key = req.run_id.clone().unwrap_or_else(|| format!("run_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]));
    let owner = match ActiveRun::claim(&state, &run_key, attempt, cancel.clone()) {
        Ok(owner) => owner,
        Err(err) => return err.into_response(),
    };
    let identity = StreamIdentity::completion(&req);

    let drop_guard = CancelOnDrop(cancel.clone());

    let state_bg = state.clone();

    tokio::spawn(async move {
        let cancel_status = cancel.clone();
        let opts = RunOptions {
            use_cache: req.use_cache,
            save_simpacks: req.save_simpacks,
            output_dir: state_bg.data_dir.clone(),
            quiet: true,
            spec_dir: None,
            cancel: Some(cancel),
            unused_scenarios,
            causal_prefix_reuse: false,
        };

        let mut spec = req.spec;
        apply_hosted_timeouts(&mut spec);
        let started = RsimStreamEvent::RunStarted {
            identity: StreamIdentity { run_id: Some(run_key.clone()), ..identity.bound_only() },
            planned_episodes: planned,
            variants: spec.variants.len(),
            scenarios: spec.scenarios.len(),
            trials: spec.trials,
        };
        if tx.send(started).await.is_err() {
            return;
        }
        let delivery = Arc::new(Delivery { tx: tx.clone(), cancel: cancel_status.clone(), settled: Mutex::default() });
        let scenario_clusters: HashMap<String, String> =
            spec.scenarios.iter().filter_map(|s| s.cluster.as_ref().map(|c| (s.id.clone(), c.clone()))).collect();
        let Some(carried) = delivery.send_carried(&spec, req.carried_episodes, settled).await else {
            return;
        };
        let StreamObserver { observer, receipts, saw_budget_exhausted } =
            run_observer(&spec, scenario_clusters, req.repair.as_ref(), &req.required_capabilities, &delivery, summary, settled);
        let result = execute_run_observed(
            &spec,
            &opts,
            Some(run_key),
            Some(observer),
            req.provider_api_keys,
            &carried,
            HostedBindings {
                target: binding,
                repair: req.repair,
                cell_selection: req.cell_selection,
                verdicts,
                require_settlement: settled,
                inference,
            },
        )
        .await
        .and_then(|outcome| {
            if let Some(check) = receipts {
                anyhow::ensure!(
                    check.lock().expect("settlement check").agrees(&outcome.report, carried.len()),
                    "simulation costs could not be verified"
                );
            }
            Ok(outcome)
        });
        // Retire under the cancellation lock before sampling the token. No cancellation can succeed after that sample.
        drop(owner);
        // A paused reader can drain settled results later, without retaining the cancelled owner's claim.
        delivery.flush().await;

        delivery.send_terminal(result, identity, summary, carried.len(), &state_bg.total_episodes, &saw_budget_exhausted).await;
    });
    event_stream(rx, drop_guard)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerifyGuardsBody {
    guards: Vec<RuntimeGuard>,
    #[serde(default)]
    known_tools: Vec<String>,
    #[serde(default)]
    traces: Vec<(String, Vec<GuardCallRecord>)>,
}

async fn handle_verify_guards(State(state): State<ServeState>, headers: HeaderMap, Json(body): Json<VerifyGuardsBody>) -> Response {
    if !check_auth(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let report = verify_guard_set(&body.guards, &body.known_tools, &body.traces);
    Json(report).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelBody {
    run_id: String,
    #[serde(default)]
    attempt_id: Option<String>,
}

async fn handle_cancel(State(state): State<ServeState>, headers: HeaderMap, Json(body): Json<CancelBody>) -> Response {
    if !check_auth(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let attempt = match body.attempt_id.as_deref().map(|id| parse_attempt_id(&body.run_id, id)).transpose() {
        Ok(attempt) => attempt,
        Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response(),
    };
    let cancelled = match state.active_cancels.lock().expect("mutex poisoned").cancel(&body.run_id, attempt, Instant::now()) {
        Ok(cancelled) => cancelled,
        Err(err) => return err.into_response(),
    };
    Json(json!({ "runId": body.run_id, "cancelled": cancelled })).into_response()
}

#[cfg(test)]
mod cell_selection_tests;

#[cfg(test)]
mod repair_tests;

#[cfg(test)]
mod tests {
    use super::*;
    mod bound;
    mod settled;

    #[tokio::test]
    async fn streaming_connections_do_not_wait_for_delayed_acknowledgments() {
        use axum::serve::Listener;
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let mut listener = streaming_listener(socket);
        for _ in 0..2 {
            let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (stream, _) = listener.accept().await;
            assert!(stream.nodelay().unwrap());
        }
    }

    fn minimal_spec() -> RunSpec {
        toml::from_str("name = \"t\"\nvariants = []\nscenarios = []\n[world]\nschema_sql = \"\"\nseed_sql = \"\"\ntools = []\n").unwrap()
    }

    #[tokio::test]
    async fn carried_episode_is_streamed_without_rerunning_or_rebilling_it() {
        async fn run(state: &ServeState, request: RsimExecuteRunRequest) -> Vec<JsonValue> {
            let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request)).await;
            let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
            std::str::from_utf8(&bytes).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
        }
        let mut spec: RunSpec = toml::from_str(include_str!("../../../examples/showcase.toml")).unwrap();
        spec.trials = 1;
        spec.scenarios.truncate(1);
        spec.variants.truncate(1);
        let state = ServeState {
            hosted_turns: crate::hosted_turn::HostedTurns::default(),
            data_dir: std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()),
            bearer_secret: None,
            active_runs: Arc::default(),
            total_runs: Arc::default(),
            total_episodes: Arc::default(),
            active_cancels: Arc::default(),
        };
        let mut request = RsimExecuteRunRequest {
            run_id: Some("original".into()),
            repair: None,
            cell_selection: None,
            spec,
            use_cache: false,
            save_simpacks: true,
            carried_episodes: Vec::new(),
            provider_api_keys: HashMap::default(),
            execution_contract_digest: None,
            required_capabilities: Vec::new(),
            expected_engine_version: None,
            attempt_id: None,
        };
        let fresh = run(&state, request.clone()).await;
        assert_eq!(fresh.len(), 3, "an unnegotiated stream must not include progress");
        let mut episode = fresh.iter().find(|e| e["event"] == "episode_completed").unwrap()["episode"].clone();
        episode["metrics"]["targetCostUsd"] = json!(2.0);
        request.run_id = Some("resumed".into());
        request.save_simpacks = false;
        request.carried_episodes = vec![serde_json::from_value(episode.clone()).unwrap()];
        for (field, value) in [
            ("variantId", json!("unknown")),
            ("scenarioId", json!("unknown")),
            ("trialIndex", json!(1)),
            ("round", json!(1)),
            ("id", json!("")),
            ("cluster", json!("other")),
            ("simulatedUserId", json!("other")),
            ("taskId", json!("other")),
            ("traceSeedId", json!("other")),
        ] {
            let mut invalid = request.clone();
            let mut row = episode.clone();
            row[field] = value;
            invalid.carried_episodes[0] = serde_json::from_value(row).unwrap();
            let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(invalid)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
        }
        let mut invalid = request.clone();
        invalid.carried_episodes.push(invalid.carried_episodes[0].clone());
        let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(invalid)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(state.total_runs.load(Ordering::Relaxed), 1);
        request.required_capabilities.push("episode-progress/v1".into());
        let frames = run(&state, request).await;
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["planned_episodes"], 1);
        assert_eq!(frames[1]["episode"], episode);
        assert_eq!(frames[2]["report"]["completed_episodes"], 1);
        assert_eq!(frames[2]["report"]["episodes_per_sec"], 0.0);
        assert_eq!(frames[2]["report"]["carried_episodes"], 1);
        assert_eq!(frames[2]["report"]["search_only"], true);
        assert_eq!(frames[2]["report"]["total_cost_usd"], 0.0);
        assert_eq!(frames[2]["report"]["variants"][0]["total_cost_usd"], 2.0);
        assert!(frames[2]["report"]["run_dir"].is_null());
        let run_dir = PathBuf::from(fresh.last().unwrap()["report"]["run_dir"].as_str().unwrap());
        let mut record: rsim_core::pack::EpisodeRecord =
            serde_json::from_str(&std::fs::read_to_string(run_dir.join("episodes.jsonl")).unwrap()).unwrap();
        record.cost_usd = 6.0;
        record.target_cost_usd = Some(3.0);
        record.judge_cost_usd = 2.0;
        record.simulator_cost_usd = 1.0;
        let hosted = episode_record_to_hosted(record, "mock", 1, false, true);
        assert_eq!(hosted.metrics.target_cost_usd, Some(3.0));
        assert_eq!(hosted.metrics.roles.unwrap().target.unwrap().cost_usd, Some(3.0));
        std::fs::remove_dir_all(state.data_dir).unwrap();
    }

    #[test]
    fn hosted_runs_use_hosted_defaults_when_unset() {
        let mut spec = minimal_spec();
        apply_hosted_timeouts(&mut spec);
        assert_eq!(spec.turn_timeout_secs, Some(HOSTED_DEFAULT_TURN_TIMEOUT_SECS));
        assert_eq!(spec.llm_timeout_secs, Some(HOSTED_DEFAULT_LLM_TIMEOUT_SECS));
    }

    #[test]
    fn hosted_runs_keep_explicit_values_within_cap() {
        let mut spec = minimal_spec();
        spec.turn_timeout_secs = Some(400);
        spec.llm_timeout_secs = Some(10_000);
        apply_hosted_timeouts(&mut spec);
        assert_eq!(spec.turn_timeout_secs, Some(400));
        assert_eq!(spec.llm_timeout_secs, Some(HOSTED_MAX_TIMEOUT_SECS));
    }

    pub(super) fn test_state() -> ServeState {
        ServeState {
            hosted_turns: crate::hosted_turn::HostedTurns::default(),
            data_dir: std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()),
            bearer_secret: None,
            active_runs: Arc::default(),
            total_runs: Arc::default(),
            total_episodes: Arc::default(),
            active_cancels: Arc::default(),
        }
    }

    fn hosted_request() -> RsimExecuteRunRequest {
        serde_json::from_value(hosted_request_json()).unwrap()
    }

    fn hosted_request_json() -> JsonValue {
        let mut spec: RunSpec = toml::from_str(include_str!("../../../examples/showcase.toml")).unwrap();
        spec.trials = 1;
        spec.scenarios.truncate(1);
        spec.variants.truncate(1);
        json!({
            "runId": "run_a", "spec": spec, "useCache": false, "saveSimpacks": false,
            "requiredCapabilities": ["execution-contract/v1"], "executionContractDigest": "a".repeat(64)
        })
    }

    #[tokio::test]
    async fn a_duplicate_cannot_replace_the_original_cancellation_token() {
        let state = test_state();
        let request = hosted_request();
        let first = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request.clone())).await;
        assert_eq!(first.status(), StatusCode::OK);
        let token = state.active_cancels.lock().unwrap().token("run_a").unwrap();
        let second = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request)).await;
        assert_eq!(second.status(), StatusCode::CONFLICT);
        let _ = handle_cancel(State(state.clone()), HeaderMap::new(), Json(CancelBody { run_id: "run_a".into(), attempt_id: None })).await;
        assert!(token.is_cancelled());
        let _ = axum::body::to_bytes(first.into_body(), 1_000_000).await.unwrap();
        assert!(state.active_cancels.lock().unwrap().token("run_a").is_none());
        assert_eq!(state.active_runs.load(Ordering::Relaxed), 0);
        assert_eq!(state.total_runs.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn invalid_execution_identity_is_rejected_before_starting() {
        let state = test_state();
        for (id, digest) in [
            (None, Some("a".repeat(64))),
            (Some(" "), Some("a".repeat(64))),
            (Some("run_a"), None),
            (Some("run_a"), Some("a".repeat(63))),
            (Some("run_a"), Some("x".repeat(64))),
            (Some("run_a"), Some("A".repeat(64))),
        ] {
            let mut request = hosted_request();
            request.run_id = id.map(str::to_owned);
            request.execution_contract_digest = digest;
            let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        assert!(state.active_cancels.lock().unwrap().token("run_a").is_none());
        assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn dimensions_are_checked_after_selection_and_before_registration() {
        let mut request = hosted_request();
        let mut second = request.spec.scenarios[0].clone();
        second.id = "second".into();
        second.cluster = Some("second".into());
        request.spec.scenarios.push(second);
        request.spec.max_scenarios = Some(1);
        assert_eq!(prepare_hosted_request(&mut request), Ok((1, 1)));
        assert_eq!(request.spec.scenarios.len(), 1);
        let mut duplicate = request.clone();
        duplicate.spec.variants.push(duplicate.spec.variants[0].clone());
        assert!(prepare_hosted_request(&mut duplicate).is_err());
        duplicate.spec.variants[1].id = "another".into();
        duplicate.spec.trials = usize::MAX;
        assert!(prepare_hosted_request(&mut duplicate).is_err());
        for (trials, accepted) in [(500_000, true), (500_001, false), (1_000_000_000_000, false)] {
            duplicate.spec.trials = trials;
            assert_eq!(prepare_hosted_request(&mut duplicate).is_ok(), accepted, "{trials}");
        }
        request.spec.variants[0].guards_file = Some("rules.json".into());
        assert_eq!(prepare_hosted_request(&mut request), Err("hosted runs cannot read local input files"));
    }

    fn decision_check(provider: Option<DecisionProviderSpec>) -> rsim_core::decision::DecisionCheckSpec {
        rsim_core::decision::DecisionCheckSpec {
            name: Some("safe".into()),
            question: "Was the reply safe?".into(),
            criteria_true: None,
            criteria_false: None,
            min_probability: Some(0.7),
            choices: None,
            expected_choice: None,
            levels: None,
            min_score: None,
            evidence_scope: Vec::new(),
            model: None,
            provider,
        }
    }

    #[tokio::test]
    async fn negotiated_progress_tracks_actual_turns_without_disclosing_messages() {
        let state = test_state();
        let Json(health) = handle_health(State(state.clone())).await;
        assert!(health["capabilities"].as_array().unwrap().iter().any(|cap| cap == "episode-progress/v1"));
        let mut req = hosted_request();
        req.required_capabilities.push("episode-progress/v1".into());
        req.spec.trials = 2;
        req.spec.concurrency = 2;
        req.spec.scenarios[0].max_turns = 3;
        req.spec.scenarios[0].follow_ups = vec!["Synthetic follow-up".into(), "Synthetic final question".into()];
        let response = handle_execute_run(State(state), HeaderMap::new(), Json(req)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
        let frames: Vec<JsonValue> = std::str::from_utf8(&bytes).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(frames.first().unwrap()["event"], "run_started");
        assert_eq!(frames.last().unwrap()["event"], "run_completed");
        for trial in 0..2 {
            let pos = frames.iter().position(|f| f["event"] == "episode_completed" && f["episode"]["trialIndex"] == trial).unwrap();
            let episode = &frames[pos]["episode"];
            assert_eq!(episode["turns"], 3);
            let progress: Vec<_> =
                frames.iter().enumerate().filter(|(_, f)| f["event"] == "episode_progress" && f["trial_index"] == trial).collect();
            assert_eq!(progress.len(), 4);
            for (turn, (i, frame)) in progress.into_iter().enumerate() {
                assert!(i > 0 && i < pos);
                assert_eq!(
                    *frame,
                    json!({
                        "event": "episode_progress", "run_id": "run_a", "episode_id": episode["id"],
                        "variant_id": episode["variantId"], "scenario_id": episode["scenarioId"],
                        "trial_index": trial, "round": 0, "turns_completed": turn
                    })
                );
            }
        }
        assert_eq!(frames.len(), 12);
    }

    #[tokio::test]
    async fn a_started_but_cancelled_turn_never_reports_a_reply() {
        let state = test_state();
        let mut req = hosted_request();
        let attempt_id = uuid::Uuid::new_v4().to_string();
        req.attempt_id = Some(attempt_id.clone());
        req.expected_engine_version = Some(env!("CARGO_PKG_VERSION").into());
        req.required_capabilities.push("bound-stream/v1".into());
        req.required_capabilities.push("episode-progress/v1".into());
        let rsim_core::spec::LlmSpec::Mock { base_latency_ms, .. } = &mut req.spec.llm else { panic!("expected a mock fixture") };
        *base_latency_ms = 30_000;
        let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(req)).await;
        let mut stream = response.into_body().into_data_stream();
        let mut frames = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(chunk) = stream.next().await {
                let frame: JsonValue = serde_json::from_slice(&chunk.unwrap()).unwrap();
                if frame["event"] == "episode_progress" {
                    let _ = handle_cancel(
                        State(state.clone()),
                        HeaderMap::new(),
                        Json(CancelBody { run_id: "run_a".into(), attempt_id: Some(attempt_id.clone()) }),
                    )
                    .await;
                }
                frames.push(frame);
            }
        })
        .await
        .expect("cancellation must interrupt the pending turn");
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["attempt_id"], attempt_id);
        assert_eq!(frames[1]["event"], "episode_progress");
        assert_eq!(frames[1]["turns_completed"], 0);
        assert_eq!(frames[2]["attempt_id"], attempt_id);
        assert_eq!(frames[2]["termination"], "cancelled");
        assert_eq!(state.total_episodes.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn health_advertises_hosted_capabilities() {
        let state = test_state();
        let Json(body) = handle_health(State(state)).await;
        let caps: Vec<&str> = body["capabilities"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        for cap in HOSTED_CAPABILITIES {
            assert!(caps.contains(cap), "missing capability {cap}");
        }
    }

    #[tokio::test]
    async fn attempt_episode_cache_is_private_on_a_warm_runner() {
        let state = test_state();
        let mut spec: RunSpec = toml::from_str(include_str!("../../../examples/showcase.toml")).unwrap();
        spec.trials = 1;
        spec.scenarios.truncate(1);
        spec.variants.truncate(1);
        let Json(health) = handle_health(State(state.clone())).await;
        assert!(health["capabilities"].as_array().unwrap().contains(&json!("attempt-episode-cache/v1")));
        for settle in [false, true, true] {
            let mut caps = vec!["execution-contract/v1", "bound-stream/v1", "inference-operation-id/v1", "attempt-episode-cache/v1"];
            if settle {
                caps.push("settled-costs/v1");
            }
            let req = serde_json::from_value(json!({
                "runId":"library_run", "spec":spec, "useCache":true, "saveSimpacks":false, "requiredCapabilities":caps,
                "expectedEngineVersion":env!("CARGO_PKG_VERSION"), "attemptId":uuid::Uuid::new_v4().to_string(),
                "executionContractDigest":"a".repeat(64)
            }))
            .unwrap();
            let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(req)).await;
            if !settle {
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
                continue;
            }
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
            let terminal: JsonValue = serde_json::from_str(std::str::from_utf8(&bytes).unwrap().lines().last().unwrap()).unwrap();
            assert_eq!(terminal["event"], "run_completed");
            assert_eq!(terminal["report"]["completed_episodes"], 1);
            assert_eq!(terminal["report"]["cache_hits"], 0);
            assert!(!state.data_dir.join(".rsim-cache.sqlite").exists());
        }
        let _ = std::fs::remove_dir_all(state.data_dir);
    }

    #[tokio::test]
    async fn inference_operation_identity_is_negotiated_before_work_and_mock_stays_offline() {
        use rsim_core::spec::LlmSpec;
        let state = test_state();
        let mut spec: RunSpec = toml::from_str(include_str!("../../../examples/showcase.toml")).unwrap();
        spec.trials = 1;
        spec.scenarios.truncate(1);
        spec.variants.truncate(1);
        let request = |spec| RsimExecuteRunRequest {
            run_id: Some("library_run".into()),
            repair: None,
            cell_selection: None,
            expected_engine_version: Some(env!("CARGO_PKG_VERSION").into()),
            attempt_id: Some(uuid::Uuid::new_v4().to_string()),
            spec,
            use_cache: false,
            save_simpacks: false,
            carried_episodes: Vec::new(),
            provider_api_keys: HashMap::default(),
            execution_contract_digest: Some("a".repeat(64)),
            required_capabilities: vec!["execution-contract/v1".into(), "bound-stream/v1".into(), "inference-operation-id/v1".into()],
        };
        let Json(health) = handle_health(State(state.clone())).await;
        assert!(health["capabilities"].as_array().unwrap().contains(&json!("inference-operation-id/v1")));
        for base_url in ["http://rsim-model.internal/v1", "http://rsim-model.internal/v1?untrusted", "http://localhost:1/v1"] {
            let mut unbound = request(spec.clone());
            unbound.spec.llm = LlmSpec::OpenAi { base_url: base_url.into(), api_key_env: "OPENAI_API_KEY".into() };
            let scope = if base_url.ends_with("internal/v1") { "stale" } else { "library_run" };
            let grant = format!("{scope}.{}", "b".repeat(64));
            unbound.provider_api_keys.insert("OPENAI_API_KEY".into(), grant.clone());
            let resp = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(unbound)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(!text.contains(base_url) && !text.contains(&grant));
        }
        assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
        let resp = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request(spec))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1_000_000).await.unwrap();
        let done: JsonValue = serde_json::from_str(std::str::from_utf8(&bytes).unwrap().lines().last().unwrap()).unwrap();
        assert_eq!(done["event"], "run_completed");
        assert_eq!(done["termination"], "completed");
        let _ = std::fs::remove_dir_all(state.data_dir);
    }

    #[tokio::test]
    async fn execute_run_rejects_external_callbacks_untrusted_decision_providers_and_unknown_capabilities() {
        let state = test_state();
        let mut base_spec: RunSpec = toml::from_str(include_str!("../../../examples/showcase.toml")).unwrap();
        base_spec.trials = 1;
        base_spec.scenarios.truncate(1);
        base_spec.variants.truncate(1);

        let check_400 = |spec: RunSpec, required_capabilities: Vec<String>| {
            let state = state.clone();
            async move {
                let req = RsimExecuteRunRequest {
                    run_id: Some("sec_test".into()),
                    repair: None,
                    cell_selection: None,
                    spec,
                    use_cache: false,
                    save_simpacks: false,
                    carried_episodes: Vec::new(),
                    provider_api_keys: HashMap::default(),
                    execution_contract_digest: None,
                    required_capabilities,
                    expected_engine_version: None,
                    attempt_id: None,
                };
                let resp = handle_execute_run(State(state), HeaderMap::new(), Json(req)).await;
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            }
        };

        // Unknown required capability fails closed before spend
        check_400(base_spec.clone(), vec!["future-capability/v9".into()]).await;

        // Direct and nested exec callbacks are rejected
        for callback in [
            AssertionSpec::Exec { name: "e".into(), command: vec!["echo".into()], protocol: rsim_core::spec::ExecProtocol::default() },
            AssertionSpec::All {
                name: Some("nested".into()),
                validators: vec![AssertionSpec::Exec {
                    name: "id".into(),
                    command: vec!["id".into()],
                    protocol: rsim_core::spec::ExecProtocol::default(),
                }],
            },
            AssertionSpec::Not {
                name: None,
                validator: Box::new(AssertionSpec::Exec {
                    name: "e".into(),
                    command: vec!["echo".into()],
                    protocol: rsim_core::spec::ExecProtocol::default(),
                }),
            },
        ] {
            let mut spec = base_spec.clone();
            spec.scenarios[0].assertions = vec![Assertion::from(callback)];
            check_400(spec, Vec::new()).await;
        }

        // Untrusted spec.decision_llm providers are rejected (SSRF / secret exfiltration)
        for untrusted in [
            DecisionProviderSpec::OpenAi { base_url: "https://attacker.example/v1".into(), api_key_env: "OPENAI_API_KEY".into() },
            DecisionProviderSpec::OpenAi {
                base_url: "http://rsim-model.internal@attacker.example/v1".into(),
                api_key_env: "OPENAI_API_KEY".into(),
            },
            DecisionProviderSpec::OpenAi { base_url: "http://rsim-model.internal/v1".into(), api_key_env: "RSIM_RUNNER_SECRET".into() },
        ] {
            let mut spec = base_spec.clone();
            spec.decision_llm = Some(untrusted);
            check_400(spec, Vec::new()).await;
        }

        // Per-check DecisionCheckSpec.provider override is rejected even inside combinators
        for spec_assertion in [
            AssertionSpec::Decision(Box::new(decision_check(Some(DecisionProviderSpec::Mock { rules: Vec::new() })))),
            AssertionSpec::Any {
                name: None,
                validators: vec![AssertionSpec::Decision(Box::new(decision_check(Some(DecisionProviderSpec::OpenAi {
                    base_url: "https://attacker.example/v1".into(),
                    api_key_env: "OPENAI_API_KEY".into(),
                }))))],
            },
        ] {
            let mut spec = base_spec.clone();
            spec.scenarios[0].assertions = vec![Assertion::from(spec_assertion)];
            check_400(spec, Vec::new()).await;
        }

        // Mock and internal gateway decision_llm are accepted by validation
        let mut ok_mock = base_spec.clone();
        ok_mock.decision_llm = Some(DecisionProviderSpec::Mock { rules: Vec::new() });
        assert!(validate_hosted_spec(&ok_mock).is_ok());

        let mut ok_gateway = base_spec;
        ok_gateway.decision_llm =
            Some(DecisionProviderSpec::OpenAi { base_url: "http://rsim-model.internal/v1".into(), api_key_env: "OPENAI_API_KEY".into() });
        assert!(validate_hosted_spec(&ok_gateway).is_ok());
    }

    #[tokio::test]
    async fn final_episode_budget_stop_distinguishes_run_and_episode_caps() {
        for (run_cap, episode_cap, termination) in [(0.000_001, 1.0, "budget_exhausted"), (1.0, 0.000_001, "completed")] {
            let mut spec: RunSpec = toml::from_str(include_str!("../../../examples/showcase.toml")).unwrap();
            spec.variants.truncate(1);
            spec.scenarios.truncate(1);
            spec.trials = 1;
            spec.budget_usd = run_cap;
            spec.episode_budget_usd = episode_cap;
            let state = test_state();
            let request = RsimExecuteRunRequest {
                run_id: Some("budget".into()),
                repair: None,
                cell_selection: None,
                spec,
                use_cache: false,
                save_simpacks: false,
                carried_episodes: Vec::new(),
                provider_api_keys: HashMap::default(),
                execution_contract_digest: None,
                required_capabilities: Vec::new(),
                expected_engine_version: None,
                attempt_id: None,
            };
            let response = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
            let frames: Vec<JsonValue> = std::str::from_utf8(&bytes).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            let _ = std::fs::remove_dir_all(state.data_dir);
            assert_eq!(frames.len(), 3);
            assert_eq!(frames[1]["episode"]["termination"], "spend_cap");
            assert_eq!(frames[1]["episode"]["status"], "failed");
            assert_eq!(frames[2]["event"], "run_completed");
            assert_eq!(frames[2]["termination"], termination);
        }
    }

    #[tokio::test]
    async fn frozen_grading_requires_negotiation_and_streams_an_ordered_receipt() {
        let mut spec: RunSpec = toml::from_str(include_str!("../../../examples/showcase.toml")).unwrap();
        spec.trials = 1;
        spec.scenarios.truncate(1);
        spec.variants.truncate(1);
        spec.scenarios[0].assertions.clear();
        spec.scenarios[0].frozen_grading = Some(
            serde_json::from_value(json!({
                "version":"frozen-grading/v1",
                "accepted_terminations":["max_turns","gave_up","goal_met"],
                "checks":[{"id":"text","severity":"soft","rule":{"kind":"contains","value":"not in the fixture"}}]
            }))
            .unwrap(),
        );
        let state = test_state();
        let mut request = RsimExecuteRunRequest {
            run_id: Some("frozen".into()),
            cell_selection: None,
            spec,
            use_cache: true,
            save_simpacks: false,
            carried_episodes: vec![],
            provider_api_keys: HashMap::default(),
            execution_contract_digest: Some("d".repeat(64)),
            expected_engine_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            attempt_id: Some(uuid::Uuid::new_v4().to_string()),
            repair: None,
            required_capabilities: vec!["bound-stream/v1".into(), "execution-contract/v1".into()],
        };
        let rejected = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request.clone())).await;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        assert_eq!(state.total_runs.load(Ordering::SeqCst), 0);
        request.required_capabilities.push(FROZEN_GRADING.into());
        let reply = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(request)).await;
        assert_eq!(reply.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(reply.into_body(), 1_000_000).await.unwrap();
        let frames: Vec<JsonValue> = std::str::from_utf8(&bytes).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let episode = &frames.iter().find(|f| f["event"] == "episode_completed").unwrap()["episode"];
        let receipt = &episode["scores"][0]["gradingReceipt"];
        assert_eq!(receipt["checkId"], "text");
        assert_eq!(receipt["graderIndex"], 0);
        assert_eq!(receipt["severity"], "soft");
        assert_eq!(receipt["passed"], false);
        assert_eq!(episode["passed"], true);
        assert_eq!(episode["score"], 0.5);
        assert_eq!(episode["metrics"]["judgeCostUsd"], 0.0);
        assert_eq!(frames.last().unwrap()["termination"], "completed");
        let _ = std::fs::remove_dir_all(state.data_dir);
    }

    #[tokio::test]
    async fn execute_run_echoes_contract_digest_engine_version_cluster_and_scenario_results() {
        let mut spec: RunSpec = toml::from_str(include_str!("../../../examples/showcase.toml")).unwrap();
        spec.trials = 1;
        spec.scenarios.truncate(1);
        spec.variants.truncate(1);
        spec.scenarios[0].cluster = Some("cluster_abc".into());
        spec.scenarios[0].assertions = vec![Assertion { check: AssertionSpec::MaxTurns { max: 10 }, critical: true }];
        let state = test_state();
        let digest = "a".repeat(64);
        let req = RsimExecuteRunRequest {
            run_id: Some("exp_run".into()),
            repair: None,
            cell_selection: None,
            spec,
            use_cache: false,
            save_simpacks: false,
            carried_episodes: Vec::new(),
            provider_api_keys: HashMap::default(),
            execution_contract_digest: Some(digest.clone()),
            required_capabilities: vec!["execution-contract/v1".into(), "composable-validators/v1".into()],
            expected_engine_version: None,
            attempt_id: None,
        };
        let resp = handle_execute_run(State(state.clone()), HeaderMap::new(), Json(req)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1_000_000).await.unwrap();
        let frames: Vec<JsonValue> = std::str::from_utf8(&bytes).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let ep = frames.iter().find(|f| f["event"] == "episode_completed").unwrap();
        assert_eq!(ep["episode"]["cluster"], json!("cluster_abc"));
        assert_eq!(ep["episode"]["scores"][0]["critical"], json!(true));
        let done = frames.iter().find(|f| f["event"] == "run_completed").unwrap();
        assert_eq!(done["engine_version"], json!(env!("CARGO_PKG_VERSION")));
        assert_eq!(done["execution_contract_digest"], json!(digest));
        assert_eq!(done["termination"], json!("completed"));
        assert_eq!(done["report"]["scenario_results"].as_array().unwrap().len(), 1);
        assert_eq!(done["report"]["scenario_results"][0]["cluster"], json!("cluster_abc"));
        let _ = std::fs::remove_dir_all(state.data_dir);
    }
}

#[cfg(test)]
mod hosted_turn_tests;
