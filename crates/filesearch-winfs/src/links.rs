// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! NTFS 硬链接全集枚举模块（经 `FindFirstFileNameW` / `FindNextFileNameW` 返回原始 UTF-16 卷相对路径）。
//!
//! 本模块不解码非配对代理项（保留原始 UTF-16 单元切片交给 `filesearch-core` WTF-8 层处理）。

use core::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_HANDLE_EOF, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA,
    ERROR_TOO_MANY_LINKS, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NAME_NORMALIZED, FindClose, FindFirstFileNameW, FindNextFileNameW,
    GetFinalPathNameByHandleW, VOLUME_NAME_GUID,
};

use crate::error::{WinError, last_error};
use crate::file_stat::open_file_by_id;
use crate::util::OwnedHandle;
use crate::volume::VolumeHandle;

/// 硬链接路径初始缓冲区容量（UTF-16 单元数）。
const NAME_BUF_UNITS: usize = 512;
/// 硬链接遍历硬上限（NTFS 限制单文件 1024 链接），防止病态路径下死循环。
const MAX_LINKS: usize = 4096;

/// 枚举文件 `frn` 当前在卷上的全部硬链接路径（原始 UTF-16 卷相对路径 `\dir\name`，不含盘符）。
///
/// 参数：`volume` 为卷句柄，`frn` 为目标 64 位文件引用号。
/// 返回：
/// - `Ok(Some(links))`：完整枚举到的全部链接路径；
/// - `Ok(None)`：文件 ID 已不存在（`ERROR_INVALID_PARAMETER`），上层应跳过对账；
/// - `Err(WinError)`：其他错误或遍历中途失败（绝不返回半截链接集以免误删链接）。
pub fn link_paths(volume: &VolumeHandle, frn: u64) -> Result<Option<Vec<Vec<u16>>>, WinError> {
    // SAFETY: `volume.as_handle()` 为存活卷句柄；打开的句柄立即交由 `OwnedHandle` 管理。
    let raw = match unsafe { open_file_by_id(volume.as_handle(), frn) } {
        Ok(h) => h,
        Err(error) if error.code == ERROR_INVALID_PARAMETER => return Ok(None),
        Err(error) => return Err(error),
    };
    let file = OwnedHandle(raw);

    let anchor = final_path(file.0, VOLUME_NAME_GUID | FILE_NAME_NORMALIZED);
    drop(file);
    walk_links(&anchor?).map(Some)
}

/// 读取 `GetFinalPathNameByHandleW` 的以 NUL 结尾原始 UTF-16 路径。
fn final_path(file: HANDLE, flags: u32) -> Result<Vec<u16>, WinError> {
    // SAFETY: `file` 存活；首次传长度 0 获取所需缓冲长度。
    let needed = unsafe { GetFinalPathNameByHandleW(file, ptr::null_mut(), 0, flags) };
    if needed == 0 {
        return Err(last_error("GetFinalPathNameByHandleW"));
    }
    let mut buf = vec![0u16; needed as usize];
    // SAFETY: `buf` 已分配至少 `needed` 个 UTF-16 单元。
    let written = unsafe { GetFinalPathNameByHandleW(file, buf.as_mut_ptr(), needed, flags) };
    if written == 0 {
        return Err(last_error("GetFinalPathNameByHandleW"));
    }
    if written >= needed {
        return Err(WinError {
            code: ERROR_INSUFFICIENT_BUFFER,
            context: "GetFinalPathNameByHandleW",
        });
    }
    buf.truncate(written as usize + 1);
    Ok(buf)
}

/// 基于锚点路径枚举完整硬链接列表；任意一步失败均返回错误。
fn walk_links(anchor: &[u16]) -> Result<Vec<Vec<u16>>, WinError> {
    let mut buf = vec![0u16; NAME_BUF_UNITS];
    let find = loop {
        let mut len = buf.len() as u32;
        // SAFETY: `anchor` 以 NUL 结尾，`buf` 可写且 `len` 指定精确单元容量。
        let find = unsafe { FindFirstFileNameW(anchor.as_ptr(), 0, &mut len, buf.as_mut_ptr()) };
        if find != INVALID_HANDLE_VALUE {
            break find;
        }
        let error = last_error("FindFirstFileNameW");
        if error.code == ERROR_MORE_DATA && len as usize > buf.len() {
            buf = vec![0u16; len as usize];
        } else {
            return Err(error);
        }
    };
    let first = take_name(&buf);
    let walked = drain_links(first, &mut buf, |buf, len| {
        // SAFETY: `find` 为存活枚举句柄，`buf` 可写且容量通过 `len` 传入。
        if unsafe { FindNextFileNameW(find, len, buf.as_mut_ptr()) } != 0 {
            Ok(())
        } else {
            Err(last_error("FindNextFileNameW"))
        }
    });
    // SAFETY: `find` 由 `FindFirstFileNameW` 返回且在此精确关闭一次。
    unsafe {
        FindClose(find);
    }
    walked
}

