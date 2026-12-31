//! 内置插件与搜索框内置命令的主题自适应矢量图标（24×24 光学网格，`currentColor` 自动适配浅/深色主题与自定义强调色）。
//!
//! 职责：作为 6 个内置插件图标、7 个系统级内置命令双层矢量图标、通用插件兜底图标及微齿轮角标的唯一权威来源，
//! 供搜索主窗口与设置页插件列表共用，避免多处硬编码插件 ID 或复制样式参数。

use hare_core::builtin_plugin::detector::path_detect::PATH_DETECT_PLUGIN_ID;
use hare_core::builtin_plugin::detector::url_detect::URL_DETECT_PLUGIN_ID;
use hare_core::builtin_plugin::triggerable::calculator_plugin::CALCULATOR_PLUGIN_ID;
use hare_core::builtin_plugin::triggerable::cmd_run_plugin::CMD_RUN_PLUGIN_ID;
use hare_core::builtin_plugin::triggerable::file_search::FILE_SEARCH_PLUGIN_ID;
use hare_core::builtin_plugin::triggerable::translator::TRANSLATOR_PLUGIN_ID;
use hare_core::core::app_command::BuiltinCommandTarget;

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

/// 打开设置主图标双层矢量 SVG（精密 8 齿齿轮外轮廓 + `fill-rule="evenodd"` 半透环体 + 居中圆孔）。
pub(crate) const SHOW_SETTINGS_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><path fill="currentColor" fill-opacity="0.16" fill-rule="evenodd" stroke="none" d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2zM12 9a3 3 0 1 0 0 6 3 3 0 1 0 0-6z"/><path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/></svg>"#;

/// 问 AI 主图标双层矢量 SVG（非对称四角主星芒双层核面 + 右上伴生微星芒）。
pub(crate) const ASK_AI_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><path fill="currentColor" fill-opacity="0.16" d="M10 5.5C10.9 10.2 12.8 12.1 17.5 13c-4.7.9-6.6 2.8-7.5 7.5-.9-4.7-2.8-6.6-7.5-7.5 4.7-.9 6.6-2.8 7.5-7.5Z"/><path fill="currentColor" fill-opacity="0.16" d="M18.5 3.5c.35 1.7 1 2.35 2.7 2.7-1.7.35-2.35 1-2.7 2.7-.35-1.7-1-2.35-2.7-2.7 1.7-.35 2.35-1 2.7-2.7Z"/></svg>"#;

/// 检查更新主图标双层矢量 SVG（开放环形轨道弧 + 半透内核圆盘 + 向上升级箭头）。
pub(crate) const CHECK_UPDATE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5" fill="currentColor" fill-opacity="0.16" stroke="none"/><path d="M20.5 12a8.5 8.5 0 1 1-2.49-6.01"/><path d="M20.5 4.5V8H17"/><path d="M12 16V8.5"/><path d="m8.75 11.75 3.25-3.25 3.25 3.25"/></svg>"#;

/// 刷新数据库主图标双层矢量 SVG（三层圆柱数据库半透顶面 + 右下角融合循环同步弧）。
pub(crate) const REFRESH_DATABASE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><ellipse cx="11" cy="5.5" rx="7" ry="2.75" fill="currentColor" fill-opacity="0.16"/><path d="M4 5.5v11c0 1.4 2.7 2.55 6.2 2.72"/><path d="M18 5.5V11"/><path d="M4 11c0 1.38 2.65 2.52 6.1 2.72"/><path d="M20 15.5a3.7 3.7 0 0 0-6.5-1.6"/><path d="M20 12.8v2.7h-2.7"/><path d="M13 17.5a3.7 3.7 0 0 0 6.5 1.6"/><path d="M13 20.2v-2.7h2.7"/></svg>"#;

