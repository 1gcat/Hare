//! AI 助手配置组件：声明助手使用哪个模型。
//!
//! 配置 id 与设置结构由消费侧（`core/agent/settings.rs`）拥有，本组件只承载
//! schema、下拉选项加载与持久化；模型选项经 `list_chat_models` 配置动作从宿主
//! 模型清单动态获取（与 ai-search 的模型选择同机制），用户无需手写模型 id。

use crate::core::agent::{HelpAgentSettings, HELP_AGENT_CONFIG_ID};
use crate::core::config::setting_builders::SchemaBuilder;
use crate::core::i18n::I18nManager;
use crate::core::model::build_chat_model_options;
use crate::plugin_framework::builtin_registry::{ConfigEntry, InventoryContext};
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigActionDef, ConfigError, Configurable, DataActionBinding,
    SettingDefinition,
};
use hare_plugin_api::host::PluginHandle;
use parking_lot::RwLock;
use std::sync::Arc;

/// 列出可选聊天模型的配置动作标识（字段级 data action）。
const ACTION_LIST_CHAT_MODELS: &str = "list_chat_models";

/// AI 助手配置组件。
pub struct HelpAgentConfigComponent {
    /// 提供组件 ID、名称、类型等基础元数据。
    core: ComponentCore,
    /// 仅 apply_settings 写入。
    settings: RwLock<HelpAgentSettings>,
    /// 宿主能力入口：读取模型清单与全局默认模型，用于生成下拉选项。
    plugin_handle: Arc<PluginHandle>,
    /// 后端翻译服务：生成「跟随全局默认」首选项文案。
    i18n: Arc<I18nManager>,
}

impl HelpAgentConfigComponent {
    /// 创建组件。
    ///
    /// 参数：`plugin_handle` - 宿主能力句柄（读取模型清单与全局默认）；`i18n` - 后端翻译服务。
    pub fn new(plugin_handle: Arc<PluginHandle>, i18n: Arc<I18nManager>) -> Self {
        Self {
            core: ComponentCore::new(
                HELP_AGENT_CONFIG_ID.to_string(),
                t_key!("help-agent-config", "name").to_string(),
                t_key!("help-agent-config", "description").to_string(),
                ComponentType::Core,
                55,
            ),
            settings: RwLock::new(HelpAgentSettings::default()),
            plugin_handle,
            i18n,
        }
    }
}

