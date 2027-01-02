//! 任务栏实时 Token 速度 / 并发对话快照（供 Smooth 等外部任务栏组件读取）。
//!
//! 契约固定为配置目录下的 `live-state.json`（UTF-8 无 BOM、紧凑 JSON）：
//! `{"version":1,"sampledAt":1798822539000,"rate":512.3,"concurrency":2.0}`
//! - `version`：固定数字 `1`；
//! - `sampledAt`：Unix epoch 毫秒（UTC，样本写出时刻）；
//! - `rate`：实时 Token 速度（tok/s，非有限/负值归 0）；
//! - `concurrency`：实时正在跑的对话数（运行中主智能体 + 子智能体，全源原生对话去重计数，JSON 非负数字），
//!   不是窗口平均并行倍率（`TokenRate::live_concurrency`）。本模块刻意不提供从
//!   `TokenRate` 直接构造的方法，`from_metrics` 的并发参数只接受整数计数 `i64`。
//!
//! 写入采用「同目录临时文件 + rename 原子替换」，并由 `TaskbarMetricWriter` 的互斥锁串行化，
//! 保证外部读取方永远看到完整 JSON，且前端与后端不会并发踩踏同一个 `.tmp` 文件。

use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 输出文件名（固定，放在应用配置目录下）
pub const FILE_NAME: &str = "live-state.json";
/// 契约版本号
pub const VERSION: u32 = 1;
/// 默认快照写出节奏（约 2 秒）
pub const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(2);
/// 前台正常显示时，距上次成功写盘超过该时长仍未由前端更新，后端才兜底接管（Smooth 10s 过期前）
pub const FOREGROUND_FALLBACK_AFTER: Duration = Duration::from_millis(7_500);
/// 原子替换失败（目标被读方短时占用）时的重试次数与间隔
const RENAME_ATTEMPTS: u32 = 8;
const RENAME_RETRY_MS: u64 = 8;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskbarMetricSnapshot {
    pub version: u32,
    pub sampled_at: i64,
    pub rate: f64,
    pub concurrency: f64,
}

impl TaskbarMetricSnapshot {
    pub fn new(sampled_at: i64, rate: f64, concurrency: f64) -> Self {
        Self {
            version: VERSION,
            sampled_at,
            rate: sanitize_metric(rate),
            concurrency: sanitize_metric(concurrency),
        }
    }

    /// 由实时 Token 速度（tok/s）与当前并发活跃线程计数（整数个数）构造。
    /// 并发只接受计数，绝不接受窗口平均并行倍率。
    pub fn from_metrics(sampled_at: i64, rate: f64, active_threads: i64) -> Self {
        Self::new(sampled_at, rate, active_threads.max(0) as f64)
    }
}

