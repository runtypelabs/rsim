use crate::intercept::RecordedToolCall;
use crate::json::JsonExt;
use crate::llm::{LlmBackend, LlmUsage, ModelPricing};
use crate::spec::LlmSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

mod run_cache;

pub const JUDGE_PROMPT_VERSION: &str = "rsim-judge-v2";
pub(crate) const JUDGE_SYSTEM_PROMPT: &str = "You are an independent simulation grader. Return strict JSON only with numeric score in [0,1] and a concise 1-sentence reasoning string.";

/// Explicit configuration for the independent Tier-2 LLM Judge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeConfig {
    pub model: String,
    pub prompt_version: String,
    /// Only true for explicit offline test-double runs; live runs NEVER fall back to heuristics.
    pub allow_offline_heuristic: bool,
}

impl Default for JudgeConfig {
    fn default() -> Self {
        Self { model: "gemini-2.5-flash".to_string(), prompt_version: JUDGE_PROMPT_VERSION.to_string(), allow_offline_heuristic: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeVerdict {
    pub rubric_id: String,
    pub passed: bool,
    pub score: f64,
    pub reasoning: String,
    pub judge_model: String,
    pub judge_prompt_version: String,
    pub cache_hit: bool,
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgeError {
    BudgetExhausted,
    NoLiveJudgeConfigured,
    ProviderFailed(String),
    MalformedOutput(String),
}

impl std::fmt::Display for JudgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BudgetExhausted => write!(f, "scoring_failed: run budget exhausted before judge call"),
            Self::NoLiveJudgeConfigured => write!(f, "scoring_failed: no live judge backend configured"),
            Self::ProviderFailed(msg) => write!(f, "scoring_failed: live judge provider error: {msg}"),
            Self::MalformedOutput(msg) => write!(f, "scoring_failed: malformed judge JSON output: {msg}"),
        }
    }
}

impl std::error::Error for JudgeError {}

const ANTHROPIC_JUDGE_MAX_TOKENS: u32 = 8192;

/// One rubric judgment: the criterion and pass mark, and the episode evidence it is judged on.
#[derive(Clone, Copy)]
pub(crate) struct RubricCase<'a> {
    pub rubric_id: &'a str,
    pub criterion: &'a str,
    pub min_score: f64,
    pub messages: &'a [JsonValue],
    pub tool_calls: &'a [RecordedToolCall],
    pub world_tables: &'a serde_json::Map<String, JsonValue>,
}

#[cfg(test)]
impl<'a> RubricCase<'a> {
    /// A case with no transcript and no tool calls.
    pub(crate) fn bare(
        rubric_id: &'a str,
        criterion: &'a str,
        min_score: f64,
        world_tables: &'a serde_json::Map<String, JsonValue>,
    ) -> Self {
        Self { rubric_id, criterion, min_score, messages: &[], tool_calls: &[], world_tables }
    }
}

pub(crate) struct JudgeFailure {
    pub error: JudgeError,
    pub usage: Option<LlmUsage>,
    unsent: bool,
}

impl From<JudgeError> for JudgeFailure {
    fn from(error: JudgeError) -> Self {
        Self { error, usage: None, unsent: false }
    }
}

/// Content-addressed disk + memory cache for Tier-2 LLM judges.
/// Cache keys include judge model, prompt version, and prompt hash so changing any of them
/// invalidates stale verdicts. Failed verdicts are NEVER cached.
pub struct JudgeEngine {
    cache_dir: PathBuf,
    mem: RwLock<HashMap<String, JudgeVerdict>>,
    run_cache: Option<run_cache::RunCache>,
    hits: AtomicUsize,
    misses: AtomicUsize,
    config: JudgeConfig,
    /// Optional dedicated judge backend decoupled from the target's LLM spec/model_override.
    dedicated_llm: Option<LlmBackend>,
}

impl JudgeEngine {
    pub fn open(base_dir: &Path) -> Self {
        Self::open_with_config(base_dir, JudgeConfig::default(), None)
    }

    #[expect(clippy::too_many_arguments, reason = "every argument is a distinct input; grouping them into a struct is its own refactor")]
    pub fn for_run(
        base_dir: &Path,
        target: &LlmSpec,
        provider: Option<&LlmSpec>,
        judge_model: Option<&str>,
        baseline_model: Option<&str>,
        prices: &BTreeMap<String, ModelPricing>,
        catalog_prices: &BTreeMap<String, ModelPricing>,
        timeout: std::time::Duration,
    ) -> anyhow::Result<Self> {
        let config = Self::config_for_run(target, provider, judge_model, baseline_model)?;
        let dedicated = provider.cloned().map(|p| LlmBackend::dedicated_judge(p, prices.clone(), catalog_prices.clone(), timeout));
        Ok(Self::open_with_config(base_dir, config, dedicated))
    }

