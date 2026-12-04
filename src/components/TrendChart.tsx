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
import { SOURCE_ORDER, sourceColorHex, sourceColorVar, sourceLabel } from "../lib/sourceRegistry";
import {
  GRANULARITY_SUB_LABEL,
  describeAxisBucket,
  fmtAxisTickCompact,
  fmtBucketTooltip,
  inferGranularity,
  resolveGranularityConfig,
  rollupTrendPoints,
} from "../lib/trendGranularity";
import { useResolvedTheme } from "../theme";
import { ChartMetric, ChartMetricsStrip } from "./ui/chart-metrics";
import { ChartTip } from "./ui/chart-tip";
import { FluidBarChart, type FluidBarItem } from "./ui/fluid-bar-chart";
import { HintCard } from "./ui/hint";
import { Panel } from "./ui/panel";
import { Segmented } from "./ui/segmented";
import { cn } from "@/lib/utils";

type View = "tokens" | "cost" | "speed" | "decodeSpeed";

const SEG = [
  { value: "tokens", label: "Token" },
  { value: "cost", label: "费用" },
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
}: {
  points: TrendPoint[];
  monthly?: MonthPoint[];
  request?: DashboardRequest;
  dataUpdatedAt?: number;
}) {
  const theme = useResolvedTheme();
  const palette = useChartPalette();
  const [view, setView] = useState<View>("tokens");
  const [grainOverride, setGrainOverride] = useState<TrendGranularity | null>(null);
  const [hoveredSource, setHoveredSource] = useState<string | null>(null);

  const isBar = view === "tokens" || view === "cost";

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

  const speedKey = view === "speed" ? "tokensPerSec" : "decodeTokensPerSec";
  const speedName = view === "speed" ? "总速度" : "解码速度";

  // 按 Agent 拆分的折线数据与顶部摘要（总速度 / 解码速度）
  const { speedSources, speedRows, speedPeak, speedActiveBuckets } = useMemo(() => {
    if (isBar) {
      return {
        speedSources: [] as string[],
        speedRows: [] as Array<Record<string, string | number | null>>,
        speedPeak: null as { value: number; source: string; label: string } | null,
        speedActiveBuckets: 0,
      };
    }

    const activeSet = new Set<string>();
    for (const d of data) {
      if (!d.sources) continue;
      for (const [id, stat] of Object.entries(d.sources)) {
        const v = stat[speedKey];
        if (v != null && Number.isFinite(v) && v > 0) {
          activeSet.add(id);
        }
      }
    }
    const sources = orderSources(activeSet);

    let bestVal = 0;
    let bestSource = "";
    let bestLabel = "";
    let activeCount = 0;

    const rows = data.map((d) => {
      const row: Record<string, string | number | null> = {
        bucket: d.bucket,
        tickLabel: d.tickLabel,
        tipLabel: d.tipLabel,
      };
      let bucketHasSpeed = false;
      for (const id of sources) {
        const raw = d.sources?.[id]?.[speedKey];
        const v = raw != null && Number.isFinite(raw) && raw > 0 ? raw : null;
        row[id] = v;
        if (v != null) {
          bucketHasSpeed = true;
          if (v > bestVal) {
            bestVal = v;
            bestSource = id;
            bestLabel = d.tipLabel;
          }
        }
      }
      if (bucketHasSpeed) activeCount += 1;
      return row;
    });

    return {
      speedSources: sources,
      speedRows: rows,
      speedPeak: bestVal > 0 ? { value: bestVal, source: bestSource, label: bestLabel } : null,
      speedActiveBuckets: activeCount,
    };
  }, [isBar, data, speedKey]);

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
        <div className="flex items-center gap-2">
          {granCfg.options.length > 1 && (
            <Segmented
              value={effectiveGrain}
              options={granCfg.options}
              onChange={(next) => {
                setGrainOverride(next === granCfg.defaultGranularity ? null : next);
                setHoveredSource(null);
              }}
            />
          )}
          <Segmented
            value={view}
            options={SEG}
            onChange={(next) => {
              setView(next);
              setHoveredSource(null);
            }}
          />
        </div>
      }
    >
      {!isBar ? (
        speedSources.length === 0 ? (
          <div className="px-2 py-12 text-center text-[13px] text-muted-foreground">
            {view === "decodeSpeed"
              ? "该时间范围内暂无解码速度数据"
              : "该时间范围内没有速度数据"}
          </div>
        ) : (
          <>
            <ChartMetricsStrip>
              <ChartMetric label="统计 Agent" value={`${speedSources.length} 项`} />
              {speedPeak && (
                <ChartMetric
                  label="单桶峰值"
                  value={`${fmtSpeed(speedPeak.value)} tok/s`}
                  hint={`${sourceLabel(speedPeak.source)} · ${speedPeak.label}`}
                />
              )}
              <ChartMetric
                label={`有效${UNIT_BY_GRAIN[activeGrain]}`}
                value={`${speedActiveBuckets} / ${data.length}`}
              />
            </ChartMetricsStrip>
            <ResponsiveContainer width="100%" height={286} className="px-1">
              <ComposedChart data={speedRows} margin={{ top: 14, right: 48, bottom: 8, left: 0 }}>
                <CartesianGrid stroke={palette.grid} strokeDasharray="2 6" strokeOpacity={0.65} vertical={false} />
                <XAxis
                  dataKey="tickLabel"
                  tick={{ fill: palette.tick, fontSize: 11 }}
                  tickLine={false}
                  axisLine={{ stroke: palette.grid }}
                  minTickGap={24}
                />
                <YAxis
                  tickFormatter={(v) => fmtSpeed(v)}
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
                        value: `${fmtSpeed(p.value)} tok/s`,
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
              {view === "decodeSpeed" && speedSources.includes("antigravity") && (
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
              renderTooltip={(hit, ctx) => {
                const row = rowByKey.get(hit.item.key);
                if (!row) return null;
                const bucketTokens = row.inputTokens + row.outputTokens;
                const sortedShares = hit.shares
                  .filter((s) => s.id !== "accent")
                  .sort((a, b) => b.value - a.value);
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
                              {fmtBar(s.value)}
                            </span>
                            <span className="w-[34px] text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                              {Math.round(s.share * 100)}%
                            </span>
                          </div>
                        ))}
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
