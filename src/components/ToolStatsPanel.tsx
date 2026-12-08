import { useMemo, useState } from "react";
import type { ToolStat } from "../../shared/types";
import { fmtDuration, fmtNumber, fmtPercent } from "../format";
import { Panel } from "./ui/panel";
import { Hint, HintText } from "./ui/hint";
import { Segmented } from "./ui/segmented";
import { FilterToggle, SearchInput } from "./ui/search-input";
import { StatBadge } from "./ui/stat-badge";
import { SourceBadge, SourceDot } from "./SourceBadge";
import {
  EmptyDash,
  SortableTh,
  TABLE_BASE,
  TD_BASE,
  TD_NUM,
  THEAD_PLAIN,
  TH_BASE,
  TH_NUM,
  TR_ROW,
} from "./ui/data-table";
import { cn } from "@/lib/utils";

type ToolSort = "calls" | "errors" | "errRate" | "avgMs" | "maxMs";
type ToolGroupMode = "raw" | "merged";

const TOOL_GROUP_OPTIONS: ReadonlyArray<{ value: ToolGroupMode; label: string; title: string }> = [
  { value: "raw", label: "按来源", title: "按各 Agent 来源逐行展示工具" },
  { value: "merged", label: "同名聚合", title: "跨来源汇总同名工具的调用次数与耗时" },
];

const DEFAULT_VISIBLE = 20;

interface DisplayToolRow {
  key: string;
  toolName: string;
  sources: string[];
  calls: number;
  errors: number;
  cancelled: number;
  avgMs: number | null;
  maxMs: number | null;
}

