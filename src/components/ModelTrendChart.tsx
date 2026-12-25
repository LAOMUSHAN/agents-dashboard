import { useCallback, useMemo, useState } from "react";
import type { ModelStat, ModelTrendPoint, TrendGranularity } from "../../shared/types";
import { api } from "../api";
import type { DashboardRequest } from "../data/requests";
import { aggregateModelTrendPoints, normalizeModelKey } from "../lib/modelNormalize";
import type { RequestLogDrillFilter } from "./RequestLog";
import { TrendBarChart, type TrendDatum } from "./TrendBarChart";
import { Segmented } from "./ui/segmented";

export type ModelGroupingMode = "raw" | "grouped";

const GROUPING_OPTIONS: { value: ModelGroupingMode; label: string; title: string }[] = [
  { value: "raw", label: "原始", title: "按原始调用模型名展示，不合并" },
  { value: "grouped", label: "聚合", title: "同名模型全聚合（跨供应商前缀、大小写、免费与推理档位后缀）" },
];

export function ModelTrendChart({
  points,
  models,
  request,
  dataUpdatedAt,
  grouping: controlledGrouping,
  onGroupingChange,
  onDrillToLog,
}: {
  points: ModelTrendPoint[];
  models?: ModelStat[];
  request?: DashboardRequest;
  dataUpdatedAt?: number;
  grouping?: ModelGroupingMode;
  onGroupingChange?: (next: ModelGroupingMode) => void;
  onDrillToLog?: (filter: RequestLogDrillFilter) => void;
}) {
  const [internalGrouping, setInternalGrouping] = useState<ModelGroupingMode>("grouped");
  const grouping = controlledGrouping ?? internalGrouping;

  const setGrouping = (next: ModelGroupingMode) => {
    setInternalGrouping(next);
    onGroupingChange?.(next);
  };

  const data = useMemo<TrendDatum[]>(
    () => points.map((p) => ({ bucket: p.bucket, values: p.models })),
    [points],
  );

  // 为每个模型（原始模式与聚合模式各一份）寻找区间内 Token 占比最高的主来源，使堆叠柱采用对应 Agent 同色系阶梯
  const { sourceByRaw, sourceByCanonical } = useMemo(() => {
    const rawBest = new Map<string, { source: string; tokens: number }>();
    const canonBySource = new Map<string, Map<string, number>>();
    for (const m of models ?? []) {
      const tokens = m.inputTokens + m.outputTokens;
      const curRaw = rawBest.get(m.modelId);
      if (!curRaw || tokens > curRaw.tokens) {
        rawBest.set(m.modelId, { source: m.source, tokens });
      }
      const cKey = normalizeModelKey(m.modelId);
      let sMap = canonBySource.get(cKey);
      if (!sMap) {
        sMap = new Map<string, number>();
        canonBySource.set(cKey, sMap);
      }
      sMap.set(m.source, (sMap.get(m.source) ?? 0) + tokens);
    }

    const rawOut = new Map<string, string>();
    for (const [id, v] of rawBest) rawOut.set(id, v.source);

    const canonOut = new Map<string, string>();
    for (const [cKey, sMap] of canonBySource) {
      let bestSrc = "";
      let bestTok = -1;
      for (const [src, tok] of sMap) {
        if (tok > bestTok) {
          bestTok = tok;
          bestSrc = src;
        }
      }
      if (bestSrc) canonOut.set(cKey, bestSrc);
    }

    return { sourceByRaw: rawOut, sourceByCanonical: canonOut };
  }, [models]);

  const fetchByGranularity = useCallback(
    async (req: DashboardRequest, grain: TrendGranularity): Promise<TrendDatum[]> => {
      const rows = await api.modelTrend(req.range, req.source, grain, req.dataScope);
      return rows.map((p) => ({ bucket: p.bucket, values: p.models }));
    },
    [],
  );

  const transformPoints = useMemo(
    () => (grouping === "grouped" ? aggregateModelTrendPoints : undefined),
    [grouping],
  );

  const sourceOf = useMemo(() => {
    if (!models || models.length === 0) return undefined;
    return grouping === "grouped"
      ? (id: string) => sourceByCanonical.get(id)
      : (id: string) => sourceByRaw.get(id);
  }, [models, grouping, sourceByCanonical, sourceByRaw]);

  return (
    <TrendBarChart
      title="模型用量趋势"
      queryKind="modelTrend"
      points={data}
      nameOf={(name) => name}
      sourceOf={sourceOf}
      request={request}
      dataUpdatedAt={dataUpdatedAt}
      fetchByGranularity={fetchByGranularity}
      transformPoints={transformPoints}
      showTtft
      showHitRate
      onDrillToLog={onDrillToLog}
      extraActions={
        <Segmented value={grouping} options={GROUPING_OPTIONS} onChange={setGrouping} />
      }
    />
  );
}
