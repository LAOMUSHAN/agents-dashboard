import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode, type UIEvent } from "react";
import { useQueryClient } from "@tanstack/react-query";
import type { AutostartStatus, DataScope, HeatCell, RateWindowMode, SourceFilter, SourceId } from "../shared/types";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { api } from "./api";
import { fmtDuration, fmtNumber, fmtTokensCompact, setUsdCnyRate } from "./format";
import { ActivityHeatmap } from "./components/ActivityHeatmap";
import { AgentStatsPanel } from "./components/AgentStatsPanel";
import { ContextComposition } from "./components/ContextComposition";
import { isPreset, useRange } from "./components/DateRangePicker";
import { Dropdown, type DropdownOption } from "./components/Dropdown";
import { ErrorPanel } from "./components/ErrorPanel";
import { InsightCard } from "./components/InsightCard";
import { LatencyPanel } from "./components/LatencyPanel";
import { ModelTrendChart, type ModelGroupingMode } from "./components/ModelTrendChart";
import { OverviewModulesPanel } from "./components/OverviewModulesPanel";
import { PricingPanel } from "./components/PricingPanel";
import {
  ProviderTable,
  type BreakdownModelMode,
  type BreakdownProviderMode,
} from "./components/ProviderTable";
import { ProviderTrendChart } from "./components/ProviderTrendChart";
import { RequestLog, type RequestLogDrillFilter } from "./components/RequestLog";
import { RequestLogSettingsPanel } from "./components/RequestLogSettingsPanel";
import { StartupSettingsPanel } from "./components/StartupSettingsPanel";
import { TaskbarMetricSettingsPanel } from "./components/TaskbarMetricSettingsPanel";
import { CommandPalette } from "./components/CommandPalette";
import { Sidebar, type SidebarGroup } from "./components/Sidebar";
import { SummaryCards } from "./components/SummaryCards";
import { TitleBar } from "./components/TitleBar";
import { TitleHintProvider } from "./components/ui/title-hint";
import { TokenRateBadge } from "./components/TokenRateBadge";
import { ToolStatsPanel } from "./components/ToolStatsPanel";
import { TrendChart } from "./components/TrendChart";
import { WasteRankPanel } from "./components/WasteRankPanel";
import type { Committed } from "./data/committed";
import { dashboardKeys, dashboardViewKey, useDashboardQuery } from "./data/dashboard";
import { useLiveStateQuery } from "./data/live";
import type { DashboardRequest, ViewRequest } from "./data/requests";
import { useDebouncedValue } from "./hooks/useDebouncedValue";
import { syncToday } from "./hooks/useTodayStart";
import { SOURCE_ORDER, isSourceFilter, scopeLabel, sourceLabel } from "./lib/sourceRegistry";
import { applySourceTheme, getThemeMode, setThemeMode, type ThemeMode } from "./theme";
import {
  defaultOverviewLayout,
  normalizeOverviewLayout,
  type OverviewLayout,
} from "./overviewModules";
import {
  ChartNoAxesColumn,
  ClipboardList,
  Contrast,
  Moon,
  RefreshCw,
  ScrollText,
  Settings,
  Stethoscope,
  Sun,
  type LucideIcon,
} from "lucide-react";

const THEME_OPTIONS: { value: ThemeMode; label: string; icon: LucideIcon }[] = [
  { value: "auto", label: "自动", icon: Contrast },
  { value: "light", label: "浅色", icon: Sun },
  { value: "dark", label: "深色", icon: Moon },
];

const REFRESH_OPTIONS = [5, 30, 60, 120];
const REFRESH_KEY = "refreshSec";
const REFRESH_DROPDOWN_OPTIONS: DropdownOption<number>[] = REFRESH_OPTIONS.map((s) => ({
  value: s,
  label: `${s} 秒`,
}));

const RATE_WINDOW_KEY = "rateWindowMode";
const SHOW_LOG_TIME_KEY = "showRequestLogTime";
const TASKBAR_METRIC_EXPORT_KEY = "taskbarMetricExport";
const AUTOSTART_SILENT_KEY = "autostartSilent";

function getInitialShowRequestLogTime(): boolean {
  return localStorage.getItem(SHOW_LOG_TIME_KEY) === "1";
}

// 任务栏实时速度快照：默认开启；偏好落盘 ui-prefs.json，localStorage 只作即时缓存
function getInitialTaskbarMetricExport(): boolean {
  return localStorage.getItem(TASKBAR_METRIC_EXPORT_KEY) !== "0";
}

// 自启动时静默收进系统托盘：默认开启；偏好落盘 ui-prefs.json，localStorage 只作即时缓存
function getInitialAutostartSilent(): boolean {
  return localStorage.getItem(AUTOSTART_SILENT_KEY) !== "0";
}

function parseRateWindowMode(v: unknown): RateWindowMode | null {
  if (v === "auto") return "auto";
  const n = Number(v);
  return n === 30 || n === 60 || n === 120 || n === 300 ? n : null;
}

function getInitialRateWindowMode(): RateWindowMode {
  return parseRateWindowMode(localStorage.getItem(RATE_WINDOW_KEY)) ?? "auto";
}

function getRefreshSec(): number {
  const v = Number(localStorage.getItem(REFRESH_KEY));
  return REFRESH_OPTIONS.includes(v) ? v : 5;
}

