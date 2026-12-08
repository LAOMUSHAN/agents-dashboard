import {
  Fragment,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
} from "react";
import { keepPreviousData, useInfiniteQuery, useQuery } from "@tanstack/react-query";
import type {
  LiveSessionStatus,
  LiveSessionsSummary,
  RequestGroup,
  RequestLogFilters,
  RequestRow,
  SourceFilter,
  StepToolSummary,
} from "../../shared/types";
import { api, type Range } from "../api";
import {
  fmtDuration,
  fmtNumber,
  fmtSeconds,
  fmtSpeed,
  fmtTokens,
  isCnyCurrency,
  moneyRate,
} from "../format";
import { sourceColorVar } from "@/lib/sourceRegistry";
import { ChevronDown, ChevronRight, GitBranch, ScrollText, X } from "lucide-react";
import { Panel } from "./ui/panel";
import { Hint, HintText } from "./ui/hint";
import { Segmented } from "./ui/segmented";
import { SearchInput } from "./ui/search-input";
import { SourceDot } from "./SourceBadge";
import { StatusDot, type StatusKind } from "./ui/status-dot";
import { HitRatePill, StackBar, Waterfall } from "./ui/data-viz";
import {
  OdometerTokens,
  ShimmerTitle,
  fmtDeltaTokens,
  liveDotDurationSec,
} from "./ui/odometer";
import {
  EmptyDash,
  HIT_RATE_HINT,
  SPEED_HINT,
  SplitCost,
  TABLE_BASE,
  TD_BASE,
  TD_NUM,
  THEAD_STICKY,
  TH_BASE,
  TH_NUM,
  TOKENS_HINT,
  TR_CHILD,
  TR_ROW,
} from "./ui/data-table";
import { useDebouncedValue } from "../hooks/useDebouncedValue";
import { cn } from "@/lib/utils";

/** 每页根会话数；滚动到底自动追加下一页 */
const PAGE_SIZE = 15;

export interface RequestLogDrillFilter {
  search?: string;
  status?: "all" | "running" | "completed" | "error" | "cancelled";
  model?: string;
  project?: string;
  sessionId?: string;
  label?: string;
}

const isSubagentRow = (r: RequestRow) => r.taskType === "subagent_child";

const statusKind = (s: string): StatusKind =>
  s === "error" ? "error" : s === "cancelled" ? "cancelled" : s === "running" ? "running" : "completed";

const statusLabel = (s: string) =>
  s === "error" ? "失败" : s === "cancelled" ? "取消" : s === "running" ? "进行中" : "完成";

const pad2 = (n: number) => String(n).padStart(2, "0");

function fmtElapsedCompact(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return `${m}m${pad2(rem)}s`;
}

