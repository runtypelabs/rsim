//! Causal prefix reuse for isolated-world handler-only and guard-only changes.
//!
//! Soundness boundary:
//! - Any change visible to the model at turn 0 (SQLite schema/seed, tool catalog/names/descriptions/schemas,
//!   system prompt, skills, memory, model, wire mutations, or non-native/dynamic-persona drivers) changes
//!   the prefix surface key and restarts from turn 0.
//! - When two runs share the exact turn-0 surface key and differ only in invocation-time tool handlers
//!   (`SqlTool.sql`, `ToolMode::Static.response`), runtime guards, or `error_envelope_hint`, this module
//!   finds the earliest turn `k` that invoked an affected tool:
//!   - If no affected tool was ever invoked, the entire generation is causally identical and can be regraded directly.
//!   - If `k > 0`, execution branches from `turns[k - 1]`'s SQLite world snapshot and exact conversation state.
//!   - If `k == 0` (or snapshots are incomplete), execution restarts cleanly from turn 0.

use crate::cache::{CachedGeneration, CachedPrefix};
use crate::guards::{GuardRule, RuntimeGuard};
use crate::intercept::RecordedToolCall;
use crate::pack::TurnSnapshot;
use crate::spec::{RunSpec, ScenarioSpec, VariantSpec};
use crate::trace_replay::BranchDecision;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet};

#[expect(
    clippy::large_enum_variant,
    reason = "built once per episode and moved, never stored in bulk, so boxing would only add an allocation"
)]
pub enum PrefixReuseDecision {
    RestartFromTurn0,
    ReuseFullGeneration(Box<CachedGeneration>),
    ForkAtTurn {
        from_turn: usize,
        prefix_turns: Vec<TurnSnapshot>,
        prefix_tool_calls: Vec<RecordedToolCall>,
        prior_branch: Option<BranchDecision>,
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

impl std::fmt::Debug for PrefixReuseDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RestartFromTurn0 => f.write_str("RestartFromTurn0"),
            Self::ReuseFullGeneration(..) => f.write_str("ReuseFullGeneration(..)"),
            Self::ForkAtTurn { .. } => f.write_str("ForkAtTurn { .. }"),
        }
    }
}

/// Computes the set of tool names whose runtime behavior changed between `prior` and the current
/// world/variant configuration. Returns `(changed_tools, any_tool_affected, error_envelope_changed)`.
#[expect(clippy::too_many_arguments, reason = "every argument is a distinct input; grouping them into a struct is its own refactor")]
pub fn diff_invocation_surface(
    prior_handlers: &BTreeMap<String, String>,
    current_handlers: &BTreeMap<String, String>,
    prior_guards: &[RuntimeGuard],
    current_guards: &[RuntimeGuard],
    prior_guards_decision_digest: &str,
    current_guards_decision_digest: &str,
    prior_error_hint: Option<&str>,
    current_error_hint: Option<&str>,
) -> (BTreeSet<String>, bool, bool) {
    fn tool_key(guard: &RuntimeGuard) -> &str {
        if guard.tool.trim().is_empty() { "*" } else { &guard.tool }
    }
    let mut any_tool_affected = false;
    let mut changed_tools: BTreeSet<String> =
        current_handlers.iter().filter(|(name, digest)| prior_handlers.get(*name) != Some(*digest)).map(|(name, _)| name.clone()).collect();
    changed_tools.extend(prior_handlers.keys().filter(|name| !current_handlers.contains_key(*name)).cloned());

    // Compare active guards in exact evaluation order per tool because `evaluate_guards()` keeps
    // the first enforced violation among equal-severity guards (whose refusal text reaches the model).
    let active_guards = || prior_guards.iter().chain(current_guards).filter(|g| g.is_active());
    let decision_cfg_changed = prior_guards_decision_digest != current_guards_decision_digest;

    // Also preserve relative order between wildcard ("*") and tool-specific guards: if the full
    // ordered active list for a tool (including wildcards that apply to it) changed, mark it.
    let all_guard_tools: BTreeSet<&str> = active_guards().map(tool_key).collect();
    let ordered_for_tool = |guards: &[RuntimeGuard], tool: &str| -> Vec<String> {
        guards
            .iter()
            .filter(|g| g.is_active() && (g.tool == "*" || g.tool.trim().is_empty() || g.tool == tool))
            .map(|g| serde_json::to_string(g).unwrap_or_default())
            .collect()
    };

    for tool in all_guard_tools {
        let has_semantic = active_guards().any(|g| tool_key(g) == tool && matches!(g.rule, GuardRule::SemanticPredicate { .. }));
        let prior_seq = ordered_for_tool(prior_guards, tool);
        let current_seq = ordered_for_tool(current_guards, tool);
        if prior_seq != current_seq || (decision_cfg_changed && has_semantic) {
            if tool == "*" {
                any_tool_affected = true;
            } else {
                changed_tools.insert(tool.to_string());
            }
        }
    }

    let error_envelope_changed = prior_error_hint != current_error_hint;
    (changed_tools, any_tool_affected, error_envelope_changed)
}

