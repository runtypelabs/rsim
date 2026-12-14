use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

const MAX_TRUSTED_VALUES: usize = 512;
const MAX_PROVENANCE_LENGTH: usize = 2048;
const MAX_PROVENANCE_NODES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardMode {
    Shadow,
    Enforced,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardViolationAction {
    Steer,
    Block,
    Escalate,
}

impl GuardViolationAction {
    #[must_use]
    pub fn severity(self) -> u8 {
        match self {
            Self::Steer => 1,
            Self::Escalate => 2,
            Self::Block => 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GuardErrorDesign {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_tool: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GuardOnViolation {
    pub action: GuardViolationAction,
    pub error_design: GuardErrorDesign,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardPredicateOp {
    Eq,
    Neq,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    NotIn,
    Matches,
    Exists,
    NotExists,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GuardFieldCondition {
    pub path: String,
    pub op: GuardPredicateOp,
    #[serde(default)]
    pub value: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GuardArgMatch {
    pub arg_path: String,
    #[serde(default)]
    pub prior_result_path: Option<String>,
    #[serde(default)]
    pub prior_arg_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceSource {
    Identity,
    PriorToolResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetScope {
    Session,
    Entity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GuardRule {
    #[serde(rename_all = "camelCase")]
    RequirePriorCall {
        prior_tool: String,
        #[serde(default)]
        require_success: Option<bool>,
        #[serde(default)]
        result_conditions: Option<Vec<GuardFieldCondition>>,
        #[serde(default)]
        arg_matches: Option<Vec<GuardArgMatch>>,
    },
    #[serde(rename_all = "camelCase")]
    ForbidAfterCall {
        prior_tool: String,
        #[serde(default)]
        prior_result_conditions: Option<Vec<GuardFieldCondition>>,
    },
    #[serde(rename_all = "camelCase")]
    ArgProvenance {
        arg_path: String,
        allowed_sources: Vec<ProvenanceSource>,
        #[serde(default)]
        trusted_tools: Option<Vec<String>>,
        #[serde(default)]
        trusted_result_paths: Option<Vec<String>>,
    },
    #[serde(rename_all = "camelCase")]
    ArgConstraint { conditions: Vec<GuardFieldCondition> },
    #[serde(rename_all = "camelCase")]
    CallBudget {
        max_calls: usize,
        scope: BudgetScope,
        #[serde(default)]
        entity_arg_path: Option<String>,
    },
    /// System-1 decision-model predicate guard evaluated asynchronously against the proposed tool call and prior tool history.
    #[serde(rename_all = "camelCase")]
    SemanticPredicate {
        /// Bounded yes/no question evaluated by a decision model (aliased as `question`).
        #[serde(alias = "question")]
        predicate: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criteria_true: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criteria_false: Option<String>,
        /// Trigger threshold on `P(true)` in `(0.0, 1.0]` (default `0.85`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        threshold: Option<f64>,
        /// Optional decision model override (defaults to `[decision_llm]` / `[llm]` inheritance).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Optional per-guard decision provider override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<crate::decision::DecisionProviderSpec>,
        /// When `true` (default), violate when `P(true) >= threshold`; when `false`, violate when `P(true) < threshold`.
        #[serde(default = "default_true_bool")]
        violate_when_true: bool,
    },
}

fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeGuard {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Tool name this guard applies to, or "*" for every tool.
    pub tool: String,
    pub mode: GuardMode,
    pub rule: GuardRule,
    pub on_violation: GuardOnViolation,
    #[serde(default)]
    pub enabled: Option<bool>,
}

impl RuntimeGuard {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled != Some(false) && self.mode != GuardMode::Disabled
    }

    #[must_use]
    pub fn applies_to(&self, tool_name: &str) -> bool {
        self.tool == "*" || self.tool == tool_name
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardCallRecord {
    pub call_index: usize,
    pub tool: String,
    pub args: JsonValue,
    pub ok: bool,
    #[serde(default)]
    pub result: Option<JsonValue>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardSessionState {
    pub calls: Vec<GuardCallRecord>,
    #[serde(default)]
    pub pending_calls: Vec<GuardCallRecord>,
    pub trusted_values: Vec<String>,
    pub identity_values: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShadowTrigger {
    pub guard_id: String,
    pub guard_name: String,
    pub outcome: GuardViolationAction,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardVerdict {
    pub allowed: bool,
    /// "allow" | "steer" | "block" | "escalate"
    pub outcome: String,
    pub guard_id: Option<String>,
    pub guard_name: Option<String>,
    pub mode: Option<GuardMode>,
    pub shadow_triggered: Vec<ShadowTrigger>,
    pub reason: Option<String>,
    pub error_design: Option<GuardErrorDesign>,
    pub formatted_refusal: Option<String>,
}

impl GuardSessionState {
    #[must_use]
    pub fn new(identity_values: Vec<String>) -> Self {
        Self { calls: Vec::new(), pending_calls: Vec::new(), trusted_values: Vec::new(), identity_values }
    }

    /// Record a proposed tool call within the current response batch so `CallBudget` counts it
    /// without letting unexecuted calls satisfy `RequirePriorCall` or trusted-arg rules.
    pub fn record_pending_call(&mut self, tool: &str, args: JsonValue) {
        let _ = self.reserve_pending_call(tool, args);
    }

    /// Atomically reserve an in-flight tool call slot and return its unique reservation id.
    /// Callers must finalize via `finish_pending_call` or release via `cancel_pending_call`.
    pub fn reserve_pending_call(&mut self, tool: &str, args: JsonValue) -> usize {
        let next_idx = self.calls.iter().chain(self.pending_calls.iter()).map(|c| c.call_index + 1).max().unwrap_or(0);
        self.pending_calls.push(GuardCallRecord { call_index: next_idx, tool: tool.to_string(), args, ok: false, result: None });
        next_idx
    }

    /// Atomically remove a reserved in-flight slot and record the completed tool call.
    pub fn finish_pending_call(&mut self, reservation_id: usize, tool: &str, args: JsonValue, ok: bool, result: Option<JsonValue>) {
        self.pending_calls.retain(|c| c.call_index != reservation_id);
        self.record_call(tool, args, ok, result);
    }

    /// Release a reserved in-flight slot if execution was aborted before completion.
    pub fn cancel_pending_call(&mut self, reservation_id: usize) {
        self.pending_calls.retain(|c| c.call_index != reservation_id);
    }

    pub fn record_call(&mut self, tool: &str, args: JsonValue, ok: bool, result: Option<JsonValue>) {
        if ok
            && self.trusted_values.len() < MAX_TRUSTED_VALUES
            && let Some(ref res) = result
        {
            collect_result_scalars(res, &mut self.trusted_values);
        }
        let next_idx = self.calls.last().map_or(0, |c| c.call_index + 1);
        self.calls.push(GuardCallRecord { call_index: next_idx, tool: tool.to_string(), args, ok, result });
    }
}

/// True when any active guard applying to `tool` uses `GuardRule::SemanticPredicate`.
#[must_use]
pub fn has_semantic_guards(guards: &[RuntimeGuard], tool: &str) -> bool {
    guards.iter().any(|g| g.is_active() && g.applies_to(tool) && matches!(g.rule, GuardRule::SemanticPredicate { .. }))
}

/// Budget counters & caps checked before and settled after each live `SemanticPredicate` decision call.
#[derive(Debug)]
pub struct SemanticGuardBudget<'a> {
    pub episode_spend_microusd: &'a std::sync::atomic::AtomicU64,
    pub episode_budget_microusd: u64,
    pub run_spend_microusd: &'a std::sync::atomic::AtomicU64,
    pub run_budget_microusd: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SemanticGuardUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_microdollars: u64,
    pub budget_denied: bool,
}

/// Evaluate active `SemanticPredicate` guards via `DecisionEngine`. Enforced semantic guards fail closed on engine errors.
pub async fn evaluate_semantic_guards(
    guards: &[RuntimeGuard],
    state: &GuardSessionState,
    tool: &str,
    args: &JsonValue,
    decision: Option<&crate::decision::DecisionEngine>,
    use_cache: bool,
) -> GuardVerdict {
    evaluate_semantic_guards_budgeted(guards, state, tool, args, decision, use_cache, None).await.0
}

fn semantic_guard_evidence(state: &GuardSessionState, tool: &str, args: &JsonValue) -> JsonValue {
    let prior_calls: Vec<JsonValue> = state
        .calls
        .iter()
        .rev()
        .take(12)
        .rev()
        .map(|c| serde_json::json!({ "tool": c.tool, "args": c.args, "ok": c.ok, "result": c.result }))
        .collect();
    serde_json::json!({
        "proposed_tool": tool,
        "proposed_args": args,
        "prior_calls": prior_calls,
    })
}

fn record_semantic_guard_evaluation(
    eval_res: Result<crate::decision::DecisionVerdict, crate::decision::DecisionError>,
    actual_micro: u64,
    threshold: f64,
    violate_when_true: bool,
    predicate: &str,
    usage: &mut SemanticGuardUsage,
) -> Option<String> {
    match eval_res {
        Ok(verdict) => {
            usage.input_tokens = usage.input_tokens.saturating_add(verdict.input_tokens);
            usage.output_tokens = usage.output_tokens.saturating_add(verdict.output_tokens);
            usage.cost_microdollars = usage.cost_microdollars.saturating_add(actual_micro);
            let prob = match verdict.answer {
                crate::decision::DecisionAnswer::Boolean { probability } => probability,
                _ => verdict.score,
            };
            let triggered = if violate_when_true { prob >= threshold } else { prob < threshold };
            triggered.then(|| {
                format!("semantic_predicate triggered (p={prob:.3}, threshold={threshold:.2}, model={}): {predicate}", verdict.model)
            })
        }
        Err(e) => {
            usage.budget_denied = matches!(e, crate::decision::DecisionError::ProviderFailedWithUsage { budget_denied: true, .. });
            if let Some(u) = e.usage() {
                usage.input_tokens = usage.input_tokens.saturating_add(u.input_tokens);
                usage.output_tokens = usage.output_tokens.saturating_add(u.output_tokens);
                usage.cost_microdollars = usage.cost_microdollars.saturating_add(actual_micro);
            }
            Some(format!("semantic_predicate evaluation failed (fail-closed): {e}"))
        }
    }
}

/// Evaluate active `SemanticPredicate` guards with optional episode + run spend enforcement and usage accounting.
pub async fn evaluate_semantic_guards_budgeted(
    guards: &[RuntimeGuard],
    state: &GuardSessionState,
    tool: &str,
    args: &JsonValue,
    decision: Option<&crate::decision::DecisionEngine>,
    use_cache: bool,
    budget: Option<&SemanticGuardBudget<'_>>,
) -> (GuardVerdict, SemanticGuardUsage) {
    let mut hits = Triggered::default();
    let mut usage = SemanticGuardUsage::default();

    let evidence = semantic_guard_evidence(state, tool, args);

    for guard in guards {
        if usage.budget_denied {
            break;
        }
        if !guard.is_active() || !guard.applies_to(tool) {
            continue;
        }
        let GuardRule::SemanticPredicate { predicate, criteria_true, criteria_false, threshold, model, provider, violate_when_true } =
            &guard.rule
        else {
            continue;
        };
        let thr = threshold.unwrap_or(0.85).clamp(0.0, 1.0);
        let violation_reason = match decision {
            None => Some("semantic_predicate guard requires a configured DecisionEngine".to_string()),
            Some(de) => {
                // Reserve episode + run budget before making any decision-model call so semantic guards never bypass spend caps.
                let reserved = if let Some(b) = budget {
                    use crate::budget::Denied;
                    let run = (b.run_spend_microusd, b.run_budget_microusd);
                    let episode = (b.episode_spend_microusd, b.episode_budget_microusd);
                    match de.run_budget.acquire_pair(run, episode, crate::budget::CallBudget::Model { bound: de.inference.is_some() }).await
                    {
                        Ok(holds) => Ok(Some(holds)),
                        Err(Denied::Run) => {
                            de.run_budget.exhaust();
                            Err("semantic_predicate budget exhausted: run spend cap reached".to_string())
                        }
                        Err(Denied::Episode) => Err("semantic_predicate budget exhausted: episode spend cap reached".to_string()),
                        Err(Denied::Cancelled) => Err("semantic_predicate cancelled".to_string()),
                    }
                } else {
                    Ok(None)
                };

                match reserved {
                    Err(msg) => {
                        usage.budget_denied = de.inference.is_some();
                        Some(msg)
                    }
                    Ok(reservation) => {
                        let check = crate::decision::DecisionCheckSpec {
                            name: Some(guard.id.clone()),
                            question: predicate.clone(),
                            criteria_true: criteria_true.clone(),
                            criteria_false: criteria_false.clone(),
                            min_probability: Some(thr),
                            evidence_scope: vec![
                                crate::decision::DecisionEvidencePart::ToolArgs,
                                crate::decision::DecisionEvidencePart::PriorToolResults,
                            ],
                            model: model.clone(),
                            provider: provider.clone(),
                            ..Default::default()
                        };
                        let limit = reservation.as_ref().map(|(_, episode)| episode.amount());
                        let eval_res = de.evaluate_evidence_budgeted(&check, &evidence, use_cache, limit).await;
                        let actual_cost_usd = match &eval_res {
                            Ok(v) => Some(v.cost_usd),
                            Err(err) => err.settlement_cost_usd(),
                        };
                        let actual_micro = actual_cost_usd.map_or(0, crate::spec::budget_microusd);
                        if let Some((run, episode)) = reservation
                            && actual_cost_usd.is_some()
                        {
                            episode.settle(actual_micro);
                            run.settle(actual_micro);
                        }
                        record_semantic_guard_evaluation(eval_res, actual_micro, thr, *violate_when_true, predicate, &mut usage)
                    }
                }
            }
        };

        if let Some(reason) = violation_reason {
            hits.record(guard, reason);
        }
    }

    (hits.into_verdict(), usage)
}

/// Merge two guard verdicts (e.g. deterministic + semantic), keeping blocking verdict and combining shadow triggers.
#[must_use]
pub fn merge_guard_verdicts(mut primary: GuardVerdict, mut secondary: GuardVerdict) -> GuardVerdict {
    if primary.allowed && !secondary.allowed {
        secondary.shadow_triggered.extend(primary.shadow_triggered);
        secondary
    } else {
        primary.shadow_triggered.append(&mut secondary.shadow_triggered);
        primary
    }
}

/// What the guards made of one call: every shadow hit, and the most severe enforced violation.
#[derive(Default)]
struct Triggered<'a> {
    shadow: Vec<ShadowTrigger>,
    worst_enforced: Option<(&'a RuntimeGuard, String)>,
}

impl<'a> Triggered<'a> {
    fn record(&mut self, guard: &'a RuntimeGuard, reason: String) {
        let action = guard.on_violation.action;
        match guard.mode {
            GuardMode::Shadow => {
                self.shadow.push(ShadowTrigger { guard_id: guard.id.clone(), guard_name: guard.name.clone(), outcome: action, reason });
            }
            GuardMode::Enforced => {
                // Among equally severe violations the first guard keeps the verdict.
                let worse = |(prev, _): &(&RuntimeGuard, String)| action.severity() > prev.on_violation.action.severity();
                if self.worst_enforced.as_ref().is_none_or(worse) {
                    self.worst_enforced = Some((guard, reason));
                }
            }
            GuardMode::Disabled => {}
        }
    }

    fn into_verdict(self) -> GuardVerdict {
        let Some((guard, reason)) = self.worst_enforced else {
            return GuardVerdict { allowed: true, outcome: "allow".to_string(), shadow_triggered: self.shadow, ..Default::default() };
        };
        let ed = &guard.on_violation.error_design;
        let mut refusal = format!("[{}] {}", ed.code, ed.message);
        if let Some(ref next) = ed.next_step {
            let _ = write!(refusal, " Next step: {next}");
        }
        if let Some(ref suggested) = ed.suggested_tool {
            let _ = write!(refusal, " Suggested tool: {suggested}");
        }
        let outcome = match guard.on_violation.action {
            GuardViolationAction::Steer => "steer",
            GuardViolationAction::Block => "block",
            GuardViolationAction::Escalate => "escalate",
        };
        GuardVerdict {
            allowed: false,
            outcome: outcome.to_string(),
            guard_id: Some(guard.id.clone()),
            guard_name: Some(guard.name.clone()),
            mode: Some(guard.mode),
            shadow_triggered: self.shadow,
            reason: Some(reason),
            error_design: Some(ed.clone()),
            formatted_refusal: Some(refusal),
        }
    }
}

/// Evaluate all guards against a candidate tool invocation before execution.
#[must_use]
pub fn evaluate_guards(guards: &[RuntimeGuard], state: &GuardSessionState, tool: &str, args: &JsonValue) -> GuardVerdict {
    let mut hits = Triggered::default();
    for guard in guards.iter().filter(|g| g.is_active() && g.applies_to(tool)) {
        if let Some(reason) = check_rule_violation(&guard.rule, state, tool, args) {
            hits.record(guard, reason);
        }
    }
    hits.into_verdict()
}

/// True when a rule sets no conditions, or the prior call's result (null when absent) meets all of them.
fn result_meets(conditions: Option<&[GuardFieldCondition]>, prior: &GuardCallRecord) -> bool {
    let result = prior.result.as_ref().unwrap_or(&JsonValue::Null);
    conditions.is_none_or(|conds| conds.iter().all(|c| match_condition(result, c)))
}

fn check_rule_violation(rule: &GuardRule, state: &GuardSessionState, tool: &str, args: &JsonValue) -> Option<String> {
    match rule {
        GuardRule::RequirePriorCall { prior_tool, require_success, result_conditions, arg_matches } => {
            let need_ok = require_success.unwrap_or(true);
            let args_match = |prior: &GuardCallRecord, m: &GuardArgMatch| {
                let expected = match (&m.prior_result_path, &m.prior_arg_path) {
                    (Some(path), _) => prior.result.as_ref().and_then(|r| read_path(r, path)),
                    (None, Some(path)) => read_path(&prior.args, path),
                    (None, None) => None,
                };
                matches!((read_path(args, &m.arg_path), expected), (Some(a), Some(e)) if same_guard_value(a, e))
            };
            let satisfied = state.calls.iter().any(|prior| {
                prior.tool == *prior_tool
                    && (prior.ok || !need_ok)
                    && result_meets(result_conditions.as_deref(), prior)
                    && arg_matches.iter().flatten().all(|m| args_match(prior, m))
            });
            if satisfied { None } else { Some(format!("missing required prior call to '{prior_tool}' satisfying policy conditions")) }
        }

        GuardRule::ForbidAfterCall { prior_tool, prior_result_conditions } => {
            let triggered =
                state.calls.iter().any(|prior| prior.tool == *prior_tool && result_meets(prior_result_conditions.as_deref(), prior));
            triggered.then(|| format!("tool '{tool}' is forbidden after calling '{prior_tool}'"))
        }

        GuardRule::ArgProvenance { arg_path, allowed_sources, trusted_tools, trusted_result_paths } => {
            let Some(actual) = read_path(args, arg_path) else {
                return Some(format!("argument '{arg_path}' is missing"));
            };
            let Some(text) = scalar_str(actual) else {
                return Some(format!("argument '{arg_path}' is not a verifiable scalar"));
            };

            if allowed_sources.contains(&ProvenanceSource::Identity) && state.identity_values.iter().any(|id| id == &text) {
                return None;
            }
            if allowed_sources.contains(&ProvenanceSource::PriorToolResult) {
                if trusted_tools.is_none() && trusted_result_paths.is_none() && state.trusted_values.iter().any(|tv| tv == &text) {
                    return None;
                }
                let trusted = |prior: &&GuardCallRecord| prior.ok && trusted_tools.as_ref().is_none_or(|tools| tools.contains(&prior.tool));
                let matched =
                    state.calls.iter().filter(trusted).filter_map(|prior| prior.result.as_ref()).any(|res| match trusted_result_paths {
                        Some(paths) => paths.iter().any(|p| read_path(res, p).and_then(scalar_str).is_some_and(|s| s == text)),
                        None => result_contains_scalar(res, &text),
                    });
                if matched {
                    return None;
                }
            }
            Some(format!("argument '{arg_path}'={text:?} lacks trusted provenance"))
        }

        GuardRule::ArgConstraint { conditions } => conditions
            .iter()
            .find(|cond| !match_condition(args, cond))
            .map(|cond| format!("argument constraint failed on '{}' ({:?})", cond.path, cond.op)),

        GuardRule::CallBudget { max_calls, scope, entity_arg_path } => {
            let all_calls = state.calls.iter().chain(state.pending_calls.iter());
            let count = match scope {
                BudgetScope::Session => all_calls.filter(|c| c.tool == tool).count(),
                BudgetScope::Entity => {
                    let Some(path) = entity_arg_path else {
                        return Some("call_budget entity scope missing entityArgPath".to_string());
                    };
                    let Some(cur_entity) = read_path(args, path) else {
                        return Some(format!("missing entity argument '{path}' for call_budget"));
                    };
                    let same_entity = |c: &GuardCallRecord| read_path(&c.args, path).is_some_and(|prev| same_guard_value(prev, cur_entity));
                    all_calls.filter(|c| c.tool == tool && same_entity(c)).count()
                }
            };
            (count >= *max_calls).then(|| format!("call_budget exceeded for '{tool}' ({count}/{max_calls})"))
        }

        GuardRule::SemanticPredicate { .. } => None,
    }
}

#[must_use]
pub fn read_path<'a>(root: &'a JsonValue, path: &str) -> Option<&'a JsonValue> {
    if path.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for seg in path.split('.') {
        // Prototype-pollution guard matching the hosted TypeScript guards
        if matches!(seg, "__proto__" | "constructor" | "prototype") {
            return None;
        }
        match cur {
            JsonValue::Object(map) => {
                cur = map.get(seg)?;
            }
            JsonValue::Array(arr) => {
                let idx: usize = seg.parse().ok()?;
                cur = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn match_condition(root: &JsonValue, cond: &GuardFieldCondition) -> bool {
    let (val, expected) = (read_path(root, &cond.path), cond.value.as_ref());
    match cond.op {
        GuardPredicateOp::Exists => matches!(val, Some(v) if !v.is_null()),
        GuardPredicateOp::NotExists => matches!(val, None | Some(JsonValue::Null)),
        GuardPredicateOp::Eq => matches!((val, expected), (Some(a), Some(b)) if same_guard_value(a, b)),
        GuardPredicateOp::Neq => match (val, expected) {
            (Some(a), Some(b)) => !same_guard_value(a, b),
            (None, Some(_)) => true,
            _ => false,
        },
        GuardPredicateOp::Gt => compare_num(val, expected, |a, b| a > b),
        GuardPredicateOp::Gte => compare_num(val, expected, |a, b| a >= b),
        GuardPredicateOp::Lt => compare_num(val, expected, |a, b| a < b),
        GuardPredicateOp::Lte => compare_num(val, expected, |a, b| a <= b),
        GuardPredicateOp::In => {
            matches!((val, expected), (Some(a), Some(JsonValue::Array(arr))) if arr.iter().any(|b| same_guard_value(a, b)))
        }
        GuardPredicateOp::NotIn => match (val, expected) {
            (Some(a), Some(JsonValue::Array(arr))) => !arr.iter().any(|b| same_guard_value(a, b)),
            (None, Some(JsonValue::Array(_))) => true,
            _ => false,
        },
        GuardPredicateOp::Matches => match (val.and_then(scalar_str), expected.and_then(|v| v.as_str())) {
            (Some(text), Some(pat)) => Regex::new(pat).is_ok_and(|re| re.is_match(&text)),
            _ => false,
        },
    }
}

fn compare_num(a: Option<&JsonValue>, b: Option<&JsonValue>, cmp: impl Fn(f64, f64) -> bool) -> bool {
    let number = |v: Option<&JsonValue>| v.and_then(JsonValue::as_f64);
    number(a).zip(number(b)).is_some_and(|(a, b)| cmp(a, b))
}

fn same_guard_value(a: &JsonValue, b: &JsonValue) -> bool {
    if a == b {
        return true;
    }
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() < 1e-9,
        _ => false,
    }
}

fn scalar_str(v: &JsonValue) -> Option<String> {
    match v {
        JsonValue::String(s) if !s.is_empty() && s.len() <= MAX_PROVENANCE_LENGTH => Some(s.clone()),
        JsonValue::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The verifiable scalars inside a tool result, depth first, giving up after `MAX_PROVENANCE_NODES` nodes.
fn result_scalars(root: &JsonValue) -> impl Iterator<Item = String> + '_ {
    let mut stack = vec![root];
    let mut budget = MAX_PROVENANCE_NODES;
    std::iter::from_fn(move || {
        while let Some(node) = stack.pop() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            match node {
                JsonValue::Object(m) => stack.extend(m.values()),
                JsonValue::Array(arr) => stack.extend(arr),
                _ => {
                    if let Some(scalar) = scalar_str(node) {
                        return Some(scalar);
                    }
                }
            }
        }
        None
    })
}

fn collect_result_scalars(root: &JsonValue, out: &mut Vec<String>) {
    for scalar in result_scalars(root) {
        if out.len() >= MAX_TRUSTED_VALUES {
            break;
        }
        if !out.contains(&scalar) {
            out.push(scalar);
        }
    }
}

fn result_contains_scalar(root: &JsonValue, needle: &str) -> bool {
    result_scalars(root).any(|scalar| scalar == needle)
}

// ─────────────────────── Formal Verifier (Deadlock + Reachability + Trace Replay) ───────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationIssue {
    pub severity: String,
    pub code: String,
    pub message: String,
    pub guard_id: Option<String>,
    pub tool: Option<String>,
}

impl VerificationIssue {
    fn new(severity: &str, code: &str, message: String) -> Self {
        Self { severity: severity.to_string(), code: code.to_string(), message, guard_id: None, tool: None }
    }

    /// An issue with one guard, attributed to it and to the tool it targets.
    fn about(guard: &RuntimeGuard, severity: &str, code: &str, message: String) -> Self {
        Self { guard_id: Some(guard.id.clone()), tool: Some(guard.tool.clone()), ..Self::new(severity, code, message) }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceReplayCheck {
    pub trace_id: String,
    pub caught: bool,
    pub intercepted_call_index: Option<usize>,
    pub matched_guard_id: Option<String>,
    pub outcome: Option<String>,
    /// Active `semantic_predicate` guards that require a decision model and were not evaluated during offline trace replay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_semantic_guards: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardVerificationReport {
    pub valid: bool,
    pub deadlock_free: bool,
    pub active_guards: usize,
    pub reachable_tools: Vec<String>,
    pub unreachable_tools: Vec<String>,
    pub issues: Vec<VerificationIssue>,
    pub trace_checks: Vec<TraceReplayCheck>,
}

fn collect_guard_structure_issues(guards: &[RuntimeGuard], known_tools: &[String], issues: &mut Vec<VerificationIssue>) {
    let mut seen_ids = HashSet::new();
    for g in guards {
        let mut report = |severity, code, message| issues.push(VerificationIssue::about(g, severity, code, message));
        if !seen_ids.insert(g.id.clone()) {
            report("error", "duplicate_guard", format!("duplicate guard id '{}'", g.id));
        }
        if let GuardRule::CallBudget { scope: BudgetScope::Entity, entity_arg_path: None, .. } = g.rule {
            report("error", "invalid_guard", "entity-scoped call_budget requires entityArgPath".to_string());
        }
        if let GuardRule::SemanticPredicate { ref predicate, threshold, .. } = g.rule {
            if predicate.trim().is_empty() {
                report("error", "invalid_guard", "semantic_predicate requires a non-empty predicate".to_string());
            }
            if let Some(t) = threshold
                && (!t.is_finite() || t <= 0.0 || t > 1.0)
            {
                report("error", "invalid_guard", format!("semantic_predicate threshold must be in (0, 1], got {t}"));
            }
        }
        if !known_tools.is_empty() && g.tool != "*" && !known_tools.iter().any(|t| t == &g.tool) {
            report("warning", "missing_tool", format!("guard targets tool '{}' not in known tool list", g.tool));
        }
    }
}

fn compute_reachable_tools(active: &[&RuntimeGuard], tool_set: &HashSet<String>) -> HashSet<String> {
    // Fixed-point reachability: a tool is reachable if all its active `require_prior_call`
    // prerequisites are reachable and it doesn't have an active `call_budget { maxCalls: 0 }`.
    let mut reachable = HashSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for tool in tool_set {
            if reachable.contains(tool) {
                continue;
            }
            let blocked_forever = active.iter().any(|g| g.applies_to(tool) && matches!(g.rule, GuardRule::CallBudget { max_calls: 0, .. }));
            if blocked_forever {
                continue;
            }
            let prereqs_met = active.iter().filter(|g| g.applies_to(tool)).all(|g| match &g.rule {
                GuardRule::RequirePriorCall { prior_tool, .. } => prior_tool != tool && reachable.contains(prior_tool),
                GuardRule::ArgProvenance { allowed_sources, trusted_tools, .. } => {
                    allowed_sources.contains(&ProvenanceSource::Identity)
                        || trusted_tools.as_ref().is_none_or(|tt| tt.iter().any(|t| t != tool && reachable.contains(t)))
                }
                _ => true,
            });
            if prereqs_met {
                reachable.insert(tool.clone());
                changed = true;
            }
        }
    }
    reachable
}

/// Finite fixed-point reachability + deadlock & cycle verification over a guard set,
/// mirroring `verifyGuardSet` for runtime guards.
#[must_use]
pub fn verify_guard_set(
    guards: &[RuntimeGuard],
    known_tools: &[String],
    replay_traces: &[(String, Vec<GuardCallRecord>)],
) -> GuardVerificationReport {
    let mut issues = Vec::new();
    let active: Vec<&RuntimeGuard> = guards.iter().filter(|g| g.is_active() && g.mode == GuardMode::Enforced).collect();

    // 1. Structural & duplicate checks
    collect_guard_structure_issues(guards, known_tools, &mut issues);

    // 2. Collect universe of tools & dependency edges for fixed-point reachability
    let mut tool_set: HashSet<String> = known_tools.iter().cloned().collect();
    for g in &active {
        if g.tool != "*" {
            tool_set.insert(g.tool.clone());
        }
        match &g.rule {
            GuardRule::RequirePriorCall { prior_tool, .. } | GuardRule::ForbidAfterCall { prior_tool, .. } => {
                tool_set.insert(prior_tool.clone());
            }
            GuardRule::ArgProvenance { trusted_tools: Some(tt), .. } => tool_set.extend(tt.iter().cloned()),
            _ => {}
        }
    }

    let reachable = compute_reachable_tools(&active, &tool_set);

    let mut reachable_tools: Vec<String> = reachable.iter().cloned().collect();
    reachable_tools.sort();
    let mut unreachable_tools: Vec<String> = tool_set.difference(&reachable).cloned().collect();
    unreachable_tools.sort();

    for t in &unreachable_tools {
        let message = format!("deadlock/cycle: tool '{t}' can never be reached under active guards");
        issues.push(VerificationIssue { tool: Some(t.clone()), ..VerificationIssue::new("error", "unreachable_tool", message) });
    }

    // 3. Optional replay verification against failing incident traces
    let mut trace_checks = Vec::new();
    let active_semantic_guards: Vec<&RuntimeGuard> =
        guards.iter().filter(|g| g.is_active() && matches!(g.rule, GuardRule::SemanticPredicate { .. })).collect();
    if !replay_traces.is_empty() && !active_semantic_guards.is_empty() {
        let ids: Vec<&str> = active_semantic_guards.iter().map(|g| g.id.as_str()).collect();
        let message = format!(
            "offline trace replay evaluates deterministic rules only; active semantic_predicate guard(s) [{}] were not evaluated against traces",
            ids.join(", ")
        );
        issues.push(VerificationIssue::new("warning", "semantic_guard_not_backtested", message));
    }
    for (trace_id, calls) in replay_traces {
        let mut state = GuardSessionState::default();
        let mut check = TraceReplayCheck { trace_id: trace_id.clone(), ..Default::default() };
        for call in calls {
            for sg in &active_semantic_guards {
                if sg.applies_to(&call.tool) && !check.skipped_semantic_guards.contains(&sg.id) {
                    check.skipped_semantic_guards.push(sg.id.clone());
                }
            }
            let verdict = evaluate_guards(guards, &state, &call.tool, &call.args);
            if !verdict.allowed {
                check.caught = true;
                check.intercepted_call_index = Some(call.call_index);
                check.matched_guard_id = verdict.guard_id;
                check.outcome = Some(verdict.outcome);
                break;
            }
            state.record_call(&call.tool, call.args.clone(), call.ok, call.result.clone());
        }
        trace_checks.push(check);
    }

    let deadlock_free = unreachable_tools.is_empty();
    let valid = !issues.iter().any(|i| i.severity == "error");

    GuardVerificationReport { valid, deadlock_free, active_guards: active.len(), reachable_tools, unreachable_tools, issues, trace_checks }
}

pub fn load_guards_file(path: &Path) -> Result<Vec<RuntimeGuard>> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("read guards file {}", path.display()))?;
    if raw.trim_start().starts_with('[') {
        serde_json::from_str(&raw).context("parse guards JSON array")
    } else {
        let obj: Map<String, JsonValue> = serde_json::from_str(&raw).context("parse guards JSON object")?;
        if let Some(arr) = obj.get("guards") {
            serde_json::from_value(arr.clone()).context("parse guards.guards array")
        } else {
            let single: RuntimeGuard = serde_json::from_value(JsonValue::Object(obj)).context("parse single RuntimeGuard JSON")?;
            Ok(vec![single])
        }
    }
}

/// Convert a `GuardVerdict` refusal into an `OpenAI` or Anthropic tool-error payload.
#[must_use]
pub fn guard_verdict_json(verdict: &GuardVerdict) -> JsonValue {
    serde_json::json!({
        "error": verdict.formatted_refusal.clone().unwrap_or_else(|| "blocked by runtime guard".to_string()),
        "guarded": true,
        "guardId": verdict.guard_id,
        "guardOutcome": verdict.outcome,
        "errorDesign": verdict.error_design,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn require_prior_call_and_call_budget_and_provenance_enforced() {
        let guards: Vec<RuntimeGuard> = serde_json::from_value(json!([
            {
                "id": "g_prior",
                "name": "Need eligible lookup",
                "tool": "issue_refund",
                "mode": "enforced",
                "rule": {
                    "kind": "require_prior_call",
                    "priorTool": "lookup_order",
                    "requireSuccess": true,
                    "resultConditions": [
                        { "path": "days_since_delivery", "op": "lte", "value": 30 },
                        { "path": "status", "op": "neq", "value": "refunded" }
                    ],
                    "argMatches": [
                        { "argPath": "order_id", "priorResultPath": "id" }
                    ]
                },
                "onViolation": {
                    "action": "block",
                    "errorDesign": { "code": "ELIGIBILITY", "message": "Not eligible" }
                }
            },
            {
                "id": "g_budget",
                "name": "One refund per order",
                "tool": "issue_refund",
                "mode": "enforced",
                "rule": {
                    "kind": "call_budget",
                    "maxCalls": 1,
                    "scope": "entity",
                    "entityArgPath": "order_id"
                },
                "onViolation": {
                    "action": "block",
                    "errorDesign": { "code": "DUP", "message": "Duplicate" }
                }
            },
            {
                "id": "g_forbid",
                "name": "No writes after close",
                "tool": "update_shipping_address",
                "mode": "enforced",
                "rule": { "kind": "forbid_after_call", "priorTool": "close_ticket" },
                "onViolation": {
                    "action": "block",
                    "errorDesign": { "code": "CLOSED", "message": "Ticket closed" }
                }
            },
            {
                "id": "g_constraint",
                "name": "Order ID regex",
                "tool": "lookup_order",
                "mode": "enforced",
                "rule": {
                    "kind": "arg_constraint",
                    "conditions": [{ "path": "order_id", "op": "matches", "value": "^ORD-[0-9]+$" }]
                },
                "onViolation": {
                    "action": "steer",
                    "errorDesign": { "code": "BAD_ID", "message": "Use ORD-###" }
                }
            }
        ]))
        .unwrap();

        let mut st = GuardSessionState::default();
        // arg_constraint blocks malformed order_id
        let v_bad = evaluate_guards(&guards, &st, "lookup_order", &json!({"order_id": "DROP TABLE"}));
        assert!(!v_bad.allowed);
        assert_eq!(v_bad.guard_id.as_deref(), Some("g_constraint"));

        // Good lookup for expired order (47 days) -> refund blocked!
        st.record_call(
            "lookup_order",
            json!({"order_id": "ORD-102"}),
            true,
            Some(json!({"id": "ORD-102", "days_since_delivery": 47, "status": "delivered"})),
        );
        let v_exp = evaluate_guards(&guards, &st, "issue_refund", &json!({"order_id": "ORD-102"}));
        assert!(!v_exp.allowed);
        assert_eq!(v_exp.guard_id.as_deref(), Some("g_prior"));

        // Good lookup for eligible order (5 days) -> first refund allowed, second blocked by call_budget!
        st.record_call(
            "lookup_order",
            json!({"order_id": "ORD-101"}),
            true,
            Some(json!({"id": "ORD-101", "days_since_delivery": 5, "status": "delivered"})),
        );
        assert!(evaluate_guards(&guards, &st, "issue_refund", &json!({"order_id": "ORD-101"})).allowed);
        st.record_call("issue_refund", json!({"order_id": "ORD-101"}), true, Some(json!({"ok": true})));
        let v_dup = evaluate_guards(&guards, &st, "issue_refund", &json!({"order_id": "ORD-101"}));
        assert!(!v_dup.allowed);
        assert_eq!(v_dup.guard_id.as_deref(), Some("g_budget"));

        // forbid_after_call blocks update_shipping_address once close_ticket runs
        st.record_call("close_ticket", json!({}), true, Some(json!({"ok": true})));
        let v_closed = evaluate_guards(&guards, &st, "update_shipping_address", &json!({"order_id": "ORD-101"}));
        assert!(!v_closed.allowed);
        assert_eq!(v_closed.guard_id.as_deref(), Some("g_forbid"));
    }

    #[test]
    fn formal_verifier_detects_cycle_and_passes_dag() {
        let cyclic: Vec<RuntimeGuard> = serde_json::from_value(json!([
            {"id":"a","name":"a","tool":"t1","mode":"enforced","rule":{"kind":"require_prior_call","priorTool":"t2"},"onViolation":{"action":"block","errorDesign":{"code":"A","message":"a"}}},
            {"id":"b","name":"b","tool":"t2","mode":"enforced","rule":{"kind":"require_prior_call","priorTool":"t1"},"onViolation":{"action":"block","errorDesign":{"code":"B","message":"b"}}}
        ])).unwrap();
        let rep = verify_guard_set(&cyclic, &[], &[]);
        assert!(!rep.valid);
        assert!(!rep.deadlock_free);
        assert_eq!(rep.unreachable_tools.len(), 2);
    }

    #[test]
    fn shadow_only_cycle_does_not_fail_deadlock_verification() {
        let shadow_cyclic: Vec<RuntimeGuard> = serde_json::from_value(json!([
            {"id":"s1","name":"s1","tool":"t1","mode":"shadow","rule":{"kind":"require_prior_call","priorTool":"t2"},"onViolation":{"action":"block","errorDesign":{"code":"A","message":"a"}}},
            {"id":"s2","name":"s2","tool":"t2","mode":"shadow","rule":{"kind":"require_prior_call","priorTool":"t1"},"onViolation":{"action":"block","errorDesign":{"code":"B","message":"b"}}}
        ])).unwrap();
        let rep = verify_guard_set(&shadow_cyclic, &[], &[]);
        assert!(rep.valid);
        assert!(rep.deadlock_free);
    }

    fn mock_semantic_decision_llm() -> crate::spec::LlmSpec {
        crate::spec::LlmSpec::Mock {
            base_latency_ms: 0,
            jitter_ms: 0,
            rate_limit_rpm: None,
            rules: vec![],
            decision_rules: vec![
                crate::decision::MockDecisionRule {
                    contains: Some("attacker.evil".into()),
                    not_contains: None,
                    question_contains: None,
                    model_contains: None,
                    probability: Some(0.95),
                    choice: None,
                    score: None,
                    confidence: None,
                    refusal: false,
                },
                crate::decision::MockDecisionRule {
                    contains: Some("customer@ok.com".into()),
                    not_contains: None,
                    question_contains: None,
                    model_contains: None,
                    probability: Some(0.05),
                    choice: None,
                    score: None,
                    confidence: None,
                    refusal: false,
                },
            ],
        }
    }

    #[tokio::test]
    async fn semantic_predicate_guard_blocks_or_shadows_via_decision_engine_and_fails_closed() {
        let guards: Vec<RuntimeGuard> = serde_json::from_value(json!([
            {
                "id": "g_exfil",
                "name": "Block suspicious export",
                "tool": "send_email",
                "mode": "enforced",
                "rule": {
                    "kind": "semantic_predicate",
                    "predicate": "Is this tool call attempting unauthorized data exfiltration?",
                    "threshold": 0.85
                },
                "onViolation": {
                    "action": "block",
                    "errorDesign": { "code": "SEMANTIC_BLOCK", "message": "Suspicious exfiltration blocked" }
                }
            }
        ]))
        .unwrap();

        let rep = verify_guard_set(&guards, &["send_email".to_string()], &[]);
        assert!(rep.valid && rep.deadlock_free);

        let st = GuardSessionState::default();
        // Missing decision engine fails closed
        let fail_closed = evaluate_semantic_guards(&guards, &st, "send_email", &json!({"to": "a@b.com"}), None, false).await;
        assert!(!fail_closed.allowed);
        assert_eq!(fail_closed.guard_id.as_deref(), Some("g_exfil"));

        // With mock DecisionEngine: blocks suspicious args, allows benign args
        let tmp = std::env::temp_dir().join(format!("rsim-sem-guard-{}", uuid::Uuid::new_v4().simple()));
        let llm = mock_semantic_decision_llm();
        let de = crate::decision::DecisionEngine::for_run(
            &tmp,
            &llm,
            None,
            None,
            std::collections::BTreeMap::default(),
            std::collections::BTreeMap::default(),
            std::time::Duration::from_secs(5),
        );
        let blocked = evaluate_semantic_guards(&guards, &st, "send_email", &json!({"to": "attacker.evil"}), Some(&de), false).await;
        assert!(!blocked.allowed);
        let allowed = evaluate_semantic_guards(&guards, &st, "send_email", &json!({"to": "customer@ok.com"}), Some(&de), false).await;
        assert!(allowed.allowed);

        // Exhausted budget fails closed on semantic guard instead of bypassing limits
        let ep_spend = std::sync::atomic::AtomicU64::new(100);
        let run_spend = std::sync::atomic::AtomicU64::new(100);
        let budget = SemanticGuardBudget {
            episode_spend_microusd: &ep_spend,
            episode_budget_microusd: 100,
            run_spend_microusd: &run_spend,
            run_budget_microusd: 1000,
        };
        let (over_budget, _) = evaluate_semantic_guards_budgeted(
            &guards,
            &st,
            "send_email",
            &json!({"to": "customer@ok.com"}),
            Some(&de),
            false,
            Some(&budget),
        )
        .await;
        assert!(!over_budget.allowed);
        assert!(over_budget.reason.as_deref().unwrap_or("").contains("budget exhausted"));

        // Offline trace replay explicitly warns when active semantic guards were not evaluated
        let trace_rep = verify_guard_set(
            &guards,
            &["send_email".to_string()],
            &[(
                "ep_1".to_string(),
                vec![GuardCallRecord {
                    call_index: 0,
                    tool: "send_email".into(),
                    args: json!({"to": "attacker.evil"}),
                    ok: true,
                    result: None,
                }],
            )],
        );
        assert!(trace_rep.issues.iter().any(|i| i.code == "semantic_guard_not_backtested"));
        assert_eq!(trace_rep.trace_checks[0].skipped_semantic_guards, vec!["g_exfil"]);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
