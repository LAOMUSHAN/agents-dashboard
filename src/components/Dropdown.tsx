import {
  useEffect,
  useRef,
  useState,
  type ComponentType,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
} from "react";
import { Check, ChevronDown } from "lucide-react";
import { cn } from "@/lib/utils";

export type DropdownOption<T extends string | number> = {
  value: T;
  label: string;
  icon?: ComponentType<{ size?: number | string }>;
  /** 选中后不收起菜单（如"自定义"需继续操作附加区域） */
  keepOpen?: boolean;
};

type DropdownProps<T extends string | number> = {
  value: T;
  options: DropdownOption<T>[];
  onChange: (value: T) => void;
  /** 触发器左侧图标，与选项内图标区分开 */
  icon?: ComponentType<{ size?: number | string }>;
  /** 附加区域：渲染在选项列表下方，点击不会收起菜单；函数形式可拿到 close 主动收起 */
  extra?: ReactNode | ((api: { close: () => void }) => ReactNode);
  /** 触发器外观：pill=顶栏胶囊；field=侧栏整宽字段；icon=侧栏收起态 32×32 图标按钮；compact=表格内紧凑选择 */
  variant?: "pill" | "field" | "icon" | "compact";
  /** 菜单展开方向：right 从触发器右侧飞出（侧栏底部） */
  menuPlacement?: "below" | "above" | "right";
  /** 禁用：触发器置灰且不响应点击/键盘（如「不计价」行不允许改币种） */
  disabled?: boolean;
  title?: string;
  className?: string;
};

/** 统一自定义下拉：替代原生 <select>，兼容顶栏胶囊、侧栏整宽字段、侧栏收起态图标飞出与表内紧凑选择 */
export function Dropdown<T extends string | number>({
  value,
  options,
  onChange,
  icon: LeadIcon,
  extra,
  variant = "pill",
  menuPlacement = "below",
  disabled = false,
  title,
  className,
}: DropdownProps<T>) {
  const [open, setOpen] = useState(false);
  const [highlight, setHighlight] = useState(-1);
  const rootRef = useRef<HTMLDivElement>(null);
  const selected = options.find((o) => o.value === value);
  const extraNode = !extra
    ? null
    : typeof extra === "function"
      ? extra({ close: () => setOpen(false) })
      : extra;

  useEffect(() => {
    if (!open) return;
    setHighlight(Math.max(0, options.findIndex((o) => o.value === value)));
    const onPointerDown = (e: PointerEvent) => {
      if (!rootRef.current?.contains(e.target as Node)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [open, options, value]);

  const onKeyDown = (e: ReactKeyboardEvent<HTMLButtonElement>) => {
    if (disabled) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      if (!open) {
        setOpen(true);
        return;
      }
      const step = e.key === "ArrowDown" ? 1 : -1;
      setHighlight((h) => ((h + step) % options.length + options.length) % options.length);
    } else if ((e.key === "Enter" || e.key === " ") && open && highlight >= 0) {
      e.preventDefault();
      onChange(options[highlight].value);
      if (!options[highlight].keepOpen) setOpen(false);
    }
  };

  return (
    <div className={cn("relative", className)} ref={rootRef}>
      <button
        type="button"
        className={cn(
          "inline-flex items-center font-medium text-muted-foreground transition-colors hover:text-foreground",
          variant === "field" &&
            "h-[30px] w-full gap-2 rounded-lg border border-border px-2.5 text-[12px] hover:border-[var(--cds-border-strong)]",
          variant === "pill" && "h-7 gap-1.5 rounded-lg px-2 text-[12px] hover:bg-accent",
          variant === "icon" &&
            "size-8 justify-center rounded-lg border border-border/70 bg-transparent hover:border-[var(--cds-border-strong)] hover:bg-[var(--cds-alpha-1)]",
          variant === "compact" &&
            "h-[26px] gap-1 rounded-md border border-border bg-background px-1.5 text-[11.5px] text-foreground hover:border-[var(--cds-border-strong)]",
          open && variant === "icon" && "border-accent-border bg-clay-soft text-foreground",
          disabled && "cursor-not-allowed opacity-40 hover:border-border hover:text-muted-foreground",
        )}
        title={variant === "icon" ? `${title ?? "选择"}：${selected?.label ?? ""}` : title}
        aria-label={variant === "icon" ? `${title ?? "选择"}（当前：${selected?.label ?? ""}）` : undefined}
        aria-haspopup="listbox"
        aria-expanded={open}
        disabled={disabled}
        onClick={(e) => {
          e.stopPropagation();
          if (disabled) return;
          setOpen((o) => !o);
        }}
        onKeyDown={onKeyDown}
      >
        {LeadIcon && <LeadIcon size={variant === "field" || variant === "icon" ? 14 : 13} />}
        {variant !== "icon" && (
          <span className={variant === "field" ? "min-w-0 flex-1 truncate text-left" : undefined}>
            {selected?.label}
          </span>
        )}
        {variant !== "icon" && (
          <ChevronDown
            size={variant === "compact" ? 11 : 13}
            className={cn("shrink-0 opacity-70 transition-transform", variant === "field" && "ml-auto")}
            style={{ transform: open ? "rotate(180deg)" : undefined }}
          />
        )}
      </button>
      {open && (
        <div
          onClick={(e) => e.stopPropagation()}
          className={cn(
            "app-scroll absolute z-50 max-h-[calc(100vh-56px)] overflow-y-auto rounded-panel bg-popover p-1 shadow-popover",
            variant === "compact" ? "min-w-20" : variant === "field" || variant === "icon" ? "min-w-44" : "min-w-36",
            menuPlacement === "above" && "cds-pop bottom-full mb-1 origin-bottom",
            menuPlacement === "below" && "cds-pop right-0 mt-1 origin-top",
            menuPlacement === "right" && "cds-pop-side bottom-0 left-full ml-2 origin-left",
          )}
        >
          <div role="listbox">
            {options.map((o, i) => (
              <button
                key={o.value}
                type="button"
                role="option"
                aria-selected={o.value === value}
                className={cn(
                  "flex w-full items-center gap-1.5 rounded-md px-2 py-1.5 text-left text-[12px] text-foreground transition-colors",
                  i === highlight && "bg-accent",
                  o.value === value && "font-medium text-accent-text",
                )}
                onPointerEnter={() => setHighlight(i)}
                onClick={() => {
                  onChange(o.value);
                  if (!o.keepOpen) setOpen(false);
                }}
              >
                {o.icon && <o.icon size={13} />}
                {o.label}
                {o.value === value && <Check size={13} className="ml-auto text-clay" />}
              </button>
            ))}
          </div>
          {extraNode && <div className="mt-1 border-t border-border pt-1">{extraNode}</div>}
        </div>
      )}
    </div>
  );
}
