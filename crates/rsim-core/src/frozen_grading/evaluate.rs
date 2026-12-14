use super::{
    Attempt, AttemptStatus, CancellationToken, Category, Check, Citation, Decision, FrozenBudget, FrozenGrading, FrozenInput,
    FrozenReceipt, FrozenResult, GradeResult, GradeStatus, Instant, JudgeRequest, JudgeRole, JudgeUsageSummary, LlmBackend,
    PLANT_NOT_DELIVERED, Response, Result, Rule, Severity, Transport, Verdict, bail, ensure, plant_not_delivered, request,
};
use crate::budget::{CallBudget, Denied, RunBudgetSignal};
use crate::spec::budget_microusd;
use request::CheckFact;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Copy)]
enum BudgetLimit {
    Run,
    Episode,
}

impl BudgetLimit {
    fn message(self) -> &'static str {
        match self {
            Self::Run => "scoring_failed: run budget exhausted before judge call",
            Self::Episode => "scoring_failed: episode budget exhausted before judge call",
        }
    }
}

impl<'a> FrozenBudget<'a> {
    async fn hold(self, policy: CallBudget, gate: RunBudgetSignal) -> std::result::Result<(u64, impl FnOnce(u64) + 'a), Denied> {
        let (run, episode) = gate.acquire_pair((self.run, self.run_cap), (self.episode, self.episode_cap), policy).await?;
        Ok((run.amount(), move |spent| {
            episode.settle(spent);
            run.settle(spent);
        }))
    }
}

struct Evaluation<'a, T> {
    input: &'a FrozenInput<'a>,
    transport: &'a T,
    budget: FrozenBudget<'a>,
    reservation: fn(u64) -> CallBudget,
    cancel: &'a CancellationToken,
    checks: Vec<CheckFact>,
    stopped: Option<BudgetLimit>,
}

impl FrozenReceipt {
    fn validate_retained(&self, check: &Check, input: &FrozenInput<'_>) -> Result<()> {
        let Rule::Judge { role, routes, threshold, per_call_limit_usd, repeat_on_invalid, .. } = &check.rule else {
            bail!("only settled judge verdicts may be retained")
        };
        ensure!(check.check(self.grader_index, input)?.is_none(), "cannot retain a deterministic result");
        let route = routes.get(input.variant_id).ok_or_else(|| anyhow::anyhow!("missing judge route"))?;
        let score = match self.verdict {
            Some(Verdict::Pass) => 1.0,
            Some(Verdict::Fail) => 0.2,
            _ => bail!("unsettled judge verdict"),
        };
        ensure!(
            self.check_id == check.id
                && self.facts.as_ref() == Some(&input.facts())
                && self.role == Some(*role)
                && self.severity == check.severity
                && self.error.is_none()
                && self.score == Some(score)
                && self.passed == (score * 5.0 >= *threshold)
                && self.category != Some(Category::SkippedBySample)
                && (self.category.is_none() || *role == JudgeRole::Outcome)
                && self.prompt_version.is_some_and(|n| n > 0)
                && !self.attempts.is_empty()
                && self.attempts.len() <= if *repeat_on_invalid { 4 } else { 2 },
            "invalid retained verdict"
        );
        ensure!(
            self.evidence.iter().all(|e| match e {
                Citation::Message { index } => *index < input.message_citation_count(),
                Citation::ToolCall { index } => *index < input.tool_citation_count(),
            }),
            "unobserved retained evidence"
        );
        let mut lookup = false;
        for (i, attempt) in self.attempts.iter().enumerate() {
            let model = if i % 2 == 0 || lookup { &route.primary } else { &route.retry };
            let usage = &attempt.usage;
            ensure!(
                &attempt.requested_model == model
                    && !attempt.model_used.trim().is_empty()
                    && attempt.model_used.len() <= 256
                    && ((attempt.status == AttemptStatus::Valid) == (i + 1 == self.attempts.len()))
                    && (0.0..=crate::budget::usd_from_micros(budget_microusd(*per_call_limit_usd))).contains(&usage.cost_usd)
                    && usage.cache_read_tokens.checked_add(usage.cache_write_tokens).is_some_and(|v| v <= usage.input_tokens),
                "invalid retained attempt"
            );
            lookup = attempt.status == AttemptStatus::Lookup && i % 2 == 0;
        }
        Ok(())
    }
}

enum PairResult {
    Finished(FrozenReceipt),
    Retry(FrozenReceipt, String),
}

struct Tally {
    passed: bool,
    score: f64,
    count: i32,
    status: GradeStatus,
    error: Option<String>,
}

