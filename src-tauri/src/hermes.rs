//! Hermes Agent 用量索引器（增强档：多历史库去重 + 跨小时守恒分桶 + 实时会话门禁速度 + 工具错误还原）。
//!
//! 数据源（高优先级覆盖低优先级，按 `session_id` 去重）：
//! 1. 本机实时库：`%LOCALAPPDATA%\hermes\state.db`（支持 `HERMES_HOME` 环境变量覆盖）
//! 2. 静态历史归档目录：`<config_dir>\archives\hermes\*.db`（含解压后的 WSL 根库、WSL mscoder、NAS 归档与过渡备份）
//!
//! 运行边界与其他索引器完全一致：
//! - 没有常驻后台线程、定时器或文件 watcher；只在 `ensure_fresh` 被调用时工作。
//! - 所有源库只读打开；所有文件指纹不变时跳过扫盘（零 I/O）。
//!
//! 解析口径（经本机实测与 Hermes `agent/usage_pricing.py` 源码核验）：
//! - **`input_tokens = raw_input + cache_read`**：Hermes 的 `input_tokens` 为未命中缓存的新增输入，
//!   必须加回 `cache_read_tokens` 对齐统一查询层的含缓存总 prompt 口径。
//! - **`sessions` 与 `session_model_usage` 对账**：优先使用 `session_model_usage` 保留多模型拆分，
//!   若 `sessions` 总计大于 `session_model_usage` 之和则用会话主模型补残差行，确保总 Token 100% 守恒。
//! - **跨小时长会话按小时桶守恒分摊**：根据该会话 `messages(role='assistant')` 落盘的真实小时分布，
//!   使用最大余数法（Hamilton）将 `non_cache_input`、`cache_read`、`output`、`reasoning`、`call_count`
//!   严格守恒分配到各小时桶，消除热力图/按天趋势的单小时假尖峰，并从数学上保证每桶 `input >= cache_read`。
//! - **实时落库 vs 批量落库门禁**：早期 WSL 版本整轮结束后批量写库（相邻消息间隔仅 1–5ms），
//!   而后期 Windows 版本逐条实时写库。仅当会话 ≥80% 的 `prev(user/tool) -> assistant` 间隔处于
//!   `[50ms, 600s]` 且 `<50ms` 噪声 ≤10% 时，才反推每小时桶的 `duration_ms` 与工具耗时；
//!   批量落库历史会话一律留 `NULL`，绝不污染速度与延迟。
//! - **工具调用还原**：从 `messages(role='tool')` 提取，缺失 `tool_name`（如 NAS 旧库）时按 `tool_call_id`
//!   回查同会话 `assistant.tool_calls` JSON 补齐；解析 JSON 回包中的 `error` / `success:false` / `exit_code!=0`
//!   精准识别工具失败状态。

use crate::error::AppError;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: &str = "1";
const MIN_REALTIME_STEP_MS: i64 = 50;
const MAX_REALTIME_STEP_MS: i64 = 600_000;
const MAX_TOOL_DURATION_MS: i64 = 3_600_000;
const HOUR_MS: i64 = 3_600_000;

/// 发现本机 Hermes 源库列表（按优先级从高到低排列）。
pub fn default_source_dbs(config_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    // 1. 当前 Windows 原生 Hermes 实时库（优先级最高；优先尊重 HERMES_HOME 环境变量）
    let live = std::env::var("HERMES_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(s).join("state.db"))
        .or_else(|| dirs::data_local_dir().map(|d| d.join("hermes").join("state.db")));
    if let Some(live_path) = live {
        if live_path.exists() {
            out.push(live_path);
        }
    }
    // 2. 本地静态归档目录：<config_dir>/archives/hermes/*.db（即使设置了 HERMES_HOME 也要一并加载）
    let arch_dir = config_dir.join("archives").join("hermes");
    if let Ok(rd) = fs::read_dir(&arch_dir) {
        let mut archives: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("db"))
                        .unwrap_or(false)
            })
            .collect();
        // 确定性排序：越新的归档优先级越高（bak-20260715 > bak-20260714 > wsl-mscoder > nas-legacy > wsl-root）
        archives.sort_by(|a, b| {
            let rank = |p: &Path| -> (u8, String) {
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let r = if name.starts_with("bak-20260715") {
                    0
                } else if name.starts_with("bak-20260714") {
                    1
                } else if name.contains("mscoder") {
                    2
                } else if name.contains("nas") {
                    3
                } else if name.contains("wsl-root") {
                    4
                } else {
                    5
                };
                (r, name)
            };
            rank(a).cmp(&rank(b))
        });
        out.extend(archives);
    }
    out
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

pub struct HermesIndexer {
    source_dbs: Vec<PathBuf>,
    index_db: PathBuf,
    min_interval: Duration,
    last_run: Option<Instant>,
    last_error: Option<String>,
    schema_ready: bool,
    last_stamp: Option<String>,
    last_stats: Option<IndexStats>,
    data_version: u64,
    live_stamp: String,
    live_cache: HermesLiveSnapshot,
    live_last_checked: Option<Instant>,
}

/// Hermes 权威运行态会话（只读轻量快照，不写索引、不触发分区重载）。
#[derive(Debug, Clone)]
pub struct HermesLiveSession {
    pub session_id: String,
    pub root_session_id: String,
    pub is_subagent: bool,
    pub agent: Option<String>,
    /// "thinking" | "tool"
    pub phase: String,
    pub tool_name: Option<String>,
    /// 当前阶段开始时间（最新消息时间，缺失时回退到租约获取时间）
    pub phase_started_at_ms: i64,
    /// 租约过期时间，用于缓存快照时剔除已过期租约
    pub lease_expires_at_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct HermesLiveSnapshot {
    pub available: bool,
    pub active: Vec<HermesLiveSession>,
}

const LIVE_MAX_AGE_MS: i64 = 900_000;

struct SessionRow {
    id: String,
    parent_id: Option<String>,
    directory: String,
    title: Option<String>,
    task_type: Option<String>,
}

struct ModelRow {
    id: String,
    session_id: String,
    model_id: String,
    provider_id: String,
    agent: Option<String>,
    started_at: i64,
    duration_ms: Option<i64>,
    input: i64,
    output: i64,
    reasoning: i64,
    cache_read: i64,
    cache_write: i64,
    call_count: i64,
}

struct ToolRow {
    id: String,
    session_id: String,
    tool_name: String,
    status: String,
    started_at: i64,
    duration_ms: Option<i64>,
}

struct RawSession {
    id: String,
    source: String,
    model: Option<String>,
    parent_id: Option<String>,
    started_at_ms: i64,
    cwd: String,
    title: Option<String>,
    billing_provider: Option<String>,
    api_call_count: i64,
    raw_input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
}

struct ModelUsageEntry {
    model: String,
    provider: String,
    calls: i64,
    raw_input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
}

struct RawMsg {
    id: i64,
    role: String,
    ts_ms: i64,
    content: Option<String>,
    tool_call_id: Option<String>,
    tool_calls: Option<String>,
    tool_name: Option<String>,
}

impl HermesIndexer {
    pub fn new(source_dbs: Vec<PathBuf>, index_db: PathBuf) -> Self {
        HermesIndexer {
            source_dbs,
            index_db,
            min_interval: Duration::from_secs(2),
            last_run: None,
            last_error: None,
            schema_ready: false,
            last_stamp: None,
            last_stats: None,
            data_version: 1,
            live_stamp: String::new(),
            live_cache: HermesLiveSnapshot::default(),
            live_last_checked: None,
        }
    }

    pub fn data_version(&self) -> u64 {
        self.data_version
    }

    /// 只读轻量轮询 Hermes 运行态（`state.db` + WAL 指纹不变时零 SQLite 打开）。
    /// 活跃判据：`session_turn_leases` 未过期租约；阶段由该会话最新一条消息推导。
    pub fn poll_live_states(&mut self) -> HermesLiveSnapshot {
        self.poll_live_states_at(now_ms())
    }

