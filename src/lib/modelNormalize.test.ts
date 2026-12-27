import { describe, expect, it } from "vitest";
import type { TrendSeriesValue } from "../../shared/types";
import {
  aggregateModelTrendPoints,
  aggregateProjectModels,
  hitRateFromSums,
  mergeTrendSeriesValue,
  normalizeModelKey,
  normalizeProviderKey,
} from "./modelNormalize";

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

describe("model normalization", () => {
  it("maps known aliases and strips channel, tier and date decoration", () => {
    expect(normalizeModelKey("glm-5.3-free")).toBe("glm-5.3-flash");
    expect(normalizeModelKey("deepseek/deepseek-v4.1-flash-sg-high")).toBe("deepseek-v4.1-flash");
    expect(normalizeModelKey("stealth/space-bunny-alpha")).toBe("minimax-m3.1-flash");
    expect(normalizeModelKey("person-GLM-5.3-high-20251001")).toBe("glm-5.3");
    expect(normalizeModelKey("minimax/MiniMax-M3.1-Flash-Free")).toBe("minimax-m3.1-flash");
    expect(normalizeModelKey("")).toBe("");
  });

  it("normalizes provider spelling aliases", () => {
    expect(normalizeProviderKey("p1", "CmmandCode")).toBe("commandcode");
    expect(normalizeProviderKey("p1", "  My   Relay ")).toBe("my relay");
  });
});

describe("weighted aggregation", () => {
  it("reweights speed, TTFT and hit rate from accumulated sums", () => {
    const target = series({
      tokens: 100,
      cost: 1,
      tokensPerSec: 100,
      speedOutputTokens: 100,
      speedDurationMs: 1000,
      avgTtftMs: 100,
      ttftSumMs: 100,
      ttftCount: 1,
      cacheHitRate: 10,
      cacheReadTokens: 10,
      promptTokens: 100,
    });
    const add = series({
      tokens: 300,
      cost: 3,
      tokensPerSec: 300,
      speedOutputTokens: 300,
      speedDurationMs: 1000,
      avgTtftMs: 300,
      ttftSumMs: 300,
      ttftCount: 1,
      cacheHitRate: 30,
      cacheReadTokens: 30,
      promptTokens: 100,
    });
    mergeTrendSeriesValue(target, add);
    expect(target.tokens).toBe(400);
    expect(target.cost).toBe(4);
    expect(target.tokensPerSec).toBe(200);
    expect(target.avgTtftMs).toBe(200);
    expect(target.cacheHitRate).toBe(20);
  });

  it("clamps hit rate to 0..100 and handles an empty denominator", () => {
    expect(hitRateFromSums(1500, 1000)).toBe(100);
    expect(hitRateFromSums(0, 0)).toBeNull();
  });

  it("merges same-model variants while keeping weighted speed and variant detail", () => {
    const result = aggregateModelTrendPoints([
      {
        bucket: "2026-12-27",
        values: {
          "deepseek-v4.1-flash": series({
            tokens: 100,
            cost: 1,
            speedOutputTokens: 100,
            speedDurationMs: 1000,
          }),
          "deepseek-v4.1-flash-sg": series({
            tokens: 300,
            cost: 3,
            speedOutputTokens: 300,
            speedDurationMs: 1000,
          }),
        },
      },
    ]);

    expect(result.labels.get("deepseek-v4.1-flash")).toBe("deepseek-v4.1-flash");
    const merged = result.points[0].values["deepseek-v4.1-flash"];
    expect(merged.tokens).toBe(400);
    expect(merged.tokensPerSec).toBe(200);
    expect(result.variants.get("deepseek-v4.1-flash")?.map((v) => v.modelId)).toEqual([
      "deepseek-v4.1-flash-sg",
      "deepseek-v4.1-flash",
    ]);
  });

  it("groups project model maps by canonical model key", () => {
    const groups = aggregateProjectModels({
      "deepseek-v4.1-flash": 100,
      "deepseek-v4.1-flash-sg": 300,
    });
    expect(groups).toHaveLength(1);
    expect(groups[0]).toMatchObject({
      key: "deepseek-v4.1-flash",
      label: "deepseek-v4.1-flash",
      tokens: 400,
      rawCount: 2,
    });
  });
});
