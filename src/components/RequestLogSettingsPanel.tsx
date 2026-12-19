import { Clock } from "lucide-react";
import { cn } from "@/lib/utils";
import { Hint, HintText } from "./ui/hint";
import { Panel } from "./ui/panel";

/**
 * 设置 → 请求日志显示选项。
 * 「在请求日志中显示时间」关闭时隐藏时间列，为「流速」列腾出宽度；偏好落盘 ui-prefs.json。
 */
export function RequestLogSettingsPanel({
  showTime,
  onChange,
}: {
  showTime: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <Panel title="请求日志" sub="界面显示选项">
      <div className="flex items-center justify-between gap-4 rounded-lg border border-border/55 bg-background/65 px-3 py-2.5">
        <div className="flex min-w-0 items-start gap-2.5">
          <span className="mt-0.5 inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-accent/70 text-muted-foreground">
            <Clock size={13} />
          </span>
          <div className="min-w-0">
            <div className="flex items-center gap-1.5 text-[12px] font-medium text-foreground">
              <span>在请求日志中显示时间</span>
              <Hint
                className="w-[260px]"
                content={
                  <HintText title="请求日志时间列">
                    关闭后请求日志隐藏「时间」列，为「流速」列腾出空间；打开后恢复显示。偏好写入
                    ui-prefs.json，跨重启保留。
                  </HintText>
                }
              >
                <span className="inline-flex size-3.5 items-center justify-center rounded-full border border-border/70 text-[9px] leading-none text-muted-foreground">
                  ?
                </span>
              </Hint>
            </div>
            <div className="mt-1 text-[11px] leading-relaxed text-muted-foreground">
              关闭后隐藏「时间」列，为「流速」列腾出空间；不影响时间范围筛选与排序。
            </div>
          </div>
        </div>
        <button
          type="button"
          role="switch"
          aria-checked={showTime}
          aria-label="在请求日志中显示时间"
          onClick={() => onChange(!showTime)}
          className={cn(
            "relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors",
            showTime
              ? "border-[var(--cds-clay)]/55 bg-[var(--cds-clay)]/25"
              : "border-border/70 bg-accent/50",
          )}
        >
          <span
            className={cn(
              "block size-3.5 rounded-full shadow-sm transition-transform",
              showTime ? "translate-x-[17px] bg-foreground" : "translate-x-[2px] bg-muted-foreground/70",
            )}
          />
        </button>
      </div>
    </Panel>
  );
}
