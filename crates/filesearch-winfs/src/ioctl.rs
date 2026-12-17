// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! FSCTL 控制码、ioctl 输入/输出结构体及 `DeviceIoControl` 内部封装。
//!
//! 仅限 `filesearch-winfs` 内部（`journal`、`file_layout`）使用，不对外导出。
//! 本模块绝不解析返回的 USN/FILE_LAYOUT 记录载荷，所有载荷解释归属 `filesearch-core`。

use core::ffi::c_void;
use core::ptr;

use windows_sys::Win32::Foundation::{GetLastError, HANDLE};
use windows_sys::Win32::System::IO::DeviceIoControl;

const FILE_DEVICE_FILE_SYSTEM: u32 = 0x9;
const METHOD_BUFFERED: u32 = 0;
const METHOD_NEITHER: u32 = 3;
const FILE_ANY_ACCESS: u32 = 0;

/// Win32 `CTL_CODE` 宏等价计算：`(device << 16) | (access << 14) | (function << 2) | method`。
pub(crate) const fn ctl_code(device: u32, function: u32, method: u32, access: u32) -> u32 {
    (device << 16) | (access << 14) | (function << 2) | method
}

pub(crate) const FSCTL_ENUM_USN_DATA: u32 =
    ctl_code(FILE_DEVICE_FILE_SYSTEM, 44, METHOD_NEITHER, FILE_ANY_ACCESS);
pub(crate) const FSCTL_QUERY_USN_JOURNAL: u32 = ctl_code(
    FILE_DEVICE_FILE_SYSTEM,
    61,
    METHOD_BUFFERED,
    FILE_ANY_ACCESS,
);
pub(crate) const FSCTL_CREATE_USN_JOURNAL: u32 =
    ctl_code(FILE_DEVICE_FILE_SYSTEM, 57, METHOD_NEITHER, FILE_ANY_ACCESS);
pub(crate) const FSCTL_READ_USN_JOURNAL: u32 =
    ctl_code(FILE_DEVICE_FILE_SYSTEM, 46, METHOD_NEITHER, FILE_ANY_ACCESS);
pub(crate) const FSCTL_QUERY_FILE_LAYOUT: u32 = ctl_code(
    FILE_DEVICE_FILE_SYSTEM,
    157,
    METHOD_NEITHER,
    FILE_ANY_ACCESS,
);
pub(crate) const FSCTL_GET_NTFS_VOLUME_DATA: u32 = ctl_code(
    FILE_DEVICE_FILE_SYSTEM,
    25,
    METHOD_BUFFERED,
    FILE_ANY_ACCESS,
);

/// Win32 `MFT_ENUM_DATA_V0`，用作 `FSCTL_ENUM_USN_DATA` 输入参数。
///
/// 仅限 `filesearch-winfs::journal` 使用。
#[repr(C)]
#[allow(dead_code)] // #[repr(C)] Win32 ioctl 输入镜像结构体，字段由内核通过指针读取，Rust 侧不直接读取
pub(crate) struct MftEnumDataV0 {
    /// 枚举起始文件引用号（FRN）。
    pub start_file_reference_number: u64,
    /// USN 下界过滤值（通常为 0）。
    pub low_usn: i64,
    /// USN 上界过滤值（通常为 `i64::MAX`）。
    pub high_usn: i64,
}

/// Win32 `READ_USN_JOURNAL_DATA_V0`，用作 `FSCTL_READ_USN_JOURNAL` 输入参数。
///
/// 仅限 `filesearch-winfs::journal` 使用。
#[repr(C)]
#[allow(dead_code)] // #[repr(C)] Win32 ioctl 输入镜像结构体，字段由内核通过指针读取，Rust 侧不直接读取
pub(crate) struct ReadUsnJournalDataV0 {
    /// 起始 USN 游标。
    pub start_usn: i64,
    /// 关注的 `USN_REASON_*` 事件掩码。
    pub reason_mask: u32,
    /// 非零时仅在句柄关闭时返回事件；此处固定 0。
    pub return_only_on_close: u32,
    /// 等待超时（通常为 0 配合 `bytes_to_wait_for`）。
    pub timeout: u64,
    /// 阻塞等待至少积累的字节数；0 表示立即轮询返回。
    pub bytes_to_wait_for: u64,
    /// 目标 USN 日志实例 ID。
    pub usn_journal_id: u64,
}

