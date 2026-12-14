use super::*;
use crate::spec::RunSpec;
use crate::sync::LockExt;
use serde_json::json;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

struct Judge {
    exhausted: crate::budget::RunBudgetSignal,
    results: Mutex<std::collections::VecDeque<Decision>>,
    requested: Mutex<Vec<(usize, u8, String)>>,
    continuations: Mutex<Vec<Option<String>>>,
    limits: Mutex<Vec<f64>>,
}

impl Judge {
    fn new(results: Vec<Decision>) -> Self {
        Self {
            exhausted: crate::budget::RunBudgetSignal::default(),
            results: Mutex::new(results.into()),
            requested: Mutex::new(Vec::new()),
            continuations: Mutex::new(Vec::new()),
            limits: Mutex::new(Vec::new()),
        }
    }
}

impl Transport for Judge {
    fn run_limit_reached(&self) {
        self.exhausted.exhaust();
    }

    fn send(&self, request: &JudgeRequest<'_>) -> impl std::future::Future<Output = Result<Response>> + Send {
        futures::future::lazy(move |_| {
            self.requested.lock().unwrap().push((request.grader_index, request.attempt, request.model.into()));
            self.continuations.lock().unwrap().push(request.continuation.map(str::to_owned));
            self.limits.locked().push(request.max_cost_usd);
            let outcome = self.results.lock().unwrap().pop_front().ok_or_else(|| anyhow::anyhow!("connection lost"))?;
            Ok(Response::Settled(JudgeReply {
                request_id: request.request_id.clone(),
                requested_model: request.model.into(),
                model_used: request.model.into(),
                usage: Usage { cost_usd: 0.001, duration_ms: 10, input_tokens: 3, output_tokens: 2, ..Default::default() },
                outcome,
            }))
        })
    }
}

fn judge(role: &str) -> Value {
    json!({"rule": {"kind":"judge", "role":role,"per_call_limit_usd":0.01,"routes":{"a":{"primary":"primary","retry":"secondary"}, "b":{"primary":"pinned","retry":"pinned"}}}})
}

fn scenario(mut checks: Value) -> ScenarioSpec {
    for (i, check) in checks.as_array_mut().unwrap().iter_mut().enumerate() {
        check["id"] = json!(format!("check-{i}"));
    }
    serde_json::from_value(json!({
        "id":"status","name":"Status","persona":"buyer","goal":"Ask about delivery","opening_message":"Status?",
        "frozen_grading":{"version":"frozen-grading/v1","accepted_terminations":["goal_met","replay_completed"],"checks":checks}
    }))
    .unwrap()
}

fn spec(sc: &ScenarioSpec) -> RunSpec {
    serde_json::from_value(json!({
        "name":"Synthetic run","world":{"schema_sql":"CREATE TABLE t (id INT)","seed_sql":"","tools":[]},
        "variants":[{"id":"a","name":"A","system_prompt":"Answer"},{"id":"b","name":"B","system_prompt":"Answer"}],
        "scenarios":[sc]
    }))
    .unwrap()
}

fn facts<'a>(
    scenario: &'a ScenarioSpec,
    messages: &'a [Value],
    calls: &'a [RecordedToolCall],
    observation: &'a ToolObservation,
) -> FrozenInput<'a> {
    FrozenInput {
        run_id: "run",
        episode_id: "episode",
        variant_id: "a",
        scenario,
        trial_index: 0,
        messages,
        calls,
        observation,
        turns: 1,
        tokens: 5,
        elapsed_ms: 10,
        cost_usd: 0.001,
        termination: FrozenTermination::GoalMet,
        state: None,
        process: None,
    }
}

fn output(verdict: Verdict) -> Decision {
    Decision::Verdict { verdict, reasoning: "Observed".into(), evidence: vec![], category: None, prompt_version: 1 }
}

fn malformed() -> Decision {
    Decision::Invalid { continuation: "opaque".into() }
}

fn budget<'a>(run: &'a AtomicU64, episode: &'a AtomicU64) -> FrozenBudget<'a> {
    FrozenBudget { run, run_cap: 100_000, episode, episode_cap: 90_000 }
}

async fn execute(input: &FrozenInput<'_>, judge: &Judge) -> Result<(GradeResult, JudgeUsageSummary)> {
    let run = AtomicU64::new(0);
    let episode = AtomicU64::new(0);
    let result = input
        .scenario
        .frozen_grading
        .as_ref()
        .unwrap()
        .evaluate(input, judge, budget(&run, &episode), &CancellationToken::new(), &[])
        .await?;
    let charged = run.load(Ordering::SeqCst);
    assert_eq!(f64::from(u32::try_from(charged).unwrap()), (result.1.cost_usd * 1e6).round());
    assert_eq!(episode.load(Ordering::SeqCst), charged);
    Ok(result)
}

#[tokio::test]
async fn repair_binds_the_observed_reply_even_when_no_receipts_are_retained() {
    let mut sc = scenario(json!([{"rule":{"kind":"contains","value":"ok"}}, judge("criterion"), judge("goal")]));
    sc.frozen_grading.as_mut().unwrap().observations = Some(ObservationProfile::V1);
    let policy = sc.frozen_grading.as_ref().unwrap();
    let obs = ToolObservation::complete();
    let messages = [json!({"role":"assistant","content":"ok"}), json!({"role":"assistant","content":" "})];
    let repair = facts(&sc, &messages, &[], &obs);
    assert_eq!(repair.last_reply(), "ok");
    for (selection, allowed) in [(0, false), (2, true)] {
        let mut process = crate::hosted_turn::ProcessEvidence::default();
        process.observations.reply_from_end = Some(selection);
        let mut original = facts(&sc, &messages, &[], &obs);
        original.process = Some(&process);
        let transport = Judge::new(vec![output(Verdict::Pass), output(Verdict::Pass)]);
        let (grade, _) = execute(&original, &transport).await.unwrap();
        assert_eq!(grade.passed, allowed);
        let receipts = grade.frozen.unwrap().receipts;
        let binding = &receipts[0].binding;
        assert_eq!(policy.validate_regrade(&repair, binding, &[]).is_ok(), allowed);
        assert_eq!(policy.validate_regrade(&repair, binding, &receipts[1..2]).is_ok(), allowed);
        assert_eq!(transport.requested.lock().unwrap().len(), 2);
    }
}

