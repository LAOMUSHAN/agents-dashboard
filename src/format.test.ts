import { afterAll, describe, expect, it } from "vitest";
import {
  costSplitCandidates,
  fmtBucket,
  fmtCostIn,
  fmtCostSplit,
  fmtHitRate,
  fmtHitRatePct,
  fmtRate,
  fmtSpeed,
  isCnyCurrency,
  moneyRate,
  setUsdCnyRate,
} from "./format";

const initialRate = moneyRate();
afterAll(() => setUsdCnyRate(initialRate));

describe("cost and currency formatting", () => {
  it("uses each price entry's currency instead of one global display currency", () => {
    setUsdCnyRate(7.2);
    expect(isCnyCurrency("RMB")).toBe(true);
    expect(isCnyCurrency("¥")).toBe(true);
    expect(isCnyCurrency("usd")).toBe(false);
    expect(fmtCostIn(1, "cny")).toBe("¥7.20");
    expect(fmtCostIn(1, "usd")).toBe("$1.00");
    expect(fmtCostIn(1, undefined)).toBe("$1.00");
  });

  it("keeps CNY before USD and omits an empty side", () => {
    expect(fmtCostSplit(4.5, 0)).toBe("$4.50");
    expect(fmtCostSplit(0, 12.3)).toBe("¥12.30");
    expect(fmtCostSplit(4.5, 12.3)).toBe("¥12.30 · $4.50");
  });

  it("prefers full precision before compact candidates", () => {
    const candidates = costSplitCandidates(1234.56, 0);
    expect(candidates[0]).toBe("$1234.56");
    expect(candidates.at(-1)).toBe("$1K");
    expect(costSplitCandidates(0.004, 0)).toEqual(["$0.0040"]);
  });
});

describe("metric formatting", () => {
  it("counts cache write in the hit-rate denominator", () => {
    expect(fmtHitRate(500, 1000, 0)).toBe("50.0%");
    expect(fmtHitRate(100, 100, 100)).toBe("50.0%");
    expect(fmtHitRate(0, 0, 0)).toBe("-");
  });

  it("does not round 99.99% up to 100.0%", () => {
    expect(fmtHitRatePct(99.999)).toBe("99.99%");
    expect(fmtHitRatePct(100)).toBe("100.0%");
    expect(fmtHitRatePct(-1)).toBe("-");
  });

  it("formats rate without leaking raw floating point digits", () => {
    expect(fmtSpeed(50.473)).toBe("50");
    expect(fmtSpeed(99.6)).toBe("100");
    expect(fmtRate(50.473)).toBe("50");
    expect(fmtRate(1500)).toBe("2k");
  });

  it("formats hour, day, week and unknown buckets", () => {
    expect(fmtBucket("2026-12-27T14:00:00")).toBe("12-27 14:00");
    expect(fmtBucket("2026-12-27")).toBe("12-27");
    expect(fmtBucket("W2026-12-21")).toBe("12-21 周");
    expect(fmtBucket("unknown")).toBe("unknown");
  });
});
