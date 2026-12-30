use crate::core::config::setting_builders::SchemaBuilder;
use crate::core::config::window_behavior_settings::{
    WINDOW_BEHAVIOR_CONFIG_ID, WindowBehaviorSettings,
};
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
};
use parking_lot::RwLock;
use tracing::warn;

/// 窗口交互行为配置组件。
/// 管理 ESC 键行为、空格确认、全屏唤醒、窗口激活失败降级策略、
/// 拖动窗口记忆、鼠标跟随定位以及窗口位置持久化。
/// 所有配置项均为被动设置（read-at-use），无 on_settings_changed 副作用。
pub struct WindowBehaviorConfigComponent {
    core: ComponentCore,
    settings: RwLock<WindowBehaviorSettings>,
}

impl Default for WindowBehaviorConfigComponent {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowBehaviorConfigComponent {
    /// 创建 WindowBehaviorConfigComponent。
    pub fn new() -> Self {
        Self {
            core: ComponentCore::new(
                WINDOW_BEHAVIOR_CONFIG_ID.to_string(),
                t_key!("window-behavior-config", "name").to_string(),
                t_key!("window-behavior-config", "description").to_string(),
                ComponentType::Core,
                20,
            ),
            settings: RwLock::new(WindowBehaviorSettings::default()),
        }
    }
}

#[async_trait]
impl Configurable for WindowBehaviorConfigComponent {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::boolean(
                "is_esc_hide_window_priority",
                t_key!(
                    "window-behavior-config",
                    "fields.is_esc_hide_window_priority.label"
                ),
                t_key!(
                    "window-behavior-config",
                    "fields.is_esc_hide_window_priority.desc"
                ),
            )
            .note(t_key!(
                "window-behavior-config",
                "fields.is_esc_hide_window_priority.note"
            ))
            .group(t_key!("window-behavior-config", "groups.windowBehavior"))
            .order(0)
            .default(false)
            .build(),
            SchemaBuilder::boolean(
                "space_is_enter",
                t_key!("window-behavior-config", "fields.space_is_enter.label"),
                t_key!("window-behavior-config", "fields.space_is_enter.desc"),
            )
            .note(t_key!(
                "window-behavior-config",
                "fields.space_is_enter.note"
            ))
            .group(t_key!("window-behavior-config", "groups.windowBehavior"))
            .order(1)
            .default(false)
            .build(),
            SchemaBuilder::boolean(
                "is_wake_on_fullscreen",
                t_key!(
                    "window-behavior-config",
                    "fields.is_wake_on_fullscreen.label"
                ),
                t_key!(
                    "window-behavior-config",
                    "fields.is_wake_on_fullscreen.desc"
                ),
            )
            .group(t_key!("window-behavior-config", "groups.windowBehavior"))
            .order(2)
            .default(false)
            .build(),
            SchemaBuilder::boolean(
                "launch_new_on_failure",
                t_key!(
                    "window-behavior-config",
                    "fields.launch_new_on_failure.label"
                ),
                t_key!(
                    "window-behavior-config",
                    "fields.launch_new_on_failure.desc"
                ),
            )
            .group(t_key!("window-behavior-config", "groups.windowBehavior"))
            .order(3)
            .default(true)
            .build(),
            SchemaBuilder::boolean(
                "wake_existing_first",
                t_key!("window-behavior-config", "fields.wake_existing_first.label"),
                t_key!("window-behavior-config", "fields.wake_existing_first.desc"),
            )
            .note(t_key!(
                "window-behavior-config",
                "fields.wake_existing_first.note"
            ))
            .group(t_key!("window-behavior-config", "groups.windowBehavior"))
            .order(4)
            .default(false)
            .build(),
            SchemaBuilder::boolean(
                "is_show_home_on_empty_query",
                t_key!(
                    "window-behavior-config",
                    "fields.is_show_home_on_empty_query.label"
                ),
                t_key!(
                    "window-behavior-config",
                    "fields.is_show_home_on_empty_query.desc"
                ),
            )
            .note(t_key!(
                "window-behavior-config",
                "fields.is_show_home_on_empty_query.note"
            ))
            .group(t_key!("window-behavior-config", "groups.windowBehavior"))
            .order(5)
            .default(false)
            .build(),
            SchemaBuilder::boolean(
                "is_enable_drag_window",
                t_key!(
                    "window-behavior-config",
                    "fields.is_enable_drag_window.label"
                ),
                t_key!(
                    "window-behavior-config",
                    "fields.is_enable_drag_window.desc"
                ),
            )
            .note(t_key!(
                "window-behavior-config",
                "fields.is_enable_drag_window.note"
            ))
            .group(t_key!("window-behavior-config", "groups.windowBehavior"))
            .order(10)
            .default(false)
            .build(),
            SchemaBuilder::boolean(
                "show_pos_follow_mouse",
                t_key!(
                    "window-behavior-config",
                    "fields.show_pos_follow_mouse.label"
                ),
                t_key!(
                    "window-behavior-config",
                    "fields.show_pos_follow_mouse.desc"
                ),
            )
            .note(t_key!(
                "window-behavior-config",
                "fields.show_pos_follow_mouse.note"
            ))
            .group(t_key!("window-behavior-config", "groups.windowBehavior"))
            .order(11)
            .default(true)
            .build(),
            SchemaBuilder::integer(
                "window_position_x",
                t_key!("window-behavior-config", "fields.window_position_x.label"),
                "",
            )
            .note(t_key!(
                "window-behavior-config",
                "fields.window_position_x.note"
            ))
            .group(t_key!("window-behavior-config", "groups.windowPosition"))
            .order(99)
            .default(0)
            .editable(false)
            .build(),
            SchemaBuilder::integer(
                "window_position_y",
                t_key!("window-behavior-config", "fields.window_position_y.label"),
                "",
            )
            .note(t_key!(
                "window-behavior-config",
                "fields.window_position_y.note"
            ))
            .group(t_key!("window-behavior-config", "groups.windowPosition"))
            .order(100)
            .default(0)
            .editable(false)
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: WindowBehaviorSettings = serde_json::from_value(settings).unwrap_or_else(|e| {
            warn!(
                "failed to parse settings for {}, using defaults: {e}",
                self.component_id()
            );
            Default::default()
        });
        *self.settings.write() = parsed;
        Ok(())
    }

