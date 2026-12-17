// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! NTFS `FSCTL_QUERY_FILE_LAYOUT` 批量文件元数据扫描封装模块。
//!
//! 仅返回原始输出字节页，记录布局解析由 `filesearch-core::layout` 负责。

use windows_sys::Win32::Foundation::ERROR_HANDLE_EOF;

use crate::error::WinError;
use crate::ioctl::{FSCTL_QUERY_FILE_LAYOUT, QueryFileLayoutInput, ioctl_in_bytes};
use crate::volume::VolumeHandle;

/// 请求新扫描轮次标志位（位于输入结构 `flags` 字段）。
const QUERY_FILE_LAYOUT_RESTART: u32 = 0x0000_0001;

/// 无过滤全卷枚举类型（`QUERY_FILE_LAYOUT_FILTER_TYPE_NONE`）。
const FILTER_TYPE_NONE: u32 = 0;

/// 分页执行全卷 `FSCTL_QUERY_FILE_LAYOUT`（NONE 过滤）。
///
/// 参数：`h` 为卷句柄，`flags` 为布局请求标志，`restart` 为 `true` 时开启新一轮扫描，`out` 为输出缓冲区。
/// 返回：`Some(写入字节数)`；扫至卷末（`ERROR_HANDLE_EOF`）返回 `Ok(None)`。
pub fn query_file_layout(
    h: &VolumeHandle,
    flags: u32,
    restart: bool,
    out: &mut [u8],
) -> Result<Option<usize>, WinError> {
    query_file_layout_raw(h, flags, restart, FILTER_TYPE_NONE, 0, [0, 0], out)
}

/// 底层可指定过滤参数的 `FSCTL_QUERY_FILE_LAYOUT` 调用，供驱动能力探测或全卷扫描底层复用。
///
/// 参数：`filter_type`、`filter_entry_count` 与 `filter` 透传至 `QueryFileLayoutInput`。
/// 返回：`Some(写入字节数)`；遇到 `ERROR_HANDLE_EOF` 返回 `Ok(None)`。
pub fn query_file_layout_raw(
    h: &VolumeHandle,
    flags: u32,
    restart: bool,
    filter_type: u32,
    filter_entry_count: u32,
    filter: [u64; 2],
    out: &mut [u8],
) -> Result<Option<usize>, WinError> {
    let input = QueryFileLayoutInput {
        filter_entry_count,
        flags: flags
            | if restart {
                QUERY_FILE_LAYOUT_RESTART
            } else {
                0
            },
        filter_type,
        reserved: 0,
        filter,
    };
    match ioctl_in_bytes(h.as_handle(), FSCTL_QUERY_FILE_LAYOUT, &input, out) {
        Ok(bytes) => Ok(Some(bytes as usize)),
        Err(ERROR_HANDLE_EOF) => Ok(None),
        Err(code) => Err(WinError {
            code,
            context: "FSCTL_QUERY_FILE_LAYOUT",
        }),
    }
}
