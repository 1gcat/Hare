// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! Windows 卷发现与所有权受控的卷设备句柄封装模块。

use core::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, GENERIC_READ, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW,
    FindNextVolumeW, FindVolumeClose, GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW,
    GetVolumePathNamesForVolumeNameW, OPEN_EXISTING,
};

use crate::error::{WinError, last_error};
use crate::util::{from_wide_nul, to_wide_nul};

/// Win32 `DRIVE_FIXED` 返回值，表示本地固定磁盘。
const DRIVE_FIXED: u32 = 3;

/// 单个 Windows 卷的分类探测信息，供 `filesearch-daemon` 筛选固定 NTFS 卷（`is_fixed && is_ntfs`）。
#[derive(Debug, Clone)]
pub struct VolumeInfo {
    /// 卷 GUID 路径（`\\?\Volume{GUID}\`，保留系统返回的尾部反斜杠）。
    pub guid_path: String,
    /// 挂载点列表（如 `["C:\\"]`；无盘符卷可能为空）。
    pub mounts: Vec<String>,
    /// 驱动器类型是否为固定磁盘（`GetDriveTypeW == DRIVE_FIXED`）。
    pub is_fixed: bool,
    /// 文件系统名称是否为 `"NTFS"`。
    pub is_ntfs: bool,
}

/// 通过 `FindFirstVolumeW` / `FindNextVolumeW` 枚举本机所有卷并分类。
///
/// 返回：卷信息列表（顺序由系统决定）；枚举 API 本身失败时返回 [`WinError`]。
pub fn enumerate_volumes() -> Result<Vec<VolumeInfo>, WinError> {
    let mut buf = [0u16; 260];
    // SAFETY: `buf` 提供 260 个宽字符槽位并与容量参数匹配。
    let find = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return Err(last_error("FindFirstVolumeW"));
    }

    let mut volumes = Vec::new();
    let mut error: Option<WinError> = None;
    loop {
        volumes.push(classify_volume(&buf));

        // SAFETY: `find` 为存活卷查找句柄，`buf` 容量已显式传入。
        if unsafe { FindNextVolumeW(find, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            // SAFETY: `GetLastError` 无前置条件，第一时间读取避免被覆写。
            let code = unsafe { GetLastError() };
            if code != ERROR_NO_MORE_FILES {
                error = Some(WinError {
                    code,
                    context: "FindNextVolumeW",
                });
            }
            break;
        }
    }

    // SAFETY: `find` 由本函数打开且在此精确关闭一次。
    unsafe { FindVolumeClose(find) };

    match error {
        Some(e) => Err(e),
        None => Ok(volumes),
    }
}

/// 根据 NUL 结尾的卷 GUID 路径缓冲区尽力探测卷属性；单卷查询失败时对应标志置为 `false`。
fn classify_volume(guid_wide: &[u16]) -> VolumeInfo {
    let guid_path = from_wide_nul(guid_wide);
    let guid_ptr = guid_wide.as_ptr();

    // SAFETY: `guid_ptr` 指向以 NUL 结尾的卷 GUID 路径。
    let drive_type = unsafe { GetDriveTypeW(guid_ptr) };
    let is_fixed = drive_type == DRIVE_FIXED;

    let mut fs_name = [0u16; 16];
    // SAFETY: `guid_ptr` 以 NUL 结尾，`fs_name` 容量已正确传入，其余输出指针允许为 null。
    let ok = unsafe {
        GetVolumeInformationW(
            guid_ptr,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    let is_ntfs = ok != 0 && from_wide_nul(&fs_name) == "NTFS";

    let mounts = query_mount_points(guid_ptr);

    VolumeInfo {
        guid_path,
        mounts,
        is_fixed,
        is_ntfs,
    }
}

/// 查询卷的所有挂载点路径（盘符或挂载目录），失败时返回空列表。
fn query_mount_points(guid_ptr: *const u16) -> Vec<String> {
    let mut buf = vec![0u16; 260];
    let mut needed: u32 = 0;
    // SAFETY: `guid_ptr` 以 NUL 结尾，`buf` 可写，`needed` 为有效输出参数。
    let ok = unsafe {
        GetVolumePathNamesForVolumeNameW(guid_ptr, buf.as_mut_ptr(), buf.len() as u32, &mut needed)
    };
    if ok == 0 {
        // SAFETY: `GetLastError` 无前置条件。
        if unsafe { GetLastError() } != ERROR_MORE_DATA {
            return Vec::new();
        }
        buf = vec![0u16; needed as usize];
        // SAFETY: 缓冲区已按系统返回的 `needed` 长度扩容。
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                guid_ptr,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Vec::new();
        }
    }
    split_multi_sz(&buf)
}

/// 解析双 NUL 结尾的 Win32 `MULTI_SZ` 字符串列表。
fn split_multi_sz(buf: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &c) in buf.iter().enumerate() {
        if c == 0 {
            if i == start {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[start..i]));
            start = i + 1;
        }
    }
    out
}