/// Determines whether a cached episode with the same turn-0 surface key can be safely reused in
/// full or forked mid-episode before the first affected tool invocation.
#[must_use]
pub fn plan_causal_prefix_reuse(
    spec: &RunSpec,
    variant: &VariantSpec,
    scenario: &ScenarioSpec,
    current_guards: &[RuntimeGuard],
    current_guards_decision_digest: &str,
    prior: CachedPrefix,
) -> PrefixReuseDecision {
    // Only reconstructible isolated-world native runs without un-snapshotted DynamicSimUser state.
    if !spec.target.is_native() || scenario.dynamic_persona.is_some() || spec.shared_entity_guards {
        return PrefixReuseDecision::RestartFromTurn0;
    }
    let rec = &prior.generation.record;
    if rec.error.is_some() || rec.turns.is_empty() || rec.turns.iter().any(|t| t.tool_call_count_after_turn.is_none()) {
        return PrefixReuseDecision::RestartFromTurn0;
    }

    let current_handlers = spec.world.tool_handler_digests();
    let (changed_tools, any_tool_affected, error_envelope_changed) = diff_invocation_surface(
        &prior.handler_digests,
        &current_handlers,
        &prior.guards,
        current_guards,
        &prior.guards_decision_digest,
        current_guards_decision_digest,
        prior.error_envelope_hint.as_deref(),
        variant.tool_surface.error_envelope_hint.as_deref(),
    );

    let mut prev_count = 0usize;
    let mut diverge_turn: Option<usize> = None;
    for (turn_idx, snap) in rec.turns.iter().enumerate() {
        let count_after = snap.tool_call_count_after_turn.unwrap_or(prev_count);
        if count_after < prev_count || count_after > rec.tool_calls.len() {
            return PrefixReuseDecision::RestartFromTurn0;
        }
        let turn_calls = &rec.tool_calls[prev_count..count_after];
        let affected =
            turn_calls.iter().any(|tc| any_tool_affected || changed_tools.contains(&tc.tool) || (error_envelope_changed && !tc.ok));
        if affected {
            diverge_turn = Some(turn_idx);
            break;
        }
        prev_count = count_after;
    }

    match diverge_turn {
        None => PrefixReuseDecision::ReuseFullGeneration(Box::new(prior.generation)),
        Some(0) => PrefixReuseDecision::RestartFromTurn0,
        Some(k) => {
            let snap = &rec.turns[k - 1];
            let Ok(snapshot_bytes) = hex::decode(&snap.world_snapshot_hex) else {
                return PrefixReuseDecision::RestartFromTurn0;
            };
            if snapshot_bytes.is_empty() {
                return PrefixReuseDecision::RestartFromTurn0;
            }
            let prefix_call_count = snap.tool_call_count_after_turn.unwrap_or(0);
            let initial_llm_calls =
                snap.llm_calls_after_turn.unwrap_or_else(|| rec.turns[..k].iter().map(|t| crate::count_u64(t.tool_rounds + 1)).sum());
            // An episode cap applies even without a cost assertion. Do not
            // continue a prefix whose share of the cap is unknown.
            let Some(prior_prefix_cost_usd) = snap.cost_usd_after_turn.filter(|cost| cost.is_finite() && *cost >= 0.0) else {
                return PrefixReuseDecision::RestartFromTurn0;
            };
            let prior_prefix_target_cost_usd = snap.target_cost_usd_after_turn.unwrap_or(prior_prefix_cost_usd);
            PrefixReuseDecision::ForkAtTurn {
                from_turn: k,
                prefix_turns: rec.turns[..k].to_vec(),
                prefix_tool_calls: rec.tool_calls[..prefix_call_count].to_vec(),
                prior_branch: rec.branch_decision.clone(),
                snapshot_bytes,
                initial_messages: snap.messages_after_turn.clone(),
                initial_target_state: snap.target_state.clone(),
                initial_llm_calls,
                initial_clock_offset_ms: snap.clock_offset_ms,
                prior_first_llm_request: rec.first_llm_request.clone(),
                prior_prefix_cost_usd,
                prior_prefix_target_cost_usd,
            }
        }
    }
}
