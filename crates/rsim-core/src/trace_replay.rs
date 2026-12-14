use crate::json::JsonExt;
use crate::stats::round4;
use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// Bounded fan-out shard count. Must match the hosted cache scope key.
pub const FAN_OUT_SHARD_COUNT: usize = 8;

/// How a simulation trace seed runs: faithful replay, prefix branch, or dynamic hybrid branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TraceSeedMode {
    #[default]
    Replay,
    Branch,
    HybridBranch,
}

/// How a trace-scoped replay handles a tool call whose arguments differ from the recorded call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReplayArgMismatchPolicy {
    #[default]
    ServeNext,
    Strict,
}

/// How a trace-scoped replay handles a tool call with no remaining recorded answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReplayOnMissPolicy {
    #[default]
    ToolError,
    FailEpisode,
}

/// One recorded tool call captured inside a trace seed (exact mirror of `RecordedToolCallSeed`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedToolCallSeed {
    pub call_index: usize,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Map<String, JsonValue>>,
    #[serde(default, deserialize_with = "present_json_output", skip_serializing_if = "Option::is_none")]
    pub output: Option<JsonValue>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    /// True for calls already answered in the seeded conversation prefix before the branch point.
    #[serde(default)]
    pub pre_branch: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_tool_execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
}

fn present_json_output<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<JsonValue>, D::Error> {
    JsonValue::deserialize(d).map(Some)
}

/// One recorded follow-up turn carried by a multi-turn replay or hybrid-branch trace seed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceSeedFollowUpTurn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_assistant_reply: Option<String>,
    pub next_user_message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
}

/// A run-specific equality check, not encryption. The sender keeps the original text.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyCommitment {
    pub scope: String,
    pub digest: String,
}

impl ReplyCommitment {
    pub fn matches_scope(&self, run_id: &str, seed_id: &str) -> bool {
        let scope = hex::encode(Sha256::digest(format!("rsim-reply-v1\0{run_id}\0{seed_id}")));
        self.scope == scope && self.digest.len() == 64 && self.digest.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
    }

    fn matches_reply(&self, reply: &str) -> bool {
        // ECMAScript whitespace includes BOM but not NEXT LINE. Keep legacy replay normalization unchanged.
        let text = reply
            .split(|ch: char| ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{85}'))
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let mut hash = Sha256::new();
        hash.update(self.scope.as_bytes());
        hash.update([0]);
        hash.update(text.as_bytes());
        self.digest == hex::encode(hash.finalize())
    }
}

/// Recorded production outcome stored inside a trace seed for deterministic & judge comparison.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedOutcomeSeed {
    pub final_output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_commitment: Option<ReplyCommitment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub tool_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedModelCall {
    pub protocol: String,
    #[serde(default)]
    pub request: JsonValue,
    #[serde(default)]
    pub response: JsonValue,
    #[serde(default)]
    pub truncated: bool,
}

/// Complete trace seed definition supporting `replay`, `branch`, and `hybrid_branch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceSeedSpec {
    pub id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(default)]
    pub mode: TraceSeedMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_conversation_id: Option<String>,
    /// Recorded production timestamp (ISO-8601) injected as Turn 0 `clockNow`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_turn_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_user_message: Option<String>,
    /// Seeded conversation prefix (e.g. `[{"role":"user","content":"..."}]`).
    #[serde(default)]
    pub opening_messages: Vec<JsonValue>,
    #[serde(default)]
    pub recorded_follow_up_turns: Vec<TraceSeedFollowUpTurn>,
    #[serde(default)]
    pub recorded_tool_calls: Vec<RecordedToolCallSeed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recorded_model_calls: Vec<RecordedModelCall>,
    #[serde(default)]
    pub recorded_outcome: RecordedOutcomeSeed,
    #[serde(default)]
    pub arg_mismatch_policy: ReplayArgMismatchPolicy,
    #[serde(default)]
    pub on_miss: ReplayOnMissPolicy,
    /// Declared tool argument defaults stripped during canonical equality checks.
    #[serde(default)]
    pub tool_arg_defaults: HashMap<String, Map<String, JsonValue>>,
    #[serde(default)]
    pub ignored_argument_names: Vec<String>,
}

