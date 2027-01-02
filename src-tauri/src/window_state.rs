//! 主窗口位置与尺寸记忆：把上次放置/关闭时的窗口几何信息落盘到配置目录
//! `window-placement.json`（与 `ui-prefs.json` 独立，避免前端整文件保存覆盖）。
//!
//! 关键约束：
//! - 坐标与尺寸统一采用物理像素（`outer_position` + `inner_size`），跨多屏不同 DPI 不漂移；
//! - 最小化状态（Windows 下坐标为 -32000）绝不覆写已保存位置；
//! - 最大化状态仅置 `maximized = true`，保留上一次正常窗口的 `x/y/width/height`，取消最大化可回到原位；
//! - 恢复前校验窗口标题栏是否与任意在线显示器有足够重叠，副屏拔除/分辨率缩小后自动回退到默认居中；
//! - 拖拽过程做 400ms 单次防抖写盘，静止后零后台线程、退出零残留。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{PhysicalPosition, PhysicalSize, Window};

const FILE_NAME: &str = "window-placement.json";
const DEBOUNCE: Duration = Duration::from_millis(400);
/// 与 tauri.conf.json 中的 minWidth / minHeight 保持一致（逻辑像素）
const MIN_LOGICAL_W: f64 = 960.0;
const MIN_LOGICAL_H: f64 = 640.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPlacement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_milli: u32,
}

impl MonitorRect {
    fn right(&self) -> i64 {
        self.x as i64 + self.width as i64
    }

    fn bottom(&self) -> i64 {
        self.y as i64 + self.height as i64
    }
}

/// 查找与窗口标题栏区域重叠最大的显示器。
///
/// 判定标准（允许 Windows 10/11 贴边时因不可见阴影边框导致的 -8px 轻微越界）：
/// - 标题栏（顶部 48px）与显示器水平重叠 ≥ 100px、垂直重叠 ≥ 24px；
/// - 窗口顶边不高于该显示器顶边超过 24px（防止标题栏跑到屏幕上方拖不回来）。
pub fn find_target_monitor(
    p: &WindowPlacement,
    monitors: &[MonitorRect],
) -> Option<MonitorRect> {
    if p.width < 200 || p.height < 200 {
        return None;
    }
    let wx0 = p.x as i64;
    let wx1 = wx0 + p.width as i64;
    let wy0 = p.y as i64;
    let title_h = (p.height as i64).min(48);
    let wy1 = wy0 + title_h;

    let mut best: Option<(i64, MonitorRect)> = None;
    for &m in monitors {
        if wy0 < m.y as i64 - 24 {
            continue;
        }
        let overlap_w = wx1.min(m.right()) - wx0.max(m.x as i64);
        let overlap_h = wy1.min(m.bottom()) - wy0.max(m.y as i64);
        if overlap_w >= 100 && overlap_h >= 24 {
            let area = overlap_w * overlap_h;
            if best.map_or(true, |(best_area, _)| area > best_area) {
                best = Some((area, m));
            }
        }
    }
    best.map(|(_, m)| m)
}

/// 将恢复尺寸钳制在「最小可用尺寸 ~ 目标显示器尺寸」内，防损坏配置或分辨率变小导致异常窗口。
pub fn clamp_size_for_monitor(p: &WindowPlacement, m: &MonitorRect) -> (u32, u32) {
    let scale = (m.scale_milli as f64 / 1000.0).max(0.5);
    let min_w = ((MIN_LOGICAL_W * scale).round() as u32).min(m.width);
    let min_h = ((MIN_LOGICAL_H * scale).round() as u32).min(m.height);
    let w = p.width.clamp(min_w.max(200), m.width.max(200));
    let h = p.height.clamp(min_h.max(200), m.height.max(200));
    (w, h)
}

#[derive(Default)]
struct InnerState {
    /// 内存中最新的有效窗口几何；最大化时仅改 `maximized`，保留正常态坐标尺寸
    current: Option<WindowPlacement>,
    /// 最近一次已落盘的内容，用于跳过无变化写入
    flushed: Option<WindowPlacement>,
    /// 最近一次被标记为待落盘的时刻；防抖线程据此决定是否继续等待
    last_dirty: Option<Instant>,
    /// 当前是否已存在一个待落盘防抖线程（任意时刻最多 1 个，写完即退出）
    flush_scheduled: bool,
}

pub struct WindowStateManager {
    path: PathBuf,
    restored: AtomicBool,
    state: Mutex<InnerState>,
}