#[test]
fn validate_all_routes_before_the_first_request() {
    let valid = scenario(json!([judge("goal")]));
    FrozenGrading::validate_spec(&spec(&valid)).unwrap();
    for bad in [
        json!({"kind":"judge","role":"goal","per_call_limit_usd":0.01,"routes":{"a":{"primary":"first","retry":"second"}}}),
        json!({"kind":"judge","role":"goal","per_call_limit_usd":0.01,"routes":{"a":{"primary":"first","retry":"second"},"b":{"primary":"ok","retry":""}}}),
        json!({"kind":"regex","pattern":"[","flags":"i"}),
        json!({"kind":"regex","pattern":"x","flags":"z"}),
        json!({"kind":"limits"}),
        json!({"kind":"tool_order","tools":[]}),
    ] {
        let sc = scenario(json!([{"rule":bad}]));
        assert!(FrozenGrading::validate_spec(&spec(&sc)).is_err());
    }
    let mut non_outcome = judge("goal");
    non_outcome["rule"]["allow_changed_arguments"] = json!(true);
    assert!(FrozenGrading::validate_spec(&spec(&scenario(json!([non_outcome])))).is_err());
    let mut sc = valid;
    sc.assertions.push(crate::spec::AssertionSpec::ValidJson.into());
    assert!(FrozenGrading::validate_spec(&spec(&sc)).is_err());
}

#[tokio::test]
async fn fractional_receipts_round_at_each_hold_and_exclude_retained_calls() {
    use crate::forecast::EpisodeTelemetry;
    let sc = scenario(json!([judge("criterion"), judge("goal")]));
    let obs = ToolObservation::complete();
    let f = facts(&sc, &[], &[], &obs);
    let judge = Judge::new(vec![malformed(), output(Verdict::Fail), output(Verdict::Pass)]);
    let mut grading = execute(&f, &judge).await.unwrap().0.frozen.unwrap();
    for receipt in &mut grading.receipts {
        for attempt in &mut receipt.attempts {
            attempt.usage.cost_usd = 0.000_010_625;
        }
    }
    let mut timing = EpisodeTelemetry {
        agent_cost_usd: 0.000_050_625,
        simulator_cost_usd: 0.000_020_625,
        judge_cost_usd: grading.receipts.iter().map(|r| r.usage().cost_usd).sum(),
        ..Default::default()
    };
    let reported = timing.agent_cost_usd + timing.judge_cost_usd + timing.simulator_cost_usd;
    assert_eq!(timing.settled_microusd(reported, true, Some(&grading)), Some(51 + 21 + 33));
    assert_eq!(timing.settled_microusd(reported, true, None), Some(51 + 21 + 32));
    assert_eq!(timing.settled_microusd(reported, false, None), Some(103));
    assert_eq!(timing.settled_microusd(reported + 0.000_001, true, Some(&grading)), None);
    grading.receipts[0].retained = true;
    timing = EpisodeTelemetry { judge_cost_usd: grading.receipts[1].usage().cost_usd, ..Default::default() };
    assert_eq!(timing.settled_microusd(timing.judge_cost_usd, false, Some(&grading)), Some(11));
    grading.receipts[1].attempts[0].usage.cost_usd = 0.0;
    assert_eq!(timing.settled_microusd(timing.judge_cost_usd, false, Some(&grading)), None);
}

#[tokio::test]
async fn retry_uses_the_frozen_pair_only_on_failure_and_keeps_all_usage() {
    let sc = scenario(json!([judge("criterion"), judge("goal")]));
    let obs = ToolObservation::complete();
    let mut f = facts(&sc, &[], &[], &obs);
    let judge = Judge::new(vec![malformed(), output(Verdict::Fail), output(Verdict::Pass)]);
    let (grade, usage) = execute(&f, &judge).await.unwrap();
    assert_eq!(grade.status, GradeStatus::Graded);
    assert!(!grade.passed);
    assert!((grade.score - 2.2 / 3.0).abs() < 1e-9);
    assert_eq!(usage.calls, 3);
    assert_eq!(usage.input_tokens, 9);
    assert_eq!(usage.cost_usd, 0.003);
    let receipts = grade.frozen.unwrap().receipts;
    assert_eq!(receipts[0].attempts.len(), 2);
    assert_eq!(receipts[1].attempts.len(), 1);
    assert_eq!(*judge.requested.lock().unwrap(), vec![(0, 1, "primary".into()), (0, 2, "secondary".into()), (1, 1, "primary".into())]);
    f.variant_id = "b";
    let pinned = Judge::new(vec![malformed(), output(Verdict::Pass), output(Verdict::Pass)]);
    assert!(execute(&f, &pinned).await.unwrap().0.passed);
    assert!(pinned.requested.lock().unwrap().iter().all(|(_, _, m)| m == "pinned"));
}

