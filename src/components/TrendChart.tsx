import { useEffect, useMemo, useRef, useState } from "react";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { ArrowUpRight, Loader2, X } from "lucide-react";
import {
  CartesianGrid,
  ComposedChart,
  Line,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import type { MonthPoint, TrendGranularity, TrendPoint } from "../../shared/types";
import { api } from "../api";
import { dashboardKeys, dashboardViewKey } from "../data/dashboard";
import type { DashboardRequest } from "../data/requests";
import { fmtCostRaw, fmtHitRatePct, fmtSeconds, fmtShare, fmtSpeed, fmtTokens } from "../format";
import { useChartPalette } from "../hooks/useChartPalette";
import {
  SOURCE_ORDER,
  isSourceId,
  sourceColorHex,
  sourceColorVar,
  sourceLabel,
} from "../lib/sourceRegistry";
import {
  GRANULARITY_SUB_LABEL,
  bucketToTimeRange,
  describeAxisBucket,
  fmtAxisTickCompact,
  fmtBucketTooltip,
  inferGranularity,
  resolveGranularityConfig,
  resolveSnapshotBounds,
  rollupTrendPoints,
} from "../lib/trendGranularity";
import { useResolvedTheme } from "../theme";
import type { RequestLogDrillFilter } from "./RequestLog";
import { ChartMetric, ChartMetricsStrip } from "./ui/chart-metrics";
import { ChartTip } from "./ui/chart-tip";
import { FluidBarChart, type FluidBarItem } from "./ui/fluid-bar-chart";
import { HintCard } from "./ui/hint";
import { Panel } from "./ui/panel";
import { Segmented } from "./ui/segmented";
import { cn } from "@/lib/utils";

type View = "tokens" | "cost" | "speed" | "flow" | "decodeSpeed" | "ttft" | "hitRate";

const SEG = [
  { value: "tokens", label: "Token" },
  { value: "cost", label: "费用" },
  { value: "speed", label: "总速度" },
  { value: "decodeSpeed", label: "解码速度" },
  { value: "flow", label: "流速" },
  { value: "ttft", label: "首字" },
  { value: "hitRate", label: "命中率" },
] as const;

type TrendRow = (TrendPoint | MonthPoint) & {
  tickLabel: string;
  tipLabel: string;
};

const UNIT_BY_GRAIN: Record<TrendGranularity, string> = {
  hour: "小时",
  day: "天",
  week: "周",
  month: "月",
};

/** 按固定身份顺序排列来源，未知来源追加在末尾 */
function orderSources(ids: Iterable<string>): string[] {
  const present = new Set(ids);
  const out: string[] = [];
  for (const id of SOURCE_ORDER) {
    if (present.has(id)) {
      out.push(id);
      present.delete(id);
    }
  }
  for (const id of [...present].sort()) out.push(id);
  return out;
}

export function TrendChart({
  points,
  monthly,
  request,
  dataUpdatedAt = 0,
  onDrillToLog,
}: {
  points: TrendPoint[];
  monthly?: MonthPoint[];
  request?: DashboardRequest;
  dataUpdatedAt?: number;
  onDrillToLog?: (filter: RequestLogDrillFilter) => void;
}) {
  const theme = useResolvedTheme();
  const palette = useChartPalette();
  const [view, setView] = useState<View>("tokens");
  const [grainOverride, setGrainOverride] = useState<TrendGranularity | null>(null);
  const [hoveredSource, setHoveredSource] = useState<string | null>(null);
  const lineWrapRef = useRef<HTMLDivElement>(null);
  const [pinnedLine, setPinnedLine] = useState<{
    bucket: string;
    tipLabel: string;
    x: number;
    y: number;
    entries: Array<{ id: string; label: string; color: string; value: number }>;
  } | null>(null);

  const isBar = view === "tokens" || view === "cost";
  const snapshotBounds = useMemo(
    () => resolveSnapshotBounds(request?.range, dataUpdatedAt),
    [request?.range, dataUpdatedAt],
  );

  const drillBucket = (bucket: string, sourceId?: string) => {
    if (!onDrillToLog) return;
    const timeRange = bucketToTimeRange(bucket, snapshotBounds);
    if (!timeRange) return;
    const src =
      sourceId && isSourceId(sourceId) && request?.source === "all" ? sourceId : undefined;
    setPinnedLine(null);
    onDrillToLog({
      timeRange,
      sourceOverride: src,
      label: src ? `${sourceLabel(src)} · ${timeRange.label}` : timeRange.label,
    });
  };

  const rangeKey = request ? dashboardViewKey(request) : "";
  useEffect(() => {
    setGrainOverride(null);
    setHoveredSource(null);
    setPinnedLine(null);
  }, [rangeKey]);

  // 折线钉选卡片：点图外或按 Esc 关闭
  useEffect(() => {
    if (!pinnedLine) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (target && lineWrapRef.current?.contains(target)) return;
      setPinnedLine(null);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setPinnedLine(null);
    };
    document.addEventListener("pointerdown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [pinnedLine]);

  const defaultBuckets = useMemo(() => points.map((p) => p.bucket), [points]);
  const granCfg = useMemo(
    () => resolveGranularityConfig(request, defaultBuckets),
    [request, defaultBuckets],
  );
  const effectiveGrain: TrendGranularity =
    grainOverride && granCfg.options.some((o) => o.value === grainOverride)
      ? grainOverride
      : granCfg.defaultGranularity;

  // 日 → 周 / 月由前端直接归并，切换瞬时完成且不触发额外后端查询
  const localRolledPoints = useMemo<TrendPoint[] | null>(() => {
    if (effectiveGrain !== "week" && effectiveGrain !== "month") return null;
    if (granCfg.defaultGranularity !== "day") return null;
    return rollupTrendPoints(points, effectiveGrain);
  }, [effectiveGrain, granCfg.defaultGranularity, points]);

  const needsCustomQuery = Boolean(
    request && effectiveGrain !== granCfg.defaultGranularity && !localRolledPoints,
  );

  const customQuery = useQuery({
    queryKey: request
      ? dashboardKeys.trendGrain("trend", request, effectiveGrain)
      : ["dashboard", "trend", "idle"],
    queryFn: () =>
      api.trend(request!.range, request!.source, effectiveGrain, request!.dataScope),
    enabled: needsCustomQuery,
    placeholderData: keepPreviousData,
    refetchOnWindowFocus: false,
  });

  // 跟随主面板刷新同步按需粒度数据（不新增独立定时器，隐藏托盘时零后台活动）
  const refetchCustomTrend = customQuery.refetch;
  const lastSyncRef = useRef(dataUpdatedAt);
  useEffect(() => {
    if (dataUpdatedAt && dataUpdatedAt !== lastSyncRef.current) {
      lastSyncRef.current = dataUpdatedAt;
      if (needsCustomQuery) void refetchCustomTrend();
    }
  }, [dataUpdatedAt, needsCustomQuery, refetchCustomTrend]);

  const rawPoints = useMemo<Array<TrendPoint | MonthPoint>>(() => {
    if (localRolledPoints) return localRolledPoints;
    if (!needsCustomQuery) return points;
    if (customQuery.data) return customQuery.data;
    // 月粒度加载首帧直接借用主快照里的 monthly 兜底，避免闪烁
    if (effectiveGrain === "month" && monthly && monthly.length > 0) return monthly;
    return points;
  }, [localRolledPoints, needsCustomQuery, customQuery.data, effectiveGrain, monthly, points]);

  const activeGrain = useMemo<TrendGranularity>(() => {
    if (rawPoints.length > 0) return inferGranularity(rawPoints[0].bucket);
    return effectiveGrain;
  }, [rawPoints, effectiveGrain]);

  const data = useMemo<TrendRow[]>(
    () =>
      rawPoints.map((p, i) => ({
        ...p,
        tickLabel: fmtAxisTickCompact(p.bucket, i > 0 ? rawPoints[i - 1].bucket : undefined),
        tipLabel: fmtBucketTooltip(p.bucket),
      })),
    [rawPoints],
  );

  const fmtBar = view === "cost" ? fmtCostRaw : fmtTokens;

  // 方向 A 静态柔焦融合柱数据（Token 与 费用 共用）+ 顶部摘要指标 + 来源图例汇总
  const {
    fluidItems,
    grandTotal,
    activeBuckets,
    peakBucket,
    sourceSummary,
    rowByKey,
    mom,
    hasAnyTokens,
  } = useMemo(() => {
    const srcTotals = new Map<string, number>();
    const map = new Map<string, TrendRow>();
    let grand = 0;
    let activeCount = 0;
    let bestRow: TrendRow | null = null;
    let bestTotal = 0;
    let totalTokensAll = 0;

    const items: FluidBarItem[] = data.map((d) => {
      const bucketTokens = d.inputTokens + d.outputTokens;
      totalTokensAll += bucketTokens;
      const total = view === "cost" ? d.cost : bucketTokens;

      const bySource: Record<string, number> = {};
      if (view === "cost") {
        if (d.sources) {
          for (const [k, v] of Object.entries(d.sources)) {
            if (v.cost > 0) bySource[k] = v.cost;
          }
        }
      } else if (d.bySource) {
        for (const [k, v] of Object.entries(d.bySource)) {
          if (v > 0) bySource[k] = v;
        }
      } else if (d.sources) {
        for (const [k, v] of Object.entries(d.sources)) {
          if (v.tokens > 0) bySource[k] = v.tokens;
        }
      }

      grand += total;
      if (total > 0) activeCount += 1;
      if (total > bestTotal) {
        bestTotal = total;
        bestRow = d;
      }
      map.set(d.bucket, d);
      for (const [k, v] of Object.entries(bySource)) {
        if (v > 0) srcTotals.set(k, (srcTotals.get(k) ?? 0) + v);
      }

      return {
        key: d.bucket,
        label: d.tickLabel,
        axisMeta: describeAxisBucket(d.bucket),
        total,
        bySource,
        peakLabel: view === "cost" ? fmtCostRaw(total) : fmtTokens(total),
      };
    });

    const summary = orderSources(srcTotals.keys())
      .filter((id) => (srcTotals.get(id) ?? 0) > 0)
      .map((id) => ({
        id,
        label: sourceLabel(id),
        color: sourceColorVar(id),
        value: srcTotals.get(id) ?? 0,
      }));

    // 按月时计算末两月环比
    let momPct: number | null = null;
    if (activeGrain === "month" && data.length >= 2) {
      const last = data[data.length - 1];
      const prev = data[data.length - 2];
      const prevTotal = view === "cost" ? prev.cost : prev.inputTokens + prev.outputTokens;
      const lastTotal = view === "cost" ? last.cost : last.inputTokens + last.outputTokens;
      if (prevTotal > 0) momPct = ((lastTotal - prevTotal) / prevTotal) * 100;
    }

    return {
      fluidItems: items,
      grandTotal: grand,
      activeBuckets: activeCount,
      peakBucket: bestRow ? { label: (bestRow as TrendRow).tipLabel, total: bestTotal } : null,
      sourceSummary: summary,
      rowByKey: map,
      mom: momPct,
      hasAnyTokens: totalTokensAll > 0,
    };
  }, [data, activeGrain, view]);

  const isTtft = view === "ttft";
  const isHitRate = view === "hitRate";
  const isSpeedView = view === "speed" || view === "flow" || view === "decodeSpeed";
  const lineName =
    view === "speed"
      ? "总速度"
      : view === "flow"
        ? "流速"
        : view === "decodeSpeed"
          ? "解码速度"
          : view === "ttft"
            ? "首字"
            : "命中率";
  const fmtLineValue = (v: number) =>
    isHitRate ? fmtHitRatePct(v) : isTtft ? fmtSeconds(v) : `${fmtSpeed(v)} tok/s`;

  // 按 Agent 拆分的折线数据与顶部摘要（总速度 / 解码速度 / 首字 / 命中率）
  const { speedSources, speedRows, speedPeak, speedActiveBuckets, hitRateOverall } = useMemo(() => {
    if (isBar) {
      return {
        speedSources: [] as string[],
        speedRows: [] as Array<Record<string, string | number | null>>,
        speedPeak: null as { value: number; source: string; label: string } | null,
        speedActiveBuckets: 0,
        hitRateOverall: null as number | null,
      };
    }

    const lineKey =
      view === "speed"
        ? "tokensPerSec"
        : view === "flow"
          ? "flowTokensPerSec"
          : view === "decodeSpeed"
            ? "decodeTokensPerSec"
            : view === "ttft"
              ? "avgTtftMs"
              : "cacheHitRate";
    const allowZero = view === "ttft" || view === "hitRate";
    const valid = (v: number | null | undefined): v is number =>
      v != null && Number.isFinite(v) && (allowZero ? v >= 0 : v > 0);

    const activeSet = new Set<string>();
    let totalCacheRead = 0;
    let totalPrompt = 0;
    for (const d of data) {
      if (!d.sources) continue;
      for (const [id, stat] of Object.entries(d.sources)) {
        const v = stat[lineKey];
        if (valid(v)) {
          activeSet.add(id);
        }
        if (view === "hitRate" && (stat.promptTokens ?? 0) > 0) {
          totalCacheRead += stat.cacheReadTokens ?? 0;
          totalPrompt += stat.promptTokens ?? 0;
        }
      }
    }
    const sources = orderSources(activeSet);

    let bestVal = -1;
    let bestSource = "";
    let bestLabel = "";
    let activeCount = 0;

    const rows = data.map((d) => {
      const row: Record<string, string | number | null> = {
        bucket: d.bucket,
        tickLabel: d.tickLabel,
        tipLabel: d.tipLabel,
      };
      let bucketHasVal = false;
      for (const id of sources) {
        const raw = d.sources?.[id]?.[lineKey];
        const v = valid(raw) ? raw : null;
        row[id] = v;
        if (v != null) {
          bucketHasVal = true;
          if (v > bestVal) {
            bestVal = v;
            bestSource = id;
            bestLabel = d.tipLabel;
          }
        }
      }
      if (bucketHasVal) activeCount += 1;
      return row;
    });

    return {
      speedSources: sources,
      speedRows: rows,
      speedPeak: bestVal >= 0 ? { value: bestVal, source: bestSource, label: bestLabel } : null,
      speedActiveBuckets: activeCount,
      hitRateOverall:
        view === "hitRate" && totalPrompt > 0
          ? Math.min(100, Math.max(0, (totalCacheRead / totalPrompt) * 100))
          : null,
    };
  }, [isBar, data, view]);

  // 孤立点可见性：左右相邻桶均为空时绘制圆点，避免低频 Agent 断续使用时数据点隐身
  const isolatedDotOf = (color: string, sourceId: string, opacity: number, radius: number): ((p: any) => any) =>
    (p: any) => {
      const idx: number = p.index;
      const v = speedRows[idx]?.[sourceId];
      if (v == null || !Number.isFinite(p.cx) || !Number.isFinite(p.cy)) return null;
      const prev = idx > 0 ? speedRows[idx - 1]?.[sourceId] : null;
      const next = idx < speedRows.length - 1 ? speedRows[idx + 1]?.[sourceId] : null;
      if (prev != null || next != null) return null;
      return (
        <circle
          key={`${sourceId}-${idx}`}
          cx={p.cx}
          cy={p.cy}
          r={radius}
          fill={color}
          fillOpacity={opacity}
          stroke="none"
        />
      );
    };

  const grainFetching = needsCustomQuery && customQuery.isFetching;
  const maxBarWidth = activeGrain === "month" || activeGrain === "week" ? 50 : 44;

  return (
    <Panel
      title={
        <span className="inline-flex items-center gap-1.5">
          <span>Agent 用量趋势</span>
          <span className="font-normal text-muted-foreground">
            {GRANULARITY_SUB_LABEL[activeGrain]}
            {!isBar ? " · 折线" : ""}
          </span>
          {grainFetching && <Loader2 size={12} className="animate-spin text-muted-foreground" />}
        </span>
      }
      actions={
        <div className="flex flex-wrap items-center gap-2">
          {granCfg.options.length > 1 && (
            <Segmented
              value={effectiveGrain}
              options={granCfg.options}
              onChange={(next) => {
                setGrainOverride(next === granCfg.defaultGranularity ? null : next);
                setHoveredSource(null);
                setPinnedLine(null);
              }}
            />
          )}
          <Segmented
            value={view}
            options={SEG}
            onChange={(next) => {
              setView(next);
              setHoveredSource(null);
              setPinnedLine(null);
            }}
          />
        </div>
      }
    >
      {!isBar ? (
        speedSources.length === 0 ? (
          <div className="px-2 py-12 text-center text-[13px] text-muted-foreground">
            {view === "flow"
              ? "该时间范围内暂无流速数据"
              : view === "decodeSpeed"
                ? "该时间范围内暂无解码速度数据"
                : view === "ttft"
                  ? "该时间范围内暂无首字数据"
                  : view === "hitRate"
                    ? "该时间范围内暂无命中率数据"
                    : "该时间范围内没有速度数据"}
          </div>
        ) : (
          <>
            <ChartMetricsStrip>
              <ChartMetric label="统计 Agent" value={`${speedSources.length} 项`} />
              {isHitRate && hitRateOverall != null && (
                <ChartMetric label="区间均值" value={fmtHitRatePct(hitRateOverall)} />
              )}
              {speedPeak && (
                <ChartMetric
                  label="单桶峰值"
                  value={fmtLineValue(speedPeak.value)}
                  hint={`${sourceLabel(speedPeak.source)} · ${speedPeak.label}`}
                />
              )}
              <ChartMetric
                label={`有效${UNIT_BY_GRAIN[activeGrain]}`}
                value={`${speedActiveBuckets} / ${data.length}`}
              />
            </ChartMetricsStrip>
            <div ref={lineWrapRef} className="relative px-1">
              <ResponsiveContainer width="100%" height={286}>
                <ComposedChart
                  data={speedRows}
                  margin={{ top: 14, right: 48, bottom: 8, left: 0 }}
                  className={onDrillToLog ? "cursor-pointer" : undefined}
                  onClick={(state: any) => {
                    const idx = state?.activeTooltipIndex;
                    if (typeof idx !== "number" || idx < 0 || idx >= speedRows.length) {
                      setPinnedLine(null);
                      return;
                    }
                    const row = speedRows[idx];
                    const bucket = String(row.bucket ?? "");
                    if (!bucket) return;
                    const entries = speedSources
                      .map((id) => ({
                        id,
                        label: sourceLabel(id),
                        color: sourceColorVar(id),
                        value: typeof row[id] === "number" ? (row[id] as number) : null,
                      }))
                      .filter(
                        (e): e is { id: string; label: string; color: string; value: number } =>
                          e.value != null && (isTtft || isHitRate ? e.value >= 0 : e.value > 0),
                      )
                      .sort((a, b) => b.value - a.value);

                    if (pinnedLine && pinnedLine.bucket === bucket) {
                      if (entries.length > 0 && onDrillToLog) {
                        drillBucket(bucket);
                      } else {
                        setPinnedLine(null);
                      }
                      return;
                    }
                    const coord = state?.activeCoordinate as { x?: number; y?: number } | undefined;
                    setPinnedLine({
                      bucket,
                      tipLabel: String(row.tipLabel ?? bucket),
                      x: typeof coord?.x === "number" ? coord.x : 120,
                      y: typeof coord?.y === "number" ? coord.y : 48,
                      entries,
                    });
                  }}
                >
                  <CartesianGrid stroke={palette.grid} strokeDasharray="2 6" strokeOpacity={0.65} vertical={false} />
                  <XAxis
                    dataKey="tickLabel"
                    tick={{ fill: palette.tick, fontSize: 11 }}
                    tickLine={false}
                    axisLine={{ stroke: palette.grid }}
                    minTickGap={24}
                  />
                  <YAxis
                    domain={isHitRate ? [0, 100] : undefined}
                    ticks={isHitRate ? [0, 25, 50, 75, 100] : undefined}
                    allowDecimals={isSpeedView ? false : undefined}
                    tickFormatter={(v) =>
                      isHitRate ? `${Math.round(v)}%` : isTtft ? fmtSeconds(v) : fmtSpeed(v)
                    }
                    tick={{ fill: palette.tick, fontSize: 11 }}
                    tickLine={false}
                    axisLine={false}
                    width={56}
                  />
                  <Tooltip
                    cursor={{ stroke: palette.tick, strokeDasharray: "4 4", strokeOpacity: 0.6 }}
                    content={({ active, payload }) => {
                      if (pinnedLine) return null;
                      const row = payload?.[0]?.payload as { tipLabel?: string } | undefined;
                      const rows = (payload ?? [])
                        .filter((p: any) => p.value != null)
                        .sort((a: any, b: any) => b.value - a.value)
                        .map((p: any) => ({
                          key: p.name,
                          color: p.stroke ?? p.color ?? p.fill,
                          name: p.name,
                          value: fmtLineValue(p.value),
                        }));
                      return <ChartTip active={active} label={row?.tipLabel} rows={rows} />;
                    }}
                  />
                  {speedSources.map((id) => {
                    const color = sourceColorHex(id, theme);
                    const dimmed = hoveredSource != null && hoveredSource !== id;
                    const opacity = dimmed ? 0.2 : 0.95;
                    return (
                      <Line
                        key={id}
                        type="monotone"
                        dataKey={(row: any) => row[id]}
                        name={sourceLabel(id)}
                        stroke={color}
                        strokeWidth={hoveredSource === id ? 2.4 : 1.75}
                        strokeOpacity={opacity}
                        dot={isolatedDotOf(color, id, opacity, hoveredSource === id ? 3.5 : 3)}
                        activeDot={{ r: 3.5, fill: color, stroke: "var(--cds-bg-surface)", strokeWidth: 1.5 }}
                        isAnimationActive={false}
                      />
                    );
                  })}
                </ComposedChart>
              </ResponsiveContainer>
              {pinnedLine && (() => {
                const wrapW = lineWrapRef.current?.clientWidth ?? 640;
                const cardW = 240;
                const left = Math.max(
                  8,
                  Math.min(
                    wrapW - cardW - 8,
                    pinnedLine.x + 14 + cardW <= wrapW - 8 ? pinnedLine.x + 14 : pinnedLine.x - cardW - 14,
                  ),
                );
                const top = Math.max(8, Math.min(110, pinnedLine.y - 12));
                const canDrill = Boolean(onDrillToLog && pinnedLine.entries.length > 0);
                const canDrillSingleSource = Boolean(canDrill && request?.source === "all" && pinnedLine.entries.length > 1);
                return (
                  <>
                    <div
                      aria-hidden
                      className="pointer-events-none absolute bottom-9 top-3.5 w-px border-l border-dashed border-clay/65"
                      style={{ left: pinnedLine.x + 4 }}
                    />
                    <div
                      data-line-tip=""
                      className="pointer-events-auto absolute z-30"
                      style={{ left, top }}
                    >
                      <div className="heat-tip-in">
                        <HintCard className="relative w-[240px]">
                          <button
                            type="button"
                            onClick={() => setPinnedLine(null)}
                            aria-label="关闭详情"
                            className="absolute right-1.5 top-1.5 inline-flex size-5 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
                          >
                            <X size={12} />
                          </button>
                          <div className="pr-5 text-[10.5px] font-medium text-muted-foreground">
                            {pinnedLine.tipLabel} · {lineName}
                          </div>
                          {pinnedLine.entries.length > 0 ? (
                            <div className="mt-2 space-y-0.5 border-t border-border/50 pt-1.5">
                              {pinnedLine.entries.map((entry) =>
                                canDrillSingleSource ? (
                                  <button
                                    key={entry.id}
                                    type="button"
                                    onClick={() => drillBucket(pinnedLine.bucket, entry.id)}
                                    title={`查看 ${entry.label} 在 ${pinnedLine.tipLabel} 的请求日志`}
                                    className="group/row flex w-full items-center gap-1.5 rounded-md px-1 py-0.5 text-left text-[11px] transition-colors hover:bg-accent/70"
                                  >
                                    <span className="size-2 shrink-0 rounded-full" style={{ background: entry.color }} />
                                    <span className="min-w-0 truncate text-muted-foreground group-hover/row:text-foreground">
                                      {entry.label}
                                    </span>
                                    <span className="ml-auto shrink-0 font-mono tabular-nums text-foreground">
                                      {fmtLineValue(entry.value)}
                                    </span>
                                    <ArrowUpRight
                                      size={11}
                                      className="shrink-0 text-muted-foreground opacity-0 transition-opacity group-hover/row:opacity-100"
                                    />
                                  </button>
                                ) : (
                                  <div key={entry.id} className="flex items-center gap-1.5 py-0.5 text-[11px]">
                                    <span className="size-2 shrink-0 rounded-full" style={{ background: entry.color }} />
                                    <span className="min-w-0 truncate text-muted-foreground">{entry.label}</span>
                                    <span className="ml-auto shrink-0 font-mono tabular-nums text-foreground">
                                      {fmtLineValue(entry.value)}
                                    </span>
                                  </div>
                                ),
                              )}
                            </div>
                          ) : (
                            <div className="mt-2 border-t border-border/50 pt-2 text-[11px] text-muted-foreground">
                              该时段无{isHitRate ? "命中率" : isTtft ? "首字" : view === "flow" ? "流速" : "速度"}数据
                            </div>
                          )}
                          {canDrill && (
                            <button
                              type="button"
                              data-drill-action=""
                              onClick={() => drillBucket(pinnedLine.bucket)}
                              className="mt-2 flex w-full items-center justify-between gap-1.5 rounded-md border border-border/60 bg-accent/55 px-2 py-1 text-[10.5px] font-medium text-foreground transition-colors hover:border-clay/40 hover:bg-clay/12 hover:text-clay"
                            >
                              <span className="truncate">再点一次或点此查看日志</span>
                              <ArrowUpRight size={12} className="shrink-0 opacity-80" />
                            </button>
                          )}
                        </HintCard>
                      </div>
                    </div>
                  </>
                );
              })()}
            </div>
            <div className="mt-1.5 flex flex-wrap items-center gap-x-3 gap-y-1 px-2 text-[11.5px] text-muted-foreground">
              {speedSources.map((id) => {
                const active = hoveredSource === id;
                const dimmed = hoveredSource != null && !active;
                return (
                  <button
                    key={id}
                    type="button"
                    onMouseEnter={() => setHoveredSource(id)}
                    onMouseLeave={() => setHoveredSource(null)}
                    className={cn(
                      "inline-flex items-center gap-1.5 rounded px-1 py-0.5 transition-opacity hover:text-foreground",
                      dimmed && "opacity-40",
                      active && "text-foreground",
                    )}
                  >
                    <span className="size-2 shrink-0 rounded-full" style={{ background: sourceColorVar(id) }} />
                    <span>{sourceLabel(id)}</span>
                  </button>
                );
              })}
              {(view === "decodeSpeed" || view === "ttft") && speedSources.includes("antigravity") && (
                <span className="ml-auto text-[11px] text-muted-foreground/75">
                  Antigravity 首 token 含思考段
                </span>
              )}
            </div>
          </>
        )
      ) : fluidItems.length === 0 ? (
        <div className="px-2 py-12 text-center text-[13px] text-muted-foreground">该时间范围内没有数据</div>
      ) : view === "cost" && grandTotal <= 0 ? (
        <div className="px-2 py-12 text-center text-[13px] text-muted-foreground">
          {hasAnyTokens
            ? "该时间范围内暂无费用数据（可在设置中配置模型单价）"
            : "该时间范围内没有数据"}
        </div>
      ) : (
        <>
          <ChartMetricsStrip>
            <ChartMetric
              label={view === "cost" ? "估算费用" : "总 Token"}
              value={fmtBar(grandTotal)}
            />
            {peakBucket && (
              <ChartMetric
                label="峰值"
                value={fmtBar(peakBucket.total)}
                hint={peakBucket.label}
              />
            )}
            <ChartMetric
              label={`活跃${UNIT_BY_GRAIN[activeGrain]}`}
              value={`${activeBuckets} / ${data.length}`}
            />
            {mom != null && (
              <ChartMetric
                label="月环比"
                value={`${mom >= 0 ? "+" : ""}${mom.toFixed(1)}%`}
                valueClassName={mom >= 0 ? "text-success" : "text-danger"}
              />
            )}
          </ChartMetricsStrip>

          <div className="px-1">
            <FluidBarChart
              mode="blended"
              items={fluidItems}
              height={286}
              ariaLabel={view === "cost" ? "Agent 用量趋势费用柱状图" : "Agent 用量趋势柱状图"}
              showYAxis
              formatY={fmtBar}
              gridLines={4}
              reflection
              reflectionHeight={10}
              maxBarWidth={maxBarWidth}
              minBarHeight={5}
              showPeakBadge
              padLeft={56}
              padRight={48}
              tooltipWidth={244}
              highlightSeriesId={hoveredSource}
              prefix={`trend-${view}-${activeGrain}`}
              onPinnedRepeatClick={(hit) => {
                const row = rowByKey.get(hit.item.key);
                if (!row) return;
                if (row.inputTokens + row.outputTokens > 0) {
                  drillBucket(row.bucket);
                }
              }}
              renderTooltip={(hit, ctx) => {
                const row = rowByKey.get(hit.item.key);
                if (!row) return null;
                const bucketTokens = row.inputTokens + row.outputTokens;
                const sortedShares = hit.shares
                  .filter((s) => s.id !== "accent")
                  .sort((a, b) => b.value - a.value);
                const canDrill = Boolean(ctx.pinned && onDrillToLog && bucketTokens > 0);
                const canDrillSingleSource = Boolean(
                  canDrill && request?.source === "all" && sortedShares.length > 1,
                );
                return (
                  <HintCard className="relative w-[244px]">
                    {ctx.pinned && (
                      <button
                        type="button"
                        onClick={ctx.onClose}
                        aria-label="关闭详情"
                        className="absolute right-1.5 top-1.5 inline-flex size-5 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
                      >
                        <X size={12} />
                      </button>
                    )}
                    <div className={cn("flex items-baseline justify-between gap-2", ctx.pinned && "pr-5")}>
                      <span className="text-[10.5px] font-medium text-muted-foreground">{row.tipLabel}</span>
                      {view === "tokens" && row.cost > 0 && (
                        <span className="font-mono text-[10.5px] tabular-nums text-muted-foreground">
                          {fmtCostRaw(row.cost)}
                        </span>
                      )}
                      {view === "cost" && bucketTokens > 0 && (
                        <span className="font-mono text-[10.5px] tabular-nums text-muted-foreground">
                          {fmtTokens(bucketTokens)}
                        </span>
                      )}
                    </div>
                    <div className="mt-1 flex items-baseline gap-1.5">
                      <span className="text-[19px] font-semibold leading-none tabular-nums text-foreground">
                        {view === "cost" ? fmtCostRaw(row.cost) : fmtTokens(bucketTokens)}
                      </span>
                      <span className="text-[10.5px] text-muted-foreground">
                        {view === "cost" ? "估算费用" : "总 Token"}
                      </span>
                    </div>

                    {sortedShares.length > 0 ? (
                      <div className="mt-2 space-y-0.5 border-t border-border/50 pt-2">
                        {sortedShares.length > 1 && (
                          <div className="mb-1.5 flex h-1.5 w-full overflow-hidden rounded-full bg-accent/60">
                            {sortedShares.map((s) => (
                              <span
                                key={s.id}
                                style={{
                                  width: `${Math.max(2, s.share * 100)}%`,
                                  background: sourceColorVar(s.id),
                                }}
                              />
                            ))}
                          </div>
                        )}
                        {sortedShares.map((s) =>
                          canDrillSingleSource ? (
                            <button
                              key={s.id}
                              type="button"
                              onClick={() => {
                                ctx.onClose();
                                drillBucket(row.bucket, s.id);
                              }}
                              title={`查看 ${sourceLabel(s.id)} 在 ${row.tipLabel} 的请求日志`}
                              className="group/row flex w-full items-center gap-1.5 rounded-md px-1 py-0.5 text-left text-[11px] transition-colors hover:bg-accent/70"
                            >
                              <span
                                className="size-2 shrink-0 rounded-full"
                                style={{ background: sourceColorVar(s.id) }}
                              />
                              <span className="text-muted-foreground group-hover/row:text-foreground">
                                {sourceLabel(s.id)}
                              </span>
                              <span className="ml-auto font-mono tabular-nums text-foreground">
                                {fmtBar(s.value)}
                              </span>
                              <span className="w-[34px] text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                                {Math.round(s.share * 100)}%
                              </span>
                              <ArrowUpRight
                                size={11}
                                className="shrink-0 text-muted-foreground opacity-0 transition-opacity group-hover/row:opacity-100"
                              />
                            </button>
                          ) : (
                            <div key={s.id} className="flex items-center gap-1.5 py-0.5 text-[11px]">
                              <span
                                className="size-2 shrink-0 rounded-full"
                                style={{ background: sourceColorVar(s.id) }}
                              />
                              <span className="text-muted-foreground">{sourceLabel(s.id)}</span>
                              <span className="ml-auto font-mono tabular-nums text-foreground">
                                {fmtBar(s.value)}
                              </span>
                              <span className="w-[34px] text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                                {Math.round(s.share * 100)}%
                              </span>
                            </div>
                          ),
                        )}
                      </div>
                    ) : view === "cost" ? (
                      <div className="mt-2 border-t border-border/50 pt-2 text-[11px] text-muted-foreground">
                        该时段无费用
                      </div>
                    ) : null}

                    {view === "tokens" && (
                      <div className="mt-2 grid grid-cols-3 gap-1 border-t border-border/50 pt-1.5 text-[10.5px] tabular-nums">
                        <div>
                          <div className="text-muted-foreground">输入</div>
                          <div className="font-medium text-foreground">{fmtTokens(row.inputTokens)}</div>
                        </div>
                        <div>
                          <div className="text-muted-foreground">输出</div>
                          <div className="font-medium text-foreground">{fmtTokens(row.outputTokens)}</div>
                        </div>
                        <div>
                          <div className="text-muted-foreground">缓存写</div>
                          <div className="font-medium text-foreground">{fmtTokens(row.cacheCreateTokens)}</div>
                        </div>
                      </div>
                    )}

                    {canDrill && (
                      <button
                        type="button"
                        data-drill-action=""
                        onClick={() => {
                          ctx.onClose();
                          drillBucket(row.bucket);
                        }}
                        className="mt-2 flex w-full items-center justify-between gap-1.5 rounded-md border border-border/60 bg-accent/55 px-2 py-1 text-[10.5px] font-medium text-foreground transition-colors hover:border-clay/40 hover:bg-clay/12 hover:text-clay"
                      >
                        <span className="truncate">再点一次或点此查看日志</span>
                        <ArrowUpRight size={12} className="shrink-0 opacity-80" />
                      </button>
                    )}
                    {ctx.pinned && bucketTokens <= 0 && (
                      <div className="mt-2 border-t border-border/40 pt-1.5 text-[10px] text-muted-foreground/80">
                        该时段无请求记录
                      </div>
                    )}
                  </HintCard>
                );
              }}
            />
          </div>

          <div className="mt-1.5 flex flex-wrap items-center gap-x-4 gap-y-1 px-2 text-[11.5px] text-muted-foreground">
            {sourceSummary.map((s) => {
              const active = hoveredSource === s.id;
              const dimmed = hoveredSource != null && !active;
              return (
                <button
                  key={s.id}
                  type="button"
                  onMouseEnter={() => setHoveredSource(s.id)}
                  onMouseLeave={() => setHoveredSource(null)}
                  className={cn(
                    "inline-flex items-center gap-1.5 rounded px-1 py-0.5 transition-opacity hover:text-foreground",
                    dimmed && "opacity-45",
                    active && "text-foreground",
                  )}
                >
                  <span className="size-2 rounded-full" style={{ background: s.color }} />
                  <span>{s.label}</span>
                  {sourceSummary.length > 1 && (
                    <span className="tabular-nums opacity-75">{fmtShare(s.value, grandTotal)}</span>
                  )}
                </button>
              );
            })}
          </div>
        </>
      )}
    </Panel>
  );
}
