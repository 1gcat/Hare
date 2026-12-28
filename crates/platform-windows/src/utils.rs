//! Windows 平台工具函数。

use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows::core::{PCWSTR, PWSTR};

/// COM 任务堆宽字符串守卫 — 析构时自动调用 `CoTaskMemFree` 释放 `PWSTR`。
///
/// 仅限 `platform-windows` crate 内使用，用于回收 `SHGetKnownFolderPath`、
/// `IShellItem::GetDisplayName` 等由 COM 任务分配器返回的字符串内存，避免泄漏。
pub(crate) struct CoTaskMemGuard(
    /// 由 COM 任务分配器分配的 UTF-16 宽字符串指针（可为空指针）。
    PWSTR,
);

impl CoTaskMemGuard {
    /// 接管由 COM 任务内存分配器分配的 `PWSTR` 所有权。
    /// 参数：`pwstr` - COM 分配的宽字符串指针。
    /// 返回：在析构时自动释放该指针的守卫。
    pub(crate) fn new(pwstr: PWSTR) -> Self {
        Self(pwstr)
    }

    /// 获取内部原始 `PWSTR` 指针（不转移所有权）。
    /// 参数：无。
    /// 返回：守卫持有的 `PWSTR` 指针。
    pub(crate) fn as_pwstr(&self) -> PWSTR {
        self.0
    }
}

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 指针由 COM 任务分配器分配，且由本守卫独占所有权，仅在此释放一次。
            unsafe {
                CoTaskMemFree(Some(self.0.0 as *const c_void));
            }
        }
    }
}

/// 将 COM 任务堆分配的 `PWSTR` 解码为 `String`，并在离开作用域时自动调用 `CoTaskMemFree` 释放。
/// 参数：`pwstr` - 由 COM API 返回的以 NUL 结尾 UTF-16 指针（可为空指针）。
/// 返回：成功返回 UTF-8 字符串（空指针返回空串）；UTF-16 含孤立代理项时返回 `FromUtf16Error`（内存仍会被释放）。
///
/// # Safety
/// `pwstr` 必须是由 COM 任务分配器分配的有效以 NUL 结尾的 UTF-16 指针或空指针，且此后不得再次释放。
pub(crate) unsafe fn pwstr_to_owned_and_free(
    pwstr: PWSTR,
) -> Result<String, std::string::FromUtf16Error> {
    let guard = CoTaskMemGuard::new(pwstr);
    if guard.as_pwstr().is_null() {
        return Ok(String::new());
    }
    // SAFETY: guard 在本函数返回前保持指针有效，调用方保证了指针指向有效 NUL 结尾 UTF-16 串。
    unsafe { guard.as_pwstr().to_string() }
}