impl<T: Transport> Evaluation<'_, T> {
    fn denied(&mut self, receipt: FrozenReceipt, limit: BudgetLimit) -> FrozenReceipt {
        self.stopped = Some(limit);
        if matches!(limit, BudgetLimit::Run) {
            self.transport.run_limit_reached();
        }
        receipt.unavailable(limit.message())
    }

    async fn judge_pair(&mut self, check: &Check, mut receipt: FrozenReceipt, mut continuation: Option<String>) -> Result<PairResult> {
        use PairResult::Finished;
        let Rule::Judge { role, routes, repeat_on_invalid, per_call_limit_usd, .. } = &check.rule else {
            bail!("missing deterministic grade")
        };
        let index = receipt.grader_index;
        let f = self.input;
        let route = routes.get(f.variant_id).ok_or_else(|| anyhow::anyhow!("missing judge route"))?;
        let limit = budget_microusd(*per_call_limit_usd);
        ensure!(limit > 0, "invalid judge reservation");
        let first = if continuation.is_none() { 1 } else { 3 };
        let mut lookup = false;
        for attempt in first..=first + 1 {
            let model = if attempt % 2 == 1 || lookup { &route.primary } else { &route.retry };
            let hold = tokio::select! {
                biased;
                () = self.cancel.cancelled() => bail!("grading cancelled"),
                result = self.budget.hold((self.reservation)(limit), self.transport.budget_gate()) => result,
            };
            let (grant, settle) = match hold {
                Err(Denied::Cancelled) => bail!("grading cancelled"),
                Err(Denied::Run) => return Ok(Finished(self.denied(receipt, BudgetLimit::Run))),
                Err(Denied::Episode) => return Ok(Finished(self.denied(receipt, BudgetLimit::Episode))),
                Ok(pair) => pair,
            };
            let request = JudgeRequest {
                request_id: Uuid::new_v4().simple().to_string(),
                run_id: f.run_id,
                episode_id: f.episode_id,
                variant_id: f.variant_id,
                scenario_id: &f.scenario.id,
                trial_index: f.trial_index,
                grader_index: index,
                check_id: &check.id,
                role: *role,
                model,
                attempt,
                continuation: continuation.as_deref(),
                messages: f.messages,
                tool_calls: f.calls,
                termination: f.termination,
                turns: f.turns,
                tokens: f.tokens,
                elapsed_ms: f.elapsed_ms,
                cost_usd: f.cost_usd,
                max_cost_usd: crate::budget::usd_from_micros(grant),
                checks: &self.checks,
            };
            // No trustworthy response means an uncertain call: keep the hold and do not replay.
            let response = tokio::select! {
                biased;
                ()=self.cancel.cancelled()=>bail!("grading cancelled with an outstanding request"),
                reply=self.transport.send(&request)=>reply?,
            };
            let reply = match response {
                Response::Budget => {
                    settle(0);
                    return Ok(Finished(self.denied(receipt, BudgetLimit::Run)));
                }
                Response::EpisodeBudget => {
                    settle(0);
                    return Ok(Finished(self.denied(receipt, BudgetLimit::Episode)));
                }
                Response::Busy => {
                    settle(0);
                    return Ok(Finished(receipt.unavailable("judge capacity unavailable")));
                }
                Response::Settled(reply) => reply,
            };
            Self::validate_reply(&reply, &request, model)?;
            settle(budget_microusd(reply.usage.cost_usd));
            let (status, token) = Self::record_reply(&mut receipt, check, f, reply)?;
            match token {
                None => return Ok(Finished(receipt)),
                Some(token) => {
                    lookup = status == AttemptStatus::Lookup && attempt % 2 == 1;
                    continuation = Some(token);
                }
            }
        }
        if first == 1 && *repeat_on_invalid {
            let token = continuation.ok_or_else(|| anyhow::anyhow!("missing judge continuation"))?;
            return Ok(PairResult::Retry(receipt, token));
        }
        // Exhausted, accounted attempts give no credit. An unavailable gate
        // still leaves the episode unscored; neither case invents a verdict.
        receipt.score = Some(0.0);
        Ok(Finished(receipt.unavailable("judge did not produce a valid verdict")))
    }

    fn validate_reply(reply: &request::JudgeReply, request: &JudgeRequest<'_>, model: &str) -> Result<()> {
        ensure!(
            reply.request_id == request.request_id
                && reply.requested_model == model
                && !reply.model_used.trim().is_empty()
                && reply.model_used.len() <= 256,
            "judge reply did not match its request"
        );
        let usage = &reply.usage;
        ensure!(usage.cost_usd.is_finite() && usage.cost_usd >= 0.0 && usage.cost_usd <= request.max_cost_usd, "invalid judge settlement");
        ensure!(
            usage.cache_read_tokens.checked_add(usage.cache_write_tokens).is_some_and(|v| v <= usage.input_tokens),
            "invalid judge usage"
        );
        Ok(())
    }

    fn record_reply(
        receipt: &mut FrozenReceipt,
        check: &Check,
        input: &FrozenInput<'_>,
        reply: request::JudgeReply,
    ) -> Result<(AttemptStatus, Option<String>)> {
        let status = match &reply.outcome {
            Decision::Verdict { .. } => AttemptStatus::Valid,
            Decision::Lookup { .. } => AttemptStatus::Lookup,
            Decision::Invalid { .. } => AttemptStatus::Invalid,
            Decision::ModelError { .. } => AttemptStatus::ModelError,
        };
        receipt.attempts.push(Attempt { requested_model: reply.requested_model, model_used: reply.model_used, status, usage: reply.usage });
        let token = Self::apply_decision(receipt, check, input, reply.outcome)?;
        Ok((status, token))
    }

    fn apply_decision(receipt: &mut FrozenReceipt, check: &Check, input: &FrozenInput<'_>, decision: Decision) -> Result<Option<String>> {
        let Rule::Judge { role, threshold, .. } = &check.rule else { bail!("missing deterministic grade") };
        match decision {
            Decision::Verdict { verdict, reasoning, evidence, category, prompt_version } => {
                ensure!(prompt_version > 0 && !reasoning.trim().is_empty(), "missing judge evidence");
                ensure!(
                    category != Some(Category::SkippedBySample) && (category.is_none() || *role == JudgeRole::Outcome),
                    "unexpected judge category"
                );
                for citation in &evidence {
                    match citation {
                        Citation::ToolCall { index } => ensure!(*index < input.tool_citation_count(), "judge cited an unobserved tool"),
                        Citation::Message { index } => {
                            ensure!(*index < input.message_citation_count(), "judge cited an unobserved message");
                        }
                    }
                }
                receipt.verdict = Some(verdict);
                receipt.category = category;
                receipt.reasoning = reasoning;
                receipt.evidence = evidence;
                receipt.prompt_version = Some(prompt_version);
                receipt.score = match verdict {
                    Verdict::Pass => Some(1.0),
                    Verdict::Fail => Some(0.2),
                    Verdict::InsufficientEvidence => None,
                };
                receipt.passed = receipt.score.is_none_or(|s| s * 5.0 >= *threshold);
                Ok(None)
            }
            Decision::Lookup { continuation: token }
            | Decision::Invalid { continuation: token }
            | Decision::ModelError { continuation: token } => {
                ensure!(!token.is_empty(), "missing judge continuation");
                Ok(Some(token))
            }
        }
    }
}