/// 非有限值（NaN/Inf）与负值统一归 0.0，避免外部读取到非法 JSON 数字。
fn sanitize_metric(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

/// 当前 Unix epoch 毫秒（UTC）。
pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

struct WriterShared {
    enabled: bool,
    last_write: Option<Instant>,
    /// 成功写盘递增序号：供前台兜底逻辑精确判断「前端是否恢复写盘」，不受时钟精度影响。
    write_seq: u64,
}

/// 任务栏快照写盘器：开关、写盘节流、临时文件串行写入与唤醒通知集中在同一把锁下。
///
/// 严格保证：`set_enabled(false)` 返回之后，不会再有任何一次新的 `write_snapshot` 开始；
/// 关闭期间后台驱动线程在 Condvar 上无限期挂起（零定时唤醒、零磁盘 I/O），直到开关或窗口状态通知。
pub struct TaskbarMetricWriter {
    path: PathBuf,
    shared: Mutex<WriterShared>,
    wake: Condvar,
}

impl TaskbarMetricWriter {
    pub fn new(path: PathBuf, enabled: bool) -> Self {
        Self {
            path,
            shared: Mutex::new(WriterShared {
                enabled,
                // 以进程启动时刻为前台新鲜度基线：给前端首屏查询留足启动时间，避免启动瞬间双算
                last_write: Some(Instant::now()),
                write_seq: 0,
            }),
            wake: Condvar::new(),
        }
    }

    fn lock_shared(&self) -> MutexGuard<'_, WriterShared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_enabled(&self) -> bool {
        self.lock_shared().enabled
    }

    /// 开关即时生效并唤醒后台线程；从关到开时清空节流，允许下一周期立即写出首份快照。
    pub fn set_enabled(&self, enabled: bool) {
        let mut s = self.lock_shared();
        let changed = s.enabled != enabled;
        s.enabled = enabled;
        if enabled && changed {
            s.last_write = None;
        }
        drop(s);
        self.wake.notify_all();
    }

    /// 唤醒后台线程重新评估窗口状态（不改变开关）。
    pub fn notify(&self) {
        self.wake.notify_all();
    }

    /// 把看门狗新鲜度基线推到当前时刻（不实际写盘）：用于恢复前台时避免后端抢在前端补查前兜底。
    pub fn note_write_baseline_now(&self) {
        self.lock_shared().last_write = Some(Instant::now());
    }

    pub fn last_write_instant(&self) -> Option<Instant> {
        self.lock_shared().last_write
    }

    pub fn write_seq(&self) -> u64 {
        self.lock_shared().write_seq
    }

    /// 后台驱动线程等待：开关关闭时无限期挂起（无视超时），开启时最多等待 `timeout` 或被通知唤醒。
    pub fn wait_tick(&self, timeout: Duration) {
        let guard = self.lock_shared();
        if !guard.enabled {
            let _guard = self.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
            return;
        }
        let _ = self.wake.wait_timeout(guard, timeout);
    }

    /// 原子写出快照。`force=false` 时按 `min_interval` 节流；`force=true` 由调用方自控节奏。
    /// 两种模式都会在同一把锁内检查开关，开关关闭时绝不写盘。返回是否实际写盘成功。
    pub fn export(&self, rate: f64, concurrency: i64, min_interval: Duration, force: bool) -> bool {
        let mut s = self.lock_shared();
        if !s.enabled {
            return false;
        }
        let now = Instant::now();
        if !force {
            if let Some(prev) = s.last_write {
                if now.saturating_duration_since(prev) < min_interval {
                    return false;
                }
            }
        }
        let snap = TaskbarMetricSnapshot::from_metrics(now_epoch_ms(), rate, concurrency);
        let result = write_snapshot(&self.path, &snap);
        s.last_write = Some(Instant::now());
        match result {
            Ok(()) => {
                s.write_seq = s.write_seq.wrapping_add(1);
                true
            }
            Err(e) => {
                eprintln!("[taskbar-metric] write {} failed: {e}", self.path.display());
                false
            }
        }
    }
}

/// 前台正常显示时的断流兜底状态机：平时完全由前端 `get_live_state` 顺带写盘；
/// 只有前端超过 `FOREGROUND_FALLBACK_AFTER` 未写盘（遮挡节流、渲染异常、定时器停摆等）才接管，
/// 接管期间保持每 2 秒一次写出；一旦前端恢复写盘立即退出接管，不与前端重复计算。
#[derive(Debug, Default)]
pub struct ForegroundFallback {
    active: bool,
    seq_at_last_backend_write: u64,
    next_backend_due: Option<Instant>,
}

impl ForegroundFallback {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// 本次 tick 是否需要后端兜底写盘（调用方写完后须调用 `mark_backend_wrote`）。
    pub fn should_backend_write(&mut self, now: Instant, last_write: Option<Instant>, write_seq: u64) -> bool {
        if self.active {
            if write_seq != self.seq_at_last_backend_write {
                // 序号变化说明前端已恢复写出，立即交还前台并复位兜底状态（下次停写重新计时）
                self.reset();
                return false;
            }
            return self.next_backend_due.map_or(true, |due| now >= due);
        }
        match last_write {
            Some(last) => now.saturating_duration_since(last) >= FOREGROUND_FALLBACK_AFTER,
            None => true,
        }
    }

    pub fn mark_backend_wrote(&mut self, now: Instant, write_seq: u64) {
        self.active = true;
        self.seq_at_last_backend_write = write_seq;
        self.next_backend_due = Some(now + SNAPSHOT_INTERVAL);
    }
}