/// 重新注册快捷键主图标双层矢量 SVG（圆角实体键帽半透键面 + 闭合四外环 ⌘ 快捷指令符 + 右下重绑定循环弧）。
pub(crate) const REREGISTER_HOTKEYS_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="15" height="15" rx="3.2" fill="currentColor" fill-opacity="0.16" stroke="none"/><path d="M18 11.2V7.2A3.2 3.2 0 0 0 14.8 4H6.2A3.2 3.2 0 0 0 3 7.2v8.6A3.2 3.2 0 0 0 6.2 19h5.4"/><path d="M11.15 8.7v4.6a1.15 1.15 0 1 0 1.15-1.15h-4.6a1.15 1.15 0 1 0 1.15 1.15v-4.6a1.15 1.15 0 1 0-1.15 1.15h4.6a1.15 1.15 0 1 0-1.15-1.15Z"/><path d="M20.9 16.8a3.2 3.2 0 1 0-1 3.4"/><path d="M20.9 14.1v2.7h-2.7"/></svg>"#;

/// 切换游戏模式主图标双层矢量 SVG（流线手柄半透机身 + 左侧十字键 + 右侧错落双按键点）。
pub(crate) const TOGGLE_GAME_MODE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><path fill="currentColor" fill-opacity="0.16" d="M17.32 5H6.68a4 4 0 0 0-3.978 3.59c-.006.052-.01.101-.017.152C2.604 9.416 2 14.456 2 16a3 3 0 0 0 3 3c1 0 1.5-.5 2-1l1.414-1.414A2 2 0 0 1 9.828 16h4.344a2 2 0 0 1 1.414.586L17 18c.5.5 1 1 2 1a3 3 0 0 0 3-3c0-1.545-.604-6.584-.685-7.258-.007-.05-.011-.1-.017-.151A4 4 0 0 0 17.32 5z"/><line x1="6" x2="10" y1="11" y2="11"/><line x1="8" x2="8" y1="9" y2="13"/><circle cx="15.25" cy="12" r="1.05" fill="currentColor" stroke="none"/><circle cx="17.75" cy="10" r="1.05" fill="currentColor" stroke="none"/></svg>"#;

/// 退出程序主图标双层矢量 SVG（建筑感门框半透门洞 + 向右离场箭头，避免与系统关机电源符混淆）。
pub(crate) const EXIT_PROGRAM_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="3.5" width="7" height="17" rx="1.8" fill="currentColor" fill-opacity="0.16" stroke="none"/><path d="M10.5 20.5H6a2 2 0 0 1-2-2v-13a2 2 0 0 1 2-2h4.5"/><path d="M15.5 16.5 20 12l-4.5-4.5"/><path d="M20 12H9.5"/></svg>"#;

/// 第三方插件未提供图标或解码失败时的双层拼图模块兜底矢量 SVG。
pub(crate) const GENERIC_PLUGIN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"><path fill="currentColor" fill-opacity="0.16" d="M6 6h3a2 2 0 1 1 4 0h3a1.5 1.5 0 0 1 1.5 1.5v3a2 2 0 1 1 0 4v3a1.5 1.5 0 0 1-1.5 1.5H6a1.5 1.5 0 0 1-1.5-1.5v-3a2 2 0 1 0 0-4v-3A1.5 1.5 0 0 1 6 6Z"/></svg>"#;

/// 插件配置复合徽章右下角专用的 6 齿精密微齿轮 SVG（面向 9–10px 极小尺寸优化，齿根可靠衔接内环且齿距放大不糊边）。
pub(crate) const MINI_GEAR_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="4.2"/><path d="M12 2.6V6.8m0 10.4v4.2"/><path d="M16.5 9.4 20.14 7.3M3.86 16.7 7.5 14.6"/><path d="M16.5 14.6 20.14 16.7M3.86 7.3 7.5 9.4"/></svg>"#;

/// 内置命令图标的语义色调分类（克制色彩预算：常规命令随主题强调色，退出程序用危险语义红）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BuiltinIconTone {
    /// 主题强调色（常规系统功能与问 AI）。
    Accent,
    /// 危险语义色（终止进程的破坏性退出操作）。
    Danger,
}

