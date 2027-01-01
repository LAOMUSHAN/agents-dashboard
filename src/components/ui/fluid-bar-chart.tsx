import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type FocusEvent as ReactFocusEvent,
  type MouseEvent as ReactMouseEvent,
  type ReactNode,
} from "react";
import {
  renderFluidBarChart,
  type FluidBarHit,
  type FluidBarItem,
  type FluidBarSegment,
  type FluidBarSegmentHit,
  type FluidChartLayout,
} from "@/lib/fluidBarRenderer";
import { useChartPalette } from "@/hooks/useChartPalette";
import { useResolvedTheme, useSourceTheme } from "@/theme";
import { cn } from "@/lib/utils";

export type { FluidBarHit, FluidBarItem, FluidBarSegment, FluidBarSegmentHit, FluidChartLayout };

export type FluidTooltipContext = {
  /** 堆叠模式下鼠标当前命中的具体分段 id；无命中或非堆叠模式为 null */
  activeSegmentId: string | null;
  /** 是否处于点击钉选态 */
  pinned: boolean;
  /** 解除钉选 */
  onClose: () => void;
};

function clamp(n: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, n));
}

function readAccentBrandHex(): string {
  if (typeof document === "undefined") return "#9e9b93";
  const v = getComputedStyle(document.documentElement).getPropertyValue("--accent-brand").trim();
  return v.startsWith("#") ? v : "#9e9b93";
}

/**
 * 统一静态磨砂玻璃柱图组件（支持 blended 来源柔焦融合 & stacked 清晰分段玻璃堆叠）：
 * - 整图单张 `<canvas>` 离屏静态烘焙（数据/主题/尺寸/图例高亮变化时画一次）；
 * - 零 `requestAnimationFrame` 循环、零单柱 CSS filter/SVG blur，静止态 GPU 占用近零；
 * - 悬停采用全总览统一的「温和局部聚焦」（轻列底色 + 当前柱微提亮，绝不压暗其他列），
 *   支持点击钉选详情卡与堆叠分段精准命中。
 */
