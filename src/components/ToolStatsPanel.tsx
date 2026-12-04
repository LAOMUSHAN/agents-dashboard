import type { ToolStat } from "../../shared/types";
import { fmtDuration, fmtNumber, fmtPercent } from "../format";
import { Panel } from "./ui/panel";
import { Hint, HintText } from "./ui/hint";
import { StatBadge } from "./ui/stat-badge";
import { SourceBadge } from "./SourceBadge";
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

export function ToolStatsPanel({
  stats,
  partialCancelled = false,
}: {
  stats: ToolStat[];
  /** DSH 不记录工具取消状态；为 true 时 DSH 行的「取消」显示 — 而不是 0 */
  partialCancelled?: boolean;
}) {
  // 第一名的调用量作为比例条的满格基准
  const maxCalls = stats[0]?.calls ?? 0;
  return (
    <Panel title="工具调用统计" sub={`${fmtNumber(stats.length)} 种工具`}>
      <div className="overflow-x-auto">
        <table className={TABLE_BASE}>
          <thead className={THEAD_PLAIN}>
            <tr>
              <th className={cn(TH_BASE, "text-left")}>工具</th>
              <th className={TH_NUM}>调用</th>
              <th className={TH_NUM}>取消</th>
              <th className={TH_NUM}>错误</th>
              <th className={TH_NUM}>错误率</th>
              <th className={TH_NUM}>平均耗时</th>
              <th className={TH_NUM}>最大耗时</th>
            </tr>
          </thead>
          <tbody>
            {stats.map((t) => (
              <tr key={`${t.source}:${t.toolName}`} className={TR_ROW}>
                <td className={cn(TD_BASE, "relative")}>
                  <div
                    aria-hidden
                    className="absolute inset-y-1 left-2 rounded-sm bg-clay-soft"
                    style={{ width: `${maxCalls ? (t.calls / maxCalls) * 92 : 0}%` }}
                  />
                  <span className="relative font-mono text-[11px]">{t.toolName}</span>
                  <SourceBadge source={t.source} className="relative ml-1.5" />
                </td>
                <td className={TD_NUM}>{fmtNumber(t.calls)}</td>
                <td className={cn(TD_NUM, "text-muted-foreground")}>
                  {partialCancelled && (t.source === "dsh" || t.source === "codex" || t.source === "hermes" || t.source === "mimo") ? (
                    <Hint
                      className="w-[220px]"
                      content={
                        <HintText>
                          {t.source === "codex"
                            ? "Codex"
                            : t.source === "hermes"
                              ? "Hermes"
                              : t.source === "mimo"
                                ? "MiMo"
                                : "DSH"}{" "}
                          日志不记录工具取消状态
                        </HintText>
                      }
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
            ))}
            {stats.length === 0 && (
              <tr>
                <td colSpan={7} className="px-2 py-8 text-center text-[13px] text-muted-foreground">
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

