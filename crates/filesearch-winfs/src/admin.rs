// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 仅管理员可写文件的原子落盘模块。

use core::ptr;
use std::path::Path;

use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, DeleteFileW, FILE_ATTRIBUTE_NORMAL, FlushFileBuffers,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, WriteFile,
};

use crate::error::{WinError, last_error};
use crate::util::{OwnedHandle, OwnedSecurityDescriptor, path_to_wide_nul};

/// 仅允许 `SYSTEM` 与 `Administrators` 完全控制、禁止父继承、所有用户只读的文件 SDDL。
const ADMIN_WRITE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;WD)";

/// 将 `bytes` 原子写入受保护文件 `path`（所有用户可读，仅 `SYSTEM` 与 `Administrators` 可写）。
///
/// 通过同目录 `.new` 临时文件带受保护 DACL 新建、刷盘并 `MoveFileExW` 原子替换实现。
/// 参数：`path` 为目标文件路径，`bytes` 为完整写入内容。
/// 失败时返回 [`WinError`]。
pub fn write_admin_only(path: &Path, bytes: &[u8]) -> Result<(), WinError> {
    let tmp = path.with_extension("new");
    let wide_tmp = path_to_wide_nul(&tmp);
    let wide_path = path_to_wide_nul(path);
    let sd = OwnedSecurityDescriptor::from_sddl(ADMIN_WRITE_SDDL)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.ptr,
        bInheritHandle: 0,
    };

    // 先清理可能残余的旧临时文件，再以 `CREATE_NEW` 保证文件携带刚传入的新 DACL。
    // SAFETY: `wide_tmp` 以 NUL 结尾。
    unsafe { DeleteFileW(wide_tmp.as_ptr()) };
    // SAFETY: `wide_tmp` 以 NUL 结尾，`attributes` 在调用期间有效。
    let raw_file = unsafe {
        CreateFileW(
            wide_tmp.as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if raw_file == INVALID_HANDLE_VALUE {
        return Err(last_error("CreateFileW (config)"));
    }
    let file = OwnedHandle(raw_file);

    let mut written = 0u32;
    // SAFETY: `file.0` 存活可写，`bytes` 长度为有效可读字节数。
    if unsafe {
        WriteFile(
            file.0,
            bytes.as_ptr(),
            bytes.len() as u32,
            &mut written,
            ptr::null_mut(),
        )
    } == 0
        || written as usize != bytes.len()
    {
        return Err(last_error("WriteFile (config)"));
    }
    // SAFETY: `file.0` 为存活文件句柄。
    if unsafe { FlushFileBuffers(file.0) } == 0 {
        return Err(last_error("FlushFileBuffers (config)"));
    }
    drop(file);

    // SAFETY: 两个路径均以 NUL 结尾。
    if unsafe {
        MoveFileExW(
            wide_tmp.as_ptr(),
            wide_path.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(last_error("MoveFileExW (config)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Scratch, read_dacl_sddl};

    #[test]
    fn the_config_file_is_admin_write_only() {
        let scratch = Scratch::new("admin-file");
        let path = scratch.0.join("service.cfg");
        write_admin_only(&path, b"first\n").expect("write");
        write_admin_only(&path, b"index_attributes=1\n").expect("rewrite");
        assert_eq!(std::fs::read(&path).expect("read"), b"index_attributes=1\n");
        assert!(!path.with_extension("new").exists());
        assert_eq!(
            read_dacl_sddl(&path),
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;WD)"
        );
    }
}