    pub(crate) fn poll_live_states_at(&mut self, now: i64) -> HermesLiveSnapshot {
        if let Some(t) = self.live_last_checked {
            if t.elapsed() < Duration::from_millis(800) && self.live_cache.available {
                return self.prune_live_cache(now);
            }
        }
        let live_db = self
            .source_dbs
            .iter()
            .find(|p| !is_archive_db(p) && p.exists())
            .cloned();
        let Some(live_db) = live_db else {
            self.live_stamp.clear();
            self.live_cache = HermesLiveSnapshot::default();
            self.live_last_checked = Some(Instant::now());
            return HermesLiveSnapshot::default();
        };
        let stamp = live_db_stamp(&live_db);
        self.live_last_checked = Some(Instant::now());
        if self.live_cache.available && stamp == self.live_stamp {
            return self.prune_live_cache(now);
        }
        match read_live_states(&live_db, now) {
            Ok(snapshot) => {
                self.live_stamp = stamp;
                self.live_cache = snapshot;
                self.prune_live_cache(now)
            }
            Err(_) => {
                // 读取瞬时失败（如 WAL 切换/锁竞争）：保留上一份有效快照，不推进指纹以便下轮重试
                self.prune_live_cache(now)
            }
        }
    }

    fn prune_live_cache(&mut self, now: i64) -> HermesLiveSnapshot {
        self.live_cache
            .active
            .retain(|s| s.lease_expires_at_ms > now);
        self.live_cache.clone()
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

        let existing_dbs: Vec<PathBuf> = self
            .source_dbs
            .iter()
            .filter(|p| p.exists())
            .cloned()
            .collect();
        if existing_dbs.is_empty() {
            let mut conn = self.open_index()?;
            self.init_schema(&mut conn, full)?;
            self.last_run = Some(Instant::now());
            let mut st = self.stats_with(&conn)?;
            st.available = st.requests > 0;
            self.last_stats = Some(st.clone());
            self.last_stamp = None;
            return Ok(st);
        }

        let stamp = sources_stamp(&existing_dbs);
        if !full && self.last_stamp.as_deref() == Some(stamp.as_str()) {
            if let Some(cached) = &self.last_stats {
                self.last_run = Some(Instant::now());
                return Ok(cached.clone());
            }
        }

        let mut conn = self.open_index()?;
        self.init_schema(&mut conn, full)?;
        self.last_run = Some(Instant::now());

        if !full {
            let prev: Option<String> = conn
                .query_row("SELECT value FROM hermes_meta WHERE key = 'sources_stamp'", [], |r| {
                    r.get(0)
                })
                .optional()?;
            if prev.as_deref() == Some(stamp.as_str()) {
                self.last_stamp = Some(stamp);
                let st = self.stats_with(&conn)?;
                self.last_stats = Some(st.clone());
                return Ok(st);
            }
        }

        // 将静态归档（archives/hermes/*.db）与实时库拆分：实时库变动时只重扫实时库，不反复重读 1GB+ 历史归档
        let (archive_dbs, live_dbs): (Vec<PathBuf>, Vec<PathBuf>) = existing_dbs
            .into_iter()
            .partition(|p| is_archive_db(p));
        let arch_stamp = sources_stamp(&archive_dbs);
        let prev_arch_stamp: Option<String> = conn
            .query_row("SELECT value FROM hermes_meta WHERE key = 'archives_stamp'", [], |r| {
                r.get(0)
            })
            .optional()?;
        let need_arch_rebuild = full || prev_arch_stamp.as_deref() != Some(arch_stamp.as_str());

        let mut arch_sessions: Vec<SessionRow> = Vec::new();
        let mut arch_models: Vec<ModelRow> = Vec::new();
        let mut arch_tools: Vec<ToolRow> = Vec::new();
        if need_arch_rebuild {
            let mut seen_arch: HashSet<String> = HashSet::new();
            for dbp in &archive_dbs {
                if let Err(e) = ingest_single_db(
                    dbp,
                    &mut seen_arch,
                    &mut arch_sessions,
                    &mut arch_models,
                    &mut arch_tools,
                ) {
                    self.last_error = Some(format!("{}: {e}", dbp.display()));
                    continue;
                }
            }
        }

        let mut seen_live: HashSet<String> = HashSet::new();
        let mut live_sessions: Vec<SessionRow> = Vec::new();
        let mut live_models: Vec<ModelRow> = Vec::new();
        let mut live_tools: Vec<ToolRow> = Vec::new();
        for dbp in &live_dbs {
            if let Err(e) = ingest_single_db(
                dbp,
                &mut seen_live,
                &mut live_sessions,
                &mut live_models,
                &mut live_tools,
            ) {
                self.last_error = Some(format!("{}: {e}", dbp.display()));
                continue;
            }
        }

        let tx = conn.transaction()?;
        if need_arch_rebuild {
            if full {
                tx.execute_batch(
                    "DELETE FROM hermes_archive_session;
                     DELETE FROM hermes_archive_model_usage;
                     DELETE FROM hermes_archive_tool_usage;",
                )?;
            } else {
                // 非显式 full 重建时仅按当前归档库内存在的 session_id 覆盖，保留历史上已索引过的归档会话
                let mut del_am =
                    tx.prepare("DELETE FROM hermes_archive_model_usage WHERE session_id = ?1")?;
                let mut del_at =
                    tx.prepare("DELETE FROM hermes_archive_tool_usage WHERE session_id = ?1")?;
                for s in &arch_sessions {
                    del_am.execute([&s.id])?;
                    del_at.execute([&s.id])?;
                }
            }
            {
                let mut stmt = tx.prepare(
                    "INSERT OR REPLACE INTO hermes_archive_session(id, parent_id, directory, title, task_type)
                     VALUES(?1, ?2, ?3, ?4, ?5)",
                )?;
                for s in &arch_sessions {
                    stmt.execute(params![s.id, s.parent_id, s.directory, s.title, s.task_type])?;
                }
            }
            {
                let mut stmt = tx.prepare(
                    "INSERT OR REPLACE INTO hermes_archive_model_usage(
                        id, session_id, model_id, provider_id, agent, status,
                        started_at, duration_ms, time_to_first_token_ms,
                        input_tokens, output_tokens, reasoning_tokens,
                        cache_read_input_tokens, cache_creation_input_tokens,
                        retry_count, cancelled_by_user, context_exceeded,
                        error_type, error_code, error_message, call_count
                     ) VALUES(?1,?2,?3,?4,?5,'completed',?6,?7,NULL,?8,?9,?10,?11,?12,0,0,0,NULL,NULL,NULL,?13)",
                )?;
                for m in &arch_models {
                    stmt.execute(params![
                        m.id, m.session_id, m.model_id, m.provider_id, m.agent,
                        m.started_at, m.duration_ms, m.input, m.output, m.reasoning,
                        m.cache_read, m.cache_write, m.call_count,
                    ])?;
                }
            }
            {
                let mut stmt = tx.prepare(
                    "INSERT OR REPLACE INTO hermes_archive_tool_usage(id, session_id, tool_name, status, started_at, duration_ms)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                )?;
                for t in &arch_tools {
                    stmt.execute(params![t.id, t.session_id, t.tool_name, t.status, t.started_at, t.duration_ms])?;
                }
            }
        }

        // 非显式 full 重建时仅替换实时库中当前存在的会话，避免实时 state.db 清理旧会话时蒸发历史总账
        if full {
            tx.execute_batch(
                "DELETE FROM hermes_session;
                 DELETE FROM hermes_model_usage;
                 DELETE FROM hermes_tool_usage;",
            )?;
        } else {
            let mut del_lm = tx.prepare("DELETE FROM hermes_model_usage WHERE session_id = ?1")?;
            let mut del_lt =
                tx.prepare("DELETE FROM hermes_tool_usage WHERE id >= ?1 AND id < ?2")?;
            for s in &live_sessions {
                del_lm.execute([&s.id])?;
                let lo = format!("{}:", s.id);
                let hi = format!("{};", s.id);
                del_lt.execute(params![lo, hi])?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO hermes_session(id, parent_id, directory, title, task_type)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for s in &live_sessions {
                stmt.execute(params![s.id, s.parent_id, s.directory, s.title, s.task_type])?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO hermes_model_usage(
                    id, session_id, model_id, provider_id, agent, status,
                    started_at, duration_ms, time_to_first_token_ms,
                    input_tokens, output_tokens, reasoning_tokens,
                    cache_read_input_tokens, cache_creation_input_tokens,
                    retry_count, cancelled_by_user, context_exceeded,
                    error_type, error_code, error_message, call_count
                 ) VALUES(?1,?2,?3,?4,?5,'completed',?6,?7,NULL,?8,?9,?10,?11,?12,0,0,0,NULL,NULL,NULL,?13)",
            )?;
            for m in &live_models {
                stmt.execute(params![
                    m.id, m.session_id, m.model_id, m.provider_id, m.agent,
                    m.started_at, m.duration_ms, m.input, m.output, m.reasoning,
                    m.cache_read, m.cache_write, m.call_count,
                ])?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO hermes_tool_usage(id, session_id, tool_name, status, started_at, duration_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for t in &live_tools {
                stmt.execute(params![t.id, t.session_id, t.tool_name, t.status, t.started_at, t.duration_ms])?;
            }
        }
        tx.execute_batch(
            "INSERT OR IGNORE INTO hermes_model_usage
             SELECT * FROM hermes_archive_model_usage
             WHERE session_id NOT IN (SELECT id FROM hermes_session);
             INSERT OR IGNORE INTO hermes_tool_usage(id, session_id, tool_name, status, started_at, duration_ms)
              SELECT id, session_id, tool_name, status, started_at, duration_ms FROM hermes_archive_tool_usage
              WHERE session_id NOT IN (SELECT id FROM hermes_session);
             INSERT OR IGNORE INTO hermes_session
             SELECT * FROM hermes_archive_session;",
        )?;
        for (k, v) in [
            ("schema_version", SCHEMA_VERSION.to_string()),
            ("sources_stamp", stamp.clone()),
            ("archives_stamp", arch_stamp),
            ("last_indexed_at", now_ms().to_string()),
        ] {
            tx.execute(
                "INSERT INTO hermes_meta(key, value) VALUES(?1, ?2)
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
            .query_row("SELECT value FROM hermes_meta WHERE key = 'schema_version'", [], |r| {
                r.get(0)
            })
            .optional()?;
        if full || cur.as_deref() != Some(SCHEMA_VERSION) {
            let tx = conn.transaction()?;
            tx.execute_batch(
                "DELETE FROM hermes_session;
                 DELETE FROM hermes_model_usage;
                 DELETE FROM hermes_tool_usage;
                 DELETE FROM hermes_archive_session;
                 DELETE FROM hermes_archive_model_usage;
                 DELETE FROM hermes_archive_tool_usage;
                 DELETE FROM hermes_meta;",
            )?;
            tx.execute(
                "INSERT INTO hermes_meta(key, value) VALUES('schema_version', ?1)",
                [SCHEMA_VERSION],
            )?;
            tx.commit()?;
        }
        self.schema_ready = true;
        Ok(())
    }

    fn stats_with(&self, conn: &Connection) -> Result<IndexStats, AppError> {
        let sessions: i64 = conn.query_row("SELECT COUNT(*) FROM hermes_session", [], |r| r.get(0))?;
        let requests: i64 = conn.query_row(
            "SELECT COALESCE(SUM(call_count), 0) FROM hermes_model_usage",
            [],
            |r| r.get(0),
        )?;
        let tools: i64 = conn.query_row("SELECT COUNT(*) FROM hermes_tool_usage", [], |r| r.get(0))?;
        let indexed_at: i64 = conn
            .query_row("SELECT value FROM hermes_meta WHERE key = 'last_indexed_at'", [], |r| {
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

/// 兜底建表：保证尚未扫描 Hermes 时统一查询视图也能创建。
pub fn ensure_tables(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS hermes_meta(
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS hermes_session(
            id TEXT PRIMARY KEY,
            parent_id TEXT,
            directory TEXT NOT NULL DEFAULT '',
            title TEXT,
            task_type TEXT
         );
         CREATE TABLE IF NOT EXISTS hermes_model_usage(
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
            error_message TEXT,
            call_count INTEGER NOT NULL DEFAULT 1
         );
         CREATE INDEX IF NOT EXISTS idx_hermes_mu_time ON hermes_model_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_hermes_mu_session ON hermes_model_usage(session_id);
         CREATE TABLE IF NOT EXISTS hermes_tool_usage(
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL DEFAULT '',
            tool_name TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            duration_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_hermes_tu_time ON hermes_tool_usage(started_at);
         CREATE TABLE IF NOT EXISTS hermes_archive_session(
            id TEXT PRIMARY KEY,
            parent_id TEXT,
            directory TEXT NOT NULL DEFAULT '',
            title TEXT,
            task_type TEXT
         );
         CREATE TABLE IF NOT EXISTS hermes_archive_model_usage(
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
            error_message TEXT,
            call_count INTEGER NOT NULL DEFAULT 1
         );
         CREATE TABLE IF NOT EXISTS hermes_archive_tool_usage(
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            tool_name TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            duration_ms INTEGER
         );",
    )?;
    // 无损迁移：为 hermes_tool_usage 补 session_id（不 bump SCHEMA_VERSION、不清历史归档总账）。
    // id 形如 "<session_id>:<msg_id>"（sess.id 不含冒号，实测与 archive.session_id 全量 0 不一致），
    // 直接从 id 首个冒号前缀精确回填，live 独有行同样覆盖；已有 session_id 的行走索引空集毫秒级返回。
    for attempt in 0..5 {
        let has_col = table_cols(conn, "hermes_tool_usage").contains("session_id");
        if has_col {
            break;
        }
        if let Err(e) = conn.execute(
            "ALTER TABLE hermes_tool_usage ADD COLUMN session_id TEXT NOT NULL DEFAULT ''",
            [],
        ) {
            // 并发查询连接同时迁移时，若对方已加列则视为成功；否则短暂退避重试
            if table_cols(conn, "hermes_tool_usage").contains("session_id") {
                break;
            }
            if attempt == 4 {
                return Err(e.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
    for attempt in 0..5 {
        match conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_hermes_tu_session ON hermes_tool_usage(session_id, started_at)",
            [],
        ) {
            Ok(_) => break,
            Err(e) if attempt < 4 => {
                let _ = e;
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let has_missing_sid: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM hermes_tool_usage WHERE session_id = '' AND instr(id, ':') > 1)",
        [],
        |r| r.get(0),
    )?;
    if has_missing_sid {
        if let Err(e) = conn.execute(
            "UPDATE hermes_tool_usage SET session_id = substr(id, 1, instr(id, ':') - 1)
             WHERE session_id = '' AND instr(id, ':') > 1",
            [],
        ) {
            // 并发连接同时回填同批行时允许锁竞争失败一次后重查
            let still_missing: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM hermes_tool_usage WHERE session_id = '' AND instr(id, ':') > 1)",
                [],
                |r| r.get(0),
            )?;
            if still_missing {
                return Err(e.into());
            }
        }
    }
    Ok(())
}

fn open_ro(path: &Path) -> Result<Connection, AppError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| AppError::Unavailable(format!("无法只读打开 Hermes 库 {}: {e}", path.display())))?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")?;
    Ok(conn)
}

fn is_archive_db(path: &Path) -> bool {
    let parent_is_hermes = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(|s| s.eq_ignore_ascii_case("hermes"))
        .unwrap_or(false);
    let grand_is_archives = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(|s| s.eq_ignore_ascii_case("archives"))
        .unwrap_or(false);
    parent_is_hermes && grand_is_archives
}

fn sources_stamp(dbs: &[PathBuf]) -> String {
    let mut parts = Vec::new();
    for db in dbs {
        for p in [db.clone(), PathBuf::from(format!("{}-wal", db.display()))] {
            if let Ok(m) = fs::metadata(&p) {
                let mt = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                parts.push(format!("{}={}:{mt}", p.display(), m.len()));
            }
        }
    }
    parts.join(";")
}

/// 实时运行态专用指纹：在 db/WAL 文件元数据之外追加 `-shm` 头部 40 字节签名，
/// 避免 Windows NTFS 原地覆写 WAL 帧时 `(size, mtime)` 延迟刷新造成缓存假命中。
fn live_db_stamp(db_path: &Path) -> String {
    let mut stamp = sources_stamp(std::slice::from_ref(&db_path.to_path_buf()));
    stamp.push('|');
    stamp.push_str(&shm_header_stamp(db_path));
    stamp
}

fn shm_header_stamp(db_path: &Path) -> String {
    use std::io::Read;
    let mut p = db_path.as_os_str().to_os_string();
    p.push("-shm");
    let shm_path = PathBuf::from(p);
    let Ok(mut f) = fs::File::open(&shm_path) else {
        return String::new();
    };
    let mut buf = [0u8; 40];
    if f.read_exact(&mut buf).is_err() {
        return String::new();
    }
    let i_change = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let mx_frame = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let salt0 = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]);
    let salt1 = u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]);
    format!("{i_change}:{mx_frame}:{salt0:x}:{salt1:x}")
}

fn table_cols(conn: &Connection, table: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info(\"{table}\")")) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for c in rows.flatten() {
                set.insert(c);
            }
        }
    }
    set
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

fn sec_to_ms(v: f64) -> i64 {
    if v > 1e11 {
        v.round() as i64
    } else {
        (v * 1000.0).round() as i64
    }
}

fn ingest_single_db(
    path: &Path,
    seen_sessions: &mut HashSet<String>,
    out_sessions: &mut Vec<SessionRow>,
    out_models: &mut Vec<ModelRow>,
    out_tools: &mut Vec<ToolRow>,
) -> Result<(), AppError> {
    let conn = open_ro(path)?;
    if !has_table(&conn, "sessions") {
        return Ok(());
    }

    let scols = table_cols(&conn, "sessions");
    let col_or = |name: &str, fallback: &str| -> String {
        if scols.contains(name) {
            format!("COALESCE({name}, {fallback})")
        } else {
            fallback.to_string()
        }
    };
    let opt_col = |name: &str| -> String {
        if scols.contains(name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };

    let sql = format!(
        "SELECT id,
                {},
                {},
                {},
                COALESCE(started_at, 0.0),
                {},
                {},
                {},
                {},
                {},
                {},
                {},
                {},
                {}
         FROM sessions",
        col_or("source", "'cli'"),
        opt_col("model"),
        opt_col("parent_session_id"),
        col_or("cwd", "''"),
        opt_col("title"),
        opt_col("billing_provider"),
        col_or("api_call_count", "0"),
        col_or("input_tokens", "0"),
        col_or("output_tokens", "0"),
        col_or("cache_read_tokens", "0"),
        col_or("cache_write_tokens", "0"),
        col_or("reasoning_tokens", "0"),
    );

    let mut raw_sessions: Vec<RawSession> = Vec::new();
    let mut new_sids: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            Ok(RawSession {
                id: r.get(0)?,
                source: r.get(1)?,
                model: r.get::<_, Option<String>>(2)?.filter(|s| !s.is_empty()),
                parent_id: r.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty()),
                started_at_ms: sec_to_ms(r.get::<_, f64>(4)?),
                cwd: r.get(5)?,
                title: r.get::<_, Option<String>>(6)?.filter(|s| !s.trim().is_empty()),
                billing_provider: r.get::<_, Option<String>>(7)?.filter(|s| !s.is_empty()),
                api_call_count: r.get(8)?,
                raw_input: r.get::<_, i64>(9)?.max(0),
                output: r.get::<_, i64>(10)?.max(0),
                cache_read: r.get::<_, i64>(11)?.max(0),
                cache_write: r.get::<_, i64>(12)?.max(0),
                reasoning: r.get::<_, i64>(13)?.max(0),
            })
        })?;
        for s in rows {
            let s = s?;
            if seen_sessions.insert(s.id.clone()) {
                new_sids.insert(s.id.clone());
                raw_sessions.push(s);
            }
        }
    }
    if raw_sessions.is_empty() {
        return Ok(());
    }

    // 预加载 session_model_usage（若存在）
    let mut smu_by_sid: HashMap<String, Vec<ModelUsageEntry>> = HashMap::new();
    if has_table(&conn, "session_model_usage") {
        let mut stmt = conn.prepare(
            "SELECT session_id,
                    COALESCE(model, 'unknown'),
                    COALESCE(billing_provider, ''),
                    COALESCE(api_call_count, 0),
                    COALESCE(input_tokens, 0),
                    COALESCE(output_tokens, 0),
                    COALESCE(cache_read_tokens, 0),
                    COALESCE(cache_write_tokens, 0),
                    COALESCE(reasoning_tokens, 0)
             FROM session_model_usage",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                ModelUsageEntry {
                    model: r.get(1)?,
                    provider: r.get(2)?,
                    calls: r.get::<_, i64>(3)?.max(0),
                    raw_input: r.get::<_, i64>(4)?.max(0),
                    output: r.get::<_, i64>(5)?.max(0),
                    cache_read: r.get::<_, i64>(6)?.max(0),
                    cache_write: r.get::<_, i64>(7)?.max(0),
                    reasoning: r.get::<_, i64>(8)?.max(0),
                },
            ))
        })?;
        for row in rows {
            let (sid, entry) = row?;
            if new_sids.contains(&sid) {
                smu_by_sid.entry(sid).or_default().push(entry);
            }
        }
    }

    // 预加载本库内新会话的 messages（单次全表扫描按 session_id 分组，避免 N 次查询）
    let mut msgs_by_sid: HashMap<String, Vec<RawMsg>> = HashMap::new();
    if has_table(&conn, "messages") {
        let mut stmt = conn.prepare(
            "SELECT id, session_id, role, COALESCE(timestamp, 0.0), content, tool_call_id, tool_calls, tool_name
             FROM messages
             ORDER BY session_id ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(1)?,
                RawMsg {
                    id: r.get(0)?,
                    role: r.get(2)?,
                    ts_ms: sec_to_ms(r.get::<_, f64>(3)?),
                    content: r.get(4)?,
                    tool_call_id: r.get(5)?,
                    tool_calls: r.get(6)?,
                    tool_name: r.get::<_, Option<String>>(7)?.filter(|s| !s.is_empty()),
                },
            ))
        })?;
        for row in rows {
            let (sid, msg) = row?;
            if new_sids.contains(&sid) {
                msgs_by_sid.entry(sid).or_default().push(msg);
            }
        }
    }

    // 逐会话构建 session / model_usage（跨小时分桶）/ tool_usage
    for sess in raw_sessions {
        let msgs = msgs_by_sid.remove(&sess.id).unwrap_or_default();

        // 标题兜底：优先 sessions.title，空则截断首条非空 user 消息
        let title = sess.title.clone().or_else(|| {
            msgs.iter()
                .find(|m| m.role == "user")
                .and_then(|m| m.content.as_deref())
                .and_then(first_line_snippet)
        });

        out_sessions.push(SessionRow {
            id: sess.id.clone(),
            parent_id: sess.parent_id.clone(),
            directory: sess.cwd.clone(),
            title,
            task_type: Some(sess.source.clone()),
        });

        // 建立 tool_call_id -> tool_name 反查映射（修复 NAS 旧库 tool_name 为空问题）
        let mut call_id_to_name: HashMap<String, String> = HashMap::new();
        for m in &msgs {
            if m.role == "assistant" {
                if let Some(tc_str) = m.tool_calls.as_deref() {
                    extract_tool_call_names(tc_str, &mut call_id_to_name);
                }
            }
        }

        // 分析 assistant 消息步进间隔：判定是否实时逐条落库，并统计每小时桶的 assistant 数量与合法耗时
        let mut total_steps = 0usize;
        let mut valid_steps = 0usize;
        let mut batch_noise_steps = 0usize;
        // hour_bucket -> (assistant_count, first_ts_ms, sum_valid_dur_ms)
        let mut hour_buckets: BTreeMap<i64, (i64, i64, i64)> = BTreeMap::new();
        let mut asst_total = 0i64;

        for (i, m) in msgs.iter().enumerate() {
            if m.role == "assistant" {
                asst_total += 1;
                let mut step_dur: Option<i64> = None;
                if i > 0 {
                    let prev = &msgs[i - 1];
                    if (prev.role == "user" || prev.role == "tool") && m.ts_ms >= prev.ts_ms {
                        let dt = m.ts_ms - prev.ts_ms;
                        total_steps += 1;
                        if dt < MIN_REALTIME_STEP_MS {
                            batch_noise_steps += 1;
                        } else if dt <= MAX_REALTIME_STEP_MS {
                            valid_steps += 1;
                            step_dur = Some(dt);
                        }
                    }
                }
                if m.ts_ms > 0 {
                    let hb = m.ts_ms.div_euclid(HOUR_MS);
                    let entry = hour_buckets.entry(hb).or_insert((0, m.ts_ms, 0));
                    entry.0 += 1;
                    entry.1 = entry.1.min(m.ts_ms);
                    if let Some(d) = step_dur {
                        entry.2 += d;
                    }
                }
            }
        }
        // 严格实时门禁：≥80% 步处于 [50ms, 600s] 且 <50ms 批量写噪声 ≤10%
        let is_realtime = total_steps > 0
            && valid_steps * 100 >= total_steps * 80
            && batch_noise_steps * 100 <= total_steps * 10;

        // 提取工具调用行（错误状态全量还原，耗时仅在实时落库会话填充）
        for (i, m) in msgs.iter().enumerate() {
            if m.role != "tool" {
                continue;
            }
            let tool_name = m
                .tool_name
                .clone()
                .or_else(|| {
                    m.tool_call_id
                        .as_deref()
                        .and_then(|cid| call_id_to_name.get(cid).cloned())
                })
                .unwrap_or_else(|| "unknown".to_string());
            let status = if is_tool_error(m.content.as_deref()) {
                "error"
            } else {
                "completed"
            }
            .to_string();
            let duration_ms = if is_realtime && i > 0 {
                let prev = &msgs[i - 1];
                if (prev.role == "assistant" || prev.role == "tool") && m.ts_ms > prev.ts_ms {
                    let dt = m.ts_ms - prev.ts_ms;
                    (dt <= MAX_TOOL_DURATION_MS).then_some(dt)
                } else {
                    None
                }
            } else {
                None
            };
            let started_at = if m.ts_ms > 0 { m.ts_ms } else { sess.started_at_ms };
            out_tools.push(ToolRow {
                id: format!("{}:{}", sess.id, m.id),
                session_id: sess.id.clone(),
                tool_name,
                status,
                started_at,
                duration_ms,
            });
        }

        // 跳过完全零用量的空会话（无任何 token 与调用）
        let smu_rows = smu_by_sid.remove(&sess.id).unwrap_or_default();
        let model_entries = reconcile_session_models(&sess, smu_rows, asst_total);
        if model_entries.is_empty() {
            continue;
        }

        // 准备小时桶列表；若无有效消息时间戳或只占 1 个小时桶，保持 1 桶不拆
        let buckets: Vec<(i64, i64, i64, i64)> = if hour_buckets.len() <= 1 {
            let total_valid_dur: i64 = hour_buckets.values().map(|v| v.2).sum();
            let hb = sess.started_at_ms.div_euclid(HOUR_MS);
            vec![(hb, asst_total.max(1), sess.started_at_ms, total_valid_dur)]
        } else {
            hour_buckets
                .into_iter()
                .map(|(hb, (cnt, first_ts, dur))| (hb, cnt, first_ts, dur))
                .collect()
        };

        let total_model_out: i64 = model_entries.iter().map(|e| e.output).sum();
        let total_model_calls: i64 = model_entries.iter().map(|e| e.calls.max(1)).sum();
        let weights: Vec<i64> = buckets.iter().map(|b| b.1).collect();

        for (midx, entry) in model_entries.into_iter().enumerate() {
            let calls = entry.calls.max(1);
            // 实时会话下该模型分得的总耗时权重（按输出占比，无输出时按调用占比）
            let model_dur_ratio = if total_model_out > 0 {
                entry.output as f64 / total_model_out as f64
            } else {
                calls as f64 / total_model_calls.max(1) as f64
            };

            if buckets.len() == 1 || calls == 1 {
                // 单桶或单次调用：整行落在主桶（若多桶但仅 1 次调用，落到权重最大桶）
                let best_idx = buckets
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, b)| b.1)
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                let (hb, _, ts_ms, dur_ms) = buckets[best_idx];
                let d = if is_realtime && dur_ms > 0 {
                    let v = (dur_ms as f64 * model_dur_ratio).round() as i64;
                    (v > 0).then_some(v)
                } else {
                    None
                };
                out_models.push(ModelRow {
                    id: format!("{}:{midx}:{hb}", sess.id),
                    session_id: sess.id.clone(),
                    model_id: entry.model,
                    provider_id: entry.provider,
                    agent: Some(sess.source.clone()),
                    started_at: if buckets.len() == 1 { sess.started_at_ms } else { ts_ms },
                    duration_ms: d,
                    input: entry.raw_input.saturating_add(entry.cache_read),
                    output: entry.output,
                    reasoning: entry.reasoning,
                    cache_read: entry.cache_read,
                    cache_write: entry.cache_write,
                    call_count: calls,
                });
                continue;
            }

            // 跨小时守恒分摊：先分 call_count（若 calls < buckets.len() 只保留有调用的桶）
            let alloc_calls = hamilton_apportion(calls, &weights);
            // 活跃桶子集（call_count > 0）
            let active_indices: Vec<usize> = alloc_calls
                .iter()
                .enumerate()
                .filter_map(|(i, &c)| (c > 0).then_some(i))
                .collect();
            let active_weights: Vec<i64> = active_indices.iter().map(|&i| weights[i]).collect();

            // 分别守恒分配 raw_input 与 cache_read，再相加为 input = raw_input + cache_read，
            // 从数学上保证每桶严格满足 input >= cache_read 且总和 100% 守恒
            let alloc_raw_in = hamilton_apportion(entry.raw_input, &active_weights);
            let alloc_cr = hamilton_apportion(entry.cache_read, &active_weights);
            let alloc_cw = hamilton_apportion(entry.cache_write, &active_weights);
            let alloc_out = hamilton_apportion(entry.output, &active_weights);
            let alloc_reas = hamilton_apportion(entry.reasoning, &active_weights);

            for (pos, &bidx) in active_indices.iter().enumerate() {
                let (hb, _, ts_ms, dur_ms) = buckets[bidx];
                let d = if is_realtime && dur_ms > 0 {
                    let v = (dur_ms as f64 * model_dur_ratio).round() as i64;
                    (v > 0).then_some(v)
                } else {
                    None
                };
                out_models.push(ModelRow {
                    id: format!("{}:{midx}:{hb}", sess.id),
                    session_id: sess.id.clone(),
                    model_id: entry.model.clone(),
                    provider_id: entry.provider.clone(),
                    agent: Some(sess.source.clone()),
                    started_at: ts_ms,
                    duration_ms: d,
                    input: alloc_raw_in[pos].saturating_add(alloc_cr[pos]),
                    output: alloc_out[pos],
                    reasoning: alloc_reas[pos],
                    cache_read: alloc_cr[pos],
                    cache_write: alloc_cw[pos],
                    call_count: alloc_calls[bidx],
                });
            }
        }
    }

    Ok(())
}

