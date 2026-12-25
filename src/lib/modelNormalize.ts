import type { TrendSeriesValue } from "../../shared/types";

const TIER_SUFFIXES = [
  "-extra-low",
  "-xhigh",
  "-high",
  "-medium",
  "-low",
  "-tiered",
  "-thinking",
] as const;

const CHANNEL_PREFIXES = ["person-", "rmc-"] as const;

/**
 * 显式代号/简称归并表（键为剥离前缀、档位后缀与统一分隔符后的小写基名）：
 * - glm-5.3-free       -> glm-5.3-flash（实为 GLM 5.3 Flash 免费渠道）
 * - deepseek-flash     -> deepseek-v4.1-flash
 * - deepseek-v4.1-flash-sg -> deepseek-v4.1-flash（SG 区域部署同模型）
 * - hy4free            -> hy4
 * - space-bunny-alpha  -> minimax-m3.1-flash（含 stealth/space-bunny-alpha）
 * - ox-alpha           -> glm-5.3-flash
 */
const EXPLICIT_MODEL_ALIASES: Record<string, string> = {
  "glm-5.3-free": "glm-5.3-flash",
  "deepseek-flash": "deepseek-v4.1-flash",
  "deepseek-v4.1-flash-sg": "deepseek-v4.1-flash",
  hy4free: "hy4",
  "space-bunny-alpha": "minimax-m3.1-flash",
  "ox-alpha": "glm-5.3-flash",
};

function unifyDigitSeparators(input: string): string {
  let s = input;
  let prev = "";
  while (s !== prev) {
    prev = s;
    s = s.replace(/(\d)-(\d)/g, "$1.$2");
  }
  return s;
}

function stripTierSuffixes(input: string): string {
  let s = input;
  for (let round = 0; round < 4; round++) {
    let changed = false;
    for (const suf of TIER_SUFFIXES) {
      if (s.endsWith(suf) && s.length > suf.length) {
        s = s.slice(0, -suf.length);
        changed = true;
        break;
      }
    }
    if (!changed) break;
  }
  return s;
}

/** 不走显式代号表的基础语法归一键，用于识别某原始名是否为代号别名 */
function normalizeSyntaxOnly(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return raw;

  let s = trimmed.toLowerCase();

  const slashIdx = s.indexOf("/");
  if (slashIdx > 0 && slashIdx < s.length - 1) {
    const vendor = s.slice(0, slashIdx);
    if (vendor !== "stealth") {
      s = s.slice(slashIdx + 1);
    }
  }

  for (const p of CHANNEL_PREFIXES) {
    if (s.startsWith(p) && s.length > p.length) {
      s = s.slice(p.length);
    }
  }

  s = s.replace(/\s+/g, "-");
  s = s.replace(/-(?:20\d{6}|\d{6})$/, "");
  s = stripTierSuffixes(s);

  if (s.endsWith("-free") && s.length > 5) {
    s = s.slice(0, -5);
    s = stripTierSuffixes(s);
  }

  if (/^(opus|sonnet|haiku)-\d/.test(s)) {
    s = `claude-${s}`;
  }

  return unifyDigitSeparators(s) || trimmed.toLowerCase();
}

/**
 * 完整档模型同种归一键：
 * 1. 剥离厂商命名空间前缀（如 deepseek/、minimax/、xiaomi/、z-ai/，未命中代号表时保留 stealth/*）
 * 2. 剥离渠道前缀（person-、rmc-）、统一小写、连续空白转连字符
 * 3. 剥离日期快照后缀（-20251001、-260910）与推理档位后缀（-high/-low/-tiered/-thinking 等）
 * 4. 应用显式代号与简称映射（glm-5.3-free / ox-alpha -> glm-5.3-flash、deepseek-flash / deepseek-v4.1-flash-sg
 *    -> deepseek-v4.1-flash、hy4free -> hy4、space-bunny-alpha -> minimax-m3.1-flash）
 * 5. 剥离 -free 免费渠道后缀，补齐 opus/sonnet/haiku 简写前缀，统一数字间分隔符（v4-1 -> v4.1）
 */
