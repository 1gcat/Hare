//! Windows 系统信息提供器：DirectWrite 字体枚举、注册表 OS 版本读取与磁盘文件校验。

use std::collections::HashSet;
use std::fs::File;
use std::os::windows::io::AsRawHandle;

use hare_plugin_api::services::system::SystemInfoProvider;
use tracing::warn;
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteLocalizedStrings,
    DWRITE_FACTORY_TYPE_SHARED,
};
use windows::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_DISK};
use winreg::enums::HKEY_LOCAL_MACHINE;
use winreg::RegKey;

/// Windows 系统信息提供器实现。
///
/// 通过 DirectWrite 查询系统字体集合、从注册表读取 Windows 版本信息，
/// 并使用 `GetFileType` 判定文件句柄是否为普通磁盘文件。仅由 `windows_platform_services()` 装配并经 `PlatformServices` 暴露。
pub struct WindowsSystemInfoProvider;

impl Default for WindowsSystemInfoProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsSystemInfoProvider {
    /// 构造 Windows 系统信息提供器实例。
    /// 参数：无。
    /// 返回：`WindowsSystemInfoProvider`。
    pub fn new() -> Self {
        Self
    }
}

impl SystemInfoProvider for WindowsSystemInfoProvider {
    /// 枚举当前 Windows 系统已安装的字体家族名称。
    /// 参数：无。
    /// 返回：去重、非空且排序后的字体家族名称列表；DirectWrite 失败时记录告警并返回空列表。
    fn list_system_fonts(&self) -> Vec<String> {
        let mut fonts: Vec<String> = enumerate_directwrite_fonts().into_iter().collect();
        fonts.sort();
        fonts
    }

    /// 读取 Windows 操作系统详细版本信息（含 Windows 11 构建号修正）。
    /// 参数：无。
    /// 返回：成功时返回 `Some("Windows ...")`，注册表读取失败时返回 `None`。
    fn os_version(&self) -> Option<String> {
        let hk_common = RegKey::predef(HKEY_LOCAL_MACHINE);
        let key = hk_common
            .open_subkey("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion")
            .ok()?;
        let product_name: String = key
            .get_value("ProductName")
            .unwrap_or_else(|_| "Windows".to_string());
        let current_build: String = key
            .get_value("CurrentBuild")
            .unwrap_or_else(|_| String::new());
        let display_version: String = key
            .get_value("DisplayVersion")
            .unwrap_or_else(|_| String::new());

        let build_num: u32 = current_build.parse().unwrap_or(0);
        let mut os_name = product_name;

        if build_num >= 22000 {
            if os_name.contains("Windows 10") {
                os_name = os_name.replace("Windows 10", "Windows 11");
            } else if !os_name.contains("Windows 11") {
                os_name = format!("Windows 11 ({})", os_name);
            }
        }

        if !display_version.is_empty() {
            Some(format!(
                "{} {} (Build {})",
                os_name, display_version, current_build
            ))
        } else {
            Some(format!("{} (Build {})", os_name, current_build))
        }
    }

    /// 校验已打开文件句柄是否为磁盘普通文件（拒绝字符设备、命名管道与目录）。
    /// 参数：`file` - 已打开的标准库文件句柄。
    /// 返回：文件元数据为普通文件且 `GetFileType` 返回 `FILE_TYPE_DISK` 时返回 `true`。
    fn is_regular_disk_file(&self, file: &File) -> bool {
        if !file.metadata().map(|m| m.is_file()).unwrap_or(false) {
            return false;
        }
        let file_type = unsafe { GetFileType(HANDLE(file.as_raw_handle())) };
        file_type == FILE_TYPE_DISK
    }
}

/// 通过 DirectWrite 查询系统字体集合并返回去重、非空字体家族名集合。
/// 参数：无。
/// 返回：去重后的字体家族名称集合；DirectWrite 初始化或查询失败时记录告警并返回空集合。
fn enumerate_directwrite_fonts() -> HashSet<String> {
    let mut result = HashSet::new();
    let factory: IDWriteFactory = match unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) } {
        Ok(factory) => factory,
        Err(error) => {
            warn!("创建 DirectWrite 工厂失败，无法枚举系统字体: {error}");
            return result;
        }
    };

    let mut collection: Option<IDWriteFontCollection> = None;
    if let Err(error) = unsafe { factory.GetSystemFontCollection(&mut collection, true) } {
        warn!("获取 DirectWrite 系统字体集合失败: {error}");
        return result;
    }
    let Some(collection) = collection else {
        return result;
    };

    let family_count = unsafe { collection.GetFontFamilyCount() };
    for index in 0..family_count {
        let Ok(family) = (unsafe { collection.GetFontFamily(index) }) else {
            continue;
        };
        let Ok(names) = (unsafe { family.GetFamilyNames() }) else {
            continue;
        };
        if let Some(name) = pick_family_name(&names) {
            if !name.trim().is_empty() {
                result.insert(name);
            }
        }
    }

    result
}