/// 合并同一会话的 `session_model_usage` 与 `sessions` 总计：
/// 保留多模型拆分，同时对 `sessions > sum(smu)` 的历史缺口补一条主模型残差行。
fn reconcile_session_models(
    sess: &RawSession,
    smu_rows: Vec<ModelUsageEntry>,
    asst_total: i64,
) -> Vec<ModelUsageEntry> {
    let default_model = sess.model.clone().unwrap_or_else(|| "unknown".to_string());
    let default_provider = sess
        .billing_provider
        .clone()
        .unwrap_or_else(|| "unknown".to_string());

    // 合并同 (model, provider) 的多 task 行（如主对话 + compression / title_generation）
    let mut merged: BTreeMap<(String, String), ModelUsageEntry> = BTreeMap::new();
    for r in smu_rows {
        if r.raw_input + r.output + r.cache_read + r.cache_write == 0 && r.calls == 0 {
            continue;
        }
        let m = if r.model.is_empty() { default_model.clone() } else { r.model };
        let p = if r.provider.is_empty() { default_provider.clone() } else { r.provider };
        let e = merged.entry((m.clone(), p.clone())).or_insert(ModelUsageEntry {
            model: m,
            provider: p,
            calls: 0,
            raw_input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
        });
        e.calls += r.calls;
        e.raw_input += r.raw_input;
        e.output += r.output;
        e.cache_read += r.cache_read;
        e.cache_write += r.cache_write;
        e.reasoning += r.reasoning;
    }

    let mut out: Vec<ModelUsageEntry> = merged.into_values().collect();
    if out.is_empty() {
        if sess.raw_input + sess.output + sess.cache_read + sess.cache_write == 0 {
            return Vec::new();
        }
        let calls = if sess.api_call_count > 0 {
            sess.api_call_count
        } else {
            asst_total.max(1)
        };
        out.push(ModelUsageEntry {
            model: default_model,
            provider: default_provider,
            calls,
            raw_input: sess.raw_input,
            output: sess.output,
            cache_read: sess.cache_read,
            cache_write: sess.cache_write,
            reasoning: sess.reasoning,
        });
        return out;
    }

    // 核算残差：若 sessions 总计明显高于 smu 之和（旧版未写 smu 的前期调用），补一条主模型残差行
    let smu_in: i64 = out.iter().map(|e| e.raw_input).sum();
    let smu_out: i64 = out.iter().map(|e| e.output).sum();
    let smu_cr: i64 = out.iter().map(|e| e.cache_read).sum();
    let smu_cw: i64 = out.iter().map(|e| e.cache_write).sum();
    let smu_reas: i64 = out.iter().map(|e| e.reasoning).sum();
    let smu_calls: i64 = out.iter().map(|e| e.calls).sum();

    let rem_in = (sess.raw_input - smu_in).max(0);
    let rem_out = (sess.output - smu_out).max(0);
    let rem_cr = (sess.cache_read - smu_cr).max(0);
    let rem_cw = (sess.cache_write - smu_cw).max(0);
    let rem_reas = (sess.reasoning - smu_reas).max(0);
    if rem_in + rem_out + rem_cr + rem_cw > 0 {
        let rem_calls = (sess.api_call_count - smu_calls).max(1);
        out.push(ModelUsageEntry {
            model: default_model,
            provider: default_provider,
            calls: rem_calls,
            raw_input: rem_in,
            output: rem_out,
            cache_read: rem_cr,
            cache_write: rem_cw,
            reasoning: rem_reas,
        });
    }
    out
}

