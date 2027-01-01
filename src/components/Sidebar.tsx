import { useEffect, useLayoutEffect, useRef, useState, type KeyboardEvent } from "react";
import {
  Check,
  ChevronDown,
  ChevronRight,
  ListFilter,
  PanelLeftClose,
  PanelLeftOpen,
  type LucideIcon,
} from "lucide-react";
import type { DataScope, SourceFilter, SourceStatus } from "../../shared/types";
import { toggleMaximize } from "@/lib/window";
import { cn } from "@/lib/utils";
import { fmtTokens } from "@/format";
import { sourceMeta } from "@/lib/sourceRegistry";
import { BrandMark } from "./BrandMark";
import { DateRangePicker, useRange } from "./DateRangePicker";
import { SourceDot } from "./SourceBadge";
import { Segmented } from "./ui/segmented";

export type SidebarItem = {
  value: string;
  label: string;
  icon: LucideIcon;
  metric?: string | null;
  metricAccent?: boolean;
  alert?: boolean;
  alertHint?: string;
};

export type SidebarGroup = {
  id: string;
  label: string;
  items: SidebarItem[];
};

export type SidebarStatus = {
  scopeLabel: string;
  sources: SourceStatus[];
  refreshSec: number;
  updatedAt?: number;
  busy?: boolean;
};

const CLOCK = new Intl.DateTimeFormat("zh-CN", {
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hour12: false,
});

const CLOCK_SHORT = new Intl.DateTimeFormat("zh-CN", {
  hour: "2-digit",
  minute: "2-digit",
  hour12: false,
});

const DATE_SHORT = new Intl.DateTimeFormat("zh-CN", {
  month: "2-digit",
  day: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
  hour12: false,
});

function isToday(ms: number): boolean {
  const a = new Date(ms);
  const b = new Date();
  return (
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate()
  );
}

const NAV_COLLAPSE_KEY = "navCollapsed";
/** 自动收起阈值低于默认窗宽 1112px，避免启动微调窗口误锁收起态 */
const AUTO_COLLAPSE_WIDTH = 1020;

/** 全局数据范围（与「数据源」筛选正交）：全部 / 只看 benchmark / 只看原生调用 */
const DATA_SCOPE_OPTIONS: readonly { value: DataScope; label: string; title: string }[] = [
  { value: "all", label: "全部", title: "全部数据" },
  { value: "benchmark", label: "Benchmark", title: "只看 benchmark" },
  { value: "native", label: "原生", title: "只看原生调用" },
];

const DATA_SCOPE_MENU_ROWS: readonly { value: DataScope; label: string; hint: string }[] = [
  { value: "all", label: "全部数据", hint: "日常 + benchmark 合并展示" },
  { value: "benchmark", label: "只看 benchmark", hint: "只统计 AI Bench 隔离评测调用" },
  { value: "native", label: "只看原生调用", hint: "只统计日常原生调用（排除 benchmark）" },
];

const DATA_SCOPE_LABEL: Record<DataScope, string> = {
  all: "全部数据",
  benchmark: "只看 benchmark",
  native: "只看原生调用",
};

function getInitialCollapsed(): boolean {
  return localStorage.getItem(NAV_COLLAPSE_KEY) === "1";
}

type ScopeRow = {
  id: SourceFilter;
  label: string;
  meta: string;
  tokens: number;
  warn?: boolean;
  live?: boolean;
};

