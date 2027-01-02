mod analytics;
mod antigravity;
mod autostart;
mod bench;
mod claude;
mod codex;
mod db;
mod delegations;
mod dsh;
mod dsh_live_stream;
mod error;
mod hermes;
mod mimo;
mod others;
mod pricing;
mod providers;
mod queries;
mod sources;
mod taskbar_metric;
mod types;
mod unified;
mod window_state;
mod zcode_history;
mod zcode_live;

use error::AppError;
use serde::Serialize;
use sources::{SourceFilter, SourceStatus};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};

/// 进程内共享状态；命令与后台任务都拿 Arc<Inner>，避免跨线程移动 MutexGuard。
pub struct Inner {
    /// zcode 只读库路径；不存在时统一查询层用空表顶上
    zcode_path: PathBuf,
    /// DSH 索引库（可重建的缓存）；只在运行期由查询触发更新
    index_path: PathBuf,
    /// DSH 索引器；Mutex 保证同一时刻只有一个刷新在跑
    dsh: Mutex<dsh::DshIndexer>,
    /// DSH 实时流式吞吐追踪器（增量读完整 zstd 帧尾部，纯内存、无后台线程）
    dsh_stream: Mutex<dsh_live_stream::DshLiveStreamTracker>,
    /// Claude Code 索引器；和 DSH 共用同一个可重建的索引库
    claude: Mutex<claude::ClaudeIndexer>,
    /// Antigravity 索引器；和 DSH 共用同一个可重建的索引库
    antigravity: Mutex<antigravity::AntigravityIndexer>,
    /// Codex 索引器；和 DSH 共用同一个可重建的索引库
    codex: Mutex<codex::CodexIndexer>,
    /// Hermes 索引器（含本机实时库与静态历史归档）；共用同一个可重建的索引库
    hermes: Mutex<hermes::HermesIndexer>,
    /// MiMo 索引器（MiMo Code CLI / Xiaomi MiMo 桌面端）；共用同一个可重建的索引库
    mimo: Mutex<mimo::MimoIndexer>,
    /// Others 索引器（外部调用：NAS wb-proxy usage + SayIt 助手会话 + 历史 seed）
    others: Mutex<others::OthersIndexer>,
    /// AI Bench 隔离评测索引器（bench_* 表 + Others 外部调用表；只在查询时按需扫描）
    bench: Mutex<bench::BenchIndexer>,
    /// ZCode 早期用量索引器；读同一个 zcode 库，共用同一个可重建的索引库
    zcode_history: Mutex<zcode_history::ZcodeHistoryIndexer>,
    /// ZCode 实时库增量镜像器；将 zc.session/model_usage/tool_usage 同步至紧凑索引库
    zcode_live: Mutex<zcode_live::ZcodeLiveIndexer>,
    /// 通用跨源多 Agent 委托拓扑消费器（无后台线程，指纹未变零开销）
    delegations: Mutex<delegations::DelegationStore>,
    /// 按源分区的常驻内存分析引擎；只在源数据版本号变化时局部重载对应分区
    analytics: Mutex<analytics::AnalyticsEngine>,
    /// 主窗口是否处于前台正常显示（可见、未最小化、未被系统 cloaked 遮蔽）。
    /// 为 false 时（托盘隐藏 / 最小化 / 其他虚拟桌面等）普通界面查询不做索引扫描/写入，
    /// 任务栏快照改由后端专用轻量循环独立驱动；恢复前台时自动回到界面查询驱动。
    visible: AtomicBool,
    /// 任务栏快照输出器（开关、节流、原子写盘与后台唤醒统一内置；ui-prefs.json 的 taskbarMetricExport）
    taskbar_metric: taskbar_metric::TaskbarMetricWriter,
    /// 最近一次前端实时速度实际生效的采样窗口（秒）；后台快照直接沿用固定值，不重扫 15 分钟历史做自适应推荐
    metric_window_sec: AtomicI64,
    pricing_path: PathBuf,
    /// 主窗口位置/尺寸记忆管理器（落盘至 window-placement.json）
    window_state: Arc<window_state::WindowStateManager>,
}

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

impl std::ops::Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.inner
    }
}

impl AppState {
    /// 单源查询连接（旧的逐项命令用；主面板走 get_dashboard）。
    /// 每次调用前补一次各索引器的增量；各自有 2 秒节流，不会反复扫盘。
    fn conn(&self) -> Result<rusqlite::Connection, String> {
        self.ensure_dsh(false);
        self.ensure_claude(false);
        self.ensure_antigravity(false);
        self.ensure_codex(false);
        self.ensure_hermes(false);
        self.ensure_mimo(false);
        self.ensure_others(false);
        self.ensure_zcode_history(false);
        self.ensure_bench(false);
        self.query_conn(SourceFilter::All).map_err(|e| e.to_string())
    }
}

impl Inner {
    /// 读取（并按 1s 节流增量更新）DSH 实时流式吞吐快照；隐藏托盘/最小化或非原生范围时返回 None。
    /// 必须在获取 analytics 锁之前调用，避免跨锁顺序依赖。
    fn dsh_stream_snapshot(
        &self,
        data_scope: types::DataScope,
    ) -> Option<Arc<dsh_live_stream::DshStreamSnapshot>> {
        if !self.visible.load(Ordering::Relaxed) || !data_scope.includes_native() {
            return None;
        }
        let mut tracker = self
            .dsh_stream
            .lock()
            .expect("dsh stream mutex poisoned");
        Some(tracker.sync(&self.index_path, queries::now_ms(), false))
    }

    /// 运行期唯一入口：查询前补一次 DSH 增量。没有后台线程；App 退出后不再被调用。
    fn ensure_dsh(&self, full: bool) -> dsh::IndexStats {
        let mut indexer = self.dsh.lock().expect("dsh index mutex poisoned");
        // 隐藏到托盘时不扫盘、不写索引；只返回上一次索引的统计
        if !self.visible.load(Ordering::Relaxed) {
            return indexer
                .stats()
                .unwrap_or_else(|e| dsh::IndexStats::error(e.to_string()));
        }
        match indexer.ensure_fresh(full) {
            Ok(stats) => stats,
            Err(e) => dsh::IndexStats::error(e.to_string()),
        }
    }

    /// Claude Code 索引器：同样只在查询时工作，隐藏到托盘时不读盘。
    fn ensure_claude(&self, full: bool) -> claude::IndexStats {
        let mut indexer = self.claude.lock().expect("claude index mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            return indexer
                .stats()
                .unwrap_or_else(|e| claude::IndexStats::error(e.to_string()));
        }
        match indexer.ensure_fresh(full) {
            Ok(stats) => stats,
            Err(e) => claude::IndexStats::error(e.to_string()),
        }
    }

    /// Antigravity 索引器：同样只在查询时工作，隐藏到托盘时不读盘。
    fn ensure_antigravity(&self, full: bool) -> antigravity::IndexStats {
        let mut indexer = self
            .antigravity
            .lock()
            .expect("antigravity index mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            return indexer
                .stats()
                .unwrap_or_else(|e| antigravity::IndexStats::error(e.to_string()));
        }
        match indexer.ensure_fresh(full) {
            Ok(stats) => stats,
            Err(e) => antigravity::IndexStats::error(e.to_string()),
        }
    }

    /// Codex 索引器：同样只在查询时工作，隐藏到托盘时不读盘。
    fn ensure_codex(&self, full: bool) -> codex::IndexStats {
        let mut indexer = self.codex.lock().expect("codex index mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            return indexer
                .stats()
                .unwrap_or_else(|e| codex::IndexStats::error(e.to_string()));
        }
        match indexer.ensure_fresh(full) {
            Ok(stats) => stats,
            Err(e) => codex::IndexStats::error(e.to_string()),
        }
    }

    /// Hermes 索引器：同样只在查询时工作，隐藏到托盘时不读盘。
    fn ensure_hermes(&self, full: bool) -> hermes::IndexStats {
        let mut indexer = self.hermes.lock().expect("hermes index mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            return indexer
                .stats()
                .unwrap_or_else(|e| hermes::IndexStats::error(e.to_string()));
        }
        match indexer.ensure_fresh(full) {
            Ok(stats) => stats,
            Err(e) => hermes::IndexStats::error(e.to_string()),
        }
    }

    /// MiMo 索引器：同样只在查询时工作，隐藏到托盘时不读盘。
    fn ensure_mimo(&self, full: bool) -> mimo::IndexStats {
        let mut indexer = self.mimo.lock().expect("mimo index mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            return indexer
                .stats()
                .unwrap_or_else(|e| mimo::IndexStats::error(e.to_string()));
        }
        match indexer.ensure_fresh(full) {
            Ok(stats) => stats,
            Err(e) => mimo::IndexStats::error(e.to_string()),
        }
    }

    /// Others 索引器：只在查询时工作（NAS usage 增量 / SayIt 会话 / 历史 seed），隐藏到托盘时不读盘。
    fn ensure_others(&self, full: bool) -> others::IndexStats {
        let mut indexer = self.others.lock().expect("others index mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            return indexer
                .stats()
                .unwrap_or_else(|e| others::IndexStats::error(e.to_string()));
        }
        match indexer.ensure_fresh(full) {
            Ok(stats) => stats,
            Err(e) => others::IndexStats::error(e.to_string()),
        }
    }

    /// AI Bench 索引器：只在查询时工作；隐藏到托盘时只返回缓存统计，不扫 D:\ai-bench。
    fn ensure_bench(&self, full: bool) -> bench::BenchIndexStats {
        let mut indexer = self.bench.lock().expect("bench index mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            return indexer
                .stats()
                .unwrap_or_else(|e| bench::BenchIndexStats::error(e.to_string()));
        }
        match indexer.ensure_fresh(full) {
            Ok(stats) => stats,
            Err(e) => bench::BenchIndexStats::error(e.to_string()),
        }
    }

    fn apply_bench_versions(
        &self,
        versions: &mut [u64; analytics::PART_COUNT],
        data_scope: types::DataScope,
    ) {
        if !data_scope.includes_benchmark() {
            return;
        }
        let indexer = self.bench.lock().expect("bench index mutex poisoned");
        let mix = |a: u64, b: u64| -> u64 {
            a.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(b.rotate_left(17))
                ^ 0xA5A5_5A5A_9696_6969
        };
        let dsh = indexer.data_version_for_source(sources::SourceId::Dsh);
        let claude = indexer.data_version_for_source(sources::SourceId::Claude);
        let codex = indexer.data_version_for_source(sources::SourceId::Codex);
        let ag = indexer.data_version_for_source(sources::SourceId::Antigravity);
        let zcode = indexer.data_version_for_source(sources::SourceId::Zcode);
        let others_v = indexer.data_version_for_source(sources::SourceId::Others);
        versions[analytics::PartId::Dsh as usize] = mix(versions[analytics::PartId::Dsh as usize], dsh);
        versions[analytics::PartId::Claude as usize] =
            mix(versions[analytics::PartId::Claude as usize], claude);
        versions[analytics::PartId::Codex as usize] =
            mix(versions[analytics::PartId::Codex as usize], codex);
        versions[analytics::PartId::Antigravity as usize] =
            mix(versions[analytics::PartId::Antigravity as usize], ag);
        versions[analytics::PartId::ZcodeHistory as usize] =
            mix(versions[analytics::PartId::ZcodeHistory as usize], zcode);
        versions[analytics::PartId::Others as usize] =
            mix(versions[analytics::PartId::Others as usize], others_v);
    }

