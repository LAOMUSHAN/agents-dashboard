//! Codex 会话日志索引器。
//!
//! 数据源为 `~/.codex`（支持 `CODEX_HOME` 覆盖）下的：
//! - `sessions/**/*.jsonl[.zst]` 与 `archived_sessions/**/*.jsonl[.zst]`（含归档会话）
//! - `state_5.sqlite`（只读：补齐会话标题、子代理父子边 `thread_spawn_edges`）
//! - `backups_state/provider-sync/*/db/state_5.sqlite`（只读：还原曾被 Codex++ provider-sync
//!   改写的会话原始 `model_provider`，不作为 provider 准入过滤）
//!
//! 运行边界与 `dsh.rs` / `claude.rs` / `antigravity.rs` 一致：
//! - 没有常驻后台线程、定时器或文件 watcher；只在 `ensure_fresh` 被调用时工作。
//! - 调用方只在 App 运行、窗口可见时调用；App 退出后不再读盘。
//! - 只写共享索引库 `dsh-index.sqlite` 的 `codex_*` 表，源库与日志始终只读打开。
//!
//! 解析口径（按产品约束定稿）：
//! - **不限制 provider**：任意 `model_provider` 均入库，`provider_id` 保留会话记录的真实值；
//!   provider-sync 备份仅用于还原被改写的历史归属，不再把 `custom` 等来源整份剔除。
//! - **模型名缺失不丢真实用量**：优先 `turn_context.model`，缺失时回退 `token_usage_record.payload.model` 或最近模型，仍缺失记 `unknown`；全 0 空壳事件跳过。
//! - **含归档会话**（同时扫描 `sessions` 与 `archived_sessions`）。
//! - **首次建索引一次性并行扫完**（多核 LPT 调度 + 字节级快筛跳过大体积截图/工具回包正文）。
//! - Codex Responses usage 的 `input_tokens` 已含 `cached_input_tokens`、`output_tokens`
//!   已含 `reasoning_output_tokens`，直接写入不做二次叠加，仅对脏行做防御钳制。
//! - 分页续写文件（`<sid>_<part>.jsonl.zst`）按文件路径独立入账、共用 `session_id`；
//!   fork 文件（`forked_from_id != null`）按 UUIDv7 `turn_id < session_id` 与建文件瞬间回放窗
//!   跳过父会话重放前缀，只保留子线程真实新增调用。
//! - `duration_ms` 用上一条 `task_started`/用户消息/工具回包时间到本步 `token_usage_record`
//!   或末条 LLM 输出项时间戳反推，剔除旧版 `token_count` 滞后带入的工具执行耗时。
//! - `time_to_first_token_ms` 统一为「首 token（含思考段）」：优先取 `event_msg/item_completed`
//!   中本步首个 Reasoning / AgentMessage 项的 `started_at_ms` 减该步起点（真实首 token 时间，
//!   与 DSH / Claude 口径一致）；旧日志没有该字段时回退方案 A2：用末条思考项到末条正文/工具项
//!   的真实时间窗测得正文吐字速率 `v = (output - reasoning) / vis_dt`，再按
//!   `duration_ms - output / v` 得出等效首 token 耗时。

use crate::error::AppError;
use chrono::DateTime;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: &str = "2";
/// provider 解析口径迁移版本：首次升级时仅清空 skipped 跟踪行，让旧过滤漏掉的文件重新解析。
const PROVIDER_SCOPE_VERSION: &str = "all";
/// 会话身份解析口径迁移版本：新版 Codex fork 子智能体 rollout 在自身 session_meta 后回放父会话
/// session_meta，旧解析被父 meta 覆盖导致子会话并回父会话；升级后清空 codex_files 指纹触发全量
/// 重解析（不 bump SCHEMA_VERSION、不清历史账本）。
const SESSION_META_VERSION: &str = "1";
/// 工具判错口径迁移版本：升级后清空 codex_files 指纹触发全量重解析（不 bump SCHEMA_VERSION、
/// 不清历史账本）。v2：识别 `<tool> failed:`、`<tool> received invalid arguments` 与
/// `view_image` 的 `unable to locate image at ...`；v3：`exec_command` 的高置信预期非零退出
/// （diff 有差异、grep/rg 无匹配等）单列为 `expected_nonzero`，不进入工具报错。
const TOOL_STATUS_VERSION: &str = "3";
/// 首 token 口径迁移版本：升级后清空 codex_files 指纹触发全量重解析（不 bump SCHEMA_VERSION、
/// 不清历史账本）。v1：首 token 改为优先取 event_msg/item_completed 的 started_at_ms（本步
/// 首个 Reasoning / AgentMessage 项的开始时间，真实首 token、含思考段），旧日志回退方案 A2。
const FIRST_TOKEN_VERSION: &str = "1";
/// 单次 LLM 请求耗时上限（10 分钟）；超过视为审批等待或系统休眠，耗时记 NULL 避免拉偏速度
const MAX_LLM_DURATION_MS: i64 = 600_000;
/// 方案 A2 正文段测速门槛：过滤极短正文与时间戳量化噪声
const MIN_VIS_DECODE_MS: i64 = 200;
const MIN_VIS_DECODE_TOKENS: i64 = 20;
const MIN_VIS_SPEED_TPS: f64 = 5.0;
const MAX_VIS_SPEED_TPS: f64 = 1000.0;
/// 工具单次耗时上限（1 小时）
const MAX_TOOL_DURATION_MS: i64 = 3_600_000;
/// 无 turn_id 的旧版 fork 回放时间窗（毫秒）
const FORK_REPLAY_WINDOW_MS: i64 = 2_000;
/// 字节级快筛窗口：绝大部分元数据字段位于行首/行尾 512 字节内，避免反序列化数 MB base64
const FAST_EDGE_BYTES: usize = 512;

/// 发现本机 Codex 根目录（支持 `CODEX_HOME` 覆盖，供测试与自定义目录使用）。
pub fn default_codex_home() -> PathBuf {
    if let Ok(p) = std::env::var("CODEX_HOME") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codex")
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexStats {
    pub available: bool,
    pub sessions: i64,
    pub requests: i64,
    pub tools: i64,
    pub files: i64,
    pub indexed_at: i64,
    pub parsed_files: i64,
    pub full_rebuild: bool,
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
            full_rebuild: false,
            last_error: Some(message),
        }
    }
}

#[derive(Clone, Debug)]
struct ThreadMeta {
    title: String,
    cwd: String,
    model_provider: String,
    thread_source: Option<String>,
    agent_nickname: Option<String>,
    agent_role: Option<String>,
}

#[derive(Default)]
struct StateMeta {
    threads: HashMap<String, ThreadMeta>,
    /// child_thread_id -> parent_thread_id
    spawn_parents: HashMap<String, String>,
    /// 从最早的 provider-sync 备份还原的原始 model_provider（反制 Codex++ 批量改写 custom）
    original_providers: HashMap<String, String>,
    /// 当前 state_5.sqlite 的 (size, mtime) 指纹，用于增量检查是否需要同步标题/父子边
    state_stamp: Option<(u64, i64)>,
}

impl StateMeta {
    /// 解析会话的 provider 元数据（只影响归属，不作为入库门槛）：
    /// 优先取最早 provider-sync 备份记录（避免被 Codex++ 批量改写误伤），
    /// 否则取 state_5.sqlite 或 rollout session_meta 中的值。
    fn effective_provider<'a>(
        &'a self,
        session_id: &str,
        file_provider: Option<&'a str>,
    ) -> Option<&'a str> {
        if let Some(orig) = self.original_providers.get(session_id) {
            let trimmed = orig.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        if let Some(t) = self.threads.get(session_id) {
            let trimmed = t.model_provider.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        file_provider.map(str::trim).filter(|s| !s.is_empty())
    }
}

struct RolloutFile {
    path: PathBuf,
    canonical: String,
    size: u64,
    mtime: i64,
    is_zst: bool,
}

struct StoredFile {
    size: u64,
    mtime: i64,
    session_id: Option<String>,
    skipped: bool,
}

struct SessionRow {
    id: String,
    parent_id: Option<String>,
    directory: String,
    title: Option<String>,
    task_type: String,
}

struct ModelRow {
    id: String,
    file_path: String,
    session_id: String,
    model_id: String,
    provider_id: String,
    agent: Option<String>,
    status: String,
    started_at: i64,
    duration_ms: Option<i64>,
    ttft_ms: Option<i64>,
    input_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: Option<i64>,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    cancelled_by_user: i64,
    error_type: Option<String>,
    error_message: Option<String>,
}

struct ToolRow {
    file_path: String,
    session_id: String,
    tool_name: String,
    status: String,
    started_at: i64,
    duration_ms: Option<i64>,
}

struct PendingTool {
    tool_name: String,
    started_at: i64,
    command: Option<String>,
}

struct ParsedFile {
    canonical: String,
    size: u64,
    mtime: i64,
    session_id: Option<String>,
    skipped: bool,
    session: Option<SessionRow>,
    models: Vec<ModelRow>,
    tools: Vec<ToolRow>,
}

pub struct CodexIndexer {
    codex_home: PathBuf,
    db_path: PathBuf,
    last_check: Option<Instant>,
    last_state_stamp: Option<String>,
    schema_ready: bool,
    last_stats: Option<IndexStats>,
    data_version: u64,
}

impl CodexIndexer {
    pub fn new(codex_home: PathBuf, db_path: PathBuf) -> Self {
        Self {
            codex_home,
            db_path,
            last_check: None,
            last_state_stamp: None,
            schema_ready: false,
            last_stats: None,
            data_version: 1,
        }
    }

    pub fn data_version(&self) -> u64 {
        self.data_version
    }

