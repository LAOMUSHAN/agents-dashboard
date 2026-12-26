import { cn } from "@/lib/utils";

/** AI Bench 隔离评测调用的中性小标签，不占用任何数据源身份色。 */
export function BenchmarkTag({ className }: { className?: string }) {
  return (
    <span
      title="Benchmark 隔离评测调用"
      className={cn(
        "inline-flex shrink-0 items-center rounded-full bg-accent px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground",
        className,
      )}
    >
      bench
    </span>
  );
}
