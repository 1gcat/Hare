//! 插件包共享限额常量与纯同步路径/归档条目校验。
//!
//! 统一为 `plugin-host`、`plugin_installer` 与 `hare-cli` 提供单点权威实现，
//! 不引入 `tokio` 或 `zip` crate 依赖。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

/// Zip 归档允许的最大条目数量上限（防海量空条目 Zip Bomb）。
pub const MAX_ZIP_ENTRIES: usize = 2_000;
/// `manifest.toml` 与 `gpui-shell.json` 允许读取的最大字节上限（256 KiB）。
pub const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
/// Zip 解压/目录校验单文件实测最大字节上限（64 MiB，不信任归档头声明值）。
pub const MAX_SINGLE_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Zip 解压/目录校验全包实测总字节上限（256 MiB，不信任归档头声明值）。
pub const MAX_TOTAL_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;
/// 插件图标文件载荷大小上限（1 MiB）。
pub const MAX_ICON_BYTES: u64 = 1024 * 1024;

/// Windows DOS 保留设备名列表（不区分大小写，用于跨平台安全拦截）。
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 判定路径分段是否命中 Windows 保留设备名（`CON`/`PRN`/`AUX`/`NUL`/`COM1..9`/`LPT1..9`，含点前尾随空格如 `CON .txt`）。
///
/// 参数：`segment` - 待检测的单个路径段名称。
/// 返回：命中保留设备名返回 `true`，否则返回 `false`。
pub fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).trim_end();
    WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

/// 将 `Path` 规范化为统一 `/` 分隔的字符串。
///
/// 参数：`path` - 输入路径切片。
/// 返回：将 `\` 替换为 `/` 后的 UTF-8 有损字符串。
pub fn path_to_slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// 词法校验插件包内相对子路径安全性并返回规范化 `PathBuf`（不访问文件系统）。
///
/// 拒绝空串、`.`/`./`、控制字符、冒号（盘符或 NTFS ADS）、绝对路径、`..`、
/// 段尾点或空格及 Windows 保留设备名。
///
/// 参数：`relative` - 待校验的相对路径字符串。
/// 返回：安全的相对 `PathBuf`；任一安全约束不满足返回错误说明 `Err(String)`。
pub fn validate_relative_package_path(relative: &str) -> Result<PathBuf, String> {
    if relative.trim().is_empty() {
        return Err("path must not be empty".into());
    }
    if relative.chars().any(|c| c.is_control()) {
        return Err(format!("control character in path: {relative}"));
    }
    if relative.contains(':') {
        return Err(format!(
            "drive prefix or NTFS ADS ':' not allowed in path: {relative}"
        ));
    }
    let normalized = relative.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(format!("absolute path not allowed: {relative}"));
    }

    let mut safe_path = PathBuf::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(format!("parent-dir traversal not allowed: {relative}"));
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(format!(
                "trailing dot or space not allowed in path segment: {segment}"
            ));
        }
        if is_windows_reserved_name(segment) {
            return Err(format!(
                "Windows reserved device name not allowed: {segment}"
            ));
        }
        safe_path.push(segment);
    }

    if safe_path.as_os_str().is_empty() {
        return Err(format!("path '{relative}' must point to a file or subpath"));
    }
    for comp in safe_path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(format!("unsafe path component in: {relative}"));
        }
    }
    Ok(safe_path)
}

/// 查找归档条目列表的公共单层包装根目录前缀。
///
/// 例如所有条目均位于 `my-plugin/` 下时返回 `Some("my-plugin")`；
/// 若条目位于根目录、存在多个顶层目录、或首段为 `.` / `..` / 保留名 / 含冒号等非法前缀则返回 `None`。
///
/// 参数：`names` - 归档内全部条目原始名称切片。
/// 返回：公共单层目录前缀（不含尾部 `/`），不存在统一单层前缀时返回 `None`。
pub fn find_single_root_prefix<S: AsRef<str>>(names: &[S]) -> Option<String> {
    let first = names.first()?.as_ref().replace('\\', "/");
    let idx = first.find('/')?;
    let first_dir = &first[..idx];
    if first_dir.is_empty()
        || first_dir == "."
        || first_dir == ".."
        || first_dir.contains(':')
        || first_dir.chars().any(|c| c.is_control())
        || first_dir.ends_with('.')
        || first_dir.ends_with(' ')
        || is_windows_reserved_name(first_dir)
    {
        return None;
    }

    let prefix_with_slash = format!("{first_dir}/");
    for name in &names[1..] {
        let normalized = name.as_ref().replace('\\', "/");
        if normalized != first_dir && !normalized.starts_with(&prefix_with_slash) {
            return None;
        }
    }
    Some(first_dir.to_string())
}

