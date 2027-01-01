import { fmtNumber, fmtSeconds } from "@/format";
import { TTFT_THRESHOLDS_DEFAULT, ttftTone, type TtftThresholds } from "@/lib/ttftScale";
import { cn } from "@/lib/utils";
import { EmptyDash } from "./data-table";

export { TTFT_THRESHOLDS_ANTIGRAVITY, TTFT_THRESHOLDS_DEFAULT, ttftTone } from "@/lib/ttftScale";
export type { TtftThresholds } from "@/lib/ttftScale";

/* ==========================================================================
   数据可视化原子：KPI 火花线、比例条、堆叠条、耗时瀑布、命中率药丸。
   颜色一律取 CDS 变量，明暗两套自动跟随。
   ========================================================================== */

/**
 * 长条长度换算：asinh 压缩。
 * - 小于 knee 的区间近似线性，短条之间仍可比较；
 * - 大于 knee 后接近对数，不会因为一个极大值把其他条压成一条线。
 * 返回 0..1，调用方乘 100 作为百分比宽度。
 */
export function barScale(value: number, max: number, knee?: number): number {
  if (!(max > 0) || !(value > 0)) return 0;
  // 拐点默认取最大值的 1%：小于它的区间近似线性，大于它的区间接近对数
  const k = Math.max(knee && knee > 0 ? knee : max / 100, 1e-9);
  return Math.min(1, Math.asinh(value / k) / Math.asinh(max / k));
}

/** 迷你趋势线：零基线面积 + 陶土描边，用于 KPI 卡右下角 */
export function Sparkline({
  values,
  className,
  height = 28,
}: {
  values: number[];
  className?: string;
  height?: number;
}) {
  if (values.length < 2) return null;
  const w = 100;
  const max = Math.max(...values, 1);
  const pts = values.map((v, i) => {
    const x = (i / (values.length - 1)) * w;
    const y = height - 2 - (Math.max(v, 0) / max) * (height - 4);
    return `${x.toFixed(2)},${y.toFixed(2)}`;
  });
  const line = pts.join(" ");
  const area = `0,${height} ${line} ${w},${height}`;

  return (
    <svg
      viewBox={`0 0 ${w} ${height}`}
      preserveAspectRatio="none"
      className={cn("block overflow-visible", className)}
      aria-hidden
    >
      <polygon points={area} fill="var(--cds-clay-soft)" />
      <polyline
        points={line}
        fill="none"
        stroke="var(--cds-clay)"
        strokeWidth="1.4"
        strokeLinejoin="round"
        strokeLinecap="round"
        vectorEffect="non-scaling-stroke"
      />
    </svg>
  );
}

/** 涨跌标记：series 前后两半对比，pct = 相对变化，pp = 百分点（命中率用）。
 *  good 决定颜色语义：up = 涨为好、down = 跌为好、none = 中性（量类指标）。 */
export function Delta({
  current,
  previous,
  mode = "pct",
  good = "none",
}: {
  current: number;
  previous: number;
  mode?: "pct" | "pp";
  good?: "up" | "down" | "none";
}) {
  if (!isFinite(current) || !isFinite(previous) || previous === 0) return null;
  const value = mode === "pct" ? ((current - previous) / previous) * 100 : (current - previous) * 100;
  if (!isFinite(value) || Math.abs(value) < 0.05) return null;
  const up = value > 0;
  const tone =
    good === "none"
      ? "bg-accent text-muted-foreground"
      : (up && good === "up") || (!up && good === "down")
        ? "bg-success/10 text-success"
        : "bg-danger/10 text-danger";
  return (
    <span
      className={cn(
        "inline-flex shrink-0 items-center gap-0.5 rounded-full px-1.5 py-px text-[10px] font-medium tabular-nums",
        tone,
      )}
      title={mode === "pp" ? "与区间上半段相比的百分点变化" : "与区间上半段相比"}
    >
      {up ? "▲" : "▼"} {Math.abs(value).toFixed(1)}%
    </span>
  );
}

