import { useEffect, useLayoutEffect, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { fmtTokens } from "@/format";
import { cn } from "@/lib/utils";

/** 28px 垂直细光柱 + 左右各 24px 静默缓冲 = 76px 额外行程 */
const SHIMMER_EXTRA_PX = 76;

/**
 * 实时吞吐（tok/s）→ 垂直细光柱物理流速（px/s）：
 * - 思考 / 首字等待 / L2 宽限期（≤5 tok/s）：22 px/s 极缓扫过
 * - 标准单路（110 tok/s）：~64 px/s
 * - 3 子智能体并发汇总（352 tok/s）：~112 px/s
 */
export function shimmerSpeedPxPerSec(tps: number): number {
  if (!tps || !isFinite(tps) || tps <= 5) return 22;
  const norm = Math.min(1, Math.asinh(tps / 150) / Math.asinh(450 / 150));
  return Number((28 + norm * 96).toFixed(1));
}

export function shimmerDurationSec(tps: number, widthPx = 200): number {
  const pxPerSec = shimmerSpeedPxPerSec(tps);
  const w = Math.max(60, widthPx || 200);
  return Number(((w + SHIMMER_EXTRA_PX) / pxPerSec).toFixed(2));
}

export function liveDotDurationSec(tps: number): number {
  if (!tps || !isFinite(tps) || tps <= 5) return 4.2;
  const pxPerSec = shimmerSpeedPxPerSec(tps);
  return Number(Math.max(1.5, Math.min(3.8, 190 / pxPerSec)).toFixed(2));
}

/**
 * 带垂直细光柱扫光的标题文本：
 * 内层 span 仅包裹文字自身宽度（inline-block max-w-full truncate），
 * 配合 ResizeObserver 实测文字像素宽度，确保：
 * 1. 所有对话光柱同宽（28px 垂直不倾斜）；
 * 2. 相同 tok/s 下，长短标题的光柱物理流速完全一致。
 */
export function ShimmerTitle({
  active,
  liveTps,
  className,
  title,
  children,
}: {
  active: boolean;
  liveTps: number;
  className?: string;
  title?: string;
  children: ReactNode;
}) {
  const spanRef = useRef<HTMLSpanElement>(null);
  const [widthPx, setWidthPx] = useState(200);

  useEffect(() => {
    if (!active) return;
    const el = spanRef.current;
    if (!el) return;
    const measure = () => {
      const w = Math.round(el.offsetWidth);
      if (w > 0) setWidthPx((prev) => (Math.abs(prev - w) <= 2 ? prev : w));
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, [active, children]);

  const style: CSSProperties | undefined = active
    ? ({ "--shimmer-dur": `${shimmerDurationSec(liveTps, widthPx)}s` } as CSSProperties)
    : undefined;

  return (
    <span className="flex min-w-0 flex-1 items-center">
      <span
        ref={spanRef}
        data-req-title
        title={title}
        style={style}
        className={cn("inline-block max-w-full truncate", active && "title-shimmer", className)}
      >
        {children}
      </span>
    </span>
  );
}

/**
 * 20 格密码锁滚筒（9→0 自上而下重复两遍）：
 * 静止态停在下半圈 idx = 10 + (9 - d)；
 * 数字递增 +k 时向上取槽 targetIdx = startIdx - steps，使 translate3d 向下移动，
 * 旧数字向下退场，新数字从上方滚入，与实体机械密码锁手感完全一致。
 */
const DRUM = ["9", "8", "7", "6", "5", "4", "3", "2", "1", "0", "9", "8", "7", "6", "5", "4", "3", "2", "1", "0"];

interface SlotRef {
  isDigit: boolean;
  ch: string;
  reel: HTMLSpanElement | null;
  timer?: number;
}

export function fmtDeltaTokens(n: number): string {
  if (n >= 1e6) return `+${(n / 1e6).toFixed(2)}M`;
  if (n >= 1e3) {
    const k = n / 1e3;
    return `+${k >= 100 || Number.isInteger(k) ? Math.round(k) : k.toFixed(1)}k`;
  }
  return `+${Math.round(n)}`;
}

/**
 * 密码锁式向下滚轮 Token 显示器：
 * - 首次挂载零动画（不乱转）；
 * - 后续刷新数值变化且 delayMs 到点后，仅变动的数字位向下滚位并短暂高亮。
 */
export function OdometerTokens({
  value,
  accentColor,
  rollDelayMs = 0,
  className,
}: {
  value: number;
  accentColor?: string;
  rollDelayMs?: number;
  className?: string;
}) {
  const wrapRef = useRef<HTMLSpanElement>(null);
  const stateRef = useRef<{
    mounted: boolean;
    value: number;
    text: string;
    slots: SlotRef[];
    delayTimer?: number;
    flashTimer?: number;
  }>({
    mounted: false,
    value,
    text: fmtTokens(value),
    slots: [],
  });

  const buildDom = (wrap: HTMLSpanElement, text: string): SlotRef[] => {
    wrap.textContent = "";
    const slots: SlotRef[] = [];
    for (const ch of text) {
      if (ch >= "0" && ch <= "9") {
        const slot = document.createElement("span");
        slot.className = "odo-slot";
        const reel = document.createElement("span");
        reel.className = "odo-reel";
        for (const d of DRUM) {
          const cell = document.createElement("span");
          cell.className = "odo-digit";
          cell.textContent = d;
          reel.appendChild(cell);
        }
        const idx = 10 + (9 - Number(ch));
        reel.style.transform = `translate3d(0, ${-idx * 1.25}em, 0)`;
        slot.appendChild(reel);
        wrap.appendChild(slot);
        slots.push({ isDigit: true, ch, reel });
      } else {
        const lit = document.createElement("span");
        lit.textContent = ch;
        wrap.appendChild(lit);
        slots.push({ isDigit: false, ch, reel: null });
      }
    }
    return slots;
  };

  useLayoutEffect(() => {
    const wrap = wrapRef.current;
    if (!wrap) return;
    const st = stateRef.current;
    const nextText = fmtTokens(value);

    if (!st.mounted) {
      st.mounted = true;
      st.value = value;
      st.text = nextText;
      st.slots = buildDom(wrap, nextText);
      return;
    }

    if (value === st.value) return;

    const prevText = st.text;
    const increased = value > st.value;
    st.value = value;

    const runRoll = () => {
      if (!wrapRef.current) return;
      const reduced = window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;
      if (reduced || !increased || prevText.length !== nextText.length) {
        st.slots.forEach((s) => s.timer && clearTimeout(s.timer));
        st.slots = buildDom(wrapRef.current, nextText);
        st.text = nextText;
        return;
      }

      const shapeSame = [...nextText].every((ch, i) => {
        const isD = ch >= "0" && ch <= "9";
        return st.slots[i]?.isDigit === isD && (isD || st.slots[i]?.ch === ch);
      });
      if (!shapeSame) {
        st.slots.forEach((s) => s.timer && clearTimeout(s.timer));
        st.slots = buildDom(wrapRef.current, nextText);
        st.text = nextText;
        return;
      }

      const changed: { s: SlotRef; oldD: number; newD: number }[] = [];
      for (let i = 0; i < nextText.length; i++) {
        const s = st.slots[i];
        if (s.isDigit && s.ch !== nextText[i]) {
          changed.push({ s, oldD: Number(s.ch), newD: Number(nextText[i]) });
        }
      }
      if (changed.length === 0) {
        st.text = nextText;
        return;
      }

      if (accentColor) {
        wrapRef.current.style.color = accentColor;
        if (st.flashTimer) clearTimeout(st.flashTimer);
        st.flashTimer = window.setTimeout(() => {
          if (wrapRef.current) wrapRef.current.style.color = "";
        }, 760);
      }

      changed.reverse().forEach(({ s, oldD, newD }, order) => {
        if (!s.reel) return;
        const steps = (newD - oldD + 10) % 10 || 10;
        const startIdx = 10 + (9 - oldD);
        const targetIdx = startIdx - steps;
        const canonIdx = 10 + (9 - newD);
        s.reel.style.transition = "none";
        s.reel.style.transform = `translate3d(0, ${-startIdx * 1.25}em, 0)`;
        void s.reel.offsetHeight;
        const dur = Math.min(760, 420 + steps * 44);
        const delay = order * 34;
        s.reel.style.transition = `transform ${dur}ms cubic-bezier(0.22, 1, 0.36, 1) ${delay}ms`;
        s.reel.style.transform = `translate3d(0, ${-targetIdx * 1.25}em, 0)`;
        s.ch = String(newD);
        if (s.timer) clearTimeout(s.timer);
        s.timer = window.setTimeout(() => {
          if (!s.reel) return;
          s.reel.style.transition = "none";
          s.reel.style.transform = `translate3d(0, ${-canonIdx * 1.25}em, 0)`;
        }, dur + delay + 40);
      });
      st.text = nextText;
    };

    if (st.delayTimer) clearTimeout(st.delayTimer);
    if (increased && rollDelayMs > 0) {
      st.delayTimer = window.setTimeout(runRoll, rollDelayMs);
    } else {
      runRoll();
    }
  }, [value, accentColor, rollDelayMs]);

  useEffect(() => {
    const st = stateRef.current;
    return () => {
      if (st.delayTimer) clearTimeout(st.delayTimer);
      if (st.flashTimer) clearTimeout(st.flashTimer);
      st.slots.forEach((s) => s.timer && clearTimeout(s.timer));
    };
  }, []);

  return <span ref={wrapRef} className={cn("odo-wrap", className)} />;
}
