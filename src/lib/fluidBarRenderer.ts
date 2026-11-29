import type { SourceId } from "../../shared/types";
import { SOURCE_ORDER, sourceColorHex } from "./sourceRegistry";
import type { ResolvedTheme } from "../theme";

export type SourceShare = {
  id: SourceId | string;
  value: number;
  share: number;
  hex: string;
};

export type FluidBarItem = {
  key: string;
  label: string;
  total: number;
  bySource?: Record<string, number>;
  cost?: number;
  /** 可选峰值标签；传入后仅在最高峰柱顶部显示克制微标 */
  peakLabel?: string;
};

export type FluidBarHit = {
  index: number;
  x: number;
  y: number;
  w: number;
  h: number;
  trackTop: number;
  trackH: number;
  item: FluidBarItem;
  shares: SourceShare[];
};

export type FluidChartLayout = {
  hits: FluidBarHit[];
  padL: number;
  padR: number;
  padT: number;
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
 * 让 30–60 根柱子的单次静态烘焙保持在 2–6ms 以内。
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
// 2. 来源占比整理 & 衍生色阶（Plan C1：模型/供应商趋势同色系谐调色）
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
  // 交替向明/暗与轻微色相偏转展开，保证同源多个系列易分辨且不脏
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
// 3. 方向 A：磨砂玻璃 + 基线微倒影 单柱渲染器（无涡旋、无星点、零花哨）
// =========================================================================

export function paintFrostedGlassBar(
  ctx: CanvasRenderingContext2D,
  rect: { x: number; y: number; w: number; h: number; trackTop: number; trackH: number },
  shares: SourceShare[],
  opts: {
    theme: ResolvedTheme;
    barKey: string;
    phase?: number;
    reflection?: boolean;
    reflectionHeight?: number;
    isPeak?: boolean;
    peakLabel?: string;
  },
) {
  const { x, y, w, h, trackTop, trackH } = rect;
  const dark = opts.theme === "dark";
  const reflection = opts.reflection ?? true;

  const active = shares.filter((s) => s.share > 0.001);
  if (!active.length || h < 2) {
    ctx.fillStyle = dark ? "rgba(255,255,255,0.07)" : "rgba(0,0,0,0.07)";
    ctx.fillRect(x, trackTop + trackH - 2, w, 2);
    return;
  }

  const bx = x;
  const bw = Math.max(3, w);
  const bh = Math.max(4, h);
  const by = y;
  const rTop = Math.min(bw * 0.34, 6);
  const rBot = 1;

  const sum = active.reduce((a, b) => a + b.share, 0);
  const segs: Array<{ id: string; frac: number; v0: number; v1: number; lab: Lab }> = [];
  let cursor = 1.0;
  for (const s of active) {
    const frac = s.share / sum;
    const v1 = cursor;
    const v0 = Math.max(0, cursor - frac);
    segs.push({
      id: s.id,
      frac,
      v0,
      v1,
      lab: hexToOklab(s.hex),
    });
    cursor = v0;
  }

  // 1) 离屏 OKLab 像素级 IGN 磨砂微粒柔焦基底
  const pw = Math.max(4, Math.min(96, Math.round(bw)));
  const ph = Math.max(8, Math.min(360, Math.round(bh)));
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
  const ws = segCount > 1 ? new Float64Array(segCount) : null;
  const sigma = 0.125;
  const invSigma2 = 1 / (sigma * sigma);
  const invSigmaDiff2 = 1 / (sigma * 0.92 * (sigma * 0.92));

  for (let py = 0; py < ph; py++) {
    const v = (py + 0.5) / ph;
    const vertGrad = (0.42 - v) * (dark ? 0.085 : 0.055);
    for (let px = 0; px < pw; px++) {
      const u = (px + 0.5) / pw;
      // 极其克制的自然柔弧（打破机械水平切线，绝不杂乱）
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
      } else if (ws) {
        const vBase = v + gentleArc;
        let wSum = 0;
        let maxP = 0;
        for (let k = 0; k < segCount; k++) {
          const seg = segs[k];
          const dv = vBase < seg.v0 ? seg.v0 - vBase : vBase > seg.v1 ? vBase - seg.v1 : 0;
          const wk = Math.exp(-(dv * dv) * invSigma2) + 1e-6;
          ws[k] = wk;
          wSum += wk;
        }
        for (let k = 0; k < segCount; k++) {
          const p = ws[k] / wSum;
          if (p > maxP) maxP = p;
        }
        const roughEnt = Math.max(0, 1 - maxP);

        // 交界带 IGN 磨砂微粒扩散采样
        const vDiffused = vBase + noise * (0.022 + roughEnt * 0.145);
        wSum = 0;
        maxP = 0;
        for (let k = 0; k < segCount; k++) {
          const seg = segs[k];
          const dv = vDiffused < seg.v0 ? seg.v0 - vDiffused : vDiffused > seg.v1 ? vDiffused - seg.v1 : 0;
          const wk = Math.exp(-(dv * dv) * invSigmaDiff2) + 1e-6;
          ws[k] = wk;
          wSum += wk;
        }
        for (let k = 0; k < segCount; k++) {
          const p = ws[k] / wSum;
          if (p > maxP) maxP = p;
          const lab = segs[k].lab;
          L += p * lab[0];
          A += p * lab[1];
          B += p * lab[2];
        }
        entropy = Math.max(0, 1 - maxP);
      }

      // 方向 A 温和圆柱受光面 + 交界微粒柔光防灰 + 磨砂绒感
      const du = (u - 0.36) / 0.36;
      const cylLight = Math.exp(-(du * du)) * 0.058;
      const edgeRoll = Math.pow(Math.abs(u - 0.5) * 2, 2.4) * (dark ? 0.062 : 0.038);
      const seamLift = entropy * (dark ? 0.042 : 0.025);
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

  // 2) 裁剪绘制磨砂玻璃柱体 + 顶部 1px 弯月面高光 + 左侧柔光箱折光 + 底部收暗 + 发丝内描边
  ctx.save();
  roundRectPath(ctx, bx, by, bw, bh, rTop, rBot);
  ctx.clip();
  ctx.drawImage(off, bx, by, bw, bh);

  // 顶部精准玻璃弯月面高光
  const topH = Math.min(14, bh * 0.28);
  const topSpec = ctx.createLinearGradient(bx, by, bx, by + topH);
  topSpec.addColorStop(0, dark ? "rgba(255,255,255,0.34)" : "rgba(255,255,255,0.52)");
  topSpec.addColorStop(0.22, dark ? "rgba(255,255,255,0.08)" : "rgba(255,255,255,0.14)");
  topSpec.addColorStop(1, "rgba(255,255,255,0)");
  ctx.fillStyle = topSpec;
  ctx.fillRect(bx, by, bw, topH);

  // 左前侧柔光箱垂直折光
  const lw = Math.max(2, bw * 0.28);
  const sideSpec = ctx.createLinearGradient(bx, by, bx + lw, by);
  sideSpec.addColorStop(0, dark ? "rgba(255,255,255,0.14)" : "rgba(255,255,255,0.24)");
  sideSpec.addColorStop(1, "rgba(255,255,255,0)");
  ctx.fillStyle = sideSpec;
  ctx.fillRect(bx, by, lw, bh);

  // 底部轻收暗（稳稳落于基线）
  const botH = Math.min(18, bh * 0.24);
  const bShade = ctx.createLinearGradient(bx, by + bh - botH, bx, by + bh);
  bShade.addColorStop(0, "rgba(0,0,0,0)");
  bShade.addColorStop(1, dark ? "rgba(0,0,0,0.22)" : "rgba(0,0,0,0.07)");
  ctx.fillStyle = bShade;
  ctx.fillRect(bx, by + bh - botH, bw, botH);

  // 发丝内描边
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
  ctx.restore();

  // 3) 基线下方柔和染色镜面倒影（取底部来源色）
  if (reflection) {
    const bot = segs[0];
    const [rr, rg, rb] = oklabToRgb255(bot.lab[0], bot.lab[1], bot.lab[2]);
    const maxRef = opts.reflectionHeight ?? 14;
    const refH = Math.min(maxRef, Math.max(6, bh * 0.16));
    const refY = trackTop + trackH + 1.5;
    ctx.save();
    const rGrad = ctx.createLinearGradient(bx, refY, bx, refY + refH);
    rGrad.addColorStop(0, `rgba(${rr},${rg},${rb},${dark ? 0.24 : 0.14})`);
    rGrad.addColorStop(0.55, `rgba(${rr},${rg},${rb},${dark ? 0.065 : 0.035})`);
    rGrad.addColorStop(1, `rgba(${rr},${rg},${rb},0)`);
    roundRectPath(ctx, bx, refY, bw, refH, 1, 3);
    ctx.fillStyle = rGrad;
    ctx.fill();
    ctx.restore();
  }

  // 4) 可选峰值静谧微标（克制小胶囊，不抢主画面）
  if (opts.isPeak && opts.peakLabel && bh >= 16) {
    ctx.save();
    ctx.font = '600 9.5px ui-monospace, SFMono-Regular, Menlo, monospace';
    const tw = ctx.measureText(opts.peakLabel).width;
    const pillW = tw + 10;
    const pillH = 15;
    const pillX = Math.max(4, bx + bw / 2 - pillW / 2);
    const pillY = Math.max(2, by - 19);
    roundRectPath(ctx, pillX, pillY, pillW, pillH, 7.5, 7.5);
    ctx.fillStyle = dark ? "rgba(36,36,34,0.92)" : "rgba(255,255,255,0.94)";
    ctx.fill();
    ctx.strokeStyle = dark ? "rgba(255,255,255,0.16)" : "rgba(0,0,0,0.12)";
    ctx.lineWidth = 0.8;
    ctx.stroke();
    ctx.fillStyle = dark ? "#f4f4f2" : "#161615";
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.fillText(opts.peakLabel, pillX + pillW / 2, pillY + pillH / 2 + 0.5);
    ctx.restore();
  }
}

// =========================================================================
// 4. 轻量 OKLab CSS 渐变（高密度 15×18px 热力矩阵格 & 6px 分布条专用）
// =========================================================================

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

  if (shares.length === 1) {
    const lab = hexToOklab(shares[0].hex);
    const [r, g, b] = oklabToRgb255(lab[0], lab[1], lab[2]);
    return `rgba(${r},${g},${b},${alpha.toFixed(3)})`;
  }

  const segs: Array<{ v0: number; v1: number; lab: Lab }> = [];
  let cursor = 0;
  for (const s of shares) {
    const v0 = cursor;
    const v1 = Math.min(1, cursor + s.share);
    segs.push({ v0, v1, lab: hexToOklab(s.hex) });
    cursor = v1;
  }

  const sigma = 0.14;
  const invSigma2 = 1 / (sigma * sigma);
  const stops: string[] = [];
  const SAMPLES = 6;
  for (let i = 0; i <= SAMPLES; i++) {
    const t = i / SAMPLES;
    let wSum = 0;
    let maxP = 0;
    const ws = segs.map((seg) => {
      const dv = t < seg.v0 ? seg.v0 - t : t > seg.v1 ? t - seg.v1 : 0;
      const w = Math.exp(-(dv * dv) * invSigma2) + 1e-6;
      wSum += w;
      return w;
    });
    let L = 0;
    let A = 0;
    let B = 0;
    for (let k = 0; k < segs.length; k++) {
      const p = ws[k] / wSum;
      if (p > maxP) maxP = p;
      L += p * segs[k].lab[0];
      A += p * segs[k].lab[1];
      B += p * segs[k].lab[2];
    }
    const entropy = Math.max(0, 1 - maxP);
    L = Math.min(0.95, L + entropy * (dark ? 0.036 : 0.02));
    const cMul = 1 + entropy * 0.12;
    const [r, g, b] = oklabToRgb255(L, A * cMul, B * cMul);
    stops.push(`rgba(${r},${g},${b},${alpha.toFixed(3)}) ${Math.round(t * 100)}%`);
  }
  const dir = opts?.direction ?? "to top";
  return `linear-gradient(${dir}, ${stops.join(", ")})`;
}

// =========================================================================
// 5. 完整单 Canvas 静态柱图渲染（一次烘焙、零动画循环、返回命中区）
// =========================================================================

export function renderFluidBarChart(
  canvas: HTMLCanvasElement,
  items: FluidBarItem[],
  opts: {
    cssW: number;
    cssH: number;
    theme: ResolvedTheme;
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
  },
): FluidChartLayout {
  const cssW = Math.max(180, Math.round(opts.cssW));
  const cssH = Math.max(88, Math.round(opts.cssH));
  const dpr = Math.min(window.devicePixelRatio || 1, 2);

  if (canvas.width !== Math.round(cssW * dpr)) canvas.width = Math.round(cssW * dpr);
  if (canvas.height !== Math.round(cssH * dpr)) canvas.height = Math.round(cssH * dpr);

  const ctx = canvas.getContext("2d");
  if (!ctx) {
    return { hits: [], padL: 0, padR: 0, padT: 0, plotW: cssW, plotH: cssH, cssW, cssH };
  }
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, cssW, cssH);

  const dark = opts.theme === "dark";
  const reflection = opts.reflection ?? true;
  const showYAxis = opts.showYAxis ?? false;
  const showCostLine = Boolean(opts.showCostLine && items.some((it) => (it.cost ?? 0) > 0));
  const showXLabels = opts.showXLabels ?? true;
  const showPeakBadge = opts.showPeakBadge ?? false;

  const padL = showYAxis ? 50 : 6;
  const padR = showCostLine ? 48 : 6;
  const padT = showPeakBadge ? 22 : 10;
  const padB = showXLabels ? (reflection ? 30 : 20) : reflection ? 16 : 6;
  const plotW = Math.max(40, cssW - padL - padR);
  const plotH = Math.max(36, cssH - padT - padB);

  const maxV = Math.max(1, ...items.map((it) => it.total));
  let peakIdx = -1;
  let peakVal = 0;
  items.forEach((it, i) => {
    if (it.total > peakVal) {
      peakVal = it.total;
      peakIdx = i;
    }
  });

  // 网格线 + 左右 Y 轴刻度 + 底部基线
  ctx.save();
  const grids = opts.gridLines ?? 3;
  ctx.strokeStyle = dark ? "rgba(255,255,255,0.065)" : "rgba(0,0,0,0.065)";
  ctx.setLineDash([2, 6]);
  ctx.lineWidth = 1;
  const tickColor = dark ? "#86847d" : "#7a7872";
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
      ctx.font = '10px ui-monospace, SFMono-Regular, Menlo, monospace';
      ctx.textAlign = "right";
      ctx.textBaseline = "middle";
      ctx.fillText(opts.formatY((maxV * g) / grids), padL - 7, gy);
    }
    if (showCostLine && opts.formatCost) {
      ctx.fillStyle = costColor;
      ctx.font = '10px ui-monospace, SFMono-Regular, Menlo, monospace';
      ctx.textAlign = "left";
      ctx.textBaseline = "middle";
      ctx.fillText(opts.formatCost((maxCost * g) / grids), cssW - padR + 7, gy);
    }
  }

  ctx.setLineDash([]);
  ctx.strokeStyle = dark ? "rgba(255,255,255,0.13)" : "rgba(0,0,0,0.12)";
  ctx.beginPath();
  ctx.moveTo(padL, padT + plotH + 0.5);
  ctx.lineTo(cssW - padR, padT + plotH + 0.5);
  ctx.stroke();
  ctx.restore();

  const n = items.length;
  if (n === 0) {
    return { hits: [], padL, padR, padT, plotW, plotH, cssW, cssH };
  }

  // 柱宽与间距自适应：少桶时限宽不拉扯成巨块，多桶时压缩缝隙
  const gap = n > 50 ? 2 : n > 28 ? 3 : 4;
  const rawBarW = (plotW - gap * (n - 1)) / n;
  const maxBarW = opts.maxBarWidth ?? 44;
  const barW = Math.max(3, Math.min(maxBarW, rawBarW));
  const usedW = n * barW + (n - 1) * gap;
  const startX = padL + Math.max(0, (plotW - usedW) / 2);

  const minBarH = opts.minBarHeight ?? 6;
  const step =
    opts.xLabelStep ?? (n <= 10 ? 1 : n <= 24 ? 2 : n <= 40 ? 4 : Math.max(5, Math.ceil(n / 10)));
  const hits: FluidBarHit[] = [];

  for (let i = 0; i < n; i++) {
    const it = items[i];
    const shares = toSourceShares(it.bySource, opts.theme, opts.fallbackHex, it.total);
    const bx = startX + i * (barW + gap);
    const bh = it.total > 0 ? Math.max(minBarH, (it.total / maxV) * (plotH - 4)) : 0;
    const by = padT + plotH - bh;

    paintFrostedGlassBar(
      ctx,
      { x: bx, y: by, w: barW, h: bh, trackTop: padT, trackH: plotH },
      shares,
      {
        theme: opts.theme,
        barKey: `${opts.prefix ?? "bar"}-${it.key}`,
        phase: 0.6 + i * 0.32,
        reflection,
        reflectionHeight: opts.reflectionHeight,
        isPeak: showPeakBadge && i === peakIdx && peakVal > 0,
        peakLabel: it.peakLabel,
      },
    );

    hits.push({
      index: i,
      x: bx,
      y: by,
      w: barW,
      h: bh,
      trackTop: padT,
      trackH: plotH,
      item: it,
      shares,
    });

    if (showXLabels && (i % step === 0 || i === n - 1)) {
      // 防止最后一个标签与前一个标签重叠
      const tooCloseToEnd = i !== n - 1 && n - 1 - i < Math.ceil(step * 0.55);
      if (!tooCloseToEnd) {
        ctx.fillStyle = tickColor;
        ctx.font = '9.5px ui-monospace, SFMono-Regular, Menlo, monospace';
        ctx.textAlign = "center";
        ctx.textBaseline = "alphabetic";
        ctx.fillText(it.label, bx + barW / 2, cssH - 5);
      }
    }
  }

  // 可选费用参考虚线（叠加于柱体上方，零动画）
  if (showCostLine) {
    ctx.save();
    ctx.strokeStyle = costColor;
    ctx.lineWidth = 1.6;
    ctx.setLineDash([3, 4]);
    ctx.beginPath();
    let started = false;
    for (let i = 0; i < n; i++) {
      const c = items[i].cost ?? 0;
      const cx = startX + i * (barW + gap) + barW / 2;
      const cy = padT + plotH - (c / maxCost) * (plotH - 10);
      if (!started) {
        ctx.moveTo(cx, cy);
        started = true;
      } else {
        ctx.lineTo(cx, cy);
      }
    }
    ctx.stroke();
    // 单点或极稀疏点补小圆点
    const nonZeroCost = items.filter((it) => (it.cost ?? 0) > 0).length;
    if (nonZeroCost === 1) {
      ctx.setLineDash([]);
      ctx.fillStyle = costColor;
      items.forEach((it, i) => {
        if ((it.cost ?? 0) > 0) {
          const cx = startX + i * (barW + gap) + barW / 2;
          const cy = padT + plotH - ((it.cost ?? 0) / maxCost) * (plotH - 10);
          ctx.beginPath();
          ctx.arc(cx, cy, 3, 0, Math.PI * 2);
          ctx.fill();
        }
      });
    }
    ctx.restore();
  }

  return { hits, padL, padR, padT, plotW, plotH, cssW, cssH };
}