/// Win32 `CREATE_USN_JOURNAL_DATA`，用作 `FSCTL_CREATE_USN_JOURNAL` 输入参数。
///
/// 仅限 `filesearch-winfs::journal` 使用。
#[repr(C)]
#[allow(dead_code)] // #[repr(C)] Win32 ioctl 输入镜像结构体，字段由内核通过指针读取，Rust 侧不直接读取
pub(crate) struct CreateUsnJournalData {
    /// USN 日志最大字节上限。
    pub maximum_size: u64,
    /// 日志增长或修剪步长（字节）。
    pub allocation_delta: u64,
}

/// Win32 `USN_JOURNAL_DATA_V0`，用作 `FSCTL_QUERY_USN_JOURNAL` 输出结构体。
///
/// 仅限 `filesearch-winfs::journal` 使用。
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // #[repr(C)] Win32 ioctl 输出镜像结构体，部分字段由内核填充但上层无需消费
pub(crate) struct UsnJournalDataV0 {
    /// 当前 USN 日志 ID。
    pub usn_journal_id: u64,
    /// 日志中仍保留的首条记录 USN。
    pub first_usn: i64,
    /// 下一条即将写入的 USN。
    pub next_usn: i64,
    /// 卷创建至今允许的最小有效 USN。
    pub lowest_valid_usn: i64,
    /// 日志允许达到的最大 USN。
    pub max_usn: i64,
    /// 日志配置上限（字节）。
    pub maximum_size: u64,
    /// 日志分配/回收增量（字节）。
    pub allocation_delta: u64,
}

/// Win32 `NTFS_VOLUME_DATA_BUFFER`，用作 `FSCTL_GET_NTFS_VOLUME_DATA` 输出结构体。
///
/// 仅限 `filesearch-winfs::journal` 读取 MFT 大小使用。
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // #[repr(C)] Win32 ioctl 输出镜像结构体，仅读取 MFT 记录估算相关字段
pub(crate) struct NtfsVolumeDataBuffer {
    /// 卷序列号。
    pub volume_serial_number: i64,
    /// 总扇区数。
    pub number_sectors: i64,
    /// 总簇数。
    pub total_clusters: i64,
    /// 空闲簇数。
    pub free_clusters: i64,
    /// 保留簇数。
    pub total_reserved: i64,
    /// 每扇区字节数。
    pub bytes_per_sector: u32,
    /// 每簇字节数。
    pub bytes_per_cluster: u32,
    /// 每个 MFT 文件记录段字节数。
    pub bytes_per_file_record_segment: u32,
    /// 每个 MFT 文件记录段占用簇数。
    pub clusters_per_file_record_segment: u32,
    /// MFT 有效数据长度（字节）。
    pub mft_valid_data_length: i64,
    /// MFT 起始 LCN。
    pub mft_start_lcn: i64,
    /// MFT 镜像起始 LCN。
    pub mft2_start_lcn: i64,
    /// MFT 保留区起始 LCN。
    pub mft_zone_start: i64,
    /// MFT 保留区结束 LCN。
    pub mft_zone_end: i64,
}

/// Win32 `QUERY_FILE_LAYOUT_INPUT`，用作 `FSCTL_QUERY_FILE_LAYOUT` 输入参数（32 字节严格匹配 `ntifs.h` 字段顺序）。
///
/// 仅限 `filesearch-winfs::file_layout` 使用。
#[repr(C)]
#[allow(dead_code)] // #[repr(C)] Win32 ioctl 输入镜像结构体，字段由内核通过指针读取，Rust 侧不直接读取
pub(crate) struct QueryFileLayoutInput {
    /// 过滤项对数（全卷 NONE 扫描须为 0）。
    pub filter_entry_count: u32,
    /// 请求标志位（含 `QUERY_FILE_LAYOUT_RESTART` 等）。
    pub flags: u32,
    /// 过滤类型（全卷扫描为 `QUERY_FILE_LAYOUT_FILTER_TYPE_NONE`）。
    pub filter_type: u32,
    /// 保留字段，必须为 0。
    pub reserved: u32,
    /// 16 字节过滤范围联合体（NONE 扫描置零）。
    pub filter: [u64; 2],
}

