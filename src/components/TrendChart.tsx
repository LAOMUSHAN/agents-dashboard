import { useMemo, useState } from "react";
import {
  CartesianGrid,
  ComposedChart,
  Line,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import type { MonthPoint, TrendPoint } from "../../shared/types";
import { fmtBucket, fmtCostRaw, fmtShare, fmtSpeed, fmtTokens } from "../format";
import { useChartPalette } from "../hooks/useChartPalette";
import { SOURCE_ORDER, sourceColorVar, sourceLabel } from "../lib/sourceRegistry";
import { FluidBarChart, type FluidBarItem } from "./ui/fluid-bar-chart";
import { HintCard } from "./ui/hint";
import { Panel } from "./ui/panel";
import { Segmented } from "./ui/segmented";
import { ChartTip } from "./ui/chart-tip";
import { cn } from "@/lib/utils";

type View = "tokens" | "speed" | "decodeSpeed";
type Grain = "default" | "month";

const SEG = [
  { value: "tokens", label: "Token" },
  { value: "speed", label: "总速度" },
  { value: "decodeSpeed", label: "解码速度" },
] as const;

const GRAIN_SEG = [
  { value: "default", label: "自动" },
  { value: "month", label: "月" },
] as const;

type TrendRow = (TrendPoint | MonthPoint) & { label: string };

export function TrendChart({ points, monthly }: { points: TrendPoint[]; monthly?: MonthPoint[] }) {
  const palette = useChartPalette();
  const [view, setView] = useState<View>("tokens");
  const [grain, setGrain] = useState<Grain>("default");

  const monthlyData = useMemo<TrendRow[]>(
    () => (monthly ?? []).map((m) => ({ ...m, label: m.bucket })),
    [monthly],
  );

  // 月视图图例注解:峰值月份与环比
  const monthlyNote = useMemo(() => {
    const rows = monthly ?? [];
    if (rows.length === 0) return null;
    const peak = rows.reduce((a, b) => (b.outputTokens > a.outputTokens ? b : a));
    let mom: number | null = null;
    if (rows.length >= 2) {
      const last = rows[rows.length - 1];
      const prev = rows[rows.length - 2];
      if (prev.outputTokens > 0) mom = ((last.outputTokens - prev.outputTokens) / prev.outputTokens) * 100;
    }
    return { peak, mom };
  }, [monthly]);

  const isMonth = grain === "month" && monthlyData.length > 0;
  const data = useMemo<TrendRow[]>(
    () => (isMonth ? monthlyData : points.map((p) => ({ ...p, label: fmtBucket(p.bucket) }))),
    [isMonth, monthlyData, points],
  );
  const hourly = !isMonth && (data[0]?.bucket.includes("T") ?? false);

  // 方向 A 静态流体柱图数据 + 各来源区间汇总（供图例展示）
  const { fluidItems, grandTotal, sourceSummary, rowByKey } = useMemo(() => {
    const srcTotals = new Map<string, number>();
    const map = new Map<string, TrendRow>();
    let grand = 0;
    const items: FluidBarItem[] = data.map((d) => {
      const total = d.inputTokens + d.outputTokens;
      grand += total;
      map.set(d.bucket, d);
      if (d.bySource) {
        for (const [k, v] of Object.entries(d.bySource)) {
          if (v > 0) srcTotals.set(k, (srcTotals.get(k) ?? 0) + v);
        }
      }
      return {
        key: d.bucket,
        label: d.label,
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
    return { fluidItems: items, grandTotal: grand, sourceSummary: summary, rowByKey: map };
  }, [data]);

  const singleAny = (key: string) => data.filter((d: any) => d[key] != null).length === 1;
  const dotOf = (color: string, key: string, single: boolean): ((p: any) => any) => (p: any) => {
    const v = p.payload?.[key];
    return single && v != null ? (
      <circle key={p.index} cx={p.cx} cy={p.cy} r={3} fill={color} stroke="none" />
    ) : null;
  };
  const speedKey = view === "speed" ? "tokensPerSec" : "decodeTokensPerSec";
  const speedName = view === "speed" ? "总速度" : "解码速度";

  return (
    <Panel
      title={
        <>
          用量趋势
          <span className="ml-1.5 font-normal text-muted-foreground">
            {isMonth ? "按月" : hourly ? "按小时" : "按天"}
          </span>
        </>
      }
      sub={view === "tokens" ? "按来源 Token 占比磨砂融合 · 费用虚线叠加" : undefined}
      actions={
        <div className="flex items-center gap-2">
          <Segmented
            value={grain}
            options={GRAIN_SEG.map((g) => ({
              ...g,
              title: g.value === "month" ? "按月聚合" : "跨度 ≤24h 按小时,否则按天",
            }))}
            onChange={setGrain}
          />
          <Segmented value={view} options={SEG} onChange={setView} />
        </div>
      }
    >
      {view !== "tokens" ? (
        <>
          <ResponsiveContainer width="100%" height={320} className="px-1 pb-2">
            <ComposedChart data={data} margin={{ top: 8, right: 12, bottom: 0, left: 0 }}>
              <CartesianGrid stroke={palette.grid} strokeDasharray="2 8" strokeOpacity={0.55} vertical={false} />
              <XAxis
                dataKey="label"
                tick={{ fill: palette.tick, fontSize: 10.5 }}
                tickLine={false}
                axisLine={false}
                minTickGap={24}
              />
              <YAxis
                yAxisId="speed"
                tickFormatter={(v) => fmtSpeed(v)}
                tick={{ fill: palette.tick, fontSize: 10.5 }}
                tickLine={false}
                axisLine={false}
                width={64}
              />
              <Tooltip
                cursor={{ stroke: palette.tick, strokeDasharray: "4 4" }}
                content={({ active, payload, label }) => (
                  <ChartTip
                    active={active}
                    label={label}
                    rows={(payload ?? []).map((p: any) => ({
                      key: p.dataKey,
                      color: p.stroke ?? p.color,
                      name: p.name,
                      value: fmtSpeed(p.value),
                    }))}
                  />
                )}
              />
              <Line
                yAxisId="speed"
                type="monotone"
                dataKey={speedKey}
                name={speedName}
                stroke={palette.series[0]}
                strokeWidth={1.5}
                dot={dotOf(palette.series[0], speedKey, singleAny(speedKey))}
                isAnimationActive={false}
              />
            </ComposedChart>
          </ResponsiveContainer>
          <div className="flex flex-wrap items-center gap-4 px-4 pb-3 text-xs text-muted-foreground">
            <span className="inline-flex items-center gap-1.5">
              <span className="size-2 rounded-full" style={{ background: palette.series[0] }} />
              {speedName}
            </span>
            {isMonth && monthlyNote && (
              <>
                <span>
                  峰值月份 <span className="font-medium text-foreground">{monthlyNote.peak.bucket}</span>（输出{" "}
                  {fmtTokens(monthlyNote.peak.outputTokens)}）
                </span>
                {monthlyNote.mom != null && (
                  <span>
                    环比{" "}
                    <span
                      className={cn(
                        "font-medium tabular-nums",
                        monthlyNote.mom >= 0 ? "text-success" : "text-danger",
                      )}
                    >
                      {monthlyNote.mom >= 0 ? "+" : ""}
                      {monthlyNote.mom.toFixed(1)}%
                    </span>
                  </span>
                )}
              </>
            )}
          </div>
        </>
      ) : fluidItems.length === 0 ? (
        <div className="px-2 py-12 text-center text-[13px] text-muted-foreground">该时间范围内没有数据</div>
      ) : (
        <>
          <div className="px-1 pb-2">
            <FluidBarChart
              items={fluidItems}
              height={316}
              ariaLabel="用量趋势柱状图"
              showYAxis
              formatY={fmtTokens}
              showCostLine
              formatCost={fmtCostRaw}
              gridLines={4}
              reflection
              reflectionHeight={14}
              maxBarWidth={isMonth ? 52 : 42}
              minBarHeight={6}
              showPeakBadge
              prefix={isMonth ? "trend-month" : "trend-auto"}
              renderTooltip={(hit) => {
                const row = rowByKey.get(hit.item.key);
                if (!row) return null;
                const total = row.inputTokens + row.outputTokens;
                const sortedShares = [...hit.shares].sort((a, b) => b.value - a.value);
                return (
                  <HintCard className="w-[236px]">
                    <div className="flex items-baseline justify-between gap-2">
                      <span className="text-[10.5px] font-medium text-muted-foreground">{row.label}</span>
                      {row.cost > 0 && (
                        <span className="font-mono text-[10.5px] tabular-nums text-muted-foreground">
                          {fmtCostRaw(row.cost)}
                        </span>
                      )}
                    </div>
                    <div className="mt-1 flex items-baseline gap-1.5">
                      <span className="text-[18px] font-semibold leading-none tabular-nums text-foreground">
                        {fmtTokens(total)}
                      </span>
                      <span className="text-[10px] text-muted-foreground">总 Token</span>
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

                    <div className="mt-2 grid grid-cols-3 gap-1 border-t border-border/50 pt-1.5 text-[10px] tabular-nums">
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

          <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5 px-4 pb-3 text-xs text-muted-foreground">
            <span className="inline-flex items-center gap-1.5">
              总 token
              <span className="font-medium tabular-nums text-foreground">{fmtTokens(grandTotal)}</span>
            </span>
            {sourceSummary.map((s) => (
              <span key={s.id} className="inline-flex items-center gap-1.5">
                <span className="size-2 rounded-full" style={{ background: s.color }} />
                {s.label}
                {sourceSummary.length > 1 && (
                  <span className="tabular-nums opacity-70">{fmtShare(s.tokens, grandTotal)}</span>
                )}
              </span>
            ))}
            <span className="inline-flex items-center gap-1.5">
              <span
                className="inline-block h-0 w-3.5 border-t-[1.5px] border-dashed"
                style={{ borderColor: palette.cost }}
              />
              费用
            </span>
            {isMonth && monthlyNote && (
              <>
                <span>
                  峰值月份 <span className="font-medium text-foreground">{monthlyNote.peak.bucket}</span>（输出{" "}
                  {fmtTokens(monthlyNote.peak.outputTokens)}）
                </span>
                {monthlyNote.mom != null && (
                  <span>
                    环比{" "}
                    <span
                      className={cn(
                        "font-medium tabular-nums",
                        monthlyNote.mom >= 0 ? "text-success" : "text-danger",
                      )}
                    >
                      {monthlyNote.mom >= 0 ? "+" : ""}
                      {monthlyNote.mom.toFixed(1)}%
                    </span>
                  </span>
                )}
              </>
            )}
          </div>
        </>
      )}
    </Panel>
  );
}
