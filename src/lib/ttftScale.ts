/**
 * 首字延迟（TTFT）色阶阈值。
 *
 * 默认口径：≤5s 绿 / 5–10s 黄 / >10s 红（按展示的 0.1s 精度判定）。
 * Antigravity 对话且主模型为 Antigravity 自有 Gemini 模型时，首 token 含思考段，单独放宽为
 * ≤15s 绿 / 15–30s 黄 / >30s 红；DSH worker 等子智能体、Antigravity 里经 Vertex 路由的
 * Claude 等第三方模型、以及其余来源仍走默认 5s / 10s。
 */

export interface TtftThresholds {
  /** ≤ 该秒数显示绿色 */
  greenSec: number;
  /** ≤ 该秒数显示黄色，超过显示红色 */
  yellowSec: number;
}

export type TtftTone = "success" | "warn" | "danger";

/** 默认首字阈值：≤5s 绿 / 5–10s 黄 / >10s 红 */
export const TTFT_THRESHOLDS_DEFAULT: TtftThresholds = { greenSec: 5, yellowSec: 10 };

/** Antigravity 对话（Gemini 模型）首字阈值：≤15s 绿 / 15–30s 黄 / >30s 红 */
export const TTFT_THRESHOLDS_ANTIGRAVITY: TtftThresholds = { greenSec: 15, yellowSec: 30 };

/** 首字色阶：按展示的 0.1s 精度判定（如 5.04s 显示 5.0s 仍为绿） */
export function ttftTone(ms: number, thresholds: TtftThresholds = TTFT_THRESHOLDS_DEFAULT): TtftTone {
  const shownSec = Math.round((ms / 1000) * 10) / 10;
  return shownSec <= thresholds.greenSec ? "success" : shownSec <= thresholds.yellowSec ? "warn" : "danger";
}

/** Antigravity 自有模型（Gemini）；经 Antigravity 路由的 Claude 等第三方模型不算 */
export function isAntigravityOwnModel(modelId: string | null | undefined): boolean {
  return typeof modelId === "string" && /^gemini/i.test(modelId.trim());
}

/**
 * 取某条对话的 TTFT 阈值：仅「Antigravity 对话 + 主模型为 Gemini」放宽到 15s / 30s；
 * 其余（含 DSH worker 子智能体、Antigravity 的 Claude 模型、其他来源）保持默认 5s / 10s。
 */
export function resolveTtftThresholds(
  source: string,
  modelId: string | null | undefined,
): TtftThresholds {
  return source === "antigravity" && isAntigravityOwnModel(modelId)
    ? TTFT_THRESHOLDS_ANTIGRAVITY
    : TTFT_THRESHOLDS_DEFAULT;
}