/// 最大余数法（Hamilton apportionment）：把非负整数 `total` 按正权重 `weights` 严格守恒分配。
fn hamilton_apportion(total: i64, weights: &[i64]) -> Vec<i64> {
    let n = weights.len();
    if n == 0 {
        return Vec::new();
    }
    if total <= 0 {
        return vec![0; n];
    }
    let wsum: i64 = weights.iter().map(|&w| w.max(0)).sum();
    if wsum <= 0 {
        let mut res = vec![0; n];
        res[0] = total;
        return res;
    }
    let mut floors = vec![0i64; n];
    let mut rems: Vec<(f64, usize)> = Vec::with_capacity(n);
    let mut assigned = 0i64;
    for (i, &w) in weights.iter().enumerate() {
        let exact = (total as f64) * (w.max(0) as f64) / (wsum as f64);
        let f = exact.floor() as i64;
        floors[i] = f;
        assigned += f;
        rems.push((exact - (f as f64), i));
    }
    let leftover = (total - assigned).max(0) as usize;
    rems.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for &(_, idx) in rems.iter().take(leftover.min(n)) {
        floors[idx] += 1;
    }
    floors
}

/// 解析 assistant 的 `tool_calls` JSON，建立 `call_id -> tool_name` 映射。
fn extract_tool_call_names(raw: &str, out: &mut HashMap<String, String>) {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let Some(arr) = v.as_array() else {
        return;
    };
    for item in arr {
        let id = item.get("id").and_then(Value::as_str);
        let name = item
            .pointer("/function/name")
            .and_then(Value::as_str)
            .or_else(|| item.get("name").and_then(Value::as_str));
        if let (Some(id), Some(name)) = (id, name) {
            if !id.is_empty() && !name.is_empty() {
                out.insert(id.to_string(), name.to_string());
            }
        }
    }
}