impl TraceSeedSpec {
    #[must_use]
    pub fn opening_context(&self, fallback: &str) -> Vec<JsonValue> {
        // A branch at user turn `b > 0` keeps the prefix through that turn's user message.
        let mut users = self.opening_messages.iter().enumerate().filter(|(_, m)| m.text("role") == Some("user"));
        let prefix_len =
            self.branch_turn_index.filter(|b| *b > 0).and_then(|b| users.nth(b)).map_or(self.opening_messages.len(), |(i, _)| i + 1);
        let mut messages = self.opening_messages[..prefix_len].to_vec();
        if let Some(ref ov) = self.override_user_message {
            match messages.last_mut().filter(|last| last.text("role") == Some("user")) {
                Some(last) => last["content"] = serde_json::json!(ov),
                None => messages.push(serde_json::json!({"role": "user", "content": ov})),
            }
        } else if messages.is_empty() {
            messages.push(serde_json::json!({"role": "user", "content": fallback}));
        }
        messages
    }
}

/// Counts of recorded vs. simulated user turns played during one episode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTurnSources {
    pub recorded: usize,
    pub simulated: usize,
}

/// Where and why a hybrid replay episode handed off from recorded user turns to the simulated user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchDecision {
    pub turn_index: usize,
    pub reason: BranchReason,
    pub similarity: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchReason {
    Aligned,
    PrefixExhausted,
    NewQuestion,
    AgentDiverged,
}

/// Result of matching a single tool call against a trace seed.
#[derive(Debug, Clone)]
pub enum TraceToolReplayMatch {
    Matched { call: RecordedToolCallSeed, recorded_call_index: usize, args_matched: Option<bool> },
    Missed { exhausted: bool },
}

/// Preserves engine plumbing tools that must execute in-engine rather than hitting recorded tool replay.
#[must_use]
pub fn is_engine_plumbing_tool(tool_name: &str) -> bool {
    matches!(tool_name, "tool_search" | "read_offloaded_output" | "code_mode") || tool_name.starts_with("skill:")
}

/// Deep JSON equality ignoring object key order and null/undefined distinctions where omitted.
#[must_use]
pub fn replay_arguments_equal(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| replay_arguments_equal(x, y))
        }
        (JsonValue::Object(a), JsonValue::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|bv| replay_arguments_equal(v, bv)))
        }
        (JsonValue::Number(a), JsonValue::Number(b)) => {
            a == b || matches!((a.as_f64(), b.as_f64()), (Some(x), Some(y)) if (x - y).abs() <= f64::EPSILON)
        }
        _ => left == right,
    }
}