    fn current_bench_live(&self, data_scope: types::DataScope) -> bench::BenchLiveSnapshot {
        if !data_scope.includes_benchmark() {
            return bench::BenchLiveSnapshot::default();
        }
        self.bench
            .lock()
            .map(|g| g.live_snapshot())
            .unwrap_or_default()
    }

    /// ZCode 早期用量索引器：同样只在查询时工作，隐藏到托盘时不读源库。
    fn ensure_zcode_history(&self, full: bool) -> (zcode_history::IndexStats, u64) {
        let mut indexer = self
            .zcode_history
            .lock()
            .expect("zcode history index mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            let st = indexer
                .stats()
                .unwrap_or_else(|e| zcode_history::IndexStats::error(e.to_string()));
            return (st, indexer.data_version());
        }
        let st = match indexer.ensure_fresh(full) {
            Ok(stats) => stats,
            Err(e) => zcode_history::IndexStats::error(e.to_string()),
        };
        (st, indexer.data_version())
    }

    /// ZCode 实时库增量镜像器：源库未变化时零打开；冷启动避免扫 5GB 主库。
    fn ensure_zcode_live(&self, full: bool) -> (bool, u64) {
        let mut indexer = self
            .zcode_live
            .lock()
            .expect("zcode live index mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            return (indexer.available(), indexer.data_version());
        }
        let avail = indexer.ensure_fresh(full).unwrap_or_else(|_| indexer.available());
        (avail, indexer.data_version())
    }

    /// 读取 ZCode 权威子智能体运行态快照（纯内存克隆；隐藏托盘时返回空快照，不读盘）。
    fn poll_zcode_live_snapshot(&self) -> zcode_live::ZcodeLiveSnapshot {
        if !self.visible.load(Ordering::Relaxed) {
            return zcode_live::ZcodeLiveSnapshot::default();
        }
        let indexer = self
            .zcode_live
            .lock()
            .expect("zcode live index mutex poisoned");
        indexer.live_snapshot()
    }

    /// 极轻量读取 Antigravity 权威运行态（< 0.6ms，零索引写盘、零分区重载；隐藏托盘时不读盘）。
    fn poll_antigravity_live(&self) -> antigravity::AgLiveSnapshot {
        if !self.visible.load(Ordering::Relaxed) {
            return antigravity::AgLiveSnapshot::default();
        }
        let mut indexer = self
            .antigravity
            .lock()
            .expect("antigravity index mutex poisoned");
        indexer.poll_live_states()
    }

    /// 轻量同步跨源委托拓扑（`delegations.jsonl` 指纹与源会话版本均未变时纯内存命中，零写库、零分区重载；隐藏托盘时不读盘）。
    fn ensure_delegations(&self, source_versions: &[u64]) -> Arc<delegations::DelegationSnapshot> {
        let mut store = self
            .delegations
            .lock()
            .expect("delegations mutex poisoned");
        if !self.visible.load(Ordering::Relaxed) {
            return store.snapshot();
        }
        store
            .ensure_fresh_with_versions(source_versions)
            .unwrap_or_else(|_| store.snapshot())
    }

    /// 极轻量读取 Hermes 租约运行态（state.db + WAL 指纹不变时纯 stat，零 SQLite 打开、零写盘、零分区重载；隐藏托盘时不读盘）。
    fn poll_hermes_live(&self) -> hermes::HermesLiveSnapshot {
        if !self.visible.load(Ordering::Relaxed) {
            return hermes::HermesLiveSnapshot::default();
        }
        let mut indexer = self.hermes.lock().expect("hermes index mutex poisoned");
        indexer.poll_live_states()
    }

    /// 供 `get_live_sessions` 5s 轻量心跳使用的低开销同步：
    /// - Antigravity 仅做 0.5ms 权威运行态只读点查（不重扫 10×33MB WAL 会话库、不写盘、不重载内存分区）；
    /// - Hermes 仅做 `state.db`/WAL 指纹 + `session_turn_leases` 只读快照（无变化时纯 stat、不写盘、不重载分区）；
    /// - MiMo 仅在筛选范围包含时做增量检查（未完成消息/工具运行态随心跳进入请求日志）；
    /// - ZcodeHistory 属历史归档无运行态，完全零磁盘访问；
    /// - ZCodeLive / Codex / DSH / Claude 仅在筛选范围包含时做轻量增量检查（无写入时纯 stat < 1ms）；
    ///   ZCodeLive 在源库指纹变化时顺带刷新权威子智能体快照（workflow 运行节点 + 在途消息）。
    fn sync_live_sources(
        &self,
        filter: SourceFilter,
        sync_others: bool,
        data_scope: types::DataScope,
    ) -> (
        [u64; analytics::PART_COUNT],
        antigravity::AgLiveSnapshot,
        hermes::HermesLiveSnapshot,
        zcode_live::ZcodeLiveSnapshot,
        bench::BenchLiveSnapshot,
    ) {
        let inc_zc = filter.includes(sources::SourceId::Zcode);
        let inc_cx = filter.includes(sources::SourceId::Codex);
        let inc_dsh = filter.includes(sources::SourceId::Dsh);
        let inc_cc = filter.includes(sources::SourceId::Claude);
        let inc_ag = filter.includes(sources::SourceId::Antigravity);
        let inc_hm = filter.includes(sources::SourceId::Hermes);
        let inc_mm = filter.includes(sources::SourceId::Mimo);
        let inc_ot = filter.includes(sources::SourceId::Others);
        let inc_bench = data_scope.includes_benchmark();
        let native_live = data_scope.includes_native();

        let (
            zc_ver,
            dsh_ver,
            claude_ver,
            codex_ver,
            ag_live,
            hm_live,
            mimo_ver,
            others_ver,
            bench_live,
        ) = std::thread::scope(|s| {
                let h_bench = s.spawn(|| {
                    if inc_bench {
                        let _ = self.ensure_bench(false);
                        self.bench
                            .lock()
                            .map(|g| g.live_snapshot())
                            .unwrap_or_default()
                    } else {
                        bench::BenchLiveSnapshot::default()
                    }
                });
                let h_zl = s.spawn(|| {
                    if inc_zc {
                        self.ensure_zcode_live(false).1
                    } else {
                        self.zcode_live.lock().map(|g| g.data_version()).unwrap_or(1)
                    }
                });
                let h_dsh = s.spawn(|| {
                    if inc_dsh {
                        let _ = self.ensure_dsh(false);
                    }
                    self.dsh.lock().map(|g| g.data_version()).unwrap_or(1)
                });
                let h_cc = s.spawn(|| {
                    if inc_cc {
                        let _ = self.ensure_claude(false);
                    }
                    self.claude.lock().map(|g| g.data_version()).unwrap_or(1)
                });
                let h_cx = s.spawn(|| {
                    if inc_cx {
                        let _ = self.ensure_codex(false);
                    }
                    self.codex.lock().map(|g| g.data_version()).unwrap_or(1)
                });
                let h_ag = s.spawn(|| {
                    if inc_ag && native_live {
                        self.poll_antigravity_live()
                    } else {
                        antigravity::AgLiveSnapshot::default()
                    }
                });
                let h_hm = s.spawn(|| {
                    if inc_hm && native_live {
                        self.poll_hermes_live()
                    } else {
                        hermes::HermesLiveSnapshot::default()
                    }
                });
                let h_mm = s.spawn(|| {
                    if inc_mm {
                        let _ = self.ensure_mimo(false);
                    }
                    self.mimo.lock().map(|g| g.data_version()).unwrap_or(1)
                });
                let h_ot = s.spawn(|| {
                    // 2 秒运行态心跳不扫 NAS：Others 由 5 秒 othersSummary 或 30 秒主面板刷新同步，
                    // 这里只读取它当前的版本号，避免高频 SMB 打开拖慢本机与共享盘。
                    if inc_ot && sync_others {
                        let _ = self.ensure_others(false);
                    }
                    self.others.lock().map(|g| g.data_version()).unwrap_or(1)
                });
                (
                    h_zl.join().unwrap_or(1),
                    h_dsh.join().unwrap_or(1),
                    h_cc.join().unwrap_or(1),
                    h_cx.join().unwrap_or(1),
                    h_ag.join().unwrap_or_default(),
                    h_hm.join().unwrap_or_default(),
                    h_mm.join().unwrap_or(1),
                    h_ot.join().unwrap_or(1),
                    h_bench.join().unwrap_or_default(),
                )
            });

        let mut versions = [1u64; analytics::PART_COUNT];
        versions[analytics::PartId::ZcodeLive as usize] = zc_ver;
        versions[analytics::PartId::ZcodeHistory as usize] = self
            .zcode_history
            .lock()
            .map(|g| g.data_version())
            .unwrap_or(1);
        versions[analytics::PartId::Codex as usize] = codex_ver;
        versions[analytics::PartId::Dsh as usize] = dsh_ver;
        versions[analytics::PartId::Claude as usize] = claude_ver;
        versions[analytics::PartId::Antigravity as usize] = self
            .antigravity
            .lock()
            .map(|g| g.data_version())
            .unwrap_or(1);
        versions[analytics::PartId::Hermes as usize] = self
            .hermes
            .lock()
            .map(|g| g.data_version())
            .unwrap_or(1);
        versions[analytics::PartId::Mimo as usize] = mimo_ver;
        versions[analytics::PartId::Others as usize] = others_ver;
        self.apply_bench_versions(&mut versions, data_scope);
        let zc_live = if inc_zc && native_live {
            self.poll_zcode_live_snapshot()
        } else {
            zcode_live::ZcodeLiveSnapshot::default()
        };
        (versions, ag_live, hm_live, zc_live, bench_live)
    }