impl WindowStateManager {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            path: config_dir.join(FILE_NAME),
            restored: AtomicBool::new(false),
            state: Mutex::new(InnerState::default()),
        }
    }

    pub fn load_from_disk(&self) -> Option<WindowPlacement> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        let p: WindowPlacement = serde_json::from_str(&text).ok()?;
        if p.width < 200 || p.height < 200 {
            return None;
        }
        Some(p)
    }

    /// 启动阶段恢复主窗口到上次位置与尺寸，随后再显示窗口（消除先在默认位置闪现再跳动）。
    /// 无论是否命中记忆配置，最终都会显示窗口并开启后续变动追踪。
    pub fn restore_and_show(&self, window: &Window) {
        let mut should_maximize = false;
        if let Some(saved) = self.load_from_disk() {
            let monitors = collect_monitors(window);
            if let Some(target) = find_target_monitor(&saved, &monitors) {
                let (w, h) = clamp_size_for_monitor(&saved, &target);
                let restored_placement = WindowPlacement {
                    x: saved.x,
                    y: saved.y,
                    width: w,
                    height: h,
                    maximized: saved.maximized,
                };
                // 先定位再设尺寸，跨不同 DPI 显示器时先进入目标屏再套用物理尺寸，最后再补一次位置防系统 DPI 补偿偏移
                let _ = window.set_position(PhysicalPosition::new(restored_placement.x, restored_placement.y));
                let _ = window.set_size(PhysicalSize::new(restored_placement.width, restored_placement.height));
                let _ = window.set_position(PhysicalPosition::new(restored_placement.x, restored_placement.y));
                should_maximize = restored_placement.maximized;
                if let Ok(mut guard) = self.state.lock() {
                    guard.current = Some(restored_placement);
                    guard.flushed = Some(saved);
                }
            }
        }
        let _ = window.show();
        if should_maximize {
            let _ = window.maximize();
        }
        let _ = window.set_focus();
        self.restored.store(true, Ordering::Release);
    }

    /// 托盘或单实例唤出窗口时调用：
    /// 若进程以 `--autostart` 静默启动尚未做过首帧定位，则先按记忆坐标恢复再显示；
    /// 已恢复过的正常场景只做解除最小化、显示与聚焦。
    pub fn ensure_restored_and_show(&self, window: &Window) {
        if !self.restored.load(Ordering::Acquire) {
            self.restore_and_show(window);
        } else {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
    }

    /// 响应窗口移动或缩放事件：更新内存态并触发 400ms 单次防抖写盘。
    pub fn on_moved_or_resized(self: &Arc<Self>, window: &Window) {
        if !self.restored.load(Ordering::Acquire) {
            return;
        }
        if !self.capture_into_memory(window) {
            return;
        }
        self.schedule_debounced_flush();
    }

    /// 隐藏到托盘或显式退出前调用：先同步采集可见窗口状态，再立即落盘。
    /// 若窗口当前已隐藏或最小化，则保留内存中最后一次有效状态直接落盘。
    pub fn capture_and_flush(&self, window: &Window) {
        if self.restored.load(Ordering::Acquire) {
            let _ = self.capture_into_memory(window);
        }
        self.flush();
    }

    /// 将内存中未落盘的窗口位置立即原子写入磁盘。
    pub fn flush(&self) {
        let to_write = {
            let guard = match self.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            match (guard.current, guard.flushed) {
                (Some(cur), Some(flushed)) if cur == flushed => None,
                (Some(cur), _) => Some(cur),
                _ => None,
            }
        };
        if let Some(placement) = to_write {
            if write_atomic(&self.path, &placement).is_ok() {
                if let Ok(mut guard) = self.state.lock() {
                    guard.flushed = Some(placement);
                    guard.last_dirty = None;
                }
            }
        }
    }

    /// 从窗口采集最新几何并写入内存；返回 true 表示内存状态有变化。
    fn capture_into_memory(&self, window: &Window) -> bool {
        // 隐藏或最小化态绝不覆盖正常几何（Windows 最小化坐标是 -32000）
        if !window.is_visible().unwrap_or(false) {
            return false;
        }
        if window.is_minimized().unwrap_or(false) {
            return false;
        }
        let maximized = window.is_maximized().unwrap_or(false);
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };

        let next = if maximized {
            // 最大化时保留之前记录的正常态坐标和尺寸；若启动直接最大化尚无记录，则退回取当前值
            if let Some(mut prev) = guard.current {
                prev.maximized = true;
                prev
            } else {
                let (Ok(pos), Ok(size)) = (window.outer_position(), window.inner_size()) else {
                    return false;
                };
                if size.width < 200 || size.height < 200 {
                    return false;
                }
                WindowPlacement {
                    x: pos.x,
                    y: pos.y,
                    width: size.width,
                    height: size.height,
                    maximized: true,
                }
            }
        } else {
            let (Ok(pos), Ok(size)) = (window.outer_position(), window.inner_size()) else {
                return false;
            };
            // 防御极端最小化残留或无效零尺寸
            if size.width < 200 || size.height < 200 || pos.x <= -30_000 || pos.y <= -30_000 {
                return false;
            }
            WindowPlacement {
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
                maximized: false,
            }
        };

        if guard.current == Some(next) {
            return false;
        }
        guard.current = Some(next);
        guard.last_dirty = Some(Instant::now());
        true
    }

    fn schedule_debounced_flush(self: &Arc<Self>) {
        {
            let mut guard = match self.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if guard.flush_scheduled {
                return;
            }
            guard.flush_scheduled = true;
        }
        let mgr = Arc::clone(self);
        std::thread::spawn(move || loop {
            let sleep_for = {
                let mut guard = match mgr.state.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                match guard.last_dirty {
                    Some(ts) => {
                        let elapsed = ts.elapsed();
                        if elapsed >= DEBOUNCE {
                            guard.flush_scheduled = false;
                            None
                        } else {
                            Some(DEBOUNCE - elapsed)
                        }
                    }
                    None => {
                        guard.flush_scheduled = false;
                        return;
                    }
                }
            };
            match sleep_for {
                Some(d) => std::thread::sleep(d),
                None => {
                    mgr.flush();
                    return;
                }
            }
        });
    }
}

