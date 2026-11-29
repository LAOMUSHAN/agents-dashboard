import { Fragment, useEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import type { ModelStat, ProjectStat, ProviderStat, SourceFilter } from "../../shared/types";
import { fmtNumber, fmtSeconds, fmtSpeed, fmtTokens } from "../format";
import { SOURCE_ORDER, sourceColorVar } from "@/lib/sourceRegistry";
import { ChevronDown, ChevronRight } from "lucide-react";
import { Panel } from "./ui/panel";
import { Segmented } from "./ui/segmented";
import { StatBadge } from "./ui/stat-badge";
import { SourceDot } from "./SourceBadge";
import { HitRatePill, MiniBar, StackBar } from "./ui/data-viz";
import {
  EmptyDash,
  HIT_RATE_HINT,
  SPEED_HINT,
  SortableTh,
  SplitCost,
  TABLE_BASE,
  TD_BASE,
  TD_NUM,
  THEAD_STICKY,
  TH_BASE,
  TOKENS_HINT,
  TR_CHILD,
  TR_ROW,
} from "./ui/data-table";
import { cn } from "@/lib/utils";

type Dim = "provider" | "model" | "project";
type SortCol = "requests" | "hitRate" | "total" | "speed" | "ttft" | "cost" | "errors";

const DIMS: { value: Dim; label: string }[] = [
  { value: "model", label: "按模型" },
  { value: "provider", label: "按供应商" },
  { value: "project", label: "按项目" },
];

const HEAD_LABEL: Record<Dim, string> = {
  provider: "供应商",
  model: "模型",
  project: "项目",
};

type Row = {
  key: string;
  label: string;
  source?: string;
  title: string;
  requests: number;
  sessions: number;
  cacheRead: number;
  cacheCreate: number;
  input: number;
  output: number;
  total: number;
  speed: number | null;
  decode: number | null;
  ttft: number | null;
  costUsd?: number;
  costCny?: number;
  singleCost?: number;
  singleCurrency?: string | null;
  /** 排序用美元统一口径金额 */
  sortCost: number;
  errors: number;
  priced?: boolean;
  bySource?: Record<string, number>;
  children?: Row[];
};

function hitRateOf(r: Row): number {
  const denom = r.input + Math.max(r.cacheCreate, 0);
  return denom > 0 ? r.cacheRead / denom : -1;
}

function tokenSegments(r: Row) {
  // 按项目跨源聚合时，优先按各来源 Token 占比着对应 Agent 身份色
  if (r.bySource) {
    const segs = SOURCE_ORDER.map((id) => ({
      value: r.bySource?.[id] ?? 0,
      color: sourceColorVar(id),
    })).filter((s) => s.value > 0);
    if (segs.length > 0) return segs;
  }
  const primary = r.source ? sourceColorVar(r.source) : "var(--accent-brand)";
  return [
    { value: r.cacheRead, color: primary },
    { value: Math.max(r.input - r.cacheRead, 0), color: "var(--cds-gray-350)" },
    { value: r.output, color: "var(--cds-gray-500)" },
  ];
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex min-w-0 items-baseline gap-1.5">
      <span className="text-[10px] tracking-[0.06em] text-muted-foreground">{label}</span>
      <span className="truncate text-[15px] font-semibold tabular-nums">{value}</span>
    </div>
  );
}

/**
 * 确定性 8 列自适应分配（彻底取代硬编码百分比）：
 * 合并「请求 / 会话」为紧凑两行，首列优先拿足宽度，超宽余量转为列间距。
 */
function computeUsageColumns(containerW: number) {
  const reqW = 94;
  const hitW = 74;
  const tokW = containerW < 840 ? 94 : 110;
  const spdW = 76;
  const ttftW = 62;
  const costW = 78;
  const errW = 54;
  const fixedSum = reqW + hitW + tokW + spdW + ttftW + costW + errW;
  const minPrimary = 200;
  const floor = fixedSum + minPrimary;

  if (containerW <= floor) {
    return {
      widths: [minPrimary, reqW, hitW, tokW, spdW, ttftW, costW, errW],
      colGap: 0,
      minWidth: containerW < floor ? floor : undefined,
    };
  }

  const availPrimary = containerW - fixedSum;
  const primaryCap = Math.max(380, Math.round(containerW * 0.42));
  const primaryW = Math.min(availPrimary, primaryCap);
  const extra = availPrimary - primaryW;
  const colGap = extra > 4 ? extra / 7 : 0;

  return {
    widths: [
      primaryW,
      reqW + colGap,
      hitW + colGap,
      tokW + colGap,
      spdW + colGap,
      ttftW + colGap,
      costW + colGap,
      errW + colGap,
    ],
    colGap,
    minWidth: undefined,
  };
}

