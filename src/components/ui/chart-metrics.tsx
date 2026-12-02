import type { ReactNode } from "react";
import { cn } from "@/lib/utils";

/**
 * 总览图表统一顶部摘要项（活跃时段 / 用量趋势 / 模型与供应商趋势共用）。
 * 放在绘图区正上方左对齐，把总量、峰值、环比从底栏解放出来，让底栏只留纯净图例。
 */
export function ChartMetric({
  label,
  value,
  hint,
  valueClassName,
}: {
  label: string;
  value: ReactNode;
  hint?: ReactNode;
  valueClassName?: string;
}) {
  return (
    <span className="inline-flex items-baseline gap-1.5 whitespace-nowrap">
      <span className="text-[10.5px] tracking-[0.03em] text-muted-foreground">{label}</span>
      <span className={cn("text-[12.5px] font-semibold tabular-nums text-foreground", valueClassName)}>
        {value}
      </span>
      {hint != null && <span className="text-[10.5px] text-muted-foreground">{hint}</span>}
    </span>
  );
}

export function ChartMetricsStrip({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return (
    <div className={cn("flex flex-wrap items-baseline gap-x-5 gap-y-1.5 px-1 pb-2", className)}>
      {children}
    </div>
  );
}
