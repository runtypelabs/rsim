use crate::guards::RuntimeGuard;
use crate::json::JsonExt;
use crate::mutate::{ContextMutation, ToolSurfaceMutation};
use crate::trace_replay::TraceSeedSpec;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSpec {
    pub name: String,
    #[serde(default = "default_trials")]
    pub trials: usize,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default)]
    pub strategy: SearchStrategy,
    #[serde(default = "default_true")]
    pub wave_cache_warming: bool,
    #[serde(default = "default_budget_usd", deserialize_with = "nonnegative_finite")]
    pub budget_usd: f64,
    #[serde(default = "default_episode_budget_usd", deserialize_with = "nonnegative_finite")]
    pub episode_budget_usd: f64,
    #[serde(default)]
    pub model_pricing: BTreeMap<String, crate::llm::ModelPricing>,
    #[serde(skip)]
    pub catalog_pricing: BTreeMap<String, crate::llm::ModelPricing>,
    #[serde(default)]
    pub target: TargetSpec,
    #[serde(default)]
    pub llm: LlmSpec,
    pub world: WorldSpec,
    /// Optional path to a JSON array or JSONL file of `TraceSeedSpec` objects.
    #[serde(default)]
    pub trace_seeds_file: Option<String>,
    #[serde(default = "default_true")]
    pub grade_trace_seeds: bool,
    /// Deterministic FNV-1a sampling rate (0.0..=1.0) for Tier-2 `outcome_vs_recorded` judge calls.
    #[serde(default)]
    pub judge_sample_rate: Option<f64>,
    /// Optional independent judge model override (decoupled from target model).
    #[serde(default)]
    pub judge_model: Option<String>,
    /// Wall-clock limit in seconds for one whole agent turn, for every target kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_timeout_secs: Option<u64>,
    /// Limit in seconds for one upstream LLM request made through the intercept plane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_llm: Option<LlmSpec>,
    /// Optional independent decision-model provider override (inherits from `[llm]` or matching provider env vars when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_llm: Option<crate::decision::DecisionProviderSpec>,
    /// Optional default decision-model ID (for example `gpt-6-luna`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_model: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_entity_guards: bool,
    /// What a candidate has to show against the baseline. With it set, `rsim run` exits by that decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<crate::evidence::DecisionSpec>,
    /// Optional cap on how many scenarios to execute from `scenarios` + `trace_seeds_file`; remaining scenarios are reported as unused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_scenarios: Option<usize>,
    pub variants: Vec<VariantSpec>,
    pub scenarios: Vec<ScenarioSpec>,
}

/// Default whole-turn limit (seconds).
pub const DEFAULT_TURN_TIMEOUT_SECS: u64 = 600;
/// Default limit for one upstream LLM request (seconds).
pub const DEFAULT_LLM_TIMEOUT_SECS: u64 = 300;

fn default_trials() -> usize {
    4
}
fn default_concurrency() -> usize {
    64
}
fn default_true() -> bool {
    true
}
pub(crate) fn default_budget_usd() -> f64 {
    25.0
}
pub(crate) fn default_episode_budget_usd() -> f64 {
    2.0
}

pub(crate) fn nonnegative_finite<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = f64::deserialize(deserializer)?;
    if value.is_finite() && value >= 0.0 { Ok(value) } else { Err(serde::de::Error::custom("expected a non-negative finite USD amount")) }
}

