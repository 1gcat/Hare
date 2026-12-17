// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 单元测试专用临时目录、目录联接与 SDDL 读取辅助模块（仅在 `#[cfg(all(windows, test))]` 编译）。

use core::ffi::c_void;
use core::mem::zeroed;
use core::ptr;
use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES, GetFileInformationByHandle,
};

use crate::util::path_to_wide_nul;
use crate::volume::VolumeHandle;

/// 临时测试根目录守卫，销毁时自动递归清理目录（不会跟随 NTFS Junction 进入目标目录）。
///
/// 仅限 `filesearch-winfs` 单元测试使用。
pub(crate) struct Scratch(
    /// 临时目录完整路径。
    pub(crate) PathBuf,
);

impl Scratch {
    /// 在系统临时目录中创建唯一测试目录。
    pub(crate) fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after 1970")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("hare-fs-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).expect("create scratch folder");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 创建指向 `target` 的 NTFS 目录联接（Junction），无需管理员权限即可在测试中运行。
pub(crate) fn junction(link: &Path, target: &Path) {
    let status = Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .stdout(Stdio::null())
        .status()
        .expect("run mklink");
    assert!(status.success(), "mklink /J {} failed", link.display());
}

/// 修改测试文件或目录的最后修改时间。
pub(crate) fn set_mtime(path: &Path, unix_secs: u64) {
    OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .expect("open for FILE_WRITE_ATTRIBUTES")
        .set_modified(UNIX_EPOCH + Duration::from_secs(unix_secs))
        .expect("set_modified");
}

/// 读取文件或重解析点自身的 `BY_HANDLE_FILE_INFORMATION`（不跟随重解析点）。
pub(crate) fn own_info(path: &Path) -> BY_HANDLE_FILE_INFORMATION {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .expect("open the record itself");
    // SAFETY: `info` 为栈上零初始化结构，在 `file` 存活期间读取。
    unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = zeroed();
        assert_ne!(
            GetFileInformationByHandle(file.as_raw_handle(), &mut info),
            0,
            "GetFileInformationByHandle"
        );
        info
    }
}

/// 提取 `BY_HANDLE_FILE_INFORMATION` 中的 64 位 FRN。
pub(crate) fn frn_of(info: &BY_HANDLE_FILE_INFORMATION) -> u64 {
    ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64
}

/// 提取 `BY_HANDLE_FILE_INFORMATION` 中按 `FileStat::mtime_ft` 格式打包的最后修改时间。
pub(crate) fn mtime_of(info: &BY_HANDLE_FILE_INFORMATION) -> i64 {
    ((info.ftLastWriteTime.dwHighDateTime as i64) << 32) | info.ftLastWriteTime.dwLowDateTime as i64
}

/// 打开指定测试目录作为 `OpenFileById` 卷提示句柄。
pub(crate) fn volume_hint(dir: &Path) -> VolumeHandle {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
        .expect("open the hint folder");
    VolumeHandle::from_file(file)
}

/// 读取文件或目录对象的 DACL 并格式化为 SDDL 字符串，用于测试断言权限收口结果。
pub(crate) fn read_dacl_sddl(path: &Path) -> String {
    let wide = path_to_wide_nul(path);
    let mut sd: *mut c_void = ptr::null_mut();
    // SAFETY: `wide` 以 NUL 结尾，仅查询 DACL 安全描述符并在下方 `LocalFree` 释放。
    let rc = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sd,
        )
    };
    assert_eq!(rc, 0, "GetNamedSecurityInfoW failed: {rc}");

    let mut text: *mut u16 = ptr::null_mut();
    // SAFETY: `sd` 为刚查询的描述符，输出 `text` 须以 `LocalFree` 释放。
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            ptr::null_mut(),
        )
    };
    assert_ne!(
        ok, 0,
        "ConvertSecurityDescriptorToStringSecurityDescriptorW failed"
    );

    // SAFETY: `text` 为以 NUL 结尾的宽字符 SDDL。
    let sddl = unsafe {
        let mut n = 0usize;
        while *text.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(core::slice::from_raw_parts(text, n))
    };
    // SAFETY: 释放上面由系统 API 分配的两块内存。
    unsafe {
        LocalFree(text.cast());
        LocalFree(sd);
    }
    sddl
}
