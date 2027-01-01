import { Fragment, type CSSProperties } from "react";
import { useQuery } from "@tanstack/react-query";
import { ChevronDown, ChevronRight } from "lucide-react";
import { api, type Range } from "@/api";
import type {
  DataScope,
  OthersBurst,
  OthersCall,
  OthersClientSummary,
  OthersModelStats,
} from "../../../shared/types";
import {
  fmtDuration,
  fmtNumber,
  fmtSpeed,
  fmtTokens,
  hasConcurrency,
  fmtConcurrency,
  isCnyCurrency,
} from "@/format";
import { cn } from "@/lib/utils";
import { normalizeModelKey, pickCanonicalModelLabel } from "@/lib/modelNormalize";
import { Hint } from "../ui/hint";
import { HitRatePill, StackBar, TtftPill } from "../ui/data-viz";
import { OdometerTokens, fmtDeltaTokens } from "../ui/odometer";
import { StatusDot, type StatusKind } from "../ui/status-dot";
import { EmptyDash, HOVER_DIM, SplitCost, TD_BASE, TD_NUM, TR_CHILD, TR_ROW } from "../ui/data-table";
import { SourceDot } from "../SourceBadge";
import { BenchmarkTag } from "../ui/benchmark-tag";
import { ActivityTicks, fmtRelativeAgo } from "./ActivityTicks";
import {
  BREAKDOWN_CARD_CLASS,
  BreakdownCard,
  type BreakdownBucket,
  type BreakdownMetric,
  type BreakdownModelGroup,
  type BreakdownStats,
  type CostCurrency,
} from "./BreakdownCard";

const pad2 = (n: number) => String(n).padStart(2, "0");

function shortModelId(id: string) {
  const slash = id.lastIndexOf("/");
  return slash >= 0 && slash < id.length - 1 ? id.slice(slash + 1) : id;
}

/** 豆包工作的历史标签写作「豆包工作 (Doubao CLI)」，展示与筛选统一收口到短名。 */
function shortClientName(client: string) {
  const trimmed = client.trim();
  if (trimmed.startsWith("豆包工作")) return "豆包工作";
  return trimmed.replace(/\s*\([^)]*\)\s*$/, "").trim() || trimmed;
}

/** Benchmark 标题去掉已由芯片/时间承载的冗余前后缀，首列只保留最有辨识度的关卡信息。 */
function shortBurstTitle(burst: Pick<OthersBurst, "title" | "benchmark">) {
  if (!burst.benchmark) return burst.title;
  const parts = burst.title.split(" · ");
  if (parts[0] === "AI Bench" && parts.length >= 3) {
    return parts.slice(1, 3).join(" · ");
  }
  return burst.title.replace(/^AI Bench\s*·\s*/, "");
}

/** 将同一规范模型的跨区域/命名变体合并为一条 OthersModelStats（用于外部调用模型列与悬停卡）。 */
function mergeCanonicalModelStats(models: OthersModelStats[]): OthersModelStats[] {
  const groups = new Map<string, OthersModelStats[]>();
  for (const m of models) {
    const key = normalizeModelKey(m.modelId);
    const list = groups.get(key) ?? [];
    list.push(m);
    groups.set(key, list);
  }
  const out: OthersModelStats[] = [];
  for (const [canonicalKey, list] of groups) {
    const label = pickCanonicalModelLabel(
      canonicalKey,
      list.map((m) => ({ modelId: m.modelId, tokens: m.inputTokens + m.outputTokens })),
    );
    if (list.length === 1) {
      out.push({ ...list[0], modelId: label });
      continue;
    }
    const sum = (pick: (m: OthersModelStats) => number) =>
      list.reduce((total, m) => total + pick(m), 0);
    const output = sum((m) => m.outputTokens);
    const speedOut = list.reduce(
      (total, m) =>
        m.tokensPerSec && m.tokensPerSec > 0 && m.outputTokens > 0 ? total + m.outputTokens : total,
      0,
    );
    const speedDur = list.reduce(
      (total, m) =>
        m.tokensPerSec && m.tokensPerSec > 0 && m.outputTokens > 0
          ? total + (m.outputTokens / m.tokensPerSec) * 1000
          : total,
      0,
    );
    const decodeOut = list.reduce(
      (total, m) =>
        m.decodeTokensPerSec && m.decodeTokensPerSec > 0 && m.outputTokens > 0
          ? total + m.outputTokens
          : total,
      0,
    );
    const decodeDur = list.reduce(
      (total, m) =>
        m.decodeTokensPerSec && m.decodeTokensPerSec > 0 && m.outputTokens > 0
          ? total + (m.outputTokens / m.decodeTokensPerSec) * 1000
          : total,
      0,
    );
    const flowDur = sum((m) => m.flowActiveMs);
    const flowOut = list.reduce(
      (total, m) =>
        m.flowTokensPerSec != null && m.outputTokens > 0 ? total + m.outputTokens : total,
      0,
    );
    const ttftSum = sum((m) => m.ttftSumMs);
    const ttftCount = sum((m) => m.ttftCount);
    out.push({
      modelId: label,
      calls: sum((m) => m.calls),
      errors: sum((m) => m.errors),
      running: sum((m) => m.running ?? 0),
      cancelled: sum((m) => m.cancelled),
      inputTokens: sum((m) => m.inputTokens),
      outputTokens: output,
      cacheReadTokens: sum((m) => m.cacheReadTokens),
      cacheCreateTokens: sum((m) => m.cacheCreateTokens),
      costUsd: sum((m) => m.costUsd),
      costCny: sum((m) => m.costCny),
      totalDurationMs: sum((m) => m.totalDurationMs),
      flowActiveMs: flowDur,
      concurrency: flowDur > 0 && speedDur > 0 ? speedDur / flowDur : null,
      avgTtftMs: ttftCount > 0 ? Math.round(ttftSum / ttftCount) : null,
      ttftSumMs: ttftSum,
      ttftCount,
      tokensPerSec: speedDur > 0 ? speedOut / (speedDur / 1000) : null,
      decodeTokensPerSec: decodeDur > 0 ? decodeOut / (decodeDur / 1000) : null,
      flowTokensPerSec: flowDur > 0 ? flowOut / (flowDur / 1000) : null,
      unknownCalls: sum((m) => m.unknownCalls ?? 0),
    });
  }
  return out.sort((a, b) => b.inputTokens + b.outputTokens - (a.inputTokens + a.outputTokens));
}

function burstUnknownState(burst: Pick<OthersBurst, "calls" | "unknownCalls">) {
  const unknownCalls = Math.max(0, burst.unknownCalls ?? 0);
  return {
    unknownCalls,
    allTokensUnknown: unknownCalls > 0 && unknownCalls >= burst.calls,
  };
}