    /// 供查询前调用：2 秒内已同步且非强制全量时直接返回当前统计；
    /// 首次冷建索引或 schema 变更时一次性多核并行扫完全部文件。
    pub fn ensure_fresh(&mut self, full: bool) -> Result<IndexStats, AppError> {
        let has_data_root = self.codex_home.join("sessions").exists()
            || self.codex_home.join("archived_sessions").exists();
        if !has_data_root {
            if self.db_path.exists() {
                if let Ok(conn) = open_index_db(&self.db_path) {
                    if ensure_tables(&conn).is_ok() {
                        if let Ok(mut st) = query_stats(&conn, false, 0, false) {
                            st.available = st.requests > 0;
                            self.last_stats = Some(st.clone());
                            return Ok(st);
                        }
                    }
                }
            }
            return Ok(IndexStats {
                available: false,
                sessions: 0,
                requests: 0,
                tools: 0,
                files: 0,
                indexed_at: 0,
                parsed_files: 0,
                full_rebuild: false,
                last_error: None,
            });
        }

        if !full {
            if let Some(t) = self.last_check {
                if t.elapsed() < Duration::from_secs(2) {
                    if let Some(cached) = &self.last_stats {
                        return Ok(cached.clone());
                    }
                    return self.stats();
                }
            }
        }

        let mut conn = open_index_db(&self.db_path)?;
        if !self.schema_ready || full {
            ensure_tables(&conn)?;
            self.schema_ready = true;
        }

        let current_ver: Option<String> = conn
            .query_row(
                "SELECT value FROM codex_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| AppError::Unavailable(format!("读取 Codex 索引版本失败: {e}")))?;
        let full_rebuild = full || current_ver.as_deref() != Some(SCHEMA_VERSION);
        if full_rebuild {
            clear_tables(&conn)?;
            conn.execute(
                "INSERT INTO codex_meta(key, value) VALUES('tool_status_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [TOOL_STATUS_VERSION],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO codex_meta(key, value) VALUES('first_token_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [FIRST_TOKEN_VERSION],
            )
            .map_err(db_err)?;
            self.last_state_stamp = None;
        } else if self.last_state_stamp.is_none() {
            // 从持久化 meta 恢复上次 state_5.sqlite 指纹，冷启动无需无故重扫 state 库
            self.last_state_stamp = conn
                .query_row(
                    "SELECT value FROM codex_meta WHERE key = 'state_stamp'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
        }

        // 旧版本把非 openai 会话写成 skipped=1；升级后只清掉这些跟踪行，让文件重新进入解析队列，
        // 不整体清空用量表，避免丢失上游已删除文件对应的历史总账。
        let provider_scope_migrated = if !full_rebuild {
            let scope_ver: Option<String> = conn
                .query_row(
                    "SELECT value FROM codex_meta WHERE key = 'provider_scope_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| AppError::Unavailable(format!("读取 Codex provider 迁移版本失败: {e}")))?;
            if scope_ver.as_deref() != Some(PROVIDER_SCOPE_VERSION) {
                let tx = conn
                    .transaction()
                    .map_err(|e| AppError::Unavailable(format!("开启 Codex provider 迁移事务失败: {e}")))?;
                tx.execute("DELETE FROM codex_files WHERE skipped != 0", [])
                    .map_err(db_err)?;
                tx.execute(
                    "INSERT INTO codex_meta(key, value) VALUES('provider_scope_version', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [PROVIDER_SCOPE_VERSION],
                )
                .map_err(db_err)?;
                tx.commit()
                    .map_err(|e| AppError::Unavailable(format!("提交 Codex provider 迁移失败: {e}")))?;
                true
            } else {
                false
            }
        } else {
            false
        };

        // 工具判错口径升级：只清 codex_files 文件指纹触发全量重扫，不 bump SCHEMA_VERSION、
        // 不清 codex_model_usage / codex_tool_usage / codex_session 历史总账。
        let tool_status_migrated = if !full_rebuild {
            let tv: Option<String> = conn
                .query_row(
                    "SELECT value FROM codex_meta WHERE key = 'tool_status_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| AppError::Unavailable(format!("读取 Codex 工具判错迁移版本失败: {e}")))?;
            if tv.as_deref() != Some(TOOL_STATUS_VERSION) {
                let tx = conn
                    .transaction()
                    .map_err(|e| AppError::Unavailable(format!("开启 Codex 工具迁移事务失败: {e}")))?;
                tx.execute("DELETE FROM codex_files", []).map_err(db_err)?;
                tx.execute(
                    "INSERT INTO codex_meta(key, value) VALUES('tool_status_version', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [TOOL_STATUS_VERSION],
                )
                .map_err(db_err)?;
                tx.commit().map_err(|e| AppError::Unavailable(format!("提交 Codex 工具迁移失败: {e}")))?;
                true
            } else {
                false
            }
        } else {
            false
        };

        // 会话身份解析口径升级（fork 子智能体 rollout 的第 2 条 session_meta 是父会话回放）：
        // 与 tool_status_version 同法，只清 codex_files 文件指纹触发全量重解析，不 bump
        // SCHEMA_VERSION、不清 codex_model_usage / codex_tool_usage / codex_session 历史总账。
        let session_meta_migrated = if !full_rebuild {
            let mv: Option<String> = conn
                .query_row(
                    "SELECT value FROM codex_meta WHERE key = 'session_meta_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| AppError::Unavailable(format!("读取 Codex 会话身份迁移版本失败: {e}")))?;
            if mv.as_deref() != Some(SESSION_META_VERSION) {
                let tx = conn
                    .transaction()
                    .map_err(|e| AppError::Unavailable(format!("开启 Codex 会话身份迁移事务失败: {e}")))?;
                tx.execute("DELETE FROM codex_files", []).map_err(db_err)?;
                tx.execute(
                    "INSERT INTO codex_meta(key, value) VALUES('session_meta_version', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [SESSION_META_VERSION],
                )
                .map_err(db_err)?;
                tx.commit()
                    .map_err(|e| AppError::Unavailable(format!("提交 Codex 会话身份迁移失败: {e}")))?;
                true
            } else {
                false
            }
        } else {
            false
        };

        // 首 token 口径升级（优先取 event_msg/item_completed 的 started_at_ms 作为真实首 token，
        // 旧日志回退方案 A2）：与 tool_status_version 同法，只清 codex_files 文件指纹触发全量
        // 重解析，不 bump SCHEMA_VERSION、不清 codex_model_usage / codex_tool_usage / codex_session 历史总账。
        let first_token_migrated = if !full_rebuild {
            let fv: Option<String> = conn
                .query_row(
                    "SELECT value FROM codex_meta WHERE key = 'first_token_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| AppError::Unavailable(format!("读取 Codex 首 token 迁移版本失败: {e}")))?;
            if fv.as_deref() != Some(FIRST_TOKEN_VERSION) {
                let tx = conn
                    .transaction()
                    .map_err(|e| AppError::Unavailable(format!("开启 Codex 首 token 迁移事务失败: {e}")))?;
                tx.execute("DELETE FROM codex_files", []).map_err(db_err)?;
                tx.execute(
                    "INSERT INTO codex_meta(key, value) VALUES('first_token_version', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [FIRST_TOKEN_VERSION],
                )
                .map_err(db_err)?;
                tx.commit()
                    .map_err(|e| AppError::Unavailable(format!("提交 Codex 首 token 迁移失败: {e}")))?;
                true
            } else {
                false
            }
        } else {
            false
        };

        let stored = load_stored_files(&conn)?;
        let discovered = discover_rollout_files(&self.codex_home);
        let live_paths: HashSet<String> = discovered.iter().map(|f| f.canonical.clone()).collect();

        // 按文件名 stem tag（不含目录与 .jsonl/.jsonl.zst 后缀）建立当前磁盘索引，
        // 严格区分“归档搬迁/重压缩”（须清理旧路径行防重复计数）与“上游过期删除”（永久保留历史用量）
        let mut discovered_by_tag: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, f) in discovered.iter().enumerate() {
            let tag = file_stem_tag(&f.path);
            if !tag.is_empty() {
                discovered_by_tag.entry(tag).or_default().push(idx);
            }
        }

        let mut relocations: Vec<(String, usize, Option<String>, bool)> = Vec::new();
        let mut relocated_targets: HashSet<usize> = HashSet::new();
        let mut migrated_old_paths: Vec<String> = Vec::new();
        let mut expired_old_paths: Vec<String> = Vec::new();

        for (old_path, sf) in &stored {
            if live_paths.contains(old_path) {
                continue;
            }
            let old_tag = file_stem_tag(Path::new(old_path));
            let old_is_zst = old_path.ends_with(".jsonl.zst");
            if let Some(cands) = discovered_by_tag.get(&old_tag) {
                // 纯搬迁快路径（如 sessions/ -> archived_sessions/ 且 size/mtime/压缩格式未变）：
                // 原地改绑 file_path，免重解析且零重复计数
                let pure_target = (!full_rebuild)
                    .then(|| {
                        cands.iter().copied().find(|&idx| {
                            let nf = &discovered[idx];
                            !relocated_targets.contains(&idx)
                                && !stored.contains_key(&nf.canonical)
                                && nf.is_zst == old_is_zst
                                && nf.size == sf.size
                                && nf.mtime == sf.mtime
                        })
                    })
                    .flatten();
                if let Some(target_idx) = pure_target {
                    relocated_targets.insert(target_idx);
                    relocations.push((
                        old_path.clone(),
                        target_idx,
                        sf.session_id.clone(),
                        sf.skipped,
                    ));
                } else {
                    // 搬迁同时发生内容变更或 .jsonl -> .jsonl.zst 重压缩：清掉旧路径用量行，由新路径重解析替代
                    migrated_old_paths.push(old_path.clone());
                }
            } else {
                // 上游删除/过期：仅清理 codex_files 旧路径追踪，保留 codex_model_usage / codex_tool_usage / codex_session 历史账本
                expired_old_paths.push(old_path.clone());
            }
        }

        let mut dirty: Vec<RolloutFile> = discovered
            .iter()
            .enumerate()
            .filter(|(idx, f)| {
                if relocated_targets.contains(idx) {
                    return false;
                }
                match stored.get(&f.canonical) {
                    Some(s) => s.size != f.size || s.mtime != f.mtime,
                    None => true,
                }
            })
            .map(|(_, f)| RolloutFile {
                path: f.path.clone(),
                canonical: f.canonical.clone(),
                size: f.size,
                mtime: f.mtime,
                is_zst: f.is_zst,
            })
            .collect();

        let cur_state_stamp = compute_state_stamp(&self.codex_home);
        let state_changed = cur_state_stamp != self.last_state_stamp;

        let any_file_bookkeeping = !relocations.is_empty()
            || !migrated_old_paths.is_empty()
            || !expired_old_paths.is_empty();
        if dirty.is_empty()
            && !any_file_bookkeeping
            && !full_rebuild
            && !state_changed
            && !tool_status_migrated
            && !first_token_migrated
        {
            self.last_check = Some(Instant::now());
            if let Some(cached) = &self.last_stats {
                return Ok(cached.clone());
            }
            let st = query_stats(&conn, true, 0, false)?;
            self.last_stats = Some(st.clone());
            return Ok(st);
        }

        let (state_meta, state_read_ok) = load_state_metadata(&self.codex_home);
        let state_applied = state_changed && state_read_ok;

        // LPT 调度：大文件排前面，避免 600MB 巨型文件落到最后一个线程形成长尾
        dirty.sort_by(|a, b| b.size.cmp(&a.size));

        let parsed: Vec<ParsedFile> = if dirty.is_empty() {
            Vec::new()
        } else if dirty.len() <= 2 {
            dirty
                .iter()
                .map(|f| parse_rollout_file(f, &state_meta))
                .collect()
        } else {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(2, 8)
                .min(dirty.len());
            let cursor = AtomicUsize::new(0);
            let dirty_ref = &dirty;
            let meta_ref = &state_meta;
            let mut results: Vec<Option<ParsedFile>> = (0..dirty.len()).map(|_| None).collect();
            let slots: Vec<std::sync::Mutex<Option<ParsedFile>>> =
                results.drain(..).map(std::sync::Mutex::new).collect();
            let slots_ref = &slots;
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| loop {
                        let idx = cursor.fetch_add(1, Ordering::Relaxed);
                        if idx >= dirty_ref.len() {
                            break;
                        }
                        let pf = parse_rollout_file(&dirty_ref[idx], meta_ref);
                        if let Ok(mut g) = slots_ref[idx].lock() {
                            *g = Some(pf);
                        }
                    });
                }
            });
            slots
                .into_iter()
                .filter_map(|m| m.into_inner().ok().flatten())
                .collect()
        };

        let parsed_count = parsed.len() as i64;
        let now = now_ms();

        {
            let tx = conn
                .transaction()
                .map_err(|e| AppError::Unavailable(format!("开启 Codex 索引事务失败: {e}")))?;

            // 1) 纯搬迁：原地更新 file_path 与 codex_files，免重解析且防重复计数
            if !relocations.is_empty() {
                let mut upd_m = tx
                    .prepare("UPDATE codex_model_usage SET file_path = ?2 WHERE file_path = ?1")
                    .map_err(db_err)?;
                let mut upd_t = tx
                    .prepare("UPDATE codex_tool_usage SET file_path = ?2 WHERE file_path = ?1")
                    .map_err(db_err)?;
                let mut del_f = tx
                    .prepare("DELETE FROM codex_files WHERE path = ?1")
                    .map_err(db_err)?;
                let mut upsert_f = tx
                    .prepare(
                        "INSERT INTO codex_files(path, size, mtime, session_id, skipped)
                         VALUES(?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(path) DO UPDATE SET
                           size = excluded.size,
                           mtime = excluded.mtime,
                           session_id = excluded.session_id,
                           skipped = excluded.skipped",
                    )
                    .map_err(db_err)?;
                for (old_path, target_idx, sid, skipped) in &relocations {
                    let nf = &discovered[*target_idx];
                    upd_m
                        .execute(params![old_path, &nf.canonical])
                        .map_err(db_err)?;
                    upd_t
                        .execute(params![old_path, &nf.canonical])
                        .map_err(db_err)?;
                    del_f.execute([old_path]).map_err(db_err)?;
                    upsert_f
                        .execute(params![
                            &nf.canonical,
                            nf.size as i64,
                            nf.mtime,
                            sid,
                            if *skipped { 1i64 } else { 0i64 }
                        ])
                        .map_err(db_err)?;
                }
            }

            // 2) 内容变动/重压缩的迁移旧路径：清理旧路径用量行，避免与新路径解析结果重复计数
            if !migrated_old_paths.is_empty() {
                let mut del_m = tx
                    .prepare("DELETE FROM codex_model_usage WHERE file_path = ?1")
                    .map_err(db_err)?;
                let mut del_t = tx
                    .prepare("DELETE FROM codex_tool_usage WHERE file_path = ?1")
                    .map_err(db_err)?;
                let mut del_f = tx
                    .prepare("DELETE FROM codex_files WHERE path = ?1")
                    .map_err(db_err)?;
                for path in &migrated_old_paths {
                    del_m.execute([path]).map_err(db_err)?;
                    del_t.execute([path]).map_err(db_err)?;
                    del_f.execute([path]).map_err(db_err)?;
                }
            }

            // 3) 上游过期/删除的路径：仅清 codex_files 跟踪表，保留历史 model_usage/tool_usage/session
            if !expired_old_paths.is_empty() {
                let mut del_f = tx
                    .prepare("DELETE FROM codex_files WHERE path = ?1")
                    .map_err(db_err)?;
                for path in &expired_old_paths {
                    del_f.execute([path]).map_err(db_err)?;
                }
            }

            if !parsed.is_empty() {
                let mut del_m = tx
                    .prepare("DELETE FROM codex_model_usage WHERE file_path = ?1")
                    .map_err(db_err)?;
                let mut del_t = tx
                    .prepare("DELETE FROM codex_tool_usage WHERE file_path = ?1")
                    .map_err(db_err)?;
                let mut upsert_f = tx
                    .prepare(
                        "INSERT INTO codex_files(path, size, mtime, session_id, skipped)
                         VALUES(?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(path) DO UPDATE SET
                           size = excluded.size,
                           mtime = excluded.mtime,
                           session_id = excluded.session_id,
                           skipped = excluded.skipped",
                    )
                    .map_err(db_err)?;
                let mut upsert_s = tx
                    .prepare(
                        "INSERT INTO codex_session(id, parent_id, directory, title, task_type)
                         VALUES(?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(id) DO UPDATE SET
                           parent_id = COALESCE(excluded.parent_id, codex_session.parent_id),
                           directory = CASE WHEN excluded.directory <> '' THEN excluded.directory ELSE codex_session.directory END,
                           title = COALESCE(excluded.title, codex_session.title),
                           task_type = COALESCE(excluded.task_type, codex_session.task_type)",
                    )
                    .map_err(db_err)?;
                let mut ins_m = tx
                    .prepare(
                        "INSERT OR REPLACE INTO codex_model_usage(
                            id, file_path, session_id, model_id, provider_id, agent, status,
                            started_at, duration_ms, time_to_first_token_ms,
                            input_tokens, output_tokens, reasoning_tokens,
                            cache_read_input_tokens, cache_creation_input_tokens,
                            retry_count, cancelled_by_user, context_exceeded,
                            error_type, error_code, error_message
                         ) VALUES(
                            ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                            ?8, ?9, ?10,
                            ?11, ?12, ?13,
                            ?14, ?15,
                            0, ?16, 0,
                            ?17, NULL, ?18
                         )",
                    )
                    .map_err(db_err)?;
                let mut ins_t = tx
                    .prepare(
                        "INSERT INTO codex_tool_usage(file_path, session_id, tool_name, status, started_at, duration_ms)
                         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                    )
                    .map_err(db_err)?;

                for pf in &parsed {
                    del_m.execute([&pf.canonical]).map_err(db_err)?;
                    del_t.execute([&pf.canonical]).map_err(db_err)?;
                    upsert_f
                        .execute(params![
                            pf.canonical,
                            pf.size as i64,
                            pf.mtime,
                            pf.session_id,
                            if pf.skipped { 1i64 } else { 0i64 }
                        ])
                        .map_err(db_err)?;

                    if pf.skipped {
                        continue;
                    }
                    if let Some(s) = &pf.session {
                        upsert_s
                            .execute(params![
                                s.id,
                                s.parent_id,
                                s.directory,
                                s.title,
                                s.task_type
                            ])
                            .map_err(db_err)?;
                    }
                    for m in &pf.models {
                        ins_m
                            .execute(params![
                                m.id,
                                m.file_path,
                                m.session_id,
                                m.model_id,
                                m.provider_id,
                                m.agent,
                                m.status,
                                m.started_at,
                                m.duration_ms,
                                m.ttft_ms,
                                m.input_tokens,
                                m.output_tokens,
                                m.reasoning_tokens,
                                m.cache_read_tokens,
                                m.cache_write_tokens,
                                m.cancelled_by_user,
                                m.error_type,
                                m.error_message,
                            ])
                            .map_err(db_err)?;
                    }
                    for t in &pf.tools {
                        ins_t
                            .execute(params![
                                t.file_path,
                                t.session_id,
                                t.tool_name,
                                t.status,
                                t.started_at,
                                t.duration_ms,
                            ])
                            .map_err(db_err)?;
                    }
                }
            }

            // state_5.sqlite / session_index.jsonl 变动时同步已有会话的标题、目录和子代理父子边；
            // 瞬时读取失败不消费指纹，下一轮刷新会重试。
            if state_applied {
                let mut upd = tx
                    .prepare(
                        "UPDATE codex_session
                            SET title = COALESCE(?2, title),
                                directory = CASE WHEN ?3 <> '' THEN ?3 ELSE directory END,
                                parent_id = COALESCE(?4, parent_id)
                          WHERE id = ?1",
                    )
                    .map_err(db_err)?;
                for (tid, meta) in &state_meta.threads {
                    let parent = state_meta.spawn_parents.get(tid).cloned();
                    let title = normalize_title(&meta.title);
                    upd.execute(params![tid, title, meta.cwd, parent])
                        .map_err(db_err)?;
                }
            }

            // 清理既无活跃文件引用、又无任何保留用量/工具记录的空壳会话（绝不误删因上游清理保留的历史会话）
            if !migrated_old_paths.is_empty() || !parsed.is_empty() {
                tx.execute(
                    "DELETE FROM codex_session
                      WHERE id NOT IN (SELECT DISTINCT session_id FROM codex_files WHERE skipped = 0 AND session_id IS NOT NULL)
                        AND id NOT IN (SELECT DISTINCT session_id FROM codex_model_usage)
                        AND id NOT IN (SELECT DISTINCT session_id FROM codex_tool_usage)",
                    [],
                )
                .map_err(db_err)?;
            }

            tx.execute(
                "INSERT INTO codex_meta(key, value) VALUES('schema_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [SCHEMA_VERSION],
            )
            .map_err(db_err)?;
            tx.execute(
                "INSERT INTO codex_meta(key, value) VALUES('provider_scope_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [PROVIDER_SCOPE_VERSION],
            )
            .map_err(db_err)?;
            tx.execute(
                "INSERT INTO codex_meta(key, value) VALUES('session_meta_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [SESSION_META_VERSION],
            )
            .map_err(db_err)?;
            tx.execute(
                "INSERT INTO codex_meta(key, value) VALUES('indexed_at', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [now.to_string()],
            )
            .map_err(db_err)?;
            if state_read_ok {
                if let Some(ref st_stamp) = cur_state_stamp {
                    tx.execute(
                        "INSERT INTO codex_meta(key, value) VALUES('state_stamp', ?1)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        [st_stamp.as_str()],
                    )
                    .map_err(db_err)?;
                } else {
                    tx.execute("DELETE FROM codex_meta WHERE key = 'state_stamp'", [])
                        .map_err(db_err)?;
                }
            }

            tx.commit()
                .map_err(|e| AppError::Unavailable(format!("提交 Codex 索引事务失败: {e}")))?;
        }

        self.last_check = Some(Instant::now());
        if state_read_ok {
            self.last_state_stamp = cur_state_stamp;
        }
        let data_mutated = full_rebuild
            || provider_scope_migrated
            || tool_status_migrated
            || session_meta_migrated
            || first_token_migrated
            || !parsed.is_empty()
            || !migrated_old_paths.is_empty()
            || state_applied;
        if data_mutated {
            self.data_version += 1;
        }
        let st = query_stats(&conn, true, parsed_count, full_rebuild)?;
        let mut cached = st.clone();
        cached.parsed_files = 0;
        cached.full_rebuild = false;
        self.last_stats = Some(cached);
        Ok(st)
    }

    pub fn stats(&self) -> Result<IndexStats, AppError> {
        if let Some(cached) = &self.last_stats {
            return Ok(cached.clone());
        }
        let has_data_root = self.codex_home.join("sessions").exists()
            || self.codex_home.join("archived_sessions").exists();
        if !has_data_root {
            if self.db_path.exists() {
                if let Ok(conn) = open_index_db(&self.db_path) {
                    if ensure_tables(&conn).is_ok() {
                        if let Ok(mut st) = query_stats(&conn, false, 0, false) {
                            st.available = st.requests > 0;
                            return Ok(st);
                        }
                    }
                }
            }
            return Ok(IndexStats {
                available: false,
                sessions: 0,
                requests: 0,
                tools: 0,
                files: 0,
                indexed_at: 0,
                parsed_files: 0,
                full_rebuild: false,
                last_error: None,
            });
        }
        let conn = open_index_db(&self.db_path)?;
        ensure_tables(&conn)?;
        query_stats(&conn, true, 0, false)
    }
}

/// 统一查询层兜底建表，保证 Codex 尚未建索引时 TEMP VIEW 也能成功创建。
pub fn ensure_tables(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS codex_meta(
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS codex_files(
            path TEXT PRIMARY KEY,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            session_id TEXT,
            skipped INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS codex_session(
            id TEXT PRIMARY KEY,
            parent_id TEXT,
            directory TEXT NOT NULL DEFAULT '',
            title TEXT,
            task_type TEXT
         );
         CREATE TABLE IF NOT EXISTS codex_model_usage(
            id TEXT PRIMARY KEY,
            file_path TEXT NOT NULL,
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
            reasoning_tokens INTEGER,
            cache_read_input_tokens INTEGER NOT NULL,
            cache_creation_input_tokens INTEGER NOT NULL,
            retry_count INTEGER NOT NULL DEFAULT 0,
            cancelled_by_user INTEGER NOT NULL DEFAULT 0,
            context_exceeded INTEGER NOT NULL DEFAULT 0,
            error_type TEXT,
            error_code TEXT,
            error_message TEXT
         );
         CREATE TABLE IF NOT EXISTS codex_tool_usage(
            file_path TEXT NOT NULL,
            session_id TEXT NOT NULL,
            tool_name TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            duration_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_codex_model_file ON codex_model_usage(file_path);
         CREATE INDEX IF NOT EXISTS idx_codex_model_started ON codex_model_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_codex_model_session ON codex_model_usage(session_id);
         CREATE INDEX IF NOT EXISTS idx_codex_tool_file ON codex_tool_usage(file_path);
         CREATE INDEX IF NOT EXISTS idx_codex_tool_started ON codex_tool_usage(started_at);",
    )
    .map_err(|e| AppError::Unavailable(format!("创建 Codex 索引表失败: {e}")))
}

fn clear_tables(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "DELETE FROM codex_model_usage;
         DELETE FROM codex_tool_usage;
         DELETE FROM codex_session;
         DELETE FROM codex_files;",
    )
    .map_err(|e| AppError::Unavailable(format!("清理 Codex 索引表失败: {e}")))
}

fn open_index_db(db_path: &Path) -> Result<Connection, AppError> {
    if let Some(dir) = db_path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let conn = Connection::open(db_path)
        .map_err(|e| AppError::Unavailable(format!("打开索引库 {} 失败: {e}", db_path.display())))?;
    let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;");
    Ok(conn)
}

fn db_err(e: rusqlite::Error) -> AppError {
    AppError::Unavailable(format!("写入 Codex 索引失败: {e}"))
}

fn load_stored_files(conn: &Connection) -> Result<HashMap<String, StoredFile>, AppError> {
    let mut stmt = conn
        .prepare("SELECT path, size, mtime, session_id, skipped FROM codex_files")
        .map_err(|e| AppError::Unavailable(format!("读取 codex_files 失败: {e}")))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                StoredFile {
                    size: r.get::<_, i64>(1)?.max(0) as u64,
                    mtime: r.get::<_, i64>(2)?,
                    session_id: r.get::<_, Option<String>>(3)?,
                    skipped: r.get::<_, i64>(4)? != 0,
                },
            ))
        })
        .map_err(|e| AppError::Unavailable(format!("遍历 codex_files 失败: {e}")))?;
    let mut out = HashMap::new();
    for r in rows {
        if let Ok((k, v)) = r {
            out.insert(k, v);
        }
    }
    Ok(out)
}

fn query_stats(
    conn: &Connection,
    available: bool,
    parsed_files: i64,
    full_rebuild: bool,
) -> Result<IndexStats, AppError> {
    let sessions: i64 = conn
        .query_row("SELECT COUNT(*) FROM codex_session", [], |r| r.get(0))
        .unwrap_or(0);
    let requests: i64 = conn
        .query_row("SELECT COUNT(*) FROM codex_model_usage", [], |r| r.get(0))
        .unwrap_or(0);
    let tools: i64 = conn
        .query_row("SELECT COUNT(*) FROM codex_tool_usage", [], |r| r.get(0))
        .unwrap_or(0);
    let files: i64 = conn
        .query_row("SELECT COUNT(*) FROM codex_files WHERE skipped = 0", [], |r| r.get(0))
        .unwrap_or(0);
    let indexed_at: i64 = conn
        .query_row(
            "SELECT value FROM codex_meta WHERE key = 'indexed_at'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    Ok(IndexStats {
        available,
        sessions,
        requests,
        tools,
        files,
        indexed_at,
        parsed_files,
        full_rebuild,
        last_error: None,
    })
}

/// 扫描 `sessions/` 与 `archived_sessions/` 下的所有 `.jsonl` / `.jsonl.zst` 文件。
fn discover_rollout_files(codex_home: &Path) -> Vec<RolloutFile> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for sub in ["sessions", "archived_sessions"] {
        let root = codex_home.join(sub);
        if root.exists() {
            walk_rollouts(&root, &mut seen, &mut out);
        }
    }
    out
}

