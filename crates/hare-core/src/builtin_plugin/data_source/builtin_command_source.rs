use crate::core::app_command::BuiltinCommandTarget;
use crate::core::i18n::I18nManager;
use crate::plugin_framework::SessionDispatcher;
use crate::plugin_framework::plugin_manager::PluginManager;
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
};
use hare_plugin_api::host::PluginHandle;
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    CachedCandidateData, DataSource, ExecutionTarget, PluginKind, SearchCandidate,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Arc, Weak};

/// 内置命令数据源的强类型配置结构（当前无用户可配置项，仅用于占位）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BuiltinCommandSourceSettings {}

/// 单条静态内置命令的定义。
struct BuiltinCommandDef {
    fallback_name: &'static str,
    target: BuiltinCommandTarget,
    trigger_keywords: &'static [&'static str],
}

/// 7 条静态内置命令定义（按当前语言翻译标题，同时收录中/繁/英高频触发词）。
const BUILTIN_COMMANDS: &[BuiltinCommandDef] = &[
    BuiltinCommandDef {
        fallback_name: "打开设置",
        target: BuiltinCommandTarget::ShowSettings,
        trigger_keywords: &["设置", "設定", "settings", "preferences", "config"],
    },
    BuiltinCommandDef {
        fallback_name: "问 AI",
        target: BuiltinCommandTarget::AskAi,
        trigger_keywords: &[
            "问ai",
            "问 ai",
            "問ai",
            "ai",
            "ai助手",
            "助手",
            "ask",
            "ask ai",
            "assistant",
            "help",
        ],
    },
    BuiltinCommandDef {
        fallback_name: "检查更新",
        target: BuiltinCommandTarget::CheckUpdate,
        trigger_keywords: &["更新", "检查更新", "檢查更新", "update", "upgrade"],
    },
    BuiltinCommandDef {
        fallback_name: "刷新数据库",
        target: BuiltinCommandTarget::RefreshDatabase,
        trigger_keywords: &[
            "刷新",
            "刷新数据库",
            "重新整理",
            "refresh",
            "reload",
            "reindex",
        ],
    },
    BuiltinCommandDef {
        fallback_name: "重新注册快捷键",
        target: BuiltinCommandTarget::ReregisterHotkeys,
        trigger_keywords: &[
            "注册",
            "快捷键",
            "快速鍵",
            "reshortcut",
            "hotkey",
            "shortcut",
        ],
    },
    BuiltinCommandDef {
        fallback_name: "切换游戏模式",
        target: BuiltinCommandTarget::ToggleGameMode,
        trigger_keywords: &["游戏", "游戏模式", "遊戲模式", "gamemode", "game"],
    },
    BuiltinCommandDef {
        fallback_name: "退出程序",
        target: BuiltinCommandTarget::ExitProgram,
        trigger_keywords: &["退出", "結束", "exit", "quit"],
    },
];

/// 插件配置候选项附加的跨语言通用配置触发词。
const PLUGIN_SETTINGS_TRIGGER_KEYWORDS: &[&str] = &[
    "插件配置",
    "插件设置",
    "插件設定",
    "plugin settings",
    "plugin config",
    "config",
    "settings",
];

/// 内置命令数据源插件，产出 7 条系统级操作候选项以及动态插件配置/定位候选项。
pub struct BuiltinCommandSource {
    core: ComponentCore,
    settings: RwLock<BuiltinCommandSourceSettings>,
    i18n: Option<Arc<I18nManager>>,
    plugin_manager: Weak<PluginManager>,
    session_dispatcher: Weak<SessionDispatcher>,
}

impl BuiltinCommandSource {
    /// 创建孤立实例（无 `I18nManager` 与插件管理器弱引用，供轻量单元测试使用）。
    pub fn new(_handle: Arc<PluginHandle>) -> Self {
        Self::build_inner(None, Weak::new(), Weak::new())
    }

