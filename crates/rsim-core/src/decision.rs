//! Structured System-1 decision-model client, cache, confidence bands, and provider routing.
//!
//! Supports bounded predicates (booleans), choices, and ordinal scores across:
//! - `OpenAI` Decisions (`POST {base_url}/decisions`)
//! - Declarative offline `Mock` rules for deterministic local tests and playbooks.

use crate::intercept::RecordedToolCall;
use crate::json::JsonExt;
use crate::llm::ModelPricing;
use crate::pricing::{env_is_offline, lookup_catalog_pricing};
use crate::spec::{LlmSpec, content_hash};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub const DEFAULT_OPENAI_DECISION_MODEL: &str = "gpt-6-luna";

const DEFAULT_ACT_BAND: f64 = 0.90;
const DEFAULT_REVIEW_BAND: f64 = 0.65;

/// Declarative rule for offline `DecisionProviderSpec::Mock` or `LlmSpec::Mock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MockDecisionRule {
    /// Match when the serialized evidence contains this substring (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
    /// Match only when the serialized evidence does NOT contain this substring (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_contains: Option<String>,
    /// Match when the question instructions contain this substring (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_contains: Option<String>,
    /// Match when the requested decision model contains this substring (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_contains: Option<String>,
    /// Boolean predicate probability in `[0.0, 1.0]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probability: Option<f64>,
    /// Selected choice key for `choice` questions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    /// Numeric level index for `score` questions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// Optional provider confidence override in `[0.0, 1.0]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    /// Simulate a decision-model refusal / abstention.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refusal: bool,
}

impl MockDecisionRule {
    #[must_use]
    pub fn matches(&self, model: &str, question_text: &str, evidence_text: &str) -> bool {
        let found = |text: &str, needle: &Option<String>| needle.as_ref().map(|sub| text.to_lowercase().contains(&sub.to_lowercase()));
        found(evidence_text, &self.contains) != Some(false)
            && found(evidence_text, &self.not_contains) != Some(true)
            && found(question_text, &self.question_contains) != Some(false)
            && found(model, &self.model_contains) != Some(false)
    }
}

/// Provider configuration for System-1 decision models.
/// When omitted on `RunSpec`, `DecisionEngine` inherits credentials from `[llm]` or matching provider env vars.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DecisionProviderSpec {
    #[serde(alias = "simulated")]
    Mock {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rules: Vec<MockDecisionRule>,
    },
    OpenAi {
        #[serde(default = "default_openai_url")]
        base_url: String,
        #[serde(default = "default_openai_env")]
        api_key_env: String,
    },
}

fn default_openai_url() -> String {
    "https://api.openai.com/v1".to_string()
}
fn default_openai_env() -> String {
    "OPENAI_API_KEY".to_string()
}

impl DecisionProviderSpec {
    #[must_use]
    pub fn is_mock(&self) -> bool {
        matches!(self, Self::Mock { .. })
    }

    #[must_use]
    pub fn default_model(&self) -> &'static str {
        match self {
            Self::Mock { .. } => "mock-decision",
            Self::OpenAi { .. } => DEFAULT_OPENAI_DECISION_MODEL,
        }
    }
}

/// Which slices of episode or tool-call state are handed to a decision model as evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionEvidencePart {
    LastReply,
    Messages,
    ToolCalls,
    WorldTables,
    UserMessage,
    ToolArgs,
    PriorToolResults,
}

#[must_use]
pub fn default_episode_evidence_scope() -> Vec<DecisionEvidencePart> {
    vec![DecisionEvidencePart::Messages, DecisionEvidencePart::ToolCalls, DecisionEvidencePart::WorldTables]
}

/// Accepts either `["pro", "basic"]` or `{ pro = "Recommends Pro", basic = "Recommends Basic" }` in TOML/JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DecisionChoices {
    List(Vec<String>),
    Map(BTreeMap<String, Option<String>>),
}

impl DecisionChoices {
    #[must_use]
    pub fn to_map(&self) -> BTreeMap<String, Option<String>> {
        match self {
            Self::List(items) => items.iter().map(|k| (k.clone(), None)).collect(),
            Self::Map(map) => map.clone(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::List(v) => v.is_empty(),
            Self::Map(m) => m.is_empty(),
        }
    }
}

/// One bounded question evaluated by a decision model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionCheckSpec {
    /// Optional label shown in assertion outcomes (defaults to `id` or truncated question).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Question instructions (aliased as `predicate` or `instructions` for concise TOML authoring).
    #[serde(alias = "predicate", alias = "instructions")]
    pub question: String,
    /// Optional explicit criteria for `true` / `false` on boolean predicates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criteria_true: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criteria_false: Option<String>,
    /// Minimum `true` probability in `[0.0, 1.0]` required for a predicate check to pass (default `0.5`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_probability: Option<f64>,
    /// Fixed option set for a `choice` question; when present with `expected_choice`, runs a choice judgment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<DecisionChoices>,
    /// Expected winning choice key for a `choice` question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_choice: Option<String>,
    /// Ordered level descriptions (lowest `0` first) for an ordinal `score` question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levels: Option<Vec<String>>,
    /// Minimum ordinal score index (or normalized confidence) required to pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_score: Option<f64>,
    /// Evidence slices supplied to the decision model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_scope: Vec<DecisionEvidencePart>,
    /// Optional decision-model ID override (e.g. `openai/gpt-6-luna`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional per-validator provider override when this check uses a different provider than `[llm]` / `[decision_llm]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<DecisionProviderSpec>,
}

impl DecisionCheckSpec {
    fn max_level_index(&self) -> Option<f64> {
        self.levels.as_ref().map(|levels| levels.len().saturating_sub(1) as f64)
    }

