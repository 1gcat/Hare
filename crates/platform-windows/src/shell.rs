use crate::com_guard::ComGuard;
use crate::utils::get_u16_vec;
use async_trait::async_trait;
use hare_plugin_api::host::{HostApiError, OpenTarget};
use hare_plugin_api::services::shell::{CommandRunMode, InstallerLaunchResult, ShellExecutor};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{debug, warn};
use windows::Win32::Foundation::{ERROR_CANCELLED, GetLastError};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    ILCreateFromPathW, ILFree, SHELLEXECUTEINFOW, SHOpenFolderAndSelectItems, ShellExecuteExW,
    ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

/// 去除 Windows 规范化路径的 `\\?\` 扩展前缀并统一反斜杠，保证 Shell PIDL API 可解析。
/// 参数：`path` - 已解析路径。
/// 返回：适合传给 `ILCreateFromPathW` / `ShellExecuteW` 的路径。
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", unc)
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.to_string()
    } else {
        raw.into_owned()
    };
    PathBuf::from(stripped.replace('/', "\\"))
}

/// 解析用于在资源管理器中定位选中的目标路径。
/// 参数：`path` - 目标文件或目录路径。
/// 返回：目标存在时返回去除 `\\?\` 前缀后的规范路径；路径不存在时返回 `None`。
fn resolve_reveal_target(path: &Path) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    let resolved = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    Some(strip_verbatim_prefix(&resolved))
}

/// 当 `SHOpenFolderAndSelectItems` 无法处理目标（如盘符根目录 `C:\`）时回退为直接打开文件夹。
/// 参数：`target` - 已解析的目标路径；`original_path` - 原始请求路径（用于构造错误上下文）。
/// 返回：打开成功返回 `Ok(())`，失败返回 `HostApiError::ShellOperationFailed`。
fn fallback_open_folder(target: &Path, original_path: &str) -> Result<(), HostApiError> {
    let folder = if target.is_dir() {
        target
    } else {
        target.parent().unwrap_or(target)
    };
    let folder_str = folder.to_string_lossy();
    shell_execute_open(&folder_str).map_err(|e| match e {
        HostApiError::ShellOperationFailed { reason, .. } => HostApiError::ShellOperationFailed {
            target: original_path.to_string(),
            reason,
        },
        other => other,
    })
}

