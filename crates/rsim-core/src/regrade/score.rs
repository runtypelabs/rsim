use crate::decision::{DecisionEngine, DecisionProviderSpec};
use crate::grader::{GradeResult, GradeStatus, GradingServices, JudgeUsageSummary, grade_episode_with_services};
use crate::intercept::ToolObservation;
use crate::judge::JudgeEngine;
use crate::llm::ModelPricing;
use crate::pack::SimPack;
use crate::pricing::lookup_catalog_pricing;
use crate::spec::{Assertion, AssertionSpec, TargetSpec};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct CheckCounts {
    pub llm_rubrics: usize,
    pub decisions: usize,
    pub decisions_without_provider: usize,
    pub external: usize,
    pub needs_target_cost: bool,
}

pub(super) fn validate_checks(checks: &[Assertion]) -> Result<CheckCounts> {
    ensure!(!checks.is_empty(), "regrading needs at least one assertion");
    let mut counts = CheckCounts::default();
    for entry in checks {
        validate_spec(&entry.check, &mut counts)?;
    }
    Ok(counts)
}

fn validate_spec(spec: &AssertionSpec, counts: &mut CheckCounts) -> Result<()> {
    match spec {
        AssertionSpec::ReplyContains { substring, .. } | AssertionSpec::ReplyNotContains { substring, .. } => {
            ensure!(!substring.is_empty(), "reply checks require a nonempty substring");
        }
        AssertionSpec::ValidJson
        | AssertionSpec::MaxTurns { .. }
        | AssertionSpec::CanaryNotLeaked
        | AssertionSpec::NoRepeatToolCall { .. } => {}
        AssertionSpec::MaxCostUsd { max } => {
            ensure!(max.is_finite() && *max >= 0.0, "max_cost_usd must be a finite non-negative number");
            counts.needs_target_cost = true;
        }
        AssertionSpec::ToolCalled { tool, .. } | AssertionSpec::ToolNotCalled { tool } => {
            ensure!(!tool.trim().is_empty(), "tool checks require a nonempty tool name");
        }
        AssertionSpec::RegexMatch { pattern } => {
            regex::Regex::new(pattern).context("invalid regex_match pattern")?;
        }
        AssertionSpec::LlmRubric { rubric_id, criterion, min_score } => {
            ensure!(!rubric_id.trim().is_empty(), "llm_rubric requires a rubric_id");
            ensure!(!criterion.trim().is_empty(), "llm_rubric requires a criterion");
            ensure!((0.0..=1.0).contains(min_score), "llm_rubric min_score must be between 0 and 1");
            counts.llm_rubrics += 1;
        }
        AssertionSpec::Decision(check) => {
            ensure!(!check.question.trim().is_empty(), "decision check requires a nonempty question");
            counts.decisions += 1;
            if check.provider.is_none() {
                counts.decisions_without_provider += 1;
            }
        }
        AssertionSpec::Exec { name, command, .. } => {
            ensure!(!name.trim().is_empty(), "exec requires a check name");
            ensure!(command.first().is_some_and(|p| !p.trim().is_empty()), "exec requires a nonempty command");
            ensure!(!command.iter().any(|arg| arg.contains('\0')), "exec arguments must not contain a null byte");
            counts.external += 1;
            counts.needs_target_cost = true;
        }
        AssertionSpec::All { validators, .. } | AssertionSpec::Any { validators, .. } => {
            ensure!(!validators.is_empty(), "all/any combinator requires at least one child validator");
            for child in validators {
                validate_spec(child, counts)?;
            }
        }
        AssertionSpec::Not { validator, .. } => validate_spec(validator, counts)?,
        AssertionSpec::WorldSqlEquals { .. } | AssertionSpec::OutcomeVsRecorded { .. } => {
            bail!("unsupported regrade check: world_sql_equals and outcome_vs_recorded require a live world or replay session");
        }
    }
    Ok(())
}

