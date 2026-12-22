import { Fragment, type CSSProperties } from "react";
import { useQuery } from "@tanstack/react-query";
import { ChevronDown, ChevronRight } from "lucide-react";
import { api, type Range } from "@/api";
import type {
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
import { Hint } from "../ui/hint";
import { HitRatePill, StackBar, TtftPill } from "../ui/data-viz";
import { OdometerTokens, fmtDeltaTokens } from "../ui/odometer";
import { StatusDot, type StatusKind } from "../ui/status-dot";
import { EmptyDash, SplitCost, TD_BASE, TD_NUM, TR_CHILD, TR_ROW } from "../ui/data-table";
import { SourceDot } from "../SourceBadge";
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

/** 三个外部调用方在 Others 灰蓝色系内的微妙明度区分（F1 跨应用对比条可清晰区分，又不破坏中性语义） */
export function othersClientColor(client: string): string {
  switch (client) {
    case "SayIt":
      return "var(--src-others)";
    case "Folia":
      return "color-mix(in srgb, var(--src-others) 80%, var(--src-dsh))";
    case "GameHot":
      return "color-mix(in srgb, var(--src-others) 72%, var(--cds-text-muted))";
    default:
      return "var(--src-others)";
  }
}

function clientRoleLabel(client: string): string | undefined {
  switch (client) {
    case "SayIt":
      return "语音输入";
    case "Folia":
      return "音乐播放器";
    case "GameHot":
      return "游戏快报";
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
      className="flex min-w-0 items-baseline gap-1 font-mono text-[10.5px] tabular-nums text-muted-foreground"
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
  return {
    calls: m.calls,
    input: m.inputTokens,
    output: m.outputTokens,
    cacheRead: m.cacheReadTokens,
    cacheCreate: m.cacheCreateTokens,
    costUsd: m.costUsd,
    costCny: m.costCny,
    errors: m.errors,
    running: 0,
    cancelled: m.cancelled,
    totalDuration: m.totalDurationMs,
    speed: m.tokensPerSec,
    decode: m.decodeTokensPerSec,
    flow: m.flowTokensPerSec,
    flowOutput: m.outputTokens,
    flowActiveMs: m.flowActiveMs,
    concurrency: m.concurrency,
    ttft: m.avgTtftMs,
    ttftSum: m.ttftSumMs,
    ttftCount: m.ttftCount,
    models: [{ modelId: m.modelId, tokens: m.inputTokens + m.outputTokens }],
  };
}

function toModelGroups(models: OthersModelStats[]): BreakdownModelGroup[] {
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
      running: 0,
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
  return {
    calls: b.calls,
    input: b.inputTokens,
    output: b.outputTokens,
    cacheRead: b.cacheReadTokens,
    cacheCreate: b.cacheCreateTokens,
    costUsd: b.costUsd,
    costCny: b.costCny,
    errors: b.errors,
    running: 0,
    cancelled: b.cancelled,
    totalDuration: b.totalDurationMs,
    speed: b.tokensPerSec,
    decode: b.decodeTokensPerSec,
    flow: b.flowTokensPerSec,
    flowOutput: b.outputTokens,
    flowActiveMs: b.flowActiveMs,
    concurrency: b.concurrency,
    ttft: b.avgTtftMs,
    ttftSum: b.ttftSumMs,
    ttftCount: b.ttftCount,
    models: b.models.map((m) => ({ modelId: m.modelId, tokens: m.inputTokens + m.outputTokens })),
  };
}

function clientToBreakdownStats(c: OthersClientSummary): BreakdownStats {
  return {
    calls: c.calls,
    input: c.inputTokens,
    output: c.outputTokens,
    cacheRead: c.cacheReadTokens,
    cacheCreate: c.cacheCreateTokens,
    costUsd: c.costUsd,
    costCny: c.costCny,
    errors: c.errors,
    running: 0,
    cancelled: c.cancelled,
    totalDuration: c.totalDurationMs,
    speed: c.tokensPerSec,
    decode: c.decodeTokensPerSec,
    flow: c.flowTokensPerSec,
    flowOutput: c.outputTokens,
    flowActiveMs: c.flowActiveMs,
    concurrency: c.concurrency,
    ttft: c.avgTtftMs,
    ttftSum: c.ttftSumMs,
    ttftCount: c.ttftCount,
    models: c.models.map((m) => ({ modelId: m.modelId, tokens: m.inputTokens + m.outputTokens })),
  };
}

function mergeClientStats(clients: OthersClientSummary[]): BreakdownStats {
  let calls = 0;
  let errors = 0;
  let cancelled = 0;
  let input = 0;
  let output = 0;
  let cacheRead = 0;
  let cacheCreate = 0;
  let costUsd = 0;
  let costCny = 0;
  let totalDuration = 0;
  let flowActiveMs = 0;
  let ttftSum = 0;
  let ttftCount = 0;
  let speedOut = 0;
  let speedDur = 0;
  let decOut = 0;
  let decDur = 0;
  const modelMap = new Map<string, number>();

  for (const c of clients) {
    calls += c.calls;
    errors += c.errors;
    cancelled += c.cancelled;
    input += c.inputTokens;
    output += c.outputTokens;
    cacheRead += c.cacheReadTokens;
    cacheCreate += c.cacheCreateTokens;
    costUsd += c.costUsd;
    costCny += c.costCny;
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
    for (const m of c.models) {
      modelMap.set(m.modelId, (modelMap.get(m.modelId) ?? 0) + m.inputTokens + m.outputTokens);
    }
  }
  const models = [...modelMap.entries()]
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
    running: 0,
    cancelled,
    totalDuration,
    speed: speedDur > 0 ? speedOut / (speedDur / 1000) : null,
    decode: decDur > 0 ? decOut / (decDur / 1000) : null,
    flow: flowActiveMs > 0 ? speedOut / (flowActiveMs / 1000) : null,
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
  const primary: CostCurrency = isCnyCurrency(burst.currency) ? "cny" : "usd";
  const bucket: BreakdownBucket = {
    key: `others:${burst.client}`,
    tier: "main",
    source: "others",
    label: burst.client,
    color: othersClientColor(burst.client),
    meta: burst.kind === "session" ? "智能助手" : clientRoleLabel(burst.client),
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
      eyebrowScope={` · ${burst.client}${burst.kind === "session" ? " 智能助手" : " 波次"}`}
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
  const stats: BreakdownStats = {
    calls: 1,
    input: call.inputTokens,
    output: call.outputTokens,
    cacheRead: call.cacheReadTokens,
    cacheCreate: call.cacheCreateTokens,
    costUsd: call.costUsd,
    costCny: call.costCny,
    errors: call.status === "error" ? 1 : 0,
    running: 0,
    cancelled: call.status === "cancelled" ? 1 : 0,
    totalDuration: dur,
    speed: call.tokensPerSec,
    decode: call.decodeTokensPerSec,
    flow: call.tokensPerSec,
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
    label: call.client,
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
      eyebrowScope={` · ${call.client} 单步`}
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
  const buckets: BreakdownBucket[] = list.map((c) => ({
    key: `cli:${c.client}`,
    tier: "main",
    source: "others",
    label: c.client,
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
      eyebrowScope={focusClient ? ` · ${focusClient.client}` : " · 按调用方拆分"}
    />
  );
}

/* ==========================================================================
   方案 03 顶部轻筛选条（全部应用 / SayIt / Folia / GameHot + M2 脉冲刻度 + 仅含失败）
   ========================================================================== */

export function OthersFilterStrip({
  clients,
  totalCalls,
  totalErrors,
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
                className={cn(
                  "inline-flex h-6 items-center gap-1.5 rounded-full border px-2.5 text-[11px] transition-colors",
                  active
                    ? "border-src-others-border bg-src-others-soft font-medium text-src-others-text"
                    : "border-border/70 bg-transparent text-muted-foreground hover:bg-accent/60 hover:text-foreground",
                )}
              >
                <span>{c.client}</span>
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

function stepActionMeta(call: OthersCall, isSession: boolean) {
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
  const tools = call.tools ?? [];
  if (tools.length > 0) {
    const summary = tools
      .slice(0, 3)
      .map((t) => (t.count > 1 ? `${t.name} ×${t.count}` : t.name))
      .join(" · ");
    const more = tools.length > 3 ? ` +${tools.length - 3}` : "";
    return { primary: `${summary}${more}`, isMono: true, isErr: false };
  }
  if (isSession) return { primary: "智能助手推理回复", isMono: false, isErr: false };
  switch (call.client) {
    case "SayIt":
      return { primary: "语音润色 · 文本改写", isMono: false, isErr: false };
    case "Folia":
      return { primary: "曲目视觉主题与歌词分段", isMono: false, isErr: false };
    case "GameHot":
      return { primary: "游戏资讯提炼与去重", isMono: false, isErr: false };
    default:
      return { primary: "外部调用", isMono: false, isErr: false };
  }
}

function stepModelMeta(call: OthersCall): { text: string; tone: "muted" | "danger" | "warn"; title?: string } | null {
  if (call.status === "error") return { text: "失败", tone: "danger", title: call.errorMessage ?? "调用失败" };
  if (call.status === "cancelled") return { text: "取消", tone: "warn", title: "调用已取消" };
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
  s === "error" ? "error" : s === "cancelled" ? "cancelled" : "completed";

const callStatusLabel = (s: string) =>
  s === "error" ? "失败" : s === "cancelled" ? "取消" : "完成";

function OthersBurstSteps({
  burst,
  range,
  visible,
  refreshSec,
  showTime,
  compactTime,
  colSpan,
}: {
  burst: OthersBurst;
  range: Range;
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
      range.from ?? null,
      range.to ?? null,
      range.lastHours ?? null,
    ],
    queryFn: () =>
      api.othersBurstCalls(range, burst.client, burst.sessionId, burst.startedAt, burst.lastStartedAt),
    enabled: visible,
    refetchInterval: visible ? refreshSec * 1000 : false,
    refetchIntervalInBackground: true,
  });

  if (q.isPending && !q.data) {
    return (
      <tr className={cn(TR_CHILD, "bg-accent/15")}>
        <td colSpan={colSpan} className="px-8 py-2 text-[11px] text-muted-foreground">
          读取波次调用明细…
        </td>
      </tr>
    );
  }

  const calls = q.data ?? [];
  if (calls.length === 0) {
    return (
      <tr className={cn(TR_CHILD, "bg-accent/15")}>
        <td colSpan={colSpan} className="px-8 py-2 text-[11px] text-muted-foreground">
          该波次没有逐条记录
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
        const action = stepActionMeta(c, isSession);
        const meta = stepModelMeta(c);
        const totalTokens = c.inputTokens + c.outputTokens;
        return (
          <tr key={c.id} className={cn(TR_CHILD, "bg-accent/15")}>
            <td className={cn(TD_BASE, "max-w-0")}>
              <div className="flex min-w-0 items-center gap-1.5 pl-5">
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
                    <span className="min-w-0 flex-1 truncate font-mono text-[11px] text-foreground/75">
                      {action.primary}
                    </span>
                  </Hint>
                ) : (
                  <span
                    className={cn(
                      "min-w-0 flex-1 truncate text-[11.5px]",
                      c.status === "error"
                        ? "text-danger"
                        : c.status === "cancelled"
                          ? "text-warn"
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
                    className="inline-block max-w-full truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-foreground/90"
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
                <span className="flex w-full justify-center">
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
                <span className="flex w-full justify-center">
                  <HitRatePill
                    read={c.cacheReadTokens}
                    input={c.inputTokens}
                    write={c.cacheCreateTokens}
                  />
                </span>
              </Hint>
            </td>
            <td className={TD_NUM}>
              <Hint
                content={<CallBreakdown call={c} metric="tokens" maxMs={maxDur} />}
                className={BREAKDOWN_CARD_CLASS}
                align="end"
                openDelay={180}
              >
                <span className="inline-flex justify-end font-mono text-[11.5px] tabular-nums">
                  {fmtTokens(totalTokens)}
                </span>
              </Hint>
            </td>
            <td className={TD_NUM}>
              <Hint
                content={<CallBreakdown call={c} metric="speed" maxMs={maxDur} />}
                className={BREAKDOWN_CARD_CLASS}
                align="end"
                openDelay={160}
              >
                <div className="flex flex-col items-end leading-tight">
                  <span>{fmtSpeed(c.tokensPerSec)}</span>
                  <span className="text-[10px] text-muted-foreground">
                    解 {fmtSpeed(c.decodeTokensPerSec)}
                  </span>
                </div>
              </Hint>
            </td>
            <td className={TD_NUM}>
              <EmptyDash />
            </td>
            <td className={TD_NUM}>
              <Hint
                content={<CallBreakdown call={c} metric="cost" maxMs={maxDur} />}
                className={BREAKDOWN_CARD_CLASS}
                align="end"
                openDelay={180}
              >
                <span className="inline-flex justify-end">
                  <SplitCost singleCost={c.cost} singleCurrency={c.currency} />
                </span>
              </Hint>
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
  const totalTokens = burst.inputTokens + burst.outputTokens;
  const otherModelCount = Math.max(0, burst.models.length - 1);
  const clientColor = othersClientColor(burst.client);
  const primaryCur: CostCurrency = isCnyCurrency(burst.currency) ? "cny" : "usd";
  const span = fmtTimeSpan(burst.startedAt, burst.endedAt);

  return (
    <Fragment>
      <tr
        className={cn(TR_ROW, "cursor-pointer", expanded && "bg-accent/30")}
        onClick={onToggle}
      >
        <td className={cn(TD_BASE, "max-w-0")}>
          <div className="flex min-w-0 items-center gap-1.5">
            <span className="inline-flex w-3 shrink-0 items-center text-muted-foreground">
              {expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
            </span>
            <SourceDot source="others" active showTitle={false} className="shrink-0" />
            <span
              className="shrink-0 rounded bg-src-others-soft px-1.5 py-px font-mono text-[10px] font-medium text-src-others-text"
              title={`${burst.client}${clientRoleLabel(burst.client) ? ` · ${clientRoleLabel(burst.client)}` : ""}`}
            >
              {burst.client}
            </span>
            <span
              className="min-w-0 truncate text-[12.5px] font-semibold text-foreground"
              title={`${burst.client} · ${burst.title}\n${span} · ${fmtNumber(burst.calls)} 次调用`}
            >
              {burst.title}
            </span>
            {!showTime && (
              <span className="shrink-0 font-mono text-[10.5px] text-muted-foreground tabular-nums">
                {span}
              </span>
            )}
            <Hint
              className={BREAKDOWN_CARD_CLASS}
              openDelay={160}
              content={<BurstBreakdown burst={burst} metric="calls" />}
            >
              <span className="shrink-0 rounded-full bg-accent px-1.5 py-px text-[10px] text-muted-foreground tabular-nums transition-colors hover:text-foreground">
                {fmtNumber(burst.calls)}
              </span>
            </Hint>
            {burst.errors > 0 && (
              <span className="inline-flex shrink-0 items-center gap-1 text-[10px] text-danger tabular-nums">
                <StatusDot kind="error" />
                {burst.errors}
              </span>
            )}
          </div>
        </td>
        {showTime && (
          <td className={TD_BASE}>
            <TimeCellInline startedAt={burst.startedAt} compact={compactTime} />
          </td>
        )}
        <td className={cn(TD_BASE, "max-w-0")}>
          <div className="flex min-w-0 items-center gap-1">
            <Hint
              className={BREAKDOWN_CARD_CLASS}
              openDelay={200}
              content={<BurstBreakdown burst={burst} metric="model" />}
            >
              <span className="flex min-w-0 items-center gap-1">
                <span className="inline-block max-w-full truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                  {shortModelId(burst.primaryModel)}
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
          <Hint
            content={<BurstBreakdown burst={burst} metric="ttft" />}
            className={BREAKDOWN_CARD_CLASS}
            align="end"
            openDelay={180}
          >
            <span className="flex w-full justify-center">
              <TtftPill ms={burst.avgTtftMs} />
            </span>
          </Hint>
        </td>
        <td className={cn(TD_BASE, "text-center")}>
          <Hint
            content={<BurstBreakdown burst={burst} metric="hit" />}
            className={BREAKDOWN_CARD_CLASS}
            align="end"
            openDelay={180}
          >
            <span className="flex w-full justify-center">
              <HitRatePill
                read={burst.cacheReadTokens}
                input={burst.inputTokens}
                write={burst.cacheCreateTokens}
              />
            </span>
          </Hint>
        </td>
        <td ref={setTokenCellRef} className={TD_NUM}>
          <Hint
            content={<BurstBreakdown burst={burst} metric="tokens" />}
            className={BREAKDOWN_CARD_CLASS}
            align="end"
            openDelay={160}
          >
            <div className="flex w-full flex-col items-end gap-1">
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
        </td>
        <td ref={setSpeedCellRef} className={cn(TD_NUM, "relative overflow-visible")}>
          <Hint
            content={<BurstBreakdown burst={burst} metric="speed" />}
            className={BREAKDOWN_CARD_CLASS}
            align="end"
            openDelay={160}
          >
            <div className="flex flex-col items-end leading-tight">
              <span>{fmtSpeed(burst.tokensPerSec)}</span>
              <span className="text-[10px] text-muted-foreground">
                解 {fmtSpeed(burst.decodeTokensPerSec)}
              </span>
            </div>
          </Hint>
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
          {burst.flowTokensPerSec != null ? (
            <Hint
              content={<BurstBreakdown burst={burst} metric="flow" />}
              className={BREAKDOWN_CARD_CLASS}
              align="end"
              openDelay={160}
            >
              <div className="flex flex-col items-end leading-tight tabular-nums">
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
          <Hint
            content={<BurstBreakdown burst={burst} metric="cost" />}
            className={BREAKDOWN_CARD_CLASS}
            align="end"
            openDelay={180}
          >
            <span className="inline-flex justify-end">
              <SplitCost usd={burst.costUsd} cny={burst.costCny} primary={primaryCur} />
            </span>
          </Hint>
        </td>
      </tr>

      {expanded && (
        <OthersBurstSteps
          burst={burst}
          range={range}
          visible={visible}
          refreshSec={refreshSec}
          showTime={showTime}
          compactTime={compactTime}
          colSpan={showTime ? 9 : 8}
        />
      )}
    </Fragment>
  );
}
