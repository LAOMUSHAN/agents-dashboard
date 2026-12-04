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
import type { TrendGranularity, TrendSeriesValue } from "../../shared/types";
import { dashboardKeys, dashboardViewKey } from "../data/dashboard";
import type { DashboardRequest } from "../data/requests";
import { fmtCostRaw, fmtShare, fmtSpeed, fmtTokens } from "../format";
import { useChartPalette } from "../hooks/useChartPalette";
import { deriveSourceShade } from "../lib/fluidBarRenderer";
import {
  GRANULARITY_SUB_LABEL,
  describeAxisBucket,
  fmtAxisTickCompact,
  fmtBucketTooltip,
  inferGranularity,
  resolveGranularityConfig,
  rollupTrendSeries,
} from "../lib/trendGranularity";
import { useResolvedTheme } from "../theme";
import { ChartMetric, ChartMetricsStrip } from "./ui/chart-metrics";
import { ChartTip } from "./ui/chart-tip";
import { FluidBarChart, type FluidBarItem, type FluidBarSegment } from "./ui/fluid-bar-chart";
import { HintCard } from "./ui/hint";
import { Panel } from "./ui/panel";
import { Segmented } from "./ui/segmented";
import { cn } from "@/lib/utils";

type Metric = "tokens" | "cost" | "speed" | "decodeSpeed";
export type TrendValue = TrendSeriesValue;
export type TrendDatum = { bucket: string; values: Record<string, TrendValue> };

const TOP_N = 8;
const OTHER = "其他";
const METRICS: { value: Metric; label: string }[] = [
  { value: "tokens", label: "Token" },
  { value: "cost", label: "费用" },
  { value: "speed", label: "总速度" },
  { value: "decodeSpeed", label: "解码速度" },
];

function colorOf(palette: ReturnType<typeof useChartPalette>, name: string, i: number): string {
  // 灰色固定给"其他";其余系列按稳定序号循环取色
  if (name === OTHER) return palette.series[palette.series.length - 1];
  return palette.series[i % (palette.series.length - 1)];
}

