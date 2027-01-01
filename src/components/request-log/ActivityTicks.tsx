import { useEffect, useRef, useState } from "react";
import type { OthersClientTicks } from "../../../shared/types";
import { fmtNumber } from "@/format";
import { cn } from "@/lib/utils";
import { Hint, HINT_DELAY_DATA } from "../ui/hint";

const EMPTY_TICKS = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/**
 * M2 · 微缩脉冲刻度带（近 60 分钟 12 格心跳柱，每格 5 分钟）：
 * - 左旧右新渐进明度，近 5 分钟（最右格）非零时自动提亮，余光一眼可辨最近有无调用；
 * - 平时 100% 静态可读，仅在 5 秒轻心跳捕到新调用落账（pulseSeq 递增）时，
 *   最新活跃格以 CDS 15 阶弹簧弹起并瞬时高光 1.4s，随后平滑回落，彻底消除 30 秒假扫光。
 */
export function ActivityTicks({
  ticks,
  pulseSeq = 0,
  compact = false,
  color = "var(--src-others)",
  highlightRecent = false,
  className,
}: {
  ticks?: readonly number[] | null;
  /** 仅在刷新捕获到新调用增量时递增，触发 1 次最新格弹簧高光 */
  pulseSeq?: number;
  /** compact = 紧凑筛选芯片内（10px 高）；默认 = 标题脉冲胶囊内（12px 高） */
  compact?: boolean;
  color?: string;
  /** true = 左旧右新渐亮且最右格（近 5 分钟）非零时提亮为主文字色，增强「全部」页签余光感知 */
  highlightRecent?: boolean;
  className?: string;
}) {
  const arr = ticks && ticks.length === 12 ? ticks : EMPTY_TICKS;
  const [hitIdx, setHitIdx] = useState<number | null>(null);
  const lastSeqRef = useRef(pulseSeq);

  useEffect(() => {
    if (pulseSeq <= 0 || pulseSeq === lastSeqRef.current) {
      lastSeqRef.current = pulseSeq;
      return;
    }
    lastSeqRef.current = pulseSeq;
    let target = 11;
    for (let i = arr.length - 1; i >= 0; i--) {
      if (arr[i] > 0) {
        target = i;
        break;
      }
    }
    setHitIdx(target);
    const t = window.setTimeout(() => setHitIdx(null), 1400);
    return () => window.clearTimeout(t);
  }, [pulseSeq, arr]);

  const peak = Math.max(...arr, 1);
  const maxH = compact ? 10 : 12;
  const minActiveH = 4;
  const idleH = 2;

  return (
    <span
      aria-hidden
      className={cn(
        "inline-flex shrink-0 items-end",
        compact ? "h-[10px] gap-[1.5px]" : "h-[12px] gap-[2px]",
        className,
      )}
    >
      {arr.map((v, i) => {
        const active = v > 0;
        const ratio = active ? Math.log1p(v) / Math.log1p(peak) : 0;
        const h = active ? Math.round(minActiveH + ratio * (maxH - minActiveH)) : idleH;
        // 左旧右新渐亮：近 20 分钟更清晰，近 5 分钟（index 11）非零时直接提亮
        const recencyWeight = highlightRecent ? 0.45 + (i / 11) * 0.55 : 1;
        const isLatestActive = highlightRecent && active && i === 11;
        const opacity = active
          ? Math.min(0.96, (0.44 + ratio * 0.48) * recencyWeight)
          : 0.18;
        const isHit = hitIdx === i;
        return (
          <span
            key={i}
            className={cn(
              "activity-tick block rounded-[1px]",
              compact ? "w-[1.5px]" : "w-[2px]",
              isHit && "is-hit",
            )}
            style={{
              height: `${isHit ? Math.min(maxH, Math.max(h + 2, 6)) : h}px`,
              backgroundColor: isLatestActive ? "var(--cds-text-primary)" : color,
              opacity: isLatestActive ? 0.88 : opacity,
            }}
          />
        );
      })}
    </span>
  );
}

export function fmtRelativeAgo(tsMs: number | null | undefined, nowMs: number): string | null {
  if (!tsMs || tsMs <= 0) return null;
  const diffSec = Math.max(0, Math.floor((nowMs - tsMs) / 1000));
  if (diffSec < 10) return "刚刚";
  if (diffSec < 60) return `${diffSec}s 前`;
  const min = Math.floor(diffSec / 60);
  if (min < 60) return `${min}m 前`;
  const hr = Math.floor(min / 60);
  if (hr < 24) return `${hr}h 前`;
  return `${Math.floor(hr / 24)}d 前`;
}

