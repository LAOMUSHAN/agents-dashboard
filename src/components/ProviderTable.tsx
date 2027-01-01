import { Fragment, useEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import { useQuery } from "@tanstack/react-query";
import type {
  ModelStat,
  ProjectStat,
  ProviderModelStat,
  ProviderStat,
  SourceFilter,
} from "../../shared/types";
import { api } from "../api";
import { dashboardKeys } from "../data/dashboard";
import {
  fmtNumber,
  fmtShare,
  fmtSpeed,
  fmtTokens,
  isCnyCurrency,
  moneyRate,
  setUsdCnyRate,
} from "../format";
import {
  aggregateProjectModels,
  avgTtftFromSums,
  normalizeModelKey,
  normalizeProviderKey,
  pickCanonicalModelLabel,
  weightedSpeedFromSums,
} from "../lib/modelNormalize";
import { SOURCE_ORDER, sourceColorVar, sourceLabel } from "@/lib/sourceRegistry";
import { ChevronDown, ChevronRight } from "lucide-react";
import { Panel } from "./ui/panel";
import { Segmented } from "./ui/segmented";
import { StatBadge } from "./ui/stat-badge";
import { SourceDot, SourceDotStack } from "./SourceBadge";
import { barScale, HitRatePill, MiniBar, StackBar, TtftPill } from "./ui/data-viz";
import { Hint, HintText } from "./ui/hint";
import { ModelPricingHintCard } from "./ModelPricingHintCard";
import { BREAKDOWN_CARD_CLASS } from "./request-log/BreakdownCard";
import {
  EmptyDash,
  HIT_RATE_HINT,
  SPEED_HINT,
  SortableTh,
  SplitCost,
  TABLE_BASE,
  TD_BASE,
  TD_NUM,
  THEAD_STICKY,
  TH_BASE,
  TOKENS_HINT,
  TR_CHILD,
  TR_ROW,
} from "./ui/data-table";
import { cn } from "@/lib/utils";
import type { RequestLogDrillFilter } from "./RequestLog";

type Dim = "provider" | "model" | "project";
type SortCol = "requests" | "hitRate" | "total" | "speed" | "ttft" | "cost" | "errors";
export type BreakdownModelMode = "raw" | "grouped";
export type BreakdownProviderMode = "raw" | "grouped";

const DIMS: { value: Dim; label: string }[] = [
  { value: "model", label: "按模型" },
  { value: "provider", label: "按供应商" },
  { value: "project", label: "按项目" },
];

const HEAD_LABEL: Record<Dim, string> = {
  provider: "供应商",
  model: "模型",
  project: "项目",
};

const MODEL_MODES: { value: BreakdownModelMode; label: string; title: string }[] = [
  { value: "raw", label: "不聚合", title: "按各 Agent 下的原始调用模型名逐行展示" },
  { value: "grouped", label: "聚合模型", title: "跨 Agent 与不同调用名变体合并同种模型，指上模型名称查看定价规则，指上聚合数字或 Tokens 查看聚合明细" },
];

const PROVIDER_MODES: { value: BreakdownProviderMode; label: string; title: string }[] = [
  { value: "raw", label: "不聚合", title: "按各 Agent 下的原始供应商条目逐行展示" },
  { value: "grouped", label: "聚合Agent", title: "跨 Agent 或重复配置合并同名供应商，指上聚合数字或 Tokens 查看明细" },
];

type PreAggEntry = {
  key: string;
  source?: string;
  label: string;
  subLabel?: string;
  tokens: number;
  requests: number;
};

type Row = {
  key: string;
  label: string;
  source?: string;
  title: string;
  requests: number;
  sessions: number;
  cacheRead: number;
  cacheCreate: number;
  input: number;
  output: number;
  total: number;
  speed: number | null;
  decode: number | null;
  ttft: number | null;
  costUsd?: number;
  costCny?: number;
  singleCost?: number;
  singleCurrency?: string | null;
  /** 排序用美元统一口径金额 */
  sortCost: number;
  errors: number;
  priced?: boolean;
  bySource?: Record<string, number>;
  byModel?: Record<string, number>;
  /** 聚合前的原始条目列表（按 tokens 降序），供首列数字备注与 Tokens 列悬停卡片展开展示 */
  preAggItems?: PreAggEntry[];
  preAggKind?: string;
  /** 精确下钻用的原始模型 id 列表（覆盖聚合别名变体） */
  rawModelIds?: string[];
  /** 精确下钻用的带前缀供应商 id 列表 */
  rawProviderIds?: string[];
  children?: Row[];
};

function fmtTinyPct(part: number, total: number): string {
  if (!(total > 0) || !(part > 0)) return "0%";
  const pct = (part / total) * 100;
  if (pct < 0.01) return "<0.01%";
  return fmtShare(part, total);
}

function hitRateOf(r: Row): number {
  const denom = r.input + Math.max(r.cacheCreate, 0);
  return denom > 0 ? r.cacheRead / denom : -1;
}

function tokenSegments(r: Row) {
  // 跨源聚合行（按项目、跨 Agent 聚合模型/供应商）按各来源 Token 占比着对应 Agent 身份色
  if (r.bySource) {
    const segs = SOURCE_ORDER.map((id) => ({
      value: r.bySource?.[id] ?? 0,
      color: sourceColorVar(id),
    })).filter((s) => s.value > 0);
    if (segs.length > 0) return segs;
  }
  const primary = r.source ? sourceColorVar(r.source) : "var(--accent-brand)";
  return [
    { value: r.cacheRead, color: primary },
    { value: Math.max(r.input - r.cacheRead, 0), color: "var(--cds-gray-350)" },
    { value: r.output, color: "var(--cds-gray-500)" },
  ];
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex min-w-0 items-baseline gap-1.5">
      <span className="text-[10px] tracking-[0.06em] text-muted-foreground">{label}</span>
      <span className="truncate text-[15px] font-semibold tabular-nums">{value}</span>
    </div>
  );
}

/** 将一组带单币种标记的模型行折算为单币种或双币种费用字段 */
function resolveMergedCurrencyCost(
  items: ReadonlyArray<{ cost: number; currency?: string | null }>,
): Pick<Row, "singleCost" | "singleCurrency" | "costUsd" | "costCny" | "sortCost"> {
  let usd = 0;
  let cnyUsd = 0;
  let sawUsd = false;
  let sawCny = false;
  for (const item of items) {
    if (isCnyCurrency(item.currency)) {
      sawCny = true;
      cnyUsd += item.cost;
    } else {
      sawUsd = true;
      usd += item.cost;
    }
  }
  const sortCost = usd + cnyUsd;
  if (sawCny && !sawUsd) {
    return { singleCost: cnyUsd, singleCurrency: "cny", sortCost };
  }
  if (sawUsd && !sawCny) {
    return { singleCost: usd, singleCurrency: "usd", sortCost };
  }
  return {
    costUsd: usd,
    costCny: cnyUsd * moneyRate(),
    sortCost,
  };
}

