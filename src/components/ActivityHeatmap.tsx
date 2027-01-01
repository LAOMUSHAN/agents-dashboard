import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type FocusEvent as ReactFocusEvent,
  type MouseEvent as ReactMouseEvent,
} from "react";
import { ArrowUpRight, CalendarDays, ChevronDown, Loader2, X } from "lucide-react";
import type { HeatCell } from "../../shared/types";
import type { Committed } from "../data/committed";
import type { ViewRequest } from "../data/requests";
import { fmtTokens } from "../format";
import { useTodayStart } from "../hooks/useTodayStart";
import { DAY_MS, addDays, startOfDay, startOfMonth, startOfWeek } from "../lib/day";
import { buildOklabCssGradient } from "../lib/fluidBarRenderer";
import { SOURCE_ORDER, isSourceId, sourceColorVar, sourceLabel } from "../lib/sourceRegistry";
import {
  dayHourToTimeRange,
  dayToTimeRange,
  describeAxisBucket,
  resolveSnapshotBounds,
  type DrillTimeRange,
} from "../lib/trendGranularity";
import { useResolvedTheme, type ResolvedTheme } from "../theme";
import type { RequestLogDrillFilter } from "./RequestLog";
import { ChartMetric, ChartMetricsStrip } from "./ui/chart-metrics";
import { barScale } from "./ui/data-viz";
import { FluidBarChart, type FluidBarItem } from "./ui/fluid-bar-chart";
import { HintCard, Hint, HintText } from "./ui/hint";
import { Panel } from "./ui/panel";
import { Segmented } from "./ui/segmented";
import { cn } from "@/lib/utils";

type Mode = "single" | "dates" | "bars";

type TipBase = {
  cellKey: string;
  label: string;
  time: string;
  tokens: number;
  bySource?: Record<string, number>;
  share: number;
  shareRange: number;
  shareLabel: string;
  /** 可下钻的精确时间区间；合计行不设此字段（仅看数不跳转），0 Token 格设为 null */
  drillRange?: DrillTimeRange | null;
};
type CellTip = TipBase & {
  left: number;
  top: number;
  placement: "top" | "bottom";
  align: "center" | "left" | "right";
};

type HoverFn = (
  e: ReactMouseEvent<HTMLElement> | ReactFocusEvent<HTMLElement>,
  base: TipBase,
  anchor?: Element | null,
) => void;
type PinFn = (e: ReactMouseEvent<HTMLElement>, base: TipBase, anchor?: Element | null) => void;

const HOURS = Array.from({ length: 24 }, (_, h) => h);
const DOW_CN = ["日", "一", "二", "三", "四", "五", "六"];
const LEVELS = ["bg-muted/45", "bg-clay/30", "bg-clay/50", "bg-clay/75", "bg-clay"];
const LEVEL_ALPHA_DARK = [0, 0.34, 0.56, 0.78, 1];
const LEVEL_ALPHA_LIGHT = [0, 0.28, 0.48, 0.74, 0.96];
/** Others 纯时段的中性灰阶（不参与色相；只保留「有调用」的强度信号） */
const NEUTRAL_ALPHA_DARK = [0, 0.14, 0.26, 0.38, 0.52];
const NEUTRAL_ALPHA_LIGHT = [0, 0.16, 0.28, 0.4, 0.52];

/**
 * 拆出 Others：它只计入总量、悬停卡与下钻，不参与热力图的色相融合。
 * clean 为去掉 Others 后的来源占比（用于 OKLab 融合）；othersShare 为 Others 占比。
 */
function splitOthers(bySource?: Record<string, number>): {
  clean?: Record<string, number>;
  othersShare: number;
} {
  if (!bySource) return { clean: undefined, othersShare: 0 };
  let total = 0;
  let others = 0;
  const clean: Record<string, number> = {};
  for (const [k, v] of Object.entries(bySource)) {
    if (v <= 0) continue;
    total += v;
    if (k === "others") others += v;
    else clean[k] = v;
  }
  return {
    clean: Object.keys(clean).length > 0 ? clean : undefined,
    othersShare: total > 0 ? others / total : 0,
  };
}

function stripOthersForColor(bySource?: Record<string, number>): Record<string, number> | undefined {
  return splitOthers(bySource).clean;
}
const GRID_COLS = "84px repeat(24, minmax(0, 1fr)) 72px 54px";
const HOUR_VIEW_OPTIONS = [
  { value: "hour", label: "按小时" },
  { value: "day", label: "按天" },
] as const;

function dayKey(d: Date): string {
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

function parseDay(key: string): Date {
  const [y, m, d] = key.split("-").map(Number);
  return new Date(y, m - 1, d);
}

function fmtDay(key: string): string {
  const d = parseDay(key);
  return `${d.getMonth() + 1}/${d.getDate()}`;
}

function fmtLongDay(key: string): string {
  const d = parseDay(key);
  return `${d.getMonth() + 1}月${d.getDate()}日`;
}

function weekday(key: string): string {
  return `周${DOW_CN[parseDay(key).getDay()]}`;
}

function lastNDays(today: Date, n: number): string[] {
  return Array.from({ length: n }, (_, i) => dayKey(addDays(today, i - n + 1)));
}

/** 闭区间日期列表；上限 400 天，避免异常输入把渲染拖死 */
function dayKeys(from: string, to: string): string[] {
  const out: string[] = [];
  let cur = parseDay(from);
  const end = parseDay(to);
  while (cur <= end && out.length < 400) {
    out.push(dayKey(cur));
    cur = addDays(cur, 1);
  }
  return out;
}

function spanDays(from: string, to: string): number {
  return Math.max(1, Math.round((parseDay(to).getTime() - parseDay(from).getTime()) / DAY_MS) + 1);
}

function clamp(n: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, n));
}

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

function hourRange(h: number): string {
  return `${pad2(h)}:00–${pad2(h + 1)}:00`;
}

function fmtPct(v: number): string {
  const p = v * 100;
  if (p >= 10) return `${Math.round(p)}%`;
  if (p >= 1) return `${p.toFixed(1)}%`;
  return p > 0 ? "<1%" : "0%";
}

function mergeSources(target: Record<string, number>, src?: Record<string, number>) {
  if (!src) return;
  for (const [k, v] of Object.entries(src)) {
    if (v > 0) target[k] = (target[k] ?? 0) + v;
  }
}

function sortedSourceBreakdown(bySource?: Record<string, number>) {
  if (!bySource) return [];
  const entries = Object.entries(bySource)
    .filter(([, v]) => v > 0)
    .sort((a, b) => b[1] - a[1]);
  const total = entries.reduce((s, [, v]) => s + v, 0);
  if (total <= 0) return [];
  return entries.map(([id, value]) => ({
    id,
    label: sourceLabel(id),
    color: id === "others" ? "var(--cds-text-muted)" : sourceColorVar(id),
    value,
    share: value / total,
  }));
}

