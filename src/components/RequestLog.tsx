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
  DataScope,
  LiveSessionStatus,
  LiveSessionsSummary,
  LiveSubagentStatus,
  OthersBurst,
  OthersBurstFilters,
  OthersClientTicks,
  RequestGroup,
  RequestLogFilters,
  RequestLogSortKey,
  RequestRow,
  SourceFilter,
  SourceId,
  StepToolSummary,
  ErrorAttributionBreakdown,
  WorkerFailureSummary,
  WorkerRunOutcome,
} from "../../shared/types";
import { api, type Range } from "../api";
import {
  fmtConcurrency,
  fmtDuration,
  fmtNumber,
  fmtSeconds,
  fmtSpeed,
  fmtTokens,
  hasConcurrency,
  isCnyCurrency,
  moneyRate,
} from "../format";
import { SOURCE_ORDER, sourceColorVar, sourceLabel, sourceMeta } from "@/lib/sourceRegistry";
import { normalizeModelKey, pickCanonicalModelLabel } from "../lib/modelNormalize";
import { resolveTtftThresholds } from "../lib/ttftScale";
import type { DrillTimeRange } from "@/lib/trendGranularity";
import { CalendarClock, ChevronDown, ChevronRight, GitBranch, ScrollText, X } from "lucide-react";
import { Panel } from "./ui/panel";
import { Hint, HintText } from "./ui/hint";
import { Segmented, type SegmentedOption } from "./ui/segmented";
import { SearchInput } from "./ui/search-input";
import { SourceDot, SourceDotStack } from "./SourceBadge";
import { BenchmarkTag } from "./ui/benchmark-tag";
import { OthersPulsePill } from "./request-log/ActivityTicks";
import { OthersBurstRow, OthersFilterStrip, othersClientColor } from "./request-log/OthersBurstRows";
import { StatusDot, type StatusKind } from "./ui/status-dot";
import { HitRatePill, StackBar, TtftPill } from "./ui/data-viz";
import {
  OdometerTokens,
  ShimmerTitle,
  fmtDeltaTokens,
  liveDotDurationSec,
} from "./ui/odometer";
import {
  EmptyDash,
  FLOW_HINT,
  HIT_RATE_HINT,
  HOVER_DIM,
  SPEED_HINT,
  SortableTh,
  SplitCost,
  TABLE_BASE,
  TD_BASE,
  TD_NUM,
  THEAD_STICKY,
  TH_BASE,
  TOKENS_HINT,
  TR_CHILD,
  TR_ROW,
} from "./ui/data-table";
import { useDebouncedValue } from "../hooks/useDebouncedValue";
import {
  BREAKDOWN_CARD_CLASS,
  BreakdownCard,
  bucketFill,
  bucketSegmentColor,
  CompositionBar,
  Legend,
  modelOpacity,
  Swatch,
  type BreakdownBucket,
  type BreakdownLive,
  StatStrip,
  type BreakdownMetric,
  type BreakdownModelGroup,
  type BucketTier,
} from "./request-log/BreakdownCard";
import { cn } from "@/lib/utils";

/** 每页根会话数；滚动到底自动追加下一页 */
const PAGE_SIZE = 15;
/** 外部调用波次分页大小 */
const OTHERS_PAGE_SIZE = 20;
const OTHERS_CLIENT_PROJECTS = new Set(["SayIt", "Folia", "GameHot", "WorkBuddy", "豆包工作"]);
type RequestLogTab = "all" | "running" | "others";

export interface RequestLogDrillFilter {
  search?: string;
  status?: "all" | "running" | "completed" | "error" | "cancelled";
  /** 模糊子串匹配（向后兼容旧调用） */
  model?: string;
  /** 精确多模型匹配（忽略大小写，优先于 model；支持原始单模型与聚合别名集合） */
  models?: string[];
  /** 模型芯片展示名（未传时回退 model 或 models[0]） */
  modelLabel?: string;
  /** 精确多供应商匹配（带来源前缀的 providerId） */
  providers?: string[];
  /** 供应商芯片展示名 */
  providerLabel?: string;
  project?: string;
  projectLabel?: string;
  sessionId?: string;
  /** 局部时间段覆写（精确到毫秒，不动侧栏全局时间范围） */
  timeRange?: DrillTimeRange;
  /** 局部来源覆写（不动侧栏全局数据源；仅在图表卡片点单个 Agent 时传入） */
  sourceOverride?: SourceId;
  /** 仅展示多 Agent 跨源协作会话 */
  collabOnly?: boolean;
  /** 兼容旧调用的兜底展示名 */
  label?: string;
  /** 由 App.drillToLog 分配的递增序号：仅新跳转时复位搜索词与运行中状态，移除单个芯片时不误清 */
  drillSeq?: number;
}

/** 清理掉值为空的字段；若已无任何有效下钻条件返回 null */
function normalizeDrillFilter(next: RequestLogDrillFilter): RequestLogDrillFilter | null {
  const hasModels = Boolean(next.models && next.models.length > 0);
  const hasProviders = Boolean(next.providers && next.providers.length > 0);
  const hasStatus = Boolean(next.status && next.status !== "all" && next.status !== "running");
  const hasAny = Boolean(
    next.timeRange ||
      next.sourceOverride ||
      hasModels ||
      next.model ||
      hasProviders ||
      next.project ||
      next.sessionId ||
      hasStatus ||
      next.collabOnly,
  );
  if (!hasAny) return null;
  return {
    ...next,
    models: hasModels ? next.models : undefined,
    modelLabel: hasModels || next.model ? next.modelLabel : undefined,
    providers: hasProviders ? next.providers : undefined,
    providerLabel: hasProviders ? next.providerLabel : undefined,
    projectLabel: next.project ? next.projectLabel : undefined,
  };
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
      className={cn(
        "flex min-w-0 items-baseline gap-1 font-mono text-[10.5px] tabular-nums text-muted-foreground",
        HOVER_DIM,
      )}
      title={full}
    >
      <span className="shrink-0">{md}</span>
      {!compact && <span className="shrink-0">{hm}</span>}
    </div>
  );
}

interface ModelUsage {
  modelId: string;
  source: string;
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
  const clean = agent
    .replace(/^zcode-/, "")
    .replace(/^dsh-worker:/, "")
    .trim();
  if (!clean || clean === "main" || clean === "dsh") return null;
  return clean;
}

interface ModelUsageGroup {
  source: string;
  canonicalKey: string;
  members: Map<string, number>;
}

function modelBreakdown(requests: RequestRow[]): ModelBreakdown {
  const main = new Map<string, ModelUsageGroup>();
  const sub = new Map<string, ModelUsageGroup>();
  for (const r of requests) {
    const bucket = isSubagentRow(r) ? sub : main;
    const canonicalKey = normalizeModelKey(r.modelId);
    const key = `${r.source}:${canonicalKey}`;
    const group =
      bucket.get(key) ??
      { source: r.source, canonicalKey, members: new Map<string, number>() };
    group.members.set(
      r.modelId,
      (group.members.get(r.modelId) ?? 0) + r.inputTokens + r.outputTokens,
    );
    bucket.set(key, group);
  }
  const toUsage = (groups: Map<string, ModelUsageGroup>): ModelUsage[] =>
    [...groups.values()]
      .map((group) => {
        const members = [...group.members.entries()].map(([modelId, tokens]) => ({ modelId, tokens }));
        return {
          modelId: pickCanonicalModelLabel(group.canonicalKey, members),
          source: group.source,
          tokens: members.reduce((sum, member) => sum + member.tokens, 0),
        };
      })
      .sort((a, b) => b.tokens - a.tokens);
  const mainModels = toUsage(main);
  const subModels = toUsage(sub);
  const primary = mainModels[0] ?? subModels[0] ?? null;
  const distinct = new Set([...mainModels, ...subModels].map((m) => m.modelId));
  return {
    primary,
    main: mainModels,
    sub: subModels,
    otherCount: Math.max(0, distinct.size - (primary ? 1 : 0)),
  };
}

interface SourceTokenShare {
  source: string;
  tokens: number;
  calls: number;
}

function groupSourceBreakdown(g: RequestGroup): SourceTokenShare[] {
  const map = new Map<string, SourceTokenShare>();
  for (const r of g.requests) {
    const cur = map.get(r.source) ?? { source: r.source, tokens: 0, calls: 0 };
    cur.tokens += r.inputTokens + r.outputTokens;
    cur.calls += Math.max(1, r.callCount ?? 1);
    map.set(r.source, cur);
  }
  const order = (id: string) => {
    if (id === g.source) return -1;
    const idx = SOURCE_ORDER.indexOf(id as SourceId);
    return idx >= 0 ? idx : 99;
  };
  return [...map.values()].sort((a, b) => order(a.source) - order(b.source));
}

function formatLivePhaseLabel(
  phase: LiveSessionStatus["mainPhase"] | LiveSubagentStatus["phase"] | undefined,
  toolName?: string | null,
  activeSubagents = 0,
): string {
  switch (phase) {
    case "generating":
      return "流式生成中";
    case "tool":
      return toolName ? `执行 ${toolName}` : "执行工具中";
    case "thinking":
      return "思考等待中";
    case "waiting_subagents":
      return activeSubagents > 0 ? `等待 ${activeSubagents} 个子智能体` : "等待子智能体";
    case "grace":
      return "工具间隙宽限";
    case "idle":
    case undefined:
      return "思考等待中";
  }
}

function subagentPhaseText(s: LiveSubagentStatus): string {
  if (s.phase === "generating") {
    return s.liveTps >= 1 ? `${fmtSpeed(s.liveTps)} tok/s` : "首字等待";
  }
  if (s.phase === "tool") {
    return s.toolName ? `工具 · ${s.toolName}` : "执行工具";
  }
  if (s.phase === "thinking") return "思考等待";
  return "间隙";
}

function subagentDisplayName(s: LiveSubagentStatus): string {
  const clean = shortAgentName(s.agent);
  if (clean) return clean;
  const colon = s.sessionId.indexOf(":");
  const raw = colon >= 0 ? s.sessionId.slice(colon + 1) : s.sessionId;
  return raw.length > 10 ? raw.slice(0, 8) : raw;
}

