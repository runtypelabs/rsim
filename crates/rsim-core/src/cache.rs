use crate::guards::RuntimeGuard;
use crate::intercept::ToolObservation;
use crate::pack::EpisodeRecord;
use crate::sync::LockExt;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

/// Cached episode transcript + world snapshots before validator grading,
/// allowing validator/rubric/script edits to regrade without re-running target LLMs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedGeneration {
    pub record: EpisodeRecord,
    #[serde(default = "ToolObservation::complete")]
    pub tools_observable: ToolObservation,
}

#[test]
fn attempt_episode_cache_reads_writes_and_stays_within_its_page_limit() {
    let cache = EpisodeCache::attempt().unwrap();
    let insert = "INSERT INTO episode_cache VALUES (?1, ?2, ?3)";
    let select = "SELECT payload_json FROM episode_cache WHERE cache_key = ?1";
    cache.put_payload(insert, "a", &"conversation");
    assert_eq!(cache.get_payload::<String>(select, "a").as_deref(), Some("conversation"));
    assert!(EpisodeCache::attempt().unwrap().get_payload::<String>(select, "a").is_none());
    cache.put_payload(insert, "large", &"z".repeat(4 * 1024 * 1024));
    assert!(cache.get_payload::<String>(select, "large").is_none());
    assert!(cache.get_payload::<String>(select, "a").is_some());
    cache.put_payload(insert, "b", &"next");
    assert_eq!(cache.get_payload::<String>(select, "b").as_deref(), Some("next"));
}

/// Cached episode indexed by its turn-0 causal surface key (schema, seed, tool catalog, prompt,
/// model, skills, memory, wire mutations), enabling safe mid-episode prefix reuse when only
/// invocation-time tool handlers, runtime guards, or error envelopes change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedPrefix {
    pub handler_digests: BTreeMap<String, String>,
    #[serde(default)]
    pub guards: Vec<RuntimeGuard>,
    #[serde(default)]
    pub guards_decision_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_envelope_hint: Option<String>,
    pub generation: CachedGeneration,
}

pub struct EpisodeCache {
    conn: Mutex<Connection>,
}

debug_fields!(EpisodeCache);

impl EpisodeCache {
    pub(crate) fn attempt() -> Result<Self> {
        // One private database per attempt. Refuse new pages past 4 MiB, never spill transcripts to the shared data directory.
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA page_size=4096; PRAGMA max_page_count=1024; PRAGMA temp_store=MEMORY;")?;
        Self::initialize(conn)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path).with_context(|| format!("open cache db {}", path.display()))?;
        Self::initialize(conn)
    }

    fn initialize(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS episode_cache (
                 cache_key TEXT PRIMARY KEY,
                 created_at TEXT NOT NULL,
                 payload_json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS generation_cache (
                 gen_key TEXT PRIMARY KEY,
                 created_at TEXT NOT NULL,
                 payload_json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS prefix_cache (
                 prefix_key TEXT PRIMARY KEY,
                 created_at TEXT NOT NULL,
                 payload_json TEXT NOT NULL
             );",
        )?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub(crate) fn existing(path: &Path) -> Option<Self> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        Some(Self { conn: Mutex::new(conn) })
    }

    pub fn get(&self, key: &str) -> Option<EpisodeRecord> {
        let mut rec: EpisodeRecord = self.get_payload("SELECT payload_json FROM episode_cache WHERE cache_key = ?1", key)?;
        rec.provenance.as_ref()?;
        rec.cache_hit = true;
        Some(rec)
    }

    pub fn put(&self, key: &str, record: &EpisodeRecord) {
        self.put_payload("INSERT OR REPLACE INTO episode_cache (cache_key, created_at, payload_json) VALUES (?1, ?2, ?3)", key, record);
    }

    pub fn has_generation(&self, gen_key: &str) -> bool {
        let sql = "SELECT 1 FROM generation_cache WHERE gen_key = ?1 AND json_type(payload_json, '$.record.provenance') = 'object'";
        self.conn.locked().query_row(sql, params![gen_key], |_| Ok(())).is_ok()
    }

    pub fn get_generation(&self, gen_key: &str) -> Option<CachedGeneration> {
        self.get_payload::<CachedGeneration>("SELECT payload_json FROM generation_cache WHERE gen_key = ?1", gen_key)
            .filter(|generation| generation.record.provenance.is_some())
    }

    pub fn put_generation(&self, gen_key: &str, generation: &CachedGeneration) {
        self.put_payload(
            "INSERT OR REPLACE INTO generation_cache (gen_key, created_at, payload_json) VALUES (?1, ?2, ?3)",
            gen_key,
            generation,
        );
    }

    pub fn get_prefix(&self, prefix_key: &str) -> Option<CachedPrefix> {
        self.get_payload::<CachedPrefix>("SELECT payload_json FROM prefix_cache WHERE prefix_key = ?1", prefix_key)
            .filter(|prefix| prefix.generation.record.provenance.is_some())
    }

    pub fn put_prefix(&self, prefix_key: &str, prefix: &CachedPrefix) {
        self.put_payload(
            "INSERT OR REPLACE INTO prefix_cache (prefix_key, created_at, payload_json) VALUES (?1, ?2, ?3)",
            prefix_key,
            prefix,
        );
    }

    fn get_payload<T: serde::de::DeserializeOwned>(&self, sql: &str, key: &str) -> Option<T> {
        let conn = self.conn.lock().ok()?;
        let raw: String = conn.query_row(sql, params![key], |row| row.get(0)).optional().ok()??;
        serde_json::from_str(&raw).ok()
    }

    fn put_payload(&self, sql: &str, key: &str, payload: &impl serde::Serialize) {
        if let Ok(json) = serde_json::to_string(payload)
            && let Ok(conn) = self.conn.lock()
        {
            let _ = conn.execute(sql, params![key, chrono::Utc::now().to_rfc3339(), json]);
        }
    }
}
