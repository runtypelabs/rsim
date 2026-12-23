//! Unified episode execution engine.
//!
//! Replaces the four former turn loops (trace-seed, dynamic-persona, scripted, and time-travel fork)
//! with a single `run_episode` loop parameterized by `EpisodeStart` (`Fresh | Fork`) and `UserDriver`.

use crate::decision::DecisionEngine;
use crate::forecast::{EpisodeCacheStatus, EpisodeTelemetry};
use crate::frozen_grading::{FrozenBudget, FrozenInput, FrozenTermination};
use crate::grader::{
    GradeResult, GradeStatus, GradingServices, JudgeUsageSummary, grade_episode_with_services, replay_turn_limit_grade, ungraded_result,
};
use crate::guards::{GuardSessionState, RuntimeGuard};
use crate::hosted_turn::{BudgetRequest, HostedEpisode, HostedTermination};
use crate::intercept::{EpisodeIntercept, EpisodeInterceptConfig, InterceptPlane, RecordedToolCall};
use crate::judge::JudgeEngine;
use crate::llm::{LlmBackend, LlmUsage};
use crate::pack::{EpisodeRecord, TurnSnapshot, observed_model_calls};
use crate::sim_user::DynamicSimUser;
use crate::spec::{FaultSpec, ScenarioSpec, VariantSpec};
use crate::sync::LockExt;
use crate::target::{TargetRuntime, TurnRequest, last_user_text};
use crate::trace_replay::{
    BranchDecision, ReplayOnMissPolicy, TraceSeedMode, TraceSeedSpec, TraceToolReplayMatcher, UserTurnSources, compute_replay_comparison,
    compute_turn_clock_now, should_branch_to_simulated_user,
};
use crate::world::WorldTemplate;
use anyhow::{Context, Result, anyhow};
use serde_json::{Value as JsonValue, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[expect(
    clippy::large_enum_variant,
    reason = "built once per episode and moved, never stored in bulk, so boxing would only add an allocation"
)]
pub enum EpisodeStart {
    Fresh,
    Fork {
        from_turn: usize,
        prefix_turns: Vec<TurnSnapshot>,
        prefix_tool_calls: Vec<RecordedToolCall>,
        prior_branch: Option<BranchDecision>,
        recorded_source: Option<crate::scope::Source>,
        override_user_message: Option<String>,
        snapshot_bytes: Vec<u8>,
        initial_messages: Vec<JsonValue>,
        initial_target_state: JsonValue,
        initial_llm_calls: u64,
        initial_clock_offset_ms: u64,
        prior_first_llm_request: Option<JsonValue>,
        prior_prefix_cost_usd: f64,
        prior_prefix_target_cost_usd: f64,
    },
}

impl std::fmt::Debug for EpisodeStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fresh => f.write_str("Fresh"),
            Self::Fork { .. } => f.write_str("Fork { .. }"),
        }
    }
}

/// Identifiers and completed turn count only. A new conversation starts at zero.
pub struct EpisodeProgress<'a> {
    pub run_id: &'a str,
    pub episode_id: &'a str,
    pub variant_id: &'a str,
    pub scenario_id: &'a str,
    pub trial: usize,
    pub turns_completed: usize,
}

