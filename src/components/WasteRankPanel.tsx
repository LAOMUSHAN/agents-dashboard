import { useMemo, useState } from "react";
import type { ModelStat, ProjectStat, ProviderStat } from "../../shared/types";
import { cn } from "@/lib/utils";
import { fmtPercent, fmtTokens } from "../format";
import { Panel } from "./ui/panel";
import type { RequestLogDrillFilter } from "./RequestLog";
import { Segmented } from "./ui/segmented";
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

type Dim = "project" | "model" | "provider";

const DIMS: { value: Dim; label: string }[] = [
  { value: "project", label: "项目" },
  { value: "model", label: "模型" },
  { value: "provider", label: "供应商" },
];

type WasteRow = {
  name: string;
  /** 钻取到请求日志用的原始目录或模型名 */
  filterValue: string;
  /** 真实未命中输入 Token = max(0, inputTokens - cacheReadTokens) + cacheCreateTokens */
  uncachedTokens: number;
  hitRate: number | null;
  missShare: number;
  inputTokens: number;
  outputTokens: number;
};

function toRow(
  name: string,
  filterValue: string,
  inputTokens: number,
  outputTokens: number,
  cacheReadTokens: number,
  cacheWriteTokens: number,
): WasteRow | null {
  if (inputTokens <= 0 && outputTokens <= 0) return null;
  const promptTotal = inputTokens + cacheWriteTokens;
  const hitRate = promptTotal > 0 ? cacheReadTokens / promptTotal : null;
  const uncachedTokens = Math.max(0, inputTokens - cacheReadTokens) + Math.max(0, cacheWriteTokens);
  const missShare = promptTotal > 0 ? uncachedTokens / promptTotal : 0;
  return {
    name,
    filterValue,
    uncachedTokens,
    hitRate,
    missShare,
    inputTokens,
    outputTokens,
  };
}

/** 按真实未命中输入规模与命中率给出可执行建议 */
function suggest(r: WasteRow): { text: string; tone: "warn" | "info" } {
  if (r.hitRate != null && r.hitRate < 0.7 && r.uncachedTokens >= 1_000_000) {
    return { text: "高未命中量：稳定系统前缀、减少会话中途变更上下文", tone: "warn" };
  }
  if (r.hitRate != null && r.hitRate < 0.5) {
    return { text: "命中率偏低：检查短会话频开或提示词前缀抖动", tone: "warn" };
  }
  if (r.uncachedTokens >= 10_000_000) {
    return { text: "未命中绝对量较高：可拆分高频上下文或压缩长工具输出", tone: "info" };
  }
  return { text: "缓存复用良好，无需特别处理", tone: "info" };
}

