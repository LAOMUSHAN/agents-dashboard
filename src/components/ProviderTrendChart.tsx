import { useCallback, useMemo } from "react";
import type { ProviderStat, ProviderTrendPoint, TrendGranularity } from "../../shared/types";
import { api } from "../api";
import type { DashboardRequest } from "../data/requests";
import type { RequestLogDrillFilter } from "./RequestLog";
import { TrendBarChart, type TrendDatum } from "./TrendBarChart";

export function ProviderTrendChart({
  points,
  names,
  providers,
  request,
  dataUpdatedAt,
  onDrillToLog,
}: {
  points: ProviderTrendPoint[];
  /** providerId -> 展示名(来自按供应商表格的数据) */
  names: Record<string, string>;
  providers?: ProviderStat[];
  request?: DashboardRequest;
  dataUpdatedAt?: number;
  onDrillToLog?: (filter: RequestLogDrillFilter) => void;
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

  const fetchByGranularity = useCallback(
    async (req: DashboardRequest, grain: TrendGranularity): Promise<TrendDatum[]> => {
      const rows = await api.providerTrend(req.range, req.source, grain, req.dataScope);
      return rows.map((p) => ({ bucket: p.bucket, values: p.providers }));
    },
    [],
  );

  return (
    <TrendBarChart
      title="供应商用量趋势"
      queryKind="providerTrend"
      points={data}
      nameOf={(id) => names[id] ?? id}
      sourceOf={providers && providers.length > 0 ? (id) => sourceByProvider.get(id) : undefined}
      request={request}
      dataUpdatedAt={dataUpdatedAt}
      fetchByGranularity={fetchByGranularity}
      onDrillToLog={onDrillToLog}
    />
  );
}
