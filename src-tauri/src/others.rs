//! Others（外部调用）数据源索引器。
//!
//! 三个外部调用方合并在一个 `others` 源里（`project`/`agent` 区分调用方）：
//! - SayIt（语音输入）：润色/翻译/助手直连走 NAS wb-proxy 的独立 key `sayit`（usage.jsonl）；
//!   智能助手（ACP → DSH headless）的会话文件在 `~/.dsh/sessions-sayit/`，复用 DSH 会话解析；
//! - Folia（音乐播放器）：独立 key `folia`（usage.jsonl，主题/歌词分段等）；
//! - GameHot（NAS 游戏快报）：独立 key `gamehot`（usage.jsonl）+ 历史 receipts 种子。
//!
//! 数据通路（全部只在界面刷新时工作，无后台线程）：
//! 1. `others-seed.jsonl`：一次性历史回填（GameHot receipts、Folia/SayIt 指纹匹配行）；
//! 2. NAS `usage.jsonl`（只读共享 `Z:\wb-usage\usage.jsonl`）：按字节 offset 增量读，只收配置里
//!    三把 key 的行；
//! 3. `~/.dsh/sessions-sayit`：按 (size, mtime) 增量解析 SayIt 智能助手会话。
//!
//! 三份数据的 id 前缀互不重叠（`seed:` / `u:` / `sayit:`），不会重复计数。

use crate::error::AppError;
use crate::sources::SourceId;
use crate::types::DataScope;
use flate2::read::MultiGzDecoder;
use rusqlite::{params, Connection, OptionalExtension, Statement};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 三把专用 key 的 id → 调用方。key 的 id 不是密钥（usage 行里本来就有），
/// 可在 `others.json` 里用 `keys` 覆盖。
const DEFAULT_KEYS: &[(&str, &str)] = &[
    ("ee4731cdb5dd", "sayit"),
    ("d80e7f299c17", "folia"),
    ("674f42969726", "gamehot"),
];

/// gamehot 专用 key 生效时刻（2026-12-22 04:17:19 CST，容器重启完成）。
/// 此前 GameHot 的调用已在 receipts 种子里，不再从 usage.jsonl 重复收录。
const GAMEHOT_KEY_EPOCH_MS: i64 = 1_797_884_239_000;

/// 默认 usage 共享路径候选（NAS `/volume2/yuting/wb-usage` 是 wb-proxy 活动 usage 目录的
/// bind mount，`usage.jsonl` 与 `usage.jsonl.segments/` 都直接可见，SSD 卷）。
const DEFAULT_USAGE_PATHS: &[&str] = &[
    r"Z:\wb-usage\usage.jsonl",
    r"\\10.254.254.2\yuting\wb-usage\usage.jsonl",
    r"\\DXP4800GT\yuting\wb-usage\usage.jsonl",
];

const SEED_FILE: &str = "others-seed.jsonl";

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct IndexStats {
    pub available: bool,
    pub sessions: i64,
    pub requests: i64,
    pub tools: i64,
    pub files: i64,
    pub indexed_at: i64,
    pub parsed_files: i64,
    pub last_error: Option<String>,
}

impl IndexStats {
    pub fn error(message: String) -> Self {
        IndexStats {
            available: false,
            sessions: 0,
            requests: 0,
            tools: 0,
            files: 0,
            indexed_at: 0,
            parsed_files: 0,
            last_error: Some(message),
        }
    }
}

/// 兜底建表：保证尚未扫描 Others 时统一查询视图也能创建。
pub fn ensure_tables(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS others_session (
            id TEXT PRIMARY KEY,
            parent_id TEXT,
            directory TEXT,
            title TEXT,
            task_type TEXT,
            agent TEXT,
            time_created INTEGER NOT NULL DEFAULT 0,
            time_updated INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS others_model_usage (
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
            reasoning_tokens INTEGER,
            cache_read_input_tokens INTEGER NOT NULL DEFAULT 0,
            cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0,
            retry_count INTEGER NOT NULL DEFAULT 0,
            cancelled_by_user INTEGER NOT NULL DEFAULT 0,
            context_exceeded INTEGER NOT NULL DEFAULT 0,
            error_type TEXT,
            error_code TEXT,
            error_message TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_others_mu_started ON others_model_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_others_mu_session ON others_model_usage(session_id);
         CREATE INDEX IF NOT EXISTS idx_others_mu_model ON others_model_usage(model_id);
         CREATE TABLE IF NOT EXISTS others_tool_usage (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            tool_call_id TEXT,
            tool_name TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            completed_at INTEGER,
            duration_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_others_tool_session ON others_tool_usage(session_id);
         CREATE INDEX IF NOT EXISTS idx_others_tool_started ON others_tool_usage(started_at);
         CREATE TABLE IF NOT EXISTS others_files (
            path TEXT PRIMARY KEY,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            session_id TEXT,
            indexed_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS others_meta (
            key TEXT PRIMARY KEY,
            value TEXT
         );",
    )?;
    Ok(())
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

fn client_label(client: &str) -> &'static str {
    match client {
        "sayit" => "SayIt",
        "folia" => "Folia",
        "gamehot" => "GameHot",
        _ => "Others",
    }
}

fn virtual_title(client: &str) -> &'static str {
    match client {
        "sayit" => "SayIt · 语音输入",
        "folia" => "Folia · 音乐播放器",
        "gamehot" => "GameHot · 游戏快报",
        _ => "Others",
    }
}

struct OthersConfig {
    keys: HashMap<String, String>,
    usage_path: Option<PathBuf>,
    sayit_root: PathBuf,
}

impl OthersConfig {
    fn load(config_dir: &Path) -> Self {
        let mut keys: HashMap<String, String> = DEFAULT_KEYS
            .iter()
            .map(|(id, client)| (id.to_string(), client.to_string()))
            .collect();
        let mut usage_path: Option<PathBuf> = None;
        let mut sayit_root = default_sayit_sessions_root();

        if let Ok(text) = fs::read_to_string(config_dir.join("others.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(obj) = v.get("keys").and_then(Value::as_object) {
                    for (id, client) in obj {
                        if let Some(c) = client.as_str() {
                            keys.insert(id.clone(), c.to_string());
                        }
                    }
                }
                if let Some(p) = v.get("usagePath").and_then(Value::as_str) {
                    if !p.trim().is_empty() {
                        usage_path = Some(PathBuf::from(p.trim()));
                    }
                }
                if let Some(p) = v.get("sayitSessionsRoot").and_then(Value::as_str) {
                    if !p.trim().is_empty() {
                        sayit_root = PathBuf::from(p.trim());
                    }
                }
            }
        }
        if usage_path.is_none() {
            usage_path = DEFAULT_USAGE_PATHS
                .iter()
                .map(PathBuf::from)
                .find(|p| p.exists());
        }
        OthersConfig {
            keys,
            usage_path,
            sayit_root,
        }
    }
}

pub fn default_sayit_sessions_root() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".dsh").join("sessions-sayit"))
        .unwrap_or_else(|| PathBuf::from(".dsh/sessions-sayit"))
}

pub struct OthersIndexer {
    config_dir: PathBuf,
    db_path: PathBuf,
    min_interval: Duration,
    last_run: Option<Instant>,
    last_stats: Option<IndexStats>,
    last_error: Option<String>,
    data_version: u64,
}

impl OthersIndexer {
    pub fn new(config_dir: PathBuf, db_path: PathBuf) -> Self {
        OthersIndexer {
            config_dir,
            db_path,
            min_interval: Duration::from_secs(2),
            last_run: None,
            last_stats: None,
            last_error: None,
            data_version: 1,
        }
    }

    pub fn data_version(&self) -> u64 {
        self.data_version
    }

    fn open(&self) -> Result<Connection, AppError> {
        if let Some(dir) = self.db_path.parent() {
            fs::create_dir_all(dir).map_err(|e| {
                AppError::Unavailable(format!("无法创建索引目录 {}: {e}", dir.display()))
            })?;
        }
        let conn = Connection::open(&self.db_path).map_err(|e| {
            AppError::Unavailable(format!("无法打开 Others 索引库 {}: {e}", self.db_path.display()))
        })?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=3000;",
        )
        .map_err(|e| AppError::Unavailable(format!("初始化 Others 索引库失败: {e}")))?;
        Ok(conn)
    }

    pub fn stats(&self) -> Result<IndexStats, AppError> {
        if let Some(cached) = &self.last_stats {
            return Ok(cached.clone());
        }
        let conn = self.open()?;
        ensure_tables(&conn)?;
        self.stats_with(&conn)
    }

    fn stats_with(&self, conn: &Connection) -> Result<IndexStats, AppError> {
        let sessions: i64 = conn.query_row("SELECT COUNT(*) FROM others_session", [], |r| r.get(0))?;
        let requests: i64 =
            conn.query_row("SELECT COUNT(*) FROM others_model_usage", [], |r| r.get(0))?;
        let tools: i64 = conn.query_row("SELECT COUNT(*) FROM others_tool_usage", [], |r| r.get(0))?;
        let files: i64 = conn.query_row("SELECT COUNT(*) FROM others_files", [], |r| r.get(0))?;
        let indexed_at: i64 = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM others_meta WHERE key='last_indexed_at'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        Ok(IndexStats {
            available: requests > 0,
            sessions,
            requests,
            tools,
            files,
            indexed_at,
            parsed_files: 0,
            last_error: self.last_error.clone(),
        })
    }

    fn meta_get(conn: &Connection, key: &str) -> Option<String> {
        conn.query_row(
            "SELECT value FROM others_meta WHERE key=?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    fn meta_set(conn: &Connection, key: &str, value: &str) -> Result<(), AppError> {
        conn.execute(
            "INSERT INTO others_meta(key,value) VALUES(?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// 只在调用时工作：按需增量导入 seed / usage.jsonl / sessions-sayit。没有后台线程。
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
        let mut conn = self.open()?;
        ensure_tables(&conn)?;
        self.last_run = Some(Instant::now());
        let cfg = OthersConfig::load(&self.config_dir);
        let mut mutated = full;
        let mut errors: Vec<String> = Vec::new();
        let mut parsed_files = 0i64;

        // 虚拟会话固定行（调用方各一个）
        let virtual_rows: Vec<(String, String)> = ["sayit", "folia", "gamehot"]
            .iter()
            .map(|c| (c.to_string(), client_label(c).to_string()))
            .collect();
        for (client, label) in &virtual_rows {
            conn.execute(
                "INSERT OR IGNORE INTO others_session(id,parent_id,directory,title,task_type,agent,time_created,time_updated)
                 VALUES(?1,NULL,?2,?3,'interactive','Others',0,0)",
                params![client, label, virtual_title(client)],
            )?;
        }

        // 1) 历史 seed（文件指纹变化时重导）
        let seed_path = self.config_dir.join(SEED_FILE);
        if let Ok(meta) = fs::metadata(&seed_path) {
            let sig = format!("{}:{}", meta.len(), mtime_ms(&meta));
            if Self::meta_get(&conn, "seed_sig").as_deref() != Some(sig.as_str()) {
                match import_seed(&mut conn, &seed_path) {
                    Ok(n) => {
                        Self::meta_set(&conn, "seed_sig", &sig)?;
                        if n > 0 {
                            mutated = true;
                        }
                    }
                    Err(e) => errors.push(format!("seed: {e}")),
                }
            }
        }

        // 2) NAS usage 日志（活动文件 + 轮转归档段，只收配置里的 key）
        if let Some(path) = cfg.usage_path.clone() {
            if path.exists() || usage_segments_dir(&path).exists() {
                match import_usage(&mut conn, &path, &cfg.keys) {
                    Ok(added) => {
                        if added > 0 {
                            mutated = true;
                        }
                    }
                    Err(e) => errors.push(format!("usage: {e}")),
                }
            }
        }

        // 3) SayIt 智能助手 DSH 会话
        match import_sayit_sessions(&mut conn, &cfg.sayit_root) {
            Ok(parsed) => {
                parsed_files += parsed;
                if parsed > 0 {
                    mutated = true;
                }
            }
            Err(e) => errors.push(format!("sayit: {e}")),
        }

        // 虚拟会话的时间范围回填
        conn.execute(
            "UPDATE others_session SET
                time_created = COALESCE((SELECT MIN(started_at) FROM others_model_usage m WHERE m.session_id = others_session.id), time_created),
                time_updated = COALESCE((SELECT MAX(COALESCE(completed_at, started_at)) FROM others_model_usage m WHERE m.session_id = others_session.id), time_updated)
             WHERE id IN ('sayit','folia','gamehot')",
            [],
        )?;

        if mutated {
            conn.execute(
                "INSERT INTO others_meta(key,value) VALUES('last_indexed_at',?1)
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
        let mut stats = self.stats_with(&conn)?;
        stats.parsed_files = parsed_files;
        let mut cached = stats.clone();
        cached.parsed_files = 0;
        self.last_stats = Some(cached);
        Ok(stats)
    }

    #[cfg(test)]
    pub fn force_refresh(&mut self) -> Result<IndexStats, AppError> {
        self.last_run = None;
        self.ensure_fresh(false)
    }
}

/// 历史 seed 导入：`others-seed.jsonl` 每行一个已归一的请求。
fn import_seed(conn: &mut Connection, path: &Path) -> Result<i64, AppError> {
    let text = fs::read_to_string(path)
        .map_err(|e| AppError::Unavailable(format!("读取 {} 失败: {e}", path.display())))?;
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM others_model_usage WHERE id LIKE 'seed:%'", [])?;
    let mut stmt = tx.prepare(
        "INSERT OR REPLACE INTO others_model_usage(
            id, session_id, turn, step, model_id, provider_id, agent, status,
            started_at, completed_at, duration_ms, time_to_first_token_ms,
            input_tokens, output_tokens, reasoning_tokens,
            cache_read_input_tokens, cache_creation_input_tokens,
            retry_count, cancelled_by_user, context_exceeded,
            error_type, error_code, error_message
         ) VALUES(?1,?2,1,1,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0,0,0,0,NULL,NULL,NULL)",
    )?;
    let mut n = 0i64;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let client = v.get("client").and_then(Value::as_str).unwrap_or("gamehot");
        let id = match v.get("id").and_then(Value::as_str) {
            Some(id) => id.to_string(),
            None => continue,
        };
        let started_at = v.get("started_at").and_then(Value::as_i64).unwrap_or(0);
        if started_at <= 0 {
            continue;
        }
        let duration = v.get("duration_ms").and_then(Value::as_i64);
        let completed_at = duration.map(|d| started_at + d);
        let status = v.get("status").and_then(Value::as_str).unwrap_or("completed");
        stmt.execute(params![
            id,
            client,
            v.get("model").and_then(Value::as_str).unwrap_or("unknown"),
            v.get("provider").and_then(Value::as_str).unwrap_or("workbuddy"),
            "Others",
            status,
            started_at,
            completed_at,
            duration,
            v.get("ttft_ms").and_then(Value::as_i64),
            v.get("input_tokens").and_then(Value::as_i64).unwrap_or(0),
            v.get("output_tokens").and_then(Value::as_i64).unwrap_or(0),
            v.get("reasoning_tokens").and_then(Value::as_i64).unwrap_or(0),
            v.get("cache_read_tokens").and_then(Value::as_i64).unwrap_or(0),
        ])?;
        n += 1;
    }
    drop(stmt);
    tx.commit()?;
    Ok(n)
}

/// 打开 usage.jsonl 时规避 Windows SMB2/3 的延迟句柄租约缓存（RH Handle Lease）。
///
/// 当 NAS 端 Linux 容器通过另一个硬链接持续追加写入时，Samba 不会向 Windows 下发
/// Lease Break；若本机以 < FileInfoCacheLifetime(10s) 的 5s 轻心跳重复用同 share_mode
/// 打开，mrxsmb20.sys 会无限续期旧句柄缓存，导致文件大小长时间冻结在旧值。
/// 先用不兼容的 `share_mode(0)` 瞬时探测再以全共享模式 `share_mode(7)` 打开，
/// 可强制内核立即驱逐旧缓存句柄并向 Samba 发起全新 SMB2_CREATE，每次读到实时长度与字节。
#[cfg(windows)]
fn open_usage_fresh(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
    let _ = fs::OpenOptions::new().read(true).share_mode(0).open(path);
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_ALL)
        .open(path)
}

