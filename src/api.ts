import { invoke } from "@tauri-apps/api/core";
import type {
  AgentStat,
  AutostartStatus,
  DashboardPayload,
  DataScope,
  ErrorStats,
  HeatCell,
  LatencyStat,
  LiveSessionsSummary,
  LiveStatePayload,
  ModelStat,
  ModelTrendPoint,
  OthersBurstFilters,
  OthersBurstsPayload,
  OthersCall,
  OthersSummaryPayload,
  PriceEntry,
  PricingConfig,
  ProjectStat,
  ProviderStat,
  ProviderTrendPoint,
  RequestLogFilters,
  RequestLogResponse,
  SourceFilter,
  Summary,
  ToolStat,
  MonthPoint,
  TrendGranularity,
  TrendPoint,
} from "../shared/types";

export interface Range {
  from?: number;
  to?: number;
  /**
   * 相对窗口（小时）：调用时才展开成 [now - h, now]。
   * 「24小时」用它保持滚动，同时让查询身份（key）稳定，不随每分钟的 now 变化。
   */
  lastHours?: number;
}

/** 展开相对窗口；两端都在调用时取 now，跨度正好 h 小时，分桶/分页口径才稳定 */
function resolveRange(range: Range): { from?: number; to?: number } {
  if (!range.lastHours) return range;
  const to = Date.now();
  return { from: to - range.lastHours * 3_600_000, to };
}