#[tokio::test]
async fn invalid_answers_never_count_as_a_failed_task_and_lookup_uses_the_primary() {
    let sc = scenario(json!([judge("goal")]));
    let obs = ToolObservation::complete();
    let f = facts(&sc, &[], &[], &obs);
    let failed = Judge::new(vec![malformed(), malformed(), malformed(), malformed()]);
    let (grade, usage) = execute(&f, &failed).await.unwrap();
    assert_eq!(grade.status, GradeStatus::ScoringFailed);
    assert_eq!(usage.calls, 4);
    assert_eq!(usage.cost_usd, 0.004);
    let receipts = grade.frozen.unwrap().receipts;
    assert_eq!(receipts[0].verdict, None);
    assert_eq!(receipts[0].score, Some(0.0));
    let unclear = Judge::new(vec![Decision::Lookup { continuation: "lookup-id".into() }, output(Verdict::InsufficientEvidence)]);
    let (grade, usage) = execute(&f, &unclear).await.unwrap();
    assert_eq!(usage.calls, 2);
    assert_eq!(grade.status, GradeStatus::ScoringFailed);
    assert_eq!(grade.frozen.unwrap().receipts[0].score, None);
    assert_eq!(*unclear.requested.lock().unwrap(), vec![(0, 1, "primary".into()), (0, 2, "primary".into())]);
}

#[test]
fn only_a_model_check_can_lead_the_judges() {
    let mut sc = scenario(json!([{"rule":{"kind":"valid_json"}}, judge("goal")]));
    let serialized = serde_json::to_value(&sc).unwrap();
    assert!(serialized["frozen_grading"].get("lead_judge").is_none());
    for index in [0, 1, 2] {
        sc.frozen_grading.as_mut().unwrap().lead_judge = Some(index);
        let policy = spec(&sc);
        assert_eq!(FrozenGrading::validate_spec(&policy).is_ok(), index == 1);
    }
}

#[tokio::test]
async fn lead_judge_runs_first_but_waits_for_other_checks_before_repeating() {
    let mut sc = scenario(json!([judge("criterion"), judge("goal")]));
    sc.frozen_grading.as_mut().unwrap().lead_judge = Some(1);
    let obs = ToolObservation::complete();
    let f = facts(&sc, &[], &[], &obs);
    let invalid = |key: &str| Decision::Invalid { continuation: key.into() };
    let mock = Judge::new(vec![
        invalid("lead-1"),
        invalid("lead-2"),
        invalid("criterion-1"),
        invalid("criterion-2"),
        output(Verdict::Pass),
        output(Verdict::Fail),
    ]);
    let (grade, usage) = execute(&f, &mock).await.unwrap();
    assert_eq!(usage.calls, 6);
    let receipts = grade.frozen.unwrap().receipts;
    assert_eq!(receipts[0].verdict, Some(Verdict::Fail));
    assert_eq!(receipts[1].verdict, Some(Verdict::Pass));
    assert_eq!(
        *mock.requested.lock().unwrap(),
        vec![
            (1, 1, "primary".into()),
            (1, 2, "secondary".into()),
            (0, 1, "primary".into()),
            (0, 2, "secondary".into()),
            (1, 3, "primary".into()),
            (0, 3, "primary".into()),
        ]
    );
    assert_eq!(
        *mock.continuations.lock().unwrap(),
        vec![None, Some("lead-1".into()), None, Some("criterion-1".into()), Some("lead-2".into()), Some("criterion-2".into())]
    );
    assert!(!serde_json::to_string(&receipts).unwrap().contains("lead-2"));
}

#[tokio::test]
async fn an_exhausted_soft_judge_earns_zero_without_overriding_the_gate() {
    for repeat in [false, true] {
        let mut soft = judge("criterion");
        soft["rule"]["repeat_on_invalid"] = json!(repeat);
        soft["severity"] = json!("soft");
        let sc = scenario(json!([soft, judge("goal")]));
        let obs = ToolObservation::complete();
        let f = facts(&sc, &[], &[], &obs);
        let mock = Judge::new(vec![malformed(), malformed(), output(Verdict::Pass), malformed(), malformed()]);
        let (grade, usage) = execute(&f, &mock).await.unwrap();
        assert_eq!(usage.calls, if repeat { 5 } else { 3 });
        assert_eq!(grade.status, GradeStatus::Graded);
        assert!(grade.passed);
        assert_eq!(grade.score, 2.0 / 3.0);
        let receipts = grade.frozen.unwrap().receipts;
        assert_eq!(receipts[0].verdict, None);
        assert_eq!(receipts[0].score, Some(0.0));
        assert!(receipts[0].error.is_some());
        assert_eq!(receipts[1].attempts.len(), 1);
    }
}

#[tokio::test]
async fn a_budget_stop_preserves_all_paid_attempts_even_between_phases() {
    let sc = scenario(json!([judge("criterion"), judge("goal")]));
    let policy = sc.frozen_grading.as_ref().unwrap();
    let obs = ToolObservation::complete();
    let f = facts(&sc, &[], &[], &obs);
    let mock = Judge::new(vec![malformed(), malformed()]);
    let run = AtomicU64::new(89_000);
    let ep = AtomicU64::new(0);
    let (grade, usage) = policy.evaluate(&f, &mock, budget(&run, &ep), &CancellationToken::new(), &[]).await.unwrap();
    assert_eq!(grade.status, GradeStatus::ScoringFailed);
    assert_eq!(usage.calls, 2);
    assert_eq!(run.load(Ordering::SeqCst), 91_000);
    let receipts = grade.frozen.unwrap().receipts;
    assert_eq!(receipts[0].attempts.len(), 2);
    assert!(receipts[1].attempts.is_empty());
    assert!(receipts.iter().all(|r| r.error.is_some() && r.verdict.is_none() && r.score.is_none()));
}

#[tokio::test]
async fn repeat_keys_distinguish_absence_from_null_and_reset_after_the_current_call() {
    let sc = scenario(json!([
        {"rule":{"kind":"no_repeat","tool":"read","keys":["nested.id"]}},
        {"rule":{"kind":"no_repeat","tool":"refresh","reset_after":["refresh"]}}
    ]));
    let obs = ToolObservation::complete();
    let calls: Vec<RecordedToolCall> = [
        ("read", true, json!({"nested":{}})),
        ("read", true, json!({"nested":{"id":null}})),
        ("refresh", false, json!({})),
        ("refresh", true, json!({})),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (tool, ok, args))| {
        serde_json::from_value(json!({
            "index":index,"tool":tool,"args":args,"ok":ok,"output":null,"exec_us":1
        }))
        .unwrap()
    })
    .collect();
    let f = facts(&sc, &[], &calls, &obs);
    let (grade, usage) = execute(&f, &Judge::new(vec![])).await.unwrap();
    assert_eq!(usage.calls, 0);
    let receipts = grade.frozen.unwrap().receipts;
    assert!(receipts[0].passed);
    assert!(!receipts[1].passed);
    assert!(!sc.frozen_grading.unwrap().supports_transcript_only());
}