function UnknownValue({ title = "该调用未返回 Token 用量" }: { title?: string }) {
  return (
    <span
      className="inline-flex items-center rounded-full bg-accent/70 px-1.5 py-px text-[10px] font-medium leading-none text-muted-foreground"
      title={title}
    >
      未知
    </span>
  );
}

/** 外部调用方在 Others 灰蓝色系内的微妙明度区分（F1 跨应用对比条可清晰区分，又不破坏中性语义） */
export function othersClientColor(client: string): string {
  const name = shortClientName(client);
  switch (name) {
    case "SayIt":
      return "var(--src-others)";
    case "Folia":
      return "color-mix(in srgb, var(--src-others) 80%, var(--src-dsh))";
    case "GameHot":
      return "color-mix(in srgb, var(--src-others) 72%, var(--cds-text-muted))";
    case "WorkBuddy":
      return "color-mix(in srgb, var(--src-others) 84%, var(--cds-text-secondary))";
    case "豆包工作":
      return "color-mix(in srgb, var(--src-others) 76%, var(--cds-text-muted))";
    case "AI Bench":
      return "color-mix(in srgb, var(--src-others) 90%, var(--cds-text-primary))";
    default:
      return "var(--src-others)";
  }
}

function clientRoleLabel(client: string): string | undefined {
  switch (shortClientName(client)) {
    case "SayIt":
      return "语音输入";
    case "Folia":
      return "音乐播放器";
    case "GameHot":
      return "游戏快报";
    case "WorkBuddy":
      return "AI Bench 隔离评测";
    case "豆包工作":
      return "AI Bench 隔离评测";
    case "AI Bench":
      return "隔离评测";
    default:
      return undefined;
  }
}

function fmtTimeSpan(startedAt: number, endedAt: number): string {
  const a = new Date(startedAt);
  const b = new Date(endedAt);
  const hmA = `${pad2(a.getHours())}:${pad2(a.getMinutes())}`;
  const hmB = `${pad2(b.getHours())}:${pad2(b.getMinutes())}`;
  const sameDay =
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate();
  if (sameDay && hmA === hmB) return hmA;
  if (sameDay) return `${hmA}–${hmB}`;
  return `${pad2(a.getMonth() + 1)}-${pad2(a.getDate())} ${hmA}–${hmB}`;
}

