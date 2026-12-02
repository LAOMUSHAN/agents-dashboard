import { useEffect, useMemo, useRef, useState } from "react";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { Loader2, X } from "lucide-react";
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
import { fmtCostRaw, fmtShare, fmtSpeed, fmtTokens } from "../format";
import { useChartPalette } from "../hooks/useChartPalette";
import { SOURCE_ORDER, sourceColorVar, sourceLabel } from "../lib/sourceRegistry";
import {
  GRANULARITY_SUB_LABEL,
  describeAxisBucket,
  fmtAxisTickCompact,
  fmtBucketTooltip,
  inferGranularity,
  resolveGranularityConfig,
} from "../lib/trendGranularity";
import { ChartMetric, ChartMetricsStrip } from "./ui/chart-metrics";
import { ChartTip } from "./ui/chart-tip";
import { FluidBarChart, type FluidBarItem } from "./ui/fluid-bar-chart";
import { HintCard } from "./ui/hint";
import { Panel } from "./ui/panel";
import { Segmented } from "./ui/segmented";
import { cn } from "@/lib/utils";

type View = "tokens" | "speed" | "decodeSpeed";

const SEG = [
  { value: "tokens", label: "Token" },
  { value: "speed", label: "总速度" },
  { value: "decodeSpeed", label: "解码速度" },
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

export function TrendChart({
  points,
  monthly,
  request,
  dataUpdatedAt = 0,
}: {
  points: TrendPoint[];
  monthly?: MonthPoint[];
  request?: DashboardRequest;
  dataUpdatedAt?: number;
}) {
  const palette = useChartPalette();
  const [view, setView] = useState<View>("tokens");
  const [grainOverride, setGrainOverride] = useState<TrendGranularity | null>(null);
  const [hoveredSource, setHoveredSource] = useState<string | null>(null);

  const rangeKey = request ? dashboardViewKey(request) : "";
  useEffect(() => {
    setGrainOverride(null);
    setHoveredSource(null);
  }, [rangeKey]);

  const defaultBuckets = useMemo(() => points.map((p) => p.bucket), [points]);
  const granCfg = useMemo(
    () => resolveGranularityConfig(request, defaultBuckets),
    [request, defaultBuckets],
  );
  const effectiveGrain: TrendGranularity =
    grainOverride && granCfg.options.some((o) => o.value === grainOverride)
      ? grainOverride
      : granCfg.defaultGranularity;

  const needsCustomQuery = Boolean(request && effectiveGrain !== granCfg.defaultGranularity);

  const customQuery = useQuery({
    queryKey: request
      ? dashboardKeys.trendGrain("trend", request, effectiveGrain)
      : ["dashboard", "trend", "idle"],
    queryFn: () => api.trend(request!.range, request!.source, effectiveGrain),
    enabled: needsCustomQuery,
    placeholderData: keepPreviousData,
    refetchOnWindowFocus: false,
  });

  // 跟随主面板刷新同步按需粒度数据（不新增独立定时器，隐藏托盘时零后台活动）
  const lastSyncRef = useRef(dataUpdatedAt);
  useEffect(() => {
    if (dataUpdatedAt && dataUpdatedAt !== lastSyncRef.current) {
      lastSyncRef.current = dataUpdatedAt;
      if (needsCustomQuery) void customQuery.refetch();
    }
  }, [dataUpdatedAt, needsCustomQuery, customQuery.refetch]);

  const rawPoints = useMemo<Array<TrendPoint | MonthPoint>>(() => {
    if (!needsCustomQuery) return points;
    if (customQuery.data) return customQuery.data;
    // 月粒度加载首帧直接借用主快照里的 monthly 兜底，避免闪烁
    if (effectiveGrain === "month" && monthly && monthly.length > 0) return monthly;
    return points;
  }, [needsCustomQuery, customQuery.data, effectiveGrain, monthly, points]);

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

  // 方向 A 静态流体柱图数据 + 顶部摘要指标 + 来源图例汇总
  const {
    fluidItems,
    grandTotal,
    activeBuckets,
    peakBucket,
    sourceSummary,
    rowByKey,
    mom,
    hasCost,
  } = useMemo(() => {
    const srcTotals = new Map<string, number>();
    const map = new Map<string, TrendRow>();
    let grand = 0;
    let activeCount = 0;
    let bestRow: TrendRow | null = null;
    let bestTotal = 0;
    let anyCost = false;

    const items: FluidBarItem[] = data.map((d) => {
      const total = d.inputTokens + d.outputTokens;
      grand += total;
      if (total > 0) activeCount += 1;
      if (d.cost > 0) anyCost = true;
      if (total > bestTotal) {
        bestTotal = total;
        bestRow = d;
      }
      map.set(d.bucket, d);
      if (d.bySource) {
        for (const [k, v] of Object.entries(d.bySource)) {
          if (v > 0) srcTotals.set(k, (srcTotals.get(k) ?? 0) + v);
        }
      }
      return {
        key: d.bucket,
        label: d.tickLabel,
        axisMeta: describeAxisBucket(d.bucket),
        total,
        bySource: d.bySource,
        cost: d.cost,
        peakLabel: fmtTokens(total),
      };
    });

    const summary = SOURCE_ORDER.filter((id) => (srcTotals.get(id) ?? 0) > 0).map((id) => ({
      id,
      label: sourceLabel(id),
      color: sourceColorVar(id),
      tokens: srcTotals.get(id) ?? 0,
    }));

    // 按月时计算末两月总 Token 环比
    let momPct: number | null = null;
    if (activeGrain === "month" && data.length >= 2) {
      const last = data[data.length - 1];
      const prev = data[data.length - 2];
      const prevTotal = prev.inputTokens + prev.outputTokens;
      const lastTotal = last.inputTokens + last.outputTokens;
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
      hasCost: anyCost,
    };
  }, [data, activeGrain]);

  const speedKey = view === "speed" ? "tokensPerSec" : "decodeTokensPerSec";
  const speedName = view === "speed" ? "总速度" : "解码速度";

  const speedSummary = useMemo(() => {
    let bestVal = 0;
    let bestLabel = "";
    let count = 0;
    let sum = 0;
    for (const d of data) {
      const v = d[speedKey];
      if (v != null && Number.isFinite(v) && v > 0) {
        count += 1;
        sum += v;
        if (v > bestVal) {
          bestVal = v;
          bestLabel = d.tipLabel;
        }
      }
    }
    return {
      peak: bestVal > 0 ? { value: bestVal, label: bestLabel } : null,
      avg: count > 0 ? sum / count : null,
      count,
    };
  }, [data, speedKey]);

  const singleAny = (key: string) => data.filter((d: any) => d[key] != null).length === 1;
  const dotOf = (color: string, key: string, single: boolean): ((p: any) => any) => (p: any) => {
    const v = p.payload?.[key];
    return single && v != null ? (
      <circle key={p.index} cx={p.cx} cy={p.cy} r={3} fill={color} stroke="none" />
    ) : null;
  };

  const grainFetching = needsCustomQuery && customQuery.isFetching;
  const maxBarWidth = activeGrain === "month" || activeGrain === "week" ? 50 : 44;

  return (
    <Panel
      title={
        <span className="inline-flex items-center gap-1.5">
          <span>用量趋势</span>
          <span className="font-normal text-muted-foreground">
            {GRANULARITY_SUB_LABEL[activeGrain]}
            {view !== "tokens" ? " · 折线" : ""}
          </span>
          {grainFetching && <Loader2 size={12} className="animate-spin text-muted-foreground" />}
        </span>
      }
      actions={
        <div className="flex items-center gap-2">
          {granCfg.options.length > 1 && (
            <Segmented
              value={effectiveGrain}
              options={granCfg.options}
              onChange={(next) => setGrainOverride(next === granCfg.defaultGranularity ? null : next)}
            />
          )}
          <Segmented value={view} options={SEG} onChange={setView} />
        </div>
      }
    >
      {view !== "tokens" ? (
        <>
          {data.length > 0 && (
            <ChartMetricsStrip>
              {speedSummary.peak && (
                <ChartMetric
                  label={`峰值${speedName}`}
                  value={`${fmtSpeed(speedSummary.peak.value)} tok/s`}
                  hint={speedSummary.peak.label}
                />
              )}
              {speedSummary.avg != null && (
                <ChartMetric label="区间均速" value={`${fmtSpeed(speedSummary.avg)} tok/s`} />
              )}
              <ChartMetric
                label={`有效${UNIT_BY_GRAIN[activeGrain]}`}
                value={`${speedSummary.count} / ${data.length}`}
              />
            </ChartMetricsStrip>
          )}
          <ResponsiveContainer width="100%" height={286} className="px-1">
            <ComposedChart data={data} margin={{ top: 14, right: 48, bottom: 8, left: 0 }}>
              <CartesianGrid stroke={palette.grid} strokeDasharray="2 6" strokeOpacity={0.65} vertical={false} />
              <XAxis
                dataKey="tickLabel"
                tick={{ fill: palette.tick, fontSize: 11 }}
                tickLine={false}
                axisLine={{ stroke: palette.grid }}
                minTickGap={24}
              />
              <YAxis
                yAxisId="speed"
                tickFormatter={(v) => fmtSpeed(v)}
                tick={{ fill: palette.tick, fontSize: 11 }}
                tickLine={false}
                axisLine={false}
                width={56}
              />
              <Tooltip
                cursor={{ stroke: palette.tick, strokeDasharray: "4 4", strokeOpacity: 0.6 }}
                content={({ active, payload }) => {
                  const row = payload?.[0]?.payload as TrendRow | undefined;
                  return (
                    <ChartTip
                      active={active}
                      label={row?.tipLabel}
                      rows={(payload ?? []).map((p: any) => ({
                        key: p.dataKey,
                        color: p.stroke ?? p.color,
                        name: p.name,
                        value: `${fmtSpeed(p.value)} tok/s`,
                      }))}
                    />
                  );
                }}
              />
              <Line
                yAxisId="speed"
                type="monotone"
                dataKey={speedKey}
                name={speedName}
                stroke={palette.series[0]}
                strokeWidth={1.75}
                dot={dotOf(palette.series[0], speedKey, singleAny(speedKey))}
                isAnimationActive={false}
              />
            </ComposedChart>
          </ResponsiveContainer>
          <div className="mt-1 flex flex-wrap items-center gap-x-4 gap-y-1 px-2 text-[11.5px] text-muted-foreground">
            <span className="inline-flex items-center gap-1.5">
              <span className="size-2 rounded-full" style={{ background: palette.series[0] }} />
              {speedName}（tok/s）
            </span>
          </div>
        </>
      ) : fluidItems.length === 0 ? (
        <div className="px-2 py-12 text-center text-[13px] text-muted-foreground">该时间范围内没有数据</div>
      ) : (
        <>
          <ChartMetricsStrip>
            <ChartMetric label="总 Token" value={fmtTokens(grandTotal)} />
            {peakBucket && (
              <ChartMetric
                label="峰值"
                value={fmtTokens(peakBucket.total)}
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
              ariaLabel="用量趋势柱状图"
              showYAxis
              formatY={fmtTokens}
              showCostLine
              formatCost={fmtCostRaw}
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
              prefix={`trend-${activeGrain}`}
              renderTooltip={(hit, ctx) => {
                const row = rowByKey.get(hit.item.key);
                if (!row) return null;
                const total = row.inputTokens + row.outputTokens;
                const sortedShares = [...hit.shares].sort((a, b) => b.value - a.value);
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
                      {row.cost > 0 && (
                        <span className="font-mono text-[10.5px] tabular-nums text-muted-foreground">
                          {fmtCostRaw(row.cost)}
                        </span>
                      )}
                    </div>
                    <div className="mt-1 flex items-baseline gap-1.5">
                      <span className="text-[19px] font-semibold leading-none tabular-nums text-foreground">
                        {fmtTokens(total)}
                      </span>
                      <span className="text-[10.5px] text-muted-foreground">总 Token</span>
                    </div>

                    {sortedShares.length > 0 && (
                      <div className="mt-2 space-y-1 border-t border-border/50 pt-2">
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
                        {sortedShares.map((s) => (
                          <div key={s.id} className="flex items-center gap-1.5 text-[11px]">
                            <span
                              className="size-2 shrink-0 rounded-full"
                              style={{ background: sourceColorVar(s.id) }}
                            />
                            <span className="text-muted-foreground">{sourceLabel(s.id)}</span>
                            <span className="ml-auto font-mono tabular-nums text-foreground">
                              {fmtTokens(s.value)}
                            </span>
                            <span className="w-[34px] text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                              {Math.round(s.share * 100)}%
                            </span>
                          </div>
                        ))}
                      </div>
                    )}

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
                    <span className="tabular-nums opacity-75">{fmtShare(s.tokens, grandTotal)}</span>
                  )}
                </button>
              );
            })}
            {hasCost && (
              <span className="inline-flex items-center gap-1.5 px-1 py-0.5">
                <span
                  className="inline-block h-0 w-3.5 border-t-[1.5px] border-dashed"
                  style={{ borderColor: palette.cost }}
                />
                <span>费用趋势</span>
              </span>
            )}
          </div>
        </>
      )}
    </Panel>
  );
}
