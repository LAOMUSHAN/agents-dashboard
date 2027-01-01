//! Game Creator AI / AI Bench 隔离评测遥测索引器。
//!
//! 目标：把 `D:\ai-bench\telemetry` 下各轮隔离评测的调用账本接入 Agents Dashboard：
//! - Dashboard 已原生支持的壳（dsh / claude / zcode / codex / antigravity）写入 `bench_*` 索引表，
//!   由统一查询层与内存分析引擎归入各自原生源；
//! - Dashboard 未原生支持的壳（workbuddy / doubao）写入 `others_*` 外部调用表。
//!
//! 设计约束：
//! - 只在界面可见并触发刷新时按需增量扫描（无后台线程，隐藏到托盘零读盘）；
//! - 以 `D:\ai-bench\telemetry` 的 proxy JSONL + summary/meta 为唯一账本，不直接扫隔离账号目录
//!   （隔离账号每轮会被清空历史会话且 ACL 拒绝跨账号读取）；
//! - 每次全量重建只清理 `bench:*` 行，绝不触碰 SayIt / Folia / GameHot 等既有 Others 行。

use crate::error::AppError;
use crate::sources::SourceId;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_ROOT: &str = r"D:\ai-bench\telemetry";
const BENCH_SESSION_PREFIX: &str = "bench:";
/// 槽位 proxy 最近 20 分钟内有写入，视为该 benchmark 槽位仍在运行。
/// 20 分钟覆盖 manifest 中 900s 的空闲上限，同时排除历史未收尾目录。
const ACTIVE_SLOT_WINDOW_MS: i64 = 20 * 60 * 1000;
/// manifest.started_at 与真实进程创建时间的最大允许偏差（启动脚本约 1s 内拉起外壳）。
const PROCESS_START_MATCH_MS: i64 = 15 * 1000;
/// 索引口径版本：改动 input_tokens 等统一表语义时递增，强制旧库重建一次。
const BENCH_INDEX_VERSION: u32 = 3;

#[derive(Debug, Clone)]
pub struct BenchIndexStats {
    pub available: bool,
    pub runs: i64,
    pub sessions: i64,
    pub requests: i64,
    pub indexed_at: i64,
    pub last_error: Option<String>,
}

impl BenchIndexStats {
    pub fn error(message: String) -> Self {
        BenchIndexStats {
            available: false,
            runs: 0,
            sessions: 0,
            requests: 0,
            indexed_at: 0,
            last_error: Some(message),
        }
    }
}

/// 正在运行的 benchmark 槽位（原生五壳 + 无 proxy 的云槽位）。
#[derive(Debug, Clone)]
pub struct BenchLiveSlot {
    pub session_id: String,
    pub target_source: String,
    pub harness: String,
    pub client_name: String,
    pub started_at: i64,
    pub last_activity_at: i64,
    /// 由真实进程锚定的槽位（无 proxy，如豆包）；进程退出后强制重解析，避免陈旧运行态残留。
    pub process_anchored: bool,
}

/// AI Bench 进行中运行态快照：由活跃 proxy 文件推导，不依赖 summary.json。
#[derive(Debug, Clone, Default)]
pub struct BenchLiveSnapshot {
    pub slots: Vec<BenchLiveSlot>,
}

#[derive(Debug, Clone)]
struct BenchConfig {
    root: Option<PathBuf>,
    include_smoke: bool,
    include_incomplete: bool,
}

impl BenchConfig {
    fn load(config_dir: &Path) -> Self {
        let mut root = std::env::var("AI_BENCH_TELEMETRY_ROOT")
            .ok()
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| !p.as_os_str().is_empty());
        let mut include_smoke = false;
        let mut include_incomplete = false;
        if let Ok(text) = fs::read_to_string(config_dir.join("bench.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(p) = v.get("root").and_then(Value::as_str) {
                    let p = p.trim();
                    if !p.is_empty() {
                        root = Some(PathBuf::from(p));
                    }
                }
                if let Some(b) = v.get("includeSmoke").and_then(Value::as_bool) {
                    include_smoke = b;
                }
                if let Some(b) = v.get("includeIncomplete").and_then(Value::as_bool) {
                    include_incomplete = b;
                }
            }
        }
        if root.is_none() {
            let p = PathBuf::from(DEFAULT_ROOT);
            if p.exists() {
                root = Some(p);
            }
        }
        BenchConfig {
            root,
            include_smoke,
            include_incomplete,
        }
    }
}

/// 兜底建表：统一查询连接（只读查询前的建表阶段）也可安全调用。
pub fn ensure_tables(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS bench_session (
            id TEXT PRIMARY KEY,
            target_source TEXT NOT NULL,
            parent_id TEXT,
            directory TEXT,
            title TEXT,
            task_type TEXT,
            agent TEXT,
            run_id TEXT,
            run_label TEXT,
            harness TEXT,
            slot_id TEXT,
            round TEXT,
            model_id TEXT,
            started_at INTEGER NOT NULL DEFAULT 0,
            ended_at INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS idx_bench_session_source ON bench_session(target_source);
         CREATE TABLE IF NOT EXISTS bench_model_usage (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            target_source TEXT NOT NULL,
            turn INTEGER NOT NULL DEFAULT 1,
            step INTEGER NOT NULL DEFAULT 1,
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
            error_message TEXT,
            run_id TEXT,
            slot_id TEXT,
            harness TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_bench_mu_started ON bench_model_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_bench_mu_session ON bench_model_usage(session_id);
         CREATE INDEX IF NOT EXISTS idx_bench_mu_source_started ON bench_model_usage(target_source, started_at);
         CREATE TABLE IF NOT EXISTS bench_tool_usage (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            target_source TEXT NOT NULL,
            tool_call_id TEXT,
            tool_name TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            completed_at INTEGER,
            duration_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_bench_tool_session ON bench_tool_usage(session_id);
         CREATE INDEX IF NOT EXISTS idx_bench_tool_source_started ON bench_tool_usage(target_source, started_at);
         CREATE TABLE IF NOT EXISTS bench_meta (
            key TEXT PRIMARY KEY,
            value TEXT
         );",
    )?;
    Ok(())
}

pub struct BenchIndexer {
    config_dir: PathBuf,
    db_path: PathBuf,
    min_interval: Duration,
    last_run: Option<Instant>,
    last_stats: Option<BenchIndexStats>,
    last_error: Option<String>,
    data_version: u64,
    source_versions: [u64; 6],
    live_snapshot: BenchLiveSnapshot,
}

impl BenchIndexer {
    pub fn new(config_dir: PathBuf, db_path: PathBuf) -> Self {
        BenchIndexer {
            config_dir,
            db_path,
            min_interval: Duration::from_secs(2),
            last_run: None,
            last_stats: None,
            last_error: None,
            data_version: 1,
            source_versions: [1; 6],
            live_snapshot: BenchLiveSnapshot::default(),
        }
    }

    pub fn data_version(&self) -> u64 {
        self.data_version
    }

    pub fn data_version_for_source(&self, source: SourceId) -> u64 {
        self.source_versions[bench_source_slot(source)]
    }

    pub fn live_snapshot(&self) -> BenchLiveSnapshot {
        self.live_snapshot.clone()
    }

    fn open(&self) -> Result<Connection, AppError> {
        if let Some(dir) = self.db_path.parent() {
            fs::create_dir_all(dir).map_err(|e| {
                AppError::Unavailable(format!("无法创建索引目录 {}: {e}", dir.display()))
            })?;
        }
        let conn = Connection::open(&self.db_path).map_err(|e| {
            AppError::Unavailable(format!("无法打开 Bench 索引库 {}: {e}", self.db_path.display()))
        })?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=3000;",
        )
        .map_err(|e| AppError::Unavailable(format!("初始化 Bench 索引库失败: {e}")))?;
        Ok(conn)
    }

    fn meta_get(conn: &Connection, key: &str) -> Option<String> {
        conn.query_row(
            "SELECT value FROM bench_meta WHERE key=?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn stats(&self) -> Result<BenchIndexStats, AppError> {
        if let Some(cached) = &self.last_stats {
            return Ok(cached.clone());
        }
        let conn = self.open()?;
        ensure_tables(&conn)?;
        self.stats_with(&conn)
    }

    fn stats_with(&self, conn: &Connection) -> Result<BenchIndexStats, AppError> {
        let runs: i64 = conn
            .query_row("SELECT COUNT(DISTINCT run_id) FROM bench_session", [], |r| r.get(0))
            .unwrap_or(0);
        let bench_sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM bench_session", [], |r| r.get(0))
            .unwrap_or(0);
        let other_bench_sessions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM others_session WHERE id LIKE 'bench:%'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let bench_requests: i64 = conn
            .query_row("SELECT COUNT(*) FROM bench_model_usage", [], |r| r.get(0))
            .unwrap_or(0);
        let other_bench_requests: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM others_model_usage WHERE session_id LIKE 'bench:%'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let indexed_at: i64 = Self::meta_get(conn, "last_indexed_at")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        let sessions = bench_sessions + other_bench_sessions;
        let requests = bench_requests + other_bench_requests;
        Ok(BenchIndexStats {
            available: requests > 0,
            runs,
            sessions,
            requests,
            indexed_at,
            last_error: self.last_error.clone(),
        })
    }

    /// 只在调用时工作：扫描 `D:\ai-bench\telemetry`，签名变化时全量重建 bench 数据。
    pub fn ensure_fresh(&mut self, full: bool) -> Result<BenchIndexStats, AppError> {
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
        self.last_run = Some(Instant::now());
        let cfg = BenchConfig::load(&self.config_dir);
        let mut conn = self.open()?;
        ensure_tables(&conn)?;
        crate::others::ensure_tables(&conn)?;

        let Some(root) = cfg.root.clone().filter(|p| p.exists()) else {
            self.live_snapshot = BenchLiveSnapshot::default();
            let mut st = self.stats_with(&conn)?;
            st.last_error = None;
            self.last_stats = Some(st.clone());
            return Ok(st);
        };

        let (signature, _file_count) = scan_signature(&root, &cfg)?;
        let old_sig = Self::meta_get(&conn, "source_signature");
        let old_cfg_sig = Self::meta_get(&conn, "config_signature");
        let cfg_sig = format!(
            "v={BENCH_INDEX_VERSION};smoke={};incomplete={}",
            cfg.include_smoke as u8, cfg.include_incomplete as u8
        );
        if !full
            && old_sig.as_deref() == Some(signature.as_str())
            && old_cfg_sig.as_deref() == Some(cfg_sig.as_str())
            && process_anchored_slots_alive(&self.live_snapshot.slots)
        {
            let mut st = self.stats_with(&conn)?;
            st.last_error = self.last_error.clone();
            self.last_stats = Some(st.clone());
            return Ok(st);
        }

        let parsed = match parse_all_runs(&root, &cfg) {
            Ok(v) => v,
            Err(e) => {
                self.last_error = Some(e.to_string());
                let mut st = self.stats_with(&conn)?;
                st.last_error = self.last_error.clone();
                self.last_stats = Some(st.clone());
                return Ok(st);
            }
        };
        let new_live_snapshot = build_live_snapshot(&parsed);
        let new_source_sigs = source_signatures(&parsed).map(|v| format!("{v:016x}"));
        let old_source_sigs: [Option<String>; 6] =
            std::array::from_fn(|i| Self::meta_get(&conn, &format!("source_sig_{i}")));

        {
            let tx = conn.transaction()?;
            // 只清理本索引器拥有的 bench:* 数据，绝不碰既有 Others 行。
            tx.execute("DELETE FROM bench_tool_usage", [])?;
            tx.execute("DELETE FROM bench_model_usage", [])?;
            tx.execute("DELETE FROM bench_session", [])?;
            tx.execute(
                "DELETE FROM others_tool_usage WHERE session_id LIKE 'bench:%'",
                [],
            )?;
            tx.execute(
                "DELETE FROM others_model_usage WHERE session_id LIKE 'bench:%'",
                [],
            )?;
            tx.execute("DELETE FROM others_session WHERE id LIKE 'bench:%'", [])?;

            for run in &parsed {
                for slot in &run.slots {
                    if slot.rows.is_empty() {
                        continue;
                    }
                    let is_others = slot.target_source == "others";
                    let started_at = slot.started_at;
                    let ended_at = slot.ended_at;
                    let session_id = slot.session_id.clone();
                    let title = slot.title.clone();
                    if is_others {
                        tx.execute(
                            "INSERT OR REPLACE INTO others_session(
                                id,parent_id,directory,title,task_type,agent,time_created,time_updated
                             ) VALUES(?1,NULL,?2,?3,'interactive','Others',?4,?5)",
                            params![session_id, slot.client_name, title, started_at, ended_at],
                        )?;
                    } else {
                        tx.execute(
                            "INSERT OR REPLACE INTO bench_session(
                                id,target_source,parent_id,directory,title,task_type,agent,
                                run_id,run_label,harness,slot_id,round,model_id,started_at,ended_at
                             ) VALUES(?1,?2,NULL,?3,?4,'interactive','main',?5,?6,?7,?8,?9,?10,?11,?12)",
                            params![
                                session_id,
                                slot.target_source,
                                run.project_dir,
                                title,
                                run.run_id,
                                run.run_label,
                                slot.harness,
                                slot.slot_id,
                                run.round,
                                slot.model_id,
                                started_at,
                                ended_at
                            ],
                        )?;
                    }
                    for (idx, row) in slot.rows.iter().enumerate() {
                        let mu_id = format!("{}:mu:{}", session_id, idx + 1);
                        if is_others {
                            tx.execute(
                                "INSERT OR REPLACE INTO others_model_usage(
                                    id,session_id,turn,step,model_id,provider_id,agent,status,
                                    started_at,completed_at,duration_ms,time_to_first_token_ms,
                                    input_tokens,output_tokens,reasoning_tokens,
                                    cache_read_input_tokens,cache_creation_input_tokens,
                                    retry_count,cancelled_by_user,context_exceeded,
                                    error_type,error_code,error_message
                                 ) VALUES(?1,?2,1,?3,?4,?5,'Others',?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,0,0,0,?16,?17,?18)",
                                params![
                                    mu_id,
                                    session_id,
                                    (idx + 1) as i64,
                                    row.model_id,
                                    row.provider_id,
                                    row.status,
                                    row.started_at,
                                    row.completed_at,
                                    row.duration_ms,
                                    row.ttft_ms,
                                    row.input_tokens,
                                    row.output_tokens,
                                    row.reasoning_tokens,
                                    row.cache_read_tokens,
                                    row.cache_write_tokens,
                                    row.error_type,
                                    row.error_code,
                                    row.error_message
                                ],
                            )?;
                        } else {
                            tx.execute(
                                "INSERT OR REPLACE INTO bench_model_usage(
                                    id,session_id,target_source,turn,step,model_id,provider_id,agent,status,
                                    started_at,completed_at,duration_ms,time_to_first_token_ms,
                                    input_tokens,output_tokens,reasoning_tokens,
                                    cache_read_input_tokens,cache_creation_input_tokens,
                                    retry_count,cancelled_by_user,context_exceeded,
                                    error_type,error_code,error_message,run_id,slot_id,harness
                                 ) VALUES(?1,?2,?3,1,?4,?5,?6,'main',?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,0,0,0,?17,?18,?19,?20,?21,?22)",
                                params![
                                    mu_id,
                                    session_id,
                                    slot.target_source,
                                    (idx + 1) as i64,
                                    row.model_id,
                                    row.provider_id,
                                    row.status,
                                    row.started_at,
                                    row.completed_at,
                                    row.duration_ms,
                                    row.ttft_ms,
                                    row.input_tokens,
                                    row.output_tokens,
                                    row.reasoning_tokens,
                                    row.cache_read_tokens,
                                    row.cache_write_tokens,
                                    row.error_type,
                                    row.error_code,
                                    row.error_message,
                                    run.run_id,
                                    slot.slot_id,
                                    slot.harness
                                ],
                            )?;
                        }
                    }
                }
            }
            Self::meta_set_tx(&tx, "source_signature", &signature)?;
            Self::meta_set_tx(&tx, "config_signature", &cfg_sig)?;
            Self::meta_set_tx(&tx, "last_indexed_at", &now_ms().to_string())?;
            for (i, sig) in new_source_sigs.iter().enumerate() {
                Self::meta_set_tx(&tx, &format!("source_sig_{i}"), sig)?;
            }
            tx.commit()?;
        }

        let mut any_source_changed = false;
        for i in 0..6 {
            if old_source_sigs[i].as_deref() != Some(new_source_sigs[i].as_str()) {
                self.source_versions[i] = self.source_versions[i].wrapping_add(1).max(1);
                any_source_changed = true;
            }
        }
        if any_source_changed {
            self.data_version = self.data_version.wrapping_add(1).max(1);
        }
        self.live_snapshot = new_live_snapshot;
        self.last_error = None;
        let mut st = self.stats_with(&conn)?;
        st.last_error = None;
        self.last_stats = Some(st.clone());
        Ok(st)
    }

    fn meta_set_tx(tx: &rusqlite::Transaction<'_>, key: &str, value: &str) -> Result<(), AppError> {
        tx.execute(
            "INSERT INTO bench_meta(key,value) VALUES(?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn force_refresh(&mut self) -> Result<BenchIndexStats, AppError> {
        self.last_run = None;
        self.ensure_fresh(false)
    }
}

