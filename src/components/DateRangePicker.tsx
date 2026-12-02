import { useCallback, useMemo, useState } from "react";
import { CalendarRange, ChevronLeft, ChevronRight } from "lucide-react";
import type { Range } from "../api";
import { rangeForPreset } from "../data/range";
import type { Preset } from "../data/requests";
import { useTodayStart } from "../hooks/useTodayStart";
import { cn } from "@/lib/utils";
import { Dropdown, type DropdownOption } from "./Dropdown";

export type { Preset };

const PRESETS: Array<{ key: Preset; label: string }> = [
  { key: "today", label: "今天" },
  { key: "yesterday", label: "昨天" },
  { key: "24h", label: "24小时" },
  { key: "2d", label: "近两天" },
  { key: "thisWeek", label: "本周" },
  { key: "7d", label: "近 7 天" },
  { key: "thisMonth", label: "本月" },
  { key: "30d", label: "近 30 天" },
  { key: "all", label: "全部" },
];

const PRESET_KEY = "rangePreset";
const CUSTOM_KEY = "rangeCustom";
const PRESET_KEYS: Preset[] = [
  "today",
  "yesterday",
  "24h",
  "2d",
  "thisWeek",
  "7d",
  "thisMonth",
  "30d",
  "all",
  "custom",
];

export function isPreset(v: unknown): v is Preset {
  return typeof v === "string" && PRESET_KEYS.includes(v as Preset);
}

function readStoredPreset(): Preset {
  const v = localStorage.getItem(PRESET_KEY);
  return isPreset(v) ? v : "today";
}

function readStoredCustom(): { from: string; to: string } {
  try {
    const raw = JSON.parse(localStorage.getItem(CUSTOM_KEY) ?? "null") as { from?: unknown; to?: unknown } | null;
    if (raw && typeof raw.from === "string" && typeof raw.to === "string") {
      return { from: raw.from, to: raw.to };
    }
  } catch {
    // 坏数据按未设置处理
  }
  return { from: "", to: "" };
}

/** 把 preset（+ 自定义日期）换算成查询范围；支持外部偏好持久化同步 */
export function useRange(onPersist?: (patch: { rangePreset: Preset; rangeCustom?: { from: string; to: string } | null }) => void): {
  preset: Preset;
  setPreset: (p: Preset) => void;
  customFrom: string;
  customTo: string;
  setCustom: (from: string, to: string) => void;
  hydrateRange: (preset: Preset, custom?: { from?: string; to?: string } | null) => void;
  range: Range;
} {
  const [storedCustom] = useState(readStoredCustom);
  const [storedPreset] = useState(readStoredPreset);
  const initialPreset: Preset =
    storedPreset === "custom" && !storedCustom.from && !storedCustom.to ? "today" : storedPreset;
  const [preset, setPresetState] = useState<Preset>(initialPreset);
  const [customFrom, setCustomFrom] = useState(initialPreset === "custom" ? storedCustom.from : "");
  const [customTo, setCustomTo] = useState(initialPreset === "custom" ? storedCustom.to : "");
  const todayStart = useTodayStart();

  const setPreset = (p: Preset) => {
    setPresetState(p);
    localStorage.setItem(PRESET_KEY, p);
    if (p !== "custom") {
      setCustomFrom("");
      setCustomTo("");
      localStorage.removeItem(CUSTOM_KEY);
      onPersist?.({ rangePreset: p, rangeCustom: null });
    } else {
      onPersist?.({ rangePreset: p, rangeCustom: { from: customFrom, to: customTo } });
    }
  };

  const setCustom = (from: string, to: string) => {
    setCustomFrom(from);
    setCustomTo(to);
    if (from || to) {
      setPresetState("custom");
      localStorage.setItem(PRESET_KEY, "custom");
      localStorage.setItem(CUSTOM_KEY, JSON.stringify({ from, to }));
      onPersist?.({ rangePreset: "custom", rangeCustom: { from, to } });
    } else {
      localStorage.removeItem(CUSTOM_KEY);
      onPersist?.({ rangePreset: preset, rangeCustom: null });
    }
  };

  const hydrateRange = useCallback((p: Preset, custom?: { from?: string; to?: string } | null) => {
    const f = typeof custom?.from === "string" ? custom.from : "";
    const t = typeof custom?.to === "string" ? custom.to : "";
    if (p === "custom" && !f && !t) return;
    setPresetState(p);
    localStorage.setItem(PRESET_KEY, p);
    if (p === "custom") {
      setCustomFrom(f);
      setCustomTo(t);
      localStorage.setItem(CUSTOM_KEY, JSON.stringify({ from: f, to: t }));
    } else {
      setCustomFrom("");
      setCustomTo("");
      localStorage.removeItem(CUSTOM_KEY);
    }
  }, []);

  const range = useMemo(
    () => rangeForPreset(preset, todayStart, Date.now(), customFrom, customTo),
    [preset, todayStart, customFrom, customTo],
  );

  return { preset, setPreset, customFrom, customTo, setCustom, hydrateRange, range };
}

