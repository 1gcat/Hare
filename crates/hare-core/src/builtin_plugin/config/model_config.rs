//! 统一模型服务配置组件（`model-config`）。
//!
//! 持有全局默认模型（`defaults`）与多实例提供商列表（`providers`）的 schema、敏感字段声明与持久化校验；
//! 仅由 `ConfigManager` 管理并经 `ModelManager` 消费，不直接发起网络探测。

use crate::core::config::setting_builders::SchemaBuilder;
use crate::core::model::{validate_model_config_settings, ModelConfigSettings, MODEL_CONFIG_ID};
use crate::plugin_framework::builtin_registry::{ConfigEntry, InventoryContext};
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, FieldUiMetadata, SchemaKind,
    SchemaNode, SettingDefinition,
};
use parking_lot::RwLock;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// 统一模型服务配置组件 —— 管理全局默认模型与多实例提供商配置清单。
///
/// 内部使用 `parking_lot::RwLock` 守护 `ModelConfigSettings` 快照：
/// `get_settings()` 短读克隆，`apply_settings()` 校验通过后短写替换（不跨 `.await` 持锁）。
pub struct ModelConfigComponent {
    /// 组件身份核心 metadata（`component_id == MODEL_CONFIG_ID`，优先级 40）。
    core: ComponentCore,
    /// 当前生效的模型配置快照；仅在 `apply_settings()` 校验通过后写入。
    settings: RwLock<ModelConfigSettings>,
}

impl ModelConfigComponent {
    /// 创建默认空配置的统一模型配置组件实例。
    pub fn new() -> Self {
        Self {
            core: ComponentCore::new(
                MODEL_CONFIG_ID.to_string(),
                t_key!("model-config", "name").to_string(),
                t_key!("model-config", "description").to_string(),
                ComponentType::Core,
                40,
            ),
            settings: RwLock::new(ModelConfigSettings::default()),
        }
    }

    /// 按 schema 结构校验与领域不变量校验解析配置 JSON。
    ///
    /// 参数：`settings` - 待校验与解析的组件配置 JSON。
    /// 返回：合法的 `ModelConfigSettings`；schema 违例、JSON 类型不匹配或领域约束违例返回 `ConfigError::ValidationFailed`。
    fn parse_and_validate(&self, settings: &Value) -> Result<ModelConfigSettings, ConfigError> {
        self.settings_contribution()?
            .validate_values(settings)
            .map_err(ConfigError::ValidationFailed)?;
        let parsed: ModelConfigSettings = serde_json::from_value(settings.clone())
            .map_err(|e| ConfigError::ValidationFailed(format!("模型配置解析失败: {e}")))?;
        validate_model_config_settings(&parsed).map_err(ConfigError::ValidationFailed)?;
        Ok(parsed)
    }
}

impl Default for ModelConfigComponent {
    /// 使用出厂默认空配置构造 `ModelConfigComponent`。
    fn default() -> Self {
        Self::new()
    }
}

/// 构造顶层嵌套 `Object` 类型的 `SettingDefinition`。
///
/// 参数：`key` - 顶层字段键名；`label`/`description` - 界面文案 key；`group` - 分组 key；
///       `order` - 组内排序；`default` - 对象默认 JSON；`fields` - 嵌套子字段定义列表。
/// 返回：符合 `SettingsContribution` 校验契约的对象 `SettingDefinition`。
fn object_setting(
    key: &str,
    label: &str,
    description: &str,
    group: &str,
    order: u32,
    default: Value,
    fields: Vec<SettingDefinition>,
) -> SettingDefinition {
    let mut properties = BTreeMap::new();
    let mut ui = Vec::with_capacity(fields.len());
    for field in fields {
        ui.push(field.ui);
        properties.insert(field.key, field.schema);
    }
    SettingDefinition {
        key: key.to_string(),
        schema: SchemaNode {
            kind: SchemaKind::Object {
                properties,
                ui,
                required: BTreeSet::new(),
            },
            default: Some(default),
            nullable: false,
        },
        ui: FieldUiMetadata {
            pointer: format!("/{key}"),
            label: label.to_string(),
            description: description.to_string(),
            note: None,
            group: Some(group.to_string()),
            order,
            visible: true,
            read_only: false,
            sensitive: false,
            visible_when: None,
            widget: None,
            action: None,
            detail_action: None,
            drop: None,
        },
    }
}