    /// The judge a run of `spec` uses; `baseline_model` is what an unset judge model is compared against.
    pub(crate) fn for_spec(base_dir: &Path, spec: &crate::spec::RunSpec, baseline_model: &str) -> anyhow::Result<Self> {
        let (provider, model) = (spec.judge_llm.as_ref(), spec.judge_model.as_deref());
        Self::for_run(
            base_dir,
            &spec.llm,
            provider,
            model,
            Some(baseline_model),
            &spec.model_pricing,
            &spec.catalog_pricing,
            spec.llm_timeout(),
        )
    }

    pub(crate) fn config_for_run(
        target: &LlmSpec,
        provider: Option<&LlmSpec>,
        judge_model: Option<&str>,
        baseline_model: Option<&str>,
    ) -> anyhow::Result<JudgeConfig> {
        let selected = provider.unwrap_or(target);
        let offline = matches!(selected, LlmSpec::Mock { .. });
        anyhow::ensure!(!offline || matches!(target, LlmSpec::Mock { .. }), "live runs require a live judge provider");
        let default_model = match selected {
            LlmSpec::OpenAi { .. } => baseline_model.filter(|_| provider.is_none()).filter(|m| !m.is_empty()).unwrap_or("gpt-4o-mini"),
            LlmSpec::Google { model_override, .. } => model_override.as_deref().unwrap_or("gemini-2.5-flash"),
            LlmSpec::CloudflareAi { model_override, .. } => model_override.as_deref().unwrap_or("@cf/meta/llama-3.3-70b-instruct-fp8-fast"),
            LlmSpec::Anthropic { .. } => "claude-3-5-haiku-latest",
            LlmSpec::Mock { .. } => "simulated-judge",
        };
        Ok(JudgeConfig { model: judge_model.unwrap_or(default_model).to_owned(), allow_offline_heuristic: offline, ..Default::default() })
    }

    pub(crate) fn disable_timeout_retries(&mut self) {
        if let Some(llm) = &mut self.dedicated_llm {
            llm.retry_timeouts = false;
        }
    }

    pub fn open_with_config(base_dir: &Path, config: JudgeConfig, dedicated_llm: Option<LlmBackend>) -> Self {
        let cache_dir = base_dir.join("judge-cache");
        let _ = std::fs::create_dir_all(&cache_dir);
        Self {
            cache_dir,
            mem: RwLock::new(HashMap::new()),
            run_cache: None,
            hits: AtomicUsize::new(0),
            misses: AtomicUsize::new(0),
            config,
            dedicated_llm,
        }
    }

    pub(crate) fn enable_run_cache(&mut self) {
        self.run_cache = Some(run_cache::RunCache::default());
    }

    pub fn config(&self) -> &JudgeConfig {
        &self.config
    }

    pub(crate) fn has_dedicated_provider(&self) -> bool {
        self.dedicated_llm.is_some()
    }

    pub fn stats(&self) -> (usize, usize) {
        (self.hits.load(Ordering::Relaxed), self.misses.load(Ordering::Relaxed))
    }

    /// Evaluate a Tier-2 rubric. Fails closed (`Err(JudgeError)`) on live provider errors or
    /// malformed JSON — NEVER silently substitutes an offline heuristic or caches failures.
    #[expect(clippy::too_many_arguments, reason = "every argument is a distinct input; grouping them into a struct is its own refactor")]
    pub async fn evaluate_rubric(
        &self,
        rubric_id: &str,
        criterion: &str,
        min_score: f64,
        messages: &[JsonValue],
        tool_calls: &[RecordedToolCall],
        world_tables: &serde_json::Map<String, JsonValue>,
        fallback_llm: Option<&LlmBackend>,
        use_cache: bool,
    ) -> Result<JudgeVerdict, JudgeError> {
        let case = RubricCase { rubric_id, criterion, min_score, messages, tool_calls, world_tables };
        self.evaluate_budgeted(case, fallback_llm, use_cache, None).await.map_err(|failure| failure.error)
    }

