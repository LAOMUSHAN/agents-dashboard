import { useLayoutEffect, useMemo, useRef, useState } from "react";
import { ChevronDown } from "lucide-react";
import type { SourceFilter, Summary, TrendPoint } from "../../shared/types";
import { costSplitCandidates, fmtHitRate, fmtSpeed, fmtTokens } from "../format";
import { sourcePartialNote } from "@/lib/sourceRegistry";
import { Delta, Sparkline } from "./ui/data-viz";
import { Hint, HintText } from "./ui/hint";
import { cn } from "@/lib/utils";

type Kpi = {
  label: string;
  value: string;
  unit?: string;
  hint: string;
  warn?: boolean;
  onHintClick?: () => void;
  series: number[];
  /** 与上一等长周期的真实环比（无上期数据时为 null，不再用区间截半补零伪造涨跌） */
  deltaCur?: number | null;
  deltaPrev?: number | null;
  /** pct = 相对变化；pp = 百分点（命中率） */
  mode: "pct" | "pp";
  /** 涨跌颜色语义：up=涨为好，down=跌为好，none=中性 */
  good?: "up" | "down" | "none";
  /** 按可用宽度挑选的候选显示串（小数位从多到少）；有则用真实探针测量后取值 */
  candidates?: string[];
};

/**
 * 数值行的可用宽度 → 从候选中挑「放得下且小数位最多」的串。
 *
 * 性能约束（侧栏展开/收起有 200ms 宽度动画，逐帧触发 ResizeObserver）：
 * - 探针只创建一次并复用，不在每帧 append/remove DOM；
 * - 回调按 rAF 合并，同一帧内 RO + window.resize 只测一次；
 * - 卡片宽度未变（±1px）直接跳过，不做 getBoundingClientRect 强制同步布局；
 * - 只有选中的串变化才 setState，避免无谓重渲染。
 * 探针挂在视口外、与数值同字体同字号：不占位、不产生根滚动条。
 */
function useFittedValue(candidates: string[] | undefined, fallback: string) {
  const cardRef = useRef<HTMLDivElement>(null);
  const [value, setValue] = useState(fallback);
  // 用内容做依赖：父组件每 30 秒刷新会重建候选数组，引用不稳会导致重复挂载 RO。
  const listRef = useRef(candidates);
  listRef.current = candidates;
  const key = candidates?.join("\u0001") ?? "";

  useLayoutEffect(() => {
    const list = listRef.current;
    if (!list || list.length === 0) {
      setValue(fallback);
      return;
    }
    const card = cardRef.current;
    if (!card) return;

    const probe = document.createElement("span");
    probe.className = "text-[26px] leading-none font-semibold tracking-tight tabular-nums";
    probe.style.cssText =
      "position:fixed;left:-9999px;top:0;white-space:nowrap;visibility:hidden;pointer-events:none;";
    document.body.appendChild(probe);

    const shortest = list.reduce((a, b) => (b.length < a.length ? b : a), list[0]);
    let lastWidth = -1;
    let lastMeasureAt = 0;
    let throttleTimer = 0;
    let settleTimer = 0;

    const measure = () => {
      lastMeasureAt = Date.now();
      // 数值行左右各 px-4(16px)；unit（如 tok/s）与 gap 预留约 44px
      const available = Math.max(80, card.clientWidth - 32 - (card.dataset.hasUnit === "1" ? 44 : 0));
      if (Math.abs(available - lastWidth) < 1) return;
      lastWidth = available;
      let chosen = shortest;
      for (const c of list) {
        probe.textContent = c;
        if (probe.getBoundingClientRect().width <= available) {
          chosen = c;
          break;
        }
      }
      setValue((prev) => (prev === chosen ? prev : chosen));
    };

    /**
     * 侧栏展开是 200ms 宽度动画，ResizeObserver 逐帧触发。
     * 连续变化期间最多每 80ms 测一次；停止变化 120ms 后补一次最终测量，
     * 保证动画结束落在正确档位。用 setTimeout 而非 rAF：WebView2 失焦时
     * rAF 会被节流停摆，收尾补测必须可靠触发。
     */
    const schedule = () => {
      clearTimeout(settleTimer);
      settleTimer = window.setTimeout(measure, 120);
      const wait = Math.max(0, 80 - (Date.now() - lastMeasureAt));
      if (!throttleTimer) {
        throttleTimer = window.setTimeout(() => {
          throttleTimer = 0;
          measure();
        }, wait);
      }
    };

    measure();
    // 字体加载完成后再测一次：首屏跑在 webfont 应用之前，探针宽度偏小会误判。
    let cancelled = false;
    document.fonts?.ready.then(() => {
      if (cancelled) return;
      lastWidth = -1;
      measure();
    });
    const ro = new ResizeObserver(schedule);
    ro.observe(card);
    window.addEventListener("resize", schedule);
    return () => {
      cancelled = true;
      clearTimeout(throttleTimer);
      clearTimeout(settleTimer);
      ro.disconnect();
      window.removeEventListener("resize", schedule);
      probe.remove();
    };
  }, [key, fallback]);

  return { cardRef, value };
}