/// 剥离单层公共根目录前缀并执行归档条目路径安全校验。
///
/// 若条目本身即为公共根目录或 `.`/`./` 等空等效目录条目，返回 `Ok(None)`（调用方可跳过）；
/// 否则返回 `(安全相对路径, ASCII 小写 '/' 分隔去重键)`。
///
/// 参数：`raw_name` - 归档内原始条目名；`root_prefix` - 由 [`find_single_root_prefix`] 探测的单层前缀。
/// 返回：安全条目映射或 `Ok(None)`；遇到控制字符、ADS 冒号、绝对路径、`..` 穿越或保留名返回 `Err(String)`。
pub fn normalize_archive_entry_path(
    raw_name: &str,
    root_prefix: Option<&str>,
) -> Result<Option<(PathBuf, String)>, String> {
    if raw_name.chars().any(|c| c.is_control()) || raw_name.contains(':') {
        return Err(format!(
            "invalid path characters or NTFS ADS in archive entry: {raw_name}"
        ));
    }
    let normalized_name = raw_name.replace('\\', "/");
    if normalized_name.starts_with('/') {
        return Err(format!("absolute path not allowed in archive: {raw_name}"));
    }

    let relative = match root_prefix.filter(|p| !p.is_empty()) {
        Some(prefix) => {
            let prefix_with_slash = format!("{prefix}/");
            if normalized_name == prefix {
                return Ok(None);
            }
            normalized_name
                .strip_prefix(&prefix_with_slash)
                .unwrap_or(normalized_name.as_str())
        }
        None => normalized_name.as_str(),
    };

    let trimmed = relative.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.split('/').all(|seg| seg.is_empty() || seg == ".") {
        return Ok(None);
    }

    let rel_path = validate_relative_package_path(trimmed)?;
    let canonical_key = path_to_slash(&rel_path).to_ascii_lowercase();
    Ok(Some((rel_path, canonical_key)))
}