function SourceLegend({ sources }: { sources: string[] }) {
  if (sources.length <= 1) return null;
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[10px] text-muted-foreground">
      {sources.map((id) => (
        <span
          key={id}
          className="inline-flex items-center gap-1.5"
          title={id === "others" ? "外部调用仅计入总量，不参与热力图着色" : undefined}
        >
          <span
            aria-hidden
            className="size-2 rounded-full"
            style={{
              background: id === "others" ? "var(--cds-text-muted)" : sourceColorVar(id),
            }}
          />
          {sourceLabel(id)}
          {id === "others" && (
            <span className="text-[9.5px] text-muted-foreground/60">仅计入总量</span>
          )}
        </span>
      ))}
    </div>
  );
}

function Legend({ cap }: { cap?: number }) {
  const legend = (
    <div className="flex items-center gap-1.5 text-[10px] text-muted-foreground">
      <span>少</span>
      {LEVELS.map((c, i) => (
        <span key={i} className={cn("size-2.5 rounded-[3px]", c)} />
      ))}
      <span>多</span>
    </div>
  );
  if (!cap || cap <= 0) return legend;
  return (
    <Hint
      align="end"
      className="w-[270px]"
      content={
        <HintText title="色阶与融合口径">
          深浅按区间内非零小时的 P90 归一化（{fmtTokens(cap)} Token）；多来源时段按各 Agent 的 Token 占比做 OKLab 柔焦融合，外部调用仅计入总量、不参与着色。
        </HintText>
      }
    >
      {legend}
    </Hint>
  );
}

function ShareBar({ label, value }: { label: string; value: number }) {
  const width = value > 0 ? Math.min(100, Math.max(2, value * 100)) : 0;
  return (
    <div>
      <div className="flex items-center justify-between text-[10px] text-muted-foreground">
        <span>{label}</span>
        <span className="tabular-nums text-foreground">{fmtPct(value)}</span>
      </div>
      <div className="mt-1 h-1 overflow-hidden rounded-full bg-accent">
        <div className="h-full rounded-full bg-clay transition-[width]" style={{ width: `${width}%` }} />
      </div>
    </div>
  );
}

function HeatTip({
  tip,
  expanded,
  onClose,
  onDrill,
}: {
  tip: CellTip;
  expanded?: boolean;
  onClose?: () => void;
  onDrill?: (sourceId?: string) => void;
}) {
  const breakdown = sortedSourceBreakdown(tip.bySource);
  const canDrill = Boolean(expanded && onDrill && tip.drillRange && tip.tokens > 0);
  const isEmptyDrillable = Boolean(expanded && tip.drillRange === null && tip.tokens <= 0);
  return (
    <HintCard surface="opaque" className={cn("relative", expanded ? "w-[238px]" : "w-[214px]")}>
      {expanded && (
        <button
          type="button"
          onClick={onClose}
          aria-label="关闭详情"
          className="absolute right-1.5 top-1.5 inline-flex size-5 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
        >
          <X size={12} />
        </button>
      )}
      <div className="pr-5 text-[10px] font-medium tracking-[0.04em] text-muted-foreground">{tip.label}</div>
      <div className="mt-1 flex items-baseline gap-1.5">
        <span className="text-[20px] font-semibold leading-none tabular-nums text-foreground">
          {fmtTokens(tip.tokens)}
        </span>
        <span className="text-[10.5px] text-muted-foreground">Token</span>
      </div>
      <div className="mt-1 text-[10.5px] tabular-nums text-muted-foreground">{tip.time}</div>

      {/* 按来源占比拆解：清楚印证柱体/格子的融合色；固定态下若支持下钻可直接点来源行查看对应日志 */}
      {breakdown.length > 0 && (
        <div className="mt-2 space-y-0.5 border-t border-border/50 pt-2">
          {breakdown.length > 1 && (
            <div className="mb-1.5 flex h-1.5 w-full overflow-hidden rounded-full bg-accent/60">
              {breakdown.map((b) => (
                <span
                  key={b.id}
                  style={{
                    width: `${Math.max(2, b.share * 100)}%`,
                    background: b.color,
                  }}
                />
              ))}
            </div>
          )}
          {breakdown.map((b) =>
            canDrill && breakdown.length > 1 ? (
              <button
                key={b.id}
                type="button"
                onClick={() => onDrill?.(b.id)}
                title={`查看 ${b.label} 在 ${tip.drillRange?.label} 的请求日志`}
                className="group/row flex w-full items-center gap-1.5 rounded-md px-1 py-0.5 text-left text-[10.5px] transition-colors hover:bg-accent/70"
              >
                <span className="size-1.5 shrink-0 rounded-full" style={{ background: b.color }} />
                <span className="text-muted-foreground group-hover/row:text-foreground">{b.label}</span>
                <span className="ml-auto font-mono tabular-nums text-foreground">{fmtTokens(b.value)}</span>
                <span className="w-[34px] text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                  {fmtPct(b.share)}
                </span>
                <ArrowUpRight
                  size={11}
                  className="shrink-0 text-muted-foreground opacity-0 transition-opacity group-hover/row:opacity-100"
                />
              </button>
            ) : (
              <div key={b.id} className="flex items-center gap-1.5 py-0.5 text-[10.5px]">
                <span className="size-1.5 shrink-0 rounded-full" style={{ background: b.color }} />
                <span className="text-muted-foreground">{b.label}</span>
                <span className="ml-auto font-mono tabular-nums text-foreground">{fmtTokens(b.value)}</span>
                <span className="w-[34px] text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                  {fmtPct(b.share)}
                </span>
              </div>
            ),
          )}
        </div>
      )}

      {expanded ? (
        <div className="mt-2.5 space-y-2 border-t border-border/50 pt-2">
          <ShareBar label={tip.shareLabel} value={tip.share} />
          {tip.shareLabel !== "占区间" && Math.abs(tip.share - tip.shareRange) > 0.0005 && (
            <ShareBar label="占区间" value={tip.shareRange} />
          )}
        </div>
      ) : (
        <div className="mt-1.5 flex items-center justify-between gap-2 border-t border-border/40 pt-1.5 text-[10px] text-muted-foreground">
          <span>{tip.shareLabel}</span>
          <span className="tabular-nums text-foreground">{fmtPct(tip.share)}</span>
        </div>
      )}

      {canDrill && (
        <button
          type="button"
          data-drill-action=""
          onClick={() => onDrill?.()}
          className="mt-2 flex w-full items-center justify-between gap-1.5 rounded-md border border-border/60 bg-accent/55 px-2 py-1 text-[10.5px] font-medium text-foreground transition-colors hover:border-clay/40 hover:bg-clay/12 hover:text-clay"
        >
          <span className="truncate">再点一次或点此查看日志</span>
          <ArrowUpRight size={12} className="shrink-0 opacity-80" />
        </button>
      )}
      {isEmptyDrillable && (
        <div className="mt-2 border-t border-border/40 pt-1.5 text-[10px] text-muted-foreground/80">
          该时段无请求记录
        </div>
      )}
    </HintCard>
  );
}

