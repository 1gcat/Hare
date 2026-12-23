//! 通用配置（`general-config`）的强类型存储结构、组件 ID 与默认常量。
//!
//! 属于 L2 `core/config/`：供 L4（`AppState` 调试/托盘开关、`GeneralConfigComponent`）
//! 与 L6（`kernel` 语言、CLI 服务与唤醒复位同步）共同引用，保证单一权威来源。

use crate::utils::locale::get_default_app_language;
use serde::{Deserialize, Serialize};

/// 通用配置组件 ID —— 组件注册与全仓读取共用的唯一来源。
pub const GENERAL_CONFIG_ID: &str = "general-config";

/// 默认日志级别。
pub const DEFAULT_LOG_LEVEL: &str = "info";

/// 允许的日志级别选项。
pub const LOG_LEVEL_OPTIONS: [&str; 4] = ["debug", "info", "warn", "error"];

/// 允许的界面语言选项。
pub const LANGUAGE_OPTIONS: [&str; 3] = ["zh-Hans", "zh-Hant", "en"];

/// 通用设置的强类型配置结构。
/// 每个字段标注 `#[serde(default)]`，确保老 JSON 缺失新字段时回退到业务默认值。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralSettings {
    /// 是否开机自启动。
    #[serde(rename = "is_auto_start", default)]
    pub is_auto_start: bool,
    /// 是否开启调试模式（影响 Inspector 等调试功能）。
    #[serde(rename = "is_debug_mode", default)]
    pub is_debug_mode: bool,
    /// 运行日志级别，取值 `debug` / `info` / `warn` / `error`。
    #[serde(rename = "log_level", default = "default_log_level")]
    pub log_level: String,
    /// 失焦或唤醒时是否重置插件会话。
    #[serde(rename = "reset_session_on_wake", default = "default_true")]
    pub reset_session_on_wake: bool,
    /// 显示系统托盘图标：启用后托盘显示图标（read-at-use，启动与配置变更时经 AppState 读取）。
    #[serde(rename = "is_show_tray_icon", default = "default_true")]
    pub is_show_tray_icon: bool,
    /// 界面语言，取值 `zh-Hans` / `zh-Hant` / `en`（由 validate_settings 校验）。
    /// 默认值跟随系统语言（未持久化该项时每次都按当前系统语言决定）。
    #[serde(rename = "language", default = "default_language")]
    pub language: String,
    /// 启用本机 CLI HTTP 服务（`hare` 只读接口），默认启用。
    #[serde(rename = "enable_cli_server", default = "default_true")]
    pub enable_cli_server: bool,
    /// 启动时是否自动检查新版本（默认启用）。
    #[serde(rename = "check_update_on_startup", default = "default_true")]
    pub check_update_on_startup: bool,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        Self {
            is_auto_start: false,
            is_debug_mode: false,
            log_level: default_log_level(),
            reset_session_on_wake: true,
            is_show_tray_icon: true,
            language: default_language(),
            enable_cli_server: true,
            check_update_on_startup: true,
        }
    }
}

/// 返回默认日志级别字符串。
fn default_log_level() -> String {
    DEFAULT_LOG_LEVEL.to_string()
}

/// 默认界面语言 = 系统语言映射出的支持语言。
///
/// 返回：`zh-Hans` / `zh-Hant` / `en` 之一。
pub fn default_language() -> String {
    get_default_app_language()
}

/// 返回布尔项默认值 `true`。
fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_settings_defaults_check_update_on_startup_to_true_for_legacy_json() {
        let legacy: GeneralSettings = serde_json::from_value(serde_json::json!({
            "is_auto_start": false,
            "log_level": "info"
        }))
        .expect("老版本 JSON 应成功反序列化");
        assert!(legacy.check_update_on_startup);

        let disabled: GeneralSettings = serde_json::from_value(serde_json::json!({
            "check_update_on_startup": false
        }))
        .expect("显式关闭配置应成功反序列化");
        assert!(!disabled.check_update_on_startup);
    }
}
