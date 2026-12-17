// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! Windows 服务控制管理器（SCM）只读状态查询模块（无需管理员权限）。

use core::mem::size_of;
use core::ptr;

use windows_sys::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfigW,
    QueryServiceStatus, SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_CONTINUE_PENDING, SERVICE_DISABLED,
    SERVICE_PAUSE_PENDING, SERVICE_PAUSED, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STOP_PENDING, SERVICE_STOPPED,
};

use crate::error::{WinError, last_error};
use crate::util::to_wide_nul;

/// Windows 服务在服务控制管理器（SCM）中的当前运行状态。
///
/// 供 `filesearch-daemon` 与 `hare-core` 内置 `file-search` 插件查询服务就绪与启动类型使用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    /// SCM 中未注册该服务（`ERROR_SERVICE_DOES_NOT_EXIST`）。
    NotInstalled,
    /// 服务已停止且启动类型被设为禁用（`SERVICE_DISABLED`）。
    Disabled,
    /// 服务已安装但当前处于停止状态。
    Stopped,
    /// 服务正在启动或从暂停恢复中。
    Starting,
    /// 服务正在运行中。
    Running,
    /// 服务正在停止过程中。
    Stopping,
    /// 服务处于暂停或正在暂停状态。
    Paused,
}

/// 查询本机名为 `name` 的 Windows 服务状态（无需管理员权限）。
///
/// 参数：`name` 为 SCM 服务名（如 [`crate::SERVICE_NAME`]）。
/// 返回：服务当前 [`ServiceState`]（未安装返回 `Ok(ServiceState::NotInstalled)`）；SCM 查询异常返回 [`WinError`]。
pub fn service_state(name: &str) -> Result<ServiceState, WinError> {
    // SAFETY: 机器名与数据库名传 null 表示查询本机活跃 SCM 数据库。
    let manager = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
    if manager.is_null() {
        return Err(last_error("OpenSCManagerW"));
    }
    let manager = ScHandle(manager);

    let wide = to_wide_nul(name);
    // SAFETY: `manager` 为存活 SCM 句柄，`wide` 为以 NUL 结尾的服务名称。
    let service = unsafe {
        OpenServiceW(
            manager.0,
            wide.as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
        )
    };
    if service.is_null() {
        let error = last_error("OpenServiceW");
        return if error.code == ERROR_SERVICE_DOES_NOT_EXIST {
            Ok(ServiceState::NotInstalled)
        } else {
            Err(error)
        };
    }
    let service = ScHandle(service);

    let mut status = SERVICE_STATUS::default();
    // SAFETY: `service` 已带 `SERVICE_QUERY_STATUS` 权限打开，`status` 为可写结构体。
    if unsafe { QueryServiceStatus(service.0, &mut status) } == 0 {
        return Err(last_error("QueryServiceStatus"));
    }
    Ok(match status.dwCurrentState {
        SERVICE_STOPPED if start_type(&service)? == SERVICE_DISABLED => ServiceState::Disabled,
        SERVICE_STOPPED => ServiceState::Stopped,
        SERVICE_START_PENDING | SERVICE_CONTINUE_PENDING => ServiceState::Starting,
        SERVICE_RUNNING => ServiceState::Running,
        SERVICE_STOP_PENDING => ServiceState::Stopping,
        SERVICE_PAUSE_PENDING | SERVICE_PAUSED => ServiceState::Paused,
        _ => ServiceState::Starting,
    })
}

/// 读取已打开服务句柄的启动类型（如 `SERVICE_DISABLED`）。
fn start_type(service: &ScHandle) -> Result<u32, WinError> {
    const BYTES: usize = 8 * 1024;
    let mut buffer = vec![0u64; BYTES / size_of::<u64>()];
    let mut needed = 0u32;
    // SAFETY: `service` 已带 `SERVICE_QUERY_CONFIG` 打开，`buffer` 按 `u64` 对齐且容量满足 Win32 文档上限 8 KiB。
    let ok = unsafe {
        QueryServiceConfigW(
            service.0,
            buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>(),
            BYTES as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(last_error("QueryServiceConfigW"));
    }
    // SAFETY: 调用成功后缓冲区起始位置已被内核写入对齐的 `QUERY_SERVICE_CONFIGW`。
    Ok(unsafe { (*buffer.as_ptr().cast::<QUERY_SERVICE_CONFIGW>()).dwStartType })
}

/// 持有 SCM 或服务句柄的 RAII 守卫，仅限本文件内部使用。
struct ScHandle(
    /// 原生 `SC_HANDLE`，在 `Drop` 时调用 `CloseServiceHandle`。
    SC_HANDLE,
);

impl Drop for ScHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` 由本模块成功打开且非空，精确关闭一次。
        unsafe { CloseServiceHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::{ServiceState, service_state};

    #[test]
    fn a_service_that_does_not_exist_is_not_installed() {
        assert_eq!(
            service_state("hare-fs-test-no-such-service").expect("any user may ask the SCM"),
            ServiceState::NotInstalled
        );
    }

    #[test]
    fn a_running_service_is_running() {
        assert_eq!(
            service_state("RpcSs").expect("any user may query RpcSs"),
            ServiceState::Running
        );
    }
}
