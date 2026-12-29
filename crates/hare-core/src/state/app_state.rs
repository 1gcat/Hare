use crate::core::agent::{
    AgentActionProposal, AgentAppAction, AgentHistoryStore, AgentManualCache, AgentPluginSummary,
    AgentService, apply_settings_patch,
};
use crate::core::cli_token::CliToken;
use crate::core::config::exclusion_settings::{
    EXCLUSION_CONFIG_ID, ExclusionKind, ExclusionSettings,
};
use crate::core::config::{
    ConfigManager, GENERAL_CONFIG_ID, GeneralSettings, SMART_TRIGGER_CONFIG_ID,
    SmartTriggerSettings, settings_to_update_channel, update_channel_to_setting_value,
};
use crate::core::host::{Host, NoopHost};
use crate::core::i18n::I18nManager;
use crate::core::model::ModelManager;
use crate::core::update_channel::UpdateChannel;
use crate::plugin_framework::plugin_manager::PluginManager;
use crate::plugin_framework::{
    PluginRegistry, SessionDispatcher, build_exclusion_settings_with_candidate,
};
use crate::sdk::HostApi;
use crate::updater::UpdateManager;
use crate::utils::waiting_hashmap::AsyncWaitingHashMap;
use hare_plugin_api::config::ConfigError;
use hare_plugin_api::host::PluginHandle;
use hare_plugin_api::{CandidateId, PluginKind, PluginMode};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;