export function normalizeModelKey(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return raw;

  let s = trimmed.toLowerCase();

  const slashIdx = s.indexOf("/");
  if (slashIdx > 0 && slashIdx < s.length - 1) {
    const vendor = s.slice(0, slashIdx);
    if (vendor !== "stealth") {
      s = s.slice(slashIdx + 1);
    }
  }

  for (const p of CHANNEL_PREFIXES) {
    if (s.startsWith(p) && s.length > p.length) {
      s = s.slice(p.length);
    }
  }

  s = s.replace(/\s+/g, "-");
  s = s.replace(/-(?:20\d{6}|\d{6})$/, "");
  s = stripTierSuffixes(s);

  const preFreeCandidate = unifyDigitSeparators(s.replace(/^stealth\//, ""));
  if (EXPLICIT_MODEL_ALIASES[preFreeCandidate]) {
    return EXPLICIT_MODEL_ALIASES[preFreeCandidate];
  }

  if (s.endsWith("-free") && s.length > 5) {
    const hadGlm53Free = unifyDigitSeparators(s) === "glm-5.3-free";
    s = s.slice(0, -5);
    s = stripTierSuffixes(s);
    if (hadGlm53Free && unifyDigitSeparators(s) === "glm-5.3") {
      return "glm-5.3-flash";
    }
  }

  if (/^(opus|sonnet|haiku)-\d/.test(s)) {
    s = `claude-${s}`;
  }

  s = unifyDigitSeparators(s);
  const postCandidate = s.replace(/^stealth\//, "");
  if (EXPLICIT_MODEL_ALIASES[postCandidate]) {
    return EXPLICIT_MODEL_ALIASES[postCandidate];
  }

  return s || trimmed.toLowerCase();
}

function isCleanRawModelId(raw: string, canonicalKey: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || /\s/.test(trimmed)) return false;
  // 通过显式代号表跨名并入的成员（如 ox-alpha、hy4free、space-bunny-alpha、deepseek-flash）不作为规范展示名
  if (normalizeSyntaxOnly(trimmed) !== canonicalKey) return false;
  const lower = trimmed.toLowerCase();
  if (lower.includes("/") && !lower.startsWith("stealth/")) return false;
  for (const p of CHANNEL_PREFIXES) {
    if (lower.startsWith(p)) return false;
  }
  if (/-(?:20\d{6}|\d{6})$/.test(lower)) return false;
  if (lower.endsWith("-free")) return false;
  for (const suf of TIER_SUFFIXES) {
    if (lower.endsWith(suf) && lower.length > suf.length) return false;
  }
  if (/^(opus|sonnet|haiku)-\d/.test(lower)) return false;
  return true;
}

/**
 * 从同一聚合组的原始模型成员中选举规范展示名：
 * - 单成员且本身无冗余前缀/后缀、非代号别名时保持原名（如 QoDuck、GLM-5.3、claude-opus-5-5）；
 * - 多成员合并时优先选无渠道前后缀的干净成员（存在全小写标准名时优先全小写，如 glm-5.3-flash）；
 * - 若区间内仅出现了代号别名或带前后缀调用名（如仅调用了 space-bunny-alpha / minimax-m3.1-flash-free），回退为规范键。
 */
export function pickCanonicalModelLabel(
  canonicalKey: string,
  members: ReadonlyArray<{ modelId: string; tokens: number }>,
): string {
  if (members.length === 0) return canonicalKey;
  if (members.length === 1 && isCleanRawModelId(members[0].modelId, canonicalKey)) {
    return members[0].modelId;
  }

  const clean = members.filter((m) => isCleanRawModelId(m.modelId, canonicalKey));
  if (clean.length === 0) return canonicalKey;

  const sorted = [...clean].sort((a, b) => b.tokens - a.tokens);
  if (members.length > 1) {
    const lowerClean = sorted.find((m) => m.modelId === m.modelId.toLowerCase());
    if (lowerClean) return lowerClean.modelId;
  }
  return sorted[0].modelId;
}

/**
 * 同名供应商归一键：大小写与空白不敏感，并修正已知同渠道拼写别名（如 cmmandcode -> commandcode）。
 */
export function normalizeProviderKey(providerId: string, displayName: string): string {
  const base = (displayName || providerId).trim().toLowerCase().replace(/\s+/g, " ");
  if (base === "cmmandcode") return "commandcode";
  return base || providerId.trim().toLowerCase();
}

export function weightedSpeedFromSums(outputTokens: number, durationMs: number): number | null {
  return durationMs > 0 ? outputTokens / (durationMs / 1000) : null;
}

export function avgTtftFromSums(ttftSumMs: number, ttftCount: number): number | null {
  return ttftCount > 0 ? Math.round(ttftSumMs / ttftCount) : null;
}

export function hitRateFromSums(cacheReadTokens: number, promptTokens: number): number | null {
  return promptTokens > 0 ? Math.min(100, Math.max(0, (cacheReadTokens / promptTokens) * 100)) : null;
}

export function mergeTrendSeriesValue(target: TrendSeriesValue, add: TrendSeriesValue): void {
  target.tokens += add.tokens;
  target.cost += add.cost;
  const spOut = (target.speedOutputTokens ?? 0) + (add.speedOutputTokens ?? 0);
  const spDur = (target.speedDurationMs ?? 0) + (add.speedDurationMs ?? 0);
  const decOut = (target.decodeOutputTokens ?? 0) + (add.decodeOutputTokens ?? 0);
  const decDur = (target.decodeDurationMs ?? 0) + (add.decodeDurationMs ?? 0);
  const flowOut = (target.flowOutputTokens ?? 0) + (add.flowOutputTokens ?? 0);
  const flowActive = (target.flowActiveMs ?? 0) + (add.flowActiveMs ?? 0);
  const ttftSum = (target.ttftSumMs ?? 0) + (add.ttftSumMs ?? 0);
  const ttftCnt = (target.ttftCount ?? 0) + (add.ttftCount ?? 0);
  const cacheRead = (target.cacheReadTokens ?? 0) + (add.cacheReadTokens ?? 0);
  const promptTok = (target.promptTokens ?? 0) + (add.promptTokens ?? 0);
  target.speedOutputTokens = spOut;
  target.speedDurationMs = spDur;
  target.decodeOutputTokens = decOut;
  target.decodeDurationMs = decDur;
  target.flowOutputTokens = flowOut;
  target.flowActiveMs = flowActive;
  target.ttftSumMs = ttftSum;
  target.ttftCount = ttftCnt;
  target.cacheReadTokens = cacheRead;
  target.promptTokens = promptTok;
  target.tokensPerSec = weightedSpeedFromSums(spOut, spDur);
  target.decodeTokensPerSec = weightedSpeedFromSums(decOut, decDur);
  target.flowTokensPerSec = weightedSpeedFromSums(flowOut, flowActive);
  target.avgTtftMs = avgTtftFromSums(ttftSum, ttftCnt);
  target.cacheHitRate = hitRateFromSums(cacheRead, promptTok);
}

export interface MergedModelVariant {
  modelId: string;
  tokens: number;
  cost: number;
}

export interface AggregatedModelTrendResult {
  points: Array<{ bucket: string; values: Record<string, TrendSeriesValue> }>;
  /** canonicalKey -> 展示名 */
  labels: Map<string, string>;
  /** canonicalKey -> 合并前的原始模型列表（按 tokens 降序） */
  variants: Map<string, MergedModelVariant[]>;
}

/**
 * 将按原始模型拆分的趋势序列聚合成按同种模型归并的序列（前端 <1ms 零请求归并）。
 */
export function aggregateModelTrendPoints(
  rawPoints: ReadonlyArray<{ bucket: string; values: Record<string, TrendSeriesValue> }>,
): AggregatedModelTrendResult {
  const rawTotals = new Map<string, { tokens: number; cost: number }>();
  for (const p of rawPoints) {
    for (const [modelId, v] of Object.entries(p.values)) {
      const cur = rawTotals.get(modelId) ?? { tokens: 0, cost: 0 };
      cur.tokens += v.tokens;
      cur.cost += v.cost;
      rawTotals.set(modelId, cur);
    }
  }

  const groupMembers = new Map<string, MergedModelVariant[]>();
  const keyByRaw = new Map<string, string>();
  for (const [modelId, stat] of rawTotals) {
    const key = normalizeModelKey(modelId);
    keyByRaw.set(modelId, key);
    if (stat.tokens <= 0 && stat.cost <= 0) continue;
    const list = groupMembers.get(key) ?? [];
    list.push({ modelId, tokens: stat.tokens, cost: stat.cost });
    groupMembers.set(key, list);
  }

  const labels = new Map<string, string>();
  const variants = new Map<string, MergedModelVariant[]>();
  for (const [key, list] of groupMembers) {
    list.sort((a, b) => b.tokens - a.tokens || b.cost - a.cost || a.modelId.localeCompare(b.modelId));
    variants.set(key, list);
    labels.set(key, pickCanonicalModelLabel(key, list));
  }

  const points = rawPoints.map((p) => {
    const values: Record<string, TrendSeriesValue> = {};
    for (const [rawId, v] of Object.entries(p.values)) {
      const key = keyByRaw.get(rawId) ?? normalizeModelKey(rawId);
      let cur = values[key];
      if (!cur) {
        cur = {
          tokens: 0,
          cost: 0,
          tokensPerSec: null,
          decodeTokensPerSec: null,
          avgTtftMs: null,
          cacheHitRate: null,
          speedOutputTokens: 0,
          speedDurationMs: 0,
          decodeOutputTokens: 0,
          decodeDurationMs: 0,
          flowOutputTokens: 0,
          flowActiveMs: 0,
          ttftSumMs: 0,
          ttftCount: 0,
          cacheReadTokens: 0,
          promptTokens: 0,
        };
        values[key] = cur;
      }
      mergeTrendSeriesValue(cur, v);
    }
    return { bucket: p.bucket, values };
  });

  return { points, labels, variants };
}

export interface AggregatedProjectModel {
  key: string;
  label: string;
  tokens: number;
  rawCount: number;
  variants: Array<{ modelId: string; tokens: number }>;
}

/**
 * 将项目下的原始 byModel 映射聚合为同种模型用量列表（按 tokens 降序）。
 */
export function aggregateProjectModels(
  byModel: Record<string, number> | undefined,
): AggregatedProjectModel[] {
  if (!byModel) return [];
  const groups = new Map<string, Array<{ modelId: string; tokens: number }>>();
  for (const [modelId, tokens] of Object.entries(byModel)) {
    if (!(tokens > 0)) continue;
    const key = normalizeModelKey(modelId);
    const list = groups.get(key) ?? [];
    list.push({ modelId, tokens });
    groups.set(key, list);
  }

  const result: AggregatedProjectModel[] = [];
  for (const [key, list] of groups) {
    list.sort((a, b) => b.tokens - a.tokens || a.modelId.localeCompare(b.modelId));
    const total = list.reduce((s, m) => s + m.tokens, 0);
    result.push({
      key,
      label: pickCanonicalModelLabel(key, list),
      tokens: total,
      rawCount: list.length,
      variants: list,
    });
  }
  result.sort((a, b) => b.tokens - a.tokens || a.label.localeCompare(b.label));
  return result;
}