function ScopeList({
  rows,
  scope,
  onPick,
  collapsible = false,
}: {
  rows: ScopeRow[];
  scope: SourceFilter;
  onPick: (id: SourceFilter) => void;
  collapsible?: boolean;
}) {
  const [showIdle, setShowIdle] = useState(false);

  const activeRows = collapsible
    ? rows.filter((r) => r.id === "all" || r.tokens > 0 || r.live || scope === r.id || r.warn)
    : rows;
  const idleRows = collapsible
    ? rows.filter((r) => r.id !== "all" && r.tokens <= 0 && !r.live && scope !== r.id && !r.warn)
    : [];

  const renderRow = (row: ScopeRow) => {
    const on = scope === row.id;
    return (
      <button
        key={row.id}
        type="button"
        aria-pressed={on}
        onClick={() => onPick(row.id)}
        className={cn(
          "flex h-[27px] w-full items-center gap-2 rounded-md px-2 text-left text-[12px] transition-colors",
          on
            ? "bg-clay-soft/80 font-medium text-foreground"
            : "text-muted-foreground hover:bg-[var(--cds-alpha-1)] hover:text-foreground",
        )}
      >
        <SourceDot
          source={row.id}
          active={on || Boolean(row.live)}
          breathing={Boolean(row.live)}
          warn={row.warn}
          showTitle={false}
        />
        <span className="min-w-0 truncate">{row.label}</span>
        {row.meta && (
          <span
            className={cn(
              "ml-auto shrink-0 font-mono text-[9.5px] tabular-nums",
              on ? "text-foreground/75" : "text-muted-foreground/60",
            )}
          >
            {row.meta}
          </span>
        )}
      </button>
    );
  };

  return (
    <div className="space-y-0.5">
      {activeRows.map(renderRow)}
      {idleRows.length > 0 && (
        <>
          <button
            type="button"
            onClick={() => setShowIdle((v) => !v)}
            className="flex h-[24px] w-full items-center gap-1.5 rounded-md px-2 text-left text-[10.5px] text-muted-foreground/70 transition-colors hover:bg-[var(--cds-alpha-1)] hover:text-muted-foreground"
          >
            {showIdle ? <ChevronDown size={11} /> : <ChevronRight size={11} />}
            <span className="truncate">
              {showIdle ? "收起无用量来源" : `其余 ${idleRows.length} 个无用量来源`}
            </span>
          </button>
          {showIdle && idleRows.map(renderRow)}
        </>
      )}
    </div>
  );
}