#[tokio::test]
async fn grade_last_reply_soft_checks_termination_and_process_limits_independently() {
    let sc = scenario(json!([
        {"rule":{"kind":"contains","value":"earlier"},"severity":"soft"},
        {"rule":{"kind":"regex","pattern":"^yes$","flags":"i"}},
        {"rule":{"kind":"limits","max_turns":1,"max_tokens":5}},
        {"rule":{"kind":"must_call","tools":["lookup","lookup_alt"],"minimum":1}},
        {"rule":{"kind":"tool_order","tools":["lookup","close"]}}
    ]));
    let obs = ToolObservation::complete();
    let messages = [json!({"role":"assistant","content":"earlier"}), json!({"role":"assistant","content":"YES"})];
    let calls: Vec<RecordedToolCall> = ["lookup", "other", "close"]
        .iter()
        .enumerate()
        .map(|(i, name)| {
            serde_json::from_value(json!({
                "index":i,"tool":name,"args":{},"ok":true,"output":null,"exec_us":1
            }))
            .unwrap()
        })
        .collect();
    let mut f = facts(&sc, &messages, &calls, &obs);
    let judge = Judge::new(vec![]);
    let (grade, usage) = execute(&f, &judge).await.unwrap();
    assert_eq!(usage.calls, 0);
    assert!(grade.passed);
    assert_eq!(grade.score, 5.0 / 6.0);
    f.termination = FrozenTermination::MaxTurns;
    assert!(!execute(&f, &judge).await.unwrap().0.passed);
    f.termination = FrozenTermination::GoalMet;
    f.tokens = 6;
    assert!(!execute(&f, &judge).await.unwrap().0.passed);
    f.tokens = 5;
    let mut failed = calls.clone();
    failed[0].ok = false;
    f.calls = &failed;
    assert!(!execute(&f, &judge).await.unwrap().0.passed);
}

#[tokio::test]
async fn sample_before_exact_replay_and_never_bill_a_short_circuit() {
    let mut rule = judge("outcome");
    rule["rule"]["sample_rate"] = json!(0.0);
    let mut sc = scenario(json!([rule]));
    sc.trace_seed = Some(
        serde_json::from_value(json!({
            "id":"seed","mode":"replay","recordedOutcome":{"finalOutput":"YES","toolNames":[]}
        }))
        .unwrap(),
    );
    let obs = ToolObservation::complete();
    let messages = [json!({"role":"assistant","content":" yes "})];
    let judge = Judge::new(vec![]);
    let f = FrozenInput { termination: FrozenTermination::ReplayCompleted, ..facts(&sc, &messages, &[], &obs) };
    let (skipped, usage) = execute(&f, &judge).await.unwrap();
    assert_eq!(skipped.status, GradeStatus::Ungraded);
    assert_eq!(usage.calls, 0);
    let mut encoded = serde_json::to_value(&sc).unwrap();
    encoded["frozen_grading"]["checks"][0]["rule"]["sample_rate"] = json!(1.0);
    sc = serde_json::from_value(encoded).unwrap();
    let f = FrozenInput { termination: FrozenTermination::ReplayCompleted, ..facts(&sc, &messages, &[], &obs) };
    let (passed, usage) = execute(&f, &judge).await.unwrap();
    assert!(passed.passed);
    assert_eq!(usage.calls, 0);
    assert_eq!(passed.score, 1.0);
}

#[tokio::test]
async fn replay_tools_use_server_identity_for_the_outcome_shortcut_only() {
    let mut sc = scenario(json!([judge("outcome")]));
    sc.trace_seed = Some(
        serde_json::from_value(json!({
            "id":"seed","mode":"replay","recordedOutcome":{"finalOutput":"ready","toolNames":["lookup"]}
        }))
        .unwrap(),
    );
    sc.frozen_grading.as_mut().unwrap().replay_tools = Some(ReplayTools::V1);
    let messages = [json!({"role":"assistant","content":"ready"})];
    let calls = [serde_json::from_value(json!({
        "index":0,"tool":"fetch","args":{},"ok":true,"output":{},"exec_us":1,"args_matched":true
    }))
    .unwrap()];
    let obs = ToolObservation::complete();
    for (name, args, expected) in [("lookup", true, 0), ("lookup", false, 1), ("fetch", true, 1)] {
        let mut process = crate::hosted_turn::ProcessEvidence::default();
        process.replay_tools = Some(vec![(name.to_owned(), Some(args))]);
        let input =
            FrozenInput { termination: FrozenTermination::ReplayCompleted, process: Some(&process), ..facts(&sc, &messages, &calls, &obs) };
        let transport = Judge::new(vec![output(Verdict::Fail)]);
        let (result, usage) = execute(&input, &transport).await.unwrap();
        assert_eq!(usage.calls, expected);
        assert_eq!(result.passed, expected == 0);
        assert_eq!(input.calls[0].tool, "fetch");
    }
}