function TipLayer({
  tip,
  expanded,
  onClose,
  onDrill,
}: {
  tip: CellTip;
  expanded?: boolean;
  onClose?: () => void;
  onDrill?: (sourceId?: string) => void;
}) {
  const origin = `${tip.placement === "top" ? "bottom" : "top"} ${
    tip.align === "left" ? "left" : tip.align === "right" ? "right" : "center"
  }`;
  return (
    <div
      className={cn(
        "absolute z-50",
        tip.align === "center" && "-translate-x-1/2",
        tip.align === "right" && "-translate-x-full",
        tip.placement === "top" && "-translate-y-full",
        expanded ? "pointer-events-auto" : "pointer-events-none",
      )}
      style={{
        left: tip.left,
        top: tip.placement === "top" ? tip.top - 8 : tip.top + 8,
      }}
    >
      <div
        data-heat-card={expanded ? "" : undefined}
        className="cds-tip-in"
        data-side={tip.placement}
        key={expanded ? tip.cellKey : "hover"}
        style={{ transformOrigin: origin }}
      >
        <HeatTip tip={tip} expanded={expanded} onClose={onClose} onDrill={onDrill} />
      </div>
    </div>
  );
}

function HeatCellButton({
  base,
  levelIdx,
  theme,
  rowH,
  delay = 0,
  pinned,
  onHover,
  onPin,
  onLeave,
}: {
  base: TipBase;
  levelIdx: number;
  theme: ResolvedTheme;
  rowH: number;
  delay?: number;
  pinned: boolean;
  onHover: HoverFn;
  onPin: PinFn;
  onLeave: () => void;
}) {
  const alpha = (theme === "dark" ? LEVEL_ALPHA_DARK : LEVEL_ALPHA_LIGHT)[levelIdx] ?? 0;
  const neutralAlpha = (theme === "dark" ? NEUTRAL_ALPHA_DARK : NEUTRAL_ALPHA_LIGHT)[levelIdx] ?? 0;
  const { clean, othersShare } = splitOthers(base.bySource);
  const pureOthers = levelIdx > 0 && !clean && othersShare > 0;
  // 多层 2D 极光渐变先以满不透明度合成，再由独立填充层统一做 opacity 缩放，避免角部叠加强度漂移
  const bg =
    levelIdx > 0 && clean
      ? buildOklabCssGradient(clean, theme, { alpha: 1, direction: "to top" })
      : null;
  // Others 不参与着色：混合格按非 Others 占比减弱亮度，避免 90% Others 的格被满强度染成别源颜色
  const fillAlpha = alpha * (1 - 0.7 * othersShare);

  return (
    <button
      type="button"
      data-heat-cell
      aria-label={`${base.label} ${base.time}，${fmtTokens(base.tokens)} Token`}
      aria-pressed={pinned}
      className={cn(
        "heat-cell heat-cell-in relative w-full overflow-hidden rounded-[3px] outline-none hover:z-10 hover:scale-[1.12] focus-visible:z-10 focus-visible:ring-2 focus-visible:ring-clay/50",
        !bg && !pureOthers && LEVELS[levelIdx],
        pinned && "ring-2 ring-clay/70",
      )}
      style={{
        height: rowH,
        animationDelay: `${delay}ms`,
      }}
      onMouseEnter={(e) => onHover(e, base)}
      onMouseLeave={onLeave}
      onFocus={(e) => onHover(e, base)}
      onBlur={onLeave}
      onClick={(e) => onPin(e, base)}
    >
      {bg && (
        <span
          aria-hidden
          className="pointer-events-none absolute inset-0 rounded-[3px]"
          style={{ background: bg, opacity: fillAlpha }}
        />
      )}
      {pureOthers && (
        <span
          aria-hidden
          className="pointer-events-none absolute inset-0 rounded-[3px]"
          style={{ background: "var(--cds-text-muted)", opacity: neutralAlpha }}
        />
      )}
    </button>
  );
}

function VolumeBar({
  value,
  max,
  bySource,
  theme,
  delay = 0,
  base,
  pinned,
  onHover,
  onPin,
  onLeave,
}: {
  value: number;
  max: number;
  bySource?: Record<string, number>;
  theme: ResolvedTheme;
  delay?: number;
  /** 悬停 / 点击「分布」长条弹出当日全天卡片（与「按天」柱图同一张卡） */
  base: TipBase;
  pinned: boolean;
  onHover: HoverFn;
  onPin: PinFn;
  onLeave: () => void;
}) {
  // 与「用量明细 / 请求日志」同一套 barScale(asinh) 压缩；标尺取整个所选范围的最大日 Token
  const pct = value > 0 && max > 0 ? barScale(value, max) * 100 : 0;
  const { clean, othersShare } = splitOthers(bySource);
  const pureOthers = pct > 0 && !clean && othersShare > 0;
  const bg =
    pct > 0 && clean
      ? buildOklabCssGradient(clean, theme, { alpha: 0.94, direction: "to right" })
      : null;
  const fillOpacity = 1 - 0.7 * othersShare;
  const track = (e: { currentTarget: HTMLElement }) => e.currentTarget.firstElementChild;
  return (
    <button
      type="button"
      data-heat-cell
      aria-label={`${base.label} ${base.time}，${fmtTokens(value)} Token`}
      aria-pressed={pinned}
      className="group/vol flex h-full w-full items-center rounded-sm pr-1 outline-none focus-visible:ring-2 focus-visible:ring-clay/50"
      onMouseEnter={(e) => onHover(e, base, track(e))}
      onMouseLeave={onLeave}
      onFocus={(e) => onHover(e, base, track(e))}
      onBlur={onLeave}
      onClick={(e) => onPin(e, base, track(e))}
    >
      <span
        className={cn(
          "relative block h-1.5 w-full overflow-hidden rounded-full bg-accent/70 transition-[filter,box-shadow] duration-150 group-hover/vol:brightness-125",
          pinned && "ring-2 ring-clay/70",
        )}
      >
        <span
          className={cn(
            "heat-volume absolute inset-y-0 left-0 rounded-full",
            !bg && !pureOthers && "bg-clay",
          )}
          style={{
            width: `${pct}%`,
            animationDelay: `${delay}ms`,
            ...(bg ? { background: bg, opacity: fillOpacity } : undefined),
            ...(pureOthers
              ? { background: "var(--cds-text-muted)", opacity: 0.5 }
              : undefined),
          }}
        />
      </span>
    </button>
  );
}