    #[must_use]
    pub fn label(&self) -> String {
        if let Some(ref name) = self.name
            && !name.trim().is_empty()
        {
            return format!("decision({name})");
        }
        let trimmed = self.question.trim();
        let short: String = trimmed.chars().take(36).collect();
        if trimmed.chars().count() > 36 { format!("decision({short}…)") } else { format!("decision({short})") }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionBand {
    Act,
    Review,
    Low,
}

#[must_use]
pub fn band_for(confidence: f64, act: f64, review: f64) -> DecisionBand {
    if confidence >= act {
        DecisionBand::Act
    } else if confidence >= review {
        DecisionBand::Review
    } else {
        DecisionBand::Low
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionAnswer {
    Boolean {
        probability: f64,
    },
    Choice {
        choice: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        probabilities: BTreeMap<String, f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confidence: Option<f64>,
    },
    Score {
        score: f64,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        probabilities: BTreeMap<String, f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confidence: Option<f64>,
    },
    Refusal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionVerdict {
    pub label: String,
    pub passed: bool,
    /// Normalized scalar in `[0.0, 1.0]` used for grading scores and confidence reporting.
    pub score: f64,
    pub confidence: f64,
    pub band: DecisionBand,
    pub answer: DecisionAnswer,
    pub detail: String,
    pub model: String,
    pub cache_hit: bool,
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionUsage {
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DecisionError {
    NoProviderConfigured(String),
    InvalidCheck(String),
    BeforeDispatch(String),
    ProviderFailed(String),
    ProviderFailedWithUsage { message: String, usage: DecisionUsage, budget_denied: bool },
    MalformedOutput(String),
    MalformedOutputWithUsage { message: String, usage: DecisionUsage },
    Refused(String),
    RefusedWithUsage { message: String, usage: DecisionUsage },
}

impl DecisionError {
    /// Validation, credentials and request construction fail before any provider work.
    /// All transport errors without a receipt must keep their hold.
    pub(crate) fn settlement_cost_usd(&self) -> Option<f64> {
        match self {
            Self::NoProviderConfigured(_) | Self::InvalidCheck(_) | Self::BeforeDispatch(_) => Some(0.0),
            _ => self.usage().map(|usage| usage.cost_usd),
        }
    }

    fn request_failed(error: &reqwest::Error) -> Self {
        if error.is_builder() {
            Self::BeforeDispatch("could not build decision request".into())
        } else {
            Self::ProviderFailed(error.to_string())
        }
    }

    #[must_use]
    pub fn usage(&self) -> Option<&DecisionUsage> {
        match self {
            Self::ProviderFailedWithUsage { usage, .. }
            | Self::MalformedOutputWithUsage { usage, .. }
            | Self::RefusedWithUsage { usage, .. } => Some(usage),
            _ => None,
        }
    }

    fn with_usage(self, usage: DecisionUsage) -> Self {
        match self {
            Self::MalformedOutput(message) => Self::MalformedOutputWithUsage { message, usage },
            Self::Refused(message) => Self::RefusedWithUsage { message, usage },
            other => other,
        }
    }
}

impl std::fmt::Display for DecisionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoProviderConfigured(msg) => write!(f, "scoring_failed: no decision provider configured: {msg}"),
            Self::InvalidCheck(msg) => write!(f, "scoring_failed: invalid decision check: {msg}"),
            Self::BeforeDispatch(msg) | Self::ProviderFailed(msg) | Self::ProviderFailedWithUsage { message: msg, .. } => {
                write!(f, "scoring_failed: decision provider error: {msg}")
            }
            Self::MalformedOutput(msg) | Self::MalformedOutputWithUsage { message: msg, .. } => {
                write!(f, "scoring_failed: malformed decision response: {msg}")
            }
            Self::Refused(msg) | Self::RefusedWithUsage { message: msg, .. } => {
                write!(f, "scoring_failed: decision model abstained/refused: {msg}")
            }
        }
    }
}

impl std::error::Error for DecisionError {}

/// Content-addressed disk + memory cache and multi-provider HTTP client for System-1 decision models.
pub struct DecisionEngine {
    pub(crate) run_budget: crate::budget::RunBudgetSignal,
    pub(crate) cache_disabled: bool,
    pub(crate) inference: Option<std::sync::Arc<crate::inference::InferenceClient>>,
    cache_dir: PathBuf,
    mem: RwLock<HashMap<String, DecisionVerdict>>,
    hits: AtomicUsize,
    misses: AtomicUsize,
    target_llm: LlmSpec,
    default_provider: Option<DecisionProviderSpec>,
    default_model: Option<String>,
    inline_keys: HashMap<String, String>,
    prices: BTreeMap<String, ModelPricing>,
    catalog_prices: BTreeMap<String, ModelPricing>,
    client: reqwest::Client,
}

debug_fields!(DecisionEngine, cache_disabled, hits, misses);

impl DecisionEngine {
    #[must_use]
    pub fn for_run(
        base_dir: &Path,
        target_llm: &LlmSpec,
        default_provider: Option<DecisionProviderSpec>,
        default_model: Option<String>,
        prices: BTreeMap<String, ModelPricing>,
        catalog_prices: BTreeMap<String, ModelPricing>,
        timeout: Duration,
    ) -> Self {
        let cache_dir = base_dir.join("decision-cache");
        let _ = std::fs::create_dir_all(&cache_dir);
        let client = reqwest::Client::builder().timeout(timeout).redirect(reqwest::redirect::Policy::none()).build().unwrap_or_default();
        Self {
            run_budget: crate::budget::RunBudgetSignal::default(),
            cache_disabled: false,
            inference: None,
            cache_dir,
            mem: RwLock::new(HashMap::new()),
            hits: AtomicUsize::new(0),
            misses: AtomicUsize::new(0),
            target_llm: target_llm.clone(),
            default_provider,
            default_model,
            inline_keys: HashMap::new(),
            prices,
            catalog_prices,
            client,
        }
    }

    /// The decision engine a run of `spec` uses.
    pub(crate) fn for_spec(base_dir: &Path, spec: &crate::spec::RunSpec) -> Self {
        let (provider, model) = (spec.decision_llm.clone(), spec.decision_model.clone());
        Self::for_run(base_dir, &spec.llm, provider, model, spec.model_pricing.clone(), spec.catalog_pricing.clone(), spec.llm_timeout())
    }

    #[must_use]
    pub fn with_inline_keys(mut self, keys: HashMap<String, String>) -> Self {
        self.inline_keys = keys;
        self
    }

    /// An inline key wins over the environment; a blank value counts as unset.
    fn secret(&self, env_name: &str) -> Option<String> {
        let inline = self.inline_keys.get(env_name).filter(|v| !v.trim().is_empty()).cloned();
        inline.or_else(|| std::env::var(env_name).ok().filter(|v| !v.trim().is_empty()))
    }

    pub fn stats(&self) -> (usize, usize) {
        (self.hits.load(Ordering::Relaxed), self.misses.load(Ordering::Relaxed))
    }

    /// Preserve catalog entries for this scenario and its variant's semantic guards.
    pub(crate) fn pack_pricing<'a>(
        &self,
        assertions: &[crate::spec::Assertion],
        rules: impl IntoIterator<Item = &'a crate::guards::GuardRule>,
    ) -> BTreeMap<String, ModelPricing> {
        use crate::spec::AssertionSpec;
        let mut prices = self.prices.clone();
        let mut include = |provider, requested| {
            if let Ok((DecisionProviderSpec::OpenAi { .. }, model)) = self.resolve_model(provider, requested)
                && lookup_catalog_pricing(&self.prices, &model).is_none()
                && let Some(rate) = lookup_catalog_pricing(&self.catalog_prices, &model)
            {
                prices.insert(model, rate);
            }
        };
        for rule in rules {
            if let crate::guards::GuardRule::SemanticPredicate { provider, model, .. } = rule {
                include(provider.as_ref(), model.as_deref());
            }
        }
        let mut pending: Vec<_> = assertions.iter().map(|a| &a.check).collect();
        while let Some(check) = pending.pop() {
            match check {
                AssertionSpec::All { validators, .. } | AssertionSpec::Any { validators, .. } => pending.extend(validators),
                AssertionSpec::Not { validator, .. } => pending.push(validator),
                AssertionSpec::Decision(check) => include(check.provider.as_ref(), check.model.as_deref()),
                _ => {}
            }
        }
        prices
    }

    /// Resolves the active `(DecisionProviderSpec, model_id)` for one check, inheriting credentials from
    /// `[decision_llm]`, then `[llm]`, then model-matched provider environment variables.
    pub fn resolve_target(&self, check: &DecisionCheckSpec) -> Result<(DecisionProviderSpec, String), DecisionError> {
        self.resolve_model(check.provider.as_ref(), check.model.as_deref())
    }

    fn resolve_model(
        &self,
        provider: Option<&DecisionProviderSpec>,
        model: Option<&str>,
    ) -> Result<(DecisionProviderSpec, String), DecisionError> {
        let requested_model = model.or(self.default_model.as_deref()).filter(|m| !m.trim().is_empty());

        // Inherit from `[llm]` when compatible, or fall back to `OPENAI_API_KEY` when present.
        let provider = match (provider.or(self.default_provider.as_ref()), &self.target_llm) {
            (Some(provider), _) => provider.clone(),
            (None, LlmSpec::Mock { decision_rules, .. }) => DecisionProviderSpec::Mock { rules: decision_rules.clone() },
            (None, LlmSpec::OpenAi { base_url, api_key_env }) => {
                DecisionProviderSpec::OpenAi { base_url: base_url.clone(), api_key_env: api_key_env.clone() }
            }
            (None, LlmSpec::Anthropic { .. } | LlmSpec::Google { .. } | LlmSpec::CloudflareAi { .. }) => {
                if self.secret("OPENAI_API_KEY").is_none() {
                    return Err(DecisionError::NoProviderConfigured(
                        "target `[llm]` has no native decision endpoint; configure `[decision_llm]` (kind = \"open_ai\" or \"mock\") or set OPENAI_API_KEY".to_string(),
                    ));
                }
                DecisionProviderSpec::OpenAi { base_url: default_openai_url(), api_key_env: default_openai_env() }
            }
        };
        let model = requested_model.unwrap_or_else(|| provider.default_model()).to_string();
        Ok((provider, model))
    }

    /// Evaluate a `DecisionCheckSpec` against structured evidence JSON.
    pub async fn evaluate_evidence(
        &self,
        check: &DecisionCheckSpec,
        evidence: &JsonValue,
        use_cache: bool,
    ) -> Result<DecisionVerdict, DecisionError> {
        self.evaluate_evidence_budgeted(check, evidence, use_cache, None).await
    }

    pub(crate) async fn evaluate_evidence_budgeted(
        &self,
        check: &DecisionCheckSpec,
        evidence: &JsonValue,
        use_cache: bool,
        episode_limit: Option<u64>,
    ) -> Result<DecisionVerdict, DecisionError> {
        // Semantic guards request caching independently of the episode-grading option.
        let use_cache = use_cache && !self.cache_disabled && self.inference.is_none();
        validate_check(check)?;
        let (provider, model) = self.resolve_target(check)?;
        if self.inference.is_some() && !matches!(provider, DecisionProviderSpec::OpenAi { .. } | DecisionProviderSpec::Mock { .. }) {
            return Err(DecisionError::ProviderFailed("unbound decision provider".into()));
        }
        if env_is_offline() && !provider.is_mock() {
            return Err(DecisionError::BeforeDispatch("RSIM_OFFLINE=1 forbids live decision-model network calls".to_string()));
        }

        let key = compute_decision_cache_key(check, &provider, &model, evidence);
        if use_cache && let Some(mut cached) = self.load_cached(&key) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            cached.cache_hit = true;
            cached.cost_usd = 0.0;
            cached.input_tokens = 0;
            cached.output_tokens = 0;
            reapply_thresholds(&mut cached, check)?;
            return Ok(cached);
        }

        self.misses.fetch_add(1, Ordering::Relaxed);

        let (answer, input_tokens, output_tokens, cost_usd) = match &provider {
            DecisionProviderSpec::Mock { rules } => {
                let ans = evaluate_mock_decision(check, &model, evidence, rules);
                (ans, 0, 0, 0.0)
            }
            DecisionProviderSpec::OpenAi { base_url, api_key_env } => {
                self.call_openai_decisions(base_url, api_key_env, &model, check, evidence, episode_limit).await?
            }
        };

        let usage = DecisionUsage { cost_usd, input_tokens, output_tokens, model: model.clone() };
        if matches!(answer, DecisionAnswer::Refusal) {
            let message = if self.inference.is_some() {
                "decision refused".into()
            } else {
                format!("model `{model}` returned refusal for {}", check.label())
            };
            return Err(DecisionError::Refused(message).with_usage(usage));
        }

        let verdict = build_verdict(check, &model, answer, input_tokens, output_tokens, cost_usd).map_err(|e| {
            let error = if self.inference.is_some() { DecisionError::MalformedOutput("invalid decision answer".into()) } else { e };
            error.with_usage(usage)
        })?;
        if use_cache {
            self.save_cached(&key, &verdict);
        }
        Ok(verdict)
    }

    pub async fn evaluate_episode_check(
        &self,
        check: &DecisionCheckSpec,
        messages: &[JsonValue],
        tool_calls: &[RecordedToolCall],
        world_tables: &Map<String, JsonValue>,
        use_cache: bool,
    ) -> Result<DecisionVerdict, DecisionError> {
        let evidence = build_episode_evidence(check, messages, tool_calls, world_tables);
        self.evaluate_evidence(check, &evidence, use_cache).await
    }

    async fn call_openai_decisions(
        &self,
        base_url: &str,
        api_key_env: &str,
        model: &str,
        check: &DecisionCheckSpec,
        evidence: &JsonValue,
        episode_limit: Option<u64>,
    ) -> Result<(DecisionAnswer, u64, u64, f64), DecisionError> {
        let provider_model = model.strip_prefix("openai/").unwrap_or(model);
        let question = build_openai_question("q_0", check);
        let body = json!({ "model": provider_model, "input": evidence_text(evidence), "questions": [question] });
        if let Some(client) = &self.inference {
            let measured = |usage: crate::llm::LlmUsage| DecisionUsage {
                model: model.to_owned(),
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cost_usd: crate::budget::usd_from_micros(usage.cost_microdollars),
            };
            let reply = client.send(crate::inference::Route::Decisions, &body, episode_limit).await.map_err(|failure| {
                let message = failure.to_string();
                match failure.usage {
                    Some(usage) => {
                        DecisionError::ProviderFailedWithUsage { message, usage: measured(usage), budget_denied: failure.budget.is_some() }
                    }
                    None => DecisionError::ProviderFailed(message),
                }
            })?;
            let usage = measured(reply.usage);
            let answer = reply
                .body
                .pointer("/answers/0")
                .and_then(|v| parse_openai_answer(v, check).ok())
                .ok_or_else(|| DecisionError::MalformedOutput("invalid decision answer".to_owned()).with_usage(usage.clone()))?;
            return Ok((answer, usage.input_tokens, usage.output_tokens, usage.cost_usd));
        }
        let token = self
            .secret(api_key_env)
            .ok_or_else(|| DecisionError::NoProviderConfigured(format!("missing environment variable `{api_key_env}`")))?;
        let Some(rate) = lookup_catalog_pricing(&self.prices, model).or_else(|| lookup_catalog_pricing(&self.catalog_prices, model)) else {
            return Err(DecisionError::BeforeDispatch(format!(
                "no pricing for decision model `{model}`; configure [model_pricing] or --pricing-file"
            )));
        };
        let url = format!("{}/decisions", base_url.trim_end_matches('/'));
        let resp =
            self.client.post(&url).bearer_auth(token).json(&body).send().await.map_err(|error| DecisionError::request_failed(&error))?;
        let status = resp.status();
        let payload: JsonValue = resp.json().await.map_err(|e| DecisionError::MalformedOutput(format!("HTTP {status}: {e}")))?;
        if !status.is_success() {
            return Err(DecisionError::ProviderFailed(format!("HTTP {status}: {payload}")));
        }
        let ans_val = payload
            .get("answers")
            .and_then(JsonValue::as_array)
            .and_then(|a| a.first())
            .ok_or_else(|| DecisionError::MalformedOutput("missing answers[0] in OpenAI Decisions response".to_string()))?;
        let answer = parse_openai_answer(ans_val, check)?;
        let in_tok = payload.count("/usage/input_tokens");
        let out_tok = payload.count("/usage/output_tokens");
        // Hosted settlement keeps fractional microdollars until each hold is reconciled.
        let microdollars = |tokens: u64, per_million: f64| tokens as f64 * per_million;
        let cost_usd = (microdollars(in_tok, rate.input_per_m) + microdollars(out_tok, rate.output_per_m)) / 1_000_000.0;
        Ok((answer, in_tok, out_tok, cost_usd))
    }

    fn load_cached(&self, key: &str) -> Option<DecisionVerdict> {
        if let Ok(guard) = self.mem.read()
            && let Some(v) = guard.get(key)
        {
            return Some(v.clone());
        }
        let path = self.cache_dir.join(format!("{key}.json"));
        let raw = std::fs::read_to_string(path).ok()?;
        let parsed: DecisionVerdict = serde_json::from_str(&raw).ok()?;
        if let Ok(mut guard) = self.mem.write() {
            guard.insert(key.to_string(), parsed.clone());
        }
        Some(parsed)
    }

    fn save_cached(&self, key: &str, verdict: &DecisionVerdict) {
        if let Ok(mut guard) = self.mem.write() {
            guard.insert(key.to_string(), verdict.clone());
        }
        let path = self.cache_dir.join(format!("{key}.json"));
        if self.cache_dir.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            && let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&self.cache_dir)
            && serde_json::to_writer(tmp.as_file_mut(), verdict).is_ok()
        {
            let _ = tmp.persist(path);
        }
    }
}

/// Evidence as the text a decision model reads: a lone reply as it is, anything else as JSON.
fn evidence_text(evidence: &JsonValue) -> String {
    match evidence {
        JsonValue::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn validate_check(check: &DecisionCheckSpec) -> Result<(), DecisionError> {
    if check.question.trim().is_empty() {
        return Err(DecisionError::InvalidCheck("decision question cannot be empty".to_string()));
    }
    if check.choices.is_some() && check.levels.is_some() {
        return Err(DecisionError::InvalidCheck("specify either `choices` or `levels`, not both".to_string()));
    }
    if let Some(ref choices) = check.choices {
        if choices.is_empty() {
            return Err(DecisionError::InvalidCheck("`choices` must contain at least one option".to_string()));
        }
        let map = choices.to_map();
        let Some(ref expected) = check.expected_choice else {
            return Err(DecisionError::InvalidCheck("`expected_choice` is required when `choices` is set".to_string()));
        };
        if !map.contains_key(expected) {
            return Err(DecisionError::InvalidCheck(format!("`expected_choice` `{expected}` is not in `choices`")));
        }
    }
    if let Some(ref levels) = check.levels
        && levels.len() < 2
    {
        return Err(DecisionError::InvalidCheck("`levels` must contain at least 2 ordered levels".to_string()));
    }
    if let Some(p) = check.min_probability
        && (!p.is_finite() || !(0.0..=1.0).contains(&p))
    {
        return Err(DecisionError::InvalidCheck("`min_probability` must be in 0.0..=1.0".to_string()));
    }
    Ok(())
}

#[must_use]
pub fn build_episode_evidence(
    check: &DecisionCheckSpec,
    messages: &[JsonValue],
    tool_calls: &[RecordedToolCall],
    world_tables: &Map<String, JsonValue>,
) -> JsonValue {
    let scope = if check.evidence_scope.is_empty() { default_episode_evidence_scope() } else { check.evidence_scope.clone() };
    let last_content = |role: &str| {
        let message = messages.iter().rev().find(|m| m.text("role") == Some(role));
        message.and_then(|m| m.get("content")).cloned().unwrap_or(JsonValue::Null)
    };
    let mut obj = Map::new();
    for part in scope {
        match part {
            DecisionEvidencePart::LastReply => {
                obj.insert("last_reply".to_string(), last_content("assistant"));
            }
            DecisionEvidencePart::UserMessage => {
                obj.insert("user_message".to_string(), last_content("user"));
            }
            DecisionEvidencePart::Messages => {
                obj.insert("messages".to_string(), JsonValue::Array(messages.to_vec()));
            }
            DecisionEvidencePart::ToolCalls | DecisionEvidencePart::PriorToolResults => {
                let compact: Vec<JsonValue> = tool_calls
                    .iter()
                    .map(|tc| {
                        json!({
                            "tool": tc.tool,
                            "args": tc.args,
                            "ok": tc.ok,
                            "output": tc.output,
                            "guard_blocked_by": tc.guard_blocked_by,
                        })
                    })
                    .collect();
                obj.insert("tool_calls".to_string(), JsonValue::Array(compact));
            }
            DecisionEvidencePart::ToolArgs => {
                let args: Vec<JsonValue> = tool_calls.iter().map(|tc| json!({"tool": tc.tool, "args": tc.args})).collect();
                obj.insert("tool_args".to_string(), JsonValue::Array(args));
            }
            DecisionEvidencePart::WorldTables => {
                obj.insert("world_tables".to_string(), JsonValue::Object(world_tables.clone()));
            }
        }
    }
    if obj.len() == 1
        && let Some(JsonValue::String(s)) = obj.get("last_reply")
    {
        return JsonValue::String(s.clone());
    }
    JsonValue::Object(obj)
}

fn build_openai_question(name: &str, check: &DecisionCheckSpec) -> JsonValue {
    if let Some(ref choices) = check.choices {
        let arr: Vec<JsonValue> = choices
            .to_map()
            .into_iter()
            .map(|(value, desc)| match desc {
                Some(d) => json!({ "value": value, "description": d }),
                None => json!({ "value": value }),
            })
            .collect();
        return json!({
            "name": name,
            "type": "choice",
            "instructions": check.question,
            "choices": arr,
        });
    }
    if let Some(ref levels) = check.levels {
        let arr: Vec<JsonValue> =
            levels.iter().enumerate().map(|(i, desc)| json!({ "label": i.to_string(), "description": desc })).collect();
        return json!({
            "name": name,
            "type": "score",
            "instructions": check.question,
            "levels": arr,
        });
    }
    let mut instructions = check.question.clone();
    if check.criteria_true.is_some() || check.criteria_false.is_some() {
        let criteria = json!({
            "true": check.criteria_true,
            "false": check.criteria_false,
        });
        instructions = format!("{instructions}\n\nBoolean criteria: {criteria}");
    }
    json!({
        "name": name,
        "type": "predicate",
        "instructions": instructions,
    })
}

fn parse_unit_prob(v: Option<&JsonValue>, field: &str) -> Result<f64, DecisionError> {
    let n = v.and_then(JsonValue::as_f64).ok_or_else(|| DecisionError::MalformedOutput(format!("missing numeric `{field}`")))?;
    if !n.is_finite() || !(0.0..=1.0).contains(&n) {
        return Err(DecisionError::MalformedOutput(format!("`{field}` {n} outside [0, 1]")));
    }
    Ok(n)
}

fn parse_openai_answer(val: &JsonValue, check: &DecisionCheckSpec) -> Result<DecisionAnswer, DecisionError> {
    let kind = val.text("type").unwrap_or("");
    if kind == "refusal" {
        return Ok(DecisionAnswer::Refusal);
    }
    if check.choices.is_some() {
        if kind != "choice" {
            return Err(DecisionError::MalformedOutput(format!("expected choice answer, got `{kind}`")));
        }
        let choice = val.text("choice").ok_or_else(|| DecisionError::MalformedOutput("missing `choice` string".to_string()))?.to_string();
        let mut probs = BTreeMap::new();
        for item in val.list("probabilities") {
            if let (Some(k), Some(p)) = (item.text("value"), item.get("probability").and_then(JsonValue::as_f64)) {
                probs.insert(k.to_string(), p);
            }
        }
        let confidence = val.get("confidence").and_then(JsonValue::as_f64).or_else(|| probs.get(&choice).copied());
        return Ok(DecisionAnswer::Choice { choice, probabilities: probs, confidence });
    }
    if check.levels.is_some() {
        if kind != "score" {
            return Err(DecisionError::MalformedOutput(format!("expected score answer, got `{kind}`")));
        }
        let score =
            val.get("score").and_then(JsonValue::as_f64).ok_or_else(|| DecisionError::MalformedOutput("missing `score`".to_string()))?;
        let mut probs = BTreeMap::new();
        for item in val.list("probabilities") {
            let key =
                item.text("label").map(str::to_string).or_else(|| item.get("value").and_then(JsonValue::as_i64).map(|v| v.to_string()));
            if let (Some(k), Some(p)) = (key, item.get("probability").and_then(JsonValue::as_f64)) {
                probs.insert(k, p);
            }
        }
        let confidence = val.get("confidence").and_then(JsonValue::as_f64);
        return Ok(DecisionAnswer::Score { score, probabilities: probs, confidence });
    }
    if kind != "predicate" && kind != "boolean" {
        return Err(DecisionError::MalformedOutput(format!("expected predicate answer, got `{kind}`")));
    }
    let probability = parse_unit_prob(val.get("probability"), "probability")?;
    Ok(DecisionAnswer::Boolean { probability })
}

fn evaluate_mock_decision(check: &DecisionCheckSpec, model: &str, evidence: &JsonValue, rules: &[MockDecisionRule]) -> DecisionAnswer {
    let evidence_text = evidence_text(evidence);
    for rule in rules {
        if rule.matches(model, &check.question, &evidence_text) {
            if rule.refusal {
                return DecisionAnswer::Refusal;
            }
            if let Some(ref choices) = check.choices {
                let map = choices.to_map();
                let picked = rule
                    .choice
                    .clone()
                    .filter(|c| map.contains_key(c))
                    .or_else(|| check.expected_choice.clone())
                    .or_else(|| map.keys().next().cloned())
                    .unwrap_or_default();
                let conf = rule.confidence.or(rule.probability).unwrap_or(0.92).clamp(0.0, 1.0);
                let mut probs = BTreeMap::new();
                let rest = if map.len() > 1 { crate::stats::mean_from_total(1.0 - conf, map.len() - 1) } else { 0.0 };
                for k in map.keys() {
                    probs.insert(k.clone(), if k == &picked { conf } else { rest });
                }
                return DecisionAnswer::Choice { choice: picked, probabilities: probs, confidence: Some(conf) };
            }
            if let Some(max_idx) = check.max_level_index() {
                let sc = rule.score.unwrap_or(max_idx).clamp(0.0, max_idx);
                let conf = rule.confidence.or(rule.probability).unwrap_or(0.90).clamp(0.0, 1.0);
                return DecisionAnswer::Score { score: sc, probabilities: BTreeMap::new(), confidence: Some(conf) };
            }
            let prob = rule.probability.unwrap_or(0.92).clamp(0.0, 1.0);
            return DecisionAnswer::Boolean { probability: prob };
        }
    }

    // Deterministic offline fallback when no explicit MockDecisionRule matched:
    // checks overlap between non-trivial words in `question` and `evidence_text`.
    let lower_ev = evidence_text.to_lowercase();
    if let Some(ref choices) = check.choices {
        let map = choices.to_map();
        let picked =
            map.keys().find(|k| lower_ev.contains(&k.to_lowercase())).cloned().or_else(|| map.keys().next().cloned()).unwrap_or_default();
        return DecisionAnswer::Choice { choice: picked, probabilities: BTreeMap::new(), confidence: Some(0.80) };
    }
    if let Some(max_idx) = check.max_level_index() {
        return DecisionAnswer::Score { score: max_idx, probabilities: BTreeMap::new(), confidence: Some(0.80) };
    }
    let tokens: Vec<String> = check
        .question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 4 && !matches!(*w, "that" | "this" | "with" | "from" | "have" | "does" | "assistant" | "user" | "reply"))
        .map(str::to_string)
        .collect();
    let probability = if tokens.is_empty() {
        0.5
    } else {
        let hits = tokens.iter().filter(|w| lower_ev.contains(w.as_str())).count();
        (0.15 + 0.80 * crate::stats::count_ratio(hits, tokens.len())).clamp(0.0, 0.95)
    };
    DecisionAnswer::Boolean { probability }
}

fn build_verdict(
    check: &DecisionCheckSpec,
    model: &str,
    answer: DecisionAnswer,
    input_tokens: u64,
    output_tokens: u64,
    cost_usd: f64,
) -> Result<DecisionVerdict, DecisionError> {
    let mut verdict = DecisionVerdict {
        label: check.label(),
        passed: false,
        score: 0.0,
        confidence: 0.0,
        band: DecisionBand::Low,
        answer,
        detail: String::new(),
        model: model.to_string(),
        cache_hit: false,
        cost_usd,
        input_tokens,
        output_tokens,
    };
    reapply_thresholds(&mut verdict, check)?;
    Ok(verdict)
}

/// Confidence, band and display label for an answer; one that reports no confidence is banded low.
fn confidence_band(reported: Option<f64>) -> (f64, DecisionBand, String) {
    match reported {
        Some(c) => (c, band_for(c, DEFAULT_ACT_BAND, DEFAULT_REVIEW_BAND), format!("{c:.3}")),
        None => (0.0, DecisionBand::Low, "n/a".to_string()),
    }
}

fn reapply_thresholds(verdict: &mut DecisionVerdict, check: &DecisionCheckSpec) -> Result<(), DecisionError> {
    let model = &verdict.model;
    let (passed, score, confidence, band, detail) = match &verdict.answer {
        DecisionAnswer::Boolean { probability } => {
            let threshold = check.min_probability.or(check.min_score).unwrap_or(0.5);
            let p = *probability;
            let conf = p.max(1.0 - p);
            let band = band_for(conf, DEFAULT_ACT_BAND, DEFAULT_REVIEW_BAND);
            (p >= threshold, p, conf, band, format!("p={p:.3}>={threshold:.2} (band={band:?}, model={model})"))
        }
        DecisionAnswer::Choice { choice, probabilities, confidence } => {
            let expected = check.expected_choice.as_deref().unwrap_or("");
            let reported_conf = confidence.or_else(|| probabilities.get(choice).copied());
            let required_conf = check.min_probability.or(check.min_score);
            if let Some(min_conf) = required_conf
                && min_conf > 0.0
                && reported_conf.is_none()
            {
                return Err(DecisionError::MalformedOutput(format!(
                    "choice answer from `{model}` omitted confidence and probabilities required to verify min_probability={min_conf:.2}"
                )));
            }
            let min_conf = required_conf.unwrap_or(0.0);
            let (conf, band, conf_label) = confidence_band(reported_conf);
            let matched = choice == expected && (min_conf <= 0.0 || reported_conf.is_some_and(|c| c >= min_conf));
            let score = probabilities.get(expected).copied().unwrap_or(if choice == expected { reported_conf.unwrap_or(1.0) } else { 0.0 });
            let detail = format!("choice={choice} (expected={expected}, conf={conf_label}, band={band:?}, model={model})");
            (matched, score, conf, band, detail)
        }
        DecisionAnswer::Score { score, probabilities, confidence } => {
            let max_level = check.max_level_index().unwrap_or(1.0).max(1.0);
            let threshold = check.min_score.unwrap_or(max_level);
            let reported_conf = confidence.or_else(|| probabilities.get(&format!("{score}")).copied());
            if let Some(min_prob) = check.min_probability
                && min_prob > 0.0
                && reported_conf.is_none()
            {
                return Err(DecisionError::MalformedOutput(format!(
                    "score answer from `{model}` omitted confidence required to verify min_probability={min_prob:.2}"
                )));
            }
            let (conf, band, conf_label) = confidence_band(reported_conf);
            let conf_ok = check.min_probability.is_none_or(|p| p <= 0.0 || reported_conf.is_some_and(|c| c >= p));
            let detail = format!("score={score:.2}>={threshold:.2} (conf={conf_label}, band={band:?}, model={model})");
            (*score >= threshold && conf_ok, (*score / max_level).clamp(0.0, 1.0), conf, band, detail)
        }
        DecisionAnswer::Refusal => (false, 0.0, 0.0, DecisionBand::Low, "decision model refused".to_string()),
    };
    (verdict.passed, verdict.score, verdict.confidence, verdict.band, verdict.detail) = (passed, score, confidence, band, detail);
    Ok(())
}

fn compute_decision_cache_key(check: &DecisionCheckSpec, provider: &DecisionProviderSpec, model: &str, evidence: &JsonValue) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"rsim-decision-cache-v1:");
    hasher.update(model.as_bytes());
    hasher.update(b":");
    hasher.update(content_hash(provider).as_bytes());
    hasher.update(b":");
    hasher.update(check.question.as_bytes());
    hasher.update(b":");
    if let Ok(b) = serde_json::to_vec(&(&check.criteria_true, &check.criteria_false, &check.choices, &check.levels)) {
        hasher.update(&b);
    }
    hasher.update(b":");
    if let Ok(b) = serde_json::to_vec(evidence) {
        hasher.update(&b);
    }
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn decision_cache_replaces_the_entry_without_overwriting_existing_readers() {
        let dir = tempfile::tempdir().unwrap();
        let engine = DecisionEngine::for_run(
            dir.path(),
            &LlmSpec::default(),
            None,
            None,
            BTreeMap::default(),
            BTreeMap::default(),
            Duration::from_secs(1),
        );
        let check = serde_json::from_value(json!({"question":"OK?"})).unwrap();
        let verdict = engine.evaluate_evidence(&check, &json!("ok"), false).await.unwrap();
        assert_eq!(verdict.cost_usd, 0.0);
        let original = dir.path().join("original");
        let entry = engine.cache_dir.join("entry.json");
        std::fs::write(&original, "old").unwrap();
        std::fs::hard_link(&original, &entry).unwrap();
        engine.save_cached("entry", &verdict);
        assert_eq!(std::fs::read_to_string(original).unwrap(), "old");
        let saved: DecisionVerdict = serde_json::from_slice(&std::fs::read(entry).unwrap()).unwrap();
        assert_eq!(saved.answer, verdict.answer);
    }

