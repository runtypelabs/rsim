use crate::spec::{ToolMode, ToolSpec, WorldSpec};
use anyhow::{Context, Result, anyhow};
use rusqlite::types::{ToSql, Value as SqlValue, ValueRef};
use rusqlite::{Connection, MAIN_DB};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Pre-compiled, immutable base snapshot of a World.
/// Compiled once per run; forked into isolated in-memory SQLite worlds in ~50us per episode.
#[derive(Clone)]
pub struct WorldTemplate {
    pub base_snapshot: Arc<Vec<u8>>,
    pub tools: Arc<HashMap<String, ToolSpec>>,
    pub tool_list: Arc<Vec<ToolSpec>>,
    pub compile_us: u64,
}

debug_fields!(WorldTemplate, compile_us);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecResult {
    pub ok: bool,
    pub output: JsonValue,
    pub error: Option<String>,
    pub exec_us: u64,
    pub rows_affected: usize,
}

impl ToolExecResult {
    fn done(start: Instant, output: JsonValue, rows_affected: usize) -> Self {
        Self { ok: true, output, error: None, exec_us: crate::wire::duration_us(start.elapsed()), rows_affected }
    }

    fn failed(start: Instant, error: String) -> Self {
        Self {
            ok: false,
            output: JsonValue::Null,
            error: Some(error),
            exec_us: crate::wire::duration_us(start.elapsed()),
            rows_affected: 0,
        }
    }
}

pub struct WorldInstance {
    conn: Mutex<Connection>,
    tools: Arc<HashMap<String, ToolSpec>>,
    tool_list: Arc<Vec<ToolSpec>>,
    pub fork_us: u64,
}

debug_fields!(WorldInstance, fork_us);

impl WorldTemplate {
    pub fn compile(spec: &WorldSpec) -> Result<Self> {
        let start = Instant::now();
        let mut conn = Connection::open_in_memory().context("open in-memory template sqlite")?;
        conn.execute_batch(&spec.schema_sql).context("execute world schema_sql")?;
        conn.execute_batch(&spec.seed_sql).context("execute world seed_sql")?;

        if conn.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))? == 0 {
            conn.execute_batch("PRAGMA user_version=0")?;
        }
        let serialized = conn.serialize(MAIN_DB).context("serialize compiled world template")?;
        let base_snapshot = Arc::new(serialized.to_vec());

        let mut tools = HashMap::new();
        for tool in &spec.tools {
            anyhow::ensure!(tools.insert(tool.name.clone(), tool.clone()).is_none(), "duplicate tool name: {}", tool.name);
        }

        Ok(Self {
            base_snapshot,
            tools: Arc::new(tools),
            tool_list: Arc::new(spec.tools.clone()),
            compile_us: crate::wire::duration_us(start.elapsed()),
        })
    }

    /// Fork an isolated, writable in-memory SQLite world from the base snapshot.
    pub fn fork(&self) -> Result<WorldInstance> {
        self.fork_from_bytes(&self.base_snapshot)
    }

    /// Fork an isolated, writable in-memory SQLite world from an arbitrary turn-k snapshot.
    pub fn fork_from_bytes(&self, bytes: &[u8]) -> Result<WorldInstance> {
        let start = Instant::now();
        let mut conn = Connection::open_in_memory().context("open episode sqlite")?;
        let mut cursor = Cursor::new(bytes);
        conn.deserialize_read_exact(MAIN_DB, &mut cursor, bytes.len(), false).context("deserialize world snapshot")?;
        Ok(WorldInstance {
            conn: Mutex::new(conn),
            tools: Arc::clone(&self.tools),
            tool_list: Arc::clone(&self.tool_list),
            fork_us: crate::wire::duration_us(start.elapsed()),
        })
    }
}

impl WorldInstance {
    pub fn snapshot(&self) -> Result<Vec<u8>> {
        let mut conn = self.conn.lock().map_err(|_| anyhow!("world lock poisoned"))?;
        let data = conn.serialize(MAIN_DB).context("serialize world snapshot")?;
        Ok(data.to_vec())
    }

    pub fn list_tools_mcp(&self) -> JsonValue {
        let items: Vec<JsonValue> = self
            .tool_list
            .iter()
            .map(|t| {
                let schema = match &t.mode {
                    ToolMode::Recorded { input_schema } | ToolMode::Static { input_schema, .. } => JsonValue::Object(input_schema.clone()),
                    ToolMode::QueryRows(sql) | ToolMode::QueryOne(sql) | ToolMode::Execute(sql) => {
                        let mut props = Map::new();
                        let mut required = Vec::new();
                        for p in &sql.params {
                            props.insert(p.name.clone(), json!({"type": p.param_type, "description": p.description}));
                            if p.required {
                                required.push(&p.name);
                            }
                        }
                        json!({"type": "object", "properties": props, "required": required})
                    }
                };
                json!({
                    "name": t.name,
                    "description": t.description,
                    "annotations": {"readOnlyHint": t.read_only},
                    "inputSchema": schema
                })
            })
            .collect();
        json!({ "tools": items })
    }

    pub fn tool_mode(&self, name: &str) -> Option<&ToolMode> {
        self.tools.get(name).map(|t| &t.mode)
    }

