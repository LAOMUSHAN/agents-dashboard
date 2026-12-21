import { useMemo, useState, type CSSProperties } from "react";
import { useQuery } from "@tanstack/react-query";
import { ChevronDown, ChevronRight } from "lucide-react";
import { api, type Range } from "@/api";
import type { OthersBucket, OthersCall } from "../../../shared/types";
import { StatBadge } from "@/components/ui/stat-badge";
import { HitRatePill, TtftPill } from "@/components/ui/data-viz";
import { fmtCostSplit, fmtNumber, fmtSeconds, fmtSpeed, fmtTokens } from "@/format";
import { cn } from "@/lib/utils";

function hourLabel(hourStart: number): string {
  const d = new Date(hourStart);
  const mm = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  const hh = String(d.getHours()).padStart(2, "0");
  return `${mm}-${dd} ${hh} 时`;
}

function clockLabel(ms: number): string {
  const d = new Date(ms);
  return [d.getHours(), d.getMinutes(), d.getSeconds()]
    .map((v) => String(v).padStart(2, "0"))
    .join(":");
}

const CLIENT_TONE: Record<string, string> = {
  SayIt: "bg-src-others-soft text-src-others-text",
  Folia: "bg-src-others-soft text-src-others-text",
  GameHot: "bg-src-others-soft text-src-others-text",
};

function ClientTag({ client }: { client: string }) {
  return (
    <span
      className={cn(
        "inline-flex shrink-0 items-center rounded px-1.5 py-0.5 text-[10.5px] font-medium",
        CLIENT_TONE[client] ?? "bg-accent text-muted-foreground",
      )}
    >
      {client}
    </span>
  );
}

/**
 * 请求日志「Others 折叠区」：外部调用（SayIt / Folia / GameHot）按 调用方 × 小时桶 聚合，
 * 默认折叠；展开桶后按需下钻逐条调用。不混入主对话列表（主列表按会话/运行态语义）。
 */
