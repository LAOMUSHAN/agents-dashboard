import type { TrendGranularity, TrendPoint, TrendSeriesValue } from "../../shared/types";
import type { Range } from "../api";
import type { ViewRequest } from "../data/requests";
import { DAY_MS, startOfDay } from "./day";

export interface DrillTimeRange {
  from: number;
  to: number;
  label: string;
}

export interface TimeBounds {
  from?: number;
  to?: number;
}

/** 将快照里的 Range（含 lastHours 相对窗口）解析成可用于裁切桶边界的绝对起止毫秒 */
export function resolveSnapshotBounds(
  range: Range | undefined,
  anchorMs?: number,
): TimeBounds | undefined {
  if (!range) return undefined;
  if (range.lastHours) {
    const end = anchorMs && anchorMs > 0 ? anchorMs : Date.now();
    return { from: end - range.lastHours * 3_600_000, to: end };
  }
  if (range.from == null && range.to == null) return undefined;
  return { from: range.from, to: range.to };
}

function clampBounds(start: number, end: number, clamp?: TimeBounds): { from: number; to: number } {
  if (!clamp) return { from: start, to: end };
  const f = clamp.from != null ? Math.max(start, clamp.from) : start;
  const t = clamp.to != null ? Math.min(end, clamp.to) : end;
  return f <= t ? { from: f, to: t } : { from: start, to: end };
}

/**
 * 将后端趋势桶键转换为本地时区精确闭区间 [from, to]（毫秒）与展示标签。
 * 支持：
 * - 小时桶 "YYYY-MM-DDTHH:00:00"
 * - 日桶   "YYYY-MM-DD"
 * - 周桶   "WYYYY-MM-DD"（周一 00:00 ~ 周日 23:59:59.999）
 * - 月桶   "YYYY-MM"
 */
export function bucketToTimeRange(bucket: string, clamp?: TimeBounds): DrillTimeRange | null {
  const mHour = bucket.match(/^(\d{4})-(\d{2})-(\d{2})T(\d{2}):00:00$/);
  if (mHour) {
    const y = +mHour[1];
    const mo = +mHour[2];
    const d = +mHour[3];
    const h = +mHour[4];
    const start = new Date(y, mo - 1, d, h, 0, 0, 0).getTime();
    const end = new Date(y, mo - 1, d, h, 59, 59, 999).getTime();
    const { from, to } = clampBounds(start, end, clamp);
    return {
      from,
      to,
      label: `${mHour[2]}-${mHour[3]} ${mHour[4]}:00–${pad2(h + 1)}:00`,
    };
  }

  const mWeek = bucket.match(/^W(\d{4})-(\d{2})-(\d{2})$/);
  if (mWeek) {
    const y = +mWeek[1];
    const mo = +mWeek[2];
    const d = +mWeek[3];
    const start = new Date(y, mo - 1, d, 0, 0, 0, 0).getTime();
    const endDate = new Date(y, mo - 1, d + 6, 23, 59, 59, 999);
    const { from, to } = clampBounds(start, endDate.getTime(), clamp);
    return {
      from,
      to,
      label: `${mWeek[2]}-${mWeek[3]} ~ ${pad2(endDate.getMonth() + 1)}-${pad2(endDate.getDate())}（周）`,
    };
  }

  const mDay = bucket.match(/^(\d{4})-(\d{2})-(\d{2})$/);
  if (mDay) {
    const y = +mDay[1];
    const mo = +mDay[2];
    const d = +mDay[3];
    const start = new Date(y, mo - 1, d, 0, 0, 0, 0).getTime();
    const end = new Date(y, mo - 1, d, 23, 59, 59, 999).getTime();
    const { from, to } = clampBounds(start, end, clamp);
    return {
      from,
      to,
      label: `${mDay[2]}-${mDay[3]} 全天`,
    };
  }

  const mMonth = bucket.match(/^(\d{4})-(\d{2})$/);
  if (mMonth) {
    const y = +mMonth[1];
    const mo = +mMonth[2];
    const start = new Date(y, mo - 1, 1, 0, 0, 0, 0).getTime();
    const end = new Date(y, mo, 0, 23, 59, 59, 999).getTime();
    const { from, to } = clampBounds(start, end, clamp);
    return {
      from,
      to,
      label: `${mMonth[1]}年${mo}月`,
    };
  }

  return null;
}