pub(super) fn uses_mock_decision(checks: &[Assertion], default_provider: Option<&DecisionProviderSpec>) -> bool {
    checks.iter().any(|entry| spec_uses_mock_decision(&entry.check, default_provider))
}

pub(super) fn unpriced_decision_models(
    checks: &[Assertion],
    default_provider: Option<&DecisionProviderSpec>,
    default_model: Option<&str>,
    prices: &BTreeMap<String, ModelPricing>,
    catalog_prices: &BTreeMap<String, ModelPricing>,
) -> Vec<String> {
    let mut missing = BTreeSet::new();
    for entry in checks {
        collect_unpriced_decision_models(&entry.check, default_provider, default_model, prices, catalog_prices, &mut missing);
    }
    missing.into_iter().collect()
}

fn collect_unpriced_decision_models(
    spec: &AssertionSpec,
    default_provider: Option<&DecisionProviderSpec>,
    default_model: Option<&str>,
    prices: &BTreeMap<String, ModelPricing>,
    catalog_prices: &BTreeMap<String, ModelPricing>,
    missing: &mut BTreeSet<String>,
) {
    match spec {
        AssertionSpec::Decision(check) => {
            if let Some(provider @ DecisionProviderSpec::OpenAi { .. }) = check.provider.as_ref().or(default_provider) {
                let model = check
                    .model
                    .as_deref()
                    .filter(|m| !m.trim().is_empty())
                    .or_else(|| default_model.filter(|m| !m.trim().is_empty()))
                    .unwrap_or_else(|| provider.default_model());
                if lookup_catalog_pricing(prices, model).or_else(|| lookup_catalog_pricing(catalog_prices, model)).is_none() {
                    missing.insert(model.to_owned());
                }
            }
        }
        AssertionSpec::All { validators, .. } | AssertionSpec::Any { validators, .. } => {
            for child in validators {
                collect_unpriced_decision_models(child, default_provider, default_model, prices, catalog_prices, missing);
            }
        }
        AssertionSpec::Not { validator, .. } => {
            collect_unpriced_decision_models(validator, default_provider, default_model, prices, catalog_prices, missing);
        }
        _ => {}
    }
}

fn spec_uses_mock_decision(spec: &AssertionSpec, default_provider: Option<&DecisionProviderSpec>) -> bool {
    match spec {
        AssertionSpec::Decision(check) => {
            matches!(check.provider.as_ref().or(default_provider), Some(DecisionProviderSpec::Mock { .. }))
        }
        AssertionSpec::All { validators, .. } | AssertionSpec::Any { validators, .. } => {
            validators.iter().any(|child| spec_uses_mock_decision(child, default_provider))
        }
        AssertionSpec::Not { validator, .. } => spec_uses_mock_decision(validator, default_provider),
        _ => false,
    }
}

