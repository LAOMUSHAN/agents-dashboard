import type { ReactNode } from "react";
import { Search, X } from "lucide-react";
import { cn } from "@/lib/utils";

/**
 * 全站统一面板工具栏搜索框：
 * 与同行 <Segmented> 对齐高度（h-7 = 28px）、全圆角胶囊（rounded-full）与暖色轨道表面，
 * 聚焦时抬升为滑块高亮底色，避免跨页面手写输入框导致圆角/字号/内边距分裂。
 */
export function SearchInput({
  value,
  onChange,
  placeholder,
  clearLabel = "清空搜索",
  className,
}: {
  value: string;
  onChange: (value: string) => void;
  placeholder: string;
  clearLabel?: string;
  className?: string;
}) {
  return (
    <div className={cn("relative inline-flex items-center", className)}>
      <Search
        size={12}
        className="pointer-events-none absolute left-2.5 text-muted-foreground"
        aria-hidden
      />
      <input
        type="text"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        placeholder={placeholder}
        className={cn(
          "h-7 w-full rounded-full border border-border/70 bg-[var(--cds-segmented-track)] pl-7 pr-6",
          "text-[12px] text-foreground placeholder:text-muted-foreground/70",
          "transition-colors hover:border-[var(--cds-border-strong)]",
          "focus:border-[var(--cds-border-strong)] focus:bg-[var(--cds-segmented-thumb)] focus:outline-none",
        )}
      />
      {value && (
        <button
          type="button"
          onClick={() => onChange("")}
          className="absolute right-1.5 inline-flex size-4 items-center justify-center rounded-full text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          aria-label={clearLabel}
        >
          <X size={11} />
        </button>
      )}
    </div>
  );
}

export type FilterToggleTone = "default" | "warn" | "danger";

/**
 * 全站统一工具栏单项过滤开关（如「仅看异常」「仅看未定价」）：
 * 与 <Segmented> / <SearchInput> 保持同高（h-7）同圆角（rounded-full）。
 */
export function FilterToggle({
  active,
  onClick,
  tone = "default",
  title,
  className,
  children,
}: {
  active: boolean;
  onClick: () => void;
  tone?: FilterToggleTone;
  title?: string;
  className?: string;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      aria-pressed={active}
      title={title}
      onClick={onClick}
      className={cn(
        "inline-flex h-7 items-center gap-1 rounded-full border px-2.5 text-[12px] font-medium whitespace-nowrap transition-colors",
        !active &&
          "border-transparent bg-[var(--cds-segmented-track)] text-muted-foreground hover:border-border/70 hover:text-foreground",
        active &&
          tone === "default" &&
          "border-border bg-[var(--cds-segmented-thumb)] text-foreground shadow-[0_1px_2px_#0000000f]",
        active && tone === "warn" && "border-warn/40 bg-warn/14 text-warn",
        active && tone === "danger" && "border-danger/40 bg-danger/14 text-danger",
        className,
      )}
    >
      {children}
    </button>
  );
}
