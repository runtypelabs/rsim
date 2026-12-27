//! Opt-in, run-scoped model transport. A new operation may retry only after
//! the bound host confirms that no work began. Unknown outcomes keep their hold.
use crate::budget::RunBudgetSignal;
use crate::llm::{LlmBackend, LlmResponse, LlmUsage};
use crate::rate_limit::ProviderRateLimiter;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const INFERENCE_OPERATION_ID: &str = "inference-operation-id/v1";
pub const MODEL_GATEWAY: &str = "http://rsim-model.internal/v1";
const MAX_RECEIPT_BYTES: usize = 4 * 1024 * 1024;
const MAX_SAFE_MICROUSD: u64 = (1 << 53) - 1;
const LANE: &str = "hosted-inference";
const COST: &str = "x-runtype-cost-microusd";

/// Held outside the simulation spec, caches, saved packs and diagnostics.
pub struct InferenceGrant {
    client: Client,
    authorization: HeaderValue,
    #[cfg(test)]
    pub(crate) loopback: Option<std::net::SocketAddr>,
}

debug_fields!(InferenceGrant);

impl InferenceGrant {
    pub fn new(token: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(!token.is_empty(), "invalid inference grant");
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| anyhow::anyhow!("invalid inference grant"))?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| anyhow::anyhow!("could not initialize inference transport"))?;
        Ok(Self {
            client,
            authorization,
            #[cfg(test)]
            loopback: None,
        })
    }

    fn reflected_in(&self, value: &Value) -> bool {
        fn contains(value: &Value, token: &str) -> bool {
            match value {
                Value::String(s) => reflects_token(s, token),
                Value::Array(items) => items.iter().any(|v| contains(v, token)),
                Value::Object(obj) => obj.iter().any(|(key, v)| reflects_token(key, token) || contains(v, token)),
                _ => false,
            }
        }
        self.authorization.to_str().ok().and_then(|v| v.strip_prefix("Bearer ")).is_none_or(|token| contains(value, token))
    }
}

// Judge content and tool arguments may be JSON strings inside the response.
// Fold ASCII escapes (including escaped backslashes) only for the grant check,
// in one bounded pass. Never change the text the caller actually receives.
fn reflects_token(text: &str, token: &str) -> bool {
    if text.contains(token) {
        return true;
    }
    if !text.contains("\\u") {
        return false;
    }
    let mut decoded = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\\' && decoded.ends_with('\\') {
            continue;
        }
        decoded.push(ch);
        if let [.., b'\\', b'u', b'0', b'0', hi, lo] = decoded.as_bytes()
            && let Some(hi) = char::from(*hi).to_digit(16)
            && let Some(lo) = char::from(*lo).to_digit(16)
        {
            let ascii = u8::try_from(hi * 16 + lo).expect("two hexadecimal digits fit in one byte");
            decoded.truncate(decoded.len() - 6);
            if ascii != b'\\' || !decoded.ends_with('\\') {
                decoded.push(char::from(ascii));
            }
        }
    }
    decoded.contains(token)
}

pub(crate) struct InferenceClient {
    grant: InferenceGrant,
    timeout: Duration,
    cancel: CancellationToken,
    limiter: Arc<ProviderRateLimiter>,
    budget: RunBudgetSignal,
    uncertain: AtomicBool,
    pending: AtomicUsize,
}

/// A dropped request future (including an outer turn timeout) cannot prove
/// non-dispatch. Do not admit further paid work or issue a success report.
struct Pending<'a> {
    client: &'a InferenceClient,
    settled: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.client.uncertain.store(true, Ordering::SeqCst);
        }
        self.client.pending.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Route {
    Chat,
    Responses,
    Decisions,
    Judge,
}

