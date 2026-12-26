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
  shape = "dot",
  className,
  showTitle = true,
}: {
  source: string;
  active?: boolean;
  warn?: boolean;
  breathing?: boolean;
  breatheDurSec?: number;
  size?: "sm" | "md";
  /** dot = 实心圆点（默认）；ring = 空心圆环（请求日志来源标识） */
  shape?: "dot" | "ring";
  className?: string;
  showTitle?: boolean;
}) {
  const isAll = source === "all";
  const meta = sourceMeta(source);
  const isRing = shape === "ring";
  const dim = isRing ? (size === "md" ? "size-3" : "size-[8.5px]") : size === "md" ? "size-2.5" : "size-[7px]";
  const ringWidth = size === "md" ? 1.8 : 1.6;

  if (isAll) {
    const allGradient =
      "conic-gradient(from 210deg, var(--src-claude), var(--src-antigravity), var(--src-mimo), var(--src-hermes), var(--src-dsh), var(--src-codex), var(--src-zcode), var(--src-others), var(--src-claude))";
    if (isRing) {
      return (
        <span
          aria-hidden={!showTitle}
          title={showTitle ? "全部数据源" : undefined}
          className={cn(
            "relative inline-block shrink-0 rounded-full transition-opacity duration-200",
            breathing && "dot-live",
            dim,
            className,
          )}
          style={{
            background: allGradient,
            ...(breathing
              ? { ["--dot-dur" as string]: `${breatheDurSec ?? 2.4}s` }
              : { opacity: active ? 1 : 0.88 }),
          }}
        >
          <span className="absolute inset-[1.6px] rounded-full bg-card" />
        </span>
      );
    }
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

  if (isRing) {
    return (
      <span
        aria-hidden={!showTitle}
        title={title}
        className={cn(
          "inline-block shrink-0 rounded-full border-solid transition-opacity duration-200",
          breathing && "dot-live",
          dim,
          className,
        )}
        style={{
          background: "transparent",
          borderWidth: `${ringWidth}px`,
          borderColor: warn ? "var(--cds-fill-warn)" : color,
          ...(breathing
            ? { ["--dot-dur" as string]: `${breatheDurSec ?? 2.4}s` }
            : { opacity: warn ? 0.95 : active ? 1 : 0.88 }),
        }}
      />
    );
  }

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

/**
 * 多 Agent 协作叠放圆点：沿用用量明细 `-space-x-1 + ring-1 ring-card` 视觉语言，
 * 主控源在前、协作源在后，各活跃源支持独立呼吸动效；单源时自动退化为普通 SourceDot。
 */
export function SourceDotStack({
  sources,
  activeSources,
  breatheDurSec,
  max = 3,
  size = "sm",
  shape = "dot",
  title,
  className,
}: {
  sources: string[];
  activeSources?: readonly string[] | Set<string>;
  breatheDurSec?: number;
  max?: number;
  size?: "sm" | "md";
  shape?: "dot" | "ring";
  title?: string;
  className?: string;
}) {
  const unique: string[] = [];
  for (const s of sources) {
    if (s && !unique.includes(s)) unique.push(s);
  }
  const visible = unique.slice(0, max);
  const isAct = (id: string) =>
    activeSources instanceof Set ? activeSources.has(id) : Boolean(activeSources?.includes(id));

  if (visible.length === 0) return null;
  if (visible.length === 1) {
    const id = visible[0];
    return (
      <SourceDot
        source={id}
        active
        breathing={isAct(id)}
        breatheDurSec={breatheDurSec}
        size={size}
        shape={shape}
        className={className}
      />
    );
  }

  const stackTitle =
    title ?? `多 Agent 协作：${unique.map((id) => sourceLabel(id)).join(" + ")}`;

  if (shape === "ring") {
    // 空心圆环不互相穿叠（避免后环穿过前环中心孔），并排紧排展示各来源色环
    return (
      <span
        title={stackTitle}
        className={cn("isolate inline-flex shrink-0 items-center gap-1", className)}
      >
        {visible.map((id) => (
          <SourceDot
            key={id}
            source={id}
            active
            breathing={isAct(id)}
            breatheDurSec={breatheDurSec}
            size={size}
            shape="ring"
          />
        ))}
      </span>
    );
  }

  return (
    <span
      title={stackTitle}
      className={cn("isolate inline-flex shrink-0 items-center -space-x-[2.5px]", className)}
    >
      {visible.map((id, idx) => {
        const meta = sourceMeta(id);
        const color = meta?.colorVar ?? "var(--cds-text-muted)";
        const breathing = isAct(id);
        const dim = size === "md" ? "size-2.5" : "size-[7.5px]";
        return (
          <span
            key={id}
            className={cn(
              "relative inline-flex shrink-0 rounded-full bg-card ring-1 ring-card",
              dim,
            )}
            style={{ zIndex: visible.length - idx }}
          >
            <span
              className={cn(
                "size-full rounded-full transition-[opacity,transform] duration-200",
                breathing && "dot-live",
              )}
              style={{
                background: color,
                ...(breathing
                  ? { ["--dot-dur" as string]: `${breatheDurSec ?? 2.0}s` }
                  : { opacity: 0.94 }),
              }}
            />
          </span>
        );
      })}
    </span>
  );
}
