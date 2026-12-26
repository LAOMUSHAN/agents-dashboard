import { useMemo, useState } from "react";
import type { DataScope, RateWindowMode, SourceFilter, SourceStatus, TokenRate } from "../../shared/types";
import { fmtTimestamp, fmtTokens } from "../format";
import { SOURCE_ORDER, SOURCE_REGISTRY } from "@/lib/sourceRegistry";
import { Hint } from "./ui/hint";
import { Segmented } from "./ui/segmented";
import { cn } from "@/lib/utils";

const WINDOW_MODE_OPTIONS: { value: RateWindowMode; label: string }[] = [
  { value: "auto", label: "自动" },
  { value: 30, label: "30s" },
  { value: 60, label: "1m" },
  { value: 120, label: "2m" },
  { value: 300, label: "5m" },
];

/**
 * 顶栏实时 Token 速度（总速度口径），数据直接跟随运行态心跳（活跃 2 秒 / 空闲 5 秒）更新。
 *
 * 主数字 = 窗口内**输出**摊分到解码段后 ÷ 「窗口内有调用在跑的墙钟并集」。
 * 与总览「总速度」（输出 ÷ LLM 耗时）同口径：单请求约 100 tok/s，N 个对话真正
 * 同时跑就是约 N × 100；窗口内没有调用在跑就是 0。
 *
 * 分子刻意不含输入：DSH 一次调用输入 60k–180k（94%–99% 是缓存读），算进去会把
 * 读数拉到万级。分母刻意不用整个刷新窗口：5 个对话各跑 10 秒、窗口 120 秒，
 * 5000 输出 ÷ 120 会把 500 摊成 41（虚低）。
 */
