import { useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { cn } from "@/lib/utils";

export type SegmentedOption<T extends string | number> = {
  value: T;
  label: string;
  /** 可选富内容（如带微缩脉冲刻度或计数徽标）；未传时直接渲染 label */
  content?: ReactNode;
  /** 富内容宽度变化时触发滑块重测的稳定键 */
  measureKey?: string | number;
  title?: string;
};

/**
 * CDS 分段控件：1px 轨道内边距 + 999px 全圆角 + 滑动滑块。
 * 滑块位置按激活按钮实测（offsetLeft/offsetWidth），中文标签长度不等也不会错位；
 * ResizeObserver 与选项标签变更同步更新滑块宽度。
 */
export function Segmented<T extends string | number>({
  value,
  options,
  onChange,
  size = "default",
  disabled = false,
  className,
}: {
  value: T;
  options: readonly SegmentedOption<T>[];
  onChange: (value: T) => void;
  /** default = h-7 标准工具栏；sm = h-6 弹窗或展开行内紧凑分段 */
  size?: "default" | "sm";
  disabled?: boolean;
  className?: string;
}) {
  const trackRef = useRef<HTMLDivElement>(null);
  const [thumb, setThumb] = useState<{ left: number; width: number }>({ left: 1, width: 0 });
  const index = Math.max(0, options.findIndex((o) => o.value === value));
  const optionsKey = options.map((o) => `${o.value}:${o.label}:${o.measureKey ?? ""}`).join("|");

  useLayoutEffect(() => {
    const track = trackRef.current;
    if (!track) return;
    const update = () => {
      const btn = track.querySelectorAll<HTMLButtonElement>("button")[index];
      if (btn) setThumb({ left: btn.offsetLeft, width: btn.offsetWidth });
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(track);
    track.querySelectorAll<HTMLButtonElement>("button").forEach((b) => ro.observe(b));
    return () => ro.disconnect();
  }, [index, optionsKey]);

  return (
    <div
      ref={trackRef}
      role="tablist"
      className={cn(
        "relative inline-flex items-stretch rounded-full p-px",
        "bg-[var(--cds-segmented-track)]",
        size === "sm" ? "h-6" : "h-7",
        disabled && "pointer-events-none opacity-50",
        className,
      )}
    >
      <span
        aria-hidden
        className="absolute inset-y-px rounded-full bg-[var(--cds-segmented-thumb)]"
        style={{
          left: thumb.left,
          width: thumb.width,
          boxShadow:
            "inset 0 0 0 0.5px var(--cds-border), 0 1px 2px #0000000f, 0 2px 6px -1px #0000000d",
          // CDS 分段控件：滑块位移走 15 阶弹簧，宽度同步跟随，中文标签不等长也不抖
          transition:
            "left 240ms var(--cds-spring-press), width 240ms var(--cds-spring-press)",
        }}
      />
      {options.map((o) => {
        const active = o.value === value;
        return (
          <button
            key={String(o.value)}
            type="button"
            role="tab"
            disabled={disabled}
            aria-selected={active}
            title={o.title}
            className={cn(
              "relative z-10 inline-flex items-center whitespace-nowrap rounded-full font-medium transition-colors",
              size === "sm" ? "px-2 text-[10.5px]" : "px-2.5 text-[12px]",
              active ? "text-foreground" : "text-muted-foreground hover:text-foreground",
            )}
            onClick={() => onChange(o.value)}
          >
            {o.content ?? o.label}
          </button>
        );
      })}
    </div>
  );
}
