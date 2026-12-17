// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! Win32 边界使用的轻量 UTF-16、句柄与安全描述符 RAII 辅助工具。

use core::ffi::c_void;
use core::ptr;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;

use crate::error::{WinError, last_error};

/// SDDL 修订版本号（`SDDL_REVISION_1`）。
const SDDL_REVISION_1: u32 = 1;

/// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 缓冲区，供 `PCWSTR` 参数使用。
///
/// 参数：`s` 为待编码字符串。
/// 返回：末尾包含 `\0` 终止符的 UTF-16 切片向量。
pub(crate) fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

/// 将 `Path` 编码为以 NUL 结尾的 UTF-16 缓冲区，保留平台原始宽字符序列。
///
/// 参数：`path` 为文件系统路径。
/// 返回：末尾包含 `\0` 终止符的 UTF-16 切片向量。
pub(crate) fn path_to_wide_nul(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(core::iter::once(0))
        .collect()
}

/// 将以 NUL 结尾（或截断）的 UTF-16 缓冲区解码为 Rust `String`（有损替换非法代理项）。
///
/// 参数：`buf` 为 UTF-16 缓冲区。
/// 返回：截断至首个 NUL 之前的解码字符串。
pub(crate) fn from_wide_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// 持有由 Win32 API 打开的原生 `HANDLE`，在 `Drop` 时自动调用 `CloseHandle` 释放一次。
///
/// 仅限 `filesearch-winfs` 内部跨 Win32 调用的 RAII 守卫使用，不对外导出。
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` 由本 crate 内部打开且在此处精确关闭一次。
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// 持有由 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的二进制安全描述符，
/// 在 `Drop` 时自动通过 `LocalFree` 释放。
///
/// 仅限 `filesearch-winfs` 内部安全描述符构造使用。
pub(crate) struct OwnedSecurityDescriptor {
    /// `LocalAlloc` 分配的自相对二进制安全描述符原始指针，非空。
    pub(crate) ptr: *mut c_void,
}

impl OwnedSecurityDescriptor {
    /// 解析 SDDL 字符串并构造 [`OwnedSecurityDescriptor`]。
    ///
    /// 参数：`sddl` 为合法 Win32 SDDL 文本。
    /// 失败时返回 [`WinError`]。
    pub(crate) fn from_sddl(sddl: &str) -> Result<Self, WinError> {
        let wide = to_wide_nul(sddl);
        let mut descriptor: *mut c_void = ptr::null_mut();
        // SAFETY: `wide` 以 NUL 结尾；成功后 `descriptor` 为 `LocalAlloc` 分配的自相对描述符，
        // 由本结构体 `Drop` 负责释放。
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 || descriptor.is_null() {
            return Err(last_error(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW",
            ));
        }
        Ok(Self { ptr: descriptor })
    }

    /// 移交底层原始指针所有权（调用方须负责随后调用 `LocalFree`）。
    pub(crate) fn into_raw(mut self) -> *mut c_void {
        let ptr = self.ptr;
        self.ptr = ptr::null_mut();
        ptr
    }
}

impl Drop for OwnedSecurityDescriptor {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` 由 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配，
            // 文档规定必须以 `LocalFree` 释放。
            unsafe {
                LocalFree(self.ptr);
            }
        }
    }
}