function HourBars({
  values,
  sources,
  tip,
  ariaLabel,
  pinned,
  onHover,
  onPin,
  onLeave,
}: {
  values: number[];
  sources: Array<Record<string, number>>;
  tip: (hour: number, tokens: number) => TipBase;
  ariaLabel: string;
  pinned: CellTip | null;
  onHover: HoverFn;
  onPin: PinFn;
  onLeave: () => void;
}) {
  const items = useMemo<FluidBarItem[]>(
    () =>
      values.map((tokens, hour) => ({
        key: tip(hour, tokens).cellKey,
        label: pad2(hour),
        total: tokens,
        bySource: stripOthersForColor(sources[hour]),
        peakLabel: fmtTokens(tokens),
      })),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [values, sources],
  );

  return (
    <div className="mt-1">
      <FluidBarChart
        mode="blended"
        items={items}
        height={146}
        ariaLabel={ariaLabel}
        gridLines={2}
        reflection
        reflectionHeight={10}
        maxBarWidth={34}
        minBarHeight={5}
        showPeakBadge
        prefix="act-hour"
        pinnedKey={pinned?.cellKey ?? null}
        interactiveButtons
        markHeatCell
        ariaLabelFor={(it) => `${it.label}:00，${fmtTokens(it.total)} Token`}
        onBarHover={(hit, e, anchor) => onHover(e, tip(hit.index, hit.item.total), anchor)}
        onBarPin={(hit, e, anchor) => onPin(e, tip(hit.index, hit.item.total), anchor)}
        onBarLeave={onLeave}
      />
    </div>
  );
}

function DailyBars({
  keys,
  totals,
  daySources,
  tip,
  pinned,
  onHover,
  onPin,
  onLeave,
}: {
  keys: string[];
  totals: Map<string, number>;
  daySources: Map<string, Record<string, number>>;
  tip: (key: string, tokens: number) => TipBase;
  pinned: CellTip | null;
  onHover: HoverFn;
  onPin: PinFn;
  onLeave: () => void;
}) {
  const items = useMemo<FluidBarItem[]>(
    () =>
      keys.map((key) => {
        const tokens = totals.get(key) ?? 0;
        return {
          key: `daybar|${key}`,
          label: fmtDay(key),
          axisMeta: describeAxisBucket(key),
          total: tokens,
          bySource: stripOthersForColor(daySources.get(key)),
          peakLabel: fmtTokens(tokens),
        };
      }),
    [keys, totals, daySources],
  );

  return (
    <div className="mt-1">
      <FluidBarChart
        mode="blended"
        items={items}
        height={190}
        ariaLabel="每日总 Token"
        gridLines={3}
        reflection
        reflectionHeight={10}
        maxBarWidth={40}
        minBarHeight={5}
        showPeakBadge
        prefix="act-day"
        pinnedKey={pinned?.cellKey ?? null}
        interactiveButtons
        markHeatCell
        ariaLabelFor={(it) => `${it.label} 全天，${fmtTokens(it.total)} Token`}
        onBarHover={(hit, e, anchor) => onHover(e, tip(keys[hit.index], hit.item.total), anchor)}
        onBarPin={(hit, e, anchor) => onPin(e, tip(keys[hit.index], hit.item.total), anchor)}
        onBarLeave={onLeave}
      />
    </div>
  );
}

function Empty({ label }: { label: string }) {
  return (
    <div className="flex flex-col items-center gap-2 px-2 py-10 text-center">
      <span className="flex size-9 items-center justify-center rounded-full bg-accent text-muted-foreground">
        <CalendarDays size={16} />
      </span>
      <p className="text-[12px] text-muted-foreground">该时间范围内没有数据</p>
      <p className="text-[10px] text-muted-foreground/70">{label}</p>
    </div>
  );
}