/// 在资源管理器中打开父目录并选中目标文件或子目录。
/// 参数：`target` - 规范化后的存在路径；`original_path` - 原始请求路径（用于错误报告）。
/// 返回：打开/选中成功返回 `Ok(())`，失败返回 `HostApiError::ShellOperationFailed`。
fn reveal_in_explorer(target: &Path, original_path: &str) -> Result<(), HostApiError> {
    const RPC_E_CHANGED_MODE: i32 = -2147417850; // 0x80010106

    struct StaComGuard {
        should_uninit: bool,
    }
    impl Drop for StaComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct PidlGuard(*mut ITEMIDLIST);
    impl Drop for PidlGuard {
        fn drop(&mut self) {
            unsafe {
                ILFree(Some(self.0.cast_const()));
            }
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = if hr.is_ok() {
        true
    } else if hr.0 == RPC_E_CHANGED_MODE {
        false
    } else {
        warn!(
            "CoInitializeEx 初始化 STA 失败 ({:?})，回退直接打开文件夹",
            hr
        );
        return fallback_open_folder(target, original_path);
    };
    let _com_guard = StaComGuard { should_uninit };

    let wide_target = get_u16_vec(target);
    let pidl = unsafe { ILCreateFromPathW(PCWSTR::from_raw(wide_target.as_ptr())) };
    if pidl.is_null() {
        warn!(
            "ILCreateFromPathW 返回空指针，回退直接打开文件夹: {}",
            target.display()
        );
        return fallback_open_folder(target, original_path);
    }
    let _pidl_guard = PidlGuard(pidl);

    if let Err(e) = unsafe { SHOpenFolderAndSelectItems(pidl.cast_const(), None, 0) } {
        warn!(
            "SHOpenFolderAndSelectItems 失败 ({:?})，回退直接打开文件夹: {}",
            e,
            target.display()
        );
        return fallback_open_folder(target, original_path);
    }

    Ok(())
}

/// 使用 `ShellExecuteW` 以系统默认方式打开指定路径。
/// 参数：`path` - 目标文件路径、目录或 URL。
/// 返回：成功返回 `Ok(())`；返回值 `<= 32` 时报告 `ShellExecuteW` 自身的错误码。
fn shell_execute_open(path: &str) -> Result<(), HostApiError> {
    let wide_path = get_u16_vec(path);

    unsafe {
        let result = ShellExecuteW(
            None,
            PCWSTR::from_raw(std::ptr::null()),
            PCWSTR::from_raw(wide_path.as_ptr()),
            PCWSTR::from_raw(std::ptr::null()),
            PCWSTR::from_raw(std::ptr::null()),
            SW_SHOWNORMAL,
        );

        let code = result.0 as isize;
        if code <= 32 {
            Err(HostApiError::ShellOperationFailed {
                target: path.to_string(),
                reason: format!("ShellExecuteW 失败，错误码: {code}"),
            })
        } else {
            Ok(())
        }
    }
}

/// 为 `cmd /D /S /C` 或 `/D /S /K` 包裹外层双引号，使 `/S` 仅剥离外层包装引号并完整保留命令内部引号。
/// 参数：`command` - 去除首尾空白后的用户命令串。
/// 返回：外层包裹了一对双引号的命令参数字符串。
fn wrap_cmd_s_command(command: &str) -> String {
    format!("\"{command}\"")
}

/// 组装传给 `cmd.exe` 的可见控制台参数串（`/D /S /C "..."` 或 `/D /S /K "..."`）。
/// 参数：`command` - 待执行命令；`keep_open` - `true` 使用 `/K` 保留窗口，`false` 使用 `/C` 结束后关闭。
/// 返回：传给 `ShellExecuteW` 的 `lpParameters` 字符串。
fn build_console_cmd_parameters(command: &str, keep_open: bool) -> String {
    let mode_flag = if keep_open { "/K" } else { "/C" };
    let wrapped = wrap_cmd_s_command(command);
    format!("/D /S {mode_flag} {wrapped}")
}

/// 后台静默执行命令：`cmd /D /S /C` + `CREATE_NO_WINDOW | DETACHED_PROCESS`，不弹出控制台窗口。
/// 调用方保证命令非空。
fn run_command_background(command: &str) -> Result<(), HostApiError> {
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    const DETACHED_PROCESS: u32 = 0x00000008;

    let wrapped = wrap_cmd_s_command(command);
    let result = std::process::Command::new("cmd")
        .args(["/D", "/S", "/C"])
        .raw_arg(&wrapped)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn();

    match result {
        Ok(_) => {
            debug!("命令后台启动成功: {}", command);
            Ok(())
        }
        Err(e) => {
            let msg = format!("命令启动失败: {:?}", e);
            warn!("{}", msg);
            Err(HostApiError::ShellOperationFailed {
                target: command.to_string(),
                reason: msg,
            })
        }
    }
}

/// 在可见的控制台窗口中执行命令：经 `ShellExecuteW` 打开 `cmd.exe`（与「运行」对话框同一路径）。
/// 新控制台自行持有标准句柄，不继承宿主进程的标准句柄 —— 宿主若从管道/重定向环境启动，
/// `cmd /K` 会因 stdin 立即 EOF 而在命令结束后立刻退出。命令外层包裹一对双引号配合 `/S` 保留内部引号。
/// keep_open = true 用 `/K`（命令结束后保留窗口），false 用 `/C`（结束后自动关闭）。调用方保证命令非空。
fn run_command_in_console(command: &str, keep_open: bool) -> Result<(), HostApiError> {
    let parameters = build_console_cmd_parameters(command, keep_open);
    let verb = get_u16_vec("open");
    let file = get_u16_vec("cmd.exe");
    let params = get_u16_vec(&parameters);

    unsafe {
        let result = ShellExecuteW(
            None,
            PCWSTR::from_raw(verb.as_ptr()),
            PCWSTR::from_raw(file.as_ptr()),
            PCWSTR::from_raw(params.as_ptr()),
            PCWSTR::from_raw(std::ptr::null()),
            SW_SHOWNORMAL,
        );

        let code = result.0 as isize;
        if code <= 32 {
            let msg = format!("ShellExecuteW 失败，错误码: {code}");
            warn!("{}", msg);
            Err(HostApiError::ShellOperationFailed {
                target: command.to_string(),
                reason: msg,
            })
        } else {
            debug!("命令已在控制台窗口启动: {}", command);
            Ok(())
        }
    }
}

/// Windows 平台 Shell 执行器实现
pub struct WindowsShellExecutor;

impl Default for WindowsShellExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsShellExecutor {
    pub fn new() -> Self {
        Self
    }

    /// 通过 explorer.exe 代理启动文件，模拟用户在资源管理器中双击的效果。
    /// 优势：进程分离，被启动程序不会成为当前进程的子进程；
    ///       同时 explorer 会正确处理各种文件类型（.exe, .lnk, .url, steam:// 协议等）。
    /// 失败时回退到 ShellExecuteW。
    /// 参数：path - 要打开的文件路径。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    fn shell_open_file(path: &str) -> Result<(), HostApiError> {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        const DETACHED_PROCESS: u32 = 0x00000008;

        let result = std::process::Command::new("explorer")
            .arg(path)
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .spawn();

        match result {
            Ok(_) => {
                debug!("已请求 Explorer 启动: {}", path);
                Ok(())
            }
            Err(e) => {
                warn!("Explorer 启动失败: {:?}, 回退到 ShellExecuteW...", e);
                shell_execute_open(path)
            }
        }
    }
}

#[async_trait]
impl ShellExecutor for WindowsShellExecutor {
    /// 使用系统默认方式打开目标。
    /// 对 File 类型：优先通过 explorer.exe 代理启动（模拟双击，进程分离），失败时回退到 ShellExecuteW。
    /// 对 Url/Folder 类型：直接使用 ShellExecuteW。
    async fn shell_open(&self, target: &OpenTarget) -> Result<(), HostApiError> {
        let target = target.clone();
        let target_label = match &target {
            OpenTarget::File(p) | OpenTarget::Url(p) | OpenTarget::Folder(p) => p.clone(),
        };
        tokio::task::spawn_blocking(move || {
            // SAFETY: ShellExecuteW 可能激活 COM Shell 扩展，在当前阻塞线程生命周期内初始化 STA COM。
            let _com_guard = unsafe { ComGuard::init() };
            match &target {
                OpenTarget::File(path) => Self::shell_open_file(path),
                OpenTarget::Url(url) | OpenTarget::Folder(url) => shell_execute_open(url),
            }
        })
        .await
        .map_err(|e| HostApiError::ShellOperationFailed {
            target: target_label,
            reason: format!("shell_open 任务异常终止: {e}"),
        })?
    }

    /// 打开目标文件或目录所在的文件夹，并在资源管理器中选中该条目。
    /// 若定位选中失败（如盘符根目录 `C:\`），回退到直接打开目标文件夹。
    /// 参数：`path` - 要在资源管理器中定位的文件或目录路径。
    /// 返回：成功返回 `Ok(())`，路径不存在或系统调用失败时返回 `HostApiError`。
    async fn shell_open_folder(&self, path: &str) -> Result<(), HostApiError> {
        let original_path = path.to_string();
        let target_for_err = original_path.clone();
        tokio::task::spawn_blocking(move || {
            let Some(target) = resolve_reveal_target(Path::new(&original_path)) else {
                return Err(HostApiError::ShellOperationFailed {
                    target: original_path.clone(),
                    reason: format!("目标路径不存在: {}", original_path),
                });
            };
            reveal_in_explorer(&target, &original_path)
        })
        .await
        .map_err(|e| HostApiError::ShellOperationFailed {
            target: target_for_err,
            reason: format!("打开文件夹任务异常终止: {}", e),
        })?
    }

    /// 以管理员权限启动程序。
    /// 使用 ShellExecuteExW 的 "runas" verb 触发 UAC 提升对话框。
    async fn shell_execute_elevation(&self, path: &str) -> Result<(), HostApiError> {
        let path_owned = path.to_string();
        let target_for_err = path_owned.clone();
        tokio::task::spawn_blocking(move || {
            // SAFETY: ShellExecuteExW 可能调用 COM Shell 扩展，先初始化当前阻塞线程的 STA COM。
            let _com_guard = unsafe { ComGuard::init() };
            let program_path = Path::new(&path_owned);
            let working_directory = program_path.parent().unwrap_or_else(|| Path::new("."));
            let program_path_wide = get_u16_vec(program_path);
            let working_directory_wide = get_u16_vec(working_directory);

            unsafe {
                let lp_verb = get_u16_vec("runas");
                let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
                sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
                sei.lpVerb = PCWSTR::from_raw(lp_verb.as_ptr());
                sei.lpFile = PCWSTR::from_raw(program_path_wide.as_ptr());
                sei.lpDirectory = PCWSTR::from_raw(working_directory_wide.as_ptr());
                sei.nShow = SW_SHOWNORMAL.0;

                if ShellExecuteExW(&mut sei).is_err() {
                    let error = GetLastError();
                    if error == ERROR_CANCELLED {
                        warn!("用户取消了 UAC 提升请求");
                        return Err(HostApiError::ShellOperationFailed {
                            target: path_owned,
                            reason: "用户取消了 UAC 提升请求".to_string(),
                        });
                    } else {
                        return Err(HostApiError::ShellOperationFailed {
                            target: path_owned,
                            reason: format!("管理员启动失败，错误码: {}", error.to_hresult()),
                        });
                    }
                }
            }

            Ok(())
        })
        .await
        .map_err(|e| HostApiError::ShellOperationFailed {
            target: target_for_err,
            reason: format!("管理员提权任务异常终止: {e}"),
        })?
    }

    /// 执行命令字符串。
    /// 按 `mode` 选择呈现方式：`Background` 后台静默（无窗口），`Console` 在可见控制台窗口中执行。
    /// 输入验证：空命令或纯空白命令返回错误。
    async fn shell_execute_command(
        &self,
        command: &str,
        mode: CommandRunMode,
    ) -> Result<(), HostApiError> {
        let trimmed = command.trim().to_string();
        if trimmed.is_empty() {
            return Err(HostApiError::ShellOperationFailed {
                target: String::new(),
                reason: "命令为空".to_string(),
            });
        }
        let target_for_err = trimmed.clone();
        tokio::task::spawn_blocking(move || match mode {
            CommandRunMode::Background => run_command_background(&trimmed),
            CommandRunMode::Console { keep_open } => {
                // SAFETY: run_command_in_console 经 ShellExecuteW 启动 cmd.exe，调用前初始化 STA COM。
                let _com_guard = unsafe { ComGuard::init() };
                run_command_in_console(&trimmed, keep_open)
            }
        })
        .await
        .map_err(|e| HostApiError::ShellOperationFailed {
            target: target_for_err,
            reason: format!("命令执行任务异常终止: {e}"),
        })?
    }

    /// 以非提权方式启动外部安装程序，并等待其写入握手文件或提前取消退出。
    ///
    /// 宿主专用，不向第三方插件暴露。保留非提权 `SetupLdr` 父进程以确保 Inno Setup 的
    /// `runasoriginaluser` 能以普通用户权限重启更新后的主程序。
    /// 参数：`path` - 安装程序路径；`args` - 命令行参数列表；`ready_signal_path` - 握手文件路径。
    /// 返回：写入握手文件返回 `ReadyForHostExit`；用户取消提权（退出码 2/5）返回 `Cancelled`；其他错误返回 `HostApiError`。
    async fn launch_installer(
        &self,
        path: &str,
        args: &[String],
        ready_signal_path: &Path,
    ) -> Result<InstallerLaunchResult, HostApiError> {
        const CREATE_NO_WINDOW: u32 = 0x08000000;

        if let Err(err) = std::fs::remove_file(ready_signal_path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                path = %ready_signal_path.display(),
                error = %err,
                "清理残留安装握手文件失败"
            );
        }

        let mut cmd = tokio::process::Command::new(path);
        cmd.args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .kill_on_drop(false);
        let mut child = cmd
            .spawn()
            .map_err(|err| HostApiError::ShellOperationFailed {
                target: path.to_string(),
                reason: format!("启动安装程序失败: {err}"),
            })?;

        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 跳过首次立即可用的 tick，避免启动瞬间空转一次。
        ticker.tick().await;

        loop {
            tokio::select! {
                wait_result = child.wait() => {
                    if ready_signal_path.exists() {
                        let _ = std::fs::remove_file(ready_signal_path);
                        return Ok(InstallerLaunchResult::ReadyForHostExit);
                    }
                    let status = wait_result.map_err(|err| HostApiError::ShellOperationFailed {
                        target: path.to_string(),
                        reason: format!("等待安装程序状态失败: {err}"),
                    })?;
                    return match status.code() {
                        // Inno Setup 取消退出码（2 = 安装前取消，5 = 安装中取消）以及 Win32 ERROR_CANCELLED (1223)。
                        Some(2) | Some(5) | Some(1223) => Ok(InstallerLaunchResult::Cancelled),
                        other => Err(HostApiError::ShellOperationFailed {
                            target: path.to_string(),
                            reason: format!("安装程序异常退出（退出码: {other:?}）"),
                        }),
                    };
                }
                _ = ticker.tick() => {
                    if ready_signal_path.exists() {
                        let _ = std::fs::remove_file(ready_signal_path);
                        return Ok(InstallerLaunchResult::ReadyForHostExit);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_reveal_target_handles_existing_file_dir_and_missing() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let file_path = dir.path().join("sample.txt");
        std::fs::write(&file_path, b"hello").expect("写入测试文件失败");
        let sub_dir = dir.path().join("nested");
        std::fs::create_dir(&sub_dir).expect("创建子目录失败");
        let missing_path = dir.path().join("missing.txt");

        let resolved_file = resolve_reveal_target(&file_path).expect("已存在文件应返回规范路径");
        assert!(resolved_file.exists());
        assert!(resolved_file.is_file());
        assert!(!resolved_file.to_string_lossy().starts_with(r"\\?\"));

        let slash_file = PathBuf::from(file_path.to_string_lossy().replace('\\', "/"));
        let resolved_slash =
            resolve_reveal_target(&slash_file).expect("正斜杠路径应返回规范反斜杠路径");
        assert_eq!(resolved_slash, resolved_file);

        let resolved_dir = resolve_reveal_target(&sub_dir).expect("已存在目录应返回规范路径");
        assert!(resolved_dir.exists());
        assert!(resolved_dir.is_dir());
        assert!(!resolved_dir.to_string_lossy().starts_with(r"\\?\"));

        assert_eq!(
            resolve_reveal_target(&missing_path),
            None,
            "不存在的路径应返回 None"
        );
    }

    #[tokio::test]
    async fn shell_open_folder_errors_for_missing_path() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let missing = dir.path().join("does-not-exist.txt");
        let executor = WindowsShellExecutor::new();
        let err = executor
            .shell_open_folder(&missing.to_string_lossy())
            .await
            .expect_err("不存在的路径应返回错误");
        assert!(matches!(err, HostApiError::ShellOperationFailed { .. }));
    }

    #[tokio::test]
    async fn launch_installer_returns_ready_when_signal_file_created_and_cleans_stale_signal() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let signal = dir.path().join("ready.sig");
        // 预先写入残留握手文件，验证 launch_installer 不会误判立即可退。
        std::fs::write(&signal, b"stale").expect("写入残留信号文件失败");
        let script = dir.path().join("fake-installer.cmd");
        let alive_marker = dir.path().join("still-running.txt");
        let body = format!(
            "@echo off\r\nping -n 2 127.0.0.1 >nul\r\necho ready>\"{}\"\r\nping -n 2 127.0.0.1 >nul\r\necho done>\"{}\"\r\n",
            signal.display(),
            alive_marker.display()
        );
        std::fs::write(&script, body).expect("写入测试脚本失败");

        let executor = WindowsShellExecutor::new();
        let start = std::time::Instant::now();
        let outcome = executor
            .launch_installer(
                "cmd.exe",
                &["/C".to_string(), script.to_string_lossy().into_owned()],
                &signal,
            )
            .await
            .expect("收到握手文件后应返回 ReadyForHostExit");
        assert_eq!(outcome, InstallerLaunchResult::ReadyForHostExit);
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(200),
            "应清掉残留握手文件并等待子进程重新写入，实际耗时 {:?}",
            start.elapsed()
        );
        // 确认子进程未被提前 kill_on_drop 杀掉。
        tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
        assert!(alive_marker.exists(), "交接返回后安装子进程应继续完成运行");
    }

    #[tokio::test]
    async fn launch_installer_returns_cancelled_on_inno_cancel_exit_codes() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let executor = WindowsShellExecutor::new();
        for exit_code in [2_i32, 5_i32, 1223_i32] {
            let signal = dir.path().join(format!("cancel-{exit_code}.sig"));
            let outcome = executor
                .launch_installer(
                    "cmd.exe",
                    &["/C".to_string(), format!("exit /b {exit_code}")],
                    &signal,
                )
                .await
                .expect("取消退出码应返回 Cancelled");
            assert_eq!(
                outcome,
                InstallerLaunchResult::Cancelled,
                "退出码 {exit_code} 应映射为 Cancelled"
            );
        }
    }

    #[tokio::test]
    async fn launch_installer_returns_err_on_unexpected_exit_code() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let signal = dir.path().join("err.sig");
        let executor = WindowsShellExecutor::new();
        let err = executor
            .launch_installer(
                "cmd.exe",
                &["/C".to_string(), "exit /b 1".to_string()],
                &signal,
            )
            .await
            .expect_err("异常退出码 1 应返回错误");
        assert!(matches!(err, HostApiError::ShellOperationFailed { .. }));
    }

    /// `cmd /D /S` 外层引号包装应保持内部引号不被 `/S` 误剥离。
    #[test]
    fn wrap_cmd_s_command_preserves_inner_quotes() {
        let cmd = r#""C:\Program Files\App\tool.exe" "arg 1""#;
        assert_eq!(
            wrap_cmd_s_command(cmd),
            r#"""C:\Program Files\App\tool.exe" "arg 1"""#
        );
        assert_eq!(
            build_console_cmd_parameters(cmd, false),
            r#"/D /S /C ""C:\Program Files\App\tool.exe" "arg 1"""#
        );
        assert_eq!(
            build_console_cmd_parameters(cmd, true),
            r#"/D /S /K ""C:\Program Files\App\tool.exe" "arg 1"""#
        );
    }

    /// 实际经 `cmd /D /S /C` 执行首尾均带引号且含空格路径的命令时，内部引号应被保留并正确执行。
    #[test]
    fn cmd_s_wrapped_command_executes_quoted_executable_and_quoted_output_path() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let spaced_dir = dir.path().join("dir with spaces");
        std::fs::create_dir(&spaced_dir).expect("创建带空格目录失败");
        let output_file = spaced_dir.join("result file.txt");

        let inner_cmd = format!(r#""cmd.exe" /c echo ok>"{}""#, output_file.display());
        let wrapped = wrap_cmd_s_command(&inner_cmd);
        let status = std::process::Command::new("cmd")
            .args(["/D", "/S", "/C"])
            .raw_arg(&wrapped)
            .status()
            .expect("执行 cmd /D /S /C 失败");
        assert!(status.success(), "cmd /D /S /C 应成功退出: {status:?}");
        let content = std::fs::read_to_string(&output_file).expect("应写出目标输出文件");
        assert_eq!(content.trim(), "ok");
    }
}
