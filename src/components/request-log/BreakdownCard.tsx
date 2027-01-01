import { Fragment, useId, type CSSProperties, type ReactNode } from "react";
import { fmtAmount, fmtConcurrency, fmtDuration, fmtNumber, fmtSeconds, fmtSpeed, fmtTokens, hasConcurrency, moneyRate } from "@/format";
import { sourceColorVar, sourceLabel, sourceMeta } from "@/lib/sourceRegistry";
import { cn } from "@/lib/utils";
import {
  HitRatePill,
  TTFT_THRESHOLDS_DEFAULT,
  TtftPill,
  Waterfall,
  fmtHitPct,
  hitTone,
  ttftTone,
  type StatusTone,
  type TtftThresholds,
} from "../ui/data-viz";

/* ==========================================================================
   请求日志悬停卡（F1 · 焦点列矩阵）：七列共用同一张卡
   ┌ 小标题 · 按 Agent 拆分                       ■ 主智能体 ▨ 子智能体 ┐
   │ 大号主数字 + 单位                                          辅助值 │
   │ 构成条 / 耗时瀑布                                                 │
   │ 执行单元        请求  Tokens  首字  命中  速度  费用                │
   │                       ━━━━━ ← 悬停列：表头亮线 + 整列提亮 + 第二行  │
   │ 主智能体                                                          │
   │ ■ Antigravity    145   42.84M  10.0s 94.8%  91.4  $17.04          │
   │ 子智能体 · 2 个 Agent（多 Agent 时给出子合计）                     │
   │  ▨ Antigravity    31    1.28M   8.9s 75.7%   101   $2.27          │
   │  ▨ DSH           479   21.20M   2.1s 96.3%   128   ¥3.02          │
   │ 合计             655   65.31M   4.1s 94.9%   104  $19.31          │
   │ 统计条（发丝线分隔，无底色）                                       │
   └ 口径脚注                                                          ┘
   悬停「模型用量」时矩阵下钻到模型层：多模型的 Agent 下展开模型行（树形连线，
   色块按用量递减透明度），超过 4 个模型折叠为「其他 N 个模型」。
   视觉语法：实心 = 主智能体，同色斜纹 = 子智能体；颜色 = 执行 Agent 身份色。
   ========================================================================== */

export type BreakdownMetric = "calls" | "model" | "ttft" | "hit" | "tokens" | "speed" | "flow" | "cost";
export type CostCurrency = "usd" | "cny";
export type BucketTier = "main" | "sub";

export interface BreakdownModel {
  modelId: string;
  tokens: number;
}

/** groupStats 的结构子集：会话 / 子任务 / 单步三级都用它 */
export interface BreakdownStats {
  calls: number;
  input: number;
  output: number;
  cacheRead: number;
  cacheCreate: number;
  costUsd: number;
  costCny: number;
  errors: number;
  running: number;
  cancelled: number;
  totalDuration: number;
  speed: number | null;
  decode: number | null;
  /** 流速 = Σ输出 ÷ 请求活跃墙钟并集；无有效耗时数据时为 null */
  flow: number | null;
  flowOutput: number;
  flowActiveMs: number;
  /** 平均并发 = Σ请求耗时 ÷ 活跃墙钟并集 */
  concurrency: number | null;
  ttft: number | null;
  ttftSum: number;
  ttftCount: number;
  models: BreakdownModel[];
}

/** 执行单元内某个模型（或折叠后的「其他 N 个模型」）的统计 */
export interface BreakdownModelGroup {
  key: string;
  label: string;
  /** 完整名称（折叠行为所含模型列表），用于原生悬停提示 */
  title: string;
  other?: boolean;
  stats: BreakdownStats;
}

/** 执行单元：主智能体、按执行 Agent 归类的子智能体，或外部调用方（SayIt / Folia / GameHot） */
export interface BreakdownBucket {
  key: string;
  tier: BucketTier;
  source: string;
  /** 可选自定义展示名（未传时取 sourceLabel(source)） */
  label?: string;
  /** 可选自定义色块颜色（未传时取 sourceColorVar(source)） */
  color?: string;
  /** 可选行尾轻量元标签（如「语音输入」「快报批次」） */
  meta?: string;
  /** 子智能体会话数（主智能体恒为 0） */
  tasks: number;
  stats: BreakdownStats;
  /** 仅「模型用量」卡需要：按用量降序的模型分组 */
  models?: BreakdownModelGroup[];
}

export interface BreakdownLive {
  label: string;
  value: string;
}

/** 卡片宽度由内容自身决定（统一矩阵卡 600px；不透明底，避免表格内容透出），Hint 外壳不再限宽 */
export const BREAKDOWN_CARD_CLASS = "w-auto max-w-none bg-popover backdrop-blur-none";

/** 矩阵统一下钻到模型行，首列要放树形缩进后的模型全名 */
const MATRIX_WIDTH = 600;

/* -------------------------------- 视觉语法 -------------------------------- */

const stripe = (color: string) =>
  `repeating-linear-gradient(135deg, ${color} 0 1.6px, transparent 1.6px 3.4px)`;

/** 色块 / 构成段的填充：主智能体实心，子智能体同色斜纹 */
export function bucketFill(tier: BucketTier, source: string, colorOverride?: string): CSSProperties {
  const c = colorOverride ?? sourceColorVar(source);
  return tier === "main" ? { background: c } : { backgroundImage: stripe(c), boxShadow: `inset 0 0 0 1px ${c}` };
}