    async fn validate_settings(&self, _settings: &serde_json::Value) -> Result<(), ConfigError> {
        // 忽略存量配置中已迁出的未知键（如旧版 move_up_key / move_down_key），
        // 防止启动 load_from_storage() 校验拒绝后把其余窗口行为设置静默重置为默认值。
        Ok(())
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

use crate::plugin_framework::builtin_registry::{ConfigEntry, InventoryContext};

fn build_window_behavior_config(_ctx: &InventoryContext) -> std::sync::Arc<dyn Configurable> {
    std::sync::Arc::new(WindowBehaviorConfigComponent::new())
}

::inventory::submit! {
    ConfigEntry {
        component_id: WINDOW_BEHAVIOR_CONFIG_ID,
        priority: 40,
        factory: build_window_behavior_config,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_window_behavior_json_preserves_settings_and_ignores_removed_move_keys() {
        let comp = WindowBehaviorConfigComponent::new();
        let legacy = serde_json::json!({
            "is_enable_drag_window": true,
            "window_position_x": 320,
            "window_position_y": 180,
            "move_up_key": "Ctrl+P",
            "move_down_key": "Ctrl+N"
        });
        assert!(comp.validate_settings(&legacy).await.is_ok());
        comp.apply_settings(legacy).await.unwrap();
        let saved = comp.get_settings();
        assert_eq!(saved["is_enable_drag_window"], true);
        assert_eq!(saved["window_position_x"], 320);
        assert!(saved.get("move_up_key").is_none());
    }

    #[test]
    fn window_behavior_schema_omits_move_keys_and_includes_drag_note() {
        let comp = WindowBehaviorConfigComponent::new();
        let defs = comp.setting_schema();
        assert!(
            defs.iter()
                .all(|d| d.key != "move_up_key" && d.key != "move_down_key")
        );
        let drag = defs
            .iter()
            .find(|d| d.key == "is_enable_drag_window")
            .expect("is_enable_drag_window must exist");
        assert_eq!(
            drag.ui.note.as_deref(),
            Some(t_key!(
                "window-behavior-config",
                "fields.is_enable_drag_window.note"
            ))
        );
    }
}