/// 构造全局默认模型对象的嵌套字段 schema（对应 `ModelDefaultsSettings`）。
///
/// 返回：`chat_model` 与 `embedding_model` 字段定义列表。
fn defaults_fields_schema() -> Vec<SettingDefinition> {
    vec![
        SchemaBuilder::text(
            "chat_model",
            t_key!("model-config", "fields.defaults.chat_model.label"),
            t_key!("model-config", "fields.defaults.chat_model.desc"),
        )
        .order(0)
        .default("")
        .build(),
        SchemaBuilder::text(
            "embedding_model",
            t_key!("model-config", "fields.defaults.embedding_model.label"),
            t_key!("model-config", "fields.defaults.embedding_model.desc"),
        )
        .order(1)
        .default("")
        .build(),
    ]
}

/// 构造单个模型条目的嵌套字段 schema（对应 `ModelEntryConfig`）。
///
/// 数值可选覆盖字段（`temperature`、`max_tokens`、`top_p`、`dimensions`）均标记 `.nullable(true)`，
/// 并由 `visible_when("kind", ...)` 按模型角色隔离显隐。
/// 返回：模型条目对象的全部字段定义。
fn model_entry_schema() -> Vec<SettingDefinition> {
    vec![
        SchemaBuilder::text(
            "name",
            t_key!("model-config", "fields.models.name.label"),
            t_key!("model-config", "fields.models.name.desc"),
        )
        .order(0)
        .default("")
        .build(),
        SchemaBuilder::text(
            "display_name",
            t_key!("model-config", "fields.models.display_name.label"),
            t_key!("model-config", "fields.models.display_name.desc"),
        )
        .order(1)
        .default("")
        .build(),
        SchemaBuilder::select(
            "kind",
            t_key!("model-config", "fields.models.kind.label"),
            t_key!("model-config", "fields.models.kind.desc"),
        )
        .options_with_labels(&[
            ("chat", t_key!("model-config", "kinds.chat")),
            ("embedding", t_key!("model-config", "kinds.embedding")),
        ])
        .default("chat")
        .order(2)
        .build(),
        SchemaBuilder::boolean(
            "enabled",
            t_key!("model-config", "fields.models.enabled.label"),
            t_key!("model-config", "fields.models.enabled.desc"),
        )
        .default(true)
        .order(3)
        .build(),
        SchemaBuilder::number(
            "temperature",
            t_key!("model-config", "fields.models.temperature.label"),
            t_key!("model-config", "fields.models.temperature.desc"),
        )
        .min(0.0)
        .max(2.0)
        .nullable(true)
        .default(Value::Null)
        .order(4)
        .visible_when("kind", "chat")
        .build(),
        SchemaBuilder::integer(
            "max_tokens",
            t_key!("model-config", "fields.models.max_tokens.label"),
            t_key!("model-config", "fields.models.max_tokens.desc"),
        )
        .min(1.0)
        .nullable(true)
        .default(Value::Null)
        .order(5)
        .visible_when("kind", "chat")
        .build(),
        SchemaBuilder::number(
            "top_p",
            t_key!("model-config", "fields.models.top_p.label"),
            t_key!("model-config", "fields.models.top_p.desc"),
        )
        .min(0.0)
        .max(1.0)
        .nullable(true)
        .default(Value::Null)
        .order(6)
        .visible_when("kind", "chat")
        .build(),
        SchemaBuilder::select(
            "reasoning_effort",
            t_key!("model-config", "fields.models.reasoning_effort.label"),
            t_key!("model-config", "fields.models.reasoning_effort.desc"),
        )
        .options_with_labels(&[
            ("none", t_key!("model-config", "efforts.none")),
            ("low", t_key!("model-config", "efforts.low")),
            ("medium", t_key!("model-config", "efforts.medium")),
            ("high", t_key!("model-config", "efforts.high")),
        ])
        .default("none")
        .order(7)
        .visible_when("kind", "chat")
        .build(),
        SchemaBuilder::multi_select(
            "chat_capabilities",
            t_key!("model-config", "fields.models.chat_capabilities.label"),
            t_key!("model-config", "fields.models.chat_capabilities.desc"),
        )
        .options_with_labels(&[
            (
                "reasoning",
                t_key!("model-config", "capabilities.reasoning"),
            ),
            ("tools", t_key!("model-config", "capabilities.tools")),
        ])
        .default(json!(["reasoning", "tools"]))
        .order(8)
        .visible_when("kind", "chat")
        .build(),
        SchemaBuilder::integer(
            "context_length",
            t_key!("model-config", "fields.models.context_length.label"),
            t_key!("model-config", "fields.models.context_length.desc"),
        )
        .min(0.0)
        .editable(false)
        .default(0)
        .order(9)
        .build(),
        SchemaBuilder::integer(
            "dimensions",
            t_key!("model-config", "fields.models.dimensions.label"),
            t_key!("model-config", "fields.models.dimensions.desc"),
        )
        .min(1.0)
        .nullable(true)
        .default(Value::Null)
        .order(10)
        .visible_when("kind", "embedding")
        .build(),
        SchemaBuilder::select(
            "similarity",
            t_key!("model-config", "fields.models.similarity.label"),
            t_key!("model-config", "fields.models.similarity.desc"),
        )
        .options_with_labels(&[
            ("cosine", t_key!("model-config", "similarities.cosine")),
            (
                "dotProduct",
                t_key!("model-config", "similarities.dot_product"),
            ),
            (
                "euclidean",
                t_key!("model-config", "similarities.euclidean"),
            ),
        ])
        .default("cosine")
        .order(11)
        .visible_when("kind", "embedding")
        .build(),
        SchemaBuilder::multi_select(
            "embedding_capabilities",
            t_key!("model-config", "fields.models.embedding_capabilities.label"),
            t_key!("model-config", "fields.models.embedding_capabilities.desc"),
        )
        .options_with_labels(&[(
            "outputDimensions",
            t_key!("model-config", "capabilities.output_dimensions"),
        )])
        .default(json!(["outputDimensions"]))
        .order(12)
        .visible_when("kind", "embedding")
        .build(),
    ]
}

