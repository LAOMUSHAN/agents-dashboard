import { describe, expect, it } from "vitest";
import { rangeForPreset } from "./range";

const todayStart = new Date(2026, 11, 23, 0, 0, 0, 0).getTime(); // 周三
const now = new Date(2026, 11, 23, 15, 30, 0, 0).getTime();

describe("rangeForPreset", () => {
  it("anchors today and yesterday to local midnight", () => {
    expect(rangeForPreset("today", todayStart, now, "", "")).toEqual({ from: todayStart });
    expect(rangeForPreset("yesterday", todayStart, now, "", "")).toEqual({
      from: new Date(2026, 11, 22, 0, 0, 0, 0).getTime(),
      to: todayStart,
    });
  });

  it("keeps 24h as a rolling relative window", () => {
    expect(rangeForPreset("24h", todayStart, now, "", "")).toEqual({ lastHours: 24 });
  });

  it("uses natural-day boundaries for 2d, thisWeek and thisMonth", () => {
    expect(rangeForPreset("2d", todayStart, now, "", "")).toEqual({
      from: new Date(2026, 11, 22, 0, 0, 0, 0).getTime(),
    });
    expect(rangeForPreset("thisWeek", todayStart, now, "", "")).toEqual({
      from: new Date(2026, 11, 21, 0, 0, 0, 0).getTime(),
    });
    expect(rangeForPreset("thisMonth", todayStart, now, "", "")).toEqual({
      from: new Date(2026, 11, 1, 0, 0, 0, 0).getTime(),
    });
  });

  it("uses the supplied now for rolling 7d and 30d ranges", () => {
    expect(rangeForPreset("7d", todayStart, now, "", "")).toEqual({
      from: now - 7 * 86_400_000,
    });
    expect(rangeForPreset("30d", todayStart, now, "", "")).toEqual({
      from: now - 30 * 86_400_000,
    });
  });

  it("makes custom date inputs inclusive through the end of the day", () => {
    expect(rangeForPreset("custom", todayStart, now, "2026-12-01", "2026-12-03")).toEqual({
      from: new Date(2026, 11, 1, 0, 0, 0, 0).getTime(),
      to: new Date(2026, 11, 3, 23, 59, 59, 999).getTime(),
    });
    expect(rangeForPreset("custom", todayStart, now, "", "")).toEqual({
      from: undefined,
      to: undefined,
    });
  });

  it("leaves all unbounded", () => {
    expect(rangeForPreset("all", todayStart, now, "", "")).toEqual({});
  });
});