fn bench_source_slot(source: SourceId) -> usize {
    match source {
        SourceId::Dsh => 0,
        SourceId::Claude => 1,
        SourceId::Zcode => 2,
        SourceId::Codex => 3,
        SourceId::Antigravity => 4,
        SourceId::Hermes | SourceId::Mimo | SourceId::Others => 5,
    }
}

fn bench_source_slot_for_target(target: &str) -> usize {
    match target {
        "dsh" => 0,
        "claude" => 1,
        "zcode" => 2,
        "codex" => 3,
        "antigravity" => 4,
        _ => 5,
    }
}

fn default_provider_for_harness(harness: &str) -> String {
    match harness {
        "doubao" => "doubao-cloud".to_string(),
        "antigravity" => "antigravity-cloud".to_string(),
        _ => "bench-unknown".to_string(),
    }
}

fn build_live_snapshot(runs: &[ParsedRun]) -> BenchLiveSnapshot {
    let mut slots: Vec<BenchLiveSlot> = Vec::new();
    for run in runs {
        for slot in &run.slots {
            if !slot.live {
                continue;
            }
            slots.push(BenchLiveSlot {
                session_id: slot.session_id.clone(),
                target_source: slot.target_source.clone(),
                harness: slot.harness.clone(),
                client_name: slot.client_name.clone(),
                started_at: slot.started_at,
                last_activity_at: slot.ended_at,
                process_anchored: slot.live_process,
            });
        }
    }
    slots.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    BenchLiveSnapshot { slots }
}

fn source_signatures(runs: &[ParsedRun]) -> [u64; 6] {
    use std::collections::hash_map::DefaultHasher;
    let mut hashers: [Option<DefaultHasher>; 6] = std::array::from_fn(|_| None);
    for run in runs {
        for slot in &run.slots {
            let idx = bench_source_slot_for_target(&slot.target_source);
            let h = hashers[idx].get_or_insert_with(DefaultHasher::new);
            run.run_id.hash(h);
            run.run_label.hash(h);
            run.project_dir.hash(h);
            run.round.hash(h);
            slot.slot_id.hash(h);
            slot.harness.hash(h);
            slot.target_source.hash(h);
            slot.client_name.hash(h);
            slot.session_id.hash(h);
            slot.title.hash(h);
            slot.model_id.hash(h);
            slot.live.hash(h);
            slot.live_process.hash(h);
            slot.started_at.hash(h);
            slot.ended_at.hash(h);
            for row in &slot.rows {
                row.model_id.hash(h);
                row.provider_id.hash(h);
                row.status.hash(h);
                row.started_at.hash(h);
                row.completed_at.hash(h);
                row.duration_ms.hash(h);
                row.ttft_ms.hash(h);
                row.input_tokens.hash(h);
                row.output_tokens.hash(h);
                row.reasoning_tokens.hash(h);
                row.cache_read_tokens.hash(h);
                row.cache_write_tokens.hash(h);
                row.error_type.hash(h);
                row.error_code.hash(h);
                row.error_message.hash(h);
            }
        }
    }
    hashers.map(|h| h.map(|x| x.finish()).unwrap_or(0))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn mtime_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn scan_signature(root: &Path, cfg: &BenchConfig) -> Result<(String, i64), AppError> {
    let mut entries: Vec<(String, u64, u64)> = Vec::new();
    collect_signature_files(root, &mut entries, 0)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    entries.hash(&mut hasher);
    cfg.include_smoke.hash(&mut hasher);
    cfg.include_incomplete.hash(&mut hasher);
    let n = entries.len() as i64;
    Ok((format!("{:016x}:{}", hasher.finish(), n), n))
}

fn collect_signature_files(
    dir: &Path,
    out: &mut Vec<(String, u64, u64)>,
    depth: usize,
) -> Result<(), AppError> {
    if depth > 4 {
        return Ok(());
    }
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return Ok(()),
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            if name == "pre-clean-backup"
                || name.starts_with("archive-")
                || name.ends_with("-screenshots")
            {
                continue;
            }
            if depth <= 1 || name == "runs" || name == "ring" || name == "tank" || name == "v3" {
                collect_signature_files(&path, out, depth + 1)?;
            }
            continue;
        }
        let relevant = name == "manifest.json"
            || name == "summary.json"
            || (name.starts_with("proxy-") && name.ends_with(".jsonl"))
            || name.ends_with(".meta.json");
        if relevant {
            out.push((path.to_string_lossy().to_string(), meta.len(), mtime_ms(&meta)));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ParsedRun {
    run_id: String,
    run_label: String,
    project_dir: String,
    round: String,
    started_at: i64,
    slots: Vec<ParsedSlot>,
}

#[derive(Debug, Clone)]
struct ParsedSlot {
    slot_id: String,
    harness: String,
    target_source: String,
    client_name: String,
    session_id: String,
    title: String,
    model_id: String,
    rows: Vec<ParsedRow>,
    live: bool,
    live_process: bool,
    started_at: i64,
    ended_at: i64,
}

#[derive(Debug, Clone)]
struct ParsedRow {
    model_id: String,
    provider_id: String,
    status: String,
    started_at: i64,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
    ttft_ms: Option<i64>,
    input_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: Option<i64>,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    error_type: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
}

#[derive(Debug, Clone)]
struct SlotSeed {
    slot_id: String,
    harness: String,
    label: String,
    model_id: String,
    provider: String,
    proxy_file: Option<PathBuf>,
    meta: Option<Value>,
    summary: Option<Value>,
    manifest_slot: Option<Value>,
}

#[derive(Debug, Clone)]
struct RunDir {
    dir: PathBuf,
    parent_dir: Option<PathBuf>,
    proxy_suffix: Option<String>,
    round_override: Option<String>,
    v3: bool,
}

#[derive(Debug, Clone)]
struct LiveProcess {
    exe: String,
    started_at: i64,
}

fn default_tag_for_harness(harness: &str) -> Option<&'static str> {
    match harness {
        "dsh" => Some("p1-dsh"),
        "claude" => Some("p2-claude"),
        "zcode" => Some("p3-zcode"),
        "codex" => Some("p4-codex"),
        "workbuddy" => Some("p5-workbuddy"),
        "doubao" => Some("p6-doubao"),
        "antigravity" => Some("p7-antigravity"),
        _ => None,
    }
}

fn harness_process_names(harness: &str) -> &'static [&'static str] {
    match harness {
        "doubao" => &["doubao.exe"],
        "claude" => &["claude.exe"],
        "codex" => &["codex.exe"],
        "antigravity" => &["antigravity.exe"],
        _ => &[],
    }
}