fn walk_rollouts(dir: &Path, seen: &mut HashSet<String>, out: &mut Vec<RolloutFile>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            walk_rollouts(&path, seen, out);
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let is_zst = name_str.ends_with(".jsonl.zst");
        if !is_zst && !name_str.ends_with(".jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let canonical = canonical_key(&path);
        if !seen.insert(canonical.clone()) {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        out.push(RolloutFile {
            path,
            canonical,
            size: meta.len(),
            mtime,
            is_zst,
        });
    }
}

fn canonical_key(path: &Path) -> String {
    let p = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    p.to_string_lossy().replace('\\', "/")
}

fn file_fingerprint(path: &Path) -> Option<(u64, i64)> {
    let m = fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    Some((m.len(), mtime))
}

/// 用文件元数据计算 state_5.sqlite (+ wal) 与 session_index.jsonl 的联合指纹，
/// 避免无变更时打开 SQLite；Codex 改名会同时更新这两处，任一变化都必须触发标题同步。
fn compute_state_stamp(codex_home: &Path) -> Option<String> {
    let state_path = codex_home.join("state_5.sqlite");
    let wal_path = PathBuf::from(format!("{}-wal", state_path.display()));
    let index_path = codex_home.join("session_index.jsonl");
    if !state_path.exists() && !wal_path.exists() && !index_path.exists() {
        return None;
    }
    let (slen, smtime) = file_fingerprint(&state_path).unwrap_or((0, 0));
    let (wlen, wmtime) = file_fingerprint(&wal_path).unwrap_or((0, 0));
    let (ilen, imtime) = file_fingerprint(&index_path).unwrap_or((0, 0));
    // v2 前缀强制旧版只含 state_5 的持久化指纹失效，首次升级时完整同步一次标题。
    Some(format!("v2:{slen}:{smtime}|{wlen}:{wmtime}|{ilen}:{imtime}"))
}

fn parse_index_timestamp(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .and_then(|dt| dt.timestamp_nanos_opt())
}

/// 解析 Codex 的 `session_index.jsonl`，返回每个线程最新的非空名称。
/// 该文件是改名/名称索引快照（通常按事件追加，也可能原子重写）；同一 id 取较新的
/// `updated_at`，任一侧缺时间戳时按文件顺序后写覆盖前写。
fn load_session_index_titles(codex_home: &Path) -> (HashMap<String, String>, bool) {
    let path = codex_home.join("session_index.jsonl");
    if !path.exists() {
        return (HashMap::new(), true);
    }
    let Ok(file) = File::open(&path) else {
        return (HashMap::new(), false);
    };
    let mut read_ok = true;
    let mut latest: HashMap<String, (String, Option<i64>)> = HashMap::new();
    for line in BufReader::new(file).lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => {
                read_ok = false;
                break;
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = v
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(name) = v
            .get("thread_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let ts = v
            .get("updated_at")
            .and_then(Value::as_str)
            .and_then(parse_index_timestamp);
        let replace = match latest.get(id) {
            None => true,
            Some((_, old_ts)) => match (old_ts, ts) {
                (Some(old), Some(new)) => new >= *old,
                // 任一侧缺时间戳时以文件顺序为准：append-only 文件后面的行更新。
                _ => true,
            },
        };
        if replace {
            latest.insert(id.to_string(), (name.to_string(), ts));
        }
    }
    (
        latest
            .into_iter()
            .map(|(id, (title, _))| (id, title))
            .collect(),
        read_ok,
    )
}

/// 只读加载 `state_5.sqlite` 以及 `backups_state/provider-sync` 最早快照，
/// 用于恢复官方会话真实 provider、补齐会话标题与子代理父子关系。
fn load_state_metadata(codex_home: &Path) -> (StateMeta, bool) {
    let mut meta = StateMeta::default();
    let (index_titles, index_read_ok) = load_session_index_titles(codex_home);
    let mut read_ok = index_read_ok;

    // 1. 按目录名升序（最早优先）读取 provider-sync 备份，记住每个历史线程最早记录的 model_provider
    let sync_root = codex_home.join("backups_state").join("provider-sync");
    if let Ok(rd) = fs::read_dir(&sync_root) {
        let mut dirs: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.path())
            .collect();
        dirs.sort();
        for dir in dirs {
            let db_path = dir.join("db").join("state_5.sqlite");
            if let Ok(conn) = open_ro_sqlite(&db_path) {
                if let Ok(mut stmt) = conn.prepare("SELECT id, model_provider FROM threads") {
                    if let Ok(rows) = stmt.query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    }) {
                        for row in rows.flatten() {
                            meta.original_providers.entry(row.0).or_insert(row.1);
                        }
                    }
                }
            }
        }
    }

    // 2. 只读当前 state_5.sqlite；名称索引已在上方加载，供 threads.name 为空时回退。
    let state_path = codex_home.join("state_5.sqlite");
    if let Ok(m) = fs::metadata(&state_path) {
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        meta.state_stamp = Some((m.len(), mtime));
    }
    if state_path.exists() {
        match open_ro_sqlite(&state_path) {
            Err(_) => read_ok = false,
            Ok(conn) => {
                // 新版 Codex 把用户改名写入 threads.name，title 仍保留首条消息生成的旧标题；
                // 旧库没有 name 列时退回 title -> first_user_message。
                let has_name = match conn.prepare("PRAGMA table_info(threads)") {
                    Ok(mut stmt) => match stmt.query_map([], |r| r.get::<_, String>(1)) {
                        Ok(rows) => rows.flatten().any(|col| col == "name"),
                        Err(_) => {
                            read_ok = false;
                            false
                        }
                    },
                    Err(_) => {
                        read_ok = false;
                        false
                    }
                };
                let sql = if has_name {
                    "SELECT id, title, name, first_user_message, cwd, model_provider, thread_source, agent_nickname, agent_role
                       FROM threads"
                } else {
                    "SELECT id, title, NULL AS name, first_user_message, cwd, model_provider, thread_source, agent_nickname, agent_role
                       FROM threads"
                };
                match conn.prepare(sql) {
                    Ok(mut stmt) => match stmt.query_map([], |r| {
                        let id: String = r.get(0)?;
                        let title: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
                        let name: String = r.get::<_, Option<String>>(2)?.unwrap_or_default();
                        let first_msg: String = r.get::<_, Option<String>>(3)?.unwrap_or_default();
                        // 优先级：用户改名 threads.name > 名称索引最新值 > 自动标题 title > 首条用户消息。
                        // 不把 session_index 无条件覆盖在 threads.name 上，避免索引快照短暂滞后时倒退。
                        let effective_title = if !name.trim().is_empty() {
                            name
                        } else if let Some(index_title) = index_titles
                            .get(&id)
                            .map(String::as_str)
                            .filter(|t| !t.trim().is_empty())
                        {
                            index_title.to_string()
                        } else if !title.trim().is_empty() {
                            title
                        } else {
                            first_msg
                        };
                        Ok((
                            id,
                            ThreadMeta {
                                title: effective_title,
                                cwd: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                                model_provider: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                                thread_source: r.get::<_, Option<String>>(6)?,
                                agent_nickname: r.get::<_, Option<String>>(7)?,
                                agent_role: r.get::<_, Option<String>>(8)?,
                            },
                        ))
                    }) {
                        Ok(rows) => {
                            for row in rows {
                                match row {
                                    Ok((id, thread)) => {
                                        meta.threads.insert(id, thread);
                                    }
                                    Err(_) => read_ok = false,
                                }
                            }
                        }
                        Err(_) => read_ok = false,
                    },
                    Err(_) => read_ok = false,
                }
                if let Ok(mut stmt) =
                    conn.prepare("SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges")
                {
                    if let Ok(rows) = stmt.query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    }) {
                        for (parent, child) in rows.flatten() {
                            meta.spawn_parents.insert(child, parent);
                        }
                    }
                }
            }
        }
    }

    // 3. 索引中独有的线程只补标题，不伪造其他元数据；state_5 已有线程沿用上面的优先级。
    for (id, title) in index_titles {
        meta.threads.entry(id).or_insert_with(|| ThreadMeta {
            title,
            cwd: String::new(),
            model_provider: String::new(),
            thread_source: None,
            agent_nickname: None,
            agent_role: None,
        });
    }

    (meta, read_ok)
}

fn open_ro_sqlite(path: &Path) -> rusqlite::Result<Connection> {
    if !path.exists() {
        return Err(rusqlite::Error::InvalidPath(path.to_path_buf()));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(path, flags)
}

/// 流式解析单个 Codex rollout 文件（支持 `.jsonl` 与多帧 `.jsonl.zst`）。
fn parse_rollout_file(file: &RolloutFile, state_meta: &StateMeta) -> ParsedFile {
    let empty_skip = |sid: Option<String>| ParsedFile {
        canonical: file.canonical.clone(),
        size: file.size,
        mtime: file.mtime,
        session_id: sid,
        skipped: true,
        session: None,
        models: Vec::new(),
        tools: Vec::new(),
    };

    let Ok(fh) = File::open(&file.path) else {
        return empty_skip(None);
    };

    if file.is_zst {
        match zstd::stream::read::Decoder::new(BufReader::with_capacity(64 * 1024, fh)) {
            Ok(dec) => parse_reader(BufReader::with_capacity(64 * 1024, dec), file, state_meta),
            Err(_) => empty_skip(None),
        }
    } else {
        parse_reader(BufReader::with_capacity(64 * 1024, fh), file, state_meta)
    }
}

fn parse_reader<R: BufRead>(
    mut reader: R,
    file: &RolloutFile,
    state_meta: &StateMeta,
) -> ParsedFile {
    let file_tag = file_stem_tag(&file.path);

    let mut session_id: Option<String> = None;
    let mut session_id_ms: Option<i64> = None;
    let mut meta_line_ts_ms: Option<i64> = None;
    let mut file_provider: Option<String> = None;
    let mut file_cwd: String = String::new();
    let mut forked_from: Option<String> = None;
    let mut source_parent_id: Option<String> = None;
    let mut is_subagent = false;
    let mut is_guardian = false;
    let mut agent_label: Option<String> = None;
    let mut provider_id = "unknown".to_string();

    let mut cur_model: Option<String> = None;
    let mut cur_turn_ms: Option<i64> = None;
    let mut saw_post_fork_gap = false;

    // 去重状态
    let mut prev_total_tuple: Option<(i64, i64, i64, i64, i64, i64)> = None;
    let mut last_tur_usage: Option<(i64, i64, i64, i64, i64)> = None;
    let mut call_seq: usize = 0;

    // 耗时近似锚点：旧版 token_count 常在 function_call_output 之后才落盘，
    // 因此当本步已有 LLM 输出但尚未记录用量时，工具回包先暂存进 pending_next_start_ms，
    // 待本步用量结算完毕再推进到下一步起点，避免被工具执行时间污染。
    let mut step_start_ms: Option<i64> = None;
    let mut pending_next_start_ms: Option<i64> = None;
    let mut last_llm_out_ms: Option<i64> = None;
    let mut last_reasoning_ms: Option<i64> = None;
    let mut last_visible_ms: Option<i64> = None;
    // 本步首个 LLM 输出项（Reasoning / AgentMessage）的开始时间：event_msg/item_completed 的
    // started_at_ms，即真实首 token 时间戳（含思考段）
    let mut first_token_ms: Option<i64> = None;
    // 正在进行中的 LLM 调用起点（task_started / tool_output 收齐后置位，usage / task_complete / tool_call 清零）
    let mut active_call_start_ms: Option<i64> = None;

    // 待配对工具调用：call_id -> 工具名、开始时间与 exec_command 命令文本
    let mut pending_tools: HashMap<String, PendingTool> = HashMap::new();

    let mut models: Vec<ModelRow> = Vec::new();
    let mut tools: Vec<ToolRow> = Vec::new();

    let mut buf: Vec<u8> = Vec::with_capacity(16 * 1024);

    loop {
        buf.clear();
        let n = match reader.read_until(b'\n', &mut buf) {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        // 去掉末尾换行与空白
        while matches!(buf.last(), Some(b'\n' | b'\r' | b' ')) {
            buf.pop();
        }
        if buf.is_empty() {
            continue;
        }

        let head_len = buf.len().min(FAST_EDGE_BYTES);
        let head = &buf[..head_len];

        // 1) session_meta（始终在第 0 行附近）
        //    只有首条携带会话 id 的 session_meta 决定本文件的会话身份。新版 Codex（0.180+）的
        //    fork 子智能体 rollout 在第 0 行写自身 meta 后，会从第 1 行起回放父会话历史（含父会话
        //    的 session_meta：id=父、thread_source=user）。若后续回放 meta 覆盖 session_id /
        //    forked_from_id 等身份字段，子会话会被整段并回父会话：codex_session 没有子行、
        //    active_subagents 恒为 0（⑂ 胶囊消失），子智能体用量也全部记到父会话名下。
        if contains_bytes(head, b"\"type\":\"session_meta\"") {
            if session_id.is_none() {
                if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                    if v.get("type").and_then(|t| t.as_str()) == Some("session_meta") {
                        meta_line_ts_ms = v
                            .get("timestamp")
                            .and_then(|s| s.as_str())
                            .and_then(parse_iso_ms);
                        if let Some(pl) = v.get("payload") {
                            let sid = pl
                                .get("id")
                                .or_else(|| pl.get("session_id"))
                                .and_then(|s| s.as_str())
                                .map(|s| s.to_string());
                            if let Some(ref s) = sid {
                                session_id_ms = uuidv7_ms(s);
                                session_id = Some(s.clone());
                            }
                            file_provider = pl
                                .get("model_provider")
                                .and_then(|s| s.as_str())
                                .map(|s| s.to_string());
                            let sid_str = session_id.as_deref().unwrap_or("");
                            provider_id = state_meta
                                .effective_provider(sid_str, file_provider.as_deref())
                                .map(str::to_string)
                                .unwrap_or_else(|| "unknown".to_string());
                            if let Some(cwd) = pl.get("cwd").and_then(|s| s.as_str()) {
                                file_cwd = cwd.to_string();
                            }
                            forked_from = pl
                                .get("forked_from_id")
                                .and_then(|s| s.as_str())
                                .filter(|s| !s.is_empty())
                                .map(|s| s.to_string());
                            let ts_kind = pl.get("thread_source").and_then(|s| s.as_str());
                            if ts_kind == Some("subagent") {
                                is_subagent = true;
                            } else if ts_kind == Some("guardian_review") {
                                is_guardian = true;
                            }
                            if let Some(src) = pl.get("source").and_then(|s| s.as_object()) {
                                if let Some(sub) = src.get("subagent").and_then(|s| s.as_object()) {
                                    is_subagent = true;
                                    if let Some(sp) = sub.get("thread_spawn").and_then(|s| s.as_object()) {
                                        if let Some(pid) = sp.get("parent_thread_id").and_then(|s| s.as_str()) {
                                            source_parent_id = Some(pid.to_string());
                                        }
                                        if let Some(role) = sp.get("agent_role").and_then(|s| s.as_str()) {
                                            if !role.is_empty() {
                                                agent_label = Some(role.to_string());
                                            }
                                        }
                                    }
                                    if sub.get("other").and_then(|s| s.as_str()) == Some("guardian") {
                                        is_guardian = true;
                                    }
                                }
                            }

                        }
                    }
                }
            }
            continue;
        }

        // provider 不再作为早退条件；未见到 session_meta 时继续解析，最终按 session_id 是否有效决定是否跳过。
        let ts_ms = extract_json_str(head, b"\"timestamp\":\"").and_then(parse_iso_ms);

        // 2) turn_context：记录模型名、turn_id（用于 fork 重放判定）与 cwd
        if contains_bytes(head, b"\"type\":\"turn_context\"") {
            if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                if v.get("type").and_then(|t| t.as_str()) == Some("turn_context") {
                    if let Some(pl) = v.get("payload") {
                        if let Some(m) = pl.get("model").and_then(|s| s.as_str()) {
                            let trimmed = m.trim();
                            if !trimmed.is_empty() {
                                cur_model = Some(trimmed.to_string());
                            }
                        }
                        if let Some(tid) = pl.get("turn_id").and_then(|s| s.as_str()) {
                            cur_turn_ms = uuidv7_ms(tid);
                            if let (Some(tm), Some(sm)) = (cur_turn_ms, session_id_ms) {
                                if tm >= sm {
                                    saw_post_fork_gap = true;
                                }
                            }
                        }
                        if file_cwd.is_empty() {
                            if let Some(cwd) = pl.get("cwd").and_then(|s| s.as_str()) {
                                file_cwd = cwd.to_string();
                            }
                        }
                    }
                }
            }
            continue;
        }

        // 2.5) event_msg/item_completed：只取 LLM 输出项（Reasoning / AgentMessage）的
        // started_at_ms 作为本步首个 token 的时间戳（真实首 token，含思考段）。item 正文可能是
        // 数 MB 的工具输出，只做行首/行尾字节提取，绝不整行反序列化。
        if contains_bytes(head, b"\"type\":\"item_completed\"") {
            if contains_bytes(head, b"\"item\":{\"type\":\"Reasoning\"")
                || contains_bytes(head, b"\"item\":{\"type\":\"AgentMessage\"")
            {
                let tail_start = buf.len().saturating_sub(FAST_EDGE_BYTES);
                if let Some(ts) = extract_json_i64(&buf[tail_start..], b"\"started_at_ms\":") {
                    if first_token_ms.map_or(true, |cur| ts < cur) {
                        first_token_ms = Some(ts);
                    }
                }
            }
            continue;
        }

        // 3) 明确可跳过的高频大体积类型
        if contains_bytes(head, b"\"type\":\"world_state\"")
            || contains_bytes(head, b"\"type\":\"compacted\"")
            || contains_bytes(head, b"\"type\":\"thread_settings_applied\"")
        {
            continue;
        }

        // 4) token_usage_record（新版精确逐次记录，带 response_id，落盘早于工具执行）
        if contains_bytes(head, b"\"type\":\"token_usage_record\"") {
            if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                if v.get("type").and_then(|t| t.as_str()) == Some("token_usage_record") {
                    let event_ts = v
                        .get("timestamp")
                        .and_then(|s| s.as_str())
                        .and_then(parse_iso_ms)
                        .or(ts_ms)
                        .unwrap_or(0);
                    let replay = is_fork_replay(
                        forked_from.is_some(),
                        cur_turn_ms,
                        session_id_ms,
                        meta_line_ts_ms,
                        event_ts,
                        &mut saw_post_fork_gap,
                    );
                    if !replay {
                        if let Some(pl) = v.get("payload") {
                            if let Some(m) = pl
                                .get("model")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                cur_model = Some(m.to_string());
                            }
                            if let Some(u) = pl.get("usage") {
                                let (inp, cached, cwrite, out, reason) = extract_usage_fields(u);
                                // 同步记住这笔 usage，防止紧随其后的 event_msg/token_count 重复入账
                                last_tur_usage = Some((inp, cached, cwrite, out, reason));
                                if let Some(sid) = session_id.as_ref() {
                                    let model = cur_model
                                        .clone()
                                        .unwrap_or_else(|| "unknown".to_string());
                                    call_seq += 1;
                                    let resp_id = pl
                                        .get("response_id")
                                        .and_then(|s| s.as_str())
                                        .filter(|s| !s.is_empty());
                                    let row_id = match resp_id {
                                        Some(rid) => format!("{file_tag}:{rid}"),
                                        None => format!("{file_tag}:tur:{call_seq}"),
                                    };
                                    let (started_at, duration_ms) =
                                        compute_step_timing(step_start_ms, event_ts);
                                    let ttft_ms = step_ttft_ms(
                                        step_start_ms,
                                        first_token_ms,
                                        duration_ms,
                                        last_reasoning_ms,
                                        last_visible_ms,
                                        out,
                                        reason,
                                    );
                                    models.push(ModelRow {
                                        id: row_id,
                                        file_path: file.canonical.clone(),
                                        session_id: sid.clone(),
                                        model_id: model.clone(),
                                        provider_id: provider_id.clone(),
                                        agent: resolve_agent(
                                            sid,
                                            is_subagent,
                                            is_guardian,
                                            agent_label.as_deref(),
                                            state_meta,
                                        ),
                                        status: "completed".to_string(),
                                        started_at,
                                        duration_ms,
                                        ttft_ms,
                                        input_tokens: inp,
                                        output_tokens: out,
                                        reasoning_tokens: Some(reason),
                                        cache_read_tokens: cached,
                                        cache_write_tokens: cwrite,
                                        cancelled_by_user: 0,
                                        error_type: None,
                                        error_message: None,
                                    });
                                    // 本步 LLM 已完成，推进起点避免下一个工具完成前的孤立事件串台
                                    step_start_ms = pending_next_start_ms.take().or(Some(event_ts));
                                    active_call_start_ms = None;
                                    last_llm_out_ms = None;
                                    last_reasoning_ms = None;
                                    last_visible_ms = None;
                                    first_token_ms = None;
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }

        // 5) event_msg 子类型
        if contains_bytes(head, b"\"type\":\"event_msg\"") {
            if contains_bytes(head, b"\"type\":\"task_started\"") {
                if let Some(t) = ts_ms {
                    step_start_ms = Some(t);
                    active_call_start_ms = Some(t);
                    pending_next_start_ms = None;
                    last_llm_out_ms = None;
                    last_reasoning_ms = None;
                    last_visible_ms = None;
                    first_token_ms = None;
                }
                continue;
            }
            if contains_bytes(head, b"\"type\":\"token_count\"") {
                if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                    if v.get("type").and_then(|t| t.as_str()) == Some("event_msg") {
                        if let Some(pl) = v.get("payload") {
                            if pl.get("type").and_then(|t| t.as_str()) == Some("token_count") {
                                let Some(info) = pl.get("info").filter(|i| i.is_object()) else {
                                    continue;
                                };
                                let tot = info.get("total_token_usage").unwrap_or(&Value::Null);
                                let tot_tuple = (
                                    i64_field(tot, "input_tokens"),
                                    i64_field(tot, "cached_input_tokens"),
                                    i64_field(tot, "cache_write_input_tokens"),
                                    i64_field(tot, "output_tokens"),
                                    i64_field(tot, "reasoning_output_tokens"),
                                    i64_field(tot, "total_tokens"),
                                );
                                // 过滤 rate_limits 刷新导致的完全重复 token_count 帧
                                if prev_total_tuple == Some(tot_tuple) {
                                    continue;
                                }
                                prev_total_tuple = Some(tot_tuple);

                                let event_ts = v
                                    .get("timestamp")
                                    .and_then(|s| s.as_str())
                                    .and_then(parse_iso_ms)
                                    .or(ts_ms)
                                    .unwrap_or(0);
                                let replay = is_fork_replay(
                                    forked_from.is_some(),
                                    cur_turn_ms,
                                    session_id_ms,
                                    meta_line_ts_ms,
                                    event_ts,
                                    &mut saw_post_fork_gap,
                                );
                                if replay {
                                    continue;
                                }

                                let last = info.get("last_token_usage").unwrap_or(&Value::Null);
                                let (inp, cached, cwrite, out, reason) = extract_usage_fields(last);

                                // 若本步刚通过 token_usage_record 入过账，跳过配套的 token_count
                                if last_tur_usage == Some((inp, cached, cwrite, out, reason)) {
                                    last_tur_usage = None;
                                    continue;
                                }
                                last_tur_usage = None;

                                // 跳过全 0 的空占位 token_count
                                if inp == 0 && out == 0 {
                                    continue;
                                }
                                let Some(sid) = session_id.as_ref() else {
                                    continue;
                                };
                                let model = cur_model
                                    .clone()
                                    .unwrap_or_else(|| "unknown".to_string());

                                call_seq += 1;
                                // 优先用同轮末条 reasoning/tool_call/assistant 的时间戳作终点，避开工具执行污染
                                let end_ms = match (step_start_ms, last_llm_out_ms) {
                                    (Some(s), Some(lo)) if lo >= s && lo <= event_ts => lo,
                                    (None, Some(lo)) if lo <= event_ts => lo,
                                    _ => event_ts,
                                };
                                let (started_at, duration_ms) =
                                    compute_step_timing(step_start_ms, end_ms);
                                let ttft_ms = step_ttft_ms(
                                    step_start_ms,
                                    first_token_ms,
                                    duration_ms,
                                    last_reasoning_ms,
                                    last_visible_ms,
                                    out,
                                    reason,
                                );
                                models.push(ModelRow {
                                    id: format!("{file_tag}:tc:{call_seq}"),
                                    file_path: file.canonical.clone(),
                                    session_id: sid.clone(),
                                    model_id: model.clone(),
                                    provider_id: provider_id.clone(),
                                    agent: resolve_agent(
                                        sid,
                                        is_subagent,
                                        is_guardian,
                                        agent_label.as_deref(),
                                        state_meta,
                                    ),
                                    status: "completed".to_string(),
                                    started_at,
                                    duration_ms,
                                    ttft_ms,
                                    input_tokens: inp,
                                    output_tokens: out,
                                    reasoning_tokens: Some(reason),
                                    cache_read_tokens: cached,
                                    cache_write_tokens: cwrite,
                                    cancelled_by_user: 0,
                                    error_type: None,
                                    error_message: None,
                                });
                                step_start_ms = pending_next_start_ms.take().or(Some(event_ts));
                                active_call_start_ms = None;
                                last_llm_out_ms = None;
                                last_reasoning_ms = None;
                                last_visible_ms = None;
                                first_token_ms = None;
                            }
                        }
                    }
                }
                continue;
            }
            if contains_bytes(head, b"\"type\":\"task_complete\"") {
                active_call_start_ms = None;
                // 只在包含非 null error 字段时才反序列化整行
                if contains_bytes(&buf, b"\"error\":{") {
                    if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                        if let Some(err) = v.pointer("/payload/error").filter(|e| !e.is_null()) {
                            let event_ts = ts_ms.unwrap_or(0);
                            let replay = is_fork_replay(
                                forked_from.is_some(),
                                cur_turn_ms,
                                session_id_ms,
                                meta_line_ts_ms,
                                event_ts,
                                &mut saw_post_fork_gap,
                            );
                            if !replay {
                                if let Some(sid) = session_id.as_ref() {
                                    let model = cur_model
                                        .clone()
                                        .unwrap_or_else(|| "unknown".to_string());
                                    call_seq += 1;
                                    let msg = err
                                        .get("message")
                                        .and_then(|s| s.as_str())
                                        .unwrap_or("Codex task error")
                                        .chars()
                                        .take(300)
                                        .collect::<String>();
                                    let etype = err
                                        .get("codexErrorInfo")
                                        .and_then(|s| s.as_str())
                                        .unwrap_or("codex_error")
                                        .to_string();
                                    models.push(ModelRow {
                                        id: format!("{file_tag}:err:{call_seq}"),
                                        file_path: file.canonical.clone(),
                                        session_id: sid.clone(),
                                        model_id: model.clone(),
                                        provider_id: provider_id.clone(),
                                        agent: resolve_agent(
                                            sid,
                                            is_subagent,
                                            is_guardian,
                                            agent_label.as_deref(),
                                            state_meta,
                                        ),
                                        status: "error".to_string(),
                                        started_at: event_ts,
                                        duration_ms: None,
                                        ttft_ms: None,
                                        input_tokens: 0,
                                        output_tokens: 0,
                                        reasoning_tokens: None,
                                        cache_read_tokens: 0,
                                        cache_write_tokens: 0,
                                        cancelled_by_user: 0,
                                        error_type: Some(etype),
                                        error_message: Some(msg),
                                    });
                                }
                            }
                        }
                    }
                }
                continue;
            }
            if contains_bytes(head, b"\"type\":\"turn_aborted\"") {
                active_call_start_ms = None;
                let event_ts = ts_ms.unwrap_or(0);
                let replay = is_fork_replay(
                    forked_from.is_some(),
                    cur_turn_ms,
                    session_id_ms,
                    meta_line_ts_ms,
                    event_ts,
                    &mut saw_post_fork_gap,
                );
                if !replay {
                    if let Some(sid) = session_id.as_ref() {
                        let model = cur_model
                            .clone()
                            .unwrap_or_else(|| "unknown".to_string());
                        call_seq += 1;
                        models.push(ModelRow {
                            id: format!("{file_tag}:abort:{call_seq}"),
                            file_path: file.canonical.clone(),
                            session_id: sid.clone(),
                            model_id: model.clone(),
                            provider_id: provider_id.clone(),
                            agent: resolve_agent(
                                sid,
                                is_subagent,
                                is_guardian,
                                agent_label.as_deref(),
                                state_meta,
                            ),
                            status: "cancelled".to_string(),
                            started_at: event_ts,
                            duration_ms: None,
                            ttft_ms: None,
                            input_tokens: 0,
                            output_tokens: 0,
                            reasoning_tokens: None,
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                            cancelled_by_user: 1,
                            error_type: None,
                            error_message: None,
                        });
                    }
                }
                continue;
            }
            continue;
        }

        // 6) response_item：纯字节头尾提取，绝不反序列化数 MB base64 截图 / 工具输出
        if contains_bytes(head, b"\"type\":\"response_item\"") {
            let Some(t) = ts_ms else { continue };
            if contains_bytes(head, b"\"type\":\"custom_tool_call_output\"")
                || contains_bytes(head, b"\"type\":\"function_call_output\"")
            {
                if last_llm_out_ms.is_some() {
                    pending_next_start_ms = Some(t);
                } else {
                    step_start_ms = Some(t);
                    first_token_ms = None;
                }
                let replay = is_fork_replay(
                    forked_from.is_some(),
                    cur_turn_ms,
                    session_id_ms,
                    meta_line_ts_ms,
                    t,
                    &mut saw_post_fork_gap,
                );
                if !replay {
                    if let Some(call_id) = extract_call_id(&buf) {
                        if let Some(pending) = pending_tools.remove(call_id) {
                            if pending_tools.is_empty() {
                                active_call_start_ms = Some(t);
                            }
                            if let Some(sid) = session_id.as_ref() {
                                let dur = (t - pending.started_at)
                                    .clamp(0, MAX_TOOL_DURATION_MS);
                                let status = classify_tool_output_status(
                                    &buf,
                                    &pending.tool_name,
                                    pending.command.as_deref(),
                                );
                                tools.push(ToolRow {
                                    file_path: file.canonical.clone(),
                                    session_id: sid.clone(),
                                    tool_name: pending.tool_name,
                                    status: status.to_string(),
                                    started_at: pending.started_at,
                                    duration_ms: Some(dur),
                                });
                            }
                        }
                    }
                }
                continue;
            }
            if contains_bytes(head, b"\"type\":\"custom_tool_call\"")
                || contains_bytes(head, b"\"type\":\"function_call\"")
            {
                active_call_start_ms = None;
                last_llm_out_ms = Some(t);
                last_visible_ms = Some(t);
                let replay = is_fork_replay(
                    forked_from.is_some(),
                    cur_turn_ms,
                    session_id_ms,
                    meta_line_ts_ms,
                    t,
                    &mut saw_post_fork_gap,
                );
                if !replay {
                    if let (Some(name), Some(call_id)) =
                        (extract_json_str(head, b"\"name\":\""), extract_call_id(&buf))
                    {
                        let command = extract_exec_command(&buf, name);
                        pending_tools.insert(
                            call_id.to_string(),
                            PendingTool {
                                tool_name: name.to_string(),
                                started_at: t,
                                command,
                            },
                        );
                    }
                }
                continue;
            }
            if contains_bytes(head, b"\"type\":\"reasoning\"") {
                last_llm_out_ms = Some(t);
                last_reasoning_ms = Some(t);
                continue;
            }
            if contains_bytes(head, b"\"type\":\"message\"") {
                if contains_bytes(head, b"\"role\":\"assistant\"") {
                    last_llm_out_ms = Some(t);
                    last_visible_ms = Some(t);
                } else if contains_bytes(head, b"\"role\":\"user\"") {
                    step_start_ms = Some(t);
                    pending_next_start_ms = None;
                    last_llm_out_ms = None;
                    last_reasoning_ms = None;
                    last_visible_ms = None;
                    first_token_ms = None;
                }
                continue;
            }
        }
    }

    // 未见过 session_meta 或没有 session_id 视为无效/跳过
    let Some(sid) = session_id else {
        return ParsedFile {
            canonical: file.canonical.clone(),
            size: file.size,
            mtime: file.mtime,
            session_id: None,
            skipped: true,
            session: None,
            models: Vec::new(),
            tools: Vec::new(),
        };
    };

    // provider 是会话元数据，不是入库门槛；解析完成后统一落到所有请求行，避免早退或硬编码。
    let provider_id = state_meta
        .effective_provider(&sid, file_provider.as_deref())
        .map(str::to_string)
        .unwrap_or_else(|| "unknown".to_string());
    for m in &mut models {
        m.provider_id = provider_id.clone();
    }

    // 文件末尾仍有未闭合且不在等待工具执行的 10 分钟内新鲜调用：记一条 running 供实时速度在途感知；
    // 若正在等待工具返回，则把 15 分钟内新鲜的 pending_tools 记为 running 工具（不进 model_usage，不污染实时流速）
    let parse_now = now_ms();
    if pending_tools.is_empty() {
        if let Some(st) = active_call_start_ms {
            if st > 0 && parse_now >= st && parse_now - st <= 600_000 {
                let model = cur_model
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string());
                models.push(ModelRow {
                    id: format!("{file_tag}:running"),
                    file_path: file.canonical.clone(),
                    session_id: sid.clone(),
                    model_id: model,
                    provider_id: provider_id.clone(),
                    agent: resolve_agent(
                        &sid,
                        is_subagent,
                        is_guardian,
                        agent_label.as_deref(),
                        state_meta,
                    ),
                    status: "running".to_string(),
                    started_at: st,
                    duration_ms: None,
                    ttft_ms: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: None,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cancelled_by_user: 0,
                    error_type: None,
                    error_message: None,
                });
            }
        }
    } else {
        for pending in pending_tools.into_values() {
            if pending.started_at > 0
                && parse_now >= pending.started_at
                && parse_now - pending.started_at <= 900_000
            {
                tools.push(ToolRow {
                    file_path: file.canonical.clone(),
                    session_id: sid.clone(),
                    tool_name: pending.tool_name,
                    status: "running".to_string(),
                    started_at: pending.started_at,
                    duration_ms: None,
                });
            }
        }
    }

    // 拼装会话元数据
    let tm = state_meta.threads.get(&sid);
    let parent_id = state_meta
        .spawn_parents
        .get(&sid)
        .cloned()
        .or(source_parent_id)
        .filter(|pid| pid != &sid);
    let directory = tm
        .map(|t| t.cwd.clone())
        .filter(|d| !d.is_empty())
        .unwrap_or(file_cwd);
    let title = tm.and_then(|t| normalize_title(&t.title));
    let task_type = if parent_id.is_some() || is_subagent {
        "subagent_child".to_string()
    } else if is_guardian {
        "review".to_string()
    } else {
        "interactive".to_string()
    };

    ParsedFile {
        canonical: file.canonical.clone(),
        size: file.size,
        mtime: file.mtime,
        session_id: Some(sid.clone()),
        skipped: false,
        session: Some(SessionRow {
            id: sid,
            parent_id,
            directory,
            title,
            task_type,
        }),
        models,
        tools,
    }
}

fn resolve_agent(
    sid: &str,
    is_subagent: bool,
    is_guardian: bool,
    file_agent_role: Option<&str>,
    state_meta: &StateMeta,
) -> Option<String> {
    if is_guardian {
        return Some("guardian-review".to_string());
    }
    if let Some(role) = file_agent_role.filter(|s| !s.is_empty()) {
        return Some(role.to_string());
    }
    if let Some(tm) = state_meta.threads.get(sid) {
        if let Some(role) = tm.agent_role.as_deref().filter(|s| !s.is_empty()) {
            return Some(role.to_string());
        }
        if is_subagent || tm.thread_source.as_deref() == Some("subagent") {
            return Some(
                tm.agent_nickname
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|_| "subagent".to_string())
                    .unwrap_or_else(|| "subagent".to_string()),
            );
        }
    }
    if is_subagent {
        Some("subagent".to_string())
    } else {
        Some("main".to_string())
    }
}