    /// 创建绑定翻译服务与弱引用插件/调度器的完整内置命令数据源。
    ///
    /// 参数：`handle` - 宿主插件句柄；`i18n` - 后端翻译服务；
    /// `plugin_manager` - 插件管理器弱引用；`session_dispatcher` - 会话路由器弱引用。
    /// 返回：可产出多语言静态命令与动态插件配置候选项的 `BuiltinCommandSource`。
    pub fn with_context(
        _handle: Arc<PluginHandle>,
        i18n: Arc<I18nManager>,
        plugin_manager: Weak<PluginManager>,
        session_dispatcher: Weak<SessionDispatcher>,
    ) -> Self {
        Self::build_inner(Some(i18n), plugin_manager, session_dispatcher)
    }

    /// 内部公共构造入口，统一初始化组件元数据。
    fn build_inner(
        i18n: Option<Arc<I18nManager>>,
        plugin_manager: Weak<PluginManager>,
        session_dispatcher: Weak<SessionDispatcher>,
    ) -> Self {
        BuiltinCommandSource {
            core: ComponentCore::new(
                "builtin-command-source".to_string(),
                t_key!("builtin-command-source", "name").to_string(),
                t_key!("builtin-command-source", "description").to_string(),
                ComponentType::DataSource,
                10,
            ),
            settings: RwLock::new(BuiltinCommandSourceSettings::default()),
            i18n,
            plugin_manager,
            session_dispatcher,
        }
    }

    /// 翻译指定键；未注入 `I18nManager` 或键缺失时回退给定默认文本。
    fn translate_or<'a>(&self, key: &str, fallback: &'a str) -> String {
        let Some(i18n) = self.i18n.as_ref() else {
            return fallback.to_string();
        };
        let lang = i18n.current_language();
        let translated = i18n.t(&lang, key);
        if translated == key {
            fallback.to_string()
        } else {
            translated
        }
    }
}

#[async_trait]
impl Configurable for BuiltinCommandSource {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new() // 无用户可配置项
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let _parsed: BuiltinCommandSourceSettings =
            serde_json::from_value(settings).unwrap_or_default();
        *self.settings.write() = _parsed;
        Ok(())
    }
}

#[async_trait]
impl DataSource for BuiltinCommandSource {
    async fn fetch_candidates(&self) -> CachedCandidateData {
        let mut result = CachedCandidateData::new();

        for cmd in BUILTIN_COMMANDS {
            let name = self.translate_or(cmd.target.title_key(), cmd.fallback_name);
            let payload = cmd.target.to_payload();
            let candidate = SearchCandidate {
                id: 0,
                name: name.clone(),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::BuiltinCommand(payload.clone()),
                keywords: vec![],
                bias: 0.0, // 较高的固定权重，确保内置命令容易搜到
                trigger_keywords: cmd
                    .trigger_keywords
                    .iter()
                    .map(|s| s.to_lowercase())
                    .collect(),
            };

            tracing::debug!(
                "BuiltinCommandSource: 加载内置命令候选项: {} -> {}",
                name,
                payload
            );
            result.add_candidate(candidate);
        }

        if let (Some(pm), Some(dispatcher)) = (
            self.plugin_manager.upgrade(),
            self.session_dispatcher.upgrade(),
        ) && let Some(config) = pm.config_reader()
        {
            let title_template = self.translate_or(
                "builtinCommands.openPluginSettings.title",
                "打开「{name}」插件配置",
            );
            for plugin in pm.list_search_plugin_settings_entries(config.as_ref(), &dispatcher) {
                let display_name = self.translate_or(&plugin.name, &plugin.name);
                let title = title_template.replace("{name}", &display_name);
                let target = BuiltinCommandTarget::OpenPluginSettings(plugin.plugin_id.clone());
                let icon = match plugin.kind {
                    PluginKind::Builtin => IconRequest::Path(String::new()),
                    PluginKind::ThirdParty => {
                        IconRequest::Data(plugin.icon.clone().unwrap_or_default())
                    }
                };
                let mut seen = HashSet::new();
                let mut trigger_keywords = Vec::new();
                for raw in std::iter::once(display_name.as_str())
                    .chain(std::iter::once(plugin.plugin_id.as_str()))
                    .chain(PLUGIN_SETTINGS_TRIGGER_KEYWORDS.iter().copied())
                {
                    let lower = raw.trim().to_lowercase();
                    if !lower.is_empty() && seen.insert(lower.clone()) {
                        trigger_keywords.push(lower);
                    }
                }
                tracing::debug!(
                    "BuiltinCommandSource: 加载插件配置候选项: {} -> {}",
                    title,
                    target.to_payload()
                );
                result.add_candidate(SearchCandidate {
                    id: 0,
                    name: title,
                    icon,
                    target: ExecutionTarget::BuiltinCommand(target.to_payload()),
                    keywords: vec![],
                    bias: 0.0,
                    trigger_keywords,
                });
            }
        }

        result
    }
}

