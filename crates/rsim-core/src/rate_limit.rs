use crate::sync::LockExt;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitTelemetry {
    pub requests_sent: u64,
    pub rate_limits_hit: u64,
    pub total_backoff_ms: u64,
    pub peak_in_flight: usize,
}

#[derive(Debug)]
struct BucketState {
    /// Dynamic AIMD concurrency ceiling for this (provider, model) lane.
    max_in_flight: usize,
    in_flight: usize,
    /// Earliest instant the next request may fire (populated from Retry-After / 429).
    blocked_until: Option<Instant>,
    /// Minimum spacing between requests when remaining RPM gets tight.
    min_spacing_ms: u64,
    last_dispatch: Option<Instant>,
    /// Consecutive clean 200 responses since last 429 (for additive increase).
    clean_streak: usize,
}

impl Default for BucketState {
    fn default() -> Self {
        Self { max_in_flight: 64, in_flight: 0, blocked_until: None, min_spacing_ms: 0, last_dispatch: None, clean_streak: 0 }
    }
}

/// Provider/model-scoped AIMD rate-limit governor.
/// Saturates LLM provider RPM/TPM limits cleanly without 429 storms.
#[derive(Debug, Default)]
pub struct ProviderRateLimiter {
    buckets: Mutex<HashMap<String, BucketState>>,
    requests_sent: AtomicU64,
    rate_limits_hit: AtomicU64,
    total_backoff_ms: AtomicU64,
    current_in_flight: AtomicUsize,
    peak_in_flight: AtomicUsize,
}

pub struct RateLimitPermit {
    limiter: Arc<ProviderRateLimiter>,
    bucket_key: String,
}

debug_fields!(RateLimitPermit);

impl Drop for RateLimitPermit {
    fn drop(&mut self) {
        self.limiter.current_in_flight.fetch_sub(1, Ordering::Relaxed);
        let mut guard = self.limiter.buckets.locked();
        if let Some(b) = guard.get_mut(&self.bucket_key) {
            b.in_flight = b.in_flight.saturating_sub(1);
        }
    }
}

impl ProviderRateLimiter {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn telemetry(&self) -> RateLimitTelemetry {
        RateLimitTelemetry {
            requests_sent: self.requests_sent.load(Ordering::Relaxed),
            rate_limits_hit: self.rate_limits_hit.load(Ordering::Relaxed),
            total_backoff_ms: self.total_backoff_ms.load(Ordering::Relaxed),
            peak_in_flight: self.peak_in_flight.load(Ordering::Relaxed),
        }
    }

    /// Acquire a dispatch slot for `(provider, model)`, waiting if the bucket is currently
    /// rate-limited or at its AIMD concurrency ceiling.
    pub async fn acquire(self: &Arc<Self>, bucket_key: &str) -> RateLimitPermit {
        loop {
            let wait_for = {
                let mut guard = self.buckets.locked();
                let b = guard.entry(bucket_key.to_string()).or_default();
                let now = Instant::now();

                if let Some(until) = b.blocked_until {
                    if until > now {
                        Some(until - now)
                    } else {
                        b.blocked_until = None;
                        None
                    }
                } else if b.in_flight >= b.max_in_flight {
                    Some(Duration::from_millis(8))
                } else if b.min_spacing_ms > 0 {
                    let min_gap = Duration::from_millis(b.min_spacing_ms);
                    b.last_dispatch.and_then(|last| min_gap.checked_sub(now.duration_since(last))).filter(|wait| !wait.is_zero())
                } else {
                    None
                }
            };

            if let Some(delay) = wait_for {
                let ms = crate::wire::duration_ms(delay);
                if ms > 0 {
                    self.total_backoff_ms.fetch_add(ms, Ordering::Relaxed);
                }
                tokio::time::sleep(delay).await;
                continue;
            }

            let mut guard = self.buckets.locked();
            let b = guard.entry(bucket_key.to_string()).or_default();
            if b.in_flight < b.max_in_flight && b.blocked_until.is_none_or(|u| u <= Instant::now()) {
                b.in_flight += 1;
                b.last_dispatch = Some(Instant::now());
                self.requests_sent.fetch_add(1, Ordering::Relaxed);
                let cur = self.current_in_flight.fetch_add(1, Ordering::Relaxed) + 1;
                let mut peak = self.peak_in_flight.load(Ordering::Relaxed);
                while cur > peak {
                    match self.peak_in_flight.compare_exchange_weak(peak, cur, Ordering::Relaxed, Ordering::Relaxed) {
                        Ok(_) => break,
                        Err(actual) => peak = actual,
                    }
                }
                return RateLimitPermit { limiter: Arc::clone(self), bucket_key: bucket_key.to_string() };
            }
        }
    }

    /// Update AIMD state on a successful provider response using standard `x-ratelimit-*` headers.
    pub fn on_success(&self, bucket_key: &str, headers: &HeaderMap) {
        let rem_req = parse_header_u64(headers, "x-ratelimit-remaining-requests")
            .or_else(|| parse_header_u64(headers, "anthropic-ratelimit-requests-remaining"));
        let rem_tok = parse_header_u64(headers, "x-ratelimit-remaining-tokens")
            .or_else(|| parse_header_u64(headers, "anthropic-ratelimit-tokens-remaining"));

        let mut guard = self.buckets.locked();
        let b = guard.entry(bucket_key.to_string()).or_default();
        b.clean_streak += 1;

        // Proactive pacing when remaining provider budget drops low
        if let Some(rr) = rem_req {
            if rr <= 2 {
                b.min_spacing_ms = 250;
                b.max_in_flight = (b.max_in_flight / 2).max(2);
                b.clean_streak = 0;
                return;
            } else if rr <= 10 {
                b.min_spacing_ms = 50;
            } else {
                b.min_spacing_ms /= 2;
            }
        }
        if let Some(rt) = rem_tok
            && rt < 8_000
        {
            b.min_spacing_ms = b.min_spacing_ms.max(150);
            b.max_in_flight = (b.max_in_flight / 2).max(2);
            b.clean_streak = 0;
            return;
        }

        // Additive increase: grow concurrency ceiling smoothly after clean responses
        if b.clean_streak >= 8 && b.max_in_flight < 128 {
            b.max_in_flight = (b.max_in_flight + 2).min(128);
            b.min_spacing_ms = 0;
            b.clean_streak = 0;
        }
    }

