import type { SourceFilter, SourceId } from "../../shared/types";
import type { ResolvedTheme } from "../theme";

export type SourceBadgeTone = "claude" | "dsh" | "ag" | "zcode" | "codex" | "hermes" | "mimo" | "others";

export interface SourceMeta {
  id: SourceId;
  label: string;
  shortLabel: string;
  description: string;
  /** true = 走本地增量索引（有 indexedAt）；false = 直读实时库 */
  indexed: boolean;
  tone: SourceBadgeTone;
  /** 固定身份色 CSS 变量（永不随切源变化） */
  colorVar: string;
  textVar: string;
  softVar: string;
  borderVar: string;
  /** Canvas OKLab 流体融合用精确 hex（与 cds-tokens.css 严格一致） */
  hex: { dark: string; light: string };
  partialNote: string;
}

/** 固定展示与堆叠顺序：zcode → Codex → DSH → Claude → Antigravity → Hermes → MiMo → Others */
export const SOURCE_ORDER = [
  "zcode",
  "codex",
  "dsh",
  "claude",
  "antigravity",
  "hermes",
  "mimo",
  "others",
] as const satisfies readonly SourceId[];

// 编译期护栏：新增 SourceId 时如果忘了补进展示顺序，这里会直接报类型错误。
type AssertNever<T extends never> = T;
export type SourceOrderExhaustive = AssertNever<
  Exclude<SourceId, (typeof SOURCE_ORDER)[number]>
>;

export const SOURCE_REGISTRY: Record<SourceId, SourceMeta> = {
  zcode: {
    id: "zcode",
    label: "zcode",
    shortLabel: "ZC",
    description: "来自 zcode 用量库",
    indexed: false,
    tone: "zcode",
    colorVar: "var(--src-zcode)",
    textVar: "var(--src-zcode-text)",
    softVar: "var(--src-zcode-soft)",
    borderVar: "var(--src-zcode-border)",
    hex: { dark: "#ecebe6", light: "#2c2d31" },
    partialNote: "（仅 zcode）",
  },
  codex: {
    id: "codex",
    label: "Codex",
    shortLabel: "CX",
    description: "来自 Codex 会话日志（支持任意模型/Provider）",
    indexed: true,
    tone: "codex",
    colorVar: "var(--src-codex)",
    textVar: "var(--src-codex-text)",
    softVar: "var(--src-codex-soft)",
    borderVar: "var(--src-codex-border)",
    hex: { dark: "#8ba4a7", light: "#4e6467" },
    partialNote: "（Codex 未提供）",
  },
  dsh: {
    id: "dsh",
    label: "DSH",
    shortLabel: "DSH",
    description: "来自 DSH 会话日志",
    indexed: true,
    tone: "dsh",
    colorVar: "var(--src-dsh)",
    textVar: "var(--src-dsh-text)",
    softVar: "var(--src-dsh-soft)",
    borderVar: "var(--src-dsh-border)",
    hex: { dark: "#5a9cf8", light: "#3574e2" },
    partialNote: "（DSH 未提供）",
  },
  claude: {
    id: "claude",
    label: "Claude",
    shortLabel: "CC",
    description: "来自 Claude Code 会话日志",
    indexed: true,
    tone: "claude",
    colorVar: "var(--src-claude)",
    textVar: "var(--src-claude-text)",
    softVar: "var(--src-claude-soft)",
    borderVar: "var(--src-claude-border)",
    hex: { dark: "#e6984d", light: "#cb7522" },
    partialNote: "（Claude 未提供）",
  },
  antigravity: {
    id: "antigravity",
    label: "Antigravity",
    shortLabel: "AG",
    description: "来自 Antigravity 会话库",
    indexed: true,
    tone: "ag",
    colorVar: "var(--src-antigravity)",
    textVar: "var(--src-antigravity-text)",
    softVar: "var(--src-antigravity-soft)",
    borderVar: "var(--src-antigravity-border)",
    hex: { dark: "#f26152", light: "#e04a3d" },
    partialNote: "（Antigravity 口径有差异）",
  },
  hermes: {
    id: "hermes",
    label: "Hermes",
    shortLabel: "HM",
    description: "来自 Hermes Agent 会话库与历史归档（按小时桶守恒拆分）",
    indexed: true,
    tone: "hermes",
    colorVar: "var(--src-hermes)",
    textVar: "var(--src-hermes-text)",
    softVar: "var(--src-hermes-soft)",
    borderVar: "var(--src-hermes-border)",
    hex: { dark: "#a78bfa", light: "#7c5ce0" },
    partialNote: "（Hermes 为会话级归档）",
  },
  mimo: {
    id: "mimo",
    label: "MiMo",
    shortLabel: "MM",
    description: "来自 MiMo Code / Xiaomi MiMo 桌面端会话库",
    indexed: true,
    tone: "mimo",
    colorVar: "var(--src-mimo)",
    textVar: "var(--src-mimo-text)",
    softVar: "var(--src-mimo-soft)",
    borderVar: "var(--src-mimo-border)",
    hex: { dark: "#ec6fa9", light: "#c94484" },
    partialNote: "（MiMo 未提供）",
  },
  others: {
    id: "others",
    label: "外部调用",
    shortLabel: "OT",
    description: "外部调用：SayIt / Folia / GameHot + AI Bench WorkBuddy / 豆包工作（反代独立 key + 外部会话）",
    indexed: true,
    tone: "others",
    colorVar: "var(--src-others)",
    textVar: "var(--src-others-text)",
    softVar: "var(--src-others-soft)",
    borderVar: "var(--src-others-border)",
    hex: { dark: "#94a3b8", light: "#64748b" },
    partialNote: "（仅统计外部调用账本）",
  },
};

export function isSourceId(v: unknown): v is SourceId {
  return typeof v === "string" && Object.prototype.hasOwnProperty.call(SOURCE_REGISTRY, v);
}

export function isSourceFilter(v: unknown): v is SourceFilter {
  return v === "all" || isSourceId(v);
}

export function sourceMeta(id: string): SourceMeta | null {
  return isSourceId(id) ? SOURCE_REGISTRY[id] : null;
}

export function sourceLabel(id: string): string {
  return sourceMeta(id)?.label ?? id;
}

export function scopeLabel(filter: SourceFilter): string {
  return filter === "all" ? "全部来源" : `仅 ${sourceLabel(filter)}`;
}

export function sourceColorVar(id: string): string {
  return sourceMeta(id)?.colorVar ?? "var(--cds-text-muted)";
}

export function sourceColorHex(id: string, theme: ResolvedTheme): string {
  const m = sourceMeta(id);
  if (!m) return theme === "dark" ? "#8a8a8a" : "#787670";
  return m.hex[theme];
}

export function sourcePartialNote(scope: SourceFilter): string {
  if (scope === "all") return "（部分来源未提供）";
  return SOURCE_REGISTRY[scope]?.partialNote ?? "";
}