export function WasteRankPanel({
  projects,
  models,
  providers,
  onDrillToLog,
}: {
  projects: ProjectStat[];
  models: ModelStat[];
  providers: ProviderStat[];
  onDrillToLog?: (filter: RequestLogDrillFilter) => void;
}) {
  const [dim, setDim] = useState<Dim>("project");

  const rows = useMemo<WasteRow[]>(() => {
    const sumBy = <T,>(
      items: T[],
      key: (x: T) => string,
      val: (x: T) => { input: number; output: number; cache: number; cacheWrite: number },
    ) => {
      const map = new Map<
        string,
        { input: number; output: number; cache: number; cacheWrite: number }
      >();
      for (const it of items) {
        const k = key(it);
        const v = val(it);
        const cur = map.get(k) ?? { input: 0, output: 0, cache: 0, cacheWrite: 0 };
        cur.input += v.input;
        cur.output += v.output;
        cur.cache += v.cache;
        cur.cacheWrite += v.cacheWrite;
        map.set(k, cur);
      }
      return [...map.entries()].map(([k, v]) =>
        toRow(k, k, v.input, v.output, v.cache, v.cacheWrite),
      );
    };
    const list =
      dim === "project"
        ? projects.map((p) =>
            toRow(
              p.name || p.directory || "(无目录)",
              p.directory || p.name,
              p.inputTokens,
              p.outputTokens,
              p.cacheReadTokens,
              p.cacheCreateTokens,
            ),
          )
        : dim === "model"
          ? sumBy(models, (m) => m.modelId, (m) => ({
              input: m.inputTokens,
              output: m.outputTokens,
              cache: m.cacheReadTokens,
              cacheWrite: m.cacheCreateTokens,
            }))
          : sumBy(providers, (p) => p.name, (p) => ({
              input: p.inputTokens,
              output: p.outputTokens,
              cache: p.cacheReadTokens,
              cacheWrite: p.cacheCreateTokens,
            }));
    return list
      .filter((r): r is WasteRow => r != null && r.uncachedTokens > 0)
      .sort((a, b) => b.uncachedTokens - a.uncachedTokens)
      .slice(0, 10);
  }, [dim, projects, models, providers]);

  const max = rows[0]?.uncachedTokens ?? 0;

  return (
    <Panel
      title="未命中成本排行"
      sub="按真实未命中输入量排序 · TOP 10"
      actions={<Segmented value={dim} options={DIMS} onChange={setDim} />}
    >
      <div className="overflow-x-auto">
        <table className={TABLE_BASE}>
          <thead className={THEAD_PLAIN}>
            <tr>
              <th className={cn(TH_BASE, "text-left")}>名称</th>
              <th className={cn(TH_NUM, "w-44")}>未命中输入</th>
              <th className={TH_NUM}>命中率</th>
              <th className={TH_NUM}>总输入</th>
              <th className={TH_NUM}>输出</th>
              <th className={cn(TH_BASE, "text-left")}>建议</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((r) => {
              const canDrill = Boolean(onDrillToLog && (dim === "project" || dim === "model") && r.filterValue);
              return (
                <tr
                  key={r.name}
                  className={cn(TR_ROW, canDrill && "cursor-pointer")}
                  onClick={() => {
                    if (!canDrill || !onDrillToLog) return;
                    if (dim === "project") {
                      onDrillToLog({
                        project: r.filterValue,
                        projectLabel: r.name,
                        label: `项目：${r.name}`,
                      });
                    } else if (dim === "model") {
                      onDrillToLog({
                        models: [r.filterValue],
                        modelLabel: r.name,
                        label: `模型：${r.name}`,
                      });
                    }
                  }}
                >
                  <td className={cn(TD_BASE, "max-w-52 truncate font-mono text-[11.5px]")} title={r.name}>
                    {r.name}
                  </td>
                  <td className={TD_BASE}>
                    <div className="flex items-center justify-end gap-2">
                      <div className="h-1.5 w-20 overflow-hidden rounded-full bg-muted" aria-hidden>
                        <div
                          className={cn(
                            "h-full rounded-full",
                            r.hitRate != null && r.hitRate < 0.7
                              ? "bg-danger"
                              : r.missShare > 0.15
                                ? "bg-warn"
                                : "bg-clay",
                          )}
                          style={{ width: `${max ? (r.uncachedTokens / max) * 100 : 0}%` }}
                        />
                      </div>
                      <span className="w-16 text-right text-[12px] font-medium tabular-nums">
                        {fmtTokens(r.uncachedTokens)}
                      </span>
                    </div>
                  </td>
                  <td className={cn(TD_NUM, "text-muted-foreground")}>
                    {r.hitRate == null ? <EmptyDash /> : fmtPercent(r.hitRate * 100, 100)}
                  </td>
                  <td className={TD_NUM}>{fmtTokens(r.inputTokens)}</td>
                  <td className={TD_NUM}>{fmtTokens(r.outputTokens)}</td>
                  <td className={cn(TD_BASE, "whitespace-normal text-muted-foreground")}>
                    <span
                      className={
                        suggest(r).tone === "warn" ? "text-warn" : "text-muted-foreground"
                      }
                    >
                      {suggest(r).text}
                    </span>
                  </td>
                </tr>
              );
            })}
            {rows.length === 0 && (
              <tr>
                <td colSpan={6} className="px-2 py-8 text-center text-[13px] text-muted-foreground">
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

