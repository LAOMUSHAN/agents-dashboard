//! MiMo（MiMo Code CLI / Xiaomi MiMo 桌面端）用量索引器。
//!
//! 数据源为 `~/.local/share/mimocode/mimocode.db`（支持 `MIMO_DB_PATH` 覆盖）。
//! Xiaomi MiMo 桌面端与 CLI 共用同一个 SQLite 库，结构与 OpenCode / ZCode 早期表同源。
//!
//! 运行边界与 `dsh.rs` / `claude.rs` / `codex.rs` / `antigravity.rs` 一致：
//! - 没有常驻后台线程、定时器或文件 watcher；只在 `ensure_fresh` 被调用时工作。
//! - 调用方只在 App 运行、窗口可见时调用；App 退出后不再读盘。
//! - 只写共享索引库 `dsh-index.sqlite` 的 `mimo_*` 表；源库始终只读打开，绝不写回。
//!
//! 解析口径（经本机实测核验）：
//! - **严格剔除外部导入会话**：排除 `claude_import` 与 `external_import` 表中的 `session_id`
//!   （及递归其所有子会话），防止 MiMo Code 自动导入的 Claude Code 历史会话重复计费。
//! - **`input_tokens = input + cache_read`**：MiMo Code 的 `tokens.input` 不含缓存读
//!   （1,293/1,293 条非零记录严格满足 `total = input + output + reasoning + cache.read + cache.write`），
//!   必须加回以对齐统一查询层/计价的含缓存总 prompt 口径。
//! - **纯 LLM 耗时与 TTFT 还原**：
//!   - 含工具调用的消息中 `message.time.completed` 覆盖了工具执行窗口，扣除同消息内
//!     `part(type='tool').state.time` 的区间并集，得到真实纯 LLM `duration_ms`。
//!   - 首 token 时间优先取该消息首个 `reasoning` / `text` part 的 `data.time.start - message.time.created`，
//!     纯工具调用无文本/思考时回退 `step-start.time_created - message.time.created`，
//!     仅当 `0 < ttft < duration_ms` 时写入，使总速度、解码速度与 TTFT 完整可用。
//! - **错误与取消分类**：`error.name == "MessageAbortedError"` 记为 `cancelled`（`cancelled_by_user=1`），
//!   其余 `error` 记为 `error` 并提取 `error_type` / `error_message`。

use crate::error::AppError;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: &str = "2";
/// 单次 LLM 耗时上限（10 分钟），超过记 NULL 避免休眠或等待拉偏速度。
const MAX_LLM_DURATION_MS: i64 = 600_000;
/// 单次工具耗时上限（1 小时）。
const MAX_TOOL_DURATION_MS: i64 = 3_600_000;

/// 发现本机 MiMo 主库路径；支持 `MIMO_DB_PATH` 环境变量覆盖。
pub fn default_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("MIMO_DB_PATH") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("share")
        .join("mimocode")
        .join("mimocode.db")
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexStats {
    pub available: bool,
    pub sessions: i64,
    pub requests: i64,
    pub tools: i64,
    pub indexed_at: i64,
    pub last_error: Option<String>,
}

impl IndexStats {
    pub fn error(message: String) -> Self {
        IndexStats {
            available: false,
            sessions: 0,
            requests: 0,
            tools: 0,
            indexed_at: 0,
            last_error: Some(message),
        }
    }
}

pub struct MimoIndexer {
    source_db: PathBuf,
    index_db: PathBuf,
    min_interval: Duration,
    last_run: Option<Instant>,
    last_error: Option<String>,
    schema_ready: bool,
    last_stamp: Option<String>,
    last_stats: Option<IndexStats>,
    data_version: u64,
}

struct PartTiming {
    first_output_start: Option<i64>,
    step_start_ts: Option<i64>,
    tool_intervals: Vec<(i64, i64)>,
}

struct ToolRow {
    id: String,
    session_id: String,
    tool_name: String,
    status: String,
    started_at: i64,
    duration_ms: Option<i64>,
}

struct SessionRow {
    id: String,
    parent_id: Option<String>,
    directory: String,
    title: Option<String>,
}

struct ModelRow {
    id: String,
    session_id: String,
    model_id: String,
    provider_id: String,
    agent: Option<String>,
    status: String,
    started_at: i64,
    duration_ms: Option<i64>,
    ttft_ms: Option<i64>,
    input: i64,
    output: i64,
    reasoning: i64,
    cache_read: i64,
    cache_write: i64,
    cancelled_by_user: i64,
    error_type: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
}

impl MimoIndexer {
    pub fn new(source_db: PathBuf, index_db: PathBuf) -> Self {
        MimoIndexer {
            source_db,
            index_db,
            min_interval: Duration::from_secs(2),
            last_run: None,
            last_error: None,
            schema_ready: false,
            last_stamp: None,
            last_stats: None,
            data_version: 1,
        }
    }

