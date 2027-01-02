//! DSH 会话日志索引器。
//!
//! DSH 没有 SQLite 用量库，只有 `~/.dsh/sessions/<项目>/<会话>/session[.v4].jsonl.zstd`
//! （多帧 zstd、逐帧追加）。本模块把这些日志物化成 zcode 同构的查询表，供统一查询层
//! 通过 ATTACH + UNION VIEW 使用。
//!
//! 运行边界（硬约束）：
//! - 本模块没有任何后台线程、定时器或文件 watcher；只在 `ensure_fresh` 被调用时工作。
//! - 调用方（查询命令）只在 App 运行、窗口可见时调用；App 退出后不留下任何活动。
//! - 只写 `dsh-index.sqlite`；`~/.dsh` 与 zcode 库始终只读。
//!
//! 解析口径：
//! - v0/v4 同一会话两份并存时优先 v4（按目录去重，按会话 id 替换行）。
//! - `input_tokens = inputTokens + cacheReadTokens`（DSH 的 input 不含缓存读）。
//! - v4 的流式时间戳收在 `assistant/message.data.stream` 里（v0 才是独立的 chunk 事件）；
//!   首 token 取首个增量，批量 chunk 的首成员时间就是 `time0`。
//! - 没有 `assistant/message` 的 step 用 `llm/retry` + `turn/end` 合成 error 行。
//! - 逐帧流式解压、逐行解析，不把整个解压文件读进内存。

use crate::error::AppError;
use chrono::{Local, NaiveDateTime, TimeZone};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 索引库 schema 版本。DSH 数据只是缓存，版本不符时整库重建。
/// v5：从 v4 的 `assistant/message.data.stream` 提取首 token 时间（此前只认 v0 的独立 chunk 事件，
/// 导致 v4 会话的 TTFT/解码速度全空）。
/// v6：批量 chunk 的首 token 取 `time0`（首个成员时间），不再错误地叠加 `dt[0]`。
/// v7：`dsh_session` 增加 `is_headless`/`has_turn_end`/`turn_end_kind`；新增 `dsh_worker_runs` 表
/// 消费 `delegate_dsh.py` 的 `metrics.jsonl` 退出回执（含无回执死透兜底），并持久收口卡死的 `running` 行。
const SCHEMA_VERSION: i64 = 7;
/// 模型步在途新鲜窗口（与查询层 MAX_INFLIGHT_MS 一致）。
const MAX_INFLIGHT_MS: i64 = 600_000;
/// 工具调用在途新鲜窗口。
const MAX_OPEN_TOOL_MS: i64 = 900_000;
/// 增量刷新单次时间预算；超过就把剩余文件留给下一次刷新。
const DEFAULT_BUDGET_MS: u64 = 250;

pub fn default_sessions_root() -> PathBuf {
    if let Ok(p) = std::env::var("DSH_SESSIONS_PATH") {
        return PathBuf::from(p);
    }
    if let Ok(p) = std::env::var("DSH_HOME") {
        return PathBuf::from(p).join("sessions");
    }
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".dsh/sessions")
}

/// DSH 默认多根扫描目录：桌面会话 `~/.dsh/sessions` + Headless 外挂会话 `~/.dsh/sessions-headless`。
/// 环境变量 `DSH_SESSIONS_PATH` 显式设置时仍优先只扫该路径（兼容隔离测试与自定义单根）。
pub fn default_sessions_roots() -> Vec<PathBuf> {
    if let Ok(p) = std::env::var("DSH_SESSIONS_PATH") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return vec![PathBuf::from(trimmed)];
        }
    }
    let base = std::env::var("DSH_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".dsh")
        });
    vec![base.join("sessions"), base.join("sessions-headless")]
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexStats {
    /// 索引根目录是否存在（不存在时 available=false，查询层按空源处理）
    pub available: bool,
    pub sessions: i64,
    pub requests: i64,
    pub tools: i64,
    pub files: i64,
    pub indexed_at: i64,
    /// 本次刷新实际解析的文件数
    pub parsed_files: i64,
    /// 本次刷新是否走了全量重建
    pub full_rebuild: bool,
    pub last_error: Option<String>,
}

impl IndexStats {
    /// 索引器不可用时的占位状态（查询层仍然可以返回另一个源的数据）。
    pub fn error(message: String) -> Self {
        IndexStats {
            available: false,
            sessions: 0,
            requests: 0,
            tools: 0,
            files: 0,
            indexed_at: 0,
            parsed_files: 0,
            full_rebuild: false,
            last_error: Some(message),
        }
    }
}

/// 一个会话目录里选中的日志文件（v4 优先）。
struct SessionFile {
    dir_key: String,
    path: PathBuf,
    format: &'static str,
    size: u64,
    mtime: i64,
    is_headless: bool,
}

struct StoredFile {
    path: PathBuf,
    size: u64,
    mtime: i64,
    /// 台账里登记了 session，但 dsh_session / dsh_model_usage 里没有行。
    /// 这类目录通常是早先被按 session_id 全局删除误伤的幸存副本，必须重索引。
    orphan: bool,
}

struct Usage {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
}

struct Failure {
    code: String,
    message: String,
}

struct StepAcc {
    start: i64,
    end: Option<i64>,
    /// step/end 的时间；工具结果必须早于它，晚到的就是恢复时补发的旧结果
    step_end: Option<i64>,
    message_time: Option<i64>,
    first_chunk: Option<i64>,
    has_message: bool,
    usage: Option<Usage>,
    model: Option<String>,
    provider: Option<String>,
    retries: i64,
    failure: Option<Failure>,
    attempt_failure: Option<Failure>,
}

struct ToolAcc {
    call_id: String,
    name: String,
    turn: i64,
    step: i64,
    start: i64,
    end: Option<i64>,
    is_error: bool,
    /// result 是否到达（即使耗时超上限被置空，也说明调用已结束）
    result_seen: bool,
}

struct ModelRow {
    id: String,
    session_id: String,
    turn: i64,
    step: i64,
    model_id: String,
    provider_id: String,
    agent: String,
    status: String,
    started_at: i64,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
    ttft_ms: Option<i64>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    retry_count: i64,
    cancelled_by_user: i64,
    context_exceeded: i64,
    error_type: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
}

struct ToolRow {
    id: String,
    session_id: String,
    call_id: String,
    tool_name: String,
    status: String,
    started_at: i64,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
}

struct ParsedSession {
    id: String,
    raw_id: String,
    parent_id: Option<String>,
    directory: String,
    title: String,
    task_type: String,
    origin: Option<String>,
    agent: String,
    time_created: i64,
    time_updated: i64,
    is_headless: bool,
    has_turn_end: bool,
    turn_end_kind: Option<String>,
    rows: Vec<ModelRow>,
    tools: Vec<ToolRow>,
}

pub struct DshIndexer {
    roots: Vec<PathBuf>,
    db_path: PathBuf,
    budget: Duration,
    /// 两次增量之间的最小间隔；运行期由界面刷新触发，避免同一轮刷新反复扫盘。
    /// 取 2 秒：顶栏实时速度按刷新间隔（最短 5 秒）采样，10 秒节流会让 5 秒窗口
    /// 每两轮才有新数据，速度指标会周期性地掉回 0。
    min_interval: Duration,
    last_run: Option<Instant>,
    last_error: Option<String>,
    schema_ready: bool,
    last_stats: Option<IndexStats>,
    data_version: u64,
    /// `delegate_dsh.py` 的 `metrics.jsonl` 路径（只读消费退出回执）；测试默认 None 以隔离真实环境。
    worker_metrics_path: Option<PathBuf>,
    metrics_stamp_in_mem: Option<(u64, i64)>,
}

/// 默认 `delegate_dsh.py` 指标台账路径；可用 `DSH_WORKER_METRICS_FILE` 或 `DSH_WORKER_HOME` 覆盖。
pub fn default_worker_metrics_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("DSH_WORKER_METRICS_FILE") {
        let t = p.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    if cfg!(test) {
        // 单测隔离：避免无关测试读到本机真实 metrics.jsonl
        return None;
    }
    if let Ok(h) = std::env::var("DSH_WORKER_HOME") {
        let t = h.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t).join("metrics.jsonl"));
        }
    }
    dirs::home_dir().map(|h| h.join("AgentTools/dsh-worker/metrics.jsonl"))
}

