import type { PriceEntry, PricingConfig } from "../../shared/types";
import { fmtNumber, isCnyCurrency } from "../format";
import { normalizeModelKey } from "../lib/modelNormalize";
import { cn } from "@/lib/utils";
import { StatStrip, Swatch } from "./request-log/BreakdownCard";
import { complementWindows, hhmm } from "./PricingPanel";

type RuleStatus = "priced" | "exempt" | "unpriced";

interface RuleGroup {
  key: string;
  status: RuleStatus;
  ids: string[];
  entry?: PriceEntry;
}

/** 与后端 pricing.rs::row_cost_at_minute_for_calls 的判定顺序完全一致 */
function statusOfEntry(e: PriceEntry | undefined): RuleStatus {
  if (!e) return "unpriced";
  if (e.exempt === true) return "exempt";
  if (e.input === 0 && e.output === 0 && e.cacheRead === 0 && e.cacheWrite === 0) return "unpriced";
  return "priced";
}

function isOffPeakKind(kind: string): boolean {
  return kind.replace(/[^a-zA-Z0-9]/g, "").toLowerCase() === "offpeak";
}

/** 与 pricing.rs::price_for_minute 一致：multiplier > 0 且有限才生效 */
function activePeakMultiplier(e: PriceEntry | undefined): number | null {
  if (!e?.peak) return null;
  const m = e.peak.multiplier;
  return Number.isFinite(m) && m > 0 ? m : null;
}

function activeLongContext(e: PriceEntry | undefined): { thresholdTokens: number; multiplier: number } | null {
  if (!e?.longContext) return null;
  const { thresholdTokens, multiplier } = e.longContext;
  if (!(thresholdTokens > 0) || !Number.isFinite(multiplier) || multiplier <= 0) return null;
  return { thresholdTokens, multiplier };
}

function ruleGroupKey(e: PriceEntry | undefined, status: RuleStatus): string {
  if (status !== "priced" || !e) return status;
  const ccy = isCnyCurrency(e.currency) ? "cny" : "usd";
  const mult = activePeakMultiplier(e);
  const pk =
    mult != null && e.peak
      ? [mult, isOffPeakKind(e.peak.kind) ? "offPeak" : "peak", e.peak.windows.map((w) => [w.startMin, w.endMin])]
      : null;
  const long = activeLongContext(e);
  const lc = long ? [long.thresholdTokens, long.multiplier] : null;
  return JSON.stringify([e.input, e.output, e.cacheRead, e.cacheWrite, ccy, pk, lc]);
}

/** 将行内涉及的精确 modelId 按实际命中的价格规则分组（保持传入顺序，即按 Token 量降序） */
export function groupExactModelRules(
  rawModelIds: string[],
  pricing: PricingConfig | undefined,
): RuleGroup[] {
  const groups = new Map<string, RuleGroup>();
  for (const id of [...new Set(rawModelIds)]) {
    const entry = pricing?.models[id];
    const status = statusOfEntry(entry);
    const key = ruleGroupKey(entry, status);
    const g = groups.get(key);
    if (g) {
      g.ids.push(id);
    } else {
      groups.set(key, { key, status, ids: [id], entry });
    }
  }
  return [...groups.values()];
}

/** 单价数字：保留有效精度（最多 4 位小数，去掉浮点尾巴与多余 0） */
function fmtPriceNum(v: number): string {
  return String(Math.round(v * 10_000) / 10_000);
}

function fmtMult(v: number): string {
  return String(Math.round(v * 100) / 100);
}

function fmtPriceWithCcy(v: number, cny: boolean): string {
  return `${cny ? "¥" : "$"}${fmtPriceNum(v)}`;
}

function fmtWinList(ws: { startMin: number; endMin: number }[]): string {
  const valid = ws
    .filter((w) => w.endMin > w.startMin)
    .slice()
    .sort((a, b) => a.startMin - b.startMin);
  if (valid.length === 0) return "无";
  return valid.map((w) => `${hhmm(w.startMin)}–${hhmm(w.endMin)}`).join("、");
}

/**
 * 用量明细「模型名称」悬停定价规则卡。
 * 与请求日志悬停卡（BreakdownCard / ErrorAttributionHintCard）共用同一套视觉语法：
 * BREAKDOWN_CARD_CLASS 不透明外壳、10px eyebrow、Matrix 同款 table-fixed 矩阵、共享 StatStrip 与 Swatch、
 * border-border/50 发丝线、9.5px 脚注、bg-clay/12 操作条；全程无灰底框、无自造胶囊。
 */
