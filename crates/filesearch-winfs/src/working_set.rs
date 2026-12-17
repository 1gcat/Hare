// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 进程工作集一次性修剪与常驻内存固定模块。

use core::mem::{size_of, zeroed};

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Memory::SetProcessWorkingSetSizeEx;
use windows_sys::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, K32EmptyWorkingSet, PROCESS_MEMORY_COUNTERS,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::error::WinError;

const QUOTA_LIMITS_HARDWS_MIN_ENABLE: u32 = 0x0000_0001;
const QUOTA_LIMITS_HARDWS_MAX_DISABLE: u32 = 0x0000_0008;

/// 一次性将空闲/引导阶段残余页面修剪回系统备用列表（`K32EmptyWorkingSet`）。
///
/// 仅应在全量引导或重扫结束阶段调用一次，切勿周期性调用以免制造缺页抖动。
pub fn trim_working_set() -> Result<(), WinError> {
    // SAFETY: `GetCurrentProcess` 返回当前进程有效伪句柄。
    unsafe {
        if K32EmptyWorkingSet(GetCurrentProcess()) == 0 {
            return Err(WinError {
                code: GetLastError(),
                context: "K32EmptyWorkingSet",
            });
        }
    }
    Ok(())
}

/// 将当前进程工作集固定为硬性下限，同时显式禁用硬性上限（`QUOTA_LIMITS_HARDWS_MAX_DISABLE`）。
///
/// 防止内存压力下索引页被系统换出，同时避免上限触发主动置换；失败属可降级情形，调用方记录日志即可。
pub fn pin_working_set() -> Result<(), WinError> {
    // SAFETY: `GetCurrentProcess` 伪句柄及栈上 `counters` 均合法，仅作用于当前进程配额。
    unsafe {
        let process = GetCurrentProcess();

        let mut counters: PROCESS_MEMORY_COUNTERS = zeroed();
        counters.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(process, &mut counters, counters.cb) == 0 {
            return Err(WinError {
                code: GetLastError(),
                context: "GetProcessMemoryInfo",
            });
        }

        let floor = counters.WorkingSetSize;
        let ceiling = floor.saturating_mul(2);
        let flags = QUOTA_LIMITS_HARDWS_MIN_ENABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE;
        if SetProcessWorkingSetSizeEx(process, floor, ceiling, flags) == 0 {
            return Err(WinError {
                code: GetLastError(),
                context: "SetProcessWorkingSetSizeEx",
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::GetProcessWorkingSetSizeEx;

    #[test]
    fn maximum_is_disabled_so_the_index_is_never_capped() {
        const MAX_ENABLE: u32 = 0x0000_0004;
        assert_eq!(
            QUOTA_LIMITS_HARDWS_MAX_DISABLE & MAX_ENABLE,
            0,
            "a hard maximum must never be enabled: it would evict the index"
        );

        pin_working_set().expect("pinning the working set must succeed");

        let mut min = 0usize;
        let mut max = 0usize;
        let mut flags = 0u32;
        // SAFETY: 使用当前进程伪句柄与栈上有效输出变量查询工作集配额标志。
        let ok = unsafe {
            GetProcessWorkingSetSizeEx(GetCurrentProcess(), &mut min, &mut max, &mut flags)
        };
        assert_ne!(ok, 0, "GetProcessWorkingSetSizeEx failed");
        assert_ne!(flags & QUOTA_LIMITS_HARDWS_MIN_ENABLE, 0);
        assert_eq!(flags & MAX_ENABLE, 0);
    }
}