fn has_process_for_harness(processes: &[LiveProcess], harness: &str, started_at: i64) -> bool {
    if started_at <= 0 {
        return false;
    }
    let names = harness_process_names(harness);
    if names.is_empty() {
        return false;
    }
    processes.iter().any(|p| {
        names.iter().any(|n| *n == p.exe)
            && (p.started_at - started_at).abs() <= PROCESS_START_MATCH_MS
    })
}

/// 进程快照失败时返回 None，调用方按“仍存活”处理，避免因权限/瞬时失败误删运行态。
#[cfg(windows)]
fn running_bench_processes() -> Option<Vec<LiveProcess>> {
    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
        fn Process32FirstW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn GetProcessTimes(
            process: isize,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }
    const TH32CS_SNAPPROCESS: u32 = 0x2;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const WINDOWS_TO_UNIX_100NS: u64 = 116_444_736_000_000_000;
    let targets = ["doubao.exe", "claude.exe", "codex.exe", "antigravity.exe"];
    let filetime_ms = |ft: FileTime| -> Option<i64> {
        let ticks = ((ft.high as u64) << 32) | ft.low as u64;
        if ticks < WINDOWS_TO_UNIX_100NS {
            return None;
        }
        Some(((ticks - WINDOWS_TO_UNIX_100NS) / 10_000) as i64)
    };
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == -1 {
            return None;
        }
        let mut entry: ProcessEntry32W = std::mem::zeroed();
        entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        let mut out = Vec::new();
        let mut ok = Process32FirstW(snapshot, &mut entry) != 0;
        while ok {
            let end = entry
                .sz_exe_file
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.sz_exe_file.len());
            let name = String::from_utf16_lossy(&entry.sz_exe_file[..end]).to_ascii_lowercase();
            if targets.iter().any(|t| *t == name) {
                let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32_process_id);
                if handle != 0 {
                    let mut creation = FileTime { low: 0, high: 0 };
                    let mut exit = FileTime { low: 0, high: 0 };
                    let mut kernel = FileTime { low: 0, high: 0 };
                    let mut user = FileTime { low: 0, high: 0 };
                    if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
                        if let Some(started_at) = filetime_ms(creation) {
                            out.push(LiveProcess { exe: name, started_at });
                        }
                    }
                    CloseHandle(handle);
                }
            }
            ok = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        Some(out)
    }
}

#[cfg(not(windows))]
fn running_bench_processes() -> Option<Vec<LiveProcess>> {
    None
}

fn process_anchored_slots_alive(slots: &[BenchLiveSlot]) -> bool {
    if !slots.iter().any(|s| s.process_anchored) {
        return true;
    }
    let Some(procs) = running_bench_processes() else {
        return true;
    };
    slots
        .iter()
        .filter(|s| s.process_anchored)
        .all(|s| has_process_for_harness(&procs, &s.harness, s.started_at))
}

fn parse_all_runs(root: &Path, cfg: &BenchConfig) -> Result<Vec<ParsedRun>, AppError> {
    let mut run_dirs: Vec<RunDir> = Vec::new();
    collect_run_dirs(root, false, &mut run_dirs)?;
    let v3_root = root.join("v3");
    if v3_root.exists() {
        collect_run_dirs(&v3_root, true, &mut run_dirs)?;
    }
    let processes = running_bench_processes();
    let mut out = Vec::new();
    for rd in run_dirs {
        if let Ok(Some(run)) = parse_run(&rd, cfg, processes.as_deref()) {
            out.push(run);
        }
    }
    out.sort_by(|a, b| a.started_at.cmp(&b.started_at).then_with(|| a.run_id.cmp(&b.run_id)));
    Ok(out)
}

fn collect_run_dirs(root: &Path, v3: bool, out: &mut Vec<RunDir>) -> Result<(), AppError> {
    let rd = match fs::read_dir(root) {
        Ok(r) => r,
        Err(_) => return Ok(()),
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "pre-clean-backup" || name == "arena-results" || name.starts_with("archive-") {
            continue;
        }
        let has_manifest = path.join("manifest.json").exists();
        let has_summary = path.join("summary.json").exists();
        let has_proxy = dir_has_proxy(&path);
        let has_runs = path.join("runs").exists();
        let has_ring = path.join("ring").join("summary.json").exists()
            || path.join("ring").join("runs").exists();
        let has_tank = path.join("tank").join("summary.json").exists()
            || path.join("tank").join("runs").exists();
        if !v3 && has_ring && has_tank {
            for round in ["ring", "tank"] {
                let sub = path.join(round);
                if sub.exists() {
                    out.push(RunDir {
                        dir: sub,
                        parent_dir: Some(path.clone()),
                        proxy_suffix: Some(format!("-{round}")),
                        round_override: Some(round.to_string()),
                        v3: false,
                    });
                }
            }
            continue;
        }
        if has_manifest || has_summary || has_proxy || has_runs {
            out.push(RunDir {
                dir: path,
                parent_dir: None,
                proxy_suffix: None,
                round_override: None,
                v3,
            });
        }
    }
    Ok(())
}

fn dir_has_proxy(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| {
        let n = e.file_name().to_string_lossy().to_string();
        n.starts_with("proxy-") && n.ends_with(".jsonl")
    })
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn iter_summary_slots(summary: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    if let Some(agents) = summary.get("agents").and_then(Value::as_array) {
        out.extend(agents.iter());
    }
    if let Some(slots) = summary.get("slots").and_then(Value::as_array) {
        out.extend(slots.iter());
    }
    out
}

