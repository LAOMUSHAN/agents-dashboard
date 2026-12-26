//! Antigravity 会话库索引器。
//!
//! 数据源为 `~/.gemini/antigravity`（以及同系列的 `-cli` / `-ide` / `-backup`）下的
//! `conversations/<uuid>.db` 与 `conversation_summaries.db`。
//!
//! 运行边界与 `dsh.rs` / `claude.rs` 一致：
//! - 没有后台线程、定时器或文件 watcher；只在 `ensure_fresh` 被调用时工作。
//! - 调用方只在 App 运行、窗口可见时调用；App 退出后不再读盘。
//! - 只写共享索引库 `dsh-index.sqlite` 的 `antigravity_*` 表，源库始终只读打开。
//!
//! 解析口径：
//! - 必须联合 `steps`（含 `step_type=23` CHECKPOINT 压缩调用）与 `gen_metadata`
//!   （提供模型 slug、TTFT、流式耗时与无 usage 失败原因），按 `execution_id` + `step_indices`
//!   对齐并用 `response_id / message_id` 去重，避免重复计数或漏计。
//! - `input_tokens = usage.input_tokens + usage.cache_read_tokens`：Antigravity 的 input
//!   不含缓存读，而查询层/计价口径要求含缓存命中的总 prompt。
//! - `usage.#9` 为 `thinking_output_tokens`（推理 tokens），`usage.#10` 为正文/工具输出。
//! - 推理档位与路由后缀（`-tiered` / `-xhigh` / `-high` 等）统一剥离并表。
//! - 无工作区会话（`outside-of-project`）映射为空字符串 `""`，与 DSH/Claude 对齐。

use crate::error::AppError;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: &str = "2";
const DEFAULT_BUDGET_MS: u64 = 250;

const STEP_USER_INPUT: u64 = 14;
const STEP_PLANNER_RESPONSE: u64 = 15;
const STEP_ERROR_MESSAGE: u64 = 17;
const STEP_CHECKPOINT: u64 = 23;

const STATUS_PENDING: i64 = 1;
const STATUS_RUNNING: i64 = 2;
const STATUS_DONE: i64 = 3;
/// CHECKPOINT 上下文压缩清理后的已完成态（metadata.#9 用量与 #4 工具信息完整保留）
const STATUS_CLEARED: i64 = 5;
const STATUS_CANCELED: i64 = 6;
const STATUS_ERROR: i64 = 7;
const STATUS_GENERATING: i64 = 8;
const STATUS_INTERRUPTED: i64 = 12;

/// 权威 RUNNING 状态对应的单会话 `.db`/WAL 静默防僵死上限（30 分钟，覆盖长命令/编译/渲染同时防崩溃残留）
const MAX_LIVE_FILE_IDLE_MS: i64 = 30 * 60 * 1000;
/// 刚派生尚未落盘 `.db` 的新会话，依据 `conversation_summaries.db` 自身新鲜度的允许窗口（5 分钟）
const MAX_LIVE_NEW_SESSION_MS: i64 = 5 * 60 * 1000;
/// 工具步骤 running 态新鲜度上限（15 分钟）
const MAX_RUNNING_TOOL_MS: i64 = 15 * 60 * 1000;
/// `CascadeTrajectorySummary.#29`（`uint32 background_task_count`）：Antigravity 摘要记录的活跃后台任务数。
/// 实测后台命令运行期可为 `status=IDLE + not_fully_idle=0 + #29>=1`，因此以该字段本身作为后台任务判据。
const SUMMARY_FIELD_BACKGROUND_TASK_COUNT: u32 = 29;
/// Antigravity 会话摘要中唯一代表“会话自身正在执行”的状态值。
/// 空字符串/未知状态不得按“非 IDLE 即运行中”处理（Antigravity CLI 摘要库的 status 为空）。
const RUN_STATUS_RUNNING: &str = "CASCADE_RUN_STATUS_RUNNING";

