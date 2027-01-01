import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { ArrowUpRight, ChevronUp, Loader2, X } from "lucide-react";
import { Popover as PopoverPrimitive } from "radix-ui";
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
import { fmtCostRaw, fmtHitRatePct, fmtSeconds, fmtShare, fmtSpeed, fmtTokens } from "../format";
import { useChartPalette } from "../hooks/useChartPalette";
import { deriveSourceShade } from "../lib/fluidBarRenderer";
import type { MergedModelVariant } from "../lib/modelNormalize";
import {
  GRANULARITY_SUB_LABEL,
  bucketToTimeRange,
  describeAxisBucket,
  fmtAxisTickCompact,
  fmtBucketTooltip,
  inferGranularity,
  resolveGranularityConfig,
  resolveSnapshotBounds,
  rollupTrendSeries,
} from "../lib/trendGranularity";
import { useResolvedTheme } from "../theme";
import type { RequestLogDrillFilter } from "./RequestLog";
import { ChartMetric, ChartMetricsStrip } from "./ui/chart-metrics";
import { ChartTip } from "./ui/chart-tip";
import { barScale } from "./ui/data-viz";
import { FluidBarChart, type FluidBarItem, type FluidBarSegment } from "./ui/fluid-bar-chart";
import { Hint, HintCard, HINT_DELAY_DATA } from "./ui/hint";
import { Panel } from "./ui/panel";
import { Segmented } from "./ui/segmented";
import { cn } from "@/lib/utils";

type Metric = "tokens" | "cost" | "speed" | "flow" | "decodeSpeed" | "ttft" | "hitRate";
export type TrendValue = TrendSeriesValue;
export type TrendDatum = { bucket: string; values: Record<string, TrendValue> };

export interface TransformedTrendData {
  points: TrendDatum[];
  labels?: Map<string, string>;
  variants?: Map<string, MergedModelVariant[]>;
}

/** 低于 0.5% 的长尾系列统一归入「其他」，点击图例展开完整明细 */
const OTHER_SHARE_THRESHOLD = 0.005;
const FALLBACK_TOP_N = 8;
const OTHER = "其他";

const BASE_METRICS: { value: Metric; label: string }[] = [
  { value: "tokens", label: "Token" },
  { value: "cost", label: "费用" },
  { value: "speed", label: "总速度" },
  { value: "decodeSpeed", label: "解码速度" },
  { value: "flow", label: "流速" },
];

function fmtTinyShare(part: number, total: number): string {
  if (!(total > 0) || !(part > 0)) return "0%";
  const pct = (part / total) * 100;
  if (pct < 0.01) return "<0.01%";
  return fmtShare(part, total);
}

function colorOf(palette: ReturnType<typeof useChartPalette>, name: string, i: number): string {
  // 灰色固定给"其他";其余系列按稳定序号循环取色
  if (name === OTHER) return palette.series[palette.series.length - 1];
  return palette.series[i % (palette.series.length - 1)];
}

type PopupPlacement = {
  side: "bottom" | "left" | "right";
  align: "start" | "end";
};

/**
 * 底栏图例弹出方位计算：
 * 1. 底部空间充足时直接向下展开（右侧图例向左下、左侧图例向右下）；
 * 2. 底部空间不足时采用左/右侧向并顶边对齐（`align="start"`），向左下方或右下方延伸。
 */