    /// Multiplicative decrease + backoff window on HTTP 429 / 529.
    /// Returns the recommended sleep duration for the caller's retry.
    pub fn on_rate_limit(&self, bucket_key: &str, attempt: usize, headers: &HeaderMap) -> Duration {
        self.rate_limits_hit.fetch_add(1, Ordering::Relaxed);
        let retry_after_ms = parse_retry_after_ms(headers).unwrap_or_else(|| (200u64.saturating_mul(1u64 << attempt.min(5))).min(8_000));
        // Deterministic jitter (0..90ms) to avoid synchronized thundering herd
        let jitter_ms = (crate::count_u64(attempt) * 37 + self.rate_limits_hit.load(Ordering::Relaxed) * 19) % 90;
        let total_ms = retry_after_ms.saturating_add(jitter_ms).min(15_000);
        let dur = Duration::from_millis(total_ms);

        let mut guard = self.buckets.locked();
        let b = guard.entry(bucket_key.to_string()).or_default();
        b.max_in_flight = (b.max_in_flight / 2).max(1);
        b.clean_streak = 0;
        b.min_spacing_ms = (b.min_spacing_ms + 30).min(500);
        let until = Instant::now() + dur;
        b.blocked_until = Some(match b.blocked_until {
            Some(prev) if prev > until => prev,
            _ => until,
        });

        self.total_backoff_ms.fetch_add(total_ms, Ordering::Relaxed);
        dur
    }
}

fn parse_header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers.get(name).and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok())
}

#[must_use]
pub fn parse_retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    if let Some(ms) = parse_header_u64(headers, "retry-after-ms") {
        return Some(ms);
    }
    if let Some(raw) = headers.get("retry-after").and_then(|v| v.to_str().ok())
        && let Ok(secs) = raw.trim().parse::<f64>()
    {
        return Some((secs.max(0.05) * 1000.0) as u64);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[tokio::test]
    async fn aimd_backs_off_on_429_and_recovers_on_clean_streak() {
        let limiter = ProviderRateLimiter::new();
        let mut h429 = HeaderMap::new();
        h429.insert("retry-after-ms", HeaderValue::from_static("40"));

        let dur = limiter.on_rate_limit("google:gemini-2.5-flash", 0, &h429);
        assert!(dur.as_millis() >= 40);
        {
            let guard = limiter.buckets.lock().unwrap();
            assert_eq!(guard["google:gemini-2.5-flash"].max_in_flight, 32);
        }

        // Clean streak triggers additive increase
        let empty = HeaderMap::new();
        for _ in 0..8 {
            limiter.on_success("google:gemini-2.5-flash", &empty);
        }
        {
            let guard = limiter.buckets.lock().unwrap();
            assert_eq!(guard["google:gemini-2.5-flash"].max_in_flight, 34);
        }
        assert_eq!(limiter.telemetry().rate_limits_hit, 1);
    }

    #[tokio::test]
    async fn end_to_end_http_429_saturation_recovery() {
        use crate::llm::LlmBackend;
        use crate::spec::LlmSpec;
        use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
        use serde_json::json;

        let counter = Arc::new(AtomicU64::new(0));
        let c_bg = Arc::clone(&counter);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let c = Arc::clone(&c_bg);
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                    if n <= 3 {
                        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after-ms", "25")], Json(json!({"error": {"message": "429"}})))
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        [("x-ratelimit-remaining-requests", "100")],
                        Json(json!({
                            "id": format!("cmpl_{n}"),
                            "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                        })),
                    )
                        .into_response()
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
        let backend = Arc::new(LlmBackend::with_keys(
            LlmSpec::OpenAi { base_url: format!("http://{addr}/v1"), api_key_env: "OPENAI_API_KEY".to_string() },
            keys,
        ));

        let mut futs = Vec::new();
        for _ in 0..8 {
            let b = Arc::clone(&backend);
            futs.push(tokio::spawn(async move {
                b.chat_completions(&json!({"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}), 0).await.unwrap()
            }));
        }
        for f in futs {
            let resp = f.await.unwrap();
            assert!(!resp.rate_limited);
            assert_eq!(resp.body["choices"][0]["message"]["content"], "ok");
        }
        let tel = backend.rate_limit_telemetry();
        assert_eq!(tel.rate_limits_hit, 3);
        assert_eq!(tel.requests_sent, 11);
    }

    #[tokio::test]
    async fn proactive_pacing_triggers_when_remaining_requests_low() {
        let limiter = ProviderRateLimiter::new();
        let mut low = HeaderMap::new();
        low.insert("x-ratelimit-remaining-requests", HeaderValue::from_static("1"));
        limiter.on_success("openai:gpt-4o-mini", &low);
        let guard = limiter.buckets.lock().unwrap();
        assert_eq!(guard["openai:gpt-4o-mini"].min_spacing_ms, 250);
        assert_eq!(guard["openai:gpt-4o-mini"].max_in_flight, 32);
    }
}