/// 发现本机 Antigravity 根目录列表（桌面端 / CLI / IDE / backup）。
/// 支持通过 `ANTIGRAVITY_HOME` 或 `GEMINI_HOME` 覆盖，用于测试与自定义目录。
pub fn default_roots() -> Vec<PathBuf> {
    if let Ok(p) = std::env::var("ANTIGRAVITY_HOME") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return vec![PathBuf::from(trimmed)];
        }
    }
    let gemini_home = std::env::var("GEMINI_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".gemini")
        });
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for name in [
        "antigravity",
        "antigravity-cli",
        "antigravity-ide",
        "antigravity-backup",
    ] {
        let candidate = gemini_home.join(name);
        if candidate.exists() {
            let key = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
            if seen.insert(key) {
                out.push(candidate);
            }
        }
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
struct SummaryInfo {
    title: String,
    preview: String,
    directory: String,
    agent_name: String,
    parent_id: Option<String>,
    nesting_depth: i64,
    last_modified_ms: i64,
}

struct ConvFile {
    root_idx: usize,
    is_archive: bool,
    session_id: String,
    path: PathBuf,
    canonical: String,
    size: u64,
    mtime: i64,
    wal_size: u64,
    wal_mtime: i64,
}

struct StoredFile {
    session_id: Option<String>,
    size: u64,
    mtime: i64,
    wal_size: u64,
    wal_mtime: i64,
    has_error: bool,
}

struct ModelRow {
    id: String,
    session_id: String,
    turn: i64,
    step: i64,
    model_id: String,
    provider_id: String,
    agent: Option<String>,
    status: String,
    started_at: i64,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
    ttft_ms: Option<i64>,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    reasoning_tokens: Option<i64>,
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
    tool_call_id: Option<String>,
    tool_name: String,
    status: String,
    started_at: i64,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
}

struct SessionRow {
    id: String,
    raw_id: String,
    parent_id: Option<String>,
    directory: String,
    title: Option<String>,
    task_type: String,
    origin: Option<String>,
    agent: Option<String>,
    time_created: i64,
    time_updated: i64,
}

/// Antigravity 权威会话运行态（直读 `conversation_summaries.db` 非 IDLE 行，典型耗时 < 0.6ms，零索引写盘、零分区重载）。
#[derive(Debug, Clone)]
pub struct AgLiveSession {
    /// 原始会话 UUID（不含 `ag:` 前缀）
    pub session_id: String,
    /// 顶层根会话 UUID（多层嵌套沿 parent 链追溯到根；顶层会话等于自身）
    pub root_session_id: String,
    /// 是否子智能体（parent_id 非空或 nesting_depth > 0）
    pub is_subagent: bool,
    /// 子智能体名称（如 `analyst-7`）
    pub agent: Option<String>,
    /// 最近可观测到的文件/摘要活跃时间戳（epoch ms）
    pub last_activity_ms: i64,
    /// Antigravity 摘要中记录的运行中后台任务数（`CascadeTrajectorySummary.#29 background_task_count`）
    pub background_task_count: u32,
    /// 该活跃行来自哪个 Antigravity 根目录（用于按根复核 summaries 新鲜度）
    pub root_idx: usize,
}

/// Antigravity 权威运行态快照。
#[derive(Debug, Clone, Default)]
pub struct AgLiveSnapshot {
    /// 是否成功读取到至少一个 `conversation_summaries.db`（true 时才用于权威空闲收口）
    pub available: bool,
    /// 通过防僵死校验的活跃会话（含运行中的主/子智能体；不含 killed 或超期僵死项）
    pub active: Vec<AgLiveSession>,
    /// `conversation_summaries.db`（含 WAL）自身最近修改时间戳（epoch ms）
    pub summaries_mtime_ms: i64,
}

pub struct AntigravityIndexer {
    roots: Vec<PathBuf>,
    db_path: PathBuf,
    budget: Duration,
    min_interval: Duration,
    last_run: Option<Instant>,
    last_error: Option<String>,
    schema_ready: bool,
    last_stats: Option<IndexStats>,
    data_version: u64,
    live_stamp: String,
    live_cache: AgLiveSnapshot,
    live_last_checked: Option<Instant>,
}

impl AntigravityIndexer {
    pub fn new(roots: Vec<PathBuf>, db_path: PathBuf) -> Self {
        AntigravityIndexer {
            roots,
            db_path,
            budget: Duration::from_millis(DEFAULT_BUDGET_MS),
            min_interval: Duration::from_secs(2),
            last_run: None,
            last_error: None,
            schema_ready: false,
            last_stats: None,
            data_version: 1,
            live_stamp: String::new(),
            live_cache: AgLiveSnapshot::default(),
            live_last_checked: None,
        }
    }

    pub fn data_version(&self) -> u64 {
        self.data_version
    }

    /// 极轻量读取 Antigravity 权威实时运行态（< 0.6ms）：
    /// - 仅在 `conversation_summaries.db`（含 WAL）指纹变化时开只读 SQLite 查非 IDLE 行；
    /// - 指纹未变且无活跃会话时零 SQLite 打开、零 I/O；有活跃会话时仅做轻量 `stat()` 复核防僵死；
    /// - 绝不写 `dsh-index.sqlite`，绝不递增 `data_version`，不触发内存分析分区重载。
    pub fn poll_live_states(&mut self) -> AgLiveSnapshot {
        self.poll_live_states_at(now_ms())
    }

    pub(crate) fn poll_live_states_at(&mut self, now: i64) -> AgLiveSnapshot {
        if let Some(t) = self.live_last_checked {
            if t.elapsed() < Duration::from_millis(800) && self.live_cache.available {
                return self.live_cache.clone();
            }
        }
        let (stamp, root_summaries_mtimes) = self.compute_summaries_stamp_and_mtime();
        let summaries_mtime_ms = root_summaries_mtimes.iter().copied().max().unwrap_or(0);
        if stamp.is_empty() {
            self.live_stamp.clear();
            self.live_cache = AgLiveSnapshot::default();
            self.live_last_checked = Some(Instant::now());
            return self.live_cache.clone();
        }
        if stamp == self.live_stamp && self.live_cache.available {
            self.live_last_checked = Some(Instant::now());
            if self.live_cache.active.is_empty() {
                return self.live_cache.clone();
            }
            // 指纹未变但存在缓存活跃会话：仅对极少数活跃项做一次 `stat()` 复核新鲜度，防止强退僵死
            let mut still_fresh = Vec::with_capacity(self.live_cache.active.len());
            for item in &self.live_cache.active {
                let file_ts = self.session_file_activity_ms(&item.session_id);
                let eff_ts = item.last_activity_ms.max(file_ts);
                let root_mtime = root_summaries_mtimes
                    .get(item.root_idx)
                    .copied()
                    .unwrap_or(0);
                let fresh = if file_ts > 0 {
                    now.saturating_sub(eff_ts) <= MAX_LIVE_FILE_IDLE_MS
                } else {
                    root_mtime > 0
                        && now.saturating_sub(root_mtime) <= MAX_LIVE_NEW_SESSION_MS
                };
                if fresh {
                    let mut cloned = item.clone();
                    cloned.last_activity_ms = eff_ts;
                    still_fresh.push(cloned);
                }
            }
            self.live_cache.active = still_fresh;
            self.live_cache.summaries_mtime_ms = summaries_mtime_ms;
            return self.live_cache.clone();
        }

        match self.read_live_states_from_summaries(now, &root_summaries_mtimes, summaries_mtime_ms) {
            Some(snap) => {
                self.live_stamp = stamp;
                self.live_cache = snap.clone();
                self.live_last_checked = Some(Instant::now());
                snap
            }
            None => {
                // 偶发锁冲突时保留上一次有效快照且不推进 live_stamp，避免用无视 WAL 的陈旧主库污染缓存
                self.live_last_checked = Some(Instant::now());
                self.live_cache.clone()
            }
        }
    }

    fn compute_summaries_stamp_and_mtime(&self) -> (String, Vec<i64>) {
        let mut stamps = Vec::new();
        let mut root_mtimes = vec![0i64; self.roots.len()];
        for (idx, root) in self.roots.iter().enumerate() {
            let db_path = root.join("conversation_summaries.db");
            let Ok(meta) = fs::metadata(&db_path) else {
                continue;
            };
            let mt = mtime_ms(&meta);
            let (ws, wm) = wal_stamp(&db_path);
            let shm_sig = shm_header_stamp(&db_path);
            root_mtimes[idx] = mt.max(wm);
            stamps.push(format!(
                "{}:{}:{}:{}:{}:{}",
                db_path.display(),
                meta.len(),
                mt,
                ws,
                wm,
                shm_sig
            ));
        }
        (stamps.join("|"), root_mtimes)
    }

    fn session_file_activity_ms(&self, session_id: &str) -> i64 {
        let mut best = 0i64;
        for root in &self.roots {
            let db_path = root.join("conversations").join(format!("{session_id}.db"));
            if let Ok(meta) = fs::metadata(&db_path) {
                let (_, wm) = wal_stamp(&db_path);
                best = best
                    .max(mtime_ms(&meta))
                    .max(created_ms_of(&meta))
                    .max(wm);
            }
        }
        best
    }

    fn read_live_states_from_summaries(
        &self,
        now: i64,
        root_summaries_mtimes: &[i64],
        summaries_mtime_ms: i64,
    ) -> Option<AgLiveSnapshot> {
        struct RawLiveRow {
            root_idx: usize,
            session_id: String,
            parent_id: Option<String>,
            agent: Option<String>,
            nesting_depth: i64,
            self_running: bool,
            killed: bool,
            summary_lmt_ms: i64,
            background_task_count: u32,
        }

        let mut any_exists = false;
        let mut available = false;
        let mut by_id: HashMap<String, RawLiveRow> = HashMap::new();
        let mut parent_lookup: HashMap<String, Option<String>> = HashMap::new();

        for (root_idx, root) in self.roots.iter().enumerate() {
            let db_path = root.join("conversation_summaries.db");
            if !db_path.exists() {
                continue;
            }
            any_exists = true;
            // 实时运行态严禁降级 `immutable=1`（immutable 会彻底忽略 -wal 导致读到过时快照并误杀 in_flight）
            let Ok(src) = open_source_ro_strict(&db_path) else {
                continue;
            };
            available = true;
            // 只取：精确 RUNNING 状态，或 raw_summary 含 protobuf 字段 #29（tag 0xE8 0x01）的候选行；
            // 空字符串/未知状态绝不按运行中处理。instr 仅作粗筛，最终仍由 PbMsg 解析确认 #29 的值。
            let Ok(mut stmt) = src
                .prepare(
                    "SELECT conversation_id, parent_conversation_id, agent_name, nesting_depth,
                            status, killed, last_modified_time, raw_summary
                     FROM conversation_summaries
                     WHERE status = 'CASCADE_RUN_STATUS_RUNNING'
                        OR instr(raw_summary, X'E801') > 0",
                )
                .or_else(|_| {
                    src.prepare(
                        "SELECT conversation_id, parent_conversation_id, agent_name, nesting_depth,
                                status, killed, last_modified_time, NULL
                         FROM conversation_summaries
                         WHERE status = 'CASCADE_RUN_STATUS_RUNNING'",
                    )
                })
            else {
                continue;
            };
            let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                    r.get::<_, Option<Vec<u8>>>(7).ok().flatten(),
                ))
            }) else {
                continue;
            };
            for row in rows.flatten() {
                let (id, parent, agent_name, depth, status, killed, lmt, raw_summary) = row;
                if id.is_empty() {
                    continue;
                }
                let parent_id = {
                    let p = parent.trim();
                    if p.is_empty() || p == id {
                        None
                    } else {
                        Some(p.to_string())
                    }
                };
                let agent = {
                    let a = agent_name.trim();
                    if a.is_empty() {
                        None
                    } else {
                        Some(a.to_string())
                    }
                };
                // Go 零值时间 `0001-01-01` 解析后为大负数，只接受 2001 年后的有效时间戳
                let summary_lmt_ms = parse_datetime_ms(&lmt)
                    .filter(|&ts| ts > 1_000_000_000_000)
                    .unwrap_or(0);
                let self_running = status == RUN_STATUS_RUNNING;
                let background_task_count = raw_summary
                    .as_deref()
                    .and_then(|bytes| {
                        PbMsg::parse(bytes).first_u64(SUMMARY_FIELD_BACKGROUND_TASK_COUNT)
                    })
                    .unwrap_or(0)
                    .min(u32::MAX as u64) as u32;
                let cand = RawLiveRow {
                    root_idx,
                    session_id: id.clone(),
                    parent_id: parent_id.clone(),
                    agent,
                    nesting_depth: depth,
                    self_running,
                    killed: killed != 0,
                    summary_lmt_ms,
                    background_task_count,
                };
                parent_lookup.insert(id.clone(), parent_id);
                let replace = match by_id.get(&id) {
                    None => true,
                    Some(cur) => {
                        let cand_active = cand.self_running || cand.background_task_count > 0;
                        let cur_active = cur.self_running || cur.background_task_count > 0;
                        (cand_active && !cur_active)
                            || (cand_active == cur_active && cand.self_running && !cur.self_running)
                            || (cand_active == cur_active
                                && cand.self_running == cur.self_running
                                && cand.background_task_count > cur.background_task_count)
                            || (cand_active == cur_active
                                && cand.self_running == cur.self_running
                                && cand.background_task_count == cur.background_task_count
                                && cand.summary_lmt_ms >= cur.summary_lmt_ms)
                    }
                };
                if replace {
                    by_id.insert(id, cand);
                }
            }
        }

        if !available {
            return if any_exists {
                None
            } else {
                Some(AgLiveSnapshot::default())
            };
        }

        // 若存在多层嵌套子智能体且中间父节点不在非 IDLE 集合中，做一次极小集合点查补齐 parent 链
        let missing_parents: Vec<String> = by_id
            .values()
            .filter_map(|r| r.parent_id.as_ref())
            .filter(|pid| !parent_lookup.contains_key(*pid))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !missing_parents.is_empty() {
            for root in &self.roots {
                let db_path = root.join("conversation_summaries.db");
                let Ok(src) = open_source_ro_strict(&db_path) else {
                    continue;
                };
                let Ok(mut st) = src.prepare(
                    "SELECT parent_conversation_id FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
                ) else {
                    continue;
                };
                let mut queue: Vec<String> = missing_parents.clone();
                let mut hops = 0;
                while !queue.is_empty() && hops < 6 {
                    hops += 1;
                    let mut next = Vec::new();
                    for pid in queue {
                        if parent_lookup.contains_key(&pid) {
                            continue;
                        }
                        if let Ok(Some(gp)) = st
                            .query_row([&pid], |r| r.get::<_, Option<String>>(0))
                            .optional()
                        {
                            let gp_clean = gp
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty() && *s != pid)
                                .map(str::to_string);
                            if let Some(ref g) = gp_clean {
                                if !parent_lookup.contains_key(g) {
                                    next.push(g.clone());
                                }
                            }
                            parent_lookup.insert(pid, gp_clean);
                        }
                    }
                    queue = next;
                }
            }
        }

        let resolve_root = |sid: &str| -> String {
            let mut cur = sid.to_string();
            for _ in 0..8 {
                match parent_lookup.get(&cur).and_then(|p| p.as_ref()) {
                    Some(p) if p != &cur => cur = p.clone(),
                    _ => break,
                }
            }
            cur
        };

        // 保留通过防僵死校验的活跃会话：
        // - `self_running`（仅精确 `CASCADE_RUN_STATUS_RUNNING`）：会话自身正在执行/吐字/思考；
        // - `background_task_count > 0`：后台命令运行中（实测可为 `IDLE + not_fully_idle=0 + #29>=1`，
        //   无子会话行向上点亮，必须直接保留，不再以 `not_fully_idle` 作为前置条件）；
        // - 仅等待子智能体、无后台任务的 `IDLE + not_fully_idle=1 + #29=0` 行不会被 SQL 选出，
        //   由旗下活跃子会话自然向上点亮（同时防父对话历史脏标记误报）。
        let mut active: Vec<AgLiveSession> = Vec::new();
        for row in by_id.values() {
            let has_bg_task = row.background_task_count > 0;
            if row.killed || (!row.self_running && !has_bg_task) {
                continue;
            }
            let root_mtime = root_summaries_mtimes
                .get(row.root_idx)
                .copied()
                .unwrap_or(0);
            let file_ts = self.session_file_activity_ms(&row.session_id);
            let last_activity_ms = if file_ts > 0 {
                file_ts.max(row.summary_lmt_ms)
            } else {
                row.summary_lmt_ms.max(root_mtime)
            };
            let fresh = if file_ts > 0 {
                now.saturating_sub(last_activity_ms) <= MAX_LIVE_FILE_IDLE_MS
            } else {
                root_mtime > 0
                    && now.saturating_sub(root_mtime) <= MAX_LIVE_NEW_SESSION_MS
            };
            if !fresh {
                continue;
            }
            let is_subagent = row.parent_id.is_some() || row.nesting_depth > 0;
            let root_session_id = resolve_root(&row.session_id);
            active.push(AgLiveSession {
                session_id: row.session_id.clone(),
                root_session_id,
                is_subagent,
                agent: row.agent.clone(),
                last_activity_ms,
                background_task_count: row.background_task_count,
                root_idx: row.root_idx,
            });
        }

        Some(AgLiveSnapshot {
            available: true,
            active,
            summaries_mtime_ms,
        })
    }

    /// 供主进程测试或按需查看：是否存在任一可用根目录。
    fn has_any_root(&self) -> bool {
        self.roots.iter().any(|r| {
            r.join("conversations").exists()
                || r.join("conversations_archive").exists()
                || r.join("conversation_summaries.db").exists()
        })
    }

    /// 只在调用时工作：按 (db size/mtime, wal size/mtime) 增量扫描。没有后台线程。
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
        self.init_schema(&mut conn)?;
        self.last_run = Some(Instant::now());

        if !self.has_any_root() {
            let mut stats = self.stats_with(&conn)?;
            stats.available = stats.requests > 0;
            self.last_stats = Some(stats.clone());
            return Ok(stats);
        }

        // 工具判错口径升级（run_command 非零退出补判）：只清 antigravity_files 指纹触发重扫，
        // 不 bump SCHEMA_VERSION、不清 model/tool 历史总账；上游已删库的历史工具行原样保留。
        let tsv: Option<String> = conn
            .query_row(
                "SELECT value FROM antigravity_meta WHERE key='tool_status_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if tsv.as_deref() != Some("1") {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM antigravity_files", [])?;
            tx.execute(
                "INSERT INTO antigravity_meta(key,value) VALUES('tool_status_version','1')
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [],
            )?;
            tx.commit()?;
        }

        // 先只查文件元数据指纹；只有摘要库真的变了或有脏会话文件时才打开 17MB 摘要库
        let summaries_stamp = self.compute_summaries_stamp();
        let prev_stamp: Option<String> = conn
            .query_row(
                "SELECT value FROM antigravity_meta WHERE key='summaries_stamp'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let summaries_changed = prev_stamp.as_deref() != Some(summaries_stamp.as_str());

        let files = self.scan();
        let mut stored = self.load_files(&conn)?;
        let effective_full = full || stored.is_empty();
        let present: HashSet<String> = files.iter().map(|f| f.canonical.clone()).collect();

        // 纯归档搬迁快路径：同一 session_id 的 (size, mtime, wal_size, wal_mtime) 未变且先前无解析错误，
        // 直接原地更新 antigravity_files.path，避免重复解析数百 MB 大库，也消除 250ms 预算竞态。
        let mut relocated_files = 0usize;
        if !effective_full {
            let mut stored_by_sid: HashMap<String, Vec<String>> = HashMap::new();
            for (path, sf) in &stored {
                if !sf.has_error {
                    if let Some(sid) = &sf.session_id {
                        stored_by_sid
                            .entry(sid.clone())
                            .or_default()
                            .push(path.clone());
                    }
                }
            }
            let mut relocations: Vec<(String, usize)> = Vec::new();
            for (idx, f) in files.iter().enumerate() {
                let exact_match = stored
                    .get(&f.canonical)
                    .map(|s| !s.has_error && stored_file_matches(s, f))
                    .unwrap_or(false);
                if exact_match {
                    continue;
                }
                let matched_old = stored_by_sid.get(&f.session_id).and_then(|paths| {
                    paths.iter().find(|old_path| {
                        **old_path != f.canonical
                            && !present.contains(old_path.as_str())
                            && stored
                                .get(old_path.as_str())
                                .map(|s| !s.has_error && stored_file_matches(s, f))
                                .unwrap_or(false)
                    })
                });
                if let Some(old_path) = matched_old.cloned() {
                    relocations.push((old_path, idx));
                }
            }
            if !relocations.is_empty() {
                let now = now_ms();
                let tx = conn.transaction()?;
                for (old_path, idx) in &relocations {
                    let f = &files[*idx];
                    tx.execute(
                        "DELETE FROM antigravity_files WHERE path=?1",
                        params![old_path],
                    )?;
                    tx.execute(
                        "INSERT INTO antigravity_files
                         (path,session_id,size,mtime,wal_size,wal_mtime,indexed_at,last_error)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,NULL)
                         ON CONFLICT(path) DO UPDATE SET
                           session_id=excluded.session_id, size=excluded.size, mtime=excluded.mtime,
                           wal_size=excluded.wal_size, wal_mtime=excluded.wal_mtime,
                           indexed_at=excluded.indexed_at, last_error=NULL",
                        params![
                            f.canonical,
                            f.session_id,
                            f.size as i64,
                            f.mtime,
                            f.wal_size as i64,
                            f.wal_mtime,
                            now,
                        ],
                    )?;
                }
                tx.commit()?;
                for (old_path, idx) in relocations {
                    let f = &files[idx];
                    stored.remove(&old_path);
                    stored.insert(
                        f.canonical.clone(),
                        StoredFile {
                            session_id: Some(f.session_id.clone()),
                            size: f.size,
                            mtime: f.mtime,
                            wal_size: f.wal_size,
                            wal_mtime: f.wal_mtime,
                            has_error: false,
                        },
                    );
                    relocated_files += 1;
                }
            }
        }

        let has_dirty = effective_full
            || files.iter().any(|f| {
                !stored
                    .get(&f.canonical)
                    .map(|s| !s.has_error && stored_file_matches(s, f))
                    .unwrap_or(false)
            });
        let (summaries, summaries_read_ok) = if summaries_changed || has_dirty {
            self.load_all_summaries()
        } else {
            (HashMap::new(), true)
        };
        let archive_catalog = if has_dirty {
            self.load_archive_catalog_fallbacks()
        } else {
            HashMap::new()
        };
        let started = Instant::now();
        let mut parsed_files = 0i64;
        let mut errors: Vec<String> = Vec::new();
        let mut learned_models: HashMap<u64, String> = HashMap::new();

        for f in &files {
            let unchanged = stored
                .get(&f.canonical)
                .map(|s| !s.has_error && stored_file_matches(s, f))
                .unwrap_or(false);
            if unchanged && !effective_full {
                continue;
            }
            if !effective_full && parsed_files > 0 && started.elapsed() > self.budget {
                break;
            }
            let summary = summaries
                .get(&f.session_id)
                .or_else(|| archive_catalog.get(&f.session_id));
            match index_conversation_db(&mut conn, f, summary, &mut learned_models) {
                Ok(()) => parsed_files += 1,
                Err(e) => {
                    let msg = format!("{}: {e}", f.path.display());
                    errors.push(msg.clone());
                    let _ = conn.execute(
                        "INSERT INTO antigravity_files
                         (path,session_id,size,mtime,wal_size,wal_mtime,indexed_at,last_error)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                         ON CONFLICT(path) DO UPDATE SET last_error=excluded.last_error",
                        params![
                            f.canonical,
                            f.session_id,
                            f.size as i64,
                            f.mtime,
                            f.wal_size as i64,
                            f.wal_mtime,
                            now_ms(),
                            msg,
                        ],
                    );
                }
            }
        }

        // 仅清理 antigravity_files 中已不存在的旧路径跟踪记录，绝不删除 antigravity_session/model_usage/tool_usage：
        // 1) 若文件刚搬进 conversations_archive 且本轮在 250ms 预算处截断，历史用量不会闪断或丢失；
        // 2) 若上游清理/删除了历史会话库，已入账的真实 Token 消耗永久保留在本地总账本中。
        let gone: Vec<String> = stored
            .drain()
            .filter(|(k, _)| !present.contains(k.as_str()))
            .map(|(k, _)| k)
            .collect();
        let had_gone = !gone.is_empty();
        if had_gone {
            let tx = conn.transaction()?;
            let mut del_stmt = tx.prepare("DELETE FROM antigravity_files WHERE path=?1")?;
            for path in &gone {
                del_stmt.execute(params![path])?;
            }
            drop(del_stmt);
            tx.commit()?;
        }

        // conversation_summaries.db 变化时，仅为字段确实有变化的旧会话刷新标题/目录/父会话关联；
        // 仅因 status / step_count / last_modified_time 变动导致 0 行实际变更时，不递增 data_version、不触发内存分区全量重载
        let summaries_updated = if summaries_changed && !summaries.is_empty() {
            refresh_sessions_from_summaries(&mut conn, &summaries)?
        } else {
            0
        };

        let mutated_data = parsed_files > 0 || summaries_updated > 0 || effective_full;
        let files_changed = relocated_files > 0 || had_gone;
        // 摘要库瞬时打开/读取失败时绝不推进 summaries_stamp，下一轮刷新会重试，
        // 避免改名恰好撞上锁竞争时被永久跳过。
        if summaries_read_ok && (summaries_changed || mutated_data) {
            conn.execute(
                "INSERT INTO antigravity_meta(key,value) VALUES('summaries_stamp',?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![summaries_stamp],
            )?;
        }
        if mutated_data {
            conn.execute(
                "INSERT INTO antigravity_meta(key,value) VALUES('last_indexed_at',?1)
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
        if !mutated_data && !files_changed && errors.is_empty() {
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

    pub fn stats(&self) -> Result<IndexStats, AppError> {
        if let Some(cached) = &self.last_stats {
            return Ok(cached.clone());
        }
        let conn = self.open()?;
        ensure_meta(&conn)?;
        ensure_tables(&conn)?;
        let mut stats = self.stats_with(&conn)?;
        if !self.has_any_root() {
            stats.available = stats.requests > 0;
        }
        Ok(stats)
    }

    fn stats_with(&self, conn: &Connection) -> Result<IndexStats, AppError> {
        let sessions: i64 =
            conn.query_row("SELECT COUNT(*) FROM antigravity_session", [], |r| r.get(0))?;
        let requests: i64 = conn.query_row(
            "SELECT COUNT(*) FROM antigravity_model_usage",
            [],
            |r| r.get(0),
        )?;
        let tools: i64 = conn.query_row(
            "SELECT COUNT(*) FROM antigravity_tool_usage",
            [],
            |r| r.get(0),
        )?;
        let files: i64 =
            conn.query_row("SELECT COUNT(*) FROM antigravity_files", [], |r| r.get(0))?;
        let indexed_at: i64 = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM antigravity_meta WHERE key='last_indexed_at'",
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
            fs::create_dir_all(dir).map_err(|e| {
                AppError::Unavailable(format!("无法创建索引目录 {}: {e}", dir.display()))
            })?;
        }
        let conn = Connection::open(&self.db_path).map_err(|e| {
            AppError::Unavailable(format!("无法打开索引库 {}: {e}", self.db_path.display()))
        })?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=3000;",
        )
        .map_err(|e| AppError::Unavailable(format!("初始化索引库失败: {e}")))?;
        Ok(conn)
    }

    fn init_schema(&mut self, conn: &mut Connection) -> Result<(), AppError> {
        if self.schema_ready {
            return Ok(());
        }
        ensure_meta(conn)?;
        let version: Option<String> = conn
            .query_row(
                "SELECT value FROM antigravity_meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if version.as_deref() != Some(SCHEMA_VERSION) {
            conn.execute_batch(
                "DROP TABLE IF EXISTS antigravity_files;
                 DROP TABLE IF EXISTS antigravity_session;
                 DROP TABLE IF EXISTS antigravity_model_usage;
                 DROP TABLE IF EXISTS antigravity_tool_usage;",
            )?;
            ensure_tables(conn)?;
            conn.execute(
                "INSERT INTO antigravity_meta(key,value) VALUES('schema_version',?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![SCHEMA_VERSION],
            )?;
        } else {
            ensure_tables(conn)?;
        }
        self.schema_ready = true;
        Ok(())
    }

    fn compute_summaries_stamp(&self) -> String {
        self.compute_summaries_stamp_and_mtime().0
    }

    fn load_all_summaries(&self) -> (HashMap<String, SummaryInfo>, bool) {
        let mut map: HashMap<String, SummaryInfo> = HashMap::new();
        let mut read_ok = true;
        for root in &self.roots {
            let db_path = root.join("conversation_summaries.db");
            if !db_path.exists() {
                continue;
            }
            let Ok(src) = open_source_ro(&db_path) else {
                read_ok = false;
                continue;
            };
            let Ok(mut stmt) = src.prepare(
                "SELECT conversation_id, title, preview, workspace_uris, project_id,
                        agent_name, parent_conversation_id, nesting_depth, last_modified_time
                 FROM conversation_summaries",
            ) else {
                read_ok = false;
                continue;
            };
            let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, String>(8)?,
                ))
            }) else {
                read_ok = false;
                continue;
            };
            for row in rows {
                let Ok((id, title, preview, ws_uris, project_id, agent_name, parent, depth, lmt)) = row else {
                    read_ok = false;
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                let lmt_ms = parse_datetime_ms(&lmt).unwrap_or(0);
                let replace = map
                    .get(&id)
                    .map(|cur| lmt_ms >= cur.last_modified_ms)
                    .unwrap_or(true);
                if !replace {
                    continue;
                }
                let directory = resolve_directory_from_json_and_project(&ws_uris, &project_id);
                let parent_id = {
                    let p = parent.trim();
                    if p.is_empty() || p == id {
                        None
                    } else {
                        Some(p.to_string())
                    }
                };
                map.insert(
                    id,
                    SummaryInfo {
                        title: title.trim().to_string(),
                        preview: preview.trim().to_string(),
                        directory,
                        agent_name: agent_name.trim().to_string(),
                        parent_id,
                        nesting_depth: depth,
                        last_modified_ms: lmt_ms,
                    },
                );
            }
        }
        (map, read_ok)
    }

    /// 从 `conversations_archive/.last-catalog-index.json` 读取归档会话的兜底元数据（仅作低优先级补充）。
    fn load_archive_catalog_fallbacks(&self) -> HashMap<String, SummaryInfo> {
        let mut map = HashMap::new();
        for root in &self.roots {
            let cat_path = root
                .join("conversations_archive")
                .join(".last-catalog-index.json");
            let Ok(text) = fs::read_to_string(&cat_path) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let Some(entries) = val.get("entries").and_then(|v| v.as_object()) else {
                continue;
            };
            for (id, item) in entries {
                if id.is_empty() {
                    continue;
                }
                let raw_title = item
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let title = if raw_title.is_empty() || raw_title == "Untitled Conversation" {
                    String::new()
                } else {
                    raw_title.to_string()
                };
                let parent_id = item
                    .get("parentId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|p| !p.is_empty() && *p != id.as_str())
                    .map(str::to_string);
                let is_sub = item
                    .get("subagent")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if title.is_empty() && parent_id.is_none() && !is_sub {
                    continue;
                }
                let lmt_ms = item
                    .get("lastModifiedMs")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let replace = map
                    .get(id)
                    .map(|cur: &SummaryInfo| lmt_ms >= cur.last_modified_ms)
                    .unwrap_or(true);
                if !replace {
                    continue;
                }
                map.insert(
                    id.clone(),
                    SummaryInfo {
                        title,
                        preview: String::new(),
                        directory: String::new(),
                        agent_name: String::new(),
                        parent_id,
                        nesting_depth: i64::from(is_sub),
                        last_modified_ms: lmt_ms,
                    },
                );
            }
        }
        map
    }

    fn scan(&self) -> Vec<ConvFile> {
        let mut out: Vec<ConvFile> = Vec::new();
        let mut seen_paths = HashSet::new();
        let mut by_session: HashMap<String, usize> = HashMap::new();

        for (root_idx, root) in self.roots.iter().enumerate() {
            for (scan_dir, recursive, is_archive) in [
                (root.join("conversations"), false, false),
                (root.join("conversations_archive"), true, true),
            ] {
                let mut files: Vec<PathBuf> = Vec::new();
                collect_db_files(&scan_dir, recursive, &mut files);
                files.sort();

                for path in files {
                    let Ok(meta) = fs::metadata(&path) else {
                        continue;
                    };
                    if !meta.is_file() || meta.len() == 0 {
                        continue;
                    }
                    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let session_id = stem.to_string();
                    let canonical = fs::canonicalize(&path)
                        .unwrap_or_else(|_| path.clone())
                        .to_string_lossy()
                        .to_string();
                    if !seen_paths.insert(canonical.clone()) {
                        continue;
                    }
                    let (wal_size, wal_mtime) = wal_stamp(&path);
                    let item = ConvFile {
                        root_idx,
                        is_archive,
                        session_id: session_id.clone(),
                        path,
                        canonical,
                        size: meta.len(),
                        mtime: mtime_ms(&meta),
                        wal_size,
                        wal_mtime,
                    };
                    // 多处（活跃库 / 归档库 / 多批次 / 多表面）出现同一 session_id 时：
                    // 更新时间更晚优先；时间相同时活跃 conversations/ 优先于归档，再按 root_idx 靠前优先
                    if let Some(&prev_idx) = by_session.get(&session_id) {
                        let prev = &out[prev_idx];
                        let cur_t = item.mtime.max(item.wal_mtime);
                        let prev_t = prev.mtime.max(prev.wal_mtime);
                        let prefer_cur = cur_t > prev_t
                            || (cur_t == prev_t && !item.is_archive && prev.is_archive)
                            || (cur_t == prev_t
                                && item.is_archive == prev.is_archive
                                && item.root_idx < prev.root_idx);
                        if prefer_cur {
                            out[prev_idx] = item;
                        }
                    } else {
                        by_session.insert(session_id, out.len());
                        out.push(item);
                    }
                }
            }
        }
        // 按最新写入时间（db/wal 较大值）降序排列，确保 250ms 预算下高并发 swarm 活跃会话优先入库
        out.sort_by(|a, b| {
            let at = a.mtime.max(a.wal_mtime);
            let bt = b.mtime.max(b.wal_mtime);
            bt.cmp(&at).then_with(|| a.canonical.cmp(&b.canonical))
        });
        out
    }

    fn load_files(&self, conn: &Connection) -> Result<HashMap<String, StoredFile>, AppError> {
        let mut stmt = conn.prepare(
            "SELECT path,session_id,size,mtime,wal_size,wal_mtime,last_error IS NOT NULL FROM antigravity_files",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                StoredFile {
                    session_id: r.get(1)?,
                    size: r.get::<_, i64>(2)? as u64,
                    mtime: r.get(3)?,
                    wal_size: r.get::<_, i64>(4)? as u64,
                    wal_mtime: r.get(5)?,
                    has_error: r.get::<_, i64>(6)? != 0,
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
}

fn stored_file_matches(s: &StoredFile, f: &ConvFile) -> bool {
    s.size == f.size
        && s.mtime == f.mtime
        && s.wal_size == f.wal_size
        && s.wal_mtime == f.wal_mtime
}

fn collect_db_files(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if recursive {
                collect_db_files(&path, true, out);
            }
            continue;
        }
        if ft.is_file() && path.extension().map(|e| e == "db").unwrap_or(false) {
            out.push(path);
        }
    }
}

fn ensure_meta(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS antigravity_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
         );",
    )?;
    Ok(())
}