    pub fn data_version(&self) -> u64 {
        self.data_version
    }

    pub fn ensure_fresh(&mut self, full: bool) -> Result<IndexStats, AppError> {
        if !full {
            if let Some(t) = self.last_run {
                if t.elapsed() < self.min_interval {
                    if let Some(cached) = &self.last_stats {
                        return Ok(cached.clone());
                    }
                    return self.stats();
                }
            }
        }
        if !self.source_db.exists() {
            let mut conn = self.open_index()?;
            self.init_schema(&mut conn, full)?;
            self.last_run = Some(Instant::now());
            let mut st = self.stats_with(&conn)?;
            st.available = st.requests > 0;
            self.last_stats = Some(st.clone());
            self.last_stamp = None;
            return Ok(st);
        }

        let stamp = source_stamp(&self.source_db);
        if !full && self.last_stamp.as_deref() == Some(stamp.as_str()) {
            if let Some(cached) = &self.last_stats {
                self.last_run = Some(Instant::now());
                return Ok(cached.clone());
            }
        }

        let mut conn = self.open_index()?;
        self.init_schema(&mut conn, full)?;
        self.last_run = Some(Instant::now());

        // 工具判错口径升级：不 bump SCHEMA_VERSION、不清历史总账，仅跳过 stamp 早退并走原按会话替换路径
        let tool_status_migrated = if full {
            true
        } else {
            conn.query_row(
                "SELECT value FROM mimo_meta WHERE key = 'tool_status_version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .as_deref()
                != Some("1")
        };

        if !full && !tool_status_migrated {
            let prev: Option<String> = conn
                .query_row("SELECT value FROM mimo_meta WHERE key = 'source_stamp'", [], |r| r.get(0))
                .optional()?;
            if prev.as_deref() == Some(stamp.as_str()) {
                self.last_stamp = Some(stamp);
                let st = self.stats_with(&conn)?;
                self.last_stats = Some(st.clone());
                return Ok(st);
            }
        }

        let (sessions, models, tools, imported_sids) = match read_mimo_source(&self.source_db) {
            Ok(data) => data,
            Err(e) => {
                self.last_error = Some(e.to_string());
                return Err(e);
            }
        };

        let tx = conn.transaction()?;
        // 非显式 full 重建时仅按源库当前存在的原生 session_id 替换，并剔除外部导入会话，
        // 避免 mimocode.db 删除旧会话时把历史真实用量从本地总账抹掉。
        if full {
            tx.execute_batch(
                "DELETE FROM mimo_session;
                 DELETE FROM mimo_model_usage;
                 DELETE FROM mimo_tool_usage;",
            )?;
        } else {
            let mut del_m = tx.prepare("DELETE FROM mimo_model_usage WHERE session_id = ?1")?;
            let mut del_t = tx.prepare("DELETE FROM mimo_tool_usage WHERE session_id = ?1")?;
            let mut del_s = tx.prepare("DELETE FROM mimo_session WHERE id = ?1")?;
            for sid in &imported_sids {
                del_m.execute([sid])?;
                del_t.execute([sid])?;
                del_s.execute([sid])?;
            }
            for s in &sessions {
                del_m.execute([&s.id])?;
                del_t.execute([&s.id])?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO mimo_session(id, parent_id, directory, title, task_type)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for s in &sessions {
                let task_type = if s.parent_id.is_some() {
                    "subagent_child"
                } else {
                    "interactive"
                };
                stmt.execute(params![s.id, s.parent_id, s.directory, s.title, task_type])?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO mimo_model_usage(
                    id, session_id, model_id, provider_id, agent, status,
                    started_at, duration_ms, time_to_first_token_ms,
                    input_tokens, output_tokens, reasoning_tokens,
                    cache_read_input_tokens, cache_creation_input_tokens,
                    retry_count, cancelled_by_user, context_exceeded,
                    error_type, error_code, error_message
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0,?15,0,?16,?17,?18)",
            )?;
            for m in &models {
                stmt.execute(params![
                    m.id,
                    m.session_id,
                    m.model_id,
                    m.provider_id,
                    m.agent,
                    m.status,
                    m.started_at,
                    m.duration_ms,
                    m.ttft_ms,
                    m.input,
                    m.output,
                    m.reasoning,
                    m.cache_read,
                    m.cache_write,
                    m.cancelled_by_user,
                    m.error_type,
                    m.error_code,
                    m.error_message,
                ])?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO mimo_tool_usage(id, session_id, tool_name, status, started_at, duration_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for t in &tools {
                stmt.execute(params![t.id, t.session_id, t.tool_name, t.status, t.started_at, t.duration_ms])?;
            }
        }
        for (k, v) in [
            ("schema_version", SCHEMA_VERSION.to_string()),
            ("source_stamp", stamp.clone()),
            ("last_indexed_at", now_ms().to_string()),
            ("tool_status_version", "1".to_string()),
        ] {
            tx.execute(
                "INSERT INTO mimo_meta(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![k, v],
            )?;
        }
        tx.commit()?;
        self.last_error = None;
        self.last_stamp = Some(stamp);
        self.data_version += 1;
        let st = self.stats_with(&conn)?;
        self.last_stats = Some(st.clone());
        Ok(st)
    }

    pub fn stats(&self) -> Result<IndexStats, AppError> {
        if let Some(cached) = &self.last_stats {
            return Ok(cached.clone());
        }
        let conn = self.open_index()?;
        ensure_tables(&conn)?;
        self.stats_with(&conn)
    }

    fn open_index(&self) -> Result<Connection, AppError> {
        if let Some(dir) = self.index_db.parent() {
            fs::create_dir_all(dir)
                .map_err(|e| AppError::Unavailable(format!("无法创建索引目录: {e}")))?;
        }
        let conn = Connection::open(&self.index_db)
            .map_err(|e| AppError::Unavailable(format!("无法打开索引库: {e}")))?;
        conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL;")?;
        Ok(conn)
    }

    fn init_schema(&mut self, conn: &mut Connection, full: bool) -> Result<(), AppError> {
        if self.schema_ready && !full {
            return Ok(());
        }
        ensure_tables(conn)?;
        let cur: Option<String> = conn
            .query_row("SELECT value FROM mimo_meta WHERE key = 'schema_version'", [], |r| r.get(0))
            .optional()?;
        if full || cur.as_deref() != Some(SCHEMA_VERSION) {
            let tx = conn.transaction()?;
            tx.execute_batch(
                "DELETE FROM mimo_session;
                 DELETE FROM mimo_model_usage;
                 DELETE FROM mimo_tool_usage;
                 DELETE FROM mimo_meta;",
            )?;
            tx.execute(
                "INSERT INTO mimo_meta(key, value) VALUES('schema_version', ?1)",
                [SCHEMA_VERSION],
            )?;
            tx.commit()?;
        }
        self.schema_ready = true;
        Ok(())
    }

    fn stats_with(&self, conn: &Connection) -> Result<IndexStats, AppError> {
        let sessions: i64 = conn.query_row("SELECT COUNT(*) FROM mimo_session", [], |r| r.get(0))?;
        let requests: i64 = conn.query_row("SELECT COUNT(*) FROM mimo_model_usage", [], |r| r.get(0))?;
        let tools: i64 = conn.query_row("SELECT COUNT(*) FROM mimo_tool_usage", [], |r| r.get(0))?;
        let indexed_at: i64 = conn
            .query_row("SELECT value FROM mimo_meta WHERE key = 'last_indexed_at'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        Ok(IndexStats {
            available: requests > 0,
            sessions,
            requests,
            tools,
            indexed_at,
            last_error: self.last_error.clone(),
        })
    }
}

/// 兜底建表：保证尚未扫描 MiMo 时统一查询视图也能创建。
pub fn ensure_tables(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mimo_meta(
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS mimo_session(
            id TEXT PRIMARY KEY,
            parent_id TEXT,
            directory TEXT NOT NULL DEFAULT '',
            title TEXT,
            task_type TEXT
         );
         CREATE TABLE IF NOT EXISTS mimo_model_usage(
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            model_id TEXT NOT NULL,
            provider_id TEXT NOT NULL,
            agent TEXT,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            duration_ms INTEGER,
            time_to_first_token_ms INTEGER,
            input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            reasoning_tokens INTEGER NOT NULL,
            cache_read_input_tokens INTEGER NOT NULL,
            cache_creation_input_tokens INTEGER NOT NULL,
            retry_count INTEGER NOT NULL DEFAULT 0,
            cancelled_by_user INTEGER NOT NULL DEFAULT 0,
            context_exceeded INTEGER NOT NULL DEFAULT 0,
            error_type TEXT,
            error_code TEXT,
            error_message TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_mimo_mu_time ON mimo_model_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_mimo_mu_session ON mimo_model_usage(session_id);
         CREATE TABLE IF NOT EXISTS mimo_tool_usage(
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL DEFAULT '',
            tool_name TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            duration_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_mimo_tu_time ON mimo_tool_usage(started_at);",
    )?;
    if !has_column(conn, "mimo_tool_usage", "session_id") {
        let _ = conn.execute(
            "ALTER TABLE mimo_tool_usage ADD COLUMN session_id TEXT NOT NULL DEFAULT ''",
            [],
        );
    }
    let _ = conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_mimo_tu_session ON mimo_tool_usage(session_id, started_at)",
        [],
    );
    Ok(())
}

/// MiMo 工具状态统一映射：state.status 为 completed 但 metadata.exit != 0（兼容 exitCode/exit_code）判为 error；
/// 用户取消优先判 cancelled（不受非零退出码干扰），进行中保持 running。
fn mimo_tool_status(v: &Value) -> String {
    let raw_status = v
        .pointer("/state/status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let meta_exit = v
        .pointer("/state/metadata/exit")
        .and_then(Value::as_i64)
        .or_else(|| v.pointer("/state/metadata/exitCode").and_then(Value::as_i64))
        .or_else(|| v.pointer("/state/metadata/exit_code").and_then(Value::as_i64));
    match raw_status {
        "error" => "error",
        "cancelled" | "aborted" => "cancelled",
        "pending" | "running" | "in_progress" => "running",
        _ if meta_exit.is_some_and(|c| c != 0) => "error",
        _ => "completed",
    }
    .to_string()
}

fn has_column(conn: &Connection, table: &str, col: &str) -> bool {
    if let Ok(mut st) = conn.prepare(&format!("PRAGMA table_info(\"{table}\")")) {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1)) {
            for c in rows.flatten() {
                if c == col {
                    return true;
                }
            }
        }
    }
    false
}

fn open_ro(path: &Path) -> Result<Connection, AppError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| AppError::Unavailable(format!("无法只读打开 MiMo 库 {}: {e}", path.display())))?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")?;
    Ok(conn)
}

fn source_stamp(db: &Path) -> String {
    let mut parts = Vec::new();
    for p in [db.to_path_buf(), PathBuf::from(format!("{}-wal", db.display()))] {
        if let Ok(m) = fs::metadata(&p) {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            parts.push(format!("{}:{mt}", m.len()));
        } else {
            parts.push("0:0".to_string());
        }
    }
    parts.join("|")
}

fn has_table(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
        [name],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn read_mimo_source(
    path: &Path,
) -> Result<(Vec<SessionRow>, Vec<ModelRow>, Vec<ToolRow>, Vec<String>), AppError> {
    let conn = open_ro(path)?;

    // 1. 收集外部导入会话（claude_import / external_import），防止与 Claude/其他源重复计费
    let mut direct_imported: HashSet<String> = HashSet::new();
    for tbl in ["claude_import", "external_import"] {
        if has_table(&conn, tbl) {
            let mut stmt = conn.prepare(&format!("SELECT session_id FROM \"{tbl}\""))?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for sid in rows.flatten() {
                direct_imported.insert(sid);
            }
        }
    }

    // 2. 读取所有会话并递归标记导入会话的子会话
    let mut all_sessions: Vec<SessionRow> = Vec::new();
    let mut parent_map: HashMap<String, Option<String>> = HashMap::new();
    if has_table(&conn, "session") {
        let mut stmt = conn.prepare(
            "SELECT id, parent_id, COALESCE(directory, ''), title FROM session",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SessionRow {
                id: r.get(0)?,
                parent_id: r.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
                directory: r.get(2)?,
                title: r.get::<_, Option<String>>(3)?.filter(|s| !s.trim().is_empty()),
            })
        })?;
        for s in rows {
            let s = s?;
            parent_map.insert(s.id.clone(), s.parent_id.clone());
            all_sessions.push(s);
        }
    }