#[async_trait]
impl Configurable for HelpAgentConfigComponent {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![SchemaBuilder::select(
            "model_id",
            t_key!("help-agent-config", "fields.model_id.label"),
            t_key!("help-agent-config", "fields.model_id.desc"),
        )
        .note(t_key!("help-agent-config", "fields.model_id.note"))
        .group(t_key!("help-agent-config", "groups.assistant"))
        .order(0)
        .default("")
        // 选项由 list_chat_models 动态返回（labelField/valueField 映射，随模型配置变化刷新）
        .data_action(DataActionBinding {
            action: ACTION_LIST_CHAT_MODELS.to_string(),
            component: None,
            label_field: "name".to_string(),
            label_field_label: String::new(),
            value_field: "modelId".to_string(),
            merge_key: None,
            field_mapping: Vec::new(),
        })
        .build()]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        // 解析失败返回错误拒绝保存：静默回退默认会清空已保存的助手模型。
        let parsed: HelpAgentSettings = serde_json::from_value(settings)
            .map_err(|e| ConfigError::ValidationFailed(format!("AI 助手配置解析失败: {e}")))?;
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
        Ok(())
    }

    fn config_actions(&self) -> Vec<ConfigActionDef> {
        vec![ConfigActionDef {
            action: ACTION_LIST_CHAT_MODELS.to_string(),
            label: t_key!("help-agent-config", "actions.list_chat_models.label").to_string(),
            description: t_key!("help-agent-config", "actions.list_chat_models.description")
                .to_string(),
        }]
    }

    /// 只读动作：返回当前可选的聊天模型，不修改任何状态（供下拉选项加载/刷新）。
    async fn execute_config_action(
        &self,
        action: &str,
        _params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match action {
            ACTION_LIST_CHAT_MODELS => {
                let options = build_chat_model_options(
                    self.plugin_handle.model_list(),
                    &self.plugin_handle.model_defaults(),
                    &self.i18n,
                );
                serde_json::to_value(options).map_err(|e| format!("序列化模型选项失败: {e}"))
            }
            other => Err(format!("Unknown config action: {other}")),
        }
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

fn build_help_agent_config(ctx: &InventoryContext) -> Arc<dyn Configurable> {
    Arc::new(HelpAgentConfigComponent::new(
        ctx.get_handle(HELP_AGENT_CONFIG_ID),
        ctx.i18n_manager(),
    ))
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
    use hare_plugin_api::services::model::{ModelDefaults, ModelInfo, ModelKind};

    /// 构造模型元数据。
    fn model(model_id: &str, name: &str, kind: ModelKind) -> ModelInfo {
        ModelInfo {
            model_id: model_id.to_string(),
            name: name.to_string(),
            kind,
            provider: model_id
                .split_once('/')
                .map(|(provider, _)| provider.to_string())
                .unwrap_or_default(),
            provider_name: String::new(),
        }
    }

    /// 聊天模型元数据（能力不参与下拉选项生成）。
    fn chat_kind() -> ModelKind {
        ModelKind::Chat {
            context_window: None,
            max_output: None,
            supports_stream: true,
            capabilities: Vec::new(),
        }
    }

    fn test_i18n_zh_hans() -> Arc<I18nManager> {
        let i18n =
            I18nManager::load(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales"));
        i18n.set_language("zh-Hans");
        i18n
    }

    #[test]
    fn chat_model_options_keeps_only_chat_models() {
        let i18n = test_i18n_zh_hans();
        let options = build_chat_model_options(
            vec![
                model("ollama/ornith-1.5:9b", "Ornith 1.5 9B", chat_kind()),
                model(
                    "ollama/qwen3-embedding:0.6b",
                    "Qwen3 Embedding",
                    ModelKind::Embedding {
                        context_window: None,
                        dimensions: Some(1024),
                        similarity: Default::default(),
                        capabilities: Vec::new(),
                    },
                ),
                model("openai/gpt-4o-mini", "GPT-4o mini", chat_kind()),
            ],
            &ModelDefaults::default(),
            &i18n,
        );
        assert_eq!(options.len(), 3);
        assert_eq!(options[0].model_id, "");
        assert_eq!(options[1].name, "ollama · Ornith 1.5 9B");
        assert_eq!(options[1].model_id, "ollama/ornith-1.5:9b");
        assert_eq!(options[2].model_id, "openai/gpt-4o-mini");
        // 前端按 name / modelId 两键取用，序列化键名是契约的一部分
        assert_eq!(
            serde_json::to_value(&options[1]).unwrap(),
            serde_json::json!({ "name": "ollama · Ornith 1.5 9B", "modelId": "ollama/ornith-1.5:9b" })
        );
    }

    #[test]
    fn chat_model_options_returns_unset_default_without_chat_models() {
        let i18n = test_i18n_zh_hans();
        let options = build_chat_model_options(Vec::new(), &ModelDefaults::default(), &i18n);
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].model_id, "");
        assert_eq!(options[0].name, "跟随全局默认（未设置）");
    }

    #[tokio::test]
    async fn chat_model_options_prepends_global_default_and_includes_provider_name() {
        use crate::sdk::HostApi;
        use async_trait::async_trait;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{StubParameterResolver, StubStorageService};
        use hare_plugin_api::services::model::{
            ModelChatRequest, ModelChatResponse, ModelDefaults, ModelEmbeddingRequest,
            ModelEmbeddingResponse, ModelError, ModelService, ModelSimilarityRequest,
            ModelSimilarityResponse, ModelStreamChunk,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::theme::{Theme, ThemeProvider};
        use hare_plugin_api::services::timer::TokioTimerManager;
        use hare_plugin_api::HostApiError;

        struct StubThemeProvider;
        impl ThemeProvider for StubThemeProvider {
            fn current_system_theme(&self) -> Result<Theme, HostApiError> {
                Ok(Theme::Light)
            }
        }
        struct CatalogService {
            models: Vec<ModelInfo>,
            defaults: ModelDefaults,
        }
        #[async_trait]
        impl ModelService for CatalogService {
            fn list_models(&self) -> Vec<ModelInfo> {
                self.models.clone()
            }
            fn model_info(&self, id: &str) -> Option<ModelInfo> {
                self.models.iter().find(|m| m.model_id == id).cloned()
            }
            fn default_models(&self) -> ModelDefaults {
                self.defaults.clone()
            }
            async fn chat(&self, _: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
                Err(ModelError::NotSupported)
            }
            async fn stream_chat(
                &self,
                _: ModelChatRequest,
                _: tokio::sync::mpsc::Sender<ModelStreamChunk>,
            ) -> Result<(), ModelError> {
                Err(ModelError::NotSupported)
            }
            async fn embedding(
                &self,
                _: ModelEmbeddingRequest,
            ) -> Result<ModelEmbeddingResponse, ModelError> {
                Err(ModelError::NotSupported)
            }
            async fn similarity(
                &self,
                _: ModelSimilarityRequest,
            ) -> Result<ModelSimilarityResponse, ModelError> {
                Err(ModelError::NotSupported)
            }
        }

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let model_service = Arc::new(CatalogService {
            models: vec![
                ModelInfo {
                    model_id: "deepseek/deepseek-chat".to_string(),
                    name: "deepseek-chat".to_string(),
                    kind: chat_kind(),
                    provider: "deepseek".to_string(),
                    provider_name: "DeepSeek".to_string(),
                },
                ModelInfo {
                    model_id: "ollama/qwen3:8b".to_string(),
                    name: "qwen3:8b".to_string(),
                    kind: chat_kind(),
                    provider: "ollama".to_string(),
                    provider_name: String::new(),
                },
            ],
            defaults: ModelDefaults {
                chat_model: Some("deepseek/deepseek-chat".to_string()),
                embedding_model: None,
            },
        });
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(model_service)
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .unwrap(),
        );
        let handle = host_api.register(HELP_AGENT_CONFIG_ID, Default::default());
        let component = HelpAgentConfigComponent::new(handle, test_i18n_zh_hans());
        let value = component
            .execute_config_action(ACTION_LIST_CHAT_MODELS, &serde_json::json!({}))
            .await
            .unwrap();
        let items = value.as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["modelId"], "");
        assert_eq!(items[0]["name"], "跟随全局默认（DeepSeek · deepseek-chat）");
        assert_eq!(items[1]["modelId"], "deepseek/deepseek-chat");
        assert_eq!(items[1]["name"], "DeepSeek · deepseek-chat");
        assert_eq!(items[2]["modelId"], "ollama/qwen3:8b");
        assert_eq!(items[2]["name"], "ollama · qwen3:8b");
        host_api.unregister(HELP_AGENT_CONFIG_ID);
    }
}