/// 扫描 zip 中央目录（Central Directory）记录总数，拦截被 `ZipArchive` 内部 `IndexMap`
/// 静默折叠的完全重名条目及超过 [`MAX_ZIP_ENTRIES`] 的中央目录炸弹（纯 `std::io` 实现，零 `zip` crate 依赖）。
///
/// 参数：`reader` - 支持读取与定位的 zip 字节流；`cd_start` - 中央目录起始偏移；`unique_len` - 去重后的条目数量。
/// 返回：记录数与 `unique_len` 一致且不超限返回 `Ok(())`；发现重名、超限或读取失败返回 `Err(String)`。
pub fn verify_zip_central_directory<R: Read + Seek>(
    reader: &mut R,
    cd_start: u64,
    unique_len: usize,
) -> Result<(), String> {
    reader
        .seek(SeekFrom::Start(cd_start))
        .map_err(|e| format!("failed to seek zip central directory: {e}"))?;

    let mut cd_count: usize = 0;
    let mut header = [0u8; 46];
    loop {
        let mut sig = [0u8; 4];
        match reader.read_exact(&mut sig) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => {
                return Err(format!(
                    "failed to read zip central directory signature: {e}"
                ));
            }
        }
        if &sig != b"PK\x01\x02" {
            break;
        }
        cd_count = cd_count.saturating_add(1);
        if cd_count > MAX_ZIP_ENTRIES {
            return Err(format!(
                "zip central directory contains more than {MAX_ZIP_ENTRIES} entries"
            ));
        }
        header[..4].copy_from_slice(&sig);
        reader
            .read_exact(&mut header[4..])
            .map_err(|e| format!("failed to read zip central directory header: {e}"))?;
        let fname_len = u16::from_le_bytes([header[28], header[29]]) as i64;
        let extra_len = u16::from_le_bytes([header[30], header[31]]) as i64;
        let comment_len = u16::from_le_bytes([header[32], header[33]]) as i64;
        reader
            .seek(SeekFrom::Current(fname_len + extra_len + comment_len))
            .map_err(|e| format!("failed to skip zip central directory variable fields: {e}"))?;
    }

    if cd_count != unique_len {
        return Err(format!(
            "duplicate entries detected in zip central directory ({cd_count} records vs {unique_len} unique)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn package_path_validation_rejects_traversal_reserved_names_and_ads() {
        // 拒绝穿越、绝对路径、Windows 保留设备名、ADS 冒号、尾随点/空格与空路径
        for bad in [
            "../x",
            "sub/../x",
            "/etc/passwd",
            "\\Windows\\System32",
            "C:\\evil.exe",
            "foo:bar",
            "bin/evil.txt:ads",
            "CON",
            "con",
            "NUL.txt",
            "CON .txt",
            "sub/LPT1.log",
            "file.",
            "file ",
            "",
            "   ",
            ".",
            "./",
            "bad\0name",
        ] {
            assert!(
                validate_relative_package_path(bad).is_err(),
                "非法路径 '{bad}' 必须被拒绝"
            );
        }

        // 合法相对路径规范化通过
        assert_eq!(
            validate_relative_package_path("./bin/plugin.exe").unwrap(),
            PathBuf::from("bin").join("plugin.exe")
        );
        assert_eq!(
            validate_relative_package_path("manifest.toml").unwrap(),
            PathBuf::from("manifest.toml")
        );

        assert!(is_windows_reserved_name("CON"));
        assert!(is_windows_reserved_name("NUL.txt"));
        assert!(is_windows_reserved_name("CON .txt"));
        assert!(!is_windows_reserved_name("console.txt"));

        // 正确检测并剥离单层公共根目录前缀
        let wrapped = vec![
            "my-plugin/".to_string(),
            "my-plugin/manifest.toml".to_string(),
            "my-plugin/bin/Plugin.exe".to_string(),
        ];
        let prefix = find_single_root_prefix(&wrapped);
        assert_eq!(prefix.as_deref(), Some("my-plugin"));

        assert_eq!(
            normalize_archive_entry_path("my-plugin/", prefix.as_deref()).unwrap(),
            None
        );
        assert_eq!(
            normalize_archive_entry_path("my-plugin/manifest.toml", prefix.as_deref()).unwrap(),
            Some((PathBuf::from("manifest.toml"), "manifest.toml".to_string()))
        );
        assert_eq!(
            normalize_archive_entry_path("my-plugin/bin/Plugin.exe", prefix.as_deref()).unwrap(),
            Some((
                PathBuf::from("bin").join("Plugin.exe"),
                "bin/plugin.exe".to_string()
            ))
        );

        // 非单一根目录或非法根目录前缀不剥离
        let multi = vec!["a/manifest.toml".to_string(), "b/other.txt".to_string()];
        assert_eq!(find_single_root_prefix(&multi), None);
        assert_eq!(find_single_root_prefix(&["CON/manifest.toml"]), None);
        assert_eq!(find_single_root_prefix(&["../evil/manifest.toml"]), None);
        assert_eq!(find_single_root_prefix(&["C:/manifest.toml"]), None);

        // 归档条目安全校验同样拦截穿越、绝对路径、保留名、ADS
        for bad_entry in ["../x", "/etc/passwd", "CON", "NUL.txt", "foo:bar"] {
            assert!(
                normalize_archive_entry_path(bad_entry, None).is_err(),
                "非法归档条目 '{bad_entry}' 必须被拒绝"
            );
        }

        // 校验共享常量存在且数值一致
        assert_eq!(MAX_ZIP_ENTRIES, 2_000);
        assert_eq!(MAX_MANIFEST_BYTES, 256 * 1024);
        assert_eq!(MAX_SINGLE_FILE_BYTES, 64 * 1024 * 1024);
        assert_eq!(MAX_TOTAL_EXTRACTED_BYTES, 256 * 1024 * 1024);
        assert_eq!(MAX_ICON_BYTES, 1024 * 1024);
    }
}