    pub fn is_read_only(&self, tool_name: &str) -> bool {
        self.tools.get(tool_name).is_some_and(|t| t.read_only)
    }

    pub fn call_tool(&self, name: &str, args: &JsonValue) -> ToolExecResult {
        let start = Instant::now();
        let Some(spec) = self.tools.get(name) else {
            return ToolExecResult::failed(start, format!("unknown tool: {name}"));
        };

        let sql_tool = match &spec.mode {
            ToolMode::Recorded { .. } => return ToolExecResult::failed(start, format!("recording_miss: no recorded call for '{name}'")),
            ToolMode::Static { response, .. } => return ToolExecResult::done(start, response.clone(), 0),
            ToolMode::QueryRows(sql) | ToolMode::QueryOne(sql) | ToolMode::Execute(sql) => sql,
        };

        let Ok(conn) = self.conn.lock() else {
            return ToolExecResult::failed(start, "world lock poisoned".to_string());
        };

        // Bind named parameters (:param) that appear in spec.sql from the JSON args object
        let mut owned_params: Vec<(String, SqlValue)> = Vec::new();
        for p in &sql_tool.params {
            let key = format!(":{}", p.name);
            if !sql_tool.sql.contains(&key) {
                continue;
            }
            let val = args.get(&p.name).map_or(SqlValue::Null, json_to_sql_value);
            owned_params.push((key, val));
        }
        let param_refs: Vec<(&str, &dyn ToSql)> = owned_params.iter().map(|(k, v)| -> (&str, &dyn ToSql) { (k.as_str(), v) }).collect();

        if matches!(spec.mode, ToolMode::Execute(_)) {
            match conn.execute(&sql_tool.sql, param_refs.as_slice()) {
                Ok(changed) => ToolExecResult::done(start, json!({"ok": true, "rows_affected": changed}), changed),
                Err(e) => ToolExecResult::failed(start, format!("tool execute error: {e}")),
            }
        } else {
            let res = (|| -> Result<JsonValue> {
                let mut stmt = conn.prepare(&sql_tool.sql)?;
                let col_names: Vec<String> = stmt.column_names().map(str::to_string).collect();
                let mut rows = stmt.query(param_refs.as_slice())?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_object(&col_names, row)?);
                }
                if matches!(spec.mode, ToolMode::QueryOne(_)) {
                    Ok(out.into_iter().next().unwrap_or(JsonValue::Null))
                } else {
                    Ok(JsonValue::Array(out))
                }
            })();

            match res {
                Ok(output) => ToolExecResult::done(start, output, 0),
                Err(e) => ToolExecResult::failed(start, format!("tool sql error: {e}")),
            }
        }
    }

    /// Execute an arbitrary read-only SQL scalar query for deterministic Tier-0 assertions.
    pub fn query_scalar(&self, sql: &str) -> Result<String> {
        let conn = self.conn.lock().map_err(|_| anyhow!("world lock poisoned"))?;
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let v = sql_ref_to_json(row.get_ref(0)?);
            Ok(match v {
                JsonValue::String(s) => s,
                JsonValue::Null => "NULL".to_string(),
                other => other.to_string(),
            })
        } else {
            Ok("NO_ROWS".to_string())
        }
    }

    /// Dump all user tables for `rsim inspect` / `rsim fork` world-state diffs.
    pub fn dump_tables(&self) -> Result<Map<String, JsonValue>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("world lock poisoned"))?;
        let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?;
        let table_names: Vec<String> = stmt.query_map([], |row| row.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;

        let mut dump = Map::new();
        for table in table_names {
            let mut q = conn.prepare(&format!("SELECT * FROM \"{table}\""))?;
            let cols: Vec<String> = q.column_names().map(str::to_string).collect();
            let mut rows = q.query([])?;
            let mut arr = Vec::new();
            while let Some(row) = rows.next()? {
                arr.push(row_object(&cols, row)?);
            }
            dump.insert(table, JsonValue::Array(arr));
        }
        Ok(dump)
    }
}

fn row_object(columns: &[String], row: &rusqlite::Row<'_>) -> rusqlite::Result<JsonValue> {
    let mut object = Map::new();
    for (i, column) in columns.iter().enumerate() {
        object.insert(column.clone(), sql_ref_to_json(row.get_ref(i)?));
    }
    Ok(JsonValue::Object(object))
}

fn json_to_sql_value(v: &JsonValue) -> SqlValue {
    match v {
        JsonValue::Null => SqlValue::Null,
        JsonValue::Bool(b) => SqlValue::Integer(i64::from(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                SqlValue::Real(f)
            } else {
                SqlValue::Text(n.to_string())
            }
        }
        JsonValue::String(s) => SqlValue::Text(s.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

fn sql_ref_to_json(v: ValueRef<'_>) -> JsonValue {
    match v {
        ValueRef::Null => JsonValue::Null,
        ValueRef::Integer(i) => JsonValue::from(i),
        ValueRef::Real(f) => JsonValue::from(f),
        ValueRef::Text(bytes) => JsonValue::String(String::from_utf8_lossy(bytes).to_string()),
        ValueRef::Blob(bytes) => JsonValue::String(hex::encode(bytes)),
    }
}
