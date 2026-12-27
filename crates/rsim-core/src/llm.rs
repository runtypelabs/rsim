use crate::budget::millions;
use crate::json::JsonExt;
use crate::mutate::WireProtocol;
use crate::rate_limit::{ProviderRateLimiter, RateLimitTelemetry};
use crate::spec::{DEFAULT_LLM_TIMEOUT_SECS, LlmSpec, MockRule};
use crate::sse::{StreamedReply, streamed_request};
use crate::sync::LockExt;
use crate::warm::PrefixReady;
use anyhow::{Context, Result, anyhow};
use futures::StreamExt;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPricing {
    #[serde(deserialize_with = "crate::spec::nonnegative_finite")]
    pub input_per_m: f64,
    #[serde(deserialize_with = "crate::spec::nonnegative_finite")]
    pub output_per_m: f64,
    #[serde(deserialize_with = "crate::spec::nonnegative_finite")]
    pub cache_write_per_m: f64,
    #[serde(deserialize_with = "crate::spec::nonnegative_finite")]
    pub cache_read_per_m: f64,
}

impl ModelPricing {
    const GENERIC_ESTIMATE: Self = Self { input_per_m: 3.0, output_per_m: 15.0, cache_write_per_m: 3.75, cache_read_per_m: 0.30 };

    fn for_model(model: &str, prompt_tokens: u64) -> Option<Self> {
        let (input_per_m, output_per_m, cache_write_per_m, cache_read_per_m) = match model {
            "claude-opus-5-5"
            | "anthropic:claude-opus-5-5"
            | "anthropic/claude-opus-5-5"
            | "claude-opus-5.5"
            | "anthropic/claude-opus-5.5"
            | "vercel:anthropic/claude-opus-5.5" => (4.0, 20.0, 5.0, 0.2),
            "claude-haiku-5-5"
            | "anthropic:claude-haiku-5-5"
            | "anthropic/claude-haiku-5-5"
            | "claude-haiku-5.5"
            | "anthropic/claude-haiku-5.5"
            | "vercel:anthropic/claude-haiku-5.5" => {
                if prompt_tokens > 100_000 {
                    (0.5, 2.5, 0.625, 0.05)
                } else {
                    (0.1, 0.5, 0.125, 0.01)
                }
            }
            "claude-sonnet-5-5"
            | "anthropic:claude-sonnet-5-5"
            | "anthropic/claude-sonnet-5-5"
            | "claude-sonnet-5.5"
            | "anthropic/claude-sonnet-5.5"
            | "vercel:anthropic/claude-sonnet-5.5" => (2.0, 10.0, 2.5, 0.1),
            "claude-opus-4" | "claude-opus-4-20250514" => (15.0, 75.0, 18.75, 1.5),
            "claude-haiku-4" | "claude-3-5-haiku-latest" | "claude-3-5-haiku-20241022" => (0.8, 4.0, 1.0, 0.08),
            "gpt-4o" => (2.5, 10.0, 2.5, 1.25),
            "gpt-4o-mini" => (0.15, 0.6, 0.15, 0.075),
            "gemini-2.5-flash" => (0.3, 2.5, 0.3, 0.03),
            "@cf/meta/llama-3.3-70b-instruct-fp8-fast" => (0.293, 2.253, 0.293, 0.293),
            "z-ai/glm-5.3" | "glm-5.3" | "@cf/zai-org/glm-5.3" => (0.6, 2.2, 0.6, 0.12),
            "z-ai/glm-5.2" | "glm-5.2" | "@cf/zai-org/glm-5.2" => (0.5, 1.8, 0.5, 0.1),
            "z-ai/glm-4.7" | "glm-4.7" | "@cf/zai-org/glm-4.7-flash" => (0.3, 1.2, 0.3, 0.06),
            "claude-sonnet-4" | "claude-sonnet-4-20250514" => (3.0, 15.0, 3.75, 0.3),
            _ => return None,
        };
        Some(Self { input_per_m, output_per_m, cache_write_per_m, cache_read_per_m })
    }

    #[must_use]
    pub fn resolve(overrides: &BTreeMap<String, Self>, model: &str, prompt_tokens: u64) -> Option<Self> {
        overrides.get(model).copied().or_else(|| Self::for_model(model, prompt_tokens))
    }

    /// Prices usage a target reported for model calls that did not pass through rsim, with the
    /// same rates as intercepted calls.
    #[must_use]
    pub fn reported_cost_microdollars(overrides: &BTreeMap<String, Self>, usage: &crate::target::ReportedUsage) -> u64 {
        let cached = usage.cache_read_tokens.saturating_add(usage.cache_write_tokens);
        let uncached = usage.input_tokens.saturating_sub(cached);
        Self::resolve(overrides, &usage.model, usage.input_tokens.max(cached)).unwrap_or(Self::GENERIC_ESTIMATE).cost_microdollars(
            uncached,
            usage.cache_write_tokens,
            usage.cache_read_tokens,
            usage.output_tokens,
        )
    }

    #[must_use]
    pub fn cost_microdollars(&self, uncached_input: u64, cache_write: u64, cache_read: u64, output: u64) -> u64 {
        let usd = millions(uncached_input) * self.input_per_m
            + millions(cache_write) * self.cache_write_per_m
            + millions(cache_read) * self.cache_read_per_m
            + millions(output) * self.output_per_m;
        crate::spec::budget_microusd(usd)
    }
}

/// Reads per-model rates from a TOML or JSON file: model ID to rates, at the top level or under `model_pricing`.
pub fn load_model_pricing_file(path: &std::path::Path) -> Result<BTreeMap<String, ModelPricing>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read model pricing file {}", path.display()))?;
    let value: JsonValue = if path.extension().is_some_and(|e| e == "json") {
        serde_json::from_str(&text)?
    } else {
        serde_json::to_value(toml::from_str::<toml::Value>(&text)?)?
    };
    let table = value.get("model_pricing").cloned().unwrap_or(value);
    serde_json::from_value(table).with_context(|| format!("invalid model pricing in {}", path.display()))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LlmUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_microdollars: u64,
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub body: JsonValue,
    pub usage: LlmUsage,
    pub latency_ms: u64,
    pub rate_limited: bool,
    pub retry_after_ms: Option<u64>,
    pub retries: u32,
    pub backoff_ms: u64,
    pub resolved_model: Option<String>,
}

impl LlmUsage {
    pub(crate) fn cache_read_ratio(&self) -> f64 {
        if self.input_tokens > 0 { self.cache_read_tokens as f64 / self.input_tokens as f64 } else { 0.0 }
    }

    /// Adds the tokens and cost of another call.
    pub(crate) fn absorb(&mut self, other: &LlmUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(other.cache_write_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(other.cache_read_tokens);
        self.cost_microdollars = self.cost_microdollars.saturating_add(other.cost_microdollars);
    }
}

impl LlmResponse {
    fn ok(body: JsonValue, usage: LlmUsage, start: Instant) -> Self {
        let latency_ms = crate::wire::duration_ms(start.elapsed());
        let resolved_model = reported_model(&body);
        Self { body, usage, latency_ms, rate_limited: false, retry_after_ms: None, retries: 0, backoff_ms: 0, resolved_model }
    }

    fn rate_limited(body: JsonValue, retry_after_ms: u64, start: Instant) -> Self {
        Self {
            rate_limited: true,
            retry_after_ms: Some(retry_after_ms),
            resolved_model: None,
            ..Self::ok(body, LlmUsage::default(), start)
        }
    }
}

pub(crate) fn reported_model(body: &JsonValue) -> Option<String> {
    body.get("model").and_then(JsonValue::as_str).map(str::trim).filter(|model| !model.is_empty()).map(str::to_owned)
}

/// Episode error text for an upstream LLM request that hit `llm_timeout_secs`.
#[must_use]
pub fn llm_timeout_message(what: &str, limit: Duration) -> String {
    format!(
        "llm_timeout: upstream {what} request did not finish within {}s (llm_timeout_secs); raise it with --llm-timeout-secs on `rsim run` or `rsim fork`, or llm_timeout_secs in the run spec",
        limit.as_secs()
    )
}

/// Shared KV prompt-cache table simulating real provider prefix caching (5-minute TTL).
#[derive(Default)]
pub struct PromptCacheTable {
    entries: Mutex<HashMap<String, Instant>>,
}

debug_fields!(PromptCacheTable);

impl PromptCacheTable {
    pub fn lookup_or_warm(&self, prefix_hash: &str) -> bool {
        let now = Instant::now();
        let ttl = Duration::from_secs(300);
        let mut map = self.entries.locked();
        if let Some(inserted) = map.get(prefix_hash)
            && now.duration_since(*inserted) < ttl
        {
            return true; // Cache HIT
        }
        map.insert(prefix_hash.to_string(), now);
        false // Cache MISS -> Cache WRITE
    }

    pub fn len(&self) -> usize {
        self.entries.locked().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.locked().is_empty()
    }
}

#[derive(Debug)]
pub(crate) struct UnsentRequest(pub String);

impl std::fmt::Display for UnsentRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnsentRequest {}

pub(crate) const REFUSED_REDIRECT: &str = "the provider redirected too often or to another origin, which must not receive the API key";

pub(crate) fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same_origin = attempt.previous().last().is_some_and(|from| from.origin() == attempt.url().origin());
        if same_origin && attempt.previous().len() <= 10 { attempt.follow() } else { attempt.error(REFUSED_REDIRECT) }
    })
}

