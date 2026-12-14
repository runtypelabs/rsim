//! Policy-driven simulated users. One call means one provider operation, not
//! permission to generate another turn or to retry an unknown outcome.

use crate::hosted_turn::{HostedEpisode, HostedTermination, HostedTurnBinding, Isolation};
use crate::intercept::{EpisodeIntercept, settle_budget};
use crate::spec::{ScenarioSpec, budget_microusd};
use crate::trace_replay::{BranchDecision, BranchReason, TraceSeedMode, UserTurnSources, decide_branch, should_branch_to_simulated_user};
use anyhow::{Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::LazyLock;

pub const FROZEN_USER: &str = "frozen-user/v1";

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenUserPolicy {
    mode: Mode,
    pub(crate) generate_opening: bool,
    hold_open_questions: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Reply,
    CheckThenReply,
    Fused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Opening,
    Check,
    Reply,
    Fused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Problem {
    Malformed,
    RoleFlip,
    EmptyMessage,
    UnofferedAction,
    OpenQuestion,
    Unavailable,
    SpendCap,
    CreditExhausted,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRequest<'a> {
    pub run_id: &'a str,
    variant_id: &'a str,
    scenario_id: &'a str,
    trial_index: usize,
    turn_index: usize,
    kind: Kind,
    attempt: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_reason: Option<Problem>,
}

debug_fields!(UserRequest<'_>, trial_index, turn_index, attempt);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserReceipt {
    run_id: String,
    variant_id: String,
    scenario_id: String,
    trial_index: usize,
    turn_index: usize,
    kind: Kind,
    attempt: u8,
    episode_id: String,
    isolation: Isolation,
    overlay: bool,
    result: Verdict,
    usage: UserUsage,
}

debug_fields!(UserReceipt, trial_index, turn_index, attempt, overlay);

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Verdict {
    Check {
        done: bool,
    },
    Problem {
        problem: Problem,
    },
    Reply {
        status: Status,
        message: String,
        #[serde(default, rename = "openQuestion")]
        open_question: bool,
        #[serde(rename = "actionId")]
        action_id: Option<String>,
    },
}

#[derive(PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Continue,
    GoalMet,
    GaveUp,
}

#[derive(Default, Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserUsage {
    pub model: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
    pub duration_ms: f64,
}

impl UserUsage {
    fn add(&mut self, usage: UserUsage, accounts: &EpisodeIntercept) -> Result<()> {
        ensure!(!usage.model.trim().is_empty() && (self.model.is_empty() || usage.model == self.model), "simulator model mismatch");
        ensure!(
            usage.calls <= 1
                && usage.input_tokens <= 1_000_000_000
                && usage.output_tokens <= 1_000_000_000
                && usage.cache_read_tokens.saturating_add(usage.cache_write_tokens) <= usage.input_tokens
                && (0.0..=1_000_000.0).contains(&usage.cost_usd)
                && (0.0..=1_000_000.0).contains(&usage.duration_ms),
            "invalid simulator usage"
        );
        ensure!(
            usage.calls == 1 || (usage.input_tokens == 0 && usage.output_tokens == 0 && usage.cost_usd == 0.0 && usage.duration_ms == 0.0),
            "a shared simulator result cannot charge usage"
        );
        self.model = usage.model;
        self.calls += usage.calls;
        self.input_tokens += usage.input_tokens;
        self.output_tokens += usage.output_tokens;
        self.cache_read_tokens += usage.cache_read_tokens;
        self.cache_write_tokens += usage.cache_write_tokens;
        self.duration_ms += usage.duration_ms;
        let before = budget_microusd(self.cost_usd);
        self.cost_usd += usage.cost_usd;
        let delta = budget_microusd(self.cost_usd) - before;
        settle_budget(&accounts.episode_spend_microusd, 0, delta);
        settle_budget(&accounts.run_spend_microusd, 0, delta);
        Ok(())
    }
}

impl UserReceipt {
    fn apply(self, input: &UserRequest<'_>, episode: &mut Option<HostedEpisode>, accounts: &EpisodeIntercept) -> Result<Verdict> {
        ensure!(
            self.run_id == input.run_id
                && self.variant_id == input.variant_id
                && self.scenario_id == input.scenario_id
                && self.trial_index == input.trial_index
                && self.turn_index == input.turn_index
                && self.kind == input.kind
                && self.attempt == input.attempt
                && !self.episode_id.trim().is_empty()
                && episode.as_ref().is_none_or(|e| e.episode_id == self.episode_id && e.termination.is_none()),
            "simulator receipt identity mismatch"
        );
        let receipt = episode.get_or_insert_with(|| HostedEpisode::new(self.episode_id, self.isolation, self.overlay));
        receipt.simulator.add(self.usage, accounts)?;
        if receipt.over_budget(accounts, matches!(self.result, Verdict::Problem { problem: Problem::SpendCap })) {
            return Ok(Verdict::Problem { problem: Problem::SpendCap });
        }
        Ok(self.result)
    }
}