/// 迭代收集首个链接之后的全部硬链接；仅 `ERROR_HANDLE_EOF` 视为完整结束。
fn drain_links(
    first: Vec<u16>,
    buf: &mut Vec<u16>,
    mut next: impl FnMut(&mut [u16], &mut u32) -> Result<(), WinError>,
) -> Result<Vec<Vec<u16>>, WinError> {
    let mut links = vec![first];
    loop {
        let mut len = buf.len() as u32;
        match next(buf, &mut len) {
            Ok(()) if links.len() == MAX_LINKS => {
                return Err(WinError {
                    code: ERROR_TOO_MANY_LINKS,
                    context: "FindNextFileNameW",
                });
            }
            Ok(()) => links.push(take_name(buf)),
            Err(e) if e.code == ERROR_HANDLE_EOF => return Ok(links),
            Err(e) if e.code == ERROR_MORE_DATA && len as usize > buf.len() => {
                *buf = vec![0; len as usize];
            }
            Err(e) => return Err(e),
        }
    }
}

fn take_name(buf: &[u16]) -> Vec<u16> {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    buf[..end].to_vec()
}

#[cfg(test)]
mod tests {
    use super::{MAX_LINKS, NAME_BUF_UNITS, drain_links, link_paths};
    use crate::error::WinError;
    use crate::test_support::{Scratch, frn_of, junction, own_info, volume_hint};
    use crate::util::{OwnedSecurityDescriptor, path_to_wide_nul};
    use std::path::Path;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_MORE_DATA, ERROR_TOO_MANY_LINKS,
    };

    fn names(links: &[Vec<u16>]) -> Vec<String> {
        links.iter().map(|n| String::from_utf16_lossy(n)).collect()
    }

    fn three_links(scratch: &Scratch) -> u64 {
        for dir in ["a", "b", "c"] {
            std::fs::create_dir(scratch.0.join(dir)).expect("create folder");
        }
        let first = scratch.0.join(r"a\f");
        std::fs::write(&first, b"x").expect("write");
        std::fs::hard_link(&first, scratch.0.join(r"b\f")).expect("hard link");
        std::fs::hard_link(&first, scratch.0.join(r"c\f")).expect("hard link");
        frn_of(&own_info(&first))
    }

    fn set_dacl(path: &Path, sddl: &str) {
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, SetFileSecurityW};

        let sd = OwnedSecurityDescriptor::from_sddl(sddl).expect("valid test SDDL");
        let wide = path_to_wide_nul(path);
        // SAFETY: `wide` 以 NUL 结尾，`sd.ptr` 为有效自相对安全描述符。
        let ok = unsafe { SetFileSecurityW(wide.as_ptr(), DACL_SECURITY_INFORMATION, sd.ptr) };
        assert_ne!(ok, 0, "SetFileSecurityW {}", path.display());
    }

    #[test]
    fn a_junction_walks_its_own_name() {
        let scratch = Scratch::new("links");
        let target = scratch.0.join("target");
        std::fs::create_dir(&target).expect("create target");
        let link = scratch.0.join("link");
        junction(&link, &target);

        let names = names(
            &link_paths(&volume_hint(&scratch.0), frn_of(&own_info(&link)))
                .expect("walk")
                .expect("a junction opens by ID as itself"),
        );
        let folder = scratch
            .0
            .file_name()
            .and_then(|n| n.to_str())
            .expect("folder name");
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].ends_with(&format!(r"\{folder}\link")), "{names:?}");
    }

    #[test]
    fn a_hard_linked_file_walks_every_name() {
        let scratch = Scratch::new("links-plain");
        let frn = three_links(&scratch);
        let mut names = names(
            &link_paths(&volume_hint(&scratch.0), frn)
                .expect("walk")
                .expect("a plain file opens by ID"),
        );
        names.sort();
        let tails: Vec<&str> = names.iter().map(|n| &n[n.len() - 4..]).collect();
        assert_eq!(tails, [r"\a\f", r"\b\f", r"\c\f"], "{names:?}");
    }

    #[test]
    fn a_deleted_file_reads_as_gone() {
        let scratch = Scratch::new("links-gone");
        let hint = volume_hint(&scratch.0);
        let path = scratch.0.join("f");
        std::fs::write(&path, b"x").expect("write");
        let frn = frn_of(&own_info(&path));
        std::fs::remove_file(&path).expect("delete");
        assert!(matches!(link_paths(&hint, frn), Ok(None)));

        std::fs::write(&path, b"x").expect("write");
        let live = frn_of(&own_info(&path));
        let other_sequence = live ^ (0x7F << 48);
        assert!(matches!(link_paths(&hint, other_sequence), Ok(None)));
    }

    #[test]
    fn an_unreadable_link_folder_fails_the_whole_walk() {
        let scratch = Scratch::new("links-denied");
        let frn = three_links(&scratch);
        let hint = volume_hint(&scratch.0);
        let order = names(&link_paths(&hint, frn).expect("walk").expect("opens"));
        let second = &order[1];
        let folder = scratch.0.join(&second[second.len() - 3..second.len() - 2]);
        set_dacl(&folder, "D:P(D;;0x80;;;WD)(A;OICI;FA;;;WD)");
        let walked = link_paths(&hint, frn);
        set_dacl(&folder, "D:(A;OICI;FA;;;WD)");
        assert!(
            matches!(walked, Err(ref e) if e.code == ERROR_ACCESS_DENIED),
            "{walked:?}"
        );
    }

    #[test]
    fn a_pending_delete_is_an_error_not_gone() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };

        let scratch = Scratch::new("links-pending");
        let path = scratch.0.join("f");
        std::fs::write(&path, b"x").expect("write");
        let frn = frn_of(&own_info(&path));
        let doomed = std::fs::OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(7)
            .open(&path)
            .expect("open for delete");
        let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        // SAFETY: `doomed` 以 DELETE 权限打开且 `info` 尺寸匹配 `FILE_DISPOSITION_INFO`。
        let ok = unsafe {
            SetFileInformationByHandle(
                doomed.as_raw_handle(),
                FileDispositionInfo,
                (&raw const info).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        assert_ne!(ok, 0, "SetFileInformationByHandle");
        let walked = link_paths(&volume_hint(&scratch.0), frn);
        drop(doomed);
        assert!(
            matches!(walked, Err(ref e) if e.code == ERROR_ACCESS_DENIED),
            "{walked:?}"
        );
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn fake_next(
        links: Vec<Vec<u16>>,
        end: u32,
    ) -> impl FnMut(&mut [u16], &mut u32) -> Result<(), WinError> {
        let mut at = 0;
        move |buf, len| {
            let Some(name) = links.get(at) else {
                return Err(WinError {
                    code: end,
                    context: "fake",
                });
            };
            if name.len() + 1 > buf.len() {
                *len = (name.len() + 1) as u32;
                return Err(WinError {
                    code: ERROR_MORE_DATA,
                    context: "fake",
                });
            }
            buf[..name.len()].copy_from_slice(name);
            buf[name.len()] = 0;
            at += 1;
            Ok(())
        }
    }

    #[test]
    fn the_end_of_the_walk_returns_every_link() {
        let mut buf = vec![0; NAME_BUF_UNITS];
        let links = fake_next(vec![wide(r"\b\f"), wide(r"\c\f")], ERROR_HANDLE_EOF);
        let walked = drain_links(wide(r"\a\f"), &mut buf, links).expect("walk");
        assert_eq!(walked, [wide(r"\a\f"), wide(r"\b\f"), wide(r"\c\f")]);
    }

    #[test]
    fn a_failure_part_way_fails_the_walk() {
        let mut buf = vec![0; NAME_BUF_UNITS];
        let links = fake_next(vec![wide(r"\b\f")], ERROR_ACCESS_DENIED);
        let walked = drain_links(wide(r"\a\f"), &mut buf, links);
        assert!(
            matches!(walked, Err(ref e) if e.code == ERROR_ACCESS_DENIED),
            "{walked:?}"
        );
    }

    #[test]
    fn a_long_name_grows_the_buffer_and_keeps_the_link() {
        let long = wide(&format!(r"\{}", "n".repeat(700)));
        let mut buf = vec![0; NAME_BUF_UNITS];
        let links = fake_next(vec![long.clone()], ERROR_HANDLE_EOF);
        let walked = drain_links(wide(r"\a\f"), &mut buf, links).expect("walk");
        assert_eq!(walked, [wide(r"\a\f"), long]);
    }

    #[test]
    fn more_data_that_does_not_grow_is_an_error_not_a_spin() {
        let mut buf = vec![0; NAME_BUF_UNITS];
        let mut calls = 0;
        let walked = drain_links(wide(r"\a\f"), &mut buf, |_, _| {
            calls += 1;
            Err(WinError {
                code: ERROR_MORE_DATA,
                context: "fake",
            })
        });
        assert!(matches!(walked, Err(ref e) if e.code == ERROR_MORE_DATA));
        assert_eq!(calls, 1);
    }

    #[test]
    fn more_links_than_the_cap_is_an_error() {
        let links = |n: usize| (1..n).map(|i| wide(&format!(r"\{i}"))).collect();
        let mut buf = vec![0; NAME_BUF_UNITS];
        let full = drain_links(
            wide(r"\0"),
            &mut buf,
            fake_next(links(MAX_LINKS), ERROR_HANDLE_EOF),
        )
        .expect("a walk at the cap");
        assert_eq!(full.len(), MAX_LINKS);
        let over = drain_links(
            wide(r"\0"),
            &mut buf,
            fake_next(links(MAX_LINKS + 1), ERROR_HANDLE_EOF),
        );
        assert!(matches!(over, Err(ref e) if e.code == ERROR_TOO_MANY_LINKS));
    }
}