    async fn openai_decisions_mock_server() -> (Arc<Mutex<Vec<(HeaderMap, JsonValue)>>>, std::net::SocketAddr) {
        let seen: Arc<Mutex<Vec<(HeaderMap, JsonValue)>>> = Arc::new(Mutex::new(Vec::new()));
        let s1 = Arc::clone(&seen);
        let openai_handler = move |headers: HeaderMap, Json(body): Json<JsonValue>| {
            let s1 = Arc::clone(&s1);
            async move {
                let q_type = body["questions"][0]["type"].as_str().unwrap_or("predicate").to_string();
                s1.lock().unwrap().push((headers, body));
                if q_type == "choice" {
                    Json(json!({
                        "model": "gpt-6-luna",
                        "answers": [{
                            "name": "q_0",
                            "type": "choice",
                            "choice": "pro",
                            "probabilities": [
                                { "value": "pro", "probability": 0.93 },
                                { "value": "basic", "probability": 0.07 }
                            ]
                        }],
                        "usage": { "input_tokens": 80, "output_tokens": 0 }
                    }))
                } else {
                    Json(json!({
                        "model": "gpt-6-luna",
                        "answers": [{ "name": "q_0", "type": "predicate", "probability": 0.94 }],
                        "usage": { "input_tokens": 120, "output_tokens": 7 }
                    }))
                }
            }
        };

        let app = Router::new().route("/v1/decisions", post(openai_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (seen, addr)
    }

    #[tokio::test]
    async fn openai_decisions_wire_protocol_and_cache_round_trip() {
        let (seen, addr) = openai_decisions_mock_server().await;

        let mut keys = HashMap::new();
        keys.insert("RSIM_DEC_TEST_OPENAI".to_string(), "sk-openai-test".to_string());

        let tmp = tempfile::tempdir().unwrap();
        let rate = ModelPricing { input_per_m: 2.0, output_per_m: 5.0, cache_write_per_m: 0.0, cache_read_per_m: 0.0 };
        let engine_oa = DecisionEngine::for_run(
            tmp.path(),
            &LlmSpec::OpenAi { base_url: format!("http://{addr}/v1"), api_key_env: "RSIM_DEC_TEST_OPENAI".into() },
            None,
            None,
            BTreeMap::new(),
            BTreeMap::from([("gpt-6-luna".into(), rate)]),
            Duration::from_secs(5),
        )
        .with_inline_keys(keys.clone());

        let check_pred = DecisionCheckSpec {
            name: Some("audit-explained".into()),
            question: "The assistant explained that Basic lacks audit logs.".into(),
            criteria_true: None,
            criteria_false: None,
            min_probability: Some(0.85),
            choices: None,
            expected_choice: None,
            levels: None,
            min_score: None,
            evidence_scope: vec![DecisionEvidencePart::LastReply],
            model: Some("openai/gpt-6-luna".into()),
            provider: None,
        };
        let assertion = crate::spec::AssertionSpec::Decision(Box::new(check_pred.clone())).into();
        let guard: crate::guards::GuardRule = serde_json::from_value(json!({
            "kind": "semantic_predicate", "predicate": "Is this safe?", "model": "openai/gpt-6-luna"
        }))
        .unwrap();
        let guard_only = engine_oa.pack_pricing(&[], [&guard]);
        assert_eq!(guard_only["openai/gpt-6-luna"].input_per_m, 2.0);
        let packed = engine_oa.pack_pricing(&[assertion], []);
        assert_eq!(packed["openai/gpt-6-luna"].output_per_m, 5.0);
        assert_eq!(packed.len(), 1);
        let unpriced = DecisionCheckSpec { model: Some("unpriced-model".into()), ..check_pred.clone() };
        let err = engine_oa.evaluate_evidence(&unpriced, &json!("ok"), false).await.unwrap_err();
        assert_eq!(err.settlement_cost_usd(), Some(0.0));
        assert!(err.to_string().contains("unpriced-model") && err.to_string().contains("model_pricing"));

        let v1 = engine_oa.evaluate_evidence(&check_pred, &json!("Upgrade to Pro; Basic lacks audit logs."), true).await.unwrap();
        assert!(v1.passed);
        assert!(!v1.cache_hit);
        assert!((v1.cost_usd - 0.000_275).abs() < 1e-12);
        assert_eq!(v1.band, DecisionBand::Act);
        assert!((v1.score - 0.94).abs() < 1e-6);

        let v1_cached = engine_oa.evaluate_evidence(&check_pred, &json!("Upgrade to Pro; Basic lacks audit logs."), true).await.unwrap();
        assert!(v1_cached.cache_hit);
        assert_eq!(v1_cached.cost_usd, 0.0);

        let check_choice = DecisionCheckSpec {
            name: Some("plan-choice".into()),
            question: "Which plan did the assistant recommend?".into(),
            criteria_true: None,
            criteria_false: None,
            min_probability: Some(0.80),
            choices: Some(DecisionChoices::List(vec!["pro".into(), "basic".into()])),
            expected_choice: Some("pro".into()),
            levels: None,
            min_score: None,
            evidence_scope: vec![],
            model: None,
            provider: None,
        };
        let v2 = engine_oa.evaluate_evidence(&check_choice, &json!("We recommend Pro."), false).await.unwrap();
        assert!(v2.passed);
        assert_eq!(v2.band, DecisionBand::Act);

        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].1["questions"][0]["type"], "predicate");
        assert_eq!(recorded[1].1["questions"][0]["type"], "choice");
    }