use crate::plugin_framework::builtin_registry::{DataSourceEntry, InventoryContext};

pub(crate) fn build_builtin_command_source(
    ctx: &InventoryContext,
) -> (Arc<dyn Configurable>, Arc<dyn DataSource>) {
    let handle = ctx.get_handle("builtin-command-source");
    let source: Arc<dyn DataSource> = Arc::new(BuiltinCommandSource::with_context(
        handle,
        ctx.i18n_manager(),
        ctx.plugin_manager(),
        Arc::downgrade(ctx.session_dispatcher()),
    ));
    let configurable: Arc<dyn Configurable> = source.clone();
    (configurable, source)
}

::inventory::submit! {
    DataSourceEntry {
        component_id: "builtin-command-source",
        handle_key: "builtin-command-source",
        priority: 10,
        factory: build_builtin_command_source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin_plugin::search_engine::standard_search_model::StandardSearchModel;
    use crate::plugin_framework::CandidatePipeline;
    use crate::sdk::{HostApi, PluginSdkConfig};
    use hare_plugin_api::SearchEngine;
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::{
        StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
    };
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::storage::storage_service::StorageService;
    use hare_plugin_api::services::timer::TokioTimerManager;

    /// 验证内置命令的英文触发词经 `CandidatePipeline` 合并后可被搜索引擎直接命中。
    #[tokio::test]
    async fn builtin_commands_match_english_trigger_keywords_through_pipeline() {
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let storage: Arc<dyn StorageService> = Arc::new(StubStorageService);
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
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
                .expect("build mock HostApi"),
        );
        let handle = host_api.register("builtin-command-source", PluginSdkConfig::default());

        let mut pipeline = CandidatePipeline::new();
        pipeline.add_source(Arc::new(BuiltinCommandSource::new(handle)));
        let collected = pipeline.collect().await;
        let index = collected.to_index();
        let engine = StandardSearchModel::new();

        for (query, expected_name) in [
            ("settings", "打开设置"),
            ("ai", "问 AI"),
            ("update", "检查更新"),
            ("refresh", "刷新数据库"),
            ("reshortcut", "重新注册快捷键"),
            ("gamemode", "切换游戏模式"),
            ("exit", "退出程序"),
        ] {
            let scored = engine.calculate_scores(&index, query).await;
            let matched = scored
                .iter()
                .filter_map(|s| index.entries.iter().find(|e| e.id == s.candidate_id))
                .any(|e| e.name == expected_name);
            assert!(
                matched,
                "输入 `{query}` 应命中内置命令「{expected_name}」，实际得分: {scored:?}"
            );
        }

        host_api.unregister("builtin-command-source");
    }

    #[tokio::test]
    async fn builtin_commands_localize_titles_and_include_configurable_and_disabled_plugins_with_pinyin()
     {
        use crate::builtin_plugin::keyword_optimizer::first_letter_extractor::FirstLetterExtractor;
        use crate::builtin_plugin::keyword_optimizer::pinyin_converter::PinyinConverter;
        use crate::builtin_plugin::triggerable::calculator_plugin::{
            CALCULATOR_PLUGIN_ID, CalculatorPlugin,
        };
        use crate::builtin_plugin::triggerable::cmd_run_plugin::{CMD_RUN_PLUGIN_ID, CmdRunPlugin};
        use crate::core::config::ConfigManager;
        use crate::core::i18n::I18nManager;
        use crate::plugin_framework::plugin_manager::PluginManager;
        use crate::plugin_framework::{PluginRegistry, SessionDispatcher};
        use hare_plugin_api::{PluginKind, PluginMetadata, PluginMode};

        let dir = tempfile::tempdir().unwrap();
        let locales = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
        let i18n = I18nManager::load(locales);
        i18n.set_language("zh-Hans");

        let cm = Arc::new(ConfigManager::new(dir.path().join("config")));
        let cmd_run = Arc::new(CmdRunPlugin::new());
        let calc = Arc::new(CalculatorPlugin::new());
        cm.register(cmd_run.clone()).await.unwrap();
        cm.register(calc.clone()).await.unwrap();

        let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
        dispatcher.register_plugin(
            cmd_run,
            Arc::new(PluginMetadata {
                id: CMD_RUN_PLUGIN_ID.to_string(),
                name: "plugins.cmd-run.name".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                author: "Hare".to_string(),
                trigger_keywords: vec![">".to_string()],
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority: 30,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            }),
            true,
        );
        dispatcher.register_plugin(
            calc,
            Arc::new(PluginMetadata {
                id: CALCULATOR_PLUGIN_ID.to_string(),
                name: "plugins.calculator.name".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                author: "Hare".to_string(),
                trigger_keywords: vec!["=".to_string()],
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority: 0,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            }),
            true,
        );

        let pm = Arc::new(PluginManager::new());
        pm.set_config_reader(cm.clone());
        pm.set_i18n_manager(i18n.clone());

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build mock HostApi"),
        );
        let handle = host_api.register("builtin-command-source", PluginSdkConfig::default());
        let source = Arc::new(BuiltinCommandSource::with_context(
            handle,
            i18n.clone(),
            Arc::downgrade(&pm),
            Arc::downgrade(&dispatcher),
        ));

        let mut pipeline = CandidatePipeline::new();
        pipeline.add_source(source.clone());
        pipeline.add_keyword_optimizer(Arc::new(PinyinConverter::new()));
        pipeline.add_keyword_optimizer(Arc::new(FirstLetterExtractor::new()));

        let collected = pipeline.collect().await;
        let names: Vec<&str> = collected
            .get_candidates()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(names.contains(&"问 AI"));
        let cmd_run_label = i18n.t("zh-Hans", "plugins.cmd-run.name");
        let expected_plugin_title = format!("打开「{cmd_run_label}」插件配置");
        assert!(
            names.contains(&expected_plugin_title.as_str()),
            "有配置页的内置插件应出现在内置命令候选中，实际: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("计算器")),
            "零配置项的计算器插件不应出现在内置命令候选中"
        );

        // 拼音与插件 ID 均可直接命中。
        let index = collected.to_index();
        let engine = StandardSearchModel::new();
        for (query, expected) in [
            ("wenai", "问 AI"),
            ("cmd-run", expected_plugin_title.as_str()),
        ] {
            let scored = engine.calculate_scores(&index, query).await;
            assert!(
                scored.iter().any(|s| {
                    index
                        .entries
                        .iter()
                        .find(|e| e.id == s.candidate_id)
                        .is_some_and(|e| e.name == expected)
                }),
                "输入 `{query}` 应命中「{expected}」"
            );
        }

        // 切换至英文并禁用 cmd-run 后，标题本地化为英文且禁用态内置可配置插件仍保留。
        i18n.set_language("en");
        cm.set_enabled(CMD_RUN_PLUGIN_ID, false).unwrap();
        let en_collected = pipeline.collect().await;
        let en_names: Vec<&str> = en_collected
            .get_candidates()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(en_names.contains(&"Open settings"));
        assert!(en_names.contains(&"Ask AI"));
        assert!(en_names.contains(&"Quit Hare"));
        let en_cmd_run = i18n.t("en", "plugins.cmd-run.name");
        assert!(en_names.contains(&format!("Open {en_cmd_run} plugin settings").as_str()));

        host_api.unregister("builtin-command-source");
    }
}
