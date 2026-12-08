import { sourceLabel, sourceMeta } from "@/lib/sourceRegistry";
import { cn } from "@/lib/utils";
import { StatBadge } from "./ui/stat-badge";

/** 数据源徽标：绑定固定身份色层，用于需要文字说明的卡片/详情场景 */
export function SourceBadge({ source, className }: { source: string; className?: string }) {
  const meta = sourceMeta(source);
  return (
    <StatBadge
      tone={meta?.tone ?? "muted"}
      className={className}
      title={meta?.description ?? `来自 ${source}`}
    >
      {sourceLabel(source)}
    </StatBadge>
  );
}

/**
 * 紧凑数据源主题色圆点：用于「请求日志 / 用量明细」首列与侧栏，
 * 释放约 60px 横向空间给对话名与模型名，悬停自动展示来源说明。
 */
export function SourceDot({
  source,
  active = false,
  warn = false,
  breathing = false,
  breatheDurSec,
  size = "sm",
  className,
  showTitle = true,
}: {
  source: string;
  active?: boolean;
  warn?: boolean;
  breathing?: boolean;
  breatheDurSec?: number;
  size?: "sm" | "md";
  className?: string;
  showTitle?: boolean;
}) {
  const isAll = source === "all";
  const meta = sourceMeta(source);
  const dim = size === "md" ? "size-2.5" : "size-[7px]";

  if (isAll) {
    return (
      <span
        aria-hidden={!showTitle}
        title={showTitle ? "全部数据源" : undefined}
        className={cn(
          "source-dot-all inline-block shrink-0 rounded-full transition-[opacity,box-shadow] duration-200",
          breathing && "dot-live",
          dim,
          className,
        )}
        style={{
          ...(breathing ? { ["--dot-dur" as string]: `${breatheDurSec ?? 2.4}s` } : { opacity: active ? 1 : 0.82 }),
          boxShadow: active ? "0 0 0 2.5px var(--accent-soft)" : undefined,
        }}
      />
    );
  }

  const color = meta?.colorVar ?? "var(--cds-text-muted)";
  const soft = meta?.softVar ?? "var(--cds-alpha-2)";
  const title = showTitle ? (meta ? `${meta.label} · ${meta.description}` : source) : undefined;

  return (
    <span
      aria-hidden={!showTitle}
      title={title}
      className={cn(
        "inline-block shrink-0 rounded-full transition-[opacity,box-shadow] duration-200",
        breathing && "dot-live",
        dim,
        className,
      )}
      style={{
        background: warn ? "transparent" : color,
        ...(breathing
          ? { ["--dot-dur" as string]: `${breatheDurSec ?? 2.4}s` }
          : { opacity: warn ? 0.9 : active ? 1 : 0.78 }),
        boxShadow: warn
          ? `inset 0 0 0 1.5px var(--cds-fill-warn)`
          : active
            ? `0 0 0 3px ${soft}`
            : `0 0 0 1.5px ${soft}`,
      }}
    />
  );
}