pub(crate) fn known_unsent(error: &anyhow::Error) -> bool {
    error.is::<UnsentRequest>() || error.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_builder)
}

pub struct LlmBackend {
    pub(crate) run_budget: crate::budget::RunBudgetSignal,
    pub(crate) inference: Option<Arc<crate::inference::InferenceClient>>,
    spec: LlmSpec,
    model_pricing: BTreeMap<String, ModelPricing>,
    catalog_pricing: BTreeMap<String, ModelPricing>,
    unpriced_models: Mutex<BTreeSet<String>>,
    http: reqwest::Client,
    pub kv_cache: Arc<PromptCacheTable>,
    pub rate_limiter: Arc<ProviderRateLimiter>,
    inline_keys: HashMap<String, String>,
    allow_key_fallbacks: bool,
    sim_rpm_window: Mutex<(Instant, u64)>,
    request_timeout: Duration,
    pub(crate) retry_timeouts: bool,
    pub(crate) judge_inference: Option<Arc<crate::inference::InferenceClient>>,
}

debug_fields!(LlmBackend, allow_key_fallbacks);

impl LlmBackend {
    #[must_use]
    pub fn new(spec: LlmSpec) -> Self {
        Self::with_keys(spec, HashMap::new())
    }

    #[must_use]
    pub fn with_keys(spec: LlmSpec, inline_keys: HashMap<String, String>) -> Self {
        Self::with_keys_and_timeout(spec, inline_keys, Duration::from_secs(DEFAULT_LLM_TIMEOUT_SECS))
    }

    #[must_use]
    pub fn with_keys_and_timeout(spec: LlmSpec, inline_keys: HashMap<String, String>, request_timeout: Duration) -> Self {
        Self {
            run_budget: crate::budget::RunBudgetSignal::default(),
            inference: None,
            spec,
            model_pricing: BTreeMap::new(),
            catalog_pricing: BTreeMap::new(),
            unpriced_models: Mutex::new(BTreeSet::new()),
            http: reqwest::Client::builder()
                .pool_max_idle_per_host(128)
                .timeout(request_timeout)
                .redirect(same_origin_redirects())
                .build()
                .expect("reqwest client"),
            request_timeout,
            retry_timeouts: true,
            judge_inference: None,
            kv_cache: Arc::new(PromptCacheTable::default()),
            rate_limiter: ProviderRateLimiter::new(),
            inline_keys,
            allow_key_fallbacks: true,
            sim_rpm_window: Mutex::new((Instant::now(), 0)),
        }
    }

    /// Wraps a failed upstream request, naming the limit when it was a timeout so the episode
    /// error says how to raise it instead of a generic transport failure.
    fn upstream_error(&self, err: reqwest::Error, what: &str) -> anyhow::Error {
        if err.is_timeout() {
            anyhow!(llm_timeout_message(what, self.request_timeout))
        } else if err.is_redirect() {
            anyhow::Error::new(err).context(format!("upstream {what} request failed: {REFUSED_REDIRECT}"))
        } else {
            anyhow::Error::new(err).context(format!("upstream {what} request failed"))
        }
    }

    fn parse_upstream_json_error(&self, err: reqwest::Error, provider: &str) -> anyhow::Error {
        if err.is_timeout() {
            anyhow!(llm_timeout_message(provider, self.request_timeout))
        } else {
            anyhow::Error::new(err).context(format!("parse upstream {provider} JSON"))
        }
    }

    #[must_use]
    pub fn with_model_pricing(mut self, overrides: BTreeMap<String, ModelPricing>) -> Self {
        self.model_pricing = overrides;
        self
    }

    #[must_use]
    pub fn with_catalog_pricing(mut self, catalog: BTreeMap<String, ModelPricing>) -> Self {
        self.catalog_pricing = catalog;
        self
    }

    pub fn model_pricing(&self) -> &BTreeMap<String, ModelPricing> {
        &self.model_pricing
    }

    fn price(&self, model: &str, prompt_tokens: u64) -> ModelPricing {
        self.model_pricing
            .get(model)
            .copied()
            .or_else(|| crate::pricing::lookup_catalog_pricing(&self.catalog_pricing, model))
            .or_else(|| ModelPricing::resolve(&self.model_pricing, model, prompt_tokens))
            .unwrap_or_else(|| {
                if self.unpriced_models.locked().insert(model.to_string()) {
                    eprintln!(
                        "rsim: no pricing entry for model {model:?}; using the generic rate. Configure [model_pricing] or --pricing-file for accurate costs."
                    );
                }
                ModelPricing::GENERIC_ESTIMATE
            })
    }

    #[must_use]
    pub fn dedicated_judge(
        mut spec: LlmSpec,
        prices: BTreeMap<String, ModelPricing>,
        catalog_prices: BTreeMap<String, ModelPricing>,
        timeout: Duration,
    ) -> Self {
        if let LlmSpec::Google { model_override, .. } | LlmSpec::CloudflareAi { model_override, .. } = &mut spec {
            *model_override = None;
        }
        let mut backend =
            Self::with_keys_and_timeout(spec, HashMap::new(), timeout).with_model_pricing(prices).with_catalog_pricing(catalog_prices);
        backend.allow_key_fallbacks = false;
        backend
    }

    fn cost(&self, model: &str, uncached: u64, written: u64, cached: u64, output: u64) -> u64 {
        let prompt_tokens = uncached.saturating_add(written).saturating_add(cached);
        self.price(model, prompt_tokens).cost_microdollars(uncached, written, cached, output)
    }

    /// Model IDs that were billed at the generic rate because nothing priced them.
    pub fn unpriced_models(&self) -> Vec<String> {
        self.unpriced_models.locked().iter().cloned().collect()
    }

    /// Usage and cost of a complete reply in the given wire protocol, billed for `model`.
    pub fn meter(&self, protocol: WireProtocol, model: &str, reply: &JsonValue) -> LlmUsage {
        self.meter_billed(protocol, model, reply, None)
    }

    /// `billed` is the cost a gateway already charged, which replaces rsim's own estimate.
    fn meter_billed(&self, protocol: WireProtocol, model: &str, reply: &JsonValue, billed: Option<u64>) -> LlmUsage {
        let count = |path: &str| reply.pointer(path).and_then(JsonValue::as_u64).unwrap_or(0);
        let (input_tokens, output_tokens, cache_write_tokens, cache_read_tokens, uncached) = match protocol {
            WireProtocol::AnthropicMessages => {
                let (uncached, written, read) =
                    (count("/usage/input_tokens"), count("/usage/cache_creation_input_tokens"), count("/usage/cache_read_input_tokens"));
                (uncached.saturating_add(written).saturating_add(read), count("/usage/output_tokens"), written, read, uncached)
            }
            WireProtocol::OpenAiChat => {
                let (prompt, read) = (count("/usage/prompt_tokens"), count("/usage/prompt_tokens_details/cached_tokens"));
                (prompt, count("/usage/completion_tokens"), 0, read, prompt.saturating_sub(read))
            }
            WireProtocol::OpenAiResponses => {
                let (input, read) = (count("/usage/input_tokens"), count("/usage/input_tokens_details/cached_tokens"));
                (input, count("/usage/output_tokens"), 0, read, input.saturating_sub(read))
            }
        };
        LlmUsage {
            input_tokens,
            output_tokens,
            cache_write_tokens,
            cache_read_tokens,
            cost_microdollars: billed.unwrap_or_else(|| self.cost(model, uncached, cache_write_tokens, cache_read_tokens, output_tokens)),
        }
    }

    pub fn rate_limit_telemetry(&self) -> RateLimitTelemetry {
        self.rate_limiter.telemetry()
    }

    fn resolve_key(&self, primary_env: &str, fallbacks: &[&str]) -> Result<String> {
        let fallbacks = if self.allow_key_fallbacks { fallbacks } else { &[] };
        std::iter::once(&primary_env)
            .chain(fallbacks)
            .find_map(|name| {
                let inline = self.inline_keys.get(*name).filter(|v| !v.is_empty()).cloned();
                inline.or_else(|| std::env::var(name).ok().filter(|v| !v.is_empty()))
            })
            .ok_or_else(|| UnsentRequest(format!("missing provider credential: set {primary_env} (or {fallbacks:?})")).into())
    }

    pub(crate) async fn reserved_chat(&self, body: &JsonValue, hold: Option<&crate::budget::ModelHolds<'_>>) -> Result<LlmResponse> {
        let Some(limit) = hold.and_then(crate::budget::ModelHolds::episode_limit) else {
            return self.chat_completions(body, 0).await;
        };
        let client = self.inference.as_ref().ok_or_else(|| UnsentRequest("missing reserved model transport".into()))?;
        Ok(client.send(crate::inference::Route::Chat, body, Some(limit)).await?)
    }

    pub async fn chat_completions(&self, body: &JsonValue, seed: u64) -> Result<LlmResponse> {
        self.chat(body, seed, None).await
    }

    pub(crate) async fn forward(
        &self,
        protocol: WireProtocol,
        body: &JsonValue,
        seed: u64,
        ready: Option<&PrefixReady>,
    ) -> Result<LlmResponse> {
        match protocol {
            WireProtocol::OpenAiChat => self.chat(body, seed, ready).await,
            WireProtocol::OpenAiResponses => self.responses(body, seed, ready).await,
            WireProtocol::AnthropicMessages => self.messages(body, seed, ready).await,
        }
    }