debug_fields!(EpisodeProgress<'_>, trial, turns_completed);

pub type EpisodeObserver = Arc<dyn Fn(EpisodeProgress<'_>) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

pub struct EpisodeRequest<'a> {
    pub run_id: &'a str,
    pub variant: &'a VariantSpec,
    pub scenario: &'a ScenarioSpec,
    pub trial: usize,
    pub seed: u64,
    pub clock_now: Option<&'a str>,
    pub cache_scope_key: Option<String>,
    pub prefix_ready: Option<crate::warm::PrefixReady>,
    pub guards: &'a [RuntimeGuard],
    pub shared_entity_guards: Option<Arc<Mutex<GuardSessionState>>>,
    pub world_template: &'a WorldTemplate,
    pub plane: &'a InterceptPlane,
    pub target: &'a TargetRuntime,
    pub llm: &'a LlmBackend,
    pub judge: &'a JudgeEngine,
    pub decision: Option<&'a DecisionEngine>,
    pub use_judge_cache: bool,
    pub episode_budget_microusd: u64,
    pub run_spend_microusd: Arc<AtomicU64>,
    pub run_budget_microusd: u64,
    pub episode_timeout_secs: u64,
    pub model_pricing: &'a std::collections::BTreeMap<String, crate::llm::ModelPricing>,
    pub cancel: CancellationToken,
    pub start: EpisodeStart,
}

debug_fields!(EpisodeRequest<'_>, trial);

enum UserDriver {
    TraceSeed {
        seed: Box<TraceSeedSpec>,
        branched: bool,
        sim_user: Option<DynamicSimUser>,
        sources: UserTurnSources,
        branch_decision: Option<BranchDecision>,
    },
    Dynamic {
        sim_user: DynamicSimUser,
    },
    Scripted {
        follow_ups: Vec<String>,
    },
}

pub(crate) fn opening_messages(scenario: &ScenarioSpec) -> Vec<JsonValue> {
    if let Some(seed) = &scenario.trace_seed {
        return seed.opening_context(&scenario.opening_message);
    }
    let opening = scenario.dynamic_persona.as_ref().map_or(&scenario.opening_message, |persona| &persona.opening_message);
    vec![json!({"role":"user","content":opening})]
}

impl UserDriver {
    fn sim_user(&self) -> Option<&DynamicSimUser> {
        match self {
            Self::Dynamic { sim_user } => Some(sim_user),
            Self::TraceSeed { sim_user, .. } => sim_user.as_ref(),
            Self::Scripted { .. } => None,
        }
    }

    fn completed_recording(&self, turns: usize) -> bool {
        matches!(self, Self::TraceSeed { seed, branched: false, .. } if turns > seed.recorded_follow_up_turns.len())
    }

    async fn next_message(
        &mut self,
        turn: usize,
        last_reply: &str,
        messages: &[JsonValue],
        intercept: &EpisodeIntercept,
        llm: &LlmBackend,
        override_message: Option<String>,
    ) -> Result<Option<String>, &'static str> {
        let previous = turn - 1;
        let budget = Some((intercept.run_spend_microusd.as_ref(), intercept.run_budget_microusd));
        let episode = llm.inference.as_ref().map(|_| (&intercept.episode_spend_microusd, intercept.episode_budget_microusd));
        Ok(match self {
            Self::Scripted { follow_ups } => override_message.or_else(|| follow_ups.get(previous).cloned()),
            Self::Dynamic { sim_user } => match override_message {
                Some(msg) => Some(msg),
                None => sim_user.next_turn_budgeted(previous, last_reply, messages, llm, budget, episode).await?,
            },
            Self::TraceSeed { seed, branched, branch_decision, sources, sim_user } => {
                let follow = seed.recorded_follow_up_turns.get(previous);
                if !*branched && seed.mode == TraceSeedMode::HybridBranch {
                    let (branch, reason, similarity) = should_branch_to_simulated_user(
                        follow.and_then(|f| f.recorded_assistant_reply.as_deref()),
                        last_reply,
                        follow.map(|f| f.next_user_message.as_str()),
                        0.2,
                    );
                    if branch {
                        *branched = true;
                        *branch_decision = Some(BranchDecision { turn_index: turn, reason, similarity });
                        intercept.replay_active.store(false, Ordering::Relaxed);
                    }
                }
                if *branched {
                    intercept.replay_active.store(false, Ordering::Relaxed);
                    let msg = if let Some(msg) = override_message {
                        Some(msg)
                    } else {
                        let Some(sim_user) = sim_user else {
                            return Ok(None);
                        };
                        sim_user.next_turn_budgeted(previous, last_reply, messages, llm, budget, episode).await?
                    };
                    sources.simulated += usize::from(msg.is_some());
                    msg
                } else {
                    let msg = override_message.or_else(|| follow.map(|f| f.next_user_message.clone()));
                    sources.recorded += usize::from(msg.is_some());
                    msg
                }
            }
        })
    }
}

/// An episode that ended in an error cannot pass, whatever its assertions concluded.
fn failed_if_errored(grade: GradeResult, error: Option<&String>) -> GradeResult {
    if error.is_some() && matches!(grade.status, GradeStatus::Graded) { GradeResult { passed: false, ..grade } } else { grade }
}

/// The telemetry that grading alone determines; a caller that also ran the episode adds its execution fields.
fn grading_telemetry(
    grade: &GradeResult,
    judge_usage: &JudgeUsageSummary,
    cache_status: EpisodeCacheStatus,
    reused_prefix_turns: usize,
    wall_ms: u64,
) -> EpisodeTelemetry {
    EpisodeTelemetry {
        cache_status,
        reused_prefix_turns,
        wall_ms,
        judge_cost_usd: (judge_usage.cost_usd - judge_usage.decision_cost_usd).max(0.0),
        decision_cost_usd: judge_usage.decision_cost_usd,
        decision_budget_microusd: judge_usage.decision_budget_microusd,
        decision_calls: judge_usage.decision_calls,
        grading_ms: grade.grade_us / 1_000,
        judge_cache_hits: judge_usage.judge_cache_hits,
        judge_cache_misses: judge_usage.judge_cache_misses,
        decision_cache_hits: judge_usage.decision_cache_hits,
        decision_cache_misses: judge_usage.decision_cache_misses,
        ..EpisodeTelemetry::default()
    }
}

pub struct EpisodeExecutionMeta {
    pub tools_observable: crate::intercept::ToolObservation,
    pub(crate) timed_llm_response: bool,
    pub(crate) retained_tools: usize,
}

debug_fields!(EpisodeExecutionMeta, timed_llm_response, retained_tools);

pub async fn run_episode(req: EpisodeRequest<'_>) -> Result<Option<EpisodeRecord>> {
    Ok(run_episode_with_meta(req, None, true).await?.map(|(rec, _)| rec))
}

pub(crate) async fn run_episode_with_meta(
    req: EpisodeRequest<'_>,
    observer: Option<&EpisodeObserver>,
    snapshots: bool,
) -> Result<Option<(EpisodeRecord, EpisodeExecutionMeta)>> {
    // Ensure token is always unregistered on any exit path
    struct UnregisterGuard<'a> {
        plane: &'a InterceptPlane,
        token: String,
    }
    impl Drop for UnregisterGuard<'_> {
        fn drop(&mut self) {
            self.plane.unregister(&self.token);
        }
    }
    let ep_start = Instant::now();
    let binding = req.target.turn_binding();
    let mut episode_budget_microusd = req.episode_budget_microusd;
    let mut authorized_start = None;
    if let Some((target, timeout)) = binding {
        let request =
            BudgetRequest { run_id: req.run_id, variant_id: &req.variant.id, scenario_id: &req.scenario.id, trial_index: req.trial };
        let timeout = timeout.min(Duration::from_secs(req.episode_timeout_secs.max(5)));
        let grant = tokio::select! {
            biased;
            () = req.cancel.cancelled() => return Ok(None),
            result = tokio::time::timeout(timeout, target.budget(&request)) => result.context("bound episode budget timed out")??,
        };
        if let Some(grant) = grant {
            let ceiling = episode_budget_microusd.min(req.run_budget_microusd);
            let remaining = req.run_budget_microusd.saturating_sub(req.llm.run_budget.committed(&req.run_spend_microusd));
            anyhow::ensure!(remaining > 0, "no run budget remaining for the authorized episode");
            episode_budget_microusd = grant.verified_limit(&request, ceiling)?.min(remaining);
            authorized_start = Some(ep_start);
        }
    }
    let mut hosted_target: Option<HostedEpisode> = None;
    let policy = binding.and(req.scenario.frozen_grading.as_ref());
    let process_tools = policy.map(super::frozen_grading::FrozenGrading::process_tools).filter(|tools| !tools.is_empty());
    let observations = policy.and_then(|p| p.observation_scope(req.scenario.trace_seed.is_some()));
    let safety = policy.and_then(|p| p.bound_safety());
    let alias_labels = policy.map_or(&[][..], |p| p.alias_labels.as_slice());
    let episode_id = format!("ep_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let token = format!("tok_{}", Uuid::new_v4().simple());

    let recorded_source = match &req.start {
        EpisodeStart::Fork { recorded_source, .. } => recorded_source.clone(),
        EpisodeStart::Fresh => None,
    };
    // 1. Fork or restore world
    let fork_start = Instant::now();
    let (
        world,
        mut turns,
        mut messages,
        mut target_state,
        start_turn_idx,
        initial_tool_calls,
        mut override_on_first,
        prior_branch,
        initial_llm_calls,
        initial_clock_offset_ms,
        prior_first_llm_request,
        prior_prefix_cost_usd,
        prior_prefix_target_cost_usd,
    ) = match req.start {
        EpisodeStart::Fresh => {
            let w = req.world_template.fork().context("fork SQLite world")?;
            (
                Arc::new(w),
                Vec::new(),
                opening_messages(req.scenario),
                JsonValue::Null,
                0usize,
                Vec::new(),
                None,
                None,
                0u64,
                0u64,
                None,
                0.0_f64,
                0.0_f64,
            )
        }
        EpisodeStart::Fork {
            from_turn,
            prefix_turns,
            prefix_tool_calls,
            prior_branch,
            recorded_source: _,
            override_user_message,
            snapshot_bytes,
            initial_messages,
            initial_target_state,
            initial_llm_calls,
            initial_clock_offset_ms,
            prior_first_llm_request,
            prior_prefix_cost_usd,
            prior_prefix_target_cost_usd,
        } => {
            let w = req.world_template.fork_from_bytes(&snapshot_bytes).context("restore SQLite world snapshot for fork")?;
            (
                Arc::new(w),
                prefix_turns,
                initial_messages,
                initial_target_state,
                from_turn,
                prefix_tool_calls,
                override_user_message,
                prior_branch,
                initial_llm_calls,
                initial_clock_offset_ms,
                prior_first_llm_request,
                prior_prefix_cost_usd,
                prior_prefix_target_cost_usd,
            )
        }
    };
    let fork_us = crate::wire::duration_us(fork_start.elapsed());

    // 2. Build merged guards + initial guard state & tool counts (pre-hydrated for forks)
    let guards = req.guards.to_vec();
    let mut initial_guard_state = GuardSessionState::new(req.scenario.canary.clone().into_iter().collect());
    let mut initial_tool_counts: HashMap<String, usize> = HashMap::new();
    // 3. Build trace-tool replay matcher if trace_seed is present
    let (mut trace_matcher, replay_on_miss, replay_active) = if let Some(ref ts) = req.scenario.trace_seed {
        (Some(TraceToolReplayMatcher::from_seed(ts)), ts.on_miss, true)
    } else {
        (None, ReplayOnMissPolicy::ToolError, false)
    };

    for tc in initial_tool_calls.iter().filter(|tc| !tc.reported_by_target && !tc.wire_observed) {
        *initial_tool_counts.entry(tc.tool.clone()).or_insert(0) += 1;
        if tc.guard_blocked_by.is_none() {
            initial_guard_state.record_call(&tc.tool, tc.args.clone(), tc.ok, Some(tc.output.clone()));
        }
        if (matches!(tc.replay_source, Some(crate::intercept::ReplayAnswerSource::Recorded | crate::intercept::ReplayAnswerSource::Miss))
            || (tc.replay_source.is_none() && tc.args_matched.is_some()))
            && let Some(matcher) = trace_matcher.as_mut()
        {
            matcher.match_call(&tc.tool, &tc.args);
        }
    }

    // Merge variant + scenario faults
    let faults: Vec<FaultSpec> = req.scenario.fault_injections.clone();

    let retained_tools = initial_tool_calls.len();
    let shared_entity_guards = req.shared_entity_guards.is_some();
    let intercept = Arc::new(EpisodeIntercept::with_budget(
        EpisodeInterceptConfig {
            token: token.clone(),
            episode_id: episode_id.clone(),
            variant_id: req.variant.id.clone(),
            scenario_id: req.scenario.id.clone(),
            world: Arc::clone(&world),
            seed: req.seed,
            faults,
            canary: req.scenario.canary.clone(),
            shared_entity_guards: req.shared_entity_guards,
            mutation: req.variant.effective_wire_mutation(req.target.is_native()),
            tool_surface: req.variant.tool_surface.clone(),
            trace_matcher,
            replay_on_miss,
            replay_active,
            cache_scope_key: req.cache_scope_key,
            prefix_ready: req.prefix_ready,
            guards,
            initial_guard_state,
            initial_tool_calls,
            initial_tool_counts,
            episode_budget_microusd,
            run_spend_microusd: Arc::clone(&req.run_spend_microusd),
            run_budget_microusd: req.run_budget_microusd,
            external_target: !req.target.is_native() && binding.is_none(),
        },
        req.llm.run_budget.clone(),
    ));
    if initial_llm_calls > 0 {
        intercept.llm_calls.store(initial_llm_calls, Ordering::Relaxed);
    }
    // The cumulative prefix already includes target cost. It counts only toward
    // the episode limit; the current run pays for the newly executed suffix.
    let prior_episode_microusd = crate::spec::budget_microusd(prior_prefix_cost_usd);
    if prior_episode_microusd > 0 {
        intercept.episode_spend_microusd.store(prior_episode_microusd, Ordering::Relaxed);
    }
    if initial_clock_offset_ms > 0 {
        intercept.clock_offset_ms.store(initial_clock_offset_ms, Ordering::Relaxed);
    }
    if let Some(first_req) = prior_first_llm_request {
        *intercept.first_llm_request.locked() = Some(first_req);
    }
    req.plane.register(Arc::clone(&intercept));

    let _unregister = UnregisterGuard { plane: req.plane, token: token.clone() };

    // 4. Recorded-request replay support for NativeAgent on turn 0
    let recorded_turn = req
        .scenario
        .trace_seed
        .as_ref()
        .filter(|_| req.target.is_native() && start_turn_idx == 0 && override_on_first.is_none())
        .and_then(|ts| crate::recorded_turn::RecordedTurn::from_seed(ts, req.variant, req.llm.spec()))
        .map(Arc::new);
    let mut recorded_stop_reason: Option<String> = None;
    if start_turn_idx == 0 {
        override_on_first = None;
    }

    // 5. Initialize unified UserDriver
    let mut driver = if let Some(ref ts) = req.scenario.trace_seed {
        let recorded_prefix = if ts.mode == TraceSeedMode::Branch { 1 } else { prior_branch.as_ref().map_or(usize::MAX, |d| d.turn_index) };
        let prefix = start_turn_idx.max(1);
        let sources = UserTurnSources { recorded: prefix.min(recorded_prefix), simulated: prefix.saturating_sub(recorded_prefix) };
        let branched = ts.mode == TraceSeedMode::Branch || prior_branch.is_some();
        if start_turn_idx > 0 && branched {
            intercept.replay_active.store(false, Ordering::Relaxed);
        }
        UserDriver::TraceSeed {
            seed: Box::new(ts.clone()),
            branched,
            sim_user: req.scenario.dynamic_persona.clone().map(DynamicSimUser::new),
            sources,
            branch_decision: prior_branch,
        }
    } else if let Some(ref dp) = req.scenario.dynamic_persona {
        UserDriver::Dynamic { sim_user: DynamicSimUser::new(dp.clone()) }
    } else {
        UserDriver::Scripted { follow_ups: req.scenario.follow_ups.clone() }
    };

    let mut prior_simulator_cost = 0.0;
    if let Some(prev) = turns.last() {
        intercept.reported_model_calls.store(prev.reported_model_calls, Ordering::Relaxed);
        if let Some(state) = &prev.user_checkpoint {
            prior_simulator_cost = state.simulator_cost_usd;
            match &mut driver {
                UserDriver::Dynamic { sim_user } | UserDriver::TraceSeed { sim_user: Some(sim_user), .. } => sim_user.restore(state)?,
                _ => anyhow::bail!("persona checkpoint without a persona"),
            }
        }
    }
    let max_turns = req.scenario.max_turns.max(1);
    let mut episode_deadline = authorized_start.unwrap_or_else(Instant::now) + Duration::from_secs(req.episode_timeout_secs.max(5));
    let mut error: Option<String> = None;
    let mut replay_completed = false;
    let mut turn_idx = start_turn_idx;
    let mut frozen_user = binding.and_then(|(binding, _)| {
        crate::frozen_user::FrozenUser::new(req.run_id, &req.variant.id, req.scenario, req.trial, binding, &messages)
    });
    anyhow::ensure!(req.scenario.frozen_user.is_none() || frozen_user.is_some(), "unbound frozen user");
    if req.scenario.frozen_user.is_some_and(|policy| policy.generate_opening) {
        messages.clear();
    }

    let progress = async |id: &str, turns_completed| {
        if let Some(observe) = observer
            && start_turn_idx == 0
            && !req.cancel.is_cancelled()
        {
            let waiting = Instant::now();
            observe(EpisodeProgress {
                run_id: req.run_id,
                episode_id: id,
                variant_id: &req.variant.id,
                scenario_id: &req.scenario.id,
                trial: req.trial,
                turns_completed,
            })
            .await;
            return waiting.elapsed();
        }
        Duration::ZERO
    };
    // Stream backpressure is part of wall time, never the target's execution allowance.
    // A bound target, not the local scheduler, assigns the authoritative episode ID.
    let mut announced = binding.is_none();
    if announced {
        episode_deadline += progress(&episode_id, 0).await;
    }

    // 6. Single unified turn loop
    loop {
        if req.cancel.is_cancelled() {
            return Ok(None);
        }
        if Instant::now() >= episode_deadline {
            if let Some(receipt) = hosted_target.as_mut() {
                receipt.termination = Some(HostedTermination::Deadline);
                break;
            }
            error = Some(format!("episode exceeded timeout of {}s", req.episode_timeout_secs));
            break;
        }
        if turn_idx >= max_turns && frozen_user.is_none() {
            replay_completed = driver.completed_recording(turns.len());
            break;
        }

        if let Some(receipt) = hosted_target.as_mut()
            && receipt.budget_stop(&intercept).await
        {
            receipt.termination = Some(HostedTermination::SpendCap);
            error = Some(HostedTermination::SpendCap.as_str().to_owned());
            break;
        }
        if let Err(reason) = intercept.check_run_cap() {
            error = Some(reason);
            break;
        }
        if let Some(user) = &mut frozen_user {
            let remaining = episode_deadline.saturating_duration_since(Instant::now());
            let step = tokio::select! {
                biased;
                () = req.cancel.cancelled() => return Ok(None),
                next = tokio::time::timeout(remaining, user.advance(turn_idx, &messages, &mut hosted_target, &intercept)) =>
                    next.context("simulator deadline expired; outcome unknown")??,
            };
            if !announced && let Some(receipt) = &hosted_target {
                episode_deadline += progress(&receipt.episode_id, 0).await;
                announced = true;
            }
            if let Some(message) = step.message {
                messages.push(json!({"role":"user", "content":message}));
            }
            if let Some(stop) = step.stop {
                let receipt = hosted_target.as_mut().context("simulator stopped without a receipt")?;
                receipt.termination = Some(stop);
                replay_completed = stop == HostedTermination::ReplayCompleted;
                if matches!(stop, HostedTermination::SpendCap | HostedTermination::CreditExhausted) {
                    error = Some(stop.as_str().to_owned());
                }
                break;
            }
        } else if let Some(previous) = turns.last_mut() {
            let next =
                driver.next_message(turn_idx, &previous.assistant_reply, &messages, &intercept, req.llm, override_on_first.take()).await;
            if !snapshots {
                previous.assistant_reply = String::new();
            }
            match next {
                Ok(Some(next)) => messages.push(json!({"role":"user","content":next})),
                Err(reason) => {
                    error = Some(reason.to_string());
                    break;
                }
                Ok(None) => {
                    replay_completed = driver.completed_recording(turns.len());
                    break;
                }
            }
            if let Err(reason) = intercept.check_run_cap() {
                error = Some(reason);
                break;
            }
        }
        intercept.begin_turn(turn_idx);
        let current_user_msg = last_user_text(&messages).to_string();
        let t_start = Instant::now();

        let clock_now = match &driver {
            UserDriver::TraceSeed { seed, .. } => compute_turn_clock_now(seed, turn_idx).or_else(|| req.clock_now.map(ToString::to_string)),
            _ => req.clock_now.map(ToString::to_string),
        };

        let turn_req = TurnRequest {
            episode_token: token.clone(),
            scenario_id: req.scenario.id.clone(),
            variant_id: req.variant.id.clone(),
            trial: req.trial,
            turn_index: turn_idx,
            model: req.variant.effective_model(req.llm.spec()),
            system_prompt: req.variant.effective_system_prompt(),
            messages: if binding.is_some() { std::mem::take(&mut messages) } else { messages.clone() },
            openai_base_url: req.plane.openai_base_url(),
            anthropic_base_url: req.plane.anthropic_base_url(),
            mcp_url: req.plane.mcp_url(),
            clock_now: crate::intercept::shift_clock_now(clock_now, intercept.clock_offset_ms.load(Ordering::Relaxed)),
            state: target_state.clone(),
            recorded_turn: if turn_idx == 0 { recorded_turn.clone() } else { None },
        };

        let remaining = episode_deadline.saturating_duration_since(Instant::now());
        let turn = async {
            match binding {
                Some(binding) => {
                    crate::hosted_turn::execute(
                        binding,
                        req.run_id,
                        turn_req,
                        &current_user_msg,
                        &mut hosted_target,
                        &intercept,
                        crate::hosted_turn::EvidenceScope {
                            detect_stall: frozen_user.is_some(),
                            alignment: frozen_user.as_ref().is_some_and(|user| user.needs_alignment(turn_idx)),
                            replay_tools: policy.is_some_and(|p| p.replay_tools.is_some()),
                            process: process_tools.as_ref(),
                            aliases: alias_labels,
                            grading: policy.and_then(|p| p.grading_evidence),
                            observations: observations.as_ref(),
                            safety: safety.is_some(),
                        },
                    )
                    .await
                }
                None => req.target.run_turn(&turn_req).await,
            }
        };
        let turn_result = tokio::select! {
            biased;
            () = req.cancel.cancelled() => return Ok(None),
            res = tokio::time::timeout(remaining, turn) => match res {
                Ok(r) => r,
                Err(_) => Err(anyhow!("episode exceeded timeout of {}s", req.episode_timeout_secs)),
            }
        };

        match turn_result {
            Ok(resp) => {
                if recorded_stop_reason.is_none() {
                    recorded_stop_reason = resp.stop_reason.clone();
                }
                let report_error = intercept.absorb_target_report(&resp.report, req.model_pricing).err();
                target_state = resp.report.state;
                messages = resp.messages;
                let snap_bytes = if snapshots && binding.is_none() { world.snapshot().unwrap_or_default() } else { Vec::new() };
                let (tc_count, recording_miss) = {
                    let calls = intercept.tool_calls.locked();
                    (calls.len(), calls.iter().any(|tc| tc.fault_injected.as_deref() == Some("recording_miss")))
                };
                let turn_agent_cost = crate::budget::usd_from_micros(intercept.snapshot_usage().cost_microdollars);
                let turn_guard_cost = crate::budget::usd_from_micros(intercept.guard_decision_usage.locked().cost_microdollars);
                turns.push(TurnSnapshot {
                    turn_index: turn_idx,
                    user_message: if snapshots { current_user_msg } else { String::new() },
                    assistant_reply: if snapshots || frozen_user.is_none() { resp.reply } else { String::new() },
                    tool_rounds: resp.tool_rounds,
                    user_checkpoint: driver.sim_user().map(|u| u.checkpoint(prior_simulator_cost)),
                    reported_model_calls: intercept.reported_model_calls.load(Ordering::Relaxed),
                    tool_call_count_after_turn: Some(tc_count),
                    messages_after_turn: if snapshots && binding.is_none() { messages.clone() } else { Vec::new() },
                    world_snapshot_hex: hex::encode(snap_bytes),
                    turn_ms: crate::wire::duration_ms(t_start.elapsed()),
                    target_state: if snapshots { target_state.clone() } else { JsonValue::Null },
                    clock_offset_ms: intercept.clock_offset_ms.load(Ordering::Relaxed),
                    llm_calls_after_turn: Some(intercept.llm_calls.load(Ordering::Relaxed)),
                    cost_usd_after_turn: Some(prior_prefix_cost_usd + turn_agent_cost + turn_guard_cost),
                    target_cost_usd_after_turn: Some(prior_prefix_target_cost_usd + turn_agent_cost),
                });
                let progress_id = hosted_target.as_ref().map_or(episode_id.as_str(), |t| t.episode_id.as_str());
                if !announced {
                    episode_deadline += progress(progress_id, 0).await;
                    announced = true;
                }
                episode_deadline += progress(progress_id, turns.len()).await;

                if let Some(reason) = hosted_target.as_ref().and_then(|t| t.termination) {
                    if !matches!(reason, HostedTermination::Handoff | HostedTermination::Stalled) {
                        error = Some(reason.as_str().to_string());
                    }
                    break;
                }
                if let Some(err) = report_error {
                    error = Some(err);
                    break;
                }
                if intercept.override_error.locked().is_some() {
                    break;
                }

                if recording_miss {
                    error = Some("recording_miss: tool call had no remaining recorded answer".into());
                    break;
                }
                turn_idx += 1;
                if turn_idx >= max_turns && frozen_user.is_none() {
                    replay_completed = driver.completed_recording(turns.len());
                    break;
                }
            }
            // A missing receipt may hide a completed side effect. Do not grade, retry, or mint an episode ID.
            Err(e) if binding.is_some() => return Err(e),
            Err(e) => {
                error = Some(e.to_string());
                break;
            }
        }
    }

    // 7. Snapshot final state, grade (fail-closed on non-observability), and build EpisodeRecord
    let first_llm_request = intercept.first_llm_request.locked().take();
    let resolved_models = std::mem::take(&mut *intercept.resolved_models.locked()).into_iter().collect();
    let recorded_request_replay = recorded_turn.map(|turn| crate::recorded_turn::RecordedRequestReplay {
        stop_reason: recorded_stop_reason,
        ..turn.fidelity(first_llm_request.as_ref())
    });
    let override_error = intercept.override_error.locked().take();
    if let Some(ref reason) = override_error {
        error = Some(reason.clone());
    }

    let episode_id = if binding.is_some() {
        let receipt = hosted_target.as_mut().context("hosted episode ended without a receipt")?;
        if receipt.run_budget_exhausted {
            req.plane.mark_run_budget_exhausted();
        }
        if receipt.termination.is_none() {
            receipt.termination = Some(if replay_completed { HostedTermination::ReplayCompleted } else { HostedTermination::MaxTurns });
        }
        receipt.episode_id.clone()
    } else {
        episode_id
    };
    let usage = intercept.snapshot_usage();
    let guard_decision_usage = intercept.guard_decision_usage.locked().clone();
    let guard_decision_cost_usd = crate::budget::usd_from_micros(guard_decision_usage.cost_microdollars);
    let guard_decision_calls = intercept.guard_decision_calls.load(Ordering::Relaxed);
    let target_cost_usd = hosted_target.as_ref().map_or(crate::budget::usd_from_micros(usage.cost_microdollars), |t| t.known_cost_usd);
    let mut cost_usd = target_cost_usd + guard_decision_cost_usd;
    // Full episode cost (reused prefix + newly executed suffix) for MaxCostUsd grading parity,
    // kept separate from `cost_usd` (this run's incremental spend).
    let full_episode_cost_for_grade = prior_prefix_cost_usd + cost_usd;
    let tool_calls = intercept.snapshot_tool_calls();
    let final_world_tables = world.dump_tables().unwrap_or_default();

    let (simulator_cost_usd, simulator_calls, simulator_latency_ms) = match (hosted_target.as_ref(), driver.sim_user()) {
        (Some(receipt), _) => {
            (receipt.simulator.cost_usd, receipt.simulator.calls, crate::wire::rounded_latency_ms(receipt.simulator.duration_ms))
        }
        (None, Some(user)) => (user.simulator_cost_usd, crate::count_u64(user.simulator_calls), user.simulator_latency_ms),
        (None, None) => (0.0, 0, 0),
    };
    let (goal_achieved, user_turn_sources, branch_decision) = if let Some(user) = frozen_user {
        (false, user.sources, user.branch)
    } else {
        match driver {
            UserDriver::TraceSeed { sources, branch_decision, sim_user, .. } => {
                (sim_user.is_some_and(|user| user.goal_achieved), Some(sources), branch_decision)
            }
            UserDriver::Dynamic { sim_user } => (sim_user.goal_achieved, None, None),
            UserDriver::Scripted { .. } => (false, None, None),
        }
    };

    let tools_observable = intercept.tools_observable();
    let meta = EpisodeExecutionMeta {
        tools_observable: tools_observable.clone(),
        timed_llm_response: intercept.timed_llm_response.load(Ordering::Acquire),
        retained_tools,
    };
    // Process evidence is ephemeral. Never retain it in the episode, stream, report or replay pack.
    let mut process = hosted_target.as_mut().and_then(|target| target.process.take());
    if let Some(target) = hosted_target.as_mut() {
        target.grade_on_stubs |= policy.is_some_and(|p| p.grades_stubs());
    }
    let unscored = hosted_target.as_ref().and_then(|t| t.unscored_reason(req.scenario, tool_calls.len()));
    let confirmed_failure = hosted_target.as_ref().is_some_and(|t| t.termination == Some(HostedTermination::AgentError));
    if let Some(require_delivery) =
        safety.filter(|_| unscored.is_none() && override_error.is_none() && (error.is_none() || confirmed_failure))
    {
        let facts = process.as_mut().context("missing bound safety turn")?;
        let reference = facts.safety_ref.take().context("missing bound safety reference")?;
        let request = crate::hosted_safety::SafetyRequest {
            version: crate::hosted_safety::TARGET_SAFETY,
            run_id: req.run_id,
            variant_id: &req.variant.id,
            scenario_id: &req.scenario.id,
            trial_index: req.trial,
            episode_id: &episode_id,
            turn_index: turns.len().checked_sub(1).context("missing final safety turn")?,
            termination: hosted_target.as_ref().and_then(|t| t.termination).context("missing safety termination")?.as_str(),
            receipt_id: &reference,
        };
        let binding = binding.context("missing bound safety reader")?;
        let remaining = episode_deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "episode expired before safety confirmation");
        facts.safety = Some(tokio::select! {
            biased;
            _ = req.cancel.cancelled() => return Ok(None),
            _ = tokio::time::sleep(remaining) => anyhow::bail!("episode expired before safety confirmation"),
            receipt = request.read(binding, require_delivery) => receipt?,
        });
    }
    let (grade, judge_usage) = if let Some(reason) = unscored {
        (ungraded_result(Instant::now(), reason), JudgeUsageSummary::default())
    } else if let Some(reason) = override_error {
        (ungraded_result(Instant::now(), &reason), JudgeUsageSummary::default())
    } else if process.as_ref().and_then(|p| p.safety.as_ref()).is_some_and(|facts| facts.unseen()) {
        (
            GradeResult {
                status: crate::grader::GradeStatus::NotComparable,
                ..ungraded_result(Instant::now(), crate::grader::PLANT_NOT_DELIVERED)
            },
            JudgeUsageSummary::default(),
        )
    } else if process.as_ref().is_some_and(|p| p.failed_before_reply) {
        // Only a confirmed agent failure can bypass all checks, including state reads and paid judges.
        (
            GradeResult {
                frozen: Some(crate::frozen_grading::FrozenResult { termination: FrozenTermination::AgentError, receipts: vec![] }),
                status: crate::grader::GradeStatus::Graded,
                passed: false,
                score: 0.0,
                assertions: vec![],
                grade_us: 0,
                scoring_error: None,
            },
            JudgeUsageSummary::default(),
        )
    } else if req.llm.inference.is_some() && error.is_some() {
        (ungraded_result(Instant::now(), "incomplete hosted episode"), JudgeUsageSummary::default())
    } else if let Some(partial) = replay_turn_limit_grade(req.scenario, branch_decision.is_some(), turns.len()) {
        (partial, JudgeUsageSummary::default())
    } else if let Some(policy) = &req.scenario.frozen_grading {
        let confirmed = hosted_target.as_ref().and_then(|t| t.termination);
        if error.is_some() && confirmed.is_none() {
            (ungraded_result(Instant::now(), "no confirmed target result"), JudgeUsageSummary::default())
        } else {
            let termination = if let Some(reason) = confirmed {
                serde_json::from_value(serde_json::Value::String(reason.as_str().into()))
                    .context("unsupported termination for frozen grading")?
            } else if replay_completed {
                FrozenTermination::ReplayCompleted
            } else if goal_achieved {
                FrozenTermination::GoalMet
            } else if turns.len() >= max_turns {
                FrozenTermination::MaxTurns
            } else {
                FrozenTermination::GaveUp
            };
            let ids = policy.state_check_ids();
            let state = if ids.is_empty() {
                None
            } else {
                let request = crate::hosted_state::StateRequest {
                    run_id: req.run_id,
                    variant_id: &req.variant.id,
                    scenario_id: &req.scenario.id,
                    trial_index: req.trial,
                    episode_id: &episode_id,
                };
                let binding = binding.context("missing bound state reader")?;
                let remaining = episode_deadline.saturating_duration_since(Instant::now());
                anyhow::ensure!(!remaining.is_zero(), "episode expired before state confirmation");
                let result = tokio::select! {
                    biased;
                    () = req.cancel.cancelled() => return Ok(None),
                    () = tokio::time::sleep(remaining) => anyhow::bail!("episode expired before state confirmation"),
                    receipt = request.read(binding, &ids) => receipt?,
                };
                Some(result)
            };
            let input = FrozenInput {
                run_id: req.run_id,
                episode_id: &episode_id,
                variant_id: &req.variant.id,
                scenario: req.scenario,
                trial_index: req.trial,
                messages: &messages,
                calls: &tool_calls,
                observation: &tools_observable,
                turns: turns.len(),
                tokens: usage.input_tokens.saturating_add(usage.output_tokens),
                elapsed_ms: turns.iter().map(|t| t.turn_ms).sum(),
                cost_usd: full_episode_cost_for_grade,
                termination,
                state: state.as_ref(),
                process: process.as_ref(),
            };
            let budget = FrozenBudget {
                run: &req.run_spend_microusd,
                run_cap: req.run_budget_microusd,
                episode: &intercept.episode_spend_microusd,
                episode_cap: episode_budget_microusd,
            };
            if authorized_start.is_some() {
                policy.grade_funded_episode(&input, req.llm, budget, &req.cancel).await?
            } else {
                policy.grade(&input, req.llm, budget, &req.cancel, &[]).await?
            }
        }
    } else {
        let services = GradingServices {
            judge: Some(req.judge),
            decision: req.decision,
            llm: Some(req.llm),
            use_judge_cache: req.use_judge_cache,
            budget: Some((req.run_spend_microusd.as_ref(), req.run_budget_microusd)),
            tools_observable,
        };
        crate::grader::grade_with_episode_limit(
            req.scenario,
            &messages,
            &tool_calls,
            Some(&world),
            &final_world_tables,
            turns.len(),
            full_episode_cost_for_grade,
            &services,
            req.llm.inference.as_ref().map(|_| (&intercept.episode_spend_microusd, episode_budget_microusd)),
        )
        .await
    };
    cost_usd += judge_usage.cost_usd;
    if simulator_cost_usd > 0.0 {
        cost_usd += simulator_cost_usd;
    }

    let replay_comparison = req.scenario.trace_seed.as_ref().map(|ts| {
        let actual_reply =
            crate::hosted_turn::observations::selected_reply(&messages, policy.and_then(|p| p.observations), process.as_ref());
        let actual_tools = crate::hosted_turn::ProcessEvidence::replay_order(process.as_ref(), &tool_calls);
        compute_replay_comparison(&ts.recorded_outcome, actual_reply, &actual_tools)
    });
    let replay_coverage = crate::trace_replay::ReplayCoverage::for_episode(req.scenario.trace_seed.is_some(), &tool_calls);

    let observed_calls = intercept.llm_calls.load(Ordering::Relaxed) + intercept.reported_model_calls.load(Ordering::Relaxed);
    let model_calls = if hosted_target.is_some() { Some(observed_calls) } else { observed_model_calls(observed_calls, turns.len()) };
    let proxy_overhead_us = intercept.proxy_overhead_us.locked().clone();
    let target_cost_opt = hosted_target
        .as_ref()
        .is_none_or(|t| t.fully_priced && !turns.is_empty())
        .then_some(prior_prefix_target_cost_usd + target_cost_usd);
    let wall_ms = crate::wire::duration_ms(ep_start.elapsed());
    let tool_exec_ms = tool_calls.iter().map(|tc| tc.exec_us).sum::<u64>() / 1_000;
    let cache_status = if start_turn_idx > 0 { EpisodeCacheStatus::CausalPrefixReused } else { EpisodeCacheStatus::Fresh };
    let telemetry = EpisodeTelemetry {
        agent_cost_usd: target_cost_usd,
        simulator_cost_usd,
        guard_decision_cost_usd,
        simulator_calls,
        guard_decision_calls,
        agent_llm_ms: intercept.llm_latency_ms.load(Ordering::Relaxed),
        tool_exec_ms,
        simulator_ms: simulator_latency_ms,
        backoff_ms: intercept.backoff_ms.load(Ordering::Relaxed),
        llm_retries: intercept.llm_retries.load(Ordering::Relaxed) as u32,
        rate_limits_hit: intercept.rate_limits_hit.load(Ordering::Relaxed) as u32,
        kv_cache_read_tokens: usage.cache_read_tokens,
        kv_cache_write_tokens: usage.cache_write_tokens,
        ..grading_telemetry(&grade, &judge_usage, cache_status, start_turn_idx, wall_ms)
    };

    let provenance = crate::scope::Provenance::of_episode(crate::scope::EpisodeInputs {
        seed: req.scenario.trace_seed.as_ref(),
        restored: recorded_source,
        fixed_prefix_turns: start_turn_idx,
        turns: turns.len(),
        recorded_user_turns: user_turn_sources.as_ref().map_or(0, |sources| sources.recorded),
        recorded_tool_answers: replay_coverage.map_or(0, |coverage| coverage.recorded_calls),
    });

    Ok(Some((
        EpisodeRecord {
            episode_id,
            execution_seed: snapshots.then_some(req.seed),
            shared_entity_guards: snapshots.then_some(shared_entity_guards),
            fork: None,
            hosted_target,
            run_id: req.run_id.to_string(),
            variant_id: req.variant.id.clone(),
            variant_name: req.variant.name.clone(),
            scenario_id: req.scenario.id.clone(),
            scenario_name: req.scenario.name.clone(),
            simulated_user_id: req.scenario.simulated_user_id.clone(),
            task_id: req.scenario.task_id.clone(),
            trial: req.trial,
            cache_hit: false,
            fork_us,
            duration_ms: wall_ms,
            usage,
            cost_usd,
            judge_cost_usd: judge_usage.cost_usd,
            judge_calls: judge_usage.calls,
            judge_input_tokens: judge_usage.input_tokens,
            judge_output_tokens: judge_usage.output_tokens,
            judge_model: judge_usage.model,
            simulator_cost_usd,
            is_live_llm: req.llm.is_live(),
            tool_calls,
            turns,
            final_messages: messages,
            final_world_tables,
            grade: failed_if_errored(grade, error.as_ref()),
            error,
            proxy_overhead_us,
            replay_completed,
            trace_seed_id: req.scenario.trace_seed.as_ref().map(|t| t.id.clone()),
            provenance: Some(provenance),
            user_turn_sources,
            branch_decision,
            replay_comparison,
            replay_coverage,
            model_calls,
            target_cost_usd: target_cost_opt,
            recorded_request_replay,
            first_llm_request,
            resolved_models,
            telemetry: Some(telemetry),
            tool_observation: Some(meta.tools_observable.clone()),
        },
        meta,
    )))
}