const DOW = ["一", "二", "三", "四", "五", "六", "日"];

function toKey(d: Date): string {
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

function parseKey(s: string): Date {
  return new Date(s + "T00:00:00");
}

type RangeCalendarProps = {
  from: string;
  to: string;
  onPick: (from: string, to: string) => void;
  onClear: () => void;
  onDone: () => void;
};

type CalMode = "days" | "months" | "years";
const YEARS_PER_PAGE = 12;

/** 范围日历（全量 Tailwind + CDS 动态主题令牌实现，零旧 CSS 依赖） */
function RangeCalendar({ from, to, onPick, onClear, onDone }: RangeCalendarProps) {
  const todayStart = useTodayStart();
  const now = useMemo(() => new Date(todayStart), [todayStart]);
  const nowY = now.getFullYear();
  const nowM = now.getMonth();
  const [view, setView] = useState(() => (from ? parseKey(from) : new Date()));
  const [mode, setMode] = useState<CalMode>("days");
  const [yearPage, setYearPage] = useState(
    () => Math.floor(view.getFullYear() / YEARS_PER_PAGE) * YEARS_PER_PAGE,
  );
  const vy = view.getFullYear();
  const vm = view.getMonth();
  const todayKey = toKey(now);

  const canNext =
    mode === "days"
      ? vy < nowY || (vy === nowY && vm < nowM)
      : mode === "months"
        ? vy < nowY
        : yearPage + YEARS_PER_PAGE <= nowY;

  const shift = (dir: number) => {
    if (mode === "days") setView(new Date(vy, vm + dir, 1));
    else if (mode === "months") setView(new Date(vy + dir, vm, 1));
    else setYearPage((p) => p + dir * YEARS_PER_PAGE);
  };

  const pickView = (y: number, m: number) => {
    if (y > nowY || (y === nowY && m > nowM)) setView(new Date(nowY, nowM, 1));
    else setView(new Date(y, m, 1));
    setMode("days");
  };

  const pad = (new Date(vy, vm, 1).getDay() + 6) % 7;
  const cells: Array<Date | null> = [];
  for (let i = 0; i < 42; i++) {
    const d = new Date(vy, vm, 1 - pad + i);
    cells.push(d.getMonth() === vm ? d : null);
  }

  const pick = (key: string) => {
    if (!from || to) onPick(key, "");
    else if (key >= from) onPick(from, key);
    else onPick(key, "");
  };

  const hint = !from ? "请选择开始日期" : !to ? "请选择结束日期" : `${from.slice(5)} ~ ${to.slice(5)}`;

  return (
    <div className="w-[252px] px-1.5 pb-1 pt-1.5">
      <div className="mb-1.5 flex items-center justify-between">
        <button
          type="button"
          className="inline-flex size-6 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          onClick={() => shift(-1)}
          aria-label={mode === "days" ? "上个月" : mode === "months" ? "上一年" : "上一组年份"}
        >
          <ChevronLeft size={14} />
        </button>
        {mode === "years" ? (
          <span className="text-[12.5px] font-semibold tabular-nums text-foreground">
            {yearPage} – {yearPage + YEARS_PER_PAGE - 1}
          </span>
        ) : (
          <span className="inline-flex items-center gap-0.5">
            <button
              type="button"
              className={cn(
                "rounded-md px-1.5 py-0.5 text-[12.5px] font-semibold tabular-nums transition-colors hover:bg-clay-soft hover:text-accent-text",
                mode === "months" ? "bg-clay-soft text-accent-text" : "text-foreground",
              )}
              onClick={() => {
                setYearPage(Math.floor(vy / YEARS_PER_PAGE) * YEARS_PER_PAGE);
                setMode("years");
              }}
            >
              {vy} 年
            </button>
            <button
              type="button"
              className="rounded-md px-1.5 py-0.5 text-[12.5px] font-semibold tabular-nums text-foreground transition-colors hover:bg-clay-soft hover:text-accent-text"
              onClick={() => setMode(mode === "months" ? "days" : "months")}
            >
              {vm + 1} 月
            </button>
          </span>
        )}
        <button
          type="button"
          className="inline-flex size-6 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground disabled:cursor-default disabled:opacity-35"
          onClick={() => shift(1)}
          aria-label={mode === "days" ? "下个月" : mode === "months" ? "下一年" : "下一组年份"}
          disabled={!canNext}
        >
          <ChevronRight size={14} />
        </button>
      </div>

      {mode === "days" && (
        <div className="grid grid-cols-7 gap-0.5">
          {DOW.map((d) => (
            <span key={d} className="text-center text-[11px] leading-6 text-muted-foreground">
              {d}
            </span>
          ))}
          {cells.map((d, i) => {
            if (!d) return <span key={`blank-${i}`} />;
            const key = toKey(d);
            const future = key > todayKey;
            const edge = key === from || key === to;
            const inRange = Boolean(from && to && key > from && key < to);
            const isToday = key === todayKey;
            return (
              <button
                key={key}
                type="button"
                disabled={future}
                onClick={() => pick(key)}
                className={cn(
                  "relative h-7 rounded-md text-[12px] tabular-nums transition-colors",
                  future
                    ? "cursor-default text-muted-foreground opacity-35"
                    : edge
                      ? "bg-primary font-medium text-primary-foreground"
                      : inRange
                        ? "rounded-none bg-clay-soft text-foreground"
                        : "text-foreground hover:bg-accent",
                )}
              >
                {d.getDate()}
                {isToday && (
                  <span
                    aria-hidden
                    className={cn(
                      "absolute bottom-[3px] left-1/2 size-[3px] -translate-x-1/2 rounded-full",
                      edge ? "bg-primary-foreground" : "bg-clay",
                    )}
                  />
                )}
              </button>
            );
          })}
        </div>
      )}

      {mode === "months" && (
        <div className="grid grid-cols-3 gap-1 py-0.5">
          {Array.from({ length: 12 }, (_, m) => {
            const future = vy === nowY && m > nowM;
            const selected = m === vm;
            const isToday = vy === nowY && m === nowM;
            return (
              <button
                key={m}
                type="button"
                disabled={future}
                onClick={() => pickView(vy, m)}
                className={cn(
                  "relative h-11 rounded-md text-[12.5px] tabular-nums transition-colors",
                  future
                    ? "cursor-default text-muted-foreground opacity-35"
                    : selected
                      ? "bg-primary font-medium text-primary-foreground"
                      : "text-foreground hover:bg-accent",
                )}
              >
                {m + 1} 月
                {isToday && (
                  <span
                    aria-hidden
                    className={cn(
                      "absolute bottom-1 left-1/2 size-[3px] -translate-x-1/2 rounded-full",
                      selected ? "bg-primary-foreground" : "bg-clay",
                    )}
                  />
                )}
              </button>
            );
          })}
        </div>
      )}

      {mode === "years" && (
        <div className="grid grid-cols-3 gap-1 py-0.5">
          {Array.from({ length: YEARS_PER_PAGE }, (_, i) => {
            const y = yearPage + i;
            const future = y > nowY;
            const selected = y === vy;
            const isToday = y === nowY;
            return (
              <button
                key={y}
                type="button"
                disabled={future}
                onClick={() => pickView(y, vm)}
                className={cn(
                  "relative h-11 rounded-md text-[12.5px] tabular-nums transition-colors",
                  future
                    ? "cursor-default text-muted-foreground opacity-35"
                    : selected
                      ? "bg-primary font-medium text-primary-foreground"
                      : "text-foreground hover:bg-accent",
                )}
              >
                {y}
                {isToday && (
                  <span
                    aria-hidden
                    className={cn(
                      "absolute bottom-1 left-1/2 size-[3px] -translate-x-1/2 rounded-full",
                      selected ? "bg-primary-foreground" : "bg-clay",
                    )}
                  />
                )}
              </button>
            );
          })}
        </div>
      )}

      <div className="mt-2 flex items-center justify-between">
        <span className="text-[11.5px] tabular-nums text-muted-foreground">{hint}</span>
        <span className="inline-flex gap-1.5">
          <button
            type="button"
            className="rounded-md border border-border px-2.5 py-0.5 text-[11.5px] text-muted-foreground transition-colors hover:border-[var(--cds-border-strong)] hover:text-foreground"
            onClick={onClear}
          >
            清空
          </button>
          <button
            type="button"
            className="rounded-md bg-primary px-2.5 py-0.5 text-[11.5px] font-medium text-primary-foreground transition-opacity hover:opacity-90 disabled:cursor-default disabled:opacity-45"
            onClick={onDone}
            disabled={!from || !to}
          >
            确定
          </button>
        </span>
      </div>
    </div>
  );
}

export function DateRangePicker({
  variant,
  menuPlacement,
  ...props
}: ReturnType<typeof useRange> & {
  variant?: "pill" | "field" | "icon";
  menuPlacement?: "below" | "above" | "right";
}) {
  const { preset, setPreset, customFrom, customTo, setCustom } = props;

  const options = useMemo<DropdownOption<Preset>[]>(() => {
    const customLabel =
      customFrom || customTo
        ? `${customFrom ? customFrom.slice(5) : "…"} ~ ${customTo ? customTo.slice(5) : "…"}`
        : "自定义";
    return [
      ...PRESETS.map((p) => ({ value: p.key, label: p.label })),
      { value: "custom", label: customLabel, keepOpen: true },
    ];
  }, [customFrom, customTo]);

  return (
    <Dropdown
      value={preset}
      options={options}
      onChange={setPreset}
      icon={CalendarRange}
      title="时间范围"
      variant={variant}
      menuPlacement={menuPlacement}
      extra={({ close }) =>
        preset === "custom" ? (
          <RangeCalendar
            from={customFrom}
            to={customTo}
            onPick={setCustom}
            onClear={() => setCustom("", "")}
            onDone={close}
          />
        ) : null
      }
    />
  );
}