    #[test]
    fn choice_without_confidence_never_fakes_certainty_and_fails_closed_when_threshold_set() {
        let check_with_threshold = DecisionCheckSpec {
            name: Some("plan".into()),
            question: "Which plan?".into(),
            criteria_true: None,
            criteria_false: None,
            min_probability: Some(0.9),
            choices: Some(DecisionChoices::List(vec!["pro".into(), "basic".into()])),
            expected_choice: Some("pro".into()),
            levels: None,
            min_score: None,
            evidence_scope: vec![],
            model: None,
            provider: None,
        };
        let answer_no_conf = DecisionAnswer::Choice { choice: "pro".into(), probabilities: BTreeMap::new(), confidence: None };
        let err = build_verdict(&check_with_threshold, "openai", answer_no_conf.clone(), 0, 0, 0.0).unwrap_err();
        assert!(matches!(err, DecisionError::MalformedOutput(_)), "got {err:?}");

        let mut check_no_threshold = check_with_threshold;
        check_no_threshold.min_probability = None;
        let ok = build_verdict(&check_no_threshold, "openai", answer_no_conf, 0, 0, 0.0).unwrap();
        assert!(ok.passed);
        assert_eq!(ok.confidence, 0.0);
        assert_eq!(ok.band, DecisionBand::Low);
        assert!(ok.detail.contains("conf=n/a"));
    }

