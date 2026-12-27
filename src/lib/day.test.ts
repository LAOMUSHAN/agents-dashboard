import { describe, expect, it } from "vitest";
import { addDays, nextMidnight, startOfDay, startOfMonth, startOfWeek } from "./day";

describe("local calendar helpers", () => {
  it("normalizes a timestamp to local midnight", () => {
    const at = new Date(2026, 11, 27, 15, 30, 45, 123).getTime();
    expect(startOfDay(at)).toBe(new Date(2026, 11, 27, 0, 0, 0, 0).getTime());
  });

  it("adds days by local calendar date and does not mutate the input", () => {
    const input = new Date(2026, 11, 31, 0, 0, 0, 0);
    const original = input.getTime();
    expect(addDays(input, 1).getTime()).toBe(new Date(2027, 0, 1, 0, 0, 0, 0).getTime());
    expect(addDays(input, -1).getTime()).toBe(new Date(2026, 11, 30, 0, 0, 0, 0).getTime());
    expect(input.getTime()).toBe(original);
  });

  it("finds the next local midnight", () => {
    const at = new Date(2026, 11, 27, 23, 59, 59, 999).getTime();
    expect(nextMidnight(at)).toBe(new Date(2026, 11, 28, 0, 0, 0, 0).getTime());
  });

  it("treats Monday as the start of the local week", () => {
    const wednesday = new Date(2026, 11, 23, 18, 0, 0, 0).getTime();
    const sunday = new Date(2026, 11, 27, 18, 0, 0, 0).getTime();
    const monday = new Date(2026, 11, 21, 0, 0, 0, 0).getTime();
    expect(startOfWeek(wednesday)).toBe(monday);
    expect(startOfWeek(sunday)).toBe(monday);
  });

  it("finds the first day of the local month", () => {
    const at = new Date(2026, 11, 27, 18, 0, 0, 0).getTime();
    expect(startOfMonth(at)).toBe(new Date(2026, 11, 1, 0, 0, 0, 0).getTime());
  });
});