fn parse_run(
    rd: &RunDir,
    cfg: &BenchConfig,
    processes: Option<&[LiveProcess]>,
) -> Result<Option<ParsedRun>, AppError> {
    let manifest = read_json(&rd.dir.join("manifest.json")).or_else(|| {
        rd.parent_dir
            .as_ref()
            .and_then(|p| read_json(&p.join("manifest.json")))
    });
    let summary = read_json(&rd.dir.join("summary.json"));
    if manifest.is_none() && summary.is_none() && !dir_has_proxy(&rd.dir) && !rd.dir.join("runs").exists() {
        return Ok(None);
    }

    let dir_name = rd.dir.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let parent_name = rd
        .parent_dir
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let base_run_id = manifest
        .as_ref()
        .and_then(|m| m.get("run_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            summary
                .as_ref()
                .and_then(|s| s.get("run_dir"))
                .and_then(Value::as_str)
                .and_then(|p| Path::new(p).file_name().and_then(|x| x.to_str()).map(str::to_string))
        })
        .unwrap_or_else(|| if parent_name.is_empty() { dir_name.clone() } else { parent_name.clone() });
    let round_override = rd.round_override.clone();
    let run_id = if let Some(ref r) = round_override {
        format!("{base_run_id}-{r}")
    } else {
        base_run_id.clone()
    };
    let name_for_round = format!("{} {} {}", base_run_id, dir_name, parent_name);
    let raw_round = manifest
        .as_ref()
        .and_then(|m| m.get("round"))
        .and_then(Value::as_str)
        .or_else(|| manifest.as_ref().and_then(|m| m.get("task_kind")).and_then(Value::as_str))
        .or_else(|| round_override.as_deref())
        .unwrap_or("");
    let round = clean_round(raw_round, &name_for_round);
    let is_smoke = raw_round.eq_ignore_ascii_case("smoke")
        || run_id.to_lowercase().contains("smoke")
        || name_for_round.to_lowercase().contains("smoke");
    if is_smoke && !cfg.include_smoke {
        return Ok(None);
    }
    let episode = extract_episode(&format!("{} {} {}", base_run_id, dir_name, parent_name));
    let started_at = manifest
        .as_ref()
        .and_then(|m| m.get("started_at"))
        .and_then(Value::as_str)
        .and_then(parse_iso_ms)
        .unwrap_or(0);
    let short_time = run_id
        .get(0..15)
        .and_then(parse_run_id_time)
        .unwrap_or_default();
    let run_label = if let Some(ep) = &episode {
        format!("{ep} · {round}")
    } else {
        round.clone()
    };
    let project_dir = if let Some(ep) = &episode {
        format!("AI Bench\\{}\\{}", ep, round)
    } else {
        format!("AI Bench\\{}", round)
    };

    // 汇总各来源的槽位元数据
    let mut seeds: BTreeMap<String, SlotSeed> = BTreeMap::new();
    if let Some(m) = &manifest {
        // v3/v4 的单壳/并发 manifest 用 agents 列出参赛外壳，未必有 slots；
        // 先按 agents 建种子，避免无 proxy 的云槽位（豆包）在运行中整条消失。
        if let Some(agents) = m.get("agents").and_then(Value::as_array) {
            let manifest_model = m
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let doubao_model = m
                .get("doubao_model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            for a in agents {
                let raw = a
                    .as_str()
                    .or_else(|| a.get("agent").and_then(Value::as_str))
                    .or_else(|| a.get("harness").and_then(Value::as_str))
                    .unwrap_or("");
                let harness = normalize_harness(raw);
                let Some(tag) = default_tag_for_harness(&harness) else {
                    continue;
                };
                let seed = seeds
                    .entry(tag.to_string())
                    .or_insert_with(|| empty_seed(tag, &harness));
                if seed.harness.is_empty() || seed.harness == "unknown" {
                    seed.harness = harness.clone();
                }
                if seed.model_id.trim().is_empty() {
                    let mid = if harness == "doubao" && !doubao_model.is_empty() {
                        doubao_model
                    } else {
                        manifest_model
                    };
                    if !mid.is_empty() {
                        seed.model_id = mid.to_string();
                    }
                }
                if seed.provider.trim().is_empty() {
                    if let Some(prov) = m.get("provider").and_then(Value::as_str) {
                        seed.provider = prov.trim().to_string();
                    }
                }
            }
        }
        if let Some(slots) = m.get("slots").and_then(Value::as_array) {
            for s in slots {
                let sid = s.get("slot_id").and_then(Value::as_str).unwrap_or("").to_string();
                if sid.is_empty() {
                    continue;
                }
                let harness = normalize_harness(s.get("harness").and_then(Value::as_str).unwrap_or(""));
                let seed = seeds.entry(sid.clone()).or_insert_with(|| empty_seed(&sid, &harness));
                seed.harness = harness;
                if let Some(label) = s.get("label").and_then(Value::as_str) {
                    seed.label = label.to_string();
                }
                if let Some(mid) = s.get("model_id").and_then(Value::as_str) {
                    seed.model_id = mid.to_string();
                }
                if let Some(prov) = s.get("provider").and_then(Value::as_str) {
                    seed.provider = prov.to_string();
                }
                seed.manifest_slot = Some(s.clone());
            }
        }
    }
    if let Some(s) = &summary {
        for a in iter_summary_slots(s) {
            let tag = a
                .get("tag")
                .and_then(Value::as_str)
                .or_else(|| a.get("slot_id").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            if tag.is_empty() {
                continue;
            }
            let harness = normalize_harness(
                a.get("agent")
                    .and_then(Value::as_str)
                    .or_else(|| a.get("harness").and_then(Value::as_str))
                    .unwrap_or(""),
            );
            let seed = seeds.entry(tag.clone()).or_insert_with(|| empty_seed(&tag, &harness));
            if seed.harness.is_empty() || seed.harness == "unknown" {
                seed.harness = harness.clone();
            }
            if let Some(label) = a.get("label").and_then(Value::as_str) {
                seed.label = label.to_string();
            }
            let mid = a
                .get("resp_model")
                .and_then(Value::as_str)
                .or_else(|| a.get("req_model").and_then(Value::as_str));
            if let Some(mid) = mid {
                if !mid.trim().is_empty() {
                    seed.model_id = mid.to_string();
                }
            }
            if let Some(prov) = a.get("upstream_channel").and_then(Value::as_str) {
                seed.provider = prov.to_string();
            }
            seed.summary = Some(a.clone());
        }
    }
    if let Some(rd_meta) = read_meta_files(&rd.dir.join("runs")) {
        for (tag, meta) in rd_meta {
            let harness = normalize_harness(
                meta.get("harness")
                    .and_then(Value::as_str)
                    .or_else(|| meta.get("agent").and_then(Value::as_str))
                    .unwrap_or(""),
            );
            let seed = seeds.entry(tag.clone()).or_insert_with(|| empty_seed(&tag, &harness));
            if seed.harness.is_empty() || seed.harness == "unknown" {
                seed.harness = harness.clone();
            }
            if seed.model_id.is_empty() {
                if let Some(mid) = meta
                    .get("model")
                    .and_then(Value::as_str)
                    .or_else(|| meta.get("model_id").and_then(Value::as_str))
                {
                    seed.model_id = mid.to_string();
                }
            }
            seed.meta = Some(meta);
        }
    }
    // 12way 优先使用父目录的完整 proxy（比子目录副本多 2 条成功请求）；缺失时再退回子目录副本。
    let mut proxy_files: Vec<(String, PathBuf)> = Vec::new();
    if let (Some(parent), Some(suffix)) = (&rd.parent_dir, &rd.proxy_suffix) {
        if let Some(proxies) = list_proxy_files(parent) {
            for (tag, p) in proxies {
                if tag.ends_with(suffix) {
                    proxy_files.push((normalize_proxy_tag(&tag, &round), p));
                }
            }
        }
    }
    if proxy_files.is_empty() {
        if let Some(proxies) = list_proxy_files(&rd.dir) {
            for (tag, p) in proxies {
                proxy_files.push((normalize_proxy_tag(&tag, &round), p));
            }
        }
    }
    for (tag, path) in &proxy_files {
        let harness = infer_harness_from_tag(tag);
        let seed = seeds.entry(tag.clone()).or_insert_with(|| empty_seed(tag, &harness));
        if seed.harness.is_empty() || seed.harness == "unknown" {
            seed.harness = harness;
        }
        seed.proxy_file = Some(path.clone());
    }

    // 无 summary 的目录默认跳过；但若仍有槽位 proxy 在近期持续写入，则按活跃中批次纳入，
    // 让请求日志可以显示运行中状态。include_incomplete=true 仍保留旧的全量调试语义。
    let now = now_ms();
    let recent_live_proxy: BTreeMap<String, i64> = seeds
        .iter()
        .filter_map(|(tag, seed)| {
            if seed.meta.is_some() {
                return None;
            }
            let path = seed.proxy_file.as_ref()?;
            let meta = fs::metadata(path).ok()?;
            let modified = mtime_ms(&meta) as i64;
            if modified > 0 && now.saturating_sub(modified) <= ACTIVE_SLOT_WINDOW_MS {
                Some((tag.clone(), modified))
            } else {
                None
            }
        })
        .collect();
    // 无 proxy 的云槽位（豆包）在运行期间 runs/ 为空，只有 manifest；
    // 用 manifest.started_at 对齐真实进程创建时间，避免把启动即失败的空目录误判成运行中。
    let mut live_slots = recent_live_proxy.clone();
    let mut process_live_tags: BTreeSet<String> = BTreeSet::new();
    if summary.is_none() {
        if let Some(procs) = processes {
            for (tag, seed) in &seeds {
                if seed.summary.is_some() || seed.meta.is_some() || seed.proxy_file.is_some() {
                    continue;
                }
                let harness = if seed.harness.is_empty() || seed.harness == "unknown" {
                    infer_harness_from_tag(tag)
                } else {
                    seed.harness.clone()
                };
                if has_process_for_harness(procs, &harness, started_at) {
                    live_slots.insert(tag.clone(), started_at);
                    process_live_tags.insert(tag.clone());
                }
            }
        }
    }
    if summary.is_none() && !cfg.include_incomplete && live_slots.is_empty() {
        return Ok(None);
    }

    let mut slots: Vec<ParsedSlot> = Vec::new();
    for (tag, seed) in seeds {
        // v3 / 新 summary 用 executed=false 标记未执行占位槽位：无论是否有历史 proxy，都不生成会话。
        if seed
            .summary
            .as_ref()
            .and_then(|s| s.get("executed"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            continue;
        }
        let harness = if seed.harness.is_empty() || seed.harness == "unknown" {
            infer_harness_from_tag(&tag)
        } else {
            seed.harness.clone()
        };
        let target_source = target_source_for_harness(&harness).to_string();
        let client_name = display_harness_label(&harness, &seed.label);
        let model_id = if !seed.model_id.trim().is_empty() {
            seed.model_id.clone()
        } else if !harness.is_empty() {
            default_model_for_harness(&harness)
        } else {
            "unknown".to_string()
        };
        let session_id = format!("bench:{}:{}", sanitize_key(&run_id), sanitize_key(&tag));
        let title = format_bench_title(&episode, &round, &client_name, &short_time);
        let live = summary.is_none()
            && seed.meta.is_none()
            && live_slots.contains_key(&tag);
        let live_process = process_live_tags.contains(&tag);
        let mut rows = Vec::new();
        if let Some(proxy_path) = &seed.proxy_file {
            rows.extend(parse_proxy_rows(
                proxy_path,
                &harness,
                &model_id,
                &seed.provider,
            ));
        }
        if rows.is_empty() && live {
            // 首个请求尚未完成时先放一条 running 占位行，保证会话能在请求日志中出现；
            // 下一条 proxy 落盘后会被真实请求行替换。
            let live_started_at = live_slots.get(&tag).copied().unwrap_or(now);
            let started_at = if live_started_at > 0 { live_started_at } else { now };
            let provider_id = if seed.provider.trim().is_empty() {
                default_provider_for_harness(&harness)
            } else {
                seed.provider.clone()
            };
            rows.push(ParsedRow {
                model_id: model_id.clone(),
                provider_id,
                status: "running".to_string(),
                started_at,
                completed_at: None,
                duration_ms: None,
                ttft_ms: None,
                input_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: None,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                error_type: None,
                error_code: None,
                error_message: None,
            });
        }
        if rows.is_empty() {
            if let Some(row) = cloud_summary_row(&seed, &harness, &model_id, &seed.provider) {
                rows.push(row);
            }
        }
        if rows.is_empty() {
            continue;
        }
        let meta_start = seed
            .meta
            .as_ref()
            .and_then(|m| m.get("start_iso"))
            .and_then(Value::as_str)
            .and_then(parse_iso_ms);
        let meta_end = seed
            .meta
            .as_ref()
            .and_then(|m| m.get("end_iso"))
            .and_then(Value::as_str)
            .and_then(parse_iso_ms);
        let first_started = rows.iter().map(|r| r.started_at).min().unwrap_or(0);
        let last_completed = rows
            .iter()
            .filter_map(|r| r.completed_at)
            .max()
            .unwrap_or(0);
        let slot_started_at = meta_start
            .or_else(|| (first_started > 0).then_some(first_started))
            .or_else(|| (started_at > 0).then_some(started_at))
            .unwrap_or(now);
        let last_activity = recent_live_proxy
            .get(&tag)
            .copied()
            .unwrap_or(0)
            .max(last_completed);
        let slot_ended_at = meta_end
            .or_else(|| (last_activity > 0).then_some(last_activity))
            .unwrap_or(slot_started_at)
            .max(slot_started_at);
        slots.push(ParsedSlot {
            slot_id: tag,
            harness,
            target_source,
            client_name,
            session_id,
            title,
            model_id,
            rows,
            live,
            live_process,
            started_at: slot_started_at,
            ended_at: slot_ended_at,
        });
    }
    if slots.is_empty() {
        return Ok(None);
    }
    let actual_start = if started_at > 0 {
        started_at
    } else {
        slots
            .iter()
            .flat_map(|s| s.rows.iter().map(|r| r.started_at))
            .min()
            .unwrap_or(0)
    };
    Ok(Some(ParsedRun {
        run_id,
        run_label,
        project_dir,
        round,
        started_at: actual_start,
        slots,
    }))
}

fn empty_seed(tag: &str, harness: &str) -> SlotSeed {
    SlotSeed {
        slot_id: tag.to_string(),
        harness: harness.to_string(),
        label: String::new(),
        model_id: String::new(),
        provider: String::new(),
        proxy_file: None,
        meta: None,
        summary: None,
        manifest_slot: None,
    }
}

fn read_meta_files(runs_dir: &Path) -> Option<Vec<(String, Value)>> {
    let rd = fs::read_dir(runs_dir).ok()?;
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".meta.json") {
            continue;
        }
        let tag = name.trim_end_matches(".meta.json").to_string();
        if let Some(v) = read_json(&entry.path()) {
            out.push((tag, v));
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn list_proxy_files(dir: &Path) -> Option<Vec<(String, PathBuf)>> {
    let rd = fs::read_dir(dir).ok()?;
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("proxy-") || !name.ends_with(".jsonl") {
            continue;
        }
        let tag = name
            .trim_start_matches("proxy-")
            .trim_end_matches(".jsonl")
            .to_string();
        if !tag.is_empty() {
            out.push((tag, entry.path()));
        }
    }
    Some(out)
}

fn normalize_proxy_tag(tag: &str, round: &str) -> String {
    for suffix in ["-ring", "-tank"] {
        if let Some(rest) = tag.strip_suffix(suffix) {
            if round == suffix.trim_start_matches('-') || round.contains(suffix.trim_start_matches('-')) {
                return rest.to_string();
            }
        }
    }
    tag.to_string()
}

fn parse_proxy_rows(
    path: &Path,
    _harness: &str,
    fallback_model: &str,
    fallback_provider: &str,
) -> Vec<ParsedRow> {
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let started_at = v
            .get("start_iso")
            .and_then(Value::as_str)
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        if started_at <= 0 {
            continue;
        }
        let end_iso = v.get("end_iso").and_then(Value::as_str).and_then(parse_iso_ms);
        let duration_ms = v
            .get("duration_ms")
            .and_then(Value::as_i64)
            .or_else(|| end_iso.map(|e| (e - started_at).max(0)));
        let completed_at = end_iso.or_else(|| duration_ms.map(|d| started_at + d));
        let ttft_ms = v.get("ttft_ms").and_then(Value::as_i64);
        let cached = v.get("cached_tokens").and_then(Value::as_i64).unwrap_or(0);
        let cache_create = v.get("cache_creation_tokens").and_then(Value::as_i64).unwrap_or(0);
        let input_uncached = v
            .get("input_uncached_tokens")
            .and_then(Value::as_i64)
            .or_else(|| {
                let total = v.get("total_billed_input_tokens").and_then(Value::as_i64)?;
                Some((total - cached - cache_create).max(0))
            })
            .unwrap_or(0);
        let output = v.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
        let reasoning = v.get("reasoning_tokens").and_then(Value::as_i64);
        let http_status = v.get("http_status").and_then(Value::as_i64).unwrap_or(0);
        let err_text = v
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let usage_seen = v.get("usage_seen").and_then(Value::as_bool).unwrap_or(false)
            || v.get("total_billed_input_tokens").is_some()
            || v.get("output_tokens").is_some();
        // 成功条件：HTTP 200 + 无 error + 确实解析到 usage。
        // 审计发现过 HTTP 200 但流中断（无 usage/token）的行，不能算 completed。
        let (status, error_type, error_code, error_message) = if http_status != 200 {
            (
                "error",
                Some("http_error".to_string()),
                Some(http_status.to_string()),
                err_text,
            )
        } else if let Some(e) = err_text {
            (
                "error",
                Some("stream_error".to_string()),
                Some("200".to_string()),
                Some(e),
            )
        } else if usage_seen {
            ("completed", None, None, None)
        } else {
            (
                "error",
                Some("usage_missing".to_string()),
                Some("no_usage".to_string()),
                None,
            )
        };
        let model_id = v
            .get("resp_model")
            .and_then(Value::as_str)
            .or_else(|| v.get("req_model").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback_model)
            .to_string();
        let provider_id = v
            .get("upstream_channel")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback_provider)
            .to_string();
        rows.push(ParsedRow {
            model_id,
            provider_id,
            status: status.to_string(),
            started_at,
            completed_at,
            duration_ms,
            ttft_ms,
            // 统一表口径：input_tokens 含缓存读、不含缓存写；命中率分母 = input + cache_create。
            input_tokens: input_uncached.max(0) + cached.max(0),
            output_tokens: output.max(0),
            reasoning_tokens: reasoning,
            cache_read_tokens: cached.max(0),
            cache_write_tokens: cache_create.max(0),
            error_type,
            error_code,
            error_message,
        });
    }
    rows.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    rows
}