/// 判定当前事件是否属于 fork 线程复制的父会话历史回放前缀：
/// 1) 有 UUIDv7 `turn_id` 且早于本会话创建时间 → 必为父会话回放；
/// 2) 无 `turn_id`（老版本）时，尚未出现超过 2 秒的真实新活动且时间戳紧贴建文件时刻 → 视为回放。
fn is_fork_replay(
    is_forked: bool,
    cur_turn_ms: Option<i64>,
    session_id_ms: Option<i64>,
    meta_line_ts_ms: Option<i64>,
    event_ts_ms: i64,
    saw_post_fork_gap: &mut bool,
) -> bool {
    if !is_forked {
        return false;
    }
    if let (Some(tm), Some(sm)) = (cur_turn_ms, session_id_ms) {
        if tm < sm {
            return true;
        }
        *saw_post_fork_gap = true;
        return false;
    }
    if *saw_post_fork_gap {
        return false;
    }
    if let Some(mt) = meta_line_ts_ms {
        if (event_ts_ms - mt).abs() <= FORK_REPLAY_WINDOW_MS {
            return true;
        }
        *saw_post_fork_gap = true;
    }
    false
}

/// 提取 Codex Responses usage，并对偶发脏行（cached > input / reasoning > output）做钳制。
fn extract_usage_fields(u: &Value) -> (i64, i64, i64, i64, i64) {
    let inp = i64_field(u, "input_tokens").max(0);
    let cached = i64_field(u, "cached_input_tokens").max(0).min(inp);
    let cwrite = i64_field(u, "cache_write_input_tokens").max(0);
    let out = i64_field(u, "output_tokens").max(0);
    let reason = i64_field(u, "reasoning_output_tokens").max(0).min(out);
    (inp, cached, cwrite, out, reason)
}

fn i64_field(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(|x| x.as_i64()).unwrap_or(0)
}

fn compute_step_timing(step_start_ms: Option<i64>, end_ms: i64) -> (i64, Option<i64>) {
    if let Some(start) = step_start_ms {
        let dur = end_ms - start;
        if dur > 0 && dur <= MAX_LLM_DURATION_MS {
            return (start, Some(dur));
        }
    }
    (end_ms, None)
}

/// 单步首 token 耗时：统一口径为真实首 token（含思考段）。
/// 优先用 `event_msg/item_completed` 的 `started_at_ms`（本步首个 Reasoning / AgentMessage 项
/// 的开始时间）减步起点；该字段只有较新版 Codex 才写，旧日志回退方案 A2 的等效首 token 反推。
fn step_ttft_ms(
    step_start_ms: Option<i64>,
    first_token_ms: Option<i64>,
    duration_ms: Option<i64>,
    last_reasoning_ms: Option<i64>,
    last_visible_ms: Option<i64>,
    output_tokens: i64,
    reasoning_tokens: i64,
) -> Option<i64> {
    if let (Some(start), Some(first), Some(dur)) = (step_start_ms, first_token_ms, duration_ms) {
        let t = first - start;
        if t > 0 && t < dur {
            return Some(t);
        }
    }
    compute_step_ttft_ms(
        duration_ms,
        last_reasoning_ms,
        last_visible_ms,
        output_tokens,
        reasoning_tokens,
    )
}

/// 方案 A2（旧日志兜底）：用「末条思考项 → 末条正文/工具项」的实测可见段速率反推等效首 token 耗时。
///
/// 设可见输出 `vis_tok = output - reasoning`，可见段耗时 `vis_dt = visible_end - reasoning_end`，
/// 实测可见解码速率 `v = vis_tok / (vis_dt / 1000)`；按同速折算整段输出解码耗时
/// `decode_ms = round(output / v * 1000)`，则 `ttft_ms = duration_ms - decode_ms`。
/// 代入 `queries.rs` 的 `output / (duration_ms - ttft_ms)` 时，解码速度严格等于真实可见段速率 `v`，
/// 避免把思考时长直接塞进 `ttft_ms` 导致的 2–4 倍虚高。
fn compute_step_ttft_ms(
    duration_ms: Option<i64>,
    last_reasoning_ms: Option<i64>,
    last_visible_ms: Option<i64>,
    output_tokens: i64,
    reasoning_tokens: i64,
) -> Option<i64> {
    let dur = duration_ms?;
    if dur <= 0 || output_tokens <= 0 {
        return None;
    }
    let r_end = last_reasoning_ms?;
    let v_end = last_visible_ms?;
    let vis_dt = v_end - r_end;
    let vis_tok = (output_tokens - reasoning_tokens).max(0);
    if vis_dt < MIN_VIS_DECODE_MS || vis_tok < MIN_VIS_DECODE_TOKENS {
        return None;
    }
    let vis_speed = (vis_tok as f64) / (vis_dt as f64 / 1000.0);
    if !(MIN_VIS_SPEED_TPS..=MAX_VIS_SPEED_TPS).contains(&vis_speed) {
        return None;
    }
    // 保证 decode_ms >= output_tokens，避免在 vis_speed≈1000 边界被 queries.rs 的流式门禁舍弃
    let est_decode_ms = (((output_tokens as f64) / vis_speed) * 1000.0)
        .round()
        .max(output_tokens as f64) as i64;
    let est_ttft = dur - est_decode_ms;
    if est_ttft > 0 && est_ttft < dur {
        Some(est_ttft)
    } else {
        None
    }
}

/// 从行首 512 字节或行尾 512 字节提取 `call_id`（`function_call` 的 `call_id` 位于 `arguments` 之后）。
fn extract_call_id(line: &[u8]) -> Option<&str> {
    let head = &line[..line.len().min(FAST_EDGE_BYTES)];
    if let Some(id) = extract_json_str(head, b"\"call_id\":\"") {
        return Some(id);
    }
    if line.len() > FAST_EDGE_BYTES {
        let tail = &line[line.len().saturating_sub(FAST_EDGE_BYTES)..];
        return extract_json_str(tail, b"\"call_id\":\"");
    }
    None
}