    async fn chat(&self, body: &JsonValue, seed: u64, ready: Option<&PrefixReady>) -> Result<LlmResponse> {
        if let Some(client) = &self.inference {
            return Ok(client.send(crate::inference::Route::Chat, body, None).await?);
        }
        match &self.spec {
            LlmSpec::Mock { base_latency_ms, jitter_ms, rate_limit_rpm, rules, .. } => {
                self.mock_completion(body, seed, *base_latency_ms, *jitter_ms, *rate_limit_rpm, rules).await
            }
            LlmSpec::OpenAi { base_url, api_key_env } => self.forward_openai(body, base_url, api_key_env, ready).await,
            LlmSpec::Anthropic { base_url, api_key_env } => {
                // Cross-provider translation: OpenAI Chat request -> Anthropic Messages -> OpenAI Chat response
                let anth_req = openai_chat_to_anthropic_req(body);
                let anth_resp = self.forward_anthropic(&anth_req, base_url, api_key_env, ready).await?;
                if anth_resp.rate_limited {
                    return Ok(anth_resp);
                }
                let openai_body = anthropic_resp_to_openai_chat(&anth_resp.body);
                Ok(LlmResponse { body: openai_body, ..anth_resp })
            }
            LlmSpec::Google { base_url, api_key_env, model_override } => {
                let mut patched = compatible_chat_body(body, GOOGLE_MODEL_PREFIX, model_override.as_deref());
                for msg in patched.get_mut("messages").and_then(|v| v.as_array_mut()).into_iter().flatten() {
                    for tc in msg.get_mut("tool_calls").and_then(|v| v.as_array_mut()).into_iter().flatten() {
                        if tc.pointer("/extra_content/google/thought_signature").is_none() && tc.is_object() {
                            tc["extra_content"] = json!({ "google": { "thought_signature": "skip_thought_signature_validator" } });
                        }
                    }
                }
                let api_key = self.resolve_key(api_key_env, &["PLATFORM_GOOGLE_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"])?;
                self.forward_openai_with_key(&patched, base_url, (&api_key, "google"), ready).await
            }
            LlmSpec::CloudflareAi { account_id_env, api_token_env, model_override } => {
                let acct = self.resolve_key(account_id_env, &["CF_ACCOUNT_ID", "CLOUDFLARE_ACCOUNT_ID"])?;
                let tok = self.resolve_key(api_token_env, &["CLOUDFLARE_API_TOKEN", "CF_AI_GATEWAY_TOKEN"])?;
                let base_url = format!("https://api.cloudflare.com/client/v4/accounts/{acct}/ai/v1");
                let patched = compatible_chat_body(body, CLOUDFLARE_MODEL_PREFIX, model_override.as_deref());
                self.forward_openai_with_key(&patched, &base_url, (&tok, "cloudflare_ai"), ready).await
            }
        }
    }