/** 供 StackBar 这类只接受 background 字符串的组件使用 */
export function bucketSegmentColor(tier: BucketTier, source: string): string {
  const c = sourceColorVar(source);
  return tier === "main" ? c : stripe(c);
}

/** 模型行色块深浅：按用量排名递减；折叠行最浅 */
const MODEL_OPACITY = [1, 0.62, 0.4, 0.26];
export const modelOpacity = (index: number, other?: boolean) => (other ? 0.18 : (MODEL_OPACITY[index] ?? 0.2));

export function Swatch({
  tier,
  source,
  color,
  opacity,
}: {
  tier: BucketTier;
  source: string;
  color?: string;
  opacity?: number;
}) {
  return (
    <span
      className="inline-block size-2 shrink-0 rounded-[2px]"
      style={{ ...bucketFill(tier, source, color), opacity }}
      aria-hidden
    />
  );
}

export function Legend() {
  const neutral = "var(--cds-text-secondary)";
  return (
    <span className="flex shrink-0 items-center gap-2.5 text-[9.5px] text-muted-foreground">
      <span className="inline-flex items-center gap-1">
        <span className="inline-block size-[7px] rounded-[2px]" style={{ background: neutral }} />
        主智能体
      </span>
      <span className="inline-flex items-center gap-1">
        <span
          className="inline-block size-[7px] rounded-[2px]"
          style={{ backgroundImage: stripe(neutral), boxShadow: `inset 0 0 0 1px ${neutral}` }}
        />
        子智能体
      </span>
    </span>
  );
}

/** 构成条：组间 3px 缝、组内 1px 发丝缝，flex-grow 按值分配 */
export function CompositionBar({
  groups,
}: {
  groups: { key: string; parts: { key: string; value: number; style: CSSProperties }[] }[];
}) {
  const shown = groups
    .map((g) => ({ ...g, parts: g.parts.filter((p) => p.value > 0) }))
    .filter((g) => g.parts.length > 0);
  return (
    <div className="mt-2.5 flex h-1.5 gap-[3px] overflow-hidden rounded-full bg-accent/60" aria-hidden>
      {shown.map((g) => {
        const sum = g.parts.reduce((s, p) => s + p.value, 0);
        return (
          <div key={g.key} className="flex h-full min-w-[2px] gap-px" style={{ flexGrow: sum, flexBasis: 0 }}>
            {g.parts.map((p) => (
              <div key={p.key} className="h-full min-w-[2px]" style={{ flexGrow: p.value, flexBasis: 0, ...p.style }} />
            ))}
          </div>
        );
      })}
    </div>
  );
}

/** 发丝线分隔的统计条（替代灰底指标格） */
export function StatStrip({ items }: { items: { label: string; value: string; note?: string }[] }) {
  if (items.length === 0) return null;
  return (
    <div className="mt-2.5 flex border-t border-border/50 pt-2">
      {items.map((it, i) => (
        <div key={it.label} className={cn("min-w-0 flex-1 px-2.5", i === 0 ? "pl-0" : "border-l border-border/50")}>
          <div className="truncate text-[9.5px] text-muted-foreground">{it.label}</div>
          <div className="mt-px flex items-baseline gap-1 text-[12px] font-semibold tabular-nums">
            <span className="truncate">{it.value}</span>
            {it.note && <span className="shrink-0 text-[9.5px] font-normal text-muted-foreground">{it.note}</span>}
          </div>
        </div>
      ))}
    </div>
  );
}

/* -------------------------------- 指标口径 -------------------------------- */

const usdEq = (s: BreakdownStats) => s.costUsd + s.costCny / moneyRate();
const promptTotal = (s: BreakdownStats) => s.input + Math.max(s.cacheCreate, 0);
const hitRate = (s: BreakdownStats) => (promptTotal(s) > 0 ? s.cacheRead / promptTotal(s) : null);
const pctText = (v: number) => `${Math.round(v * 100)}%`;
const shareText = (v: number) => (v > 0 && v < 0.01 ? "<1%" : pctText(v));

const TONE_TEXT: Record<StatusTone, string> = {
  success: "text-success",
  warn: "text-warn",
  danger: "text-danger",
};

export function costText(s: Pick<BreakdownStats, "costUsd" | "costCny">, primary: CostCurrency): string {
  const u = s.costUsd;
  const c = s.costCny;
  if (c === 0) return fmtAmount(u, "usd");
  if (u === 0) return fmtAmount(c, "cny");
  return primary === "usd"
    ? `${fmtAmount(u, "usd")} · ${fmtAmount(c, "cny")}`
    : `${fmtAmount(c, "cny")} · ${fmtAmount(u, "usd")}`;
}

const METRIC_TITLE: Record<BreakdownMetric, string> = {
  calls: "请求数",
  model: "模型用量",
  ttft: "首字延迟",
  hit: "缓存命中率",
  tokens: "Tokens",
  speed: "速度",
  flow: "流速",
  cost: "费用",
};

type ColKey = "calls" | "tokens" | "ttft" | "hit" | "speed" | "flow" | "cost";

/** 七个数据列等宽：悬停光带无论落在哪一列都一样宽 */
const COL_W = 60;

