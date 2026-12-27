import { describe, expect, it } from "vitest";
import type { TrendPoint, TrendSeriesValue } from "../../shared/types";
import type { ViewRequest } from "../data/requests";
import {
  bucketToTimeRange,
  inferGranularity,
  resolveGranularityConfig,
  resolveSpanDays,
  rollupTrendPoints,
} from "./trendGranularity";

function dayBucket(offset: number): string {
  const d = new Date(2026, 0, 1 + offset);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

function series(overrides: Partial<TrendSeriesValue> = {}): TrendSeriesValue {
  return {
    tokens: 0,
    cost: 0,
    tokensPerSec: null,
    decodeTokensPerSec: null,
    avgTtftMs: null,
    ...overrides,
  };
}

function point(bucket: string, overrides: Partial<TrendPoint> = {}): TrendPoint {
  return {
    bucket,
    inputTokens: 0,
    outputTokens: 0,
    cacheReadTokens: 0,
    cacheCreateTokens: 0,
    tokensPerSec: null,
    decodeTokensPerSec: null,
    cost: 0,
    ...overrides,
  };
}

const view = (patch: Partial<ViewRequest> = {}): ViewRequest => ({
  preset: "7d",
  range: {},
  customFrom: "",
  customTo: "",
  dataScope: "all",
  ...patch,
});

describe("trend bucket boundaries", () => {
  it("covers hour, day, week and month ranges", () => {
    const hour = bucketToTimeRange("2026-12-27T23:00:00");
    expect(hour?.from).toBe(new Date(2026, 11, 27, 23, 0, 0, 0).getTime());
    expect(hour?.to).toBe(new Date(2026, 11, 27, 23, 59, 59, 999).getTime());
    expect(hour?.label).toBe("12-27 23:00–24:00");

    const day = bucketToTimeRange("2026-12-27");
    expect(day?.from).toBe(new Date(2026, 11, 27, 0, 0, 0, 0).getTime());
    expect(day?.to).toBe(new Date(2026, 11, 27, 23, 59, 59, 999).getTime());

    const week = bucketToTimeRange("W2026-12-21");
    expect(week?.from).toBe(new Date(2026, 11, 21, 0, 0, 0, 0).getTime());
    expect(week?.to).toBe(new Date(2026, 11, 27, 23, 59, 59, 999).getTime());

    const month = bucketToTimeRange("2026-12");
    expect(month?.from).toBe(new Date(2026, 11, 1, 0, 0, 0, 0).getTime());
    expect(month?.to).toBe(new Date(2026, 11, 31, 23, 59, 59, 999).getTime());
  });

  it("clamps a drill range to the overlapping snapshot window", () => {
    const from = new Date(2026, 11, 27, 12, 0, 0, 0).getTime();
    const to = new Date(2026, 11, 27, 13, 0, 0, 0).getTime();
    expect(bucketToTimeRange("2026-12-27", { from, to })).toMatchObject({ from, to });
  });
});

describe("granularity selection", () => {
  it("infers granularity from bucket key shapes", () => {
    expect(inferGranularity("2026-12-27T14:00:00")).toBe("hour");
    expect(inferGranularity("2026-12-27")).toBe("day");
    expect(inferGranularity("W2026-12-21")).toBe("week");
    expect(inferGranularity("2026-12")).toBe("month");
    expect(inferGranularity(undefined)).toBe("day");
  });

  it("resolves preset and custom span days", () => {
    expect(resolveSpanDays(view({ preset: "today" }), [])).toBe(1);
    expect(resolveSpanDays(view({ preset: "7d" }), [])).toBe(7);
    expect(resolveSpanDays(view({ preset: "30d" }), [])).toBe(30);
    expect(
      resolveSpanDays(
        view({
          preset: "thisWeek",
          range: {
            from: new Date(2026, 11, 21).getTime(),
            to: new Date(2026, 11, 23).getTime(),
          },
        }),
        [],
      ),
    ).toBe(3);
    expect(resolveSpanDays(view({ preset: "custom", customFrom: "2026-12-01", customTo: "2026-12-03" }), [])).toBe(3);
    expect(resolveSpanDays(view({ preset: "all" }), [dayBucket(0), dayBucket(2)])).toBe(3);
  });

  it("keeps the 1/14/15/60/61-day option thresholds", () => {
    const options = (days: number) =>
      resolveGranularityConfig(undefined, [dayBucket(0), dayBucket(days - 1)]).options.map((o) => o.value);
    expect(options(1)).toEqual(["hour"]);
    expect(options(2)).toEqual(["hour", "day"]);
    expect(options(14)).toEqual(["hour", "day"]);
    expect(options(15)).toEqual(["day", "week"]);
    expect(options(60)).toEqual(["day", "week"]);
    expect(options(61)).toEqual(["day", "week", "month"]);
  });
});

describe("frontend rollup", () => {
  it("conserves tokens and cost while reweighting speed and source details", () => {
    const daily: TrendPoint[] = [
      point("2026-12-21", {
        inputTokens: 100,
        outputTokens: 50,
        cacheReadTokens: 25,
        cacheCreateTokens: 5,
        cost: 1,
        tokensPerSec: 100,
        decodeTokensPerSec: 50,
        speedOutputTokens: 100,
        speedDurationMs: 1000,
        bySource: { zcode: 150 },
        sources: {
          zcode: series({
            tokens: 150,
            cost: 1,
            speedOutputTokens: 100,
            speedDurationMs: 1000,
          }),
        },
      }),
      point("2026-12-22", {
        inputTokens: 200,
        outputTokens: 100,
        cacheReadTokens: 50,
        cacheCreateTokens: 10,
        cost: 2,
        tokensPerSec: 200,
        decodeTokensPerSec: 100,
        speedOutputTokens: 200,
        speedDurationMs: 1000,
        bySource: { zcode: 300 },
        sources: {
          zcode: series({
            tokens: 300,
            cost: 2,
            speedOutputTokens: 200,
            speedDurationMs: 1000,
          }),
        },
      }),
      point("2026-12-28", { inputTokens: 10, outputTokens: 5, cost: 0.1 }),
    ];

    const weekly = rollupTrendPoints(daily, "week");
    expect(weekly?.map((p) => p.bucket)).toEqual(["W2026-12-21", "W2026-12-28"]);
    const first = weekly?.[0];
    expect(first?.inputTokens).toBe(300);
    expect(first?.outputTokens).toBe(150);
    expect(first?.cost).toBe(3);
    expect(first?.tokensPerSec).toBe(150);
    expect(first?.bySource?.zcode).toBe(450);
    expect(first?.sources?.zcode.tokens).toBe(450);
    expect(first?.sources?.zcode.tokensPerSec).toBe(150);
  });

  it("returns null when input is empty or already coarse-grained", () => {
    expect(rollupTrendPoints([], "week")).toBeNull();
    expect(rollupTrendPoints([point("2026-12-21T14:00:00")], "week")).toBeNull();
  });
});