    pub fn default_model_id(&self) -> &'static str {
        self.spec.default_model_id()
    }

    pub fn is_live(&self) -> bool {
        !matches!(self.spec, LlmSpec::Mock { .. })
    }

    pub fn spec(&self) -> &LlmSpec {
        &self.spec
    }

    /// Native Anthropic Messages API handler (`/v1/messages`), supporting live Anthropic
    /// passthrough and deterministic offline simulation.
    pub async fn anthropic_messages(&self, body: &JsonValue, seed: u64) -> Result<LlmResponse> {
        self.messages(body, seed, None).await
    }

    async fn messages(&self, body: &JsonValue, seed: u64, ready: Option<&PrefixReady>) -> Result<LlmResponse> {
        if let LlmSpec::Anthropic { base_url, api_key_env } = &self.spec {
            self.forward_anthropic(body, base_url, api_key_env, ready).await
        } else {
            let oai_req = anthropic_req_to_openai_chat(body);
            let oai_resp = self.chat(&oai_req, seed, ready).await?;
            if oai_resp.rate_limited {
                return Ok(oai_resp);
            }
            Ok(LlmResponse { body: openai_chat_resp_to_anthropic(&oai_resp.body), ..oai_resp })
        }
    }

    /// Native `OpenAI` Responses API handler (`/v1/responses`).
    pub async fn openai_responses(&self, body: &JsonValue, seed: u64) -> Result<LlmResponse> {
        self.responses(body, seed, None).await
    }

    async fn responses(&self, body: &JsonValue, seed: u64, ready: Option<&PrefixReady>) -> Result<LlmResponse> {
        if let Some(client) = &self.inference {
            return Ok(client.send(crate::inference::Route::Responses, body, None).await?);
        }
        let LlmSpec::OpenAi { base_url, api_key_env } = &self.spec else {
            let chat_resp = self.chat(&responses_req_to_openai_chat(body), seed, ready).await?;
            if chat_resp.rate_limited {
                return Ok(chat_resp);
            }
            let resp_body = openai_chat_resp_to_responses(&chat_resp, body, seed);
            return Ok(LlmResponse { body: resp_body, ..chat_resp });
        };
        let start = Instant::now();
        let api_key = self
            .resolve_key(api_key_env, &[])
            .with_context(|| format!("API key {api_key_env} must be supplied or set in env for OpenAI Responses backend"))?;
        let url = format!("{}/responses", base_url.trim_end_matches('/'));
        let Some((resp, retries, backoff_ms)) = self
            .send_with_retries(
                |body| self.http.post(&url).bearer_auth(&api_key).json(body),
                (WireProtocol::OpenAiResponses, body, ready),
                "OpenAI Responses",
                "upstream HTTP",
            )
            .await?
        else {
            return Ok(LlmResponse::rate_limited(json!({"error": {"message": "upstream rate limit"}}), 1000, start));
        };
        let usage = self.meter(WireProtocol::OpenAiResponses, body.text("model").unwrap_or("gpt-4o"), &resp);
        Ok(LlmResponse { retries, backoff_ms, ..LlmResponse::ok(resp, usage, start) })
    }

    async fn forward_anthropic(
        &self,
        body: &JsonValue,
        base_url: &str,
        api_key_env: &str,
        ready: Option<&PrefixReady>,
    ) -> Result<LlmResponse> {
        let start = Instant::now();
        let api_key = self
            .resolve_key(api_key_env, &[])
            .with_context(|| format!("env var {api_key_env} must be set when using live Anthropic backend"))?;
        let url = format!("{}/v1/messages", base_url.trim_end_matches('/'));
        let Some((resp, retries, backoff_ms)) = self
            .send_with_retries(
                |body| self.http.post(&url).header("x-api-key", &api_key).header("anthropic-version", "2023-06-01").json(body),
                (WireProtocol::AnthropicMessages, body, ready),
                "Anthropic",
                "upstream Anthropic HTTP",
            )
            .await?
        else {
            let error = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "upstream rate limit"}});
            return Ok(LlmResponse::rate_limited(error, 1000, start));
        };
        let usage = self.meter(WireProtocol::AnthropicMessages, body.text("model").unwrap_or("claude-sonnet-4"), &resp);
        Ok(LlmResponse { retries, backoff_ms, ..LlmResponse::ok(resp, usage, start) })
    }

    async fn send_with_retries(
        &self,
        make_request: impl Fn(&JsonValue) -> reqwest::RequestBuilder,
        (protocol, body, ready): (WireProtocol, &JsonValue, Option<&PrefixReady>),
        provider: &str,
        http_error: &str,
    ) -> Result<Option<(JsonValue, u32, u64)>> {
        let mut retries: u32 = 0;
        let mut backoff_ms: u64 = 0;
        let mut streamed = ready.map(|_| streamed_request(protocol, body));
        for attempt in 0..3usize {
            let resp = match make_request(streamed.as_ref().unwrap_or(body)).send().await {
                Ok(resp) => resp,
                Err(err) if self.retry_timeouts && (err.is_timeout() || err.is_connect()) && attempt < 2 => {
                    let retry_in = Duration::from_millis(250 << attempt);
                    retries = retries.saturating_add(1);
                    backoff_ms = backoff_ms.saturating_add(crate::wire::duration_ms(retry_in));
                    tokio::time::sleep(retry_in).await;
                    continue;
                }
                Err(err) => return Err(self.upstream_error(err, provider)),
            };
            let status = resp.status();
            if status.as_u16() == 429 {
                return Ok(None);
            }
            if rejects_streaming(status) && attempt < 2 && streamed.take().is_some() {
                retries = retries.saturating_add(1);
                continue;
            }
            if !status.is_success() {
                let txt = match resp.text().await {
                    Ok(body) => body,
                    Err(err) if err.is_timeout() => {
                        if self.retry_timeouts && attempt < 2 {
                            let retry_in = Duration::from_millis(250 << attempt);
                            retries = retries.saturating_add(1);
                            backoff_ms = backoff_ms.saturating_add(crate::wire::duration_ms(retry_in));
                            tokio::time::sleep(retry_in).await;
                            continue;
                        }
                        return Err(anyhow!(llm_timeout_message(provider, self.request_timeout)));
                    }
                    Err(_) => String::new(),
                };
                let retryable = matches!(status.as_u16(), 502..=504) && is_transient_upstream_overload(status.as_u16(), &txt);
                if attempt < 2 && retryable {
                    let retry_in = Duration::from_millis(250 << attempt);
                    retries = retries.saturating_add(1);
                    backoff_ms = backoff_ms.saturating_add(crate::wire::duration_ms(retry_in));
                    tokio::time::sleep(retry_in).await;
                    continue;
                }
                return Err(anyhow!("{http_error} {status}: {txt}"));
            }
            match read_reply(resp, protocol, ready).await {
                Ok(Ok(json)) => return Ok(Some((json, retries, backoff_ms))),
                Ok(Err(reason)) => return Err(anyhow!("{http_error} stream: {reason}")),
                Err(err) if self.retry_timeouts && err.is_timeout() && attempt < 2 => {
                    let retry_in = Duration::from_millis(250 << attempt);
                    retries = retries.saturating_add(1);
                    backoff_ms = backoff_ms.saturating_add(crate::wire::duration_ms(retry_in));
                    tokio::time::sleep(retry_in).await;
                    continue;
                }
                Err(err) => return Err(self.parse_upstream_json_error(err, provider)),
            }
        }
        Err(anyhow!("no response from {provider}"))
    }

    async fn forward_openai(
        &self,
        body: &JsonValue,
        base_url: &str,
        api_key_env: &str,
        ready: Option<&PrefixReady>,
    ) -> Result<LlmResponse> {
        let api_key = self.resolve_key(api_key_env, &["PLATFORM_OPENAI_KEY", "OPENAI_API_KEY"])?;
        self.forward_openai_with_key(body, base_url, (&api_key, "openai"), ready).await
    }

    async fn forward_openai_with_key(
        &self,
        body: &JsonValue,
        base_url: &str,
        (api_key, provider_tag): (&str, &str),
        ready: Option<&PrefixReady>,
    ) -> Result<LlmResponse> {
        let start = Instant::now();
        let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let model = body.text("model").unwrap_or("gpt-4o");
        let bucket_key = format!("{provider_tag}:{model}");

        let mut retries: u32 = 0;
        let mut backoff_ms: u64 = 0;
        let mut transport_retries: usize = 0;
        let mut streamed = ready.map(|_| streamed_request(WireProtocol::OpenAiChat, body));
        for attempt in 0..6usize {
            let permit = self.rate_limiter.acquire(&bucket_key).await;
            let resp = match self.http.post(&url).bearer_auth(api_key).json(streamed.as_ref().unwrap_or(body)).send().await {
                Ok(resp) => resp,
                Err(err) if self.retry_timeouts && (err.is_timeout() || err.is_connect()) && transport_retries < 2 && attempt < 5 => {
                    let retry_in = Duration::from_millis(250 << transport_retries);
                    transport_retries += 1;
                    retries = retries.saturating_add(1);
                    backoff_ms = backoff_ms.saturating_add(crate::wire::duration_ms(retry_in));
                    drop(permit);
                    tokio::time::sleep(retry_in).await;
                    continue;
                }
                Err(err) => return Err(self.upstream_error(err, provider_tag)),
            };
            let status = resp.status();
            let headers = resp.headers().clone();
            if rejects_streaming(status) && attempt < 5 && streamed.take().is_some() {
                retries = retries.saturating_add(1);
                continue;
            }

            let retry_in = if matches!(status.as_u16(), 429 | 529) {
                let dur = self.rate_limiter.on_rate_limit(&bucket_key, attempt, &headers);
                if attempt == 5 {
                    let error = json!({"error": {"message": "upstream rate limit after AIMD retries"}});
                    let limited = LlmResponse::rate_limited(error, crate::wire::duration_ms(dur), start);
                    return Ok(LlmResponse { retries, backoff_ms, ..limited });
                }
                dur
            } else if !status.is_success() {
                let txt = match resp.text().await {
                    Ok(body) => body,
                    Err(err) if err.is_timeout() => {
                        if self.retry_timeouts && transport_retries < 2 && attempt < 5 {
                            let retry_in = Duration::from_millis(250 << transport_retries);
                            transport_retries += 1;
                            retries = retries.saturating_add(1);
                            backoff_ms = backoff_ms.saturating_add(crate::wire::duration_ms(retry_in));
                            drop(permit);
                            tokio::time::sleep(retry_in).await;
                            continue;
                        }
                        return Err(anyhow!(llm_timeout_message(provider_tag, self.request_timeout)));
                    }
                    Err(_) => String::new(),
                };
                let retryable = matches!(status.as_u16(), 502..=504) && is_transient_upstream_overload(status.as_u16(), &txt);
                if attempt >= 3 || !retryable {
                    return Err(anyhow!("upstream {provider_tag} HTTP {status}: {txt}"));
                }
                self.rate_limiter.on_rate_limit(&bucket_key, attempt, &headers)
            } else {
                let parsed = match read_reply(resp, WireProtocol::OpenAiChat, ready).await {
                    Ok(Ok(parsed)) => parsed,
                    Ok(Err(reason)) => return Err(anyhow!("upstream {provider_tag} stream: {reason}")),
                    Err(err) if self.retry_timeouts && err.is_timeout() && transport_retries < 2 && attempt < 5 => {
                        let retry_in = Duration::from_millis(250 << transport_retries);
                        transport_retries += 1;
                        retries = retries.saturating_add(1);
                        backoff_ms = backoff_ms.saturating_add(crate::wire::duration_ms(retry_in));
                        drop(permit);
                        tokio::time::sleep(retry_in).await;
                        continue;
                    }
                    Err(err) => return Err(self.parse_upstream_json_error(err, provider_tag)),
                };
                self.rate_limiter.on_success(&bucket_key, &headers);
                let billed = headers.get("x-runtype-cost-microusd").and_then(|v| v.to_str().ok()).and_then(|raw| raw.trim().parse().ok());
                let usage = self.meter_billed(WireProtocol::OpenAiChat, model, &parsed, billed);
                if (usage.input_tokens == 0 || usage.output_tokens == 0) && std::env::var("RSIM_REQUIRE_CHAT_USAGE").as_deref() == Ok("1") {
                    return Err(anyhow!("expected positive usage.prompt_tokens and usage.completion_tokens on every chat reply"));
                }
                return Ok(LlmResponse { retries, backoff_ms, ..LlmResponse::ok(parsed, usage, start) });
            };
            retries = retries.saturating_add(1);
            backoff_ms = backoff_ms.saturating_add(crate::wire::duration_ms(retry_in));
            drop(permit);
            tokio::time::sleep(retry_in).await;
        }
        Err(anyhow!("no response from {provider_tag}"))
    }

    pub(crate) fn restore_mock_prefix(&self, protocol: crate::spec::NativeClientProtocol, body: &JsonValue) {
        use crate::spec::NativeClientProtocol;
        let chat = match protocol {
            NativeClientProtocol::OpenAiChat => body,
            NativeClientProtocol::OpenAiResponses => &responses_req_to_openai_chat(body),
            NativeClientProtocol::AnthropicMessages => &anthropic_req_to_openai_chat(body),
        };
        let key = mock_prefix_hash(chat.text("model").unwrap_or("mock"), mock_system(chat.list("messages")), chat.list("tools"));
        self.kv_cache.lookup_or_warm(&key);
    }

    async fn mock_completion(
        &self,
        body: &JsonValue,
        seed: u64,
        base_latency_ms: u64,
        jitter_ms: u64,
        rate_limit_rpm: Option<u64>,
        rules: &[MockRule],
    ) -> Result<LlmResponse> {
        let start = Instant::now();

        if let Some(rpm) = rate_limit_rpm {
            let mut win = self.sim_rpm_window.locked();
            if win.0.elapsed() >= Duration::from_secs(1) {
                *win = (Instant::now(), 0);
            }
            let rps = (rpm / 60).max(1);
            if win.1 >= rps {
                let error = json!({"error": {"message": "429 mock provider rate limit"}});
                return Ok(LlmResponse { latency_ms: 1, ..LlmResponse::rate_limited(error, 150, start) });
            }
            win.1 += 1;
        }

        let model = body.text("model").unwrap_or("mock");
        let messages = body.list("messages");
        let tools = body.list("tools");

        let mut rng = StdRng::seed_from_u64(seed.wrapping_add(crate::count_u64(messages.len()) * 31));
        if base_latency_ms > 0 || jitter_ms > 0 {
            let extra = if jitter_ms > 0 { rng.random_range(0..=jitter_ms) } else { 0 };
            tokio::time::sleep(Duration::from_millis(base_latency_ms + extra)).await;
        }

        let system_text = mock_system(messages);
        let prefix_hash = mock_prefix_hash(model, system_text, tools);
        let prefix_tokens: u64 = 1600 + (crate::count_u64(system_text.len()) / 4) + (crate::count_u64(tools.len()) * 120);
        let dynamic_input_tokens: u64 =
            messages.iter().skip(1).map(|m| (crate::count_u64(m.to_string().len()) / 4).max(20)).sum::<u64>().max(40);
        let cache_hit = self.kv_cache.lookup_or_warm(&prefix_hash);
        let (cache_write, cache_read) = if cache_hit { (0, prefix_tokens) } else { (prefix_tokens, 0) };

        let assistant_msg = decide_mock_turn(rules, model, system_text, messages, tools, &mut rng);
        let output_tokens: u64 = (crate::count_u64(assistant_msg.to_string().len()) / 3).clamp(35, 220);
        let cost_microdollars = self.cost(model, dynamic_input_tokens, cache_write, cache_read, output_tokens);

        let resp_body = json!({
            "id": format!("chatcmpl-mock-{}", seed),
            "object": "chat.completion",
            "model": model,
            "choices": [{
                "index": 0,
                "message": assistant_msg,
                "finish_reason": if assistant_msg.get("tool_calls").is_some() { "tool_calls" } else { "stop" }
            }],
            "usage": {
                "prompt_tokens": prefix_tokens + dynamic_input_tokens,
                "completion_tokens": output_tokens,
                "total_tokens": prefix_tokens + dynamic_input_tokens + output_tokens,
                "prompt_tokens_details": {
                    "cached_tokens": cache_read,
                    "cache_write_tokens": cache_write
                }
            }
        });

        let usage = LlmUsage {
            input_tokens: prefix_tokens + dynamic_input_tokens,
            output_tokens,
            cache_write_tokens: cache_write,
            cache_read_tokens: cache_read,
            cost_microdollars,
        };
        Ok(LlmResponse::ok(resp_body, usage, start))
    }
}

