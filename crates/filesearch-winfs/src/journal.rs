// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! NTFS USN 变更日志 FSCTL 封装模块（查询/创建日志、MFT 全量枚举与增量追平读取）。
//!
//! 本模块仅返回原生字节缓冲区与结构化游标，绝不解析 USN 记录载荷（载荷解析归属 `filesearch-core`）。

use windows_sys::Win32::Foundation::ERROR_HANDLE_EOF;

use crate::error::WinError;
use crate::ioctl::{
    CreateUsnJournalData, FSCTL_CREATE_USN_JOURNAL, FSCTL_ENUM_USN_DATA,
    FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MftEnumDataV0,
    NtfsVolumeDataBuffer, ReadUsnJournalDataV0, UsnJournalDataV0, ioctl_in, ioctl_in_bytes,
    ioctl_out,
};
use crate::volume::VolumeHandle;

/// USN 日志正在被删除中（`ERROR_JOURNAL_DELETE_IN_PROGRESS`）。
pub const ERROR_JOURNAL_DELETE_IN_PROGRESS: u32 = 1178;
/// 卷上尚未激活 USN 日志（`ERROR_JOURNAL_NOT_ACTIVE`）。
pub const ERROR_JOURNAL_NOT_ACTIVE: u32 = 1179;
/// 请求的 `StartUsn` 已被日志覆盖回卷（`ERROR_JOURNAL_ENTRY_DELETED`），须触发全量重建。
pub const ERROR_JOURNAL_ENTRY_DELETED: u32 = 1181;

/// 存活 USN 日志的身份标识与有效游标边界（映射自 `USN_JOURNAL_DATA_V0`）。
///
/// 供 `filesearch-daemon` 引导与实时追平使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalInfo {
    /// 当前 USN 日志实例 ID。
    pub journal_id: u64,
    /// 日志中仍可读的首条记录 USN。
    pub first_usn: i64,
    /// 下一条待分配写入的 USN。
    pub next_usn: i64,
    /// 卷生命期内最小有效 USN。
    pub lowest_valid_usn: i64,
    /// 日志上限 USN。
    pub max_usn: i64,
    /// 日志最大容量（字节）。
    pub maximum_size: u64,
}

/// `FSCTL_QUERY_USN_JOURNAL` 的三态查询结果。
///
/// 供 `filesearch-daemon` 在引导与恢复阶段判定卷日志状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalQuery {
    /// USN 日志处于活跃可用状态，附带日志元数据。
    Active(JournalInfo),
    /// 卷上未开启 USN 日志（`ERROR_JOURNAL_NOT_ACTIVE`）。
    NotActive,
    /// USN 日志正在删除过程中（`ERROR_JOURNAL_DELETE_IN_PROGRESS`）。
    DeleteInProgress,
}

/// 查询卷当前 USN 日志状态（`FSCTL_QUERY_USN_JOURNAL`）。
///
/// 参数：`h` 为已打开的卷句柄。
/// 返回：活跃日志信息、未激活或正在删除状态；其他 Win32 错误返回 `Err(WinError)`。
pub fn query_usn_journal(h: &VolumeHandle) -> Result<JournalQuery, WinError> {
    let mut data = UsnJournalDataV0::default();
    match ioctl_out(h.as_handle(), FSCTL_QUERY_USN_JOURNAL, &mut data) {
        Ok(_) => Ok(JournalQuery::Active(JournalInfo {
            journal_id: data.usn_journal_id,
            first_usn: data.first_usn,
            next_usn: data.next_usn,
            lowest_valid_usn: data.lowest_valid_usn,
            max_usn: data.max_usn,
            maximum_size: data.maximum_size,
        })),
        Err(ERROR_JOURNAL_NOT_ACTIVE) => Ok(JournalQuery::NotActive),
        Err(ERROR_JOURNAL_DELETE_IN_PROGRESS) => Ok(JournalQuery::DeleteInProgress),
        Err(code) => Err(WinError {
            code,
            context: "FSCTL_QUERY_USN_JOURNAL",
        }),
    }
}