/** 合并同种模型子行（用于「按供应商 · 聚合Agent」展开后的模型列表） */
function mergeProviderChildModels(
  entries: ReadonlyArray<{ source: string; providerName: string; model: ProviderModelStat }>,
  parentKey: string,
): Row[] {
  const groups = new Map<
    string,
    Array<{ source: string; providerName: string; model: ProviderModelStat }>
  >();
  for (const e of entries) {
    const k = normalizeModelKey(e.model.modelId);
    const list = groups.get(k) ?? [];
    list.push(e);
    groups.set(k, list);
  }

  const out: Row[] = [];
  for (const [cKey, list] of groups) {
    list.sort((a, b) => b.model.totalTokens - a.model.totalTokens);
    const label = pickCanonicalModelLabel(
      cKey,
      list.map((x) => ({ modelId: x.model.modelId, tokens: x.model.totalTokens })),
    );

    let requests = 0;
    let sessions = 0;
    let input = 0;
    let output = 0;
    let cacheRead = 0;
    let cacheCreate = 0;
    let spOut = 0;
    let spDur = 0;
    let decOut = 0;
    let decDur = 0;
    let ttftSum = 0;
    let ttftCnt = 0;
    let errors = 0;
    let anyUnpriced = false;
    const bySource: Record<string, number> = {};

    for (const { source: src, model: m } of list) {
      requests += m.requests;
      sessions += m.sessions;
      input += m.inputTokens;
      output += m.outputTokens;
      cacheRead += m.cacheReadTokens;
      cacheCreate += m.cacheCreateTokens;
      spOut += m.speedOutputTokens ?? 0;
      spDur += m.speedDurationMs ?? 0;
      decOut += m.decodeOutputTokens ?? 0;
      decDur += m.decodeDurationMs ?? 0;
      ttftSum += m.ttftSumMs ?? 0;
      ttftCnt += m.ttftCount ?? 0;
      errors += m.errors ?? 0;
      if (!m.priced) anyUnpriced = true;
      if (m.totalTokens > 0) {
        bySource[src] = (bySource[src] ?? 0) + m.totalTokens;
      }
    }

    const distinctSources = Object.keys(bySource);
    const costFields = resolveMergedCurrencyCost(list.map((x) => x.model));
    const singleItem = list.length === 1 ? list[0].model : null;

    out.push({
      key: `${parentKey}/model:${cKey}`,
      label,
      source: distinctSources.length === 1 ? distinctSources[0] : list[0]?.source,
      title: label,
      requests,
      sessions,
      cacheRead,
      cacheCreate,
      input,
      output,
      total: input + output,
      speed: singleItem ? singleItem.tokensPerSec : weightedSpeedFromSums(spOut, spDur),
      decode: singleItem ? singleItem.decodeTokensPerSec : weightedSpeedFromSums(decOut, decDur),
      ttft: singleItem ? singleItem.avgTtftMs : avgTtftFromSums(ttftSum, ttftCnt),
      ...costFields,
      errors,
      priced: !anyUnpriced,
      bySource: distinctSources.length > 1 ? bySource : undefined,
      preAggKind: list.length > 1 ? "同种模型聚合" : undefined,
      rawModelIds: [...new Set(list.map((x) => x.model.modelId))],
      preAggItems:
        list.length > 1
          ? list.map((x, idx) => ({
              key: `${x.source}:${x.providerName}:${x.model.modelId}:${idx}`,
              source: x.source,
              label: x.model.modelId,
              subLabel: `${sourceLabel(x.source)} · ${x.providerName}`,
              tokens: x.model.totalTokens,
              requests: x.model.requests,
            }))
          : undefined,
    });
  }

  out.sort((a, b) => b.total - a.total || a.label.localeCompare(b.label));
  return out;
}

/** 聚合数字备注悬停卡片（对齐总览模型用量趋势的同名聚合展开交互） */
function PreAggListCard({
  heading,
  label,
  total,
  items,
}: {
  heading: string;
  label: string;
  total: number;
  items: PreAggEntry[];
}) {
  const maxTok = items[0]?.tokens ?? 1;
  return (
    <div className="space-y-2">
      <div>
        <div className="text-[10px] font-medium text-muted-foreground">
          {heading} · 合并 {items.length} 项
        </div>
        <div className="mt-1 flex items-baseline justify-between gap-2">
          <span className="truncate font-mono text-[12px] font-semibold text-foreground" title={label}>
            {label}
          </span>
          <span className="shrink-0 font-mono text-[12px] font-semibold tabular-nums text-foreground">
            {fmtTokens(total)}
          </span>
        </div>
      </div>

      <div className="border-t border-border/50 pt-1.5">
        <div className="-mx-1.5 max-h-[340px] space-y-1.5 overflow-y-auto px-1.5 py-1">
          {items.map((item) => {
            const barColor = item.source ? sourceColorVar(item.source) : "var(--accent-brand)";
            return (
              <div key={item.key} className="space-y-0.5">
                <div className="flex items-center gap-2 text-[11.5px]">
                  {item.source && (
                    <SourceDot
                      source={item.source}
                      active
                      showTitle={false}
                      className="mx-[3px] shrink-0"
                    />
                  )}
                  <span className="min-w-0 flex-1 truncate font-mono text-foreground" title={item.label}>
                    {item.label}
                  </span>
                  {item.subLabel && (
                    <span
                      className="ml-2 max-w-[160px] shrink-0 truncate text-[10.5px] text-muted-foreground"
                      title={item.subLabel}
                    >
                      {item.subLabel}
                    </span>
                  )}
                  <span className="shrink-0 font-mono tabular-nums text-foreground">
                    {fmtTokens(item.tokens)}
                  </span>
                  <span className="w-[46px] shrink-0 text-right font-mono text-[10.5px] tabular-nums text-muted-foreground">
                    {fmtTinyPct(item.tokens, total)}
                  </span>
                </div>
                <div className="h-1 w-full overflow-hidden rounded-full bg-accent/60">
                  <div
                    className="h-full rounded-full"
                    style={{
                      width: `${barScale(item.tokens, maxTok) * 100}%`,
                      background: barColor,
                    }}
                  />
                </div>
              </div>
            );
          })}
        </div>
      </div>
    </div>
  );
}