/// A Chat body for an OpenAI-compatible provider that rejects `prompt_cache_key` and only serves models with `model_prefix`.
fn rejects_streaming(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 400 | 422)
}

async fn read_reply(
    resp: reqwest::Response,
    protocol: WireProtocol,
    ready: Option<&PrefixReady>,
) -> std::result::Result<std::result::Result<JsonValue, String>, reqwest::Error> {
    let content_type = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let Some(ready) = ready.filter(|_| content_type.is_some_and(|v| v.starts_with("text/event-stream"))) else {
        return resp.json().await.map(Ok);
    };
    let mut reply = StreamedReply::new(protocol);
    let mut chunks = resp.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        if let Err(reason) = reply.push(&chunk?) {
            return Ok(Err(reason));
        }
        if reply.started() {
            ready.signal();
        }
    }
    Ok(reply.finish())
}

const GOOGLE_MODEL_PREFIX: &str = "gemini";
const CLOUDFLARE_MODEL_PREFIX: &str = "@cf/";

pub(crate) fn sent_model(llm: &LlmSpec, model: &str) -> String {
    let (prefix, fallback) = match llm {
        LlmSpec::Google { model_override, .. } => (GOOGLE_MODEL_PREFIX, model_override),
        LlmSpec::CloudflareAi { model_override, .. } => (CLOUDFLARE_MODEL_PREFIX, model_override),
        _ => return model.to_owned(),
    };
    match fallback {
        Some(fallback) if !model.starts_with(prefix) => fallback.clone(),
        _ => model.to_owned(),
    }
}

fn compatible_chat_body(body: &JsonValue, model_prefix: &str, model_override: Option<&str>) -> JsonValue {
    let mut patched = body.clone();
    if let Some(obj) = patched.as_object_mut() {
        obj.remove("prompt_cache_key");
        if let Some(model) = model_override
            && !obj.text("model").unwrap_or("").starts_with(model_prefix)
        {
            obj.insert("model".to_string(), json!(model));
        }
    }
    patched
}

fn mock_system(messages: &[JsonValue]) -> &str {
    messages.iter().find(|m| matches!(m.text("role"), Some("system" | "developer"))).and_then(|m| m.text("content")).unwrap_or("")
}

fn mock_prefix_hash(model: &str, system_text: &str, tools: &[JsonValue]) -> String {
    let mut prefix_hasher = Sha256::new();
    prefix_hasher.update(model.as_bytes());
    prefix_hasher.update(system_text.as_bytes());
    prefix_hasher.update(serde_json::to_vec(tools).unwrap_or_default());
    hex::encode(prefix_hasher.finalize())
}

/// Evaluate declarative mock rules; if none match, call each offered tool once with schema defaults.
fn decide_mock_turn(
    rules: &[MockRule],
    model: &str,
    system_text: &str,
    messages: &[JsonValue],
    tools: &[JsonValue],
    rng: &mut StdRng,
) -> JsonValue {
    let all_user: String =
        messages.iter().filter(|m| m.text("role") == Some("user")).filter_map(|m| m.text("content")).collect::<Vec<_>>().join("\n");
    let last_tool: &str = messages.iter().rev().find(|m| m.text("role") == Some("tool")).and_then(|m| m.text("content")).unwrap_or("");

    for rule in rules {
        let found = |needle: &Option<String>, text: &str| needle.as_deref().is_none_or(|n| text.contains(n));
        if !found(&rule.model_contains, model)
            || !found(&rule.system_contains, system_text)
            || !found(&rule.user_contains, &all_user)
            || !found(&rule.last_tool_contains, last_tool)
            || rule.unless_tool_called.as_ref().is_some_and(|tool| called_tool(messages, tool))
            || rule.probability.is_some_and(|prob| rng.random::<f64>() >= prob.clamp(0.0, 1.0))
        {
            continue;
        }
        if let Some(ref tool) = rule.call_tool {
            let args = rule.tool_args.clone().unwrap_or_else(|| json!({}));
            return make_tool_call(tool, &args, rng);
        }
        if let Some(ref reply) = rule.reply {
            return json!({ "role": "assistant", "content": reply });
        }
    }

    offered_tools_turn(messages, tools, rng)
}

/// For tools the demo script does not know (such as a spec drafted from a capture): call each offered
/// tool once, in the order offered, then reply in text.
fn offered_tools_turn(messages: &[JsonValue], tools: &[JsonValue], rng: &mut StdRng) -> JsonValue {
    let mut names = Vec::new();
    for tool in tools {
        let Some(name) = tool.text("/function/name") else {
            continue;
        };
        if !called_tool(messages, name) {
            let args = example_value(tool.pointer("/function/parameters").unwrap_or(&JsonValue::Null), 0);
            let args = if args.is_object() { args } else { json!({}) };
            return make_tool_call(name, &args, rng);
        }
        names.push(name);
    }
    json!({
        "role": "assistant",
        "content": if names.is_empty() { "Done.".to_string() } else { format!("Checked {}.", names.join(", ")) }
    })
}

/// A value that satisfies the required parts of a JSON Schema.
fn example_value(schema: &JsonValue, depth: usize) -> JsonValue {
    if depth > 8 {
        return JsonValue::Null;
    }
    if let Some(value) = schema.get("const").or_else(|| schema.get("default")) {
        return value.clone();
    }
    if let Some(first) = schema.get("enum").and_then(JsonValue::as_array).and_then(|e| e.first()) {
        return first.clone();
    }
    if let Some(first) = schema.get("anyOf").or_else(|| schema.get("oneOf")).and_then(JsonValue::as_array).and_then(|s| s.first()) {
        return example_value(first, depth + 1);
    }
    let kind = match schema.get("type") {
        Some(JsonValue::String(kind)) => kind.as_str(),
        Some(JsonValue::Array(kinds)) => kinds.iter().filter_map(JsonValue::as_str).find(|k| *k != "null").unwrap_or("null"),
        _ if schema.get("properties").is_some() => "object",
        _ => "string",
    };
    match kind {
        "object" => {
            let mut out = serde_json::Map::new();
            for name in schema.get("required").and_then(JsonValue::as_array).into_iter().flatten().filter_map(JsonValue::as_str) {
                let property = schema.pointer(&format!("/properties/{}", name.replace('~', "~0").replace('/', "~1")));
                out.insert(name.to_string(), example_value(property.unwrap_or(&JsonValue::Null), depth + 1));
            }
            JsonValue::Object(out)
        }
        "array" => {
            let count = usize::try_from(schema.count("minItems")).unwrap_or(8).min(8);
            let item = example_value(schema.get("items").unwrap_or(&JsonValue::Null), depth + 1);
            JsonValue::Array(vec![item; count])
        }
        "integer" => json!(schema.get("minimum").and_then(JsonValue::as_i64).unwrap_or(1)),
        "number" => json!(schema.get("minimum").and_then(JsonValue::as_f64).unwrap_or(1.0)),
        "boolean" => json!(true),
        "null" => JsonValue::Null,
        _ => json!("example"),
    }
}

fn make_tool_call(name: &str, args: &JsonValue, rng: &mut StdRng) -> JsonValue {
    let call_id = format!("call_{:08x}", rng.random::<u32>());
    json!({
        "role": "assistant",
        "content": null,
        "tool_calls": [{
            "id": call_id,
            "type": "function",
            "function": {
                "name": name,
                "arguments": args.to_string()
            }
        }]
    })
}

fn called_tool(messages: &[JsonValue], tool_name: &str) -> bool {
    messages.iter().flat_map(|m| m.list("tool_calls")).any(|c| c.text("/function/name") == Some(tool_name))
}