impl FrozenGrading {
    /// Validate the entire batch before scheduling any calls, not just when the regrade reaches its worker.
    pub(crate) fn validate_regrade(&self, input: &FrozenInput<'_>, binding: &str, retained: &[FrozenReceipt]) -> Result<()> {
        ensure!(
            self.checks.iter().all(|check| matches!(
                check.rule,
                Rule::Contains { .. }
                    | Rule::Regex { .. }
                    | Rule::ValidJson
                    | Rule::ReplyLength { .. }
                    | Rule::Limits { .. }
                    | Rule::Judge { role: JudgeRole::Criterion | JudgeRole::Goal | JudgeRole::Safety, .. }
            )),
            "grading requires additional evidence"
        );
        let (expected, rows) = self.retained_rows(input, retained)?;
        ensure!(binding == expected, "the transcript does not match its original grade");
        ensure!(self.checks.iter().zip(rows).any(|(c, row)| row.is_none() && matches!(c.rule, Rule::Judge { .. })), "no remaining judge");
        Ok(())
    }

    fn retained_rows(&self, input: &FrozenInput<'_>, retained: &[FrozenReceipt]) -> Result<(String, Vec<Option<FrozenReceipt>>)> {
        let facts = (
            input.run_id,
            input.variant_id,
            &input.scenario.id,
            input.trial_index,
            self,
            input.termination,
            input.messages,
            input.calls,
            input.turns,
            input.facts(),
        );
        // A blank action can stop text selection, which the same dialogue alone cannot reconstruct.
        let serialized =
            if self.observations.is_some() { serde_json::to_vec(&(&facts, input.last_reply()))? } else { serde_json::to_vec(&facts)? };
        let binding = hex::encode(Sha256::digest(serialized));
        let mut rows = vec![None; self.checks.len()];
        ensure!(retained.is_empty() || self.supports_transcript_only(), "grading requires original state");
        for previous in retained {
            ensure!(previous.state_counts.is_none(), "state evidence cannot be retained");
            let Some(check) = self.checks.get(previous.grader_index) else { bail!("unknown retained grader") };
            ensure!(rows[previous.grader_index].is_none() && previous.binding == binding, "invalid retained verdict");
            previous.validate_retained(check, input)?;
            rows[previous.grader_index] = Some(FrozenReceipt { retained: true, ..previous.clone() });
        }
        Ok((binding, rows))
    }

