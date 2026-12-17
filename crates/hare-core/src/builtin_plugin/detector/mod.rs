//! 查询形态检测插件（内置）——把"输入看起来像路径/网址"变成第一候选项智能触发条目。
//!
//! 两个检测器通过声明式 `MatchRule::Regex` 粗筛 + `Plugin::match_candidate` 精判直接进入
//! 默认搜索结果列表，点击或按 Enter 以 `TriggerActionBehavior::Direct` 无状态直执行：
//! - `path-detect`：盘符绝对路径 / UNC / Unix 绝对与家目录 / 相对路径 / 环境变量形态 → 打开目标或打开所在文件夹；
//! - `url-detect`：带 scheme（`Strict`）或可配置的裸域名（经 `tier_override` 降为 `Ambiguous`）→ 用默认浏览器打开。

pub mod path_detect;
pub mod url_detect;

/// 归一化检测器输入：去首尾空白，并剥离成对的外层双引号。
///
/// 使用范围：供 `path_detect` / `url_detect` 的 `match_candidate` 与 `execute_action` 复用。
/// 参数：`raw` - 用户原始输入。
/// 返回：有效归一化切片；空串、纯空白、空引号或单侧未闭合双引号返回 `None`。
pub(crate) fn normalize_detector_input(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let inner = rest.strip_suffix('"')?;
        if inner.trim().is_empty() {
            return None;
        }
        return Some(inner);
    }
    if trimmed.ends_with('"') {
        return None;
    }
    Some(trimmed)
}

#[cfg(test)]
mod tests {
    use super::normalize_detector_input;

    /// 普通输入去首尾空白；空串或纯空白返回 None。
    #[test]
    fn trims_whitespace_and_rejects_empty() {
        assert_eq!(normalize_detector_input("C:\\Users\\"), Some("C:\\Users\\"));
        assert_eq!(
            normalize_detector_input("  C:\\Program Files  "),
            Some("C:\\Program Files")
        );
        assert_eq!(normalize_detector_input(""), None);
        assert_eq!(normalize_detector_input("   "), None);
    }

    /// 成对双引号剥离外层引号；空引号或单侧未闭合双引号返回 None。
    #[test]
    fn strips_paired_quotes_and_rejects_unbalanced() {
        assert_eq!(
            normalize_detector_input("\"C:\\Program Files\""),
            Some("C:\\Program Files")
        );
        assert_eq!(
            normalize_detector_input("  \"/home/box/My Docs\"  "),
            Some("/home/box/My Docs")
        );
        assert_eq!(normalize_detector_input("\"C:\\Program Files"), None);
        assert_eq!(normalize_detector_input("https://example.com\""), None);
        assert_eq!(normalize_detector_input("C:\\Users\""), None);
        assert_eq!(normalize_detector_input("\"\""), None);
        assert_eq!(normalize_detector_input("\"   \""), None);
    }
}