function fmtClock(ms: number): string {
  const d = new Date(ms);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

function TimeCellInline({ startedAt, compact }: { startedAt: number; compact: boolean }) {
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

/* ==========================================================================
   数据结构适配：将 OthersModelStats / OthersBurst / OthersClientSummary / OthersCall
   无损映射为统一 F1 焦点列矩阵 BreakdownCard 所需的 BreakdownStats & BreakdownBucket
   ========================================================================== */

function modelStatToBreakdownStats(m: OthersModelStats): BreakdownStats {
  const unknownCalls = Math.max(0, m.unknownCalls ?? 0);
  const allTokensUnknown = unknownCalls > 0 && unknownCalls >= m.calls;
  return {
    calls: m.calls,
    input: m.inputTokens,
    output: m.outputTokens,
    cacheRead: m.cacheReadTokens,
    cacheCreate: m.cacheCreateTokens,
    costUsd: m.costUsd,
    costCny: m.costCny,
    errors: m.errors,
    running: m.running ?? 0,
    cancelled: m.cancelled,
    totalDuration: m.totalDurationMs,
    speed: allTokensUnknown ? null : m.tokensPerSec,
    decode: allTokensUnknown ? null : m.decodeTokensPerSec,
    flow: allTokensUnknown ? null : m.flowTokensPerSec,
    flowOutput: m.outputTokens,
    flowActiveMs: m.flowActiveMs,
    concurrency: m.concurrency,
    ttft: m.avgTtftMs,
    ttftSum: m.ttftSumMs,
    ttftCount: m.ttftCount,
    models: [{ modelId: m.modelId, tokens: m.inputTokens + m.outputTokens }],
  };
}

function toModelGroups(rawModels: OthersModelStats[]): BreakdownModelGroup[] {
  const models = mergeCanonicalModelStats(rawModels);
  const head = models.length > 4 ? models.slice(0, 3) : models;
  const groups: BreakdownModelGroup[] = head.map((m) => ({
    key: m.modelId,
    label: m.modelId,
    title: m.modelId,
    stats: modelStatToBreakdownStats(m),
  }));
  if (models.length > 4) {
    const rest = models.slice(3);
    const merged: BreakdownStats = {
      calls: rest.reduce((s, m) => s + m.calls, 0),
      input: rest.reduce((s, m) => s + m.inputTokens, 0),
      output: rest.reduce((s, m) => s + m.outputTokens, 0),
      cacheRead: rest.reduce((s, m) => s + m.cacheReadTokens, 0),
      cacheCreate: rest.reduce((s, m) => s + m.cacheCreateTokens, 0),
      costUsd: rest.reduce((s, m) => s + m.costUsd, 0),
      costCny: rest.reduce((s, m) => s + m.costCny, 0),
      errors: rest.reduce((s, m) => s + m.errors, 0),
      running: rest.reduce((s, m) => s + (m.running ?? 0), 0),
      cancelled: rest.reduce((s, m) => s + m.cancelled, 0),
      totalDuration: rest.reduce((s, m) => s + m.totalDurationMs, 0),
      speed: null,
      decode: null,
      flow: null,
      flowOutput: rest.reduce((s, m) => s + m.outputTokens, 0),
      flowActiveMs: rest.reduce((s, m) => s + m.flowActiveMs, 0),
      concurrency: null,
      ttft: null,
      ttftSum: rest.reduce((s, m) => s + m.ttftSumMs, 0),
      ttftCount: rest.reduce((s, m) => s + m.ttftCount, 0),
      models: rest.map((m) => ({ modelId: m.modelId, tokens: m.inputTokens + m.outputTokens })),
    };
    if (merged.ttftCount > 0) merged.ttft = merged.ttftSum / merged.ttftCount;
    if (merged.totalDuration > 0) merged.speed = merged.output / (merged.totalDuration / 1000);
    if (merged.flowActiveMs > 0) merged.flow = merged.output / (merged.flowActiveMs / 1000);
    groups.push({
      key: "__other__",
      label: `其他 ${rest.length} 个模型`,
      title: rest.map((m) => m.modelId).join("\n"),
      other: true,
      stats: merged,
    });
  }
  return groups;
}

function burstToBreakdownStats(b: OthersBurst): BreakdownStats {
  const { allTokensUnknown } = burstUnknownState(b);
  return {
    calls: b.calls,
    input: b.inputTokens,
    output: b.outputTokens,
    cacheRead: b.cacheReadTokens,
    cacheCreate: b.cacheCreateTokens,
    costUsd: b.costUsd,
    costCny: b.costCny,
    errors: b.errors,
    running: b.running ?? 0,
    cancelled: b.cancelled,
    totalDuration: b.totalDurationMs,
    speed: allTokensUnknown ? null : b.tokensPerSec,
    decode: allTokensUnknown ? null : b.decodeTokensPerSec,
    flow: allTokensUnknown ? null : b.flowTokensPerSec,
    flowOutput: b.outputTokens,
    flowActiveMs: b.flowActiveMs,
    concurrency: b.concurrency,
    ttft: b.avgTtftMs,
    ttftSum: b.ttftSumMs,
    ttftCount: b.ttftCount,
    models: mergeCanonicalModelStats(b.models).map((m) => ({
      modelId: m.modelId,
      tokens: m.inputTokens + m.outputTokens,
    })),
  };
}

function clientToBreakdownStats(c: OthersClientSummary): BreakdownStats {
  const unknownCalls = Math.max(0, c.unknownCalls ?? 0);
  const allTokensUnknown = unknownCalls > 0 && unknownCalls >= c.calls;
  return {
    calls: c.calls,
    input: c.inputTokens,
    output: c.outputTokens,
    cacheRead: c.cacheReadTokens,
    cacheCreate: c.cacheCreateTokens,
    costUsd: c.costUsd,
    costCny: c.costCny,
    errors: c.errors,
    running: c.running ?? 0,
    cancelled: c.cancelled,
    totalDuration: c.totalDurationMs,
    speed: allTokensUnknown ? null : c.tokensPerSec,
    decode: allTokensUnknown ? null : c.decodeTokensPerSec,
    flow: allTokensUnknown ? null : c.flowTokensPerSec,
    flowOutput: c.outputTokens,
    flowActiveMs: c.flowActiveMs,
    concurrency: c.concurrency,
    ttft: c.avgTtftMs,
    ttftSum: c.ttftSumMs,
    ttftCount: c.ttftCount,
    models: mergeCanonicalModelStats(c.models).map((m) => ({
      modelId: m.modelId,
      tokens: m.inputTokens + m.outputTokens,
    })),
  };
}

function mergeClientStats(clients: OthersClientSummary[]): BreakdownStats {
  let calls = 0;
  let errors = 0;
  let running = 0;
  let cancelled = 0;
  let input = 0;
  let output = 0;
  let cacheRead = 0;
  let cacheCreate = 0;
  let costUsd = 0;
  let costCny = 0;
  let unknownCalls = 0;
  let totalDuration = 0;
  let flowActiveMs = 0;
  let ttftSum = 0;
  let ttftCount = 0;
  let speedOut = 0;
  let speedDur = 0;
  let decOut = 0;
  let decDur = 0;
  for (const c of clients) {
    calls += c.calls;
    errors += c.errors;
    running += c.running ?? 0;
    cancelled += c.cancelled;
    input += c.inputTokens;
    output += c.outputTokens;
    cacheRead += c.cacheReadTokens;
    cacheCreate += c.cacheCreateTokens;
    costUsd += c.costUsd;
    costCny += c.costCny;
    unknownCalls += Math.max(0, c.unknownCalls ?? 0);
    totalDuration += c.totalDurationMs;
    flowActiveMs += c.flowActiveMs;
    ttftSum += c.ttftSumMs;
    ttftCount += c.ttftCount;
    if (c.tokensPerSec && c.tokensPerSec > 0 && c.outputTokens > 0) {
      speedOut += c.outputTokens;
      speedDur += (c.outputTokens / c.tokensPerSec) * 1000;
    }
    if (c.decodeTokensPerSec && c.decodeTokensPerSec > 0 && c.outputTokens > 0) {
      decOut += c.outputTokens;
      decDur += (c.outputTokens / c.decodeTokensPerSec) * 1000;
    }
  }
  const models = mergeCanonicalModelStats(clients.flatMap((c) => c.models))
    .map((m) => ({ modelId: m.modelId, tokens: m.inputTokens + m.outputTokens }))
    .sort((a, b) => b.tokens - a.tokens);
  const allTokensUnknown = unknownCalls > 0 && unknownCalls >= calls;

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
    totalDuration,
    speed: allTokensUnknown ? null : speedDur > 0 ? speedOut / (speedDur / 1000) : null,
    decode: allTokensUnknown ? null : decDur > 0 ? decOut / (decDur / 1000) : null,
    flow: allTokensUnknown ? null : flowActiveMs > 0 ? speedOut / (flowActiveMs / 1000) : null,
    flowOutput: speedOut,
    flowActiveMs,
    concurrency: flowActiveMs > 0 && speedDur > 0 ? speedDur / flowActiveMs : null,
    ttft: ttftCount > 0 ? ttftSum / ttftCount : null,
    ttftSum,
    ttftCount,
    models,
  };
}

/** 外部调用波次行 F1 悬停卡（与主表对话行完全同构） */
function BurstBreakdown({ burst, metric }: { burst: OthersBurst; metric: BreakdownMetric }) {
  const stats = burstToBreakdownStats(burst);
  const { unknownCalls, allTokensUnknown } = burstUnknownState(burst);
  const primary: CostCurrency = isCnyCurrency(burst.currency) ? "cny" : "usd";
  const sessionMeta = burst.benchmark ? "Benchmark 会话" : "智能助手";
  const unknownSuffix =
    unknownCalls > 0
      ? allTokensUnknown
        ? " · Token 未知"
        : ` · 另有 ${unknownCalls} 条未知`
      : "";
  const bucket: BreakdownBucket = {
    key: `others:${burst.client}`,
    tier: "main",
    source: "others",
    label: shortClientName(burst.client),
    color: othersClientColor(burst.client),
    meta: burst.kind === "session" ? sessionMeta : clientRoleLabel(burst.client),
    tasks: 0,
    stats,
    models: toModelGroups(burst.models),
  };
  return (
    <BreakdownCard
      metric={metric}
      total={stats}
      buckets={[bucket]}
      primaryCurrency={primary}
      scope="session"
      unitHeader="调用方"
      eyebrowScope={` · ${burst.client}${
        burst.kind === "session" ? ` ${sessionMeta}` : " 波次"
      }${unknownSuffix}`}
      sparkline={metric === "flow" && burst.sparkline.length >= 2 ? burst.sparkline : undefined}
    />
  );
}

/** 展开单条外部调用的 F1 单步悬停卡（含耗时瀑布 + StatStrip） */
function CallBreakdown({
  call,
  metric,
  maxMs,
}: {
  call: OthersCall;
  metric: BreakdownMetric;
  maxMs: number;
}) {
  const dur = Math.max(call.durationMs ?? 0, 0);
  const tokensUnknown = Boolean(call.tokensUnknown);
  const stats: BreakdownStats = {
    calls: 1,
    input: call.inputTokens,
    output: call.outputTokens,
    cacheRead: call.cacheReadTokens,
    cacheCreate: call.cacheCreateTokens,
    costUsd: call.costUsd,
    costCny: call.costCny,
    errors: call.status === "error" ? 1 : 0,
    running: call.status === "running" ? 1 : 0,
    cancelled: call.status === "cancelled" ? 1 : 0,
    totalDuration: dur,
    speed: tokensUnknown ? null : call.tokensPerSec,
    decode: tokensUnknown ? null : call.decodeTokensPerSec,
    flow: tokensUnknown ? null : call.tokensPerSec,
    flowOutput: call.outputTokens,
    flowActiveMs: dur,
    concurrency: null,
    ttft: call.ttftMs,
    ttftSum: call.ttftMs ?? 0,
    ttftCount: call.ttftMs != null ? 1 : 0,
    models: [{ modelId: call.model, tokens: call.inputTokens + call.outputTokens }],
  };
  const primary: CostCurrency = isCnyCurrency(call.currency) ? "cny" : "usd";
  const bucket: BreakdownBucket = {
    key: `call:${call.id}`,
    tier: "main",
    source: "others",
    label: shortClientName(call.client),
    color: othersClientColor(call.client),
    meta: fmtClock(call.startedAt),
    tasks: 0,
    stats,
  };
  return (
    <BreakdownCard
      metric={metric}
      total={stats}
      buckets={[bucket]}
      primaryCurrency={primary}
      scope="request"
      waterfallMaxMs={maxMs}
      status={call.status}
      unitHeader="调用"
      eyebrowScope={` · ${call.client} 单步${tokensUnknown ? " · Token 未知" : ""}`}
    />
  );
}

/** 筛选条「全部应用 / 单应用」芯片的 F1 汇总矩阵小弹窗 */
function ClientsBreakdown({
  clients,
  focusClient,
}: {
  clients: OthersClientSummary[];
  focusClient?: OthersClientSummary;
}) {
  const list = focusClient ? [focusClient] : clients;
  if (list.length === 0) return null;
  const total = list.length === 1 ? clientToBreakdownStats(list[0]) : mergeClientStats(list);
  const primary: CostCurrency = list.some((c) => isCnyCurrency(c.primaryCurrency)) ? "cny" : "usd";
  const unknownCalls = list.reduce((sum, c) => sum + Math.max(0, c.unknownCalls ?? 0), 0);
  const totalCalls = list.reduce((sum, c) => sum + c.calls, 0);
  const allTokensUnknown = unknownCalls > 0 && unknownCalls >= totalCalls;
  const unknownSuffix =
    unknownCalls > 0
      ? allTokensUnknown
        ? " · Token 未知"
        : ` · 另有 ${unknownCalls} 条未知`
      : "";
  const buckets: BreakdownBucket[] = list.map((c) => ({
    key: `cli:${c.client}`,
    tier: "main",
    source: "others",
    label: shortClientName(c.client),
    color: othersClientColor(c.client),
    meta: clientRoleLabel(c.client),
    tasks: 0,
    stats: clientToBreakdownStats(c),
    models: toModelGroups(c.models),
  }));
  return (
    <BreakdownCard
      metric="tokens"
      total={total}
      buckets={buckets}
      primaryCurrency={primary}
      scope="session"
      unitHeader="调用方"
      eyebrowScope={`${focusClient ? ` · ${focusClient.client}` : " · 按调用方拆分"}${unknownSuffix}`}
    />
  );
}

/* ==========================================================================
   方案 03 顶部轻筛选条（全部应用 / 各外部调用方 + M2 脉冲刻度 + 仅含失败）
   ========================================================================== */

export function OthersFilterStrip({
  clients,
  totalCalls,
  totalErrors,
  runningCount,
  totalBursts,
  lastCallAt,
  nowMs,
  selectedClient,
  errorsOnly,
  clientPulseSeqs,
  onSelectClient,
  onToggleErrors,
}: {
  clients: OthersClientSummary[];
  totalCalls: number;
  totalErrors: number;
  runningCount: number;
  totalBursts: number;
  lastCallAt: number | null;
  nowMs: number;
  selectedClient: string | null;
  errorsOnly: boolean;
  clientPulseSeqs: Record<string, number>;
  onSelectClient: (client: string | null) => void;
  onToggleErrors: () => void;
}) {
  const ago = fmtRelativeAgo(lastCallAt, nowMs);

  const allAppsBtn = (
    <button
      type="button"
      onClick={() => onSelectClient(null)}
      className={cn(
        "inline-flex h-6 items-center gap-1.5 rounded-full border px-2.5 text-[11px] transition-colors",
        selectedClient === null
          ? "border-src-others-border bg-src-others-soft font-medium text-src-others-text"
          : "border-border/70 bg-transparent text-muted-foreground hover:bg-accent/60 hover:text-foreground",
      )}
    >
      <span>全部应用</span>
      <span className="font-mono text-[10px] opacity-75 tabular-nums">
        {fmtNumber(totalCalls)}
      </span>
    </button>
  );

  return (
    <div className="mb-1 flex flex-wrap items-center justify-between gap-2 border-b border-border/50 px-1 pb-2 pt-0.5">
      <div className="flex flex-wrap items-center gap-1.5">
        {clients.length > 0 ? (
          <Hint
            className={BREAKDOWN_CARD_CLASS}
            openDelay={260}
            content={<ClientsBreakdown clients={clients} />}
          >
            {allAppsBtn}
          </Hint>
        ) : (
          allAppsBtn
        )}

        {clients.map((c) => {
          const active = selectedClient === c.client;
          return (
            <Hint
              key={c.client}
              className={BREAKDOWN_CARD_CLASS}
              openDelay={260}
              content={<ClientsBreakdown clients={clients} focusClient={c} />}
            >
              <button
                type="button"
                onClick={() => onSelectClient(active ? null : c.client)}
                title={clientRoleLabel(c.client)}
                className={cn(
                  "inline-flex h-6 items-center gap-1.5 rounded-full border px-2.5 text-[11px] transition-colors",
                  active
                    ? "border-src-others-border bg-src-others-soft font-medium text-src-others-text"
                    : "border-border/70 bg-transparent text-muted-foreground hover:bg-accent/60 hover:text-foreground",
                )}
              >
                <span>{shortClientName(c.client)}</span>
                <ActivityTicks
                  ticks={c.ticks60m}
                  pulseSeq={clientPulseSeqs[c.client] ?? 0}
                  compact
                  highlightRecent
                  color={othersClientColor(c.client)}
                />
                <span className="font-mono text-[10px] opacity-75 tabular-nums">
                  {fmtNumber(c.calls)}
                </span>
              </button>
            </Hint>
          );
        })}

        {runningCount > 0 && (
          <span
            className="inline-flex h-6 items-center gap-1.5 rounded-full border border-clay/30 bg-clay/10 px-2.5 text-[11px] font-medium text-clay"
            title="当前筛选范围内正在运行的外部调用"
          >
            <StatusDot kind="running" />
            <span>运行中</span>
            <span className="font-mono text-[10px] tabular-nums">
              {fmtNumber(runningCount)}
            </span>
          </span>
        )}

        {totalErrors > 0 && (
          <button
            type="button"
            onClick={onToggleErrors}
            className={cn(
              "inline-flex h-6 items-center gap-1.5 rounded-full border px-2.5 text-[11px] transition-colors",
              errorsOnly
                ? "border-danger/40 bg-danger/12 font-medium text-danger"
                : "border-border/70 bg-transparent text-muted-foreground hover:bg-accent/60 hover:text-danger",
            )}
          >
            <StatusDot kind="error" />
            <span>仅含失败</span>
            <span className="font-mono text-[10px] opacity-80 tabular-nums">
              {fmtNumber(totalErrors)}
            </span>
          </button>
        )}
      </div>

      <div className="flex items-center gap-2 text-[10.5px] text-muted-foreground tabular-nums">
        <span>{fmtNumber(totalBursts)} 个波次 · 静默 &gt;5 分钟分波</span>
        {ago && (
          <>
            <span aria-hidden className="h-2.5 w-px bg-border/70" />
            <span>最近调用 {ago}</span>
          </>
        )}
      </div>
    </div>
  );
}

/* ==========================================================================
   单条外部调用波次行 + 展开单步子行（严格对齐主表 8/9 列）
   ========================================================================== */

interface FlyingDelta {
  id: number;
  delta: number;
  color: string;
  dx: number;
}

function stepActionMeta(
  call: OthersCall,
  isSession: boolean,
  benchmark = Boolean(call.benchmark),
) {
  if (call.status === "error") {
    const head = [call.errorType, call.errorCode].filter(Boolean).join(" ");
    const msg = call.errorMessage?.trim();
    return {
      primary: msg ? (head ? `${head}: ${msg}` : msg) : head || "请求失败",
      isMono: false,
      isErr: true,
    };
  }
  if (call.status === "cancelled") {
    return {
      primary: call.errorMessage?.trim() || "调用已取消",
      isMono: false,
      isErr: false,
    };
  }
  if (call.status === "running") {
    return {
      primary: benchmark ? "Benchmark 评测运行中…" : "调用运行中…",
      isMono: false,
      isErr: false,
    };
  }
  const tools = call.tools ?? [];
  if (tools.length > 0) {
    const summary = tools
      .slice(0, 3)
      .map((t) => (t.count > 1 ? `${t.name} ×${t.count}` : t.name))
      .join(" · ");
    const more = tools.length > 3 ? ` +${tools.length - 3}` : "";
    return { primary: `${summary}${more}`, isMono: true, isErr: false };
  }
  if (isSession) {
    return {
      primary: benchmark ? "Benchmark 评测推理回复" : "智能助手推理回复",
      isMono: false,
      isErr: false,
    };
  }
  switch (shortClientName(call.client)) {
    case "SayIt":
      return { primary: "语音润色 · 文本改写", isMono: false, isErr: false };
    case "Folia":
      return { primary: "曲目视觉主题与歌词分段", isMono: false, isErr: false };
    case "GameHot":
      return { primary: "游戏资讯提炼与去重", isMono: false, isErr: false };
    case "WorkBuddy":
      return { primary: "Benchmark · WorkBuddy 隔离评测", isMono: false, isErr: false };
    case "豆包工作":
      return { primary: "Benchmark · 豆包工作隔离评测", isMono: false, isErr: false };
    case "AI Bench":
      return { primary: "Benchmark 隔离评测调用", isMono: false, isErr: false };
    default:
      return { primary: "外部调用", isMono: false, isErr: false };
  }
}

function stepModelMeta(call: OthersCall): { text: string; tone: "muted" | "danger" | "warn"; title?: string } | null {
  if (call.status === "error") return { text: "失败", tone: "danger", title: call.errorMessage ?? "调用失败" };
  if (call.status === "cancelled") return { text: "取消", tone: "warn", title: "调用已取消" };
  if (call.status === "running") {
    return { text: "运行中", tone: "muted", title: "调用仍在运行，Token 用量尚未落库" };
  }
  if (call.tokensUnknown) {
    return {
      text: "未知",
      tone: "warn",
      title: "该调用未返回 Token 用量，费用与速度无法计算",
    };
  }
  if (call.reasoningTokens > 0 && call.outputTokens > 0) {
    const pct = Math.min(99, Math.max(1, Math.round((call.reasoningTokens / call.outputTokens) * 100)));
    return {
      text: `思${pct}%`,
      tone: "muted",
      title: `思考 Token ${fmtTokens(call.reasoningTokens)} / 输出 ${fmtTokens(call.outputTokens)}`,
    };
  }
  return null;
}

const callStatusKind = (s: string): StatusKind =>
  s === "error"
    ? "error"
    : s === "cancelled"
      ? "cancelled"
      : s === "running"
        ? "running"
        : "completed";

const callStatusLabel = (s: string) =>
  s === "error" ? "失败" : s === "cancelled" ? "取消" : s === "running" ? "运行中" : "完成";

function OthersBurstSteps({
  burst,
  range,
  dataScope,
  visible,
  refreshSec,
  showTime,
  compactTime,
  colSpan,
}: {
  burst: OthersBurst;
  range: Range;
  dataScope: DataScope;
  visible: boolean;
  refreshSec: number;
  showTime: boolean;
  compactTime: boolean;
  colSpan: number;
}) {
  const q = useQuery({
    queryKey: [
      "dashboard",
      "othersBurstCalls",
      burst.id,
      dataScope,
      range.from ?? null,
      range.to ?? null,
      range.lastHours ?? null,
    ],
    queryFn: () =>
      api.othersBurstCalls(
        range,
        burst.client,
        burst.sessionId,
        burst.startedAt,
        burst.lastStartedAt,
        dataScope,
      ),
    enabled: visible,
    refetchInterval: visible ? refreshSec * 1000 : false,
    refetchIntervalInBackground: true,
  });

  if (q.isPending && !q.data) {
    return (
      <tr className={cn(TR_CHILD, "bg-accent/15")}>
        <td colSpan={colSpan} className="px-8 py-2 text-[11px] text-muted-foreground">
          读取调用明细…
        </td>
      </tr>
    );
  }

  const calls = q.data ?? [];
  if (calls.length === 0) {
    return (
      <tr className={cn(TR_CHILD, "bg-accent/15")}>
        <td colSpan={colSpan} className="px-8 py-2 text-[11px] text-muted-foreground">
          {burst.kind === "session"
            ? burst.benchmark
              ? "该 Benchmark 会话没有逐条记录"
              : "该会话没有逐条记录"
            : "该波次没有逐条记录"}
        </td>
      </tr>
    );
  }

  const maxDur = Math.max(...calls.map((c) => c.durationMs ?? 0), 1);
  const railColor = othersClientColor(burst.client);
  const isSession = burst.kind === "session";

  return (
    <>
      {calls.map((c, idx) => {
        const action = stepActionMeta(c, isSession, Boolean(c.benchmark || burst.benchmark));
        const meta = stepModelMeta(c);
        const tokensUnknown = Boolean(c.tokensUnknown);
        const isRunning = c.status === "running";
        const totalTokens = c.inputTokens + c.outputTokens;
        const stepToolErrors = (c.tools ?? []).reduce((sum, t) => sum + t.errors, 0);
        const stepErrCount = (c.status === "error" ? 1 : 0) + stepToolErrors;
        return (
          <tr key={c.id} className={cn(TR_CHILD, "bg-accent/15")}>
            <td className={cn(TD_BASE, "max-w-0 overflow-hidden")}>
              <div className="flex min-w-0 items-center gap-1.5 overflow-hidden pl-5">
                <span
                  className="h-3.5 w-[1.5px] shrink-0 rounded-full"
                  style={{ background: railColor, opacity: 0.65 }}
                  aria-hidden
                />
                <StatusDot kind={callStatusKind(c.status)} title={callStatusLabel(c.status)} />
                <span className="shrink-0 font-mono text-[10px] text-muted-foreground/80 tabular-nums">
                  #{String(idx + 1).padStart(2, "0")}
                </span>
                <span className="shrink-0 font-mono text-[10px] text-muted-foreground tabular-nums">
                  {fmtClock(c.startedAt)}
                </span>
                {c.tools && c.tools.length > 0 ? (
                  <Hint
                    className="w-[240px]"
                    openDelay={200}
                    content={
                      <div>
                        <div className="text-[10px] font-medium text-muted-foreground">本步工具调用</div>
                        <div className="mt-1.5 space-y-1 text-[11px]">
                          {c.tools.map((t) => (
                            <div key={t.name} className="flex items-baseline justify-between gap-3">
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
                    <span className={cn("min-w-0 flex-1 truncate font-mono text-[11px] text-foreground/75", HOVER_DIM)}>
                      {action.primary}
                    </span>
                  </Hint>
                ) : (
                  <span
                    className={cn(
                      "min-w-0 flex-1 truncate text-[11.5px]",
                      HOVER_DIM,
                      c.status === "error"
                        ? "text-danger"
                        : c.status === "cancelled"
                          ? "text-warn"
                          : isRunning
                            ? "text-clay"
                            : "text-muted-foreground",
                    )}
                    title={c.errorMessage ?? action.primary}
                  >
                    {action.primary}
                  </span>
                )}
              </div>
            </td>
            {showTime && (
              <td className={TD_BASE}>
                <TimeCellInline startedAt={c.startedAt} compact={compactTime} />
              </td>
            )}
            <td className={cn(TD_BASE, "max-w-0")}>
              <div className="flex min-w-0 items-center gap-1.5">
                <Hint
                  content={<CallBreakdown call={c} metric="model" maxMs={maxDur} />}
                  className={BREAKDOWN_CARD_CLASS}
                  openDelay={200}
                >
                  <span
                    className={cn(
                      "inline-block max-w-full truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-foreground/90",
                      HOVER_DIM,
                    )}
                    title={c.model}
                  >
                    {shortModelId(c.model)}
                  </span>
                </Hint>
                {meta && (
                  <span
                    title={meta.title}
                    className={cn(
                      "shrink-0 font-mono text-[10px] tabular-nums",
                      HOVER_DIM,
                      meta.tone === "danger"
                        ? "text-danger"
                        : meta.tone === "warn"
                          ? "text-warn"
                          : "text-muted-foreground",
                    )}
                  >
                    {meta.text}
                  </span>
                )}
              </div>
            </td>
            <td className={cn(TD_BASE, "text-center")}>
              <Hint
                content={<CallBreakdown call={c} metric="ttft" maxMs={maxDur} />}
                className={BREAKDOWN_CARD_CLASS}
                align="end"
                openDelay={180}
              >
                <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                  <TtftPill ms={c.ttftMs} />
                </span>
              </Hint>
            </td>
            <td className={cn(TD_BASE, "text-center")}>
              <Hint
                content={<CallBreakdown call={c} metric="hit" maxMs={maxDur} />}
                className={BREAKDOWN_CARD_CLASS}
                align="end"
                openDelay={180}
              >
                <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                  <HitRatePill
                    read={c.cacheReadTokens}
                    input={c.inputTokens}
                    write={c.cacheCreateTokens}
                  />
                </span>
              </Hint>
            </td>
            <td className={TD_NUM}>
              {tokensUnknown ? (
                <span className="inline-flex justify-end">
                  <UnknownValue title="该调用未返回 Token 用量，无法统计 Tokens" />
                </span>
              ) : isRunning ? (
                <EmptyDash />
              ) : (
                <Hint
                  content={<CallBreakdown call={c} metric="tokens" maxMs={maxDur} />}
                  className={BREAKDOWN_CARD_CLASS}
                  align="end"
                  openDelay={180}
                >
                  <span className={cn("inline-flex justify-end font-mono text-[11.5px] tabular-nums", HOVER_DIM)}>
                    {fmtTokens(totalTokens)}
                  </span>
                </Hint>
              )}
            </td>
            <td className={TD_NUM}>
              {tokensUnknown ? (
                <span className="inline-flex justify-end">
                  <UnknownValue title="Token 用量未知，无法计算速度" />
                </span>
              ) : isRunning ? (
                <EmptyDash />
              ) : (
                <Hint
                  content={<CallBreakdown call={c} metric="speed" maxMs={maxDur} />}
                  className={BREAKDOWN_CARD_CLASS}
                  align="end"
                  openDelay={160}
                >
                  <div className={cn("flex flex-col items-end leading-tight", HOVER_DIM)}>
                    <span>{fmtSpeed(c.tokensPerSec)}</span>
                    <span className="text-[10px] text-muted-foreground">
                      解 {fmtSpeed(c.decodeTokensPerSec)}
                    </span>
                  </div>
                </Hint>
              )}
            </td>
            <td className={TD_NUM}>
              <EmptyDash />
            </td>
            <td className={TD_NUM}>
              {tokensUnknown ? (
                <span className="inline-flex justify-end">
                  <UnknownValue title="Token 用量未知，无法计算费用" />
                </span>
              ) : isRunning ? (
                <EmptyDash />
              ) : (
                <Hint
                  content={<CallBreakdown call={c} metric="cost" maxMs={maxDur} />}
                  className={BREAKDOWN_CARD_CLASS}
                  align="end"
                  openDelay={180}
                >
                  <span className={cn("inline-flex justify-end", HOVER_DIM)}>
                    <SplitCost singleCost={c.cost} singleCurrency={c.currency} />
                  </span>
                </Hint>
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
                    c.status === "error"
                      ? c.errorMessage ?? "外部调用失败"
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
      })}
      {calls.length >= 500 && (
        <tr className={cn(TR_CHILD, "bg-accent/15")}>
          <td colSpan={colSpan} className="px-8 py-1.5 text-[10px] text-muted-foreground">
            仅显示该波次前 500 条调用
          </td>
        </tr>
      )}
    </>
  );
}

export function OthersBurstRow({
  burst,
  expanded,
  onToggle,
  range,
  dataScope,
  visible,
  refreshSec,
  showTime,
  compactTime,
  maxTotal,
  scopeKey,
  setTokenCellRef,
  setSpeedCellRef,
  deltas,
}: {
  burst: OthersBurst;
  expanded: boolean;
  onToggle: () => void;
  range: Range;
  dataScope: DataScope;
  visible: boolean;
  refreshSec: number;
  showTime: boolean;
  compactTime: boolean;
  maxTotal: number;
  scopeKey: string;
  setTokenCellRef: (el: HTMLTableCellElement | null) => void;
  setSpeedCellRef: (el: HTMLTableCellElement | null) => void;
  deltas?: FlyingDelta[];
}) {
  const { unknownCalls, allTokensUnknown } = burstUnknownState(burst);
  const running = Math.max(0, burst.running ?? 0);
  const allRunning = running > 0 && running >= burst.calls;
  const clientName = shortClientName(burst.client);
  const displayTitle = shortBurstTitle(burst);
  const totalTokens = burst.inputTokens + burst.outputTokens;
  const models = mergeCanonicalModelStats(burst.models);
  const primaryModel = models[0]?.modelId ?? normalizeModelKey(burst.primaryModel);
  const otherModelCount = Math.max(0, models.length - 1);
  const clientColor = othersClientColor(burst.client);
  const primaryCur: CostCurrency = isCnyCurrency(burst.currency) ? "cny" : "usd";
  const span = fmtTimeSpan(burst.startedAt, burst.endedAt);

  return (
    <Fragment>
      <tr
        className={cn(TR_ROW, "cursor-pointer", expanded && "bg-accent/30")}
        onClick={onToggle}
      >
        <td className={cn(TD_BASE, "max-w-0 overflow-hidden")}>
          <div className="flex min-w-0 flex-col gap-0.5 overflow-hidden">
            <div className="flex min-w-0 items-center gap-1.5 overflow-hidden">
              <span className="inline-flex w-3 shrink-0 items-center text-muted-foreground">
                {expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
              </span>
              <SourceDot source="others" active shape="ring" showTitle={false} className="shrink-0" />
              <span
                className="max-w-[96px] shrink-0 truncate rounded bg-src-others-soft px-1.5 py-px font-mono text-[10px] font-medium text-src-others-text"
                title={`${burst.client}${clientRoleLabel(burst.client) ? ` · ${clientRoleLabel(burst.client)}` : ""}`}
              >
                {clientName}
              </span>
              <span
                className={cn("min-w-0 flex-1 truncate text-[12.5px] font-semibold text-foreground", HOVER_DIM)}
                title={`${burst.client} · ${burst.title}\n${span} · ${fmtNumber(burst.calls)} 次调用${
                  running > 0 ? `\n${fmtNumber(running)} 条调用正在运行` : ""
                }${
                  unknownCalls > 0
                    ? allTokensUnknown
                      ? "\nToken 用量未知"
                      : `\n另有 ${unknownCalls} 条调用 Token 用量未知`
                    : ""
                }`}
              >
                {displayTitle}
              </span>
              {burst.benchmark && <BenchmarkTag />}
              {!showTime && running === 0 && (
                <span className="hidden shrink-0 font-mono text-[10.5px] text-muted-foreground tabular-nums 2xl:inline">
                  {span}
                </span>
              )}
              {unknownCalls > 0 && !allTokensUnknown && (
                <span
                  className="shrink-0 rounded-full bg-accent px-1.5 py-px text-[9.5px] font-medium tabular-nums text-muted-foreground"
                  title={`另有 ${unknownCalls} 条调用未返回 Token 用量；Token、费用与速度仅统计已知调用`}
                >
                  +{fmtNumber(unknownCalls)} 未知
                </span>
              )}
              <Hint
                className={BREAKDOWN_CARD_CLASS}
                align="end"
                openDelay={160}
                content={<BurstBreakdown burst={burst} metric="calls" />}
              >
                <span
                  aria-label={`${fmtNumber(burst.calls)} 次调用`}
                  className={cn(
                    "shrink-0 rounded-full bg-accent px-1.5 py-0.5 text-[10px] leading-none text-muted-foreground tabular-nums",
                    HOVER_DIM,
                  )}
                >
                  {fmtNumber(burst.calls)}
                </span>
              </Hint>
            </div>
            {running > 0 && (
              <div
                className="flex min-w-0 items-center gap-1.5 pl-[18px] text-[10px] leading-none text-clay"
                title={`${fmtNumber(running)} 条调用正在运行`}
              >
                <StatusDot kind="running" />
                <span className="shrink-0 font-medium">运行中</span>
                <span className="truncate font-mono text-[9.5px] font-normal text-muted-foreground tabular-nums">
                  开始于 {fmtClock(burst.startedAt).slice(0, 5)}
                </span>
              </div>
            )}
          </div>
        </td>
        {showTime && (
          <td className={TD_BASE}>
            <TimeCellInline startedAt={burst.startedAt} compact={compactTime} />
          </td>
        )}
        <td className={cn(TD_BASE, "max-w-0 overflow-hidden")}>
          <div className="flex min-w-0 items-center gap-1 overflow-hidden">
            <Hint
              className={BREAKDOWN_CARD_CLASS}
              openDelay={200}
              content={<BurstBreakdown burst={burst} metric="model" />}
            >
              <span className={cn("flex min-w-0 items-center gap-1", HOVER_DIM)}>
                <span className="inline-block max-w-full truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                  {shortModelId(primaryModel)}
                </span>
                {otherModelCount > 0 && (
                  <span className="shrink-0 rounded px-1 py-0.5 text-[10px] font-medium text-muted-foreground tabular-nums">
                    +{otherModelCount}
                  </span>
                )}
              </span>
            </Hint>
          </div>
        </td>
        <td className={cn(TD_BASE, "text-center")}>
          {allRunning ? (
            <span className="flex w-full justify-center">
              <EmptyDash />
            </span>
          ) : (
            <Hint
              content={<BurstBreakdown burst={burst} metric="ttft" />}
              className={BREAKDOWN_CARD_CLASS}
              align="end"
              openDelay={180}
            >
              <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                <TtftPill ms={burst.avgTtftMs} />
              </span>
            </Hint>
          )}
        </td>
        <td className={cn(TD_BASE, "text-center")}>
          {allRunning ? (
            <span className="flex w-full justify-center">
              <EmptyDash />
            </span>
          ) : (
            <Hint
              content={<BurstBreakdown burst={burst} metric="hit" />}
              className={BREAKDOWN_CARD_CLASS}
              align="end"
              openDelay={180}
            >
              <span className={cn("flex w-full justify-center", HOVER_DIM)}>
                <HitRatePill
                  read={burst.cacheReadTokens}
                  input={burst.inputTokens}
                  write={burst.cacheCreateTokens}
                />
              </span>
            </Hint>
          )}
        </td>
        <td ref={setTokenCellRef} className={TD_NUM}>
          {allTokensUnknown ? (
            <span className="inline-flex justify-end">
              <UnknownValue title={`${unknownCalls} 条调用未返回 Token 用量，无法统计 Tokens`} />
            </span>
          ) : allRunning ? (
            <EmptyDash />
          ) : (
            <Hint
              content={<BurstBreakdown burst={burst} metric="tokens" />}
              className={BREAKDOWN_CARD_CLASS}
              align="end"
              openDelay={160}
            >
              <div className={cn("flex w-full flex-col items-end gap-1", HOVER_DIM)}>
                <OdometerTokens
                  key={`ob:${burst.id}:${scopeKey}`}
                  value={totalTokens}
                  accentColor={clientColor}
                  rollDelayMs={380}
                />
                <StackBar
                  segments={[
                    { value: burst.cacheReadTokens, color: clientColor },
                    { value: Math.max(burst.inputTokens - burst.cacheReadTokens, 0), color: "var(--cds-gray-350)" },
                    { value: burst.outputTokens, color: "var(--cds-gray-500)" },
                  ]}
                  max={maxTotal}
                  showTitle={false}
                  className="w-full"
                />
              </div>
            </Hint>
          )}
        </td>
        <td ref={setSpeedCellRef} className={cn(TD_NUM, "relative overflow-visible")}>
          {allTokensUnknown ? (
            <span className="inline-flex justify-end">
              <UnknownValue title={`${unknownCalls} 条调用 Token 用量未知，无法计算速度`} />
            </span>
          ) : allRunning ? (
            <EmptyDash />
          ) : (
            <Hint
              content={<BurstBreakdown burst={burst} metric="speed" />}
              className={BREAKDOWN_CARD_CLASS}
              align="end"
              openDelay={160}
            >
              <div className={cn("flex flex-col items-end leading-tight", HOVER_DIM)}>
                <span>{fmtSpeed(burst.tokensPerSec)}</span>
                <span className="text-[10px] text-muted-foreground">
                  解 {fmtSpeed(burst.decodeTokensPerSec)}
                </span>
              </div>
            </Hint>
          )}
          {deltas?.map((fd) => (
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
          {allTokensUnknown ? (
            <span className="inline-flex justify-end">
              <UnknownValue title={`${unknownCalls} 条调用 Token 用量未知，无法计算流速`} />
            </span>
          ) : allRunning ? (
            <EmptyDash />
          ) : burst.flowTokensPerSec != null ? (
            <Hint
              content={<BurstBreakdown burst={burst} metric="flow" />}
              className={BREAKDOWN_CARD_CLASS}
              align="end"
              openDelay={160}
            >
              <div className={cn("flex flex-col items-end leading-tight tabular-nums", HOVER_DIM)}>
                <span>{fmtSpeed(burst.flowTokensPerSec)}</span>
                {hasConcurrency(burst.concurrency) && (
                  <span className="text-[10px] text-muted-foreground">
                    {fmtConcurrency(burst.concurrency)}
                  </span>
                )}
              </div>
            </Hint>
          ) : (
            <EmptyDash />
          )}
        </td>
        <td className={TD_NUM}>
          {allTokensUnknown ? (
            <span className="inline-flex justify-end">
              <UnknownValue title={`${unknownCalls} 条调用 Token 用量未知，无法计算费用`} />
            </span>
          ) : allRunning ? (
            <EmptyDash />
          ) : (
            <Hint
              content={<BurstBreakdown burst={burst} metric="cost" />}
              className={BREAKDOWN_CARD_CLASS}
              align="end"
              openDelay={180}
            >
              <span className={cn("inline-flex justify-end", HOVER_DIM)}>
                <SplitCost usd={burst.costUsd} cny={burst.costCny} primary={primaryCur} />
              </span>
            </Hint>
          )}
        </td>
        <td className={cn(TD_BASE, "py-0 text-center")}>
          {burst.errors > 0 ? (
            <Hint
              className={BREAKDOWN_CARD_CLASS}
              align="end"
              openDelay={160}
              content={<BurstBreakdown burst={burst} metric="calls" />}
            >
              <div
                className={cn("flex min-h-[38px] w-full cursor-default items-center justify-center", HOVER_DIM)}
                onClick={(e) => e.stopPropagation()}
              >
                <span className="inline-flex items-center justify-center rounded-full bg-danger/10 px-2 py-px text-[11px] font-medium tabular-nums text-danger">
                  {fmtNumber(burst.errors)}
                </span>
              </div>
            </Hint>
          ) : (
            <EmptyDash className="opacity-65" />
          )}
        </td>
      </tr>

      {expanded && (
        <OthersBurstSteps
          burst={burst}
          range={range}
          dataScope={dataScope}
          visible={visible}
          refreshSec={refreshSec}
          showTime={showTime}
          compactTime={compactTime}
          colSpan={showTime ? 10 : 9}
        />
      )}
    </Fragment>
  );
}
