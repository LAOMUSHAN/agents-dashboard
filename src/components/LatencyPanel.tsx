import { useMemo, useState } from "react";
import type { LatencyStat } from "../../shared/types";
import { fmtDuration, fmtNumber, fmtSpeed } from "../format";
import { Panel } from "./ui/panel";
import { TtftPill } from "./ui/data-viz";
import { Hint, HintText } from "./ui/hint";
import { SearchInput } from "./ui/search-input";
import { SourceDot } from "./SourceBadge";
import {
  EmptyDash,
  SortableTh,
  TABLE_BASE,
  TD_BASE,
  TD_NUM,
  THEAD_PLAIN,
  TH_BASE,
  TR_ROW,
} from "./ui/data-table";
import { cn } from "@/lib/utils";

type SortKey = "requests" | "avgMs" | "p50Ms" | "p95Ms" | "ttftP50Ms" | "decodeTokensPerSec";

const DEFAULT_VISIBLE = 15;

/**
 * 模型延迟：紧凑可排序对比表（替代原先全量 115 张卡片造成的万像素滚动）。
 * 默认展示 TOP 15，支持按模型名搜索与点击列头排序。
 */
export function LatencyPanel({
  stats,
  capabilities = [],
}: {
  stats: LatencyStat[];
  capabilities?: string[];
}) {
  const [search, setSearch] = useState("");
  const [sortKey, setSortKey] = useState<SortKey>("requests");
  const [sortDir, setSortDir] = useState<"asc" | "desc">("desc");
  const [showAll, setShowAll] = useState(false);

  const hasAgTiming =
    capabilities.includes("antigravityTiming") || stats.some((m) => m.source === "antigravity");
  const hasHermes = capabilities.includes("hermesSessionLevel");
  const subParts = [`${fmtNumber(stats.length)} 个模型 · 端到端与首字分位`];
  if (hasAgTiming) subParts.push("Antigravity 首字含思考段");
  if (hasHermes) subParts.push("Hermes 会话级不计单次分位");

  const toggleSort = (k: SortKey) => {
    if (sortKey === k) setSortDir((d) => (d === "desc" ? "asc" : "desc"));
    else {
      setSortKey(k);
      setSortDir("desc");
    }
  };

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    const list = q
      ? stats.filter(
          (m) => m.modelId.toLowerCase().includes(q) || m.source.toLowerCase().includes(q),
        )
      : [...stats];
    list.sort((a, b) => {
      const av = a[sortKey] ?? -1;
      const bv = b[sortKey] ?? -1;
      return sortDir === "desc" ? bv - av : av - bv;
    });
    return list;
  }, [stats, search, sortKey, sortDir]);

  const visible = showAll || search.trim() ? filtered : filtered.slice(0, DEFAULT_VISIBLE);
  const hiddenCount = filtered.length - visible.length;

  const actions =
    stats.length > 6 ? (
      <SearchInput
        value={search}
        onChange={setSearch}
        placeholder="筛选模型…"
        className="w-[148px]"
        clearLabel="清空模型筛选"
      />
    ) : undefined;

  return (
    <Panel title="模型延迟" sub={subParts.join(" · ")} actions={actions}>
      {filtered.length === 0 ? (
        <div className="px-2 py-10 text-center text-[13px] text-muted-foreground">
          {search ? "没有匹配的模型" : "该时间范围内没有数据"}
        </div>
      ) : (
        <>
          <div className="overflow-x-auto">
            <table className={TABLE_BASE}>
              <thead className={THEAD_PLAIN}>
                <tr>
                  <th className={cn(TH_BASE, "text-left")}>模型</th>
                  <SortableTh col="requests" activeCol={sortKey} dir={sortDir} onSort={toggleSort}>
                    请求
                  </SortableTh>
                  <SortableTh col="p50Ms" activeCol={sortKey} dir={sortDir} onSort={toggleSort}>
                    P50
                  </SortableTh>
                  <SortableTh col="p95Ms" activeCol={sortKey} dir={sortDir} onSort={toggleSort}>
                    P95
                  </SortableTh>
                  <SortableTh col="ttftP50Ms" activeCol={sortKey} dir={sortDir} onSort={toggleSort}>
                    首字 P50
                  </SortableTh>
                  <SortableTh
                    col="decodeTokensPerSec"
                    activeCol={sortKey}
                    dir={sortDir}
                    onSort={toggleSort}
                  >
                    解码
                  </SortableTh>
                </tr>
              </thead>
              <tbody>
                {visible.map((m) => (
                  <tr key={`${m.source}:${m.modelId}`} className={TR_ROW}>
                    <td className={cn(TD_BASE, "max-w-[200px]")}>
                      <div className="flex min-w-0 items-center gap-1.5">
                        <SourceDot source={m.source} active className="shrink-0" />
                        <span className="min-w-0 truncate font-mono text-[11px]" title={m.modelId}>
                          {m.modelId}
                        </span>
                      </div>
                    </td>
                    <td className={cn(TD_NUM, "text-muted-foreground")}>{fmtNumber(m.requests)}</td>
                    <td className={TD_NUM}>
                      <Hint
                        align="end"
                        openDelay={180}
                        className="w-[180px]"
                        content={<HintText title="端到端均值">平均耗时 {fmtDuration(m.avgMs)}</HintText>}
                      >
                        <span className="block w-full text-right">{fmtDuration(m.p50Ms)}</span>
                      </Hint>
                    </td>
                    <td className={cn(TD_NUM, "text-muted-foreground")}>{fmtDuration(m.p95Ms)}</td>
                    <td className={cn(TD_NUM, "text-muted-foreground")}>
                      {m.ttftP50Ms != null ? (
                        m.ttftP95Ms != null ? (
                          <Hint
                            align="end"
                            openDelay={180}
                            className="w-[180px]"
                            content={
                              <HintText title="首字 P95">首字 P95：{fmtDuration(m.ttftP95Ms)}</HintText>
                            }
                          >
                            <span className="flex w-full justify-end">
                              <TtftPill ms={m.ttftP50Ms} label={fmtDuration(m.ttftP50Ms)} />
                            </span>
                          </Hint>
                        ) : (
                          <TtftPill ms={m.ttftP50Ms} label={fmtDuration(m.ttftP50Ms)} />
                        )
                      ) : (
                        <EmptyDash />
                      )}
                    </td>
                    <td className={TD_NUM}>
                      {m.decodeTokensPerSec != null ? (
                        m.tokensPerSec != null ? (
                          <Hint
                            align="end"
                            openDelay={180}
                            className="w-[190px]"
                            content={
                              <HintText title="总速度">
                                总速度 {fmtSpeed(m.tokensPerSec)} tok/s（含首字等待）
                              </HintText>
                            }
                          >
                            <span className="block w-full text-right">
                              {fmtSpeed(m.decodeTokensPerSec)}
                            </span>
                          </Hint>
                        ) : (
                          fmtSpeed(m.decodeTokensPerSec)
                        )
                      ) : (
                        <EmptyDash />
                      )}
                    </td>
                  </tr>
                ))}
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
                展开其余 {fmtNumber(hiddenCount)} 个模型
              </button>
            </div>
          )}
          {showAll && filtered.length > DEFAULT_VISIBLE && !search.trim() && (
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
        </>
      )}
    </Panel>
  );
}