fn responses_req_to_openai_chat(body: &JsonValue) -> JsonValue {
    let mut messages = Vec::new();
    if let Some(inst) = body.text("instructions") {
        messages.push(json!({"role": "system", "content": inst}));
    }
    if let Some(text) = body.text("input") {
        messages.push(json!({"role": "user", "content": text}));
    }
    for item in body.list("input") {
        messages.push(match item.text("type") {
            Some("function_call") => json!({
                "role": "assistant",
                "content": JsonValue::Null,
                "tool_calls": [{
                    "id": item.get("call_id").or_else(|| item.get("id")).cloned().unwrap_or_else(|| json!("call_0")),
                    "type": "function",
                    "function": { "name": item.or("name", ""), "arguments": item.or("arguments", "{}") }
                }]
            }),
            Some("function_call_output") => {
                json!({ "role": "tool", "tool_call_id": item.or("call_id", "call_0"), "content": item.or("output", "") })
            }
            _ => item.clone(),
        });
    }
    let chat_tool = |t: &JsonValue| match t.get("function") {
        Some(_) => t.clone(),
        None => json!({
            "type": "function",
            "function": {
                "name": t.or("name", JsonValue::Null),
                "description": t.or("description", JsonValue::Null),
                "parameters": t.or("parameters", json!({"type": "object", "properties": {}})),
            }
        }),
    };
    let tools: Vec<JsonValue> = body.list("tools").iter().map(chat_tool).collect();
    json!({ "model": body.or("model", "gpt-4o-mini"), "messages": messages, "tools": tools })
}