/// 从 `function_call` 行提取 `exec_command` 的 `cmd` 参数；其余工具或异常行返回 None。
/// function_call 行通常很小；限制体积避免误把含大 base64 的非命令行整行反序列化。
fn extract_exec_command(line: &[u8], tool_name: &str) -> Option<String> {
    if tool_name != "exec_command" || line.len() > 512 * 1024 {
        return None;
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    let payload = v.get("payload")?;
    let args = payload.get("arguments")?;
    let args_v: Value = match args {
        Value::String(s) => serde_json::from_str(s).ok()?,
        Value::Object(_) => args.clone(),
        _ => return None,
    };
    let cmd = args_v.get("cmd").and_then(Value::as_str)?.trim();
    if cmd.is_empty() {
        None
    } else {
        Some(cmd.to_string())
    }
}

/// 判定 Codex 工具输出状态：返回 `"error"` / `"cancelled"` / `"expected_nonzero"` / `"completed"`。
/// 只走高置信契约规则，不做泛化正文报错文本猜测（避免把 rg/console.log 打印的错误日志误判为失败）：
/// - 非零 `Process exited with code N`（包装器头部）→ error；若包装器明确 exit 0 则直接 completed，忽略正文里的 is_error 文本；
/// - `exec_command` 的 exit 1 仅在终端命令为 diff/cmp、grep/rg（含 git grep）无匹配、git diff 差异模式等
///   高置信语义且输出没有 shell/解释器错误标记时 → expected_nonzero；
/// - `output` 文本以 `exec_command failed:` 或 `collab spawn failed` 开头 → error；
/// - `output` 文本以当前工具名开头且紧跟 `failed:` / `received invalid arguments` → error
///   （如 `write_stdin failed: Unknown process id ...`、`list_threads received invalid arguments...`）；
/// - `view_image` 的 `unable to locate image at ...`（含本地化系统错误 / os error 2）→ error；
/// - `output` 文本尾部为 `aborted by user`（如 `Wall time: ...\naborted by user`）→ cancelled；
/// - 解析后的 `output` JSON 对象/数组（含 input_text 块 text 与已反转义的 JSON 字符串）带 `isError:true` / `is_error:true` → error。
fn classify_tool_output_status(
    line: &[u8],
    tool_name: &str,
    command: Option<&str>,
) -> &'static str {
    // 超大行多为 view_image base64 结果：不整行反序列化，走字节级兜底
    if line.len() > 2 * 1024 * 1024 {
        return classify_codex_raw_line_fallback(line, tool_name, command);
    }
    let Ok(v) = serde_json::from_slice::<Value>(line) else {
        return classify_codex_raw_line_fallback(line, tool_name, command);
    };
    match v.get("payload").and_then(|p| p.get("output")) {
        Some(out) => classify_codex_output_value(out, tool_name, command),
        None => "completed",
    }
}

fn classify_codex_output_value(
    out: &Value,
    tool_name: &str,
    command: Option<&str>,
) -> &'static str {
    match out {
        Value::String(s) => classify_codex_text_status(s, tool_name, command),
        Value::Object(_) => {
            if codex_json_error_flag(out) {
                "error"
            } else if let Some(t) = out.get("text").and_then(Value::as_str) {
                classify_codex_text_status(t, tool_name, command)
            } else {
                "completed"
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if codex_json_error_flag(item) {
                    return "error";
                }
            }
            // 小数组按原顺序拼成文本后整体判定，避免退出码头与正文分块时丢失错误标记/计数。
            let mut text_parts: Vec<&str> = Vec::new();
            let mut total_len = 0usize;
            let mut oversized = false;
            for item in arr {
                let t = if let Some(st) = item.as_str() {
                    Some(st)
                } else {
                    item.get("text").and_then(Value::as_str)
                };
                if let Some(txt) = t {
                    if total_len.saturating_add(txt.len()) > 2 * 1024 * 1024 {
                        oversized = true;
                        break;
                    }
                    total_len += txt.len();
                    text_parts.push(txt);
                }
            }
            if !oversized && !text_parts.is_empty() {
                // 先逐块检查工具级失败/取消前缀（如 list_threads received invalid arguments），
                // 再拼接整体检查退出码、错误标记与 grep -c 计数。
                for txt in &text_parts {
                    match classify_codex_text_status(txt, tool_name, command) {
                        "error" => return "error",
                        "cancelled" => return "cancelled",
                        _ => {}
                    }
                }
                return classify_codex_text_status(&text_parts.join("\n"), tool_name, command);
            }
            // 超大数组不拼接；只保留明确的 error/cancelled，避免无完整正文时猜测预期非零。
            let mut cancelled = false;
            for item in arr {
                let t = if let Some(st) = item.as_str() {
                    Some(st)
                } else {
                    item.get("text").and_then(Value::as_str)
                };
                if let Some(txt) = t {
                    if has_explicit_shell_error_marker(txt) {
                        return "error";
                    }
                    match classify_codex_text_status(txt, tool_name, command) {
                        "error" => return "error",
                        "cancelled" => cancelled = true,
                        _ => {}
                    }
                }
            }
            if cancelled { "cancelled" } else { "completed" }
        }
        _ => "completed",
    }
}

fn codex_json_error_flag(v: &Value) -> bool {
    v.get("isError").and_then(Value::as_bool) == Some(true)
        || v.get("is_error").and_then(Value::as_bool) == Some(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedNonzeroKind {
    Diff,
    NoMatch,
    GrepCount,
}

fn classify_codex_text_status(
    text: &str,
    tool_name: &str,
    command: Option<&str>,
) -> &'static str {
    let t_start = text.trim_start();
    if t_start.starts_with("exec_command failed:") || t_start.starts_with("collab spawn failed") {
        return "error";
    }
    // 工具路由器/参数校验的通用失败前缀：`write_stdin failed: ...`、
    // `list_threads received invalid arguments: ...` 等。只按当前工具名精确匹配，
    // 避免把 exec_command 正文里的同名文本误判为失败。
    if starts_with_tool_failure(t_start, tool_name) {
        return "error";
    }
    // view_image 找不到/打不开图片时的固定错误文本（可能附带本地化系统错误与 os error 2）。
    if tool_name == "view_image" && t_start.starts_with("unable to locate image at ") {
        return "error";
    }
    if text.trim_end().ends_with("aborted by user") {
        return "cancelled";
    }

    // exec_command 包装器头部退出码：优先且排他（exit 0 说明 shell 成功，正文打印的报错/JSON 不算工具失败）
    let tb = text.as_bytes();
    let hdr_end = find_bytes(tb, b"\nOutput:").unwrap_or(tb.len()).min(1024);
    if let Some(code) = parse_process_exit_code(&tb[..hdr_end]) {
        return classify_process_exit_status(code, tool_name, command, text, true);
    }

    // 非 shell 工具（MCP 等）的 JSON 结果标记（限制解析尺寸跳过超大内容）
    let trimmed = text.trim();
    if trimmed.len() <= 262_144 && (trimmed.starts_with('{') || trimmed.starts_with('[')) {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let has_flag = match &v {
                Value::Array(items) => items.iter().any(codex_json_error_flag),
                _ => codex_json_error_flag(&v),
            };
            if has_flag {
                return "error";
            }
        }
    }
    "completed"
}

fn classify_process_exit_status(
    code: i64,
    tool_name: &str,
    command: Option<&str>,
    output_text: &str,
    allow_no_match: bool,
) -> &'static str {
    if code == 0 {
        return "completed";
    }
    if code == 1 {
        if let Some(kind) = expected_nonzero_kind(tool_name, command) {
            if !has_explicit_shell_error_marker(output_text) {
                let ok = match kind {
                    ExpectedNonzeroKind::Diff => true,
                    ExpectedNonzeroKind::GrepCount => grep_count_output_is_zero(output_text),
                    ExpectedNonzeroKind::NoMatch => {
                        allow_no_match && output_body_is_empty(output_text)
                    }
                };
                if ok {
                    return "expected_nonzero";
                }
            }
        }
    }
    "error"
}

/// 仅识别高置信的“exit 1 是正常结果”命令；其他非零退出一律保留为 error。
fn expected_nonzero_kind(tool_name: &str, command: Option<&str>) -> Option<ExpectedNonzeroKind> {
    if tool_name != "exec_command" {
        return None;
    }
    let command = command?.trim();
    if command.is_empty() {
        return None;
    }
    let tokens = terminal_command_tokens(command, 0)?;
    let program = command_program_name(tokens.first()?);
    let args = &tokens[1..];
    match program.as_str() {
        "diff" | "cmp" => Some(ExpectedNonzeroKind::Diff),
        "grep" | "egrep" | "fgrep" => {
            if has_grep_count_flag(args) {
                Some(ExpectedNonzeroKind::GrepCount)
            } else {
                Some(ExpectedNonzeroKind::NoMatch)
            }
        }
        "rg" => Some(ExpectedNonzeroKind::NoMatch),
        "git" => {
            let sub = args.first()?.as_str();
            match sub {
                "grep" => {
                    if has_grep_count_flag(&args[1..]) {
                        Some(ExpectedNonzeroKind::GrepCount)
                    } else {
                        Some(ExpectedNonzeroKind::NoMatch)
                    }
                }
                "diff"
                    if args.iter().skip(1).any(|a| {
                        matches!(
                            a.as_str(),
                            "--exit-code" | "--quiet" | "-q" | "--no-index"
                        )
                    }) =>
                {
                    Some(ExpectedNonzeroKind::Diff)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// 输出里出现明确的 shell / 解释器错误标记时，即使终端命令名像 grep/diff，也不能算预期非零。
fn has_explicit_shell_error_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "parsererror:",
        "traceback (most recent call last):",
        "unexpected eof",
        "syntax error",
        "syntaxerror:",
        "indentationerror:",
        "unicodeencodeerror:",
        "modulenotfounderror:",
        "commandnotfoundexception",
        "is not recognized as the name of a cmdlet",
        "is not recognized as an internal or external command",
        "missing argument in parameter list",
        "missing opening '(' after keyword",
        "variable reference is not valid",
        "fullyqualifiederrorid",
        "cannot find path",
        "/bin/bash:",
        "bash: -c:",
        "sh: 1:",
        "zsh:",
        "rg: regex parse error:",
        "grep: unrecognized option",
        "grep: invalid option",
        "no such file or directory",
        "permission denied",
        "系统找不到指定的文件",
        "文件名、目录名或卷标语法不正确",
        "拒绝访问",
    ];
    if MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    // 工具自身的错误行（含 Windows 本地化错误）通常以 `rg:` / `grep:` / `diff:` / `cmp:` 开头；
    // 只认行首，避免把 diff 正文里的上下文行误判为错误。
    text.lines().any(|line| {
        let l = line.trim_start().to_ascii_lowercase();
        l.starts_with("rg:")
            || l.starts_with("grep:")
            || l.starts_with("diff:")
            || l.starts_with("cmp:")
    })
}

fn output_body_is_empty(text: &str) -> bool {
    let Some((_, body)) = text.split_once("\nOutput:") else {
        return false;
    };
    body.trim().is_empty()
}

fn grep_count_output_is_zero(text: &str) -> bool {
    let body = text
        .split_once("\nOutput:")
        .map(|(_, b)| b)
        .unwrap_or(text);
    let Some(last) = body.lines().rev().find(|l| !l.trim().is_empty()) else {
        return true;
    };
    let last = last.trim();
    last == "0" || last.ends_with(":0")
}

fn has_grep_count_flag(args: &[String]) -> bool {
    for a in args {
        if a == "--" {
            break;
        }
        if a == "--count" {
            return true;
        }
        if a.starts_with('-') && !a.starts_with("--") && a[1..].contains('c') {
            return true;
        }
    }
    false
}

fn terminal_command_tokens(command: &str, depth: usize) -> Option<Vec<String>> {
    if depth > 2 {
        return None;
    }
    let mut segments = shell_lex_segments(command);
    let mut tokens = segments.pop()?;
    while tokens.first().map_or(false, |t| is_env_assignment(t)) {
        tokens.remove(0);
    }
    if tokens.is_empty() {
        return None;
    }
    let program = command_program_name(&tokens[0]);
    if program == "ssh" {
        let remote = tokens.last()?.clone();
        if remote == tokens[0] {
            return None;
        }
        if remote
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, ';' | '|' | '&'))
        {
            return terminal_command_tokens(&remote, depth + 1);
        }
        return None;
    }
    if matches!(program.as_str(), "bash" | "sh" | "zsh") {
        for i in 1..tokens.len() {
            let a = &tokens[i];
            if a == "-c"
                || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('c'))
            {
                if let Some(script) = tokens.get(i + 1) {
                    return terminal_command_tokens(script, depth + 1);
                }
            }
        }
        return None;
    }
    Some(tokens)
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn command_program_name(token: &str) -> String {
    let trimmed = token.trim_matches(|c| c == '"' || c == '\'');
    let base = trimmed
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// 按 shell 顶层分隔符（; && || | 换行）切段，同时保留引号内的分隔符；
/// 双引号内的 `\"` 视为转义引号，便于识别 ssh 远端命令中的终端命令。
fn shell_lex_segments(command: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut token_started = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut chars = command.chars().peekable();

    fn flush_token(tokens: &mut Vec<String>, current: &mut String, token_started: &mut bool) {
        if *token_started {
            tokens.push(std::mem::take(current));
            *token_started = false;
        }
    }
    fn flush_segment(
        segments: &mut Vec<Vec<String>>,
        tokens: &mut Vec<String>,
        current: &mut String,
        token_started: &mut bool,
    ) {
        flush_token(tokens, current, token_started);
        if !tokens.is_empty() {
            segments.push(std::mem::take(tokens));
        }
    }

    while let Some(c) = chars.next() {
        if escaped {
            current.push(c);
            token_started = true;
            escaped = false;
            continue;
        }
        if c == '\\' && !in_single {
            let escape_next = match chars.peek().copied() {
                Some('"') | Some('\\') => true,
                Some(n) if !in_double => {
                    n.is_whitespace() || matches!(n, '\'' | ';' | '|' | '&')
                }
                _ => false,
            };
            if escape_next {
                escaped = true;
                token_started = true;
                continue;
            }
            current.push(c);
            token_started = true;
            continue;
        }
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                current.push(c);
            }
            token_started = true;
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else {
                current.push(c);
            }
            token_started = true;
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                token_started = true;
            }
            '"' => {
                in_double = true;
                token_started = true;
            }
            ';' | '\n' | '\r' => {
                flush_segment(&mut segments, &mut tokens, &mut current, &mut token_started);
            }
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                flush_segment(&mut segments, &mut tokens, &mut current, &mut token_started);
            }
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                    flush_segment(&mut segments, &mut tokens, &mut current, &mut token_started);
                } else {
                    current.push(c);
                    token_started = true;
                }
            }
            c if c.is_whitespace() => {
                flush_token(&mut tokens, &mut current, &mut token_started);
            }
            _ => {
                current.push(c);
                token_started = true;
            }
        }
    }
    flush_segment(&mut segments, &mut tokens, &mut current, &mut token_started);
    segments
}

/// 当前工具自身的失败前缀（高置信、与工具名绑定，不做泛化正文猜测）：
/// - `<tool> failed: ...`（如 write_stdin failed: Unknown process id ...）
/// - `<tool> received invalid arguments...`（参数校验失败）
fn starts_with_tool_failure(text: &str, tool_name: &str) -> bool {
    if tool_name.is_empty() {
        return false;
    }
    let Some(rest) = text.strip_prefix(tool_name) else {
        return false;
    };
    if !rest.chars().next().map_or(true, |c| c.is_whitespace()) {
        return false;
    }
    let rest = rest.trim_start();
    rest.starts_with("failed:") || rest.starts_with("received invalid arguments")
}

fn parse_process_exit_code(hdr: &[u8]) -> Option<i64> {
    let pos = find_bytes(hdr, b"Process exited with code ")?;
    let mut i = pos + b"Process exited with code ".len();
    while i < hdr.len() && (hdr[i] == b' ' || hdr[i] == b'\t') {
        i += 1;
    }
    let start = i;
    if i < hdr.len() && hdr[i] == b'-' {
        i += 1;
    }
    let digits = i;
    while i < hdr.len() && hdr[i].is_ascii_digit() {
        i += 1;
    }
    if i == digits {
        return None;
    }
    std::str::from_utf8(&hdr[start..i]).ok()?.parse::<i64>().ok()
}

/// 超大 JSON 行 / 非标准行兜底：只扫描前 1 KB 的包装器字段与 `output` 开头前缀。
fn classify_codex_raw_line_fallback(
    line: &[u8],
    tool_name: &str,
    command: Option<&str>,
) -> &'static str {
    let probe = &line[..line.len().min(1024)];
    if contains_bytes(probe, b"\"output\":\"exec_command failed:")
        || contains_bytes(probe, b"\"output\":\"collab spawn failed")
    {
        return "error";
    }
    if let Some(code) = parse_process_exit_code(probe) {
        let probe_text = String::from_utf8_lossy(probe);
        return classify_process_exit_status(code, tool_name, command, &probe_text, false);
    }
    let tail_start = line.len().saturating_sub(128);
    if find_bytes(&line[tail_start..], b"aborted by user").is_some() {
        return "cancelled";
    }
    "completed"
}

/// 从字节片里提取简单 JSON 字符串值（不含转义引号的短字段：timestamp / name / call_id）。
fn extract_json_str<'a>(haystack: &'a [u8], needle: &[u8]) -> Option<&'a str> {
    let pos = find_bytes(haystack, needle)?;
    let rest = &haystack[pos + needle.len()..];
    let end = rest.iter().position(|&b| b == b'"')?;
    std::str::from_utf8(&rest[..end]).ok()
}

