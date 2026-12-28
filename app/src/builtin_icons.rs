//! 内置插件主题自适应矢量图标（24×24 Lucide 线性风格，`currentColor` 自动适配浅/深色主题）。
//!
//! 职责：作为 6 个内置插件图标 SVG、ID 映射与浅/深色徽章透明度的唯一权威来源，
//! 供搜索主窗口（智能触发条目、`cmd-run` 命令结果行、`file-search` 状态行）
//! 与设置页插件列表共用，避免多处硬编码插件 ID 或复制样式参数。

use hare_core::builtin_plugin::detector::path_detect::PATH_DETECT_PLUGIN_ID;
use hare_core::builtin_plugin::detector::url_detect::URL_DETECT_PLUGIN_ID;
use hare_core::builtin_plugin::triggerable::calculator_plugin::CALCULATOR_PLUGIN_ID;
use hare_core::builtin_plugin::triggerable::cmd_run_plugin::CMD_RUN_PLUGIN_ID;
use hare_core::builtin_plugin::triggerable::file_search::FILE_SEARCH_PLUGIN_ID;
use hare_core::builtin_plugin::triggerable::translator::TRANSLATOR_PLUGIN_ID;

/// 文件搜索主图标矢量 SVG（折角文档 + 放大镜，`currentColor` 自动适配浅/深色主题）。
pub(crate) const FILE_SEARCH_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10 22H6a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h8l6 6v2"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><circle cx="15.5" cy="15.5" r="3.5"/><path d="m18 18 3 3"/></svg>"#;

/// 计算器主图标矢量 SVG（机身轮廓 + 顶部显示屏 + 按键点阵与竖键，`currentColor` 自动适配浅/深色主题）。
pub(crate) const CALCULATOR_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="16" height="20" x="4" y="2" rx="2"/><line x1="8" x2="16" y1="6" y2="6"/><line x1="16" x2="16" y1="14" y2="18"/><circle cx="8" cy="10" r="1" fill="currentColor" stroke="none"/><circle cx="12" cy="10" r="1" fill="currentColor" stroke="none"/><circle cx="16" cy="10" r="1" fill="currentColor" stroke="none"/><circle cx="8" cy="14" r="1" fill="currentColor" stroke="none"/><circle cx="12" cy="14" r="1" fill="currentColor" stroke="none"/><circle cx="8" cy="18" r="1" fill="currentColor" stroke="none"/><circle cx="12" cy="18" r="1" fill="currentColor" stroke="none"/></svg>"#;

/// 翻译主图标矢量 SVG（双语 `文 / A` 线性图标，`currentColor` 自动适配浅/深色主题）。
pub(crate) const TRANSLATOR_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m5 8 6 6"/><path d="m4 14 6-6 2-3"/><path d="M2 5h12"/><path d="M7 2h1"/><path d="m22 22-5-10-5 10"/><path d="M14 18h6"/></svg>"#;

/// 网址检测主图标矢量 SVG（经纬线地球仪，`currentColor` 自动适配浅/深色主题）。
pub(crate) const URL_DETECT_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20"/><path d="M2 12h20"/></svg>"#;

/// 路径检测主图标矢量 SVG（打开的文件夹，`currentColor` 自动适配浅/深色主题）。
pub(crate) const PATH_DETECT_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m6 14 1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2"/></svg>"#;

/// 命令运行主图标矢量 SVG（终端提示符 `>_`，`currentColor` 自动适配浅/深色主题）。
pub(crate) const CMD_RUN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" x2="20" y1="19" y2="19"/></svg>"#;

/// 需要展示主题自适应矢量徽章的 6 个内置插件图标枚举。
///
/// 由 `app/` 视图层在搜索窗与设置页统一渲染，随浅/深色主题与自定义强调色实时着色，
/// 不经过静态位图磁盘缓存。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BuiltinPluginIcon {
    /// 内置文件搜索（`file-search`）。
    FileSearch,
    /// 内置计算器（`calculator`）。
    Calculator,
    /// 内置翻译（`translator`）。
    Translator,
    /// 内置网址检测（`url-detect`）。
    UrlDetect,
    /// 内置路径检测（`path-detect`）。
    PathDetect,
    /// 内置命令运行（`cmd-run`）。
    CmdRun,
}

impl BuiltinPluginIcon {
    /// 全部内置插件图标列表（供遍历测试与校验使用）。
    #[cfg(test)]
    pub(crate) const ALL: [Self; 6] = [
        Self::FileSearch,
        Self::Calculator,
        Self::Translator,
        Self::UrlDetect,
        Self::PathDetect,
        Self::CmdRun,
    ];