// 数据查询走 Tauri invoke(Rust + rusqlite 只读直查),不再有 HTTP 后端
// dataScope: "all" | "benchmark" | "native"；与 source（数据源）筛选正交。
// 后端命令统一以 camelCase 的可选参数 dataScope 接收；缺省 "all"。
export const api = {
  // 一次刷新只打一个命令:14 组面板数据在同一个数据库快照里返回
  // source: "all" | "zcode" | "dsh" | "claude" | ...；缺省全部
  // rateWindowSec: 顶栏实时速度的采样窗口（秒）；rateWindowAuto=true 时由后端按近 15m p90 自动适配
  dashboard: (
    range: Range,
    source: SourceFilter = "all",
    rateWindowSec?: number,
    rateWindowAuto?: boolean,
    dataScope: DataScope = "all",
  ) =>
    invoke<DashboardPayload>("get_dashboard", {
      range: resolveRange(range),
      source,
      rateWindowSec,
      rateWindowAuto,
      dataScope,
    }),
  summary: (range: Range, dataScope: DataScope = "all") =>
    invoke<Summary>("get_summary", { range: resolveRange(range), dataScope }),
  trend: (
    range: Range,
    source: SourceFilter = "all",
    granularity?: TrendGranularity,
    dataScope: DataScope = "all",
  ) =>
    invoke<TrendPoint[]>("get_trend", {
      range: resolveRange(range),
      source,
      granularity,
      dataScope,
    }),
  modelTrend: (
    range: Range,
    source: SourceFilter = "all",
    granularity?: TrendGranularity,
    dataScope: DataScope = "all",
  ) =>
    invoke<ModelTrendPoint[]>("get_trend_by_model", {
      range: resolveRange(range),
      source,
      granularity,
      dataScope,
    }),
  providerTrend: (
    range: Range,
    source: SourceFilter = "all",
    granularity?: TrendGranularity,
    dataScope: DataScope = "all",
  ) =>
    invoke<ProviderTrendPoint[]>("get_trend_by_provider", {
      range: resolveRange(range),
      source,
      granularity,
      dataScope,
    }),
  models: (range: Range, dataScope: DataScope = "all") =>
    invoke<ModelStat[]>("get_models", { range: resolveRange(range), dataScope }),
  projects: (range: Range, dataScope: DataScope = "all") =>
    invoke<ProjectStat[]>("get_projects", { range: resolveRange(range), dataScope }),
  providers: (range: Range, dataScope: DataScope = "all") =>
    invoke<ProviderStat[]>("get_providers", { range: resolveRange(range), dataScope }),
  // 分页单位是根会话:每页返回 N 个主会话(含其子代理请求与服务端筛选)
  requests: (
    range: Range,
    page: number,
    pageSize = 10,
    source: SourceFilter = "all",
    filters?: RequestLogFilters,
    dataScope: DataScope = "all",
  ) =>
    invoke<RequestLogResponse>("get_requests", {
      range: resolveRange(range),
      page,
      pageSize,
      source,
      filters: filters ?? null,
      dataScope,
    }),
  liveSessions: (source: SourceFilter = "all", dataScope: DataScope = "all") =>
    invoke<LiveSessionsSummary>("get_live_sessions", { source, dataScope }),
  /** 轻量运行态快照：实时速度 + 运行态汇总，不重算仪表盘聚合（2 秒自适应心跳） */
  liveState: (
    source: SourceFilter = "all",
    rateWindowSec?: number,
    rateWindowAuto?: boolean,
    dataScope: DataScope = "all",
  ) =>
    invoke<LiveStatePayload>("get_live_state", {
      source,
      rateWindowSec,
      rateWindowAuto,
      dataScope,
    }),
  // Others 同表页签（方案 03 + M2）：轻量汇总（<1ms）/ 自然波次分页 / 单波次展开逐条
  othersSummary: (range: Range, dataScope: DataScope = "all") =>
    invoke<OthersSummaryPayload>("get_others_summary", {
      range: resolveRange(range),
      dataScope,
    }),
  othersBursts: (
    range: Range,
    page: number,
    pageSize = 20,
    filters?: OthersBurstFilters,
    dataScope: DataScope = "all",
  ) =>
    invoke<OthersBurstsPayload>("get_others_bursts", {
      range: resolveRange(range),
      page,
      pageSize,
      filters: filters ?? null,
      dataScope,
    }),
  othersBurstCalls: (
    range: Range,
    client: string,
    sessionId: string | null,
    fromMs: number,
    toMs: number,
    dataScope: DataScope = "all",
  ) =>
    invoke<OthersCall[]>("get_others_burst_calls", {
      range: resolveRange(range),
      client,
      sessionId,
      fromMs,
      toMs,
      dataScope,
    }),
  // 界面偏好：与 pricing.json 同目录的 ui-prefs.json，跨 dev/release 与数据清理都稳定
  getUiPrefs: () => invoke<Record<string, unknown>>("get_ui_prefs"),
  saveUiPrefs: (prefs: Record<string, unknown>) => invoke<void>("save_ui_prefs", { prefs }),
  isWindowVisible: () => invoke<boolean>("is_window_visible"),
  getAutostartStatus: () => invoke<AutostartStatus>("get_autostart_status"),
  setAutostart: (enabled: boolean, silent: boolean) =>
    invoke<AutostartStatus>("set_autostart", { enabled, silent }),
  tools: (range: Range, dataScope: DataScope = "all") =>
    invoke<ToolStat[]>("get_tools", { range: resolveRange(range), dataScope }),
  agents: (range: Range, dataScope: DataScope = "all") =>
    invoke<AgentStat[]>("get_agents", { range: resolveRange(range), dataScope }),
  errors: (range: Range, dataScope: DataScope = "all") =>
    invoke<ErrorStats>("get_errors", { range: resolveRange(range), dataScope }),
  latency: (range: Range, dataScope: DataScope = "all") =>
    invoke<LatencyStat[]>("get_latency", { range: resolveRange(range), dataScope }),
  activity: (range: Range, dataScope: DataScope = "all") =>
    invoke<HeatCell[]>("get_activity", { range: resolveRange(range), dataScope }),
  monthlyTrend: (range: Range, dataScope: DataScope = "all") =>
    invoke<MonthPoint[]>("get_monthly_trend", { range: resolveRange(range), dataScope }),
  pricing: () => invoke<PricingConfig>("get_pricing"),
  savePricing: (config: PricingConfig) => invoke<PricingConfig>("save_pricing", { config }),
  // 价格估算:传当前编辑中的价格(未保存也可),后端按逐请求口径算该模型在范围内的金额(美元)
  estimateCost: (
    modelId: string,
    entry: PriceEntry,
    range: Range,
    dataScope: DataScope = "all",
  ) =>
    invoke<number>("estimate_cost", {
      range: resolveRange(range),
      modelId,
      entry,
      dataScope,
    }),
};