/// 从字节片里提取简单 JSON 整数值（如 item_completed 尾部的 `"started_at_ms":1798389160381`）。
fn extract_json_i64(haystack: &[u8], needle: &[u8]) -> Option<i64> {
    let pos = find_bytes(haystack, needle)?;
    let rest = &haystack[pos + needle.len()..];
    let end = rest
        .iter()
        .position(|b| !(b.is_ascii_digit() || *b == b'-'))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    std::str::from_utf8(&rest[..end]).ok()?.parse::<i64>().ok()
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    find_bytes(haystack, needle).is_some()
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut i = 0;
    while i <= limit {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_iso_ms(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// 解码 UUIDv7 前 48 位 Unix 毫秒时间戳。
fn uuidv7_ms(u: &str) -> Option<i64> {
    let bytes = u.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    // 标准格式 8-4-4-4-12，第 14 索引位为版本号 '7'
    if bytes[8] != b'-' || bytes[13] != b'-' || bytes[14] != b'7' {
        return None;
    }
    let mut hex12 = [0u8; 12];
    hex12[..8].copy_from_slice(&bytes[0..8]);
    hex12[8..12].copy_from_slice(&bytes[9..13]);
    let s = std::str::from_utf8(&hex12).ok()?;
    i64::from_str_radix(s, 16).ok()
}

fn file_stem_tag(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let trimmed = name
        .strip_suffix(".jsonl.zst")
        .or_else(|| name.strip_suffix(".jsonl"))
        .unwrap_or(&name);
    trimmed
        .strip_prefix("rollout-")
        .unwrap_or(trimmed)
        .to_string()
}

fn normalize_title(raw: &str) -> Option<String> {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let clean: String = first_line.chars().take(120).collect();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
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
        let dir = std::env::temp_dir().join(format!(
            "codex-indexer-test-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_zst(path: &Path, lines: &[&str]) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let body = lines.join("\n") + "\n";
        let compressed = zstd::stream::encode_all(body.as_bytes(), 3).unwrap();
        fs::write(path, compressed).unwrap();
    }

    fn write_jsonl(path: &Path, lines: &[&str]) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let body = lines.join("\n") + "\n";
        fs::write(path, body).unwrap();
    }

    fn make_state_db(path: &Path, sql: &str) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads(
                id TEXT PRIMARY KEY,
                title TEXT,
                first_user_message TEXT,
                cwd TEXT,
                model_provider TEXT,
                thread_source TEXT,
                agent_nickname TEXT,
                agent_role TEXT
             );
             CREATE TABLE thread_spawn_edges(
                parent_thread_id TEXT NOT NULL,
                child_thread_id TEXT NOT NULL PRIMARY KEY,
                status TEXT NOT NULL DEFAULT 'open'
             );",
        )
        .unwrap();
        conn.execute_batch(sql).unwrap();
    }

    fn iso_after_ms(offset_ms: i64) -> String {
        (chrono::Utc::now() + chrono::Duration::milliseconds(offset_ms))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    #[test]
    fn indexes_all_providers_recovers_provider_sync_and_includes_archived() {
        let dir = temp_dir("provider-sync");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");

        // 1) 历史官方会话：当前被 Codex++ 改成了 custom，但在 provider-sync 备份里是 openai
        let sid_recovered = "019f79a0-ee76-7981-a351-e92701051d8c";
        // 2) 真正的自定义中转会话：备份与当前都是 custom → 必须纳入并保留 custom provider
        let sid_custom = "01a09c64-c703-7691-8315-8f0fcab52415";
        // 3) 归档的官方会话：备份是 openai、当前被改写为 custom → 恢复 openai 并纳入
        let sid_archived = "019f5ae5-3adf-7722-95ac-3e94d76a54da";

        make_state_db(
            &codex_home
                .join("backups_state/provider-sync/20261008043323/db/state_5.sqlite"),
            &format!(
                "INSERT INTO threads VALUES('{sid_recovered}','官方主会话','','C:\\proj','openai','user',NULL,NULL);
                 INSERT INTO threads VALUES('{sid_custom}','中转会话','','C:\\proj','custom','user',NULL,NULL);
                 INSERT INTO threads VALUES('{sid_archived}','归档官方','','C:\\proj','openai','user',NULL,NULL);"
            ),
        );
        make_state_db(
            &codex_home.join("state_5.sqlite"),
            &format!(
                "INSERT INTO threads VALUES('{sid_recovered}','官方主会话','','C:\\proj','custom','user',NULL,NULL);
                 INSERT INTO threads VALUES('{sid_custom}','中转会话','','C:\\proj','custom','user',NULL,NULL);
                 INSERT INTO threads VALUES('{sid_archived}','归档官方','','C:\\proj','custom','user',NULL,NULL);"
            ),
        );

        write_zst(
            &codex_home.join(format!("sessions/2026/07/19/rollout-2026-07-19-{sid_recovered}.jsonl.zst")),
            &[
                &format!(r#"{{"timestamp":"2026-07-19T09:00:00.000Z","type":"session_meta","payload":{{"id":"{sid_recovered}","model_provider":"custom","cwd":"C:\\proj","thread_source":"user"}}}}"#),
                // 无模型名但带真实用量 → 记 unknown，不丢请求
                r#"{"timestamp":"2026-07-19T09:00:01.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":0,"total_tokens":110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":0,"total_tokens":110}}}}"#,
                r#"{"timestamp":"2026-07-19T09:00:02.000Z","type":"event_msg","payload":{"type":"task_started"}}"#,
                r#"{"timestamp":"2026-07-19T09:00:02.001Z","type":"turn_context","payload":{"turn_id":"019f79a0-f32a-77f0-9bef-bf49f1849673","model":"gpt-5.6-luna"}}"#,
                r#"{"timestamp":"2026-07-19T09:00:05.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{}","call_id":"call_1"}}"#,
                // 工具跑了 10 秒，随后 token_count 才到达；LLM 耗时应为 3000ms 而非 13000ms
                r#"{"timestamp":"2026-07-19T09:00:15.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_1","output":"Process exited with code 0\nok"}}"#,
                r#"{"timestamp":"2026-07-19T09:00:15.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1100,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":210,"reasoning_output_tokens":90,"total_tokens":1310},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":90,"total_tokens":1200}}}}"#,
                // 重复的 rate_limit 刷新帧 → 必须去重
                r#"{"timestamp":"2026-07-19T09:00:16.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1100,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":210,"reasoning_output_tokens":90,"total_tokens":1310},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":90,"total_tokens":1200}}}}"#,
            ],
        );

        write_zst(
            &codex_home.join(format!("sessions/2026/09/14/rollout-2026-09-14-{sid_custom}.jsonl.zst")),
            &[
                &format!(r#"{{"timestamp":"2026-09-14T04:10:00.000Z","type":"session_meta","payload":{{"id":"{sid_custom}","model_provider":"custom","cwd":"C:\\proj"}}}}"#),
                r#"{"timestamp":"2026-09-14T04:10:01.000Z","type":"turn_context","payload":{"model":"gpt-6-astra"}}"#,
                r#"{"timestamp":"2026-09-14T04:10:05.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":99999,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":999,"reasoning_output_tokens":0,"total_tokens":100998},"last_token_usage":{"input_tokens":99999,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":999,"reasoning_output_tokens":0,"total_tokens":100998}}}}"#,
            ],
        );

        write_zst(
            &codex_home.join(format!("archived_sessions/rollout-2026-07-13-{sid_archived}.jsonl.zst")),
            &[
                &format!(r#"{{"timestamp":"2026-07-13T10:00:00.000Z","type":"session_meta","payload":{{"id":"{sid_archived}","model_provider":"custom","cwd":"C:\\proj"}}}}"#),
                r#"{"timestamp":"2026-07-13T10:00:01.000Z","type":"turn_context","payload":{"model":"gpt-5.6-terra"}}"#,
                r#"{"timestamp":"2026-07-13T10:00:04.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":500,"cached_input_tokens":200,"cache_write_input_tokens":0,"output_tokens":50,"reasoning_output_tokens":10,"total_tokens":550},"last_token_usage":{"input_tokens":500,"cached_input_tokens":200,"cache_write_input_tokens":0,"output_tokens":50,"reasoning_output_tokens":10,"total_tokens":550}}}}"#,
            ],
        );

        let mut indexer = CodexIndexer::new(codex_home, index_db.clone());
        let stats = indexer.ensure_fresh(true).unwrap();
        assert!(stats.available);
        assert_eq!(stats.sessions, 3);
        assert_eq!(stats.requests, 4);
        assert_eq!(stats.tools, 1);

        let conn = Connection::open(&index_db).unwrap();
        let (dur, inp, cached, out, reason): (Option<i64>, i64, i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT duration_ms, input_tokens, cache_read_input_tokens, output_tokens, reasoning_tokens
                   FROM codex_model_usage WHERE session_id = ?1 AND model_id = 'gpt-5.6-luna'",
                [sid_recovered],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(dur, Some(3000));
        assert_eq!((inp, cached, out, reason), (1000, 800, 200, Some(90)));

        let (unknown_model, unknown_input): (String, i64) = conn
            .query_row(
                "SELECT model_id, input_tokens FROM codex_model_usage
                  WHERE session_id = ?1 AND model_id = 'unknown'",
                [sid_recovered],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(unknown_model, "unknown");
        assert_eq!(unknown_input, 100);

        let (tname, tstatus, tdur): (String, String, Option<i64>) = conn
            .query_row(
                "SELECT tool_name, status, duration_ms FROM codex_tool_usage",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((tname.as_str(), tstatus.as_str(), tdur), ("exec_command", "completed", Some(10_000)));

        let custom_provider: String = conn
            .query_row(
                "SELECT provider_id FROM codex_model_usage WHERE session_id = ?1",
                [sid_custom],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(custom_provider, "custom");
        let custom_tokens: i64 = conn
            .query_row(
                "SELECT input_tokens FROM codex_model_usage WHERE session_id = ?1",
                [sid_custom],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(custom_tokens, 99_999);
        for sid in [sid_recovered, sid_archived] {
            let provider: String = conn
                .query_row(
                    "SELECT provider_id FROM codex_model_usage WHERE session_id = ?1",
                    [sid],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(provider, "openai");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_fork_replay_and_preserves_paginated_segments_and_tur_dedup() {
        let dir = temp_dir("fork-and-segments");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");

        let parent_sid = "019f79a0-ee76-7981-a351-e92701051d8c";
        let child_sid = "019f79a4-a91e-7983-9490-83628606df62";

        // Forked 子会话：前一条 turn_id 早于 child_sid 应被跳过，后一条为真实新增
        write_jsonl(
            &codex_home.join(format!("sessions/2026/07/19/rollout-2026-07-19-{child_sid}.jsonl")),
            &[
                &format!(r#"{{"timestamp":"2026-07-19T09:11:02.266Z","type":"session_meta","payload":{{"id":"{child_sid}","forked_from_id":"{parent_sid}","model_provider":"openai","cwd":"C:\\proj","thread_source":"subagent","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"{parent_sid}"}}}}}}}}}}"#),
                r#"{"timestamp":"2026-07-19T09:11:02.266Z","type":"turn_context","payload":{"turn_id":"019f79a0-f32a-77f0-9bef-bf49f1849673","model":"gpt-5.6-luna"}}"#,
                r#"{"timestamp":"2026-07-19T09:11:02.266Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":16000,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":240,"reasoning_output_tokens":0,"total_tokens":16240},"last_token_usage":{"input_tokens":16000,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":240,"reasoning_output_tokens":0,"total_tokens":16240}}}}"#,
                r#"{"timestamp":"2026-07-19T09:11:02.951Z","type":"turn_context","payload":{"turn_id":"019f79a4-a98d-7052-ac37-3c11100dd10d","model":"gpt-5.6-luna"}}"#,
                // token_usage_record + 同值 token_count → 只计 1 次
                r#"{"timestamp":"2026-07-19T09:11:14.090Z","type":"token_usage_record","payload":{"response_id":"resp_abc","usage":{"input_tokens":2000,"cached_input_tokens":1500,"cache_write_input_tokens":0,"output_tokens":300,"reasoning_output_tokens":120,"total_tokens":2300}}}"#,
                r#"{"timestamp":"2026-07-19T09:11:14.200Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":18000,"cached_input_tokens":1500,"cache_write_input_tokens":0,"output_tokens":540,"reasoning_output_tokens":120,"total_tokens":18540},"last_token_usage":{"input_tokens":2000,"cached_input_tokens":1500,"cache_write_input_tokens":0,"output_tokens":300,"reasoning_output_tokens":120,"total_tokens":2300}}}}"#,
            ],
        );

        // 分页续写双段共享同一个 parent_sid
        write_zst(
            &codex_home.join(format!("sessions/2026/07/19/rollout-2026-07-19-{parent_sid}.jsonl.zst")),
            &[
                &format!(r#"{{"timestamp":"2026-07-19T09:00:00.000Z","type":"session_meta","payload":{{"id":"{parent_sid}","model_provider":"openai","cwd":"C:\\proj"}}}}"#),
                r#"{"timestamp":"2026-07-19T09:00:01.000Z","type":"turn_context","payload":{"model":"gpt-5.6-luna"}}"#,
                r#"{"timestamp":"2026-07-19T09:00:05.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":100,"reasoning_output_tokens":0,"total_tokens":1100},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":100,"reasoning_output_tokens":0,"total_tokens":1100}}}}"#,
            ],
        );
        write_zst(
            &codex_home.join(format!("sessions/2026/07/19/rollout-2026-07-19-{parent_sid}_019f79a5-0000-7000-8000-000000000001.jsonl.zst")),
            &[
                &format!(r#"{{"timestamp":"2026-07-19T09:20:00.000Z","type":"session_meta","payload":{{"id":"{parent_sid}","model_provider":"openai","cwd":"C:\\proj"}}}}"#),
                r#"{"timestamp":"2026-07-19T09:20:01.000Z","type":"turn_context","payload":{"model":"gpt-5.6-luna"}}"#,
                r#"{"timestamp":"2026-07-19T09:20:05.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":0,"total_tokens":2200},"last_token_usage":{"input_tokens":2000,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":0,"total_tokens":2200}}}}"#,
            ],
        );

        let mut indexer = CodexIndexer::new(codex_home, index_db.clone());
        let stats = indexer.ensure_fresh(true).unwrap();
        assert_eq!(stats.sessions, 2);
        assert_eq!(stats.requests, 3); // 1 real child call + 2 paginated parent segment calls

        let conn = Connection::open(&index_db).unwrap();
        let child_sum: i64 = conn
            .query_row(
                "SELECT SUM(input_tokens + output_tokens) FROM codex_model_usage WHERE session_id = ?1",
                [child_sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(child_sum, 2300);

        let parent_sum: i64 = conn
            .query_row(
                "SELECT SUM(input_tokens + output_tokens) FROM codex_model_usage WHERE session_id = ?1",
                [parent_sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parent_sum, 3300);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn computes_a2_ttft_and_decode_speed_without_inflation() {
        let dir = temp_dir("a2-decode-ttft");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");
        let pricing_path = dir.join("pricing.json");
        crate::pricing::ensure_migrated(&pricing_path);

        let sid = "019f79a0-ee76-7981-a351-e92701051d8c";
        // task_started=09:00:02.000Z, reasoning=09:00:04.000Z, assistant=09:00:05.000Z
        // dur=3000ms, vis_dt=1000ms, out=200, reason=120 => vis_tok=80 => vis_speed=80 tok/s
        // est_decode_ms = 200 / 80 * 1000 = 2500ms => ttft_ms = 500ms
        // 查询层解码速度 = 200 / (3.0 - 0.5) = 80.0 tok/s（绝不虚高为 200 tok/s）
        write_jsonl(
            &codex_home.join(format!("sessions/2026/07/19/rollout-2026-07-19-{sid}.jsonl")),
            &[
                &format!(r#"{{"timestamp":"2026-07-19T09:00:00.000Z","type":"session_meta","payload":{{"id":"{sid}","model_provider":"openai","cwd":"C:\\proj"}}}}"#),
                r#"{"timestamp":"2026-07-19T09:00:02.000Z","type":"event_msg","payload":{"type":"task_started"}}"#,
                r#"{"timestamp":"2026-07-19T09:00:02.001Z","type":"turn_context","payload":{"model":"gpt-5.6-luna"}}"#,
                r#"{"timestamp":"2026-07-19T09:00:04.000Z","type":"response_item","payload":{"type":"reasoning","id":"r1"}}"#,
                r#"{"timestamp":"2026-07-19T09:00:05.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[]}}"#,
                r#"{"timestamp":"2026-07-19T09:00:05.010Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":120,"total_tokens":1200},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":120,"total_tokens":1200}}}}"#,
            ],
        );

        let mut indexer = CodexIndexer::new(codex_home, index_db.clone());
        indexer.ensure_fresh(true).unwrap();

        let qconn = crate::unified::open_query(
            &index_db,
            &dir.join("no-zcode.sqlite"),
            crate::sources::SourceFilter::Codex,
        )
        .unwrap();
        let range = crate::types::Range { from: None, to: None };
        let summary = crate::queries::get_summary(&qconn, &range, &pricing_path).unwrap();
        let models = crate::queries::get_model_stats(&qconn, &range, &pricing_path).unwrap();
        assert_eq!(models.len(), 1);
        assert!((summary.decode_tokens_per_sec.unwrap() - 80.0).abs() < 1e-6);
        assert!((models[0].decode_tokens_per_sec.unwrap() - 80.0).abs() < 1e-6);
        assert_eq!(models[0].avg_ttft_ms, Some(500));

        // 噪声门槛：可见 token < 20 或可见时长 < 200ms 时不生成 ttft
        assert_eq!(compute_step_ttft_ms(Some(3000), Some(4000), Some(4100), 200, 120), None);
        assert_eq!(compute_step_ttft_ms(Some(3000), Some(4000), Some(5000), 130, 120), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefers_item_completed_started_at_ms_as_first_token() {
        let dir = temp_dir("item-completed-ttft");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");
        let pricing_path = dir.join("pricing.json");
        crate::pricing::ensure_migrated(&pricing_path);

        let sid = "019f79a0-ee76-7981-a351-e92701051d8d";
        // task_started=09:00:02.000Z；Reasoning item started_at_ms=09:00:04.000Z（+2000ms，首 token）
        // completed_at_ms=09:00:05.000Z；token_usage_record=09:00:05.000Z → duration=3000ms
        // 首 token 取 item_completed.started_at_ms − 步起点 = 2000ms（真实首 token，含思考段），
        // 不受 A2 的可见段门槛（reasoning / function_call 的 response_item 同毫秒落盘）影响。
        write_jsonl(
            &codex_home.join(format!("sessions/2026/12/28/rollout-2026-12-28-{sid}.jsonl")),
            &[
                &format!(r#"{{"timestamp":"2026-12-28T09:00:00.000Z","type":"session_meta","payload":{{"id":"{sid}","model_provider":"openai","cwd":"C:\\proj"}}}}"#),
                r#"{"timestamp":"2026-12-28T09:00:02.000Z","type":"event_msg","payload":{"type":"task_started"}}"#,
                r#"{"timestamp":"2026-12-28T09:00:02.001Z","type":"turn_context","payload":{"model":"gpt-5.6-luna"}}"#,
                r#"{"timestamp":"2026-12-28T09:00:05.000Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t","turn_id":"u","item":{"type":"Reasoning","id":"r1","summary_text":["..."]},"started_at_ms":1798448404000,"completed_at_ms":1798448405000}}"#,
                r#"{"timestamp":"2026-12-28T09:00:05.000Z","type":"response_item","payload":{"type":"reasoning","id":"r1"}}"#,
                r#"{"timestamp":"2026-12-28T09:00:05.001Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"call_1"}}"#,
                r#"{"timestamp":"2026-12-28T09:00:05.002Z","type":"token_usage_record","payload":{"model":"gpt-5.6-luna","usage":{"input_tokens":1000,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":120,"total_tokens":1200}}}"#,
            ],
        );

        let mut indexer = CodexIndexer::new(codex_home, index_db.clone());
        indexer.ensure_fresh(true).unwrap();

        let qconn = crate::unified::open_query(
            &index_db,
            &dir.join("no-zcode.sqlite"),
            crate::sources::SourceFilter::Codex,
        )
        .unwrap();
        let range = crate::types::Range { from: None, to: None };
        let models = crate::queries::get_model_stats(&qconn, &range, &pricing_path).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].avg_ttft_ms, Some(2000));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "reads real ~/.codex into temp db for manual verification"]
    fn real_codex_index_and_query_smoke() {
        let dir = temp_dir("real-codex-smoke");
        let index_db = dir.join("codex-smoke.sqlite");
        let pricing_path = dir.join("pricing.json");
        crate::pricing::ensure_migrated(&pricing_path);

        let t0 = Instant::now();
        let mut indexer = CodexIndexer::new(default_codex_home(), index_db.clone());
        let stats = indexer.ensure_fresh(true).unwrap();
        let cold_ms = t0.elapsed().as_millis();

        // 强制过节流窗口测试增量空转耗时
        indexer.last_check = None;
        let t1 = Instant::now();
        let inc = indexer.ensure_fresh(false).unwrap();
        let inc_ms = t1.elapsed().as_millis();

        let qconn = crate::unified::open_query(
            &index_db,
            &dir.join("no-zcode.sqlite"),
            crate::sources::SourceFilter::Codex,
        )
        .unwrap();
        let range = crate::types::Range { from: None, to: None };
        let summary = crate::queries::get_summary(&qconn, &range, &pricing_path).unwrap();
        let models = crate::queries::get_model_stats(&qconn, &range, &pricing_path).unwrap();
        let latency = crate::queries::get_latency_stats(&qconn, &range).unwrap();
        let ttft_rows: i64 = qconn
            .query_row(
                "SELECT COUNT(*) FROM model_usage WHERE status='completed' AND time_to_first_token_ms IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let providers = crate::queries::get_provider_stats(
            &qconn,
            &range,
            &pricing_path,
            &HashMap::from([
                ("cx:openai".to_string(), "OpenAI".to_string()),
                ("cx:custom".to_string(), "Custom".to_string()),
                ("cx:unknown".to_string(), "Unknown".to_string()),
            ]),
        )
        .unwrap();

        println!(
            "REAL CODEX SMOKE: cold={}ms inc={}ms files={} sessions={} requests={} tools={} ttft_cov={}/{} ({:.1}%)",
            cold_ms,
            inc_ms,
            stats.files,
            stats.sessions,
            stats.requests,
            stats.tools,
            ttft_rows,
            summary.requests,
            (ttft_rows as f64) * 100.0 / (summary.requests.max(1) as f64)
        );
        println!(
            "  SUMMARY: req={} sess={} in={} out={} cache_read={} reason={} tps={:?} decode={:?} cost=${:.2} unpriced={:?}",
            summary.requests,
            summary.sessions,
            summary.input_tokens,
            summary.output_tokens,
            summary.cache_read_tokens,
            summary.reasoning_tokens,
            summary.tokens_per_sec,
            summary.decode_tokens_per_sec,
            summary.cost,
            summary.unpriced_models
        );
        for m in &models {
            println!(
                "  MODEL {:22} req={:>6} tps={:>6} decode={:>6} ttft={:>7} cost=${:.2}",
                m.model_id,
                m.requests,
                m.tokens_per_sec.map(|v| format!("{v:.1}")).unwrap_or("-".into()),
                m.decode_tokens_per_sec.map(|v| format!("{v:.1}")).unwrap_or("-".into()),
                m.avg_ttft_ms.map(|v| format!("{:.2}s", (v as f64) / 1000.0)).unwrap_or("-".into()),
                m.cost
            );
        }
        for l in &latency {
            println!(
                "  LATENCY {:20} p50={:?}ms p95={:?}ms ttftP50={:?}ms ttftP95={:?}ms",
                l.model_id, l.p50_ms, l.p95_ms, l.ttft_p50_ms, l.ttft_p95_ms
            );
        }
        for p in &providers {
            println!("  PROVIDER {} ({}) req={} cost=${:.2}", p.name, p.provider_id, p.requests, p.cost);
        }

        assert!(stats.available);
        assert!(stats.requests > 0);
        assert!(inc.parsed_files <= stats.files);
        assert!(!models.is_empty());
        assert!(summary.decode_tokens_per_sec.is_some());
        assert!(ttft_rows > 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn indexes_custom_provider_completed_and_running() {
        let dir = temp_dir("custom-running");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");
        let sid = "01a2ac23-bef7-7353-b9ea-427f4424cd03";
        let path = codex_home.join(format!(
            "sessions/2026/12/25/rollout-2026-12-25T15-39-13-{sid}.jsonl"
        ));
        let t0 = iso_after_ms(0);
        let t1 = iso_after_ms(500);
        let lines = vec![
            format!(
                r#"{{"timestamp":"{t0}","type":"session_meta","payload":{{"id":"{sid}","cwd":"C:\\proj","model_provider":"custom"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"{t0}","type":"turn_context","payload":{{"model":"deepseek-v4.1-flash","cwd":"C:\\proj"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"{t0}","type":"event_msg","payload":{{"type":"task_started"}}}}"#
            ),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_jsonl(&path, &refs);

        let mut indexer = CodexIndexer::new(codex_home.clone(), index_db.clone());
        let st1 = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st1.parsed_files, 1);
        assert_eq!(st1.requests, 1);

        let conn = Connection::open(&index_db).unwrap();
        let (status, model, provider): (String, String, String) = conn
            .query_row(
                "SELECT status, model_id, provider_id FROM codex_model_usage WHERE session_id = ?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(model, "deepseek-v4.1-flash");
        assert_eq!(provider, "custom");
        drop(conn);

        let usage = format!(
            r#"{{"timestamp":"{t1}","type":"token_usage_record","payload":{{"response_id":"resp_custom_1","usage":{{"input_tokens":1200,"cached_input_tokens":200,"cache_write_input_tokens":0,"output_tokens":150,"reasoning_output_tokens":30,"total_tokens":1350}}}}}}"#
        );
        let mut body = fs::read_to_string(&path).unwrap();
        body.push_str(&usage);
        body.push('\n');
        fs::write(&path, body).unwrap();

        indexer.last_check = None;
        let st2 = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st2.parsed_files, 1);
        assert_eq!(st2.requests, 1);

        let conn = Connection::open(&index_db).unwrap();
        let (status, model, provider, input, output): (String, String, String, i64, i64) = conn
            .query_row(
                "SELECT status, model_id, provider_id, input_tokens, output_tokens
                   FROM codex_model_usage WHERE session_id = ?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(status, "completed");
        assert_eq!(model, "deepseek-v4.1-flash");
        assert_eq!(provider, "custom");
        assert_eq!((input, output), (1200, 150));
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM codex_model_usage WHERE session_id = ?1",
                [sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "running 行应被 completed 行替换而非叠加");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uses_payload_model_fallback_and_unknown_provider() {
        let dir = temp_dir("payload-model");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");
        let sid = "01a2ac23-0000-7000-8000-000000000001";
        let path = codex_home.join(format!(
            "sessions/2026/12/25/rollout-2026-12-25T15-40-00-{sid}.jsonl"
        ));
        let t0 = iso_after_ms(0);
        let lines = vec![
            format!(
                r#"{{"timestamp":"{t0}","type":"session_meta","payload":{{"id":"{sid}","cwd":"C:\\proj"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"{t0}","type":"token_usage_record","payload":{{"model":"deepseek-v4.1-flash","response_id":"resp_fallback","usage":{{"input_tokens":300,"cached_input_tokens":100,"cache_write_input_tokens":0,"output_tokens":40,"reasoning_output_tokens":5,"total_tokens":340}}}}}}"#
            ),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_jsonl(&path, &refs);

        let mut indexer = CodexIndexer::new(codex_home, index_db.clone());
        let st = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st.requests, 1);

        let conn = Connection::open(&index_db).unwrap();
        let (model, provider, status): (String, String, String) = conn
            .query_row(
                "SELECT model_id, provider_id, status FROM codex_model_usage WHERE session_id = ?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(model, "deepseek-v4.1-flash");
        assert_eq!(provider, "unknown");
        assert_eq!(status, "completed");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_subagent_attaches_to_custom_parent() {
        let dir = temp_dir("custom-subagent");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");
        let parent_sid = "019f79a0-ee76-7981-a351-e92701051d8c";
        let child_sid = "019f79a0-f32a-77f0-9bef-bf49f1849673";
        let t0 = iso_after_ms(0);

        let parent_lines = vec![
            format!(
                r#"{{"timestamp":"{t0}","type":"session_meta","payload":{{"id":"{parent_sid}","cwd":"C:\\proj","model_provider":"custom"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"{t0}","type":"turn_context","payload":{{"model":"deepseek-v4.1-flash","cwd":"C:\\proj"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"{t0}","type":"token_usage_record","payload":{{"response_id":"resp_parent","usage":{{"input_tokens":100,"output_tokens":10}}}}}}"#
            ),
        ];
        let parent_refs: Vec<&str> = parent_lines.iter().map(String::as_str).collect();
        write_jsonl(
            &codex_home.join(format!(
                "sessions/2026/12/25/rollout-2026-12-25T15-41-00-{parent_sid}.jsonl"
            )),
            &parent_refs,
        );

        let child_lines = vec![
            format!(
                r#"{{"timestamp":"{t0}","type":"session_meta","payload":{{"id":"{child_sid}","cwd":"C:\\proj","model_provider":"custom","thread_source":"subagent","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"{parent_sid}","agent_role":"researcher"}}}}}}}}}}"#
            ),
            format!(
                r#"{{"timestamp":"{t0}","type":"turn_context","payload":{{"model":"deepseek-v4.1-flash","cwd":"C:\\proj"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"{t0}","type":"token_usage_record","payload":{{"response_id":"resp_child","usage":{{"input_tokens":50,"output_tokens":5}}}}}}"#
            ),
        ];
        let child_refs: Vec<&str> = child_lines.iter().map(String::as_str).collect();
        write_jsonl(
            &codex_home.join(format!(
                "sessions/2026/12/25/rollout-2026-12-25T15-41-01-{child_sid}.jsonl"
            )),
            &child_refs,
        );

        let mut indexer = CodexIndexer::new(codex_home, index_db.clone());
        let st = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st.sessions, 2);

        let conn = Connection::open(&index_db).unwrap();
        let (parent_id, task_type): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT parent_id, task_type FROM codex_session WHERE id = ?1",
                [child_sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(parent_id.as_deref(), Some(parent_sid));
        assert_eq!(task_type.as_deref(), Some("subagent_child"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fork_subagent_replayed_parent_session_meta_keeps_child_identity() {
        // 新版 Codex（0.180+）fork 子智能体 rollout：第 0 行是子会话自身 session_meta，
        // 第 1 行起回放父会话历史（含父会话 session_meta：id=父、thread_source=user）。
        // 子会话必须保留自己的 id / parent_id / 用量归属，不能被父回放 meta 覆盖并回父会话。
        let dir = temp_dir("fork-replay-meta");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");
        let parent_sid = "01a2b81b-ff94-7352-ae7b-1c7d9b47dba2";
        let child_sid = "01a2b81c-8400-78f1-94f7-186a42585d8e";
        let old_turn_id = "01a2b81c-44bd-7733-a475-d71bbb908b5c"; // 早于 child_sid → 回放
        let own_turn_id = "01a2b81c-843d-7d73-87bf-15b17acc3f75"; // 晚于 child_sid → 子会话真实新增
        let t0 = "2026-12-27T15:26:46.314Z";

        // 父会话自身文件（无回放 meta）
        let parent_lines = vec![
            format!(
                r#"{{"timestamp":"2026-12-27T15:26:12.413Z","type":"session_meta","payload":{{"id":"{parent_sid}","cwd":"C:\\proj","model_provider":"custom","thread_source":"user","source":"vscode"}}}}"#
            ),
            r#"{"timestamp":"2026-12-27T15:26:13.000Z","type":"turn_context","payload":{"model":"deepseek-v4.1-flash","turn_id":"01a2b81b-ff97-7733-8313-a5198020953f"}}"#.to_string(),
            r#"{"timestamp":"2026-12-27T15:26:20.000Z","type":"token_usage_record","payload":{"response_id":"resp_parent","usage":{"input_tokens":100,"output_tokens":10}}}"#.to_string(),
        ];
        let parent_refs: Vec<&str> = parent_lines.iter().map(String::as_str).collect();
        write_jsonl(
            &codex_home.join(format!(
                "sessions/2026/12/27/rollout-2026-12-27T23-26-12-{parent_sid}.jsonl"
            )),
            &parent_refs,
        );

        // 子会话文件：自身 meta → 父回放 meta → 父旧 turn 回放（应跳过）→ 子自身 turn + 用量
        let child_lines = vec![
            format!(
                r#"{{"timestamp":"{t0}","type":"session_meta","payload":{{"id":"{child_sid}","session_id":"{parent_sid}","forked_from_id":"{parent_sid}","parent_thread_id":"{parent_sid}","cwd":"C:\\proj","model_provider":"custom","thread_source":"subagent","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"{parent_sid}","depth":1,"agent_nickname":"Faraday"}}}}}}}}}}"#
            ),
            format!(
                r#"{{"timestamp":"{t0}","type":"session_meta","payload":{{"id":"{parent_sid}","session_id":"{parent_sid}","cwd":"C:\\proj","model_provider":"custom","thread_source":"user","source":"vscode"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"{t0}","type":"turn_context","payload":{{"model":"deepseek-v4.1-flash","turn_id":"{old_turn_id}"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"2026-12-27T15:26:47.000Z","type":"token_usage_record","payload":{{"response_id":"resp_replayed_parent","usage":{{"input_tokens":900,"output_tokens":90}}}}}}"#
            ),
            format!(
                r#"{{"timestamp":"2026-12-27T15:26:47.500Z","type":"turn_context","payload":{{"model":"deepseek-v4.1-flash","turn_id":"{own_turn_id}"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"2026-12-27T15:26:52.000Z","type":"token_usage_record","payload":{{"thread_id":"{child_sid}","response_id":"resp_child","usage":{{"input_tokens":50,"output_tokens":5}}}}}}"#
            ),
        ];
        let child_refs: Vec<&str> = child_lines.iter().map(String::as_str).collect();
        write_jsonl(
            &codex_home.join(format!(
                "sessions/2026/12/27/rollout-2026-12-27T23-26-46-{child_sid}.jsonl"
            )),
            &child_refs,
        );

        let mut indexer = CodexIndexer::new(codex_home, index_db.clone());
        let st = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st.sessions, 2);
        assert_eq!(st.requests, 2);

        let conn = Connection::open(&index_db).unwrap();
        let (parent_id, task_type): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT parent_id, task_type FROM codex_session WHERE id = ?1",
                [child_sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(parent_id.as_deref(), Some(parent_sid));
        assert_eq!(task_type.as_deref(), Some("subagent_child"));

        let parent_task: String = conn
            .query_row(
                "SELECT task_type FROM codex_session WHERE id = ?1",
                [parent_sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parent_task, "interactive", "父会话不能被回放 meta 或子文件改写");

        let child_input: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(input_tokens), 0) FROM codex_model_usage WHERE session_id = ?1",
                [child_sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(child_input, 50, "子会话只计自身真实新增调用，回放前缀应跳过");
        let parent_input: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(input_tokens), 0) FROM codex_model_usage WHERE session_id = ?1",
                [parent_sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parent_input, 100, "父会话用量不能被混入子智能体用量");

        let file_sid: String = conn
            .query_row(
                "SELECT session_id FROM codex_files WHERE path LIKE ?1",
                [format!("%{child_sid}%")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(file_sid, child_sid, "codex_files 也必须归属子会话 id");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_meta_migration_reparses_collapsed_children() {
        // 模拟修复前已入库的坏状态：子文件指纹已记录且与磁盘一致（Windows 下句柄未关时 mtime
        // 冻结、size 已到终值，单靠指纹不会重解析），子会话被旧解析并回父会话。升级后
        // session_meta_version 迁移清空 codex_files 触发重解析，子会话行与用量归属应被纠正。
        let dir = temp_dir("session-meta-migration");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");
        let parent_sid = "01a2b81b-ff94-7352-ae7b-1c7d9b47dba2";
        let child_a = "01a2b81c-8400-78f1-94f7-186a42585d8e";
        let child_b = "01a2b81c-844e-7831-a3bd-46f277466b98";
        let t0 = "2026-12-27T15:26:46.314Z";

        let mut paths = Vec::new();
        for (child_sid, tag, input) in [
            (child_a, "resp_a", 50),
            (child_b, "resp_b", 70),
        ] {
            let path = codex_home.join(format!(
                "sessions/2026/12/27/rollout-2026-12-27T23-26-46-{child_sid}.jsonl"
            ));
            let lines = vec![
                format!(
                    r#"{{"timestamp":"{t0}","type":"session_meta","payload":{{"id":"{child_sid}","session_id":"{parent_sid}","forked_from_id":"{parent_sid}","parent_thread_id":"{parent_sid}","cwd":"C:\\proj","model_provider":"custom","thread_source":"subagent","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"{parent_sid}","depth":1}}}}}}}}}}"#
                ),
                format!(
                    r#"{{"timestamp":"{t0}","type":"session_meta","payload":{{"id":"{parent_sid}","session_id":"{parent_sid}","cwd":"C:\\proj","model_provider":"custom","thread_source":"user","source":"vscode"}}}}"#
                ),
                format!(
                    r#"{{"timestamp":"2026-12-27T15:26:47.500Z","type":"turn_context","payload":{{"model":"deepseek-v4.1-flash","turn_id":"01a2b81c-8500-7000-8000-000000000001"}}}}"#
                ),
                format!(
                    r#"{{"timestamp":"2026-12-27T15:26:52.000Z","type":"token_usage_record","payload":{{"response_id":"{tag}","usage":{{"input_tokens":{input},"output_tokens":5}}}}}}"#
                ),
            ];
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            write_jsonl(&path, &refs);
            paths.push(path);
        }

        // 修复前坏状态：两个子文件的指纹都已是最新（size/mtime 与磁盘一致），session_id 却是父 id
        {
            let conn = open_index_db(&index_db).unwrap();
            ensure_tables(&conn).unwrap();
            for (k, v) in [
                ("schema_version", SCHEMA_VERSION),
                ("provider_scope_version", PROVIDER_SCOPE_VERSION),
                ("tool_status_version", TOOL_STATUS_VERSION),
            ] {
                conn.execute(
                    "INSERT INTO codex_meta(key,value) VALUES(?1,?2)",
                    params![k, v],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO codex_session(id,parent_id,directory,title,task_type)
                 VALUES(?1,NULL,'C:\\proj','collapsed','subagent_child')",
                [parent_sid],
            )
            .unwrap();
            for (path, tag) in paths.iter().zip(["resp_a", "resp_b"]) {
                let meta = fs::metadata(path).unwrap();
                let mtime = meta
                    .modified()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64;
                let canonical = canonical_key(path);
                conn.execute(
                    "INSERT INTO codex_files(path,size,mtime,session_id,skipped)
                     VALUES(?1,?2,?3,?4,0)",
                    params![canonical, meta.len() as i64, mtime, parent_sid],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO codex_model_usage(
                        id,file_path,session_id,model_id,provider_id,agent,status,
                        started_at,duration_ms,time_to_first_token_ms,input_tokens,output_tokens,
                        reasoning_tokens,cache_read_input_tokens,cache_creation_input_tokens,
                        retry_count,cancelled_by_user,context_exceeded,error_type,error_code,error_message
                     ) VALUES(
                        ?1,?2,?3,'deepseek-v4.1-flash','custom','subagent','completed',
                        1798385212000,1000,100,50,5,0,0,0,0,0,0,NULL,NULL,NULL
                     )",
                    params![format!("stale:{tag}"), canonical, parent_sid],
                )
                .unwrap();
            }
        }

        let mut indexer = CodexIndexer::new(codex_home, index_db.clone());
        let st = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st.parsed_files, 2, "迁移应清空指纹并重解析 2 个子文件");
        assert_eq!(st.sessions, 2);
        assert_eq!(st.requests, 2);

        let conn = Connection::open(&index_db).unwrap();
        let child_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM codex_session WHERE parent_id = ?1 AND task_type = 'subagent_child'",
                [parent_sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(child_rows, 2);
        let stale_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM codex_model_usage WHERE id LIKE 'stale:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stale_rows, 0, "旧归属行应随文件重解析被替换");
        let migrated: String = conn
            .query_row(
                "SELECT value FROM codex_meta WHERE key = 'session_meta_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(migrated, SESSION_META_VERSION);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_reparses_skipped_files_without_clearing_history() {
        let dir = temp_dir("provider-migration");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");
        let sid = "01a2ac23-0000-7000-8000-000000000002";
        let path = codex_home.join(format!(
            "sessions/2026/12/25/rollout-2026-12-25T15-42-00-{sid}.jsonl"
        ));
        let lines = vec![
            format!(
                r#"{{"timestamp":"2026-12-25T00:00:00.000Z","type":"session_meta","payload":{{"id":"{sid}","cwd":"C:\\proj","model_provider":"custom"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"2026-12-25T00:00:01.000Z","type":"turn_context","payload":{{"model":"deepseek-v4.1-flash","cwd":"C:\\proj"}}}}"#
            ),
            format!(
                r#"{{"timestamp":"2026-12-25T00:00:02.000Z","type":"token_usage_record","payload":{{"response_id":"resp_migrated","usage":{{"input_tokens":100,"output_tokens":10}}}}}}"#
            ),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_jsonl(&path, &refs);

        let meta = fs::metadata(&path).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let canonical = canonical_key(&path);

        {
            let conn = open_index_db(&index_db).unwrap();
            ensure_tables(&conn).unwrap();
            conn.execute(
                "INSERT INTO codex_meta(key,value) VALUES('schema_version', ?1)",
                [SCHEMA_VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO codex_files(path,size,mtime,session_id,skipped)
                 VALUES(?1,?2,?3,?4,1)",
                params![canonical, meta.len() as i64, mtime, sid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO codex_session(id,parent_id,directory,title,task_type)
                 VALUES('hist-official',NULL,'C:\\old','history','interactive')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO codex_model_usage(
                    id,file_path,session_id,model_id,provider_id,agent,status,
                    started_at,duration_ms,time_to_first_token_ms,input_tokens,output_tokens,
                    reasoning_tokens,cache_read_input_tokens,cache_creation_input_tokens,
                    retry_count,cancelled_by_user,context_exceeded,error_type,error_code,error_message
                 ) VALUES(
                    'hist-row','old-path','hist-official','gpt-5.6-luna','openai','main','completed',
                    1000,100,10,50,10,0,0,0,0,0,0,NULL,NULL,NULL
                 )",
                [],
            )
            .unwrap();
        }

        let mut indexer = CodexIndexer::new(codex_home, index_db.clone());
        let st = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st.parsed_files, 1);
        assert_eq!(st.files, 1);
        assert_eq!(st.sessions, 2);
        assert_eq!(st.requests, 2);

        let conn = Connection::open(&index_db).unwrap();
        let provider: String = conn
            .query_row(
                "SELECT provider_id FROM codex_model_usage WHERE session_id = ?1",
                [sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(provider, "custom");
        let historical: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM codex_model_usage WHERE id = 'hist-row'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(historical, 1, "迁移不应清空已入库历史总账");
        let scope: String = conn
            .query_row(
                "SELECT value FROM codex_meta WHERE key = 'provider_scope_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(scope, PROVIDER_SCOPE_VERSION);
        let skipped: i64 = conn
            .query_row(
                "SELECT skipped FROM codex_files WHERE path = ?1",
                [canonical],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(skipped, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_dedupes_and_upstream_deletion_retains_history() {
        let dir = temp_dir("mig-retain");
        let sessions_dir = dir.join("sessions").join("2026").join("12").join("18");
        let archived_dir = dir.join("archived_sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::create_dir_all(&archived_dir).unwrap();

        let lines = [
            r#"{"timestamp":"2026-12-18T01:00:00.000Z","type":"session_meta","payload":{"id":"019b0000-0000-7000-8000-000000000001","cwd":"C:\\proj","model_provider":"openai"}}"#,
            r#"{"timestamp":"2026-12-18T01:00:00.100Z","type":"turn_context","payload":{"model":"gpt-5.2-codex"}}"#,
            r#"{"timestamp":"2026-12-18T01:00:00.200Z","type":"event_msg","payload":{"type":"task_started"}}"#,
            r#"{"timestamp":"2026-12-18T01:00:01.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"call_1","arguments":"{}"}}"#,
            r#"{"timestamp":"2026-12-18T01:00:01.500Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_1","output":"ok"}}"#,
            r#"{"timestamp":"2026-12-18T01:00:02.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":200,"reasoning_output_tokens":50,"total_tokens":1200},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":200,"reasoning_output_tokens":50,"total_tokens":1200}}}}"#,
        ]
        .join("\n")
            + "\n";

        let active_path = sessions_dir.join("rollout-2026-12-18T01-00-00-019b0000.jsonl");
        fs::write(&active_path, lines.as_bytes()).unwrap();

        let index_db = dir.join("index.sqlite");
        let mut indexer = CodexIndexer::new(dir.clone(), index_db.clone());
        let st0 = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st0.files, 1);
        assert_eq!(st0.sessions, 1);
        assert_eq!(st0.requests, 1);
        assert_eq!(st0.tools, 1);

        // 1) 纯归档搬迁 sessions -> archived_sessions（size/mtime 不变）：免重解析且零重复计数
        let archived_jsonl = archived_dir.join("rollout-2026-12-18T01-00-00-019b0000.jsonl");
        fs::rename(&active_path, &archived_jsonl).unwrap();
        indexer.last_check = None;
        let st1 = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st1.parsed_files, 0, "纯搬迁应原地改绑 file_path 免重解析");
        assert_eq!(st1.files, 1);
        assert_eq!(st1.requests, 1);
        assert_eq!(st1.tools, 1);

        // 2) 归档重压缩 .jsonl -> .jsonl.zst：清理旧路径行再解析新路径，model/tool 均零重复
        let archived_zst = archived_dir.join("rollout-2026-12-18T01-00-00-019b0000.jsonl.zst");
        fs::write(
            &archived_zst,
            zstd::stream::encode_all(lines.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        fs::remove_file(&archived_jsonl).unwrap();
        indexer.last_check = None;
        let st2 = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st2.parsed_files, 1);
        assert_eq!(st2.files, 1);
        assert_eq!(st2.requests, 1);
        assert_eq!(st2.tools, 1);

        // 3) 上游删除 rollout 文件：仅清 codex_files，session/model_usage/tool_usage 全部保留
        fs::remove_file(&archived_zst).unwrap();
        indexer.last_check = None;
        let st3 = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st3.files, 0);
        assert_eq!(st3.sessions, 1, "历史会话不应被孤儿清理删除");
        assert_eq!(st3.requests, 1, "历史模型用量必须保留");
        assert_eq!(st3.tools, 1, "历史工具记录必须保留");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn syncs_thread_renames_from_state_name_and_session_index() {
        let dir = temp_dir("rename-sync");
        let codex_home = dir.join(".codex");
        let index_db = dir.join("index.sqlite");
        let sid = "01a2ad0e-61d9-77e2-ae97-6e39bcb49e06";

        make_state_db(
            &codex_home.join("state_5.sqlite"),
            &format!(
                "INSERT INTO threads VALUES('{sid}','旧标题','','C:\\proj','openai','user',NULL,NULL);"
            ),
        );
        {
            let conn = Connection::open(codex_home.join("state_5.sqlite")).unwrap();
            conn.execute("ALTER TABLE threads ADD COLUMN name TEXT", [])
                .unwrap();
        }

        let rollout = codex_home.join(format!(
            "sessions/2026/12/25/rollout-2026-12-25-{sid}.jsonl"
        ));
        write_jsonl(
            &rollout,
            &[
                &format!(r#"{{"timestamp":"2026-12-25T01:00:00.000Z","type":"session_meta","payload":{{"id":"{sid}","cwd":"C:\\proj","model_provider":"openai"}}}}"#),
                r#"{"timestamp":"2026-12-25T01:00:00.100Z","type":"turn_context","payload":{"model":"gpt-5.2-codex"}}"#,
                r#"{"timestamp":"2026-12-25T01:00:00.200Z","type":"event_msg","payload":{"type":"task_started"}}"#,
                r#"{"timestamp":"2026-12-25T01:00:02.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":200,"reasoning_output_tokens":50,"total_tokens":1200},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":200,"reasoning_output_tokens":50,"total_tokens":1200}}}}"#,
            ],
        );

        let read_title = |db: &Path| -> String {
            Connection::open(db)
                .unwrap()
                .query_row(
                    "SELECT title FROM codex_session WHERE id = ?1",
                    [sid],
                    |r| r.get(0),
                )
                .unwrap()
        };

        let mut indexer = CodexIndexer::new(codex_home.clone(), index_db.clone());
        indexer.ensure_fresh(true).unwrap();
        assert_eq!(read_title(&index_db), "旧标题");

        // 1) 新版 Codex 改名写入 state_5.threads.name；仅改这一列也必须刷新标题。
        let v1 = indexer.data_version();
        std::thread::sleep(Duration::from_millis(10));
        {
            let conn = Connection::open(codex_home.join("state_5.sqlite")).unwrap();
            conn.execute(
                "UPDATE threads SET name = ?1 WHERE id = ?2",
                params!["用户改名", sid],
            )
            .unwrap();
        }
        indexer.last_check = None;
        indexer.ensure_fresh(false).unwrap();
        assert_eq!(read_title(&index_db), "用户改名");
        assert!(indexer.data_version() > v1, "state rename must bump data_version");

        // 2) threads.name 是用户改名的真源；session_index 同时变化也不能反向覆盖它。
        let v2 = indexer.data_version();
        let index_path = codex_home.join("session_index.jsonl");
        write_jsonl(
            &index_path,
            &[
                &format!(r#"{{"id":"{sid}","thread_name":"索引最新标题","updated_at":"2026-12-25T12:00:00.0000000Z"}}"#),
                &format!(r#"{{"id":"{sid}","thread_name":"过期旧标题","updated_at":"2026-12-25T11:00:00.0000000Z"}}"#),
            ],
        );
        indexer.last_check = None;
        indexer.ensure_fresh(false).unwrap();
        assert_eq!(read_title(&index_db), "用户改名");
        assert!(indexer.data_version() > v2, "index rename must bump data_version");

        // 3) 旧版 state 尚未回写 threads.name 时，回退到 session_index 最新时间戳；
        //    乱序旧行不能覆盖较新标题。
        std::thread::sleep(Duration::from_millis(10));
        {
            let conn = Connection::open(codex_home.join("state_5.sqlite")).unwrap();
            conn.execute("UPDATE threads SET name = NULL WHERE id = ?1", [sid])
                .unwrap();
        }
        indexer.last_check = None;
        indexer.ensure_fresh(false).unwrap();
        assert_eq!(read_title(&index_db), "索引最新标题");

        // 4) 缺时间戳时以文件顺序为准，后追加行覆盖前值。
        let mut body = fs::read_to_string(&index_path).unwrap();
        body.push_str(&format!(
            "{{\"id\":\"{sid}\",\"thread_name\":\"最终改名\"}}\n"
        ));
        fs::write(&index_path, body).unwrap();
        indexer.last_check = None;
        indexer.ensure_fresh(false).unwrap();
        assert_eq!(read_title(&index_db), "最终改名");

        let _ = fs::remove_dir_all(&dir);
    }
}
#[cfg(test)]
mod tool_output_status_tests {
    use super::*;
    use serde_json::json;

    fn line_with_output(out: Value) -> Vec<u8> {
        json!({
            "timestamp": "2026-12-26T18:00:00Z",
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": "call_1",
                "output": out
            }
        })
        .to_string()
        .into_bytes()
    }

    fn classify_cmd(cmd: &str, out: Value) -> &'static str {
        classify_tool_output_status(&line_with_output(out), "exec_command", Some(cmd))
    }

    fn exit_output(code: i64, body: &str) -> Value {
        json!(format!(
            "Chunk ID: a\nWall time: 0.1s\nProcess exited with code {code}\nOutput:\n{body}"
        ))
    }

    #[test]
    fn classifies_exit_code_prefix_cancel_and_json_flags_conservatively() {
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("Chunk ID: a\nWall time: 0.1s\nProcess exited with code 2\nOutput:\nfail")),
                "exec_command",
                None
            ),
            "error"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("Chunk ID: a\nWall time: 0.1s\nProcess exited with code 0\nOutput:\nrg found Process exited with code 1 and \"isError\":true")),
                "exec_command",
                None
            ),
            "completed"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("exec_command failed: CreateProcess { message: \"Rejected(...)\" }")),
                "exec_command",
                None
            ),
            "error"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("collab spawn failed: agent thread limit reached")),
                "spawn_agent",
                None
            ),
            "error"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("Wall time: 2.1 seconds\naborted by user")),
                "exec_command",
                None
            ),
            "cancelled"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("{\"isError\":true,\"content\":[{\"type\":\"text\",\"text\":\"boom\"}]}")),
                "mcp_tool",
                None
            ),
            "error"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!([
                    {"type":"input_image","image_url":"data:image/png;base64,AAAA"},
                    {"type":"input_text","text":"{\"is_error\":true,\"msg\":\"x\"}"}
                ])),
                "mcp_tool",
                None
            ),
            "error"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("普通正文里提到 is_error=true 或 Illegal return statement")),
                "exec_command",
                None
            ),
            "completed"
        );
    }

    #[test]
    fn classifies_tool_level_failures_without_guessing_output_text() {
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("unable to locate image at `C:\\missing.jpg`: 系统找不到指定的文件。 (os error 2)")),
                "view_image",
                None
            ),
            "error"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("write_stdin failed: Unknown process id 80316")),
                "write_stdin",
                None
            ),
            "error"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!([
                    {"type":"input_text","text":"Wall time: 0.0063 seconds\nOutput:"},
                    {"type":"input_text","text":"list_threads received invalid arguments: arguments: Unrecognized key: \"projectId\"."}
                ])),
                "list_threads",
                None
            ),
            "error"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("create_thread received invalid arguments.")),
                "create_thread",
                None
            ),
            "error"
        );
        // exec_command 正文里出现同名失败文本，不能误判为工具失败
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("Chunk ID: a\nWall time: 0.1s\nProcess exited with code 0\nOutput:\nwrite_stdin failed: test")),
                "exec_command",
                None
            ),
            "completed"
        );
        // 其他工具的失败前缀不跨工具误判；js 输出文本不做泛化报错猜测
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("write_stdin failed: Unknown process id")),
                "exec_command",
                None
            ),
            "completed"
        );
        assert_eq!(
            classify_tool_output_status(
                &line_with_output(json!("ERR ReferenceError: WebSocket is not defined")),
                "js",
                None
            ),
            "completed"
        );
    }

    #[test]
    fn classifies_high_confidence_expected_nonzero_commands() {
        assert_eq!(
            classify_cmd("diff a b", exit_output(1, "1c1\n< a\n---\n> b")),
            "expected_nonzero"
        );
        assert_eq!(
            classify_cmd(
                r#"ssh -o ConnectTimeout=8 nas "cd /tmp && diff a b""#,
                exit_output(1, "1c1\n< a\n---\n> b")
            ),
            "expected_nonzero"
        );
        assert_eq!(
            classify_cmd("grep -c 'request error' log", exit_output(1, "0")),
            "expected_nonzero"
        );
        assert_eq!(
            classify_cmd(
                r#"ssh -o ConnectTimeout=8 nas "docker logs x | grep -c 'chat done'; docker logs x | grep -c 'request error'""#,
                exit_output(1, "---\n17\n0")
            ),
            "expected_nonzero"
        );
        assert_eq!(classify_cmd("rg foo src", exit_output(1, "")), "expected_nonzero");
        assert_eq!(
            classify_cmd("git grep -n foo HEAD -- src/a.rs", exit_output(1, "")),
            "expected_nonzero"
        );
        assert_eq!(
            classify_cmd("git diff --exit-code a b", exit_output(1, "@@ -1 +1 @@")),
            "expected_nonzero"
        );
        assert_eq!(classify_cmd("cmp a b", exit_output(1, "")), "expected_nonzero");
        // 包装器明确 exit 0 时，仍以 0 为准
        assert_eq!(classify_cmd("diff a b", exit_output(0, "same")), "completed");
    }

    #[test]
    fn keeps_nonzero_failures_and_ambiguous_cases_as_errors() {
        assert_eq!(classify_cmd("diff a b", exit_output(2, "diff: trouble")), "error");
        assert_eq!(classify_cmd("grep foo log", exit_output(2, "")), "error");
        assert_eq!(
            classify_cmd(
                "grep foo log",
                exit_output(1, "ParserError: \nLine |\n   2 | foo")
            ),
            "error"
        );
        assert_eq!(
            classify_cmd(
                r#"git grep -n foo HEAD -- src/{a.rs,b.rs}"#,
                exit_output(1, "ParserError: \nLine |\nMissing argument in parameter list.")
            ),
            "error"
        );
        assert_eq!(
            classify_cmd(
                r#"ssh nas "python3 -c 'print(1)' && grep -n foo file""#,
                exit_output(1, r#"/bin/bash: -c: line 1: unexpected EOF while looking for matching quote"#)
            ),
            "error"
        );
        assert_eq!(
            classify_cmd(
                r#"rg -l foo src 2>$null | Select-Object -First 20"#,
                exit_output(1, "C:\\a\nC:\\b")
            ),
            "error"
        );
        assert_eq!(
            classify_cmd("grep -c 'chat done' log", exit_output(1, "17")),
            "error"
        );
        assert_eq!(
            classify_cmd(
                "python -c 'raise RuntimeError()'",
                exit_output(1, "Traceback (most recent call last):\nRuntimeError")
            ),
            "error"
        );
        assert_eq!(classify_cmd("some-unknown-command", exit_output(1, "")), "error");
        assert_eq!(
            classify_cmd(
                "diff a b",
                exit_output(1, "Traceback (most recent call last):\nboom")
            ),
            "error"
        );
        // rg 同时有匹配输出与 Windows 本地化错误行时，不能因为终端命令是 rg 就吞成预期非零
        assert_eq!(
            classify_cmd(
                r#"rg -n -- "foo" src --glob '*.css'"#,
                exit_output(
                    1,
                    "rg: --glob: 系统找不到指定的文件。 (os error 2)\nsrc\\a.css:1:foo"
                )
            ),
            "error"
        );
        // 普通 no-match 要求输出为空；带匹配行的 exit 1 属于异常情况
        assert_eq!(
            classify_cmd("rg foo src", exit_output(1, "src\\a.ts:1:foo")),
            "error"
        );
    }

    #[test]
    fn reported_thread_nonzero_exit_cases_are_split_conservatively() {
        assert_eq!(
            classify_cmd(
                r#"ssh -o ConnectTimeout=8 nas "cd /volume2/docker/opencode2api && cat docker-compose.yml; echo ---; diff docker-compose.yml.bak-20261206 docker-compose.yml""#,
                exit_output(1, "7,8c7,8\n< a\n---\n> b")
            ),
            "expected_nonzero"
        );
        assert_eq!(
            classify_cmd(
                r#"ssh -o ConnectTimeout=8 nas "docker logs x | grep -c 'chat done'; docker logs x | grep -c 'request error'""#,
                exit_output(1, "---\n17\n0")
            ),
            "expected_nonzero"
        );
        assert_eq!(
            classify_cmd(
                r#"ssh -o ConnectTimeout=8 nas "docker exec x sh -c 'cat a' | python3 -c \"print(1)\"""#,
                exit_output(1, "ParserError: \nLine |\n   2 | Missing argument in parameter list.")
            ),
            "error"
        );
        assert_eq!(
            classify_cmd(
                "@'\nprint('x')\n'@ | python -",
                exit_output(1, "Traceback (most recent call last):\nUnicodeEncodeError: 'gbk' codec can't encode character")
            ),
            "error"
        );
        assert_eq!(
            classify_cmd(
                r#"rg -l "foo" "$env:USERPROFILE\.zcode" 2>$null | Select-Object -First 20"#,
                exit_output(1, "C:\\Users\\a\nC:\\Users\\b")
            ),
            "error"
        );
    }

    #[test]
    fn extracts_exec_command_arguments_for_parser_wiring() {
        let args = json!({"cmd": "grep -c x log"}).to_string();
        let line = json!({
            "timestamp": "2026-12-26T18:00:00Z",
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "exec_command",
                "arguments": args,
                "call_id": "call_1"
            }
        })
        .to_string();
        assert_eq!(
            extract_exec_command(line.as_bytes(), "exec_command").as_deref(),
            Some("grep -c x log")
        );
        assert_eq!(extract_exec_command(line.as_bytes(), "write_stdin"), None);
    }

    #[test]
    fn parser_wires_command_into_expected_nonzero_classification() {
        let dir = std::env::temp_dir().join(format!(
            "codex-expected-nonzero-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sid = "019b0000-0000-7000-8000-000000000001";
        let path = dir.join(format!("rollout-2026-12-28T00-00-00-{sid}.jsonl"));
        let diff_args = json!({"cmd": "diff a b"}).to_string();
        let py_args = json!({"cmd": "python -c 'raise RuntimeError()'"}).to_string();
        let lines = vec![
            json!({
                "timestamp": "2026-12-28T09:00:00.000Z",
                "type": "session_meta",
                "payload": {"id": sid, "cwd": "C:\\proj", "model_provider": "openai"}
            })
            .to_string(),
            json!({
                "timestamp": "2026-12-28T09:00:01.000Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "exec_command",
                    "arguments": diff_args,
                    "call_id": "call_diff"
                }
            })
            .to_string(),
            json!({
                "timestamp": "2026-12-28T09:00:02.000Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call_output",
                    "call_id": "call_diff",
                    "output": "Chunk ID: a\nWall time: 0.1s\nProcess exited with code 1\nOutput:\n1c1\n< a\n---\n> b"
                }
            })
            .to_string(),
            json!({
                "timestamp": "2026-12-28T09:00:03.000Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "exec_command",
                    "arguments": py_args,
                    "call_id": "call_py"
                }
            })
            .to_string(),
            json!({
                "timestamp": "2026-12-28T09:00:04.000Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call_output",
                    "call_id": "call_py",
                    "output": "Chunk ID: a\nWall time: 0.1s\nProcess exited with code 1\nOutput:\nTraceback (most recent call last):\nRuntimeError"
                }
            })
            .to_string(),
        ];
        fs::write(&path, lines.join("\n") + "\n").unwrap();
        let meta = fs::metadata(&path).unwrap();
        let file = RolloutFile {
            path: path.clone(),
            canonical: path.to_string_lossy().to_string(),
            size: meta.len(),
            mtime: 0,
            is_zst: false,
        };
        let parsed = parse_rollout_file(&file, &StateMeta::default());
        assert_eq!(parsed.tools.len(), 2);
        assert_eq!(parsed.tools[0].status, "expected_nonzero");
        assert_eq!(parsed.tools[1].status, "error");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn huge_base64_line_uses_fast_header_fallback_without_full_parse() {
        let mut s = String::from("{\"type\":\"response_item\",\"payload\":{\"output\":\"Process exited with code 3\\nOutput: ");
        s.push_str(&"A".repeat(3 * 1024 * 1024));
        s.push_str("\"}}");
        assert_eq!(
            classify_tool_output_status(s.as_bytes(), "exec_command", None),
            "error"
        );
    }
}