/// 查询层在建立 TEMP VIEW 前调用；即使 Antigravity 目录不存在，也要保证表结构可查询。
pub fn ensure_tables(conn: &Connection) -> Result<(), AppError> {
    ensure_meta(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS antigravity_files (
            path TEXT PRIMARY KEY,
            session_id TEXT,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            wal_size INTEGER NOT NULL DEFAULT 0,
            wal_mtime INTEGER NOT NULL DEFAULT 0,
            indexed_at INTEGER NOT NULL,
            last_error TEXT
         );
         CREATE TABLE IF NOT EXISTS antigravity_session (
            id TEXT PRIMARY KEY,
            raw_id TEXT,
            parent_id TEXT,
            directory TEXT NOT NULL,
            title TEXT,
            task_type TEXT,
            origin TEXT,
            agent TEXT,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS antigravity_model_usage (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            turn INTEGER NOT NULL DEFAULT 0,
            step INTEGER NOT NULL DEFAULT 0,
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
         CREATE INDEX IF NOT EXISTS idx_ag_mu_started ON antigravity_model_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_ag_mu_session ON antigravity_model_usage(session_id);
         CREATE INDEX IF NOT EXISTS idx_ag_mu_model ON antigravity_model_usage(model_id);
         CREATE TABLE IF NOT EXISTS antigravity_tool_usage (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            tool_call_id TEXT,
            tool_name TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            completed_at INTEGER,
            duration_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_ag_tool_session ON antigravity_tool_usage(session_id);
         CREATE INDEX IF NOT EXISTS idx_ag_tool_started ON antigravity_tool_usage(started_at);",
    )?;
    Ok(())
}

/// 严格只读打开（可感知 WAL，绝不降级 `immutable=1`），专供实时运行态快照使用。
fn open_source_ro_strict(path: &Path) -> Result<Connection, AppError> {
    let uri_path = path
        .to_string_lossy()
        .replace('\\', "/")
        .replace('?', "%3f")
        .replace('#', "%23");
    let ro_uri = format!("file:{uri_path}?mode=ro");
    let conn = Connection::open_with_flags(
        &ro_uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|e| AppError::Unavailable(format!("无法只读打开 {}: {e}", path.display())))?;
    let _ = conn.execute_batch("PRAGMA busy_timeout=1500; PRAGMA query_only=ON;");
    conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
        .map_err(|e| AppError::Unavailable(format!("校验只读库失败 {}: {e}", path.display())))?;
    Ok(conn)
}

fn open_source_ro(path: &Path) -> Result<Connection, AppError> {
    let uri_path = path
        .to_string_lossy()
        .replace('\\', "/")
        .replace('?', "%3f")
        .replace('#', "%23");
    let ro_uri = format!("file:{uri_path}?mode=ro");
    if let Ok(conn) = Connection::open_with_flags(
        &ro_uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    ) {
        let _ = conn.execute_batch("PRAGMA busy_timeout=3000; PRAGMA query_only=ON;");
        if conn
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
            .is_ok()
        {
            return Ok(conn);
        }
    }
    let imm_uri = format!("file:{uri_path}?mode=ro&immutable=1");
    let conn = Connection::open_with_flags(
        &imm_uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|e| AppError::Unavailable(format!("无法只读打开 {}: {e}", path.display())))?;
    let _ = conn.execute_batch("PRAGMA query_only=ON;");
    Ok(conn)
}

fn refresh_sessions_from_summaries(
    conn: &mut Connection,
    summaries: &HashMap<String, SummaryInfo>,
) -> Result<usize, AppError> {
    let mut updated_rows = 0usize;
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(
            "UPDATE antigravity_session
             SET parent_id = COALESCE(?2, parent_id),
                 directory = CASE WHEN ?3 <> '' THEN ?3 ELSE directory END,
                 title = COALESCE(?4, title),
                 task_type = CASE WHEN COALESCE(?2, parent_id) IS NOT NULL THEN 'subagent_child' ELSE task_type END
             WHERE id = ?1
               AND (
                    (?2 IS NOT NULL AND parent_id IS NOT ?2)
                 OR (?3 <> '' AND directory <> ?3)
                 OR (?4 IS NOT NULL AND title IS NOT ?4)
                 OR (COALESCE(?2, parent_id) IS NOT NULL AND task_type IS NOT 'subagent_child')
               )",
        )?;
        for (id, sum) in summaries {
            let title = if !sum.title.is_empty() {
                Some(sum.title.as_str())
            } else if !sum.preview.is_empty() {
                Some(sum.preview.as_str())
            } else {
                None
            };
            updated_rows += stmt.execute(params![
                id,
                sum.parent_id.as_deref(),
                sum.directory,
                title
            ])?;
        }
    }
    tx.commit()?;
    Ok(updated_rows)
}

#[derive(Clone, Default)]
struct GenInfo {
    execution_id: String,
    step_indices: Vec<i64>,
    last_step_index: Option<i64>,
    error: String,
    model_enum: u64,
    response_model: String,
    model_display_name: String,
    enum_name: String,
    ttft_ms: Option<i64>,
    streaming_ms: Option<i64>,
    retries: i64,
    primary_usage: Option<ParsedUsage>,
    retry_usages: Vec<ParsedUsage>,
}

#[derive(Clone, Default)]
struct ParsedUsage {
    model_enum: u64,
    input_tokens: i64,
    output_tokens: i64,
    cache_write_tokens: i64,
    cache_read_tokens: i64,
    api_provider: u64,
    message_id: String,
    thinking_tokens: i64,
    response_id: String,
    provider_message_id: String,
}

impl ParsedUsage {
    fn from_pb(bytes: &[u8]) -> Self {
        let msg = PbMsg::parse(bytes);
        let output_raw = msg.first_u64(3).unwrap_or(0) as i64;
        let thinking = msg.first_u64(9).unwrap_or(0) as i64;
        let response = msg.first_u64(10).unwrap_or(0) as i64;
        let output = output_raw.max(thinking + response);
        ParsedUsage {
            model_enum: msg.first_u64(1).unwrap_or(0),
            input_tokens: msg.first_u64(2).unwrap_or(0) as i64,
            output_tokens: output,
            cache_write_tokens: msg.first_u64(4).unwrap_or(0) as i64,
            cache_read_tokens: msg.first_u64(5).unwrap_or(0) as i64,
            api_provider: msg.first_u64(6).unwrap_or(0),
            message_id: msg.first_str(7),
            thinking_tokens: thinking,
            response_id: msg.first_str(11),
            provider_message_id: msg.first_str(12),
        }
    }

    fn total_tokens(&self) -> i64 {
        self.input_tokens + self.cache_read_tokens + self.cache_write_tokens + self.output_tokens
    }

    fn dedupe_key(&self) -> Option<String> {
        if !self.response_id.is_empty() {
            Some(format!("r:{}", self.response_id))
        } else if !self.provider_message_id.is_empty() {
            Some(format!("p:{}", self.provider_message_id))
        } else if !self.message_id.is_empty() {
            Some(format!("m:{}", self.message_id))
        } else {
            None
        }
    }
}

struct RawStep {
    idx: i64,
    step_type: u64,
    status: i64,
    metadata: Option<Vec<u8>>,
    error_details: Option<Vec<u8>>,
    step_payload: Option<Vec<u8>>,
}

fn index_conversation_db(
    conn: &mut Connection,
    file: &ConvFile,
    summary: Option<&SummaryInfo>,
    learned_models: &mut HashMap<u64, String>,
) -> Result<(), AppError> {
    let src = open_source_ro(&file.path)?;
    let tables = load_table_names(&src);
    if !tables.contains("steps") && !tables.contains("gen_metadata") {
        // 空会话或非轨迹库：只登记文件避免下次重复扫描（不删已有历史行）
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO antigravity_files
             (path,session_id,size,mtime,wal_size,wal_mtime,indexed_at,last_error)
             VALUES(?1,?2,?3,?4,?5,?6,?7,NULL)
             ON CONFLICT(path) DO UPDATE SET
               session_id=excluded.session_id, size=excluded.size, mtime=excluded.mtime,
               wal_size=excluded.wal_size, wal_mtime=excluded.wal_mtime,
               indexed_at=excluded.indexed_at, last_error=NULL",
            params![
                file.canonical,
                file.session_id,
                file.size as i64,
                file.mtime,
                file.wal_size as i64,
                file.wal_mtime,
                now_ms(),
            ],
        )?;
        tx.commit()?;
        return Ok(());
    }

    // 1. 解析 trajectory_metadata_blob（会话级项目/父会话/时间/子代理类型）
    let mut tmb_created_ms: Option<i64> = None;
    let mut tmb_parent_id: Option<String> = None;
    let mut tmb_directory = String::new();
    let mut tmb_title = String::new();
    let mut tmb_subagent_type = String::new();
    let mut tmb_nesting_depth: i64 = 0;

    if tables.contains("trajectory_metadata_blob") {
        if let Ok(Some(blob)) = src
            .query_row(
                "SELECT data FROM trajectory_metadata_blob LIMIT 1",
                [],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
        {
            let tmb = PbMsg::parse(&blob);
            tmb_created_ms = tmb.first_bytes(2).and_then(parse_pb_timestamp_ms);
            let p5 = tmb.first_str(5);
            if !p5.is_empty() && p5 != file.session_id {
                tmb_parent_id = Some(p5);
            }
            let mut uris: Vec<String> = Vec::new();
            for b in tmb.all_bytes(7) {
                if let Ok(s) = std::str::from_utf8(b) {
                    uris.push(s.to_string());
                }
            }
            for ws_b in tmb.all_bytes(1) {
                let ws = PbMsg::parse(ws_b);
                let u = ws.first_str(1);
                if !u.is_empty() {
                    uris.push(u);
                }
            }
            let pid = tmb.first_str(18);
            tmb_directory = resolve_directory(&uris, &pid);
            tmb_title = tmb.first_str(10);
            tmb_nesting_depth = tmb.first_u64(17).unwrap_or(0) as i64;
            if let Some(sub_b) = tmb.first_bytes(8) {
                let sub = PbMsg::parse(sub_b);
                tmb_subagent_type = sub.first_str(1);
            }
        }
    }

    // 2. 解析 gen_metadata（提供精确 model slug、TTFT、流式时长与底层报错）
    let mut gens: Vec<GenInfo> = Vec::new();
    let mut gen_by_step: HashMap<i64, usize> = HashMap::new();
    let mut gen_by_exec: HashMap<String, Vec<usize>> = HashMap::new();

    if tables.contains("gen_metadata") {
        let mut stmt = src.prepare("SELECT idx, data FROM gen_metadata ORDER BY idx ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        for row in rows.flatten() {
            let (_g_idx, data) = row;
            let gm = PbMsg::parse(&data);
            let mut info = GenInfo {
                execution_id: gm.first_str(4),
                step_indices: gm.all_packed_ints(2).into_iter().map(|v| v as i64).collect(),
                error: gm.first_str(5),
                ..Default::default()
            };
            if let Some(cm_b) = gm.first_bytes(1) {
                let cm = PbMsg::parse(cm_b);
                info.model_enum = cm.first_u64(3).unwrap_or(0);
                info.response_model = cm.first_str(19);
                if info.response_model.is_empty() {
                    info.response_model = cm.first_str(22);
                }
                info.model_display_name = cm.first_str(21);
                info.ttft_ms = cm.first_bytes(11).and_then(parse_pb_duration_ms);
                info.streaming_ms = cm.first_bytes(12).and_then(parse_pb_duration_ms);
                info.retries = cm.first_u64(14).unwrap_or(0) as i64;
                for kv_b in cm.all_bytes(20) {
                    let kv = PbMsg::parse(kv_b);
                    let k = kv.first_str(1);
                    let v = kv.first_str(2);
                    if k == "model_enum" {
                        info.enum_name = v;
                    } else if k == "last_step_index" {
                        info.last_step_index = v.parse::<i64>().ok();
                    }
                }
                if let Some(u_b) = cm.first_bytes(4) {
                    let u = ParsedUsage::from_pb(u_b);
                    if info.model_enum == 0 {
                        info.model_enum = u.model_enum;
                    }
                    info.primary_usage = Some(u);
                }
                for r_b in cm.all_bytes(17) {
                    let rm = PbMsg::parse(r_b);
                    if let Some(ru_b) = rm.first_bytes(2) {
                        info.retry_usages.push(ParsedUsage::from_pb(ru_b));
                    }
                }
            }
            if let Some(slug) = resolve_concrete_model_slug(
                &[
                    info.response_model.as_str(),
                    info.model_display_name.as_str(),
                    info.enum_name.as_str(),
                ],
                info.model_enum,
                learned_models,
            ) {
                if info.model_enum > 0 {
                    learned_models.insert(info.model_enum, slug);
                }
            }
            let pos = gens.len();
            for &si in &info.step_indices {
                gen_by_step.entry(si).or_insert(pos);
            }
            if !info.execution_id.is_empty() {
                gen_by_exec.entry(info.execution_id.clone()).or_default().push(pos);
            }
            gens.push(info);
        }
    }

    // 3. 读取 steps
    let mut raw_steps: Vec<RawStep> = Vec::new();
    if tables.contains("steps") {
        // 仅 USER_INPUT(14) 与 ERROR_MESSAGE(17) 需要读取 step_payload，跳过其余大体积载荷以加速全量重建与超大单库扫描
        let mut stmt = src.prepare(
            "SELECT idx, step_type, status, metadata, error_details,
                    CASE WHEN step_type IN (14, 17) THEN step_payload ELSE NULL END
             FROM steps ORDER BY idx ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(RawStep {
                idx: r.get(0)?,
                step_type: r.get::<_, i64>(1)? as u64,
                status: r.get(2)?,
                metadata: r.get(3)?,
                error_details: r.get(4)?,
                step_payload: r.get(5)?,
            })
        })?;
        for row in rows {
            raw_steps.push(row?);
        }
    }

    // 会话身份与父子/代理/时间汇总
    let parent_id = summary
        .and_then(|s| s.parent_id.clone())
        .or(tmb_parent_id);
    let is_subagent = parent_id.is_some()
        || tmb_nesting_depth > 0
        || summary.map(|s| s.nesting_depth > 0).unwrap_or(false);
    let task_type = if is_subagent {
        "subagent_child".to_string()
    } else {
        "interactive".to_string()
    };
    let directory = summary
        .map(|s| s.directory.clone())
        .filter(|d| !d.is_empty())
        .unwrap_or(tmb_directory);
    let mut title = summary
        .map(|s| {
            if !s.title.is_empty() {
                s.title.clone()
            } else {
                s.preview.clone()
            }
        })
        .filter(|t| !t.is_empty())
        .or_else(|| {
            if !tmb_title.is_empty() {
                Some(tmb_title)
            } else {
                None
            }
        });

    let session_agent = if is_subagent {
        summary
            .map(|s| s.agent_name.clone())
            .filter(|a| !a.is_empty())
            .or_else(|| {
                if !tmb_subagent_type.is_empty() {
                    Some(tmb_subagent_type)
                } else {
                    Some("subagent".to_string())
                }
            })
    } else {
        Some("main".to_string())
    };

    // run_command 非零退出补判：仅流式解析候选 run_command 的 step_payload 头部包装器，结果即弃不占大内存
    let run_cmd_nonzero = collect_run_command_nonzero_idxs(&src)?;

    let mut min_ts = tmb_created_ms.unwrap_or(0);
    let mut max_ts = min_ts;
    let mut seen_usage_keys: HashSet<String> = HashSet::new();
    let mut model_rows: Vec<ModelRow> = Vec::new();
    let mut tool_rows: Vec<ToolRow> = Vec::new();
    let mut turn_num: i64 = 0;

    for i in 0..raw_steps.len() {
        let s = &raw_steps[i];
        let meta = s.metadata.as_deref().map(PbMsg::parse);
        let created_ms = meta
            .as_ref()
            .and_then(|m| m.first_bytes(1))
            .and_then(parse_pb_timestamp_ms);
        let viewable_ms = meta
            .as_ref()
            .and_then(|m| m.first_bytes(6))
            .and_then(parse_pb_timestamp_ms);
        let finished_gen_ms = meta
            .as_ref()
            .and_then(|m| m.first_bytes(7))
            .and_then(parse_pb_timestamp_ms);
        let completed_ms = meta
            .as_ref()
            .and_then(|m| m.first_bytes(8))
            .and_then(parse_pb_timestamp_ms);
        let exec_started_ms = meta
            .as_ref()
            .and_then(|m| m.first_bytes(32))
            .and_then(parse_pb_timestamp_ms);

        for ts_opt in [created_ms, completed_ms, finished_gen_ms] {
            if let Some(ts) = ts_opt {
                if min_ts == 0 || ts < min_ts {
                    min_ts = ts;
                }
                if ts > max_ts {
                    max_ts = ts;
                }
            }
        }

        if s.step_type == STEP_USER_INPUT {
            turn_num += 1;
            if title.is_none() {
                if let Some(payload_b) = s.step_payload.as_deref() {
                    if let Some(extracted) = extract_user_prompt_title(payload_b) {
                        title = Some(extracted);
                    }
                }
            }
            continue;
        }

        // 工具调用（modern: step_type=132；legacy: 各类具体 tool step）
        let tool_call = meta
            .as_ref()
            .and_then(|m| m.first_bytes(4))
            .map(PbMsg::parse);
        let tool_name = tool_call
            .as_ref()
            .map(|tc| tc.first_str(2))
            .filter(|n| !n.is_empty())
            .or_else(|| legacy_step_tool_name(s.step_type).map(str::to_string));

        if let Some(tname) = tool_name {
            let start = exec_started_ms.or(created_ms).unwrap_or(file.mtime);
            let status_opt = map_step_status(s.status).or_else(|| {
                if !file.is_archive && (s.status == STATUS_RUNNING || s.status == STATUS_PENDING) {
                    let has_later_model = raw_steps[i + 1..].iter().any(|ns| {
                        ns.step_type == STEP_PLANNER_RESPONSE || ns.step_type == STEP_CHECKPOINT
                    });
                    let parse_now = now_ms();
                    if !has_later_model
                        && exec_started_ms.or(created_ms).is_some()
                        && parse_now >= start
                        && parse_now - start <= MAX_RUNNING_TOOL_MS
                    {
                        return Some("running");
                    }
                }
                None
            });
            if let Some(status_str) = status_opt {
                let mut final_status = status_str.to_string();
                if final_status == "completed"
                    && tname == "run_command"
                    && run_cmd_nonzero.contains(&s.idx)
                {
                    final_status = "error".to_string();
                }
                let is_running_tool = status_str == "running";
                let dur = if is_running_tool {
                    None
                } else {
                    match (completed_ms, exec_started_ms.or(created_ms)) {
                        (Some(end), Some(st)) if end >= st => Some(end - st),
                        _ => None,
                    }
                };
                let call_id = tool_call
                    .as_ref()
                    .map(|tc| tc.first_str(1))
                    .filter(|c| !c.is_empty());
                tool_rows.push(ToolRow {
                    id: format!("{}:tool:{}", file.session_id, s.idx),
                    session_id: file.session_id.clone(),
                    tool_call_id: call_id,
                    tool_name: tname,
                    status: final_status,
                    started_at: start,
                    completed_at: if is_running_tool { None } else { completed_ms },
                    duration_ms: dur,
                });
            }
            continue;
        }

        // 模型调用：step_type=15 (PLANNER_RESPONSE)、step_type=23 (CHECKPOINT) 或任何带 model_usage 的步骤
        let has_step_usage = meta
            .as_ref()
            .map(|m| m.first_bytes(9).is_some() || !m.all_bytes(28).is_empty())
            .unwrap_or(false);
        if s.step_type != STEP_PLANNER_RESPONSE && s.step_type != STEP_CHECKPOINT && !has_step_usage
        {
            continue;
        }

        let exec_id = meta.as_ref().map(|m| m.first_str(12)).unwrap_or_default();
        let gen_info = gen_by_step
            .get(&s.idx)
            .copied()
            .or_else(|| {
                if exec_id.is_empty() {
                    None
                } else {
                    gen_by_exec.get(&exec_id).and_then(|v| {
                        // 优先匹配 last_step_index == s.idx - 1，否则仅当单条时兜底（保证时序精确）
                        v.iter()
                            .copied()
                            .find(|&gi| gens[gi].last_step_index == Some(s.idx - 1))
                            .or_else(|| (v.len() == 1).then_some(v[0]))
                    })
                }
            })
            .map(|gi| &gens[gi]);
        // CHECKPOINT / retry 等无 step_indices 直连的步骤仅复用同 execution 的模型名，不借用别人时序
        let model_gen = gen_info.or_else(|| {
            if exec_id.is_empty() {
                None
            } else {
                gen_by_exec.get(&exec_id).and_then(|v| {
                    v.iter()
                        .rev()
                        .copied()
                        .map(|gi| &gens[gi])
                        .find(|g| {
                            !g.response_model.is_empty()
                                || !g.model_display_name.is_empty()
                                || !g.enum_name.is_empty()
                                || g.model_enum > 0
                        })
                })
            }
        });

        // 收集 step 上的 usage（#9 主用量 + #28 retry_infos）
        let mut step_usages: Vec<(ParsedUsage, bool, String)> = Vec::new();
        if let Some(m) = &meta {
            if let Some(u_b) = m.first_bytes(9) {
                step_usages.push((ParsedUsage::from_pb(u_b), false, String::new()));
            }
            for r_b in m.all_bytes(28) {
                let rm = PbMsg::parse(r_b);
                if let Some(ru_b) = rm.first_bytes(2) {
                    let r_err = rm.first_str(3);
                    step_usages.push((ParsedUsage::from_pb(ru_b), true, r_err));
                }
            }
        }
        // 若 step 自身没有 usage，看看关联的 gen_metadata 是否有
        if step_usages.is_empty() {
            if let Some(g) = gen_info {
                if let Some(u) = &g.primary_usage {
                    if u.total_tokens() > 0 {
                        step_usages.push((u.clone(), false, String::new()));
                    }
                }
            }
        }

        // 检查后续是否紧跟 ERROR_MESSAGE (step_type=17)
        let next_err_step = raw_steps
            .get(i + 1)
            .filter(|ns| ns.step_type == STEP_ERROR_MESSAGE);
        let next_err_msg = next_err_step.and_then(|ns| {
            ns.step_payload
                .as_deref()
                .and_then(extract_error_step_message)
                .or_else(|| ns.error_details.as_deref().and_then(extract_error_details_message))
        });
        let step_err_msg = s
            .error_details
            .as_deref()
            .and_then(extract_error_details_message);
        let gen_err_msg = gen_info
            .map(|g| g.error.trim().to_string())
            .filter(|e| !e.is_empty());

        let step_model_enum = meta
            .as_ref()
            .and_then(|m| m.first_u64(11))
            .unwrap_or_else(|| gen_info.map(|g| g.model_enum).unwrap_or(0));
        let step_model_info = meta
            .as_ref()
            .and_then(|m| m.first_bytes(24))
            .map(PbMsg::parse);
        let mi_slug = step_model_info
            .as_ref()
            .map(|mi| mi.first_str(12))
            .unwrap_or_default();
        let mi_name = step_model_info
            .as_ref()
            .map(|mi| mi.first_str(8))
            .unwrap_or_default();
        let mi_enum = step_model_info
            .as_ref()
            .and_then(|mi| mi.first_u64(1))
            .unwrap_or(0);

        let started_at = created_ms.or(tmb_created_ms).unwrap_or(file.mtime);
        let mut ttft_ms = gen_info.and_then(|g| g.ttft_ms).or_else(|| {
            match (viewable_ms, created_ms) {
                (Some(v), Some(c)) if v > c => Some(v - c),
                _ => None,
            }
        });
        let duration_ms = match (
            gen_info.and_then(|g| g.ttft_ms),
            gen_info.and_then(|g| g.streaming_ms),
        ) {
            (Some(t), Some(sd)) if t + sd > 0 => Some(t + sd),
            _ => match (finished_gen_ms.or(completed_ms), created_ms) {
                (Some(end), Some(c)) if end > c => Some(end - c),
                _ => None,
            },
        };
        if let (Some(t), Some(d)) = (ttft_ms, duration_ms) {
            if t > d {
                ttft_ms = Some(d);
            }
        }
        let completed_at = duration_ms.map(|d| started_at + d).or(finished_gen_ms).or(completed_ms);

        let is_canceled = s.status == STATUS_CANCELED || s.status == STATUS_INTERRUPTED;
        let is_error_step = s.status == STATUS_ERROR
            || next_err_msg.is_some()
            || step_err_msg.is_some()
            || (step_usages.is_empty() && gen_err_msg.is_some());
        let is_in_flight_step = (s.status == STATUS_GENERATING || s.status == STATUS_RUNNING)
            && !is_canceled
            && !is_error_step;

        if step_usages.is_empty() {
            // 正在生成的模型步骤（status=8/2，尚未写入 usage）：仅对活跃库中会话尾部 10 分钟内的新鲜步骤写 running
            if !file.is_archive && is_in_flight_step {
                let has_later_model_step = raw_steps[i + 1..].iter().any(|ns| {
                    ns.step_type == STEP_PLANNER_RESPONSE || ns.step_type == STEP_CHECKPOINT
                });
                let parse_now = now_ms();
                if !has_later_model_step
                    && created_ms.is_some()
                    && parse_now >= started_at
                    && parse_now - started_at <= 600_000
                {
                    let eff_enum = [
                        step_model_enum,
                        mi_enum,
                        model_gen.map(|g| g.model_enum).unwrap_or(0),
                    ]
                    .into_iter()
                    .find(|&e| e > 0)
                    .unwrap_or(0);
                    let model_id = resolve_model_id(
                        &[
                            model_gen.map(|g| g.response_model.as_str()).unwrap_or(""),
                            mi_slug.as_str(),
                            mi_name.as_str(),
                            model_gen.map(|g| g.model_display_name.as_str()).unwrap_or(""),
                            model_gen.map(|g| g.enum_name.as_str()).unwrap_or(""),
                        ],
                        eff_enum,
                        learned_models,
                    );
                    model_rows.push(ModelRow {
                        id: format!("{}:step:{}", file.session_id, s.idx),
                        session_id: file.session_id.clone(),
                        turn: turn_num,
                        step: s.idx,
                        model_id,
                        provider_id: "google-gemini".to_string(),
                        agent: session_agent.clone(),
                        status: "running".to_string(),
                        started_at,
                        completed_at: None,
                        duration_ms: None,
                        ttft_ms: None,
                        input_tokens: 0,
                        output_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        reasoning_tokens: None,
                        retry_count: 0,
                        cancelled_by_user: 0,
                        context_exceeded: 0,
                        error_type: None,
                        error_code: None,
                        error_message: None,
                    });
                }
                continue;
            }
            // 无 usage 的失败/取消调用也要入库，保证健康页的错误/取消率准确
            if is_canceled || is_error_step {
                let raw_err = next_err_msg.or(step_err_msg).or(gen_err_msg);
                let (err_type, err_code, err_msg, ctx_exceeded) = if is_canceled {
                    (Some("cancelled".to_string()), None, raw_err, 0)
                } else {
                    classify_error(raw_err.as_deref())
                };
                let user_cancelled = is_canceled || err_type.as_deref() == Some("cancelled");
                let eff_enum = [
                    step_model_enum,
                    mi_enum,
                    model_gen.map(|g| g.model_enum).unwrap_or(0),
                ]
                .into_iter()
                .find(|&e| e > 0)
                .unwrap_or(0);
                let model_id = resolve_model_id(
                    &[
                        model_gen.map(|g| g.response_model.as_str()).unwrap_or(""),
                        mi_slug.as_str(),
                        mi_name.as_str(),
                        model_gen.map(|g| g.model_display_name.as_str()).unwrap_or(""),
                        model_gen.map(|g| g.enum_name.as_str()).unwrap_or(""),
                    ],
                    eff_enum,
                    learned_models,
                );
                let retry_count = gen_info.map(|g| g.retries).unwrap_or(0);
                model_rows.push(ModelRow {
                    id: format!("{}:step:{}", file.session_id, s.idx),
                    session_id: file.session_id.clone(),
                    turn: turn_num,
                    step: s.idx,
                    model_id,
                    provider_id: "google-gemini".to_string(),
                    agent: session_agent.clone(),
                    status: if user_cancelled {
                        "cancelled".to_string()
                    } else {
                        "error".to_string()
                    },
                    started_at,
                    completed_at,
                    duration_ms,
                    ttft_ms: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    reasoning_tokens: None,
                    retry_count,
                    cancelled_by_user: i64::from(user_cancelled),
                    context_exceeded: ctx_exceeded,
                    error_type: err_type,
                    error_code: err_code,
                    error_message: err_msg,
                });
            }
            continue;
        }

        let retry_count = gen_info
            .map(|g| g.retries.max(g.retry_usages.len().saturating_sub(1) as i64))
            .unwrap_or(0);

        for (u_idx, (usage, is_retry_item, retry_err)) in step_usages.into_iter().enumerate() {
            if usage.total_tokens() <= 0 {
                continue;
            }
            if let Some(dk) = usage.dedupe_key() {
                if !seen_usage_keys.insert(dk) {
                    continue;
                }
            }
            let eff_enum = [
                usage.model_enum,
                step_model_enum,
                mi_enum,
                model_gen.map(|g| g.model_enum).unwrap_or(0),
            ]
            .into_iter()
            .find(|&e| e > 0)
            .unwrap_or(0);
            let model_id = resolve_model_id(
                &[
                    model_gen.map(|g| g.response_model.as_str()).unwrap_or(""),
                    mi_slug.as_str(),
                    mi_name.as_str(),
                    model_gen.map(|g| g.model_display_name.as_str()).unwrap_or(""),
                    model_gen.map(|g| g.enum_name.as_str()).unwrap_or(""),
                ],
                eff_enum,
                learned_models,
            );
            let provider_id = api_provider_id(usage.api_provider).to_string();

            let base_err = !retry_err.is_empty() || s.status == STATUS_ERROR;
            let raw_err = if !retry_err.is_empty() {
                Some(retry_err)
            } else {
                next_err_msg
                    .clone()
                    .or_else(|| step_err_msg.clone())
                    .or_else(|| gen_err_msg.clone())
            };
            let (row_status, err_type, err_code, err_msg, ctx_exceeded, user_cancelled) = if is_canceled {
                (
                    "cancelled".to_string(),
                    Some("cancelled".to_string()),
                    None,
                    raw_err,
                    0,
                    true,
                )
            } else if base_err {
                let (et, ec, em, ce) = classify_error(raw_err.as_deref());
                let uc = et.as_deref() == Some("cancelled");
                (
                    if uc { "cancelled" } else { "error" }.to_string(),
                    et,
                    ec,
                    em,
                    ce,
                    uc,
                )
            } else if s.status == STATUS_DONE
                || s.status == STATUS_CLEARED
                || s.step_type == STEP_CHECKPOINT
            {
                ("completed".to_string(), None, None, None, 0, false)
            } else {
                continue;
            };

            let row_id = if u_idx == 0 && !is_retry_item {
                format!("{}:step:{}", file.session_id, s.idx)
            } else {
                format!("{}:step:{}:r{}", file.session_id, s.idx, u_idx)
            };

            model_rows.push(ModelRow {
                id: row_id,
                session_id: file.session_id.clone(),
                turn: turn_num,
                step: s.idx,
                model_id,
                provider_id,
                agent: session_agent.clone(),
                status: row_status,
                started_at,
                completed_at,
                duration_ms,
                ttft_ms,
                // 查询层/计价口径要求 input_tokens 含缓存读
                input_tokens: usage.input_tokens + usage.cache_read_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                reasoning_tokens: Some(usage.thinking_tokens),
                retry_count: if u_idx == 0 { retry_count } else { 0 },
                cancelled_by_user: i64::from(user_cancelled),
                context_exceeded: ctx_exceeded,
                error_type: err_type,
                error_code: err_code,
                error_message: err_msg,
            });
        }
    }

    if min_ts == 0 {
        min_ts = file.mtime;
    }
    if max_ts == 0 {
        max_ts = file.mtime.max(min_ts);
    }
    let session = SessionRow {
        id: file.session_id.clone(),
        raw_id: file.session_id.clone(),
        parent_id,
        directory,
        title,
        task_type,
        origin: Some(root_surface_name(file.root_idx).to_string()),
        agent: session_agent,
        time_created: min_ts,
        time_updated: max_ts,
    };

    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM antigravity_model_usage WHERE session_id=?1",
        params![&file.session_id],
    )?;
    tx.execute(
        "DELETE FROM antigravity_tool_usage WHERE session_id=?1",
        params![&file.session_id],
    )?;

    // 使用 ON CONFLICT 保留既有非空标题/工作区/父会话元数据，避免归档移出 conversation_summaries.db 后重解析被空值覆盖
    tx.execute(
        "INSERT INTO antigravity_session
         (id,raw_id,parent_id,directory,title,task_type,origin,agent,time_created,time_updated)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT(id) DO UPDATE SET
           raw_id = COALESCE(excluded.raw_id, antigravity_session.raw_id),
           parent_id = COALESCE(excluded.parent_id, antigravity_session.parent_id),
           directory = CASE WHEN excluded.directory <> '' THEN excluded.directory ELSE antigravity_session.directory END,
           title = COALESCE(excluded.title, antigravity_session.title),
           task_type = CASE
             WHEN COALESCE(excluded.parent_id, antigravity_session.parent_id) IS NOT NULL THEN 'subagent_child'
             ELSE COALESCE(excluded.task_type, antigravity_session.task_type)
           END,
           origin = COALESCE(excluded.origin, antigravity_session.origin),
           agent = COALESCE(excluded.agent, antigravity_session.agent),
           time_created = CASE
             WHEN antigravity_session.time_created > 0 AND excluded.time_created > 0
               THEN MIN(antigravity_session.time_created, excluded.time_created)
             ELSE MAX(antigravity_session.time_created, excluded.time_created)
           END,
           time_updated = MAX(antigravity_session.time_updated, excluded.time_updated)",
        params![
            session.id,
            session.raw_id,
            session.parent_id,
            session.directory,
            session.title,
            session.task_type,
            session.origin,
            session.agent,
            session.time_created,
            session.time_updated,
        ],
    )?;

    {
        let mut mu_stmt = tx.prepare(
            "INSERT INTO antigravity_model_usage
             (id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,
              duration_ms,time_to_first_token_ms,input_tokens,output_tokens,
              cache_read_input_tokens,cache_creation_input_tokens,reasoning_tokens,
              retry_count,cancelled_by_user,context_exceeded,error_type,error_code,error_message)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)",
        )?;
        for r in &model_rows {
            mu_stmt.execute(params![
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
                r.input_tokens,
                r.output_tokens,
                r.cache_read_tokens,
                r.cache_write_tokens,
                r.reasoning_tokens,
                r.retry_count,
                r.cancelled_by_user,
                r.context_exceeded,
                r.error_type,
                r.error_code,
                r.error_message,
            ])?;
        }
    }

    {
        let mut t_stmt = tx.prepare(
            "INSERT INTO antigravity_tool_usage
             (id,session_id,tool_call_id,tool_name,status,started_at,completed_at,duration_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        )?;
        for t in &tool_rows {
            t_stmt.execute(params![
                t.id,
                t.session_id,
                t.tool_call_id,
                t.tool_name,
                t.status,
                t.started_at,
                t.completed_at,
                t.duration_ms,
            ])?;
        }
    }

    tx.execute(
        "DELETE FROM antigravity_files WHERE session_id=?1 AND path<>?2",
        params![&file.session_id, &file.canonical],
    )?;
    tx.execute(
        "INSERT INTO antigravity_files
         (path,session_id,size,mtime,wal_size,wal_mtime,indexed_at,last_error)
         VALUES(?1,?2,?3,?4,?5,?6,?7,NULL)
         ON CONFLICT(path) DO UPDATE SET
           session_id=excluded.session_id, size=excluded.size, mtime=excluded.mtime,
           wal_size=excluded.wal_size, wal_mtime=excluded.wal_mtime,
           indexed_at=excluded.indexed_at, last_error=NULL",
        params![
            file.canonical,
            file.session_id,
            file.size as i64,
            file.mtime,
            file.wal_size as i64,
            file.wal_mtime,
            now_ms(),
        ],
    )?;
    tx.commit()?;
    Ok(())
}

