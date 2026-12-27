use crate::spec::{ToolMode, ToolSpec, WorldSpec};
use anyhow::{Context, Result, anyhow};
use rusqlite::types::{ToSql, Value as SqlValue, ValueRef};
use rusqlite::{Connection, MAIN_DB, Statement};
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
            match execute_sql(&conn, &sql_tool.sql, param_refs.as_slice()) {
                Ok((output, changed)) => ToolExecResult::done(start, output, changed),
                Err(e) => ToolExecResult::failed(start, format!("tool execute error: {e}")),
            }
        } else {
            let res = (|| -> Result<JsonValue> {
                let out = all_rows(&mut conn.prepare(&sql_tool.sql)?, param_refs.as_slice())?;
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
            let sql = format!("SELECT * FROM \"{}\"", table.replace('"', "\"\""));
            let rows = all_rows(&mut conn.prepare(&sql)?, &[])?;
            dump.insert(table, JsonValue::Array(rows));
        }
        Ok(dump)
    }
}

fn all_rows(stmt: &mut Statement<'_>, params: &[(&str, &dyn ToSql)]) -> rusqlite::Result<Vec<JsonValue>> {
    let columns: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(row_object(&columns, row)?);
    }
    Ok(out)
}

fn execute_sql(conn: &Connection, sql: &str, params: &[(&str, &dyn ToSql)]) -> rusqlite::Result<(JsonValue, usize)> {
    let mut stmt = conn.prepare(sql)?;
    // INVARIANT: `Statement::execute` rejects a RETURNING clause only after the write, so its rows are read instead.
    if stmt.column_count() > 0 && !stmt.readonly() {
        let rows = all_rows(&mut stmt, params)?;
        let changed = usize::try_from(conn.changes()).unwrap_or(usize::MAX);
        return Ok((json!({"ok": true, "rows_affected": changed, "rows": rows}), changed));
    }
    let changed = stmt.execute(params)?;
    Ok((json!({"ok": true, "rows_affected": changed}), changed))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn world(schema: &str, tools: JsonValue) -> WorldInstance {
        let spec: WorldSpec = serde_json::from_value(json!({"schema_sql": schema, "tools": tools})).unwrap();
        WorldTemplate::compile(&spec).unwrap().fork().unwrap()
    }

    #[test]
    fn a_write_with_a_returning_clause_succeeds_once_and_answers_with_its_rows() {
        let tool = |name: &str, sql: &str| json!({"name": name, "description": name, "mode": "execute", "sql": sql, "params": []});
        let world = world(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT);",
            json!([
                tool("add", "INSERT INTO t (a) VALUES ('x'), ('y') RETURNING id"),
                tool("plain", "UPDATE t SET a = 'z'"),
                tool("read", "SELECT * FROM t"),
            ]),
        );
        let added = world.call_tool("add", &json!({}));
        assert!(added.ok, "{:?}", added.error);
        assert_eq!(added.output, json!({"ok": true, "rows_affected": 2, "rows": [{"id": 1}, {"id": 2}]}));
        assert_eq!(world.dump_tables().unwrap()["t"].as_array().unwrap().len(), 2);
        assert_eq!(world.call_tool("plain", &json!({})).output, json!({"ok": true, "rows_affected": 2}));
        assert!(!world.call_tool("read", &json!({})).ok);
    }

    #[test]
    fn a_table_name_with_a_quote_does_not_break_the_dump() {
        let world = world("CREATE TABLE \"a\"\"b\" (x); INSERT INTO \"a\"\"b\" VALUES (1); CREATE TABLE plain (y);", json!([]));
        assert_eq!(JsonValue::Object(world.dump_tables().unwrap()), json!({"a\"b": [{"x": 1}], "plain": []}));
    }

    #[test]
    fn long_decimal_numbers_keep_their_last_digit() {
        assert_eq!(serde_json::from_str::<f64>("92.00864349327219").unwrap().to_bits(), 92.00864349327219_f64.to_bits());
    }
}
