import { AlertTriangle, PanelBottomClose, Power } from "lucide-react";
import type { AutostartStatus } from "../../shared/types";
import { cn } from "@/lib/utils";
import { Hint, HintText } from "./ui/hint";
import { Panel } from "./ui/panel";

/**
 * 设置 → 开机自启动。
 * 以 Windows 当前用户注册表（HKCU\...\Run 与 StartupApproved\Run）为唯一真源，
 * 与任务管理器「启动应用」双向同步；静默收进托盘偏好额外落盘 ui-prefs.json。
 */
export function StartupSettingsPanel({
  status,
  silent,
  loading,
  busy,
  error,
  onToggleEnabled,
  onToggleSilent,
}: {
  status: AutostartStatus | null;
  silent: boolean;
  loading: boolean;
  busy: boolean;
  error: string | null;
  onToggleEnabled: (next: boolean) => void;
  onToggleSilent: (next: boolean) => void;
}) {
  const supported = status?.supported ?? true;
  const devMode = status?.devMode ?? false;
  const enabled = status?.enabled ?? false;
  const disabledBySystem = status?.disabledBySystem ?? false;
  const controlsDisabled = loading || busy || !supported || devMode;

  return (
    <Panel title="开机自启动" sub="登录 Windows 时自动运行（与任务管理器启动应用同步）">
      <div className="space-y-2">
        <div className="flex items-center justify-between gap-4 rounded-lg border border-border/55 bg-background/65 px-3 py-2.5">
          <div className="flex min-w-0 items-start gap-2.5">
            <span className="mt-0.5 inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-accent/70 text-muted-foreground">
              <Power size={13} />
            </span>
            <div className="min-w-0">
              <div className="flex items-center gap-1.5 text-[12px] font-medium text-foreground">
                <span>开机自动启动</span>
                <Hint
                  className="w-[320px]"
                  content={
                    <HintText title="开机自启动机制">
                      写入当前用户注册表 HKCU\Software\Microsoft\Windows\CurrentVersion\Run（无需管理员权限），
                      会自动出现在 Windows「任务管理器 → 启动应用」与「设置 → 应用 → 启动」中。
                      在此处关闭会同步清理注册表项，不留残留；若你在任务管理器里手动点「禁用」，此处会显示禁用提示，重新开启即可恢复生效。
                    </HintText>
                  }
                >
                  <span className="inline-flex size-3.5 items-center justify-center rounded-full border border-border/70 text-[9px] leading-none text-muted-foreground">
                    ?
                  </span>
                </Hint>
              </div>
              <div className="mt-1 text-[11px] leading-relaxed text-muted-foreground">
                登录系统后自动启动 Agents Dashboard，并同步显示在 Windows 任务管理器「启动应用」中。
              </div>
              {disabledBySystem && (
                <div className="mt-1.5 inline-flex items-center gap-1.5 rounded-md border border-amber-500/35 bg-amber-500/10 px-2 py-1 text-[11px] text-amber-600 dark:text-amber-400">
                  <AlertTriangle size={12} className="shrink-0" />
                  <span>已在 Windows 任务管理器中禁用，重新打开此开关可恢复生效。</span>
                </div>
              )}
              {devMode && (
                <div className="mt-1.5 text-[11px] text-muted-foreground/85">
                  当前为开发调试模式（tauri dev），禁止改写开机启动注册表；请使用正式构建版本设置。
                </div>
              )}
              {status && !supported && (
                <div className="mt-1.5 text-[11px] text-muted-foreground/85">
                  当前操作系统暂不支持开机自启动管理。
                </div>
              )}
              {error && (
                <div className="mt-1.5 text-[11px] text-destructive">
                  {error}
                </div>
              )}
            </div>
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={enabled}
            aria-label="开机自动启动"
            disabled={controlsDisabled}
            onClick={() => onToggleEnabled(!enabled)}
            className={cn(
              "relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors",
              controlsDisabled && "cursor-not-allowed opacity-50",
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

        <div
          className={cn(
            "flex items-center justify-between gap-4 rounded-lg border border-border/55 bg-background/65 px-3 py-2.5 transition-opacity",
            !enabled && "opacity-75",
          )}
        >
          <div className="flex min-w-0 items-start gap-2.5">
            <span className="mt-0.5 inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-accent/70 text-muted-foreground">
              <PanelBottomClose size={13} />
            </span>
            <div className="min-w-0">
              <div className="flex items-center gap-1.5 text-[12px] font-medium text-foreground">
                <span>自启动时静默收进系统托盘</span>
                <Hint
                  className="w-[320px]"
                  content={
                    <HintText title="静默自启动（--autostart）">
                      开启后开机自启动不弹出主窗口、不抢占焦点，同时保持前端休眠不扫全量索引；若已开启「任务栏输出」，后端会立即按约 2 秒间隔为 Smooth 推送实时速度。点击系统托盘图标即可按记忆位置恢复主窗口。关闭后开机将直接弹出主窗口。
                    </HintText>
                  }
                >
                  <span className="inline-flex size-3.5 items-center justify-center rounded-full border border-border/70 text-[9px] leading-none text-muted-foreground">
                    ?
                  </span>
                </Hint>
              </div>
              <div className="mt-1 text-[11px] leading-relaxed text-muted-foreground">
                开机启动时不弹出主窗口，直接驻留系统托盘并在后台向 Smooth 推送实时速度；点击托盘图标可恢复窗口。
              </div>
            </div>
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={silent}
            aria-label="自启动时静默收进系统托盘"
            disabled={controlsDisabled}
            onClick={() => onToggleSilent(!silent)}
            className={cn(
              "relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors",
              controlsDisabled && "cursor-not-allowed opacity-50",
              silent
                ? "border-[var(--cds-clay)]/55 bg-[var(--cds-clay)]/25"
                : "border-border/70 bg-accent/50",
            )}
          >
            <span
              className={cn(
                "block size-3.5 rounded-full shadow-sm transition-transform",
                silent ? "translate-x-[17px] bg-foreground" : "translate-x-[2px] bg-muted-foreground/70",
              )}
            />
          </button>
        </div>
      </div>
    </Panel>
  );
}
