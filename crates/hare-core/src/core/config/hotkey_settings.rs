//! 快捷键配置（`hotkey-config`）的强类型存储结构、默认常量与转换函数。
//!
//! 属于 L2 `core/config/`：供 L3（`SessionDispatcher` 动作快捷键投影）、L4（`HotkeyConfigComponent`、
//! 内置执行器/检测器/`file-search` 默认快捷键声明）、L6（`kernel` 重注册快捷键）与宿主 UI 共同引用，
//! 消除跨层反向依赖。

use hare_plugin_api::services::hotkey::types::{Hotkey, HotkeyConfig, HotkeyRegistration};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// 快捷键配置组件 ID —— 组件注册、搜索窗热更新与动作快捷键投影共用的唯一来源。
pub const HOTKEY_CONFIG_ID: &str = "hotkey-config";

/// 全局快捷键：打开搜索栏默认按键。
pub const DEFAULT_OPEN_SEARCH_BAR: &str = "Alt+Space";
/// 搜索窗导航快捷键：向上选择默认按键。
pub const DEFAULT_MOVE_UP_KEY: &str = "Ctrl+K";
/// 搜索窗导航快捷键：向下选择默认按键。
pub const DEFAULT_MOVE_DOWN_KEY: &str = "Ctrl+J";
/// 搜索结果动作快捷键：打开所在文件夹默认按键。
pub const DEFAULT_OPEN_FOLDER_KEY: &str = "Ctrl+Enter";
/// 搜索结果动作快捷键：唤醒窗口默认按键。
pub const DEFAULT_ACTIVATE_WINDOW_KEY: &str = "Shift+Enter";
/// 搜索结果动作快捷键：以管理员身份运行默认按键。
pub const DEFAULT_RUN_AS_ADMIN_KEY: &str = "Alt+Enter";
/// 搜索结果动作快捷键：复制路径默认按键。
pub const DEFAULT_COPY_PATH_KEY: &str = "Ctrl+Shift+C";

/// 快捷键设置的强类型配置结构。
///
/// 数据来源：`ConfigManager` 中组件 `hotkey-config` 的 settings 段（JSON 键名 snake_case）。
/// 全局热键字段由操作系统热键服务消费，局部快捷键字段由搜索窗与 `SessionDispatcher` 出口投影消费。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotkeySettings {
    /// 系统全局快捷键：唤起/隐藏搜索栏（空串表示不注册全局组合键）。
    #[serde(rename = "open_search_bar", default = "default_open_search_bar")]
    pub open_search_bar: String,
    /// 是否启用双击 Ctrl 快速唤起搜索栏。
    #[serde(rename = "double_click_ctrl", default)]
    pub double_click_ctrl: bool,
    /// 搜索窗导航快捷键：向上移动选中项（空串表示仅用方向键）。
    #[serde(rename = "move_up_key", default = "default_move_up_key")]
    pub move_up_key: String,
    /// 搜索窗导航快捷键：向下移动选中项（空串表示仅用方向键）。
    #[serde(rename = "move_down_key", default = "default_move_down_key")]
    pub move_down_key: String,
    /// 搜索结果动作快捷键：打开所在文件夹或定位文件（空串表示禁用）。
    #[serde(rename = "open_folder_key", default = "default_open_folder_key")]
    pub open_folder_key: String,
    /// 搜索结果动作快捷键：唤醒已运行窗口（空串表示禁用）。
    #[serde(
        rename = "activate_window_key",
        default = "default_activate_window_key"
    )]
    pub activate_window_key: String,
    /// 搜索结果动作快捷键：以管理员身份运行（空串表示禁用）。
    #[serde(rename = "run_as_admin_key", default = "default_run_as_admin_key")]
    pub run_as_admin_key: String,
    /// 搜索结果动作快捷键：复制完整路径（空串表示禁用）。
    #[serde(rename = "copy_path_key", default = "default_copy_path_key")]
    pub copy_path_key: String,
}

impl Default for HotkeySettings {
    fn default() -> Self {
        Self {
            open_search_bar: default_open_search_bar(),
            double_click_ctrl: false,
            move_up_key: default_move_up_key(),
            move_down_key: default_move_down_key(),
            open_folder_key: default_open_folder_key(),
            activate_window_key: default_activate_window_key(),
            run_as_admin_key: default_run_as_admin_key(),
            copy_path_key: default_copy_path_key(),
        }
    }
}

/// 返回打开搜索栏全局快捷键默认值。
fn default_open_search_bar() -> String {
    DEFAULT_OPEN_SEARCH_BAR.to_string()
}

/// 返回向上选择导航快捷键默认值。
fn default_move_up_key() -> String {
    DEFAULT_MOVE_UP_KEY.to_string()
}

/// 返回向下选择导航快捷键默认值。
fn default_move_down_key() -> String {
    DEFAULT_MOVE_DOWN_KEY.to_string()
}

/// 返回打开所在文件夹动作快捷键默认值。
fn default_open_folder_key() -> String {
    DEFAULT_OPEN_FOLDER_KEY.to_string()
}

/// 返回唤醒窗口动作快捷键默认值。
fn default_activate_window_key() -> String {
    DEFAULT_ACTIVATE_WINDOW_KEY.to_string()
}

/// 返回以管理员身份运行动作快捷键默认值。
fn default_run_as_admin_key() -> String {
    DEFAULT_RUN_AS_ADMIN_KEY.to_string()
}

