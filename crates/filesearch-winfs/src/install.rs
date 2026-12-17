// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 服务重启延迟删除模块。

use core::ptr;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};

use crate::error::{WinError, last_error};
use crate::util::path_to_wide_nul;

/// 标记文件或空目录在下次系统重启时删除（`MOVEFILE_DELAY_UNTIL_REBOOT`，需提权运行）。
///
/// 参数：`path` 为待延迟清理的文件或空目录路径。
/// 失败时返回 [`WinError`]。
pub fn remove_at_reboot(path: &Path) -> Result<(), WinError> {
    let wide = path_to_wide_nul(path);
    // SAFETY: `wide` 以 NUL 结尾，目标路径传 null 表示删除 `wide`。
    if unsafe { MoveFileExW(wide.as_ptr(), ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) } == 0 {
        return Err(last_error("MoveFileExW (delete at restart)"));
    }
    Ok(())
}