/**
 * 悬停列「胶囊列头 + 发丝框」（W2）：列头为实心胶囊，下方整列用 1px 发丝框从首行圈到合计行、
 * 圆角收口，底色只留极淡一层（样式见 styles.css 的 .band-col）。
 * 数据列一律居中：胶囊、大字、小字共用一条中轴。
 */
const BAND_BODY = "band-col";

const COLS: { key: ColKey; label: string; width: number }[] = [
  { key: "calls", label: "请求", width: COL_W },
  { key: "tokens", label: "Tokens", width: COL_W },
  { key: "ttft", label: "首字", width: COL_W },
  { key: "hit", label: "命中", width: COL_W },
  { key: "speed", label: "速度", width: COL_W },
  { key: "flow", label: "流速", width: COL_W },
  { key: "cost", label: "费用", width: COL_W },
];

const focusColumn = (m: BreakdownMetric): ColKey => (m === "model" ? "tokens" : m);

const ADDITIVE: Partial<Record<ColKey, (s: BreakdownStats) => number>> = {
  calls: (s) => s.calls,
  tokens: (s) => s.input + s.output,
  cost: usdEq,
};

/* -------------------------------- 矩阵 -------------------------------- */

interface MatrixRow {
  key: string;
  kind: "agent" | "model";
  tier: BucketTier;
  source: string;
  color?: string;
  label: string;
  title?: string;
  meta?: string;
  stats: BreakdownStats;
  /** 子智能体缩进一级 */
  nested: boolean;
  /** 模型行：在本组中的序号 / 是否最后一行（决定树形连线收口） */
  index?: number;
  last?: boolean;
  other?: boolean;
  /** Agent 行第二行小字（模型卡里只用一个模型时显示模型名） */
  detail?: string;
}

interface MatrixSection {
  key: string;
  label?: string;
  subtotal?: BreakdownStats | null;
  rows: MatrixRow[];
}