export function ActivityHeatmap({
  snapshot,
  pending = false,
  dataUpdatedAt = 0,
  onDrillToLog,
}: {
  snapshot: Committed<ViewRequest, HeatCell[]>;
  /** 新范围的请求已发出、数据未到：面板继续显示旧快照，只给一个轻提示 */
  pending?: boolean;
  dataUpdatedAt?: number;
  onDrillToLog?: (filter: RequestLogDrillFilter) => void;
}) {
  const theme = useResolvedTheme();
  const { request, data: cells } = snapshot;
  const { preset, range, customFrom, customTo } = request;
  const snapshotBounds = useMemo(
    () => resolveSnapshotBounds(range, dataUpdatedAt),
    [range, dataUpdatedAt],
  );
  // 「今天」锚点跟随快照，而不是墙钟：跨零点时新的一天先到、数据后到，
  // 若直接用当前时间，旧快照会被套进新一天的窗口（出现整行空数据）。
  // 只有范围本身不带日期锚点的「全部/自定义」才用共享日界时钟。
  const liveTodayStart = useTodayStart();
  const today = useMemo(() => {
    let anchor: number | undefined;
    switch (preset) {
      case "today":
        anchor = range.from;
        break;
      case "yesterday":
        anchor = range.to;
        break;
      case "2d":
        anchor = range.from != null ? addDays(new Date(range.from), 1).getTime() : undefined;
        break;
      case "7d":
        anchor = range.from != null ? range.from + 7 * DAY_MS : undefined;
        break;
      case "30d":
        anchor = range.from != null ? range.from + 30 * DAY_MS : undefined;
        break;
      case "24h":
      case "thisWeek":
      case "thisMonth":
      case "custom":
      case "all":
        break;
    }
    return new Date(startOfDay(anchor ?? liveTodayStart));
  }, [preset, range.from, range.to, liveTodayStart]);
  const todayKey = dayKey(today);
  const yesterdayKey = dayKey(addDays(today, -1));
  const cellDays = useMemo(() => [...new Set(cells.map((c) => c.day))].sort(), [cells]);
  // 视图状态（按天/按小时、展开天数、浮层）由父级以 snapshot.request 作为 key 重置。
  // 不要用 effect 监听范围变化——那会在数据到达前改变形状，正是要避免的错位。
  const [hourView, setHourView] = useState<"day" | "hour">("hour");
  const [visibleDays, setVisibleDays] = useState(7);

  const win = useMemo<{ mode: Mode; keys: string[]; label: string }>(() => {
    const plain = (mode: Mode, keys: string[], label: string) => ({ mode, keys, label });
    const dayView = (from: string, to: string, span: number, allowToggle: boolean) => {
      const bars = allowToggle && hourView === "day";
      const mode: Mode = bars ? "bars" : "dates";
      return {
        mode,
        keys: dayKeys(from, to),
        label: allowToggle
          ? `${bars ? "按天" : "按小时"} · ${fmtDay(from)} – ${fmtDay(to)} · ${span} 天`
          : `${fmtDay(from)} – ${fmtDay(to)} · ${span} 天`,
      };
    };

    switch (preset) {
      case "today":
        return plain("single", [todayKey], `今天 · ${fmtLongDay(todayKey)}`);
      case "yesterday":
        return plain("single", [yesterdayKey], `昨天 · ${fmtLongDay(yesterdayKey)}`);
      case "24h": {
        if (cellDays.length === 0) return plain("dates", [], "近 24 小时");
        const from = cellDays[0];
        const to = cellDays[cellDays.length - 1];
        if (from === to) return plain("single", [from], `近 24 小时 · ${fmtLongDay(from)}`);
        return plain("dates", dayKeys(from, to), `近 24 小时 · ${fmtDay(from)} – ${fmtDay(to)}`);
      }
      case "2d": {
        const keys = lastNDays(today, 2);
        return plain("dates", keys, `近两天 · ${fmtDay(keys[0])} – ${fmtDay(keys[1])}`);
      }
      case "thisWeek": {
        const from = dayKey(new Date(startOfWeek(today.getTime())));
        const span = spanDays(from, todayKey);
        if (span === 1) return plain("single", [todayKey], `本周 · ${fmtLongDay(todayKey)}`);
        return plain("dates", dayKeys(from, todayKey), `本周 · ${fmtDay(from)} – ${fmtDay(todayKey)} · ${span} 天`);
      }
      case "7d": {
        const keys = lastNDays(today, 7);
        return plain("dates", keys, `${fmtDay(keys[0])} – ${fmtDay(keys[6])} · 7 天`);
      }
      case "thisMonth": {
        const from = dayKey(new Date(startOfMonth(today.getTime())));
        const span = spanDays(from, todayKey);
        if (span === 1) return plain("single", [todayKey], `本月 · ${fmtLongDay(todayKey)}`);
        if (span > 14) return dayView(from, todayKey, span, true);
        return plain("dates", dayKeys(from, todayKey), `本月 · ${fmtDay(from)} – ${fmtDay(todayKey)} · ${span} 天`);
      }
      case "30d": {
        const keys = lastNDays(today, 30);
        return dayView(keys[0], keys[29], 30, true);
      }
      case "custom": {
        const from = customFrom || (range.from ? dayKey(new Date(range.from)) : cellDays[0]);
        const to = customTo || (range.to ? dayKey(new Date(range.to)) : cellDays[cellDays.length - 1] ?? todayKey);
        if (!from || !to || from > to) return plain("dates", [], "自定义");
        const span = spanDays(from, to);
        if (span === 1) return plain("single", [from], `自定义 · ${fmtLongDay(from)}`);
        if (span > 31) return dayView(from, to, span, false);
        const keys = dayKeys(from, to);
        return plain("dates", keys, `${fmtDay(from)} – ${fmtDay(to)} · ${keys.length} 天`);
      }
      case "all": {
        if (cellDays.length === 0) return plain("dates", [], "全部");
        const from = cellDays[0];
        const to = cellDays[cellDays.length - 1];
        const span = spanDays(from, to);
        if (span === 1) return plain("single", [from], `全部 · ${fmtLongDay(from)}`);
        return dayView(from, to, span, true);
      }
    }
  }, [preset, range.from, range.to, customFrom, customTo, cellDays, today, todayKey, yesterdayKey, hourView]);

  const showHourToggle =
    (preset === "30d" || preset === "all" || (preset === "thisMonth" && win.keys.length > 14)) &&
    win.mode !== "single" &&
    win.keys.length > 1;

  const totalDays = win.keys.length;
  const shownKeys = useMemo(() => {
    if (win.mode !== "dates") return win.keys;
    return win.keys.length > visibleDays ? win.keys.slice(-visibleDays) : win.keys;
  }, [win, visibleDays]);
  const activeKeys = win.mode === "dates" ? shownKeys : win.keys;

  const agg = useMemo(() => {
    const dayMap = new Map<string, number[]>();
    const dayHourSources = new Map<string, Array<Record<string, number>>>();
    const daySources = new Map<string, Record<string, number>>();
    const active = new Set<string>();
    const presentSet = new Set<string>();

    const recordPresent = (src?: Record<string, number>) => {
      if (!src) return;
      for (const [k, v] of Object.entries(src)) {
        if (v > 0) presentSet.add(k);
      }
    };

    if (win.mode === "bars") {
      const inRange = new Set(win.keys);
      const dayTotals = new Map<string, number>();
      for (const key of win.keys) {
        dayTotals.set(key, 0);
        daySources.set(key, {});
      }
      for (const c of cells) {
        if (!inRange.has(c.day)) continue;
        dayTotals.set(c.day, (dayTotals.get(c.day) ?? 0) + c.tokens);
        mergeSources(daySources.get(c.day)!, c.bySource);
        recordPresent(c.bySource);
      }
      const total = [...dayTotals.values()].reduce((a, b) => a + b, 0);
      let bestKey = "";
      let best = 0;
      for (const [key, v] of dayTotals) {
        if (v > best) {
          best = v;
          bestKey = key;
        }
      }
      const mostActive = best > 0 ? { label: `${fmtDay(bestKey)} ${weekday(bestKey)}`, tokens: best } : null;
      const presentSources = SOURCE_ORDER.filter((id) => presentSet.has(id));
      return {
        dayMap,
        dayHourSources,
        daySources,
        hourTotals: [] as number[],
        hourSources: [] as Array<Record<string, number>>,
        presentSources,
        total,
        maxCell: 0,
        colorCap: 0,
        maxHour: 0,
        peakHour: -1,
        activeHours: 0,
        activeDays: [...dayTotals.values()].filter((v) => v > 0).length,
        dayTotals,
        mostActive,
      };
    }

    for (const key of activeKeys) {
      dayMap.set(key, Array<number>(24).fill(0));
      dayHourSources.set(key, Array.from({ length: 24 }, () => ({})));
      daySources.set(key, {});
    }
    for (const c of cells) {
      const row = dayMap.get(c.day);
      if (!row || c.hour < 0 || c.hour > 23) continue;
      row[c.hour] += c.tokens;
      mergeSources(dayHourSources.get(c.day)![c.hour], c.bySource);
      mergeSources(daySources.get(c.day)!, c.bySource);
      recordPresent(c.bySource);
      if (c.tokens > 0) active.add(c.day);
    }

    const hourTotals = Array<number>(24).fill(0);
    const hourSources: Array<Record<string, number>> = Array.from({ length: 24 }, () => ({}));
    for (const [key, row] of dayMap) {
      const hs = dayHourSources.get(key)!;
      for (let h = 0; h < 24; h++) {
        hourTotals[h] += row[h];
        mergeSources(hourSources[h], hs[h]);
      }
    }

    const total = hourTotals.reduce((a, b) => a + b, 0);
    let maxCell = 0;
    for (const row of dayMap.values()) for (const v of row) maxCell = Math.max(maxCell, v);
    const nonZero: number[] = [];
    for (const row of dayMap.values()) for (const v of row) if (v > 0) nonZero.push(v);
    nonZero.sort((a, b) => a - b);
    const p90 =
      nonZero.length > 0
        ? nonZero[Math.min(nonZero.length - 1, Math.floor(nonZero.length * 0.9))]
        : 0;
    const colorCap = p90 > 0 ? p90 : maxCell;
    const maxHour = Math.max(...hourTotals, 0);
    const peakHour = maxHour > 0 ? hourTotals.indexOf(maxHour) : -1;
    const activeHours = hourTotals.filter((v) => v > 0).length;

    const dayTotals = new Map<string, number>();
    for (const [key, row] of dayMap) dayTotals.set(key, row.reduce((a, b) => a + b, 0));

    let mostActive: { label: string; tokens: number } | null = null;
    if (win.mode === "dates") {
      let bestKey = "";
      let best = 0;
      for (const [key, v] of dayTotals) {
        if (v > best) {
          best = v;
          bestKey = key;
        }
      }
      if (best > 0) mostActive = { label: `${fmtDay(bestKey)} ${weekday(bestKey)}`, tokens: best };
    }

    const presentSources = SOURCE_ORDER.filter((id) => presentSet.has(id));
    return {
      dayMap,
      dayHourSources,
      daySources,
      hourTotals,
      hourSources,
      presentSources,
      total,
      maxCell,
      colorCap,
      maxHour,
      peakHour,
      activeHours,
      activeDays: active.size,
      dayTotals,
      mostActive,
    };
  }, [cells, win, activeKeys]);

  // Token 条沿用 tokens 条的页面级标尺：取整个所选范围的最大日 Token，
  // 展开/收起时同一天的条长不跳变。
  const barMax = useMemo(() => {
    if (win.mode === "bars") return 0;
    const inRange = new Set(win.keys);
    const totals = new Map<string, number>();
    for (const c of cells) {
      if (inRange.has(c.day)) totals.set(c.day, (totals.get(c.day) ?? 0) + c.tokens);
    }
    return Math.max(...totals.values(), 0);
  }, [cells, win]);

  const level = (tokens: number) =>
    tokens <= 0 || agg.colorCap <= 0
      ? 0
      : Math.min(4, Math.max(1, Math.ceil((tokens / agg.colorCap) * 4)));

  const hostRef = useRef<HTMLDivElement>(null);
  const [hover, setHover] = useState<CellTip | null>(null);
  const [pinned, setPinned] = useState<CellTip | null>(null);

  const makeTip = (
    base: TipBase,
    e: ReactMouseEvent<HTMLElement> | ReactFocusEvent<HTMLElement>,
    anchor?: Element | null,
  ): CellTip | null => {
    const host = hostRef.current;
    if (!host) return null;
    const target = anchor ?? e.currentTarget;
    const r = target.getBoundingClientRect();
    const h = host.getBoundingClientRect();
    const spaceBelow = window.innerHeight - r.bottom;
    const spaceAbove = r.top;
    const placement: "top" | "bottom" = spaceBelow >= 220 || spaceBelow >= spaceAbove ? "bottom" : "top";
    const cardW = 232;
    const cellLeft = r.left - h.left;
    const cellRight = r.right - h.left;
    let align: "center" | "left" | "right" = "center";
    let left = cellLeft + r.width / 2;
    if (h.width >= 260 && cellLeft < 120) {
      align = "left";
      left = clamp(cellRight + 8, 8, Math.max(8, h.width - cardW - 8));
    } else if (h.width >= 260 && h.width - cellRight < 120) {
      align = "right";
      left = clamp(cellLeft - 8, cardW + 8, Math.max(cardW + 8, h.width - 8));
    } else {
      left = clamp(left, 118, Math.max(118, h.width - 118));
    }
    return {
      ...base,
      left,
      top: placement === "top" ? r.top - h.top : r.bottom - h.top,
      placement,
      align,
    };
  };

  const onHover: HoverFn = (e, base, anchor) => {
    const tip = makeTip(base, e, anchor);
    if (tip) setHover(tip);
  };

  const executeDrill = (rangeObj: DrillTimeRange, sourceId?: string) => {
    if (!onDrillToLog) return;
    setPinned(null);
    setHover(null);
    const src = sourceId && isSourceId(sourceId) ? sourceId : undefined;
    onDrillToLog({
      timeRange: rangeObj,
      sourceOverride: src,
      label: src ? `${sourceLabel(src)} · ${rangeObj.label}` : rangeObj.label,
    });
  };

  const onPin: PinFn = (e, base, anchor) => {
    if (pinned && pinned.cellKey === base.cellKey) {
      // 合计行（drillRange === undefined）与 0 Token 格维持“再点取消固定”；
      // 有效日期/小时格第二次点击直接跳转请求日志
      if (base.drillRange && base.tokens > 0 && onDrillToLog) {
        executeDrill(base.drillRange);
        return;
      }
      setPinned(null);
      return;
    }
    const tip = makeTip(base, e, anchor);
    if (!tip) return;
    setHover(null);
    setPinned(tip);
  };

  useEffect(() => {
    if (!pinned) return;
    const onDown = (e: PointerEvent) => {
      const t = e.target as HTMLElement | null;
      if (t?.closest("[data-heat-card]") || t?.closest("[data-heat-cell]")) return;
      setPinned(null);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setPinned(null);
    };
    document.addEventListener("pointerdown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [pinned]);

  const dayTip = (key: string, hour: number, tokens: number): TipBase => {
    const dayTotal = agg.dayTotals.get(key) ?? 0;
    const bySource = agg.dayHourSources.get(key)?.[hour];
    return {
      cellKey: `${key}|${hour}`,
      label: `${fmtLongDay(key)} ${weekday(key)}`,
      time: hourRange(hour),
      tokens,
      bySource,
      share: dayTotal > 0 ? tokens / dayTotal : 0,
      shareRange: agg.total > 0 ? tokens / agg.total : 0,
      shareLabel: "占当日",
      drillRange: tokens > 0 ? dayHourToTimeRange(key, hour, snapshotBounds) : null,
    };
  };

  const barTip = (key: string, tokens: number): TipBase => ({
    cellKey: `daybar|${key}`,
    label: `${fmtLongDay(key)} ${weekday(key)}`,
    time: "全天",
    tokens,
    bySource: agg.daySources.get(key),
    share: agg.total > 0 ? tokens / agg.total : 0,
    shareRange: agg.total > 0 ? tokens / agg.total : 0,
    shareLabel: "占区间",
    drillRange: tokens > 0 ? dayToTimeRange(key, snapshotBounds) : null,
  });

  // 底部「合计」行是跨多天同小时汇总：仅固定小卡片看数，不设 drillRange、不触发跳转
  const totalTip = (hour: number, tokens: number): TipBase => ({
    cellKey: `total|${hour}`,
    label: "区间合计",
    time: hourRange(hour),
    tokens,
    bySource: agg.hourSources[hour],
    share: agg.total > 0 ? tokens / agg.total : 0,
    shareRange: agg.total > 0 ? tokens / agg.total : 0,
    shareLabel: "占区间",
  });

  const hasData = cells.length > 0 && win.keys.length > 0 && (win.mode === "dates" || agg.total > 0);
  const rowH = win.mode === "dates" ? (shownKeys.length > 20 ? 15 : 18) : 18;
  const dayHours = win.mode === "single" ? agg.dayMap.get(win.keys[0]) ?? Array<number>(24).fill(0) : [];
  const daySingleSources =
    win.mode === "single"
      ? agg.dayHourSources.get(win.keys[0]) ?? Array.from({ length: 24 }, () => ({}))
      : [];
  const nextVisible = visibleDays < 30 ? Math.min(30, totalDays) : Math.min(totalDays, visibleDays + 30);
  const nextLabel =
    visibleDays < 30
      ? `展开到 ${nextVisible} 天`
      : totalDays - visibleDays <= 30
        ? `展开剩余 ${totalDays - visibleDays} 天`
        : "再展开 30 天";
  const expandNext = () =>
    setVisibleDays((v) => (v < 30 ? Math.min(30, totalDays) : Math.min(totalDays, v + 30)));

  return (
    <Panel
      title="活跃时段"
      sub="本地时间 · 总 Token"
      actions={
        <div className="flex items-center gap-2">
          {showHourToggle && (
            <Segmented
              size="sm"
              value={hourView}
              options={HOUR_VIEW_OPTIONS}
              onChange={setHourView}
            />
          )}
          <span
            className={cn(
              "inline-flex max-w-[300px] items-center gap-1.5 rounded-full border border-border/70 bg-accent/50 px-2.5 py-1 text-[10px] font-medium text-muted-foreground transition-opacity",
              pending && "opacity-70",
            )}
            title={pending ? `${win.label}（正在加载新范围…）` : win.label}
          >
            {pending ? (
              <Loader2 size={11} className="shrink-0 animate-spin" />
            ) : (
              <CalendarDays size={11} className="shrink-0" />
            )}
            <span className="truncate" title={win.label}>
              {win.label}
            </span>
          </span>
        </div>
      }
    >
      <div ref={hostRef} className="relative">
        {!hasData ? (
          <Empty label={win.label} />
        ) : (
          <>
            <ChartMetricsStrip className="pb-2.5">
              <ChartMetric
                label="总 Token"
                value={fmtTokens(agg.total)}
                hint={win.mode === "dates" && shownKeys.length < totalDays ? `近 ${shownKeys.length} 天` : undefined}
              />
              {agg.peakHour >= 0 && (
                <ChartMetric label="峰值" value={`${pad2(agg.peakHour)}:00`} hint={`${fmtTokens(agg.maxHour)} Token`} />
              )}
              {win.mode === "single" ? (
                <ChartMetric label="活跃小时" value={`${agg.activeHours} 小时`} />
              ) : win.mode === "bars" ? (
                <>
                  {agg.mostActive && (
                    <ChartMetric
                      label="峰值日"
                      value={agg.mostActive.label}
                      hint={`${fmtTokens(agg.mostActive.tokens)} Token`}
                    />
                  )}
                  <ChartMetric label="活跃日" value={`${agg.activeDays} 天`} />
                </>
              ) : (
                <>
                  {agg.mostActive && (
                    <ChartMetric
                      label="最活跃日"
                      value={agg.mostActive.label}
                      hint={`${fmtTokens(agg.mostActive.tokens)} Token`}
                    />
                  )}
                  <ChartMetric label="活跃日" value={`${agg.activeDays} 天`} />
                </>
              )}
            </ChartMetricsStrip>

            {win.mode === "dates" && totalDays > 7 && (
              <div className="flex items-center justify-between gap-3 px-1 pb-1.5 text-[10px] text-muted-foreground">
                <span>
                  {shownKeys.length < totalDays
                    ? `最近 ${shownKeys.length} 天 · 共 ${totalDays} 天`
                    : `已显示全部 ${totalDays} 天`}
                </span>
                {shownKeys.length < totalDays && (
                  <div className="flex items-center gap-3">
                    <button
                      type="button"
                      onClick={expandNext}
                      className="inline-flex items-center gap-1 rounded-full border border-border/70 bg-accent/50 px-2 py-0.5 font-medium text-foreground transition-colors hover:bg-accent"
                    >
                      {nextLabel}
                      <ChevronDown size={11} />
                    </button>
                    {totalDays > 30 && (
                      <button
                        type="button"
                        onClick={() => setVisibleDays(totalDays)}
                        className="text-muted-foreground underline-offset-2 transition-colors hover:text-foreground hover:underline"
                      >
                        全部展开
                      </button>
                    )}
                  </div>
                )}
              </div>
            )}

            {win.mode === "single" ? (
              <HourBars
                values={dayHours}
                sources={daySingleSources}
                tip={(hour, tokens) => dayTip(win.keys[0], hour, tokens)}
                ariaLabel="24 小时活跃时段"
                pinned={pinned}
                onHover={onHover}
                onPin={onPin}
                onLeave={() => setHover(null)}
              />
            ) : win.mode === "bars" ? (
              <DailyBars
                keys={win.keys}
                totals={agg.dayTotals}
                daySources={agg.daySources}
                tip={barTip}
                pinned={pinned}
                onHover={onHover}
                onPin={onPin}
                onLeave={() => setHover(null)}
              />
            ) : (
              <div className="mt-1">
                <div
                  className="max-h-[430px] overflow-auto rounded-lg border border-border/50 bg-card"
                  onScroll={() => {
                    setHover(null);
                    setPinned(null);
                  }}
                >
                  <div className="min-w-[720px]" role="group" aria-label="活跃时段热力图">
                    <div
                      className="sticky top-0 z-20 grid items-center gap-[3px] border-b border-border/60 bg-card px-2 py-1.5"
                      style={{ gridTemplateColumns: GRID_COLS }}
                    >
                      <span className="sticky left-0 z-30 bg-card text-[9.5px] text-muted-foreground">日期</span>
                      {HOURS.map((h) => (
                        <span key={h} className="text-center text-[9px] tabular-nums text-muted-foreground">
                          {h % 3 === 0 ? pad2(h) : ""}
                        </span>
                      ))}
                      <span className="pl-0.5 text-[9.5px] text-muted-foreground">分布</span>
                      <span className="text-right text-[9.5px] text-muted-foreground">Token</span>
                    </div>

                    {shownKeys.map((key, rowIndex) => {
                      const hours = agg.dayMap.get(key) ?? Array<number>(24).fill(0);
                      const dayTotal = agg.dayTotals.get(key) ?? 0;
                      const isToday = key === todayKey;
                      const isYesterday = key === yesterdayKey;
                      return (
                        <div
                          key={key}
                          className="grid items-center gap-[3px] border-b border-border/30 px-2 py-[3px] last:border-0 hover:bg-accent/30"
                          style={{ gridTemplateColumns: GRID_COLS }}
                        >
                          <div className="sticky left-0 z-10 flex items-baseline gap-1.5 bg-card py-0.5 pr-2">
                            <span className="text-[11px] font-medium tabular-nums text-foreground">{fmtDay(key)}</span>
                            <span
                              className={cn(
                                "text-[9.5px]",
                                isToday ? "font-medium text-accent-text" : "text-muted-foreground",
                              )}
                            >
                              {isToday ? "今天" : isYesterday ? "昨天" : weekday(key)}
                            </span>
                          </div>
                          {hours.map((tokens, hour) => {
                            const base = dayTip(key, hour, tokens);
                            return (
                              <HeatCellButton
                                key={hour}
                                base={base}
                                levelIdx={level(tokens)}
                                theme={theme}
                                rowH={rowH}
                                delay={(rowIndex + hour) * 10}
                                pinned={pinned?.cellKey === base.cellKey}
                                onHover={onHover}
                                onPin={onPin}
                                onLeave={() => setHover(null)}
                              />
                            );
                          })}
                          <VolumeBar
                            value={dayTotal}
                            max={barMax}
                            bySource={agg.daySources.get(key)}
                            theme={theme}
                            delay={rowIndex * 16}
                            base={barTip(key, dayTotal)}
                            pinned={pinned?.cellKey === `daybar|${key}`}
                            onHover={onHover}
                            onPin={onPin}
                            onLeave={() => setHover(null)}
                          />
                          <span
                            className={cn(
                              "text-right text-[10px] tabular-nums",
                              dayTotal > 0 ? "text-foreground" : "text-muted-foreground/45",
                            )}
                          >
                            {fmtTokens(dayTotal)}
                          </span>
                        </div>
                      );
                    })}

                    <div
                      className="sticky bottom-0 z-20 grid items-end gap-[3px] border-t border-border/60 bg-card px-2 py-1.5"
                      style={{ gridTemplateColumns: GRID_COLS }}
                    >
                      <span className="sticky left-0 z-30 bg-card text-[10px] font-medium text-muted-foreground">合计</span>
                      {agg.hourTotals.map((tokens, hour) => {
                        const base = totalTip(hour, tokens);
                        const h = agg.maxHour > 0 ? Math.max(2, (tokens / agg.maxHour) * 24) : 2;
                        const split = splitOthers(agg.hourSources[hour]);
                        const pureOthers = tokens > 0 && !split.clean && split.othersShare > 0;
                        const barAlpha =
                          (hour === agg.peakHour ? 1 : 0.78) * (1 - 0.7 * split.othersShare);
                        const barBg =
                          tokens > 0 && split.clean
                            ? buildOklabCssGradient(split.clean, theme, {
                                alpha: 1,
                                direction: "to top",
                              })
                            : null;
                        return (
                          <button
                            key={hour}
                            type="button"
                            data-heat-cell
                            aria-label={`${base.label} ${base.time}，${fmtTokens(tokens)} Token`}
                            aria-pressed={pinned?.cellKey === base.cellKey}
                            className="group flex h-[26px] items-end justify-center outline-none focus-visible:z-10"
                            onMouseEnter={(e) => onHover(e, base, e.currentTarget.firstElementChild)}
                            onMouseLeave={() => setHover(null)}
                            onFocus={(e) => onHover(e, base, e.currentTarget.firstElementChild)}
                            onBlur={() => setHover(null)}
                            onClick={(e) => onPin(e, base, e.currentTarget.firstElementChild)}
                          >
                            <span
                              className={cn(
                                "relative w-full overflow-hidden rounded-t-[2px] transition-[height,background-color,filter] duration-200 group-hover:brightness-110",
                                !barBg &&
                                  !pureOthers &&
                                  (tokens === 0 ? "bg-muted/40" : hour === agg.peakHour ? "bg-clay" : "bg-clay/50"),
                                pinned?.cellKey === base.cellKey && "ring-2 ring-clay/70",
                              )}
                              style={{ height: `${h}px` }}
                            >
                              {barBg && (
                                <span
                                  aria-hidden
                                  className="pointer-events-none absolute inset-0"
                                  style={{ background: barBg, opacity: barAlpha }}
                                />
                              )}
                              {pureOthers && (
                                <span
                                  aria-hidden
                                  className="pointer-events-none absolute inset-0"
                                  style={{ background: "var(--cds-text-muted)", opacity: 0.5 }}
                                />
                              )}
                            </span>
                          </button>
                        );
                      })}
                      <span aria-hidden />
                      <span className="text-right text-[10.5px] font-semibold tabular-nums text-foreground">
                        {fmtTokens(agg.total)}
                      </span>
                    </div>
                  </div>
                </div>
              </div>
            )}

            <div className="mt-2 flex flex-wrap items-center justify-between gap-3 px-1">
              <div className="flex flex-wrap items-center gap-3">
                <span className="text-[10px] text-muted-foreground">
                  {win.mode === "bars" ? "按天 · 每日总 Token" : win.mode === "single" ? "按小时" : "按小时 · 日期×小时"}
                </span>
                <SourceLegend sources={agg.presentSources} />
              </div>
              {win.mode === "dates" && <Legend cap={agg.colorCap} />}
            </div>
          </>
        )}

        {hover && <TipLayer tip={hover} />}
        {pinned && (
          <TipLayer
            tip={pinned}
            expanded
            onClose={() => setPinned(null)}
            onDrill={
              pinned.drillRange && onDrillToLog
                ? (src) => executeDrill(pinned.drillRange!, src)
                : undefined
            }
          />
        )}
      </div>
    </Panel>
  );
}
