use crate::json::JsonExt;
use crate::llm::{ModelPricing, load_model_pricing_file};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MODELS_DEV_API_URL: &str = "https://models.dev/api.json";
const DEFAULT_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
const FETCH_CONNECT_TIMEOUT_SECS: u64 = 3;
const FETCH_TOTAL_TIMEOUT_SECS: u64 = 5;

const CANONICAL_PROVIDERS: &[&str] =
    &["openai", "anthropic", "google", "deepseek", "xai", "mistral", "groq", "mixlayer", "cloudflare-workers-ai"];

/// Remote pricing catalog source for CLI runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PricingSource {
    /// Fetch `models.dev` by default unless overridden via `--pricing-url` or `RSIM_PRICING_URL`.
    #[default]
    Auto,
    /// Fetch `https://models.dev/api.json` directly.
    ModelsDev,
    /// Skip remote pricing fetches; rely only on explicit overrides and offline defaults.
    None,
}

impl PricingSource {
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("RSIM_PRICING_SOURCE").ok()?;
        raw.parse().ok()
    }
}

impl std::str::FromStr for PricingSource {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "models-dev" | "models_dev" | "modelsdev" => Ok(Self::ModelsDev),
            "none" | "off" => Ok(Self::None),
            _ => Err(format!("unknown pricing source {raw:?}; expected auto, models-dev, or none")),
        }
    }
}

/// CLI and environment knobs controlling dynamic model pricing resolution.
#[derive(Debug, Clone, Default)]
pub struct PricingOptions {
    pub source: Option<PricingSource>,
    pub url: Option<String>,
    pub file: Option<PathBuf>,
    pub no_fetch: bool,
}

/// Resolved pricing layers: `overrides` take precedence over `catalog`.
#[derive(Debug, Clone, Default)]
pub struct ResolvedPricing {
    pub catalog: BTreeMap<String, ModelPricing>,
    pub overrides: BTreeMap<String, ModelPricing>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PricingDiskCache {
    source_url: String,
    fetched_at_epoch_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    models: BTreeMap<String, ModelPricing>,
}

fn now_epoch_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub(crate) fn env_is_offline() -> bool {
    std::env::var("RSIM_OFFLINE").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

pub fn pricing_cache_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("RSIM_PRICING_CACHE_PATH")
        && !explicit.trim().is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    let base = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .ok()?;
    Some(base.join("rsim").join("pricing-cache.json"))
}

fn user_override_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        paths.push(PathBuf::from(xdg).join("rsim").join("pricing.json"));
    } else if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        paths.push(home.join(".config").join("rsim").join("pricing.json"));
        paths.push(home.join(".rsim").join("pricing.json"));
    }
    paths
}

fn load_user_global_overrides() -> BTreeMap<String, ModelPricing> {
    let mut out = BTreeMap::new();
    for path in user_override_paths() {
        if path.exists() {
            match load_model_pricing_file(&path) {
                Ok(map) => out.extend(map),
                Err(err) => {
                    eprintln!("rsim: ignoring unreadable pricing file {}: {err:#}", path.display());
                }
            }
        }
    }
    out
}

/// Selects the public pricing catalog from the CLI flags and environment.
pub fn resolve_catalog_url(opts: &PricingOptions) -> Option<String> {
    // An explicit URL wins, the flag before the environment; a blank one is ignored.
    let explicit = [opts.url.clone(), std::env::var("RSIM_PRICING_URL").ok()];
    if let Some(url) = explicit.iter().flatten().map(|url| url.trim()).find(|url| !url.is_empty()) {
        return Some(url.to_string());
    }
    let source = opts.source.or_else(PricingSource::from_env).unwrap_or(PricingSource::Auto);
    match source {
        PricingSource::None => None,
        PricingSource::Auto | PricingSource::ModelsDev => Some(MODELS_DEV_API_URL.to_string()),
    }
}

fn finite_nonneg(value: Option<&JsonValue>) -> Option<f64> {
    let n = value?.as_f64()?;
    if n.is_finite() && n >= 0.0 { Some(n) } else { None }
}

/// Reads the four per-million rates under the given `[input, output, cache_write, cache_read]` keys.
/// A missing cache rate falls back to the input rate.
fn parse_rates(obj: &JsonValue, [input, output, cache_write, cache_read]: [&str; 4]) -> Option<ModelPricing> {
    let input_per_m = finite_nonneg(obj.get(input))?;
    Some(ModelPricing {
        input_per_m,
        output_per_m: finite_nonneg(obj.get(output))?,
        cache_write_per_m: finite_nonneg(obj.get(cache_write)).unwrap_or(input_per_m),
        cache_read_per_m: finite_nonneg(obj.get(cache_read)).unwrap_or(input_per_m),
    })
}

fn parse_flat_pricing_entry(obj: &JsonValue) -> Option<ModelPricing> {
    parse_rates(obj, ["input_per_m", "output_per_m", "cache_write_per_m", "cache_read_per_m"])
}

