import type { SourceId } from "../../shared/types";
import { SOURCE_ORDER, sourceColorHex } from "./sourceRegistry";
import type { AxisBucketMeta } from "./trendGranularity";
import type { ResolvedTheme } from "../theme";

export type SourceShare = {
  id: SourceId | string;
  value: number;
  share: number;
  hex: string;
};

/** 离散堆叠分段（供模型 / 供应商用量趋势使用，自下而上堆叠） */
export type FluidBarSegment = {
  id: string;
  label: string;
  value: number;
  hex: string;
};

export type FluidBarSegmentHit = FluidBarSegment & {
  y: number;
  h: number;
};

export type FluidBarItem = {
  key: string;
  label: string;
  total: number;
  bySource?: Record<string, number>;
  /** 传入非空数组时走玻璃分段堆叠模式（mode="stacked"） */
  segments?: FluidBarSegment[];
  /** 可选智能时间轴元数据（跨日/跨月/跨年小杠杠与分段锚标） */
  axisMeta?: AxisBucketMeta;
  cost?: number;
  /** 可选峰值标签；传入后仅在最高峰柱顶部显示克制微标 */
  peakLabel?: string;
};

export type FluidBarHit = {
  index: number;
  /** 柱体像素矩形 */
  x: number;
  y: number;
  w: number;
  h: number;
  /** 所属等分槽位像素边界（供温和列聚焦背景带与命中吸附使用） */
  slotX: number;
  slotW: number;
  trackTop: number;
  trackH: number;
  item: FluidBarItem;
  shares: SourceShare[];
  segments?: FluidBarSegmentHit[];
};

export type FluidChartLayout = {
  hits: FluidBarHit[];
  padL: number;
  padR: number;
  padT: number;
  padB: number;
  plotW: number;
  plotH: number;
  cssW: number;
  cssH: number;
};

// =========================================================================
// 1. OKLab 感知均匀色彩空间 + Jorge Jiménez Interleaved Gradient Noise
// =========================================================================

type Lab = [number, number, number];

function hexToRgb01(hex: string): [number, number, number] {
  const clean = hex.replace("#", "").trim();
  const norm =
    clean.length === 3
      ? clean
          .split("")
          .map((c) => c + c)
          .join("")
      : clean.slice(0, 6);
  const v = parseInt(norm, 16);
  if (!Number.isFinite(v)) return [0.85, 0.47, 0.34];
  return [((v >> 16) & 255) / 255, ((v >> 8) & 255) / 255, (v & 255) / 255];
}

function srgbToLin(c: number): number {
  return c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
}

function linToSrgb(c: number): number {
  const x = Math.max(0, Math.min(1, c));
  return x <= 0.0031308 ? 12.92 * x : 1.055 * Math.pow(x, 1 / 2.4) - 0.055;
}

export function rgbToOklab(r: number, g: number, b: number): Lab {
  const lr = srgbToLin(r);
  const lg = srgbToLin(g);
  const lb = srgbToLin(b);
  const l = Math.cbrt(0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb);
  const m = Math.cbrt(0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb);
  const s = Math.cbrt(0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb);
  return [
    0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s,
    1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s,
    0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s,
  ];
}

export function oklabToRgb255(L: number, a: number, b: number): [number, number, number] {
  const l_ = L + 0.3963377774 * a + 0.2158037573 * b;
  const m_ = L - 0.1055613458 * a - 0.0638541728 * b;
  const s_ = L - 0.0894841775 * a - 1.291485548 * b;
  const l = l_ * l_ * l_;
  const m = m_ * m_ * m_;
  const s = s_ * s_ * s_;
  const lr = +4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
  const lg = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
  const lb = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s;
  return [
    Math.round(linToSrgb(lr) * 255),
    Math.round(linToSrgb(lg) * 255),
    Math.round(linToSrgb(lb) * 255),
  ];
}

const labCache = new Map<string, Lab>();

export function hexToOklab(hex: string): Lab {
  const cached = labCache.get(hex);
  if (cached) return cached;
  const [r, g, b] = hexToRgb01(hex);
  const lab = rgbToOklab(r, g, b);
  labCache.set(hex, lab);
  return lab;
}

function rgb255ToHex(r: number, g: number, b: number): string {
  const h = (n: number) => Math.max(0, Math.min(255, Math.round(n))).toString(16).padStart(2, "0");
  return `#${h(r)}${h(g)}${h(b)}`;
}

/** Jorge Jiménez Interleaved Gradient Noise：比白噪声细腻无块感，天然呈苹果磨砂微粒扩散 */
function ign(x: number, y: number): number {
  const v = 52.9829189 * ((0.06711056 * x + 0.00583715 * y) % 1);
  return v - Math.floor(v);
}

/** Abramowitz & Stegun 7.1.26 误差函数近似（最大误差 < 1.5e-7），用于一维高斯段积分 */
function erf(x: number): number {
  const sign = x < 0 ? -1 : 1;
  const ax = Math.abs(x);
  const t = 1 / (1 + 0.3275911 * ax);
  const y =
    1 -
    (((((1.061405429 * t - 1.453152027) * t + 1.421413741) * t - 0.284496736) * t + 0.254829592) *
      t) *
      Math.exp(-(ax * ax));
  return sign * y;
}

function formatStopPct(t: number): string {
  const pct = Math.round(t * 1000) / 10;
  return Number.isInteger(pct) ? `${pct}%` : `${pct.toFixed(1)}%`;
}

/**
 * 彩度守护：OKLab 线性插值在互补色（如蓝/红）相遇时会相互抵消彩度导致发灰，
 * 将混合彩度按 guardStrength 温和回拉向各来源的期望彩度均值。
 */
function applyChromaGuard(
  L: number,
  A: number,
  B: number,
  labs: ReadonlyArray<Lab>,
  weights: ArrayLike<number>,
  count: number,
  guardStrength: number,
): [number, number, number, number] {
  let maxP = 0;
  let expectedC = 0;
  for (let k = 0; k < count; k++) {
    const p = weights[k];
    if (p > maxP) maxP = p;
    expectedC += p * Math.hypot(labs[k][1], labs[k][2]);
  }
  const mixC = Math.hypot(A, B);
  let nA = A;
  let nB = B;
  if (guardStrength > 0 && mixC > 0.008 && expectedC > mixC) {
    const targetC = mixC + guardStrength * (expectedC - mixC);
    const gain = Math.min(1.85, targetC / mixC);
    nA *= gain;
    nB *= gain;
  }
  const entropy = Math.max(0, 1 - maxP);
  return [L, nA, nB, entropy];
}