fn cloud_summary_row(
    seed: &SlotSeed,
    harness: &str,
    model_id: &str,
    fallback_provider: &str,
) -> Option<ParsedRow> {
    let summary = seed.summary.as_ref();
    let meta = seed.meta.as_ref();
    // v3 summary 槽位可能显式 executed=false：未执行不生成会话。
    if summary.and_then(|s| s.get("executed")).and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let start = summary
        .and_then(|s| s.get("start_iso"))
        .and_then(Value::as_str)
        .and_then(parse_iso_ms)
        .or_else(|| {
            meta.and_then(|m| m.get("start_iso"))
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
        });
    let end = summary
        .and_then(|s| s.get("end_iso"))
        .and_then(Value::as_str)
        .and_then(parse_iso_ms)
        .or_else(|| {
            meta.and_then(|m| m.get("end_iso"))
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
        });
    let wall_ms = summary
        .and_then(|s| s.get("wall_ms"))
        .and_then(Value::as_i64)
        .or_else(|| meta.and_then(|m| m.get("wall_ms")).and_then(Value::as_i64));
    let started_at = start.or_else(|| end.zip(wall_ms).map(|(e, w)| e - w))?;
    let completed_at = end.or_else(|| wall_ms.map(|w| started_at + w));
    if completed_at.is_none() && wall_ms.unwrap_or(0) <= 0 {
        return None;
    }
    let has_tokens = summary
        .and_then(|s| s.get("input_uncached_tokens"))
        .and_then(Value::as_i64)
        .is_some()
        || summary
            .and_then(|s| s.get("output_tokens"))
            .and_then(Value::as_i64)
            .is_some()
        || summary
            .and_then(|s| s.get("total_billed_input_tokens"))
            .and_then(Value::as_i64)
            .is_some();
    let cached = summary
        .and_then(|s| s.get("cached_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let cache_create = summary
        .and_then(|s| s.get("cache_creation_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let input_uncached = summary
        .and_then(|s| s.get("input_uncached_tokens"))
        .and_then(Value::as_i64)
        .map(|v| v.max(0))
        .or_else(|| {
            summary
                .and_then(|s| s.get("total_billed_input_tokens"))
                .and_then(Value::as_i64)
                .map(|total| (total - cached - cache_create).max(0))
        })
        .unwrap_or(0);
    let output = summary
        .and_then(|s| s.get("output_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let reasoning = summary
        .and_then(|s| s.get("reasoning_tokens"))
        .and_then(Value::as_i64);
    let api_duration = summary
        .and_then(|s| s.get("api_duration_ms"))
        .and_then(Value::as_i64);
    let avg_ttft = summary
        .and_then(|s| s.get("avg_ttft_ms"))
        .and_then(Value::as_i64);
    let exit_code = meta
        .and_then(|m| m.get("exit_code"))
        .and_then(Value::as_i64)
        .or_else(|| summary.and_then(|s| s.get("exit_code")).and_then(Value::as_i64));
    let quota = meta
        .and_then(|m| m.get("quota_exhausted"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || summary
            .and_then(|s| s.get("quota_exhausted"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let exit_failed = exit_code.is_some_and(|c| c != 0);
    let status = if quota || exit_failed {
        "error"
    } else {
        "completed"
    };
    let (error_type, error_code) = if quota || exit_code == Some(99) {
        (Some("quota_exhausted".to_string()), Some("exit_99".to_string()))
    } else if let Some(code) = exit_code.filter(|c| *c != 0) {
        (
            Some(if code == 124 {
                "timeout".to_string()
            } else {
                "process_error".to_string()
            }),
            Some(format!("exit_{code}")),
        )
    } else if !has_tokens {
        (None, Some("tokens_unknown".to_string()))
    } else {
        (None, None)
    };
    let model_id = summary
        .and_then(|s| s.get("req_model"))
        .and_then(Value::as_str)
        .or_else(|| meta.and_then(|m| m.get("model")).and_then(Value::as_str))
        .or_else(|| meta.and_then(|m| m.get("model_id")).and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(model_id)
        .to_string();
    let provider = summary
        .and_then(|s| s.get("upstream_channel"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_provider);
    let provider = if provider.trim().is_empty() {
        match harness {
            "doubao" => "doubao-cloud",
            "antigravity" => "antigravity-cloud",
            _ => "bench-unknown",
        }
    } else {
        provider
    };
    Some(ParsedRow {
        model_id,
        provider_id: provider.to_string(),
        status: status.to_string(),
        started_at,
        completed_at,
        duration_ms: api_duration
            .or_else(|| completed_at.map(|end| (end - started_at).max(0))),
        ttft_ms: avg_ttft,
        // 统一表口径：input_tokens 含缓存读、不含缓存写；命中率分母 = input + cache_create。
        input_tokens: input_uncached + cached,
        output_tokens: output,
        reasoning_tokens: reasoning,
        cache_read_tokens: cached,
        cache_write_tokens: cache_create,
        error_type,
        error_code,
        // 云槽位无 proxy：出错且 summary 未给 token 时，明确标成“Token 用量未知”，
        // 让 Others 聚合不会把 0 当成真实用量。
        error_message: if status == "error" && !has_tokens {
            Some("Token 用量未知".to_string())
        } else {
            None
        },
    })
}

fn normalize_harness(raw: &str) -> String {
    let s = raw.trim().to_lowercase();
    if s.is_empty() {
        return "unknown".to_string();
    }
    if s.contains("antigravity") || s == "agy" {
        "antigravity".to_string()
    } else if s.contains("claude") {
        "claude".to_string()
    } else if s.contains("zcode") {
        "zcode".to_string()
    } else if s.contains("codex") {
        "codex".to_string()
    } else if s.contains("workbuddy") || s.contains("codebuddy") {
        "workbuddy".to_string()
    } else if s.contains("doubao") || s.contains("豆包") {
        "doubao".to_string()
    } else if s.contains("dsh") {
        "dsh".to_string()
    } else {
        s
    }
}

fn infer_harness_from_tag(tag: &str) -> String {
    normalize_harness(tag)
}

fn target_source_for_harness(harness: &str) -> &'static str {
    match harness {
        "dsh" => "dsh",
        "claude" => "claude",
        "zcode" => "zcode",
        "codex" => "codex",
        "antigravity" => "antigravity",
        _ => "others",
    }
}

fn display_harness_label(harness: &str, label: &str) -> String {
    // 豆包工作的 summary label 历史上写作「豆包工作 (Doubao CLI)」；
    // 统一成短名称，避免筛选芯片、客户端配色与首列宽度都按长名称处理。
    if harness == "doubao" {
        return "豆包工作".to_string();
    }
    if !label.trim().is_empty() {
        return label.trim().to_string();
    }
    match harness {
        "dsh" => "DSH",
        "claude" => "Claude Code",
        "zcode" => "ZCode",
        "codex" => "Codex",
        "workbuddy" => "WorkBuddy",
        "doubao" => "豆包工作",
        "antigravity" => "Antigravity",
        other => other,
    }
    .to_string()
}

fn default_model_for_harness(harness: &str) -> String {
    match harness {
        "doubao" => "person-deepseek-v4-1-flash-261017".to_string(),
        _ => "deepseek-v4.1-flash".to_string(),
    }
}

fn clean_round(raw: &str, name_hint: &str) -> String {
    let combined = format!("{} {}", raw.to_lowercase(), name_hint.to_lowercase());
    if combined.contains("ring-open") {
        "ring-open".to_string()
    } else if combined.contains("tank") {
        "tank".to_string()
    } else if combined.contains("ring") {
        "ring".to_string()
    } else if raw.trim().is_empty() {
        "run".to_string()
    } else {
        raw.trim().to_lowercase().replace(' ', "-")
    }
}

fn extract_episode(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'e' && bytes[i + 1] == b'p' && bytes[i + 2].is_ascii_digit() {
            let start = i;
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            return Some(lower[start..j].to_string());
        }
        i += 1;
    }
    None
}

fn parse_run_id_time(prefix: &str) -> Option<String> {
    let dt = chrono::NaiveDateTime::parse_from_str(prefix, "%Y%m%d-%H%M%S").ok()?;
    Some(dt.format("%m-%d %H:%M").to_string())
}

fn format_bench_title(episode: &Option<String>, round: &str, label: &str, short_time: &str) -> String {
    let mut parts = vec!["AI Bench".to_string()];
    if let Some(ep) = episode {
        parts.push(ep.clone());
    }
    parts.push(round.to_string());
    parts.push(label.to_string());
    if !short_time.is_empty() {
        parts.push(short_time.to_string());
    }
    parts.join(" · ")
}

fn sanitize_key(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

fn parse_iso_ms(s: &str) -> Option<i64> {
    let t = s.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp_millis());
    }
    // .NET 有时输出 7 位小数；截断到 3 位再试
    if let Some(dot) = t.find('.') {
        let rest = &t[dot + 1..];
        let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 3 {
            let mut norm = String::new();
            norm.push_str(&t[..dot + 4]);
            norm.push_str(&rest[digits..]);
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&norm) {
                return Some(dt.timestamp_millis());
            }
        }
    }
    None
}

pub fn is_benchmark_session_id(session_id: &str) -> bool {
    session_id.starts_with(BENCH_SESSION_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bench-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_v2_proxy_and_writes_native_and_others() {
        let dir = temp_dir("v2");
        let root = dir.join("telemetry");
        let run = root.join("20261225-191335-ep01-ring-open-v2-complete");
        fs::create_dir_all(run.join("runs")).unwrap();
        fs::write(
            run.join("manifest.json"),
            r#"{"run_id":"20261225-191335-ep01-ring-open-v2-complete","round":"ring-open","started_at":"2026-12-25T11:13:43Z"}"#,
        )
        .unwrap();
        fs::write(
            run.join("summary.json"),
            r#"{"agents":[
                {"tag":"p1-dsh","agent":"dsh","label":"DSH","req_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","start_iso":"2026-12-25T11:13:43Z","end_iso":"2026-12-25T11:15:00Z","exit_code":0,"input_uncached_tokens":100,"cached_tokens":50,"output_tokens":20,"total_billed_input_tokens":150},
                {"tag":"p5-workbuddy","agent":"workbuddy","label":"WorkBuddy","req_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","start_iso":"2026-12-25T11:13:43Z","end_iso":"2026-12-25T11:20:00Z","exit_code":0},
                {"tag":"p6-doubao","agent":"doubao","label":"豆包工作","req_model":"person-deepseek-v4-1-flash-261017","start_iso":"2026-12-25T11:13:44Z","end_iso":"2026-12-25T11:31:08Z","exit_code":0,"wall_ms":1044121,"quota_exhausted":false}
            ]}"#,
        )
        .unwrap();
        fs::write(
            run.join("proxy-p1-dsh.jsonl"),
            r#"{"seq":1,"agent":"p1-dsh","start_iso":"2026-12-25T11:13:44.000Z","end_iso":"2026-12-25T11:13:46.000Z","duration_ms":2000,"ttft_ms":500,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":100,"cached_tokens":50,"cache_creation_tokens":0,"output_tokens":20,"reasoning_tokens":5}"#,
        )
        .unwrap();
        fs::write(
            run.join("proxy-p5-workbuddy.jsonl"),
            r#"{"seq":1,"agent":"p5-workbuddy","start_iso":"2026-12-25T11:13:44.000Z","end_iso":"2026-12-25T11:13:45.000Z","duration_ms":1000,"ttft_ms":300,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":10,"cached_tokens":0,"cache_creation_tokens":0,"output_tokens":2,"reasoning_tokens":0}"#,
        )
        .unwrap();
        fs::write(
            dir.join("bench.json"),
            serde_json::json!({"root": root.to_string_lossy()}).to_string(),
        )
        .unwrap();

        let index = dir.join("index.sqlite");
        let mut idx = BenchIndexer::new(dir.clone(), index.clone());
        let st = idx.ensure_fresh(true).unwrap();
        assert!(st.available, "{st:?}");
        assert_eq!(st.requests, 3, "dsh proxy + workbuddy proxy + doubao synthetic");
        let conn = Connection::open(&index).unwrap();
        ensure_tables(&conn).unwrap();
        crate::others::ensure_tables(&conn).unwrap();
        let dsh: i64 = conn
            .query_row("SELECT COUNT(*) FROM bench_model_usage WHERE target_source='dsh'", [], |r| r.get(0))
            .unwrap();
        let ot: i64 = conn
            .query_row("SELECT COUNT(*) FROM others_model_usage WHERE session_id LIKE 'bench:%'", [], |r| r.get(0))
            .unwrap();
        assert_eq!((dsh, ot), (1, 2));
        let (dsh_input, dsh_cached): (i64, i64) = conn
            .query_row(
                "SELECT input_tokens, cache_read_input_tokens FROM bench_model_usage WHERE target_source='dsh'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (dsh_input, dsh_cached),
            (150, 50),
            "unified input_tokens must include cache_read (100 uncached + 50 cached)"
        );
        let unknown: String = conn
            .query_row(
                "SELECT COALESCE(error_code,'') FROM others_model_usage WHERE session_id LIKE '%doubao%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unknown, "tokens_unknown");
        let title: String = conn
            .query_row(
                "SELECT title FROM bench_session WHERE target_source='dsh' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(title.contains("12-25 19:13"), "bench title should include run time: {title}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_smoke_and_incomplete_by_default() {
        let dir = temp_dir("filters");
        let root = dir.join("telemetry");
        let smoke = root.join("20261225-164603-_example-ring-open-smoke");
        fs::create_dir_all(smoke.join("runs")).unwrap();
        fs::write(
            smoke.join("manifest.json"),
            r#"{"run_id":"20261225-164603-_example-ring-open-smoke","round":"smoke"}"#,
        )
        .unwrap();
        fs::write(smoke.join("summary.json"), r#"{"slots":[]}"#).unwrap();
        let incomplete = root.join("20261225-195735-ep01-tank-v3-complete");
        fs::create_dir_all(incomplete.join("runs")).unwrap();
        fs::write(incomplete.join("manifest.json"), r#"{"run_id":"x","round":"tank"}"#).unwrap();
        fs::write(
            dir.join("bench.json"),
            serde_json::json!({"root": root.to_string_lossy()}).to_string(),
        )
        .unwrap();
        let index = dir.join("index.sqlite");
        let mut idx = BenchIndexer::new(dir.clone(), index.clone());
        let st = idx.ensure_fresh(true).unwrap();
        assert_eq!(st.requests, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_incomplete_run_emits_live_slot_and_placeholder() {
        let dir = temp_dir("active-incomplete");
        let root = dir.join("telemetry");
        let run_id = "20261225-210000-ep01-active";
        let run = root.join(run_id);
        fs::create_dir_all(run.join("runs")).unwrap();
        fs::write(
            run.join("manifest.json"),
            serde_json::json!({
                "run_id": run_id,
                "round": "ring-open",
                "started_at": "2026-12-25T13:00:00Z"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            run.join("proxy-p1-dsh.jsonl"),
            r#"{"seq":1,"agent":"p1-dsh","start_iso":"2026-12-25T13:00:01.000Z","end_iso":"2026-12-25T13:00:03.000Z","duration_ms":2000,"ttft_ms":500,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":100,"cached_tokens":0,"cache_creation_tokens":0,"output_tokens":20,"reasoning_tokens":5}"#,
        )
        .unwrap();
        fs::write(run.join("proxy-p2-claude.jsonl"), "").unwrap();
        fs::write(
            dir.join("bench.json"),
            serde_json::json!({"root": root.to_string_lossy()}).to_string(),
        )
        .unwrap();
        let index = dir.join("index.sqlite");
        let mut idx = BenchIndexer::new(dir.clone(), index.clone());
        let st = idx.ensure_fresh(true).unwrap();
        assert_eq!(st.requests, 2, "completed proxy + running placeholder: {st:?}");
        assert_eq!(st.sessions, 2);
        let live = idx.live_snapshot();
        assert_eq!(live.slots.len(), 2);
        assert!(live.slots.iter().any(|s| s.target_source == "dsh"));
        assert!(live.slots.iter().any(|s| s.target_source == "claude"));
        let conn = Connection::open(&index).unwrap();
        let running: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bench_model_usage WHERE status='running'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(running, 1);
        drop(conn);

        let dsh_ver = idx.source_versions[0];
        let claude_ver = idx.source_versions[1];
        let proxy = run.join("proxy-p1-dsh.jsonl");
        let mut content = fs::read_to_string(&proxy).unwrap();
        content.push_str(
            r#"
{"seq":2,"agent":"p1-dsh","start_iso":"2026-12-25T13:00:04.000Z","end_iso":"2026-12-25T13:00:06.000Z","duration_ms":2000,"ttft_ms":500,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":10,"cached_tokens":0,"cache_creation_tokens":0,"output_tokens":2,"reasoning_tokens":0}"#,
        );
        fs::write(&proxy, content).unwrap();
        idx.ensure_fresh(true).unwrap();
        assert!(idx.source_versions[0] > dsh_ver, "DSH partition version should bump");
        assert_eq!(
            idx.source_versions[1], claude_ver,
            "Claude partition version must stay stable when only DSH proxy changes"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_no_proxy_doubao_manifest_emits_running_slot_only_when_process_matches() {
        let dir = temp_dir("active-doubao");
        let root = dir.join("telemetry");
        let run_id = "20261225-223404-ep01-tank-v4-doubao";
        let run = root.join(run_id);
        fs::create_dir_all(run.join("runs")).unwrap();
        let started_iso = "2026-12-25T14:34:04.3496342+00:00";
        fs::write(
            run.join("manifest.json"),
            serde_json::json!({
                "run_id": run_id,
                "round": "tank",
                "task_kind": "tank",
                "started_at": started_iso,
                "agents": ["doubao"],
                "model_id": "deepseek-v4.1-flash",
                "doubao_model": "person-deepseek-v4-1-flash-261017",
                "mode": "single-doubao-credits"
            })
            .to_string(),
        )
        .unwrap();
        let rd = RunDir {
            dir: run.clone(),
            parent_dir: None,
            proxy_suffix: None,
            round_override: None,
            v3: false,
        };
        let cfg = BenchConfig {
            root: Some(root.clone()),
            include_smoke: false,
            include_incomplete: false,
        };
        let started_ms = parse_iso_ms(started_iso).unwrap();

        // 启动即中断的空目录（没有匹配进程）不生成运行态。
        assert!(parse_run(&rd, &cfg, Some(&[])).unwrap().is_none());

        // 另一个启动尝试的进程时间偏差过大，也不能把旧空目录误认成当前运行。
        let stale = [LiveProcess {
            exe: "doubao.exe".to_string(),
            started_at: started_ms - 40_000,
        }];
        assert!(parse_run(&rd, &cfg, Some(&stale)).unwrap().is_none());

        // manifest.started_at 与真实 doubao.exe 创建时间对齐 → 生成 running 占位行。
        let procs = [LiveProcess {
            exe: "doubao.exe".to_string(),
            started_at: started_ms + 900,
        }];
        let parsed = parse_run(&rd, &cfg, Some(&procs))
            .unwrap()
            .expect("active doubao run");
        assert_eq!(parsed.slots.len(), 1);
        let slot = &parsed.slots[0];
        assert_eq!(slot.target_source, "others");
        assert_eq!(slot.client_name, "豆包工作");
        assert!(slot.live && slot.live_process);
        assert_eq!(slot.rows.len(), 1);
        assert_eq!(slot.rows[0].status, "running");
        assert_eq!(slot.rows[0].model_id, "person-deepseek-v4-1-flash-261017");
        assert_eq!(slot.rows[0].started_at, started_ms);

        // 收卷后 summary/meta 出现，running 占位行被真实完成行替换。
        fs::write(
            run.join("runs/p6-doubao.meta.json"),
            serde_json::json!({
                "tag": "p6-doubao",
                "agent": "doubao",
                "exit_code": 0,
                "start_iso": started_iso,
                "end_iso": "2026-12-25T14:50:00+00:00",
                "wall_ms": 955000,
                "model": "person-deepseek-v4-1-flash-261017"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            run.join("summary.json"),
            serde_json::json!({
                "agents": [{
                    "tag": "p6-doubao",
                    "agent": "doubao",
                    "label": "豆包工作 (Doubao CLI)",
                    "executed": true,
                    "req_model": "person-deepseek-v4-1-flash-261017",
                    "start_iso": started_iso,
                    "end_iso": "2026-12-25T14:50:00+00:00",
                    "wall_ms": 955000,
                    "exit_code": 0
                }]
            })
            .to_string(),
        )
        .unwrap();
        let finished = parse_run(&rd, &cfg, Some(&procs))
            .unwrap()
            .expect("finished doubao run");
        assert_eq!(finished.slots.len(), 1);
        assert!(!finished.slots[0].live);
        assert_eq!(finished.slots[0].client_name, "豆包工作");
        assert_eq!(finished.slots[0].rows[0].status, "completed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_bench_live_feeds_running_sessions_and_page_ids() {
        let dir = temp_dir("active-live");
        let root = dir.join("telemetry");
        let run_id = "20261225-210100-ep01-active-live";
        let run = root.join(run_id);
        fs::create_dir_all(run.join("runs")).unwrap();
        fs::write(
            run.join("manifest.json"),
            serde_json::json!({
                "run_id": run_id,
                "round": "ring-open",
                "started_at": "2026-12-25T13:00:00Z"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            run.join("proxy-p1-dsh.jsonl"),
            r#"{"seq":1,"agent":"p1-dsh","start_iso":"2026-12-25T13:00:01.000Z","end_iso":"2026-12-25T13:00:03.000Z","duration_ms":2000,"ttft_ms":500,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":100,"cached_tokens":0,"cache_creation_tokens":0,"output_tokens":20,"reasoning_tokens":5}"#,
        )
        .unwrap();
        fs::write(run.join("proxy-p2-claude.jsonl"), "").unwrap();
        fs::write(
            dir.join("bench.json"),
            serde_json::json!({"root": root.to_string_lossy()}).to_string(),
        )
        .unwrap();
        let index = dir.join("index.sqlite");
        let mut idx = BenchIndexer::new(dir.clone(), index.clone());
        idx.ensure_fresh(true).unwrap();
        {
            let conn = Connection::open(&index).unwrap();
            ensure_tables(&conn).unwrap();
            crate::others::ensure_tables(&conn).unwrap();
            crate::dsh::ensure_tables(&conn).unwrap();
            crate::claude::ensure_tables(&conn).unwrap();
            crate::antigravity::ensure_tables(&conn).unwrap();
            crate::codex::ensure_tables(&conn).unwrap();
            crate::hermes::ensure_tables(&conn).unwrap();
            crate::mimo::ensure_tables(&conn).unwrap();
            crate::zcode_history::ensure_tables(&conn).unwrap();
            crate::zcode_live::ensure_tables(&conn).unwrap();
        }
        let mut engine = crate::analytics::AnalyticsEngine::new();
        engine
            .sync_partitions(
                &index,
                [1u64; crate::analytics::PART_COUNT],
                crate::types::DataScope::Benchmark,
            )
            .unwrap();
        engine.set_bench_live(idx.live_snapshot());
        let now = crate::queries::now_ms();
        let live = engine.query_live_sessions(crate::sources::SourceFilter::All, now);
        let dsh_root = format!("dsh:bench:{run_id}:p1-dsh");
        let cc_root = format!("cc:bench:{run_id}:p2-claude");
        assert_eq!(live.main_active_count, 2, "{live:?}");
        assert_eq!(live.total_active_threads, 2);
        assert!(live
            .sessions
            .iter()
            .any(|s| s.root_session_id == dsh_root && s.main_running && !s.is_grace));
        assert!(live
            .sessions
            .iter()
            .any(|s| s.root_session_id == cc_root && s.main_running && !s.is_grace));
        let filters = crate::types::RequestLogFilters {
            status: Some("running".to_string()),
            ..Default::default()
        };
        let (total, ids, _totals) = engine
            .query_request_log_page_ids(
                &crate::types::Range::default(),
                crate::sources::SourceFilter::All,
                &filters,
                &live,
                1,
                15,
                now,
                None,
            )
            .expect("precomputed running page");
        assert_eq!(total, 2);
        assert!(ids.contains(&dsh_root));
        assert!(ids.contains(&cc_root));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloud_summary_prompt_includes_cache_read_for_hit_rate() {
        let mut seed = empty_seed("p6-doubao", "doubao");
        seed.summary = Some(serde_json::json!({
            "tag": "p6-doubao",
            "agent": "doubao",
            "executed": true,
            "req_model": "m",
            "start_iso": "2026-12-25T11:13:44Z",
            "end_iso": "2026-12-25T11:14:00Z",
            "input_uncached_tokens": 100,
            "cached_tokens": 50,
            "cache_creation_tokens": 10,
            "output_tokens": 20,
            "exit_code": 0
        }));
        let row = cloud_summary_row(&seed, "doubao", "m", "").expect("cloud row");
        assert_eq!(row.input_tokens, 150, "input must include cache_read");
        assert_eq!(row.cache_read_tokens, 50);
        assert_eq!(row.cache_write_tokens, 10);
        let prompt = row.input_tokens + row.cache_write_tokens;
        assert_eq!(prompt, 160);
        assert!((row.cache_read_tokens as f64 / prompt as f64 - 0.3125).abs() < 1e-9);
    }

    #[test]
    fn parses_iso_fractional() {
        assert!(parse_iso_ms("2026-12-25T11:13:43.7157341+00:00").is_some());
        assert!(parse_iso_ms("2026-12-25T11:13:43Z").is_some());
    }

    #[test]
    fn cloud_timeout_without_tokens_marks_error_and_token_unknown() {
        let mut seed = empty_seed("p6-doubao", "doubao");
        seed.summary = Some(serde_json::json!({
            "tag": "p6-doubao",
            "agent": "doubao",
            "executed": true,
            "req_model": "person-deepseek-v4-1-flash-261017",
            "start_iso": "2026-12-25T11:13:44Z",
            "end_iso": "2026-12-25T11:31:08Z",
            "wall_ms": 1044000,
            "exit_code": 124
        }));
        let row = cloud_summary_row(&seed, "doubao", "m", "").expect("cloud row");
        assert_eq!(row.status, "error");
        assert_eq!(row.error_type.as_deref(), Some("timeout"));
        assert_eq!(row.error_code.as_deref(), Some("exit_124"));
        assert_eq!(row.error_message.as_deref(), Some("Token 用量未知"));
        assert_eq!(row.duration_ms, Some(1_044_000));
    }

    #[test]
    fn skips_unexecuted_slot_even_with_stale_proxy() {
        let dir = temp_dir("unexecuted");
        let root = dir.join("telemetry");
        let run = root.join("20261225-191335-ep01-ring-open-v2-complete");
        fs::create_dir_all(run.join("runs")).unwrap();
        fs::write(
            run.join("manifest.json"),
            r#"{"run_id":"20261225-191335-ep01-ring-open-v2-complete","round":"ring-open","started_at":"2026-12-25T11:13:43Z"}"#,
        )
        .unwrap();
        fs::write(
            run.join("summary.json"),
            r#"{"agents":[
                {"tag":"p1-dsh","agent":"dsh","label":"DSH","executed":false,"req_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","start_iso":"2026-12-25T11:13:43Z","end_iso":"2026-12-25T11:15:00Z","input_uncached_tokens":100,"output_tokens":20},
                {"tag":"p5-workbuddy","agent":"workbuddy","label":"WorkBuddy","executed":true,"req_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","start_iso":"2026-12-25T11:13:43Z","end_iso":"2026-12-25T11:20:00Z"}
            ]}"#,
        )
        .unwrap();
        fs::write(
            run.join("proxy-p1-dsh.jsonl"),
            r#"{"seq":1,"agent":"p1-dsh","start_iso":"2026-12-25T11:13:44.000Z","end_iso":"2026-12-25T11:13:46.000Z","duration_ms":2000,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":100,"output_tokens":20}"#,
        )
        .unwrap();
        fs::write(
            run.join("proxy-p5-workbuddy.jsonl"),
            r#"{"seq":1,"agent":"p5-workbuddy","start_iso":"2026-12-25T11:13:44.000Z","end_iso":"2026-12-25T11:13:45.000Z","duration_ms":1000,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":10,"output_tokens":2}"#,
        )
        .unwrap();
        fs::write(
            dir.join("bench.json"),
            serde_json::json!({"root": root.to_string_lossy()}).to_string(),
        )
        .unwrap();

        let index = dir.join("index.sqlite");
        let mut idx = BenchIndexer::new(dir.clone(), index.clone());
        let st = idx.ensure_fresh(true).unwrap();
        assert_eq!(st.requests, 1, "executed=false slot must be skipped: {st:?}");
        let conn = Connection::open(&index).unwrap();
        let dsh: i64 = conn
            .query_row("SELECT COUNT(*) FROM bench_model_usage WHERE target_source='dsh'", [], |r| r.get(0))
            .unwrap();
        let wb: i64 = conn
            .query_row("SELECT COUNT(*) FROM others_model_usage WHERE session_id LIKE '%workbuddy%'", [], |r| r.get(0))
            .unwrap();
        assert_eq!((dsh, wb), (0, 1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefers_parent_12way_proxy_over_child_copies() {
        let dir = temp_dir("12way");
        let root = dir.join("telemetry");
        let parent = root.join("20261224-235841-ep01-12way-max");
        for round in ["ring", "tank"] {
            fs::create_dir_all(parent.join(round).join("runs")).unwrap();
            fs::write(
                parent.join(round).join("summary.json"),
                format!(
                    r#"{{"agents":[{{"tag":"p1-dsh","agent":"dsh","label":"DSH","executed":true,"req_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","start_iso":"2026-12-24T15:59:00Z","end_iso":"2026-12-24T16:10:00Z","exit_code":0}}]}}"#
                ),
            )
            .unwrap();
            // 子目录副本故意多写一条，用于验证父目录 canonical proxy 优先。
            fs::write(
                parent.join(round).join("proxy-p1-dsh.jsonl"),
                r#"{"seq":1,"agent":"p1-dsh","start_iso":"2026-12-24T15:59:01.000Z","end_iso":"2026-12-24T15:59:02.000Z","duration_ms":1000,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":999,"output_tokens":9}
{"seq":2,"agent":"p1-dsh","start_iso":"2026-12-24T15:59:03.000Z","end_iso":"2026-12-24T15:59:04.000Z","duration_ms":1000,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":999,"output_tokens":9}"#,
            )
            .unwrap();
        }
        fs::write(
            parent.join("manifest.json"),
            r#"{"run_id":"20261224-235841-ep01-12way-max"}"#,
        )
        .unwrap();
        fs::write(
            parent.join("proxy-p1-dsh-ring.jsonl"),
            r#"{"seq":1,"agent":"p1-dsh-ring","start_iso":"2026-12-24T15:59:01.000Z","end_iso":"2026-12-24T15:59:02.000Z","duration_ms":1000,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":100,"output_tokens":10}"#,
        )
        .unwrap();
        fs::write(
            parent.join("proxy-p1-dsh-tank.jsonl"),
            r#"{"seq":2,"agent":"p1-dsh-tank","start_iso":"2026-12-24T16:09:01.000Z","end_iso":"2026-12-24T16:09:02.000Z","duration_ms":1000,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":200,"output_tokens":20}"#,
        )
        .unwrap();
        fs::write(
            dir.join("bench.json"),
            serde_json::json!({"root": root.to_string_lossy()}).to_string(),
        )
        .unwrap();

        let index = dir.join("index.sqlite");
        let mut idx = BenchIndexer::new(dir.clone(), index.clone());
        let st = idx.ensure_fresh(true).unwrap();
        assert_eq!(st.requests, 2, "must use parent ring/tank proxies only: {st:?}");
        let conn = Connection::open(&index).unwrap();
        let total_in: i64 = conn
            .query_row("SELECT COALESCE(SUM(input_tokens), 0) FROM bench_model_usage WHERE target_source='dsh'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_in, 300, "parent proxy tokens (100+200), not child copies (999)");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn analytics_scope_merges_bench_into_native_and_others() {
        let dir = temp_dir("analytics-scope");
        let root = dir.join("telemetry");
        let run = root.join("20261225-191335-ep01-ring-open-v2-complete");
        fs::create_dir_all(run.join("runs")).unwrap();
        fs::write(
            run.join("manifest.json"),
            r#"{"run_id":"20261225-191335-ep01-ring-open-v2-complete","round":"ring-open","started_at":"2026-12-25T11:13:43Z"}"#,
        )
        .unwrap();
        fs::write(
            run.join("summary.json"),
            r#"{"agents":[
                {"tag":"p1-dsh","agent":"dsh","label":"DSH","executed":true,"req_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","start_iso":"2026-12-25T11:13:43Z","end_iso":"2026-12-25T11:15:00Z","exit_code":0},
                {"tag":"p3-zcode","agent":"zcode","label":"ZCode","executed":true,"req_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","start_iso":"2026-12-25T11:13:43Z","end_iso":"2026-12-25T11:16:00Z","exit_code":0},
                {"tag":"p5-workbuddy","agent":"workbuddy","label":"WorkBuddy","executed":true,"req_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","start_iso":"2026-12-25T11:13:43Z","end_iso":"2026-12-25T11:20:00Z","exit_code":0},
                {"tag":"p6-doubao","agent":"doubao","label":"豆包工作","executed":true,"req_model":"person-deepseek-v4-1-flash-261017","start_iso":"2026-12-25T11:13:44Z","end_iso":"2026-12-25T11:31:08Z","exit_code":0,"wall_ms":1044121}
            ]}"#,
        )
        .unwrap();
        fs::write(
            run.join("proxy-p1-dsh.jsonl"),
            r#"{"seq":1,"agent":"p1-dsh","start_iso":"2026-12-25T11:13:44.000Z","end_iso":"2026-12-25T11:13:46.000Z","duration_ms":2000,"ttft_ms":500,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":100,"cached_tokens":50,"cache_creation_tokens":0,"output_tokens":20,"reasoning_tokens":5}"#,
        )
        .unwrap();
        fs::write(
            run.join("proxy-p3-zcode.jsonl"),
            r#"{"seq":1,"agent":"p3-zcode","start_iso":"2026-12-25T11:13:44.000Z","end_iso":"2026-12-25T11:13:47.000Z","duration_ms":3000,"ttft_ms":700,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":300,"cached_tokens":0,"cache_creation_tokens":0,"output_tokens":30,"reasoning_tokens":3}"#,
        )
        .unwrap();
        fs::write(
            run.join("proxy-p5-workbuddy.jsonl"),
            r#"{"seq":1,"agent":"p5-workbuddy","start_iso":"2026-12-25T11:13:44.000Z","end_iso":"2026-12-25T11:13:45.000Z","duration_ms":1000,"ttft_ms":300,"req_model":"deepseek-v4.1-flash","resp_model":"deepseek-v4.1-flash","upstream_channel":"workbuddy-relay-openai","http_status":200,"usage_seen":true,"input_uncached_tokens":10,"cached_tokens":0,"cache_creation_tokens":0,"output_tokens":2,"reasoning_tokens":0}"#,
        )
        .unwrap();
        fs::write(
            dir.join("bench.json"),
            serde_json::json!({"root": root.to_string_lossy()}).to_string(),
        )
        .unwrap();

        let index = dir.join("index.sqlite");
        let mut idx = BenchIndexer::new(dir.clone(), index.clone());
        idx.ensure_fresh(true).unwrap();

        // 补齐各原生源表结构，并写入一条原生 DSH 日常调用，验证 All = 原生 + benchmark。
        {
            let conn = Connection::open(&index).unwrap();
            ensure_tables(&conn).unwrap();
            crate::others::ensure_tables(&conn).unwrap();
            crate::dsh::ensure_tables(&conn).unwrap();
            crate::claude::ensure_tables(&conn).unwrap();
            crate::antigravity::ensure_tables(&conn).unwrap();
            crate::codex::ensure_tables(&conn).unwrap();
            crate::hermes::ensure_tables(&conn).unwrap();
            crate::mimo::ensure_tables(&conn).unwrap();
            crate::zcode_history::ensure_tables(&conn).unwrap();
            crate::zcode_live::ensure_tables(&conn).unwrap();
            conn.execute_batch(
                "INSERT INTO dsh_session(id,raw_id,parent_id,directory,title,task_type,origin,agent,time_created,time_updated)
                 VALUES('native-dsh', 'native-dsh', NULL, 'C:\\work\\native', 'Native DSH', 'interactive', NULL, 'main', 1000, 1000);
                 INSERT INTO dsh_model_usage(
                    id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,duration_ms,
                    time_to_first_token_ms,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens,
                    reasoning_tokens,retry_count,cancelled_by_user,context_exceeded,error_type,error_code,error_message
                 ) VALUES(
                    'native-dsh-mu','native-dsh',1,1,'native-model','dsh:workbuddy','main','completed',
                    3000,4000,1000,200,30,40,0,0,0,0,0,0,NULL,NULL,NULL
                 );
                 INSERT INTO zcode_live_session(id,parent_id,directory,title,task_type)
                 VALUES('native-zc', NULL, 'C:\\work\\native-zc', 'Native ZCode', 'interactive');
                 INSERT INTO zcode_history_model_usage(
                    id,session_id,model_id,provider_id,agent,status,started_at,duration_ms,time_to_first_token_ms,
                    input_tokens,output_tokens,reasoning_tokens,cache_read_input_tokens,cache_creation_input_tokens,
                    retry_count,cancelled_by_user,context_exceeded,error_type,error_code,error_message
                 ) VALUES(
                    'native-zc-mu','native-zc','native-model','zc:workbuddy','main','completed',
                    5000,1000,200,50,60,0,0,0,0,0,0,NULL,NULL,NULL
                 );",
            )
            .unwrap();
        }

        let pricing_path = dir.join("pricing.json");
        let names = std::collections::HashMap::new();
        let now = crate::queries::now_ms();
        let range = crate::types::Range::default();
        let versions = [1u64; crate::analytics::PART_COUNT];
        let mut engine = crate::analytics::AnalyticsEngine::new();

        engine
            .sync_partitions(&index, versions, crate::types::DataScope::All)
            .unwrap();
        let all = engine.query_dashboard(
            versions,
            &range,
            crate::sources::SourceFilter::All,
            crate::types::DataScope::All,
            &pricing_path,
            &names,
            None,
            now,
            vec![],
            vec![],
        );
        assert_eq!(
            all.summary.requests, 6,
            "All = 2 native + 4 bench; got requests={} sessions={} sources={:?}",
            all.summary.requests, all.summary.sessions, all.source_totals
        );
        assert_eq!(all.summary.sessions, 6);
        let dsh_all = all
            .source_totals
            .iter()
            .find(|s| s.source == "dsh")
            .expect("dsh total");
        let zc_all = all
            .source_totals
            .iter()
            .find(|s| s.source == "zcode")
            .expect("zcode total");
        let others_all = all
            .source_totals
            .iter()
            .find(|s| s.source == "others")
            .expect("others total");
        assert_eq!(dsh_all.requests, 2, "DSH total must include its benchmark call");
        assert_eq!(zc_all.requests, 2, "ZCode total must include its benchmark call");
        assert_eq!(others_all.requests, 2, "WorkBuddy + Doubao benchmark in Others");

        engine
            .sync_partitions(&index, versions, crate::types::DataScope::Benchmark)
            .unwrap();
        let bench = engine.query_dashboard(
            versions,
            &range,
            crate::sources::SourceFilter::All,
            crate::types::DataScope::Benchmark,
            &pricing_path,
            &names,
            None,
            now,
            vec![],
            vec![],
        );
        assert_eq!(bench.summary.requests, 4);
        assert_eq!(bench.summary.sessions, 4);
        assert_eq!(
            bench.source_totals.iter().find(|s| s.source == "dsh").unwrap().requests,
            1
        );
        assert_eq!(
            bench.source_totals.iter().find(|s| s.source == "zcode").unwrap().requests,
            1
        );
        assert_eq!(
            bench.source_totals.iter().find(|s| s.source == "others").unwrap().requests,
            2
        );

        engine
            .sync_partitions(&index, versions, crate::types::DataScope::Native)
            .unwrap();
        let native = engine.query_dashboard(
            versions,
            &range,
            crate::sources::SourceFilter::All,
            crate::types::DataScope::Native,
            &pricing_path,
            &names,
            None,
            now,
            vec![],
            vec![],
        );
        assert_eq!(native.summary.requests, 2);
        assert_eq!(native.summary.sessions, 2);
        assert_eq!(
            native.source_totals.iter().find(|s| s.source == "dsh").unwrap().requests,
            1
        );
        assert_eq!(
            native.source_totals.iter().find(|s| s.source == "zcode").unwrap().requests,
            1
        );
        assert!(native.source_totals.iter().all(|s| s.source != "others"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires local D:\\ai-bench\\telemetry"]
    fn real_telemetry_smoke() {
        let root = PathBuf::from(
            std::env::var("AI_BENCH_TELEMETRY_ROOT")
                .unwrap_or_else(|_| r"D:\ai-bench\telemetry".to_string()),
        );
        if !root.exists() {
            eprintln!("skip: telemetry root not found: {}", root.display());
            return;
        }
        let dir = temp_dir("real");
        fs::write(
            dir.join("bench.json"),
            serde_json::json!({"root": root.to_string_lossy()}).to_string(),
        )
        .unwrap();
        let index = dir.join("index.sqlite");
        let mut idx = BenchIndexer::new(dir.clone(), index.clone());
        let st = idx.ensure_fresh(true).unwrap();
        eprintln!("real telemetry stats: {st:?}");
        assert!(st.available, "real telemetry should index: {st:?}");
        assert!(st.runs >= 7, "expected formal runs, got {st:?}");
        assert!(st.sessions >= 38, "expected executed slots, got {st:?}");
        assert!(st.requests >= 2200, "expected proxy + cloud calls, got {st:?}");
        let conn = Connection::open(&index).unwrap();
        let bench_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM bench_model_usage", [], |r| r.get(0))
            .unwrap();
        let other_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM others_model_usage WHERE session_id LIKE 'bench:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let (input, cached, output, reasoning): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT COALESCE(SUM(input_tokens),0), COALESCE(SUM(cache_read_input_tokens),0),
                        COALESCE(SUM(output_tokens),0), COALESCE(SUM(COALESCE(reasoning_tokens,0)),0)
                 FROM (
                   SELECT input_tokens, cache_read_input_tokens, output_tokens, reasoning_tokens
                   FROM bench_model_usage
                   UNION ALL
                   SELECT input_tokens, cache_read_input_tokens, output_tokens, reasoning_tokens
                   FROM others_model_usage WHERE session_id LIKE 'bench:%'
                 )",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        eprintln!(
            "real telemetry rows: bench={bench_rows} others={other_rows} tokens: input={input} cached={cached} output={output} reasoning={reasoning}"
        );
        assert_eq!(bench_rows + other_rows, st.requests);
        let _ = fs::remove_dir_all(&dir);
    }
}