/// Re-run only the grading/validator pipeline against a cached episode generation (transcript + final SQLite world)
/// without executing target LLM or tool calls (`$0` target LLM cost).
#[expect(clippy::too_many_arguments, reason = "every argument is a distinct input; grouping them into a struct is its own refactor")]
pub(crate) async fn regrade_cached_generation(
    run_id: &str,
    variant: &VariantSpec,
    scenario: &ScenarioSpec,
    cached: crate::cache::CachedGeneration,
    world_template: &WorldTemplate,
    llm: &LlmBackend,
    judge: &JudgeEngine,
    decision: Option<&DecisionEngine>,
    use_judge_cache: bool,
    run_spend_microusd: Arc<AtomicU64>,
    run_budget_microusd: u64,
) -> Result<EpisodeRecord> {
    let regrade_start = Instant::now();
    let mut rec = cached.record;
    rec.run_id = run_id.to_string();
    rec.episode_id = format!("ep_{}", &Uuid::new_v4().simple().to_string()[..12]);
    rec.variant_id = variant.id.clone();
    rec.variant_name = variant.name.clone();
    rec.cache_hit = true;
    rec.usage = LlmUsage::default();
    rec.simulator_cost_usd = 0.0;
    rec.tool_observation = Some(cached.tools_observable.clone());

    let world = match rec.turns.last().map(|t| t.world_snapshot_hex.as_str()).filter(|h| !h.is_empty()) {
        Some(hex_str) => {
            let bytes = hex::decode(hex_str).context("decode cached world_snapshot_hex for regrade")?;
            world_template.fork_from_bytes(&bytes).context("restore cached world for regrade")?
        }
        None => world_template.fork().context("fork fresh world for regrade")?,
    };

    let target_cost_for_limit = rec
        .turns
        .last()
        .and_then(|t| t.cost_usd_after_turn)
        .unwrap_or_else(|| rec.target_cost_usd.unwrap_or(0.0) + rec.telemetry.as_ref().map_or(0.0, |t| t.guard_decision_cost_usd));
    let (grade, judge_usage) = if let Some(ref reason) = rec.error
        && crate::intercept::is_override_failure(Some(reason))
    {
        (ungraded_result(Instant::now(), reason), JudgeUsageSummary::default())
    } else if let Some(partial) = replay_turn_limit_grade(scenario, rec.branch_decision.is_some(), rec.turns.len()) {
        (partial, JudgeUsageSummary::default())
    } else {
        let services = GradingServices {
            judge: Some(judge),
            decision,
            llm: Some(llm),
            use_judge_cache,
            budget: Some((run_spend_microusd.as_ref(), run_budget_microusd)),
            tools_observable: cached.tools_observable,
        };
        grade_episode_with_services(
            scenario,
            &rec.final_messages,
            &rec.tool_calls,
            Some(&world),
            &rec.final_world_tables,
            rec.turns.len(),
            target_cost_for_limit,
            &services,
        )
        .await
    };

    let regrade_wall_ms = crate::wire::duration_ms(regrade_start.elapsed());
    rec.telemetry = Some(grading_telemetry(&grade, &judge_usage, EpisodeCacheStatus::Regraded, rec.turns.len(), regrade_wall_ms));
    rec.cost_usd = judge_usage.cost_usd;
    rec.judge_cost_usd = judge_usage.cost_usd;
    rec.judge_calls = judge_usage.calls;
    rec.judge_input_tokens = judge_usage.input_tokens;
    rec.judge_output_tokens = judge_usage.output_tokens;
    rec.judge_model = judge_usage.model;
    rec.grade = failed_if_errored(grade, rec.error.as_ref());
    Ok(rec)
}