/// 构造单个提供商条目的嵌套字段 schema（对应 `ProviderConfig`）。
///
/// `api_key` 显式标记 `.sensitive(true)`，确保 AI 助手上下文脱敏与写保护生效。
/// 返回：提供商实例对象的全部字段定义。
fn provider_entry_schema() -> Vec<SettingDefinition> {
    vec![
        SchemaBuilder::text(
            "id",
            t_key!("model-config", "fields.providers.id.label"),
            t_key!("model-config", "fields.providers.id.desc"),
        )
        .order(0)
        .default("")
        .build(),
        SchemaBuilder::text(
            "name",
            t_key!("model-config", "fields.providers.name.label"),
            t_key!("model-config", "fields.providers.name.desc"),
        )
        .order(1)
        .default("")
        .build(),
        SchemaBuilder::select(
            "protocol",
            t_key!("model-config", "fields.providers.protocol.label"),
            t_key!("model-config", "fields.providers.protocol.desc"),
        )
        .options_with_labels(&[
            (
                "openai_compatible",
                t_key!("model-config", "protocols.openai_compatible"),
            ),
            ("ollama", t_key!("model-config", "protocols.ollama")),
        ])
        .default("openai_compatible")
        .order(2)
        .build(),
        SchemaBuilder::text(
            "base_url",
            t_key!("model-config", "fields.providers.base_url.label"),
            t_key!("model-config", "fields.providers.base_url.desc"),
        )
        .order(3)
        .default("")
        .build(),
        SchemaBuilder::text(
            "api_key",
            t_key!("model-config", "fields.providers.api_key.label"),
            t_key!("model-config", "fields.providers.api_key.desc"),
        )
        .order(4)
        .default("")
        .sensitive(true)
        .build(),
        SchemaBuilder::boolean(
            "enabled",
            t_key!("model-config", "fields.providers.enabled.label"),
            t_key!("model-config", "fields.providers.enabled.desc"),
        )
        .order(5)
        .default(true)
        .build(),
        SchemaBuilder::array(
            "models",
            t_key!("model-config", "fields.providers.models.label"),
            t_key!("model-config", "fields.providers.models.desc"),
        )
        .order(6)
        .object_items(model_entry_schema())
        .default(json!([]))
        .build(),
    ]
}

