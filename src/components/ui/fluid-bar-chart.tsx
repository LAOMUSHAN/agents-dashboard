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
  type FluidChartLayout,
} from "@/lib/fluidBarRenderer";
import { useChartPalette } from "@/hooks/useChartPalette";
import { useResolvedTheme, useSourceTheme } from "@/theme";
import { cn } from "@/lib/utils";

export type { FluidBarHit, FluidBarItem, FluidChartLayout };

function clamp(n: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, n));
}

function readAccentBrandHex(): string {
  if (typeof document === "undefined") return "#df7b59";
  const v = getComputedStyle(document.documentElement).getPropertyValue("--accent-brand").trim();
  return v.startsWith("#") ? v : "#df7b59";
}

/**
 * 方向 A（磨砂玻璃 + 基线微倒影）静态流体柱图组件：
 * - 整图单张 `<canvas>` 离屏静态烘焙（数据/主题/尺寸变化时只画一次）；
 * - 零 `requestAnimationFrame` 循环、零单柱 CSS filter/SVG blur，静止态 GPU 占用近零；
 * - 悬停交互只切轻量 DOM 聚焦遮罩与浮卡，不触发任何 Canvas 重绘。
 */
export function FluidBarChart({
  items,
  height,
  ariaLabel,
  className,
  showYAxis = false,
  formatY,
  showCostLine = false,
  formatCost,
  gridLines = 3,
  reflection = true,
  reflectionHeight = 14,
  maxBarWidth = 44,
  minBarHeight = 6,
  xLabelStep,
  showXLabels = true,
  showPeakBadge = false,
  prefix = "fluid",
  pinnedKey,
  /** 开启后为每根柱子生成可聚焦语义按钮（供活跃时段键盘导航与钉选卡片使用） */
  interactiveButtons = false,
  markHeatCell = false,
  ariaLabelFor,
  onBarHover,
  onBarPin,
  onBarLeave,
  renderTooltip,
}: {
  items: FluidBarItem[];
  height: number;
  ariaLabel: string;
  className?: string;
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
  renderTooltip?: (hit: FluidBarHit) => ReactNode;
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

  // 数据变化时清除失效悬停下标
  useEffect(() => {
    setHoverIdx(null);
  }, [items]);

  // 静态单次烘焙：仅在数据/尺寸/主题/强调色变化时执行一次
  useLayoutEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || width <= 0) return;
    const next = renderFluidBarChart(canvas, items, {
      cssW: width,
      cssH: height,
      theme,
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
    });
    setLayout(next);
  }, [
    items,
    width,
    height,
    theme,
    sourceTheme,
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
  ]);

  const activeHit = hoverIdx != null && layout ? layout.hits[hoverIdx] ?? null : null;
  const pinnedHit =
    pinnedKey && layout ? layout.hits.find((h) => h.item.key === pinnedKey) ?? null : null;
  const focusHit = activeHit ?? pinnedHit;
  const dimBg = theme === "dark" ? "rgba(18,18,17,0.44)" : "rgba(255,255,255,0.48)";

  const onMouseMove = (e: ReactMouseEvent<HTMLDivElement>) => {
    if (interactiveButtons || !layout || layout.hits.length === 0) return;
    const rect = e.currentTarget.getBoundingClientRect();
    const mx = e.clientX - rect.left;
    // 找水平距离最近的柱子（容忍柱间距半宽，避免在缝隙间闪烁）
    let best: FluidBarHit | null = null;
    let bestDist = Infinity;
    for (const h of layout.hits) {
      const cx = h.x + h.w / 2;
      const dist = Math.abs(mx - cx);
      if (dist < bestDist) {
        bestDist = dist;
        best = h;
      }
    }
    const maxSnap =
      layout.hits.length > 1
        ? Math.max(best ? best.w : 12, (layout.hits[1].x - layout.hits[0].x) * 0.6)
        : Math.max(24, best ? best.w : 24);
    if (best && bestDist <= maxSnap && mx >= layout.padL - 4 && mx <= layout.cssW - layout.padR + 4) {
      setHoverIdx((prev) => (prev === best!.index ? prev : best!.index));
    } else {
      setHoverIdx(null);
    }
  };

  const onMouseLeave = () => {
    setHoverIdx(null);
    onBarLeave?.();
  };

  // 内置浮卡定位（供 TrendChart 直接使用）
  const tipNode = activeHit && renderTooltip ? renderTooltip(activeHit) : null;
  const tipLeft =
    activeHit && layout
      ? clamp(
          activeHit.x + activeHit.w + 12 + 236 <= layout.cssW
            ? activeHit.x + activeHit.w + 12
            : activeHit.x - 248,
          8,
          Math.max(8, layout.cssW - 244),
        )
      : 8;
  const tipTop =
    activeHit && layout
      ? clamp(activeHit.y - 12, 6, Math.max(6, layout.cssH - 160))
      : 6;

  return (
    <div
      ref={wrapRef}
      role="group"
      aria-label={ariaLabel}
      className={cn("relative w-full select-none", !interactiveButtons && "cursor-crosshair", className)}
      style={{ height }}
      onMouseMove={onMouseMove}
      onMouseLeave={onMouseLeave}
    >
      <canvas
        ref={canvasRef}
        data-fluid-canvas=""
        className="block h-full w-full"
        style={{ width: "100%", height }}
      />

      {/* 轻量 DOM 聚焦降噪层：悬停或钉选时压暗非目标区、微亮当前柱，零 Canvas 重绘 */}
      {focusHit && layout && (
        <div className="pointer-events-none absolute inset-0 overflow-hidden">
          {focusHit.x > layout.padL && (
            <div
              className="absolute"
              style={{
                left: layout.padL,
                top: layout.padT,
                width: Math.max(0, focusHit.x - layout.padL - 1),
                height: layout.plotH + (reflection ? reflectionHeight + 3 : 1),
                background: dimBg,
              }}
            />
          )}
          {focusHit.x + focusHit.w < layout.cssW - layout.padR && (
            <div
              className="absolute"
              style={{
                left: focusHit.x + focusHit.w + 1,
                top: layout.padT,
                width: Math.max(0, layout.cssW - layout.padR - (focusHit.x + focusHit.w + 1)),
                height: layout.plotH + (reflection ? reflectionHeight + 3 : 1),
                background: dimBg,
              }}
            />
          )}
          {focusHit.h > 0 && (
            <div
              className={cn(
                "absolute rounded-t-[5px]",
                pinnedKey && focusHit.item.key === pinnedKey
                  ? "ring-2 ring-clay/80"
                  : "ring-1 ring-white/45 dark:ring-white/35",
              )}
              style={{
                left: focusHit.x,
                top: focusHit.y,
                width: focusHit.w,
                height: focusHit.h,
              }}
            />
          )}
        </div>
      )}

      {/* 可聚焦/钉选透明按钮层（活跃时段用，保留键盘访问与 data-heat-cell 锚点） */}
      {interactiveButtons && layout && (
        <div className="absolute inset-0">
          {layout.hits.map((hit) => {
            const isPinned = pinnedKey === hit.item.key;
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
                  left: hit.x - 1,
                  top: hit.trackTop,
                  width: hit.w + 2,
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
                  className="pointer-events-none absolute left-[1px] block"
                  style={{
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

      {/* 内置悬停浮卡 */}
      {tipNode && (
        <div
          className="pointer-events-none absolute z-30"
          style={{ left: tipLeft, top: tipTop }}
        >
          {tipNode}
        </div>
      )}
    </div>
  );
}