export function TokenRateBadge({
  rate,
  rateIntervalSec,
  rateWindowMode = "auto",
  onRateWindowModeChange,
  includeInFlightEst = false,
  onIncludeInFlightEstChange,
  scope = "all",
  dataScope = "all",
  sources = [],
  pending = false,
}: {
  rate: TokenRate | null;
  /** 运行态心跳当前刷新周期（秒）：活跃/迟滞期 2 秒，空闲期 5 秒；与面板定时刷新无关 */
  rateIntervalSec: number;
  /** 采样窗口模式（自动或固定秒数） */
  rateWindowMode?: RateWindowMode;
  onRateWindowModeChange?: (mode: RateWindowMode) => void;
  /** 是否在 UI 中叠加展示因果时长加权在途估算（默认关，带 ~ 前缀与实测严格区分） */
  includeInFlightEst?: boolean;
  onIncludeInFlightEstChange?: (next: boolean) => void;
  /** 当前数据源范围：决定弹窗里列出哪些来源 */
  scope?: SourceFilter;
  /** 全局数据范围（全部 / 只看 benchmark / 只看原生），与 source 筛选正交；仅用于口径标注 */
  dataScope?: DataScope;
  /** 各来源可用性；未接入的来源显示「未接入」而不是 0 */
  sources?: SourceStatus[];
  /** 首次取数中；此时还没有任何速度快照 */
  pending?: boolean;
}) {
  const displayRate = rate;
  const [showAllSources, setShowAllSources] = useState(false);

  const measuredSpeed = displayRate?.activeTokensPerSec ?? 0;
  const inFlightRequests = displayRate?.inFlightRequests ?? 0;
  const inFlightOldestMs = displayRate?.inFlightOldestMs ?? null;
  const estSpeed = displayRate?.estimatedActiveTokensPerSec ?? null;
  const showEstimated = Boolean(
    includeInFlightEst && inFlightRequests > 0 && estSpeed !== null && estSpeed > 0,
  );
  const speed = showEstimated && estSpeed !== null ? estSpeed : measuredSpeed;
  const generatingOnly = !showEstimated && measuredSpeed <= 0 && inFlightRequests > 0;
  const active = speed > 0 || inFlightRequests > 0;
  const value = displayRate
    ? showEstimated && estSpeed !== null
      ? `~${fmtSpeed(estSpeed)}`
      : fmtSpeed(measuredSpeed)
    : pending
      ? "…"
      : "—";
  const effectiveWindowSec =
    displayRate?.windowSec ?? (rateWindowMode === "auto" ? 30 : rateWindowMode);
  const activeSecs =
    ((showEstimated ? displayRate?.estimatedActiveMs : displayRate?.activeMs) ?? 0) / 1000;
  const stateLabel = pending
    ? "等待数据"
    : showEstimated
      ? "活跃 · 含估算"
      : speed > 0
        ? "活跃"
        : inFlightRequests > 0
          ? "生成中"
          : "空闲";

  // 弹窗按当前数据源范围列出所有来源：没有调用的来源补 0，未接入的显示「未接入」，Hermes 标「小时桶」。
  const sourceRows = useMemo(() => {
    const ids = scope === "all" ? SOURCE_ORDER : [scope];
    const rates = new Map((displayRate?.bySource ?? []).map((s) => [s.source, s]));
    const inFlights = new Map((displayRate?.inFlightBySource ?? []).map((s) => [s.source, s]));
    const statuses = new Map(sources.map((s) => [s.id, s]));
    const estActiveSecs = (displayRate?.estimatedActiveMs ?? 0) / 1000;
    return ids.map((id) => {
      const row = rates.get(id);
      const inf = inFlights.get(id);
      const status = statuses.get(id);
      const meta = SOURCE_REGISTRY[id];
      const measuredContrib = row?.tokensPerSec ?? 0;
      const contribution =
        showEstimated && estActiveSecs > 0
          ? ((row?.outputTokens ?? 0) + (inf?.estimatedOutputTokens ?? 0)) / estActiveSecs
          : measuredContrib;
      return {
        id,
        label: status?.label ?? meta?.label ?? id,
        color: meta?.colorVar ?? "var(--cds-text-muted)",
        available: status?.available ?? true,
        contribution,
        inFlight: inf?.requests ?? 0,
      };
    });
  }, [displayRate, scope, sources, showEstimated]);
  const hasAgTiming =
    scope === "antigravity" ||
    (displayRate?.bySource ?? []).some((s) => s.source === "antigravity");
  const hasHermes = sourceRows.some((s) => s.id === "hermes" && s.available);

  // 活跃优先：有贡献或在途的来源排前（按贡献降序），其余空闲来源折叠
  const activeRows = useMemo(() => {
    const order = new Map(SOURCE_ORDER.map((id, i) => [id, i]));
    return sourceRows
      .filter((s) => s.contribution > 0 || s.inFlight > 0)
      .sort(
        (a, b) =>
          b.contribution - a.contribution ||
          b.inFlight - a.inFlight ||
          (order.get(a.id) ?? 99) - (order.get(b.id) ?? 99),
      );
  }, [sourceRows]);
  const idleRows = useMemo(() => {
    const order = new Map(SOURCE_ORDER.map((id, i) => [id, i]));
    return sourceRows
      .filter((s) => !(s.contribution > 0 || s.inFlight > 0))
      .sort((a, b) => (order.get(a.id) ?? 99) - (order.get(b.id) ?? 99));
  }, [sourceRows]);
  // 只有 ≥2 个来源有实际贡献时才显示头部迷你构成条；纯在途（0 贡献）不触发
  const activeContributors = activeRows.filter((s) => s.contribution > 0);

  const renderSourceRow = (s: (typeof sourceRows)[number]) => {
    const share = compositionTotal > 0 ? s.contribution / compositionTotal : 0;
    const isHermesBucket =
      s.id === "hermes" && s.available && s.contribution <= 0 && s.inFlight === 0;
    const idle = s.contribution <= 0 && s.inFlight <= 0;
    const valueText = isHermesBucket
      ? "—"
      : s.available
        ? s.contribution > 0
          ? fmtSpeed(s.contribution)
          : "0.0"
        : "—";
    const shareText = isHermesBucket
      ? "小时桶"
      : !s.available
        ? "未接入"
        : s.inFlight > 0 && s.contribution <= 0
          ? `${s.inFlight} 在途`
          : share > 0
            ? s.inFlight > 0
              ? `${(share * 100).toFixed(1)}% · +${s.inFlight}`
              : `${(share * 100).toFixed(1)}%`
            : "—";
    return (
      <div key={s.id} className="flex h-[26px] items-center gap-2 px-2">
        <span
          aria-hidden
          className="size-[6px] shrink-0 rounded-full"
          style={{
            background: idle ? "transparent" : s.color,
            boxShadow: idle ? `inset 0 0 0 1px ${s.color}` : undefined,
          }}
        />
        <span
          className={cn(
            "min-w-0 flex-1 truncate text-[11px] leading-none",
            idle ? "text-muted-foreground" : "text-foreground/90",
          )}
        >
          {s.label}
        </span>
        <span
          className={cn(
            "w-[42px] shrink-0 text-right font-mono text-[12.5px] leading-none font-medium tabular-nums",
            idle ? "text-muted-foreground" : "text-foreground",
          )}
        >
          {valueText}
        </span>
        <span
          className={cn(
            "w-[62px] shrink-0 whitespace-nowrap text-right font-mono text-[10px] leading-none tabular-nums",
            idle ? "text-muted-foreground/70" : "text-muted-foreground",
          )}
        >
          {shareText}
        </span>
      </div>
    );
  };

  // 分项分母用分项之和（= 总速度）；用它算占比，堆叠条永远正好铺满
  const compositionTotal = sourceRows.reduce((sum, s) => sum + s.contribution, 0);
  // 只选一个来源时没有横向比较的必要，来源卡改成一行，避免右侧大片留白
  const singleSource = sourceRows.length === 1;

  // 活跃优先后弹窗不再按旧版 8 列卡片留 496px 宽：单活跃源 360px，多活跃源 380px
  const popupWidth = activeRows.length >= 2 ? "w-[380px]" : "w-[360px]";

  return (
    // 大卡片用不透明底：HintCard 默认的半透明 + 毛玻璃会让底下的图表文字透出来
    <Hint
      className={cn(popupWidth, "bg-popover p-4")}
      content={
        <div className="text-popover-foreground">
          {/* 标题行：名称 +（多活跃源时）迷你构成条 + 采样状态 */}
          <div className="flex items-center justify-between gap-3">
            <div className="flex min-w-0 items-center gap-2.5">
              <span className="truncate text-[11px] font-medium tracking-[0.06em] text-muted-foreground">
                实时 Token 速度
              </span>
              {dataScope !== "all" && (
                <span
                  title={
                    dataScope === "benchmark"
                      ? "当前只统计 benchmark 隔离评测调用"
                      : "当前只统计日常原生调用"
                  }
                  className="inline-flex shrink-0 items-center rounded-full bg-accent px-1.5 py-px text-[10px] leading-none font-medium text-muted-foreground"
                >
                  {dataScope === "benchmark" ? "benchmark" : "原生"}
                </span>
              )}
              {activeContributors.length >= 2 && (
                <span
                  aria-hidden
                  className="flex h-1 w-[72px] shrink-0 gap-[2px] overflow-hidden rounded-full bg-[var(--cds-segmented-track)]"
                >
                  {activeContributors.map((s) => {
                    const share = compositionTotal > 0 ? s.contribution / compositionTotal : 0;
                    if (share <= 0) return null;
                    return (
                      <span
                        key={s.id}
                        className="h-full rounded-full transition-[width] duration-500 ease-out"
                        style={{
                          width: `${share * 100}%`,
                          minWidth: 2,
                          background: s.color,
                        }}
                      />
                    );
                  })}
                </span>
              )}
            </div>
            <span className="inline-flex shrink-0 items-center gap-1.5 text-[11px] text-muted-foreground">
              <span
                className={cn(
                  "size-[5px] rounded-full",
                  active ? "bg-[var(--cds-clay)]" : "bg-muted-foreground/40",
                  generatingOnly && "animate-pulse",
                )}
              />
              {stateLabel}
            </span>
          </div>

          {/* 主数字 + 窗口摘要 */}
          <div className="mt-2.5 flex items-end justify-between gap-3">
            <div className="flex items-baseline gap-1.5">
              <span
                className={cn(
                  "text-[32px] leading-[0.9] font-medium tracking-[-0.03em] tabular-nums",
                  active ? "text-foreground" : "text-muted-foreground",
                )}
              >
                {value}
              </span>
              <span className="text-[10px] text-muted-foreground">tok/s</span>
            </div>
            {displayRate && (
              <div className="flex items-end gap-4 pb-0.5">
                <div className="flex flex-col gap-1">
                  <span className="text-[10px] leading-none text-muted-foreground">窗口</span>
                  <span className="whitespace-nowrap text-[11px] leading-none tabular-nums">
                    {effectiveWindowSec} 秒
                    {rateWindowMode === "auto" && (
                      <span className="ml-1 text-[10px] text-muted-foreground">自动</span>
                    )}
                  </span>
                </div>
                <div className="flex flex-col gap-1">
                  <span className="text-[10px] leading-none text-muted-foreground">请求</span>
                  <span className="text-[11px] leading-none tabular-nums">{displayRate.requests}</span>
                </div>
                <div className="flex flex-col gap-1">
                  <span className="text-[10px] leading-none text-muted-foreground">会话</span>
                  <span className="text-[11px] leading-none tabular-nums">{displayRate.sessions}</span>
                </div>
              </div>
            )}
          </div>

          {displayRate && inFlightRequests > 0 && (
            <div className="mt-2 flex items-center justify-between gap-2 rounded-md border border-[var(--cds-clay)]/25 bg-[var(--cds-clay)]/8 px-2.5 py-1.5 text-[10px] leading-snug text-popover-foreground/90">
              <span>
                {showEstimated && estSpeed !== null ? (
                  <>
                    实测 <span className="font-medium tabular-nums">{fmtSpeed(measuredSpeed)}</span>{" "}
                    tok/s · 在途估算{" "}
                    <span className="font-medium tabular-nums">
                      +{fmtTokens(displayRate.estimatedInFlightOutput)}
                    </span>{" "}
                    tok（{inFlightRequests} 进行中）
                  </>
                ) : (
                  <>
                    {inFlightRequests} 个请求正在生成中
                    {inFlightOldestMs != null ? `（最长 ${fmtElapsedSec(inFlightOldestMs)}）` : ""}
                    ，落库后计入实测
                  </>
                )}
              </span>
            </div>
          )}

          {displayRate ? (
            <>
              {/* 来源列表：活跃优先（完整名称 + 数值 + 占比），空闲折叠 */}
              <div className="mt-3.5 divide-y divide-border/40 overflow-hidden rounded-lg border border-border/50">
                {singleSource ? sourceRows.map(renderSourceRow) : activeRows.map(renderSourceRow)}
                {!singleSource && idleRows.length > 0 && (
                  <>
                    <div className="flex h-[26px] items-center gap-2 bg-accent/20 px-2 text-[10.5px] text-muted-foreground">
                      <span>
                        {activeRows.length === 0
                          ? `全部 ${sourceRows.length} 个来源空闲`
                          : `其余 ${idleRows.length} 个来源空闲`}
                      </span>
                      <button
                        type="button"
                        onClick={() => setShowAllSources((v) => !v)}
                        className="ml-auto rounded px-1.5 py-0.5 text-[10.5px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
                      >
                        {showAllSources ? "收起" : "显示全部"}
                      </button>
                    </div>
                    {showAllSources && idleRows.map(renderSourceRow)}
                  </>
                )}
              </div>

              {/* 辅助指标：一条四列数据带，比 2×2 大格更紧凑 */}
              <div className="mt-3 grid grid-cols-4 divide-x divide-border/50 overflow-hidden rounded-lg border border-border/50">
                <StatCell
                  label="解码速度"
                  value={fmtSpeed(displayRate.decodeTokensPerSec)}
                  unit="tok/s"
                />
                <StatCell
                  label="并发"
                  value={
                    showEstimated && displayRate.estimatedConcurrency != null
                      ? `~${displayRate.estimatedConcurrency.toFixed(2)}×`
                      : `${displayRate.concurrency.toFixed(2)}×`
                  }
                  sub={`忙碌 ${activeSecs.toFixed(1)}s`}
                />
                <StatCell
                  label="输出"
                  value={
                    showEstimated
                      ? `~${fmtTokens(displayRate.outputTokens + displayRate.estimatedInFlightOutput)}`
                      : fmtTokens(displayRate.outputTokens)
                  }
                  unit="tokens"
                />
                <StatCell
                  label="输入"
                  value={fmtTokens(displayRate.inputTokens)}
                  sub={`缓存 ${fmtTokens(displayRate.cacheReadTokens)}`}
                />
              </div>

              {/* 采样窗口与在途估算开关（与刷新周期解耦） */}
              {(onRateWindowModeChange || onIncludeInFlightEstChange) && (
                <div className="mt-3 flex items-center justify-between gap-2 border-t border-border/50 pt-2.5">
                  {onRateWindowModeChange && (
                    <Segmented
                      size="sm"
                      value={rateWindowMode}
                      options={WINDOW_MODE_OPTIONS}
                      onChange={onRateWindowModeChange}
                    />
                  )}
                  {onIncludeInFlightEstChange && (
                    <button
                      type="button"
                      role="switch"
                      aria-checked={includeInFlightEst}
                      onClick={() => onIncludeInFlightEstChange(!includeInFlightEst)}
                      className={cn(
                        "inline-flex h-6 items-center gap-1.5 rounded-full border px-2 text-[10.5px] leading-none transition-colors",
                        includeInFlightEst
                          ? "border-[var(--cds-clay)]/50 bg-[var(--cds-clay)]/12 font-medium text-foreground"
                          : "border-border/60 bg-transparent text-muted-foreground hover:text-foreground",
                      )}
                    >
                      <span
                        className={cn(
                          "size-[5px] rounded-full",
                          includeInFlightEst ? "bg-[var(--cds-clay)]" : "bg-muted-foreground/40",
                        )}
                      />
                      含在途估算
                    </button>
                  )}
                </div>
              )}

              {/* 采样信息与心跳节奏（与面板定时刷新解耦） */}
              <div className="mt-2.5 flex items-baseline justify-between gap-2 border-t border-border/50 pt-2 text-[10px] text-muted-foreground/80">
                <span className="truncate">
                  采样 {fmtTimestamp(displayRate.sampledAt)} · 每 {rateIntervalSec} 秒刷新
                  {rateIntervalSec !== 2 ? "（空闲）" : ""}
                </span>
                <span className="shrink-0 whitespace-nowrap tabular-nums">
                  窗口 {effectiveWindowSec}s
                </span>
              </div>

              <p className="mt-1.5 text-[10px] leading-relaxed text-muted-foreground/80">
                分项 = 输出 ÷ 忙碌并集；输入不计入。
                {dataScope === "benchmark"
                  ? " 仅 benchmark 调用。"
                  : dataScope === "native"
                    ? " 仅原生调用。"
                    : ""}
                {hasHermes ? " Hermes 小时桶归档。" : ""}
                {hasAgTiming ? " Antigravity 首 token 含思考。" : ""}
                {showEstimated ? " 带 ~ 为在途估算。" : ""}
              </p>
            </>
          ) : (
            <p className="mt-2.5 text-[10px] leading-relaxed text-muted-foreground">
              等待第一份快照。
            </p>
          )}
        </div>
      }
    >
      <div
        role="status"
        aria-label={
          generatingOnly
            ? `实时 Token 速度 生成中（${inFlightRequests} 个请求进行中）`
            : `实时 Token 速度 ${displayRate ? `${value} tok/s` : "未知"}`
        }
        className={cn(
          "relative flex h-7 select-none items-center gap-1 rounded-full px-2.5",
          "bg-[var(--cds-segmented-track)] transition-colors",
        )}
      >
        {generatingOnly ? (
          <span className="inline-flex items-center gap-1.5 px-0.5 text-[11px] leading-none font-medium text-foreground">
            <span className="size-[5px] animate-pulse rounded-full bg-[var(--cds-clay)]" />
            <span>生成中</span>
            <span className="tabular-nums text-[10px] text-muted-foreground">
              {inFlightRequests}
            </span>
          </span>
        ) : (
          <>
            <span
              className={cn(
                "inline-block min-w-[5ch] text-right text-[12px] leading-none font-medium tabular-nums",
                active ? "text-foreground" : "text-muted-foreground",
              )}
            >
              {value}
            </span>
            <span className="text-[10px] leading-none text-muted-foreground">tok/s</span>
          </>
        )}
      </div>
    </Hint>
  );
}

/** 速率：纯数字 + 1 位小数（4 位整数 + 小数点 + 1 位，正好 5 个数字位；不带千分位逗号） */
const fmtSpeed = (n: number) => n.toFixed(1);

function fmtElapsedSec(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return rem > 0 ? `${m}m${rem}s` : `${m}m`;
}

function StatCell({
  label,
  value,
  unit,
  sub,
}: {
  label: string;
  value: string;
  unit?: string;
  sub?: string;
}) {
  return (
    <div className="min-w-0 px-1.5 py-2">
      <div className="text-[10.5px] leading-none text-muted-foreground">{label}</div>
      <div className="mt-1.5 flex items-baseline gap-1 whitespace-nowrap">
        <span className="text-[12.5px] leading-none font-medium tabular-nums text-popover-foreground">
          {value}
        </span>
        {unit && <span className="text-[10px] leading-none text-muted-foreground">{unit}</span>}
      </div>
      {sub && (
        <div className="mt-1 truncate text-[10px] leading-none text-muted-foreground">{sub}</div>
      )}
    </div>
  );
}