/// 估算 NTFS 卷 MFT 槽位总数（`mft_valid_data_length / bytes_per_file_record_segment`）。
///
/// 参数：`h` 为已打开的卷句柄。
/// 返回：预估 MFT 记录数（含空闲槽位），供索引预先分配列容量。
pub fn mft_record_count(h: &VolumeHandle) -> Result<u64, WinError> {
    let mut data = NtfsVolumeDataBuffer::default();
    ioctl_out(h.as_handle(), FSCTL_GET_NTFS_VOLUME_DATA, &mut data).map_err(|code| WinError {
        code,
        context: "FSCTL_GET_NTFS_VOLUME_DATA",
    })?;
    Ok(match data.bytes_per_file_record_segment {
        0 => 0,
        size => data.mft_valid_data_length.max(0) as u64 / u64::from(size),
    })
}

/// 创建或扩容卷上的 USN 变更日志（`FSCTL_CREATE_USN_JOURNAL`）。
///
/// 参数：`h` 为卷句柄，`maximum_size` 为日志最大字节数，`allocation_delta` 为分配增量。
/// 失败时返回 [`WinError`]。
pub fn create_usn_journal(
    h: &VolumeHandle,
    maximum_size: u64,
    allocation_delta: u64,
) -> Result<(), WinError> {
    let input = CreateUsnJournalData {
        maximum_size,
        allocation_delta,
    };
    ioctl_in(h.as_handle(), FSCTL_CREATE_USN_JOURNAL, &input)
        .map(|_| ())
        .map_err(|code| WinError {
            code,
            context: "FSCTL_CREATE_USN_JOURNAL",
        })
}

/// 分页枚举 MFT 记录原始缓冲区（`FSCTL_ENUM_USN_DATA`）。
///
/// 参数：`h` 为卷句柄，`start_file_reference_number` 为起始 FRN（首页传 `0`），`out` 为输出缓冲区。
/// 返回：`Some(写入字节数)`；遇到 `ERROR_HANDLE_EOF` 表示枚举结束返回 `Ok(None)`。
pub fn enum_usn_data(
    h: &VolumeHandle,
    start_file_reference_number: u64,
    out: &mut [u8],
) -> Result<Option<usize>, WinError> {
    let input = MftEnumDataV0 {
        start_file_reference_number,
        low_usn: 0,
        high_usn: i64::MAX,
    };
    match ioctl_in_bytes(h.as_handle(), FSCTL_ENUM_USN_DATA, &input, out) {
        Ok(bytes) => Ok(Some(bytes as usize)),
        Err(ERROR_HANDLE_EOF) => Ok(None),
        Err(code) => Err(WinError {
            code,
            context: "FSCTL_ENUM_USN_DATA",
        }),
    }
}

/// 读取一页 USN 变更记录原始缓冲区（`FSCTL_READ_USN_JOURNAL`）。
///
/// 参数：`start_usn` 为起始 USN，`journal_id` 为日志 ID，`reason_mask` 为事件掩码，
/// `bytes_to_wait_for` 为阻塞等待字节阈值（0 表示非阻塞），`out` 为输出缓冲区。
/// 返回：写入 `out` 的字节数（含前导 8 字节 next-USN 游标）。
pub fn read_usn_journal(
    h: &VolumeHandle,
    start_usn: i64,
    journal_id: u64,
    reason_mask: u32,
    bytes_to_wait_for: u64,
    out: &mut [u8],
) -> Result<usize, WinError> {
    let input = ReadUsnJournalDataV0 {
        start_usn,
        reason_mask,
        return_only_on_close: 0,
        timeout: 0,
        bytes_to_wait_for,
        usn_journal_id: journal_id,
    };
    ioctl_in_bytes(h.as_handle(), FSCTL_READ_USN_JOURNAL, &input, out)
        .map(|bytes| bytes as usize)
        .map_err(|code| WinError {
            code,
            context: "FSCTL_READ_USN_JOURNAL",
        })
}