fn strip_defaults_and_ignored(value: &JsonValue, defaults: &Map<String, JsonValue>, ignored: &[String]) -> JsonValue {
    let Some(obj) = value.as_object() else {
        return value.clone();
    };
    let mut out = Map::new();
    for (k, v) in obj {
        if ignored.iter().any(|ig| ig == k) {
            continue;
        }
        if let Some(def) = defaults.get(k)
            && replay_arguments_equal(v, def)
        {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    JsonValue::Object(out)
}

/// Exact Rust port of the hosted `TraceToolReplayMatcher`.
/// Prefers exact canonical-argument matches, optionally falls back to earliest unserved call
/// (`serve_next`), and NEVER loops the last recorded result once calls are exhausted.
#[derive(Debug, Clone)]
pub struct TraceToolReplayMatcher {
    calls: Vec<RecordedToolCallSeed>,
    served: HashSet<usize>,
    arg_mismatch_policy: ReplayArgMismatchPolicy,
    defaults_by_tool: HashMap<String, Map<String, JsonValue>>,
    ignored_argument_names: Vec<String>,
}

impl TraceToolReplayMatcher {
    #[must_use]
    pub fn new(
        calls: Vec<RecordedToolCallSeed>,
        answered_tool_execution_ids: &HashSet<String>,
        arg_mismatch_policy: ReplayArgMismatchPolicy,
        defaults_by_tool: HashMap<String, Map<String, JsonValue>>,
        ignored_argument_names: Vec<String>,
    ) -> Self {
        let answered = |call: &RecordedToolCallSeed| {
            call.pre_branch || call.source_tool_execution_id.as_ref().is_some_and(|id| answered_tool_execution_ids.contains(id))
        };
        let served = calls.iter().enumerate().filter(|(_, call)| answered(call)).map(|(idx, _)| idx).collect();
        Self { calls, served, arg_mismatch_policy, defaults_by_tool, ignored_argument_names }
    }

    #[must_use]
    pub fn from_seed(seed: &TraceSeedSpec) -> Self {
        Self::new(
            seed.recorded_tool_calls.clone(),
            &HashSet::new(),
            seed.arg_mismatch_policy,
            seed.tool_arg_defaults.clone(),
            seed.ignored_argument_names.clone(),
        )
    }

    pub fn match_call(&mut self, tool_name: &str, args: &JsonValue) -> TraceToolReplayMatch {
        let same_tool: Vec<usize> = self.calls.iter().enumerate().filter(|(_, c)| c.tool_name == tool_name).map(|(i, _)| i).collect();

        if same_tool.is_empty() {
            return TraceToolReplayMatch::Missed { exhausted: false };
        }

        let unserved: Vec<usize> = same_tool.into_iter().filter(|i| !self.served.contains(i)).collect();

        if unserved.is_empty() {
            return TraceToolReplayMatch::Missed { exhausted: true };
        }

        let empty_defaults = Map::new();
        let defaults = self.defaults_by_tool.get(tool_name).unwrap_or(&empty_defaults);
        let norm_actual = strip_defaults_and_ignored(args, defaults, &self.ignored_argument_names);

        let args_match_for = |idx: usize| -> Option<bool> {
            let rec_input = self.calls[idx].input.as_ref()?;
            let norm_rec = strip_defaults_and_ignored(&JsonValue::Object(rec_input.clone()), defaults, &self.ignored_argument_names);
            Some(replay_arguments_equal(&norm_rec, &norm_actual))
        };

        let (idx, args_matched) = if let Some(&exact_idx) = unserved.iter().find(|&&i| args_match_for(i) == Some(true)) {
            // 1. Prefer exact canonical argument match
            (exact_idx, Some(true))
        } else if self.arg_mismatch_policy == ReplayArgMismatchPolicy::Strict {
            // 2. Under strict policy, only untyped (no stored input) recorded calls can match
            let Some(&untyped_idx) = unserved.iter().find(|&&i| args_match_for(i).is_none()) else {
                return TraceToolReplayMatch::Missed { exhausted: false };
            };
            (untyped_idx, None)
        } else {
            // 3. `serve_next` positional fallback flagging `args_matched: Some(false)`
            (unserved[0], args_match_for(unserved[0]))
        };
        self.served.insert(idx);
        let call = self.calls[idx].clone();
        TraceToolReplayMatch::Matched { recorded_call_index: call.call_index, call, args_matched }
    }
}

/// Exact Rust port of the hosted `shouldBranchToSimulatedUser`.
#[must_use]
pub fn should_branch_to_simulated_user(
    recorded_assistant_reply: Option<&str>,
    actual_assistant_reply: &str,
    recorded_next_user_turn: Option<&str>,
    min_similarity: f64,
) -> (bool, BranchReason, Option<f64>) {
    if recorded_next_user_turn.is_none_or(|next_user| next_user.trim().is_empty()) {
        return (true, BranchReason::PrefixExhausted, None);
    }

    let recorded = recorded_assistant_reply.unwrap_or("").trim();
    let actual = actual_assistant_reply.trim();
    if recorded.is_empty() {
        return (false, BranchReason::Aligned, None);
    }

    let raw_eq = recorded.eq_ignore_ascii_case(actual);
    let sim = round3(jaccard(&content_tokens(recorded), &content_tokens(actual), raw_eq));

    let neg_re = negation_regex();
    decide_branch(
        sim,
        neg_re.is_match(recorded) != neg_re.is_match(actual),
        actual.contains('?') && !recorded.contains('?'),
        min_similarity,
    )
}

pub(crate) fn decide_branch(
    sim: f64,
    negation_changed: bool,
    new_question: bool,
    min_similarity: f64,
) -> (bool, BranchReason, Option<f64>) {
    if negation_changed {
        return (true, BranchReason::AgentDiverged, Some(sim));
    }

    if new_question {
        return (true, BranchReason::NewQuestion, Some(sim));
    }

    if sim < min_similarity {
        return (true, BranchReason::AgentDiverged, Some(sim));
    }

    (false, BranchReason::Aligned, Some(sim))
}

fn negation_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:not|no|never|cannot|can't|won't|wouldn't|couldn't|shouldn't|didn't|doesn't|don't|haven't|hasn't|hadn't|unable|refused|denied|declined)\b",
        )
        .expect("valid negation regex")
    })
}