pub struct AppState {
    session_dispatcher: Arc<SessionDispatcher>,
    config_manager: RwLock<Option<Arc<ConfigManager>>>,
    host: RwLock<Arc<dyn Host>>,
    waiting_hashmap: Arc<AsyncWaitingHashMap<String, Vec<(String, String)>>>,
    game_mode: RwLock<bool>,
    host_api: RwLock<Option<Arc<HostApi>>>,
    core_handle: RwLock<Option<Arc<PluginHandle>>>,
    inspector: RwLock<Option<Arc<crate::plugin_framework::inspector::Inspector>>>,
    /// PluginManager — 插件身份与生命周期的统一入口
    plugin_manager: RwLock<Option<Arc<PluginManager>>>,
    /// CLI server token (cached for the `cli_get_info` IPC command).
    cli_token: RwLock<Option<CliToken>>,
    /// 后端翻译服务（内置语言包 + 插件翻译目录）
    i18n_manager: RwLock<Option<Arc<I18nManager>>>,
    /// 模型管理器（聚合提供方并按 model_id 路由）
    model_manager: Arc<ModelManager>,
    /// 问 AI 多会话历史持久化存储
    agent_history: RwLock<Option<Arc<AgentHistoryStore>>>,
    /// 问 AI 设置说明书进程内共享缓存（跨 `agent_service()` 调用复用，替换配置/语言管理器时清空）。
    agent_manual_cache: Arc<AgentManualCache>,
    /// 版本检查与自动更新状态机（单一权威）
    updater: RwLock<Arc<UpdateManager>>,
}
impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        crate::ensure_rustls_ring_provider();
        let plugin_registry = Arc::new(PluginRegistry::new());
        let session_dispatcher = Arc::new(SessionDispatcher::new(plugin_registry));

        AppState {
            session_dispatcher,
            config_manager: RwLock::new(None),
            host: RwLock::new(Arc::new(NoopHost::default())),
            waiting_hashmap: Arc::new(AsyncWaitingHashMap::new()),
            game_mode: RwLock::new(false),
            host_api: RwLock::new(None),
            core_handle: RwLock::new(None),
            inspector: RwLock::new(None),
            plugin_manager: RwLock::new(None),
            cli_token: RwLock::new(None),
            i18n_manager: RwLock::new(None),
            model_manager: Arc::new(ModelManager::new()),
            agent_history: RwLock::new(None),
            agent_manual_cache: Arc::new(AgentManualCache::default()),
            updater: RwLock::new(Arc::new(UpdateManager::new())),
        }
    }

    pub fn get_session_dispatcher(&self) -> &Arc<SessionDispatcher> {
        &self.session_dispatcher
    }

    pub fn get_config_manager(&self) -> Arc<ConfigManager> {
        self.config_manager
            .read()
            .as_ref()
            .cloned()
            .expect("config manager not initialized")
    }

    /// 尝试获取已注入的 `ConfigManager`（未初始化阶段返回 `None`）。
    pub fn try_get_config_manager(&self) -> Option<Arc<ConfigManager>> {
        self.config_manager.read().as_ref().cloned()
    }

    pub fn set_config_manager(&self, config_manager: Arc<ConfigManager>) {
        *self.config_manager.write() = Some(config_manager);
        self.agent_manual_cache.clear();
    }

    /// 隐藏候选项：经 `SessionDispatcher` 校验候选世代并推导规则后，原子写入 `exclusion-config`。
    ///
    /// 只写规则、不在此重建缓存：`update_settings_atomic` 成功后由 `ConfigEvent::SettingsChanged`
    /// 统一触发 `SessionDispatcher::refresh_candidates`，保证一次隐藏只产生一次重建。
    /// 参数：`candidate_id` - 候选项 ID；`candidate_generation` - 调用方持有的候选缓存世代；
    ///       `kind` - 隐藏方式；`keyword` - 关键字包含子串（仅 `ExclusionKind::Contains` 使用）。
    /// 返回：成功返回 `Ok(())`（同规则已存在时幂等返回）；校验或持久化失败返回 `ConfigError`。
    pub async fn exclude_candidate(
        &self,
        candidate_id: CandidateId,
        candidate_generation: u64,
        kind: ExclusionKind,
        keyword: &str,
    ) -> Result<(), ConfigError> {
        let cm = self
            .try_get_config_manager()
            .ok_or_else(|| ConfigError::ApplyFailed("ConfigManager 未初始化".to_string()))?;
        let entry = self
            .session_dispatcher
            .build_exclusion_rule_for_candidate(candidate_id, candidate_generation, kind, keyword)
            .map_err(|e| ConfigError::ValidationFailed(e.to_string()))?;
        let log_kind = entry.kind;
        let log_target = entry.target.clone();
        let changed = cm
            .update_settings_atomic(EXCLUSION_CONFIG_ID, move |value| {
                let current =
                    serde_json::from_value::<ExclusionSettings>(value.clone()).unwrap_or_default();
                let Some(next) = build_exclusion_settings_with_candidate(&current, entry) else {
                    return false;
                };
                match serde_json::to_value(&next) {
                    Ok(serialized) => {
                        *value = serialized;
                        true
                    }
                    Err(_) => false,
                }
            })
            .await?;
        if changed {
            tracing::info!("[结果排除] 已隐藏目标: {:?} {}", log_kind, log_target);
        } else {
            tracing::info!("[结果排除] 规则已存在: {:?} {}", log_kind, log_target);
        }
        Ok(())
    }

    /// 启停内置插件并同步会话路由与候选缓存。
    ///
    /// 参数：`plugin_id` - 内置插件 ID；`enabled` - 目标启用状态。
    /// 返回：成功返回 `Ok(())`；未初始化、组件未注册或落盘失败返回 `ConfigError`。
    pub async fn set_builtin_plugin_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<(), ConfigError> {
        let cm = self
            .try_get_config_manager()
            .ok_or_else(|| ConfigError::ApplyFailed("ConfigManager 未初始化".to_string()))?;
        cm.set_enabled_async(plugin_id, enabled).await?;
        self.session_dispatcher
            .set_plugin_enabled(plugin_id, enabled);
        self.session_dispatcher.refresh_candidates().await;
        Ok(())
    }

    /// 原子切换指定插件的第一候选项智能触发开关并持久化。
    ///
    /// 参数：`plugin_id` - 插件 ID；`enabled` - 目标启用状态。
    /// 返回：成功返回 `Ok(())`；未初始化、组件未注册或落盘失败返回 `ConfigError`。
    pub async fn set_plugin_smart_trigger_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<(), ConfigError> {
        let cm = self
            .try_get_config_manager()
            .ok_or_else(|| ConfigError::ApplyFailed("ConfigManager 未初始化".to_string()))?;
        cm.update_settings_atomic(SMART_TRIGGER_CONFIG_ID, |value| {
            let current =
                serde_json::from_value::<SmartTriggerSettings>(value.clone()).unwrap_or_default();
            let mut next = current.clone();
            next.set_plugin_enabled(plugin_id, enabled);
            if next == current && !value.is_null() {
                return false;
            }
            match serde_json::to_value(&next) {
                Ok(serialized) => {
                    *value = serialized;
                    true
                }
                Err(_) => false,
            }
        })
        .await?;
        Ok(())
    }

    /// 当前宿主端口（默认为无窗口实现；GPUI 宿主启动时替换）。
    pub fn get_host(&self) -> Arc<dyn Host> {
        self.host.read().clone()
    }

    /// 安装宿主实现（GPUI / 测试）。
    pub fn set_host(&self, host: Arc<dyn Host>) {
        *self.host.write() = host;
    }

    pub fn get_waiting_hashmap(&self) -> Arc<AsyncWaitingHashMap<String, Vec<(String, String)>>> {
        self.waiting_hashmap.clone()
    }

    pub fn set_game_mode(&self, game_mode: bool) {
        *self.game_mode.write() = game_mode;
    }

    pub fn get_game_mode(&self) -> bool {
        *self.game_mode.read()
    }

    pub fn get_host_api(&self) -> Arc<HostApi> {
        self.host_api
            .read()
            .as_ref()
            .cloned()
            .expect("host_api not initialized")
    }

    pub fn set_host_api(&self, host_api: Arc<HostApi>) {
        *self.host_api.write() = Some(host_api);
    }

    pub fn get_core_handle(&self) -> Arc<PluginHandle> {
        self.core_handle
            .read()
            .as_ref()
            .cloned()
            .expect("core_handle not initialized")
    }

    pub fn set_core_handle(&self, handle: Arc<PluginHandle>) {
        *self.core_handle.write() = Some(handle);
    }

    pub fn get_inspector(&self) -> Option<Arc<crate::plugin_framework::inspector::Inspector>> {
        self.inspector.read().clone()
    }

    pub fn set_inspector(&self, inspector: Arc<crate::plugin_framework::inspector::Inspector>) {
        *self.inspector.write() = Some(inspector);
    }

    /// 从 ConfigManager 读取并解析 `general-config` 强类型配置。
    /// 未初始化、组件缺失或解析失败时记录告警并回退默认值。
    fn load_general_settings(&self) -> GeneralSettings {
        self.config_manager
            .read()
            .as_ref()
            .and_then(|cm| cm.get_settings(GENERAL_CONFIG_ID))
            .and_then(
                |value| match serde_json::from_value::<GeneralSettings>(value) {
                    Ok(settings) => Some(settings),
                    Err(error) => {
                        tracing::warn!(error = %error, "反序列化 general-config 失败，回退默认值");
                        None
                    }
                },
            )
            .unwrap_or_default()
    }

    /// 检查调试模式是否开启。
    /// 直接从 ConfigManager 读取 `GeneralSettings.is_debug_mode`，无需维护独立状态。
    pub fn is_debug_mode(&self) -> bool {
        self.load_general_settings().is_debug_mode
    }

    /// 系统托盘图标是否显示。
    /// 直接从 ConfigManager 读取 `GeneralSettings.is_show_tray_icon`，无需维护独立状态。
    pub fn is_show_tray_icon(&self) -> bool {
        self.load_general_settings().is_show_tray_icon
    }

    /// 启动时是否自动检查新版本（直接读取 `GeneralSettings.check_update_on_startup`）。
    pub fn is_check_update_on_startup(&self) -> bool {
        self.load_general_settings().check_update_on_startup
    }

    /// 当前软件更新通道策略（直接读取 `GeneralSettings.update_channel`，单一权威）。
    pub fn update_channel(&self) -> UpdateChannel {
        settings_to_update_channel(&self.load_general_settings())
    }

    /// 原子切换软件更新通道并持久化到 `general-config`，保留其他通用设置字段不变。
    ///
    /// 参数：`channel` - 目标更新通道（`Auto` / `Cnb` / `Github`）。
    /// 返回：发生真实变更返回 `Ok(true)`，与当前配置相同返回 `Ok(false)`；未初始化或落盘失败返回 `ConfigError`。
    pub async fn set_update_channel(&self, channel: UpdateChannel) -> Result<bool, ConfigError> {
        let cm = self
            .try_get_config_manager()
            .ok_or_else(|| ConfigError::ApplyFailed("ConfigManager 未初始化".to_string()))?;
        let target = update_channel_to_setting_value(channel).to_string();
        cm.update_settings_atomic(GENERAL_CONFIG_ID, move |value| {
            let mut settings =
                serde_json::from_value::<GeneralSettings>(value.clone()).unwrap_or_default();
            if settings.update_channel == target && !value.is_null() {
                return false;
            }
            settings.update_channel = target.clone();
            match serde_json::to_value(&settings) {
                Ok(serialized) => {
                    *value = serialized;
                    true
                }
                Err(_) => false,
            }
        })
        .await
    }

    /// 获取版本更新管理器（状态机唯一权威）。
    pub fn updater(&self) -> Arc<UpdateManager> {
        self.updater.read().clone()
    }

    /// 替换版本更新管理器（供测试或自定义镜像配置注入）。
    /// 参数：`updater` - 新的更新管理器实例。
    /// 返回：无。
    pub fn set_updater(&self, updater: Arc<UpdateManager>) {
        *self.updater.write() = updater;
    }

    pub fn get_plugin_manager(&self) -> Arc<PluginManager> {
        self.plugin_manager
            .read()
            .as_ref()
            .cloned()
            .expect("plugin_manager not initialized")
    }

    /// 尝试获取已注入的 `PluginManager`（未初始化阶段返回 `None`）。
    pub fn try_get_plugin_manager(&self) -> Option<Arc<PluginManager>> {
        self.plugin_manager.read().as_ref().cloned()
    }

    pub fn set_plugin_manager(&self, manager: Arc<PluginManager>) {
        *self.plugin_manager.write() = Some(manager);
    }

    pub fn get_cli_token(&self) -> Option<CliToken> {
        self.cli_token.read().clone()
    }

    pub fn set_cli_token(&self, token: CliToken) {
        *self.cli_token.write() = Some(token);
    }

    /// 清除内存中缓存的 CLI 服务连接信息。
    pub fn clear_cli_token(&self) {
        *self.cli_token.write() = None;
    }

    pub fn get_i18n_manager(&self) -> Arc<I18nManager> {
        self.i18n_manager
            .read()
            .as_ref()
            .cloned()
            .expect("i18n manager not initialized")
    }

    pub fn set_i18n_manager(&self, i18n_manager: Arc<I18nManager>) {
        *self.i18n_manager.write() = Some(i18n_manager);
        self.agent_manual_cache.clear();
    }

    /// 获取模型管理器。
    pub fn get_model_manager(&self) -> Arc<ModelManager> {
        self.model_manager.clone()
    }

    /// 获取问 AI 历史持久化存储。
    pub fn get_agent_history_store(&self) -> Arc<AgentHistoryStore> {
        self.agent_history
            .read()
            .as_ref()
            .cloned()
            .expect("agent_history not initialized")
    }

    /// 设置问 AI 历史持久化存储。
    pub fn set_agent_history_store(&self, store: Arc<AgentHistoryStore>) {
        *self.agent_history.write() = Some(store);
    }

    /// 获取问 AI 会话服务（封装非阻塞历史持久化、共享说明书缓存与流式问答编排）。
    ///
    /// 返回：绑定当前历史存储、模型管理器、配置管理器、翻译服务、核心句柄与共享说明书缓存的 `AgentService`。
    pub fn agent_service(&self) -> AgentService {
        AgentService::with_manual_cache(
            self.get_agent_history_store(),
            self.get_model_manager(),
            self.get_config_manager(),
            self.get_i18n_manager(),
            self.get_core_handle(),
            self.agent_manual_cache.clone(),
        )
    }

    /// 采集当前已安装插件（内置与第三方）的只读摘要列表，供 AI 助手控制提案工具校验插件 ID 与状态。
    ///
    /// 返回：按插件注册顺序排列的 `AgentPluginSummary` 列表；`PluginManager` 尚未初始化时返回空列表。
    pub fn collect_agent_plugins(&self) -> Vec<AgentPluginSummary> {
        let Some(pm) = self.plugin_manager.read().clone() else {
            return Vec::new();
        };
        let Some(config) = self.try_get_config_manager() else {
            return Vec::new();
        };
        let i18n = self.get_i18n_manager();
        let lang = i18n.current_language();
        pm.list_plugins(config.as_ref(), &self.session_dispatcher)
            .into_iter()
            .map(|plugin| AgentPluginSummary {
                plugin_id: plugin.plugin_id,
                name: i18n.t(&lang, &plugin.name),
                is_third_party: plugin.kind == PluginKind::ThirdParty,
                enabled: plugin.enabled,
            })
            .collect()
    }

    /// 执行已由用户弹窗确认的 AI 控制提案（写入配置、启停插件/组件、重置默认、刷新索引或唤起搜索窗）。
    ///
    /// 所有配置写操作均经 `ConfigManager` 原子写锁与完整 5 步流水线（校验 → 应用 → 持久化 → 回调 → 广播）；
    /// 参数：`proposal` - 用户已点击确认的提案载荷。
    /// 返回：执行成功返回 `Ok(())`；组件未找到、校验或持久化失败返回可读错误消息 `Err(String)`。
    pub async fn execute_agent_action_proposal(
        &self,
        proposal: &AgentActionProposal,
    ) -> Result<(), String> {
        match proposal {
            AgentActionProposal::UpdateSettings {
                component_id,
                changes,
                ..
            } => {
                let cm = self
                    .try_get_config_manager()
                    .ok_or_else(|| "ConfigManager 未初始化".to_string())?;
                let patch = changes.clone();
                cm.update_settings_atomic(component_id, |current| {
                    apply_settings_patch(current, &patch)
                })
                .await
                .map_err(|error| error.to_string())?;
                Ok(())
            }
            AgentActionProposal::AppAction { action, .. } => match action {
                AgentAppAction::TogglePlugin {
                    plugin_id,
                    is_third_party,
                    enabled,
                    ..
                } => {
                    if *is_third_party {
                        let pm = self.get_plugin_manager();
                        let host = self.get_host();
                        pm.set_third_party_enabled(plugin_id, *enabled, host)
                            .await
                            .map_err(|error| error.to_string())?;
                        self.session_dispatcher.refresh_candidates().await;
                    } else {
                        self.set_builtin_plugin_enabled(plugin_id, *enabled)
                            .await
                            .map_err(|error| error.to_string())?;
                    }
                    Ok(())
                }
                AgentAppAction::SetComponentEnabled {
                    component_id,
                    enabled,
                    ..
                } => {
                    let cm = self
                        .try_get_config_manager()
                        .ok_or_else(|| "ConfigManager 未初始化".to_string())?;
                    cm.set_enabled_async(component_id, *enabled)
                        .await
                        .map_err(|error| error.to_string())?;
                    self.session_dispatcher.refresh_candidates().await;
                    Ok(())
                }
                AgentAppAction::ResetComponentSettings { component_id, .. } => {
                    let cm = self
                        .try_get_config_manager()
                        .ok_or_else(|| "ConfigManager 未初始化".to_string())?;
                    cm.reset_to_default(component_id)
                        .await
                        .map_err(|error| error.to_string())
                }
                AgentAppAction::RefreshCandidates => {
                    self.session_dispatcher.refresh_candidates().await;
                    Ok(())
                }
                AgentAppAction::ShowSearchWindow => {
                    self.get_host().show_main_window();
                    Ok(())
                }
            },
        }
    }

    /// 收集「组件 id → 触发方式文本」：触发词、触发说明与声明式智能触发规则均取自插件元数据。
    ///
    /// 键用 `Configurable::component_id()`：说明书的组件条目来自 `ConfigManager` 的注册组件，
    /// 两处必须同一身份——插件 id 与组件 id 可以不同，用 `PluginMetadata.id` 当键会让触发段对不上。
    /// 内置插件的触发说明与规则标题是 i18n key，按当前语言翻译；第三方 manifest 给的是原文，翻译服务原样返回。
    /// 不过滤插件的启用状态：说明书同样收录停用组件，模型据此可提示用户先启用。
    ///
    /// 返回：仅含有触发信息的组件；说明书据此渲染组件行的触发段。
    pub fn collect_triggers(&self) -> HashMap<String, String> {
        let i18n = self.get_i18n_manager();
        let lang = i18n.current_language();
        let mut triggers = HashMap::new();
        for (plugin, meta) in self
            .session_dispatcher
            .plugin_registry()
            .get_all_with_metadata()
        {
            let description = meta
                .trigger_description
                .as_deref()
                .map(|key| single_line(&i18n.t(&lang, key)))
                .filter(|text| !text.is_empty());
            let mut smart_labels = Vec::new();
            for rule in &meta.match_rules {
                let raw_label = match rule {
                    hare_plugin_api::MatchRule::Regex { label, .. }
                    | hare_plugin_api::MatchRule::Keyword { label, .. }
                    | hare_plugin_api::MatchRule::Over { label, .. } => label,
                };
                let resolved = single_line(&i18n.t(&lang, raw_label));
                if !resolved.is_empty() && !smart_labels.contains(&resolved) {
                    smart_labels.push(resolved);
                }
            }
            if let Some(text) = trigger_text(
                description.as_deref(),
                &meta.trigger_keywords,
                &smart_labels,
                meta.mode,
            ) {
                triggers.insert(plugin.component_id().to_string(), text);
            }
        }
        triggers
    }
}