/** 标题栏左侧「外部调用」对称脉冲胶囊（与「● N 个运行中」同套视觉语言，近 60 分钟有调用时才出现） */
export function OthersPulsePill({
  ticks,
  totalCallsInRange,
  lastCallAt,
  lastClient,
  clients,
  nowMs,
  pulseSeq,
  active,
  compact,
  onClick,
}: {
  ticks: readonly number[];
  totalCallsInRange: number;
  lastCallAt: number | null;
  lastClient: string | null;
  clients?: readonly OthersClientTicks[];
  nowMs: number;
  pulseSeq: number;
  active: boolean;
  /** 极窄窗省略应用名，仅留 M2 刻度 + 相对时间防止折行 */
  compact?: boolean;
  onClick: () => void;
}) {
  const [ringing, setRinging] = useState(false);
  const lastSeqRef = useRef(pulseSeq);

  useEffect(() => {
    if (pulseSeq <= 0 || pulseSeq === lastSeqRef.current) {
      lastSeqRef.current = pulseSeq;
      return;
    }
    lastSeqRef.current = pulseSeq;
    setRinging(true);
    const t = window.setTimeout(() => setRinging(false), 1450);
    return () => window.clearTimeout(t);
  }, [pulseSeq]);

  const ago = fmtRelativeAgo(lastCallAt, nowMs);
  const isVeryRecent = Boolean(lastCallAt && nowMs - lastCallAt < 5 * 60 * 1000);

  return (
    <Hint
      className="w-auto"
      openDelay={HINT_DELAY_DATA}
      content={
        <ActivityTicksHint
          ticks={ticks}
          totalCallsInRange={totalCallsInRange}
          lastCallAt={lastCallAt}
          lastClient={lastClient}
          clients={clients}
          nowMs={nowMs}
        />
      }
    >
      <button
        type="button"
        onClick={onClick}
        className={cn(
          "inline-flex shrink-0 items-center gap-1.5 rounded-full px-2.5 py-0.5 text-[11px] font-medium transition-colors",
          active
            ? "bg-src-others text-background"
            : isVeryRecent
              ? "bg-src-others-soft text-foreground ring-1 ring-inset ring-src-others-border hover:bg-src-others/25"
              : "bg-src-others-soft/80 text-src-others-text hover:bg-src-others-soft hover:text-foreground",
          ringing && "others-pill-pulse",
        )}
      >
        <ActivityTicks
          ticks={ticks}
          pulseSeq={pulseSeq}
          compact
          highlightRecent={!active}
          color={active ? "currentColor" : "var(--src-others)"}
        />
        {!compact && (
          <span className="tabular-nums">{lastClient ?? "外部"}</span>
        )}
        {ago && (
          <span
            className={cn(
              "font-normal tabular-nums",
              active ? "opacity-85" : isVeryRecent ? "text-foreground/80" : "opacity-75",
            )}
          >
            {compact ? ago : `· ${ago}`}
          </span>
        )}
      </button>
    </Hint>
  );
}

/** 近 60 分钟脉冲悬停卡（与 CDS 弹窗同一骨架） */
export function ActivityTicksHint({
  ticks,
  totalCallsInRange,
  lastCallAt,
  lastClient,
  clients,
  nowMs,
}: {
  ticks: readonly number[];
  totalCallsInRange: number;
  lastCallAt: number | null;
  lastClient?: string | null;
  clients?: readonly OthersClientTicks[];
  nowMs: number;
}) {
  const arr = ticks.length === 12 ? ticks : EMPTY_TICKS;
  const sum60m = arr.reduce((s, n) => s + n, 0);
  const peak = Math.max(...arr, 1);
  const ago = fmtRelativeAgo(lastCallAt, nowMs);

  return (
    <div className="w-[264px]">
      <div className="flex items-center justify-between gap-2 text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
        <span>外部调用 · 近 60 分钟脉冲</span>
        {ago && (
          <span className="font-mono text-text-secondary tabular-nums">
            {lastClient ? `${lastClient} · ${ago}` : ago}
          </span>
        )}
      </div>
      <div className="mt-1.5 flex items-baseline gap-1.5">
        <span className="text-[20px] font-semibold leading-none tabular-nums">
          {fmtNumber(sum60m)}
        </span>
        <span className="text-[11px] text-muted-foreground">次 / 近 1 小时</span>
        <span className="ml-auto font-mono text-[10.5px] text-muted-foreground tabular-nums">
          区间共 {fmtNumber(totalCallsInRange)}
        </span>
      </div>

      {/* 12 格微型柱状脉冲图（左旧右新渐亮，最右格近 5 分钟高亮） */}
      <div className="mt-2.5 flex h-[28px] items-end gap-[3px]">
        {arr.map((v, i) => {
          const active = v > 0;
          const ratio = active ? Math.log1p(v) / Math.log1p(peak) : 0;
          const h = active ? Math.round(5 + ratio * 23) : 2;
          const latest = active && i === 11;
          return (
            <div key={i} className="flex flex-1 flex-col items-center justify-end">
              <span
                className="w-full rounded-[2px]"
                style={{
                  height: `${h}px`,
                  background: latest ? "var(--cds-text-primary)" : "var(--src-others)",
                  opacity: latest ? 0.9 : active ? 0.35 + (i / 11) * 0.25 + ratio * 0.35 : 0.16,
                }}
              />
            </div>
          );
        })}
      </div>
      <div className="mt-1 flex items-center justify-between font-mono text-[9.5px] text-muted-foreground/75">
        <span>-60m</span>
        <span>-30m</span>
        <span>现在</span>
      </div>

      {clients && clients.length > 0 && (
        <div className="mt-2.5 space-y-1 border-t border-border/50 pt-2">
          {clients.map((c) => (
            <div key={c.client} className="flex items-center justify-between gap-2 text-[11px]">
              <span className="font-medium text-foreground/90">{c.client}</span>
              <span className="ml-auto flex items-center gap-2">
                <ActivityTicks ticks={c.ticks60m} compact highlightRecent />
                <span className="w-[34px] text-right font-mono text-[10.5px] text-muted-foreground tabular-nums">
                  {fmtNumber(c.calls60m)}
                </span>
              </span>
            </div>
          ))}
        </div>
      )}

      <div className="mt-2 border-t border-border/50 pt-1.5 text-[9.5px] leading-snug text-muted-foreground/75">
        点击直达「外部调用」页签 · 每 5 秒轻心跳更新，新调用到达时最右格瞬时弹起
      </div>
    </div>
  );
}