/// Parses `{ "models": { id: ModelPricing } }`, `models.dev/api.json`, or flat `{ id: ModelPricing }` payloads.
#[must_use]
pub fn parse_pricing_payload(value: &JsonValue) -> BTreeMap<String, ModelPricing> {
    let Some(root) = value.as_object() else {
        return BTreeMap::new();
    };
    let flat = |entries: &serde_json::Map<String, JsonValue>| -> BTreeMap<String, ModelPricing> {
        entries.iter().filter_map(|(id, entry)| Some((id.clone(), parse_flat_pricing_entry(entry)?))).collect()
    };
    if let Some(models) = root.get("models").and_then(|v| v.as_object()) {
        return flat(models);
    }
    let mut out = flat(root);
    if !out.is_empty() {
        return out;
    }

    let mut bare_from_canonical = BTreeMap::new();
    let mut bare_fallback = BTreeMap::new();
    for (provider_key, provider_val) in root {
        let Some(models) = provider_val.get("models").and_then(|v| v.as_object()) else {
            continue;
        };
        let provider_id = provider_val.text("id").unwrap_or(provider_key.as_str());
        let is_canonical = CANONICAL_PROVIDERS.contains(&provider_id);
        for (model_key, model_val) in models {
            let Some(cost) = model_val.get("cost") else { continue };
            let Some(rates) = parse_rates(cost, ["input", "output", "cache_write", "cache_read"]) else { continue };
            let model_id = model_val.text("id").unwrap_or(model_key.as_str());
            out.insert(format!("{provider_id}/{model_id}"), rates);
            out.insert(format!("{provider_id}:{model_id}"), rates);
            if is_canonical {
                bare_from_canonical.entry(model_id.to_string()).or_insert(rates);
            } else {
                bare_fallback.entry(model_id.to_string()).or_insert(rates);
            }
        }
    }
    for (id, rates) in bare_fallback {
        out.entry(id).or_insert(rates);
    }
    for (id, rates) in bare_from_canonical {
        out.insert(id, rates);
    }
    out
}

fn read_disk_cache(path: &Path) -> Option<PricingDiskCache> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_disk_cache(path: &Path, cache: &PricingDiskCache) {
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(cache) else { return };
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

async fn fetch_or_load_remote_catalog(
    url: &str,
    cache_path: Option<&Path>,
    ttl_secs: u64,
    no_fetch: bool,
) -> BTreeMap<String, ModelPricing> {
    let now = now_epoch_secs();
    let cached = cache_path.and_then(read_disk_cache).filter(|c| c.source_url == url);
    if let Some(ref c) = cached {
        let fresh = now.saturating_sub(c.fetched_at_epoch_secs) < ttl_secs;
        if fresh || no_fetch {
            return c.models.clone();
        }
    }
    if no_fetch {
        return BTreeMap::new();
    }

    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(FETCH_CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(FETCH_TOTAL_TIMEOUT_SECS))
        .user_agent(concat!("rsim/", env!("CARGO_PKG_VERSION")))
        .build()
    else {
        return cached.map_or_default(|c| c.models);
    };

    let mut req = client.get(url);
    if let Some(etag) = cached.as_ref().and_then(|c| c.etag.as_deref()) {
        req = req.header("if-none-match", etag);
    }

    match req.send().await {
        Ok(resp) if resp.status().as_u16() == 304 => {
            if let Some(mut c) = cached {
                c.fetched_at_epoch_secs = now;
                if let Some(path) = cache_path {
                    write_disk_cache(path, &c);
                }
                return c.models;
            }
            BTreeMap::new()
        }
        Ok(resp) if resp.status().is_success() => {
            let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok()).map(std::string::ToString::to_string);
            match resp.json::<JsonValue>().await {
                Ok(json) => {
                    let models = parse_pricing_payload(&json);
                    if !models.is_empty()
                        && let Some(path) = cache_path
                    {
                        write_disk_cache(
                            path,
                            &PricingDiskCache { source_url: url.to_string(), fetched_at_epoch_secs: now, etag, models: models.clone() },
                        );
                    }
                    models
                }
                Err(_) => cached.map_or_default(|c| c.models),
            }
        }
        _ => cached.map_or_default(|c| c.models),
    }
}

/// Whether executing with these options would attempt a network refresh that a preview cannot make.
pub fn needs_catalog_refresh(opts: &PricingOptions) -> bool {
    if opts.no_fetch || env_is_offline() {
        return false;
    }
    let Some(url) = resolve_catalog_url(opts) else {
        return false;
    };
    pricing_cache_path()
        .as_deref()
        .and_then(read_disk_cache)
        .is_none_or(|c| c.source_url != url || now_epoch_secs().saturating_sub(c.fetched_at_epoch_secs) >= DEFAULT_CACHE_TTL_SECS)
}

