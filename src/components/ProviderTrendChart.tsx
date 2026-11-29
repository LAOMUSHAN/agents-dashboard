import { useMemo } from "react";
import type { ProviderStat, ProviderTrendPoint } from "../../shared/types";
import { TrendBarChart, type TrendDatum } from "./TrendBarChart";

export function ProviderTrendChart({
  points,
  names,
  providers,
}: {
  points: ProviderTrendPoint[];
  /** providerId -> 展示名(来自按供应商表格的数据) */
  names: Record<string, string>;
  providers?: ProviderStat[];
}) {
  const data = useMemo<TrendDatum[]>(
    () => points.map((p) => ({ bucket: p.bucket, values: p.providers })),
    [points],
  );

  const sourceByProvider = useMemo(() => {
    const out = new Map<string, string>();
    for (const p of providers ?? []) {
      out.set(p.providerId, p.source);
    }
    return out;
  }, [providers]);

  return (
    <TrendBarChart
      title="供应商用量趋势"
      points={data}
      nameOf={(id) => names[id] ?? id}
      sourceOf={providers && providers.length > 0 ? (id) => sourceByProvider.get(id) : undefined}
    />
  );
}
