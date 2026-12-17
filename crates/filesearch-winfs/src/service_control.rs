//! 白名单受控服务安装/卸载提权启动模块。
//!
//! 将允许传给 `hare-fs-daemon.exe` 的提权操作收敛为封闭枚举 [`ServiceOp`]，
//! 通过 `ShellExecuteExW("runas")` 请求 UAC 提权并等待子进程退出。

#[cfg(windows)]
use std::path::Path;
use std::str::FromStr;

use crate::error::WinfsError;

/// 服务安装归属方 —— 区分安装版与便携版提权安装。
///
/// 作为跨 crate 单一权威枚举，与 `filesearch-daemon` 及 `hare-core` 共用。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServiceOwner {
    /// 由 Inno Setup 安装包安装或接管的服务实例。
    Installer,
    /// 由便携版用户在设置页按需提权安装的服务实例。
    Portable,
}

impl ServiceOwner {
    /// 返回规范化小写字符串标识（`"installer"` 或 `"portable"`）。
    ///
    /// 用于 CLI 参数拼接及持久化元数据 `service.json`。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Installer => "installer",
            Self::Portable => "portable",
        }
    }
}

impl std::fmt::Display for ServiceOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ServiceOwner {
    type Err = WinfsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "installer" => Ok(Self::Installer),
            "portable" => Ok(Self::Portable),
            other => Err(WinfsError::InvalidInput(format!(
                "unknown service owner: {other}"
            ))),
        }
    }
}

/// 受控白名单服务运维操作（闭合枚举，禁止传递任意参数）。
///
/// 仅包含安装/升级与卸载两个合法入口，防止提权接口被当作通用执行器滥用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceOp {
    /// 安装或升级 `HareFileSearch` 服务。
    Install {
        /// 声明接管服务的所有者类型。
        owner: ServiceOwner,
        /// 是否强制覆盖已安装的更高版本服务。
        force: bool,
    },
    /// 停止并卸载 `HareFileSearch` 服务。
    Uninstall {
        /// 若为 `Some(owner)`，仅当现有服务归属于该所有者时执行卸载；`None` 表示无条件卸载。
        only_if_owner: Option<ServiceOwner>,
    },
}

/// 将白名单 [`ServiceOp`] 格式化为传给 `hare-fs-daemon.exe` 的受控命令行参数串。
///
/// 参数：`op` 为白名单服务操作。
/// 返回：固定格式 CLI 参数字符串（不含可执行文件路径）。
pub fn format_args(op: ServiceOp) -> String {
    match op {
        ServiceOp::Install { owner, force } => {
            if force {
                format!("install --owner={} --force", owner.as_str())
            } else {
                format!("install --owner={}", owner.as_str())
            }
        }
        ServiceOp::Uninstall { only_if_owner } => match only_if_owner {
            Some(owner) => format!("uninstall --only-if-owner={}", owner.as_str()),
            None => "uninstall".to_string(),
        },
    }
}

/// 线程级 STA COM 初始化守卫；仅当 `CoInitializeEx` 返回 `S_OK` 或 `S_FALSE` 时在 `Drop` 中配对释放。
///
/// 若当前线程已被外层以其他套间模式初始化（`RPC_E_CHANGED_MODE`），则容忍继续执行且不在析构时误调 `CoUninitialize`。
/// 仅限 `service_control` 内部调用 `ShellExecuteExW` 时使用。
#[cfg(windows)]
struct ComStaGuard {
    /// 标记是否由本守卫成功增加 STA COM 引用计数（仅 `S_OK`/`S_FALSE` 为 `true`）。
    needs_uninit: bool,
}

#[cfg(windows)]
impl ComStaGuard {
    /// 为当前调用线程初始化 STA COM（带 `COINIT_DISABLE_OLE1DDE`）。
    fn init_sta() -> Result<Self, WinfsError> {
        use core::ptr;
        use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
        use windows_sys::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
        };

        // SAFETY: `pvReserved` 固定传 null；请求当前线程 STA COM 并禁用 DDE。
        let hr = unsafe {
            CoInitializeEx(
                ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self { needs_uninit: true })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                needs_uninit: false,
            })
        } else {
            Err(WinfsError::win32(hr as u32, "CoInitializeEx"))
        }
    }
}

#[cfg(windows)]
impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.needs_uninit {
            use windows_sys::Win32::System::Com::CoUninitialize;
            // SAFETY: 本线程此前收到了 `S_OK` 或 `S_FALSE`，在同一线程精确配对释放一次。
            unsafe { CoUninitialize() };
        }
    }
}