function Matrix({
  focus,
  sections,
  total,
  primary,
  unitHeader = "执行单元",
  ttftThresholds,
}: {
  focus: ColKey;
  sections: MatrixSection[];
  total: BreakdownStats;
  primary: CostCurrency;
  unitHeader?: string;
  /** 对话级首字阈值（Antigravity 对话 + Gemini 模型传 15s/30s）：只作用于主智能体行与合计行，子智能体行恒走默认 5s/10s */
  ttftThresholds?: TtftThresholds;
}) {
  const value = (key: ColKey, s: BreakdownStats, ttftScale?: TtftThresholds): ReactNode => {
    switch (key) {
      case "calls":
        return fmtNumber(s.calls);
      case "tokens":
        return fmtTokens(s.input + s.output);
      case "ttft":
        return s.ttft == null ? "—" : (
          <span className={TONE_TEXT[ttftTone(s.ttft, ttftScale)]}>{fmtSeconds(s.ttft)}</span>
        );
      case "hit": {
        const r = hitRate(s);
        return r == null ? "—" : <span className={TONE_TEXT[hitTone(r)]}>{fmtHitPct(r)}%</span>;
      }
      case "speed":
        return fmtSpeed(s.speed);
      case "flow":
        return fmtSpeed(s.flow);
      case "cost": {
        if (s.costUsd !== 0 && s.costCny !== 0) {
          const [a, b] =
            primary === "usd"
              ? [fmtAmount(s.costUsd, "usd"), fmtAmount(s.costCny, "cny")]
              : [fmtAmount(s.costCny, "cny"), fmtAmount(s.costUsd, "usd")];
          return (
            <>
              {a}
              <span className="block text-[9.5px] font-normal text-muted-foreground">{b}</span>
            </>
          );
        }
        return costText(s, primary);
      }
    }
  };

  const secondLine = (key: ColKey, s: BreakdownStats): string | null => {
    const add = ADDITIVE[key];
    if (add) {
      const t = add(total);
      return t > 0 ? shareText(add(s) / t) : "—";
    }
    if (key === "ttft") return `${fmtNumber(s.ttftCount)} 次`;
    if (key === "hit") return fmtTokens(s.cacheRead);
    if (key === "flow") return hasConcurrency(s.concurrency) ? fmtConcurrency(s.concurrency) : null;
    return `解 ${fmtSpeed(s.decode)}`;
  };

  const cellPad = (_i: number) => "px-1.5";

  const firstBodyKey = sections[0]?.label ? `sec:${sections[0].key}` : sections[0]?.rows[0]?.key;

  const dataCells = (
    s: BreakdownStats,
    opts: { second: boolean; model?: boolean; first?: boolean; ttftThresholds?: TtftThresholds },
  ) =>
    COLS.map((c, i) => {
      const on = c.key === focus;
      const sub = on && opts.second ? secondLine(c.key, s) : null;
      return (
        <td
          key={c.key}
          className={cn(
            "overflow-hidden text-center align-middle tabular-nums",
            cellPad(i),
            opts.model ? "py-0.5 text-[10.5px]" : "py-1 text-[11px]",
            on
              ? cn("text-foreground", BAND_BODY, opts.first && "band-top", opts.model ? "font-medium" : "font-semibold")
              : "text-muted-foreground",
          )}
        >
          {value(c.key, s, opts.ttftThresholds)}
          {sub && (
            <span className="block text-[9.5px] font-normal text-muted-foreground">{sub}</span>
          )}
        </td>
      );
    });

  const labelCell = (r: MatrixRow) => {
    if (r.kind === "agent") {
      const meta = sourceMeta(r.source);
      return (
        <td className="py-1 pr-1 align-middle">
          <div className={cn("flex min-w-0 items-center gap-1.5", r.nested && "pl-2")}>
            <Swatch tier={r.tier} source={r.source} color={r.color} />
            <span
              className="shrink-0 text-[11px] font-medium"
              style={r.tier === "sub" ? { color: meta?.textVar } : { color: "var(--cds-text-primary)" }}
            >
              {r.label}
            </span>
            {r.meta && <span className="min-w-0 truncate text-[9.5px] text-muted-foreground">{r.meta}</span>}
          </div>
          {r.detail && (
            <div
              className={cn(
                "mt-px truncate font-mono text-[9.5px] text-muted-foreground",
                r.nested ? "pl-[22px]" : "pl-[14px]",
              )}
              title={r.detail}
            >
              {r.detail}
            </div>
          )}
        </td>
      );
    }
    return (
      <td className="relative py-0.5 pr-1 align-middle">
        <span
          className={cn("absolute top-0 w-px bg-border", r.nested ? "left-[11.5px]" : "left-[3.5px]", r.last ? "h-1/2" : "bottom-0")}
          aria-hidden
        />
        <span
          className={cn("absolute top-1/2 h-px w-[6px] bg-border", r.nested ? "left-[11.5px]" : "left-[3.5px]")}
          aria-hidden
        />
        <div className={cn("flex min-w-0 items-center gap-1.5", r.nested ? "pl-[22px]" : "pl-[14px]")}>
          <Swatch tier={r.tier} source={r.source} color={r.color} opacity={modelOpacity(r.index ?? 0, r.other)} />
          <span
            className={cn(
              "min-w-0 truncate text-[10.5px]",
              r.other ? "text-muted-foreground" : "font-mono text-text-secondary",
            )}
            title={r.title}
          >
            {r.label}
          </span>
        </div>
      </td>
    );
  };

  return (
    <table className="mt-3 w-full table-fixed border-separate border-spacing-0">
      <colgroup>
        <col />
        {COLS.map((c) => (
          <col key={c.key} style={{ width: c.width }} />
        ))}
      </colgroup>
      <thead>
        <tr>
          <th className="py-1.5 pl-0 text-left text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
            {unitHeader}
          </th>
          {COLS.map((c, i) => {
            const on = c.key === focus;
            return (
              <th
                key={c.key}
                className={cn(
                  "whitespace-nowrap py-1.5 text-center text-[10px] font-medium tracking-[0.04em]",
                  on ? "px-0.5" : cellPad(i),
                  on ? "text-foreground" : "text-muted-foreground",
                )}
              >
                {on ? (
                  <span className="inline-block rounded-full bg-foreground px-2 py-px font-semibold text-popover">
                    {c.label}
                  </span>
                ) : (
                  c.label
                )}
              </th>
            );
          })}
        </tr>
      </thead>
      <tbody>
        {sections.map((sec) => (
          <Fragment key={sec.key}>
            {sec.label &&
              (sec.subtotal ? (
                <tr>
                  <td className="pb-0.5 pt-2 text-[10px] font-medium tracking-[0.04em] text-muted-foreground">{sec.label}</td>
                  {COLS.map((c, i) => (
                    <td
                      key={c.key}
                      className={cn(
                        "pb-0.5 pt-2 text-center text-[10px] tabular-nums",
                        cellPad(i),
                        c.key === focus
                          ? cn("font-medium text-foreground/75", BAND_BODY, firstBodyKey === `sec:${sec.key}` && "band-top")
                          : "text-muted-foreground/80 [&>span]:opacity-70",
                      )}
                    >
                      {value(c.key, sec.subtotal!)}
                    </td>
                  ))}
                </tr>
              ) : (
                <tr>
                  <td className="whitespace-nowrap pb-0.5 pt-2 text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
                    {sec.label}
                  </td>
                  {COLS.map((c) => (
                    <td
                      key={c.key}
                      className={cn(c.key === focus && BAND_BODY, c.key === focus && firstBodyKey === `sec:${sec.key}` && "band-top")}
                    />
                  ))}
                </tr>
              ))}
            {sec.rows.map((r) => (
              <tr key={r.key} className="transition-colors hover:[&>td]:text-foreground">
                {labelCell(r)}
                {dataCells(r.stats, {
                  second: true,
                  model: r.kind === "model",
                  first: r.key === firstBodyKey,
                  // 仅主智能体（含其模型行）跟随对话阈值；子智能体行（如 DSH worker）保持默认 5s/10s
                  ttftThresholds: r.tier === "main" ? ttftThresholds : undefined,
                })}
              </tr>
            ))}
          </Fragment>
        ))}
        <tr>
          <td className="border-t border-border/50 pt-1.5 text-[11px] font-medium text-text-secondary">合计</td>
          {COLS.map((c, i) => {
            const on = c.key === focus;
            return (
              <td
                key={c.key}
                className={cn(
                  "border-t border-border/50 pb-1.5 pt-1.5 text-center text-[11px] tabular-nums",
                  cellPad(i),
                  on ? cn("font-semibold text-foreground", BAND_BODY, "band-bottom") : "font-medium text-text-secondary",
                )}
              >
                {value(c.key, total, ttftThresholds)}
              </td>
            );
          })}
        </tr>
      </tbody>
    </table>
  );
}

/* -------------------------------- 主组件 -------------------------------- */