// 数据源范围：全部 / zcode / DSH / Claude / Antigravity；落盘 ui-prefs.json，localStorage 只作即时缓存
const SOURCE_KEY = "sourceScope";
const MODEL_TREND_GROUP_KEY = "modelTrendGrouping";
const BREAKDOWN_MODEL_GROUP_KEY = "breakdownModelGrouping";
const BREAKDOWN_PROVIDER_GROUP_KEY = "breakdownProviderGrouping";

function getInitialSource(): SourceFilter {
  const v = localStorage.getItem(SOURCE_KEY);
  return isSourceFilter(v) ? v : "all";
}

// 全局数据范围：全部 / 只看 benchmark / 只看原生调用；与数据源筛选正交，同样落盘 ui-prefs.json
const DATA_SCOPE_KEY = "dataScope";

function isDataScope(v: unknown): v is DataScope {
  return v === "all" || v === "benchmark" || v === "native";
}

function getInitialDataScope(): DataScope {
  const v = localStorage.getItem(DATA_SCOPE_KEY);
  return isDataScope(v) ? v : "all";
}

function parseBinaryGrouping(v: unknown): "raw" | "grouped" | null {
  return v === "raw" || v === "grouped" ? v : null;
}

// 内容分区:面板较多,按主题拆成标签页避免整页无限滚动。
// 侧栏按「分析 / 系统」两组呈现:前三个是同一份用量的三种切面,后两个是运行与配置。
type Tab = "overview" | "breakdown" | "health" | "log" | "settings";
type NavEntry = { value: Tab; label: string; icon: LucideIcon };
type NavGroup = { id: string; label: string; items: NavEntry[] };

const NAV_GROUPS: NavGroup[] = [
  {
    id: "analyze",
    label: "分析",
    items: [
      { value: "overview", label: "总览", icon: ChartNoAxesColumn },
      { value: "breakdown", label: "用量明细", icon: ClipboardList },
      { value: "log", label: "请求日志", icon: ScrollText },
    ],
  },
  {
    id: "system",
    label: "系统",
    items: [
      { value: "health", label: "健康与性能", icon: Stethoscope },
      { value: "settings", label: "设置", icon: Settings },
    ],
  },
];
const TABS = NAV_GROUPS.flatMap((g) => g.items);
const TAB_KEY = "activeTab";

function getInitialTab(): Tab {
  const v = localStorage.getItem(TAB_KEY);
  return TABS.some((t) => t.value === v) ? (v as Tab) : "overview";
}