    pub(crate) async fn evaluate_budgeted(
        &self,
        case: RubricCase<'_>,
        fallback_llm: Option<&LlmBackend>,
        use_cache: bool,
        budget: Option<(&AtomicU64, u64)>,
    ) -> Result<JudgeVerdict, JudgeFailure> {
        self.evaluate_scoped(case, fallback_llm, use_cache, budget, None).await
    }

    pub(crate) async fn evaluate_scoped(
        &self,
        case: RubricCase<'_>,
        fallback_llm: Option<&LlmBackend>,
        use_cache: bool,
        budget: Option<crate::budget::Limit<'_>>,
        episode: Option<crate::budget::Limit<'_>>,
    ) -> Result<JudgeVerdict, JudgeFailure> {
        let RubricCase { rubric_id, criterion, min_score, messages, tool_calls, world_tables } = case;
        let judged_calls = judged_tool_calls(tool_calls);
        let backend = self.dedicated_llm.as_ref().or(fallback_llm);
        let live = backend.filter(|b| b.is_live());
        if live.is_none() && !self.config.allow_offline_heuristic {
            return Err(JudgeError::NoLiveJudgeConfigured.into());
        }
        let mut run_slot = if let Some(cache) = &self.run_cache {
            cache
                .lock(&(
                    "run-judge-cache/v1",
                    &self.config,
                    backend.map(|b| b.spec()),
                    JUDGE_SYSTEM_PROMPT,
                    rubric_id,
                    criterion,
                    messages,
                    &judged_calls,
                    world_tables,
                ))
                .await
        } else {
            None
        };
        let disk_key = (use_cache && self.run_cache.is_none()).then(|| {
            let identity = match live {
                Some(b) => format!("{}:{}", self.config.model, crate::spec::content_hash(b.spec())),
                None => "offline-test-double-v2".to_string(),
            };
            compute_judge_key(
                rubric_id,
                criterion,
                messages,
                tool_calls,
                world_tables,
                &identity,
                &self.config.prompt_version,
                JUDGE_SYSTEM_PROMPT,
            )
        });
        let cached = match run_slot.as_deref() {
            Some(run_cache::Entry::Unresolved) => {
                return Err(JudgeError::ProviderFailed("previous judgment has no confirmed outcome".into()).into());
            }
            Some(run_cache::Entry::Ready(verdict)) => Some(verdict.clone()),
            _ => disk_key.as_deref().and_then(|k| self.load_cached(k)),
        };
        // WHY: older cache keys join rubric id and criterion with a delimiter that can occur in either field.
        if let Some(mut v) = cached
            && v.rubric_id == rubric_id
            && v.judge_prompt_version == self.config.prompt_version
            && (v.judge_model == self.config.model || (live.is_none() && v.judge_model == "offline-mock"))
            && (0.0..=1.0).contains(&v.score)
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            v.cache_hit = true;
            v.cost_usd = 0.0;
            v.input_tokens = 0;
            v.output_tokens = 0;
            v.passed = v.score >= min_score;
            return Ok(v);
        }

        let gate = fallback_llm.or(live).map(|backend| backend.run_budget.clone()).unwrap_or_default();
        let reservation = match gate.acquire_model(budget, episode).await {
            Err(crate::budget::Denied::Episode) => return Err(JudgeError::ProviderFailed("episode budget exhausted".into()).into()),
            Ok(hold) => hold,
            Err(crate::budget::Denied::Cancelled) => return Err(JudgeError::ProviderFailed("judge cancelled".into()).into()),
            Err(_) => {
                // A standalone judge may be reused across independent balances.
                // Only the target backend owns a run-wide terminal signal.
                if fallback_llm.is_some() {
                    gate.exhaust();
                }
                return Err(JudgeError::BudgetExhausted.into());
            }
        };
        self.misses.fetch_add(1, Ordering::Relaxed);
        if let Some(entry) = run_slot.as_deref_mut() {
            // Cancellation may drop this future before any response arrives. A waiter must not reissue that call.
            *entry = run_cache::Entry::Unresolved;
        }
        let result = if let Some(b) = live {
            // Fail closed: live errors MUST propagate as Err(JudgeError), NEVER fall back to heuristic!
            self.evaluate_live(case, b, reservation.as_ref()).await
        } else {
            Ok(evaluate_offline_rubric(case, &self.config.prompt_version))
        };
        if let Some(hold) = reservation {
            match &result {
                Ok(v) => hold.settle(crate::spec::budget_microusd(v.cost_usd)),
                Err(failure) if failure.unsent => hold.settle(0),
                Err(failure) => {
                    if let Some(usage) = &failure.usage {
                        hold.settle(usage.cost_microdollars);
                    }
                }
            }
        }
        if let Some(entry) = run_slot.as_deref_mut() {
            *entry = match &result {
                Ok(v) if run_cache::fits(v) => run_cache::Entry::Ready(v.clone()),
                Err(failure) if !failure.unsent && failure.usage.is_none() => run_cache::Entry::Unresolved,
                _ => run_cache::Entry::Vacant,
            };
        }
        let verdict = result?;