export function Sidebar({
  groups,
  active,
  onSelect,
  version,
  status,
  scope,
  onScopeChange,
  dataScope,
  onDataScopeChange,
  range,
  sourceTokens,
  liveSources,
  collapsedPref,
  onCollapsedPersist,
}: {
  groups: SidebarGroup[];
  active: string;
  onSelect: (value: string) => void;
  version: string;
  status: SidebarStatus;
  scope: SourceFilter;
  onScopeChange: (value: SourceFilter) => void;
  /** 全局数据范围：全部 / 只看 benchmark / 只看原生调用 */
  dataScope: DataScope;
  onDataScopeChange: (value: DataScope) => void;
  range: ReturnType<typeof useRange>;
  sourceTokens: Record<string, number> | null;
  liveSources?: Set<string>;
  collapsedPref?: boolean;
  onCollapsedPersist?: (collapsed: boolean) => void;
}) {
  const navRef = useRef<HTMLElement>(null);
  const scopeFlyoutRef = useRef<HTMLDivElement>(null);
  const dataScopeFlyoutRef = useRef<HTMLDivElement>(null);
  const [collapsed, setCollapsed] = useState<boolean>(getInitialCollapsed);
  const userPrefRef = useRef<boolean>(getInitialCollapsed());
  const [scopeMenuOpen, setScopeMenuOpen] = useState(false);
  const [dataScopeMenuOpen, setDataScopeMenuOpen] = useState(false);
  const [barTop, setBarTop] = useState<number | null>(null);
  const [barReady, setBarReady] = useState(false);

  // 从 ui-prefs.json 同步收起偏好
  useEffect(() => {
    if (typeof collapsedPref === "boolean") {
      userPrefRef.current = collapsedPref;
      setCollapsed(window.innerWidth < AUTO_COLLAPSE_WIDTH ? true : collapsedPref);
      localStorage.setItem(NAV_COLLAPSE_KEY, collapsedPref ? "1" : "0");
    }
  }, [collapsedPref]);

  const toggleCollapsed = () => {
    setScopeMenuOpen(false);
    setDataScopeMenuOpen(false);
    setCollapsed((c) => {
      const next = !c;
      userPrefRef.current = next;
      localStorage.setItem(NAV_COLLAPSE_KEY, next ? "1" : "0");
      onCollapsedPersist?.(next);
      return next;
    });
  };

  // 窗口拖窄到 < 1020px 临时自动收起，拖宽回 >= 1020px 时恢复用户偏好（绝不覆盖持久偏好）
  useEffect(() => {
    let wasNarrow = window.innerWidth < AUTO_COLLAPSE_WIDTH;
    const onResize = () => {
      const narrow = window.innerWidth < AUTO_COLLAPSE_WIDTH;
      if (narrow && !wasNarrow) {
        setCollapsed(true);
      } else if (!narrow && wasNarrow) {
        setCollapsed(userPrefRef.current);
      }
      wasNarrow = narrow;
    };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);

  // 收起态飞出菜单（数据源 / 数据范围）：点击外部或按 ESC 关闭
  useEffect(() => {
    if (!scopeMenuOpen && !dataScopeMenuOpen) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as Node;
      if (scopeMenuOpen && !scopeFlyoutRef.current?.contains(target)) {
        setScopeMenuOpen(false);
      }
      if (dataScopeMenuOpen && !dataScopeFlyoutRef.current?.contains(target)) {
        setDataScopeMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent | globalThis.KeyboardEvent) => {
      if (e.key === "Escape") {
        setScopeMenuOpen(false);
        setDataScopeMenuOpen(false);
      }
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [scopeMenuOpen, dataScopeMenuOpen]);

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    const keys = ["ArrowDown", "ArrowUp", "Home", "End"];
    if (!keys.includes(event.key)) return;
    const nodes = Array.from(
      navRef.current?.querySelectorAll<HTMLButtonElement>('[role="tab"]') ?? [],
    );
    if (nodes.length === 0) return;
    event.preventDefault();
    const current = nodes.indexOf(document.activeElement as HTMLButtonElement);
    const last = nodes.length - 1;
    const next =
      event.key === "Home"
        ? 0
        : event.key === "End"
          ? last
          : event.key === "ArrowDown"
            ? current >= last
              ? 0
              : current + 1
            : current <= 0
              ? last
              : current - 1;
    nodes[next]?.focus();
  };

  useLayoutEffect(() => {
    const nav = navRef.current;
    if (!nav) return;
    const measure = () => {
      const selected = nav.querySelector<HTMLButtonElement>('[role="tab"][aria-selected="true"]');
      if (!selected) {
        setBarTop(null);
        return;
      }
      const navRect = nav.getBoundingClientRect();
      const itemRect = selected.getBoundingClientRect();
      const top = itemRect.top - navRect.top + nav.scrollTop + (itemRect.height - 18) / 2;
      setBarTop(top);
    };
    measure();
    const settle = window.setTimeout(measure, 220);
    return () => clearTimeout(settle);
  }, [active, collapsed]);

  useLayoutEffect(() => {
    if (barTop == null || barReady) return;
    const frame = requestAnimationFrame(() => setBarReady(true));
    return () => cancelAnimationFrame(frame);
  }, [barTop, barReady]);

  const missing = status.sources.filter((s) => !s.available);
  const sourceLine =
    status.sources.length === 0
      ? "读取数据源…"
      : status.sources
          .map((s) => {
            if (!s.available) return `${s.label} 不可用`;
            if (sourceMeta(s.id)?.indexed) {
              if (!s.indexedAt) return `${s.label} 就绪`;
              const stamp = isToday(s.indexedAt)
                ? CLOCK_SHORT.format(s.indexedAt)
                : DATE_SHORT.format(s.indexedAt);
              return `${s.label} 索引 ${stamp}`;
            }
            return `${s.label} 实时`;
          })
          .join(" · ");
  const dotTone = status.busy
    ? "bg-clay dot-live"
    : missing.length > 0
      ? "bg-warn"
      : status.sources.length === 0
        ? "bg-muted-foreground/50"
        : "bg-success";
  const clockLine = [
    `每 ${status.refreshSec} 秒刷新`,
    status.updatedAt ? CLOCK.format(status.updatedAt) : null,
  ]
    .filter(Boolean)
    .join(" · ");
  const statusTitle = `${dataScope === "all" ? "" : `${DATA_SCOPE_LABEL[dataScope]} · `}${status.scopeLabel}\n${sourceLine}\nv${version} · ${clockLine}`;

  const totalTokens = sourceTokens
    ? Object.values(sourceTokens).reduce((sum, n) => sum + n, 0)
    : null;
  const scopeRows: ScopeRow[] = [
    {
      id: "all",
      label: "全部",
      meta: totalTokens == null ? "" : fmtTokens(totalTokens),
      tokens: totalTokens ?? 1,
    },
    ...status.sources.map((s) => ({
      id: s.id as SourceFilter,
      label: s.label,
      meta: sourceTokens ? fmtTokens(sourceTokens[s.id] ?? 0) : "",
      tokens: sourceTokens ? (sourceTokens[s.id] ?? 0) : 1,
      warn: !s.available,
      live: liveSources?.has(s.id) ?? false,
    })),
  ];

  return (
    <aside
      data-collapsed={collapsed ? "true" : "false"}
      className={cn(
        "relative flex shrink-0 flex-col bg-background",
        "transition-[width] duration-[var(--cds-dur-base)] ease-[var(--cds-ease-out-expo)]",
        collapsed ? "w-14" : "w-[200px]",
      )}
    >
      <span
        aria-hidden
        className="sidebar-divider pointer-events-none absolute bottom-0 right-0 top-11 w-px"
      />

      {/* 身份区：44px，与顶栏齐平 */}
      <div
        data-tauri-drag-region
        onDoubleClick={toggleMaximize}
        className={cn(
          "relative z-10 flex h-11 shrink-0 items-center",
          collapsed ? "justify-center" : "gap-1.5 pl-4 pr-2",
        )}
      >
        {collapsed ? (
          <button
            type="button"
            onClick={toggleCollapsed}
            onDoubleClick={(event) => event.stopPropagation()}
            title="展开侧栏"
            aria-label="展开侧栏"
            className="group/toggle relative flex size-8 items-center justify-center rounded-lg transition-colors hover:bg-[var(--cds-alpha-1)]"
          >
            <BrandMark className="size-[18px] transition-opacity duration-150 group-hover/toggle:opacity-0" />
            <PanelLeftOpen
              size={15}
              strokeWidth={1.75}
              className="absolute text-muted-foreground opacity-0 transition-opacity duration-150 group-hover/toggle:opacity-100"
            />
          </button>
        ) : (
          <>
            <BrandMark dragRegion className="size-[18px]" />
            <span
              data-tauri-drag-region
              className="min-w-0 flex-1 truncate text-[12.5px] font-semibold tracking-[-0.01em] text-foreground"
            >
              Agents Dashboard
            </span>
            <button
              type="button"
              onClick={toggleCollapsed}
              onDoubleClick={(event) => event.stopPropagation()}
              title="收起侧栏"
              aria-label="收起侧栏"
              className="flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground/70 transition-colors hover:bg-[var(--cds-alpha-1)] hover:text-foreground"
            >
              <PanelLeftClose size={15} strokeWidth={1.75} />
            </button>
          </>
        )}
      </div>

      {/* 分组导航 */}
      <nav
        ref={navRef}
        data-collapsed={collapsed ? "true" : "false"}
        role="tablist"
        aria-orientation="vertical"
        aria-label="主导航"
        onKeyDown={onKeyDown}
        className="app-nav app-scroll cds-scroll-fade relative min-h-0 flex-1 overflow-y-auto pb-3 pt-1.5"
      >
        <span
          aria-hidden
          className="nav-bar"
          style={{
            transform: `translateY(${barTop ?? 0}px)`,
            opacity: barTop == null ? 0 : 1,
            ...(barReady ? {} : { transition: "none" }),
          }}
        />

        {groups.map((group, gi) => (
          <div key={group.id} className={gi === 0 ? undefined : collapsed ? "mt-1" : "mt-3"}>
            {collapsed ? (
              gi > 0 && <div className="mx-auto mb-1.5 h-px w-5 bg-border/70" aria-hidden />
            ) : (
              <div className="flex items-center gap-2 px-1 pb-1.5 pt-1.5 text-[10.5px] font-medium tracking-[0.06em] text-muted-foreground">
                <span>{group.label}</span>
                <span className="nav-rule" aria-hidden />
              </div>
            )}
            <div className={cn("space-y-0.5", collapsed && "flex flex-col items-center")}>
              {group.items.map((item) => {
                const selected = active === item.value;
                return (
                  <button
                    key={item.value}
                    role="tab"
                    type="button"
                    aria-selected={selected}
                    tabIndex={selected ? 0 : -1}
                    title={
                      collapsed
                        ? [item.label, item.metric, item.alert ? item.alertHint : null]
                            .filter(Boolean)
                            .join(" · ")
                        : undefined
                    }
                    aria-label={collapsed ? item.label : undefined}
                    onClick={() => onSelect(item.value)}
                    className={cn(
                      "group/item relative z-10 flex items-center overflow-hidden rounded-lg text-left text-[12.5px]",
                      "transition-[background-color,color,height] duration-150 active:scale-[0.99]",
                      collapsed
                        ? "h-[var(--nav-item-h)] w-[var(--nav-item-h)] justify-center px-0"
                        : "h-[var(--nav-item-h)] w-full gap-2 px-2",
                      selected
                        ? "bg-[var(--cds-nav-pill)] font-medium text-foreground"
                        : "text-muted-foreground hover:bg-[var(--cds-nav-pill-hover)] hover:text-foreground",
                    )}
                  >
                    <item.icon
                      size={16}
                      strokeWidth={1.75}
                      className={cn(
                        "shrink-0 transition-[color,transform] duration-200",
                        selected
                          ? "scale-[1.04] text-clay"
                          : "text-muted-foreground/80 group-hover/item:text-foreground",
                      )}
                    />
                    <span className="nav-label min-w-0 flex-1 truncate">{item.label}</span>
                    {!collapsed && item.metric && (
                      <span
                        className={cn(
                          "ml-auto shrink-0 font-mono text-[9.5px] tabular-nums transition-colors",
                          item.metricAccent
                            ? "font-medium text-accent-text"
                            : selected
                              ? "text-muted-foreground"
                              : "text-muted-foreground/55",
                        )}
                      >
                        {item.metric}
                      </span>
                    )}
                    {item.alert && !collapsed && (
                      <span
                        title={item.alertHint}
                        aria-label={item.alertHint}
                        className="ml-1 flex size-3.5 shrink-0 items-center justify-center"
                      >
                        <span className="size-1.5 rounded-full bg-danger/80" aria-hidden />
                      </span>
                    )}
                    {item.alert && collapsed && (
                      <span
                        className="absolute right-1 top-1 size-1.5 rounded-full bg-danger ring-2 ring-background"
                        aria-hidden
                      />
                    )}
                  </button>
                );
              })}
            </div>
          </div>
        ))}
      </nav>

      {/* 底部范围与运行状态：展开态竖排；收起态提供向右飞出的数据源与时间范围双图标入口 */}
      <div className={cn("shrink-0", collapsed ? "flex flex-col items-center gap-1.5 px-3 pb-2.5 pt-1" : "px-2 pb-2")}>
        {collapsed ? (
          <>
            <div className="mx-auto mb-0.5 h-px w-5 bg-border/70" aria-hidden />
            <div ref={dataScopeFlyoutRef} className="relative">
              <button
                type="button"
                data-collapsed-datascope-trigger
                aria-label={`切换数据范围（当前：${DATA_SCOPE_LABEL[dataScope]}）`}
                aria-haspopup="menu"
                aria-expanded={dataScopeMenuOpen}
                title={`数据范围：${DATA_SCOPE_LABEL[dataScope]}（点击切换）`}
                onClick={() => {
                  setScopeMenuOpen(false);
                  setDataScopeMenuOpen((o) => !o);
                }}
                className={cn(
                  "relative flex size-8 items-center justify-center rounded-lg border transition-colors",
                  dataScopeMenuOpen
                    ? "border-accent-border bg-clay-soft text-foreground"
                    : dataScope !== "all"
                      ? "border-accent-border/70 bg-clay-soft/60 text-clay hover:bg-clay-soft"
                      : "border-border/70 bg-transparent text-muted-foreground hover:border-[var(--cds-border-strong)] hover:bg-[var(--cds-alpha-1)]",
                )}
              >
                <ListFilter size={15} strokeWidth={1.75} />
                {dataScope !== "all" && (
                  <span
                    className="absolute right-1 top-1 size-1.5 rounded-full bg-clay ring-2 ring-background"
                    aria-hidden
                  />
                )}
              </button>
              {dataScopeMenuOpen && (
                <div
                  role="menu"
                  data-collapsed-datascope-menu
                  className="cds-pop-side absolute bottom-0 left-full z-50 ml-2 w-[196px] rounded-panel bg-popover p-2 shadow-popover"
                >
                  <div className="px-2 pb-1.5 text-[10px] font-medium tracking-[0.06em] text-muted-foreground">
                    数据范围
                  </div>
                  <div className="space-y-0.5">
                    {DATA_SCOPE_MENU_ROWS.map((row) => {
                      const on = dataScope === row.value;
                      return (
                        <button
                          key={row.value}
                          type="button"
                          role="menuitemradio"
                          aria-checked={on}
                          title={row.hint}
                          onClick={() => {
                            onDataScopeChange(row.value);
                            setDataScopeMenuOpen(false);
                          }}
                          className={cn(
                            "flex h-[27px] w-full items-center gap-2 rounded-md px-2 text-left text-[12px] transition-colors",
                            on
                              ? "bg-clay-soft/80 font-medium text-foreground"
                              : "text-muted-foreground hover:bg-[var(--cds-alpha-1)] hover:text-foreground",
                          )}
                        >
                          <span className="min-w-0 flex-1 truncate">{row.label}</span>
                          {on && <Check size={12} className="shrink-0 text-clay" />}
                        </button>
                      );
                    })}
                  </div>
                </div>
              )}
            </div>

            <div ref={scopeFlyoutRef} className="relative">
              <button
                type="button"
                data-collapsed-scope-trigger
                aria-label={`切换数据源（当前：${status.scopeLabel}）`}
                aria-haspopup="menu"
                aria-expanded={scopeMenuOpen}
                title={`数据源：${status.scopeLabel}（点击切换）`}
                onClick={() => {
                  setDataScopeMenuOpen(false);
                  setScopeMenuOpen((o) => !o);
                }}
                className={cn(
                  "flex size-8 items-center justify-center rounded-lg border transition-colors",
                  scopeMenuOpen
                    ? "border-accent-border bg-clay-soft"
                    : "border-border/70 bg-transparent hover:border-[var(--cds-border-strong)] hover:bg-[var(--cds-alpha-1)]",
                )}
              >
                <SourceDot source={scope} active size="md" showTitle={false} />
              </button>
              {scopeMenuOpen && (
                <div
                  role="menu"
                  data-collapsed-scope-menu
                  className="cds-pop-side absolute bottom-0 left-full z-50 ml-2 w-[216px] rounded-panel bg-popover p-2 shadow-popover"
                >
                  <div className="flex items-center justify-between px-2 pb-1.5 text-[10px] font-medium tracking-[0.06em] text-muted-foreground">
                    <span>数据源</span>
                    <span className="font-mono text-[9.5px] font-normal text-muted-foreground/60">Token</span>
                  </div>
                  <ScopeList
                    rows={scopeRows}
                    scope={scope}
                    onPick={(id) => {
                      onScopeChange(id);
                      setScopeMenuOpen(false);
                    }}
                  />
                </div>
              )}
            </div>

            <DateRangePicker {...range} variant="icon" menuPlacement="right" />

            <div
              title={statusTitle}
              className="mt-0.5 flex size-6 items-center justify-center rounded-md transition-colors hover:bg-[var(--cds-alpha-1)]"
              aria-hidden
            >
              <span className={cn("size-1.5 rounded-full", dotTone)} />
            </div>
          </>
        ) : (
          <>
            <div className="px-1 pb-1 pt-2 text-[10.5px] font-medium tracking-[0.06em] text-muted-foreground">
              数据范围
            </div>
            <div className="px-0.5 pb-1.5">
              <Segmented
                size="sm"
                className="flex w-full [&>button]:flex-1 [&>button]:justify-center"
                value={dataScope}
                options={DATA_SCOPE_OPTIONS}
                onChange={onDataScopeChange}
              />
            </div>
            <div className="flex items-center gap-2 px-1 pb-1 pt-2 text-[10.5px] font-medium tracking-[0.06em] text-muted-foreground">
              <span>数据源</span>
              <span className="nav-rule" aria-hidden />
              <span className="shrink-0 pr-1 font-mono text-[9.5px] font-normal tracking-[0.04em] text-muted-foreground/60">
                Token
              </span>
            </div>
            <ScopeList
              rows={scopeRows}
              scope={scope}
              onPick={onScopeChange}
              collapsible={sourceTokens != null}
            />
            <div className="mt-1.5">
              <DateRangePicker {...range} variant="field" menuPlacement="right" />
            </div>
            <div className="footer-hairline mt-2.5 h-px" aria-hidden />
            <div
              title={statusTitle}
              className="mt-1.5 flex items-center gap-1.5 rounded-md px-1.5 py-1 text-[10px] text-muted-foreground"
            >
              <span className={cn("size-1.5 shrink-0 rounded-full", dotTone)} aria-hidden />
              <span className="truncate">
                每 {status.refreshSec} 秒
                {status.updatedAt ? ` · ${CLOCK.format(status.updatedAt)}` : ""}
              </span>
              <span className="ml-auto shrink-0 font-mono text-[9.5px] text-muted-foreground/70">
                v{version}
              </span>
            </div>
          </>
        )}
      </div>
    </aside>
  );
}
