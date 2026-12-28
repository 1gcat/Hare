use crate::plugin_framework::SessionDispatcher;
use crate::sdk::HostApi;
use async_trait::async_trait;
use hare_plugin_api::common::ImageUtils;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigActionDef, ConfigError, Configurable, SettingDefinition,
};
use hare_plugin_api::host::PluginHandle;
use serde::Serialize;
use std::sync::Arc;
// ============================================================================
// CandidateSummary — 返回给前端的搜索结果结构
// ============================================================================

/// 搜索候选项的摘要信息，包含 base64 图标数据 URL。
#[derive(Debug, Clone, Serialize)]
struct CandidateSummary {
    /// 程序名称
    #[serde(rename = "name")]
    name: String,
    /// 目标路径/URL
    #[serde(rename = "target")]
    target: String,
    /// 目标类型（Path, App 等）
    #[serde(rename = "targetType")]
    target_type: String,
    /// 图标 base64 data URL（如 "data:image/webp;base64,..."，回退路径可能为 PNG）
    #[serde(rename = "icon")]
    icon: String,
    /// 原始 IconRequest 的 JSON 序列化（由 hare_plugin_api::services::IconRequest 序列化得来）
    /// 供其他组件（如 icon-override-config）重建缓存键/异步加载
    /// 注意：此为 JSON 字符串嵌套，前端收到后需 parse 才能获取结构化数据
    #[serde(rename = "iconRequestJson")]
    icon_request_json: String,
}

// ============================================================================
// CandidateRegistryConfig — Core Configurable 组件
// ============================================================================

/// 候选项注册表配置组件 ID（与 `locales/*.json` 及各 `DataActionBinding` 共用）。
pub const CANDIDATE_REGISTRY_CONFIG_ID: &str = "candidate-registry-config";

/// 候选项注册表配置组件，提供 `search_candidates` ConfigAction。
///
/// 职责是作为内部只读数据服务供设置页面的 `SearchTable` 字段调用，返回已索引程序的搜索列表。
/// 本身无任何可配置字段，不在设置页页签与 AI 说明书中展示；`priority = 999` 仅用于在原始组件列表
/// （如检查器/CLI）中排在末尾，与 `ConfigEntry` 的 Phase A 启动注册顺序相互独立。
pub struct CandidateRegistryConfig {
    /// 组件 ID、名称、类型等身份元数据。
    core: ComponentCore,
    /// 会话调度器，用于读取候选缓存并构造搜索结果。
    session_dispatcher: Arc<SessionDispatcher>,
    /// 该组件身份的插件句柄，用于异步提取候选项图标。
    plugin_handle: Arc<PluginHandle>,
}

impl CandidateRegistryConfig {
    /// 创建 CandidateRegistryConfig 实例。
    ///
    /// plugin_handle 通过 host_api.register(CANDIDATE_REGISTRY_CONFIG_ID) 创建，
    /// 用于异步提取图标。
    pub fn new(session_dispatcher: Arc<SessionDispatcher>, host_api: Arc<HostApi>) -> Self {
        let plugin_handle = host_api.register(CANDIDATE_REGISTRY_CONFIG_ID, Default::default());
        Self {
            core: ComponentCore::new(
                CANDIDATE_REGISTRY_CONFIG_ID.to_string(),
                t_key!("candidate-registry-config", "name").to_string(),
                t_key!("candidate-registry-config", "description").to_string(),
                ComponentType::Core,
                999,
            ),
            session_dispatcher,
            plugin_handle,
        }
    }
}

#[async_trait]
impl Configurable for CandidateRegistryConfig {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    /// 空 Schema — 无用户可配置项
    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    async fn validate_settings(&self, _settings: &serde_json::Value) -> Result<(), ConfigError> {
        // CandidateRegistryConfig 无用户可配置项，settings 始终为 Null，跳过校验
        Ok(())
    }

    async fn apply_settings(
        &self,
        _settings: serde_json::Value,
    ) -> Result<(), hare_plugin_api::config::ConfigError> {
        Ok(())
    }

    fn config_actions(&self) -> Vec<ConfigActionDef> {
        vec![ConfigActionDef {
            action: "search_candidates".to_string(),
            label: t_key!(
                "candidate-registry-config",
                "actions.search_candidates.label"
            )
            .to_string(),
            description: t_key!(
                "candidate-registry-config",
                "actions.search_candidates.description"
            )
            .to_string(),
        }]
    }