impl Route {
    fn path(self) -> &'static str {
        match self {
            Self::Chat => "chat/completions",
            Self::Responses => "responses",
            Self::Decisions => "decisions",
            Self::Judge => "judge",
        }
    }

    fn usage(self, body: &Value, cost_microdollars: u64) -> LlmUsage {
        let count = |path| body.pointer(path).and_then(Value::as_u64).unwrap_or(0);
        let (input_tokens, output_tokens, cache_read_tokens) = match self {
            Self::Judge => (count("/usage/inputTokens"), count("/usage/outputTokens"), count("/usage/cacheReadTokens")),
            Self::Chat => {
                (count("/usage/prompt_tokens"), count("/usage/completion_tokens"), count("/usage/prompt_tokens_details/cached_tokens"))
            }
            _ => (count("/usage/input_tokens"), count("/usage/output_tokens"), count("/usage/input_tokens_details/cached_tokens")),
        };
        LlmUsage { input_tokens, output_tokens, cache_read_tokens, cost_microdollars, ..Default::default() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BudgetScope {
    Run,
    Episode,
}

/// No response body, provider error, endpoint, request or grant can enter diagnostics.
#[derive(Debug)]
pub(crate) struct InferenceFailure {
    pub(crate) budget: Option<BudgetScope>,
    pub(crate) usage: Option<LlmUsage>,
}

impl InferenceFailure {
    fn unknown() -> Self {
        Self { budget: None, usage: None }
    }

    fn known(cost_microdollars: u64) -> Self {
        Self { budget: None, usage: Some(LlmUsage { cost_microdollars, ..Default::default() }) }
    }
}

impl std::fmt::Display for InferenceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.budget {
            Some(BudgetScope::Run) => crate::intercept::RUN_CAP_EXHAUSTED,
            Some(BudgetScope::Episode) => "budget_exhausted: episode spend cap reached",
            None => "hosted inference failed",
        })
    }
}

impl std::error::Error for InferenceFailure {}

fn unique<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut entries = headers.get_all(name).iter();
    let first = entries.next()?.to_str().ok()?;
    entries.next().is_none().then_some(first)
}

fn cost(headers: &HeaderMap) -> Option<u64> {
    let value = unique(headers, COST)?;
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|&n| n <= MAX_SAFE_MICROUSD)
}

async fn read_receipt(mut response: Response) -> Option<Value> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_RECEIPT_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