export function FluidBarChart({
  items,
  height,
  ariaLabel,
  className,
  mode,
  showYAxis = false,
  formatY,
  showCostLine = false,
  formatCost,
  gridLines = 3,
  reflection = true,
  reflectionHeight = 10,
  maxBarWidth = 44,
  minBarHeight = 5,
  xLabelStep,
  showXLabels = true,
  showPeakBadge = false,
  prefix = "fluid",
  highlightSeriesId = null,
  padLeft,
  padRight,
  tooltipWidth = 244,
  pinnedKey,
  /** 开启后为每根柱子生成可聚焦语义按钮（供活跃时段键盘导航与钉选卡片使用） */
  interactiveButtons = false,
  markHeatCell = false,
  ariaLabelFor,
  onBarHover,
  onBarPin,
  onBarLeave,
  onPinnedRepeatClick,
  renderTooltip,
}: {
  items: FluidBarItem[];
  height: number;
  ariaLabel: string;
  className?: string;
  mode?: "blended" | "stacked";
  showYAxis?: boolean;
  formatY?: (v: number) => string;
  showCostLine?: boolean;
  formatCost?: (v: number) => string;
  gridLines?: number;
  reflection?: boolean;
  reflectionHeight?: number;
  maxBarWidth?: number;
  minBarHeight?: number;
  xLabelStep?: number;
  showXLabels?: boolean;
  showPeakBadge?: boolean;
  prefix?: string;
  /** 悬停图例时高亮对应系列（其余分段柔和退让） */
  highlightSeriesId?: string | null;
  padLeft?: number;
  padRight?: number;
  tooltipWidth?: number;
  pinnedKey?: string | null;
  interactiveButtons?: boolean;
  markHeatCell?: boolean;
  ariaLabelFor?: (item: FluidBarItem) => string;
  onBarHover?: (
    hit: FluidBarHit,
    e: ReactMouseEvent<HTMLElement> | ReactFocusEvent<HTMLElement>,
    anchor: Element | null,
  ) => void;
  onBarPin?: (hit: FluidBarHit, e: ReactMouseEvent<HTMLElement>, anchor: Element | null) => void;
  onBarLeave?: () => void;
  /** 已钉选同一柱（及同一分段）时再次点击触发，用于二次点击下钻跳转 */
  onPinnedRepeatClick?: (hit: FluidBarHit, activeSegmentId: string | null) => void;
  renderTooltip?: (hit: FluidBarHit, ctx: FluidTooltipContext) => ReactNode;
}) {
  const theme = useResolvedTheme();
  const sourceTheme = useSourceTheme();
  const palette = useChartPalette();
  const wrapRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const formatYRef = useRef(formatY);
  const formatCostRef = useRef(formatCost);
  formatYRef.current = formatY;
  formatCostRef.current = formatCost;
  const [width, setWidth] = useState(0);
  const [layout, setLayout] = useState<FluidChartLayout | null>(null);
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  const [hoverSegId, setHoverSegId] = useState<string | null>(null);
  const [internalPinned, setInternalPinned] = useState<{ key: string; segId: string | null } | null>(null);

  useEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    const measure = () => {
      const next = Math.round(el.getBoundingClientRect().width);
      if (next > 0) setWidth((prev) => (prev === next ? prev : next));
    };
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // 数据或分组模式变化时清除失效悬停下标与不再存在的钉选（含已消失的分段 id）
  useEffect(() => {
    setHoverIdx(null);
    setHoverSegId(null);
    setInternalPinned((prev) => {
      if (!prev) return null;
      const matched = items.find((it) => it.key === prev.key);
      if (!matched) return null;
      if (prev.segId && !matched.segments?.some((s) => s.id === prev.segId)) {
        return null;
      }
      return prev;
    });
  }, [items]);

  // 内置钉选：点图外或按 Esc 关闭
  useEffect(() => {
    if (!internalPinned) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (target && wrapRef.current?.contains(target)) return;
      setInternalPinned(null);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setInternalPinned(null);
    };
    document.addEventListener("pointerdown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [internalPinned]);

  // 静态单次烘焙：仅在数据/尺寸/主题/强调色/图例高亮变化时执行一次
  useLayoutEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || width <= 0) return;
    const next = renderFluidBarChart(canvas, items, {
      cssW: width,
      cssH: height,
      theme,
      mode,
      fallbackHex: readAccentBrandHex(),
      showYAxis,
      formatY: formatYRef.current,
      showCostLine,
      formatCost: formatCostRef.current,
      costStroke: palette.cost,
      gridLines,
      reflection,
      reflectionHeight,
      maxBarWidth,
      minBarHeight,
      xLabelStep,
      showXLabels,
      showPeakBadge,
      prefix,
      highlightSeriesId,
      padLeft,
      padRight,
    });
    setLayout(next);
  }, [
    items,
    width,
    height,
    theme,
    sourceTheme,
    mode,
    palette.cost,
    showYAxis,
    showCostLine,
    gridLines,
    reflection,
    reflectionHeight,
    maxBarWidth,
    minBarHeight,
    xLabelStep,
    showXLabels,
    showPeakBadge,
    prefix,
    highlightSeriesId,
    padLeft,
    padRight,
  ]);

  const effectivePinnedKey = pinnedKey !== undefined ? pinnedKey : internalPinned?.key ?? null;
  const activeHit = hoverIdx != null && layout ? layout.hits[hoverIdx] ?? null : null;
  const pinnedHit =
    effectivePinnedKey && layout
      ? layout.hits.find((h) => h.item.key === effectivePinnedKey) ?? null
      : null;

  // 浮卡显示优先级：若已内置钉选则稳稳展示钉选卡，否则展示悬停卡
  const tipHit = !interactiveButtons && internalPinned && pinnedHit ? pinnedHit : activeHit;
  const isTipPinned = Boolean(!interactiveButtons && internalPinned && pinnedHit && tipHit === pinnedHit);
  const tipSegId = isTipPinned ? internalPinned?.segId ?? null : hoverSegId;

  // 视觉聚焦：优先高亮悬停槽（让用户滑过其他柱子仍有轻反馈），离开后回落到钉选槽
  const focusHit = activeHit ?? pinnedHit;
  const focusIsPinned = Boolean(focusHit && effectivePinnedKey && focusHit.item.key === effectivePinnedKey);
  const focusSeg =
    focusHit?.segments && (focusHit === activeHit ? hoverSegId : isTipPinned ? internalPinned?.segId : null)
      ? focusHit.segments.find(
          (s) => s.id === (focusHit === activeHit ? hoverSegId : internalPinned?.segId),
        ) ?? null
      : null;

  const locateAt = (clientX: number, clientY: number): { index: number; segId: string | null } | null => {
    if (!layout || layout.hits.length === 0 || !wrapRef.current) return null;
    const rect = wrapRef.current.getBoundingClientRect();
    const mx = clientX - rect.left;
    const my = clientY - rect.top;
    const plotRight = layout.cssW - layout.padR;
    const plotBottom = layout.padT + layout.plotH + (reflection ? reflectionHeight + 6 : 6);
    if (mx < layout.padL || mx > plotRight || my < layout.padT - 8 || my > plotBottom) {
      return null;
    }
    const slotW = layout.plotW / layout.hits.length;
    const idx = clamp(Math.floor((mx - layout.padL) / slotW), 0, layout.hits.length - 1);
    const hit = layout.hits[idx];
    let segId: string | null = null;
    if (hit?.segments && hit.segments.length > 0 && my >= hit.y - 2 && my <= hit.y + hit.h + 2) {
      for (const s of hit.segments) {
        if (my >= s.y - 0.5 && my <= s.y + s.h + 0.5) {
          segId = s.id;
          break;
        }
      }
    }
    return { index: idx, segId };
  };

  const onMouseMove = (e: ReactMouseEvent<HTMLDivElement>) => {
    if (interactiveButtons) return;
    // 鼠标停在已钉选浮卡内部时不切走悬停槽
    if ((e.target as HTMLElement | null)?.closest("[data-fluid-tip]")) return;
    const found = locateAt(e.clientX, e.clientY);
    if (found) {
      setHoverIdx((prev) => (prev === found.index ? prev : found.index));
      setHoverSegId((prev) => (prev === found.segId ? prev : found.segId));
    } else {
      setHoverIdx(null);
      setHoverSegId(null);
    }
  };

  const onMouseLeave = () => {
    setHoverIdx(null);
    setHoverSegId(null);
    onBarLeave?.();
  };

  const onClick = (e: ReactMouseEvent<HTMLDivElement>) => {
    if (interactiveButtons || !renderTooltip || !layout) return;
    if ((e.target as HTMLElement | null)?.closest("[data-fluid-tip]")) return;
    const found = locateAt(e.clientX, e.clientY);
    if (!found) {
      setInternalPinned(null);
      return;
    }
    const hit = layout.hits[found.index];
    if (!hit) return;
    if (
      internalPinned &&
      internalPinned.key === hit.item.key &&
      internalPinned.segId === found.segId
    ) {
      if (onPinnedRepeatClick) {
        onPinnedRepeatClick(hit, found.segId);
      } else {
        setInternalPinned(null);
      }
      return;
    }
    setInternalPinned({ key: hit.item.key, segId: found.segId });
  };

  // 内置浮卡智能定位（左右自动翻转防裁切）
  const tipNode =
    tipHit && renderTooltip
      ? renderTooltip(tipHit, {
          activeSegmentId: tipSegId,
          pinned: isTipPinned,
          onClose: () => setInternalPinned(null),
        })
      : null;

  const tipLeft =
    tipHit && layout
      ? clamp(
          tipHit.x + tipHit.w + 12 + tooltipWidth <= layout.cssW - 6
            ? tipHit.x + tipHit.w + 12
            : tipHit.x - tooltipWidth - 12,
          8,
          Math.max(8, layout.cssW - tooltipWidth - 8),
        )
      : 8;
  const tipTop =
    tipHit && layout
      ? clamp(Math.min(tipHit.y - 6, layout.padT + layout.plotH * 0.35), 6, Math.max(6, layout.cssH - 180))
      : 6;

  // 温和列聚焦带宽度：随槽宽自适应，宽槽保持克制留白，密槽不窄于柱宽
  const laneStyle =
    focusHit && layout
      ? (() => {
          const laneW = Math.min(focusHit.slotW, Math.max(focusHit.w + 14, Math.min(focusHit.slotW - 4, 72)));
          const laneX = clamp(
            focusHit.x + focusHit.w / 2 - laneW / 2,
            layout.padL,
            layout.cssW - layout.padR - laneW,
          );
          return {
            left: laneX,
            top: layout.padT,
            width: Math.max(focusHit.w, laneW),
            height: layout.plotH,
          };
        })()
      : null;

  const hoverable = !interactiveButtons && Boolean(renderTooltip) && hoverIdx != null;

  return (
    <div
      ref={wrapRef}
      role="group"
      aria-label={ariaLabel}
      className={cn("relative w-full select-none", hoverable ? "cursor-pointer" : "cursor-default", className)}
      style={{ height }}
      onMouseMove={onMouseMove}
      onMouseLeave={onMouseLeave}
      onClick={onClick}
    >
      <canvas
        ref={canvasRef}
        data-fluid-canvas=""
        className="block h-full w-full"
        style={{ width: "100%", height }}
      />

      {/* 温和局部聚焦层（与活跃时段一致：绝不压暗其他列，仅轻亮目标槽位与当前柱/段） */}
      {focusHit && layout && laneStyle && (
        <div className="pointer-events-none absolute inset-0 overflow-hidden" data-fluid-focus="">
          <div
            className="absolute rounded-t-md bg-foreground/[0.04] transition-[left,width] duration-100 ease-out dark:bg-white/[0.045]"
            style={laneStyle}
          />
          {focusHit.h > 0 && (
            <div
              className={cn(
                "absolute rounded-t-[5px] bg-white/[0.08] transition-[box-shadow] duration-100 dark:bg-white/[0.07]",
                focusIsPinned
                  ? "ring-2 ring-clay/75"
                  : "ring-1 ring-foreground/20 dark:ring-white/30",
              )}
              style={{
                left: focusHit.x,
                top: focusHit.y,
                width: focusHit.w,
                height: focusHit.h,
              }}
            />
          )}
          {focusSeg && focusSeg.h >= 2 && (
            <div
              className="absolute rounded-[2px] bg-white/[0.12] ring-1 ring-white/75 dark:ring-white/65"
              style={{
                left: focusHit.x,
                top: focusSeg.y,
                width: focusHit.w,
                height: focusSeg.h,
              }}
            />
          )}
        </div>
      )}

      {/* 可聚焦/钉选透明按钮层（活跃时段用，保留键盘访问与 data-heat-cell 锚点） */}
      {interactiveButtons && layout && (
        <div className="absolute inset-0">
          {layout.hits.map((hit) => {
            const isPinned = effectivePinnedKey === hit.item.key;
            const anchorTop = hit.h > 0 ? hit.y : hit.trackTop + hit.trackH - 4;
            const anchorH = Math.max(4, hit.h);
            return (
              <button
                key={hit.item.key}
                type="button"
                data-heat-cell={markHeatCell ? "" : undefined}
                aria-label={ariaLabelFor ? ariaLabelFor(hit.item) : hit.item.label}
                aria-pressed={isPinned}
                className="absolute cursor-pointer bg-transparent outline-none focus-visible:z-10"
                style={{
                  left: hit.slotX,
                  top: hit.trackTop,
                  width: hit.slotW,
                  height: hit.trackH,
                }}
                onMouseEnter={(e) => {
                  setHoverIdx(hit.index);
                  onBarHover?.(hit, e, e.currentTarget.firstElementChild);
                }}
                onMouseLeave={() => {
                  setHoverIdx(null);
                  onBarLeave?.();
                }}
                onFocus={(e) => {
                  setHoverIdx(hit.index);
                  onBarHover?.(hit, e, e.currentTarget.firstElementChild);
                }}
                onBlur={() => {
                  setHoverIdx(null);
                  onBarLeave?.();
                }}
                onClick={(e) => onBarPin?.(hit, e, e.currentTarget.firstElementChild)}
              >
                {/* 供 TipLayer 精准锚定在柱顶的隐形定位块 */}
                <span
                  aria-hidden
                  className="pointer-events-none absolute block"
                  style={{
                    left: hit.x - hit.slotX,
                    top: anchorTop - hit.trackTop,
                    width: hit.w,
                    height: anchorH,
                  }}
                />
              </button>
            );
          })}
        </div>
      )}

      {/* 内置悬停 / 钉选浮卡 */}
      {tipNode && (
        <div
          data-fluid-tip=""
          className={cn("absolute z-30", isTipPinned ? "pointer-events-auto" : "pointer-events-none")}
          style={{ left: tipLeft, top: tipTop }}
        >
          <div className="cds-tip-in" data-side="bottom">{tipNode}</div>
        </div>
      )}
    </div>
  );
}