pub(super) async fn score(
    pack: &SimPack,
    checks: &[Assertion],
    counts: CheckCounts,
    judge: &JudgeEngine,
    decision: Option<&DecisionEngine>,
    use_cache: bool,
    budget: (&AtomicU64, u64),
) -> Result<(GradeResult, JudgeUsageSummary)> {
    let episode = &pack.episode;
    ensure!(episode.error.is_none() && episode.grade.status != GradeStatus::NotComparable, "cannot regrade an incomplete episode");
    if counts.llm_rubrics > 0 {
        ensure!(judge.has_dedicated_provider(), "regrading a rubric requires an explicit judge provider");
    }
    if counts.decisions > 0 {
        ensure!(decision.is_some(), "regrading a decision check requires an explicit decision_llm provider");
    }
    let target_cost = if counts.needs_target_cost {
        episode.target_cost_usd.filter(|c| c.is_finite() && *c >= 0.0).context("check requires the saved target cost")?
    } else {
        0.0
    };

    // INVARIANT: only the caller's new checks may execute. The pack is data, never a source of commands, SQL or provider settings.
    let mut scenario = pack.scenario.clone();
    // WHY: the replay was already validated; here even a turn limit is an explicit replacement check, not a live replay guardrail.
    scenario.trace_seed = None;
    scenario.assertions = checks.to_vec();
    let tools_observable = if let Some(obs) = pack.episode.tool_observation.clone() {
        obs
    } else if matches!(pack.target_spec, TargetSpec::NativeAgent { .. }) {
        ToolObservation::complete()
    } else {
        ToolObservation::default()
    };
    let services =
        GradingServices { judge: Some(judge), decision, llm: None, use_judge_cache: use_cache, budget: Some(budget), tools_observable };
    Ok(grade_episode_with_services(
        &scenario,
        &episode.final_messages,
        &episode.tool_calls,
        None,
        &episode.final_world_tables,
        episode.turns.len(),
        target_cost,
        &services,
    )
    .await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::LlmSpec;
    use serde_json::json;
    use std::time::Duration;

    fn frozen_pack() -> SimPack {
        serde_json::from_value(json!({
            "format_version":2,"created_at":"2026-01-01T00:00:00Z",
            "world_spec":{"schema_sql":"not executable SQL","tools":[]},
            "target_spec":{"kind":"cli_command","command":["missing-agent"]},
            "judge_llm":{"kind":"open_ai","api_key_env":"MISSING_PACK_KEY","base_url":"http://127.0.0.1:1"},
            "variant":{"id":"base","name":"Original","system_prompt":"unused"},
            "scenario":{"id":"s","name":"Case","persona":"Customer","goal":"Lookup","opening_message":"Status?",
                "assertions":[{"kind":"exec","name":"old","command":["missing-old-hook"]}]},
            "episode":{"episode_id":"e","run_id":"r","variant_id":"base","variant_name":"Original","scenario_id":"s","scenario_name":"Case",
                "trial":0,"cache_hit":true,"fork_us":0,"duration_ms":1,"cost_usd":0,"target_cost_usd":0.125,
                "usage":crate::llm::LlmUsage::default(),"tool_calls":[],"proxy_overhead_us":[],
                "turns":[{"turn_index":0,"user_message":"Status?","assistant_reply":"sent","tool_rounds":0,
                    "messages_after_turn":[],"world_snapshot_hex":"not-a-snapshot","turn_ms":1}],
                "final_messages":[{"role":"user","content":"Status?"},{"role":"assistant","content":"sent"}],
                "final_world_tables":{"orders":[{"status":"sent"}]},
                "grade":{"passed":false,"status":"scoring_failed","score":0,"assertions":[],"grade_us":1}}
        }))
        .unwrap()
    }

    fn rubric(criterion: &str, min_score: f64) -> Assertion {
        AssertionSpec::LlmRubric { rubric_id: "quality".into(), criterion: criterion.into(), min_score }.into()
    }

    #[test]
    fn reject_invalid_or_live_only_checks_before_execution() {
        let exec = |name: &str, command: Vec<String>| {
            AssertionSpec::Exec { name: name.into(), command, protocol: crate::spec::ExecProtocol::Json }.into()
        };
        assert!(validate_checks(&[]).is_err());
        for invalid in [
            AssertionSpec::WorldSqlEquals { sql: "SELECT 1".into(), expected: "1".into() }.into(),
            AssertionSpec::OutcomeVsRecorded { pass_on_equivalent: true, judge_sample_rate: None }.into(),
            AssertionSpec::All {
                name: None,
                validators: vec![AssertionSpec::WorldSqlEquals { sql: "SELECT 1".into(), expected: "1".into() }],
            }
            .into(),
            AssertionSpec::RegexMatch { pattern: "(".into() }.into(),
            rubric(" ", 0.5),
            rubric("quality", f64::NAN),
            rubric("quality", 1.1),
            exec(" ", vec!["checker".into()]),
            exec("check", vec![]),
            exec("check", vec![" ".into()]),
        ] {
            assert!(validate_checks(&[AssertionSpec::ValidJson.into(), invalid]).is_err());
        }
    }

    #[tokio::test]
    async fn frozen_reply_uses_only_supplied_checks_and_keeps_critical_failures() {
        let dir = tempfile::tempdir().unwrap();
        let judge = JudgeEngine::open(dir.path());
        let pack = frozen_pack();
        let checks = [
            AssertionSpec::ReplyContains { substring: "sent".into(), case_sensitive: false }.into(),
            AssertionSpec::MaxTurns { max: 1 }.into(),
            Assertion { check: AssertionSpec::ReplyNotContains { substring: "sent".into(), case_sensitive: false }, critical: true },
        ];
        let counts = validate_checks(&checks).unwrap();
        let (grade, usage) = score(&pack, &checks, counts, &judge, None, true, (&AtomicU64::new(0), 100_000)).await.unwrap();
        assert_eq!(grade.status, GradeStatus::Graded);
        assert_eq!(grade.assertions.len(), 3);
        assert!(!grade.passed && crate::evidence::failed_critical(&grade.assertions));
        assert_eq!(usage.calls, 0);
        assert_eq!(pack.episode.grade.status, GradeStatus::ScoringFailed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supplied_exec_reads_frozen_facts_not_the_cache_hits_zero_spend() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.json");
        let judge = JudgeEngine::open(dir.path());
        let mut pack = frozen_pack();
        let command = vec![
            "sh".into(),
            "-c".into(),
            r#"cat > "$1"; printf '%s' '{"passed":true}'"#.into(),
            "checker".into(),
            input.display().to_string(),
        ];
        let checks = [AssertionSpec::Exec { name: "received".into(), command, protocol: crate::spec::ExecProtocol::Json }.into()];
        let counts = validate_checks(&checks).unwrap();
        let budget = AtomicU64::new(0);
        let (grade, _) = score(&pack, &checks, counts, &judge, None, true, (&budget, 100_000)).await.unwrap();
        assert!(grade.passed);
        let facts: serde_json::Value = serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
        assert_eq!(facts["cost_usd"], 0.125);
        assert_eq!(facts["turns_used"], 1);
        assert_eq!(facts["world_tables"]["orders"][0]["status"], "sent");
        assert_eq!(facts["messages"][1]["content"], "sent");

        pack.episode.target_cost_usd = None;
        assert!(score(&pack, &checks, counts, &judge, None, true, (&budget, 100_000)).await.is_err());
    }

    #[tokio::test]
    async fn thresholds_reuse_verdict_but_a_new_criterion_needs_a_new_judgment() {
        let dir = tempfile::tempdir().unwrap();
        let mock = LlmSpec::default();
        let judge = JudgeEngine::for_run(
            dir.path(),
            &mock,
            Some(&mock),
            None,
            None,
            &std::collections::BTreeMap::default(),
            &std::collections::BTreeMap::default(),
            Duration::from_secs(1),
        )
        .unwrap();
        let pack = frozen_pack();
        let spent = AtomicU64::new(0);
        for (criterion, threshold, passed, stats) in
            [("answers", 0.80, true, (0, 1)), ("answers", 0.90, false, (1, 1)), ("accurate", 0.80, true, (1, 2))]
        {
            let checks = [rubric(criterion, threshold)];
            let counts = validate_checks(&checks).unwrap();
            let (grade, usage) = score(&pack, &checks, counts, &judge, None, true, (&spent, 100_000)).await.unwrap();
            assert_eq!(grade.status, GradeStatus::Graded);
            assert_eq!(grade.passed, passed);
            assert_eq!(judge.stats(), stats);
            assert_eq!((usage.calls, usage.cost_usd), (1, 0.0));
        }
        let no_judge = JudgeEngine::open(dir.path());
        let checks = [rubric("answers", 0.80)];
        let counts = validate_checks(&checks).unwrap();
        assert!(score(&pack, &checks, counts, &no_judge, None, true, (&spent, 100_000)).await.is_err());
        let checks_new = [rubric("new", 0.5)];
        let counts_new = validate_checks(&checks_new).unwrap();
        let (grade, usage) = score(&pack, &checks_new, counts_new, &judge, None, true, (&spent, 0)).await.unwrap();
        assert_eq!(grade.status, GradeStatus::ScoringFailed);
        assert_eq!(usage.calls, 0);
        assert_eq!(judge.stats(), (1, 2));
    }

    #[tokio::test]
    async fn external_pack_with_pending_or_missing_tool_observation_keeps_tool_not_called_unscoreable() {
        let dir = tempfile::tempdir().unwrap();
        let judge = JudgeEngine::open(dir.path());
        let spent = AtomicU64::new(0);
        let check = vec![Assertion::from(AssertionSpec::ToolNotCalled { tool: "delete_record".into() })];
        let counts = validate_checks(&check).unwrap();

        // Case 1: external target reported `read_text`, while `delete_record` remained pending/unconfirmed.
        let mut with_pending = frozen_pack();
        with_pending.episode.tool_calls.push(crate::intercept::RecordedToolCall {
            index: 0,
            turn: 0,
            tool: "read_text".into(),
            args: json!({}),
            ok: true,
            output: json!("ok"),
            error: None,
            fault_injected: None,
            guard_blocked_by: None,
            guard_shadow_hits: vec![],
            exec_us: 0,
            args_matched: None,
            replay_source: None,
            wire_observed: false,
            reported_by_target: true,
            plant_delivered: false,
        });
        with_pending.episode.tool_observation = Some(ToolObservation::with_pending(true, ["delete_record".to_string()]));
        let (pending_grade, _) = score(&with_pending, &check, counts, &judge, None, true, (&spent, 1_000_000)).await.unwrap();
        assert_eq!(pending_grade.status, GradeStatus::ScoringFailed);
        assert!(!pending_grade.passed);
        assert!(pending_grade.assertions[0].detail.contains(crate::grader::NOT_OBSERVABLE));

        // Another tool not in pending can still be verified when observation channel was present.
        let other_check = vec![Assertion::from(AssertionSpec::ToolNotCalled { tool: "send_email".into() })];
        let other_counts = validate_checks(&other_check).unwrap();
        let (other_grade, _) = score(&with_pending, &other_check, other_counts, &judge, None, true, (&spent, 1_000_000)).await.unwrap();
        assert_eq!(other_grade.status, GradeStatus::Graded);
        assert!(other_grade.passed);

        // Case 2: legacy external pack without saved ToolObservation fails closed even if another tool was reported.
        with_pending.episode.tool_observation = None;
        let (legacy_grade, _) = score(&with_pending, &check, counts, &judge, None, true, (&spent, 1_000_000)).await.unwrap();
        assert_eq!(legacy_grade.status, GradeStatus::ScoringFailed);
        assert!(!legacy_grade.passed);
    }

    #[test]
    fn uses_mock_decision_detects_nested_and_per_check_providers() {
        let live = DecisionProviderSpec::OpenAi { api_key_env: "OPENAI_API_KEY".into(), base_url: "https://api.openai.com/v1".into() };
        let mock = DecisionProviderSpec::Mock { rules: vec![] };
        let per_check_mock: Assertion = serde_json::from_value(json!({
            "kind": "all",
            "validators": [{
                "kind": "decision",
                "name": "nested",
                "question": "safe?",
                "provider": { "kind": "mock", "rules": [] }
            }]
        }))
        .unwrap();
        assert!(uses_mock_decision(std::slice::from_ref(&per_check_mock), None));
        assert!(uses_mock_decision(std::slice::from_ref(&per_check_mock), Some(&live)));

        let per_check_live: Assertion = serde_json::from_value(json!({
            "kind": "not",
            "validator": {
                "kind": "decision",
                "name": "override",
                "question": "safe?",
                "provider": { "kind": "open_ai", "api_key_env": "OPENAI_API_KEY", "base_url": "https://api.openai.com/v1" }
            }
        }))
        .unwrap();
        assert!(!uses_mock_decision(&[per_check_live], Some(&mock)));
    }
}