/// 兜底创建 DSH 索引表，保证尚未扫描 DSH 时统一查询视图也能创建。
pub fn ensure_tables(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS dsh_files (
            dir TEXT PRIMARY KEY,
            path TEXT NOT NULL,
            format TEXT NOT NULL,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            session_id TEXT,
            indexed_at INTEGER NOT NULL,
            last_error TEXT
         );
         CREATE TABLE IF NOT EXISTS dsh_session (
            id TEXT PRIMARY KEY,
            raw_id TEXT,
            parent_id TEXT,
            directory TEXT NOT NULL,
            title TEXT,
            task_type TEXT,
            origin TEXT,
            agent TEXT,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            is_headless INTEGER NOT NULL DEFAULT 0,
            has_turn_end INTEGER NOT NULL DEFAULT 0,
            turn_end_kind TEXT
         );
         CREATE TABLE IF NOT EXISTS dsh_model_usage (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            turn INTEGER NOT NULL,
            step INTEGER NOT NULL,
            model_id TEXT NOT NULL,
            provider_id TEXT NOT NULL,
            agent TEXT,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            completed_at INTEGER,
            duration_ms INTEGER,
            time_to_first_token_ms INTEGER,
            input_tokens INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            cache_read_input_tokens INTEGER NOT NULL DEFAULT 0,
            cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0,
            reasoning_tokens INTEGER,
            retry_count INTEGER NOT NULL DEFAULT 0,
            cancelled_by_user INTEGER NOT NULL DEFAULT 0,
            context_exceeded INTEGER NOT NULL DEFAULT 0,
            error_type TEXT,
            error_code TEXT,
            error_message TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_dsh_mu_started ON dsh_model_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_dsh_mu_session ON dsh_model_usage(session_id);
         CREATE INDEX IF NOT EXISTS idx_dsh_mu_model ON dsh_model_usage(model_id);
         CREATE TABLE IF NOT EXISTS dsh_tool_usage (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            tool_call_id TEXT,
            tool_name TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            completed_at INTEGER,
            duration_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_dsh_tool_session ON dsh_tool_usage(session_id);
         CREATE INDEX IF NOT EXISTS idx_dsh_tool_started ON dsh_tool_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_dsh_mu_running ON dsh_model_usage(session_id) WHERE status='running';
         CREATE INDEX IF NOT EXISTS idx_dsh_tool_running ON dsh_tool_usage(session_id) WHERE status='running';
         CREATE INDEX IF NOT EXISTS idx_dsh_files_session ON dsh_files(session_id);
         CREATE TABLE IF NOT EXISTS dsh_worker_runs (
            session_id TEXT PRIMARY KEY,
            has_receipt INTEGER NOT NULL DEFAULT 1,
            ok INTEGER NOT NULL,
            exit_code INTEGER,
            failure_kind TEXT,
            error_message TEXT,
            started_at INTEGER NOT NULL DEFAULT 0,
            ended_at INTEGER NOT NULL DEFAULT 0,
            elapsed_ms INTEGER,
            preset TEXT,
            mode TEXT,
            project TEXT,
            stdout_bytes INTEGER NOT NULL DEFAULT 0,
            fallback_to_neon INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS idx_dsh_worker_runs_ended ON dsh_worker_runs(ended_at);",
    )?;
    Ok(())
}

impl DshIndexer {
    #[allow(dead_code)]
    pub fn new(root: PathBuf, db_path: PathBuf) -> Self {
        Self::new_multi(vec![root], db_path)
    }

    pub fn new_multi(roots: Vec<PathBuf>, db_path: PathBuf) -> Self {
        DshIndexer {
            roots,
            db_path,
            budget: Duration::from_millis(DEFAULT_BUDGET_MS),
            min_interval: Duration::from_secs(2),
            last_run: None,
            last_error: None,
            schema_ready: false,
            last_stats: None,
            data_version: 1,
            worker_metrics_path: default_worker_metrics_path(),
            metrics_stamp_in_mem: None,
        }
    }

    /// 指定 `metrics.jsonl` 路径（测试与自定义部署用）。
    pub fn with_worker_metrics_path(mut self, path: Option<PathBuf>) -> Self {
        self.worker_metrics_path = path;
        self
    }

    pub fn data_version(&self) -> u64 {
        self.data_version
    }

    #[allow(dead_code)]
    pub fn root(&self) -> &Path {
        self.roots
            .first()
            .map(PathBuf::as_path)
            .unwrap_or_else(|| Path::new("."))
    }

    #[allow(dead_code)]
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn any_root_exists(&self) -> bool {
        self.roots.iter().any(|r| r.exists())
    }

    /// 只在调用时工作：扫描文件、按 (size, mtime) 增量解析。没有后台线程。
    /// `full=true` 时忽略缓存全量重建（首次建库/schema 升级/手动重建）。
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
        // 即使 ~/.dsh 不存在也建空库：查询层需要一个可 attach 的索引库
        let mut conn = self.open()?;
        self.init_schema(&mut conn)?;
        self.last_run = Some(Instant::now());
        if !self.any_root_exists() {
            let mut stats = self.stats_with(&conn)?;
            stats.available = stats.requests > 0;
            self.last_stats = Some(stats.clone());
            return Ok(stats);
        }
        let files = self.scan()?;
        let mut stored = self.load_files(&conn)?;
        // 空索引（首次建库 / schema 升级后）不做时间预算：一次建完，避免首屏只有半个 DSH
        let effective_full = full || stored.is_empty();
        let started = Instant::now();
        let mut parsed_files = 0i64;
        let mut errors: Vec<String> = Vec::new();

        for f in &files {
            let st = stored.get(&f.dir_key);
            let unchanged = st
                .map(|s| s.path == f.path && s.size == f.size && s.mtime == f.mtime)
                .unwrap_or(false);
            // 台账有、数据表无的目录必须重索引：早先「消失目录按 session_id 全局删除」
            // 会抹掉幸存副本的行，而 (size,mtime) 未变会让它们永远被跳过。
            let orphan = st.map(|s| s.orphan).unwrap_or(false);
            if unchanged && !effective_full && !orphan {
                continue;
            }
            // 孤儿自愈不占增量预算：73 个旧会话必须一次补齐，不能每轮只补几个。
            if !effective_full && !orphan && started.elapsed() > self.budget {
                break;
            }
            match self.index_file(&mut conn, f) {
                Ok(()) => parsed_files += 1,
                Err(e) => {
                    let msg = format!("{}: {e}", f.path.display());
                    errors.push(msg.clone());
                    // 保留旧索引，只记错误；下次刷新还会重试（size/mtime 未更新）
                    let _ = conn.execute(
                        "INSERT INTO dsh_files(dir,path,format,size,mtime,session_id,indexed_at,last_error)
                         VALUES(?1,?2,?3,?4,?5,NULL,?6,?7)
                         ON CONFLICT(dir) DO UPDATE SET last_error=excluded.last_error",
                        params![
                            f.dir_key,
                            f.path.to_string_lossy().to_string(),
                            f.format,
                            f.size as i64,
                            f.mtime,
                            now_ms(),
                            msg
                        ],
                    );
                }
            }
        }

        // 仅清理 dsh_files 中已不存在的目录跟踪记录，绝不级联删 dsh_session / dsh_model_usage / dsh_tool_usage：
        // 避免 dsh-purge / 上游清理导致历史用量蒸发，同时也消除目录迁移撞 250ms 预算时的误删竞态。
        let present: HashSet<String> = files.iter().map(|f| f.dir_key.clone()).collect();
        let gone: Vec<String> = stored
            .drain()
            .filter(|(k, _)| !present.contains(k))
            .map(|(k, _)| k)
            .collect();
        let had_gone = !gone.is_empty();
        if had_gone {
            let tx = conn.transaction()?;
            let mut del_stmt = tx.prepare("DELETE FROM dsh_files WHERE dir=?1")?;
            for dir_key in &gone {
                del_stmt.execute(params![dir_key])?;
            }
            drop(del_stmt);
            tx.commit()?;
        }

        // 回执同步与 running 持久收口：即使本批没有文件变更（unchanged 跳过）也必须执行，
        // 否则被杀后日志不再增长的会话会永远卡在 running。
        let (closed_rows, worker_changed) =
            match self.reconcile_worker_runs_and_running(&mut conn, now_ms()) {
                Ok(v) => v,
                Err(e) => {
                    errors.push(format!("DSH 运行态收口失败: {e}"));
                    (0, false)
                }
            };

        let mutated = parsed_files > 0 || effective_full || closed_rows > 0 || worker_changed;
        if mutated {
            conn.execute(
                "INSERT INTO meta(key,value) VALUES('last_indexed_at',?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![now_ms().to_string()],
            )?;
            self.data_version += 1;
        }
        self.last_error = if errors.is_empty() {
            None
        } else {
            Some(errors.join("；"))
        };
        if !mutated && !had_gone && errors.is_empty() {
            if let Some(cached) = &self.last_stats {
                let mut s = cached.clone();
                s.parsed_files = 0;
                s.full_rebuild = false;
                s.last_error = None;
                return Ok(s);
            }
        }
        let mut stats = self.stats_with(&conn)?;
        stats.parsed_files = parsed_files;
        stats.full_rebuild = effective_full;
        let mut cached = stats.clone();
        cached.parsed_files = 0;
        cached.full_rebuild = false;
        self.last_stats = Some(cached);
        Ok(stats)
    }

    /// 测试用：跳过 2 秒节流立即跑一次增量（生产路径仍走 ensure_fresh）。
    #[cfg(test)]
    pub fn force_refresh(&mut self) -> Result<IndexStats, AppError> {
        self.last_run = None;
        self.ensure_fresh(false)
    }

    pub fn stats(&self) -> Result<IndexStats, AppError> {
        if let Some(cached) = &self.last_stats {
            return Ok(cached.clone());
        }
        let conn = self.open()?;
        ensure_tables(&conn)?;
        let mut stats = self.stats_with(&conn)?;
        if !self.any_root_exists() {
            stats.available = stats.requests > 0;
        }
        Ok(stats)
    }

    fn stats_with(&self, conn: &Connection) -> Result<IndexStats, AppError> {
        let sessions: i64 = conn.query_row("SELECT COUNT(*) FROM dsh_session", [], |r| r.get(0))?;
        let requests: i64 = conn.query_row("SELECT COUNT(*) FROM dsh_model_usage", [], |r| r.get(0))?;
        let tools: i64 = conn.query_row("SELECT COUNT(*) FROM dsh_tool_usage", [], |r| r.get(0))?;
        let files: i64 = conn.query_row("SELECT COUNT(*) FROM dsh_files", [], |r| r.get(0))?;
        let indexed_at: i64 = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key='last_indexed_at'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        Ok(IndexStats {
            available: true,
            sessions,
            requests,
            tools,
            files,
            indexed_at,
            parsed_files: 0,
            full_rebuild: false,
            last_error: self.last_error.clone(),
        })
    }

    fn open(&self) -> Result<Connection, AppError> {
        if let Some(dir) = self.db_path.parent() {
            fs::create_dir_all(dir)
                .map_err(|e| AppError::Unavailable(format!("无法创建索引目录 {}: {e}", dir.display())))?;
        }
        let conn = Connection::open(&self.db_path)
            .map_err(|e| AppError::Unavailable(format!("无法打开 DSH 索引库 {}: {e}", self.db_path.display())))?;
        // WAL：读写连接互不阻塞；synchronous=NORMAL 足够（索引可重建）
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=3000;")
            .map_err(|e| AppError::Unavailable(format!("初始化 DSH 索引库失败: {e}")))?;
        Ok(conn)
    }

    fn init_schema(&mut self, conn: &mut Connection) -> Result<(), AppError> {
        if self.schema_ready {
            return Ok(());
        }
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == SCHEMA_VERSION {
            ensure_tables(conn)?;
            // 工具判错口径升级（无损迁移）：只清 dsh_files 文件指纹让现存日志重解析，
            // 绝不删 dsh_model_usage / dsh_tool_usage / dsh_session 历史总账。
            let tsv: Option<String> = conn
                .query_row("SELECT value FROM meta WHERE key='tool_status_version'", [], |r| r.get(0))
                .optional()?;
            if tsv.as_deref() != Some("1") {
                let tx = conn.transaction()?;
                tx.execute("DELETE FROM dsh_files", [])?;
                tx.execute(
                    "INSERT INTO meta(key, value) VALUES('tool_status_version', '1')
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    [],
                )?;
                tx.commit()?;
            }
            // 补齐 explore / shell-verify 通用预设识别：无损幂等回填历史笼统的 dsh-worker 标记
            let wpv: Option<String> = conn
                .query_row("SELECT value FROM meta WHERE key='worker_presets_v2'", [], |r| r.get(0))
                .optional()?;
            if wpv.as_deref() != Some("1") {
                let tx = conn.transaction()?;
                for preset in ["explore", "shell-verify"] {
                    let target_agent = format!("dsh-worker:{preset}");
                    let like_dot = format!("[worker:{preset}·%");
                    let like_dash = format!("[worker:{preset}-%");
                    let exact = format!("[worker:{preset}]");
                    tx.execute(
                        "UPDATE dsh_session SET agent = ?1
                         WHERE agent = 'dsh-worker'
                           AND (title LIKE ?2 OR title LIKE ?3 OR title = ?4
                                OR id IN (SELECT session_id FROM dsh_worker_runs WHERE preset = ?5))",
                        params![target_agent, like_dot, like_dash, exact, preset],
                    )?;
                    tx.execute(
                        "UPDATE dsh_model_usage SET agent = ?1
                         WHERE agent = 'dsh-worker'
                           AND session_id IN (SELECT id FROM dsh_session WHERE agent = ?1)",
                        params![target_agent],
                    )?;
                }
                tx.execute(
                    "INSERT INTO meta(key, value) VALUES('worker_presets_v2', '1')
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    [],
                )?;
                tx.commit()?;
                self.data_version += 1;
            }
            self.schema_ready = true;
            return Ok(());
        }
        // 索引是缓存：版本不符直接重建，不做迁移（dsh_worker_runs 为跨重启留存台账，保留不清）
        conn.execute_batch(
            "DROP TABLE IF EXISTS dsh_files;
             DROP TABLE IF EXISTS dsh_session;
             DROP TABLE IF EXISTS dsh_model_usage;
             DROP TABLE IF EXISTS dsh_tool_usage;
             DROP TABLE IF EXISTS meta;",
        )?;
        ensure_tables(conn)?;
        // 仅在新 schema 完整建表后创建依赖新增列的部分索引（ensure_tables 兼容旧表，不建此索引）
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_dsh_sess_open_headless ON dsh_session(is_headless) WHERE has_turn_end = 0",
            [],
        )?;
        conn.execute(
            "INSERT INTO meta(key, value) VALUES('tool_status_version', '1')
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )?;
        conn.execute(
            "INSERT INTO meta(key, value) VALUES('worker_presets_v2', '1')
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        self.schema_ready = true;
        Ok(())
    }

    fn scan(&self) -> Result<Vec<SessionFile>, AppError> {
        let mut out = Vec::new();
        for root in &self.roots {
            if !root.exists() {
                continue;
            }
            let is_headless = root
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.to_ascii_lowercase().contains("headless"))
                .unwrap_or(false);
            let projects = match fs::read_dir(root) {
                Ok(p) => p,
                Err(_) => continue,
            };
            for project in projects {
                let project = match project {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                if !project.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let sessions = match fs::read_dir(project.path()) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                for session in sessions {
                    let session = match session {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    if !session.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let mut v4: Option<PathBuf> = None;
                    let mut v0: Option<PathBuf> = None;
                    let entries = match fs::read_dir(session.path()) {
                        Ok(e) => e,
                        Err(_) => continue,
                    };
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if !name.starts_with("session") || !name.ends_with(".jsonl.zstd") {
                            continue;
                        }
                        if name.contains(".v4.") {
                            v4 = Some(entry.path());
                        } else {
                            v0 = Some(entry.path());
                        }
                    }
                    let (path, format) = match (v4, v0) {
                        (Some(p), _) => (p, "v4"),
                        (None, Some(p)) => (p, "v0"),
                        _ => continue,
                    };
                    let meta = match fs::metadata(&path) {
                        Ok(m) => m,
                        Err(_) => continue,
                    };
                    out.push(SessionFile {
                        dir_key: session.path().to_string_lossy().to_string(),
                        path,
                        format,
                        size: meta.len(),
                        mtime: mtime_ms(&meta),
                        is_headless,
                    });
                }
            }
        }
        out.sort_by(|a, b| a.dir_key.cmp(&b.dir_key));
        Ok(out)
    }

    fn load_files(&self, conn: &Connection) -> Result<HashMap<String, StoredFile>, AppError> {
        // 左连接 dsh_session：台账有 session_id 但数据表无行 = 孤儿，需要重索引。
        let mut stmt = conn.prepare(
            "SELECT f.dir,f.path,f.size,f.mtime,
                    CASE WHEN f.session_id IS NOT NULL AND s.id IS NULL THEN 1 ELSE 0 END
             FROM dsh_files f LEFT JOIN dsh_session s ON s.id=f.session_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                StoredFile {
                    path: PathBuf::from(r.get::<_, String>(1)?),
                    size: r.get::<_, i64>(2)? as u64,
                    mtime: r.get::<_, i64>(3)?,
                    orphan: r.get::<_, i64>(4)? != 0,
                },
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    fn index_file(&self, conn: &mut Connection, file: &SessionFile) -> Result<(), AppError> {
        let parsed = parse_session_file(&file.path, file.is_headless)?;
        let tx = conn.transaction()?;
        // 同一会话的 v0/v4 可能先后出现：先按 session id 清掉旧行，再整体写入
        tx.execute("DELETE FROM dsh_model_usage WHERE session_id=?1", params![parsed.id])?;
        tx.execute("DELETE FROM dsh_tool_usage WHERE session_id=?1", params![parsed.id])?;
        tx.execute("DELETE FROM dsh_session WHERE id=?1", params![parsed.id])?;
        tx.execute(
            "INSERT OR REPLACE INTO dsh_session
             (id,raw_id,parent_id,directory,title,task_type,origin,agent,time_created,time_updated,
              is_headless,has_turn_end,turn_end_kind)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                parsed.id,
                parsed.raw_id,
                parsed.parent_id,
                parsed.directory,
                parsed.title,
                parsed.task_type,
                parsed.origin,
                parsed.agent,
                parsed.time_created,
                parsed.time_updated,
                i64::from(parsed.is_headless),
                i64::from(parsed.has_turn_end),
                parsed.turn_end_kind
            ],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO dsh_model_usage
                 (id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,
                  duration_ms,time_to_first_token_ms,input_tokens,output_tokens,
                  cache_read_input_tokens,cache_creation_input_tokens,reasoning_tokens,
                  retry_count,cancelled_by_user,context_exceeded,error_type,error_code,error_message)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,NULL,?17,?18,?19,?20,?21,?22)",
            )?;
            for r in &parsed.rows {
                stmt.execute(params![
                    r.id,
                    r.session_id,
                    r.turn,
                    r.step,
                    r.model_id,
                    r.provider_id,
                    r.agent,
                    r.status,
                    r.started_at,
                    r.completed_at,
                    r.duration_ms,
                    r.ttft_ms,
                    r.input,
                    r.output,
                    r.cache_read,
                    r.cache_write,
                    r.retry_count,
                    r.cancelled_by_user,
                    r.context_exceeded,
                    r.error_type,
                    r.error_code,
                    r.error_message
                ])?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO dsh_tool_usage
                 (id,session_id,tool_call_id,tool_name,status,started_at,completed_at,duration_ms)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            )?;
            for t in &parsed.tools {
                stmt.execute(params![
                    t.id,
                    t.session_id,
                    t.call_id,
                    t.tool_name,
                    t.status,
                    t.started_at,
                    t.completed_at,
                    t.duration_ms
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO dsh_files(dir,path,format,size,mtime,session_id,indexed_at,last_error)
             VALUES(?1,?2,?3,?4,?5,?6,?7,NULL)
             ON CONFLICT(dir) DO UPDATE SET
                path=excluded.path, format=excluded.format, size=excluded.size, mtime=excluded.mtime,
                session_id=excluded.session_id, indexed_at=excluded.indexed_at, last_error=NULL",
            params![
                file.dir_key,
                file.path.to_string_lossy().to_string(),
                file.format,
                file.size as i64,
                file.mtime,
                parsed.id,
                now_ms()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 同步 `metrics.jsonl` 退出回执到 `dsh_worker_runs`，并持久收口已终止会话的 `running` 模型/工具行。
    /// 返回 `(closed_running_rows, worker_runs_changed)`；所有 SQL 均幂等且条件更新，零变更时事务不落盘。
    fn reconcile_worker_runs_and_running(
        &mut self,
        conn: &mut Connection,
        now: i64,
    ) -> Result<(i64, bool), AppError> {
        let tx = conn.transaction()?;
        let mut closed_rows: i64 = 0;
        let mut worker_changed = false;

        // 1. 读取 delegate_dsh.py 的 metrics.jsonl（按 (size, mtime) 指纹跳过未变化文件）
        if let Some(mpath) = &self.worker_metrics_path {
            if let Ok(meta) = fs::metadata(mpath) {
                let stamp = (meta.len(), mtime_ms(&meta));
                let stamp_str = format!("{}:{}", stamp.0, stamp.1);
                let stored: Option<String> = tx
                    .query_row("SELECT value FROM meta WHERE key='worker_metrics_stamp'", [], |r| {
                        r.get(0)
                    })
                    .optional()?;
                if stored.as_deref() != Some(stamp_str.as_str())
                    || self.metrics_stamp_in_mem != Some(stamp)
                {
                    if let Ok(text) = fs::read_to_string(mpath) {
                        let receipts = parse_metrics_receipts(&text);
                        let mut stmt = tx.prepare(
                            "INSERT INTO dsh_worker_runs
                              (session_id,has_receipt,ok,exit_code,failure_kind,error_message,
                               started_at,ended_at,elapsed_ms,preset,mode,project,stdout_bytes,fallback_to_neon)
                             VALUES (?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
                             ON CONFLICT(session_id) DO UPDATE SET
                               has_receipt=excluded.has_receipt, ok=excluded.ok,
                               exit_code=excluded.exit_code, failure_kind=excluded.failure_kind,
                               error_message=excluded.error_message, started_at=excluded.started_at,
                               ended_at=excluded.ended_at, elapsed_ms=excluded.elapsed_ms,
                               preset=excluded.preset, mode=excluded.mode, project=excluded.project,
                               stdout_bytes=excluded.stdout_bytes, fallback_to_neon=excluded.fallback_to_neon
                             WHERE dsh_worker_runs.has_receipt != 1
                                OR dsh_worker_runs.ok IS NOT excluded.ok
                                OR dsh_worker_runs.exit_code IS NOT excluded.exit_code
                                OR dsh_worker_runs.failure_kind IS NOT excluded.failure_kind
                                OR dsh_worker_runs.error_message IS NOT excluded.error_message
                                OR dsh_worker_runs.started_at IS NOT excluded.started_at
                                OR dsh_worker_runs.ended_at IS NOT excluded.ended_at
                                OR dsh_worker_runs.elapsed_ms IS NOT excluded.elapsed_ms",
                        )?;
                        for r in receipts.values() {
                            let n = stmt.execute(params![
                                r.session_id,
                                i64::from(r.ok),
                                r.exit_code,
                                r.failure_kind,
                                r.error_message,
                                r.started_at,
                                r.ended_at,
                                r.elapsed_ms,
                                r.preset,
                                r.mode,
                                r.project,
                                r.stdout_bytes,
                                i64::from(r.fallback_to_neon)
                            ])?;
                            if n > 0 {
                                worker_changed = true;
                            }
                        }
                        drop(stmt);
                        tx.execute(
                            "INSERT INTO meta(key,value) VALUES('worker_metrics_stamp',?1)
                             ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE meta.value <> excluded.value",
                            params![stamp_str],
                        )?;
                    }
                }
                self.metrics_stamp_in_mem = Some(stamp);
            }
        }

        // 2. 有回执的会话：回执 ts 即 delegate_dsh.py 杀树/进程 wait 完成时刻，立即收口残留 running 行
        {
            let mut stmt = tx.prepare(
                "SELECT m.id, m.started_at, w.ok, w.exit_code, w.failure_kind, w.error_message, w.ended_at
                 FROM dsh_model_usage m
                 JOIN dsh_worker_runs w ON w.session_id = m.session_id
                 WHERE m.status = 'running'",
            )?;
            let rows: Vec<(String, i64, i64, Option<i64>, Option<String>, Option<String>, i64)> = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            let mut upd = tx.prepare(
                "UPDATE dsh_model_usage
                 SET status=?1, completed_at=?2, duration_ms=?3, error_type=?4, error_code=?5, error_message=?6
                 WHERE id=?7 AND status='running'",
            )?;
            for (id, started_at, ok, exit_code, kind, msg, ended_at) in rows {
                if ended_at > 0 && started_at > ended_at + 60_000 {
                    // 防御未来会话 ID 被复用：不碰回执退出之后才开始的步骤
                    continue;
                }
                let base_end = if ended_at > 0 { ended_at } else { now };
                let end = base_end.max(started_at);
                let dur = if end > started_at { Some(end - started_at) } else { None };
                if ok != 0 {
                    closed_rows += upd.execute(params![
                        "cancelled",
                        end,
                        dur,
                        Option::<String>::None,
                        Option::<String>::None,
                        "worker 已退出，该步骤未单独完成",
                        id
                    ])? as i64;
                } else {
                    let kind = kind.unwrap_or_else(|| "exit_error".to_string());
                    let code = exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| kind.to_ascii_uppercase());
                    let message = msg.unwrap_or_else(|| match kind.as_str() {
                        "timeout" => "Worker 超时被强杀".to_string(),
                        "crash" => "Worker 进程异常崩溃退出".to_string(),
                        _ => "Worker 非正常结束".to_string(),
                    });
                    closed_rows += upd.execute(params![
                        "error",
                        end,
                        dur,
                        worker_model_error_type(&kind),
                        code,
                        message,
                        id
                    ])? as i64;
                }
            }
            drop(upd);

            let mut tstmt = tx.prepare(
                "SELECT t.id, t.started_at, w.ok, w.ended_at
                 FROM dsh_tool_usage t
                 JOIN dsh_worker_runs w ON w.session_id = t.session_id
                 WHERE t.status = 'running'",
            )?;
            let trows: Vec<(String, i64, i64, i64)> = tstmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(tstmt);
            let mut tupd = tx.prepare(
                "UPDATE dsh_tool_usage
                 SET status=?1, completed_at=?2, duration_ms=?3
                 WHERE id=?4 AND status='running'",
            )?;
            for (id, started_at, ok, ended_at) in trows {
                if ended_at > 0 && started_at > ended_at + 60_000 {
                    continue;
                }
                let base_end = if ended_at > 0 { ended_at } else { now };
                let end = base_end.max(started_at);
                let dur = if end > started_at { Some(end - started_at) } else { None };
                closed_rows += tupd.execute(params![
                    if ok != 0 { "cancelled" } else { "error" },
                    end,
                    dur,
                    id
                ])? as i64;
            }
            drop(tupd);
        }

        // 3. 无回执的 headless 死透会话（delegate_dsh.py 自身被外部强杀、来不及写 metrics）：
        // 无 turn/end 且日志静止超过 10 分钟 → 记为 no_receipt 失败并收口残留 running 行。
        {
            let mut stmt = tx.prepare(
                "SELECT s.id, s.time_created, s.agent, COALESCE(f.mtime, s.time_updated)
                 FROM dsh_session s
                 LEFT JOIN dsh_files f ON f.session_id = s.id
                 LEFT JOIN dsh_worker_runs w ON w.session_id = s.id
                 WHERE s.is_headless = 1 AND s.has_turn_end = 0 AND w.session_id IS NULL",
            )?;
            let cands: Vec<(String, i64, Option<String>, i64)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for (sid, created, agent, last_write) in cands {
                if last_write <= 0 || now.saturating_sub(last_write) <= MAX_INFLIGHT_MS {
                    continue;
                }
                let msg = "Worker 未正常结束且无退出回执（可能被外部强杀或宿主进程崩溃）";
                let preset = agent
                    .as_deref()
                    .and_then(|a| a.strip_prefix("dsh-worker:"))
                    .filter(|s| !s.is_empty());
                let elapsed = if last_write > created { Some(last_write - created) } else { None };
                let ins = tx.execute(
                    "INSERT INTO dsh_worker_runs
                      (session_id,has_receipt,ok,exit_code,failure_kind,error_message,
                       started_at,ended_at,elapsed_ms,preset,mode,project,stdout_bytes,fallback_to_neon)
                     VALUES (?1,0,0,NULL,'no_receipt',?2,?3,?4,?5,?6,NULL,NULL,0,0)
                     ON CONFLICT(session_id) DO NOTHING",
                    params![sid, msg, created, last_write, elapsed, preset],
                )?;
                if ins == 0 {
                    continue;
                }
                worker_changed = true;
                closed_rows += tx.execute(
                    "UPDATE dsh_model_usage
                     SET status='error', completed_at=MAX(started_at, ?1),
                         duration_ms=CASE WHEN ?1 > started_at THEN ?1 - started_at ELSE NULL END,
                         error_type='worker_no_receipt', error_code='NO_RECEIPT', error_message=?2
                     WHERE session_id=?3 AND status='running'",
                    params![last_write, msg, sid],
                )? as i64;
                closed_rows += tx.execute(
                    "UPDATE dsh_tool_usage
                     SET status='error', completed_at=MAX(started_at, ?1),
                         duration_ms=CASE WHEN ?1 > started_at THEN ?1 - started_at ELSE NULL END
                     WHERE session_id=?2 AND status='running'",
                    params![last_write, sid],
                )? as i64;
            }
        }

        // 3.5 已判错的未闭合占位行（parse_session_file 对超期未闭合步写 error_type='ERROR'/'ERROR'）：
        // 按该失败 worker 的真实失败类别回填 error_type/error_code/error_message，供主/子报错类型构成准确归类。
        // 只匹配占位标记（不碰真实 API 报错如 RATE_LIMIT/SERVER），回填后不再命中 WHERE，天然幂等零空写。
        {
            let mut stmt = tx.prepare(
                "SELECT m.id, w.exit_code, w.failure_kind, w.error_message
                 FROM dsh_model_usage m
                 JOIN dsh_worker_runs w ON w.session_id = m.session_id
                 WHERE m.status = 'error' AND w.ok = 0
                   AND ((m.error_type = 'ERROR' AND m.error_code = 'ERROR')
                        OR m.error_type = 'session_terminated')",
            )?;
            let prows: Vec<(String, Option<i64>, Option<String>, Option<String>)> = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            let mut pupd = tx.prepare(
                "UPDATE dsh_model_usage
                 SET error_type=?1, error_code=?2, error_message=?3
                 WHERE id=?4 AND status='error'",
            )?;
            for (id, exit_code, kind, msg) in prows {
                let kind = kind.unwrap_or_else(|| "exit_error".to_string());
                let code = exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| kind.to_ascii_uppercase());
                let message = msg
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| match kind.as_str() {
                        "timeout" => "Worker 超时被强杀".to_string(),
                        "crash" => "Worker 进程异常崩溃退出".to_string(),
                        "no_receipt" => "Worker 未正常结束且无退出回执（可能被外部强杀）".to_string(),
                        "rule_abort" => "Worker 规则或资源预检中止".to_string(),
                        _ => "Worker 非正常结束".to_string(),
                    });
                closed_rows += pupd.execute(params![
                    worker_model_error_type(&kind),
                    code,
                    message,
                    id
                ])? as i64;
            }
            drop(pupd);
        }

        // 4. 通用兜底：其余所有日志静止超时（含文件已被上游清理的孤儿会话）的 running 行收口为终态
        {
            let mut stmt = tx.prepare(
                "SELECT m.id, COALESCE(f.mtime, s.time_updated, m.started_at)
                 FROM dsh_model_usage m
                 LEFT JOIN dsh_files f ON f.session_id = m.session_id
                 LEFT JOIN dsh_session s ON s.id = m.session_id
                 WHERE m.status = 'running'",
            )?;
            let mrows: Vec<(String, i64)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for (id, last_write) in mrows {
                if now.saturating_sub(last_write) <= MAX_INFLIGHT_MS {
                    continue;
                }
                closed_rows += tx.execute(
                    "UPDATE dsh_model_usage
                     SET status='error', completed_at=MAX(started_at, ?1),
                         duration_ms=CASE WHEN ?1 > started_at THEN ?1 - started_at ELSE NULL END,
                         error_type='session_terminated', error_code='STALE_OPEN_STEP',
                         error_message='DSH 日志超过 10 分钟无写入且未收到结束事件，判定会话已终止'
                     WHERE id=?2 AND status='running'",
                    params![last_write, id],
                )? as i64;
            }

            let mut tstmt = tx.prepare(
                "SELECT t.id, COALESCE(f.mtime, s.time_updated, t.started_at)
                 FROM dsh_tool_usage t
                 LEFT JOIN dsh_files f ON f.session_id = t.session_id
                 LEFT JOIN dsh_session s ON s.id = t.session_id
                 WHERE t.status = 'running'",
            )?;
            let trows: Vec<(String, i64)> = tstmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(tstmt);
            for (id, last_write) in trows {
                if now.saturating_sub(last_write) <= MAX_OPEN_TOOL_MS {
                    continue;
                }
                closed_rows += tx.execute(
                    "UPDATE dsh_tool_usage
                     SET status='error', completed_at=MAX(started_at, ?1),
                         duration_ms=CASE WHEN ?1 > started_at THEN ?1 - started_at ELSE NULL END
                     WHERE id=?2 AND status='running'",
                    params![last_write, id],
                )? as i64;
            }
        }

        tx.commit()?;
        Ok((closed_rows, worker_changed))
    }
}

fn normalize_id(raw: &str) -> String {
    raw.strip_prefix("session-").unwrap_or(raw).to_string()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 从 `assistant/message.data.stream` 提取首个 token 的时间戳。
///
/// v4 日志不再逐条写 `assistant/chunk`，而是把整段流式响应收进 assistant/message 的
/// `stream`：`chunk` 条目带 `time`，批量条目（reasoning/text/tool-call-chunks）带
/// `time0 + dt[]`。按 DSH 的 isTokenDelta 口径取第一个增量；批量条目的 `time0`
/// 就是首个增量成员的时间（`dt` 是成员之间的间隔，不能加到首成员上）。整段没有
/// 增量时回退到 block-start，至少给出首字节时间，好过空值。
fn stream_first_token_time(stream: &[Value]) -> Option<i64> {
    let mut fallback = None;
    for item in stream {
        match item.get("type").and_then(Value::as_str) {
            Some("chunk") => {
                let Some(chunk) = item.get("chunk") else { continue };
                let ctype = chunk.get("type").and_then(Value::as_str).unwrap_or("");
                let time = item.get("time").and_then(Value::as_i64);
                if matches!(ctype, "text-delta" | "reasoning-delta" | "tool-call-delta") {
                    if let Some(t) = time {
                        return Some(t);
                    }
                } else if ctype == "block-start" && fallback.is_none() {
                    fallback = time;
                }
            }
            Some("text-chunks") | Some("reasoning-chunks") | Some("tool-call-chunks") => {
                if let Some(t0) = item.get("time0").and_then(Value::as_i64) {
                    return Some(t0);
                }
            }
            _ => {}
        }
    }
    fallback
}

/// 提取 DSH `tool/result` 内层文本：`message.content[0].content` 兼容 `{type:"text", text}` 数组或字符串。
fn dsh_result_inner_text(data: Option<&Value>) -> String {
    let inner = data
        .and_then(|d| d.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("content"));
    match inner {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut parts: Vec<&str> = Vec::new();
            for b in arr {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    parts.push(t);
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// 判断文本尾部（最后 64 字节内、以 `]` 收尾的包装器尾标）是否带非零 `[exit code: N]`。
/// 只认尾部包装器标记，不匹配正文里打印的 JSON `"exit_code":2` 或中段的 `[exit code: ...]`。
fn dsh_tail_exit_nonzero(text: &str) -> bool {
    let tb = text.trim_end().as_bytes();
    if tb.last() != Some(&b']') {
        return false;
    }
    let tail = &tb[tb.len().saturating_sub(64)..];
    let needle = b"[exit code:";
    let Some(pos) = tail.windows(needle.len()).rposition(|w| w == needle) else {
        return false;
    };
    let inner = &tail[pos + needle.len()..tail.len() - 1];
    let trimmed = std::str::from_utf8(inner).unwrap_or("").trim();
    trimmed.parse::<i64>().map(|c| c != 0).unwrap_or(false)
}

/// 解析单个会话日志。流式逐帧解压 + 逐行；尾部未写完的帧只丢弃，不报错。
fn parse_session_file(path: &Path, is_headless: bool) -> Result<ParsedSession, AppError> {
    let file = fs::File::open(path)
        .map_err(|e| AppError::Unavailable(format!("无法打开 DSH 日志 {}: {e}", path.display())))?;
    let decoder = zstd::stream::read::Decoder::new(BufReader::new(file))
        .map_err(|e| AppError::Unavailable(format!("无法解压 DSH 日志 {}: {e}", path.display())))?;
    let reader = BufReader::new(decoder);

    let mut session_id: Option<String> = None;
    let mut parent_raw: Option<String> = None;
    let mut directory = String::new();
    let mut origin: Option<String> = None;
    let mut created = 0i64;
    let mut last_time = 0i64;
    let mut title: Option<String> = None;
    let mut first_user: Option<String> = None;
    let mut descriptor: Option<String> = None;
    let mut steps: BTreeMap<(i64, i64), StepAcc> = BTreeMap::new();
    let mut tools: HashMap<String, ToolAcc> = HashMap::new();
    let mut turn_reason: HashMap<i64, String> = HashMap::new();
    let mut last_model: Option<String> = None;
    let mut last_provider: Option<String> = None;
    let mut bad_lines = 0usize;

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            // 正在写的文件尾部可能是半帧/半行：保留已解析部分
            Err(_) => break,
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                bad_lines += 1;
                continue;
            }
        };
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        let time = v.get("time").and_then(Value::as_i64).unwrap_or(0);
        if time > last_time {
            last_time = time;
        }
        let data = v.get("data");
        match kind {
            "session" => {
                session_id = v.get("id").and_then(Value::as_str).map(normalize_id);
                parent_raw = v.get("parentSession").and_then(Value::as_str).map(normalize_id);
                directory = v.get("cwd").and_then(Value::as_str).unwrap_or("").to_string();
                origin = v.get("origin").and_then(Value::as_str).map(|s| s.to_string());
                created = v.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
            }
            "session/title" => {
                if let Some(t) = data.and_then(|d| d.get("title")).and_then(Value::as_str) {
                    if !t.trim().is_empty() {
                        title = Some(t.to_string());
                    }
                }
            }
            "user/message" => {
                if first_user.is_none() {
                    if let Some(text) = data
                        .and_then(|d| d.get("content"))
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.iter().find_map(|c| c.get("text").and_then(Value::as_str)))
                    {
                        first_user = Some(text.to_string());
                    }
                }
            }
            "subagent/descriptor" => {
                if let Some(label) = data.and_then(|d| d.get("label")).and_then(Value::as_str) {
                    descriptor = Some(label.to_string());
                }
            }
            "request/context" => {
                if let Some(m) = data.and_then(|d| d.get("model")).and_then(Value::as_str) {
                    if !m.trim().is_empty() {
                        last_model = Some(m.to_string());
                    }
                }
                if let Some(p) = data.and_then(|d| d.get("provider")).and_then(Value::as_str) {
                    if !p.trim().is_empty() {
                        last_provider = Some(p.to_string());
                    }
                }
            }
            "request/header" => {
                let cfg = data
                    .and_then(|d| d.get("header"))
                    .and_then(|h| h.get("config"));
                if let Some(m) = cfg.and_then(|c| c.get("model")).and_then(Value::as_str) {
                    if !m.trim().is_empty() {
                        last_model = Some(m.to_string());
                    }
                }
                if let Some(p) = cfg.and_then(|c| c.get("provider")).and_then(Value::as_str) {
                    if !p.trim().is_empty() {
                        last_provider = Some(p.to_string());
                    }
                }
            }
            "step/start" => {
                let turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64).unwrap_or(0);
                let step = data.and_then(|d| d.get("step")).and_then(Value::as_i64).unwrap_or(0);
                steps.entry((turn, step)).or_insert(StepAcc {
                    start: time,
                    end: None,
                    step_end: None,
                    message_time: None,
                    first_chunk: None,
                    has_message: false,
                    usage: None,
                    model: None,
                    provider: None,
                    retries: 0,
                    failure: None,
                    attempt_failure: None,
                });
            }
            "step/end" => {
                let turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64).unwrap_or(0);
                let step = data.and_then(|d| d.get("step")).and_then(Value::as_i64).unwrap_or(0);
                if let Some(s) = steps.get_mut(&(turn, step)) {
                    s.step_end = Some(time);
                    if s.end.is_none() {
                        s.end = Some(time);
                    }
                }
            }
            "turn/end" => {
                let turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64).unwrap_or(0);
                let reason = data
                    .and_then(|d| d.get("reason"))
                    .and_then(|r| r.get("kind"))
                    .and_then(Value::as_str)
                    .unwrap_or("error")
                    .to_string();
                turn_reason.insert(turn, reason);
                for ((t, _), s) in steps.iter_mut() {
                    if *t == turn && s.end.is_none() {
                        s.end = Some(time);
                    }
                    if *t == turn && s.step_end.is_none() {
                        s.step_end = Some(time);
                    }
                }
            }
            "assistant/message" => {
                let turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64).unwrap_or(0);
                let step = data.and_then(|d| d.get("step")).and_then(Value::as_i64).unwrap_or(0);
                let s = steps.entry((turn, step)).or_insert(StepAcc {
                    start: time,
                    end: None,
                    step_end: None,
                    message_time: None,
                    first_chunk: None,
                    has_message: false,
                    usage: None,
                    model: None,
                    provider: None,
                    retries: 0,
                    failure: None,
                    attempt_failure: None,
                });
                s.message_time = Some(time);
                s.end = Some(time);
                s.has_message = true;
                if let Some(u) = data.and_then(|d| d.get("usage")) {
                    s.usage = Some(Usage {
                        input: u.get("inputTokens").and_then(Value::as_i64).unwrap_or(0),
                        output: u.get("outputTokens").and_then(Value::as_i64).unwrap_or(0),
                        cache_read: u.get("cacheReadTokens").and_then(Value::as_i64).unwrap_or(0),
                        cache_write: u.get("cacheWriteTokens").and_then(Value::as_i64).unwrap_or(0),
                    });
                }
                if let Some(src) = data.and_then(|d| d.get("message")).and_then(|m| m.get("source")) {
                    if let Some(m) = src.get("model").and_then(Value::as_str) {
                        s.model = Some(m.to_string());
                        last_model = Some(m.to_string());
                    }
                    if let Some(p) = src.get("provider").and_then(Value::as_str) {
                        s.provider = Some(p.to_string());
                        last_provider = Some(p.to_string());
                    }
                }
                // v4：流式时间戳在 assistant/message.data.stream；v0 的独立 chunk 事件
                // 仍走下面的 assistant/chunk / *-chunks 分支，这里取两者最早值。
                if let Some(stream) = data.and_then(|d| d.get("stream")).and_then(Value::as_array) {
                    if let Some(t) = stream_first_token_time(stream) {
                        s.first_chunk = Some(s.first_chunk.map_or(t, |cur| cur.min(t)));
                    }
                }
            }
            "assistant/chunk" => {
                let turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64).unwrap_or(0);
                let step = data.and_then(|d| d.get("step")).and_then(Value::as_i64).unwrap_or(0);
                let chunk = data.and_then(|d| d.get("chunk"));
                let ctype = chunk.and_then(|c| c.get("type")).and_then(Value::as_str).unwrap_or("");
                if let Some(s) = steps.get_mut(&(turn, step)) {
                    if matches!(ctype, "text-delta" | "reasoning-delta" | "tool-call-delta" | "block-start") {
                        s.first_chunk = Some(s.first_chunk.map_or(time, |t| t.min(time)));
                    }
                    if ctype == "finish" {
                        if let Some(f) = chunk
                            .and_then(|c| c.get("reason"))
                            .and_then(|r| r.get("failure"))
                        {
                            s.attempt_failure = Some(Failure {
                                code: f.get("code").and_then(Value::as_str).unwrap_or("ERROR").to_string(),
                                message: f.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                            });
                        }
                    }
                }
            }
            "text-chunks" | "reasoning-chunks" | "tool-call-chunks" => {
                let turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64).unwrap_or(0);
                let step = data.and_then(|d| d.get("step")).and_then(Value::as_i64).unwrap_or(0);
                let t0 = v.get("time0").and_then(Value::as_i64);
                if let (Some(t0), Some(s)) = (t0, steps.get_mut(&(turn, step))) {
                    s.first_chunk = Some(s.first_chunk.map_or(t0, |t| t.min(t0)));
                }
            }
            "tool/call" => {
                let call_id = data.and_then(|d| d.get("callId")).and_then(Value::as_str).unwrap_or("");
                if call_id.is_empty() {
                    continue;
                }
                let name = data
                    .and_then(|d| d.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                tools.entry(call_id.to_string()).or_insert(ToolAcc {
                    call_id: call_id.to_string(),
                    name,
                    turn: data.and_then(|d| d.get("turn")).and_then(Value::as_i64).unwrap_or(0),
                    step: data.and_then(|d| d.get("step")).and_then(Value::as_i64).unwrap_or(0),
                    start: time,
                    end: None,
                    is_error: false,
                    result_seen: false,
                });
            }
            "tool/result" => {
                let call_id = data
                    .and_then(|d| d.get("message"))
                    .and_then(|m| m.get("source"))
                    .and_then(|s| s.get("callId"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        data.and_then(|d| d.get("message"))
                            .and_then(|m| m.get("content"))
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.first())
                            .and_then(|c| c.get("toolCallId"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("");
                if let Some(t) = tools.get_mut(call_id) {
                    t.result_seen = true;
                    // 会话隔天恢复时，DSH 会给旧的 pending 调用补一条 result，
                    // 这条 result 的 time 是恢复时间而非实际完成时间；超过 1 小时的
                    // 「耗时」只会污染工具统计，按未知处理。
                    if time.saturating_sub(t.start) <= 3_600_000 {
                        t.end = Some(time);
                    }
                    t.is_error = data
                        .and_then(|d| d.get("message"))
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(|c| c.get("isError"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        || dsh_tail_exit_nonzero(&dsh_result_inner_text(data));
                }
            }
            "llm/retry" => {
                let turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64).unwrap_or(0);
                let step = data.and_then(|d| d.get("step")).and_then(Value::as_i64).unwrap_or(0);
                if let Some(s) = steps.get_mut(&(turn, step)) {
                    s.retries += 1;
                    if let Some(f) = data.and_then(|d| d.get("failure")) {
                        s.failure = Some(Failure {
                            code: f.get("code").and_then(Value::as_str).unwrap_or("ERROR").to_string(),
                            message: f.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                        });
                    }
                }
            }
            "assistant/attempt" => {
                let turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64).unwrap_or(0);
                let step = data.and_then(|d| d.get("step")).and_then(Value::as_i64).unwrap_or(0);
                let failure = data
                    .and_then(|d| d.get("stream"))
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            let chunk = item.get("chunk")?;
                            if chunk.get("type").and_then(Value::as_str) != Some("finish") {
                                return None;
                            }
                            let reason = chunk.get("reason")?;
                            if reason.get("kind").and_then(Value::as_str) != Some("error") {
                                return None;
                            }
                            reason.get("failure")
                        })
                    });
                if let (Some(f), Some(s)) = (failure, steps.get_mut(&(turn, step))) {
                    s.attempt_failure = Some(Failure {
                        code: f.get("code").and_then(Value::as_str).unwrap_or("ERROR").to_string(),
                        message: f.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                    });
                }
            }
            _ => {}
        }
    }

    let raw_id = session_id.ok_or_else(|| {
        AppError::Task(format!("DSH 日志缺少 session 记录: {}", path.display()))
    })?;
    let id = normalize_id(&raw_id);
    if created == 0 {
        created = last_time;
    }
    if last_time == 0 {
        last_time = created;
    }
    let task_type = if origin.as_deref() == Some("subagent") {
        "subagent_child".to_string()
    } else {
        "interactive".to_string()
    };
    let (worker_agent, fallback_worker_title) =
        extract_headless_worker_meta(first_user.as_deref(), is_headless);
    let agent = if origin.as_deref() == Some("subagent") {
        "dsh-subagent".to_string()
    } else if let Some(wa) = worker_agent {
        wa
    } else {
        "dsh".to_string()
    };
    let title = title
        .filter(|t| !is_placeholder_worker_title(t))
        .or(fallback_worker_title)
        .or_else(|| first_user.map(|t| one_line(&t, 80)))
        .or(descriptor)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "-".to_string());

    let parse_now = now_ms();
    let latest_step_key = steps.keys().next_back().copied();
    let mut rows = Vec::with_capacity(steps.len());
    for ((turn, step), s) in steps.iter() {
        let failure = s.failure.as_ref().or(s.attempt_failure.as_ref());
        let is_open_fresh = latest_step_key == Some((*turn, *step))
            && !s.has_message
            && !turn_reason.contains_key(turn)
            && s.step_end.is_none()
            && failure.is_none()
            && s.start > 0
            && parse_now >= s.start
            && parse_now - s.start <= MAX_INFLIGHT_MS;
        let status = if s.has_message {
            "completed"
        } else if is_open_fresh {
            "running"
        } else {
            match turn_reason.get(turn).map(String::as_str) {
                Some("aborted") | Some("interrupted") => "cancelled",
                _ => "error",
            }
        };
        let reason = turn_reason.get(turn).map(String::as_str).unwrap_or("");
        let completed_at = if status == "running" {
            None
        } else {
            // 未闭合错误步以日志最后事件时间收口，保证耗时非空且不超过进程存活窗口
            s.message_time.or(s.end).or(Some(last_time.max(s.start)))
        };
        let duration = completed_at.and_then(|c| if c > s.start { Some(c - s.start) } else { None });
        let ttft = s
            .first_chunk
            .and_then(|c| if c > s.start { Some(c - s.start) } else { None });
        let (input, output, cache_read, cache_write) = match &s.usage {
            Some(u) => (u.input + u.cache_read, u.output, u.cache_read, u.cache_write),
            None => (0, 0, 0, 0),
        };
        let (error_type, error_code, error_message) = if status == "completed" || status == "running" {
            (None, None, None)
        } else if let Some(f) = failure {
            (Some(f.code.clone()), Some(f.code.clone()), Some(f.message.clone()))
        } else if reason.is_empty() {
            (
                Some("ERROR".to_string()),
                Some("ERROR".to_string()),
                Some("会话未正常结束：日志停在该步骤，未收到模型完成事件".to_string()),
            )
        } else {
            (Some(reason.to_string()), Some(reason.to_string()), None)
        };
        let context_exceeded = failure
            .map(|f| {
                let text = format!("{} {}", f.code, f.message).to_ascii_lowercase();
                text.contains("context") || text.contains("too long") || text.contains("max_tokens")
            })
            .unwrap_or(false);
        rows.push(ModelRow {
            id: format!("{id}:{turn}:{step}"),
            session_id: id.clone(),
            turn: *turn,
            step: *step,
            model_id: s
                .model
                .clone()
                .or_else(|| last_model.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            provider_id: s
                .provider
                .clone()
                .or_else(|| last_provider.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            agent: agent.clone(),
            status: status.to_string(),
            started_at: s.start,
            completed_at,
            duration_ms: duration,
            ttft_ms: ttft,
            input,
            output,
            cache_read,
            cache_write,
            retry_count: s.retries,
            cancelled_by_user: i64::from(reason == "aborted"),
            context_exceeded: i64::from(context_exceeded),
            error_type,
            error_code,
            error_message,
        });
    }

    let any_cancelled = turn_reason
        .values()
        .any(|r| r == "aborted" || r == "interrupted");
    let mut tool_rows = Vec::with_capacity(tools.len());
    for t in tools.values() {
        // step/end 一定在工具结果之后；result 晚于它，说明是会话恢复时补发的旧结果，
        // 时间差不是真实耗时。
        let step_done = steps.get(&(t.turn, t.step)).and_then(|s| s.step_end);
        let end = match (t.end, step_done) {
            (Some(e), Some(done)) if e > done => None,
            (e, _) => e,
        };
        let is_running_tool = !t.is_error
            && !t.result_seen
            && end.is_none()
            && step_done.is_none()
            && !turn_reason.contains_key(&t.turn)
            && t.start > 0
            && parse_now >= t.start
            && parse_now - t.start <= MAX_OPEN_TOOL_MS;
        let status = if t.is_error {
            "error"
        } else if t.result_seen || end.is_some() {
            "completed"
        } else if is_running_tool {
            "running"
        } else if any_cancelled {
            "cancelled"
        } else {
            // 非新鲜在途、无 result、无 step/end 且非整轮取消：轮次中止留下的未返回工具归取消而非报错
            "cancelled"
        };
        let duration = end.and_then(|e| if e >= t.start { Some(e - t.start) } else { None });
        tool_rows.push(ToolRow {
            id: format!("{id}:{}", t.call_id),
            session_id: id.clone(),
            call_id: t.call_id.clone(),
            tool_name: t.name.clone(),
            status: status.to_string(),
            started_at: t.start,
            completed_at: end,
            duration_ms: duration,
        });
    }

    let _ = bad_lines;
    Ok(ParsedSession {
        id,
        raw_id,
        parent_id: parent_raw,
        directory,
        title,
        task_type,
        origin,
        agent,
        time_created: created,
        time_updated: last_time,
        is_headless,
        has_turn_end: !turn_reason.is_empty(),
        turn_end_kind: turn_reason
            .iter()
            .max_by_key(|(t, _)| **t)
            .map(|(_, k)| k.clone()),
        rows,
        tools: tool_rows,
    })
}

fn worker_model_error_type(kind: &str) -> &'static str {
    match kind {
        "timeout" => "worker_timeout",
        "crash" => "worker_crash",
        "rule_abort" => "worker_rule_abort",
        "no_receipt" => "worker_no_receipt",
        _ => "worker_exit_error",
    }
}