#[cfg(not(windows))]
fn open_usage_fresh(path: &Path) -> std::io::Result<fs::File> {
    fs::File::open(path)
}

/// 归档段目录：`usage.jsonl` → `usage.jsonl.segments/`（wb-proxy 的固定布局）。
fn usage_segments_dir(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".segments");
    path.with_file_name(name)
}

/// wb-proxy 轮转封存的只读归档段：文件名 `<start>.<dev>.<ino>.<size>.jsonl.gz`，
/// `start` 是该段在整条逻辑流里的起始字节偏移，`size` 是解压后的原始字节数。
struct SealedSegment {
    name: String,
    start: u64,
    size: u64,
    path: PathBuf,
}

fn list_sealed_segments(dir: &Path) -> Vec<SealedSegment> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(stem) = name.strip_suffix(".jsonl.gz") else {
            continue;
        };
        let parts: Vec<&str> = stem.split('.').collect();
        if parts.len() != 4 {
            continue;
        }
        let (Ok(start), Ok(size)) = (parts[0].parse::<u64>(), parts[3].parse::<u64>()) else {
            continue;
        };
        out.push(SealedSegment {
            name,
            start,
            size,
            path: entry.path(),
        });
    }
    out.sort_by_key(|s| s.start);
    out
}

/// 活动文件身份：用于识别「同一路径背后换了一份文件」（轮转后新文件的创建时间不同）。
fn active_file_ident(meta: &fs::Metadata) -> String {
    let created_ms = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}:{}", created_ms, meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        format!("{created_ms}")
    }
}

const INSERT_USAGE_SQL: &str = "INSERT OR REPLACE INTO others_model_usage(
            id, session_id, turn, step, model_id, provider_id, agent, status,
            started_at, completed_at, duration_ms, time_to_first_token_ms,
            input_tokens, output_tokens, reasoning_tokens,
            cache_read_input_tokens, cache_creation_input_tokens,
            retry_count, cancelled_by_user, context_exceeded,
            error_type, error_code, error_message
         ) VALUES(?1,?2,1,1,?3,'workbuddy',?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,0,0,0,0,?14,?15,?16)";

/// 写入一行 usage 记录（只收配置里的三把 key）。`logical_start` 是这行在逻辑流里的
/// 起始字节偏移，作为稳定主键 `u:<offset>`；未收录/解析失败的行返回 Ok(false)。
fn insert_usage_line(
    stmt: &mut Statement,
    raw: &[u8],
    logical_start: u64,
    keys: &HashMap<String, String>,
) -> Result<bool, AppError> {
    let v: Value = match serde_json::from_slice(raw) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };
    let key_id = match v.get("key").and_then(Value::as_str) {
        Some(k) => k,
        None => return Ok(false),
    };
    let client = match keys.get(key_id) {
        Some(c) => c.as_str(),
        None => return Ok(false),
    };
    let at_ms = (v.get("at").and_then(Value::as_f64).unwrap_or(0.0) * 1000.0) as i64;
    if client == "gamehot" && at_ms < GAMEHOT_KEY_EPOCH_MS {
        return Ok(false);
    }
    let elapsed = v.get("elapsed_ms").and_then(Value::as_i64);
    let started_at = at_ms - elapsed.unwrap_or(0);
    let outcome = v.get("outcome").and_then(Value::as_str).unwrap_or("completed");
    let status = match outcome {
        "completed" => "completed",
        "client_aborted" => "cancelled",
        _ => "error",
    };
    let (error_type, error_code, error_message) = if status == "error" {
        (
            Some(outcome.to_string()),
            v.get("status").and_then(Value::as_i64).map(|s| s.to_string()),
            v.get("message").and_then(Value::as_str).map(|s| s.to_string()),
        )
    } else {
        (None, None, None)
    };
    stmt.execute(params![
        format!("u:{logical_start}"),
        client,
        v.get("model").and_then(Value::as_str).unwrap_or("unknown"),
        "Others",
        status,
        started_at,
        at_ms,
        elapsed,
        v.get("ttft_ms").and_then(Value::as_i64),
        v.get("prompt_tokens").and_then(Value::as_i64).unwrap_or(0),
        v.get("completion_tokens").and_then(Value::as_i64).unwrap_or(0),
        v.get("reasoning_tokens").and_then(Value::as_i64).unwrap_or(0),
        v.get("cached_tokens").and_then(Value::as_i64).unwrap_or(0),
        error_type,
        error_code,
        error_message,
    ])?;
    Ok(true)
}

/// NAS wb-proxy usage 日志导入（旋转感知）。
///
/// wb-proxy 在 `usage.jsonl` 达到 `WB_USAGE_ROTATE_BYTES`（默认 8MiB）时轮转：旧文件被
/// 封进 `<usage>.segments/<start>.<dev>.<ino>.<size>.jsonl.gz`，新建 `usage.jsonl` 从 0
/// 继续写。这里把「归档段（按 start 排序）+ 活动文件」当作一条连续逻辑流：行主键统一用
/// 逻辑字节偏移 `u:<sealed_total + offset>`，同一行轮转前后主键不变，重读只是
/// INSERT OR REPLACE 覆盖——不丢历史、不重复，也不再因文件变短清空已导入的 `u:` 行。
fn import_usage(
    conn: &mut Connection,
    path: &Path,
    keys: &HashMap<String, String>,
) -> Result<i64, AppError> {
    let segments = list_sealed_segments(&usage_segments_dir(path));
    let sealed_total = segments
        .iter()
        .map(|s| s.start + s.size)
        .max()
        .unwrap_or(0);

    // 已导入的归档段名单；首次运行（旧版只有 usage_offset）按旧偏移迁移：
    // 旧版读的是轮转前的单体文件，结束位置不超过旧 usage_offset 的段视为已覆盖。
    let mut done: Vec<String> = match OthersIndexer::meta_get(conn, "usage_seg_done") {
        Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        None => {
            let legacy_end: u64 = OthersIndexer::meta_get(conn, "usage_offset")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            segments
                .iter()
                .filter(|s| s.start + s.size <= legacy_end)
                .map(|s| s.name.clone())
                .collect()
        }
    };
    let existing: HashSet<&str> = segments.iter().map(|s| s.name.as_str()).collect();
    done.retain(|n| existing.contains(n.as_str()));

    let mut added = 0i64;
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(INSERT_USAGE_SQL)?;

        // 1) 尚未导入的归档段（gzip 流，解压后按原始字节偏移计逻辑位置）
        for seg in &segments {
            if done.iter().any(|n| n == &seg.name) {
                continue;
            }
            let file = fs::File::open(&seg.path).map_err(|e| {
                AppError::Unavailable(format!("打开 {} 失败: {e}", seg.path.display()))
            })?;
            // 归档段是分块追加写出的多成员（multi-member）gzip，必须用 MultiGzDecoder 才能读全
            let mut reader = BufReader::new(MultiGzDecoder::new(BufReader::new(file)));
            let mut buf: Vec<u8> = Vec::new();
            let mut pos: u64 = 0;
            loop {
                buf.clear();
                let n = reader.read_until(b'\n', &mut buf).map_err(|e| {
                    AppError::Unavailable(format!("读取归档段 {} 失败: {e}", seg.name))
                })?;
                if n == 0 || buf.last() != Some(&b'\n') {
                    break;
                }
                let line_start = pos;
                pos += n as u64;
                if insert_usage_line(&mut stmt, &buf, seg.start + line_start, keys)? {
                    added += 1;
                }
            }
            done.push(seg.name.clone());
        }

        // 2) 活动文件：按文件身份/变短识别轮转（换文件则从 0 重读，同主键覆盖）
        if path.exists() {
            let mut file = open_usage_fresh(path)
                .map_err(|e| AppError::Unavailable(format!("打开 {} 失败: {e}", path.display())))?;
            let meta = file
                .metadata()
                .map_err(|e| AppError::Unavailable(format!("读取 usage 元数据失败: {e}")))?;
            let size = meta.len();
            let ident = active_file_ident(&meta);
            let stored_ident = OthersIndexer::meta_get(&tx, "usage_active_ident");
            let mut offset: u64 = OthersIndexer::meta_get(&tx, "usage_active_offset")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if stored_ident.as_deref() != Some(ident.as_str()) || size < offset {
                offset = 0;
            }
            if size > offset {
                file.seek(SeekFrom::Start(offset))
                    .map_err(|e| AppError::Unavailable(format!("seek usage 失败: {e}")))?;
                let mut reader = BufReader::new(file);
                let mut pos = offset;
                let mut buf: Vec<u8> = Vec::new();
                loop {
                    buf.clear();
                    let n = reader.read_until(b'\n', &mut buf).map_err(|e| {
                        AppError::Unavailable(format!("读取 usage 失败: {e}"))
                    })?;
                    if n == 0 {
                        break;
                    }
                    if buf.last() != Some(&b'\n') {
                        // 尾部半行：留给下次刷新
                        break;
                    }
                    let line_start = pos;
                    pos += n as u64;
                    if insert_usage_line(&mut stmt, &buf, sealed_total + line_start, keys)? {
                        added += 1;
                    }
                }
                offset = pos;
            }
            OthersIndexer::meta_set(&tx, "usage_active_ident", &ident)?;
            OthersIndexer::meta_set(&tx, "usage_active_offset", &offset.to_string())?;
            OthersIndexer::meta_set(&tx, "usage_offset", &(sealed_total + offset).to_string())?;
            OthersIndexer::meta_set(&tx, "usage_size", &size.to_string())?;
        } else {
            OthersIndexer::meta_set(&tx, "usage_offset", &sealed_total.to_string())?;
        }
    }
    tx.commit()?;
    OthersIndexer::meta_set(
        conn,
        "usage_seg_done",
        &serde_json::to_string(&done).unwrap_or_else(|_| "[]".into()),
    )?;
    Ok(added)
}

