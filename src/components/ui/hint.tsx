import { cloneElement, useEffect, useRef, useState, type ReactElement, type ReactNode } from "react";
import type React from "react";
import { HoverCard as HoverCardPrimitive } from "radix-ui";
import { cn } from "@/lib/utils";

/** 悬停弹窗延迟统一两档：数据明细卡 160ms、纯文字说明 260ms */
export const HINT_DELAY_DATA = 160;
export const HINT_DELAY_TEXT = 260;

/**
 * 统一的小提示卡外观。
 *
 * 与活跃时段/下拉菜单共用圆角（rounded-panel = 10px）、popover 背景、细边框与阴影。
 * 纯文字短提示默认用轻毛玻璃；密集数据卡设 surface="opaque" 避免底层文字透出。
 */
export function HintCard({
  children,
  surface = "glass",
  className,
}: {
  children: ReactNode;
  surface?: "glass" | "opaque";
  className?: string;
}) {
  return (
    <div
      data-hint-card
      className={cn(
        "rounded-panel border border-border/70 p-3 text-popover-foreground shadow-popover",
        surface === "opaque" ? "bg-popover backdrop-blur-none" : "bg-popover/95 backdrop-blur-md",
        className,
      )}
    >
      {children}
    </div>
  );
}

/**
 * 全局最后指针位置：用于发现「内容在鼠标下方换了位置」的情况。
 * 列表刷新导致行重排时，触发元素从鼠标下移走却收不到 pointerleave，Radix 的悬停卡会一直挂着。
 */
let lastPointer: { x: number; y: number } | null = null;
let pointerTracking = false;
function ensurePointerTracking() {
  if (pointerTracking || typeof window === "undefined") return;
  pointerTracking = true;
  window.addEventListener(
    "pointermove",
    (e) => {
      lastPointer = { x: e.clientX, y: e.clientY };
    },
    { passive: true, capture: true },
  );
}

/**
 * 统一的 hover 提示。默认向下弹出，空间不足时由 Radix 自动翻转/避让。
 *
 * 用法：把唯一的触发元素作为 children（必须能接收 ref），标题/说明放进 content。
 * 触发元素上不要再写 title，避免原生 tooltip 和卡片同时出现。
 *
 * 打开期间每 250ms 用最后指针位置做一次命中检测：连续两次既不在触发元素也不在卡片上（如列表重排把行挤走）就关闭。
 */
export function Hint({
  content,
  children,
  side = "bottom",
  align = "start",
  openDelay = 260,
  closeDelay = 150,
  className,
}: {
  content: ReactNode;
  children: ReactElement;
  side?: "top" | "right" | "bottom" | "left";
  align?: "start" | "center" | "end";
  openDelay?: number;
  closeDelay?: number;
  /** 卡片宽度等，例如 "w-[280px]" */
  className?: string;
}) {
  return (
    <HintRoot openDelay={openDelay} closeDelay={closeDelay} side={side} align={align} className={className} content={content}>
      {children}
    </HintRoot>
  );
}

function HintRoot({
  content,
  children,
  side,
  align,
  openDelay,
  closeDelay,
  className,
}: {
  content: ReactNode;
  children: ReactElement;
  side: "top" | "right" | "bottom" | "left";
  align: "start" | "center" | "end";
  openDelay: number;
  closeDelay: number;
  className?: string;
}) {
  const [open, setOpen] = useState(false);
  const triggerRef = useRef<HTMLElement | null>(null);
  const contentRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    ensurePointerTracking();
  }, []);

  useEffect(() => {
    if (!open) return;
    let misses = 0;
    const id = window.setInterval(() => {
      const t = triggerRef.current;
      if (!t || !t.isConnected) {
        setOpen(false);
        return;
      }
      // 键盘聚焦打开的不干预
      if (t.contains(document.activeElement)) return;
      const p = lastPointer;
      if (!p) return;
      const el = document.elementFromPoint(p.x, p.y);
      const hit = !!el && (t.contains(el) || !!contentRef.current?.contains(el));
      misses = hit ? 0 : misses + 1;
      if (misses >= 2) setOpen(false);
    }, 250);
    return () => window.clearInterval(id);
  }, [open]);

  return (
    <HoverCardPrimitive.Root open={open} onOpenChange={setOpen} openDelay={openDelay} closeDelay={closeDelay}>
      <HoverCardPrimitive.Trigger asChild ref={triggerRef as React.RefObject<HTMLAnchorElement>}>
        {cloneElement(children, { "data-hint-ignore": "" } as Partial<unknown>)}
      </HoverCardPrimitive.Trigger>
      <HoverCardPrimitive.Portal>
        <HoverCardPrimitive.Content
          ref={contentRef}
          side={side}
          align={align}
          sideOffset={6}
          collisionPadding={12}
          className="z-[70] outline-none"
        >
          <div
            className="cds-tip-in"
            data-side={side}
            style={{
              transformOrigin:
                side === "top"
                  ? "bottom center"
                  : side === "left"
                    ? align === "start"
                      ? "top right"
                      : "right center"
                    : side === "right"
                      ? align === "start"
                        ? "top left"
                        : "left center"
                      : align === "end"
                        ? "top right"
                        : "top left",
            }}
          >
            <HintCard className={className}>{content}</HintCard>
          </div>
        </HoverCardPrimitive.Content>
      </HoverCardPrimitive.Portal>
    </HoverCardPrimitive.Root>
  );
}

/** 纯文字提示的统一排版：小标题 + 正文 */
export function HintText({ title, children }: { title?: string; children: ReactNode }) {
  return (
    <div>
      {title && (
        <div className="text-[10px] font-medium tracking-[0.04em] text-muted-foreground">{title}</div>
      )}
      <div className={cn("text-[11px] leading-relaxed text-popover-foreground", title && "mt-1")}>
        {children}
      </div>
    </div>
  );
}