/** 本地日期 + 小时(0-23) → 精确 1 小时闭区间 */
export function dayHourToTimeRange(
  day: string,
  hour: number,
  clamp?: TimeBounds,
): DrillTimeRange | null {
  return bucketToTimeRange(`${day}T${pad2(hour)}:00:00`, clamp);
}

/** 本地日期 "YYYY-MM-DD" → 精确全天闭区间 */
export function dayToTimeRange(day: string, clamp?: TimeBounds): DrillTimeRange | null {
  return bucketToTimeRange(day, clamp);
}

export interface GranularityOption {
  value: TrendGranularity;
  label: string;
  title: string;
}

const OPTION_META: Record<TrendGranularity, GranularityOption> = {
  hour: { value: "hour", label: "小时", title: "按小时聚合" },
  day: { value: "day", label: "日", title: "按自然日聚合" },
  week: { value: "week", label: "周", title: "按自然周（周一起）聚合" },
  month: { value: "month", label: "月", title: "按自然月聚合" },
};

export const GRANULARITY_SUB_LABEL: Record<TrendGranularity, string> = {
  hour: "按小时",
  day: "按日",
  week: "按周",
  month: "按月",
};

/** 从桶键解析近似时间戳（ms），用于推导「全部」范围的真实跨度天数 */
function parseBucketMs(bucket: string): number | null {
  const mHour = bucket.match(/^(\d{4})-(\d{2})-(\d{2})T(\d{2}):00:00$/);
  if (mHour) {
    return new Date(+mHour[1], +mHour[2] - 1, +mHour[3], +mHour[4]).getTime();
  }
  const mDay = bucket.match(/^W?(\d{4})-(\d{2})-(\d{2})$/);
  if (mDay) {
    return new Date(+mDay[1], +mDay[2] - 1, +mDay[3]).getTime();
  }
  const mMonth = bucket.match(/^(\d{4})-(\d{2})$/);
  if (mMonth) {
    return new Date(+mMonth[1], +mMonth[2] - 1, 1).getTime();
  }
  return null;
}

/** 从桶键推断粒度 */
export function inferGranularity(bucket: string | undefined): TrendGranularity {
  if (!bucket) return "day";
  if (bucket.includes("T")) return "hour";
  if (bucket.startsWith("W")) return "week";
  if (/^\d{4}-\d{2}$/.test(bucket)) return "month";
  return "day";
}

/**
 * 计算当前快照范围的跨度天数（至少 1 天）。
 * 优先按显式 preset / custom / range 推算；「全部」按已返回桶的首尾跨度计算。
 */
export function resolveSpanDays(request: ViewRequest | undefined, buckets: readonly string[]): number {
  if (!request) {
    if (buckets.length >= 2) {
      const a = parseBucketMs(buckets[0]);
      const b = parseBucketMs(buckets[buckets.length - 1]);
      if (a != null && b != null && b >= a) {
        return Math.max(1, Math.round((b - a) / DAY_MS) + 1);
      }
    }
    return buckets[0]?.includes("T") ? 1 : Math.max(1, buckets.length);
  }

  switch (request.preset) {
    case "today":
    case "yesterday":
    case "24h":
      return 1;
    case "2d":
      return 2;
    case "thisWeek":
    case "thisMonth": {
      if (request.range.from != null) {
        const fromDay = startOfDay(request.range.from);
        const toDay = startOfDay(request.range.to ?? Date.now());
        if (toDay >= fromDay) {
          return Math.max(1, Math.round((toDay - fromDay) / DAY_MS) + 1);
        }
      }
      break;
    }
    case "7d":
      return 7;
    case "30d":
      return 30;
    case "custom": {
      if (request.customFrom && request.customTo) {
        const a = new Date(request.customFrom + "T00:00:00").getTime();
        const b = new Date(request.customTo + "T00:00:00").getTime();
        if (Number.isFinite(a) && Number.isFinite(b) && b >= a) {
          return Math.max(1, Math.round((b - a) / DAY_MS) + 1);
        }
      }
      if (request.range.from != null && request.range.to != null && request.range.to >= request.range.from) {
        return Math.max(1, Math.ceil((request.range.to - request.range.from) / DAY_MS));
      }
      break;
    }
    case "all":
      break;
  }

  // 「全部」或未完整闭合自定义范围：从数据桶反推真实跨度
  if (buckets.length >= 2) {
    const a = parseBucketMs(buckets[0]);
    const b = parseBucketMs(buckets[buckets.length - 1]);
    if (a != null && b != null && b >= a) {
      return Math.max(1, Math.round((b - a) / DAY_MS) + 1);
    }
  }
  return buckets[0]?.includes("T") ? 1 : Math.max(1, buckets.length);
}