function hashStr(str: string): number {
  let h = 2166136261;
  for (let i = 0; i < str.length; i++) {
    h ^= str.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return (h >>> 0) / 4294967295;
}

/**
 * 复用单张模块级离屏 scratch canvas，避免每根柱子反复创建/销毁 DOM canvas，
 * 让 30–168 根柱子的单次静态烘焙保持在 2–8ms 以内。
 */
let scratchCanvas: HTMLCanvasElement | null = null;
let scratchCtx: CanvasRenderingContext2D | null = null;

function getScratch(pw: number, ph: number): { canvas: HTMLCanvasElement; ctx: CanvasRenderingContext2D } | null {
  if (typeof document === "undefined") return null;
  if (!scratchCanvas) {
    scratchCanvas = document.createElement("canvas");
    scratchCtx = scratchCanvas.getContext("2d", { willReadFrequently: false });
  }
  if (!scratchCtx) return null;
  if (scratchCanvas.width !== pw) scratchCanvas.width = pw;
  if (scratchCanvas.height !== ph) scratchCanvas.height = ph;
  return { canvas: scratchCanvas, ctx: scratchCtx };
}

function roundRectPath(
  ctx: CanvasRenderingContext2D,
  x: number,
  y: number,
  w: number,
  h: number,
  rt: number,
  rb = 0,
) {
  const rTop = Math.min(rt, w / 2, h / 2);
  const rBot = Math.min(rb, w / 2, h / 2);
  ctx.beginPath();
  ctx.moveTo(x + rTop, y);
  ctx.lineTo(x + w - rTop, y);
  ctx.quadraticCurveTo(x + w, y, x + w, y + rTop);
  ctx.lineTo(x + w, y + h - rBot);
  ctx.quadraticCurveTo(x + w, y + h, x + w - rBot, y + h);
  ctx.lineTo(x + rBot, y + h);
  ctx.quadraticCurveTo(x, y + h, x, y + h - rBot);
  ctx.lineTo(x, y + rTop);
  ctx.quadraticCurveTo(x, y, x + rTop, y);
  ctx.closePath();
}

// =========================================================================
// 2. 来源占比整理 & 衍生色阶（模型 / 供应商趋势同色系谐调色）
// =========================================================================

export function toSourceShares(
  bySource: Record<string, number> | undefined,
  theme: ResolvedTheme,
  fallbackHex?: string,
  fallbackTotal = 0,
): SourceShare[] {
  const entries: { id: string; value: number }[] = [];
  if (bySource) {
    const seen = new Set<string>();
    for (const id of SOURCE_ORDER) {
      const v = bySource[id] ?? 0;
      if (v > 0) {
        entries.push({ id, value: v });
        seen.add(id);
      }
    }
    for (const [id, v] of Object.entries(bySource)) {
      if (!seen.has(id) && v > 0) {
        entries.push({ id, value: v });
      }
    }
  }
  const total = entries.reduce((s, e) => s + e.value, 0);
  if (total > 0) {
    return entries.map((e) => ({
      id: e.id,
      value: e.value,
      share: e.value / total,
      hex: sourceColorHex(e.id, theme),
    }));
  }
  if (fallbackTotal > 0 && fallbackHex) {
    return [{ id: "accent", value: fallbackTotal, share: 1, hex: fallbackHex }];
  }
  return [];
}

/**
 * 在 OKLab 空间围绕来源主色生成同色系明度/彩度变体，
 * 用于「模型用量趋势 / 供应商用量趋势」区分同一来源下的多个模型或供应商。
 */
export function deriveSourceShade(
  sourceId: string,
  rankWithinSource: number,
  theme: ResolvedTheme,
): string {
  const baseHex = sourceColorHex(sourceId, theme);
  if (rankWithinSource <= 0) return baseHex;
  const [L, a, b] = hexToOklab(baseHex);
  const dark = theme === "dark";
  const chroma = Math.hypot(a, b);

  // 无彩色来源（如 zcode 深色珍珠白 / 浅色曜石黑）走纯明度阶梯，避免旋转零彩度导致同源多模型撞色
  if (chroma < 0.025) {
    const monoSteps = dark
      ? [0, -0.11, -0.22, -0.33, -0.44, -0.54]
      : [0, 0.12, 0.23, 0.34, 0.44, 0.53];
    const dL = monoSteps[rankWithinSource % monoSteps.length];
    const nL = Math.max(0.24, Math.min(0.94, L + dL));
    const [r, g, bl] = oklabToRgb255(nL, a * 0.85, b * 0.85);
    return rgb255ToHex(r, g, bl);
  }

  // 有彩色来源：交替向明/暗与轻微色相偏转展开，保证同源多个系列易分辨且不脏
  const offsets: Array<[number, number, number]> = dark
    ? [
        [0, 1, 0],
        [0.085, 0.86, 0.16],
        [-0.095, 0.92, -0.16],
        [0.145, 0.72, -0.22],
        [-0.145, 0.8, 0.22],
        [0.04, 0.64, 0.28],
      ]
    : [
        [0, 1, 0],
        [-0.085, 0.92, 0.16],
        [0.095, 0.84, -0.16],
        [-0.145, 0.82, -0.22],
        [0.14, 0.7, 0.22],
        [-0.04, 0.66, 0.28],
      ];
  const [dL, cMul, rot] = offsets[rankWithinSource % offsets.length];
  const cos = Math.cos(rot);
  const sin = Math.sin(rot);
  const na = (a * cos - b * sin) * cMul;
  const nb = (a * sin + b * cos) * cMul;
  const nL = Math.max(0.24, Math.min(0.86, L + dL));
  const [r, g, bl] = oklabToRgb255(nL, na, nb);
  return rgb255ToHex(r, g, bl);
}

// =========================================================================
// 3. 共享玻璃光学收尾（顶部弯月高光 + 侧折光 + 底部收暗 + 发丝内描边 + 基线染色倒影 + 峰值微标）
// =========================================================================

function paintGlassFinish(
  ctx: CanvasRenderingContext2D,
  bx: number,
  by: number,
  bw: number,
  bh: number,
  rTop: number,
  rBot: number,
  dark: boolean,
) {
  const dense = bw <= 6;

  // 顶部精准玻璃弯月面高光
  const topH = Math.min(dense ? 6 : 14, bh * 0.28);
  const topSpec = ctx.createLinearGradient(bx, by, bx, by + topH);
  topSpec.addColorStop(0, dark ? "rgba(255,255,255,0.34)" : "rgba(255,255,255,0.52)");
  topSpec.addColorStop(0.25, dark ? "rgba(255,255,255,0.08)" : "rgba(255,255,255,0.14)");
  topSpec.addColorStop(1, "rgba(255,255,255,0)");
  ctx.fillStyle = topSpec;
  ctx.fillRect(bx, by, bw, topH);

  // 高密度极细柱（如 7 天按小时 168 柱）收起宽侧光与重内描边，避免反吞柱色
  if (!dense) {
    const lw = Math.max(2, bw * 0.28);
    const sideSpec = ctx.createLinearGradient(bx, by, bx + lw, by);
    sideSpec.addColorStop(0, dark ? "rgba(255,255,255,0.14)" : "rgba(255,255,255,0.24)");
    sideSpec.addColorStop(1, "rgba(255,255,255,0)");
    ctx.fillStyle = sideSpec;
    ctx.fillRect(bx, by, lw, bh);
  }

  // 底部轻收暗（稳稳落于基线）
  const botH = Math.min(dense ? 8 : 16, bh * 0.24);
  const bShade = ctx.createLinearGradient(bx, by + bh - botH, bx, by + bh);
  bShade.addColorStop(0, "rgba(0,0,0,0)");
  bShade.addColorStop(1, dark ? "rgba(0,0,0,0.22)" : "rgba(0,0,0,0.07)");
  ctx.fillStyle = bShade;
  ctx.fillRect(bx, by + bh - botH, bw, botH);

  // 发丝内描边
  if (!dense) {
    const rim = ctx.createLinearGradient(bx, by, bx, by + bh);
    rim.addColorStop(0, dark ? "rgba(255,255,255,0.24)" : "rgba(255,255,255,0.45)");
    rim.addColorStop(0.5, dark ? "rgba(255,255,255,0.06)" : "rgba(0,0,0,0.04)");
    rim.addColorStop(1, dark ? "rgba(255,255,255,0.02)" : "rgba(0,0,0,0.08)");
    roundRectPath(
      ctx,
      bx + 0.5,
      by + 0.5,
      Math.max(1, bw - 1),
      Math.max(1, bh - 0.5),
      Math.max(1, rTop - 0.5),
      Math.max(0.5, rBot - 0.5),
    );
    ctx.strokeStyle = rim;
    ctx.lineWidth = 0.85;
    ctx.stroke();
  }
}

function paintBaselineReflection(
  ctx: CanvasRenderingContext2D,
  bx: number,
  bw: number,
  bh: number,
  baseY: number,
  bottomLab: Lab,
  dark: boolean,
  reflectionHeight: number,
  alphaScale = 1,
) {
  const [rr, rg, rb] = oklabToRgb255(bottomLab[0], bottomLab[1], bottomLab[2]);
  const refH = Math.min(reflectionHeight, Math.max(5, bh * 0.14));
  const refY = baseY + 1.5;
  ctx.save();
  const rGrad = ctx.createLinearGradient(bx, refY, bx, refY + refH);
  rGrad.addColorStop(0, `rgba(${rr},${rg},${rb},${(dark ? 0.25 : 0.15) * alphaScale})`);
  rGrad.addColorStop(0.55, `rgba(${rr},${rg},${rb},${(dark ? 0.07 : 0.04) * alphaScale})`);
  rGrad.addColorStop(1, `rgba(${rr},${rg},${rb},0)`);
  roundRectPath(ctx, bx, refY, bw, refH, 1, 2.5);
  ctx.fillStyle = rGrad;
  ctx.fill();
  ctx.restore();
}

function paintPeakPill(
  ctx: CanvasRenderingContext2D,
  bx: number,
  by: number,
  bw: number,
  bh: number,
  cssW: number,
  peakLabel: string,
  dark: boolean,
) {
  if (bh < 14) return;
  ctx.save();
  ctx.font = '600 10px "Segoe UI", ui-monospace, SFMono-Regular, Menlo, sans-serif';
  const tw = ctx.measureText(peakLabel).width;
  const pillW = Math.ceil(tw) + 16;
  const pillH = 17;
  const pillX = Math.max(4, Math.min(cssW - pillW - 4, bx + bw / 2 - pillW / 2));
  const pillY = Math.max(2, by - 21);
  roundRectPath(ctx, pillX, pillY, pillW, pillH, 8.5, 8.5);
  ctx.fillStyle = dark ? "rgba(36,36,34,0.92)" : "rgba(255,255,255,0.94)";
  ctx.fill();
  ctx.strokeStyle = dark ? "rgba(255,255,255,0.16)" : "rgba(0,0,0,0.12)";
  ctx.lineWidth = 0.8;
  ctx.stroke();
  ctx.fillStyle = dark ? "#f4f4f2" : "#161615";
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  ctx.fillText(peakLabel, pillX + pillW / 2, pillY + pillH / 2 + 0.5);
  ctx.restore();
}

// =========================================================================
// 4. 方向 A（blended）：磨砂玻璃 + 基线染色倒影 融合柱渲染器（无涡旋、无星点、零花哨）
// =========================================================================

export function paintFrostedGlassBar(
  ctx: CanvasRenderingContext2D,
  rect: { x: number; y: number; w: number; h: number; trackTop: number; trackH: number },
  shares: SourceShare[],
  opts: {
    theme: ResolvedTheme;
    barKey: string;
    cssW?: number;
    phase?: number;
    reflection?: boolean;
    reflectionHeight?: number;
    isPeak?: boolean;
    peakLabel?: string;
    highlightSeriesId?: string | null;
  },
) {
  const { x, y, w, h, trackTop, trackH } = rect;
  const dark = opts.theme === "dark";
  const reflection = opts.reflection ?? true;

  const active = shares.filter((s) => s.share > 0.001);
  if (!active.length || h < 2) {
    ctx.fillStyle = dark ? "rgba(255,255,255,0.06)" : "rgba(0,0,0,0.06)";
    ctx.fillRect(x, trackTop + trackH - 1.5, w, 1.5);
    return;
  }

  const bx = x;
  const bw = Math.max(2.5, w);
  const bh = Math.max(4, h);
  const by = y;
  const rTop = bw <= 6 ? Math.min(bw * 0.36, 2) : Math.min(bw * 0.34, 6);
  const rBot = 1;

  const sum = active.reduce((a, b) => a + b.share, 0);
  const segs: Array<{ id: string; frac: number; v0: number; v1: number; lab: Lab }> = [];
  let cursor = 1.0;
  for (let i = 0; i < active.length; i++) {
    const s = active[i];
    const frac = s.share / sum;
    const v1 = cursor;
    const v0 = i === active.length - 1 ? 0 : Math.max(0, cursor - frac);
    segs.push({
      id: s.id,
      frac,
      v0,
      v1,
      lab: hexToOklab(s.hex),
    });
    cursor = v0;
  }

  // 图例高亮过滤：若当前图例高亮某数据源且该柱不含该源，仅轻降自身饱和度与透明度
  const dimBar = Boolean(
    opts.highlightSeriesId && !segs.some((s) => s.id === opts.highlightSeriesId),
  );

  // 1) 离屏 OKLab 像素级 IGN 磨砂微粒柔焦基底（2 源用宽松高斯卷积，3+ 源用 2D 错位极光色团 + 彩度守护）
  const pw = Math.max(3, Math.min(96, Math.round(bw)));
  const ph = Math.max(6, Math.min(360, Math.round(bh)));
  const scratch = getScratch(pw, ph);
  if (!scratch) return;
  const { canvas: off, ctx: octx } = scratch;
  const img = octx.createImageData(pw, ph);
  const data = img.data;

  const seed = hashStr(opts.barKey);
  const p0 = opts.phase ?? seed * 6.2831853;
  const tiltSign = seed > 0.5 ? 1 : -1;
  const satFactor = dark ? 1.02 : 0.98;
  const xBase = Math.round(x);
  const yBase = Math.round(by);
  const segCount = segs.length;
  const segLabs = segs.map((s) => s.lab);
  // bounds 按从底到顶单调递减 [1, ..., 0]，使每段积分 w_k = cdf[k] - cdf[k + 1] 望远镜求和精确闭合
  const bounds = segCount > 1 ? new Float64Array(segCount + 1) : null;
  const cdfs = segCount > 1 ? new Float64Array(segCount + 1) : null;
  const ws = segCount > 1 ? new Float64Array(segCount) : null;
  const meshU = segCount >= 3 ? new Float64Array(segCount) : null;
  const meshVMid = segCount >= 3 ? new Float64Array(segCount) : null;
  const meshSqrtFrac = segCount >= 3 ? new Float64Array(segCount) : null;
  if (bounds) {
    bounds[0] = 1;
    for (let k = 0; k < segCount; k++) bounds[k + 1] = segs[k].v0;
    bounds[segCount] = 0;
  }
  if (meshU && meshVMid && meshSqrtFrac) {
    for (let k = 0; k < segCount; k++) {
      meshU[k] = k % 3 === 0 ? 0.24 : k % 3 === 1 ? 0.8 : 0.42;
      meshVMid[k] = (segs[k].v0 + segs[k].v1) * 0.5;
      meshSqrtFrac[k] = Math.sqrt(segs[k].frac);
    }
  }
  const sigma = 0.11;
  const invRt2Sigma = 1 / (Math.SQRT2 * sigma);
  const invRt2SigmaDiff = 1 / (Math.SQRT2 * sigma * 0.92);

  for (let py = 0; py < ph; py++) {
    const v = (py + 0.5) / ph;
    const vertGrad = (0.42 - v) * (dark ? 0.085 : 0.055);
    for (let px = 0; px < pw; px++) {
      const u = (px + 0.5) / pw;
      const gentleArc = 0.042 * Math.sin(u * Math.PI * 1.35 + p0) + (u - 0.5) * 0.055 * tiltSign;
      const noise = ign(px + xBase, py + yBase) - 0.5;

      let L = 0;
      let A = 0;
      let B = 0;
      let entropy = 0;

      if (segCount === 1) {
        const lab = segs[0].lab;
        L = lab[0];
        A = lab[1];
        B = lab[2];
      } else if (segCount >= 3 && ws && meshU && meshVMid && meshSqrtFrac) {
        // 3+ 源：2D 错位极光色团，水平错开各源重心避免中间源被两侧压平
        const vBaseRaw = v + gentleArc * 0.65;
        const vBase = vBaseRaw < 0 ? 0 : vBaseRaw > 1 ? 1 : vBaseRaw;
        const vDiffRaw = vBase + noise * 0.085;
        const vDiff = vDiffRaw < 0 ? 0 : vDiffRaw > 1 ? 1 : vDiffRaw;
        let wSum = 0;
        for (let k = 0; k < segCount; k++) {
          const seg = segs[k];
          const vInt = Math.max(
            0,
            erf((seg.v1 - vDiff) * invRt2Sigma) - erf((seg.v0 - vDiff) * invRt2Sigma),
          );
          const duC = u - meshU[k];
          const horizBias = 0.55 + 0.85 * Math.exp(-(duC * duC) / 0.28);
          const dvC = (vDiff - meshVMid[k]) / Math.max(0.14, seg.frac * 0.72);
          const blob =
            meshSqrtFrac[k] * 0.32 * Math.exp(-0.5 * (dvC * dvC + (duC * duC) / 0.34));
          const wk = vInt * horizBias + blob + 1e-6;
          ws[k] = wk;
          wSum += wk;
        }
        for (let k = 0; k < segCount; k++) {
          const p = ws[k] / wSum;
          ws[k] = p;
          const lab = segLabs[k];
          L += p * lab[0];
          A += p * lab[1];
          B += p * lab[2];
        }
        [L, A, B, entropy] = applyChromaGuard(L, A, B, segLabs, ws, segCount, 0.55);
      } else if (bounds && cdfs && ws) {
        // 2 源：大半径柔焦一维高斯卷积 + IGN 磨砂微粒扩散
        const vBase = v + gentleArc;
        const vClamped = vBase < 0 ? 0 : vBase > 1 ? 1 : vBase;
        for (let b = 0; b <= segCount; b++) {
          cdfs[b] = erf((bounds[b] - vClamped) * invRt2Sigma);
        }
        const wSum1 = Math.max(1e-9, cdfs[0] - cdfs[segCount]);
        let maxP = 0;
        for (let k = 0; k < segCount; k++) {
          const p = (cdfs[k] - cdfs[k + 1]) / wSum1;
          if (p > maxP) maxP = p;
        }
        const roughEnt = Math.max(0, 1 - maxP);

        const vDiffRaw = vBase + noise * (0.015 + roughEnt * 0.12);
        const vDiff = vDiffRaw < 0 ? 0 : vDiffRaw > 1 ? 1 : vDiffRaw;
        for (let b = 0; b <= segCount; b++) {
          cdfs[b] = erf((bounds[b] - vDiff) * invRt2SigmaDiff);
        }
        const wSum2 = Math.max(1e-9, cdfs[0] - cdfs[segCount]);
        for (let k = 0; k < segCount; k++) {
          const p = Math.max(0, (cdfs[k] - cdfs[k + 1]) / wSum2);
          ws[k] = p;
          const lab = segLabs[k];
          L += p * lab[0];
          A += p * lab[1];
          B += p * lab[2];
        }
        [L, A, B, entropy] = applyChromaGuard(L, A, B, segLabs, ws, segCount, 0.42);
      }

      const du = (u - 0.36) / 0.36;
      const cylLight = Math.exp(-(du * du)) * 0.058;
      const edgeRoll = Math.pow(Math.abs(u - 0.5) * 2, 2.4) * (dark ? 0.062 : 0.038);
      const seamLift = entropy * (dark ? 0.018 : 0.014);
      const frostGrain = noise * 0.02;

      L = Math.max(0.08, Math.min(0.95, L + vertGrad + cylLight - edgeRoll + seamLift + frostGrain));
      const cMul = satFactor * (1 + entropy * 0.14);
      A *= cMul;
      B *= cMul;

      const [R, G, Bl] = oklabToRgb255(L, A, B);
      const idx = (py * pw + px) * 4;
      data[idx] = R;
      data[idx + 1] = G;
      data[idx + 2] = Bl;
      data[idx + 3] = 255;
    }
  }
  octx.putImageData(img, 0, 0);

  // 2) 裁剪绘制磨砂玻璃柱体 + 统一光学收尾
  ctx.save();
  if (dimBar) ctx.globalAlpha = 0.28;
  roundRectPath(ctx, bx, by, bw, bh, rTop, rBot);
  ctx.clip();
  ctx.drawImage(off, bx, by, bw, bh);
  paintGlassFinish(ctx, bx, by, bw, bh, rTop, rBot, dark);
  ctx.restore();

  // 3) 基线下方柔和染色镜面倒影（取底部来源色）
  if (reflection) {
    paintBaselineReflection(
      ctx,
      bx,
      bw,
      bh,
      trackTop + trackH,
      segs[0].lab,
      dark,
      opts.reflectionHeight ?? 10,
      dimBar ? 0.28 : 1,
    );
  }

  // 4) 可选峰值静谧微标
  if (opts.isPeak && opts.peakLabel) {
    paintPeakPill(ctx, bx, by, bw, bh, opts.cssW ?? bx + bw + 40, opts.peakLabel, dark);
  }
}

// =========================================================================
// 5. 方向 A（stacked）：离散分段磨砂玻璃堆叠柱（模型 / 供应商趋势专用，清晰边界 + 统一玻璃质感）
// =========================================================================

function paintFrostedStackedBar(
  ctx: CanvasRenderingContext2D,
  rect: { x: number; y: number; w: number; h: number; trackTop: number; trackH: number },
  segments: FluidBarSegment[],
  opts: {
    theme: ResolvedTheme;
    cssW: number;
    reflection?: boolean;
    reflectionHeight?: number;
    isPeak?: boolean;
    peakLabel?: string;
    highlightSeriesId?: string | null;
  },
): FluidBarSegmentHit[] {
  const { x, y, w, h, trackTop, trackH } = rect;
  const dark = opts.theme === "dark";
  const reflection = opts.reflection ?? true;
  const active = segments.filter((s) => s.value > 0);
  if (!active.length || h < 2) {
    ctx.fillStyle = dark ? "rgba(255,255,255,0.06)" : "rgba(0,0,0,0.06)";
    ctx.fillRect(x, trackTop + trackH - 1.5, w, 1.5);
    return [];
  }

  const bx = x;
  const bw = Math.max(2.5, w);
  const bh = Math.max(4, h);
  const by = y;
  const rTop = bw <= 6 ? Math.min(bw * 0.36, 2) : Math.min(bw * 0.34, 6);
  const rBot = 1;

  const total = active.reduce((s, seg) => s + seg.value, 0);
  if (total <= 0) return [];

  // 自下而上分配各段像素高度（极小非零段保 1.5px 可见，剩余按比例分配，总和精确等于 bh）
  const segHits: FluidBarSegmentHit[] = [];
  const rawHeights = active.map((s) => (s.value / total) * bh);
  const minSegH = bh >= active.length * 2 ? 1.5 : 0;
  let adjusted = rawHeights.map((rh) => (rh < minSegH ? minSegH : rh));
  const sumH = adjusted.reduce((a, b) => a + b, 0);
  if (sumH > 0) {
    const scale = bh / sumH;
    adjusted = adjusted.map((ah) => ah * scale);
  }

  let cursorBottom = by + bh;
  for (let i = 0; i < active.length; i++) {
    const seg = active[i];
    const sh = i === active.length - 1 ? Math.max(0.5, cursorBottom - by) : adjusted[i];
    const sy = cursorBottom - sh;
    segHits.push({ ...seg, y: sy, h: sh });
    cursorBottom = sy;
  }

  const hl = opts.highlightSeriesId;
  const hasHighlightMatch = hl ? segHits.some((s) => s.id === hl) : false;

  ctx.save();
  roundRectPath(ctx, bx, by, bw, bh, rTop, rBot);
  ctx.clip();

  // 逐段绘制带温和圆柱受光的玻璃色段 + 1px 清晰分段线
  const sepColor = dark ? "rgba(18,18,17,0.52)" : "rgba(255,255,255,0.62)";
  for (let i = 0; i < segHits.length; i++) {
    const seg = segHits[i];
    const lab = hexToOklab(seg.hex);
    const dimmed = Boolean(hl && seg.id !== hl);
    const [rHi, gHi, bHi] = oklabToRgb255(
      Math.min(0.95, lab[0] + (dark ? 0.055 : 0.045)),
      lab[1] * 1.03,
      lab[2] * 1.03,
    );
    const [rMid, gMid, bMid] = oklabToRgb255(lab[0], lab[1], lab[2]);
    const [rLo, gLo, bLo] = oklabToRgb255(
      Math.max(0.08, lab[0] - (dark ? 0.055 : 0.04)),
      lab[1] * 0.98,
      lab[2] * 0.98,
    );

    ctx.save();
    if (dimmed) ctx.globalAlpha = 0.24;
    // 横向柔和圆柱立体光（与方向 A 磨砂玻璃的 du=(u-0.36) 光场呼应）
    const grad = ctx.createLinearGradient(bx, seg.y, bx + bw, seg.y);
    grad.addColorStop(0, `rgb(${rMid},${gMid},${bMid})`);
    grad.addColorStop(0.36, `rgb(${rHi},${gHi},${bHi})`);
    grad.addColorStop(1, `rgb(${rLo},${gLo},${bLo})`);
    ctx.fillStyle = grad;
    ctx.fillRect(bx, seg.y, bw, seg.h + 0.5);

    // 段落间极细 1px 玻璃切缝（保证相邻同色系模型边界清晰）
    if (i > 0 && seg.h >= 2.5 && bh >= 10) {
      ctx.fillStyle = sepColor;
      ctx.fillRect(bx, Math.round(seg.y + seg.h) - 0.5, bw, 1);
    }
    ctx.restore();
  }

  // 与 blended 完全同源的玻璃表面光学收尾
  ctx.save();
  if (hl && !hasHighlightMatch) ctx.globalAlpha = 0.28;
  paintGlassFinish(ctx, bx, by, bw, bh, rTop, rBot, dark);
  ctx.restore();
  ctx.restore();

  // 基线柔和染色倒影（取底层主段色彩，与用量趋势 100% 统一）
  if (reflection && segHits.length > 0) {
    const botSeg = segHits[0];
    const botDimmed = Boolean(hl && botSeg.id !== hl);
    paintBaselineReflection(
      ctx,
      bx,
      bw,
      bh,
      trackTop + trackH,
      hexToOklab(botSeg.hex),
      dark,
      opts.reflectionHeight ?? 10,
      botDimmed ? 0.24 : 1,
    );
  }

  if (opts.isPeak && opts.peakLabel) {
    paintPeakPill(ctx, bx, by, bw, bh, opts.cssW, opts.peakLabel, dark);
  }

  return segHits;
}

// =========================================================================
// 6. 轻量 OKLab CSS 极光融合（2D 错角光晕用于热力格 & 合计柱，一维柔焦用于横向分布条）
// =========================================================================

/** 3+ 来源 2D 极光错角锚点（左下 / 右下 / 左上 / 右上 / 中下 / 中上），避免任何来源被夹心压平 */
const AURORA_ANCHORS: ReadonlyArray<readonly [number, number]> = [
  [14, 92],
  [88, 86],
  [14, 14],
  [88, 14],
  [50, 92],
  [50, 14],
];

function buildLinearErfCss(
  effective: Array<{ share: number; lab: Lab }>,
  opts: {
    direction: string;
    alpha: number;
    dark: boolean;
    sigma: number;
    chromaGuard: number;
    seamLift: number;
  },
): string {
  const segs: Array<{ v0: number; v1: number; lab: Lab }> = [];
  const bounds: number[] = [0];
  let cursor = 0;
  for (let i = 0; i < effective.length; i++) {
    const v0 = cursor;
    const v1 = i === effective.length - 1 ? 1 : Math.min(1, cursor + effective[i].share);
    segs.push({ v0, v1, lab: effective[i].lab });
    bounds.push(v1);
    cursor = v1;
  }

  const { sigma, alpha, dark, chromaGuard, seamLift } = opts;
  const invRt2Sigma = 1 / (Math.SQRT2 * sigma);
  const rawTs: number[] = [0, 1];
  for (const seg of segs) {
    rawTs.push((seg.v0 + seg.v1) * 0.5);
  }
  for (let bi = 1; bi < bounds.length - 1; bi++) {
    const b = bounds[bi];
    rawTs.push(
      Math.max(0, b - 1.5 * sigma),
      Math.max(0, b - 0.7 * sigma),
      b,
      Math.min(1, b + 0.7 * sigma),
      Math.min(1, b + 1.5 * sigma),
    );
  }
  rawTs.sort((a, b) => a - b);
  const ts: number[] = [];
  for (const t of rawTs) {
    if (ts.length === 0 || t - ts[ts.length - 1] > 0.012) {
      ts.push(t);
    }
  }
  if (ts[ts.length - 1] < 1) ts[ts.length - 1] = 1;

  const labs = segs.map((s) => s.lab);
  const cdfs = new Float64Array(bounds.length);
  const ws = new Float64Array(segs.length);
  const stops: string[] = [];
  const alphaStr = alpha >= 0.999 ? null : alpha.toFixed(3);
  for (const t of ts) {
    for (let bi = 0; bi < bounds.length; bi++) {
      cdfs[bi] = erf((bounds[bi] - t) * invRt2Sigma);
    }
    const wSum = Math.max(1e-9, cdfs[bounds.length - 1] - cdfs[0]);
    let L = 0;
    let A = 0;
    let B = 0;
    for (let k = 0; k < segs.length; k++) {
      const p = Math.max(0, (cdfs[k + 1] - cdfs[k]) / wSum);
      ws[k] = p;
      L += p * labs[k][0];
      A += p * labs[k][1];
      B += p * labs[k][2];
    }
    const [gL, gA, gB, entropy] = applyChromaGuard(L, A, B, labs, ws, segs.length, chromaGuard);
    const nL = Math.min(0.95, gL + entropy * (dark ? seamLift : seamLift * 0.65));
    const cMul = 1 + entropy * 0.1;
    const [r, g, b] = oklabToRgb255(nL, gA * cMul, gB * cMul);
    const color = alphaStr ? `rgba(${r},${g},${b},${alphaStr})` : `rgb(${r},${g},${b})`;
    stops.push(`${color} ${formatStopPct(t)}`);
  }
  return `linear-gradient(${opts.direction}, ${stops.join(", ")})`;
}

export function buildOklabCssGradient(
  bySource: Record<string, number> | undefined,
  theme: ResolvedTheme,
  opts?: {
    alpha?: number;
    direction?: "to top" | "to right";
    fallbackHex?: string;
    fallbackTotal?: number;
  },
): string | null {
  const shares = toSourceShares(bySource, theme, opts?.fallbackHex, opts?.fallbackTotal ?? 0);
  if (shares.length === 0) return null;
  const alpha = Math.max(0.05, Math.min(1, opts?.alpha ?? 1));
  const dark = theme === "dark";

  const active = shares.filter((s) => s.share > 0.001);
  const chosen = active.length > 0 ? active : shares;
  const sum = chosen.reduce((acc, s) => acc + s.share, 0);
  const effective = chosen.map((s) => ({
    id: s.id,
    share: s.share / sum,
    lab: hexToOklab(s.hex),
  }));

  if (effective.length === 1) {
    const [r, g, b] = oklabToRgb255(effective[0].lab[0], effective[0].lab[1], effective[0].lab[2]);
    return alpha >= 0.999 ? `rgb(${r},${g},${b})` : `rgba(${r},${g},${b},${alpha.toFixed(3)})`;
  }

  // 横向分布条（6px 细条）：走大半径一维柔焦 + 彩度守护
  if (opts?.direction === "to right") {
    return buildLinearErfCss(effective, {
      direction: "to right",
      alpha,
      dark,
      sigma: 0.095,
      chromaGuard: 0.65,
      seamLift: 0.012,
    });
  }

  // 2 源小格：自下而上大半径柔焦，与合计小柱/Canvas 融合柱保持方向统一且整行扫视更稳
  if (effective.length === 2) {
    return buildLinearErfCss(effective, {
      direction: "to top",
      alpha,
      dark,
      sigma: 0.125,
      chromaGuard: 0.42,
      seamLift: 0.016,
    });
  }

  // 3+ 源小格：2D 极光错角晕染（主色铺底，其余来源按 SOURCE_ORDER 锚定对角做平滑高斯光晕）
  // 提示：调用方应传 alpha=1 并在填充层外用 CSS opacity 控制档位明暗，避免多层径向叠加抬高不透明度
  const sortedByShare = [...effective].sort((a, b) => b.share - a.share);
  const base = sortedByShare[0];
  const [br, bg, bb] = oklabToRgb255(base.lab[0], base.lab[1], base.lab[2]);
  const orderIndex = (id: string) => {
    const idx = SOURCE_ORDER.indexOf(id as SourceId);
    return idx >= 0 ? idx : SOURCE_ORDER.length;
  };
  const minors = sortedByShare.slice(1).sort((a, b) => orderIndex(a.id) - orderIndex(b.id));
  const layers: string[] = [];
  for (let i = 0; i < minors.length && i < AURORA_ANCHORS.length; i++) {
    const m = minors[i];
    const [ax, ay] = AURORA_ANCHORS[i];
    const [r, g, b] = oklabToRgb255(m.lab[0], m.lab[1], m.lab[2]);
    const scale = Math.max(0.48, Math.min(1.16, 0.32 + Math.sqrt(m.share) * 1.18));
    const rx = Math.round(90 * scale);
    const ry = Math.round(86 * scale);
    const peakA = Math.min(0.96, 0.52 + Math.sqrt(m.share) * 0.82) * alpha;
    layers.push(
      `radial-gradient(ellipse ${rx}% ${ry}% at ${ax}% ${ay}%, rgba(${r},${g},${b},${peakA.toFixed(3)}) 0%, rgba(${r},${g},${b},${(peakA * 0.82).toFixed(3)}) 26%, rgba(${r},${g},${b},${(peakA * 0.42).toFixed(3)}) 52%, rgba(${r},${g},${b},${(peakA * 0.12).toFixed(3)}) 76%, rgba(${r},${g},${b},0) 96%)`,
    );
  }
  layers.push(alpha >= 0.999 ? `rgb(${br},${bg},${bb})` : `rgba(${br},${bg},${bb},${alpha.toFixed(3)})`);
  return layers.join(", ");
}

// =========================================================================
// 7. 智能 X 轴分组与日界/月界小杠杠计算
// =========================================================================

interface AxisGroupSpan {
  key: string;
  label: string;
  start: number;
  end: number; // inclusive
  isDayGroup: boolean;
}

function computeAxisGroups(items: FluidBarItem[]): AxisGroupSpan[] {
  const groups: AxisGroupSpan[] = [];
  for (let i = 0; i < items.length; i++) {
    const meta = items[i].axisMeta;
    if (!meta?.groupKey) continue;
    const prev = groups[groups.length - 1];
    if (prev && prev.key === meta.groupKey) {
      prev.end = i;
    } else {
      groups.push({
        key: meta.groupKey,
        label: meta.groupLabel ?? meta.groupKey,
        start: i,
        end: i,
        isDayGroup: Boolean(meta.isDayGroup),
      });
    }
  }
  return groups;
}

// =========================================================================
// 8. 完整单 Canvas 静态柱图渲染（等分槽位、支持 blended / stacked、智能日界轴、零常驻动画）
// =========================================================================

const AXIS_FONT = '500 11px ui-monospace, "SFMono-Regular", "Segoe UI", "Microsoft YaHei", sans-serif';
const GROUP_FONT = '500 10.5px "Segoe UI", "PingFang SC", "Microsoft YaHei", system-ui, sans-serif';

export function renderFluidBarChart(
  canvas: HTMLCanvasElement,
  items: FluidBarItem[],
  opts: {
    cssW: number;
    cssH: number;
    theme: ResolvedTheme;
    mode?: "blended" | "stacked";
    fallbackHex?: string;
    showYAxis?: boolean;
    formatY?: (v: number) => string;
    showCostLine?: boolean;
    formatCost?: (v: number) => string;
    costStroke?: string;
    gridLines?: number;
    reflection?: boolean;
    reflectionHeight?: number;
    maxBarWidth?: number;
    minBarHeight?: number;
    xLabelStep?: number;
    showXLabels?: boolean;
    showPeakBadge?: boolean;
    prefix?: string;
    highlightSeriesId?: string | null;
    padLeft?: number;
    padRight?: number;
  },
): FluidChartLayout {
  const cssW = Math.max(180, Math.round(opts.cssW));
  const cssH = Math.max(96, Math.round(opts.cssH));
  const dpr = Math.min(window.devicePixelRatio || 1, 2);

  if (canvas.width !== Math.round(cssW * dpr)) canvas.width = Math.round(cssW * dpr);
  if (canvas.height !== Math.round(cssH * dpr)) canvas.height = Math.round(cssH * dpr);

  const ctx = canvas.getContext("2d");
  if (!ctx) {
    return { hits: [], padL: 0, padR: 0, padT: 0, padB: 0, plotW: cssW, plotH: cssH, cssW, cssH };
  }
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, cssW, cssH);

  const dark = opts.theme === "dark";
  const reflection = opts.reflection ?? true;
  const reflectionHeight = opts.reflectionHeight ?? 10;
  const showYAxis = opts.showYAxis ?? false;
  const showCostLine = Boolean(opts.showCostLine && items.some((it) => (it.cost ?? 0) > 0));
  const showXLabels = opts.showXLabels ?? true;
  const showPeakBadge = opts.showPeakBadge ?? false;

  const padL = opts.padLeft ?? (showYAxis ? 56 : 8);
  const padR = opts.padRight ?? (showCostLine ? 48 : 12);
  const padT = showPeakBadge ? 26 : 10;

  const n = items.length;
  const plotW = Math.max(40, cssW - padL - padR);
  const slotW = n > 0 ? plotW / n : plotW;

  // 判断底部 X 轴排版模式：
  // 1) 跨日小时且每槽够宽（24h 跨 2 天）：主行显示小时 + 次行显示日期段锚标 + 日界小杠杠
  // 2) 跨多日高密度小时（如 7d 168 桶，slotW < 18）：单行直接按日界分割，每段居中显示清晰日期
  // 3) 常规单行刻度（单日小时 / 多日 / 周 / 月），跨月/跨年处画轻分割杠
  const groups = showXLabels ? computeAxisGroups(items) : [];
  const hasMultiGroups = groups.length > 1;
  const isMultiDayHourly = hasMultiGroups && groups.every((g) => g.isDayGroup);
  const denseGroupOnly = isMultiDayHourly && slotW < 18;
  const twoRowAxis = showXLabels && isMultiDayHourly && !denseGroupOnly;

  const refBand = reflection ? reflectionHeight + 3 : 2;
  const padB = !showXLabels
    ? reflection
      ? reflectionHeight + 6
      : 6
    : twoRowAxis
      ? refBand + 34
      : refBand + 20;
  const plotH = Math.max(36, cssH - padT - padB);
  const baseY = padT + plotH;

  const rawMax = items.reduce((m, it) => (it.total > m ? it.total : m), 0);
  const maxV = rawMax > 0 ? rawMax : 1;
  let peakIdx = -1;
  let peakVal = 0;
  items.forEach((it, i) => {
    if (it.total > peakVal) {
      peakVal = it.total;
      peakIdx = i;
    }
  });

  // 1) 水平虚线网格 + 左右 Y 轴刻度（统一 11px 清晰字体）
  ctx.save();
  const grids = opts.gridLines ?? 3;
  ctx.strokeStyle = dark ? "rgba(255,255,255,0.065)" : "rgba(0,0,0,0.065)";
  ctx.setLineDash([2, 6]);
  ctx.lineWidth = 1;
  const tickColor = dark ? "#97958e" : "#6c6a64";
  const groupColor = dark ? "#b2b0a8" : "#55534e";
  const costColor = opts.costStroke ?? (dark ? "#e8d0b0" : "#825636");
  const maxCost = showCostLine ? Math.max(0.0001, ...items.map((it) => it.cost ?? 0)) : 0;

  for (let g = 1; g <= grids; g++) {
    const gy = Math.round(padT + plotH * (1 - g / grids)) + 0.5;
    ctx.beginPath();
    ctx.moveTo(padL, gy);
    ctx.lineTo(cssW - padR, gy);
    ctx.stroke();

    if (showYAxis && opts.formatY) {
      ctx.fillStyle = tickColor;
      ctx.font = AXIS_FONT;
      ctx.textAlign = "right";
      ctx.textBaseline = "middle";
      ctx.fillText(opts.formatY((maxV * g) / grids), padL - 8, gy);
    }
    if (showCostLine && opts.formatCost) {
      ctx.fillStyle = costColor;
      ctx.font = AXIS_FONT;
      ctx.textAlign = "left";
      ctx.textBaseline = "middle";
      ctx.fillText(opts.formatCost((maxCost * g) / grids), cssW - padR + 8, gy);
    }
  }

  // 2) 跨日 / 跨月 / 跨年竖向分割线（小杠杠 + 绘图区极淡导引虚线）
  if (hasMultiGroups) {
    const dividerPlotStroke = dark ? "rgba(255,255,255,0.09)" : "rgba(0,0,0,0.08)";
    const dividerTickStroke = dark ? "rgba(255,255,255,0.26)" : "rgba(0,0,0,0.22)";
    for (let gi = 1; gi < groups.length; gi++) {
      const boundaryX = Math.round(padL + groups[gi].start * slotW) + 0.5;
      // 绘图区极轻虚线导引
      ctx.strokeStyle = dividerPlotStroke;
      ctx.setLineDash([2, 5]);
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(boundaryX, padT);
      ctx.lineTo(boundaryX, baseY);
      ctx.stroke();

      // 基线下方清晰实线小杠杠：隔开前后两天 / 月 / 年
      ctx.strokeStyle = dividerTickStroke;
      ctx.setLineDash([]);
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(boundaryX, baseY + 2);
      ctx.lineTo(boundaryX, cssH - 4);
      ctx.stroke();
    }
  }

  // 底部基线
  ctx.setLineDash([]);
  ctx.strokeStyle = dark ? "rgba(255,255,255,0.14)" : "rgba(0,0,0,0.13)";
  ctx.lineWidth = 1;
  ctx.beginPath();
  ctx.moveTo(padL, baseY + 0.5);
  ctx.lineTo(cssW - padR, baseY + 0.5);
  ctx.stroke();
  ctx.restore();

  if (n === 0) {
    return { hits: [], padL, padR, padT, padB, plotW, plotH, cssW, cssH };
  }

  // 3) 等分槽位居中几何布局（彻底消除少桶居中抱团，与全总览槽位垂直对齐）
  const maxBarW = opts.maxBarWidth ?? 44;
  const fillRatio =
    n <= 8 ? 0.52 : n <= 16 ? 0.58 : n <= 36 ? 0.64 : n <= 80 ? 0.72 : 0.78;
  const minGap = n > 100 ? 1 : n > 40 ? 1.5 : 3;
  const barW = Math.max(
    2.5,
    Math.min(maxBarW, slotW * fillRatio, Math.max(2.5, slotW - minGap)),
  );
  const minBarH = opts.minBarHeight ?? 5;
  const isStacked =
    opts.mode === "stacked" || (opts.mode == null && items.some((it) => (it.segments?.length ?? 0) > 0));

  const hits: FluidBarHit[] = [];

  for (let i = 0; i < n; i++) {
    const it = items[i];
    const slotX = padL + i * slotW;
    const bx = slotX + (slotW - barW) / 2;
    const bh = it.total > 0 ? Math.max(minBarH, (it.total / maxV) * (plotH - 4)) : 0;
    const by = baseY - bh;

    let shares: SourceShare[] = [];
    let segHits: FluidBarSegmentHit[] | undefined;

    if (isStacked) {
      segHits = paintFrostedStackedBar(
        ctx,
        { x: bx, y: by, w: barW, h: bh, trackTop: padT, trackH: plotH },
        it.segments ?? [],
        {
          theme: opts.theme,
          cssW,
          reflection,
          reflectionHeight,
          isPeak: showPeakBadge && i === peakIdx && peakVal > 0,
          peakLabel: it.peakLabel,
          highlightSeriesId: opts.highlightSeriesId,
        },
      );
    } else {
      shares = toSourceShares(it.bySource, opts.theme, opts.fallbackHex, it.total);
      paintFrostedGlassBar(
        ctx,
        { x: bx, y: by, w: barW, h: bh, trackTop: padT, trackH: plotH },
        shares,
        {
          theme: opts.theme,
          barKey: `${opts.prefix ?? "bar"}-${it.key}`,
          cssW,
          phase: 0.6 + i * 0.32,
          reflection,
          reflectionHeight,
          isPeak: showPeakBadge && i === peakIdx && peakVal > 0,
          peakLabel: it.peakLabel,
          highlightSeriesId: opts.highlightSeriesId,
        },
      );
    }

    hits.push({
      index: i,
      x: bx,
      y: by,
      w: barW,
      h: bh,
      slotX,
      slotW,
      trackTop: padT,
      trackH: plotH,
      item: it,
      shares,
      segments: segHits,
    });
  }

  // 4) 智能 X 轴刻度渲染（测宽防重叠 + 跨日锚标）
  if (showXLabels) {
    ctx.save();
    ctx.font = AXIS_FONT;
    ctx.textAlign = "center";
    ctx.textBaseline = "alphabetic";
    const mainTickY = baseY + refBand + 13;

    if (denseGroupOnly) {
      // 7 天按小时等高密度场景：每段日界之间居中标清晰日期，自动避让过窄首尾段
      let lastRight = -Infinity;
      for (const g of groups) {
        const segLeft = padL + g.start * slotW;
        const segRight = padL + (g.end + 1) * slotW;
        const segW = segRight - segLeft;
        const tw = ctx.measureText(g.label).width;
        if (segW < tw + 4) continue;
        const cx = (segLeft + segRight) / 2;
        if (cx - tw / 2 < lastRight + 6) continue;
        ctx.fillStyle = groupColor;
        ctx.fillText(g.label, cx, mainTickY);
        lastRight = cx + tw / 2;
      }
    } else {
      // 决定每个桶该用的简洁文案（槽位宽用 tick，窄时退回 shortTick）
      const rawLabels = items.map((it, idx) => {
        const meta = it.axisMeta;
        if (!meta) return it.label;
        // 跨年首月加上年份前缀（如 "26/1月"），避免全年都带年份占宽
        if (meta.groupKey && /^\d{4}$/.test(meta.groupKey) && idx > 0) {
          const prevKey = items[idx - 1].axisMeta?.groupKey;
          if (prevKey && prevKey !== meta.groupKey) {
            return `${meta.groupKey.slice(2)}/${meta.tick}`;
          }
        }
        return meta.tick;
      });
      const maxLabelW = Math.max(
        ...rawLabels.map((l) => ctx.measureText(l).width),
        14,
      );
      const useShort =
        maxLabelW + 8 > slotW && items.some((it) => Boolean(it.axisMeta?.shortTick));
      const labels = useShort
        ? items.map((it, idx) => {
            const meta = it.axisMeta;
            if (!meta) return it.label;
            // 跨月首日仍保留完整月/日，便于辨识新月份
            const prevG = idx > 0 ? items[idx - 1].axisMeta?.groupKey : undefined;
            if (idx === 0 || (meta.groupKey && prevG && prevG !== meta.groupKey)) {
              return meta.tick;
            }
            return meta.shortTick ?? meta.tick;
          })
        : rawLabels;

      const sampleMaxW = Math.max(...labels.map((l) => ctx.measureText(l).width), 14);
      const autoStep = Math.max(1, Math.ceil((sampleMaxW + 10) / Math.max(1, slotW)));
      const step = opts.xLabelStep != null ? Math.max(opts.xLabelStep, autoStep) : autoStep;

      // 优先保留分组边界首项（例如跨日后的 00 点、跨月后的 1 日）
      const boundaryStarts = new Set<number>(groups.slice(1).map((g) => g.start));
      const chosen: number[] = [];
      for (let i = 0; i < n; i++) {
        if (i === 0 || i === n - 1 || boundaryStarts.has(i) || i % step === 0) {
          chosen.push(i);
        }
      }

      // 基于真实文本像素宽度做一次碰撞去重，保证绝不叠字
      let lastRight = -Infinity;
      ctx.fillStyle = tickColor;
      for (let ci = 0; ci < chosen.length; ci++) {
        const idx = chosen[ci];
        const text = labels[idx];
        const cx = padL + (idx + 0.5) * slotW;
        const tw = ctx.measureText(text).width;
        const left = cx - tw / 2;
        const right = cx + tw / 2;

        // 避免倒数第二个标签挤掉最后一个（或边界首项）
        const nextIdx = chosen[ci + 1];
        const isPriority = idx === 0 || idx === n - 1 || boundaryStarts.has(idx);
        if (left < lastRight + 5) continue;
        if (!isPriority && nextIdx != null) {
          const nextIsPriority = nextIdx === n - 1 || boundaryStarts.has(nextIdx);
          if (nextIsPriority) {
            const nextCx = padL + (nextIdx + 0.5) * slotW;
            const nextTw = ctx.measureText(labels[nextIdx]).width;
            if (right + 5 > nextCx - nextTw / 2) continue;
          }
        }
        ctx.fillText(text, cx, mainTickY);
        lastRight = right;
      }

      // 跨日小时视图第二行：在每个日期段内标一次简洁日期（如 "12/1" ┆ "12/2"），绝不越过分割线
      if (twoRowAxis) {
        ctx.font = GROUP_FONT;
        ctx.fillStyle = groupColor;
        const groupY = mainTickY + 15;
        let lastGrpRight = -Infinity;
        for (const g of groups) {
          const segLeft = padL + g.start * slotW;
          const segRight = padL + (g.end + 1) * slotW;
          const segW = segRight - segLeft;
          const tw = ctx.measureText(g.label).width;
          if (segW < tw + 4) continue;
          const cx = (segLeft + segRight) / 2;
          if (cx - tw / 2 < lastGrpRight + 8) continue;
          ctx.fillText(g.label, cx, groupY);
          lastGrpRight = cx + tw / 2;
        }
      }
    }
    ctx.restore();
  }

  // 5) 可选费用参考虚线（叠加于柱体上方，零动画；高密度 168 桶时自动收轻透明度避免割裂细柱）
  if (showCostLine) {
    ctx.save();
    ctx.strokeStyle = costColor;
    ctx.globalAlpha = n > 60 ? 0.58 : 0.92;
    ctx.lineWidth = n > 60 ? 1.25 : 1.6;
    ctx.setLineDash([3, 4]);
    ctx.beginPath();
    let started = false;
    for (let i = 0; i < n; i++) {
      const c = items[i].cost ?? 0;
      const cx = padL + (i + 0.5) * slotW;
      const cy = baseY - (c / maxCost) * (plotH - 10);
      if (!started) {
        ctx.moveTo(cx, cy);
        started = true;
      } else {
        ctx.lineTo(cx, cy);
      }
    }
    ctx.stroke();
    const nonZeroCost = items.filter((it) => (it.cost ?? 0) > 0).length;
    if (nonZeroCost === 1) {
      ctx.setLineDash([]);
      ctx.fillStyle = costColor;
      items.forEach((it, i) => {
        if ((it.cost ?? 0) > 0) {
          const cx = padL + (i + 0.5) * slotW;
          const cy = baseY - ((it.cost ?? 0) / maxCost) * (plotH - 10);
          ctx.beginPath();
          ctx.arc(cx, cy, 3, 0, Math.PI * 2);
          ctx.fill();
        }
      });
    }
    ctx.restore();
  }

  return { hits, padL, padR, padT, padB, plotW, plotH, cssW, cssH };
}
