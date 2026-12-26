//! DSH 实时流式到达吞吐追踪器（纯运行期内存、零后台线程、零写盘）。
//!
//! 背景：DSH headless / v0 日志在模型请求进行中就会逐帧实时写入 `text-chunks` /
//! `reasoning-chunks` / `tool-call-chunks`（顶层 `time0` + `data.dt` 间隔 + `data.texts` / `data.args`），
//! 而索引器 `dsh_model_usage` 要等 `assistant/message` 落盘才有最终 `outputTokens`。
//!
//! 本模块直接对近期活跃会话日志做「按完整 zstd 帧边界」的增量尾部读取：
//! - 用真实到达时间戳把输出归集到 500ms 时间桶，不等首字 / 已静默的请求不会被虚记满速；
//! - 在途期间用近期已完成步骤的 `ΣoutputTokens / Σ字符数` 系数折算桶 token；
//! - 一旦收到 `assistant/message` 的真实 `usage.outputTokens`，按同一批桶的字符占比精确重摊替换，
//!   落库前后无缝衔接、绝不重复计数，且桶总和严格等于官方 `outputTokens`。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

/// 帧头魔数（zstd magic number 0xFD2FB528 的小端字节序）
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// 时间桶宽度（毫秒）
pub const BUCKET_MS: i64 = 500;
/// 内存保留窗口（15 分钟，覆盖最大 300s 实时采样窗 + 充足余量）
const RETENTION_MS: i64 = 15 * 60 * 1000;
/// 单次增量同步节流间隔（毫秒）：轻量心跳 2s 一次必然放行，多命令并发触发时合并重复读取
const MIN_SYNC_INTERVAL_MS: i64 = 1_000;
/// 标定样本上限与最少样本数
const MAX_CALIB_SAMPLES: usize = 500;
const MIN_CALIB_SAMPLES: usize = 5;
/// 标定系数兜底（实测 deepseek-v4.1-flash 混合工具调用 outputTokens/字符数 中位约 0.37）
const DEFAULT_CALIB_RATIO: f64 = 0.37;

/// 快照中的单个模型步骤：桶值已折算为 token，可直接按时间区间求和。
#[derive(Clone, Debug)]
pub struct DshStreamStepSnap {
    /// `dsh_model_usage.session_id`（不带 `dsh:` 前缀）
    pub session_id: String,
    /// 与 `dsh_model_usage.started_at` 同源（`step/start` 或首个兜底事件时间）
    pub start_ms: i64,
    /// 模型流式结束时刻（`assistant/message` 或异常收口时间）；在途未结束为 None（调用方用 `now`）
    pub end_ms: Option<i64>,
    /// 是否仍在途（尚未收到 `assistant/message` 且未异常终止）
    pub is_open: bool,
    /// 按到达时间排序的 `(bucket_start_ms, tokens)`，桶宽 `BUCKET_MS`
    pub buckets: Vec<(i64, f64)>,
}

/// 供 `AnalyticsEngine` 只读消费的不可变快照（Arc 共享，注入零深拷贝）。
#[derive(Debug)]
pub struct DshStreamSnapshot {
    #[allow(dead_code)]
    pub sampled_at: i64,
    /// 当前在途字符→token 标定系数（`ΣoutputTokens / Σ字符数`，诊断与测试可读）
    #[allow(dead_code)]
    pub calib_ratio: f64,
    pub steps: Vec<DshStreamStepSnap>,
}

struct LiveStep {
    session_id: String,
    start_ms: i64,
    message_time: Option<i64>,
    terminal_time: Option<i64>,
    real_output: Option<i64>,
    total_chars: u64,
    chars_buckets: BTreeMap<i64, u64>,
    last_event_ms: i64,
}

impl LiveStep {
    fn new(session_id: String, _turn: i64, _step: i64, start_ms: i64) -> Self {
        Self {
            session_id,
            start_ms,
            message_time: None,
            terminal_time: None,
            real_output: None,
            total_chars: 0,
            chars_buckets: BTreeMap::new(),
            last_event_ms: start_ms,
        }
    }

    fn is_open(&self) -> bool {
        self.message_time.is_none() && self.terminal_time.is_none()
    }

    fn end_or_none(&self) -> Option<i64> {
        self.message_time.or(self.terminal_time)
    }