/// 返回复制路径动作快捷键默认值。
fn default_copy_path_key() -> String {
    DEFAULT_COPY_PATH_KEY.to_string()
}

/// 搜索结果动作快捷键的运行时集合（纯运行时类型，不派生序列化 trait）。
///
/// 仅在宿主进程内使用，由 `settings_to_action_hotkeys` 从 `HotkeySettings` 提取，
/// 供 `SessionDispatcher::evaluate_query` 出口统一覆写内置结果的动作快捷键。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionHotkeys {
    /// 打开所在文件夹动作快捷键（对应 `open_folder` / `reveal`，空串表示禁用）。
    pub open_folder: String,
    /// 唤醒已运行窗口动作快捷键（对应 `activate_window`，空串表示禁用）。
    pub activate_window: String,
    /// 以管理员身份运行动作快捷键（对应 `execute_admin` / `run_as_admin`，空串表示禁用）。
    pub run_as_admin: String,
    /// 复制完整路径动作快捷键（对应 `file-search` 的 `copy_path`，空串表示禁用）。
    pub copy_path: String,
}

impl Default for ActionHotkeys {
    fn default() -> Self {
        Self {
            open_folder: DEFAULT_OPEN_FOLDER_KEY.to_string(),
            activate_window: DEFAULT_ACTIVATE_WINDOW_KEY.to_string(),
            run_as_admin: DEFAULT_RUN_AS_ADMIN_KEY.to_string(),
            copy_path: DEFAULT_COPY_PATH_KEY.to_string(),
        }
    }
}

/// 将快捷键字符串（如 `"Alt+Space"`）解析为 `Hotkey` 结构体。
///
/// 支持修饰键 `Ctrl` / `Control`、`Alt`、`Shift`、`Meta` / `Win` / `Super`，以 `+` 连接，最后一段为键名。
/// 参数：`hotkey_str` - 快捷键组合字符串。
/// 返回：解析成功返回 `Some(Hotkey)`；空串、含空片段或包含未知修饰键返回 `None`。
pub fn parse_hotkey_string(hotkey_str: &str) -> Option<Hotkey> {
    if hotkey_str.is_empty() {
        return None;
    }

    let parts: Vec<&str> = hotkey_str.split('+').map(|s| s.trim()).collect();
    if parts.is_empty() || parts.iter().any(|s| s.is_empty()) {
        return None;
    }

    let mut hotkey = Hotkey::new(parts.last()?.to_string());
    for part in &parts[..parts.len() - 1] {
        match part.to_lowercase().as_str() {
            "ctrl" | "control" => hotkey.ctrl = true,
            "alt" => hotkey.alt = true,
            "shift" => hotkey.shift = true,
            "meta" | "win" | "super" => hotkey.meta = true,
            _ => return None,
        }
    }
    Some(hotkey)
}

/// 从快捷键配置提取搜索结果动作快捷键运行时集合。
///
/// 参数：`settings` - 当前热键配置。
/// 返回：仅包含 4 项动作快捷键的 `ActionHotkeys` 实例。
pub fn settings_to_action_hotkeys(settings: &HotkeySettings) -> ActionHotkeys {
    ActionHotkeys {
        open_folder: settings.open_folder_key.clone(),
        activate_window: settings.activate_window_key.clone(),
        run_as_admin: settings.run_as_admin_key.clone(),
        copy_path: settings.copy_path_key.clone(),
    }
}

/// 将当前配置值转换为操作系统全局热键配置（仅提取 `open_search_bar` 与 `double_click_ctrl`）。
///
/// 参数：`settings` - 当前热键配置。
/// 返回：`HotkeyConfig` 实例（不包含搜索窗局部快捷键）；全局快捷键串无法解析时记录告警并忽略该键。
pub fn settings_to_hotkey_config(settings: &HotkeySettings) -> HotkeyConfig {
    let mut hotkeys = Vec::new();

    if !settings.open_search_bar.is_empty() {
        if let Some(hotkey) = parse_hotkey_string(&settings.open_search_bar) {
            hotkeys.push(HotkeyRegistration { hotkey });
        } else {
            warn!("快捷键配置解析失败: {}", settings.open_search_bar);
        }
    }

    HotkeyConfig {
        hotkeys,
        double_ctrl_enabled: settings.double_click_ctrl,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hotkey_string() {
        let hotkey = parse_hotkey_string("Alt+Space").unwrap();
        assert_eq!(hotkey.key, "Space");
        assert!(hotkey.alt);
        assert!(!hotkey.ctrl);

        let hotkey = parse_hotkey_string("Ctrl+E").unwrap();
        assert_eq!(hotkey.key, "E");
        assert!(hotkey.ctrl);
        assert!(!hotkey.alt);

        let hotkey = parse_hotkey_string("Ctrl+Shift+T").unwrap();
        assert_eq!(hotkey.key, "T");
        assert!(hotkey.ctrl);
        assert!(hotkey.shift);
    }

    #[test]
    fn test_parse_invalid() {
        assert!(parse_hotkey_string("").is_none());
        assert!(parse_hotkey_string("Invalid+Foo").is_none());
    }

    #[test]
    fn test_settings_to_hotkey_config() {
        let settings = HotkeySettings {
            open_search_bar: "Alt+Space".to_string(),
            double_click_ctrl: true,
            ..HotkeySettings::default()
        };
        let config = settings_to_hotkey_config(&settings);
        assert_eq!(config.hotkeys.len(), 1);
        assert!(config.double_ctrl_enabled);
    }
}