/// 判定 `delegate_dsh.py` 回执失败类别（仅在 ok=false 时调用）。
fn classify_receipt_failure(exit_code: Option<i64>, error: &str) -> &'static str {
    if exit_code == Some(124) || error.contains("Timed out after") {
        return "timeout";
    }
    if let Some(c) = exit_code {
        if c == 0 {
            // exit 0 但 delegate_dsh.py 判定失败：显存预检中止、空回执、stderr 402/429/503 等
            return "rule_abort";
        }
        let u = c as u32;
        if c < 0 || u >= 0xC000_0000 {
            // Windows 异常/快失败码（如 0xC0000409 = 3221226505）或 POSIX 信号
            return "crash";
        }
    }
    "exit_error"
}

fn parse_local_ts_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            if let Some(dt) = Local.from_local_datetime(&ndt).earliest() {
                return Some(dt.timestamp_millis());
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
struct MetricReceipt {
    session_id: String,
    ok: bool,
    exit_code: Option<i64>,
    failure_kind: Option<String>,
    error_message: Option<String>,
    started_at: i64,
    ended_at: i64,
    elapsed_ms: Option<i64>,
    preset: Option<String>,
    mode: Option<String>,
    project: Option<String>,
    stdout_bytes: i64,
    fallback_to_neon: bool,
}

/// 解析 `metrics.jsonl`（容忍尾部半行与坏行，同一 dsh_session_id 后者覆盖前者）。
fn parse_metrics_receipts(text: &str) -> HashMap<String, MetricReceipt> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(raw_sid) = v.get("dsh_session_id").and_then(Value::as_str) else {
            continue;
        };
        if raw_sid.trim().is_empty() {
            continue;
        }
        let sid = normalize_id(raw_sid);
        let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let exit_code = v.get("exit_code").and_then(Value::as_i64);
        let err = v
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let failure_kind = if ok {
            None
        } else {
            Some(classify_receipt_failure(exit_code, err.as_deref().unwrap_or("")).to_string())
        };
        let ended_at = v
            .get("ts")
            .and_then(Value::as_str)
            .and_then(parse_local_ts_ms)
            .unwrap_or(0);
        let elapsed_ms = v
            .get("elapsed_s")
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| (f * 1000.0).round() as i64);
        let started_at = match (ended_at > 0, elapsed_ms) {
            (true, Some(ms)) => (ended_at - ms).max(0),
            _ => 0,
        };
        let get_str = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        out.insert(
            sid.clone(),
            MetricReceipt {
                session_id: sid,
                ok,
                exit_code,
                failure_kind,
                error_message: err,
                started_at,
                ended_at,
                elapsed_ms,
                preset: get_str("preset"),
                mode: get_str("mode"),
                project: get_str("project"),
                stdout_bytes: v.get("stdout_bytes").and_then(Value::as_i64).unwrap_or(0),
                fallback_to_neon: v
                    .get("fallback_to_neon")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
        );
    }
    out
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        flat.chars().take(max).collect::<String>() + "…"
    }
}