/// 持有 Win32 卷设备句柄，在 `Drop` 时自动调用 `CloseHandle` 释放。
///
/// 供 `journal`、`file_layout`、`links`、`file_stat`、`device_notify` 及 `filesearch-daemon` 使用。
pub struct VolumeHandle(
    /// 原生 Win32 卷设备或测试目录提示句柄，由本结构体独占所有权。
    HANDLE,
);

impl VolumeHandle {
    /// 返回底层 Win32 `HANDLE` 整数表示（用于诊断或 FFI）。
    pub fn raw(&self) -> isize {
        self.0 as isize
    }

    /// 返回内部原生 `HANDLE`，供本 crate 各 FSCTL 封装使用。
    pub(crate) fn as_handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for VolumeHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` 由 `CreateFileW`（或测试辅助）创建并由本结构体独占，精确关闭一次。
        unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: Win32 HANDLE 为进程级内核对象句柄，无线程亲和性，可安全迁移至后台追平线程；
// 不实现 `Sync` 以防止同一句柄上并发发起同步 `DeviceIoControl`。
unsafe impl Send for VolumeHandle {}

#[cfg(test)]
impl VolumeHandle {
    /// 测试辅助：接管已打开目录 `File` 作为 `OpenFileById` 卷提示句柄。
    pub(crate) fn from_file(file: std::fs::File) -> Self {
        use std::os::windows::io::IntoRawHandle;
        VolumeHandle(file.into_raw_handle() as HANDLE)
    }
}

/// 按卷 GUID 路径打开可用于 FSCTL 调用的卷设备句柄（自动剥离尾部反斜杠以避免打开根目录）。
///
/// 参数：`guid_path` 为 [`enumerate_volumes`] 返回的 `\\?\Volume{GUID}\` 路径。
/// 返回：成功返回 [`VolumeHandle`]；权限不足（如 `ERROR_ACCESS_DENIED`）时返回 [`WinError`]。
pub fn open_volume(guid_path: &str) -> Result<VolumeHandle, WinError> {
    let trimmed = guid_path.strip_suffix('\\').unwrap_or(guid_path);
    let wide = to_wide_nul(trimmed);
    // SAFETY: `wide` 为以 NUL 结尾的设备路径，不传安全属性与模板句柄。
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(last_error("CreateFileW (open_volume)"));
    }
    Ok(VolumeHandle(handle))
}

/// 查询卷总容量（字节），支持无盘符卷 GUID 路径，用于按卷大小配置 USN 日志容量。
///
/// 参数：`guid_path` 为卷 GUID 路径（需含尾部反斜杠或完整根路径）。
/// 返回：卷总字节数；失败时返回 [`WinError`]。
pub fn volume_total_bytes(guid_path: &str) -> Result<u64, WinError> {
    let wide = to_wide_nul(guid_path);
    let mut total: u64 = 0;
    // SAFETY: `wide` 以 NUL 结尾，`total` 为有效输出变量，其余可选指针为 null。
    let ok =
        unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), ptr::null_mut(), &mut total, ptr::null_mut()) };
    if ok == 0 {
        return Err(last_error("GetDiskFreeSpaceExW"));
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::{enumerate_volumes, split_multi_sz};

    #[test]
    fn enumerate_volumes_succeeds() {
        let volumes = enumerate_volumes().expect("enumerate_volumes should succeed");
        for v in &volumes {
            assert!(!v.guid_path.is_empty());
        }
    }

    #[test]
    fn split_multi_sz_parses_double_null_list() {
        let wide: Vec<u16> = "C:\\\u{0}X:\\\u{0}\u{0}".encode_utf16().collect();
        assert_eq!(
            split_multi_sz(&wide),
            vec!["C:\\".to_string(), "X:\\".to_string()]
        );
    }
}