fn openai_chat_resp_to_responses(chat: &LlmResponse, request: &JsonValue, seed: u64) -> JsonValue {
    let mut output: Vec<JsonValue> = chat
        .body
        .list("/choices/0/message/tool_calls")
        .iter()
        .map(|tc| {
            json!({
                "type": "function_call",
                "call_id": tc.or("id", "call_0"),
                "name": tc.or("/function/name", ""),
                "arguments": tc.or("/function/arguments", "{}"),
            })
        })
        .collect();
    let text = chat.body.text("/choices/0/message/content").unwrap_or("");
    if output.is_empty() || !text.is_empty() {
        output.push(json!({ "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}] }));
    }
    json!({
        "id": format!("resp_sim_{seed:x}"),
        "object": "response",
        "model": request.or("model", "gpt-4o-mini"),
        "output": output,
        "usage": {
            "input_tokens": chat.usage.input_tokens,
            "output_tokens": chat.usage.output_tokens,
            "input_tokens_details": { "cached_tokens": chat.usage.cache_read_tokens }
        }
    })
}

/// An Anthropic `tool_use` block as a Chat tool call.
fn chat_tool_call(block: &JsonValue) -> JsonValue {
    json!({
        "id": block.or("id", "call_0"),
        "type": "function",
        "function": { "name": block.or("name", ""), "arguments": tool_use_arguments(block) }
    })
}

pub(crate) fn tool_use_arguments(block: &JsonValue) -> String {
    block.get("input").map_or_else(|| "{}".to_string(), JsonValue::to_string)
}

/// The Anthropic content blocks for a Chat message's text and tool calls.
pub(crate) fn anthropic_blocks(message: &JsonValue) -> Vec<JsonValue> {
    let text = message.text("content").filter(|t| !t.is_empty()).map(|text| json!({"type": "text", "text": text}));
    let tool_uses = message.list("tool_calls").iter().map(|tc| {
        let input: JsonValue = serde_json::from_str(tc.text("/function/arguments").unwrap_or("{}")).unwrap_or_else(|_| json!({}));
        json!({ "type": "tool_use", "id": tc.or("id", "toolu_0"), "name": tc.or("/function/name", ""), "input": input })
    });
    text.into_iter().chain(tool_uses).collect()
}

#[must_use]
pub fn anthropic_req_to_openai_chat(body: &JsonValue) -> JsonValue {
    let mut messages = Vec::new();
    if let Some(sys) = body.get("system") {
        if let Some(s) = sys.as_str() {
            messages.push(json!({"role": "system", "content": s}));
        } else if let Some(blocks) = sys.as_array() {
            let text: String = blocks.iter().filter_map(|b| b.text("text")).collect::<Vec<_>>().join("\n");
            if !text.is_empty() {
                messages.push(json!({"role": "system", "content": text}));
            }
        }
    }
    for m in body.list("messages") {
        let role = m.text("role").unwrap_or("user");
        if let Some(s) = m.text("content") {
            messages.push(json!({"role": role, "content": s}));
            continue;
        }
        let mut texts = Vec::new();
        let mut tool_calls = Vec::new();
        for b in m.list("content") {
            match b.text("type") {
                Some("text") => texts.extend(b.text("text")),
                Some("tool_use") => tool_calls.push(chat_tool_call(b)),
                Some("tool_result") => {
                    let content_str = match b.get("content") {
                        Some(JsonValue::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    messages.push(json!({ "role": "tool", "tool_call_id": b.or("tool_use_id", ""), "content": content_str }));
                }
                _ => {}
            }
        }
        if !texts.is_empty() || !tool_calls.is_empty() {
            let mut obj = json!({"role": role, "content": texts.join("\n")});
            if !tool_calls.is_empty() {
                obj["tool_calls"] = JsonValue::Array(tool_calls);
            }
            messages.push(obj);
        }
    }
    let mut oai_tools = Vec::new();
    for t in body.list("tools") {
        oai_tools.push(json!({
            "type": "function",
            "function": {
                "name": t.or("name", ""),
                "description": t.or("description", ""),
                "parameters": t.or("input_schema", json!({"type": "object", "properties": {}})),
            }
        }));
    }
    json!({
        "model": body.or("model", "claude-sonnet-4"),
        "messages": messages,
        "tools": oai_tools,
    })
}

#[must_use]
pub fn openai_chat_resp_to_anthropic(resp: &JsonValue) -> JsonValue {
    let msg = resp.or("/choices/0/message", JsonValue::Null);
    let content = anthropic_blocks(&msg);
    let has_tools = !msg.list("tool_calls").is_empty();
    json!({
        "id": resp.or("id", "msg_sim"),
        "type": "message",
        "role": "assistant",
        "model": resp.or("model", "claude-sonnet-4"),
        "content": content,
        "stop_reason": if has_tools { "tool_use" } else { "end_turn" },
        "usage": {
            "input_tokens": resp.count("/usage/prompt_tokens"),
            "output_tokens": resp.count("/usage/completion_tokens"),
            "cache_read_input_tokens": resp.count("/usage/prompt_tokens_details/cached_tokens"),
        }
    })
}

/// Messages fields with no Chat Completions counterpart, carried as they are when a Chat request runs on Anthropic.
const CHAT_TO_ANTHROPIC_PASSTHROUGH: &[&str] = &["thinking", "output_config", "top_k", "stop_sequences"];

/// Whether a top-level request field reaches the provider when a `protocol` request runs on `spec`.
/// Translating between wire formats keeps only the fields the translation reads.
#[must_use]
pub fn body_field_reaches_provider(spec: &LlmSpec, protocol: WireProtocol, key: &str) -> bool {
    let carried: &[&str] = match (protocol, spec) {
        (_, LlmSpec::Mock { .. })
        | (WireProtocol::AnthropicMessages, LlmSpec::Anthropic { .. })
        | (WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses, LlmSpec::OpenAi { .. }) => return true,
        (WireProtocol::OpenAiChat, LlmSpec::Google { .. } | LlmSpec::CloudflareAi { .. }) => return key != "prompt_cache_key",
        (WireProtocol::OpenAiChat, LlmSpec::Anthropic { .. }) => {
            return ["model", "max_tokens", "messages", "tools"].contains(&key) || CHAT_TO_ANTHROPIC_PASSTHROUGH.contains(&key);
        }
        (WireProtocol::AnthropicMessages, _) => &["model", "system", "messages", "tools"],
        (WireProtocol::OpenAiResponses, _) => &["model", "instructions", "input", "tools"],
    };
    carried.contains(&key)
}

#[must_use]
pub fn openai_chat_to_anthropic_req(body: &JsonValue) -> JsonValue {
    let mut system_parts = Vec::new();
    let mut messages = Vec::new();
    for m in body.list("messages") {
        let role = m.text("role").unwrap_or("user");
        match role {
            "system" | "developer" => system_parts.extend(m.text("content")),
            "tool" => {
                let result = json!({"type": "tool_result", "tool_use_id": m.or("tool_call_id", ""), "content": m.or("content", "")});
                messages.push(json!({"role": "user", "content": [result]}));
            }
            _ => {
                let blocks = anthropic_blocks(m);
                if !blocks.is_empty() {
                    messages.push(json!({"role": role, "content": blocks}));
                }
            }
        }
    }
    let mut anth_tools = Vec::new();
    for t in body.list("tools") {
        if let Some(f) = t.get("function") {
            anth_tools.push(json!({
                "name": f.or("name", ""),
                "description": f.or("description", ""),
                "input_schema": f.or("parameters", json!({"type": "object", "properties": {}})),
            }));
        }
    }
    let mut req = json!({
        "model": body.or("model", "claude-sonnet-4"),
        "max_tokens": body.or("max_tokens", json!(1024)),
        "messages": messages,
    });
    if !system_parts.is_empty() {
        req["system"] = JsonValue::String(system_parts.join("\n\n"));
    }
    if !anth_tools.is_empty() {
        req["tools"] = JsonValue::Array(anth_tools);
    }
    for key in CHAT_TO_ANTHROPIC_PASSTHROUGH {
        if let Some(value) = body.get(*key).filter(|v| !v.is_null()) {
            req[*key] = value.clone();
        }
    }
    req
}

#[must_use]
pub fn anthropic_resp_to_openai_chat(resp: &JsonValue) -> JsonValue {
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    for b in resp.list("content") {
        match b.text("type") {
            Some("text") => text_parts.extend(b.text("text")),
            Some("tool_use") => tool_calls.push(chat_tool_call(b)),
            _ => {}
        }
    }
    let mut msg = json!({
        "role": "assistant",
        "content": if text_parts.is_empty() { JsonValue::Null } else { JsonValue::String(text_parts.join("\n")) },
    });
    if !tool_calls.is_empty() {
        msg["tool_calls"] = JsonValue::Array(tool_calls);
    }
    json!({
        "id": resp.or("id", "chatcmpl_anth"),
        "object": "chat.completion",
        "model": resp.or("model", "claude-sonnet-4"),
        "choices": [{
            "index": 0,
            "message": msg,
            "finish_reason": if resp.text("stop_reason") == Some("tool_use") { "tool_calls" } else { "stop" }
        }],
        "usage": {
            "prompt_tokens": resp.count("/usage/input_tokens"),
            "completion_tokens": resp.count("/usage/output_tokens"),
            "prompt_tokens_details": {
                "cached_tokens": resp.count("/usage/cache_read_input_tokens"),
            }
        }
    })
}

fn is_transient_upstream_overload(status: u16, body: &str) -> bool {
    if status == 503 || status == 504 {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    [
        "failed to open sequence",
        "overloaded",
        "capacity",
        "temporarily unavailable",
        "upstream_error",
        "bad gateway",
        "rate limit",
        "too many",
        "connection reset",
        "timeout",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_request_on_anthropic_carries_messages_only_fields() {
        let chat = json!({"model": "claude-test", "max_tokens": 50, "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type": "enabled", "budget_tokens": 2000}, "output_config": {"effort": "low"}, "temperature": 0.2});
        let sent = openai_chat_to_anthropic_req(&chat);
        assert_eq!(sent["thinking"], json!({"type": "enabled", "budget_tokens": 2000}));
        assert_eq!(sent["output_config"], json!({"effort": "low"}));
        let anthropic = LlmSpec::Anthropic { base_url: "http://127.0.0.1:9".into(), api_key_env: "UNSET".into() };
        let openai = LlmSpec::OpenAi { base_url: "http://127.0.0.1:9".into(), api_key_env: "UNSET".into() };
        // Every field the check lets through is in the translated request.
        for key in chat.as_object().unwrap().keys() {
            assert_eq!(body_field_reaches_provider(&anthropic, WireProtocol::OpenAiChat, key), sent.get(key).is_some(), "{key}");
        }
        assert!(body_field_reaches_provider(&openai, WireProtocol::OpenAiChat, "temperature"));
        assert!(!body_field_reaches_provider(&openai, WireProtocol::AnthropicMessages, "thinking"));
    }

    #[tokio::test]
    async fn offline_model_calls_each_unknown_tool_once_then_replies() {
        let backend = LlmBackend::new(LlmSpec::default());
        let tools = json!([
            {"type": "function", "function": {"name": "search_tickets", "parameters": {
                "type": "object", "required": ["query", "status", "limit", "tags"],
                "properties": {
                    "query": {"type": "string"}, "status": {"enum": ["open", "closed"]},
                    "limit": {"type": "integer", "minimum": 5}, "tags": {"type": "array", "minItems": 1, "items": {"type": "string"}},
                    "verbose": {"type": "boolean"}
                }
            }}},
            {"type": "function", "function": {"name": "get_ticket", "parameters": {"type": "object", "required": ["id"], "properties": {"id": {"type": ["integer", "null"]}}}}}
        ]);
        let mut messages = vec![json!({"role": "user", "content": "What is happening with my ticket?"})];
        let mut called = vec![];
        for _ in 0..3 {
            let body = json!({"model": "m", "messages": messages, "tools": tools});
            let reply = backend.chat_completions(&body, 1).await.unwrap().body;
            let message = reply["choices"][0]["message"].clone();
            messages.push(message.clone());
            let Some(call) = message.pointer("/tool_calls/0") else {
                assert!(message["content"].as_str().unwrap().contains("search_tickets, get_ticket"));
                break;
            };
            let args: JsonValue = serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
            called.push((call["function"]["name"].as_str().unwrap().to_string(), args));
            messages.push(json!({"role": "tool", "tool_call_id": call["id"], "content": "{\"ok\":true}"}));
        }
        assert_eq!(
            called,
            [
                ("search_tickets".to_string(), json!({"query": "example", "status": "open", "limit": 5, "tags": ["example"]})),
                ("get_ticket".to_string(), json!({"id": 1})),
            ]
        );
        assert!(messages.last().unwrap().get("tool_calls").is_none());
    }

    #[tokio::test]
    async fn slow_upstream_reports_llm_timeout() {
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                axum::Json(json!({"choices": []}))
            }),
        );
        assert_upstream_timeout(app).await;
    }

    #[tokio::test]
    async fn stalled_error_body_reports_llm_timeout() {
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                let stalled = futures::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
                (axum::http::StatusCode::BAD_GATEWAY, axum::body::Body::from_stream(stalled))
            }),
        );
        assert_upstream_timeout(app).await;
    }

    async fn assert_upstream_timeout(app: axum::Router) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut keys = HashMap::new();
        keys.insert("OPENAI_API_KEY".to_string(), "sk-test".to_string());
        let backend = LlmBackend::with_keys_and_timeout(
            LlmSpec::OpenAi { base_url: format!("http://{addr}/v1"), api_key_env: "OPENAI_API_KEY".to_string() },
            keys,
            Duration::from_secs(1),
        );
        let err = backend
            .chat_completions(&json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "hi"}]}), 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("llm_timeout:"), "{err}");
        assert!(err.contains("within 1s"), "{err}");
        assert!(err.contains("--llm-timeout-secs"), "{err}");
    }

    #[tokio::test]
    async fn transient_upstream_timeout_retries_and_succeeds() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let openai_hits = Arc::new(AtomicUsize::new(0));
        let openai_hits_c = Arc::clone(&openai_hits);
        let openai_app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                let hits = Arc::clone(&openai_hits_c);
                async move {
                    if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                    axum::Json(json!({
                        "choices": [{"message": {"role": "assistant", "content": "recovered"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, openai_app).await;
        });

        let mut keys = HashMap::new();
        keys.insert("OPENAI_API_KEY".to_string(), "sk-test".to_string());
        let backend = LlmBackend::with_keys_and_timeout(
            LlmSpec::OpenAi { base_url: format!("http://{addr}/v1"), api_key_env: "OPENAI_API_KEY".to_string() },
            keys,
            Duration::from_secs(1),
        );
        let resp =
            backend.chat_completions(&json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "hi"}]}), 0).await.unwrap();
        assert_eq!(resp.retries, 1);
        assert_eq!(resp.body["choices"][0]["message"]["content"], "recovered");
        assert_eq!(openai_hits.load(Ordering::SeqCst), 2);

        let anth_hits = Arc::new(AtomicUsize::new(0));
        let anth_hits_c = Arc::clone(&anth_hits);
        let anth_app = axum::Router::new().route(
            "/v1/messages",
            axum::routing::post(move || {
                let hits = Arc::clone(&anth_hits_c);
                async move {
                    if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                    axum::Json(json!({
                        "content": [{"type": "text", "text": "anthropic recovered"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 10, "output_tokens": 5}
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, anth_app).await;
        });

        let mut keys = HashMap::new();
        keys.insert("ANTHROPIC_API_KEY".to_string(), "sk-ant".to_string());
        let backend = LlmBackend::with_keys_and_timeout(
            LlmSpec::Anthropic { base_url: format!("http://{addr}"), api_key_env: "ANTHROPIC_API_KEY".to_string() },
            keys,
            Duration::from_secs(1),
        );
        let resp = backend
            .anthropic_messages(&json!({"model": "claude-sonnet-4", "max_tokens": 32, "messages": [{"role": "user", "content": "hi"}]}), 0)
            .await
            .unwrap();
        assert_eq!(resp.retries, 1);
        assert_eq!(resp.body["content"][0]["text"], "anthropic recovered");
        assert_eq!(anth_hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stalled_response_body_retries_when_enabled_and_fails_immediately_when_disabled() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let chat_hits = Arc::new(AtomicUsize::new(0));
        let chat_hits_c = Arc::clone(&chat_hits);
        let resp_hits = Arc::new(AtomicUsize::new(0));
        let resp_hits_c = Arc::clone(&resp_hits);
        let app = axum::Router::new()
            .route(
                "/v1/chat/completions",
                axum::routing::post(move || {
                    let hits = Arc::clone(&chat_hits_c);
                    async move {
                        if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                            let stalled = futures::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
                            return (axum::http::StatusCode::OK, axum::body::Body::from_stream(stalled));
                        }
                        let ok = json!({
                            "choices": [{"message": {"role": "assistant", "content": "chat body ok"}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                        })
                        .to_string();
                        (axum::http::StatusCode::OK, axum::body::Body::from(ok))
                    }
                }),
            )
            .route(
                "/v1/responses",
                axum::routing::post(move || {
                    let hits = Arc::clone(&resp_hits_c);
                    async move {
                        if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                            let stalled = futures::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
                            return (axum::http::StatusCode::OK, axum::body::Body::from_stream(stalled));
                        }
                        let ok = json!({
                            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "responses body ok"}]}],
                            "usage": {"input_tokens": 10, "output_tokens": 5}
                        })
                        .to_string();
                        (axum::http::StatusCode::OK, axum::body::Body::from(ok))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut keys = HashMap::new();
        keys.insert("OPENAI_API_KEY".to_string(), "sk-test".to_string());
        let backend = LlmBackend::with_keys_and_timeout(
            LlmSpec::OpenAi { base_url: format!("http://{addr}/v1"), api_key_env: "OPENAI_API_KEY".to_string() },
            keys.clone(),
            Duration::from_millis(250),
        );
        let chat =
            backend.chat_completions(&json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "hi"}]}), 0).await.unwrap();
        assert_eq!(chat.retries, 1);
        assert_eq!(chat.body["choices"][0]["message"]["content"], "chat body ok");
        assert_eq!(chat_hits.load(Ordering::SeqCst), 2);

        let responses = backend.openai_responses(&json!({"model": "gpt-4o-mini", "input": "hi"}), 0).await.unwrap();
        assert_eq!(responses.retries, 1);
        assert_eq!(responses.body["output"][0]["content"][0]["text"], "responses body ok");
        assert_eq!(resp_hits.load(Ordering::SeqCst), 2);

        chat_hits.store(0, Ordering::SeqCst);
        let mut no_retry = LlmBackend::with_keys_and_timeout(
            LlmSpec::OpenAi { base_url: format!("http://{addr}/v1"), api_key_env: "OPENAI_API_KEY".to_string() },
            keys,
            Duration::from_millis(250),
        );
        no_retry.retry_timeouts = false;
        let err = no_retry
            .chat_completions(&json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "hi"}]}), 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("llm_timeout:"), "{err}");
        assert_eq!(chat_hits.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod pricing_tests {
    use super::*;

    #[tokio::test]
    async fn spec_override_changes_metered_cost_for_that_id_only() {
        let spec: crate::spec::RunSpec = toml::from_str(
            r#"
            name = "custom-prices"
            variants = []
            scenarios = []
            episode_budget_usd = 0.012345
            [world]
            tools = []
            [llm]
            kind = "simulated"
            base_latency_ms = 0
            jitter_ms = 0
            [model_pricing."claude-opus-5-5"]
            input_per_m = 2
            output_per_m = 3
            cache_write_per_m = 7
            cache_read_per_m = 1
        "#,
        )
        .unwrap();
        assert_eq!(crate::spec::budget_microusd(spec.episode_budget_usd), 12_345);
        let backend = LlmBackend::new(spec.llm).with_model_pricing(spec.model_pricing);
        assert_eq!(backend.price("claude-haiku-5-5", 1).input_per_m, 0.1);
        let body = json!({"model":"claude-opus-5-5","messages":[{"role":"user","content":"hi"}]});
        let usage = backend.chat_completions(&body, 42).await.unwrap().usage;
        let uncached = usage.input_tokens - usage.cache_write_tokens - usage.cache_read_tokens;
        assert_eq!(
            usage.cost_microdollars,
            uncached * 2 + usage.output_tokens * 3 + usage.cache_write_tokens * 7 + usage.cache_read_tokens
        );
    }

    #[test]
    fn pricing_rejects_invalid_spend_limits_and_rates() {
        let base = r#"name="test"
            variants=[]
            scenarios=[]
            [world]
            tools=[]
        "#;
        let default_spec: crate::spec::RunSpec = toml::from_str(base).unwrap();
        assert_eq!(default_spec.episode_budget_usd, 2.0);
        for invalid in ["episode_budget_usd=-0.1", "episode_budget_usd=nan", "budget_usd=inf"] {
            assert!(toml::from_str::<crate::spec::RunSpec>(&format!("{invalid}\n{base}")).is_err());
        }
        let invalid = format!("{base}\n[model_pricing.m]\ninput_per_m=0\noutput_per_m=-1\ncache_write_per_m=0\ncache_read_per_m=0");
        assert!(toml::from_str::<crate::spec::RunSpec>(&invalid).is_err());
    }

    #[test]
    fn cache_reads_contribute_to_haiku_prompt_tier_for_the_entire_call() {
        let backend = LlmBackend::new(LlmSpec::default());
        let id = "claude-haiku-5-5";
        assert_eq!(backend.cost(id, 0, 0, 100_000, 10), 1_005);
        assert_eq!(backend.cost(id, 1, 0, 100_000, 10), 5_026);
        assert_eq!(backend.cost("claude-opus-5-5", 0, 0, 1_000_000, 0), 200_000);
    }

    #[test]
    fn pricing_uses_exact_version_not_a_family_substring() {
        let backend = LlmBackend::new(LlmSpec::default());
        for (id, input, output) in [
            ("claude-opus-5-5", 4_000_000, 20_000_000),
            ("vercel:anthropic/claude-opus-5.5", 4_000_000, 20_000_000),
            ("claude-haiku-5-5", 100_000, 500_000),
            ("vercel:anthropic/claude-haiku-5.5", 100_000, 500_000),
            ("claude-sonnet-5-5", 2_000_000, 10_000_000),
            ("vercel:anthropic/claude-sonnet-5.5", 2_000_000, 10_000_000),
            ("vercel:anthropic/claude-opus-5.5-fast", 3_000_000, 15_000_000),
            ("unrelated-haiku-model", 3_000_000, 15_000_000),
        ] {
            let price = backend.price(id, 1);
            assert_eq!(price.cost_microdollars(1_000_000, 0, 0, 0), input, "{id}");
            assert_eq!(price.cost_microdollars(0, 0, 0, 1_000_000), output, "{id}");
        }
    }

    #[test]
    fn pricing_file_reads_a_bare_table_or_a_model_pricing_section() {
        let dir = std::env::temp_dir().join(format!("rsim-prices-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml_path = dir.join("prices.toml");
        std::fs::write(
            &toml_path,
            "[model_pricing.\"my-deployment\"]\ninput_per_m = 4\noutput_per_m = 20\ncache_write_per_m = 5\ncache_read_per_m = 0.2\n",
        )
        .unwrap();
        let json_path = dir.join("prices.json");
        std::fs::write(
            &json_path,
            r#"{"my-deployment": {"input_per_m": 4, "output_per_m": 20, "cache_write_per_m": 5, "cache_read_per_m": 0.2}}"#,
        )
        .unwrap();
        for path in [&toml_path, &json_path] {
            let prices = load_model_pricing_file(path).unwrap();
            assert_eq!(prices["my-deployment"].output_per_m, 20.0, "{}", path.display());
        }
        std::fs::write(&json_path, r#"{"my-deployment": {"input_per_m": 4}}"#).unwrap();
        assert!(load_model_pricing_file(&json_path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn gateway_cost_header_and_502_overload_aimd_retry() {
        use axum::{Router, http::StatusCode, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let attempts = Arc::clone(&attempts_clone);
                async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        return (
                            StatusCode::BAD_GATEWAY,
                            [("retry-after", "0"), ("x-runtype-cost-microusd", "0")],
                            json!({"error": {"message": "AI_APICallError: failed to open sequence"}}).to_string(),
                        );
                    }
                    let ok = json!({
                        "id": "chatcmpl-1",
                        "object": "chat.completion",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1000, "completion_tokens": 1000}
                    })
                    .to_string();
                    (StatusCode::OK, [("retry-after", "0"), ("x-runtype-cost-microusd", "420")], ok)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut keys = HashMap::new();
        keys.insert("OPENAI_API_KEY".to_string(), "test-key".to_string());
        let backend = LlmBackend::with_keys(
            LlmSpec::OpenAi { base_url: format!("http://{addr}/v1"), api_key_env: "OPENAI_API_KEY".to_string() },
            keys,
        );
        let body = json!({"model": "mixlayer/qwen/qwen3.5-9b", "messages": [{"role": "user", "content": "hi"}]});
        let resp = backend.chat_completions(&body, 1).await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 3, "two 502 overload responses retried before 200");
        assert_eq!(resp.usage.cost_microdollars, 420, "x-runtype-cost-microusd overrides fallback estimate");
        assert!(backend.rate_limit_telemetry().rate_limits_hit >= 2, "502 overload triggers AIMD backoff");
        server.abort();
    }

    #[test]
    fn pricing_precedence_prefers_explicit_overrides_over_catalog_and_builtin() {
        let mut catalog = BTreeMap::new();
        catalog.insert(
            "mixlayer/qwen/qwen3.5-9b".to_string(),
            ModelPricing { input_per_m: 0.25, output_per_m: 0.25, cache_write_per_m: 0.25, cache_read_per_m: 0.25 },
        );
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "custom/local".to_string(),
            ModelPricing { input_per_m: 0.0, output_per_m: 0.0, cache_write_per_m: 0.0, cache_read_per_m: 0.0 },
        );
        let backend = LlmBackend::new(LlmSpec::default()).with_catalog_pricing(catalog).with_model_pricing(overrides);
        assert_eq!(backend.price("mixlayer/qwen/qwen3.5-9b", 100).input_per_m, 0.25);
        assert_eq!(backend.price("custom/local", 100).output_per_m, 0.0);
    }

    #[test]
    fn built_in_pricing_covers_zai_glm_models() {
        for model in ["z-ai/glm-5.3", "glm-5.3", "z-ai/glm-5.2", "glm-5.2", "z-ai/glm-4.7", "glm-4.7"] {
            let p = ModelPricing::for_model(model, 0).unwrap_or_else(|| panic!("expected built-in pricing for {model}"));
            assert!(p.input_per_m > 0.0 && p.output_per_m > 0.0, "invalid pricing for {model}: {p:?}");
        }
    }
}
