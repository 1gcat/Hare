// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 加固版命名管道安全描述符构建与最小权限客户端打开模块。

use core::ffi::c_void;
use core::ptr;
use std::os::windows::io::{FromRawHandle, OwnedHandle};

use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
    OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};

use crate::error::{WinfsError, last_error};
use crate::util::{OwnedSecurityDescriptor, to_wide_nul};

/// Win32 命名管道新增实例权限位（`FILE_CREATE_PIPE_INSTANCE` / `FILE_APPEND_DATA`），绝不可授予非特权 `IU`。
const FILE_CREATE_PIPE_INSTANCE: u32 = 0x0000_0004;

/// 最小权限客户端命名管道访问掩码（严格不含 `GENERIC_WRITE` 与 `FILE_CREATE_PIPE_INSTANCE = 0x0004`）。
const HARDENED_PIPE_CLIENT_ACCESS: u32 =
    FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES;

const _: () = assert!((HARDENED_PIPE_CLIENT_ACCESS & FILE_CREATE_PIPE_INSTANCE) == 0);

/// 加固版命名管道 SDDL：受保护 DACL，授予 `SYSTEM` 与 `Administrators` 完全控制，
/// 仅授予 `INTERACTIVE` 精确读写权限掩码 `0x0012019b`（严格排除 `FILE_CREATE_PIPE_INSTANCE = 0x0004` 防止非特权用户抢建管道实例），
/// 并附加 Medium 强制完整性标签（阻断低完整性/AppContainer 沙箱）。
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)S:(ML;;NW;;;ME)";

/// 持有自相对安全描述符及其对应的 `SECURITY_ATTRIBUTES`，在 `Drop` 时自动释放底层内存。
///
/// 供 `filesearch-daemon` 创建命名管道服务端时使用；其生命周期必须覆盖管道创建调用。
pub struct PipeSecurity {
    /// 由 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的安全描述符指针。
    descriptor: *mut c_void,
    /// 堆固定地址的 Win32 `SECURITY_ATTRIBUTES` 结构（其 `lpSecurityDescriptor` 指向 `descriptor`）。
    attributes: Box<SECURITY_ATTRIBUTES>,
}

// SAFETY: `descriptor` 为 `LocalAlloc` 分配的自相对二进制安全描述符，无线程亲和性，
// 可跨线程转移并在最终 Drop 线程通过 `LocalFree` 释放；外部仅只读访问属性指针。
unsafe impl Send for PipeSecurity {}

impl PipeSecurity {
    /// 返回指向内部 `SECURITY_ATTRIBUTES` 的原始指针，供管道服务端创建接口使用。
    ///
    /// 返回值仅在 `self` 存活期间有效。
    pub fn attributes_ptr(&self) -> *mut c_void {
        ptr::from_ref(self.attributes.as_ref()) as *mut c_void
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.descriptor.is_null() {
            // SAFETY: `descriptor` 由 ConvertStringSecurityDescriptorToSecurityDescriptorW 分配，
            // Win32 文档规定必须由 LocalFree 释放。
            unsafe {
                LocalFree(self.descriptor);
            }
        }
    }
}

/// 解析 [`PIPE_SDDL`] 并构造加固版 [`PipeSecurity`]。
///
/// 失败时返回 [`WinfsError::Win32`]。
pub fn create_hardened_pipe_sd() -> Result<PipeSecurity, WinfsError> {
    let sd = OwnedSecurityDescriptor::from_sddl(PIPE_SDDL)?;
    let descriptor = sd.into_raw();
    let attributes = Box::new(SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    });
    Ok(PipeSecurity {
        descriptor,
        attributes,
    })
}