/** 紧凑时间戳：默认 MM-DD HH:mm，完整秒数进悬停提示；极窄窗降级为 MM-DD */
function TimeCell({ startedAt, compact }: { startedAt: number; compact: boolean }) {
  const d = new Date(startedAt);
  const md = `${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;
  const hm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  const full = `${d.getFullYear()}-${md} ${hm}:${pad2(d.getSeconds())}`;
  return (
    <div
      className="flex min-w-0 items-baseline gap-1 font-mono text-[10.5px] tabular-nums text-muted-foreground"
      title={full}
    >
      <span className="shrink-0">{md}</span>
      {!compact && <span className="shrink-0">{hm}</span>}
    </div>
  );
}

interface ModelUsage {
  modelId: string;
  tokens: number;
}

interface ModelBreakdown {
  primary: ModelUsage | null;
  main: ModelUsage[];
  sub: ModelUsage[];
  otherCount: number;
}

function shortModelId(id: string) {
  const slash = id.lastIndexOf("/");
  return slash >= 0 && slash < id.length - 1 ? id.slice(slash + 1) : id;
}

function shortAgentName(agent: string | null | undefined): string | null {
  if (!agent) return null;
  const clean = agent.replace(/^zcode-/, "").trim();
  if (!clean || clean === "main") return null;
  return clean;
}

function modelBreakdown(requests: RequestRow[]): ModelBreakdown {
  const main = new Map<string, ModelUsage>();
  const sub = new Map<string, ModelUsage>();
  for (const r of requests) {
    const bucket = isSubagentRow(r) ? sub : main;
    const usage = bucket.get(r.modelId) ?? { modelId: r.modelId, tokens: 0 };
    usage.tokens += r.inputTokens + r.outputTokens;
    bucket.set(r.modelId, usage);
  }
  const byTokens = (a: ModelUsage, b: ModelUsage) => b.tokens - a.tokens;
  const mainModels = [...main.values()].sort(byTokens);
  const subModels = [...sub.values()].sort(byTokens);
  const primary = mainModels[0] ?? subModels[0] ?? null;
  const distinct = new Set([...mainModels, ...subModels].map((m) => m.modelId));
  return {
    primary,
    main: mainModels,
    sub: subModels,
    otherCount: Math.max(0, distinct.size - (primary ? 1 : 0)),
  };
}

function ModelUsageSection({
  label,
  models,
  tone,
}: {
  label: string;
  models: ModelUsage[];
  tone: string;
}) {
  if (models.length === 0) return null;
  const total = models.reduce((sum, m) => sum + m.tokens, 0);
  return (
    <div>
      <div className="flex items-center gap-1.5 text-[10px] text-muted-foreground">
        <span className={cn("size-1.5 shrink-0 rounded-full", tone)} />
        <span className="font-medium text-foreground/80">{label}</span>
        <span className="ml-auto tabular-nums">{fmtTokens(total)}</span>
      </div>
      <div className="mt-1 space-y-1">
        {models.map((m) => (
          <div key={m.modelId} className="flex items-baseline justify-between gap-3">
            <span className="min-w-0 break-all font-mono text-[10.5px] leading-snug text-foreground/90">
              {m.modelId}
            </span>
            <span className="shrink-0 text-[11px] tabular-nums text-muted-foreground">
              {fmtTokens(m.tokens)}
            </span>
          </div>
        ))}
      </div>
    </div>
  );
}

function ModelUsageCard({ main, sub }: { main: ModelUsage[]; sub: ModelUsage[] }) {
  return (
    <div>
      <div className="text-[10px] font-medium tracking-[0.04em] text-muted-foreground">模型用量</div>
      <div className="mt-2 max-h-[300px] space-y-2.5 overflow-y-auto pr-1">
        <ModelUsageSection label="主智能体" models={main} tone="bg-clay" />
        <ModelUsageSection label="子智能体" models={sub} tone="bg-muted-foreground/50" />
      </div>
      {main.length === 0 && sub.length === 0 && (
        <div className="mt-2 text-[11px] text-muted-foreground">没有可展示的模型</div>
      )}
      {main.length + sub.length > 0 && (
        <div className="mt-2 border-t border-border/50 pt-1.5 text-[9.5px] text-muted-foreground/70">
          Token = 输入 + 输出
        </div>
      )}
    </div>
  );
}

function CardRow({
  label,
  dot,
  value,
  share,
}: {
  label: string;
  dot?: string;
  value: string;
  share?: string;
}) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <span className="flex items-center gap-1.5 text-muted-foreground">
        {dot && <span className={cn("size-1.5 shrink-0 rounded-full", dot)} aria-hidden />}
        {label}
      </span>
      <span className="shrink-0 tabular-nums">
        {value}
        {share && <span className="ml-1.5 text-[10px] text-muted-foreground">{share}</span>}
      </span>
    </div>
  );
}

type SpeedDurationCardData =
  | {
      kind: "request";
      durationMs: number | null;
      ttftMs: number | null;
      maxMs: number;
      status: string;
      speed: number | null;
      decode: number | null;
      liveTps?: number | null;
      elapsedMs?: number | null;
    }
  | {
      kind: "session";
      totalMs: number;
      ttftSumMs: number;
      ttftCount: number;
      requests: number;
      speed: number | null;
      decode: number | null;
      liveInfo?: LiveSessionStatus | null;
    };

/** 合并后的耗时 + 首字 + 解码瀑布 + 实时吞吐详情卡（挂在「速度」与「首字」两列悬停） */
function SpeedDurationCard({ data }: { data: SpeedDurationCardData }) {
  const session = data.kind === "session";
  const totalMs = session ? data.totalMs : data.durationMs;
  const ttftMs = session ? (data.ttftCount > 0 ? data.ttftSumMs : null) : data.ttftMs;
  const total = Math.max(totalMs ?? 0, 0);
  const done = total > 0;
  const ttft = !done || ttftMs == null ? null : Math.min(Math.max(ttftMs, 0), total);
  const decode = ttft == null ? null : Math.max(total - ttft, 0);
  const share = (v: number | null) => (v != null && total > 0 ? `${Math.round((v / total) * 100)}%` : "—");
  const avgTtft = session && data.ttftCount > 0 ? data.ttftSumMs / data.ttftCount : null;

  const liveBanner =
    session && data.liveInfo ? (
      <div className="mt-2 flex items-center justify-between gap-2 rounded-md bg-clay/12 px-2 py-1 text-[10.5px] text-clay">
        <span>
          {data.liveInfo.isGrace
            ? "工具间隙宽限"
            : data.liveInfo.activeSubagents > 0
              ? `实时吞吐（含 ${data.liveInfo.activeSubagents} 子）`
              : "实时吞吐"}
        </span>
        <span className="font-mono font-semibold tabular-nums">
          {data.liveInfo.liveTps > 5
            ? `~${Math.round(data.liveInfo.liveTps)} tok/s`
            : data.liveInfo.isGrace
              ? "等待下一步"
              : "思考等待中"}
        </span>
      </div>
    ) : !session && data.status === "running" ? (
      <div className="mt-2 flex items-center justify-between gap-2 rounded-md bg-clay/12 px-2 py-1 text-[10.5px] text-clay">
        <span>流式进行中</span>
        <span className="font-mono font-semibold tabular-nums">
          {data.liveTps && data.liveTps > 5
            ? `~${Math.round(data.liveTps)} tok/s`
            : data.elapsedMs != null
              ? `已耗时 ${fmtElapsedCompact(data.elapsedMs)}`
              : "思考中"}
        </span>
      </div>
    ) : null;

  const footer = !done
    ? session
      ? "该会话尚无已落库耗时数据"
      : data.status === "running"
        ? "步骤尚未落库，完成后写入精确耗时"
        : "该请求没有耗时数据，无法拆分"
    : ttft == null
      ? session
        ? "该会话缺少首字时间戳，无法拆分"
        : "该请求缺少首字时间戳，无法拆分"
      : session
        ? `按 ${data.requests} 条请求汇总${data.ttftCount < data.requests ? ` · ${data.ttftCount} 条有首字时间戳` : ""}`
        : `条长按 asinh 压缩 · 组内最长 ${fmtDuration(data.maxMs)}`;

  return (
    <div>
      <div className="text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
        {session ? `耗时与速度 · ${data.requests} 条请求` : "耗时与速度构成"}
      </div>
      {liveBanner}
      <Waterfall
        durationMs={totalMs}
        ttftMs={ttftMs}
        maxMs={session ? Math.max(total, 1) : data.maxMs}
        className="mt-2 h-1.5"
      />
      <div className="mt-2.5 space-y-1 text-[11px]">
        <CardRow label="总耗时" value={fmtDuration(totalMs)} />
        <CardRow
          label={session ? "首字累计" : "首字 (TTFT)"}
          dot="bg-[var(--cds-gray-400)]"
          value={fmtDuration(ttft)}
          share={ttft == null ? undefined : share(ttft)}
        />
        {session && <CardRow label="平均首字" value={fmtDuration(avgTtft)} />}
        <CardRow
          label="解码阶段"
          dot="bg-clay"
          value={fmtDuration(decode)}
          share={decode == null ? undefined : share(decode)}
        />
        <div className="border-t border-border/50 pt-1">
          <CardRow
            label="总速 / 解码"
            value={`${fmtSpeed(data.speed)} / ${fmtSpeed(data.decode)}`}
          />
        </div>
      </div>
      <div className="mt-2 border-t border-border/50 pt-1.5 text-[9.5px] leading-snug text-muted-foreground/70">
        {footer}
      </div>
    </div>
  );
}

/** 构造展开子行的首列动作摘要，彻底替代原先浪费空间的 "#01 main" */
function buildChildAction(
  r: RequestRow,
  isChildSub: boolean,
  isRunning: boolean,
): { primary: string; warnPart?: string; toolHint?: StepToolSummary[]; isMono: boolean } {
  if (r.status === "error") {
    const parts = [r.errorType, r.errorCode].filter(Boolean).join(" ");
    const msg = r.errorMessage?.trim();
    return {
      primary: msg ? (parts ? `${parts}: ${msg}` : msg) : parts || "请求失败",
      isMono: false,
    };
  }
  if (r.status === "cancelled") {
    return {
      primary: r.cancelledByUser ? "用户手动取消" : r.errorMessage?.trim() || "请求已取消",
      isMono: false,
    };
  }
  const tools = r.tools ?? [];
  if (tools.length > 0) {
    const bad = tools.find((t) => t.errors > 0 || t.cancelled > 0);
    const okTools = bad ? tools.filter((t) => t !== bad) : tools;
    const warnPart = bad
      ? `${bad.name} ${bad.errors > 0 ? "失败" : "取消"}${bad.maxMs ? ` ${fmtSeconds(bad.maxMs)}` : ""}`
      : undefined;
    const summary = okTools
      .slice(0, 3)
      .map((t) => (t.count > 1 ? `${t.name} ×${t.count}` : t.name))
      .join(" · ");
    const more = okTools.length > 3 ? ` +${okTools.length - 3}` : "";
    return {
      primary: summary ? `${summary}${more}` : warnPart ?? "工具调用",
      warnPart: summary ? warnPart : undefined,
      toolHint: tools,
      isMono: true,
    };
  }
  if (isChildSub) {
    const title = r.title?.trim();
    if (title) return { primary: title, isMono: false };
    return { primary: isRunning ? "子智能体流式生成中…" : "子智能体推理步骤", isMono: false };
  }
  if (isRunning) {
    return { primary: "正在流式生成回复…", isMono: false };
  }
  if ((r.reasoningTokens ?? 0) > 0 && r.outputTokens > 0) {
    return { primary: "深度思考 + 文本回复", isMono: false };
  }
  return { primary: "文本回复", isMono: false };
}

/** 构造子行「模型」列紧跟在模型短名后的轻量元标签（利用原长条右侧空白） */
function buildChildModelMeta(
  r: RequestRow,
  isRunning: boolean,
  nowMs: number,
): { text: string; tone: "muted" | "danger" | "warn" | "live"; title?: string } | null {
  if (isRunning) {
    const elapsed = Math.max(0, nowMs - r.startedAt);
    return {
      text: elapsed >= 1000 ? fmtElapsedCompact(elapsed) : "进行中",
      tone: "live",
      title: `该步骤已持续 ${fmtElapsedCompact(elapsed)}`,
    };
  }
  if (r.status === "error") {
    return { text: "失败", tone: "danger", title: r.errorMessage ?? "请求失败" };
  }
  if (r.status === "cancelled") {
    return { text: "取消", tone: "warn", title: r.cancelledByUser ? "用户取消" : "已取消" };
  }
  if (r.contextExceeded) {
    return { text: "超窗", tone: "danger", title: "触发上下文超限" };
  }
  if ((r.retryCount ?? 0) > 0) {
    return { text: `重试×${r.retryCount}`, tone: "warn", title: `本请求重试了 ${r.retryCount} 次` };
  }
  const reasoning = r.reasoningTokens ?? 0;
  if (reasoning > 0 && r.outputTokens > 0) {
    const pct = Math.min(99, Math.max(1, Math.round((reasoning / r.outputTokens) * 100)));
    return {
      text: `思${pct}%`,
      tone: "muted",
      title: `思考 Token ${fmtTokens(reasoning)} / 输出 ${fmtTokens(r.outputTokens)}（${pct}%）`,
    };
  }
  return null;
}

function groupStats(requests: RequestRow[]) {
  const calls = requests.reduce((s, r) => s + Math.max(1, r.callCount ?? 1), 0);
  const input = requests.reduce((s, r) => s + r.inputTokens, 0);
  const output = requests.reduce((s, r) => s + r.outputTokens, 0);
  const cacheRead = requests.reduce((s, r) => s + r.cacheReadTokens, 0);
  const cacheCreate = requests.reduce((s, r) => s + r.cacheCreateTokens, 0);
  const costUsd = requests.reduce((s, r) => (isCnyCurrency(r.currency) ? s : s + r.cost), 0);
  const costCny = requests.reduce((s, r) => (isCnyCurrency(r.currency) ? s + r.cost * moneyRate() : s), 0);
  const errors = requests.reduce((s, r) => s + (r.status === "error" ? Math.max(1, r.callCount ?? 1) : 0), 0);
  const maxDuration = Math.max(...requests.map((r) => r.durationMs ?? 0), 1);
  const totalDuration = requests.reduce((s, r) => s + (r.durationMs ?? 0), 0);

  let outputAll = 0;
  let durationAll = 0;
  let decodeOutput = 0;
  let decodeDuration = 0;
  let ttftSum = 0;
  let ttftCount = 0;
  for (const r of requests) {
    if (r.status !== "completed") continue;
    if (r.durationMs != null && r.durationMs > 0) {
      outputAll += r.outputTokens;
      durationAll += r.durationMs;
    }
    const decodeMs =
      r.durationMs != null && r.timeToFirstTokenMs != null ? r.durationMs - r.timeToFirstTokenMs : null;
    if (decodeMs != null && decodeMs > 0 && decodeMs >= r.outputTokens) {
      decodeOutput += r.outputTokens;
      decodeDuration += decodeMs;
    }
    if (r.timeToFirstTokenMs != null) {
      ttftSum += r.timeToFirstTokenMs;
      ttftCount += 1;
    }
  }

  return {
    calls,
    input,
    output,
    cacheRead,
    cacheCreate,
    costUsd,
    costCny,
    errors,
    maxDuration,
    totalDuration,
    modelUsage: modelBreakdown(requests),
    speed: durationAll > 0 ? outputAll / (durationAll / 1000) : null,
    decode: decodeDuration > 0 ? decodeOutput / (decodeDuration / 1000) : null,
    ttft: ttftCount > 0 ? ttftSum / ttftCount : null,
    ttftSum,
    ttftCount,
  };
}

/**
 * 8 列紧凑列宽分配：
 * 对话 | 时间 | 模型 | 首字 | 命中率 | Tokens | 速度 | 费用
 * 「首字」仅显示 8.4s 单数字（54px），把约 30px 空间归还给对话名称与模型列。
 */
function computeRequestColumns(containerW: number) {
  const narrow = containerW < 840;
  const ultraNarrow = containerW < 720;
  const timeW = ultraNarrow ? 50 : 80;
  const modelW = narrow ? 136 : containerW >= 1120 ? 174 : 156;
  const ttftW = 54;
  const hitW = 68;
  const tokW = narrow ? 84 : 94;
  const spdW = 68;
  const costW = 70;

  const fixedSum = timeW + modelW + ttftW + hitW + tokW + spdW + costW;
  const minTitle = 190;
  const floor = fixedSum + minTitle;

  if (containerW <= floor) {
    return {
      widths: [minTitle, timeW, modelW, ttftW, hitW, tokW, spdW, costW],
      colGap: 0,
      minWidth: containerW < floor ? floor : undefined,
      compactTime: ultraNarrow,
    };
  }

  const availTitle = containerW - fixedSum;
  const titleCap = Math.max(460, Math.round(containerW * 0.48));
  const titleW = Math.min(availTitle, titleCap);
  const extra = availTitle - titleW;
  const colGap = extra > 4 ? extra / 7 : 0;

  return {
    widths: [
      titleW,
      timeW + colGap,
      modelW + colGap,
      ttftW + colGap,
      hitW + colGap,
      tokW + colGap,
      spdW + colGap,
      costW + colGap,
    ],
    colGap,
    minWidth: undefined,
    compactTime: ultraNarrow,
  };
}

const STATUS_TABS: { value: "all" | "running"; label: string }[] = [
  { value: "all", label: "全部" },
  { value: "running", label: "运行中" },
];

interface FlyingDelta {
  id: number;
  delta: number;
  color: string;
  dx: number;
}

export function RequestLog({
  range,
  source,
  refreshSec = 30,
  visible = true,
  prefsReady = true,
  dashboardLiveSummary = null,
  drillFilter = null,
  onClearDrillFilter,
}: {
  range: Range;
  source: SourceFilter;
  refreshSec?: number;
  visible?: boolean;
  prefsReady?: boolean;
  dashboardLiveSummary?: LiveSessionsSummary | null;
  drillFilter?: RequestLogDrillFilter | null;
  onClearDrillFilter?: () => void;
}) {
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [searchInput, setSearchInput] = useState("");
  const [statusTab, setStatusTab] = useState<"all" | "running">("all");
  const debouncedSearch = useDebouncedValue(searchInput.trim(), 220);

  const sentinelRef = useRef<HTMLDivElement>(null);
  const hostRef = useRef<HTMLDivElement>(null);
  const [containerW, setContainerW] = useState(960);

  // 用于把速度列冒出的 +Δtoken 精确平移到同行 Tokens 列
  const speedCellsRef = useRef<Map<string, HTMLTableCellElement>>(new Map());
  const tokenCellsRef = useRef<Map<string, HTMLTableCellElement>>(new Map());
  const prevTotalsRef = useRef<Map<string, number>>(new Map());
  const baselineReadyRef = useRef(false);
  const deltaSeqRef = useRef(1);
  const [flyingDeltas, setFlyingDeltas] = useState<Record<string, FlyingDelta[]>>({});
  const queryFetchingRef = useRef(false);

  // 响应来自总览/明细/命令面板的下钻筛选
  useEffect(() => {
    if (!drillFilter) return;
    if (drillFilter.status === "running") {
      setStatusTab("running");
    } else if (drillFilter.model || drillFilter.project || drillFilter.sessionId || drillFilter.status) {
      setStatusTab("all");
    }
    if (drillFilter.search != null) {
      setSearchInput(drillFilter.search);
    }
    if (drillFilter.sessionId) {
      setExpanded(new Set([drillFilter.sessionId]));
    }
  }, [drillFilter]);

  const filters = useMemo<RequestLogFilters>(() => {
    const f: RequestLogFilters = {};
    if (statusTab === "running") f.status = "running";
    else if (drillFilter?.status && drillFilter.status !== "all" && drillFilter.status !== "completed") {
      f.status = drillFilter.status;
    }
    if (debouncedSearch) f.search = debouncedSearch;
    if (drillFilter?.model) f.model = drillFilter.model;
    if (drillFilter?.project) f.project = drillFilter.project;
    if (drillFilter?.sessionId) f.sessionId = drillFilter.sessionId;
    return f;
  }, [statusTab, debouncedSearch, drillFilter?.status, drillFilter?.model, drillFilter?.project, drillFilter?.sessionId]);

  const filterKey = JSON.stringify(filters);
  const scopeKey = `${source}:${range.from ?? ""}:${range.to ?? ""}:${range.lastHours ?? ""}:${filterKey}`;

  // 切换范围/数据源/筛选时重置展开状态与增量基线（防止切筛选触发假增量飞入）
  useEffect(() => {
    setExpanded(drillFilter?.sessionId ? new Set([drillFilter.sessionId]) : new Set());
    prevTotalsRef.current = new Map();
    baselineReadyRef.current = false;
    setFlyingDeltas({});
  }, [range.from, range.to, range.lastHours, source, filterKey, drillFilter?.sessionId]);

  // 1) 主列表查询：严格跟随顶栏 refreshSec 自动刷新（托盘隐藏时停止，零后台消耗）
  const query = useInfiniteQuery({
    queryKey: [
      "dashboard",
      "requests",
      source,
      range.from ?? null,
      range.to ?? null,
      range.lastHours ?? null,
      filterKey,
    ],
    initialPageParam: 1,
    queryFn: ({ pageParam }) => api.requests(range, pageParam, PAGE_SIZE, source, filters),
    getNextPageParam: (lastPage) =>
      lastPage.page * lastPage.pageSize < lastPage.total ? lastPage.page + 1 : undefined,
    placeholderData: keepPreviousData,
    enabled: visible && prefsReady,
    refetchInterval: visible && prefsReady ? refreshSec * 1000 : false,
    refetchIntervalInBackground: false,
  });

  // 2) 轻量实时运行态心跳（< 1 ms 内存态）：每 min(refreshSec, 5)s 同步活跃线程数与实时吞吐
  const liveQuery = useQuery({
    queryKey: ["dashboard", "liveSessions", source],
    queryFn: () => api.liveSessions(source),
    enabled: visible && prefsReady,
    refetchInterval: visible && prefsReady ? Math.min(refreshSec, 5) * 1000 : false,
    refetchIntervalInBackground: false,
  });

  const liveSummary =
    liveQuery.data ?? query.data?.pages[0]?.liveSummary ?? dashboardLiveSummary ?? null;

  queryFetchingRef.current = query.isFetching;
  const refetchRequests = query.refetch;

  // 若轻量心跳检测到活跃线程集合变化（含 0→1 新任务启动或 1→0 结束），顺手触发列表静默刷新
  const liveSigRef = useRef<string | null>(null);
  useEffect(() => {
    if (!liveSummary) return;
    const sig = liveSummary.sessions
      .map((s) => `${s.rootSessionId}:${s.mainRunning ? 1 : 0}:${s.activeSubagents}:${s.isGrace ? 1 : 0}`)
      .join("|");
    if (liveSigRef.current !== null && liveSigRef.current !== sig && !queryFetchingRef.current) {
      void refetchRequests();
    }
    liveSigRef.current = sig;
  }, [liveSummary, refetchRequests]);

  const liveByRoot = useMemo(() => {
    const map = new Map<string, LiveSessionStatus>();
    for (const s of liveSummary?.sessions ?? []) {
      map.set(s.rootSessionId, s);
    }
    return map;
  }, [liveSummary]);

  const groups: RequestGroup[] = useMemo(() => {
    const pages = query.data?.pages ?? [];
    const seen = new Set<string>();
    const out: RequestGroup[] = [];
    for (const p of pages) {
      for (const g of p.groups) {
        if (seen.has(g.sessionId)) continue;
        seen.add(g.sessionId);
        out.push(g);
      }
    }
    return out;
  }, [query.data]);

  // 检测刷新前后各会话/子行的 Token 增量 → 发射「+Δtoken 向左飞入」+ 触发密码锁滚轮延迟落位
  useEffect(() => {
    if (!query.data || groups.length === 0) return;
    const nextTotals = new Map<string, number>();
    const newlyIncreased: { key: string; delta: number; color: string }[] = [];

    for (const g of groups) {
      const gKey = `g:${g.sessionId}`;
      const gTok = g.requests.reduce((sum, r) => sum + r.inputTokens + r.outputTokens, 0);
      nextTotals.set(gKey, gTok);
      const prevG = prevTotalsRef.current.get(gKey);
      if (baselineReadyRef.current && prevG != null && gTok > prevG) {
        newlyIncreased.push({ key: gKey, delta: gTok - prevG, color: sourceColorVar(g.source) });
      }
      if (expanded.has(g.sessionId)) {
        for (const r of g.requests) {
          const rKey = `r:${r.id}`;
          const rTok = r.inputTokens + r.outputTokens;
          nextTotals.set(rKey, rTok);
          const prevR = prevTotalsRef.current.get(rKey);
          if (baselineReadyRef.current && prevR != null && rTok > prevR) {
            newlyIncreased.push({ key: rKey, delta: rTok - prevR, color: sourceColorVar(g.source) });
          }
        }
      }
    }

    prevTotalsRef.current = nextTotals;
    if (!baselineReadyRef.current) {
      baselineReadyRef.current = true;
      return;
    }
    if (newlyIncreased.length === 0) return;

    const reduced = window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;
    if (reduced) return;

    const spawned: { key: string; item: FlyingDelta }[] = [];
    for (const inc of newlyIncreased) {
      const sr = speedCellsRef.current.get(inc.key)?.getBoundingClientRect();
      const tr = tokenCellsRef.current.get(inc.key)?.getBoundingClientRect();
      let dx = -70;
      if (sr && tr) {
        const calc = Math.round(tr.right - 14 - (sr.left + 12));
        if (calc < -24) dx = calc;
      }
      const id = deltaSeqRef.current++;
      spawned.push({ key: inc.key, item: { id, delta: inc.delta, color: inc.color, dx } });
    }

    setFlyingDeltas((prev) => {
      const next = { ...prev };
      for (const s of spawned) {
        next[s.key] = [...(next[s.key] ?? []), s.item];
      }
      return next;
    });

    const cleanup = window.setTimeout(() => {
      const ids = new Set(spawned.map((s) => s.item.id));
      setFlyingDeltas((prev) => {
        const next: Record<string, FlyingDelta[]> = {};
        for (const [k, arr] of Object.entries(prev)) {
          const kept = arr.filter((x) => !ids.has(x.id));
          if (kept.length > 0) next[k] = kept;
        }
        return next;
      });
    }, 700);
    return () => clearTimeout(cleanup);
  }, [query.dataUpdatedAt, groups, expanded]);

  const setSpeedCellRef = useCallback(
    (key: string) => (el: HTMLTableCellElement | null) => {
      if (el) speedCellsRef.current.set(key, el);
      else speedCellsRef.current.delete(key);
    },
    [],
  );

  const setTokenCellRef = useCallback(
    (key: string) => (el: HTMLTableCellElement | null) => {
      if (el) tokenCellsRef.current.set(key, el);
      else tokenCellsRef.current.delete(key);
    },
    [],
  );

  const total = query.data?.pages[0]?.total ?? 0;
  const loading = query.isPending || query.isFetchingNextPage;
  const hasMore = Boolean(query.hasNextPage);
  const error = query.error ? String(query.error) : null;

  // 监听容器宽度
  useEffect(() => {
    const el = hostRef.current;
    if (!el) return;
    const update = () => {
      const w = Math.round(el.clientWidth);
      if (w > 0) setContainerW((prev) => (Math.abs(prev - w) <= 1 ? prev : w));
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // 滚动到底自动加载下一页
  useEffect(() => {
    const el = sentinelRef.current;
    if (!el || !hasMore || query.isFetchingNextPage) return;
    const io = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting) && query.hasNextPage && !query.isFetchingNextPage) {
          void query.fetchNextPage();
        }
      },
      { rootMargin: "400px" },
    );
    io.observe(el);
    return () => io.disconnect();
  }, [hasMore, query.isFetchingNextPage, query.hasNextPage, query.fetchNextPage, groups.length]);

  const toggleGroup = (sessionId: string) =>
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(sessionId)) next.delete(sessionId);
      else next.add(sessionId);
      return next;
    });

  const maxTotal = useMemo(
    () =>
      Math.max(
        1,
        ...groups.map((g) => g.requests.reduce((sum, r) => sum + r.inputTokens + r.outputTokens, 0)),
      ),
    [groups],
  );

  const layout = useMemo(() => computeRequestColumns(containerW), [containerW]);
  const showSourceDot = source === "all";
  const nowMs = liveSummary?.sampledAt ?? Date.now();
  const activeThreads = liveSummary?.totalActiveThreads ?? 0;
  const activeMain = liveSummary?.mainActiveCount ?? 0;
  const activeSubs = liveSummary?.subagentActiveCount ?? 0;

  const hasDrillChip = Boolean(
    drillFilter?.model ||
      drillFilter?.project ||
      drillFilter?.sessionId ||
      (drillFilter?.status && drillFilter.status !== "all" && drillFilter.status !== "running"),
  );

  const emptyState = (text: string, icon = false) => (
    <tr>
      <td colSpan={8} className="px-2 py-14">
        <div className="flex flex-col items-center gap-2 text-[13px] text-muted-foreground">
          {icon && <ScrollText size={18} className="opacity-50" />}
          {text}
        </div>
      </td>
    </tr>
  );

  const titleNode = (
    <span className="inline-flex flex-wrap items-center gap-2">
      <span>请求日志</span>
      {total > 0 && (
        <span className="font-normal text-muted-foreground">
          {fmtNumber(total)} 个会话
          {groups.length < total ? ` · 已加载 ${fmtNumber(groups.length)} 个` : ""}
        </span>
      )}
      {activeThreads > 0 && (
        <Hint
          className="w-[230px]"
          openDelay={180}
          content={
            <HintText title="运行中对话">
              点击切换仅看运行中对话（含主对话与并发子智能体）。
            </HintText>
          }
        >
          <button
            type="button"
            onClick={() => setStatusTab((prev) => (prev === "running" ? "all" : "running"))}
            className={cn(
              "inline-flex items-center gap-1.5 rounded-full px-2.5 py-0.5 text-[11px] font-medium transition-colors",
              statusTab === "running"
                ? "bg-clay text-[var(--accent-contrast)]"
                : "bg-clay/14 text-clay hover:bg-clay/20",
            )}
          >
            <span
              className="dot-live size-1.5 rounded-full"
              style={{ background: "currentColor" }}
              aria-hidden
            />
            <span className="tabular-nums">{activeThreads} 个运行中</span>
            <span className="font-normal opacity-80 tabular-nums">
              · {activeMain} 主 / {activeSubs} 子
            </span>
          </button>
        </Hint>
      )}
    </span>
  );

  const headerActions = (
    <div className="flex flex-wrap items-center gap-2">
      {hasDrillChip && onClearDrillFilter && (
        <span className="inline-flex h-7 items-center gap-1 rounded-full border border-clay/30 bg-clay/10 px-2.5 text-[11px] text-clay">
          <span className="max-w-[160px] truncate">
            {drillFilter?.label ??
              drillFilter?.model ??
              drillFilter?.project ??
              drillFilter?.sessionId}
          </span>
          <button
            type="button"
            onClick={onClearDrillFilter}
            className="inline-flex size-4 items-center justify-center rounded-full hover:bg-clay/20"
            aria-label="清除下钻筛选"
          >
            <X size={10} />
          </button>
        </span>
      )}
      <SearchInput
        value={searchInput}
        onChange={setSearchInput}
        placeholder="搜索对话 / 模型…"
        className="w-[168px]"
        clearLabel="清空搜索"
      />
      <Segmented value={statusTab} options={STATUS_TABS} onChange={setStatusTab} />
    </div>
  );

  return (
    <Panel title={titleNode} actions={headerActions}>
      <div
        ref={hostRef}
        className={cn("-mx-1", layout.minWidth ? "overflow-x-auto" : "overflow-clip")}
      >
        <table
          className={cn(TABLE_BASE, "col-gap table-fixed")}
          style={
            {
              ...(layout.minWidth ? { minWidth: layout.minWidth } : {}),
              "--col-gap": `${layout.colGap}px`,
            } as CSSProperties
          }
        >
          <colgroup>
            {layout.widths.map((w, i) => (
              <col key={i} style={{ width: `${w}px` }} />
            ))}
          </colgroup>
          <thead className={THEAD_STICKY}>
            <tr>
              <th className={cn(TH_BASE, "text-left")}>对话</th>
              <th className={cn(TH_BASE, "text-left")}>时间</th>
              <th className={cn(TH_BASE, "text-left")}>模型</th>
              <th className={TH_NUM}>
                <Hint
                  content={
                    <HintText title="首字延迟 (TTFT)">
                      会话行显示平均首字等待，子行显示该步首字等待；悬停任意「首字」或「速度」单元可看完整总耗时与解码瀑布。
                    </HintText>
                  }
                >
                  <span>首字</span>
                </Hint>
              </th>
              <th className={cn(TH_BASE, "text-center")}>
                <Hint content={HIT_RATE_HINT}>
                  <span>命中率</span>
                </Hint>
              </th>
              <th className={TH_NUM}>
                <Hint content={TOKENS_HINT}>
                  <span>Tokens</span>
                </Hint>
              </th>
              <th className={TH_NUM}>
                <Hint content={SPEED_HINT}>
                  <span>速度</span>
                </Hint>
              </th>
              <th className={TH_NUM}>费用</th>
            </tr>
          </thead>
          <tbody>
            {groups.map((g) => {
              const open = expanded.has(g.sessionId);
              const s = groupStats(g.requests);
              const first = g.requests[0];
              const srcColor = sourceColorVar(g.source);
              const liveInfo = liveByRoot.get(g.sessionId) ?? null;
              const hasRunningRow = g.requests.some((r) => r.status === "running");
              const isLive = Boolean(liveInfo) || hasRunningRow;
              const liveTps = liveInfo?.liveTps ?? 0;
              const activeSubCount = liveInfo?.activeSubagents ?? 0;
              const gKey = `g:${g.sessionId}`;
              const gTokens = s.input + s.output;
              const gDeltas = flyingDeltas[gKey];

              return (
                <Fragment key={g.sessionId}>
                  <tr
                    className={cn(TR_ROW, "cursor-pointer", open && "bg-accent/30")}
                    onClick={() => toggleGroup(g.sessionId)}
                  >
                    <td
                      className={cn(TD_BASE, "max-w-0")}
                      style={isLive ? { boxShadow: `inset 2px 0 0 ${srcColor}` } : undefined}
                    >
                      <div className="flex min-w-0 items-center gap-1.5">
                        <span className="inline-flex w-3 shrink-0 items-center text-muted-foreground">
                          {open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                        </span>
                        {(showSourceDot || isLive) && (
                          <SourceDot
                            source={g.source}
                            active
                            breathing={isLive}
                            breatheDurSec={liveDotDurationSec(liveTps)}
                            className="shrink-0"
                          />
                        )}
                        <ShimmerTitle
                          active={isLive}
                          liveTps={liveTps}
                          className="text-[12.5px] font-semibold"
                          title={
                            g.title
                              ? `${g.title}${g.project ? `\n项目：${g.project}` : ""}${
                                  isLive
                                    ? `\n实时吞吐：${liveTps > 5 ? `~${Math.round(liveTps)} tok/s` : "思考等待中"}`
                                    : ""
                                }`
                              : g.sessionId
                          }
                        >
                          {g.title ?? "(无标题会话)"}
                        </ShimmerTitle>
                        {activeSubCount > 0 && (
                          <Hint
                            className="w-[236px]"
                            openDelay={140}
                            content={
                              <HintText title="并发子智能体">
                                {activeSubCount} 个子智能体正在并行生成，其实时吞吐已汇总到主对话扫光速度与 Tokens 增量。
                              </HintText>
                            }
                          >
                            <span
                              onClick={(e) => e.stopPropagation()}
                              className="inline-flex shrink-0 items-center gap-0.5 rounded-full bg-clay/14 px-1.5 py-px font-mono text-[10px] font-medium text-clay tabular-nums"
                            >
                              <GitBranch size={10} />
                              <span>{activeSubCount}</span>
                            </span>
                          </Hint>
                        )}
                        <span className="shrink-0 rounded-full bg-accent px-1.5 py-px text-[10px] text-muted-foreground tabular-nums">
                          {fmtNumber(s.calls)}
                        </span>
                        {s.errors > 0 && (
                          <span className="inline-flex shrink-0 items-center gap-1 text-[10px] text-danger tabular-nums">
                            <StatusDot kind="error" />
                            {s.errors}
                          </span>
                        )}
                      </div>
                    </td>
                    <td className={TD_BASE}>
                      {first ? (
                        <TimeCell startedAt={first.startedAt} compact={layout.compactTime} />
                      ) : (
                        <EmptyDash />
                      )}
                    </td>
                    <td className={cn(TD_BASE, "max-w-0")}>
                      <div className="flex min-w-0 items-center gap-1">
                        {s.modelUsage.primary && (
                          <Hint
                            className="w-[260px]"
                            openDelay={320}
                            content={
                              <HintText title="主智能体用量最多的模型">
                                <span className="font-mono">{s.modelUsage.primary.modelId}</span>
                                <span className="ml-1.5 tabular-nums text-muted-foreground">
                                  {fmtTokens(s.modelUsage.primary.tokens)} Token
                                </span>
                              </HintText>
                            }
                          >
                            <span className="inline-block max-w-full truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                              {shortModelId(s.modelUsage.primary.modelId)}
                            </span>
                          </Hint>
                        )}
                        {s.modelUsage.otherCount > 0 && (
                          <Hint
                            content={<ModelUsageCard main={s.modelUsage.main} sub={s.modelUsage.sub} />}
                            className="w-[280px]"
                            openDelay={160}
                          >
                            <button
                              type="button"
                              onClick={(e) => e.stopPropagation()}
                              className="shrink-0 rounded px-1 py-0.5 text-[10px] font-medium text-muted-foreground tabular-nums transition-colors hover:bg-accent hover:text-foreground focus-visible:ring-2 focus-visible:ring-clay/40"
                              aria-label={`查看本次对话的全部 ${s.modelUsage.otherCount + 1} 个模型用量`}
                            >
                              +{s.modelUsage.otherCount}
                            </button>
                          </Hint>
                        )}
                      </div>
                    </td>
                    {/* 首字列：仅显示 8.4s 紧凑数字，悬停可看完整耗时+首字构成 */}
                    <td className={TD_NUM}>
                      <Hint
                        content={
                          <SpeedDurationCard
                            data={{
                              kind: "session",
                              totalMs: s.totalDuration,
                              ttftSumMs: s.ttftSum,
                              ttftCount: s.ttftCount,
                              requests: s.calls,
                              speed: s.speed,
                              decode: s.decode,
                              liveInfo,
                            }}
                          />
                        }
                        className="w-[224px]"
                        align="end"
                        openDelay={180}
                      >
                        <span className="block w-full text-right text-[11.5px] text-muted-foreground tabular-nums">
                          {fmtSeconds(s.ttft)}
                        </span>
                      </Hint>
                    </td>
                    <td className={cn(TD_BASE, "text-center")}>
                      <HitRatePill read={s.cacheRead} input={s.input} write={s.cacheCreate} />
                    </td>
                    <td ref={setTokenCellRef(gKey)} className={TD_NUM}>
                      <div className="flex w-full flex-col items-end gap-1">
                        <OdometerTokens
                          key={`${gKey}:${scopeKey}`}
                          value={gTokens}
                          accentColor={srcColor}
                          rollDelayMs={380}
                        />
                        <StackBar
                          segments={[
                            { value: s.cacheRead, color: srcColor },
                            { value: Math.max(s.input - s.cacheRead, 0), color: "var(--cds-gray-350)" },
                            { value: s.output, color: "var(--cds-gray-500)" },
                          ]}
                          max={maxTotal}
                          className="w-full"
                        />
                      </div>
                    </td>
                    <td
                      ref={setSpeedCellRef(gKey)}
                      className={cn(TD_NUM, "relative overflow-visible")}
                    >
                      <Hint
                        content={
                          <SpeedDurationCard
                            data={{
                              kind: "session",
                              totalMs: s.totalDuration,
                              ttftSumMs: s.ttftSum,
                              ttftCount: s.ttftCount,
                              requests: s.calls,
                              speed: s.speed,
                              decode: s.decode,
                              liveInfo,
                            }}
                          />
                        }
                        className="w-[224px]"
                        align="end"
                        openDelay={160}
                      >
                        <div className="flex flex-col items-end leading-tight">
                          <span>{fmtSpeed(s.speed)}</span>
                          <span className="text-[10px] text-muted-foreground">
                            解 {fmtSpeed(s.decode)}
                          </span>
                        </div>
                      </Hint>
                      {gDeltas?.map((fd) => (
                        <span
                          key={fd.id}
                          className="delta-fly rounded-full border border-border bg-popover px-1.5 py-px font-mono text-[10.5px] font-semibold shadow-md"
                          style={
                            {
                              right: "8px",
                              top: "50%",
                              marginTop: "-10px",
                              color: fd.color,
                              "--fly-dx": `${fd.dx}px`,
                            } as CSSProperties
                          }
                        >
                          {fmtDeltaTokens(fd.delta)}
                        </span>
                      ))}
                    </td>
                    <td className={TD_NUM}>
                      <SplitCost usd={s.costUsd} cny={s.costCny} />
                    </td>
                  </tr>

                  {open &&
                    g.requests.map((r, i) => {
                      const child = isSubagentRow(r);
                      const rowRunning = r.status === "running";
                      const tokenTotal = r.inputTokens + r.outputTokens;
                      const agentName = shortAgentName(r.agent);
                      const childLiveTps = rowRunning
                        ? child && r.sessionId
                          ? (liveInfo?.subagentTps[r.sessionId] ?? 0)
                          : liveInfo && !liveInfo.isGrace
                            ? Math.max(
                                0,
                                liveInfo.liveTps -
                                  Object.values(liveInfo.subagentTps).reduce((a, b) => a + b, 0),
                              )
                            : 0
                        : 0;
                      const action = buildChildAction(r, child, rowRunning);
                      const modelMeta = buildChildModelMeta(r, rowRunning, nowMs);
                      const rKey = `r:${r.id}`;
                      const rDeltas = flyingDeltas[rKey];
                      const elapsedRunningMs = rowRunning ? Math.max(0, nowMs - r.startedAt) : null;

                      return (
                        <tr key={r.id} className={cn(TR_CHILD, child && "bg-accent/15")}>
                          <td className={cn(TD_BASE, "max-w-0")}>
                            <div
                              className={cn(
                                "flex min-w-0 items-center gap-1.5",
                                child ? "pl-5" : "pl-3",
                              )}
                            >
                              {child && (
                                <span
                                  className="h-3.5 w-[1.5px] shrink-0 rounded-full"
                                  style={{ background: srcColor, opacity: 0.55 }}
                                  aria-hidden
                                />
                              )}
                              {rowRunning ? (
                                <span
                                  className="dot-live size-1.5 shrink-0 rounded-full"
                                  style={
                                    {
                                      background: srcColor,
                                      "--dot-dur": `${liveDotDurationSec(childLiveTps)}s`,
                                    } as CSSProperties
                                  }
                                  title="进行中"
                                />
                              ) : (
                                <StatusDot kind={statusKind(r.status)} title={statusLabel(r.status)} />
                              )}
                              <span
                                className={cn(
                                  "shrink-0 font-mono text-[10px] tabular-nums",
                                  r.status === "error"
                                    ? "text-danger"
                                    : rowRunning
                                      ? "text-foreground/85"
                                      : "text-muted-foreground/80",
                                )}
                              >
                                #{String(i + 1).padStart(2, "0")}
                              </span>
                              {(r.callCount ?? 1) > 1 && (
                                <span
                                  className="shrink-0 rounded-full bg-src-hermes-soft px-1.5 py-px font-mono text-[9.5px] text-src-hermes-text tabular-nums"
                                  title={`该小时桶包含 ${fmtNumber(r.callCount ?? 1)} 次会话汇总调用`}
                                >
                                  ×{fmtNumber(r.callCount ?? 1)}
                                </span>
                              )}
                              {child && agentName && (
                                <>
                                  <span
                                    className="shrink-0 max-w-[140px] truncate font-mono text-[10.5px] text-foreground/80"
                                    title={r.agent ?? undefined}
                                  >
                                    {agentName}
                                  </span>
                                  <span className="shrink-0 text-muted-foreground/45">·</span>
                                </>
                              )}
                              {action.warnPart && (
                                <>
                                  <span className="shrink-0 text-[11px] text-warn">
                                    {action.warnPart}
                                  </span>
                                  <span className="shrink-0 text-muted-foreground/45">·</span>
                                </>
                              )}
                              {rowRunning ? (
                                <ShimmerTitle
                                  active
                                  liveTps={childLiveTps}
                                  className="text-[11.5px] font-medium"
                                  title={action.primary}
                                >
                                  {action.primary}
                                </ShimmerTitle>
                              ) : action.toolHint && action.toolHint.length > 0 ? (
                                <Hint
                                  className="w-[240px]"
                                  openDelay={220}
                                  content={
                                    <div>
                                      <div className="text-[10px] font-medium text-muted-foreground">
                                        本步工具调用
                                      </div>
                                      <div className="mt-1.5 space-y-1 text-[11px]">
                                        {action.toolHint.map((t) => (
                                          <div
                                            key={t.name}
                                            className="flex items-baseline justify-between gap-3"
                                          >
                                            <span
                                              className={cn(
                                                "min-w-0 truncate font-mono",
                                                t.errors > 0
                                                  ? "text-danger"
                                                  : t.cancelled > 0
                                                    ? "text-warn"
                                                    : "text-foreground/90",
                                              )}
                                            >
                                              {t.name}
                                              {t.count > 1 ? ` ×${t.count}` : ""}
                                            </span>
                                            <span className="shrink-0 font-mono text-[10px] text-muted-foreground tabular-nums">
                                              {t.maxMs != null ? fmtDuration(t.maxMs) : "—"}
                                            </span>
                                          </div>
                                        ))}
                                      </div>
                                    </div>
                                  }
                                >
                                  <span
                                    className={cn(
                                      "min-w-0 flex-1 truncate text-[11px] text-foreground/75",
                                      action.isMono && "font-mono",
                                    )}
                                  >
                                    {action.primary}
                                  </span>
                                </Hint>
                              ) : (
                                <span
                                  className={cn(
                                    "min-w-0 flex-1 truncate text-[11.5px]",
                                    r.status === "error"
                                      ? "text-danger"
                                      : r.status === "cancelled"
                                        ? "text-warn"
                                        : "text-muted-foreground",
                                  )}
                                  title={r.errorMessage ?? action.primary}
                                >
                                  {action.primary}
                                </span>
                              )}
                            </div>
                          </td>
                          <td className={TD_BASE}>
                            <TimeCell startedAt={r.startedAt} compact={layout.compactTime} />
                          </td>
                          {/* 模型列：紧凑短名胶囊 + 右侧轻量元标签（思64% / 重试 / 进行中耗时） */}
                          <td className={cn(TD_BASE, "max-w-0")}>
                            <div className="flex min-w-0 items-center gap-1.5">
                              <span
                                className="inline-block max-w-full truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-foreground/90"
                                title={r.modelId}
                              >
                                {shortModelId(r.modelId)}
                              </span>
                              {modelMeta && (
                                <span
                                  title={modelMeta.title}
                                  className={cn(
                                    "shrink-0 font-mono text-[10px] tabular-nums",
                                    modelMeta.tone === "danger"
                                      ? "text-danger"
                                      : modelMeta.tone === "warn"
                                        ? "text-warn"
                                        : modelMeta.tone === "live"
                                          ? "text-clay"
                                          : "text-muted-foreground",
                                  )}
                                >
                                  {modelMeta.text}
                                </span>
                              )}
                            </div>
                          </td>
                          {/* 首字列：仅显示 5.1s 数字 */}
                          <td className={TD_NUM}>
                            <Hint
                              content={
                                <SpeedDurationCard
                                  data={{
                                    kind: "request",
                                    durationMs: r.durationMs,
                                    ttftMs: r.timeToFirstTokenMs,
                                    maxMs: s.maxDuration,
                                    status: r.status,
                                    speed: r.tokensPerSec,
                                    decode: r.decodeTokensPerSec,
                                    liveTps: rowRunning ? childLiveTps : null,
                                    elapsedMs: elapsedRunningMs,
                                  }}
                                />
                              }
                              className="w-[224px]"
                              align="end"
                              openDelay={180}
                            >
                              <span className="block w-full text-right text-[11.5px] text-muted-foreground tabular-nums">
                                {fmtSeconds(r.timeToFirstTokenMs)}
                              </span>
                            </Hint>
                          </td>
                          <td className={cn(TD_BASE, "text-center")}>
                            {rowRunning && r.inputTokens === 0 ? (
                              <EmptyDash className="text-[11px]" />
                            ) : (
                              <HitRatePill
                                read={r.cacheReadTokens}
                                input={r.inputTokens}
                                write={r.cacheCreateTokens}
                              />
                            )}
                          </td>
                          <td ref={setTokenCellRef(rKey)} className={TD_NUM}>
                            {rowRunning && tokenTotal === 0 ? (
                              <EmptyDash />
                            ) : (
                              <OdometerTokens
                                key={`${rKey}:${scopeKey}`}
                                value={tokenTotal}
                                accentColor={srcColor}
                                rollDelayMs={380}
                              />
                            )}
                          </td>
                          <td
                            ref={setSpeedCellRef(rKey)}
                            className={cn(TD_NUM, "relative overflow-visible")}
                          >
                            <Hint
                              content={
                                <SpeedDurationCard
                                  data={{
                                    kind: "request",
                                    durationMs: r.durationMs,
                                    ttftMs: r.timeToFirstTokenMs,
                                    maxMs: s.maxDuration,
                                    status: r.status,
                                    speed: r.tokensPerSec,
                                    decode: r.decodeTokensPerSec,
                                    liveTps: rowRunning ? childLiveTps : null,
                                    elapsedMs: elapsedRunningMs,
                                  }}
                                />
                              }
                              className="w-[224px]"
                              align="end"
                              openDelay={160}
                            >
                              {rowRunning ? (
                                <div className="flex flex-col items-end leading-tight">
                                  <span className="text-[11px] text-foreground/80">
                                    {elapsedRunningMs != null
                                      ? fmtElapsedCompact(elapsedRunningMs)
                                      : "进行中"}
                                  </span>
                                  <span className="text-[9.5px] text-muted-foreground">在途</span>
                                </div>
                              ) : (
                                <div className="flex flex-col items-end leading-tight">
                                  <span>{fmtSpeed(r.tokensPerSec)}</span>
                                  <span className="text-[10px] text-muted-foreground">
                                    解 {fmtSpeed(r.decodeTokensPerSec)}
                                  </span>
                                </div>
                              )}
                            </Hint>
                            {rDeltas?.map((fd) => (
                              <span
                                key={fd.id}
                                className="delta-fly rounded-full border border-border bg-popover px-1.5 py-px font-mono text-[10px] font-semibold shadow-md"
                                style={
                                  {
                                    right: "8px",
                                    top: "50%",
                                    marginTop: "-9px",
                                    color: fd.color,
                                    "--fly-dx": `${fd.dx}px`,
                                  } as CSSProperties
                                }
                              >
                                {fmtDeltaTokens(fd.delta)}
                              </span>
                            ))}
                          </td>
                          <td className={TD_NUM}>
                            {rowRunning ? (
                              <EmptyDash />
                            ) : (
                              <SplitCost singleCost={r.cost} singleCurrency={r.currency} />
                            )}
                          </td>
                        </tr>
                      );
                    })}
                </Fragment>
              );
            })}
            {query.isPending &&
              groups.length === 0 &&
              Array.from({ length: 5 }).map((_, i) => (
                <tr key={`sk-${i}`}>
                  <td colSpan={8} className="px-2 py-2">
                    <div className="h-4 w-full animate-pulse rounded bg-accent/60" />
                  </td>
                </tr>
              ))}
            {!query.isPending &&
              groups.length === 0 &&
              !error &&
              emptyState(
                statusTab === "running"
                  ? "当前没有正在运行的对话"
                  : searchInput || hasDrillChip
                    ? "没有匹配当前筛选条件的会话"
                    : "该时间范围内没有数据",
                true,
              )}
            {error && emptyState(`加载失败：${error}`)}
          </tbody>
        </table>
      </div>

      <div ref={sentinelRef} className="h-6" aria-hidden />
      {loading && groups.length > 0 && (
        <div className="py-2 text-center text-[11px] text-muted-foreground">加载中…</div>
      )}
      {hasMore && !loading && groups.length > 0 && (
        <div className="py-2 text-center text-[11px] text-muted-foreground">向下滚动加载更多</div>
      )}
    </Panel>
  );
}