#[derive(Default)]
pub(crate) struct UserStep {
    pub message: Option<String>,
    pub stop: Option<HostedTermination>,
}

impl UserStep {
    fn stop(reason: HostedTermination) -> Self {
        Self { message: None, stop: Some(reason) }
    }
}

pub(crate) fn normalize(text: &str) -> String {
    static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").expect("the separator pattern is a valid regex"));
    SEPARATORS.replace_all(&text.to_lowercase(), " ").trim().to_owned()
}

/// A bound comparison carries the facts needed for branching, not the original assistant turn.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ReplayAlignment {
    Unscored {},
    Compared { similarity_milli: u16, negation_changed: bool, new_question: bool },
}

impl ReplayAlignment {
    pub(crate) fn validate(self) -> Result<()> {
        if let Self::Compared { similarity_milli, .. } = self {
            ensure!(similarity_milli <= 1000, "invalid replay similarity");
        }
        Ok(())
    }

    fn decision(self) -> (bool, BranchReason, Option<f64>) {
        match self {
            Self::Unscored {} => (false, BranchReason::Aligned, None),
            Self::Compared { similarity_milli, negation_changed, new_question } => {
                decide_branch(f64::from(similarity_milli) / 1000.0, negation_changed, new_question, 0.2)
            }
        }
    }
}

pub(crate) struct FrozenUser<'a> {
    policy: FrozenUserPolicy,
    run_id: &'a str,
    variant_id: &'a str,
    scenario: &'a ScenarioSpec,
    trial_index: usize,
    binding: &'a dyn HostedTurnBinding,
    seen: HashSet<String>,
    pub sources: Option<UserTurnSources>,
    pub branch: Option<BranchDecision>,
}