/**
 * 上下文自适应粒度规则：
 * - ≤1 天（今天 / 昨天 / 24h / 单日自定义）：仅按小时（不显示多余切换器）
 * - 2–14 天（含近 7 天）：小时 | 日，默认日
 * - 15–60 天（含近 30 天）：日 | 周，默认日
 * - >60 天（长跨度 / 全部）：日 | 周 | 月，默认日
 *
 * 默认粒度与后端 get_dashboard 保持一致，首屏与常规刷新零额外请求。
 */
export function resolveGranularityConfig(
  request: ViewRequest | undefined,
  buckets: readonly string[],
): {
  defaultGranularity: TrendGranularity;
  options: GranularityOption[];
  spanDays: number;
} {
  const spanDays = resolveSpanDays(request, buckets);
  if (spanDays <= 1) {
    return { defaultGranularity: "hour", options: [OPTION_META.hour], spanDays };
  }
  if (spanDays <= 14) {
    return {
      defaultGranularity: "day",
      options: [OPTION_META.hour, OPTION_META.day],
      spanDays,
    };
  }
  if (spanDays <= 60) {
    return {
      defaultGranularity: "day",
      options: [OPTION_META.day, OPTION_META.week],
      spanDays,
    };
  }
  return {
    defaultGranularity: "day",
    options: [OPTION_META.day, OPTION_META.week, OPTION_META.month],
    spanDays,
  };
}

/** 周桶 "WYYYY-MM-DD" → 所在周日日期对象 */
function weekEndDate(monStr: string): Date | null {
  const m = monStr.match(/^(\d{4})-(\d{2})-(\d{2})$/);
  if (!m) return null;
  const d = new Date(+m[1], +m[2] - 1, +m[3]);
  d.setDate(d.getDate() + 6);
  return d;
}

const pad2 = (n: number) => String(n).padStart(2, "0");

/** 悬浮卡标题用的完整语义时间范围（如 "12-02 14:00–15:00" / "11-24 ~ 11-30" / "2026年12月"） */
export function fmtBucketTooltip(bucket: string): string {
  const mHour = bucket.match(/^(\d{4})-(\d{2})-(\d{2})T(\d{2}):00:00$/);
  if (mHour) {
    const endH = pad2(Number(mHour[4]) + 1);
    return `${mHour[2]}-${mHour[3]} ${mHour[4]}:00–${endH}:00`;
  }
  const mWeek = bucket.match(/^W(\d{4}-\d{2}-\d{2})$/);
  if (mWeek) {
    const end = weekEndDate(mWeek[1]);
    const startMd = mWeek[1].slice(5);
    if (end) {
      return `${startMd} ~ ${pad2(end.getMonth() + 1)}-${pad2(end.getDate())}（周）`;
    }
    return `${startMd} 当周`;
  }
  const mDay = bucket.match(/^(\d{4})-(\d{2})-(\d{2})$/);
  if (mDay) {
    return `${mDay[2]}-${mDay[3]}`;
  }
  const mMonth = bucket.match(/^(\d{4})-(\d{2})$/);
  if (mMonth) {
    return `${mMonth[1]}年${Number(mMonth[2])}月`;
  }
  return bucket;
}

