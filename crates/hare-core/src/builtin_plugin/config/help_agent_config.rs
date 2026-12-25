//! AI 助手配置组件：声明「问 AI」所选对话模型与可选思考深度覆盖。
//!
//! 配置 id 与设置结构由消费侧（`core/agent/settings.rs`）拥有，本组件仅承载
//! schema、校验与持久化；界面由「问 AI」内部设置抽屉承载，不再挂靠常规设置页。

use crate::core::agent::{HELP_AGENT_CONFIG_ID, HelpAgentSettings};
use crate::core::config::setting_builders::SchemaBuilder;
use crate::plugin_framework::builtin_registry::{ConfigEntry, InventoryContext};
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, ModelPickerFilter, SettingDefinition,
};
use parking_lot::RwLock;
use std::sync::Arc;

/// 允许的思考深度覆盖取值集合（空串表示跟随模型默认设置）。
const ALLOWED_REASONING_EFFORTS: &[&str] = &["", "none", "low", "medium", "high"];

/// AI 助手配置组件。
pub struct HelpAgentConfigComponent {
    /// 提供组件 ID、名称、类型等基础元数据。
    core: ComponentCore,
    /// 仅 `apply_settings` 写入的强类型配置快照。
    settings: RwLock<HelpAgentSettings>,
}

impl HelpAgentConfigComponent {
    /// 创建 AI 助手配置组件实例。
    pub fn new() -> Self {
        Self {
            core: ComponentCore::new(
                HELP_AGENT_CONFIG_ID.to_string(),
                t_key!("help-agent-config", "name").to_string(),
                t_key!("help-agent-config", "description").to_string(),
                ComponentType::Core,
                55,
            ),
            settings: RwLock::new(HelpAgentSettings::default()),
        }
    }
}

impl Default for HelpAgentConfigComponent {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Configurable for HelpAgentConfigComponent {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::model(
                "model_id",
                t_key!("help-agent-config", "fields.model_id.label"),
                t_key!("help-agent-config", "fields.model_id.desc"),
                ModelPickerFilter::chat(),
            )
            .note(t_key!("help-agent-config", "fields.model_id.note"))
            .group(t_key!("help-agent-config", "groups.assistant"))
            .order(0)
            .default("")
            .build(),
            SchemaBuilder::select(
                "reasoning_effort",
                t_key!("help-agent-config", "fields.reasoning_effort.label"),
                t_key!("help-agent-config", "fields.reasoning_effort.desc"),
            )
            .options_with_labels(&[
                (
                    "",
                    t_key!("help-agent-config", "options.reasoning_effort.follow"),
                ),
                (
                    "none",
                    t_key!("help-agent-config", "options.reasoning_effort.none"),
                ),
                (
                    "low",
                    t_key!("help-agent-config", "options.reasoning_effort.low"),
                ),
                (
                    "medium",
                    t_key!("help-agent-config", "options.reasoning_effort.medium"),
                ),
                (
                    "high",
                    t_key!("help-agent-config", "options.reasoning_effort.high"),
                ),
            ])
            .group(t_key!("help-agent-config", "groups.assistant"))
            .order(1)
            .default("")
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        let current = self.settings.read().clone();
        serde_json::json!({
            "model_id": current.model_id,
            "reasoning_effort": current.reasoning_effort.unwrap_or_default(),
        })
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        // 解析失败返回错误拒绝保存：静默回退默认会清空已保存的助手模型。
        let mut parsed: HelpAgentSettings = serde_json::from_value(settings)
            .map_err(|e| ConfigError::ValidationFailed(format!("AI 助手配置解析失败: {e}")))?;
        parsed.model_id = parsed.model_id.trim().to_string();
        parsed.reasoning_effort = parsed
            .reasoning_effort
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        *self.settings.write() = parsed;
        Ok(())
    }