/// 识别 Hermes 工具回包是否执行失败：
/// 90%+ 为结构化 JSON 字典，精确检查 `error`（非 null/false/空）、`success === false`、`exit_code != 0`。
fn is_tool_error(content: Option<&str>) -> bool {
    let Some(raw) = content else {
        return false;
    };
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if s.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(s) {
            if let Some(err) = map.get("error") {
                match err {
                    Value::Null | Value::Bool(false) => {}
                    Value::String(t) if t.trim().is_empty() || t.eq_ignore_ascii_case("none") => {}
                    _ => return true,
                }
            }
            if map.get("success").and_then(Value::as_bool) == Some(false) {
                return true;
            }
            if let Some(code) = map.get("exit_code").and_then(Value::as_i64) {
                if code != 0 {
                    return true;
                }
            }
            return false;
        }
    }
    s.starts_with("Error:") || s.starts_with("Tool execution error")
}

fn first_line_snippet(text: &str) -> Option<String> {
    let cleaned: String = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?
        .chars()
        .take(80)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

struct LiveSessMeta {
    parent_id: Option<String>,
    end_reason: Option<String>,
    started_at: i64,
    title: Option<String>,
    display_name: Option<String>,
}

/// 计算会话的租约归属根：与 Hermes 侧一致，沿 `parent.end_reason='compression'` 向上追溯到压缩链根。
fn live_lease_key(sid: &str, meta: &HashMap<String, LiveSessMeta>) -> String {
    let mut cur = sid.to_string();
    let mut seen = HashSet::new();
    while seen.insert(cur.clone()) {
        let Some(m) = meta.get(&cur) else { break };
        let Some(pid) = m.parent_id.as_ref() else { break };
        let parent_is_compression = meta
            .get(pid)
            .map(|p| p.end_reason.as_deref() == Some("compression"))
            .unwrap_or(false);
        if !parent_is_compression {
            break;
        }
        cur = pid.clone();
    }
    cur
}

fn parse_live_tool_names(tool_calls: &str, fallback: &str) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(tool_calls) {
        for item in arr {
            let name = item
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .or_else(|| item.get("name").and_then(|n| n.as_str()));
            if let Some(n) = name {
                let n = n.trim();
                if !n.is_empty() && !names.iter().any(|x| x == n) {
                    names.push(n.to_string());
                }
            }
        }
    }
    if names.is_empty() {
        let fb = fallback.trim();
        if !fb.is_empty() {
            return Some(fb.to_string());
        }
        return None;
    }
    Some(names.join(" / "))
}