/**
 * 流速悬停卡的折线：基线贴齐原胶囊横线下界（hero-zone 底部），只向上延伸，
 * 穿过主数字等文字下方（z-0 被 z-1 文字遮挡），不向下侵入矩阵/数据表。
 */
const SPARK_H = 58;
const SPARK_PAD_TOP = 4;
const SPARK_BASE_Y = SPARK_H - 2;

function FlowSparkline({ values, width }: { values: number[]; width: number }) {
  const rawId = useId();
  const gid = `flow-spark-${rawId.replace(/[^a-zA-Z0-9_-]/g, "")}`;
  const max = values.reduce((m, v) => Math.max(m, v), 0);
  if (values.length < 2 || !(max > 0)) return null;
  const pts = values.map((v, i) => ({
    x: (i / (values.length - 1)) * width,
    y: SPARK_BASE_Y - (Math.max(0, v) / max) * (SPARK_BASE_Y - SPARK_PAD_TOP),
  }));
  const clampY = (y: number) => Math.min(SPARK_BASE_Y, Math.max(SPARK_PAD_TOP, y));
  let line = `M ${pts[0].x.toFixed(2)} ${pts[0].y.toFixed(2)}`;
  for (let i = 0; i < pts.length - 1; i++) {
    const p0 = pts[i - 1] ?? pts[i];
    const p1 = pts[i];
    const p2 = pts[i + 1];
    const p3 = pts[i + 2] ?? p2;
    const c1x = p1.x + (p2.x - p0.x) / 6;
    const c1y = clampY(p1.y + (p2.y - p0.y) / 6);
    const c2x = p2.x - (p3.x - p1.x) / 6;
    const c2y = clampY(p2.y - (p3.y - p1.y) / 6);
    line += ` C ${c1x.toFixed(2)} ${c1y.toFixed(2)}, ${c2x.toFixed(2)} ${c2y.toFixed(2)}, ${p2.x.toFixed(2)} ${p2.y.toFixed(2)}`;
  }
  const area = `${line} L ${width} ${SPARK_H} L 0 ${SPARK_H} Z`;
  return (
    <svg
      viewBox={`0 0 ${width} ${SPARK_H}`}
      preserveAspectRatio="none"
      aria-hidden="true"
      className="pointer-events-none absolute inset-x-0 bottom-0 h-[58px] w-full overflow-hidden"
    >
      <defs>
        <linearGradient id={gid} x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stopColor="var(--cds-text-primary)" stopOpacity="0.14" />
          <stop offset="70%" stopColor="var(--cds-text-primary)" stopOpacity="0.04" />
          <stop offset="100%" stopColor="var(--cds-text-primary)" stopOpacity="0" />
        </linearGradient>
      </defs>
      <path d={area} fill={`url(#${gid})`} />
      <path
        d={line}
        fill="none"
        stroke="var(--cds-text-primary)"
        strokeOpacity="0.55"
        strokeWidth="1.25"
        strokeLinecap="round"
        strokeLinejoin="round"
        vectorEffect="non-scaling-stroke"
      />
    </svg>
  );
}

const shortModel = (id: string) => {
  const slash = id.lastIndexOf("/");
  return slash >= 0 && slash < id.length - 1 ? id.slice(slash + 1) : id;
};

