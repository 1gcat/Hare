//! 配置修改提案工具：校验拟修改的配置补丁并向用户弹出确认框，绝不静默写盘。
//!
//! 流程：校验组件与字段存在性 → 拒绝只读与敏感字段 → 合并补丁并调用 `ConfigManager::validate_settings`
//! 预检 → 通过后发出 `AgentUiAction::RequestActionConfirm`，等待用户点击确认后才由宿主写入配置。

use super::AgentTool;
use super::get_settings::mask_sensitive_at;
use crate::core::agent::AgentStreamEvent;
use crate::core::agent::actions::{
    AgentActionProposal, AgentSettingChange, AgentUiAction, apply_settings_patch, read_setting_path,
};
use crate::core::agent::manual::SettingsManual;
use crate::core::config::ConfigManager;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::mpsc;

/// 提议修改指定组件设置的工具（强制经 schema 预检与用户弹窗确认）。
///
/// 仅在 `core::agent` 工具循环内构造与调用；自身不执行任何配置写操作。
pub struct ProposeUpdateSettingsTool {
    /// 配置管理器（只读查询当前值 + schema 预检）。
    config: Arc<ConfigManager>,
    /// 本轮会话的设置说明书（字段存在性、只读/敏感属性与译文来源）。
    manual: Arc<SettingsManual>,
    /// 流式事件通道发送端，用于推送确认弹窗请求。
    ui_tx: mpsc::Sender<AgentStreamEvent>,
}

impl ProposeUpdateSettingsTool {
    /// 创建配置修改提案工具。
    ///
    /// 参数：`config` - 配置管理器；`manual` - 设置说明书；`ui_tx` - 流式事件发送端。
    /// 返回：初始化完成的 `ProposeUpdateSettingsTool`。
    pub fn new(
        config: Arc<ConfigManager>,
        manual: Arc<SettingsManual>,
        ui_tx: mpsc::Sender<AgentStreamEvent>,
    ) -> Self {
        Self {
            config,
            manual,
            ui_tx,
        }
    }
}

