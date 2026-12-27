import { describe, expect, it } from "vitest";
import { dashboardKeys, dashboardViewKey } from "./dashboard";
import type { DashboardRequest } from "./requests";

const base: DashboardRequest = {
  source: "all",
  dataScope: "all",
  preset: "today",
  range: { from: 1_000 },
  customFrom: "",
  customTo: "",
  rateWindowSec: 30,
  rateWindowAuto: true,
};

describe("dashboard query identity", () => {
  it("includes every request dimension in the query key", () => {
    const variants: Array<[string, DashboardRequest]> = [
      ["source", { ...base, source: "zcode" }],
      ["dataScope", { ...base, dataScope: "benchmark" }],
      ["preset", { ...base, preset: "yesterday" }],
      ["range", { ...base, range: { from: 2_000 } }],
      ["lastHours", { ...base, range: { lastHours: 24 } }],
      ["customFrom", { ...base, customFrom: "2026-12-01" }],
      ["customTo", { ...base, customTo: "2026-12-03" }],
      ["rateWindowSec", { ...base, rateWindowSec: 60 }],
      ["rateWindowAuto", { ...base, rateWindowAuto: false }],
    ];
    for (const [name, variant] of variants) {
      expect(dashboardKeys.request(variant), name).not.toEqual(dashboardKeys.request(base));
    }
  });

  it("keeps the view key stable when only the sampling window changes", () => {
    const viewKey = dashboardViewKey(base);
    expect(dashboardViewKey({ ...base, rateWindowSec: 300, rateWindowAuto: false })).toBe(viewKey);
    expect(dashboardViewKey({ ...base, source: "zcode" })).not.toBe(viewKey);
    expect(dashboardViewKey({ ...base, dataScope: "native" })).not.toBe(viewKey);
    expect(dashboardViewKey({ ...base, range: { from: 2_000 } })).not.toBe(viewKey);
  });

  it("separates trend-grain caches by granularity", () => {
    expect(dashboardKeys.trendGrain("trend", base, "week")).not.toEqual(
      dashboardKeys.trendGrain("trend", base, "month"),
    );
    expect(dashboardKeys.trendGrain("modelTrend", base, "day")).not.toEqual(
      dashboardKeys.trendGrain("providerTrend", base, "day"),
    );
  });
});