export function ModelPricingHintCard({
  label,
  rawModelIds,
  pricing,
  onOpenPricing,
}: {
  /** 行展示名（可能是同名归一后的规范名） */
  label: string;
  /** 该行（或聚合组）包含的全部精确 modelId */
  rawModelIds: string[];
  pricing: PricingConfig | undefined;
  onOpenPricing?: (modelId?: string) => void;
}) {
  const ids = rawModelIds.length > 0 ? [...new Set(rawModelIds)] : [label];
  const groups = groupExactModelRules(ids, pricing);

  if (!pricing || !groups.length) {
    return (
      <div className="w-full">
        <div className="text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
          模型定价规则 · 每百万 Token
        </div>
        <div className="mt-2 text-[11px] text-muted-foreground">正在读取价格表…</div>
      </div>
    );
  }

  const primary = groups.find((g) => g.ids.includes(label)) ?? groups[0];
  const otherGroups = groups.filter((g) => g.key !== primary.key);
  const otherIdCount = otherGroups.reduce((s, g) => s + g.ids.length, 0);

  const primaryEntry = primary.status === "priced" ? primary.entry : undefined;
  const primaryCcyLabel =
    primary.status === "priced" && primaryEntry
      ? isCnyCurrency(primaryEntry.currency)
        ? "人民币 CNY"
        : "美元 USD"
      : primary.status === "exempt"
        ? "不计价 · 费用 0"
        : "未配置有效价格";

  const editTargetId = primary.ids[0] ?? ids[0];

  const renderPricedBody = (e: PriceEntry, compact = false) => {
    const cny = isCnyCurrency(e.currency);
    const mult = activePeakMultiplier(e);
    const hasPeak = mult != null && e.peak != null;
    const peakMult = mult ?? 1;
    const long = activeLongContext(e);
    const baseVals = [e.input, e.output, e.cacheRead, e.cacheWrite];
    const peakVals = hasPeak ? baseVals.map((v) => v * peakMult) : null;
    const longVals = long ? baseVals.map((v) => v * long.multiplier) : null;
    const peakLongVals = hasPeak && long ? baseVals.map((v) => v * peakMult * long.multiplier) : null;

    const pkOff = e.peak ? isOffPeakKind(e.peak.kind) : false;
    const listedWins = e.peak ? e.peak.windows.filter((w) => w.endMin > w.startMin) : [];
    const compWins = e.peak ? complementWindows(e.peak.windows) : [];
    const peakWins = pkOff ? compWins : listedWins;
    const offWins = pkOff ? listedWins : compWins;

    const priceRow = (label: string, vals: number[], base: boolean) => (
      <tr key={label}>
        <td className="whitespace-nowrap py-1 pl-0 text-left text-[10.5px] text-text-secondary">{label}</td>
        {vals.map((v, i) => (
          <td
            key={i}
            className={cn(
              "py-1 text-center text-[12px] font-semibold tabular-nums",
              base ? "text-foreground" : "text-foreground/90",
            )}
          >
            {fmtPriceWithCcy(v, cny)}
          </td>
        ))}
      </tr>
    );

    return (
      <div>
        <table className="mt-2.5 w-full table-fixed border-separate border-spacing-0">
          <colgroup>
            <col style={{ width: 96 }} />
            <col />
            <col />
            <col />
            <col />
          </colgroup>
          <thead>
            <tr>
              <th className="py-1.5 pl-0 text-left text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
                {hasPeak || long ? "档位" : "计费项"}
              </th>
              {["输入", "输出", "缓存读", "缓存写"].map((h) => (
                <th
                  key={h}
                  className="whitespace-nowrap py-1.5 text-center text-[10px] font-medium tracking-[0.04em] text-muted-foreground"
                >
                  {h}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {priceRow(hasPeak ? "谷时价" : "标准价", baseVals, true)}
            {hasPeak && peakVals && priceRow(`峰时 ×${fmtMult(peakMult)}`, peakVals, false)}
            {long && longVals && priceRow(`长上下文 ×${fmtMult(long.multiplier)}`, longVals, false)}
            {peakLongVals && priceRow("峰时·长上下文", peakLongVals, false)}
          </tbody>
        </table>

        {(hasPeak || long) && (
          <div className="mt-1.5 space-y-1 border-t border-border/50 pt-2 text-[10px] leading-relaxed">
            {hasPeak && (
              <>
                <div className="flex items-start">
                  <span className="w-[96px] shrink-0 text-muted-foreground">峰时段</span>
                  <span className="min-w-0 flex-1 tabular-nums text-foreground/85">{fmtWinList(peakWins)}</span>
                </div>
                <div className="flex items-start">
                  <span className="w-[96px] shrink-0 text-muted-foreground">谷时段</span>
                  <span className="min-w-0 flex-1 tabular-nums text-foreground/85">{fmtWinList(offWins)}</span>
                </div>
              </>
            )}
            {long && (
              <div className="flex items-start">
                <span className="w-[96px] shrink-0 text-muted-foreground">长上下文</span>
                <span className="min-w-0 flex-1 tabular-nums text-foreground/85">
                  单次输入 ≥ {fmtNumber(long.thresholdTokens)} Token 时触发
                  {hasPeak ? "，与时段倍率叠乘" : ""}
                </span>
              </div>
            )}
          </div>
        )}

        {!compact && (
          <StatStrip
            items={[
              { label: "价格币种", value: cny ? "CNY" : "USD", note: cny ? "人民币" : "美元" },
              { label: "峰谷倍率", value: hasPeak ? `×${fmtMult(peakMult)}` : "不区分" },
              { label: "长上下文", value: long ? `×${fmtMult(long.multiplier)}` : "不启用" },
            ]}
          />
        )}
      </div>
    );
  };

  const renderStatusBody = (g: RuleGroup, compact = false) => {
    const isUnpriced = g.status === "unpriced";
    const color = isUnpriced ? "var(--cds-fill-warn)" : "var(--cds-gray-400)";

    // 提示同名归一键是否有可用价格（仅提示，后端不会自动套用）
    const candidates = [...new Set([label, ...g.ids.map((id) => normalizeModelKey(id))])];
    const nearKey = isUnpriced
      ? candidates.find(
          (k) => k && !g.ids.includes(k) && statusOfEntry(pricing.models[k]) === "priced",
        ) ?? null
      : null;

    return (
      <div className={cn(compact ? "mt-1" : "mt-2.5 border-t border-border/50 pt-2.5")}>
        <div className="flex items-center justify-between gap-2">
          <div className="flex min-w-0 items-center gap-1.5">
            <Swatch tier="main" source="" color={color} />
            <span
              className={cn("text-[12px] font-semibold", isUnpriced ? "text-warn" : "text-foreground")}
            >
              {isUnpriced ? "未配置有效价格" : "不计价模型"}
            </span>
          </div>
          <span className="shrink-0 text-[10px] text-muted-foreground">费用按 0 计</span>
        </div>
        {!compact && (
          <div className="mt-1.5 text-[10.5px] leading-relaxed text-muted-foreground">
            {isUnpriced
              ? "价格表没有该精确 modelId 的有效条目（不存在或四项单价全为 0）。计费按精确型号匹配，不会自动套用同名变体的价格，因此显示「未定价」徽标。"
              : "该型号已开启「不计价」：所有调用费用按 0 计，不显示「未定价」徽标，也不计入未定价模型数。"}
          </div>
        )}
        {nearKey && (
          <div className="mt-1.5 text-[10px] leading-relaxed text-foreground/75">
            提示：价格表里相近的 <span className="font-mono text-foreground">{nearKey}</span> 有单价，但精确型号{" "}
            <span className="font-mono">{g.ids[0]}</span> 匹配不到它。
          </div>
        )}
        {compact && (
          <div className="mt-0.5 line-clamp-2 break-all pl-3.5 font-mono text-[9.5px] text-muted-foreground">
            {g.ids.join("、")}
          </div>
        )}
      </div>
    );
  };

  const footerParts =
    primary.status === "priced"
      ? ["按精确 modelId 匹配价格表，命中缓存部分只收缓存读价、不重复计输入费"]
      : ["同名模型组内各精确型号独立匹配价格表，互不影响"];
  if (primary.status === "priced" && primaryEntry && activePeakMultiplier(primaryEntry) != null)
    footerParts.push("时段按本机时区计");
  if (primary.status === "priced" && primaryEntry && activeLongContext(primaryEntry))
    footerParts.push("长上下文阈值按单次平均总输入判定");

  return (
    <div className="w-full">
      <div className="flex items-center justify-between gap-2">
        <span className="truncate text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
          模型定价规则 · 每百万 Token
        </span>
        <span
          className={cn(
            "shrink-0 text-[10px] tabular-nums",
            primary.status === "unpriced" ? "text-warn" : "text-muted-foreground",
          )}
        >
          {primaryCcyLabel}
        </span>
      </div>

      <div className="mt-1.5 flex items-baseline justify-between gap-2">
        <span className="min-w-0 truncate font-mono text-[15px] font-semibold text-foreground" title={label}>
          {label}
        </span>
        {ids.length > 1 && (
          <span className="shrink-0 text-[10px] text-muted-foreground tabular-nums">聚合 {ids.length} 个型号</span>
        )}
      </div>
      {(primary.ids.length > 1 || label !== primary.ids[0]) && (
        <div className="mt-1 line-clamp-2 break-all text-[9.5px] text-muted-foreground">
          {primary.ids.length === 1 ? (
            <>
              行展示名为归一规范名，实际匹配精确条目：
              <span className="font-mono text-foreground/75">{primary.ids[0]}</span>
            </>
          ) : primary.status === "priced" ? (
            <>
              共用此规则的 {primary.ids.length} 个精确型号：
              <span className="font-mono text-foreground/75">{primary.ids.join("、")}</span>
            </>
          ) : (
            <>
              涉及以下 {primary.ids.length} 个精确型号：
              <span className="font-mono text-foreground/75">{primary.ids.join("、")}</span>
            </>
          )}
        </div>
      )}

      {primary.status === "priced" && primary.entry
        ? renderPricedBody(primary.entry)
        : renderStatusBody(primary)}

      {otherGroups.length > 0 && (
        <div className="mt-2.5 border-t border-border/50 pt-2">
          <div className="text-[10px] font-medium tracking-[0.04em] text-muted-foreground">
            其余 {otherIdCount} 个精确型号 · 规则不同（各自独立计价）
          </div>
          <div className="mt-1.5 space-y-2">
            {otherGroups.map((g) => {
              if (g.status === "priced" && g.entry) {
                const e = g.entry;
                const cny = isCnyCurrency(e.currency);
                const mult = activePeakMultiplier(e);
                const long = activeLongContext(e);
                const tags = [
                  mult != null ? `峰时 ×${fmtMult(mult)}` : null,
                  long ? `长上下文 ×${fmtMult(long.multiplier)}` : null,
                ].filter(Boolean);
                return (
                  <div key={g.key} className="text-[10px]">
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-foreground/80">另一套单价 · {cny ? "CNY" : "USD"}</span>
                      {tags.length > 0 && (
                        <span className="shrink-0 tabular-nums text-muted-foreground">{tags.join(" · ")}</span>
                      )}
                    </div>
                    <div className="mt-0.5 tabular-nums text-foreground/85">
                      入 {fmtPriceWithCcy(e.input, cny)} · 出 {fmtPriceWithCcy(e.output, cny)} · 读{" "}
                      {fmtPriceWithCcy(e.cacheRead, cny)} · 写 {fmtPriceWithCcy(e.cacheWrite, cny)}
                    </div>
                    <div className="mt-0.5 line-clamp-2 break-all font-mono text-[9.5px] text-muted-foreground">
                      {g.ids.join("、")}
                    </div>
                  </div>
                );
              }
              return (
                <div key={g.key} className="text-[10px]">
                  <div className="flex items-center gap-1.5">
                    <Swatch
                      tier="main"
                      source=""
                      color={g.status === "unpriced" ? "var(--cds-fill-warn)" : "var(--cds-gray-400)"}
                    />
                    <span className={cn("shrink-0", g.status === "unpriced" ? "text-warn" : "text-foreground/80")}>
                      {g.status === "unpriced" ? "未配置价格" : "不计价"}
                    </span>
                  </div>
                  <div className="mt-0.5 line-clamp-2 break-all pl-3.5 font-mono text-[9.5px] text-muted-foreground">
                    {g.ids.join("、")}
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      )}

      <div className="mt-2 text-[9.5px] leading-snug text-muted-foreground/75">{footerParts.join(" · ")}。</div>

      {onOpenPricing && (
        <div className="mt-1.5 flex justify-end">
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              onOpenPricing(editTargetId);
            }}
            className="text-[10px] font-medium text-accent-text underline decoration-clay/40 underline-offset-2 transition-colors hover:text-clay-hover hover:underline"
          >
            {primary.status === "unpriced" ? `去设置页为「${editTargetId}」配置单价 →` : "在设置页修改定价 →"}
          </button>
        </div>
      )}
    </div>
  );
}