    /// 并行执行全部 8 个索引器（以及按需 Bench）的增量检查，返回各分区最新版本号与源状态。
    fn sync_all_sources(
        &self,
        full: bool,
        data_scope: types::DataScope,
    ) -> ([u64; analytics::PART_COUNT], Vec<SourceStatus>) {
        let (
            (zc_avail, zc_ver),
            (_zh_stats, zh_ver),
            (dsh_stats, dsh_ver),
            (claude_stats, claude_ver),
            (ag_stats, ag_ver),
            (codex_stats, codex_ver),
            (hermes_stats, hermes_ver),
            (mimo_stats, mimo_ver),
            (others_stats, others_ver),
        ) = std::thread::scope(|s| {
            let h_bench = s.spawn(|| {
                if data_scope.includes_benchmark() {
                    let _ = self.ensure_bench(full);
                }
            });
            let h_zl = s.spawn(|| self.ensure_zcode_live(full));
            let h_zh = s.spawn(|| self.ensure_zcode_history(full));
            let h_dsh = s.spawn(|| {
                let st = self.ensure_dsh(full);
                let v = self.dsh.lock().map(|g| g.data_version()).unwrap_or(1);
                (st, v)
            });
            let h_cc = s.spawn(|| {
                let st = self.ensure_claude(full);
                let v = self.claude.lock().map(|g| g.data_version()).unwrap_or(1);
                (st, v)
            });
            let h_ag = s.spawn(|| {
                let st = self.ensure_antigravity(full);
                let v = self.antigravity.lock().map(|g| g.data_version()).unwrap_or(1);
                (st, v)
            });
            let h_cx = s.spawn(|| {
                let st = self.ensure_codex(full);
                let v = self.codex.lock().map(|g| g.data_version()).unwrap_or(1);
                (st, v)
            });
            let h_hm = s.spawn(|| {
                let st = self.ensure_hermes(full);
                let v = self.hermes.lock().map(|g| g.data_version()).unwrap_or(1);
                (st, v)
            });
            let h_mm = s.spawn(|| {
                let st = self.ensure_mimo(full);
                let v = self.mimo.lock().map(|g| g.data_version()).unwrap_or(1);
                (st, v)
            });
            let h_ot = s.spawn(|| {
                let st = self.ensure_others(full);
                let v = self.others.lock().map(|g| g.data_version()).unwrap_or(1);
                (st, v)
            });
            let _ = h_bench.join();
            (
                h_zl.join().unwrap_or((self.zcode_path.exists(), 1)),
                h_zh.join()
                    .unwrap_or_else(|_| (zcode_history::IndexStats::error("thread panic".into()), 1)),
                h_dsh
                    .join()
                    .unwrap_or_else(|_| (dsh::IndexStats::error("thread panic".into()), 1)),
                h_cc.join()
                    .unwrap_or_else(|_| (claude::IndexStats::error("thread panic".into()), 1)),
                h_ag.join()
                    .unwrap_or_else(|_| (antigravity::IndexStats::error("thread panic".into()), 1)),
                h_cx.join()
                    .unwrap_or_else(|_| (codex::IndexStats::error("thread panic".into()), 1)),
                h_hm.join()
                    .unwrap_or_else(|_| (hermes::IndexStats::error("thread panic".into()), 1)),
                h_mm.join()
                    .unwrap_or_else(|_| (mimo::IndexStats::error("thread panic".into()), 1)),
                h_ot.join()
                    .unwrap_or_else(|_| (others::IndexStats::error("thread panic".into()), 1)),
            )
        });

        let mut versions = [1u64; analytics::PART_COUNT];
        versions[analytics::PartId::ZcodeLive as usize] = zc_ver;
        versions[analytics::PartId::ZcodeHistory as usize] = zh_ver;
        versions[analytics::PartId::Codex as usize] = codex_ver;
        versions[analytics::PartId::Dsh as usize] = dsh_ver;
        versions[analytics::PartId::Claude as usize] = claude_ver;
        versions[analytics::PartId::Antigravity as usize] = ag_ver;
        versions[analytics::PartId::Hermes as usize] = hermes_ver;
        versions[analytics::PartId::Mimo as usize] = mimo_ver;
        versions[analytics::PartId::Others as usize] = others_ver;
        self.apply_bench_versions(&mut versions, data_scope);

        let mut statuses = self.source_statuses(
            &codex_stats,
            &dsh_stats,
            &claude_stats,
            &ag_stats,
            &hermes_stats,
            &mimo_stats,
            &others_stats,
        );
        if let Some(first) = statuses.first_mut() {
            first.available = zc_avail;
        }
        (versions, statuses)
    }

    fn query_conn(&self, filter: SourceFilter) -> Result<rusqlite::Connection, AppError> {
        unified::open_query(&self.index_path, &self.zcode_path, filter)
    }

    fn source_statuses(
        &self,
        codex_stats: &codex::IndexStats,
        dsh_stats: &dsh::IndexStats,
        claude_stats: &claude::IndexStats,
        ag_stats: &antigravity::IndexStats,
        hermes_stats: &hermes::IndexStats,
        mimo_stats: &mimo::IndexStats,
        others_stats: &others::IndexStats,
    ) -> Vec<SourceStatus> {
        vec![
            SourceStatus {
                id: sources::SourceId::Zcode.as_str(),
                label: sources::SourceId::Zcode.label(),
                available: self.zcode_path.exists(),
                indexed_at: 0,
                error: None,
            },
            SourceStatus {
                id: sources::SourceId::Codex.as_str(),
                label: sources::SourceId::Codex.label(),
                available: codex_stats.available,
                indexed_at: codex_stats.indexed_at,
                error: codex_stats.last_error.clone(),
            },
            SourceStatus {
                id: sources::SourceId::Dsh.as_str(),
                label: sources::SourceId::Dsh.label(),
                available: dsh_stats.available,
                indexed_at: dsh_stats.indexed_at,
                error: dsh_stats.last_error.clone(),
            },
            SourceStatus {
                id: sources::SourceId::Claude.as_str(),
                label: sources::SourceId::Claude.label(),
                available: claude_stats.available,
                indexed_at: claude_stats.indexed_at,
                error: claude_stats.last_error.clone(),
            },
            SourceStatus {
                id: sources::SourceId::Antigravity.as_str(),
                label: sources::SourceId::Antigravity.label(),
                available: ag_stats.available,
                indexed_at: ag_stats.indexed_at,
                error: ag_stats.last_error.clone(),
            },
            SourceStatus {
                id: sources::SourceId::Hermes.as_str(),
                label: sources::SourceId::Hermes.label(),
                available: hermes_stats.available,
                indexed_at: hermes_stats.indexed_at,
                error: hermes_stats.last_error.clone(),
            },
            SourceStatus {
                id: sources::SourceId::Mimo.as_str(),
                label: sources::SourceId::Mimo.label(),
                available: mimo_stats.available,
                indexed_at: mimo_stats.indexed_at,
                error: mimo_stats.last_error.clone(),
            },
            SourceStatus {
                id: sources::SourceId::Others.as_str(),
                label: sources::SourceId::Others.label(),
                available: others_stats.available,
                indexed_at: others_stats.indexed_at,
                error: others_stats.last_error.clone(),
            },
        ]
    }

    /// 供应商展示名：七个源的 provider id 都加 source 前缀，
    /// 避免同一个中转在聚合视图里被误合并。
    fn provider_names(&self) -> HashMap<String, String> {
        let mut names = HashMap::new();
        for (id, name) in providers::load_provider_names() {
            names.insert(format!("zc:{id}"), name);
        }
        for (id, name) in providers::load_dsh_provider_names() {
            names.insert(format!("dsh:{id}"), name);
        }
        names.insert("cx:openai".to_string(), "OpenAI".to_string());
        names.insert("cx:custom".to_string(), "Custom".to_string());
        names.insert("cx:unknown".to_string(), "Unknown".to_string());
        names.insert("cc:anthropic".to_string(), "Anthropic".to_string());
        names.insert("ag:google-gemini".to_string(), "Google Gemini".to_string());
        names.insert("ag:google-vertex".to_string(), "Google Vertex".to_string());
        names.insert("ag:anthropic-vertex".to_string(), "Anthropic (Vertex)".to_string());
        names.insert("ag:openai-vertex".to_string(), "OpenAI (Vertex)".to_string());
        names.insert("ag:google-evergreen".to_string(), "Google Evergreen".to_string());
        names.insert("ag:internal".to_string(), "Antigravity Internal".to_string());
        names.insert("ag:antigravity".to_string(), "Antigravity".to_string());
        names.insert("hm:xiaomi".to_string(), "Xiaomi MiMo".to_string());
        names.insert("hm:xiaomi-coding".to_string(), "Xiaomi Coding".to_string());
        names.insert("hm:deepseek".to_string(), "DeepSeek".to_string());
        names.insert("hm:zai".to_string(), "Z.AI".to_string());
        names.insert("hm:commandcode".to_string(), "CommandCode".to_string());
        names.insert("hm:custom".to_string(), "Custom Relay".to_string());
        names.insert("hm:moa".to_string(), "MoA".to_string());
        names.insert("hm:unknown".to_string(), "Hermes (未记录)".to_string());
        names.insert("mm:xiaomi".to_string(), "Xiaomi MiMo".to_string());
        names.insert("mm:mimo".to_string(), "Xiaomi MiMo".to_string());
        names.insert("mm:dsprobe".to_string(), "DeepSeek Probe".to_string());
        names.insert("ot:workbuddy".to_string(), "WorkBuddy".to_string());
        names.insert("ot:dashscope".to_string(), "DashScope".to_string());
        names.insert("ot:commandcode".to_string(), "CommandCode".to_string());
        // AI Bench 遥测沿用上游 proxy 的 channel 名作为 provider_id；按源前缀补可读名称。
        let bench_channels = [
            ("workbuddy-relay-openai", "WorkBuddy Relay · OpenAI"),
            ("workbuddy-relay-anthropic-converted", "WorkBuddy Relay · Anthropic"),
            ("workbuddy-relay-responses", "WorkBuddy Relay · Responses"),
            ("workbuddy_openai", "WorkBuddy Relay · OpenAI"),
            ("workbuddy_anthropic", "WorkBuddy Relay · Anthropic"),
            ("workbuddy_responses", "WorkBuddy Relay · Responses"),
            ("workbuddy", "WorkBuddy"),
            ("doubao-cloud", "豆包工作"),
            ("bench-unknown", "Benchmark (未记录)"),
            ("antigravity-cloud", "Antigravity Cloud"),
        ];
        for prefix in ["zc", "dsh", "cc", "cx", "ag", "ot"] {
            for (id, label) in bench_channels {
                names
                    .entry(format!("{prefix}:{id}"))
                    .or_insert_with(|| label.to_string());
            }
        }
        names
    }