export function BreakdownCard({
  metric,
  total,
  buckets,
  subTotal,
  primaryCurrency,
  scope,
  waterfallMaxMs,
  live,
  status,
  sparkline,
  unitHeader,
  eyebrowScope,
  ttftNote,
  ttftThresholds,
}: {
  metric: BreakdownMetric;
  total: BreakdownStats;
  /** 会话行 = 主智能体 + 按 Agent 归类的子智能体；所有卡片都渲染完整矩阵表格 */
  buckets: BreakdownBucket[];
  /** 全部子智能体合计（多个子 Agent 时显示在「子智能体」小标题行） */
  subTotal?: BreakdownStats | null;
  primaryCurrency: CostCurrency;
  scope: "session" | "subtask" | "request";
  /** 单步行：耗时瀑布按组内最长请求 asinh 缩放 */
  waterfallMaxMs?: number;
  live?: BreakdownLive | null;
  /** 单步行的请求状态（决定缺数据时的脚注） */
  status?: string;
  /** 流速卡折线序列（沿活跃墙钟并集等距采样的瞬时总速度） */
  sparkline?: number[];
  /** 矩阵首列表头覆盖（默认「执行单元」，外部调用多应用对比传「调用方」） */
  unitHeader?: string;
  /** 小标题后缀覆盖（如「 · 按调用方拆分」） */
  eyebrowScope?: string;
  /** 「首字」卡首行右侧口径备注（仅 antigravity 对话悬停卡传「含思考段」） */
  ttftNote?: string;
  /** 对话级首字阈值（仅 Antigravity 对话 + Gemini 模型传 15s/30s；其余默认 5s/10s） */
  ttftThresholds?: TtftThresholds;
}) {
  const multi = buckets.length > 1;
  const isModel = metric === "model";
  const single = buckets[0];
  const hasSub = buckets.some((b) => b.tier === "sub");
  const hasMain = buckets.some((b) => b.tier === "main");
  const focus = focusColumn(metric);
  const totalTokens = total.input + total.output;
  const bothCurrencies = total.costUsd !== 0 && total.costCny !== 0;
  const isRequest = scope === "request";
  const folded = buckets.some((b) => b.models?.some((m) => m.other));

  /* ---------- 主数字 ---------- */
  let hero: ReactNode;
  let heroUnit = "";
  let heroAux: ReactNode = null;
  switch (metric) {
    case "calls":
      hero = fmtNumber(total.calls);
      heroUnit = "次请求";
      if (total.errors > 0) heroAux = <span className="text-danger">{fmtNumber(total.errors)} 失败</span>;
      break;
    case "model":
      hero = String(total.models.length);
      heroUnit = "个模型";
      heroAux = `${fmtTokens(totalTokens)} Token`;
      break;
    case "tokens":
      hero = fmtTokens(totalTokens);
      heroUnit = "Token";
      break;
    case "ttft":
      hero = <TtftPill ms={total.ttft} size="lg" thresholds={ttftThresholds} />;
      heroUnit = isRequest ? "首字" : "平均首字";
      break;
    case "hit":
      hero = <HitRatePill read={total.cacheRead} input={total.input} write={total.cacheCreate} size="lg" />;
      heroUnit = isRequest ? "本步命中" : "整体命中";
      break;
    case "speed":
      hero = fmtSpeed(total.speed);
      heroUnit = "tok/s 总速";
      heroAux = `解码 ${fmtSpeed(total.decode)} · 流速 ${fmtSpeed(total.flow)}`;
      break;
    case "flow": {
      hero = fmtSpeed(total.flow);
      heroUnit = "tok/s 流速";
      const conc = hasConcurrency(total.concurrency) ? ` · ${fmtConcurrency(total.concurrency)}` : "";
      heroAux = `总速 ${fmtSpeed(total.speed)}${conc}`;
      break;
    }
    case "cost": {
      const usdFirst = primaryCurrency === "usd" ? total.costUsd !== 0 || total.costCny === 0 : total.costCny === 0;
      hero = usdFirst ? fmtAmount(total.costUsd, "usd") : fmtAmount(total.costCny, "cny");
      if (bothCurrencies) heroUnit = `+ ${usdFirst ? fmtAmount(total.costCny, "cny") : fmtAmount(total.costUsd, "usd")}`;
      break;
    }
  }
  const heroIsPill = metric === "ttft" || metric === "hit";

  /* ---------- 构成条 / 瀑布 ---------- */
  let bar: ReactNode = null;
  const additive = ADDITIVE[focus];
  if (isModel) {
    bar = (
      <CompositionBar
        groups={buckets.map((b) => ({
          key: b.key,
          parts: (b.models && b.models.length > 0 ? b.models : [{ key: "all", label: "", title: "", stats: b.stats }]).map(
            (m, i) => ({
              key: m.key,
              value: m.stats.input + m.stats.output,
              style: { ...bucketFill(b.tier, b.source, b.color), opacity: modelOpacity(i, (m as BreakdownModelGroup).other) },
            }),
          ),
        }))}
      />
    );
  } else if (additive && multi) {
    bar = (
      <CompositionBar
        groups={[
          {
            key: "all",
            parts: buckets.map((b) => ({ key: b.key, value: additive(b.stats), style: bucketFill(b.tier, b.source, b.color) })),
          },
        ]}
      />
    );
  } else if (metric === "tokens" || metric === "hit") {
    const src = single?.source;
    bar = (
      <CompositionBar
        groups={[
          {
            key: "all",
            parts: [
              {
                key: "read",
                value: total.cacheRead,
                style: {
                  background:
                    metric === "hit" ? "var(--color-success)" : src ? sourceColorVar(src) : "var(--accent-brand)",
                },
              },
              { key: "miss", value: Math.max(total.input - total.cacheRead, 0), style: { background: "var(--cds-gray-350)" } },
              {
                key: metric === "hit" ? "write" : "out",
                value: metric === "hit" ? total.cacheCreate : total.output,
                style: { background: "var(--cds-gray-500)" },
              },
            ],
          },
        ]}
      />
    );
  } else if (metric === "ttft" || metric === "speed") {
    const ttftForBar = isRequest ? total.ttft : total.ttftCount > 0 ? total.ttftSum : null;
    bar = (
      <Waterfall
        durationMs={total.totalDuration}
        ttftMs={ttftForBar}
        maxMs={isRequest ? Math.max(waterfallMaxMs ?? 0, total.totalDuration, 1) : Math.max(total.totalDuration, 1)}
        className="mt-2.5 h-1.5"
      />
    );
  }

  /* ---------- 矩阵分区 ---------- */
  const sections: MatrixSection[] = [];
  {
    const agentMeta = (b: BreakdownBucket): string => {
      if (b.meta) return b.meta;
      const parts: string[] = [];
      if (b.tier === "sub" && b.tasks > 0) parts.push(`${fmtNumber(b.tasks)} 任务`);
      // 子智能体已有「N 任务」时不再追加模型数（下方模型行已经说明），避免首列被截断
      if (b.models && b.models.length > 1 && !(b.tier === "sub" && b.tasks > 0)) {
        parts.push(`${b.stats.models.length} 模型`);
      }
      return parts.join(" · ");
    };
    const rowsFor = (b: BreakdownBucket, nested: boolean): MatrixRow[] => {
      const singleModel =
        b.models?.length === 1
          ? b.models[0].label
          : b.stats.models.length === 1
            ? b.stats.models[0].modelId
            : undefined;
      const rows: MatrixRow[] = [
        {
          key: b.key,
          kind: "agent",
          tier: b.tier,
          source: b.source,
          color: b.color,
          label: b.label ?? sourceLabel(b.source),
          meta: agentMeta(b),
          detail: singleModel ? shortModel(singleModel) : undefined,
          stats: b.stats,
          nested,
        },
      ];
      if (b.models && b.models.length > 1) {
        b.models.forEach((m, i) =>
          rows.push({
            key: `${b.key}:${m.key}`,
            kind: "model",
            tier: b.tier,
            source: b.source,
            color: b.color,
            label: m.other ? m.label : shortModel(m.label),
            title: m.title,
            stats: m.stats,
            nested,
            index: i,
            last: i === b.models!.length - 1,
            other: m.other,
          }),
        );
      }
      return rows;
    };

    if (multi) {
      const mains = buckets.filter((b) => b.tier === "main");
      const subs = buckets.filter((b) => b.tier === "sub");
      const subAgents = new Set(subs.map((b) => b.source)).size;
      if (mains.length > 0) {
        sections.push({
          key: "main",
          label: subs.length > 0 ? "主智能体" : undefined,
          rows: mains.flatMap((b) => rowsFor(b, false)),
        });
      }
      if (subs.length > 0) {
        sections.push({
          key: "sub",
          label: `子智能体 · ${subAgents} 个 Agent`,
          subtotal: subs.length > 1 ? subTotal : null,
          rows: subs.flatMap((b) => rowsFor(b, true)),
        });
      }
    } else if (single) {
      sections.push({ key: "single", rows: rowsFor(single, false) });
    }
  }

  /* ---------- 统计条 ---------- */
  let cells: { label: string; value: string; note?: string }[] = [];
  const decodeMs =
    total.totalDuration > 0 && (isRequest ? total.ttft != null : total.ttftCount > 0)
      ? Math.max(total.totalDuration - (isRequest ? (total.ttft ?? 0) : total.ttftSum), 0)
      : null;
  const ttftPart = isRequest ? total.ttft : total.ttftCount > 0 ? total.ttftSum : null;
  const durShare = (v: number | null) =>
    v != null && total.totalDuration > 0 ? pctText(Math.min(v / total.totalDuration, 1)) : undefined;
  switch (metric) {
    case "calls": {
      const done = Math.max(total.calls - total.errors - total.cancelled - total.running, 0);
      cells = [
        { label: "完成", value: fmtNumber(done) },
        { label: "失败 / 取消", value: `${fmtNumber(total.errors)} / ${fmtNumber(total.cancelled)}` },
        { label: "进行中", value: fmtNumber(total.running) },
      ];
      break;
    }
    case "model":
    case "tokens":
      cells = [
        { label: "缓存读", value: fmtTokens(total.cacheRead) },
        { label: "未命中输入", value: fmtTokens(Math.max(total.input - total.cacheRead, 0)) },
        { label: "输出", value: fmtTokens(total.output) },
      ];
      break;
    case "hit":
      cells = [
        { label: "缓存读", value: fmtTokens(total.cacheRead) },
        { label: "未命中输入", value: fmtTokens(Math.max(total.input - total.cacheRead, 0)) },
        { label: "缓存写", value: fmtTokens(total.cacheCreate) },
      ];
      break;
    case "ttft":
      cells = [
        { label: "总耗时", value: fmtDuration(total.totalDuration > 0 ? total.totalDuration : null) },
        { label: isRequest ? "首字" : "首字累计", value: fmtDuration(ttftPart), note: durShare(ttftPart) },
        { label: "解码阶段", value: fmtDuration(decodeMs), note: durShare(decodeMs) },
      ];
      break;
    case "speed":
      cells = [
        { label: "总耗时", value: fmtDuration(total.totalDuration > 0 ? total.totalDuration : null) },
        { label: "输出", value: fmtTokens(total.output) },
        { label: isRequest ? "首字" : "平均首字", value: fmtDuration(total.ttft) },
      ];
      break;
    case "flow":
      cells = [
        { label: "活跃墙钟", value: fmtDuration(total.flowActiveMs > 0 ? total.flowActiveMs : null) },
        { label: "总耗时", value: fmtDuration(total.totalDuration > 0 ? total.totalDuration : null) },
        { label: "输出", value: fmtTokens(total.output) },
      ];
      break;
    case "cost":
      if (bothCurrencies) {
        const usdCell = { label: "美元计价部分", value: fmtAmount(total.costUsd, "usd") };
        const cnyCell = { label: "人民币计价部分", value: fmtAmount(total.costCny, "cny") };
        cells = primaryCurrency === "usd" ? [usdCell, cnyCell] : [cnyCell, usdCell];
      }
      break;
  }

  /* ---------- 脚注 ---------- */
  let footer = "";
  switch (metric) {
    case "calls":
      footer = multi ? "按 API 调用次数计 · 子智能体按执行 Agent 归类" : "按 API 调用次数计";
      break;
    case "model":
      footer = folded
        ? "Token = 输入 + 输出 · 模型行深浅按用量递减 · 超过 4 个模型折叠为「其他」"
        : buckets.some((b) => (b.models?.length ?? 0) > 1)
          ? "Token = 输入 + 输出 · 模型行深浅按用量递减"
          : "Token = 输入 + 输出";
      break;
    case "tokens":
      footer = "输入（含缓存读）+ 输出";
      break;
    case "hit":
      footer = "缓存读 ÷ 总 prompt（未缓存输入 + 缓存读 + 缓存写）";
      break;
    case "ttft":
    case "speed":
      if (total.totalDuration <= 0) {
        footer = isRequest
          ? status === "running"
            ? "步骤尚未落库，完成后写入精确耗时"
            : "该请求没有耗时数据，无法拆分"
          : "尚无已落库耗时数据";
      } else if (ttftPart == null) {
        footer = isRequest ? "该请求缺少首字时间戳，无法拆分" : "缺少首字时间戳，无法拆分";
      } else if (metric === "ttft") {
        const scale = ttftThresholds ?? TTFT_THRESHOLDS_DEFAULT;
        const legend = `≤${scale.greenSec}s 绿 / ${scale.greenSec}–${scale.yellowSec}s 黄 / >${scale.yellowSec}s 红`;
        footer = isRequest
          ? `${legend} · 耗时条按组内最长 ${fmtDuration(waterfallMaxMs ?? null)} 压缩`
          : `按 ${fmtNumber(total.calls)} 条请求${
              total.ttftCount < total.calls ? ` · ${fmtNumber(total.ttftCount)} 条有首字` : ""
            } · ${legend}`;
      } else {
        footer = "总速 = 输出 ÷ 耗时 · 解码 = 输出 ÷ (耗时 − 首字)";
      }
      break;
    case "cost":
      footer = bothCurrencies
        ? `${primaryCurrency === "usd" ? "美元" : "人民币"}在前（主智能体计价币种）· 占比按 1 USD = ${moneyRate()} CNY 折算`
        : "按各模型价格表币种计价";
      break;
    case "flow":
      if (total.flowActiveMs <= 0) {
        footer = isRequest
          ? status === "running"
            ? "步骤尚未落库，完成后写入精确耗时"
            : "该请求没有耗时数据，无法计算流速"
          : "尚无已落库耗时数据";
      } else {
        footer = hasConcurrency(total.concurrency)
          ? "流速 = 输出 ÷ 活跃墙钟并集 · 倍数 = 总耗时 ÷ 活跃墙钟"
          : "流速 = 输出 ÷ 活跃墙钟并集";
      }
      break;
  }

  const eyebrowSuffix =
    eyebrowScope ??
    (multi
      ? " · 按 Agent 拆分"
      : (single?.models?.length ?? 0) > 1
        ? " · 按模型拆分"
        : scope === "subtask"
          ? " · 子任务"
          : isRequest
            ? " · 本步"
            : "");

  const cardWidth = MATRIX_WIDTH;

  return (
    <div style={{ width: cardWidth }}>
      {metric === "flow" ? (
        <div className="relative overflow-hidden">
          {sparkline && <FlowSparkline values={sparkline} width={cardWidth} />}
          <div className="relative z-[1]">
            <div className="flex h-3.5 items-center justify-between gap-2">
              <span className="truncate text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
                {METRIC_TITLE[metric]}
                {eyebrowSuffix}
              </span>
              {multi && hasMain && hasSub && <Legend />}
            </div>
            <div className="mt-1.5 flex h-[22px] items-center gap-1.5">
              <span className="text-[22px] font-semibold leading-none tabular-nums">{hero}</span>
              {heroUnit && <span className="text-[11px] text-muted-foreground tabular-nums">{heroUnit}</span>}
              {heroAux && <span className="ml-auto text-[11px] text-text-secondary tabular-nums">{heroAux}</span>}
            </div>
            <div className="relative mt-2.5 h-1.5">
              <span className="absolute inset-x-0 bottom-0 h-px bg-foreground/10" aria-hidden />
            </div>
          </div>
        </div>
      ) : (
        <>
          <div className="flex items-center justify-between gap-2">
            <span className="truncate text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
              {METRIC_TITLE[metric]}
              {eyebrowSuffix}
            </span>
            <span className="flex shrink-0 items-center gap-2">
              {ttftNote && metric === "ttft" && (
                <span className="text-[10px] text-muted-foreground/75">{ttftNote}</span>
              )}
              {multi && hasMain && hasSub && <Legend />}
            </span>
          </div>

          <div className="mt-1.5 flex items-center gap-1.5">
            {heroIsPill ? hero : <span className="text-[22px] font-semibold leading-none tabular-nums">{hero}</span>}
            {heroUnit && <span className="text-[11px] text-muted-foreground tabular-nums">{heroUnit}</span>}
            {heroAux && <span className="ml-auto text-[11px] text-text-secondary tabular-nums">{heroAux}</span>}
          </div>

          {live && (
            <div className="mt-2 flex items-center justify-between gap-2 rounded-md bg-clay/12 px-2 py-1 text-[10.5px] text-accent-text">
              <span className="min-w-0 truncate">{live.label}</span>
              <span className="shrink-0 font-mono font-semibold tabular-nums">{live.value}</span>
            </div>
          )}

          {bar}
        </>
      )}

      <Matrix
        focus={focus}
        sections={sections}
        total={total}
        primary={primaryCurrency}
        unitHeader={unitHeader}
        ttftThresholds={ttftThresholds}
      />

      <StatStrip items={cells} />

      {footer && (
        <div
          className={cn(
            "mt-2 text-[9.5px] leading-snug text-muted-foreground/75",
            cells.length === 0 && "border-t border-border/50 pt-1.5",
          )}
        >
          {footer}
        </div>
      )}
    </div>
  );
}
