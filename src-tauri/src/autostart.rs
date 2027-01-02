//! Windows 开机自启动管理（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。
//!
//! 设计约束：
//! - 注册表是唯一真源：同时读取 `Run` 与 `Explorer\StartupApproved\Run`，
//!   精确识别用户在 Windows 任务管理器 / 系统设置里手动「禁用」的状态；
//! - 开启时写入带双引号的 exe 路径（防路径空格截断）并清除旧的 `StartupApproved\Run` 禁用标记；
//! - 关闭时同时删除 `Run` 与 `StartupApproved\Run` 对应键值，不留残留；
//! - `tauri dev` 调试版（`debug_assertions`）禁止修改注册表，避免把 `target\debug` 写进开机启动；
//! - 正式版启动时若检测到已开启自启但 exe 路径已搬迁，自动同步最新路径并保留静默参数。

use serde::Serialize;
use std::path::{Path, PathBuf};

/// 注册表值名称（与 tauri.conf.json 的 productName 保持一致）
pub const VALUE_NAME: &str = "Agents Dashboard";
/// 静默自启动到托盘的命令行参数
pub const AUTOSTART_ARG: &str = "--autostart";

#[cfg(windows)]
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const APPROVED_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// 返回给前端的开机自启动实时状态（从系统注册表直接推导，不以 ui-prefs.json 为准）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutostartStatus {
    /// 当前操作系统是否支持开机自启动管理
    pub supported: bool,
    /// 当前是否为开发调试版（tauri dev）；开发态只读展示，禁止改写注册表
    pub dev_mode: bool,
    /// 自启动当前是否真正生效（Run 项存在且未被任务管理器禁用）
    pub enabled: bool,
    /// Run 项存在，但已在 Windows 任务管理器或系统设置中被禁用
    pub disabled_by_system: bool,
    /// 启动时是否带 `--autostart` 静默收进系统托盘
    pub silent: bool,
    /// 已登记在注册表中的 exe 路径（未登记时为 None）
    pub registered_path: Option<String>,
}

/// 当前进程是否由开机静默自启动参数唤起。
pub fn launched_with_autostart_arg() -> bool {
    std::env::args().any(|a| a == AUTOSTART_ARG)
}

pub fn is_dev_mode() -> bool {
    cfg!(debug_assertions)
}

/// 剥离 Windows 扩展长度路径前缀 `\\?\`（保留 `\\?\UNC\`），避免任务管理器图标/路径解析异常。
pub fn clean_exe_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        if !stripped.to_ascii_uppercase().starts_with("UNC\\") {
            return PathBuf::from(stripped);
        }
    }
    path.to_path_buf()
}

/// 组装写入 `HKCU\...\Run` 的命令行：exe 路径始终加双引号以兼容含空格目录。
pub fn format_run_command(exe_path: &Path, silent: bool) -> String {
    let clean = clean_exe_path(exe_path);
    let exe = clean.to_string_lossy();
    if silent {
        format!("\"{exe}\" {AUTOSTART_ARG}")
    } else {
        format!("\"{exe}\"")
    }
}

/// 解析 `HKCU\...\Run` 中的命令行字符串，提取 `(exe_path, has_silent_arg)`。
/// 兼容带双引号与不带双引号两种格式。
pub fn parse_run_command(raw: &str) -> Option<(String, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (exe, rest) = if let Some(after_open) = trimmed.strip_prefix('"') {
        let end = after_open.find('"')?;
        let exe = after_open[..end].trim();
        let rest = &after_open[end + 1..];
        (exe, rest)
    } else {
        match trimmed.find(char::is_whitespace) {
            Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
            None => (trimmed, ""),
        }
    };
    if exe.is_empty() {
        return None;
    }
    let silent = rest
        .split_whitespace()
        .any(|arg| arg.eq_ignore_ascii_case(AUTOSTART_ARG));
    Some((exe.to_string(), silent))
}

/// 判断两个 Windows 可执行文件路径是否指向同一位置（忽略大小写、斜杠方向与 `\\?\` 前缀）。
pub fn paths_equivalent(a: &str, b: &Path) -> bool {
    let norm = |s: &str| -> String {
        let cleaned = clean_exe_path(Path::new(s.trim()));
        cleaned
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase()
    };
    norm(a) == norm(&b.to_string_lossy())
}

/// 解析 `StartupApproved\Run` 的二进制标记：
/// Windows 任务管理器禁用某启动项时，不会删 `Run` 键，而是写入 12 字节二进制值，
/// 首字节为奇数（常见 `0x03` / `0x07`）表示禁用，偶数（常见 `0x02` / `0x06`）或无此项表示启用。
pub fn is_startup_approved_disabled(bytes: Option<&[u8]>) -> bool {
    match bytes {
        Some(data) if !data.is_empty() => (data[0] & 0x01) == 1,
        _ => false,
    }
}