/// 判断是否为 `delegate_dsh.py` 旧版占位标题，或被 DSH fallback 长度截断的半截 `[worker:...` 标题。
fn is_placeholder_worker_title(title: &str) -> bool {
    let t = title.trim();
    t == "请严格读取并执行任务书文件"
        || t.starts_with("请严格读取并执行任务书文件 ")
        || (t.starts_with("[worker:") && !t.ends_with(']'))
}

/// 已知固定 preset（长前缀优先，避免短名误匹配）。
const KNOWN_WORKER_PRESETS: &[&str] = &[
    "canvas-compile",
    "canvas-deliver",
    "canvas-assets",
    "media-previs",
    "shell-verify",
    "card-expand",
    "audit-bill",
    "voice-act",
    "precheck",
    "research",
    "explore",
    "skills",
    "diag",
];

fn match_known_preset(s: &str) -> Option<&'static str> {
    for &p in KNOWN_WORKER_PRESETS {
        if s == p
            || s.starts_with(&format!("{p}-"))
            || s.starts_with(&format!("{p}·"))
            || s.starts_with(&format!("{p}]"))
        {
            return Some(p);
        }
    }
    None
}

/// 从首条用户消息提取 headless worker 的语义 `agent`（`dsh-worker:<preset>` / `dsh-worker`）
/// 与可读兜底标题（`[worker:<preset_or_id>·<项目名>]`），兼顾新版前缀标签与历史任务书路径。
fn extract_headless_worker_meta(
    first_user: Option<&str>,
    is_headless: bool,
) -> (Option<String>, Option<String>) {
    let text = first_user.unwrap_or("").trim();

    // 1. 新格式：首句以 `[worker:<head>·<project>]` 或 `[worker:<head>]` 开头
    if let Some(rest) = text.strip_prefix("[worker:") {
        if let Some(end) = rest.find(']') {
            let inner = &rest[..end];
            let full_tag = format!("[worker:{inner}]");
            let head = inner.split('·').next().unwrap_or(inner).trim();
            let agent = match match_known_preset(head) {
                Some(p) => format!("dsh-worker:{p}"),
                None => "dsh-worker".to_string(),
            };
            return (Some(agent), Some(full_tag));
        }
    }

    // 2. 历史格式：从首条消息里的反引号任务书路径提取 preset / task_id 与项目名
    // 例：`...\01_视频项目\20261218-黑管儿天师后半重制\.state\dsh_logs\dsh-20261218-050612-voice-act-00d7b.task.md`
    let mut preset_found: Option<&'static str> = None;
    let mut fallback_title: Option<String> = None;
    if let Some(bt1) = text.find('`') {
        let after = &text[bt1 + 1..];
        if let Some(bt2) = after.find('`') {
            let task_path = &after[..bt2];
            let normalized = task_path.replace('/', "\\");
            let fname = normalized.rsplit('\\').next().unwrap_or("");
            if let Some(stem) = fname.strip_suffix(".task.md") {
                if let Some(after_dsh) = stem.strip_prefix("dsh-") {
                    // 跳过 YYYYMMDD-HHMMSS-（共 16 字节）
                    let bytes = after_dsh.as_bytes();
                    let tail = if bytes.len() > 16
                        && bytes[8] == b'-'
                        && bytes[15] == b'-'
                        && bytes[..8].iter().all(u8::is_ascii_digit)
                        && bytes[9..15].iter().all(u8::is_ascii_digit)
                    {
                        &after_dsh[16..]
                    } else {
                        after_dsh
                    };
                    preset_found = match_known_preset(tail);
                    let head = if let Some(p) = preset_found {
                        p.to_string()
                    } else {
                        // 去掉尾部 5 位随机 hex（如 -ea544）
                        if tail.len() > 6 && tail.as_bytes()[tail.len() - 6] == b'-'
                            && tail[tail.len() - 5..]
                                .bytes()
                                .all(|b| b.is_ascii_hexdigit())
                        {
                            tail[..tail.len() - 6].to_string()
                        } else {
                            tail.to_string()
                        }
                    };
                    let proj = normalized
                        .split("\\01_视频项目\\")
                        .nth(1)
                        .and_then(|s| s.split('\\').next())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if !head.is_empty() {
                        fallback_title = Some(match proj {
                            Some(p) => format!("[worker:{head}·{p}]"),
                            None => format!("[worker:{head}]"),
                        });
                    }
                }
            }
        }
    }

    if is_headless || preset_found.is_some() || fallback_title.is_some() {
        let agent = match preset_found {
            Some(p) => format!("dsh-worker:{p}"),
            None => "dsh-worker".to_string(),
        };
        return (Some(agent), fallback_title);
    }

    (None, None)
}