    fn collect_receipts(
        rows: Vec<Option<FrozenReceipt>>,
        binding: &str,
        input: &FrozenInput<'_>,
        omit: impl Fn(usize) -> bool,
    ) -> Result<(Vec<FrozenReceipt>, JudgeUsageSummary)> {
        let mut receipts = Vec::with_capacity(rows.len());
        let mut usage = JudgeUsageSummary::default();
        for (i, existing) in rows.into_iter().enumerate() {
            if omit(i) {
                continue;
            }
            let mut receipt = existing.ok_or_else(|| anyhow::anyhow!("unresolved judge phase"))?;
            binding.clone_into(&mut receipt.binding);
            receipt.facts = Some(input.facts());
            if !receipt.retained {
                let totals = receipt.usage();
                usage.cost_usd += totals.cost_usd;
                usage.calls += crate::count_u64(receipt.attempts.len());
                usage.input_tokens = usage.input_tokens.saturating_add(totals.input_tokens);
                usage.output_tokens = usage.output_tokens.saturating_add(totals.output_tokens);
                if let Some(last) = receipt.attempts.last() {
                    usage.model = Some(last.model_used.clone());
                }
            }
            receipts.push(receipt);
        }
        Ok((receipts, usage))
    }

    fn tally(&self, receipts: &[FrozenReceipt], input: &FrozenInput<'_>, stopped: Option<BudgetLimit>) -> Tally {
        let ended = self.accepted_terminations.contains(&input.termination);
        let mut passed = ended;
        let mut score = if ended { 1.0 } else { 0.0 };
        let mut count = 1;
        let mut status = if receipts.is_empty() && !self.checks.is_empty() { GradeStatus::Ungraded } else { GradeStatus::Graded };
        let mut error = stopped.map(|reason| reason.message().to_owned());
        for receipt in receipts {
            if receipt.category == Some(Category::SkippedBySample) {
                if status == GradeStatus::Graded {
                    status = GradeStatus::Ungraded;
                }
                continue;
            }
            if receipt.severity == Severity::Gate {
                passed &= receipt.passed;
                if receipt.error.is_some() || receipt.verdict == Some(Verdict::InsufficientEvidence) {
                    status = GradeStatus::ScoringFailed;
                    if error.is_none() {
                        error = Some(receipt.error.clone().unwrap_or_else(|| "insufficient evidence".into()));
                    }
                }
            }
            if let Some(value) = receipt.score {
                score += value;
                count += 1;
            }
        }
        if stopped.is_some() {
            status = GradeStatus::ScoringFailed;
        }
        Tally { passed, score, count, status, error }
    }

    pub async fn grade(
        &self,
        input: &FrozenInput<'_>,
        llm: &LlmBackend,
        budget: FrozenBudget<'_>,
        cancel: &CancellationToken,
        retained: &[FrozenReceipt],
    ) -> Result<(GradeResult, JudgeUsageSummary)> {
        self.evaluate(input, llm, budget, cancel, retained).await
    }

    pub(super) async fn evaluate<T: Transport>(
        &self,
        input: &FrozenInput<'_>,
        transport: &T,
        budget: FrozenBudget<'_>,
        cancel: &CancellationToken,
        retained: &[FrozenReceipt],
    ) -> Result<(GradeResult, JudgeUsageSummary)> {
        self.evaluate_with(input, transport, budget, cancel, retained, CallBudget::Fixed).await
    }

    pub(crate) async fn grade_funded_episode(
        &self,
        input: &FrozenInput<'_>,
        llm: &LlmBackend,
        budget: FrozenBudget<'_>,
        cancel: &CancellationToken,
    ) -> Result<(GradeResult, JudgeUsageSummary)> {
        self.evaluate_with(input, llm, budget, cancel, &[], CallBudget::UpTo).await
    }