/// 触发文本的字符上限：第三方文本进说明书是逐行渲染，超长会挤占上下文。
const TRIGGER_TEXT_MAX_CHARS: usize = 200;

/// 生成触发段文本：说明优先，并补充关键词与第一候选项智能触发能力；三者均空时返回 None。
///
/// 参数：`description` - 已压成单行、按当前语言翻译好的触发说明；
/// `keywords` - 插件声明的触发词（去首尾空白、丢弃空串）；
/// `smart_labels` - 插件 `match_rules` 解析出的智能触发能力标签；`mode` - 插件形态。
/// 返回：自含标签的触发段文本（如「触发词：=；智能触发：计算表达式」），由说明书组件行直接拼接。
fn trigger_text(
    description: Option<&str>,
    keywords: &[String],
    smart_labels: &[String],
    mode: PluginMode,
) -> Option<String> {
    // 「触发词」只对行内插件成立；面板插件的关键词是候选搜索关键字，输入后作为候选项出现
    let keyword_label = if mode == PluginMode::Inline {
        "触发词"
    } else {
        "候选关键词"
    };
    let keywords = keywords
        .iter()
        .map(|keyword| keyword.trim())
        .filter(|keyword| !keyword.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");
    let smart = smart_labels
        .iter()
        .map(|label| label.trim())
        .filter(|label| !label.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");

    let mut details = Vec::new();
    if !keywords.is_empty() {
        details.push(format!("{keyword_label}：{keywords}"));
    }
    if !smart.is_empty() {
        details.push(format!("智能触发：{smart}"));
    }
    let detail_text = details.join("；");

    let combined = match (description, detail_text.is_empty()) {
        (Some(description), false) => format!("{description}（{detail_text}）"),
        (Some(description), true) => description.to_string(),
        (None, false) => detail_text,
        (None, true) => return None,
    };
    Some(single_line(&combined))
}

/// 压成单行并截断：说明书按行渲染，第三方文本里的换行与连续空白会破坏行结构。
fn single_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(TRIGGER_TEXT_MAX_CHARS).collect()
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("waiting_hashmap", &self.waiting_hashmap)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{AppState, trigger_text};
    use crate::core::config::setting_builders::SchemaBuilder;
    use crate::core::config::{ConfigManager, GENERAL_CONFIG_ID};
    use async_trait::async_trait;
    use hare_plugin_api::PluginMode;
    use hare_plugin_api::config::{
        ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
    };
    use std::sync::Arc;

    struct GeneralSettingsStub {
        core: ComponentCore,
        settings: serde_json::Value,
    }

    #[async_trait]
    impl Configurable for GeneralSettingsStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            vec![
                SchemaBuilder::boolean("is_debug_mode", "调试模式", "").build(),
                SchemaBuilder::boolean("is_show_tray_icon", "托盘图标", "").build(),
            ]
        }

        fn get_settings(&self) -> serde_json::Value {
            self.settings.clone()
        }

        async fn validate_settings(
            &self,
            _settings: &serde_json::Value,
        ) -> Result<(), ConfigError> {
            // 允许测试注入损坏类型载荷以覆盖反序列化失败回退分支
            Ok(())
        }
    }

    #[tokio::test]
    async fn general_flags_parse_typed_settings_and_fallback_on_missing_or_corrupt() {
        let state = AppState::new();
        // 未注入 ConfigManager 时回退 GeneralSettings 默认值
        assert!(!state.is_debug_mode());
        assert!(state.is_show_tray_icon());

        // 注入有效配置
        let dir1 = tempfile::tempdir().unwrap();
        let cm_valid = Arc::new(ConfigManager::new(dir1.path().to_path_buf()));
        cm_valid
            .register(Arc::new(GeneralSettingsStub {
                core: ComponentCore::new(
                    GENERAL_CONFIG_ID.to_string(),
                    "通用".to_string(),
                    String::new(),
                    ComponentType::Core,
                    0,
                ),
                settings: serde_json::json!({
                    "is_debug_mode": true,
                    "is_show_tray_icon": false,
                }),
            }))
            .await
            .unwrap();
        state.set_config_manager(cm_valid);
        assert!(state.is_debug_mode());
        assert!(!state.is_show_tray_icon());

        // 注入损坏类型配置时记录告警并安全回退默认值
        let dir2 = tempfile::tempdir().unwrap();
        let cm_corrupt = Arc::new(ConfigManager::new(dir2.path().to_path_buf()));
        cm_corrupt
            .register(Arc::new(GeneralSettingsStub {
                core: ComponentCore::new(
                    GENERAL_CONFIG_ID.to_string(),
                    "通用".to_string(),
                    String::new(),
                    ComponentType::Core,
                    0,
                ),
                settings: serde_json::json!({
                    "is_debug_mode": "not-a-bool",
                    "is_show_tray_icon": 123,
                }),
            }))
            .await
            .unwrap();
        state.set_config_manager(cm_corrupt);
        assert!(!state.is_debug_mode());
        assert!(state.is_show_tray_icon());
    }

    #[test]
    fn trigger_text_includes_keywords_and_smart_match_rules() {
        assert_eq!(
            trigger_text(
                None,
                &["=".to_string()],
                &["计算表达式".to_string()],
                PluginMode::Inline
            ),
            Some("触发词：=；智能触发：计算表达式".to_string())
        );
        assert_eq!(
            trigger_text(
                Some("输入网址自动命中"),
                &[],
                &["在浏览器中打开".to_string()],
                PluginMode::Inline
            ),
            Some("输入网址自动命中（智能触发：在浏览器中打开）".to_string())
        );
        assert_eq!(
            trigger_text(None, &[], &["翻译文本".to_string()], PluginMode::Inline),
            Some("智能触发：翻译文本".to_string())
        );
        assert_eq!(
            trigger_text(None, &["fy".to_string()], &[], PluginMode::Inline),
            Some("触发词：fy".to_string())
        );
        assert_eq!(trigger_text(None, &[], &[], PluginMode::Inline), None);
    }

    #[tokio::test]
    async fn app_state_orchestrates_exclude_builtin_toggle_and_smart_trigger() {
        use crate::builtin_plugin::config::exclusion_config::ExclusionConfig;
        use crate::builtin_plugin::config::smart_trigger_config::SmartTriggerConfigComponent;
        use crate::core::config::exclusion_settings::{
            EXCLUSION_CONFIG_ID, ExclusionKind, ExclusionSettings,
        };
        use crate::core::config::{SMART_TRIGGER_CONFIG_ID, SmartTriggerSettings};
        use hare_plugin_api::services::IconRequest;
        use hare_plugin_api::{
            CachedCandidateData, ExecutionTarget, Plugin, PluginContext, PluginError, PluginKind,
            PluginMetadata, Query, QueryResponse, SearchCandidate,
        };

        struct BuiltinPluginStub {
            core: ComponentCore,
        }

        impl Configurable for BuiltinPluginStub {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl Plugin for BuiltinPluginStub {
            async fn init(
                &self,
                _ctx: &PluginContext,
                _handle: Option<Arc<hare_plugin_api::PluginHandle>>,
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

        let dir = tempfile::tempdir().unwrap();
        let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
        cm.register(Arc::new(ExclusionConfig::new())).await.unwrap();
        cm.register(Arc::new(SmartTriggerConfigComponent::default()))
            .await
            .unwrap();

        let builtin_id = "builtin.calc.probe";
        let meta = Arc::new(PluginMetadata {
            id: builtin_id.to_string(),
            name: "Calc Probe".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: vec!["=".to_string()],
            trigger_description: None,
            supported_os: vec!["windows".to_string()],
            priority: 10,
            kind: PluginKind::Builtin,
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: Vec::new(),
        });
        let plugin = Arc::new(BuiltinPluginStub {
            core: ComponentCore::new(
                builtin_id.to_string(),
                "Calc Probe".to_string(),
                String::new(),
                ComponentType::Plugin,
                10,
            ),
        });
        cm.register(plugin.clone() as Arc<dyn Configurable>)
            .await
            .unwrap();
        cm.load_from_storage().await.unwrap();

        let state = AppState::new();
        state.set_config_manager(cm.clone());
        let sd = state.get_session_dispatcher();
        sd.set_config_reader(cm.clone());
        sd.register_plugin(plugin, meta, true);

        let mut candidates = CachedCandidateData::new();
        candidates.add_candidate(SearchCandidate {
            id: 0,
            name: "Demo".to_string(),
            icon: IconRequest::Path(String::new()),
            target: ExecutionTarget::Path("C:\\tools\\demo.exe".to_string()),
            keywords: vec!["demo".to_string()],
            bias: 0.0,
            trigger_keywords: Vec::new(),
        });
        candidates.bump_generation();
        let generation = candidates.generation();
        let candidate_id = candidates.get_candidates()[0].id;
        sd.set_cached_candidates(candidates);

        // 1. exclude_candidate 写入 exclusion-config 且重复调用幂等
        state
            .exclude_candidate(candidate_id, generation, ExclusionKind::Exact, "")
            .await
            .expect("exclude_candidate 应成功");
        state
            .exclude_candidate(candidate_id, generation, ExclusionKind::Exact, "")
            .await
            .expect("重复 exclude_candidate 应幂等成功");
        let excl: ExclusionSettings =
            serde_json::from_value(cm.get_settings(EXCLUSION_CONFIG_ID).unwrap()).unwrap();
        assert_eq!(excl.rules.len(), 1);
        assert_eq!(excl.rules[0].target, "C:\\tools\\demo.exe");

        // 2. set_builtin_plugin_enabled 同步更新 CM 与 SD
        state
            .set_builtin_plugin_enabled(builtin_id, false)
            .await
            .expect("禁用内置插件应成功");
        assert!(!cm.is_enabled(builtin_id));
        assert!(!sd.is_plugin_enabled(builtin_id));

        // 3. set_plugin_smart_trigger_enabled 原子持久化
        state
            .set_plugin_smart_trigger_enabled(builtin_id, false)
            .await
            .expect("关闭智能触发应成功");
        let st: SmartTriggerSettings =
            serde_json::from_value(cm.get_settings(SMART_TRIGGER_CONFIG_ID).unwrap()).unwrap();
        assert!(!st.is_plugin_enabled(builtin_id));
    }
}