    let is_imported = |sid: &str| -> bool {
        let mut seen = HashSet::new();
        let mut cur = Some(sid.to_string());
        while let Some(id) = cur {
            if direct_imported.contains(&id) {
                return true;
            }
            if !seen.insert(id.clone()) {
                break;
            }
            cur = parent_map.get(&id).cloned().flatten();
        }
        false
    };

    let mut native_sids: HashSet<String> = HashSet::new();
    let mut imported_sids: Vec<String> = Vec::new();
    let mut sessions: Vec<SessionRow> = Vec::new();
    for s in all_sessions {
        if !is_imported(&s.id) {
            native_sids.insert(s.id.clone());
            sessions.push(s);
        } else {
            imported_sids.push(s.id);
        }
    }

    // 3. 读取 part 表：一方面产出工具调用行，另一方面按 message_id 汇总 TTFT 锚点与工具时间区间
    let mut part_timings: HashMap<String, PartTiming> = HashMap::new();
    let mut tools: Vec<ToolRow> = Vec::new();
    if has_table(&conn, "part") {
        let mut stmt = conn.prepare(
            "SELECT id, message_id, session_id, time_created, data FROM part ORDER BY time_created ASC, rowid ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (pid, mid, sid, ptc, raw) = row?;
            if !native_sids.contains(&sid) {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let ptype = v.get("type").and_then(Value::as_str).unwrap_or("");
            match ptype {
                "step-start" => {
                    let entry = part_timings.entry(mid).or_insert_with(|| PartTiming {
                        first_output_start: None,
                        step_start_ts: None,
                        tool_intervals: Vec::new(),
                    });
                    if entry.step_start_ts.is_none() {
                        entry.step_start_ts = Some(ptc);
                    }
                }
                "reasoning" | "text" => {
                    if let Some(st) = v.pointer("/time/start").and_then(Value::as_i64) {
                        let entry = part_timings.entry(mid).or_insert_with(|| PartTiming {
                            first_output_start: None,
                            step_start_ts: None,
                            tool_intervals: Vec::new(),
                        });
                        entry.first_output_start = Some(match entry.first_output_start {
                            Some(cur) => cur.min(st),
                            None => st,
                        });
                    }
                }
                "tool" => {
                    let tool_name = v
                        .get("tool")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    let status = mimo_tool_status(&v);
                    let start = v.pointer("/state/time/start").and_then(Value::as_i64);
                    let end = v.pointer("/state/time/end").and_then(Value::as_i64);
                    let started_at = start.unwrap_or(ptc);
                    let duration_ms = match (start, end) {
                        (Some(s), Some(e)) if e >= s && (e - s) <= MAX_TOOL_DURATION_MS => Some(e - s),
                        _ => None,
                    };
                    if let (Some(s), Some(e)) = (start, end) {
                        if e > s {
                            let entry = part_timings.entry(mid).or_insert_with(|| PartTiming {
                                first_output_start: None,
                                step_start_ts: None,
                                tool_intervals: Vec::new(),
                            });
                            entry.tool_intervals.push((s, e));
                        }
                    }
                    tools.push(ToolRow {
                        id: pid,
                        session_id: sid.clone(),
                        tool_name,
                        status,
                        started_at,
                        duration_ms,
                    });
                }
                _ => {}
            }
        }
    }

    // 4. 读取 message 表中原生 assistant 请求
    let mut models: Vec<ModelRow> = Vec::new();
    if has_table(&conn, "message") {
        let mut stmt = conn.prepare(
            "SELECT id, session_id, time_created, data FROM message WHERE json_extract(data, '$.role') = 'assistant'",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (mid, sid, mtc, raw) = row?;
            if !native_sids.contains(&sid) {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let model_id = v
                .get("modelID")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let provider_id = v
                .get("providerID")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("xiaomi")
                .to_string();
            let agent = v
                .get("agent")
                .and_then(Value::as_str)
                .or_else(|| v.get("mode").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);

            let raw_input = v.pointer("/tokens/input").and_then(Value::as_i64).unwrap_or(0).max(0);
            let output = v.pointer("/tokens/output").and_then(Value::as_i64).unwrap_or(0).max(0);
            let reasoning = v.pointer("/tokens/reasoning").and_then(Value::as_i64).unwrap_or(0).max(0);
            let cache_read = v.pointer("/tokens/cache/read").and_then(Value::as_i64).unwrap_or(0).max(0);
            let cache_write = v.pointer("/tokens/cache/write").and_then(Value::as_i64).unwrap_or(0).max(0);
            // MiMo Code 的 tokens.input 不含缓存读，需加回对齐统一查询面
            let input = raw_input.saturating_add(cache_read);

            let created = v.pointer("/time/created").and_then(Value::as_i64).unwrap_or(mtc);
            let completed = v.pointer("/time/completed").and_then(Value::as_i64);

            // 状态与错误解析
            let parse_now = now_ms();
            let (status, cancelled_by_user, error_type, error_code, error_message) =
                if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                    let ename = err
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("Error")
                        .to_string();
                    let emsg = err
                        .pointer("/data/message")
                        .and_then(Value::as_str)
                        .or_else(|| err.get("message").and_then(Value::as_str))
                        .map(|s| s.chars().take(240).collect::<String>());
                    let ecode = err
                        .pointer("/data/statusCode")
                        .and_then(Value::as_i64)
                        .map(|c| c.to_string());
                    if ename == "MessageAbortedError" {
                        ("cancelled".to_string(), 1, Some(ename), ecode, emsg)
                    } else {
                        ("error".to_string(), 0, Some(ename), ecode, emsg)
                    }
                } else if completed.is_none() {
                    // 未写入完成时间戳：10 分钟内新鲜消息视作进行中（running），避免误混入 completed
                    if created > 0 && parse_now >= created && parse_now - created <= MAX_LLM_DURATION_MS {
                        ("running".to_string(), 0, None, None, None)
                    } else if output == 0 && raw_input == 0 {
                        continue;
                    } else {
                        ("completed".to_string(), 0, None, None, None)
                    }
                } else {
                    ("completed".to_string(), 0, None, None, None)
                };

            // 扣除同消息内工具时间并集算纯 LLM duration_ms，再从首输出块提取 TTFT
            let pt = part_timings.get(&mid);
            let tool_union_ms = match (completed, pt) {
                (Some(comp), Some(t)) if comp > created => {
                    merged_interval_ms(&t.tool_intervals, created, comp)
                }
                _ => 0,
            };
            let duration_ms = completed.and_then(|comp| {
                if comp <= created {
                    return None;
                }
                let raw_dur = comp - created;
                let llm_dur = raw_dur.saturating_sub(tool_union_ms);
                if llm_dur > 0 && llm_dur <= MAX_LLM_DURATION_MS {
                    Some(llm_dur)
                } else {
                    None
                }
            });
            let ttft_ms = match (duration_ms, completed, pt) {
                (Some(dur), Some(comp), Some(t)) => {
                    let anchor = t.first_output_start.or(t.step_start_ts);
                    anchor.and_then(|ts| {
                        if ts > created && ts < comp {
                            let ttft = ts - created;
                            if ttft > 0 && ttft < dur {
                                Some(ttft)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                }
                _ => None,
            };

            models.push(ModelRow {
                id: mid,
                session_id: sid,
                model_id,
                provider_id,
                agent,
                status,
                started_at: created,
                duration_ms,
                ttft_ms,
                input,
                output,
                reasoning,
                cache_read,
                cache_write,
                cancelled_by_user,
                error_type,
                error_code,
                error_message,
            });
        }
    }

    Ok((sessions, models, tools, imported_sids))
}

/// 将若干 [start, end] 工具区间裁剪到 [lo, hi] 并合并，返回不重叠的总毫秒数。
fn merged_interval_ms(intervals: &[(i64, i64)], lo: i64, hi: i64) -> i64 {
    let mut clipped: Vec<(i64, i64)> = intervals
        .iter()
        .filter_map(|&(a, b)| {
            let s = a.max(lo);
            let e = b.min(hi);
            (e > s).then_some((s, e))
        })
        .collect();
    if clipped.is_empty() {
        return 0;
    }
    clipped.sort_unstable();
    let mut total = 0i64;
    let (mut cur_s, mut cur_e) = clipped[0];
    for (s, e) in clipped.into_iter().skip(1) {
        if s <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total += cur_e - cur_s;
            cur_s = s;
            cur_e = e;
        }
    }
    total + (cur_e - cur_s)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mimo-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_mock_mimo(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT);
             CREATE TABLE claude_import(source_uuid TEXT PRIMARY KEY, session_id TEXT NOT NULL);
             CREATE TABLE external_import(source TEXT, source_key TEXT, session_id TEXT NOT NULL);
             CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);

             INSERT INTO session VALUES('s-native', NULL, 'C:\\proj', 'native title');
             INSERT INTO session VALUES('s-native-child', 's-native', 'C:\\proj', 'subagent');
             INSERT INTO session VALUES('s-imp-cc', NULL, 'C:\\proj', 'imported claude');
             INSERT INTO session VALUES('s-imp-child', 's-imp-cc', 'C:\\proj', 'imported child');
             INSERT INTO claude_import VALUES('u1', 's-imp-cc');

             -- 原生消息：created=10000, completed=20000(总 10s), reasoning.start=12000(TTFT 2s), tool=[15000,18000](3s)
             -- 扣除工具后纯 LLM duration = 7000ms, TTFT = 2000ms; input = 1000 + 5000(cache_read) = 6000
             INSERT INTO message VALUES('m1', 's-native', 10000,
                '{\"role\":\"assistant\",\"modelID\":\"mimo-v2.5-pro\",\"providerID\":\"xiaomi\",\"agent\":\"build\",\"tokens\":{\"input\":1000,\"output\":200,\"reasoning\":50,\"cache\":{\"read\":5000,\"write\":0}},\"time\":{\"created\":10000,\"completed\":20000}}');
             INSERT INTO part VALUES('p1', 'm1', 's-native', 11500, '{\"type\":\"step-start\"}');
             INSERT INTO part VALUES('p2', 'm1', 's-native', 12000, '{\"type\":\"reasoning\",\"time\":{\"start\":12000,\"end\":14000}}');
             INSERT INTO part VALUES('p3', 'm1', 's-native', 15000, '{\"type\":\"tool\",\"tool\":\"bash\",\"state\":{\"status\":\"completed\",\"time\":{\"start\":15000,\"end\":18000}}}');

             -- 取消消息
             INSERT INTO message VALUES('m2', 's-native-child', 30000,
                '{\"role\":\"assistant\",\"modelID\":\"mimo-x-pro-preview\",\"providerID\":\"xiaomi\",\"agent\":\"explore\",\"tokens\":{\"input\":0,\"output\":0,\"reasoning\":0,\"cache\":{\"read\":0,\"write\":0}},\"time\":{\"created\":30000,\"completed\":31000},\"error\":{\"name\":\"MessageAbortedError\",\"data\":{\"message\":\"aborted\"}}}');

             -- 导入的 Claude 消息（含其子会话），必须被彻底过滤
             INSERT INTO message VALUES('m-imp1', 's-imp-cc', 40000,
                '{\"role\":\"assistant\",\"modelID\":\"claude-sonnet-5\",\"providerID\":\"anthropic\",\"tokens\":{\"input\":10,\"output\":50,\"cache\":{\"read\":9000,\"write\":100}},\"time\":{\"created\":40000,\"completed\":45000}}');
             INSERT INTO message VALUES('m-imp2', 's-imp-child', 46000,
                '{\"role\":\"assistant\",\"modelID\":\"claude-sonnet-5\",\"providerID\":\"anthropic\",\"tokens\":{\"input\":10,\"output\":50,\"cache\":{\"read\":9000,\"write\":100}},\"time\":{\"created\":46000,\"completed\":49000}}');
             INSERT INTO part VALUES('p-imp', 'm-imp1', 's-imp-cc', 41000, '{\"type\":\"tool\",\"tool\":\"Read\",\"state\":{\"status\":\"completed\",\"time\":{\"start\":41000,\"end\":42000}}}');",
        )
        .unwrap();
    }

    #[test]
    fn filters_imports_and_restores_ttft_and_net_duration() {
        let dir = temp_dir("basic");
        let src = dir.join("mimocode.db");
        let idx = dir.join("index.sqlite");
        make_mock_mimo(&src);

        let mut indexer = MimoIndexer::new(src, idx.clone());
        let st = indexer.ensure_fresh(true).unwrap();
        assert!(st.available);
        assert_eq!(st.sessions, 2);
        assert_eq!(st.requests, 2);
        assert_eq!(st.tools, 1);

        let conn = Connection::open(&idx).unwrap();
        let (inp, out, cr, dur, ttft): (i64, i64, i64, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT input_tokens, output_tokens, cache_read_input_tokens, duration_ms, time_to_first_token_ms
                 FROM mimo_model_usage WHERE id = 'm1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!((inp, out, cr, dur, ttft), (6000, 200, 5000, Some(7000), Some(2000)));

        let (status, cancelled): (String, i64) = conn
            .query_row(
                "SELECT status, cancelled_by_user FROM mimo_model_usage WHERE id = 'm2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), cancelled), ("cancelled", 1));
    }

    #[test]
    fn marks_fresh_unfinished_message_as_running() {
        let dir = temp_dir("in-flight");
        let src = dir.join("mimocode.db");
        let idx = dir.join("index.sqlite");
        let conn = Connection::open(&src).unwrap();
        let recent = now_ms() - 10_000;
        conn.execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT);
             CREATE TABLE claude_import(source_uuid TEXT PRIMARY KEY, session_id TEXT NOT NULL);
             CREATE TABLE external_import(source TEXT, source_key TEXT, session_id TEXT NOT NULL);
             CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
             INSERT INTO session VALUES('s1', NULL, 'C:\\proj', 'live');",
        )
        .unwrap();
        let msg = format!(
            r#"{{"role":"assistant","modelID":"mimo-v2.5-pro","providerID":"xiaomi","tokens":{{"input":0,"output":0}},"time":{{"created":{recent}}}}}"#
        );
        conn.execute(
            "INSERT INTO message VALUES('m-live', 's1', ?1, ?2)",
            params![recent, msg],
        )
        .unwrap();
        drop(conn);

        let mut indexer = MimoIndexer::new(src, idx.clone());
        indexer.ensure_fresh(true).unwrap();

        let iconn = Connection::open(&idx).unwrap();
        let (status, dur): (String, Option<i64>) = iconn
            .query_row(
                "SELECT status, duration_ms FROM mimo_model_usage WHERE id = 'm-live'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(dur, None);
        drop(iconn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_running_tool_status_for_live_phase() {
        let dir = temp_dir("running-tool");
        let src = dir.join("mimocode.db");
        let idx = dir.join("index.sqlite");
        let conn = Connection::open(&src).unwrap();
        let recent = now_ms() - 10_000;
        conn.execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT);
             CREATE TABLE claude_import(source_uuid TEXT PRIMARY KEY, session_id TEXT NOT NULL);
             CREATE TABLE external_import(source TEXT, source_key TEXT, session_id TEXT NOT NULL);
             CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
             INSERT INTO session VALUES('s1', NULL, 'C:\\\\proj', 'live');",
        )
        .unwrap();
        let msg = format!(
            r#"{{"role":"assistant","modelID":"mimo-v2.5-pro","providerID":"xiaomi","tokens":{{"input":100,"output":0}},"time":{{"created":{recent}}}}}"#
        );
        conn.execute(
            "INSERT INTO message VALUES('m-live', 's1', ?1, ?2)",
            params![recent, msg],
        )
        .unwrap();
        let tool_part = format!(
            r#"{{"type":"tool","tool":"bash","state":{{"status":"running","time":{{"start":{recent}}}}}}}"#
        );
        conn.execute(
            "INSERT INTO part VALUES('p-live', 'm-live', 's1', ?1, ?2)",
            params![recent, tool_part],
        )
        .unwrap();
        drop(conn);

        let mut indexer = MimoIndexer::new(src, idx.clone());
        indexer.ensure_fresh(true).unwrap();

        let iconn = Connection::open(&idx).unwrap();
        let (status, dur): (String, Option<i64>) = iconn
            .query_row(
                "SELECT status, duration_ms FROM mimo_tool_usage WHERE id = 'p-live'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(dur, None);
        drop(iconn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retains_purged_native_session_and_excludes_imports_on_incremental_sync() {
        let dir = temp_dir("retain-purged");
        let src = dir.join("mimocode.db");
        let idx = dir.join("index.sqlite");
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(
                "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT);
                 CREATE TABLE claude_import(source_uuid TEXT PRIMARY KEY, session_id TEXT NOT NULL);
                 CREATE TABLE external_import(source TEXT, source_key TEXT, session_id TEXT NOT NULL);
                 CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
                 CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
                 INSERT INTO session VALUES('s1', NULL, 'C:\\proj', 'old');
                 INSERT INTO session VALUES('s2', NULL, 'C:\\proj', 'keep');
                 INSERT INTO message VALUES('m1', 's1', 1700000000000, '{\"role\":\"assistant\",\"modelID\":\"mimo-v2.5-pro\",\"providerID\":\"xiaomi\",\"tokens\":{\"input\":100,\"output\":20},\"time\":{\"created\":1700000000000,\"completed\":1700000002000}}');
                 INSERT INTO message VALUES('m2', 's2', 1700000010000, '{\"role\":\"assistant\",\"modelID\":\"mimo-v2.5-pro\",\"providerID\":\"xiaomi\",\"tokens\":{\"input\":200,\"output\":40},\"time\":{\"created\":1700000010000,\"completed\":1700000012000}}');",
            )
            .unwrap();
        }

        let mut indexer = MimoIndexer::new(src.clone(), idx.clone());
        indexer.min_interval = Duration::ZERO;
        let st0 = indexer.ensure_fresh(true).unwrap();
        assert_eq!((st0.sessions, st0.requests), (2, 2));

        // 模拟上游删除 s1，同时新增原生 s3 与外部导入会话 s_imp
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(
                "DELETE FROM session WHERE id='s1';
                 DELETE FROM message WHERE session_id='s1';
                 INSERT INTO session VALUES('s3', NULL, 'C:\\proj', 'new');
                 INSERT INTO session VALUES('s_imp', NULL, 'C:\\proj', 'imported');
                 INSERT INTO claude_import VALUES('uuid-imp', 's_imp');
                 INSERT INTO message VALUES('m3', 's3', 1700000020000, '{\"role\":\"assistant\",\"modelID\":\"mimo-v2.5-pro\",\"providerID\":\"xiaomi\",\"tokens\":{\"input\":300,\"output\":60},\"time\":{\"created\":1700000020000,\"completed\":1700000022000}}');
                 INSERT INTO message VALUES('m_imp', 's_imp', 1700000030000, '{\"role\":\"assistant\",\"modelID\":\"claude-opus\",\"providerID\":\"anthropic\",\"tokens\":{\"input\":999,\"output\":99},\"time\":{\"created\":1700000030000,\"completed\":1700000032000}}');",
            )
            .unwrap();
        }
        let t_future = std::time::SystemTime::now() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(t_future)
            .unwrap();

        let st1 = indexer.ensure_fresh(false).unwrap();
        assert_eq!(
            (st1.sessions, st1.requests),
            (3, 3),
            "s1 历史应保留、s3 入库、外部导入 s_imp 必须排除"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
#[cfg(test)]
mod tool_status_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn metadata_exit_nonzero_maps_to_error_except_cancelled_and_running() {
        assert_eq!(
            mimo_tool_status(&json!({"type":"tool","state":{"status":"completed","metadata":{"exit":1}}})),
            "error"
        );
        assert_eq!(
            mimo_tool_status(&json!({"type":"tool","state":{"status":"completed","metadata":{"exitCode":2}}})),
            "error"
        );
        assert_eq!(
            mimo_tool_status(&json!({"type":"tool","state":{"status":"completed","metadata":{"exit_code":-1}}})),
            "error"
        );
        assert_eq!(
            mimo_tool_status(&json!({"type":"tool","state":{"status":"completed","metadata":{"exit":0}}})),
            "completed"
        );
        assert_eq!(
            mimo_tool_status(&json!({"type":"tool","state":{"status":"completed","metadata":{"exit":null}}})),
            "completed"
        );
        assert_eq!(
            mimo_tool_status(&json!({"type":"tool","state":{"status":"cancelled","metadata":{"exit":1}}})),
            "cancelled"
        );
        assert_eq!(
            mimo_tool_status(&json!({"type":"tool","state":{"status":"running","metadata":{"exit":1}}})),
            "running"
        );
        assert_eq!(
            mimo_tool_status(&json!({"type":"tool","state":{"status":"error"}})),
            "error"
        );
    }
}