/// 从字体家族的本地化名称表中挑选最合适的显示名。
///
/// 参数：`names` - DirectWrite 返回的字体家族本地化名称集合。
/// 返回：优先简体中文（`zh-cn`/`zh-hans`），其次任意 `zh-*` 中文区域，再次 `en-us`，
///       最后回退索引 0；名称表为空或读取失败时返回 `None`。
fn pick_family_name(names: &IDWriteLocalizedStrings) -> Option<String> {
    for locale in [w!("zh-cn"), w!("zh-hans")] {
        if let Some(index) = find_locale_index(names, locale) {
            if let Some(name) = read_localized_string(names, index) {
                return Some(name);
            }
        }
    }

    let count = unsafe { names.GetCount() };
    for index in 0..count {
        if read_locale_name(names, index).is_some_and(|locale| is_chinese_locale(&locale)) {
            if let Some(name) = read_localized_string(names, index) {
                return Some(name);
            }
        }
    }

    if let Some(index) = find_locale_index(names, w!("en-us")) {
        if let Some(name) = read_localized_string(names, index) {
            return Some(name);
        }
    }

    if count > 0 {
        return read_localized_string(names, 0);
    }
    None
}

/// 查找指定区域标签在本地化名称表中的索引。
///
/// 参数：`names` - 本地化名称集合；`locale` - BCP-47 区域标签（如 `zh-cn`）。
/// 返回：命中时返回对应索引，不存在或查询失败返回 `None`。
fn find_locale_index(names: &IDWriteLocalizedStrings, locale: PCWSTR) -> Option<u32> {
    let mut index = 0u32;
    let mut exists = BOOL(0);
    unsafe { names.FindLocaleName(locale, &mut index, &mut exists) }.ok()?;
    exists.as_bool().then_some(index)
}

/// 读取本地化名称表中指定索引对应的区域标签。
///
/// 参数：`names` - 本地化名称集合；`index` - 条目索引。
/// 返回：区域标签字符串；读取失败时返回 `None`。
fn read_locale_name(names: &IDWriteLocalizedStrings, index: u32) -> Option<String> {
    let length = unsafe { names.GetLocaleNameLength(index) }.ok()? as usize;
    let mut buffer = vec![0u16; length + 1];
    unsafe { names.GetLocaleName(index, &mut buffer) }.ok()?;
    Some(String::from_utf16_lossy(&buffer[..length]))
}

/// 读取本地化名称表中指定索引对应的字体显示名。
///
/// 参数：`names` - 本地化名称集合；`index` - 条目索引。
/// 返回：非空字体名称；空串或读取失败时返回 `None`。
fn read_localized_string(names: &IDWriteLocalizedStrings, index: u32) -> Option<String> {
    let length = unsafe { names.GetStringLength(index) }.ok()? as usize;
    if length == 0 {
        return None;
    }
    let mut buffer = vec![0u16; length + 1];
    unsafe { names.GetString(index, &mut buffer) }.ok()?;
    let text = String::from_utf16_lossy(&buffer[..length]);
    (!text.is_empty()).then_some(text)
}

/// 判断 BCP-47 区域标签是否属于中文区域（如 `zh`、`zh-CN`、`zh-Hant-TW`）。
///
/// 参数：`locale` - 区域标签字符串。
/// 返回：主语言子标签为 `zh`（忽略大小写）时返回 `true`。
fn is_chinese_locale(locale: &str) -> bool {
    locale
        .split(['-', '_'])
        .next()
        .is_some_and(|primary| primary.eq_ignore_ascii_case("zh"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_locale_matching_handles_bcp47_variants() {
        assert!(is_chinese_locale("zh"));
        assert!(is_chinese_locale("zh-CN"));
        assert!(is_chinese_locale("zh-Hans"));
        assert!(is_chinese_locale("ZH-Hant-TW"));
        assert!(!is_chinese_locale("en-US"));
        assert!(!is_chinese_locale("ja-JP"));
        assert!(!is_chinese_locale("zhx-CN"));
    }

    #[test]
    fn os_version_returns_windows_string() {
        let provider = WindowsSystemInfoProvider::new();
        let ver = provider.os_version().expect("Windows 注册表应可读出版本");
        assert!(ver.contains("Windows"), "期望包含 Windows，实际: {ver}");
        assert!(ver.contains("Build"), "期望包含 Build，实际: {ver}");
    }

    #[test]
    fn is_regular_disk_file_accepts_disk_file_and_rejects_nul_device() {
        let provider = WindowsSystemInfoProvider::new();
        let tmp = tempfile::NamedTempFile::new().expect("创建临时文件失败");
        assert!(
            provider.is_regular_disk_file(tmp.as_file()),
            "临时磁盘文件应返回 true"
        );

        let nul = File::open(r"\\.\NUL").expect("打开 NUL 设备失败");
        assert!(
            !provider.is_regular_disk_file(&nul),
            "NUL 字符设备句柄必须返回 false"
        );
    }
}