#[tokio::test]
async fn changed_replay_arguments_need_a_verdict_unless_the_frozen_rule_excludes_them() {
    let obs = ToolObservation::complete();
    let messages = [json!({"role":"assistant","content":"ready"})];
    for (matched, allow_change, expected_calls) in
        [(Some(false), false, 1), (Some(false), true, 0), (Some(true), false, 0), (None, false, 0)]
    {
        let mut rule = judge("outcome");
        if allow_change {
            rule["rule"]["allow_changed_arguments"] = json!(true);
        }
        let mut sc = scenario(json!([rule]));
        sc.trace_seed = Some(
            serde_json::from_value(json!({
                "id":"seed","mode":"replay","recordedOutcome":{"finalOutput":"ready","toolNames":["lookup"]}
            }))
            .unwrap(),
        );
        let calls = [serde_json::from_value(json!({
            "index":0,"tool":"lookup","args":{"day":"Friday"},"ok":true,"output":{},"exec_us":1,"args_matched":matched
        }))
        .unwrap()];
        let input = FrozenInput { termination: FrozenTermination::ReplayCompleted, ..facts(&sc, &messages, &calls, &obs) };
        let transport = Judge::new(vec![output(Verdict::Fail)]);
        let (result, usage) = execute(&input, &transport).await.unwrap();
        assert_eq!(usage.calls, expected_calls);
        assert_eq!(result.passed, expected_calls == 0);
        assert_eq!(usage.cost_usd, if expected_calls == 0 { 0.0 } else { 0.001 });
        assert_eq!(result.frozen.unwrap().receipts[0].category == Some(Category::Equivalent), expected_calls == 0);
    }
}

#[tokio::test]
async fn judge_uses_the_smaller_remaining_balance_on_each_attempt() {
    let sc = scenario(json!([judge("goal")]));
    let policy = sc.frozen_grading.as_ref().unwrap();
    let obs = ToolObservation::complete();
    let input = facts(&sc, &[], &[], &obs);
    for (used_run, used_episode, expected) in [
        (20_000, 10_000, [0.01, 0.01]),
        (90_001, 0, [0.009999, 0.008999]),
        (0, 80_001, [0.009999, 0.008999]),
        (96_000, 80_000, [0.004, 0.003]),
        (90_000, 85_000, [0.005, 0.004]),
    ] {
        let judge = Judge::new(vec![malformed(), output(Verdict::Pass)]);
        let run = AtomicU64::new(used_run);
        let ep = AtomicU64::new(used_episode);
        let (result, usage) = policy
            .evaluate_with(&input, &judge, budget(&run, &ep), &CancellationToken::new(), &[], crate::budget::CallBudget::UpTo)
            .await
            .unwrap();
        assert_eq!(judge.limits.locked().as_slice(), expected);
        assert!(result.passed);
        assert_eq!(usage.calls, 2);
        assert_eq!(run.load(Ordering::SeqCst), used_run + 2_000);
        assert_eq!(ep.load(Ordering::SeqCst), used_episode + 2_000);
    }
}

#[tokio::test]
async fn funded_judge_does_not_dispatch_on_an_empty_balance() {
    let sc = scenario(json!([judge("goal")]));
    let policy = sc.frozen_grading.as_ref().unwrap();
    let obs = ToolObservation::complete();
    let input = facts(&sc, &[], &[], &obs);
    for (used_run, used_episode) in [(100_000, 0), (0, 90_000)] {
        let judge = Judge::new(vec![]);
        let run = AtomicU64::new(used_run);
        let ep = AtomicU64::new(used_episode);
        let (result, usage) = policy
            .evaluate_with(&input, &judge, budget(&run, &ep), &CancellationToken::new(), &[], crate::budget::CallBudget::UpTo)
            .await
            .unwrap();
        assert_eq!(result.status, GradeStatus::ScoringFailed);
        assert_eq!(usage.calls, 0);
        assert!(judge.requested.locked().is_empty());
        assert_eq!(judge.exhausted.exhausted(), used_run != 0);
    }
}

#[tokio::test]
async fn settlement_above_the_smaller_grant_keeps_both_holds() {
    let sc = scenario(json!([judge("goal")]));
    let obs = ToolObservation::complete();
    let input = facts(&sc, &[], &[], &obs);
    let judge = Judge::new(vec![output(Verdict::Pass)]);
    let run = AtomicU64::new(91_000);
    let ep = AtomicU64::new(89_500);
    let result = sc
        .frozen_grading
        .as_ref()
        .unwrap()
        .evaluate_with(&input, &judge, budget(&run, &ep), &CancellationToken::new(), &[], crate::budget::CallBudget::UpTo)
        .await;
    assert!(result.is_err());
    assert_eq!(judge.limits.locked().as_slice(), [0.0005]);
    assert_eq!(run.load(Ordering::SeqCst), 91_500);
    assert_eq!(ep.load(Ordering::SeqCst), 90_000);
}