/// 以最小客户端权限打开加固版命名管道并返回异步（`FILE_FLAG_OVERLAPPED`）原生 [`OwnedHandle`]。
///
/// 仅请求 `FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES`（不请求 `GENERIC_WRITE` 与
/// `FILE_CREATE_PIPE_INSTANCE`）并附加 `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`，
/// 适配 [`PIPE_SDDL`] 对 `IU` 剔除 `0x0004` 后的权限边界；调用方可经 `IntoRawHandle` 转交给
/// `tokio::net::windows::named_pipe::NamedPipeClient::from_raw_handle`。
///
/// 参数：`pipe_name` 为命名管道全路径（如 `\\.\pipe\hare-fs-v1`）。
/// 返回：成功返回持有句柄所有权的 [`OwnedHandle`]；
/// 非法空路径或含 NUL 返回 [`WinfsError::InvalidInput`]；
/// `CreateFileW` 失败返回 [`WinfsError::Win32`]（调用方可通过 [`WinfsError::win32_code`] 区分
/// `ERROR_FILE_NOT_FOUND` (2) / `ERROR_PIPE_BUSY` (231) 等系统错误码）。
pub fn open_hardened_pipe_client_raw(pipe_name: &str) -> Result<OwnedHandle, WinfsError> {
    if pipe_name.is_empty() || pipe_name.contains('\0') {
        return Err(WinfsError::InvalidInput(
            "named pipe path must be non-empty and contain no interior NUL".to_string(),
        ));
    }

    let wide = to_wide_nul(pipe_name);
    // SAFETY: `wide` 以 NUL 结尾；`OPEN_EXISTING` 仅连接现有管道，
    // 传入 `FILE_FLAG_OVERLAPPED` 供 Tokio IOCP 反应器注册，`SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` 限制服务端模拟级别。
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            HARDENED_PIPE_CLIENT_ACCESS,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(last_error("CreateFileW (named pipe client)").into());
    }

    // SAFETY: `raw` 为本次 `CreateFileW` 新打开的有效独占客户端句柄（非空且非 INVALID_HANDLE_VALUE），
    // 移交给标准库 `OwnedHandle` 确保析构时精确关闭一次。
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::offset_of;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CreateWellKnownSid, EqualSid, GetAce,
        GetSecurityDescriptorDacl, WinInteractiveSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;

    use crate::elevation::is_elevated;

    #[test]
    fn pipe_sd_grants_exact_interactive_mask_without_create_pipe_instance() {
        let sddl = PIPE_SDDL;
        assert!(sddl.starts_with("D:P"), "DACL must be protected: {sddl}");
        assert!(sddl.contains("(A;;GA;;;SY)"));
        assert!(sddl.contains("(A;;GA;;;BA)"));
        assert!(sddl.contains("(A;;0x0012019b;;;IU)"));
        assert!(sddl.contains("S:(ML;;NW;;;ME)"));
        assert!(!sddl.contains("AU")); // 禁止向宽泛的 Authenticated Users 授权
        assert!(!sddl.contains("(D;")); // 禁止使用 Deny ACE 误伤管理员交互会话

        let sd = create_hardened_pipe_sd().expect("SDDL must compile on Windows");
        assert!(!sd.attributes_ptr().is_null());

        // 直接解析编译后的二进制 DACL，核对每条 ACE，验证 IU 掩码严格不含 FILE_CREATE_PIPE_INSTANCE (0x0004)。
        let mut dacl_present = 0;
        let mut p_dacl: *mut ACL = ptr::null_mut();
        let mut dacl_defaulted = 0;
        // SAFETY: `sd.descriptor` 为有效自相对安全描述符。
        let ok = unsafe {
            GetSecurityDescriptorDacl(
                sd.descriptor,
                &mut dacl_present,
                &mut p_dacl,
                &mut dacl_defaulted,
            )
        };
        assert_ne!(ok, 0, "GetSecurityDescriptorDacl failed");
        assert_ne!(dacl_present, 0);
        assert!(!p_dacl.is_null());

        let mut iu_sid = [0u32; 68 / 4];
        let mut iu_len = 68u32;
        // SAFETY: `iu_sid` 4 字节对齐且容量为 68 字节。
        assert_ne!(
            unsafe {
                CreateWellKnownSid(
                    WinInteractiveSid,
                    ptr::null_mut(),
                    iu_sid.as_mut_ptr().cast(),
                    &mut iu_len,
                )
            },
            0
        );

        // SAFETY: `p_dacl` 非空且由系统填充有效 `ACL` 头。
        let ace_count = unsafe { (*p_dacl).AceCount };
        assert_eq!(ace_count, 3, "expected exactly SY, BA, and IU ACEs");

        let mut found_iu = false;
        for idx in 0..u32::from(ace_count) {
            let mut ace_ptr: *mut c_void = ptr::null_mut();
            // SAFETY: `idx < ace_count`，`GetAce` 返回指向 DACL 内部 ACE 的只读指针。
            assert_ne!(unsafe { GetAce(p_dacl, idx, &mut ace_ptr) }, 0);
            // SAFETY: 每条 ACE 均以 `ACE_HEADER` 开头。
            let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
            assert_eq!(
                u32::from(header.AceType),
                ACCESS_ALLOWED_ACE_TYPE,
                "DACL must only contain Allow ACEs (no Deny ACE)"
            );
            // SAFETY: 已确认 `AceType == ACCESS_ALLOWED_ACE_TYPE`。
            let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
            // SAFETY: `SidStart` 偏移位于 `ACCESS_ALLOWED_ACE` 结构内，指向内嵌 SID。
            let sid_ptr =
                unsafe { (ace_ptr as *const u8).add(offset_of!(ACCESS_ALLOWED_ACE, SidStart)) }
                    as *mut c_void;
            if unsafe { EqualSid(sid_ptr, iu_sid.as_mut_ptr().cast()) } != 0 {
                found_iu = true;
                assert_eq!(ace.Mask, 0x0012_019b);
                assert_eq!(
                    ace.Mask & FILE_CREATE_PIPE_INSTANCE,
                    0,
                    "IU ACE must not grant FILE_CREATE_PIPE_INSTANCE (0x0004)"
                );
                assert_eq!(
                    ace.Mask & HARDENED_PIPE_CLIENT_ACCESS,
                    HARDENED_PIPE_CLIENT_ACCESS,
                    "IU ACE must satisfy hardened client access rights"
                );
            }
        }
        assert!(found_iu, "IU ACE not found in compiled DACL");
        drop(sd);
    }

    #[test]
    fn open_hardened_pipe_client_raw_connects_and_blocks_unprivileged_second_server_instance() {
        assert!(matches!(
            open_hardened_pipe_client_raw(""),
            Err(WinfsError::InvalidInput(_))
        ));
        assert!(matches!(
            open_hardened_pipe_client_raw("\\\\.\\pipe\\bad\0name"),
            Err(WinfsError::InvalidInput(_))
        ));

        let missing = format!(r"\\.\pipe\hare-fs-missing-pipe-{}", std::process::id());
        let missing_err = open_hardened_pipe_client_raw(&missing)
            .expect_err("nonexistent pipe must return error");
        assert_eq!(missing_err.win32_code(), Some(ERROR_FILE_NOT_FOUND));

        let security = create_hardened_pipe_sd().expect("pipe SDDL must parse");
        let name = format!(r"\\.\pipe\hare-fs-sd-test-{}", std::process::id());
        let wide = to_wide_nul(&name);

        // SAFETY: `wide` 以 NUL 结尾，`security` 生命周期覆盖调用。
        let server: HANDLE = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                2,
                4096,
                4096,
                0,
                security.attributes_ptr() as *const SECURITY_ATTRIBUTES,
            )
        };
        assert_ne!(
            server, INVALID_HANDLE_VALUE,
            "first CreateNamedPipeW failed"
        );

        // 非提权进程仅匹配 IU（不含 0x0004），因此不能向已由 PIPE_SDDL 加固的管道追加第二个服务端实例。
        if !is_elevated() {
            // SAFETY: 尝试以非特权 IU 身份追加第二个命名管道实例，验证内核拒绝 0x0004。
            let second_server: HANDLE = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    2,
                    4096,
                    4096,
                    0,
                    security.attributes_ptr() as *const SECURITY_ATTRIBUTES,
                )
            };
            let gle = unsafe { GetLastError() };
            if second_server != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(second_server) };
                panic!("unprivileged IU process must not be able to create a second pipe instance");
            }
            assert_eq!(
                gle, ERROR_ACCESS_DENIED,
                "expected ERROR_ACCESS_DENIED for unprivileged second CreateNamedPipeW, got {gle}"
            );
        }

        // 最小权限客户端打开必须成功（无论提权与否）。
        let client = open_hardened_pipe_client_raw(&name)
            .expect("open_hardened_pipe_client_raw must connect to hardened pipe");
        drop(client);

        // SAFETY: `server` 句柄有效且仅关闭一次。
        unsafe { CloseHandle(server) };
    }
}
