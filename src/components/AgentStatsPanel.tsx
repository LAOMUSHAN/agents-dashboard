import type { AgentStat } from "../../shared/types";
import { fmtNumber, fmtSpeed, fmtTokens } from "../format";
import { ErrorPill, TtftPill } from "./ui/data-viz";
import { Panel } from "./ui/panel";
import { StatBadge } from "./ui/stat-badge";
import { SourceBadge } from "./SourceBadge";
import {
  EmptyDash,
  TABLE_BASE,
  TD_BASE,
  TD_CODE,
  TD_NUM,
  THEAD_PLAIN,
  TH_BASE,
  TH_NUM,
  TR_ROW,
  TableEmpty,
} from "./ui/data-table";
import { cn } from "@/lib/utils";

/** 代理展示名:去掉 zcode- 前缀,空值归为"未记录" */
function agentLabel(agent: string | null): string {
  return agent?.replace(/^zcode-/, "") ?? "未记录";
}

/** 主会话标识:general-purpose 之外的未知代理统一展示原名,主代理 high-light */
function isMain(agent: string | null): boolean {
  return agent == null || agent === "main" || agent === "zcode-main";
}

export function AgentStatsPanel({ stats }: { stats: AgentStat[] }) {
  const maxRequests = stats[0]?.requests ?? 0;
  const totalRequests = stats.reduce((s, a) => s + a.requests, 0);
  return (
    <Panel
      title="代理工作流对比"
      sub={`${fmtNumber(stats.length)} 类代理 · ${fmtNumber(totalRequests)} 次调用`}
    >
      <div className="overflow-x-auto">
        <table className={TABLE_BASE}>
          <thead className={THEAD_PLAIN}>
            <tr>
              <th className={cn(TH_BASE, "text-left")}>代理</th>
              <th className={TH_NUM}>调用</th>
              <th className={TH_NUM}>会话</th>
              <th className={TH_NUM}>输入</th>
              <th className={TH_NUM}>输出</th>
              <th className={TH_NUM}>缓存读</th>
              <th className={TH_NUM}>总速度</th>
              <th className={TH_NUM}>解码速度</th>
              <th className={cn(TH_BASE, "text-center")}>首字</th>
              <th className={cn(TH_BASE, "text-center")}>报错</th>
            </tr>
          </thead>
          <tbody>
            {stats.map((a) => (
              <tr key={`${a.source}:${a.agent ?? "__none__"}`} className={TR_ROW}>
                <td className={cn(TD_BASE, "relative")}>
                  <div
                    aria-hidden
                    className="absolute inset-y-1 left-2 rounded-sm bg-clay-soft"
                    style={{ width: `${maxRequests ? (a.requests / maxRequests) * 92 : 0}%` }}
                  />
                  <span className={cn("relative", TD_CODE, isMain(a.agent) && "font-medium")}>
                    {agentLabel(a.agent)}
                  </span>
                  <SourceBadge source={a.source} className="relative ml-1.5" />
                  {isMain(a.agent) && <StatBadge tone="info" className="relative ml-1.5">主</StatBadge>}
                </td>
                <td className={TD_NUM}>{fmtNumber(a.requests)}</td>
                <td className={cn(TD_NUM, "text-muted-foreground")}>{fmtNumber(a.sessions)}</td>
                <td className={TD_NUM}>{fmtTokens(a.inputTokens)}</td>
                <td className={TD_NUM}>{fmtTokens(a.outputTokens)}</td>
                <td className={cn(TD_NUM, "text-muted-foreground")}>{fmtTokens(a.cacheReadTokens)}</td>
                <td className={TD_NUM}>{fmtSpeed(a.tokensPerSec)}</td>
                <td className={TD_NUM}>{fmtSpeed(a.decodeTokensPerSec)}</td>
                <td className={cn(TD_BASE, "text-center")}>
                  <TtftPill ms={a.avgTtftMs} />
                </td>
                <td className={cn(TD_BASE, "text-center")}>
                  {a.errors ? <ErrorPill count={a.errors} /> : <EmptyDash />}
                </td>
              </tr>
            ))}
            {stats.length === 0 && <TableEmpty colSpan={10}>该时间范围内没有数据</TableEmpty>}
          </tbody>
        </table>
      </div>
    </Panel>
  );
}