/** 未聚合供应商首列模型数量徽标悬停卡片 */
function ProviderChildrenCard({ row }: { row: Row }) {
  const children = row.children ?? [];
  const maxTok = children[0]?.total ?? 1;
  return (
    <div className="space-y-2">
      <div>
        <div className="text-[10px] font-medium text-muted-foreground">
          供应商模型明细 · 共 {children.length} 个模型
        </div>
        <div className="mt-1 flex items-baseline justify-between gap-2">
          <span className="truncate font-mono text-[12px] font-semibold text-foreground" title={row.label}>
            {row.label}
          </span>
          <span className="shrink-0 font-mono text-[12px] font-semibold tabular-nums text-foreground">
            {fmtTokens(row.total)}
          </span>
        </div>
      </div>
      <div className="border-t border-border/50 pt-1.5">
        <div className="-mx-1.5 max-h-[320px] space-y-1.5 overflow-y-auto px-1.5 py-1">
          {children.map((c) => (
            <div key={c.key} className="space-y-0.5">
              <div className="flex items-center gap-2 text-[11.5px]">
                <span className="min-w-0 flex-1 truncate font-mono text-foreground" title={c.label}>
                  {c.label}
                </span>
                <span className="shrink-0 font-mono tabular-nums text-foreground">
                  {fmtTokens(c.total)}
                </span>
                <span className="w-[44px] shrink-0 text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                  {fmtTinyPct(c.total, row.total)}
                </span>
              </div>
              <div className="h-1 w-full overflow-hidden rounded-full bg-accent/60">
                <div
                  className="h-full rounded-full"
                  style={{
                    width: `${barScale(c.total, maxTok) * 100}%`,
                    background: row.source ? sourceColorVar(row.source) : "var(--accent-brand)",
                  }}
                />
              </div>
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}

/** Tokens 列悬停明细卡片：统一覆盖「按项目双段拆解」「聚合前原始明细」「单行输入/输出构成」 */
function TokenHoverContent({ row, isProject }: { row: Row; isProject: boolean }) {
  if (isProject) {
    const agentItems = SOURCE_ORDER.map((id) => ({
      id,
      label: sourceLabel(id),
      tokens: row.bySource?.[id] ?? 0,
      color: sourceColorVar(id),
    }))
      .filter((x) => x.tokens > 0)
      .sort((a, b) => b.tokens - a.tokens);

    const modelItems = aggregateProjectModels(row.byModel);
    const maxModelTok = modelItems[0]?.tokens ?? 1;

    return (
      <div className="space-y-2.5">
        <div>
          <div className="truncate text-[10.5px] font-medium text-muted-foreground" title={row.title}>
            {row.label}
          </div>
          <div className="mt-1 flex items-baseline justify-between gap-2">
            <span className="text-[19px] font-semibold leading-none tabular-nums text-foreground">
              {fmtTokens(row.total)}
            </span>
            <span className="font-mono text-[10px] tabular-nums text-muted-foreground">
              输入 {fmtTokens(row.input)} · 输出 {fmtTokens(row.output)}
            </span>
          </div>
        </div>

        {/* 第一部分：按 Agent 区分用量 */}
        <div className="border-t border-border/50 pt-2">
          <div className="mb-1.5 flex items-center justify-between text-[10px] font-medium text-muted-foreground">
            <span>按 Agent 区分用量</span>
            <span className="tabular-nums">{agentItems.length} 个 Agent</span>
          </div>
          {agentItems.length > 0 ? (
            <>
              {agentItems.length > 1 && row.total > 0 && (
                <div className="mb-1.5 flex h-1.5 w-full overflow-hidden rounded-full bg-accent/60">
                  {agentItems.map((a) => (
                    <span
                      key={a.id}
                      style={{
                        width: `${Math.max(2, (a.tokens / row.total) * 100)}%`,
                        background: a.color,
                      }}
                    />
                  ))}
                </div>
              )}
              <div className="space-y-1">
                {agentItems.map((a) => (
                  <div key={a.id} className="flex items-center gap-1.5 text-[11px]">
                    <SourceDot source={a.id} active showTitle={false} className="mx-[3px] shrink-0" />
                    <span className="min-w-0 flex-1 truncate text-foreground">{a.label}</span>
                    <span className="shrink-0 font-mono tabular-nums text-foreground">
                      {fmtTokens(a.tokens)}
                    </span>
                    <span className="w-[44px] shrink-0 text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                      {fmtTinyPct(a.tokens, row.total)}
                    </span>
                  </div>
                ))}
              </div>
            </>
          ) : (
            <div className="text-[11px] text-muted-foreground">暂无 Agent 明细</div>
          )}
        </div>

        {/* 第二部分：按模型区分用量（不同 Agent 的同一模型聚合） */}
        <div className="border-t border-border/50 pt-2">
          <div className="mb-1.5 flex items-center justify-between text-[10px] font-medium text-muted-foreground">
            <span>按模型区分（同名跨 Agent 聚合）</span>
            <span className="tabular-nums">{modelItems.length} 个模型</span>
          </div>
          {modelItems.length > 0 ? (
            <div className="-mx-1.5 max-h-[260px] space-y-1.5 overflow-y-auto px-1.5 py-0.5">
              {modelItems.map((m) => {
                const nameAndBadge = (
                  <span className="group/pm inline-flex min-w-0 flex-1 items-center gap-1.5">
                    <span
                      className="min-w-0 truncate font-mono text-foreground"
                      title={m.rawCount > 1 ? undefined : m.label}
                    >
                      {m.label}
                    </span>
                    {m.rawCount > 1 && (
                      <span className="shrink-0 rounded-full bg-accent px-1 py-px text-[9.5px] tabular-nums text-muted-foreground transition-colors group-hover/pm:bg-foreground/15 group-hover/pm:text-foreground">
                        {m.rawCount}
                      </span>
                    )}
                  </span>
                );

                return (
                  <div key={m.key} className="space-y-0.5">
                    <div className="flex items-center gap-1.5 text-[11px]">
                      {m.rawCount > 1 ? (
                        <Hint
                          side="right"
                          align="start"
                          openDelay={140}
                          className="w-max min-w-[360px] max-w-[min(520px,calc(100vw-32px))]"
                          content={
                            <PreAggListCard
                              heading="同种模型聚合"
                              label={m.label}
                              total={m.tokens}
                              items={m.variants.map((v) => ({
                                key: v.modelId,
                                label: v.modelId,
                                tokens: v.tokens,
                                requests: 0,
                              }))}
                            />
                          }
                        >
                          {nameAndBadge}
                        </Hint>
                      ) : (
                        nameAndBadge
                      )}
                      <span className="shrink-0 font-mono tabular-nums text-foreground">
                        {fmtTokens(m.tokens)}
                      </span>
                      <span className="w-[44px] shrink-0 text-right font-mono text-[10px] tabular-nums text-muted-foreground">
                        {fmtTinyPct(m.tokens, row.total)}
                      </span>
                    </div>
                    <div className="h-1 w-full overflow-hidden rounded-full bg-accent/60">
                      <div
                        className="h-full rounded-full bg-clay/80"
                        style={{ width: `${barScale(m.tokens, maxModelTok) * 100}%` }}
                      />
                    </div>
                  </div>
                );
              })}
            </div>
          ) : (
            <div className="text-[11px] text-muted-foreground">暂无模型明细</div>
          )}
        </div>
      </div>
    );
  }

  if (row.preAggItems && row.preAggItems.length > 0) {
    return (
      <div className="space-y-2">
        <PreAggListCard
          heading={row.preAggKind ?? "聚合前数据明细"}
          label={row.label}
          total={row.total}
          items={row.preAggItems}
        />
        <div className="border-t border-border/50 pt-1.5 font-mono text-[10px] tabular-nums text-muted-foreground">
          缓存读 {fmtTokens(row.cacheRead)} · 未命中输入 {fmtTokens(Math.max(row.input - row.cacheRead, 0))} · 输出 {fmtTokens(row.output)}
        </div>
      </div>
    );
  }

  // 未聚合行：展示清晰的输入/缓存读/输出 Token 构成
  const uncachedInput = Math.max(row.input - row.cacheRead, 0);
  const parts = [
    { label: "缓存读", value: row.cacheRead, color: row.source ? sourceColorVar(row.source) : "var(--accent-brand)" },
    { label: "未命中输入", value: uncachedInput, color: "var(--cds-gray-350)" },
    ...(row.cacheCreate > 0 ? [{ label: "缓存写", value: row.cacheCreate, color: "var(--cds-clay)" }] : []),
    { label: "输出", value: row.output, color: "var(--cds-gray-500)" },
  ];

  return (
    <div className="space-y-2">
      <div>
        <div className="truncate font-mono text-[10.5px] font-medium text-muted-foreground" title={row.title}>
          {row.label}
        </div>
        <div className="mt-1 flex items-baseline gap-1.5">
          <span className="text-[18px] font-semibold leading-none tabular-nums text-foreground">
            {fmtTokens(row.total)}
          </span>
          <span className="text-[10.5px] text-muted-foreground">总 Token</span>
        </div>
      </div>
      <div className="space-y-1 border-t border-border/50 pt-1.5">
        {parts.map((p) => (
          <div key={p.label} className="flex items-center gap-1.5 text-[11px]">
            <span className="size-2 shrink-0 rounded-full" style={{ background: p.color }} />
            <span className="min-w-0 flex-1 text-muted-foreground">{p.label}</span>
            <span className="shrink-0 font-mono tabular-nums text-foreground">{fmtTokens(p.value)}</span>
            <span className="w-[44px] shrink-0 text-right font-mono text-[10px] tabular-nums text-muted-foreground">
              {fmtTinyPct(p.value, row.total + Math.max(row.cacheCreate, 0))}
            </span>
          </div>
        ))}
      </div>
    </div>
  );
}

/**
 * 确定性 8 列自适应分配（彻底取代硬编码百分比）：
 * 合并「请求 / 会话」为紧凑两行，首列优先拿足宽度，超宽余量转为列间距。
 */
function computeUsageColumns(containerW: number) {
  const reqW = 94;
  const hitW = 74;
  const tokW = containerW < 840 ? 94 : 110;
  const spdW = 76;
  const ttftW = 66;
  const costW = 78;
  const errW = 54;
  const fixedSum = reqW + hitW + tokW + spdW + ttftW + costW + errW;
  const minPrimary = 200;
  const floor = fixedSum + minPrimary;

  if (containerW <= floor) {
    return {
      widths: [minPrimary, reqW, hitW, tokW, spdW, ttftW, costW, errW],
      colGap: 0,
      minWidth: containerW < floor ? floor : undefined,
    };
  }

  const availPrimary = containerW - fixedSum;
  const primaryCap = Math.max(380, Math.round(containerW * 0.42));
  const primaryW = Math.min(availPrimary, primaryCap);
  const extra = availPrimary - primaryW;
  const colGap = extra > 4 ? extra / 7 : 0;

  return {
    widths: [
      primaryW,
      reqW + colGap,
      hitW + colGap,
      tokW + colGap,
      spdW + colGap,
      ttftW + colGap,
      costW + colGap,
      errW + colGap,
    ],
    colGap,
    minWidth: undefined,
  };
}

export function ProviderTable({
  stats,
  models,
  projects,
  source = "all",
  modelGrouping: controlledModelMode,
  onModelGroupingChange,
  providerGrouping: controlledProviderMode,
  onProviderGroupingChange,
  onDrillToLog,
  onOpenPricing,
}: {
  stats: ProviderStat[];
  models: ModelStat[];
  projects: ProjectStat[];
  source?: SourceFilter;
  modelGrouping?: BreakdownModelMode;
  onModelGroupingChange?: (next: BreakdownModelMode) => void;
  providerGrouping?: BreakdownProviderMode;
  onProviderGroupingChange?: (next: BreakdownProviderMode) => void;
  onDrillToLog?: (filter: RequestLogDrillFilter) => void;
  onOpenPricing?: (modelId?: string) => void;
}) {
  const [dim, setDim] = useState<Dim>("model");
  const [internalModelMode, setInternalModelMode] = useState<BreakdownModelMode>("grouped");
  const [internalProviderMode, setInternalProviderMode] = useState<BreakdownProviderMode>("grouped");
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [sortCol, setSortCol] = useState<SortCol>("total");
  const [sortDir, setSortDir] = useState<"asc" | "desc">("desc");
  const hostRef = useRef<HTMLDivElement>(null);
  const [containerW, setContainerW] = useState(960);
  const { data: pricingCfg } = useQuery({
    queryKey: dashboardKeys.pricing,
    queryFn: api.pricing,
    staleTime: 60_000,
  });

  useEffect(() => {
    if (pricingCfg) setUsdCnyRate(pricingCfg.usdCnyRate);
  }, [pricingCfg]);

  const modelMode = controlledModelMode ?? internalModelMode;
  const providerMode = controlledProviderMode ?? internalProviderMode;

  const setModelMode = (next: BreakdownModelMode) => {
    setInternalModelMode(next);
    onModelGroupingChange?.(next);
  };

  const setProviderMode = (next: BreakdownProviderMode) => {
    setInternalProviderMode(next);
    setExpanded(new Set());
    onProviderGroupingChange?.(next);
  };

  useEffect(() => {
    const el = hostRef.current;
    if (!el) return;
    const update = () => {
      const w = Math.round(el.clientWidth);
      if (w > 0) setContainerW((prev) => (Math.abs(prev - w) <= 1 ? prev : w));
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const onSort = (col: SortCol) => {
    if (sortCol === col) {
      setSortDir((d) => (d === "desc" ? "asc" : "desc"));
    } else {
      setSortCol(col);
      setSortDir("desc");
    }
  };

  const toggle = (id: string) => {
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const rawRows: Row[] = useMemo(() => {
    if (dim === "provider") {
      if (providerMode === "raw") {
        return stats.map((p) => {
          const rowKey = `${p.source}:${p.providerId}`;
          return {
            key: rowKey,
            label: p.name,
            source: p.source,
            title: `${p.name} (${p.providerId}) · ${sourceLabel(p.source)}`,
            requests: p.requests,
            sessions: p.sessions,
            cacheRead: p.cacheReadTokens,
            cacheCreate: p.cacheCreateTokens,
            input: p.inputTokens,
            output: p.outputTokens,
            total: p.totalTokens,
            speed: p.tokensPerSec,
            decode: p.decodeTokensPerSec,
            ttft: p.avgTtftMs,
            costUsd: p.costUsd,
            costCny: p.costCny,
            sortCost: p.cost,
            errors: p.errors,
            rawProviderIds: [p.providerId],
            children: p.models.map((m) => ({
              key: `${rowKey}/${m.modelId}`,
              label: m.modelId,
              source: p.source,
              title: m.modelId,
              rawModelIds: [m.modelId],
              requests: m.requests,
              sessions: m.sessions,
              cacheRead: m.cacheReadTokens,
              cacheCreate: m.cacheCreateTokens,
              input: m.inputTokens,
              output: m.outputTokens,
              total: m.inputTokens + m.outputTokens,
              speed: m.tokensPerSec,
              decode: m.decodeTokensPerSec,
              ttft: m.avgTtftMs,
              singleCost: m.cost,
              singleCurrency: m.currency,
              sortCost: m.cost,
              errors: m.errors ?? 0,
              priced: m.priced,
            })),
          };
        });
      }

      // providerMode === "grouped"（聚合Agent：合并跨 Agent 或重复配置的同名供应商）
      const groups = new Map<string, ProviderStat[]>();
      for (const p of stats) {
        const k = normalizeProviderKey(p.providerId, p.name);
        const list = groups.get(k) ?? [];
        list.push(p);
        groups.set(k, list);
      }

      const merged: Row[] = [];
      for (const [gKey, list] of groups) {
        list.sort((a, b) => b.totalTokens - a.totalTokens || b.requests - a.requests);
        const primaryName = list[0].name;
        let requests = 0;
        let sessions = 0;
        let input = 0;
        let output = 0;
        let cacheRead = 0;
        let cacheCreate = 0;
        let spOut = 0;
        let spDur = 0;
        let decOut = 0;
        let decDur = 0;
        let ttftSum = 0;
        let ttftCnt = 0;
        let costUsd = 0;
        let costCny = 0;
        let sortCost = 0;
        let errors = 0;
        const bySource: Record<string, number> = {};
        const childPool: Array<{ source: string; providerName: string; model: ProviderModelStat }> = [];

        for (const p of list) {
          requests += p.requests;
          sessions += p.sessions;
          input += p.inputTokens;
          output += p.outputTokens;
          cacheRead += p.cacheReadTokens;
          cacheCreate += p.cacheCreateTokens;
          spOut += p.speedOutputTokens ?? 0;
          spDur += p.speedDurationMs ?? 0;
          decOut += p.decodeOutputTokens ?? 0;
          decDur += p.decodeDurationMs ?? 0;
          ttftSum += p.ttftSumMs ?? 0;
          ttftCnt += p.ttftCount ?? 0;
          costUsd += p.costUsd;
          costCny += p.costCny;
          sortCost += p.cost;
          errors += p.errors;
          if (p.totalTokens > 0) {
            bySource[p.source] = (bySource[p.source] ?? 0) + p.totalTokens;
          }
          for (const m of p.models) {
            childPool.push({ source: p.source, providerName: p.name, model: m });
          }
        }

        const distinctSources = Object.keys(bySource);
        const single = list.length === 1 ? list[0] : null;
        const rowKey = `prov-group:${gKey}`;

        merged.push({
          key: rowKey,
          label: primaryName,
          source: distinctSources.length === 1 ? distinctSources[0] : list[0].source,
          title:
            list.length > 1
              ? `${primaryName}（聚合 ${list.length} 个供应商条目）`
              : `${primaryName} (${list[0].providerId})`,
          requests,
          sessions,
          cacheRead,
          cacheCreate,
          input,
          output,
          total: input + output,
          speed: single ? single.tokensPerSec : weightedSpeedFromSums(spOut, spDur),
          decode: single ? single.decodeTokensPerSec : weightedSpeedFromSums(decOut, decDur),
          ttft: single ? single.avgTtftMs : avgTtftFromSums(ttftSum, ttftCnt),
          costUsd,
          costCny,
          sortCost,
          errors,
          bySource: distinctSources.length > 1 ? bySource : undefined,
          rawProviderIds: [...new Set(list.map((p) => p.providerId))],
          preAggKind: "同名供应商聚合",
          preAggItems: list.map((p) => ({
            key: `${p.source}:${p.providerId}`,
            source: p.source,
            label: p.name,
            subLabel:
              p.name !== p.providerId
                ? `${sourceLabel(p.source)} · ${p.providerId}`
                : sourceLabel(p.source),
            tokens: p.totalTokens,
            requests: p.requests,
          })),
          children: mergeProviderChildModels(childPool, rowKey),
        });
      }
      return merged;
    }

    if (dim === "model") {
      if (modelMode === "raw") {
        return models.map((m) => ({
          key: `${m.source}:${m.modelId}`,
          label: m.modelId,
          source: m.source,
          title: `${m.modelId} · ${sourceLabel(m.source)}`,
          requests: m.requests,
          sessions: m.sessions,
          cacheRead: m.cacheReadTokens,
          cacheCreate: m.cacheCreateTokens,
          input: m.inputTokens,
          output: m.outputTokens,
          total: m.inputTokens + m.outputTokens,
          speed: m.tokensPerSec,
          decode: m.decodeTokensPerSec,
          ttft: m.avgTtftMs,
          singleCost: m.cost,
          singleCurrency: m.currency,
          sortCost: m.cost,
          errors: m.errors,
          priced: m.priced,
          rawModelIds: [m.modelId],
        }));
      }

      // modelMode === "grouped"：跨 Agent 与命名变体合并同种模型
      const groups = new Map<string, ModelStat[]>();
      for (const m of models) {
        const k = normalizeModelKey(m.modelId);
        const list = groups.get(k) ?? [];
        list.push(m);
        groups.set(k, list);
      }

      const mergedModels: Row[] = [];
      for (const [cKey, list] of groups) {
        list.sort(
          (a, b) =>
            b.inputTokens + b.outputTokens - (a.inputTokens + a.outputTokens) ||
            b.requests - a.requests,
        );
        const label = pickCanonicalModelLabel(
          cKey,
          list.map((m) => ({ modelId: m.modelId, tokens: m.inputTokens + m.outputTokens })),
        );

        let requests = 0;
        let sessions = 0;
        let input = 0;
        let output = 0;
        let cacheRead = 0;
        let cacheCreate = 0;
        let spOut = 0;
        let spDur = 0;
        let decOut = 0;
        let decDur = 0;
        let ttftSum = 0;
        let ttftCnt = 0;
        let errors = 0;
        let anyUnpriced = false;
        const bySource: Record<string, number> = {};

        for (const m of list) {
          const rowTok = m.inputTokens + m.outputTokens;
          requests += m.requests;
          sessions += m.sessions;
          input += m.inputTokens;
          output += m.outputTokens;
          cacheRead += m.cacheReadTokens;
          cacheCreate += m.cacheCreateTokens;
          spOut += m.speedOutputTokens ?? 0;
          spDur += m.speedDurationMs ?? 0;
          decOut += m.decodeOutputTokens ?? 0;
          decDur += m.decodeDurationMs ?? 0;
          ttftSum += m.ttftSumMs ?? 0;
          ttftCnt += m.ttftCount ?? 0;
          errors += m.errors;
          if (!m.priced) anyUnpriced = true;
          if (rowTok > 0) {
            bySource[m.source] = (bySource[m.source] ?? 0) + rowTok;
          }
        }

        const distinctSources = Object.keys(bySource);
        const single = list.length === 1 ? list[0] : null;
        const costFields = resolveMergedCurrencyCost(list);

        mergedModels.push({
          key: `model-group:${cKey}`,
          label,
          source: distinctSources.length === 1 ? distinctSources[0] : list[0].source,
          title:
            list.length > 1
              ? `${label}（聚合 ${list.length} 条原始模型记录）`
              : `${label} · ${sourceLabel(list[0].source)}`,
          requests,
          sessions,
          cacheRead,
          cacheCreate,
          input,
          output,
          total: input + output,
          speed: single ? single.tokensPerSec : weightedSpeedFromSums(spOut, spDur),
          decode: single ? single.decodeTokensPerSec : weightedSpeedFromSums(decOut, decDur),
          ttft: single ? single.avgTtftMs : avgTtftFromSums(ttftSum, ttftCnt),
          ...costFields,
          errors,
          priced: !anyUnpriced,
          bySource: distinctSources.length > 1 ? bySource : undefined,
          rawModelIds: [...new Set(list.map((m) => m.modelId))],
          preAggKind: "同种模型聚合",
          preAggItems: list.map((m) => ({
            key: `${m.source}:${m.modelId}`,
            source: m.source,
            label: m.modelId,
            subLabel: sourceLabel(m.source),
            tokens: m.inputTokens + m.outputTokens,
            requests: m.requests,
          })),
        });
      }
      return mergedModels;
    }

    // dim === "project"：默认跨 Agent 聚合；即使只有单个 Agent 工作也提取其 source 以渲染主题色晕染圆点
    return projects.map((p) => {
      const orderedSources: string[] = SOURCE_ORDER.filter((id) => (p.bySource?.[id] ?? 0) > 0);
      if (orderedSources.length === 0 && p.bySource) {
        for (const [k, v] of Object.entries(p.bySource)) {
          if (v > 0) orderedSources.push(k);
        }
      }
      if (orderedSources.length === 0 && source !== "all") {
        orderedSources.push(source);
      }
      return {
        key: p.directory,
        label: p.name,
        source: orderedSources[0],
        title: p.directory,
        requests: p.requests,
        sessions: p.sessions,
        cacheRead: p.cacheReadTokens,
        cacheCreate: p.cacheCreateTokens,
        input: p.inputTokens,
        output: p.outputTokens,
        total: p.totalTokens,
        speed: p.tokensPerSec,
        decode: p.decodeTokensPerSec,
        ttft: p.avgTtftMs,
        costUsd: p.costUsd,
        costCny: p.costCny,
        sortCost: p.cost,
        errors: p.errors,
        bySource: p.bySource,
        byModel: p.byModel,
      };
    });
  }, [dim, providerMode, modelMode, stats, models, projects, source]);

  const rows = useMemo(() => {
    const valOf = (r: Row): number => {
      switch (sortCol) {
        case "requests":
          return r.requests;
        case "hitRate":
          return hitRateOf(r);
        case "total":
          return r.total;
        case "speed":
          return r.speed ?? -1;
        case "ttft":
          return r.ttft ?? -1;
        case "cost":
          return r.sortCost;
        case "errors":
          return r.errors;
      }
    };
    const mul = sortDir === "desc" ? -1 : 1;
    return [...rawRows].sort((a, b) => (valOf(a) - valOf(b)) * mul);
  }, [rawRows, sortCol, sortDir]);

  const totals = useMemo(
    () =>
      rows.reduce(
        (a, r) => ({
          requests: a.requests + r.requests,
          sessions: a.sessions + r.sessions,
          total: a.total + r.total,
          errors: a.errors + r.errors,
        }),
        { requests: 0, sessions: 0, total: 0, errors: 0 },
      ),
    [rows],
  );
  const maxRequests = Math.max(...rows.map((r) => r.requests), 1);
  const maxTotal = Math.max(...rows.map((r) => r.total), 1);
  const layout = useMemo(() => computeUsageColumns(containerW), [containerW]);

  const title = DIMS.find((d) => d.value === dim)?.label ?? "按模型";
  // 按项目视图中即便只选了单个 Agent 或项目内仅单个 Agent 工作，也始终展示该 Agent 主题色晕染圆点
  const showSourceDot = dim === "project" || source === "all";
  const isExpandableDim = dim === "provider";

  const hintSubtitle =
    dim === "project"
      ? "指上 Tokens 查看 Agent 与模型双段明细 · 点击列头排序"
      : isExpandableDim
        ? "点击供应商行展开模型明细 · 指上聚合数字或 Tokens 查看明细"
        : modelMode === "grouped"
          ? "指上模型名称查看定价规则 · 指上聚合数字或 Tokens 查看明细 · 点击列头排序"
          : "点击列头排序 · 悬停表头查看指标口径";

  return (
    <Panel
      title={title}
      actions={
        <div className="flex flex-wrap items-center gap-2">
          {dim === "model" && (
            <Segmented value={modelMode} options={MODEL_MODES} onChange={setModelMode} />
          )}
          {dim === "provider" && (
            <Segmented value={providerMode} options={PROVIDER_MODES} onChange={setProviderMode} />
          )}
          <Segmented value={dim} options={DIMS} onChange={setDim} />
        </div>
      }
    >
      <div className="flex flex-wrap items-baseline gap-x-6 gap-y-2 px-1 pb-3">
        <Stat label="请求" value={fmtNumber(totals.requests)} />
        <Stat label="会话" value={fmtNumber(totals.sessions)} />
        <Stat label="Tokens" value={fmtTokens(totals.total)} />
        <Stat label="错误" value={fmtNumber(totals.errors)} />
        <span className="ml-auto hidden text-[11px] text-muted-foreground md:inline">
          {hintSubtitle}
        </span>
      </div>

      <div
        ref={hostRef}
        className={cn("-mx-1", layout.minWidth ? "overflow-x-auto" : "overflow-clip")}
      >
        <table
          className={cn(TABLE_BASE, "col-gap table-fixed")}
          style={
            {
              ...(layout.minWidth ? { minWidth: layout.minWidth } : {}),
              "--col-gap": `${layout.colGap}px`,
            } as CSSProperties
          }
        >
          <colgroup>
            {layout.widths.map((w, i) => (
              <col key={i} style={{ width: `${w}px` }} />
            ))}
          </colgroup>
          <thead className={THEAD_STICKY}>
            <tr>
              <th className={cn(TH_BASE, "text-left")}>{HEAD_LABEL[dim]}</th>
              <SortableTh col="requests" activeCol={sortCol} dir={sortDir} onSort={onSort}>
                请求 / 会话
              </SortableTh>
              <SortableTh
                col="hitRate"
                activeCol={sortCol}
                dir={sortDir}
                onSort={onSort}
                align="center"
                hint={HIT_RATE_HINT}
              >
                命中率
              </SortableTh>
              <SortableTh
                col="total"
                activeCol={sortCol}
                dir={sortDir}
                onSort={onSort}
                hint={TOKENS_HINT}
              >
                Tokens
              </SortableTh>
              <SortableTh
                col="speed"
                activeCol={sortCol}
                dir={sortDir}
                onSort={onSort}
                hint={SPEED_HINT}
              >
                速度
              </SortableTh>
              <SortableTh col="ttft" activeCol={sortCol} dir={sortDir} onSort={onSort} align="center">
                首 tok
              </SortableTh>
              <SortableTh col="cost" activeCol={sortCol} dir={sortDir} onSort={onSort}>
                费用
              </SortableTh>
              <SortableTh
                col="errors"
                activeCol={sortCol}
                dir={sortDir}
                onSort={onSort}
                hint={
                  <HintText title="错误数">
                    包含模型请求失败与归属到该项的真实工具调用失败（不含预期非零退出），与请求日志报错数同口径。
                  </HintText>
                }
              >
                错误
              </SortableTh>
            </tr>
          </thead>
          <tbody>
            {rows.map((r) => {
              const open = expanded.has(r.key);
              const expandable = Boolean(r.children?.length);
              const barTone = r.source ? sourceColorVar(r.source) : "var(--accent-brand)";
              const multiSourceBadgeCount = r.bySource
                ? Object.values(r.bySource).filter((v) => v > 0).length
                : 0;
              const hasMergedPreAgg = Boolean(r.preAggItems && r.preAggItems.length > 1);
              const showRawChildBadge =
                dim === "provider" && providerMode === "raw" && Boolean(r.children?.length);

              const labelAndBadge = (
                <span className="group/agg inline-flex min-w-0 items-center gap-1.5">
                  <span
                    className={cn(
                      "min-w-0 truncate font-medium",
                      dim !== "project" && "font-mono text-[11.5px]",
                    )}
                    title={dim === "model" || hasMergedPreAgg || showRawChildBadge ? undefined : r.title}
                  >
                    {r.label}
                  </span>
                  {hasMergedPreAgg && r.preAggItems && (
                    <span className="shrink-0 rounded-full bg-accent px-1.5 py-px text-[10px] tabular-nums text-muted-foreground transition-colors group-hover/agg:bg-foreground/15 group-hover/agg:text-foreground">
                      {r.preAggItems.length}
                    </span>
                  )}
                  {showRawChildBadge && r.children && (
                    <span className="shrink-0 rounded-full bg-accent px-1.5 py-px text-[10px] tabular-nums text-muted-foreground transition-colors group-hover/agg:bg-foreground/15 group-hover/agg:text-foreground">
                      {r.children.length}
                    </span>
                  )}
                </span>
              );

              // 模型行首列：名称与聚合数字拆成两个并列 Hint（不嵌套）——
              // 指模型名称弹定价规则卡，指旁边的聚合数字徽标弹回原来的聚合明细列表 PreAggListCard。
              const modelLabelAndBadge = (
                <span className="group/agg inline-flex min-w-0 items-center gap-1.5">
                  <Hint
                    side="bottom"
                    align="start"
                    openDelay={150}
                    className={cn(BREAKDOWN_CARD_CLASS, "w-[400px]")}
                    content={
                      <ModelPricingHintCard
                        label={r.label}
                        rawModelIds={r.rawModelIds && r.rawModelIds.length > 0 ? r.rawModelIds : [r.label]}
                        pricing={pricingCfg}
                        onOpenPricing={onOpenPricing}
                      />
                    }
                  >
                    <span className="min-w-0 truncate font-medium font-mono text-[11.5px]">{r.label}</span>
                  </Hint>
                  {hasMergedPreAgg && r.preAggItems && (
                    <Hint
                      side="bottom"
                      align="start"
                      openDelay={150}
                      className="w-max min-w-[380px] max-w-[min(560px,calc(100vw-32px))]"
                      content={
                        <PreAggListCard
                          heading={r.preAggKind ?? "同种模型聚合"}
                          label={r.label}
                          total={r.total}
                          items={r.preAggItems}
                        />
                      }
                    >
                      <span className="shrink-0 rounded-full bg-accent px-1.5 py-px text-[10px] tabular-nums text-muted-foreground transition-colors hover:bg-foreground/15 hover:text-foreground">
                        {r.preAggItems.length}
                      </span>
                    </Hint>
                  )}
                </span>
              );

              const canDrillRow = Boolean(onDrillToLog && !expandable && (dim === "model" || dim === "project"));
              const handleRowClick = () => {
                if (expandable) {
                  toggle(r.key);
                  return;
                }
                if (!canDrillRow || !onDrillToLog) return;
                if (dim === "model") {
                  onDrillToLog({
                    models: r.rawModelIds && r.rawModelIds.length > 0 ? r.rawModelIds : [r.label],
                    modelLabel: r.label,
                    label: `模型：${r.label}`,
                  });
                } else if (dim === "project") {
                  onDrillToLog({
                    project: r.title || r.label,
                    projectLabel: r.label,
                    label: `项目：${r.label}`,
                  });
                }
              };

              return (
                <Fragment key={r.key}>
                  <tr
                    className={cn(TR_ROW, (expandable || canDrillRow) && "cursor-pointer", open && "bg-accent/30")}
                    onClick={expandable || canDrillRow ? handleRowClick : undefined}
                  >
                    <td className={cn(TD_BASE, "max-w-0 text-left")}>
                      <div className="flex min-w-0 items-center gap-1.5">
                        {isExpandableDim && (
                          <span className="inline-flex w-3 shrink-0 items-center text-muted-foreground">
                            {expandable ? (
                              open ? <ChevronDown size={12} /> : <ChevronRight size={12} />
                            ) : null}
                          </span>
                        )}
                        {showSourceDot && r.source && multiSourceBadgeCount <= 1 && (
                          <SourceDot source={r.source} active className="shrink-0" />
                        )}
                        {showSourceDot && multiSourceBadgeCount > 1 && r.bySource && (
                          <SourceDotStack
                            sources={SOURCE_ORDER.filter((id) => (r.bySource?.[id] ?? 0) > 0)}
                            max={3}
                          />
                        )}

                        {dim === "model" ? (
                          modelLabelAndBadge
                        ) : hasMergedPreAgg && r.preAggItems ? (
                          <Hint
                            side="bottom"
                            align="start"
                            openDelay={150}
                            className="w-max min-w-[380px] max-w-[min(560px,calc(100vw-32px))]"
                            content={
                              <PreAggListCard
                                heading={r.preAggKind ?? "聚合明细"}
                                label={r.label}
                                total={r.total}
                                items={r.preAggItems}
                              />
                            }
                          >
                            {labelAndBadge}
                          </Hint>
                        ) : showRawChildBadge ? (
                          <Hint
                            side="bottom"
                            align="start"
                            openDelay={180}
                            className="w-max min-w-[360px] max-w-[min(520px,calc(100vw-32px))]"
                            content={<ProviderChildrenCard row={r} />}
                          >
                            {labelAndBadge}
                          </Hint>
                        ) : (
                          labelAndBadge
                        )}

                        {r.priced === false && (
                          onOpenPricing ? (
                            <button
                              type="button"
                              onClick={(e) => {
                                e.stopPropagation();
                                onOpenPricing(r.label);
                              }}
                              className="shrink-0"
                              title="去设置页配置单价"
                            >
                              <StatBadge tone="warn">未定价</StatBadge>
                            </button>
                          ) : (
                            <StatBadge tone="warn">未定价</StatBadge>
                          )
                        )}
                      </div>
                    </td>
                    <td className={TD_NUM}>
                      <div className="flex w-full flex-col items-end gap-0.5 leading-tight">
                        <span>{fmtNumber(r.requests)}</span>
                        <span className="text-[10px] text-muted-foreground">{fmtNumber(r.sessions)} 会话</span>
                        <MiniBar value={r.requests} max={maxRequests} tone={barTone} className="mt-0.5 w-full" />
                      </div>
                    </td>
                    <td className={cn(TD_BASE, "text-center")}>
                      <HitRatePill read={r.cacheRead} input={r.input} write={r.cacheCreate} />
                    </td>
                    <td className={TD_NUM}>
                      <Hint
                        side="left"
                        align="center"
                        openDelay={180}
                        className={
                          dim === "project"
                            ? "w-max min-w-[380px] max-w-[min(540px,calc(100vw-32px))]"
                            : r.preAggItems && r.preAggItems.length > 0
                              ? "w-max min-w-[380px] max-w-[min(560px,calc(100vw-32px))]"
                              : "w-[300px]"
                        }
                        content={<TokenHoverContent row={r} isProject={dim === "project"} />}
                      >
                        <div className="flex w-full cursor-default flex-col items-end gap-1 rounded px-0.5 py-0.5 transition-colors hover:bg-accent/50">
                          <span>{fmtTokens(r.total)}</span>
                          <StackBar
                            segments={tokenSegments(r)}
                            max={maxTotal}
                            showTitle={false}
                            className="w-full"
                          />
                        </div>
                      </Hint>
                    </td>
                    <td className={TD_NUM}>
                      <div className="flex flex-col items-end leading-tight">
                        <span>{fmtSpeed(r.speed)}</span>
                        <span className="text-[10px] text-muted-foreground">解 {fmtSpeed(r.decode)}</span>
                      </div>
                    </td>
                    <td className={cn(TD_BASE, "text-center")}>
                      <TtftPill ms={r.ttft} />
                    </td>
                    <td className={TD_NUM}>
                      <SplitCost
                        usd={r.costUsd}
                        cny={r.costCny}
                        singleCost={r.singleCost}
                        singleCurrency={r.singleCurrency}
                      />
                    </td>
                    <td className={TD_NUM}>
                      {r.errors > 0 ? (
                        onDrillToLog ? (
                          <button
                            type="button"
                            onClick={(e) => {
                              e.stopPropagation();
                              if (dim === "model") {
                                onDrillToLog({
                                  models: r.rawModelIds && r.rawModelIds.length > 0 ? r.rawModelIds : [r.label],
                                  modelLabel: r.label,
                                  status: "error",
                                  label: `错误 · ${r.label}`,
                                });
                              } else if (dim === "project") {
                                onDrillToLog({
                                  project: r.title || r.label,
                                  projectLabel: r.label,
                                  status: "error",
                                  label: `错误 · ${r.label}`,
                                });
                              } else {
                                onDrillToLog({
                                  providers: r.rawProviderIds,
                                  providerLabel: r.label,
                                  status: "error",
                                  label: `错误 · ${r.label}`,
                                });
                              }
                            }}
                            title="在请求日志中查看这些错误请求"
                          >
                            <StatBadge tone="err">{fmtNumber(r.errors)}</StatBadge>
                          </button>
                        ) : (
                          <StatBadge tone="err">{fmtNumber(r.errors)}</StatBadge>
                        )
                      ) : (
                        <EmptyDash />
                      )}
                    </td>
                  </tr>

                  {open &&
                    r.children?.map((c) => {
                      const childTone = c.source ? sourceColorVar(c.source) : barTone;
                      const childHasMerged = Boolean(c.preAggItems && c.preAggItems.length > 1);
                      const childMultiSourceCount = c.bySource
                        ? Object.values(c.bySource).filter((v) => v > 0).length
                        : 0;

                      const childLabelAndBadge = (
                        <span className="group/cagg inline-flex min-w-0 items-center gap-1.5">
                          <Hint
                            side="bottom"
                            align="start"
                            openDelay={150}
                            className={cn(BREAKDOWN_CARD_CLASS, "w-[400px]")}
                            content={
                              <ModelPricingHintCard
                                label={c.label}
                                rawModelIds={c.rawModelIds && c.rawModelIds.length > 0 ? c.rawModelIds : [c.label]}
                                pricing={pricingCfg}
                                onOpenPricing={onOpenPricing}
                              />
                            }
                          >
                            <span className="min-w-0 truncate font-mono text-[11px] text-muted-foreground">
                              {c.label}
                            </span>
                          </Hint>
                          {childHasMerged && c.preAggItems && (
                            <Hint
                              side="bottom"
                              align="start"
                              openDelay={150}
                              className="w-max min-w-[380px] max-w-[min(560px,calc(100vw-32px))]"
                              content={
                                <PreAggListCard
                                  heading={c.preAggKind ?? "同种模型聚合"}
                                  label={c.label}
                                  total={c.total}
                                  items={c.preAggItems}
                                />
                              }
                            >
                              <span className="shrink-0 rounded-full bg-accent px-1 py-px text-[9.5px] tabular-nums text-muted-foreground transition-colors hover:bg-foreground/15 hover:text-foreground">
                                {c.preAggItems.length}
                              </span>
                            </Hint>
                          )}
                        </span>
                      );

                      return (
                        <tr
                          key={c.key}
                          className={cn(TR_CHILD, "bg-accent/15", onDrillToLog && "cursor-pointer")}
                          onClick={
                            onDrillToLog
                              ? () =>
                                  onDrillToLog({
                                    models: c.rawModelIds && c.rawModelIds.length > 0 ? c.rawModelIds : [c.label],
                                    modelLabel: c.label,
                                    providers: r.rawProviderIds,
                                    providerLabel: r.label,
                                    label: `${r.label} · ${c.label}`,
                                  })
                              : undefined
                          }
                        >
                          <td className={cn(TD_BASE, "max-w-0 text-left")}>
                            <div className="flex min-w-0 items-center gap-1.5 pl-6">
                              <span className="h-3 w-px shrink-0 bg-clay/45" aria-hidden />
                              {childMultiSourceCount > 1 && c.bySource ? (
                                <span className="inline-flex shrink-0 items-center -space-x-1" aria-hidden>
                                  {SOURCE_ORDER.filter((id) => (c.bySource?.[id] ?? 0) > 0)
                                    .slice(0, 3)
                                    .map((id) => (
                                      <SourceDot
                                        key={id}
                                        source={id}
                                        active
                                        className="ring-1 ring-card"
                                      />
                                    ))}
                                </span>
                              ) : null}

                              {childLabelAndBadge}

                              {c.priced === false && (
                                onOpenPricing ? (
                                  <button
                                    type="button"
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      onOpenPricing(c.label);
                                    }}
                                    className="shrink-0"
                                    title="去设置页配置单价"
                                  >
                                    <StatBadge tone="warn">未定价</StatBadge>
                                  </button>
                                ) : (
                                  <StatBadge tone="warn">未定价</StatBadge>
                                )
                              )}
                            </div>
                          </td>
                          <td className={TD_NUM}>
                            <div className="flex w-full flex-col items-end gap-0.5 leading-tight">
                              <span>{fmtNumber(c.requests)}</span>
                              <span className="text-[10px] text-muted-foreground">{fmtNumber(c.sessions)} 会话</span>
                              <MiniBar value={c.requests} max={maxRequests} tone={childTone} className="mt-0.5 w-full" />
                            </div>
                          </td>
                          <td className={cn(TD_BASE, "text-center")}>
                            <HitRatePill read={c.cacheRead} input={c.input} write={c.cacheCreate} />
                          </td>
                          <td className={TD_NUM}>
                            <Hint
                              side="left"
                              align="center"
                              openDelay={180}
                              className={
                                childHasMerged
                                  ? "w-max min-w-[380px] max-w-[min(560px,calc(100vw-32px))]"
                                  : "w-[292px]"
                              }
                              content={<TokenHoverContent row={c} isProject={false} />}
                            >
                              <div className="flex w-full cursor-default flex-col items-end gap-1 rounded px-0.5 py-0.5 transition-colors hover:bg-accent/50">
                                <span>{fmtTokens(c.total)}</span>
                                <StackBar
                                  segments={tokenSegments(c)}
                                  max={maxTotal}
                                  showTitle={false}
                                  className="w-full"
                                />
                              </div>
                            </Hint>
                          </td>
                          <td className={TD_NUM}>
                            <div className="flex flex-col items-end leading-tight">
                              <span>{fmtSpeed(c.speed)}</span>
                              <span className="text-[10px] text-muted-foreground">解 {fmtSpeed(c.decode)}</span>
                            </div>
                          </td>
                          <td className={cn(TD_BASE, "text-center")}>
                            <TtftPill ms={c.ttft} />
                          </td>
                          <td className={TD_NUM}>
                            <SplitCost
                              usd={c.costUsd}
                              cny={c.costCny}
                              singleCost={c.singleCost}
                              singleCurrency={c.singleCurrency}
                            />
                          </td>
                          <td className={TD_NUM}>
                            {c.errors > 0 ? <StatBadge tone="err">{fmtNumber(c.errors)}</StatBadge> : <EmptyDash />}
                          </td>
                        </tr>
                      );
                    })}
                </Fragment>
              );
            })}

            {rows.length === 0 && (
              <tr>
                <td colSpan={8} className="px-2 py-12 text-center text-[13px] text-muted-foreground">
                  该时间范围内没有数据
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
    </Panel>
  );
}
