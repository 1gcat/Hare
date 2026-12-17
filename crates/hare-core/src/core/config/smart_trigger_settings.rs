//! 第一候选项智能触发配置（`smart-trigger-config`）的强类型存储结构与组件 ID。
//!
//! 属于 L2 `core/config/`：供 L3（`PluginManager` 卸载清理、`SessionDispatcher` 同步禁用清单）、
//! L4（`SmartTriggerConfigComponent`）、L6（`kernel` 启动同步）与宿主设置页共同引用，
//! 消除 `plugin_framework` → `builtin_plugin` 的反向依赖。

use serde::{Deserialize, Serialize};

/// 第一候选项智能触发配置组件 ID（kebab-case 且以 `-config` 结尾）。
pub const SMART_TRIGGER_CONFIG_ID: &str = "smart-trigger-config";

/// 智能触发配置的强类型结构，反序列化自 `smart-trigger-config` 组件的 settings 段。
///
/// 所有字段均标注 `#[serde(default)]` 以兼容缺字段的旧配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartTriggerSettings {
    /// 已关闭第一候选项智能触发的插件 ID 列表（仅影响第一候选触发，保留短指令与热键）。
    #[serde(rename = "disabled_plugins", default)]
    pub disabled_plugins: Vec<String>,
}

impl SmartTriggerSettings {
    /// 判断指定插件的第一候选项智能触发是否处于启用状态（不在禁用列表中即启用）。
    ///
    /// 参数：`plugin_id` - 插件唯一 ID。
    /// 返回：未禁用返回 `true`，已禁用返回 `false`。
    pub fn is_plugin_enabled(&self, plugin_id: &str) -> bool {
        !self.disabled_plugins.iter().any(|id| id == plugin_id)
    }

    /// 切换指定插件的第一候选项智能触发启用状态（原地更新并保持无重复）。
    ///
    /// 参数：`plugin_id` - 插件唯一 ID（首尾空白会被裁剪，空白串直接忽略）；`enabled` - 目标启用状态。
    /// 返回：无。
    pub fn set_plugin_enabled(&mut self, plugin_id: &str, enabled: bool) {
        let trimmed = plugin_id.trim();
        if trimmed.is_empty() {
            return;
        }
        if enabled {
            self.disabled_plugins.retain(|id| id != trimmed);
        } else if !self.disabled_plugins.iter().any(|id| id == trimmed) {
            self.disabled_plugins.push(trimmed.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_plugin_enabled_is_idempotent_and_ignores_blank_ids() {
        let mut settings = SmartTriggerSettings::default();
        assert!(settings.is_plugin_enabled("translator"));

        settings.set_plugin_enabled("   ", false);
        assert!(settings.disabled_plugins.is_empty());

        settings.set_plugin_enabled(" translator ", false);
        settings.set_plugin_enabled("translator", false);
        assert!(!settings.is_plugin_enabled("translator"));
        assert_eq!(settings.disabled_plugins, vec!["translator".to_string()]);

        settings.set_plugin_enabled("translator", true);
        assert!(settings.is_plugin_enabled("translator"));
        assert!(settings.disabled_plugins.is_empty());
    }
}