export function TrendBarChart({
  title,
  queryKind,
  points,
  nameOf,
  sourceOf,
  request,
  dataUpdatedAt = 0,
  fetchByGranularity,
}: {
  title: string;
  queryKind: "modelTrend" | "providerTrend";
  points: TrendDatum[];
  nameOf: (name: string) => string;
  /** 可选归属来源映射：存在时按来源主题色的同色系明度阶梯着色 */
  sourceOf?: (name: string) => string | undefined;
  request?: DashboardRequest;
  dataUpdatedAt?: number;
  fetchByGranularity?: (request: DashboardRequest, granularity: TrendGranularity) => Promise<TrendDatum[]>;
}) {
  const theme = useResolvedTheme();
  const palette = useChartPalette();
  const [metric, setMetric] = useState<Metric>("tokens");
  const [grainOverride, setGrainOverride] = useState<TrendGranularity | null>(null);
  const [hoveredSeries, setHoveredSeries] = useState<string | null>(null);
  const isBar = metric === "tokens" || metric === "cost";

  const rangeKey = request ? dashboardViewKey(request) : "";
  useEffect(() => {
    setGrainOverride(null);
    setHoveredSeries(null);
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

  // 日 → 周 / 月由前端直接归并，切换瞬时完成且不触发额外后端查询
  const localRolledPoints = useMemo<TrendDatum[] | null>(() => {
    if (effectiveGrain !== "week" && effectiveGrain !== "month") return null;
    if (granCfg.defaultGranularity !== "day") return null;
    return rollupTrendSeries(points, effectiveGrain);
  }, [effectiveGrain, granCfg.defaultGranularity, points]);

  const needsCustomQuery = Boolean(
    request &&
      fetchByGranularity &&
      effectiveGrain !== granCfg.defaultGranularity &&
      !localRolledPoints,
  );

  const customQuery = useQuery({
    queryKey: request
      ? dashboardKeys.trendGrain(queryKind, request, effectiveGrain)
      : ["dashboard", queryKind, "idle"],
    queryFn: () => fetchByGranularity!(request!, effectiveGrain),
    enabled: needsCustomQuery,
    placeholderData: keepPreviousData,
    refetchOnWindowFocus: false,
  });

  // 跟随主快照刷新，保持按需粒度同步且零额外后台活动
  const lastSyncRef = useRef(dataUpdatedAt);
  useEffect(() => {
    if (dataUpdatedAt && dataUpdatedAt !== lastSyncRef.current) {
      lastSyncRef.current = dataUpdatedAt;
      if (needsCustomQuery) void customQuery.refetch();
    }
  }, [dataUpdatedAt, needsCustomQuery, customQuery.refetch]);

  const activePoints = localRolledPoints
    ? localRolledPoints
    : needsCustomQuery && customQuery.data
      ? customQuery.data
      : points;
  const activeGrain = useMemo<TrendGranularity>(() => {
    if (activePoints.length > 0) return inferGranularity(activePoints[0].bucket);
    return effectiveGrain;
  }, [activePoints, effectiveGrain]);

  // 按区间内总 token 选前 TOP_N 个系列,其余合并为"其他";
  // 只在一个时间桶出现的系列即使排不进 TOP_N 也单独保留。
  const seriesInfo = useMemo(() => {
    const totals = new Map<string, number>();
    const activeBuckets = new Map<string, number>();
    let grand = 0;
    for (const p of activePoints) {
      for (const [name, v] of Object.entries(p.values)) {
        totals.set(name, (totals.get(name) ?? 0) + v.tokens);
        if (v.tokens > 0) activeBuckets.set(name, (activeBuckets.get(name) ?? 0) + 1);
        grand += v.tokens;
      }
    }
    const sorted = [...totals.entries()].sort((a, b) => b[1] - a[1]).map(([name]) => name);
    const topN = sorted.slice(0, TOP_N);
    const singles = sorted.slice(TOP_N).filter((name) => (activeBuckets.get(name) ?? 0) === 1);
    const list = [...topN, ...singles];
    if (sorted.length > list.length) list.push(OTHER);
    const rest = grand - list.filter((name) => name !== OTHER).reduce((s, name) => s + (totals.get(name) ?? 0), 0);
    return { list, totals, grand, rest };
  }, [activePoints]);

  const series = seriesInfo.list;
  const topSet = useMemo(() => new Set(series.filter((name) => name !== OTHER)), [series]);

  const colorMap = useMemo(() => {
    const map = new Map<string, string>();
    const perSourceRank = new Map<string, number>();
    let fallbackIdx = 0;
    for (const name of series) {
      if (name === OTHER) {
        map.set(name, palette.series[palette.series.length - 1]);
        continue;
      }
      const src = sourceOf?.(name);
      if (src) {
        const rank = perSourceRank.get(src) ?? 0;
        perSourceRank.set(src, rank + 1);
        map.set(name, deriveSourceShade(src, rank, theme));
      } else {
        map.set(name, colorOf(palette, name, fallbackIdx));
        fallbackIdx += 1;
      }
    }
    return map;
  }, [series, sourceOf, palette, theme]);

  const keyOf = (name: string) => (topSet.has(name) ? name : series.includes(OTHER) ? OTHER : null);
  const colorOfName = (name: string) => colorMap.get(name) ?? colorOf(palette, name, 0);

  // 柱状图从下往上堆叠;把所选口径下总量更大的系列排在下面
  const { stackOrder, metricTotals, metricGrand } = useMemo(() => {
    const totals = new Map<string, number>();
    let grand = 0;
    if (isBar) {
      for (const p of activePoints) {
        for (const [name, v] of Object.entries(p.values)) {
          const key = keyOf(name);
          if (key == null) continue;
          const val = v[metric];
          totals.set(key, (totals.get(key) ?? 0) + val);
          grand += val;
        }
      }
    }
    const order = isBar
      ? [...series].sort((a, b) => (totals.get(b) ?? 0) - (totals.get(a) ?? 0))
      : series;
    return { stackOrder: order, metricTotals: totals, metricGrand: grand };
  }, [series, activePoints, metric, isBar, topSet]);

  const fmtV = metric === "cost" ? fmtCostRaw : metric === "tokens" ? fmtTokens : fmtSpeed;

  // 统一静态 Canvas 玻璃分段堆叠柱数据
  const { fluidItems, peakBucket, bucketRows } = useMemo(() => {
    if (!isBar) {
      return {
        fluidItems: [] as FluidBarItem[],
        peakBucket: null as { label: string; total: number } | null,
        bucketRows: new Map<string, { tipLabel: string; total: number; rows: Array<{ id: string; label: string; value: number; hex: string }> }>(),
      };
    }

    let bestVal = 0;
    let bestLabel = "";
    const rowMap = new Map<
      string,
      { tipLabel: string; total: number; rows: Array<{ id: string; label: string; value: number; hex: string }> }
    >();

    const items: FluidBarItem[] = activePoints.map((p, idx) => {
      const acc = new Map<string, number>();
      for (const [name, v] of Object.entries(p.values)) {
        const key = keyOf(name);
        if (key == null) continue;
        acc.set(key, (acc.get(key) ?? 0) + v[metric]);
      }

      const segments: FluidBarSegment[] = [];
      let total = 0;
      for (const name of stackOrder) {
        const val = acc.get(name) ?? 0;
        if (val > 0) {
          segments.push({
            id: name,
            label: nameOf(name),
            value: val,
            hex: colorOfName(name),
          });
          total += val;
        }
      }

      const tipLabel = fmtBucketTooltip(p.bucket);
      if (total > bestVal) {
        bestVal = total;
        bestLabel = tipLabel;
      }

      rowMap.set(p.bucket, {
        tipLabel,
        total,
        rows: [...segments].sort((a, b) => b.value - a.value),
      });

      return {
        key: p.bucket,
        label: fmtAxisTickCompact(p.bucket, idx > 0 ? activePoints[idx - 1].bucket : undefined),
        axisMeta: describeAxisBucket(p.bucket),
        total,
        segments,
        peakLabel: fmtV(total),
      };
    });

    return {
      fluidItems: items,
      peakBucket: bestVal > 0 ? { label: bestLabel, total: bestVal } : null,
      bucketRows: rowMap,
    };
  }, [isBar, activePoints, stackOrder, metric, nameOf, colorMap, topSet, fmtV]);

  // 速度折线数据
  const lineData = useMemo(() => {
    if (isBar) return [];
    return activePoints.map((p, idx) => {
      const row: Record<string, number | null | string> = {
        bucket: p.bucket,
        tickLabel: fmtAxisTickCompact(p.bucket, idx > 0 ? activePoints[idx - 1].bucket : undefined),
        tipLabel: fmtBucketTooltip(p.bucket),
      };
      for (const name of series) row[name] = null;
      for (const [name, v] of Object.entries(p.values)) {
        const key = keyOf(name);
        if (key == null || key === OTHER) continue;
        row[key] = metric === "speed" ? v.tokensPerSec : v.decodeTokensPerSec;
      }
      return row;
    });
  }, [isBar, activePoints, series, metric, topSet]);

  const speedPeak = useMemo(() => {
    if (isBar) return null;
    let bestVal = 0;
    let bestSeries = "";
    let bestBucket = "";
    for (const row of lineData) {
      for (const name of series) {
        if (name === OTHER) continue;
        const v = row[name];
        if (typeof v === "number" && Number.isFinite(v) && v > bestVal) {
          bestVal = v;
          bestSeries = nameOf(name);
          bestBucket = String(row.tipLabel ?? "");
        }
      }
    }
    return bestVal > 0 ? { value: bestVal, series: bestSeries, bucket: bestBucket } : null;
  }, [isBar, lineData, series, nameOf]);

  const singleVal = (key: string) => lineData.filter((r: any) => r[key] != null).length === 1;
  const dotOf = (color: string, key: string, single: boolean): ((p: any) => any) => (p: any) => {
    const v = p.payload?.[key];
    return single && v != null ? <circle key={p.index} cx={p.cx} cy={p.cy} r={3} fill={color} stroke="none" /> : null;
  };

  const leadSeries = useMemo(() => {
    if (!isBar || stackOrder.length === 0) return null;
    const first = stackOrder.find((n) => n !== OTHER) ?? stackOrder[0];
    const val = metricTotals.get(first) ?? 0;
    if (val <= 0) return null;
    return {
      name: nameOf(first),
      share: fmtShare(val, metricGrand),
    };
  }, [isBar, stackOrder, metricTotals, metricGrand, nameOf]);

  const grainFetching = needsCustomQuery && customQuery.isFetching;
  const maxBarWidth = activeGrain === "month" || activeGrain === "week" ? 50 : 44;
  const leadLabel = queryKind === "modelTrend" ? "主力模型" : "主力供应商";

  return (
    <Panel
      title={
        <span className="inline-flex items-center gap-1.5">
          <span>{title}</span>
          <span className="font-normal text-muted-foreground">
            {GRANULARITY_SUB_LABEL[activeGrain]}
            {!isBar ? " · 折线" : ""}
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
          <Segmented
            value={metric}
            options={METRICS}
            onChange={(next) => {
              setMetric(next);
              setHoveredSeries(null);
            }}
          />
        </div>
      }
    >
      {series.length === 0 ? (
        <div className="px-2 py-12 text-center text-[13px] text-muted-foreground">暂无数据</div>
      ) : (
        <>
          <ChartMetricsStrip>
            {isBar ? (
              <>
                <ChartMetric
                  label={metric === "tokens" ? "总 Token" : "估算费用"}
                  value={fmtV(metricGrand)}
                />
                {leadSeries && (
                  <ChartMetric
                    label={leadLabel}
                    value={leadSeries.name}
                    hint={leadSeries.share}
                  />
                )}
                {peakBucket && (
                  <ChartMetric
                    label="峰值"
                    value={fmtV(peakBucket.total)}
                    hint={peakBucket.label}
                  />
                )}
              </>
            ) : (
              <>
                <ChartMetric
                  label="统计系列"
                  value={`${series.filter((n) => n !== OTHER).length} 项`}
                />
                {speedPeak && (
                  <ChartMetric
                    label="单桶峰值"
                    value={`${fmtSpeed(speedPeak.value)} tok/s`}
                    hint={`${speedPeak.series} · ${speedPeak.bucket}`}
                  />
                )}
              </>
            )}
          </ChartMetricsStrip>

          {isBar ? (
            <div className="px-1">
              <FluidBarChart
                mode="stacked"
                items={fluidItems}
                height={286}
                ariaLabel={`${title}柱状图`}
                showYAxis
                formatY={fmtV}
                gridLines={4}
                reflection
                reflectionHeight={10}
                maxBarWidth={maxBarWidth}
                minBarHeight={5}
                showPeakBadge
                padLeft={56}
                padRight={48}
                tooltipWidth={268}
                highlightSeriesId={hoveredSeries}
                prefix={`${queryKind}-${metric}-${activeGrain}`}
                renderTooltip={(hit, ctx) => {
                  const info = bucketRows.get(hit.item.key);
                  if (!info) return null;
                  return (
                    <HintCard className="relative w-[268px]">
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
                      <div className={cn("text-[10.5px] font-medium text-muted-foreground", ctx.pinned && "pr-5")}>
                        {info.tipLabel}
                      </div>
                      <div className="mt-1 flex items-baseline gap-1.5">
                        <span className="text-[19px] font-semibold leading-none tabular-nums text-foreground">
                          {fmtV(info.total)}
                        </span>
                        <span className="text-[10.5px] text-muted-foreground">
                          {metric === "tokens" ? "总 Token" : "估算费用"}
                        </span>
                      </div>

                      {info.rows.length > 0 ? (
                        <div className="mt-2 space-y-1 border-t border-border/50 pt-2">
                          {info.rows.length > 1 && info.total > 0 && (
                            <div className="mb-1.5 flex h-1.5 w-full overflow-hidden rounded-full bg-accent/60">
                              {info.rows.map((r) => (
                                <span
                                  key={r.id}
                                  style={{
                                    width: `${Math.max(2, (r.value / info.total) * 100)}%`,
                                    background: r.hex,
                                  }}
                                />
                              ))}
                            </div>
                          )}
                          {info.rows.map((r) => {
                            const isTarget = ctx.activeSegmentId === r.id;
                            return (
                              <div
                                key={r.id}
                                className={cn(
                                  "flex items-center gap-1.5 rounded-md px-1.5 py-0.5 text-[11px] transition-colors",
                                  isTarget && "bg-accent/80 ring-1 ring-border/70",
                                )}
                              >
                                <span
                                  className="size-2 shrink-0 rounded-full"
                                  style={{ background: r.hex }}
                                />
                                <span
                                  className={cn(
                                    "min-w-0 truncate",
                                    isTarget ? "font-medium text-foreground" : "text-muted-foreground",
                                  )}
                                >
                                  {r.label}
                                </span>
                                <span className="ml-auto shrink-0 font-mono tabular-nums text-foreground">
                                  {fmtV(r.value)}
                                </span>
                                {info.total > 0 && (
                                  <span className="w-[34px] shrink-0 text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                                    {Math.round((r.value / info.total) * 100)}%
                                  </span>
                                )}
                              </div>
                            );
                          })}
                        </div>
                      ) : (
                        <div className="mt-2 border-t border-border/50 pt-2 text-[11px] text-muted-foreground">
                          该时段无用量
                        </div>
                      )}
                    </HintCard>
                  );
                }}
              />
            </div>
          ) : (
            <ResponsiveContainer width="100%" height={286} className="px-1">
              <ComposedChart data={lineData} margin={{ top: 14, right: 48, bottom: 8, left: 0 }}>
                <CartesianGrid stroke={palette.grid} strokeDasharray="2 6" strokeOpacity={0.65} vertical={false} />
                <XAxis
                  dataKey="tickLabel"
                  tick={{ fill: palette.tick, fontSize: 11 }}
                  tickLine={false}
                  axisLine={{ stroke: palette.grid }}
                  minTickGap={24}
                />
                <YAxis
                  tickFormatter={(v) => fmtV(v)}
                  tick={{ fill: palette.tick, fontSize: 11 }}
                  tickLine={false}
                  axisLine={false}
                  width={56}
                />
                <Tooltip
                  cursor={{ stroke: palette.tick, strokeDasharray: "4 4", strokeOpacity: 0.6 }}
                  content={({ active, payload }) => {
                    const row = payload?.[0]?.payload as { tipLabel?: string } | undefined;
                    const rows = (payload ?? [])
                      .filter((p: any) => p.value != null)
                      .sort((a: any, b: any) => b.value - a.value)
                      .map((p: any) => ({
                        key: p.name,
                        color: p.stroke ?? p.color ?? p.fill,
                        name: p.name,
                        value: `${fmtV(p.value)} tok/s`,
                      }));
                    return <ChartTip active={active} label={row?.tipLabel} rows={rows} />;
                  }}
                />
                {series.map((name) => {
                  if (name === OTHER) return null;
                  const color = colorOfName(name);
                  const dimmed = hoveredSeries != null && hoveredSeries !== name;
                  return (
                    <Line
                      key={name}
                      type="monotone"
                      dataKey={(row: any) => row[name]}
                      name={nameOf(name)}
                      stroke={color}
                      strokeWidth={hoveredSeries === name ? 2.4 : 1.6}
                      strokeOpacity={dimmed ? 0.2 : 0.95}
                      dot={dotOf(color, name, singleVal(name))}
                      isAnimationActive={false}
                    />
                  );
                })}
              </ComposedChart>
            </ResponsiveContainer>
          )}

          {/* 紧凑交互式底栏图例：悬停任一项即可在柱图或折线中突出该系列 */}
          <div className="mt-1.5 flex flex-wrap items-center gap-x-3 gap-y-1 px-2 text-[11.5px] text-muted-foreground">
            {stackOrder.map((name) => {
              if (!isBar && name === OTHER) return null;
              const share =
                metric === "tokens"
                  ? name === OTHER
                    ? seriesInfo.rest
                    : seriesInfo.totals.get(name) ?? 0
                  : metricTotals.get(name) ?? 0;
              const shareBase = metric === "tokens" ? seriesInfo.grand : metricGrand;
              const label = nameOf(name);
              const active = hoveredSeries === name;
              const dimmed = hoveredSeries != null && !active;
              return (
                <button
                  key={name}
                  type="button"
                  title={label}
                  onMouseEnter={() => setHoveredSeries(name)}
                  onMouseLeave={() => setHoveredSeries(null)}
                  className={cn(
                    "inline-flex max-w-[230px] items-center gap-1.5 rounded px-1 py-0.5 transition-opacity hover:text-foreground",
                    dimmed && "opacity-40",
                    active && "text-foreground",
                  )}
                >
                  <span className="size-2 shrink-0 rounded-full" style={{ background: colorOfName(name) }} />
                  <span className="truncate">{label}</span>
                  {isBar && shareBase > 0 && (
                    <span className="shrink-0 tabular-nums opacity-75">{fmtShare(share, shareBase)}</span>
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
