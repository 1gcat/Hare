use crate::core::config::general_settings::{
    DEFAULT_LOG_LEVEL, DEFAULT_UPDATE_CHANNEL, GENERAL_CONFIG_ID, GeneralSettings,
    LANGUAGE_OPTIONS, LOG_LEVEL_OPTIONS, UPDATE_CHANNEL_OPTIONS, default_language,
};
use crate::core::config::setting_builders::SchemaBuilder;
use crate::sdk::HostApi;
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
};
use parking_lot::RwLock;
use std::sync::Arc;
use tracing::{info, warn};

/// 通用设置配置组件：语言、自启动、调试模式、日志级别、唤醒重置、托盘图标与本机 CLI 服务。
/// 自启动与日志级别在组件内即时应用；CLI 服务开关由 bootstrap 的事件订阅启停。
pub struct GeneralConfigComponent {
    /// 组件身份核心
    core: ComponentCore,
    /// HostApi 引用，用于应用自启动配置
    host_api: Arc<HostApi>,
    /// 当前配置状态
    settings: RwLock<GeneralSettings>,
}

impl GeneralConfigComponent {
    /// 创建 GeneralConfigComponent。
    /// 参数：host_api - HostApi 实例，用于应用自启动配置。
    pub fn new(host_api: Arc<HostApi>) -> Self {
        Self {
            core: ComponentCore::new(
                GENERAL_CONFIG_ID.to_string(),
                t_key!("general-config", "name").to_string(),
                t_key!("general-config", "description").to_string(),
                ComponentType::Core,
                10,
            ),
            host_api,
            settings: RwLock::new(GeneralSettings::default()),
        }
    }
}