/** 并发子智能体实时卡：与列悬停卡同一骨架（小标题 + 主数字 + 指标格 + 按 Agent 分组的明细） */
function SubagentsHintCard({ info }: { info: LiveSessionStatus }) {
  const list = info.subagents ?? [];
  const genCnt = info.generatingSubagents ?? list.filter((s) => s.phase === "generating").length;
  const toolCnt = list.filter((s) => s.phase === "tool").length;
  const waitCnt = list.filter((s) => s.phase === "thinking" || s.phase === "grace").length;
  const groups = new Map<string, LiveSubagentStatus[]>();
  for (const sub of list) {
    const src = sub.source ?? info.source;
    const arr = groups.get(src) ?? [];
    arr.push(sub);
    groups.set(src, arr);
  }
  const order = (id: string) => (id === info.source ? -1 : SOURCE_ORDER.indexOf(id as SourceId) + 1 || 99);
  const grouped = [...groups.entries()].sort((x, y) => order(x[0]) - order(y[0]));

  return (
    <div>
      <div className="text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
        并发子智能体{grouped.length > 1 ? " · 按 Agent 拆分" : ""}
      </div>
      <div className="mt-1.5 flex items-center gap-1.5">
        <span className="text-[20px] font-semibold leading-none tabular-nums">{info.activeSubagents}</span>
        <span className="text-[11px] text-muted-foreground">个运行中</span>
        {info.liveTps >= 1 && (
          <span className="ml-auto font-mono text-[11px] font-semibold text-clay tabular-nums">
            {fmtSpeed(info.liveTps)} tok/s
          </span>
        )}
      </div>
      <StatStrip
        items={[
          { label: "吐字中", value: String(genCnt) },
          { label: "执行工具", value: String(toolCnt) },
          { label: "思考 / 间隙", value: String(waitCnt) },
        ]}
      />
      {grouped.length > 0 && (
        <div className="mt-2.5 max-h-[220px] space-y-2 overflow-y-auto pr-0.5">
          {grouped.map(([src, subs]) => (
            <div key={src}>
              <div className="flex items-center justify-between pb-0.5 text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
                <span style={{ color: sourceMeta(src)?.textVar }}>{sourceLabel(src)}</span>
                <span className="tabular-nums">{subs.length}</span>
              </div>
              <div className="space-y-0.5">
                {subs.map((sub) => (
                  <div key={sub.sessionId} className="flex items-center gap-2 py-[2px]">
                    <span
                      className={cn("inline-block size-2 shrink-0 rounded-[2px]", sub.phase === "generating" && "dot-live")}
                      style={
                        sub.phase === "generating"
                          ? bucketFill("main", src)
                          : sub.phase === "tool"
                            ? bucketFill("sub", src)
                            : { boxShadow: "inset 0 0 0 1px var(--cds-text-muted)" }
                      }
                      aria-hidden
                    />
                    <span className="min-w-0 flex-1 truncate font-mono text-[10.5px] text-foreground/90">
                      {subagentDisplayName(sub)}
                    </span>
                    <span className="shrink-0 font-mono text-[10px] text-muted-foreground tabular-nums">
                      {subagentPhaseText(sub)}
                    </span>
                  </div>
                ))}
              </div>
            </div>
          ))}
        </div>
      )}
      <div className="mt-2.5 border-t border-border/50 pt-1.5 text-[9.5px] leading-snug text-muted-foreground/75">
        实心 = 吐字中 · 斜纹 = 执行工具 · 空心 = 思考或间隙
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

/** 一组请求里 Token 用量最多的模型（含其计价币种） */
function dominantModel(rows: RequestRow[]): { modelId: string; tokens: number; cny: boolean } | null {
  const byModel = new Map<
    string,
    { canonicalKey: string; members: Map<string, number>; cny: boolean }
  >();
  for (const r of rows) {
    const canonicalKey = normalizeModelKey(r.modelId);
    const cur =
      byModel.get(canonicalKey) ??
      { canonicalKey, members: new Map<string, number>(), cny: isCnyCurrency(r.currency) };
    cur.members.set(r.modelId, (cur.members.get(r.modelId) ?? 0) + r.inputTokens + r.outputTokens);
    byModel.set(canonicalKey, cur);
  }
  let best: { modelId: string; tokens: number; cny: boolean } | null = null;
  for (const group of byModel.values()) {
    const members = [...group.members.entries()].map(([modelId, tokens]) => ({ modelId, tokens }));
    const tokens = members.reduce((sum, member) => sum + member.tokens, 0);
    if (!best || tokens > best.tokens) {
      best = {
        modelId: pickCanonicalModelLabel(group.canonicalKey, members),
        tokens,
        cny: group.cny,
      };
    }
  }
  return best;
}

/** 一组请求里 Token 用量最多的模型所用的计价币种；用于双币种费用单元的上行（主色）币种 */
function dominantCurrency(rows: RequestRow[]): "usd" | "cny" | null {
  const best = dominantModel(rows);
  return best ? (best.cny ? "cny" : "usd") : null;
}

/** 会话行主模型：主智能体（非子行）用量最多的模型，没有主步骤时回退全组 */
function groupPrimaryModel(g: RequestGroup) {
  return dominantModel(g.requests.filter((r) => !isGroupChildRow(g, r))) ?? dominantModel(g.requests);
}

/** 会话行费用主币种：优先取主智能体（非子行）主力模型的币种，没有主步骤时回退全组 */
function groupPrimaryCurrency(g: RequestGroup): "usd" | "cny" {
  const best = groupPrimaryModel(g);
  return best ? (best.cny ? "cny" : "usd") : "cny";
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
  const running = requests.reduce((s, r) => s + (r.status === "running" ? Math.max(1, r.callCount ?? 1) : 0), 0);
  const cancelled = requests.reduce(
    (s, r) => s + (r.status === "cancelled" ? Math.max(1, r.callCount ?? 1) : 0),
    0,
  );
  const maxDuration = Math.max(...requests.map((r) => r.durationMs ?? 0), 1);
  const totalDuration = requests.reduce((s, r) => s + (r.durationMs ?? 0), 0);

  let outputAll = 0;
  let durationAll = 0;
  let decodeOutput = 0;
  let decodeDuration = 0;
  let ttftSum = 0;
  let ttftCount = 0;
  const flowIntervals: Array<[number, number]> = [];
  for (const r of requests) {
    if (r.status !== "completed") continue;
    if (r.durationMs != null && r.durationMs > 0) {
      outputAll += r.outputTokens;
      durationAll += r.durationMs;
      flowIntervals.push([r.startedAt, r.startedAt + r.durationMs]);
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

  // 流速 = Σ输出 ÷ 请求活跃墙钟并集（与总速度同口径，并发请求重叠的墙钟只算一次）
  flowIntervals.sort((a, b) => a[0] - b[0]);
  let flowActiveMs = 0;
  let flowCurStart = -1;
  let flowCurEnd = -1;
  for (const [start, end] of flowIntervals) {
    if (end <= start) continue;
    if (flowCurStart < 0) {
      flowCurStart = start;
      flowCurEnd = end;
    } else if (start <= flowCurEnd) {
      if (end > flowCurEnd) flowCurEnd = end;
    } else {
      flowActiveMs += flowCurEnd - flowCurStart;
      flowCurStart = start;
      flowCurEnd = end;
    }
  }
  if (flowCurStart >= 0) flowActiveMs += flowCurEnd - flowCurStart;

  const modelUsage = modelBreakdown(requests);
  const modelTokens = new Map<string, number>();
  for (const m of [...modelUsage.main, ...modelUsage.sub]) {
    modelTokens.set(m.modelId, (modelTokens.get(m.modelId) ?? 0) + m.tokens);
  }
  const models = [...modelTokens.entries()]
    .map(([modelId, tokens]) => ({ modelId, tokens }))
    .sort((a, b) => b.tokens - a.tokens);

  return {
    calls,
    input,
    output,
    cacheRead,
    cacheCreate,
    costUsd,
    costCny,
    errors,
    running,
    cancelled,
    maxDuration,
    totalDuration,
    modelUsage,
    models,
    speed: durationAll > 0 ? outputAll / (durationAll / 1000) : null,
    decode: decodeDuration > 0 ? decodeOutput / (decodeDuration / 1000) : null,
    flow: flowActiveMs > 0 ? outputAll / (flowActiveMs / 1000) : null,
    flowOutput: outputAll,
    flowActiveMs,
    concurrency: flowActiveMs > 0 ? durationAll / flowActiveMs : null,
    ttft: ttftCount > 0 ? ttftSum / ttftCount : null,
    ttftSum,
    ttftCount,
  };
}

/**
 * 流速悬停卡的折线序列：沿「活跃墙钟并集」等距采样，每个采样点取当时所有在跑请求的
 * 瞬时总速度之和。只走有请求在跑的时间，避免对话中间等用户/等工具的空档把折线压成直线。
 */
function flowSparkline(requests: RequestRow[], samples = 56): number[] {
  const intervals: Array<{ start: number; end: number; speed: number }> = [];
  for (const r of requests) {
    if (r.status !== "completed") continue;
    if (r.durationMs == null || r.durationMs <= 0) continue;
    intervals.push({
      start: r.startedAt,
      end: r.startedAt + r.durationMs,
      speed: r.outputTokens / (r.durationMs / 1000),
    });
  }
  if (intervals.length < 2) return [];

  intervals.sort((a, b) => a.start - b.start);
  const segments: Array<[number, number]> = [];
  for (const it of intervals) {
    const last = segments[segments.length - 1];
    if (last && it.start <= last[1]) {
      if (it.end > last[1]) last[1] = it.end;
    } else {
      segments.push([it.start, it.end]);
    }
  }
  let totalActive = 0;
  for (const [s, e] of segments) totalActive += e - s;
  if (totalActive <= 0) return [];

  const events: Array<{ t: number; delta: number }> = [];
  for (const it of intervals) {
    events.push({ t: it.start, delta: it.speed }, { t: it.end, delta: -it.speed });
  }
  events.sort((a, b) => a.t - b.t);

  const values: number[] = [];
  let evIdx = 0;
  let cur = 0;
  let segIdx = 0;
  let segAcc = 0;
  for (let k = 0; k < samples; k++) {
    const target = (k / (samples - 1)) * totalActive;
    while (segIdx < segments.length - 1 && target > segAcc + (segments[segIdx][1] - segments[segIdx][0])) {
      segAcc += segments[segIdx][1] - segments[segIdx][0];
      segIdx++;
    }
    const seg = segments[segIdx];
    const offset = Math.min(Math.max(target - segAcc, 0), seg[1] - seg[0]);
    const t = seg[0] + offset;
    while (evIdx < events.length && events[evIdx].t <= t) {
      cur += events[evIdx].delta;
      evIdx++;
    }
    values.push(Math.max(0, cur));
  }
  // 轻量平滑：相邻三点加权平均，压掉单点尖刺，让向上折线更稳
  return values.map((v, i) => {
    if (i === 0 || i === values.length - 1) return v;
    return (values[i - 1] + v * 2 + values[i + 1]) / 4;
  });
}

/** 按 Windows WebView2 实测校准 font-mono text-[10px] 字符宽（ASCII 5.88px / CJK 10px） */
function estimateMono10Width(text: string): number {
  let w = 0;
  for (const ch of text) {
    w += ch.charCodeAt(0) > 0x7f ? 10 : 5.88;
  }
  return Math.ceil(w);
}

/** 估算单个模型胶囊（含可选 +N 或子行元标签）所需单元格总宽（含 px-2 两侧 16px 内边距） */
function estimateModelCellNeed(modelLabel: string, extraPx = 0): number {
  const badgeW = estimateMono10Width(shortModelId(modelLabel)) + 12;
  return badgeW + extraPx + 16;
}

/** 按当前可见行估算「模型」列宽：4px 步进向上取整，窄窗 [100, 132]px、常规 [104, 148]px */
function resolveDynamicModelWidth(containerW: number, rawMaxNeed: number): number {
  const narrow = containerW < 840;
  const minW = narrow ? 100 : 104;
  const maxW = narrow ? 132 : 148;
  if (!(rawMaxNeed > 0)) return narrow ? 120 : 132;
  const stepped = Math.ceil(rawMaxNeed / 4) * 4;
  return Math.max(minW, Math.min(maxW, stepped));
}

/**
 * 紧凑列宽分配：
 * 对话 | [时间] | 模型 | 首字 | 命中率 | Tokens | 速度 | 流速 | 费用 | 报错
 * - 「时间」列由设置开关控制显隐；
 * - 「请求数」以灰色角标形式位于「对话」末尾（悬停仍展示主 / 子智能体请求矩阵）；
 * - 「模型」列宽按当前可见行模型名长度动态贴合（[104, 148]px，窄窗 [100, 132]px），避免右侧大块空白；
 * - 「首字」为无圆点带底色药丸（8.4s），60px 贴合内容；
 * - 最右「报错」列（48px 居中柔红药丸，无错极淡横线）占满整行高热区并支持排序；
 * - 回收 Tokens / 速度 / 流速 / 费用 四列冗余宽度（合计 38px），在常规窗口留足对话标题与角标空间；
 * - 宽窗 colGap 封顶 18px，剩余空间继续归还「对话」列。
 */
function computeRequestColumns(containerW: number, showTime: boolean, modelW: number) {
  const narrow = containerW < 840;
  const ultraNarrow = containerW < 720;
  const timeW = ultraNarrow ? 50 : 80;
  const ttftW = 60;
  const hitW = 68;
  const tokW = narrow ? 80 : 86;
  const spdW = 58;
  const flowW = 56;
  const costW = 62;
  const errW = 48;

  const fixedSum =
    (showTime ? timeW : 0) +
    modelW +
    ttftW +
    hitW +
    tokW +
    spdW +
    flowW +
    costW +
    errW;
  const minTitle = showTime ? 160 : 170;
  const floor = fixedSum + minTitle;
  const middle = [
    ...(showTime ? [timeW] : []),
    modelW,
    ttftW,
    hitW,
    tokW,
    spdW,
    flowW,
    costW,
    errW,
  ];
  const colCount = middle.length + 1;

  if (containerW <= floor) {
    return {
      widths: [minTitle, ...middle],
      colGap: 0,
      minWidth: containerW < floor ? floor : undefined,
      compactTime: ultraNarrow,
    };
  }

  const availTitle = containerW - fixedSum;
  const titleCap = Math.max(500, Math.round(containerW * 0.54));
  let titleW = Math.min(availTitle, titleCap);
  const extra = availTitle - titleW;
  const colGap = extra > 4 ? Math.min(18, extra / (colCount - 1)) : 0;
  const usedExtra = colGap * (colCount - 1);
  titleW += Math.max(0, extra - usedExtra);

  return {
    widths: [titleW, ...middle.map((w) => w + colGap)],
    colGap,
    minWidth: undefined,
    compactTime: ultraNarrow,
  };
}

const ALL_STATUS_TABS: SegmentedOption<RequestLogTab>[] = [
  { value: "all", label: "全部" },
  { value: "running", label: "运行中" },
  { value: "others", label: "外部调用" },
];

interface FlyingDelta {
  id: number;
  delta: number;
  color: string;
  dx: number;
}

interface SubtaskTimelineItem {
  kind: "subtask";
  key: string;
  sessionId: string;
  source: string;
  isCrossSource: boolean;
  roleName: string | null;
  title: string;
  rows: RequestRow[];
  stats: ReturnType<typeof groupStats>;
  toolErrors: number;
  sortTime: number;
  liveSub: LiveSubagentStatus | null;
  workerOutcome?: WorkerRunOutcome | null;
}

interface MainTimelineItem {
  kind: "main";
  row: RequestRow;
  index: number;
  sortTime: number;
}

type GroupTimelineItem = MainTimelineItem | SubtaskTimelineItem;

function isGroupChildRow(g: RequestGroup, r: RequestRow): boolean {
  if (isSubagentRow(r)) return true;
  if (r.source !== g.source) return true;
  if (r.sessionId && r.sessionId !== g.sessionId) return true;
  return false;
}

/** 模型分组（模型用量卡）：按 Token 降序；超过 4 个时保留前 3 个，其余合并为「其他 N 个模型」 */
function modelGroups(rows: RequestRow[]): BreakdownModelGroup[] {
  const byModel = new Map<
    string,
    { canonicalKey: string; members: Map<string, number>; rows: RequestRow[] }
  >();
  for (const r of rows) {
    const canonicalKey = normalizeModelKey(r.modelId);
    const group = byModel.get(canonicalKey) ?? {
      canonicalKey,
      members: new Map<string, number>(),
      rows: [],
    };
    group.members.set(
      r.modelId,
      (group.members.get(r.modelId) ?? 0) + r.inputTokens + r.outputTokens,
    );
    group.rows.push(r);
    byModel.set(canonicalKey, group);
  }
  const labelOf = (group: { canonicalKey: string; members: Map<string, number> }) =>
    pickCanonicalModelLabel(
      group.canonicalKey,
      [...group.members.entries()].map(([modelId, tokens]) => ({ modelId, tokens })),
    );
  const tokens = (group: { members: Map<string, number> }) =>
    [...group.members.values()].reduce((sum, value) => sum + value, 0);
  const sorted = [...byModel.entries()].sort((a, b) => tokens(b[1]) - tokens(a[1]));
  const head = sorted.length > 4 ? sorted.slice(0, 3) : sorted;
  const groups: BreakdownModelGroup[] = head.map(([key, group]) => {
    const label = labelOf(group);
    return {
      key: `model-group:${key}`,
      label,
      title: label,
      stats: groupStats(group.rows),
    };
  });
  if (sorted.length > 4) {
    const rest = sorted.slice(3);
    groups.push({
      key: "__other__",
      label: `其他 ${rest.length} 个模型`,
      title: rest.map(([, group]) => labelOf(group)).join("\n"),
      other: true,
      stats: groupStats(rest.flatMap(([, group]) => group.rows)),
    });
  }
  return groups;
}

/** 会话行执行单元：主智能体（非子行）+ 子智能体按执行 Agent（数据源）归类，同源在前、其余按固定来源顺序 */
function agentBuckets(g: RequestGroup, withModels = false): BreakdownBucket[] {
  const mainRows: RequestRow[] = [];
  const subRows = new Map<string, RequestRow[]>();
  for (const r of g.requests) {
    if (!isGroupChildRow(g, r)) {
      mainRows.push(r);
      continue;
    }
    const list = subRows.get(r.source) ?? [];
    list.push(r);
    subRows.set(r.source, list);
  }
  const order = (id: string) => (id === g.source ? -1 : SOURCE_ORDER.indexOf(id as SourceId) + 1 || 99);
  const buckets: BreakdownBucket[] = [];
  if (mainRows.length > 0) {
    buckets.push({
      key: "main",
      tier: "main",
      source: g.source,
      tasks: 0,
      stats: groupStats(mainRows),
      models: withModels ? modelGroups(mainRows) : undefined,
    });
  }
  for (const [src, rows] of [...subRows.entries()].sort((a, b) => order(a[0]) - order(b[0]))) {
    buckets.push({
      key: `sub:${src}`,
      tier: "sub",
      source: src,
      tasks: new Set(rows.map((r) => r.sessionId || r.id)).size,
      stats: groupStats(rows),
      models: withModels ? modelGroups(rows) : undefined,
    });
  }
  return buckets;
}

function sessionLiveBanner(info: LiveSessionStatus | null): BreakdownLive | null {
  if (!info) return null;
  const label = info.isGrace
    ? "工具间隙宽限"
    : info.activeSubagents > 0
      ? info.generatingSubagents > 0 && info.generatingSubagents < info.activeSubagents
        ? `${info.activeSubagents} 子运行（${info.generatingSubagents} 吐字）`
        : `实时吞吐（含 ${info.activeSubagents} 子）`
      : info.mainPhase === "tool"
        ? formatLivePhaseLabel("tool", info.mainToolName)
        : "实时吞吐";
  const value =
    info.liveTps >= 1
      ? `${fmtSpeed(info.liveTps)} tok/s`
      : info.isGrace
        ? "等待下一步"
        : info.mainPhase === "tool"
          ? "工具运行中"
          : info.mainPhase === "waiting_subagents"
            ? `${info.activeSubagents} 子活跃`
            : "思考等待中";
  return { label, value };
}

/**
 * 会话行悬停卡：数据在卡片打开时才计算（Radix 只在打开时挂载内容），
 * 避免每秒的运行态重渲染为每一行重复分桶。
 */
function GroupBreakdown({
  g,
  metric,
  live,
  expectedNonzeroCount = 0,
}: {
  g: RequestGroup;
  metric: BreakdownMetric;
  live?: BreakdownLive | null;
  /** 仅在调用统计卡底部补一行说明；不占对话行标题空间 */
  expectedNonzeroCount?: number;
}) {
  const subRows = g.requests.filter((r) => isGroupChildRow(g, r));
  // 仅 Antigravity 对话 + 主模型为 Gemini 放宽到 15s/30s；子智能体行（含 DSH worker）在卡内仍走默认 5s/10s
  const ttftThresholds = resolveTtftThresholds(g.source, groupPrimaryModel(g)?.modelId);
  return (
    <>
      <BreakdownCard
        metric={metric}
        total={groupStats(g.requests)}
        buckets={agentBuckets(g, true)}
        subTotal={subRows.length > 0 ? groupStats(subRows) : null}
        primaryCurrency={groupPrimaryCurrency(g)}
        scope="session"
        live={live}
        sparkline={metric === "flow" ? flowSparkline(g.requests) : undefined}
        ttftNote={g.source === "antigravity" ? "含思考段" : undefined}
        ttftThresholds={ttftThresholds}
      />
      {expectedNonzeroCount > 0 && (
        <div className="mt-2 border-t border-border/50 pt-1.5 text-[9.5px] leading-snug text-muted-foreground/75">
          另有 {fmtNumber(expectedNonzeroCount)} 次非零退出，未计入报错与红点。
        </div>
      )}
    </>
  );
}

/** 子任务汇总行悬停卡：单一执行单元（子智能体） */
function SubtaskBreakdown({
  rows,
  source,
  metric,
  live,
}: {
  rows: RequestRow[];
  source: string;
  metric: BreakdownMetric;
  live?: BreakdownLive | null;
}) {
  const stats = groupStats(rows);
  return (
    <BreakdownCard
      metric={metric}
      total={stats}
      buckets={[
        { key: "only", tier: "sub", source, tasks: 0, stats, models: modelGroups(rows) },
      ]}
      primaryCurrency={dominantCurrency(rows) ?? "cny"}
      scope="subtask"
      live={live}
    />
  );
}

/** 单步行悬停卡：首字与速度取该请求的原始字段（进行中/失败行也保留已知值） */
function RequestBreakdown({
  r,
  tier,
  metric,
  maxMs,
  liveTps,
  elapsedMs,
}: {
  r: RequestRow;
  tier: BucketTier;
  metric: BreakdownMetric;
  maxMs: number;
  liveTps?: number | null;
  elapsedMs?: number | null;
}) {
  const base = groupStats([r]);
  const ttft = r.timeToFirstTokenMs;
  const stats = {
    ...base,
    totalDuration: Math.max(r.durationMs ?? 0, 0),
    ttft,
    ttftSum: ttft ?? 0,
    ttftCount: ttft != null ? 1 : 0,
    speed: r.tokensPerSec,
    decode: r.decodeTokensPerSec,
  };
  const live: BreakdownLive | null =
    r.status === "running"
      ? {
          label: "流式进行中",
          value:
            liveTps && liveTps >= 1
              ? `${fmtSpeed(liveTps)} tok/s`
              : elapsedMs != null
                ? `已耗时 ${fmtElapsedCompact(elapsedMs)}`
                : "思考中",
        }
      : null;
  return (
    <BreakdownCard
      metric={metric}
      total={stats}
      buckets={[{ key: "only", tier, source: r.source, tasks: 0, stats }]}
      primaryCurrency={isCnyCurrency(r.currency) ? "cny" : "usd"}
      scope="request"
      waterfallMaxMs={maxMs}
      live={metric === "ttft" || metric === "speed" ? live : null}
      status={r.status}
    />
  );
}

/** 清理 `[worker:preset·项目名]` 标签中与角色名重复的前缀，保留清晰任务说明 */
function cleanSubtaskTitle(rawTitle: string | null | undefined, roleName: string | null): string | null {
  const t = rawTitle?.trim();
  if (!t) return null;
  const m = t.match(/^\[worker:([^·\]]+)(?:·([^\]]+))?\]$/);
  if (m) {
    const head = m[1]?.trim() ?? "";
    const tail = m[2]?.trim() ?? "";
    if (tail && (!roleName || head === roleName)) return tail;
    return tail ? `${head} · ${tail}` : head;
  }
  return t;
}

function workerFailureLabel(w: WorkerRunOutcome): string {
  switch (w.failureKind) {
    case "timeout":
      return "超时强杀";
    case "crash":
      return "进程崩溃";
    case "no_receipt":
      return "外部强杀";
    case "rule_abort":
      return "规则中止";
    case "exit_error":
      return w.exitCode != null ? `退出码 ${w.exitCode}` : "异常退出";
    case null:
    default:
      return "Worker 失败";
  }
}

/** 报错类别中文标签（与后端 normalize_model_error_category 的 key 一一对应） */
const MODEL_ERROR_LABEL: Record<string, string> = {
  rate_limit: "限流 / 配额",
  timeout: "请求超时",
  server_error: "服务端错误",
  network_stream: "网络 / 流中断",
  context_exceeded: "上下文超限",
  auth: "鉴权 / 凭据",
  invalid_request: "请求参数错误",
  worker_timeout: "超时强杀中断",
  worker_crash: "进程崩溃中断",
  worker_no_receipt: "外部强杀中断",
  worker_rule_abort: "规则中止中断",
  worker_exit_error: "异常退出中断",
  session_terminated: "会话终止中断",
  other_model: "其他模型错误",
};

interface AttributionSliceRow {
  key: string;
  label: string;
  kindTag?: string;
  mono?: boolean;
  count: number;
  other?: boolean;
}

/** 超过 5 类时收敛为前 4 + 其他，沿用模型卡行收敛节奏，防悬停卡过高 */
function collapseSlices(rows: AttributionSliceRow[], maxRows = 5): AttributionSliceRow[] {
  const sorted = [...rows].filter((r) => r.count > 0).sort((a, b) => b.count - a.count || a.key.localeCompare(b.key));
  if (sorted.length <= maxRows) return sorted;
  const head = sorted.slice(0, maxRows - 1);
  const rest = sorted.slice(maxRows - 1);
  const sum = rest.reduce((s, r) => s + r.count, 0);
  return [
    ...head,
    { key: "__other__", label: "其他类型", kindTag: `${rest.length} 项`, count: sum, other: true },
  ];
}

/**
 * 报错归属悬停卡（方案 01 · F1 树形焦点矩阵，348px）：
 * 与同行七列 F1 焦点列矩阵完全同构：顶部主数字 + 统一构成条 + 树形连线明细表
 * （归属/报错项 | 类别 | 次数 W2 胶囊焦点框 | 占总）+ 共享 StatStrip（无灰底框、发丝线、主实/子斜纹）。
 * 子侧无报错时整块隐藏子智能体单元、图例及子侧统计项。
 */
function ErrorAttributionHintCard({
  mainSource,
  subSource,
  breakdown,
  workerSummary,
  ownWorker,
  hiddenInSingleScope,
}: {
  mainSource: string;
  subSource: string | null;
  breakdown: ErrorAttributionBreakdown | null;
  workerSummary: WorkerFailureSummary | null;
  ownWorker: WorkerRunOutcome | null;
  hiddenInSingleScope: boolean;
}) {
  const mainModelErr = breakdown?.mainModelErrors ?? 0;
  const mainToolErr = breakdown?.mainToolErrors ?? 0;
  const childModelErr = breakdown?.childModelErrors ?? 0;
  const childToolErr = breakdown?.childToolErrors ?? 0;
  const mainExpectedNonzero = breakdown?.mainExpectedNonzero ?? 0;
  const childExpectedNonzero = breakdown?.childExpectedNonzero ?? 0;

  const buildCallErrorRows = (
    modelSlices: { key: string; count: number }[] | undefined,
    toolSlices: { key: string; count: number }[] | undefined,
  ): AttributionSliceRow[] =>
    collapseSlices([
      ...(modelSlices ?? []).map((s) => ({
        key: s.key,
        label: MODEL_ERROR_LABEL[s.key] ?? MODEL_ERROR_LABEL.other_model,
        kindTag: "模型",
        count: s.count,
      })),
      ...(toolSlices ?? []).map((s) => {
        const toolName = s.key.startsWith("tool:") ? s.key.slice(5) : s.key;
        return { key: s.key, label: toolName, kindTag: "工具", mono: true, count: s.count };
      }),
    ]);

  const buildExpectedRows = (
    slices: { key: string; count: number }[] | undefined,
  ): AttributionSliceRow[] =>
    collapseSlices(
      (slices ?? []).map((s) => {
        const toolName = s.key.startsWith("tool:") ? s.key.slice(5) : s.key;
        return { key: s.key, label: toolName, kindTag: "工具", mono: true, count: s.count };
      }),
    );

  const mainRows = buildCallErrorRows(breakdown?.mainModelSlices, breakdown?.mainToolSlices);
  const mainTotal = mainRows.reduce((s, r) => s + r.count, 0) || mainModelErr + mainToolErr;
  const mainExpectedRows = buildExpectedRows(breakdown?.mainExpectedNonzeroSlices);
  const childExpectedRows = buildExpectedRows(breakdown?.childExpectedNonzeroSlices);
  const expectedTotal = mainExpectedNonzero + childExpectedNonzero;
  const expectedChips = [
    ...mainExpectedRows.map((r) => ({
      key: `main:${r.key}`,
      label: r.label,
      count: r.count,
      scope: "主",
    })),
    ...childExpectedRows.map((r) => ({
      key: `sub:${r.key}`,
      label: r.label,
      count: r.count,
      scope: "子",
    })),
  ];

  const hasFailedWorkers = Boolean(workerSummary && workerSummary.failedRuns > 0);
  let subRows: AttributionSliceRow[];
  let subTotal: number;
  if (hasFailedWorkers && workerSummary) {
    subRows = [
      { key: "timeout", label: "超时强杀", kindTag: "进程", count: workerSummary.timeoutCount },
      { key: "crash", label: "进程崩溃", kindTag: "进程", count: workerSummary.crashCount },
      { key: "no_receipt", label: "外部强杀", kindTag: "进程", count: workerSummary.noReceiptCount },
      { key: "rule_abort", label: "规则中止", kindTag: "进程", count: workerSummary.ruleAbortCount },
      { key: "exit_error", label: "异常退出", kindTag: "进程", count: workerSummary.exitErrorCount },
    ].filter((r) => r.count > 0);
    subTotal = workerSummary.failedRuns;
  } else {
    subRows = buildCallErrorRows(breakdown?.childModelSlices, breakdown?.childToolSlices);
    subTotal = subRows.reduce((s, r) => s + r.count, 0) || childModelErr + childToolErr;
  }

  // 子侧完全无报错时不渲染子单元、图例和子侧统计项；无子任务时不再出现“子智能体 · 无报错”
  const showSubUnit = hasFailedWorkers || subTotal > 0;
  const hasExpectedNonzero = expectedTotal > 0;
  const effSubSource = workerSummary && workerSummary.totalRuns > 0 ? "dsh" : subSource ?? mainSource;
  const rawGrandTotal = mainTotal + (showSubUnit ? subTotal : 0);
  const grandTotal = rawGrandTotal > 0 ? rawGrandTotal : ownWorker && !ownWorker.ok ? 1 : 0;
  const pctOfGrand = (n: number) => (grandTotal > 0 ? `${Math.round((n / grandTotal) * 100)}%` : "—");
  const heroAux = showSubUnit
    ? hasFailedWorkers && workerSummary
      ? `主 ${fmtNumber(mainTotal)} 步 · 子 ${fmtNumber(subTotal)}/${fmtNumber(workerSummary.totalRuns)} Worker`
      : `主 ${fmtNumber(mainTotal)} · 子 ${fmtNumber(subTotal)}`
    : `模型 ${fmtNumber(mainModelErr)} · 工具 ${fmtNumber(mainToolErr)}`;

  const barGroups = [
    ...(mainRows.length > 0
      ? [
          {
            key: "main",
            parts: mainRows.map((r, i) => ({
              key: r.key,
              value: r.count,
              style: { ...bucketFill("main", mainSource), opacity: modelOpacity(i, r.other) },
            })),
          },
        ]
      : []),
    ...(showSubUnit && subRows.length > 0
      ? [
          {
            key: "sub",
            parts: subRows.map((r, i) => ({
              key: r.key,
              value: r.count,
              style: { ...bucketFill("sub", effSubSource), opacity: modelOpacity(i, r.other) },
            })),
          },
        ]
      : []),
  ];

  const renderTreeSection = (
    tier: BucketTier,
    source: string,
    secLabel: string | null,
    agentTotal: number,
    agentMeta: string | null,
    rows: AttributionSliceRow[],
    nested: boolean,
    firstSection: boolean,
  ) => {
    const meta = sourceMeta(source);
    const secIsFirst = firstSection && Boolean(secLabel);
    const agentIsFirst = firstSection && !secLabel;
    return (
      <Fragment key={`${tier}:${source}`}>
        {secLabel && (
          <tr>
            <td
              colSpan={2}
              className="pb-0.5 pt-2 pr-1 text-[10px] font-medium tracking-[0.04em] text-muted-foreground"
            >
              {secLabel}
            </td>
            <td className={cn("band-col", secIsFirst && "band-top")} />
            <td />
          </tr>
        )}
        <tr className="transition-colors hover:[&>td]:text-foreground">
          <td className="py-1 pr-1 align-middle">
            <div className={cn("flex min-w-0 items-center gap-1.5", nested && "pl-2")}>
              <Swatch tier={tier} source={source} />
              <span
                className="shrink-0 text-[11px] font-medium"
                style={tier === "sub" ? { color: meta?.textVar } : { color: "var(--cds-text-primary)" }}
              >
                {sourceLabel(source)}
              </span>
              {agentMeta && (
                <span className="min-w-0 truncate text-[9.5px] tabular-nums text-muted-foreground">
                  {agentMeta}
                </span>
              )}
            </div>
          </td>
          <td className="px-1 py-1 text-center text-[10px] text-foreground/55">—</td>
          <td
            className={cn(
              "band-col px-1 py-1 text-center text-[11px] font-semibold tabular-nums text-foreground",
              agentIsFirst && "band-top",
            )}
          >
            {fmtNumber(agentTotal)}
          </td>
          <td className="px-1 py-1 text-center text-[11px] tabular-nums text-foreground/55">
            {pctOfGrand(agentTotal)}
          </td>
        </tr>
        {rows.map((r, idx) => {
          const last = idx === rows.length - 1;
          return (
            <tr key={r.key} className="transition-colors hover:[&>td]:text-foreground">
              <td className="relative py-[2.5px] pr-1 align-middle">
                <span
                  className={cn(
                    "absolute top-0 w-px bg-border",
                    nested ? "left-[11.5px]" : "left-[3.5px]",
                    last ? "h-1/2" : "bottom-0",
                  )}
                  aria-hidden
                />
                <span
                  className={cn(
                    "absolute top-1/2 h-px w-[6px] bg-border",
                    nested ? "left-[11.5px]" : "left-[3.5px]",
                  )}
                  aria-hidden
                />
                <div className={cn("flex min-w-0 items-center gap-1.5", nested ? "pl-[22px]" : "pl-[14px]")}>
                  <Swatch tier={tier} source={source} opacity={modelOpacity(idx, r.other)} />
                  <span
                    className={cn(
                      "min-w-0 truncate",
                      r.mono ? "font-mono text-[10px]" : "text-[10.5px]",
                      r.other ? "text-muted-foreground" : "text-foreground/75",
                    )}
                    title={r.mono ? `${r.label} 工具报错` : r.label}
                  >
                    {r.label}
                  </span>
                </div>
              </td>
              <td className="px-1 py-[2.5px] text-center text-[9.5px] tabular-nums text-muted-foreground">
                {r.kindTag ?? "—"}
              </td>
              <td className="band-col px-1 py-[2.5px] text-center text-[10.5px] font-medium tabular-nums text-foreground">
                {fmtNumber(r.count)}
              </td>
              <td className="px-1 py-[2.5px] text-center text-[10px] tabular-nums text-foreground/55">
                {pctOfGrand(r.count)}
              </td>
            </tr>
          );
        })}
      </Fragment>
    );
  };

  const statItems: { label: string; value: string }[] = [
    { label: "主模型报错", value: String(mainModelErr) },
    { label: "主工具报错", value: String(mainToolErr) },
    ...(showSubUnit
      ? [
          { label: "子模型报错", value: String(childModelErr) },
          { label: "子工具报错", value: String(childToolErr) },
        ]
      : []),
  ];
  const okReceipts =
    workerSummary && workerSummary.totalRuns > 0
      ? Math.max(0, workerSummary.totalRuns - workerSummary.failedRuns)
      : null;

  return (
    <div className="w-full">
      <div className="flex items-center justify-between gap-2">
        <span className="truncate text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
          报错归属{showSubUnit ? " · 按执行单元拆分" : ""}
        </span>
        {showSubUnit && <Legend />}
      </div>

      <div className="mt-1.5 flex items-baseline gap-1.5">
        <span className="text-[22px] font-semibold leading-none tabular-nums">
          {fmtNumber(grandTotal)}
        </span>
        <span className="text-[11px] text-muted-foreground">次报错</span>
        <span className="ml-auto truncate text-[11px] tabular-nums text-foreground/75">{heroAux}</span>
      </div>

      {barGroups.length > 0 && <CompositionBar groups={barGroups} />}

      {(mainRows.length > 0 || showSubUnit) && (
        <table className="mt-2.5 w-full table-fixed border-separate border-spacing-0">
          <colgroup>
            <col />
            <col style={{ width: 48 }} />
            <col style={{ width: 58 }} />
            <col style={{ width: 52 }} />
          </colgroup>
          <thead>
            <tr>
              <th className="py-1.5 pl-0 text-left text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
                归属 / 报错项
              </th>
              <th className="px-1 py-1.5 text-center text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
                类别
              </th>
              <th className="px-0.5 py-1.5 text-center text-[10px] font-medium tracking-[0.04em] text-foreground">
                <span className="inline-block rounded-full bg-foreground px-2 py-px font-semibold text-popover">
                  次数
                </span>
              </th>
              <th className="px-1 py-1.5 text-center text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
                占总
              </th>
            </tr>
          </thead>
          <tbody>
            {renderTreeSection(
              "main",
              mainSource,
              showSubUnit ? "主智能体" : null,
              mainTotal,
              null,
              mainRows,
              false,
              true,
            )}
            {showSubUnit &&
              renderTreeSection(
                "sub",
                effSubSource,
                "子智能体",
                subTotal,
                hasFailedWorkers && workerSummary
                  ? `/ ${fmtNumber(workerSummary.totalRuns)} Worker`
                  : null,
                subRows,
                true,
                false,
              )}
            <tr>
              <td className="border-t border-border/50 pt-1.5 text-[11px] font-medium text-foreground/70">
                合计
              </td>
              <td className="border-t border-border/50 pt-1.5" />
              <td className="band-col band-bottom border-t border-border/50 px-1 py-1.5 text-center text-[11px] font-bold tabular-nums text-foreground">
                {fmtNumber(grandTotal)}
              </td>
              <td className="border-t border-border/50 px-1 py-1.5 text-center text-[11px] font-medium tabular-nums text-foreground/70">
                {grandTotal > 0 ? "100%" : "—"}
              </td>
            </tr>
          </tbody>
        </table>
      )}

      {hasExpectedNonzero && (
        <div className="mt-2.5 border-t border-border/50 pt-2">
          <div className="flex items-center justify-between gap-2">
            <div className="flex min-w-0 items-center gap-1.5">
              <span className="size-1.5 shrink-0 rounded-full bg-muted-foreground/45" aria-hidden />
              <span className="truncate text-[10.5px] font-medium" style={{ color: "var(--cds-text-primary)" }}>
                非零退出（不计入报错）
              </span>
            </div>
            <span className="shrink-0 text-[11px] font-semibold tabular-nums">
              {fmtNumber(expectedTotal)}{" "}
              <span className="text-[10px] font-normal text-muted-foreground">次</span>
            </span>
          </div>
          {expectedChips.length > 0 && (
            <div className="mt-1.5 flex flex-wrap gap-1.5">
              {expectedChips.map((c) => (
                <span
                  key={c.key}
                  className="inline-flex items-center gap-1 rounded-full bg-accent/70 px-1.5 py-px font-mono text-[9.5px] text-foreground/80"
                >
                  <span className="font-sans text-muted-foreground">{c.scope}</span>
                  {c.label}
                  <span className="font-sans text-muted-foreground">×{fmtNumber(c.count)}</span>
                </span>
              ))}
            </div>
          )}
        </div>
      )}

      <StatStrip items={statItems} />

      <div className="mt-2 text-[9.5px] leading-snug text-muted-foreground/75">
        {ownWorker && (
          <div className="mb-1 text-foreground/75">
            本 Worker 失败：{workerFailureLabel(ownWorker)}
            {ownWorker.exitCode != null ? `（exit ${ownWorker.exitCode}）` : ""}
          </div>
        )}
        {okReceipts != null && `正常回执 ${fmtNumber(okReceipts)} 次 · `}
        模型 / 工具报错按调用状态计{showSubUnit ? "（含全部子任务，重试另计）" : "（重试另计）"}；预期非零退出单列，不计入报错数；Worker 失败按进程退出计
        {hiddenInSingleScope && (
          <div className="mt-0.5">当前单源视图子智能体仅作外部归属提示，未计入报错列与非零退出说明。</div>
        )}
      </div>
    </div>
  );
}

/**
 * 将主对话内的请求与运行态组装为「主步 + 二级可折叠子任务」时间轴：
 * - 所有同源子智能体与跨源外挂按子 `sessionId` 归并成 1 条子任务汇总行，按首次出现时间嵌在主线原位；
 * - 尚未落库的纯运行中子智能体也生成实时子任务行，避免运行态丢失。
 */
function buildGroupTimeline(
  g: RequestGroup,
  liveInfo: LiveSessionStatus | null,
  nowMs: number,
  workerBySid?: Map<string, WorkerRunOutcome>,
): GroupTimelineItem[] {
  const liveSubBySid = new Map<string, LiveSubagentStatus>();
  for (const sub of liveInfo?.subagents ?? []) {
    liveSubBySid.set(sub.sessionId, sub);
  }

  const items: GroupTimelineItem[] = [];
  const subOrder: string[] = [];
  const subBuckets = new Map<string, RequestRow[]>();

  const toolErrSum = (list: RequestRow[]) =>
    list.reduce((sum, r) => sum + (r.tools ?? []).reduce((a, t) => a + t.errors, 0), 0);

  g.requests.forEach((r, idx) => {
    if (!isGroupChildRow(g, r)) {
      items.push({ kind: "main", row: r, index: idx, sortTime: r.startedAt });
      return;
    }
    const sid = r.sessionId || r.id;
    let list = subBuckets.get(sid);
    if (!list) {
      list = [];
      subBuckets.set(sid, list);
      subOrder.push(sid);
    }
    list.push(r);
  });

  const matchedLiveSids = new Set<string>();
  for (const sid of subOrder) {
    const rows = subBuckets.get(sid) ?? [];
    if (rows.length === 0) continue;
    const first = rows[0];
    const subSource = first.source;
    const isCrossSource = subSource !== g.source;
    const liveSub = liveSubBySid.get(sid) ?? null;
    if (liveSub) matchedLiveSids.add(sid);

    const roleName =
      shortAgentName(first.delegationRole) ??
      shortAgentName(first.agent) ??
      (liveSub ? shortAgentName(liveSub.agent) : null);
    const cleanedTitle =
      cleanSubtaskTitle(first.delegationLabel, roleName) ??
      cleanSubtaskTitle(first.title, roleName) ??
      null;
    const firstAction = buildChildAction(first, true, first.status === "running").primary;
    const title =
      cleanedTitle ??
      (roleName ? firstAction : isCrossSource ? `${sourceLabel(subSource)} 协作任务` : firstAction);

    items.push({
      kind: "subtask",
      key: `${g.sessionId}::${sid}`,
      sessionId: sid,
      source: subSource,
      isCrossSource,
      roleName,
      title,
      rows,
      stats: groupStats(rows),
      toolErrors: toolErrSum(rows),
      sortTime: first.startedAt,
      liveSub,
      workerOutcome: workerBySid?.get(sid) ?? null,
    });
  }

  // 尚未有落库行的纯运行中子智能体（非 grace）
  for (const sub of liveInfo?.subagents ?? []) {
    if (sub.phase === "grace" || matchedLiveSids.has(sub.sessionId)) continue;
    const subSource = sub.source ?? g.source;
    const isCrossSource = subSource !== g.source;
    const roleName = shortAgentName(sub.agent) ?? subagentDisplayName(sub);
    const liveAction =
      sub.phase === "tool"
        ? sub.toolName
          ? `正在执行 ${sub.toolName}…`
          : "正在执行工具…"
        : sub.phase === "generating"
          ? "子智能体流式生成中…"
          : "等待模型首字输出…";
    items.push({
      kind: "subtask",
      key: `${g.sessionId}::${sub.sessionId}`,
      sessionId: sub.sessionId,
      source: subSource,
      isCrossSource,
      roleName,
      title: liveAction,
      rows: [],
      stats: groupStats([]),
      toolErrors: 0,
      sortTime: Math.max(0, nowMs - sub.elapsedMs),
      liveSub: sub,
      workerOutcome: workerBySid?.get(sub.sessionId) ?? null,
    });
  }

  items.sort((a, b) => a.sortTime - b.sortTime);
  return items;
}

function SummaryStat({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex min-w-0 items-baseline gap-1.5">
      <span className="text-[10px] tracking-[0.06em] text-muted-foreground">{label}</span>
      <span className="truncate text-[15px] font-semibold tabular-nums">{value}</span>
    </div>
  );
}

export function RequestLog({
  range,
  source,
  dataScope,
  refreshSec = 30,
  visible = true,
  prefsReady = true,
  showTime = true,
  dashboardLiveSummary = null,
  dashboardLiveSource = null,
  dashboardLiveScope = null,
  drillFilter = null,
  onUpdateDrillFilter,
  onClearDrillFilter,
  onSwitchSource,
  onSwitchToAllCollab,
}: {
  range: Range;
  source: SourceFilter;
  dataScope: DataScope;
  refreshSec?: number;
  visible?: boolean;
  prefsReady?: boolean;
  /** 是否显示「时间」列（设置 → 请求日志 → 在请求日志中显示时间） */
  showTime?: boolean;
  dashboardLiveSummary?: LiveSessionsSummary | null;
  /** 顶部运行态心跳当前对应的数据源；相同则直接复用，避免重复轮询 */
  dashboardLiveSource?: SourceFilter | null;
  /** 顶部运行态心跳对应的数据范围；与当前 dataScope 一致时才复用，避免跨 scope 误用旧快照 */
  dashboardLiveScope?: DataScope | null;
  drillFilter?: RequestLogDrillFilter | null;
  onUpdateDrillFilter?: (next: RequestLogDrillFilter | null) => void;
  onClearDrillFilter?: () => void;
  /** 切换侧栏全局数据源（从外部调用单源切回全部/其他源页签时使用） */
  onSwitchSource?: (source: SourceFilter) => void;
  /** 从单源视图点击「由 <Source> 派发」或「↗ N <Source>」切回「全部」并直达展开协作根对话 */
  onSwitchToAllCollab?: (sessionId: string) => void;
}) {
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [expandedSubtasks, setExpandedSubtasks] = useState<Set<string>>(new Set());
  const [expandedBursts, setExpandedBursts] = useState<Set<string>>(new Set());
  const [searchInput, setSearchInput] = useState("");
  const [statusTab, setStatusTab] = useState<RequestLogTab>("all");
  const [othersClient, setOthersClient] = useState<string | null>(null);
  const [othersErrorsOnly, setOthersErrorsOnly] = useState(false);
  const debouncedSearch = useDebouncedValue(searchInput.trim(), 220);

  // M2 脉冲刻度带触发器：仅在刷新捕获到新外部调用落账时递增（初始加载/切范围不误触）
  const [globalPulseSeq, setGlobalPulseSeq] = useState(0);
  const [clientPulseSeqs, setClientPulseSeqs] = useState<Record<string, number>>({});
  const othersPulseBaselineRef = useRef<{
    rangeSig: string;
    totalCalls: number;
    lastCallAt: number;
    running: number;
    clients: Record<string, { calls: number; lastCallAt: number }>;
  } | null>(null);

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

  const updateDrill = useCallback(
    (patch: Partial<RequestLogDrillFilter>) => {
      if (!drillFilter) return;
      const next = normalizeDrillFilter({ ...drillFilter, ...patch });
      if (onUpdateDrillFilter) onUpdateDrillFilter(next);
      else if (!next) onClearDrillFilter?.();
    },
    [drillFilter, onUpdateDrillFilter, onClearDrillFilter],
  );

  // 响应来自总览/明细/命令面板的新下钻筛选（仅 drillSeq 变化视为新跳转；移除单个芯片保留用户搜索）
  const prevDrillSeqRef = useRef<number | null>(null);
  useEffect(() => {
    if (!drillFilter) {
      prevDrillSeqRef.current = null;
      return;
    }
    const seq = drillFilter.drillSeq ?? -1;
    if (prevDrillSeqRef.current === seq) return;
    prevDrillSeqRef.current = seq;

    if (
      drillFilter.sourceOverride === "others" ||
      (drillFilter.project && OTHERS_CLIENT_PROJECTS.has(drillFilter.project))
    ) {
      setStatusTab("others");
      if (drillFilter.project && OTHERS_CLIENT_PROJECTS.has(drillFilter.project)) {
        setOthersClient(drillFilter.project);
      } else {
        setOthersClient(null);
      }
      setOthersErrorsOnly(drillFilter.status === "error");
    } else if (drillFilter.status === "running") {
      setStatusTab("running");
    } else {
      setStatusTab("all");
    }
    if (drillFilter.search != null) {
      setSearchInput(drillFilter.search);
    } else {
      setSearchInput("");
    }
    if (drillFilter.sessionId) {
      setExpanded(new Set([drillFilter.sessionId]));
    }
  }, [drillFilter]);

  // 若用户在请求日志页主动修改侧栏全局时间范围或数据源，则自动取消对应的局部覆写（避免侧栏看似失效）
  const globalRangeSig = `${range.from ?? ""}:${range.to ?? ""}:${range.lastHours ?? ""}`;
  const prevGlobalRangeSigRef = useRef(globalRangeSig);
  useEffect(() => {
    if (prevGlobalRangeSigRef.current === globalRangeSig) return;
    prevGlobalRangeSigRef.current = globalRangeSig;
    if (drillFilter?.timeRange) {
      updateDrill({ timeRange: undefined });
    }
  }, [globalRangeSig, drillFilter?.timeRange, updateDrill]);

  const prevGlobalSourceRef = useRef(source);
  useEffect(() => {
    if (prevGlobalSourceRef.current === source) return;
    prevGlobalSourceRef.current = source;
    if (drillFilter?.sourceOverride) {
      updateDrill({ sourceOverride: undefined });
    }
  }, [source, drillFilter?.sourceOverride, updateDrill]);

  const effectiveRange: Range = useMemo(() => {
    if (drillFilter?.timeRange) {
      return { from: drillFilter.timeRange.from, to: drillFilter.timeRange.to };
    }
    // 「运行中」页签代表此刻全局正在运行的对话，不受侧栏历史截止日期（如昨天/跨零点自定义范围）截断
    if (statusTab === "running") {
      return {};
    }
    return range;
  }, [drillFilter?.timeRange, statusTab, range]);
  // 移除「项目：外部调用方」下钻芯片时同步清除对应的应用芯片选中态
  const prevDrillProjectRef = useRef<string | undefined>(drillFilter?.project);
  useEffect(() => {
    const prev = prevDrillProjectRef.current;
    prevDrillProjectRef.current = drillFilter?.project;
    if (prev && OTHERS_CLIENT_PROJECTS.has(prev) && !drillFilter?.project) {
      setOthersClient(null);
    }
  }, [drillFilter?.project]);

  const effectiveSource: SourceFilter = drillFilter?.sourceOverride ?? source;
  const isOthersSource = effectiveSource === "others";
  const supportsOthersTab = effectiveSource === "all" || isOthersSource;
  const isOthersView = isOthersSource || (effectiveSource === "all" && statusTab === "others");
  // 分段开关当前高亮值：外部调用单源与「全部」下的外部调用页签统一落在 "others" 上
  const activeSegmentTab: RequestLogTab = isOthersView ? "others" : statusTab;

  // 切换到其他单源（如 Claude / Codex）时自动退出「外部调用」页签
  useEffect(() => {
    if (effectiveSource !== "all" && effectiveSource !== "others" && statusTab === "others") {
      setStatusTab("all");
    }
  }, [effectiveSource, statusTab]);

  // 切换页签：外部调用单源下点「全部 / 运行中」时，切回「全部来源」并选中对应页签
  const handleSegmentChange = (next: RequestLogTab) => {
    if (next === "others") {
      if (isOthersSource) return;
      if (source === "all" && drillFilter?.sourceOverride && onUpdateDrillFilter) {
        updateDrill({ sourceOverride: undefined });
      } else if (source !== "all" && onSwitchSource) {
        onSwitchSource("all");
      }
      setStatusTab("others");
      return;
    }
    setStatusTab(next);
    if (isOthersSource) {
      onSwitchSource?.("all");
      // 清除下钻覆写（如有），保证切回的是干净的全部来源视图
      if (drillFilter?.sourceOverride && onUpdateDrillFilter) {
        updateDrill({ sourceOverride: undefined });
      }
    }
  };

  // 外部调用波次查询范围：不受「运行中」无截止范围影响，始终跟随局部下钻时间或全局时间范围
  const othersRange: Range = useMemo(() => {
    if (drillFilter?.timeRange) {
      return { from: drillFilter.timeRange.from, to: drillFilter.timeRange.to };
    }
    return range;
  }, [drillFilter?.timeRange, range]);
  const othersRangeSig = `${dataScope}:${othersRange.from ?? ""}:${othersRange.to ?? ""}:${othersRange.lastHours ?? ""}`;

  const filters = useMemo<RequestLogFilters>(() => {
    const f: RequestLogFilters = {};
    if (statusTab === "running") f.status = "running";
    else if (drillFilter?.status && drillFilter.status !== "all" && drillFilter.status !== "completed") {
      f.status = drillFilter.status;
    }
    if (debouncedSearch) f.search = debouncedSearch;
    if (drillFilter?.models && drillFilter.models.length > 0) {
      f.models = drillFilter.models;
    } else if (drillFilter?.model) {
      f.model = drillFilter.model;
    }
    if (drillFilter?.providers && drillFilter.providers.length > 0) {
      f.providers = drillFilter.providers;
    }
    if (drillFilter?.project) f.project = drillFilter.project;
    if (drillFilter?.sessionId) f.sessionId = drillFilter.sessionId;
    if (drillFilter?.collabOnly) f.collabOnly = true;
    return f;
  }, [
    statusTab,
    debouncedSearch,
    drillFilter?.status,
    drillFilter?.models,
    drillFilter?.model,
    drillFilter?.providers,
    drillFilter?.project,
    drillFilter?.sessionId,
    drillFilter?.collabOnly,
  ]);

  // 列头排序：「对话」列 = 默认排序（运行中的对话在上、越早开始运行越靠上；未运行的按最后更新时间倒序），
  // 点「对话」总是回到默认；点其他列名切换为该列倒序 → 正序 → 回到默认。排序在后端对全量会话计算，分页后依然准确。
  const [sort, setSort] = useState<{ key: RequestLogSortKey | null; dir: "asc" | "desc" }>({
    key: null,
    dir: "desc",
  });
  const toggleSort = useCallback((key: RequestLogSortKey) => {
    if (key === "updated") {
      setSort({ key: null, dir: "desc" });
      return;
    }
    setSort((cur) =>
      cur.key !== key
        ? { key, dir: "desc" }
        : cur.dir === "desc"
          ? { key, dir: "asc" }
          : { key: null, dir: "desc" },
    );
  }, []);
  const apiFilters = useMemo<RequestLogFilters>(
    () => (sort.key ? { ...filters, sort: sort.key, sortDir: sort.dir } : filters),
    [filters, sort],
  );
  const sortKey = sort.key ? `${sort.key}:${sort.dir}` : "default";

  const filterKey = JSON.stringify(filters);
  const scopeKey = `${dataScope}:${effectiveSource}:${effectiveRange.from ?? ""}:${effectiveRange.to ?? ""}:${effectiveRange.lastHours ?? ""}:${filterKey}`;

  // 切换范围/数据源/筛选时重置展开状态与增量基线（防止切筛选触发假增量飞入）
  useEffect(() => {
    setExpanded(drillFilter?.sessionId ? new Set([drillFilter.sessionId]) : new Set());
    setExpandedSubtasks(new Set());
    setExpandedBursts(new Set());
    prevTotalsRef.current = new Map();
    baselineReadyRef.current = false;
    setFlyingDeltas({});
  }, [
    dataScope,
    effectiveRange.from,
    effectiveRange.to,
    effectiveRange.lastHours,
    effectiveSource,
    filterKey,
    drillFilter?.sessionId,
    isOthersView,
    othersClient,
    othersErrorsOnly,
  ]);

  // 1) 主列表查询：严格跟随顶栏 refreshSec 自动刷新（托盘隐藏时停止，零后台消耗）
  const query = useInfiniteQuery({
    queryKey: [
      "dashboard",
      "requests",
      effectiveSource,
      dataScope,
      effectiveRange.from ?? null,
      effectiveRange.to ?? null,
      effectiveRange.lastHours ?? null,
      filterKey,
      sortKey,
    ],
    initialPageParam: 1,
    queryFn: ({ pageParam }) =>
      api.requests(effectiveRange, pageParam, PAGE_SIZE, effectiveSource, apiFilters, dataScope),
    getNextPageParam: (lastPage) =>
      lastPage.page * lastPage.pageSize < lastPage.total ? lastPage.page + 1 : undefined,
    placeholderData: keepPreviousData,
    enabled: visible && prefsReady && !isOthersView,
    refetchInterval: visible && prefsReady && !isOthersView ? refreshSec * 1000 : false,
    // 副屏可见但未聚焦时也保持刷新（与总览一致）；隐藏到托盘时由 visible 停掉
    refetchIntervalInBackground: true,
  });

  // 2) 轻量实时运行态心跳：顶部已按当前源做 2 秒/5 秒自适应轮询时直接复用；
  //    仅当局部下钻切到别的源（sourceOverride）时才补一条本页自己的 5 秒心跳。
  const sameLiveSource =
    dashboardLiveSource != null &&
    effectiveSource === dashboardLiveSource &&
    dashboardLiveScope === dataScope;
  const localLiveEnabled =
    visible && prefsReady && effectiveSource !== "others" && !sameLiveSource;
  const liveQuery = useQuery({
    queryKey: ["dashboard", "liveSessions", effectiveSource, dataScope],
    queryFn: () => api.liveSessions(effectiveSource, dataScope),
    enabled: localLiveEnabled,
    refetchInterval: localLiveEnabled ? Math.min(refreshSec, 5) * 1000 : false,
    refetchIntervalInBackground: true,
  });

  // 全视图统一的「并发子智能体」胶囊：单源父视图下补拉全源轻量实时会话快照，
  // 仅用于 ⑂ 胶囊数量与悬停卡跨源联动显示；行内 Token/速度账本仍读原 liveSummary，不受影响。
  const isSingleSourceScope = effectiveSource !== "all" && effectiveSource !== "others";
  const subagentLiveAllQuery = useQuery({
    queryKey: ["dashboard", "liveSessions", "all", dataScope],
    queryFn: () => api.liveSessions("all", dataScope),
    enabled: visible && prefsReady && isSingleSourceScope,
    refetchInterval:
      visible && prefsReady && isSingleSourceScope ? Math.min(refreshSec, 5) * 1000 : false,
    refetchIntervalInBackground: true,
  });

  // 3) Others 5 秒轻量心跳（<0.5ms）：驱动左侧 M2 脉冲胶囊，并在外部调用页签检测到新落账时即刻补拉列表
  const othersSummaryQuery = useQuery({
    queryKey: [
      "dashboard",
      "othersSummary",
      dataScope,
      othersRange.from ?? null,
      othersRange.to ?? null,
      othersRange.lastHours ?? null,
    ],
    queryFn: () => api.othersSummary(othersRange, dataScope),
    enabled: visible && prefsReady && supportsOthersTab,
    refetchInterval:
      visible && prefsReady && supportsOthersTab
        ? Math.min(refreshSec, 5) * 1000
        : false,
    refetchIntervalInBackground: true,
  });

  // 4) Others 同表页签（方案 03）：自然波次、智能助手与 Benchmark 会话分页流
  const othersFilters = useMemo<OthersBurstFilters>(() => {
    const f: OthersBurstFilters = {};
    if (othersClient) f.client = othersClient;
    if (othersErrorsOnly) f.errorsOnly = true;
    if (debouncedSearch) f.search = debouncedSearch;
    if (drillFilter?.models && drillFilter.models.length > 0) f.models = drillFilter.models;
    else if (drillFilter?.model) f.model = drillFilter.model;
    if (drillFilter?.providers && drillFilter.providers.length > 0) f.providers = drillFilter.providers;
    if (sort.key) {
      f.sort = sort.key;
      f.sortDir = sort.dir;
    }
    return f;
  }, [
    othersClient,
    othersErrorsOnly,
    debouncedSearch,
    drillFilter?.models,
    drillFilter?.model,
    drillFilter?.providers,
    sort.key,
    sort.dir,
  ]);
  const othersFilterKey = JSON.stringify(othersFilters);

  const othersBurstsQuery = useInfiniteQuery({
    queryKey: [
      "dashboard",
      "othersBursts",
      dataScope,
      othersRange.from ?? null,
      othersRange.to ?? null,
      othersRange.lastHours ?? null,
      othersFilterKey,
    ],
    initialPageParam: 1,
    queryFn: ({ pageParam }) =>
      api.othersBursts(othersRange, pageParam, OTHERS_PAGE_SIZE, othersFilters, dataScope),
    getNextPageParam: (lastPage) =>
      lastPage.page * lastPage.pageSize < lastPage.total ? lastPage.page + 1 : undefined,
    placeholderData: keepPreviousData,
    enabled: visible && prefsReady && isOthersView,
    refetchInterval: visible && prefsReady && isOthersView ? refreshSec * 1000 : false,
    refetchIntervalInBackground: true,
  });

  const othersFirstPage = othersBurstsQuery.data?.pages[0];
  const othersBursts: OthersBurst[] = useMemo(() => {
    const pages = othersBurstsQuery.data?.pages ?? [];
    const seen = new Set<string>();
    const out: OthersBurst[] = [];
    for (const p of pages) {
      for (const b of p.bursts) {
        if (seen.has(b.id)) continue;
        seen.add(b.id);
        out.push(b);
      }
    }
    return out;
  }, [othersBurstsQuery.data]);

  const othersTotalCalls =
    othersSummaryQuery.data?.totalCalls ?? othersFirstPage?.totalCalls ?? 0;
  const othersTotalErrors =
    othersSummaryQuery.data?.totalErrors ?? othersFirstPage?.totalErrors ?? 0;
  const othersTotalBursts = othersFirstPage?.total ?? 0;
  // 全局最新外部调用（每 5 秒轻心跳同步，与 ticks60m 一致）
  const othersLastCallAt =
    othersSummaryQuery.data?.lastCallAt ?? othersFirstPage?.lastCallAt ?? null;
  const othersLastClient =
    othersSummaryQuery.data?.lastClient ?? othersFirstPage?.lastClient ?? null;
  const othersTicks60m = useMemo(
    () => othersSummaryQuery.data?.ticks60m ?? othersFirstPage?.ticks60m ?? [],
    [othersSummaryQuery.data?.ticks60m, othersFirstPage?.ticks60m],
  );
  const othersRecent60m = useMemo(
    () => othersTicks60m.reduce((s, n) => s + n, 0),
    [othersTicks60m],
  );
  const othersClients = useMemo(
    () => othersFirstPage?.clients ?? [],
    [othersFirstPage?.clients],
  );
  const hasOthersNarrowFilter =
    Boolean(othersClient) ||
    othersErrorsOnly ||
    Boolean(debouncedSearch) ||
    Boolean(drillFilter?.models?.length) ||
    Boolean(drillFilter?.model) ||
    Boolean(drillFilter?.providers?.length);
  const othersRunning = hasOthersNarrowFilter
    ? (othersFirstPage?.running ?? 0)
    : (othersSummaryQuery.data?.running ??
      othersFirstPage?.running ??
      othersClients.reduce((sum, c) => sum + (c.running ?? 0), 0));
  const othersClientTicksHint: OthersClientTicks[] = useMemo(() => {
    if (othersSummaryQuery.data?.clientTicks60m && othersSummaryQuery.data.clientTicks60m.length > 0) {
      return othersSummaryQuery.data.clientTicks60m;
    }
    return othersClients.map((c) => ({
      client: c.client,
      calls60m: c.ticks60m.reduce((s, n) => s + n, 0),
      ticks60m: c.ticks60m,
    }));
  }, [othersSummaryQuery.data?.clientTicks60m, othersClients]);

  const refetchOthersBursts = othersBurstsQuery.refetch;
  const othersBurstsFetchingRef = useRef(false);
  othersBurstsFetchingRef.current = othersBurstsQuery.isFetching;

  // 监测真实新外部调用到达（5 秒轻心跳）→ 触发 M2 弹簧弹起与胶囊单次脉冲，若正在外部调用页签则立刻静默刷新列表
  const othersDataStamp = Math.max(
    othersSummaryQuery.dataUpdatedAt,
    othersBurstsQuery.dataUpdatedAt,
  );
  useEffect(() => {
    if (!othersDataStamp) return;
    const lastTs = othersLastCallAt ?? 0;
    const runningNow = othersRunning;
    const nextClients: Record<string, { calls: number; lastCallAt: number }> = {};
    for (const c of othersClients) {
      nextClients[c.client] = { calls: c.calls, lastCallAt: c.lastCallAt ?? 0 };
    }
    const prev = othersPulseBaselineRef.current;
    if (!prev || prev.rangeSig !== othersRangeSig) {
      othersPulseBaselineRef.current = {
        rangeSig: othersRangeSig,
        totalCalls: othersTotalCalls,
        lastCallAt: lastTs,
        running: runningNow,
        clients: nextClients,
      };
      return;
    }
    const hasNewGlobal = lastTs > prev.lastCallAt || othersTotalCalls > prev.totalCalls;
    const runningChanged = runningNow !== prev.running;
    if (hasNewGlobal) {
      setGlobalPulseSeq((n) => n + 1);
      if (othersLastClient) {
        setClientPulseSeqs((cur) => ({
          ...cur,
          [othersLastClient]: (cur[othersLastClient] ?? 0) + 1,
        }));
      }
    }
    if ((hasNewGlobal || runningChanged) && isOthersView && !othersBurstsFetchingRef.current) {
      void refetchOthersBursts();
    }
    const bumpedClients: string[] = [];
    for (const [cli, cur] of Object.entries(nextClients)) {
      const old = prev.clients[cli];
      if (old && (cur.lastCallAt > old.lastCallAt || cur.calls > old.calls)) {
        bumpedClients.push(cli);
      }
    }
    if (bumpedClients.length > 0) {
      setClientPulseSeqs((cur) => {
        const next = { ...cur };
        for (const cli of bumpedClients) next[cli] = (next[cli] ?? 0) + 1;
        return next;
      });
    }
    othersPulseBaselineRef.current = {
      rangeSig: othersRangeSig,
      totalCalls: othersTotalCalls,
      lastCallAt: lastTs,
      running: runningNow,
      clients: Object.keys(nextClients).length > 0 ? nextClients : prev.clients,
    };
  }, [
    othersDataStamp,
    othersRangeSig,
    othersTotalCalls,
    othersLastCallAt,
    othersLastClient,
    othersRunning,
    othersClients,
    isOthersView,
    refetchOthersBursts,
  ]);

  const liveSummary =
    (sameLiveSource ? dashboardLiveSummary : null) ??
    liveQuery.data ??
    query.data?.pages[0]?.liveSummary ??
    (sameLiveSource ? dashboardLiveSummary : null) ??
    null;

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

  // 「并发子智能体」胶囊专用实时映射：单源视图下优先取全源快照里已跨源归并到父根的状态（含 DSH 子智能体），
  // 全源首帧未返回前回退当前源实时状态，避免胶囊闪烁。
  const subagentLiveByRoot = useMemo(() => {
    if (!isSingleSourceScope) return liveByRoot;
    const map = new Map(liveByRoot);
    for (const s of subagentLiveAllQuery.data?.sessions ?? []) {
      map.set(s.rootSessionId, s);
    }
    return map;
  }, [isSingleSourceScope, liveByRoot, subagentLiveAllQuery.data]);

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

  // 检测刷新前后各会话/子行/外部波次的 Token 增量 → 发射「+Δtoken 向左飞入」+ 触发密码锁滚轮延迟落位
  useEffect(() => {
    const nextTotals = new Map<string, number>();
    const newlyIncreased: { key: string; delta: number; color: string }[] = [];

    if (isOthersView) {
      if (!othersBurstsQuery.data || othersBursts.length === 0) return;
      for (const b of othersBursts) {
        const bKey = `ob:${b.id}`;
        const bTok = b.inputTokens + b.outputTokens;
        nextTotals.set(bKey, bTok);
        const prevB = prevTotalsRef.current.get(bKey);
        if (baselineReadyRef.current && prevB != null && bTok > prevB) {
          newlyIncreased.push({ key: bKey, delta: bTok - prevB, color: othersClientColor(b.client) });
        }
      }
    } else {
      if (!query.data || groups.length === 0) return;
      for (const g of groups) {
        const gKey = `g:${g.sessionId}`;
        const gTok = g.requests.reduce((sum, r) => sum + r.inputTokens + r.outputTokens, 0);
        nextTotals.set(gKey, gTok);
        const prevG = prevTotalsRef.current.get(gKey);
        if (baselineReadyRef.current && prevG != null && gTok > prevG) {
          newlyIncreased.push({ key: gKey, delta: gTok - prevG, color: sourceColorVar(g.source) });
        }
        if (expanded.has(g.sessionId)) {
          const subSums = new Map<string, { tokens: number; source: string }>();
          for (const r of g.requests) {
            const rKey = `r:${r.id}`;
            const rTok = r.inputTokens + r.outputTokens;
            nextTotals.set(rKey, rTok);
            const prevR = prevTotalsRef.current.get(rKey);
            if (baselineReadyRef.current && prevR != null && rTok > prevR) {
              newlyIncreased.push({ key: rKey, delta: rTok - prevR, color: sourceColorVar(r.source) });
            }
            if (isGroupChildRow(g, r)) {
              const subKey = `sub:${g.sessionId}::${r.sessionId || r.id}`;
              const cur = subSums.get(subKey) ?? { tokens: 0, source: r.source };
              cur.tokens += rTok;
              subSums.set(subKey, cur);
            }
          }
          for (const [subKey, info] of subSums.entries()) {
            nextTotals.set(subKey, info.tokens);
            const prevSub = prevTotalsRef.current.get(subKey);
            if (baselineReadyRef.current && prevSub != null && info.tokens > prevSub) {
              newlyIncreased.push({
                key: subKey,
                delta: info.tokens - prevSub,
                color: sourceColorVar(info.source),
              });
            }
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
  }, [
    isOthersView,
    query.dataUpdatedAt,
    query.data,
    groups,
    expanded,
    othersBurstsQuery.dataUpdatedAt,
    othersBurstsQuery.data,
    othersBursts,
  ]);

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

  const activeQuery = isOthersView ? othersBurstsQuery : query;
  const loading = activeQuery.isPending || activeQuery.isFetchingNextPage;
  const hasMore = Boolean(activeQuery.hasNextPage);
  const activeHasNextPage = Boolean(activeQuery.hasNextPage);
  const activeFetchingNextPage = activeQuery.isFetchingNextPage;
  const fetchNextActivePage = activeQuery.fetchNextPage;
  const error = activeQuery.error ? String(activeQuery.error) : null;
  const loadedCount = isOthersView ? othersBursts.length : groups.length;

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

  // 滚动到底自动加载下一页（主对话与外部调用波次共用同一哨兵）
  useEffect(() => {
    const el = sentinelRef.current;
    if (!el || !hasMore || activeFetchingNextPage) return;
    const io = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting) && activeHasNextPage && !activeFetchingNextPage) {
          void fetchNextActivePage();
        }
      },
      { rootMargin: "400px" },
    );
    io.observe(el);
    return () => io.disconnect();
  }, [hasMore, activeFetchingNextPage, activeHasNextPage, fetchNextActivePage, loadedCount]);

  const toggleGroup = (sessionId: string) =>
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(sessionId)) next.delete(sessionId);
      else next.add(sessionId);
      return next;
    });

  const toggleSubtask = (subtaskKey: string) =>
    setExpandedSubtasks((prev) => {
      const next = new Set(prev);
      if (next.has(subtaskKey)) next.delete(subtaskKey);
      else next.add(subtaskKey);
      return next;
    });

  const toggleBurst = (burstId: string) =>
    setExpandedBursts((prev) => {
      const next = new Set(prev);
      if (next.has(burstId)) next.delete(burstId);
      else next.add(burstId);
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
  const maxBurstTotal = useMemo(
    () => Math.max(1, ...othersBursts.map((b) => b.inputTokens + b.outputTokens)),
    [othersBursts],
  );

  // 按当前已加载可见行动态估算「模型」列实际需求宽度，避免固定 174px 导致右侧大块空白
  const modelNeedPx = useMemo(() => {
    let maxNeed = 0;
    if (isOthersView) {
      for (const b of othersBursts) {
        const distinct = new Map<string, { members: Array<{ modelId: string; tokens: number }> }>();
        for (const m of b.models) {
          const key = normalizeModelKey(m.modelId);
          const cur = distinct.get(key) ?? { members: [] };
          cur.members.push({ modelId: m.modelId, tokens: m.inputTokens + m.outputTokens });
          distinct.set(key, cur);
        }
        let primaryLabel = normalizeModelKey(b.primaryModel);
        let bestTok = -1;
        for (const [key, entry] of distinct) {
          const tot = entry.members.reduce((s, x) => s + x.tokens, 0);
          if (tot > bestTok) {
            bestTok = tot;
            primaryLabel = pickCanonicalModelLabel(key, entry.members);
          }
        }
        const otherCnt = Math.max(0, distinct.size - 1);
        const extra = otherCnt > 0 ? 12 + estimateMono10Width(`+${otherCnt}`) : 0;
        maxNeed = Math.max(maxNeed, estimateModelCellNeed(primaryLabel, extra));
      }
      return maxNeed;
    }

    for (const g of groups) {
      const primary = groupPrimaryModel(g);
      if (primary) {
        const distinct = new Set(g.requests.map((r) => normalizeModelKey(r.modelId)));
        const otherCnt = Math.max(0, distinct.size - 1);
        const extra = otherCnt > 0 ? 12 + estimateMono10Width(`+${otherCnt}`) : 0;
        maxNeed = Math.max(maxNeed, estimateModelCellNeed(primary.modelId, extra));
      }
      if (expanded.has(g.sessionId)) {
        for (const r of g.requests) {
          let metaExtra = 0;
          if (r.status === "running") metaExtra = 36;
          else if (r.status === "error" || r.status === "cancelled" || r.contextExceeded) metaExtra = 28;
          else if ((r.retryCount ?? 0) > 0) metaExtra = 38;
          else if ((r.reasoningTokens ?? 0) > 0 && r.outputTokens > 0) metaExtra = 32;
          maxNeed = Math.max(maxNeed, estimateModelCellNeed(r.modelId, metaExtra));
        }
      }
    }
    return maxNeed;
  }, [isOthersView, othersBursts, groups, expanded]);

  const modelW = useMemo(
    () => resolveDynamicModelWidth(containerW, modelNeedPx),
    [containerW, modelNeedPx],
  );
  const layout = useMemo(
    () => computeRequestColumns(containerW, showTime, modelW),
    [containerW, showTime, modelW],
  );
  const showSourceDot = effectiveSource === "all";
  const nowMs = liveSummary?.sampledAt ?? Date.now();
  const rangeExcludesNow = Boolean(
    statusTab !== "running" && effectiveRange.to != null && effectiveRange.to < nowMs,
  );
  // 主对话表与外部调用页签是两套视图：主表运行态只计原生源，避免把豆包运行中算进主表却无对应行。
  const nativeLiveSessions = (liveSummary?.sessions ?? []).filter((s) => s.source !== "others");
  const activeThreads = nativeLiveSessions.reduce(
    (sum, s) => sum + (s.mainRunning ? 1 : 0) + s.activeSubagents,
    0,
  );
  const activeMain = nativeLiveSessions.reduce((sum, s) => sum + (s.mainRunning ? 1 : 0), 0);
  const activeSubs = nativeLiveSessions.reduce((sum, s) => sum + s.activeSubagents, 0);

  // 多维可独立清除的下钻芯片列表（时间 / 来源 / 模型 / 供应商 / 项目 / 会话 / 状态）
  const drillChips = useMemo(() => {
    if (!drillFilter) return [];
    const chips: Array<{
      key: string;
      text: string;
      title?: string;
      icon?: "time" | "source";
      sourceId?: SourceId;
      onRemove: () => void;
    }> = [];

    if (drillFilter.timeRange) {
      const tr = drillFilter.timeRange;
      chips.push({
        key: "timeRange",
        text: tr.label,
        title: `局部时间段筛选（不影响侧栏全局范围）：${new Date(tr.from).toLocaleString()} ~ ${new Date(tr.to).toLocaleString()}`,
        icon: "time",
        onRemove: () => updateDrill({ timeRange: undefined }),
      });
    }
    if (drillFilter.sourceOverride) {
      const sid = drillFilter.sourceOverride;
      chips.push({
        key: "source",
        text: sourceLabel(sid),
        title: `局部来源筛选（不影响侧栏全局数据源）：${sourceLabel(sid)}`,
        icon: "source",
        sourceId: sid,
        onRemove: () => updateDrill({ sourceOverride: undefined }),
      });
    }
    if (drillFilter.models && drillFilter.models.length > 0) {
      const count = drillFilter.models.length;
      const display =
        drillFilter.modelLabel ??
        (count === 1 ? drillFilter.models[0] : `${drillFilter.models[0]} 等 ${count} 项`);
      chips.push({
        key: "models",
        text: `模型：${display}`,
        title:
          count > 1
            ? `包含 ${count} 个原始模型：\n${drillFilter.models.join("\n")}`
            : `精确模型：${drillFilter.models[0]}`,
        onRemove: () => updateDrill({ models: undefined, model: undefined, modelLabel: undefined }),
      });
    } else if (drillFilter.model) {
      chips.push({
        key: "model",
        text: `模型：${drillFilter.modelLabel ?? drillFilter.model}`,
        title: `模型筛选：${drillFilter.model}`,
        onRemove: () => updateDrill({ model: undefined, modelLabel: undefined }),
      });
    }
    if (drillFilter.providers && drillFilter.providers.length > 0) {
      const count = drillFilter.providers.length;
      const display =
        drillFilter.providerLabel ??
        (count === 1 ? drillFilter.providers[0] : `${count} 个供应商`);
      chips.push({
        key: "providers",
        text: `供应商：${display}`,
        title: count > 1 ? `包含 ${count} 个供应商` : `供应商：${display}`,
        onRemove: () => updateDrill({ providers: undefined, providerLabel: undefined }),
      });
    }
    if (drillFilter.project) {
      chips.push({
        key: "project",
        text: `项目：${drillFilter.projectLabel ?? drillFilter.project}`,
        title: drillFilter.project,
        onRemove: () => updateDrill({ project: undefined, projectLabel: undefined }),
      });
    }
    if (drillFilter.sessionId) {
      chips.push({
        key: "session",
        text: `会话：${drillFilter.sessionId}`,
        title: drillFilter.sessionId,
        onRemove: () => updateDrill({ sessionId: undefined }),
      });
    }
    if (drillFilter.status && drillFilter.status !== "all" && drillFilter.status !== "running") {
      chips.push({
        key: "status",
        text: `状态：${statusLabel(drillFilter.status)}`,
        onRemove: () => updateDrill({ status: undefined }),
      });
    }
    if (drillFilter.collabOnly) {
      chips.push({
        key: "collab",
        text: "多 Agent 协作",
        title: "仅显示参与跨源多 Agent 协作的会话",
        onRemove: () => updateDrill({ collabOnly: undefined }),
      });
    }
    return chips;
  }, [drillFilter, updateDrill]);

  const emptyState = (text: string, icon = false) => (
    <tr>
      <td colSpan={showTime ? 10 : 9} className="px-2 py-14">
        <div className="flex flex-col items-center gap-2 text-[13px] text-muted-foreground">
          {icon && <ScrollText size={18} className="opacity-50" />}
          {text}
        </div>
      </td>
    </tr>
  );

  const firstPageTotals = query.data?.pages[0]?.totals;
  const summaryStats = useMemo(() => {
    if (isOthersView) {
      return {
        requests:
          othersFirstPage?.filteredCalls ??
          othersBursts.reduce((sum, b) => sum + b.calls, 0),
        sessionsLabel: "波次",
        sessions: othersFirstPage?.total ?? othersBursts.length,
        tokens:
          othersFirstPage?.filteredTokens ??
          othersBursts.reduce((sum, b) => sum + b.inputTokens + b.outputTokens, 0),
        errors:
          othersFirstPage?.filteredErrors ??
          othersBursts.reduce((sum, b) => sum + b.errors, 0),
        hintSubtitle: "点击波次行展开调用明细 · 悬停数字或角标查看分布 · 点击列头排序",
      };
    }
    if (firstPageTotals) {
      return {
        requests: firstPageTotals.requests,
        sessionsLabel: "会话",
        sessions: firstPageTotals.sessions,
        tokens: firstPageTotals.tokens,
        errors: firstPageTotals.errors,
        hintSubtitle: "点击对话行展开步骤明细 · 悬停角标或数字查看明细 · 点击列头排序",
      };
    }
    let requests = 0;
    let tokens = 0;
    let errors = 0;
    for (const g of groups) {
      for (const r of g.requests) {
        requests += Math.max(1, r.callCount ?? 1);
        tokens += r.inputTokens + r.outputTokens;
      }
      errors += g.rowErrorCount ?? 0;
    }
    return {
      requests,
      sessionsLabel: "会话",
      sessions: query.data?.pages[0]?.total ?? groups.length,
      tokens,
      errors,
      hintSubtitle: "点击对话行展开步骤明细 · 悬停角标或数字查看明细 · 点击列头排序",
    };
  }, [
    isOthersView,
    othersFirstPage,
    othersBursts,
    firstPageTotals,
    groups,
    query.data?.pages,
  ]);

  const titleNode = (
    <span className="inline-flex min-w-0 items-center gap-2 whitespace-nowrap">
      <span className="shrink-0">请求日志</span>
      {!isOthersView && activeThreads > 0 && (
        <Hint
          className="w-[230px]"
          openDelay={180}
          content={
            <HintText title="运行中对话">
              {rangeExcludesNow
                ? "当前时间范围已截止于历史日期，点击切换「运行中」即可查看此刻全部活跃对话（含主对话与子智能体）。"
                : "点击切换仅看运行中对话（含主对话与并发子智能体）。"}
            </HintText>
          }
        >
          <button
            type="button"
            onClick={() => setStatusTab((prev) => (prev === "running" ? "all" : "running"))}
            className={cn(
              "inline-flex shrink-0 items-center gap-1.5 rounded-full px-2.5 py-0.5 text-[11px] font-medium transition-colors",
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
            {containerW >= 740 && (
              <span className="font-normal opacity-80 tabular-nums">
                · {activeMain} 主 / {activeSubs} 子
              </span>
            )}
          </button>
        </Hint>
      )}
      {isOthersView && othersRunning > 0 && (
        <span
          className="inline-flex shrink-0 items-center gap-1.5 rounded-full bg-clay/14 px-2.5 py-0.5 text-[11px] font-medium text-clay"
          title="外部调用页签中正在运行的调用"
        >
          <StatusDot kind="running" />
          <span className="tabular-nums">{othersRunning} 个运行中</span>
        </span>
      )}
      {supportsOthersTab && othersRecent60m > 0 && (
        <OthersPulsePill
          ticks={othersTicks60m}
          totalCallsInRange={othersTotalCalls}
          lastCallAt={othersLastCallAt}
          lastClient={othersLastClient}
          clients={othersClientTicksHint}
          nowMs={nowMs}
          pulseSeq={globalPulseSeq}
          active={isOthersView}
          compact={containerW < 720}
          onClick={() => handleSegmentChange(isOthersView ? "all" : "others")}
        />
      )}
    </span>
  );

  const segmentedOptions = ALL_STATUS_TABS;
  const scopeEmptyLabel =
    dataScope === "benchmark" ? " benchmark " : dataScope === "native" ? "原生" : null;
  const emptyMessage = isOthersView
    ? othersClient || othersErrorsOnly || searchInput || drillChips.length > 0
      ? scopeEmptyLabel
        ? `没有匹配当前筛选条件的${scopeEmptyLabel}外部调用波次`
        : "没有匹配当前筛选条件的外部调用波次"
      : scopeEmptyLabel
        ? `该时间范围内没有${scopeEmptyLabel}外部调用`
        : "该时间范围内没有外部调用"
    : statusTab === "running"
      ? scopeEmptyLabel
        ? `当前没有正在运行的${scopeEmptyLabel}对话`
        : "当前没有正在运行的对话"
      : searchInput || drillChips.length > 0
        ? scopeEmptyLabel
          ? `没有匹配当前筛选条件的${scopeEmptyLabel}会话`
          : "没有匹配当前筛选条件的会话"
        : scopeEmptyLabel
          ? `该时间范围内没有${scopeEmptyLabel}调用`
          : "该时间范围内没有数据";

  const headerActions = (
    <div
      className={cn(
        "flex items-center gap-2",
        drillChips.length > 0 ? "flex-wrap justify-end" : "shrink-0 flex-nowrap",
      )}
    >
      {drillChips.length > 0 && (
        <div className="flex flex-wrap items-center gap-1.5" data-drill-chips="">
          {drillChips.map((chip) => (
            <span
              key={chip.key}
              data-drill-chip={chip.key}
              title={chip.title}
              className="inline-flex h-7 items-center gap-1.5 rounded-full border border-clay/30 bg-clay/10 px-2.5 text-[11px] text-clay"
            >
              {chip.icon === "time" && <CalendarClock size={11} className="shrink-0 opacity-85" />}
              {chip.icon === "source" && chip.sourceId && (
                <SourceDot
                  source={chip.sourceId}
                  active
                  shape={chip.sourceId === "others" ? "ring" : "dot"}
                  showTitle={false}
                  className="shrink-0"
                />
              )}
              <span className="max-w-[180px] truncate">{chip.text}</span>
              <button
                type="button"
                onClick={chip.onRemove}
                className="inline-flex size-4 items-center justify-center rounded-full hover:bg-clay/20"
                aria-label={`移除${chip.text}筛选`}
              >
                <X size={10} />
              </button>
            </span>
          ))}
          {drillChips.length > 1 && onClearDrillFilter && (
            <button
              type="button"
              onClick={onClearDrillFilter}
              className="h-7 rounded-full px-2 text-[11px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
            >
              清空
            </button>
          )}
        </div>
      )}
      <SearchInput
        value={searchInput}
        onChange={setSearchInput}
        placeholder={isOthersView ? "搜索波次 / 模型…" : "搜索对话 / 模型…"}
        className="w-[156px]"
        clearLabel="清空搜索"
      />
      <Segmented value={activeSegmentTab} options={segmentedOptions} onChange={handleSegmentChange} />
    </div>
  );

  return (
    <Panel title={titleNode} actions={headerActions}>
      <div className="flex flex-wrap items-baseline gap-x-6 gap-y-2 px-1 pb-3">
        <SummaryStat label="请求" value={fmtNumber(summaryStats.requests)} />
        <SummaryStat label={summaryStats.sessionsLabel} value={fmtNumber(summaryStats.sessions)} />
        <SummaryStat label="Tokens" value={fmtTokens(summaryStats.tokens)} />
        <SummaryStat label="错误" value={fmtNumber(summaryStats.errors)} />
        <span className="ml-auto hidden text-[11px] text-muted-foreground md:inline">
          {summaryStats.hintSubtitle}
        </span>
      </div>
      {isOthersView && (
        <OthersFilterStrip
          clients={othersClients}
          totalCalls={othersTotalCalls}
          totalErrors={othersTotalErrors}
          runningCount={othersRunning}
          totalBursts={othersTotalBursts}
          lastCallAt={othersLastCallAt}
          nowMs={nowMs}
          selectedClient={othersClient}
          errorsOnly={othersErrorsOnly}
          clientPulseSeqs={clientPulseSeqs}
          onSelectClient={setOthersClient}
          onToggleErrors={() => setOthersErrorsOnly((v) => !v)}
        />
      )}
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
              <SortableTh
                col="updated"
                activeCol={sort.key ?? "updated"}
                dir="desc"
                onSort={toggleSort}
                align="left"
                hint={
                  <HintText title="默认排序">
                    {isOthersView
                      ? "按波次/会话最后结束时间从新到旧排列；点击其他列名可按该列排序，点「外部调用波次」回到默认排序。"
                      : "正在运行的对话在最上面，越早开始运行的越靠上；未在运行的对话按最后更新时间从新到旧排列。点击其他列名可按该列排序，点「对话」回到默认排序。"}
                  </HintText>
                }
              >
                {isOthersView ? "外部调用波次" : "对话"}
              </SortableTh>
              {showTime && (
                <SortableTh col="started" activeCol={sort.key ?? ("" as RequestLogSortKey)} dir={sort.dir} onSort={toggleSort} align="left">
                  时间
                </SortableTh>
              )}
              <th className={cn(TH_BASE, "text-left")}>模型</th>
              <SortableTh
                col="ttft"
                activeCol={sort.key ?? ("" as RequestLogSortKey)}
                dir={sort.dir}
                onSort={toggleSort}
                align="center"
                hint={
                  <HintText title="首字延迟 (TTFT)">
                    会话行显示平均首字等待，子行显示该步首字等待；悬停任意「首字」或「速度」单元可看完整总耗时与解码瀑布。
                  </HintText>
                }
              >
                首字
              </SortableTh>
              <SortableTh col="hit" activeCol={sort.key ?? ("" as RequestLogSortKey)} dir={sort.dir} onSort={toggleSort} align="center" hint={HIT_RATE_HINT}>
                命中率
              </SortableTh>
              <SortableTh col="tokens" activeCol={sort.key ?? ("" as RequestLogSortKey)} dir={sort.dir} onSort={toggleSort} hint={TOKENS_HINT}>
                Tokens
              </SortableTh>
              <SortableTh col="speed" activeCol={sort.key ?? ("" as RequestLogSortKey)} dir={sort.dir} onSort={toggleSort} hint={SPEED_HINT}>
                速度
              </SortableTh>
              <th className={cn(TH_BASE, "text-right")}>
                <Hint content={FLOW_HINT}>
                  <span>流速</span>
                </Hint>
              </th>
              <SortableTh col="cost" activeCol={sort.key ?? ("" as RequestLogSortKey)} dir={sort.dir} onSort={toggleSort}>
                费用
              </SortableTh>
              <SortableTh
                col="errors"
                activeCol={sort.key ?? ("" as RequestLogSortKey)}
                dir={sort.dir}
                onSort={toggleSort}
                align="center"
                hint={
                  <HintText title="报错归属">
                    该会话（或波次）内模型请求与工具调用的真实报错总数（不含预期非零退出）；悬停红色药丸查看主 / 子智能体报错归属矩阵，点击列头可按报错数排序。
                  </HintText>
                }
              >
                报错
              </SortableTh>
            </tr>
          </thead>
          <tbody>
            {isOthersView
              ? othersBursts.map((b) => {
                  const bKey = `ob:${b.id}`;
                  return (
                    <OthersBurstRow
                      key={b.id}
                      burst={b}
                      expanded={expandedBursts.has(b.id)}
                      onToggle={() => toggleBurst(b.id)}
                      range={othersRange}
                      dataScope={dataScope}
                      visible={visible && prefsReady}
                      refreshSec={refreshSec}
                      showTime={showTime}
                      compactTime={layout.compactTime}
                      maxTotal={maxBurstTotal}
                      scopeKey={`${othersRangeSig}:${othersFilterKey}`}
                      setTokenCellRef={setTokenCellRef(bKey)}
                      setSpeedCellRef={setSpeedCellRef(bKey)}
                      deltas={flyingDeltas[bKey]}
                    />
                  );
                })
              : groups.map((g) => {
              const open = expanded.has(g.sessionId);
              const s = groupStats(g.requests);
              const workerSummary = g.workerSummary ?? null;
              const workerBySid = new Map((g.workerRuns ?? []).map((w) => [w.sessionId, w]));
              const ownWorkerOutcome = g.source === "dsh" ? workerBySid.get(g.sessionId) ?? null : null;
              const hiddenWorkerChildren = isSingleSourceScope && (g.delegatedChildren?.length ?? 0) > 0;
              const first = g.requests[0];
              const srcColor = sourceColorVar(g.source);
              const liveInfo = liveByRoot.get(g.sessionId) ?? null;
              const hasRunningRow = g.requests.some((r) => r.status === "running");
              const isLive = Boolean(liveInfo) || hasRunningRow;
              const liveTps = liveInfo?.liveTps ?? 0;
              const activeSubCount = liveInfo?.activeSubagents ?? 0;
              // 并发子智能体胶囊专用跨源联动状态（含跨源 DSH 在跑子智能体），不改变行内统计口径
              const subLiveInfo = subagentLiveByRoot.get(g.sessionId) ?? liveInfo;
              const subActiveCount = subLiveInfo?.activeSubagents ?? 0;
              const gKey = `g:${g.sessionId}`;
              const gTokens = s.input + s.output;
              const gDeltas = flyingDeltas[gKey];

              // 多 Agent 协作识别：无论处于「全部 / 仅 DSH / 仅 Antigravity」，参与协作的会话始终统一渲染叠放多源圆点
              const sourceBreakdown = groupSourceBreakdown(g);
              const hasVisibleMultiSource = sourceBreakdown.length > 1;
              // 多源协作行的行内 Tokens 色条按执行单元分段（实心 = 主智能体，斜纹 = 子智能体），与悬停卡同一套视觉语法
              const rowBuckets = hasVisibleMultiSource ? agentBuckets(g) : null;
              // 模型列主芯片 = 主智能体用量最多的模型（与费用列主币种同源）
              const primaryModel = groupPrimaryModel(g);
              // 对话行首字阈值：Antigravity 对话且主模型为 Antigravity 自有 Gemini 模型时放宽到 15s/30s，其余默认 5s/10s
              const convTtftThresholds = resolveTtftThresholds(g.source, primaryModel?.modelId);
              const dotSources =
                g.collabSources && g.collabSources.length > 1
                  ? g.collabSources
                  : hasVisibleMultiSource
                    ? sourceBreakdown.map((b) => b.source)
                    : [g.source];
              const isMultiAgentRow = dotSources.length > 1;
              const activeSources: string[] = isLive
                ? liveInfo?.participantSources && liveInfo.participantSources.length > 0
                  ? liveInfo.participantSources
                  : hasRunningRow
                    ? [...new Set(g.requests.filter((r) => r.status === "running").map((r) => r.source))]
                    : [g.source]
                : [];
              // 左侧运行态竖线严格跟随此刻真实在跑的参与源（activeSources），而非历史协作源（dotSources），
              // 避免无跨源子智能体运行时蓝线等次源竖线常驻。
              const liveBorderSources = [...new Set(activeSources.filter(Boolean))];
              const liveBorderStyle: CSSProperties | undefined =
                liveBorderSources.length > 0
                  ? {
                      boxShadow: liveBorderSources
                        .slice(0, 3)
                        .map((src, idx) => `inset ${(idx + 1) * 2}px 0 0 ${sourceColorVar(src)}`)
                        .join(", "),
                    }
                  : undefined;

              const renderStepRow = (r: RequestRow, idx: number, nestedInSubtask: boolean) => {
                const child = isGroupChildRow(g, r);
                const rowRunning = r.status === "running";
                const rowSrcColor = sourceColorVar(r.source);
                const tokenTotal = r.inputTokens + r.outputTokens;
                const agentName = shortAgentName(r.delegationRole ?? r.agent);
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
                const stepTier: BucketTier = child || nestedInSubtask ? "sub" : "main";
                const stepCalls = Math.max(1, r.callCount ?? 1);
                const stepToolErrors = (r.tools ?? []).reduce((sum, t) => sum + t.errors, 0);
                const stepErrCount = (r.status === "error" ? stepCalls : 0) + stepToolErrors;

                return (
                  <tr
                    key={r.id}
                    className={cn(TR_CHILD, (child || nestedInSubtask) && "bg-accent/15")}
                  >
                    <td className={cn(TD_BASE, "max-w-0")}>
                      <div
                        className={cn(
                          "flex min-w-0 items-center gap-1.5",
                          nestedInSubtask ? "pl-8" : child ? "pl-5" : "pl-3",
                        )}
                      >
                        {(child || nestedInSubtask) && (
                          <span
                            className="h-3.5 w-[1.5px] shrink-0 rounded-full"
                            style={{ background: rowSrcColor, opacity: 0.6 }}
                            aria-hidden
                          />
                        )}
                        {rowRunning ? (
                          <span
                            className="dot-live size-1.5 shrink-0 rounded-full"
                            style={
                              {
                                background: rowSrcColor,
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
                          title={`该会话第 ${r.seq && r.seq > 0 ? r.seq : idx + 1} 步`}
                        >
                          #{String(r.seq && r.seq > 0 ? r.seq : idx + 1).padStart(2, "0")}
                        </span>
                        {!nestedInSubtask && child && r.source !== g.source && (
                          <SourceDot
                            source={r.source}
                            active
                            shape={r.benchmark || r.source === "others" ? "ring" : "dot"}
                            showTitle={false}
                            className="shrink-0"
                          />
                        )}
                        {!nestedInSubtask && child && agentName && (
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
                            className={cn("text-[11.5px] font-medium", HOVER_DIM)}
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
                                HOVER_DIM,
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
                              HOVER_DIM,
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
                        {stepCalls > 1 && (
                          <span
                            className={cn(
                              "shrink-0 rounded-full bg-src-hermes-soft px-1.5 py-0.5 font-mono text-[10px] leading-none text-src-hermes-text tabular-nums",
                              HOVER_DIM,
                            )}
                            title={`该小时桶包含 ${fmtNumber(stepCalls)} 次会话汇总调用`}
                          >
                            ×{fmtNumber(stepCalls)}
                          </span>
                        )}
                      </div>
                    </td>
                    {showTime && (
                      <td className={TD_BASE}>
                        <TimeCell startedAt={r.startedAt} compact={layout.compactTime} />
                      </td>
                    )}
                    <td className={cn(TD_BASE, "max-w-0")}>
                      <div className={cn("flex min-w-0 items-center gap-1.5", HOVER_DIM)}>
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
                    <td className={cn(TD_BASE, "text-center")}>
                      <Hint
                        content={
                          <RequestBreakdown
                            r={r}
                            tier={stepTier}
                            metric="ttft"
                            maxMs={s.maxDuration}
                            liveTps={rowRunning ? childLiveTps : null}
                            elapsedMs={elapsedRunningMs}
                          />
                        }
                        className={BREAKDOWN_CARD_CLASS}
                        align="end"
                        openDelay={180}
                      >
                        <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                          <TtftPill ms={r.timeToFirstTokenMs} />
                        </span>
                      </Hint>
                    </td>
                    <td className={cn(TD_BASE, "text-center")}>
                      {rowRunning && r.inputTokens === 0 ? (
                        <EmptyDash className="text-[11px]" />
                      ) : (
                        <Hint
                          content={
                            <RequestBreakdown r={r} tier={stepTier} metric="hit" maxMs={s.maxDuration} />
                          }
                          className={BREAKDOWN_CARD_CLASS}
                          align="end"
                          openDelay={180}
                        >
                          <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                            <HitRatePill
                              read={r.cacheReadTokens}
                              input={r.inputTokens}
                              write={r.cacheCreateTokens}
                            />
                          </span>
                        </Hint>
                      )}
                    </td>
                    <td ref={setTokenCellRef(rKey)} className={TD_NUM}>
                      {rowRunning && tokenTotal === 0 ? (
                        <EmptyDash />
                      ) : (
                        <Hint
                          content={
                            <RequestBreakdown r={r} tier={stepTier} metric="tokens" maxMs={s.maxDuration} />
                          }
                          className={BREAKDOWN_CARD_CLASS}
                          align="end"
                          openDelay={180}
                        >
                          <span className={cn("inline-flex justify-end", HOVER_DIM)}>
                            <OdometerTokens
                              key={`${rKey}:${scopeKey}`}
                              value={tokenTotal}
                              accentColor={rowSrcColor}
                              rollDelayMs={380}
                            />
                          </span>
                        </Hint>
                      )}
                    </td>
                    <td
                      ref={setSpeedCellRef(rKey)}
                      className={cn(TD_NUM, "relative overflow-visible")}
                    >
                      <Hint
                        content={
                          <RequestBreakdown
                            r={r}
                            tier={stepTier}
                            metric="speed"
                            maxMs={s.maxDuration}
                            liveTps={rowRunning ? childLiveTps : null}
                            elapsedMs={elapsedRunningMs}
                          />
                        }
                        className={BREAKDOWN_CARD_CLASS}
                        align="end"
                        openDelay={160}
                      >
                        {rowRunning ? (
                          <div className={cn("flex flex-col items-end leading-tight", HOVER_DIM)}>
                            <span className="text-[11px] text-foreground/80">
                              {elapsedRunningMs != null
                                ? fmtElapsedCompact(elapsedRunningMs)
                                : "进行中"}
                            </span>
                            <span className="text-[9.5px] text-muted-foreground">在途</span>
                          </div>
                        ) : (
                          <div className={cn("flex flex-col items-end leading-tight", HOVER_DIM)}>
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
                      <EmptyDash />
                    </td>
                    <td className={TD_NUM}>
                      {rowRunning ? (
                        <EmptyDash />
                      ) : (
                        <span className={cn("inline-flex justify-end", HOVER_DIM)}>
                          <SplitCost singleCost={r.cost} singleCurrency={r.currency} />
                        </span>
                      )}
                    </td>
                    <td className={cn(TD_BASE, "text-center")}>
                      {stepErrCount > 0 ? (
                        <span
                          className={cn(
                            "inline-flex items-center justify-center rounded-full bg-danger/10 px-2 py-px text-[11px] font-medium tabular-nums text-danger",
                            HOVER_DIM,
                          )}
                          title={
                            r.status === "error" && stepToolErrors > 0
                              ? `模型失败 ${fmtNumber(stepCalls)} 次、工具报错 ${fmtNumber(stepToolErrors)} 次`
                              : r.status === "error"
                                ? r.errorMessage ?? "模型请求失败"
                                : `本步工具报错 ${fmtNumber(stepToolErrors)} 次`
                          }
                        >
                          {fmtNumber(stepErrCount)}
                        </span>
                      ) : (
                        <EmptyDash className="opacity-65" />
                      )}
                    </td>
                  </tr>
                );
              };

              const timeline = open ? buildGroupTimeline(g, liveInfo, nowMs, workerBySid) : [];
              const runningSids = new Set(
                g.requests.filter((r) => r.status === "running").map((r) => r.sessionId),
              );
              const rowErrorCount = g.rowErrorCount ?? 0;
              const rowExpectedNonzeroCount = g.rowExpectedNonzeroCount ?? 0;

              return (
                <Fragment key={g.sessionId}>
                  <tr
                    className={cn(TR_ROW, "cursor-pointer", open && "bg-accent/30")}
                    onClick={() => toggleGroup(g.sessionId)}
                  >
                    <td className={cn(TD_BASE, "max-w-0")} style={liveBorderStyle}>
                      <div className="flex min-w-0 items-center gap-1.5">
                        <span className="inline-flex w-3 shrink-0 items-center text-muted-foreground">
                          {open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                        </span>
                        {(isMultiAgentRow || showSourceDot || isLive) && (
                          <SourceDotStack
                            sources={dotSources}
                            activeSources={activeSources}
                            breatheDurSec={liveDotDurationSec(liveTps)}
                            max={3}
                            shape={g.benchmark || g.source === "others" ? "ring" : "dot"}
                            className="shrink-0"
                          />
                        )}
                        <ShimmerTitle
                          active={isLive}
                          liveTps={liveTps}
                          className={cn("text-[12.5px] font-semibold", HOVER_DIM)}
                          title={
                            g.title
                              ? `${g.title}${g.project ? `\n项目：${g.project}` : ""}${
                                  isMultiAgentRow
                                    ? `\n多 Agent 协作：${dotSources.map((id) => sourceLabel(id)).join(" + ")}`
                                    : ""
                                }${
                                  isLive
                                    ? liveTps >= 1
                                      ? `\n实时吞吐：${fmtSpeed(liveTps)} tok/s`
                                      : `\n状态：${formatLivePhaseLabel(liveInfo?.mainPhase, liveInfo?.mainToolName, activeSubCount)}`
                                    : ""
                                }${
                                  rowExpectedNonzeroCount > 0
                                    ? `\n非零退出（不计入报错）：${fmtNumber(rowExpectedNonzeroCount)} 次`
                                    : ""
                                }`
                              : `${g.sessionId}${
                                  rowExpectedNonzeroCount > 0
                                    ? `\n非零退出（不计入报错）：${fmtNumber(rowExpectedNonzeroCount)} 次`
                                    : ""
                                }`
                          }
                        >
                          {g.title ?? "(无标题会话)"}
                        </ShimmerTitle>
                        {g.benchmark && <BenchmarkTag />}
                        {/* 单源子视图（如「仅 DSH」）：完整显示「由 Antigravity 派发」，点击跳转「全部」查看完整协作 */}
                        {g.delegatedFrom && (
                          <button
                            type="button"
                            onClick={(e) => {
                              e.stopPropagation();
                              onSwitchToAllCollab?.(g.delegatedFrom!.sessionId);
                            }}
                            title={
                              g.delegatedFrom.title
                                ? `父对话：${g.delegatedFrom.title}\n点击切回「全部」查看完整多 Agent 协作`
                                : `由 ${sourceLabel(g.delegatedFrom.source)} 派发 · 点击切回「全部」查看完整协作`
                            }
                            className="inline-flex shrink-0 items-center gap-1 rounded-full px-1.5 py-px text-[10px] font-medium transition-opacity hover:opacity-85"
                            style={{
                              background:
                                sourceMeta(g.delegatedFrom.source)?.softVar ?? "var(--cds-alpha-2)",
                              color:
                                sourceMeta(g.delegatedFrom.source)?.textVar ??
                                "var(--cds-text-secondary)",
                            }}
                          >
                            <span
                              className="size-1.5 shrink-0 rounded-full"
                              style={{ background: sourceColorVar(g.delegatedFrom.source) }}
                              aria-hidden
                            />
                            <span>由 {sourceLabel(g.delegatedFrom.source)} 派发</span>
                          </button>
                        )}
                        {/* 全视图统一使用 ⑂ 在跑子智能体胶囊（含跨源 DSH），不再另显 ↗ N DSH 蓝胶囊 */}
                        {subActiveCount > 0 && subLiveInfo && (
                          <Hint
                            className="w-[316px]"
                            openDelay={140}
                            content={<SubagentsHintCard info={subLiveInfo} />}
                          >
                            <span
                              onClick={(e) => {
                                e.stopPropagation();
                                if (isSingleSourceScope) onSwitchToAllCollab?.(g.sessionId);
                              }}
                              className={cn(
                                "inline-flex shrink-0 items-center gap-0.5 rounded-full bg-clay/14 px-1.5 py-px font-mono text-[10px] font-medium text-clay tabular-nums",
                                isSingleSourceScope && "cursor-pointer",
                              )}
                            >
                              <GitBranch size={10} />
                              <span>{subActiveCount}</span>
                            </span>
                          </Hint>
                        )}
                        <Hint
                          className={BREAKDOWN_CARD_CLASS}
                          align="end"
                          openDelay={160}
                          content={
                            <GroupBreakdown
                              g={g}
                              metric="calls"
                              expectedNonzeroCount={rowExpectedNonzeroCount}
                            />
                          }
                        >
                          <span
                            aria-label={
                              rowExpectedNonzeroCount > 0
                                ? `${fmtNumber(s.calls)} 次调用，另有 ${fmtNumber(rowExpectedNonzeroCount)} 次非零退出（不计入报错）`
                                : `${fmtNumber(s.calls)} 次调用`
                            }
                            className={cn(
                              "shrink-0 rounded-full bg-accent px-1.5 py-0.5 text-[10px] leading-none text-muted-foreground tabular-nums",
                              HOVER_DIM,
                            )}
                          >
                            {fmtNumber(s.calls)}
                          </span>
                        </Hint>
                      </div>
                    </td>
                    {showTime && (
                      <td className={TD_BASE}>
                        {first ? (
                          <TimeCell startedAt={first.startedAt} compact={layout.compactTime} />
                        ) : (
                          <EmptyDash />
                        )}
                      </td>
                    )}
                    <td className={cn(TD_BASE, "max-w-0")}>
                      <div className="flex min-w-0 items-center gap-1">
                        {primaryModel && (
                          <Hint
                            className={BREAKDOWN_CARD_CLASS}
                            openDelay={200}
                            content={<GroupBreakdown g={g} metric="model" />}
                          >
                            <span className={cn("flex min-w-0 items-center gap-1", HOVER_DIM)}>
                              <span className="inline-block max-w-full truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                                {shortModelId(primaryModel.modelId)}
                              </span>
                              {s.modelUsage.otherCount > 0 && (
                                <button
                                  type="button"
                                  onClick={(e) => e.stopPropagation()}
                                  className="shrink-0 rounded px-1 py-0.5 text-[10px] font-medium text-muted-foreground tabular-nums focus-visible:ring-2 focus-visible:ring-clay/40"
                                  aria-label={`查看本次对话的全部 ${s.modelUsage.otherCount + 1} 个模型用量`}
                                >
                                  +{s.modelUsage.otherCount}
                                </button>
                              )}
                            </span>
                          </Hint>
                        )}
                      </div>
                    </td>
                    <td className={cn(TD_BASE, "text-center")}>
                      <Hint
                        content={
                          <GroupBreakdown g={g} metric="ttft" live={sessionLiveBanner(liveInfo)} />
                        }
                        className={BREAKDOWN_CARD_CLASS}
                        align="end"
                        openDelay={180}
                      >
                        <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                          <TtftPill ms={s.ttft} thresholds={convTtftThresholds} />
                        </span>
                      </Hint>
                    </td>
                    <td className={cn(TD_BASE, "text-center")}>
                      <Hint
                        className={BREAKDOWN_CARD_CLASS}
                        align="end"
                        openDelay={180}
                        content={<GroupBreakdown g={g} metric="hit" />}
                      >
                        <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                          <HitRatePill read={s.cacheRead} input={s.input} write={s.cacheCreate} />
                        </span>
                      </Hint>
                    </td>
                    <td ref={setTokenCellRef(gKey)} className={TD_NUM}>
                      <Hint
                        className={BREAKDOWN_CARD_CLASS}
                        align="end"
                        openDelay={160}
                        content={<GroupBreakdown g={g} metric="tokens" />}
                      >
                        <div className={cn("flex w-full flex-col items-end gap-1", HOVER_DIM)}>
                          <OdometerTokens
                            key={`${gKey}:${scopeKey}`}
                            value={gTokens}
                            accentColor={srcColor}
                            rollDelayMs={380}
                          />
                          <StackBar
                            segments={
                              rowBuckets
                                ? rowBuckets.map((b) => ({
                                    value: b.stats.input + b.stats.output,
                                    color: bucketSegmentColor(b.tier, b.source),
                                  }))
                                : [
                                    { value: s.cacheRead, color: srcColor },
                                    { value: Math.max(s.input - s.cacheRead, 0), color: "var(--cds-gray-350)" },
                                    { value: s.output, color: "var(--cds-gray-500)" },
                                  ]
                            }
                            max={maxTotal}
                            showTitle={false}
                            className="w-full"
                          />
                        </div>
                      </Hint>
                    </td>
                    <td
                      ref={setSpeedCellRef(gKey)}
                      className={cn(TD_NUM, "relative overflow-visible")}
                    >
                      <Hint
                        content={
                          <GroupBreakdown g={g} metric="speed" live={sessionLiveBanner(liveInfo)} />
                        }
                        className={BREAKDOWN_CARD_CLASS}
                        align="end"
                        openDelay={160}
                      >
                        <div className={cn("flex flex-col items-end leading-tight", HOVER_DIM)}>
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
                      {s.flow != null ? (
                        <Hint
                          content={<GroupBreakdown g={g} metric="flow" />}
                          className={BREAKDOWN_CARD_CLASS}
                          align="end"
                          openDelay={160}
                        >
                          <div className={cn("flex flex-col items-end leading-tight tabular-nums", HOVER_DIM)}>
                            <span>{fmtSpeed(s.flow)}</span>
                            {hasConcurrency(s.concurrency) && (
                              <span className="text-[10px] text-muted-foreground">
                                {fmtConcurrency(s.concurrency)}
                              </span>
                            )}
                          </div>
                        </Hint>
                      ) : (
                        <EmptyDash />
                      )}
                    </td>
                    <td className={TD_NUM}>
                      <Hint
                        className={BREAKDOWN_CARD_CLASS}
                        align="end"
                        openDelay={180}
                        content={<GroupBreakdown g={g} metric="cost" />}
                      >
                        <span className={cn("inline-flex justify-end", HOVER_DIM)}>
                          <SplitCost usd={s.costUsd} cny={s.costCny} primary={groupPrimaryCurrency(g)} />
                        </span>
                      </Hint>
                    </td>
                    <td className={cn(TD_BASE, "py-0 text-center")}>
                      {rowErrorCount > 0 ? (
                        <Hint
                          className={cn(BREAKDOWN_CARD_CLASS, "w-[348px]")}
                          align="end"
                          openDelay={120}
                          content={
                            <ErrorAttributionHintCard
                              mainSource={g.source}
                              subSource={
                                workerSummary && workerSummary.totalRuns > 0
                                  ? "dsh"
                                  : g.requests.find((rr) => isGroupChildRow(g, rr))?.source ?? null
                              }
                              breakdown={g.errorBreakdown ?? null}
                              workerSummary={workerSummary}
                              ownWorker={
                                ownWorkerOutcome && !ownWorkerOutcome.ok ? ownWorkerOutcome : null
                              }
                              hiddenInSingleScope={hiddenWorkerChildren}
                            />
                          }
                        >
                          <div
                            className={cn("flex min-h-[38px] w-full cursor-default items-center justify-center", HOVER_DIM)}
                            onClick={(e) => e.stopPropagation()}
                          >
                            <span className="inline-flex items-center justify-center rounded-full bg-danger/10 px-2 py-px text-[11px] font-medium tabular-nums text-danger">
                              {fmtNumber(rowErrorCount)}
                            </span>
                          </div>
                        </Hint>
                      ) : (
                        <EmptyDash className="opacity-65" />
                      )}
                    </td>
                  </tr>

                  {/* 一级展开：主步骤按时间流展示，所有同源/跨源子智能体默认折为 1 条任务汇总行（点击再二次展开内部步骤） */}
                  {open &&
                    timeline.map((item) => {
                      if (item.kind === "main") {
                        return renderStepRow(item.row, item.index, false);
                      }

                      const subOpen = expandedSubtasks.has(item.key);
                      const subColor = sourceColorVar(item.source);
                      const subMeta = sourceMeta(item.source);
                      const subHasRunningRow = item.rows.some((r) => r.status === "running");
                      const subOutcome = item.workerOutcome ?? null;
                      const subWorkerFailed = subOutcome != null && !subOutcome.ok;
                      const subIsLive = (Boolean(item.liveSub) || subHasRunningRow) && !subWorkerFailed;
                      const subLiveTps = item.liveSub?.liveTps ?? 0;
                      const subTokens = item.stats.input + item.stats.output;
                      const subCellKey = `sub:${item.key}`;
                      const subDeltas = flyingDeltas[subCellKey];
                      const subFirst = item.rows[0];
                      const canExpandSub = item.rows.length > 0;
                      const subLivePhaseText = item.liveSub
                        ? subagentPhaseText(item.liveSub)
                        : subHasRunningRow
                          ? "在途"
                          : null;
                      const subLiveBanner: BreakdownLive | null =
                        subIsLive && subLivePhaseText ? { label: "子智能体运行中", value: subLivePhaseText } : null;

                      return (
                        <Fragment key={item.key}>
                          <tr
                            className={cn(
                              TR_CHILD,
                              canExpandSub && "cursor-pointer",
                              item.isCrossSource ? "hover:brightness-105" : "bg-accent/15 hover:bg-accent/25",
                            )}
                            style={
                              item.isCrossSource
                                ? {
                                    background: `color-mix(in srgb, ${subColor} 6%, transparent)`,
                                  }
                                : undefined
                            }
                            onClick={canExpandSub ? () => toggleSubtask(item.key) : undefined}
                          >
                            <td className={cn(TD_BASE, "max-w-0")}>
                              <div className="flex min-w-0 items-center gap-1.5 pl-4">
                                <span
                                  className="h-4 w-[2px] shrink-0 rounded-full"
                                  style={{ background: subColor, opacity: item.isCrossSource ? 0.9 : 0.6 }}
                                  aria-hidden
                                />
                                {canExpandSub ? (
                                  <span
                                    className="inline-flex w-3 shrink-0 items-center text-muted-foreground"
                                    style={item.isCrossSource ? { color: subMeta?.textVar } : undefined}
                                  >
                                    {subOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                                  </span>
                                ) : (
                                  <span className="inline-block w-3 shrink-0" aria-hidden />
                                )}
                                {subIsLive ? (
                                  <span
                                    className="dot-live size-1.5 shrink-0 rounded-full"
                                    style={
                                      {
                                        background: subColor,
                                        "--dot-dur": `${liveDotDurationSec(subLiveTps)}s`,
                                      } as CSSProperties
                                    }
                                    title="子智能体运行中"
                                  />
                                ) : item.isCrossSource ? (
                                  <SourceDot
                                    source={item.source}
                                    active
                                    shape={item.source === "others" || item.rows.some((r) => r.benchmark) ? "ring" : "dot"}
                                    showTitle={false}
                                    className="shrink-0"
                                  />
                                ) : (
                                  <StatusDot
                                    kind={
                                      subWorkerFailed || item.stats.errors > 0 || item.toolErrors > 0
                                        ? "error"
                                        : "completed"
                                    }
                                    title={
                                      subWorkerFailed
                                        ? `Worker 失败：${workerFailureLabel(subOutcome)}`
                                        : item.stats.errors > 0 || item.toolErrors > 0
                                          ? `含失败：模型 ${item.stats.errors} 条、工具 ${item.toolErrors} 次`
                                          : "子智能体已完成"
                                    }
                                  />
                                )}
                                {item.isCrossSource && (
                                  <span
                                    className="shrink-0 rounded px-1 py-px font-mono text-[9.5px] font-semibold"
                                    style={{
                                      background: subMeta?.softVar ?? "var(--cds-alpha-2)",
                                      color: subMeta?.textVar ?? "var(--cds-text-secondary)",
                                    }}
                                  >
                                    {sourceLabel(item.source)}
                                  </span>
                                )}
                                {item.roleName && (
                                  <>
                                    <span
                                      className="shrink-0 max-w-[140px] truncate font-mono text-[10.5px] font-medium"
                                      style={
                                        item.isCrossSource
                                          ? { color: subMeta?.textVar }
                                          : undefined
                                      }
                                      title={item.roleName}
                                    >
                                      {item.roleName}
                                    </span>
                                    <span className="shrink-0 text-muted-foreground/45">·</span>
                                  </>
                                )}
                                {subIsLive ? (
                                  <ShimmerTitle
                                    active
                                    liveTps={subLiveTps}
                                    className={cn("text-[11.5px] font-medium", HOVER_DIM)}
                                    title={item.title}
                                  >
                                    {item.title}
                                  </ShimmerTitle>
                                ) : (
                                  <span
                                    className={cn("min-w-0 flex-1 truncate text-[11.5px] text-foreground/85", HOVER_DIM)}
                                    title={item.title}
                                  >
                                    {item.title}
                                  </span>
                                )}
                                {item.stats.calls > 0 && (
                                  <Hint
                                    content={<SubtaskBreakdown rows={item.rows} source={item.source} metric="calls" />}
                                    className={BREAKDOWN_CARD_CLASS}
                                    align="end"
                                    openDelay={180}
                                  >
                                    <span
                                      style={
                                        item.isCrossSource
                                          ? {
                                              background: subMeta?.softVar ?? "var(--cds-alpha-2)",
                                              color: subMeta?.textVar ?? "var(--cds-text-secondary)",
                                            }
                                          : undefined
                                      }
                                      className={cn(
                                        "shrink-0 rounded-full px-1.5 py-0.5 text-[10px] leading-none tabular-nums",
                                        !item.isCrossSource && "bg-accent text-muted-foreground",
                                        HOVER_DIM,
                                      )}
                                    >
                                      {fmtNumber(item.stats.calls)} 步
                                    </span>
                                  </Hint>
                                )}
                              </div>
                            </td>
                            {showTime && (
                              <td className={TD_BASE}>
                                {subFirst ? (
                                  <TimeCell startedAt={subFirst.startedAt} compact={layout.compactTime} />
                                ) : (
                                  <EmptyDash />
                                )}
                              </td>
                            )}
                            <td className={cn(TD_BASE, "max-w-0")}>
                              {item.stats.modelUsage.primary ? (
                                <Hint
                                  content={<SubtaskBreakdown rows={item.rows} source={item.source} metric="model" />}
                                  className={BREAKDOWN_CARD_CLASS}
                                  openDelay={200}
                                >
                                  <div className={cn("flex min-w-0 items-center gap-1", HOVER_DIM)}>
                                    <span className="inline-block max-w-full truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-foreground/85">
                                      {shortModelId(item.stats.modelUsage.primary.modelId)}
                                    </span>
                                    {item.stats.modelUsage.otherCount > 0 && (
                                      <span className="shrink-0 text-[10px] text-muted-foreground tabular-nums">
                                        +{item.stats.modelUsage.otherCount}
                                      </span>
                                    )}
                                  </div>
                                </Hint>
                              ) : subLivePhaseText ? (
                                <span
                                  className={cn("font-mono text-[10px]", HOVER_DIM)}
                                  style={{ color: subMeta?.textVar ?? "var(--cds-clay)" }}
                                >
                                  {subLivePhaseText}
                                </span>
                              ) : (
                                <EmptyDash />
                              )}
                            </td>
                            <td className={cn(TD_BASE, "text-center")}>
                              {item.rows.length > 0 ? (
                                <Hint
                                  content={
                                    <SubtaskBreakdown
                                      rows={item.rows}
                                      source={item.source}
                                      metric="ttft"
                                      live={subLiveBanner}
                                    />
                                  }
                                  className={BREAKDOWN_CARD_CLASS}
                                  align="end"
                                  openDelay={180}
                                >
                                  <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                                    <TtftPill ms={item.stats.ttft} />
                                  </span>
                                </Hint>
                              ) : (
                                <EmptyDash />
                              )}
                            </td>
                            <td className={cn(TD_BASE, "text-center")}>
                              {item.rows.length > 0 ? (
                                <Hint
                                  content={<SubtaskBreakdown rows={item.rows} source={item.source} metric="hit" />}
                                  className={BREAKDOWN_CARD_CLASS}
                                  align="end"
                                  openDelay={180}
                                >
                                  <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                                    <HitRatePill
                                      read={item.stats.cacheRead}
                                      input={item.stats.input}
                                      write={item.stats.cacheCreate}
                                    />
                                  </span>
                                </Hint>
                              ) : (
                                <EmptyDash className="text-[11px]" />
                              )}
                            </td>
                            <td ref={setTokenCellRef(subCellKey)} className={TD_NUM}>
                              {subTokens > 0 ? (
                                <Hint
                                  content={<SubtaskBreakdown rows={item.rows} source={item.source} metric="tokens" />}
                                  className={BREAKDOWN_CARD_CLASS}
                                  align="end"
                                  openDelay={180}
                                >
                                  <span className={cn("inline-flex justify-end", HOVER_DIM)}>
                                    <OdometerTokens
                                      key={`${subCellKey}:${scopeKey}`}
                                      value={subTokens}
                                      accentColor={subColor}
                                      rollDelayMs={380}
                                    />
                                  </span>
                                </Hint>
                              ) : (
                                <EmptyDash />
                              )}
                            </td>
                            <td
                              ref={setSpeedCellRef(subCellKey)}
                              className={cn(TD_NUM, "relative overflow-visible")}
                            >
                              {item.rows.length > 0 ? (
                                <Hint
                                  content={
                                    <SubtaskBreakdown
                                      rows={item.rows}
                                      source={item.source}
                                      metric="speed"
                                      live={subLiveBanner}
                                    />
                                  }
                                  className={BREAKDOWN_CARD_CLASS}
                                  align="end"
                                  openDelay={160}
                                >
                                  <div className={cn("flex flex-col items-end leading-tight", HOVER_DIM)}>
                                    <span>
                                      {subIsLive && subLiveTps >= 1
                                        ? fmtSpeed(subLiveTps)
                                        : fmtSpeed(item.stats.speed)}
                                    </span>
                                    <span className="text-[10px] text-muted-foreground">
                                      {subIsLive && subLivePhaseText
                                        ? subLivePhaseText
                                        : `解 ${fmtSpeed(item.stats.decode)}`}
                                    </span>
                                  </div>
                                </Hint>
                              ) : (
                                <div className={cn("flex flex-col items-end leading-tight", HOVER_DIM)}>
                                  <span className="text-[11px] text-foreground/80 tabular-nums">
                                    {item.liveSub && item.liveSub.elapsedMs >= 1000
                                      ? fmtElapsedCompact(item.liveSub.elapsedMs)
                                      : "进行中"}
                                  </span>
                                  <span className="text-[9.5px] text-muted-foreground">
                                    {subLivePhaseText ?? "运行中"}
                                  </span>
                                </div>
                              )}
                              {subDeltas?.map((fd) => (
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
                              <EmptyDash />
                            </td>
                            <td className={TD_NUM}>
                              {item.rows.length > 0 ? (
                                <Hint
                                  content={<SubtaskBreakdown rows={item.rows} source={item.source} metric="cost" />}
                                  className={BREAKDOWN_CARD_CLASS}
                                  align="end"
                                  openDelay={180}
                                >
                                  <span className={cn("inline-flex justify-end", HOVER_DIM)}>
                                    <SplitCost
                                      usd={item.stats.costUsd}
                                      cny={item.stats.costCny}
                                      primary={dominantCurrency(item.rows) ?? "cny"}
                                    />
                                  </span>
                                </Hint>
                              ) : (
                                <EmptyDash />
                              )}
                            </td>
                            <td className={cn(TD_BASE, "text-center")}>
                              {item.stats.errors + item.toolErrors > 0 ? (
                                <span
                                  className={cn(
                                    "inline-flex items-center justify-center rounded-full bg-danger/10 px-2 py-px text-[11px] font-medium tabular-nums text-danger",
                                    HOVER_DIM,
                                  )}
                                  title={`该子智能体内部失败模型请求 ${item.stats.errors} 条、失败工具调用 ${item.toolErrors} 次`}
                                >
                                  {fmtNumber(item.stats.errors + item.toolErrors)}
                                </span>
                              ) : subWorkerFailed && subOutcome ? (
                                <span
                                  className={cn(
                                    "inline-flex items-center justify-center rounded-full bg-danger/10 px-2 py-px text-[10.5px] font-medium text-danger",
                                    HOVER_DIM,
                                  )}
                                  title={`Worker 失败：${workerFailureLabel(subOutcome)}`}
                                >
                                  失败
                                </span>
                              ) : (
                                <EmptyDash className="opacity-65" />
                              )}
                            </td>
                          </tr>

                          {/* 二次展开：该子智能体内部全部调用步骤（按自身真实 source 配色） */}
                          {subOpen &&
                            item.rows.map((r, ri) => renderStepRow(r, ri, true))}
                          {subOpen &&
                            item.liveSub &&
                            item.liveSub.phase !== "grace" &&
                            !runningSids.has(item.sessionId) && (
                              <tr className={cn(TR_CHILD, "bg-accent/15")}>
                                <td className={cn(TD_BASE, "max-w-0")}>
                                  <div className="flex min-w-0 items-center gap-1.5 pl-8">
                                    <span
                                      className="h-3.5 w-[1.5px] shrink-0 rounded-full"
                                      style={{ background: subColor, opacity: 0.65 }}
                                      aria-hidden
                                    />
                                    <span
                                      className="dot-live size-1.5 shrink-0 rounded-full"
                                      style={
                                        {
                                          background: subColor,
                                          "--dot-dur": `${liveDotDurationSec(subLiveTps)}s`,
                                        } as CSSProperties
                                      }
                                    />
                                    <ShimmerTitle
                                      active
                                      liveTps={subLiveTps}
                                      className="text-[11.5px] font-medium"
                                    >
                                      {item.liveSub.phase === "tool"
                                        ? item.liveSub.toolName
                                          ? `正在执行 ${item.liveSub.toolName}…`
                                          : "正在执行工具…"
                                        : item.liveSub.phase === "generating"
                                          ? "流式生成中…"
                                          : "等待模型首字输出…"}
                                    </ShimmerTitle>
                                  </div>
                                </td>
                                {showTime && <td className={TD_BASE}><EmptyDash /></td>}
                                <td className={TD_BASE}>
                                  <span
                                    className="font-mono text-[10px]"
                                    style={{ color: subMeta?.textVar ?? "var(--cds-clay)" }}
                                  >
                                    {subLivePhaseText ?? "运行中"}
                                  </span>
                                </td>
                                <td className={cn(TD_BASE, "text-center")}><EmptyDash /></td>
                                <td className={cn(TD_BASE, "text-center")}><EmptyDash className="text-[11px]" /></td>
                                <td className={TD_NUM}><EmptyDash /></td>
                                <td className={TD_NUM}>
                                  <div className="flex flex-col items-end leading-tight">
                                    <span className="text-[11px] text-foreground/80 tabular-nums">
                                      {item.liveSub.elapsedMs >= 1000
                                        ? fmtElapsedCompact(item.liveSub.elapsedMs)
                                        : "进行中"}
                                    </span>
                                    <span className="text-[9.5px] text-muted-foreground">
                                      {subLivePhaseText ?? "运行中"}
                                    </span>
                                  </div>
                                </td>
                                <td className={TD_NUM}><EmptyDash /></td>
                                <td className={TD_NUM}><EmptyDash /></td>
                                <td className={cn(TD_BASE, "text-center")}><EmptyDash className="opacity-65" /></td>
                              </tr>
                            )}
                        </Fragment>
                      );
                    })}

                  {/* 主对话自身尚未落盘的纯实时占位行 */}
                  {open &&
                    liveInfo &&
                    liveInfo.mainRunning &&
                    !liveInfo.isGrace &&
                    liveInfo.mainPhase !== "grace" &&
                    !runningSids.has(g.sessionId) && (
                      <tr className={TR_CHILD}>
                        <td className={cn(TD_BASE, "max-w-0")}>
                          <div className="flex min-w-0 items-center gap-1.5 pl-3">
                            <span
                              className="dot-live size-1.5 shrink-0 rounded-full"
                              style={
                                {
                                  background: srcColor,
                                  "--dot-dur": `${liveDotDurationSec(0)}s`,
                                } as CSSProperties
                              }
                              title={liveInfo.mainPhase === "tool" ? "执行工具" : "思考等待"}
                            />
                            <ShimmerTitle
                              active
                              liveTps={0}
                              className="text-[11.5px] font-medium"
                              title={
                                liveInfo.mainPhase === "tool"
                                  ? liveInfo.mainToolName
                                    ? `正在执行 ${liveInfo.mainToolName}…`
                                    : "正在执行工具…"
                                  : "等待模型首字输出…"
                              }
                            >
                              {liveInfo.mainPhase === "tool"
                                ? liveInfo.mainToolName
                                  ? `正在执行 ${liveInfo.mainToolName}…`
                                  : "正在执行工具…"
                                : "等待模型首字输出…"}
                            </ShimmerTitle>
                          </div>
                        </td>
                        {showTime && (
                          <td className={TD_BASE}>
                            <EmptyDash />
                          </td>
                        )}
                        <td className={TD_BASE}>
                          <span className="font-mono text-[10px] text-clay">
                            {liveInfo.mainPhase === "tool" ? "执行工具" : "思考等待"}
                          </span>
                        </td>
                        <td className={cn(TD_BASE, "text-center")}>
                          <EmptyDash />
                        </td>
                        <td className={cn(TD_BASE, "text-center")}>
                          <EmptyDash className="text-[11px]" />
                        </td>
                        <td className={TD_NUM}>
                          <EmptyDash />
                        </td>
                        <td className={TD_NUM}>
                          <div className="flex flex-col items-end leading-tight">
                            <span className="text-[11px] text-foreground/80 tabular-nums">
                              {liveInfo.oldestMs >= 1000
                                ? fmtElapsedCompact(liveInfo.oldestMs)
                                : "进行中"}
                            </span>
                            <span className="text-[9.5px] text-muted-foreground">
                              {liveInfo.mainPhase === "tool" ? "执行工具" : "思考等待"}
                            </span>
                          </div>
                        </td>
                        <td className={TD_NUM}>
                          <EmptyDash />
                        </td>
                        <td className={TD_NUM}>
                          <EmptyDash />
                        </td>
                        <td className={cn(TD_BASE, "text-center")}>
                          <EmptyDash className="opacity-65" />
                        </td>
                      </tr>
                    )}
                </Fragment>
              );
            })}
            {activeQuery.isPending &&
              loadedCount === 0 &&
              Array.from({ length: 5 }).map((_, i) => (
                <tr key={`sk-${i}`}>
                  <td colSpan={showTime ? 10 : 9} className="px-2 py-2">
                    <div className="h-4 w-full animate-pulse rounded bg-accent/60" />
                  </td>
                </tr>
              ))}
            {!activeQuery.isPending &&
              loadedCount === 0 &&
              !error &&
              emptyState(emptyMessage, true)}
            {error && emptyState(`加载失败：${error}`)}
          </tbody>
        </table>
      </div>

      <div ref={sentinelRef} className="h-6" aria-hidden />
      {loading && loadedCount > 0 && (
        <div className="py-2 text-center text-[11px] text-muted-foreground">加载中…</div>
      )}
      {hasMore && !loading && loadedCount > 0 && (
        <div className="py-2 text-center text-[11px] text-muted-foreground">向下滚动加载更多</div>
      )}
    </Panel>
  );
}
