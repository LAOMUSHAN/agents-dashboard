import { Fragment, useState } from "react";
import type { ErrorStats } from "../../shared/types";
import { fmtNumber, fmtPercent } from "../format";
import { ChevronDown, ChevronRight, PartyPopper } from "lucide-react";
import { Panel } from "./ui/panel";
import { SourceDot } from "./SourceBadge";
import {
  EmptyDash,
  TABLE_BASE,
  TD_BASE,
  TD_NUM,
  THEAD_PLAIN,
  TH_BASE,
  TH_NUM,
  TR_ROW,
} from "./ui/data-table";
import { cn } from "@/lib/utils";

const ZERO: ErrorStats = {
  total: 0,
  completed: 0,
  error: 0,
  cancelled: 0,
  cancelledByUser: 0,
  retriedRequests: 0,
  contextExceeded: 0,
  groups: [],
};

function fmtRecent(ms: number | null | undefined): string {
  if (!ms) return "";
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function Chip({
  label,
  value,
  hint,
  danger,
}: {
  label: string;
  value: string;
  hint?: string;
  danger?: boolean;
}) {
  return (
    <div className="min-w-28 flex-1 rounded-lg bg-accent/40 px-3 py-2">
      <div className="text-[11px] font-medium text-muted-foreground">{label}</div>
      <div className={"mt-0.5 text-lg font-semibold tabular-nums " + (danger ? "text-danger" : "")}>
        {value}
        {hint && <span className="ml-1.5 text-[11px] font-normal text-muted-foreground">{hint}</span>}
      </div>
    </div>
  );
}

export function ErrorPanel({ stats }: { stats: ErrorStats | null }) {
  const s = stats ?? ZERO;
  const [expandedIdx, setExpandedIdx] = useState<number | null>(null);

  return (
    <Panel title="错误与取消" sub="含所有状态的请求 · 点击错误行展开全文">
      <div className="flex flex-wrap gap-2 px-2 pb-3">
        <Chip label="总请求" value={fmtNumber(s.total)} />
        <Chip label="错误" value={fmtNumber(s.error)} hint={fmtPercent(s.error, s.total)} danger={s.error > 0} />
        <Chip label="取消" value={fmtNumber(s.cancelled)} hint={`手动 ${fmtNumber(s.cancelledByUser)}`} />
        <Chip label="触发重试" value={fmtNumber(s.retriedRequests)} />
        <Chip label="上下文超限" value={fmtNumber(s.contextExceeded)} />
      </div>
      <div className="overflow-x-auto">
        <table className={TABLE_BASE}>
          <thead className={THEAD_PLAIN}>
            <tr>
              <th className={cn(TH_BASE, "text-left")}>类型 / 归属</th>
              <th className={TH_NUM}>次数</th>
              <th className={cn(TH_BASE, "text-left")}>最近错误消息</th>
            </tr>
          </thead>
          <tbody>
            {s.groups.map((g, i) => {
              const open = expandedIdx === i;
              const sources = g.sources ?? [];
              const models = g.models ?? [];
              const labelText = [g.errorType, g.errorCode].filter(Boolean).join(" · ") || "未分类";
              return (
                <Fragment key={i}>
                  <tr
                    className={cn(TR_ROW, g.sampleMessage && "cursor-pointer", open && "bg-accent/30")}
                    onClick={() => g.sampleMessage && setExpandedIdx(open ? null : i)}
                  >
                    <td className={cn(TD_BASE, "max-w-[200px]")}>
                      <div className="flex items-center gap-1.5">
                        <span className="inline-flex w-3 shrink-0 text-muted-foreground">
                          {g.sampleMessage ? (
                            open ? <ChevronDown size={11} /> : <ChevronRight size={11} />
                          ) : null}
                        </span>
                        {sources.slice(0, 3).map((src) => (
                          <SourceDot key={src} source={src} active className="shrink-0" />
                        ))}
                        <span className="min-w-0 truncate font-mono text-[11px]" title={labelText}>
                          {labelText}
                        </span>
                      </div>
                      {(models.length > 0 || g.lastSeenAt) && (
                        <div className="mt-0.5 flex items-center gap-1.5 pl-4 text-[10px] text-muted-foreground">
                          {models[0] && (
                            <span className="max-w-[130px] truncate font-mono">
                              {models[0]}
                              {models.length > 1 ? ` +${models.length - 1}` : ""}
                            </span>
                          )}
                          {g.lastSeenAt && <span className="shrink-0 tabular-nums">{fmtRecent(g.lastSeenAt)}</span>}
                        </div>
                      )}
                    </td>
                    <td className={TD_NUM}>{fmtNumber(g.count)}</td>
                    <td
                      className={cn(TD_BASE, "max-w-0 truncate text-muted-foreground")}
                      title={g.sampleMessage ?? undefined}
                    >
                      {g.sampleMessage || <EmptyDash />}
                    </td>
                  </tr>
                  {open && g.sampleMessage && (
                    <tr className="bg-accent/15">
                      <td colSpan={3} className="px-4 py-2.5">
                        <pre className="max-h-40 overflow-auto whitespace-pre-wrap break-all rounded-md bg-background/70 p-2.5 font-mono text-[11px] leading-relaxed text-foreground/85">
                          {g.sampleMessage}
                        </pre>
                        {models.length > 1 && (
                          <div className="mt-1.5 text-[10.5px] text-muted-foreground">
                            涉及模型：{models.join("、")}
                          </div>
                        )}
                      </td>
                    </tr>
                  )}
                </Fragment>
              );
            })}
            {s.groups.length === 0 && (
              <tr>
                <td colSpan={3} className="px-2 py-8 text-center text-[13px] text-muted-foreground">
                  <span className="inline-flex items-center gap-1.5">
                    <PartyPopper size={14} />
                    没有错误记录
                  </span>
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
    </Panel>
  );
}