#[async_trait]
impl Configurable for GeneralConfigComponent {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::select(
                "language",
                t_key!("general-config", "fields.language.label"),
                t_key!("general-config", "fields.language.desc"),
            )
            .note(t_key!("general-config", "fields.language.note"))
            .group(t_key!("general-config", "groups.general"))
            .order(0)
            // 语言选项固定显示各语言自身名称（符合语言选择器惯例，不随界面语言翻译）
            .options_with_labels(&[
                ("zh-Hans", "简体中文"),
                ("zh-Hant", "繁體中文"),
                ("en", "English"),
            ])
            .default(default_language())
            .build(),
            SchemaBuilder::boolean(
                "is_auto_start",
                t_key!("general-config", "fields.is_auto_start.label"),
                t_key!("general-config", "fields.is_auto_start.desc"),
            )
            .note(t_key!("general-config", "fields.is_auto_start.note"))
            .group(t_key!("general-config", "groups.general"))
            .order(1)
            .default(false)
            .build(),
            SchemaBuilder::boolean(
                "is_debug_mode",
                t_key!("general-config", "fields.is_debug_mode.label"),
                t_key!("general-config", "fields.is_debug_mode.desc"),
            )
            .note(t_key!("general-config", "fields.is_debug_mode.note"))
            .group(t_key!("general-config", "groups.general"))
            .order(2)
            .default(false)
            .build(),
            SchemaBuilder::select(
                "log_level",
                t_key!("general-config", "fields.log_level.label"),
                t_key!("general-config", "fields.log_level.desc"),
            )
            .note(t_key!("general-config", "fields.log_level.note"))
            .group(t_key!("general-config", "groups.general"))
            .order(3)
            .options(&LOG_LEVEL_OPTIONS)
            .default(DEFAULT_LOG_LEVEL)
            .build(),
            SchemaBuilder::boolean(
                "reset_session_on_wake",
                t_key!("general-config", "fields.reset_session_on_wake.label"),
                t_key!("general-config", "fields.reset_session_on_wake.desc"),
            )
            .group(t_key!("general-config", "groups.general"))
            .order(4)
            .default(true)
            .build(),
            SchemaBuilder::boolean(
                "is_show_tray_icon",
                t_key!("general-config", "fields.is_show_tray_icon.label"),
                t_key!("general-config", "fields.is_show_tray_icon.desc"),
            )
            .group(t_key!("general-config", "groups.general"))
            .order(5)
            .default(true)
            .build(),
            SchemaBuilder::boolean(
                "enable_cli_server",
                t_key!("general-config", "fields.enable_cli_server.label"),
                t_key!("general-config", "fields.enable_cli_server.desc"),
            )
            .note(t_key!("general-config", "fields.enable_cli_server.note"))
            .group(t_key!("general-config", "groups.general"))
            .order(6)
            .default(true)
            .build(),
            SchemaBuilder::boolean(
                "check_update_on_startup",
                t_key!("general-config", "fields.check_update_on_startup.label"),
                t_key!("general-config", "fields.check_update_on_startup.desc"),
            )
            .note(t_key!(
                "general-config",
                "fields.check_update_on_startup.note"
            ))
            .group(t_key!("general-config", "groups.general"))
            .order(7)
            .default(true)
            .build(),
            SchemaBuilder::select(
                "update_channel",
                t_key!("general-config", "fields.update_channel.label"),
                t_key!("general-config", "fields.update_channel.desc"),
            )
            .note(t_key!("general-config", "fields.update_channel.note"))
            .group(t_key!("general-config", "groups.general"))
            .order(8)
            .options_with_labels(&[
                (
                    "auto",
                    t_key!("general-config", "options.update_channel.auto"),
                ),
                (
                    "cnb",
                    t_key!("general-config", "options.update_channel.cnb"),
                ),
                (
                    "github",
                    t_key!("general-config", "options.update_channel.github"),
                ),
            ])
            .default(DEFAULT_UPDATE_CHANNEL)
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: GeneralSettings = serde_json::from_value(settings).unwrap_or_else(|e| {
            warn!(
                "failed to parse settings for {}, using defaults: {e}",
                self.component_id()
            );
            Default::default()
        });
        *self.settings.write() = parsed;
        Ok(())
    }

    async fn validate_settings(&self, settings: &serde_json::Value) -> Result<(), ConfigError> {
        // 语言
        if let Some(lang) = settings.get("language").and_then(|v| v.as_str())
            && !LANGUAGE_OPTIONS.contains(&lang)
        {
            return Err(ConfigError::ValidationFailed(format!(
                "Invalid language value: {}",
                lang
            )));
        }
        if let Some(level) = settings.get("log_level").and_then(|v| v.as_str())
            && !LOG_LEVEL_OPTIONS.contains(&level)
        {
            return Err(ConfigError::ValidationFailed(format!(
                "无效的日志级别: {}",
                level
            )));
        }
        if let Some(channel) = settings.get("update_channel").and_then(|v| v.as_str())
            && !UPDATE_CHANNEL_OPTIONS.contains(&channel)
        {
            return Err(ConfigError::ValidationFailed(format!(
                "无效的更新通道: {}",
                channel
            )));
        }
        Ok(())
    }

    fn on_settings_changed(&self) {
        let s = self.settings.read().clone();

        let is_auto_start = s.is_auto_start;
        let host_api = self.host_api.clone();
        crate::runtime::spawn(async move {
            if let Err(e) = host_api.apply_autostart_setting(is_auto_start).await {
                warn!("应用自启动配置失败: {}", e);
            } else {
                info!(
                    "自启动配置已更新: {}",
                    if is_auto_start { "启用" } else { "禁用" }
                );
            }
        });

        let level: tracing::Level = match s.log_level.as_str() {
            "debug" => tracing::Level::DEBUG,
            "info" => tracing::Level::INFO,
            "warn" => tracing::Level::WARN,
            "error" => tracing::Level::ERROR,
            _ => return,
        };
        if let Err(e) = crate::logging::update_log_level(level) {
            warn!("更新日志级别失败: {}", e);
        } else {
            info!("日志级别已更新为: {}", s.log_level);
        }
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

use crate::plugin_framework::builtin_registry::{ConfigEntry, InventoryContext};

fn build_general_config(ctx: &InventoryContext) -> std::sync::Arc<dyn Configurable> {
    std::sync::Arc::new(GeneralConfigComponent::new(ctx.host_api().clone()))
}

::inventory::submit! {
    ConfigEntry {
        component_id: GENERAL_CONFIG_ID,
        priority: 30,
        factory: build_general_config,
    }
}