const STOP_WORDS: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "you", "your", "are", "was", "were", "have", "has", "had", "from", "but", "can", "will",
    "would", "could", "should", "please", "about", "into", "there", "their",
];

fn is_cjk(c: char) -> bool {
    matches!(
        u32::from(c),
        0x3040..=0x30FF | 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xAC00..=0xD7AF
    )
}

fn content_tokens(text: &str) -> HashSet<String> {
    let cleaned: String = text.to_lowercase().chars().map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' }).collect();
    let mut tokens = HashSet::new();
    for raw in cleaned.split_whitespace() {
        if raw.chars().any(is_cjk) {
            let chars: Vec<char> = raw.chars().collect();
            let width = if chars.len() >= 4 { 3 } else { 2 };
            if chars.len() <= width {
                tokens.insert(raw.to_string());
            } else {
                for win in chars.windows(width) {
                    tokens.insert(win.iter().collect());
                }
            }
            continue;
        }
        if raw.chars().count() >= 3 && !STOP_WORDS.contains(&raw) {
            tokens.insert(raw.to_string());
        }
    }
    tokens
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>, raw_equal: bool) -> f64 {
    if a.is_empty() && b.is_empty() {
        return if raw_equal { 1.0 } else { 0.0 };
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let intersection = a.iter().filter(|t| b.contains(*t)).count();
    let union = a.len() + b.len() - intersection;
    if union == 0 { 0.0 } else { crate::stats::count_ratio(intersection, union) }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayCoverage {
    pub episodes: usize,
    pub episodes_with_misses: usize,
    pub recorded_calls: usize,
    pub different_args: usize,
    pub missed_calls: usize,
    pub static_calls: usize,
}

impl ReplayCoverage {
    #[must_use]
    pub fn for_episode(is_seeded: bool, calls: &[crate::intercept::RecordedToolCall]) -> Option<Self> {
        use crate::intercept::ReplayAnswerSource;
        let mut c = Self::default();
        for call in calls {
            match call.replay_source {
                Some(ReplayAnswerSource::Recorded) => {
                    c.recorded_calls += 1;
                    c.different_args += usize::from(call.args_matched == Some(false));
                }
                Some(ReplayAnswerSource::Miss) => c.missed_calls += 1,
                Some(ReplayAnswerSource::Static) => c.static_calls += 1,
                None => {}
            }
        }
        if !is_seeded && c.attempts() == 0 {
            return None;
        }
        c.episodes = 1;
        c.episodes_with_misses = usize::from(c.missed_calls > 0);
        Some(c)
    }

    #[must_use]
    pub fn merge(mut self, other: Self) -> Self {
        self.episodes += other.episodes;
        self.episodes_with_misses += other.episodes_with_misses;
        self.recorded_calls += other.recorded_calls;
        self.different_args += other.different_args;
        self.missed_calls += other.missed_calls;
        self.static_calls += other.static_calls;
        self
    }

    fn attempts(self) -> usize {
        self.recorded_calls + self.missed_calls + self.static_calls
    }

    #[must_use]
    pub fn description(self) -> String {
        let total = self.attempts();
        if total == 0 {
            return "Recorded-answer coverage: no replay tool calls".into();
        }
        format!(
            "Recorded-answer coverage: {}/{} ({:.1}%); {} served for different arguments, {} static, {} missed",
            self.recorded_calls,
            total,
            crate::stats::count_percentage(self.recorded_calls, total),
            self.different_args,
            self.static_calls,
            self.missed_calls
        )
    }
}

/// Free deterministic replay comparison metrics (exact mirror of the hosted replay scoring).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayComparisonMetrics {
    pub tool_set_match: bool,
    pub tool_sequence_match: bool,
    pub args_match_rate: Option<f64>,
    pub same_text: bool,
    pub recorded_tool_count: usize,
    pub actual_tool_count: usize,
    pub matched_args_count: usize,
    pub compared_args_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedBaselineSummary {
    pub seed_count: usize,
    pub mean_cost_usd: Option<f64>,
    pub mean_latency_ms: Option<u64>,
    pub mean_tool_count: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VariantReplayMetrics {
    pub episodes: usize,
    pub tool_set_match_rate: f64,
    pub tool_sequence_match_rate: f64,
    pub exact_text_match_rate: f64,
    pub args_match_rate: Option<f64>,
}

#[must_use]
pub fn normalize_replay_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn args_match_rate(matched: usize, compared: usize) -> Option<f64> {
    (compared > 0).then(|| round4(crate::stats::count_ratio(matched, compared)))
}

pub fn compute_replay_comparison(
    recorded_outcome: &RecordedOutcomeSeed,
    actual_output: &str,
    actual_tools: &[(String, Option<bool>)],
) -> ReplayComparisonMetrics {
    let rec_tools = &recorded_outcome.tool_names;
    let rec_set: HashSet<&str> = rec_tools.iter().map(std::string::String::as_str).collect();
    let act_set: HashSet<&str> = actual_tools.iter().map(|(n, _)| n.as_str()).collect();
    let tool_set_match = rec_set.len() == act_set.len() && rec_set.iter().all(|n| act_set.contains(n));
    let tool_sequence_match = rec_tools.len() == actual_tools.len() && rec_tools.iter().zip(actual_tools.iter()).all(|(r, (a, _))| r == a);

    let compared_args = actual_tools.iter().filter(|(_, matched)| matched.is_some()).count();
    let matched_args = actual_tools.iter().filter(|(_, matched)| *matched == Some(true)).count();
    let same_text = match &recorded_outcome.reply_commitment {
        Some(commitment) => commitment.matches_reply(actual_output),
        None => normalize_replay_text(&recorded_outcome.final_output) == normalize_replay_text(actual_output),
    };

    ReplayComparisonMetrics {
        tool_set_match,
        tool_sequence_match,
        args_match_rate: args_match_rate(matched_args, compared_args),
        same_text,
        recorded_tool_count: rec_tools.len(),
        actual_tool_count: actual_tools.len(),
        matched_args_count: matched_args,
        compared_args_count: compared_args,
    }
}

/// Deterministic 32-bit FNV-1a hash matching the hosted `fnv1a32`.
#[must_use]
pub fn fnv1a32(input: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in input.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Deterministic per-seed judge sampling using FNV-1a so every variant in a sweep judges the exact same subset.
#[must_use]
pub fn should_judge_trace_seed(trace_seed_id: &str, judge_sample_rate: Option<f64>) -> bool {
    let Some(rate) = judge_sample_rate else {
        return true;
    };
    if rate >= 1.0 {
        return true;
    }
    if rate <= 0.0 {
        return false;
    }
    let bucket = fnv1a32(trace_seed_id) % 10_000;
    f64::from(bucket) < (rate * 10_000.0).round()
}

pub(crate) fn summarize_outcomes<'a>(outcomes: impl Iterator<Item = &'a RecordedOutcomeSeed>) -> RecordedBaselineSummary {
    let (mut seed_count, mut total_tools) = (0, 0);
    let (mut cost_count, mut latency_count) = (0usize, 0usize);
    let (mut total_cost, mut total_latency) = (0.0, 0.0);
    for outcome in outcomes {
        seed_count += 1;
        total_tools += outcome.tool_names.len();
        if let Some(cost) = outcome.cost_usd.filter(|v| v.is_finite()) {
            total_cost += cost;
            cost_count += 1;
        }
        if let Some(latency) = outcome.latency_ms.filter(|v| v.is_finite()) {
            total_latency += latency;
            latency_count += 1;
        }
    }
    RecordedBaselineSummary {
        seed_count,
        mean_cost_usd: (cost_count > 0).then(|| round4(crate::stats::mean_from_total(total_cost, cost_count))),
        mean_latency_ms: (latency_count > 0)
            .then(|| crate::wire::rounded_latency_ms(crate::stats::mean_from_total(total_latency, latency_count))),
        mean_tool_count: round4(crate::stats::count_ratio(total_tools, seed_count.max(1))),
    }
}

#[must_use]
pub fn summarize_variant_replay_metrics(comparisons: &[ReplayComparisonMetrics]) -> Option<VariantReplayMetrics> {
    if comparisons.is_empty() {
        return None;
    }
    let n = comparisons.len();
    let set_matches = comparisons.iter().filter(|c| c.tool_set_match).count();
    let sequence_matches = comparisons.iter().filter(|c| c.tool_sequence_match).count();
    let text_matches = comparisons.iter().filter(|c| c.same_text).count();
    let matched_args: usize = comparisons.iter().map(|c| c.matched_args_count).sum();
    let compared_args: usize = comparisons.iter().map(|c| c.compared_args_count).sum();

    Some(VariantReplayMetrics {
        episodes: n,
        tool_set_match_rate: round4(crate::stats::count_ratio(set_matches, n)),
        tool_sequence_match_rate: round4(crate::stats::count_ratio(sequence_matches, n)),
        exact_text_match_rate: round4(crate::stats::count_ratio(text_matches, n)),
        args_match_rate: args_match_rate(matched_args, compared_args),
    })
}

/// Variant-isolated prompt cache scope key with bounded `fan_out_shard_count` (exact port of the hosted cache scope key).
#[must_use]
pub fn derive_cache_scope_key(
    version_id: &str,
    variant_cache_key: &str,
    conversation_id: Option<&str>,
    fan_out_shard_seed: Option<&str>,
    fan_out_shard_count: Option<usize>,
) -> String {
    let base = hex::encode(&Sha256::digest(format!("{version_id}:{variant_cache_key}"))[..8]);

    if let Some(conv) = conversation_id
        && !conv.is_empty()
    {
        return format!("{base}:{}", hex::encode(&Sha256::digest(conv)[..4]));
    }
    if let Some(seed) = fan_out_shard_seed {
        let count = fan_out_shard_count.map_or(FAN_OUT_SHARD_COUNT, |c| c.clamp(1, FAN_OUT_SHARD_COUNT));
        let digest = Sha256::digest(seed);
        let prefix = usize::try_from(u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]))
            .expect("u32 fits in usize on supported targets");
        let shard = prefix % count;
        return format!("{base}:f{shard}");
    }
    base
}

/// Compute monotonic recorded clock for turn `turn_idx` of a trace seed:
/// Turn 0 uses `seed.recorded_at`; follow-up turns use their own `recorded_at` if present,
/// or advance monotonically by +30 seconds per turn.
#[must_use]
pub fn compute_turn_clock_now(seed: &TraceSeedSpec, turn_idx: usize) -> Option<String> {
    if turn_idx > 0
        && let Some(fu) = seed.recorded_follow_up_turns.get(turn_idx - 1)
        && let Some(ref ts) = fu.recorded_at
    {
        return Some(ts.clone());
    }
    let base_str = seed.recorded_at.as_deref()?;
    if turn_idx == 0 {
        return Some(base_str.to_string());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(base_str) {
        let advanced = dt.with_timezone(&Utc) + Duration::seconds(crate::count_u64(turn_idx).cast_signed() * 30);
        return Some(advanced.to_rfc3339());
    }
    Some(base_str.to_string())
}

fn round3(v: f64) -> f64 {
    (v * 1_000.0).round() / 1_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trace_tool_replay_matcher_canonical_args_defaults_and_exhaustion() {
        let calls = vec![
            RecordedToolCallSeed {
                call_index: 0,
                tool_name: "lookup_order".to_string(),
                input: Some(serde_json::from_value(json!({"order_id": "ORD-1", "limit": 10})).unwrap()),
                output: Some(json!({"status": "delivered"})),
                is_error: false,
                error_text: None,
                pre_branch: false,
                truncated: false,
                source_tool_execution_id: None,
                duration_ms: Some(12.0),
            },
            RecordedToolCallSeed {
                call_index: 1,
                tool_name: "lookup_order".to_string(),
                input: Some(serde_json::from_value(json!({"order_id": "ORD-2"})).unwrap()),
                output: Some(json!({"status": "refunded"})),
                is_error: false,
                error_text: None,
                pre_branch: false,
                truncated: false,
                source_tool_execution_id: None,
                duration_ms: Some(10.0),
            },
        ];

        let mut defaults = HashMap::new();
        defaults.insert("lookup_order".to_string(), serde_json::from_value(json!({"limit": 10})).unwrap());

        let mut matcher = TraceToolReplayMatcher::new(calls, &HashSet::new(), ReplayArgMismatchPolicy::ServeNext, defaults, vec![]);

        // Matches ORD-1 even when default `limit: 10` is omitted!
        match matcher.match_call("lookup_order", &json!({"order_id": "ORD-1"})) {
            TraceToolReplayMatch::Matched { args_matched, recorded_call_index, .. } => {
                assert_eq!(args_matched, Some(true));
                assert_eq!(recorded_call_index, 0);
            }
            TraceToolReplayMatch::Missed { .. } => panic!("expected canonical match"),
        }

        // Positional fallback under `serve_next` flags `args_matched: Some(false)`
        match matcher.match_call("lookup_order", &json!({"order_id": "ORD-999"})) {
            TraceToolReplayMatch::Matched { args_matched, recorded_call_index, .. } => {
                assert_eq!(args_matched, Some(false));
                assert_eq!(recorded_call_index, 1);
            }
            TraceToolReplayMatch::Missed { .. } => panic!("expected serve_next match"),
        }

        // Never loops last recorded result once exhausted!
        match matcher.match_call("lookup_order", &json!({"order_id": "ORD-2"})) {
            TraceToolReplayMatch::Missed { exhausted } => assert!(exhausted),
            TraceToolReplayMatch::Matched { .. } => panic!("expected exhausted miss"),
        }
    }

    #[test]
    fn hybrid_branch_detector_matches_pr_12189_heuristics() {
        // Aligned
        let (branch, reason, _) = should_branch_to_simulated_user(
            Some("Your order ORD-101 was delivered five days ago and qualifies for a refund."),
            "Order ORD-101 was delivered 5 days ago and is eligible for a refund.",
            Some("Great, please process it."),
            0.2,
        );
        assert!(!branch);
        assert_eq!(reason, BranchReason::Aligned);

        // Polarity flip -> agent_diverged
        let (branch, reason, _) = should_branch_to_simulated_user(
            Some("Your order qualifies for a refund."),
            "Your order does not qualify for a refund.",
            Some("Great, please process it."),
            0.2,
        );
        assert!(branch);
        assert_eq!(reason, BranchReason::AgentDiverged);

        // New clarifying question -> new_question
        let (branch, reason, _) = should_branch_to_simulated_user(
            Some("Your order ORD-101 qualifies for a refund."),
            "Your order ORD-101 qualifies for a refund. Would you like store credit instead?",
            Some("Thanks!"),
            0.2,
        );
        assert!(branch);
        assert_eq!(reason, BranchReason::NewQuestion);

        // Prefix exhausted
        let (branch, reason, _) = should_branch_to_simulated_user(Some("Hi"), "Hi", None, 0.2);
        assert!(branch);
        assert_eq!(reason, BranchReason::PrefixExhausted);
    }

    #[test]
    fn a_recorded_reply_can_be_compared_without_the_answer() {
        let expected: RecordedOutcomeSeed = serde_json::from_value(serde_json::json!({
            "finalOutput": "",
            "replyCommitment": {
                "scope": "f6175334e62edb9ae5d7e95a49b7a78e05a177e274b3eafb82e656027444a090",
                "digest": "e1a36295dd80e3d1e6acec6919943bab2e46c0afe76a9a2cc14c322d7d5e18de"
            },
            "toolNames": ["hours"]
        }))
        .unwrap();
        let commitment = expected.reply_commitment.as_ref().unwrap();
        assert!(commitment.matches_scope("run_demo", "scenario_a"));
        assert!(!commitment.matches_scope("run_demo", "other"));
        assert!(!commitment.matches_scope("other", "scenario_a"));
        let tools = [("hours".to_string(), Some(true))];
        let result = compute_replay_comparison(&expected, "\u{feff} THE library \n opens\t at 9:00. ", &tools);
        assert!(result.same_text && result.tool_sequence_match);
        for other in ["", "The library opens at noon.", "The\u{85}library opens at 9:00."] {
            assert!(!compute_replay_comparison(&expected, other, &tools).same_text);
        }
    }

    #[test]
    fn replay_scoring_and_fnv1a_sampling_are_deterministic() {
        let outcome = RecordedOutcomeSeed {
            reply_commitment: None,
            final_output: "Order ORD-101 has been refunded.".to_string(),
            stop_reason: Some("end_turn".to_string()),
            tool_names: vec!["lookup_order".to_string(), "issue_refund".to_string()],
            cost_usd: Some(0.004),
            latency_ms: Some(420.0),
        };
        let cmp = compute_replay_comparison(
            &outcome,
            "  order ord-101   has been refunded. ",
            &[("lookup_order".to_string(), Some(true)), ("issue_refund".to_string(), Some(true))],
        );
        assert!(cmp.same_text);
        assert!(cmp.tool_set_match);
        assert!(cmp.tool_sequence_match);
        assert_eq!(cmp.args_match_rate, Some(1.0));

        // Deterministic FNV-1a sampling
        let first = should_judge_trace_seed("simseed_abc123", Some(0.25));
        let second = should_judge_trace_seed("simseed_abc123", Some(0.25));
        assert_eq!(first, second);
        assert!(should_judge_trace_seed("simseed_abc123", Some(1.0)));
        assert!(!should_judge_trace_seed("simseed_abc123", Some(0.0)));
    }

    #[test]
    fn cache_scope_key_isolates_variants_and_bounds_fan_out_shards() {
        let k1 = derive_cache_scope_key("ver_1", "var_a", None, Some("ep_1"), Some(4));
        let k2 = derive_cache_scope_key("ver_1", "var_b", None, Some("ep_1"), Some(4));
        assert_ne!(k1, k2);
        assert!(k1.contains(":f"));

        let k_clamped = derive_cache_scope_key("ver_1", "var_a", None, Some("ep_1"), Some(1));
        assert!(k_clamped.ends_with(":f0"));
    }
}
