// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 按 NTFS 文件引用号（FRN）读取文件大小、时间戳与属性信息模块。

use core::mem::{size_of, zeroed};
use core::ptr;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_DESCRIPTOR, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OpenFileById,
};

use crate::error::{WinError, last_error};
use crate::util::OwnedHandle;
use crate::volume::VolumeHandle;

/// 目录属性位（`FILE_ATTRIBUTE_DIRECTORY`）。
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// `FILE_ID_DESCRIPTOR` 中的 64 位 FRN 类型标识（`FileIdType`）。
const FILE_ID_TYPE_FILE: i32 = 0;

/// 单个文件的实时大小、时间戳与属性快照（由 `stat_file` 返回）。
///
/// 供 `filesearch-daemon` 增量刷新新建或变更文件的元数据。
pub struct FileStat {
    /// 文件逻辑字节大小（目录为 0）。
    pub size: u64,
    /// 最后修改时间（打包为 Windows `FILETIME` `i64`，单位 100ns）。
    pub mtime_ft: i64,
    /// 是否包含目录属性位。
    pub is_dir: bool,
    /// 创建时间（打包为 `FILETIME` `i64`）。
    pub ctime_ft: i64,
    /// 最后访问时间（打包为 `FILETIME` `i64`）。
    pub atime_ft: i64,
    /// 原生 `FILE_ATTRIBUTE_*` 属性掩码。
    pub attributes: u32,
}

/// 按 FRN 打开指定卷上文件自身（不跟随重解析点），供 `file_stat` 与 `links` 共用。
///
/// # Safety
/// `hint` 必须是与目标文件位于同一卷的存活文件/目录/卷句柄。
pub(crate) unsafe fn open_file_by_id(hint: HANDLE, frn: u64) -> Result<HANDLE, WinError> {
    let mut desc: FILE_ID_DESCRIPTOR = unsafe { zeroed() };
    desc.dwSize = size_of::<FILE_ID_DESCRIPTOR>() as u32;
    desc.Type = FILE_ID_TYPE_FILE;
    desc.Anonymous.FileId = frn as i64;

    // SAFETY: `desc` 已完整初始化，`hint` 合法性由调用方保证，返回有效句柄由调用方关闭。
    let handle = unsafe {
        OpenFileById(
            hint,
            &desc,
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(last_error("OpenFileById"));
    }
    Ok(handle)
}

fn pack_filetime(high: u32, low: u32) -> i64 {
    ((high as i64) << 32) | low as i64
}

/// 按 FRN 查询文件大小、日期与属性。
///
/// 参数：`volume` 为卷句柄，`frn` 为 64 位文件引用号。
/// 返回：若文件因已删除或短暂锁占用无法按 ID 打开则返回 `Ok(None)`（非致命）。
pub fn stat_file(volume: &VolumeHandle, frn: u64) -> Result<Option<FileStat>, WinError> {
    // SAFETY: `volume.as_handle()` 指向存活卷句柄；打开的 `file` 由 `OwnedHandle` 保证关闭。
    let Ok(raw) = (unsafe { open_file_by_id(volume.as_handle(), frn) }) else {
        return Ok(None);
    };
    let file = OwnedHandle(raw);

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    // SAFETY: `file.0` 为存活句柄，`info` 为栈上正确大小的输出结构体。
    if unsafe { GetFileInformationByHandle(file.0, &mut info) } == 0 {
        return Err(last_error("GetFileInformationByHandle"));
    }

    let size = ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64;
    let ft = |t: windows_sys::Win32::Foundation::FILETIME| {
        pack_filetime(t.dwHighDateTime, t.dwLowDateTime)
    };
    Ok(Some(FileStat {
        size,
        mtime_ft: ft(info.ftLastWriteTime),
        is_dir: info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        ctime_ft: ft(info.ftCreationTime),
        atime_ft: ft(info.ftLastAccessTime),
        attributes: info.dwFileAttributes,
    }))
}

#[cfg(test)]
mod tests {
    use super::stat_file;
    use crate::test_support::{
        Scratch, frn_of, junction, mtime_of, own_info, set_mtime, volume_hint,
    };

    #[test]
    fn a_junction_stats_as_itself() {
        let scratch = Scratch::new("stat");
        let target = scratch.0.join("target");
        std::fs::create_dir(&target).expect("create target");
        set_mtime(&target, 1_000_000_000);
        let link = scratch.0.join("link");
        junction(&link, &target);
        let dangling = scratch.0.join("dangling");
        junction(&dangling, &scratch.0.join("missing"));
        let hint = volume_hint(&scratch.0);

        for path in [&link, &dangling] {
            let own = own_info(path);
            let stat = stat_file(&hint, frn_of(&own))
                .expect("stat")
                .unwrap_or_else(|| panic!("{} opens by ID as itself", path.display()));
            assert!(stat.is_dir);
            assert_eq!(stat.mtime_ft, mtime_of(&own), "{}", path.display());
            assert_eq!(stat.attributes & 0x410, 0x410, "{}", path.display());
        }
        assert_ne!(mtime_of(&own_info(&link)), mtime_of(&own_info(&target)));
    }

    #[test]
    fn a_plain_file_stats_its_size_and_date() {
        let scratch = Scratch::new("stat-plain");
        let file = scratch.0.join("plain.txt");
        std::fs::write(&file, b"hello\n").expect("write");
        let own = own_info(&file);
        let stat = stat_file(&volume_hint(&scratch.0), frn_of(&own))
            .expect("stat")
            .expect("a plain file opens by ID");
        assert_eq!(
            (stat.size, stat.mtime_ft, stat.is_dir),
            (6, mtime_of(&own), false)
        );
        let ctime = ((own.ftCreationTime.dwHighDateTime as i64) << 32)
            | own.ftCreationTime.dwLowDateTime as i64;
        assert_eq!(stat.ctime_ft, ctime);
        assert_eq!(stat.attributes, own.dwFileAttributes);
    }
}
