import type { ReactNode } from "react";
import { cn } from "@/lib/utils";

export type BadgeTone =
  | "ok"
  | "err"
  | "warn"
  | "info"
  | "claude"
  | "dsh"
  | "ag"
  | "zcode"
  | "codex"
  | "hermes"
  | "mimo"
  | "others"
  | "muted";

const TONES: Record<BadgeTone, string> = {
  ok: "bg-success/12 text-success border-success/25",
  err: "bg-danger/12 text-danger border-danger/25",
  warn: "bg-warn/14 text-warn border-warn/25",
  info: "bg-clay-soft text-accent-text border-accent-border",
  /* 以下七项严格绑定固定身份色层（--src-*），绝不随切源主题漂移 */
  claude: "bg-src-claude-soft text-src-claude-text border-src-claude-border",
  dsh: "bg-src-dsh-soft text-src-dsh-text border-src-dsh-border",
  ag: "bg-src-ag-soft text-src-ag-text border-src-ag-border",
  zcode: "bg-src-zcode-soft text-src-zcode-text border-src-zcode-border",
  codex: "bg-src-codex-soft text-src-codex-text border-src-codex-border",
  hermes: "bg-src-hermes-soft text-src-hermes-text border-src-hermes-border",
  mimo: "bg-src-mimo-soft text-src-mimo-text border-src-mimo-border",
  others: "bg-src-others-soft text-src-others-text border-src-others-border",
  muted: "bg-muted text-muted-foreground border-transparent",
};

/** 状态徽标：按 tone 输出对应色调 */
export function StatBadge({
  tone,
  children,
  className,
  title,
}: {
  tone: BadgeTone;
  children: ReactNode;
  className?: string;
  title?: string;
}) {
  return (
    <span
      title={title}
      className={cn(
        "inline-flex items-center gap-1 rounded-md border px-1.5 py-0.5 text-[11px] leading-none font-medium whitespace-nowrap",
        TONES[tone],
        className,
      )}
    >
      {children}
    </span>
  );
}
