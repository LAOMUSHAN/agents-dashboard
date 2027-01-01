import type { ReactNode } from "react";
import { ArrowDown, ArrowUp } from "lucide-react";
import { fmtAmount, fmtCostIn } from "@/format";
import { cn } from "@/lib/utils";
import { Hint, HintText } from "./hint";

/**
 * 全站统一表格排版原语（修复 border-separate 下 tr.border-b 被浏览器忽略的系统性问题）：
 * - 所有表头底线与行分隔线落在 th / td 上（[&>th]:border-b / [&>td]:border-b）；
 * - 统一字号：表头 10.5px + tracking-[0.06em]，单元格 12px + tabular-nums；
 * - 统一对齐：标识左对齐、量值右对齐、可变宽徽标居中；
 * - 统一空值符：「—」。
 */
export const TABLE_BASE = "w-full border-separate border-spacing-0";
export const THEAD_STICKY =
  "sticky top-0 z-10 bg-card [&>tr>th]:bg-card [&>tr>th]:border-b [&>tr>th]:border-border/75";
export const THEAD_PLAIN = "[&>tr>th]:border-b [&>tr>th]:border-border/75";

export const TH_BASE =
  "px-2 py-2 text-[10.5px] font-medium tracking-[0.06em] text-muted-foreground whitespace-nowrap select-none";
export const TH_NUM = cn(TH_BASE, "text-right");

export const TD_BASE = "px-2 py-1.5 text-[12px] whitespace-nowrap align-middle";
export const TD_NUM = cn(TD_BASE, "text-right tabular-nums");

/** 表格内文字/数值/药丸悬停统一微暗反馈（跨深浅主题与全数据源保持一致，不窜色、不加下划线） */
export const HOVER_DIM = "transition-opacity duration-150 hover:opacity-65";

export const TR_ROW =
  "group transition-colors [&>td]:border-b [&>td]:border-border/45 last:[&>td]:border-b-0 hover:bg-accent/40 hover:[&>td:first-child]:shadow-[inset_2px_0_0_var(--accent-brand)]";
export const TR_CHILD =
  "transition-colors [&>td]:border-b [&>td]:border-border/35 last:[&>td]:border-b-0 hover:bg-accent/35 hover:[&>td:first-child]:shadow-[inset_2px_0_0_var(--accent-brand)]";

/** 统一空值占位 */
export function EmptyDash({ className }: { className?: string }) {
  return <span className={cn("text-muted-foreground/50", className)}>—</span>;
}

/**
 * 分币种费用单元：单币种单行显示；双币种（人民币 + 美元）自动紧凑双行右对齐堆叠，
 * 与同行的「耗时/首 tok」「速度/解码」行高完全齐平，避免横向撑宽或撞列。
 * `primary` 指定双币种时排在上行（主色）的币种，默认人民币在前；请求日志按主智能体模型的计价币种传入。
 */
export function SplitCost({
  usd,
  cny,
  singleCost,
  singleCurrency,
  primary = "cny",
}: {
  usd?: number;
  cny?: number;
  singleCost?: number;
  singleCurrency?: string | null;
  primary?: "usd" | "cny";
}) {
  if (singleCost !== undefined) {
    return <span>{fmtCostIn(singleCost, singleCurrency)}</span>;
  }
  const u = usd ?? 0;
  const c = cny ?? 0;
  if (c === 0) return <span>{fmtAmount(u, "usd")}</span>;
  if (u === 0) return <span>{fmtAmount(c, "cny")}</span>;
  const [top, bottom] =
    primary === "usd" ? [fmtAmount(u, "usd"), fmtAmount(c, "cny")] : [fmtAmount(c, "cny"), fmtAmount(u, "usd")];
  return (
    <div className="flex flex-col items-end leading-tight tabular-nums">
      <span>{top}</span>
      <span className="text-[10.5px] text-muted-foreground">{bottom}</span>
    </div>
  );
}

/** 可排序列头：支持内嵌口径提示卡与方向箭头 */
export function SortableTh<K extends string>({
  col,
  activeCol,
  dir,
  onSort,
  align = "right",
  hint,
  children,
  className,
}: {
  col: K;
  activeCol: K;
  dir: "asc" | "desc";
  onSort: (col: K) => void;
  align?: "left" | "center" | "right";
  hint?: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  const active = activeCol === col;
  const icon = active ? (
    dir === "desc" ? (
      <ArrowDown size={10} className="shrink-0 text-clay" />
    ) : (
      <ArrowUp size={10} className="shrink-0 text-clay" />
    )
  ) : null;

  const btn = (
    <button
      type="button"
      onClick={() => onSort(col)}
      className={cn(
        "inline-flex items-center gap-0.5 rounded px-0.5 transition-colors hover:text-foreground",
        active && "text-foreground",
        align === "right" && "justify-end",
        align === "center" && "justify-center",
      )}
    >
      {align === "right" && icon}
      <span>{children}</span>
      {align !== "right" && icon}
    </button>
  );

  return (
    <th
      aria-sort={active ? (dir === "desc" ? "descending" : "ascending") : "none"}
      className={cn(
        TH_BASE,
        align === "right" ? "text-right" : align === "center" ? "text-center" : "text-left",
        className,
      )}
    >
      {hint ? <Hint content={hint}>{btn}</Hint> : btn}
    </th>
  );
}

/** 请求日志与用量明细共用的统一表头口径说明 */
export const HIT_RATE_HINT = (
  <HintText title="缓存命中率">
    缓存读 ÷ 总 prompt（未缓存输入 + 缓存读 + 缓存写）。缓存写是这一轮新写入缓存的部分，算未命中；Claude Code 的命中率通常在 95–99%，不会正好 100%。
  </HintText>
);

export const TOKENS_HINT = (
  <HintText title="Tokens 口径">
    输入（含缓存读）+ 输出。Claude 的输入绝大部分是缓存读，不是新增 token；缓存写和输出才更接近实际新增量。
  </HintText>
);

export const SPEED_HINT = (
  <HintText title="速度与首 token 口径">
    上行为总速度（输出 ÷ LLM 耗时），下行为解码速度（输出 ÷ (LLM 耗时 − 首 token)）。
  </HintText>
);

export const FLOW_HINT = (
  <HintText title="流速口径">
    对话内所有请求（主智能体 + 子智能体）的输出 tokens ÷ 请求活跃墙钟并集（秒），与总速度同口径（含首字等待）。并行子智能体重叠的墙钟只算一次，所以并行会叠加、串行不叠加；下方倍数 = Σ请求耗时 ÷ 活跃墙钟并集。
  </HintText>
);
