import { cn } from "@/lib/utils";

/** AI Bench 隔离评测调用的中性小标签，不占用任何数据源身份色。 */
export function BenchmarkTag({ className }: { className?: string }) {
  return (
    <span
      title="benchmark 调用"
      className={cn(
        "inline-flex shrink-0 items-center rounded-full bg-accent px-1.5 py-px text-[10px] font-medium leading-none text-muted-foreground",
        className,
      )}
    >
      benchmark
    </span>
  );
}