export function ToolStatsPanel({
  stats,
  partialCancelled = false,
}: {
  stats: ToolStat[];
  /** DSH/Codex/Hermes/MiMo 不记录工具取消状态 */
  partialCancelled?: boolean;
}) {
  const [search, setSearch] = useState("");
  const [onlyErrors, setOnlyErrors] = useState(false);
  const [mergeByName, setMergeByName] = useState(true);
  const [sortKey, setSortKey] = useState<ToolSort>("calls");
  const [sortDir, setSortDir] = useState<"asc" | "desc">("desc");
  const [showAll, setShowAll] = useState(false);

  const toggleSort = (k: ToolSort) => {
    if (sortKey === k) setSortDir((d) => (d === "desc" ? "asc" : "desc"));
    else {
      setSortKey(k);
      setSortDir("desc");
    }
  };

  const rows = useMemo<DisplayToolRow[]>(() => {
    let base: DisplayToolRow[];
    if (!mergeByName) {
      base = stats.map((t) => ({
        key: `${t.source}:${t.toolName}`,
        toolName: t.toolName,
        sources: [t.source],
        calls: t.calls,
        errors: t.errors,
        cancelled: t.cancelled,
        avgMs: t.avgMs,
        maxMs: t.maxMs,
      }));
    } else {
      const map = new Map<
        string,
        {
          sources: Set<string>;
          calls: number;
          errors: number;
          cancelled: number;
          durWeighted: number;
          durCalls: number;
          maxMs: number | null;
        }
      >();
      for (const t of stats) {
        const cur = map.get(t.toolName) ?? {
          sources: new Set<string>(),
          calls: 0,
          errors: 0,
          cancelled: 0,
          durWeighted: 0,
          durCalls: 0,
          maxMs: null,
        };
        cur.sources.add(t.source);
        cur.calls += t.calls;
        cur.errors += t.errors;
        cur.cancelled += t.cancelled;
        if (t.avgMs != null && t.calls > 0) {
          cur.durWeighted += t.avgMs * t.calls;
          cur.durCalls += t.calls;
        }
        if (t.maxMs != null) {
          cur.maxMs = cur.maxMs == null ? t.maxMs : Math.max(cur.maxMs, t.maxMs);
        }
        map.set(t.toolName, cur);
      }
      base = [...map.entries()].map(([toolName, a]) => ({
        key: `merged:${toolName}`,
        toolName,
        sources: [...a.sources],
        calls: a.calls,
        errors: a.errors,
        cancelled: a.cancelled,
        avgMs: a.durCalls > 0 ? Math.round(a.durWeighted / a.durCalls) : null,
        maxMs: a.maxMs,
      }));
    }

    const q = search.trim().toLowerCase();
    const filtered = base.filter((r) => {
      if (onlyErrors && r.errors === 0 && r.cancelled === 0) return false;
      if (q && !r.toolName.toLowerCase().includes(q) && !r.sources.some((s) => s.includes(q))) {
        return false;
      }
      return true;
    });

    filtered.sort((a, b) => {
      const val = (x: DisplayToolRow) => {
        switch (sortKey) {
          case "calls":
            return x.calls;
          case "errors":
            return x.errors;
          case "errRate":
            return x.calls > 0 ? x.errors / x.calls : 0;
          case "avgMs":
            return x.avgMs ?? -1;
          case "maxMs":
            return x.maxMs ?? -1;
        }
      };
      return sortDir === "desc" ? val(b) - val(a) : val(a) - val(b);
    });
    return filtered;
  }, [stats, mergeByName, search, onlyErrors, sortKey, sortDir]);

  const maxCalls = useMemo(() => Math.max(1, ...rows.map((r) => r.calls)), [rows]);
  const visible = showAll || search.trim() || onlyErrors ? rows : rows.slice(0, DEFAULT_VISIBLE);
  const hiddenCount = rows.length - visible.length;

  const actions = (
    <div className="flex flex-wrap items-center gap-2">
      <SearchInput
        value={search}
        onChange={setSearch}
        placeholder="搜索工具名…"
        className="w-[152px]"
        clearLabel="清空工具搜索"
      />
      <FilterToggle active={onlyErrors} tone="danger" onClick={() => setOnlyErrors((v) => !v)}>
        仅看异常
      </FilterToggle>
      <Segmented
        value={mergeByName ? "merged" : "raw"}
        options={TOOL_GROUP_OPTIONS}
        onChange={(v) => setMergeByName(v === "merged")}
      />
    </div>
  );

  return (
    <Panel
      title="工具调用统计"
      sub={`${fmtNumber(rows.length)} 项${rows.length !== stats.length ? ` / 原始 ${fmtNumber(stats.length)} 项` : ""}`}
      actions={actions}
    >
      <div className="overflow-x-auto">
        <table className={TABLE_BASE}>
          <thead className={THEAD_PLAIN}>
            <tr>
              <th className={cn(TH_BASE, "text-left")}>工具</th>
              <SortableTh col="calls" activeCol={sortKey} dir={sortDir} onSort={toggleSort}>
                调用
              </SortableTh>
              <th className={TH_NUM}>取消</th>
              <SortableTh col="errors" activeCol={sortKey} dir={sortDir} onSort={toggleSort}>
                错误
              </SortableTh>
              <SortableTh col="errRate" activeCol={sortKey} dir={sortDir} onSort={toggleSort}>
                错误率
              </SortableTh>
              <SortableTh col="avgMs" activeCol={sortKey} dir={sortDir} onSort={toggleSort}>
                平均耗时
              </SortableTh>
              <SortableTh col="maxMs" activeCol={sortKey} dir={sortDir} onSort={toggleSort}>
                最大耗时
              </SortableTh>
            </tr>
          </thead>
          <tbody>
            {visible.map((t) => {
              const noCancelTrack =
                partialCancelled &&
                t.sources.every((s) => s === "dsh" || s === "codex" || s === "hermes" || s === "mimo");
              return (
                <tr key={t.key} className={TR_ROW}>
                  <td className={cn(TD_BASE, "relative")}>
                    <div
                      aria-hidden
                      className="absolute inset-y-1 left-2 rounded-sm bg-clay-soft"
                      style={{ width: `${(t.calls / maxCalls) * 92}%` }}
                    />
                    <span className="relative inline-flex items-center gap-1.5">
                      <span className="font-mono text-[11px]">{t.toolName}</span>
                      {t.sources.length === 1 ? (
                        <SourceBadge source={t.sources[0]} />
                      ) : (
                        <span className="inline-flex items-center gap-1">
                          {t.sources.map((s) => (
                            <SourceDot key={s} source={s} active />
                          ))}
                        </span>
                      )}
                    </span>
                  </td>
                  <td className={TD_NUM}>{fmtNumber(t.calls)}</td>
                  <td className={cn(TD_NUM, "text-muted-foreground")}>
                    {noCancelTrack ? (
                      <Hint
                        className="w-[220px]"
                        content={<HintText>该来源日志不记录工具取消状态</HintText>}
                      >
                        <span className="cursor-default">—</span>
                      </Hint>
                    ) : t.cancelled ? (
                      fmtNumber(t.cancelled)
                    ) : (
                      <EmptyDash />
                    )}
                  </td>
                  <td className={TD_NUM}>
                    {t.errors ? <StatBadge tone="err">{fmtNumber(t.errors)}</StatBadge> : <EmptyDash />}
                  </td>
                  <td className={cn(TD_NUM, "text-muted-foreground")}>
                    {t.errors ? fmtPercent(t.errors, t.calls) : <EmptyDash />}
                  </td>
                  <td className={TD_NUM}>{fmtDuration(t.avgMs)}</td>
                  <td className={TD_NUM}>{fmtDuration(t.maxMs)}</td>
                </tr>
              );
            })}
            {rows.length === 0 && (
              <tr>
                <td colSpan={7} className="px-2 py-8 text-center text-[13px] text-muted-foreground">
                  {search || onlyErrors ? "没有匹配当前筛选条件的工具" : "该时间范围内没有数据"}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
      {hiddenCount > 0 && (
        <div className="pt-2 text-center">
          <button
            type="button"
            onClick={() => setShowAll(true)}
            className="rounded-full border border-border/70 bg-background/60 px-3 py-1 text-[11px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            展开其余 {fmtNumber(hiddenCount)} 个工具
          </button>
        </div>
      )}
      {showAll && rows.length > DEFAULT_VISIBLE && !search.trim() && !onlyErrors && (
        <div className="pt-2 text-center">
          <button
            type="button"
            onClick={() => setShowAll(false)}
            className="rounded-full border border-border/70 bg-background/60 px-3 py-1 text-[11px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            收起至 TOP {DEFAULT_VISIBLE}
          </button>
        </div>
      )}
    </Panel>
  );
}