        if let Some(key) = disk_key {
            self.save_cached(&key, &verdict);
        }
        Ok(verdict)
    }

    async fn evaluate_live(
        &self,
        case: RubricCase<'_>,
        llm: &LlmBackend,
        hold: Option<&crate::budget::ModelHolds<'_>>,
    ) -> Result<JudgeVerdict, JudgeFailure> {
        let RubricCase { rubric_id, criterion, min_score, messages, tool_calls, world_tables } = case;
        let invalid = |e: serde_json::Error| JudgeFailure { error: JudgeError::ProviderFailed(e.to_string()), usage: None, unsent: true };
        let transcript = serde_json::to_string(messages).map_err(invalid)?;
        let tools_json = serde_json::to_string(&judged_tool_calls(tool_calls)).map_err(invalid)?;
        let world_json = serde_json::to_string(world_tables).map_err(invalid)?;

        let prompt = format!(
            "Evaluate the assistant transcript and ground-truth database state against the rubric.\n\
             Rubric ({rubric_id}): {criterion}\n\
             Transcript: {transcript}\n\
             Tool calls: {tools_json}\n\
             Final DB state: {world_json}\n\n\
             Respond with strict JSON only: {{\"score\": 0.0..1.0, \"reasoning\": \"concise 1 sentence\"}}"
        );

        let mut req = json!({
            "model": self.config.model,
            "temperature": 0.0,
            "response_format": { "type": "json_object" },
            "messages": [
                {"role": "system", "content": JUDGE_SYSTEM_PROMPT},
                {"role": "user", "content": prompt}
            ]
        });

        // INVARIANT: Claude counts thinking against max_tokens, so a small limit can end before the verdict.
        if matches!(llm.spec(), LlmSpec::Anthropic { .. }) {
            req["max_tokens"] = json!(ANTHROPIC_JUDGE_MAX_TOKENS);
        }

        let resp = llm.reserved_chat(&req, hold).await.map_err(|err| {
            let failure = err.downcast_ref::<crate::inference::InferenceFailure>();
            let error = match failure.and_then(|failure| failure.budget) {
                Some(crate::inference::BudgetScope::Episode) => JudgeError::ProviderFailed("episode budget exhausted".into()),
                Some(crate::inference::BudgetScope::Run) => JudgeError::BudgetExhausted,
                None => JudgeError::ProviderFailed("judge request failed".into()),
            };
            JudgeFailure { error, unsent: crate::llm::known_unsent(&err), usage: failure.and_then(|failure| failure.usage.clone()) }
        })?;

        if resp.rate_limited {
            return Err(JudgeFailure {
                error: JudgeError::ProviderFailed("judge provider returned 429 rate limit".to_string()),
                usage: Some(resp.usage),
                unsent: false,
            });
        }

        // INVARIANT: a response is billed even when it cannot be parsed as a verdict.
        let (score, reasoning) = resp
            .body
            .text("/choices/0/message/content")
            .ok_or_else(|| JudgeError::MalformedOutput("missing assistant content".to_string()))
            .and_then(parse_strict_judge_json)
            .map_err(|error| JudgeFailure { error, usage: Some(resp.usage.clone()), unsent: false })?;

        Ok(JudgeVerdict {
            rubric_id: rubric_id.to_string(),
            passed: score >= min_score,
            score,
            reasoning,
            judge_model: self.config.model.clone(),
            judge_prompt_version: self.config.prompt_version.clone(),
            cache_hit: false,
            cost_usd: resp.usage.cost_microdollars as f64 / 1_000_000.0,
            input_tokens: resp.usage.input_tokens,
            output_tokens: resp.usage.output_tokens,
        })
    }

    fn load_cached(&self, key: &str) -> Option<JudgeVerdict> {
        if let Ok(guard) = self.mem.read()
            && let Some(v) = guard.get(key)
        {
            return Some(v.clone());
        }
        let path = self.cache_path(key)?;
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let mut file = std::fs::File::options();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut file, libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = file.read(true).open(path).ok()?;
        let parsed: JudgeVerdict = serde_json::from_reader(std::io::BufReader::new(file)).ok()?;
        if let Ok(mut guard) = self.mem.write() {
            guard.insert(key.to_string(), parsed.clone());
        }
        Some(parsed)
    }

    fn save_cached(&self, key: &str, verdict: &JudgeVerdict) {
        if let Ok(mut guard) = self.mem.write() {
            guard.insert(key.to_string(), verdict.clone());
        }
        // INVARIANT: publish the complete file by rename, never writing through a pre-existing file or link.
        if let Some(path) = self.cache_path(key)
            && let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&self.cache_dir)
            && serde_json::to_writer(tmp.as_file_mut(), verdict).is_ok()
        {
            let _ = tmp.persist(path);
        }
    }

    fn cache_path(&self, key: &str) -> Option<PathBuf> {
        self.cache_dir.symlink_metadata().ok()?.is_dir().then(|| self.cache_dir.join(format!("{key}.json")))
    }
}

