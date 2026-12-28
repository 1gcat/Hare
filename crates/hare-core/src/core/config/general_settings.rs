//! 通用配置（`general-config`）的强类型存储结构、组件 ID 与默认常量。
//!
//! 属于 L2 `core/config/`：供 L4（`AppState` 调试/托盘开关、`GeneralConfigComponent`）
//! 与 L6（`kernel` 语言、CLI 服务与唤醒复位同步）共同引用，保证单一权威来源。

use crate::core::update_channel::UpdateChannel;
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

/// 默认更新通道（自动并发竞速择优）。
pub const DEFAULT_UPDATE_CHANNEL: &str = "auto";

/// 允许的更新通道选项。
pub const UPDATE_CHANNEL_OPTIONS: [&str; 3] = ["auto", "cnb", "github"];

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
    /// 软件更新通道，取值 `auto`（自动竞速择优）/ `cnb`（CNB 国内镜像）/ `github`（GitHub）。
    #[serde(rename = "update_channel", default = "default_update_channel")]
    pub update_channel: String,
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
            update_channel: default_update_channel(),
        }
    }
}

/// 返回默认日志级别字符串。
fn default_log_level() -> String {
    DEFAULT_LOG_LEVEL.to_string()
}

/// 返回默认更新通道字符串。
fn default_update_channel() -> String {
    DEFAULT_UPDATE_CHANNEL.to_string()
}

/// 将通用设置中的 `update_channel` 字符串转换为运行时 `UpdateChannel` 枚举。
///
/// 参数：`settings` - 反序列化后的通用设置结构。
/// 返回：解析后的 `UpdateChannel`；遇到未知值时安全回退为 `UpdateChannel::Auto`。
pub fn settings_to_update_channel(settings: &GeneralSettings) -> UpdateChannel {
    match settings.update_channel.trim().to_ascii_lowercase().as_str() {
        "cnb" => UpdateChannel::Cnb,
        "github" => UpdateChannel::Github,
        _ => UpdateChannel::Auto,
    }
}

/// 将运行时 `UpdateChannel` 转换为持久化配置值字符串（与 `UPDATE_CHANNEL_OPTIONS` 严格一致）。
///
/// 参数：`channel` - 目标更新通道。
/// 返回：对应的稳定配置键值字符串（`"auto"` / `"cnb"` / `"github"`）。
pub const fn update_channel_to_setting_value(channel: UpdateChannel) -> &'static str {
    match channel {
        UpdateChannel::Auto => "auto",
        UpdateChannel::Cnb => "cnb",
        UpdateChannel::Github => "github",
    }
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
        assert_eq!(legacy.update_channel, DEFAULT_UPDATE_CHANNEL);
        assert_eq!(settings_to_update_channel(&legacy), UpdateChannel::Auto);

        let disabled: GeneralSettings = serde_json::from_value(serde_json::json!({
            "check_update_on_startup": false,
            "update_channel": "cnb"
        }))
        .expect("显式关闭配置应成功反序列化");
        assert!(!disabled.check_update_on_startup);
        assert_eq!(settings_to_update_channel(&disabled), UpdateChannel::Cnb);

        let gh: GeneralSettings = serde_json::from_value(serde_json::json!({
            "update_channel": "github"
        }))
        .expect("显式指定 github 通道应成功反序列化");
        assert_eq!(settings_to_update_channel(&gh), UpdateChannel::Github);

        let unknown: GeneralSettings = serde_json::from_value(serde_json::json!({
            "update_channel": "unknown-mirror"
        }))
        .expect("未知通道值不应导致整体反序列化失败");
        assert_eq!(settings_to_update_channel(&unknown), UpdateChannel::Auto);
    }
}