fn root_surface_name(root_idx: usize) -> &'static str {
    match root_idx {
        0 => "app",
        1 => "cli",
        2 => "ide",
        _ => "backup",
    }
}

fn load_table_names(conn: &Connection) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Ok(mut stmt) = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for r in rows.flatten() {
                set.insert(r);
            }
        }
    }
    set
}

// ---------------------------------------------------------------------------
// 模型规范化（按用户拍板：统一剥离 -tiered / -xhigh / -high 等推理档位后缀并表）
// ---------------------------------------------------------------------------

pub fn model_id_from_enum(id: u64) -> Option<&'static str> {
    match id {
        246 => Some("gemini-2.5-pro"),
        312 | 313 | 329 => Some("gemini-2.5-flash"),
        330 => Some("gemini-2.5-flash-lite"),
        281 | 282 => Some("claude-sonnet-4"),
        290 | 291 => Some("claude-opus-4"),
        333 | 334 => Some("claude-sonnet-4-5"),
        340 | 341 => Some("claude-haiku-4-5"),
        342 => Some("gpt-oss-120b"),
        1016 | 1036 | 1037 => Some("gemini-3.1-pro"),
        1018 | 1047 | 1084 => Some("gemini-3-flash-preview"),
        1020 | 1132 | 1133 | 1187 => Some("gemini-3.5-flash"),
        1021 => Some("gemini-3.1-flash-image"),
        1026 => Some("claude-opus-4-6"),
        1035 => Some("claude-sonnet-4-6"),
        1050 => Some("gemini-3.1-flash-lite"),
        1071 | 1072 | 1073 | 1196 | 1266 => Some("gemini-3.6-flash"),
        1298..=1301 => Some("gemini-3.7-flash"),
        1318..=1320 | 1322 => Some("gemini-3.8-flash"),
        1400..=1402 => Some("claude-opus-5-5"),
        1403..=1405 => Some("claude-sonnet-5-5"),
        1417..=1419 => Some("gemini-4-argon"),
        1427 | 1437 | 1438 => Some("gemini-4-carbon"),
        1525..=1528 | 1530 => Some("gemini-4-hydrogen"),
        1535 => Some("gemini-4-neon"),
        1667 => Some("gemini-pro-orchestrator"),
        1669 => Some("gemini-flash-worker-agy"),
        1681 => Some("gemini-pro-orchestrator-argon"),
        _ => None,
    }
}