#[async_trait]
impl AgentTool for ProposeUpdateSettingsTool {
    fn name(&self) -> &'static str {
        "propose_update_settings"
    }

    fn description(&self) -> &'static str {
        "提议修改某个设置组件的一项或多项配置字段，并在设置窗口弹出确认框供用户审查和确认。\
本工具绝不会静默改写配置：会先校验字段与取值合法性，只有用户点击确认后才会生效。\
请先通过 get_settings 查看当前值；同一组件的多个改动请合并在一次调用的 changes 中；禁止修改只读或敏感字段。"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "component_id": {
                    "type": "string",
                    "description": "目标组件 id（取说明书组件标题括号中的 id）"
                },
                "changes": {
                    "type": "object",
                    "description": "要修改的字段键值映射，键为说明书中的字段 key，值为目标 JSON 值"
                },
                "reason": {
                    "type": "string",
                    "description": "向用户展示的一句话改动说明（改了什么、效果是什么）"
                }
            },
            "required": ["component_id", "changes", "reason"]
        })
    }

    async fn execute(&self, arguments: &Value) -> String {
        let Some(component_id) = arguments
            .get("component_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return "参数错误：缺少非空 component_id".to_string();
        };
        let Some(changes) = arguments.get("changes").and_then(Value::as_object) else {
            return "参数错误：changes 必须为非空 JSON 对象".to_string();
        };
        if changes.is_empty() {
            return "参数错误：changes 不能为空对象".to_string();
        }
        let reason = arguments
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("按你的要求修改设置")
            .to_string();

        if !self.manual.has_component(component_id) {
            return format!("未找到组件 '{component_id}'；请使用说明书中存在的组件 id");
        }
        let Some(current) = self.config.get_settings(component_id) else {
            return format!("无法读取组件 '{component_id}' 的当前设置");
        };

        let sensitive_keys: Vec<String> = self
            .manual
            .sensitive_keys_for(component_id)
            .into_iter()
            .map(str::to_string)
            .collect();
        for key in changes.keys() {
            if !self.manual.has_field(component_id, key)
                && current.as_object().is_none_or(|map| !map.contains_key(key))
            {
                return format!(
                    "组件 '{component_id}' 中不存在字段 '{key}'；请先核对说明书与 get_settings 返回的键名"
                );
            }
            if self.manual.field_is_read_only(component_id, key) {
                return format!("拒绝修改：字段 '{key}' 为只读字段，不可通过助手修改");
            }
            let ancestor_prefix = format!("{key}.");
            if self.manual.field_is_sensitive(component_id, key)
                || sensitive_keys
                    .iter()
                    .any(|s| s == key || s.starts_with(&ancestor_prefix))
            {
                return format!(
                    "拒绝修改：字段 '{key}' 为敏感字段或包含敏感字段（如密钥/令牌），请由用户直接在设置页手动配置"
                );
            }
        }

        let mut candidate = current.clone();
        if !apply_settings_patch(&mut candidate, changes) {
            return format!("组件 '{component_id}' 的目标字段已经是期望值，无需修改。");
        }

        if let Err(error) = self.config.validate_settings(component_id, candidate).await {
            return format!(
                "配置预检未通过（未弹出确认框）：{error}；请检查字段类型与取值范围后重试"
            );
        }

        let component_name = self
            .manual
            .component_name(component_id)
            .unwrap_or(component_id)
            .to_string();
        let items: Vec<AgentSettingChange> = changes
            .iter()
            .filter_map(|(key, new_val)| {
                let mut old_val = read_setting_path(&current, key);
                mask_sensitive_at(&mut old_val, key, &sensitive_keys);
                let mut masked_new_val = new_val.clone();
                mask_sensitive_at(&mut masked_new_val, key, &sensitive_keys);
                if old_val == masked_new_val {
                    return None;
                }
                let field_label = self
                    .manual
                    .field_label(component_id, key)
                    .unwrap_or(key.as_str())
                    .to_string();
                Some(AgentSettingChange {
                    field_key: key.clone(),
                    field_label,
                    old_value: old_val,
                    new_value: masked_new_val,
                })
            })
            .collect();

        let proposal = AgentActionProposal::UpdateSettings {
            component_id: component_id.to_string(),
            component_name: component_name.clone(),
            changes: changes.clone(),
            items,
            reason,
        };
        if self
            .ui_tx
            .send(AgentStreamEvent::UiAction(
                AgentUiAction::RequestActionConfirm { proposal },
            ))
            .await
            .is_err()
        {
            return "弹窗失败：设置窗口事件通道已关闭".to_string();
        }

        format!(
            "已向用户弹出「{component_name} ({component_id})」的修改确认框，等待用户点击确认后才会写入生效。\
请简短告知用户可在确认弹窗中核对变更并确认应用。"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent::manual::{ManualComponent, ManualField};
    use crate::core::config::setting_builders::SchemaBuilder;
    use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
    use serde_json::json;

    struct DemoSettingsStub {
        core: ComponentCore,
    }

    impl Configurable for DemoSettingsStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            vec![
                SchemaBuilder::select("theme", "主题", "")
                    .options_with_labels(&[("light", "浅色"), ("dark", "深色")])
                    .default(json!("light"))
                    .build(),
                SchemaBuilder::text("api_key", "密钥", "")
                    .sensitive(true)
                    .build(),
                SchemaBuilder::text("version", "版本", "")
                    .editable(false)
                    .build(),
            ]
        }

        fn get_settings(&self) -> Value {
            json!({
                "theme": "light",
                "api_key": "sk-old",
                "version": "1.0"
            })
        }
    }

    fn test_manual() -> Arc<SettingsManual> {
        Arc::new(SettingsManual::from_parts(
            vec![ManualComponent {
                id: "demo-config".to_string(),
                name: "演示".to_string(),
                description: String::new(),
            }],
            vec![
                ManualField {
                    component_id: "demo-config".to_string(),
                    component_name: "演示".to_string(),
                    key: "theme".to_string(),
                    label: "主题".to_string(),
                    description: String::new(),
                    note: String::new(),
                    group: String::new(),
                    read_only: false,
                    hidden_in_settings: false,
                    condition: String::new(),
                    value_hint: String::new(),
                    sensitive: false,
                },
                ManualField {
                    component_id: "demo-config".to_string(),
                    component_name: "演示".to_string(),
                    key: "api_key".to_string(),
                    label: "密钥".to_string(),
                    description: String::new(),
                    note: String::new(),
                    group: String::new(),
                    read_only: false,
                    hidden_in_settings: false,
                    condition: String::new(),
                    value_hint: String::new(),
                    sensitive: true,
                },
                ManualField {
                    component_id: "demo-config".to_string(),
                    component_name: "演示".to_string(),
                    key: "version".to_string(),
                    label: "版本".to_string(),
                    description: String::new(),
                    note: String::new(),
                    group: String::new(),
                    read_only: true,
                    hidden_in_settings: false,
                    condition: String::new(),
                    value_hint: String::new(),
                    sensitive: false,
                },
            ],
        ))
    }

    #[tokio::test]
    async fn propose_update_settings_rejects_readonly_sensitive_and_emits_valid_proposal() {
        let dir = tempfile::tempdir().unwrap();
        let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
        cm.register(Arc::new(DemoSettingsStub {
            core: ComponentCore::new(
                "demo-config".to_string(),
                "演示".to_string(),
                String::new(),
                ComponentType::Core,
                0,
            ),
        }))
        .await
        .unwrap();

        let (tx, mut rx) = mpsc::channel(8);
        let tool = ProposeUpdateSettingsTool::new(cm.clone(), test_manual(), tx);

        // 拒绝修改敏感字段
        let sens_res = tool
            .execute(&json!({
                "component_id": "demo-config",
                "changes": { "api_key": "sk-new" },
                "reason": "改密钥"
            }))
            .await;
        assert!(sens_res.contains("敏感字段"), "{sens_res}");
        assert!(rx.try_recv().is_err());

        // 拒绝修改只读字段
        let ro_res = tool
            .execute(&json!({
                "component_id": "demo-config",
                "changes": { "version": "2.0" },
                "reason": "改版本"
            }))
            .await;
        assert!(ro_res.contains("只读字段"), "{ro_res}");
        assert!(rx.try_recv().is_err());

        // 拒绝非法枚举值（schema 预检拦截）
        let bad_val_res = tool
            .execute(&json!({
                "component_id": "demo-config",
                "changes": { "theme": "neon" },
                "reason": "非法主题"
            }))
            .await;
        assert!(bad_val_res.contains("预检未通过"), "{bad_val_res}");
        assert!(rx.try_recv().is_err());

        // 合法修改发出确认提案且不直接改写 ConfigManager
        let ok_res = tool
            .execute(&json!({
                "component_id": "demo-config",
                "changes": { "theme": "dark" },
                "reason": "切到深色主题"
            }))
            .await;
        assert!(ok_res.contains("确认框"), "{ok_res}");
        assert_eq!(
            cm.get_settings("demo-config").unwrap()["theme"],
            json!("light")
        );
        match rx.recv().await {
            Some(AgentStreamEvent::UiAction(AgentUiAction::RequestActionConfirm {
                proposal:
                    AgentActionProposal::UpdateSettings {
                        component_id,
                        items,
                        ..
                    },
            })) => {
                assert_eq!(component_id, "demo-config");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].field_key, "theme");
                assert_eq!(items[0].old_value, json!("light"));
                assert_eq!(items[0].new_value, json!("dark"));
            }
            other => panic!("预期收到 UpdateSettings 确认提案，实际: {other:?}"),
        }
    }

    /// 验证 `model-config` 的密钥脱敏、敏感祖先键写入拦截以及非敏感组件字段修改放行。
    #[tokio::test]
    async fn propose_update_settings_rejects_sensitive_ancestor_key_and_allows_non_sensitive_nested_key()
     {
        use crate::builtin_plugin::config::help_agent_config::HelpAgentConfigComponent;
        use crate::builtin_plugin::config::model_config::ModelConfigComponent;
        use crate::core::agent::tools::GetSettingsTool;
        use crate::core::agent::{HELP_AGENT_CONFIG_ID, MASK};
        use crate::core::i18n::I18nManager;
        use crate::core::model::MODEL_CONFIG_ID;

        let dir = tempfile::tempdir().unwrap();
        let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
        let model_cfg = Arc::new(ModelConfigComponent::new());
        cm.register(model_cfg).await.unwrap();
        cm.register(Arc::new(HelpAgentConfigComponent::new()))
            .await
            .unwrap();
        cm.apply_settings(
            MODEL_CONFIG_ID,
            json!({
                "providers": [{
                    "id": "deepseek",
                    "name": "DeepSeek",
                    "protocol": "openai_compatible",
                    "base_url": "https://api.deepseek.com/v1",
                    "api_key": "sk-secret",
                    "enabled": true,
                    "models": [{ "name": "deepseek-chat", "kind": "chat" }]
                }]
            }),
        )
        .await
        .unwrap();

        let i18n =
            I18nManager::load(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales"));
        i18n.set_language("zh-Hans");
        let manual = Arc::new(SettingsManual::build(&cm, &i18n));
        let rendered_manual = manual.render(&[], &std::collections::HashMap::new());
        assert!(
            !rendered_manual.contains("components.model-config."),
            "model-config 说明书不应包含未翻译的原始 i18n key: {rendered_manual}"
        );

        // 1. GetSettingsTool 必须遮蔽 providers[0].api_key，绝不泄漏明文密钥
        let get_tool = GetSettingsTool::new(
            cm.clone(),
            manual
                .sensitive_keys()
                .into_iter()
                .map(str::to_string)
                .collect(),
        );
        let read_out = get_tool
            .execute(&json!({ "component_id": MODEL_CONFIG_ID }))
            .await;
        assert!(
            !read_out.contains("sk-secret"),
            "get_settings 不得暴露明文 api_key: {read_out}"
        );
        assert!(
            read_out.contains(MASK),
            "get_settings 应将 api_key 替换为脱敏占位符: {read_out}"
        );

        let (tx, mut rx) = mpsc::channel(8);
        let propose_tool = ProposeUpdateSettingsTool::new(cm.clone(), manual, tx);

        // 2. 尝试通过祖先键 `providers` 或直接敏感路径 `providers.api_key` 修改 -> 必须命中敏感字段写保护并拒绝
        let ancestor_refusal = propose_tool
            .execute(&json!({
                "component_id": MODEL_CONFIG_ID,
                "changes": { "providers": [] },
                "reason": "清空提供商列表"
            }))
            .await;
        assert!(
            ancestor_refusal.contains("敏感字段"),
            "祖先键包含敏感子字段时必须拒绝修改: {ancestor_refusal}"
        );
        assert!(rx.try_recv().is_err(), "被拒绝的祖先键修改不得发出确认提案");

        let direct_sensitive_refusal = propose_tool
            .execute(&json!({
                "component_id": MODEL_CONFIG_ID,
                "changes": { "providers.api_key": "sk-hack" },
                "reason": "覆写密钥"
            }))
            .await;
        assert!(
            direct_sensitive_refusal.contains("敏感字段"),
            "直接修改敏感字段必须拒绝: {direct_sensitive_refusal}"
        );
        assert!(rx.try_recv().is_err());

        // 3. 修改非敏感组件字段 `help-agent-config.model_id` -> 允许通过预检并发出有效确认提案
        let allow_res = propose_tool
            .execute(&json!({
                "component_id": HELP_AGENT_CONFIG_ID,
                "changes": { "model_id": "deepseek/deepseek-chat" },
                "reason": "为问 AI 选择对话模型"
            }))
            .await;
        assert!(allow_res.contains("确认框"), "{allow_res}");
        match rx.recv().await {
            Some(AgentStreamEvent::UiAction(AgentUiAction::RequestActionConfirm {
                proposal:
                    AgentActionProposal::UpdateSettings {
                        component_id,
                        items,
                        ..
                    },
            })) => {
                assert_eq!(component_id, HELP_AGENT_CONFIG_ID);
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].field_key, "model_id");
                assert_eq!(items[0].old_value, json!(""));
                assert_eq!(items[0].new_value, json!("deepseek/deepseek-chat"));
            }
            other => panic!(
                "预期收到 help-agent-config.model_id 的 UpdateSettings 提案，实际: {other:?}"
            ),
        }
    }
}