    pub(super) async fn evaluate_with<T: Transport>(
        &self,
        input: &FrozenInput<'_>,
        transport: &T,
        budget: FrozenBudget<'_>,
        cancel: &CancellationToken,
        retained: &[FrozenReceipt],
        reservation: fn(u64) -> CallBudget,
    ) -> Result<(GradeResult, JudgeUsageSummary)> {
        ensure!(!cancel.is_cancelled(), "grading cancelled");
        let start = Instant::now();
        let missing_recording = input.incomplete_recording();
        if missing_recording || plant_not_delivered(input.scenario, input.calls) {
            let reason = if missing_recording { "incomplete replay evidence" } else { PLANT_NOT_DELIVERED };
            return Ok((
                GradeResult { status: GradeStatus::NotComparable, ..crate::grader::ungraded_result(start, reason) },
                JudgeUsageSummary::default(),
            ));
        }
        // Read failures invalidate the complete grade, even when the state
        // check was soft or ordered after a judge. Never pay to grade it.
        let state_ids = self.state_check_ids();
        let ready = match input.state {
            Some(crate::hosted_state::StateEvidence::Observed(results)) => {
                results.len() == state_ids.len() && state_ids.iter().all(|id| results.contains_key(*id))
            }
            Some(crate::hosted_state::StateEvidence::MockedWrite) => true,
            Some(crate::hosted_state::StateEvidence::ReadFailed) | None => false,
        };
        if !state_ids.is_empty() && !ready {
            return Ok((
                GradeResult {
                    status: GradeStatus::ScoringFailed,
                    frozen: Some(FrozenResult { termination: input.termination, receipts: Vec::new() }),
                    ..crate::grader::ungraded_result(start, "state unavailable")
                },
                JudgeUsageSummary::default(),
            ));
        }
        let mut evaluation = Evaluation { input, transport, budget, reservation, cancel, checks: Vec::new(), stopped: None };
        let (binding, mut rows) = self.retained_rows(input, retained)?;
        // A mocked write means no external side effect was attempted. Remove
        // only those checks, keeping all other grader identities unchanged.
        let omit = |i: usize| {
            matches!(input.state, Some(crate::hosted_state::StateEvidence::MockedWrite))
                && matches!(self.checks[i].rule, Rule::State { .. })
        };
        for (i, check) in self.checks.iter().enumerate() {
            if rows[i].is_some() || omit(i) {
                continue;
            }
            let Some(receipt) = check.check(i, input)? else { continue };
            if receipt.role.is_none() && receipt.error.is_none() {
                evaluation.checks.push(CheckFact { grader_index: i, passed: receipt.passed });
            }
            rows[i] = Some(receipt);
        }
        let mut pending: Vec<_> = self
            .checks
            .iter()
            .enumerate()
            .filter(|(i, _)| rows[*i].is_none() && !omit(*i))
            .map(|(i, check)| (FrozenReceipt::pending(i, check), None))
            .collect();
        if let Some(lead) = self.lead_judge
            && let Some(pos) = pending.iter().position(|(receipt, _)| receipt.grader_index == lead)
        {
            pending[..=pos].rotate_right(1);
        }
        // Every judge gets a first pair before any gets another. Continuations
        // are opaque, kept in memory only, and remain paired with their check.
        for _ in 0..2 {
            let mut again = Vec::new();
            for (receipt, token) in pending {
                let index = receipt.grader_index;
                if let Some(limit) = evaluation.stopped {
                    rows[index] = Some(receipt.unavailable(limit.message()));
                    continue;
                }
                match evaluation.judge_pair(&self.checks[index], receipt, token).await? {
                    PairResult::Finished(result) => rows[index] = Some(result),
                    PairResult::Retry(result, next) => again.push((result, Some(next))),
                }
            }
            pending = again;
            if pending.is_empty() {
                break;
            }
        }
        let (receipts, usage) = Self::collect_receipts(rows, &binding, input, omit)?;
        let Tally { passed, score, count, status, error } = self.tally(&receipts, input, evaluation.stopped);
        Ok((
            GradeResult {
                passed: status == GradeStatus::Graded && passed,
                status,
                score: if status == GradeStatus::Graded { score / f64::from(count) } else { 0.0 },
                assertions: receipts.iter().map(|r| r.assertion(&self.checks[r.grader_index])).collect(),
                grade_us: crate::wire::duration_us(start.elapsed()),
                scoring_error: error,
                frozen: Some(FrozenResult { termination: input.termination, receipts }),
            },
            usage,
        ))
    }
}