/** 速度折线等纯文本 X 轴使用的紧凑刻度（小时仅显示 HH:00，跨日带月日） */
export function fmtAxisTickCompact(bucket: string, prevBucket?: string): string {
  const mHour = bucket.match(/^(\d{4})-(\d{2})-(\d{2})T(\d{2}):00:00$/);
  if (mHour) {
    const prevDay = prevBucket?.match(/^(\d{4}-\d{2}-\d{2})T/)?.[1];
    const curDay = `${mHour[1]}-${mHour[2]}-${mHour[3]}`;
    if (prevDay && prevDay !== curDay) {
      return `${Number(mHour[2])}/${Number(mHour[3])} ${mHour[4]}`;
    }
    return `${mHour[4]}:00`;
  }
  const mWeek = bucket.match(/^W(\d{4}-\d{2}-\d{2})$/);
  if (mWeek) {
    const end = weekEndDate(mWeek[1]);
    const s = `${Number(mWeek[1].slice(5, 7))}/${Number(mWeek[1].slice(8, 10))}`;
    if (end) return `${s}–${end.getMonth() + 1}/${end.getDate()}`;
    return s;
  }
  const mDay = bucket.match(/^(\d{4})-(\d{2})-(\d{2})$/);
  if (mDay) {
    return `${Number(mDay[2])}/${Number(mDay[3])}`;
  }
  const mMonth = bucket.match(/^(\d{4})-(\d{2})$/);
  if (mMonth) {
    const prevYear = prevBucket?.match(/^(\d{4})-\d{2}$/)?.[1];
    if (!prevYear || prevYear !== mMonth[1]) {
      return `${mMonth[1].slice(2)}/${Number(mMonth[2])}月`;
    }
    return `${Number(mMonth[2])}月`;
  }
  return bucket;
}

/**
 * 提取桶的「时间分段分组」信息，供统一柱图引擎在跨日 / 跨月 / 跨年边界画竖向小杠杠和日期锚标。
 */
export interface AxisBucketMeta {
  /** 主刻度短标签（小时桶为 "00"–"23"；日桶为 "12/02"；周桶为 "11/24–30"；月桶为 "12月"） */
  tick: string;
  /** 极窄槽位备选短标签（周桶如 "11/24"） */
  shortTick?: string;
  /** 分段归属键（小时桶=自然日 "2026-12-02"；日桶=自然月 "2026-12"；月桶=自然年 "2026"） */
  groupKey?: string;
  /** 分段锚标文案（小时桶="12/02"；日桶="12月"；月桶="2026"） */
  groupLabel?: string;
  /** 该分组是否代表日界（小时跨日需强调分割与日期段展示） */
  isDayGroup?: boolean;
}

export function describeAxisBucket(bucket: string): AxisBucketMeta {
  const mHour = bucket.match(/^(\d{4})-(\d{2})-(\d{2})T(\d{2}):00:00$/);
  if (mHour) {
    return {
      tick: mHour[4],
      groupKey: `${mHour[1]}-${mHour[2]}-${mHour[3]}`,
      groupLabel: `${Number(mHour[2])}/${Number(mHour[3])}`,
      isDayGroup: true,
    };
  }
  const mWeek = bucket.match(/^W(\d{4})-(\d{2})-(\d{2})$/);
  if (mWeek) {
    const startMd = `${Number(mWeek[2])}/${Number(mWeek[3])}`;
    const end = weekEndDate(`${mWeek[1]}-${mWeek[2]}-${mWeek[3]}`);
    const rangeTick = end
      ? end.getMonth() + 1 === Number(mWeek[2])
        ? `${startMd}–${end.getDate()}`
        : `${startMd}–${end.getMonth() + 1}/${end.getDate()}`
      : startMd;
    return {
      tick: rangeTick,
      shortTick: startMd,
      groupKey: `${mWeek[1]}-${mWeek[2]}`,
      groupLabel: `${Number(mWeek[2])}月`,
    };
  }
  const mDay = bucket.match(/^(\d{4})-(\d{2})-(\d{2})$/);
  if (mDay) {
    return {
      tick: `${Number(mDay[2])}/${Number(mDay[3])}`,
      shortTick: `${Number(mDay[3])}`,
      groupKey: `${mDay[1]}-${mDay[2]}`,
      groupLabel: `${Number(mDay[2])}月`,
    };
  }
  const mMonth = bucket.match(/^(\d{4})-(\d{2})$/);
  if (mMonth) {
    return {
      tick: `${Number(mMonth[2])}月`,
      groupKey: mMonth[1],
      groupLabel: `${mMonth[1]}年`,
    };
  }
  return { tick: bucket };
}

