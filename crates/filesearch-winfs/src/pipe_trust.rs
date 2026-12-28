// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 客户端 Fail-Closed 命名管道服务端特权归属校验模块。

use core::ffi::c_void;
use core::ptr;
use std::os::windows::io::RawHandle;

use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    CreateWellKnownSid, EqualSid, OWNER_SECURITY_INFORMATION, WELL_KNOWN_SID_TYPE,
    WinBuiltinAdministratorsSid, WinLocalSystemSid,
};

use crate::error::{WinfsError, last_error};

/// Win32 SID 最大字节数（`SECURITY_MAX_SID_SIZE`），为 4 字节（`DWORD`）整数倍。
const MAX_SID_SIZE: usize = 68;
const _: () = assert!(MAX_SID_SIZE.is_multiple_of(4));

/// 合法命名管道服务端允许的 Owner SID 白名单（仅限 `LocalSystem` 与 `BuiltinAdministrators`）。
const TRUSTED_OWNERS: [WELL_KNOWN_SID_TYPE; 2] = [WinLocalSystemSid, WinBuiltinAdministratorsSid];

/// Fail-Closed 校验命名管道服务端 Owner SID 是否属于特权账户（`LocalSystem` 或 `BuiltinAdministrators`）。
///
/// 参数：`pipe_handle` 为已打开的客户端命名管道句柄（需包含 `READ_CONTROL` 权限，如 `GENERIC_READ`）。
/// 返回：校验通过返回 `Ok(())`；无效句柄、读取失败或属主为非特权用户时一律拒绝并返回 `Err(WinfsError)`。
#[allow(clippy::not_unsafe_ptr_arg_deref)] // Win32 RawHandle/HANDLE 为内核对象句柄编号而非可解引用内存指针，同时保持与简报 `HANDLE` 签名一致
pub fn verify_server_owner_is_privileged(pipe_handle: RawHandle) -> Result<(), WinfsError> {
    if pipe_handle.is_null() || pipe_handle == INVALID_HANDLE_VALUE {
        return Err(WinfsError::InvalidInput(
            "invalid named pipe handle for owner verification".to_string(),
        ));
    }

    let mut owner: *mut c_void = ptr::null_mut();
    let mut security_descriptor: *mut c_void = ptr::null_mut();

    // SAFETY: `pipe_handle` 经非空/非 INVALID_HANDLE_VALUE 检查并由调用方保持打开；
    // 成功后 `owner` 指向 `security_descriptor` 内部偏移，`security_descriptor` 由下方 `LocalFree` 释放。
    let rc = unsafe {
        GetSecurityInfo(
            pipe_handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut security_descriptor,
        )
    };
    if rc != 0 {
        return Err(WinfsError::win32(rc, "GetSecurityInfo"));
    }

    let verdict = if owner.is_null() {
        Err(WinfsError::UntrustedPipeOwner(
            "named pipe security descriptor has no owner SID".to_string(),
        ))
    } else {
        // SAFETY: `GetSecurityInfo` 成功且非空时，`owner` 指向 `security_descriptor` 内有效 SID。
        unsafe { verify_sid_is_privileged(owner) }
    };

    if !security_descriptor.is_null() {
        // SAFETY: `security_descriptor` 由 `GetSecurityInfo` 分配，必须用 `LocalFree` 释放。
        unsafe {
            LocalFree(security_descriptor);
        }
    }

    verdict
}

