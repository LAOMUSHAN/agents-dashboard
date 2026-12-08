//! 高性能按源分区内存分析引擎。
//!
//! 将 7 个数据源（8 个表分区）的 `model_usage` 与 `tool_usage` 压缩成按 `started_at` 升序排列的
//! 定长内存数组常驻进程内（全量约 43 万请求 + 58 万工具 ≈ 50 MB）：
//! - 每个源独立维护版本号：哪几个源没变动，刷新时完全不读 SQLite、不重载该分区；
//! - 所有源都没变动且范围/价格未变时，常规刷新直接命中缓存快照，仅重算 30s 滑窗 `token_rate`（< 1 ms）；
//! - 需要重算时，二分定位 `[from, to]` 后**单遍扫描**一次算出全部 14 个面板（含逐请求峰谷/长上下文计价），
//!   替代原先 15 个 SQLite 连接 × 31 遍全表扫描（17.8 CPU 秒 → ~20–40 ms）。

use crate::error::AppError;
use crate::pricing;
use crate::sources::{SourceFilter, SourceId, SourceStatus};
use crate::types::*;
use chrono::{Datelike, Duration, Local, TimeZone, Timelike};
use rusqlite::{Connection, OpenFlags};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::time::SystemTime;

pub const PART_COUNT: usize = 8;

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
        }
    }

    pub fn source_idx(self) -> usize {
        source_index(self.source())
    }
}

fn source_index(id: SourceId) -> usize {
    match id {
        SourceId::Zcode => 0,
        SourceId::Codex => 1,
        SourceId::Dsh => 2,
        SourceId::Claude => 3,
        SourceId::Antigravity => 4,
        SourceId::Hermes => 5,
        SourceId::Mimo => 6,
    }
}

