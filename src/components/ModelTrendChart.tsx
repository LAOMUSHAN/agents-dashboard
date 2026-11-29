import { useMemo } from "react";
import type { ModelStat, ModelTrendPoint } from "../../shared/types";
import { TrendBarChart, type TrendDatum } from "./TrendBarChart";

export function ModelTrendChart({
  points,
  models,
}: {
  points: ModelTrendPoint[];
  models?: ModelStat[];
}) {
  const data = useMemo<TrendDatum[]>(
    () => points.map((p) => ({ bucket: p.bucket, values: p.models })),
    [points],
  );

  // 为每个模型寻找区间内 Token 占比最高的主来源，使堆叠柱采用对应 Agent 同色系阶梯
  const sourceByModel = useMemo(() => {
    const best = new Map<string, { source: string; tokens: number }>();
    for (const m of models ?? []) {
      const tokens = m.inputTokens + m.outputTokens;
      const cur = best.get(m.modelId);
      if (!cur || tokens > cur.tokens) {
        best.set(m.modelId, { source: m.source, tokens });
      }
    }
    const out = new Map<string, string>();
    for (const [id, v] of best) out.set(id, v.source);
    return out;
  }, [models]);

  return (
    <TrendBarChart
      title="模型用量趋势"
      points={data}
      nameOf={(name) => name}
      sourceOf={models && models.length > 0 ? (id) => sourceByModel.get(id) : undefined}
    />
  );
}