fn enum_id_from_placeholder_name(name: &str) -> Option<u64> {
    let s = name.trim();
    if let Some(rest) = s.strip_prefix("MODEL_PLACEHOLDER_M") {
        if let Ok(n) = rest.parse::<u64>() {
            return Some(1000 + n);
        }
    }
    match s {
        "MODEL_OPENAI_GPT_OSS_120B_MEDIUM" => Some(342),
        "MODEL_GOOGLE_GEMINI_2_5_FLASH" => Some(312),
        "MODEL_GOOGLE_GEMINI_2_5_PRO" => Some(246),
        "MODEL_CLAUDE_4_5_HAIKU" => Some(340),
        "MODEL_CLAUDE_4_5_SONNET" => Some(333),
        _ => None,
    }
}

fn normalize_raw_slug(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(id) = enum_id_from_placeholder_name(trimmed) {
        return model_id_from_enum(id).map(str::to_string);
    }

    // 去掉括号里的档位，如 "Gemini 4 Hydrogen (XHigh)" -> "gemini-4-hydrogen-xhigh"
    let mut s = trimmed.to_ascii_lowercase();
    if let Some(open) = s.rfind('(') {
        if let Some(close) = s[open..].find(')') {
            let inner = s[open + 1..open + close].trim().to_string();
            let prefix = s[..open].trim().to_string();
            s = if inner.is_empty() {
                prefix
            } else {
                format!("{prefix}-{inner}")
            };
        }
    }
    s = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");

    if s.starts_with("model_") || s.starts_with("model-") {
        return None;
    }

    // 兼容 "claude-4.5-sonnet" / "claude-4-6-opus" -> "claude-sonnet-4-5"
    if s.starts_with("claude-") {
        let rest = &s["claude-".len()..];
        if let Some((ver, tail)) = split_claude_ver_first(rest) {
            s = format!("claude-{tail}-{ver}");
        }
        s = s.replace('.', "-");
    }

    // 剥离推理档位与 A/B 路由后缀（多次迭代以处理 -exp-b / -agent-a 等组合）
    const SUFFIXES: &[&str] = &[
        "-extra-low",
        "-xhigh",
        "-high",
        "-medium",
        "-low",
        "-tiered",
        "-thinking",
        "-control",
        "-customtools",
        "-agent-a",
        "-agent-b",
        "-agent",
        "-exp-a",
        "-exp-b",
        "-a",
        "-b",
        "-f",
        "-n",
    ];
    for _ in 0..4 {
        let mut stripped = false;
        for suf in SUFFIXES {
            if let Some(head) = s.strip_suffix(suf) {
                if !head.is_empty() {
                    s = head.to_string();
                    stripped = true;
                    break;
                }
            }
        }
        if !stripped {
            break;
        }
    }

    if s == "gemini-3-flash" {
        s = "gemini-3-flash-preview".to_string();
    }
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn split_claude_ver_first(rest: &str) -> Option<(String, String)> {
    // 例: "4.5-sonnet-thinking" -> ver="4.5", tail="sonnet-thinking"
    let first_dash = rest.find('-')?;
    let ver = &rest[..first_dash];
    if !ver.chars().next()?.is_ascii_digit() {
        return None;
    }
    let after = &rest[first_dash + 1..];
    for tier in ["sonnet", "opus", "haiku"] {
        if after == tier {
            return Some((ver.to_string(), tier.to_string()));
        }
        if let Some(rem) = after.strip_prefix(tier) {
            if rem.starts_with('-') {
                return Some((format!("{ver}{rem}"), tier.to_string()));
            }
        }
    }
    None
}

fn is_concrete_slug(s: &str) -> bool {
    s == "gemini-pro-orchestrator"
        || s == "gemini-pro-orchestrator-argon"
        || s == "gemini-flash-worker-agy"
        || s.starts_with("gemini-")
        || s.starts_with("claude-")
        || s.starts_with("gpt-")
}

fn resolve_concrete_model_slug(
    candidates: &[&str],
    model_enum: u64,
    learned: &HashMap<u64, String>,
) -> Option<String> {
    for raw in candidates {
        if let Some(norm) = normalize_raw_slug(raw) {
            if is_concrete_slug(&norm) {
                return Some(norm);
            }
        }
    }
    if model_enum > 0 {
        if let Some(s) = model_id_from_enum(model_enum) {
            return Some(s.to_string());
        }
        if let Some(s) = learned.get(&model_enum) {
            return Some(s.clone());
        }
    }
    None
}

fn resolve_model_id(
    candidates: &[&str],
    model_enum: u64,
    learned: &HashMap<u64, String>,
) -> String {
    if let Some(s) = resolve_concrete_model_slug(candidates, model_enum, learned) {
        return s;
    }
    for raw in candidates {
        if let Some(norm) = normalize_raw_slug(raw) {
            return norm;
        }
    }
    if model_enum > 0 {
        format!("antigravity-model-{model_enum}")
    } else {
        "antigravity-unknown".to_string()
    }
}

fn api_provider_id(enum_val: u64) -> &'static str {
    match enum_val {
        1 => "internal",
        3 => "google-vertex",
        24 => "google-gemini",
        26 => "anthropic-vertex",
        30 => "google-evergreen",
        31 => "openai-vertex",
        _ => "antigravity",
    }
}

// ---------------------------------------------------------------------------
// 状态、工具与错误解析
// ---------------------------------------------------------------------------

fn map_step_status(status: i64) -> Option<&'static str> {
    match status {
        STATUS_DONE | STATUS_CLEARED => Some("completed"),
        STATUS_ERROR => Some("error"),
        STATUS_CANCELED | STATUS_INTERRUPTED => Some("cancelled"),
        _ => None,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 提取 AG run_command step_payload 内嵌 protobuf `140 -> 2 -> 1` 的全部候选结果文本。
/// PbMsg 为零拷贝切片解析（跳过超大长度字段仅移动指针），不复制结果正文。
fn ag_run_command_result_texts(payload: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    for b140 in PbMsg::parse(payload).all_bytes(140) {
        for b2 in PbMsg::parse(b140).all_bytes(2) {
            if let Some(b1) = PbMsg::parse(b2).first_bytes(1) {
                out.push(b1);
            }
        }
    }
    out
}

/// 只认 `Command output:` 之前的包装器头部里的 `Command exited with code N`；
/// 没有 `Command output:` 时只看前 600 字节，绝不拿正文里打印的 exit code 文本误判。
fn ag_wrapper_exit_nonzero(text: &[u8]) -> Option<bool> {
    let hdr_end = find_subslice(text, b"Command output:")
        .unwrap_or_else(|| text.len().min(600))
        .min(16_384);
    let hdr = &text[..hdr_end];
    let pos = find_subslice(hdr, b"Command exited with code")?;
    let rest = &hdr[pos + b"Command exited with code".len()..];
    let mut i = 0usize;
    while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\t') {
        i += 1;
    }
    let start = i;
    if i < rest.len() && rest[i] == b'-' {
        i += 1;
    }
    let digit_start = i;
    while i < rest.len() && rest[i].is_ascii_digit() {
        i += 1;
    }
    if i == digit_start {
        return None;
    }
    std::str::from_utf8(&rest[start..i])
        .ok()?
        .parse::<i64>()
        .ok()
        .map(|c| c != 0)
}