    fn last_activity_ms(&self) -> i64 {
        self.end_or_none().unwrap_or(self.last_event_ms).max(self.start_ms)
    }

    fn add_chars(&mut self, t_ms: i64, chars: u64) {
        if t_ms <= 0 || chars == 0 {
            return;
        }
        let b = (t_ms.div_euclid(BUCKET_MS)) * BUCKET_MS;
        *self.chars_buckets.entry(b).or_insert(0) += chars;
        self.total_chars += chars;
        if t_ms > self.last_event_ms {
            self.last_event_ms = t_ms;
        }
    }
}

struct FileCursor {
    offset: u64,
    last_seen_ms: i64,
    /// 该文件归属的主 session_id（用于文件截断时清理旧 step）
    session_id: Option<String>,
}

pub struct DshLiveStreamTracker {
    steps: HashMap<(String, i64, i64), LiveStep>,
    cursors: HashMap<PathBuf, FileCursor>,
    calib_samples: VecDeque<(i64, i64, u64)>, // (finished_ms, output_tokens, chars)
    last_sync_ms: i64,
    last_snapshot: Option<Arc<DshStreamSnapshot>>,
}

impl Default for DshLiveStreamTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DshLiveStreamTracker {
    pub fn new() -> Self {
        Self {
            steps: HashMap::new(),
            cursors: HashMap::new(),
            calib_samples: VecDeque::new(),
            last_sync_ms: 0,
            last_snapshot: None,
        }
    }

    pub fn calib_ratio(&self) -> f64 {
        if self.calib_samples.len() >= MIN_CALIB_SAMPLES {
            let mut out = 0i64;
            let mut ch = 0u64;
            for &(_, o, c) in &self.calib_samples {
                out += o;
                ch += c;
            }
            if ch > 0 && out > 0 {
                return out as f64 / ch as f64;
            }
        }
        DEFAULT_CALIB_RATIO
    }

    /// 按需增量同步：从索引库找近 15 分钟活跃 session 的日志路径，只读文件完整帧新增部分。
    /// 同一进程内无后台线程；`now_ms` 回拨（测试/时钟调整）时自动强制重同步。
    pub fn sync(&mut self, index_path: &Path, now_ms: i64, force: bool) -> Arc<DshStreamSnapshot> {
        if !force
            && now_ms >= self.last_sync_ms
            && now_ms - self.last_sync_ms < MIN_SYNC_INTERVAL_MS
        {
            if let Some(s) = &self.last_snapshot {
                return Arc::clone(s);
            }
        }
        self.last_sync_ms = now_ms;

        let files = self.query_active_files(index_path, now_ms);
        let mut active_paths = Vec::with_capacity(files.len());
        for (fallback_sid, path) in &files {
            active_paths.push(path.clone());
            self.read_file_incremental(path, fallback_sid, now_ms);
        }
        let active_set: std::collections::HashSet<&PathBuf> = active_paths.iter().collect();

        // 过期 step 清理：最后活跃时刻早于保留窗口起点
        let cutoff = now_ms - RETENTION_MS;
        self.steps.retain(|_, s| s.last_activity_ms() >= cutoff);
        // 不再活跃文件的游标清理（若其 step 已全部过期）
        self.cursors.retain(|p, c| {
            active_set.contains(p) || (now_ms - c.last_seen_ms < RETENTION_MS)
        });
        while self.calib_samples.len() > MAX_CALIB_SAMPLES {
            self.calib_samples.pop_front();
        }
        self.calib_samples.retain(|(fin, _, _)| *fin >= cutoff);

        let k = self.calib_ratio();
        let mut snap_steps: Vec<DshStreamStepSnap> = Vec::with_capacity(self.steps.len());
        for s in self.steps.values() {
            if s.start_ms >= now_ms {
                continue;
            }
            // 与 compute_token_rate 一致的 10 分钟防僵死上限：异常未收口在途不计入当前吞吐
            if s.is_open() && now_ms - s.start_ms > 600_000 {
                continue;
            }
            let total_chars = s.total_chars;
            let scale = match (s.real_output, total_chars) {
                (Some(ro), tc) if tc > 0 && ro >= 0 => ro as f64 / tc as f64,
                _ => k,
            };
            let mut buckets: Vec<(i64, f64)> = Vec::with_capacity(s.chars_buckets.len());
            for (&b, &c) in &s.chars_buckets {
                if c > 0 {
                    buckets.push((b, c as f64 * scale));
                }
            }
            snap_steps.push(DshStreamStepSnap {
                session_id: s.session_id.clone(),
                start_ms: s.start_ms,
                end_ms: s.end_or_none(),
                is_open: s.is_open(),
                buckets,
            });
        }
        snap_steps.sort_by_key(|s| (s.start_ms, s.session_id.clone()));

        let snap = Arc::new(DshStreamSnapshot {
            sampled_at: now_ms,
            calib_ratio: k,
            steps: snap_steps,
        });
        self.last_snapshot = Some(Arc::clone(&snap));
        snap
    }