/// 发起一次同步 `DeviceIoControl`，成功返回写入字节数，失败立即捕获并返回 `GetLastError()` 错误码。
///
/// # Safety
/// `handle` 必须为存活设备句柄；`in_ptr`/`in_size` 须指向可读内存区，`out_ptr`/`out_size` 须指向可写内存区。
unsafe fn device_io_control(
    handle: HANDLE,
    control_code: u32,
    in_ptr: *const c_void,
    in_size: u32,
    out_ptr: *mut c_void,
    out_size: u32,
) -> Result<u32, u32> {
    let mut bytes_returned: u32 = 0;
    // SAFETY: 缓冲区与句柄合法性由调用方契约保证；同步调用不传入 OVERLAPPED，`bytes_returned` 为栈上有效变量。
    let ok = unsafe {
        DeviceIoControl(
            handle,
            control_code,
            in_ptr,
            in_size,
            out_ptr,
            out_size,
            &mut bytes_returned,
            ptr::null_mut(),
        )
    };
    if ok != 0 {
        Ok(bytes_returned)
    } else {
        // SAFETY: `GetLastError` 无前置条件，在系统调用失败后第一时间读取。
        Err(unsafe { GetLastError() })
    }
}

/// 传入类型化输入结构并接收原始字节缓冲区的 `DeviceIoControl` 调用（适用于 `METHOD_NEITHER` FSCTL）。
pub(crate) fn ioctl_in_bytes<In>(
    handle: HANDLE,
    control_code: u32,
    input: &In,
    out: &mut [u8],
) -> Result<u32, u32> {
    // SAFETY: `input` 指向栈上存活 `In`，`out` 为可写切片，`handle` 由调用方保持打开。
    unsafe {
        device_io_control(
            handle,
            control_code,
            ptr::from_ref(input).cast::<c_void>(),
            size_of::<In>() as u32,
            out.as_mut_ptr().cast::<c_void>(),
            out.len() as u32,
        )
    }
}

/// 传入类型化输入结构且无输出缓冲区的 `DeviceIoControl` 调用（如 `FSCTL_CREATE_USN_JOURNAL`）。
pub(crate) fn ioctl_in<In>(handle: HANDLE, control_code: u32, input: &In) -> Result<u32, u32> {
    // SAFETY: `input` 指向存活 `In`，输出指针为空且长度为 0，`handle` 由调用方保持打开。
    unsafe {
        device_io_control(
            handle,
            control_code,
            ptr::from_ref(input).cast::<c_void>(),
            size_of::<In>() as u32,
            ptr::null_mut(),
            0,
        )
    }
}

/// 无输入参数、接收类型化输出结构的 `DeviceIoControl` 调用（如 `FSCTL_QUERY_USN_JOURNAL`）。
pub(crate) fn ioctl_out<Out>(handle: HANDLE, control_code: u32, out: &mut Out) -> Result<u32, u32> {
    // SAFETY: `out` 为可写存活引用，输入为空，`handle` 由调用方保持打开。
    unsafe {
        device_io_control(
            handle,
            control_code,
            ptr::null(),
            0,
            ptr::from_mut(out).cast::<c_void>(),
            size_of::<Out>() as u32,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fsctl_codes_match_known_constants() {
        assert_eq!(FSCTL_ENUM_USN_DATA, 0x0009_00B3);
        assert_eq!(FSCTL_QUERY_USN_JOURNAL, 0x0009_00F4);
        assert_eq!(FSCTL_CREATE_USN_JOURNAL, 0x0009_00E7);
        assert_eq!(FSCTL_READ_USN_JOURNAL, 0x0009_00BB);
        assert_eq!(FSCTL_QUERY_FILE_LAYOUT, 0x0009_0277);
        assert_eq!(FSCTL_GET_NTFS_VOLUME_DATA, 0x0009_0064);
        assert_eq!(size_of::<NtfsVolumeDataBuffer>(), 96);
    }

    #[test]
    fn ctl_code_matches_macro_expansion() {
        assert_eq!(ctl_code(9, 44, 3, 0), (9 << 16) | (44 << 2) | 3);
        assert_eq!(ctl_code(0, 0, 0, 1), 1 << 14);
    }
}