/// 扫描 `~/.dsh/sessions-sayit/<project>/<session>/session[.v4].jsonl.zstd`，
/// 复用 DSH 会话解析器把 SayIt 智能助手会话写入 others_* 表。
fn import_sayit_sessions(conn: &mut Connection, root: &Path) -> Result<i64, AppError> {
    if !root.exists() {
        return Ok(0);
    }
    let mut files: Vec<(PathBuf, u64, i64)> = Vec::new();
    let projects = match fs::read_dir(root) {
        Ok(rd) => rd,
        Err(_) => return Ok(0),
    };
    for proj in projects.flatten() {
        let pdir = proj.path();
        if !pdir.is_dir() {
            continue;
        }
        let sessions = match fs::read_dir(&pdir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for sess in sessions.flatten() {
            let sdir = sess.path();
            if !sdir.is_dir() {
                continue;
            }
            let v4 = sdir.join("session.v4.jsonl.zstd");
            let v0 = sdir.join("session.jsonl.zstd");
            let chosen = if v4.exists() {
                Some(v4)
            } else if v0.exists() {
                Some(v0)
            } else {
                None
            };
            if let Some(path) = chosen {
                if let Ok(meta) = fs::metadata(&path) {
                    files.push((path, meta.len(), mtime_ms(&meta)));
                }
            }
        }
    }
    let mut parsed = 0i64;
    for (path, size, mtime) in files {
        let key = path.to_string_lossy().to_string();
        let stored: Option<(i64, i64)> = conn
            .query_row(
                "SELECT size, mtime FROM others_files WHERE path=?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((s, m)) = stored {
            if s as u64 == size && m == mtime {
                continue;
            }
        }
        let sess = match crate::dsh::parse_sayit_session(&path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let sid = format!("sayit:{}", sess.id);
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM others_model_usage WHERE session_id=?1",
            params![sid],
        )?;
        tx.execute(
            "DELETE FROM others_tool_usage WHERE session_id=?1",
            params![sid],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO others_session(id,parent_id,directory,title,task_type,agent,time_created,time_updated)
             VALUES(?1,NULL,'SayIt',?2,'interactive','Others',?3,?4)",
            params![sid, sess.title, sess.time_created, sess.time_updated],
        )?;
        {
            let mut mu = tx.prepare(
                "INSERT OR REPLACE INTO others_model_usage(
                    id, session_id, turn, step, model_id, provider_id, agent, status,
                    started_at, completed_at, duration_ms, time_to_first_token_ms,
                    input_tokens, output_tokens, reasoning_tokens,
                    cache_read_input_tokens, cache_creation_input_tokens,
                    retry_count, cancelled_by_user, context_exceeded,
                    error_type, error_code, error_message
                 ) VALUES(?1,?2,?3,?4,?5,?6,'Others',?7,?8,?9,?10,?11,?12,?13,0,?14,?15,?16,?17,?18,?19,?20,?21)",
            )?;
            for row in &sess.rows {
                mu.execute(params![
                    format!("sayit:{}:{}:{}", sess.id, row.turn, row.step),
                    sid,
                    row.turn,
                    row.step,
                    row.model_id,
                    row.provider_id,
                    row.status,
                    row.started_at,
                    row.completed_at,
                    row.duration_ms,
                    row.ttft_ms,
                    row.input,
                    row.output,
                    row.cache_read,
                    row.cache_write,
                    row.retry_count,
                    row.cancelled_by_user,
                    row.context_exceeded,
                    row.error_type,
                    row.error_code,
                    row.error_message,
                ])?;
            }
        }
        {
            let mut tu = tx.prepare(
                "INSERT OR REPLACE INTO others_tool_usage(
                    id, session_id, tool_call_id, tool_name, status, started_at, completed_at, duration_ms
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            )?;
            for tool in &sess.tools {
                tu.execute(params![
                    format!("sayit:{}:{}", sess.id, tool.call_id),
                    sid,
                    tool.call_id,
                    tool.tool_name,
                    tool.status,
                    tool.started_at,
                    tool.completed_at,
                    tool.duration_ms,
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO others_files(path,size,mtime,session_id,indexed_at)
             VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(path) DO UPDATE SET size=excluded.size, mtime=excluded.mtime,
                session_id=excluded.session_id, indexed_at=excluded.indexed_at",
            params![key, size as i64, mtime, sid, now_ms()],
        )?;
        tx.commit()?;
        parsed += 1;
    }
    Ok(parsed)
}

/// Others 源的 SourceId（供调用方检查数据源枚举一致性）。
#[allow(dead_code)]
pub fn source_id() -> SourceId {
    SourceId::Others
}

// ---------------------------------------------------------------------------
// 请求日志「外部调用」同表页签（方案 03 + M2 微缩脉冲刻度带）：
// - 自然波次聚合（SayIt 智能助手会话独立成行；离散调用按静默 >5 分钟分波）
// - 60 分钟 12 格脉冲刻度（每格 5 分钟，取代反直觉的 30 秒假扫光）
// - 按需展开单波次逐条调用（含工具明细，与主表三级行与 F1 悬停卡完全同构）
// ---------------------------------------------------------------------------

const BURST_GAP_MS: i64 = 5 * 60 * 1000;
/// 非 benchmark 的历史 running 行超过 6 小时视为陈旧状态，不参与运行中计数（benchmark 由索引器收卷清理）。
const RUNNING_FRESH_MS: i64 = 6 * 60 * 60 * 1000;
const MAX_BURST_SPAN_MS: i64 = 60 * 60 * 1000;
const MAX_BURST_CALLS: usize = 200;
const TICKS_WINDOW_MS: i64 = 60 * 60 * 1000;
const TICK_BUCKET_MS: i64 = 5 * 60 * 1000;

#[derive(serde::Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OthersBurstFilters {
    pub client: Option<String>,
    pub errors_only: Option<bool>,
    pub search: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub providers: Option<Vec<String>>,
    pub sort: Option<String>,
    pub sort_dir: Option<String>,
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OthersModelStats {
    pub model_id: String,
    pub calls: i64,
    pub errors: i64,
    pub running: i64,
    pub cancelled: i64,
    pub unknown_calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    pub cost_usd: f64,
    pub cost_cny: f64,
    pub total_duration_ms: i64,
    pub flow_active_ms: i64,
    pub concurrency: Option<f64>,
    pub avg_ttft_ms: Option<i64>,
    pub ttft_sum_ms: i64,
    pub ttft_count: i64,
    pub tokens_per_sec: Option<f64>,
    pub decode_tokens_per_sec: Option<f64>,
    pub flow_tokens_per_sec: Option<f64>,
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OthersClientSummary {
    pub client: String,
    pub calls: i64,
    pub errors: i64,
    pub running: i64,
    pub cancelled: i64,
    pub unknown_calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    pub cost_usd: f64,
    pub cost_cny: f64,
    pub total_duration_ms: i64,
    pub flow_active_ms: i64,
    pub concurrency: Option<f64>,
    pub avg_ttft_ms: Option<i64>,
    pub ttft_sum_ms: i64,
    pub ttft_count: i64,
    pub tokens_per_sec: Option<f64>,
    pub decode_tokens_per_sec: Option<f64>,
    pub flow_tokens_per_sec: Option<f64>,
    pub primary_currency: Option<String>,
    pub last_call_at: Option<i64>,
    pub ticks_60m: [i64; 12],
    pub models: Vec<OthersModelStats>,
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OthersBurst {
    pub id: String,
    pub client: String,
    /// true = 来自 AI Bench 隔离评测（session id 以 bench: 开头）
    pub benchmark: bool,
    /// "session"（SayIt 智能助手会话 / Bench 会话）| "burst"（离散调用自然波次）
    pub kind: String,
    pub session_id: Option<String>,
    pub title: String,
    pub started_at: i64,
    /// 波次内最后一条调用的 started_at（用于精确下钻，避免跨波次重叠）
    pub last_started_at: i64,
    pub ended_at: i64,
    pub calls: i64,
    pub errors: i64,
    pub running: i64,
    pub cancelled: i64,
    pub unknown_calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost: f64,
    pub cost_usd: f64,
    pub cost_cny: f64,
    pub currency: Option<String>,
    pub total_duration_ms: i64,
    pub flow_active_ms: i64,
    pub concurrency: Option<f64>,
    pub avg_ttft_ms: Option<i64>,
    pub ttft_sum_ms: i64,
    pub ttft_count: i64,
    pub tokens_per_sec: Option<f64>,
    pub decode_tokens_per_sec: Option<f64>,
    pub flow_tokens_per_sec: Option<f64>,
    pub cache_hit_rate: Option<f64>,
    pub primary_model: String,
    pub models: Vec<OthersModelStats>,
    pub sparkline: Vec<f64>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OthersBurstsPayload {
    pub bursts: Vec<OthersBurst>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
    pub total_calls: i64,
    pub total_errors: i64,
    pub filtered_calls: i64,
    pub filtered_tokens: i64,
    pub filtered_errors: i64,
    pub running: i64,
    pub last_call_at: Option<i64>,
    pub last_client: Option<String>,
    pub ticks_60m: [i64; 12],
    pub clients: Vec<OthersClientSummary>,
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OthersClientTicks {
    pub client: String,
    pub calls_60m: i64,
    pub ticks_60m: [i64; 12],
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OthersSummaryPayload {
    pub total_calls: i64,
    pub total_errors: i64,
    pub running: i64,
    /// 全局最近一次外部调用的时间戳与调用方（与 ticks_60m 口径一致，用于顶栏 M2 脉冲胶囊）
    pub last_call_at: Option<i64>,
    pub last_client: Option<String>,
    pub ticks_60m: [i64; 12],
    pub client_ticks_60m: Vec<OthersClientTicks>,
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OthersCall {
    pub id: String,
    pub client: String,
    pub benchmark: bool,
    pub tokens_unknown: bool,
    pub session_id: String,
    pub started_at: i64,
    pub completed_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub ttft_ms: Option<i64>,
    pub model: String,
    pub status: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost: f64,
    pub cost_usd: f64,
    pub cost_cny: f64,
    pub currency: Option<String>,
    pub tokens_per_sec: Option<f64>,
    pub decode_tokens_per_sec: Option<f64>,
    pub cache_hit_rate: Option<f64>,
    pub error_type: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<crate::types::StepToolSummary>,
}

fn is_others_session_id(session_id: &str) -> bool {
    session_id.starts_with("sayit:") || session_id.starts_with("bench:")
}

fn scope_predicate(scope: DataScope, col: &str) -> Option<String> {
    match scope {
        DataScope::All => None,
        DataScope::Benchmark => Some(format!("{col} LIKE 'bench:%'")),
        DataScope::Native => Some(format!("{col} NOT LIKE 'bench:%'")),
    }
}

fn client_rank(client: &str) -> u8 {
    match client {
        "SayIt" => 0,
        "Folia" => 1,
        "GameHot" => 2,
        "WorkBuddy" => 3,
        "豆包工作" => 4,
        _ => 5,
    }
}

fn clean_sayit_session_title(raw: Option<&str>, tools: &[String]) -> String {
    if let Some(t) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        let boilerplate = t.starts_with("【长期记忆索引")
            || t.starts_with("【此前对话")
            || t.starts_with("【当前问题】")
            || t.starts_with("<instructions>");
        if !boilerplate {
            return t.to_string();
        }
    }
    if !tools.is_empty() {
        let head: Vec<&str> = tools.iter().take(2).map(String::as_str).collect();
        let more = if tools.len() > 2 {
            format!(" +{}", tools.len() - 2)
        } else {
            String::new()
        };
        return format!("智能助手 · {}{}", head.join(" · "), more);
    }
    "智能助手会话".to_string()
}

fn clean_bench_session_title(raw: Option<&str>) -> String {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => t.to_string(),
        None => "Benchmark 会话".to_string(),
    }
}

fn default_burst_title(client: &str, calls: i64) -> String {
    match client {
        "SayIt" => "快捷润色".to_string(),
        "Folia" => "主题与歌词".to_string(),
        "GameHot" => {
            if calls <= 1 {
                "游戏快报".to_string()
            } else {
                "快报批次".to_string()
            }
        }
        _ => format!("{client} 调用"),
    }
}

/// 合并区间计算活跃墙钟并集（毫秒）
fn union_active_ms(intervals: &mut [(i64, i64)]) -> i64 {
    if intervals.is_empty() {
        return 0;
    }
    intervals.sort_unstable_by_key(|x| x.0);
    let mut total = 0i64;
    let mut cur_s = -1i64;
    let mut cur_e = -1i64;
    for &(s, e) in intervals.iter() {
        if e <= s {
            continue;
        }
        if cur_s < 0 {
            cur_s = s;
            cur_e = e;
        } else if s <= cur_e {
            if e > cur_e {
                cur_e = e;
            }
        } else {
            total += cur_e - cur_s;
            cur_s = s;
            cur_e = e;
        }
    }
    if cur_s >= 0 {
        total += cur_e - cur_s;
    }
    total
}

/// 沿活跃墙钟并集采样瞬时总速度，供流速 F1 悬停卡柔焦折线使用
fn compute_flow_sparkline(items: &[(i64, i64, f64)], samples: usize) -> Vec<f64> {
    if items.len() < 2 || samples < 2 {
        return Vec::new();
    }
    let mut intervals: Vec<(i64, i64, f64)> = items
        .iter()
        .copied()
        .filter(|(s, e, _)| e > s)
        .collect();
    if intervals.len() < 2 {
        return Vec::new();
    }
    intervals.sort_by_key(|x| x.0);
    let mut segs: Vec<(i64, i64)> = Vec::new();
    for &(s, e, _) in &intervals {
        if let Some(last) = segs.last_mut() {
            if s <= last.1 {
                if e > last.1 {
                    last.1 = e;
                }
                continue;
            }
        }
        segs.push((s, e));
    }
    let total_active: i64 = segs.iter().map(|(s, e)| e - s).sum();
    if total_active <= 0 {
        return Vec::new();
    }
    let mut events: Vec<(i64, f64)> = Vec::with_capacity(intervals.len() * 2);
    for &(s, e, spd) in &intervals {
        events.push((s, spd));
        events.push((e, -spd));
    }
    events.sort_by_key(|x| x.0);

    let mut raw = Vec::with_capacity(samples);
    let mut ev_idx = 0usize;
    let mut cur = 0.0f64;
    let mut seg_idx = 0usize;
    let mut seg_acc = 0.0f64;
    for k in 0..samples {
        let target = (k as f64 / (samples - 1) as f64) * total_active as f64;
        while seg_idx + 1 < segs.len()
            && target > seg_acc + (segs[seg_idx].1 - segs[seg_idx].0) as f64
        {
            seg_acc += (segs[seg_idx].1 - segs[seg_idx].0) as f64;
            seg_idx += 1;
        }
        let (ss, se) = segs[seg_idx];
        let offset = (target - seg_acc).clamp(0.0, (se - ss) as f64);
        let t = ss + offset.round() as i64;
        while ev_idx < events.len() && events[ev_idx].0 <= t {
            cur += events[ev_idx].1;
            ev_idx += 1;
        }
        raw.push(cur.max(0.0));
    }
    // 三点轻量平滑，压掉单点尖刺
    (0..raw.len())
        .map(|i| {
            if i == 0 || i + 1 == raw.len() {
                raw[i]
            } else {
                (raw[i - 1] + raw[i] * 2.0 + raw[i + 1]) / 4.0
            }
        })
        .collect()
}

/// 近 60 分钟（12 × 5 分钟）全体及分调用方脉冲计数
fn query_ticks_60m(
    conn: &Connection,
    now: i64,
    scope: DataScope,
) -> ([i64; 12], HashMap<String, [i64; 12]>) {
    let win_start = now - TICKS_WINDOW_MS;
    let mut global = [0i64; 12];
    let mut per_client: HashMap<String, [i64; 12]> = HashMap::new();
    let scope_cond = scope_predicate(scope, "m.session_id")
        .map(|c| format!(" AND ({c})"))
        .unwrap_or_default();
    let sql = format!(
        "SELECT COALESCE(s.directory, ''), COALESCE(m.completed_at, m.started_at)
         FROM others_model_usage m
         LEFT JOIN others_session s ON s.id = m.session_id
         WHERE (m.started_at >= ?1 OR COALESCE(m.completed_at, m.started_at) >= ?1){scope_cond}"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return (global, per_client);
    };
    let Ok(mut rows) = stmt.query(params![win_start]) else {
        return (global, per_client);
    };
    while let Ok(Some(r)) = rows.next() {
        let raw_client: String = r.get(0).unwrap_or_default();
        let ts: i64 = r.get(1).unwrap_or(0);
        if ts < win_start || ts > now + 60_000 {
            continue;
        }
        let idx = (((ts - win_start).max(0) / TICK_BUCKET_MS) as usize).min(11);
        let client = if raw_client.is_empty() {
            "Others".to_string()
        } else {
            raw_client
        };
        global[idx] += 1;
        per_client.entry(client).or_insert([0; 12])[idx] += 1;
    }
    (global, per_client)
}

/// 轻量汇总查询（<1ms）：供顶栏 M2 脉冲胶囊（每 5 秒轻心跳）同步全局最新调用方、时间与近 60 分钟刻度。
pub fn query_others_summary(
    conn: &Connection,
    range: &crate::types::Range,
    scope: DataScope,
) -> rusqlite::Result<OthersSummaryPayload> {
    let now = now_ms();
    let running_floor = now.saturating_sub(RUNNING_FRESH_MS);
    let mut sql = format!(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN status = 'error' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'running'
                                   AND (session_id LIKE 'bench:%' OR started_at >= {running_floor})
                              THEN 1 ELSE 0 END), 0)
         FROM others_model_usage"
    );
    let mut conds: Vec<String> = Vec::new();
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(from) = range.from {
        conds.push("started_at >= ?".to_string());
        vals.push(rusqlite::types::Value::Integer(from));
    }
    if let Some(to) = range.to {
        conds.push("started_at <= ?".to_string());
        vals.push(rusqlite::types::Value::Integer(to));
    }
    if let Some(c) = scope_predicate(scope, "session_id") {
        conds.push(c);
    }
    if !conds.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conds.join(" AND "));
    }
    let (total_calls, total_errors, running): (i64, i64, i64) =
        conn.query_row(&sql, rusqlite::params_from_iter(vals.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    // 全局最近一次外部调用（与 ticks_60m 实时口径一致，不受历史日期范围截断）
    let latest_where = scope_predicate(scope, "m.session_id")
        .map(|c| format!(" WHERE {c}"))
        .unwrap_or_default();
    let latest_sql = format!(
        "SELECT COALESCE(m.completed_at, m.started_at) AS ts, COALESCE(s.directory, '')
         FROM others_model_usage m
         LEFT JOIN others_session s ON s.id = m.session_id{latest_where}
         ORDER BY ts DESC
         LIMIT 1"
    );
    let latest: Option<(Option<i64>, String)> = conn
        .query_row(&latest_sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let (last_call_at, last_client) = match latest {
        Some((ts, cli)) => (ts, if cli.is_empty() { None } else { Some(cli) }),
        None => (None, None),
    };
    let (ticks_60m, per_client) = query_ticks_60m(conn, now, scope);
    let mut client_ticks_60m: Vec<OthersClientTicks> = per_client
        .into_iter()
        .map(|(client, ticks)| OthersClientTicks {
            calls_60m: ticks.iter().sum(),
            client,
            ticks_60m: ticks,
        })
        .collect();
    client_ticks_60m.sort_by(|a, b| {
        client_rank(&a.client)
            .cmp(&client_rank(&b.client))
            .then_with(|| a.client.cmp(&b.client))
    });
    Ok(OthersSummaryPayload {
        total_calls,
        total_errors,
        running,
        last_call_at,
        last_client,
        ticks_60m,
        client_ticks_60m,
    })
}

struct RawRow {
    client: String,
    session_id: String,
    session_title: Option<String>,
    model: String,
    status: String,
    started_at: i64,
    ended_at: i64,
    duration_ms: Option<i64>,
    ttft_ms: Option<i64>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
    cost: f64,
    cost_usd: f64,
    cost_cny: f64,
    error_code: Option<String>,
    error_message: Option<String>,
    running_live: bool,
}

#[derive(Default)]
struct MetricsAcc {
    calls: i64,
    errors: i64,
    running: i64,
    cancelled: i64,
    unknown_calls: i64,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
    cost: f64,
    cost_usd: f64,
    cost_cny: f64,
    total_dur_ms: i64,
    speed_out: i64,
    speed_dur: i64,
    decode_out: i64,
    decode_dur: i64,
    ttft_sum: i64,
    ttft_cnt: i64,
    intervals: Vec<(i64, i64)>,
    spark_items: Vec<(i64, i64, f64)>,
}

impl MetricsAcc {
    fn push(&mut self, r: &RawRow, collect_spark: bool) {
        use crate::types::decode_ms_of;
        self.calls += 1;
        if r.running_live {
            self.running += 1;
        } else if r.status == "error" {
            self.errors += 1;
        } else if r.status == "cancelled" || r.status == "running" {
            // 陈旧 running（超过 6 小时且非 benchmark）按未收尾计入取消侧，不冒充运行中。
            self.cancelled += 1;
        }
        if (r.status == "completed" && r.error_code.as_deref() == Some("tokens_unknown"))
            || r.error_message.as_deref() == Some("Token 用量未知")
        {
            self.unknown_calls += 1;
        }
        self.input += r.input;
        self.output += r.output;
        self.cache_read += r.cache_read;
        self.cache_write += r.cache_write;
        self.reasoning += r.reasoning;
        self.cost += r.cost;
        self.cost_usd += r.cost_usd;
        self.cost_cny += r.cost_cny;
        if let Some(d) = r.duration_ms {
            if d > 0 {
                self.total_dur_ms += d;
            }
        }
        if r.status == "completed" {
            if let Some(t) = r.ttft_ms {
                if t >= 0 {
                    self.ttft_sum += t;
                    self.ttft_cnt += 1;
                }
            }
            if let Some(d) = r.duration_ms {
                if d > 0 {
                    self.speed_out += r.output;
                    self.speed_dur += d;
                    self.intervals.push((r.started_at, r.started_at + d));
                    if collect_spark {
                        self.spark_items
                            .push((r.started_at, r.started_at + d, r.output as f64 / (d as f64 / 1000.0)));
                    }
                }
            }
            if let Some(dd) = decode_ms_of(r.duration_ms, r.ttft_ms, r.output) {
                self.decode_out += r.output;
                self.decode_dur += dd;
            }
        }
    }

    fn finish_model(&mut self, model_id: String) -> OthersModelStats {
        use crate::types::weighted_tokens_per_sec;
        let active_ms = union_active_ms(&mut self.intervals);
        OthersModelStats {
            model_id,
            calls: self.calls,
            errors: self.errors,
            running: self.running,
            cancelled: self.cancelled,
            unknown_calls: self.unknown_calls,
            input_tokens: self.input,
            output_tokens: self.output,
            cache_read_tokens: self.cache_read,
            cache_create_tokens: self.cache_write,
            cost_usd: self.cost_usd,
            cost_cny: self.cost_cny,
            total_duration_ms: self.total_dur_ms,
            flow_active_ms: active_ms,
            concurrency: if active_ms > 0 {
                Some(self.speed_dur as f64 / active_ms as f64)
            } else {
                None
            },
            avg_ttft_ms: if self.ttft_cnt > 0 {
                Some((self.ttft_sum as f64 / self.ttft_cnt as f64).round() as i64)
            } else {
                None
            },
            ttft_sum_ms: self.ttft_sum,
            ttft_count: self.ttft_cnt,
            tokens_per_sec: weighted_tokens_per_sec(self.speed_out, Some(self.speed_dur)),
            decode_tokens_per_sec: weighted_tokens_per_sec(self.decode_out, Some(self.decode_dur)),
            flow_tokens_per_sec: weighted_tokens_per_sec(self.speed_out, Some(active_ms)),
        }
    }
}

fn provider_filter_allows(providers: &[String], provider_id: &str) -> bool {
    providers.iter().any(|p| {
        if let Some(rest) = p.strip_prefix("ot:") {
            rest.eq_ignore_ascii_case(provider_id)
        } else if p.contains(':') {
            false
        } else {
            p.eq_ignore_ascii_case(provider_id)
        }
    })
}

/// 方案 03 核心查询：把 Others 外部调用按「SayIt 智能助手会话 + 静默 >5 分钟自然波次」聚合，
/// 支持应用芯片、仅失败、搜索、模型/供应商下钻、列头排序与分页，并返回近 60 分钟 M2 脉冲刻度带。
pub fn query_others_bursts(
    conn: &Connection,
    range: &crate::types::Range,
    page: i64,
    page_size: i64,
    filters: Option<&OthersBurstFilters>,
    pricing_path: &Path,
    scope: DataScope,
) -> rusqlite::Result<OthersBurstsPayload> {
    use crate::types::weighted_tokens_per_sec;
    let cfg = crate::pricing::load(pricing_path);
    let rate = cfg.usd_cny_rate;
    let now = now_ms();
    let f = filters.cloned().unwrap_or_default();

    // 预加载 SayIt 智能助手会话涉及的工具名（用于清洗重复的模板标题）
    let mut sess_tools: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(mut ts) = conn.prepare(
        "SELECT session_id, tool_name FROM others_tool_usage
         WHERE session_id LIKE 'sayit:%' OR session_id LIKE 'bench:%'
         GROUP BY session_id, tool_name
         ORDER BY COUNT(*) DESC, tool_name ASC",
    ) {
        if let Ok(mut tr) = ts.query([]) {
            while let Ok(Some(r)) = tr.next() {
                let sid: String = r.get(0).unwrap_or_default();
                let name: String = r.get(1).unwrap_or_default();
                if !sid.is_empty() && !name.is_empty() {
                    sess_tools.entry(sid).or_default().push(name);
                }
            }
        }
    }

    let mut sql = String::from(
        "SELECT COALESCE(s.directory, ''), m.session_id, s.title, m.model_id, m.provider_id,
                m.status, m.started_at,
                CASE WHEN m.status = 'running'
                     THEN MAX(m.started_at, COALESCE(s.time_updated, m.started_at))
                     ELSE COALESCE(m.completed_at, m.started_at + COALESCE(m.duration_ms, 0))
                END,
                m.duration_ms, m.time_to_first_token_ms,
                m.input_tokens, m.output_tokens, m.cache_read_input_tokens,
                m.cache_creation_input_tokens, COALESCE(m.reasoning_tokens, 0),
                m.error_message, m.error_code
         FROM others_model_usage m
         LEFT JOIN others_session s ON s.id = m.session_id",
    );
    let mut conds: Vec<String> = Vec::new();
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(from) = range.from {
        conds.push("m.started_at >= ?".to_string());
        vals.push(rusqlite::types::Value::Integer(from));
    }
    if let Some(to) = range.to {
        conds.push("m.started_at <= ?".to_string());
        vals.push(rusqlite::types::Value::Integer(to));
    }
    if let Some(c) = scope_predicate(scope, "m.session_id") {
        conds.push(c);
    }
    if !conds.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conds.join(" AND "));
    }
    sql.push_str(" ORDER BY m.started_at ASC, m.id ASC");

    let exact_models: Option<Vec<String>> = f
        .models
        .as_ref()
        .filter(|v| !v.is_empty())
        .map(|v| v.iter().map(|s| s.to_lowercase()).collect());
    let fuzzy_model: Option<String> = f
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let providers_filter: Option<&Vec<String>> = f.providers.as_ref().filter(|v| !v.is_empty());

    let mut stmt = conn.prepare(&sql)?;
    let mut rows_q = stmt.query(rusqlite::params_from_iter(vals.iter()))?;

    let mut raw_rows: Vec<RawRow> = Vec::new();
    let mut total_calls = 0i64;
    let mut total_errors = 0i64;
    let mut last_call_at: Option<i64> = None;
    let mut last_client: Option<String> = None;

    // 汇总各调用方（在 client 芯片筛选之前，保证芯片上的真实计数不随选中项归零）
    struct ClientAcc {
        acc: MetricsAcc,
        by_model: HashMap<String, MetricsAcc>,
        last_call_at: Option<i64>,
    }
    let mut client_accs: HashMap<String, ClientAcc> = HashMap::new();

    while let Some(r) = rows_q.next()? {
        let raw_client: String = r.get(0)?;
        let session_id: String = r.get(1)?;
        let session_title: Option<String> = r.get(2)?;
        let model: String = r.get(3)?;
        let provider_id: String = r.get(4)?;
        let status: String = r.get(5)?;
        let started_at: i64 = r.get(6)?;
        let ended_at: i64 = r.get(7)?;
        let duration_ms: Option<i64> = r.get(8)?;
        let ttft_ms: Option<i64> = r.get(9)?;
        let input: i64 = r.get(10)?;
        let output: i64 = r.get(11)?;
        let cache_read: i64 = r.get(12)?;
        let cache_write: i64 = r.get(13)?;
        let reasoning: i64 = r.get(14)?;
        let error_message: Option<String> = r.get(15)?;
        let error_code: Option<String> = r.get(16)?;

        // 下钻模型/供应商过滤（在聚合前过滤，让指标严格对齐下钻条件）
        if let Some(ref ms) = exact_models {
            let ml = model.to_lowercase();
            if !ms.iter().any(|x| x == &ml) {
                continue;
            }
        } else if let Some(ref fm) = fuzzy_model {
            if !model.to_lowercase().contains(fm) {
                continue;
            }
        }
        if let Some(ps) = providers_filter {
            if !provider_filter_allows(ps, &provider_id) {
                continue;
            }
        }

        let entry_currency = cfg.models.get(&model).and_then(|e| e.currency.clone());
        let cost = if status == "completed" {
            cfg.row_cost_for_calls(&model, started_at, input, output, cache_read, cache_write, 1)
                .cost
        } else {
            0.0
        };
        let is_cny = crate::pricing::is_cny_currency(entry_currency.as_deref());
        let cost_usd = if is_cny { 0.0 } else { cost };
        let cost_cny = if is_cny { cost * rate } else { 0.0 };
        let client = if raw_client.is_empty() {
            "Others".to_string()
        } else {
            raw_client
        };

        total_calls += 1;
        if status == "error" {
            total_errors += 1;
        }
        if last_call_at.map_or(true, |cur| ended_at >= cur) {
            last_call_at = Some(ended_at);
            last_client = Some(client.clone());
        }

        let running_live = status == "running"
            && (session_id.starts_with("bench:")
                || started_at >= now.saturating_sub(RUNNING_FRESH_MS));
        let row = RawRow {
            client: client.clone(),
            session_id,
            session_title,
            model: model.clone(),
            status,
            started_at,
            ended_at,
            duration_ms,
            ttft_ms,
            input,
            output,
            cache_read,
            cache_write,
            reasoning,
            cost,
            cost_usd,
            cost_cny,
            error_code,
            error_message,
            running_live,
        };

        let ca = client_accs.entry(client).or_insert_with(|| ClientAcc {
            acc: MetricsAcc::default(),
            by_model: HashMap::new(),
            last_call_at: None,
        });
        ca.acc.push(&row, false);
        ca.by_model.entry(model).or_default().push(&row, false);
        ca.last_call_at = Some(ca.last_call_at.map_or(ended_at, |cur| cur.max(ended_at)));
        raw_rows.push(row);
    }

    let (ticks_60m, client_ticks_map) = query_ticks_60m(conn, now, scope);

    // 产出各调用方汇总（用于筛选芯片与 F1 跨应用对比小弹窗）
    let mut clients: Vec<OthersClientSummary> = client_accs
        .into_iter()
        .map(|(client, mut ca)| {
            let mut models: Vec<OthersModelStats> = ca
                .by_model
                .into_iter()
                .map(|(mid, mut ma)| ma.finish_model(mid))
                .collect();
            models.sort_by(|a, b| {
                (b.input_tokens + b.output_tokens)
                    .cmp(&(a.input_tokens + a.output_tokens))
                    .then_with(|| a.model_id.cmp(&b.model_id))
            });
            let primary_currency = models
                .first()
                .and_then(|m| cfg.models.get(&m.model_id).and_then(|e| e.currency.clone()));
            let active_ms = union_active_ms(&mut ca.acc.intervals);
            let ticks = client_ticks_map.get(&client).copied().unwrap_or([0; 12]);
            OthersClientSummary {
                client,
                calls: ca.acc.calls,
                errors: ca.acc.errors,
                running: ca.acc.running,
                cancelled: ca.acc.cancelled,
                unknown_calls: ca.acc.unknown_calls,
                input_tokens: ca.acc.input,
                output_tokens: ca.acc.output,
                cache_read_tokens: ca.acc.cache_read,
                cache_create_tokens: ca.acc.cache_write,
                cost_usd: ca.acc.cost_usd,
                cost_cny: ca.acc.cost_cny,
                total_duration_ms: ca.acc.total_dur_ms,
                flow_active_ms: active_ms,
                concurrency: if active_ms > 0 {
                    Some(ca.acc.speed_dur as f64 / active_ms as f64)
                } else {
                    None
                },
                avg_ttft_ms: if ca.acc.ttft_cnt > 0 {
                    Some((ca.acc.ttft_sum as f64 / ca.acc.ttft_cnt as f64).round() as i64)
                } else {
                    None
                },
                ttft_sum_ms: ca.acc.ttft_sum,
                ttft_count: ca.acc.ttft_cnt,
                tokens_per_sec: weighted_tokens_per_sec(ca.acc.speed_out, Some(ca.acc.speed_dur)),
                decode_tokens_per_sec: weighted_tokens_per_sec(
                    ca.acc.decode_out,
                    Some(ca.acc.decode_dur),
                ),
                flow_tokens_per_sec: weighted_tokens_per_sec(ca.acc.speed_out, Some(active_ms)),
                primary_currency,
                last_call_at: ca.last_call_at,
                ticks_60m: ticks,
                models,
            }
        })
        .collect();
    clients.sort_by(|a, b| {
        client_rank(&a.client)
            .cmp(&client_rank(&b.client))
            .then_with(|| a.client.cmp(&b.client))
    });

    // 把原始行组装为自然波次 / 智能助手会话
    struct BurstBuilder {
        client: String,
        kind: &'static str,
        session_id: Option<String>,
        session_title: Option<String>,
        started_at: i64,
        last_started_at: i64,
        ended_at: i64,
        acc: MetricsAcc,
        by_model: HashMap<String, MetricsAcc>,
        error_snippets: Vec<String>,
    }

    let mut sessions_map: HashMap<String, BurstBuilder> = HashMap::new();
    let mut open_bursts: HashMap<String, BurstBuilder> = HashMap::new();
    let mut finished_builders: Vec<BurstBuilder> = Vec::new();

    for row in raw_rows {
        // 客户端芯片筛选：在分组阶段可直接跳过不匹配客户端
        if let Some(ref c) = f.client {
            if !c.is_empty() && !row.client.eq_ignore_ascii_case(c) {
                continue;
            }
        }
        if is_others_session_id(&row.session_id) {
            let b = sessions_map
                .entry(row.session_id.clone())
                .or_insert_with(|| BurstBuilder {
                    client: row.client.clone(),
                    kind: "session",
                    session_id: Some(row.session_id.clone()),
                    session_title: row.session_title.clone(),
                    started_at: row.started_at,
                    last_started_at: row.started_at,
                    ended_at: row.ended_at,
                    acc: MetricsAcc::default(),
                    by_model: HashMap::new(),
                    error_snippets: Vec::new(),
                });
            b.started_at = b.started_at.min(row.started_at);
            b.last_started_at = b.last_started_at.max(row.started_at);
            b.ended_at = b.ended_at.max(row.ended_at);
            b.acc.push(&row, true);
            b.by_model.entry(row.model.clone()).or_default().push(&row, false);
            if let Some(em) = row.error_message {
                if b.error_snippets.len() < 3 {
                    b.error_snippets.push(em);
                }
            }
        } else {
            let need_split = open_bursts.get(&row.client).is_some_and(|cur| {
                row.started_at - cur.ended_at > BURST_GAP_MS
                    || row.started_at - cur.started_at > MAX_BURST_SPAN_MS
                    || cur.acc.calls as usize >= MAX_BURST_CALLS
            });
            if need_split {
                if let Some(prev) = open_bursts.remove(&row.client) {
                    finished_builders.push(prev);
                }
            }
            let b = open_bursts
                .entry(row.client.clone())
                .or_insert_with(|| BurstBuilder {
                    client: row.client.clone(),
                    kind: "burst",
                    session_id: None,
                    session_title: None,
                    started_at: row.started_at,
                    last_started_at: row.started_at,
                    ended_at: row.ended_at,
                    acc: MetricsAcc::default(),
                    by_model: HashMap::new(),
                    error_snippets: Vec::new(),
                });
            b.last_started_at = b.last_started_at.max(row.started_at);
            b.ended_at = b.ended_at.max(row.ended_at);
            b.acc.push(&row, true);
            b.by_model.entry(row.model.clone()).or_default().push(&row, false);
            if let Some(em) = row.error_message {
                if b.error_snippets.len() < 3 {
                    b.error_snippets.push(em);
                }
            }
        }
    }
    finished_builders.extend(open_bursts.into_values());
    finished_builders.extend(sessions_map.into_values());

    let search_q = f
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let errors_only = f.errors_only.unwrap_or(false);

    struct BuiltBurst {
        burst: OthersBurst,
        spark_items: Vec<(i64, i64, f64)>,
    }

    let mut built: Vec<BuiltBurst> = Vec::with_capacity(finished_builders.len());
    for mut b in finished_builders {
        if errors_only && b.acc.errors == 0 {
            continue;
        }
        let is_bench_session = b
            .session_id
            .as_deref()
            .is_some_and(|sid| sid.starts_with("bench:"));
        let title = if b.kind == "session" {
            if is_bench_session {
                clean_bench_session_title(b.session_title.as_deref())
            } else {
                let t_list = b
                    .session_id
                    .as_deref()
                    .and_then(|sid| sess_tools.get(sid))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                clean_sayit_session_title(b.session_title.as_deref(), t_list)
            }
        } else {
            default_burst_title(&b.client, b.acc.calls)
        };

        let mut models: Vec<OthersModelStats> = b
            .by_model
            .into_iter()
            .map(|(mid, mut ma)| ma.finish_model(mid))
            .collect();
        models.sort_by(|a, c| {
            (c.input_tokens + c.output_tokens)
                .cmp(&(a.input_tokens + a.output_tokens))
                .then_with(|| a.model_id.cmp(&c.model_id))
        });

        if let Some(ref q) = search_q {
            let matched = b.client.to_lowercase().contains(q)
                || title.to_lowercase().contains(q)
                || models.iter().any(|m| m.model_id.to_lowercase().contains(q))
                || b.error_snippets.iter().any(|e| e.to_lowercase().contains(q));
            if !matched {
                continue;
            }
        }

        let primary_model = models
            .first()
            .map(|m| m.model_id.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let currency = cfg
            .models
            .get(&primary_model)
            .and_then(|e| e.currency.clone());
        let active_ms = union_active_ms(&mut b.acc.intervals);
        let prompt_total = b.acc.input + b.acc.cache_write.max(0);
        let hit = if prompt_total > 0 {
            Some(((b.acc.cache_read as f64 / prompt_total as f64) * 100.0).clamp(0.0, 100.0))
        } else {
            None
        };
        let id = match &b.session_id {
            Some(sid) => format!("sess:{sid}"),
            None => format!("burst:{}:{}:{}", b.client, b.started_at, b.last_started_at),
        };
        let benchmark = is_bench_session;
        let burst = OthersBurst {
            id,
            client: b.client,
            benchmark,
            kind: b.kind.to_string(),
            session_id: b.session_id,
            title,
            started_at: b.started_at,
            last_started_at: b.last_started_at,
            ended_at: b.ended_at,
            calls: b.acc.calls,
            errors: b.acc.errors,
            running: b.acc.running,
            cancelled: b.acc.cancelled,
            unknown_calls: b.acc.unknown_calls,
            input_tokens: b.acc.input,
            output_tokens: b.acc.output,
            cache_read_tokens: b.acc.cache_read,
            cache_create_tokens: b.acc.cache_write,
            reasoning_tokens: b.acc.reasoning,
            cost: b.acc.cost,
            cost_usd: b.acc.cost_usd,
            cost_cny: b.acc.cost_cny,
            currency,
            total_duration_ms: b.acc.total_dur_ms,
            flow_active_ms: active_ms,
            concurrency: if active_ms > 0 {
                Some(b.acc.speed_dur as f64 / active_ms as f64)
            } else {
                None
            },
            avg_ttft_ms: if b.acc.ttft_cnt > 0 {
                Some((b.acc.ttft_sum as f64 / b.acc.ttft_cnt as f64).round() as i64)
            } else {
                None
            },
            ttft_sum_ms: b.acc.ttft_sum,
            ttft_count: b.acc.ttft_cnt,
            tokens_per_sec: weighted_tokens_per_sec(b.acc.speed_out, Some(b.acc.speed_dur)),
            decode_tokens_per_sec: weighted_tokens_per_sec(
                b.acc.decode_out,
                Some(b.acc.decode_dur),
            ),
            flow_tokens_per_sec: weighted_tokens_per_sec(b.acc.speed_out, Some(active_ms)),
            cache_hit_rate: hit,
            primary_model,
            models,
            sparkline: Vec::new(),
        };
        built.push(BuiltBurst {
            burst,
            spark_items: b.acc.spark_items,
        });
    }

    let total_running: i64 = built.iter().map(|x| x.burst.running).sum();
    let filtered_calls: i64 = built.iter().map(|x| x.burst.calls).sum();
    let filtered_tokens: i64 = built
        .iter()
        .map(|x| x.burst.input_tokens + x.burst.output_tokens)
        .sum();
    let filtered_errors: i64 = built.iter().map(|x| x.burst.errors).sum();

    // 列头排序（缺省按 ended_at 倒序；可空指标空值永远置底；默认运行中置顶）
    let sort_key = f.sort.as_deref().unwrap_or("updated");
    let asc = f.sort_dir.as_deref() == Some("asc");
    let cmp_opt_f64 = |a: Option<f64>, b: Option<f64>| -> std::cmp::Ordering {
        match (a, b) {
            (Some(x), Some(y)) => {
                let ord = x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
                if asc { ord } else { ord.reverse() }
            }
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
    };
    let cmp_i64 = |a: i64, b: i64| if asc { a.cmp(&b) } else { b.cmp(&a) };
    let cmp_f64 = |a: f64, b: f64| {
        let ord = a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal);
        if asc { ord } else { ord.reverse() }
    };

    built.sort_by(|x, y| {
        let a = &x.burst;
        let b = &y.burst;
        if sort_key == "updated" {
            let ar = a.running > 0;
            let br = b.running > 0;
            if ar != br {
                return if ar {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
            }
        }
        let primary = match sort_key {
            "started" => cmp_i64(a.started_at, b.started_at),
            "calls" => cmp_i64(a.calls, b.calls),
            "errors" => cmp_opt_f64(
                (a.errors > 0).then_some(a.errors as f64),
                (b.errors > 0).then_some(b.errors as f64),
            ),
            "tokens" => cmp_i64(
                a.input_tokens + a.output_tokens,
                b.input_tokens + b.output_tokens,
            ),
            "ttft" => cmp_opt_f64(
                a.avg_ttft_ms.map(|v| v as f64),
                b.avg_ttft_ms.map(|v| v as f64),
            ),
            "hit" => cmp_opt_f64(a.cache_hit_rate, b.cache_hit_rate),
            "speed" => cmp_opt_f64(
                (a.unknown_calls < a.calls && a.running < a.calls)
                    .then_some(a.tokens_per_sec)
                    .flatten(),
                (b.unknown_calls < b.calls && b.running < b.calls)
                    .then_some(b.tokens_per_sec)
                    .flatten(),
            ),
            "flow" => cmp_opt_f64(
                (a.unknown_calls < a.calls && a.running < a.calls)
                    .then_some(a.flow_tokens_per_sec)
                    .flatten(),
                (b.unknown_calls < b.calls && b.running < b.calls)
                    .then_some(b.flow_tokens_per_sec)
                    .flatten(),
            ),
            "cost" => cmp_f64(a.cost, b.cost),
            _ => b.ended_at.cmp(&a.ended_at),
        };
        primary.then_with(|| b.ended_at.cmp(&a.ended_at))
    });

    let total = built.len() as i64;
    let p = page.max(1);
    let ps = page_size.clamp(1, 100);
    let start = ((p - 1) * ps) as usize;
    let bursts: Vec<OthersBurst> = built
        .into_iter()
        .skip(start)
        .take(ps as usize)
        .map(|mut item| {
            item.burst.sparkline = compute_flow_sparkline(&item.spark_items, 44);
            item.burst
        })
        .collect();

    Ok(OthersBurstsPayload {
        bursts,
        total,
        page: p,
        page_size: ps,
        total_calls,
        total_errors,
        filtered_calls,
        filtered_tokens,
        filtered_errors,
        running: total_running,
        last_call_at,
        last_client,
        ticks_60m,
        clients,
    })
}

/// 展开单个波次或 SayIt 智能助手会话内的逐条调用（按时间正序，含工具汇总）。
pub fn query_others_burst_calls(
    conn: &Connection,
    _range: &crate::types::Range,
    client: &str,
    session_id: Option<&str>,
    from_ms: i64,
    to_ms: i64,
    pricing_path: &Path,
    scope: DataScope,
) -> rusqlite::Result<Vec<OthersCall>> {
    use crate::types::{decode_ms_of, weighted_tokens_per_sec, StepToolSummary};
    let cfg = crate::pricing::load(pricing_path);
    // from_ms..=to_ms 已由 get_others_bursts 精确界定，不再对滚动 24h 窗口二次截断
    let eff_from = from_ms;
    let eff_to = to_ms;

    let scope_and = scope_predicate(scope, "m.session_id")
        .map(|c| format!(" AND ({c})"))
        .unwrap_or_default();
    let (sql, vals): (String, Vec<rusqlite::types::Value>) = if let Some(sid) = session_id {
        (
            format!(
                "SELECT m.id, COALESCE(s.directory, ''), m.session_id, m.model_id, m.status,
                        m.started_at, m.completed_at, m.duration_ms, m.time_to_first_token_ms,
                        m.input_tokens, m.output_tokens, m.cache_read_input_tokens,
                        m.cache_creation_input_tokens, COALESCE(m.reasoning_tokens, 0),
                        m.error_type, m.error_code, m.error_message
                 FROM others_model_usage m
                 LEFT JOIN others_session s ON s.id = m.session_id
                 WHERE m.session_id = ?1 AND m.started_at >= ?2 AND m.started_at <= ?3{scope_and}
                 ORDER BY m.started_at ASC, m.id ASC
                 LIMIT 500"
            ),
            vec![
                rusqlite::types::Value::Text(sid.to_string()),
                rusqlite::types::Value::Integer(eff_from),
                rusqlite::types::Value::Integer(eff_to),
            ],
        )
    } else {
        (
            format!(
                "SELECT m.id, COALESCE(s.directory, ''), m.session_id, m.model_id, m.status,
                        m.started_at, m.completed_at, m.duration_ms, m.time_to_first_token_ms,
                        m.input_tokens, m.output_tokens, m.cache_read_input_tokens,
                        m.cache_creation_input_tokens, COALESCE(m.reasoning_tokens, 0),
                        m.error_type, m.error_code, m.error_message
                 FROM others_model_usage m
                 LEFT JOIN others_session s ON s.id = m.session_id
                 WHERE COALESCE(s.directory, '') = ?1
                   AND m.session_id NOT LIKE 'sayit:%'
                   AND m.session_id NOT LIKE 'bench:%'{scope_and}
                   AND m.started_at >= ?2 AND m.started_at <= ?3
                 ORDER BY m.started_at ASC, m.id ASC
                 LIMIT 500"
            ),
            vec![
                rusqlite::types::Value::Text(client.to_string()),
                rusqlite::types::Value::Integer(eff_from),
                rusqlite::types::Value::Integer(eff_to),
            ],
        )
    };

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(vals.iter()))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        let row_client: String = r.get(1)?;
        let sid: String = r.get(2)?;
        let model: String = r.get(3)?;
        let status: String = r.get(4)?;
        let started_at: i64 = r.get(5)?;
        let completed_at: Option<i64> = r.get(6)?;
        let duration: Option<i64> = r.get(7)?;
        let ttft: Option<i64> = r.get(8)?;
        let input: i64 = r.get(9)?;
        let output: i64 = r.get(10)?;
        let cache_read: i64 = r.get(11)?;
        let cache_write: i64 = r.get(12)?;
        let reasoning: i64 = r.get(13)?;
        let error_type: Option<String> = r.get(14)?;
        let error_code: Option<String> = r.get(15)?;
        let error_message: Option<String> = r.get(16)?;
        let entry_currency = cfg.models.get(&model).and_then(|e| e.currency.clone());
        let cost = if status == "completed" {
            cfg.row_cost_for_calls(&model, started_at, input, output, cache_read, cache_write, 1)
                .cost
        } else {
            0.0
        };
        let cny_usd = if crate::pricing::is_cny_currency(entry_currency.as_deref()) {
            cost
        } else {
            0.0
        };
        let prompt_total = input + cache_write.max(0);
        let hit = if prompt_total > 0 {
            Some(((cache_read as f64 / prompt_total as f64) * 100.0).clamp(0.0, 100.0))
        } else {
            None
        };
        let benchmark = sid.starts_with("bench:");
        let tokens_unknown = (status == "completed"
            && error_code.as_deref() == Some("tokens_unknown"))
            || error_message.as_deref() == Some("Token 用量未知");
        out.push(OthersCall {
            id,
            client: if row_client.is_empty() {
                client.to_string()
            } else {
                row_client
            },
            benchmark,
            tokens_unknown,
            session_id: sid,
            started_at,
            completed_at,
            duration_ms: duration,
            ttft_ms: ttft,
            model,
            status,
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            cache_create_tokens: cache_write,
            reasoning_tokens: reasoning,
            cost,
            cost_usd: cost - cny_usd,
            cost_cny: cny_usd * cfg.usd_cny_rate,
            currency: entry_currency,
            tokens_per_sec: weighted_tokens_per_sec(output, duration),
            decode_tokens_per_sec: weighted_tokens_per_sec(
                output,
                decode_ms_of(duration, ttft, output),
            ),
            cache_hit_rate: hit,
            error_type,
            error_code,
            error_message,
            tools: Vec::new(),
        });
    }

    // 若为 SayIt 智能助手会话，按时间窗口把工具调用挂回对应步骤（与主表一致）
    if let Some(sid) = session_id {
        if !out.is_empty() {
            if let Ok(mut tstmt) = conn.prepare(
                "SELECT tool_name, status, started_at, duration_ms
                 FROM others_tool_usage WHERE session_id = ?1 ORDER BY started_at ASC",
            ) {
                if let Ok(mut trows) = tstmt.query(params![sid]) {
                    let mut per_step: Vec<HashMap<String, StepToolSummary>> =
                        vec![HashMap::new(); out.len()];
                    while let Ok(Some(tr)) = trows.next() {
                        let name: String = tr.get(0).unwrap_or_default();
                        let st: String = tr.get(1).unwrap_or_default();
                        let ts: i64 = tr.get(2).unwrap_or(0);
                        let dur: Option<i64> = tr.get(3).ok().flatten();
                        // 归入最后一个 started_at <= ts 的步骤
                        let idx = out
                            .iter()
                            .rposition(|c| c.started_at <= ts)
                            .unwrap_or(0);
                        let entry = per_step[idx].entry(name.clone()).or_insert(StepToolSummary {
                            name,
                            count: 0,
                            errors: 0,
                            cancelled: 0,
                            max_ms: None,
                        });
                        entry.count += 1;
                        if st == "error" {
                            entry.errors += 1;
                        } else if st == "cancelled" {
                            entry.cancelled += 1;
                        }
                        if let Some(d) = dur {
                            entry.max_ms = Some(entry.max_ms.map_or(d, |cur| cur.max(d)));
                        }
                    }
                    for (call, map) in out.iter_mut().zip(per_step.into_iter()) {
                        let mut v: Vec<StepToolSummary> = map.into_values().collect();
                        v.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
                        call.tools = v;
                    }
                }
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("others-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn indexes_seed_usage_and_sayit_sessions() {
        let dir = temp_dir("index");
        let index = dir.join("index.sqlite");
        let usage = dir.join("usage.jsonl");
        let seed = dir.join(SEED_FILE);
        let sayit_root = dir.join("sessions-sayit");
        let sess = sayit_root.join("proj").join("session-abc");
        fs::create_dir_all(&sess).unwrap();

        // seed：两条 GameHot 历史（相距 3 秒，应归为 1 个自然波次）
        fs::write(
            &seed,
            [
                r#"{"id":"seed:gh:1","client":"gamehot","model":"deepseek-v4.1-flash","provider":"workbuddy","status":"completed","started_at":1792677457000,"duration_ms":7000,"input_tokens":100,"output_tokens":20,"cache_read_tokens":40,"reasoning_tokens":0}"#,
                r#"{"id":"seed:gh:2","client":"gamehot","model":"deepseek-v4.1-flash","provider":"workbuddy","status":"completed","started_at":1792677460000,"duration_ms":2000,"input_tokens":200,"output_tokens":30,"cache_read_tokens":0,"reasoning_tokens":0}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        // usage.jsonl：sayit key 一行 + local-only 一行（应跳过）+ 尾半行（留待下次）
        let usage_line = r#"{"at":1797884219.0,"model":"deepseek-v4.1-flash","stream":true,"outcome":"completed","elapsed_ms":1000,"ttft_ms":400,"prompt_tokens":300,"completion_tokens":50,"reasoning_tokens":5,"cached_tokens":100,"key":"ee4731cdb5dd"}"#;
        let other_line = r#"{"at":1797884219.0,"model":"deepseek-v4.1-flash","stream":true,"outcome":"completed","elapsed_ms":1000,"ttft_ms":400,"prompt_tokens":999,"completion_tokens":99,"key":"0fddd6ef61c2"}"#;
        let partial = r#"{"at":1797884225.0,"model":"deepseek-v4.1-flash","outcome":"completed","elapsed_ms":500,"prompt_tokens":10,"completion_tokens":2,"cached_tokens":0,"key":"d80e7f299c17""#;
        fs::write(&usage, format!("{usage_line}\n{other_line}\n{partial}")).unwrap();

        // SayIt 智能助手 DSH 会话（v0 事件）
        let frame = [
            r#"{"type":"session","version":0,"id":"session-abc","createdAt":1797883000000,"cwd":"C:\\SayIt"}"#,
            r#"{"type":"session/title","time":1797883001000,"data":{"title":"今天天气怎么样"}}"#,
            r#"{"type":"step/start","time":1797883002000,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"assistant/chunk","time":1797883003000,"data":{"turn":1,"step":1,"chunk":{"type":"text-delta"}}}"#,
            r#"{"type":"assistant/message","time":1797883004000,"data":{"turn":1,"step":1,"message":{"source":{"provider":"workbuddy","model":"deepseek-v4.1-flash"}},"usage":{"inputTokens":10,"outputTokens":5,"cacheReadTokens":40}}}"#,
            r#"{"type":"step/end","time":1797883004000,"data":{"turn":1,"step":1}}"#,
        ]
        .join("\n")
            + "\n";
        fs::write(
            sess.join("session.jsonl.zstd"),
            zstd::stream::encode_all(frame.as_bytes(), 3).unwrap(),
        )
        .unwrap();

        fs::write(
            dir.join("others.json"),
            serde_json::json!({
                "usagePath": usage.to_string_lossy(),
                "sayitSessionsRoot": sayit_root.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let mut idx = OthersIndexer::new(dir.clone(), index.clone());
        let stats = idx.ensure_fresh(true).unwrap();
        // 2 seed + 1 usage + 1 sayit = 4 行
        assert_eq!(stats.requests, 4, "requests={} err={:?}", stats.requests, idx.last_error);
        assert_eq!(stats.sessions, 4, "sessions={}", stats.sessions);

        let conn = Connection::open(&index).unwrap();
        ensure_tables(&conn).unwrap();
        let (input, cache, out, ttft): (i64, i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT input_tokens, cache_read_input_tokens, output_tokens, time_to_first_token_ms
                 FROM others_model_usage WHERE id LIKE 'u:%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((input, cache, out, ttft), (300, 100, 50, Some(400)));

        // 再次刷新：无变化（尾半行不消费）
        let stats2 = idx.force_refresh().unwrap();
        assert_eq!(stats2.requests, 4);
        // 补全尾行后再刷新应新增 1 行（Folia）
        let mut f = fs::OpenOptions::new().append(true).open(&usage).unwrap();
        use std::io::Write;
        writeln!(f, "}}").unwrap();
        let stats3 = idx.force_refresh().unwrap();
        assert_eq!(stats3.requests, 5);

        // 方案 03：自然波次 + 智能助手会话 + 汇总接口验证
        let range = crate::types::Range::default();
        let pricing_path = dir.join("pricing.json");
        let summary = query_others_summary(&conn, &range, DataScope::All).unwrap();
        assert_eq!(summary.total_calls, 5);

        let payload = query_others_bursts(&conn, &range, 1, 20, None, &pricing_path, DataScope::All).unwrap();
        assert_eq!(payload.total_calls, 5);
        // 4 个波次：Folia(1) + SayIt直连(1) + SayIt智能助手会话(1) + GameHot波次(2条合1)
        assert_eq!(payload.total, 4);
        assert_eq!(payload.clients.len(), 3);
        let sayit_sess = payload
            .bursts
            .iter()
            .find(|b| b.kind == "session")
            .expect("sayit session burst");
        assert_eq!(sayit_sess.title, "今天天气怎么样");
        assert_eq!(sayit_sess.calls, 1);

        let gh_burst = payload
            .bursts
            .iter()
            .find(|b| b.client == "GameHot")
            .expect("gamehot burst");
        assert_eq!(gh_burst.calls, 2);
        let gh_calls = query_others_burst_calls(
            &conn,
            &range,
            &gh_burst.client,
            gh_burst.session_id.as_deref(),
            gh_burst.started_at,
            gh_burst.last_started_at,
            &pricing_path,
            DataScope::All,
        )
        .unwrap();
        assert_eq!(gh_calls.len(), 2);

        // 客户端筛选：仅 SayIt 应返回 2 个波次（1 润色 + 1 会话），但 clients 汇总仍保持 3 个应用
        let only_sayit = query_others_bursts(
            &conn,
            &range,
            1,
            20,
            Some(&OthersBurstFilters {
                client: Some("SayIt".into()),
                ..Default::default()
            }),
            &pricing_path,
            DataScope::All,
        )
        .unwrap();
        assert_eq!(only_sayit.total, 2);
        assert_eq!(only_sayit.clients.len(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bench_sessions_aggregate_as_session_and_respect_scope() {
        let dir = temp_dir("bench");
        let index = dir.join("index.sqlite");
        let conn = Connection::open(&index).unwrap();
        ensure_tables(&conn).unwrap();
        conn.execute(
            "INSERT INTO others_session(id,parent_id,directory,title,task_type,agent,time_created,time_updated)
             VALUES('bench:r1:p5-workbuddy',NULL,'WorkBuddy','AI Bench · ep01 · tank · WorkBuddy','interactive','Others',1000,900000)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO others_session(id,parent_id,directory,title,task_type,agent,time_created,time_updated)
             VALUES('bench:r1:p6-doubao',NULL,'豆包工作','AI Bench · ep01 · tank · 豆包工作','interactive','Others',1000,900000)",
            [],
        ).unwrap();
        // 两条跨 10 分钟的 bench 调用仍应聚成一个 session；tokens_unknown 行标记未知
        for (id, sid, started, status, code) in [
            ("bench:r1:p5-workbuddy:mu:1", "bench:r1:p5-workbuddy", 1000i64, "completed", None),
            ("bench:r1:p5-workbuddy:mu:2", "bench:r1:p5-workbuddy", 700000i64, "completed", None),
            ("bench:r1:p6-doubao:mu:1", "bench:r1:p6-doubao", 2000i64, "completed", Some("tokens_unknown")),
        ] {
            conn.execute(
                "INSERT INTO others_model_usage(
                    id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,
                    duration_ms,time_to_first_token_ms,input_tokens,output_tokens,reasoning_tokens,
                    cache_read_input_tokens,cache_creation_input_tokens,retry_count,cancelled_by_user,
                    context_exceeded,error_type,error_code,error_message
                 ) VALUES(?1,?2,1,1,'deepseek-v4.1-flash','workbuddy-relay-openai','Others',?3,?4,?4,1000,100,10,2,0,0,0,0,0,0,NULL,?5,NULL)",
                params![id, sid, status, started, code],
            ).unwrap();
        }
        conn.execute(
            "INSERT INTO others_model_usage(
                id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,
                duration_ms,time_to_first_token_ms,input_tokens,output_tokens,reasoning_tokens,
                cache_read_input_tokens,cache_creation_input_tokens,retry_count,cancelled_by_user,
                context_exceeded,error_type,error_code,error_message
             ) VALUES('bench:r1:p6-doubao:mu:2','bench:r1:p6-doubao',1,2,
                      'person-deepseek-v4-1-flash-261017','doubao-cloud','Others','running',
                      800000,NULL,NULL,NULL,0,0,0,0,0,0,0,0,NULL,NULL,NULL)",
            [],
        )
        .unwrap();
        let range = crate::types::Range::default();
        let pricing_path = dir.join("pricing.json");

        let all = query_others_bursts(&conn, &range, 1, 20, None, &pricing_path, DataScope::All).unwrap();
        assert_eq!(all.bursts.len(), 2);
        let wb = all.bursts.iter().find(|b| b.client == "WorkBuddy").unwrap();
        assert_eq!(wb.kind, "session");
        assert!(wb.benchmark);
        assert_eq!(wb.calls, 2, "10 分钟间隔的 bench 会话不应被切成两个自然波次");
        assert_eq!(wb.title, "AI Bench · ep01 · tank · WorkBuddy");
        let db = all.bursts.iter().find(|b| b.client == "豆包工作").unwrap();
        assert_eq!(db.unknown_calls, 1);
        assert_eq!(db.calls, 2);
        assert_eq!(db.running, 1);
        assert_eq!(all.running, 1);
        assert_eq!(
            all.clients
                .iter()
                .find(|c| c.client == "豆包工作")
                .unwrap()
                .running,
            1
        );
        let summary = query_others_summary(&conn, &range, DataScope::All).unwrap();
        assert_eq!(summary.total_calls, 4);
        assert_eq!(summary.running, 1);
        assert_eq!(all.clients.len(), 2);

        let bench_only = query_others_bursts(&conn, &range, 1, 20, None, &pricing_path, DataScope::Benchmark).unwrap();
        assert_eq!(bench_only.total_calls, 4);
        assert_eq!(bench_only.running, 1);
        let native_only = query_others_bursts(&conn, &range, 1, 20, None, &pricing_path, DataScope::Native).unwrap();
        assert_eq!(native_only.total_calls, 0);

        let calls = query_others_burst_calls(
            &conn, &range, "豆包工作", Some("bench:r1:p6-doubao"), 0, 999999, &pricing_path, DataScope::Benchmark
        ).unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].benchmark);
        assert!(calls[0].tokens_unknown);
        assert_eq!(calls[1].status, "running");
        assert_eq!(calls[1].completed_at, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_rotation_keeps_history_and_backfills_segments() {
        use std::io::Write;
        let dir = temp_dir("rotation");
        let index = dir.join("index.sqlite");
        let usage = dir.join("usage.jsonl");
        let seg_dir = usage_segments_dir(&usage);
        fs::create_dir_all(&seg_dir).unwrap();
        let line = |at: f64, prompt: i64| {
            format!(
                r#"{{"at":{at},"model":"deepseek-v4.1-flash","outcome":"completed","elapsed_ms":1000,"prompt_tokens":{prompt},"completion_tokens":10,"key":"ee4731cdb5dd"}}"#
            ) + "\n"
        };
        let l1 = line(1797884000.0, 100);
        let l2 = line(1797884100.0, 200);
        let l3 = line(1797884200.0, 300);
        let l4 = line(1797884300.0, 400);
        fs::write(&usage, format!("{l1}{l2}")).unwrap();
        fs::write(
            dir.join("others.json"),
            serde_json::json!({
                "usagePath": usage.to_string_lossy(),
                "sayitSessionsRoot": dir.join("sessions-sayit").to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let mut idx = OthersIndexer::new(dir.clone(), index.clone());
        let stats = idx.ensure_fresh(true).unwrap();
        assert_eq!(stats.requests, 2, "err={:?}", idx.last_error);

        // 模拟轮转：旧活动文件（含未读到的 l3）封进归档段，新活动文件从 0 重写。
        // 归档段是多成员 gzip（wb-proxy 分块追加写），这里按两个成员拼出来。
        let sealed = format!("{l1}{l2}{l3}");
        let tail = format!("{l2}{l3}");
        let seg_name = format!("00000000000000000000.1.2.{}.jsonl.gz", sealed.len());
        let mut gz = Vec::new();
        for chunk in [l1.as_str(), tail.as_str()] {
            let mut enc =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(chunk.as_bytes()).unwrap();
            gz.extend(enc.finish().unwrap());
        }
        fs::write(seg_dir.join(&seg_name), gz).unwrap();
        fs::write(&usage, &l4).unwrap();

        let stats = idx.force_refresh().unwrap();
        // 旧 2 行主键不变（覆盖）+ 归档段补 1 行 + 新活动文件 1 行 = 4
        assert_eq!(stats.requests, 4, "err={:?}", idx.last_error);
        let stats = idx.force_refresh().unwrap();
        assert_eq!(stats.requests, 4, "重复刷新应幂等");

        let conn = Connection::open(&index).unwrap();
        let (n, sum): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), SUM(input_tokens) FROM others_model_usage WHERE id LIKE 'u:%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((n, sum), (4, 1000));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn others_bursts_sort_by_flow_handles_concurrency_and_nulls_last() {
        let dir = temp_dir("others_flow_sort");
        let index = dir.join("index.sqlite");
        let pricing_path = dir.join("pricing.json");
        let conn = Connection::open(&index).unwrap();
        ensure_tables(&conn).unwrap();

        let base = 1_800_000_000_000i64;
        for (sid, client) in [
            ("sayit:1", "SayIt"),
            ("folia:1", "Folia"),
            ("gamehot:1", "GameHot"),
        ] {
            conn.execute(
                "INSERT INTO others_session(id, parent_id, directory, title, task_type, agent, time_created, time_updated)
                 VALUES(?1, NULL, ?2, ?2, 'burst', 'Others', ?3, ?3)",
                params![sid, client, base],
            )
            .unwrap();
        }
        // SayIt: 单请求 1000 tok / 10s => 流速 100
        // Folia: 双并发各 800 tok / 10s 重叠 => 总速 80，流速 160
        // GameHot: error_code='tokens_unknown' => 排序时沉底
        let ins = "INSERT INTO others_model_usage(
            id, session_id, turn, step, model_id, provider_id, agent, status, started_at, completed_at,
            duration_ms, time_to_first_token_ms, input_tokens, output_tokens, reasoning_tokens,
            cache_read_input_tokens, cache_creation_input_tokens, retry_count, cancelled_by_user,
            context_exceeded, error_type, error_code, error_message
        ) VALUES(?1, ?2, 1, ?3, 'm1', 'p1', 'Others', 'completed', ?4, ?5, ?6, 100, 100, ?7, 0, 0, 0, 0, 0, 0, NULL, ?8, NULL)";
        conn.execute(ins, params!["o1", "sayit:1", 1i64, base, base + 10_000, 10_000i64, 1000i64, Option::<&str>::None]).unwrap();
        conn.execute(ins, params!["o2", "folia:1", 1i64, base + 20_000, base + 30_000, 10_000i64, 800i64, Option::<&str>::None]).unwrap();
        conn.execute(ins, params!["o3", "folia:1", 2i64, base + 20_000, base + 30_000, 10_000i64, 800i64, Option::<&str>::None]).unwrap();
        conn.execute(ins, params!["o4", "gamehot:1", 1i64, base + 40_000, base + 50_000, 10_000i64, 0i64, Some("tokens_unknown")]).unwrap();

        let range = crate::types::Range {
            from: Some(base - 1_000),
            to: Some(base + 100_000),
        };
        let desc = query_others_bursts(
            &conn,
            &range,
            1,
            20,
            Some(&OthersBurstFilters {
                sort: Some("flow".into()),
                sort_dir: Some("desc".into()),
                ..Default::default()
            }),
            &pricing_path,
            DataScope::All,
        )
        .unwrap();
        let clients_desc: Vec<&str> = desc.bursts.iter().map(|b| b.client.as_str()).collect();
        assert_eq!(clients_desc, vec!["Folia", "SayIt", "GameHot"]);

        let asc = query_others_bursts(
            &conn,
            &range,
            1,
            20,
            Some(&OthersBurstFilters {
                sort: Some("flow".into()),
                sort_dir: Some("asc".into()),
                ..Default::default()
            }),
            &pricing_path,
            DataScope::All,
        )
        .unwrap();
        let clients_asc: Vec<&str> = asc.bursts.iter().map(|b| b.client.as_str()).collect();
        assert_eq!(clients_asc, vec!["SayIt", "Folia", "GameHot"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
