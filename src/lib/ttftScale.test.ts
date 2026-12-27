import { describe, expect, it } from "vitest";
import {
  TTFT_THRESHOLDS_ANTIGRAVITY,
  TTFT_THRESHOLDS_DEFAULT,
  isAntigravityOwnModel,
  resolveTtftThresholds,
  ttftTone,
} from "./ttftScale";

describe("ttft thresholds", () => {
  it("keeps the default 5s/10s scale and its 0.1s display rounding", () => {
    expect(ttftTone(5000)).toBe("success");
    expect(ttftTone(5049)).toBe("success"); // 显示 5.0s
    expect(ttftTone(5060)).toBe("warn"); // 显示 5.1s
    expect(ttftTone(10000)).toBe("warn");
    expect(ttftTone(10049)).toBe("warn"); // 显示 10.0s
    expect(ttftTone(10060)).toBe("danger");
  });

  it("uses 15s/30s only for Antigravity conversations with Gemini models", () => {
    expect(resolveTtftThresholds("antigravity", "gemini-4-neon")).toBe(TTFT_THRESHOLDS_ANTIGRAVITY);
    expect(resolveTtftThresholds("antigravity", "claude-opus-5-5")).toBe(TTFT_THRESHOLDS_DEFAULT);
    expect(resolveTtftThresholds("antigravity", null)).toBe(TTFT_THRESHOLDS_DEFAULT);
    // DSH worker 子智能体与 DSH 对话（即使经 antigravity provider 调 Gemini）保持 5s/10s
    expect(resolveTtftThresholds("dsh", "deepseek-v4.1-flash")).toBe(TTFT_THRESHOLDS_DEFAULT);
    expect(resolveTtftThresholds("dsh", "gemini-3.8-flash")).toBe(TTFT_THRESHOLDS_DEFAULT);
    expect(ttftTone(15000, TTFT_THRESHOLDS_ANTIGRAVITY)).toBe("success");
    expect(ttftTone(15060, TTFT_THRESHOLDS_ANTIGRAVITY)).toBe("warn");
    expect(ttftTone(30000, TTFT_THRESHOLDS_ANTIGRAVITY)).toBe("warn");
    expect(ttftTone(30060, TTFT_THRESHOLDS_ANTIGRAVITY)).toBe("danger");
  });

  it("recognizes only Gemini as Antigravity own models", () => {
    expect(isAntigravityOwnModel("gemini-4-neon")).toBe(true);
    expect(isAntigravityOwnModel("Gemini-3.8-Flash")).toBe(true);
    expect(isAntigravityOwnModel("claude-opus-5-5")).toBe(false);
    expect(isAntigravityOwnModel("deepseek-v4.1-flash")).toBe(false);
    expect(isAntigravityOwnModel(null)).toBe(false);
  });
});