    /// 一次查询返回仪表盘需要的全部数据；同步实现，由命令层放到阻塞线程池执行。
    /// 先并行做 8 个源的轻量增量检查，再仅对版本号发生变化的分区重载内存，最后单遍聚合产出全部面板。
    /// `rate_window_sec` 是实时速度的采样窗口（秒），缺省时该字段为 None。
    fn query_dashboard(
        &self,
        range: &types::Range,
        filter: SourceFilter,
        rate_window_sec: Option<i64>,
        rate_window_auto: bool,
        data_scope: types::DataScope,
    ) -> Result<types::DashboardPayload, AppError> {
        let (versions, sources) = self.sync_all_sources(false, data_scope);
        let bench_live = self.current_bench_live(data_scope);
        let delegations = self.ensure_delegations(&versions);
        let native_live = data_scope.includes_native();
        let ag_live = if native_live {
            self.poll_antigravity_live()
        } else {
            antigravity::AgLiveSnapshot::default()
        };
        let hm_live = if native_live {
            self.poll_hermes_live()
        } else {
            hermes::HermesLiveSnapshot::default()
        };
        let zc_live = if native_live {
            self.poll_zcode_live_snapshot()
        } else {
            zcode_live::ZcodeLiveSnapshot::default()
        };
        let names = self.provider_names();
        let rate_window = rate_window_sec.map(|s| s.clamp(1, 86_400));
        // 窗口终点与面板查询同一时刻，避免速度指标比面板早/晚一个刷新周期
        let rate_now = queries::now_ms();
        let capabilities = {
            let mut caps = Vec::new();
            let mut push_cap = |name: &str| {
                if !caps.iter().any(|c| c == name) {
                    caps.push(name.to_string());
                }
            };
            if filter.includes(sources::SourceId::Dsh) {
                // DSH 日志没有 reasoning tokens / cache write 常为 0 / tool cancelled 不可辨
                push_cap("reasoningTokens");
                push_cap("cacheCreateTokens");
                push_cap("toolCancelled");
                push_cap("decodeSpeed");
            }
            if filter.includes(sources::SourceId::Codex) {
                // Codex 缓存写多为 0，工具取消不可辨；解码速度与首 token 由方案 A2 正文段速率反推提供
                push_cap("cacheCreateTokens");
                push_cap("toolCancelled");
            }
            if filter.includes(sources::SourceId::Hermes) {
                // Hermes 为会话/小时桶级归档：无首 token 与解码速度、缓存写为 0、工具取消不可辨
                push_cap("cacheCreateTokens");
                push_cap("toolCancelled");
                push_cap("decodeSpeed");
                push_cap("hermesSessionLevel");
            }
            if filter.includes(sources::SourceId::Mimo) {
                // MiMo 缓存写为 0、工具取消不可辨；TTFT 与解码速度已从 part 时间戳还原
                push_cap("cacheCreateTokens");
                push_cap("toolCancelled");
            }
            if filter.includes(sources::SourceId::Others) {
                // Others：外部调用无工具取消概念；缓存写为 0（wb-proxy 不记录）
                push_cap("cacheCreateTokens");
                push_cap("toolCancelled");
            }
            caps
        };

        let dsh_stream = self.dsh_stream_snapshot(data_scope);
        let mut engine = self
            .analytics
            .lock()
            .expect("analytics engine mutex poisoned");
        engine.sync_partitions(&self.index_path, versions, data_scope)?;
        engine.set_delegations(delegations);
        engine.set_ag_live(ag_live);
        engine.set_hm_live(hm_live);
        engine.set_zc_live(zc_live);
        engine.set_bench_live(bench_live);
        let effective_rate_window = match rate_window {
            Some(w) if rate_window_auto => {
                Some(engine.suggest_rate_window_sec(filter, w.max(30), 180, rate_now))
            }
            other => other,
        };
        engine.set_dsh_stream(dsh_stream, effective_rate_window.unwrap_or(30));
        Ok(engine.query_dashboard(
            versions,
            range,
            filter,
            data_scope,
            &self.pricing_path,
            &names,
            effective_rate_window,
            rate_now,
            sources,
            capabilities,
        ))
    }

    /// 轻量运行态快照：实时 Token 速度 + 运行态汇总。
    /// 不重算仪表盘聚合；只同步运行态源（不扫 NAS Others），版本变化时才重载脏分区。
    fn query_live_state(
        &self,
        filter: SourceFilter,
        rate_window_sec: Option<i64>,
        rate_window_auto: bool,
        data_scope: types::DataScope,
    ) -> Result<types::LiveStatePayload, AppError> {
        let (versions, ag_live, hm_live, zc_live, bench_live) =
            self.sync_live_sources(filter, false, data_scope);
        let delegations = self.ensure_delegations(&versions);
        let dsh_stream = self.dsh_stream_snapshot(data_scope);
        let mut engine = self
            .analytics
            .lock()
            .expect("analytics engine mutex poisoned");
        engine.sync_partitions(&self.index_path, versions, data_scope)?;
        engine.set_delegations(delegations);
        engine.set_ag_live(ag_live);
        engine.set_hm_live(hm_live);
        engine.set_zc_live(zc_live);
        engine.set_bench_live(bench_live);
        let now = queries::now_ms();
        let rate_window = rate_window_sec.map(|s| s.clamp(1, 86_400));
        let effective_rate_window = match rate_window {
            Some(w) if rate_window_auto => {
                Some(engine.suggest_rate_window_sec(filter, w.max(30), 180, now))
            }
            other => other,
        };
        engine.set_dsh_stream(dsh_stream, effective_rate_window.unwrap_or(30));
        let token_rate = effective_rate_window.map(|w| engine.compute_token_rate(filter, w, now));
        let live_summary = engine.query_live_sessions(filter, now);
        Ok(types::LiveStatePayload {
            token_rate,
            live_summary,
        })
    }

    /// 记录最近一次前端实时速度实际生效的采样窗口，供任务栏快照速率沿用（任务栏不沿用界面来源筛选）。
    fn record_live_window(&self, effective_window_sec: Option<i64>) {
        if let Some(w) = effective_window_sec {
            self.metric_window_sec.store(w.clamp(10, 600), Ordering::Relaxed);
        }
    }

    /// 前台顺带导出：与后台采样共用同一全源原生对话口径（不受界面顶栏来源筛选影响），
    /// 先在 2 秒节流窗口内直接返回避免高频 IPC 空转索引器；索引器内部仍有增量节流控制开销。
    fn export_taskbar_from_engine(&self) {
        if let Some(last) = self.taskbar_metric.last_write_instant() {
            if last.elapsed() < taskbar_metric::SNAPSHOT_INTERVAL {
                return;
            }
        }
        let (rate, concurrency) = self.compute_background_taskbar_sample();
        self.taskbar_metric.export(
            rate,
            concurrency,
            taskbar_metric::SNAPSHOT_INTERVAL,
            false,
        );
    }

    /// 后台独立采样（非前台或前台断流兜底共用）：只同步实时 Token 速度与当前并发所需的原生对话
    /// 索引器与权威运行态快照。刻意不做：
    /// - Bench 扫描与 Bench 分区版本混入、NAS Others 扫描、ZCode 历史归档扫描；
    /// - 跨源委托拓扑 `delegations.jsonl` 检查与 SQLite 写入；
    /// - 近 15 分钟自适应窗口推荐扫描（直接沿用最近一次生效窗口）；
    /// - `TokenRate` 全量构造与 `LiveSessionsSummary` 会话明细/单线程流速构造。
    fn compute_background_taskbar_sample(&self) -> (f64, i64) {
        // 任务栏始终统计全源原生对话（主智能体 + 子智能体，不含 Bench/外部调用），
        // 不随 AD 界面顶栏来源筛选切换而改变。
        let filter = SourceFilter::All;
        let window_sec = self.metric_window_sec.load(Ordering::Relaxed).clamp(10, 600);

        let inc_zc = filter.includes(sources::SourceId::Zcode);
        let inc_cx = filter.includes(sources::SourceId::Codex);
        let inc_dsh = filter.includes(sources::SourceId::Dsh);
        let inc_cc = filter.includes(sources::SourceId::Claude);
        let inc_ag = filter.includes(sources::SourceId::Antigravity);
        let inc_hm = filter.includes(sources::SourceId::Hermes);
        let inc_mm = filter.includes(sources::SourceId::Mimo);

        // 直接调用各索引器自身的增量节流入口（不改全局 visible 门禁，不临时放行无关命令的写盘）
        let ((zc_ver, zc_live), dsh_ver, claude_ver, codex_ver, (ag_ver, ag_live), (hm_ver, hm_live), mimo_ver) =
            std::thread::scope(|s| {
                let h_zl = s.spawn(|| {
                    let mut idx = self.zcode_live.lock().expect("zcode live index mutex poisoned");
                    if inc_zc {
                        let _ = idx.ensure_fresh(false);
                    }
                    let ver = idx.data_version();
                    let snap = if inc_zc {
                        idx.live_snapshot()
                    } else {
                        zcode_live::ZcodeLiveSnapshot::default()
                    };
                    (ver, snap)
                });
                let h_dsh = s.spawn(|| {
                    let mut idx = self.dsh.lock().expect("dsh index mutex poisoned");
                    if inc_dsh {
                        let _ = idx.ensure_fresh(false);
                    }
                    idx.data_version()
                });
                let h_cc = s.spawn(|| {
                    let mut idx = self.claude.lock().expect("claude index mutex poisoned");
                    if inc_cc {
                        let _ = idx.ensure_fresh(false);
                    }
                    idx.data_version()
                });
                let h_cx = s.spawn(|| {
                    let mut idx = self.codex.lock().expect("codex index mutex poisoned");
                    if inc_cx {
                        let _ = idx.ensure_fresh(false);
                    }
                    idx.data_version()
                });
                let h_ag = s.spawn(|| {
                    let mut idx = self.antigravity.lock().expect("antigravity index mutex poisoned");
                    let live = if inc_ag {
                        idx.poll_live_states()
                    } else {
                        antigravity::AgLiveSnapshot::default()
                    };
                    (idx.data_version(), live)
                });
                let h_hm = s.spawn(|| {
                    let mut idx = self.hermes.lock().expect("hermes index mutex poisoned");
                    let live = if inc_hm {
                        idx.poll_live_states()
                    } else {
                        hermes::HermesLiveSnapshot::default()
                    };
                    (idx.data_version(), live)
                });
                let h_mm = s.spawn(|| {
                    let mut idx = self.mimo.lock().expect("mimo index mutex poisoned");
                    if inc_mm {
                        let _ = idx.ensure_fresh(false);
                    }
                    idx.data_version()
                });
                (
                    h_zl.join().unwrap_or((1, zcode_live::ZcodeLiveSnapshot::default())),
                    h_dsh.join().unwrap_or(1),
                    h_cc.join().unwrap_or(1),
                    h_cx.join().unwrap_or(1),
                    h_ag.join().unwrap_or((1, antigravity::AgLiveSnapshot::default())),
                    h_hm.join().unwrap_or((1, hermes::HermesLiveSnapshot::default())),
                    h_mm.join().unwrap_or(1),
                )
            });

        // DSH 实时流尾部追踪：必须在 ensure_dsh 之后跑，才能读到最新 running 会话列表（内部 1s 节流）
        let dsh_stream = if inc_dsh {
            self.dsh_stream.lock().ok().map(|mut tracker| {
                tracker.sync(&self.index_path, queries::now_ms(), false)
            })
        } else {
            None
        };

        let versions: Vec<(analytics::PartId, u64)> = analytics::taskbar_metric_part_ids(filter)
            .into_iter()
            .map(|pid| {
                let ver = match pid {
                    analytics::PartId::ZcodeLive => zc_ver,
                    analytics::PartId::Codex => codex_ver,
                    analytics::PartId::Dsh => dsh_ver,
                    analytics::PartId::Claude => claude_ver,
                    analytics::PartId::Antigravity => ag_ver,
                    analytics::PartId::Hermes => hm_ver,
                    analytics::PartId::Mimo => mimo_ver,
                    _ => 1,
                };
                (pid, ver)
            })
            .collect();

        let mut engine = self.analytics.lock().expect("analytics engine mutex poisoned");
        if let Err(e) = engine.sync_taskbar_partitions(&self.index_path, &versions) {
            eprintln!("[taskbar-metric] partition sync failed: {e}");
        }
        engine.set_ag_live(ag_live);
        engine.set_hm_live(hm_live);
        engine.set_zc_live(zc_live);
        engine.set_dsh_stream_snapshot_only(dsh_stream);
        engine.compute_taskbar_metrics(filter, window_sec, queries::now_ms())
    }
}

