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
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::HashMap;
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

/// 默认 usage 共享路径候选（NAS `/volume2/yuting/wb-usage/usage.jsonl` 硬链接，SSD 卷）。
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

        // 2) NAS usage.jsonl 增量（只收配置里的 key）
        if let Some(path) = cfg.usage_path.clone() {
            if path.exists() {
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

/// NAS wb-proxy usage.jsonl 增量读取：从上次字节 offset 续读，只处理完整行，
/// 只收配置里三把 key 的行。文件变短（被截断/轮转）时清空 `u:` 行从头再来。
fn import_usage(
    conn: &mut Connection,
    path: &Path,
    keys: &HashMap<String, String>,
) -> Result<i64, AppError> {
    let mut file = fs::File::open(path)
        .map_err(|e| AppError::Unavailable(format!("打开 {} 失败: {e}", path.display())))?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut offset: u64 = OthersIndexer::meta_get(conn, "usage_offset")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    if size < offset {
        conn.execute("DELETE FROM others_model_usage WHERE id LIKE 'u:%'", [])?;
        offset = 0;
    }
    if size <= offset {
        return Ok(0);
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| AppError::Unavailable(format!("seek usage 失败: {e}")))?;
    let mut reader = BufReader::new(file);
    let mut pos = offset;
    let mut buf: Vec<u8> = Vec::new();
    let mut added = 0i64;
    let tx = conn.transaction()?;
    let mut stmt = tx.prepare(
        "INSERT OR REPLACE INTO others_model_usage(
            id, session_id, turn, step, model_id, provider_id, agent, status,
            started_at, completed_at, duration_ms, time_to_first_token_ms,
            input_tokens, output_tokens, reasoning_tokens,
            cache_read_input_tokens, cache_creation_input_tokens,
            retry_count, cancelled_by_user, context_exceeded,
            error_type, error_code, error_message
         ) VALUES(?1,?2,1,1,?3,'workbuddy',?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,0,0,0,0,?14,?15,?16)",
    )?;
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| AppError::Unavailable(format!("读取 usage 失败: {e}")))?;
        if n == 0 {
            break;
        }
        if buf.last() != Some(&b'\n') {
            // 尾部半行：留给下次刷新
            break;
        }
        let line_start = pos;
        pos += n as u64;
        let v: Value = match serde_json::from_slice(&buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let key_id = match v.get("key").and_then(Value::as_str) {
            Some(k) => k,
            None => continue,
        };
        let client = match keys.get(key_id) {
            Some(c) => c.as_str(),
            None => continue,
        };
        let at_ms = (v.get("at").and_then(Value::as_f64).unwrap_or(0.0) * 1000.0) as i64;
        if client == "gamehot" && at_ms < GAMEHOT_KEY_EPOCH_MS {
            continue;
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
            format!("u:{line_start}"),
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
        added += 1;
    }
    drop(stmt);
    tx.commit()?;
    OthersIndexer::meta_set(conn, "usage_offset", &pos.to_string())?;
    OthersIndexer::meta_set(conn, "usage_size", &size.to_string())?;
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
// 请求日志「Others 折叠区」：调用方 × 时间桶聚合 + 单桶逐条调用
// ---------------------------------------------------------------------------

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OthersBucket {
    pub client: String,
    pub hour_start: i64,
    pub calls: i64,
    pub errors: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost: f64,
    pub cost_usd: f64,
    pub cost_cny: f64,
    pub currency: Option<String>,
    pub avg_ttft_ms: Option<i64>,
    pub tokens_per_sec: Option<f64>,
    pub decode_tokens_per_sec: Option<f64>,
    pub cache_hit_rate: Option<f64>,
    pub models: Vec<String>,
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OthersCall {
    pub id: String,
    pub client: String,
    pub started_at: i64,
    pub completed_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub ttft_ms: Option<i64>,
    pub model: String,
    pub status: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost: f64,
    pub cost_usd: f64,
    pub cost_cny: f64,
    pub currency: Option<String>,
    pub tokens_per_sec: Option<f64>,
    pub decode_tokens_per_sec: Option<f64>,
    pub cache_hit_rate: Option<f64>,
    pub error_message: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OthersLogPayload {
    pub buckets: Vec<OthersBucket>,
    pub total_calls: i64,
    pub total_cost: f64,
    /// 最近 30 秒内完成的调用数（实时状态：左竖杠 / 标题扫光 / 近 30 秒计数）
    pub recent_calls_30s: i64,
}

fn local_hour_start_ms(ts_ms: i64) -> i64 {
    use chrono::{Local, TimeZone, Timelike};
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .and_then(|dt| dt.with_minute(0)?.with_second(0)?.with_nanosecond(0))
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(ts_ms)
}

struct BucketAcc {
    client: String,
    hour_start: i64,
    calls: i64,
    errors: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    reasoning_tokens: i64,
    cost: f64,
    cny_usd: f64,
    ttft_sum: i64,
    ttft_cnt: i64,
    speed_out: i64,
    speed_dur: i64,
    decode_out: i64,
    decode_dur: i64,
    model_tokens: HashMap<String, i64>,
}

/// Others 请求日志的「调用方 × 时间桶」聚合（仅统计 others_model_usage）。
pub fn query_others_log(
    conn: &Connection,
    range: &crate::types::Range,
    pricing_path: &Path,
) -> rusqlite::Result<OthersLogPayload> {
    use crate::types::{decode_ms_of, weighted_tokens_per_sec};
    let cfg = crate::pricing::load(pricing_path);
    let mut sql = String::from(
        "SELECT COALESCE(s.directory, ''), m.model_id, m.status, m.started_at, m.duration_ms,
                m.time_to_first_token_ms, m.input_tokens, m.output_tokens,
                m.cache_read_input_tokens, m.cache_creation_input_tokens, m.reasoning_tokens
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
    if !conds.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conds.join(" AND "));
    }
    sql.push_str(" ORDER BY m.started_at ASC");

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(vals.iter()))?;
    let mut map: std::collections::BTreeMap<(String, i64), BucketAcc> = std::collections::BTreeMap::new();
    let mut total_calls = 0i64;
    let mut total_cost = 0.0f64;
    while let Some(r) = rows.next()? {
        let client: String = r.get(0)?;
        let model: String = r.get(1)?;
        let status: String = r.get(2)?;
        let started_at: i64 = r.get(3)?;
        let duration: Option<i64> = r.get(4)?;
        let ttft: Option<i64> = r.get(5)?;
        let input: i64 = r.get(6)?;
        let output: i64 = r.get(7)?;
        let cache_read: i64 = r.get(8)?;
        let cache_write: i64 = r.get(9)?;
        let reasoning: i64 = r.get(10)?;
        let entry_currency = cfg.models.get(&model).and_then(|e| e.currency.clone());
        let cost = if status == "completed" {
            cfg.row_cost_for_calls(&model, started_at, input, output, cache_read, cache_write, 1)
                .cost
        } else {
            0.0
        };
        let client = if client.is_empty() { "Others".to_string() } else { client };
        let hour = local_hour_start_ms(started_at);
        let acc = map.entry((client.clone(), hour)).or_insert_with(|| BucketAcc {
            client,
            hour_start: hour,
            calls: 0,
            errors: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            reasoning_tokens: 0,
            cost: 0.0,
            cny_usd: 0.0,
            ttft_sum: 0,
            ttft_cnt: 0,
            speed_out: 0,
            speed_dur: 0,
            decode_out: 0,
            decode_dur: 0,
            model_tokens: HashMap::new(),
        });
        acc.calls += 1;
        if status == "error" {
            acc.errors += 1;
        }
        acc.input_tokens += input;
        acc.output_tokens += output;
        acc.cache_read_tokens += cache_read;
        acc.reasoning_tokens += reasoning;
        acc.cost += cost;
        if crate::pricing::is_cny_currency(entry_currency.as_deref()) {
            acc.cny_usd += cost;
        }
        *acc.model_tokens.entry(model.clone()).or_insert(0) += input + output;
        if let Some(t) = ttft {
            if status == "completed" && t >= 0 {
                acc.ttft_sum += t;
                acc.ttft_cnt += 1;
            }
        }
        if status == "completed" {
            if let Some(d) = duration {
                if d > 0 {
                    acc.speed_out += output;
                    acc.speed_dur += d;
                }
            }
            if let Some(d) = decode_ms_of(duration, ttft, output) {
                acc.decode_out += output;
                acc.decode_dur += d;
            }
        }
        total_calls += 1;
        total_cost += cost;
    }
    let rate = cfg.usd_cny_rate;
    let mut buckets: Vec<OthersBucket> = map
        .into_values()
        .map(|a| {
            let mut models: Vec<(String, i64)> = a.model_tokens.into_iter().collect();
            models.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
            let currency = models
                .first()
                .and_then(|(m, _)| cfg.models.get(m).and_then(|e| e.currency.clone()));
            let hit = if a.input_tokens > 0 {
                Some(((a.cache_read_tokens as f64 / a.input_tokens as f64) * 100.0).clamp(0.0, 100.0))
            } else {
                None
            };
            OthersBucket {
                client: a.client,
                hour_start: a.hour_start,
                calls: a.calls,
                errors: a.errors,
                input_tokens: a.input_tokens,
                output_tokens: a.output_tokens,
                cache_read_tokens: a.cache_read_tokens,
                reasoning_tokens: a.reasoning_tokens,
                cost: a.cost,
                cost_usd: a.cost - a.cny_usd,
                cost_cny: a.cny_usd * rate,
                currency,
                avg_ttft_ms: if a.ttft_cnt > 0 {
                    Some((a.ttft_sum as f64 / a.ttft_cnt as f64).round() as i64)
                } else {
                    None
                },
                tokens_per_sec: weighted_tokens_per_sec(a.speed_out, Some(a.speed_dur)),
                decode_tokens_per_sec: weighted_tokens_per_sec(a.decode_out, Some(a.decode_dur)),
                cache_hit_rate: hit,
                models: models.into_iter().take(4).map(|(m, _)| m).collect(),
            }
        })
        .collect();
    buckets.sort_by(|a, b| b.hour_start.cmp(&a.hour_start).then_with(|| a.client.cmp(&b.client)));
    let recent_calls_30s: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM others_model_usage WHERE COALESCE(completed_at, started_at) >= ?1",
            params![now_ms() - 30_000],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok(OthersLogPayload {
        buckets,
        total_calls,
        total_cost,
        recent_calls_30s,
    })
}

/// 单个「调用方 × 时间桶」内的逐条调用（用于展开下钻）。
pub fn query_others_calls(
    conn: &Connection,
    range: &crate::types::Range,
    client: &str,
    hour_start: i64,
    pricing_path: &Path,
) -> rusqlite::Result<Vec<OthersCall>> {
    use crate::types::{decode_ms_of, weighted_tokens_per_sec};
    let cfg = crate::pricing::load(pricing_path);
    let hour_end = hour_start + 3_600_000;
    let from = range.from.unwrap_or(i64::MIN).max(hour_start);
    let to = range.to.unwrap_or(i64::MAX).min(hour_end);
    let mut stmt = conn.prepare(
        "SELECT m.id, m.model_id, m.status, m.started_at, m.completed_at, m.duration_ms,
                m.time_to_first_token_ms, m.input_tokens, m.output_tokens,
                m.cache_read_input_tokens, m.cache_creation_input_tokens, m.reasoning_tokens,
                m.error_message
         FROM others_model_usage m
         LEFT JOIN others_session s ON s.id = m.session_id
         WHERE COALESCE(s.directory, '') = ?1 AND m.started_at >= ?2 AND m.started_at < ?3
         ORDER BY m.started_at ASC, m.id ASC
         LIMIT 2000",
    )?;
    let mut rows = stmt.query(rusqlite::params![client, from, to])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        let model: String = r.get(1)?;
        let status: String = r.get(2)?;
        let started_at: i64 = r.get(3)?;
        let completed_at: Option<i64> = r.get(4)?;
        let duration: Option<i64> = r.get(5)?;
        let ttft: Option<i64> = r.get(6)?;
        let input: i64 = r.get(7)?;
        let output: i64 = r.get(8)?;
        let cache_read: i64 = r.get(9)?;
        let cache_write: i64 = r.get(10)?;
        let reasoning: i64 = r.get(11)?;
        let error_message: Option<String> = r.get(12)?;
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
        let hit = if input > 0 {
            Some(((cache_read as f64 / input as f64) * 100.0).clamp(0.0, 100.0))
        } else {
            None
        };
        out.push(OthersCall {
            id,
            client: client.to_string(),
            started_at,
            completed_at,
            duration_ms: duration,
            ttft_ms: ttft,
            model,
            status,
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            reasoning_tokens: reasoning,
            cost,
            cost_usd: cost - cny_usd,
            cost_cny: cny_usd * cfg.usd_cny_rate,
            currency: entry_currency,
            tokens_per_sec: weighted_tokens_per_sec(output, duration),
            decode_tokens_per_sec: weighted_tokens_per_sec(output, decode_ms_of(duration, ttft, output)),
            cache_hit_rate: hit,
            error_message,
        });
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

        // seed：两条 GameHot 历史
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
        // usage 行：input=prompt_tokens(含缓存)，cache_read=cached_tokens
        let (input, cache, out, ttft): (i64, i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT input_tokens, cache_read_input_tokens, output_tokens, time_to_first_token_ms
                 FROM others_model_usage WHERE id LIKE 'u:%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((input, cache, out, ttft), (300, 100, 50, Some(400)));

        // SayIt 会话：input = inputTokens + cacheReadTokens = 50
        let (s_input, s_agent): (i64, String) = conn
            .query_row(
                "SELECT input_tokens, agent FROM others_model_usage WHERE session_id LIKE 'sayit:%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(s_input, 50);
        assert_eq!(s_agent, "Others");

        // 再次刷新：无变化（尾半行不消费，offset 停在完整行末尾）
        let stats2 = idx.force_refresh().unwrap();
        assert_eq!(stats2.requests, 4);
        // 补全尾行后再刷新应新增 1 行
        let mut f = fs::OpenOptions::new().append(true).open(&usage).unwrap();
        use std::io::Write;
        writeln!(f, "}}").unwrap();
        let stats3 = idx.force_refresh().unwrap();
        assert_eq!(stats3.requests, 5);

        // 请求日志聚合：调用方 × 小时桶
        let range = crate::types::Range::default();
        let pricing_path = dir.join("pricing.json");
        let payload = query_others_log(&conn, &range, &pricing_path).unwrap();
        assert_eq!(payload.total_calls, 5);
        assert_eq!(
            payload.buckets.iter().filter(|b| b.client == "SayIt").map(|b| b.calls).sum::<i64>(),
            2
        );
        assert!(payload.buckets.iter().any(|b| b.client == "Folia" && b.calls == 1));
        assert_eq!(
            payload.buckets.iter().filter(|b| b.client == "GameHot").map(|b| b.calls).sum::<i64>(),
            2
        );
        let sayit_bucket = payload.buckets.iter().find(|b| b.client == "SayIt").unwrap();
        let calls = query_others_calls(&conn, &range, "SayIt", sayit_bucket.hour_start, &pricing_path).unwrap();
        assert_eq!(calls.len() as i64, sayit_bucket.calls);

        let _ = fs::remove_dir_all(&dir);
    }
}