function KpiCard({ item }: { item: Kpi }) {
  const values = item.series.filter((v) => Number.isFinite(v));
  const hasRealDelta =
    item.deltaCur != null &&
    item.deltaPrev != null &&
    Number.isFinite(item.deltaCur) &&
    Number.isFinite(item.deltaPrev) &&
    (item.mode === "pp" ? item.deltaPrev > 0 : item.deltaPrev > 0);
  const { cardRef, value } = useFittedValue(item.candidates, item.value);
  const display = item.candidates ? value : item.value;

  return (
    <div
      ref={cardRef}
      data-has-unit={item.unit && display !== "-" ? "1" : undefined}
      className="group relative overflow-hidden rounded-panel bg-card px-4 pt-3 pb-2.5 shadow-panel transition-shadow hover:shadow-panel-hover"
    >
      <div className="flex items-start justify-between gap-2">
        <div className="text-[10.5px] font-medium tracking-[0.09em] text-muted-foreground uppercase">
          {item.label}
        </div>
        {hasRealDelta && (
          <Hint
            align="end"
            openDelay={180}
            className="w-[220px]"
            content={
              <HintText title="环比口径">
                对比上一等长周期（选择「今天」时对比昨日同时段）。
              </HintText>
            }
          >
            <span>
              <Delta
                current={item.deltaCur as number}
                previous={item.deltaPrev as number}
                mode={item.mode}
                good={item.good}
              />
            </span>
          </Hint>
        )}
      </div>

      <div className="mt-1.5 flex items-baseline gap-1">
        <span
          data-kpi-value={item.label}
          className="text-[26px] leading-none font-semibold tracking-tight tabular-nums"
        >
          {display}
        </span>
        {item.unit && display !== "-" && (
          <span className="text-[11px] font-medium text-muted-foreground">{item.unit}</span>
        )}
      </div>

      <div className="mt-3 flex items-end justify-between gap-3">
        {item.onHintClick ? (
          <button
            type="button"
            onClick={item.onHintClick}
            className={cn(
              "min-w-0 truncate text-left text-[11px] underline-offset-2 hover:underline",
              item.warn ? "font-medium text-warn" : "text-muted-foreground/85",
            )}
          >
            {item.hint}
          </button>
        ) : (
          <span
            className={cn(
              "min-w-0 truncate text-[11px]",
              item.warn ? "font-medium text-warn" : "text-muted-foreground/85",
            )}
          >
            {item.hint}
          </span>
        )}
        <Sparkline values={values} className="h-7 w-[88px] shrink-0 opacity-90" />
      </div>
    </div>
  );
}

