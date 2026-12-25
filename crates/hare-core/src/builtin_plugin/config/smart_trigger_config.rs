//! 第一候选项智能触发配置组件与隐式反馈持久化桥接。
//!
//! 职责：
//! 1. 持久化按插件关闭第一候选项智能触发的禁用清单 `SmartTriggerSettings`；
//! 2. 对外提供严格配置校验（保护 `PUT /v1/config/{id}/settings` 与文件恢复链路不被非法载荷清空）；
//! 3. 绑定共享 `Arc<TriggerFeedbackStore>` 并通过 `runtime_state()` / `restore_runtime_state()`
//!    复用 `ConfigManager` 的 `runtime_state.json` 读写通道。

use crate::core::config::setting_builders::SchemaBuilder;
use crate::core::config::smart_trigger_settings::{SMART_TRIGGER_CONFIG_ID, SmartTriggerSettings};
use crate::plugin_framework::builtin_registry::{ConfigEntry, InventoryContext};
use crate::plugin_framework::trigger_feedback::{TriggerFeedbackSnapshot, TriggerFeedbackStore};
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, PrimitiveType, SettingDefinition,
};
use parking_lot::RwLock;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::warn;

/// 第一候选项智能触发配置组件（`ComponentType::Core`）。
///
/// 通过 `inventory::submit!` 自动注册到 `ConfigManager`，同时承载 `disabled_plugins` 配置持久化
/// 与共享 `TriggerFeedbackStore` 的 `runtime_state.json` 运行态桥接。
pub struct SmartTriggerConfigComponent {
    /// 组件身份、名称、类型与排序元数据。
    core: ComponentCore,
    /// 当前生效的强类型设置；使用 `RwLock` 提供内部可变性，仅在 `apply_settings` 时写入。
    settings: RwLock<SmartTriggerSettings>,
    /// 共享的第一候选项隐式反馈内存存储，供 `runtime_state` / `restore_runtime_state` 读写。
    feedback_store: Arc<TriggerFeedbackStore>,
}

impl SmartTriggerConfigComponent {
    /// 构造绑定指定 `TriggerFeedbackStore` 的配置组件。
    ///
    /// 参数：`feedback_store` 为与 `SessionDispatcher` 共享的反馈存储实例。
    pub fn new(feedback_store: Arc<TriggerFeedbackStore>) -> Self {
        Self {
            core: ComponentCore::new(
                SMART_TRIGGER_CONFIG_ID.to_string(),
                t_key!("smart-trigger-config", "name").to_string(),
                t_key!("smart-trigger-config", "description").to_string(),
                ComponentType::Core,
                52,
            ),
            settings: RwLock::new(SmartTriggerSettings::default()),
            feedback_store,
        }
    }

    /// 返回组件绑定的共享 `TriggerFeedbackStore` 引用。
    pub fn feedback_store(&self) -> Arc<TriggerFeedbackStore> {
        Arc::clone(&self.feedback_store)
    }
}

impl Default for SmartTriggerConfigComponent {
    fn default() -> Self {
        Self::new(Arc::new(TriggerFeedbackStore::new()))
    }
}

