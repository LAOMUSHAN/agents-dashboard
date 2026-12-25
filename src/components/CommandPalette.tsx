import { useEffect, useMemo, useRef, useState } from "react";
import { ArrowRight, Search, X } from "lucide-react";
import type { DataScope, ModelStat, ProjectStat, SourceFilter } from "../../shared/types";
import type { RequestLogDrillFilter } from "./RequestLog";
import { SOURCE_ORDER, sourceLabel } from "@/lib/sourceRegistry";
import { cn } from "@/lib/utils";

export interface PaletteAction {
  id: string;
  group: string;
  label: string;
  hint?: string;
  run: () => void;
}

export function CommandPalette({
  open,
  onClose,
  models,
  projects,
  activeThreads,
  unpricedCount,
  onSwitchTab,
  onSwitchSource,
  dataScope,
  onSwitchDataScope,
  onDrillToLog,
  onOpenUnpriced,
}: {
  open: boolean;
  onClose: () => void;
  models: ModelStat[];
  projects: ProjectStat[];
  activeThreads: number;
  unpricedCount: number;
  onSwitchTab: (tab: "overview" | "breakdown" | "health" | "log" | "settings") => void;
  onSwitchSource: (s: SourceFilter) => void;
  dataScope: DataScope;
  onSwitchDataScope: (scope: DataScope) => void;
  onDrillToLog: (f: RequestLogDrillFilter) => void;
  onOpenUnpriced: (modelId?: string) => void;
}) {
  const [query, setQuery] = useState("");
  const [cursor, setCursor] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!open) return;
    setQuery("");
    setCursor(0);
    const t = window.setTimeout(() => inputRef.current?.focus(), 20);
    return () => clearTimeout(t);
  }, [open]);

  const actions = useMemo<PaletteAction[]>(() => {
    const list: PaletteAction[] = [];
    if (activeThreads > 0) {
      list.push({
        id: "live-running",
        group: "快捷操作",
        label: `查看正在运行的对话（${activeThreads} 个活跃线程）`,
        hint: "请求日志 · 运行中",
        run: () => onDrillToLog({ status: "running", label: "正在运行的对话" }),
      });
    }
    if (unpricedCount > 0) {
      list.push({
        id: "unpriced-models",
        group: "快捷操作",
        label: `配置 ${unpricedCount} 个未定价模型`,
        hint: "设置 · 仅看未定价",
        run: () => onOpenUnpriced(),
      });
    }
    list.push(
      { id: "tab-overview", group: "页面", label: "总览", hint: "仪表盘与趋势", run: () => onSwitchTab("overview") },
      { id: "tab-breakdown", group: "页面", label: "用量明细", hint: "模型 / 供应商 / 项目", run: () => onSwitchTab("breakdown") },
      { id: "tab-log", group: "页面", label: "请求日志", hint: "实时会话明细", run: () => onSwitchTab("log") },
      { id: "tab-health", group: "页面", label: "健康与性能", hint: "错误 / 延迟 / 工具", run: () => onSwitchTab("health") },
      { id: "tab-settings", group: "页面", label: "设置", hint: "总览模块与模型单价", run: () => onSwitchTab("settings") },
    );

    list.push(
      {
        id: "datascope-all",
        group: "数据范围",
        label: "全部数据（日常 + benchmark）",
        hint: dataScope === "all" ? "all · 当前" : "all",
        run: () => onSwitchDataScope("all"),
      },
      {
        id: "datascope-benchmark",
        group: "数据范围",
        label: "只看 benchmark 调用",
        hint: dataScope === "benchmark" ? "benchmark · 当前" : "benchmark",
        run: () => onSwitchDataScope("benchmark"),
      },
      {
        id: "datascope-native",
        group: "数据范围",
        label: "只看原生调用",
        hint: dataScope === "native" ? "native · 当前" : "native",
        run: () => onSwitchDataScope("native"),
      },
    );

    list.push({
      id: "src-all",
      group: "数据源",
      label: "切换至全部数据源",
      hint: "all",
      run: () => onSwitchSource("all"),
    });
    for (const id of SOURCE_ORDER) {
      list.push({
        id: `src-${id}`,
        group: "数据源",
        label: `仅看 ${sourceLabel(id)}`,
        hint: id,
        run: () => onSwitchSource(id),
      });
    }

    const seenModels = new Set<string>();
    for (const m of models) {
      if (seenModels.has(m.modelId)) continue;
      seenModels.add(m.modelId);
      list.push({
        id: `model-${m.modelId}`,
        group: "模型下钻",
        label: m.modelId,
        hint: "在请求日志中筛选",
        run: () => onDrillToLog({ models: [m.modelId], modelLabel: m.modelId, label: `模型：${m.modelId}` }),
      });
      if (seenModels.size >= 30) break;
    }

    for (const p of projects.slice(0, 20)) {
      const name = p.name || p.directory;
      if (!name) continue;
      list.push({
        id: `proj-${p.directory || name}`,
        group: "项目下钻",
        label: name,
        hint: p.directory !== name ? p.directory : "在请求日志中筛选",
        run: () =>
          onDrillToLog({
            project: p.directory || name,
            projectLabel: name,
            label: `项目：${name}`,
          }),
      });
    }
    return list;
  }, [
    activeThreads,
    unpricedCount,
    models,
    projects,
    onSwitchTab,
    onSwitchSource,
    dataScope,
    onSwitchDataScope,
    onDrillToLog,
    onOpenUnpriced,
  ]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return actions.slice(0, 14);
    return actions
      .filter(
        (a) =>
          a.label.toLowerCase().includes(q) ||
          (a.hint?.toLowerCase().includes(q) ?? false) ||
          a.group.toLowerCase().includes(q),
      )
      .slice(0, 16);
  }, [actions, query]);

  useEffect(() => {
    setCursor(0);
  }, [query]);

  if (!open) return null;

  const exec = (a: PaletteAction | undefined) => {
    if (!a) return;
    onClose();
    a.run();
  };

  return (
    <div
      className="fixed inset-0 z-[100] flex items-start justify-center bg-black/45 px-4 pt-[14vh] backdrop-blur-[2px]"
      onClick={onClose}
    >
      <div
        role="dialog"
        aria-label="快捷跳转面板"
        className="cds-pop w-full max-w-[520px] overflow-hidden rounded-panel border border-border bg-popover text-popover-foreground shadow-popover"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key === "Escape") onClose();
          else if (e.key === "ArrowDown") {
            e.preventDefault();
            setCursor((c) => (filtered.length ? (c + 1) % filtered.length : 0));
          } else if (e.key === "ArrowUp") {
            e.preventDefault();
            setCursor((c) => (filtered.length ? (c - 1 + filtered.length) % filtered.length : 0));
          } else if (e.key === "Enter") {
            e.preventDefault();
            exec(filtered[cursor]);
          }
        }}
      >
        <div className="flex items-center gap-2 border-b border-border/70 px-3.5 py-2.5">
          <Search size={14} className="shrink-0 text-muted-foreground" />
          <input
            ref={inputRef}
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="跳转页面、数据范围、数据源、模型、项目或运行中对话… (Esc 关闭)"
            className="min-w-0 flex-1 bg-transparent text-[13px] text-foreground placeholder:text-muted-foreground/70 focus:outline-none"
          />
          <button
            type="button"
            onClick={onClose}
            className="rounded-md p-1 text-muted-foreground hover:bg-accent hover:text-foreground"
            aria-label="关闭命令面板"
          >
            <X size={13} />
          </button>
        </div>
        <div className="max-h-[340px] overflow-y-auto p-1.5">
          {filtered.map((a, idx) => (
            <button
              key={a.id}
              type="button"
              onMouseEnter={() => setCursor(idx)}
              onClick={() => exec(a)}
              className={cn(
                "flex w-full items-center gap-2.5 rounded-lg px-2.5 py-2 text-left text-[12.5px] transition-colors",
                idx === cursor ? "bg-accent text-foreground" : "text-foreground/85 hover:bg-accent/50",
              )}
            >
              <span className="w-16 shrink-0 text-[10px] font-medium text-muted-foreground">
                {a.group}
              </span>
              <span className="min-w-0 flex-1 truncate font-medium">{a.label}</span>
              {a.hint && (
                <span className="max-w-[160px] shrink-0 truncate font-mono text-[10.5px] text-muted-foreground">
                  {a.hint}
                </span>
              )}
              <ArrowRight size={12} className="shrink-0 text-muted-foreground/60" />
            </button>
          ))}
          {filtered.length === 0 && (
            <div className="py-8 text-center text-[12px] text-muted-foreground">
              没有匹配「{query}」的跳转项
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