/// SayIt 智能助手会话（Others 源复用 DSH 解析器的出口类型）。
pub(crate) struct SayitSessionOut {
    pub id: String,
    pub directory: String,
    pub title: String,
    pub time_created: i64,
    pub time_updated: i64,
    pub rows: Vec<SayitUsageRow>,
    pub tools: Vec<SayitToolRow>,
}

pub(crate) struct SayitUsageRow {
    pub turn: i64,
    pub step: i64,
    pub model_id: String,
    pub provider_id: String,
    pub status: String,
    pub started_at: i64,
    pub completed_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub ttft_ms: Option<i64>,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub retry_count: i64,
    pub cancelled_by_user: i64,
    pub context_exceeded: i64,
    pub error_type: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

pub(crate) struct SayitToolRow {
    pub call_id: String,
    pub tool_name: String,
    pub status: String,
    pub started_at: i64,
    pub completed_at: Option<i64>,
    pub duration_ms: Option<i64>,
}

/// 解析一个 SayIt 智能助手会话文件（~/.dsh/sessions-sayit 下的 DSH v0/v4 日志）。
pub(crate) fn parse_sayit_session(path: &Path) -> Result<SayitSessionOut, AppError> {
    let p = parse_session_file(path, false)?;
    Ok(SayitSessionOut {
        id: p.id,
        directory: p.directory,
        title: p.title,
        time_created: p.time_created,
        time_updated: p.time_updated,
        rows: p
            .rows
            .into_iter()
            .map(|r| SayitUsageRow {
                turn: r.turn,
                step: r.step,
                model_id: r.model_id,
                provider_id: r.provider_id,
                status: r.status,
                started_at: r.started_at,
                completed_at: r.completed_at,
                duration_ms: r.duration_ms,
                ttft_ms: r.ttft_ms,
                input: r.input,
                output: r.output,
                cache_read: r.cache_read,
                cache_write: r.cache_write,
                retry_count: r.retry_count,
                cancelled_by_user: r.cancelled_by_user,
                context_exceeded: r.context_exceeded,
                error_type: r.error_type,
                error_code: r.error_code,
                error_message: r.error_message,
            })
            .collect(),
        tools: p
            .tools
            .into_iter()
            .map(|t| SayitToolRow {
                call_id: t.call_id,
                tool_name: t.tool_name,
                status: t.status,
                started_at: t.started_at,
                completed_at: t.completed_at,
                duration_ms: t.duration_ms,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OptionalExtension;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsh-index-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn normalizes_session_prefix() {
        assert_eq!(normalize_id("session-abc"), "abc");
        assert_eq!(normalize_id("abc"), "abc");
    }

    #[test]
    fn parses_multiframe_fixture() {
        let dir = temp_dir("fixture");
        let sess = dir.join("sessions").join("proj").join("sess");
        fs::create_dir_all(&sess).unwrap();

        let frame1 = [
            r#"{"type":"session","version":4,"id":"session-abc","createdAt":1000,"cwd":"C:\\proj"}"#,
            r#"{"type":"session/title","time":1001,"data":{"title":"Fixture"}}"#,
            r#"{"type":"step/start","time":1100,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"assistant/chunk","time":1150,"data":{"turn":1,"step":1,"chunk":{"type":"text-delta","text":"hi"}}}"#,
            r#"{"type":"tool/call","time":1200,"data":{"turn":1,"step":1,"callId":"c1","name":"read"}}"#,
            r#"{"type":"tool/call","time":1250,"data":{"turn":1,"step":1,"callId":"c2","name":"pwsh"}}"#,
        ]
        .join("\n")
            + "\n";
        let frame2 = [
            r#"{"type":"tool/result","time":1300,"data":{"turn":1,"step":1,"message":{"source":{"kind":"tool","callId":"c1"},"content":[{"type":"tool-result","toolCallId":"c1","isError":false}]}}}"#,
            // 隔天恢复：result 的 time 是恢复时间，不能当真实耗时
            r#"{"type":"tool/result","time":7201250,"data":{"turn":1,"step":1,"message":{"source":{"kind":"tool","callId":"c2"},"content":[{"type":"tool-result","toolCallId":"c2","isError":false}]}}}"#,
            r#"{"type":"assistant/message","time":1500,"data":{"turn":1,"step":1,"message":{"source":{"provider":"p","model":"m"}},"usage":{"inputTokens":100,"outputTokens":20,"cacheReadTokens":50,"cacheWriteTokens":5}}}"#,
            r#"{"type":"step/start","time":1600,"data":{"turn":1,"step":2}}"#,
            r#"{"type":"llm/retry","time":1650,"data":{"turn":1,"step":2,"failure":{"code":"RATE_LIMIT","message":"429"}}}"#,
            r#"{"type":"turn/end","time":1700,"data":{"turn":1,"reason":{"kind":"error"}}}"#,
        ]
        .join("\n")
            + "\n";

        let mut bytes = Vec::new();
        bytes.extend(zstd::stream::encode_all(frame1.as_bytes(), 3).unwrap());
        bytes.extend(zstd::stream::encode_all(frame2.as_bytes(), 3).unwrap());
        fs::write(sess.join("session.jsonl.zstd"), bytes).unwrap();

        let mut indexer = DshIndexer::new(dir.join("sessions"), dir.join("index.sqlite"));
        let stats = indexer.ensure_fresh(true).unwrap();
        assert!(stats.available);
        assert_eq!(stats.sessions, 1);
        assert_eq!(stats.requests, 2);
        assert_eq!(stats.tools, 2);

        let conn = Connection::open(dir.join("index.sqlite")).unwrap();
        let (status, input, output, cr, cw, ttft, dur): (String, i64, i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT status,input_tokens,output_tokens,cache_read_input_tokens,
                        cache_creation_input_tokens,time_to_first_token_ms,duration_ms
                 FROM dsh_model_usage WHERE turn=1 AND step=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .unwrap();
        assert_eq!(status, "completed");
        assert_eq!((input, output, cr, cw), (150, 20, 50, 5));
        assert_eq!(ttft, 50);
        assert_eq!(dur, 400);

        let (status, code, retries): (String, String, i64) = conn
            .query_row(
                "SELECT status,error_code,retry_count FROM dsh_model_usage WHERE turn=1 AND step=2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "error");
        assert_eq!(code, "RATE_LIMIT");
        assert_eq!(retries, 1);

        let (title, task_type): (String, String) = conn
            .query_row("SELECT title,task_type FROM dsh_session", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(title, "Fixture");
        assert_eq!(task_type, "interactive");

        let (tool_status, tool_dur): (String, i64) = conn
            .query_row(
                "SELECT status,duration_ms FROM dsh_tool_usage WHERE tool_call_id='c1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(tool_status, "completed");
        assert_eq!(tool_dur, 100);

        // 2 小时后的 result：耗时按未知处理，不污染平均/最大耗时
        let (stale_status, stale_dur): (String, Option<i64>) = conn
            .query_row(
                "SELECT status,duration_ms FROM dsh_tool_usage WHERE tool_call_id='c2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stale_status, "completed");
        assert_eq!(stale_dur, None);

        let _ = fs::remove_dir_all(&dir);
    }

    /// v4 把流式时间戳收在 assistant/message.data.stream：首 token = time0（dt 是成员间隔，
    /// 不能加到首成员上），没有增量时回退 block-start。回归点是 v4 会话此前 TTFT/解码速度全空。
    #[test]
    fn parses_v4_stream_timing() {
        let dir = temp_dir("v4-stream");
        let sess = dir.join("sessions").join("proj").join("sess");
        fs::create_dir_all(&sess).unwrap();

        let lines = [
            r#"{"type":"session","version":4,"id":"session-v4","createdAt":1000,"cwd":"C:\\proj"}"#,
            r#"{"type":"step/start","time":1000,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"assistant/message","time":1500,"data":{"turn":1,"step":1,"message":{"source":{"provider":"p","model":"m"}},"usage":{"inputTokens":100,"outputTokens":20},"stream":[{"type":"chunk","time":1100,"chunk":{"type":"block-start","index":0,"blockType":"reasoning"}},{"type":"reasoning-chunks","time0":1100,"dt":[500,0],"texts":["a","b"]},{"type":"chunk","time":1500,"chunk":{"type":"finish","reason":{"kind":"stop"}}}]}}"#,
            r#"{"type":"step/end","time":1500,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"step/start","time":1600,"data":{"turn":1,"step":2}}"#,
            r#"{"type":"assistant/message","time":1800,"data":{"turn":1,"step":2,"message":{"source":{"provider":"p","model":"m"}},"usage":{"inputTokens":10,"outputTokens":5},"stream":[{"type":"chunk","time":1650,"chunk":{"type":"block-start","index":0,"blockType":"text"}},{"type":"chunk","time":1800,"chunk":{"type":"block-end","index":0}}]}}"#,
            r#"{"type":"step/end","time":1800,"data":{"turn":1,"step":2}}"#,
        ]
        .join("\n")
            + "\n";
        fs::write(
            sess.join("session.v4.jsonl.zstd"),
            zstd::stream::encode_all(lines.as_bytes(), 3).unwrap(),
        )
        .unwrap();

        let mut indexer = DshIndexer::new(dir.join("sessions"), dir.join("index.sqlite"));
        indexer.ensure_fresh(true).unwrap();
        let conn = Connection::open(dir.join("index.sqlite")).unwrap();
        let rows: Vec<(i64, i64, Option<i64>, Option<i64>)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT turn, step, time_to_first_token_ms, duration_ms
                     FROM dsh_model_usage ORDER BY step",
                )
                .unwrap();
            let it = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap();
            it.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        assert_eq!(
            rows,
            vec![(1, 1, Some(100), Some(500)), (1, 2, Some(50), Some(200))]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 真实数据对账：token 汇总必须与 DSH 自己的 session_projcache 一致。
    /// 依赖本机 ~/.dsh，CI 上没数据会直接跳过，所以标记 ignored；本机手动跑：
    /// `cargo test -- --ignored reconcile_real_dsh`
    #[test]
    #[ignore]
    fn reconcile_real_dsh() {
        let root = default_sessions_root();
        if !root.exists() {
            eprintln!("skip: {} 不存在", root.display());
            return;
        }
        let dir = temp_dir("real");
        let mut indexer = DshIndexer::new(root.clone(), dir.join("index.sqlite"));
        let stats = indexer.ensure_fresh(true).unwrap();
        assert!(stats.requests > 1000, "requests={}", stats.requests);

        let conn = Connection::open(dir.join("index.sqlite")).unwrap();
        let rows = {
            let mut stmt = conn
                .prepare(
                    "SELECT session_id, SUM(input_tokens), SUM(output_tokens),
                            SUM(cache_read_input_tokens), SUM(cache_creation_input_tokens)
                     FROM dsh_model_usage GROUP BY session_id",
                )
                .unwrap();
            let it = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .unwrap();
            it.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };

        let max_tool_ms: Option<i64> = conn
            .query_row("SELECT MAX(duration_ms) FROM dsh_tool_usage", [], |r| r.get(0))
            .unwrap();
        assert!(
            max_tool_ms.unwrap_or(0) <= 3_600_000,
            "工具耗时仍有超过 1 小时的异常值: {max_tool_ms:?}"
        );

        let home = dirs::home_dir().unwrap();
        let cache_dir = home.join(".dsh/storages/session_projcache/sessions");
        let mut checked = 0usize;
        let mut skipped_live = 0usize;
        for (sid, input, output, cr, cw) in rows {
            // 索引里的 id 去掉了 session- 前缀；projcache 文件名可能带前缀，两种都试
            let raw_id: Option<String> = conn
                .query_row("SELECT raw_id FROM dsh_session WHERE id=?1", [&sid], |r| r.get(0))
                .optional()
                .unwrap();
            let mut text = None;
            let mut cache_path = None;
            // 日志里的 session id 可能是裸 UUID，也可能带 session- 前缀；
            // projcache 文件名则统一是 session-<uuid>。四种组合都试。
            let mut cands = vec![sid.clone(), format!("session-{sid}")];
            if let Some(raw) = raw_id {
                cands.push(raw.clone());
                cands.push(format!("session-{raw}"));
            }
            for cand in cands {
                let p = cache_dir.join(format!("{cand}.json"));
                if let Ok(t) = fs::read_to_string(&p) {
                    text = Some(t);
                    cache_path = Some(p);
                    break;
                }
            }
            let Some(text) = text else { continue };
            // 活跃会话的 projcache 与日志不是同一时刻落盘：tokenUsage 可能落后一步。
            // 跳过两分钟内还在写的会话，避免把「实时追加」误判成解析差异。
            let recently_written = cache_path
                .as_ref()
                .and_then(|p| fs::metadata(p).ok())
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs() < 120)
                .unwrap_or(false);
            if recently_written {
                skipped_live += 1;
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
            let totals = v
                .pointer("/record/rows/tokenUsage/val/totals")
                .cloned()
                .unwrap_or(Value::Null);
            let uncached = totals.get("uncachedInputTokens").and_then(Value::as_i64).unwrap_or(0);
            let out = totals.get("outputTokens").and_then(Value::as_i64).unwrap_or(0);
            let read = totals.get("cacheReadTokens").and_then(Value::as_i64).unwrap_or(0);
            let write = totals.get("cacheWriteTokens").and_then(Value::as_i64).unwrap_or(0);
            assert_eq!(input, uncached + read, "session {sid} input");
            assert_eq!(output, out, "session {sid} output");
            assert_eq!(cr, read, "session {sid} cacheRead");
            assert_eq!(cw, write, "session {sid} cacheWrite");
            checked += 1;
        }
        assert!(checked > 50, "checked={checked}");
        eprintln!(
            "reconciled {checked} sessions (skipped {skipped_live} live), requests={} files={} sessions={} tools={} err={:?}",
            stats.requests, stats.files, stats.sessions, stats.tools, stats.last_error
        );
        eprintln!("db at {}", dir.join("index.sqlite").display());
    }

    /// 台账登记了 session，但数据表里没有行（早先被按 session_id 全局删除误伤）。
    /// 下一轮刷新必须自愈重索引，不能因为 (size,mtime) 未变而永久跳过。
    #[test]
    fn orphan_ledger_rows_are_reindexed() {
        let dir = temp_dir("orphan");
        let sess = dir.join("sessions").join("proj").join("sess");
        fs::create_dir_all(&sess).unwrap();
        let frame = [
            r#"{"type":"session","version":4,"id":"session-orphan","createdAt":1000,"cwd":"C:\\proj"}"#,
            r#"{"type":"step/start","time":1100,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"assistant/message","time":1500,"data":{"turn":1,"step":1,"message":{"source":{"provider":"p","model":"m"}},"usage":{"inputTokens":100,"outputTokens":20,"cacheReadTokens":50}}}"#,
        ]
        .join("\n")
            + "\n";
        let path = sess.join("session.jsonl.zstd");
        fs::write(&path, zstd::stream::encode_all(frame.as_bytes(), 3).unwrap()).unwrap();

        let index_path = dir.join("index.sqlite");
        let mut indexer = DshIndexer::new(dir.join("sessions"), index_path.clone());
        let stats = indexer.ensure_fresh(true).unwrap();
        assert_eq!(stats.sessions, 1);
        assert_eq!(stats.requests, 1);

        // 模拟事故：删掉数据行，但保留 dsh_files 台账（size/mtime 不变）
        let conn = Connection::open(&index_path).unwrap();
        conn.execute_batch(
            "DELETE FROM dsh_model_usage; DELETE FROM dsh_tool_usage; DELETE FROM dsh_session;",
        )
        .unwrap();
        let orphan: i64 = conn
            .query_row("SELECT COUNT(*) FROM dsh_files WHERE session_id IS NOT NULL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(orphan, 1);
        drop(conn);

        // 增量刷新（非 full）：孤儿必须被重新解析，即使 (size,mtime) 完全没变
        let stats = indexer.force_refresh().unwrap();
        assert_eq!(stats.sessions, 1, "孤儿应恢复 session 行");
        assert_eq!(stats.requests, 1, "孤儿应恢复用量行");

        let _ = fs::remove_dir_all(&dir);
    }

    /// 真实库冒烟测试：在索引库副本上跑一次增量刷新，验证孤儿自愈。
    /// 不碰生产索引库与 ~/.dsh 原始数据。
    #[test]
    #[ignore]
    fn real_orphan_selfheal_smoke() {
        let src = crate::sources::dsh_index_path(
            &dirs::config_dir().unwrap().join("io.github.laomushan.agents-dashboard"),
        );
        let dir = temp_dir("real-orphan");
        let copy = dir.join("index.sqlite");
        fs::copy(&src, &copy).unwrap();

        let before = {
            let c = Connection::open(&copy).unwrap();
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM dsh_files f LEFT JOIN dsh_session s ON s.id=f.session_id
                     WHERE s.id IS NULL",
                    [], |r| r.get(0),
                )
                .unwrap();
            let u: i64 = c.query_row("SELECT COUNT(*) FROM dsh_model_usage", [], |r| r.get(0)).unwrap();
            (n, u)
        };
        eprintln!("基线: 孤儿={} usage={}", before.0, before.1);

        let root = crate::dsh::default_sessions_root();
        let mut indexer = DshIndexer::new(root, copy.clone());
        let stats = indexer.force_refresh().unwrap();
        eprintln!("刷新后: sessions={} requests={} parsed={} err={:?}",
            stats.sessions, stats.requests, stats.parsed_files, stats.last_error);

        let after = {
            let c = Connection::open(&copy).unwrap();
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM dsh_files f LEFT JOIN dsh_session s ON s.id=f.session_id
                     WHERE s.id IS NULL",
                    [], |r| r.get(0),
                )
                .unwrap();
            let u: i64 = c.query_row("SELECT COUNT(*) FROM dsh_model_usage", [], |r| r.get(0)).unwrap();
            (n, u)
        };
        eprintln!("刷新后: 孤儿={} usage={}", after.0, after.1);
        assert!(after.0 < before.0, "孤儿应减少: {} -> {}", before.0, after.0);
        assert!(after.1 > before.1, "用量行应增加: {} -> {}", before.1, after.1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_fresh_step_is_marked_running_not_error() {
        let dir = temp_dir("in-flight");
        let sess = dir.join("sessions").join("proj").join("sess");
        fs::create_dir_all(&sess).unwrap();
        let recent = now_ms() - 15_000;
        let frame = [
            format!(r#"{{"type":"session","version":4,"id":"session-live","createdAt":{recent},"cwd":"C:\\proj"}}"#),
            format!(r#"{{"type":"step/start","time":{recent},"data":{{"turn":1,"step":1}}}}"#),
        ]
        .join("\n")
            + "\n";
        let path = sess.join("session.jsonl.zstd");
        fs::write(&path, zstd::stream::encode_all(frame.as_bytes(), 3).unwrap()).unwrap();

        let index_path = dir.join("index.sqlite");
        let mut indexer = DshIndexer::new(dir.join("sessions"), index_path.clone());
        let stats = indexer.ensure_fresh(true).unwrap();
        assert_eq!(stats.requests, 1);

        let conn = Connection::open(&index_path).unwrap();
        let (status, err_type): (String, Option<String>) = conn
            .query_row(
                "SELECT status, error_type FROM dsh_model_usage WHERE session_id='live'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(err_type, None);

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scans_multi_roots_and_extracts_headless_worker_title_and_preset() {
        let dir = temp_dir("headless-multi");
        let desktop_sess = dir.join("sessions").join("proj").join("session-desk1");
        let hl_old = dir.join("sessions-headless").join("proj").join("session-hl1");
        let hl_new = dir.join("sessions-headless").join("proj").join("session-hl2");
        fs::create_dir_all(&desktop_sess).unwrap();
        fs::create_dir_all(&hl_old).unwrap();
        fs::create_dir_all(&hl_new).unwrap();

        let desk_lines = [
            r#"{"type":"session","version":0,"id":"session-desk1","createdAt":1000,"cwd":"C:\\proj"}"#,
            r#"{"type":"session/title","time":1001,"data":{"title":"Desktop Chat"}}"#,
            r#"{"type":"step/start","time":1100,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"assistant/message","time":1200,"data":{"turn":1,"step":1,"message":{"source":{"provider":"workbuddy","model":"deepseek-v4.1-flash"}},"usage":{"inputTokens":10,"outputTokens":5}}}"#,
        ]
        .join("\n")
            + "\n";
        let old_lines = [
            r#"{"type":"session","version":0,"id":"session-hl1","createdAt":2000,"cwd":"C:\\proj"}"#,
            r#"{"type":"session/title","time":2001,"data":{"title":"请严格读取并执行任务书文件"}}"#,
            r#"{"type":"user/message","time":2001,"data":{"content":[{"type":"text","text":"请严格读取并执行任务书文件 `C:\\ws\\01_视频项目\\20261218-黑管儿天师\\.state\\dsh_logs\\dsh-20261218-050612-voice-act-00d7b.task.md` 中的全部任务"}]}}"#,
            r#"{"type":"step/start","time":2100,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"assistant/message","time":2200,"data":{"turn":1,"step":1,"message":{"source":{"provider":"workbuddy","model":"deepseek-v4.1-flash"}},"usage":{"inputTokens":20,"outputTokens":10}}}"#,
        ]
        .join("\n")
            + "\n";
        let new_lines = [
            r#"{"type":"session","version":0,"id":"session-hl2","createdAt":3000,"cwd":"C:\\proj"}"#,
            r#"{"type":"session/title","time":3001,"data":{"title":"[worker:canvas-assets·异人之"}}"#,
            r#"{"type":"user/message","time":3001,"data":{"content":[{"type":"text","text":"[worker:canvas-assets·异人之下] 请严格读取并执行任务书文件 `C:\\x.task.md`"}]}}"#,
            r#"{"type":"step/start","time":3100,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"assistant/message","time":3200,"data":{"turn":1,"step":1,"message":{"source":{"provider":"workbuddy","model":"deepseek-v4.1-flash"}},"usage":{"inputTokens":30,"outputTokens":15}}}"#,
        ]
        .join("\n")
            + "\n";

        fs::write(desktop_sess.join("session.jsonl.zstd"), zstd::stream::encode_all(desk_lines.as_bytes(), 3).unwrap()).unwrap();
        fs::write(hl_old.join("session.jsonl.zstd"), zstd::stream::encode_all(old_lines.as_bytes(), 3).unwrap()).unwrap();
        fs::write(hl_new.join("session.jsonl.zstd"), zstd::stream::encode_all(new_lines.as_bytes(), 3).unwrap()).unwrap();

        let index_path = dir.join("index.sqlite");
        let mut indexer = DshIndexer::new_multi(
            vec![dir.join("sessions"), dir.join("sessions-headless")],
            index_path.clone(),
        );
        let stats = indexer.ensure_fresh(true).unwrap();
        assert_eq!(stats.sessions, 3);
        assert_eq!(stats.requests, 3);

        let conn = Connection::open(&index_path).unwrap();
        let rows: Vec<(String, String, String)> = conn
            .prepare("SELECT id, title, agent FROM dsh_session ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("desk1".into(), "Desktop Chat".into(), "dsh".into()),
                ("hl1".into(), "[worker:voice-act·20261218-黑管儿天师]".into(), "dsh-worker:voice-act".into()),
                ("hl2".into(), "[worker:canvas-assets·异人之下]".into(), "dsh-worker:canvas-assets".into()),
            ]
        );

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retains_history_when_session_dir_deleted() {
        let dir = temp_dir("retain-deleted");
        let sess = dir.join("sessions").join("proj").join("sess-1");
        fs::create_dir_all(&sess).unwrap();
        let frame = [
            r#"{"type":"session","version":4,"id":"session-keep","createdAt":1000,"cwd":"C:\\proj"}"#,
            r#"{"type":"step/start","time":1100,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"assistant/message","time":1500,"data":{"turn":1,"step":1,"message":{"source":{"provider":"p","model":"m"}},"usage":{"inputTokens":200,"outputTokens":40,"cacheReadTokens":80}}}"#,
        ]
        .join("\n")
            + "\n";
        fs::write(
            sess.join("session.jsonl.zstd"),
            zstd::stream::encode_all(frame.as_bytes(), 3).unwrap(),
        )
        .unwrap();

        let index_path = dir.join("index.sqlite");
        let mut indexer = DshIndexer::new(dir.join("sessions"), index_path.clone());
        let st0 = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st0.files, 1);
        assert_eq!(st0.sessions, 1);
        assert_eq!(st0.requests, 1);

        // 模拟 dsh-purge / 上游清理删除会话目录
        fs::remove_dir_all(&sess).unwrap();
        let st1 = indexer.force_refresh().unwrap();
        assert_eq!(st1.files, 0, "已删除目录应从 dsh_files 清理");
        assert_eq!(st1.sessions, 1, "历史会话必须保留");
        assert_eq!(st1.requests, 1, "历史用量必须保留");

        let _ = fs::remove_dir_all(&dir);
    }


    fn write_session_zstd_at(path: &Path, lines: &str, mtime_val: Option<i64>) {
        fs::write(path, zstd::stream::encode_all(lines.as_bytes(), 3).unwrap()).unwrap();
        if let Some(mt) = mtime_val {
            let f = fs::OpenOptions::new().write(true).open(path).unwrap();
            let st = UNIX_EPOCH + Duration::from_millis(mt.max(0) as u64);
            f.set_times(std::fs::FileTimes::new().set_modified(st)).unwrap();
        }
    }

    fn local_iso_now_offset(offset_ms: i64) -> String {
        chrono::Local
            .timestamp_millis_opt(now_ms() + offset_ms)
            .single()
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string()
    }

    #[test]
    fn worker_receipt_closes_running_and_records_all_failure_kinds_without_empty_writes() {
        let dir = temp_dir("worker-receipt");
        let hl = dir.join("sessions-headless").join("proj");
        let w1 = hl.join("session-w1");
        let w2 = hl.join("session-w2");
        let w3 = hl.join("session-w3");
        for d in [&w1, &w2, &w3] {
            fs::create_dir_all(d).unwrap();
        }

        let w1_txt = [
            format!(r#"{{"type":"session","version":4,"id":"session-w1","createdAt":{},"cwd":"C:\\proj"}}"#, now_ms() - 40_000),
            r#"{"type":"request/context","time":1,"data":{"provider":"workbuddy","model":"deepseek-v4.1-flash"}}"#.to_string(),
            format!(r#"{{"type":"step/start","time":{},"data":{{"turn":1,"step":1}}}}"#, now_ms() - 35_000),
            format!(r#"{{"type":"assistant/message","time":{},"data":{{"turn":1,"step":1,"message":{{"source":{{"provider":"workbuddy","model":"deepseek-v4.1-flash"}}}},"usage":{{"inputTokens":100,"outputTokens":20}}}}}}"#, now_ms() - 34_000),
            format!(r#"{{"type":"step/start","time":{},"data":{{"turn":1,"step":2}}}}"#, now_ms() - 15_000),
        ]
        .join("\n")
            + "\n";
        write_session_zstd_at(&w1.join("session.jsonl.zstd"), &w1_txt, None);

        let w2_txt = [
            format!(r#"{{"type":"session","version":4,"id":"session-w2","createdAt":{},"cwd":"C:\\proj"}}"#, now_ms() - 40_000),
            format!(r#"{{"type":"step/start","time":{},"data":{{"turn":1,"step":1}}}}"#, now_ms() - 25_000),
            format!(r#"{{"type":"assistant/message","time":{},"data":{{"turn":1,"step":1,"message":{{"source":{{"provider":"workbuddy","model":"deepseek-v4.1-flash"}}}},"usage":{{"inputTokens":50,"outputTokens":10}}}}}}"#, now_ms() - 24_000),
            format!(r#"{{"type":"tool/call","time":{},"data":{{"turn":1,"step":1,"callId":"c1","name":"pwsh"}}}}"#, now_ms() - 23_000),
        ]
        .join("\n")
            + "\n";
        write_session_zstd_at(&w2.join("session.jsonl.zstd"), &w2_txt, None);

        let w3_txt = [
            format!(r#"{{"type":"session","version":4,"id":"session-w3","createdAt":{},"cwd":"C:\\proj"}}"#, now_ms() - 40_000),
            format!(r#"{{"type":"step/start","time":{},"data":{{"turn":1,"step":1}}}}"#, now_ms() - 25_000),
            format!(r#"{{"type":"assistant/message","time":{},"data":{{"turn":1,"step":1,"message":{{"source":{{"provider":"workbuddy","model":"deepseek-v4.1-flash"}}}},"usage":{{"inputTokens":50,"outputTokens":10}}}}}}"#, now_ms() - 24_000),
            format!(r#"{{"type":"step/end","time":{},"data":{{"turn":1,"step":1}}}}"#, now_ms() - 23_900),
            format!(r#"{{"type":"turn/end","time":{},"data":{{"turn":1,"reason":{{"kind":"completed"}}}}}}"#, now_ms() - 23_800),
        ]
        .join("\n")
            + "\n";
        write_session_zstd_at(&w3.join("session.jsonl.zstd"), &w3_txt, None);

        let ts_w1 = local_iso_now_offset(-5_000);
        let ts_w2 = local_iso_now_offset(-4_000);
        let ts_w3 = local_iso_now_offset(-3_000);
        let metrics_path = dir.join("metrics.jsonl");
        fs::write(
            &metrics_path,
            format!(
                "{}\n{}\n{}\n{{\"dsh_session_id\":\"partial\"",
                format!(
                    r#"{{"ts":"{ts_w1}","preset":"custom","mode":"ro","project":"game-creator-ai","ok":false,"exit_code":124,"elapsed_s":25.0,"stdout_bytes":0,"dsh_session_id":"w1","error":"Timed out after 360s; process tree terminated cleanly"}}"#
                ),
                format!(
                    r#"{{"ts":"{ts_w2}","preset":"custom","mode":"ro","project":"game-creator-ai","ok":false,"exit_code":124,"elapsed_s":26.0,"stdout_bytes":0,"dsh_session_id":"w2","error":"Timed out after 360s; process tree terminated cleanly"}}"#
                ),
                format!(
                    r#"{{"ts":"{ts_w3}","preset":"vision","mode":"ro","project":"game-creator-ai","ok":false,"exit_code":0,"elapsed_s":1.2,"stdout_bytes":80,"dsh_session_id":"w3","error":"VRAM precheck failed (vram-low)"}}"#
                ),
            ),
        )
        .unwrap();

        let index_path = dir.join("index.sqlite");
        let mut indexer = DshIndexer::new_multi(vec![dir.join("sessions-headless")], index_path.clone())
            .with_worker_metrics_path(Some(metrics_path));
        indexer.ensure_fresh(true).unwrap();

        let conn = Connection::open(&index_path).unwrap();
        // w1：死在模型步 -> 1 completed + 1 error（带超时回执原因与有效耗时）
        let (st, et, code, msg, dur): (String, Option<String>, Option<String>, Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT status, error_type, error_code, error_message, duration_ms FROM dsh_model_usage WHERE session_id='w1' AND step=2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(st, "error");
        assert_eq!(et.as_deref(), Some("worker_timeout"));
        assert_eq!(code.as_deref(), Some("124"));
        assert!(msg.as_deref().unwrap_or("").contains("Timed out after 360s"));
        assert!(dur.unwrap_or(0) > 0, "收口行应有非空有效耗时，而非 NULL");
        let running_w1: i64 = conn
            .query_row("SELECT COUNT(*) FROM dsh_model_usage WHERE session_id='w1' AND status='running'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(running_w1, 0);

        // w2：死在 pwsh 工具 -> 模型步仍 completed 不误伤，工具行收口 error
        let m_err_w2: i64 = conn
            .query_row("SELECT COUNT(*) FROM dsh_model_usage WHERE session_id='w2' AND status='error'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(m_err_w2, 0, "模型请求本身已完成，不应被伪造为模型报错");
        let (tst, tdur): (String, Option<i64>) = conn
            .query_row("SELECT status, duration_ms FROM dsh_tool_usage WHERE session_id='w2'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(tst, "error");
        assert!(tdur.is_some());

        // w3：turn/end completed + exit 0 ok:false（显存预检规则中止）-> 记入 worker 失败，模型行不动
        let w3_err_m: i64 = conn
            .query_row("SELECT COUNT(*) FROM dsh_model_usage WHERE session_id='w3' AND status='error'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(w3_err_m, 0);
        let (ok_w3, fk_w3): (i64, Option<String>) = conn
            .query_row("SELECT ok, failure_kind FROM dsh_worker_runs WHERE session_id='w3'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(ok_w3, 0);
        assert_eq!(fk_w3.as_deref(), Some("rule_abort"));

        drop(conn);
        // 第二次增量：文件与 metrics 均未变，不应有任何空写或 data_version 递增
        let dv1 = indexer.data_version();
        let st2 = indexer.force_refresh().unwrap();
        assert_eq!(st2.parsed_files, 0);
        assert_eq!(indexer.data_version(), dv1, "回执与 running 收口必须幂等零空写");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unchanged_dead_sessions_close_after_quiescence_without_killing_live_ones() {
        let dir = temp_dir("stale-running");
        let hl = dir.join("sessions-headless").join("proj");
        let desk = dir.join("sessions").join("proj");
        for sub in ["session-dead", "session-live"] {
            fs::create_dir_all(hl.join(sub)).unwrap();
        }
        fs::create_dir_all(desk.join("session-desk")).unwrap();

        let mk = |sid: &str, start: i64| -> String {
            format!(
                "{}\n{}\n",
                format!(r#"{{"type":"session","version":4,"id":"session-{sid}","createdAt":{start},"cwd":"C:\\proj"}}"#),
                format!(r#"{{"type":"step/start","time":{start},"data":{{"turn":1,"step":1}}}}"#)
            )
        };
        let t_start = now_ms() - 5_000;
        write_session_zstd_at(&hl.join("session-dead/session.jsonl.zstd"), &mk("dead", t_start), None);
        write_session_zstd_at(&hl.join("session-live/session.jsonl.zstd"), &mk("live", t_start), None);
        write_session_zstd_at(&desk.join("session-desk/session.jsonl.zstd"), &mk("desk", t_start), None);

        let index_path = dir.join("index.sqlite");
        let mut indexer = DshIndexer::new_multi(
            vec![dir.join("sessions"), dir.join("sessions-headless")],
            index_path.clone(),
        );
        indexer.ensure_fresh(true).unwrap();
        {
            let c = Connection::open(&index_path).unwrap();
            let r: i64 = c.query_row("SELECT COUNT(*) FROM dsh_model_usage WHERE status='running'", [], |r| r.get(0)).unwrap();
            assert_eq!(r, 3, "新鲜未闭合步骤初始应索引为 running");
        }

        // 模拟 dead 与 desk 两个进程已死 12 分钟但内容不变：磁盘 mtime 与 dsh_files.mtime 同步改到 12 分钟前
        // 这样 unchanged 判定命中跳过解析（parsed_files=0），专测收口 sweep。
        let old_mt = now_ms() - 720_000;
        for p in [
            hl.join("session-dead/session.jsonl.zstd"),
            desk.join("session-desk/session.jsonl.zstd"),
        ] {
            let f = fs::OpenOptions::new().write(true).open(&p).unwrap();
            let st = UNIX_EPOCH + Duration::from_millis(old_mt as u64);
            f.set_times(std::fs::FileTimes::new().set_modified(st)).unwrap();
        }
        {
            let c = Connection::open(&index_path).unwrap();
            c.execute("UPDATE dsh_files SET mtime=?1 WHERE session_id IN ('dead','desk')", params![old_mt])
                .unwrap();
        }

        let st = indexer.force_refresh().unwrap();
        assert_eq!(st.parsed_files, 0, "size/mtime 未变应走 unchanged 跳过解析路径");
        let c = Connection::open(&index_path).unwrap();
        let dead_st: String = c.query_row("SELECT status FROM dsh_model_usage WHERE session_id='dead'", [], |r| r.get(0)).unwrap();
        let desk_st: String = c.query_row("SELECT status FROM dsh_model_usage WHERE session_id='desk'", [], |r| r.get(0)).unwrap();
        let live_st: String = c.query_row("SELECT status FROM dsh_model_usage WHERE session_id='live'", [], |r| r.get(0)).unwrap();
        assert_eq!(dead_st, "error", "死透的 headless 会话不应再残留 running");
        assert_eq!(desk_st, "error", "死透的桌面会话也不应永久 running");
        assert_eq!(live_st, "running", "仍在持续写入的活跃会话绝不能被误收口");

        let (has_rcpt, fk): (i64, Option<String>) = c
            .query_row("SELECT has_receipt, failure_kind FROM dsh_worker_runs WHERE session_id='dead'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(has_rcpt, 0);
        assert_eq!(fk.as_deref(), Some("no_receipt"));
        let desk_in_wr: i64 = c
            .query_row("SELECT COUNT(*) FROM dsh_worker_runs WHERE session_id='desk'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(desk_in_wr, 0, "非 headless 桌面会话不计入 worker 委派失败台账");
        drop(c);

        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn placeholder_error_rows_backfilled_with_worker_failure_kind() {
        let dir = temp_dir("placeholder-backfill");
        let hl = dir.join("sessions-headless").join("proj");
        fs::create_dir_all(hl.join("session-old")).unwrap();
        fs::create_dir_all(hl.join("session-norcpt")).unwrap();

        let base = now_ms() - 3_600_000; // 1 小时前启动，解析时已超 10min 窗口 → 解析器直接写占位 error_type='ERROR'
        let mk = |sid: &str, start: i64| -> String {
            format!(
                "{}\n{}\n",
                format!(r#"{{"type":"session","version":4,"id":"session-{sid}","createdAt":{start},"cwd":"C:\\proj"}}"#),
                format!(r#"{{"type":"step/start","time":{start},"data":{{"turn":1,"step":1}}}}"#)
            )
        };
        write_session_zstd_at(&hl.join("session-old/session.jsonl.zstd"), &mk("old", base), None);
        write_session_zstd_at(&hl.join("session-norcpt/session.jsonl.zstd"), &mk("norcpt", base), None);

        // metrics.jsonl 回执：old 超时被杀
        let metrics = dir.join("metrics.jsonl");
        let line = format!(
            "{{\"dsh_session_id\":\"old\",\"ok\":false,\"exit_code\":124,\"ts\":\"{}\",\"elapsed_s\":360,\"error\":\"Timed out after 360s; process tree terminated cleanly\"}}\n",
            local_iso_now_offset(-3_240_000)
        );
        fs::write(&metrics, line).unwrap();

        let index_path = dir.join("index.sqlite");
        let mut indexer = DshIndexer::new_multi(
            vec![dir.join("sessions"), dir.join("sessions-headless")],
            index_path.clone(),
        )
        .with_worker_metrics_path(Some(metrics));
        indexer.ensure_fresh(true).unwrap();

        // 构造时已把 norcpt 的 mtime 也停在 1 小时前？没有的话补设 mtime 到 12 分钟前触发 no_receipt
        let old_mt = now_ms() - 720_000;
        let p = hl.join("session-norcpt/session.jsonl.zstd");
        let f = fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(old_mt as u64))).unwrap();
        {
            let c = Connection::open(&index_path).unwrap();
            c.execute("UPDATE dsh_files SET mtime=?1 WHERE session_id='norcpt'", params![old_mt]).unwrap();
        }
        indexer.force_refresh().unwrap();

        let c = Connection::open(&index_path).unwrap();
        let (st1, et1): (String, Option<String>) = c
            .query_row("SELECT status, error_type FROM dsh_model_usage WHERE session_id='old'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(st1, "error");
        assert_eq!(et1.as_deref(), Some("worker_timeout"), "占位 ERROR 应按回执回填为 worker_timeout");

        let (st2, et2): (String, Option<String>) = c
            .query_row("SELECT status, error_type FROM dsh_model_usage WHERE session_id='norcpt'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(st2, "error");
        assert_eq!(et2.as_deref(), Some("worker_no_receipt"), "无回执死透会话占位行应回填 worker_no_receipt");

        drop(c);
        let _ = fs::remove_dir_all(&dir);
    }

}

#[cfg(test)]
mod tool_status_tests {
    use super::*;

    #[test]
    fn tail_exit_marker_only_matches_wrapper_footer() {
        assert!(dsh_tail_exit_nonzero("TypeError: None\n[exit code: 1]"));
        assert!(dsh_tail_exit_nonzero("err\n[exit code: -1073741510]\n  "));
        assert!(!dsh_tail_exit_nonzero("ok\n[exit code: 0]"));
        assert!(!dsh_tail_exit_nonzero("{\"exit_code\":2} finished"));
        assert!(!dsh_tail_exit_nonzero("[exit code: 2]\nsome trailing output line"));
        assert!(!dsh_tail_exit_nonzero("[exit code: abc]"));
        assert!(!dsh_tail_exit_nonzero(""));
    }

    #[test]
    fn parse_session_classifies_pwsh_exit_iserror_and_unclosed_cancelled() {
        let dir = std::env::temp_dir().join(format!(
            "dsh-tool-status-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::create_dir_all(&dir);
        let sess_file = dir.join("session.jsonl.zstd");
        let lines = [
            r#"{"type":"session","version":4,"id":"session-ts1","createdAt":1000,"cwd":"C:\\proj"}"#.to_string(),
            r#"{"type":"step/start","time":1100,"data":{"turn":1,"step":1}}"#.to_string(),
            r#"{"type":"tool/call","time":1200,"data":{"turn":1,"step":1,"callId":"c1","name":"pwsh"}}"#.to_string(),
            r#"{"type":"tool/call","time":1201,"data":{"turn":1,"step":1,"callId":"c2","name":"pwsh"}}"#.to_string(),
            r#"{"type":"tool/call","time":1202,"data":{"turn":1,"step":1,"callId":"c3","name":"pwsh"}}"#.to_string(),
            r#"{"type":"tool/call","time":1203,"data":{"turn":1,"step":1,"callId":"c4","name":"read_image"}}"#.to_string(),
            r#"{"type":"tool/call","time":1204,"data":{"turn":1,"step":1,"callId":"c5","name":"bash"}}"#.to_string(),
            r#"{"type":"tool/result","time":1300,"data":{"turn":1,"step":1,"message":{"source":{"callId":"c1"},"content":[{"type":"tool-result","toolCallId":"c1","isError":false,"content":[{"type":"text","text":"Traceback\nTypeError: boom\n[exit code: 1]"}]}]}}}"#.to_string(),
            r#"{"type":"tool/result","time":1310,"data":{"turn":1,"step":1,"message":{"source":{"callId":"c2"},"content":[{"type":"tool-result","toolCallId":"c2","isError":false,"content":[{"type":"text","text":"done\n[exit code: 0]"}]}]}}}"#.to_string(),
            r#"{"type":"tool/result","time":1320,"data":{"turn":1,"step":1,"message":{"source":{"callId":"c3"},"content":[{"type":"tool-result","toolCallId":"c3","isError":false,"content":[{"type":"text","text":"{\"exit_code\":2} is business json"}]}]}}}"#.to_string(),
            r#"{"type":"tool/result","time":1330,"data":{"turn":1,"step":1,"message":{"source":{"callId":"c4"},"content":[{"type":"tool-result","toolCallId":"c4","isError":true}]}}}"#.to_string(),
        ];
        let payload = lines.join("\n") + "\n";
        let bytes = zstd::stream::encode_all(payload.as_bytes(), 3).unwrap();
        fs::write(&sess_file, bytes).unwrap();

        let parsed = parse_session_file(&sess_file, false).unwrap();
        let mut statuses: Vec<(&str, &str, Option<i64>)> = parsed
            .tools
            .iter()
            .map(|t| {
                let cid = t.call_id.as_str();
                (cid, t.status.as_str(), t.duration_ms)
            })
            .collect();
        statuses.sort_by_key(|x| x.0.to_string());
        assert_eq!(
            statuses,
            vec![
                ("c1", "error", Some(100)),
                ("c2", "completed", Some(109)),
                ("c3", "completed", Some(118)),
                ("c4", "error", Some(127)),
                ("c5", "cancelled", None),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_status_migration_only_clears_fingerprints_and_keeps_ledger() {
        let dir = std::env::temp_dir().join(format!(
            "dsh-tool-mig-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("index.sqlite");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION).unwrap();
            ensure_tables(&conn).unwrap();
            conn.execute(
                "INSERT INTO dsh_tool_usage(id,session_id,tool_call_id,tool_name,status,started_at)
                 VALUES('old-tool','gone-sess','c-old','pwsh','error',1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO dsh_files(dir,path,format,size,mtime,indexed_at) VALUES('d1','/a','v4',10,10,1)",
                [],
            )
            .unwrap();

            let mut idx = DshIndexer::new(dir.join("sessions"), db_path.clone());
            idx.init_schema(&mut conn).unwrap();
            let files_left: i64 = conn.query_row("SELECT COUNT(*) FROM dsh_files", [], |r| r.get(0)).unwrap();
            let ledger_left: i64 = conn.query_row("SELECT COUNT(*) FROM dsh_tool_usage", [], |r| r.get(0)).unwrap();
            assert_eq!(files_left, 0, "迁移只清文件指纹表");
            assert_eq!(ledger_left, 1, "已消失会话的历史工具总账必须保留");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recognizes_explore_and_shell_verify_presets_and_backfills_legacy_rows() {
        assert_eq!(
            extract_headless_worker_meta(
                Some("[worker:explore·dsh-worker] 执行只读代码扫描"),
                true
            ),
            (
                Some("dsh-worker:explore".to_string()),
                Some("[worker:explore·dsh-worker]".to_string()),
            )
        );
        assert_eq!(
            extract_headless_worker_meta(
                Some("[worker:shell-verify·agents-dashboard] 跑单测"),
                true
            ),
            (
                Some("dsh-worker:shell-verify".to_string()),
                Some("[worker:shell-verify·agents-dashboard]".to_string()),
            )
        );

        let dir = std::env::temp_dir().join(format!(
            "dsh-worker-presets-v2-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("index.sqlite");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION).unwrap();
            ensure_tables(&conn).unwrap();
            conn.execute(
                "INSERT INTO meta(key, value) VALUES('tool_status_version', '1')",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "INSERT INTO dsh_session(id,raw_id,parent_id,directory,title,task_type,origin,agent,time_created,time_updated)
                    VALUES('s-exp','s-exp',NULL,'C:\\\\proj','[worker:explore·dsh-worker]','interactive',NULL,'dsh-worker',100,200),
                          ('s-ver','s-ver',NULL,'C:\\\\proj','[worker:custom-tag·proj]','interactive',NULL,'dsh-worker',100,200);
                 INSERT INTO dsh_model_usage(id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,duration_ms,input_tokens,output_tokens)
                    VALUES('u-exp','s-exp',1,1,'deepseek-v4.1-flash','workbuddy','dsh-worker','completed',110,120,10,10,5),
                          ('u-ver','s-ver',1,1,'deepseek-v4.1-flash','workbuddy','dsh-worker','completed',110,120,10,10,5);
                 INSERT INTO dsh_worker_runs(session_id,has_receipt,ok,preset)
                    VALUES('s-ver',1,1,'shell-verify');",
            )
            .unwrap();

            let mut idx = DshIndexer::new(dir.join("sessions"), db_path.clone());
            idx.init_schema(&mut conn).unwrap();

            let a_exp: String = conn
                .query_row("SELECT agent FROM dsh_session WHERE id='s-exp'", [], |r| r.get(0))
                .unwrap();
            let u_exp: String = conn
                .query_row("SELECT agent FROM dsh_model_usage WHERE id='u-exp'", [], |r| r.get(0))
                .unwrap();
            let a_ver: String = conn
                .query_row("SELECT agent FROM dsh_session WHERE id='s-ver'", [], |r| r.get(0))
                .unwrap();
            let u_ver: String = conn
                .query_row("SELECT agent FROM dsh_model_usage WHERE id='u-ver'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(a_exp, "dsh-worker:explore");
            assert_eq!(u_exp, "dsh-worker:explore");
            assert_eq!(a_ver, "dsh-worker:shell-verify");
            assert_eq!(u_ver, "dsh-worker:shell-verify");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