#[async_trait]
impl Configurable for SmartTriggerConfigComponent {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::array(
                "disabled_plugins",
                t_key!("smart-trigger-config", "fields.disabled_plugins.label"),
                t_key!("smart-trigger-config", "fields.disabled_plugins.desc"),
            )
            .group(t_key!("smart-trigger-config", "groups.smartTrigger"))
            .order(0)
            .primitive_item(PrimitiveType::Text)
            .default(serde_json::json!([]))
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(&*self.settings.read()).unwrap_or_default()
    }

    /// 严格校验配置载荷：拒绝非对象、未知键、`disabled_plugins` 非数组及含非字符串/空字符串元素。
    async fn validate_settings(&self, settings: &serde_json::Value) -> Result<(), ConfigError> {
        if !settings.is_object() {
            return Err(ConfigError::ValidationFailed(
                "智能触发配置根节点必须是 JSON 对象".to_string(),
            ));
        }

        let contribution = self.settings_contribution()?;
        contribution
            .validate_values(settings)
            .map_err(ConfigError::ValidationFailed)?;

        if let Some(items) = settings.get("disabled_plugins") {
            let arr = items.as_array().ok_or_else(|| {
                ConfigError::ValidationFailed("disabled_plugins 必须是字符串数组".to_string())
            })?;
            for item in arr {
                let plugin_id = item.as_str().ok_or_else(|| {
                    ConfigError::ValidationFailed(
                        "disabled_plugins 数组元素必须是字符串".to_string(),
                    )
                })?;
                if plugin_id.trim().is_empty() {
                    return Err(ConfigError::ValidationFailed(
                        "disabled_plugins 不允许包含空白插件 ID".to_string(),
                    ));
                }
            }
        }

        Ok(())
    }

    /// 先严格校验并反序列化，拒绝非法载荷（绝不静默重置为默认值），去重后写入内部状态。
    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        self.validate_settings(&settings).await?;
        let mut parsed: SmartTriggerSettings = serde_json::from_value(settings)
            .map_err(|e| ConfigError::ValidationFailed(format!("智能触发配置解析失败: {e}")))?;

        let mut seen = HashSet::with_capacity(parsed.disabled_plugins.len());
        parsed.disabled_plugins = parsed
            .disabled_plugins
            .into_iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty() && seen.insert(id.clone()))
            .collect();

        *self.settings.write() = parsed;
        Ok(())
    }

    /// 导出第一候选项隐式反馈运行态快照（写入 `runtime_state.json`）。
    fn runtime_state(&self) -> Option<serde_json::Value> {
        serde_json::to_value(self.feedback_store.snapshot()).ok()
    }

    /// 从持久化的运行态恢复隐式反馈存储；损坏时记录告警并保持可用状态。
    fn restore_runtime_state(&self, state: serde_json::Value) {
        match serde_json::from_value::<TriggerFeedbackSnapshot>(state) {
            Ok(snapshot) => self.feedback_store.restore(snapshot),
            Err(err) => warn!(
                "[SmartTriggerConfigComponent] 运行态恢复失败，保留空反馈状态: {}",
                err
            ),
        }
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

/// `inventory` 工厂函数：构造注册到 `ConfigManager` 的 `SmartTriggerConfigComponent`。
fn build_smart_trigger_config(ctx: &InventoryContext) -> Arc<dyn Configurable> {
    Arc::new(SmartTriggerConfigComponent::new(
        ctx.session_dispatcher().feedback_store(),
    ))
}

inventory::submit! {
    ConfigEntry {
        component_id: SMART_TRIGGER_CONFIG_ID,
        priority: 52,
        factory: build_smart_trigger_config,
    }
}

#[cfg(test)]
mod tests {
    use super::SmartTriggerConfigComponent;
    use crate::core::config::smart_trigger_settings::{
        SMART_TRIGGER_CONFIG_ID, SmartTriggerSettings,
    };
    use crate::plugin_framework::trigger_feedback::TriggerFeedbackStore;
    use hare_plugin_api::config::Configurable;
    use serde_json::json;
    use std::sync::Arc;

    /// 校验默认配置合法性，并拒绝非对象、`disabled_plugins` 非数组、含非字符串元素及未知键等非法载荷。
    #[tokio::test]
    async fn smart_trigger_config_validate_rejects_invalid_payload() {
        let store = Arc::new(TriggerFeedbackStore::new());
        let component = SmartTriggerConfigComponent::new(Arc::clone(&store));
        assert_eq!(component.component_id(), SMART_TRIGGER_CONFIG_ID);
        assert!(Arc::ptr_eq(&component.feedback_store(), &store));
        assert!(component.settings_contribution().is_ok());

        let defaults = component.get_settings();
        assert_eq!(defaults, json!({ "disabled_plugins": [] }));
        assert!(
            component.validate_settings(&defaults).await.is_ok(),
            "默认空禁用列表应通过校验"
        );

        // 先应用一组合法设置，确保后续非法写入不会静默清空已保存配置
        component
            .apply_settings(
                json!({ "disabled_plugins": ["translator", "url-detect", "translator"] }),
            )
            .await
            .expect("合法设置应保存成功");
        let expected_saved: SmartTriggerSettings =
            serde_json::from_value(component.get_settings()).unwrap();
        assert_eq!(
            expected_saved.disabled_plugins,
            vec!["translator".to_string(), "url-detect".to_string()]
        );

        let invalid_payloads = [
            json!(null),
            json!([]),
            json!("translator"),
            json!(123),
            json!(true),
            json!({ "disabled_plugins": "translator" }),
            json!({ "disabled_plugins": 42 }),
            json!({ "disabled_plugins": ["translator", 123] }),
            json!({ "disabled_plugins": [null] }),
            json!({ "disabled_plugins": [true] }),
            json!({ "disabled_plugins": ["   "] }),
            json!({ "disabled_plugins": [], "unknown_key": true }),
        ];

        for payload in &invalid_payloads {
            assert!(
                component.validate_settings(payload).await.is_err(),
                "validate_settings 应拒绝非法载荷: {payload}"
            );
            assert!(
                component.apply_settings(payload.clone()).await.is_err(),
                "apply_settings 应拒绝非法载荷: {payload}"
            );
            assert_eq!(
                component.get_settings(),
                json!({ "disabled_plugins": ["translator", "url-detect"] }),
                "非法写入后不得静默清空已有配置: {payload}"
            );
        }

        // runtime_state / restore_runtime_state 往返同步共享 TriggerFeedbackStore
        store.record_confirm("calculator", "expr", "1+2", false);
        let runtime = component
            .runtime_state()
            .expect("应导出 TriggerFeedbackStore 运行态快照");

        let restored_store = Arc::new(TriggerFeedbackStore::new());
        let restored_component = SmartTriggerConfigComponent::new(Arc::clone(&restored_store));
        restored_component.restore_runtime_state(runtime);
        assert!(
            restored_store.affinity_score("calculator", "expr") > 0.5,
            "restore_runtime_state 应恢复共享 TriggerFeedbackStore 数据"
        );

        // 损坏的运行态 JSON 只告警不崩溃，且保留已有状态或安全降级
        restored_component.restore_runtime_state(json!("corrupted"));
    }

    /// 校验单插件智能触发开关经 `ConfigManager::apply_settings` 持久化并可跨实例往返恢复。
    #[tokio::test]
    async fn toggle_disabled_plugin_persists_and_roundtrips() {
        use crate::core::config::manager::ConfigManager;

        let temp_dir = std::env::temp_dir().join(format!(
            "hare-smart-trigger-roundtrip-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let cm1 = ConfigManager::new(temp_dir.clone());
        let comp1 = Arc::new(SmartTriggerConfigComponent::new(Arc::new(
            TriggerFeedbackStore::new(),
        )));
        cm1.register(comp1).await.unwrap();

        // 默认所有插件智能触发开启
        let mut settings: SmartTriggerSettings =
            serde_json::from_value(cm1.get_settings(SMART_TRIGGER_CONFIG_ID).unwrap()).unwrap();
        assert!(settings.is_plugin_enabled("translator"));
        assert!(settings.is_plugin_enabled("calculator"));

        // 关闭 translator 与 calculator，持久化写入
        settings.set_plugin_enabled("translator", false);
        settings.set_plugin_enabled("calculator", false);
        settings.set_plugin_enabled("translator", false); // 幂等去重
        cm1.apply_settings(
            SMART_TRIGGER_CONFIG_ID,
            serde_json::to_value(&settings).unwrap(),
        )
        .await
        .expect("关闭智能触发后保存应成功");

        // 新建 ConfigManager 从同目录重新加载，验证持久化往返
        let cm2 = ConfigManager::new(temp_dir.clone());
        let comp2 = Arc::new(SmartTriggerConfigComponent::new(Arc::new(
            TriggerFeedbackStore::new(),
        )));
        cm2.register(comp2).await.unwrap();
        cm2.load_from_storage().await.expect("从磁盘恢复配置应成功");

        let mut restored: SmartTriggerSettings =
            serde_json::from_value(cm2.get_settings(SMART_TRIGGER_CONFIG_ID).unwrap()).unwrap();
        assert!(!restored.is_plugin_enabled("translator"));
        assert!(!restored.is_plugin_enabled("calculator"));
        assert_eq!(restored.disabled_plugins, vec!["translator", "calculator"]);

        // 重新开启 translator，再次持久化并验证第三实例读回结果
        restored.set_plugin_enabled("translator", true);
        cm2.apply_settings(
            SMART_TRIGGER_CONFIG_ID,
            serde_json::to_value(&restored).unwrap(),
        )
        .await
        .expect("重新开启智能触发后保存应成功");

        let cm3 = ConfigManager::new(temp_dir.clone());
        let comp3 = Arc::new(SmartTriggerConfigComponent::new(Arc::new(
            TriggerFeedbackStore::new(),
        )));
        cm3.register(comp3).await.unwrap();
        cm3.load_from_storage()
            .await
            .expect("第二次从磁盘恢复配置应成功");

        let final_settings: SmartTriggerSettings =
            serde_json::from_value(cm3.get_settings(SMART_TRIGGER_CONFIG_ID).unwrap()).unwrap();
        assert!(final_settings.is_plugin_enabled("translator"));
        assert!(!final_settings.is_plugin_enabled("calculator"));
        assert_eq!(final_settings.disabled_plugins, vec!["calculator"]);

        std::fs::remove_dir_all(&temp_dir).ok();
    }
}