/// 当前进程可执行文件所在目录（便携数据目录与打包资源目录均以此为基准）。
///
/// 直接取系统给出的 exe 路径，不做 `canonicalize`：部分卷（映射盘、虚拟文件系统）
/// 不支持最终路径规范化查询，规范化失败会把可用目录误判为不可用。
/// 参数：无。
/// 返回：exe 同级目录；取不到 exe 路径或无父目录时返回 None。
pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// 将路径转换为以 NUL 结尾的 Windows UTF-16 宽字符缓冲区。
/// 参数：`path` - 待转换的路径或字符串。
/// 返回：包含结尾 `0u16` 的 UTF-16 向量。
pub fn get_u16_vec<P: AsRef<Path>>(path: P) -> Vec<u16> {
    path.as_ref()
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 按 `ExpandEnvironmentStringsW` 实际写入字符数（含结尾 NUL）截断宽字符缓冲并解码为 UTF-8。
/// 参数：`buffer` - 接收展开结果的宽字符缓冲；`written_with_nul` - API 返回的写入长度（含结尾 NUL）。
/// 返回：不含尾部多余 NUL 的展开后字符串。
fn decode_expanded_wide_buffer(buffer: &[u16], written_with_nul: u32) -> String {
    let len = (written_with_nul as usize)
        .saturating_sub(1)
        .min(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

/// 使用 Windows API 展开字符串中的环境变量（如 `%SystemRoot%`）。
/// 参数：`input` - 可能包含 `%VAR%` 占位符的原始字符串。
/// 返回：展开成功返回 `Some(String)`；API 调用失败或缓冲不足返回 `None`。
pub fn expand_environment_variables(input: &str) -> Option<String> {
    unsafe {
        // 转换为 UTF-16
        let wide_input: Vec<u16> = OsStr::new(input)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // 首先获取需要的缓冲区大小
        let mut required_size =
            ExpandEnvironmentStringsW(PCWSTR::from_raw(wide_input.as_ptr()), None);

        if required_size == 0 {
            return None;
        }

        // 若两次调用之间环境变量变长，按新所需长度最多重试一次
        for _ in 0..2 {
            let mut buffer: Vec<u16> = vec![0; required_size as usize];
            let result =
                ExpandEnvironmentStringsW(PCWSTR::from_raw(wide_input.as_ptr()), Some(&mut buffer));

            if result == 0 {
                return None;
            }
            if result <= required_size {
                return Some(decode_expanded_wide_buffer(&buffer, result));
            }
            required_size = result;
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::CoTaskMemAlloc;

    /// 两次调用间隙环境变量缩短时，仅应解码 `result - 1` 长度，不得残留嵌入的 `\0`。
    #[test]
    fn decode_expanded_wide_buffer_truncates_to_actual_written_len() {
        let mut buf: Vec<u16> = "C:\\Bin".encode_utf16().collect();
        buf.extend_from_slice(&[0, 0, 0, 0]);
        let decoded = decode_expanded_wide_buffer(&buf, 7); // 6 chars + 1 NUL
        assert_eq!(decoded, "C:\\Bin");
        assert!(!decoded.contains('\0'));

        // 空串展开：written_with_nul = 1（仅含 NUL）
        assert_eq!(decode_expanded_wide_buffer(&[0, 0, 0], 1), "");
    }

    /// 展开真实 Windows 环境变量应返回有效路径且不含 NUL。
    #[test]
    fn expand_environment_variables_expands_system_root() {
        assert_eq!(expand_environment_variables(""), Some(String::new()));
        assert_eq!(
            expand_environment_variables("plain_text"),
            Some("plain_text".to_string())
        );

        let expanded =
            expand_environment_variables("%SystemRoot%\\System32").expect("应成功展开 SystemRoot");
        assert!(!expanded.contains('\0'));
        assert!(!expanded.contains("%SystemRoot%"));
        if let Ok(sys_root) = std::env::var("SystemRoot") {
            assert!(
                expanded
                    .to_ascii_lowercase()
                    .starts_with(&sys_root.to_ascii_lowercase()),
                "展开结果应以 SystemRoot 开头: {expanded}"
            );
        }
    }

    /// `pwstr_to_owned_and_free` 应正确解码 COM 任务堆字符串并释放内存，且安全处理空指针。
    #[test]
    fn pwstr_to_owned_and_free_decodes_and_frees_memory() {
        unsafe {
            assert_eq!(
                pwstr_to_owned_and_free(PWSTR::null()).expect("空指针应返回空串"),
                ""
            );

            let wide: Vec<u16> = "C:\\Users\\野兔".encode_utf16().chain(Some(0)).collect();
            let byte_len = wide.len() * std::mem::size_of::<u16>();
            let raw = CoTaskMemAlloc(byte_len) as *mut u16;
            assert!(!raw.is_null(), "CoTaskMemAlloc 应成功分配内存");
            std::ptr::copy_nonoverlapping(wide.as_ptr(), raw, wide.len());

            let decoded = pwstr_to_owned_and_free(PWSTR(raw)).expect("COM 宽字符串应解码为 UTF-8");
            assert_eq!(decoded, "C:\\Users\\野兔");
        }
    }
}