    async fn validate_settings(&self, settings: &serde_json::Value) -> Result<(), ConfigError> {
        if let Some(model_id) = settings.get("model_id").and_then(|v| v.as_str()) {
            let model_id = model_id.trim();
            if !model_id.is_empty() && !model_id.contains('/') {
                return Err(ConfigError::ValidationFailed(
                    "模型 id 需为 {provider}/{model} 形式".to_string(),
                ));
            }
        }
        if let Some(val) = settings.get("reasoning_effort")
            && !val.is_null()
        {
            let Some(effort) = val.as_str() else {
                return Err(ConfigError::ValidationFailed(
                    "reasoning_effort 必须为字符串或 null".to_string(),
                ));
            };
            if !ALLOWED_REASONING_EFFORTS.contains(&effort.trim()) {
                return Err(ConfigError::ValidationFailed(format!(
                    "不支持的 reasoning_effort 取值: {effort}"
                )));
            }
        }
        Ok(())
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

fn build_help_agent_config(_ctx: &InventoryContext) -> Arc<dyn Configurable> {
    Arc::new(HelpAgentConfigComponent::new())
}

::inventory::submit! {
    ConfigEntry {
        component_id: HELP_AGENT_CONFIG_ID,
        priority: 55,
        factory: build_help_agent_config,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::config::WidgetHint;

    #[test]
    fn help_agent_schema_exposes_native_model_picker_and_reasoning_effort() {
        let component = HelpAgentConfigComponent::new();
        assert!(
            component.config_actions().is_empty(),
            "原生模型选择器不再需要 list_chat_models 动作"
        );
        let contribution = component
            .settings_contribution()
            .expect("help-agent-config schema 应合法");
        contribution
            .validate_values(&component.get_settings())
            .expect("默认设置应通过 schema 校验");

        let model_meta = contribution
            .ui
            .iter()
            .find(|item| item.pointer == "/model_id")
            .expect("model_id 元数据应存在");
        assert_eq!(
            model_meta.widget,
            Some(WidgetHint::Model {
                filter: ModelPickerFilter::chat(),
            })
        );
        assert!(model_meta.action.is_none());

        let effort_meta = contribution
            .ui
            .iter()
            .find(|item| item.pointer == "/reasoning_effort")
            .expect("reasoning_effort 元数据应存在");
        assert_eq!(effort_meta.widget, Some(WidgetHint::Select));
    }

    #[tokio::test]
    async fn help_agent_validate_and_apply_normalizes_reasoning_effort() {
        let component = HelpAgentConfigComponent::new();

        component
            .validate_settings(&serde_json::json!({
                "model_id": "anthropic/claude-sonnet-5-5",
                "reasoning_effort": "medium"
            }))
            .await
            .unwrap();
        component
            .apply_settings(serde_json::json!({
                "model_id": " anthropic/claude-sonnet-5-5 ",
                "reasoning_effort": "medium"
            }))
            .await
            .unwrap();
        assert_eq!(
            component.get_settings(),
            serde_json::json!({
                "model_id": "anthropic/claude-sonnet-5-5",
                "reasoning_effort": "medium"
            })
        );

        // 空串归一化为跟随模型（输出 "" 以对齐 select schema）
        component
            .apply_settings(serde_json::json!({
                "model_id": "anthropic/claude-sonnet-5-5",
                "reasoning_effort": ""
            }))
            .await
            .unwrap();
        assert_eq!(component.settings.read().reasoning_effort, None);
        assert_eq!(component.get_settings()["reasoning_effort"], "");

        // 非法值被拦截
        assert!(
            component
                .validate_settings(&serde_json::json!({
                    "model_id": "invalid-without-slash",
                    "reasoning_effort": ""
                }))
                .await
                .is_err()
        );
        assert!(
            component
                .validate_settings(&serde_json::json!({
                    "model_id": "anthropic/claude-sonnet-5-5",
                    "reasoning_effort": "ultra"
                }))
                .await
                .is_err()
        );
    }
}
