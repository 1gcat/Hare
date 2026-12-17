use dashmap::DashMap;
use hare_plugin_api::{Plugin, PluginMetadata};
use std::sync::Arc;

use super::trigger_matcher::{compile_plugin_rules, CompiledRuleSet};

/// 触发器查询所需的插件注册表条目三元组：`(插件实例, 元数据, 预编译规则集)`。
///
/// 仅限 `hare-core` 内部模块（如 `SessionDispatcher`）消费。
pub(crate) type TriggerRegistryEntry = (Arc<dyn Plugin>, Arc<PluginMetadata>, Arc<CompiledRuleSet>);

/// 注册中心条目：插件实例、插件级元数据及其预编译触发规则集原子成对存放。
///
/// 仅在 `PluginRegistry` 内存储管理。
pub struct RegistryEntry {
    /// 已注册的插件实例引用。
    pub plugin: Arc<dyn Plugin>,
    /// 该插件对应的插件级静态元数据。
    pub metadata: Arc<PluginMetadata>,
    /// 注册时由 `compile_plugin_rules` 预编译生成的声明式触发规则集。
    pub(crate) compiled_rules: Arc<CompiledRuleSet>,
}

/// 插件注册中心：维护进程内已加载插件的实例、元数据及预编译触发规则集。
///
/// 供 `plugin_framework`、配置管线与状态投影模块查询和变更注册表。
pub struct PluginRegistry {
    /// 当前已经注册的插件映射表，键为插件 ID，值为插件实例、元数据与预编译规则集。
    plugins: DashMap<String, RegistryEntry>,
}

impl PluginRegistry {
    /// 创建一个新的插件注册中心。
    /// 参数：无。
    /// 返回：初始化后的 PluginRegistry。
    pub fn new() -> Self {
        Self {
            plugins: DashMap::new(),
        }
    }

    /// 注册一个插件（键取元数据中的插件 ID，并同步预编译其 `match_rules`）。
    /// 参数：plugin - 要注册的插件实例；metadata - 该插件的插件级元数据。
    /// 返回：无。
    pub fn register(&self, plugin: Arc<dyn Plugin>, metadata: Arc<PluginMetadata>) {
        let id = metadata.id.clone();
        let compiled_rules = Arc::new(compile_plugin_rules(&id, &metadata.match_rules));
        self.plugins.insert(
            id,
            RegistryEntry {
                plugin,
                metadata,
                compiled_rules,
            },
        );
    }

    /// 注销指定插件。
    /// 参数：plugin_id - 插件 ID。
    /// 返回：无。
    pub fn unregister(&self, plugin_id: &str) {
        self.plugins.remove(plugin_id);
    }

    /// 根据插件 ID 获取插件实例。
    /// 参数：plugin_id - 插件 ID。
    /// 返回：找到则返回插件实例，找不到则返回 None。
    pub fn get(&self, plugin_id: &str) -> Option<Arc<dyn Plugin>> {
        self.plugins
            .get(plugin_id)
            .map(|e| e.value().plugin.clone())
    }

    /// 根据插件 ID 获取插件级元数据。
    /// 参数：plugin_id - 插件 ID。
    /// 返回：找到则返回元数据，找不到则返回 None。
    pub fn get_metadata(&self, plugin_id: &str) -> Option<Arc<PluginMetadata>> {
        self.plugins
            .get(plugin_id)
            .map(|e| e.value().metadata.clone())
    }

    /// 获取当前注册的所有插件实例。
    /// 参数：无。
    /// 返回：插件实例列表。
    pub fn get_all(&self) -> Vec<Arc<dyn Plugin>> {
        self.plugins
            .iter()
            .map(|e| e.value().plugin.clone())
            .collect()
    }

    /// 获取当前注册的所有插件实例与其元数据（成对遍历，无需二次查表）。
    /// 参数：无。
    /// 返回：(插件实例, 元数据) 列表。
    pub fn get_all_with_metadata(&self) -> Vec<(Arc<dyn Plugin>, Arc<PluginMetadata>)> {
        self.plugins
            .iter()
            .map(|e| (e.value().plugin.clone(), e.value().metadata.clone()))
            .collect()
    }