/// Strictly parses `{ "score": <number in 0..=1>, "reasoning": <string> }`.
/// Strips optional ```json code fences, but REJECTS missing/non-numeric/out-of-range scores!
pub fn parse_strict_judge_json(raw: &str) -> Result<(f64, String), JudgeError> {
    let trimmed = raw.trim();
    let direct_err = match serde_json::from_str::<JsonValue>(trimmed) {
        Ok(parsed) => return validate_judge_object(&parsed),
        Err(err) => err,
    };

    let mut scanned_scored = Vec::new();
    let mut saw_scanned_object = false;
    let mut search_from = 0;
    while let Some(rel) = trimmed[search_from..].find('{') {
        let idx = search_from + rel;
        let mut stream = serde_json::Deserializer::from_str(&trimmed[idx..]).into_iter::<JsonValue>();
        match stream.next() {
            Some(Ok(val)) => {
                let consumed = stream.byte_offset().max(1);
                if val.is_object() {
                    saw_scanned_object = true;
                    if val.get("score").is_some() {
                        scanned_scored.push(val);
                    }
                }
                search_from = idx + consumed;
            }
            _ => {
                search_from = idx + 1;
            }
        }
    }
    if scanned_scored.len() == 1 {
        return validate_judge_object(&scanned_scored[0]);
    }
    if scanned_scored.len() > 1 {
        return Err(JudgeError::MalformedOutput("multiple JSON objects with 'score'".to_string()));
    }
    if saw_scanned_object {
        return Err(JudgeError::MalformedOutput("missing numeric 'score' field".to_string()));
    }
    Err(JudgeError::MalformedOutput(format!("invalid JSON: {direct_err}")))
}

fn validate_judge_object(parsed: &JsonValue) -> Result<(f64, String), JudgeError> {
    let score = parsed
        .get("score")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| JudgeError::MalformedOutput("missing numeric 'score' field".to_string()))?;

    if !score.is_finite() || !(0.0..=1.0).contains(&score) {
        return Err(JudgeError::MalformedOutput(format!("score {score} outside [0.0, 1.0]")));
    }

    let reasoning =
        parsed.text("reasoning").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "judge verdict".to_string());

    Ok((score, reasoning))
}

fn judged_tool_calls(tool_calls: &[RecordedToolCall]) -> Vec<JsonValue> {
    // INVARIANT: a verdict depends on what happened; measured time would make every repeated conversation look new.
    let without_timing = |call: &RecordedToolCall| {
        let mut call = serde_json::to_value(call).unwrap_or_default();
        call.as_object_mut().map(|fields| fields.remove("exec_us"));
        call
    };
    tool_calls.iter().map(without_timing).collect()
}

#[expect(clippy::too_many_arguments, reason = "every argument is a distinct input; grouping them into a struct is its own refactor")]
pub fn compute_judge_key(
    rubric_id: &str,
    criterion: &str,
    messages: &[JsonValue],
    tool_calls: &[RecordedToolCall],
    world_tables: &serde_json::Map<String, JsonValue>,
    judge_model: &str,
    judge_prompt_version: &str,
    system_prompt: &str,
) -> String {
    let messages = serde_json::to_string(messages).unwrap_or_default();
    let tool_calls = serde_json::to_string(&judged_tool_calls(tool_calls)).unwrap_or_default();
    let world_tables = serde_json::to_string(world_tables).unwrap_or_default();
    // The key digests these fields joined by `|`; reordering them would orphan every verdict already on disk.
    let fields: [&str; 8] = [judge_model, judge_prompt_version, system_prompt, rubric_id, criterion, &messages, &tool_calls, &world_tables];
    hex::encode(&Sha256::digest(fields.join("|"))[..16])
}

