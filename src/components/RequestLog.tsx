import { Fragment, useEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import { keepPreviousData, useInfiniteQuery } from "@tanstack/react-query";
import type { RequestGroup, RequestRow, SourceFilter } from "../../shared/types";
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
import { ChevronDown, ChevronRight, ScrollText } from "lucide-react";
import { Panel } from "./ui/panel";
import { Hint, HintText } from "./ui/hint";
import { SourceDot } from "./SourceBadge";
import { StatusDot, type StatusKind } from "./ui/status-dot";
import { HitRatePill, StackBar, Waterfall } from "./ui/data-viz";
import {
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
import { cn } from "@/lib/utils";

/** 每页根会话数；滚动到底自动追加下一页 */
const PAGE_SIZE = 15;

const isSubagentRow = (r: RequestRow) => r.taskType === "subagent_child";

const statusKind = (s: string): StatusKind =>
  s === "error" ? "error" : s === "cancelled" ? "cancelled" : s === "running" ? "running" : "completed";

const statusLabel = (s: string) =>
  s === "error" ? "失败" : s === "cancelled" ? "取消" : s === "running" ? "进行中" : "完成";

const pad2 = (n: number) => String(n).padStart(2, "0");

function Duration({ ms, withHours }: { ms: number | null | undefined; withHours: boolean }) {
  if (ms == null || !isFinite(ms)) return <span className="text-muted-foreground/50">—</span>;
  const total = Math.max(0, Math.round(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  return (
    <span className="inline-flex items-baseline tabular-nums">
      {withHours && <span className="inline-block w-[3ch] text-right">{h > 0 ? `${h}h` : ""}</span>}
      <span>{pad2(m)}m</span>
      <span>{pad2(s)}s</span>
    </span>
  );
}

/** 紧凑时间戳：默认 MM-DD HH:mm（省出 24px 给对话标题），完整秒数进悬停提示；极窄窗降级为 MM-DD */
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
  return clean || null;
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

type DurationCardData =
  | { kind: "request"; durationMs: number | null; ttftMs: number | null; maxMs: number; status: string }
  | { kind: "session"; totalMs: number; ttftSumMs: number; ttftCount: number; requests: number };

function DurationBreakdownCard({ data }: { data: DurationCardData }) {
  const session = data.kind === "session";
  const totalMs = session ? data.totalMs : data.durationMs;
  const ttftMs = session ? (data.ttftCount > 0 ? data.ttftSumMs : null) : data.ttftMs;
  const total = Math.max(totalMs ?? 0, 0);
  const done = total > 0;
  const ttft = !done || ttftMs == null ? null : Math.min(Math.max(ttftMs, 0), total);
  const decode = ttft == null ? null : Math.max(total - ttft, 0);
  const share = (v: number | null) => (v != null && total > 0 ? `${Math.round((v / total) * 100)}%` : "—");
  const avgTtft = session && data.ttftCount > 0 ? data.ttftSumMs / data.ttftCount : null;

  const footer = !done
    ? session
      ? "该会话没有耗时数据，无法拆分"
      : data.status === "running"
        ? "请求尚未完成，暂无耗时构成"
        : "该请求没有耗时数据，无法拆分"
    : ttft == null
      ? session
        ? "该会话缺少首 token 时间戳，无法拆分"
        : "该请求缺少首 token 时间戳，无法拆分"
      : session
        ? `按 ${data.requests} 条请求汇总${data.ttftCount < data.requests ? ` · ${data.ttftCount} 条有首 token 时间戳` : ""}`
        : `条长按 asinh 压缩 · 组内最长 ${fmtDuration(data.maxMs)}`;

  return (
    <div>
      <div className="text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
        {session ? `耗时构成 · ${data.requests} 条请求` : "耗时构成"}
      </div>
      <Waterfall
        durationMs={totalMs}
        ttftMs={ttftMs}
        maxMs={session ? Math.max(total, 1) : data.maxMs}
        className="mt-2 h-1.5"
      />
      <div className="mt-2.5 space-y-1 text-[11px]">
        <CardRow
          label="首 token"
          dot="bg-[var(--cds-gray-400)]"
          value={fmtDuration(ttft)}
          share={ttft == null ? undefined : share(ttft)}
        />
        <CardRow
          label="解码"
          dot="bg-clay"
          value={fmtDuration(decode)}
          share={decode == null ? undefined : share(decode)}
        />
        {session && <CardRow label="平均首 token" value={fmtDuration(avgTtft)} />}
        <CardRow label="总耗时" value={fmtDuration(totalMs)} />
      </div>
      <div className="mt-2 border-t border-border/50 pt-1.5 text-[9.5px] leading-snug text-muted-foreground/70">
        {footer}
      </div>
    </div>
  );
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
 * 确定性内容优先列宽分配（取代 cloneNode 同步回流 + 未达标前 30% 抽税）：
 * - 对话列优先拿到所有可用宽，直至达到宽裕可读上限（≥ 420px / 44% 宽），超出后余量才转为列间距；
 * - 展开任意会话或滚动追加下一页时，列宽零跳动。
 */
function computeRequestColumns(containerW: number, withHours: boolean) {
  const narrow = containerW < 820;
  const ultraNarrow = containerW < 720;
  const timeW = ultraNarrow ? 50 : 84;
  const modelW = narrow ? 126 : containerW >= 1120 ? 156 : 142;
  const durW = withHours ? 82 : 68;
  const hitW = 70;
  const tokW = narrow ? 84 : 94;
  const spdW = 68;
  const costW = 74;

  const fixedSum = timeW + modelW + durW + hitW + tokW + spdW + costW;
  const minTitle = 190;
  const floor = fixedSum + minTitle;

  if (containerW <= floor) {
    return {
      widths: [minTitle, timeW, modelW, durW, hitW, tokW, spdW, costW],
      colGap: 0,
      minWidth: containerW < floor ? floor : undefined,
      compactTime: ultraNarrow,
    };
  }

  const availTitle = containerW - fixedSum;
  // 宽裕目标：确保对话名在常规/宽屏都优先吃满，仅把超宽屏富裕空间转为舒适列间距
  const titleCap = Math.max(440, Math.round(containerW * 0.46));
  const titleW = Math.min(availTitle, titleCap);
  const extra = availTitle - titleW;
  const colGap = extra > 4 ? extra / 7 : 0;

  return {
    widths: [
      titleW,
      timeW + colGap,
      modelW + colGap,
      durW + colGap,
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

export function RequestLog({ range, source }: { range: Range; source: SourceFilter }) {
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const sentinelRef = useRef<HTMLDivElement>(null);
  const hostRef = useRef<HTMLDivElement>(null);
  const [containerW, setContainerW] = useState(960);

  // 切换范围/数据源时收起旧展开项
  useEffect(() => {
    setExpanded(new Set());
  }, [range.from, range.to, range.lastHours, source]);

  // 统一接入 TanStack Query（key 挂在 ["dashboard", "requests", ...] 下，与全局 invalidate 自动联动）
  const query = useInfiniteQuery({
    queryKey: [
      "dashboard",
      "requests",
      source,
      range.from ?? null,
      range.to ?? null,
      range.lastHours ?? null,
    ],
    initialPageParam: 1,
    queryFn: ({ pageParam }) => api.requests(range, pageParam, PAGE_SIZE, source),
    getNextPageParam: (lastPage) =>
      lastPage.page * lastPage.pageSize < lastPage.total ? lastPage.page + 1 : undefined,
    placeholderData: keepPreviousData,
  });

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

  const total = query.data?.pages[0]?.total ?? 0;
  const loading = query.isPending || query.isFetchingNextPage;
  const hasMore = Boolean(query.hasNextPage);
  const error = query.error ? String(query.error) : null;

  // 监听容器宽度（纯数值计算，零 DOM cloneNode）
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

  const withHours = useMemo(() => {
    let max = 0;
    for (const g of groups) {
      let sum = 0;
      for (const r of g.requests) {
        sum += r.durationMs ?? 0;
        max = Math.max(max, r.durationMs ?? 0);
      }
      max = Math.max(max, sum);
    }
    return max >= 3600_000;
  }, [groups]);

  const maxTotal = useMemo(
    () =>
      Math.max(
        1,
        ...groups.map((g) => g.requests.reduce((sum, r) => sum + r.inputTokens + r.outputTokens, 0)),
      ),
    [groups],
  );

  const layout = useMemo(
    () => computeRequestColumns(containerW, withHours),
    [containerW, withHours],
  );

  // 单源筛选下每行来源完全相同，自动隐去圆点释放额外宽度给对话名称
  const showSourceDot = source === "all";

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

  return (
    <Panel
      title="请求日志"
      sub={total > 0 ? `${fmtNumber(total)} 个会话 · 已加载 ${fmtNumber(groups.length)} 个` : undefined}
    >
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
              <th className={TH_NUM}>耗时</th>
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
              return (
                <Fragment key={g.sessionId}>
                  <tr
                    className={cn(TR_ROW, "cursor-pointer", open && "bg-accent/30")}
                    onClick={() => toggleGroup(g.sessionId)}
                  >
                    <td className={cn(TD_BASE, "max-w-0")}>
                      <div className="flex min-w-0 items-center gap-1.5">
                        <span className="inline-flex w-3 shrink-0 items-center text-muted-foreground">
                          {open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                        </span>
                        {showSourceDot && <SourceDot source={g.source} active className="shrink-0" />}
                        <span
                          data-req-title
                          className="min-w-0 flex-1 truncate text-[12.5px] font-semibold"
                          title={g.title ? `${g.title}${g.project ? `\n项目：${g.project}` : ""}` : g.sessionId}
                        >
                          {g.title ?? "(无标题会话)"}
                        </span>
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
                        <span className="text-muted-foreground/50">—</span>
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
                            <span className="min-w-0 truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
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
                    <td className={TD_NUM}>
                      <Hint
                        content={
                          <DurationBreakdownCard
                            data={{
                              kind: "session",
                              totalMs: s.totalDuration,
                              ttftSumMs: s.ttftSum,
                              ttftCount: s.ttftCount,
                              requests: s.calls,
                            }}
                          />
                        }
                        className="w-[200px]"
                        align="end"
                        openDelay={180}
                      >
                        <div className="flex w-full flex-col items-end leading-tight">
                          <span className="text-[11.5px] text-muted-foreground">
                            <Duration ms={s.totalDuration} withHours={withHours} />
                          </span>
                          <span className="text-[10px] text-muted-foreground">首 {fmtSeconds(s.ttft)}</span>
                        </div>
                      </Hint>
                    </td>
                    <td className={cn(TD_BASE, "text-center")}>
                      <HitRatePill read={s.cacheRead} input={s.input} write={s.cacheCreate} />
                    </td>
                    <td className={TD_NUM}>
                      <div className="flex w-full flex-col items-end gap-1">
                        <span>{fmtTokens(s.input + s.output)}</span>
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
                    <td className={TD_NUM}>
                      <div className="flex flex-col items-end leading-tight">
                        <span>{fmtSpeed(s.speed)}</span>
                        <span className="text-[10px] text-muted-foreground">解 {fmtSpeed(s.decode)}</span>
                      </div>
                    </td>
                    <td className={TD_NUM}>
                      <SplitCost usd={s.costUsd} cny={s.costCny} />
                    </td>
                  </tr>

                  {open &&
                    g.requests.map((r, i) => {
                      const child = isSubagentRow(r);
                      const tokenTotal = r.inputTokens + r.outputTokens;
                      const agentName = shortAgentName(r.agent);
                      return (
                        <tr key={r.id} className={cn(TR_CHILD, child && "bg-accent/15")}>
                          <td className={cn(TD_BASE, "max-w-0")}>
                            <div className={cn("flex min-w-0 items-center gap-1.5", child ? "pl-5" : "pl-3")}>
                              {child && <span className="h-3.5 w-px shrink-0 bg-clay/45" aria-hidden />}
                              <StatusDot kind={statusKind(r.status)} title={statusLabel(r.status)} />
                              <span className="shrink-0 font-mono text-[10px] text-muted-foreground/80 tabular-nums">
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
                              {agentName && (
                                <span
                                  className="min-w-0 truncate rounded bg-accent/60 px-1.5 py-px font-mono text-[10px] text-muted-foreground"
                                  title={r.agent ?? undefined}
                                >
                                  {agentName}
                                </span>
                              )}
                              {child && (
                                <span className="shrink-0 text-[10px] text-muted-foreground/75">子智能体</span>
                              )}
                            </div>
                          </td>
                          <td className={TD_BASE}>
                            <TimeCell startedAt={r.startedAt} compact={layout.compactTime} />
                          </td>
                          <td className={cn(TD_BASE, "max-w-0")}>
                            <span
                              className="block truncate rounded bg-accent/70 px-1.5 py-0.5 font-mono text-[10px] text-foreground/90"
                              title={r.modelId}
                            >
                              {shortModelId(r.modelId)}
                            </span>
                          </td>
                          <td className={TD_NUM}>
                            <Hint
                              content={
                                <DurationBreakdownCard
                                  data={{
                                    kind: "request",
                                    durationMs: r.durationMs,
                                    ttftMs: r.timeToFirstTokenMs,
                                    maxMs: s.maxDuration,
                                    status: r.status,
                                  }}
                                />
                              }
                              className="w-[200px]"
                              align="end"
                              openDelay={180}
                            >
                              <div className="flex w-full flex-col items-end leading-tight">
                                <span className="text-[11.5px]">
                                  <Duration ms={r.durationMs} withHours={withHours} />
                                </span>
                                <span className="text-[10px] text-muted-foreground">
                                  首 {fmtSeconds(r.timeToFirstTokenMs)}
                                </span>
                              </div>
                            </Hint>
                          </td>
                          <td className={cn(TD_BASE, "text-center")}>
                            <HitRatePill
                              read={r.cacheReadTokens}
                              input={r.inputTokens}
                              write={r.cacheCreateTokens}
                            />
                          </td>
                          <td className={TD_NUM}>{fmtTokens(tokenTotal)}</td>
                          <td className={TD_NUM}>
                            <div className="flex flex-col items-end leading-tight">
                              <span>{fmtSpeed(r.tokensPerSec)}</span>
                              <span className="text-[10px] text-muted-foreground">解 {fmtSpeed(r.decodeTokensPerSec)}</span>
                            </div>
                          </td>
                          <td className={TD_NUM}>
                            <SplitCost singleCost={r.cost} singleCurrency={r.currency} />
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
            {!query.isPending && groups.length === 0 && !error && emptyState("该时间范围内没有数据", true)}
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