/// Resolves the remote pricing catalog (cached) plus user-global and CLI override files.
pub async fn resolve_cli_pricing(opts: &PricingOptions) -> Result<ResolvedPricing> {
    let mut overrides = load_user_global_overrides();
    if let Some(ref file) = opts.file {
        overrides.extend(load_model_pricing_file(file)?);
    }
    let no_fetch = opts.no_fetch || env_is_offline();
    let catalog = match resolve_catalog_url(opts) {
        Some(url) => fetch_or_load_remote_catalog(&url, pricing_cache_path().as_deref(), DEFAULT_CACHE_TTL_SECS, no_fetch).await,
        None => BTreeMap::new(),
    };
    Ok(ResolvedPricing { catalog, overrides })
}

/// Looks up a model in a catalog map using exact match, normalized separator, or bare suffix.
#[must_use]
pub fn lookup_catalog_pricing(catalog: &BTreeMap<String, ModelPricing>, model: &str) -> Option<ModelPricing> {
    let normalized = model.replace(':', "/");
    let bare = || catalog.get(normalized.rsplit_once('/')?.1);
    catalog.get(model).or_else(|| catalog.get(&normalized)).or_else(bare).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::HeaderMap, http::StatusCode, routing::get};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn parses_nested_models_pricing_payload() {
        let payload = json!({
            "generatedAt": "2026-12-10T00:00:00Z",
            "unit": "usd_per_1m_tokens",
            "models": {
                "mixlayer/qwen/qwen3.5-9b": {
                    "input_per_m": 0.25,
                    "output_per_m": 0.25,
                    "cache_write_per_m": 0.25,
                    "cache_read_per_m": 0.25
                },
                "bad-negative": {
                    "input_per_m": -1.0,
                    "output_per_m": 1.0
                }
            }
        });
        let map = parse_pricing_payload(&payload);
        assert_eq!(map.len(), 1);
        assert_eq!(map["mixlayer/qwen/qwen3.5-9b"].input_per_m, 0.25);
        assert_eq!(map["mixlayer/qwen/qwen3.5-9b"].output_per_m, 0.25);
    }

    #[test]
    fn parses_models_dev_payload_and_prefers_canonical_provider_for_bare_id() {
        let payload = json!({
            "openrouter": {
                "id": "openrouter",
                "models": {
                    "gpt-4o-mini": {
                        "id": "gpt-4o-mini",
                        "cost": { "input": 0.20, "output": 0.80 }
                    }
                }
            },
            "openai": {
                "id": "openai",
                "models": {
                    "gpt-4o-mini": {
                        "id": "gpt-4o-mini",
                        "cost": { "input": 0.15, "output": 0.60, "cache_read": 0.075 }
                    }
                }
            }
        });
        let map = parse_pricing_payload(&payload);
        assert_eq!(map["openai/gpt-4o-mini"].input_per_m, 0.15);
        assert_eq!(map["openai:gpt-4o-mini"].cache_read_per_m, 0.075);
        assert_eq!(map["openrouter/gpt-4o-mini"].input_per_m, 0.20);
        assert_eq!(map["gpt-4o-mini"].input_per_m, 0.15);
        assert_eq!(lookup_catalog_pricing(&map, "vercel:openai/gpt-4o-mini").unwrap().output_per_m, 0.60);
    }

    #[tokio::test]
    async fn caches_remote_pricing_on_disk_and_revalidates_with_etag() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let app = Router::new().route(
            "/pricing",
            get(move |headers: HeaderMap| {
                let hits = Arc::clone(&hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some("W/\"v1\"") {
                        return (StatusCode::NOT_MODIFIED, [("etag", "W/\"v1\"")], String::new());
                    }
                    let body = json!({
                        "generatedAt": "2026-12-10T00:00:00Z",
                        "unit": "usd_per_1m_tokens",
                        "models": {
                            "mixlayer/qwen/qwen3.5-9b": {
                                "input_per_m": 0.25,
                                "output_per_m": 0.25,
                                "cache_write_per_m": 0.25,
                                "cache_read_per_m": 0.25
                            }
                        }
                    })
                    .to_string();
                    (StatusCode::OK, [("etag", "W/\"v1\"")], body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!("rsim-pricing-cache-{}", uuid::Uuid::new_v4()));
        let cache_file = dir.join("pricing-cache.json");
        let url = format!("http://{addr}/pricing");

        let first = fetch_or_load_remote_catalog(&url, Some(&cache_file), 3600, false).await;
        assert_eq!(first["mixlayer/qwen/qwen3.5-9b"].input_per_m, 0.25);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let second = fetch_or_load_remote_catalog(&url, Some(&cache_file), 3600, false).await;
        assert_eq!(second["mixlayer/qwen/qwen3.5-9b"].output_per_m, 0.25);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "fresh cache must avoid network");

        let revalidated = fetch_or_load_remote_catalog(&url, Some(&cache_file), 0, false).await;
        assert_eq!(revalidated["mixlayer/qwen/qwen3.5-9b"].input_per_m, 0.25);
        assert_eq!(hits.load(Ordering::SeqCst), 2, "expired cache revalidates with ETag 304");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
