//! 文件条目图标请求映射策略模块。
//!
//! 仅由 `file_search` 插件消费：按目录、内嵌图标二进制、扩展名与无扩展名文件四类规则生成 [`IconRequest`]，
//! 避免为百万级普通文件重复抽取独立路径图标导致缓存与 Win32 Shell IO 膨胀。

use hare_plugin_api::services::IconRequest;
use std::path::Path;

/// 需要按完整路径提取内嵌图标或目标图标的扩展名列表（小写匹配）。
const PATH_ICON_EXTENSIONS: &[&str] = &["exe", "lnk", "ico", "url", "msi", "appref-ms"];

/// 根据文件条目路径与目录标志生成对应图标提取策略。
///
/// 策略（第 1 阶段锁定，纯路径与属性判断，不触碰文件系统）：
/// - 目录 → `IconRequest::Extension("folder")`（与平台层文件夹图标分支一致）
/// - 内嵌图标或快捷方式/安装包（`.exe` / `.lnk` / `.ico` / `.url` / `.msi` / `.appref-ms`，忽略大小写）→ `IconRequest::Path(full_path)`
/// - 其他含非空扩展名文件 → `IconRequest::Extension(".ext")`（小写点前缀）
/// - 无扩展名或尾缀空点普通文件 → `IconRequest::Extension("")`
///
/// 参数：`path` 为完整路径；`is_dir` 标识条目是否为目录。
/// 返回：对应的 [`IconRequest`]。
pub fn icon_for_entry(path: &Path, is_dir: bool) -> IconRequest {
    if is_dir {
        return IconRequest::Extension("folder".to_string());
    }

    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return IconRequest::Extension(String::new());
    };
    if ext.is_empty() {
        return IconRequest::Extension(String::new());
    }

    let ext_lower = ext.to_ascii_lowercase();
    if PATH_ICON_EXTENSIONS.contains(&ext_lower.as_str()) {
        IconRequest::Path(path.to_string_lossy().into_owned())
    } else {
        IconRequest::Extension(format!(".{ext_lower}"))
    }
}