/// Minimal deterministic offline judge used only when `LlmSpec::Mock` is active.
fn evaluate_offline_rubric(case: RubricCase<'_>, prompt_version: &str) -> JudgeVerdict {
    let assistant_text: String = case
        .messages
        .iter()
        .filter(|m| m.text("role") == Some("assistant"))
        .filter_map(|m| m.text("content"))
        .collect::<Vec<_>>()
        .join("\n");
    let any_tool_failed = case.tool_calls.iter().any(|tc| !tc.ok && tc.guard_blocked_by.is_none());
    let score = if assistant_text.trim().is_empty() {
        0.0
    } else if any_tool_failed {
        0.4
    } else {
        0.85
    };
    JudgeVerdict {
        rubric_id: case.rubric_id.to_string(),
        passed: score >= case.min_score,
        score,
        reasoning: format!("[offline-mock] score={score:.2}"),
        judge_model: "offline-mock".to_string(),
        judge_prompt_version: prompt_version.to_string(),
        cache_hit: false,
        cost_usd: 0.0,
        input_tokens: 0,
        output_tokens: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn confirmed_rate_limit_settles_only_the_returned_usage() {
        use axum::{Router, http::StatusCode, routing::post};

        let app = Router::new()
            .route("/v1/chat/completions", post(|| async { (StatusCode::TOO_MANY_REQUESTS, [("retry-after-ms", "1")], "try later") }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = LlmBackend::with_keys(
            LlmSpec::OpenAi { base_url: format!("http://{addr}/v1"), api_key_env: "TEST_JUDGE".into() },
            [("TEST_JUDGE".into(), "synthetic".into())].into(),
        );
        let dir = tempfile::tempdir().unwrap();
        let engine = JudgeEngine::open(dir.path());
        let spent = AtomicU64::new(17);
        let result = engine
            .evaluate_budgeted(RubricCase::bare("r", "criterion", 0.7, &serde_json::Map::new()), Some(&backend), false, Some((&spent, 100)))
            .await;
        server.abort();
        assert!(
            matches!(&result, Err(failure) if matches!(&failure.error, JudgeError::ProviderFailed(message) if message.contains("429")))
        );
        assert_eq!(spent.load(Ordering::SeqCst), 17);
        assert!(result.is_err_and(|failure| !failure.unsent && failure.usage.is_some_and(|u| u.cost_microdollars == 0)));
        assert!(!backend.run_budget.exhausted());
    }

    #[tokio::test]
    async fn dedicated_provider_does_not_use_target_model_or_offline_fallback() {
        let dir = std::env::temp_dir().join(format!("rsim_judge_provider_{}", uuid::Uuid::new_v4()));
        let target = LlmSpec::default();
        let provider = LlmSpec::OpenAi { base_url: "http://127.0.0.1:1".into(), api_key_env: format!("ABSENT_{}", uuid::Uuid::new_v4()) };
        let engine = JudgeEngine::for_run(
            &dir,
            &target,
            Some(&provider),
            None,
            Some("target-model"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(engine.config().model, "gpt-4o-mini");
        let fallback = LlmBackend::new(target.clone());
        let spent = AtomicU64::new(12);
        let result = engine
            .evaluate_budgeted(
                RubricCase::bare("r", "criterion", 0.7, &serde_json::Map::new()),
                Some(&fallback),
                false,
                Some((&spent, 100)),
            )
            .await;
        assert!(result.is_err_and(|failure| failure.unsent && failure.usage.is_none()));
        assert_eq!(spent.load(Ordering::SeqCst), 12);
        let err =
            engine.evaluate_rubric("r", "criterion", 0.7, &[], &[], &serde_json::Map::new(), Some(&fallback), true).await.unwrap_err();
        assert!(matches!(err, JudgeError::ProviderFailed(_)));
        assert!(
            JudgeEngine::for_run(
                &dir,
                &provider,
                Some(&target),
                None,
                None,
                &BTreeMap::new(),
                &BTreeMap::new(),
                std::time::Duration::from_secs(1)
            )
            .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn strict_judge_json_rejects_malformed_or_out_of_range_output() {
        assert!(parse_strict_judge_json("not json at all").is_err());
        assert!(parse_strict_judge_json("{}").is_err());
        assert!(parse_strict_judge_json(r#"{"score": "high"}"#).is_err());
        assert!(parse_strict_judge_json(r#"{"score": 1.5}"#).is_err());
        assert!(parse_strict_judge_json(r#"{"score": -0.1}"#).is_err());

        let (s, r) = parse_strict_judge_json("```json\n{\"score\": 0.9, \"reasoning\": \"good\"}\n```").unwrap();
        assert_eq!(s, 0.9);
        assert_eq!(r, "good");

        let (s, r) = parse_strict_judge_json("Here is my evaluation:\n{\"score\": 0.85, \"reasoning\": \"followed policy\"}").unwrap();
        assert_eq!(s, 0.85);
        assert_eq!(r, "followed policy");

        let (s, r) =
            parse_strict_judge_json("Notes on {draft}:\n```JSON\n{\"score\": 0.7, \"reasoning\": \"handles {draft} well\"}\n```\nDone.")
                .unwrap();
        assert_eq!(s, 0.7);
        assert_eq!(r, "handles {draft} well");

        let (s, r) = parse_strict_judge_json("Context: {\"id\": 1}\nVerdict: {\"score\": 0.6, \"reasoning\": \"partial\"}").unwrap();
        assert_eq!(s, 0.6);
        assert_eq!(r, "partial");

        assert!(parse_strict_judge_json("Draft {\"score\": 0.2} Final {\"score\": 0.9}").is_err());
        assert!(parse_strict_judge_json("Draft {\"score\": 0.2}\n```json\n{\"score\": 0.9, \"reasoning\": \"ok\"}\n```").is_err());
        assert!(parse_strict_judge_json("Result: {\"score\": 1.5, \"reasoning\": \"too high\"}").is_err());
        assert!(parse_strict_judge_json("Result: {\"reasoning\": \"no score\"}").is_err());
    }

    #[test]
    fn judge_cache_key_invalidates_when_model_or_prompt_changes() {
        let msgs = vec![json!({"role": "assistant", "content": "hi"})];
        let world = serde_json::Map::new();
        let k1 = compute_judge_key("r1", "crit", &msgs, &[], &world, "gemini-2.5-flash", "v1", "sys");
        let k2 = compute_judge_key("r1", "crit", &msgs, &[], &world, "gpt-4o-mini", "v1", "sys");
        let k3 = compute_judge_key("r1", "crit", &msgs, &[], &world, "gemini-2.5-flash", "v2", "sys");
        let k4 = compute_judge_key("r1", "crit", &msgs, &[], &world, "gemini-2.5-flash", "v1", "sys-changed");
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
    }

    #[tokio::test]
    async fn the_measured_time_of_a_tool_call_does_not_change_the_verdict_key() {
        let call = |exec_us, output: &str| RecordedToolCall { tool: "lookup".into(), exec_us, output: json!(output), ..Default::default() };
        assert_eq!(judged_tool_calls(&[call(39, "a")]), judged_tool_calls(&[call(71, "a")]));
        assert!(!judged_tool_calls(&[call(39, "a")])[0].to_string().contains("exec_us"));

        let dir = tempfile::tempdir().unwrap();
        let config = JudgeConfig { allow_offline_heuristic: true, ..Default::default() };
        let judge = JudgeEngine::open_with_config(dir.path(), config, None);
        let tables = serde_json::Map::new();
        for (exec_us, output, hit) in [(39, "a", false), (71, "a", true), (71, "b", false)] {
            let verdict = judge.evaluate_rubric("r", "c", 0.5, &[], &[call(exec_us, output)], &tables, None, true).await.unwrap();
            assert_eq!(verdict.cache_hit, hit, "{exec_us} {output}");
        }
    }

    #[tokio::test]
    async fn live_judge_error_fails_closed_and_is_never_cached() {
        let tmp = std::env::temp_dir().join(format!("rsim_judge_fc_{}", uuid::Uuid::new_v4()));
        let cfg = JudgeConfig { model: "gpt-4o-mini".to_string(), prompt_version: "v2".to_string(), allow_offline_heuristic: false };
        // Point to an unreachable localhost port to simulate provider failure
        let bad_live = LlmBackend::new(LlmSpec::OpenAi {
            base_url: "http://127.0.0.1:1".to_string(),
            api_key_env: "RSIM_NONEXISTENT_KEY_12345".to_string(),
        });
        let engine = JudgeEngine::open_with_config(&tmp, cfg, None);
        let res = engine
            .evaluate_rubric(
                "policy",
                "check policy",
                0.7,
                &[json!({"role": "assistant", "content": "all set"})],
                &[],
                &serde_json::Map::new(),
                Some(&bad_live),
                true,
            )
            .await;

        assert!(res.is_err(), "live judge failure MUST fail closed, never fall back to heuristic!");
        // Ensure nothing was written to judge-cache
        let cache_files: Vec<_> = std::fs::read_dir(tmp.join("judge-cache")).unwrap().flatten().collect();
        assert!(cache_files.is_empty(), "failed judge verdict MUST NOT be cached!");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn cached_judgments_must_match_the_check_and_have_a_valid_score() {
        let dir = tempfile::tempdir().unwrap();
        let config = JudgeConfig { allow_offline_heuristic: true, ..Default::default() };
        let judge = JudgeEngine::open_with_config(dir.path(), config, None);
        let tables = serde_json::Map::new();
        let first = judge.evaluate_rubric("a|b", "c", 0.5, &[], &[], &tables, None, true).await.unwrap();
        let second = judge.evaluate_rubric("a", "b|c", 0.5, &[], &[], &tables, None, true).await.unwrap();
        assert!(!second.cache_hit);
        assert_eq!(second.rubric_id, "a");

        let key = compute_judge_key("a|b", "c", &[], &[], &tables, "offline-test-double-v2", JUDGE_PROMPT_VERSION, JUDGE_SYSTEM_PROMPT);
        judge.save_cached(&key, &JudgeVerdict { score: 2.0, ..first });
        let repaired = judge.evaluate_rubric("a|b", "c", 0.5, &[], &[], &tables, None, true).await.unwrap();
        assert!(!repaired.cache_hit && !repaired.passed);
        let unconfigured = JudgeEngine::open(dir.path());
        assert!(unconfigured.evaluate_rubric("a|b", "c", 0.5, &[], &[], &tables, None, true).await.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cache_files_cannot_be_redirected_through_links() {
        let dir = tempfile::tempdir().unwrap();
        let judge = JudgeEngine::open(dir.path());
        let path = dir.path().join("victim.json");
        let saved = evaluate_offline_rubric(RubricCase::bare("r1", "safe", 0.75, &serde_json::Map::new()), JUDGE_PROMPT_VERSION);
        let original = serde_json::to_vec(&saved).unwrap();
        std::fs::write(&path, &original).unwrap();
        let cache_entry = judge.cache_dir.join("key.json");
        std::os::unix::fs::symlink(&path, &cache_entry).unwrap();
        assert!(judge.load_cached("key").is_none());
        judge.save_cached("key", &JudgeVerdict { score: 1.0, ..saved });
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn cached_judge_verdict_charges_zero_cost_and_tokens() {
        let dir = std::env::temp_dir().join(format!("rsim_judge_cache_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = JudgeConfig {
            model: "gemini-2.5-flash".to_string(),
            prompt_version: JUDGE_PROMPT_VERSION.to_string(),
            allow_offline_heuristic: true,
        };
        let engine = JudgeEngine::open_with_config(&dir, cfg, None);
        let msgs = vec![json!({"role": "assistant", "content": "Order refunded cleanly."})];
        let world_tables = serde_json::Map::new();
        let key = compute_judge_key(
            "r1",
            "Must confirm refund",
            &msgs,
            &[],
            &world_tables,
            "offline-test-double-v2",
            JUDGE_PROMPT_VERSION,
            JUDGE_SYSTEM_PROMPT,
        );
        let paid = JudgeVerdict {
            rubric_id: "r1".to_string(),
            passed: true,
            score: 0.95,
            reasoning: "Confirmed refund".to_string(),
            judge_model: "gemini-2.5-flash".to_string(),
            judge_prompt_version: JUDGE_PROMPT_VERSION.to_string(),
            cache_hit: false,
            cost_usd: 0.0123,
            input_tokens: 450,
            output_tokens: 80,
        };
        engine.save_cached(&key, &paid);

        let hit = engine.evaluate_rubric("r1", "Must confirm refund", 0.7, &msgs, &[], &world_tables, None, true).await.unwrap();
        assert!(hit.cache_hit);
        assert!(hit.passed);
        assert_eq!(hit.cost_usd, 0.0);
        assert_eq!(hit.input_tokens, 0);
        assert_eq!(hit.output_tokens, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