function resolveLegendPlacement(el: HTMLElement | null, estimatedHeightPx = 220): PopupPlacement {
  if (!el || typeof window === "undefined") {
    return { side: "bottom", align: "start" };
  }
  const rect = el.getBoundingClientRect();
  const vw = window.innerWidth;
  const vh = window.innerHeight;
  const spaceBottom = vh - rect.bottom - 16;
  if (spaceBottom >= estimatedHeightPx + 28) {
    return { side: "bottom", align: rect.left > vw * 0.55 ? "end" : "start" };
  }
  const spaceRight = vw - rect.right - 16;
  const spaceLeft = rect.left - 16;
  if (spaceRight >= 380 && spaceRight >= spaceLeft) {
    return { side: "right", align: "start" };
  }
  if (spaceLeft >= 380) {
    return { side: "left", align: "start" };
  }
  return spaceRight >= spaceLeft
    ? { side: "right", align: "start" }
    : { side: "left", align: "start" };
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
  transformPoints,
  extraActions,
  showTtft = false,
  showHitRate = false,
  onDrillToLog,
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
  /** 可选前端系列归并转换（如模型同名全聚合），作用于当前激活分桶序列之上 */
  transformPoints?: (rawPoints: TrendDatum[]) => TransformedTrendData;
  /** 标题栏右侧附加控件（如「原始 | 聚合」切换器） */
  extraActions?: ReactNode;
  /** 是否在指标切换器中提供「首字」折线视图 */
  showTtft?: boolean;
  /** 是否在指标切换器中提供「命中率」折线视图 */
  showHitRate?: boolean;
  onDrillToLog?: (filter: RequestLogDrillFilter) => void;
}) {
  const metrics = useMemo(() => {
    const list = [...BASE_METRICS];
    if (showTtft) list.push({ value: "ttft", label: "首字" });
    if (showHitRate) list.push({ value: "hitRate", label: "命中率" });
    return list;
  }, [showTtft, showHitRate]);
  const theme = useResolvedTheme();
  const palette = useChartPalette();
  const [metric, setMetric] = useState<Metric>("tokens");
  const [grainOverride, setGrainOverride] = useState<TrendGranularity | null>(null);
  const [hoveredSeries, setHoveredSeries] = useState<string | null>(null);
  const [otherOpen, setOtherOpen] = useState(false);
  const [otherPlacement, setOtherPlacement] = useState<PopupPlacement>({
    side: "bottom",
    align: "start",
  });
  const [hintPlacements, setHintPlacements] = useState<Record<string, PopupPlacement>>({});
  const otherBtnRef = useRef<HTMLButtonElement>(null);
  const lineWrapRef = useRef<HTMLDivElement>(null);
  const [pinnedLine, setPinnedLine] = useState<{
    bucket: string;
    tipLabel: string;
    x: number;
    y: number;
    entries: Array<{ id: string; label: string; color: string; value: number }>;
  } | null>(null);
  const isBar = metric === "tokens" || metric === "cost";
  const snapshotBounds = useMemo(
    () => resolveSnapshotBounds(request?.range, dataUpdatedAt),
    [request?.range, dataUpdatedAt],
  );

  const rangeKey = request ? dashboardViewKey(request) : "";
  useEffect(() => {
    setGrainOverride(null);
    setHoveredSeries(null);
    setOtherOpen(false);
    setPinnedLine(null);
  }, [rangeKey]);

  // 切换原始/聚合分组模式时清除折线钉选，防止展示旧分组条目
  useEffect(() => {
    setPinnedLine(null);
  }, [transformPoints]);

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
  const refetchCustomTrend = customQuery.refetch;
  const lastSyncRef = useRef(dataUpdatedAt);
  useEffect(() => {
    if (dataUpdatedAt && dataUpdatedAt !== lastSyncRef.current) {
      lastSyncRef.current = dataUpdatedAt;
      if (needsCustomQuery) void refetchCustomTrend();
    }
  }, [dataUpdatedAt, needsCustomQuery, refetchCustomTrend]);

  const rawActivePoints = localRolledPoints
    ? localRolledPoints
    : needsCustomQuery && customQuery.data
      ? customQuery.data
      : points;

  const transformed = useMemo<TransformedTrendData>(() => {
    if (!transformPoints) return { points: rawActivePoints };
    return transformPoints(rawActivePoints);
  }, [rawActivePoints, transformPoints]);

  const activePoints = transformed.points;
  const resolveLabel = useMemo(() => {
    const map = transformed.labels;
    if (!map) return nameOf;
    return (key: string) => (key === OTHER ? OTHER : map.get(key) ?? nameOf(key));
  }, [transformed.labels, nameOf]);

  const activeGrain = useMemo<TrendGranularity>(() => {
    if (activePoints.length > 0) return inferGranularity(activePoints[0].bucket);
    return effectiveGrain;
  }, [activePoints, effectiveGrain]);

  // 按当前量纲（柱图取当前指标、速度折线取 Token）筛选占比 ≥ 0.5% 的系列，
  // 低于 0.5% 的非零长尾系列统一归入「其他」，支持点击弹出完整列表。
  const seriesInfo = useMemo(() => {
    const measureField: "tokens" | "cost" = metric === "cost" ? "cost" : "tokens";
    const totals = new Map<string, number>();
    let grand = 0;
    for (const p of activePoints) {
      for (const [name, v] of Object.entries(p.values)) {
        const val = v[measureField];
        if (val > 0) {
          totals.set(name, (totals.get(name) ?? 0) + val);
          grand += val;
        }
      }
    }

    // 极端情况下费用全为 0（尚未配单价）时，回退按 Token 选出可见系列以便展示空轴与结构
    if (grand <= 0 && measureField === "cost") {
      for (const p of activePoints) {
        for (const [name, v] of Object.entries(p.values)) {
          if (v.tokens > 0) {
            totals.set(name, (totals.get(name) ?? 0) + v.tokens);
          }
        }
      }
    }

    const sortedEntries = [...totals.entries()].sort((a, b) => b[1] - a[1]);
    let kept =
      grand > 0
        ? sortedEntries
            .filter(([, val]) => val / grand >= OTHER_SHARE_THRESHOLD)
            .map(([name]) => name)
        : sortedEntries.slice(0, FALLBACK_TOP_N).map(([name]) => name);

    if (kept.length === 0 && sortedEntries.length > 0) {
      kept = sortedEntries.slice(0, FALLBACK_TOP_N).map(([name]) => name);
    }

    const keptSet = new Set(kept);
    const otherItems =
      grand > 0
        ? sortedEntries
            .filter(([name, val]) => !keptSet.has(name) && val > 0)
            .map(([name, val]) => ({
              id: name,
              label: resolveLabel(name),
              value: val,
              share: val / grand,
            }))
        : [];

    const list = otherItems.length > 0 ? [...kept, OTHER] : kept;
    const rest = otherItems.reduce((s, item) => s + item.value, 0);
    return { list, totals, grand, rest, otherItems };
  }, [activePoints, metric, resolveLabel]);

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

  // 为「其他」弹窗内的各个长尾模型分配颜色：有彩色 Agent 归属的沿用 Agent 色系，中性源轮转 CDS 暖调色盘
  const otherColorMap = useMemo(() => {
    const map = new Map<string, string>();
    const perSourceRank = new Map<string, number>();
    const chromaticFallbacks = palette.series.filter((_, idx) => idx > 0 && idx < palette.series.length - 1);
    let fallbackIdx = 0;
    for (const item of seriesInfo.otherItems) {
      const src = sourceOf?.(item.id);
      if (src && src !== "zcode") {
        const rank = perSourceRank.get(src) ?? 0;
        perSourceRank.set(src, rank + 1);
        map.set(item.id, deriveSourceShade(src, rank, theme));
      } else {
        const pool = chromaticFallbacks.length > 0 ? chromaticFallbacks : palette.series;
        map.set(item.id, pool[fallbackIdx % pool.length]);
        fallbackIdx += 1;
      }
    }
    return map;
  }, [seriesInfo.otherItems, sourceOf, palette, theme]);

  const keyOf = useCallback(
    (name: string) => (topSet.has(name) ? name : series.includes(OTHER) ? OTHER : null),
    [topSet, series],
  );
  const colorOfName = useCallback(
    (name: string) => colorMap.get(name) ?? colorOf(palette, name, 0),
    [colorMap, palette],
  );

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
  }, [series, activePoints, metric, isBar, keyOf]);

  const isHitRate = metric === "hitRate";
  const isSpeedMetric = metric === "speed" || metric === "flow" || metric === "decodeSpeed";
  const fmtV =
    metric === "cost"
      ? fmtCostRaw
      : metric === "tokens"
        ? fmtTokens
        : metric === "ttft"
          ? fmtSeconds
          : metric === "hitRate"
            ? fmtHitRatePct
            : fmtSpeed;
  const lineUnit = metric === "ttft" || metric === "hitRate" ? "" : " tok/s";

  // 统一静态 Canvas 玻璃分段堆叠柱数据
  const { fluidItems, peakBucket, bucketRows } = useMemo(() => {
    if (!isBar) {
      return {
        fluidItems: [] as FluidBarItem[],
        peakBucket: null as { label: string; total: number } | null,
        bucketRows: new Map<
          string,
          { tipLabel: string; total: number; rows: Array<{ id: string; label: string; value: number; hex: string }> }
        >(),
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
            label: resolveLabel(name),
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
  }, [isBar, activePoints, stackOrder, metric, resolveLabel, colorOfName, keyOf, fmtV]);

  // 折线数据（总速度 / 解码速度 / 首字 / 命中率）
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
        if (metric === "ttft") {
          const tv = v.avgTtftMs;
          row[key] = tv != null && Number.isFinite(tv) && tv >= 0 ? tv : null;
        } else if (metric === "hitRate") {
          const hv = v.cacheHitRate;
          row[key] = hv != null && Number.isFinite(hv) && hv >= 0 ? hv : null;
        } else {
          row[key] =
            metric === "speed"
              ? v.tokensPerSec
              : metric === "flow"
                ? v.flowTokensPerSec ?? null
                : v.decodeTokensPerSec;
        }
      }
      return row;
    });
  }, [isBar, activePoints, series, metric, keyOf]);

  const { speedPeak, hasLinePoints, hitRateOverall } = useMemo(() => {
    if (isBar) {
      return {
        speedPeak: null as { value: number; series: string; bucket: string } | null,
        hasLinePoints: false,
        hitRateOverall: null as number | null,
      };
    }
    let bestVal = -1;
    let bestSeries = "";
    let bestBucket = "";
    let anyPoint = false;
    for (const row of lineData) {
      for (const name of series) {
        if (name === OTHER) continue;
        const v = row[name];
        if (typeof v === "number" && Number.isFinite(v)) {
          anyPoint = true;
          if (v > bestVal) {
            bestVal = v;
            bestSeries = resolveLabel(name);
            bestBucket = String(row.tipLabel ?? "");
          }
        }
      }
    }
    let overall: number | null = null;
    if (metric === "hitRate") {
      let readSum = 0;
      let promptSum = 0;
      for (const p of activePoints) {
        for (const v of Object.values(p.values)) {
          if ((v.promptTokens ?? 0) > 0) {
            readSum += v.cacheReadTokens ?? 0;
            promptSum += v.promptTokens ?? 0;
          }
        }
      }
      if (promptSum > 0) {
        overall = Math.min(100, Math.max(0, (readSum / promptSum) * 100));
      }
    }
    return {
      speedPeak: bestVal >= 0 ? { value: bestVal, series: bestSeries, bucket: bestBucket } : null,
      hasLinePoints: anyPoint,
      hitRateOverall: overall,
    };
  }, [isBar, lineData, series, resolveLabel, metric, activePoints]);

  // 孤立点可见性：左右相邻桶均为空时绘制圆点，避免低频模型断续出现时数据点隐身
  const isolatedDotOf = (color: string, key: string, opacity: number, radius: number): ((p: any) => any) =>
    (p: any) => {
      const idx: number = p.index;
      const v = lineData[idx]?.[key];
      if (v == null || !Number.isFinite(p.cx) || !Number.isFinite(p.cy)) return null;
      const prev = idx > 0 ? lineData[idx - 1]?.[key] : null;
      const next = idx < lineData.length - 1 ? lineData[idx + 1]?.[key] : null;
      if (prev != null || next != null) return null;
      return (
        <circle
          key={`${key}-${idx}`}
          cx={p.cx}
          cy={p.cy}
          r={radius}
          fill={color}
          fillOpacity={opacity}
          stroke="none"
        />
      );
    };

  const leadSeries = useMemo(() => {
    if (!isBar || stackOrder.length === 0) return null;
    const first = stackOrder.find((n) => n !== OTHER) ?? stackOrder[0];
    const val = metricTotals.get(first) ?? 0;
    if (val <= 0) return null;
    return {
      name: resolveLabel(first),
      share: fmtShare(val, metricGrand),
    };
  }, [isBar, stackOrder, metricTotals, metricGrand, resolveLabel]);

  const grainFetching = needsCustomQuery && customQuery.isFetching;
  const maxBarWidth = activeGrain === "month" || activeGrain === "week" ? 50 : 44;
  const leadLabel = queryKind === "modelTrend" ? "主力模型" : "主力供应商";
  const otherMaxVal = seriesInfo.otherItems[0]?.value ?? 1;

  // 将任意系列 id（含聚合模型规范键与「其他」长尾桶）解析为精确的请求日志下钻筛选
  const expandModelRawIds = (seriesId: string): string[] => {
    if (seriesId === OTHER) {
      const seen = new Set<string>();
      for (const item of seriesInfo.otherItems) {
        const variants = transformed.variants?.get(item.id);
        if (variants && variants.length > 0) {
          for (const v of variants) seen.add(v.modelId);
        } else {
          seen.add(item.id);
        }
      }
      return [...seen];
    }
    const variants = transformed.variants?.get(seriesId);
    if (variants && variants.length > 0) {
      return [...new Set(variants.map((v) => v.modelId))];
    }
    return [seriesId];
  };

  const drillBucketSeries = (bucket: string, seriesId: string | null) => {
    if (!onDrillToLog) return;
    const timeRange = bucketToTimeRange(bucket, snapshotBounds);
    if (!timeRange) return;
    setPinnedLine(null);

    if (!seriesId) {
      onDrillToLog({ timeRange, label: timeRange.label });
      return;
    }

    if (queryKind === "modelTrend") {
      const rawModels = expandModelRawIds(seriesId);
      const modelLabel =
        seriesId === OTHER
          ? `其他 (${seriesInfo.otherItems.length} 项)`
          : resolveLabel(seriesId);
      onDrillToLog({
        timeRange,
        models: rawModels.length > 0 ? rawModels : undefined,
        modelLabel,
        label: `${modelLabel} · ${timeRange.label}`,
      });
      return;
    }

    // providerTrend
    const rawProviders =
      seriesId === OTHER
        ? seriesInfo.otherItems.map((item) => item.id)
        : [seriesId];
    const providerLabel =
      seriesId === OTHER
        ? `其他 (${seriesInfo.otherItems.length} 项)`
        : resolveLabel(seriesId);
    onDrillToLog({
      timeRange,
      providers: rawProviders.length > 0 ? rawProviders : undefined,
      providerLabel,
      label: `${providerLabel} · ${timeRange.label}`,
    });
  };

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
        <div className="flex flex-wrap items-center gap-2">
          {extraActions}
          {granCfg.options.length > 1 && (
            <Segmented
              value={effectiveGrain}
              options={granCfg.options}
              onChange={(next) => {
                setGrainOverride(next === granCfg.defaultGranularity ? null : next);
                setPinnedLine(null);
              }}
            />
          )}
          <Segmented
            value={metric}
            options={metrics}
            onChange={(next) => {
              setMetric(next);
              setHoveredSeries(null);
              setOtherOpen(false);
              setPinnedLine(null);
            }}
          />
        </div>
      }
    >
      {series.length === 0 ? (
        <div className="px-2 py-10 text-center text-[12px] text-muted-foreground">暂无数据</div>
      ) : !isBar && !hasLinePoints ? (
        <div className="px-2 py-10 text-center text-[12px] text-muted-foreground">
          {metric === "flow"
            ? "该时间范围内暂无流速数据"
            : metric === "decodeSpeed"
              ? "该时间范围内暂无解码速度数据"
              : metric === "ttft"
                ? "该时间范围内暂无首字数据"
                : metric === "hitRate"
                  ? "该时间范围内暂无命中率数据"
                  : "该时间范围内暂无速度数据"}
        </div>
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
                {isHitRate && hitRateOverall != null && (
                  <ChartMetric label="区间均值" value={fmtHitRatePct(hitRateOverall)} />
                )}
                {speedPeak && (
                  <ChartMetric
                    label="单桶峰值"
                    value={`${fmtV(speedPeak.value)}${lineUnit}`}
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
                onPinnedRepeatClick={(hit, activeSegmentId) => {
                  const info = bucketRows.get(hit.item.key);
                  if (!info || info.total <= 0) return;
                  drillBucketSeries(hit.item.key, activeSegmentId);
                }}
                renderTooltip={(hit, ctx) => {
                  const info = bucketRows.get(hit.item.key);
                  if (!info) return null;
                  const canDrill = Boolean(ctx.pinned && onDrillToLog && info.total > 0);
                  const targetRow = ctx.activeSegmentId
                    ? info.rows.find((r) => r.id === ctx.activeSegmentId) ?? null
                    : null;
                  return (
                    <HintCard surface="opaque" className="relative w-[268px]">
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
                        <span className="text-[20px] font-semibold leading-none tabular-nums text-foreground">
                          {fmtV(info.total)}
                        </span>
                        <span className="text-[10.5px] text-muted-foreground">
                          {metric === "tokens" ? "总 Token" : "估算费用"}
                        </span>
                      </div>

                      {info.rows.length > 0 ? (
                        <div className="mt-2 space-y-0.5 border-t border-border/50 pt-2">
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
                            if (canDrill) {
                              return (
                                <button
                                  key={r.id}
                                  type="button"
                                  onClick={() => {
                                    ctx.onClose();
                                    drillBucketSeries(hit.item.key, r.id);
                                  }}
                                  title={`查看 ${r.label} 在 ${info.tipLabel} 的请求日志`}
                                  className={cn(
                                    "group/row flex w-full items-center gap-1.5 rounded-md px-1.5 py-0.5 text-left text-[11px] transition-colors hover:bg-accent/80",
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
                                      isTarget
                                        ? "font-medium text-foreground"
                                        : "text-muted-foreground group-hover/row:text-foreground",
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
                                  <ArrowUpRight
                                    size={11}
                                    className={cn(
                                      "shrink-0 text-muted-foreground transition-opacity",
                                      isTarget ? "opacity-80" : "opacity-0 group-hover/row:opacity-100",
                                    )}
                                  />
                                </button>
                              );
                            }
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

                      {canDrill && (
                        <div className="mt-2 flex items-center gap-1.5">
                          <button
                            type="button"
                            data-drill-action=""
                            onClick={() => {
                              ctx.onClose();
                              drillBucketSeries(hit.item.key, targetRow ? targetRow.id : null);
                            }}
                            className="flex min-w-0 flex-1 items-center justify-between gap-1.5 rounded-md border border-border/60 bg-accent/55 px-2 py-1 text-[10.5px] font-medium text-foreground transition-colors hover:border-clay/40 hover:bg-clay/12 hover:text-clay"
                          >
                            <span className="truncate">
                              {targetRow
                                ? `再点一次查看 ${targetRow.label}`
                                : "再点一次查看该时段日志"}
                            </span>
                            <ArrowUpRight size={12} className="shrink-0 opacity-80" />
                          </button>
                          {targetRow && info.rows.length > 1 && (
                            <button
                              type="button"
                              onClick={() => {
                                ctx.onClose();
                                drillBucketSeries(hit.item.key, null);
                              }}
                              title={`查看 ${info.tipLabel} 全部请求`}
                              className="shrink-0 rounded-md border border-border/60 px-2 py-1 text-[10.5px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
                            >
                              全部
                            </button>
                          )}
                        </div>
                      )}
                      {ctx.pinned && info.total <= 0 && (
                        <div className="mt-2 border-t border-border/40 pt-1.5 text-[10px] text-muted-foreground/80">
                          该时段无请求记录
                        </div>
                      )}
                    </HintCard>
                  );
                }}
              />
            </div>
          ) : (
            <div ref={lineWrapRef} className="relative px-1">
              <ResponsiveContainer width="100%" height={286}>
                <ComposedChart
                  data={lineData}
                  margin={{ top: 14, right: 48, bottom: 8, left: 0 }}
                  className={onDrillToLog ? "cursor-pointer" : undefined}
                  onClick={(state: any) => {
                    const idx = state?.activeTooltipIndex;
                    if (typeof idx !== "number" || idx < 0 || idx >= lineData.length) {
                      setPinnedLine(null);
                      return;
                    }
                    const row = lineData[idx];
                    const bucket = String(row.bucket ?? "");
                    if (!bucket) return;
                    const entries = series
                      .filter((name) => name !== OTHER)
                      .map((name) => ({
                        id: name,
                        label: resolveLabel(name),
                        color: colorOfName(name),
                        value: typeof row[name] === "number" ? (row[name] as number) : null,
                      }))
                      .filter(
                        (e): e is { id: string; label: string; color: string; value: number } =>
                          e.value != null &&
                          (metric === "ttft" || metric === "hitRate" ? e.value >= 0 : e.value > 0),
                      )
                      .sort((a, b) => b.value - a.value);

                    if (pinnedLine && pinnedLine.bucket === bucket) {
                      if (entries.length > 0 && onDrillToLog) {
                        drillBucketSeries(bucket, null);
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
                    allowDecimals={isSpeedMetric ? false : undefined}
                    tickFormatter={(v) => (isHitRate ? `${Math.round(v)}%` : fmtV(v))}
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
                          value: `${fmtV(p.value)}${lineUnit}`,
                        }));
                      return <ChartTip active={active} label={row?.tipLabel} rows={rows} />;
                    }}
                  />
                  {series.map((name) => {
                    if (name === OTHER) return null;
                    const color = colorOfName(name);
                    const dimmed = hoveredSeries != null && hoveredSeries !== name;
                    const opacity = dimmed ? 0.2 : 0.95;
                    return (
                      <Line
                        key={name}
                        type="monotone"
                        dataKey={(row: any) => row[name]}
                        name={resolveLabel(name)}
                        stroke={color}
                        strokeWidth={hoveredSeries === name ? 2.4 : 1.6}
                        strokeOpacity={opacity}
                        dot={isolatedDotOf(color, name, opacity, hoveredSeries === name ? 3.5 : 3)}
                        activeDot={{ r: 3.5, fill: color, stroke: "var(--card)", strokeWidth: 1.5 }}
                        isAnimationActive={false}
                      />
                    );
                  })}
                </ComposedChart>
              </ResponsiveContainer>
              {pinnedLine && (() => {
                const wrapW = lineWrapRef.current?.clientWidth ?? 640;
                const cardW = 264;
                const left = Math.max(
                  8,
                  Math.min(
                    wrapW - cardW - 8,
                    pinnedLine.x + 14 + cardW <= wrapW - 8 ? pinnedLine.x + 14 : pinnedLine.x - cardW - 14,
                  ),
                );
                const top = Math.max(8, Math.min(110, pinnedLine.y - 12));
                const canDrill = Boolean(onDrillToLog && pinnedLine.entries.length > 0);
                const speedTitle =
                  metric === "flow"
                    ? "流速"
                    : metric === "decodeSpeed"
                      ? "解码速度"
                      : metric === "ttft"
                        ? "首字"
                        : metric === "hitRate"
                          ? "命中率"
                          : "总速度";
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
                      <div className="cds-tip-in" data-side="bottom">
                        <HintCard surface="opaque" className="relative w-[264px]">
                          <button
                            type="button"
                            onClick={() => setPinnedLine(null)}
                            aria-label="关闭详情"
                            className="absolute right-1.5 top-1.5 inline-flex size-5 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
                          >
                            <X size={12} />
                          </button>
                          <div className="pr-5 text-[10.5px] font-medium text-muted-foreground">
                            {pinnedLine.tipLabel} · {speedTitle}
                          </div>
                          {pinnedLine.entries.length > 0 ? (
                            <div className="mt-2 max-h-[210px] space-y-0.5 overflow-y-auto border-t border-border/50 pt-1.5">
                              {pinnedLine.entries.map((entry) =>
                                canDrill ? (
                                  <button
                                    key={entry.id}
                                    type="button"
                                    onClick={() => drillBucketSeries(pinnedLine.bucket, entry.id)}
                                    title={`查看 ${entry.label} 在 ${pinnedLine.tipLabel} 的请求日志`}
                                    className="group/row flex w-full items-center gap-1.5 rounded-md px-1.5 py-0.5 text-left text-[11px] transition-colors hover:bg-accent/80"
                                  >
                                    <span className="size-2 shrink-0 rounded-full" style={{ background: entry.color }} />
                                    <span className="min-w-0 truncate text-muted-foreground group-hover/row:text-foreground">
                                      {entry.label}
                                    </span>
                                    <span className="ml-auto shrink-0 font-mono tabular-nums text-foreground">
                                      {fmtV(entry.value)}
                                      {lineUnit}
                                    </span>
                                    <ArrowUpRight
                                      size={11}
                                      className="shrink-0 text-muted-foreground opacity-0 transition-opacity group-hover/row:opacity-100"
                                    />
                                  </button>
                                ) : (
                                  <div key={entry.id} className="flex items-center gap-1.5 px-1.5 py-0.5 text-[11px]">
                                    <span className="size-2 shrink-0 rounded-full" style={{ background: entry.color }} />
                                    <span className="min-w-0 truncate text-muted-foreground">{entry.label}</span>
                                    <span className="ml-auto shrink-0 font-mono tabular-nums text-foreground">
                                      {fmtV(entry.value)}
                                      {lineUnit}
                                    </span>
                                  </div>
                                ),
                              )}
                            </div>
                          ) : (
                            <div className="mt-2 border-t border-border/50 pt-2 text-[11px] text-muted-foreground">
                              该时段无{metric === "hitRate" ? "命中率" : metric === "ttft" ? "首字" : metric === "flow" ? "流速" : "速度"}数据
                            </div>
                          )}
                          {canDrill && (
                            <button
                              type="button"
                              data-drill-action=""
                              onClick={() => drillBucketSeries(pinnedLine.bucket, null)}
                              className="mt-2 flex w-full items-center justify-between gap-1.5 rounded-md border border-border/60 bg-accent/55 px-2 py-1 text-[10.5px] font-medium text-foreground transition-colors hover:border-clay/40 hover:bg-clay/12 hover:text-clay"
                            >
                              <span className="truncate">再点一次查看该时段全部日志</span>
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
          )}

          {/* 紧凑交互式底栏图例：悬停突出对应系列，点击「其他」弹出收纳的完整明细列表 */}
          <div className="mt-1.5 flex flex-wrap items-center gap-x-3 gap-y-1 px-2 text-[11.5px] text-muted-foreground">
            {stackOrder.map((name) => {
              if (!isBar && name === OTHER) return null;
              const share =
                name === OTHER
                  ? seriesInfo.rest
                  : isBar
                    ? metricTotals.get(name) ?? 0
                    : seriesInfo.totals.get(name) ?? 0;
              const shareBase = isBar ? metricGrand : seriesInfo.grand;
              const label = resolveLabel(name);
              const active = hoveredSeries === name || (name === OTHER && otherOpen);
              const dimmed = hoveredSeries != null && !active;

              if (name === OTHER && seriesInfo.otherItems.length > 0) {
                const detailFmt = metric === "cost" ? fmtCostRaw : fmtTokens;
                return (
                  <PopoverPrimitive.Root
                    key={name}
                    open={otherOpen}
                    onOpenChange={(next) => {
                      if (next) {
                        const estH = Math.min(390, 96 + seriesInfo.otherItems.length * 36);
                        setOtherPlacement(resolveLegendPlacement(otherBtnRef.current, estH));
                      }
                      setOtherOpen(next);
                    }}
                  >
                    <PopoverPrimitive.Trigger asChild>
                      <button
                        ref={otherBtnRef}
                        type="button"
                        onMouseEnter={(e) => {
                          setHoveredSeries(name);
                          const estH = Math.min(390, 96 + seriesInfo.otherItems.length * 36);
                          setOtherPlacement(resolveLegendPlacement(e.currentTarget, estH));
                        }}
                        onMouseLeave={() => setHoveredSeries(null)}
                        className={cn(
                          "inline-flex items-center gap-1.5 rounded-full border border-transparent px-1.5 py-0.5 transition-colors hover:border-border/80 hover:bg-accent/50 hover:text-foreground",
                          dimmed && "opacity-40",
                          active && "border-border/80 bg-accent/60 text-foreground",
                        )}
                      >
                        <span className="size-2 shrink-0 rounded-full" style={{ background: colorOfName(name) }} />
                        <span>{label}</span>
                        <span className="rounded-full bg-accent px-1 py-px text-[10px] tabular-nums text-muted-foreground">
                          {seriesInfo.otherItems.length}
                        </span>
                        {shareBase > 0 && (
                          <span className="shrink-0 tabular-nums opacity-80">{fmtShare(share, shareBase)}</span>
                        )}
                        <ChevronUp
                          size={11}
                          className={cn("opacity-60 transition-transform", !otherOpen && "rotate-180")}
                        />
                      </button>
                    </PopoverPrimitive.Trigger>
                    <PopoverPrimitive.Portal>
                      <PopoverPrimitive.Content
                        side={otherPlacement.side}
                        align={otherPlacement.align}
                        sideOffset={8}
                        collisionPadding={12}
                        className="z-[70] outline-none"
                      >
                        <div
                          className="cds-tip-in"
                          data-side={otherPlacement.side}
                          style={{
                            transformOrigin:
                              otherPlacement.side === "left"
                                ? "top right"
                                : otherPlacement.side === "right"
                                  ? "top left"
                                  : otherPlacement.align === "end"
                                    ? "top right"
                                    : "top left",
                          }}
                        >
                          <HintCard
                            surface="opaque"
                            className="relative w-max min-w-[380px] max-w-[min(540px,calc(100vw-32px))]"
                          >
                            <button
                              type="button"
                              onClick={() => setOtherOpen(false)}
                              aria-label="关闭其他明细"
                              className="absolute right-2 top-2 inline-flex size-5 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
                            >
                              <X size={12} />
                            </button>
                            <div className="pr-6 text-[10.5px] font-medium text-muted-foreground">
                              其他明细 · 收纳 {seriesInfo.otherItems.length} 项（单项占比 &lt; 0.5%）
                            </div>
                            <div className="mt-1 flex items-baseline gap-2">
                              <span className="text-[20px] font-semibold leading-none tabular-nums text-foreground">
                                {detailFmt(seriesInfo.rest)}
                              </span>
                              <span className="text-[10.5px] text-muted-foreground">
                                {metric === "cost" ? "合计估算费用" : "合计 Token"}
                              </span>
                              {seriesInfo.grand > 0 && (
                                <span className="ml-auto rounded-full bg-accent px-1.5 py-0.5 font-mono text-[10px] tabular-nums text-muted-foreground">
                                  共占 {fmtTinyShare(seriesInfo.rest, seriesInfo.grand)}
                                </span>
                              )}
                            </div>

                            {seriesInfo.rest > 0 && seriesInfo.otherItems.length > 1 && (
                              <div className="mt-2.5 flex h-1.5 w-full overflow-hidden rounded-full bg-accent/70">
                                {seriesInfo.otherItems.slice(0, 20).map((item, idx) => (
                                  <span
                                    key={item.id}
                                    style={{
                                      width: `${Math.max(1.5, (item.value / seriesInfo.rest) * 100)}%`,
                                      background:
                                        otherColorMap.get(item.id) ??
                                        palette.series[idx % (palette.series.length - 1)],
                                    }}
                                  />
                                ))}
                              </div>
                            )}

                            <div className="mt-2.5 max-h-[320px] space-y-1 overflow-y-auto border-t border-border/50 pt-2 pr-1">
                              {seriesInfo.otherItems.map((item, idx) => {
                                const pctW = barScale(item.value, otherMaxVal) * 100;
                                const itemColor =
                                  otherColorMap.get(item.id) ??
                                  palette.series[idx % (palette.series.length - 1)];
                                return (
                                  <div
                                    key={item.id}
                                    className="flex flex-col gap-1 rounded-md px-1.5 py-1 transition-colors hover:bg-accent/50"
                                  >
                                    <div className="flex items-center gap-2 text-[11.5px]">
                                      <span
                                        className="size-2 shrink-0 rounded-full"
                                        style={{ background: itemColor }}
                                      />
                                      <span className="min-w-0 flex-1 truncate font-mono text-foreground" title={item.label}>
                                        {item.label}
                                      </span>
                                      <span className="shrink-0 font-mono tabular-nums text-foreground">
                                        {detailFmt(item.value)}
                                      </span>
                                      <span className="w-[46px] shrink-0 text-right font-mono text-[10.5px] tabular-nums text-muted-foreground">
                                        {fmtTinyShare(item.value, seriesInfo.grand)}
                                      </span>
                                    </div>
                                    <div className="h-1 w-full overflow-hidden rounded-full bg-accent/60">
                                      <div
                                        className="h-full rounded-full"
                                        style={{
                                          width: `${pctW}%`,
                                          background: itemColor,
                                        }}
                                      />
                                    </div>
                                  </div>
                                );
                              })}
                            </div>
                          </HintCard>
                        </div>
                      </PopoverPrimitive.Content>
                    </PopoverPrimitive.Portal>
                  </PopoverPrimitive.Root>
                );
              }

              const rawVariants = transformed.variants?.get(name);
              const variants = rawVariants?.filter((v) =>
                metric === "cost" ? v.cost > 0 || v.tokens > 0 : v.tokens > 0,
              );
              const hasMergedVariants = Boolean(variants && variants.length > 1);
              const chipButton = (
                <button
                  key={name}
                  type="button"
                  title={hasMergedVariants ? undefined : label}
                  onMouseEnter={(e) => {
                    setHoveredSeries(name);
                    if (hasMergedVariants && variants) {
                      const estH = Math.min(340, 76 + variants.length * 34);
                      const nextPlace = resolveLegendPlacement(e.currentTarget, estH);
                      setHintPlacements((prev) => {
                        const cur = prev[name];
                        if (cur && cur.side === nextPlace.side && cur.align === nextPlace.align) {
                          return prev;
                        }
                        return { ...prev, [name]: nextPlace };
                      });
                    }
                  }}
                  onMouseLeave={() => setHoveredSeries(null)}
                  className={cn(
                    "inline-flex max-w-[230px] items-center gap-1.5 rounded px-1 py-0.5 transition-opacity hover:text-foreground",
                    dimmed && "opacity-40",
                    active && "text-foreground",
                  )}
                >
                  <span className="size-2 shrink-0 rounded-full" style={{ background: colorOfName(name) }} />
                  <span className="truncate">{label}</span>
                  {hasMergedVariants && (
                    <span className="shrink-0 rounded-full bg-accent px-1 py-px text-[9.5px] tabular-nums text-muted-foreground">
                      {variants!.length}
                    </span>
                  )}
                  {isBar && shareBase > 0 && (
                    <span className="shrink-0 tabular-nums opacity-75">{fmtShare(share, shareBase)}</span>
                  )}
                </button>
              );

              if (hasMergedVariants && variants) {
                const variantSum = variants.reduce(
                  (s, v) => s + (metric === "cost" ? v.cost : v.tokens),
                  0,
                );
                const maxVariantVal = Math.max(
                  ...variants.map((v) => (metric === "cost" ? v.cost : v.tokens)),
                  1,
                );
                const valFmt = metric === "cost" ? fmtCostRaw : fmtTokens;
                const seriesHex = colorOfName(name);
                const placement = hintPlacements[name] ?? { side: "bottom", align: "start" };
                return (
                  <Hint
                    key={name}
                    side={placement.side}
                    align={placement.align}
                    openDelay={HINT_DELAY_DATA}
                    className="w-max min-w-[360px] max-w-[min(540px,calc(100vw-32px))] bg-popover backdrop-blur-none"
                    content={
                      <div>
                        <div className="text-[10px] font-medium text-muted-foreground">
                          同种模型聚合 · 合并 {variants.length} 个调用名
                        </div>
                        <div className="mt-1 flex items-baseline justify-between gap-2">
                          <span className="inline-flex min-w-0 items-center gap-1.5">
                            <span
                              className="size-2 shrink-0 rounded-full"
                              style={{ background: seriesHex }}
                            />
                            <span className="truncate font-mono text-[12px] font-semibold text-foreground">
                              {label}
                            </span>
                          </span>
                          <span className="shrink-0 font-mono text-[12px] font-semibold tabular-nums text-foreground">
                            {valFmt(variantSum)}
                          </span>
                        </div>
                        <div className="mt-2 space-y-1.5 border-t border-border/50 pt-2">
                          {variants.map((v) => {
                            const mv = metric === "cost" ? v.cost : v.tokens;
                            return (
                              <div key={v.modelId} className="space-y-0.5">
                                <div className="flex items-center gap-2 text-[11.5px]">
                                  <span className="min-w-0 flex-1 truncate font-mono text-foreground">
                                    {v.modelId}
                                  </span>
                                  <span className="shrink-0 font-mono tabular-nums text-foreground">
                                    {valFmt(mv)}
                                  </span>
                                  {variantSum > 0 && (
                                    <span className="w-[46px] shrink-0 text-right font-mono text-[10.5px] tabular-nums text-muted-foreground">
                                      {fmtTinyShare(mv, variantSum)}
                                    </span>
                                  )}
                                </div>
                                <div className="h-1 w-full overflow-hidden rounded-full bg-accent/60">
                                  <div
                                    className="h-full rounded-full"
                                    style={{
                                      width: `${barScale(mv, maxVariantVal) * 100}%`,
                                      background: seriesHex,
                                    }}
                                  />
                                </div>
                              </div>
                            );
                          })}
                        </div>
                      </div>
                    }
                  >
                    {chipButton}
                  </Hint>
                );
              }

              return chipButton;
            })}
          </div>
        </>
      )}
    </Panel>
  );
}