impl<'a> FrozenUser<'a> {
    pub(crate) fn new(
        run_id: &'a str,
        variant_id: &'a str,
        scenario: &'a ScenarioSpec,
        trial_index: usize,
        binding: &'a dyn HostedTurnBinding,
        messages: &[Value],
    ) -> Option<Self> {
        let policy = scenario.frozen_user?;
        let seen = messages
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_str())
            .map(normalize)
            .filter(|s| !s.is_empty())
            .collect();
        Some(Self {
            policy,
            run_id,
            variant_id,
            scenario,
            trial_index,
            binding,
            seen,
            branch: None,
            sources: scenario
                .trace_seed
                .as_ref()
                .map(|_| UserTurnSources { recorded: usize::from(!policy.generate_opening), simulated: 0 }),
        })
    }

    pub(crate) fn needs_alignment(&self, index: usize) -> bool {
        self.branch.is_none()
            && self.scenario.trace_seed.as_ref().is_some_and(|seed| {
                seed.mode == TraceSeedMode::HybridBranch
                    && seed.recorded_outcome.reply_commitment.is_some()
                    && seed.recorded_follow_up_turns.get(index).is_some_and(|next| !next.next_user_message.trim().is_empty())
            })
    }

    fn recorded(&mut self, turn: usize, last: &str, alignment: Option<ReplayAlignment>) -> Option<UserStep> {
        let seed = self.scenario.trace_seed.as_ref()?;
        if seed.mode != TraceSeedMode::HybridBranch || self.branch.is_some() {
            return None;
        }
        let next = seed.recorded_follow_up_turns.get(turn - 1);
        if turn >= self.scenario.max_turns && next.is_some() {
            return Some(UserStep::stop(HostedTermination::MaxTurns));
        }
        let (diverged, reason, similarity) = alignment.map(ReplayAlignment::decision).unwrap_or_else(|| {
            should_branch_to_simulated_user(
                next.and_then(|n| n.recorded_assistant_reply.as_deref()),
                last,
                next.map(|n| n.next_user_message.as_str()),
                0.2,
            )
        });
        if !diverged && let Some(next) = next {
            if let Some(sources) = &mut self.sources {
                sources.recorded += 1;
            }
            self.seen.insert(normalize(&next.next_user_message));
            return Some(UserStep { message: Some(next.next_user_message.clone()), stop: None });
        }
        self.branch = Some(BranchDecision { turn_index: turn, reason, similarity });
        (turn >= self.scenario.max_turns).then(|| UserStep::stop(HostedTermination::ReplayCompleted))
    }

    async fn ask(
        &self,
        kind: Kind,
        turn_index: usize,
        episode: &mut Option<HostedEpisode>,
        accounts: &EpisodeIntercept,
    ) -> Result<Verdict> {
        let mut retry_reason = None;
        let mut held = None;
        for attempt in 0..2 {
            if let Some(receipt) = episode.as_mut()
                && receipt.budget_stop(accounts).await
            {
                return Ok(Verdict::Problem { problem: Problem::SpendCap });
            }
            let request = UserRequest {
                run_id: self.run_id,
                variant_id: self.variant_id,
                scenario_id: &self.scenario.id,
                trial_index: self.trial_index,
                turn_index,
                kind,
                attempt,
                retry_reason,
            };
            let result = self.binding.simulate(&request).await?.apply(&request, episode, accounts)?;
            match result {
                Verdict::Problem { problem: Problem::Unavailable | Problem::SpendCap | Problem::CreditExhausted } => return Ok(result),
                Verdict::Problem { problem } => {
                    ensure!(
                        problem != Problem::OpenQuestion && (kind != Kind::Check || problem == Problem::Malformed),
                        "unexpected simulator retry"
                    );
                    retry_reason = Some(problem);
                }
                Verdict::Check { done } => {
                    ensure!(kind == Kind::Check || (done && kind == Kind::Fused), "unexpected simulator check");
                    return Ok(result);
                }
                Verdict::Reply { status, message, open_question, action_id } => {
                    ensure!(
                        kind != Kind::Check
                            && action_id.as_ref().is_none_or(|id| !id.trim().is_empty())
                            && (status != Status::Continue || !message.trim().is_empty() || action_id.is_some())
                            && (!open_question || !message.trim().is_empty()),
                        "invalid simulator reply"
                    );
                    if open_question
                        && self.policy.hold_open_questions
                        && turn_index < self.scenario.max_turns
                        && status != Status::Continue
                    {
                        held = Some(Verdict::Reply { status: Status::Continue, message, open_question: true, action_id });
                        retry_reason = Some(Problem::OpenQuestion);
                    } else {
                        return Ok(Verdict::Reply { status, message, open_question: held.is_some(), action_id });
                    }
                }
            }
        }
        Ok(held.unwrap_or(Verdict::Problem { problem: Problem::Malformed }))
    }

    pub(crate) async fn advance(
        &mut self,
        turn: usize,
        messages: &[Value],
        episode: &mut Option<HostedEpisode>,
        accounts: &EpisodeIntercept,
    ) -> Result<UserStep> {
        use HostedTermination as End;
        let kind = if turn == 0 {
            if !self.policy.generate_opening {
                return Ok(UserStep::default());
            }
            Kind::Opening
        } else {
            let last = messages
                .iter()
                .rev()
                .filter(|m| m["role"] == "assistant")
                .filter_map(|m| m["content"].as_str())
                .find(|text| !text.trim().is_empty())
                .unwrap_or_default();
            let alignment = episode.as_mut().and_then(|ep| ep.replay_alignment.take());
            ensure!(self.needs_alignment(turn - 1) == alignment.is_some(), "replay alignment mismatch");
            if let Some(next) = self.recorded(turn, last, alignment) {
                return Ok(next);
            }
            match self.policy.mode {
                Mode::Reply => Kind::Reply,
                Mode::Fused => Kind::Fused,
                Mode::CheckThenReply => match self.ask(Kind::Check, turn, episode, accounts).await? {
                    Verdict::Check { done: false } => Kind::Reply,
                    Verdict::Check { done: true } => return Ok(UserStep::stop(End::GoalMet)),
                    Verdict::Problem { problem } => return Ok(UserStep::stop(problem.termination())),
                    Verdict::Reply { .. } => anyhow::bail!("unexpected reply in simulator check"),
                },
            }
        };
        let mut step = match self.ask(kind, turn, episode, accounts).await? {
            Verdict::Problem { problem } => return Ok(UserStep::stop(problem.termination())),
            Verdict::Check { done: true } => return Ok(UserStep::stop(End::GoalMet)),
            Verdict::Check { done: false } => anyhow::bail!("fused simulator result has no reply"),
            Verdict::Reply { status, message, open_question: held_open, action_id } => {
                let mut key = normalize(&message);
                if let Some(id) = action_id {
                    let _ = write!(key, " [{turn}:{id}]");
                }
                let stop = match status {
                    Status::Continue if turn >= self.scenario.max_turns => return Ok(UserStep::stop(End::MaxTurns)),
                    Status::Continue if self.seen.insert(key) => None,
                    Status::Continue if held_open => Some(End::GoalMet),
                    Status::Continue => return Ok(UserStep::stop(End::Stalled)),
                    _ if turn == 0 => return Ok(UserStep::stop(End::SimulatorError)),
                    Status::GoalMet => Some(End::GoalMet),
                    Status::GaveUp => Some(End::GaveUp),
                };
                UserStep { message: (!message.is_empty() || stop.is_none()).then_some(message), stop }
            }
        };
        if step.stop.is_none()
            && let Some(receipt) = episode.as_mut()
            && receipt.budget_stop(accounts).await
        {
            step = UserStep::stop(End::SpendCap);
        }
        if step.message.is_some()
            && let Some(sources) = &mut self.sources
        {
            sources.simulated += 1;
        }
        Ok(step)
    }
}

impl Problem {
    fn termination(self) -> HostedTermination {
        match self {
            Self::SpendCap => HostedTermination::SpendCap,
            Self::CreditExhausted => HostedTermination::CreditExhausted,
            _ => HostedTermination::SimulatorError,
        }
    }
}