    /// 获取当前注册的所有插件实例、元数据及其预编译触发规则集。
    /// 参数：无。
    /// 返回：(插件实例, 元数据, 预编译规则集) 列表。
    pub(crate) fn get_all_for_trigger(&self) -> Vec<TriggerRegistryEntry> {
        self.plugins
            .iter()
            .map(|e| {
                (
                    e.value().plugin.clone(),
                    e.value().metadata.clone(),
                    e.value().compiled_rules.clone(),
                )
            })
            .collect()
    }

    /// 获取所有插件的元数据。
    /// 参数：无。
    /// 返回：插件元数据列表。
    pub fn get_all_metadata(&self) -> Vec<PluginMetadata> {
        self.plugins
            .iter()
            .map(|e| e.value().metadata.as_ref().clone())
            .collect()
    }
}

impl Default for PluginRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::PluginRegistry;
    use async_trait::async_trait;
    use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
    use hare_plugin_api::host::PluginHandle;
    use hare_plugin_api::{
        MatchRule, Plugin, PluginContext, PluginError, PluginKind, PluginMetadata, PluginMode,
        Query, QueryResponse, RefineMode,
    };
    use std::sync::Arc;

    /// 注册中心单测用最小插件桩。
    ///
    /// 仅限 `registry.rs` 单元测试使用。
    struct RegistryStubPlugin {
        /// 组件基础元数据。
        core: ComponentCore,
    }

    impl RegistryStubPlugin {
        /// 构造指定插件 ID 与规则集的测试桩及其元数据。
        fn build_pair(
            id: &str,
            match_rules: Vec<MatchRule>,
        ) -> (Arc<dyn Plugin>, Arc<PluginMetadata>) {
            let plugin: Arc<dyn Plugin> = Arc::new(Self {
                core: ComponentCore::new(
                    id.to_string(),
                    format!("Stub {id}"),
                    "registry test stub".to_string(),
                    ComponentType::Plugin,
                    100,
                ),
            });
            let metadata = Arc::new(PluginMetadata {
                id: id.to_string(),
                name: format!("Stub {id}"),
                version: "0.1.0".to_string(),
                description: "test".to_string(),
                author: "test".to_string(),
                trigger_keywords: Vec::new(),
                trigger_description: None,
                supported_os: vec!["windows".to_string()],
                priority: 100,
                kind: PluginKind::ThirdParty,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules,
            });
            (plugin, metadata)
        }
    }

    #[async_trait]
    impl Configurable for RegistryStubPlugin {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for RegistryStubPlugin {
        async fn init(
            &self,
            _ctx: &PluginContext,
            _handle: Option<Arc<PluginHandle>>,
        ) -> Result<(), PluginError> {
            Ok(())
        }

        async fn query(
            &self,
            _ctx: &PluginContext,
            _query: &Query,
        ) -> Result<QueryResponse, PluginError> {
            Ok(QueryResponse::Empty)
        }

        async fn execute_action(
            &self,
            _ctx: &PluginContext,
            _action_id: &str,
            _payload: serde_json::Value,
        ) -> Result<(), PluginError> {
            Ok(())
        }
    }

    #[test]
    fn get_all_for_trigger_reflects_register_and_unregister() {
        let registry = PluginRegistry::new();
        assert!(registry.get_all_for_trigger().is_empty());

        let (plugin, meta_v1) = RegistryStubPlugin::build_pair(
            "reg.test",
            vec![MatchRule::Regex {
                id: "url".to_string(),
                label: "URL".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            }],
        );
        registry.register(plugin.clone(), meta_v1);

        let entries = registry.get_all_for_trigger();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1.id, "reg.test");
        assert_eq!(
            entries[0]
                .2
                .first_match("https://example.com")
                .map(|r| r.id()),
            Some("url")
        );

        // 覆盖注册应原子替换预编译规则集
        let (_, meta_v2) = RegistryStubPlugin::build_pair(
            "reg.test",
            vec![MatchRule::Keyword {
                id: "kw".to_string(),
                label: "KW".to_string(),
                description: None,
                keywords: vec!["calc".to_string()],
                refine: RefineMode::None,
            }],
        );
        registry.register(plugin, meta_v2);
        let entries_v2 = registry.get_all_for_trigger();
        assert_eq!(entries_v2.len(), 1);
        assert!(entries_v2[0].2.first_match("https://example.com").is_none());
        assert_eq!(
            entries_v2[0].2.first_match("calc").map(|r| r.id()),
            Some("kw")
        );

        // 注销后应立即移除预编译规则集
        registry.unregister("reg.test");
        assert!(registry.get_all_for_trigger().is_empty());
    }
}