/// 搜索框 7 个系统级内置命令的主题自适应双层矢量图标枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BuiltinCommandIcon {
    /// 打开设置（`ShowSettings`）。
    ShowSettings,
    /// 问 AI（`AskAi`）。
    AskAi,
    /// 检查更新（`CheckUpdate`）。
    CheckUpdate,
    /// 刷新数据库（`RefreshDatabase`）。
    RefreshDatabase,
    /// 重新注册快捷键（`ReregisterHotkeys`）。
    ReregisterHotkeys,
    /// 切换游戏模式（`ToggleGameMode`）。
    ToggleGameMode,
    /// 退出程序（`ExitProgram`）。
    ExitProgram,
}

impl BuiltinCommandIcon {
    /// 全部 7 个系统级内置命令图标列表（供遍历校验与测试使用）。
    #[cfg(test)]
    pub(crate) const ALL: [Self; 7] = [
        Self::ShowSettings,
        Self::AskAi,
        Self::CheckUpdate,
        Self::RefreshDatabase,
        Self::ReregisterHotkeys,
        Self::ToggleGameMode,
        Self::ExitProgram,
    ];

    /// 由跨层共享 `BuiltinCommandTarget` 映射到静态命令图标；插件配置条目返回 `None`（走复合徽章路径）。
    /// 参数：`target` - 已解析的内置命令目标。
    /// 返回：命中 7 个静态命令之一返回 `Some(BuiltinCommandIcon)`，插件配置条目返回 `None`。
    pub(crate) fn from_target(target: &BuiltinCommandTarget) -> Option<Self> {
        match target {
            BuiltinCommandTarget::ShowSettings => Some(Self::ShowSettings),
            BuiltinCommandTarget::AskAi => Some(Self::AskAi),
            BuiltinCommandTarget::CheckUpdate => Some(Self::CheckUpdate),
            BuiltinCommandTarget::RefreshDatabase => Some(Self::RefreshDatabase),
            BuiltinCommandTarget::ReregisterHotkeys => Some(Self::ReregisterHotkeys),
            BuiltinCommandTarget::ToggleGameMode => Some(Self::ToggleGameMode),
            BuiltinCommandTarget::ExitProgram => Some(Self::ExitProgram),
            BuiltinCommandTarget::OpenPluginSettings(_) => None,
        }
    }