fn collect_monitors(window: &Window) -> Vec<MonitorRect> {
    window
        .available_monitors()
        .unwrap_or_default()
        .into_iter()
        .map(|m| {
            let pos = m.position();
            let size = m.size();
            MonitorRect {
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
                scale_milli: (m.scale_factor() * 1000.0).round() as u32,
            }
        })
        .collect()
}

fn write_atomic(path: &Path, placement: &WindowPlacement) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(placement)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    if std::fs::rename(&tmp, path).is_err() {
        // Windows 上目标文件偶发被短时占用时退回直写并清理临时文件
        let _ = std::fs::copy(&tmp, path);
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn main_monitor() -> MonitorRect {
        MonitorRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1250,
        }
    }

    fn left_monitor() -> MonitorRect {
        MonitorRect {
            x: -2560,
            y: 0,
            width: 2560,
            height: 1440,
            scale_milli: 1000,
        }
    }

    #[test]
    fn accepts_normal_and_win11_snapped_positions() {
        let monitors = vec![main_monitor()];
        // 普通放置
        let normal = WindowPlacement {
            x: 240,
            y: 120,
            width: 1390,
            height: 988,
            maximized: false,
        };
        assert_eq!(find_target_monitor(&normal, &monitors), Some(main_monitor()));

        // Win11 左贴边带不可见阴影边框 (-7, 0) 必须被判为合法
        let snapped = WindowPlacement {
            x: -7,
            y: 0,
            width: 974,
            height: 1040,
            maximized: false,
        };
        assert_eq!(find_target_monitor(&snapped, &monitors), Some(main_monitor()));
    }

    #[test]
    fn supports_negative_secondary_monitor_and_rejects_disconnected() {
        let both = vec![left_monitor(), main_monitor()];
        let on_left = WindowPlacement {
            x: -1800,
            y: 100,
            width: 1200,
            height: 800,
            maximized: false,
        };
        assert_eq!(find_target_monitor(&on_left, &both), Some(left_monitor()));

        // 拔掉左侧副屏后只剩主屏，越界坐标应返回 None 回退默认居中
        let single = vec![main_monitor()];
        assert_eq!(find_target_monitor(&on_left, &single), None);

        // Windows 最小化坐标 (-32000, -32000) 必须被拒绝
        let minimized = WindowPlacement {
            x: -32000,
            y: -32000,
            width: 1112,
            height: 790,
            maximized: false,
        };
        assert_eq!(find_target_monitor(&minimized, &both), None);
    }

    #[test]
    fn clamps_oversized_and_undersized_windows() {
        let mon = main_monitor(); // 1920x1080 @ 1.25 => min 1200x800
        let huge = WindowPlacement {
            x: 0,
            y: 0,
            width: 4000,
            height: 2200,
            maximized: false,
        };
        assert_eq!(clamp_size_for_monitor(&huge, &mon), (1920, 1080));

        let tiny = WindowPlacement {
            x: 100,
            y: 100,
            width: 300,
            height: 300,
            maximized: false,
        };
        assert_eq!(clamp_size_for_monitor(&tiny, &mon), (1200, 800));
    }

    #[test]
    fn atomic_roundtrip_and_corrupt_file_fallback() {
        let dir = std::env::temp_dir().join(format!("agents-dashboard-winstate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mgr = WindowStateManager::new(&dir);
        assert_eq!(mgr.load_from_disk(), None);

        let p = WindowPlacement {
            x: 345,
            y: 168,
            width: 1282,
            height: 822,
            maximized: true,
        };
        {
            let mut g = mgr.state.lock().unwrap();
            g.current = Some(p);
        }
        mgr.flush();
        assert_eq!(mgr.load_from_disk(), Some(p));

        // 损坏 JSON 静默回退 None，不报错不崩溃
        std::fs::write(dir.join(FILE_NAME), "{broken json").unwrap();
        assert_eq!(mgr.load_from_disk(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