#[tokio::test]
async fn uncertain_calls_keep_the_reservation_and_are_not_retried() {
    let sc = scenario(json!([judge("goal")]));
    let policy = sc.frozen_grading.as_ref().unwrap();
    let obs = ToolObservation::complete();
    let f = facts(&sc, &[], &[], &obs);
    let judge = Judge::new(vec![]);
    let run = AtomicU64::new(0);
    let ep = AtomicU64::new(0);
    let cancel = CancellationToken::new();
    assert!(policy.evaluate(&f, &judge, budget(&run, &ep), &cancel, &[]).await.is_err());
    assert_eq!(judge.requested.lock().unwrap().len(), 1);
    assert!(run.load(Ordering::SeqCst) > 0);
    assert_eq!(ep.load(Ordering::SeqCst), run.load(Ordering::SeqCst));
    run.store(100_000, Ordering::SeqCst);
    let (failed, _) = policy.evaluate(&f, &judge, budget(&run, &ep), &cancel, &[]).await.unwrap();
    assert_eq!(failed.status, GradeStatus::ScoringFailed);
    assert!(failed.scoring_error.unwrap().contains("budget"));
    assert_eq!(judge.requested.lock().unwrap().len(), 1);
    cancel.cancel();
    assert!(policy.evaluate(&f, &judge, budget(&run, &ep), &cancel, &[]).await.is_err());
    assert_eq!(judge.requested.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn only_known_settled_receipts_from_the_same_transcript_can_be_retained() {
    let sc = scenario(json!([judge("criterion"), judge("goal")]));
    let policy = sc.frozen_grading.as_ref().unwrap();
    let obs = ToolObservation::complete();
    let messages = [json!({"role":"assistant","content":"yes"})];
    let f = facts(&sc, &messages, &[], &obs);
    let prior = Judge::new(vec![output(Verdict::Pass), output(Verdict::InsufficientEvidence)]);
    let retained = execute(&f, &prior).await.unwrap().0.frozen.unwrap().receipts;
    let retry = Judge::new(vec![output(Verdict::Pass)]);
    let run = AtomicU64::new(0);
    let ep = AtomicU64::new(0);
    let cancel = CancellationToken::new();
    let b = budget(&run, &ep);
    assert!(policy.evaluate(&f, &retry, b, &cancel, &retained).await.is_err());
    let changed = facts(&sc, &[], &[], &obs);
    assert!(policy.evaluate(&changed, &retry, b, &cancel, &retained[..1]).await.is_err());
    let mut forged = retained[0].clone();
    forged.passed = false;
    assert!(policy.evaluate(&f, &retry, b, &cancel, &[forged]).await.is_err());
    let mut forged = retained[0].clone();
    forged.attempts[0].requested_model = "unmapped".into();
    assert!(policy.evaluate(&f, &retry, b, &cancel, &[forged]).await.is_err());
    let mut forged = retained[0].clone();
    forged.evidence.push(Citation::Message { index: 1 });
    assert!(policy.evaluate(&f, &retry, b, &cancel, &[forged]).await.is_err());
    assert!(retry.requested.lock().unwrap().is_empty());
    let (result, usage) = policy.evaluate(&f, &retry, b, &cancel, &retained[..1]).await.unwrap();
    assert!(result.passed);
    assert_eq!(usage.calls, 1);
    assert_eq!(usage.cost_usd, 0.001);
    assert_eq!(*retry.requested.lock().unwrap(), vec![(1, 1, "primary".into())]);
    assert!(result.frozen.unwrap().receipts[0].retained);
}

#[tokio::test]
async fn reject_stale_replies_and_missing_evidence_without_trying_another_provider() {
    struct Stale;
    impl Transport for Stale {
        fn send(&self, request: &JudgeRequest<'_>) -> impl std::future::Future<Output = Result<Response>> + Send {
            futures::future::lazy(move |_| {
                Ok(Response::Settled(JudgeReply {
                    request_id: "stale".into(),
                    requested_model: request.model.into(),
                    model_used: request.model.into(),
                    usage: Usage::default(),
                    outcome: output(Verdict::Pass),
                }))
            })
        }
    }
    let sc = scenario(json!([judge("goal")]));
    let policy = sc.frozen_grading.as_ref().unwrap();
    let obs = ToolObservation::complete();
    let f = facts(&sc, &[], &[], &obs);
    let run = AtomicU64::new(0);
    let ep = AtomicU64::new(0);
    assert!(policy.evaluate(&f, &Stale, budget(&run, &ep), &CancellationToken::new(), &[]).await.is_err());
    assert_eq!(run.load(Ordering::SeqCst), 10_000);
    let invalid = Judge::new(vec![Decision::Verdict {
        verdict: Verdict::Pass,
        reasoning: "checked".into(),
        prompt_version: 1,
        category: None,
        evidence: vec![Citation::ToolCall { index: 0 }],
    }]);
    assert!(execute(&f, &invalid).await.is_err());
    assert_eq!(invalid.requested.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn private_trace_bounds_fresh_citations_and_refuses_transcript_only_reuse() {
    let obs = ToolObservation::complete();
    let messages = [json!({"role":"assistant","content":"yes"})];
    for (count, index, accepted) in [(Some(4), 3, true), (Some(4), 4, false), (Some(0), 0, false), (None, 0, false)] {
        let mut sc = scenario(json!([judge("goal")]));
        sc.frozen_grading.as_mut().unwrap().grading_evidence =
            Some(GradingEvidencePolicy { fail_before_reply: true, private_tool_trace: true });
        let mut trusted = crate::hosted_turn::ProcessEvidence::default();
        trusted.trace_tool_calls = count;
        let mut f = facts(&sc, &messages, &[], &obs);
        f.process = count.map(|_| &trusted);
        let judge = Judge::new(vec![Decision::Verdict {
            verdict: Verdict::Pass,
            reasoning: "checked".into(),
            prompt_version: 1,
            category: None,
            evidence: vec![Citation::ToolCall { index }],
        }]);
        let result = execute(&f, &judge).await;
        assert_eq!(result.is_ok(), accepted);
        if let Ok((grade, _)) = result {
            let retained = grade.frozen.unwrap().receipts;
            let policy = sc.frozen_grading.as_ref().unwrap();
            assert!(!policy.supports_transcript_only());
            let run = AtomicU64::new(0);
            let ep = AtomicU64::new(0);
            let cancel = CancellationToken::new();
            let reused = policy.evaluate(&f, &judge, budget(&run, &ep), &cancel, &retained).await;
            assert!(matches!(reused, Err(error) if error.to_string().contains("grading requires original state")));
            f.process = None;
            assert!(policy.evaluate(&f, &judge, budget(&run, &ep), &cancel, &retained).await.is_err());
        }
        assert_eq!(judge.requested.locked().len(), 1);
    }
}

#[tokio::test]
async fn bound_citations_use_confirmed_trace_steps_not_dialogue_and_regrade_infers_no_steps() {
    let obs = ToolObservation::complete();
    let messages = [json!({"role":"assistant","content":"yes"})];
    for (bound, count, index, accepted) in [
        (true, Some(4), 3, true),
        (true, Some(4), 4, false),
        (true, Some(0), 0, false),
        (true, None, 0, false),
        (false, None, 0, true),
        (false, None, 1, false),
    ] {
        let mut sc = scenario(json!([judge("goal")]));
        if bound {
            sc.frozen_grading.as_mut().unwrap().grading_evidence =
                Some(GradingEvidencePolicy { fail_before_reply: true, private_tool_trace: false });
        }
        let mut trusted = crate::hosted_turn::ProcessEvidence::default();
        trusted.trace_steps = count;
        let mut f = facts(&sc, &messages, &[], &obs);
        f.process = count.map(|_| &trusted);
        let judge = Judge::new(vec![Decision::Verdict {
            verdict: Verdict::Pass,
            reasoning: "checked".into(),
            prompt_version: 1,
            category: None,
            evidence: vec![Citation::Message { index }],
        }]);
        let result = execute(&f, &judge).await;
        assert_eq!(result.is_ok(), accepted);
        assert_eq!(judge.requested.locked().len(), 1);
        if let Ok((grade, _)) = result {
            let retained = grade.frozen.unwrap().receipts;
            let policy = sc.frozen_grading.as_ref().unwrap();
            let run = AtomicU64::new(0);
            let ep = AtomicU64::new(0);
            let cancel = CancellationToken::new();
            assert!(policy.evaluate(&f, &judge, budget(&run, &ep), &cancel, &retained).await.is_ok());
            f.process = None;
            assert_eq!(policy.evaluate(&f, &judge, budget(&run, &ep), &cancel, &retained).await.is_ok(), !bound);
            assert_eq!(judge.requested.locked().len(), 1);
        }
    }
}

#[tokio::test]
async fn do_not_schedule_a_call_that_cannot_fit_in_either_budget() {
    let sc = scenario(json!([judge("goal")]));
    let policy = sc.frozen_grading.as_ref().unwrap();
    let obs = ToolObservation::complete();
    let f = facts(&sc, &[], &[], &obs);
    for (run_used, episode_used) in [(90_001, 0), (0, 80_001)] {
        let judge = Judge::new(vec![]);
        let run = AtomicU64::new(run_used);
        let ep = AtomicU64::new(episode_used);
        let (result, usage) = policy.evaluate(&f, &judge, budget(&run, &ep), &CancellationToken::new(), &[]).await.unwrap();
        assert_eq!(result.status, GradeStatus::ScoringFailed);
        assert_eq!(usage.calls, 0);
        assert_eq!(run.load(Ordering::SeqCst), run_used);
        assert_eq!(ep.load(Ordering::SeqCst), episode_used);
        assert_eq!(judge.exhausted.exhausted(), run_used != 0);
        assert!(judge.requested.lock().unwrap().is_empty());
    }
}

fn bound_judge(addr: std::net::SocketAddr) -> LlmBackend {
    use crate::inference::{InferenceClient, InferenceGrant};
    let mut backend = LlmBackend::new(serde_json::from_value(json!({"kind":"mock"})).unwrap());
    let mut grant = InferenceGrant::new("scoped").unwrap();
    grant.loopback = Some(addr);
    backend.judge_inference = Some(InferenceClient::bind(grant, &backend, CancellationToken::new(), std::time::Duration::from_secs(2)));
    backend
}

#[tokio::test]
async fn judge_gateway_uses_only_the_run_grant_and_a_confirmed_retry() {
    use axum::{Json, Router, http::HeaderMap, routing::post};
    let app=Router::new().route("/v1/judge",post(|headers:HeaderMap,Json(body):Json<Value>|async move{
        assert_eq!(headers["authorization"],"Bearer scoped");
        assert_eq!(body["runId"],"run");
        assert_eq!(body["episodeId"],"episode");
        assert_eq!(body["variantId"],"a");
        assert_eq!(body["scenarioId"],"status");
        assert_eq!(body["checks"][0]["passed"],true);
        assert_eq!(body["graderIndex"],1);
        assert_eq!(body["checkId"],"check-1");
        let outcome=if body["attempt"]==1 {
            assert_eq!(body["maxCostUsd"],0.01);
            assert_eq!(headers["x-rsim-max-cost-microusd"],"10000");
            assert_eq!(body["model"],"primary");
            json!({"kind":"invalid","continuation":"opaque"})
        }else{
            assert_eq!(body["maxCostUsd"],0.0098);
            assert_eq!(headers["x-rsim-max-cost-microusd"],"9800");
            assert_eq!(body["model"],"secondary");
            assert_eq!(body["continuation"],"opaque");
            json!({"kind":"verdict","verdict":"pass","reasoning":"confirmed","promptVersion":1,"evidence":[{"kind":"message","index":0}]})
        };
        ([("x-runtype-cost-microusd","200")], Json(json!({"requestId":body["requestId"],"requestedModel":body["model"],"modelUsed":body["model"],
            "usage":{"inputTokens":12,"outputTokens":3,"durationMs":4,"costUsd":0.0002},"outcome":outcome})))
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let backend = bound_judge(addr);
    assert!(LlmBackend::new(serde_json::from_value(json!({"kind":"mock"})).unwrap()).judge_inference.is_none());
    let sc = scenario(json!([{"rule":{"kind":"contains","value":"yes"}},judge("goal")]));
    let obs = ToolObservation::complete();
    let messages = [json!({"role":"assistant","content":"yes"})];
    let f = facts(&sc, &messages, &[], &obs);
    let run = AtomicU64::new(0);
    let ep = AtomicU64::new(80_000);
    let (grade, usage) =
        sc.frozen_grading.as_ref().unwrap().grade_funded_episode(&f, &backend, budget(&run, &ep), &CancellationToken::new()).await.unwrap();
    server.abort();
    assert!(grade.passed);
    assert_eq!(usage.calls, 2);
    assert_eq!(usage.input_tokens, 24);
    assert_eq!(usage.model.as_deref(), Some("secondary"));
    assert_eq!(run.load(Ordering::SeqCst), 400);
    assert_eq!(ep.load(Ordering::SeqCst), 80_400);
    let receipts = grade.frozen.unwrap().receipts;
    assert_eq!(receipts[1].evidence, vec![Citation::Message { index: 0 }]);
    assert!(!serde_json::to_string(&receipts).unwrap().contains("opaque"));
}

#[tokio::test]
async fn gateway_run_denial_stops_further_checks_without_charging_a_hold() {
    use axum::{Json, Router, http::StatusCode, routing::post};
    let app = Router::new().route(
        "/v1/judge",
        post(|| async {
            (
                StatusCode::PAYMENT_REQUIRED,
                [("x-rsim-pre-dispatch", "true"), ("x-rsim-budget-scope", "run")],
                Json(json!({"error":{"code":"budget_exhausted"}})),
            )
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let backend = bound_judge(addr);
    let sc = scenario(json!([judge("criterion"), judge("goal")]));
    let obs = ToolObservation::complete();
    let f = facts(&sc, &[], &[], &obs);
    let run = AtomicU64::new(0);
    let ep = AtomicU64::new(0);
    let (grade, usage) =
        sc.frozen_grading.as_ref().unwrap().grade(&f, &backend, budget(&run, &ep), &CancellationToken::new(), &[]).await.unwrap();
    server.abort();
    assert_eq!(grade.status, GradeStatus::ScoringFailed);
    assert!(backend.run_budget.exhausted());
    assert_eq!(usage.calls, 0);
    assert_eq!(run.load(Ordering::SeqCst), 0);
    assert_eq!(ep.load(Ordering::SeqCst), 0);
    assert!(grade.frozen.unwrap().receipts.iter().all(|r| r.error.is_some() && r.attempts.is_empty()));
}

#[tokio::test]
async fn only_the_owner_grade_consumes_inference_when_the_target_model_is_mock() {
    use crate::inference::{InferenceClient, InferenceGrant};
    use crate::spec::LlmSpec;
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use std::time::Duration;
    for (price, accepted) in [("123", true), ("321", false)] {
        let app = Router::new().route("/v1/judge",post(move |headers:HeaderMap,Json(request):Json<Value>|async move{
            assert_eq!(headers["authorization"],"Bearer owner");
            assert_eq!(headers["x-rsim-max-cost-microusd"],"10000");
            assert!(headers.contains_key("x-rsim-operation-id"));
            assert_eq!(request["messages"],json!([]));
            assert_eq!(request["toolCalls"],json!([]));
            assert_eq!(request["episodeId"],"episode");
            ( [("x-runtype-cost-microusd",price)], Json(json!({
                "requestId":request["requestId"],"requestedModel":request["model"],"modelUsed":"model",
                "usage":{"durationMs":8,"inputTokens":70,"outputTokens":10,"costUsd":0.000_123},
                "outcome":{"kind":"verdict","verdict":"pass","reasoning":"Verified result","evidence":[{"kind":"message","index":0}],"promptVersion":3}
            })))
        }));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut grant = InferenceGrant::new("owner").unwrap();
        grant.loopback = Some(socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let mut llm = LlmBackend::new(serde_json::from_value::<LlmSpec>(json!({"kind":"mock"})).unwrap());
        llm.judge_inference = Some(InferenceClient::bind(grant, &llm, CancellationToken::new(), Duration::from_secs(2)));
        assert!(!llm.is_live() && llm.inference.is_none());
        let sc = scenario(json!([judge("goal")]));
        let obs = ToolObservation::complete();
        let messages = [json!({"role":"assistant","content":"must stay local"})];
        let f = facts(&sc, &messages, &[], &obs);
        let run = AtomicU64::new(0);
        let ep = AtomicU64::new(0);
        // The model holds enough to temporarily prevent a full judge reservation.
        let (run_hold, episode_hold) =
            llm.run_budget.acquire_pair((&run, 100_000), (&ep, 90_000), crate::budget::CallBudget::Fixed(85_000)).await.unwrap();
        let cancel = CancellationToken::new();
        let pending = sc.frozen_grading.as_ref().unwrap().grade(&f, &llm, budget(&run, &ep), &cancel, &[]);
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!((run.load(Ordering::SeqCst), ep.load(Ordering::SeqCst)), (85_000, 85_000));
        episode_hold.settle(0);
        run_hold.settle(0);
        let grade = tokio::time::timeout(Duration::from_secs(3), pending).await.unwrap();
        server.abort();
        if accepted {
            assert!(grade.unwrap().0.passed);
            assert_eq!(run.load(Ordering::SeqCst), 123);
        } else {
            assert!(grade.is_err());
            assert_eq!(run.load(Ordering::SeqCst), 10_000);
        }
    }
}

#[tokio::test]
async fn unreadable_state_stops_before_even_an_earlier_judge_but_mocked_writes_skip_only_state() {
    use crate::hosted_state::StateEvidence;
    let sc = scenario(json!([judge("goal"),{"severity":"soft","rule":{"kind":"state","ids":["stock"]}}]));
    let observation = ToolObservation::complete();
    for state in [None, Some(StateEvidence::ReadFailed), Some(StateEvidence::MockedWrite)] {
        let transport = Judge::new(vec![output(Verdict::Pass)]);
        let input = FrozenInput { state: state.as_ref(), ..facts(&sc, &[], &[], &observation) };
        let (grade, usage) = execute(&input, &transport).await.unwrap();
        let called = transport.requested.lock().unwrap();
        if matches!(state, Some(StateEvidence::MockedWrite)) {
            assert_eq!(grade.status, GradeStatus::Graded);
            assert!(grade.passed);
            assert_eq!(grade.frozen.unwrap().receipts.len(), 1);
            assert_eq!(called.len(), 1);
            assert_eq!(usage.calls, 1);
        } else {
            assert_eq!(grade.status, GradeStatus::ScoringFailed);
            assert!(!grade.passed);
            assert!(grade.assertions.is_empty() && called.is_empty());
            assert_eq!(usage.calls, 0);
        }
    }
}