    /// 返回当前内置命令图标的 24×24 双层矢量 SVG 字节。
    pub(crate) fn svg(self) -> &'static [u8] {
        match self {
            Self::ShowSettings => SHOW_SETTINGS_SVG,
            Self::AskAi => ASK_AI_SVG,
            Self::CheckUpdate => CHECK_UPDATE_SVG,
            Self::RefreshDatabase => REFRESH_DATABASE_SVG,
            Self::ReregisterHotkeys => REREGISTER_HOTKEYS_SVG,
            Self::ToggleGameMode => TOGGLE_GAME_MODE_SVG,
            Self::ExitProgram => EXIT_PROGRAM_SVG,
        }
    }

    /// 返回当前内置命令图标对应的语义色调（`ExitProgram` 为 `Danger`，其余为 `Accent`）。
    pub(crate) fn tone(self) -> BuiltinIconTone {
        match self {
            Self::ExitProgram => BuiltinIconTone::Danger,
            _ => BuiltinIconTone::Accent,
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

    #[test]
    fn builtin_command_icons_obey_optical_svg_and_tone_invariants() {
        use super::{BuiltinCommandIcon, BuiltinIconTone, GENERIC_PLUGIN_SVG, MINI_GEAR_SVG};
        use hare_core::core::app_command::BuiltinCommandTarget;

        assert_eq!(BuiltinCommandIcon::ALL.len(), 7);
        for icon in BuiltinCommandIcon::ALL {
            let svg = std::str::from_utf8(icon.svg()).expect("SVG 必须是合法 UTF-8");
            assert!(
                svg.contains("viewBox=\"0 0 24 24\""),
                "{icon:?} SVG 应统一使用 24×24 viewBox"
            );
            assert!(
                svg.contains("currentColor"),
                "{icon:?} SVG 必须使用 currentColor 跟随主题"
            );
            assert!(
                svg.contains("fill-opacity=\"0.16\""),
                "{icon:?} SVG 必须包含双层景深半透填充"
            );
            assert!(!svg.contains('#'), "{icon:?} SVG 不得硬编码十六进制色值");
        }

        for (name, bytes, require_duotone) in [
            ("GENERIC_PLUGIN_SVG", GENERIC_PLUGIN_SVG, true),
            ("MINI_GEAR_SVG", MINI_GEAR_SVG, false),
        ] {
            let svg = std::str::from_utf8(bytes).expect("SVG 必须是合法 UTF-8");
            assert!(svg.contains("viewBox=\"0 0 24 24\""), "{name} viewBox");
            assert!(svg.contains("currentColor"), "{name} currentColor");
            assert!(!svg.contains('#'), "{name} 不得硬编码色值");
            if require_duotone {
                assert!(svg.contains("fill-opacity=\"0.16\""), "{name} 双层填充");
            }
        }

        assert_eq!(
            BuiltinCommandIcon::ExitProgram.tone(),
            BuiltinIconTone::Danger
        );
        for icon in [
            BuiltinCommandIcon::ShowSettings,
            BuiltinCommandIcon::AskAi,
            BuiltinCommandIcon::CheckUpdate,
            BuiltinCommandIcon::RefreshDatabase,
            BuiltinCommandIcon::ReregisterHotkeys,
            BuiltinCommandIcon::ToggleGameMode,
        ] {
            assert_eq!(icon.tone(), BuiltinIconTone::Accent);
        }

        assert_eq!(
            BuiltinCommandIcon::from_target(&BuiltinCommandTarget::AskAi),
            Some(BuiltinCommandIcon::AskAi)
        );
        assert_eq!(
            BuiltinCommandIcon::from_target(&BuiltinCommandTarget::OpenPluginSettings(
                "file-search".to_string()
            )),
            None
        );
    }

    #[test]
    fn reregister_hotkeys_and_mini_gear_geometry_invariants() {
        use super::{MINI_GEAR_SVG, REREGISTER_HOTKEYS_SVG};

        // 1. REREGISTER_HOTKEYS_SVG 的 ⌘ 键帽指令符必须为连续闭合四外环路径（4 个 270° 外向圆弧 + 完整纵横边），
        //    不得缺失上下横边或出现反绕内凹弧。
        let hotkeys_svg =
            std::str::from_utf8(REREGISTER_HOTKEYS_SVG).expect("REREGISTER_HOTKEYS_SVG UTF-8");
        assert!(
            hotkeys_svg.contains("v4.6a1.15 1.15 0 1 0 1.15-1.15h-4.6a1.15 1.15 0 1 0 1.15 1.15v-4.6a1.15 1.15 0 1 0-1.15 1.15h4.6a1.15 1.15 0 1 0-1.15-1.15Z"),
            "⌘ 指令符应由完整闭合的四外环路径构成，实际 SVG: {hotkeys_svg}"
        );

        // 2. MINI_GEAR_SVG 的 6 枚径向轮齿内端必须可靠衔接 r=4.2（stroke=2.2，外缘 5.3）的核心圆环，
        //    避免 9-10px 极小尺寸下齿与环出现断离空隙。
        let mini_svg = std::str::from_utf8(MINI_GEAR_SVG).expect("MINI_GEAR_SVG UTF-8");
        assert!(
            mini_svg.contains("M12 2.6V6.8m0 10.4v4.2"),
            "微齿轮上下轮齿内端应延伸至 y=6.8 / y=17.2（r=5.2）与内环外缘衔接，实际 SVG: {mini_svg}"
        );
        assert!(
            mini_svg.contains("M16.5 9.4 20.14 7.3") && mini_svg.contains("M16.5 14.6 20.14 16.7"),
            "微齿轮斜向轮齿内端应落在 r≈5.2 处避免与内环脱节，实际 SVG: {mini_svg}"
        );
    }
}