impl InferenceClient {
    pub(crate) fn bind(grant: InferenceGrant, llm: &LlmBackend, cancel: CancellationToken, timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            grant,
            timeout,
            cancel,
            limiter: Arc::clone(&llm.rate_limiter),
            budget: llm.run_budget.clone(),
            uncertain: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
        })
    }

    pub(crate) fn uncertain(&self) -> bool {
        self.uncertain.load(Ordering::SeqCst)
    }

    pub(crate) fn unresolved(&self) -> bool {
        self.pending.load(Ordering::SeqCst) != 0 || self.uncertain()
    }

    pub(crate) async fn target(&self, protocol: crate::wire::WireProtocol, body: &Value, limit: u64) -> anyhow::Result<LlmResponse> {
        use crate::wire::WireProtocol;
        match protocol {
            WireProtocol::OpenAiChat => Ok(self.send(Route::Chat, body, Some(limit)).await?),
            WireProtocol::OpenAiResponses => Ok(self.send(Route::Responses, body, Some(limit)).await?),
            WireProtocol::AnthropicMessages => {
                let request = crate::llm::anthropic_req_to_openai_chat(body);
                let response = self.send(Route::Chat, &request, Some(limit)).await?;
                Ok(LlmResponse { body: crate::llm::openai_chat_resp_to_anthropic(&response.body), ..response })
            }
        }
    }

    pub(crate) async fn send(&self, route: Route, body: &Value, episode_limit: Option<u64>) -> Result<LlmResponse, InferenceFailure> {
        self.pending.fetch_add(1, Ordering::SeqCst);
        let mut operation = Pending { client: self, settled: false };
        let result = self.exchange(route, body, episode_limit).await;
        operation.settled = !matches!(&result, Err(failure) if failure.usage.is_none());
        result
    }

    async fn exchange(&self, route: Route, body: &Value, episode_limit: Option<u64>) -> Result<LlmResponse, InferenceFailure> {
        let start = Instant::now();
        let deadline = tokio::time::Instant::now() + self.timeout;
        let (response, retries, backoff_ms) = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(InferenceFailure::unknown()),
            result = tokio::time::timeout_at(deadline, self.dispatch(route, body, episode_limit)) => {
                result.map_err(|_| InferenceFailure::unknown())??
            }
        };
        let charged = cost(response.headers()).ok_or_else(InferenceFailure::unknown)?;
        let receipt = tokio::select! {
            () = self.cancel.cancelled() => None,
            result = tokio::time::timeout_at(deadline, read_receipt(response)) => result.ok().flatten(),
        };
        let body = receipt
            .filter(|v| v.is_object() && v.get("error").is_none_or(Value::is_null))
            .filter(|v| !self.grant.reflected_in(v))
            .ok_or_else(|| InferenceFailure::known(charged))?;
        let usage = route.usage(&body, charged);
        if episode_limit.is_some_and(|limit| charged > limit) {
            return Err(InferenceFailure { budget: Some(BudgetScope::Episode), usage: Some(usage) });
        }
        Ok(LlmResponse {
            resolved_model: crate::llm::reported_model(&body),
            body,
            usage,
            latency_ms: crate::wire::duration_ms(start.elapsed()),
            rate_limited: false,
            retry_after_ms: None,
            retries,
            backoff_ms,
        })
    }

    async fn dispatch(&self, route: Route, body: &Value, episode_limit: Option<u64>) -> Result<(Response, u32, u64), InferenceFailure> {
        let url = format!("{MODEL_GATEWAY}/{}", route.path());
        #[cfg(test)]
        let url = self.grant.loopback.map_or(url, |addr| format!("http://{addr}/v1/{}", route.path()));
        let id = Uuid::new_v4().to_string();
        let mut retries = 0_u8;
        let mut backoff_ms = 0;
        loop {
            let _permit = self.limiter.acquire(LANE).await;
            if self.uncertain() {
                return Err(InferenceFailure::unknown());
            }
            if self.budget.exhausted() {
                return Err(InferenceFailure { budget: Some(BudgetScope::Run), usage: Some(LlmUsage::default()) });
            }
            let mut request =
                self.grant.client.post(&url).header(AUTHORIZATION, self.grant.authorization.clone()).header("x-rsim-operation-id", &id);
            if let Some(limit) = episode_limit {
                request = request.header("x-rsim-max-cost-microusd", limit.min(MAX_SAFE_MICROUSD));
            }
            let response = request.json(body).send().await.map_err(|_| InferenceFailure::unknown())?;
            let headers = response.headers();
            let pre_dispatch = unique(headers, "x-rsim-pre-dispatch") == Some("true") && !headers.contains_key(COST);
            match response.status() {
                StatusCode::OK if !headers.contains_key("x-rsim-pre-dispatch") => {
                    self.limiter.on_success(LANE, headers);
                    return Ok((response, u32::from(retries), backoff_ms));
                }
                StatusCode::TOO_MANY_REQUESTS if pre_dispatch => {
                    let wait = self.limiter.on_rate_limit(LANE, usize::from(retries), headers);
                    if retries >= 3 {
                        return Err(InferenceFailure::known(0));
                    }
                    retries += 1;
                    backoff_ms += crate::wire::duration_ms(wait);
                    // The next acquire waits for the lane's backoff window.
                }
                StatusCode::PAYMENT_REQUIRED if pre_dispatch => {
                    let scope = unique(headers, "x-rsim-budget-scope").map(str::to_owned);
                    let payload = read_receipt(response).await.ok_or_else(InferenceFailure::unknown)?;
                    let code = payload.pointer("/error/code").and_then(Value::as_str);
                    let budget = match (scope.as_deref(), code) {
                        (Some("run"), Some("budget_exhausted")) => {
                            self.budget.exhaust();
                            BudgetScope::Run
                        }
                        (Some("episode"), Some("episode_budget_exhausted")) if episode_limit.is_some() => BudgetScope::Episode,
                        _ => return Err(InferenceFailure::unknown()),
                    };
                    return Err(InferenceFailure { budget: Some(budget), usage: Some(LlmUsage::default()) });
                }
                _ => return Err(InferenceFailure::unknown()),
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[test]
fn debug_omits_inference_credentials() {
    let token = "synthetic-credential-for-redaction";
    let grant = InferenceGrant::new(token).expect("valid synthetic credential");
    assert!(!format!("{grant:?}").contains(token));
    assert!(!format!("{grant:#?}").contains(token));
}