export function ProviderTable({
  stats,
  models,
  projects,
  source = "all",
}: {
  stats: ProviderStat[];
  models: ModelStat[];
  projects: ProjectStat[];
  source?: SourceFilter;
}) {
  const [dim, setDim] = useState<Dim>("model");
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [sortCol, setSortCol] = useState<SortCol>("total");
  const [sortDir, setSortDir] = useState<"asc" | "desc">("desc");
  const hostRef = useRef<HTMLDivElement>(null);
  const [containerW, setContainerW] = useState(960);

  useEffect(() => {
    const el = hostRef.current;
    if (!el) return;
    const update = () => {
      const w = Math.round(el.clientWidth);
      if (w > 0) setContainerW((prev) => (Math.abs(prev - w) <= 1 ? prev : w));
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const onSort = (col: SortCol) => {
    if (sortCol === col) {
      setSortDir((d) => (d === "desc" ? "asc" : "desc"));
    } else {
      setSortCol(col);
      setSortDir("desc");
    }
  };

  const toggle = (id: string) => {
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const rawRows: Row[] = useMemo(() => {
    if (dim === "provider") {
      return stats.map((p) => ({
        key: p.providerId,
        label: p.name,
        source: p.source,
        title: `${p.name} (${p.providerId})`,
        requests: p.requests,
        sessions: p.sessions,
        cacheRead: p.cacheReadTokens,
        cacheCreate: p.cacheCreateTokens,
        input: p.inputTokens,
        output: p.outputTokens,
        total: p.totalTokens,
        speed: p.tokensPerSec,
        decode: p.decodeTokensPerSec,
        ttft: p.avgTtftMs,
        costUsd: p.costUsd,
        costCny: p.costCny,
        sortCost: p.cost,
        errors: p.errors,
        children: p.models.map((m) => ({
          key: `${p.providerId}/${m.modelId}`,
          label: m.modelId,
          source: p.source,
          title: m.modelId,
          requests: m.requests,
          sessions: m.sessions,
          cacheRead: m.cacheReadTokens,
          cacheCreate: m.cacheCreateTokens,
          input: m.inputTokens,
          output: m.outputTokens,
          total: m.inputTokens + m.outputTokens,
          speed: m.tokensPerSec,
          decode: m.decodeTokensPerSec,
          ttft: m.avgTtftMs,
          singleCost: m.cost,
          singleCurrency: m.currency,
          sortCost: m.cost,
          errors: m.errors ?? 0,
          priced: m.priced,
        })),
      }));
    }
    if (dim === "model") {
      return models.map((m) => ({
        key: `${m.source}:${m.modelId}`,
        label: m.modelId,
        source: m.source,
        title: m.modelId,
        requests: m.requests,
        sessions: m.sessions,
        cacheRead: m.cacheReadTokens,
        cacheCreate: m.cacheCreateTokens,
        input: m.inputTokens,
        output: m.outputTokens,
        total: m.inputTokens + m.outputTokens,
        speed: m.tokensPerSec,
        decode: m.decodeTokensPerSec,
        ttft: m.avgTtftMs,
        singleCost: m.cost,
        singleCurrency: m.currency,
        sortCost: m.cost,
        errors: m.errors,
        priced: m.priced,
      }));
    }
    return projects.map((p) => ({
      key: p.directory,
      label: p.name,
      title: p.directory,
      requests: p.requests,
      sessions: p.sessions,
      cacheRead: p.cacheReadTokens,
      cacheCreate: p.cacheCreateTokens,
      input: p.inputTokens,
      output: p.outputTokens,
      total: p.totalTokens,
      speed: p.tokensPerSec,
      decode: p.decodeTokensPerSec,
      ttft: p.avgTtftMs,
      costUsd: p.costUsd,
      costCny: p.costCny,
      sortCost: p.cost,
      errors: p.errors,
      bySource: p.bySource,
    }));
  }, [dim, stats, models, projects]);

  const rows = useMemo(() => {
    const valOf = (r: Row): number => {
      switch (sortCol) {
        case "requests":
          return r.requests;
        case "hitRate":
          return hitRateOf(r);
        case "total":
          return r.total;
        case "speed":
          return r.speed ?? -1;
        case "ttft":
          return r.ttft ?? -1;
        case "cost":
          return r.sortCost;
        case "errors":
          return r.errors;
      }
    };
    const mul = sortDir === "desc" ? -1 : 1;
    return [...rawRows].sort((a, b) => (valOf(a) - valOf(b)) * mul);
  }, [rawRows, sortCol, sortDir]);

  const totals = useMemo(
    () =>
      rows.reduce(
        (a, r) => ({
          requests: a.requests + r.requests,
          sessions: a.sessions + r.sessions,
          total: a.total + r.total,
          errors: a.errors + r.errors,
        }),
        { requests: 0, sessions: 0, total: 0, errors: 0 },
      ),
    [rows],
  );
  const maxRequests = Math.max(...rows.map((r) => r.requests), 1);
  const maxTotal = Math.max(...rows.map((r) => r.total), 1);
  const layout = useMemo(() => computeUsageColumns(containerW), [containerW]);

  const title = DIMS.find((d) => d.value === dim)?.label ?? "按模型";
  const showSourceDot = source === "all";
  const isExpandableDim = dim === "provider";

  return (
    <Panel title={title} actions={<Segmented value={dim} options={DIMS} onChange={setDim} />}>
      <div className="flex flex-wrap items-baseline gap-x-6 gap-y-2 px-1 pb-3">
        <Stat label="请求" value={fmtNumber(totals.requests)} />
        <Stat label="会话" value={fmtNumber(totals.sessions)} />
        <Stat label="Tokens" value={fmtTokens(totals.total)} />
        <Stat label="错误" value={fmtNumber(totals.errors)} />
        <span className="ml-auto hidden text-[11px] text-muted-foreground md:inline">
          {isExpandableDim ? "点击供应商行展开模型明细 · 点击列头排序" : "点击列头排序 · 悬停表头查看指标口径"}
        </span>
      </div>

      <div
        ref={hostRef}
        className={cn("-mx-1", layout.minWidth ? "overflow-x-auto" : "overflow-clip")}
      >
        <table
          className={cn(TABLE_BASE, "col-gap table-fixed")}
          style={
            {
              ...(layout.minWidth ? { minWidth: layout.minWidth } : {}),
              "--col-gap": `${layout.colGap}px`,
            } as CSSProperties
          }
        >
          <colgroup>
            {layout.widths.map((w, i) => (
              <col key={i} style={{ width: `${w}px` }} />
            ))}
          </colgroup>
          <thead className={THEAD_STICKY}>
            <tr>
              <th className={cn(TH_BASE, "text-left")}>{HEAD_LABEL[dim]}</th>
              <SortableTh col="requests" activeCol={sortCol} dir={sortDir} onSort={onSort}>
                请求 / 会话
              </SortableTh>
              <SortableTh
                col="hitRate"
                activeCol={sortCol}
                dir={sortDir}
                onSort={onSort}
                align="center"
                hint={HIT_RATE_HINT}
              >
                命中率
              </SortableTh>
              <SortableTh
                col="total"
                activeCol={sortCol}
                dir={sortDir}
                onSort={onSort}
                hint={TOKENS_HINT}
              >
                Tokens
              </SortableTh>
              <SortableTh
                col="speed"
                activeCol={sortCol}
                dir={sortDir}
                onSort={onSort}
                hint={SPEED_HINT}
              >
                速度
              </SortableTh>
              <SortableTh col="ttft" activeCol={sortCol} dir={sortDir} onSort={onSort}>
                首 tok
              </SortableTh>
              <SortableTh col="cost" activeCol={sortCol} dir={sortDir} onSort={onSort}>
                费用
              </SortableTh>
              <SortableTh col="errors" activeCol={sortCol} dir={sortDir} onSort={onSort}>
                错误
              </SortableTh>
            </tr>
          </thead>
          <tbody>
            {rows.map((r) => {
              const open = expanded.has(r.key);
              const expandable = Boolean(r.children?.length);
              const barTone = r.source ? sourceColorVar(r.source) : "var(--accent-brand)";
              return (
                <Fragment key={r.key}>
                  <tr
                    className={cn(TR_ROW, expandable && "cursor-pointer", open && "bg-accent/30")}
                    onClick={expandable ? () => toggle(r.key) : undefined}
                  >
                    <td className={cn(TD_BASE, "max-w-0 text-left")}>
                      <div className="flex min-w-0 items-center gap-1.5">
                        {isExpandableDim && (
                          <span className="inline-flex w-3 shrink-0 items-center text-muted-foreground">
                            {expandable ? (
                              open ? <ChevronDown size={12} /> : <ChevronRight size={12} />
                            ) : null}
                          </span>
                        )}
                        {showSourceDot && r.source && <SourceDot source={r.source} active className="shrink-0" />}
                        <span
                          className={cn(
                            "min-w-0 truncate font-medium",
                            dim !== "project" && "font-mono text-[11.5px]",
                          )}
                          title={r.title}
                        >
                          {r.label}
                        </span>
                        {r.children && r.children.length > 0 && (
                          <span className="shrink-0 rounded-full bg-accent px-1.5 py-px text-[10px] text-muted-foreground tabular-nums">
                            {r.children.length}
                          </span>
                        )}
                        {r.priced === false && <StatBadge tone="warn">未定价</StatBadge>}
                      </div>
                    </td>
                    <td className={TD_NUM}>
                      <div className="flex w-full flex-col items-end gap-0.5 leading-tight">
                        <span>{fmtNumber(r.requests)}</span>
                        <span className="text-[10px] text-muted-foreground">{fmtNumber(r.sessions)} 会话</span>
                        <MiniBar value={r.requests} max={maxRequests} tone={barTone} className="mt-0.5 w-full" />
                      </div>
                    </td>
                    <td className={cn(TD_BASE, "text-center")}>
                      <HitRatePill read={r.cacheRead} input={r.input} write={r.cacheCreate} />
                    </td>
                    <td className={TD_NUM}>
                      <div className="flex w-full flex-col items-end gap-1">
                        <span>{fmtTokens(r.total)}</span>
                        <StackBar segments={tokenSegments(r)} max={maxTotal} className="w-full" />
                      </div>
                    </td>
                    <td className={TD_NUM}>
                      <div className="flex flex-col items-end leading-tight">
                        <span>{fmtSpeed(r.speed)}</span>
                        <span className="text-[10px] text-muted-foreground">解 {fmtSpeed(r.decode)}</span>
                      </div>
                    </td>
                    <td className={TD_NUM}>{fmtSeconds(r.ttft)}</td>
                    <td className={TD_NUM}>
                      <SplitCost
                        usd={r.costUsd}
                        cny={r.costCny}
                        singleCost={r.singleCost}
                        singleCurrency={r.singleCurrency}
                      />
                    </td>
                    <td className={TD_NUM}>
                      {r.errors > 0 ? <StatBadge tone="err">{fmtNumber(r.errors)}</StatBadge> : <EmptyDash />}
                    </td>
                  </tr>

                  {open &&
                    r.children?.map((c) => (
                      <tr key={c.key} className={cn(TR_CHILD, "bg-accent/15")}>
                        <td className={cn(TD_BASE, "max-w-0 text-left")}>
                          <div className="flex min-w-0 items-center gap-1.5 pl-6">
                            <span className="h-3 w-px shrink-0 bg-clay/45" aria-hidden />
                            <span
                              className="min-w-0 truncate font-mono text-[11px] text-muted-foreground"
                              title={c.title}
                            >
                              {c.label}
                            </span>
                            {c.priced === false && <StatBadge tone="warn">未定价</StatBadge>}
                          </div>
                        </td>
                        <td className={TD_NUM}>
                          <div className="flex w-full flex-col items-end gap-0.5 leading-tight">
                            <span>{fmtNumber(c.requests)}</span>
                            <span className="text-[10px] text-muted-foreground">{fmtNumber(c.sessions)} 会话</span>
                            <MiniBar value={c.requests} max={maxRequests} tone={barTone} className="mt-0.5 w-full" />
                          </div>
                        </td>
                        <td className={cn(TD_BASE, "text-center")}>
                          <HitRatePill read={c.cacheRead} input={c.input} write={c.cacheCreate} />
                        </td>
                        <td className={TD_NUM}>
                          <div className="flex w-full flex-col items-end gap-1">
                            <span>{fmtTokens(c.total)}</span>
                            <StackBar segments={tokenSegments(c)} max={maxTotal} className="w-full" />
                          </div>
                        </td>
                        <td className={TD_NUM}>
                          <div className="flex flex-col items-end leading-tight">
                            <span>{fmtSpeed(c.speed)}</span>
                            <span className="text-[10px] text-muted-foreground">解 {fmtSpeed(c.decode)}</span>
                          </div>
                        </td>
                        <td className={TD_NUM}>{fmtSeconds(c.ttft)}</td>
                        <td className={TD_NUM}>
                          <SplitCost singleCost={c.singleCost} singleCurrency={c.singleCurrency} />
                        </td>
                        <td className={TD_NUM}>
                          {c.errors > 0 ? <StatBadge tone="err">{fmtNumber(c.errors)}</StatBadge> : <EmptyDash />}
                        </td>
                      </tr>
                    ))}
                </Fragment>
              );
            })}

            {rows.length === 0 && (
              <tr>
                <td colSpan={8} className="px-2 py-12 text-center text-[13px] text-muted-foreground">
                  该时间范围内没有数据
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
    </Panel>
  );
}