/** 细比例条：请求量 / 占比一类。knee 控制 asinh 压缩的拐点 */
export function MiniBar({
  value,
  max,
  knee,
  className,
  tone = "var(--cds-clay)",
}: {
  value: number;
  max: number;
  knee?: number;
  className?: string;
  tone?: string;
}) {
  const pct = barScale(value, max, knee) * 100;
  return (
    <div
      title="条形按 asinh 压缩，便于比较数量级差异"
      className={cn("h-1 w-full overflow-hidden rounded-full bg-accent/60", className)}
      aria-hidden
    >
      <div className="h-full rounded-full" style={{ width: `${pct}%`, background: tone }} />
    </div>
  );
}

/** 堆叠条：token 构成（缓存读 / 未命中输入 / 输出）。
 *  max + knee 存在时按 asinh 压缩缩放填充宽度，轨道保留满格作为参照。 */
export function StackBar({
  segments,
  className,
  max,
  knee,
  showTitle = true,
}: {
  segments: { value: number; color: string }[];
  className?: string;
  max?: number;
  knee?: number;
  showTitle?: boolean;
}) {
  const total = segments.reduce((s, x) => s + Math.max(x.value, 0), 0);
  const fill = max && max > 0 ? barScale(total, max, knee) * 100 : 100;
  return (
    <div
      title={showTitle ? "条形按 asinh 压缩，便于比较数量级差异" : undefined}
      className={cn("h-1 overflow-hidden rounded-full bg-accent/60", className)}
      aria-hidden
    >
      <div className="flex h-full overflow-hidden rounded-full" style={{ width: `${fill}%` }}>
        {total > 0 &&
          segments.map((s, i) => (
            <div key={i} style={{ width: `${(Math.max(s.value, 0) / total) * 100}%`, background: s.color }} />
          ))}
      </div>
    </div>
  );
}

/** 耗时瀑布：首 token（灰）+ 解码（陶土）；外宽按 asinh 压缩，内部分段保持真实比例 */
export function Waterfall({
  durationMs,
  ttftMs,
  maxMs,
  knee,
  className,
}: {
  durationMs: number | null;
  ttftMs: number | null;
  maxMs: number;
  knee?: number;
  className?: string;
}) {
  const total = Math.max(durationMs ?? 0, 0);
  // 没有耗时或没有首 token 时间戳时无法拆分：只留空轨道
  if (total <= 0 || ttftMs == null) {
    return <div className={cn("h-1 w-full rounded-full bg-accent/60", className)} aria-hidden />;
  }
  const width = barScale(total, Math.max(maxMs, total, 1), knee) * 100;
  const ttft = Math.min(Math.max(ttftMs, 0), total);
  const ttftPct = (ttft / total) * 100;

  return (
    <div
      className={cn("h-1 w-full overflow-hidden rounded-full bg-accent/60", className)}
      aria-hidden
    >
      <div className="flex h-full overflow-hidden rounded-full" style={{ width: `${width}%` }}>
        <div style={{ width: `${ttftPct}%`, background: "var(--cds-gray-400)" }} />
        <div style={{ width: `${100 - ttftPct}%`, background: "var(--cds-clay)" }} />
      </div>
    </div>
  );
}

/**
 * 命中率药丸：缓存读 ÷ 总 prompt（未缓存输入 + 缓存读 + 缓存写）。
 * `input` 是统一表的 input_tokens（含缓存读、不含缓存写），所以分母要把 write 加回来；
 * 否则 Claude 这种每轮都写缓存的源会永远显示 100%。
 */