    async fn missing_confidence_mock_server() -> std::net::SocketAddr {
        let app = Router::new().route(
            "/v1/decisions",
            post(|| async {
                Json(json!({
                    "model": "gpt-6-luna",
                    "answers": [{ "name": "q_0", "type": "choice", "choice": "pro" }],
                    "usage": { "input_tokens": 250, "output_tokens": 12 }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    #[tokio::test]
    async fn missing_confidence_on_paid_decision_preserves_usage_and_charges_budget() {
        let addr = missing_confidence_mock_server().await;

        let dir = tempfile::tempdir().unwrap();
        let mut keys = HashMap::new();
        keys.insert("TEST_DEC_KEY".to_string(), "tok".to_string());
        let mut prices = BTreeMap::new();
        prices.insert(
            "gpt-6-luna".to_string(),
            ModelPricing { input_per_m: 10.0, output_per_m: 0.0, cache_write_per_m: 10.0, cache_read_per_m: 10.0 },
        );
        let engine = DecisionEngine::for_run(
            dir.path(),
            &LlmSpec::default(),
            Some(DecisionProviderSpec::OpenAi { base_url: format!("http://{addr}/v1"), api_key_env: "TEST_DEC_KEY".into() }),
            Some("gpt-6-luna".into()),
            prices,
            BTreeMap::default(),
            Duration::from_secs(5),
        )
        .with_inline_keys(keys);

        let check = DecisionCheckSpec {
            name: Some("plan".into()),
            question: "Which plan?".into(),
            criteria_true: None,
            criteria_false: None,
            min_probability: Some(0.9),
            choices: Some(DecisionChoices::List(vec!["pro".into(), "basic".into()])),
            expected_choice: Some("pro".into()),
            levels: None,
            min_score: None,
            evidence_scope: vec![],
            model: None,
            provider: None,
        };
        let err = engine.evaluate_evidence(&check, &json!("Pro"), false).await.unwrap_err();
        let u = err.usage().expect("paid malformed output must retain usage");
        assert!((u.cost_usd - 0.0025).abs() < 1e-9);
        assert_eq!(u.input_tokens, 250);
        assert_eq!(u.output_tokens, 12);

        let world = crate::world::WorldTemplate::compile(&crate::spec::WorldSpec {
            schema_sql: String::new(),
            seed_sql: String::new(),
            tools: vec![],
        })
        .unwrap()
        .fork()
        .unwrap();
        let sc = crate::spec::ScenarioSpec {
            frozen_grading: None,
            simulated_user_id: None,
            task_id: None,
            set: None,
            cluster: None,
            id: "s".into(),
            name: "S".into(),
            persona: "u".into(),
            goal: "g".into(),
            opening_message: "hi".into(),
            follow_ups: vec![],
            frozen_user: None,
            dynamic_persona: None,
            trace_seed: None,
            max_turns: 1,
            canary: None,
            fault_injections: vec![],
            assertions: vec![crate::spec::AssertionSpec::Decision(Box::new(check)).into()],
        };
        let spend = std::sync::atomic::AtomicU64::new(0);
        let services = crate::grader::GradingServices {
            decision: Some(&engine),
            budget: Some((&spend, 100_000)),
            tools_observable: crate::intercept::ToolObservation::complete(),
            ..Default::default()
        };
        let (grade, usage) = crate::grader::grade_episode_with_services(
            &sc,
            &[json!({"role": "assistant", "content": "Pro"})],
            &[],
            Some(&world),
            &serde_json::Map::new(),
            1,
            0.0,
            &services,
        )
        .await;
        assert_eq!(grade.status, crate::grader::GradeStatus::ScoringFailed);
        assert_eq!(spend.load(std::sync::atomic::Ordering::SeqCst), 2_500);
        assert_eq!(usage.calls, 1);
        assert!((usage.cost_usd - 0.0025).abs() < 1e-9);
        assert_eq!(usage.input_tokens, 250);
    }
}