#[async_trait]
impl Configurable for ModelConfigComponent {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            object_setting(
                "defaults",
                t_key!("model-config", "fields.defaults.label"),
                t_key!("model-config", "fields.defaults.desc"),
                t_key!("model-config", "groups.defaults"),
                0,
                json!({ "chat_model": "", "embedding_model": "" }),
                defaults_fields_schema(),
            ),
            SchemaBuilder::array(
                "providers",
                t_key!("model-config", "fields.providers.label"),
                t_key!("model-config", "fields.providers.desc"),
            )
            .group(t_key!("model-config", "groups.providers"))
            .order(1)
            .object_items(provider_entry_schema())
            .default(json!([]))
            .build(),
        ]
    }

    fn get_settings(&self) -> Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: Value) -> Result<(), ConfigError> {
        // 校验与解析失败返回错误拒绝保存：静默回退默认会清空已保存的提供商与 API Key。
        let parsed = self.parse_and_validate(&settings)?;
        *self.settings.write() = parsed;
        Ok(())
    }

    async fn validate_settings(&self, settings: &Value) -> Result<(), ConfigError> {
        self.parse_and_validate(settings).map(|_| ())
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

/// `inventory` 工厂入口：构造统一模型配置组件。
fn build_model_config(_ctx: &InventoryContext) -> Arc<dyn Configurable> {
    Arc::new(ModelConfigComponent::new())
}

::inventory::submit! {
    ConfigEntry {
        component_id: MODEL_CONFIG_ID,
        priority: 40,
        factory: build_model_config,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent::SettingsManual;
    use crate::core::config::ConfigManager;
    use crate::core::i18n::I18nManager;
    use hare_plugin_api::config::SchemaKind;

    /// 验证 model-config schema 通过嵌套深度与默认值校验、标记 providers.api_key 为敏感字段并拒绝非法配置。
    #[tokio::test]
    async fn model_config_schema_passes_settings_contribution_and_marks_api_key_sensitive() {
        let component = Arc::new(ModelConfigComponent::new());
        let contribution = component
            .settings_contribution()
            .expect("model-config schema 应通过深度与结构校验");

        let defaults = component.get_settings();
        component
            .validate_settings(&defaults)
            .await
            .expect("默认配置必须通过校验");

        let providers = contribution
            .properties
            .get("providers")
            .expect("schema 应包含 providers 字段");
        let provider_props = match &providers.kind {
            SchemaKind::Array { items, .. } => match &items.kind {
                SchemaKind::Object { properties, ui, .. } => {
                    let api_key_ui = ui
                        .iter()
                        .find(|meta| meta.pointer == "/api_key")
                        .expect("provider UI 应包含 /api_key");
                    assert!(
                        api_key_ui.sensitive,
                        "providers.api_key 必须标记 sensitive=true"
                    );
                    properties
                }
                _ => panic!("providers.items 应为 Object"),
            },
            _ => panic!("providers 应为 Array"),
        };

        let models = provider_props
            .get("models")
            .expect("provider 应包含 models 字段");
        let model_props = match &models.kind {
            SchemaKind::Array { items, .. } => match &items.kind {
                SchemaKind::Object { properties, .. } => properties,
                _ => panic!("models.items 应为 Object"),
            },
            _ => panic!("models 应为 Array"),
        };
        for nullable_key in ["temperature", "max_tokens", "top_p", "dimensions"] {
            assert!(
                model_props
                    .get(nullable_key)
                    .expect("model 应包含可空数值字段")
                    .nullable,
                "{nullable_key} 必须标记 nullable = true"
            );
        }

        // 同时验证说明书收集将 providers.api_key 识别为敏感字段且所有展开键唯一。
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        cm.register(component.clone()).await.unwrap();
        let i18n =
            I18nManager::load(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales"));
        let manual = SettingsManual::build(&cm, &i18n);
        assert!(manual.field_is_sensitive(MODEL_CONFIG_ID, "providers.api_key"));

        // 先应用一条合法配置，确认非法写入被拒绝后不会抹除已有状态。
        let valid_payload = json!({
            "defaults": { "chat_model": "deepseek/deepseek-chat", "embedding_model": "" },
            "providers": [{
                "id": "deepseek",
                "name": "DeepSeek",
                "protocol": "openai_compatible",
                "base_url": "https://api.deepseek.com/v1",
                "api_key": "sk-keep",
                "enabled": true,
                "models": [{ "name": "deepseek-chat", "kind": "chat" }]
            }]
        });
        component
            .apply_settings(valid_payload.clone())
            .await
            .unwrap();

        let malformed = component
            .apply_settings(json!({ "providers": "not-an-array" }))
            .await;
        assert!(matches!(malformed, Err(ConfigError::ValidationFailed(_))));

        let invalid_provider_id = component
            .apply_settings(json!({
                "defaults": { "chat_model": "", "embedding_model": "" },
                "providers": [{ "id": "a/b" }]
            }))
            .await;
        assert!(matches!(
            invalid_provider_id,
            Err(ConfigError::ValidationFailed(_))
        ));

        let preserved = component.get_settings();
        assert_eq!(preserved["providers"][0]["api_key"], json!("sk-keep"));
    }
}