export function HitRatePill({
  read,
  input,
  write = 0,
  size = "md",
}: {
  read: number;
  input: number;
  write?: number;
  /** sm = 卡片明细行；md = 表格单元；lg = 卡片主数字 */
  size?: PillSize;
}) {
  const total = input + Math.max(write, 0);
  if (total <= 0) return <EmptyDash />;
  const pct = fmtHitPct(read / total);
  const tone = TONE_CLASS[hitTone(Number(pct) / 100)];
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1 rounded-full font-medium tabular-nums",
        PILL_SIZE[size],
        tone,
      )}
    >
      <span className={cn("rounded-full bg-current opacity-70", size === "lg" ? "size-1.5" : "size-1")} />
      {pct}%
    </span>
  );
}

/**
 * 首字延迟药丸：默认 ≤5s 绿、5–10s 黄、>10s 红，样式与命中率药丸一致。
 * 传入 thresholds 可切换阈值（Antigravity 对话 + Gemini 模型用 15s / 30s）。
 * 传入 label 可保留调用方原有格式（如延迟面板的 ms 级 fmtDuration）。
 */
export function TtftPill({
  ms,
  label,
  size = "md",
  thresholds = TTFT_THRESHOLDS_DEFAULT,
}: {
  ms: number | null | undefined;
  label?: string;
  /** sm = 卡片明细行；md = 表格单元；lg = 卡片主数字 */
  size?: PillSize;
  /** 首字色阶阈值：默认 5s/10s；Antigravity 对话（Gemini 模型）传 15s/30s */
  thresholds?: TtftThresholds;
}) {
  if (ms == null || !Number.isFinite(ms)) {
    return <EmptyDash />;
  }
  return (
    <span
      className={cn(
        "inline-flex items-center rounded-full font-medium tabular-nums",
        PILL_SIZE[size],
        size === "md" && "px-2",
        TONE_CLASS[ttftTone(ms, thresholds)],
      )}
    >
      {label ?? fmtSeconds(ms)}
    </span>
  );
}

/**
 * 报错计数药丸：与命中率/首字药丸共用无边框全圆角语义胶囊基因，全站所有表格「报错」列统一使用。
 */
export function ErrorPill({
  count,
  label,
  title,
  className,
}: {
  count?: number;
  label?: string;
  title?: string;
  className?: string;
}) {
  return (
    <span
      title={title}
      className={cn(
        "inline-flex items-center justify-center rounded-full bg-danger/10 px-2 py-px text-[11px] font-medium tabular-nums text-danger",
        className,
      )}
    >
      {label ?? (count != null ? fmtNumber(count) : "")}
    </span>
  );
}

export type PillSize = "sm" | "md" | "lg";
export type StatusTone = "success" | "warn" | "danger";

const PILL_SIZE: Record<PillSize, string> = {
  sm: "px-1.5 py-0 text-[10.5px]",
  md: "px-1.5 py-px text-[11px]",
  lg: "px-2.5 py-0.5 text-[15px] font-semibold",
};

const TONE_CLASS: Record<StatusTone, string> = {
  success: "text-success bg-success/10",
  warn: "text-warn bg-warn/10",
  danger: "text-danger bg-danger/10",
};

/** 状态色的 CSS 变量（微型条、圆点等非药丸场景用） */
export const TONE_COLOR: Record<StatusTone, string> = {
  success: "var(--color-success)",
  warn: "var(--color-warn)",
  danger: "var(--color-danger)",
};

/** 命中率展示值：接近 100% 时保留两位并向下取整，避免 99.99% 被四舍五入成 100.0% */
export function fmtHitPct(rate: number): string {
  return rate >= 0.9999 ? (Math.floor(rate * 10000) / 100).toFixed(2) : (rate * 100).toFixed(1);
}

/** 命中率色阶：≥90% 绿 / 80–90% 黄 / <80% 红，按展示值判定（89.96% 显示 90.0% 即标绿） */
export function hitTone(rate: number): StatusTone {
  const shown = Number(fmtHitPct(rate));
  return shown >= 90 ? "success" : shown >= 80 ? "warn" : "danger";
}