/// 原子写出快照：先写同目录临时文件并 flush，再 rename 覆盖目标。
/// Windows 上 `std::fs::rename` 走 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`，
/// 目标被读取方短时占用时做有限重试；失败只返回错误，由调用方静默降级。
pub fn write_snapshot(path: &Path, snapshot: &TaskbarMetricSnapshot) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string(snapshot)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(FILE_NAME)
    ));
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.flush()?;
    }
    let mut last_err = None;
    for attempt in 0..RENAME_ATTEMPTS {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < RENAME_ATTEMPTS {
                    std::thread::sleep(std::time::Duration::from_millis(RENAME_RETRY_MS));
                }
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::Other, "live-state rename failed")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "agents-dashboard-taskbar-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn read_value(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn serializes_contract_fields_with_exact_types_and_version_one() {
        let snap = TaskbarMetricSnapshot::from_metrics(1_798_822_539_000, 512.3, 2);
        let text = serde_json::to_string(&snap).unwrap();
        assert_eq!(
            text,
            r#"{"version":1,"sampledAt":1798822539000,"rate":512.3,"concurrency":2.0}"#
        );
        let v: Value = serde_json::from_str(&text).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 4, "契约只允许 version/sampledAt/rate/concurrency 四个字段");
        for key in ["version", "sampledAt", "rate", "concurrency"] {
            assert!(obj.contains_key(key), "缺少字段 {key}");
        }
        assert!(v["version"].is_u64());
        assert_eq!(v["version"].as_u64(), Some(1));
        assert!(v["sampledAt"].is_number() && v["sampledAt"].as_i64() == Some(1_798_822_539_000));
        assert!(v["rate"].is_f64());
        assert!((v["rate"].as_f64().unwrap() - 512.3).abs() < 1e-9);
        assert!(v["concurrency"].is_f64() || v["concurrency"].is_u64());
        assert!((v["concurrency"].as_f64().unwrap() - 2.0).abs() < 1e-9);
    }

    #[test]
    fn concurrency_is_current_thread_count_not_window_average_multiplier() {
        // 模拟「窗口历史负载使平均倍率为 0.6（非整数均值），但当前活跃线程是 3」与
        // 「历史窗口仍有负载（live_concurrency = 1.8），但当前活跃线程已归零」两种场景。
        let s1 = TaskbarMetricSnapshot::from_metrics(100, 640.0, 3);
        assert_eq!(s1.concurrency, 3.0);
        let s2 = TaskbarMetricSnapshot::from_metrics(200, 180.0, 0);
        assert_eq!(s2.concurrency, 0.0);
        assert_eq!(s2.rate, 180.0, "rate 不受当前并发归零影响");
        let s3 = TaskbarMetricSnapshot::from_metrics(300, 100.0, -5);
        assert_eq!(s3.concurrency, 0.0, "计数负值兜底为 0");
        // version 永远固定 1
        assert_eq!(s1.version, 1);
        assert_eq!(s2.version, 1);
    }

    #[test]
    fn sanitizes_non_finite_and_negative_values() {
        let snap = TaskbarMetricSnapshot::new(1, f64::NAN, -3.0);
        assert_eq!(snap.rate, 0.0);
        assert_eq!(snap.concurrency, 0.0);
        let snap = TaskbarMetricSnapshot::new(2, f64::INFINITY, f64::NEG_INFINITY);
        assert_eq!(snap.rate, 0.0);
        assert_eq!(snap.concurrency, 0.0);
        let snap = TaskbarMetricSnapshot::new(3, -0.0, 1.25);
        assert_eq!(snap.rate, 0.0);
        assert_eq!(snap.concurrency, 1.25);
    }

    #[test]
    fn atomic_write_replaces_existing_without_temp_or_bom() {
        let dir = temp_dir("atomic");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(FILE_NAME);

        let first = TaskbarMetricSnapshot::new(1_000, 12.5, 1.0);
        write_snapshot(&path, &first).unwrap();
        let second = TaskbarMetricSnapshot::new(3_000, 42.0, 2.0);
        write_snapshot(&path, &second).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(text, serde_json::to_string(&second).unwrap());
        assert!(!dir.join("live-state.json.tmp").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_disabled_never_writes_and_disable_takes_effect_strictly() {
        let dir = temp_dir("toggle");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(FILE_NAME);
        let writer = TaskbarMetricWriter::new(path.clone(), false);

        assert!(!writer.export(100.0, 2, Duration::ZERO, true));
        assert!(!path.exists(), "开关关闭时不得创建快照文件");

        writer.set_enabled(true);
        assert!(writer.export(100.0, 2, Duration::ZERO, false));
        let first = read_value(&path);
        assert_eq!(first["concurrency"].as_f64(), Some(2.0));

        // 节流窗口内普通导出被跳过，force 导出不节流
        assert!(!writer.export(200.0, 5, Duration::from_secs(2), false));
        assert_eq!(read_value(&path)["rate"].as_f64(), Some(100.0));
        assert!(writer.export(200.0, 5, Duration::from_secs(2), true));
        assert_eq!(read_value(&path)["concurrency"].as_f64(), Some(5.0));

        // 关闭后（即使 force=true）也绝不更新文件，文件保留最后一帧供外部 10 秒后判过期
        writer.set_enabled(false);
        let bytes_before = std::fs::read(&path).unwrap();
        assert!(!writer.export(999.0, 9, Duration::ZERO, true));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(std::fs::read(&path).unwrap(), bytes_before);

        // 再次开启立即恢复
        writer.set_enabled(true);
        assert!(writer.export(50.0, 1, Duration::from_secs(2), false));
        assert_eq!(read_value(&path)["rate"].as_f64(), Some(50.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_driver_thread_updates_sampled_at_without_frontend_and_stops_when_disabled() {
        // 模拟最小化/隐藏/托盘状态：前端 IPC 完全不触发，后端驱动循环独立推进 sampledAt；
        // 关闭开关后文件立即停止变化，重新打开后恢复。
        let dir = temp_dir("bg-loop");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(FILE_NAME);
        let writer = std::sync::Arc::new(TaskbarMetricWriter::new(path.clone(), true));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let handle = {
            let writer = std::sync::Arc::clone(&writer);
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                // 用 40ms 周期模拟 2s 节奏（验证调度与写盘器协同，无需拖慢测试数秒）
                let period = Duration::from_millis(40);
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let started = Instant::now();
                    if writer.is_enabled() {
                        writer.export(123.0, 2, period, true);
                    }
                    let elapsed = started.elapsed();
                    let wait = period.saturating_sub(elapsed).max(Duration::from_millis(5));
                    writer.wait_tick(wait);
                }
            })
        };

        std::thread::sleep(Duration::from_millis(180));
        let t1 = read_value(&path)["sampledAt"].as_i64().unwrap();
        std::thread::sleep(Duration::from_millis(180));
        let t2 = read_value(&path)["sampledAt"].as_i64().unwrap();
        assert!(t2 > t1, "无任何前端 IPC 时后端也必须持续推进 sampledAt: {t1} -> {t2}");
        assert!(t2 - t1 >= 80, "相邻两次读取之间应至少推进两个周期: {t1} -> {t2}");

        writer.set_enabled(false);
        std::thread::sleep(Duration::from_millis(60));
        let frozen = std::fs::read(&path).unwrap();
        std::thread::sleep(Duration::from_millis(180));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            frozen,
            "开关关闭后后台线程挂起，不得再写文件"
        );

        writer.set_enabled(true);
        std::thread::sleep(Duration::from_millis(120));
        assert!(read_value(&path)["sampledAt"].as_i64().unwrap() > t2);

        writer.set_enabled(false);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.notify();
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreground_fallback_only_runs_after_stall_and_hands_back_to_frontend() {
        let t0 = Instant::now();
        let mut fb = ForegroundFallback::default();
        // 前端按 2s/5s 节奏写盘：7.5s 内绝不触发兜底
        assert!(!fb.should_backend_write(t0 + Duration::from_secs(5), Some(t0), 1));
        assert!(!fb.should_backend_write(t0 + Duration::from_millis(7_499), Some(t0), 1));
        // 超过 7.5s 未写 → 接管；接管后按 2s 节奏持续兜底
        assert!(fb.should_backend_write(t0 + Duration::from_millis(7_500), Some(t0), 1));
        fb.mark_backend_wrote(t0 + Duration::from_millis(7_500), 2);
        assert!(!fb.should_backend_write(t0 + Duration::from_secs(8), Some(t0 + Duration::from_millis(7_500)), 2));
        assert!(fb.should_backend_write(t0 + Duration::from_millis(9_500), Some(t0 + Duration::from_millis(7_500)), 2));
        fb.mark_backend_wrote(t0 + Duration::from_millis(9_500), 3);
        assert!(fb.should_backend_write(t0 + Duration::from_secs(12), Some(t0 + Duration::from_millis(9_500)), 3));
        // 前端恢复写盘（write_seq 变化）→ 立即退出兜底并复位
        assert!(!fb.should_backend_write(t0 + Duration::from_secs(11), Some(t0 + Duration::from_secs(10)), 4));
        // 交还后前端按 5s 空闲节奏写盘 → 仍不触发兜底；再次断流超过 7.5s → 重新接管
        assert!(!fb.should_backend_write(t0 + Duration::from_secs(15), Some(t0 + Duration::from_secs(10)), 4));
        assert!(!fb.should_backend_write(t0 + Duration::from_millis(17_499), Some(t0 + Duration::from_secs(10)), 4));
        assert!(fb.should_backend_write(t0 + Duration::from_millis(17_500), Some(t0 + Duration::from_secs(10)), 4));
        fb.mark_backend_wrote(t0 + Duration::from_millis(17_500), 5);
        fb.reset();
        assert!(!fb.should_backend_write(t0 + Duration::from_secs(18), Some(t0 + Duration::from_secs(18)), 6));
    }
}