export function OthersFold({
  range,
  visible,
  refreshSec,
  enabled,
}: {
  range: Range;
  visible: boolean;
  refreshSec: number;
  enabled: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [bucketKey, setBucketKey] = useState<string | null>(null);

  const q = useQuery({
    queryKey: [
      "dashboard",
      "othersLog",
      range.from ?? null,
      range.to ?? null,
      range.lastHours ?? null,
    ],
    queryFn: () => api.othersLog(range),
    enabled: visible && enabled,
    refetchInterval: visible && enabled ? refreshSec * 1000 : false,
    // 副屏可见但未聚焦时也保持刷新（与总览一致）；隐藏到托盘时由 visible 停掉
    refetchIntervalInBackground: true,
  });

  const buckets = q.data?.buckets ?? [];
  const totals = useMemo(() => {
    let calls = 0;
    let errors = 0;
    let input = 0;
    let output = 0;
    let cacheRead = 0;
    let usd = 0;
    let cny = 0;
    for (const b of buckets) {
      calls += b.calls;
      errors += b.errors;
      input += b.inputTokens;
      output += b.outputTokens;
      cacheRead += b.cacheReadTokens;
      usd += b.costUsd;
      cny += b.costCny;
    }
    return { calls, errors, input, output, cacheRead, usd, cny };
  }, [buckets]);

  const [selClient, selHour] = useMemo(() => {
    if (!bucketKey) return [null, null] as const;
    const i = bucketKey.lastIndexOf("|");
    return [bucketKey.slice(0, i), Number(bucketKey.slice(i + 1))] as const;
  }, [bucketKey]);

  const callsQ = useQuery({
    queryKey: [
      "dashboard",
      "othersCalls",
      range.from ?? null,
      range.to ?? null,
      range.lastHours ?? null,
      selClient,
      selHour,
    ],
    queryFn: () => api.othersCalls(range, selClient!, selHour!),
    enabled: open && !!bucketKey && visible && enabled,
    refetchInterval: open && !!bucketKey && visible && enabled ? refreshSec * 1000 : false,
    refetchIntervalInBackground: true,
  });

  const recentCalls = q.data?.recentCalls30s ?? 0;
  const live = recentCalls > 0;

  if (!enabled) return null;

  return (
    <div className="relative mb-2 overflow-hidden rounded-lg border border-border/70 bg-card/60">
      {live && (
        <span
          aria-hidden
          className="pointer-events-none absolute inset-y-0 left-0 z-10 w-[2px] bg-src-others"
        />
      )}
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        className="flex w-full items-center gap-2 px-2.5 py-2 text-left transition-colors hover:bg-accent/40"
        aria-expanded={open}
      >
        <span className="inline-flex w-3 shrink-0 items-center text-muted-foreground">
          {open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
        </span>
        <StatBadge tone="others">Others</StatBadge>
        <span
          className={cn("inline-block max-w-full truncate text-[12.5px] font-semibold", live && "title-shimmer")}
          style={live ? ({ "--shimmer-dur": "2.8s" } as CSSProperties) : undefined}
        >
          外部调用
        </span>
        <span className="hidden shrink-0 items-center gap-1 text-[10.5px] text-muted-foreground sm:inline-flex">
          SayIt · Folia · GameHot
        </span>
        <span className="ml-auto flex min-w-0 flex-wrap items-center justify-end gap-x-2 gap-y-1 text-[10px] text-muted-foreground">
          <span className="inline-flex items-center gap-1">
            <span
              aria-hidden
              className={cn(
                "size-[5px] shrink-0 rounded-full",
                live ? "bg-src-others dot-live" : "bg-muted-foreground/35",
              )}
            />
            <span>近 30 秒</span>
            <span
              className={cn(
                "font-mono text-[11px] font-medium tabular-nums",
                live ? "text-foreground" : "text-muted-foreground",
              )}
            >
              {fmtNumber(recentCalls)} 次
            </span>
          </span>
          <span aria-hidden className="h-3 w-px bg-border/70" />
          <span className="inline-flex items-baseline gap-1">
            <span>调用</span>
            <span className="font-mono text-[11px] font-medium text-foreground/85 tabular-nums">
              {fmtNumber(totals.calls)}
            </span>
          </span>
          <span aria-hidden className="h-3 w-px bg-border/70" />
          <span className="inline-flex items-baseline gap-1">
            <span>Tokens</span>
            <span className="font-mono text-[11px] font-medium text-foreground/85 tabular-nums">
              {fmtTokens(totals.input + totals.output)}
            </span>
          </span>
          <span aria-hidden className="h-3 w-px bg-border/70" />
          <span className="inline-flex items-baseline gap-1">
            <span>费用</span>
            <span className="font-mono text-[11px] font-medium text-foreground/85 tabular-nums">
              {fmtCostSplit(totals.usd, totals.cny)}
            </span>
          </span>
          {totals.errors > 0 && (
            <span className="font-mono text-[11px] text-danger tabular-nums">
              {fmtNumber(totals.errors)} 错
            </span>
          )}
        </span>
      </button>

      {open && (
        <div className="border-t border-border/60 px-2 pb-2">
          {q.isPending && (
            <div className="px-1 py-3 text-[11px] text-muted-foreground">读取 Others 调用记录…</div>
          )}
          {!q.isPending && buckets.length === 0 && (
            <div className="px-1 py-3 text-[11px] text-muted-foreground">
              该时间范围内没有外部调用
            </div>
          )}
          {buckets.length > 0 && (
            <table className="w-full table-fixed text-[11px]">
              <thead>
                <tr className="text-[10.5px] text-muted-foreground">
                  <th className="w-[92px] py-1.5 text-left font-normal">调用方</th>
                  <th className="w-[84px] py-1.5 text-left font-normal">时段</th>
                  <th className="w-[56px] py-1.5 text-right font-normal">调用</th>
                  <th className="w-[62px] py-1.5 text-center font-normal">首字</th>
                  <th className="w-[58px] py-1.5 text-center font-normal">命中率</th>
                  <th className="py-1.5 text-right font-normal">Tokens</th>
                  <th className="w-[82px] py-1.5 text-right font-normal">速度</th>
                  <th className="w-[86px] py-1.5 text-right font-normal">费用</th>
                </tr>
              </thead>
              <tbody>
                {buckets.map((b) => (
                  <BucketRows
                    key={`${b.client}|${b.hourStart}`}
                    b={b}
                    open={bucketKey === `${b.client}|${b.hourStart}`}
                    onToggle={() => {
                      const key = `${b.client}|${b.hourStart}`;
                      setBucketKey((cur) => (cur === key ? null : key));
                    }}
                    calls={bucketKey === `${b.client}|${b.hourStart}` ? (callsQ.data ?? []) : []}
                    loading={
                      bucketKey === `${b.client}|${b.hourStart}` && callsQ.isFetching && !callsQ.data
                    }
                  />
                ))}
              </tbody>
            </table>
          )}
          <div className="px-1 pt-1.5 text-[10px] text-muted-foreground">
            Others 是外部调用账本（不参与「运行中」置顶与主对话分页）；展开调用方可下钻单条调用。
          </div>
        </div>
      )}
    </div>
  );
}

function BucketRows({
  b,
  open,
  onToggle,
  calls,
  loading,
}: {
  b: OthersBucket;
  open: boolean;
  onToggle: () => void;
  calls: OthersCall[];
  loading: boolean;
}) {
  const hitPct = b.cacheHitRate;
  const totalTokens = b.inputTokens + b.outputTokens;
  return (
    <>
      <tr
        onClick={onToggle}
        className={cn(
          "cursor-pointer border-t border-border/40 transition-colors hover:bg-accent/40",
          open && "bg-accent/30",
        )}
      >
        <td className="py-1.5 pr-1">
          <span className="inline-flex items-center gap-1">
            <span className="inline-flex w-3 shrink-0 text-muted-foreground">
              {open ? <ChevronDown size={11} /> : <ChevronRight size={11} />}
            </span>
            <ClientTag client={b.client} />
          </span>
        </td>
        <td className="py-1.5 font-mono text-[10.5px] text-muted-foreground tabular-nums">
          {hourLabel(b.hourStart)}
        </td>
        <td className="py-1.5 text-right font-mono tabular-nums">
          {fmtNumber(b.calls)}
          {b.errors > 0 && <span className="ml-1 text-danger">· {b.errors} 错</span>}
        </td>
        <td className="py-1.5 text-center">
          <TtftPill ms={b.avgTtftMs} size="sm" />
        </td>
        <td className="py-1.5 text-center">
          {hitPct == null ? (
            <span className="text-[11px] text-muted-foreground">—</span>
          ) : (
            <span
              className={cn(
                "inline-flex items-center rounded-full px-1.5 py-0.5 font-medium tabular-nums",
                hitPct >= 90
                  ? "bg-success/12 text-success"
                  : hitPct >= 80
                    ? "bg-warn/14 text-warn"
                    : "bg-danger/12 text-danger",
              )}
            >
              {hitPct.toFixed(1)}%
            </span>
          )}
        </td>
        <td className="py-1.5 text-right font-mono tabular-nums">
          <span>{fmtTokens(totalTokens)}</span>
          <span className="ml-1 text-[10px] text-muted-foreground">
            {fmtTokens(b.inputTokens)}/{fmtTokens(b.outputTokens)}
          </span>
        </td>
        <td className="py-1.5 text-right font-mono tabular-nums">
          {fmtSpeed(b.tokensPerSec)}
        </td>
        <td className="py-1.5 text-right font-mono tabular-nums">
          {fmtCostSplit(b.costUsd, b.costCny)}
        </td>
      </tr>
      {open && (
        <tr>
          <td colSpan={8} className="bg-accent/15 px-1 pb-1.5 pt-0.5">
            {loading && (
              <div className="py-1.5 text-[10.5px] text-muted-foreground">读取调用明细…</div>
            )}
            {!loading && calls.length === 0 && (
              <div className="py-1.5 text-[10.5px] text-muted-foreground">该时段没有调用</div>
            )}
            {!loading && calls.length > 0 && (
              <div className="max-h-[260px] overflow-y-auto">
                <table className="w-full text-[10.5px]">
                  <thead>
                    <tr className="text-[10px] text-muted-foreground">
                      <th className="w-[64px] py-1 text-left font-normal">时间</th>
                      <th className="py-1 text-left font-normal">模型</th>
                      <th className="w-[48px] py-1 text-left font-normal">状态</th>
                      <th className="w-[56px] py-1 text-center font-normal">首字</th>
                      <th className="w-[64px] py-1 text-right font-normal">解码速度</th>
                      <th className="w-[120px] py-1 text-right font-normal">Tokens 入/出/缓</th>
                      <th className="w-[80px] py-1 text-right font-normal">费用</th>
                    </tr>
                  </thead>
                  <tbody>
                    {calls.map((c) => (
                      <tr key={c.id} className="border-t border-border/30">
                        <td className="py-1 font-mono tabular-nums">{clockLabel(c.startedAt)}</td>
                        <td className="truncate py-1 font-mono" title={c.model}>
                          {c.model}
                        </td>
                        <td className="py-1">
                          <span
                            className={cn(
                              c.status === "completed"
                                ? "text-muted-foreground"
                                : c.status === "error"
                                  ? "text-danger"
                                  : "text-warn",
                            )}
                            title={c.errorMessage ?? c.status}
                          >
                            {c.status === "completed"
                              ? "完成"
                              : c.status === "error"
                                ? "失败"
                                : c.status === "cancelled"
                                  ? "取消"
                                  : c.status}
                          </span>
                        </td>
                        <td className="py-1 text-center">
                          <TtftPill ms={c.ttftMs} size="sm" />
                        </td>
                        <td className="py-1 text-right font-mono tabular-nums">
                          {fmtSpeed(c.decodeTokensPerSec)}
                        </td>
                        <td className="py-1 text-right font-mono tabular-nums">
                          {fmtTokens(c.inputTokens)}/{fmtTokens(c.outputTokens)}/{fmtTokens(c.cacheReadTokens)}
                        </td>
                        <td className="py-1 text-right font-mono tabular-nums">
                          {fmtCostSplit(c.costUsd, c.costCny)}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
                {calls.length >= 2000 && (
                  <div className="pt-1 text-[10px] text-muted-foreground">
                    仅显示该时段前 2000 条调用
                  </div>
                )}
              </div>
            )}
          </td>
        </tr>
      )}
    </>
  );
}