/// 校验待提权执行的 `daemon_exe` 路径参数合法性（非空、绝对路径且指向存在的常规文件）。
#[cfg(windows)]
fn validate_daemon_exe_path(daemon_exe: &Path) -> Result<(), WinfsError> {
    if daemon_exe.as_os_str().is_empty() || !daemon_exe.is_absolute() || !daemon_exe.is_file() {
        return Err(WinfsError::InvalidInput(format!(
            "daemon executable must be an existing absolute path: {}",
            daemon_exe.display()
        )));
    }
    Ok(())
}

/// 将 `ShellExecuteExW` 失败错误码映射为 [`WinfsError`]（`ERROR_CANCELLED` 映射为 [`WinfsError::ElevationCancelled`]）。
#[cfg(windows)]
fn map_shell_execute_error(code: u32) -> WinfsError {
    use windows_sys::Win32::Foundation::ERROR_CANCELLED;
    if code == ERROR_CANCELLED {
        WinfsError::ElevationCancelled
    } else {
        WinfsError::win32(code, "ShellExecuteExW")
    }
}

/// 解析当前进程的前台窗口句柄，用于锚定 UAC 提权弹窗。
///
/// 仅当系统当前前台窗口归属于本进程时返回该 `HWND`；否则返回空指针，
/// 既避免从后台工作线程调用 `ShellExecuteExW` 时 UAC 弹窗失去前台焦点或在任务栏闪烁，
/// 也不误绑定到其它应用窗口。
#[cfg(windows)]
fn current_process_foreground_hwnd() -> windows_sys::Win32::Foundation::HWND {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    // SAFETY: `GetForegroundWindow` 无前置条件。
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return core::ptr::null_mut();
    }
    let mut owner_pid: u32 = 0;
    // SAFETY: `hwnd` 非空，`owner_pid` 为有效输出指针。
    let _ = unsafe { GetWindowThreadProcessId(hwnd, &mut owner_pid) };
    // SAFETY: `GetCurrentProcessId` 无前置条件。
    if owner_pid != 0 && owner_pid == unsafe { GetCurrentProcessId() } {
        hwnd
    } else {
        core::ptr::null_mut()
    }
}