    /// 根据内置插件 ID 解析对应的主题自适应矢量图标。
    /// 参数：`plugin_id` - 插件唯一标识。
    /// 返回：命中内置插件返回 `Some(BuiltinPluginIcon)`，第三方插件或未知 ID 返回 `None`。
    pub(crate) fn from_plugin_id(plugin_id: &str) -> Option<Self> {
        match plugin_id {
            FILE_SEARCH_PLUGIN_ID => Some(Self::FileSearch),
            CALCULATOR_PLUGIN_ID => Some(Self::Calculator),
            TRANSLATOR_PLUGIN_ID => Some(Self::Translator),
            URL_DETECT_PLUGIN_ID => Some(Self::UrlDetect),
            PATH_DETECT_PLUGIN_ID => Some(Self::PathDetect),
            CMD_RUN_PLUGIN_ID => Some(Self::CmdRun),
            _ => None,
        }
    }

    /// 返回当前图标对应的权威内置插件 ID。
    /// 参数：无。
    /// 返回：对应的静态插件 ID 字符串。
    #[cfg(test)]
    pub(crate) fn plugin_id(self) -> &'static str {
        match self {
            Self::FileSearch => FILE_SEARCH_PLUGIN_ID,
            Self::Calculator => CALCULATOR_PLUGIN_ID,
            Self::Translator => TRANSLATOR_PLUGIN_ID,
            Self::UrlDetect => URL_DETECT_PLUGIN_ID,
            Self::PathDetect => PATH_DETECT_PLUGIN_ID,
            Self::CmdRun => CMD_RUN_PLUGIN_ID,
        }
    }

    /// 返回当前内置插件的 24×24 `currentColor` 线性矢量 SVG 字节。
    /// 参数：无。
    /// 返回：静态 SVG UTF-8 字节切片。
    pub(crate) fn svg(self) -> &'static [u8] {
        match self {
            Self::FileSearch => FILE_SEARCH_SVG,
            Self::Calculator => CALCULATOR_SVG,
            Self::Translator => TRANSLATOR_SVG,
            Self::UrlDetect => URL_DETECT_SVG,
            Self::PathDetect => PATH_DETECT_SVG,
            Self::CmdRun => CMD_RUN_SVG,
        }
    }
}

/// 返回主题自适应强调色徽章的背景与描边不透明度 `(bg_alpha, border_alpha)`。
/// 参数：`is_dark` - 当前表面是否为深色模式。
/// 返回：`(背景不透明度, 边框不透明度)`，保证浅色与深色表面均具备清晰层次与可读对比度。
pub(crate) fn tinted_badge_alphas(is_dark: bool) -> (f32, f32) {
    if is_dark { (0.18, 0.34) } else { (0.11, 0.24) }
}

#[cfg(test)]
mod tests {
    use super::{BuiltinPluginIcon, tinted_badge_alphas};

    #[test]
    fn builtin_plugin_icons_roundtrip_ids_and_reject_unknown() {
        for icon in BuiltinPluginIcon::ALL {
            assert_eq!(
                BuiltinPluginIcon::from_plugin_id(icon.plugin_id()),
                Some(icon)
            );
        }
        assert_eq!(
            BuiltinPluginIcon::from_plugin_id("com.example.third-party"),
            None
        );
        assert_eq!(BuiltinPluginIcon::from_plugin_id(""), None);
    }

    #[test]
    fn builtin_plugin_svgs_use_current_color_without_hardcoded_palette_hex() {
        for icon in BuiltinPluginIcon::ALL {
            let svg = std::str::from_utf8(icon.svg()).expect("SVG 必须是合法 UTF-8");
            assert!(
                svg.contains("viewBox=\"0 0 24 24\""),
                "{icon:?} SVG 应统一使用 24×24 viewBox"
            );
            assert!(
                svg.contains("currentColor"),
                "{icon:?} SVG 必须使用 currentColor 以跟随浅/深色主题动态着色"
            );
            assert!(
                !svg.contains('#'),
                "{icon:?} SVG 不得硬编码十六进制色值，避免浅/深色主题失真"
            );
        }
    }

    #[test]
    fn tinted_badge_alphas_increase_contrast_in_dark_mode() {
        let (light_bg, light_border) = tinted_badge_alphas(false);
        let (dark_bg, dark_border) = tinted_badge_alphas(true);
        assert!(light_bg > 0.0 && light_bg < light_border);
        assert!(dark_bg > light_bg && dark_border > light_border);
    }
}
