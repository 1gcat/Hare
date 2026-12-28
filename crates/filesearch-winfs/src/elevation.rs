// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 进程令牌提权状态查询与卷特权（`SeBackupPrivilege` / `SeManageVolumePrivilege`）启用。

use core::ffi::c_void;
use core::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_QUERY,
    TokenElevation,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::error::{WinError, last_error};
use crate::util::to_wide_nul;

/// 判断当前进程令牌是否处于提权状态（`TokenElevation`）。
///
/// 若无法打开或查询当前进程令牌，按 Fail-Closed 语义返回 `false`。
pub fn is_elevated() -> bool {
    let token = match open_current_process_token(TOKEN_QUERY) {
        Ok(t) => t,
        Err(_) => return false,
    };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut ret_len: u32 = 0;
    // SAFETY: `token` 为有效令牌句柄，`elevation` 为栈上正确大小的接收结构体，`ret_len` 为有效输出指针。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            ptr::from_mut(&mut elevation).cast::<c_void>(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    };
    // SAFETY: `token` 由本函数打开且在此处关闭一次。
    unsafe { CloseHandle(token) };
    ok != 0 && elevation.TokenIsElevated != 0
}

/// 在当前进程令牌上启用 `SeBackupPrivilege` 与 `SeManageVolumePrivilege`。
///
/// 仅当两项特权均成功启用时返回 `Ok(())`；若令牌未持有任一特权，返回 `ERROR_NOT_ALL_ASSIGNED`。
pub fn enable_volume_privileges() -> Result<(), WinError> {
    let token = open_current_process_token(TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES)?;
    let result = enable_privilege(token, "SeBackupPrivilege")
        .and_then(|()| enable_privilege(token, "SeManageVolumePrivilege"));
    // SAFETY: `token` 由本函数持有，无论成功与否都在此精确关闭一次。
    unsafe { CloseHandle(token) };
    result
}

/// 在当前进程令牌上启用 `SeTakeOwnershipPrivilege`，用于提权后接管被普通用户预创建的受保护目录所有权。
///
/// 返回：成功启用返回 `Ok(())`；令牌未持有该特权或 Win32 调用失败时返回 [`WinError`]。
pub(crate) fn enable_take_ownership_privilege() -> Result<(), WinError> {
    let token = open_current_process_token(TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES)?;
    let result = enable_privilege(token, "SeTakeOwnershipPrivilege");
    // SAFETY: `token` 由本函数持有，无论成功与否都在此精确关闭一次。
    unsafe { CloseHandle(token) };
    result
}

fn open_current_process_token(access: u32) -> Result<HANDLE, WinError> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess 返回伪句柄无需关闭，`token` 为有效输出参数。
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) };
    if ok == 0 {
        return Err(last_error("OpenProcessToken"));
    }
    Ok(token)
}

fn enable_privilege(token: HANDLE, name: &str) -> Result<(), WinError> {
    let wide = to_wide_nul(name);
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: 本地系统名称传 null，`wide` 以 NUL 结尾，`luid` 为有效输出参数。
    let ok = unsafe { LookupPrivilegeValueW(ptr::null(), wide.as_ptr(), &mut luid) };
    if ok == 0 {
        return Err(last_error("LookupPrivilegeValueW"));
    }

    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `token` 有效，`privileges` 恰好包含 1 项且不请求旧状态缓冲区。
    let ok = unsafe {
        AdjustTokenPrivileges(
            token,
            0,
            ptr::from_ref(&privileges),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_error("AdjustTokenPrivileges"));
    }

    // SAFETY: GetLastError 无前置条件；用于检测未持有的特权。
    let gle = unsafe { GetLastError() };
    if gle == ERROR_NOT_ALL_ASSIGNED {
        return Err(WinError {
            code: gle,
            context: "AdjustTokenPrivileges: privilege not held",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_elevated;

    #[test]
    fn is_elevated_returns_without_panicking() {
        let _elevated: bool = is_elevated();
    }
}
