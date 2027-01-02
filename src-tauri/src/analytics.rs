//! 高性能按源分区内存分析引擎。
//!
//! 将 8 个数据源（9 个表分区）的 `model_usage` 与 `tool_usage` 压缩成按 `started_at` 升序排列的
//! 定长内存数组常驻进程内（全量约 43 万请求 + 58 万工具 ≈ 50 MB）：
//! - 每个源独立维护版本号：哪几个源没变动，刷新时完全不读 SQLite、不重载该分区；
//! - 所有源都没变动且范围/价格未变时，常规刷新直接命中缓存快照，仅重算 30s 滑窗 `token_rate`（< 1 ms）；
//! - 需要重算时，二分定位 `[from, to]` 后**单遍扫描**一次算出全部 14 个面板（含逐请求峰谷/长上下文计价），
//!   替代原先 15 个 SQLite 连接 × 31 遍全表扫描（17.8 CPU 秒 → ~20–40 ms）。

use crate::delegations::{self, CrossAgentLink, DelegationSnapshot};
use crate::error::AppError;
use crate::pricing;
use crate::queries::is_benchmark_session_id;
use crate::sources::{SourceFilter, SourceId, SourceStatus};
use crate::types::*;
use chrono::{Datelike, Duration, Local, TimeZone, Timelike};
use rusqlite::{Connection, OpenFlags};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

pub const PART_COUNT: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum PartId {
    ZcodeLive = 0,
    ZcodeHistory = 1,
    Codex = 2,
    Dsh = 3,
    Claude = 4,
    Antigravity = 5,
    Hermes = 6,
    Mimo = 7,
    Others = 8,
}

impl PartId {
    pub const ALL: [PartId; PART_COUNT] = [
        PartId::ZcodeLive,
        PartId::ZcodeHistory,
        PartId::Codex,
        PartId::Dsh,
        PartId::Claude,
        PartId::Antigravity,
        PartId::Hermes,
        PartId::Mimo,
        PartId::Others,
    ];

    pub fn source(self) -> SourceId {
        match self {
            PartId::ZcodeLive | PartId::ZcodeHistory => SourceId::Zcode,
            PartId::Codex => SourceId::Codex,
            PartId::Dsh => SourceId::Dsh,
            PartId::Claude => SourceId::Claude,
            PartId::Antigravity => SourceId::Antigravity,
            PartId::Hermes => SourceId::Hermes,
            PartId::Mimo => SourceId::Mimo,
            PartId::Others => SourceId::Others,
        }
    }

    pub fn source_idx(self) -> usize {
        self.source().index()
    }
}

/// 任务栏快照并发的短桥接宽限期（毫秒）。
/// 仅覆盖「刚结束一次模型调用、尚无新在途/工具/权威活跃信号」的短暂间隙（用于吸收 Read/Edit 等短工具间隔），
/// 替代界面运行态的 25s L2 宽限期，避免对话结束后并发数拖尾十余个刷新周期。
pub const TASKBAR_CONCURRENCY_GRACE_MS: i64 = 4_000;

/// 任务栏快照纳入的原生对话分区：排除 ZCode 早期历史归档（无近窗口实时行）与外部调用 Others。
fn is_taskbar_metric_part(part_id: PartId, filter: SourceFilter) -> bool {
    matches!(
        part_id,
        PartId::ZcodeLive
            | PartId::Codex
            | PartId::Dsh
            | PartId::Claude
            | PartId::Antigravity
            | PartId::Hermes
            | PartId::Mimo
    ) && filter.includes(part_id.source())
}

/// 任务栏快照纳入统计的原生对话分区列表（供后台构造定向同步的版本号列表）。
pub fn taskbar_metric_part_ids(filter: SourceFilter) -> Vec<PartId> {
    PartId::ALL
        .into_iter()
        .filter(|id| is_taskbar_metric_part(*id, filter))
        .collect()
}

fn source_from_index(idx: usize) -> SourceId {
    SourceId::ALL
        .get(idx)
        .copied()
        .unwrap_or_else(|| panic!("source index out of range: {idx}"))
}

fn bench_live_source(target: &str) -> Option<(SourceId, &'static str)> {
    match target {
        "dsh" => Some((SourceId::Dsh, "dsh:")),
        "claude" => Some((SourceId::Claude, "cc:")),
        "zcode" => Some((SourceId::Zcode, "zc:")),
        "codex" => Some((SourceId::Codex, "cx:")),
        "antigravity" => Some((SourceId::Antigravity, "ag:")),
        // 豆包工作等无 proxy 的云槽位：让活跃 benchmark 在完整运行期内保持 strict 运行态；
        // 请求日志主表会跳过 Others 分区，外部调用页签单独消费 OthersBurst.running。
        "others" => Some((SourceId::Others, "ot:")),
        _ => None,
    }
}

const STATUS_COMPLETED: u8 = 0;
const STATUS_ERROR: u8 = 1;
const STATUS_CANCELLED: u8 = 2;
const STATUS_OTHER: u8 = 3;

const FLAG_HAS_SESSION: u8 = 1 << 0;
const FLAG_HAS_DURATION: u8 = 1 << 1;
const FLAG_HAS_TTFT: u8 = 1 << 2;
const FLAG_HAS_OUTPUT: u8 = 1 << 3;
const FLAG_RETRIED: u8 = 1 << 4;
const FLAG_CANCELLED_BY_USER: u8 = 1 << 5;
const FLAG_CTX_EXCEEDED: u8 = 1 << 6;

const TOOL_STATUS_OTHER: u8 = 0;
const TOOL_STATUS_ERROR: u8 = 1;
const TOOL_STATUS_CANCELLED: u8 = 2;

const NO_ERROR_IDX: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct CompactModelRow {
    started_at: i64,
    duration_ms: i64,
    ttft_ms: i64,
    input_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: i64,
    cache_read: i64,
    cache_write: i64,
    call_count: i32,
    raw_session_idx: u32,
    root_session_idx: u32,
    project_idx: u32,
    error_idx: u32,
    model_idx: u16,
    provider_idx: u16,
    agent_idx: u16,
    status: u8,
    flags: u8,
}

impl CompactModelRow {
    #[inline]
    fn has_session(&self) -> bool {
        (self.flags & FLAG_HAS_SESSION) != 0
    }
    #[inline]
    fn duration(&self) -> Option<i64> {
        if (self.flags & FLAG_HAS_DURATION) != 0 {
            Some(self.duration_ms)
        } else {
            None
        }
    }
    #[inline]
    fn ttft(&self) -> Option<i64> {
        if (self.flags & FLAG_HAS_TTFT) != 0 {
            Some(self.ttft_ms)
        } else {
            None
        }
    }
    #[inline]
    fn output_opt(&self) -> Option<i64> {
        if (self.flags & FLAG_HAS_OUTPUT) != 0 {
            Some(self.output_tokens)
        } else {
            None
        }
    }
    #[inline]
    fn retried(&self) -> bool {
        (self.flags & FLAG_RETRIED) != 0
    }
    #[inline]
    fn cancelled_by_user(&self) -> bool {
        (self.flags & FLAG_CANCELLED_BY_USER) != 0
    }
    #[inline]
    fn context_exceeded(&self) -> bool {
        (self.flags & FLAG_CTX_EXCEEDED) != 0
    }
}

#[derive(Clone, Copy)]
struct CompactToolRow {
    started_at: i64,
    duration_ms: i64,
    tool_name_idx: u16,
    status: u8,
    has_duration: bool,
}

#[derive(Clone, Copy)]
struct InFlightRow {
    started_at: i64,
    raw_session_idx: u32,
    root_session_idx: u32,
    model_idx: u16,
    provider_idx: u16,
    is_subagent: bool,
}

#[derive(Default)]
struct ThreadLiveAcc {
    output: f64,
    spans: Vec<(i64, i64)>,
}

struct LiveRateSummary {
    by_source_output: [f64; 8],
    global_spans: Vec<(i64, i64)>,
    global_busy_ms: i64,
    by_thread: HashMap<String, ThreadLiveAcc>,
}

/// 尚未结束的运行中工具调用（仅存 status='running'/'pending' 的极少数行，供请求日志运行态使用，绝不进入 token_rate）
#[derive(Clone, Copy)]
struct ActiveToolRow {
    started_at: i64,
    raw_session_idx: u32,
    root_session_idx: u32,
    tool_name_idx: u16,
    is_subagent: bool,
}

/// 真实工具报错轻量索引（仅存 status='error' 行，并在加载分区时预解析归属到的模型/供应商/代理/项目，
/// 供用量明细与请求日志报错数、按报错排序完全同口径对齐）
#[derive(Clone, Copy)]
struct ToolErrorRow {
    started_at: i64,
    raw_session_idx: u32,
    root_session_idx: u32,
    model_idx: u16,
    provider_idx: u16,
    agent_idx: u16,
    project_idx: u32,
    flags: u8,
}

const TOOL_ERR_HAS_ATTR: u8 = 1 << 0;
const TOOL_ERR_HAS_SESSION: u8 = 1 << 1;

#[derive(Clone)]
struct ErrorInfo {
    error_type: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
}

struct PartitionData {
    part_id: PartId,
    loaded_version: u64,
    models: Vec<String>,
    providers: Vec<String>,
    agents: Vec<Option<String>>,
    projects: Vec<String>,
    tool_names: Vec<String>,
    errors: Vec<ErrorInfo>,
    /// raw_session_idx -> 带前缀会话 id（如 "ag:xxx"），供实时运行态按子/主会话匹配
    raw_session_ids: Vec<String>,
    /// raw_session_idx -> 该会话最近非空 agent 名（如 "analyst-7"），供实时运行态展示
    raw_session_agents: Vec<Option<String>>,
    /// root_session_idx -> 带前缀根会话 id，供实时运行态汇总子智能体吞吐到主对话
    root_session_ids: Vec<String>,
    /// 带前缀根会话 id -> root_session_idx（供跨源父会话存在性 O(1) 守卫与会话键映射）
    root_session_index: HashMap<String, u32>,
    /// 带前缀子会话 id -> 顶层根 root_session_idx（供嵌套子智能体发起跨源委托时 O(1) 归并到顶层根）
    session_to_root_index: HashMap<String, u32>,
    rows: Vec<CompactModelRow>,
    /// 尚未落库的进行中请求（独立存放，专供 token_rate 在途估算与吐字吞吐，绝不污染历史统计）
    in_flight: Vec<InFlightRow>,
    /// 正在执行中的工具调用（独立存放，专供请求日志运行态感知，绝不污染 token_rate）
    active_tools: Vec<ActiveToolRow>,
    /// 真实报错的工具调用（按 started_at 升序，供请求日志按报错数列排序）
    error_tools: Vec<ToolErrorRow>,
    tools: Vec<CompactToolRow>,
}

impl PartitionData {
    fn empty(part_id: PartId) -> Self {
        PartitionData {
            part_id,
            loaded_version: 0,
            models: Vec::new(),
            providers: Vec::new(),
            agents: Vec::new(),
            projects: Vec::new(),
            tool_names: Vec::new(),
            errors: Vec::new(),
            raw_session_ids: Vec::new(),
            raw_session_agents: Vec::new(),
            root_session_ids: Vec::new(),
            root_session_index: HashMap::new(),
            session_to_root_index: HashMap::new(),
            rows: Vec::new(),
            in_flight: Vec::new(),
            active_tools: Vec::new(),
            error_tools: Vec::new(),
            tools: Vec::new(),
        }
    }

    #[inline]
    fn model_slice(&self, range: &Range) -> &[CompactModelRow] {
        if self.rows.is_empty() {
            return &[];
        }
        let lo = match range.from {
            Some(f) => self.rows.partition_point(|r| r.started_at < f),
            None => 0,
        };
        let hi = match range.to {
            Some(t) => self.rows.partition_point(|r| r.started_at <= t),
            None => self.rows.len(),
        };
        if lo >= hi {
            &[]
        } else {
            &self.rows[lo..hi]
        }
    }

    #[inline]
    fn tool_slice(&self, range: &Range) -> &[CompactToolRow] {
        if self.tools.is_empty() {
            return &[];
        }
        let lo = match range.from {
            Some(f) => self.tools.partition_point(|r| r.started_at < f),
            None => 0,
        };
        let hi = match range.to {
            Some(t) => self.tools.partition_point(|r| r.started_at <= t),
            None => self.tools.len(),
        };
        if lo >= hi {
            &[]
        } else {
            &self.tools[lo..hi]
        }
    }

    #[inline]
    fn error_tool_slice(&self, range: &Range) -> &[ToolErrorRow] {
        if self.error_tools.is_empty() {
            return &[];
        }
        let lo = match range.from {
            Some(f) => self.error_tools.partition_point(|r| r.started_at < f),
            None => 0,
        };
        let hi = match range.to {
            Some(t) => self.error_tools.partition_point(|r| r.started_at <= t),
            None => self.error_tools.len(),
        };
        if lo >= hi {
            &[]
        } else {
            &self.error_tools[lo..hi]
        }
    }
}

/// ZCode 实时与历史共用的会话表，保证两者 `root_session_idx` 在同一编号空间内，
/// 跨边界会话的 `COUNT(DISTINCT SESSION_KEY)` 去重与 SQLite `UNION ALL` 完全一致。
#[derive(Clone, Default)]
struct SessionTable {
    /// raw_id -> (parent_id, Option<directory>)
    by_id: HashMap<String, (Option<String>, Option<String>)>,
    /// 带前缀的 root/raw session id -> u32 编号
    root_ids: HashMap<String, u32>,
    raw_ids: HashMap<String, u32>,
    hash: u64,
}

impl SessionTable {
    fn resolve(
        &self,
        prefix: &str,
        raw_sid: &str,
        extra_roots: &mut HashMap<String, u32>,
        extra_raws: &mut HashMap<String, u32>,
    ) -> (bool, u32, u32, Option<&str>) {
        let base_root_len = self.root_ids.len() as u32;
        let base_raw_len = self.raw_ids.len() as u32;

        let raw_key = format!("{prefix}{raw_sid}");
        let raw_idx = if let Some(&id) = self.raw_ids.get(&raw_key) {
            id
        } else {
            let next = base_raw_len + extra_raws.len() as u32;
            *extra_raws.entry(raw_key).or_insert(next)
        };

        if let Some((parent_id, dir)) = self.by_id.get(raw_sid) {
            let root_key = match parent_id {
                Some(pid) => format!("{prefix}{pid}"),
                None => format!("{prefix}{raw_sid}"),
            };
            let root_idx = if let Some(&id) = self.root_ids.get(&root_key) {
                id
            } else {
                let next = base_root_len + extra_roots.len() as u32;
                *extra_roots.entry(root_key).or_insert(next)
            };
            let project_dir = match parent_id {
                Some(pid) => self
                    .by_id
                    .get(pid)
                    .and_then(|p| p.1.as_deref())
                    .or(dir.as_deref()),
                None => dir.as_deref(),
            };
            (true, raw_idx, root_idx, project_dir)
        } else {
            let root_key = format!("{prefix}{raw_sid}");
            let root_idx = if let Some(&id) = self.root_ids.get(&root_key) {
                id
            } else {
                let next = base_root_len + extra_roots.len() as u32;
                *extra_roots.entry(root_key).or_insert(next)
            };
            (false, raw_idx, root_idx, None)
        }
    }
}

/// 本地时区按 UTC 小时缓存：绝大多数小时内本地偏移与 `(年,月,日,时)` 恒定，
/// 43 万行循环内只需一次整数除法 + 表查，替代数十万次 Win32 `localtime` 系统调用；
/// 遇到夏令时跳变或半小时时区边界的小时自动回退精确 `chrono::Local`。
struct LocalTimeCache {
    hours: HashMap<i64, HourEntry>,
    days: Vec<DayMeta>,
    day_index: HashMap<(i32, u8, u8), u32>,
    months: Vec<String>,
    month_index: HashMap<(i32, u8), u16>,
    weeks: Vec<String>,
    week_index: HashMap<(i32, u8, u8), u16>,
    hour_buckets: Vec<String>,
    hour_bucket_index: HashMap<(i32, u8, u8, u8), u32>,
}

#[derive(Clone, Copy)]
enum HourEntry {
    Fast {
        offset_sec: i32,
        day_idx: u32,
        month_idx: u16,
        week_idx: u16,
        hour: u8,
        hour_bucket_idx: u32,
    },
    Fallback,
}

struct DayMeta {
    day_str: String,
    dow: i64,
    month_idx: u16,
    week_idx: u16,
}

#[derive(Clone, Copy)]
struct ResolvedTime {
    day_idx: u32,
    month_idx: u16,
    week_idx: u16,
    hour_bucket_idx: u32,
    hour: u8,
    minute_of_day: i64,
}

impl LocalTimeCache {
    fn new() -> Self {
        LocalTimeCache {
            hours: HashMap::with_capacity(4096),
            days: Vec::with_capacity(512),
            day_index: HashMap::with_capacity(512),
            months: Vec::with_capacity(32),
            month_index: HashMap::with_capacity(32),
            weeks: Vec::with_capacity(128),
            week_index: HashMap::with_capacity(128),
            hour_buckets: Vec::with_capacity(4096),
            hour_bucket_index: HashMap::with_capacity(4096),
        }
    }

    fn intern_day(&mut self, date: chrono::NaiveDate) -> (u32, u16, u16) {
        let y = date.year();
        let m = date.month() as u8;
        let d = date.day() as u8;
        if let Some(&idx) = self.day_index.get(&(y, m, d)) {
            let meta = &self.days[idx as usize];
            return (idx, meta.month_idx, meta.week_idx);
        }
        let month_idx = *self.month_index.entry((y, m)).or_insert_with(|| {
            let id = self.months.len() as u16;
            self.months.push(format!("{y:04}-{m:02}"));
            id
        });
        let offset = date.weekday().num_days_from_monday() as i64;
        let mon = date - Duration::days(offset);
        let mon_key = (mon.year(), mon.month() as u8, mon.day() as u8);
        let week_idx = *self.week_index.entry(mon_key).or_insert_with(|| {
            let id = self.weeks.len() as u16;
            self.weeks
                .push(format!("W{:04}-{:02}-{:02}", mon_key.0, mon_key.1, mon_key.2));
            id
        });
        let day_idx = self.days.len() as u32;
        self.days.push(DayMeta {
            day_str: format!("{y:04}-{m:02}-{d:02}"),
            dow: date.weekday().num_days_from_sunday() as i64,
            month_idx,
            week_idx,
        });
        self.day_index.insert((y, m, d), day_idx);
        (day_idx, month_idx, week_idx)
    }

    fn intern_hour_bucket(&mut self, date: chrono::NaiveDate, hour: u8) -> u32 {
        let key = (date.year(), date.month() as u8, date.day() as u8, hour);
        if let Some(&idx) = self.hour_bucket_index.get(&key) {
            return idx;
        }
        let idx = self.hour_buckets.len() as u32;
        self.hour_buckets.push(format!(
            "{:04}-{:02}-{:02}T{:02}:00:00",
            key.0, key.1, key.2, key.3
        ));
        self.hour_bucket_index.insert(key, idx);
        idx
    }

    #[inline]
    fn resolve(&mut self, started_at_ms: i64) -> ResolvedTime {
        let secs = started_at_ms / 1000;
        let utc_hour = secs.div_euclid(3600);
        let entry = if let Some(&e) = self.hours.get(&utc_hour) {
            e
        } else {
            let computed = self.compute_hour(utc_hour);
            self.hours.insert(utc_hour, computed);
            computed
        };
        match entry {
            HourEntry::Fast {
                offset_sec,
                day_idx,
                month_idx,
                week_idx,
                hour,
                hour_bucket_idx,
            } => {
                let minute_of_day = (secs + offset_sec as i64).rem_euclid(86_400) / 60;
                ResolvedTime {
                    day_idx,
                    month_idx,
                    week_idx,
                    hour_bucket_idx,
                    hour,
                    minute_of_day,
                }
            }
            HourEntry::Fallback => self.resolve_exact(started_at_ms),
        }
    }

    fn compute_hour(&mut self, utc_hour: i64) -> HourEntry {
        let start_s = utc_hour * 3600;
        let end_s = start_s + 3599;
        let (Some(dt0), Some(dt1)) = (
            Local.timestamp_opt(start_s, 0).single(),
            Local.timestamp_opt(end_s, 0).single(),
        ) else {
            return HourEntry::Fallback;
        };
        let off0 = dt0.offset().local_minus_utc();
        let off1 = dt1.offset().local_minus_utc();
        if off0 != off1 || dt0.date_naive() != dt1.date_naive() || dt0.hour() != dt1.hour() {
            return HourEntry::Fallback;
        }
        let date = dt0.date_naive();
        let hour = dt0.hour() as u8;
        let (day_idx, month_idx, week_idx) = self.intern_day(date);
        let hour_bucket_idx = self.intern_hour_bucket(date, hour);
        HourEntry::Fast {
            offset_sec: off0,
            day_idx,
            month_idx,
            week_idx,
            hour,
            hour_bucket_idx,
        }
    }

    fn resolve_exact(&mut self, started_at_ms: i64) -> ResolvedTime {
        let secs = started_at_ms / 1000;
        let dt = Local
            .timestamp_opt(secs, 0)
            .single()
            .unwrap_or_else(Local::now);
        let date = dt.date_naive();
        let hour = dt.hour() as u8;
        let (day_idx, month_idx, week_idx) = self.intern_day(date);
        let hour_bucket_idx = self.intern_hour_bucket(date, hour);
        let minute_of_day = dt.hour() as i64 * 60 + dt.minute() as i64;
        ResolvedTime {
            day_idx,
            month_idx,
            week_idx,
            hour_bucket_idx,
            hour,
            minute_of_day,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DashboardCacheKey {
    versions: [u64; PART_COUNT],
    delegation_version: u64,
    filter: SourceFilter,
    data_scope: DataScope,
    range: Range,
    pricing_stamp: Option<(SystemTime, u64)>,
    provider_names_hash: u64,
    /// 开放上界（range.to == None）依赖当前自然日/小时补桶；跨日或跨小时自动失效
    open_clock_key: i64,
}

struct CachedDashboard {
    key: DashboardCacheKey,
    payload: DashboardPayload,
}

pub struct AnalyticsEngine {
    partitions: [PartitionData; PART_COUNT],
    /// 当前分区快照对应的数据范围（all / benchmark / native）；切换范围时强制重载分区
    loaded_scope: DataScope,
    zcode_sessions: SessionTable,
    zcode_history_sess_hash: u64,
    time_cache: LocalTimeCache,
    last_dashboard: Option<CachedDashboard>,
    /// Antigravity 权威运行态轻量内存快照（由 conversation_summaries.db 0.5ms 直读，不触发分区重载）
    ag_live: crate::antigravity::AgLiveSnapshot,
    /// Hermes 租约运行态只读快照（state.db + WAL 指纹不变时零 SQLite 打开，不触发分区重载）
    hm_live: crate::hermes::HermesLiveSnapshot,
    /// ZCode 权威子智能体运行态快照（workflow 运行节点 + 未完成 assistant 消息）
    zc_live: crate::zcode_live::ZcodeLiveSnapshot,
    /// AI Bench 进行中槽位快照（由活跃 proxy 推导，不依赖 summary.json）
    bench_live: crate::bench::BenchLiveSnapshot,
    /// 跨源多 Agent 委托拓扑只读快照（变更时零分区重载）
    delegations: Arc<DelegationSnapshot>,
    /// DSH 实时流式到达吞吐快照（由 AppState 运行期注入；Arc 只读共享）
    dsh_stream: Option<std::sync::Arc<crate::dsh_live_stream::DshStreamSnapshot>>,
    /// 请求日志实时速度 live_tps 的采样窗口（秒），与顶栏当前生效窗口保持一致
    live_window_sec: i64,
    /// 请求日志默认排序用：根会话进入运行态的时刻（root -> (since, last_seen)）。
    /// 运行中会话按进入运行态先后稳定排列，避免每来一条请求就把对话顺序打乱；离开运行态 90s 后清除。
    live_since: HashMap<String, (i64, i64)>,
}

impl AnalyticsEngine {
    pub fn new() -> Self {
        AnalyticsEngine {
            partitions: [
                PartitionData::empty(PartId::ZcodeLive),
                PartitionData::empty(PartId::ZcodeHistory),
                PartitionData::empty(PartId::Codex),
                PartitionData::empty(PartId::Dsh),
                PartitionData::empty(PartId::Claude),
                PartitionData::empty(PartId::Antigravity),
                PartitionData::empty(PartId::Hermes),
                PartitionData::empty(PartId::Mimo),
                PartitionData::empty(PartId::Others),
            ],
            loaded_scope: DataScope::All,
            zcode_sessions: SessionTable::default(),
            zcode_history_sess_hash: 0,
            time_cache: LocalTimeCache::new(),
            last_dashboard: None,
            ag_live: crate::antigravity::AgLiveSnapshot::default(),
            hm_live: crate::hermes::HermesLiveSnapshot::default(),
            zc_live: crate::zcode_live::ZcodeLiveSnapshot::default(),
            bench_live: crate::bench::BenchLiveSnapshot::default(),
            delegations: Arc::new(DelegationSnapshot::default()),
            live_since: HashMap::new(),
            dsh_stream: None,
            live_window_sec: 30,
        }
    }

    /// 注入 DSH 实时流式吞吐快照并同步实时窗口秒数（纯内存指针替换，零分区重载、零磁盘 I/O）。
    pub fn set_dsh_stream(
        &mut self,
        snap: Option<std::sync::Arc<crate::dsh_live_stream::DshStreamSnapshot>>,
        live_window_sec: i64,
    ) {
        self.dsh_stream = snap;
        self.live_window_sec = live_window_sec.clamp(1, 86_400);
    }

    /// 只更新 DSH 流式快照、不改变当前生效的实时窗口秒数（供请求日志/运行态辅助命令使用，与顶栏窗口对齐）。
    pub fn set_dsh_stream_snapshot_only(
        &mut self,
        snap: Option<std::sync::Arc<crate::dsh_live_stream::DshStreamSnapshot>>,
    ) {
        self.dsh_stream = snap;
    }

    /// 注入最新的跨源多 Agent 委托拓扑快照（纯内存指针替换，零磁盘写、零分区重载）。
    pub fn set_delegations(&mut self, snap: Arc<DelegationSnapshot>) {
        self.delegations = snap;
    }

    /// 将跨源委托中的候选父会话键（可能是顶层根，也可能是子智能体会话 ID）解析为
    /// `(顶层根会话键, 可选的分区全局 u64 会话键)`。
    /// 优先沿已加载分区的子→根映射上溯，未入库时再借助 `ag_live` 权威运行态快照兜底。
    fn resolve_parent_root(
        &self,
        parent_source: &str,
        candidate_key: &str,
        ag_live_to_root: Option<&HashMap<String, String>>,
    ) -> Option<(String, Option<u64>)> {
        let target_parts: &[PartId] = match parent_source {
            "zcode" => &[PartId::ZcodeLive, PartId::ZcodeHistory],
            "codex" => &[PartId::Codex],
            "dsh" => &[PartId::Dsh],
            "claude" => &[PartId::Claude],
            "antigravity" => &[PartId::Antigravity],
            "hermes" => &[PartId::Hermes],
            "mimo" => &[PartId::Mimo],
            "others" => &[PartId::Others],
            _ => return None,
        };
        // 1. 先查子→顶层根映射：兼容多层嵌套中间节点（既是下层 parent_id 又是上层子会话）
        for &pid in target_parts {
            let part = &self.partitions[pid as usize];
            if let Some(&ridx) = part.session_to_root_index.get(candidate_key) {
                if let Some(root_key) = part.root_session_ids.get(ridx as usize) {
                    if !root_key.is_empty() {
                        return Some((
                            root_key.clone(),
                            Some(((pid.source_idx() as u64) << 32) | (ridx as u64)),
                        ));
                    }
                }
            }
        }
        // 2. 再查根会话表（常规顶层根 O(1) 命中）
        for &pid in target_parts {
            let part = &self.partitions[pid as usize];
            if let Some(&ridx) = part.root_session_index.get(candidate_key) {
                return Some((
                    candidate_key.to_string(),
                    Some(((pid.source_idx() as u64) << 32) | (ridx as u64)),
                ));
            }
        }
        // 3. Antigravity 刚启动尚未入库的新会话/子智能体：借 `ag_live` 权威快照把子会话映射到顶层根
        if parent_source == "antigravity" {
            if let Some(live_map) = ag_live_to_root {
                if let Some(live_root) = live_map.get(candidate_key) {
                    let part = &self.partitions[PartId::Antigravity as usize];
                    let sess_u64 = part
                        .session_to_root_index
                        .get(live_root)
                        .or_else(|| part.root_session_index.get(live_root))
                        .map(|&ridx| ((PartId::Antigravity.source_idx() as u64) << 32) | (ridx as u64));
                    return Some((live_root.clone(), sess_u64));
                }
            }
        }
        None
    }

    /// 按带前缀父会话键（顶层根或子会话）查询其顶层根在对应源分区中的全局唯一 `u64` 会话键（父会话存在性守卫）。
    fn lookup_parent_sess_key(&self, parent_source: &str, parent_root_key: &str) -> Option<u64> {
        self.resolve_parent_root(parent_source, parent_root_key, None)
            .and_then(|(_, sess_key)| sess_key)
    }

    /// 仅在 `SourceFilter::All` 下将已登记且父会话存在的跨源子会话解析为 `(委托记录, 顶层父根会话键)`。
    fn resolve_cross_root<'a>(
        &'a self,
        filter: SourceFilter,
        raw_sid: &str,
        own_root_sid: &str,
        ag_live_to_root: Option<&HashMap<String, String>>,
    ) -> Option<(&'a CrossAgentLink, String)> {
        if filter != SourceFilter::All || self.delegations.is_empty() {
            return None;
        }
        let link = self
            .delegations
            .get_by_child(raw_sid)
            .or_else(|| self.delegations.get_by_child(own_root_sid))?;
        let (resolved_root, _) =
            self.resolve_parent_root(&link.parent_source, &link.parent_root_key, ag_live_to_root)?;
        Some((link, resolved_root))
    }

    /// 注入最新的 Antigravity 权威运行态快照（纯内存覆盖，零磁盘写、零分区重载）。
    pub fn set_ag_live(&mut self, snap: crate::antigravity::AgLiveSnapshot) {
        self.ag_live = snap;
    }

    /// 注入最新的 Hermes 租约运行态快照（纯内存覆盖，零磁盘写、零分区重载）。
    pub fn set_hm_live(&mut self, snap: crate::hermes::HermesLiveSnapshot) {
        self.hm_live = snap;
    }

    /// 注入最新的 ZCode 权威子智能体运行态快照（纯内存覆盖，零磁盘写、零分区重载）。
    pub fn set_zc_live(&mut self, snap: crate::zcode_live::ZcodeLiveSnapshot) {
        self.zc_live = snap;
    }

    /// 注入最新的 AI Bench 进行中槽位快照（纯内存覆盖，零磁盘写、零分区重载）。
    pub fn set_bench_live(&mut self, snap: crate::bench::BenchLiveSnapshot) {
        self.bench_live = snap;
    }

    /// 仅重载版本号发生变化的分区；未变化的源零 SQLite 读取。
    /// 冷启动时多分区并发从紧凑索引库加载。
    pub fn sync_partitions(
        &mut self,
        index_path: &Path,
        versions: [u64; PART_COUNT],
        scope: DataScope,
    ) -> Result<(), AppError> {
        let scope_changed = self.loaded_scope != scope;
        let mut dirty = [false; PART_COUNT];
        for id in PartId::ALL {
            let i = id as usize;
            if scope_changed || self.partitions[i].loaded_version != versions[i] {
                dirty[i] = true;
            }
        }
        if !dirty.iter().any(|&d| d) {
            return Ok(());
        }
        self.loaded_scope = scope;

        // 若数据范围切换或任一 ZCode 分区变脏，先刷一次 ZCode 共享会话表（~1.5ms）。
        // 共享表变化时必须同时重载 ZcodeLive 与 ZcodeHistory，避免仅 bench 会话变化时两个分区编号错位。
        if scope_changed
            || dirty[PartId::ZcodeLive as usize]
            || dirty[PartId::ZcodeHistory as usize]
        {
            let conn = open_index_ro(index_path)?;
            let new_sess = load_session_table(&conn, "zcode_live_session", "zc:", scope, Some("zcode"))?;
            let sess_changed = new_sess.hash != self.zcode_history_sess_hash;
            self.zcode_sessions = new_sess;
            if sess_changed {
                dirty[PartId::ZcodeLive as usize] = true;
                dirty[PartId::ZcodeHistory as usize] = true;
            }
        }

        let dirty_ids: Vec<PartId> = PartId::ALL
            .into_iter()
            .filter(|id| dirty[*id as usize])
            .collect();

        let zc_sess_ref = &self.zcode_sessions;
        let loaded: Vec<Result<PartitionData, AppError>> = if dirty_ids.len() == 1 {
            let id = dirty_ids[0];
            vec![load_partition(index_path, id, versions[id as usize], zc_sess_ref, scope)]
        } else {
            std::thread::scope(|s| {
                let handles: Vec<_> = dirty_ids
                    .iter()
                    .map(|&id| {
                        let ver = versions[id as usize];
                        s.spawn(move || load_partition(index_path, id, ver, zc_sess_ref, scope))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .map_err(|_| AppError::Task("分区加载线程异常退出".to_string()))?
                    })
                    .collect()
            })
        };

        for res in loaded {
            let part = res?;
            let idx = part.part_id as usize;
            if part.part_id == PartId::ZcodeHistory {
                self.zcode_history_sess_hash = self.zcode_sessions.hash;
            }
            self.partitions[idx] = part;
        }
        // 数据变动后旧的仪表盘缓存自动因 versions 不等而失效
        Ok(())
    }

    /// 任务栏快照专用定向分区同步：只重载给定原生对话分区中版本号变化的项。
    /// - 绝不改变 `loaded_scope`（不会因后台刷新触发全分区按新作用域重载）；
    /// - 绝不加载未列出的分区（Others / ZcodeHistory / 非筛选源 / 未变化分区零 SQLite 读取）；
    /// - 由调用方只传入原生索引器版本号，不混入 Bench 版本，因此 Bench 写入不会触发本同步重载。
    pub fn sync_taskbar_partitions(
        &mut self,
        index_path: &Path,
        versions: &[(PartId, u64)],
    ) -> Result<(), AppError> {
        let scope = self.loaded_scope;
        let dirty_ids: Vec<PartId> = versions
            .iter()
            .filter(|(id, ver)| {
                is_taskbar_metric_part(*id, SourceFilter::All)
                    && self.partitions[*id as usize].loaded_version != *ver
            })
            .map(|(id, _)| *id)
            .collect();
        if dirty_ids.is_empty() {
            return Ok(());
        }

        if dirty_ids.contains(&PartId::ZcodeLive) {
            let conn = open_index_ro(index_path)?;
            self.zcode_sessions =
                load_session_table(&conn, "zcode_live_session", "zc:", scope, Some("zcode"))?;
        }

        let zc_sess_ref = &self.zcode_sessions;
        let ver_of = |id: PartId| -> u64 {
            versions
                .iter()
                .find(|(pid, _)| *pid == id)
                .map(|(_, v)| *v)
                .unwrap_or(0)
        };
        let loaded: Vec<Result<PartitionData, AppError>> = if dirty_ids.len() == 1 {
            let id = dirty_ids[0];
            vec![load_partition(index_path, id, ver_of(id), zc_sess_ref, scope)]
        } else {
            std::thread::scope(|s| {
                let handles: Vec<_> = dirty_ids
                    .iter()
                    .map(|&id| {
                        let ver = ver_of(id);
                        s.spawn(move || load_partition(index_path, id, ver, zc_sess_ref, scope))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .map_err(|_| AppError::Task("分区加载线程异常退出".to_string()))?
                    })
                    .collect()
            })
        };

        for res in loaded {
            let part = res?;
            let idx = part.part_id as usize;
            self.partitions[idx] = part;
        }
        Ok(())
    }

    /// 任务栏快照指标：返回 `(实时 Token 速度 tok/s, 当前并发活跃线程数)`。
    /// - `rate`：与顶栏 `liveTokensPerSec` 同一「窗口归属输出 ÷ 含在途忙碌墙钟并集」公式，
    ///   但只统计所选原生对话源、排除 Bench 评测与外部调用分区；
    /// - `concurrency`：当前活跃对话线程数（主对话 + 子智能体去重计数，整数），严格运行信号即时计入，
    ///   L2 宽限只保留 `TASKBAR_CONCURRENCY_GRACE_MS` 短桥接，与窗口平均并行倍率完全解耦。
    pub fn compute_taskbar_metrics(
        &self,
        filter: SourceFilter,
        window_sec: i64,
        now: i64,
    ) -> (f64, i64) {
        let rate = self.compute_taskbar_live_rate(filter, window_sec, now);
        let concurrency =
            self.count_taskbar_active_threads(filter, now, TASKBAR_CONCURRENCY_GRACE_MS);
        (rate, concurrency)
    }

    fn compute_taskbar_live_rate(&self, filter: SourceFilter, window_sec: i64, now: i64) -> f64 {
        const MAX_INFLIGHT_MS: i64 = 600_000;
        const AG_AUTH_IDLE_RACE_MS: i64 = 5_000;
        let window_sec = window_sec.clamp(1, 86_400);
        let window_from = now - window_sec * 1000;
        let lower = window_from - 600_000;

        let ag_auth_available =
            filter.includes(SourceId::Antigravity) && self.ag_live.available;
        let ag_auth_ids: HashSet<String> = if ag_auth_available {
            self.ag_live
                .active
                .iter()
                .map(|s| format!("ag:{}", s.session_id))
                .collect()
        } else {
            HashSet::new()
        };

        let mut output_total = 0.0f64;
        let mut global_spans: Vec<(i64, i64)> = Vec::new();

        for part in &self.partitions {
            if !is_taskbar_metric_part(part.part_id, filter) {
                continue;
            }
            let hi = part.rows.partition_point(|r| r.started_at < now);

            let mut dsh_steps: Vec<(u32, &crate::dsh_live_stream::DshStreamStepSnap)> = Vec::new();
            let mut dsh_covered: HashSet<(u32, i64)> = HashSet::new();
            if part.part_id == PartId::Dsh {
                if let Some(snap) = &self.dsh_stream {
                    let mut raw_map: HashMap<&str, u32> = HashMap::with_capacity(part.raw_session_ids.len());
                    for (i, sid) in part.raw_session_ids.iter().enumerate() {
                        raw_map.insert(sid.as_str(), i as u32);
                    }
                    for step in &snap.steps {
                        let full_id = format!("dsh:{}", step.session_id);
                        if let Some(&ridx) = raw_map.get(full_id.as_str()) {
                            dsh_covered.insert((ridx, step.start_ms));
                            dsh_steps.push((ridx, step));
                        }
                    }
                }
            }

            // A. 已完成原生行：解码段摊分（越界旧行先做窗口裁剪，避免无谓字符串查找）
            let lo = part.rows.partition_point(|r| r.started_at < lower);
            for r in &part.rows[lo..hi] {
                if r.status != STATUS_COMPLETED || r.call_count != 1 {
                    continue;
                }
                let duration = r.duration().unwrap_or(0);
                let start = r.started_at;
                let end = start + duration;
                if end <= window_from {
                    continue;
                }
                if part.part_id == PartId::Dsh
                    && dsh_covered.contains(&(r.raw_session_idx, r.started_at))
                {
                    continue;
                }
                if let Some(raw_sid) = part.raw_session_ids.get(r.raw_session_idx as usize) {
                    if is_benchmark_session_id(raw_sid) {
                        continue;
                    }
                }
                let ttft = r.ttft().unwrap_or(0);
                if ttft > 0 && duration > ttft {
                    let ov = overlap_ms(start + ttft, end, window_from, now);
                    if ov > 0 {
                        output_total += r.output_tokens as f64 * (ov as f64 / (duration - ttft) as f64);
                    }
                } else if duration > 0 {
                    let ov = overlap_ms(start, end, window_from, now);
                    if ov > 0 {
                        output_total += r.output_tokens as f64 * (ov as f64 / duration as f64);
                    }
                } else if start >= window_from && start < now {
                    output_total += r.output_tokens as f64;
                }
                let bs = start.max(window_from);
                let be = end.min(now);
                if be > bs {
                    global_spans.push((bs, be));
                }
            }

            // B. DSH tracker 覆盖步骤：按真实到达桶计算窗口内输出，区间按真实 [start, end] 计活跃
            for (_ridx, step) in &dsh_steps {
                let start = step.start_ms;
                let end = step
                    .end_ms
                    .unwrap_or(now)
                    .min(now)
                    .min(start.saturating_add(600_000));
                if end <= window_from || start >= now {
                    continue;
                }
                let b_lo = step
                    .buckets
                    .partition_point(|&(b, _)| b + crate::dsh_live_stream::BUCKET_MS <= window_from);
                for &(b, t) in &step.buckets[b_lo..] {
                    if b >= now {
                        break;
                    }
                    let ov = overlap_ms(b, b + crate::dsh_live_stream::BUCKET_MS, window_from, now);
                    if ov > 0 {
                        output_total += t * (ov as f64 / crate::dsh_live_stream::BUCKET_MS as f64);
                    }
                }
                let bs = start.max(window_from);
                let be = end.min(now);
                if be > bs {
                    global_spans.push((bs, be));
                }
            }

            // C. 在途未落库行：补活跃区间（不加盲猜分子）；Bench 在途与 AG 已 IDLE 残留行不计入
            for inf in &part.in_flight {
                if inf.started_at <= 0
                    || inf.started_at >= now
                    || now - inf.started_at > MAX_INFLIGHT_MS
                {
                    continue;
                }
                let Some(raw_sid) = part.raw_session_ids.get(inf.raw_session_idx as usize) else {
                    continue;
                };
                if raw_sid.is_empty() || is_benchmark_session_id(raw_sid) {
                    continue;
                }
                if part.part_id == PartId::Antigravity
                    && ag_auth_available
                    && !ag_auth_ids.contains(raw_sid)
                    && now - inf.started_at > AG_AUTH_IDLE_RACE_MS
                {
                    continue;
                }
                let lo_after = part.rows[..hi].partition_point(|r| r.started_at <= inf.started_at);
                let superseded = part.rows[lo_after..hi]
                    .iter()
                    .any(|r| r.raw_session_idx == inf.raw_session_idx);
                if superseded {
                    continue;
                }
                if part.part_id == PartId::Dsh
                    && dsh_covered.contains(&(inf.raw_session_idx, inf.started_at))
                {
                    continue;
                }
                let bs = inf.started_at.max(window_from);
                if now > bs {
                    global_spans.push((bs, now));
                }
            }
        }

        let active_ms = union_span_ms(&mut global_spans);
        if active_ms > 0 {
            let rate = output_total / (active_ms as f64 / 1000.0);
            if rate.is_finite() && rate > 0.0 {
                return rate;
            }
        }
        0.0
    }

    /// 当前活跃对话线程计数（主对话 + 子智能体按会话去重），与界面 `totalActiveThreads` 同结构：
    /// 严格信号（在途模型 `generating`、运行中工具 `tool`、AG/Hermes/ZCode 权威活跃 `thinking/tool`）直接计入；
    /// 其余刚完成模型调用的线程仅保留 `grace_ms` 短宽限（界面传 25_000，任务栏传 4_000）。
    pub fn count_taskbar_active_threads(
        &self,
        filter: SourceFilter,
        now: i64,
        grace_ms: i64,
    ) -> i64 {
        const MAX_INFLIGHT_MS: i64 = 10 * 60 * 1000;
        const MAX_ACTIVE_TOOL_MS: i64 = 15 * 60 * 1000;
        const AG_AUTH_IDLE_RACE_MS: i64 = 5 * 1000;

        let ag_auth_available =
            filter.includes(SourceId::Antigravity) && self.ag_live.available;
        let zc_auth_available =
            filter.includes(SourceId::Zcode) && self.zc_live.available;
        let ag_auth_ids: HashSet<String> = if ag_auth_available {
            self.ag_live
                .active
                .iter()
                .map(|s| format!("ag:{}", s.session_id))
                .collect()
        } else {
            HashSet::new()
        };

        let mut threads: HashSet<String> = HashSet::new();

        // Step A: 有效吐字在途（generating）
        for part in &self.partitions {
            if !is_taskbar_metric_part(part.part_id, filter) || part.in_flight.is_empty() {
                continue;
            }
            let hi_now = part.rows.partition_point(|r| r.started_at < now);
            for inf in &part.in_flight {
                if inf.started_at <= 0
                    || inf.started_at >= now
                    || now - inf.started_at > MAX_INFLIGHT_MS
                {
                    continue;
                }
                let Some(raw_sid) = part.raw_session_ids.get(inf.raw_session_idx as usize) else {
                    continue;
                };
                if raw_sid.is_empty() || is_benchmark_session_id(raw_sid) {
                    continue;
                }
                if part.part_id == PartId::Antigravity && ag_auth_available {
                    if !ag_auth_ids.contains(raw_sid)
                        && now - inf.started_at > AG_AUTH_IDLE_RACE_MS
                    {
                        continue;
                    }
                }
                let lo_after = part.rows[..hi_now].partition_point(|r| r.started_at <= inf.started_at);
                let superseded = part.rows[lo_after..hi_now]
                    .iter()
                    .any(|r| r.raw_session_idx == inf.raw_session_idx);
                if superseded {
                    continue;
                }
                threads.insert(raw_sid.clone());
            }
        }

        // Step B: 运行中工具执行态（tool，跑工具超过宽限期也不会掉）
        for part in &self.partitions {
            if !is_taskbar_metric_part(part.part_id, filter) || part.active_tools.is_empty() {
                continue;
            }
            let hi_now = part.rows.partition_point(|r| r.started_at <= now);
            for tool in &part.active_tools {
                if tool.started_at <= 0
                    || tool.started_at > now
                    || now - tool.started_at > MAX_ACTIVE_TOOL_MS
                {
                    continue;
                }
                let Some(raw_sid) = part.raw_session_ids.get(tool.raw_session_idx as usize) else {
                    continue;
                };
                if raw_sid.is_empty() || is_benchmark_session_id(raw_sid) {
                    continue;
                }
                if part.part_id == PartId::Antigravity
                    && ag_auth_available
                    && !ag_auth_ids.contains(raw_sid)
                {
                    continue;
                }
                let lo_after = part.rows[..hi_now]
                    .partition_point(|r| r.started_at <= tool.started_at.saturating_add(1_500));
                let superseded = part.rows[lo_after..hi_now]
                    .iter()
                    .any(|r| r.raw_session_idx == tool.raw_session_idx);
                if superseded {
                    continue;
                }
                threads.insert(raw_sid.clone());
            }
        }

        // Step C: Antigravity 权威活跃运行态
        if ag_auth_available {
            for s in &self.ag_live.active {
                if !s.session_id.is_empty() {
                    threads.insert(format!("ag:{}", s.session_id));
                }
            }
        }

        // Step C2: Hermes 租约权威运行态（不受 L2 宽限影响）
        if filter.includes(SourceId::Hermes) && self.hm_live.available {
            for s in &self.hm_live.active {
                if s.lease_expires_at_ms <= now || s.phase_started_at_ms <= 0 {
                    continue;
                }
                if now.saturating_sub(s.phase_started_at_ms) > MAX_ACTIVE_TOOL_MS || s.session_id.is_empty() {
                    continue;
                }
                threads.insert(format!("hm:{}", s.session_id));
            }
        }

        // Step C3: ZCode 权威运行态（workflow 运行节点 + 主/子未完成 assistant 消息）
        if zc_auth_available {
            for s in self
                .zc_live
                .workflow_active
                .iter()
                .chain(self.zc_live.inflight_threads.iter())
            {
                if s.session_id.is_empty() || s.root_session_id.is_empty() {
                    continue;
                }
                threads.insert(format!("zc:{}", s.session_id));
            }
        }

        // Step D: 短桥接宽限期（仅覆盖尚无严格信号的线程；已在集合中的会话重复插入自动去重）
        if grace_ms <= 0 {
            return threads.len() as i64;
        }
        let grace_floor = now - grace_ms;
        let scan_floor = now - MAX_INFLIGHT_MS;
        for part in &self.partitions {
            if !is_taskbar_metric_part(part.part_id, filter) || part.rows.is_empty() {
                continue;
            }
            if part.part_id == PartId::Antigravity && ag_auth_available {
                continue;
            }
            if part.part_id == PartId::Hermes {
                continue;
            }
            let lo = part.rows.partition_point(|r| r.started_at < scan_floor);
            let hi = part.rows.partition_point(|r| r.started_at <= now);
            for r in &part.rows[lo..hi] {
                if r.status != STATUS_COMPLETED || r.call_count != 1 || !r.has_session() {
                    continue;
                }
                let end = r.started_at + r.duration().unwrap_or(0);
                if end < grace_floor || end > now {
                    continue;
                }
                let (Some(root_sid), Some(raw_sid)) = (
                    part.root_session_ids.get(r.root_session_idx as usize),
                    part.raw_session_ids.get(r.raw_session_idx as usize),
                ) else {
                    continue;
                };
                if is_benchmark_session_id(raw_sid) {
                    continue;
                }
                let is_sub = raw_sid != root_sid;
                if part.part_id == PartId::ZcodeLive && is_sub && zc_auth_available {
                    continue;
                }
                threads.insert(raw_sid.clone());
            }
        }

        threads.len() as i64
    }

    pub fn query_dashboard(
        &mut self,
        versions: [u64; PART_COUNT],
        range: &Range,
        filter: SourceFilter,
        data_scope: DataScope,
        pricing_path: &Path,
        provider_names: &HashMap<String, String>,
        rate_window_sec: Option<i64>,
        rate_now: i64,
        sources: Vec<SourceStatus>,
        capabilities: Vec<String>,
    ) -> DashboardPayload {
        if let Some(w) = rate_window_sec {
            self.live_window_sec = w.clamp(1, 86_400);
        }
        let pricing_stamp = pricing::file_stamp(pricing_path);
        let provider_names_hash = hash_provider_names(provider_names);
        let open_clock_key = if range.to.is_some() {
            0
        } else {
            // 开放上界按本地小时键控：跨越小时/零点自动重算补桶
            let dt = Local
                .timestamp_millis_opt(rate_now)
                .single()
                .unwrap_or_else(Local::now);
            (dt.year() as i64) * 100_000 + (dt.ordinal() as i64) * 100 + (dt.hour() as i64)
        };

        let key = DashboardCacheKey {
            versions,
            delegation_version: self.delegations.version,
            filter,
            data_scope,
            range: *range,
            pricing_stamp,
            provider_names_hash,
            open_clock_key,
        };

        if let Some(cached) = &self.last_dashboard {
            if cached.key == key {
                let mut payload = cached.payload.clone();
                payload.token_rate = rate_window_sec
                    .map(|w| self.compute_token_rate(filter, w.clamp(1, 86_400), rate_now));
                payload.live_summary = Some(self.query_live_sessions(filter, rate_now));
                payload.sources = sources;
                payload.capabilities = capabilities;
                return payload;
            }
        }

        let cfg = pricing::load(pricing_path);
        let payload = self.compute_dashboard_full(
            range,
            filter,
            &cfg,
            provider_names,
            rate_window_sec,
            rate_now,
            sources.clone(),
            capabilities.clone(),
        );
        self.last_dashboard = Some(CachedDashboard {
            key,
            payload: payload.clone(),
        });
        payload
    }

    fn earliest_timestamp(&self, filter: SourceFilter) -> Option<i64> {
        self.partitions
            .iter()
            .filter(|p| filter.includes(p.part_id.source()))
            .filter_map(|p| p.rows.first().map(|r| r.started_at))
            .min()
    }

    /// 核心单遍聚合：同时产出 DashboardPayload 的全部 14 项统计。
    #[allow(clippy::too_many_arguments)]
    fn compute_dashboard_full(
        &mut self,
        range: &Range,
        filter: SourceFilter,
        cfg: &PricingConfig,
        provider_names: &HashMap<String, String>,
        rate_window_sec: Option<i64>,
        rate_now: i64,
        sources: Vec<SourceStatus>,
        capabilities: Vec<String>,
    ) -> DashboardPayload {
        let earliest = if range.from.is_some() {
            None
        } else {
            self.earliest_timestamp(filter)
        };
        let buckets = resolve_buckets(range, earliest, None);
        let rate = cfg.usd_cny_rate;

        // ---- 全局聚合器 ----
        let mut sum_requests = 0i64;
        let mut sum_sessions: HashSet<u64> = HashSet::new();
        let mut collab_parent_keys: HashSet<u64> = HashSet::new();
        let mut collab_offloaded_requests = 0i64;
        let mut collab_offloaded_tokens = 0i64;
        let mut sum_input = 0i64;
        let mut sum_output = 0i64;
        let mut sum_reasoning = 0i64;
        let mut sum_cache_read = 0i64;
        let mut sum_cache_create = 0i64;
        let mut sum_speed_dur = 0i64;
        let mut sum_speed_out = 0i64;
        let mut sum_decode_dur = 0i64;
        let mut sum_decode_out = 0i64;
        let mut sum_cost = 0.0f64;
        let mut sum_cost_cny_usd = 0.0f64;
        let mut sum_savings = 0.0f64;
        let mut sum_savings_usd = 0.0f64;
        let mut sum_savings_cny_usd = 0.0f64;
        let mut unpriced_models: BTreeSet<String> = BTreeSet::new();

        // source_totals（未筛选，8 个源）
        let mut src_totals = [(0i64, 0i64, 0i64); 8]; // (input, output, requests)

        // trend (默认粒度：Hour 或 Day)
        let mut trend_map: HashMap<u32, TrendBucketAcc> = HashMap::new();
        // monthly_trend (始终按月)
        let mut month_map: HashMap<u16, MonthBucketAcc> = HashMap::new();
        // model_trend: (bucket_idx, model_name) -> SeriesAcc
        let mut model_trend_map: HashMap<u32, HashMap<String, SeriesAcc>> = HashMap::new();
        // provider_trend: (bucket_idx, provider_id) -> SeriesAcc
        let mut provider_trend_map: HashMap<u32, HashMap<String, SeriesAcc>> = HashMap::new();
        // 流速分母：按「桶 × 来源」汇总活跃墙钟并集段（跨分区 ZcodeLive/ZcodeHistory 在收尾时合并）
        let mut trend_source_flow: HashMap<(u32, usize), Vec<(i64, i64)>> = HashMap::new();
        let mut month_source_flow: HashMap<(u16, usize), Vec<(i64, i64)>> = HashMap::new();

        // models: (src_idx, model_id) -> ModelAcc
        let mut model_map: HashMap<(usize, String), ModelAcc> = HashMap::new();
        let mut model_err_map: HashMap<(usize, String), i64> = HashMap::new();

        // agents: (src_idx, Option<agent>) -> AgentAcc
        let mut agent_map: HashMap<(usize, Option<String>), AgentAcc> = HashMap::new();
        let mut agent_err_map: HashMap<(usize, String), i64> = HashMap::new();

        // projects: dir -> ProjectAcc
        let mut project_map: HashMap<String, ProjectAcc> = HashMap::new();
        let mut project_err_map: HashMap<String, i64> = HashMap::new();
        let mut proj_model_map: HashMap<String, BTreeMap<String, i64>> = HashMap::new();

        // providers: (src_idx, provider_id) -> ProviderAcc & (src_idx, provider_id, model_id) -> ProvModelAcc
        let mut provider_map: HashMap<(usize, String), ProviderAcc> = HashMap::new();
        let mut prov_model_map: HashMap<(usize, String, String), ProvModelAcc> = HashMap::new();
        let mut prov_err_map: HashMap<(usize, String), i64> = HashMap::new();
        let mut pm_err_map: HashMap<(usize, String, String), i64> = HashMap::new();

        // errors
        #[derive(Default)]
        struct ErrGroupAcc {
            count: i64,
            sample_message: Option<String>,
            sources: BTreeSet<String>,
            models: BTreeSet<String>,
            last_seen_at: Option<i64>,
        }
        let mut err_total = 0i64;
        let mut err_completed = 0i64;
        let mut err_error = 0i64;
        let mut err_cancelled = 0i64;
        let mut err_cancelled_by_user = 0i64;
        let mut err_retried = 0i64;
        let mut err_ctx_exceeded = 0i64;
        let mut err_groups: HashMap<(Option<String>, Option<String>), ErrGroupAcc> =
            HashMap::new();

        // latency: (src_idx, model_id) -> LatAcc
        let mut latency_map: HashMap<(usize, String), LatAcc> = HashMap::new();

        // activity heatmap: (day_idx, hour) -> ([tokens; 8], total)
        let mut heat_map: HashMap<(u32, u8), (i64, [i64; 8])> = HashMap::new();

        // tools: (src_idx, tool_name) -> ToolAcc
        let mut tool_map: HashMap<(usize, String), ToolAcc> = HashMap::new();

        let use_hour_grain = buckets.grain == TrendGranularity::Hour;

        for part_idx in 0..PART_COUNT {
            let part = &self.partitions[part_idx];
            let src_id = part.part_id.source();
            let src_idx = part.part_id.source_idx();
            let included = filter.includes(src_id);

            let rows = part.model_slice(range);
            let error_tools = part.error_tool_slice(range);
            if rows.is_empty()
                && (!included || (part.tool_slice(range).is_empty() && error_tools.is_empty()))
            {
                continue;
            }

            // 未选中的来源只需要累加侧栏的 source_totals（极快紧循环）
            if !included {
                let st = &mut src_totals[src_idx];
                for r in rows {
                    if r.status == STATUS_COMPLETED && r.has_session() {
                        st.0 += r.input_tokens;
                        st.1 += r.output_tokens;
                        st.2 += r.call_count as i64;
                    }
                }
                continue;
            }

            // 1. 工具统计（仅扫描选中源的时间切片）
            let tools = part.tool_slice(range);
            if !tools.is_empty() {
                let mut local_tools: Vec<ToolAcc> = vec![ToolAcc::default(); part.tool_names.len()];
                for t in tools {
                    let acc = &mut local_tools[t.tool_name_idx as usize];
                    acc.calls += 1;
                    if t.status == TOOL_STATUS_ERROR {
                        acc.errors += 1;
                    } else if t.status == TOOL_STATUS_CANCELLED {
                        acc.cancelled += 1;
                    }
                    if t.has_duration {
                        acc.dur_sum += t.duration_ms;
                        acc.dur_cnt += 1;
                        acc.max_ms = Some(acc.max_ms.map_or(t.duration_ms, |m| m.max(t.duration_ms)));
                    }
                }
                for (ti, acc) in local_tools.into_iter().enumerate() {
                    if acc.calls > 0 {
                        let entry = tool_map
                            .entry((src_idx, part.tool_names[ti].clone()))
                            .or_default();
                        entry.merge(&acc);
                    }
                }
            }

            if rows.is_empty() && error_tools.is_empty() {
                continue;
            }

            // 2. 为本分区预编译每个模型的定价（20–50 项，热循环内零字符串查找）
            let compiled_prices: Vec<CompiledPrice> = part
                .models
                .iter()
                .map(|m| CompiledPrice::compile(cfg, m))
                .collect();

            // 分区级稠密累加器（避免 43 万次 HashMap<String> 查找）
            let n_models = part.models.len();
            let n_provs = part.providers.len();
            let n_agents = part.agents.len();
            let n_projs = part.projects.len();

            let mut local_models: Vec<ModelAcc> = vec![ModelAcc::default(); n_models];
            let mut local_model_errs: Vec<i64> = vec![0; n_models];
            let mut local_agents: Vec<AgentAcc> = vec![AgentAcc::default(); n_agents];
            let mut local_agent_errs: Vec<i64> = vec![0; n_agents];
            let mut local_projs: Vec<ProjectAcc> = vec![ProjectAcc::default(); n_projs];
            let mut local_proj_errs: Vec<i64> = vec![0; n_projs];
            let mut local_proj_models: HashMap<(u32, u16), i64> = HashMap::new();
            let mut local_provs: Vec<ProviderAcc> = vec![ProviderAcc::default(); n_provs];
            let mut local_prov_errs: Vec<i64> = vec![0; n_provs];
            let mut local_pms: HashMap<(u16, u16), ProvModelAcc> = HashMap::new();
            let mut local_pm_errs: HashMap<(u16, u16), i64> = HashMap::new();
            let mut local_lat: Vec<LatAcc> = vec![LatAcc::default(); n_models];
            let mut local_model_trend: HashMap<(u32, u16), SeriesAcc> = HashMap::new();
            let mut local_prov_trend: HashMap<(u32, u16), SeriesAcc> = HashMap::new();
            let mut local_source_flow: HashMap<u32, Vec<(i64, i64)>> = HashMap::new();
            let mut local_month_flow: HashMap<u16, Vec<(i64, i64)>> = HashMap::new();

            let src_key_hi = (src_idx as u64) << 32;
            // 仅「全部」视图且存在跨源关联时，为当前分区预计算 root_session_idx -> 父会话 u64 键（热循环 O(1) 零分配）
            let cross_parent_by_root: Vec<Option<u64>> =
                if filter == SourceFilter::All && !self.delegations.is_empty() {
                    part.root_session_ids
                        .iter()
                        .map(|rid| {
                            let link = self.delegations.get_by_child(rid)?;
                            self.lookup_parent_sess_key(&link.parent_source, &link.parent_root_key)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
            let st_ref = &mut src_totals[src_idx];

            for r in rows {
                let calls = r.call_count as i64;
                let has_sess = r.has_session();
                let rt = self.time_cache.resolve(r.started_at);
                let bucket_idx = if use_hour_grain {
                    rt.hour_bucket_idx
                } else {
                    rt.day_idx
                };

                // --- 活跃热力图（含所有状态、不要求 has_session）---
                let row_total_tokens = r.input_tokens + r.output_tokens;
                let hcell = heat_map.entry((rt.day_idx, rt.hour)).or_insert((0, [0; 8]));
                hcell.0 += row_total_tokens;
                hcell.1[src_idx] += row_total_tokens;

                // --- 错误分析（含所有状态、不要求 has_session）---
                err_total += calls;
                match r.status {
                    STATUS_COMPLETED => err_completed += calls,
                    STATUS_ERROR => {
                        err_error += calls;
                        local_model_errs[r.model_idx as usize] += calls;
                        local_agent_errs[r.agent_idx as usize] += calls;
                        local_prov_errs[r.provider_idx as usize] += calls;
                        *local_pm_errs.entry((r.provider_idx, r.model_idx)).or_insert(0) += calls;
                        if has_sess {
                            local_proj_errs[r.project_idx as usize] += calls;
                        }
                    }
                    STATUS_CANCELLED => err_cancelled += calls,
                    _ => {}
                }
                if r.cancelled_by_user() {
                    err_cancelled_by_user += 1;
                }
                if r.retried() {
                    err_retried += 1;
                }
                if r.context_exceeded() {
                    err_ctx_exceeded += 1;
                }
                if (r.status == STATUS_ERROR || r.status == STATUS_CANCELLED)
                    && r.error_idx != NO_ERROR_IDX
                {
                    let info = &part.errors[r.error_idx as usize];
                    let g = err_groups
                        .entry((info.error_type.clone(), info.error_code.clone()))
                        .or_default();
                    g.count += calls;
                    g.sources.insert(src_id.as_str().to_string());
                    g.models.insert(part.models[r.model_idx as usize].clone());
                    g.last_seen_at = Some(match g.last_seen_at {
                        Some(cur) => cur.max(r.started_at),
                        None => r.started_at,
                    });
                    if let Some(msg) = &info.error_message {
                        match &mut g.sample_message {
                            Some(cur) => {
                                if msg > cur {
                                    *cur = msg.clone();
                                }
                            }
                            None => g.sample_message = Some(msg.clone()),
                        }
                    }
                }

                if r.status != STATUS_COMPLETED {
                    continue;
                }

                // --- 逐请求计价（只算一遍！）---
                let mp = &compiled_prices[r.model_idx as usize];
                let rc = mp.eval(
                    rt.minute_of_day,
                    r.input_tokens,
                    r.output_tokens,
                    r.cache_read,
                    r.cache_write,
                    calls,
                );
                if !rc.priced {
                    unpriced_models.insert(part.models[r.model_idx as usize].clone());
                }
                sum_cost += rc.cost;
                sum_savings += rc.saving;
                if rc.priced {
                    if rc.is_cny {
                        sum_cost_cny_usd += rc.cost;
                        sum_savings_cny_usd += rc.saving;
                    } else {
                        sum_savings_usd += rc.saving;
                    }
                }

                // 费用按维度累计（与 cost_rows(..., join_session=false) 一致）
                let tb = trend_map.entry(bucket_idx).or_default();
                tb.cost += rc.cost;
                tb.source_cost[src_idx] += rc.cost;

                let mb = month_map.entry(rt.month_idx).or_default();
                mb.cost += rc.cost;
                mb.source_cost[src_idx] += rc.cost;

                local_model_trend
                    .entry((bucket_idx, r.model_idx))
                    .or_default()
                    .cost += rc.cost;
                local_prov_trend
                    .entry((bucket_idx, r.provider_idx))
                    .or_default()
                    .cost += rc.cost;
                local_models[r.model_idx as usize].cost += rc.cost;
                local_pms
                    .entry((r.provider_idx, r.model_idx))
                    .or_default()
                    .cost += rc.cost;

                // --- 延迟统计（completed && call_count == 1，不要求 has_session）---
                if r.call_count == 1 {
                    let la = &mut local_lat[r.model_idx as usize];
                    la.seen = true;
                    let dur_opt = r.duration();
                    let ttft_opt = r.ttft();
                    let out_opt = r.output_opt();
                    if let Some(d) = dur_opt {
                        la.durations.push(d);
                        if let Some(o) = out_opt {
                            la.output_sum += o;
                            la.duration_sum += d;
                        }
                    }
                    if let Some(t) = ttft_opt {
                        la.ttfts.push(t);
                    }
                    if let Some(decode_ms) = decode_ms_of(dur_opt, ttft_opt, r.output_tokens) {
                        if let Some(o) = out_opt {
                            la.decode_output_sum += o;
                            la.decode_duration_sum += decode_ms;
                        }
                    }
                }

                if !has_sess {
                    continue;
                }

                // --- 其余全部指标（completed && has_session，与 FROM_CLAUSE 一致）---
                let sess_key = src_key_hi | (r.root_session_idx as u64);
                let cross_parent_key = cross_parent_by_root
                    .get(r.root_session_idx as usize)
                    .copied()
                    .flatten();
                let effective_sess_key = cross_parent_key.unwrap_or(sess_key);
                if let Some(pkey) = cross_parent_key {
                    collab_parent_keys.insert(pkey);
                    collab_offloaded_requests += calls;
                    collab_offloaded_tokens += row_total_tokens;
                }
                let (sp_dur, sp_out) = match r.duration() {
                    Some(d) if d > 0 => (d, r.output_tokens),
                    _ => (0, 0),
                };
                if sp_dur > 0 {
                    let end = r.started_at.saturating_add(sp_dur);
                    push_flow_interval(
                        local_source_flow.entry(bucket_idx).or_default(),
                        r.started_at,
                        end,
                    );
                    push_flow_interval(
                        local_month_flow.entry(rt.month_idx).or_default(),
                        r.started_at,
                        end,
                    );
                }
                // 严格对齐 SQL DECODE_SUMS 门禁
                let (dec_dur, dec_out) = match (r.duration(), r.ttft()) {
                    (Some(d), Some(t)) if d > t && d - t >= r.output_tokens => {
                        (d - t, r.output_tokens)
                    }
                    _ => (0, 0),
                };
                let ttft_opt = r.ttft();
                let prompt_tok = r.input_tokens + r.cache_write.max(0);

                // source_totals
                st_ref.0 += r.input_tokens;
                st_ref.1 += r.output_tokens;
                st_ref.2 += calls;

                if let Some(t) = ttft_opt {
                    tb.source_ttft_sum[src_idx] += t;
                    tb.source_ttft_cnt[src_idx] += 1;
                }
                tb.source_cache_read[src_idx] += r.cache_read;
                tb.source_prompt_tokens[src_idx] += prompt_tok;

                // summary（全部视图下跨源子会话归并计入父根会话，防会话数虚高；账本流量仍严格按源独立）
                sum_requests += calls;
                sum_sessions.insert(effective_sess_key);
                sum_input += r.input_tokens;
                sum_output += r.output_tokens;
                sum_reasoning += r.reasoning_tokens;
                sum_cache_read += r.cache_read;
                sum_cache_create += r.cache_write;
                sum_speed_dur += sp_dur;
                sum_speed_out += sp_out;
                sum_decode_dur += dec_dur;
                sum_decode_out += dec_out;

                // trend
                tb.input += r.input_tokens;
                tb.output += r.output_tokens;
                tb.cache_read += r.cache_read;
                tb.cache_create += r.cache_write;
                tb.speed_out += sp_out;
                tb.speed_dur += sp_dur;
                tb.decode_out += dec_out;
                tb.decode_dur += dec_dur;
                tb.source_seen[src_idx] = true;
                tb.source_tokens[src_idx] += row_total_tokens;
                tb.source_speed_out[src_idx] += sp_out;
                tb.source_speed_dur[src_idx] += sp_dur;
                tb.source_decode_out[src_idx] += dec_out;
                tb.source_decode_dur[src_idx] += dec_dur;

                // monthly_trend
                mb.requests += calls;
                mb.input += r.input_tokens;
                mb.output += r.output_tokens;
                mb.cache_read += r.cache_read;
                mb.cache_create += r.cache_write;
                mb.speed_out += sp_out;
                mb.speed_dur += sp_dur;
                mb.decode_out += dec_out;
                mb.decode_dur += dec_dur;
                mb.source_seen[src_idx] = true;
                mb.source_tokens[src_idx] += row_total_tokens;
                mb.source_speed_out[src_idx] += sp_out;
                mb.source_speed_dur[src_idx] += sp_dur;
                mb.source_decode_out[src_idx] += dec_out;
                mb.source_decode_dur[src_idx] += dec_dur;
                if let Some(t) = ttft_opt {
                    mb.source_ttft_sum[src_idx] += t;
                    mb.source_ttft_cnt[src_idx] += 1;
                }
                mb.source_cache_read[src_idx] += r.cache_read;
                mb.source_prompt_tokens[src_idx] += prompt_tok;

                // model_trend
                let mt = local_model_trend.entry((bucket_idx, r.model_idx)).or_default();
                mt.has_session_row = true;
                mt.tokens += row_total_tokens;
                mt.speed_out += sp_out;
                mt.speed_dur += sp_dur;
                if sp_dur > 0 {
                    push_flow_interval(
                        &mut mt.flow_segs,
                        r.started_at,
                        r.started_at.saturating_add(sp_dur),
                    );
                }
                mt.decode_out += dec_out;
                mt.decode_dur += dec_dur;
                if let Some(t) = ttft_opt {
                    mt.ttft_sum += t;
                    mt.ttft_cnt += 1;
                }
                mt.cache_read += r.cache_read;
                mt.prompt_tokens += prompt_tok;

                // provider_trend
                let pt = local_prov_trend
                    .entry((bucket_idx, r.provider_idx))
                    .or_default();
                pt.has_session_row = true;
                pt.tokens += row_total_tokens;
                pt.speed_out += sp_out;
                pt.speed_dur += sp_dur;
                if sp_dur > 0 {
                    push_flow_interval(
                        &mut pt.flow_segs,
                        r.started_at,
                        r.started_at.saturating_add(sp_dur),
                    );
                }
                pt.decode_out += dec_out;
                pt.decode_dur += dec_dur;
                if let Some(t) = ttft_opt {
                    pt.ttft_sum += t;
                    pt.ttft_cnt += 1;
                }
                pt.cache_read += r.cache_read;
                pt.prompt_tokens += prompt_tok;

                // models
                let ma = &mut local_models[r.model_idx as usize];
                ma.requests += calls;
                ma.sessions.insert(r.root_session_idx);
                ma.input += r.input_tokens;
                ma.output += r.output_tokens;
                ma.cache_read += r.cache_read;
                ma.cache_create += r.cache_write;
                ma.speed_dur += sp_dur;
                ma.speed_out += sp_out;
                ma.decode_dur += dec_dur;
                ma.decode_out += dec_out;
                if let Some(t) = ttft_opt {
                    ma.ttft_sum += t;
                    ma.ttft_cnt += 1;
                }

                // agents
                let aa = &mut local_agents[r.agent_idx as usize];
                aa.requests += calls;
                aa.sessions.insert(r.root_session_idx);
                aa.input += r.input_tokens;
                aa.output += r.output_tokens;
                aa.cache_read += r.cache_read;
                aa.cache_create += r.cache_write;
                aa.speed_dur += sp_dur;
                aa.speed_out += sp_out;
                aa.decode_dur += dec_dur;
                aa.decode_out += dec_out;
                if let Some(t) = ttft_opt {
                    aa.ttft_sum += t;
                    aa.ttft_cnt += 1;
                }

                // projects（cost_rows(..., PROJECT_DIR, join_session=true) 同样仅计 has_sess）
                let pa = &mut local_projs[r.project_idx as usize];
                pa.requests += calls;
                pa.sessions.insert(effective_sess_key);
                pa.input += r.input_tokens;
                pa.output += r.output_tokens;
                pa.cache_read += r.cache_read;
                pa.cache_create += r.cache_write;
                pa.speed_dur += sp_dur;
                pa.speed_out += sp_out;
                pa.decode_dur += dec_dur;
                pa.decode_out += dec_out;
                if let Some(t) = ttft_opt {
                    pa.ttft_sum += t;
                    pa.ttft_cnt += 1;
                }
                pa.cost_total += rc.cost;
                if rc.priced && rc.is_cny {
                    pa.cost_cny_usd += rc.cost;
                }
                pa.by_source[src_idx] += row_total_tokens;
                if row_total_tokens > 0 {
                    *local_proj_models
                        .entry((r.project_idx, r.model_idx))
                        .or_insert(0) += row_total_tokens;
                }

                // providers
                let pra = &mut local_provs[r.provider_idx as usize];
                pra.requests += calls;
                pra.sessions.insert(r.root_session_idx);
                pra.input += r.input_tokens;
                pra.output += r.output_tokens;
                pra.cache_read += r.cache_read;
                pra.cache_create += r.cache_write;
                pra.speed_dur += sp_dur;
                pra.speed_out += sp_out;
                pra.decode_dur += dec_dur;
                pra.decode_out += dec_out;
                if let Some(t) = ttft_opt {
                    pra.ttft_sum += t;
                    pra.ttft_cnt += 1;
                }

                // provider × model
                let pma = local_pms.entry((r.provider_idx, r.model_idx)).or_default();
                pma.requests += calls;
                pma.sessions.insert(r.root_session_idx);
                pma.input += r.input_tokens;
                pma.output += r.output_tokens;
                pma.cache_read += r.cache_read;
                pma.cache_create += r.cache_write;
                pma.speed_dur += sp_dur;
                pma.speed_out += sp_out;
                pma.decode_dur += dec_dur;
                pma.decode_out += dec_out;
                if let Some(t) = ttft_opt {
                    pma.ttft_sum += t;
                    pma.ttft_cnt += 1;
                }
            }

            // 将范围内真实工具报错（status='error'，不含 expected_nonzero）按同会话最近前置模型调用
            // 归属到模型 / 代理 / 供应商 / 项目，与请求日志报错口径完全对齐。
            for &et in error_tools {
                if (et.flags & TOOL_ERR_HAS_ATTR) == 0 {
                    continue;
                }
                local_model_errs[et.model_idx as usize] += 1;
                local_agent_errs[et.agent_idx as usize] += 1;
                local_prov_errs[et.provider_idx as usize] += 1;
                *local_pm_errs
                    .entry((et.provider_idx, et.model_idx))
                    .or_insert(0) += 1;
                if (et.flags & TOOL_ERR_HAS_SESSION) != 0 {
                    local_proj_errs[et.project_idx as usize] += 1;
                }
            }

            for (bidx, segs) in local_source_flow {
                trend_source_flow
                    .entry((bidx, src_idx))
                    .or_default()
                    .extend(segs);
            }
            for (midx, segs) in local_month_flow {
                month_source_flow
                    .entry((midx, src_idx))
                    .or_default()
                    .extend(segs);
            }

            // 3. 把本分区的稠密累加器归并进全局 Map（每分区仅几十到几百项，耗时 < 0.2ms）
            for (mi, acc) in local_models.into_iter().enumerate() {
                if acc.requests > 0 || acc.cost != 0.0 {
                    model_map
                        .entry((src_idx, part.models[mi].clone()))
                        .or_default()
                        .merge(acc);
                }
            }
            for (mi, err_n) in local_model_errs.into_iter().enumerate() {
                if err_n > 0 {
                    *model_err_map
                        .entry((src_idx, part.models[mi].clone()))
                        .or_insert(0) += err_n;
                }
            }
            for (ai, acc) in local_agents.into_iter().enumerate() {
                if acc.requests > 0 {
                    agent_map
                        .entry((src_idx, part.agents[ai].clone()))
                        .or_default()
                        .merge(acc);
                }
            }
            for (ai, err_n) in local_agent_errs.into_iter().enumerate() {
                if err_n > 0 {
                    let key = part.agents[ai].clone().unwrap_or_default();
                    *agent_err_map.entry((src_idx, key)).or_insert(0) += err_n;
                }
            }
            for (pi, acc) in local_projs.into_iter().enumerate() {
                if acc.requests > 0 {
                    project_map
                        .entry(part.projects[pi].clone())
                        .or_default()
                        .merge(acc);
                }
            }
            for (pi, err_n) in local_proj_errs.into_iter().enumerate() {
                if err_n > 0 {
                    *project_err_map.entry(part.projects[pi].clone()).or_insert(0) += err_n;
                }
            }
            for ((pi, mi), tok) in local_proj_models {
                if tok > 0 {
                    *proj_model_map
                        .entry(part.projects[pi as usize].clone())
                        .or_default()
                        .entry(part.models[mi as usize].clone())
                        .or_insert(0) += tok;
                }
            }
            for (pri, acc) in local_provs.into_iter().enumerate() {
                if acc.requests > 0 {
                    provider_map
                        .entry((src_idx, part.providers[pri].clone()))
                        .or_default()
                        .merge(acc);
                }
            }
            for (pri, err_n) in local_prov_errs.into_iter().enumerate() {
                if err_n > 0 {
                    *prov_err_map
                        .entry((src_idx, part.providers[pri].clone()))
                        .or_insert(0) += err_n;
                }
            }
            for ((pri, mi), acc) in local_pms {
                if acc.requests > 0 || acc.cost != 0.0 {
                    prov_model_map
                        .entry((
                            src_idx,
                            part.providers[pri as usize].clone(),
                            part.models[mi as usize].clone(),
                        ))
                        .or_default()
                        .merge(acc);
                }
            }
            for ((pri, mi), err_n) in local_pm_errs {
                if err_n > 0 {
                    *pm_err_map
                        .entry((
                            src_idx,
                            part.providers[pri as usize].clone(),
                            part.models[mi as usize].clone(),
                        ))
                        .or_insert(0) += err_n;
                }
            }
            for (mi, acc) in local_lat.into_iter().enumerate() {
                if acc.seen {
                    latency_map
                        .entry((src_idx, part.models[mi].clone()))
                        .or_default()
                        .merge(acc);
                }
            }
            for ((bidx, mi), acc) in local_model_trend {
                if acc.has_session_row || acc.cost != 0.0 {
                    model_trend_map
                        .entry(bidx)
                        .or_default()
                        .entry(part.models[mi as usize].clone())
                        .or_default()
                        .merge(&acc);
                }
            }
            for ((bidx, pri), acc) in local_prov_trend {
                if acc.has_session_row || acc.cost != 0.0 {
                    provider_trend_map
                        .entry(bidx)
                        .or_default()
                        .entry(part.providers[pri as usize].clone())
                        .or_default()
                        .merge(&acc);
                }
            }
        }

        // ---- 组装最终输出结构 ----
        let summary = Summary {
            requests: sum_requests,
            sessions: sum_sessions.len() as i64,
            input_tokens: sum_input,
            output_tokens: sum_output,
            reasoning_tokens: sum_reasoning,
            cache_read_tokens: sum_cache_read,
            cache_create_tokens: sum_cache_create,
            tokens_per_sec: weighted_tokens_per_sec(sum_speed_out, Some(sum_speed_dur)),
            decode_tokens_per_sec: weighted_tokens_per_sec(sum_decode_out, Some(sum_decode_dur)),
            cost: sum_cost,
            cost_usd: sum_cost - sum_cost_cny_usd,
            cost_cny: sum_cost_cny_usd * rate,
            cache_savings: sum_savings,
            cache_savings_usd: sum_savings_usd,
            cache_savings_cny: sum_savings_cny_usd * rate,
            unpriced_models: unpriced_models.iter().cloned().collect(),
            collab_sessions: collab_parent_keys.len() as i64,
            collab_offloaded_requests,
            collab_offloaded_tokens,
        };

        let bucket_str = |bidx: u32| -> &str {
            if use_hour_grain {
                &self.time_cache.hour_buckets[bidx as usize]
            } else {
                &self.time_cache.days[bidx as usize].day_str
            }
        };

        // trend
        let mut trend_by_key: BTreeMap<String, TrendPoint> = BTreeMap::new();
        for (bidx, acc) in trend_map {
            if !acc.source_seen.iter().any(|&s| s) {
                continue;
            }
            let b = bucket_str(bidx).to_string();
            let mut by_source = BTreeMap::new();
            let mut sources_map = BTreeMap::new();
            for s in 0..8 {
                if !acc.source_seen[s] {
                    continue;
                }
                let sname = source_from_index(s).as_str().to_string();
                let tok = acc.source_tokens[s];
                if tok > 0 {
                    by_source.insert(sname.clone(), tok);
                }
                let flow_active_ms = flow_segments_total_ms(
                    trend_source_flow.remove(&(bidx, s)).unwrap_or_default(),
                );
                sources_map.insert(
                    sname,
                    TokenCost {
                        tokens: tok,
                        cost: acc.source_cost[s],
                        tokens_per_sec: weighted_tokens_per_sec(
                            acc.source_speed_out[s],
                            Some(acc.source_speed_dur[s]),
                        ),
                        decode_tokens_per_sec: weighted_tokens_per_sec(
                            acc.source_decode_out[s],
                            Some(acc.source_decode_dur[s]),
                        ),
                        flow_tokens_per_sec: weighted_flow_tokens_per_sec(
                            acc.source_speed_out[s],
                            flow_active_ms,
                        ),
                        avg_ttft_ms: avg_round(acc.source_ttft_sum[s], acc.source_ttft_cnt[s]),
                        cache_hit_rate: calc_hit_rate(
                            acc.source_cache_read[s],
                            acc.source_prompt_tokens[s],
                        ),
                        speed_output_tokens: acc.source_speed_out[s],
                        speed_duration_ms: acc.source_speed_dur[s],
                        decode_output_tokens: acc.source_decode_out[s],
                        decode_duration_ms: acc.source_decode_dur[s],
                        flow_output_tokens: acc.source_speed_out[s],
                        flow_active_ms,
                        ttft_sum_ms: acc.source_ttft_sum[s],
                        ttft_count: acc.source_ttft_cnt[s],
                        cache_read_tokens: acc.source_cache_read[s],
                        prompt_tokens: acc.source_prompt_tokens[s],
                    },
                );
            }
            // 与 queries.rs 一致：point.cost 为已出现来源的费用之和
            let point_cost: f64 = sources_map.values().map(|v| v.cost).sum();
            trend_by_key.insert(
                b.clone(),
                TrendPoint {
                    bucket: b,
                    input_tokens: acc.input,
                    output_tokens: acc.output,
                    cache_read_tokens: acc.cache_read,
                    cache_create_tokens: acc.cache_create,
                    tokens_per_sec: weighted_tokens_per_sec(acc.speed_out, Some(acc.speed_dur)),
                    decode_tokens_per_sec: weighted_tokens_per_sec(
                        acc.decode_out,
                        Some(acc.decode_dur),
                    ),
                    cost: point_cost,
                    by_source,
                    sources: sources_map,
                    speed_output_tokens: acc.speed_out,
                    speed_duration_ms: acc.speed_dur,
                    decode_output_tokens: acc.decode_out,
                    decode_duration_ms: acc.decode_dur,
                },
            );
        }
        let trend_filled = fill_buckets(buckets.from, buckets.to, buckets.grain, |b| {
            trend_by_key.get(b).cloned().unwrap_or_else(|| empty_trend_point(b))
        });
        let trend = if trend_filled.is_empty() {
            trend_by_key.into_values().collect()
        } else {
            trend_filled
        };

        // model_trend
        let mut mt_by_key: BTreeMap<String, BTreeMap<String, TokenCost>> = BTreeMap::new();
        for (bidx, m_map) in model_trend_map {
            let b = bucket_str(bidx).to_string();
            let mut out = BTreeMap::new();
            for (model_id, acc) in m_map {
                if !acc.has_session_row {
                    continue;
                }
                out.insert(model_id, acc.into_token_cost());
            }
            if !out.is_empty() {
                mt_by_key.insert(b, out);
            }
        }
        let mt_filled = fill_buckets(buckets.from, buckets.to, buckets.grain, |b| ModelTrendPoint {
            bucket: b.to_string(),
            models: mt_by_key.get(b).cloned().unwrap_or_default(),
        });
        let model_trend = if mt_filled.is_empty() {
            mt_by_key
                .into_iter()
                .map(|(bucket, models)| ModelTrendPoint { bucket, models })
                .collect()
        } else {
            mt_filled
        };

        // provider_trend
        let mut pt_by_key: BTreeMap<String, BTreeMap<String, TokenCost>> = BTreeMap::new();
        for (bidx, p_map) in provider_trend_map {
            let b = bucket_str(bidx).to_string();
            let mut out = BTreeMap::new();
            for (pid, acc) in p_map {
                if !acc.has_session_row {
                    continue;
                }
                out.insert(pid, acc.into_token_cost());
            }
            if !out.is_empty() {
                pt_by_key.insert(b, out);
            }
        }
        let pt_filled = fill_buckets(buckets.from, buckets.to, buckets.grain, |b| {
            ProviderTrendPoint {
                bucket: b.to_string(),
                providers: pt_by_key.get(b).cloned().unwrap_or_default(),
            }
        });
        let provider_trend = if pt_filled.is_empty() {
            pt_by_key
                .into_iter()
                .map(|(bucket, providers)| ProviderTrendPoint { bucket, providers })
                .collect()
        } else {
            pt_filled
        };

        // monthly_trend（只含出现过的月桶，按 bucket 升序）
        let mut month_by_key: BTreeMap<String, MonthPoint> = BTreeMap::new();
        for (midx, acc) in month_map {
            if !acc.source_seen.iter().any(|&s| s) {
                continue;
            }
            let b = self.time_cache.months[midx as usize].clone();
            let mut by_source = BTreeMap::new();
            let mut sources_map = BTreeMap::new();
            for s in 0..8 {
                if !acc.source_seen[s] {
                    continue;
                }
                let sname = source_from_index(s).as_str().to_string();
                let tok = acc.source_tokens[s];
                if tok > 0 {
                    by_source.insert(sname.clone(), tok);
                }
                let flow_active_ms = flow_segments_total_ms(
                    month_source_flow.remove(&(midx, s)).unwrap_or_default(),
                );
                sources_map.insert(
                    sname,
                    TokenCost {
                        tokens: tok,
                        cost: acc.source_cost[s],
                        tokens_per_sec: weighted_tokens_per_sec(
                            acc.source_speed_out[s],
                            Some(acc.source_speed_dur[s]),
                        ),
                        decode_tokens_per_sec: weighted_tokens_per_sec(
                            acc.source_decode_out[s],
                            Some(acc.source_decode_dur[s]),
                        ),
                        flow_tokens_per_sec: weighted_flow_tokens_per_sec(
                            acc.source_speed_out[s],
                            flow_active_ms,
                        ),
                        avg_ttft_ms: avg_round(acc.source_ttft_sum[s], acc.source_ttft_cnt[s]),
                        cache_hit_rate: calc_hit_rate(
                            acc.source_cache_read[s],
                            acc.source_prompt_tokens[s],
                        ),
                        speed_output_tokens: acc.source_speed_out[s],
                        speed_duration_ms: acc.source_speed_dur[s],
                        decode_output_tokens: acc.source_decode_out[s],
                        decode_duration_ms: acc.source_decode_dur[s],
                        flow_output_tokens: acc.source_speed_out[s],
                        flow_active_ms,
                        ttft_sum_ms: acc.source_ttft_sum[s],
                        ttft_count: acc.source_ttft_cnt[s],
                        cache_read_tokens: acc.source_cache_read[s],
                        prompt_tokens: acc.source_prompt_tokens[s],
                    },
                );
            }
            let point_cost: f64 = sources_map.values().map(|v| v.cost).sum();
            month_by_key.insert(
                b.clone(),
                MonthPoint {
                    bucket: b,
                    requests: acc.requests,
                    input_tokens: acc.input,
                    output_tokens: acc.output,
                    cache_read_tokens: acc.cache_read,
                    cache_create_tokens: acc.cache_create,
                    tokens_per_sec: weighted_tokens_per_sec(acc.speed_out, Some(acc.speed_dur)),
                    decode_tokens_per_sec: weighted_tokens_per_sec(
                        acc.decode_out,
                        Some(acc.decode_dur),
                    ),
                    cost: point_cost,
                    by_source,
                    sources: sources_map,
                },
            );
        }
        let monthly_trend: Vec<MonthPoint> = month_by_key.into_values().collect();

        // models
        let mut models: Vec<ModelStat> = model_map
            .into_iter()
            .filter(|(_, a)| a.requests > 0)
            .map(|((sidx, model_id), a)| {
                let currency = cfg.models.get(&model_id).and_then(|e| e.currency.clone());
                let priced = !unpriced_models.contains(&model_id);
                let errors = model_err_map.get(&(sidx, model_id.clone())).copied().unwrap_or(0);
                ModelStat {
                    source: source_from_index(sidx).as_str().to_string(),
                    model_id,
                    requests: a.requests,
                    sessions: a.sessions.len() as i64,
                    input_tokens: a.input,
                    output_tokens: a.output,
                    cache_read_tokens: a.cache_read,
                    cache_create_tokens: a.cache_create,
                    tokens_per_sec: weighted_tokens_per_sec(a.speed_out, Some(a.speed_dur)),
                    decode_tokens_per_sec: weighted_tokens_per_sec(a.decode_out, Some(a.decode_dur)),
                    avg_ttft_ms: avg_round(a.ttft_sum, a.ttft_cnt),
                    cost: a.cost,
                    currency,
                    priced,
                    errors,
                    speed_output_tokens: a.speed_out,
                    speed_duration_ms: a.speed_dur,
                    decode_output_tokens: a.decode_out,
                    decode_duration_ms: a.decode_dur,
                    ttft_sum_ms: a.ttft_sum,
                    ttft_count: a.ttft_cnt,
                }
            })
            .collect();
        models.sort_by(|a, b| {
            b.requests
                .cmp(&a.requests)
                .then_with(|| a.source.cmp(&b.source))
                .then_with(|| a.model_id.cmp(&b.model_id))
        });

        // agents
        let mut agents: Vec<AgentStat> = agent_map
            .into_iter()
            .filter(|(_, a)| a.requests > 0)
            .map(|((sidx, agent), a)| {
                let err_key = agent.clone().unwrap_or_default();
                let errors = agent_err_map.get(&(sidx, err_key)).copied().unwrap_or(0);
                AgentStat {
                    source: source_from_index(sidx).as_str().to_string(),
                    agent,
                    requests: a.requests,
                    sessions: a.sessions.len() as i64,
                    input_tokens: a.input,
                    output_tokens: a.output,
                    cache_read_tokens: a.cache_read,
                    cache_create_tokens: a.cache_create,
                    tokens_per_sec: weighted_tokens_per_sec(a.speed_out, Some(a.speed_dur)),
                    decode_tokens_per_sec: weighted_tokens_per_sec(a.decode_out, Some(a.decode_dur)),
                    avg_ttft_ms: avg_round(a.ttft_sum, a.ttft_cnt),
                    errors,
                }
            })
            .collect();
        agents.sort_by(|a, b| {
            b.requests
                .cmp(&a.requests)
                .then_with(|| a.source.cmp(&b.source))
                .then_with(|| a.agent.cmp(&b.agent))
        });

        // projects
        let mut projects: Vec<ProjectStat> = project_map
            .into_iter()
            .filter(|(_, a)| a.requests > 0)
            .map(|(directory, a)| {
                let cost_usd = a.cost_total - a.cost_cny_usd;
                let cost_cny = a.cost_cny_usd * rate;
                let mut by_source = BTreeMap::new();
                for s in 0..8 {
                    if a.by_source[s] > 0 {
                        by_source.insert(source_from_index(s).as_str().to_string(), a.by_source[s]);
                    }
                }
                let errors = project_err_map.get(&directory).copied().unwrap_or(0);
                let by_model = proj_model_map.remove(&directory).unwrap_or_default();
                ProjectStat {
                    name: base_name(&directory),
                    cost: cost_usd + cost_cny / rate,
                    cost_usd,
                    cost_cny,
                    directory,
                    requests: a.requests,
                    sessions: a.sessions.len() as i64,
                    input_tokens: a.input,
                    output_tokens: a.output,
                    cache_read_tokens: a.cache_read,
                    cache_create_tokens: a.cache_create,
                    total_tokens: a.input + a.output,
                    tokens_per_sec: weighted_tokens_per_sec(a.speed_out, Some(a.speed_dur)),
                    decode_tokens_per_sec: weighted_tokens_per_sec(a.decode_out, Some(a.decode_dur)),
                    avg_ttft_ms: avg_round(a.ttft_sum, a.ttft_cnt),
                    errors,
                    by_source,
                    by_model,
                }
            })
            .collect();
        projects.sort_by(|a, b| {
            b.total_tokens
                .cmp(&a.total_tokens)
                .then_with(|| a.directory.cmp(&b.directory))
        });

        // providers + per-model breakdown
        let mut cost_by_prov: HashMap<(usize, String), f64> = HashMap::new();
        let mut cost_cny_by_prov: HashMap<(usize, String), f64> = HashMap::new();
        let mut models_by_prov: HashMap<(usize, String), Vec<ProviderModelStat>> = HashMap::new();
        for ((sidx, provider_id, model_id), a) in prov_model_map {
            let sp_key = (sidx, provider_id.clone());
            // 注意：即使 requests == 0（极端仅 cost 非 0）也要先计入 cost，与 queries::cost_rows 一致
            let currency = cfg.models.get(&model_id).and_then(|e| e.currency.clone());
            *cost_by_prov.entry(sp_key.clone()).or_insert(0.0) += a.cost;
            if pricing::is_cny_currency(currency.as_deref()) {
                *cost_cny_by_prov.entry(sp_key.clone()).or_insert(0.0) += a.cost;
            }
            if a.requests <= 0 {
                continue;
            }
            let errors = pm_err_map
                .get(&(sidx, provider_id, model_id.clone()))
                .copied()
                .unwrap_or(0);
            models_by_prov
                .entry(sp_key)
                .or_default()
                .push(ProviderModelStat {
                    model_id: model_id.clone(),
                    requests: a.requests,
                    sessions: a.sessions.len() as i64,
                    input_tokens: a.input,
                    output_tokens: a.output,
                    cache_read_tokens: a.cache_read,
                    cache_create_tokens: a.cache_create,
                    total_tokens: a.input + a.output,
                    tokens_per_sec: weighted_tokens_per_sec(a.speed_out, Some(a.speed_dur)),
                    decode_tokens_per_sec: weighted_tokens_per_sec(a.decode_out, Some(a.decode_dur)),
                    avg_ttft_ms: avg_round(a.ttft_sum, a.ttft_cnt),
                    cost: a.cost,
                    currency,
                    priced: !unpriced_models.contains(&model_id),
                    errors,
                    speed_output_tokens: a.speed_out,
                    speed_duration_ms: a.speed_dur,
                    decode_output_tokens: a.decode_out,
                    decode_duration_ms: a.decode_dur,
                    ttft_sum_ms: a.ttft_sum,
                    ttft_count: a.ttft_cnt,
                });
        }
        for ms in models_by_prov.values_mut() {
            ms.sort_by(|a, b| {
                b.total_tokens
                    .cmp(&a.total_tokens)
                    .then_with(|| a.model_id.cmp(&b.model_id))
            });
        }
        let mut providers: Vec<ProviderStat> = provider_map
            .into_iter()
            .filter(|(_, a)| a.requests > 0)
            .map(|((sidx, provider_id), a)| {
                let total_tokens = a.input + a.output;
                let sp_key = (sidx, provider_id.clone());
                let cost = cost_by_prov.get(&sp_key).copied().unwrap_or(0.0);
                let cost_cny_usd = cost_cny_by_prov.get(&sp_key).copied().unwrap_or(0.0);
                let errors = prov_err_map.get(&sp_key).copied().unwrap_or(0);
                let pm = models_by_prov.remove(&sp_key).unwrap_or_default();
                ProviderStat {
                    source: source_from_index(sidx).as_str().to_string(),
                    name: provider_names
                        .get(&provider_id)
                        .cloned()
                        .unwrap_or_else(|| provider_id.clone()),
                    provider_id,
                    requests: a.requests,
                    sessions: a.sessions.len() as i64,
                    input_tokens: a.input,
                    output_tokens: a.output,
                    cache_read_tokens: a.cache_read,
                    cache_create_tokens: a.cache_create,
                    total_tokens,
                    tokens_per_sec: weighted_tokens_per_sec(a.speed_out, Some(a.speed_dur)),
                    decode_tokens_per_sec: weighted_tokens_per_sec(a.decode_out, Some(a.decode_dur)),
                    avg_ttft_ms: avg_round(a.ttft_sum, a.ttft_cnt),
                    cost,
                    cost_usd: cost - cost_cny_usd,
                    cost_cny: cost_cny_usd * rate,
                    errors,
                    models: pm,
                    speed_output_tokens: a.speed_out,
                    speed_duration_ms: a.speed_dur,
                    decode_output_tokens: a.decode_out,
                    decode_duration_ms: a.decode_dur,
                    ttft_sum_ms: a.ttft_sum,
                    ttft_count: a.ttft_cnt,
                }
            })
            .collect();
        providers.sort_by(|a, b| {
            b.total_tokens
                .cmp(&a.total_tokens)
                .then_with(|| a.source.cmp(&b.source))
                .then_with(|| a.provider_id.cmp(&b.provider_id))
        });

        // tools
        let mut tools: Vec<ToolStat> = tool_map
            .into_iter()
            .map(|((sidx, tool_name), a)| ToolStat {
                source: source_from_index(sidx).as_str().to_string(),
                tool_name,
                calls: a.calls,
                errors: a.errors,
                cancelled: a.cancelled,
                avg_ms: avg_round(a.dur_sum, a.dur_cnt),
                max_ms: a.max_ms,
            })
            .collect();
        tools.sort_by(|a, b| {
            b.calls
                .cmp(&a.calls)
                .then_with(|| a.source.cmp(&b.source))
                .then_with(|| a.tool_name.cmp(&b.tool_name))
        });

        // errors
        let mut error_group_vec: Vec<ErrorGroup> = err_groups
            .into_iter()
            .map(|((et, ec), acc)| ErrorGroup {
                error_type: et.unwrap_or_default(),
                error_code: ec.unwrap_or_default(),
                count: acc.count,
                sample_message: acc.sample_message,
                sources: acc.sources.into_iter().collect(),
                models: acc.models.into_iter().collect(),
                last_seen_at: acc.last_seen_at,
            })
            .collect();
        error_group_vec.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.error_type.cmp(&b.error_type))
                .then_with(|| a.error_code.cmp(&b.error_code))
        });
        let errors = ErrorStats {
            total: err_total,
            completed: err_completed,
            error: err_error,
            cancelled: err_cancelled,
            cancelled_by_user: err_cancelled_by_user,
            retried_requests: err_retried,
            context_exceeded: err_ctx_exceeded,
            groups: error_group_vec,
        };

        // latency
        let mut latency: Vec<LatencyStat> = latency_map
            .into_iter()
            .map(|((sidx, model_id), mut m)| {
                m.durations.sort_unstable();
                m.ttfts.sort_unstable();
                let avg = if m.durations.is_empty() {
                    None
                } else {
                    Some(
                        (m.durations.iter().sum::<i64>() as f64 / m.durations.len() as f64).round()
                            as i64,
                    )
                };
                LatencyStat {
                    source: source_from_index(sidx).as_str().to_string(),
                    model_id,
                    requests: m.durations.len() as i64,
                    avg_ms: avg,
                    p50_ms: percentile(&m.durations, 50.0),
                    p95_ms: percentile(&m.durations, 95.0),
                    ttft_p50_ms: percentile(&m.ttfts, 50.0),
                    ttft_p95_ms: percentile(&m.ttfts, 95.0),
                    tokens_per_sec: weighted_tokens_per_sec(m.output_sum, Some(m.duration_sum)),
                    decode_tokens_per_sec: weighted_tokens_per_sec(
                        m.decode_output_sum,
                        Some(m.decode_duration_sum),
                    ),
                }
            })
            .collect();
        latency.sort_by(|a, b| {
            b.requests
                .cmp(&a.requests)
                .then_with(|| a.source.cmp(&b.source))
                .then_with(|| a.model_id.cmp(&b.model_id))
        });

        // activity heatmap
        let mut heat_sorted: BTreeMap<(String, i64), HeatCell> = BTreeMap::new();
        for ((didx, hour), (tokens, by_src)) in heat_map {
            let dm = &self.time_cache.days[didx as usize];
            let mut by_source = BTreeMap::new();
            for s in 0..8 {
                if by_src[s] > 0 {
                    by_source.insert(source_from_index(s).as_str().to_string(), by_src[s]);
                }
            }
            heat_sorted.insert(
                (dm.day_str.clone(), hour as i64),
                HeatCell {
                    day: dm.day_str.clone(),
                    dow: dm.dow,
                    hour: hour as i64,
                    tokens,
                    by_source,
                },
            );
        }
        let activity: Vec<HeatCell> = heat_sorted.into_values().collect();

        // source_totals
        let mut source_totals: Vec<SourceTotal> = (0..8)
            .filter(|&s| src_totals[s].2 > 0)
            .map(|s| SourceTotal {
                source: source_from_index(s).as_str().to_string(),
                input_tokens: src_totals[s].0,
                output_tokens: src_totals[s].1,
                requests: src_totals[s].2,
            })
            .collect();
        source_totals.sort_by(|a, b| {
            b.requests
                .cmp(&a.requests)
                .then_with(|| a.source.cmp(&b.source))
        });

        // token_rate + previous_summary + live_summary
        let token_rate = rate_window_sec
            .map(|w| self.compute_token_rate(filter, w.clamp(1, 86_400), rate_now));
        let previous_summary = self.compute_previous_summary(range, filter, cfg, rate_now);
        let live_summary = Some(self.query_live_sessions(filter, rate_now));

        DashboardPayload {
            summary,
            trend,
            model_trend,
            provider_trend,
            models,
            projects,
            providers,
            tools,
            agents,
            errors,
            latency,
            activity,
            monthly_trend,
            sources,
            source_totals,
            capabilities,
            token_rate,
            previous_summary,
            live_summary,
        }
    }

    /// 计算上一等长周期的 Summary（供总览 KPI 卡展示真实环比，取代截半补零导致的假红跌）。
    /// - 范围无起点（如「全部」）返回 None；
    /// - 「今天」（to=None 且跨度 < 24h）严格对齐昨日同时段 `[from - 24h, now - 24h]`；
    /// - 其余有限区间取 `[from - span, from - 1]`。
    fn compute_previous_summary(
        &mut self,
        range: &Range,
        filter: SourceFilter,
        cfg: &PricingConfig,
        now: i64,
    ) -> Option<Summary> {
        let from = range.from?;
        let to = range.to.unwrap_or(now);
        if to <= from {
            return None;
        }
        let span = to - from;
        let prev_range = if range.to.is_none() && span < 86_400_000 {
            Range {
                from: Some(from - 86_400_000),
                to: Some(now - 86_400_000),
            }
        } else {
            Range {
                from: Some(from - span),
                to: Some(from - 1),
            }
        };

        let rate = cfg.usd_cny_rate;
        let mut sum_requests = 0i64;
        let mut sum_sessions: HashSet<u64> = HashSet::new();
        let mut sum_input = 0i64;
        let mut sum_output = 0i64;
        let mut sum_reasoning = 0i64;
        let mut sum_cache_read = 0i64;
        let mut sum_cache_create = 0i64;
        let mut sum_speed_dur = 0i64;
        let mut sum_speed_out = 0i64;
        let mut sum_decode_dur = 0i64;
        let mut sum_decode_out = 0i64;
        let mut sum_cost = 0.0f64;
        let mut sum_cost_cny_usd = 0.0f64;
        let mut sum_savings = 0.0f64;
        let mut sum_savings_usd = 0.0f64;
        let mut sum_savings_cny_usd = 0.0f64;
        let mut unpriced_models: BTreeSet<String> = BTreeSet::new();

        for part_idx in 0..PART_COUNT {
            let part = &self.partitions[part_idx];
            if !filter.includes(part.part_id.source()) {
                continue;
            }
            let rows = part.model_slice(&prev_range);
            if rows.is_empty() {
                continue;
            }
            let src_key_hi = (part.part_id.source_idx() as u64) << 32;
            let compiled: Vec<CompiledPrice> = part
                .models
                .iter()
                .map(|m| CompiledPrice::compile(cfg, m))
                .collect();
            for r in rows {
                if r.status != STATUS_COMPLETED {
                    continue;
                }
                let rt = self.time_cache.resolve(r.started_at);
                let calls = r.call_count as i64;
                let rc = compiled[r.model_idx as usize].eval(
                    rt.minute_of_day,
                    r.input_tokens,
                    r.output_tokens,
                    r.cache_read,
                    r.cache_write,
                    calls,
                );
                if !rc.priced {
                    unpriced_models.insert(part.models[r.model_idx as usize].clone());
                }
                sum_cost += rc.cost;
                sum_savings += rc.saving;
                if rc.priced {
                    if rc.is_cny {
                        sum_cost_cny_usd += rc.cost;
                        sum_savings_cny_usd += rc.saving;
                    } else {
                        sum_savings_usd += rc.saving;
                    }
                }
                if !r.has_session() {
                    continue;
                }
                sum_requests += calls;
                sum_sessions.insert(src_key_hi | (r.root_session_idx as u64));
                sum_input += r.input_tokens;
                sum_output += r.output_tokens;
                sum_reasoning += r.reasoning_tokens;
                sum_cache_read += r.cache_read;
                sum_cache_create += r.cache_write;
                if let Some(d) = r.duration() {
                    if d > 0 {
                        sum_speed_dur += d;
                        sum_speed_out += r.output_tokens;
                    }
                    if let Some(t) = r.ttft() {
                        if d > t && d - t >= r.output_tokens {
                            sum_decode_dur += d - t;
                            sum_decode_out += r.output_tokens;
                        }
                    }
                }
            }
        }

        Some(Summary {
            requests: sum_requests,
            sessions: sum_sessions.len() as i64,
            input_tokens: sum_input,
            output_tokens: sum_output,
            reasoning_tokens: sum_reasoning,
            cache_read_tokens: sum_cache_read,
            cache_create_tokens: sum_cache_create,
            tokens_per_sec: weighted_tokens_per_sec(sum_speed_out, Some(sum_speed_dur)),
            decode_tokens_per_sec: weighted_tokens_per_sec(sum_decode_out, Some(sum_decode_dur)),
            cost: sum_cost,
            cost_usd: sum_cost - sum_cost_cny_usd,
            cost_cny: sum_cost_cny_usd * rate,
            cache_savings: sum_savings,
            cache_savings_usd: sum_savings_usd,
            cache_savings_cny: sum_savings_cny_usd * rate,
            unpriced_models: unpriced_models.into_iter().collect(),
            collab_sessions: 0,
            collab_offloaded_requests: 0,
            collab_offloaded_tokens: 0,
        })
    }

    /// 全局实时运行态快照（纯内存，< 0.5 ms），严格解耦「会话运行态」与「LLM 吐字在途」：
    /// 1. 吐字在途（`part.in_flight`）：提供 `live_tps` / `subagent_tps` 与 `generating` 阶段（与 `query_token_rate` 口径解耦互不污染）；
    /// 2. 工具执行态（`part.active_tools`）：全源（Antigravity/ZCode/Claude/Codex/DSH）正在跑工具的线程标为 `tool`，不再掉成停止；
    /// 3. Antigravity 权威运行态（`self.ag_live`）：补齐未吐字/思考等待/刚启动子智能体，并以权威 IDLE 收口消除结束拖尾；
    /// 3b. Hermes 租约运行态（`self.hm_live`）：以 `session_turn_leases` 为权威活跃判据，补齐 thinking/tool 阶段与子智能体；
    /// 3c. ZCode 权威子智能体运行态（`self.zc_live`）：workflow 运行节点 + 未完成 assistant 消息，长模型调用不再漏计；
    /// 4. 非权威源按线程独立 L2 宽限期（25s）：按主/子线程各自维系，彻底修复原根会话短路导致子智能体漏计的问题。
    ///    Hermes 会话/小时桶模型不适用单次调用宽限期（会误标 grace），完全交由租约快照判定；
    ///    ZCode 子智能体在权威快照可用时完全由快照判定（完成即收口，不走 25s 拖尾）。
    pub fn query_live_sessions(&self, filter: SourceFilter, now: i64) -> LiveSessionsSummary {
        const MAX_INFLIGHT_MS: i64 = 10 * 60 * 1000;
        const MAX_ACTIVE_TOOL_MS: i64 = 15 * 60 * 1000;
        const GRACE_MS: i64 = 25 * 1000;
        const AG_AUTH_IDLE_RACE_MS: i64 = 5 * 1000;

        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum ThreadPhase {
            Grace = 1,
            Thinking = 2,
            Tool = 3,
            Generating = 4,
        }
        impl ThreadPhase {
            fn as_str(self) -> &'static str {
                match self {
                    ThreadPhase::Generating => "generating",
                    ThreadPhase::Tool => "tool",
                    ThreadPhase::Thinking => "thinking",
                    ThreadPhase::Grace => "grace",
                }
            }
        }

        struct ThreadAcc {
            /// 带前缀原始线程会话 id（如 "dsh:xxx"），用于从统一实时速度归集结果中回填
            raw_key: String,
            source: String,
            agent: Option<String>,
            phase: ThreadPhase,
            tool_name: Option<String>,
            live_tps: f64,
            elapsed_ms: i64,
            strict: bool,
        }

        struct RootAcc {
            source: String,
            main: Option<ThreadAcc>,
            subagents: HashMap<String, ThreadAcc>,
        }

        #[allow(clippy::too_many_arguments)]
        fn upsert_thread(
            by_root: &mut HashMap<String, RootAcc>,
            root_source: &str,
            thread_source: &str,
            root_sid: String,
            raw_sid: String,
            is_subagent: bool,
            agent: Option<String>,
            phase: ThreadPhase,
            tool_name: Option<String>,
            live_tps: f64,
            elapsed_ms: i64,
            strict: bool,
        ) {
            let slot_raw_key = raw_sid.clone();
            let root = by_root.entry(root_sid).or_insert_with(|| RootAcc {
                source: root_source.to_string(),
                main: None,
                subagents: HashMap::new(),
            });
            let slot = if is_subagent {
                root.subagents.entry(raw_sid).or_insert(ThreadAcc {
                    raw_key: slot_raw_key,
                    source: thread_source.to_string(),
                    agent: None,
                    phase,
                    tool_name: None,
                    live_tps: 0.0,
                    elapsed_ms: 0,
                    strict: false,
                })
            } else {
                root.main.get_or_insert(ThreadAcc {
                    raw_key: slot_raw_key,
                    source: thread_source.to_string(),
                    agent: None,
                    phase,
                    tool_name: None,
                    live_tps: 0.0,
                    elapsed_ms: 0,
                    strict: false,
                })
            };
            let upgraded = phase > slot.phase;
            if upgraded {
                slot.phase = phase;
            }
            if slot.agent.is_none() && agent.is_some() {
                slot.agent = agent;
            }
            if tool_name.is_some()
                && (upgraded || (phase == slot.phase && slot.tool_name.is_none()))
            {
                slot.tool_name = tool_name;
            }
            slot.live_tps += live_tps;
            slot.elapsed_ms = slot.elapsed_ms.max(elapsed_ms);
            slot.strict |= strict;
        }

        let native_live_allowed = self.loaded_scope.includes_native();
        let ag_auth_available =
            native_live_allowed && filter.includes(SourceId::Antigravity) && self.ag_live.available;
        let zc_auth_available =
            native_live_allowed && filter.includes(SourceId::Zcode) && self.zc_live.available;
        let ag_auth_ids: HashSet<String> = if ag_auth_available {
            self.ag_live
                .active
                .iter()
                .map(|s| format!("ag:{}", s.session_id))
                .collect()
        } else {
            HashSet::new()
        };
        let ag_live_to_root: HashMap<String, String> = if ag_auth_available {
            let mut map = HashMap::with_capacity(self.ag_live.active.len() * 2);
            for s in &self.ag_live.active {
                let root_key = format!("ag:{}", s.root_session_id);
                map.insert(format!("ag:{}", s.session_id), root_key.clone());
                map.insert(root_key.clone(), root_key);
            }
            map
        } else {
            HashMap::new()
        };

        // Step A: 收集有效吐字在途（in_flight）
        let mut live_in_flight: Vec<(usize, InFlightRow)> = Vec::new();
        for (pidx, part) in self.partitions.iter().enumerate() {
            if !filter.includes(part.part_id.source()) || part.in_flight.is_empty() {
                continue;
            }
            let hi_now = part.rows.partition_point(|r| r.started_at < now);
            for &inf in &part.in_flight {
                if inf.started_at <= 0
                    || inf.started_at >= now
                    || now - inf.started_at > MAX_INFLIGHT_MS
                {
                    continue;
                }
                let lo_after =
                    part.rows[..hi_now].partition_point(|r| r.started_at <= inf.started_at);
                let superseded = part.rows[lo_after..hi_now]
                    .iter()
                    .any(|r| r.raw_session_idx == inf.raw_session_idx);
                if superseded {
                    continue;
                }
                if part.part_id == PartId::Antigravity && ag_auth_available {
                    if let Some(raw_sid) = part.raw_session_ids.get(inf.raw_session_idx as usize) {
                        if !ag_auth_ids.contains(raw_sid)
                            && now - inf.started_at > AG_AUTH_IDLE_RACE_MS
                        {
                            continue;
                        }
                    }
                }
                live_in_flight.push((pidx, inf));
            }
        }

        let mut by_root: HashMap<String, RootAcc> = HashMap::new();

        for (pidx, inf) in live_in_flight {
            let part = &self.partitions[pidx];
            let Some(root_sid) = part.root_session_ids.get(inf.root_session_idx as usize) else {
                continue;
            };
            let raw_sid = part
                .raw_session_ids
                .get(inf.raw_session_idx as usize)
                .cloned()
                .unwrap_or_else(|| root_sid.clone());
            let agent = part
                .raw_session_agents
                .get(inf.raw_session_idx as usize)
                .cloned()
                .flatten();
            let elapsed = (now - inf.started_at).max(0);
            // live_tps 不在此处用固定历史速率猜测，统一在下方由 compute_live_rate_summary 回填真实窗口速度
            let thread_source = part.part_id.source().as_str();
            let (eff_root_sid, eff_root_source, eff_is_sub, eff_agent) =
                if let Some((link, resolved_root)) =
                    self.resolve_cross_root(filter, &raw_sid, root_sid, Some(&ag_live_to_root))
                {
                    (
                        resolved_root,
                        link.parent_source.as_str(),
                        true,
                        link.role.clone().or(agent),
                    )
                } else {
                    (root_sid.clone(), thread_source, inf.is_subagent, agent)
                };
            upsert_thread(
                &mut by_root,
                eff_root_source,
                thread_source,
                eff_root_sid,
                raw_sid,
                eff_is_sub,
                eff_agent,
                ThreadPhase::Generating,
                None,
                0.0,
                elapsed,
                true,
            );
        }

        // Step B: 全源工具执行态（active_tools），覆盖跑工具超过宽限期的所有对话/子智能体
        for part in &self.partitions {
            if !filter.includes(part.part_id.source()) || part.active_tools.is_empty() {
                continue;
            }
            let hi_now = part.rows.partition_point(|r| r.started_at <= now);
            for &tool in &part.active_tools {
                if tool.started_at <= 0
                    || tool.started_at > now
                    || now - tool.started_at > MAX_ACTIVE_TOOL_MS
                {
                    continue;
                }
                let Some(root_sid) = part.root_session_ids.get(tool.root_session_idx as usize)
                else {
                    continue;
                };
                let raw_sid = part
                    .raw_session_ids
                    .get(tool.raw_session_idx as usize)
                    .cloned()
                    .unwrap_or_else(|| root_sid.clone());
                if part.part_id == PartId::Antigravity
                    && ag_auth_available
                    && !ag_auth_ids.contains(&raw_sid)
                {
                    continue;
                }
                // 防僵死守卫：若同会话已有更晚落库的模型调用（容忍 1.5s 抖动），说明工具早已结束
                let lo_after = part.rows[..hi_now]
                    .partition_point(|r| r.started_at <= tool.started_at.saturating_add(1_500));
                let superseded = part.rows[lo_after..hi_now]
                    .iter()
                    .any(|r| r.raw_session_idx == tool.raw_session_idx);
                if superseded {
                    continue;
                }
                let tool_name = part.tool_names.get(tool.tool_name_idx as usize).cloned();
                let agent = part
                    .raw_session_agents
                    .get(tool.raw_session_idx as usize)
                    .cloned()
                    .flatten();
                let is_sub = tool.is_subagent || raw_sid != *root_sid;
                let thread_source = part.part_id.source().as_str();
                let (eff_root_sid, eff_root_source, eff_is_sub, eff_agent) =
                    if let Some((link, resolved_root)) =
                        self.resolve_cross_root(filter, &raw_sid, root_sid, Some(&ag_live_to_root))
                    {
                        (
                            resolved_root,
                            link.parent_source.as_str(),
                            true,
                            link.role.clone().or(agent),
                        )
                    } else {
                        (root_sid.clone(), thread_source, is_sub, agent)
                    };
                upsert_thread(
                    &mut by_root,
                    eff_root_source,
                    thread_source,
                    eff_root_sid,
                    raw_sid,
                    eff_is_sub,
                    eff_agent,
                    ThreadPhase::Tool,
                    tool_name,
                    0.0,
                    (now - tool.started_at).max(0),
                    true,
                );
            }
        }

        // Step C: Antigravity 权威运行态（覆盖未吐字/思考等首字/后台命令等待/刚启动子智能体，10/10 零漏算）
        if ag_auth_available {
            for s in &self.ag_live.active {
                let raw_sid = format!("ag:{}", s.session_id);
                let root_sid = format!("ag:{}", s.root_session_id);
                let elapsed = if s.last_activity_ms > 0 {
                    (now - s.last_activity_ms).max(0)
                } else {
                    0
                };
                let (phase, tool_name) = if s.background_task_count > 1 {
                    (
                        ThreadPhase::Tool,
                        Some(format!("{} 个后台命令", s.background_task_count)),
                    )
                } else if s.background_task_count == 1 {
                    (ThreadPhase::Tool, Some("后台命令".to_string()))
                } else {
                    (ThreadPhase::Thinking, None)
                };
                upsert_thread(
                    &mut by_root,
                    SourceId::Antigravity.as_str(),
                    SourceId::Antigravity.as_str(),
                    root_sid,
                    raw_sid,
                    s.is_subagent,
                    s.agent.clone(),
                    phase,
                    tool_name,
                    0.0,
                    elapsed,
                    true,
                );
            }
        }

        // Step C2: Hermes 租约运行态（state.db session_turn_leases + 最新消息推导 thinking/tool）
        if self.loaded_scope.includes_native()
            && filter.includes(SourceId::Hermes)
            && self.hm_live.available
        {
            for s in &self.hm_live.active {
                if s.lease_expires_at_ms <= now || s.phase_started_at_ms <= 0 {
                    continue;
                }
                let elapsed = now.saturating_sub(s.phase_started_at_ms);
                if elapsed > MAX_ACTIVE_TOOL_MS {
                    continue;
                }
                let raw_sid = format!("hm:{}", s.session_id);
                let root_sid = format!("hm:{}", s.root_session_id);
                let (phase, tool_name) = if s.phase == "tool" {
                    (ThreadPhase::Tool, s.tool_name.clone())
                } else {
                    (ThreadPhase::Thinking, None)
                };
                upsert_thread(
                    &mut by_root,
                    SourceId::Hermes.as_str(),
                    SourceId::Hermes.as_str(),
                    root_sid,
                    raw_sid,
                    s.is_subagent,
                    s.agent.clone(),
                    phase,
                    tool_name,
                    0.0,
                    elapsed,
                    true,
                );
            }
        }

        // Step C3: ZCode 权威运行态（workflow 运行节点 + 主/子会话未完成 assistant 消息在途）
        if zc_auth_available {
            for s in self
                .zc_live
                .workflow_active
                .iter()
                .chain(self.zc_live.inflight_threads.iter())
            {
                if s.session_id.is_empty() || s.root_session_id.is_empty() {
                    continue;
                }
                upsert_thread(
                    &mut by_root,
                    SourceId::Zcode.as_str(),
                    SourceId::Zcode.as_str(),
                    format!("zc:{}", s.root_session_id),
                    format!("zc:{}", s.session_id),
                    s.is_subagent,
                    s.agent.clone(),
                    ThreadPhase::Thinking,
                    None,
                    0.0,
                    0,
                    true,
                );
            }
        }

        // Step C4: AI Bench 进行中槽位（由活跃 proxy 推导；strict 运行态，不进入 token_rate 估算）
        if self.loaded_scope.includes_benchmark() {
            for slot in &self.bench_live.slots {
                let Some((source_id, prefix)) = bench_live_source(&slot.target_source) else {
                    continue;
                };
                if !filter.includes(source_id) {
                    continue;
                }
                let root_sid = format!("{prefix}{}", slot.session_id);
                let started_at = if slot.started_at > 0 {
                    slot.started_at
                } else {
                    slot.last_activity_at
                };
                let elapsed = (now - started_at).max(0);
                upsert_thread(
                    &mut by_root,
                    source_id.as_str(),
                    source_id.as_str(),
                    root_sid.clone(),
                    root_sid,
                    false,
                    Some(slot.client_name.clone()),
                    ThreadPhase::Thinking,
                    None,
                    0.0,
                    elapsed,
                    true,
                );
            }
        }

        // Step D: 非权威源按线程独立 L2 宽限期（25s）：
        // 已有权威状态表的 Antigravity 不再走猜测宽限期，彻底消除结束后的拖尾闪烁；
        // Hermes 为会话/小时桶模型（单次调用会话在结束后会被误标 grace），完全交由租约快照判定；
        // ZCode 子智能体在权威快照可用时完全由快照判定（完成即收口，不走 25s 拖尾）；
        // 其他源按 raw_sid 独立判断，同根会话下其余处于间隙的子智能体不再被跳过。
        let grace_floor = now - GRACE_MS;
        let scan_floor = now - MAX_INFLIGHT_MS;
        for part in &self.partitions {
            if !filter.includes(part.part_id.source()) || part.rows.is_empty() {
                continue;
            }
            if part.part_id == PartId::Antigravity && ag_auth_available {
                continue;
            }
            if part.part_id == PartId::Hermes {
                continue;
            }
            let lo = part.rows.partition_point(|r| r.started_at < scan_floor);
            let hi = part.rows.partition_point(|r| r.started_at <= now);
            for r in &part.rows[lo..hi] {
                if r.status != STATUS_COMPLETED || r.call_count != 1 || !r.has_session() {
                    continue;
                }
                let end = r.started_at + r.duration().unwrap_or(0);
                if end < grace_floor || end > now {
                    continue;
                }
                let Some(root_sid) = part.root_session_ids.get(r.root_session_idx as usize) else {
                    continue;
                };
                let raw_sid = part
                    .raw_session_ids
                    .get(r.raw_session_idx as usize)
                    .cloned()
                    .unwrap_or_else(|| root_sid.clone());
                let is_sub = raw_sid != *root_sid;
                if part.part_id == PartId::ZcodeLive && is_sub && zc_auth_available {
                    continue;
                }
                let thread_source = part.part_id.source().as_str();
                let (eff_root_sid, eff_root_source, eff_is_sub, cross_role) =
                    if let Some((link, resolved_root)) =
                        self.resolve_cross_root(filter, &raw_sid, root_sid, Some(&ag_live_to_root))
                    {
                        (
                            resolved_root,
                            link.parent_source.as_str(),
                            true,
                            link.role.clone(),
                        )
                    } else {
                        (root_sid.clone(), thread_source, is_sub, None)
                    };
                if let Some(root) = by_root.get(&eff_root_sid) {
                    let already_present = if eff_is_sub {
                        root.subagents.contains_key(&raw_sid)
                    } else {
                        root.main.is_some()
                    };
                    if already_present {
                        continue;
                    }
                }
                let agent = cross_role.or_else(|| {
                    part.raw_session_agents
                        .get(r.raw_session_idx as usize)
                        .cloned()
                        .flatten()
                });
                upsert_thread(
                    &mut by_root,
                    eff_root_source,
                    thread_source,
                    eff_root_sid,
                    raw_sid,
                    eff_is_sub,
                    agent,
                    ThreadPhase::Grace,
                    None,
                    0.0,
                    (now - end).max(0),
                    false,
                );
            }
        }

        // 统一实时 Token 速度口径：与顶栏 live_tokens_per_sec 共用 compute_live_rate_summary。
        // 仅当前处于模型调用期（phase == Generating）的线程贡献实时速度；工具/思考/宽限期不冒充实况速度。
        // 单线程 live_tps = 窗口内归属输出 ÷ 窗口内该线程模型活跃并集（含首字总速度口径），会话值在下方并发叠加。
        let live_rate = self.compute_live_rate_summary(filter, self.live_window_sec, now);
        let thread_tps_of = |raw_key: &str| -> f64 {
            if let Some(acc) = live_rate.by_thread.get(raw_key) {
                if !acc.spans.is_empty() {
                    let mut spans = acc.spans.clone();
                    let u_ms = union_span_ms(&mut spans);
                    if u_ms > 0 {
                        return acc.output / (u_ms as f64 / 1000.0);
                    }
                }
            }
            0.0
        };
        for root in by_root.values_mut() {
            if let Some(m) = root.main.as_mut() {
                m.live_tps = if m.phase == ThreadPhase::Generating {
                    thread_tps_of(&m.raw_key)
                } else {
                    0.0
                };
            }
            for t in root.subagents.values_mut() {
                t.live_tps = if t.phase == ThreadPhase::Generating {
                    thread_tps_of(&t.raw_key)
                } else {
                    0.0
                };
            }
        }

        let mut sessions: Vec<LiveSessionStatus> = by_root
            .into_iter()
            .map(|(root_session_id, root)| {
                let main_running = root.main.is_some();
                let mut live_tps = root.main.as_ref().map(|m| m.live_tps).unwrap_or(0.0);
                let mut oldest_ms = root.main.as_ref().map(|m| m.elapsed_ms).unwrap_or(0);
                let mut has_strict = root.main.as_ref().map(|m| m.strict).unwrap_or(false);
                let mut subagent_tps: BTreeMap<String, f64> = BTreeMap::new();
                let mut generating_subagents = 0i64;
                let mut subagents: Vec<LiveSubagentStatus> = Vec::with_capacity(root.subagents.len());
                let mut active_extra_sources: BTreeSet<(u8, String)> = BTreeSet::new();

                for (sid, t) in root.subagents {
                    live_tps += t.live_tps;
                    oldest_ms = oldest_ms.max(t.elapsed_ms);
                    has_strict |= t.strict;
                    if t.phase == ThreadPhase::Generating {
                        generating_subagents += 1;
                    }
                    if t.live_tps > 0.0 || t.phase == ThreadPhase::Generating {
                        subagent_tps.insert(sid.clone(), t.live_tps);
                    }
                    if t.source != root.source {
                        active_extra_sources.insert((delegations::source_sort_rank(&t.source), t.source.clone()));
                    }
                    subagents.push(LiveSubagentStatus {
                        session_id: sid,
                        source: t.source,
                        agent: t.agent,
                        phase: t.phase.as_str().to_string(),
                        tool_name: t.tool_name,
                        live_tps: t.live_tps,
                        elapsed_ms: t.elapsed_ms,
                    });
                }
                let mut participant_sources: Vec<String> = Vec::new();
                if main_running || subagents.iter().any(|s| s.source == root.source) {
                    participant_sources.push(root.source.clone());
                }
                for (_, s) in active_extra_sources {
                    participant_sources.push(s);
                }
                subagents.sort_by(|a, b| {
                    let rank = |p: &str| match p {
                        "generating" => 4,
                        "tool" => 3,
                        "thinking" => 2,
                        _ => 1,
                    };
                    rank(&b.phase)
                        .cmp(&rank(&a.phase))
                        .then_with(|| {
                            b.live_tps
                                .partial_cmp(&a.live_tps)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .then_with(|| a.agent.cmp(&b.agent))
                        .then_with(|| a.session_id.cmp(&b.session_id))
                });

                let active_subagents = subagents.len() as i64;
                let active_subagent_ids: Vec<String> =
                    subagents.iter().map(|s| s.session_id.clone()).collect();
                let main_phase = match &root.main {
                    Some(m) => m.phase.as_str().to_string(),
                    None if active_subagents > 0 => "waiting_subagents".to_string(),
                    None => "idle".to_string(),
                };
                let main_tool_name = root.main.as_ref().and_then(|m| m.tool_name.clone());

                LiveSessionStatus {
                    root_session_id,
                    source: root.source,
                    participant_sources,
                    main_running,
                    active_subagents,
                    generating_subagents,
                    active_subagent_ids,
                    main_phase,
                    main_tool_name,
                    subagents,
                    live_tps,
                    subagent_tps,
                    oldest_ms,
                    is_grace: !has_strict,
                }
            })
            .collect();

        sessions.sort_by(|a, b| {
            a.is_grace
                .cmp(&b.is_grace)
                .then_with(|| {
                    b.live_tps
                        .partial_cmp(&a.live_tps)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.active_subagents.cmp(&a.active_subagents))
                .then_with(|| b.oldest_ms.cmp(&a.oldest_ms))
        });

        let main_active_count = sessions.iter().filter(|s| s.main_running).count() as i64;
        let subagent_active_count: i64 = sessions.iter().map(|s| s.active_subagents).sum();
        let active_conversations = sessions.len() as i64;

        LiveSessionsSummary {
            sampled_at: now,
            total_active_threads: main_active_count + subagent_active_count,
            active_conversations,
            main_active_count,
            subagent_active_count,
            sessions,
        }
    }

    /// 内存级请求日志分页索引（~3–8 ms，绕开 SQLite 44 万行全表 JOIN + COUNT(DISTINCT)）：
    /// 覆盖常规浏览、状态筛选（all/running/completed/error/cancelled）及模型/项目下钻；
    /// 仅当包含全文 search 或显式 session_id 时返回 None 交由 SQL 精准匹配。
    #[allow(clippy::too_many_arguments)]
    pub fn query_request_log_page_ids(
        &mut self,
        range: &Range,
        filter: SourceFilter,
        filters: &RequestLogFilters,
        live_summary: &LiveSessionsSummary,
        page: i64,
        page_size: i64,
        now: i64,
        pricing_path: Option<&Path>,
    ) -> Option<(i64, Vec<String>, RequestLogTotals)> {
        if filters
            .search
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            || filters
                .session_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
        {
            return None;
        }

        const MAX_INFLIGHT_MS: i64 = 10 * 60 * 1000;
        let live_floor = now - MAX_INFLIGHT_MS;
        let status_filter = filters
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all");
        let exact_models: Option<HashSet<String>> = filters.models.as_ref().and_then(|list| {
            let set: HashSet<String> = list
                .iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if set.is_empty() {
                None
            } else {
                Some(set)
            }
        });
        let model_pat = if exact_models.is_some() {
            None
        } else {
            filters
                .model
                .as_deref()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
        };
        let exact_providers: Option<HashSet<String>> = filters.providers.as_ref().and_then(|list| {
            let set: HashSet<String> = list
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if set.is_empty() {
                None
            } else {
                Some(set)
            }
        });
        let proj_pat = filters
            .project
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        let sort_key = RequestSortKey::parse(filters.sort.as_deref());
        let sort_asc = filters.sort_dir.as_deref() == Some("asc");
        let need_agg = sort_key.needs_agg();
        let price_cfg = if sort_key == RequestSortKey::Cost {
            pricing_path.map(pricing::load)
        } else {
            None
        };

        let collab_only = filters.collab_only.unwrap_or(false);
        let live_roots: HashSet<&str> = live_summary
            .sessions
            .iter()
            .map(|s| s.root_session_id.as_str())
            .collect();
        let ag_live_to_root: HashMap<String, String> = if self.loaded_scope.includes_native()
            && filter.includes(SourceId::Antigravity)
            && self.ag_live.available
        {
            let mut map = HashMap::with_capacity(self.ag_live.active.len() * 2);
            for s in &self.ag_live.active {
                let root_key = format!("ag:{}", s.root_session_id);
                map.insert(format!("ag:{}", s.session_id), root_key.clone());
                map.insert(root_key.clone(), root_key);
            }
            map
        } else {
            HashMap::new()
        };

        // root_session_id -> (is_live, last_active_started_at, 排序用聚合, (requests, tokens, errors))
        let mut by_root: HashMap<String, (bool, i64, ReqSortAgg, (i64, i64, i64))> = HashMap::new();
        let has_attr_filters = exact_models.is_some()
            || model_pat.is_some()
            || exact_providers.is_some()
            || proj_pat.is_some();

        for part in &self.partitions {
            if !filter.includes(part.part_id.source()) {
                continue;
            }
            // Others 走请求日志同表「外部调用」页签（get_others_bursts），不进主对话分页
            if part.part_id == PartId::Others {
                continue;
            }
            let n_roots = part.root_session_ids.len();
            if n_roots == 0 {
                continue;
            }
            let model_ok: Vec<bool> = if let Some(set) = &exact_models {
                part.models
                    .iter()
                    .map(|m| set.contains(&m.to_lowercase()))
                    .collect()
            } else if let Some(pat) = &model_pat {
                part.models
                    .iter()
                    .map(|m| m.to_lowercase().contains(pat))
                    .collect()
            } else {
                vec![true; part.models.len()]
            };
            let prov_ok: Vec<bool> = match &exact_providers {
                Some(set) => part
                    .providers
                    .iter()
                    .map(|p| set.contains(p.as_str()))
                    .collect(),
                None => vec![true; part.providers.len()],
            };
            let proj_ok: Vec<bool> = match &proj_pat {
                Some(pat) => part
                    .projects
                    .iter()
                    .map(|p| p.to_lowercase().contains(pat))
                    .collect(),
                None => vec![true; part.projects.len()],
            };

            let mut local_last = vec![i64::MIN; n_roots];
            let mut local_live = vec![false; n_roots];
            let mut local_totals: Vec<(i64, i64, i64)> = vec![(0, 0, 0); n_roots];

            if status_filter != Some("running") {
                for r in part.model_slice(range) {
                    if !r.has_session() {
                        continue;
                    }
                    let status_ok = match status_filter {
                        Some("completed") => r.status == STATUS_COMPLETED,
                        Some("error") => r.status == STATUS_ERROR,
                        Some("cancelled") => r.status == STATUS_CANCELLED,
                        _ => {
                            r.status == STATUS_COMPLETED
                                || r.status == STATUS_ERROR
                                || r.status == STATUS_CANCELLED
                        }
                    };
                    if !status_ok {
                        continue;
                    }
                    if !model_ok
                        .get(r.model_idx as usize)
                        .copied()
                        .unwrap_or(exact_models.is_none() && model_pat.is_none())
                        || !prov_ok
                            .get(r.provider_idx as usize)
                            .copied()
                            .unwrap_or(exact_providers.is_none())
                        || !proj_ok
                            .get(r.project_idx as usize)
                            .copied()
                            .unwrap_or(proj_pat.is_none())
                    {
                        continue;
                    }
                    let ri = r.root_session_idx as usize;
                    if ri < n_roots {
                        if r.started_at > local_last[ri] {
                            local_last[ri] = r.started_at;
                        }
                        let calls = (r.call_count as i64).max(1);
                        local_totals[ri].0 += calls;
                        local_totals[ri].1 += r.input_tokens + r.output_tokens;
                        if r.status == STATUS_ERROR {
                            local_totals[ri].2 += calls;
                        }
                    }
                }
            }

            // 在途运行行（含 Claude 合成在途）：在 all / running 视图下纳入并标记置顶
            if matches!(status_filter, None | Some("running")) && !part.in_flight.is_empty() {
                let hi_now = part.rows.partition_point(|r| r.started_at < now);
                for &inf in &part.in_flight {
                    if inf.started_at < live_floor || inf.started_at >= now {
                        continue;
                    }
                    if let Some(f) = range.from {
                        if inf.started_at < f {
                            continue;
                        }
                    }
                    if let Some(t) = range.to {
                        if inf.started_at > t {
                            continue;
                        }
                    }
                    if !model_ok
                        .get(inf.model_idx as usize)
                        .copied()
                        .unwrap_or(exact_models.is_none() && model_pat.is_none())
                        || !prov_ok
                            .get(inf.provider_idx as usize)
                            .copied()
                            .unwrap_or(exact_providers.is_none())
                    {
                        continue;
                    }
                    // 防僵死二次守卫
                    let lo_after =
                        part.rows[..hi_now].partition_point(|r| r.started_at <= inf.started_at);
                    let superseded = part.rows[lo_after..hi_now]
                        .iter()
                        .any(|r| r.raw_session_idx == inf.raw_session_idx);
                    if superseded {
                        continue;
                    }
                    let ri = inf.root_session_idx as usize;
                    if ri < n_roots {
                        local_live[ri] = true;
                        local_totals[ri].0 += 1;
                        if inf.started_at > local_last[ri] {
                            local_last[ri] = inf.started_at;
                        }
                    }
                }
            }

            // 权威运行态 / 运行中工具 / L2 宽限期活跃根会话：
            // 在 running 筛选（及无额外条件的全量置顶）下即使此刻无 in_flight 模型行也要命中，保证与运行中角标计数一致
            let range_includes_now = range.to.map_or(true, |t| now <= t);
            let no_extra_filters = exact_models.is_none()
                && model_pat.is_none()
                && exact_providers.is_none()
                && proj_pat.is_none();
            if status_filter == Some("running") && no_extra_filters {
                for r in part.model_slice(range) {
                    if !r.has_session() || r.status != STATUS_COMPLETED {
                        continue;
                    }
                    let ri = r.root_session_idx as usize;
                    if ri < n_roots {
                        let rid = &part.root_session_ids[ri];
                        if live_roots.contains(rid.as_str()) {
                            local_live[ri] = true;
                            if r.started_at > local_last[ri] {
                                local_last[ri] = r.started_at;
                            }
                        }
                    }
                }
                // 刚唤醒或尚无 completed 行的权威运行中根会话（只要范围包含当前时刻且已在索引会话表中登记）
                if range_includes_now && !live_roots.is_empty() {
                    for ri in 0..n_roots {
                        let rid = &part.root_session_ids[ri];
                        if !rid.is_empty() && live_roots.contains(rid.as_str()) {
                            local_live[ri] = true;
                            if local_last[ri] == i64::MIN {
                                local_last[ri] = now;
                            }
                        }
                    }
                }
            } else if status_filter.is_none() && no_extra_filters && range_includes_now && !live_roots.is_empty() {
                for ri in 0..n_roots {
                    let rid = &part.root_session_ids[ri];
                    if !rid.is_empty() && live_roots.contains(rid.as_str()) {
                        local_live[ri] = true;
                        if local_last[ri] == i64::MIN {
                            local_last[ri] = now;
                        }
                    }
                }
            }

            // 「运行中」页签：补齐命中的活跃根会话在范围内的已落库请求/Token/模型报错汇总，与展开明细一致
            if status_filter == Some("running") {
                for r in part.model_slice(range) {
                    if !r.has_session() {
                        continue;
                    }
                    if r.status != STATUS_COMPLETED
                        && r.status != STATUS_ERROR
                        && r.status != STATUS_CANCELLED
                    {
                        continue;
                    }
                    let ri = r.root_session_idx as usize;
                    if ri >= n_roots || local_last[ri] == i64::MIN {
                        continue;
                    }
                    if !model_ok
                        .get(r.model_idx as usize)
                        .copied()
                        .unwrap_or(exact_models.is_none() && model_pat.is_none())
                        || !prov_ok
                            .get(r.provider_idx as usize)
                            .copied()
                            .unwrap_or(exact_providers.is_none())
                        || !proj_ok
                            .get(r.project_idx as usize)
                            .copied()
                            .unwrap_or(proj_pat.is_none())
                    {
                        continue;
                    }
                    let calls = (r.call_count as i64).max(1);
                    local_totals[ri].0 += calls;
                    local_totals[ri].1 += r.input_tokens + r.output_tokens;
                    if r.status == STATUS_ERROR {
                        local_totals[ri].2 += calls;
                    }
                }
            }

            // 指标排序：按根会话聚合已结束请求（与列表/悬停卡同口径），仅在点击指标列排序时计算
            let mut local_agg: Vec<ReqSortAgg> = Vec::new();
            if need_agg {
                local_agg = vec![ReqSortAgg::new(); n_roots];
                let compiled: Vec<CompiledPrice> = match &price_cfg {
                    Some(cfg) => part.models.iter().map(|m| CompiledPrice::compile(cfg, m)).collect(),
                    None => Vec::new(),
                };
                for r in part.model_slice(range) {
                    if !r.has_session() {
                        continue;
                    }
                    let status_ok = match status_filter {
                        Some("completed") => r.status == STATUS_COMPLETED,
                        Some("error") => r.status == STATUS_ERROR,
                        Some("cancelled") => r.status == STATUS_CANCELLED,
                        _ => {
                            r.status == STATUS_COMPLETED
                                || r.status == STATUS_ERROR
                                || r.status == STATUS_CANCELLED
                        }
                    };
                    if !status_ok
                        || !model_ok
                            .get(r.model_idx as usize)
                            .copied()
                            .unwrap_or(exact_models.is_none() && model_pat.is_none())
                        || !prov_ok
                            .get(r.provider_idx as usize)
                            .copied()
                            .unwrap_or(exact_providers.is_none())
                        || !proj_ok
                            .get(r.project_idx as usize)
                            .copied()
                            .unwrap_or(proj_pat.is_none())
                    {
                        continue;
                    }
                    let ri = r.root_session_idx as usize;
                    if ri >= n_roots {
                        continue;
                    }
                    let cost = match compiled.get(r.model_idx as usize) {
                        Some(cp) => {
                            let minute = self.time_cache.resolve(r.started_at).minute_of_day;
                            cp.eval(
                                minute,
                                r.input_tokens,
                                r.output_tokens,
                                r.cache_read,
                                r.cache_write,
                                r.call_count as i64,
                            )
                            .cost
                        }
                        None => 0.0,
                    };
                    local_agg[ri].add_row(r, cost, sort_key == RequestSortKey::Flow);
                }
            }

            // 真实工具报错（status='error'，不含 expected_nonzero）：同步计入全量汇总与报错列排序
            if !part.error_tools.is_empty() {
                for &et in part.error_tool_slice(range) {
                    let ri = et.root_session_idx as usize;
                    if ri >= n_roots || local_last[ri] == i64::MIN {
                        continue;
                    }
                    if has_attr_filters {
                        if (et.flags & TOOL_ERR_HAS_ATTR) == 0 {
                            continue;
                        }
                        if !model_ok.get(et.model_idx as usize).copied().unwrap_or(false)
                            || !prov_ok.get(et.provider_idx as usize).copied().unwrap_or(false)
                            || !proj_ok.get(et.project_idx as usize).copied().unwrap_or(false)
                        {
                            continue;
                        }
                    }
                    local_totals[ri].2 += 1;
                    if sort_key == RequestSortKey::Errors && ri < local_agg.len() {
                        local_agg[ri].errors += 1;
                    }
                }
            }

            for ri in 0..n_roots {
                let last = local_last[ri];
                if last == i64::MIN {
                    continue;
                }
                let rid = &part.root_session_ids[ri];
                if rid.is_empty() {
                    continue;
                }
                // 「全部」视图下把已挂载的跨源子会话归并到父根会话（同步贡献置顶与最近活动时间）
                let eff_rid = self
                    .resolve_cross_root(filter, rid, rid, Some(&ag_live_to_root))
                    .map(|(_, resolved_root)| resolved_root)
                    .unwrap_or_else(|| rid.clone());
                let is_live = local_live[ri]
                    || live_roots.contains(rid.as_str())
                    || live_roots.contains(eff_rid.as_str());
                let entry = by_root
                    .entry(eff_rid)
                    .or_insert((false, i64::MIN, ReqSortAgg::new(), (0, 0, 0)));
                entry.0 |= is_live;
                if last > entry.1 {
                    entry.1 = last;
                }
                if let Some(a) = local_agg.get(ri) {
                    entry.2.merge(a);
                }
                let lt = local_totals[ri];
                entry.3 .0 += lt.0;
                entry.3 .1 += lt.1;
                entry.3 .2 += lt.2;
            }
        }

        if collab_only {
            let mut resolved_collab_roots: HashSet<String> = HashSet::new();
            for (parent_root_key, children) in &self.delegations.by_parent_root {
                if let Some(first) = children.first() {
                    if let Some((top_root, _)) = self.resolve_parent_root(
                        &first.parent_source,
                        parent_root_key,
                        Some(&ag_live_to_root),
                    ) {
                        resolved_collab_roots.insert(top_root);
                    }
                }
            }
            by_root.retain(|rid, _| {
                self.delegations.has_collab_for_session(rid)
                    || resolved_collab_roots.contains(rid)
            });
        }

        let total = by_root.len() as i64;
        if total == 0 {
            return Some((0, Vec::new(), RequestLogTotals::default()));
        }
        let mut sum_requests: i64 = 0;
        let mut sum_tokens: i64 = 0;
        let mut sum_errors: i64 = 0;
        for (id, (live, last, _, (reqs, toks, errs))) in &by_root {
            sum_requests += *reqs;
            sum_tokens += *toks;
            sum_errors += *errs;
            if *live {
                let e = self.live_since.entry(id.clone()).or_insert((*last.min(&now), now));
                e.1 = now;
            }
        }
        let totals = RequestLogTotals {
            requests: sum_requests,
            sessions: total,
            tokens: sum_tokens,
            errors: sum_errors,
        };
        self.live_since.retain(|_, (_, seen)| now - *seen <= 90_000);

        let mut sorted: Vec<(String, bool, i64, ReqSortAgg)> = by_root
            .into_iter()
            .map(|(id, (live, last, mut agg, _))| {
                if sort_key == RequestSortKey::Flow {
                    agg.finalize_flow();
                }
                (id, live, last, agg)
            })
            .collect();
        let since = |id: &str| self.live_since.get(id).map(|v| v.0).unwrap_or(i64::MAX);
        let dir = |o: std::cmp::Ordering| if sort_asc { o } else { o.reverse() };
        sorted.sort_by(|a, b| {
            let primary = match sort_key {
                // 默认：运行中置顶（越早进入运行态越靠上），其余按最近活动倒序
                RequestSortKey::Default => b.1.cmp(&a.1).then_with(|| {
                    if a.1 && b.1 {
                        since(&a.0).cmp(&since(&b.0))
                    } else {
                        std::cmp::Ordering::Equal
                    }
                }),
                RequestSortKey::Updated => dir(a.2.cmp(&b.2)),
                _ => {
                    // 无值（如没有首字时间戳）的会话始终排在最后
                    match (a.3.value(sort_key), b.3.value(sort_key)) {
                        (Some(x), Some(y)) => dir(x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => std::cmp::Ordering::Equal,
                    }
                }
            };
            primary.then_with(|| b.2.cmp(&a.2)).then_with(|| a.0.cmp(&b.0))
        });

        let offset = ((page - 1).max(0) * page_size) as usize;
        let limit = page_size.max(1) as usize;
        let page_ids = sorted
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(id, _, _, _)| id)
            .collect();
        Some((total, page_ids, totals))
    }

    /// 统一实时 Token 速度归集（顶栏 `live_tokens_per_sec` 与请求日志 `live_tps` 的唯一共享数据源）：
    /// - 分子：窗口内各请求归属的输出 tokens。DSH 被 `dsh_stream` 覆盖的步骤按真实 chunk 到达桶精确归属
    ///   （在途桶按近期字符系数折算，落库后同桶按官方 `outputTokens` 校准，绝不重复计算）；
    ///   其他已完成行沿用解码段摊分。在途未落库且无实时流数据的请求不盲猜未来产出，落库后自动归入。
    /// - 分母：窗口内全部这些请求（含在途）的模型活跃墙钟并集 `[started_at, end]`（含首字，不含工具执行段）。
    fn compute_live_rate_summary(
        &self,
        filter: SourceFilter,
        window_sec: i64,
        now: i64,
    ) -> LiveRateSummary {
        let window_sec = window_sec.clamp(1, 86_400);
        let window_from = now - window_sec * 1000;
        let lower = window_from - 600_000;

        let mut summary = LiveRateSummary {
            by_source_output: [0.0f64; 8],
            global_spans: Vec::new(),
            global_busy_ms: 0,
            by_thread: HashMap::new(),
        };

        for part in &self.partitions {
            let src_id = part.part_id.source();
            if !filter.includes(src_id) {
                continue;
            }
            let src_idx = part.part_id.source_idx();
            let hi = part.rows.partition_point(|r| r.started_at < now);

            let mut dsh_steps: Vec<(u32, &crate::dsh_live_stream::DshStreamStepSnap)> = Vec::new();
            let mut dsh_covered: HashSet<(u32, i64)> = HashSet::new();
            if part.part_id == PartId::Dsh {
                if let Some(snap) = &self.dsh_stream {
                    let mut raw_map: HashMap<&str, u32> = HashMap::with_capacity(part.raw_session_ids.len());
                    for (i, sid) in part.raw_session_ids.iter().enumerate() {
                        raw_map.insert(sid.as_str(), i as u32);
                    }
                    for step in &snap.steps {
                        let full_id = format!("dsh:{}", step.session_id);
                        if let Some(&ridx) = raw_map.get(full_id.as_str()) {
                            dsh_covered.insert((ridx, step.start_ms));
                            dsh_steps.push((ridx, step));
                        }
                    }
                }
            }

            // A. 分区中已完成且未被 tracker 接管的行：沿用解码段摊分
            let lo = part.rows.partition_point(|r| r.started_at < lower);
            for r in &part.rows[lo..hi] {
                if r.status != STATUS_COMPLETED || r.call_count != 1 {
                    continue;
                }
                if part.part_id == PartId::Dsh
                    && dsh_covered.contains(&(r.raw_session_idx, r.started_at))
                {
                    continue;
                }
                let duration = r.duration().unwrap_or(0);
                let start = r.started_at;
                let end = start + duration;
                if end <= window_from {
                    continue;
                }
                let ttft = r.ttft().unwrap_or(0);
                let row_out = if ttft > 0 && duration > ttft {
                    let ov = overlap_ms(start + ttft, end, window_from, now);
                    if ov <= 0 {
                        0.0
                    } else {
                        r.output_tokens as f64 * (ov as f64 / (duration - ttft) as f64)
                    }
                } else if duration > 0 {
                    let ov = overlap_ms(start, end, window_from, now);
                    if ov <= 0 {
                        0.0
                    } else {
                        r.output_tokens as f64 * (ov as f64 / duration as f64)
                    }
                } else if start >= window_from && start < now {
                    r.output_tokens as f64
                } else {
                    0.0
                };
                summary.by_source_output[src_idx] += row_out;
                let bs = start.max(window_from);
                let be = end.min(now);
                if be > bs {
                    summary.global_spans.push((bs, be));
                    summary.global_busy_ms += be - bs;
                    if let Some(raw_sid) = part.raw_session_ids.get(r.raw_session_idx as usize) {
                        if !raw_sid.is_empty() {
                            let ta = summary.by_thread.entry(raw_sid.clone()).or_default();
                            ta.output += row_out;
                            ta.spans.push((bs, be));
                        }
                    }
                } else if row_out > 0.0 {
                    if let Some(raw_sid) = part.raw_session_ids.get(r.raw_session_idx as usize) {
                        if !raw_sid.is_empty() {
                            summary.by_thread.entry(raw_sid.clone()).or_default().output += row_out;
                        }
                    }
                }
            }

            // B. DSH tracker 覆盖的步骤：按真实到达桶计算窗口内输出，区间按真实 [start, end] 计活跃
            if !dsh_steps.is_empty() {
                for (ridx, step) in &dsh_steps {
                    let start = step.start_ms;
                    let end = step
                        .end_ms
                        .unwrap_or(now)
                        .min(now)
                        .min(start.saturating_add(600_000));
                    if end <= window_from || start >= now {
                        continue;
                    }
                    let mut tok = 0.0f64;
                    let b_lo = step
                        .buckets
                        .partition_point(|&(b, _)| b + crate::dsh_live_stream::BUCKET_MS <= window_from);
                    for &(b, t) in &step.buckets[b_lo..] {
                        if b >= now {
                            break;
                        }
                        let ov = overlap_ms(b, b + crate::dsh_live_stream::BUCKET_MS, window_from, now);
                        if ov > 0 {
                            tok += t * (ov as f64 / crate::dsh_live_stream::BUCKET_MS as f64);
                        }
                    }
                    summary.by_source_output[src_idx] += tok;
                    let bs = start.max(window_from);
                    let be = end.min(now);
                    if let Some(raw_sid) = part.raw_session_ids.get(*ridx as usize) {
                        if !raw_sid.is_empty() {
                            let ta = summary.by_thread.entry(raw_sid.clone()).or_default();
                            ta.output += tok;
                            if be > bs {
                                ta.spans.push((bs, be));
                            }
                        }
                    }
                    if be > bs {
                        summary.global_spans.push((bs, be));
                        summary.global_busy_ms += be - bs;
                    }
                }
            }

            // C. 在途未落库行：补充未被 tracker 覆盖的活跃区间（不加盲猜分子）
            if !part.in_flight.is_empty() {
                for inf in &part.in_flight {
                    if inf.started_at <= 0
                        || inf.started_at >= now
                        || now - inf.started_at > 600_000
                    {
                        continue;
                    }
                    let lo_after = part.rows[..hi].partition_point(|r| r.started_at <= inf.started_at);
                    let superseded = part.rows[lo_after..hi]
                        .iter()
                        .any(|r| r.raw_session_idx == inf.raw_session_idx);
                    if superseded {
                        continue;
                    }
                    if part.part_id == PartId::Dsh
                        && dsh_covered.contains(&(inf.raw_session_idx, inf.started_at))
                    {
                        continue;
                    }
                    let bs = inf.started_at.max(window_from);
                    let be = now;
                    if be > bs {
                        summary.global_spans.push((bs, be));
                        summary.global_busy_ms += be - bs;
                        if let Some(raw_sid) = part.raw_session_ids.get(inf.raw_session_idx as usize) {
                            if !raw_sid.is_empty() {
                                summary
                                    .by_thread
                                    .entry(raw_sid.clone())
                                    .or_default()
                                    .spans
                                    .push((bs, be));
                            }
                        }
                    }
                }
            }
        }

        summary
    }

    /// 按近 15 分钟已完成请求时长 p90 自动建议采样窗口（量化到 30/60/120/180s 阶梯）。
    /// 在调用 `compute_token_rate` 之前执行，避开「当前 30s 窗口内可见请求 p90」的鸡生蛋与幸存者偏差，
    /// 同时保持 `compute_token_rate` 与 `queries::get_token_rate` 的纯函数对账不变式。
    pub fn suggest_rate_window_sec(
        &self,
        filter: SourceFilter,
        floor_sec: i64,
        cap_sec: i64,
        now: i64,
    ) -> i64 {
        const LOOKBACK_MS: i64 = 15 * 60 * 1000;
        const PRE_MARGIN_MS: i64 = 10 * 60 * 1000;
        const STEPS: [i64; 4] = [30, 60, 120, 180];

        let cap = cap_sec.clamp(30, 300);
        let floor = floor_sec.clamp(1, cap);
        let lookback_from = now - LOOKBACK_MS;
        let lower = lookback_from - PRE_MARGIN_MS;

        let mut durations: Vec<i64> = Vec::new();
        for part in &self.partitions {
            if !filter.includes(part.part_id.source()) || part.rows.is_empty() {
                continue;
            }
            let lo = part.rows.partition_point(|r| r.started_at < lower);
            let hi = part.rows.partition_point(|r| r.started_at < now);
            for r in &part.rows[lo..hi] {
                if r.status != STATUS_COMPLETED || r.call_count != 1 {
                    continue;
                }
                let d = r.duration().unwrap_or(0);
                if d <= 0 {
                    continue;
                }
                let end = r.started_at + d;
                if end > lookback_from && end <= now {
                    durations.push(d);
                }
            }
        }
        if durations.len() < 5 {
            return floor;
        }
        durations.sort_unstable();
        let p90_ms = durations[(durations.len() * 9) / 10];
        let p90_sec = (p90_ms + 999) / 1000;
        let target = p90_sec.clamp(floor, cap);
        for s in STEPS {
            if s >= target && s <= cap {
                return s;
            }
        }
        cap
    }

    /// 实时 Token 速度（二分定位 24h 窗口，典型耗时 < 0.05 ms）
    pub fn compute_token_rate(&self, filter: SourceFilter, window_sec: i64, now: i64) -> TokenRate {
        let window_sec = window_sec.clamp(1, 86_400);
        let window_from = now - window_sec * 1000;
        let lower = window_from - 86_400_000;

        #[derive(Default)]
        struct SourceAcc {
            input_in: f64,
            output_in: f64,
            cache_read_in: f64,
            requests: i64,
            sessions: HashSet<u64>,
        }

        let mut input_in = 0.0f64;
        let mut output_in = 0.0f64;
        let mut decode_output_in = 0.0f64;
        let mut cache_read_in = 0.0f64;
        let mut busy_spans: Vec<(i64, i64)> = Vec::new();
        let mut busy_ms_total = 0i64;
        let mut decode_ms_total = 0i64;
        let mut sessions: HashSet<u64> = HashSet::new();
        let mut requests = 0i64;
        let mut by_source: [Option<SourceAcc>; 8] = Default::default();

        for part in &self.partitions {
            let src_id = part.part_id.source();
            if !filter.includes(src_id) || part.rows.is_empty() {
                continue;
            }
            let src_idx = part.part_id.source_idx();
            let src_hi = (src_idx as u64) << 32;
            let lo = part.rows.partition_point(|r| r.started_at < lower);
            let hi = part.rows.partition_point(|r| r.started_at < now);
            for r in &part.rows[lo..hi] {
                if r.status != STATUS_COMPLETED || r.call_count != 1 {
                    continue;
                }
                let duration = r.duration().unwrap_or(0);
                let end = r.started_at + duration;
                if end <= window_from {
                    continue;
                }
                let start = r.started_at;
                let ttft = r.ttft().unwrap_or(0);
                let decode_start = start + ttft;
                let sid_key = src_hi | (r.raw_session_idx as u64);

                requests += 1;
                sessions.insert(sid_key);
                let acc = by_source[src_idx].get_or_insert_with(SourceAcc::default);
                acc.requests += 1;
                acc.sessions.insert(sid_key);

                let input_frac = if ttft <= 0 || ttft >= duration {
                    if start >= window_from && start < now {
                        1.0
                    } else {
                        0.0
                    }
                } else {
                    overlap_ms(start, start + ttft, window_from, now) as f64 / ttft as f64
                };
                let row_input_in = r.input_tokens as f64 * input_frac;
                input_in += row_input_in;
                acc.input_in += row_input_in;
                let row_cache_read_in = r.cache_read as f64 * input_frac;
                cache_read_in += row_cache_read_in;
                acc.cache_read_in += row_cache_read_in;

                if ttft > 0 && duration > ttft {
                    let overlap = overlap_ms(decode_start, end, window_from, now);
                    let frac = overlap as f64 / (duration - ttft) as f64;
                    let row_output_in = r.output_tokens as f64 * frac;
                    output_in += row_output_in;
                    acc.output_in += row_output_in;
                    decode_output_in += row_output_in;
                    decode_ms_total += overlap;
                } else if duration > 0 {
                    // 无 TTFT 或 TTFT >= duration：按整个 [start, end] 线性摊分到总速度，
                    // 避免跨窗口左边界时分子加 0、分母照加；不写入 decode_* 以免解码速度退化为总速度。
                    let overlap = overlap_ms(start, end, window_from, now);
                    let frac = overlap as f64 / duration as f64;
                    let row_output_in = r.output_tokens as f64 * frac;
                    output_in += row_output_in;
                    acc.output_in += row_output_in;
                } else if start >= window_from && start < now {
                    output_in += r.output_tokens as f64;
                    acc.output_in += r.output_tokens as f64;
                }

                let busy_start = start.max(window_from);
                let busy_end = end.min(now);
                if busy_end > busy_start {
                    busy_spans.push((busy_start, busy_end));
                    busy_ms_total += busy_end - busy_start;
                }
            }
        }

        let mut est_busy_spans = busy_spans.clone();
        let mut est_busy_ms_total = busy_ms_total;

        let active_ms = union_span_ms(&mut busy_spans);

        // Phase 2A + 2B：收集 10 分钟内新鲜在途请求，并按模型近期「时长加权解码速率」做严格因果在途估算
        const MAX_INFLIGHT_MS: i64 = 10 * 60 * 1000;
        let mut live_in_flight: Vec<(usize, usize, InFlightRow)> = Vec::new();
        for (pidx, part) in self.partitions.iter().enumerate() {
            let src_id = part.part_id.source();
            if !filter.includes(src_id) || part.in_flight.is_empty() {
                continue;
            }
            let src_idx = part.part_id.source_idx();
            let hi_now = part.rows.partition_point(|r| r.started_at < now);
            for &inf in &part.in_flight {
                if inf.started_at <= 0
                    || inf.started_at >= now
                    || now - inf.started_at > MAX_INFLIGHT_MS
                {
                    continue;
                }
                // 防僵死二次守卫：若同会话已有更晚开始的落库请求，说明该在途记录已被推进覆盖
                let lo_after = part.rows[..hi_now].partition_point(|r| r.started_at <= inf.started_at);
                let superseded = part.rows[lo_after..hi_now]
                    .iter()
                    .any(|r| r.raw_session_idx == inf.raw_session_idx);
                if superseded {
                    continue;
                }
                live_in_flight.push((pidx, src_idx, inf));
            }
        }

        let mut in_flight_requests = 0i64;
        let mut in_flight_oldest_ms: Option<i64> = None;
        let mut in_flight_by_source: Vec<SourceInFlight> = Vec::new();
        let mut estimated_active_ms = active_ms;
        let mut estimated_active_tokens_per_sec: Option<f64> = None;
        let mut estimated_in_flight_output = 0i64;
        let mut estimated_concurrency: Option<f64> = None;

        if !live_in_flight.is_empty() {
            // 仅为存在活跃在途请求的分区构建严格因果的时长加权解码速率表
            let mut rate_tables: HashMap<usize, (HashMap<u16, (f64, i64)>, (f64, i64))> =
                HashMap::new();
            for &(pidx, _, _) in &live_in_flight {
                rate_tables
                    .entry(pidx)
                    .or_insert_with(|| build_causal_model_rates(&self.partitions[pidx], now));
            }

            #[derive(Default)]
            struct InFlightAcc {
                requests: i64,
                oldest_ms: i64,
                est_out: f64,
            }
            let mut inf_by_src: [Option<InFlightAcc>; 8] = Default::default();
            let mut est_in_flight_out = 0.0f64;

            for &(pidx, src_idx, inf) in &live_in_flight {
                let elapsed = (now - inf.started_at).max(0);
                in_flight_requests += 1;
                in_flight_oldest_ms = Some(match in_flight_oldest_ms {
                    Some(cur) => cur.max(elapsed),
                    None => elapsed,
                });
                let ia = inf_by_src[src_idx].get_or_insert_with(InFlightAcc::default);
                ia.requests += 1;
                ia.oldest_ms = ia.oldest_ms.max(elapsed);

                let (per_model, fallback_rate) = &rate_tables[&pidx];
                let (rate_tps, med_ttft_ms) = per_model
                    .get(&inf.model_idx)
                    .copied()
                    .unwrap_or(*fallback_rate);
                let dec_start = inf.started_at + med_ttft_ms;
                let ov_dec = overlap_ms(dec_start, now, window_from, now);
                if ov_dec > 0 && rate_tps > 0.0 {
                    let est_o = rate_tps * (ov_dec as f64 / 1000.0);
                    est_in_flight_out += est_o;
                    ia.est_out += est_o;
                }

                let bs = inf.started_at.max(window_from);
                if now > bs {
                    est_busy_spans.push((bs, now));
                    est_busy_ms_total += now - bs;
                }
            }

            estimated_active_ms = union_span_ms(&mut est_busy_spans);
            let est_active_secs = estimated_active_ms as f64 / 1000.0;
            estimated_in_flight_output = est_in_flight_out.round() as i64;
            if est_active_secs > 0.0 {
                estimated_active_tokens_per_sec =
                    Some((output_in + est_in_flight_out) / est_active_secs);
                estimated_concurrency = Some(est_busy_ms_total as f64 / estimated_active_ms as f64);
            }

            for (sidx, opt) in inf_by_src.into_iter().enumerate() {
                if let Some(ia) = opt {
                    in_flight_by_source.push(SourceInFlight {
                        source: source_from_index(sidx).as_str().to_string(),
                        requests: ia.requests,
                        oldest_ms: ia.oldest_ms,
                        estimated_output_tokens: ia.est_out.round() as i64,
                        estimated_tokens_per_sec: if est_active_secs > 0.0 {
                            ia.est_out / est_active_secs
                        } else {
                            0.0
                        },
                    });
                }
            }
        }

        let input_tokens = input_in.round() as i64;
        let output_tokens = output_in.round() as i64;
        let cache_read_tokens = cache_read_in.round() as i64;
        let secs = window_sec as f64;
        let active_secs = active_ms as f64 / 1000.0;
        let decode_secs = decode_ms_total as f64 / 1000.0;

        // 统一实时口径：含在途的窗口分子与含在途忙碌墙钟并集分母（DSH 在途来自真实流式到达桶）
        let lr = self.compute_live_rate_summary(filter, window_sec, now);
        let mut lr_spans = lr.global_spans;
        let live_active_ms = union_span_ms(&mut lr_spans);
        let live_active_secs = live_active_ms as f64 / 1000.0;
        let live_output_total: f64 = lr.by_source_output.iter().sum();

        // 0..8 已按 zcode → codex → dsh → claude → antigravity → hermes → mimo 固定顺序排列
        // 凡对统一口径分子有贡献的来源都必须出现在 by_source 中，保证 Σ live_tokens_per_sec == live_tokens_per_sec
        let mut by_source_vec = Vec::new();
        for (sidx, opt) in by_source.into_iter().enumerate() {
            let has_live = lr.by_source_output[sidx] > 0.0;
            if opt.is_some() || has_live {
                let acc = opt.unwrap_or_default();
                by_source_vec.push(SourceRate {
                    source: source_from_index(sidx).as_str().to_string(),
                    output_tokens: acc.output_in.round() as i64,
                    input_tokens: acc.input_in.round() as i64,
                    cache_read_tokens: acc.cache_read_in.round() as i64,
                    tokens_per_sec: if active_secs > 0.0 {
                        acc.output_in / active_secs
                    } else {
                        0.0
                    },
                    live_output_tokens: lr.by_source_output[sidx].round() as i64,
                    live_tokens_per_sec: if live_active_secs > 0.0 {
                        lr.by_source_output[sidx] / live_active_secs
                    } else {
                        0.0
                    },
                    requests: acc.requests,
                    sessions: acc.sessions.len() as i64,
                });
            }
        }

        TokenRate {
            window_sec,
            window_from,
            sampled_at: now,
            tokens: input_tokens + output_tokens,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            tokens_per_sec: (input_in + output_in) / secs,
            output_tokens_per_sec: output_in / secs,
            active_ms,
            active_tokens_per_sec: if active_secs > 0.0 {
                output_in / active_secs
            } else {
                0.0
            },
            decode_tokens_per_sec: if decode_secs > 0.0 {
                decode_output_in / decode_secs
            } else {
                0.0
            },
            concurrency: if active_ms > 0 {
                busy_ms_total as f64 / active_ms as f64
            } else {
                0.0
            },
            requests,
            sessions: sessions.len() as i64,
            by_source: by_source_vec,
            in_flight_requests,
            in_flight_oldest_ms,
            in_flight_by_source,
            estimated_active_ms,
            estimated_active_tokens_per_sec,
            estimated_in_flight_output,
            estimated_concurrency,
            live_output_tokens: live_output_total.round() as i64,
            live_active_ms,
            live_tokens_per_sec: if live_active_secs > 0.0 {
                live_output_total / live_active_secs
            } else {
                0.0
            },
            live_concurrency: if live_active_ms > 0 {
                lr.global_busy_ms as f64 / live_active_ms as f64
            } else {
                0.0
            },
        }
    }

    /// 按需粒度趋势查询（如 2–14 天下钻到小时，或 >500 天跨度）：直接走内存（~2–10 ms）
    pub fn query_trend(
        &mut self,
        range: &Range,
        filter: SourceFilter,
        pricing_path: &Path,
        granularity: Option<TrendGranularity>,
    ) -> Vec<TrendPoint> {
        let earliest = if range.from.is_some() {
            None
        } else {
            self.earliest_timestamp(filter)
        };
        let buckets = resolve_buckets(range, earliest, granularity);
        let cfg = pricing::load(pricing_path);
        let mut by_idx: HashMap<u32, TrendBucketAcc> = HashMap::new();
        let mut source_flow: HashMap<(u32, usize), Vec<(i64, i64)>> = HashMap::new();

        for part_idx in 0..PART_COUNT {
            let part = &self.partitions[part_idx];
            if !filter.includes(part.part_id.source()) {
                continue;
            }
            let rows = part.model_slice(range);
            if rows.is_empty() {
                continue;
            }
            let src_idx = part.part_id.source_idx();
            let compiled: Vec<CompiledPrice> = part
                .models
                .iter()
                .map(|m| CompiledPrice::compile(&cfg, m))
                .collect();
            let mut local_flow: HashMap<u32, Vec<(i64, i64)>> = HashMap::new();
            for r in rows {
                if r.status != STATUS_COMPLETED {
                    continue;
                }
                let rt = self.time_cache.resolve(r.started_at);
                let bidx = bucket_index_of(rt, buckets.grain);
                let calls = r.call_count as i64;
                let rc = compiled[r.model_idx as usize].eval(
                    rt.minute_of_day,
                    r.input_tokens,
                    r.output_tokens,
                    r.cache_read,
                    r.cache_write,
                    calls,
                );
                let tb = by_idx.entry(bidx).or_default();
                tb.cost += rc.cost;
                tb.source_cost[src_idx] += rc.cost;
                if !r.has_session() {
                    continue;
                }
                let (sp_dur, sp_out) = match r.duration() {
                    Some(d) if d > 0 => (d, r.output_tokens),
                    _ => (0, 0),
                };
                if sp_dur > 0 {
                    push_flow_interval(
                        local_flow.entry(bidx).or_default(),
                        r.started_at,
                        r.started_at.saturating_add(sp_dur),
                    );
                }
                let (dec_dur, dec_out) = match (r.duration(), r.ttft()) {
                    (Some(d), Some(t)) if d > t && d - t >= r.output_tokens => {
                        (d - t, r.output_tokens)
                    }
                    _ => (0, 0),
                };
                let tok = r.input_tokens + r.output_tokens;
                tb.input += r.input_tokens;
                tb.output += r.output_tokens;
                tb.cache_read += r.cache_read;
                tb.cache_create += r.cache_write;
                tb.speed_out += sp_out;
                tb.speed_dur += sp_dur;
                tb.decode_out += dec_out;
                tb.decode_dur += dec_dur;
                tb.source_seen[src_idx] = true;
                tb.source_tokens[src_idx] += tok;
                tb.source_speed_out[src_idx] += sp_out;
                tb.source_speed_dur[src_idx] += sp_dur;
                tb.source_decode_out[src_idx] += dec_out;
                tb.source_decode_dur[src_idx] += dec_dur;
                if let Some(t) = r.ttft() {
                    tb.source_ttft_sum[src_idx] += t;
                    tb.source_ttft_cnt[src_idx] += 1;
                }
                tb.source_cache_read[src_idx] += r.cache_read;
                tb.source_prompt_tokens[src_idx] += r.input_tokens + r.cache_write.max(0);
            }
            for (bidx, segs) in local_flow {
                source_flow
                    .entry((bidx, src_idx))
                    .or_default()
                    .extend(segs);
            }
        }

        let mut by_key: BTreeMap<String, TrendPoint> = BTreeMap::new();
        for (bidx, acc) in by_idx {
            if !acc.source_seen.iter().any(|&s| s) {
                continue;
            }
            let b = self.bucket_string(bidx, buckets.grain).to_string();
            let mut by_source = BTreeMap::new();
            let mut sources_map = BTreeMap::new();
            for s in 0..8 {
                if !acc.source_seen[s] {
                    continue;
                }
                let sname = source_from_index(s).as_str().to_string();
                let tok = acc.source_tokens[s];
                if tok > 0 {
                    by_source.insert(sname.clone(), tok);
                }
                let flow_active_ms = flow_segments_total_ms(
                    source_flow.remove(&(bidx, s)).unwrap_or_default(),
                );
                sources_map.insert(
                    sname,
                    TokenCost {
                        tokens: tok,
                        cost: acc.source_cost[s],
                        tokens_per_sec: weighted_tokens_per_sec(
                            acc.source_speed_out[s],
                            Some(acc.source_speed_dur[s]),
                        ),
                        decode_tokens_per_sec: weighted_tokens_per_sec(
                            acc.source_decode_out[s],
                            Some(acc.source_decode_dur[s]),
                        ),
                        flow_tokens_per_sec: weighted_flow_tokens_per_sec(
                            acc.source_speed_out[s],
                            flow_active_ms,
                        ),
                        avg_ttft_ms: avg_round(acc.source_ttft_sum[s], acc.source_ttft_cnt[s]),
                        cache_hit_rate: calc_hit_rate(
                            acc.source_cache_read[s],
                            acc.source_prompt_tokens[s],
                        ),
                        speed_output_tokens: acc.source_speed_out[s],
                        speed_duration_ms: acc.source_speed_dur[s],
                        decode_output_tokens: acc.source_decode_out[s],
                        decode_duration_ms: acc.source_decode_dur[s],
                        flow_output_tokens: acc.source_speed_out[s],
                        flow_active_ms,
                        ttft_sum_ms: acc.source_ttft_sum[s],
                        ttft_count: acc.source_ttft_cnt[s],
                        cache_read_tokens: acc.source_cache_read[s],
                        prompt_tokens: acc.source_prompt_tokens[s],
                    },
                );
            }
            let point_cost: f64 = sources_map.values().map(|v| v.cost).sum();
            by_key.insert(
                b.clone(),
                TrendPoint {
                    bucket: b,
                    input_tokens: acc.input,
                    output_tokens: acc.output,
                    cache_read_tokens: acc.cache_read,
                    cache_create_tokens: acc.cache_create,
                    tokens_per_sec: weighted_tokens_per_sec(acc.speed_out, Some(acc.speed_dur)),
                    decode_tokens_per_sec: weighted_tokens_per_sec(
                        acc.decode_out,
                        Some(acc.decode_dur),
                    ),
                    cost: point_cost,
                    by_source,
                    sources: sources_map,
                    speed_output_tokens: acc.speed_out,
                    speed_duration_ms: acc.speed_dur,
                    decode_output_tokens: acc.decode_out,
                    decode_duration_ms: acc.decode_dur,
                },
            );
        }
        let filled = fill_buckets(buckets.from, buckets.to, buckets.grain, |b| {
            by_key.get(b).cloned().unwrap_or_else(|| empty_trend_point(b))
        });
        if filled.is_empty() {
            by_key.into_values().collect()
        } else {
            filled
        }
    }

    pub fn query_trend_by_model(
        &mut self,
        range: &Range,
        filter: SourceFilter,
        pricing_path: &Path,
        granularity: Option<TrendGranularity>,
    ) -> Vec<ModelTrendPoint> {
        let earliest = if range.from.is_some() {
            None
        } else {
            self.earliest_timestamp(filter)
        };
        let buckets = resolve_buckets(range, earliest, granularity);
        let cfg = pricing::load(pricing_path);
        let mut by_idx: HashMap<u32, HashMap<String, SeriesAcc>> = HashMap::new();

        for part_idx in 0..PART_COUNT {
            let part = &self.partitions[part_idx];
            if !filter.includes(part.part_id.source()) {
                continue;
            }
            let rows = part.model_slice(range);
            if rows.is_empty() {
                continue;
            }
            let compiled: Vec<CompiledPrice> = part
                .models
                .iter()
                .map(|m| CompiledPrice::compile(&cfg, m))
                .collect();
            let mut local: HashMap<(u32, u16), SeriesAcc> = HashMap::new();
            for r in rows {
                if r.status != STATUS_COMPLETED {
                    continue;
                }
                let rt = self.time_cache.resolve(r.started_at);
                let bidx = bucket_index_of(rt, buckets.grain);
                let calls = r.call_count as i64;
                let rc = compiled[r.model_idx as usize].eval(
                    rt.minute_of_day,
                    r.input_tokens,
                    r.output_tokens,
                    r.cache_read,
                    r.cache_write,
                    calls,
                );
                let acc = local.entry((bidx, r.model_idx)).or_default();
                acc.cost += rc.cost;
                if !r.has_session() {
                    continue;
                }
                acc.has_session_row = true;
                acc.tokens += r.input_tokens + r.output_tokens;
                if let Some(d) = r.duration() {
                    if d > 0 {
                        acc.speed_dur += d;
                        acc.speed_out += r.output_tokens;
                        push_flow_interval(
                            &mut acc.flow_segs,
                            r.started_at,
                            r.started_at.saturating_add(d),
                        );
                    }
                    if let Some(t) = r.ttft() {
                        if d > t && d - t >= r.output_tokens {
                            acc.decode_dur += d - t;
                            acc.decode_out += r.output_tokens;
                        }
                    }
                }
                if let Some(t) = r.ttft() {
                    acc.ttft_sum += t;
                    acc.ttft_cnt += 1;
                }
                acc.cache_read += r.cache_read;
                acc.prompt_tokens += r.input_tokens + r.cache_write.max(0);
            }
            for ((bidx, mi), acc) in local {
                by_idx
                    .entry(bidx)
                    .or_default()
                    .entry(part.models[mi as usize].clone())
                    .or_default()
                    .merge(&acc);
            }
        }

        let mut by_key: BTreeMap<String, BTreeMap<String, TokenCost>> = BTreeMap::new();
        for (bidx, m_map) in by_idx {
            let b = self.bucket_string(bidx, buckets.grain).to_string();
            let mut out = BTreeMap::new();
            for (model_id, acc) in m_map {
                if acc.has_session_row {
                    out.insert(model_id, acc.into_token_cost());
                }
            }
            if !out.is_empty() {
                by_key.insert(b, out);
            }
        }
        let filled = fill_buckets(buckets.from, buckets.to, buckets.grain, |b| ModelTrendPoint {
            bucket: b.to_string(),
            models: by_key.get(b).cloned().unwrap_or_default(),
        });
        if filled.is_empty() {
            by_key
                .into_iter()
                .map(|(bucket, models)| ModelTrendPoint { bucket, models })
                .collect()
        } else {
            filled
        }
    }

    pub fn query_trend_by_provider(
        &mut self,
        range: &Range,
        filter: SourceFilter,
        pricing_path: &Path,
        granularity: Option<TrendGranularity>,
    ) -> Vec<ProviderTrendPoint> {
        let earliest = if range.from.is_some() {
            None
        } else {
            self.earliest_timestamp(filter)
        };
        let buckets = resolve_buckets(range, earliest, granularity);
        let cfg = pricing::load(pricing_path);
        let mut by_idx: HashMap<u32, HashMap<String, SeriesAcc>> = HashMap::new();

        for part_idx in 0..PART_COUNT {
            let part = &self.partitions[part_idx];
            if !filter.includes(part.part_id.source()) {
                continue;
            }
            let rows = part.model_slice(range);
            if rows.is_empty() {
                continue;
            }
            let compiled: Vec<CompiledPrice> = part
                .models
                .iter()
                .map(|m| CompiledPrice::compile(&cfg, m))
                .collect();
            let mut local: HashMap<(u32, u16), SeriesAcc> = HashMap::new();
            for r in rows {
                if r.status != STATUS_COMPLETED {
                    continue;
                }
                let rt = self.time_cache.resolve(r.started_at);
                let bidx = bucket_index_of(rt, buckets.grain);
                let calls = r.call_count as i64;
                let rc = compiled[r.model_idx as usize].eval(
                    rt.minute_of_day,
                    r.input_tokens,
                    r.output_tokens,
                    r.cache_read,
                    r.cache_write,
                    calls,
                );
                let acc = local.entry((bidx, r.provider_idx)).or_default();
                acc.cost += rc.cost;
                if !r.has_session() {
                    continue;
                }
                acc.has_session_row = true;
                acc.tokens += r.input_tokens + r.output_tokens;
                if let Some(d) = r.duration() {
                    if d > 0 {
                        acc.speed_dur += d;
                        acc.speed_out += r.output_tokens;
                        push_flow_interval(
                            &mut acc.flow_segs,
                            r.started_at,
                            r.started_at.saturating_add(d),
                        );
                    }
                    if let Some(t) = r.ttft() {
                        if d > t && d - t >= r.output_tokens {
                            acc.decode_dur += d - t;
                            acc.decode_out += r.output_tokens;
                        }
                    }
                }
                if let Some(t) = r.ttft() {
                    acc.ttft_sum += t;
                    acc.ttft_cnt += 1;
                }
                acc.cache_read += r.cache_read;
                acc.prompt_tokens += r.input_tokens + r.cache_write.max(0);
            }
            for ((bidx, pri), acc) in local {
                by_idx
                    .entry(bidx)
                    .or_default()
                    .entry(part.providers[pri as usize].clone())
                    .or_default()
                    .merge(&acc);
            }
        }

        let mut by_key: BTreeMap<String, BTreeMap<String, TokenCost>> = BTreeMap::new();
        for (bidx, p_map) in by_idx {
            let b = self.bucket_string(bidx, buckets.grain).to_string();
            let mut out = BTreeMap::new();
            for (pid, acc) in p_map {
                if acc.has_session_row {
                    out.insert(pid, acc.into_token_cost());
                }
            }
            if !out.is_empty() {
                by_key.insert(b, out);
            }
        }
        let filled = fill_buckets(buckets.from, buckets.to, buckets.grain, |b| {
            ProviderTrendPoint {
                bucket: b.to_string(),
                providers: by_key.get(b).cloned().unwrap_or_default(),
            }
        });
        if filled.is_empty() {
            by_key
                .into_iter()
                .map(|(bucket, providers)| ProviderTrendPoint { bucket, providers })
                .collect()
        } else {
            filled
        }
    }

    /// 设置页价格估算：直接走内存引擎，通常 < 2 ms
    pub fn estimate_cost(&mut self, range: &Range, cfg: &PricingConfig, model_id: &str) -> f64 {
        let compiled = CompiledPrice::compile(cfg, model_id);
        if !compiled.priced {
            return 0.0;
        }
        let mut total = 0.0f64;
        for part_idx in 0..PART_COUNT {
            let part = &self.partitions[part_idx];
            let Some(target_idx) = part.models.iter().position(|m| m == model_id) else {
                continue;
            };
            let target_u16 = target_idx as u16;
            for r in part.model_slice(range) {
                if r.status == STATUS_COMPLETED && r.has_session() && r.model_idx == target_u16 {
                    let minute = if compiled.peak.is_some() {
                        self.time_cache.resolve(r.started_at).minute_of_day
                    } else {
                        0
                    };
                    total += compiled
                        .eval(
                            minute,
                            r.input_tokens,
                            r.output_tokens,
                            r.cache_read,
                            r.cache_write,
                            r.call_count as i64,
                        )
                        .cost;
                }
            }
        }
        total
    }

    fn bucket_string(&self, bidx: u32, grain: TrendGranularity) -> &str {
        match grain {
            TrendGranularity::Hour => &self.time_cache.hour_buckets[bidx as usize],
            TrendGranularity::Day => &self.time_cache.days[bidx as usize].day_str,
            TrendGranularity::Week => &self.time_cache.weeks[bidx as usize],
            TrendGranularity::Month => &self.time_cache.months[bidx as usize],
        }
    }
}

#[inline]
fn bucket_index_of(rt: ResolvedTime, grain: TrendGranularity) -> u32 {
    match grain {
        TrendGranularity::Hour => rt.hour_bucket_idx,
        TrendGranularity::Day => rt.day_idx,
        TrendGranularity::Week => rt.week_idx as u32,
        TrendGranularity::Month => rt.month_idx as u32,
    }
}

/// 请求日志排序键（与前端 RequestLog 列头一一对应）
#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestSortKey {
    Default,
    Updated,
    Started,
    Calls,
    Errors,
    Tokens,
    Ttft,
    Hit,
    Speed,
    Flow,
    Cost,
}

impl RequestSortKey {
    fn parse(s: Option<&str>) -> Self {
        match s.map(str::trim) {
            Some("updated") => Self::Updated,
            Some("started") => Self::Started,
            Some("calls") => Self::Calls,
            Some("errors") => Self::Errors,
            Some("tokens") => Self::Tokens,
            Some("ttft") => Self::Ttft,
            Some("hit") => Self::Hit,
            Some("speed") => Self::Speed,
            Some("flow") => Self::Flow,
            Some("cost") => Self::Cost,
            _ => Self::Default,
        }
    }

    fn needs_agg(self) -> bool {
        !matches!(self, Self::Default | Self::Updated)
    }
}

/// 根会话排序聚合：口径与前端 groupStats 一致（速度/流速/首字只计已完成请求）
#[derive(Clone)]
struct ReqSortAgg {
    calls: i64,
    errors: i64,
    tokens: i64,
    input: i64,
    read: i64,
    write: i64,
    out_done: i64,
    dur_done: i64,
    flow_intervals: Vec<(i64, i64)>,
    flow_active_ms: i64,
    ttft_sum: i64,
    ttft_n: i64,
    first: i64,
    cost: f64,
}

impl ReqSortAgg {
    fn new() -> Self {
        ReqSortAgg {
            calls: 0,
            errors: 0,
            tokens: 0,
            input: 0,
            read: 0,
            write: 0,
            out_done: 0,
            dur_done: 0,
            flow_intervals: Vec::new(),
            flow_active_ms: 0,
            ttft_sum: 0,
            ttft_n: 0,
            first: i64::MAX,
            cost: 0.0,
        }
    }

    #[inline]
    fn add_row(&mut self, r: &CompactModelRow, cost: f64, track_flow: bool) {
        let calls = (r.call_count as i64).max(1);
        self.calls += calls;
        if r.status == STATUS_ERROR {
            self.errors += calls;
        }
        self.tokens += r.input_tokens + r.output_tokens;
        self.input += r.input_tokens;
        self.read += r.cache_read;
        self.write += r.cache_write;
        if r.started_at < self.first {
            self.first = r.started_at;
        }
        self.cost += cost;
        if r.status == STATUS_COMPLETED {
            if r.flags & FLAG_HAS_DURATION != 0 && r.duration_ms > 0 {
                self.out_done += r.output_tokens;
                self.dur_done += r.duration_ms;
                if track_flow {
                    self.flow_intervals
                        .push((r.started_at, r.started_at + r.duration_ms));
                }
            }
            if r.flags & FLAG_HAS_TTFT != 0 {
                self.ttft_sum += r.ttft_ms;
                self.ttft_n += 1;
            }
        }
    }

    fn merge(&mut self, o: &ReqSortAgg) {
        self.calls += o.calls;
        self.errors += o.errors;
        self.tokens += o.tokens;
        self.input += o.input;
        self.read += o.read;
        self.write += o.write;
        self.out_done += o.out_done;
        self.dur_done += o.dur_done;
        if !o.flow_intervals.is_empty() {
            self.flow_intervals.extend_from_slice(&o.flow_intervals);
        }
        self.ttft_sum += o.ttft_sum;
        self.ttft_n += o.ttft_n;
        self.first = self.first.min(o.first);
        self.cost += o.cost;
    }

    fn finalize_flow(&mut self) {
        self.flow_active_ms = union_span_ms(&mut self.flow_intervals);
    }

    fn value(&self, key: RequestSortKey) -> Option<f64> {
        match key {
            RequestSortKey::Started => (self.first != i64::MAX).then_some(self.first as f64),
            RequestSortKey::Calls => Some(self.calls as f64),
            RequestSortKey::Errors => (self.errors > 0).then_some(self.errors as f64),
            RequestSortKey::Tokens => Some(self.tokens as f64),
            RequestSortKey::Ttft => (self.ttft_n > 0).then(|| self.ttft_sum as f64 / self.ttft_n as f64),
            RequestSortKey::Hit => {
                let denom = self.input + self.write.max(0);
                (denom > 0).then(|| self.read as f64 / denom as f64)
            }
            RequestSortKey::Speed => (self.dur_done > 0).then(|| self.out_done as f64 / (self.dur_done as f64 / 1000.0)),
            RequestSortKey::Flow => weighted_flow_tokens_per_sec(self.out_done, self.flow_active_ms),
            RequestSortKey::Cost => Some(self.cost),
            RequestSortKey::Default | RequestSortKey::Updated => None,
        }
    }
}

struct CompiledPrice {
    priced: bool,
    is_cny: bool,
    base_in: f64,
    base_out: f64,
    base_read: f64,
    base_write: f64,
    peak: Option<PeakPricing>,
    long_context: Option<LongContextPrice>,
}

impl CompiledPrice {
    fn compile(cfg: &PricingConfig, model_id: &str) -> Self {
        let Some(entry) = cfg.models.get(model_id) else {
            return CompiledPrice {
                priced: false,
                is_cny: false,
                base_in: 0.0,
                base_out: 0.0,
                base_read: 0.0,
                base_write: 0.0,
                peak: None,
                long_context: None,
            };
        };
        let is_cny = pricing::is_cny_currency(entry.currency.as_deref());
        // 不计价:与 pricing.rs::row_cost_at_minute_for_calls 同口径——priced 为 true 才不会进
        // unpriced_models 集合;四项 base 归 0 让 eval 自然算出 0 费用。必须先于全 0 判定。
        if entry.exempt == Some(true) {
            return CompiledPrice {
                priced: true,
                is_cny,
                base_in: 0.0,
                base_out: 0.0,
                base_read: 0.0,
                base_write: 0.0,
                peak: None,
                long_context: None,
            };
        }
        if entry.input == 0.0
            && entry.output == 0.0
            && entry.cache_read == 0.0
            && entry.cache_write == 0.0
        {
            return CompiledPrice {
                priced: false,
                is_cny,
                base_in: 0.0,
                base_out: 0.0,
                base_read: 0.0,
                base_write: 0.0,
                peak: None,
                long_context: None,
            };
        }
        let k = cfg.currency_ratio(entry.currency.as_deref());
        CompiledPrice {
            priced: true,
            is_cny,
            base_in: entry.input * k,
            base_out: entry.output * k,
            base_read: entry.cache_read * k,
            base_write: entry.cache_write * k,
            peak: entry.peak.clone(),
            long_context: entry.long_context.clone(),
        }
    }

    #[inline]
    fn eval(
        &self,
        minute: i64,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_create_tokens: i64,
        call_count: i64,
    ) -> pricing::RowCost {
        if !self.priced {
            return pricing::RowCost {
                cost: 0.0,
                saving: 0.0,
                priced: false,
                is_cny: self.is_cny,
            };
        }
        let mut q = (self.base_in, self.base_out, self.base_read, self.base_write);
        if let Some(p) = &self.peak {
            if p.multiplier > 0.0 && p.multiplier.is_finite() && pricing::is_peak_minute(p, minute)
            {
                let m = p.multiplier;
                q = (q.0 * m, q.1 * m, q.2 * m, q.3 * m);
            }
        }
        if let Some(lc) = &self.long_context {
            let calls = call_count.max(1);
            let per_call_input = input_tokens / calls;
            if lc.threshold_tokens > 0 && per_call_input >= lc.threshold_tokens {
                let m = if lc.multiplier > 0.0 && lc.multiplier.is_finite() {
                    lc.multiplier
                } else {
                    1.0
                };
                q = (q.0 * m, q.1 * m, q.2 * m, q.3 * m);
            }
        }
        let miss = (input_tokens - cache_read_tokens).max(0) as f64;
        let read = cache_read_tokens.max(0) as f64;
        let cost = (miss * q.0
            + output_tokens.max(0) as f64 * q.1
            + read * q.2
            + cache_create_tokens.max(0) as f64 * q.3)
            / 1e6;
        let saving = read * (q.0 - q.2).max(0.0) / 1e6;
        pricing::RowCost {
            cost,
            saving,
            priced: true,
            is_cny: self.is_cny,
        }
    }
}

// ---- 中间累加结构 ----

#[derive(Default)]
struct TrendBucketAcc {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_create: i64,
    cost: f64,
    speed_out: i64,
    speed_dur: i64,
    decode_out: i64,
    decode_dur: i64,
    source_seen: [bool; 8],
    source_tokens: [i64; 8],
    source_cost: [f64; 8],
    source_speed_out: [i64; 8],
    source_speed_dur: [i64; 8],
    source_decode_out: [i64; 8],
    source_decode_dur: [i64; 8],
    source_ttft_sum: [i64; 8],
    source_ttft_cnt: [i64; 8],
    source_cache_read: [i64; 8],
    source_prompt_tokens: [i64; 8],
}

#[derive(Default)]
struct MonthBucketAcc {
    requests: i64,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_create: i64,
    cost: f64,
    speed_out: i64,
    speed_dur: i64,
    decode_out: i64,
    decode_dur: i64,
    source_seen: [bool; 8],
    source_tokens: [i64; 8],
    source_cost: [f64; 8],
    source_speed_out: [i64; 8],
    source_speed_dur: [i64; 8],
    source_decode_out: [i64; 8],
    source_decode_dur: [i64; 8],
    source_ttft_sum: [i64; 8],
    source_ttft_cnt: [i64; 8],
    source_cache_read: [i64; 8],
    source_prompt_tokens: [i64; 8],
}

fn calc_hit_rate(cache_read: i64, prompt_tokens: i64) -> Option<f64> {
    if prompt_tokens > 0 {
        Some(((cache_read as f64 / prompt_tokens as f64) * 100.0).clamp(0.0, 100.0))
    } else {
        None
    }
}

/// 追加一个区间到「按 start 升序且互不重叠」的合并段列表；输入行在单次分区扫描中按
/// started_at 升序到达，因此 O(1) 均摊即可维护并集段，避免为每个请求长期保存原始区间。
fn push_flow_interval(segs: &mut Vec<(i64, i64)>, start: i64, end: i64) {
    if end <= start {
        return;
    }
    if let Some(last) = segs.last_mut() {
        if start <= last.1 {
            if end > last.1 {
                last.1 = end;
            }
            return;
        }
    }
    segs.push((start, end));
}

/// 合并两组已排序且互不重叠的区间段。
fn merge_flow_segments(a: &[(i64, i64)], b: &[(i64, i64)]) -> Vec<(i64, i64)> {
    if a.is_empty() {
        return b.to_vec();
    }
    if b.is_empty() {
        return a.to_vec();
    }
    let mut out: Vec<(i64, i64)> = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        let seg = if j >= b.len() || (i < a.len() && a[i].0 <= b[j].0) {
            let s = a[i];
            i += 1;
            s
        } else {
            let s = b[j];
            j += 1;
            s
        };
        if let Some(last) = out.last_mut() {
            if seg.0 <= last.1 {
                if seg.1 > last.1 {
                    last.1 = seg.1;
                }
                continue;
            }
        }
        out.push(seg);
    }
    out
}

/// 计算区间段并集总时长（毫秒）；入参可能由多个分区拼接，先按 start 排序再合并。
fn flow_segments_total_ms(mut segs: Vec<(i64, i64)>) -> i64 {
    if segs.is_empty() {
        return 0;
    }
    segs.sort_unstable_by_key(|&(s, _)| s);
    let mut total = 0i64;
    let (mut cur_s, mut cur_e) = segs[0];
    for &(s, e) in &segs[1..] {
        if s <= cur_e {
            if e > cur_e {
                cur_e = e;
            }
        } else {
            total += cur_e - cur_s;
            cur_s = s;
            cur_e = e;
        }
    }
    total += cur_e - cur_s;
    total
}

#[derive(Default, Clone)]
struct SeriesAcc {
    has_session_row: bool,
    tokens: i64,
    cost: f64,
    speed_out: i64,
    speed_dur: i64,
    decode_out: i64,
    decode_dur: i64,
    ttft_sum: i64,
    ttft_cnt: i64,
    cache_read: i64,
    prompt_tokens: i64,
    /// 流速分母：本系列请求活跃墙钟并集段（每个分区扫描内按 started_at 有序累积）
    flow_segs: Vec<(i64, i64)>,
}

impl SeriesAcc {
    fn merge(&mut self, other: &SeriesAcc) {
        self.has_session_row |= other.has_session_row;
        self.tokens += other.tokens;
        self.cost += other.cost;
        self.speed_out += other.speed_out;
        self.speed_dur += other.speed_dur;
        self.decode_out += other.decode_out;
        self.decode_dur += other.decode_dur;
        self.ttft_sum += other.ttft_sum;
        self.ttft_cnt += other.ttft_cnt;
        self.cache_read += other.cache_read;
        self.prompt_tokens += other.prompt_tokens;
        self.flow_segs = merge_flow_segments(&self.flow_segs, &other.flow_segs);
    }

    fn into_token_cost(self) -> TokenCost {
        let flow_active_ms = flow_segments_total_ms(self.flow_segs);
        TokenCost {
            tokens: self.tokens,
            cost: self.cost,
            tokens_per_sec: weighted_tokens_per_sec(self.speed_out, Some(self.speed_dur)),
            decode_tokens_per_sec: weighted_tokens_per_sec(self.decode_out, Some(self.decode_dur)),
            flow_tokens_per_sec: weighted_flow_tokens_per_sec(self.speed_out, flow_active_ms),
            avg_ttft_ms: avg_round(self.ttft_sum, self.ttft_cnt),
            cache_hit_rate: calc_hit_rate(self.cache_read, self.prompt_tokens),
            speed_output_tokens: self.speed_out,
            speed_duration_ms: self.speed_dur,
            decode_output_tokens: self.decode_out,
            decode_duration_ms: self.decode_dur,
            flow_output_tokens: self.speed_out,
            flow_active_ms,
            ttft_sum_ms: self.ttft_sum,
            ttft_count: self.ttft_cnt,
            cache_read_tokens: self.cache_read,
            prompt_tokens: self.prompt_tokens,
        }
    }
}

#[derive(Default, Clone)]
struct ModelAcc {
    requests: i64,
    sessions: HashSet<u32>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_create: i64,
    speed_dur: i64,
    speed_out: i64,
    decode_dur: i64,
    decode_out: i64,
    ttft_sum: i64,
    ttft_cnt: i64,
    cost: f64,
}

impl ModelAcc {
    fn merge(&mut self, other: ModelAcc) {
        self.requests += other.requests;
        self.sessions.extend(other.sessions);
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_create += other.cache_create;
        self.speed_dur += other.speed_dur;
        self.speed_out += other.speed_out;
        self.decode_dur += other.decode_dur;
        self.decode_out += other.decode_out;
        self.ttft_sum += other.ttft_sum;
        self.ttft_cnt += other.ttft_cnt;
        self.cost += other.cost;
    }
}

#[derive(Default, Clone)]
struct AgentAcc {
    requests: i64,
    sessions: HashSet<u32>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_create: i64,
    speed_dur: i64,
    speed_out: i64,
    decode_dur: i64,
    decode_out: i64,
    ttft_sum: i64,
    ttft_cnt: i64,
}

impl AgentAcc {
    fn merge(&mut self, other: AgentAcc) {
        self.requests += other.requests;
        self.sessions.extend(other.sessions);
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_create += other.cache_create;
        self.speed_dur += other.speed_dur;
        self.speed_out += other.speed_out;
        self.decode_dur += other.decode_dur;
        self.decode_out += other.decode_out;
        self.ttft_sum += other.ttft_sum;
        self.ttft_cnt += other.ttft_cnt;
    }
}

#[derive(Default, Clone)]
struct ProjectAcc {
    requests: i64,
    sessions: HashSet<u64>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_create: i64,
    speed_dur: i64,
    speed_out: i64,
    decode_dur: i64,
    decode_out: i64,
    ttft_sum: i64,
    ttft_cnt: i64,
    cost_total: f64,
    cost_cny_usd: f64,
    by_source: [i64; 8],
}

impl ProjectAcc {
    fn merge(&mut self, other: ProjectAcc) {
        self.requests += other.requests;
        self.sessions.extend(other.sessions);
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_create += other.cache_create;
        self.speed_dur += other.speed_dur;
        self.speed_out += other.speed_out;
        self.decode_dur += other.decode_dur;
        self.decode_out += other.decode_out;
        self.ttft_sum += other.ttft_sum;
        self.ttft_cnt += other.ttft_cnt;
        self.cost_total += other.cost_total;
        self.cost_cny_usd += other.cost_cny_usd;
        for s in 0..8 {
            self.by_source[s] += other.by_source[s];
        }
    }
}

#[derive(Default, Clone)]
struct ProviderAcc {
    requests: i64,
    sessions: HashSet<u32>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_create: i64,
    speed_dur: i64,
    speed_out: i64,
    decode_dur: i64,
    decode_out: i64,
    ttft_sum: i64,
    ttft_cnt: i64,
}

impl ProviderAcc {
    fn merge(&mut self, other: ProviderAcc) {
        self.requests += other.requests;
        self.sessions.extend(other.sessions);
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_create += other.cache_create;
        self.speed_dur += other.speed_dur;
        self.speed_out += other.speed_out;
        self.decode_dur += other.decode_dur;
        self.decode_out += other.decode_out;
        self.ttft_sum += other.ttft_sum;
        self.ttft_cnt += other.ttft_cnt;
    }
}

#[derive(Default, Clone)]
struct ProvModelAcc {
    requests: i64,
    sessions: HashSet<u32>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_create: i64,
    speed_dur: i64,
    speed_out: i64,
    decode_dur: i64,
    decode_out: i64,
    ttft_sum: i64,
    ttft_cnt: i64,
    cost: f64,
}

impl ProvModelAcc {
    fn merge(&mut self, other: ProvModelAcc) {
        self.requests += other.requests;
        self.sessions.extend(other.sessions);
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_create += other.cache_create;
        self.speed_dur += other.speed_dur;
        self.speed_out += other.speed_out;
        self.decode_dur += other.decode_dur;
        self.decode_out += other.decode_out;
        self.ttft_sum += other.ttft_sum;
        self.ttft_cnt += other.ttft_cnt;
        self.cost += other.cost;
    }
}

#[derive(Default, Clone)]
struct LatAcc {
    seen: bool,
    durations: Vec<i64>,
    ttfts: Vec<i64>,
    output_sum: i64,
    duration_sum: i64,
    decode_output_sum: i64,
    decode_duration_sum: i64,
}

impl LatAcc {
    fn merge(&mut self, mut other: LatAcc) {
        self.seen |= other.seen;
        self.durations.append(&mut other.durations);
        self.ttfts.append(&mut other.ttfts);
        self.output_sum += other.output_sum;
        self.duration_sum += other.duration_sum;
        self.decode_output_sum += other.decode_output_sum;
        self.decode_duration_sum += other.decode_duration_sum;
    }
}

#[derive(Default, Clone)]
struct ToolAcc {
    calls: i64,
    errors: i64,
    cancelled: i64,
    dur_sum: i64,
    dur_cnt: i64,
    max_ms: Option<i64>,
}

impl ToolAcc {
    fn merge(&mut self, other: &ToolAcc) {
        self.calls += other.calls;
        self.errors += other.errors;
        self.cancelled += other.cancelled;
        self.dur_sum += other.dur_sum;
        self.dur_cnt += other.dur_cnt;
        if let Some(om) = other.max_ms {
            self.max_ms = Some(self.max_ms.map_or(om, |m| m.max(om)));
        }
    }
}

// ---- SQLite 单遍加载器 ----

fn open_index_ro(index_path: &Path) -> Result<Connection, AppError> {
    let conn = Connection::open_with_flags(
        index_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .or_else(|_| Connection::open(index_path))
    .map_err(|e| {
        AppError::Unavailable(format!("无法打开索引库 {}: {e}", index_path.display()))
    })?;
    let _ = conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;");
    Ok(conn)
}

fn load_session_table(
    conn: &Connection,
    table: &str,
    prefix: &str,
    scope: DataScope,
    bench_target: Option<&str>,
) -> Result<SessionTable, AppError> {
    let mut tbl = SessionTable::default();
    let mut rows_vec: Vec<(String, Option<String>, Option<String>)> = Vec::new();

    let mut collect = |sql: &str, bind_target: Option<&str>| {
        let Ok(mut st) = conn.prepare(sql) else { return };
        let mapped = if let Some(target) = bind_target {
            st.query_map(rusqlite::params![target], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?))
            })
        } else {
            // 无绑定参数与有绑定参数分支类型不同，分别收集
            let mut out = Vec::new();
            if let Ok(mut q) = st.query([]) {
                while let Ok(Some(r)) = q.next() {
                    if let (Ok(id), Ok(parent), Ok(dir)) =
                        (r.get::<_, String>(0), r.get::<_, Option<String>>(1), r.get::<_, Option<String>>(2))
                    {
                        out.push((id, parent, dir));
                    }
                }
            }
            rows_vec.extend(out);
            return;
        };
        if let Ok(rows) = mapped {
            for row in rows.flatten() {
                rows_vec.push(row);
            }
        }
    };

    if table == "others_session" {
        let filter = match scope {
            DataScope::All => "",
            DataScope::Benchmark => " WHERE id LIKE 'bench:%'",
            DataScope::Native => " WHERE id NOT LIKE 'bench:%'",
        };
        collect(&format!("SELECT id, parent_id, directory FROM others_session{filter}"), None);
    } else {
        if scope.includes_native() {
            collect(&format!("SELECT id, parent_id, directory FROM {table}"), None);
        }
        if scope.includes_benchmark() {
            if let Some(target) = bench_target {
                collect(
                    "SELECT id, parent_id, directory FROM bench_session WHERE target_source = ?1",
                    Some(target),
                );
            }
        }
    }
    rows_vec.sort_by(|a, b| a.0.cmp(&b.0));
    rows_vec.dedup_by(|a, b| a.0 == b.0);

    let mut hasher = DefaultHasher::new();
    for (id, parent_id, dir) in rows_vec {
        id.hash(&mut hasher);
        parent_id.hash(&mut hasher);
        dir.hash(&mut hasher);
        let raw_key = format!("{prefix}{id}");
        let next_raw = tbl.raw_ids.len() as u32;
        tbl.raw_ids.entry(raw_key).or_insert(next_raw);
        let root_key = match &parent_id {
            Some(pid) => format!("{prefix}{pid}"),
            None => format!("{prefix}{id}"),
        };
        let next_root = tbl.root_ids.len() as u32;
        tbl.root_ids.entry(root_key).or_insert(next_root);
        tbl.by_id.insert(id, (parent_id, dir));
    }
    tbl.hash = hasher.finish();
    Ok(tbl)
}

fn load_partition(
    index_path: &Path,
    part_id: PartId,
    version: u64,
    zcode_sessions: &SessionTable,
    scope: DataScope,
) -> Result<PartitionData, AppError> {
    let conn = open_index_ro(index_path)?;

    let (sess_table, mu_table, tu_table, prefix, has_call_count, bench_target) = match part_id {
        PartId::ZcodeLive => (
            None,
            "zcode_live_model_usage",
            "zcode_live_tool_usage",
            "zc:",
            false,
            None,
        ),
        PartId::ZcodeHistory => (
            None,
            "zcode_history_model_usage",
            "zcode_history_tool_usage",
            "zc:",
            false,
            Some("zcode"),
        ),
        PartId::Codex => (
            Some("codex_session"),
            "codex_model_usage",
            "codex_tool_usage",
            "cx:",
            false,
            Some("codex"),
        ),
        PartId::Dsh => (
            Some("dsh_session"),
            "dsh_model_usage",
            "dsh_tool_usage",
            "dsh:",
            false,
            Some("dsh"),
        ),
        PartId::Claude => (
            Some("claude_session"),
            "claude_model_usage",
            "claude_tool_usage",
            "cc:",
            false,
            Some("claude"),
        ),
        PartId::Antigravity => (
            Some("antigravity_session"),
            "antigravity_model_usage",
            "antigravity_tool_usage",
            "ag:",
            false,
            Some("antigravity"),
        ),
        PartId::Hermes => (
            Some("hermes_session"),
            "hermes_model_usage",
            "hermes_tool_usage",
            "hm:",
            true,
            None,
        ),
        PartId::Mimo => (
            Some("mimo_session"),
            "mimo_model_usage",
            "mimo_tool_usage",
            "mm:",
            false,
            None,
        ),
        PartId::Others => (
            Some("others_session"),
            "others_model_usage",
            "others_tool_usage",
            "ot:",
            false,
            None,
        ),
    };

    let owned_sessions;
    let sessions: &SessionTable = if let Some(stbl) = sess_table {
        owned_sessions = load_session_table(&conn, stbl, prefix, scope, bench_target)?;
        &owned_sessions
    } else {
        zcode_sessions
    };

    let mut part = PartitionData::empty(part_id);
    part.loaded_version = version;

    // 字符串表去重索引
    let mut model_intern: HashMap<String, u16> = HashMap::new();
    let mut prov_intern: HashMap<String, u16> = HashMap::new();
    let mut agent_intern: HashMap<Option<String>, u16> = HashMap::new();
    let mut proj_intern: HashMap<String, u32> = HashMap::new();
    let mut extra_roots: HashMap<String, u32> = HashMap::new();
    let mut extra_raws: HashMap<String, u32> = HashMap::new();
    let mut raw_agent_map: HashMap<u32, String> = HashMap::new();

    // 预插入空字符串作为 project 0（供孤儿行占位）
    proj_intern.insert(String::new(), 0);
    part.projects.push(String::new());

    let call_col = if has_call_count { "call_count" } else { "1" };
    // 仅 Claude 分区追踪每会话最新落库 started_at，用于 O(1) 筛出尾部未匹配的 claude_api_request
    let mut claude_max_mu_start: HashMap<String, i64> = HashMap::new();
    let native_mu_select = format!(
        "SELECT session_id, model_id, provider_id, agent, status,
                started_at, duration_ms, time_to_first_token_ms,
                input_tokens, output_tokens, reasoning_tokens,
                cache_read_input_tokens, cache_creation_input_tokens,
                retry_count, cancelled_by_user, context_exceeded,
                error_type, error_code, error_message, {call_col}
         FROM {mu_table}"
    );
    let bench_mu_select = |target: &str| {
        format!(
            "SELECT session_id, model_id, provider_id, agent, status,
                    started_at, duration_ms, time_to_first_token_ms,
                    input_tokens, output_tokens, reasoning_tokens,
                    cache_read_input_tokens, cache_creation_input_tokens,
                    retry_count, cancelled_by_user, context_exceeded,
                    error_type, error_code, error_message, 1
             FROM bench_model_usage WHERE target_source = '{target}'"
        )
    };
    let mu_sql = if part_id == PartId::Others {
        let scope_where = match scope {
            DataScope::All => "",
            DataScope::Benchmark => " WHERE session_id LIKE 'bench:%'",
            DataScope::Native => " WHERE session_id NOT LIKE 'bench:%'",
        };
        format!("{native_mu_select}{scope_where}")
    } else {
        match (scope, bench_target) {
            (DataScope::Native, _) => native_mu_select,
            (DataScope::Benchmark, Some(target)) => bench_mu_select(target),
            (DataScope::Benchmark, None) => format!("{native_mu_select} WHERE 0"),
            (DataScope::All, Some(target)) => {
                format!("{native_mu_select} UNION ALL {}", bench_mu_select(target))
            }
            (DataScope::All, None) => native_mu_select,
        }
    };
    if let Ok(mut st) = conn.prepare(&mu_sql) {
        let mut q = st.query([])?;
        while let Some(r) = q.next()? {
            let sid: String = r.get(0)?;
            let model_id: String = r.get(1)?;
            let raw_prov: String = r.get(2)?;
            let agent: Option<String> = r.get(3)?;
            let status_str: String = r.get(4)?;
            let started_at: i64 = r.get(5)?;
            let duration_opt: Option<i64> = r.get(6)?;
            let ttft_opt: Option<i64> = r.get(7)?;
            let input_tokens: i64 = r.get::<_, Option<i64>>(8)?.unwrap_or(0);
            let output_opt: Option<i64> = r.get(9)?;
            let output_tokens: i64 = output_opt.unwrap_or(0);
            let reasoning_tokens: i64 = r.get::<_, Option<i64>>(10)?.unwrap_or(0);
            let cache_read: i64 = r.get::<_, Option<i64>>(11)?.unwrap_or(0);
            let cache_write: i64 = r.get::<_, Option<i64>>(12)?.unwrap_or(0);
            let retry_count: i64 = r.get::<_, Option<i64>>(13)?.unwrap_or(0);
            let cancelled_by_user: i64 = r.get::<_, Option<i64>>(14)?.unwrap_or(0);
            let context_exceeded: i64 = r.get::<_, Option<i64>>(15)?.unwrap_or(0);
            let call_count: i64 = r.get::<_, Option<i64>>(19)?.unwrap_or(1);

            if part_id == PartId::Claude {
                let entry = claude_max_mu_start.entry(sid.clone()).or_insert(0);
                if started_at > *entry {
                    *entry = started_at;
                }
            }

            if status_str == "running" {
                let (_, raw_session_idx, root_session_idx, _) =
                    sessions.resolve(prefix, &sid, &mut extra_roots, &mut extra_raws);
                if let Some(ref a) = agent {
                    let trimmed = a.trim();
                    if !trimmed.is_empty() && trimmed != "main" {
                        raw_agent_map.insert(raw_session_idx, trimmed.to_string());
                    }
                }
                let is_subagent = sessions
                    .by_id
                    .get(&sid)
                    .and_then(|x| x.0.as_ref())
                    .is_some();
                let model_idx = if let Some(&idx) = model_intern.get(&model_id) {
                    idx
                } else {
                    let idx = part.models.len() as u16;
                    part.models.push(model_id);
                    model_intern.insert(part.models[idx as usize].clone(), idx);
                    idx
                };
                let prov_prefixed = format!("{prefix}{raw_prov}");
                let provider_idx = if let Some(&idx) = prov_intern.get(&prov_prefixed) {
                    idx
                } else {
                    let idx = part.providers.len() as u16;
                    part.providers.push(prov_prefixed.clone());
                    prov_intern.insert(prov_prefixed, idx);
                    idx
                };
                part.in_flight.push(InFlightRow {
                    started_at,
                    raw_session_idx,
                    root_session_idx,
                    model_idx,
                    provider_idx,
                    is_subagent,
                });
                continue;
            }

            let status = match status_str.as_str() {
                "completed" => STATUS_COMPLETED,
                "error" => STATUS_ERROR,
                "cancelled" => STATUS_CANCELLED,
                _ => STATUS_OTHER,
            };

            let error_idx = if status == STATUS_ERROR || status == STATUS_CANCELLED {
                let error_type: Option<String> = r.get(16)?;
                let error_code: Option<String> = r.get(17)?;
                let error_message: Option<String> = r.get(18)?;
                let idx = part.errors.len() as u32;
                part.errors.push(ErrorInfo {
                    error_type,
                    error_code,
                    error_message,
                });
                idx
            } else {
                NO_ERROR_IDX
            };

            let (has_sess, raw_session_idx, root_session_idx, proj_dir_opt) =
                sessions.resolve(prefix, &sid, &mut extra_roots, &mut extra_raws);
            if let Some(ref a) = agent {
                let trimmed = a.trim();
                if !trimmed.is_empty() && trimmed != "main" {
                    raw_agent_map.insert(raw_session_idx, trimmed.to_string());
                }
            }
            let project_idx = match proj_dir_opt {
                Some(d) => {
                    if let Some(&idx) = proj_intern.get(d) {
                        idx
                    } else {
                        let idx = part.projects.len() as u32;
                        part.projects.push(d.to_string());
                        proj_intern.insert(d.to_string(), idx);
                        idx
                    }
                }
                None => 0,
            };

            let model_idx = if let Some(&idx) = model_intern.get(&model_id) {
                idx
            } else {
                let idx = part.models.len() as u16;
                part.models.push(model_id.clone());
                model_intern.insert(model_id, idx);
                idx
            };

            let prov_prefixed = format!("{prefix}{raw_prov}");
            let provider_idx = if let Some(&idx) = prov_intern.get(&prov_prefixed) {
                idx
            } else {
                let idx = part.providers.len() as u16;
                part.providers.push(prov_prefixed.clone());
                prov_intern.insert(prov_prefixed, idx);
                idx
            };

            let agent_idx = if let Some(&idx) = agent_intern.get(&agent) {
                idx
            } else {
                let idx = part.agents.len() as u16;
                part.agents.push(agent.clone());
                agent_intern.insert(agent, idx);
                idx
            };

            let mut flags = 0u8;
            if has_sess {
                flags |= FLAG_HAS_SESSION;
            }
            if duration_opt.is_some() {
                flags |= FLAG_HAS_DURATION;
            }
            if ttft_opt.is_some() {
                flags |= FLAG_HAS_TTFT;
            }
            if output_opt.is_some() {
                flags |= FLAG_HAS_OUTPUT;
            }
            if retry_count > 0 {
                flags |= FLAG_RETRIED;
            }
            if cancelled_by_user != 0 {
                flags |= FLAG_CANCELLED_BY_USER;
            }
            if context_exceeded != 0 {
                flags |= FLAG_CTX_EXCEEDED;
            }

            part.rows.push(CompactModelRow {
                started_at,
                duration_ms: duration_opt.unwrap_or(0),
                ttft_ms: ttft_opt.unwrap_or(0),
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cache_read,
                cache_write,
                call_count: call_count.clamp(0, i32::MAX as i64) as i32,
                raw_session_idx,
                root_session_idx,
                project_idx,
                error_idx,
                model_idx,
                provider_idx,
                agent_idx,
                status,
                flags,
            });
        }
    }
    part.rows.sort_unstable_by_key(|r| r.started_at);

    // Claude 在途感知：线性扫描 claude_api_request（每会话只留最新一条），仅对晚于最新落库行的极少数候选校验 request_ref。
    // 该表是原生实时表，Benchmark-only 范围下必须跳过，避免把原生在途调用漏进 benchmark 视图。
    if part_id == PartId::Claude && scope.includes_native() {
        let mut latest_api_by_sess: HashMap<String, (String, i64, String)> = HashMap::new();
        if let Ok(mut st) = conn.prepare(
            "SELECT id, session_id, started_at, COALESCE(model, 'unknown') FROM claude_api_request",
        ) {
            if let Ok(mut q) = st.query([]) {
                while let Ok(Some(r)) = q.next() {
                    let (Ok(id), Ok(sid), Ok(started_at), Ok(model)) = (
                        r.get::<_, String>(0),
                        r.get::<_, String>(1),
                        r.get::<_, i64>(2),
                        r.get::<_, String>(3),
                    ) else {
                        continue;
                    };
                    match latest_api_by_sess.get_mut(&sid) {
                        Some(cur) => {
                            if started_at >= cur.1 {
                                *cur = (id, started_at, model);
                            }
                        }
                        None => {
                            latest_api_by_sess.insert(sid, (id, started_at, model));
                        }
                    }
                }
            }
        }
        if !latest_api_by_sess.is_empty() {
            let mut check_ref = conn
                .prepare("SELECT 1 FROM claude_model_usage WHERE request_ref = ?1 LIMIT 1")
                .ok();
            for (sid, (req_id, started_at, model_id)) in latest_api_by_sess {
                let max_mu = claude_max_mu_start.get(&sid).copied().unwrap_or(0);
                if started_at < max_mu {
                    continue;
                }
                let matched = check_ref
                    .as_mut()
                    .and_then(|st| st.query_row([&req_id], |_| Ok(())).ok())
                    .is_some();
                if matched {
                    continue;
                }
                let (_, raw_session_idx, root_session_idx, _) =
                    sessions.resolve(prefix, &sid, &mut extra_roots, &mut extra_raws);
                let is_subagent = sessions
                    .by_id
                    .get(&sid)
                    .and_then(|x| x.0.as_ref())
                    .is_some();
                let model_idx = if let Some(&idx) = model_intern.get(&model_id) {
                    idx
                } else {
                    let idx = part.models.len() as u16;
                    part.models.push(model_id);
                    model_intern.insert(part.models[idx as usize].clone(), idx);
                    idx
                };
                let prov_prefixed = "cc:anthropic".to_string();
                let provider_idx = if let Some(&idx) = prov_intern.get(&prov_prefixed) {
                    idx
                } else {
                    let idx = part.providers.len() as u16;
                    part.providers.push(prov_prefixed.clone());
                    prov_intern.insert(prov_prefixed, idx);
                    idx
                };
                part.in_flight.push(InFlightRow {
                    started_at,
                    raw_session_idx,
                    root_session_idx,
                    model_idx,
                    provider_idx,
                    is_subagent,
                });
            }
        }
    }

    // 加载 tool_usage（顺手将极少数 status='running'/'pending' 行提取到 active_tools，CompactToolRow 体积零增长）
    let mut tool_intern: HashMap<String, u16> = HashMap::new();
    let has_tool_session = if matches!(scope, DataScope::Benchmark) && bench_target.is_some() {
        true
    } else {
        conn.prepare(&format!("PRAGMA table_info({tu_table})"))
            .and_then(|mut st| {
                let cols = st.query_map([], |r| r.get::<_, String>(1))?;
                Ok(cols.flatten().any(|c| c == "session_id"))
            })
            .unwrap_or(false)
    };
    let native_tool_select = if has_tool_session {
        format!("SELECT tool_name, status, started_at, duration_ms, COALESCE(session_id, '') FROM {tu_table}")
    } else {
        format!("SELECT tool_name, status, started_at, duration_ms FROM {tu_table}")
    };
    let bench_tool_select = |target: &str| {
        if has_tool_session {
            format!("SELECT tool_name, status, started_at, duration_ms, session_id FROM bench_tool_usage WHERE target_source = '{target}'")
        } else {
            format!("SELECT tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source = '{target}'")
        }
    };
    let tu_sql = if part_id == PartId::Others {
        let scope_where = match scope {
            DataScope::All => "",
            DataScope::Benchmark => " WHERE session_id LIKE 'bench:%'",
            DataScope::Native => " WHERE session_id NOT LIKE 'bench:%'",
        };
        format!("{native_tool_select}{scope_where}")
    } else {
        match (scope, bench_target) {
            (DataScope::Native, _) => native_tool_select,
            (DataScope::Benchmark, Some(target)) => bench_tool_select(target),
            (DataScope::Benchmark, None) => format!("{native_tool_select} WHERE 0"),
            (DataScope::All, Some(target)) => {
                format!("{native_tool_select} UNION ALL {}", bench_tool_select(target))
            }
            (DataScope::All, None) => native_tool_select,
        }
    };
    if let Ok(mut st) = conn.prepare(&tu_sql) {
        let mut q = st.query([])?;
        while let Some(r) = q.next()? {
            let tool_name: String = r.get(0)?;
            let status_str: String = r.get(1)?;
            let started_at: i64 = r.get(2)?;
            let duration_opt: Option<i64> = r.get(3)?;
            let tool_name_idx = if let Some(&idx) = tool_intern.get(&tool_name) {
                idx
            } else {
                let idx = part.tool_names.len() as u16;
                part.tool_names.push(tool_name.clone());
                tool_intern.insert(tool_name, idx);
                idx
            };
            if has_tool_session && (status_str == "running" || status_str == "pending") {
                if let Ok(sid) = r.get::<_, String>(4) {
                    if !sid.is_empty() {
                        let (_, raw_session_idx, root_session_idx, _) =
                            sessions.resolve(prefix, &sid, &mut extra_roots, &mut extra_raws);
                        let is_subagent = sessions
                            .by_id
                            .get(&sid)
                            .and_then(|x| x.0.as_ref())
                            .is_some();
                        part.active_tools.push(ActiveToolRow {
                            started_at,
                            raw_session_idx,
                            root_session_idx,
                            tool_name_idx,
                            is_subagent,
                        });
                    }
                }
            } else if has_tool_session && status_str == "error" {
                if let Ok(sid) = r.get::<_, String>(4) {
                    if !sid.is_empty() {
                        let (_, raw_session_idx, root_session_idx, _) =
                            sessions.resolve(prefix, &sid, &mut extra_roots, &mut extra_raws);
                        part.error_tools.push(ToolErrorRow {
                            started_at,
                            raw_session_idx,
                            root_session_idx,
                            model_idx: 0,
                            provider_idx: 0,
                            agent_idx: 0,
                            project_idx: 0,
                            flags: 0,
                        });
                    }
                }
            }
            let status = match status_str.as_str() {
                "error" => TOOL_STATUS_ERROR,
                "cancelled" => TOOL_STATUS_CANCELLED,
                _ => TOOL_STATUS_OTHER,
            };
            part.tools.push(CompactToolRow {
                started_at,
                duration_ms: duration_opt.unwrap_or(0),
                tool_name_idx,
                status,
                has_duration: duration_opt.is_some(),
            });
        }
    }
    part.tools.sort_unstable_by_key(|r| r.started_at);
    part.error_tools.sort_unstable_by_key(|r| r.started_at);

    // 预解析每条真实工具报错归属的模型/供应商/代理/项目（同 raw_session 内最近前置模型调用，
    // 找不到更早的则兜底最早一条；仅对存在工具报错的会话建立索引，查询热路径 O(1) 零分配）。
    if !part.error_tools.is_empty() && !part.rows.is_empty() {
        let mut by_raw: HashMap<u32, Vec<usize>> = HashMap::new();
        for et in &part.error_tools {
            by_raw.entry(et.raw_session_idx).or_default();
        }
        for (idx, r) in part.rows.iter().enumerate() {
            if let Some(list) = by_raw.get_mut(&r.raw_session_idx) {
                list.push(idx);
            }
        }
        for list in by_raw.values_mut() {
            list.sort_by(|&a, &b| {
                let ra = &part.rows[a];
                let rb = &part.rows[b];
                ra.started_at
                    .cmp(&rb.started_at)
                    .then_with(|| {
                        part.models[ra.model_idx as usize]
                            .cmp(&part.models[rb.model_idx as usize])
                    })
                    .then_with(|| {
                        part.providers[ra.provider_idx as usize]
                            .cmp(&part.providers[rb.provider_idx as usize])
                    })
                    .then_with(|| {
                        part.agents[ra.agent_idx as usize]
                            .as_deref()
                            .unwrap_or("")
                            .cmp(part.agents[rb.agent_idx as usize].as_deref().unwrap_or(""))
                    })
            });
        }
        for et in &mut part.error_tools {
            let Some(list) = by_raw.get(&et.raw_session_idx) else {
                continue;
            };
            if list.is_empty() {
                continue;
            }
            let pos = list.partition_point(|&ri| part.rows[ri].started_at <= et.started_at);
            let matched = &part.rows[if pos > 0 { list[pos - 1] } else { list[0] }];
            et.model_idx = matched.model_idx;
            et.provider_idx = matched.provider_idx;
            et.agent_idx = matched.agent_idx;
            et.project_idx = matched.project_idx;
            et.flags = TOOL_ERR_HAS_ATTR
                | if matched.has_session() {
                    TOOL_ERR_HAS_SESSION
                } else {
                    0
                };
        }
    }

    // 反向索引 raw/root session idx -> 带前缀字符串（约数千项，供实时运行态秒级查表）
    let total_raws = sessions.raw_ids.len() + extra_raws.len();
    part.raw_session_ids = vec![String::new(); total_raws];
    for (k, &idx) in sessions.raw_ids.iter().chain(extra_raws.iter()) {
        if let Some(slot) = part.raw_session_ids.get_mut(idx as usize) {
            *slot = k.clone();
        }
    }
    part.raw_session_agents = vec![None; total_raws];
    for (idx, a) in raw_agent_map {
        if let Some(slot) = part.raw_session_agents.get_mut(idx as usize) {
            *slot = Some(a);
        }
    }
    part.root_session_ids = vec![String::new(); sessions.root_ids.len() + extra_roots.len()];
    part.root_session_index.reserve(part.root_session_ids.len());
    for (k, &idx) in sessions.root_ids.iter().chain(extra_roots.iter()) {
        if let Some(slot) = part.root_session_ids.get_mut(idx as usize) {
            *slot = k.clone();
            part.root_session_index.insert(k.clone(), idx);
        }
    }
    // 反向子→顶层根映射：仅记录带 parent_id 的子会话，供嵌套子智能体跨源委托 O(1) 归并到顶层根
    for (raw_id, (parent_opt, _)) in &sessions.by_id {
        let Some(first_parent) = parent_opt.as_deref() else {
            continue;
        };
        let mut cur = first_parent;
        let mut hops = 0u8;
        while hops < 16 {
            let Some((Some(next_parent), _)) = sessions.by_id.get(cur) else {
                break;
            };
            if next_parent.is_empty() || next_parent == cur || next_parent == raw_id {
                break;
            }
            cur = next_parent.as_str();
            hops += 1;
        }
        let top_root_key = format!("{prefix}{cur}");
        if let Some(&ridx) = part.root_session_index.get(&top_root_key) {
            part.session_to_root_index
                .insert(format!("{prefix}{raw_id}"), ridx);
        } else {
            let direct_key = format!("{prefix}{first_parent}");
            if let Some(&ridx) = part.root_session_index.get(&direct_key) {
                part.session_to_root_index
                    .insert(format!("{prefix}{raw_id}"), ridx);
            }
        }
    }

    Ok(part)
}

// ---- 工具函数（口径与 queries.rs 逐字一致） ----

struct Buckets {
    from: i64,
    to: i64,
    grain: TrendGranularity,
}

fn resolve_buckets(
    range: &Range,
    earliest: Option<i64>,
    granularity: Option<TrendGranularity>,
) -> Buckets {
    let to = range.to.unwrap_or_else(crate::queries::now_ms);
    let from = range.from.or(earliest).unwrap_or(to - 7 * 86_400_000);
    let fill_to = if range.to.is_some() && to > from {
        let is_midnight = Local
            .timestamp_millis_opt(to)
            .single()
            .map(|dt| {
                dt.hour() == 0 && dt.minute() == 0 && dt.second() == 0 && dt.nanosecond() == 0
            })
            .unwrap_or(false);
        if is_midnight {
            to - 1
        } else {
            to
        }
    } else {
        to
    };
    let grain = granularity.unwrap_or_else(|| {
        if to - from <= 24 * 3_600_000 {
            TrendGranularity::Hour
        } else {
            TrendGranularity::Day
        }
    });
    Buckets {
        from,
        to: fill_to,
        grain,
    }
}

fn fill_buckets<T>(
    from: i64,
    to: i64,
    grain: TrendGranularity,
    mut make: impl FnMut(&str) -> T,
) -> Vec<T> {
    let start = Local
        .timestamp_millis_opt(from)
        .single()
        .unwrap_or_else(Local::now);
    let end = Local
        .timestamp_millis_opt(to)
        .single()
        .unwrap_or_else(Local::now);
    if start > end {
        return Vec::new();
    }
    let mut points = Vec::new();
    match grain {
        TrendGranularity::Hour => {
            let mut dt = start
                .with_minute(0)
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .unwrap();
            while dt.timestamp_millis() <= to && points.len() < 500 {
                let key = dt.format("%Y-%m-%dT%H:00:00").to_string();
                points.push(make(&key));
                dt += Duration::hours(1);
            }
        }
        TrendGranularity::Day => {
            let mut day = start.date_naive();
            let end_day = end.date_naive();
            while day <= end_day && points.len() < 500 {
                let key = day.format("%Y-%m-%d").to_string();
                points.push(make(&key));
                day += Duration::days(1);
            }
        }
        TrendGranularity::Week => {
            let offset = start.date_naive().weekday().num_days_from_monday() as i64;
            let mut week_mon = start.date_naive() - Duration::days(offset);
            let end_day = end.date_naive();
            while week_mon <= end_day && points.len() < 500 {
                let key = week_mon.format("W%Y-%m-%d").to_string();
                points.push(make(&key));
                week_mon += Duration::days(7);
            }
        }
        TrendGranularity::Month => {
            let mut y = start.year();
            let mut m = start.month();
            let end_ym = (end.year(), end.month());
            while (y, m) <= end_ym && points.len() < 500 {
                let key = format!("{y:04}-{m:02}");
                points.push(make(&key));
                if m == 12 {
                    y += 1;
                    m = 1;
                } else {
                    m += 1;
                }
            }
        }
    }
    points
}

fn empty_trend_point(bucket: &str) -> TrendPoint {
    TrendPoint {
        bucket: bucket.to_string(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_create_tokens: 0,
        tokens_per_sec: None,
        decode_tokens_per_sec: None,
        cost: 0.0,
        by_source: BTreeMap::new(),
        sources: BTreeMap::new(),
        speed_output_tokens: 0,
        speed_duration_ms: 0,
        decode_output_tokens: 0,
        decode_duration_ms: 0,
    }
}

fn base_name(dir: &str) -> String {
    let trimmed = dir.trim_end_matches(['/', '\\']);
    match trimmed.rsplit(['/', '\\']).next() {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => dir.to_string(),
    }
}

fn avg_round(sum: i64, cnt: i64) -> Option<i64> {
    if cnt <= 0 {
        None
    } else {
        Some((sum as f64 / cnt as f64).round() as i64)
    }
}

fn percentile(sorted: &[i64], p: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let n = sorted.len();
    let idx = ((p / 100.0) * n as f64).ceil() as i64 - 1;
    let idx = idx.clamp(0, n as i64 - 1) as usize;
    Some(sorted[idx])
}

#[inline]
fn overlap_ms(a: i64, b: i64, lo: i64, hi: i64) -> i64 {
    (b.min(hi) - a.max(lo)).max(0)
}

pub(crate) fn union_span_ms(spans: &mut [(i64, i64)]) -> i64 {
    if spans.is_empty() {
        return 0;
    }
    spans.sort_unstable();
    let mut active_ms = 0i64;
    let mut cur = spans[0];
    for &(a, b) in &spans[1..] {
        if a <= cur.1 {
            cur.1 = cur.1.max(b);
        } else {
            active_ms += cur.1 - cur.0;
            cur = (a, b);
        }
    }
    active_ms + (cur.1 - cur.0)
}

/// 严格因果（仅使用 completed_at <= now 的已完成行）构建单分区的「时长加权解码速率」表：
/// 返回 `(model_idx -> (weighted_decode_tps, median_ttft_ms), partition_fallback)`。
/// 刻意使用时长加权 `Σoutput / Σ(duration - ttft)` 而非未加权均值/中位数，
/// 避免短请求极短解码段造成 +40%~50% 的系统性高估。
fn build_causal_model_rates(
    part: &PartitionData,
    now: i64,
) -> (HashMap<u16, (f64, i64)>, (f64, i64)) {
    const DEFAULT_TPS: f64 = 50.0;
    const DEFAULT_TTFT_MS: i64 = 3_000;
    const WINDOW_24H_MS: i64 = 86_400_000;

    let hi = part.rows.partition_point(|r| r.started_at < now);
    let mut lo = part.rows[..hi].partition_point(|r| r.started_at < now - WINDOW_24H_MS);
    if hi.saturating_sub(lo) < 5 {
        lo = hi.saturating_sub(200);
    }

    #[derive(Default)]
    struct ModelRateAcc {
        count: usize,
        out_sum: i64,
        dec_ms_sum: i64,
        ttfts: Vec<i64>,
    }

    let mut by_model: HashMap<u16, ModelRateAcc> = HashMap::new();
    let mut part_out = 0i64;
    let mut part_dec_ms = 0i64;
    let mut part_ttfts: Vec<i64> = Vec::new();

    for r in &part.rows[lo..hi] {
        if r.status != STATUS_COMPLETED || r.call_count != 1 || r.output_tokens <= 0 {
            continue;
        }
        let d = r.duration().unwrap_or(0);
        if d <= 0 || r.started_at + d > now {
            continue;
        }
        let tt = r.ttft().unwrap_or(0);
        let dec_ms = if tt > 0 && d > tt { d - tt } else { d };
        let entry = by_model.entry(r.model_idx).or_default();
        entry.count += 1;
        entry.out_sum += r.output_tokens;
        entry.dec_ms_sum += dec_ms;
        if tt > 0 && d > tt {
            entry.ttfts.push(tt);
            part_ttfts.push(tt);
        }
        part_out += r.output_tokens;
        part_dec_ms += dec_ms;
    }

    let median_tail30 = |v: &[i64]| -> Option<i64> {
        if v.is_empty() {
            return None;
        }
        let start = v.len().saturating_sub(30);
        let mut slice: Vec<i64> = v[start..].to_vec();
        slice.sort_unstable();
        Some(slice[slice.len() / 2])
    };

    let part_tps = if part_dec_ms > 0 {
        part_out as f64 / (part_dec_ms as f64 / 1000.0)
    } else {
        DEFAULT_TPS
    };
    let part_ttft = median_tail30(&part_ttfts).unwrap_or(DEFAULT_TTFT_MS);
    let fallback = (part_tps, part_ttft);

    let mut per_model = HashMap::new();
    for (midx, acc) in by_model {
        if acc.count >= 3 && acc.dec_ms_sum > 0 {
            let tps = acc.out_sum as f64 / (acc.dec_ms_sum as f64 / 1000.0);
            let ttft = median_tail30(&acc.ttfts).unwrap_or(part_ttft);
            per_model.insert(midx, (tps, ttft));
        }
    }
    (per_model, fallback)
}

fn hash_provider_names(names: &HashMap<String, String>) -> u64 {
    let mut pairs: Vec<(&str, &str)> = names.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    pairs.sort_unstable();
    let mut hasher = DefaultHasher::new();
    pairs.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries;
    use crate::unified;
    use rusqlite::params;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn approx_eq(a: f64, b: f64, eps: f64) -> bool {
        (a - b).abs() <= eps.max(a.abs().max(b.abs()) * 1e-9)
    }

    fn opt_approx_eq(a: Option<f64>, b: Option<f64>, eps: f64) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(x), Some(y)) => approx_eq(x, y, eps),
            _ => false,
        }
    }

    #[test]
    fn source_index_roundtrips_all_sources() {
        for &id in SourceId::ALL {
            assert_eq!(source_from_index(id.index()), id);
        }
    }

    /// 真实生产库副本上的全字段对账测试：验证内存单遍聚合与旧 SQL 查询 0 偏差，
    /// 同时输出冷加载与热查询的实际耗时。
    #[test]
    #[ignore]
    fn real_db_parity_and_benchmark() {
        let config_dir = dirs::config_dir()
            .unwrap()
            .join("io.github.laomushan.agents-dashboard");
        let src_index = crate::sources::dsh_index_path(&config_dir);
        let zcode_path = crate::sources::zcode_db_path();
        let pricing_path = config_dir.join("pricing.json");

        // 复制一份索引库到临时目录，绝不碰运行中实例正在使用的真实 dsh-index.sqlite
        let dir = std::env::temp_dir().join(format!("analytics-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let index_copy = dir.join("dsh-index.sqlite");
        std::fs::copy(&src_index, &index_copy).unwrap();

        // 1. 构建 zcode_live 镜像到临时索引库
        let t_mirror = std::time::Instant::now();
        let mut zlive = crate::zcode_live::ZcodeLiveIndexer::new(zcode_path.clone(), index_copy.clone());
        let avail = zlive.ensure_fresh(false).unwrap();
        eprintln!("zcode_live mirror first sync (avail={avail}): {:?}", t_mirror.elapsed());
        let t_mirror2 = std::time::Instant::now();
        let _ = zlive.ensure_fresh(false).unwrap();
        eprintln!("zcode_live mirror idle recheck: {:?}", t_mirror2.elapsed());

        // 2. 冷加载全部分区到内存
        let mut engine = AnalyticsEngine::new();
        let versions = [1u64; PART_COUNT];
        let t_load = std::time::Instant::now();
        engine.sync_partitions(&index_copy, versions, DataScope::All).unwrap();
        eprintln!("AnalyticsEngine cold load (8 partitions): {:?}", t_load.elapsed());
        let total_rows: usize = engine.partitions.iter().map(|p| p.rows.len()).sum();
        let total_tools: usize = engine.partitions.iter().map(|p| p.tools.len()).sum();
        eprintln!("Loaded {total_rows} model rows + {total_tools} tool rows");

        let mut names = HashMap::new();
        for (id, name) in crate::providers::load_provider_names() {
            names.insert(format!("zc:{id}"), name);
        }
        for (id, name) in crate::providers::load_dsh_provider_names() {
            names.insert(format!("dsh:{id}"), name);
        }

        let now = queries::now_ms();
        let range_30d = Range {
            from: Some(now - 30 * 86_400_000),
            to: Some(now),
        };
        let range_all = Range { from: None, to: Some(now) };

        for (label, range, filter) in [
            ("ALL TIME / All", range_all, SourceFilter::All),
            ("30 DAYS / All", range_30d, SourceFilter::All),
            ("ALL TIME / Codex", range_all, SourceFilter::Codex),
            ("ALL TIME / Zcode", range_all, SourceFilter::Zcode),
        ] {
            let t_eng = std::time::Instant::now();
            let got = engine.query_dashboard(
                versions,
                &range,
                filter,
                DataScope::All,
                &pricing_path,
                &names,
                Some(30),
                now,
                vec![],
                vec![],
            );
            let dt_eng = t_eng.elapsed();

            let t_cached = std::time::Instant::now();
            let _cached = engine.query_dashboard(
                versions,
                &range,
                filter,
                DataScope::All,
                &pricing_path,
                &names,
                Some(30),
                now + 5000,
                vec![],
                vec![],
            );
            let dt_cached = t_cached.elapsed();

            let t_sql = std::time::Instant::now();
            let conn = unified::open_query(&index_copy, &zcode_path, filter).unwrap();
            let conn_all = unified::open_query(&index_copy, &zcode_path, SourceFilter::All).unwrap();
            let exp_summary = queries::get_summary(&conn, &range, &pricing_path).unwrap();
            let exp_trend = queries::get_trend(&conn, &range, &pricing_path, None).unwrap();
            let exp_mt = queries::get_trend_by_model(&conn, &range, &pricing_path, None).unwrap();
            let exp_pt = queries::get_trend_by_provider(&conn, &range, &pricing_path, None).unwrap();
            let exp_models = queries::get_model_stats(&conn, &range, &pricing_path).unwrap();
            let exp_projects = queries::get_project_stats(&conn, &range, &pricing_path).unwrap();
            let exp_providers = queries::get_provider_stats(&conn, &range, &pricing_path, &names).unwrap();
            let exp_tools = queries::get_tool_stats(&conn, &range).unwrap();
            let exp_agents = queries::get_agent_stats(&conn, &range).unwrap();
            let exp_errors = queries::get_error_stats(&conn, &range).unwrap();
            let exp_latency = queries::get_latency_stats(&conn, &range).unwrap();
            let exp_activity = queries::get_activity_heatmap(&conn, &range).unwrap();
            let exp_monthly = queries::get_monthly_trend(&conn, &range, &pricing_path).unwrap();
            let exp_rate = queries::get_token_rate(&conn, 30, now).unwrap();
            let exp_src_totals = queries::get_source_totals(&conn_all, &range).unwrap();
            let dt_sql = t_sql.elapsed();

            eprintln!(
                "[{label}] Engine={dt_eng:?} | CachedHit={dt_cached:?} | OldSQL(serial)={dt_sql:?}"
            );

            // 1. Summary 逐字段比对
            assert_eq!(got.summary.requests, exp_summary.requests, "{label} summary.requests");
            assert_eq!(got.summary.sessions, exp_summary.sessions, "{label} summary.sessions");
            assert_eq!(got.summary.input_tokens, exp_summary.input_tokens, "{label} summary.input");
            assert_eq!(got.summary.output_tokens, exp_summary.output_tokens, "{label} summary.output");
            assert_eq!(got.summary.reasoning_tokens, exp_summary.reasoning_tokens, "{label} summary.reasoning");
            assert_eq!(got.summary.cache_read_tokens, exp_summary.cache_read_tokens, "{label} summary.cache_read");
            assert_eq!(got.summary.cache_create_tokens, exp_summary.cache_create_tokens, "{label} summary.cache_create");
            assert!(opt_approx_eq(got.summary.tokens_per_sec, exp_summary.tokens_per_sec, 1e-6), "{label} summary.tps");
            assert!(opt_approx_eq(got.summary.decode_tokens_per_sec, exp_summary.decode_tokens_per_sec, 1e-6), "{label} summary.decode_tps");
            assert!(approx_eq(got.summary.cost, exp_summary.cost, 1e-6), "{label} summary.cost: got={} exp={}", got.summary.cost, exp_summary.cost);
            assert!(approx_eq(got.summary.cost_usd, exp_summary.cost_usd, 1e-6), "{label} summary.cost_usd");
            assert!(approx_eq(got.summary.cost_cny, exp_summary.cost_cny, 1e-6), "{label} summary.cost_cny");
            assert!(approx_eq(got.summary.cache_savings, exp_summary.cache_savings, 1e-6), "{label} summary.savings");
            assert!(approx_eq(got.summary.cache_savings_usd, exp_summary.cache_savings_usd, 1e-6), "{label} summary.savings_usd");
            assert!(approx_eq(got.summary.cache_savings_cny, exp_summary.cache_savings_cny, 1e-6), "{label} summary.savings_cny");
            assert_eq!(got.summary.unpriced_models, exp_summary.unpriced_models, "{label} summary.unpriced");

            // 2. Trend
            assert_eq!(got.trend.len(), exp_trend.len(), "{label} trend.len");
            for (g, e) in got.trend.iter().zip(exp_trend.iter()) {
                assert_eq!(g.bucket, e.bucket);
                assert_eq!(g.input_tokens, e.input_tokens);
                assert_eq!(g.output_tokens, e.output_tokens);
                assert!(approx_eq(g.cost, e.cost, 1e-6), "{label} trend[{}].cost", g.bucket);
                assert!(opt_approx_eq(g.tokens_per_sec, e.tokens_per_sec, 1e-6));
                assert!(opt_approx_eq(g.decode_tokens_per_sec, e.decode_tokens_per_sec, 1e-6));
                assert_eq!(g.by_source, e.by_source);
            }

            // 3. ModelTrend / ProviderTrend / MonthlyTrend
            assert_eq!(got.model_trend.len(), exp_mt.len(), "{label} model_trend.len");
            assert_eq!(got.provider_trend.len(), exp_pt.len(), "{label} provider_trend.len");
            assert_eq!(got.monthly_trend.len(), exp_monthly.len(), "{label} monthly_trend.len");
            for (g, e) in got.monthly_trend.iter().zip(exp_monthly.iter()) {
                assert_eq!(g.bucket, e.bucket);
                assert_eq!(g.requests, e.requests);
                assert_eq!(g.input_tokens, e.input_tokens);
                assert_eq!(g.output_tokens, e.output_tokens);
                assert!(approx_eq(g.cost, e.cost, 1e-6));
            }

            // 4. Models / Projects / Providers / Agents / Tools / Errors / Latency / Activity / SourceTotals / TokenRate 逐项深比对
            assert_eq!(got.models.len(), exp_models.len(), "{label} models.len");
            let exp_m_map: HashMap<(&str, &str), &ModelStat> = exp_models
                .iter()
                .map(|m| ((m.source.as_str(), m.model_id.as_str()), m))
                .collect();
            for g in &got.models {
                let e = exp_m_map[&(g.source.as_str(), g.model_id.as_str())];
                assert_eq!((g.requests, g.sessions, g.input_tokens, g.output_tokens, g.cache_read_tokens, g.cache_create_tokens, g.avg_ttft_ms, g.priced, g.errors),
                           (e.requests, e.sessions, e.input_tokens, e.output_tokens, e.cache_read_tokens, e.cache_create_tokens, e.avg_ttft_ms, e.priced, e.errors),
                           "{label} model {:?}", (&g.source, &g.model_id));
                assert!(approx_eq(g.cost, e.cost, 1e-6), "{label} model cost {:?}", (&g.source, &g.model_id));
                assert!(opt_approx_eq(g.tokens_per_sec, e.tokens_per_sec, 1e-6));
                assert!(opt_approx_eq(g.decode_tokens_per_sec, e.decode_tokens_per_sec, 1e-6));
            }

            assert_eq!(got.projects.len(), exp_projects.len(), "{label} projects.len");
            let exp_p_map: HashMap<&str, &ProjectStat> = exp_projects
                .iter()
                .map(|p| (p.directory.as_str(), p))
                .collect();
            for g in &got.projects {
                let e = exp_p_map[g.directory.as_str()];
                assert_eq!((g.requests, g.sessions, g.total_tokens, g.avg_ttft_ms, g.errors),
                           (e.requests, e.sessions, e.total_tokens, e.avg_ttft_ms, e.errors),
                           "{label} project {}", g.directory);
                assert!(approx_eq(g.cost, e.cost, 1e-6));
                assert!(approx_eq(g.cost_usd, e.cost_usd, 1e-6));
                assert!(approx_eq(g.cost_cny, e.cost_cny, 1e-6));
                assert_eq!(g.by_source, e.by_source);
                assert_eq!(g.by_model, e.by_model);
            }

            assert_eq!(got.providers.len(), exp_providers.len(), "{label} providers.len");
            let exp_pr_map: HashMap<(&str, &str), &ProviderStat> = exp_providers
                .iter()
                .map(|p| ((p.source.as_str(), p.provider_id.as_str()), p))
                .collect();
            for g in &got.providers {
                let e = exp_pr_map[&(g.source.as_str(), g.provider_id.as_str())];
                assert_eq!((g.requests, g.sessions, g.total_tokens, g.errors, g.models.len()),
                           (e.requests, e.sessions, e.total_tokens, e.errors, e.models.len()),
                           "{label} provider {}:{}", g.source, g.provider_id);
                assert!(approx_eq(g.cost, e.cost, 1e-6));
                assert!(approx_eq(g.cost_usd, e.cost_usd, 1e-6));
                assert!(approx_eq(g.cost_cny, e.cost_cny, 1e-6));
            }

            assert_eq!(got.agents.len(), exp_agents.len(), "{label} agents.len");
            assert_eq!(got.tools.len(), exp_tools.len(), "{label} tools.len");
            let exp_t_map: HashMap<(&str, &str), &ToolStat> = exp_tools
                .iter()
                .map(|t| ((t.source.as_str(), t.tool_name.as_str()), t))
                .collect();
            for g in &got.tools {
                let e = exp_t_map[&(g.source.as_str(), g.tool_name.as_str())];
                assert_eq!((g.calls, g.errors, g.cancelled, g.avg_ms, g.max_ms),
                           (e.calls, e.errors, e.cancelled, e.avg_ms, e.max_ms),
                           "{label} tool {:?}", (&g.source, &g.tool_name));
            }

            assert_eq!(got.errors.total, exp_errors.total, "{label} errors.total");
            assert_eq!(got.errors.completed, exp_errors.completed, "{label} errors.completed");
            assert_eq!(got.errors.error, exp_errors.error, "{label} errors.error");
            assert_eq!(got.errors.cancelled, exp_errors.cancelled, "{label} errors.cancelled");
            assert_eq!(got.errors.cancelled_by_user, exp_errors.cancelled_by_user);
            assert_eq!(got.errors.retried_requests, exp_errors.retried_requests);
            assert_eq!(got.errors.context_exceeded, exp_errors.context_exceeded);
            assert_eq!(got.errors.groups.len(), exp_errors.groups.len(), "{label} errors.groups.len");

            assert_eq!(got.latency.len(), exp_latency.len(), "{label} latency.len");
            let exp_l_map: HashMap<(&str, &str), &LatencyStat> = exp_latency
                .iter()
                .map(|l| ((l.source.as_str(), l.model_id.as_str()), l))
                .collect();
            for g in &got.latency {
                let e = exp_l_map[&(g.source.as_str(), g.model_id.as_str())];
                assert_eq!((g.requests, g.avg_ms, g.p50_ms, g.p95_ms, g.ttft_p50_ms, g.ttft_p95_ms),
                           (e.requests, e.avg_ms, e.p50_ms, e.p95_ms, e.ttft_p50_ms, e.ttft_p95_ms),
                           "{label} latency {:?}", (&g.source, &g.model_id));
                assert!(opt_approx_eq(g.tokens_per_sec, e.tokens_per_sec, 1e-6));
                assert!(opt_approx_eq(g.decode_tokens_per_sec, e.decode_tokens_per_sec, 1e-6));
            }

            assert_eq!(got.activity.len(), exp_activity.len(), "{label} activity.len");
            for (g, e) in got.activity.iter().zip(exp_activity.iter()) {
                assert_eq!((&g.day, g.dow, g.hour, g.tokens), (&e.day, e.dow, e.hour, e.tokens));
                assert_eq!(g.by_source, e.by_source);
            }
            assert_eq!(got.source_totals.len(), exp_src_totals.len(), "{label} source_totals.len");
            for (g, e) in got.source_totals.iter().zip(exp_src_totals.iter()) {
                assert_eq!((&g.source, g.input_tokens, g.output_tokens, g.requests),
                           (&e.source, e.input_tokens, e.output_tokens, e.requests));
            }
            let got_rate = got.token_rate.as_ref().unwrap();
            assert_eq!(got_rate.requests, exp_rate.requests, "{label} token_rate.requests");
            assert_eq!(got_rate.sessions, exp_rate.sessions, "{label} token_rate.sessions");
            assert_eq!(got_rate.output_tokens, exp_rate.output_tokens, "{label} token_rate.output");
            assert!(approx_eq(got_rate.active_tokens_per_sec, exp_rate.active_tokens_per_sec, 1e-6));

            // 5. Week / Month 按需粒度对账
            let got_w = engine.query_trend(&range, filter, &pricing_path, Some(TrendGranularity::Week));
            let exp_w = queries::get_trend(&conn, &range, &pricing_path, Some(TrendGranularity::Week)).unwrap();
            assert_eq!(got_w.len(), exp_w.len(), "{label} week.len");
            for (g, e) in got_w.iter().zip(exp_w.iter()) {
                assert_eq!(g.bucket, e.bucket);
                assert_eq!(g.input_tokens, e.input_tokens);
                assert_eq!(g.output_tokens, e.output_tokens);
                assert!(approx_eq(g.cost, e.cost, 1e-6));
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------------------------------------------------------------------
    // 合成 SQLite ↔ AnalyticsEngine 全字段 parity fixture
    //
    // 不读取用户目录/真实数据库：临时索引库和 zcode 库都建在 std::env::temp_dir()，
    // 用同一批合成行分别喂给 SQLite 查询层与 AnalyticsEngine，锁住计费、Token、
    // 分源聚合、错误/工具、活动热力图、来源总量与实时速度口径。
    // ---------------------------------------------------------------------

    struct TempParityDir(PathBuf);

    impl Drop for TempParityDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_parity_dir(tag: &str) -> TempParityDir {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agents-dashboard-parity-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempParityDir(path)
    }

    struct MuFixture<'a> {
        id: &'a str,
        session_id: &'a str,
        model_id: &'a str,
        provider_id: &'a str,
        agent: Option<&'a str>,
        status: &'a str,
        started_at: i64,
        duration_ms: Option<i64>,
        ttft_ms: Option<i64>,
        input_tokens: i64,
        output_tokens: i64,
        reasoning_tokens: i64,
        cache_read: i64,
        cache_write: i64,
        retry_count: i64,
        cancelled_by_user: i64,
        context_exceeded: i64,
        error_type: Option<&'a str>,
        error_code: Option<&'a str>,
        error_message: Option<&'a str>,
    }

    #[allow(clippy::too_many_arguments)]
    fn completed_mu<'a>(
        id: &'a str,
        session_id: &'a str,
        model_id: &'a str,
        provider_id: &'a str,
        agent: Option<&'a str>,
        started_at: i64,
        duration_ms: i64,
        ttft_ms: i64,
        input_tokens: i64,
        output_tokens: i64,
        reasoning_tokens: i64,
        cache_read: i64,
        cache_write: i64,
    ) -> MuFixture<'a> {
        MuFixture {
            id,
            session_id,
            model_id,
            provider_id,
            agent,
            status: "completed",
            started_at,
            duration_ms: Some(duration_ms),
            ttft_ms: Some(ttft_ms),
            input_tokens,
            output_tokens,
            reasoning_tokens,
            cache_read,
            cache_write,
            retry_count: 0,
            cancelled_by_user: 0,
            context_exceeded: 0,
            error_type: None,
            error_code: None,
            error_message: None,
        }
    }

    fn init_parity_index_schema(index_path: &Path) {
        // open_index_query 会调用各源 ensure_tables 创建全部索引表，然后立刻关闭连接。
        let conn = unified::open_index_query(index_path, SourceFilter::All).unwrap();
        drop(conn);
    }

    fn init_parity_zcode_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session(
                id TEXT, parent_id TEXT, directory TEXT, title TEXT, task_type TEXT
             );
             CREATE TABLE model_usage(
                id TEXT, session_id TEXT, model_id TEXT, provider_id TEXT, agent TEXT,
                status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                reasoning_tokens INTEGER, cache_read_input_tokens INTEGER,
                cache_creation_input_tokens INTEGER, retry_count INTEGER,
                cancelled_by_user INTEGER, context_exceeded INTEGER, error_type TEXT,
                error_code TEXT, error_message TEXT
             );
             CREATE TABLE tool_usage(
                session_id TEXT, tool_name TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER
             );",
        )
        .unwrap();
    }

    fn write_parity_pricing(path: &Path) {
        let mut cfg = PricingConfig {
            display_currency: "usd".to_string(),
            usd_cny_rate: 7.2,
            models: BTreeMap::new(),
            seeded_sources: Vec::new(),
        };
        let mut put = |id: &str,
                       input: f64,
                       output: f64,
                       cache_read: f64,
                       cache_write: f64,
                       currency: Option<&str>,
                       exempt: Option<bool>| {
            cfg.models.insert(
                id.to_string(),
                PriceEntry {
                    input,
                    output,
                    cache_read,
                    cache_write,
                    currency: currency.map(str::to_string),
                    peak: None,
                    long_context: None,
                    exempt,
                },
            );
        };
        // 同模型跨源使用（shared-model），同时覆盖 USD、CNY、不计价、全 0 占位、未配置。
        put("shared-model", 2.0, 8.0, 0.5, 2.5, None, None);
        put("cny-model", 3.0, 12.0, 0.3, 1.5, Some("cny"), None);
        put("exempt-model", 0.0, 0.0, 0.0, 0.0, Some("cny"), Some(true));
        put("zero-model", 0.0, 0.0, 0.0, 0.0, None, None);
        // unpriced-model 故意不写入价格表。
        crate::pricing::save(path, &cfg).unwrap();
    }

    fn insert_zcode_session(
        conn: &Connection,
        table: &str,
        id: &str,
        parent_id: Option<&str>,
        directory: &str,
        title: &str,
        task_type: &str,
    ) {
        conn.execute(
            &format!(
                "INSERT INTO {table}(id, parent_id, directory, title, task_type) \
                 VALUES (?1, ?2, ?3, ?4, ?5)"
            ),
            params![id, parent_id, directory, title, task_type],
        )
        .unwrap();
    }

    fn insert_dsh_session(
        conn: &Connection,
        id: &str,
        parent_id: Option<&str>,
        directory: &str,
        title: &str,
        task_type: &str,
        agent: &str,
    ) {
        conn.execute(
            "INSERT INTO dsh_session(
                id, raw_id, parent_id, directory, title, task_type, origin, agent,
                time_created, time_updated
             ) VALUES (?1, ?1, ?2, ?3, ?4, ?5, 'dsh', ?6, 1, 1)",
            params![id, parent_id, directory, title, task_type, agent],
        )
        .unwrap();
    }

    fn insert_others_session(
        conn: &Connection,
        id: &str,
        directory: &str,
        title: &str,
        agent: &str,
    ) {
        conn.execute(
            "INSERT INTO others_session(
                id, parent_id, directory, title, task_type, agent, time_created, time_updated
             ) VALUES (?1, NULL, ?2, ?3, 'interactive', ?4, 1, 1)",
            params![id, directory, title, agent],
        )
        .unwrap();
    }

    fn insert_bench_session(
        conn: &Connection,
        id: &str,
        target_source: &str,
        directory: &str,
        title: &str,
        model_id: &str,
    ) {
        conn.execute(
            "INSERT INTO bench_session(
                id, target_source, parent_id, directory, title, task_type, agent,
                run_id, run_label, harness, slot_id, round, model_id, started_at, ended_at
             ) VALUES (?1, ?2, NULL, ?3, ?4, 'interactive', 'main',
                       'r1', 'Run 1', ?2, 'slot-1', '1', ?5, 1, 2)",
            params![id, target_source, directory, title, model_id],
        )
        .unwrap();
    }

    fn insert_zcode_mu(conn: &Connection, table: &str, r: &MuFixture) {
        conn.execute(
            &format!(
                "INSERT INTO {table}(
                    id, session_id, model_id, provider_id, agent, status, started_at,
                    duration_ms, time_to_first_token_ms, input_tokens, output_tokens,
                    reasoning_tokens, cache_read_input_tokens, cache_creation_input_tokens,
                    retry_count, cancelled_by_user, context_exceeded, error_type,
                    error_code, error_message
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                           ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)"
            ),
            params![
                r.id,
                r.session_id,
                r.model_id,
                r.provider_id,
                r.agent,
                r.status,
                r.started_at,
                r.duration_ms,
                r.ttft_ms,
                r.input_tokens,
                r.output_tokens,
                r.reasoning_tokens,
                r.cache_read,
                r.cache_write,
                r.retry_count,
                r.cancelled_by_user,
                r.context_exceeded,
                r.error_type,
                r.error_code,
                r.error_message,
            ],
        )
        .unwrap();
    }

    fn insert_step_mu(conn: &Connection, table: &str, r: &MuFixture) {
        let completed_at = r.duration_ms.map(|d| r.started_at + d);
        conn.execute(
            &format!(
                "INSERT INTO {table}(
                    id, session_id, turn, step, model_id, provider_id, agent, status,
                    started_at, completed_at, duration_ms, time_to_first_token_ms,
                    input_tokens, output_tokens, reasoning_tokens,
                    cache_read_input_tokens, cache_creation_input_tokens, retry_count,
                    cancelled_by_user, context_exceeded, error_type, error_code, error_message
                 ) VALUES (?1, ?2, 1, 1, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                           ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)"
            ),
            params![
                r.id,
                r.session_id,
                r.model_id,
                r.provider_id,
                r.agent,
                r.status,
                r.started_at,
                completed_at,
                r.duration_ms,
                r.ttft_ms,
                r.input_tokens,
                r.output_tokens,
                r.reasoning_tokens,
                r.cache_read,
                r.cache_write,
                r.retry_count,
                r.cancelled_by_user,
                r.context_exceeded,
                r.error_type,
                r.error_code,
                r.error_message,
            ],
        )
        .unwrap();
    }

    fn insert_bench_mu(conn: &Connection, r: &MuFixture, target_source: &str) {
        let completed_at = r.duration_ms.map(|d| r.started_at + d);
        conn.execute(
            "INSERT INTO bench_model_usage(
                id, session_id, target_source, turn, step, model_id, provider_id,
                agent, status, started_at, completed_at, duration_ms,
                time_to_first_token_ms, input_tokens, output_tokens, reasoning_tokens,
                cache_read_input_tokens, cache_creation_input_tokens, retry_count,
                cancelled_by_user, context_exceeded, error_type, error_code, error_message
             ) VALUES (?1, ?2, ?3, 1, 1, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                       ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
            params![
                r.id,
                r.session_id,
                target_source,
                r.model_id,
                r.provider_id,
                r.agent,
                r.status,
                r.started_at,
                completed_at,
                r.duration_ms,
                r.ttft_ms,
                r.input_tokens,
                r.output_tokens,
                r.reasoning_tokens,
                r.cache_read,
                r.cache_write,
                r.retry_count,
                r.cancelled_by_user,
                r.context_exceeded,
                r.error_type,
                r.error_code,
                r.error_message,
            ],
        )
        .unwrap();
    }

    fn insert_zcode_live_tool(
        conn: &Connection,
        session_id: &str,
        tool_name: &str,
        status: &str,
        started_at: i64,
        duration_ms: i64,
    ) {
        conn.execute(
            "INSERT INTO zcode_live_tool_usage(
                session_id, tool_name, status, started_at, duration_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, tool_name, status, started_at, duration_ms],
        )
        .unwrap();
    }

    fn insert_zc_db_tool(
        conn: &Connection,
        session_id: &str,
        tool_name: &str,
        status: &str,
        started_at: i64,
        duration_ms: i64,
    ) {
        conn.execute(
            "INSERT INTO tool_usage(session_id, tool_name, status, started_at, duration_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, tool_name, status, started_at, duration_ms],
        )
        .unwrap();
    }

    fn insert_zcode_history_tool(
        conn: &Connection,
        id: &str,
        session_id: &str,
        tool_name: &str,
        status: &str,
        started_at: i64,
        duration_ms: i64,
    ) {
        conn.execute(
            "INSERT INTO zcode_history_tool_usage(
                id, session_id, tool_name, status, started_at, duration_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, session_id, tool_name, status, started_at, duration_ms],
        )
        .unwrap();
    }

    fn insert_step_tool(
        conn: &Connection,
        table: &str,
        id: &str,
        session_id: &str,
        tool_name: &str,
        status: &str,
        started_at: i64,
        duration_ms: i64,
    ) {
        let tool_call_id = format!("{id}-call");
        conn.execute(
            &format!(
                "INSERT INTO {table}(
                    id, session_id, tool_call_id, tool_name, status, started_at,
                    completed_at, duration_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
            ),
            params![
                id,
                session_id,
                tool_call_id,
                tool_name,
                status,
                started_at,
                started_at + duration_ms,
                duration_ms,
            ],
        )
        .unwrap();
    }

    fn insert_bench_tool(
        conn: &Connection,
        id: &str,
        session_id: &str,
        target_source: &str,
        tool_name: &str,
        status: &str,
        started_at: i64,
        duration_ms: i64,
    ) {
        let tool_call_id = format!("{id}-call");
        conn.execute(
            "INSERT INTO bench_tool_usage(
                id, session_id, target_source, tool_call_id, tool_name, status,
                started_at, completed_at, duration_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                session_id,
                target_source,
                tool_call_id,
                tool_name,
                status,
                started_at,
                started_at + duration_ms,
                duration_ms,
            ],
        )
        .unwrap();
    }

    struct SyntheticParityFixture {
        _dir: TempParityDir,
        index_path: PathBuf,
        zcode_path: PathBuf,
        pricing_path: PathBuf,
        now: i64,
        provider_names: HashMap<String, String>,
    }

    fn build_synthetic_parity_fixture() -> SyntheticParityFixture {
        let dir = temp_parity_dir("synthetic");
        let index_path = dir.0.join("dsh-index.sqlite");
        let zcode_path = dir.0.join("zcode.sqlite");
        let pricing_path = dir.0.join("pricing.json");
        let now = 1_750_000_000_000i64;
        let hour = 3_600_000i64;
        let min = 60_000i64;

        init_parity_index_schema(&index_path);
        init_parity_zcode_db(&zcode_path);
        write_parity_pricing(&pricing_path);

        let idx = Connection::open(&index_path).unwrap();
        let zc = Connection::open(&zcode_path).unwrap();

        // 会话：zcode 实时镜像 + zc 主库同源；DSH 含父子会话（子目录故意不同，
        // 项目应归到父会话目录）；Others 同时含原生会话与 bench:* 会话。
        insert_zcode_session(
            &idx,
            "zcode_live_session",
            "s-zc-1",
            None,
            r"C:\work\alpha",
            "Alpha ZCode",
            "interactive",
        );
        insert_zcode_session(
            &zc,
            "session",
            "s-zc-1",
            None,
            r"C:\work\alpha",
            "Alpha ZCode",
            "interactive",
        );
        insert_dsh_session(
            &idx,
            "s-dsh-root",
            None,
            r"C:\work\beta",
            "Beta Root",
            "interactive",
            "main",
        );
        insert_dsh_session(
            &idx,
            "s-dsh-child",
            Some("s-dsh-root"),
            r"C:\work\beta-child",
            "Beta Child",
            "subagent",
            "worker",
        );
        insert_dsh_session(
            &idx,
            "s-dsh-1",
            None,
            r"C:\work\alpha",
            "Alpha DSH",
            "interactive",
            "main",
        );
        insert_dsh_session(
            &idx,
            "s-dsh-running",
            None,
            r"C:\work\beta",
            "Running DSH",
            "interactive",
            "worker",
        );
        insert_others_session(&idx, "sayit:s1", r"C:\work\others", "SayIt", "SayIt");
        insert_others_session(
            &idx,
            "bench:r1:p6-doubao",
            r"C:\work\bench",
            "Bench Doubao",
            "Others",
        );
        insert_bench_session(
            &idx,
            "bench:r1:p0-zc",
            "zcode",
            r"C:\work\bench",
            "Bench ZCode",
            "shared-model",
        );
        insert_bench_session(
            &idx,
            "bench:r1:p1-dsh",
            "dsh",
            r"C:\work\bench",
            "Bench DSH",
            "shared-model",
        );

        // ZCode 实时行：同时写入 zc 主库与索引镜像，模拟真实 zcode_live 镜像关系。
        let zc_live_rows = [
            // 最近窗口内完成（shared-model，USD）：cache read/write 均非 0。
            completed_mu(
                "zl-1",
                "s-zc-1",
                "shared-model",
                "shared-provider",
                Some("main"),
                now - 25_000,
                10_000,
                2_000,
                1_000,
                200,
                10,
                300,
                50,
            ),
            // 早先完成：用于跨小时/天桶与多会话统计。
            completed_mu(
                "zl-2",
                "s-zc-1",
                "shared-model",
                "shared-provider",
                Some("main"),
                now - 20 * hour,
                20_000,
                4_000,
                2_000,
                500,
                20,
                500,
                100,
            ),
            // 跨 30s 窗口左边界：验证实时速度的重叠摊分。
            completed_mu(
                "zl-4",
                "s-zc-1",
                "shared-model",
                "shared-provider",
                Some("main"),
                now - 35_000,
                10_000,
                2_000,
                500,
                100,
                5,
                100,
                0,
            ),
        ];
        for row in &zc_live_rows {
            insert_zcode_mu(&idx, "zcode_live_model_usage", row);
            insert_zcode_mu(&zc, "model_usage", row);
        }
        // 取消状态：不进入主统计，但进入错误分析、活跃热力图（非 running）。
        let cancelled = MuFixture {
            id: "zl-3",
            session_id: "s-zc-1",
            model_id: "shared-model",
            provider_id: "shared-provider",
            agent: Some("main"),
            status: "cancelled",
            started_at: now - 5 * hour,
            duration_ms: Some(5_000),
            ttft_ms: Some(1_000),
            input_tokens: 800,
            output_tokens: 50,
            reasoning_tokens: 0,
            cache_read: 200,
            cache_write: 0,
            retry_count: 0,
            cancelled_by_user: 1,
            context_exceeded: 0,
            error_type: Some("user_cancelled"),
            error_code: Some("cancelled"),
            error_message: Some("cancelled by user"),
        };
        insert_zcode_mu(&idx, "zcode_live_model_usage", &cancelled);
        insert_zcode_mu(&zc, "model_usage", &cancelled);

        // ZCode 历史行：与实时行共用同一会话；含 CNY、exempt、同模型跨分区。
        let zh_rows = [
            completed_mu(
                "zh-1",
                "s-zc-1",
                "cny-model",
                "shared-provider",
                Some("main"),
                now - 26 * hour,
                15_000,
                3_000,
                3_000,
                600,
                30,
                600,
                150,
            ),
            completed_mu(
                "zh-2",
                "s-zc-1",
                "exempt-model",
                "local-provider",
                Some("main"),
                now - 27 * hour,
                8_000,
                1_000,
                500,
                100,
                0,
                0,
                0,
            ),
            completed_mu(
                "zh-3",
                "s-zc-1",
                "shared-model",
                "shared-provider",
                Some("main"),
                now - 25 * hour,
                9_000,
                1_500,
                600,
                120,
                12,
                100,
                20,
            ),
        ];
        for row in &zh_rows {
            insert_zcode_mu(&idx, "zcode_history_model_usage", row);
        }

        // DSH：原生多模型（同 provider 混用 USD/CNY）、error、running、未定价/全 0。
        let dsh_rows = [
            completed_mu(
                "dsh-1",
                "s-dsh-1",
                "shared-model",
                "shared-provider",
                Some("main"),
                now - 18_000,
                12_000,
                3_000,
                2_000,
                400,
                40,
                500,
                100,
            ),
            completed_mu(
                "dsh-2",
                "s-dsh-child",
                "cny-model",
                "shared-provider",
                Some("worker"),
                now - 10_000,
                6_000,
                1_000,
                500,
                150,
                15,
                100,
                0,
            ),
            completed_mu(
                "dsh-3",
                "s-dsh-root",
                "shared-model",
                "shared-provider",
                Some("main"),
                now - 20 * hour,
                30_000,
                5_000,
                4_000,
                800,
                80,
                1_000,
                200,
            ),
            completed_mu(
                "dsh-5",
                "s-dsh-1",
                "unpriced-model",
                "relay-x",
                Some("main"),
                now - 2 * hour,
                7_000,
                1_500,
                700,
                120,
                10,
                100,
                0,
            ),
            completed_mu(
                "dsh-6",
                "s-dsh-child",
                "zero-model",
                "relay-x",
                Some("worker"),
                now - 90 * min,
                5_000,
                1_000,
                300,
                60,
                5,
                50,
                0,
            ),
        ];
        for row in &dsh_rows {
            insert_step_mu(&idx, "dsh_model_usage", row);
        }
        // worker 失败：error_type/error_code 进入错误分组与模型/供应商/项目/代理错误数。
        let dsh_error = MuFixture {
            id: "dsh-4",
            session_id: "s-dsh-child",
            model_id: "shared-model",
            provider_id: "shared-provider",
            agent: Some("worker"),
            status: "error",
            started_at: now - 4 * hour,
            duration_ms: Some(4_000),
            ttft_ms: Some(1_000),
            input_tokens: 1_200,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_read: 300,
            cache_write: 0,
            retry_count: 2,
            cancelled_by_user: 0,
            context_exceeded: 1,
            error_type: Some("worker_crash"),
            error_code: Some("3221226505"),
            error_message: Some("worker crashed"),
        };
        insert_step_mu(&idx, "dsh_model_usage", &dsh_error);
        // running 行只进入 in_flight，不进入历史统计/错误/热力图；SQL 侧也排除 running。
        let dsh_running = MuFixture {
            id: "dsh-run",
            session_id: "s-dsh-running",
            model_id: "shared-model",
            provider_id: "shared-provider",
            agent: Some("worker"),
            status: "running",
            started_at: now - 5_000,
            duration_ms: None,
            ttft_ms: None,
            input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_read: 0,
            cache_write: 0,
            retry_count: 0,
            cancelled_by_user: 0,
            context_exceeded: 0,
            error_type: None,
            error_code: None,
            error_message: None,
        };
        insert_step_mu(&idx, "dsh_model_usage", &dsh_running);

        // Others 原生 + bench:* 行（bench 行在 Others 表内用 session 前缀区分）。
        let others_rows = [
            completed_mu(
                "ot-1",
                "sayit:s1",
                "shared-model",
                "workbuddy",
                Some("SayIt"),
                now - 12_000,
                5_000,
                1_000,
                400,
                80,
                8,
                50,
                0,
            ),
            completed_mu(
                "ot-2",
                "sayit:s1",
                "exempt-model",
                "workbuddy",
                Some("SayIt"),
                now - 3 * hour,
                4_000,
                800,
                250,
                50,
                5,
                20,
                0,
            ),
            completed_mu(
                "ot-bench-1",
                "bench:r1:p6-doubao",
                "shared-model",
                "doubao-cloud",
                Some("Others"),
                now - 2 * hour,
                8_000,
                1_200,
                900,
                180,
                18,
                100,
                0,
            ),
        ];
        for row in &others_rows {
            insert_step_mu(&idx, "others_model_usage", row);
        }

        // AI Bench：ZCode / DSH 各自归入目标源的 bench_model_usage。
        insert_bench_mu(
            &idx,
            &completed_mu(
                "bench-zc-1",
                "bench:r1:p0-zc",
                "shared-model",
                "shared-provider",
                Some("main"),
                now - 28 * hour,
                11_000,
                2_500,
                1_100,
                250,
                25,
                300,
                25,
            ),
            "zcode",
        );
        insert_bench_mu(
            &idx,
            &completed_mu(
                "bench-dsh-1",
                "bench:r1:p1-dsh",
                "shared-model",
                "shared-provider",
                Some("main"),
                now - 2 * hour,
                9_000,
                2_000,
                1_500,
                300,
                30,
                400,
                50,
            ),
            "dsh",
        );

        // 工具：zcode 实时（同时写 zc.tool_usage 镜像）、zcode 历史、DSH 原生 + bench、Others。
        let zcode_live_tools = [
            ("read_file", "completed", now - 24_000, 40),
            ("read_file", "completed", now - 23_000, 60),
            ("run_command", "error", now - 22_000, 250),
        ];
        for (tool, status, started_at, duration) in zcode_live_tools {
            insert_zcode_live_tool(&idx, "s-zc-1", tool, status, started_at, duration);
            insert_zc_db_tool(&zc, "s-zc-1", tool, status, started_at, duration);
        }
        insert_zcode_history_tool(
            &idx,
            "zh-tool-1",
            "s-zc-1",
            "grep",
            "completed",
            now - 25 * hour,
            30,
        );
        insert_zcode_history_tool(
            &idx,
            "zh-tool-2",
            "s-zc-1",
            "grep",
            "cancelled",
            now - 24 * hour,
            20,
        );
        insert_bench_tool(
            &idx,
            "bench-tool-zc-1",
            "bench:r1:p0-zc",
            "zcode",
            "search",
            "completed",
            now - 27 * hour,
            80,
        );
        insert_step_tool(
            &idx,
            "dsh_tool_usage",
            "dsh-tool-1",
            "s-dsh-1",
            "bash",
            "completed",
            now - 17_000,
            100,
        );
        insert_step_tool(
            &idx,
            "dsh_tool_usage",
            "dsh-tool-2",
            "s-dsh-1",
            "bash",
            "error",
            now - 16_000,
            300,
        );
        insert_step_tool(
            &idx,
            "dsh_tool_usage",
            "dsh-tool-3",
            "s-dsh-child",
            "edit_file",
            "completed",
            now - 9_000,
            50,
        );
        insert_bench_tool(
            &idx,
            "bench-tool-dsh-1",
            "bench:r1:p1-dsh",
            "dsh",
            "bash",
            "error",
            now - 2 * hour,
            400,
        );
        insert_step_tool(
            &idx,
            "others_tool_usage",
            "ot-tool-1",
            "sayit:s1",
            "sayit_transcribe",
            "completed",
            now - 11_000,
            70,
        );
        insert_step_tool(
            &idx,
            "others_tool_usage",
            "ot-tool-2",
            "sayit:s1",
            "sayit_transcribe",
            "cancelled",
            now - 10_000,
            20,
        );

        drop(zc);
        drop(idx);

        let mut provider_names = HashMap::new();
        provider_names.insert("zc:shared-provider".to_string(), "ZCode Shared Relay".to_string());
        provider_names.insert("dsh:shared-provider".to_string(), "DSH Shared Relay".to_string());
        provider_names.insert("ot:workbuddy".to_string(), "WorkBuddy".to_string());
        provider_names.insert("ot:doubao-cloud".to_string(), "豆包工作".to_string());
        // dsh:relay-x / zc:local-provider 故意不映射，验证回退为 provider_id。

        SyntheticParityFixture {
            _dir: dir,
            index_path,
            zcode_path,
            pricing_path,
            now,
            provider_names,
        }
    }

    fn assert_close(label: &str, got: f64, exp: f64) {
        assert!(
            approx_eq(got, exp, 1e-8),
            "{label}: got={got} exp={exp}"
        );
    }

    fn assert_opt_close(label: &str, got: Option<f64>, exp: Option<f64>) {
        assert!(
            opt_approx_eq(got, exp, 1e-8),
            "{label}: got={got:?} exp={exp:?}"
        );
    }

    fn keyed_map<'a, T, K>(
        label: &str,
        items: &'a [T],
        mut key: impl FnMut(&T) -> K,
    ) -> HashMap<K, &'a T>
    where
        K: Eq + std::hash::Hash + std::fmt::Debug,
    {
        let mut map = HashMap::with_capacity(items.len());
        for item in items {
            let k = key(item);
            assert!(
                map.insert(k, item).is_none(),
                "{label}: duplicate key"
            );
        }
        map
    }

    fn assert_summary_eq(label: &str, got: &Summary, exp: &Summary) {
        assert_eq!(got.requests, exp.requests, "{label}.requests");
        assert_eq!(got.sessions, exp.sessions, "{label}.sessions");
        assert_eq!(got.input_tokens, exp.input_tokens, "{label}.input_tokens");
        assert_eq!(got.output_tokens, exp.output_tokens, "{label}.output_tokens");
        assert_eq!(got.reasoning_tokens, exp.reasoning_tokens, "{label}.reasoning_tokens");
        assert_eq!(got.cache_read_tokens, exp.cache_read_tokens, "{label}.cache_read_tokens");
        assert_eq!(got.cache_create_tokens, exp.cache_create_tokens, "{label}.cache_create_tokens");
        assert_opt_close(
            &format!("{label}.tokens_per_sec"),
            got.tokens_per_sec,
            exp.tokens_per_sec,
        );
        assert_opt_close(
            &format!("{label}.decode_tokens_per_sec"),
            got.decode_tokens_per_sec,
            exp.decode_tokens_per_sec,
        );
        assert_close(&format!("{label}.cost"), got.cost, exp.cost);
        assert_close(&format!("{label}.cost_usd"), got.cost_usd, exp.cost_usd);
        assert_close(&format!("{label}.cost_cny"), got.cost_cny, exp.cost_cny);
        assert_close(&format!("{label}.cache_savings"), got.cache_savings, exp.cache_savings);
        assert_close(
            &format!("{label}.cache_savings_usd"),
            got.cache_savings_usd,
            exp.cache_savings_usd,
        );
        assert_close(
            &format!("{label}.cache_savings_cny"),
            got.cache_savings_cny,
            exp.cache_savings_cny,
        );
        assert_eq!(got.unpriced_models, exp.unpriced_models, "{label}.unpriced_models");
        assert_eq!(got.collab_sessions, exp.collab_sessions, "{label}.collab_sessions");
        assert_eq!(
            got.collab_offloaded_requests,
            exp.collab_offloaded_requests,
            "{label}.collab_offloaded_requests"
        );
        assert_eq!(
            got.collab_offloaded_tokens,
            exp.collab_offloaded_tokens,
            "{label}.collab_offloaded_tokens"
        );
    }

    fn assert_token_cost_eq(label: &str, got: &TokenCost, exp: &TokenCost) {
        assert_eq!(got.tokens, exp.tokens, "{label}.tokens");
        assert_close(&format!("{label}.cost"), got.cost, exp.cost);
        assert_opt_close(
            &format!("{label}.tokens_per_sec"),
            got.tokens_per_sec,
            exp.tokens_per_sec,
        );
        assert_opt_close(
            &format!("{label}.decode_tokens_per_sec"),
            got.decode_tokens_per_sec,
            exp.decode_tokens_per_sec,
        );
        assert_eq!(got.avg_ttft_ms, exp.avg_ttft_ms, "{label}.avg_ttft_ms");
        assert_opt_close(
            &format!("{label}.cache_hit_rate"),
            got.cache_hit_rate,
            exp.cache_hit_rate,
        );
        assert_eq!(got.speed_output_tokens, exp.speed_output_tokens, "{label}.speed_output_tokens");
        assert_eq!(got.speed_duration_ms, exp.speed_duration_ms, "{label}.speed_duration_ms");
        assert_eq!(got.decode_output_tokens, exp.decode_output_tokens, "{label}.decode_output_tokens");
        assert_eq!(got.decode_duration_ms, exp.decode_duration_ms, "{label}.decode_duration_ms");
        assert_eq!(got.ttft_sum_ms, exp.ttft_sum_ms, "{label}.ttft_sum_ms");
        assert_eq!(got.ttft_count, exp.ttft_count, "{label}.ttft_count");
        assert_eq!(got.cache_read_tokens, exp.cache_read_tokens, "{label}.cache_read_tokens");
        assert_eq!(got.prompt_tokens, exp.prompt_tokens, "{label}.prompt_tokens");
        // flow_tokens_per_sec / flow_output_tokens / flow_active_ms 目前只有
        // AnalyticsEngine 产出，旧 SQL 查询层固定为 None/0；这里不把该已知差异当 parity。
    }

    fn assert_trend_eq(label: &str, got: &[TrendPoint], exp: &[TrendPoint]) {
        let got_map = keyed_map(label, got, |t| t.bucket.clone());
        let exp_map = keyed_map(label, exp, |t| t.bucket.clone());
        assert_eq!(got_map.len(), exp_map.len(), "{label}: bucket count");
        for (bucket, g) in &got_map {
            let e = exp_map
                .get(bucket)
                .unwrap_or_else(|| panic!("{label}: missing bucket {bucket}"));
            let b = format!("{label}[{bucket}]");
            assert_eq!(g.input_tokens, e.input_tokens, "{b}.input_tokens");
            assert_eq!(g.output_tokens, e.output_tokens, "{b}.output_tokens");
            assert_eq!(g.cache_read_tokens, e.cache_read_tokens, "{b}.cache_read_tokens");
            assert_eq!(g.cache_create_tokens, e.cache_create_tokens, "{b}.cache_create_tokens");
            assert_opt_close(&format!("{b}.tokens_per_sec"), g.tokens_per_sec, e.tokens_per_sec);
            assert_opt_close(
                &format!("{b}.decode_tokens_per_sec"),
                g.decode_tokens_per_sec,
                e.decode_tokens_per_sec,
            );
            assert_close(&format!("{b}.cost"), g.cost, e.cost);
            assert_eq!(g.by_source, e.by_source, "{b}.by_source");
            assert_eq!(g.speed_output_tokens, e.speed_output_tokens, "{b}.speed_output_tokens");
            assert_eq!(g.speed_duration_ms, e.speed_duration_ms, "{b}.speed_duration_ms");
            assert_eq!(g.decode_output_tokens, e.decode_output_tokens, "{b}.decode_output_tokens");
            assert_eq!(g.decode_duration_ms, e.decode_duration_ms, "{b}.decode_duration_ms");
            assert_eq!(g.sources.len(), e.sources.len(), "{b}.sources.len");
            for (source, gc) in &g.sources {
                let ec = e
                    .sources
                    .get(source)
                    .unwrap_or_else(|| panic!("{b}: missing source {source}"));
                assert_token_cost_eq(&format!("{b}.sources[{source}]"), gc, ec);
            }
        }
    }

    fn assert_model_trend_eq(label: &str, got: &[ModelTrendPoint], exp: &[ModelTrendPoint]) {
        let got_map = keyed_map(label, got, |t| t.bucket.clone());
        let exp_map = keyed_map(label, exp, |t| t.bucket.clone());
        assert_eq!(got_map.len(), exp_map.len(), "{label}: bucket count");
        for (bucket, g) in &got_map {
            let e = exp_map
                .get(bucket)
                .unwrap_or_else(|| panic!("{label}: missing bucket {bucket}"));
            let b = format!("{label}[{bucket}]");
            assert_eq!(g.models.len(), e.models.len(), "{b}.models.len");
            for (model, gc) in &g.models {
                let ec = e
                    .models
                    .get(model)
                    .unwrap_or_else(|| panic!("{b}: missing model {model}"));
                assert_token_cost_eq(&format!("{b}.models[{model}]"), gc, ec);
            }
        }
    }

    fn assert_provider_trend_eq(
        label: &str,
        got: &[ProviderTrendPoint],
        exp: &[ProviderTrendPoint],
    ) {
        let got_map = keyed_map(label, got, |t| t.bucket.clone());
        let exp_map = keyed_map(label, exp, |t| t.bucket.clone());
        assert_eq!(got_map.len(), exp_map.len(), "{label}: bucket count");
        for (bucket, g) in &got_map {
            let e = exp_map
                .get(bucket)
                .unwrap_or_else(|| panic!("{label}: missing bucket {bucket}"));
            let b = format!("{label}[{bucket}]");
            assert_eq!(g.providers.len(), e.providers.len(), "{b}.providers.len");
            for (provider, gc) in &g.providers {
                let ec = e
                    .providers
                    .get(provider)
                    .unwrap_or_else(|| panic!("{b}: missing provider {provider}"));
                assert_token_cost_eq(&format!("{b}.providers[{provider}]"), gc, ec);
            }
        }
    }

    fn assert_monthly_trend_eq(label: &str, got: &[MonthPoint], exp: &[MonthPoint]) {
        let got_map = keyed_map(label, got, |m| m.bucket.clone());
        let exp_map = keyed_map(label, exp, |m| m.bucket.clone());
        assert_eq!(got_map.len(), exp_map.len(), "{label}: bucket count");
        for (bucket, g) in &got_map {
            let e = exp_map
                .get(bucket)
                .unwrap_or_else(|| panic!("{label}: missing bucket {bucket}"));
            let b = format!("{label}[{bucket}]");
            assert_eq!(g.requests, e.requests, "{b}.requests");
            assert_eq!(g.input_tokens, e.input_tokens, "{b}.input_tokens");
            assert_eq!(g.output_tokens, e.output_tokens, "{b}.output_tokens");
            assert_eq!(g.cache_read_tokens, e.cache_read_tokens, "{b}.cache_read_tokens");
            assert_eq!(g.cache_create_tokens, e.cache_create_tokens, "{b}.cache_create_tokens");
            assert_opt_close(&format!("{b}.tokens_per_sec"), g.tokens_per_sec, e.tokens_per_sec);
            assert_opt_close(
                &format!("{b}.decode_tokens_per_sec"),
                g.decode_tokens_per_sec,
                e.decode_tokens_per_sec,
            );
            assert_close(&format!("{b}.cost"), g.cost, e.cost);
            assert_eq!(g.by_source, e.by_source, "{b}.by_source");
            assert_eq!(g.sources.len(), e.sources.len(), "{b}.sources.len");
            for (source, gc) in &g.sources {
                let ec = e
                    .sources
                    .get(source)
                    .unwrap_or_else(|| panic!("{b}: missing source {source}"));
                assert_token_cost_eq(&format!("{b}.sources[{source}]"), gc, ec);
            }
        }
    }

    fn assert_models_eq(label: &str, got: &[ModelStat], exp: &[ModelStat]) {
        let got_map = keyed_map(label, got, |m| (m.source.clone(), m.model_id.clone()));
        let exp_map = keyed_map(label, exp, |m| (m.source.clone(), m.model_id.clone()));
        assert_eq!(got_map.len(), exp_map.len(), "{label}: row count");
        for (k, g) in &got_map {
            let e = exp_map
                .get(k)
                .unwrap_or_else(|| panic!("{label}: missing model {k:?}"));
            let l = format!("{label}{k:?}");
            assert_eq!(g.requests, e.requests, "{l}.requests");
            assert_eq!(g.sessions, e.sessions, "{l}.sessions");
            assert_eq!(g.input_tokens, e.input_tokens, "{l}.input_tokens");
            assert_eq!(g.output_tokens, e.output_tokens, "{l}.output_tokens");
            assert_eq!(g.cache_read_tokens, e.cache_read_tokens, "{l}.cache_read_tokens");
            assert_eq!(g.cache_create_tokens, e.cache_create_tokens, "{l}.cache_create_tokens");
            assert_opt_close(&format!("{l}.tokens_per_sec"), g.tokens_per_sec, e.tokens_per_sec);
            assert_opt_close(
                &format!("{l}.decode_tokens_per_sec"),
                g.decode_tokens_per_sec,
                e.decode_tokens_per_sec,
            );
            assert_eq!(g.avg_ttft_ms, e.avg_ttft_ms, "{l}.avg_ttft_ms");
            assert_close(&format!("{l}.cost"), g.cost, e.cost);
            assert_eq!(g.currency, e.currency, "{l}.currency");
            assert_eq!(g.priced, e.priced, "{l}.priced");
            assert_eq!(g.errors, e.errors, "{l}.errors");
            assert_eq!(g.speed_output_tokens, e.speed_output_tokens, "{l}.speed_output_tokens");
            assert_eq!(g.speed_duration_ms, e.speed_duration_ms, "{l}.speed_duration_ms");
            assert_eq!(g.decode_output_tokens, e.decode_output_tokens, "{l}.decode_output_tokens");
            assert_eq!(g.decode_duration_ms, e.decode_duration_ms, "{l}.decode_duration_ms");
            assert_eq!(g.ttft_sum_ms, e.ttft_sum_ms, "{l}.ttft_sum_ms");
            assert_eq!(g.ttft_count, e.ttft_count, "{l}.ttft_count");
        }
    }

    fn assert_agents_eq(label: &str, got: &[AgentStat], exp: &[AgentStat]) {
        let got_map = keyed_map(label, got, |a| (a.source.clone(), a.agent.clone()));
        let exp_map = keyed_map(label, exp, |a| (a.source.clone(), a.agent.clone()));
        assert_eq!(got_map.len(), exp_map.len(), "{label}: row count");
        for (k, g) in &got_map {
            let e = exp_map
                .get(k)
                .unwrap_or_else(|| panic!("{label}: missing agent {k:?}"));
            let l = format!("{label}{k:?}");
            assert_eq!(g.requests, e.requests, "{l}.requests");
            assert_eq!(g.sessions, e.sessions, "{l}.sessions");
            assert_eq!(g.input_tokens, e.input_tokens, "{l}.input_tokens");
            assert_eq!(g.output_tokens, e.output_tokens, "{l}.output_tokens");
            assert_eq!(g.cache_read_tokens, e.cache_read_tokens, "{l}.cache_read_tokens");
            assert_eq!(g.cache_create_tokens, e.cache_create_tokens, "{l}.cache_create_tokens");
            assert_opt_close(&format!("{l}.tokens_per_sec"), g.tokens_per_sec, e.tokens_per_sec);
            assert_opt_close(
                &format!("{l}.decode_tokens_per_sec"),
                g.decode_tokens_per_sec,
                e.decode_tokens_per_sec,
            );
            assert_eq!(g.avg_ttft_ms, e.avg_ttft_ms, "{l}.avg_ttft_ms");
            assert_eq!(g.errors, e.errors, "{l}.errors");
        }
    }

    fn assert_projects_eq(label: &str, got: &[ProjectStat], exp: &[ProjectStat]) {
        let got_map = keyed_map(label, got, |p| p.directory.clone());
        let exp_map = keyed_map(label, exp, |p| p.directory.clone());
        assert_eq!(got_map.len(), exp_map.len(), "{label}: row count");
        for (k, g) in &got_map {
            let e = exp_map
                .get(k)
                .unwrap_or_else(|| panic!("{label}: missing project {k}"));
            let l = format!("{label}[{k}]");
            assert_eq!(g.name, e.name, "{l}.name");
            assert_eq!(g.requests, e.requests, "{l}.requests");
            assert_eq!(g.sessions, e.sessions, "{l}.sessions");
            assert_eq!(g.input_tokens, e.input_tokens, "{l}.input_tokens");
            assert_eq!(g.output_tokens, e.output_tokens, "{l}.output_tokens");
            assert_eq!(g.cache_read_tokens, e.cache_read_tokens, "{l}.cache_read_tokens");
            assert_eq!(g.cache_create_tokens, e.cache_create_tokens, "{l}.cache_create_tokens");
            assert_eq!(g.total_tokens, e.total_tokens, "{l}.total_tokens");
            assert_opt_close(&format!("{l}.tokens_per_sec"), g.tokens_per_sec, e.tokens_per_sec);
            assert_opt_close(
                &format!("{l}.decode_tokens_per_sec"),
                g.decode_tokens_per_sec,
                e.decode_tokens_per_sec,
            );
            assert_eq!(g.avg_ttft_ms, e.avg_ttft_ms, "{l}.avg_ttft_ms");
            assert_close(&format!("{l}.cost"), g.cost, e.cost);
            assert_close(&format!("{l}.cost_usd"), g.cost_usd, e.cost_usd);
            assert_close(&format!("{l}.cost_cny"), g.cost_cny, e.cost_cny);
            assert_eq!(g.errors, e.errors, "{l}.errors");
            assert_eq!(g.by_source, e.by_source, "{l}.by_source");
            assert_eq!(g.by_model, e.by_model, "{l}.by_model");
        }
    }

    fn assert_provider_model_eq(label: &str, got: &ProviderModelStat, exp: &ProviderModelStat) {
        assert_eq!(got.model_id, exp.model_id, "{label}.model_id");
        assert_eq!(got.requests, exp.requests, "{label}.requests");
        assert_eq!(got.sessions, exp.sessions, "{label}.sessions");
        assert_eq!(got.input_tokens, exp.input_tokens, "{label}.input_tokens");
        assert_eq!(got.output_tokens, exp.output_tokens, "{label}.output_tokens");
        assert_eq!(got.cache_read_tokens, exp.cache_read_tokens, "{label}.cache_read_tokens");
        assert_eq!(got.cache_create_tokens, exp.cache_create_tokens, "{label}.cache_create_tokens");
        assert_eq!(got.total_tokens, exp.total_tokens, "{label}.total_tokens");
        assert_opt_close(
            &format!("{label}.tokens_per_sec"),
            got.tokens_per_sec,
            exp.tokens_per_sec,
        );
        assert_opt_close(
            &format!("{label}.decode_tokens_per_sec"),
            got.decode_tokens_per_sec,
            exp.decode_tokens_per_sec,
        );
        assert_eq!(got.avg_ttft_ms, exp.avg_ttft_ms, "{label}.avg_ttft_ms");
        assert_close(&format!("{label}.cost"), got.cost, exp.cost);
        assert_eq!(got.currency, exp.currency, "{label}.currency");
        assert_eq!(got.priced, exp.priced, "{label}.priced");
        assert_eq!(got.errors, exp.errors, "{label}.errors");
        assert_eq!(got.speed_output_tokens, exp.speed_output_tokens, "{label}.speed_output_tokens");
        assert_eq!(got.speed_duration_ms, exp.speed_duration_ms, "{label}.speed_duration_ms");
        assert_eq!(got.decode_output_tokens, exp.decode_output_tokens, "{label}.decode_output_tokens");
        assert_eq!(got.decode_duration_ms, exp.decode_duration_ms, "{label}.decode_duration_ms");
        assert_eq!(got.ttft_sum_ms, exp.ttft_sum_ms, "{label}.ttft_sum_ms");
        assert_eq!(got.ttft_count, exp.ttft_count, "{label}.ttft_count");
    }

    fn assert_providers_eq(label: &str, got: &[ProviderStat], exp: &[ProviderStat]) {
        let got_map = keyed_map(label, got, |p| (p.source.clone(), p.provider_id.clone()));
        let exp_map = keyed_map(label, exp, |p| (p.source.clone(), p.provider_id.clone()));
        assert_eq!(got_map.len(), exp_map.len(), "{label}: row count");
        for (k, g) in &got_map {
            let e = exp_map
                .get(k)
                .unwrap_or_else(|| panic!("{label}: missing provider {k:?}"));
            let l = format!("{label}{k:?}");
            assert_eq!(g.name, e.name, "{l}.name");
            assert_eq!(g.requests, e.requests, "{l}.requests");
            assert_eq!(g.sessions, e.sessions, "{l}.sessions");
            assert_eq!(g.input_tokens, e.input_tokens, "{l}.input_tokens");
            assert_eq!(g.output_tokens, e.output_tokens, "{l}.output_tokens");
            assert_eq!(g.cache_read_tokens, e.cache_read_tokens, "{l}.cache_read_tokens");
            assert_eq!(g.cache_create_tokens, e.cache_create_tokens, "{l}.cache_create_tokens");
            assert_eq!(g.total_tokens, e.total_tokens, "{l}.total_tokens");
            assert_opt_close(&format!("{l}.tokens_per_sec"), g.tokens_per_sec, e.tokens_per_sec);
            assert_opt_close(
                &format!("{l}.decode_tokens_per_sec"),
                g.decode_tokens_per_sec,
                e.decode_tokens_per_sec,
            );
            assert_eq!(g.avg_ttft_ms, e.avg_ttft_ms, "{l}.avg_ttft_ms");
            assert_close(&format!("{l}.cost"), g.cost, e.cost);
            assert_close(&format!("{l}.cost_usd"), g.cost_usd, e.cost_usd);
            assert_close(&format!("{l}.cost_cny"), g.cost_cny, e.cost_cny);
            assert_eq!(g.errors, e.errors, "{l}.errors");
            assert_eq!(g.speed_output_tokens, e.speed_output_tokens, "{l}.speed_output_tokens");
            assert_eq!(g.speed_duration_ms, e.speed_duration_ms, "{l}.speed_duration_ms");
            assert_eq!(g.decode_output_tokens, e.decode_output_tokens, "{l}.decode_output_tokens");
            assert_eq!(g.decode_duration_ms, e.decode_duration_ms, "{l}.decode_duration_ms");
            assert_eq!(g.ttft_sum_ms, e.ttft_sum_ms, "{l}.ttft_sum_ms");
            assert_eq!(g.ttft_count, e.ttft_count, "{l}.ttft_count");
            let gm = keyed_map(&format!("{l}.models"), &g.models, |m| m.model_id.clone());
            let em = keyed_map(&format!("{l}.models"), &e.models, |m| m.model_id.clone());
            assert_eq!(gm.len(), em.len(), "{l}.models.len");
            for (model, gpm) in &gm {
                let epm = em
                    .get(model)
                    .unwrap_or_else(|| panic!("{l}: missing provider model {model}"));
                assert_provider_model_eq(&format!("{l}.models[{model}]"), gpm, epm);
            }
        }
    }

    fn assert_tools_eq(label: &str, got: &[ToolStat], exp: &[ToolStat]) {
        let got_map = keyed_map(label, got, |t| (t.source.clone(), t.tool_name.clone()));
        let exp_map = keyed_map(label, exp, |t| (t.source.clone(), t.tool_name.clone()));
        assert_eq!(got_map.len(), exp_map.len(), "{label}: row count");
        for (k, g) in &got_map {
            let e = exp_map
                .get(k)
                .unwrap_or_else(|| panic!("{label}: missing tool {k:?}"));
            let l = format!("{label}{k:?}");
            assert_eq!(g.calls, e.calls, "{l}.calls");
            assert_eq!(g.errors, e.errors, "{l}.errors");
            assert_eq!(g.cancelled, e.cancelled, "{l}.cancelled");
            assert_eq!(g.avg_ms, e.avg_ms, "{l}.avg_ms");
            assert_eq!(g.max_ms, e.max_ms, "{l}.max_ms");
        }
    }

    fn assert_errors_eq(label: &str, got: &ErrorStats, exp: &ErrorStats) {
        assert_eq!(got.total, exp.total, "{label}.total");
        assert_eq!(got.completed, exp.completed, "{label}.completed");
        assert_eq!(got.error, exp.error, "{label}.error");
        assert_eq!(got.cancelled, exp.cancelled, "{label}.cancelled");
        assert_eq!(got.cancelled_by_user, exp.cancelled_by_user, "{label}.cancelled_by_user");
        assert_eq!(got.retried_requests, exp.retried_requests, "{label}.retried_requests");
        assert_eq!(got.context_exceeded, exp.context_exceeded, "{label}.context_exceeded");
        let got_map = keyed_map(label, &got.groups, |g| {
            (g.error_type.clone(), g.error_code.clone())
        });
        let exp_map = keyed_map(label, &exp.groups, |g| {
            (g.error_type.clone(), g.error_code.clone())
        });
        assert_eq!(got_map.len(), exp_map.len(), "{label}: group count");
        for (k, g) in &got_map {
            let e = exp_map
                .get(k)
                .unwrap_or_else(|| panic!("{label}: missing error group {k:?}"));
            let l = format!("{label}{k:?}");
            assert_eq!(g.count, e.count, "{l}.count");
            assert_eq!(g.sample_message, e.sample_message, "{l}.sample_message");
            // SQL get_error_stats 不填 sources/models/last_seen_at；这三项是引擎侧附加归属信息。
        }
    }

    fn assert_latency_eq(label: &str, got: &[LatencyStat], exp: &[LatencyStat]) {
        let got_map = keyed_map(label, got, |l| (l.source.clone(), l.model_id.clone()));
        let exp_map = keyed_map(label, exp, |l| (l.source.clone(), l.model_id.clone()));
        assert_eq!(got_map.len(), exp_map.len(), "{label}: row count");
        for (k, g) in &got_map {
            let e = exp_map
                .get(k)
                .unwrap_or_else(|| panic!("{label}: missing latency {k:?}"));
            let l = format!("{label}{k:?}");
            assert_eq!(g.requests, e.requests, "{l}.requests");
            assert_eq!(g.avg_ms, e.avg_ms, "{l}.avg_ms");
            assert_eq!(g.p50_ms, e.p50_ms, "{l}.p50_ms");
            assert_eq!(g.p95_ms, e.p95_ms, "{l}.p95_ms");
            assert_eq!(g.ttft_p50_ms, e.ttft_p50_ms, "{l}.ttft_p50_ms");
            assert_eq!(g.ttft_p95_ms, e.ttft_p95_ms, "{l}.ttft_p95_ms");
            assert_opt_close(&format!("{l}.tokens_per_sec"), g.tokens_per_sec, e.tokens_per_sec);
            assert_opt_close(
                &format!("{l}.decode_tokens_per_sec"),
                g.decode_tokens_per_sec,
                e.decode_tokens_per_sec,
            );
        }
    }

    fn assert_activity_eq(label: &str, got: &[HeatCell], exp: &[HeatCell]) {
        let got_map = keyed_map(label, got, |c| (c.day.clone(), c.hour));
        let exp_map = keyed_map(label, exp, |c| (c.day.clone(), c.hour));
        assert_eq!(got_map.len(), exp_map.len(), "{label}: cell count");
        for (k, g) in &got_map {
            let e = exp_map
                .get(k)
                .unwrap_or_else(|| panic!("{label}: missing heat cell {k:?}"));
            let l = format!("{label}{k:?}");
            assert_eq!(g.dow, e.dow, "{l}.dow");
            assert_eq!(g.tokens, e.tokens, "{l}.tokens");
            assert_eq!(g.by_source, e.by_source, "{l}.by_source");
        }
    }

    fn assert_source_totals_eq(label: &str, got: &[SourceTotal], exp: &[SourceTotal]) {
        let got_map = keyed_map(label, got, |s| s.source.clone());
        let exp_map = keyed_map(label, exp, |s| s.source.clone());
        assert_eq!(got_map.len(), exp_map.len(), "{label}: row count");
        for (k, g) in &got_map {
            let e = exp_map
                .get(k)
                .unwrap_or_else(|| panic!("{label}: missing source total {k}"));
            let l = format!("{label}[{k}]");
            assert_eq!(g.input_tokens, e.input_tokens, "{l}.input_tokens");
            assert_eq!(g.output_tokens, e.output_tokens, "{l}.output_tokens");
            assert_eq!(g.requests, e.requests, "{l}.requests");
        }
    }

    fn assert_token_rate_eq(label: &str, got: &TokenRate, exp: &TokenRate) {
        assert_eq!(got.window_sec, exp.window_sec, "{label}.window_sec");
        assert_eq!(got.window_from, exp.window_from, "{label}.window_from");
        assert_eq!(got.sampled_at, exp.sampled_at, "{label}.sampled_at");
        assert_eq!(got.tokens, exp.tokens, "{label}.tokens");
        assert_eq!(got.input_tokens, exp.input_tokens, "{label}.input_tokens");
        assert_eq!(got.output_tokens, exp.output_tokens, "{label}.output_tokens");
        assert_eq!(got.cache_read_tokens, exp.cache_read_tokens, "{label}.cache_read_tokens");
        assert_close(&format!("{label}.tokens_per_sec"), got.tokens_per_sec, exp.tokens_per_sec);
        assert_close(
            &format!("{label}.output_tokens_per_sec"),
            got.output_tokens_per_sec,
            exp.output_tokens_per_sec,
        );
        assert_eq!(got.active_ms, exp.active_ms, "{label}.active_ms");
        assert_close(
            &format!("{label}.active_tokens_per_sec"),
            got.active_tokens_per_sec,
            exp.active_tokens_per_sec,
        );
        assert_close(
            &format!("{label}.decode_tokens_per_sec"),
            got.decode_tokens_per_sec,
            exp.decode_tokens_per_sec,
        );
        assert_close(&format!("{label}.concurrency"), got.concurrency, exp.concurrency);
        assert_eq!(got.requests, exp.requests, "{label}.requests");
        assert_eq!(got.sessions, exp.sessions, "{label}.sessions");

        let compare_live = got.in_flight_requests == 0 && exp.in_flight_requests == 0;
        if compare_live {
            assert_eq!(got.in_flight_requests, 0, "{label}.in_flight_requests");
            assert_eq!(got.in_flight_oldest_ms, None, "{label}.in_flight_oldest_ms");
            assert!(got.in_flight_by_source.is_empty(), "{label}.in_flight_by_source");
            assert_eq!(got.estimated_active_ms, exp.estimated_active_ms, "{label}.estimated_active_ms");
            assert_opt_close(
                &format!("{label}.estimated_active_tokens_per_sec"),
                got.estimated_active_tokens_per_sec,
                exp.estimated_active_tokens_per_sec,
            );
            assert_eq!(
                got.estimated_in_flight_output,
                exp.estimated_in_flight_output,
                "{label}.estimated_in_flight_output"
            );
            assert_opt_close(
                &format!("{label}.estimated_concurrency"),
                got.estimated_concurrency,
                exp.estimated_concurrency,
            );
            assert_eq!(got.live_output_tokens, exp.live_output_tokens, "{label}.live_output_tokens");
            assert_eq!(got.live_active_ms, exp.live_active_ms, "{label}.live_active_ms");
            assert_close(
                &format!("{label}.live_tokens_per_sec"),
                got.live_tokens_per_sec,
                exp.live_tokens_per_sec,
            );
            assert_close(
                &format!("{label}.live_concurrency"),
                got.live_concurrency,
                exp.live_concurrency,
            );
        } else {
            // SQL get_token_rate 只读落库 completed 行，不感知 in_flight；
            // 这里只验证纯实测字段一致，并确认引擎确实识别到 running 行。
            assert_eq!(exp.in_flight_requests, 0, "{label}: SQL should not see in_flight");
            assert!(got.in_flight_requests > 0, "{label}: engine should see in_flight");
            assert!(got.in_flight_oldest_ms.is_some(), "{label}.in_flight_oldest_ms");
            assert!(!got.in_flight_by_source.is_empty(), "{label}.in_flight_by_source");
        }

        let got_map = keyed_map(label, &got.by_source, |s| s.source.clone());
        let exp_map = keyed_map(label, &exp.by_source, |s| s.source.clone());
        assert_eq!(got_map.len(), exp_map.len(), "{label}: by_source count");
        for (source, g) in &got_map {
            let e = exp_map
                .get(source)
                .unwrap_or_else(|| panic!("{label}: missing rate source {source}"));
            let l = format!("{label}.by_source[{source}]");
            assert_eq!(g.output_tokens, e.output_tokens, "{l}.output_tokens");
            assert_eq!(g.input_tokens, e.input_tokens, "{l}.input_tokens");
            assert_eq!(g.cache_read_tokens, e.cache_read_tokens, "{l}.cache_read_tokens");
            assert_close(&format!("{l}.tokens_per_sec"), g.tokens_per_sec, e.tokens_per_sec);
            assert_eq!(g.requests, e.requests, "{l}.requests");
            assert_eq!(g.sessions, e.sessions, "{l}.sessions");
            if compare_live {
                assert_eq!(g.live_output_tokens, e.live_output_tokens, "{l}.live_output_tokens");
                assert_close(
                    &format!("{l}.live_tokens_per_sec"),
                    g.live_tokens_per_sec,
                    e.live_tokens_per_sec,
                );
            }
        }
    }

    fn parity_previous_range(range: &Range, now: i64) -> Option<Range> {
        let from = range.from?;
        let to = range.to.unwrap_or(now);
        if to <= from {
            return None;
        }
        let span = to - from;
        if range.to.is_none() && span < 86_400_000 {
            Some(Range {
                from: Some(from - 86_400_000),
                to: Some(now - 86_400_000),
            })
        } else {
            Some(Range {
                from: Some(from - span),
                to: Some(from - 1),
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn assert_sql_engine_parity(
        engine: &mut AnalyticsEngine,
        versions: [u64; PART_COUNT],
        sql_index_path: &Path,
        sql_zcode_path: &Path,
        range: &Range,
        filter: SourceFilter,
        data_scope: DataScope,
        pricing_path: &Path,
        provider_names: &HashMap<String, String>,
        now: i64,
        label: &str,
    ) {
        let got = engine.query_dashboard(
            versions,
            range,
            filter,
            data_scope,
            pricing_path,
            provider_names,
            Some(30),
            now,
            vec![],
            vec![],
        );

        let conn = unified::open_query(sql_index_path, sql_zcode_path, filter).unwrap();
        let conn_all =
            unified::open_query(sql_index_path, sql_zcode_path, SourceFilter::All).unwrap();

        let exp_summary = queries::get_summary(&conn, range, pricing_path).unwrap();
        let exp_trend = queries::get_trend(&conn, range, pricing_path, None).unwrap();
        let exp_model_trend = queries::get_trend_by_model(&conn, range, pricing_path, None).unwrap();
        let exp_provider_trend =
            queries::get_trend_by_provider(&conn, range, pricing_path, None).unwrap();
        let exp_monthly = queries::get_monthly_trend(&conn, range, pricing_path).unwrap();
        let exp_models = queries::get_model_stats(&conn, range, pricing_path).unwrap();
        let exp_projects = queries::get_project_stats(&conn, range, pricing_path).unwrap();
        let exp_providers =
            queries::get_provider_stats(&conn, range, pricing_path, provider_names).unwrap();
        let exp_tools = queries::get_tool_stats(&conn, range).unwrap();
        let exp_agents = queries::get_agent_stats(&conn, range).unwrap();
        let exp_errors = queries::get_error_stats(&conn, range).unwrap();
        let exp_latency = queries::get_latency_stats(&conn, range).unwrap();
        let exp_activity = queries::get_activity_heatmap(&conn, range).unwrap();
        let exp_source_totals = queries::get_source_totals(&conn_all, range).unwrap();
        let exp_rate = queries::get_token_rate(&conn, 30, now).unwrap();

        assert_summary_eq(&format!("{label}.summary"), &got.summary, &exp_summary);
        assert_trend_eq(&format!("{label}.trend"), &got.trend, &exp_trend);
        assert_model_trend_eq(
            &format!("{label}.model_trend"),
            &got.model_trend,
            &exp_model_trend,
        );
        assert_provider_trend_eq(
            &format!("{label}.provider_trend"),
            &got.provider_trend,
            &exp_provider_trend,
        );
        assert_monthly_trend_eq(
            &format!("{label}.monthly_trend"),
            &got.monthly_trend,
            &exp_monthly,
        );
        assert_models_eq(&format!("{label}.models"), &got.models, &exp_models);
        assert_projects_eq(&format!("{label}.projects"), &got.projects, &exp_projects);
        assert_providers_eq(&format!("{label}.providers"), &got.providers, &exp_providers);
        assert_tools_eq(&format!("{label}.tools"), &got.tools, &exp_tools);
        assert_agents_eq(&format!("{label}.agents"), &got.agents, &exp_agents);
        assert_errors_eq(&format!("{label}.errors"), &got.errors, &exp_errors);
        assert_latency_eq(&format!("{label}.latency"), &got.latency, &exp_latency);
        assert_activity_eq(&format!("{label}.activity"), &got.activity, &exp_activity);
        assert_source_totals_eq(
            &format!("{label}.source_totals"),
            &got.source_totals,
            &exp_source_totals,
        );
        assert_eq!(got.sources.len(), 0, "{label}.sources");
        assert_eq!(got.capabilities.len(), 0, "{label}.capabilities");
        assert!(got.live_summary.is_some(), "{label}.live_summary should be present");
        let got_rate = got.token_rate.as_ref().expect("rate_window_sec=Some(30)");
        assert_token_rate_eq(&format!("{label}.token_rate"), got_rate, &exp_rate);

        match parity_previous_range(range, now) {
            Some(prev_range) => {
                let exp_prev = queries::get_summary(&conn, &prev_range, pricing_path).unwrap();
                let got_prev = got
                    .previous_summary
                    .as_ref()
                    .unwrap_or_else(|| panic!("{label}: previous_summary should exist"));
                assert_summary_eq(
                    &format!("{label}.previous_summary"),
                    got_prev,
                    &exp_prev,
                );
            }
            None => assert!(
                got.previous_summary.is_none(),
                "{label}: previous_summary should be None"
            ),
        }

        // 显式周/月粒度走各自独立聚合路径，避免只锁默认桶粒度。
        let got_week = engine.query_trend(range, filter, pricing_path, Some(TrendGranularity::Week));
        let exp_week =
            queries::get_trend(&conn, range, pricing_path, Some(TrendGranularity::Week)).unwrap();
        assert_trend_eq(&format!("{label}.trend.week"), &got_week, &exp_week);

        let got_month =
            engine.query_trend(range, filter, pricing_path, Some(TrendGranularity::Month));
        let exp_month =
            queries::get_trend(&conn, range, pricing_path, Some(TrendGranularity::Month)).unwrap();
        assert_trend_eq(&format!("{label}.trend.month"), &got_month, &exp_month);

        let got_week_model = engine.query_trend_by_model(
            range,
            filter,
            pricing_path,
            Some(TrendGranularity::Week),
        );
        let exp_week_model =
            queries::get_trend_by_model(&conn, range, pricing_path, Some(TrendGranularity::Week))
                .unwrap();
        assert_model_trend_eq(
            &format!("{label}.model_trend.week"),
            &got_week_model,
            &exp_week_model,
        );

        let got_week_provider = engine.query_trend_by_provider(
            range,
            filter,
            pricing_path,
            Some(TrendGranularity::Week),
        );
        let exp_week_provider = queries::get_trend_by_provider(
            &conn,
            range,
            pricing_path,
            Some(TrendGranularity::Week),
        )
        .unwrap();
        assert_provider_trend_eq(
            &format!("{label}.provider_trend.week"),
            &got_week_provider,
            &exp_week_provider,
        );
    }

    /// 把完整合成 fixture 复制成只含指定 scope 行的 SQLite 副本：
    /// SQL 查询层没有 DataScope 参数，而引擎的 Benchmark/Native 会过滤数据范围，
    /// 用同源数据删掉另一 scope 的行，就能在相同口径下对比两种实现。
    fn make_scope_copy(
        fixture: &SyntheticParityFixture,
        tag: &str,
        scope: DataScope,
    ) -> (TempParityDir, PathBuf, PathBuf) {
        let dir = temp_parity_dir(tag);
        let index_path = dir.0.join("dsh-index.sqlite");
        let zcode_path = dir.0.join("zcode.sqlite");
        std::fs::copy(&fixture.index_path, &index_path).unwrap();
        std::fs::copy(&fixture.zcode_path, &zcode_path).unwrap();

        let conn = Connection::open(&index_path).unwrap();
        match scope {
            DataScope::Benchmark => {
                conn.execute_batch(
                    "DELETE FROM zcode_live_model_usage;
                     DELETE FROM zcode_live_tool_usage;
                     DELETE FROM zcode_live_session;
                     DELETE FROM zcode_history_model_usage;
                     DELETE FROM zcode_history_tool_usage;
                     DELETE FROM dsh_model_usage;
                     DELETE FROM dsh_tool_usage;
                     DELETE FROM dsh_session;
                     DELETE FROM others_model_usage WHERE session_id NOT LIKE 'bench:%';
                     DELETE FROM others_tool_usage WHERE session_id NOT LIKE 'bench:%';
                     DELETE FROM others_session WHERE id NOT LIKE 'bench:%';",
                )
                .unwrap();
                let zc = Connection::open(&zcode_path).unwrap();
                zc.execute_batch(
                    "DELETE FROM model_usage;
                     DELETE FROM session;
                     DELETE FROM tool_usage;",
                )
                .unwrap();
            }
            DataScope::Native => {
                conn.execute_batch(
                    "DELETE FROM bench_model_usage;
                     DELETE FROM bench_tool_usage;
                     DELETE FROM bench_session;
                     DELETE FROM others_model_usage WHERE session_id LIKE 'bench:%';
                     DELETE FROM others_tool_usage WHERE session_id LIKE 'bench:%';
                     DELETE FROM others_session WHERE id LIKE 'bench:%';",
                )
                .unwrap();
            }
            DataScope::All => {}
        }
        drop(conn);
        (dir, index_path, zcode_path)
    }

    #[test]
    fn synthetic_sqlite_analytics_full_field_parity() {
        let fx = build_synthetic_parity_fixture();
        let versions = [1u64; PART_COUNT];
        let mut engine = AnalyticsEngine::new();
        engine
            .sync_partitions(&fx.index_path, versions, DataScope::All)
            .unwrap();

        let range_all = Range {
            from: None,
            to: Some(fx.now),
        };
        let range_48h = Range {
            from: Some(fx.now - 48 * 3_600_000),
            to: Some(fx.now),
        };
        let range_6h = Range {
            from: Some(fx.now - 6 * 3_600_000),
            to: Some(fx.now),
        };
        let range_empty = Range {
            from: Some(fx.now + 1),
            to: Some(fx.now + 2),
        };
        let ranges = [
            ("all", range_all),
            ("48h", range_48h),
            ("6h", range_6h),
            ("empty", range_empty),
        ];
        let filters = [
            ("all", SourceFilter::All),
            ("zcode", SourceFilter::Zcode),
            ("dsh", SourceFilter::Dsh),
            ("others", SourceFilter::Others),
            ("codex-empty", SourceFilter::Codex),
        ];

        for (range_label, range) in ranges {
            for (filter_label, filter) in filters {
                assert_sql_engine_parity(
                    &mut engine,
                    versions,
                    &fx.index_path,
                    &fx.zcode_path,
                    &range,
                    filter,
                    DataScope::All,
                    &fx.pricing_path,
                    &fx.provider_names,
                    fx.now,
                    &format!("all/{range_label}/{filter_label}"),
                );
            }
        }

        let payload = engine.query_dashboard(
            versions,
            &range_all,
            SourceFilter::All,
            DataScope::All,
            &fx.pricing_path,
            &fx.provider_names,
            Some(30),
            fx.now,
            vec![],
            vec![],
        );
        assert!(payload.summary.cost_usd > 0.0, "USD cost should be positive");
        assert!(payload.summary.cost_cny > 0.0, "CNY cost should be positive");
        assert_eq!(
            payload.summary.unpriced_models,
            vec!["unpriced-model".to_string(), "zero-model".to_string()]
        );
        let shared_sources: BTreeSet<&str> = payload
            .models
            .iter()
            .filter(|m| m.model_id == "shared-model")
            .map(|m| m.source.as_str())
            .collect();
        assert!(shared_sources.contains("zcode"));
        assert!(shared_sources.contains("dsh"));
        assert!(shared_sources.contains("others"));
        assert!(payload.errors.error >= 1);
        assert!(payload.errors.cancelled >= 1);
        assert!(payload.errors.total > payload.summary.requests);
        assert!(payload
            .tools
            .iter()
            .any(|t| t.source == "dsh" && t.tool_name == "bash" && t.errors >= 2));
        assert!(payload
            .source_totals
            .iter()
            .any(|s| s.source == "others"));

        // 同模型跨 ZCode 实时/历史/benchmark 三分区：请求应累加，会话按根会话去重。
        let zc_shared = payload
            .models
            .iter()
            .find(|m| m.source == "zcode" && m.model_id == "shared-model")
            .unwrap();
        assert_eq!(zc_shared.requests, 5);
        assert_eq!(zc_shared.sessions, 2);

        // running 行只进入引擎 in_flight，SQL 侧按 status='running' 排除。
        let rate_dsh = engine.compute_token_rate(SourceFilter::Dsh, 30, fx.now);
        assert_eq!(
            rate_dsh.in_flight_requests, 1,
            "running DSH row should be in_flight"
        );
        let rate_all = engine.compute_token_rate(SourceFilter::All, 30, fx.now);
        assert_eq!(rate_all.in_flight_requests, 1);
    }

    #[test]
    fn synthetic_scope_parity_benchmark_and_native() {
        let fx = build_synthetic_parity_fixture();
        let versions = [1u64; PART_COUNT];
        let range = Range {
            from: None,
            to: Some(fx.now),
        };

        let mut engine_all = AnalyticsEngine::new();
        engine_all
            .sync_partitions(&fx.index_path, versions, DataScope::All)
            .unwrap();
        let mut engine_bench = AnalyticsEngine::new();
        engine_bench
            .sync_partitions(&fx.index_path, versions, DataScope::Benchmark)
            .unwrap();
        let mut engine_native = AnalyticsEngine::new();
        engine_native
            .sync_partitions(&fx.index_path, versions, DataScope::Native)
            .unwrap();

        let (_bench_dir, bench_index, bench_zcode) =
            make_scope_copy(&fx, "scope-bench", DataScope::Benchmark);
        let (_native_dir, native_index, native_zcode) =
            make_scope_copy(&fx, "scope-native", DataScope::Native);

        for (label, filter) in [
            ("all", SourceFilter::All),
            ("dsh", SourceFilter::Dsh),
            ("others", SourceFilter::Others),
        ] {
            assert_sql_engine_parity(
                &mut engine_bench,
                versions,
                &bench_index,
                &bench_zcode,
                &range,
                filter,
                DataScope::Benchmark,
                &fx.pricing_path,
                &fx.provider_names,
                fx.now,
                &format!("benchmark/{label}"),
            );
        }
        for (label, filter) in [
            ("all", SourceFilter::All),
            ("others", SourceFilter::Others),
            ("zcode", SourceFilter::Zcode),
        ] {
            assert_sql_engine_parity(
                &mut engine_native,
                versions,
                &native_index,
                &native_zcode,
                &range,
                filter,
                DataScope::Native,
                &fx.pricing_path,
                &fx.provider_names,
                fx.now,
                &format!("native/{label}"),
            );
        }

        let all = engine_all.query_dashboard(
            versions,
            &range,
            SourceFilter::All,
            DataScope::All,
            &fx.pricing_path,
            &fx.provider_names,
            Some(30),
            fx.now,
            vec![],
            vec![],
        );
        let bench = engine_bench.query_dashboard(
            versions,
            &range,
            SourceFilter::All,
            DataScope::Benchmark,
            &fx.pricing_path,
            &fx.provider_names,
            Some(30),
            fx.now,
            vec![],
            vec![],
        );
        let native = engine_native.query_dashboard(
            versions,
            &range,
            SourceFilter::All,
            DataScope::Native,
            &fx.pricing_path,
            &fx.provider_names,
            Some(30),
            fx.now,
            vec![],
            vec![],
        );

        assert!(bench.summary.requests > 0, "benchmark fixture should have rows");
        assert!(native.summary.requests > 0, "native fixture should have rows");
        assert_eq!(
            all.summary.requests,
            bench.summary.requests + native.summary.requests
        );
        assert_eq!(
            all.summary.input_tokens,
            bench.summary.input_tokens + native.summary.input_tokens
        );
        assert_eq!(
            all.summary.output_tokens,
            bench.summary.output_tokens + native.summary.output_tokens
        );
        assert_close(
            "scope cost conservation",
            all.summary.cost,
            bench.summary.cost + native.summary.cost,
        );
        assert!(bench.summary.unpriced_models.is_empty());
        assert_eq!(
            native.summary.unpriced_models,
            vec!["unpriced-model".to_string(), "zero-model".to_string()]
        );
        assert!(bench.models.iter().all(|m| m.model_id == "shared-model"));
        assert!(native.models.iter().any(|m| m.model_id == "shared-model"));
    }

    #[test]
    fn synthetic_empty_index_parity_is_zero_safe() {
        let dir = temp_parity_dir("empty");
        let index_path = dir.0.join("dsh-index.sqlite");
        let zcode_path = dir.0.join("zcode.sqlite");
        let pricing_path = dir.0.join("pricing.json");
        init_parity_index_schema(&index_path);
        init_parity_zcode_db(&zcode_path);
        crate::pricing::save(&pricing_path, &PricingConfig::default()).unwrap();

        let versions = [1u64; PART_COUNT];
        let mut engine = AnalyticsEngine::new();
        engine
            .sync_partitions(&index_path, versions, DataScope::All)
            .unwrap();
        let now = 1_750_000_000_000i64;
        let names = HashMap::new();
        let ranges = [
            (
                "all",
                Range {
                    from: None,
                    to: Some(now),
                },
            ),
            (
                "empty",
                Range {
                    from: Some(now + 1),
                    to: Some(now + 2),
                },
            ),
            (
                "past",
                Range {
                    from: Some(now - 86_400_000),
                    to: Some(now - 86_300_000),
                },
            ),
        ];

        for (label, range) in ranges {
            assert_sql_engine_parity(
                &mut engine,
                versions,
                &index_path,
                &zcode_path,
                &range,
                SourceFilter::All,
                DataScope::All,
                &pricing_path,
                &names,
                now,
                &format!("empty-db/{label}"),
            );
        }

        let got = engine.query_dashboard(
            versions,
            &ranges[0].1,
            SourceFilter::All,
            DataScope::All,
            &pricing_path,
            &names,
            Some(30),
            now,
            vec![],
            vec![],
        );
        assert_eq!(got.summary.requests, 0);
        assert_eq!(got.summary.sessions, 0);
        assert_eq!(got.summary.cost, 0.0);
        assert!(got.summary.unpriced_models.is_empty());
        assert!(got.summary.tokens_per_sec.is_none());
        assert!(got.models.is_empty());
        assert!(got.providers.is_empty());
        assert!(got.projects.is_empty());
        assert!(got.tools.is_empty());
        assert!(got.agents.is_empty());
        assert_eq!(got.errors.total, 0);
        assert!(got.errors.groups.is_empty());
        assert!(got.latency.is_empty());
        assert!(got.activity.is_empty());
        assert!(got.source_totals.is_empty());
        let rate = got.token_rate.as_ref().unwrap();
        assert_eq!(rate.requests, 0);
        assert_eq!(rate.active_tokens_per_sec, 0.0);
        assert!(rate.by_source.is_empty());
    }

    fn make_row(
        started_at: i64,
        duration_ms: i64,
        ttft_ms: Option<i64>,
        output_tokens: i64,
        model_idx: u16,
        raw_session_idx: u32,
    ) -> CompactModelRow {
        let mut flags = FLAG_HAS_SESSION | FLAG_HAS_DURATION | FLAG_HAS_OUTPUT;
        if ttft_ms.is_some() {
            flags |= FLAG_HAS_TTFT;
        }
        CompactModelRow {
            started_at,
            duration_ms,
            ttft_ms: ttft_ms.unwrap_or(0),
            input_tokens: 100,
            output_tokens,
            reasoning_tokens: 0,
            cache_read: 0,
            cache_write: 0,
            call_count: 1,
            raw_session_idx,
            root_session_idx: raw_session_idx,
            project_idx: 0,
            error_idx: NO_ERROR_IDX,
            model_idx,
            provider_idx: 0,
            agent_idx: 0,
            status: STATUS_COMPLETED,
            flags,
        }
    }


    #[test]
    #[ignore = "replays real on-disk DSH worker logs at a past 24-subagent concurrency moment"]
    fn replay_real_dsh_swarm_moment_with_unified_rate() {
        let config_dir = dirs::config_dir().unwrap_or_default();
        // 直接用生产索引库只读路径（tracker 内部以 READ_ONLY 打开，绝不写库）
        let index_path = crate::sources::dsh_index_path(
            &config_dir.join("io.github.laomushan.agents-dashboard"),
        );
        assert!(index_path.exists(), "index path missing: {:?}", index_path);
        let mut tracker = crate::dsh_live_stream::DshLiveStreamTracker::new();
        // 24 子智能体并发高峰采样点：1798312228300 ~ 1798312287078（前序诊断实测时刻）
        for (label, hist_now) in [
            ("peak-A (24 running, top showed 1214.9)", 1_798_312_131_112i64),
            ("peak-B (24 running, top showed 1421.9)", 1_798_312_154_000i64),
        ] {
            let snap = tracker.sync(&index_path, hist_now, true);
            let mut engine = AnalyticsEngine::new();
            // 加载 DSH 真实分区（已落库部分）到内存做去重与对账
            let part = crate::analytics::load_partition(
                &index_path,
                PartId::Dsh,
                1,
                &SessionTable::default(),
                DataScope::Native,
            )
            .expect("load real dsh partition");
            engine.partitions[PartId::Dsh as usize] = part;
            // 注意 load_partition 的 SessionTable 参数是 zcode 会话表引用，检查签名后调整
            engine.set_dsh_stream(Some(std::sync::Arc::clone(&snap)), 30);
            let rate30 = engine.compute_token_rate(SourceFilter::Dsh, 30, hist_now);
            let rate60 = engine.compute_token_rate(SourceFilter::Dsh, 60, hist_now);
            let open_cnt = snap.steps.iter().filter(|s| s.is_open && s.start_ms <= hist_now && hist_now - s.start_ms <= 600_000).count();
            eprintln!(
                "REPLAY {label}: snap_steps={} open_at_hist={} calib_k={:.4} | DSH 30s unified={:.1} (out={} act={}ms) legacyMeasured={:.1} | 60s unified={:.1} (legacyMeasured={:.1})",
                snap.steps.len(), open_cnt, snap.calib_ratio,
                rate30.live_tokens_per_sec, rate30.live_output_tokens, rate30.live_active_ms,
                rate30.active_tokens_per_sec, rate60.live_tokens_per_sec, rate60.active_tokens_per_sec
            );
            assert!(rate30.live_output_tokens > 10_000);
            assert!(rate30.live_active_ms > 0);
            assert!(rate30.live_tokens_per_sec > 500.0 && rate30.live_tokens_per_sec < 2_500.0);
        }
    }

    #[test]
    fn live_rate_unified_dsh_stream_dedup_and_concurrency() {
        let mut engine = AnalyticsEngine::new();
        let now = 50_000_000i64;
        let dsh = &mut engine.partitions[PartId::Dsh as usize];
        dsh.models.push("deepseek-v4.1-flash".into());
        dsh.root_session_ids = vec!["dsh:rootR".into()];
        // raw 0 = 子智能体1(dsh:subA), raw 1 = 子智能体2(dsh:subB)
        dsh.raw_session_ids = vec!["dsh:subA".into(), "dsh:subB".into()];
        dsh.root_session_ids = vec!["dsh:subA".into(), "dsh:subB".into()];
        // 两个根各自独立，先验证单会话；再验证跨子会话叠加
        dsh.root_session_ids = vec!["dsh:rootR".into(), "dsh:rootR".into()];

        // subA：1 条已落库完成行（start=now-20s, dur=5s, ttft=1s, out=300）——同时存在于 tracker（必须去重不能双算！）
        let mut ra = make_row(now - 20_000, 5_000, Some(1_000), 300, 0, 0);
        ra.root_session_idx = 0;
        dsh.rows.push(ra);
        // subB：一条更早的已完成行（用于测试非 tracker 覆盖或窗口外）此处不放入窗口
        dsh.rows.sort_unstable_by_key(|r| r.started_at);

        // subA 当前 open 在途请求 start=now-4s（与 tracker open step 匹配）
        dsh.in_flight.push(InFlightRow {
            started_at: now - 4_000,
            raw_session_idx: 0,
            root_session_idx: 0,
            model_idx: 0,
            provider_idx: 0,
            is_subagent: true,
        });
        // subB 当前 open 在途请求 start=now-6s（tracker 另有该子会话的到达桶）
        dsh.in_flight.push(InFlightRow {
            started_at: now - 6_000,
            raw_session_idx: 1,
            root_session_idx: 0,
            model_idx: 0,
            provider_idx: 0,
            is_subagent: true,
        });
        // subB 已落库一行在窗口外或不在 tracker 中（用于测非 tracker 摊分共存）：
        // 放在 [now-12s, now-8s]，ttft=2s，解码 2s，输出 120 -> 不在 tracker 覆盖列表里，按解码段摊分全部落在窗口内 = 120
        // 注意：该行 started_at(now-12s) 早于 subB in_flight(now-6s)，不会触发 superseded！
        let mut rb = make_row(now - 12_000, 4_000, Some(2_000), 120, 0, 1);
        rb.root_session_idx = 0;
        dsh.rows.push(rb);
        dsh.rows.sort_unstable_by_key(|r| r.started_at);

        use crate::dsh_live_stream::{DshStreamSnapshot, DshStreamStepSnap};
        let snap = std::sync::Arc::new(DshStreamSnapshot {
            sampled_at: now,
            calib_ratio: 0.37,
            steps: vec![
                // subA closed step（与 part.rows 那行 start_ms 一致，应去重）
                DshStreamStepSnap {
                    session_id: "subA".into(),
                    start_ms: now - 20_000,
                    end_ms: Some(now - 15_000),
                    is_open: false,
                    buckets: vec![(now - 19_000, 120.0), (now - 18_500, 180.0)],
                },
                // subA open step（start 与 in_flight 匹配，不重复加区间）
                DshStreamStepSnap {
                    session_id: "subA".into(),
                    start_ms: now - 4_000,
                    end_ms: None,
                    is_open: true,
                    buckets: vec![(now - 3_500, 90.0)],
                },
                // subB open step（start=now-6s，已到达 60 token）
                DshStreamStepSnap {
                    session_id: "subB".into(),
                    start_ms: now - 6_000,
                    end_ms: None,
                    is_open: true,
                    buckets: vec![(now - 5_500, 60.0)],
                },
            ],
        });
        engine.set_dsh_stream(Some(snap), 30);

        // 预期窗口输出：
        // subA closed tracker 桶 300 + subA open 桶 90 + subB open 桶 60 + subB 非 tracker 已完成摊分 120 = 570
        // 若 subA closed 未去重会变成 870，测试直接拦截重复计算。
        let rate = engine.compute_token_rate(SourceFilter::Dsh, 30, now);
        assert_eq!(rate.live_output_tokens, 570);
        // 全局含在途忙碌并集：
        // subA: [now-20s, now-15s] (5s) 与 [now-4s, now] (4s)
        // subB: tracker open [now-6s, now] (6s) 覆盖 in_flight [now-6s, now]；另有已完成 [now-12s, now-8s] (4s)
        // 合并后所有 span: [now-20s, now-15s] ∪ [now-12s, now-8s] ∪ [now-6s, now]
        // = 5s + 4s + 6s = 15s
        assert_eq!(rate.live_active_ms, 15_000);
        assert!((rate.live_tokens_per_sec - 570.0 / 15.0).abs() < 1e-6);
        assert_eq!(rate.by_source.len(), 1);
        assert!((rate.by_source[0].live_tokens_per_sec - rate.live_tokens_per_sec).abs() < 1e-9);
        assert_eq!(rate.by_source[0].live_output_tokens, 570);
        // 纯落库对账字段不受 tracker 影响
        assert_eq!(rate.output_tokens, 420);

        let live = engine.query_live_sessions(SourceFilter::Dsh, now);
        assert_eq!(live.sessions.len(), 1);
        let root = &live.sessions[0];
        assert_eq!(root.active_subagents, 2);
        // subA 线程窗口输出 = 300 + 90 = 390，其活跃区间并集 = [now-20s,now-15s] (5s) ∪ [now-4s,now] (4s) = 9s -> 390/9
        // subB 线程窗口输出 = 120 + 60 = 180，其活跃区间并集 = [now-12s,now-8s] (4s) ∪ [now-6s,now] (6s) = 10s -> 180/10
        // 会话 live_tps = 两者并发叠加（主会话不在 generating，贡献 0）
        let expected_live = 390.0 / 9.0 + 180.0 / 10.0;
        assert!((root.live_tps - expected_live).abs() < 1e-6, "got {} expected {}", root.live_tps, expected_live);
        let sub_a_tps = root.subagent_tps.get("dsh:subA").copied().unwrap_or(0.0);
        assert!((sub_a_tps - 390.0 / 9.0).abs() < 1e-6);
        assert_eq!(root.generating_subagents, 2);
    }

    /// 验证自动窗口按近 15 分钟已完成请求时长 p90 量化到 [30, 60, 120, 180]s，
    /// 短请求源不无谓扩窗，长请求 swarm 场景自动放宽且不依赖当前 30s 窗口内是否可见。
    #[test]
    fn suggest_rate_window_adapts_by_recent_15m_p90() {
        let mut engine = AnalyticsEngine::new();
        let now = 2_000_000i64;

        // DSH: 6 条短请求（5s–12s）-> 自动保持 30s
        let dsh_part = &mut engine.partitions[PartId::Dsh as usize];
        dsh_part.models.push("m-fast".into());
        for i in 0..6 {
            dsh_part
                .rows
                .push(make_row(now - 300_000 + i * 20_000, 5_000 + i * 1_000, Some(1_000), 500, 0, i as u32));
        }
        assert_eq!(engine.suggest_rate_window_sec(SourceFilter::Dsh, 30, 180, now), 30);

        // Antigravity: 10 条含长请求的 swarm 历史（p90 = 110s），且最近 30s 内无已完成请求 -> 仍能自动扩至 120s
        let ag_part = &mut engine.partitions[PartId::Antigravity as usize];
        ag_part.models.push("gemini-4-neon".into());
        let durs = [6_000, 8_000, 10_000, 15_000, 20_000, 35_000, 60_000, 80_000, 95_000, 110_000];
        for (i, &d) in durs.iter().enumerate() {
            ag_part.rows.push(make_row(
                now - 500_000 + (i as i64) * 30_000,
                d,
                Some(4_000),
                10_000,
                0,
                i as u32,
            ));
        }
        ag_part.rows.sort_unstable_by_key(|r| r.started_at);
        assert_eq!(engine.suggest_rate_window_sec(SourceFilter::Antigravity, 30, 180, now), 120);

        // 样本不足 5 条时回退 floor_sec
        assert_eq!(engine.suggest_rate_window_sec(SourceFilter::Claude, 30, 180, now), 30);
    }

    /// 验证 Phase 2A（纯事实在途计数 + 10min 僵死守卫 + 同会话推进覆写守卫）
    /// 与 Phase 2B（因果时长加权解码速率估算，且绝不污染纯实测 active_tokens_per_sec）。
    #[test]
    fn token_rate_in_flight_factual_and_causal_weighted_estimation() {
        let mut engine = AnalyticsEngine::new();
        let now = 5_000_000i64;
        let ag_part = &mut engine.partitions[PartId::Antigravity as usize];
        ag_part.models.push("gemini-4-neon".into());

        // 构造历史已完成行：2 条短请求（解码 1s 输出 400 -> 400 tok/s）+ 2 条长请求（解码 100s 输出 10000 -> 100 tok/s）
        // 若用未加权均值会畸高到 250 tok/s；时长加权应为 (800 + 20000) / (2 + 200) = 102.97 tok/s
        ag_part.rows.push(make_row(now - 400_000, 5_000, Some(4_000), 400, 0, 1));
        ag_part.rows.push(make_row(now - 380_000, 5_000, Some(4_000), 400, 0, 2));
        ag_part.rows.push(make_row(now - 300_000, 105_000, Some(5_000), 10_000, 0, 3));
        ag_part.rows.push(make_row(now - 250_000, 105_000, Some(5_000), 10_000, 0, 4));
        // 会话 99 已有一条更新的已完成请求（用于验证同会话推进守卫）
        ag_part.rows.push(make_row(now - 100_000, 5_000, Some(1_000), 200, 0, 99));
        ag_part.rows.sort_unstable_by_key(|r| r.started_at);

        // 3 条在途候选：
        // 1) 活跃在途（会话 10，已跑 60s）-> 应计入
        ag_part.in_flight.push(InFlightRow {
            started_at: now - 60_000,
            raw_session_idx: 10,
            root_session_idx: 10,
            model_idx: 0,
            provider_idx: 0,
            is_subagent: false,
        });
        // 2) 陈旧僵死（已超 10min）-> 应过滤
        ag_part.in_flight.push(InFlightRow {
            started_at: now - 700_000,
            raw_session_idx: 11,
            root_session_idx: 11,
            model_idx: 0,
            provider_idx: 0,
            is_subagent: false,
        });
        // 3) 已被同会话 99 更新请求推进覆盖 -> 应过滤
        ag_part.in_flight.push(InFlightRow {
            started_at: now - 120_000,
            raw_session_idx: 99,
            root_session_idx: 99,
            model_idx: 0,
            provider_idx: 0,
            is_subagent: false,
        });

        let rate = engine.compute_token_rate(SourceFilter::Antigravity, 30, now);
        // 30s 窗口内没有已完成行 -> 纯实测必须严格为 0
        assert_eq!(rate.active_tokens_per_sec, 0.0);
        assert_eq!(rate.output_tokens, 0);
        assert_eq!(rate.requests, 0);
        // 纯事实在途计数只留 1 条有效在途（60s）
        assert_eq!(rate.in_flight_requests, 1);
        assert_eq!(rate.in_flight_oldest_ms, Some(60_000));
        assert_eq!(rate.in_flight_by_source.len(), 1);
        assert_eq!(rate.in_flight_by_source[0].source, "antigravity");
        assert_eq!(rate.in_flight_by_source[0].requests, 1);
        // 因果时长加权估算：~102.97 tok/s（绝不会被短请求拉偏到 250）
        let est = rate.estimated_active_tokens_per_sec.expect("should estimate");
        assert!(est > 95.0 && est < 115.0, "expected duration-weighted ~103 tok/s, got {est}");
        assert_eq!(rate.estimated_active_ms, 30_000);
        assert!(rate.estimated_in_flight_output > 2800 && rate.estimated_in_flight_output < 3400);
    }

    #[test]
    fn live_sessions_aggregates_parallel_subagents_and_l2_grace() {
        let mut engine = AnalyticsEngine::new();
        let now = 8_000_000i64;
        let ag_part = &mut engine.partitions[PartId::Antigravity as usize];
        ag_part.models.push("gemini-4-neon".into());
        // root 0 = ag:root-a, root 1 = ag:root-grace
        ag_part.root_session_ids = vec!["ag:root-a".into(), "ag:root-grace".into()];
        // raw 0 = ag:root-a, raw 1 = ag:sub-1, raw 2 = ag:sub-2, raw 3 = ag:sub-3, raw 4 = ag:root-grace
        ag_part.raw_session_ids = vec![
            "ag:root-a".into(),
            "ag:sub-1".into(),
            "ag:sub-2".into(),
            "ag:sub-3".into(),
            "ag:root-grace".into(),
        ];

        // 历史速率约 100 tok/s，中位 TTFT 4s
        ag_part.rows.push(make_row(now - 200_000, 14_000, Some(4_000), 1_000, 0, 0));
        // ag:root-grace 8 秒前刚完成一步 -> 应进入 L2 宽限期
        let mut grace_row = make_row(now - 18_000, 10_000, Some(4_000), 600, 0, 4);
        grace_row.root_session_idx = 1;
        ag_part.rows.push(grace_row);
        ag_part.rows.sort_unstable_by_key(|r| r.started_at);

        // 3 个并行子智能体都归属 ag:root-a
        for raw_idx in [1u32, 2, 3] {
            ag_part.in_flight.push(InFlightRow {
                started_at: now - 30_000,
                raw_session_idx: raw_idx,
                root_session_idx: 0,
                model_idx: 0,
                provider_idx: 0,
                is_subagent: true,
            });
        }

        let live = engine.query_live_sessions(SourceFilter::Antigravity, now);
        assert_eq!(live.active_conversations, 2);
        assert_eq!(live.subagent_active_count, 3);
        assert_eq!(live.main_active_count, 1); // root-grace L2
        assert_eq!(live.total_active_threads, 4);
        let root_a = live.sessions.iter().find(|s| s.root_session_id == "ag:root-a").unwrap();
        assert!(!root_a.is_grace);
        assert_eq!(root_a.active_subagents, 3);
        // 新统一口径：3 路在途子智能体在窗口内均无真实产出落盘/到达记录，不再按历史固定速率盲估 ~300 tok/s
        assert_eq!(root_a.live_tps, 0.0);
        assert_eq!(root_a.subagent_tps.len(), 3);

        let root_g = live.sessions.iter().find(|s| s.root_session_id == "ag:root-grace").unwrap();
        assert!(root_g.is_grace);
        assert_eq!(root_g.live_tps, 0.0);
    }

    #[test]
    fn taskbar_concurrency_decoupled_from_window_average_multiplier() {
        let mut engine = AnalyticsEngine::new();
        let now = 50_000_000i64;
        {
            let dsh = &mut engine.partitions[PartId::Dsh as usize];
            dsh.models.push("deepseek-v4".into());
            dsh.root_session_ids = vec!["dsh:s1".into(), "dsh:s2".into()];
            dsh.raw_session_ids = vec!["dsh:s1".into(), "dsh:s2".into()];

            // 窗口内历史负载：s1 在 [now-28s, now-13s] 有一次已完成调用（结束于 13s 前，超出 4s 短宽限）
            dsh.rows.push(make_row(now - 28_000, 15_000, Some(1_000), 600, 0, 0));
            dsh.rows.sort_unstable_by_key(|r| r.started_at);
        }

        let tr = engine.compute_token_rate(SourceFilter::Dsh, 30, now);
        assert!(tr.live_concurrency > 0.0, "窗口内仍有历史负载，平均倍率非零: {}", tr.live_concurrency);
        assert!(tr.live_tokens_per_sec > 0.0);

        let (task_rate, task_conc) = engine.compute_taskbar_metrics(SourceFilter::Dsh, 30, now);
        assert_eq!(task_conc, 0, "当前无活跃线程时并发必须为 0，不受窗口历史倍率惯性影响");
        assert!(task_rate > 0.0, "rate 仍为窗口实时吞吐，不随并发计数归零而强制清零");

        // 同一对话内出现 2 个并行在途模型请求：在途请求数是 2，但当前并发对话线程数应是 1
        {
            let dsh = &mut engine.partitions[PartId::Dsh as usize];
            dsh.in_flight.push(InFlightRow {
                started_at: now - 5_000,
                raw_session_idx: 0,
                root_session_idx: 0,
                model_idx: 0,
                provider_idx: 0,
                is_subagent: false,
            });
            dsh.in_flight.push(InFlightRow {
                started_at: now - 2_000,
                raw_session_idx: 0,
                root_session_idx: 0,
                model_idx: 0,
                provider_idx: 0,
                is_subagent: false,
            });
        }
        let tr_same = engine.compute_token_rate(SourceFilter::Dsh, 30, now);
        assert_eq!(tr_same.in_flight_requests, 2);
        let (_, conc_one_conv) = engine.compute_taskbar_metrics(SourceFilter::Dsh, 30, now);
        assert_eq!(conc_one_conv, 1, "同一对话的多个在途请求应归并为 1 个并发对话线程");

        // 第二个对话加入在途 → 并发立即变为 2（与平均并行倍率的小数值不同）
        {
            let dsh = &mut engine.partitions[PartId::Dsh as usize];
            dsh.in_flight.push(InFlightRow {
                started_at: now - 1_000,
                raw_session_idx: 1,
                root_session_idx: 1,
                model_idx: 0,
                provider_idx: 0,
                is_subagent: false,
            });
        }
        let tr_two = engine.compute_token_rate(SourceFilter::Dsh, 30, now);
        assert_ne!(tr_two.live_concurrency, 2.0, "测试夹具应使窗口平均倍率不是整数 2");
        let (_, conc_two_conv) = engine.compute_taskbar_metrics(SourceFilter::Dsh, 30, now);
        assert_eq!(conc_two_conv, 2, "2 个对话同时忙时并发计数精确为 2，不受窗口均值倍率影响");
    }

    #[test]
    fn taskbar_concurrency_uses_short_grace_while_ui_keeps_25s() {
        let mut engine = AnalyticsEngine::new();
        let now = 20_000_000i64;
        {
            let cc = &mut engine.partitions[PartId::Claude as usize];
            cc.models.push("claude-x".into());
            cc.root_session_ids = vec!["cc:r-fast".into(), "cc:r-ended".into(), "cc:r-tool".into()];
            cc.raw_session_ids = cc.root_session_ids.clone();

            // r-fast：1.5s 前结束一步（处于 4s 短桥接内，模拟刚进入本地短工具执行）
            cc.rows.push(make_row(now - 5_500, 4_000, Some(1_000), 200, 0, 0));
            // r-ended：8s 前结束最后一步（超出 4s 短桥接，但在界面 25s 宽限内）
            cc.rows.push(make_row(now - 12_000, 4_000, Some(1_000), 200, 0, 1));
            cc.rows.sort_unstable_by_key(|r| r.started_at);

            // r-tool：已跑 30s 的工具（严格 active_tools 信号，不受 4s 宽限限制）
            cc.active_tools.push(ActiveToolRow {
                started_at: now - 30_000,
                raw_session_idx: 2,
                root_session_idx: 2,
                tool_name_idx: 0,
                is_subagent: false,
            });
        }

        let ui = engine.query_live_sessions(SourceFilter::Claude, now);
        assert_eq!(ui.total_active_threads, 3, "界面 25s 宽限下 r-fast/r-ended/r-tool 都在运行中");

        // 同算法传 25s 宽限时与界面 totalActiveThreads 完全一致（交叉验证计数结构无偏差）
        assert_eq!(
            engine.count_taskbar_active_threads(SourceFilter::Claude, now, 25_000),
            ui.total_active_threads
        );
        // 快照 4s 短桥接：r-fast（间隙内）与 r-tool（运行工具中）保留，r-ended（已结束 8s）剔除
        assert_eq!(engine.compute_taskbar_metrics(SourceFilter::Claude, 30, now).1, 2);
        assert_eq!(
            engine.count_taskbar_active_threads(SourceFilter::Claude, now + 3_000, TASKBAR_CONCURRENCY_GRACE_MS),
            1,
            "再过 3s 后 r-fast 间隙也超过 4s，只剩仍在运行工具的 r-tool"
        );
    }

    #[test]
    fn taskbar_authoritative_idle_drops_immediately_without_grace() {
        let mut engine = AnalyticsEngine::new();
        let now = 30_000_000i64;
        {
            let ag = &mut engine.partitions[PartId::Antigravity as usize];
            ag.models.push("gemini".into());
            ag.root_session_ids = vec!["ag:root-1".into()];
            ag.raw_session_ids = vec!["ag:root-1".into()];
            // 5s 前结束一行；AG 权威状态可用时，L2 宽限对 AG 本就不生效
            ag.rows.push(make_row(now - 8_000, 3_000, Some(1_000), 100, 0, 0));
        }
        assert_eq!(engine.compute_taskbar_metrics(SourceFilter::Antigravity, 30, now).1, 0);

        // 权威快照显示该会话正在活跃 → 立即计入（即便没有 in_flight / active_tools）
        engine.ag_live.available = true;
        engine.ag_live.active.push(crate::antigravity::AgLiveSession {
            session_id: "root-1".into(),
            root_session_id: "root-1".into(),
            is_subagent: false,
            agent: None,
            last_activity_ms: now - 1_000,
            background_task_count: 0,
            root_idx: 0,
        });
        assert_eq!(engine.compute_taskbar_metrics(SourceFilter::Antigravity, 30, now).1, 1);

        // 权威快照收口为 IDLE → 立即归零，无任何宽限拖尾
        engine.ag_live.active.clear();
        assert_eq!(engine.compute_taskbar_metrics(SourceFilter::Antigravity, 30, now).1, 0);
    }

    #[test]
    fn taskbar_metrics_exclude_bench_rows_and_others_partition() {
        let mut engine = AnalyticsEngine::new();
        let now = 60_000_000i64;
        {
            let dsh = &mut engine.partitions[PartId::Dsh as usize];
            dsh.models.push("m".into());
            dsh.root_session_ids = vec!["dsh:native".into(), "dsh:bench:run:1".into()];
            dsh.raw_session_ids = vec!["dsh:native".into(), "dsh:bench:run:1".into()];
            dsh.rows.push(make_row(now - 20_000, 10_000, Some(2_000), 500, 0, 0));
            dsh.rows.sort_unstable_by_key(|r| r.started_at);
            dsh.in_flight.push(InFlightRow {
                started_at: now - 3_000,
                raw_session_idx: 0,
                root_session_idx: 0,
                model_idx: 0,
                provider_idx: 0,
                is_subagent: false,
            });
        }
        let baseline = engine.compute_taskbar_metrics(SourceFilter::All, 30, now);

        // 混入 Bench 会话行/在途/工具，以及外部调用 Others 分区的行/在途
        {
            let dsh = &mut engine.partitions[PartId::Dsh as usize];
            dsh.rows.push(make_row(now - 18_000, 9_000, Some(2_000), 99_000, 0, 1));
            dsh.rows.sort_unstable_by_key(|r| r.started_at);
            dsh.in_flight.push(InFlightRow {
                started_at: now - 2_000,
                raw_session_idx: 1,
                root_session_idx: 1,
                model_idx: 0,
                provider_idx: 0,
                is_subagent: false,
            });
            dsh.active_tools.push(ActiveToolRow {
                started_at: now - 2_000,
                raw_session_idx: 1,
                root_session_idx: 1,
                tool_name_idx: 0,
                is_subagent: false,
            });

            let ot = &mut engine.partitions[PartId::Others as usize];
            ot.models.push("ext".into());
            ot.root_session_ids = vec!["ot:workbuddy-1".into()];
            ot.raw_session_ids = vec!["ot:workbuddy-1".into()];
            ot.rows.push(make_row(now - 10_000, 5_000, Some(1_000), 50_000, 0, 0));
            ot.rows.sort_unstable_by_key(|r| r.started_at);
            ot.in_flight.push(InFlightRow {
                started_at: now - 2_000,
                raw_session_idx: 0,
                root_session_idx: 0,
                model_idx: 0,
                provider_idx: 0,
                is_subagent: false,
            });
        }

        let after = engine.compute_taskbar_metrics(SourceFilter::All, 30, now);
        assert_eq!(after, baseline, "Bench 与 Others 的行/在途/工具均不得影响任务栏 rate 与并发计数");
        assert_eq!(after.1, 1);
        assert!(!taskbar_metric_part_ids(SourceFilter::All)
            .iter()
            .any(|id| matches!(id, PartId::Others | PartId::ZcodeHistory)));
    }

    #[test]
    fn sync_taskbar_partitions_only_loads_listed_live_parts_and_keeps_scope() {
        let dir = temp_parity_dir("taskbar-subset");
        let index_path = dir.0.join("dsh-index.sqlite");
        init_parity_index_schema(&index_path);

        let mut engine = AnalyticsEngine::new();
        engine.loaded_scope = DataScope::Native;
        // 即便调用方误传 Others / ZcodeHistory，定向同步也拒绝加载它们
        engine
            .sync_taskbar_partitions(
                &index_path,
                &[(PartId::Dsh, 7), (PartId::Others, 3), (PartId::ZcodeHistory, 5)],
            )
            .unwrap();

        assert_eq!(engine.loaded_scope, DataScope::Native, "不得改变引擎 loaded_scope");
        assert_eq!(engine.partitions[PartId::Dsh as usize].loaded_version, 7);
        assert_eq!(engine.partitions[PartId::Others as usize].loaded_version, 0);
        assert_eq!(engine.partitions[PartId::ZcodeHistory as usize].loaded_version, 0);
        assert_eq!(engine.partitions[PartId::Claude as usize].loaded_version, 0);

        // 再次传入相同版本号：零重载（loaded_version 与内存分区地址保持不变）
        let ptr_before = engine.partitions[PartId::Dsh as usize].rows.as_ptr();
        engine
            .sync_taskbar_partitions(&index_path, &[(PartId::Dsh, 7)])
            .unwrap();
        assert_eq!(engine.partitions[PartId::Dsh as usize].rows.as_ptr(), ptr_before);
    }

    #[test]
    fn request_log_page_ids_filters_exact_models_and_providers_in_hour_window() {
        let mut engine = AnalyticsEngine::new();
        let now = 20_000_000i64;
        let part = &mut engine.partitions[PartId::ZcodeLive as usize];
        part.models = vec![
            "glm-5.3-flash".into(),
            "ox-alpha".into(),
            "glm-5.3-flash-thinking".into(),
        ];
        part.providers = vec!["zc:prov-a".into(), "zc:prov-b".into()];
        part.projects = vec![String::new()];
        part.root_session_ids = vec![
            "zc:root-1".into(),
            "zc:root-2".into(),
            "zc:root-3".into(),
        ];
        part.raw_session_ids = part.root_session_ids.clone();

        // 同一小时窗口 [10_000_000, 13_599_999] 内：
        // root-1: ox-alpha @ prov-a (10_500_000)
        // root-2: glm-5.3-flash-thinking @ prov-a (10_600_000) -> 精确模型不应被 glm-5.3-flash 串型匹配
        // root-3: glm-5.3-flash @ prov-b (10_700_000)
        // root-1 在下一小时也有一条 (14_000_000)
        let mut r1 = make_row(10_500_000, 1000, Some(200), 100, 1, 0);
        r1.root_session_idx = 0;
        r1.provider_idx = 0;
        let mut r2 = make_row(10_600_000, 1000, Some(200), 100, 2, 1);
        r2.root_session_idx = 1;
        r2.provider_idx = 0;
        let mut r3 = make_row(10_700_000, 1000, Some(200), 100, 0, 2);
        r3.root_session_idx = 2;
        r3.provider_idx = 1;
        let mut r4 = make_row(14_000_000, 1000, Some(200), 100, 0, 0);
        r4.root_session_idx = 0;
        r4.provider_idx = 0;
        part.rows = vec![r1, r2, r3, r4];

        let hour_range = Range {
            from: Some(10_000_000),
            to: Some(13_599_999),
        };
        let live = LiveSessionsSummary {
            sampled_at: now,
            total_active_threads: 0,
            active_conversations: 0,
            main_active_count: 0,
            subagent_active_count: 0,
            sessions: vec![],
        };

        // 1) 聚合别名精确集合 ["glm-5.3-flash", "ox-alpha"]：应命中 root-3 与 root-1，排除 root-2 (thinking)
        let f_models = RequestLogFilters {
            models: Some(vec!["GLM-5.3-FLASH".into(), "ox-alpha".into()]),
            ..Default::default()
        };
        let (tot, ids, tot_agg) = engine
            .query_request_log_page_ids(&hour_range, SourceFilter::All, &f_models, &live, 1, 15, now, None)
            .unwrap();
        assert_eq!(tot, 2);
        assert_eq!(ids, vec!["zc:root-3", "zc:root-1"]);
        assert_eq!(tot_agg.sessions, 2);
        assert_eq!(tot_agg.requests, 2);

        // 2) 精确供应商 ["zc:prov-a"] + 精确模型 ["glm-5.3-flash", "ox-alpha"]：只命中 root-1
        let f_both = RequestLogFilters {
            models: Some(vec!["glm-5.3-flash".into(), "ox-alpha".into()]),
            providers: Some(vec!["zc:prov-a".into()]),
            ..Default::default()
        };
        let (tot2, ids2, tot_agg2) = engine
            .query_request_log_page_ids(&hour_range, SourceFilter::All, &f_both, &live, 1, 15, now, None)
            .unwrap();
        assert_eq!(tot2, 1);
        assert_eq!(ids2, vec!["zc:root-1"]);
        assert_eq!(tot_agg2.sessions, 1);
        assert_eq!(tot_agg2.requests, 1);

        // 3) 下一小时窗口 [13_600_000, 17_199_999] 只命中 root-1
        let next_hour = Range {
            from: Some(13_600_000),
            to: Some(17_199_999),
        };
        let (tot3, ids3, tot_agg3) = engine
            .query_request_log_page_ids(
                &next_hour,
                SourceFilter::All,
                &RequestLogFilters::default(),
                &live,
                1,
                15,
                now,
                None,
            )
            .unwrap();
        assert_eq!(tot3, 1);
        assert_eq!(ids3, vec!["zc:root-1"]);
        assert_eq!(tot_agg3.sessions, 1);
        assert_eq!(tot_agg3.requests, 1);
    }

    #[test]
    #[ignore = "benchmarks live Request Log fast path on real dsh-index.sqlite"]
    fn benchmark_live_request_log_fast_path() {
        let appdata = std::env::var("APPDATA").unwrap();
        let dir = std::path::PathBuf::from(appdata).join("io.github.laomushan.agents-dashboard");
        let index_path = dir.join("dsh-index.sqlite");
        let pricing_path = dir.join("pricing.json");
        let mut engine = AnalyticsEngine::new();
        let versions = [2u64; PART_COUNT];
        engine.sync_partitions(&index_path, versions, DataScope::All).unwrap();

        let now = crate::queries::now_ms();
        let range = Range::default(); // ALL TIME (441k rows!)
        let filters = RequestLogFilters::default();

        // 实测 Antigravity 权威运行态首次读取 & 缓存命中耗时（纯只读、零写盘、零分区重载）
        let mut ag_indexer =
            crate::antigravity::AntigravityIndexer::new(crate::antigravity::default_roots(), index_path.clone());
        let ta0 = std::time::Instant::now();
        let ag_live = ag_indexer.poll_live_states();
        let ta1 = std::time::Instant::now();
        let _ag_live_cached = ag_indexer.poll_live_states();
        let ta2 = std::time::Instant::now();
        engine.set_ag_live(ag_live.clone());

        let t0 = std::time::Instant::now();
        let live = engine.query_live_sessions(SourceFilter::All, now);
        let t1 = std::time::Instant::now();
        let rate = engine.compute_token_rate(SourceFilter::All, 30, now);
        let pre = engine.query_request_log_page_ids(
            &range,
            SourceFilter::All,
            &filters,
            &live,
            1,
            15,
            now,
            None,
        );
        let t2 = std::time::Instant::now();
        let conn = crate::unified::open_index_query(&index_path, SourceFilter::All).unwrap();
        let t3 = std::time::Instant::now();
        let resp = crate::queries::get_request_log_filtered(
            &conn,
            &range,
            1,
            15,
            &pricing_path,
            DataScope::All,
            &filters,
            Some(live.clone()),
            pre,
        )
        .unwrap();
        let t4 = std::time::Instant::now();

        let tools_attached: usize = resp
            .groups
            .iter()
            .flat_map(|g| g.requests.iter())
            .filter(|r| !r.tools.is_empty())
            .count();
        eprintln!(
            "AG live poll: cold={:?} cached={:?} available={} raw_active={}",
            ta1 - ta0,
            ta2 - ta1,
            ag_live.available,
            ag_live.active.len(),
        );
        eprintln!(
            "ALL-TIME fast path: live={:?} page_ids={:?} open_idx={:?} fetch_15={:?} TOTAL={:?} | total_roots={} groups={} tools_steps={} active_threads={} (main={}, sub={}) | rate={:.1} tok/s (in_flight={})",
            t1 - t0,
            t2 - t1,
            t3 - t2,
            t4 - t3,
            t4 - t0,
            resp.total,
            resp.groups.len(),
            tools_attached,
            live.total_active_threads,
            live.main_active_count,
            live.subagent_active_count,
            rate.active_tokens_per_sec,
            rate.in_flight_requests,
        );
        for s in &live.sessions {
            eprintln!(
                "  LIVE root={} src={} main_run={} phase={} tool={:?} subs={} (gen={}) tps={:.1} grace={}",
                s.root_session_id,
                s.source,
                s.main_running,
                s.main_phase,
                s.main_tool_name,
                s.active_subagents,
                s.generating_subagents,
                s.live_tps,
                s.is_grace,
            );
        }
        assert!(resp.total > 0);
        assert_eq!(resp.groups.len(), 15);
    }

    #[test]
    fn live_sessions_decouples_runtime_state_from_token_rate() {
        let mut engine = AnalyticsEngine::new();
        let now = 10_000_000i64;
        let ag_part = &mut engine.partitions[PartId::Antigravity as usize];
        ag_part.models.push("gemini-4-neon".into());
        ag_part.tool_names.push("run_command".into());
        // root 0 = swarm 父会话（自身 IDLE，旗下 10 个子智能体）
        // root 1 = 正在跑 90s 长工具的主对话
        // root 2 = 3 秒前刚结束的对话（权威库已标 IDLE，应立即收口不拖尾）
        ag_part.root_session_ids = vec![
            "ag:swarm-root".into(),
            "ag:long-tool-main".into(),
            "ag:just-finished".into(),
        ];
        ag_part.raw_session_ids = vec![
            "ag:swarm-root".into(),      // 0
            "ag:long-tool-main".into(),  // 1
            "ag:just-finished".into(),   // 2
            "ag:sub-1".into(),           // 3 (generating)
            "ag:sub-2".into(),           // 4 (generating)
            "ag:sub-3".into(),           // 5 (generating)
            "ag:sub-4".into(),           // 6 (generating)
            "ag:sub-5".into(),           // 7 (tool)
            "ag:sub-6".into(),           // 8 (tool)
            "ag:sub-7".into(),           // 9 (tool)
            // sub-8, sub-9, sub-10 尚未入索引库，只存在于权威摘要中（thinking / 刚启动）
        ];
        ag_part.raw_session_agents = vec![
            None,
            None,
            None,
            Some("analyst-1".into()),
            Some("analyst-2".into()),
            Some("analyst-3".into()),
            Some("analyst-4".into()),
            Some("analyst-5".into()),
            Some("analyst-6".into()),
            Some("analyst-7".into()),
        ];

        // 历史已完成样本：100 tok/s，TTFT 4s
        ag_part.rows.push(make_row(now - 300_000, 14_000, Some(4_000), 1_000, 0, 0));
        // just-finished 3 秒前刚完成（权威库已标 IDLE，不应进 L2）
        let mut fin_row = make_row(now - 13_000, 10_000, Some(4_000), 500, 0, 2);
        fin_row.root_session_idx = 2;
        ag_part.rows.push(fin_row);
        ag_part.rows.sort_unstable_by_key(|r| r.started_at);

        // 仅 4 个子智能体正在吐字（in_flight）
        for raw_idx in [3u32, 4, 5, 6] {
            ag_part.in_flight.push(InFlightRow {
                started_at: now - 30_000,
                raw_session_idx: raw_idx,
                root_session_idx: 0,
                model_idx: 0,
                provider_idx: 0,
                is_subagent: true,
            });
        }
        // 3 个子智能体 + 1 个主对话正在执行长工具（90s > 15s）
        for raw_idx in [7u32, 8, 9] {
            ag_part.active_tools.push(ActiveToolRow {
                started_at: now - 45_000,
                raw_session_idx: raw_idx,
                root_session_idx: 0,
                tool_name_idx: 0,
                is_subagent: true,
            });
        }
        ag_part.active_tools.push(ActiveToolRow {
            started_at: now - 90_000,
            raw_session_idx: 1,
            root_session_idx: 1,
            tool_name_idx: 0,
            is_subagent: false,
        });

        // 注入 Antigravity 权威快照：10 个子智能体 + 1 个主对话全 RUNNING + 2 个后台命令等待主对话，just-finished 已 IDLE
        let mut ag_active = Vec::new();
        for i in 1..=10 {
            ag_active.push(crate::antigravity::AgLiveSession {
                session_id: format!("sub-{i}"),
                root_session_id: "swarm-root".into(),
                is_subagent: true,
                agent: Some(format!("analyst-{i}")),
                last_activity_ms: now - 2_000,
                background_task_count: 0,
                root_idx: 0,
            });
        }
        ag_active.push(crate::antigravity::AgLiveSession {
            session_id: "long-tool-main".into(),
            root_session_id: "long-tool-main".into(),
            is_subagent: false,
            agent: None,
            last_activity_ms: now - 5_000,
            // 即使同时存在后台任务，也不应覆盖 active_tools 给出的具体工具名 `run_command`
            background_task_count: 1,
            root_idx: 0,
        });
        ag_active.push(crate::antigravity::AgLiveSession {
            session_id: "bg-cmd-single".into(),
            root_session_id: "bg-cmd-single".into(),
            is_subagent: false,
            agent: None,
            last_activity_ms: now - 12_000,
            background_task_count: 1,
            root_idx: 0,
        });
        ag_active.push(crate::antigravity::AgLiveSession {
            session_id: "bg-cmd-multi".into(),
            root_session_id: "bg-cmd-multi".into(),
            is_subagent: false,
            agent: None,
            last_activity_ms: now - 20_000,
            background_task_count: 2,
            root_idx: 0,
        });
        engine.set_ag_live(crate::antigravity::AgLiveSnapshot {
            available: true,
            active: ag_active,
            summaries_mtime_ms: now - 1_000,
        });

        // 1) 请求日志运行态：全部 10 子 + 3 主（含 2 个后台命令等待），just-finished 立刻收口
        let live = engine.query_live_sessions(SourceFilter::Antigravity, now);
        assert_eq!(live.active_conversations, 4);
        assert_eq!(live.main_active_count, 3);
        assert_eq!(live.subagent_active_count, 10);
        assert_eq!(live.total_active_threads, 13);
        assert!(live.sessions.iter().all(|s| s.root_session_id != "ag:just-finished"));

        let swarm = live
            .sessions
            .iter()
            .find(|s| s.root_session_id == "ag:swarm-root")
            .unwrap();
        assert!(!swarm.main_running);
        assert_eq!(swarm.main_phase, "waiting_subagents");
        assert_eq!(swarm.active_subagents, 10);
        assert_eq!(swarm.generating_subagents, 4);
        assert_eq!(swarm.subagents.len(), 10);
        assert_eq!(swarm.subagents.iter().filter(|s| s.phase == "tool").count(), 3);
        assert_eq!(swarm.subagents.iter().filter(|s| s.phase == "thinking").count(), 3);
        // 新统一口径：非 DSH 在途未落库前不盲猜 token 产出；运行态计数保持 4 路 generating，
        // 实时吞吐速度只反映真实窗口产出（此处 4 路窗口内均无落库输出，故为 0），不被 6 路非吐字虚拉
        assert_eq!(swarm.live_tps, 0.0);

        let tool_main = live
            .sessions
            .iter()
            .find(|s| s.root_session_id == "ag:long-tool-main")
            .unwrap();
        assert!(tool_main.main_running);
        assert_eq!(tool_main.main_phase, "tool");
        assert_eq!(tool_main.main_tool_name.as_deref(), Some("run_command"));
        assert!(!tool_main.is_grace);

        let bg_single = live
            .sessions
            .iter()
            .find(|s| s.root_session_id == "ag:bg-cmd-single")
            .unwrap();
        assert!(bg_single.main_running);
        assert_eq!(bg_single.main_phase, "tool");
        assert_eq!(bg_single.main_tool_name.as_deref(), Some("后台命令"));
        assert_eq!(bg_single.live_tps, 0.0);
        assert!(!bg_single.is_grace);

        let bg_multi = live
            .sessions
            .iter()
            .find(|s| s.root_session_id == "ag:bg-cmd-multi")
            .unwrap();
        assert!(bg_multi.main_running);
        assert_eq!(bg_multi.main_phase, "tool");
        assert_eq!(bg_multi.main_tool_name.as_deref(), Some("2 个后台命令"));
        assert_eq!(bg_multi.live_tps, 0.0);
        assert!(!bg_multi.is_grace);

        // 2) 顶栏 Token 流速完全不受 active_tools / ag_live 后台命令污染：in_flight 严格只有 4 条
        let rate = engine.compute_token_rate(SourceFilter::Antigravity, 30, now);
        assert_eq!(rate.in_flight_requests, 4);
    }

    #[test]
    fn live_sessions_l2_grace_tracks_subagents_independently() {
        let mut engine = AnalyticsEngine::new();
        let now = 9_000_000i64;
        let dsh_part = &mut engine.partitions[PartId::Dsh as usize];
        dsh_part.models.push("deepseek-v4".into());
        dsh_part.root_session_ids = vec!["dsh:root-1".into()];
        dsh_part.raw_session_ids = vec![
            "dsh:root-1".into(),
            "dsh:sub-gen".into(),
            "dsh:sub-gap-1".into(),
            "dsh:sub-gap-2".into(),
        ];

        // sub-gen 正在吐字；sub-gap-1 / sub-gap-2 分别在 10s、20s 前完成一步（都在 25s L2 宽限内）
        let mut g1 = make_row(now - 20_000, 10_000, Some(2_000), 800, 0, 2);
        g1.root_session_idx = 0;
        let mut g2 = make_row(now - 30_000, 10_000, Some(2_000), 800, 0, 3);
        g2.root_session_idx = 0;
        dsh_part.rows = vec![g2, g1];
        dsh_part.in_flight.push(InFlightRow {
            started_at: now - 15_000,
            raw_session_idx: 1,
            root_session_idx: 0,
            model_idx: 0,
            provider_idx: 0,
            is_subagent: true,
        });

        let live = engine.query_live_sessions(SourceFilter::Dsh, now);
        assert_eq!(live.active_conversations, 1);
        let root = &live.sessions[0];
        assert!(!root.is_grace);
        assert_eq!(root.active_subagents, 3);
        assert_eq!(root.generating_subagents, 1);
        assert_eq!(root.subagents.iter().filter(|s| s.phase == "grace").count(), 2);
    }

    #[test]
    fn hermes_live_snapshot_drives_running_and_skips_l2_grace() {
        let mut engine = AnalyticsEngine::new();
        let now = 9_000_000i64;
        {
            let part = &mut engine.partitions[PartId::Hermes as usize];
            part.root_session_ids = vec!["hm:root-1".into()];
            part.raw_session_ids = vec!["hm:root-1".into()];
            part.rows.push(make_row(now - 10_000, 5_000, None, 500, 0, 0));
        }
        // 没有租约快照时，已完成的 Hermes 单次调用行绝不能落入 L2 宽限期
        let live = engine.query_live_sessions(SourceFilter::Hermes, now);
        assert!(live.sessions.is_empty(), "{:?}", live.sessions);

        engine.set_hm_live(crate::hermes::HermesLiveSnapshot {
            available: true,
            active: vec![
                crate::hermes::HermesLiveSession {
                    session_id: "root-1".into(),
                    root_session_id: "root-1".into(),
                    is_subagent: false,
                    agent: None,
                    phase: "thinking".into(),
                    tool_name: None,
                    phase_started_at_ms: now - 8_000,
                    lease_expires_at_ms: now + 60_000,
                },
                crate::hermes::HermesLiveSession {
                    session_id: "sub-1".into(),
                    root_session_id: "root-1".into(),
                    is_subagent: true,
                    agent: Some("researcher".into()),
                    phase: "tool".into(),
                    tool_name: Some("web_search".into()),
                    phase_started_at_ms: now - 3_000,
                    lease_expires_at_ms: now + 60_000,
                },
            ],
        });
        let live = engine.query_live_sessions(SourceFilter::Hermes, now);
        assert_eq!(live.active_conversations, 1);
        assert_eq!(live.main_active_count, 1);
        assert_eq!(live.subagent_active_count, 1);
        let s = &live.sessions[0];
        assert_eq!(s.root_session_id, "hm:root-1");
        assert!(s.main_running);
        assert_eq!(s.main_phase, "thinking");
        assert_eq!(s.active_subagents, 1);
        assert_eq!(s.subagents[0].phase, "tool");
        assert_eq!(s.subagents[0].tool_name.as_deref(), Some("web_search"));
        assert!(!s.is_grace);

        // 租约过期后立即收口
        engine.set_hm_live(crate::hermes::HermesLiveSnapshot {
            available: true,
            active: vec![crate::hermes::HermesLiveSession {
                session_id: "root-1".into(),
                root_session_id: "root-1".into(),
                is_subagent: false,
                agent: None,
                phase: "thinking".into(),
                tool_name: None,
                phase_started_at_ms: now - 8_000,
                lease_expires_at_ms: now - 1,
            }],
        });
        let live = engine.query_live_sessions(SourceFilter::Hermes, now);
        assert!(live.sessions.is_empty());
    }

    #[test]
    fn zcode_live_snapshot_counts_workflow_and_inflight_and_suppresses_grace() {
        let mut engine = AnalyticsEngine::new();
        let now = 9_000_000i64;
        {
            let part = &mut engine.partitions[PartId::ZcodeLive as usize];
            part.models.push("deepseek-v4.1-flash".into());
            part.tool_names.push("Bash".into());
            part.root_session_ids = vec!["zc:root-1".into()];
            part.raw_session_ids = vec![
                "zc:root-1".into(),     // 0
                "zc:sub-done".into(),   // 1
                "zc:wf-tool".into(),    // 2
                "zc:wf-think".into(),   // 3
                "zc:sub-inflight".into(), // 4
            ];
            // 刚完成的子智能体：无快照时靠 25s L2 宽限显示
            let mut done = make_row(now - 10_000, 5_000, None, 500, 0, 1);
            done.root_session_idx = 0;
            part.rows.push(done);
        }

        let live = engine.query_live_sessions(SourceFilter::Zcode, now);
        assert_eq!(live.subagent_active_count, 1);
        assert_eq!(live.sessions[0].subagents[0].phase, "grace");

        engine
            .partitions[PartId::ZcodeLive as usize]
            .active_tools
            .push(ActiveToolRow {
                started_at: now - 2_000,
                raw_session_idx: 2,
                root_session_idx: 0,
                tool_name_idx: 0,
                is_subagent: true,
            });
        engine.set_zc_live(crate::zcode_live::ZcodeLiveSnapshot {
            available: true,
            workflow_active: vec![
                crate::zcode_live::ZcodeLiveThread {
                    session_id: "wf-think".into(),
                    root_session_id: "root-1".into(),
                    agent: Some("拆解员·EP01".into()),
                    is_subagent: true,
                },
                crate::zcode_live::ZcodeLiveThread {
                    session_id: "wf-tool".into(),
                    root_session_id: "root-1".into(),
                    agent: Some("拆解员·EP02".into()),
                    is_subagent: true,
                },
            ],
            inflight_threads: vec![crate::zcode_live::ZcodeLiveThread {
                session_id: "sub-inflight".into(),
                root_session_id: "root-1".into(),
                agent: None,
                is_subagent: true,
            }],
        });

        let live = engine.query_live_sessions(SourceFilter::Zcode, now);
        assert_eq!(live.active_conversations, 1);
        assert_eq!(live.main_active_count, 0);
        assert_eq!(live.subagent_active_count, 3);
        let root = &live.sessions[0];
        assert_eq!(root.root_session_id, "zc:root-1");
        assert!(!root.main_running);
        assert_eq!(root.main_phase, "waiting_subagents");
        assert_eq!(root.active_subagents, 3);
        assert!(!root.is_grace);
        assert!(root.subagents.iter().all(|s| s.session_id != "zc:sub-done"));
        assert_eq!(root.subagents.iter().filter(|s| s.phase == "tool").count(), 1);
        assert_eq!(
            root.subagents.iter().filter(|s| s.phase == "thinking").count(),
            2
        );
        assert!(root
            .subagents
            .iter()
            .any(|s| s.session_id == "zc:wf-think" && s.agent.as_deref() == Some("拆解员·EP01")));

        // 节点完成/消息完成后快照清空：已完成的子智能体立即收口，不再挂 25s 宽限
        engine.partitions[PartId::ZcodeLive as usize]
            .active_tools
            .clear();
        engine.set_zc_live(crate::zcode_live::ZcodeLiveSnapshot {
            available: true,
            workflow_active: vec![],
            inflight_threads: vec![],
        });
        let live = engine.query_live_sessions(SourceFilter::Zcode, now);
        assert!(live.sessions.is_empty(), "{:?}", live.sessions);

        // 主会话模型生成期（未完成 assistant 消息）：超过 25s 宽限仍由权威快照判运行中
        engine.set_zc_live(crate::zcode_live::ZcodeLiveSnapshot {
            available: true,
            workflow_active: vec![],
            inflight_threads: vec![crate::zcode_live::ZcodeLiveThread {
                session_id: "root-1".into(),
                root_session_id: "root-1".into(),
                agent: None,
                is_subagent: false,
            }],
        });
        let live = engine.query_live_sessions(SourceFilter::Zcode, now + 60_000);
        assert_eq!(live.active_conversations, 1);
        assert_eq!(live.main_active_count, 1);
        assert_eq!(live.subagent_active_count, 0);
        let root = &live.sessions[0];
        assert!(root.main_running);
        assert_eq!(root.main_phase, "thinking");
        assert!(!root.is_grace);
    }

    #[test]
    fn cross_agent_delegation_merges_sessions_and_live_without_mixing_ledger() {
        let now = 1_797_543_500_000i64;
        let mut engine = AnalyticsEngine::new();

        // Antigravity 父会话（1 次已完成调用）
        let mut ag = PartitionData::empty(PartId::Antigravity);
        ag.models.push("gemini-4-neon".into());
        ag.providers.push("ag:google-gemini".into());
        ag.agents.push(Some("main".into()));
        ag.projects.push(r"C:\ws\AI-video-gen".into());
        ag.raw_session_ids.push("ag:root-1".into());
        ag.raw_session_agents.push(Some("main".into()));
        ag.root_session_ids.push("ag:root-1".into());
        ag.root_session_index.insert("ag:root-1".into(), 0);
        ag.rows.push(CompactModelRow {
            started_at: now - 40_000,
            duration_ms: 4_000,
            ttft_ms: 1_000,
            input_tokens: 1_000,
            output_tokens: 200,
            reasoning_tokens: 0,
            cache_read: 800,
            cache_write: 0,
            call_count: 1,
            raw_session_idx: 0,
            root_session_idx: 0,
            project_idx: 0,
            error_idx: NO_ERROR_IDX,
            model_idx: 0,
            provider_idx: 0,
            agent_idx: 0,
            status: STATUS_COMPLETED,
            flags: FLAG_HAS_SESSION | FLAG_HAS_DURATION | FLAG_HAS_TTFT | FLAG_HAS_OUTPUT,
        });
        engine.partitions[PartId::Antigravity as usize] = ag;

        // DSH 外挂子会话（1 次已完成调用 + 1 条进行中在途请求）
        let mut dsh = PartitionData::empty(PartId::Dsh);
        dsh.models.push("deepseek-v4.1-flash".into());
        dsh.providers.push("dsh:workbuddy".into());
        dsh.agents.push(Some("dsh-worker:voice-act".into()));
        dsh.projects.push(r"C:\ws\AI-video-gen".into());
        dsh.raw_session_ids.push("dsh:w1".into());
        dsh.raw_session_agents.push(Some("dsh-worker:voice-act".into()));
        dsh.root_session_ids.push("dsh:w1".into());
        dsh.root_session_index.insert("dsh:w1".into(), 0);
        dsh.rows.push(CompactModelRow {
            started_at: now - 25_000,
            duration_ms: 2_000,
            ttft_ms: 500,
            input_tokens: 500,
            output_tokens: 100,
            reasoning_tokens: 0,
            cache_read: 400,
            cache_write: 0,
            call_count: 1,
            raw_session_idx: 0,
            root_session_idx: 0,
            project_idx: 0,
            error_idx: NO_ERROR_IDX,
            model_idx: 0,
            provider_idx: 0,
            agent_idx: 0,
            status: STATUS_COMPLETED,
            flags: FLAG_HAS_SESSION | FLAG_HAS_DURATION | FLAG_HAS_TTFT | FLAG_HAS_OUTPUT,
        });
        dsh.in_flight.push(InFlightRow {
            started_at: now - 4_000,
            raw_session_idx: 0,
            root_session_idx: 0,
            model_idx: 0,
            provider_idx: 0,
            is_subagent: false,
        });
        engine.partitions[PartId::Dsh as usize] = dsh;

        // 注入跨源委托关系
        let links = delegations::parse_delegations_jsonl(
            r#"{"v":1,"createdAt":1797543460000,"framework":"dsh-worker","role":"dsh-worker:voice-act","taskLabel":"[worker:voice-act·demo]","parent":{"source":"antigravity","sessionId":"root-1"},"child":{"source":"dsh","sessionId":"w1"}}"#,
        );
        let mut by_child = HashMap::new();
        let mut by_parent_root: HashMap<String, Vec<CrossAgentLink>> = HashMap::new();
        for l in links {
            by_parent_root
                .entry(l.parent_root_key.clone())
                .or_default()
                .push(l.clone());
            by_child.insert(l.child_key.clone(), l);
        }
        engine.set_delegations(Arc::new(DelegationSnapshot {
            version: 2,
            by_child,
            by_parent_root,
        }));

        // 1) All 视图：会话归并成 1，collab 指标准确，但 source_totals 与 token_rate 严格按真实源分账
        let cfg = PricingConfig::default();
        let names = HashMap::new();
        let range = Range::default();
        let dash_all = engine.compute_dashboard_full(
            &range,
            SourceFilter::All,
            &cfg,
            &names,
            Some(60),
            now,
            vec![],
            vec![],
        );
        assert_eq!(dash_all.summary.requests, 2);
        assert_eq!(dash_all.summary.sessions, 1);
        assert_eq!(dash_all.summary.collab_sessions, 1);
        assert_eq!(dash_all.summary.collab_offloaded_requests, 1);
        assert_eq!(dash_all.summary.collab_offloaded_tokens, 600);
        let dsh_tot = dash_all
            .source_totals
            .iter()
            .find(|s| s.source == "dsh")
            .unwrap();
        let ag_tot = dash_all
            .source_totals
            .iter()
            .find(|s| s.source == "antigravity")
            .unwrap();
        assert_eq!((dsh_tot.requests, dsh_tot.input_tokens + dsh_tot.output_tokens), (1, 600));
        assert_eq!((ag_tot.requests, ag_tot.input_tokens + ag_tot.output_tokens), (1, 1200));

        // token_rate 在途估算严格归 dsh，不串到 antigravity
        let tr = dash_all.token_rate.as_ref().unwrap();
        assert_eq!(tr.in_flight_by_source.len(), 1);
        assert_eq!(tr.in_flight_by_source[0].source, "dsh");

        // 2) LiveSessionStatus 跨源联动：DSH 在途挂进 ag:root-1 作为异源 subagent
        let live_all = engine.query_live_sessions(SourceFilter::All, now);
        assert_eq!(live_all.sessions.len(), 1);
        let s = &live_all.sessions[0];
        assert_eq!(s.root_session_id, "ag:root-1");
        assert_eq!(s.source, "antigravity");
        assert_eq!(s.active_subagents, 1);
        assert_eq!(s.subagents[0].source, "dsh");
        assert_eq!(s.subagents[0].agent.as_deref(), Some("dsh-worker:voice-act"));
        assert_eq!(s.participant_sources, vec!["dsh".to_string()]);

        // 3) 单源 Antigravity 视图：严格 0 混入 DSH
        let dash_ag = engine.compute_dashboard_full(
            &range,
            SourceFilter::Antigravity,
            &cfg,
            &names,
            Some(60),
            now,
            vec![],
            vec![],
        );
        assert_eq!(dash_ag.summary.requests, 1);
        assert_eq!(dash_ag.summary.sessions, 1);
        assert_eq!(dash_ag.summary.collab_sessions, 0);
    }

    #[test]
    fn nested_subagent_cross_agent_delegation_resolves_to_top_root_via_partition_and_ag_live() {
        let now = 1_798_917_000_000i64;
        let mut engine = AnalyticsEngine::new();

        // Antigravity 分区：root-1（根）下已索引子智能体 sub-1（session_to_root_index -> 0）；
        // 另有刚启动的 sub-2 尚未入库，仅存在于 ag_live 权威快照中。
        let mut ag = PartitionData::empty(PartId::Antigravity);
        ag.models.push("gemini-4-neon".into());
        ag.providers.push("ag:google-gemini".into());
        ag.agents.push(Some("main".into()));
        ag.projects.push(r"C:\ws\demo".into());
        ag.raw_session_ids.push("ag:root-1".into());
        ag.raw_session_ids.push("ag:sub-1".into());
        ag.raw_session_agents.push(Some("main".into()));
        ag.raw_session_agents.push(Some("research".into()));
        ag.root_session_ids.push("ag:root-1".into());
        ag.root_session_index.insert("ag:root-1".into(), 0);
        ag.session_to_root_index.insert("ag:sub-1".into(), 0);
        ag.rows.push(CompactModelRow {
            started_at: now - 40_000,
            duration_ms: 3_000,
            ttft_ms: 800,
            input_tokens: 1_000,
            output_tokens: 200,
            reasoning_tokens: 0,
            cache_read: 800,
            cache_write: 0,
            call_count: 1,
            raw_session_idx: 0,
            root_session_idx: 0,
            project_idx: 0,
            error_idx: NO_ERROR_IDX,
            model_idx: 0,
            provider_idx: 0,
            agent_idx: 0,
            status: STATUS_COMPLETED,
            flags: FLAG_HAS_SESSION | FLAG_HAS_DURATION | FLAG_HAS_TTFT | FLAG_HAS_OUTPUT,
        });
        engine.partitions[PartId::Antigravity as usize] = ag;

        // DSH 分区：w1 由 sub-1 派发（已落库 + 在途），w2 由刚启动的 sub-2 派发（在途）
        let mut dsh = PartitionData::empty(PartId::Dsh);
        dsh.models.push("deepseek-v4.1-flash".into());
        dsh.providers.push("dsh:workbuddy".into());
        dsh.agents.push(Some("dsh-worker:explore".into()));
        dsh.projects.push(r"C:\ws\demo".into());
        dsh.raw_session_ids.push("dsh:w1".into());
        dsh.raw_session_ids.push("dsh:w2".into());
        dsh.raw_session_agents.push(Some("dsh-worker:explore".into()));
        dsh.raw_session_agents.push(Some("dsh-worker:research".into()));
        dsh.root_session_ids.push("dsh:w1".into());
        dsh.root_session_ids.push("dsh:w2".into());
        dsh.root_session_index.insert("dsh:w1".into(), 0);
        dsh.root_session_index.insert("dsh:w2".into(), 1);
        dsh.rows.push(CompactModelRow {
            started_at: now - 20_000,
            duration_ms: 2_000,
            ttft_ms: 500,
            input_tokens: 500,
            output_tokens: 100,
            reasoning_tokens: 0,
            cache_read: 400,
            cache_write: 0,
            call_count: 1,
            raw_session_idx: 0,
            root_session_idx: 0,
            project_idx: 0,
            error_idx: NO_ERROR_IDX,
            model_idx: 0,
            provider_idx: 0,
            agent_idx: 0,
            status: STATUS_COMPLETED,
            flags: FLAG_HAS_SESSION | FLAG_HAS_DURATION | FLAG_HAS_TTFT | FLAG_HAS_OUTPUT,
        });
        dsh.in_flight.push(InFlightRow {
            started_at: now - 4_000,
            raw_session_idx: 0,
            root_session_idx: 0,
            model_idx: 0,
            provider_idx: 0,
            is_subagent: false,
        });
        dsh.in_flight.push(InFlightRow {
            started_at: now - 2_000,
            raw_session_idx: 1,
            root_session_idx: 1,
            model_idx: 0,
            provider_idx: 0,
            is_subagent: false,
        });
        engine.partitions[PartId::Dsh as usize] = dsh;

        // 模拟 Hook 未提供 rootConversationId：原始 parent_root_key 仍为子会话 ag:sub-1 / ag:sub-2
        let links = delegations::parse_delegations_jsonl(concat!(
            r#"{"v":1,"createdAt":1798916960000,"framework":"dsh-worker","role":"dsh-worker:explore","taskLabel":"[worker:explore·demo]","parent":{"source":"antigravity","sessionId":"sub-1","rootSessionId":"sub-1"},"child":{"source":"dsh","sessionId":"w1"}}"#,
            "\n",
            r#"{"v":1,"createdAt":1798916990000,"framework":"dsh-worker","role":"dsh-worker:research","taskLabel":"[worker:research·demo]","parent":{"source":"antigravity","sessionId":"sub-2","rootSessionId":"sub-2"},"child":{"source":"dsh","sessionId":"w2"}}"#,
            "\n",
        ));
        let mut by_child = HashMap::new();
        let mut by_parent_root: HashMap<String, Vec<CrossAgentLink>> = HashMap::new();
        for l in links {
            by_parent_root
                .entry(l.parent_root_key.clone())
                .or_default()
                .push(l.clone());
            by_child.insert(l.child_key.clone(), l);
        }
        engine.set_delegations(Arc::new(DelegationSnapshot {
            version: 2,
            by_child,
            by_parent_root,
        }));
        engine.set_ag_live(crate::antigravity::AgLiveSnapshot {
            available: true,
            active: vec![crate::antigravity::AgLiveSession {
                session_id: "sub-2".into(),
                root_session_id: "root-1".into(),
                is_subagent: true,
                agent: Some("research".into()),
                last_activity_ms: now - 1_000,
                background_task_count: 0,
                root_idx: 0,
            }],
            summaries_mtime_ms: now - 1_000,
        });

        // 1) Dashboard 去重：w1 借 session_to_root_index 归并到 ag:root-1，sessions=1 且 collab_sessions=1
        let cfg = PricingConfig::default();
        let names = HashMap::new();
        let range = Range::default();
        let dash = engine.compute_dashboard_full(
            &range,
            SourceFilter::All,
            &cfg,
            &names,
            Some(60),
            now,
            vec![],
            vec![],
        );
        assert_eq!(dash.summary.sessions, 1);
        assert_eq!(dash.summary.collab_sessions, 1);

        // 2) Live 运行态：w1（经分区子→根）与 w2（经 ag_live 冷启动映射）都归入 ag:root-1
        let live = engine.query_live_sessions(SourceFilter::All, now);
        assert_eq!(live.sessions.len(), 1);
        let root = &live.sessions[0];
        assert_eq!(root.root_session_id, "ag:root-1");
        assert!(root.active_subagent_ids.contains(&"dsh:w1".to_string()));
        assert!(root.active_subagent_ids.contains(&"dsh:w2".to_string()));
        assert!(root.active_subagent_ids.contains(&"ag:sub-2".to_string()));

        // 3) 请求日志快速分页 + collab_only：dsh:w1 归并进 ag:root-1（无分页脑裂）且 collab_only 保留 ag:root-1
        let filters = RequestLogFilters {
            collab_only: Some(true),
            ..Default::default()
        };
        let (total, page_ids, totals) = engine
            .query_request_log_page_ids(&range, SourceFilter::All, &filters, &live, 1, 15, now, None)
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(page_ids, vec!["ag:root-1".to_string()]);
        // 1 条 AG 已完成 + 1 条 DSH(w1) 已完成 + 2 条 DSH 在途(w1/w2) 均归并到 ag:root-1
        assert_eq!(totals.requests, 4);
    }

    #[test]
    fn flow_union_accumulates_parallel_and_serial() {
        // 10 个并发子智能体各 100 tok/s 同时跑 60s：活跃并集 60s，流速 1000 tok/s
        let mut parallel = Vec::new();
        for _ in 0..10 {
            push_flow_interval(&mut parallel, 1_000, 61_000);
        }
        assert_eq!(flow_segments_total_ms(parallel.clone()), 60_000);
        let mut acc = SeriesAcc::default();
        acc.speed_out = 60_000;
        acc.flow_segs = parallel;
        let tc = acc.into_token_cost();
        assert!(opt_approx_eq(tc.flow_tokens_per_sec, Some(1000.0), 1e-9));
        assert_eq!(tc.flow_output_tokens, 60_000);
        assert_eq!(tc.flow_active_ms, 60_000);

        // 10 个串行各跑 60s：活跃并集 600s，流速 100 tok/s
        let mut serial = Vec::new();
        for i in 0..10 {
            push_flow_interval(&mut serial, i * 60_000, (i + 1) * 60_000);
        }
        assert_eq!(flow_segments_total_ms(serial), 600_000);

        // 跨分区合并：两个区间部分重叠 → 并集 90s，输出 12,000 → 133.33 tok/s
        let a = vec![(0, 60_000)];
        let b = vec![(30_000, 90_000)];
        let merged = merge_flow_segments(&a, &b);
        assert_eq!(flow_segments_total_ms(merged.clone()), 90_000);
        let mut acc2 = SeriesAcc::default();
        acc2.speed_out = 12_000;
        acc2.flow_segs = merged;
        let tc2 = acc2.into_token_cost();
        assert!(opt_approx_eq(tc2.flow_tokens_per_sec, Some(12_000.0 / 90.0), 1e-9));
    }

    #[test]
    fn tool_errors_attribute_to_usage_breakdown_and_request_log_totals() {
        let dir = temp_parity_dir("tool-err-attr");
        let index_path = dir.0.join("dsh-index.sqlite");
        let pricing_path = dir.0.join("pricing.json");
        write_parity_pricing(&pricing_path);
        let init_conn = unified::open_index_query(&index_path, SourceFilter::All).unwrap();
        drop(init_conn);

        let now = 1_760_000_000_000i64;
        let conn = Connection::open(&index_path).unwrap();
        // 两个会话：dsh 会话（1 条 completed 模型 + 2 条 tool error + 1 条 expected_nonzero）
        // 与 hermes 会话（1 条 completed 模型 + 1 条 tool error，验证 hermes 不再被跳过）
        conn.execute(
            "INSERT INTO dsh_session(id, parent_id, directory, title, task_type, time_created, time_updated)
             VALUES(?1, NULL, ?2, ?3, 'main', ?4, ?4)",
            params!["s-dsh", "C:\\work\\alpha", "DSH task", now - 10_000],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO dsh_model_usage(
                id, session_id, turn, step, model_id, provider_id, agent, status, started_at,
                duration_ms, time_to_first_token_ms, input_tokens, output_tokens,
                reasoning_tokens, cache_read_input_tokens, cache_creation_input_tokens,
                retry_count, cancelled_by_user, context_exceeded, error_type, error_code, error_message
             ) VALUES('dm1','s-dsh',1,1,'m-alpha','p-dsh','main','completed',?1,1000,100,500,200,0,0,0,0,0,0,NULL,NULL,NULL)",
            params![now - 10_000],
        )
        .unwrap();
        insert_step_tool(&conn, "dsh_tool_usage", "dt1", "s-dsh", "bash", "error", now - 9_000, 100);
        insert_step_tool(&conn, "dsh_tool_usage", "dt2", "s-dsh", "edit", "error", now - 8_000, 120);
        insert_step_tool(&conn, "dsh_tool_usage", "dt3", "s-dsh", "rg", "expected_nonzero", now - 7_000, 40);

        conn.execute(
            "INSERT INTO hermes_session(id, parent_id, directory, title, task_type) VALUES(?1, NULL, ?2, ?3, 'main')",
            params!["s-hm", "C:\\work\\beta", "Hermes task"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO hermes_model_usage(
                id, session_id, model_id, provider_id, agent, status, started_at,
                duration_ms, time_to_first_token_ms, input_tokens, output_tokens,
                reasoning_tokens, cache_read_input_tokens, cache_creation_input_tokens,
                retry_count, cancelled_by_user, context_exceeded, error_type, error_code, error_message, call_count
             ) VALUES('hm1','s-hm','m-beta','p-hm','main','completed',?1,800,90,300,100,0,0,0,0,0,0,NULL,NULL,NULL,2)",
            params![now - 5_000],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO hermes_tool_usage(id, session_id, tool_name, status, started_at, duration_ms)
             VALUES('ht1', 's-hm', 'shell', 'error', ?1, 150)",
            params![now - 4_000],
        )
        .unwrap();
        drop(conn);

        let mut engine = AnalyticsEngine::new();
        let versions = [1u64; PART_COUNT];
        engine
            .sync_partitions(&index_path, versions, DataScope::All)
            .unwrap();
        let range = Range {
            from: Some(now - 60_000),
            to: Some(now),
        };
        let names = HashMap::new();
        let dash = engine.query_dashboard(
            versions,
            &range,
            SourceFilter::All,
            DataScope::All,
            &pricing_path,
            &names,
            Some(30),
            now,
            vec![],
            vec![],
        );

        // 1) 用量明细（模型 / 供应商 / 项目）均包含工具报错且排除 expected_nonzero
        let m_alpha = dash.models.iter().find(|m| m.model_id == "m-alpha").unwrap();
        let m_beta = dash.models.iter().find(|m| m.model_id == "m-beta").unwrap();
        assert_eq!(m_alpha.errors, 2);
        assert_eq!(m_beta.errors, 1);

        let p_dsh = dash.providers.iter().find(|p| p.provider_id == "dsh:p-dsh").unwrap();
        let p_hm = dash.providers.iter().find(|p| p.provider_id == "hm:p-hm").unwrap();
        assert_eq!(p_dsh.errors, 2);
        assert_eq!(p_dsh.models[0].errors, 2);
        assert_eq!(p_hm.errors, 1);
        assert_eq!(p_hm.models[0].errors, 1);

        let proj_a = dash.projects.iter().find(|p| p.directory == "C:\\work\\alpha").unwrap();
        let proj_b = dash.projects.iter().find(|p| p.directory == "C:\\work\\beta").unwrap();
        assert_eq!(proj_a.errors, 2);
        assert_eq!(proj_b.errors, 1);

        // 2) SQL 回退查询层与内存引擎同口径
        let qconn = unified::open_index_query(&index_path, SourceFilter::All).unwrap();
        let sql_models = queries::get_model_stats(&qconn, &range, &pricing_path).unwrap();
        let sql_provs = queries::get_provider_stats(&qconn, &range, &pricing_path, &names).unwrap();
        let sql_projs = queries::get_project_stats(&qconn, &range, &pricing_path).unwrap();
        assert_eq!(sql_models.iter().find(|m| m.model_id == "m-alpha").unwrap().errors, 2);
        assert_eq!(sql_models.iter().find(|m| m.model_id == "m-beta").unwrap().errors, 1);
        assert_eq!(sql_provs.iter().find(|p| p.provider_id == "dsh:p-dsh").unwrap().errors, 2);
        assert_eq!(sql_provs.iter().find(|p| p.provider_id == "hm:p-hm").unwrap().errors, 1);
        assert_eq!(sql_projs.iter().find(|p| p.directory == "C:\\work\\alpha").unwrap().errors, 2);
        assert_eq!(sql_projs.iter().find(|p| p.directory == "C:\\work\\beta").unwrap().errors, 1);

        // 3) 请求日志即使 page_size=1，totals 仍反映全量汇总（requests=1+2=3, sessions=2, tokens=700+400=1100, errors=2+1=3）
        let live = LiveSessionsSummary {
            sampled_at: now,
            total_active_threads: 0,
            active_conversations: 0,
            main_active_count: 0,
            subagent_active_count: 0,
            sessions: vec![],
        };
        let (total, page_ids, totals) = engine
            .query_request_log_page_ids(
                &range,
                SourceFilter::All,
                &RequestLogFilters::default(),
                &live,
                1,
                1,
                now,
                None,
            )
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(page_ids.len(), 1);
        assert_eq!(totals.requests, 3);
        assert_eq!(totals.sessions, 2);
        assert_eq!(totals.tokens, 1100);
        assert_eq!(totals.errors, 3);
    }

    #[test]
    fn request_log_sort_by_flow_uses_union_active_ms_and_nulls_last() {
        let dir = temp_parity_dir("flow-sort");
        let index_path = dir.0.join("dsh-index.sqlite");
        let pricing_path = dir.0.join("pricing.json");
        write_parity_pricing(&pricing_path);
        let init_conn = unified::open_index_query(&index_path, SourceFilter::All).unwrap();
        drop(init_conn);

        let conn = Connection::open(&index_path).unwrap();
        let now = 1_800_000_000_000i64;
        // s-single: 单路 1000 tok / 10s => 总速 100, 流速 100
        // s-parallel: 双并发各 800 tok / 10s 重叠 => 总速 80, 流速 160（应高于 s-single）
        // s-empty: 仅报错请求无已完成耗时 => 流速 None（升/降序均沉底）
        for (id, title) in [
            ("s-single", "flow-match single"),
            ("s-parallel", "flow-match parallel"),
            ("s-empty", "flow-match empty"),
        ] {
            conn.execute(
                "INSERT INTO dsh_session(id, parent_id, directory, title, task_type, time_created, time_updated)
                 VALUES(?1, NULL, 'C:\\work\\flow', ?2, 'main', ?3, ?3)",
                params![id, title, now - 30_000],
            )
            .unwrap();
        }
        let ins_mu = "INSERT INTO dsh_model_usage(
            id, session_id, turn, step, model_id, provider_id, agent, status, started_at,
            duration_ms, time_to_first_token_ms, input_tokens, output_tokens, reasoning_tokens,
            cache_read_input_tokens, cache_creation_input_tokens, retry_count,
            cancelled_by_user, context_exceeded, error_type, error_code, error_message
         ) VALUES(?1,?2,1,?7,'m1','p1','main',?3,?4,?5,100,100,?6,0,0,0,0,0,0,NULL,NULL,NULL)";
        conn.execute(ins_mu, params!["m1", "s-single", "completed", now - 25_000, 10_000i64, 1000i64, 1i64]).unwrap();
        conn.execute(ins_mu, params!["m2", "s-parallel", "completed", now - 20_000, 10_000i64, 800i64, 1i64]).unwrap();
        conn.execute(ins_mu, params!["m3", "s-parallel", "completed", now - 20_000, 10_000i64, 800i64, 2i64]).unwrap();
        conn.execute(ins_mu, params!["m4", "s-empty", "error", now - 5_000, Option::<i64>::None, 0i64, 1i64]).unwrap();
        drop(conn);

        let mut engine = AnalyticsEngine::new();
        let versions = [1u64; PART_COUNT];
        engine
            .sync_partitions(&index_path, versions, DataScope::All)
            .unwrap();
        let range = Range {
            from: Some(now - 60_000),
            to: Some(now),
        };
        let live = LiveSessionsSummary {
            sampled_at: now,
            total_active_threads: 0,
            active_conversations: 0,
            main_active_count: 0,
            subagent_active_count: 0,
            sessions: vec![],
        };

        // 1) 内存引擎：降序 => parallel(160) > single(100) > empty(None)
        let f_desc = RequestLogFilters {
            sort: Some("flow".into()),
            sort_dir: Some("desc".into()),
            ..Default::default()
        };
        let (_, ids_desc, _) = engine
            .query_request_log_page_ids(&range, SourceFilter::All, &f_desc, &live, 1, 10, now, None)
            .unwrap();
        assert_eq!(ids_desc, vec!["dsh:s-parallel", "dsh:s-single", "dsh:s-empty"]);

        // 2) 内存引擎：升序 => single(100) < parallel(160), empty(None) 仍沉底
        let f_asc = RequestLogFilters {
            sort: Some("flow".into()),
            sort_dir: Some("asc".into()),
            ..Default::default()
        };
        let (_, ids_asc, _) = engine
            .query_request_log_page_ids(&range, SourceFilter::All, &f_asc, &live, 1, 10, now, None)
            .unwrap();
        assert_eq!(ids_asc, vec!["dsh:s-single", "dsh:s-parallel", "dsh:s-empty"]);

        // 3) 对比总速度降序：single(100) > parallel(80) > empty(None)，确认流速与总速度口径分离
        let f_spd = RequestLogFilters {
            sort: Some("speed".into()),
            sort_dir: Some("desc".into()),
            ..Default::default()
        };
        let (_, ids_spd, _) = engine
            .query_request_log_page_ids(&range, SourceFilter::All, &f_spd, &live, 1, 10, now, None)
            .unwrap();
        assert_eq!(ids_spd, vec!["dsh:s-single", "dsh:s-parallel", "dsh:s-empty"]);

        // 4) SQL 搜索回退路径同样精确支持流速降序与升序
        let qconn = unified::open_index_query(&index_path, SourceFilter::All).unwrap();
        let sql_desc = queries::get_request_log_filtered(
            &qconn,
            &range,
            1,
            10,
            &pricing_path,
            DataScope::All,
            &RequestLogFilters {
                search: Some("flow-match".into()),
                sort: Some("flow".into()),
                sort_dir: Some("desc".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        let sql_desc_ids: Vec<&str> = sql_desc.groups.iter().map(|g| g.session_id.as_str()).collect();
        assert_eq!(sql_desc_ids, vec!["dsh:s-parallel", "dsh:s-single", "dsh:s-empty"]);

        let sql_asc = queries::get_request_log_filtered(
            &qconn,
            &range,
            1,
            10,
            &pricing_path,
            DataScope::All,
            &RequestLogFilters {
                search: Some("flow-match".into()),
                sort: Some("flow".into()),
                sort_dir: Some("asc".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        let sql_asc_ids: Vec<&str> = sql_asc.groups.iter().map(|g| g.session_id.as_str()).collect();
        assert_eq!(sql_asc_ids, vec!["dsh:s-single", "dsh:s-parallel", "dsh:s-empty"]);
    }
}