/// 纯函数综合 `Run` 与 `StartupApproved\Run` 的读取结果，推导完整前端状态。
pub fn resolve_status(
    run_value: Option<&str>,
    approved_bytes: Option<&[u8]>,
    default_silent: bool,
    supported: bool,
    dev_mode: bool,
) -> AutostartStatus {
    if !supported {
        return AutostartStatus {
            supported: false,
            dev_mode,
            enabled: false,
            disabled_by_system: false,
            silent: default_silent,
            registered_path: None,
        };
    }
    match run_value.and_then(parse_run_command) {
        Some((exe_path, cmd_silent)) => {
            let disabled_by_system = is_startup_approved_disabled(approved_bytes);
            AutostartStatus {
                supported: true,
                dev_mode,
                enabled: !disabled_by_system,
                disabled_by_system,
                silent: cmd_silent,
                registered_path: Some(exe_path),
            }
        }
        None => AutostartStatus {
            supported: true,
            dev_mode,
            enabled: false,
            disabled_by_system: false,
            silent: default_silent,
            registered_path: None,
        },
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::io::ErrorKind;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};
    use winreg::RegKey;

    fn read_run_value(run_subkey: &str) -> Result<Option<String>, String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key = match hkcu.open_subkey_with_flags(run_subkey, KEY_READ) {
            Ok(k) => k,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("读取开机启动注册表失败：{e}")),
        };
        match key.get_value::<String, _>(VALUE_NAME) {
            Ok(val) => Ok(Some(val)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("读取开机启动项失败：{e}")),
        }
    }

    fn read_approved_bytes(approved_subkey: &str) -> Result<Option<Vec<u8>>, String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key = match hkcu.open_subkey_with_flags(approved_subkey, KEY_READ) {
            Ok(k) => k,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("读取任务管理器启动状态失败：{e}")),
        };
        match key.get_raw_value(VALUE_NAME) {
            Ok(val) => Ok(Some(val.bytes)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("读取任务管理器启动标记失败：{e}")),
        }
    }

    fn delete_value_if_exists(subkey: &str) -> Result<(), String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key = match hkcu.open_subkey_with_flags(subkey, KEY_SET_VALUE) {
            Ok(k) => k,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("打开注册表键失败（{subkey}）：{e}")),
        };
        match key.delete_value(VALUE_NAME) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删除开机启动项失败（{subkey}）：{e}")),
        }
    }

    pub(super) fn get_status_in(
        run_subkey: &str,
        approved_subkey: &str,
        default_silent: bool,
        dev_mode: bool,
    ) -> Result<AutostartStatus, String> {
        let run_value = read_run_value(run_subkey)?;
        let approved = read_approved_bytes(approved_subkey)?;
        Ok(resolve_status(
            run_value.as_deref(),
            approved.as_deref(),
            default_silent,
            true,
            dev_mode,
        ))
    }

    pub(super) fn set_enabled_in(
        run_subkey: &str,
        approved_subkey: &str,
        enabled: bool,
        silent: bool,
        exe_path: &Path,
        dev_mode: bool,
    ) -> Result<AutostartStatus, String> {
        if dev_mode {
            return Err(
                "开发调试模式（tauri dev）下禁止修改开机自启动注册表，请使用正式构建版本。".into(),
            );
        }
        if enabled {
            let hkcu = RegKey::predef(HKEY_CURRENT_USER);
            let (run_key, _) = hkcu
                .create_subkey(run_subkey)
                .map_err(|e| format!("打开开机启动注册表失败：{e}"))?;
            let cmd = format_run_command(exe_path, silent);
            run_key
                .set_value(VALUE_NAME, &cmd)
                .map_err(|e| format!("写入开机启动项失败：{e}"))?;
            // 清除之前可能在任务管理器里写下的禁用标记，让任务管理器立即恢复为「已启用」
            delete_value_if_exists(approved_subkey)?;
        } else {
            // 关闭时同时清理 Run 与 StartupApproved\Run，不留残留项
            delete_value_if_exists(run_subkey)?;
            delete_value_if_exists(approved_subkey)?;
        }
        get_status_in(run_subkey, approved_subkey, silent, dev_mode)
    }

    pub(super) fn sync_path_if_enabled_in(
        run_subkey: &str,
        approved_subkey: &str,
        current_exe: &Path,
    ) -> bool {
        let Ok(Some(raw)) = read_run_value(run_subkey) else {
            return false;
        };
        let Some((registered_exe, cmd_silent)) = parse_run_command(&raw) else {
            return false;
        };
        // 若用户在任务管理器里禁用了启动项，不动它的登记记录
        if is_startup_approved_disabled(read_approved_bytes(approved_subkey).ok().flatten().as_deref()) {
            return false;
        }
        let clean_cur = clean_exe_path(current_exe);
        if paths_equivalent(&registered_exe, &clean_cur) {
            return false;
        }
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok((run_key, _)) = hkcu.create_subkey(run_subkey) {
            let updated = format_run_command(&clean_cur, cmd_silent);
            return run_key.set_value(VALUE_NAME, &updated).is_ok();
        }
        false
    }
}

