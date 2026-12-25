import { useEffect, useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import type { DataScope, LiveStatePayload, SourceFilter } from "../../shared/types";
import { api } from "../api";

/** 活跃线程存在时的运行态刷新周期（秒） */
export const LIVE_ACTIVE_INTERVAL_SEC = 2;
/** 空闲时的轻量探测周期（秒）：只负责尽快发现新任务，重聚合数据仍跟随 refreshSec */
export const LIVE_IDLE_INTERVAL_SEC = 5;
/** 活跃消失后保持快档的迟滞时长，避免工具间隙/子智能体切换导致来回抖动 */
const LIVE_HYSTERESIS_MS = 60_000;

export function isLiveStateActive(data: LiveStatePayload | undefined): boolean {
  if (!data) return false;
  return (
    (data.liveSummary?.totalActiveThreads ?? 0) > 0 ||
    (data.tokenRate?.inFlightRequests ?? 0) > 0
  );
}

/**
 * 运行态轻量心跳：实时 Token 速度 + 活跃线程汇总。
 *
 * 与重聚合仪表盘（refreshSec，默认/当前 30 秒）完全解耦：
 * - 有活跃线程 / 在途请求：2 秒刷新；
 * - 空闲：5 秒轻量探测（仅运行态快照，不重算面板、不扫 NAS Others）；
 * - 活跃结束后保持 2 秒快档 60 秒再回落；
 * - 隐藏到托盘由 enabled=false 停掉，唤回时由外部 invalidate 补一次。
 */
export function useLiveStateQuery(options: {
  source: SourceFilter;
  dataScope: DataScope;
  rateWindowSec: number;
  rateWindowAuto: boolean;
  enabled: boolean;
}) {
  const { source, dataScope, rateWindowSec, rateWindowAuto, enabled } = options;
  const fastUntilRef = useRef(0);
  const [fast, setFast] = useState(false);

  const query = useQuery({
    queryKey: ["dashboard", "liveState", source, dataScope, rateWindowSec, rateWindowAuto],
    queryFn: () => api.liveState(source, rateWindowSec, rateWindowAuto, dataScope),
    enabled,
    refetchInterval: (q) => {
      if (!enabled) return false;
      const data = q.state.data as LiveStatePayload | undefined;
      if (isLiveStateActive(data)) {
        fastUntilRef.current = Date.now() + LIVE_HYSTERESIS_MS;
      }
      return Date.now() < fastUntilRef.current
        ? LIVE_ACTIVE_INTERVAL_SEC * 1000
        : LIVE_IDLE_INTERVAL_SEC * 1000;
    },
    refetchIntervalInBackground: true,
    refetchOnWindowFocus: false,
  });

  useEffect(() => {
    const data = query.data;
    if (!data) return;
    if (isLiveStateActive(data)) fastUntilRef.current = Date.now() + LIVE_HYSTERESIS_MS;
    const nextFast = Date.now() < fastUntilRef.current;
    setFast((prev) => (prev === nextFast ? prev : nextFast));
  }, [query.data]);

  return {
    ...query,
    active: isLiveStateActive(query.data),
    intervalSec: fast ? LIVE_ACTIVE_INTERVAL_SEC : LIVE_IDLE_INTERVAL_SEC,
  };
}