    async fn execute_config_action(
        &self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match action {
            "search_candidates" => {
                let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let candidates = self.session_dispatcher.get_cached_candidates();
                let query_lower = query.to_lowercase();
                let plugin_handle = self.plugin_handle.clone();

                // 现在已是 async 上下文，直接 await
                let mut results: Vec<CandidateSummary> = Vec::new();
                for c in candidates
                    .into_iter()
                    .filter(|c| {
                        if query.is_empty() {
                            true
                        } else {
                            c.name.to_lowercase().contains(&query_lower)
                                || c.target.payload().to_lowercase().contains(&query_lower)
                        }
                    })
                    .take(50)
                {
                    let icon_data = plugin_handle.get_icon_or_default(c.icon.clone()).await;

                    let icon_url = ImageUtils::to_data_url(&icon_data);
                    results.push(CandidateSummary {
                        name: c.name,
                        target: c.target.payload().to_string(),
                        target_type: c.target.target_type().as_str().to_string(),
                        icon: icon_url,
                        icon_request_json: serde_json::to_string(&c.icon).unwrap_or_default(),
                    });
                }
                serde_json::to_value(results).map_err(|e| e.to_string())
            }
            _ => Err(format!("未知动作: {}", action)),
        }
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

// ============================================================================
// 注册到 inventory（作为 ConfigEntry）
// ============================================================================

use crate::plugin_framework::builtin_registry::{ConfigEntry, InventoryContext};

fn build_candidate_registry(ctx: &InventoryContext) -> Arc<dyn Configurable> {
    Arc::new(CandidateRegistryConfig::new(
        ctx.session_dispatcher().clone(),
        ctx.host_api().clone(),
    ))
}

inventory::submit! {
    ConfigEntry {
        component_id: CANDIDATE_REGISTRY_CONFIG_ID,
        priority: 5,
        factory: build_candidate_registry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_framework::{PluginRegistry, SessionDispatcher};
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::*;
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::storage::storage_service::StorageService;
    use hare_plugin_api::services::timer::TokioTimerManager;

    fn test_host_api() -> Arc<HostApi> {
        let storage: Arc<dyn StorageService> = Arc::new(StubStorageService);
        let api = HostApi::builder("mock_icons".to_string())
            .platform(mock_platform_services())
            .parameter_resolver(Arc::new(StubParameterResolver))
            .timer_manager(Arc::new(TokioTimerManager::new()))
            .storage_service(storage)
            .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
            .model_service(Arc::new(StubModelService))
            .notify_callback(|_, _| {})
            .hide_window_callback(|| {})
            .show_window_callback(|| {})
            .is_window_visible_callback(|| false)
            .set_window_position_callback(|_, _| {})
            .build()
            .expect("构建测试 HostApi 失败");
        Arc::new(api)
    }

    #[test]
    fn candidate_registry_ui_priority_is_999_and_boot_entry_remains_5() {
        let entry = ::inventory::iter::<ConfigEntry>()
            .find(|e| e.component_id == CANDIDATE_REGISTRY_CONFIG_ID)
            .expect("inventory 应包含 candidate-registry-config");
        assert_eq!(entry.priority, 5, "Phase A 启动注册 priority 必须保持为 5");

        let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
        let cfg = CandidateRegistryConfig::new(dispatcher, test_host_api());
        assert_eq!(
            cfg.core().priority(),
            999,
            "原始组件列表展示优先级应置末为 999"
        );
    }

    /// 验证候选项注册表组件 ID 为 `candidate-registry-config`，且所有引用
    /// `search_candidates` 的 `DataActionBinding.component` 均与其一致。
    #[test]
    fn candidate_registry_config_id_matches_all_data_action_bindings() {
        use crate::builtin_plugin::config::bias_config::BiasConfig;
        use crate::builtin_plugin::config::icon_override_config::IconOverrideConfig;
        use crate::builtin_plugin::keyword_injector::alias_optimizer::AliasOptimizer;
        use hare_plugin_api::config::FieldAction;

        let host_api = test_host_api();
        let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
        let registry_cfg = CandidateRegistryConfig::new(dispatcher, host_api.clone());

        assert_eq!(registry_cfg.component_id(), "candidate-registry-config");
        assert!(
            registry_cfg.component_id().ends_with("-config"),
            "配置组件 ID 必须以 -config 结尾"
        );

        let bias_cfg = BiasConfig::new();
        let icon_cfg =
            IconOverrideConfig::new(host_api.register("icon-override-config", Default::default()));
        let alias_opt = AliasOptimizer::new();

        let components: Vec<(&str, &dyn Configurable)> = vec![
            ("bias-config", &bias_cfg),
            ("icon-override-config", &icon_cfg),
            ("alias-optimizer", &alias_opt),
        ];

        for (name, component) in components {
            let bindings: Vec<_> = component
                .setting_schema()
                .into_iter()
                .filter_map(|def| match def.ui.action {
                    Some(FieldAction::Data(binding)) if binding.action == "search_candidates" => {
                        Some(binding)
                    }
                    _ => None,
                })
                .collect();
            assert!(
                !bindings.is_empty(),
                "{name} 应包含引用 search_candidates 的 DataActionBinding"
            );
            for binding in bindings {
                assert_eq!(
                    binding.component.as_deref(),
                    Some("candidate-registry-config"),
                    "{name} 的 DataActionBinding.component 必须指向 candidate-registry-config"
                );
            }
        }
    }
}
