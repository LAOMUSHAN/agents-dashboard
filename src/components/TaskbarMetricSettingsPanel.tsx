import { Gauge } from "lucide-react";
import { cn } from "@/lib/utils";
import { Hint, HintText } from "./ui/hint";
import { Panel } from "./ui/panel";

/**
 * 设置 → 任务栏输出。
 * 开启后把实时 Token 速度与当前并发对话线程数原子写入配置目录 live-state.json，供 Smooth 任务栏读取；
 * 非前台（最小化 / 隐藏 / 收在托盘）由后端轻量任务每 2 秒独立刷新，前台随界面心跳顺带写出。偏好落盘 ui-prefs.json。
 */
export function TaskbarMetricSettingsPanel({
  enabled,
  onChange,
}: {
  enabled: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <Panel title="任务栏输出" sub="实时 Token 速度与并发快照">
      <div className="flex items-center justify-between gap-4 rounded-lg border border-border/55 bg-background/65 px-3 py-2.5">
        <div className="flex min-w-0 items-start gap-2.5">
          <span className="mt-0.5 inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-accent/70 text-muted-foreground">
            <Gauge size={13} />
          </span>
          <div className="min-w-0">
            <div className="flex items-center gap-1.5 text-[12px] font-medium text-foreground">
              <span>向任务栏输出实时速度</span>
              <Hint
                className="w-[320px]"
                content={
                  <HintText title="任务栏实时快照字段说明">
                    rate 为实时 Token 速度（tok/s，与顶栏实时速度同口径，仅统计原生对话模型，不含 Bench
                    评测与外部调用）。concurrency 为当前并发活动的对话线程数（正在生成、执行工具或处于权威运行态的主对话
                    + 子智能体，按会话去重），不是「平均并发 ×」窗口倍率：新开始约 1～2 个刷新周期内计入；界面
                    25 秒宽限期在此处缩短为 4 秒桥接短工具间隙，结束后更跟手（因此刚结束的几秒内可能比界面「运行中」数字先回落）。
                    最小化/隐藏/收在托盘时由后端每 2 秒独立刷新，不依赖前端定时器。关闭开关立即停止写出，Smooth 10 秒后显示占位。
                  </HintText>
                }
              >
                <span className="inline-flex size-3.5 items-center justify-center rounded-full border border-border/70 text-[9px] leading-none text-muted-foreground">
                  ?
                </span>
              </Hint>
            </div>
            <div className="mt-1 text-[11px] leading-relaxed text-muted-foreground">
              输出实时 Token 速度与当前并发对话线程数（主+子，4 秒短间隙桥接、非平均倍率）供 Smooth 读取；最小化、隐藏或收在托盘时后端仍按约 2 秒独立更新。
            </div>
          </div>
        </div>
        <button
          type="button"
          role="switch"
          aria-checked={enabled}
          aria-label="向任务栏输出实时速度"
          onClick={() => onChange(!enabled)}
          className={cn(
            "relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors",
            enabled
              ? "border-[var(--cds-clay)]/55 bg-[var(--cds-clay)]/25"
              : "border-border/70 bg-accent/50",
          )}
        >
          <span
            className={cn(
              "block size-3.5 rounded-full shadow-sm transition-transform",
              enabled ? "translate-x-[17px] bg-foreground" : "translate-x-[2px] bg-muted-foreground/70",
            )}
          />
        </button>
      </div>
    </Panel>
  );
}
