// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 仅管理员可写文件的原子落盘模块。

use core::ptr;
use std::path::Path;

use windows_sys::Win32::Foundation::{ERROR_WRITE_FAULT, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, DeleteFileW, FILE_ATTRIBUTE_NORMAL, FlushFileBuffers,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, WriteFile,
};

use crate::error::{WinError, last_error};
use crate::util::{OwnedHandle, OwnedSecurityDescriptor, path_to_wide_nul};

/// 仅允许 `SYSTEM` 与 `Administrators` 完全控制、禁止父继承、所有用户只读的文件 SDDL。
const ADMIN_WRITE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;WD)";

/// 将完整字节切片分块（每块上限 `u32::MAX` 字节）循环写入底层回调；
/// 支持短写续写，并对 0 字节停滞写返回显式 [`ERROR_WRITE_FAULT`]（绝不读取陈旧 `GetLastError()`）。
///
/// 参数：`bytes` 为待写入字节切片；`write_chunk` 为单次块写入回调，返回本次实际写入字节数。
/// 返回：全部字节写入完成返回 `Ok(())`；底层返回错误或 0 字节停滞写返回 [`WinError`]。
fn write_all_chunks(
    mut bytes: &[u8],
    mut write_chunk: impl FnMut(&[u8]) -> Result<u32, WinError>,
) -> Result<(), WinError> {
    while !bytes.is_empty() {
        let chunk_len = bytes.len().min(u32::MAX as usize);
        let written = write_chunk(&bytes[..chunk_len])?;
        if written == 0 {
            return Err(WinError {
                code: ERROR_WRITE_FAULT,
                context: "WriteFile (config): zero bytes written",
            });
        }
        let advance = (written as usize).min(chunk_len);
        bytes = &bytes[advance..];
    }
    Ok(())
}

/// 将 `bytes` 原子写入受保护文件 `path`（所有用户可读，仅 `SYSTEM` 与 `Administrators` 可写）。
///
/// 通过同目录 `.new` 临时文件带受保护 DACL 新建、分块循环写入、刷盘并 `MoveFileExW` 原子替换实现；
/// 任何写入、刷盘或替换失败均先关闭独占句柄再清理 `.new` 临时文件，避免残留垃圾文件。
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
    if raw_file == INVALID_HANDLE_VALUE || raw_file.is_null() {
        return Err(last_error("CreateFileW (config)"));
    }
    let file = OwnedHandle(raw_file);

    let write_res = write_all_chunks(bytes, |chunk| {
        let mut written = 0u32;
        // SAFETY: `file.0` 存活可写，`chunk.len() <= u32::MAX` 且指向有效可读切片。
        let ok = unsafe {
            WriteFile(
                file.0,
                chunk.as_ptr(),
                chunk.len() as u32,
                &mut written,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(last_error("WriteFile (config)"))
        } else {
            Ok(written)
        }
    })
    .and_then(|()| {
        // SAFETY: `file.0` 为存活文件句柄。
        if unsafe { FlushFileBuffers(file.0) } == 0 {
            Err(last_error("FlushFileBuffers (config)"))
        } else {
            Ok(())
        }
    });

    // 先关闭独占句柄，再清理失败临时文件或执行原子替换。
    drop(file);
    if let Err(err) = write_res {
        // SAFETY: `wide_tmp` 以 NUL 结尾且文件句柄已关闭，移除未完成的 `.new` 临时文件。
        unsafe { DeleteFileW(wide_tmp.as_ptr()) };
        return Err(err);
    }

    // SAFETY: 两个路径均以 NUL 结尾。
    if unsafe {
        MoveFileExW(
            wide_tmp.as_ptr(),
            wide_path.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        let err = last_error("MoveFileExW (config)");
        // SAFETY: `wide_tmp` 以 NUL 结尾，清理未能原子替换的临时文件。
        unsafe { DeleteFileW(wide_tmp.as_ptr()) };
        return Err(err);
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

    #[test]
    fn write_all_chunks_handles_empty_short_writes_and_zero_byte_stall() {
        let mut calls = 0usize;
        write_all_chunks(&[], |_| {
            calls += 1;
            Ok(0)
        })
        .expect("empty slice succeeds without calls");
        assert_eq!(calls, 0);

        let mut sink = Vec::new();
        write_all_chunks(b"abcdefghij", |chunk| {
            let take = chunk.len().min(3);
            sink.extend_from_slice(&chunk[..take]);
            Ok(take as u32)
        })
        .expect("partial writes must loop until complete");
        assert_eq!(sink, b"abcdefghij");

        let err = write_all_chunks(b"data", |_| Ok(0))
            .expect_err("zero-byte write must return explicit error");
        assert_eq!(err.code, ERROR_WRITE_FAULT);
    }

    #[test]
    fn write_admin_only_cleans_up_temp_file_on_move_failure() {
        let scratch = Scratch::new("admin-cleanup");
        let target_is_dir = scratch.0.join("blocked.cfg");
        std::fs::create_dir(&target_is_dir).expect("create blocking dir");

        let err = write_admin_only(&target_is_dir, b"payload")
            .expect_err("replacing a directory with MoveFileExW must fail");
        assert_ne!(err.code, 0);
        assert!(
            !target_is_dir.with_extension("new").exists(),
            ".new temp file must be removed on failure"
        );
    }
}