export function SummaryCards({
  summary,
  previousSummary = null,
  trend = [],
  capabilities = [],
  source = "all",
  onOpenUnpriced,
}: {
  summary: Summary | null;
  previousSummary?: Summary | null;
  trend?: TrendPoint[];
  /** 聚合范围下不完整的指标（如 DSH 不提供 reasoning tokens） */
  capabilities?: string[];
  /** 当前数据源范围；用于把「仅 zcode」与「部分来源未提供」说清楚 */
  source?: SourceFilter;
  onOpenUnpriced?: () => void;
}) {
  const [more, setMore] = useState(false);
  // 费用候选按精度排好序（完整 2 位小数在前，缩写兜底在后），首个用作探针测量前的
  // 初始值；useLayoutEffect 在首次绘制前就会按真实宽度改写，不会先闪一下长串。
  // summary 变化时重算。
  const costCandidates = useMemo(
    () => (summary ? costSplitCandidates(summary.costUsd, summary.costCny) : ["$0.00"]),
    [summary?.costUsd, summary?.costCny],
  );
  const partialReasoning = capabilities.includes("reasoningTokens");
  const partialCacheWrite = capabilities.includes("cacheCreateTokens");
  const partialDecode = capabilities.includes("decodeSpeed");
  const agTiming = capabilities.includes("antigravityTiming");
  const hermesSessionLevel = capabilities.includes("hermesSessionLevel");
  const partialNote = sourcePartialNote(source);

  // 速率与命中率迷你趋势仅取非空活跃桶，避免空小时补 0 拉平折线
  const series = {
    tokens: trend.map((p) => p.inputTokens + p.outputTokens),
    cost: trend.map((p) => p.cost),
    hit: trend
      .filter((p) => p.inputTokens + p.cacheCreateTokens > 0)
      .map((p) => p.cacheReadTokens / (p.inputTokens + p.cacheCreateTokens)),
    decode: trend
      .filter((p) => p.decodeTokensPerSec != null && p.decodeTokensPerSec > 0)
      .map((p) => p.decodeTokensPerSec as number),
    cacheRead: trend.map((p) => p.cacheReadTokens),
    input: trend.map((p) => p.inputTokens),
    output: trend.map((p) => p.outputTokens),
    speed: trend
      .filter((p) => p.tokensPerSec != null && p.tokensPerSec > 0)
      .map((p) => p.tokensPerSec as number),
  };

  const prev = previousSummary && previousSummary.requests > 0 ? previousSummary : null;
  const curHit =
    summary && summary.inputTokens + summary.cacheCreateTokens > 0
      ? summary.cacheReadTokens / (summary.inputTokens + summary.cacheCreateTokens)
      : null;
  const prevHit =
    prev && prev.inputTokens + prev.cacheCreateTokens > 0
      ? prev.cacheReadTokens / (prev.inputTokens + prev.cacheCreateTokens)
      : null;

  const all: Kpi[] = summary
    ? [
        {
          label: "总 tokens",
          value: fmtTokens(summary.inputTokens + summary.outputTokens),
          hint: `缓存读 ${fmtTokens(summary.cacheReadTokens)}`,
          series: series.tokens,
          deltaCur: summary.inputTokens + summary.outputTokens,
          deltaPrev: prev ? prev.inputTokens + prev.outputTokens : null,
          mode: "pct",
        },
        {
          label: "估算费用",
          value: costCandidates[0] ?? "$0.00",
          candidates: costCandidates,
          hint:
            summary.unpricedModels.length > 0
              ? `${summary.unpricedModels.length} 个模型未配置单价 → 去配置`
              : "逐请求计价 · 含峰谷",
          warn: summary.unpricedModels.length > 0,
          onHintClick: summary.unpricedModels.length > 0 ? onOpenUnpriced : undefined,
          series: series.cost,
          deltaCur: summary.cost,
          deltaPrev: prev ? prev.cost : null,
          mode: "pct",
          good: "down",
        },
        {
          label: "缓存命中率",
          value: fmtHitRate(
            summary.cacheReadTokens,
            summary.inputTokens,
            summary.cacheCreateTokens,
          ),
          hint: "缓存读 ÷ 总 prompt（含缓存写）",
          series: series.hit,
          deltaCur: curHit,
          deltaPrev: prevHit,
          mode: "pp",
          good: "up",
        },
        {
          label: "解码速度",
          value: fmtSpeed(summary.decodeTokensPerSec),
          unit: "tok/s",
          hint: agTiming
            ? source === "antigravity"
              ? "输出 ÷ (LLM 耗时 − 首 token) · Antigravity 首 token 含思考阶段，解码速度口径与其他来源不同"
              : "输出 ÷ (LLM 耗时 − 首 token) · 含 Antigravity（首 token 含思考阶段，口径与 DSH/zcode 不同）"
            : partialDecode
              ? "输出 ÷ (LLM 耗时 − 首 token) · 仅含有流式时间戳的请求"
              : "输出 ÷ (LLM 耗时 − 首 token)",
          series: series.decode,
          deltaCur: summary.decodeTokensPerSec,
          deltaPrev: prev?.decodeTokensPerSec ?? null,
          mode: "pct",
          good: "up",
        },
        {
          label: "缓存读",
          value: fmtTokens(summary.cacheReadTokens),
          hint: `缓存写 ${fmtTokens(summary.cacheCreateTokens)}${partialCacheWrite ? partialNote : ""}`,
          series: series.cacheRead,
          deltaCur: summary.cacheReadTokens,
          deltaPrev: prev ? prev.cacheReadTokens : null,
          mode: "pct",
        },
        {
          label: "输入 tokens",
          value: fmtTokens(summary.inputTokens),
          hint: `含推理 ${fmtTokens(summary.reasoningTokens)}${partialReasoning ? partialNote : ""}`,
          series: series.input,
          deltaCur: summary.inputTokens,
          deltaPrev: prev ? prev.inputTokens : null,
          mode: "pct",
        },
        {
          label: "输出 tokens",
          value: fmtTokens(summary.outputTokens),
          hint: "含推理与工具调用",
          series: series.output,
          deltaCur: summary.outputTokens,
          deltaPrev: prev ? prev.outputTokens : null,
          mode: "pct",
        },
        {
          label: "总速度",
          value: fmtSpeed(summary.tokensPerSec),
          unit: "tok/s",
          hint:
            hermesSessionLevel && source === "hermes"
              ? "输出 ÷ LLM 耗时 · 仅统计实时落库会话"
              : "输出 ÷ LLM 耗时",
          series: series.speed,
          deltaCur: summary.tokensPerSec,
          deltaPrev: prev?.tokensPerSec ?? null,
          mode: "pct",
          good: "up",
        },
      ]
    : Array.from({ length: 8 }, () => ({
        label: "",
        value: "…",
        hint: "",
        series: [],
        mode: "pct" as const,
      }));

  const primary = all.slice(0, 4);
  const secondary = all.slice(4);

  return (
    <section className="space-y-3">
      <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
        {primary.map((c, i) => (
          <KpiCard key={i} item={c} />
        ))}
      </div>

      <div className="flex justify-center">
        <button
          className="inline-flex h-6 items-center gap-1 rounded-full px-2.5 text-[11px] font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          onClick={() => setMore((v) => !v)}
          aria-expanded={more}
        >
          {more ? "收起指标" : "更多指标"}
          <ChevronDown size={12} className={cn("transition-transform", more && "rotate-180")} />
        </button>
      </div>

      {more && (
        <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
          {secondary.map((c, i) => (
            <KpiCard key={i} item={c} />
          ))}
        </div>
      )}
    </section>
  );
}