/// 以 UAC `"runas"` 提权方式静默隐藏窗口执行 `daemon_exe` 并等待其退出，返回进程退出码。
///
/// 参数：`daemon_exe` 为同目录已定位的 `hare-fs-daemon.exe` 绝对路径；`op` 为白名单操作。
/// 返回：成功等待退出后返回子进程退出码（`0` 表示成功）；用户拒绝 UAC 时返回 [`WinfsError::ElevationCancelled`]。
#[cfg(windows)]
pub fn run_daemon_elevated(daemon_exe: &Path, op: ServiceOp) -> Result<u32, WinfsError> {
    use core::ptr;
    use windows_sys::Win32::Foundation::{GetLastError, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, SHELLEXECUTEINFOW_0, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    use crate::error::last_error;
    use crate::util::{OwnedHandle, path_to_wide_nul, to_wide_nul};

    validate_daemon_exe_path(daemon_exe)?;
    let _com = ComStaGuard::init_sta()?;

    let verb = to_wide_nul("runas");
    let file = path_to_wide_nul(daemon_exe);
    let args = format_args(op);
    let params = to_wide_nul(&args);

    let mut exec_info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: current_process_foreground_hwnd(),
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: params.as_ptr(),
        lpDirectory: ptr::null(),
        nShow: SW_HIDE,
        hInstApp: ptr::null_mut(),
        lpIDList: ptr::null_mut(),
        lpClass: ptr::null(),
        hkeyClass: ptr::null_mut(),
        dwHotKey: 0,
        Anonymous: SHELLEXECUTEINFOW_0 {
            hIcon: ptr::null_mut(),
        },
        hProcess: ptr::null_mut(),
    };

    // SAFETY: `exec_info` 与其引用的 `verb`、`file`、`params` 均为本帧内有效且以 NUL 结尾的缓冲区，且当前线程已完成 COM STA 初始化。
    let ok = unsafe { ShellExecuteExW(&mut exec_info) };
    if ok == 0 {
        // SAFETY: `GetLastError` 无前置条件，在 `ShellExecuteExW` 失败后立即读取。
        let code = unsafe { GetLastError() };
        return Err(map_shell_execute_error(code));
    }

    if exec_info.hProcess.is_null() {
        return Err(WinfsError::InvalidInput(
            "ShellExecuteExW succeeded without returning a process handle".to_string(),
        ));
    }
    let process = OwnedHandle(exec_info.hProcess);

    // SAFETY: `process.0` 为 `ShellExecuteExW` 返回的存活进程句柄。
    let wait_status = unsafe { WaitForSingleObject(process.0, INFINITE) };
    if wait_status != WAIT_OBJECT_0 {
        return Err(last_error("WaitForSingleObject").into());
    }

    let mut exit_code: u32 = 0;
    // SAFETY: `process.0` 已结束等待，`exit_code` 为有效输出指针。
    let got_code = unsafe { GetExitCodeProcess(process.0, &mut exit_code) };
    if got_code == 0 {
        return Err(last_error("GetExitCodeProcess").into());
    }
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_control_formats_whitelisted_args_only() {
        assert_eq!(
            format_args(ServiceOp::Install {
                owner: ServiceOwner::Portable,
                force: false
            }),
            "install --owner=portable"
        );
        assert_eq!(
            format_args(ServiceOp::Install {
                owner: ServiceOwner::Installer,
                force: true
            }),
            "install --owner=installer --force"
        );
        assert_eq!(
            format_args(ServiceOp::Uninstall {
                only_if_owner: Some(ServiceOwner::Installer)
            }),
            "uninstall --only-if-owner=installer"
        );
        assert_eq!(
            format_args(ServiceOp::Uninstall {
                only_if_owner: None
            }),
            "uninstall"
        );
    }

    #[test]
    fn service_owner_roundtrips_str() {
        assert_eq!(
            ServiceOwner::from_str(ServiceOwner::Installer.as_str()),
            Ok(ServiceOwner::Installer)
        );
        assert_eq!(
            ServiceOwner::from_str(ServiceOwner::Portable.as_str()),
            Ok(ServiceOwner::Portable)
        );
        assert!(matches!(
            ServiceOwner::from_str("unknown"),
            Err(WinfsError::InvalidInput(_))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn run_daemon_elevated_rejects_missing_exe_and_maps_error_cancelled() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_CANCELLED};

        assert_eq!(
            map_shell_execute_error(ERROR_CANCELLED),
            WinfsError::ElevationCancelled
        );
        assert_eq!(
            map_shell_execute_error(ERROR_ACCESS_DENIED).win32_code(),
            Some(ERROR_ACCESS_DENIED)
        );

        let missing = Path::new(r"C:\hare-nonexistent-dir-for-test\hare-fs-daemon.exe");
        let err = run_daemon_elevated(
            missing,
            ServiceOp::Uninstall {
                only_if_owner: Some(ServiceOwner::Portable),
            },
        )
        .expect_err("missing executable must fail before ShellExecuteExW");
        assert!(matches!(err, WinfsError::InvalidInput(_)));
    }

    #[cfg(windows)]
    #[test]
    fn run_daemon_elevated_rejects_relative_path_to_existing_file() {
        let rel = Path::new("Cargo.toml");
        assert!(rel.is_file(), "test expects relative Cargo.toml in cwd");
        assert!(!rel.is_absolute());

        let err = run_daemon_elevated(
            rel,
            ServiceOp::Install {
                owner: ServiceOwner::Portable,
                force: false,
            },
        )
        .expect_err("relative path must be rejected fail-closed");
        assert!(matches!(err, WinfsError::InvalidInput(_)));
    }

    #[cfg(windows)]
    #[test]
    fn com_sta_guard_handles_sta_reinit_and_mta_thread_cleanly() {
        use core::ptr;
        use windows_sys::Win32::Foundation::S_OK;
        use windows_sys::Win32::System::Com::{
            COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
        };

        std::thread::spawn(|| {
            let g1 = ComStaGuard::init_sta().expect("first STA init");
            assert!(g1.needs_uninit);
            let g2 = ComStaGuard::init_sta().expect("nested STA init returns S_FALSE");
            assert!(g2.needs_uninit);
            drop(g2);
            drop(g1);
        })
        .join()
        .expect("STA worker thread");

        std::thread::spawn(|| {
            // SAFETY: 新建测试线程尚未初始化 COM，按 MTA 初始化后在线程末尾配对释放。
            let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32) };
            assert_eq!(hr, S_OK);
            let guard = ComStaGuard::init_sta().expect("RPC_E_CHANGED_MODE must be tolerated");
            assert!(!guard.needs_uninit);
            drop(guard);
            // SAFETY: 配对释放上方 `CoInitializeEx(COINIT_MULTITHREADED)`。
            unsafe { CoUninitialize() };
        })
        .join()
        .expect("MTA worker thread");
    }

    #[cfg(windows)]
    #[test]
    fn current_process_foreground_hwnd_is_null_or_owned_by_current_process() {
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

        let hwnd = current_process_foreground_hwnd();
        if !hwnd.is_null() {
            let mut pid = 0u32;
            // SAFETY: `hwnd` 非空且 `pid` 为有效输出指针。
            let _ = unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
            // SAFETY: `GetCurrentProcessId` 无前置条件。
            assert_eq!(pid, unsafe { GetCurrentProcessId() });
        }
    }
}
