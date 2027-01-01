import { cn } from "@/lib/utils";

/**
 * 内联应用品牌图标（与 brand-mark.svg 几何一致）：
 * 底色随当前数据源动态主题（--accent-brand）平滑过渡，柱子保持高对比度三阶明度。
 */
export function BrandMark({
  className,
  dragRegion = false,
}: {
  className?: string;
  dragRegion?: boolean;
}) {
  return (
    <svg
      xmlns="http://www.w3.org/2000/svg"
      viewBox="0 0 1024 1024"
      aria-hidden
      data-tauri-drag-region={dragRegion ? "" : undefined}
      className={cn("shrink-0 transition-[color,fill] duration-[var(--cds-dur-base)]", className)}
    >
      <rect
        width="1024"
        height="1024"
        rx="228"
        style={{ fill: "var(--accent-brand)", transition: "fill var(--cds-dur-base) var(--cds-ease-out-expo)" }}
      />
      <g style={{ fill: "var(--accent-contrast)", transition: "fill var(--cds-dur-base) var(--cds-ease-out-expo)" }}>
        <path d="M 217 745 L 217 565 A 75 75 0 0 1 367 565 L 367 745 Z" opacity="0.58" />
        <path d="M 437 745 L 437 340 A 75 75 0 0 1 587 340 L 587 745 Z" />
        <path d="M 657 745 L 657 480 A 75 75 0 0 1 807 480 L 807 745 Z" opacity="0.78" />
      </g>
    </svg>
  );
}