/// 只读打开 Hermes 实时库，基于 `session_turn_leases` + 最新消息推导运行态快照。
fn read_live_states(path: &Path, now_ms: i64) -> Result<HermesLiveSnapshot, AppError> {
    let conn = open_ro(path)?;
    let empty = || HermesLiveSnapshot {
        available: true,
        active: Vec::new(),
    };
    if !has_table(&conn, "sessions") || !has_table(&conn, "session_turn_leases") {
        return Ok(empty());
    }

    let scols = table_cols(&conn, "sessions");
    let opt_col = |name: &str| -> String {
        if scols.contains(name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };
    let sql = format!(
        "SELECT id, {}, {}, COALESCE(started_at, 0.0), {}, {} FROM sessions",
        opt_col("parent_session_id"),
        opt_col("end_reason"),
        opt_col("title"),
        opt_col("display_name"),
    );
    let mut meta: HashMap<String, LiveSessMeta> = HashMap::new();
    {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                LiveSessMeta {
                    parent_id: r.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
                    end_reason: r.get::<_, Option<String>>(2)?,
                    started_at: sec_to_ms(r.get::<_, f64>(3)?),
                    title: r.get::<_, Option<String>>(4)?.filter(|s| !s.trim().is_empty()),
                    display_name: r
                        .get::<_, Option<String>>(5)?
                        .filter(|s| !s.trim().is_empty()),
                },
            ))
        })?;
        for row in rows {
            let (id, m) = row?;
            meta.insert(id, m);
        }
    }
    if meta.is_empty() {
        return Ok(empty());
    }

    let mut lineage_groups: HashMap<String, Vec<String>> = HashMap::new();
    for sid in meta.keys() {
        let root = live_lease_key(sid, &meta);
        lineage_groups.entry(root).or_default().push(sid.clone());
    }

    let has_messages = has_table(&conn, "messages");
    let mcols = if has_messages {
        table_cols(&conn, "messages")
    } else {
        HashSet::new()
    };
    let opt_m = |name: &str| -> String {
        if mcols.contains(name) {
            format!("COALESCE({name}, '')")
        } else {
            "''".to_string()
        }
    };
    let ts_expr = if mcols.contains("timestamp") {
        "COALESCE(timestamp, 0.0)".to_string()
    } else {
        "0.0".to_string()
    };
    let msg_sql = format!(
        "SELECT role, {}, {}, {}, {} FROM messages WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
        opt_m("finish_reason"),
        opt_m("tool_calls"),
        opt_m("tool_name"),
        ts_expr,
    );

    let mut lease_stmt = conn.prepare(
        "SELECT conversation_id, acquired_at, expires_at FROM session_turn_leases WHERE expires_at > ?1",
    )?;
    let leases: Vec<(String, f64, f64)> = lease_stmt
        .query_map([now_ms as f64 / 1000.0], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut active: Vec<HermesLiveSession> = Vec::new();
    for (conversation_id, acquired_at, expires_at) in leases {
        let Some(candidates) = lineage_groups.get(&conversation_id) else {
            continue;
        };
        let Some(sid) = candidates.iter().max_by_key(|sid| {
            meta.get(*sid)
                .map(|m| {
                    let rank = if m.end_reason.as_deref() == Some("compression") {
                        0
                    } else {
                        1
                    };
                    (m.started_at, rank)
                })
                .unwrap_or((0, 0))
        }) else {
            continue;
        };
        let m = &meta[sid];
        let lease_exp_ms = sec_to_ms(expires_at);
        let acquired_ms = sec_to_ms(acquired_at);
        if lease_exp_ms <= now_ms {
            continue;
        }

        let mut phase = "thinking".to_string();
        let mut tool_name: Option<String> = None;
        let mut phase_started_ms = acquired_ms;
        if has_messages {
            let mut stmt = conn.prepare(&msg_sql)?;
            let last = stmt
                .query_row([sid.as_str()], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, f64>(4)?,
                    ))
                })
                .optional()?;
            if let Some((role, finish_reason, tool_calls, msg_tool_name, ts)) = last {
                let ts_ms = if ts > 0.0 { sec_to_ms(ts) } else { acquired_ms };
                if ts_ms > 0 {
                    phase_started_ms = ts_ms;
                }
                match role.as_str() {
                    "assistant" if finish_reason == "tool_calls" => {
                        phase = "tool".to_string();
                        tool_name = parse_live_tool_names(&tool_calls, &msg_tool_name);
                    }
                    "assistant" => {
                        // 最终回答已落盘，租约尚未释放的收尾窗口不算运行中
                        continue;
                    }
                    _ => {}
                }
            }
        }
        if phase_started_ms <= 0 || now_ms.saturating_sub(phase_started_ms) > LIVE_MAX_AGE_MS {
            continue;
        }
        let root_session_id = m.parent_id.clone().unwrap_or_else(|| sid.clone());
        let is_subagent = m.parent_id.is_some();
        let agent = if is_subagent {
            m.title.clone().or_else(|| m.display_name.clone())
        } else {
            None
        };
        active.push(HermesLiveSession {
            session_id: sid.clone(),
            root_session_id,
            is_subagent,
            agent,
            phase,
            tool_name,
            phase_started_at_ms: phase_started_ms,
            lease_expires_at_ms: lease_exp_ms,
        });
    }
    active.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    Ok(HermesLiveSnapshot {
        available: true,
        active,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hermes-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_hermes_db(path: &Path, include_smu: bool, realtime: bool) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions(
                id TEXT PRIMARY KEY, source TEXT, model TEXT, parent_session_id TEXT,
                started_at REAL, cwd TEXT, title TEXT, billing_provider TEXT,
                api_call_count INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER
             );
             CREATE TABLE messages(
                id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, role TEXT,
                content TEXT, tool_call_id TEXT, tool_calls TEXT, tool_name TEXT, timestamp REAL
             );",
        )
        .unwrap();
        if include_smu {
            conn.execute_batch(
                "CREATE TABLE session_model_usage(
                    session_id TEXT, model TEXT, billing_provider TEXT,
                    api_call_count INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                    cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER
                 );",
            )
            .unwrap();
        }

        // 跨两个小时的会话：10:50 有 1 次调用，11:10 有 3 次调用（共 4 次）
        let t0 = 1_780_000_000.0; // 某小时内
        let t_next = t0 + 3600.0;
        conn.execute(
            "INSERT INTO sessions VALUES('s1','cli','mimo-v2.5-pro',NULL,?1,'C:\\proj','跨小时会话','xiaomi',4,1000,400,4000,0,80)",
            [t0],
        )
        .unwrap();
        if include_smu {
            // 故意让 smu 只覆盖 2 次调用，检验残差对账
            conn.execute(
                "INSERT INTO session_model_usage VALUES('s1','mimo-v2.5-pro','xiaomi',2,500,200,2000,0,40)",
                [],
            )
            .unwrap();
        }
        let step = if realtime { 5.0 } else { 0.002 };
        // 小时 1：1 次 assistant + 1 次失败工具（含 tool_calls 反查）
        conn.execute(
            "INSERT INTO messages(session_id,role,content,timestamp) VALUES('s1','user','hello',?1)",
            [t0],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages(session_id,role,tool_calls,timestamp) VALUES('s1','assistant','[{\"id\":\"c1\",\"function\":{\"name\":\"terminal\"}}]',?1)",
            [t0 + step],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages(session_id,role,content,tool_call_id,tool_name,timestamp) VALUES('s1','tool','{\"output\":\"err\",\"exit_code\":1}','c1',NULL,?1)",
            [t0 + step + if realtime { 1.0 } else { 0.001 }],
        )
        .unwrap();
        // 小时 2：3 次 assistant + 1 次成功工具
        for k in 0..3 {
            let base = t_next + (k as f64) * 20.0;
            conn.execute(
                "INSERT INTO messages(session_id,role,content,timestamp) VALUES('s1','user','u',?1)",
                [base],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages(session_id,role,content,timestamp) VALUES('s1','assistant','ok',?1)",
                [base + step],
            )
            .unwrap();
            if k == 0 {
                conn.execute(
                    "INSERT INTO messages(session_id,role,content,tool_name,timestamp) VALUES('s1','tool','{\"output\":\"ok\",\"exit_code\":0}','read_file',?1)",
                    [base + step + if realtime { 0.5 } else { 0.001 }],
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn apportions_cross_hour_and_reconciles_smu_and_realtime_gate() {
        let dir = temp_dir("realtime");
        let src_rt = dir.join("rt.db");
        let src_dup = dir.join("dup.db");
        let idx = dir.join("index.sqlite");
        make_hermes_db(&src_rt, true, true);
        make_hermes_db(&src_dup, false, false); // 同 session_id 's1'，低优先级应被去重跳过

        let mut indexer = HermesIndexer::new(vec![src_rt, src_dup], idx.clone());
        let st = indexer.ensure_fresh(true).unwrap();
        assert!(st.available);
        assert_eq!(st.sessions, 1);
        assert_eq!(st.requests, 4);
        assert_eq!(st.tools, 2);

        let conn = Connection::open(&idx).unwrap();
        // 核验总 Token 与 call_count 100% 守恒，且每行 input >= cache_read
        let (sum_in, sum_out, sum_cr, sum_calls, bad_rows, dur_cnt): (i64, i64, i64, i64, i64, i64) =
            conn.query_row(
                "SELECT SUM(input_tokens), SUM(output_tokens), SUM(cache_read_input_tokens),
                        SUM(call_count),
                        SUM(CASE WHEN input_tokens < cache_read_input_tokens THEN 1 ELSE 0 END),
                        SUM(CASE WHEN duration_ms IS NOT NULL AND duration_ms > 0 THEN 1 ELSE 0 END)
                 FROM hermes_model_usage",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!((sum_in, sum_out, sum_cr, sum_calls, bad_rows), (5000, 400, 4000, 4, 0));
        assert!(dur_cnt > 0, "实时落库会话应反推出有效耗时");

        // 核验工具反查名称与错误状态
        let err_tool: (String, String, Option<i64>) = conn
            .query_row(
                "SELECT tool_name, status, duration_ms FROM hermes_tool_usage WHERE status = 'error'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(err_tool.0, "terminal");
        assert_eq!(err_tool.1, "error");
        assert!(err_tool.2.is_some());
    }

    #[test]
    fn batch_written_sessions_leave_duration_null() {
        let dir = temp_dir("batch");
        let src = dir.join("batch.db");
        let idx = dir.join("index.sqlite");
        make_hermes_db(&src, false, false);

        let mut indexer = HermesIndexer::new(vec![src], idx.clone());
        indexer.ensure_fresh(true).unwrap();

        let conn = Connection::open(&idx).unwrap();
        let non_null_dur: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM hermes_model_usage WHERE duration_ms IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_null_dur, 0, "批量落库会话耗时必须留 NULL");

        let non_null_tool_dur: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM hermes_tool_usage WHERE duration_ms IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_null_tool_dur, 0, "批量落库工具耗时必须留 NULL");
    }

    #[test]
    fn live_states_follow_turn_leases_and_latest_message_phase() {
        let dir = temp_dir("live");
        let src = dir.join("state.db");
        let idx = dir.join("index.sqlite");
        let conn = Connection::open(&src).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions(
                id TEXT PRIMARY KEY, parent_session_id TEXT, end_reason TEXT,
                started_at REAL, title TEXT, display_name TEXT
             );
             CREATE TABLE messages(
                id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, role TEXT,
                tool_name TEXT, timestamp REAL, finish_reason TEXT, tool_calls TEXT
             );
             CREATE TABLE session_turn_leases(
                conversation_id TEXT PRIMARY KEY, holder TEXT,
                acquired_at REAL, expires_at REAL
             );",
        )
        .unwrap();
        let now_s = 1_800_000_000.0f64;
        let now = (now_s * 1000.0) as i64;
        conn.execute_batch(&format!(
            "INSERT INTO sessions VALUES('s-main', NULL, NULL, {}, NULL, NULL);
             INSERT INTO sessions VALUES('s-sub', 's-main', NULL, {}, 'researcher', NULL);
             INSERT INTO sessions VALUES('s-old', NULL, NULL, {}, NULL, NULL);
             INSERT INTO sessions VALUES('s-done', NULL, NULL, {}, NULL, NULL);
             INSERT INTO sessions VALUES('s-comp-root', NULL, 'compression', {}, NULL, NULL);
             INSERT INTO sessions VALUES('s-comp-child', 's-comp-root', NULL, {}, NULL, NULL);
             INSERT INTO messages(session_id, role, timestamp) VALUES('s-main', 'user', {});
             INSERT INTO messages(session_id, role, timestamp, finish_reason, tool_calls)
                VALUES('s-sub', 'assistant', {}, 'tool_calls',
                       '[{{\"function\":{{\"name\":\"web_search\"}}}},{{\"function\":{{\"name\":\"terminal\"}}}}]');
             INSERT INTO messages(session_id, role, timestamp) VALUES('s-old', 'user', {});
             INSERT INTO messages(session_id, role, timestamp, finish_reason)
                VALUES('s-done', 'assistant', {}, 'stop');
             INSERT INTO messages(session_id, role, timestamp) VALUES('s-comp-root', 'assistant', {});
             INSERT INTO messages(session_id, role, timestamp) VALUES('s-comp-child', 'user', {});
             INSERT INTO session_turn_leases VALUES('s-main', 'h', {}, {});
             INSERT INTO session_turn_leases VALUES('s-sub', 'h', {}, {});
             INSERT INTO session_turn_leases VALUES('s-old', 'h', {}, {});
             INSERT INTO session_turn_leases VALUES('s-done', 'h', {}, {});
             INSERT INTO session_turn_leases VALUES('s-comp-root', 'h', {}, {});",
            now_s - 100.0,
            now_s - 90.0,
            now_s - 100.0,
            now_s - 80.0,
            now_s - 500.0,
            now_s - 50.0,
            now_s - 10.0,
            now_s - 5.0,
            now_s - 20.0,
            now_s - 2.0,
            now_s - 30.0,
            now_s - 4.0,
            now_s - 30.0,
            now_s + 60.0,
            now_s - 30.0,
            now_s + 60.0,
            now_s - 100.0,
            now_s - 1.0,
            now_s - 30.0,
            now_s + 60.0,
            now_s - 20.0,
            now_s + 60.0,
        ))
        .unwrap();
        drop(conn);

        let mut indexer = HermesIndexer::new(vec![src], idx);
        let snap = indexer.poll_live_states_at(now);
        assert!(snap.available);
        assert_eq!(snap.active.len(), 3, "活跃: {:#?}", snap.active);

        let main = snap.active.iter().find(|s| s.session_id == "s-main").unwrap();
        assert_eq!(main.phase, "thinking");
        assert_eq!(main.root_session_id, "s-main");
        assert!(!main.is_subagent);
        assert_eq!(main.phase_started_at_ms, now - 10_000);

        let sub = snap.active.iter().find(|s| s.session_id == "s-sub").unwrap();
        assert_eq!(sub.phase, "tool");
        assert_eq!(sub.tool_name.as_deref(), Some("web_search / terminal"));
        assert_eq!(sub.root_session_id, "s-main");
        assert!(sub.is_subagent);
        assert_eq!(sub.agent.as_deref(), Some("researcher"));

        let comp = snap
            .active
            .iter()
            .find(|s| s.session_id == "s-comp-child")
            .unwrap();
        assert_eq!(comp.phase, "thinking");
        assert_eq!(comp.root_session_id, "s-comp-root");
        assert_eq!(comp.phase_started_at_ms, now - 4_000);
        assert!(!snap.active.iter().any(|s| s.session_id == "s-old"));
        assert!(!snap.active.iter().any(|s| s.session_id == "s-done"));

        // 指纹未变时命中缓存，并按 now 剔除已过期租约
        indexer.live_last_checked = None;
        let expired = indexer.poll_live_states_at(now + 61_000);
        assert!(expired.active.is_empty());
    }

    #[test]
    fn retains_purged_live_session_on_incremental_sync() {
        let dir = temp_dir("retain-purged");
        let src = dir.join("state.db");
        let idx = dir.join("index.sqlite");
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions(
                    id TEXT PRIMARY KEY, source TEXT, model TEXT, parent_session_id TEXT,
                    started_at REAL, cwd TEXT, title TEXT, billing_provider TEXT,
                    api_call_count INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                    cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER
                 );
                 CREATE TABLE messages(
                    id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, role TEXT,
                    content TEXT, tool_call_id TEXT, tool_calls TEXT, tool_name TEXT, timestamp REAL
                 );
                 INSERT INTO sessions VALUES('s1','cli','claude-opus-4-6',NULL,1700000000.0,'C:\\p','old','anthropic',1,100,20,0,0,0);
                 INSERT INTO sessions VALUES('s2','cli','claude-opus-4-6',NULL,1700000100.0,'C:\\p','keep','anthropic',1,200,40,0,0,0);
                 INSERT INTO messages(session_id,role,tool_name,timestamp) VALUES('s1','tool','bash',1700000005.0);
                 INSERT INTO messages(session_id,role,tool_name,timestamp) VALUES('s2','tool','read',1700000105.0);",
            )
            .unwrap();
        }

        let mut indexer = HermesIndexer::new(vec![src.clone()], idx.clone());
        indexer.min_interval = Duration::ZERO;
        let st0 = indexer.ensure_fresh(true).unwrap();
        assert_eq!((st0.sessions, st0.requests, st0.tools), (2, 2, 2));

        // 上游实时库清理 s1，新增 s3
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(
                "DELETE FROM sessions WHERE id='s1';
                 DELETE FROM messages WHERE session_id='s1';
                 INSERT INTO sessions VALUES('s3','cli','claude-opus-4-6',NULL,1700000200.0,'C:\\p','new','anthropic',1,300,60,0,0,0);
                 INSERT INTO messages(session_id,role,tool_name,timestamp) VALUES('s3','tool','write',1700000205.0);",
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
            (st1.sessions, st1.requests, st1.tools),
            (3, 3, 3),
            "被上游实时库清理的 s1 历史用量与工具必须完整保留"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
#[cfg(test)]
mod tool_session_migration_tests {
    use super::*;

    #[test]
    fn ensure_tables_adds_and_backfills_session_id_without_clearing_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE hermes_tool_usage(
                id TEXT PRIMARY KEY,
                tool_name TEXT NOT NULL,
                status TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                duration_ms INTEGER
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO hermes_tool_usage(id, tool_name, status, started_at, duration_ms)
             VALUES('20260528_045322_1eb4b7:m1', 'bash', 'error', 100, NULL)",
            [],
        )
        .unwrap();

        ensure_tables(&conn).unwrap();
        ensure_tables(&conn).unwrap(); // 幂等

        let (sid, status, dur): (String, String, Option<i64>) = conn
            .query_row(
                "SELECT session_id, status, duration_ms FROM hermes_tool_usage WHERE id='20260528_045322_1eb4b7:m1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(sid, "20260528_045322_1eb4b7");
        assert_eq!(status, "error");
        assert_eq!(dur, None);

        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM hermes_tool_usage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 1);
    }
}