/// 一次刷新只走一个命令：14 个查询在同一个阻塞任务里跑完，避免 14 次 IPC 往返。
/// `rateWindowSec` 是顶栏实时速度的采样窗口；`rateWindowAuto=true` 时按近 15 分钟
/// 已完成请求时长 p90 自动量化到 30/60/120/180s 阶梯（与刷新周期解耦）。
#[tauri::command]
async fn get_dashboard(
    state: tauri::State<'_, AppState>,
    range: types::Range,
    source: Option<SourceFilter>,
    rate_window_sec: Option<i64>,
    rate_window_auto: Option<bool>,
    data_scope: Option<types::DataScope>,
) -> Result<types::DashboardPayload, AppError> {
    let inner = state.inner.clone();
    let filter = source.unwrap_or_default();
    let auto = rate_window_auto.unwrap_or(false);
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        inner.query_dashboard(&range, filter, rate_window_sec, auto, data_scope)
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

/// Others 轻量汇总（<1ms）：顶栏「外部调用」页签计数与 M2 60 分钟脉冲刻度带。
#[tauri::command]
async fn get_others_summary(
    state: tauri::State<'_, AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<others::OthersSummaryPayload, AppError> {
    let inner = state.inner.clone();
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let _ = inner.ensure_others(false);
        if data_scope.includes_benchmark() {
            let _ = inner.ensure_bench(false);
        }
        let conn = unified::open_index_query(&inner.index_path, SourceFilter::Others)?;
        others::query_others_summary(&conn, &range, data_scope)
            .map_err(|e| AppError::Task(e.to_string()))
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

/// Others 同表页签（方案 03）：自然波次与 SayIt 智能助手会话列表（支持筛选/排序/分页/60m 脉冲刻度）。
#[tauri::command]
async fn get_others_bursts(
    state: tauri::State<'_, AppState>,
    range: types::Range,
    page: i64,
    page_size: i64,
    filters: Option<others::OthersBurstFilters>,
    data_scope: Option<types::DataScope>,
) -> Result<others::OthersBurstsPayload, AppError> {
    let inner = state.inner.clone();
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let _ = inner.ensure_others(false);
        if data_scope.includes_benchmark() {
            let _ = inner.ensure_bench(false);
        }
        let conn = unified::open_index_query(&inner.index_path, SourceFilter::Others)?;
        others::query_others_bursts(
            &conn,
            &range,
            page,
            page_size,
            filters.as_ref(),
            &inner.pricing_path,
            data_scope,
        )
        .map_err(|e| AppError::Task(e.to_string()))
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

/// Others 单波次/单智能助手会话展开：按时间正序返回逐条调用与工具汇总。
#[tauri::command]
async fn get_others_burst_calls(
    state: tauri::State<'_, AppState>,
    range: types::Range,
    client: String,
    session_id: Option<String>,
    from_ms: i64,
    to_ms: i64,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<others::OthersCall>, AppError> {
    let inner = state.inner.clone();
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let _ = inner.ensure_others(false);
        if data_scope.includes_benchmark() {
            let _ = inner.ensure_bench(false);
        }
        let conn = unified::open_index_query(&inner.index_path, SourceFilter::Others)?;
        others::query_others_burst_calls(
            &conn,
            &range,
            &client,
            session_id.as_deref(),
            from_ms,
            to_ms,
            &inner.pricing_path,
            data_scope,
        )
        .map_err(|e| AppError::Task(e.to_string()))
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

#[tauri::command]
fn get_summary(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<types::Summary, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.summary)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_trend(
    state: tauri::State<'_, AppState>,
    range: types::Range,
    source: Option<SourceFilter>,
    granularity: Option<types::TrendGranularity>,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::TrendPoint>, AppError> {
    let inner = state.inner.clone();
    let filter = source.unwrap_or_default();
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let (versions, _) = inner.sync_all_sources(false, data_scope);
        let mut engine = inner
            .analytics
            .lock()
            .expect("analytics engine mutex poisoned");
        engine.sync_partitions(&inner.index_path, versions, data_scope)?;
        Ok(engine.query_trend(&range, filter, &inner.pricing_path, granularity))
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

#[tauri::command]
async fn get_trend_by_model(
    state: tauri::State<'_, AppState>,
    range: types::Range,
    source: Option<SourceFilter>,
    granularity: Option<types::TrendGranularity>,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::ModelTrendPoint>, AppError> {
    let inner = state.inner.clone();
    let filter = source.unwrap_or_default();
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let (versions, _) = inner.sync_all_sources(false, data_scope);
        let mut engine = inner
            .analytics
            .lock()
            .expect("analytics engine mutex poisoned");
        engine.sync_partitions(&inner.index_path, versions, data_scope)?;
        Ok(engine.query_trend_by_model(&range, filter, &inner.pricing_path, granularity))
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

#[tauri::command]
async fn get_trend_by_provider(
    state: tauri::State<'_, AppState>,
    range: types::Range,
    source: Option<SourceFilter>,
    granularity: Option<types::TrendGranularity>,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::ProviderTrendPoint>, AppError> {
    let inner = state.inner.clone();
    let filter = source.unwrap_or_default();
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let (versions, _) = inner.sync_all_sources(false, data_scope);
        let mut engine = inner
            .analytics
            .lock()
            .expect("analytics engine mutex poisoned");
        engine.sync_partitions(&inner.index_path, versions, data_scope)?;
        Ok(engine.query_trend_by_provider(&range, filter, &inner.pricing_path, granularity))
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

#[tauri::command]
fn get_models(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::ModelStat>, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.models)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_agents(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::AgentStat>, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.agents)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_monthly_trend(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::MonthPoint>, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.monthly_trend)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_projects(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::ProjectStat>, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.projects)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_providers(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::ProviderStat>, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.providers)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_requests(
    state: tauri::State<'_, AppState>,
    range: types::Range,
    page: i64,
    page_size: i64,
    source: Option<SourceFilter>,
    filters: Option<types::RequestLogFilters>,
    data_scope: Option<types::DataScope>,
) -> Result<types::RequestLogResponse, AppError> {
    let inner = state.inner.clone();
    let filter = source.unwrap_or_default();
    let filters = filters.unwrap_or_default();
    let data_scope = data_scope.unwrap_or_default();
    let page = page.max(1);
    // 分页单位是根会话:每页返回 N 个会话分组
    let page_size = page_size.clamp(5, 50);
    tauri::async_runtime::spawn_blocking(move || {
        let (versions, _) = inner.sync_all_sources(false, data_scope);
        let bench_live = inner.current_bench_live(data_scope);
        let delegations = inner.ensure_delegations(&versions);
        let native_live = data_scope.includes_native();
        let ag_live = if native_live {
            inner.poll_antigravity_live()
        } else {
            antigravity::AgLiveSnapshot::default()
        };
        let hm_live = if native_live {
            inner.poll_hermes_live()
        } else {
            hermes::HermesLiveSnapshot::default()
        };
        let zc_live = if native_live {
            inner.poll_zcode_live_snapshot()
        } else {
            zcode_live::ZcodeLiveSnapshot::default()
        };
        let now = queries::now_ms();
        let (live_summary, precomputed_page) = {
            let dsh_stream = inner.dsh_stream_snapshot(data_scope);
            let mut engine = inner
                .analytics
                .lock()
                .expect("analytics engine mutex poisoned");
            engine.sync_partitions(&inner.index_path, versions, data_scope)?;
            engine.set_delegations(delegations);
            engine.set_ag_live(ag_live);
            engine.set_hm_live(hm_live);
            engine.set_zc_live(zc_live);
            engine.set_bench_live(bench_live);
            engine.set_dsh_stream_snapshot_only(dsh_stream);
            let live = engine.query_live_sessions(filter, now);
            let page_ids = engine.query_request_log_page_ids(
                &range,
                filter,
                &filters,
                &live,
                page,
                page_size,
                now,
                Some(&inner.pricing_path),
            );
            (live, page_ids)
        };
        // 走纯索引查询连接（zcode_live_* 紧凑镜像 + idx_*_session 索引点查），彻底绕开 5GB+ zcode 主库与 44 万行全表扫
        let conn = unified::open_index_query(&inner.index_path, filter)?;
        queries::get_request_log_filtered(
            &conn,
            &range,
            page,
            page_size,
            &inner.pricing_path,
            data_scope,
            &filters,
            Some(live_summary),
            precomputed_page,
        )
        .map_err(AppError::from)
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

/// 轻量实时运行态快照（Antigravity 摘要点查 + Hermes 租约快照 + ZCode 权威子智能体快照 + 在范围源增量检查，零写盘、零分区重载；隐藏托盘时不扫盘）
#[tauri::command]
async fn get_live_sessions(
    state: tauri::State<'_, AppState>,
    source: Option<SourceFilter>,
    data_scope: Option<types::DataScope>,
) -> Result<types::LiveSessionsSummary, AppError> {
    let inner = state.inner.clone();
    let filter = source.unwrap_or_default();
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let (versions, ag_live, hm_live, zc_live, bench_live) =
            inner.sync_live_sources(filter, true, data_scope);
        let delegations = inner.ensure_delegations(&versions);
        let dsh_stream = inner.dsh_stream_snapshot(data_scope);
        let mut engine = inner
            .analytics
            .lock()
            .expect("analytics engine mutex poisoned");
        engine.sync_partitions(&inner.index_path, versions, data_scope)?;
        engine.set_delegations(delegations);
        engine.set_ag_live(ag_live);
        engine.set_hm_live(hm_live);
        engine.set_zc_live(zc_live);
        engine.set_bench_live(bench_live);
        engine.set_dsh_stream_snapshot_only(dsh_stream);
        Ok(engine.query_live_sessions(filter, queries::now_ms()))
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

/// 轻量运行态快照：实时 Token 速度 + 运行态汇总（不重算仪表盘聚合，不扫 NAS Others）
#[tauri::command]
async fn get_live_state(
    state: tauri::State<'_, AppState>,
    source: Option<SourceFilter>,
    rate_window_sec: Option<i64>,
    rate_window_auto: Option<bool>,
    data_scope: Option<types::DataScope>,
) -> Result<types::LiveStatePayload, AppError> {
    let inner = state.inner.clone();
    let filter = source.unwrap_or_default();
    let auto = rate_window_auto.unwrap_or(false);
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let payload = inner.query_live_state(filter, rate_window_sec, auto, data_scope)?;
        let eff_window = payload.token_rate.as_ref().map(|t| t.window_sec);
        inner.record_live_window(eff_window);
        // 前台正常显示：顺带导出（内部 2s 节流 + 开关检查），不增加任何额外同步；
        // 非前台（托盘/最小化/隐藏）：由后端快照循环独立驱动，这里不写以避免双写双算。
        if inner.visible.load(Ordering::Relaxed) && inner.taskbar_metric.is_enabled() {
            inner.export_taskbar_from_engine();
        }
        Ok(payload)
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

/// 界面偏好的落盘位置：与 pricing.json 同目录。
/// WebView 的 localStorage 会随数据目录清理或 dev/release 源切换而丢失，偏好走文件更稳。
fn ui_prefs_path(state: &AppState) -> std::path::PathBuf {
    state.pricing_path.with_file_name("ui-prefs.json")
}

#[tauri::command]
fn get_ui_prefs(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    let path = ui_prefs_path(&state);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}))),
        Err(_) => Ok(serde_json::json!({})),
    }
}

#[tauri::command]
fn save_ui_prefs(state: tauri::State<'_, AppState>, prefs: serde_json::Value) -> Result<(), String> {
    let path = ui_prefs_path(&state);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut prefs = prefs;
    // 开关即时生效：键缺失时保留当前内存开关（避免其他偏好保存把已关闭的快照误开）；
    // 同时回填进落盘 JSON，保证文件与运行态一致。
    let current = state.taskbar_metric.is_enabled();
    let export_enabled = taskbar_export_pref_from_value(&prefs, current);
    if let Some(obj) = prefs.as_object_mut() {
        obj.insert(
            "taskbarMetricExport".to_string(),
            serde_json::Value::Bool(export_enabled),
        );
    }
    let text = serde_json::to_string_pretty(&prefs).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| e.to_string())?;
    state.taskbar_metric.set_enabled(export_enabled);
    Ok(())
}

/// 从 ui-prefs JSON 解析任务栏快照开关；键缺失时沿用给定默认值（启动默认 true，保存时传当前开关）。
fn taskbar_export_pref_from_value(prefs: &serde_json::Value, default: bool) -> bool {
    prefs
        .get("taskbarMetricExport")
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

/// 读取 ui-prefs.json 的任务栏快照开关；缺省/损坏按默认开启处理。
fn load_taskbar_metric_export_pref(config_dir: &std::path::Path) -> bool {
    let prefs = std::fs::read_to_string(config_dir.join("ui-prefs.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    taskbar_export_pref_from_value(&prefs, true)
}

/// 读取 ui-prefs.json 的「自启动时静默收进系统托盘」偏好；缺省按默认开启处理。
fn load_autostart_silent_pref(config_dir: &std::path::Path) -> bool {
    std::fs::read_to_string(config_dir.join("ui-prefs.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|v| v.get("autostartSilent").and_then(|b| b.as_bool()))
        .unwrap_or(true)
}

#[tauri::command]
fn is_window_visible(state: tauri::State<'_, AppState>) -> bool {
    state.visible.load(Ordering::Relaxed)
}

#[tauri::command]
fn get_autostart_status(
    state: tauri::State<'_, AppState>,
) -> Result<autostart::AutostartStatus, String> {
    let default_silent = state
        .pricing_path
        .parent()
        .map(load_autostart_silent_pref)
        .unwrap_or(true);
    autostart::get_status(default_silent)
}

#[tauri::command]
fn set_autostart(enabled: bool, silent: bool) -> Result<autostart::AutostartStatus, String> {
    autostart::set_enabled(enabled, silent)
}

/// 是否属于「前台正常显示」：窗口可见、未最小化、未被系统遮蔽（如其他虚拟桌面）。
/// 注意不以「是否获得焦点」为界：副屏常驻但未聚焦时仍属正常显示，由界面心跳继续刷新。
fn foreground_display_state(is_visible: bool, is_minimized: bool, cloaked: bool) -> bool {
    is_visible && !is_minimized && !cloaked
}

/// Windows DWM 遮蔽检测：切到其他虚拟桌面或被 Shell 隐藏时 `IsWindowVisible` 仍为 true，
/// 但 DWMWA_CLOAKED 非 0，借此避免误判为前台显示。失败时按未遮蔽处理。
#[cfg(windows)]
fn is_window_cloaked(w: &tauri::WebviewWindow) -> bool {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: isize,
            dw_attribute: u32,
            pv_attribute: *mut std::ffi::c_void,
            cb_attribute: u32,
        ) -> i32;
    }
    const DWMWA_CLOAKED: u32 = 14;
    let Ok(h) = w.hwnd() else {
        return false;
    };
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            h.0 as isize,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut std::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    hr == 0 && cloaked != 0
}

#[cfg(not(windows))]
fn is_window_cloaked(_w: &tauri::WebviewWindow) -> bool {
    false
}

/// 统一核对主窗口实际呈现状态：同步 `Inner.visible`（非前台时阻断普通界面查询的索引写盘），
/// 状态翻转时发 `window-hidden` / `window-shown` 让前端暂停或恢复界面心跳，并唤醒快照后台循环。
/// 返回当前是否处于前台正常显示。
fn reconcile_main_window_visibility(app: &tauri::AppHandle, inner: &Inner) -> bool {
    let Some(w) = app.get_webview_window("main") else {
        return inner.visible.load(Ordering::Relaxed);
    };
    let is_visible = w.is_visible().unwrap_or(true);
    let is_minimized = w.is_minimized().unwrap_or(false);
    let cloaked = is_window_cloaked(&w);
    let foreground = foreground_display_state(is_visible, is_minimized, cloaked);
    let prev = inner.visible.swap(foreground, Ordering::Relaxed);
    if prev != foreground {
        if foreground {
            let _ = app.emit("window-shown", ());
        } else {
            let _ = app.emit("window-hidden", ());
        }
        inner.taskbar_metric.notify();
    }
    foreground
}

/// 任务栏快照后台驱动（单线程、纯内存调度 + 轻量采样，无任何全局索引门禁放行）：
/// - 开关关闭：线程在 Condvar 上无限期挂起（零周期唤醒、零磁盘读写），开关或窗口变化立即唤醒；
/// - 非前台正常显示（关闭到托盘、隐藏、最小化、其他虚拟桌面遮蔽）：每 2 秒独立采样并原子写盘，
///   完全不依赖 WebView 前端 IPC 或定时器；
/// - 前台正常显示：由前端 `get_live_state` 顺带导出，本线程仅以 7.5s 断流看门狗待命兜底；
///   前端一旦恢复写盘立即退出兜底，避免两份重计算。
fn spawn_taskbar_metric_loop(app: tauri::AppHandle, inner: Arc<Inner>) {
    let _ = std::thread::Builder::new()
        .name("taskbar-metric".into())
        .spawn(move || {
            let mut prev_foreground: Option<bool> = None;
            let mut next_bg_due = std::time::Instant::now();
            let mut fallback = taskbar_metric::ForegroundFallback::default();
            loop {
                if !inner.taskbar_metric.is_enabled() {
                    inner.taskbar_metric.wait_tick(taskbar_metric::SNAPSHOT_INTERVAL);
                    continue;
                }
                let foreground = reconcile_main_window_visibility(&app, &inner);
                if prev_foreground != Some(foreground) {
                    fallback.reset();
                    prev_foreground = Some(foreground);
                    if foreground {
                        // 恢复前台时前端会由 window-shown 立即补一次 get_live_state：
                        // 看门狗基线推到当前时刻，后台不抢算，只待命 7.5s 断流兜底
                        inner.taskbar_metric.note_write_baseline_now();
                    } else {
                        // 刚离开前台：立即按后端口径写一帧并进入 2s 独立节奏
                        next_bg_due = std::time::Instant::now();
                    }
                }
                if !inner.taskbar_metric.is_enabled() {
                    continue;
                }

                if !foreground {
                    let now = std::time::Instant::now();
                    if now >= next_bg_due {
                        let (rate, concurrency) = inner.compute_background_taskbar_sample();
                        inner.taskbar_metric.export(
                            rate,
                            concurrency,
                            taskbar_metric::SNAPSHOT_INTERVAL,
                            true,
                        );
                        next_bg_due = now + taskbar_metric::SNAPSHOT_INTERVAL;
                    }
                    let wait = next_bg_due
                        .saturating_duration_since(std::time::Instant::now())
                        .max(std::time::Duration::from_millis(20));
                    inner.taskbar_metric.wait_tick(wait);
                } else {
                    let last = inner.taskbar_metric.last_write_instant();
                    let seq = inner.taskbar_metric.write_seq();
                    let now = std::time::Instant::now();
                    if fallback.should_backend_write(now, last, seq) {
                        let (rate, concurrency) = inner.compute_background_taskbar_sample();
                        if inner.taskbar_metric.export(
                            rate,
                            concurrency,
                            taskbar_metric::SNAPSHOT_INTERVAL,
                            true,
                        ) {
                            let new_seq = inner.taskbar_metric.write_seq();
                            fallback.mark_backend_wrote(std::time::Instant::now(), new_seq);
                        }
                    }
                    inner.taskbar_metric.wait_tick(std::time::Duration::from_secs(1));
                }
            }
        });
}

#[cfg(test)]
mod taskbar_pref_tests {
    use super::*;

    #[test]
    fn export_pref_explicit_bool_wins_and_missing_key_preserves_current() {
        let on = serde_json::json!({ "taskbarMetricExport": true });
        let off = serde_json::json!({ "taskbarMetricExport": false });
        let unrelated = serde_json::json!({ "refreshSec": 30 });

        assert!(taskbar_export_pref_from_value(&on, false));
        assert!(!taskbar_export_pref_from_value(&off, true));
        // 保存其他偏好但未带 taskbarMetricExport 键：必须保留当前开关，绝不能擅自重置为 true
        assert!(!taskbar_export_pref_from_value(&unrelated, false));
        assert!(taskbar_export_pref_from_value(&unrelated, true));
    }

    #[test]
    fn load_pref_defaults_true_and_reads_explicit_false() {
        let dir = std::env::temp_dir().join(format!(
            "agents-dashboard-pref-test-{}-{}",
            std::process::id(),
            taskbar_metric::now_epoch_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load_taskbar_metric_export_pref(&dir));

        std::fs::write(
            dir.join("ui-prefs.json"),
            r#"{"taskbarMetricExport":false,"themeMode":"dark"}"#,
        )
        .unwrap();
        assert!(!load_taskbar_metric_export_pref(&dir));

        std::fs::write(dir.join("ui-prefs.json"), "{broken json").unwrap();
        assert!(load_taskbar_metric_export_pref(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreground_state_covers_tray_hidden_minimize_cloak_and_visible_unfocused() {
        assert!(!foreground_display_state(false, false, false)); // 关闭到托盘 / 隐藏
        assert!(!foreground_display_state(true, true, false)); // 最小化（is_visible 仍为 true）
        assert!(!foreground_display_state(true, false, true)); // 其他虚拟桌面 DWM cloaked
        assert!(foreground_display_state(true, false, false)); // 正常可见（含副屏可见但未聚焦）
    }
}

#[tauri::command]
fn get_tools(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::ToolStat>, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.tools)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_errors(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<types::ErrorStats, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.errors)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_latency(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::LatencyStat>, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.latency)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_activity(
    state: tauri::State<AppState>,
    range: types::Range,
    data_scope: Option<types::DataScope>,
) -> Result<Vec<types::HeatCell>, String> {
    let scope = data_scope.unwrap_or_default();
    state
        .query_dashboard(&range, SourceFilter::All, None, false, scope)
        .map(|p| p.activity)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_pricing(state: tauri::State<AppState>) -> Result<types::PricingConfig, String> {
    Ok((*pricing::load(&state.pricing_path)).clone())
}

#[tauri::command]
fn save_pricing(state: tauri::State<AppState>, config: types::PricingConfig) -> Result<types::PricingConfig, String> {
    let clean: types::PricingConfig = types::PricingConfig {
        display_currency: if config.display_currency.eq_ignore_ascii_case("cny") {
            "cny".to_string()
        } else {
            "usd".to_string()
        },
        usd_cny_rate: if config.usd_cny_rate > 0.0 && config.usd_cny_rate.is_finite() {
            config.usd_cny_rate
        } else {
            7.1
        },
        models: config
            .models
            .into_iter()
            .map(|(id, e)| {
                (
                    id,
                    types::PriceEntry {
                        input: pricing::clean(e.input),
                        output: pricing::clean(e.output),
                        cache_read: pricing::clean(e.cache_read),
                        cache_write: pricing::clean(e.cache_write),
                        currency: e.currency.filter(|c| !c.trim().is_empty()),
                        // 峰谷:倍率 <= 1 与缺省等价(不做峰谷区分),归一为 None;
                        // 时段窗口只裁范围不过滤,免得编辑中的半成品窗口被保存回写删掉
                        peak: e.peak.and_then(|p| {
                            if p.multiplier > 1.0 && p.multiplier.is_finite() {
                                Some(types::PeakPricing {
                                    multiplier: p.multiplier,
                                    kind: if pricing::is_off_peak_kind(&p.kind) {
                                        "offPeak".to_string()
                                    } else {
                                        "peak".to_string()
                                    },
                                    windows: p
                                        .windows
                                        .into_iter()
                                        .map(|w| types::PeakWindow {
                                            start_min: w.start_min.clamp(0, 1440),
                                            end_min: w.end_min.clamp(0, 1440),
                                        })
                                        .collect(),
                                })
                            } else {
                                None
                            }
                        }),
                        long_context: e.long_context.filter(|l| l.threshold_tokens > 0 && l.multiplier > 0.0),
                        // 不计价标记原样保留:漏掉这一行会把用户在设置页设的开关静默丢掉
                        exempt: e.exempt.filter(|v| *v),
                    },
                )
            })
            .collect(),
        seeded_sources: config.seeded_sources,
    };
    pricing::save(&state.pricing_path, &clean).map_err(|e| format!("保存失败:{e}"))?;
    Ok(clean)
}

/// 价格估算:用当前编辑中的价格(未保存也可)估算某模型在给定时间范围内的金额(美元)。
/// 范围与界面时间选择一致;口径与正式计费完全相同(逐请求 + 峰谷 + 长上下文 + 币种折算)
#[tauri::command]
async fn estimate_cost(
    state: tauri::State<'_, AppState>,
    range: types::Range,
    model_id: String,
    entry: types::PriceEntry,
    data_scope: Option<types::DataScope>,
) -> Result<f64, AppError> {
    let inner = state.inner.clone();
    let data_scope = data_scope.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let (versions, _) = inner.sync_all_sources(false, data_scope);
        let mut engine = inner
            .analytics
            .lock()
            .expect("analytics engine mutex poisoned");
        engine.sync_partitions(&inner.index_path, versions, data_scope)?;
        let mut cfg = (*pricing::load(&inner.pricing_path)).clone();
        cfg.models.insert(model_id.clone(), entry);
        Ok(engine.estimate_cost(&range, &cfg, &model_id))
    })
    .await
    .map_err(|e| AppError::Task(e.to_string()))?
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    zcode_path: String,
    dsh_root: String,
    index_path: String,
    sources: Vec<SourceStatus>,
}

#[tauri::command]
fn get_meta(state: tauri::State<AppState>) -> Meta {
    let (_, sources) = state.sync_all_sources(false, types::DataScope::All);
    let (dsh_root, index_path) = state
        .dsh
        .lock()
        .map(|i| {
            (
                i.root().display().to_string(),
                i.db_path().display().to_string(),
            )
        })
        .unwrap_or_default();
    Meta {
        zcode_path: state.zcode_path.display().to_string(),
        dsh_root,
        index_path,
        sources,
    }
}

/// 唤醒并聚焦主窗口。
/// 首次从 `--autostart` 静默托盘唤出时走 `ensure_restored_and_show` 恢复副屏/记忆几何；
/// 须在窗口显示完成后再把 `visible` 置 true 并发 `window-shown`，避免恢复尺寸期间的 `Resized` 事件误判为隐藏。
fn open_main(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let state = app.state::<AppState>();
        state
            .window_state
            .ensure_restored_and_show(&w.as_ref().window());
        state.visible.store(true, Ordering::Relaxed);
        // 前端据此恢复刷新计时器并立即补一次查询（隐藏期间不做索引/刷新）
        let _ = app.emit("window-shown", ());
        state.taskbar_metric.notify();
    }
}

/// WebView2 浏览器进程是否还活着(本进程的直接子进程 msedgewebview2.exe)。
///
/// RivaTuner/RTSS 这类 OSD 钩子会把 RTSSHooks64.dll 注入 WebView2 浏览器进程,
/// 偶发访问冲突把整个浏览器进程打崩(本机 2026-10-21 的 0xC0000005 崩溃转储确认
/// faulting module 就是 RTSSHooks64.dll)。WebView2 不会自愈,窗口就停在白屏,
/// 看门狗靠这个探活后重建窗口。
#[cfg(windows)]
fn webview2_browser_alive() -> bool {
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
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
        fn Process32FirstW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }
    const TH32CS_SNAPPROCESS: u32 = 0x2;
    let me = std::process::id();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == -1 {
            // 拿不到快照时按活着处理,避免误重建
            return true;
        }
        let mut entry: ProcessEntry32W = std::mem::zeroed();
        entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        let mut alive = false;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32_parent_process_id == me {
                    let name = String::from_utf16_lossy(&entry.sz_exe_file);
                    if name.trim_end_matches('\0').eq_ignore_ascii_case("msedgewebview2.exe") {
                        alive = true;
                        break;
                    }
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        alive
    }
}

#[cfg(not(windows))]
fn webview2_browser_alive() -> bool {
    true
}

/// 主窗口是否「窗口还在但不回消息」。
///
/// AppHangXProcB1 场景下 WebView2 进程并没有退出,只是挂起——按进程存活判定会误认为
/// 一切正常,而 Windows 已经弹出「程序未响应」的系统模态框。`IsHungAppWindow` 直接
/// 问窗口管理器,是系统自己判定挂起用的同一套依据。
#[cfg(windows)]
fn main_window_hung(hwnd: isize) -> bool {
    extern "system" {
        fn IsHungAppWindow(hwnd: isize) -> i32;
    }
    unsafe { IsHungAppWindow(hwnd) != 0 }
}

#[cfg(not(windows))]
fn main_window_hung(_hwnd: isize) -> bool {
    false
}

/// WebView2 浏览器进程崩溃或挂起后,进程内的 WebView2 环境已经死了,原地重建窗口
/// 拿不到新的浏览器进程(实测只得到一个白窗口),只能重启整个进程。
/// 重启前记一笔到配置目录,5 分钟内最多自动重启 3 次,避免崩溃循环里反复闪窗。
///
/// `reason` 区分 `crash`(浏览器进程消失)与 `hung`(进程还在但主窗口不回消息),
/// 写进 `watchdog-events.jsonl` 供事后判断;`watchdog-restarts.json` 只存时间戳,
/// 保持与旧版本兼容。
fn relaunch_after_crash(app: &tauri::AppHandle, reason: &str) {
    let dir = app.path().app_config_dir().ok();
    if let Some(dir) = &dir {
        let line = format!("{{\"at\":{},\"reason\":\"{reason}\"}}\n", now_secs());
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("watchdog-events.jsonl"))
        {
            use std::io::Write;
            let _ = f.write_all(line.as_bytes());
        }
    }
    let marker = dir.map(|d| d.join("watchdog-restarts.json"));
    if let Some(path) = &marker {
        let now = now_secs();
        let mut recent: Vec<u64> = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        recent.retain(|t| now.saturating_sub(*t) < 300);
        if recent.len() >= 3 {
            // 连续崩溃时不再重启,留给用户手动处理(或去排除 RTSS 注入)
            return;
        }
        recent.push(now);
        let _ = std::fs::write(path, serde_json::to_string(&recent).unwrap_or_default());
    }
    if let Some(state) = app.try_state::<AppState>() {
        state.window_state.flush();
    }
    if let Ok(exe) = std::env::current_exe() {
        // 新实例自己会等 1.2s(main.rs 的 --relaunch-wait),避开单实例锁的释放窗口
        let _ = std::process::Command::new(&exe).arg("--relaunch-wait").spawn();
    }
    std::process::exit(0);
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 白屏看门狗:每 2s 探一次 WebView2 浏览器进程。
///
/// 两条恢复路径:
/// - **crash**:进程消失超过 2s 且主窗口可见 → 重启(启动给 12s 宽限);
/// - **hung**:进程还在但主窗口连续 3 次(约 6s)`IsHungAppWindow` 为真 → 重启。
///   后者对应 RTSS 注入导致的 AppHangXProcB1,系统已经弹出「程序未响应」对话框,
///   而旧版看门狗按进程存活判定会一直认为正常。
///
/// 启动后 15s 内不做挂起判定,避开 WebView2 初始化期间的正常无响应;
/// 两次自动重启间隔至少 120s,5 分钟内最多 3 次。
fn spawn_webview_watchdog(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let mut seen = false;
        let mut missing_since: Option<std::time::Instant> = None;
        let mut hung_streak = 0u32;
        let mut last_recover: Option<std::time::Instant> = None;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));

            if !webview2_browser_alive() {
                if !seen && start.elapsed() < std::time::Duration::from_secs(12) {
                    continue;
                }
                let visible = app
                    .get_webview_window("main")
                    .and_then(|w| w.is_visible().ok())
                    .unwrap_or(true);
                if !visible {
                    continue;
                }
                let since = *missing_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() < std::time::Duration::from_secs(2) {
                    continue;
                }
                if last_recover.map_or(true, |t| t.elapsed() > std::time::Duration::from_secs(120)) {
                    last_recover = Some(std::time::Instant::now());
                    missing_since = None;
                    relaunch_after_crash(&app, "crash");
                }
                continue;
            }

            seen = true;
            missing_since = None;

            // 进程还在:再看主窗口是否已经挂起
            if start.elapsed() < std::time::Duration::from_secs(15) {
                continue;
            }
            let hung = app
                .get_webview_window("main")
                .and_then(|w| w.hwnd().ok())
                .map(|h| main_window_hung(h.0 as isize))
                .unwrap_or(false);
            if !hung {
                hung_streak = 0;
                continue;
            }
            hung_streak += 1;
            if hung_streak < 3 {
                continue;
            }
            let visible = app
                .get_webview_window("main")
                .and_then(|w| w.is_visible().ok())
                .unwrap_or(true);
            if !visible {
                continue;
            }
            if last_recover.map_or(true, |t| t.elapsed() > std::time::Duration::from_secs(120)) {
                last_recover = Some(std::time::Instant::now());
                hung_streak = 0;
                relaunch_after_crash(&app, "hung");
            }
        }
    });
}

pub fn run() {
    tauri::Builder::default()
        .plugin(
            // 单实例:第二个进程由插件直接结束,并把已有窗口唤回前台。
            // 不加这层会有多进程并存——各自持一份内存配置,谁保存就把自己的那份写回文件,
            // 于是"已删除的设置"会被旧实例按旧内存复活
            tauri_plugin_single_instance::init(|app, argv, _cwd| {
                // 若被重复以 `--autostart` 静默参数触发，保持原状不抢焦点弹出窗口
                if !argv.iter().any(|a| a == autostart::AUTOSTART_ARG) {
                    open_main(app);
                }
            }),
        )
        .on_window_event(|window, event| match event {
            // 拖动或缩放主窗口时更新记忆坐标并做防抖落盘；尺寸事件也覆盖最小化/还原
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                if window.label() == "main" {
                    if let Some(state) = window.app_handle().try_state::<AppState>() {
                        state.window_state.on_moved_or_resized(window);
                        if matches!(event, tauri::WindowEvent::Resized(_)) {
                            reconcile_main_window_visibility(window.app_handle(), &state);
                        }
                    }
                }
            }
            // 切虚拟桌面/焦点切换可能影响 DWM 遮蔽状态，顺带校准前后台显示标记
            tauri::WindowEvent::Focused(_) => {
                if window.label() == "main" {
                    if let Some(state) = window.app_handle().try_state::<AppState>() {
                        reconcile_main_window_visibility(window.app_handle(), &state);
                    }
                }
            }
            // 主窗口点关闭 = 先同步保存关闭瞬间的位置，再隐藏至系统托盘后台运行;退出走托盘菜单
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let state = window.app_handle().state::<AppState>();
                state.window_state.capture_and_flush(window);
                // 先停界面索引再隐藏：普通查询仍只读缓存统计；任务栏快照由后端轻量循环接管
                state.visible.store(false, Ordering::Relaxed);
                let _ = window.hide();
                // 隐藏到托盘：前端暂停刷新与 DSH 索引，唤回时再补
                let _ = window.app_handle().emit("window-hidden", ());
                state.taskbar_metric.notify();
            }
            tauri::WindowEvent::Destroyed => {
                if window.label() == "main" {
                    if let Some(state) = window.app_handle().try_state::<AppState>() {
                        state.window_state.flush();
                    }
                }
            }
            _ => {}
        })
        .setup(|app| {
            let config_dir = app.path().app_config_dir()?;
            std::fs::create_dir_all(&config_dir)?;
            let pricing_path = config_dir.join("pricing.json");
            pricing::ensure_migrated(&pricing_path);
            pricing::ensure_claude_seeded(&pricing_path);
            pricing::ensure_antigravity_seeded(&pricing_path);
            pricing::ensure_codex_seeded(&pricing_path);
            pricing::ensure_hermes_mimo_seeded(&pricing_path);

            // 不在这里建索引：App 启动阶段不做扫描；第一次查询时才补增量。
            let zcode_path = sources::zcode_db_path();
            let index_path = sources::dsh_index_path(&config_dir);
            let dsh = dsh::DshIndexer::new_multi(sources::dsh_sessions_roots(), index_path.clone());
            let claude = claude::ClaudeIndexer::new(
                sources::claude_projects_root(),
                index_path.clone(),
            );
            let antigravity = antigravity::AntigravityIndexer::new(
                sources::antigravity_roots(),
                index_path.clone(),
            );
            let codex = codex::CodexIndexer::new(sources::codex_home(), index_path.clone());
            let hermes = hermes::HermesIndexer::new(
                sources::hermes_source_dbs(&config_dir),
                index_path.clone(),
            );
            let mimo = mimo::MimoIndexer::new(sources::mimo_db_path(), index_path.clone());
            let others = others::OthersIndexer::new(config_dir.clone(), index_path.clone());
            let bench = bench::BenchIndexer::new(config_dir.clone(), index_path.clone());
            let zcode_history = zcode_history::ZcodeHistoryIndexer::new(
                zcode_path.clone(),
                index_path.clone(),
            );
            let zcode_live = zcode_live::ZcodeLiveIndexer::new(
                zcode_path.clone(),
                index_path.clone(),
            );
            let delegations = delegations::DelegationStore::new(
                delegations::default_delegations_path(&config_dir),
                index_path.clone(),
            );
            let window_state = Arc::new(window_state::WindowStateManager::new(&config_dir));
            let taskbar_metric_export = load_taskbar_metric_export_pref(&config_dir);
            let taskbar_metric_path = config_dir.join(taskbar_metric::FILE_NAME);
            let start_hidden = autostart::launched_with_autostart_arg();
            // 正式版启动时若已开启自启动且 exe 路径发生搬迁，自动同步为当前路径
            autostart::sync_registered_path_on_startup();
            app.manage(AppState {
                inner: Arc::new(Inner {
                    zcode_path,
                    index_path,
                    dsh: Mutex::new(dsh),
                    dsh_stream: Mutex::new(dsh_live_stream::DshLiveStreamTracker::new()),
                    claude: Mutex::new(claude),
                    antigravity: Mutex::new(antigravity),
                    codex: Mutex::new(codex),
                    hermes: Mutex::new(hermes),
                    mimo: Mutex::new(mimo),
                    others: Mutex::new(others),
                    bench: Mutex::new(bench),
                    zcode_history: Mutex::new(zcode_history),
                    zcode_live: Mutex::new(zcode_live),
                    delegations: Mutex::new(delegations),
                    analytics: Mutex::new(analytics::AnalyticsEngine::new()),
                    visible: AtomicBool::new(!start_hidden),
                    taskbar_metric: taskbar_metric::TaskbarMetricWriter::new(
                        taskbar_metric_path,
                        taskbar_metric_export,
                    ),
                    metric_window_sec: AtomicI64::new(30),
                    pricing_path,
                    window_state: Arc::clone(&window_state),
                }),
            });

            // 普通启动：恢复上次位置与尺寸后再显示窗口，避免默认位置首帧闪跳；
            // `--autostart` 静默开机启动：保持隐藏驻留托盘（首次点击托盘时再恢复记忆几何）
            if let Some(main_win) = app.get_webview_window("main") {
                if !start_hidden {
                    window_state.restore_and_show(&main_win.as_ref().window());
                }
                reconcile_main_window_visibility(app.handle(), &app.state::<AppState>().inner);
            }
            // 非前台（托盘/最小化/隐藏）时由后端轻量循环独立驱动任务栏快照；关闭开关时线程挂起
            spawn_taskbar_metric_loop(app.handle().clone(), app.state::<AppState>().inner.clone());

            // 菜单栏托盘:主窗口关闭隐藏后的呼回入口与显式退出
            let show_main = MenuItem::with_id(app, "show_main", "打开主窗口", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出 Agents Dashboard", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_main, &quit])?;
            TrayIconBuilder::with_id("tray")
                .icon(app.default_window_icon().expect("missing default icon").clone())
                .tooltip("Agents Dashboard")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show_main" => open_main(app),
                    "quit" => {
                        let st = app.state::<AppState>();
                        if let Some(w) = app.get_webview_window("main") {
                            st.window_state.capture_and_flush(&w.as_ref().window());
                        } else {
                            st.window_state.flush();
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    // 左键点托盘图标直接呼出/聚焦主窗口;菜单走右键
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        open_main(tray.app_handle());
                    }
                })
                .build(app)?;
            // WebView2 浏览器进程被 OSD 钩子打崩时窗口会停在白屏,看门狗负责重建
            spawn_webview_watchdog(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_dashboard,
            get_others_summary,
            get_others_bursts,
            get_others_burst_calls,
            get_summary,
            get_trend,
            get_trend_by_model,
            get_trend_by_provider,
            get_models,
            get_agents,
            get_monthly_trend,
            get_projects,
            get_providers,
            get_requests,
            get_live_sessions,
            get_live_state,
            get_ui_prefs,
            save_ui_prefs,
            is_window_visible,
            get_autostart_status,
            set_autostart,
            get_tools,
            get_errors,
            get_latency,
            get_activity,
            get_pricing,
            save_pricing,
            estimate_cost,
            get_meta
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, event| match event {
            // macOS 点 Dock 图标:唤起并聚焦主窗口
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => {
                open_main(_app);
            }
            _ => {}
        });
}