/// 判断给定原始 `owner_sid` 指针是否属于特权白名单（`LocalSystem` 或 `BuiltinAdministrators`）。
///
/// 参数：`owner_sid` 为有效、4 字节对齐的 Win32 SID 指针。
/// 返回：匹配任一特权 SID 返回 `Ok(true)`，否则返回 `Ok(false)`；`CreateWellKnownSid` 失败时返回 [`WinfsError::Win32`]。
///
/// # Safety
/// `owner_sid` 必须指向当前有效、内存对齐的 Win32 SID 结构。
pub(crate) unsafe fn is_sid_privileged(owner_sid: *mut c_void) -> Result<bool, WinfsError> {
    for &kind in &TRUSTED_OWNERS {
        let mut sid = [0u32; MAX_SID_SIZE / 4];
        let mut len = MAX_SID_SIZE as u32;
        // SAFETY: `sid` 按 `u32`（DWORD）4 字节对齐且总容量为 `MAX_SID_SIZE`，已知 SID 无需传入域 SID。
        let ok =
            unsafe { CreateWellKnownSid(kind, ptr::null_mut(), sid.as_mut_ptr().cast(), &mut len) };
        if ok == 0 {
            return Err(last_error("CreateWellKnownSid").into());
        }
        // SAFETY: `owner_sid` 满足调用方契约，`sid` 由 `CreateWellKnownSid` 构造完成。
        if unsafe { EqualSid(owner_sid, sid.as_mut_ptr().cast()) } != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 校验证明给定原始 `owner_sid` 指针等于 `LocalSystem` 或 `BuiltinAdministrators` 之一。
///
/// # Safety
/// `owner_sid` 必须指向当前有效、内存对齐的 Win32 SID 结构。
unsafe fn verify_sid_is_privileged(owner_sid: *mut c_void) -> Result<(), WinfsError> {
    // SAFETY: `owner_sid` 满足调用方契约。
    if unsafe { is_sid_privileged(owner_sid) }? {
        return Ok(());
    }

    // SAFETY: `owner_sid` 为有效 SID；格式化为 SDDL 文本用于诊断（不含敏感用户名）。
    let sid_text = unsafe { sid_to_string(owner_sid) }.unwrap_or_else(|| "unknown-sid".to_string());
    Err(WinfsError::UntrustedPipeOwner(format!(
        "pipe owner SID {sid_text} is neither LocalSystem nor BuiltinAdministrators"
    )))
}

/// 测试辅助：构造指定已知 SID 并直接通过 [`verify_sid_is_privileged`] 白名单校验。
///
/// 参数：`kind` 为 Win32 已知 SID 类型。
#[cfg(test)]
pub(crate) fn verify_well_known_sid_privileged(
    kind: WELL_KNOWN_SID_TYPE,
) -> Result<(), WinfsError> {
    let mut sid = [0u32; MAX_SID_SIZE / 4];
    let mut len = MAX_SID_SIZE as u32;
    // SAFETY: `sid` 按 `u32` 4 字节对齐且总容量为 `MAX_SID_SIZE`；测试只传入无需域 SID 的全局已知 SID。
    let ok =
        unsafe { CreateWellKnownSid(kind, ptr::null_mut(), sid.as_mut_ptr().cast(), &mut len) };
    if ok == 0 {
        return Err(last_error("CreateWellKnownSid").into());
    }
    // SAFETY: `sid` 刚刚成功由 `CreateWellKnownSid` 初始化完成。
    unsafe { verify_sid_is_privileged(sid.as_mut_ptr().cast()) }
}

/// 将有效 SID 转换为标准 `S-1-...` 字符串形式；失败时返回 `None`。
///
/// # Safety
/// `sid` 必须指向有效的 Win32 SID。
unsafe fn sid_to_string(sid: *mut c_void) -> Option<String> {
    let mut wide_ptr: *mut u16 = ptr::null_mut();
    // SAFETY: `sid` 由调用方保证有效；成功后 `wide_ptr` 为 `LocalAlloc` 分配的 NUL 结尾宽串。
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut wide_ptr) };
    if ok == 0 || wide_ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    // SAFETY: `ConvertSidToStringSidW` 返回以 NUL 结尾的 UTF-16 字符串。
    while unsafe { *wide_ptr.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: 已测得 NUL 前的精确单元长度。
    let text = String::from_utf16_lossy(unsafe { core::slice::from_raw_parts(wide_ptr, len) });
    // SAFETY: `wide_ptr` 由 `ConvertSidToStringSidW` 分配，必须经 `LocalFree` 释放。
    unsafe { LocalFree(wide_ptr.cast()) };
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Security::{
        WinBuiltinAdministratorsSid, WinBuiltinUsersSid, WinLocalSystemSid, WinWorldSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    use crate::elevation::is_elevated;
    use crate::pipe_sd::create_hardened_pipe_sd;
    use crate::util::to_wide_nul;

    #[test]
    fn pipe_trust_rejects_unprivileged_squatter_pipe_fail_closed() {
        // 1. 直接验证 SID 白名单谓词：非管理员已知 SID 必须始终被拒绝，特权 SID 必须放行。
        assert!(matches!(
            verify_well_known_sid_privileged(WinBuiltinUsersSid),
            Err(WinfsError::UntrustedPipeOwner(_))
        ));
        assert!(matches!(
            verify_well_known_sid_privileged(WinWorldSid),
            Err(WinfsError::UntrustedPipeOwner(_))
        ));
        assert!(verify_well_known_sid_privileged(WinLocalSystemSid).is_ok());
        assert!(verify_well_known_sid_privileged(WinBuiltinAdministratorsSid).is_ok());

        // 2. 启动本地命名管道端到端校验，依据当前测试进程是否提权验证实际行为。
        let security = create_hardened_pipe_sd().expect("pipe SDDL must parse");
        let name = format!(r"\\.\pipe\hare-fs-trust-test-{}", std::process::id());
        let wide = to_wide_nul(&name);

        // SAFETY: `wide` 为以 NUL 结尾的管道名称，`security` 生命周期覆盖调用。
        let server: HANDLE = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                security.attributes_ptr() as *const SECURITY_ATTRIBUTES,
            )
        };
        assert_ne!(server, INVALID_HANDLE_VALUE, "CreateNamedPipeW failed");

        // SAFETY: `wide` 为上面创建的本地命名管道。
        let client: HANDLE = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null_mut(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        assert_ne!(client, INVALID_HANDLE_VALUE, "CreateFileW failed");

        let verdict = verify_server_owner_is_privileged(client);

        // SAFETY: 两个句柄均有效且仅在此关闭一次。
        unsafe {
            CloseHandle(client);
            CloseHandle(server);
        }

        if !is_elevated() {
            assert!(
                matches!(verdict, Err(WinfsError::UntrustedPipeOwner(_))),
                "unelevated squatter pipe must be rejected fail-closed, got: {verdict:?}"
            );
        }
    }

    #[test]
    fn invalid_pipe_handles_are_rejected_fail_closed() {
        assert!(matches!(
            verify_server_owner_is_privileged(ptr::null_mut()),
            Err(WinfsError::InvalidInput(_))
        ));
        assert!(matches!(
            verify_server_owner_is_privileged(INVALID_HANDLE_VALUE),
            Err(WinfsError::InvalidInput(_))
        ));
    }
}