fn source_from_index(idx: usize) -> SourceId {
    match idx {
        0 => SourceId::Zcode,
        1 => SourceId::Codex,
        2 => SourceId::Dsh,
        3 => SourceId::Claude,
        4 => SourceId::Antigravity,
        5 => SourceId::Hermes,
        _ => SourceId::Mimo,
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
    is_subagent: bool,
}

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
    /// root_session_idx -> 带前缀根会话 id，供实时运行态汇总子智能体吞吐到主对话
    root_session_ids: Vec<String>,
    rows: Vec<CompactModelRow>,
    /// 尚未落库的进行中请求（独立存放，绝不污染 summary / trend / cost / errors / latency / activity）
    in_flight: Vec<InFlightRow>,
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
            root_session_ids: Vec::new(),
            rows: Vec::new(),
            in_flight: Vec::new(),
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
    filter: SourceFilter,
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
    zcode_sessions: SessionTable,
    zcode_history_sess_hash: u64,
    time_cache: LocalTimeCache,
    last_dashboard: Option<CachedDashboard>,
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
            ],
            zcode_sessions: SessionTable::default(),
            zcode_history_sess_hash: 0,
            time_cache: LocalTimeCache::new(),
            last_dashboard: None,
        }
    }

    /// 仅重载版本号发生变化的分区；未变化的源零 SQLite 读取。
    /// 冷启动时多分区并发从紧凑索引库加载。
    pub fn sync_partitions(
        &mut self,
        index_path: &Path,
        versions: [u64; PART_COUNT],
    ) -> Result<(), AppError> {
        let mut dirty = [false; PART_COUNT];
        for id in PartId::ALL {
            let i = id as usize;
            if self.partitions[i].loaded_version != versions[i] {
                dirty[i] = true;
            }
        }
        if !dirty.iter().any(|&d| d) {
            return Ok(());
        }

        // 若 ZcodeLive 变了或 ZcodeHistory 首次加载，先刷一次 ZCode 共享会话表（~1.5ms）
        if dirty[PartId::ZcodeLive as usize]
            || (dirty[PartId::ZcodeHistory as usize] && self.zcode_sessions.by_id.is_empty())
        {
            let conn = open_index_ro(index_path)?;
            let new_sess = load_session_table(&conn, "zcode_live_session", "zc:")?;
            let sess_changed = new_sess.hash != self.zcode_history_sess_hash;
            self.zcode_sessions = new_sess;
            if sess_changed && self.partitions[PartId::ZcodeHistory as usize].loaded_version != 0 {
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
            vec![load_partition(index_path, id, versions[id as usize], zc_sess_ref)]
        } else {
            std::thread::scope(|s| {
                let handles: Vec<_> = dirty_ids
                    .iter()
                    .map(|&id| {
                        let ver = versions[id as usize];
                        s.spawn(move || load_partition(index_path, id, ver, zc_sess_ref))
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

    pub fn query_dashboard(
        &mut self,
        versions: [u64; PART_COUNT],
        range: &Range,
        filter: SourceFilter,
        pricing_path: &Path,
        provider_names: &HashMap<String, String>,
        rate_window_sec: Option<i64>,
        rate_now: i64,
        sources: Vec<SourceStatus>,
        capabilities: Vec<String>,
    ) -> DashboardPayload {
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
            filter,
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

        // source_totals（未筛选，7 个源）
        let mut src_totals = [(0i64, 0i64, 0i64); 7]; // (input, output, requests)

        // trend (默认粒度：Hour 或 Day)
        let mut trend_map: HashMap<u32, TrendBucketAcc> = HashMap::new();
        // monthly_trend (始终按月)
        let mut month_map: HashMap<u16, MonthBucketAcc> = HashMap::new();
        // model_trend: (bucket_idx, model_name) -> SeriesAcc
        let mut model_trend_map: HashMap<u32, HashMap<String, SeriesAcc>> = HashMap::new();
        // provider_trend: (bucket_idx, provider_id) -> SeriesAcc
        let mut provider_trend_map: HashMap<u32, HashMap<String, SeriesAcc>> = HashMap::new();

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

        // activity heatmap: (day_idx, hour) -> ([tokens; 7], total)
        let mut heat_map: HashMap<(u32, u8), (i64, [i64; 7])> = HashMap::new();

        // tools: (src_idx, tool_name) -> ToolAcc
        let mut tool_map: HashMap<(usize, String), ToolAcc> = HashMap::new();

        let use_hour_grain = buckets.grain == TrendGranularity::Hour;

        for part_idx in 0..PART_COUNT {
            let part = &self.partitions[part_idx];
            let src_id = part.part_id.source();
            let src_idx = part.part_id.source_idx();
            let included = filter.includes(src_id);

            let rows = part.model_slice(range);
            if rows.is_empty() && (!included || part.tool_slice(range).is_empty()) {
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

            if rows.is_empty() {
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

            let src_key_hi = (src_idx as u64) << 32;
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
                let hcell = heat_map.entry((rt.day_idx, rt.hour)).or_insert((0, [0; 7]));
                hcell.0 += row_total_tokens;
                hcell.1[src_idx] += row_total_tokens;

                // --- 错误分析（含所有状态、不要求 has_session）---
                err_total += calls;
                match r.status {
                    STATUS_COMPLETED => err_completed += calls,
                    STATUS_ERROR => {
                        err_error += calls;
                        local_model_errs[r.model_idx as usize] += 1;
                        local_agent_errs[r.agent_idx as usize] += 1;
                        local_prov_errs[r.provider_idx as usize] += 1;
                        *local_pm_errs.entry((r.provider_idx, r.model_idx)).or_insert(0) += 1;
                        if has_sess {
                            local_proj_errs[r.project_idx as usize] += 1;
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
                let (sp_dur, sp_out) = match r.duration() {
                    Some(d) if d > 0 => (d, r.output_tokens),
                    _ => (0, 0),
                };
                // 严格对齐 SQL DECODE_SUMS 门禁
                let (dec_dur, dec_out) = match (r.duration(), r.ttft()) {
                    (Some(d), Some(t)) if d > t && d - t >= r.output_tokens => {
                        (d - t, r.output_tokens)
                    }
                    _ => (0, 0),
                };
                let ttft_opt = r.ttft();

                // source_totals
                st_ref.0 += r.input_tokens;
                st_ref.1 += r.output_tokens;
                st_ref.2 += calls;

                // summary
                sum_requests += calls;
                sum_sessions.insert(sess_key);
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

                // model_trend
                let mt = local_model_trend.entry((bucket_idx, r.model_idx)).or_default();
                mt.has_session_row = true;
                mt.tokens += row_total_tokens;
                mt.speed_out += sp_out;
                mt.speed_dur += sp_dur;
                mt.decode_out += dec_out;
                mt.decode_dur += dec_dur;

                // provider_trend
                let pt = local_prov_trend
                    .entry((bucket_idx, r.provider_idx))
                    .or_default();
                pt.has_session_row = true;
                pt.tokens += row_total_tokens;
                pt.speed_out += sp_out;
                pt.speed_dur += sp_dur;
                pt.decode_out += dec_out;
                pt.decode_dur += dec_dur;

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
                pa.sessions.insert(sess_key);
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
            for s in 0..7 {
                if !acc.source_seen[s] {
                    continue;
                }
                let sname = source_from_index(s).as_str().to_string();
                let tok = acc.source_tokens[s];
                if tok > 0 {
                    by_source.insert(sname.clone(), tok);
                }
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
                        speed_output_tokens: acc.source_speed_out[s],
                        speed_duration_ms: acc.source_speed_dur[s],
                        decode_output_tokens: acc.source_decode_out[s],
                        decode_duration_ms: acc.source_decode_dur[s],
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
            for s in 0..7 {
                if !acc.source_seen[s] {
                    continue;
                }
                let sname = source_from_index(s).as_str().to_string();
                let tok = acc.source_tokens[s];
                if tok > 0 {
                    by_source.insert(sname.clone(), tok);
                }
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
                        speed_output_tokens: acc.source_speed_out[s],
                        speed_duration_ms: acc.source_speed_dur[s],
                        decode_output_tokens: acc.source_decode_out[s],
                        decode_duration_ms: acc.source_decode_dur[s],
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
                for s in 0..7 {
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
            for s in 0..7 {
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
        let mut source_totals: Vec<SourceTotal> = (0..7)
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
        })
    }

    /// 全局实时运行态快照（纯内存，< 0.5 ms）：
    /// - 严格在途请求（status='running' + Claude 未匹配 api_request，10 分钟防僵死 + 同会话后行覆盖守卫）；
    /// - 多路并发子智能体实时吞吐汇总进主对话 `live_tps`，并单独保留 `subagent_tps` 供展开子行各自扫光；
    /// - L2 15 秒工具间隙宽限期：非严格 running 但 15s 内刚完成调用的根会话保持温和思考扫光，消除闪烁。
    pub fn query_live_sessions(&self, filter: SourceFilter, now: i64) -> LiveSessionsSummary {
        const MAX_INFLIGHT_MS: i64 = 10 * 60 * 1000;
        const GRACE_MS: i64 = 15 * 1000;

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
                live_in_flight.push((pidx, inf));
            }
        }

        let mut rate_tables: HashMap<usize, (HashMap<u16, (f64, i64)>, (f64, i64))> =
            HashMap::new();
        for &(pidx, _) in &live_in_flight {
            rate_tables
                .entry(pidx)
                .or_insert_with(|| build_causal_model_rates(&self.partitions[pidx], now));
        }

        struct LiveAcc {
            source: String,
            main_running: bool,
            active_subagents: i64,
            active_subagent_ids: BTreeSet<String>,
            live_tps: f64,
            subagent_tps: BTreeMap<String, f64>,
            oldest_ms: i64,
            is_grace: bool,
        }
        let mut by_root: HashMap<String, LiveAcc> = HashMap::new();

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
            let elapsed = (now - inf.started_at).max(0);
            let (per_model, fallback_rate) = &rate_tables[&pidx];
            let (rate_tps, med_ttft_ms) = per_model
                .get(&inf.model_idx)
                .copied()
                .unwrap_or(*fallback_rate);
            // 超过模型近期首字中位数才记入实时生成吞吐，此前按思考等待 0.0 tok/s 处理
            let thread_tps = if elapsed >= med_ttft_ms && rate_tps > 0.0 {
                rate_tps
            } else {
                0.0
            };

            let acc = by_root.entry(root_sid.clone()).or_insert_with(|| LiveAcc {
                source: part.part_id.source().as_str().to_string(),
                main_running: false,
                active_subagents: 0,
                active_subagent_ids: BTreeSet::new(),
                live_tps: 0.0,
                subagent_tps: BTreeMap::new(),
                oldest_ms: 0,
                is_grace: false,
            });
            acc.oldest_ms = acc.oldest_ms.max(elapsed);
            acc.live_tps += thread_tps;
            if inf.is_subagent {
                acc.active_subagents += 1;
                acc.active_subagent_ids.insert(raw_sid.clone());
                *acc.subagent_tps.entry(raw_sid).or_insert(0.0) += thread_tps;
            } else {
                acc.main_running = true;
            }
        }

        // L2 工具执行间隙 15s 宽限期：最近 15s 刚落库完成的根会话保持静默呼吸与慢扫光
        let grace_floor = now - GRACE_MS;
        let scan_floor = now - MAX_INFLIGHT_MS;
        for part in &self.partitions {
            if !filter.includes(part.part_id.source()) || part.rows.is_empty() {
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
                if by_root.contains_key(root_sid) {
                    continue;
                }
                by_root.insert(
                    root_sid.clone(),
                    LiveAcc {
                        source: part.part_id.source().as_str().to_string(),
                        main_running: true,
                        active_subagents: 0,
                        active_subagent_ids: BTreeSet::new(),
                        live_tps: 0.0,
                        subagent_tps: BTreeMap::new(),
                        oldest_ms: (now - end).max(0),
                        is_grace: true,
                    },
                );
            }
        }

        let mut sessions: Vec<LiveSessionStatus> = by_root
            .into_iter()
            .map(|(root_session_id, a)| LiveSessionStatus {
                root_session_id,
                source: a.source,
                main_running: a.main_running,
                active_subagents: a.active_subagents,
                active_subagent_ids: a.active_subagent_ids.into_iter().collect(),
                live_tps: a.live_tps,
                subagent_tps: a.subagent_tps,
                oldest_ms: a.oldest_ms,
                is_grace: a.is_grace,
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
        &self,
        range: &Range,
        filter: SourceFilter,
        filters: &RequestLogFilters,
        live_summary: &LiveSessionsSummary,
        page: i64,
        page_size: i64,
        now: i64,
    ) -> Option<(i64, Vec<String>)> {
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
        let model_pat = filters
            .model
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let proj_pat = filters
            .project
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        let live_roots: HashSet<&str> = live_summary
            .sessions
            .iter()
            .map(|s| s.root_session_id.as_str())
            .collect();

        // root_session_id -> (is_live, last_active_started_at)
        let mut by_root: HashMap<String, (bool, i64)> = HashMap::new();

        for part in &self.partitions {
            if !filter.includes(part.part_id.source()) {
                continue;
            }
            let n_roots = part.root_session_ids.len();
            if n_roots == 0 {
                continue;
            }
            let model_ok: Vec<bool> = match &model_pat {
                Some(pat) => part
                    .models
                    .iter()
                    .map(|m| m.to_lowercase().contains(pat))
                    .collect(),
                None => vec![true; part.models.len()],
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
                    if !model_ok.get(r.model_idx as usize).copied().unwrap_or(false)
                        || !proj_ok.get(r.project_idx as usize).copied().unwrap_or(false)
                    {
                        continue;
                    }
                    let ri = r.root_session_idx as usize;
                    if ri < n_roots && r.started_at > local_last[ri] {
                        local_last[ri] = r.started_at;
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
                    if !model_ok.get(inf.model_idx as usize).copied().unwrap_or(false) {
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
                        if inf.started_at > local_last[ri] {
                            local_last[ri] = inf.started_at;
                        }
                    }
                }
            }

            // L2 宽限期活跃根会话：在 running 筛选下也命中（保证与运行中角标计数一致）
            if status_filter == Some("running") && model_pat.is_none() && proj_pat.is_none() {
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
                let is_live = local_live[ri] || live_roots.contains(rid.as_str());
                let entry = by_root.entry(rid.clone()).or_insert((false, i64::MIN));
                entry.0 |= is_live;
                if last > entry.1 {
                    entry.1 = last;
                }
            }
        }

        let total = by_root.len() as i64;
        if total == 0 {
            return Some((0, Vec::new()));
        }
        let mut sorted: Vec<(String, bool, i64)> = by_root
            .into_iter()
            .map(|(id, (live, last))| (id, live, last))
            .collect();
        sorted.sort_unstable_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.0.cmp(&b.0))
        });

        let offset = ((page - 1).max(0) * page_size) as usize;
        let limit = page_size.max(1) as usize;
        let page_ids = sorted
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(id, _, _)| id)
            .collect();
        Some((total, page_ids))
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
        let mut by_source: [Option<SourceAcc>; 7] = Default::default();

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
            let mut inf_by_src: [Option<InFlightAcc>; 7] = Default::default();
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

        // 0..7 已按 zcode → codex → dsh → claude → antigravity → hermes → mimo 固定顺序排列
        let mut by_source_vec = Vec::new();
        for (sidx, opt) in by_source.into_iter().enumerate() {
            if let Some(acc) = opt {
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
            for s in 0..7 {
                if !acc.source_seen[s] {
                    continue;
                }
                let sname = source_from_index(s).as_str().to_string();
                let tok = acc.source_tokens[s];
                if tok > 0 {
                    by_source.insert(sname.clone(), tok);
                }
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
                        speed_output_tokens: acc.source_speed_out[s],
                        speed_duration_ms: acc.source_speed_dur[s],
                        decode_output_tokens: acc.source_decode_out[s],
                        decode_duration_ms: acc.source_decode_dur[s],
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
                    }
                    if let Some(t) = r.ttft() {
                        if d > t && d - t >= r.output_tokens {
                            acc.decode_dur += d - t;
                            acc.decode_out += r.output_tokens;
                        }
                    }
                }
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
                    }
                    if let Some(t) = r.ttft() {
                        if d > t && d - t >= r.output_tokens {
                            acc.decode_dur += d - t;
                            acc.decode_out += r.output_tokens;
                        }
                    }
                }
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
    source_seen: [bool; 7],
    source_tokens: [i64; 7],
    source_cost: [f64; 7],
    source_speed_out: [i64; 7],
    source_speed_dur: [i64; 7],
    source_decode_out: [i64; 7],
    source_decode_dur: [i64; 7],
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
    source_seen: [bool; 7],
    source_tokens: [i64; 7],
    source_cost: [f64; 7],
    source_speed_out: [i64; 7],
    source_speed_dur: [i64; 7],
    source_decode_out: [i64; 7],
    source_decode_dur: [i64; 7],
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
    }

    fn into_token_cost(self) -> TokenCost {
        TokenCost {
            tokens: self.tokens,
            cost: self.cost,
            tokens_per_sec: weighted_tokens_per_sec(self.speed_out, Some(self.speed_dur)),
            decode_tokens_per_sec: weighted_tokens_per_sec(self.decode_out, Some(self.decode_dur)),
            speed_output_tokens: self.speed_out,
            speed_duration_ms: self.speed_dur,
            decode_output_tokens: self.decode_out,
            decode_duration_ms: self.decode_dur,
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
    by_source: [i64; 7],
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
        for s in 0..7 {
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
) -> Result<SessionTable, AppError> {
    let mut tbl = SessionTable::default();
    let sql = format!("SELECT id, parent_id, directory FROM {table}");
    let Ok(mut st) = conn.prepare(&sql) else {
        return Ok(tbl);
    };
    let mut rows_vec: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    let mut q = st.query([])?;
    while let Some(r) = q.next()? {
        rows_vec.push((r.get(0)?, r.get(1)?, r.get(2)?));
    }
    rows_vec.sort_by(|a, b| a.0.cmp(&b.0));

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
) -> Result<PartitionData, AppError> {
    let conn = open_index_ro(index_path)?;

    let (sess_table, mu_table, tu_table, prefix, has_call_count) = match part_id {
        PartId::ZcodeLive => (
            None,
            "zcode_live_model_usage",
            "zcode_live_tool_usage",
            "zc:",
            false,
        ),
        PartId::ZcodeHistory => (
            None,
            "zcode_history_model_usage",
            "zcode_history_tool_usage",
            "zc:",
            false,
        ),
        PartId::Codex => (
            Some("codex_session"),
            "codex_model_usage",
            "codex_tool_usage",
            "cx:",
            false,
        ),
        PartId::Dsh => (
            Some("dsh_session"),
            "dsh_model_usage",
            "dsh_tool_usage",
            "dsh:",
            false,
        ),
        PartId::Claude => (
            Some("claude_session"),
            "claude_model_usage",
            "claude_tool_usage",
            "cc:",
            false,
        ),
        PartId::Antigravity => (
            Some("antigravity_session"),
            "antigravity_model_usage",
            "antigravity_tool_usage",
            "ag:",
            false,
        ),
        PartId::Hermes => (
            Some("hermes_session"),
            "hermes_model_usage",
            "hermes_tool_usage",
            "hm:",
            true,
        ),
        PartId::Mimo => (
            Some("mimo_session"),
            "mimo_model_usage",
            "mimo_tool_usage",
            "mm:",
            false,
        ),
    };

    let owned_sessions;
    let sessions: &SessionTable = if let Some(stbl) = sess_table {
        owned_sessions = load_session_table(&conn, stbl, prefix)?;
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

    // 预插入空字符串作为 project 0（供孤儿行占位）
    proj_intern.insert(String::new(), 0);
    part.projects.push(String::new());

    let call_col = if has_call_count { "call_count" } else { "1" };
    // 仅 Claude 分区追踪每会话最新落库 started_at，用于 O(1) 筛出尾部未匹配的 claude_api_request
    let mut claude_max_mu_start: HashMap<String, i64> = HashMap::new();
    let mu_sql = format!(
        "SELECT session_id, model_id, provider_id, agent, status,
                started_at, duration_ms, time_to_first_token_ms,
                input_tokens, output_tokens, reasoning_tokens,
                cache_read_input_tokens, cache_creation_input_tokens,
                retry_count, cancelled_by_user, context_exceeded,
                error_type, error_code, error_message, {call_col}
         FROM {mu_table}"
    );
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
                part.in_flight.push(InFlightRow {
                    started_at,
                    raw_session_idx,
                    root_session_idx,
                    model_idx,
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

    // Claude 在途感知：线性扫描 claude_api_request（每会话只留最新一条），仅对晚于最新落库行的极少数候选校验 request_ref
    if part_id == PartId::Claude {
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
                part.in_flight.push(InFlightRow {
                    started_at,
                    raw_session_idx,
                    root_session_idx,
                    model_idx,
                    is_subagent,
                });
            }
        }
    }

    // 加载 tool_usage
    let mut tool_intern: HashMap<String, u16> = HashMap::new();
    let tu_sql = format!("SELECT tool_name, status, started_at, duration_ms FROM {tu_table}");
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

    // 反向索引 raw/root session idx -> 带前缀字符串（约数千项，供实时运行态秒级查表）
    part.raw_session_ids = vec![String::new(); sessions.raw_ids.len() + extra_raws.len()];
    for (k, &idx) in sessions.raw_ids.iter().chain(extra_raws.iter()) {
        if let Some(slot) = part.raw_session_ids.get_mut(idx as usize) {
            *slot = k.clone();
        }
    }
    part.root_session_ids = vec![String::new(); sessions.root_ids.len() + extra_roots.len()];
    for (k, &idx) in sessions.root_ids.iter().chain(extra_roots.iter()) {
        if let Some(slot) = part.root_session_ids.get_mut(idx as usize) {
            *slot = k.clone();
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

fn union_span_ms(spans: &mut [(i64, i64)]) -> i64 {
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
        engine.sync_partitions(&index_copy, versions).unwrap();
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
            is_subagent: false,
        });
        // 2) 陈旧僵死（已超 10min）-> 应过滤
        ag_part.in_flight.push(InFlightRow {
            started_at: now - 700_000,
            raw_session_idx: 11,
            root_session_idx: 11,
            model_idx: 0,
            is_subagent: false,
        });
        // 3) 已被同会话 99 更新请求推进覆盖 -> 应过滤
        ag_part.in_flight.push(InFlightRow {
            started_at: now - 120_000,
            raw_session_idx: 99,
            root_session_idx: 99,
            model_idx: 0,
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
        // 3 路子智能体并发吞吐必须汇总进主对话：约 3 × 100 = 300 tok/s
        assert!(root_a.live_tps > 260.0 && root_a.live_tps < 340.0, "got {}", root_a.live_tps);
        assert_eq!(root_a.subagent_tps.len(), 3);

        let root_g = live.sessions.iter().find(|s| s.root_session_id == "ag:root-grace").unwrap();
        assert!(root_g.is_grace);
        assert_eq!(root_g.live_tps, 0.0);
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
        engine.sync_partitions(&index_path, versions).unwrap();

        let now = crate::queries::now_ms();
        let range = Range::default(); // ALL TIME (441k rows!)
        let filters = RequestLogFilters::default();

        let t0 = std::time::Instant::now();
        let live = engine.query_live_sessions(SourceFilter::All, now);
        let t1 = std::time::Instant::now();
        let pre = engine.query_request_log_page_ids(
            &range,
            SourceFilter::All,
            &filters,
            &live,
            1,
            15,
            now,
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
            "ALL-TIME fast path: live={:?} page_ids={:?} open_idx={:?} fetch_15={:?} TOTAL={:?} | total_roots={} groups={} tools_steps={} active_threads={} (main={}, sub={})",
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
        );
        assert!(resp.total > 0);
        assert_eq!(resp.groups.len(), 15);
    }
}