/// 读取当前开机自启动状态（以注册表为准；未登记时 `silent` 回退到 `default_silent`）。
pub fn get_status(default_silent: bool) -> Result<AutostartStatus, String> {
    #[cfg(windows)]
    {
        platform::get_status_in(RUN_SUBKEY, APPROVED_SUBKEY, default_silent, is_dev_mode())
    }
    #[cfg(not(windows))]
    {
        Ok(resolve_status(None, None, default_silent, false, is_dev_mode()))
    }
}

/// 开启或关闭开机自启动，返回操作后的最新注册表状态。
pub fn set_enabled(enabled: bool, silent: bool) -> Result<AutostartStatus, String> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
        platform::set_enabled_in(
            RUN_SUBKEY,
            APPROVED_SUBKEY,
            enabled,
            silent,
            &exe,
            is_dev_mode(),
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (enabled, silent);
        Err("当前操作系统暂不支持开机自启动管理。".into())
    }
}

/// 正式版启动时核对已开启的自启动路径：若程序被移动或重装到新目录，自动刷新路径并保留静默参数。
pub fn sync_registered_path_on_startup() {
    #[cfg(windows)]
    {
        if is_dev_mode() {
            return;
        }
        if let Ok(exe) = std::env::current_exe() {
            let _ = platform::sync_path_if_enabled_in(RUN_SUBKEY, APPROVED_SUBKEY, &exe);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_parses_quoted_paths_with_spaces_and_flags() {
        let exe = Path::new(
            r"C:\Users\Administrator\Desktop\AI workspace\Develope\agents-dashboard\src-tauri\target\release\agents-dashboard.exe",
        );
        let cmd_silent = format_run_command(exe, true);
        assert_eq!(
            cmd_silent,
            format!("\"{}\" --autostart", exe.to_string_lossy())
        );
        assert_eq!(
            parse_run_command(&cmd_silent),
            Some((exe.to_string_lossy().into_owned(), true))
        );

        let cmd_normal = format_run_command(exe, false);
        assert_eq!(cmd_normal, format!("\"{}\"", exe.to_string_lossy()));
        assert_eq!(
            parse_run_command(&cmd_normal),
            Some((exe.to_string_lossy().into_owned(), false))
        );

        // 兼容无引号命令行与大小写参数
        assert_eq!(
            parse_run_command(r"C:\Tools\agents-dashboard.exe --AUTOSTART"),
            Some((r"C:\Tools\agents-dashboard.exe".into(), true))
        );
        assert_eq!(parse_run_command("   "), None);
    }

    #[test]
    fn strips_verbatim_prefix_and_compares_paths_case_insensitively() {
        let verbatim = Path::new(r"\\?\C:\Users\Admin\Agents Dashboard\agents-dashboard.exe");
        assert_eq!(
            clean_exe_path(verbatim),
            PathBuf::from(r"C:\Users\Admin\Agents Dashboard\agents-dashboard.exe")
        );
        assert!(paths_equivalent(
            r"c:/users/admin/agents dashboard/agents-dashboard.exe",
            verbatim
        ));
        // UNC 扩展路径不得误剥离
        let unc = Path::new(r"\\?\UNC\server\share\agents-dashboard.exe");
        assert_eq!(clean_exe_path(unc), unc);
    }

    #[test]
    fn detects_task_manager_startup_approved_flags() {
        assert!(!is_startup_approved_disabled(None));
        assert!(!is_startup_approved_disabled(Some(&[])));
        assert!(!is_startup_approved_disabled(Some(&[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])));
        assert!(!is_startup_approved_disabled(Some(&[0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])));
        assert!(is_startup_approved_disabled(Some(&[0x03, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8])));
        assert!(is_startup_approved_disabled(Some(&[0x07, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])));
    }

    #[test]
    fn resolves_status_across_unregistered_enabled_and_system_disabled() {
        let unreg = resolve_status(None, None, true, true, false);
        assert!(!unreg.enabled && !unreg.disabled_by_system && unreg.silent);
        assert_eq!(unreg.registered_path, None);

        let raw = r#""C:\App\agents-dashboard.exe" --autostart"#;
        let enabled = resolve_status(Some(raw), None, false, true, false);
        assert!(enabled.enabled && !enabled.disabled_by_system && enabled.silent);
        assert_eq!(
            enabled.registered_path.as_deref(),
            Some(r"C:\App\agents-dashboard.exe")
        );

        let disabled_blob = [0x03u8, 0, 0, 0, 0x10, 0x20, 0, 0, 0, 0, 0, 0];
        let sys_disabled = resolve_status(Some(raw), Some(&disabled_blob), false, true, false);
        assert!(!sys_disabled.enabled);
        assert!(sys_disabled.disabled_by_system);
        assert!(sys_disabled.silent);
    }

    #[cfg(windows)]
    #[test]
    fn windows_registry_roundtrip_handles_task_manager_disable_and_path_sync() {
        use std::time::{SystemTime, UNIX_EPOCH};
        use winreg::enums::{HKEY_CURRENT_USER, REG_BINARY};
        use winreg::{RegKey, RegValue};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = format!(
            r"Software\AgentsDashboardAutostartTest\t-{}-{nonce}",
            std::process::id()
        );
        let run_subkey = format!(r"{root}\Run");
        let approved_subkey = format!(r"{root}\StartupApproved\Run");
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);

        struct Cleanup<'a>(&'a str);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(self.0);
            }
        }
        let _guard = Cleanup(&root);

        let exe_v1 = Path::new(r"C:\Users\Test\AI workspace\agents-dashboard.exe");
        let exe_v2 = Path::new(r"C:\Users\Test\AppData\Local\Agents Dashboard\agents-dashboard.exe");

        // 1. 初始未注册
        let s0 = platform::get_status_in(&run_subkey, &approved_subkey, true, false).unwrap();
        assert!(!s0.enabled && !s0.disabled_by_system && s0.silent && s0.registered_path.is_none());

        // 2. 开发态禁止写入
        let dev_err =
            platform::set_enabled_in(&run_subkey, &approved_subkey, true, true, exe_v1, true);
        assert!(dev_err.is_err());

        // 3. 开启静默自启
        let s1 =
            platform::set_enabled_in(&run_subkey, &approved_subkey, true, true, exe_v1, false)
                .unwrap();
        assert!(s1.enabled && !s1.disabled_by_system && s1.silent);
        assert_eq!(
            s1.registered_path.as_deref(),
            Some(exe_v1.to_string_lossy().as_ref())
        );

        // 4. 模拟用户在 Windows 任务管理器里点「禁用」：Run 保留，StartupApproved 写 0x03
        let (approved_key, _) = hkcu.create_subkey(&approved_subkey).unwrap();
        approved_key
            .set_raw_value(
                VALUE_NAME,
                &RegValue {
                    bytes: vec![0x03, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8],
                    vtype: REG_BINARY,
                },
            )
            .unwrap();
        let s2 = platform::get_status_in(&run_subkey, &approved_subkey, false, false).unwrap();
        assert!(!s2.enabled && s2.disabled_by_system && s2.silent);

        // 被任务管理器禁用期间，路径同步不得擅自篡改
        assert!(!platform::sync_path_if_enabled_in(
            &run_subkey,
            &approved_subkey,
            exe_v2
        ));

        // 5. 应用内重新开启（切换为非静默）：应自动清除 StartupApproved 禁用标记并立即生效
        let s3 =
            platform::set_enabled_in(&run_subkey, &approved_subkey, true, false, exe_v1, false)
                .unwrap();
        assert!(s3.enabled && !s3.disabled_by_system && !s3.silent);

        // 6. 路径搬迁自愈：保持原有 silent=false，刷新为 exe_v2
        assert!(platform::sync_path_if_enabled_in(
            &run_subkey,
            &approved_subkey,
            exe_v2
        ));
        let s4 = platform::get_status_in(&run_subkey, &approved_subkey, true, false).unwrap();
        assert!(s4.enabled && !s4.silent);
        assert_eq!(
            s4.registered_path.as_deref(),
            Some(exe_v2.to_string_lossy().as_ref())
        );
        // 再次同步为幂等无操作
        assert!(!platform::sync_path_if_enabled_in(
            &run_subkey,
            &approved_subkey,
            exe_v2
        ));

        // 7. 应用内关闭：Run 与 StartupApproved 均清理干净
        let s5 =
            platform::set_enabled_in(&run_subkey, &approved_subkey, false, true, exe_v2, false)
                .unwrap();
        assert!(!s5.enabled && !s5.disabled_by_system && s5.registered_path.is_none());
    }
}
