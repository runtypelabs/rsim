use super::JudgeVerdict;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

// Never retain transcripts. Once full, continue serving existing keys but grade new evidence uncached.
const MAX_ENTRIES: usize = 512;
const MAX_TEXT_BYTES: usize = 8 * 1024;
type Slot = Arc<AsyncMutex<Entry>>;

#[derive(Default)]
pub(super) enum Entry {
    #[default]
    Vacant,
    Unresolved,
    Ready(JudgeVerdict),
}

#[derive(Default)]
pub(super) struct RunCache {
    entries: Mutex<HashMap<[u8; 32], Slot>>,
}

impl RunCache {
    /// Serialize a typed tuple to avoid delimiter collisions. A failed serialization is not a cache key.
    pub(super) async fn lock(&self, inputs: &impl Serialize) -> Option<OwnedMutexGuard<Entry>> {
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, inputs).ok()?;
        let key: [u8; 32] = hash.finalize().into();
        let slot = {
            let mut entries = self.entries.lock().ok()?;
            if entries.len() >= MAX_ENTRIES { Arc::clone(entries.get(&key)?) } else { Arc::clone(entries.entry(key).or_default()) }
        };
        // Only identical judgments wait for each other. The first successful caller accounts for the actual charge.
        Some(slot.lock_owned().await)
    }
}

pub(super) fn fits(verdict: &JudgeVerdict) -> bool {
    verdict.rubric_id.len() + verdict.reasoning.len() + verdict.judge_model.len() + verdict.judge_prompt_version.len() <= MAX_TEXT_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::{JudgeEngine, RubricCase};
    use crate::llm::LlmBackend;
    use crate::spec::LlmSpec;
    use axum::{Json, Router, routing::post};
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    #[tokio::test]
    async fn concurrent_identical_evidence_shares_only_a_successful_verdict_and_one_charge() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let n = seen.fetch_add(1, Ordering::SeqCst);
                async move {
                    let content = if n == 0 { "invalid" } else { r#"{"score":0.8,"reasoning":"ok"}"# };
                    (
                        [("x-runtype-cost-microusd", "420")],
                        Json(json!({
                            "choices":[{"message":{"role":"assistant","content":content}}],
                            "usage":{"prompt_tokens":42,"completion_tokens":7}
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = LlmBackend::with_keys(
            LlmSpec::OpenAi { base_url: url, api_key_env: "TEST_JUDGE".into() },
            [("TEST_JUDGE".into(), "synthetic".into())].into(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mut judge = JudgeEngine::open(dir.path());
        judge.enable_run_cache();
        let spent = AtomicU64::new(0);
        let tables = serde_json::Map::default();
        let call = |threshold| {
            judge.evaluate_budgeted(RubricCase::bare("r", "check", threshold, &tables), Some(&backend), false, Some((&spent, 1_000_000)))
        };
        assert!(call(0.5).await.is_err_and(|f| f.usage.is_some_and(|u| u.cost_microdollars == 420)));
        let (lower, higher) = tokio::join!(call(0.5), call(0.9));
        let lower = lower.map_err(|e| e.error).unwrap();
        let higher = higher.map_err(|e| e.error).unwrap();
        assert!(lower.passed && !higher.passed);
        assert_ne!(lower.cache_hit, higher.cache_hit);
        assert_eq!(lower.input_tokens + higher.input_tokens, 42);
        assert_eq!(lower.output_tokens + higher.output_tokens, 7);
        assert_eq!(lower.cost_usd + higher.cost_usd, 0.00042);
        assert_eq!(spent.load(Ordering::SeqCst), 840);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(judge.stats(), (1, 2));
        assert_eq!(std::fs::read_dir(&judge.cache_dir).unwrap().count(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn a_waiter_does_not_repeat_an_unresolved_call() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                seen.fetch_add(1, Ordering::SeqCst);
                async { "incomplete response" }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = LlmBackend::with_keys(
            LlmSpec::OpenAi { base_url: url, api_key_env: "TEST_JUDGE".into() },
            [("TEST_JUDGE".into(), "synthetic".into())].into(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mut judge = JudgeEngine::open(dir.path());
        judge.enable_run_cache();
        let spent = AtomicU64::new(0);
        let tables = serde_json::Map::default();
        let call =
            || judge.evaluate_budgeted(RubricCase::bare("r", "check", 0.5, &tables), Some(&backend), false, Some((&spent, 1_000_000)));
        let (a, b) = tokio::join!(call(), call());
        assert!(a.is_err() && b.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(judge.stats(), (0, 1));
        assert!(spent.load(Ordering::SeqCst) > 0);
        server.abort();
    }

    #[tokio::test]
    async fn run_cache_has_no_disk_fallback_and_keys_bind_rubric_model_prompt_and_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::judge::JudgeConfig { allow_offline_heuristic: true, ..Default::default() };
        let mut judge = JudgeEngine::open_with_config(dir.path(), config, None);
        let empty = serde_json::Map::default();
        let seeded = judge.evaluate_rubric("a|b", "c", 0.5, &[], &[], &empty, None, true).await.unwrap();
        assert!(!seeded.cache_hit);
        judge.enable_run_cache();
        assert!(!judge.evaluate_rubric("a|b", "c", 0.5, &[], &[], &empty, None, true).await.unwrap().cache_hit);
        assert!(judge.evaluate_rubric("a|b", "c", 0.5, &[], &[], &empty, None, false).await.unwrap().cache_hit);
        assert!(!judge.evaluate_rubric("a", "b|c", 0.5, &[], &[], &empty, None, false).await.unwrap().cache_hit);
        let messages = [json!({"role":"assistant","content":"hello"})];
        assert!(!judge.evaluate_rubric("a|b", "c", 0.5, &messages, &[], &empty, None, false).await.unwrap().cache_hit);
        judge.config.model = "different".into();
        assert!(!judge.evaluate_rubric("a|b", "c", 0.5, &[], &[], &empty, None, false).await.unwrap().cache_hit);
        judge.config.prompt_version = "vNext".into();
        assert!(!judge.evaluate_rubric("a|b", "c", 0.5, &[], &[], &empty, None, false).await.unwrap().cache_hit);
        assert_eq!(std::fs::read_dir(&judge.cache_dir).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn memory_is_bounded_and_existing_keys_remain_available() {
        let cache = RunCache::default();
        for n in 0..MAX_ENTRIES {
            assert!(cache.lock(&n).await.is_some());
        }
        assert!(cache.lock(&MAX_ENTRIES).await.is_none());
        assert!(cache.lock(&0usize).await.is_some());
        let large = JudgeVerdict {
            rubric_id: "id".into(),
            passed: true,
            score: 1.0,
            reasoning: "a".repeat(MAX_TEXT_BYTES),
            judge_model: "model".into(),
            judge_prompt_version: "v1".into(),
            cache_hit: false,
            cost_usd: 0.0,
            input_tokens: 0,
            output_tokens: 0,
        };
        assert!(!fits(&large));
    }
}