/// 流式收集本库 run_command 非零退出的步骤 idx 集合：
/// 先只读小字段 metadata 过滤出 run_command，再按主键 idx 点查 step_payload（避开 read_file 等数 GB 大载荷），
/// 每行解析完立即释放 Vec<u8>，峰值额外内存最多单行大小。
fn collect_run_command_nonzero_idxs(src: &Connection) -> Result<HashSet<i64>, AppError> {
    let mut candidates: Vec<i64> = Vec::new();
    {
        let mut st = src.prepare(
            "SELECT idx, step_type, metadata FROM steps WHERE step_type IN (21, 112, 132) AND status = ?1 ORDER BY idx",
        )?;
        let mut q = st.query(params![STATUS_DONE])?;
        while let Some(r) = q.next()? {
            let idx: i64 = r.get(0)?;
            let stype: i64 = r.get(1)?;
            let meta_b: Option<Vec<u8>> = r.get(2)?;
            let from_meta = meta_b
                .as_deref()
                .and_then(|m| PbMsg::parse(m).first_bytes(4))
                .map(|tc| PbMsg::parse(tc).first_str(2))
                .filter(|n| !n.is_empty());
            let name = from_meta.or_else(|| legacy_step_tool_name(stype as u64).map(str::to_string));
            if name.as_deref() == Some("run_command") {
                candidates.push(idx);
            }
        }
    }
    let mut out: HashSet<i64> = HashSet::new();
    for chunk in candidates.chunks(400) {
        let ph = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT idx, step_payload FROM steps WHERE step_payload IS NOT NULL AND idx IN ({ph})");
        let mut st = src.prepare(&sql)?;
        let mut q = st.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = q.next()? {
            let idx: i64 = r.get(0)?;
            let pb: Vec<u8> = r.get(1)?;
            for text in ag_run_command_result_texts(&pb) {
                if let Some(nz) = ag_wrapper_exit_nonzero(text) {
                    if nz {
                        out.insert(idx);
                    }
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn legacy_step_tool_name(step_type: u64) -> Option<&'static str> {
    match step_type {
        5 => Some("code_action"),
        6 => Some("git_commit"),
        7 => Some("grep_search"),
        8 => Some("view_file"),
        9 => Some("list_dir"),
        10 => Some("compile"),
        13 => Some("view_code_item"),
        21 | 112 => Some("run_command"),
        25 => Some("find_by_name"),
        31 => Some("read_url_content"),
        32 => Some("view_content_chunk"),
        33 => Some("search_web"),
        38 => Some("mcp_tool"),
        47 => Some("view_file_outline"),
        51 => Some("list_resources"),
        52 => Some("read_resource"),
        65 => Some("read_terminal"),
        85 => Some("browser_subagent"),
        91 => Some("generate_image"),
        100 => Some("send_command_input"),
        127 => Some("invoke_subagent"),
        _ => None,
    }
}

fn extract_error_details_message(bytes: &[u8]) -> Option<String> {
    let m = PbMsg::parse(bytes);
    for fn_num in [2u32, 1, 3, 9] {
        let s = m.first_str(fn_num);
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn extract_error_step_message(payload: &[u8]) -> Option<String> {
    let p = PbMsg::parse(payload);
    // CortexStepErrorMessage 在 step_payload.#24，里面 #3 是 CortexErrorDetails
    let err_step_b = p.first_bytes(24)?;
    let err_step = PbMsg::parse(err_step_b);
    let err_details_b = err_step.first_bytes(3)?;
    extract_error_details_message(err_details_b)
}

fn extract_user_prompt_title(payload: &[u8]) -> Option<String> {
    let p = PbMsg::parse(payload);
    // USER_INPUT 载荷在 step_payload.#19（user_input），其中 #2 为用户原文
    if let Some(b) = p.first_bytes(19) {
        let sub = PbMsg::parse(b);
        for fn_num in [2u32, 1] {
            let txt = sub.first_str(fn_num);
            if !txt.is_empty() {
                return Some(title_from_text(&txt));
            }
        }
    }
    None
}

fn title_from_text(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = one_line.chars().take(80).collect();
    if one_line.chars().count() > 80 {
        out.push('…');
    }
    out
}

fn classify_error(raw: Option<&str>) -> (Option<String>, Option<String>, Option<String>, i64) {
    let Some(msg) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (Some("api_error".to_string()), None, None, 0);
    };
    let lower = msg.to_ascii_lowercase();
    let code = extract_status_code(msg);
    let ctx_exceeded = i64::from(
        (lower.contains("context") || lower.contains("token"))
            && (lower.contains("exceed")
                || lower.contains("limit")
                || lower.contains("too long")
                || lower.contains("too large")
                || lower.contains("maximum")),
    );

    let err_type = if ctx_exceeded == 1 {
        "context_exceeded"
    } else if lower.contains("canceled by user") || lower.contains("cancelled by user") {
        "cancelled"
    } else if lower.contains("resource_exhausted")
        || code.as_deref() == Some("429")
        || lower.contains("rate limit")
        || lower.contains("quota")
    {
        "rate_limit"
    } else if lower.contains("unauthenticated")
        || lower.contains("permission_denied")
        || matches!(code.as_deref(), Some("401") | Some("403"))
    {
        "auth_error"
    } else if lower.contains("stream was interrupted")
        || lower.contains("stream reading error")
        || lower.contains("unexpected eof")
        || lower.ends_with(": eof")
    {
        "stream_error"
    } else {
        "api_error"
    };

    let truncated: String = msg.chars().take(240).collect();
    (
        Some(err_type.to_string()),
        code,
        Some(truncated),
        ctx_exceeded,
    )
}

fn extract_status_code(msg: &str) -> Option<String> {
    if let Some(pos) = msg.find("(code ") {
        let rest = &msg[pos + 6..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return Some(digits);
        }
    }
    for (needle, code) in [
        ("RESOURCE_EXHAUSTED", "429"),
        ("UNAUTHENTICATED", "401"),
        ("PERMISSION_DENIED", "403"),
        ("NOT_FOUND", "404"),
        ("FAILED_PRECONDITION", "400"),
    ] {
        if msg.contains(needle) {
            return Some(code.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 路径与 URI 解析（按用户拍板：outside-of-project 映射为空串 ""）
// ---------------------------------------------------------------------------

fn resolve_directory_from_json_and_project(raw_uris: &str, project_id: &str) -> String {
    let mut uris = Vec::new();
    let trimmed = raw_uris.trim();
    if !trimmed.is_empty() {
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed) {
            uris = parsed;
        }
    }
    resolve_directory(&uris, project_id)
}

fn resolve_directory(uris: &[String], project_id: &str) -> String {
    for uri in uris {
        let p = uri_to_local_path(uri);
        if !p.is_empty() {
            return p;
        }
    }
    let pid = project_id.trim();
    if pid.is_empty()
        || pid == "outside-of-project"
        || pid == "default-cli-project"
        || is_uuid(pid)
    {
        return String::new();
    }
    // 早期版本会直接把路径写入 project_id
    normalize_local_path(pid)
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter().enumerate().all(|(i, &ch)| {
            matches!(i, 8 | 13 | 18 | 23) || ch.is_ascii_hexdigit()
        })
}

fn uri_to_local_path(uri: &str) -> String {
    let s = uri.trim();
    if s.is_empty() {
        return String::new();
    }
    let raw_path = if let Some(rest) = s.strip_prefix("file:///") {
        percent_decode(rest)
    } else if let Some(rest) = s.strip_prefix("file://localhost/") {
        percent_decode(rest)
    } else if let Some(rest) = s.strip_prefix("file://") {
        // UNC / Unix 路径：file:///Users/... 上面已匹配；其余保留前导斜杠
        let dec = percent_decode(rest);
        if dec.starts_with('/') {
            dec
        } else {
            format!("/{dec}")
        }
    } else {
        s.to_string()
    };
    normalize_local_path(&raw_path)
}

fn normalize_local_path(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return s;
    }
    // 处理 "/c:/Users/..." 或 "c:/Users/..."（Windows 盘符与 zcode/dsh/claude 对齐）
    if s.starts_with('/') && s.as_bytes().get(2) == Some(&b':') {
        s.remove(0);
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = s[2..].replace('/', "\\");
        let mut out = format!("{drive}:{rest}");
        while out.len() > 3 && out.ends_with('\\') {
            out.pop();
        }
        return out;
    }
    // 非 Windows 路径（macOS/Linux）确保保留前导 `/`
    if !s.starts_with('/') && raw.contains('/') {
        s = format!("/{s}");
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 轻量级 Protobuf Wire 解码器（零外部依赖，越界安全）
// ---------------------------------------------------------------------------

enum WireVal<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

struct PbMsg<'a> {
    fields: HashMap<u32, Vec<WireVal<'a>>>,
}

impl<'a> PbMsg<'a> {
    fn parse(buf: &'a [u8]) -> Self {
        let mut fields: HashMap<u32, Vec<WireVal<'a>>> = HashMap::new();
        let mut pos = 0usize;
        while pos < buf.len() {
            let Some((tag, p1)) = read_varint(buf, pos) else {
                break;
            };
            pos = p1;
            let field_num = (tag >> 3) as u32;
            let wire_type = tag & 7;
            if field_num == 0 {
                break;
            }
            match wire_type {
                0 => {
                    let Some((val, p2)) = read_varint(buf, pos) else {
                        break;
                    };
                    pos = p2;
                    fields.entry(field_num).or_default().push(WireVal::Varint(val));
                }
                1 => {
                    if pos + 8 > buf.len() {
                        break;
                    }
                    pos += 8;
                }
                2 => {
                    let Some((len, p2)) = read_varint(buf, pos) else {
                        break;
                    };
                    pos = p2;
                    let Ok(len) = usize::try_from(len) else {
                        break;
                    };
                    if pos + len > buf.len() {
                        break;
                    }
                    fields
                        .entry(field_num)
                        .or_default()
                        .push(WireVal::Bytes(&buf[pos..pos + len]));
                    pos += len;
                }
                5 => {
                    if pos + 4 > buf.len() {
                        break;
                    }
                    pos += 4;
                }
                _ => break,
            }
        }
        PbMsg { fields }
    }

    fn first_u64(&self, field: u32) -> Option<u64> {
        self.fields.get(&field)?.iter().find_map(|v| match v {
            WireVal::Varint(n) => Some(*n),
            _ => None,
        })
    }

    fn first_bytes(&self, field: u32) -> Option<&'a [u8]> {
        self.fields.get(&field)?.iter().find_map(|v| match v {
            WireVal::Bytes(b) => Some(*b),
            _ => None,
        })
    }

    fn first_str(&self, field: u32) -> String {
        self.first_bytes(field)
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn all_bytes(&self, field: u32) -> Vec<&'a [u8]> {
        self.fields
            .get(&field)
            .map(|list| {
                list.iter()
                    .filter_map(|v| match v {
                        WireVal::Bytes(b) => Some(*b),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn all_packed_ints(&self, field: u32) -> Vec<u64> {
        let mut out = Vec::new();
        let Some(list) = self.fields.get(&field) else {
            return out;
        };
        for item in list {
            match item {
                WireVal::Varint(n) => out.push(*n),
                WireVal::Bytes(b) => {
                    let mut p = 0;
                    while p < b.len() {
                        let Some((n, p2)) = read_varint(b, p) else {
                            break;
                        };
                        out.push(n);
                        p = p2;
                    }
                }
            }
        }
        out
    }
}

fn read_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut res = 0u64;
    let mut shift = 0u32;
    while pos < buf.len() && shift < 64 {
        let b = buf[pos];
        pos += 1;
        res |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some((res, pos));
        }
        shift += 7;
    }
    None
}

fn parse_pb_timestamp_ms(bytes: &[u8]) -> Option<i64> {
    let m = PbMsg::parse(bytes);
    let sec = m.first_u64(1)? as i64;
    if sec <= 0 {
        return None;
    }
    let nanos = m.first_u64(2).unwrap_or(0) as i64;
    Some(sec * 1000 + nanos / 1_000_000)
}

fn parse_pb_duration_ms(bytes: &[u8]) -> Option<i64> {
    let m = PbMsg::parse(bytes);
    let sec_opt = m.first_u64(1);
    let nano_opt = m.first_u64(2);
    if sec_opt.is_none() && nano_opt.is_none() {
        return None;
    }
    let sec = sec_opt.unwrap_or(0) as i64;
    let nanos = nano_opt.unwrap_or(0) as i64;
    let total = sec * 1000 + nanos / 1_000_000;
    (total >= 0).then_some(total)
}

fn parse_datetime_ms(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp_millis());
    }
    let normalized = t.replacen(' ', "T", 1);
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn wal_stamp(db_path: &Path) -> (u64, i64) {
    let mut p = db_path.as_os_str().to_os_string();
    p.push("-wal");
    let wal_path = PathBuf::from(p);
    match fs::metadata(&wal_path) {
        Ok(m) => (m.len(), mtime_ms(&m)),
        Err(_) => (0, 0),
    }
}

/// 读取 SQLite WAL-index (`-shm`) 头部 40 字节中的 `(iChange, mxFrame, aSalt0, aSalt1)`（耗时 ~0.01ms）：
/// 每次 WAL commit 必变，避免 Windows NTFS 原地覆写 WAL 帧时目录项 `(size, mtime)` 延迟刷新导致缓存假命中。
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

fn created_ms_of(meta: &fs::Metadata) -> i64 {
    meta.created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ag-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn enc_varint(mut n: u64, out: &mut Vec<u8>) {
        loop {
            let b = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(b);
                break;
            } else {
                out.push(b | 0x80);
            }
        }
    }

    fn pb_varint(field: u32, val: u64) -> Vec<u8> {
        let mut out = Vec::new();
        enc_varint(u64::from((field << 3) | 0), &mut out);
        enc_varint(val, &mut out);
        out
    }

    fn pb_bytes(field: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        enc_varint(u64::from((field << 3) | 2), &mut out);
        enc_varint(data.len() as u64, &mut out);
        out.extend_from_slice(data);
        out
    }

    fn pb_ts(sec: u64, nanos: u64) -> Vec<u8> {
        [pb_varint(1, sec), pb_varint(2, nanos)].concat()
    }

    #[test]
    fn normalizes_models_and_strips_tier_suffixes() {
        let empty = HashMap::new();
        assert_eq!(
            resolve_model_id(&["gemini-3.8-flash-tiered"], 1322, &empty),
            "gemini-3.8-flash"
        );
        assert_eq!(
            resolve_model_id(&["gemini-3.8-flash-n"], 1318, &empty),
            "gemini-3.8-flash"
        );
        assert_eq!(
            resolve_model_id(&["Gemini 4 Hydrogen (XHigh)"], 1528, &empty),
            "gemini-4-hydrogen"
        );
        assert_eq!(
            resolve_model_id(&["claude-4.5-sonnet-thinking"], 0, &empty),
            "claude-sonnet-4-5"
        );
        assert_eq!(
            resolve_model_id(&["claude-opus-5-5-high"], 1402, &empty),
            "claude-opus-5-5"
        );
        assert_eq!(
            resolve_model_id(&["", "MODEL_PLACEHOLDER_M298"], 1298, &empty),
            "gemini-3.7-flash"
        );
    }

    #[test]
    fn resolves_directories_and_outside_of_project() {
        assert_eq!(
            resolve_directory_from_json_and_project(
                r#"["file:///c%3A/Users/Administrator/Desktop/AI%20workspace/Develope/agents-dashboard"]"#,
                "942f8c08-61b0-487e-b6df-58b54e3e5442",
            ),
            r"C:\Users\Administrator\Desktop\AI workspace\Develope\agents-dashboard"
        );
        assert_eq!(
            resolve_directory_from_json_and_project("", "outside-of-project"),
            ""
        );
        assert_eq!(
            resolve_directory_from_json_and_project("", "C:/Users/Administrator/proj/"),
            r"C:\Users\Administrator\proj"
        );
    }

    #[test]
    fn indexes_steps_gen_metadata_tools_errors_and_subagents() {
        let dir = temp_dir("full");
        let root = dir.join("antigravity");
        let conv_dir = root.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();

        // conversation_summaries.db
        let sum_db = Connection::open(root.join("conversation_summaries.db")).unwrap();
        sum_db
            .execute_batch(
                "CREATE TABLE conversation_summaries(
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time TEXT NOT NULL,
                    workspace_uris TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT '',
                    source TEXT NOT NULL DEFAULT '',
                    project_id TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    nesting_depth INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO conversation_summaries VALUES(
                    's-main','Main Task','',5,'2026-11-20T10:00:00Z',
                    '[\"file:///c%3A/proj/demo\"]','','','pid-1','','',0
                );
                INSERT INTO conversation_summaries VALUES(
                    's-sub','','Sub Preview',2,'2026-11-20T10:01:00Z',
                    '','','','outside-of-project','research','s-main',1
                );",
            )
            .unwrap();

        // s-main.db: user(14), planner(15), tool(132), checkpoint(23), failed planner(15)+error(17)
        let main_db = Connection::open(conv_dir.join("s-main.db")).unwrap();
        main_db
            .execute_batch(
                "CREATE TABLE steps(idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, has_subtrajectory INTEGER, metadata BLOB, error_details BLOB, step_payload BLOB);
                 CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB, size INTEGER DEFAULT 0);
                 CREATE TABLE trajectory_metadata_blob(id TEXT PRIMARY KEY, data BLOB);",
            )
            .unwrap();

        let usage1 = [
            pb_varint(1, 1322),
            pb_varint(2, 100),
            pb_varint(3, 50),
            pb_varint(5, 400),
            pb_varint(6, 24),
            pb_bytes(7, b"bot-1"),
            pb_varint(9, 20),
            pb_varint(10, 30),
            pb_bytes(11, b"resp-1"),
        ]
        .concat();
        let step1_meta = [
            pb_bytes(1, &pb_ts(1700000000, 0)),
            pb_bytes(9, &usage1),
            pb_varint(11, 1322),
            pb_bytes(12, b"exec-1"),
        ]
        .concat();
        let gen1 = [
            pb_bytes(
                1,
                &[
                    pb_varint(3, 1322),
                    pb_bytes(4, &usage1),
                    pb_bytes(11, &pb_ts(2, 0)),
                    pb_bytes(12, &pb_ts(3, 0)),
                    pb_bytes(19, b"gemini-3.8-flash-tiered"),
                ]
                .concat(),
            ),
            pb_bytes(2, &[1u8]),
            pb_bytes(4, b"exec-1"),
        ]
        .concat();

        let tool_meta = [
            pb_bytes(1, &pb_ts(1700000001, 0)),
            pb_bytes(4, &[pb_bytes(1, b"call-1"), pb_bytes(2, b"run_command")].concat()),
            pb_bytes(32, &pb_ts(1700000005, 0)),
            pb_bytes(8, &pb_ts(1700000008, 0)),
        ]
        .concat();

        // CHECKPOINT (type=23) with usage in retry_infos (#28)
        let cp_usage = [
            pb_varint(1, 1528),
            pb_varint(2, 50),
            pb_varint(3, 25),
            pb_varint(5, 100),
            pb_varint(6, 24),
            pb_bytes(7, b"bot-cp"),
            pb_varint(9, 10),
            pb_varint(10, 15),
            pb_bytes(11, b"resp-cp"),
        ]
        .concat();
        let cp_meta = [
            pb_bytes(1, &pb_ts(1700000010, 0)),
            pb_bytes(8, &pb_ts(1700000012, 0)),
            pb_bytes(28, &pb_bytes(2, &cp_usage)),
        ]
        .concat();

        // Failed planner (type=15, no usage) + ERROR_MESSAGE (type=17)
        let err_step_meta = [
            pb_bytes(1, &pb_ts(1700000020, 0)),
            pb_varint(11, 1528),
            pb_bytes(12, b"exec-err"),
        ]
        .concat();
        let err_payload = pb_bytes(
            24,
            &pb_bytes(
                3,
                &pb_bytes(2, b"RESOURCE_EXHAUSTED (code 429): Individual quota reached."),
            ),
        );

        main_db
            .execute(
                "INSERT INTO steps VALUES(0, 14, 3, 0, ?1, NULL, NULL)",
                params![pb_bytes(1, &pb_ts(1700000000, 0))],
            )
            .unwrap();
        main_db
            .execute(
                "INSERT INTO steps VALUES(1, 15, 3, 0, ?1, NULL, NULL)",
                params![step1_meta],
            )
            .unwrap();
        main_db
            .execute(
                "INSERT INTO steps VALUES(2, 132, 3, 0, ?1, NULL, NULL)",
                params![tool_meta],
            )
            .unwrap();
        main_db
            .execute(
                "INSERT INTO steps VALUES(3, 23, 3, 0, ?1, NULL, NULL)",
                params![cp_meta],
            )
            .unwrap();
        main_db
            .execute(
                "INSERT INTO steps VALUES(4, 15, 3, 0, ?1, NULL, NULL)",
                params![err_step_meta],
            )
            .unwrap();
        main_db
            .execute(
                "INSERT INTO steps VALUES(5, 17, 3, 0, ?1, NULL, ?2)",
                params![pb_bytes(1, &pb_ts(1700000021, 0)), err_payload],
            )
            .unwrap();
        main_db
            .execute("INSERT INTO gen_metadata VALUES(0, ?1, 0)", params![gen1])
            .unwrap();

        let index_path = dir.join("index.sqlite");
        let mut indexer = AntigravityIndexer::new(vec![root], index_path.clone());
        let stats = indexer.ensure_fresh(true).unwrap();
        assert!(stats.available);
        assert_eq!(stats.sessions, 1);
        assert_eq!(stats.requests, 3);
        assert_eq!(stats.tools, 1);

        let idx_conn = Connection::open(&index_path).unwrap();
        let (inp, out, cr, think, dur, ttft, model): (i64, i64, i64, i64, i64, i64, String) = idx_conn
            .query_row(
                "SELECT input_tokens, output_tokens, cache_read_input_tokens, reasoning_tokens,
                        duration_ms, time_to_first_token_ms, model_id
                 FROM antigravity_model_usage WHERE step=1",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!((inp, out, cr, think, dur, ttft), (500, 50, 400, 20, 5000, 2000));
        assert_eq!(model, "gemini-3.8-flash");

        let (err_status, err_type, err_code): (String, String, String) = idx_conn
            .query_row(
                "SELECT status, error_type, error_code FROM antigravity_model_usage WHERE step=4",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((err_status.as_str(), err_type.as_str(), err_code.as_str()), ("error", "rate_limit", "429"));

        let tool_dur: i64 = idx_conn
            .query_row(
                "SELECT duration_ms FROM antigravity_tool_usage",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tool_dur, 3000);

        let pricing_path = dir.join("pricing.json");
        crate::pricing::ensure_antigravity_seeded(&pricing_path);
        let dummy_zcode = dir.join("missing-zcode.sqlite");
        for filter in [
            crate::sources::SourceFilter::Antigravity,
            crate::sources::SourceFilter::All,
        ] {
            let qconn =
                crate::unified::open_query(&index_path, &dummy_zcode, filter).unwrap();
            let range = crate::types::Range::default();
            let summary = crate::queries::get_summary(&qconn, &range, &pricing_path).unwrap();
            assert_eq!(summary.requests, 2);
            assert_eq!(summary.sessions, 1);
            let models = crate::queries::get_model_stats(&qconn, &range, &pricing_path).unwrap();
            assert!(!models.is_empty());
            let _ = crate::queries::get_provider_stats(
                &qconn,
                &range,
                &pricing_path,
                &HashMap::new(),
            )
            .unwrap();
            let log = crate::queries::get_request_log(&qconn, &range, 1, 20, &pricing_path).unwrap();
            assert_eq!(log.total, 1);
            // 请求日志现在保留错误/取消/运行中行（不再只展示 completed）：2 completed + 1 error = 3
            assert_eq!(log.groups[0].requests.len(), 3);
            assert_eq!(
                log.groups[0]
                    .requests
                    .iter()
                    .filter(|r| r.status == "error")
                    .count(),
                1
            );
            let tools = crate::queries::get_tool_stats(&qconn, &range).unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].calls, 1);
            let errs = crate::queries::get_error_stats(&qconn, &range).unwrap();
            assert_eq!(errs.total, 3);
            assert_eq!(errs.error, 1);
            let _ = crate::queries::get_latency_stats(&qconn, &range).unwrap();
            let _ = crate::queries::get_agent_stats(&qconn, &range).unwrap();
            let _ = crate::queries::get_token_rate(&qconn, 60, 1_700_000_030_000).unwrap();
            let _ = crate::queries::get_project_stats(&qconn, &range, &pricing_path).unwrap();
            let totals = crate::queries::get_source_totals(&qconn, &range).unwrap();
            assert!(totals
                .iter()
                .any(|t| t.source == "antigravity" && (t.input_tokens + t.output_tokens) > 0));
        }

        drop(idx_conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "reads real ~/.gemini/antigravity into temp db for manual verification"]
    fn real_antigravity_index_and_query_smoke() {
        let roots = crate::sources::antigravity_roots();
        assert!(!roots.is_empty(), "no antigravity roots detected");
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ag_real_smoke_{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        let index_path = dir.join("index.sqlite");
        let pricing_path = dir.join("pricing.json");
        let dummy_zcode = dir.join("missing-zcode.sqlite");
        crate::pricing::ensure_antigravity_seeded(&pricing_path);

        let t0 = Instant::now();
        let mut indexer = AntigravityIndexer::new(roots.clone(), index_path.clone());
        let stats = indexer.ensure_fresh(true).unwrap();
        let elapsed_ms = t0.elapsed().as_millis();

        let idx = Connection::open(&index_path).unwrap();
        let empty_dirs: i64 = idx
            .query_row(
                "SELECT COUNT(*) FROM antigravity_session WHERE directory=''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let non_empty_dirs: i64 = idx
            .query_row(
                "SELECT COUNT(*) FROM antigravity_session WHERE directory<>''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let subagents: i64 = idx
            .query_row(
                "SELECT COUNT(*) FROM antigravity_session WHERE parent_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let sample_dir: Option<String> = idx
            .query_row(
                "SELECT directory FROM antigravity_session WHERE directory<>'' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap();

        let qconn = crate::unified::open_query(
            &index_path,
            &dummy_zcode,
            crate::sources::SourceFilter::Antigravity,
        )
        .unwrap();
        let range = crate::types::Range::default();
        let summary = crate::queries::get_summary(&qconn, &range, &pricing_path).unwrap();
        let models = crate::queries::get_model_stats(&qconn, &range, &pricing_path).unwrap();
        let errs = crate::queries::get_error_stats(&qconn, &range).unwrap();
        let tools = crate::queries::get_tool_stats(&qconn, &range).unwrap();
        let latency = crate::queries::get_latency_stats(&qconn, &range).unwrap();
        let agents = crate::queries::get_agent_stats(&qconn, &range).unwrap();

        eprintln!(
            "AG_REAL_SMOKE roots={:?} elapsed_ms={} available={} files={} parsed={} sessions={} requests={} tools={} last_error={:?}",
            roots,
            elapsed_ms,
            stats.available,
            stats.files,
            stats.parsed_files,
            stats.sessions,
            stats.requests,
            stats.tools,
            stats.last_error,
        );
        eprintln!(
            "AG_SESSIONS empty_dir={} non_empty_dir={} subagents={} sample_dir={:?}",
            empty_dirs, non_empty_dirs, subagents, sample_dir
        );
        eprintln!(
            "AG_SUMMARY req={} sess={} in={} out={} reasoning={} cache_read={} cost_usd={:.4} tps={:?} decode_tps={:?} errs={} retried={}",
            summary.requests,
            summary.sessions,
            summary.input_tokens,
            summary.output_tokens,
            summary.reasoning_tokens,
            summary.cache_read_tokens,
            summary.cost,
            summary.tokens_per_sec,
            summary.decode_tokens_per_sec,
            errs.total,
            errs.retried_requests,
        );
        for m in &models {
            let total = m.input_tokens + m.output_tokens;
            eprintln!(
                "AG_MODEL id={} req={} total={} in={} out={} cr={} priced={} cost={:.4} avg_ttft_ms={:?} decode_tps={:?}",
                m.model_id,
                m.requests,
                total,
                m.input_tokens,
                m.output_tokens,
                m.cache_read_tokens,
                m.priced,
                m.cost,
                m.avg_ttft_ms,
                m.decode_tokens_per_sec,
            );
        }
        for l in &latency {
            eprintln!(
                "AG_LATENCY model={} avg_ms={:?} p50_ms={:?} ttft_p50_ms={:?} tps={:?} decode_tps={:?}",
                l.model_id, l.avg_ms, l.p50_ms, l.ttft_p50_ms, l.tokens_per_sec, l.decode_tokens_per_sec
            );
        }
        for g in &errs.groups {
            eprintln!("AG_ERR type={} code={} count={} sample={:?}", g.error_type, g.error_code, g.count, g.sample_message);
        }
        eprintln!(
            "AG_TOOLS top5={:?} AG_AGENTS={}",
            tools
                .iter()
                .take(5)
                .map(|t| (&t.tool_name, t.calls, t.avg_ms))
                .collect::<Vec<_>>(),
            agents.len(),
        );

        assert!(
            models.iter().all(|m| m.model_id != "antigravity-unknown"),
            "unexpected antigravity-unknown in models: {:?}",
            models.iter().map(|m| &m.model_id).collect::<Vec<_>>()
        );

        drop(qconn);
        drop(idx);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn indexes_fresh_generating_step_as_running() {
        let dir = temp_dir("in-flight");
        let conv_dir = dir.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let db_path = conv_dir.join("sess-live.db");
        let src = Connection::open(&db_path).unwrap();
        src.execute_batch(
            "CREATE TABLE steps (
                idx INTEGER PRIMARY KEY,
                step_type INTEGER NOT NULL,
                status INTEGER NOT NULL,
                metadata BLOB,
                error_details BLOB,
                step_payload BLOB
             );",
        )
        .unwrap();
        let recent_sec = (now_ms() / 1000).saturating_sub(20) as u64;
        let meta = [pb_bytes(1, &pb_ts(recent_sec, 0)), pb_varint(11, 1535)].concat();
        src.execute(
            "INSERT INTO steps(idx, step_type, status, metadata, error_details, step_payload)
             VALUES(1, ?1, ?2, ?3, NULL, NULL)",
            params![STEP_PLANNER_RESPONSE as i64, STATUS_GENERATING, meta],
        )
        .unwrap();
        drop(src);

        let idx_path = dir.join("index.sqlite");
        let mut indexer = AntigravityIndexer::new(vec![dir.clone()], idx_path.clone());
        let st = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st.requests, 1);

        let idx = Connection::open(&idx_path).unwrap();
        let (status, model_id, dur): (String, String, Option<i64>) = idx
            .query_row(
                "SELECT status, model_id, duration_ms FROM antigravity_model_usage WHERE session_id='sess-live'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(model_id, "gemini-4-neon");
        assert_eq!(dur, None);

        drop(idx);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn indexes_checkpoint_cleared_status_steps_and_upgrades_schema() {
        let dir = temp_dir("cleared-status");
        let root = dir.join("antigravity");
        let conv_dir = root.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();

        let db_path = conv_dir.join("sess-cleared.db");
        let src = Connection::open(&db_path).unwrap();
        src.execute_batch(
            "CREATE TABLE steps (
                idx INTEGER PRIMARY KEY,
                step_type INTEGER NOT NULL,
                status INTEGER NOT NULL,
                metadata BLOB,
                error_details BLOB,
                step_payload BLOB
             );
             CREATE TABLE gen_metadata (
                idx INTEGER PRIMARY KEY,
                data BLOB,
                size INTEGER DEFAULT 0
             );",
        )
        .unwrap();

        // step 0: USER_INPUT (status=5), payload 携带标题
        let user_payload = pb_bytes(19, &pb_bytes(2, b"Long session title"));
        src.execute(
            "INSERT INTO steps VALUES(0, ?1, ?2, ?3, NULL, ?4)",
            params![
                STEP_USER_INPUT as i64,
                STATUS_CLEARED,
                pb_bytes(1, &pb_ts(1_700_000_000, 0)),
                user_payload,
            ],
        )
        .unwrap();

        // step 1: CHECKPOINT 压缩前的 PLANNER_RESPONSE (status=5)，含主 usage 与一条失败 retry
        let cleared_usage = [
            pb_varint(1, 1535),
            pb_varint(2, 1200),
            pb_varint(3, 300),
            pb_varint(5, 8800),
            pb_varint(6, 24),
            pb_bytes(7, b"bot-cleared-1"),
            pb_varint(9, 100),
            pb_varint(10, 200),
            pb_bytes(11, b"resp-cleared-1"),
        ]
        .concat();
        let retry_usage = [
            pb_varint(1, 1535),
            pb_varint(2, 500),
            pb_varint(3, 20),
            pb_varint(5, 1000),
            pb_varint(6, 24),
            pb_bytes(7, b"bot-cleared-retry"),
            pb_varint(9, 5),
            pb_varint(10, 15),
            pb_bytes(11, b"resp-cleared-retry"),
        ]
        .concat();
        let retry_info = [
            pb_bytes(2, &retry_usage),
            pb_bytes(3, b"RESOURCE_EXHAUSTED (code 429)"),
        ]
        .concat();
        let step1_meta = [
            pb_bytes(1, &pb_ts(1_700_000_010, 0)),
            pb_bytes(9, &cleared_usage),
            pb_varint(11, 1535),
            pb_bytes(12, b"exec-cleared-1"),
            pb_bytes(28, &retry_info),
        ]
        .concat();
        let gen1 = [
            pb_bytes(
                1,
                &[
                    pb_varint(3, 1535),
                    pb_bytes(4, &cleared_usage),
                    pb_bytes(11, &pb_ts(1, 500_000_000)),
                    pb_bytes(12, &pb_ts(2, 500_000_000)),
                    pb_bytes(19, b"gemini-4-neon-xhigh"),
                ]
                .concat(),
            ),
            pb_bytes(2, &[1u8]),
            pb_bytes(4, b"exec-cleared-1"),
        ]
        .concat();
        src.execute(
            "INSERT INTO steps VALUES(1, ?1, ?2, ?3, NULL, ?4)",
            params![
                STEP_PLANNER_RESPONSE as i64,
                STATUS_CLEARED,
                step1_meta,
                vec![b'x'; 2048],
            ],
        )
        .unwrap();
        src.execute("INSERT INTO gen_metadata VALUES(0, ?1, 0)", params![gen1])
            .unwrap();

        // step 2: CHECKPOINT 压缩前的现代工具步骤 (step_type=132, status=5)
        let cleared_tool_meta = [
            pb_bytes(1, &pb_ts(1_700_000_020, 0)),
            pb_bytes(
                4,
                &[pb_bytes(1, b"call-cleared"), pb_bytes(2, b"read_file")].concat(),
            ),
            pb_bytes(32, &pb_ts(1_700_000_021, 0)),
            pb_bytes(8, &pb_ts(1_700_000_024, 0)),
        ]
        .concat();
        src.execute(
            "INSERT INTO steps VALUES(2, 132, ?1, ?2, NULL, ?3)",
            params![STATUS_CLEARED, cleared_tool_meta, vec![b'y'; 4096]],
        )
        .unwrap();

        // step 3: 压缩前无 usage 的 PLANNER_RESPONSE (status=5) + step 4: ERROR_MESSAGE (status=5)
        let err_planner_meta = [
            pb_bytes(1, &pb_ts(1_700_000_030, 0)),
            pb_varint(11, 1535),
        ]
        .concat();
        let err_payload = pb_bytes(
            24,
            &pb_bytes(
                3,
                &pb_bytes(2, b"API error: unexpected EOF"),
            ),
        );
        src.execute(
            "INSERT INTO steps VALUES(3, ?1, ?2, ?3, NULL, NULL)",
            params![STEP_PLANNER_RESPONSE as i64, STATUS_CLEARED, err_planner_meta],
        )
        .unwrap();
        src.execute(
            "INSERT INTO steps VALUES(4, ?1, ?2, ?3, NULL, ?4)",
            params![
                STEP_ERROR_MESSAGE as i64,
                STATUS_CLEARED,
                pb_bytes(1, &pb_ts(1_700_000_031, 0)),
                err_payload,
            ],
        )
        .unwrap();

        // step 5: CHECKPOINT 压缩后的正常已完成 PLANNER_RESPONSE (status=3)
        let done_usage = [
            pb_varint(1, 1535),
            pb_varint(2, 400),
            pb_varint(3, 100),
            pb_varint(5, 2000),
            pb_varint(6, 24),
            pb_bytes(7, b"bot-done-1"),
            pb_varint(9, 30),
            pb_varint(10, 70),
            pb_bytes(11, b"resp-done-1"),
        ]
        .concat();
        let step5_meta = [
            pb_bytes(1, &pb_ts(1_700_000_040, 0)),
            pb_bytes(8, &pb_ts(1_700_000_043, 0)),
            pb_bytes(9, &done_usage),
            pb_varint(11, 1535),
        ]
        .concat();
        src.execute(
            "INSERT INTO steps VALUES(5, ?1, ?2, ?3, NULL, NULL)",
            params![STEP_PLANNER_RESPONSE as i64, STATUS_DONE, step5_meta],
        )
        .unwrap();
        drop(src);

        // 模拟旧版 schema_version="1" 且共享索引库里存在其他来源表
        let index_path = dir.join("dsh-index.sqlite");
        {
            let pre = Connection::open(&index_path).unwrap();
            pre.execute_batch(
                "CREATE TABLE other_source_sentinel (k TEXT PRIMARY KEY);
                 INSERT INTO other_source_sentinel VALUES('keep-me');
                 CREATE TABLE antigravity_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO antigravity_meta VALUES('schema_version', '1');
                 CREATE TABLE antigravity_files (path TEXT PRIMARY KEY);
                 INSERT INTO antigravity_files VALUES('stale');",
            )
            .unwrap();
        }

        let mut indexer = AntigravityIndexer::new(vec![root], index_path.clone());
        let stats = indexer.ensure_fresh(false).unwrap();
        assert!(stats.full_rebuild, "schema upgrade should trigger full rebuild");
        assert_eq!(stats.sessions, 1);
        // step 1 主调用(completed) + step 1 失败 retry(error) + step 3 无 usage 错误(error) + step 5(completed)
        assert_eq!(stats.requests, 4);
        assert_eq!(stats.tools, 1);

        let idx = Connection::open(&index_path).unwrap();
        let ver: String = idx
            .query_row(
                "SELECT value FROM antigravity_meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);

        let sentinel: String = idx
            .query_row("SELECT k FROM other_source_sentinel", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sentinel, "keep-me");

        let title: Option<String> = idx
            .query_row(
                "SELECT title FROM antigravity_session WHERE id='sess-cleared'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(title.as_deref(), Some("Long session title"));

        let (s1_status, s1_in, s1_cr, s1_out, s1_model, s1_dur, s1_ttft): (
            String,
            i64,
            i64,
            i64,
            String,
            i64,
            i64,
        ) = idx
            .query_row(
                "SELECT status, input_tokens, cache_read_input_tokens, output_tokens,
                        model_id, duration_ms, time_to_first_token_ms
                 FROM antigravity_model_usage WHERE id='sess-cleared:step:1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .unwrap();
        assert_eq!(s1_status, "completed");
        assert_eq!((s1_in, s1_cr, s1_out), (10000, 8800, 300));
        assert_eq!(s1_model, "gemini-4-neon");
        assert_eq!((s1_dur, s1_ttft), (4000, 1500));

        let retry_status: String = idx
            .query_row(
                "SELECT status FROM antigravity_model_usage WHERE id='sess-cleared:step:1:r1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(retry_status, "error");

        let s3_status: String = idx
            .query_row(
                "SELECT status FROM antigravity_model_usage WHERE id='sess-cleared:step:3'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(s3_status, "error");

        let (t_name, t_status, t_dur): (String, String, i64) = idx
            .query_row(
                "SELECT tool_name, status, duration_ms FROM antigravity_tool_usage WHERE id='sess-cleared:tool:2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((t_name.as_str(), t_status.as_str(), t_dur), ("read_file", "completed", 3000));

        drop(idx);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_live_states_handles_zero_lmt_nested_parent_and_filters_killed() {
        let dir = temp_dir("live-states");
        let conv_dir = dir.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let sum_path = dir.join("conversation_summaries.db");
        let index_path = dir.join("index.sqlite");

        // 创建新鲜的 .db 文件用于防僵死 stat 校验
        fs::write(conv_dir.join("sub-1.db"), b"x").unwrap();
        fs::write(conv_dir.join("sub-nested.db"), b"x").unwrap();
        fs::write(conv_dir.join("killed-sub.db"), b"x").unwrap();

        let sc = Connection::open(&sum_path).unwrap();
        sc.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                preview TEXT,
                workspace_uris TEXT,
                project_id TEXT,
                agent_name TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER,
                status TEXT,
                not_fully_idle INTEGER,
                killed INTEGER,
                last_modified_time TEXT
            );",
        )
        .unwrap();
        // 父对话 IDLE + not_fully_idle=1
        sc.execute(
            "INSERT INTO conversation_summaries VALUES
             ('root-1','Swarm','','[]','','','',0,'CASCADE_RUN_STATUS_IDLE',1,0,'2026-12-14 12:30:00+00:00'),
             ('sub-1','','','[]','','analyst-1','root-1',1,'CASCADE_RUN_STATUS_RUNNING',1,0,'0001-01-01 00:00:00+00:00'),
             ('sub-nested','','','[]','','helper-1','sub-1',2,'CASCADE_RUN_STATUS_RUNNING',1,0,'0001-01-01 00:00:00+00:00'),
             ('killed-sub','','','[]','','dead','root-1',1,'CASCADE_RUN_STATUS_RUNNING',1,1,'2026-12-14 12:31:00+00:00'),
             ('done-1','Done','','[]','','','',0,'CASCADE_RUN_STATUS_IDLE',0,0,'2026-12-14 12:31:00+00:00')",
            [],
        )
        .unwrap();
        drop(sc);

        let mut indexer = AntigravityIndexer::new(vec![dir.clone()], index_path);
        let snap = indexer.poll_live_states();
        assert!(snap.available);
        assert_eq!(snap.active.len(), 2);
        let sub1 = snap.active.iter().find(|s| s.session_id == "sub-1").unwrap();
        assert_eq!(sub1.root_session_id, "root-1");
        assert!(sub1.is_subagent);
        assert_eq!(sub1.agent.as_deref(), Some("analyst-1"));

        let nested = snap
            .active
            .iter()
            .find(|s| s.session_id == "sub-nested")
            .unwrap();
        // 2 级嵌套子智能体应正确追溯到顶层 root-1
        assert_eq!(nested.root_session_id, "root-1");
        assert!(nested.is_subagent);

        // 超过 30 分钟且无文件更新时应自动判定僵死过滤
        let future_now = now_ms() + MAX_LIVE_FILE_IDLE_MS + 60_000;
        indexer.live_last_checked = None;
        let stale_snap = indexer.poll_live_states_at(future_now);
        assert!(stale_snap.active.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_live_states_tracks_idle_background_tasks_without_lighting_subagent_wait() {
        let dir = temp_dir("live-bg-tasks");
        let conv_dir = dir.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let sum_path = dir.join("conversation_summaries.db");
        let index_path = dir.join("index.sqlite");

        for sid in [
            "bg-main",
            "bg-sub",
            "wait-subs",
            "killed-bg",
            "idle-clean",
            "bg-idle-flag-off",
            "empty-status",
        ] {
            fs::write(conv_dir.join(format!("{sid}.db")), b"x").unwrap();
        }

        // 构造精简 protobuf raw_summary（#21 not_fully_idle, #29 background_task_count, #30 has_running_subagents）
        let pb_bg1 = [pb_varint(21, 1), pb_varint(29, 1)].concat();
        let pb_bg2 = [pb_varint(21, 1), pb_varint(29, 2)].concat();
        let pb_subs_only = [pb_varint(21, 1), pb_varint(30, 1)].concat();
        let pb_no_bg = pb_varint(30, 1);

        let sc = Connection::open(&sum_path).unwrap();
        sc.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                preview TEXT,
                workspace_uris TEXT,
                project_id TEXT,
                agent_name TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER,
                status TEXT,
                not_fully_idle INTEGER,
                killed INTEGER,
                last_modified_time TEXT,
                raw_summary BLOB
            );",
        )
        .unwrap();

        let rows: Vec<(&str, &str, &str, i64, &str, i64, i64, Option<&[u8]>)> = vec![
            // 主对话结束 turn 等待后台命令（IDLE + nfi=1 + #29=1）→ 应识别为运行中
            ("bg-main", "", "", 0, "CASCADE_RUN_STATUS_IDLE", 1, 0, Some(pb_bg1.as_slice())),
            // 子智能体等待 2 个后台命令（IDLE + nfi=1 + #29=2）→ 应识别为子智能体运行中并追溯到 wait-subs
            ("bg-sub", "worker", "wait-subs", 1, "CASCADE_RUN_STATUS_IDLE", 1, 0, Some(pb_bg2.as_slice())),
            // 父对话仅等待子智能体（IDLE + nfi=1 + #30=1, #29=0）→ 不应作为主线程保留
            ("wait-subs", "", "", 0, "CASCADE_RUN_STATUS_IDLE", 1, 0, Some(pb_subs_only.as_slice())),
            // 已 killed 的后台命令会话 → 必须过滤
            ("killed-bg", "", "", 0, "CASCADE_RUN_STATUS_IDLE", 1, 1, Some(pb_bg1.as_slice())),
            // 完全空闲且无后台任务（nfi=0, #29=0）→ 不保留
            ("idle-clean", "", "", 0, "CASCADE_RUN_STATUS_IDLE", 0, 0, Some(pb_no_bg.as_slice())),
            // 实测 2026-12-25：后台命令运行期可为 IDLE + nfi=0 + #29=1 → 必须保留为后台命令
            ("bg-idle-flag-off", "", "", 0, "CASCADE_RUN_STATUS_IDLE", 0, 0, Some(pb_bg1.as_slice())),
            // Antigravity CLI 摘要库的空 status（无 raw_summary）→ 即使有新鲜 .db 也绝不当作运行中
            ("empty-status", "", "", 0, "", 0, 0, None),
        ];
        for (cid, agent, pid, depth, status, nfi, killed, raw) in rows {
            sc.execute(
                "INSERT INTO conversation_summaries VALUES (?1,'','','','',?2,?3,?4,?5,?6,?7,'2026-12-18 07:30:00+00:00',?8)",
                params![cid, agent, pid, depth, status, nfi, killed, raw],
            )
            .unwrap();
        }
        drop(sc);

        let mut indexer = AntigravityIndexer::new(vec![dir.clone()], index_path);
        let snap = indexer.poll_live_states();
        assert!(snap.available);
        assert_eq!(snap.active.len(), 3);

        let bg_main = snap.active.iter().find(|s| s.session_id == "bg-main").unwrap();
        assert_eq!(bg_main.root_session_id, "bg-main");
        assert!(!bg_main.is_subagent);
        assert_eq!(bg_main.background_task_count, 1);
        assert_eq!(bg_main.root_idx, 0);

        let bg_sub = snap.active.iter().find(|s| s.session_id == "bg-sub").unwrap();
        assert_eq!(bg_sub.root_session_id, "wait-subs");
        assert!(bg_sub.is_subagent);
        assert_eq!(bg_sub.agent.as_deref(), Some("worker"));
        assert_eq!(bg_sub.background_task_count, 2);

        let bg_no_nfi = snap
            .active
            .iter()
            .find(|s| s.session_id == "bg-idle-flag-off")
            .unwrap();
        assert!(!bg_no_nfi.is_subagent);
        assert_eq!(bg_no_nfi.background_task_count, 1);

        // wait-subs / killed-bg / idle-clean / empty-status 均不应出现在 active 中
        assert!(snap.active.iter().all(|s| s.session_id != "wait-subs"));
        assert!(snap.active.iter().all(|s| s.session_id != "killed-bg"));
        assert!(snap.active.iter().all(|s| s.session_id != "idle-clean"));
        assert!(snap.active.iter().all(|s| s.session_id != "empty-status"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_live_states_ignores_empty_status_and_scopes_freshness_per_root() {
        let dir = temp_dir("live-multi-root");
        let desktop = dir.join("antigravity");
        let cli = dir.join("antigravity-cli");
        fs::create_dir_all(desktop.join("conversations")).unwrap();
        fs::create_dir_all(cli.join("conversations")).unwrap();
        for sid in ["shared", "desktop-bg"] {
            fs::write(desktop.join("conversations").join(format!("{sid}.db")), b"x").unwrap();
        }

        let schema = "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT,
            preview TEXT,
            workspace_uris TEXT,
            project_id TEXT,
            agent_name TEXT,
            parent_conversation_id TEXT,
            nesting_depth INTEGER,
            status TEXT,
            not_fully_idle INTEGER,
            killed INTEGER,
            last_modified_time TEXT,
            raw_summary BLOB
        );";
        let insert = |sc: &Connection,
                      cid: &str,
                      status: &str,
                      nfi: i64,
                      raw: Option<&[u8]>| {
            sc.execute(
                "INSERT INTO conversation_summaries VALUES (?1,'','','','','','',0,?2,?3,0,'2026-12-25 10:32:00+00:00',?4)",
                params![cid, status, nfi, raw],
            )
            .unwrap();
        };

        let desktop_db = desktop.join("conversation_summaries.db");
        let sc = Connection::open(&desktop_db).unwrap();
        sc.execute_batch(schema).unwrap();
        insert(&sc, "shared", "CASCADE_RUN_STATUS_IDLE", 0, None);
        let pb_bg1 = pb_varint(29, 1);
        insert(
            &sc,
            "desktop-bg",
            "CASCADE_RUN_STATUS_IDLE",
            0,
            Some(pb_bg1.as_slice()),
        );
        drop(sc);

        let cli_db = cli.join("conversation_summaries.db");
        let sc = Connection::open(&cli_db).unwrap();
        sc.execute_batch(schema).unwrap();
        // CLI 摘要库空 status 的同 ID 行不得覆盖 desktop 的权威 IDLE
        insert(&sc, "shared", "", 0, None);
        // CLI 自己的一条 RUNNING 行（无会话 .db），但 CLI summaries 已过期 → 不应借 desktop 的 mtime 续命
        insert(&sc, "cli-running", "CASCADE_RUN_STATUS_RUNNING", 0, None);
        drop(sc);

        let stale = SystemTime::now() - Duration::from_secs(10 * 60);
        let cli_file = fs::OpenOptions::new().write(true).open(&cli_db).unwrap();
        cli_file.set_modified(stale).unwrap();
        drop(cli_file);

        let mut indexer = AntigravityIndexer::new(vec![desktop, cli], dir.join("index.sqlite"));
        let snap = indexer.poll_live_states();
        assert!(snap.available);
        assert_eq!(snap.active.len(), 1);
        assert_eq!(snap.active[0].session_id, "desktop-bg");
        assert_eq!(snap.active[0].background_task_count, 1);
        assert_eq!(snap.active[0].root_idx, 0);
        assert!(snap.active.iter().all(|s| s.session_id != "shared"));
        assert!(snap.active.iter().all(|s| s.session_id != "cli-running"));

        let _ = fs::remove_dir_all(&dir);
    }

    fn write_minimal_conv_db(path: &Path, step_specs: &[(i64, i64, u64, i64, i64, &str)]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let src = Connection::open(path).unwrap();
        src.execute_batch(
            "CREATE TABLE IF NOT EXISTS steps (
                idx INTEGER PRIMARY KEY,
                step_type INTEGER NOT NULL,
                status INTEGER NOT NULL,
                metadata BLOB,
                error_details BLOB,
                step_payload BLOB
             );
             CREATE TABLE IF NOT EXISTS gen_metadata (
                idx INTEGER PRIMARY KEY,
                data BLOB,
                size INTEGER DEFAULT 0
             );",
        )
        .unwrap();
        for &(idx, status, ts_sec, inp, out, resp_id) in step_specs {
            let meta = if inp > 0 || out > 0 {
                let usage = [
                    pb_varint(1, 1535),
                    pb_varint(2, inp as u64),
                    pb_varint(3, out as u64),
                    pb_varint(6, 24),
                    pb_bytes(11, resp_id.as_bytes()),
                ]
                .concat();
                [
                    pb_bytes(1, &pb_ts(ts_sec, 0)),
                    pb_bytes(8, &pb_ts(ts_sec + 2, 0)),
                    pb_bytes(9, &usage),
                    pb_varint(11, 1535),
                ]
                .concat()
            } else {
                [pb_bytes(1, &pb_ts(ts_sec, 0)), pb_varint(11, 1535)].concat()
            };
            src.execute(
                "INSERT OR REPLACE INTO steps VALUES(?1, ?2, ?3, ?4, NULL, NULL)",
                params![idx, STEP_PLANNER_RESPONSE as i64, status, meta],
            )
            .unwrap();
        }
    }

    #[test]
    fn scans_conversations_archive_recursively_and_resolves_duplicate_session_id() {
        let dir = temp_dir("archive-scan");
        let root = dir.join("antigravity");
        let conv_dir = root.join("conversations");
        let arch_dir = root.join("conversations_archive");
        let batch_dir = arch_dir.join("batch-2026-12-17");
        fs::create_dir_all(&batch_dir).unwrap();

        // 仅有 conversations_archive 时 has_any_root 也应为 true
        let index_path = dir.join("index.sqlite");
        let indexer_only_arch = AntigravityIndexer::new(vec![root.clone()], index_path.clone());
        assert!(indexer_only_arch.has_any_root());

        // 1) 批次目录与顶层归档目录均应被递归扫描，且读取 .last-catalog-index.json 兜底标题
        write_minimal_conv_db(
            &batch_dir.join("arch-batch.db"),
            &[(1, STATUS_DONE, 1_700_000_010, 100, 40, "resp-ab")],
        );
        write_minimal_conv_db(
            &arch_dir.join("arch-flat.db"),
            &[(1, STATUS_DONE, 1_700_000_020, 200, 60, "resp-af")],
        );
        // 归档库里残留最近时间戳的 STATUS_GENERATING 步骤不应被标为 running
        let recent_sec = (now_ms() / 1000).saturating_sub(15) as u64;
        write_minimal_conv_db(
            &batch_dir.join("arch-stale-gen.db"),
            &[(1, STATUS_GENERATING, recent_sec, 0, 0, "")],
        );
        fs::write(
            arch_dir.join(".last-catalog-index.json"),
            r#"{"schema":1,"entries":{"arch-batch":{"title":"归档批次会话","subagent":true,"parentId":"root-p","lastModifiedMs":1700000010000}}}"#,
        )
        .unwrap();

        // 2) 同 session_id 同时存在于 conversations/ 与 conversations_archive/：
        // 写入相同内容与 mtime 时，活跃库优先
        fs::create_dir_all(&conv_dir).unwrap();
        let dup_active = conv_dir.join("dup-sess.db");
        let dup_arch = batch_dir.join("dup-sess.db");
        write_minimal_conv_db(
            &dup_active,
            &[(1, STATUS_DONE, 1_700_000_030, 300, 90, "resp-dup-active")],
        );
        write_minimal_conv_db(
            &dup_arch,
            &[(1, STATUS_DONE, 1_700_000_030, 999, 99, "resp-dup-arch")],
        );
        // 对齐两文件 mtime 触发平局规则
        let active_mtime = fs::metadata(&dup_active).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&dup_arch)
            .unwrap()
            .set_modified(active_mtime)
            .unwrap();

        let mut indexer = AntigravityIndexer::new(vec![root.clone()], index_path.clone());
        indexer.min_interval = Duration::ZERO;
        let scanned = indexer.scan();
        let dup_choice = scanned.iter().find(|f| f.session_id == "dup-sess").unwrap();
        assert!(!dup_choice.is_archive, "mtime 相同时应优先选择活跃 conversations/ 版本");

        // 归档副本明显更新时，应以较新的归档副本为准
        let newer_time = active_mtime + Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(&dup_arch)
            .unwrap()
            .set_modified(newer_time)
            .unwrap();
        let scanned2 = indexer.scan();
        let dup_choice2 = scanned2.iter().find(|f| f.session_id == "dup-sess").unwrap();
        assert!(dup_choice2.is_archive, "mtime 更晚的归档副本应胜出");

        // 切回平局后做全量入库核验
        fs::File::options()
            .write(true)
            .open(&dup_arch)
            .unwrap()
            .set_modified(active_mtime)
            .unwrap();
        let stats = indexer.ensure_fresh(true).unwrap();
        assert_eq!(stats.files, 4);
        assert_eq!(stats.requests, 3, "arch-stale-gen 不应产出 running 行");

        let conn = Connection::open(&index_path).unwrap();
        let (title, parent): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT title, parent_id FROM antigravity_session WHERE id='arch-batch'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(title.as_deref(), Some("归档批次会话"));
        assert_eq!(parent.as_deref(), Some("root-p"));
        let dup_in: i64 = conn
            .query_row(
                "SELECT input_tokens FROM antigravity_model_usage WHERE session_id='dup-sess'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dup_in, 300, "平局时入库应采用活跃库版本");

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn relocation_updates_path_in_place_and_budget_break_never_deletes_history() {
        let dir = temp_dir("archive-relocate");
        let root = dir.join("antigravity");
        let conv_dir = root.join("conversations");
        let batch1 = root.join("conversations_archive").join("batch-1");
        let batch2 = root.join("conversations_archive").join("batch-2");
        fs::create_dir_all(&conv_dir).unwrap();
        fs::create_dir_all(&batch1).unwrap();
        fs::create_dir_all(&batch2).unwrap();

        let sum_path = root.join("conversation_summaries.db");
        {
            let sc = Connection::open(&sum_path).unwrap();
            sc.execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    preview TEXT,
                    workspace_uris TEXT,
                    project_id TEXT,
                    agent_name TEXT,
                    parent_conversation_id TEXT,
                    nesting_depth INTEGER,
                    last_modified_time TEXT
                 );
                 INSERT INTO conversation_summaries VALUES
                   ('s-move', '保留归档标题', '', '[\"file:///C:/work/proj\"]', '', '', 'parent-1', 1, '2026-12-18 07:00:00+00:00');",
            )
            .unwrap();
        }

        let move_active = conv_dir.join("s-move.db");
        let other_active = conv_dir.join("s-other.db");
        write_minimal_conv_db(
            &move_active,
            &[(1, STATUS_DONE, 1_700_000_010, 500, 120, "resp-m1")],
        );
        write_minimal_conv_db(
            &other_active,
            &[(1, STATUS_DONE, 1_700_000_020, 100, 20, "resp-o1")],
        );

        let index_path = dir.join("index.sqlite");
        let mut indexer = AntigravityIndexer::new(vec![root.clone()], index_path.clone());
        indexer.min_interval = Duration::ZERO;
        let st0 = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st0.files, 2);
        assert_eq!(st0.requests, 2);
        let ver0 = indexer.data_version();

        // 1) 纯归档搬迁（size/mtime 不变）：应原地更新 antigravity_files.path，0 重解析、不递增 data_version
        let move_b1 = batch1.join("s-move.db");
        fs::rename(&move_active, &move_b1).unwrap();
        let st1 = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st1.parsed_files, 0, "纯搬迁不应重解析大库");
        assert_eq!(st1.files, 2);
        assert_eq!(st1.requests, 2);
        assert_eq!(indexer.data_version(), ver0);

        // 2) 模拟归档移出 summaries + 文件内容变更（无法走纯搬迁快路径）+ 撞上预算提前 break
        {
            let sc = Connection::open(&sum_path).unwrap();
            sc.execute("DELETE FROM conversation_summaries WHERE conversation_id='s-move'", [])
                .unwrap();
        }
        let move_b2 = batch2.join("s-move.db");
        fs::rename(&move_b1, &move_b2).unwrap();
        write_minimal_conv_db(
            &move_b2,
            &[
                (1, STATUS_DONE, 1_700_000_010, 500, 120, "resp-m1"),
                (2, STATUS_DONE, 1_700_000_050, 700, 180, "resp-m2"),
            ],
        );
        // 让 s-other 也变脏且 mtime 严格更新，排在队列第 1 个，然后把预算设为 0 迫使解析完 s-other 后 break
        write_minimal_conv_db(
            &other_active,
            &[
                (1, STATUS_DONE, 1_700_000_020, 100, 20, "resp-o1"),
                (2, STATUS_DONE, 1_700_000_060, 150, 30, "resp-o2"),
            ],
        );
        let b2_mtime = fs::metadata(&move_b2).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&other_active)
            .unwrap()
            .set_modified(b2_mtime + Duration::from_secs(30))
            .unwrap();

        indexer.budget = Duration::ZERO;
        let st2 = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st2.parsed_files, 1, "预算截断后本轮只解析排在首位的 s-other");
        // 关键断言：即便 s-move 旧路径消失且新路径尚未在本轮解析，其历史用量绝不能被删除！
        let conn = Connection::open(&index_path).unwrap();
        let move_rows_mid: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM antigravity_model_usage WHERE session_id='s-move'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(move_rows_mid, 1, "预算截断期间不得误删 s-move 历史行");

        // 下一轮继续增量，应补齐 batch-2/s-move.db 的第 2 步，并完整保留先前来自 summaries 的标题/目录/父会话
        indexer.budget = Duration::from_secs(5);
        let st3 = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st3.parsed_files, 1);
        assert_eq!(st3.requests, 4);
        let (title, dir_str, parent): (Option<String>, String, Option<String>) = conn
            .query_row(
                "SELECT title, directory, parent_id FROM antigravity_session WHERE id='s-move'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title.as_deref(), Some("保留归档标题"));
        assert_eq!(dir_str, "C:\\work\\proj");
        assert_eq!(parent.as_deref(), Some("parent-1"));

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upstream_deleted_db_retains_historical_usage() {
        let dir = temp_dir("upstream-delete");
        let root = dir.join("antigravity");
        let conv_dir = root.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let db_path = conv_dir.join("s-vanish.db");
        write_minimal_conv_db(
            &db_path,
            &[(1, STATUS_DONE, 1_700_000_010, 888, 222, "resp-v1")],
        );

        let index_path = dir.join("index.sqlite");
        let mut indexer = AntigravityIndexer::new(vec![root.clone()], index_path.clone());
        indexer.min_interval = Duration::ZERO;
        let st0 = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st0.files, 1);
        assert_eq!(st0.requests, 1);

        fs::remove_file(&db_path).unwrap();
        let st1 = indexer.ensure_fresh(false).unwrap();
        assert_eq!(st1.files, 0, "已消失路径应从 antigravity_files 清理");
        assert_eq!(st1.sessions, 1, "历史会话必须保留");
        assert_eq!(st1.requests, 1, "历史用量必须保留");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_read_failure_does_not_advance_stamp() {
        let dir = temp_dir("summaries-read-fail");
        let root = dir.join("antigravity");
        fs::create_dir_all(root.join("conversations")).unwrap();
        // 非 SQLite 文件：元数据指纹存在，但读取摘要表必然失败。
        fs::write(root.join("conversation_summaries.db"), b"not a sqlite db").unwrap();
        let index_path = dir.join("index.sqlite");
        let mut indexer = AntigravityIndexer::new(vec![root], index_path.clone());
        indexer.min_interval = Duration::ZERO;
        let st = indexer.ensure_fresh(true).unwrap();
        assert_eq!(st.sessions, 0);

        let conn = Connection::open(&index_path).unwrap();
        let stamp: Option<String> = conn
            .query_row(
                "SELECT value FROM antigravity_meta WHERE key='summaries_stamp'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(stamp, None, "摘要库读取失败时不得消费 summaries_stamp");
        let _ = fs::remove_dir_all(&dir);
    }
}
#[cfg(test)]
mod tool_exit_status_tests {
    use super::*;

    fn pb_varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
        out
    }

    fn pb_bytes(field: u32, b: &[u8]) -> Vec<u8> {
        let mut out = pb_varint(((field as u64) << 3) | 2);
        out.extend(pb_varint(b.len() as u64));
        out.extend(b);
        out
    }

    fn wrap_result_text(text: &[u8]) -> Vec<u8> {
        let m2 = pb_bytes(1, text);
        let m140 = pb_bytes(2, &m2);
        pb_bytes(140, &m140)
    }

    #[test]
    fn wrapper_header_only_ignores_body_exit_text() {
        assert_eq!(
            ag_wrapper_exit_nonzero(b"Command exited with code 1.\nCommand output:\nProcess exited with code 0"),
            Some(true)
        );
        assert_eq!(
            ag_wrapper_exit_nonzero(b"Command exited with code 0.\nCommand output:\nCommand exited with code 1"),
            Some(false)
        );
        assert_eq!(
            ag_wrapper_exit_nonzero(b"Duration: 3.2s\nShowing lines 1-50 (total 500).\nCommand exited with code 127.\nCommand output:\nx"),
            Some(true)
        );
        assert_eq!(
            ag_wrapper_exit_nonzero(b"The tool's output was truncated due to being too long"),
            None
        );
        assert_eq!(ag_wrapper_exit_nonzero(b"Command exited with code -1"), Some(true));
        assert_eq!(ag_wrapper_exit_nonzero(b"Command exited with code abc"), None);
    }

    #[test]
    fn protobuf_path_140_2_1_handles_empty_and_multiple_entries() {
        let empty140 = pb_bytes(140, b"");
        let t1 = wrap_result_text(b"Command exited with code 0.\nCommand output:\nok");
        let t2 = wrap_result_text(b"Command exited with code 5.\nCommand output:\nfail");
        let mut payload = empty140;
        payload.extend(t1);
        payload.extend(t2);

        let texts = ag_run_command_result_texts(&payload);
        assert_eq!(texts.len(), 2);
        let found = texts.iter().filter_map(|t| ag_wrapper_exit_nonzero(t)).next();
        assert_eq!(found, Some(false));
    }
}