function dayBucketToCoarser(dayBucket: string, target: "week" | "month"): string | null {
  const m = dayBucket.match(/^(\d{4})-(\d{2})-(\d{2})$/);
  if (!m) return null;
  if (target === "month") return `${m[1]}-${m[2]}`;
  const d = new Date(+m[1], +m[2] - 1, +m[3]);
  const offset = (d.getDay() + 6) % 7; // 周一 = 0 .. 周日 = 6
  d.setDate(d.getDate() - offset);
  return `W${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;
}

function weightedSpeed(outputTokens: number, durationMs: number): number | null {
  return durationMs > 0 ? outputTokens / (durationMs / 1000) : null;
}

function weightedHitRate(cacheReadTokens: number, promptTokens: number): number | null {
  return promptTokens > 0 ? Math.min(100, Math.max(0, (cacheReadTokens / promptTokens) * 100)) : null;
}

function weightedFlow(outputTokens: number, activeMs: number): number | null {
  return activeMs > 0 ? outputTokens / (activeMs / 1000) : null;
}

function mergeSeriesValue(acc: TrendSeriesValue, add: TrendSeriesValue): void {
  acc.tokens += add.tokens;
  acc.cost += add.cost;
  const spOut = (acc.speedOutputTokens ?? 0) + (add.speedOutputTokens ?? 0);
  const spDur = (acc.speedDurationMs ?? 0) + (add.speedDurationMs ?? 0);
  const decOut = (acc.decodeOutputTokens ?? 0) + (add.decodeOutputTokens ?? 0);
  const decDur = (acc.decodeDurationMs ?? 0) + (add.decodeDurationMs ?? 0);
  const flowOut = (acc.flowOutputTokens ?? 0) + (add.flowOutputTokens ?? 0);
  const flowActive = (acc.flowActiveMs ?? 0) + (add.flowActiveMs ?? 0);
  const ttftSum = (acc.ttftSumMs ?? 0) + (add.ttftSumMs ?? 0);
  const ttftCnt = (acc.ttftCount ?? 0) + (add.ttftCount ?? 0);
  const cacheRead = (acc.cacheReadTokens ?? 0) + (add.cacheReadTokens ?? 0);
  const promptTok = (acc.promptTokens ?? 0) + (add.promptTokens ?? 0);
  acc.speedOutputTokens = spOut;
  acc.speedDurationMs = spDur;
  acc.decodeOutputTokens = decOut;
  acc.decodeDurationMs = decDur;
  acc.flowOutputTokens = flowOut;
  acc.flowActiveMs = flowActive;
  acc.ttftSumMs = ttftSum;
  acc.ttftCount = ttftCnt;
  acc.cacheReadTokens = cacheRead;
  acc.promptTokens = promptTok;
  acc.tokensPerSec = weightedSpeed(spOut, spDur);
  acc.decodeTokensPerSec = weightedSpeed(decOut, decDur);
  acc.flowTokensPerSec = weightedFlow(flowOut, flowActive);
  acc.avgTtftMs = ttftCnt > 0 ? Math.round(ttftSum / ttftCnt) : null;
  acc.cacheHitRate = weightedHitRate(cacheRead, promptTok);
}

/**
 * 将按日分桶的 Agent 趋势在前端直接归并成按周或按月，零后端查询、零延迟。
 * 若输入不是日桶、为空或触及后端 500 桶截断上限，则返回 null 交给后端查询兜底。
 */
export function rollupTrendPoints(
  daily: readonly TrendPoint[],
  target: "week" | "month",
): TrendPoint[] | null {
  if (daily.length === 0 || daily.length >= 500) return null;
  if (inferGranularity(daily[0].bucket) !== "day") return null;

  const map = new Map<string, TrendPoint>();
  for (const p of daily) {
    const key = dayBucketToCoarser(p.bucket, target);
    if (!key) return null;
    let cur = map.get(key);
    if (!cur) {
      cur = {
        bucket: key,
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheCreateTokens: 0,
        tokensPerSec: null,
        decodeTokensPerSec: null,
        cost: 0,
        bySource: {},
        sources: {},
        speedOutputTokens: 0,
        speedDurationMs: 0,
        decodeOutputTokens: 0,
        decodeDurationMs: 0,
      };
      map.set(key, cur);
    }
    cur.inputTokens += p.inputTokens;
    cur.outputTokens += p.outputTokens;
    cur.cacheReadTokens += p.cacheReadTokens;
    cur.cacheCreateTokens += p.cacheCreateTokens;
    cur.cost += p.cost;

    const spOut = (cur.speedOutputTokens ?? 0) + (p.speedOutputTokens ?? 0);
    const spDur = (cur.speedDurationMs ?? 0) + (p.speedDurationMs ?? 0);
    const decOut = (cur.decodeOutputTokens ?? 0) + (p.decodeOutputTokens ?? 0);
    const decDur = (cur.decodeDurationMs ?? 0) + (p.decodeDurationMs ?? 0);
    cur.speedOutputTokens = spOut;
    cur.speedDurationMs = spDur;
    cur.decodeOutputTokens = decOut;
    cur.decodeDurationMs = decDur;
    cur.tokensPerSec = weightedSpeed(spOut, spDur);
    cur.decodeTokensPerSec = weightedSpeed(decOut, decDur);

    if (p.bySource) {
      for (const [s, v] of Object.entries(p.bySource)) {
        if (v > 0) cur.bySource![s] = (cur.bySource![s] ?? 0) + v;
      }
    }
    if (p.sources) {
      for (const [s, v] of Object.entries(p.sources)) {
        let sc = cur.sources![s];
        if (!sc) {
          sc = {
            tokens: 0,
            cost: 0,
            tokensPerSec: null,
            decodeTokensPerSec: null,
            avgTtftMs: null,
            cacheHitRate: null,
            ttftSumMs: 0,
            ttftCount: 0,
            cacheReadTokens: 0,
            promptTokens: 0,
            flowOutputTokens: 0,
            flowActiveMs: 0,
          };
          cur.sources![s] = sc;
        }
        mergeSeriesValue(sc, v);
      }
    }
  }
  return [...map.values()];
}

/**
 * 将按日分桶的模型 / 供应商趋势在前端直接归并成按周或按月，零后端查询、零延迟。
 */
export function rollupTrendSeries(
  daily: readonly { bucket: string; values: Record<string, TrendSeriesValue> }[],
  target: "week" | "month",
): Array<{ bucket: string; values: Record<string, TrendSeriesValue> }> | null {
  if (daily.length === 0 || daily.length >= 500) return null;
  if (inferGranularity(daily[0].bucket) !== "day") return null;

  const map = new Map<string, { bucket: string; values: Record<string, TrendSeriesValue> }>();
  for (const p of daily) {
    const key = dayBucketToCoarser(p.bucket, target);
    if (!key) return null;
    let cur = map.get(key);
    if (!cur) {
      cur = { bucket: key, values: {} };
      map.set(key, cur);
    }
    for (const [name, v] of Object.entries(p.values)) {
      let sv = cur.values[name];
      if (!sv) {
        sv = {
          tokens: 0,
          cost: 0,
          tokensPerSec: null,
          decodeTokensPerSec: null,
          avgTtftMs: null,
          cacheHitRate: null,
          ttftSumMs: 0,
          ttftCount: 0,
          cacheReadTokens: 0,
          promptTokens: 0,
          flowOutputTokens: 0,
          flowActiveMs: 0,
        };
        cur.values[name] = sv;
      }
      mergeSeriesValue(sv, v);
    }
  }
  return [...map.values()];
}