export default function App() {
  // ui-prefs.json 是整文件写入：保存前先合并已有字段，避免两个设置互相覆盖
  const prefsRef = useRef<Record<string, unknown>>({});
  const savePrefs = useCallback((patch: Record<string, unknown>) => {
    prefsRef.current = { ...prefsRef.current, ...patch };
    api.saveUiPrefs(prefsRef.current).catch(() => undefined);
  }, []);

  const rangeState = useRange(savePrefs);
  const { range, hydrateRange } = rangeState;
  const [refreshSec, setRefreshSecState] = useState<number>(getRefreshSec);
  const [rateWindowMode, setRateWindowModeState] = useState<RateWindowMode>(getInitialRateWindowMode);
  const [showRequestLogTime, setShowRequestLogTimeState] = useState<boolean>(
    getInitialShowRequestLogTime,
  );
  const [taskbarMetricExport, setTaskbarMetricExportState] = useState<boolean>(
    getInitialTaskbarMetricExport,
  );
  const [autostartSilent, setAutostartSilentState] = useState<boolean>(getInitialAutostartSilent);
  const [autostartStatus, setAutostartStatus] = useState<AutostartStatus | null>(null);
  const [autostartLoading, setAutostartLoading] = useState<boolean>(false);
  const [autostartBusy, setAutostartBusy] = useState<boolean>(false);
  const [autostartError, setAutostartError] = useState<string | null>(null);
  const [source, setSource] = useState<SourceFilter>(getInitialSource);
  const [dataScope, setDataScopeState] = useState<DataScope>(getInitialDataScope);
  // 隐藏到托盘时暂停刷新与索引；唤回时补一次（启动时向后端核对真实可见态以支持 `--autostart` 静默驻留）
  const [visible, setVisible] = useState(true);
  const visibilityEventSeenRef = useRef(false);
  // 等待 ui-prefs.json 首帧回填完成再发首次查询（读本地小文件 <1ms），避免与 localStorage 不一致时触发双次全量查询
  const [prefsReady, setPrefsReady] = useState(false);
  const [themeMode, setThemeModeState] = useState<ThemeMode>(getThemeMode);
  const [tab, setTab] = useState<Tab>(getInitialTab);
  const [logDrillFilter, setLogDrillFilter] = useState<RequestLogDrillFilter | null>(null);
  const drillSeqRef = useRef(0);
  const [pricingFilter, setPricingFilter] = useState<{ onlyUnpriced?: boolean; search?: string } | null>(null);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [navCollapsedPref, setNavCollapsedPref] = useState<boolean | undefined>(undefined);
  // 总览模块的顺序与显隐；旧版的「展开更多分析」折叠按钮由设置页取代
  const [overviewLayout, setOverviewLayout] = useState<OverviewLayout>(() => defaultOverviewLayout());
  const [modelTrendGrouping, setModelTrendGroupingState] = useState<ModelGroupingMode>(
    () => parseBinaryGrouping(localStorage.getItem(MODEL_TREND_GROUP_KEY)) ?? "grouped",
  );
  const [breakdownModelGrouping, setBreakdownModelGroupingState] = useState<BreakdownModelMode>(
    () => parseBinaryGrouping(localStorage.getItem(BREAKDOWN_MODEL_GROUP_KEY)) ?? "grouped",
  );
  const [breakdownProviderGrouping, setBreakdownProviderGroupingState] =
    useState<BreakdownProviderMode>(
      () => parseBinaryGrouping(localStorage.getItem(BREAKDOWN_PROVIDER_GROUP_KEY)) ?? "grouped",
    );
  const queryClient = useQueryClient();
  // 内容列滚动容器：切页复位与顶栏发丝线都读它，不再依赖 window.scrollTo
  const mainRef = useRef<HTMLElement>(null);
  const [scrolled, setScrolled] = useState(false);

  // 请求的完整身份。控件用实时值；视图只用快照里的 request。
  // 采样窗口与刷新间隔已解耦：auto 模式按近 15m 已完成请求时长 p90 自动量化到 30/60/120/180s。
  const request = useMemo<DashboardRequest>(
    () => ({
      preset: rangeState.preset,
      range,
      customFrom: rangeState.customFrom,
      customTo: rangeState.customTo,
      source,
      dataScope,
      rateWindowSec: rateWindowMode === "auto" ? refreshSec : rateWindowMode,
      rateWindowAuto: rateWindowMode === "auto",
    }),
    [
      rangeState.preset,
      range,
      rangeState.customFrom,
      rangeState.customTo,
      source,
      dataScope,
      refreshSec,
      rateWindowMode,
    ],
  );
  const debouncedRequest = useDebouncedValue(request, 120);
  const dashboard = useDashboardQuery(debouncedRequest, {
    enabled: visible && prefsReady,
    refetchInterval: visible && prefsReady ? refreshSec * 1000 : false,
  });
  // 快照 = 请求描述 + 数据；切换范围时这里仍是上一个快照，直到新数据到达。
  const snapshot = dashboard.data;
  const payload = snapshot?.data;
  const busy = dashboard.isFetching;
  const loadError = dashboard.error ? String(dashboard.error) : null;

  const summary = payload?.summary ?? null;
  const previousSummary = payload?.previousSummary ?? null;
  const trend = payload?.trend ?? [];
  const modelTrend = payload?.modelTrend ?? [];
  const providerTrend = payload?.providerTrend ?? [];
  const models = useMemo(() => payload?.models ?? [], [payload?.models]);
  const projects = payload?.projects ?? [];
  const providers = useMemo(() => payload?.providers ?? [], [payload?.providers]);
  const tools = payload?.tools ?? [];
  const agents = payload?.agents ?? [];
  const errors = payload?.errors ?? null;
  const latency = useMemo(() => payload?.latency ?? [], [payload?.latency]);
  const activity = payload?.activity ?? [];
  const monthlyTrend = payload?.monthlyTrend ?? [];
  const sources = payload?.sources ?? [];
  const capabilities = payload?.capabilities ?? [];
  // 数据视图用已提交的请求；控件用实时值。短暂不一致是刻意的。
  const committedSource = snapshot?.request.source ?? source;
  const committedDataScope = snapshot?.request.dataScope ?? dataScope;
  const committedRange = snapshot?.request.range ?? range;
  // 运行态轻量心跳与重聚合仪表盘解耦：活跃 2 秒 / 空闲 5 秒探测，只返回速度与运行态汇总
  const liveRateWindowSec = rateWindowMode === "auto" ? refreshSec : rateWindowMode;
  const liveRateWindowAuto = rateWindowMode === "auto";
  const live = useLiveStateQuery({
    source: committedSource,
    dataScope: committedDataScope,
    rateWindowSec: liveRateWindowSec,
    rateWindowAuto: liveRateWindowAuto,
    enabled: visible && prefsReady,
  });
  const liveSummary = live.data?.liveSummary ?? payload?.liveSummary ?? null;
  const tokenRate = live.data?.tokenRate ?? payload?.tokenRate ?? null;

  // 趋势图图例用展示名；同名供应商（同一中转被两个源使用）追加来源后缀
  const providerNames = useMemo(() => {
    const counts = new Map<string, number>();
    for (const p of providers) counts.set(p.name, (counts.get(p.name) ?? 0) + 1);
    return Object.fromEntries(
      providers.map((p) => [
        p.providerId,
        (counts.get(p.name) ?? 0) > 1
          ? `${p.name} · ${sourceLabel(p.source)}`
          : p.name,
      ]),
    );
  }, [providers]);
  // 来源构成（请求/tokens）：模型行已按 (source, model) 拆分，直接汇总即可
  const sourceTotals = useMemo(() => {
    const map = new Map<string, { requests: number; tokens: number }>();
    for (const m of models) {
      const cur = map.get(m.source) ?? { requests: 0, tokens: 0 };
      cur.requests += m.requests;
      cur.tokens += m.inputTokens + m.outputTokens;
      map.set(m.source, cur);
    }
    return [...map.entries()].map(([id, v]) => ({ id, ...v }));
  }, [models]);

  const themeOpt = THEME_OPTIONS.find((o) => o.value === themeMode);

  const switchTab = useCallback(
    (t: Tab) => {
      setTab(t);
      localStorage.setItem(TAB_KEY, t);
      savePrefs({ activeTab: t });
      // 滚动发生在 main 上，window.scrollTo 不会生效；先复位再挂载新页
      mainRef.current?.scrollTo({ top: 0 });
      setScrolled(false);
    },
    [savePrefs],
  );

  // 跨页下钻：从总览/明细/健康页一键跳至请求日志并预填筛选条件
  const drillToLog = useCallback(
    (filter: RequestLogDrillFilter) => {
      drillSeqRef.current += 1;
      setLogDrillFilter({ ...filter, drillSeq: drillSeqRef.current });
      switchTab("log");
    },
    [switchTab],
  );

  // 一键直达「设置 → 模型单价」并聚焦未定价模型或指定模型
  const openPricingSettings = useCallback(
    (modelId?: string) => {
      setPricingFilter(modelId ? { search: modelId } : { onlyUnpriced: true });
      switchTab("settings");
    },
    [switchTab],
  );

  // 全局快捷键 Ctrl+K / Cmd+K 打开快捷跳转面板
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPaletteOpen((v) => !v);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // 只在「是否离开顶部」翻转时更新状态，滚动过程中不触发重渲染
  const onMainScroll = (event: UIEvent<HTMLElement>) => {
    const next = event.currentTarget.scrollTop > 2;
    setScrolled((prev) => (prev === next ? prev : next));
  };

  const setRefreshSec = (sec: number) => {
    localStorage.setItem(REFRESH_KEY, String(sec));
    setRefreshSecState(sec);
    savePrefs({ refreshSec: sec });
  };

  const setRateWindowMode = (mode: RateWindowMode) => {
    localStorage.setItem(RATE_WINDOW_KEY, String(mode));
    setRateWindowModeState(mode);
    savePrefs({ rateWindowMode: mode });
  };

  const setShowRequestLogTime = (next: boolean) => {
    localStorage.setItem(SHOW_LOG_TIME_KEY, next ? "1" : "0");
    setShowRequestLogTimeState(next);
    savePrefs({ showRequestLogTime: next });
  };

  const setTaskbarMetricExport = (next: boolean) => {
    localStorage.setItem(TASKBAR_METRIC_EXPORT_KEY, next ? "1" : "0");
    setTaskbarMetricExportState(next);
    savePrefs({ taskbarMetricExport: next });
  };

  const refreshAutostartStatus = useCallback(() => {
    setAutostartLoading(true);
    api
      .getAutostartStatus()
      .then((status) => {
        setAutostartStatus(status);
        setAutostartError(null);
        if (status.enabled) {
          localStorage.setItem(AUTOSTART_SILENT_KEY, status.silent ? "1" : "0");
          setAutostartSilentState(status.silent);
        }
      })
      .catch((err) => {
        setAutostartError(err instanceof Error ? err.message : String(err));
      })
      .finally(() => setAutostartLoading(false));
  }, []);

  const effectiveAutostartSilent = autostartStatus?.enabled
    ? autostartStatus.silent
    : autostartSilent;

  const toggleAutostartEnabled = (nextEnabled: boolean) => {
    if (autostartBusy) return;
    setAutostartBusy(true);
    setAutostartError(null);
    const silentArg = effectiveAutostartSilent;
    api
      .setAutostart(nextEnabled, silentArg)
      .then((nextStatus) => {
        setAutostartStatus(nextStatus);
        localStorage.setItem(AUTOSTART_SILENT_KEY, silentArg ? "1" : "0");
        setAutostartSilentState(silentArg);
        savePrefs({ autostartSilent: silentArg });
      })
      .catch((err) => {
        setAutostartError(err instanceof Error ? err.message : String(err));
      })
      .finally(() => setAutostartBusy(false));
  };

  const toggleAutostartSilent = (nextSilent: boolean) => {
    localStorage.setItem(AUTOSTART_SILENT_KEY, nextSilent ? "1" : "0");
    setAutostartSilentState(nextSilent);
    savePrefs({ autostartSilent: nextSilent });
    // 自启动当前处于生效状态时，立即刷新注册表中的 `--autostart` 参数
    if (!autostartStatus?.enabled || autostartStatus.devMode || autostartBusy) return;
    setAutostartBusy(true);
    setAutostartError(null);
    api
      .setAutostart(true, nextSilent)
      .then((nextStatus) => setAutostartStatus(nextStatus))
      .catch((err) => {
        setAutostartError(err instanceof Error ? err.message : String(err));
      })
      .finally(() => setAutostartBusy(false));
  };

  const setSourceScope = (v: SourceFilter) => {
    setSource(v);
    localStorage.setItem(SOURCE_KEY, v);
    savePrefs({ sourceScope: v });
  };

  const setDataScope = (v: DataScope) => {
    setDataScopeState(v);
    localStorage.setItem(DATA_SCOPE_KEY, v);
    savePrefs({ dataScope: v });
  };

  const updateOverviewLayout = (next: OverviewLayout) => {
    setOverviewLayout(next);
    savePrefs({ overviewModules: next });
  };

  const setModelTrendGrouping = (next: ModelGroupingMode) => {
    localStorage.setItem(MODEL_TREND_GROUP_KEY, next);
    setModelTrendGroupingState(next);
    savePrefs({ modelTrendGrouping: next });
  };

  const setBreakdownModelGrouping = (next: BreakdownModelMode) => {
    localStorage.setItem(BREAKDOWN_MODEL_GROUP_KEY, next);
    setBreakdownModelGroupingState(next);
    savePrefs({ breakdownModelGrouping: next });
  };

  const setBreakdownProviderGrouping = (next: BreakdownProviderMode) => {
    localStorage.setItem(BREAKDOWN_PROVIDER_GROUP_KEY, next);
    setBreakdownProviderGroupingState(next);
    savePrefs({ breakdownProviderGrouping: next });
  };

  // 全部界面偏好统一以 ui-prefs.json 为准（localStorage 只作首屏即时缓存），
  // 并同步查询主窗口初始可见态（支持 `--autostart` 静默托盘启动保持前端零查询）
  useEffect(() => {
    Promise.all([
      api.getUiPrefs().catch(() => ({}) as Record<string, unknown>),
      api.isWindowVisible().catch(() => true),
    ])
      .then(([prefs, initialVisible]) => {
        if (!visibilityEventSeenRef.current) {
          setVisible(initialVisible);
        }
        prefsRef.current = prefs;
        const v = Number(prefs.refreshSec);
        if (REFRESH_OPTIONS.includes(v)) {
          localStorage.setItem(REFRESH_KEY, String(v));
          setRefreshSecState(v);
        }
        const rwm = parseRateWindowMode(prefs.rateWindowMode);
        if (rwm !== null) {
          localStorage.setItem(RATE_WINDOW_KEY, String(rwm));
          setRateWindowModeState(rwm);
        }
        if (typeof prefs.showRequestLogTime === "boolean") {
          localStorage.setItem(SHOW_LOG_TIME_KEY, prefs.showRequestLogTime ? "1" : "0");
          setShowRequestLogTimeState(prefs.showRequestLogTime);
        }
        if (typeof prefs.taskbarMetricExport === "boolean") {
          localStorage.setItem(TASKBAR_METRIC_EXPORT_KEY, prefs.taskbarMetricExport ? "1" : "0");
          setTaskbarMetricExportState(prefs.taskbarMetricExport);
        }
        if (typeof prefs.autostartSilent === "boolean") {
          localStorage.setItem(AUTOSTART_SILENT_KEY, prefs.autostartSilent ? "1" : "0");
          setAutostartSilentState(prefs.autostartSilent);
        }
        const s = prefs.sourceScope;
        if (isSourceFilter(s)) {
          localStorage.setItem(SOURCE_KEY, s);
          setSource(s);
        }
        const ds = prefs.dataScope;
        if (isDataScope(ds)) {
          localStorage.setItem(DATA_SCOPE_KEY, ds);
          setDataScopeState(ds);
        }
        const tm = prefs.themeMode;
        if (tm === "auto" || tm === "light" || tm === "dark") {
          setThemeMode(tm);
          setThemeModeState(tm);
        }
        const activeTab = prefs.activeTab;
        if (typeof activeTab === "string" && TABS.some((t) => t.value === activeTab)) {
          localStorage.setItem(TAB_KEY, activeTab);
          setTab(activeTab as Tab);
        }
        if (typeof prefs.navCollapsed === "boolean") {
          setNavCollapsedPref(prefs.navCollapsed);
        }
        if (isPreset(prefs.rangePreset)) {
          const custom =
            prefs.rangeCustom && typeof prefs.rangeCustom === "object"
              ? (prefs.rangeCustom as { from?: string; to?: string })
              : null;
          hydrateRange(prefs.rangePreset, custom);
        }
        setOverviewLayout(normalizeOverviewLayout(prefs.overviewModules));
        const mtg = parseBinaryGrouping(prefs.modelTrendGrouping);
        if (mtg) {
          localStorage.setItem(MODEL_TREND_GROUP_KEY, mtg);
          setModelTrendGroupingState(mtg);
        }
        const bmg = parseBinaryGrouping(prefs.breakdownModelGrouping);
        if (bmg) {
          localStorage.setItem(BREAKDOWN_MODEL_GROUP_KEY, bmg);
          setBreakdownModelGroupingState(bmg);
        }
        const bpg = parseBinaryGrouping(prefs.breakdownProviderGrouping);
        if (bpg) {
          localStorage.setItem(BREAKDOWN_PROVIDER_GROUP_KEY, bpg);
          setBreakdownProviderGroupingState(bpg);
        }
      })
      .catch(() => undefined)
      .finally(() => setPrefsReady(true));
  }, [hydrateRange]);

  // 托盘隐藏/唤回：隐藏时停掉刷新与 DSH 索引，唤回立即补一次。
  // App 退出后进程结束，不会留下任何后台活动。
  useEffect(() => {
    let unHide: UnlistenFn | undefined;
    let unShow: UnlistenFn | undefined;
    listen("window-hidden", () => {
      visibilityEventSeenRef.current = true;
      setVisible(false);
    })
      .then((u) => (unHide = u))
      .catch(() => undefined);
    listen("window-shown", () => {
      visibilityEventSeenRef.current = true;
      setVisible(true);
      // WebView 在托盘里可能被挂起，零点定时器不保证按时触发；
      // 唤回时先校时，再让查询按新的日界重取。
      syncToday();
      void queryClient.invalidateQueries({ queryKey: dashboardKeys.all });
    })
      .then((u) => (unShow = u))
      .catch(() => undefined);
    return () => {
      unHide?.();
      unShow?.();
    };
  }, [queryClient]);

  // 进入设置页或窗口重新获得焦点时，从系统注册表刷新开机自启动状态，
  // 确保用户在 Windows 任务管理器里禁用/启用后界面即时同步。
  useEffect(() => {
    if (tab !== "settings" || !visible) return;
    refreshAutostartStatus();
    const onFocus = () => refreshAutostartStatus();
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [tab, visible, refreshAutostartStatus]);

  // 汇率：金额统一以美元存储，各费用单元格再按该行价格表的币种换算。
  // 保存价格时 PricingPanel 会直接刷新模块级汇率；这里只负责启动时取一次。
  useEffect(() => {
    api
      .pricing()
      .then((cfg) => setUsdCnyRate(cfg.usdCnyRate))
      .catch(() => undefined);
  }, []);

  const setTheme = (mode: ThemeMode) => {
    setThemeMode(mode);
    setThemeModeState(mode);
    savePrefs({ themeMode: mode });
  };

  // 侧栏数据源行尾：各来源在区间内的总 Token。后端按未筛选口径返回，
  // 切到单一来源后其余来源的数字仍然真实，可以直接横向比较
  const sourceTokens = useMemo<Record<string, number> | null>(() => {
    if (!payload) return null;
    const map: Record<string, number> = {};
    for (const t of payload.sourceTotals ?? []) {
      map[t.source] = t.inputTokens + t.outputTokens;
    }
    return map;
  }, [payload]);

  // 选中「全部」时，主题色跟随当前时间范围内 Token 用量最高的 Agent；
  // 区间无用量或首屏尚未返回时回退中性钛灰 ("all")。
  const dominantSource = useMemo<SourceId | null>(() => {
    if (!sourceTokens) return null;
    let bestId: SourceId | null = null;
    let bestTokens = 0;
    for (const id of SOURCE_ORDER) {
      const tokens = sourceTokens[id] ?? 0;
      if (tokens > bestTokens) {
        bestTokens = tokens;
        bestId = id;
      }
    }
    return bestId;
  }, [sourceTokens]);

  const themeSource: SourceFilter = source === "all" ? dominantSource ?? "all" : source;

  // 切换数据源或时间范围导致主导 Agent 变化时，同步全局强调色主题（各 Agent 固定身份色徽标不受影响）
  useEffect(() => {
    applySourceTheme(themeSource);
  }, [themeSource]);

  const liveSources = useMemo(() => {
    const set = new Set<string>();
    for (const s of liveSummary?.sessions ?? []) {
      if (s.participantSources && s.participantSources.length > 0) {
        for (const ps of s.participantSources) set.add(ps);
      } else if (s.source) {
        set.add(s.source);
      }
      for (const sub of s.subagents ?? []) {
        if (sub.source) set.add(sub.source);
      }
    }
    return set;
  }, [liveSummary]);

  const activeThreads = liveSummary?.totalActiveThreads ?? 0;

  // 侧栏行尾指标：每页在当前范围下的一个主数值，口径与页面内一致；有活跃线程时请求日志突出显示运行数
  const navMetrics = useMemo<Record<string, string | null>>(() => {
    const tokens = (summary?.inputTokens ?? 0) + (summary?.outputTokens ?? 0);
    const modelCount = new Set(models.map((m) => m.modelId)).size;
    const latencyRows = latency.filter((l) => l.requests > 0 && l.avgMs != null);
    const latencyRequests = latencyRows.reduce((sum, l) => sum + l.requests, 0);
    // 总体平均延迟 = 各模型平均值按请求数加权，不能拿各模型 P95 再平均
    const avgLatency =
      latencyRequests > 0
        ? latencyRows.reduce((sum, l) => sum + (l.avgMs as number) * l.requests, 0) / latencyRequests
        : null;
    return {
      overview: tokens > 0 ? `${fmtTokensCompact(tokens)} tok` : null,
      breakdown: modelCount > 0 ? `${modelCount} 模型` : null,
      log:
        activeThreads > 0
          ? `${activeThreads} 运行中`
          : summary && summary.requests > 0
            ? `${fmtNumber(summary.requests)} 条`
            : null,
      health: avgLatency != null ? `平均 ${fmtDuration(avgLatency)}` : null,
    };
  }, [summary, models, latency, activeThreads]);

  const navGroups: SidebarGroup[] = NAV_GROUPS.map((group) => ({
    id: group.id,
    label: group.label,
    items: group.items.map((item) => ({
      value: item.value,
      label: item.label,
      icon: item.icon,
      metric: navMetrics[item.value] ?? null,
      metricAccent: item.value === "log" && activeThreads > 0,
      // 导航只表达「有错误信号」；具体数量留在健康页，避免行尾挂一个会被误读的累计数
      alert: item.value === "health" ? (errors?.error ?? 0) > 0 : false,
      alertHint: item.value === "health" ? "区间内有错误请求，打开查看明细" : undefined,
    })),
  }));

  const currentTab = TABS.find((t) => t.value === tab) ?? TABS[0];
  const TAB_HINTS: Record<Tab, string> = {
    overview: "区间用量、费用与健康度",
    breakdown: "按供应商 / 模型 / 项目拆解",
    health: "错误、延迟与工具调用",
    log: "按会话分组的请求明细",
    settings: "总览模块与计费规则",
  };

  return (
    <div className="flex h-screen overflow-hidden bg-background text-foreground">
      <Sidebar
        groups={navGroups}
        active={tab}
        onSelect={(value) => switchTab(value as Tab)}
        version={__APP_VERSION__}
        scope={source}
        onScopeChange={setSourceScope}
        dataScope={dataScope}
        onDataScopeChange={setDataScope}
        range={rangeState}
        sourceTokens={sourceTokens}
        liveSources={liveSources}
        collapsedPref={navCollapsedPref}
        onCollapsedPersist={(collapsed) => savePrefs({ navCollapsed: collapsed })}
        status={{
          scopeLabel: scopeLabel(source),
          sources,
          refreshSec,
          updatedAt: dashboard.dataUpdatedAt || undefined,
          busy,
        }}
      />

      {/* 顶栏属于内容列：与侧栏顶行同为 44px、共用同一块底色，窗口左侧只有侧栏一个身份区 */}
      <div className="flex min-w-0 flex-1 flex-col">
        <TitleBar
          title={currentTab.label}
          hint={TAB_HINTS[tab]}
          busy={busy}
          scrolled={scrolled}
        >
          <TokenRateBadge
            rate={tokenRate}
            rateIntervalSec={live.intervalSec}
            rateWindowMode={rateWindowMode}
            onRateWindowModeChange={setRateWindowMode}
            scope={committedSource}
            dataScope={committedDataScope}
            sources={sources}
            pending={live.isPending}
          />
          <Dropdown
            value={refreshSec}
            options={REFRESH_DROPDOWN_OPTIONS}
            onChange={setRefreshSec}
            icon={RefreshCw}
            title="定时刷新"
          />
          <Dropdown
            value={themeMode}
            options={THEME_OPTIONS}
            onChange={setTheme}
            icon={themeOpt?.icon}
            title="主题(自动跟随系统)"
          />
        </TitleBar>

        <main
          ref={mainRef}
          onScroll={onMainScroll}
          className="app-main-scroll min-h-0 flex-1 overflow-y-auto"
        >
          <div className="mx-auto flex max-w-[1680px] flex-col gap-4 px-5 pb-16 pt-4">
            {loadError && (
              <div
                role="alert"
                className="flex items-start gap-2 rounded-panel border border-danger/25 bg-danger/8 px-4 py-3 text-[12px] leading-relaxed text-danger"
              >
                <span className="font-semibold">数据加载失败</span>
                <span className="min-w-0 break-words text-danger/90">{loadError}</span>
              </div>
            )}
            {sources
              .filter((s) => !s.available)
              .map((s) => (
                <div
                  key={s.id}
                  role="status"
                  className="flex items-start gap-2 rounded-panel border border-warn/25 bg-warn/8 px-4 py-3 text-[12px] leading-relaxed text-warn"
                >
                  <span className="font-semibold">{s.label} 不可用</span>
                  <span className="min-w-0 break-words text-warn/90">
                    {s.error ?? "该数据源当前没有可用数据；全部范围只显示另一个源。"}
                  </span>
                </div>
              ))}

            {/* 切页只重挂载这一层：入场淡入上浮，后台刷新与范围变化不会重播 */}
            <div key={tab} className="tab-enter flex flex-col gap-4">
              {tab === "overview" && (
                <>
                  {overviewLayout.visible.map((id) => {
                    let node: ReactNode = null;
                    switch (id) {
                      case "insight":
                        node = (
                          <InsightCard
                            summary={summary}
                            models={models}
                            providers={providers}
                            sourceTotals={sourceTotals}
                            onOpenUnpriced={() => openPricingSettings()}
                            onDrillCollab={() => drillToLog({ collabOnly: true })}
                          />
                        );
                        break;
                      case "summary":
                        node = (
                          <SummaryCards
                            summary={summary}
                            previousSummary={previousSummary}
                            trend={trend}
                            capabilities={capabilities}
                            source={committedSource}
                            onOpenUnpriced={() => openPricingSettings()}
                          />
                        );
                        break;
                      case "trend":
                        node = (
                          <TrendChart
                            points={trend}
                            monthly={monthlyTrend}
                            request={snapshot?.request ?? request}
                            dataUpdatedAt={dashboard.dataUpdatedAt}
                            onDrillToLog={drillToLog}
                          />
                        );
                        break;
                      case "modelTrend":
                        node = (
                          <ModelTrendChart
                            points={modelTrend}
                            models={models}
                            request={snapshot?.request ?? request}
                            dataUpdatedAt={dashboard.dataUpdatedAt}
                            grouping={modelTrendGrouping}
                            onGroupingChange={setModelTrendGrouping}
                            onDrillToLog={drillToLog}
                          />
                        );
                        break;
                      case "providerTrend":
                        node = (
                          <ProviderTrendChart
                            points={providerTrend}
                            names={providerNames}
                            providers={providers}
                            request={snapshot?.request ?? request}
                            dataUpdatedAt={dashboard.dataUpdatedAt}
                            onDrillToLog={drillToLog}
                          />
                        );
                        break;
                      case "context":
                        node = <ContextComposition summary={summary} tools={tools} />;
                        break;
                      case "activity": {
                        // 视图的形状/标签只从快照的 request 推导；key 变才重挂载，
                        // 因此入场动画一定发生在数据到齐之后，后台刷新不会重播。
                        const activityRequest = snapshot?.request ?? request;
                        const activitySnapshot: Committed<ViewRequest, HeatCell[]> = {
                          request: activityRequest,
                          data: activity,
                        };
                        node = (
                          <ActivityHeatmap
                            key={dashboardViewKey(activityRequest)}
                            snapshot={activitySnapshot}
                            pending={dashboard.isPlaceholderData && dashboard.isFetching}
                            dataUpdatedAt={dashboard.dataUpdatedAt}
                            onDrillToLog={drillToLog}
                          />
                        );
                        break;
                      }
                      case "agents":
                        node = <AgentStatsPanel stats={agents} />;
                        break;
                      case "waste":
                        node = (
                          <WasteRankPanel
                            projects={projects}
                            models={models}
                            providers={providers}
                            onDrillToLog={drillToLog}
                          />
                        );
                        break;
                    }
                    return (
                      <div key={id} className="contents">
                        {node}
                      </div>
                    );
                  })}
                  {overviewLayout.visible.length === 0 && (
                    <div className="rounded-panel border border-dashed border-border bg-card/40 px-6 py-10 text-center">
                      <p className="text-[13px] font-medium text-foreground">总览模块已全部隐藏</p>
                      <p className="mt-1 text-[11px] text-muted-foreground">
                        在「设置 → 总览模块」里把需要的模块拖回展示区。
                      </p>
                      <button
                        type="button"
                        onClick={() => switchTab("settings")}
                        className="mt-3 inline-flex h-7 items-center gap-1.5 rounded-full border border-border/70 bg-accent/40 px-3 text-[11px] font-medium text-foreground transition-colors hover:bg-accent"
                      >
                        <Settings size={12} />
                        去设置
                      </button>
                    </div>
                  )}
                </>
              )}

              {tab === "breakdown" && (
                <ProviderTable
                  stats={providers}
                  models={models}
                  projects={projects}
                  source={committedSource}
                  modelGrouping={breakdownModelGrouping}
                  onModelGroupingChange={setBreakdownModelGrouping}
                  providerGrouping={breakdownProviderGrouping}
                  onProviderGroupingChange={setBreakdownProviderGrouping}
                  onDrillToLog={drillToLog}
                  onOpenPricing={openPricingSettings}
                />
              )}

              {tab === "health" && (
                <>
                  <div className="grid-2">
                    <ErrorPanel stats={errors} />
                    <LatencyPanel stats={latency} capabilities={capabilities} />
                  </div>
                  <ToolStatsPanel
                    stats={tools}
                    partialCancelled={capabilities.includes("toolCancelled")}
                  />
                </>
              )}

              {tab === "log" && (
                <RequestLog
                  range={debouncedRequest.range}
                  source={debouncedRequest.source}
                  dataScope={debouncedRequest.dataScope}
                  refreshSec={refreshSec}
                  visible={visible}
                  prefsReady={prefsReady}
                  showTime={showRequestLogTime}
                  dashboardLiveSummary={liveSummary}
                  dashboardLiveSource={committedSource}
                  dashboardLiveScope={committedDataScope}
                  drillFilter={logDrillFilter}
                  onUpdateDrillFilter={setLogDrillFilter}
                  onClearDrillFilter={() => setLogDrillFilter(null)}
                  onSwitchSource={setSourceScope}
                  onSwitchToAllCollab={(targetSessionId) => {
                    setSourceScope("all");
                    drillToLog({ sessionId: targetSessionId });
                  }}
                />
              )}

              {tab === "settings" && (
                <>
                  <RequestLogSettingsPanel
                    showTime={showRequestLogTime}
                    onChange={setShowRequestLogTime}
                  />
                  <TaskbarMetricSettingsPanel
                    enabled={taskbarMetricExport}
                    onChange={setTaskbarMetricExport}
                  />
                  <StartupSettingsPanel
                    status={autostartStatus}
                    silent={effectiveAutostartSilent}
                    loading={autostartLoading && autostartStatus === null}
                    busy={autostartBusy}
                    error={autostartError}
                    onToggleEnabled={toggleAutostartEnabled}
                    onToggleSilent={toggleAutostartSilent}
                  />
                  <OverviewModulesPanel layout={overviewLayout} onChange={updateOverviewLayout} />
                  <PricingPanel
                    range={committedRange}
                    dataScope={committedDataScope}
                    models={models}
                    initialFilter={pricingFilter}
                    onSaved={() => {
                      void queryClient.invalidateQueries({ queryKey: dashboardKeys.all });
                    }}
                  />
                </>
              )}
            </div>
          </div>
        </main>
      </div>
      <TitleHintProvider />
      <CommandPalette
        open={paletteOpen}
        onClose={() => setPaletteOpen(false)}
        models={models}
        projects={projects}
        activeThreads={activeThreads}
        unpricedCount={summary?.unpricedModels.length ?? 0}
        onSwitchTab={switchTab}
        onSwitchSource={setSourceScope}
        dataScope={dataScope}
        onSwitchDataScope={setDataScope}
        onDrillToLog={drillToLog}
        onOpenUnpriced={openPricingSettings}
      />
    </div>
  );
}


