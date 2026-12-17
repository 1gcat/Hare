// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 加固版命名管道安全描述符构建模块。

use core::ffi::c_void;
use core::ptr;

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

use crate::error::WinfsError;
use crate::util::OwnedSecurityDescriptor;

/// 加固版命名管道 SDDL：`INTERACTIVE` + `Administrators` 读写 + Medium 强制完整性标签（阻断低完整性/AppContainer 沙箱）。
pub const PIPE_SDDL: &str = "D:(A;;GRGW;;;IU)(A;;GRGW;;;BA)S:(ML;;NW;;;ME)";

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_sd_grants_interactive_and_admins_with_medium_mandatory_label() {
        let sddl = PIPE_SDDL;
        assert!(sddl.contains("(A;;GRGW;;;IU)"));
        assert!(sddl.contains("(A;;GRGW;;;BA)"));
        assert!(sddl.contains("S:(ML;;NW;;;ME)"));
        assert!(!sddl.contains("AU")); // 禁止向宽泛的 Authenticated Users 授权
        let sd = create_hardened_pipe_sd().expect("SDDL must compile on Windows");
        assert!(!sd.attributes_ptr().is_null());
        drop(sd);
    }
}