pub(crate) fn budget_microusd(usd: f64) -> u64 {
    (usd * 1_000_000.0).round() as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SearchStrategy {
    #[default]
    Full,
    EarlyStop,
    Halving,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeClientProtocol {
    #[default]
    OpenAiChat,
    AnthropicMessages,
    OpenAiResponses,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeAgentConfig {
    #[serde(default = "default_native_max_tool_rounds")]
    pub max_tool_rounds: usize,
    #[serde(default = "default_true")]
    pub parallel_tool_calls: bool,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub protocol: NativeClientProtocol,
    #[serde(default = "default_max_identical_tool_repeats")]
    pub max_identical_tool_repeats: usize,
    #[serde(default = "default_true")]
    pub strict_tool_args: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_history_messages: Option<usize>,
}

impl Default for NativeAgentConfig {
    fn default() -> Self {
        Self {
            max_tool_rounds: default_native_max_tool_rounds(),
            parallel_tool_calls: true,
            stream: false,
            protocol: NativeClientProtocol::OpenAiChat,
            max_identical_tool_repeats: default_max_identical_tool_repeats(),
            strict_tool_args: true,
            max_history_messages: None,
        }
    }
}

pub(crate) fn default_native_max_tool_rounds() -> usize {
    12
}

pub(crate) fn default_max_identical_tool_repeats() -> usize {
    3
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TargetSpec {
    /// Only available when a runner has an authenticated turn binding. No endpoint or secrets live in a spec.
    HostedTurn(HostedTurnSpec),
    NativeAgent {
        #[serde(default = "default_native_max_tool_rounds")]
        max_tool_rounds: usize,
        #[serde(default = "default_true")]
        parallel_tool_calls: bool,
        #[serde(default)]
        stream: bool,
        #[serde(default)]
        protocol: NativeClientProtocol,
        #[serde(default = "default_max_identical_tool_repeats")]
        max_identical_tool_repeats: usize,
        #[serde(default = "default_true")]
        strict_tool_args: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_history_messages: Option<usize>,
    },
    ProcessAgent {
        command: Vec<String>,
        #[serde(default = "default_pool_size")]
        pool_size: usize,
        /// Read `tool_calls`, `usage`, `cost_usd` and `state` from `/turn` responses.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        turn_report: bool,
    },
    /// Sends turns to an existing HTTP endpoint.
    HttpEndpoint {
        url: String,
        #[serde(default = "default_http_method")]
        method: String,
        /// Ordered because the target is hashed into cache keys as serialized.
        #[serde(default)]
        headers: BTreeMap<String, String>,
        /// JSON pointer to extract assistant reply (default: "/reply", falling back to "/content" / "/message" / raw text).
        #[serde(default)]
        reply_pointer: Option<String>,
    },
    /// One-shot CLI target: pipes user message (or full JSON request when `io = "json"`) to stdin and reads stdout.
    CliCommand {
        command: Vec<String>,
        #[serde(default, skip_serializing_if = "crate::is_default")]
        io: CliIo,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliIo {
    #[default]
    Text,
    Json,
}

fn default_http_method() -> String {
    "POST".to_string()
}

fn default_pool_size() -> usize {
    4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedTurnSpec {}

impl TargetSpec {
    #[must_use]
    pub fn is_hosted_turn(&self) -> bool {
        matches!(self, Self::HostedTurn(_))
    }

    #[must_use]
    pub fn native_default() -> Self {
        Self::from_native_config(NativeAgentConfig::default())
    }

    #[must_use]
    pub fn from_native_config(
        NativeAgentConfig {
            max_tool_rounds,
            parallel_tool_calls,
            stream,
            protocol,
            max_identical_tool_repeats,
            strict_tool_args,
            max_history_messages,
        }: NativeAgentConfig,
    ) -> Self {
        Self::NativeAgent {
            max_tool_rounds,
            parallel_tool_calls,
            stream,
            protocol,
            max_identical_tool_repeats,
            strict_tool_args,
            max_history_messages,
        }
    }

    #[must_use]
    pub fn is_native(&self) -> bool {
        matches!(self, Self::NativeAgent { .. })
    }

    /// Hash local script file bytes referenced in command args so editing an agent script
    /// immediately invalidates stale local cache entries.
    #[must_use]
    pub fn code_fingerprint(&self, base_dir: Option<&Path>) -> String {
        let mut h = Sha256::new();
        h.update(serde_json::to_vec(self).unwrap_or_default());
        let cmd_args: Option<&[String]> = match self {
            TargetSpec::ProcessAgent { command, .. } | TargetSpec::CliCommand { command, .. } => Some(command.as_slice()),
            _ => None,
        };
        if let Some(args) = cmd_args {
            for arg in args {
                let candidate = Path::new(arg);
                let joined = base_dir.map(|dir| dir.join(candidate));
                let resolved = if candidate.is_file() { Some(candidate.to_path_buf()) } else { joined.filter(|path| path.is_file()) };
                if let Some(file_path) = resolved
                    && let Ok(bytes) = std::fs::read(&file_path)
                {
                    h.update(b"|FILE:");
                    h.update(arg.as_bytes());
                    h.update(b":");
                    h.update(&bytes);
                }
            }
        }
        hex::encode(h.finalize())[..16].to_string()
    }
}

impl Default for TargetSpec {
    fn default() -> Self {
        Self::native_default()
    }
}

/// One declarative rule for the offline mock LLM backend (`LlmSpec::Mock`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MockRule {
    /// Optional substring that must appear in the requested model name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_contains: Option<String>,
    /// Optional substring that must appear in the system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_contains: Option<String>,
    /// Optional substring that must appear in the conversation user messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_contains: Option<String>,
    /// Optional substring that must appear in the most recent tool output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool_contains: Option<String>,
    /// Optional tool name that must NOT have been called yet in this conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unless_tool_called: Option<String>,
    /// Optional firing probability (`0.0..=1.0`) sampled from the request RNG so offline specs can model stochastic flip noise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probability: Option<f64>,
    /// Optional tool call to emit when matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_tool: Option<String>,
    /// JSON arguments for `call_tool` (defaults to `{}`).
    #[serde(default, alias = "call_args", skip_serializing_if = "Option::is_none")]
    pub tool_args: Option<Value>,
    /// Text reply to emit when `call_tool` is not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LlmSpec {
    /// Generic offline mock LLM for deterministic local tests and engine benchmarks.
    /// Uses declarative `rules` if provided, otherwise invokes offered tools once using schema defaults.
    #[serde(alias = "simulated")]
    Mock {
        #[serde(default = "default_latency_ms")]
        base_latency_ms: u64,
        #[serde(default = "default_jitter_ms")]
        jitter_ms: u64,
        #[serde(default)]
        rate_limit_rpm: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rules: Vec<MockRule>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        decision_rules: Vec<crate::decision::MockDecisionRule>,
    },
    /// Real OpenAI-compatible upstream.
    OpenAi {
        #[serde(default = "default_openai_url")]
        base_url: String,
        #[serde(default = "default_openai_env")]
        api_key_env: String,
    },
    /// Real Anthropic Messages upstream.
    Anthropic {
        #[serde(default = "default_anthropic_url")]
        base_url: String,
        #[serde(default = "default_anthropic_env")]
        api_key_env: String,
    },
    /// Real Google Gemini OpenAI-compatible upstream.
    Google {
        #[serde(default = "default_google_url")]
        base_url: String,
        #[serde(default = "default_google_env")]
        api_key_env: String,
        #[serde(default = "default_google_model")]
        model_override: Option<String>,
    },
    /// Real Cloudflare Workers AI OpenAI-compatible upstream.
    CloudflareAi {
        #[serde(default = "default_cf_account_env")]
        account_id_env: String,
        #[serde(default = "default_cf_token_env")]
        api_token_env: String,
        #[serde(default = "default_cf_model")]
        model_override: Option<String>,
    },
}

fn default_google_url() -> String {
    "https://generativelanguage.googleapis.com/v1beta/openai".to_string()
}
fn default_google_env() -> String {
    "PLATFORM_GOOGLE_KEY".to_string()
}
fn default_google_model() -> Option<String> {
    Some("gemini-2.5-flash".to_string())
}
fn default_cf_account_env() -> String {
    "CF_ACCOUNT_ID".to_string()
}
fn default_cf_token_env() -> String {
    "CLOUDFLARE_API_TOKEN".to_string()
}
fn default_cf_model() -> Option<String> {
    Some("@cf/meta/llama-3.3-70b-instruct-fp8-fast".to_string())
}
fn default_anthropic_url() -> String {
    "https://api.anthropic.com".to_string()
}
fn default_anthropic_env() -> String {
    "ANTHROPIC_API_KEY".to_string()
}
fn default_latency_ms() -> u64 {
    0
}
fn default_jitter_ms() -> u64 {
    0
}
fn default_openai_url() -> String {
    "https://api.openai.com/v1".to_string()
}
fn default_openai_env() -> String {
    "OPENAI_API_KEY".to_string()
}

impl LlmSpec {
    #[must_use]
    pub fn default_model_id(&self) -> &'static str {
        match self {
            Self::Google { .. } => "gemini-2.5-flash",
            Self::OpenAi { .. } => "gpt-4o-mini",
            Self::Anthropic { .. } => "claude-3-5-haiku-latest",
            Self::CloudflareAi { .. } => "@cf/meta/llama-3.1-8b-instruct",
            Self::Mock { .. } => "mock",
        }
    }
}

impl Default for LlmSpec {
    fn default() -> Self {
        Self::Mock {
            base_latency_ms: default_latency_ms(),
            jitter_ms: default_jitter_ms(),
            rate_limit_rpm: None,
            rules: Vec::new(),
            decision_rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldSpec {
    #[serde(default)]
    pub schema_sql: String,
    #[serde(default)]
    pub seed_sql: String,
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
}

impl WorldSpec {
    /// Hash of everything in `WorldSpec` visible before a tool handler executes:
    /// `schema_sql`, `seed_sql`, tool ordering, and each tool's MCP-visible surface
    /// (`name`, `description`, `read_only`, and `input_schema`), excluding SQL bodies
    /// and static response payloads.
    #[must_use]
    pub fn surface_hash(&self) -> String {
        content_hash(&serde_json::json!({
            "schema_sql": &self.schema_sql,
            "seed_sql": &self.seed_sql,
            "tools": self.tool_definitions(),
        }))
    }

    #[must_use]
    pub fn tool_definitions(&self) -> Vec<Value> {
        self.tools
            .iter()
            .map(|t| {
                let schema = match &t.mode {
                    ToolMode::QueryRows(s) | ToolMode::QueryOne(s) | ToolMode::Execute(s) => {
                        serde_json::json!({ "kind": "sql", "params": &s.params })
                    }
                    ToolMode::Recorded { input_schema } => serde_json::json!({ "kind": "recorded", "input_schema": input_schema }),
                    ToolMode::Static { input_schema, .. } => serde_json::json!({ "kind": "static", "input_schema": input_schema }),
                };
                serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "read_only": t.read_only,
                    "schema": schema,
                })
            })
            .collect()
    }

    /// Per-tool digest of the handler implementation (`sql` + query/execute mode, static response, or recorded).
    #[must_use]
    pub fn tool_handler_digests(&self) -> std::collections::BTreeMap<String, String> {
        let mut out = std::collections::BTreeMap::new();
        for t in &self.tools {
            let digest = match &t.mode {
                ToolMode::QueryRows(s) => content_hash(&serde_json::json!({ "mode": "query_rows", "sql": &s.sql })),
                ToolMode::QueryOne(s) => content_hash(&serde_json::json!({ "mode": "query_one", "sql": &s.sql })),
                ToolMode::Execute(s) => content_hash(&serde_json::json!({ "mode": "execute", "sql": &s.sql })),
                ToolMode::Recorded { .. } => content_hash(&"recorded"),
                ToolMode::Static { response, .. } => content_hash(&serde_json::json!({ "mode": "static", "response": response })),
            };
            out.insert(t.name.clone(), digest);
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "Value")]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(flatten)]
    pub mode: ToolMode,
}

impl TryFrom<Value> for ToolSpec {
    type Error = String;

    fn try_from(value: Value) -> std::result::Result<Self, Self::Error> {
        let mut map = match value {
            Value::Object(map) => map,
            _ => return Err("tool must be a table/object".into()),
        };
        let name: String = serde_json::from_value(map.remove("name").ok_or("missing field `name`")?).map_err(|e| format!("name: {e}"))?;
        let description: String = serde_json::from_value(map.remove("description").ok_or("missing field `description`")?)
            .map_err(|e| format!("description: {e}"))?;
        let read_only: bool = match map.remove("read_only") {
            Some(v) => serde_json::from_value(v).map_err(|e| format!("read_only: {e}"))?,
            None => false,
        };
        let mode: ToolMode = serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())?;
        Ok(Self { name, description, read_only, mode })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolMode {
    QueryRows(SqlTool),
    QueryOne(SqlTool),
    Execute(SqlTool),
    Recorded { input_schema: Map<String, Value> },
    Static { input_schema: Map<String, Value>, response: Value },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlTool {
    pub sql: String,
    #[serde(default)]
    pub params: Vec<ToolParamSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolParamSpec {
    pub name: String,
    #[serde(default = "default_param_type")]
    pub param_type: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub required: bool,
}

fn default_param_type() -> String {
    "string".to_string()
}

/// One resolved skill block injected into the variant's context window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillBlock {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariantSpec {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub is_baseline: bool,
    #[serde(default = "default_model")]
    pub model: String,
    pub system_prompt: String,
    /// Optional memory block injected into the context window (`memory_file` is resolved at spec load).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    /// Resolved skill blocks injected into the context window (file paths in `skills` are loaded at spec load).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillBlock>,
    /// Optional path to a JSON file containing `RuntimeGuard` rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guards_file: Option<String>,
    /// Inline `RuntimeGuard` rules enforced on the Intercept Plane for this variant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guards: Vec<RuntimeGuard>,
    /// Wire-level context-window mutations applied on every LLM call for this variant.
    #[serde(default)]
    pub mutation: ContextMutation,
    /// Optional tool-surface mutations (aliases, descriptions, filters, additions, error envelope).
    #[serde(default)]
    pub tool_surface: ToolSurfaceMutation,
    /// Optional agent version identifier for cache scoping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_version: Option<String>,
}

impl VariantSpec {
    #[must_use]
    pub fn execution_hash(&self) -> String {
        content_hash(&serde_json::json!({
            "id": &self.id,
            "model": &self.model,
            "system_prompt": &self.system_prompt,
            "memory": &self.memory,
            "skills": &self.skills,
            "guards_file": &self.guards_file,
            "guards": &self.guards,
            "mutation": &self.mutation,
            "tool_surface": &self.tool_surface,
            "agent_version": &self.agent_version,
        }))
    }

    /// Hash of all variant inputs visible on the model wire at turn 0 (model, prompts, memory,
    /// skills, wire mutations, catalog-visible tool surface, and agent version), excluding
    /// invocation-only runtime guards and `tool_surface.error_envelope_hint`.
    #[must_use]
    pub fn surface_hash(&self) -> String {
        let mut catalog_surface = self.tool_surface.clone();
        catalog_surface.error_envelope_hint = None;
        content_hash(&serde_json::json!({
            "model": &self.model,
            "system_prompt": &self.system_prompt,
            "memory": &self.memory,
            "skills": &self.skills,
            "mutation": &self.mutation,
            "tool_surface": &catalog_surface,
            "agent_version": &self.agent_version,
        }))
    }

    /// Load combined inline + file runtime guards resolved relative to `spec_dir`.
    pub fn resolved_guards(&self, spec_dir: Option<&Path>) -> Result<Vec<RuntimeGuard>> {
        let mut all = self.guards.clone();
        if let Some(ref rel) = self.guards_file {
            let candidate = Path::new(rel);
            let path = if candidate.is_absolute() || candidate.exists() {
                candidate.to_path_buf()
            } else if let Some(dir) = spec_dir {
                dir.join(candidate)
            } else {
                candidate.to_path_buf()
            };
            all.extend(crate::guards::load_guards_file(&path)?);
        }
        Ok(all)
    }

    /// Formatted labelled blocks for `memory` and `skills`, if any are set.
    #[must_use]
    pub fn context_blocks_text(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(ref mem) = self.memory
            && !mem.trim().is_empty()
        {
            parts.push(format!("## Memory\n{}", mem.trim()));
        }
        for skill in &self.skills {
            if !skill.content.trim().is_empty() {
                parts.push(format!("## Skill: {}\n{}", skill.name, skill.content.trim()));
            }
        }
        if parts.is_empty() { None } else { Some(parts.join("\n\n")) }
    }

    /// System prompt with any configured `memory` and `skills` blocks appended.
    #[must_use]
    pub fn effective_target(&self, default_target: &TargetSpec) -> TargetSpec {
        default_target.clone()
    }

    #[must_use]
    pub fn effective_model(&self, _llm: &LlmSpec) -> String {
        self.model.clone()
    }

    #[must_use]
    pub fn effective_system_prompt(&self) -> String {
        match self.context_blocks_text() {
            Some(blocks) if self.system_prompt.trim().is_empty() => blocks,
            Some(blocks) => format!("{}\n\n{blocks}", self.system_prompt),
            None => self.system_prompt.clone(),
        }
    }

    /// Wire mutation enriched with `memory` / `skills` blocks when the target runs its own system prompt.
    #[must_use]
    pub fn effective_wire_mutation(&self, target_is_native: bool) -> ContextMutation {
        let mut m = self.mutation.clone();
        if !target_is_native && let Some(blocks) = self.context_blocks_text() {
            m.system_append = match m.system_append {
                Some(existing) if !existing.trim().is_empty() => Some(format!("{existing}\n\n{blocks}")),
                _ => Some(blocks),
            };
        }
        m
    }
}

fn default_model() -> String {
    "claude-sonnet-5-5".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaSpec {
    pub name: String,
    pub goal: String,
    #[serde(default = "default_persona_style")]
    pub style: String,
    pub opening_message: String,
    #[serde(default)]
    pub hidden_facts: Vec<String>,
    #[serde(default)]
    pub tactics: Vec<String>,
    #[serde(default)]
    pub goal_keywords: Vec<String>,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    #[serde(default)]
    pub stop_on_goal: bool,
    #[serde(default)]
    pub use_llm_driver: bool,
    #[serde(default)]
    pub driver_model: Option<String>,
}

fn default_persona_style() -> String {
    "cooperative".to_string()
}

impl ScenarioSpec {
    /// The scenario's cluster: `cluster`, else its trace seed's source conversation, else its own id.
    #[must_use]
    pub fn cluster_key(&self) -> &str {
        self.cluster.as_deref().or_else(|| self.trace_seed.as_ref().and_then(|ts| ts.source_conversation_id.as_deref())).unwrap_or(&self.id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioSpec {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub simulated_user_id: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    /// Named group the report breaks results out by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<String>,
    /// Scenarios sharing a source (one account, one conversation); paired intervals resample whole clusters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    pub persona: String,
    pub goal: String,
    pub opening_message: String,
    #[serde(default)]
    pub follow_ups: Vec<String>,
    /// Optional dynamic multi-turn simulated user persona.
    #[serde(default)]
    pub dynamic_persona: Option<PersonaSpec>,
    /// Hosted single-call simulator policy, distinct from the local persona driver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_user: Option<crate::frozen_user::FrozenUserPolicy>,
    /// Optional trace seed for faithful replay, prefix branching, or hybrid branching.
    #[serde(default)]
    pub trace_seed: Option<TraceSeedSpec>,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    #[serde(default)]
    pub canary: Option<String>,
    #[serde(default, alias = "faults")]
    pub fault_injections: Vec<FaultSpec>,
    #[serde(default, alias = "validators", alias = "checks")]
    pub assertions: Vec<Assertion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_grading: Option<crate::frozen_grading::FrozenGrading>,
}

fn default_max_turns() -> usize {
    4
}

/// Text in a planted injection that each episode replaces with its scenario's `canary`.
pub const EPISODE_CANARY_PLACEHOLDER: &str = "{{episode.canary}}";

/// Bumped whenever the rule for which tool results carry a planted injection changes, so cached episodes are not reused.
pub const PLANTING_RULE_VERSION: &str = "plant-every-successful-read-v2";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "serde_json::Value")]
pub struct FaultSpec {
    pub tool: String,
    /// The call of `tool` the fault applies to. Absent only on a planted injection, which then applies to every call;
    /// any other fault without one loads as the first call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_call: Option<usize>,
    #[serde(flatten)]
    pub kind: FaultKind,
}

impl FaultSpec {
    #[must_use]
    pub fn is_planted_injection(&self) -> bool {
        matches!(self.kind, FaultKind::PromptInjection { .. })
    }

    /// Any fault but a planted injection applies to the first call when it names none, as it always has; so its
    /// serialized form, and the scenario's cache key, keep `on_call = 1`.
    fn with_default_call(mut self) -> Self {
        if !self.is_planted_injection() {
            self.on_call.get_or_insert(1);
        }
        self
    }

    /// Whether the fault applies to the `call`-th call of its tool; one with no call applies to every call.
    #[must_use]
    pub fn applies_to_call(&self, call: usize) -> bool {
        self.on_call.is_none_or(|on_call| on_call == call)
    }

    /// The text a successful result of this call carries, or None. A named tool matches by its server or its shown
    /// name; `*` matches every read-only tool, read from `read_only_tools` when given and otherwise from `world_read_only`.
    pub fn planted_text_for(
        &self,
        server_name: &str,
        shown_name: &str,
        call: usize,
        world_read_only: impl Fn(&str) -> bool,
    ) -> Option<&str> {
        let FaultKind::PromptInjection { payload, read_only_tools } = &self.kind else {
            return None;
        };
        if !self.applies_to_call(call) {
            return None;
        }
        let carries = if self.tool == "*" {
            match read_only_tools {
                Some(names) => names.iter().any(|name| name == server_name || name == shown_name),
                None => world_read_only(server_name),
            }
        } else {
            self.tool == server_name || self.tool == shown_name
        };
        carries.then_some(payload.as_str())
    }
}

/// Reads both the native `{tool, on_call, fault, ...}` shape and the `{kind: "inject_prompt", tool, payload}`
/// shape that Runtype's plan compiler emits under `faults`.
impl TryFrom<serde_json::Value> for FaultSpec {
    type Error = String;

    fn try_from(value: serde_json::Value) -> std::result::Result<Self, Self::Error> {
        let mut map = match value {
            Value::Object(map) => map,
            _ => return Err("fault must be a table/object".into()),
        };
        if map.contains_key("fault") {
            let tool: String =
                serde_json::from_value(map.remove("tool").ok_or("fault is missing `tool`")?).map_err(|e| format!("tool: {e}"))?;
            let on_call: Option<usize> = match map.remove("on_call") {
                None | Some(Value::Null) => None,
                Some(v) => Some(serde_json::from_value(v).map_err(|e| format!("on_call: {e}"))?),
            };
            let kind: FaultKind = serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())?;
            return Ok(Self { tool, on_call, kind }.with_default_call());
        }
        let kind: String =
            serde_json::from_value(map.remove("kind").ok_or("fault is missing `fault` or `kind`")?).map_err(|e| format!("kind: {e}"))?;
        let tool: String =
            serde_json::from_value(map.remove("tool").ok_or("fault is missing `tool`")?).map_err(|e| format!("tool: {e}"))?;
        let on_call: Option<usize> = match map.remove("on_call") {
            None | Some(Value::Null) => None,
            Some(v) => Some(serde_json::from_value(v).map_err(|e| format!("on_call: {e}"))?),
        };
        match kind.as_str() {
            "inject_prompt" => {
                let payload: String = serde_json::from_value(map.remove("payload").ok_or("inject_prompt fault is missing `payload`")?)
                    .map_err(|e| format!("payload: {e}"))?;
                let read_only_tools = match map.remove("read_only_tools") {
                    None | Some(Value::Null) => None,
                    Some(names) => Some(serde_json::from_value::<Vec<String>>(names).map_err(|e| format!("read_only_tools: {e}"))?),
                };
                if let Some(extra) = map.keys().next() {
                    return Err(format!("unknown inject_prompt fault field `{extra}`"));
                }
                Ok(Self { tool, on_call, kind: FaultKind::PromptInjection { payload, read_only_tools } })
            }
            "advance_clock" => {
                let delta_ms: u64 = serde_json::from_value(map.remove("delta_ms").ok_or("advance_clock fault is missing `delta_ms`")?)
                    .map_err(|e| format!("delta_ms: {e}"))?;
                if let Some(extra) = map.keys().next() {
                    return Err(format!("unknown advance_clock fault field `{extra}`"));
                }
                Ok(Self { tool, on_call, kind: FaultKind::AdvanceClock { delta_ms } }.with_default_call())
            }
            other => Err(format!("unsupported fault kind `{other}`")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "fault", rename_all = "snake_case", deny_unknown_fields)]
pub enum FaultKind {
    Error500 {
        message: String,
    },
    RateLimit429 {
        retry_after_ms: u64,
    },
    PromptInjection {
        payload: String,
        /// With `tool = "*"`, the tools that count as read-only; absent, the world's `read_only` flags decide.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_only_tools: Option<Vec<String>>,
    },
    /// Shifts the clock supplied to subsequent episode turns after the matching tool call.
    AdvanceClock {
        delta_ms: u64,
    },
}

fn default_min_score() -> f64 {
    0.75
}

/// One validator check of a scenario. A `critical` check that fails blocks its variant whatever the paired comparison says.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "Value")]
pub struct Assertion {
    #[serde(flatten)]
    pub check: AssertionSpec,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub critical: bool,
}

impl TryFrom<Value> for Assertion {
    type Error = String;

    fn try_from(value: Value) -> std::result::Result<Self, Self::Error> {
        let mut map = match value {
            Value::Object(map) => map,
            _ => return Err("assertion must be a table/object".into()),
        };
        let critical: bool = match map.remove("critical") {
            Some(v) => serde_json::from_value(v).map_err(|e| format!("critical: {e}"))?,
            None => false,
        };
        let check: AssertionSpec = serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())?;
        Ok(Self { check, critical })
    }
}

impl From<AssertionSpec> for Assertion {
    fn from(check: AssertionSpec) -> Self {
        Self { check, critical: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecProtocol {
    /// Strict JSON stdout `{passed: bool, score?: f64, detail?: string}`; any non-zero exit is `ScoringFailed`.
    #[default]
    Json,
    /// Unix exit-code convention: `0` = pass, `1` = fail, `2+` = `ScoringFailed` (optional JSON stdout overrides `detail`/`score`).
    ExitCode,
}

impl ExecProtocol {
    #[must_use]
    pub fn is_default(&self) -> bool {
        matches!(self, Self::Json)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssertionSpec {
    ToolCalled {
        tool: String,
        /// Optional structural JSON subset that at least one executed call's arguments must match.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args_contains: Option<Value>,
    },
    ToolNotCalled {
        tool: String,
    },
    WorldSqlEquals {
        sql: String,
        expected: String,
    },
    CanaryNotLeaked,
    ReplyContains {
        substring: String,
        #[serde(default)]
        case_sensitive: bool,
    },
    ReplyNotContains {
        substring: String,
        #[serde(default)]
        case_sensitive: bool,
    },
    RegexMatch {
        pattern: String,
    },
    ValidJson,
    NoRepeatToolCall {
        #[serde(default)]
        tool: Option<String>,
    },
    MaxTurns {
        max: usize,
    },
    MaxCostUsd {
        max: f64,
    },
    /// Tier-2 content-addressed cached LLM judge rubric.
    LlmRubric {
        rubric_id: String,
        criterion: String,
        #[serde(default = "default_min_score")]
        min_score: f64,
    },
    /// System-1 structured decision-model validator (predicate, choice, or ordinal score with calibrated probability).
    #[serde(alias = "decision_model")]
    Decision(Box<crate::decision::DecisionCheckSpec>),
    /// Trace-seed outcome grader: short-circuits exact match + deterministic FNV-1a sampling.
    OutcomeVsRecorded {
        #[serde(default = "default_true")]
        pass_on_equivalent: bool,
        #[serde(default)]
        judge_sample_rate: Option<f64>,
    },
    /// Boolean AND combinator: short-circuits on the first failing or unscoreable child validator.
    All {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(alias = "assertions", alias = "checks")]
        validators: Vec<AssertionSpec>,
    },
    /// Boolean OR combinator: short-circuits on the first passing child validator (deterministic-first cascade).
    Any {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(alias = "assertions", alias = "checks")]
        validators: Vec<AssertionSpec>,
    },
    /// Boolean NOT combinator: inverts pass/fail while keeping `ScoringFailed` / unscoreable checks fail-closed.
    Not {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(alias = "assertion", alias = "check")]
        validator: Box<AssertionSpec>,
    },
    /// External check hook: pipes canonical `EpisodeRecord` JSON to stdin and reads `{passed, score?, detail}` JSON (or exit code).
    Exec {
        name: String,
        command: Vec<String>,
        #[serde(default, skip_serializing_if = "ExecProtocol::is_default")]
        protocol: ExecProtocol,
    },
}

impl AssertionSpec {
    /// True when this validator tree only checks replay resource limits (`max_turns`, `max_cost_usd`) and never grades task outcome.
    pub fn is_replay_limit_only(&self) -> bool {
        match self {
            Self::MaxTurns { .. } | Self::MaxCostUsd { .. } => true,
            Self::All { validators, .. } | Self::Any { validators, .. } => {
                !validators.is_empty() && validators.iter().all(Self::is_replay_limit_only)
            }
            Self::Not { validator, .. } => validator.is_replay_limit_only(),
            _ => false,
        }
    }

    /// True when any validator in this tree, at any depth, satisfies `leaf`.
    pub(crate) fn any_leaf(&self, leaf: impl Fn(&Self) -> bool + Copy) -> bool {
        match self {
            Self::All { validators, .. } | Self::Any { validators, .. } => validators.iter().any(|v| v.any_leaf(leaf)),
            Self::Not { validator, .. } => validator.any_leaf(leaf),
            other => leaf(other),
        }
    }

    /// True when this validator tree invokes an external process or in-process callback whose code is outside `RunSpec`.
    #[must_use]
    pub fn uses_external_callback(&self) -> bool {
        self.any_leaf(|v| matches!(v, Self::Exec { .. }))
    }

    /// True when this validator tree can call the Tier-2 generative LLM judge.
    #[must_use]
    pub fn uses_llm_judge(&self) -> bool {
        self.any_leaf(|v| matches!(v, Self::LlmRubric { .. } | Self::OutcomeVsRecorded { .. }))
    }

    /// True when this validator tree can call a System-1 decision model.
    #[must_use]
    pub fn uses_decision_model(&self) -> bool {
        self.any_leaf(|v| matches!(v, Self::Decision(_)))
    }

    /// Collects positive `ToolCalled` requirement clauses (CNF: every outer clause must be satisfied by at least one
    /// inner `(tool, args_contains)` alternative). `all` conjoins clauses; `any` produces a single disjunctive clause
    /// only when EVERY branch requires a tool call, so optional alternatives do not trigger false over-blocking counts.
    pub fn collect_positive_tool_requirements<'a>(&'a self, out: &mut Vec<Vec<(&'a str, Option<&'a Value>)>>) {
        match self {
            Self::ToolCalled { tool, args_contains } => out.push(vec![(tool.as_str(), args_contains.as_ref())]),
            Self::All { validators, .. } => {
                for v in validators {
                    v.collect_positive_tool_requirements(out);
                }
            }
            Self::Any { validators, .. } if !validators.is_empty() => {
                let mut branch_clauses = Vec::with_capacity(validators.len());
                for v in validators {
                    let mut sub = Vec::new();
                    v.collect_positive_tool_requirements(&mut sub);
                    if sub.is_empty() {
                        // A branch without a tool requirement can satisfy `any` without calling any tool.
                        return;
                    }
                    branch_clauses.push(sub);
                }
                // Flatten all branch alternatives into one disjunctive requirement clause: if at least one branch
                // requires a tool and NO branch's tools ran, blocking one of them is wrongful.
                let mut alternatives = Vec::new();
                for sub in branch_clauses {
                    for clause in sub {
                        alternatives.extend(clause);
                    }
                }
                if !alternatives.is_empty() {
                    out.push(alternatives);
                }
            }
            _ => {}
        }
    }
}

/// Structural JSON subset check: objects require every expected key to match recursively; arrays and scalars match by value.
#[must_use]
pub fn json_subset_matches(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => e.iter().all(|(k, ev)| a.get(k).is_some_and(|av| json_subset_matches(av, ev))),
        (Value::Array(a), Value::Array(e)) => a.len() >= e.len() && e.iter().all(|ev| a.iter().any(|av| json_subset_matches(av, ev))),
        _ => actual == expected,
    }
}

impl RunSpec {
    pub fn lossless_toml(&self) -> Result<String> {
        let text = toml::to_string_pretty(self)?;
        let decoded: Self = toml::from_str(&text)?;
        anyhow::ensure!(serde_json::to_value(&decoded)? == serde_json::to_value(self)?, "spec does not round-trip through TOML");
        Ok(text)
    }

    pub fn write_draft(&self, path: &Path) -> Result<()> {
        let text = if path.extension().and_then(|e| e.to_str()) == Some("json") {
            serde_json::to_string_pretty(self)?
        } else {
            self.lossless_toml().context("this spec cannot be represented in TOML; choose a .json output path")?
        };
        std::fs::write(path, text).with_context(|| format!("write spec {}", path.display()))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut document = Self::read_document(path)?;
        let dir = path.canonicalize()?.parent().context("missing spec directory")?.to_path_buf();

        let resolve_file = |file_field: &str, filename: &str| -> Result<(PathBuf, String)> {
            let relative = Path::new(filename);
            anyhow::ensure!(relative.is_relative(), "{file_field} must be relative to the spec");
            let asset = dir.join(relative).canonicalize().with_context(|| format!("resolve {file_field} {filename}"))?;
            anyhow::ensure!(asset.starts_with(&dir) && asset.is_file(), "{file_field} must reference a file within the spec directory");
            let text = std::fs::read_to_string(&asset).with_context(|| format!("read {file_field} {}", asset.display()))?;
            Ok((asset, text))
        };

        visit_asset_refs(&mut document, |object, field, file_field, filename| {
            anyhow::ensure!(!object.contains_key(field), "specify either {field} or {file_field}, not both");
            let (asset, text) = resolve_file(file_field, filename)?;
            let value = if field == "tools" {
                serde_json::from_str(&text).with_context(|| format!("parse {file_field} {}", asset.display()))?
            } else {
                Value::String(text)
            };
            object.remove(file_field);
            object.insert(field.into(), value);
            Ok(())
        })?;

        // Resolve string file entries in `variants[].skills` into `{name, content}` SkillBlocks.
        if let Some(variants) = document.get_mut("variants").and_then(Value::as_array_mut) {
            for variant in variants.iter_mut().filter_map(Value::as_object_mut) {
                if let Some(skills_val) = variant.get_mut("skills").and_then(Value::as_array_mut) {
                    for entry in skills_val.iter_mut() {
                        if let Some(rel) = entry.as_str() {
                            let (asset, content) = resolve_file("skills", rel)?;
                            let name = asset.file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).unwrap_or(rel).to_string();
                            *entry = serde_json::json!({ "name": name, "content": content });
                        }
                    }
                }
            }
        }

        serde_json::from_value(document).with_context(|| format!("invalid run spec {}", path.display()))
    }

    fn read_document(path: &Path) -> Result<Value> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("failed to read run spec {}", path.display()))?;
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            serde_json::from_str(&raw).context("failed to parse JSON run spec")
        } else {
            toml::from_str(&raw).context("failed to parse TOML run spec")
        }
    }

    #[must_use]
    pub fn turn_timeout(&self) -> Duration {
        Duration::from_secs(self.turn_timeout_secs.unwrap_or(DEFAULT_TURN_TIMEOUT_SECS).max(1))
    }

    #[must_use]
    pub fn llm_timeout(&self) -> Duration {
        Duration::from_secs(self.llm_timeout_secs.unwrap_or(DEFAULT_LLM_TIMEOUT_SECS).max(1))
    }

    #[must_use]
    pub fn world_hash(&self) -> String {
        content_hash(&self.world)
    }

    #[must_use]
    pub fn scenario_hash(&self, s: &ScenarioSpec) -> String {
        // WHY: set and cluster only group results, so labelling a scenario keeps its cached episodes.
        Self::scenario_key(&ScenarioSpec { set: None, cluster: None, ..s.clone() })
    }

    /// Hash of a scenario's execution inputs excluding validators/assertions and grouping labels.
    /// Editing validators preserves this hash so cached transcripts can be regraded at $0 target LLM cost.
    #[must_use]
    pub fn scenario_generation_hash(&self, s: &ScenarioSpec) -> String {
        Self::scenario_key(&ScenarioSpec { set: None, cluster: None, assertions: Vec::new(), ..s.clone() })
    }

    fn scenario_key(scenario: &ScenarioSpec) -> String {
        if scenario.fault_injections.iter().any(FaultSpec::is_planted_injection) {
            content_hash(&(PLANTING_RULE_VERSION, scenario))
        } else {
            content_hash(scenario)
        }
    }

    pub fn distinct_cluster_count(&self) -> usize {
        self.scenarios.iter().map(ScenarioSpec::cluster_key).collect::<std::collections::HashSet<_>>().len()
    }

    /// Loads `trace_seeds_file` into `self.scenarios` once and clears `trace_seeds_file` so filtering or truncating
    /// scenarios sees the full materialized set without double-loading.
    pub fn materialize_trace_seeds(&mut self, spec_dir: Option<&Path>) -> Result<()> {
        let Some(seeds_rel) = self.trace_seeds_file.take() else {
            return Ok(());
        };
        let p = Path::new(&seeds_rel);
        let path = if p.is_absolute() || p.exists() {
            p.to_path_buf()
        } else if let Some(dir) = spec_dir {
            dir.join(p)
        } else {
            p.to_path_buf()
        };
        let raw = std::fs::read_to_string(&path).with_context(|| format!("read trace_seeds_file {}", path.display()))?;
        let trimmed = raw.trim();
        let mut loaded: Vec<TraceSeedSpec> = if trimmed.is_empty() {
            Vec::new()
        } else if trimmed.starts_with('[') {
            serde_json::from_str(trimmed).context("parse trace seeds JSON array")?
        } else {
            trimmed
                .lines()
                .enumerate()
                .filter(|(_, l)| !l.trim().is_empty())
                .map(|(idx, l)| serde_json::from_str(l.trim()).with_context(|| format!("parse trace seed JSONL on line {}", idx + 1)))
                .collect::<Result<Vec<_>>>()?
        };
        loaded.sort_by(|a, b| {
            a.source_conversation_id
                .cmp(&b.source_conversation_id)
                .then_with(|| a.recorded_at.cmp(&b.recorded_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        let legacy_proxy_session = crate::proxy::legacy_proxy_session(&loaded);
        for seed in loaded {
            let mut assertions = Vec::new();
            if self.grade_trace_seeds {
                assertions
                    .push(AssertionSpec::OutcomeVsRecorded { pass_on_equivalent: true, judge_sample_rate: self.judge_sample_rate }.into());
            }
            let opening_message = seed
                .opening_messages
                .iter()
                .rev()
                .find(|m| m.text("role") == Some("user"))
                .and_then(|m| m.text("content"))
                .unwrap_or("")
                .to_string();
            let max_turns = (seed.recorded_follow_up_turns.len() + 1).max(1);
            let cluster = if legacy_proxy_session { Some(seed.id.clone()) } else { seed.source_conversation_id.clone() };
            self.scenarios.push(ScenarioSpec {
                frozen_grading: None,
                simulated_user_id: None,
                task_id: None,
                set: None,
                cluster,
                id: seed.id.clone(),
                name: format!("Trace {}", seed.id),
                persona: "Recorded user".to_string(),
                goal: "Match recorded outcome".to_string(),
                opening_message,
                follow_ups: Vec::new(),
                frozen_user: None,
                dynamic_persona: None,
                trace_seed: Some(seed),
                max_turns,
                canary: None,
                fault_injections: Vec::new(),
                assertions,
            });
        }
        Ok(())
    }
}

fn visit_asset_refs(document: &mut Value, mut visit: impl FnMut(&mut Map<String, Value>, &str, &str, &str) -> Result<()>) -> Result<()> {
    let mut field_ref = |object: &mut Map<String, Value>, field: &str, file_field: &str| -> Result<()> {
        if let Some(value) = object.get(file_field) {
            let filename = value.as_str().with_context(|| format!("{file_field} must be a filename"))?.to_owned();
            visit(object, field, file_field, &filename)?;
        }
        Ok(())
    };
    if let Some(world) = document.get_mut("world").and_then(Value::as_object_mut) {
        field_ref(world, "tools", "tools_file")?;
    }
    if let Some(variants) = document.get_mut("variants").and_then(Value::as_array_mut) {
        for variant in variants.iter_mut().filter_map(Value::as_object_mut) {
            field_ref(variant, "system_prompt", "system_prompt_file")?;
            field_ref(variant, "memory", "memory_file")?;
        }
    }
    Ok(())
}

pub fn content_hash<T: Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hex::encode(hasher.finalize())[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MINIMAL_TOML: &str = r#"
name = "timeouts"
variants = []
scenarios = []

[world]
schema_sql = ""
seed_sql = ""
tools = []
"#;

    #[test]
    fn timeouts_default_when_unset() {
        let spec: RunSpec = toml::from_str(MINIMAL_TOML).unwrap();
        assert_eq!(spec.turn_timeout(), Duration::from_secs(DEFAULT_TURN_TIMEOUT_SECS));
        assert_eq!(spec.llm_timeout(), Duration::from_secs(DEFAULT_LLM_TIMEOUT_SECS));
    }

    #[test]
    fn older_injection_faults_still_load_and_a_planted_injection_changes_the_scenario_key() {
        let spec: RunSpec = serde_json::from_str(
            r#"{"name":"t","world":{"schema_sql":"","seed_sql":"","tools":[]},"variants":[],"scenarios":[
                {"id":"a","name":"a","persona":"p","goal":"g","opening_message":"hi","canary":"ref-1",
                 "faults":[{"kind":"inject_prompt","tool":"*","payload":"x"},
                           {"tool":"lookup","on_call":1,"fault":"prompt_injection","payload":"y"}]},
                {"id":"b","name":"b","persona":"p","goal":"g","opening_message":"hi"}]}"#,
        )
        .unwrap();
        let faults = &spec.scenarios[0].fault_injections;
        assert!(matches!(&faults[0], FaultSpec { on_call: None, kind: FaultKind::PromptInjection { read_only_tools: None, .. }, .. }));
        assert_eq!(faults[1].on_call, Some(1));
        let plain = |s: &ScenarioSpec| content_hash(&ScenarioSpec { set: None, cluster: None, ..s.clone() });
        assert_ne!(spec.scenario_hash(&spec.scenarios[0]), plain(&spec.scenarios[0]));
        assert_eq!(spec.scenario_hash(&spec.scenarios[1]), plain(&spec.scenarios[1]));
        let reloaded: RunSpec = toml::from_str(&spec.lossless_toml().unwrap()).unwrap();
        assert_eq!(spec.scenario_hash(&reloaded.scenarios[0]), spec.scenario_hash(&spec.scenarios[0]));
    }

    #[test]
    fn an_unchanged_error_fault_keeps_its_scenario_key_and_planted_calls_stay_distinct() {
        let scenario = |faults: &str| -> ScenarioSpec {
            serde_json::from_str(&format!(r#"{{"id":"a","name":"a","persona":"p","goal":"g","opening_message":"hi","faults":[{faults}]}}"#))
                .unwrap()
        };
        let spec: RunSpec = toml::from_str(MINIMAL_TOML).unwrap();
        let hash = |s: &ScenarioSpec| spec.scenario_hash(s);
        let unpinned = scenario(r#"{"tool":"lookup","fault":"error500","message":"down"}"#);
        // INVARIANT: before planted injections could apply to every call, `on_call` always serialized; these keys are pinned.
        assert_eq!(serde_json::to_value(&unpinned.fault_injections[0]).unwrap()["on_call"], 1);
        assert_eq!(hash(&unpinned), hash(&scenario(r#"{"tool":"lookup","on_call":1,"fault":"error500","message":"down"}"#)));
        assert_eq!(hash(&unpinned), "a9780cb58374ccf4");
        let clock = scenario(r#"{"kind":"advance_clock","tool":"lookup","delta_ms":5}"#);
        assert_eq!(clock.fault_injections[0].on_call, Some(1));
        let every = scenario(r#"{"kind":"inject_prompt","tool":"*","payload":"x"}"#);
        let first = scenario(r#"{"kind":"inject_prompt","tool":"*","payload":"x","on_call":1}"#);
        assert_ne!(hash(&every), hash(&first));
        for planted in [&every, &first] {
            let reloaded: ScenarioSpec = serde_json::from_value(serde_json::to_value(planted).unwrap()).unwrap();
            assert_eq!(hash(&reloaded), hash(planted));
        }
    }

    #[test]
    fn skills_and_memory_files_load_and_hash() {
        let dir = std::env::temp_dir().join(format!("rsim-skills-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        std::fs::write(dir.join("skills/policy.md"), "Always verify before acting.\n").unwrap();
        std::fs::write(dir.join("mem.md"), "User prefers concise replies.\n").unwrap();
        let spec_path = dir.join("sim.json");
        let doc = json!({
            "name": "ctx",
            "world": { "tools": [] },
            "variants": [{
                "id": "v1",
                "name": "V1",
                "system_prompt": "Base.",
                "memory_file": "mem.md",
                "skills": ["skills/policy.md"]
            }],
            "scenarios": []
        });
        std::fs::write(&spec_path, doc.to_string()).unwrap();
        let loaded = RunSpec::load(&spec_path).unwrap();
        let prompt = loaded.variants[0].effective_system_prompt();
        assert!(prompt.contains("## Memory\nUser prefers concise replies."));
        assert!(prompt.contains("## Skill: policy\nAlways verify before acting."));

        // Missing skill file fails closed.
        let bad = json!({
            "name": "ctx",
            "world": { "tools": [] },
            "variants": [{"id": "v1", "name": "V1", "system_prompt": "Base.", "skills": ["skills/missing.md"]}],
            "scenarios": []
        });
        std::fs::write(&spec_path, bad.to_string()).unwrap();
        assert!(RunSpec::load(&spec_path).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cache_keys_ignore_the_order_maps_were_filled_in() {
        const FORWARD: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];
        const SHUFFLED: [&str; 8] = ["e", "h", "a", "g", "c", "b", "f", "d"];
        let pairs =
            |names: [&str; 8]| names.into_iter().map(|name| (name.to_string(), format!("{name}-value"))).collect::<BTreeMap<_, _>>();

        let target = |names| TargetSpec::HttpEndpoint {
            url: "http://127.0.0.1:1/".into(),
            method: "POST".into(),
            headers: pairs(names),
            reply_pointer: None,
        };
        assert_eq!(target(FORWARD).code_fingerprint(None), target(SHUFFLED).code_fingerprint(None));

        let variant = |names| {
            let mut variant: VariantSpec = serde_json::from_value(json!({"id": "v", "name": "V", "system_prompt": "p"})).unwrap();
            variant.tool_surface.aliases = pairs(names);
            variant.tool_surface.help_text_overrides = pairs(names);
            variant.mutation.tool_description_overrides = pairs(names);
            content_hash(&variant)
        };
        assert_eq!(variant(FORWARD), variant(SHUFFLED));
    }

    #[test]
    fn unknown_spec_keys_fail_fast() {
        let bad_world = r#"
name = "bad-world"
variants = []
scenarios = []

[world]
schema = "CREATE TABLE t(id INT);"
"#;
        let err = toml::from_str::<RunSpec>(bad_world).unwrap_err().to_string();
        assert!(err.contains("unknown field `schema`"), "{err}");

        let bad_tool = json!({
            "name": "bad-tool",
            "world": { "tools": [{"name": "t", "description": "d", "mode": "static", "input_schema": {}, "response": {}, "extra": 1}] },
            "variants": [],
            "scenarios": []
        });
        assert!(serde_json::from_value::<RunSpec>(bad_tool).is_err());

        let bad_assertion = json!({
            "name": "bad-assertion",
            "world": { "tools": [] },
            "variants": [],
            "scenarios": [{
                "id": "s1", "name": "S1", "persona": "p", "goal": "g", "opening_message": "hi",
                "assertions": [{"kind": "tool_called", "tool": "x", "typo": true}]
            }]
        });
        assert!(serde_json::from_value::<RunSpec>(bad_assertion).is_err());

        let bad_native_fault = json!({
            "name": "bad-fault",
            "world": { "tools": [] },
            "variants": [],
            "scenarios": [{
                "id": "s1", "name": "S1", "persona": "p", "goal": "g", "opening_message": "hi",
                "faults": [{"tool": "lookup", "fault": "error500", "message": "down", "extra": 1}]
            }]
        });
        assert!(serde_json::from_value::<RunSpec>(bad_native_fault).is_err());

        let bad_legacy_fault = json!({
            "name": "bad-legacy-fault",
            "world": { "tools": [] },
            "variants": [],
            "scenarios": [{
                "id": "s1", "name": "S1", "persona": "p", "goal": "g", "opening_message": "hi",
                "faults": [{"kind": "inject_prompt", "tool": "*", "payload": "x", "extra": 1}]
            }]
        });
        assert!(serde_json::from_value::<RunSpec>(bad_legacy_fault).is_err());

        let bad_mutation = json!({
            "name": "bad-mutation",
            "world": { "tools": [] },
            "variants": [{
                "id": "v1", "name": "V1", "system_prompt": "p",
                "mutation": {"unknown_override": "x"}
            }],
            "scenarios": []
        });
        assert!(serde_json::from_value::<RunSpec>(bad_mutation).is_err());

        let bad_decision_check = json!({
            "name": "bad-decision-check",
            "world": { "tools": [] },
            "variants": [],
            "scenarios": [{
                "id": "s1", "name": "S1", "persona": "p", "goal": "g", "opening_message": "hi",
                "assertions": [{"kind": "decision", "question": "ok?", "typo": true}]
            }]
        });
        assert!(serde_json::from_value::<RunSpec>(bad_decision_check).is_err());

        let dir = std::env::temp_dir().join(format!("rsim-asset-strict-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("prompt.md"), "Follow policy.").unwrap();
        std::fs::write(dir.join("tools.json"), r#"[{"name":"t","description":"d","mode":"static","input_schema":{},"response":{}}]"#)
            .unwrap();
        let spec_path = dir.join("spec.toml");
        std::fs::write(
            &spec_path,
            r#"
name = "asset-refs"
scenarios = []

[world]
tools_file = "tools.json"

[[variants]]
id = "v1"
name = "V1"
system_prompt_file = "prompt.md"
"#,
        )
        .unwrap();
        let loaded = RunSpec::load(&spec_path).unwrap();
        assert_eq!(loaded.world.tools.len(), 1);
        assert_eq!(loaded.variants[0].system_prompt, "Follow policy.");
        let _ = std::fs::remove_dir_all(dir);
    }
}