    fn query_active_files(
        &self,
        index_path: &Path,
        now_ms: i64,
    ) -> Vec<(Option<String>, PathBuf)> {
        let mut out: Vec<(Option<String>, PathBuf)> = Vec::new();
        let conn = match Connection::open_with_flags(
            index_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(c) => c,
            Err(_) => return out,
        };
        let _ = conn.execute_batch("PRAGMA busy_timeout=500;");
        let since = now_ms - RETENTION_MS;
        let mut sids: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Ok(mut st) = conn.prepare(
            "SELECT DISTINCT session_id FROM dsh_model_usage WHERE started_at >= ?1",
        ) {
            if let Ok(rows) = st.query_map(rusqlite::params![since], |r| r.get::<_, String>(0)) {
                for sid in rows.flatten() {
                    sids.insert(sid);
                }
            }
        }
        if sids.is_empty() {
            return out;
        }
        // 从 dsh_files 取已索引文件路径；未入 dsh_files 的新会话由下方兜底按 session 目录推导
        if let Ok(mut st) = conn.prepare(
            "SELECT session_id, path FROM dsh_files \
             WHERE session_id IS NOT NULL AND path IS NOT NULL \
               AND session_id IN (SELECT DISTINCT session_id FROM dsh_model_usage WHERE started_at >= ?1)",
        ) {
            if let Ok(rows) = st.query_map(rusqlite::params![since], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for row in rows.flatten() {
                    if sids.contains(&row.0) {
                        out.push((Some(row.0), PathBuf::from(row.1)));
                    }
                }
            }
        }
        // 索引器 250ms 预算下排在后面的高并发新会话可能尚未写入 dsh_files：
        // 通过 sessions roots 的目录名 `session-<sid>` 直接兜底定位，不依赖索引器完成速度。
        let found_sids: std::collections::HashSet<String> = out
            .iter()
            .filter_map(|(s, _)| s.clone())
            .collect();
        let missing: Vec<&String> = sids.difference(&found_sids).collect();
        if !missing.is_empty() {
            let roots = crate::dsh::default_sessions_roots();
            for root in &roots {
                if let Ok(projects) = fs::read_dir(root) {
                    for project in projects.flatten() {
                        let pdir = project.path();
                        if !pdir.is_dir() {
                            continue;
                        }
                        if let Ok(sess_dirs) = fs::read_dir(&pdir) {
                            for sd in sess_dirs.flatten() {
                                let name = sd.file_name().to_string_lossy().to_string();
                                let bare = name.strip_prefix("session-").unwrap_or(&name);
                                if missing.iter().any(|m| m.as_str() == bare) && sd.path().is_dir() {
                                    for fname in ["session.v4.jsonl.zstd", "session.jsonl.zstd"] {
                                        let fp = sd.path().join(fname);
                                        if fp.is_file() {
                                            out.push((Some(bare.to_string()), fp));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn read_file_incremental(&mut self, path: &Path, fallback_sid: &Option<String>, now_ms: i64) {
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(_) => return,
        };
        let size = meta.len();
        let known_offset = self
            .cursors
            .get(path)
            .map(|c| c.offset)
            .unwrap_or(0);
        // 文件被截断或重写：清空该游标并从头重建
        let start_offset = if size < known_offset { 0 } else { known_offset };
        if start_offset == 0 && known_offset > 0 {
            if let Some(old_sid) = self.cursors.get(path).and_then(|c| c.session_id.clone()) {
                self.steps.retain(|(sid, _, _), _| sid != &old_sid);
            }
        }
        if size == start_offset {
            if let Some(c) = self.cursors.get_mut(path) {
                c.last_seen_ms = now_ms;
            }
            return;
        }
        let mut f = match fs::File::open(path) {
            Ok(f) => f,
            Err(_) => return,
        };
        if f.seek(SeekFrom::Start(start_offset)).is_err() {
            return;
        }
        let mut buf = Vec::with_capacity((size - start_offset) as usize);
        if f.read_to_end(&mut buf).is_err() || buf.is_empty() {
            return;
        }

        let fallback_owned = fallback_sid.clone();
        // 在内存中按 (turn, step) 聚合本批新事件，最后并入 self.steps
        let mut local: HashMap<(i64, i64), LocalDelta> = HashMap::new();
        let mut file_sid: Option<String> = None;

        let confirmed_end = Self::parse_complete_frames(&buf, |line: &[u8]| {
            Self::handle_line(line, &mut file_sid, &mut local);
        });
        let new_offset = start_offset + confirmed_end as u64;
        if confirmed_end == 0 && start_offset > 0 {
            // 防御：若游标已不在帧边界且完全无法解码，回退全量重读一次
            let entry = self.cursors.entry(path.to_path_buf()).or_insert(FileCursor {
                offset: 0,
                last_seen_ms: now_ms,
                session_id: fallback_owned.clone(),
            });
            entry.offset = 0;
            return;
        }

        let resolved_sid = file_sid
            .clone()
            .or_else(|| fallback_owned.clone())
            .unwrap_or_default();
        if resolved_sid.is_empty() {
            // 尚无 session 行可识别 id，不推进游标（下次重读）
            return;
        }

        for ((turn, step), delta) in local {
            let key = (resolved_sid.clone(), turn, step);
            let init_start = if delta.start_ms > 0 { delta.start_ms } else { delta.last_event_ms.max(delta.first_event_ms) };
            let st = self.steps.entry(key).or_insert_with(|| {
                LiveStep::new(resolved_sid.clone(), turn, step, init_start)
            });
            // 若本地 step/start 时间比兜底创建时间更早（同文件内先解析到 chunk 后遇到异常顺序），对齐最早 start
            if delta.has_step_start && delta.start_ms > 0 && delta.start_ms < st.start_ms {
                // 正常 step/start 在 chunk 前，这里仅防御异常文件
                st.start_ms = delta.start_ms;
            }
            for &(t, c) in &delta.char_events {
                st.add_chars(t, c);
            }
            if delta.message_time.is_some() {
                let mt = delta.message_time;
                if st.message_time.is_none() {
                    st.message_time = mt;
                    if let Some(ro) = delta.real_output {
                        st.real_output = Some(ro);
                        if ro > 0 && st.total_chars > 0 {
                            let fin = mt.unwrap_or(now_ms);
                            self.calib_samples.push_back((fin, ro, st.total_chars));
                        }
                    }
                }
            }
            if delta.terminal_time.is_some() && st.terminal_time.is_none() {
                st.terminal_time = delta.terminal_time;
            }
            if st.last_event_ms < delta.last_event_ms {
                st.last_event_ms = delta.last_event_ms;
            }
        }

        let entry = self.cursors.entry(path.to_path_buf()).or_insert(FileCursor {
            offset: new_offset,
            last_seen_ms: now_ms,
            session_id: Some(resolved_sid.clone()),
        });
        entry.offset = new_offset;
        entry.last_seen_ms = now_ms;
        if entry.session_id.is_none() {
            entry.session_id = Some(resolved_sid);
        }
    }

    /// 从 `buf` 开头解析尽可能多的「完整 zstd 帧」，返回已确认的完整字节数。
    /// 自动容忍帧间假魔数（数据区碰巧出现 magic 时解压会失败，继续尝试下一个候选边界）以及尾部未写完的半帧。
    fn parse_complete_frames(buf: &[u8], mut on_line: impl FnMut(&[u8])) -> usize {
        let mut magic_positions = Vec::new();
        let mut i = 0usize;
        while i + 4 <= buf.len() {
            if buf[i] == ZSTD_MAGIC[0]
                && buf[i + 1] == ZSTD_MAGIC[1]
                && buf[i + 2] == ZSTD_MAGIC[2]
                && buf[i + 3] == ZSTD_MAGIC[3]
            {
                magic_positions.push(i);
            }
            i += 1;
        }
        if magic_positions.first().copied() != Some(0) {
            return 0;
        }

        let mut pos = 0usize;
        loop {
            let mut matched: Option<(usize, Vec<u8>)> = None;
            let start_idx = magic_positions.partition_point(|&m| m <= pos);
            for &end in &magic_positions[start_idx..] {
                if let Ok(bytes) = zstd::stream::decode_all(&buf[pos..end]) {
                    matched = Some((end, bytes));
                    break;
                }
            }
            if matched.is_none() && buf.len() > pos {
                if let Ok(bytes) = zstd::stream::decode_all(&buf[pos..buf.len()]) {
                    matched = Some((buf.len(), bytes));
                }
            }
            match matched {
                Some((end, decoded)) => {
                    for line in decoded.split(|&b| b == b'\n') {
                        if !line.is_empty() {
                            on_line(line);
                        }
                    }
                    if end == buf.len() {
                        return end;
                    }
                    pos = end;
                }
                None => return pos,
            }
        }
    }

    fn handle_line(
        line: &[u8],
        file_sid: &mut Option<String>,
        local: &mut HashMap<(i64, i64), LocalDelta>,
    ) {
        if line.is_empty() {
            return;
        }
        // 快速过滤无关大 JSON 行（tool/result、user/message、metadata 等），避免首次全量加载做无效 Value 解析
        let has_relevant = contains_bytes(line, b"\"assistant/chunk\"")
            || contains_bytes(line, b"\"assistant/message\"")
            || contains_bytes(line, b"\"step/start\"")
            || contains_bytes(line, b"-chunks\"")
            || contains_bytes(line, b"\"type\":\"session\"");
        if !has_relevant {
            return;
        }
        let line = match std::str::from_utf8(line) {
            Ok(s) => s.trim(),
            Err(_) => return,
        };
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => return,
        };
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        let data = v.get("data");
        if kind == "session" {
            if let Some(id) = v.get("id").and_then(Value::as_str) {
                let bare = id.strip_prefix("session-").unwrap_or(id).to_string();
                *file_sid = Some(bare);
            }
            return;
        }
        let time = v.get("time").and_then(Value::as_i64).unwrap_or(0);
        let turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64);
        let step = data.and_then(|d| d.get("step")).and_then(Value::as_i64);
        let (Some(turn), Some(step)) = (turn, step) else {
            return;
        };

        match kind {
            "step/start" => {
                let e = local.entry((turn, step)).or_insert_with(|| LocalDelta { first_event_ms: time, ..Default::default() });
                if !e.has_step_start {
                    e.has_step_start = true;
                    e.start_ms = time;
                }
                e.last_event_ms = e.last_event_ms.max(time);
            }
            "assistant/message" => {
                let e = local.entry((turn, step)).or_insert_with(|| LocalDelta { first_event_ms: time, ..Default::default() });
                if !e.has_step_start && e.start_ms == 0 {
                    e.start_ms = time;
                }
                if e.message_time.is_none() {
                    e.message_time = Some(time);
                    if let Some(u) = data.and_then(|d| d.get("usage")) {
                        if let Some(out) = u.get("outputTokens").and_then(Value::as_i64) {
                            e.real_output = Some(out);
                        }
                    }
                }
                e.last_event_ms = e.last_event_ms.max(time);
            }
            "text-chunks" | "reasoning-chunks" | "tool-call-chunks" => {
                let Some(t0) = v.get("time0").and_then(Value::as_i64) else {
                    return;
                };
                let arr = if kind == "tool-call-chunks" {
                    data.and_then(|d| d.get("args")).and_then(Value::as_array)
                } else {
                    data.and_then(|d| d.get("texts")).and_then(Value::as_array)
                };
                let Some(arr) = arr else { return };
                let dt = data.and_then(|d| d.get("dt")).and_then(Value::as_array);
                let e = local.entry((turn, step)).or_insert_with(|| LocalDelta { first_event_ms: time, ..Default::default() });
                if e.start_ms == 0 {
                    e.start_ms = t0;
                }
                let mut cur = t0;
                for (idx, item) in arr.iter().enumerate() {
                    if idx > 0 {
                        if let Some(d) = &dt {
                            if let Some(delta) = d.get(idx - 1).and_then(Value::as_i64) {
                                cur += delta;
                            }
                        }
                    }
                    let chars = item.as_str().map(|s| s.chars().count() as u64).unwrap_or(0);
                    if chars > 0 {
                        e.char_events.push((cur, chars));
                        e.last_event_ms = e.last_event_ms.max(cur);
                    }
                }
            }
            "assistant/chunk" => {
                let Some(ch) = data.and_then(|d| d.get("chunk")) else {
                    return;
                };
                let ct = ch.get("type").and_then(Value::as_str).unwrap_or("");
                let txt = match ct {
                    "text-delta" | "reasoning-delta" => ch.get("text").and_then(Value::as_str),
                    "tool-call-delta" => ch
                        .get("argumentsDelta")
                        .or_else(|| ch.get("args"))
                        .and_then(Value::as_str),
                    _ => None,
                };
                if let Some(txt) = txt {
                    let chars = txt.chars().count() as u64;
                    if chars > 0 {
                        let e = local.entry((turn, step)).or_insert_with(|| LocalDelta { first_event_ms: time, ..Default::default() });
                        if e.start_ms == 0 {
                            e.start_ms = time;
                        }
                        e.char_events.push((time, chars));
                        e.last_event_ms = e.last_event_ms.max(time);
                    }
                }
            }
            _ => {}
        }
    }
}

#[inline]
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[derive(Default)]
struct LocalDelta {
    has_step_start: bool,
    start_ms: i64,
    first_event_ms: i64,
    message_time: Option<i64>,
    terminal_time: Option<i64>,
    real_output: Option<i64>,
    char_events: Vec<(i64, u64)>,
    last_event_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_incremental_keeps_half_frame_for_next_pass() {
        let line1 = br#"{"type":"session","id":"session-abc","time":1000}"#;
        let line2 = br#"{"type":"step/start","data":{"turn":1,"step":1},"time":1010}"#;
        let f1 = zstd::stream::encode_all(&line1[..], 3).unwrap();
        let f2 = zstd::stream::encode_all(&line2[..], 3).unwrap();
        let mut full = Vec::new();
        full.extend_from_slice(&f1);
        full.extend_from_slice(&f2);

        // 第一遍只给完整第 1 帧 + 第 2 帧的一半
        let half_len = f1.len() + f2.len() / 2;
        let mut lines = Vec::new();
        let confirmed = DshLiveStreamTracker::parse_complete_frames(&full[..half_len], |l| {
            lines.push(l.to_vec())
        });
        assert_eq!(confirmed, f1.len(), "半帧不得计入已确认偏移");
        assert_eq!(lines.len(), 1);

        // 第二遍从确认偏移读完整第 2 帧，正常解析且不重复第 1 帧
        let mut lines2 = Vec::new();
        let confirmed2 = DshLiveStreamTracker::parse_complete_frames(
            &full[confirmed..],
            |l| lines2.push(l.to_vec()),
        );
        assert_eq!(confirmed + confirmed2, full.len());
        assert_eq!(lines2.len(), 1);
    }

    #[test]
    fn inflight_estimated_then_closed_exact_bucket_sum() {
        let mut steps: HashMap<(i64, i64), LiveStep> = HashMap::new();
        let st = steps.entry((1, 1)).or_insert_with(|| LiveStep::new("s".into(), 1, 1, 10_000));
        st.add_chars(10_600, 100);
        st.add_chars(10_900, 100);
        // 在途按 k=0.37 折算
        let k = DEFAULT_CALIB_RATIO;
        assert!((st.total_chars as f64 * k - 74.0).abs() < 1e-6);

        // 落库真实 output=200，按桶字符占比重摊后总和精确等于 200
        st.message_time = Some(11_000);
        st.real_output = Some(200);
        let scale = 200.0 / st.total_chars as f64;
        let sum: f64 = st.chars_buckets.values().map(|&c| c as f64 * scale).sum();
        assert!((sum - 200.0).abs() < 1e-6);
        assert!(!st.is_open());
        assert_eq!(st.end_or_none(), Some(11_000));
    }
}
