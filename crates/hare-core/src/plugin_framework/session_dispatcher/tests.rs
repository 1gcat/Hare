//! `SessionDispatcher` 单元测试集：覆盖触发词路由、查询门控、确认分发、动态第一候选项与管道事件联动。

use super::*;
use crate::core::action_ids::{
    ACTION_ACTIVATE_WINDOW, ACTION_EXECUTE, ACTION_EXECUTE_ADMIN, ACTION_FILE_SEARCH_COPY_PATH,
    ACTION_FILE_SEARCH_REVEAL, ACTION_FILE_SEARCH_RUN_AS_ADMIN, ACTION_OPEN_FOLDER,
};
use crate::core::config::{
    ConfigEvent, HOTKEY_CONFIG_ID, SMART_TRIGGER_CONFIG_ID, WINDOW_BEHAVIOR_CONFIG_ID,
};
use crate::core::session_state::{
    InputMatch, PluginIdentity, PluginPanelContent, PluginView, SessionOwner, SessionStateEvent,
};
use crate::sdk::HostApi;
use hare_plugin_api::services::icon_request::IconRequest;
use hare_plugin_api::services::resource::AppResourceService;
use hare_plugin_api::services::storage::storage_service::StorageService;
use hare_plugin_api::services::theme::{Theme, ThemeProvider};
use hare_plugin_api::services::timer::TokioTimerManager;
use hare_plugin_api::{
    ActionExecutor, CachedCandidateData, CandidateId, CandidateMatchOutcome, CandidateMatchPreview,
    CandidateMatchRequest, ExecutionContext, ExecutionError, ExecutionTarget, HostApiError,
    ListItem, MatchRule, Plugin, PluginError, PluginHandle, PluginKind, PluginMetadata, PluginMode,
    PluginTriggerRef, Query, QueryChannel, QueryResponse, RefineMode, ResultAction,
    SearchCandidate, TargetType, TriggerAction, TriggerActionBehavior, keyword_trigger_match,
};
use parking_lot::{Mutex, RwLock};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::core::config::ConfigManager;
use crate::core::config::setting_builders::SchemaBuilder;
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, PrimitiveType, SettingDefinition,
};
use hare_plugin_api::mock::helpers::mock_platform_services;
use hare_plugin_api::mock::*;
use hare_plugin_api::plugin::{PanelInteraction, PanelKeyAction, PanelKeyBinding};

/// 测试主题提供器，固定返回浅色主题。
struct StubThemeProvider;

impl ThemeProvider for StubThemeProvider {
    /// 返回固定浅色主题供测试 HostApi 构造。
    fn current_system_theme(&self) -> Result<Theme, HostApiError> {
        Ok(Theme::Light)
    }
}

/// 构建仅含桩组件的 HostApi（测试专用，不触达真实平台能力）。
/// 平台端口用 mock_platform_services() 全桩构造（主题提供器替换为本地固定浅色桩）。
fn test_host_api() -> Arc<HostApi> {
    let storage: Arc<dyn StorageService> = Arc::new(StubStorageService);
    let mut platform = mock_platform_services();
    platform.theme_provider = Arc::new(StubThemeProvider);
    let api = HostApi::builder("mock_icons".to_string())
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
        .expect("构建测试 HostApi 失败");
    Arc::new(api)
}

/// 触发词路由测试用最小插件桩 —— 仅填充元数据（触发词）与匹配裁决，其余方法空实现。
/// 避免测试模块引用内置实现（plugin_framework 层不得依赖 builtin_plugin，P3 层级）。
struct TriggerStubPlugin {
    /// 插件级元数据：`trigger_keywords` 决定框架关键词判定的输入。
    metadata: PluginMetadata,
    /// 组件级身份。
    core: ComponentCore,
    /// 自定义匹配结果：None = 不覆盖（跑与生产默认实现同一份关键词判定）；Some = 覆盖返回值。
    custom_verdict: Option<bool>,
}

impl TriggerStubPlugin {
    /// 该桩的插件级元数据副本（注册中心条目数据源）。
    fn metadata_arc(&self) -> Arc<PluginMetadata> {
        Arc::new(self.metadata.clone())
    }

    fn with_trigger(trigger: &str) -> Self {
        Self::with_trigger_and_id(trigger, &format!("test.{}", trigger))
    }

    /// 以 panel 形态（独立插件）构造：query 返回 Empty（非 CustomPanel），
    /// 供热键唤醒契约违约路径测试（mode 校验通过后仍会因响应非 CustomPanel 被拒）。
    fn with_panel_trigger(trigger: &str) -> Self {
        let mut plugin = Self::with_trigger(trigger);
        plugin.metadata.mode = PluginMode::Panel;
        plugin
    }

    /// 以 inline 形态 + 声明热键构造：热键唤醒应被 mode 校验拒绝（行内插件不可热键唤醒）。
    fn with_inline_hotkey_trigger(trigger: &str) -> Self {
        let mut plugin = Self::with_trigger(trigger);
        plugin.metadata.hotkey = Some("Ctrl+E".to_string());
        plugin
    }

    /// 指定插件 id 的构造器：允许两个插件声明相同触发词（用于并存与优先级裁决测试）。
    fn with_trigger_and_id(trigger: &str, id: &str) -> Self {
        Self {
            metadata: PluginMetadata {
                id: id.to_string(),
                name: format!("stub-{}", trigger),
                version: "0.1.0".to_string(),
                description: "测试桩".to_string(),
                author: "test".to_string(),
                trigger_keywords: vec![trigger.to_string()],
                trigger_description: None,
                supported_os: Vec::new(),
                priority: 0,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            },
            core: ComponentCore::new(
                id.to_string(),
                "测试桩".to_string(),
                "触发词路由测试".to_string(),
                ComponentType::Plugin,
                0,
            ),
            custom_verdict: None,
        }
    }

    /// 自定义匹配桩：`match_query` 恒返回指定结果（触发词仍声明，用于验证
    /// "覆盖后由插件自行判定，不再走框架关键词规则"）。
    fn with_custom_matcher(trigger: &str, matched: bool) -> Self {
        let mut plugin = Self::with_trigger(trigger);
        plugin.custom_verdict = Some(matched);
        plugin
    }
}

impl Configurable for TriggerStubPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }
}

#[async_trait]
impl Plugin for TriggerStubPlugin {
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

    /// 查询匹配：未指定自定义结果时，按生产默认实现同一份共享关键词判定作答。
    async fn match_query(&self, raw_query: &str, keywords: &[String]) -> bool {
        self.custom_verdict
            .unwrap_or_else(|| keyword_trigger_match(keywords, raw_query).is_some())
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

/// 关键词模型插件注册后参与路由：触发词 + 空格命中并切出查询词；无空格不命中。
/// 回归：此前 kernel 只调 plugin_registry().register（不参与路由），
/// 导致内置触发式插件（translator/calculator）路由恒 miss、静默落入默认搜索。
#[tokio::test]
async fn keyword_model_plugin_routes_on_trigger_with_space() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let plugin = Arc::new(TriggerStubPlugin::with_trigger("="));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    let hit = dispatcher
        .locate_plugin("= 1+1")
        .await
        .expect("触发词 + 空格应命中");
    assert_eq!(hit.plugin_id, "test.=");
    assert_eq!(hit.search_term, "1+1");

    // 无空格分隔 → 不命中（与前端关键词镜像判定一致）
    assert!(dispatcher.locate_plugin("=1+1").await.is_none());
}

/// 禁用插件后不再参与路由；重新启用后恢复。对未注册插件启用无害。
/// 回归：config_set_enabled 对 Plugin 类型组件曾「无需响应」，禁用后插件仍可路由使用。
#[tokio::test]
async fn set_plugin_enabled_toggles_routing() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let plugin = Arc::new(TriggerStubPlugin::with_trigger("="));
    let plugin_id = plugin.metadata.id.clone();
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);
    assert!(dispatcher.locate_plugin("= 1+1").await.is_some());

    dispatcher.set_plugin_enabled(&plugin_id, false);
    assert!(dispatcher.locate_plugin("= 1+1").await.is_none());

    dispatcher.set_plugin_enabled(&plugin_id, true);
    assert!(dispatcher.locate_plugin("= 1+1").await.is_some());

    // 对未注册插件启用：无害（无路由资格可恢复）
    dispatcher.set_plugin_enabled("not-registered", true);
    assert!(dispatcher.locate_plugin("= 1+1").await.is_some());
}

/// 持久化为禁用的插件注册时不参与路由（重启后保持禁用语义）。
#[tokio::test]
async fn register_disabled_plugin_does_not_route() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let plugin = Arc::new(TriggerStubPlugin::with_trigger("="));
    let plugin_id = plugin.metadata.id.clone();
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), false);

    assert!(dispatcher.locate_plugin("= 1+1").await.is_none());

    dispatcher.set_plugin_enabled(&plugin_id, true);
    assert!(dispatcher.locate_plugin("= 1+1").await.is_some());
}

/// 同名触发词并存不再被拒绝：多个插件同时命中时按 (priority, plugin_id) 确定性裁决，
/// 胜者禁用后次优先者接管（不因并存而失效）。
#[tokio::test]
async fn same_keyword_coexists_and_priority_decides() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let mut plugin_a = TriggerStubPlugin::with_trigger_and_id("=", "plugin-a");
    plugin_a.metadata.priority = 10;
    let plugin_a = Arc::new(plugin_a);
    let mut plugin_b = TriggerStubPlugin::with_trigger_and_id("=", "plugin-b");
    plugin_b.metadata.priority = 20;
    let plugin_b = Arc::new(plugin_b);

    dispatcher.register_plugin(plugin_a.clone(), plugin_a.metadata_arc(), true);
    dispatcher.register_plugin(plugin_b.clone(), plugin_b.metadata_arc(), true);

    // priority 小者胜（与注册顺序、迭代顺序无关）
    assert_eq!(
        dispatcher
            .locate_plugin("= 1+1")
            .await
            .expect("两个插件都应命中")
            .plugin_id,
        "plugin-a"
    );

    dispatcher.set_plugin_enabled("plugin-a", false);
    assert_eq!(
        dispatcher
            .locate_plugin("= 1+1")
            .await
            .expect("次优先者接管")
            .plugin_id,
        "plugin-b"
    );

    dispatcher.set_plugin_enabled("plugin-b", false);
    assert!(dispatcher.locate_plugin("= 1+1").await.is_none());
}

/// 自定义匹配模型：声明了 `trigger_keywords` 的插件走进程内零 IPC 关键词判定（不调用 `match_query`）；
/// 仅 `trigger_keywords.is_empty() && match_rules.is_empty()` 的旧式自定义检测器才会由 `match_query` 裁决
/// （查询词为原始输入，模型 `custom`）；与关键词插件同时命中时按 `(priority, plugin_id)` 裁决。
#[tokio::test]
async fn custom_matcher_decides_and_competes_by_priority() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));

    // 旧式自定义检测器（无触发词且无 match_rules）返回 false → 不命中
    let mut custom_miss = TriggerStubPlugin::with_custom_matcher("path", false);
    custom_miss.metadata.trigger_keywords.clear();
    let custom_miss = Arc::new(custom_miss);
    dispatcher.register_plugin(custom_miss.clone(), custom_miss.metadata_arc(), true);
    assert!(dispatcher.locate_plugin("path C:\\Users").await.is_none());
    dispatcher.set_plugin_enabled("test.path", false);

    // 声明了 trigger_keywords 的插件：进程内直判命中并剥离触发词（无视 custom_verdict=false）
    let mut kw_short_circuit = TriggerStubPlugin::with_custom_matcher("path", false);
    kw_short_circuit.metadata.id = "kw-short-circuit".to_string();
    kw_short_circuit.metadata.priority = 50;
    let kw_short_circuit = Arc::new(kw_short_circuit);
    dispatcher.register_plugin(
        kw_short_circuit.clone(),
        kw_short_circuit.metadata_arc(),
        true,
    );

    let hit = dispatcher
        .locate_plugin("path C:\\Users")
        .await
        .expect("关键词直判应接管");
    assert_eq!(hit.plugin_id, "kw-short-circuit");
    assert_eq!(hit.search_term, "C:\\Users");
    assert_eq!(
        hit.match_model,
        Some(InputMatch::Keywords {
            trigger_keywords: vec!["path".to_string()]
        })
    );

    // 无触发词且无 match_rules 的旧式检测器命中：查询词为原始输入（模型 custom），priority=1 胜过 priority=50
    let mut detector_like = TriggerStubPlugin::with_custom_matcher("url", true);
    detector_like.metadata.id = "detector-like".to_string();
    detector_like.metadata.priority = 1;
    detector_like.metadata.trigger_keywords.clear();
    let detector_like = Arc::new(detector_like);
    dispatcher.register_plugin(detector_like.clone(), detector_like.metadata_arc(), true);

    let hit = dispatcher
        .locate_plugin("github.com ")
        .await
        .expect("无触发词的自定义匹配应接管");
    assert_eq!(hit.plugin_id, "detector-like");
    assert_eq!(hit.search_term, "github.com ");
    assert_eq!(hit.match_model, Some(InputMatch::Custom));

    // 与优先级更高的关键词插件（priority=0）竞争同一输入：priority 小者胜
    let keyword = Arc::new(TriggerStubPlugin::with_trigger_and_id("path", "kw-path"));
    dispatcher.register_plugin(keyword.clone(), keyword.metadata_arc(), true);
    assert_eq!(
        dispatcher
            .locate_plugin("path x")
            .await
            .expect("应命中")
            .plugin_id,
        "kw-path"
    );
}

/// 沉浸式（Panel）形态插件不参与查询路由——面板形态仅经热键/候选项唤醒。
#[tokio::test]
async fn panel_mode_plugin_does_not_route() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let plugin = Arc::new(TriggerStubPlugin::with_panel_trigger("paneltrig"));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    assert!(dispatcher.locate_plugin("paneltrig x").await.is_none());
}

/// 热键唤醒测试用面板桩 —— query 返回 CustomPanel（形态由构造参数决定）。
struct PanelStubPlugin {
    metadata: PluginMetadata,
    core: ComponentCore,
    keep_search_bar: bool,
}

impl PanelStubPlugin {
    /// 该桩的插件级元数据副本（注册中心条目数据源）。
    fn metadata_arc(&self) -> Arc<PluginMetadata> {
        Arc::new(self.metadata.clone())
    }

    fn new() -> Self {
        Self::with_keep_search_bar(false)
    }

    /// 指定 keep_search_bar 的构造器：false = 全页面接管（合法）；true = 行内面板（契约违约路径测试）。
    fn with_keep_search_bar(keep_search_bar: bool) -> Self {
        Self {
            metadata: PluginMetadata {
                id: "test.panel".to_string(),
                name: "面板桩".to_string(),
                version: "0.1.0".to_string(),
                description: "热键唤醒测试".to_string(),
                author: "test".to_string(),
                trigger_keywords: vec!["test.panel".to_string()],
                trigger_description: None,
                supported_os: Vec::new(),
                priority: 0,
                kind: PluginKind::Builtin,
                hotkey: Some("Ctrl+E".to_string()),
                icon: None,
                mode: PluginMode::Panel,
                match_rules: Vec::new(),
            },
            core: ComponentCore::new(
                "test.panel".to_string(),
                "面板桩".to_string(),
                "热键唤醒测试".to_string(),
                ComponentType::Plugin,
                0,
            ),
            keep_search_bar,
        }
    }
}

impl Configurable for PanelStubPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }
}

#[async_trait]
impl Plugin for PanelStubPlugin {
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
        Ok(QueryResponse::CustomPanel {
            panel_type: "test-panel".to_string(),
            data: serde_json::json!({ "hello": "world" }),
            actions: Vec::new(),
            keep_search_bar: self.keep_search_bar,
        })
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

/// 热键唤醒：空查询 → 插件 CustomPanel → 进入全页面会话并推送含载荷的会话事件。
#[tokio::test]
async fn wake_plugin_enters_immersive_session_with_content() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    let plugin = Arc::new(PanelStubPlugin::new());
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    // 捕获会话事件（后端权威投影推送的唯一通道）
    let events = Arc::new(Mutex::new(Vec::new()));
    let capture = events.clone();
    dispatcher.set_session_emitter(Arc::new(move |event| {
        capture.lock().push(event);
    }));

    dispatcher
        .wake_plugin("test.panel")
        .await
        .expect("热键唤醒应成功");

    assert_eq!(active_plugin_id(&dispatcher).as_deref(), Some("test.panel"));
    assert_eq!(dispatcher.current_view_str(), "plugin_immersive");

    let events = events.lock();
    let event = events.last().expect("应推送会话事件");
    assert_eq!(event_plugin_id(event), Some("test.panel"));
    let interaction = event_interaction(event).expect("插件事件应携带交互契约");
    let _ = &interaction.bindings;
    let content = event_panel_content(event).expect("唤醒推送应携带面板载荷");
    assert_eq!(content.panel_type, "test-panel");
    assert_eq!(content.data, serde_json::json!({ "hello": "world" }));
}

/// 禁用插件不可被热键唤醒（后端权威校验，前端热键表残留过期条目时兜底）。
#[tokio::test]
async fn wake_plugin_rejects_disabled_plugin() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    let plugin = Arc::new(PanelStubPlugin::new());
    // 禁用状态注册（enabled=false）→ 不在启用集合
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), false);

    let err = dispatcher.wake_plugin("test.panel").await.unwrap_err();
    assert!(
        err.to_string().contains("未启用"),
        "应拒绝唤醒禁用插件: {}",
        err
    );
}

/// 热键唤醒要求 CustomPanel 契约：List/Empty 响应属违约，报错避免前后端投影失步。
#[tokio::test]
async fn wake_plugin_rejects_non_custom_panel_response() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    // TriggerStubPlugin 的 query 返回 Empty（非 CustomPanel）；panel 形态才能通过 mode 校验
    let plugin = Arc::new(TriggerStubPlugin::with_panel_trigger("="));
    let plugin_id = plugin.metadata.id.clone();
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    let err = dispatcher.wake_plugin(&plugin_id).await.unwrap_err();
    assert!(
        err.to_string().contains("CustomPanel"),
        "应拒绝非 CustomPanel 响应: {}",
        err
    );
}

/// 热键唤醒仅支持 panel 形态：行内插件即使声明热键也被 mode 校验拒绝。
#[tokio::test]
async fn wake_plugin_rejects_inline_mode() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    // inline 形态 + 声明热键 → mode 校验拒绝（不进入查询）
    let plugin = Arc::new(TriggerStubPlugin::with_inline_hotkey_trigger("="));
    let plugin_id = plugin.metadata.id.clone();
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    let err = dispatcher.wake_plugin(&plugin_id).await.unwrap_err();
    assert!(
        err.to_string().contains("行内形态"),
        "应拒绝 inline 形态热键唤醒: {}",
        err
    );
}

/// 候选项唤醒走统一 executor 管道：插件候选选中（action "open"）经
/// PluginWakeExecutor 解析并执行，最终唤醒面板会话。
#[tokio::test]
async fn plugin_candidate_confirm_wakes_via_executor_pipeline() {
    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_host_api(test_host_api());
    dispatcher.register_executor(Arc::new(
        super::super::plugin_wake_executor::PluginWakeExecutor::new(Arc::downgrade(&dispatcher)),
    ));

    let plugin = Arc::new(PanelStubPlugin::new());
    let plugin_id = plugin.metadata.id.clone();
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    // 构造插件候选并刷新进缓存
    {
        let candidates = dispatcher.build_plugin_candidates();
        assert_eq!(candidates.len(), 1, "应生成 1 个插件候选项");
        assert_eq!(
            candidates[0].target,
            ExecutionTarget::Plugin(plugin_id.clone())
        );
        assert!(
            candidates[0].keywords.contains(&plugin_id),
            "候选关键字应包含触发词"
        );
        assert!(
            candidates[0].keywords.iter().any(|k| k.contains("面板桩")),
            "候选关键字应包含插件名称"
        );
        assert!(
            matches!(candidates[0].icon, IconRequest::Data(_)),
            "候选图标应为 Data 直通（插件元数据 data URL）"
        );
    }
    dispatcher.refresh_candidates().await;

    // 查找插件候选 id（缓存重新分配）
    let candidate_id = dispatcher
        .cached_candidates
        .read()
        .get_candidates()
        .iter()
        .find(|c| matches!(c.target, ExecutionTarget::Plugin(_)))
        .expect("缓存中应存在插件候选")
        .id;

    // 统一确认路径：resolve → execute → wake_plugin
    dispatcher
        .execute_candidate(candidate_id, 0, "open", "", &[])
        .await
        .expect("插件候选确认应成功");

    assert_eq!(active_plugin_id(&dispatcher).as_deref(), Some("test.panel"));
    assert_eq!(dispatcher.current_view_str(), "plugin_immersive");
}

/// 热键唤醒 = 全页面接管：keep_search_bar=true（行内面板）属契约违约，
/// debug 构建用 debug_assert 强制 panic 暴露（测试构建即 debug_assertions 开启，
/// 故此处应 panic）；release 构建降级为 PluginPanel 正常唤醒（该分支在
/// debug_assertions 下不可达，release 路径不在此单测范围内）。
#[tokio::test]
#[should_panic(expected = "keep_search_bar=true")]
async fn wake_plugin_panics_on_keep_search_bar() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    let plugin = Arc::new(PanelStubPlugin::with_keep_search_bar(true));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    // 应 panic（断言消息含 keep_search_bar=true），不返回
    let _ = dispatcher.wake_plugin("test.panel").await;
}

/// 路由测试桩 —— 记录每次 query 调用的（通道, search_term, raw_query, confirm），
/// 可选延迟配合提交门控验证。
/// 记录的查询调用：(通道, search_term, raw_query, confirm)。
type RecordedCall = (QueryChannel, String, String, bool);

struct RecordingStubPlugin {
    metadata: PluginMetadata,
    core: ComponentCore,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    delay: Option<std::time::Duration>,
}

impl RecordingStubPlugin {
    /// 该桩的插件级元数据副本（注册中心条目数据源）。
    fn metadata_arc(&self) -> Arc<PluginMetadata> {
        Arc::new(self.metadata.clone())
    }

    fn new(trigger: &str, calls: Arc<Mutex<Vec<RecordedCall>>>) -> Self {
        let id = format!("test.{}", trigger);
        Self {
            metadata: PluginMetadata {
                id: id.clone(),
                name: format!("recording-{}", trigger),
                version: "0.1.0".to_string(),
                description: "路由测试桩".to_string(),
                author: "test".to_string(),
                trigger_keywords: vec![trigger.to_string()],
                trigger_description: None,
                supported_os: Vec::new(),
                priority: 0,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            },
            core: ComponentCore::new(
                id,
                "路由测试桩".to_string(),
                "查询入口验证".to_string(),
                ComponentType::Plugin,
                0,
            ),
            calls,
            delay: None,
        }
    }

    /// 指定查询延迟：模拟慢查询，配合提交门控测试。
    fn with_delay(mut self, delay: std::time::Duration) -> Self {
        self.delay = Some(delay);
        self
    }
}

impl Configurable for RecordingStubPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }
}

#[async_trait]
impl Plugin for RecordingStubPlugin {
    /// 面板按键契约：Escape → 返回。
    /// 会话投递断链时前端拿不到该声明（面板退出等按键全部失效），供投递不变式测试断言。
    fn interaction_policy(&self) -> PanelInteraction {
        PanelInteraction {
            bindings: vec![PanelKeyBinding {
                key: "Escape".to_string(),
                action: PanelKeyAction::GoBack,
            }],
            ..Default::default()
        }
    }

    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        self.calls.lock().push((
            ctx.query_channel,
            query.search_term.clone(),
            query.raw_query.clone(),
            query.confirm,
        ));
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

/// 面板直调（explicit_plugin_id + Panel 通道）：search_term 小写化、confirm 固定
/// false、不改写会话（只读辅助路径）。
#[tokio::test]
async fn route_query_panel_is_readonly_direct_call() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let plugin = Arc::new(RecordingStubPlugin::new("=", calls.clone()));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    // 调用方 confirm=true：面板直调必须强制为 false
    let query = Query {
        id: "trace".to_string(),
        raw_query: "HeLLo WoRLd".to_string(),
        search_term: String::new(),
        confirm: true,
        is_paste: false,
    };
    let routed = dispatcher
        .route_query_panel("trace-1", &query, "test.=")
        .await
        .expect("面板直调应成功");

    let (channel, search_term, raw_query, confirm) = calls.lock()[0].clone();
    assert_eq!(channel, QueryChannel::Panel, "应透传 Panel 通道");
    assert_eq!(search_term, "hello world", "search_term 应为输入小写化");
    assert_eq!(raw_query, "HeLLo WoRLd", "raw_query 应保持原文");
    assert!(!confirm, "面板直调 confirm 必须固定 false");
    assert_eq!(
        routed.plugin_id.as_deref(),
        Some("test.="),
        "响应应回填插件 id"
    );
    assert_eq!(
        dispatcher.current_view_str(),
        "none",
        "Panel 通道不改写会话"
    );
}

/// 触发词路由（Ui 通道）：search_term 剥离触发词、透传 confirm、命中后写入会话投影。
#[tokio::test]
async fn route_query_ui_routes_trigger_and_enters_session() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let plugin = Arc::new(RecordingStubPlugin::new("=", calls.clone()));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    let query = Query {
        id: "trace".to_string(),
        raw_query: "= 1+1".to_string(),
        search_term: "= 1+1".to_string(),
        confirm: true,
        is_paste: false,
    };
    let routed = dispatcher
        .route_query_ui("trace-1", &query)
        .await
        .expect("触发词路由应成功");

    let (channel, search_term, raw_query, confirm) = calls.lock()[0].clone();
    assert_eq!(channel, QueryChannel::Ui);
    assert_eq!(search_term, "1+1", "search_term 应为剥离触发词后的内容");
    assert_eq!(raw_query, "= 1+1", "raw_query 保持原文");
    assert!(confirm, "触发词路由应透传 confirm");
    assert_eq!(routed.plugin_id.as_deref(), Some("test.="));
    assert_eq!(
        dispatcher.current_view_str(),
        "plugin_panel",
        "UI 通道插件命中应写入会话投影"
    );
}

/// 无触发词命中且未显式指定插件 → 默认搜索（管道未初始化返回空结果，不回填插件）。
#[tokio::test]
async fn route_query_ui_without_plugin_falls_back_to_search() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let query = Query {
        id: "trace".to_string(),
        raw_query: "hello".to_string(),
        search_term: "hello".to_string(),
        confirm: false,
        is_paste: false,
    };
    let routed = dispatcher
        .route_query_ui("trace-1", &query)
        .await
        .expect("默认搜索应成功");
    assert!(matches!(routed.response, QueryResponse::Empty));
    assert_eq!(routed.plugin_id, None);
}

/// UI 入口的行内参数投影：响应为 InlineParam 时写入行内参数子状态与展示形态
/// （`apply_session_projection` 从响应推导的唯一语义派生分支）。
#[tokio::test]
async fn route_query_ui_inline_param_writes_inline_projection() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    // 无引擎管道：候选零分透传，行内参数检测仍按缓存候选进行。
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    let mut cache = CachedCandidateData::new();
    cache.add_candidate(SearchCandidate {
        id: 0,
        name: "回声".to_string(),
        icon: IconRequest::Path(String::new()),
        target: ExecutionTarget::Command("echo {}".to_string()),
        keywords: vec!["echo".to_string()],
        bias: 0.0,
        trigger_keywords: vec!["echo".to_string()],
    });
    dispatcher.set_cached_candidates(cache);

    let query = Query {
        id: "trace".to_string(),
        // 尾随空格 + 触发词精确匹配 → 行内参数入口
        raw_query: "echo ".to_string(),
        search_term: "echo ".to_string(),
        confirm: false,
        is_paste: false,
    };
    let routed = dispatcher
        .route_query_ui("trace-1", &query)
        .await
        .expect("行内参数路由应成功");

    let (inline_candidate_id, trigger_keyword, user_arg_count) = match routed.response {
        QueryResponse::InlineParam {
            candidate_id,
            trigger_keyword,
            user_arg_count,
        } => (candidate_id, trigger_keyword, user_arg_count),
        other => panic!("响应应为 InlineParam: {:?}", other),
    };
    assert_eq!(trigger_keyword, "echo");
    assert_eq!(user_arg_count, 1);
    assert_eq!(
        dispatcher.current_view_str(),
        "inline_param",
        "InlineParam 响应应写入行内参数展示形态"
    );
    assert!(
        matches!(
            *dispatcher.search_state.read(),
            SearchSubState::InlineParam { candidate_id } if candidate_id == inline_candidate_id
        ),
        "行内参数子状态应锁定响应中的候选项"
    );
}

/// 显式直调不存在的插件 → InvalidState（错误消息带入口上下文）。
#[tokio::test]
async fn route_query_panel_explicit_unknown_plugin_errors() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let query = Query {
        id: "trace".to_string(),
        raw_query: "x".to_string(),
        search_term: "x".to_string(),
        confirm: false,
        is_paste: false,
    };
    let err = dispatcher
        .route_query_panel("trace-1", &query, "ghost")
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("面板查询"),
        "错误消息应带入口上下文: {}",
        err
    );
}

/// 提交门控（仅 UI 入口有版本域）：慢查询执行期间更新的查询进入 → 旧查询过期丢弃
/// （空响应 + 仍回填归属），且**不得改写会话投影**（快查询的投影必须保留）。
/// 只读入口（CLI/面板）不分配版本号，其查询结果不作废。
#[tokio::test]
async fn route_query_ui_stale_query_discarded_without_overwriting_projection() {
    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let plugin = Arc::new(
        RecordingStubPlugin::new("=", calls.clone())
            .with_delay(std::time::Duration::from_millis(100)),
    );
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    // 慢查询：触发词命中 → 本应进入 test.= 插件面板会话
    let slow_query = Query {
        id: "trace".to_string(),
        raw_query: "= 1+1".to_string(),
        search_term: "= 1+1".to_string(),
        confirm: false,
        is_paste: false,
    };
    let spawned = dispatcher.clone();
    let slow =
        crate::runtime::spawn(async move { spawned.route_query_ui("trace-1", &slow_query).await });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // 快查询：无触发词命中 → 默认搜索投影（搜索形态）
    let fast_query = Query {
        id: "trace".to_string(),
        raw_query: "hello".to_string(),
        search_term: "hello".to_string(),
        confirm: false,
        is_paste: false,
    };
    let fast = dispatcher
        .route_query_ui("trace-2", &fast_query)
        .await
        .expect("新查询应成功");
    assert!(matches!(fast.response, QueryResponse::List { .. }));

    let slow = slow
        .await
        .expect("慢查询任务不应 panic")
        .expect("慢查询应返回路由结果");
    assert!(
        matches!(slow.response, QueryResponse::Empty),
        "慢查询已过期应丢弃结果"
    );
    assert_eq!(
        slow.plugin_id.as_deref(),
        Some("test.="),
        "过期丢弃仍回填插件 id"
    );
    assert_eq!(
        active_plugin_id(&dispatcher),
        None,
        "过期查询不得把会话投影改写为插件归属"
    );
    assert_eq!(
        dispatcher.current_view_str(),
        "search",
        "投影应保留快查询写入的搜索形态"
    );
}

// ==================== 会话投递不变式 ====================

/// 测试用窗口行为配置桩：承载会话层读取的窗口行为字段。
///
/// 仅限本测试模块使用（以桩替代内置配置组件，测试不引用 builtin_plugin 实现）。
struct WindowBehaviorStub {
    /// 组件身份元数据（component_id 必须为 "window-behavior-config"）。
    core: ComponentCore,
    /// 对外暴露的配置值（会话层反序列化为 WindowBehaviorSettings 读取）。
    settings: serde_json::Value,
}

impl WindowBehaviorStub {
    /// 构造常驻结果框开关为 `home_enabled` 的配置桩（唤醒开关取默认）。
    fn new(home_enabled: bool) -> Self {
        Self::with_settings(serde_json::json!({
            "is_show_home_on_empty_query": home_enabled,
            "wake_existing_first": false,
            "launch_new_on_failure": true,
        }))
    }

    /// 构造指定唤醒开关的配置桩（常驻结果框关闭）。
    fn with_wake(wake_existing_first: bool, launch_new_on_failure: bool) -> Self {
        Self::with_settings(serde_json::json!({
            "is_show_home_on_empty_query": false,
            "wake_existing_first": wake_existing_first,
            "launch_new_on_failure": launch_new_on_failure,
        }))
    }

    /// 以完整 settings 构造（component_id 固定为 window-behavior-config）。
    fn with_settings(settings: serde_json::Value) -> Self {
        Self {
            core: ComponentCore::new(
                "window-behavior-config".to_string(),
                "窗口行为配置桩".to_string(),
                String::new(),
                ComponentType::Core,
                0,
            ),
            settings,
        }
    }
}

impl Configurable for WindowBehaviorStub {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    /// 声明被读取的字段（注册时组件默认配置需通过 schema 校验）。
    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::boolean(
                "is_show_home_on_empty_query",
                "常驻结果框",
                "空查询显示常用候选项",
            )
            .build(),
            SchemaBuilder::boolean(
                "wake_existing_first",
                "回车等同 Shift+Enter",
                "默认动作先唤醒已运行实例",
            )
            .build(),
            SchemaBuilder::boolean(
                "launch_new_on_failure",
                "唤醒失败启动新实例",
                "唤醒失败时是否启动新实例",
            )
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        self.settings.clone()
    }
}

/// 注入承载常驻结果框开关的 ConfigManager（未注入时会话层按"开启"处理）。
async fn set_home_setting(dispatcher: &SessionDispatcher, home_enabled: bool) {
    let cm = Arc::new(ConfigManager::new(
        std::env::temp_dir().join("hare-home-setting-test"),
    ));
    cm.register(Arc::new(WindowBehaviorStub::new(home_enabled)))
        .await
        .unwrap();
    dispatcher.set_config_reader(cm);
}

/// 注入承载唤醒开关的 ConfigManager（目录按开关取值区分，避免并行测试互相干扰）。
async fn set_wake_setting(
    dispatcher: &SessionDispatcher,
    wake_existing_first: bool,
    launch_new_on_failure: bool,
) {
    let cm = Arc::new(ConfigManager::new(std::env::temp_dir().join(format!(
        "hare-wake-setting-{wake_existing_first}-{launch_new_on_failure}"
    ))));
    cm.register(Arc::new(WindowBehaviorStub::with_wake(
        wake_existing_first,
        launch_new_on_failure,
    )))
    .await
    .unwrap();
    dispatcher.set_config_reader(cm);
}

/// 记录型执行器桩：App 目标声明默认动作 execute、非默认动作 execute_admin 与唤醒动作。
/// `fail_wake` 为 true 时唤醒动作返回 ActivationFailed（模拟窗口未找到）。
struct RecordingExecutor {
    core: ComponentCore,
    executed: Arc<Mutex<Vec<String>>>,
    fail_wake: bool,
}

impl RecordingExecutor {
    /// 构造记录型执行器；执行过的动作 ID 追加写入 `executed`。
    fn new(executed: Arc<Mutex<Vec<String>>>, fail_wake: bool) -> Self {
        Self {
            core: ComponentCore::new(
                "test-recording-executor".to_string(),
                "记录型执行器".to_string(),
                String::new(),
                ComponentType::ActionExecutor,
                0,
            ),
            executed,
            fail_wake,
        }
    }
}

#[async_trait]
impl Configurable for RecordingExecutor {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }
}

#[async_trait]
impl ActionExecutor for RecordingExecutor {
    fn supported_target_types(&self) -> Vec<TargetType> {
        vec![TargetType::App]
    }

    fn supported_actions(&self) -> Vec<ResultAction> {
        vec![
            ResultAction {
                id: ACTION_EXECUTE.to_string(),
                label: "打开".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: true,
                shortcut_key: String::new(),
                enters_session: false,
                keep_window_open: false,
            },
            ResultAction {
                id: ACTION_ACTIVATE_WINDOW.to_string(),
                label: "唤醒窗口".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: false,
                shortcut_key: "Shift+Enter".to_string(),
                enters_session: false,
                keep_window_open: false,
            },
            ResultAction {
                id: ACTION_EXECUTE_ADMIN.to_string(),
                label: "以管理员身份运行".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: false,
                shortcut_key: "Alt+Enter".to_string(),
                enters_session: false,
                keep_window_open: false,
            },
        ]
    }

    async fn execute(
        &self,
        _ctx: &ExecutionContext,
        action_id: &str,
    ) -> Result<(), ExecutionError> {
        self.executed.lock().push(action_id.to_string());
        if self.fail_wake && action_id == ACTION_ACTIVATE_WINDOW {
            return Err(ExecutionError::ActivationFailed {
                fallback_action: ACTION_EXECUTE.to_string(),
            });
        }
        Ok(())
    }
}

/// 写入单个 App 候选项并返回其 id（id 由 add_candidate 分配）。
fn seed_app_candidate(dispatcher: &SessionDispatcher) -> CandidateId {
    let mut cache = CachedCandidateData::new();
    cache.add_candidate(SearchCandidate {
        id: 0,
        name: "测试应用".to_string(),
        icon: IconRequest::Path(String::new()),
        target: ExecutionTarget::App("test.app".to_string()),
        keywords: Vec::new(),
        bias: 0.0,
        trigger_keywords: Vec::new(),
    });
    let candidate_id = cache.get_candidates()[0].id;
    dispatcher.set_cached_candidates(cache);
    candidate_id
}

/// 开关开启：默认动作被改写成唤醒动作。
#[tokio::test]
async fn wake_existing_first_rewrites_default_action() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let executed = Arc::new(Mutex::new(Vec::new()));
    dispatcher.register_executor(Arc::new(RecordingExecutor::new(executed.clone(), false)));
    let candidate_id = seed_app_candidate(&dispatcher);
    set_wake_setting(&dispatcher, true, true).await;

    dispatcher
        .execute_candidate(candidate_id, 0, ACTION_EXECUTE, "", &[])
        .await
        .expect("开关开启时确认应成功");

    assert_eq!(*executed.lock(), vec![ACTION_ACTIVATE_WINDOW.to_string()]);
}

/// 开关关闭：默认动作保持不变。
#[tokio::test]
async fn wake_existing_first_disabled_keeps_default_action() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let executed = Arc::new(Mutex::new(Vec::new()));
    dispatcher.register_executor(Arc::new(RecordingExecutor::new(executed.clone(), false)));
    let candidate_id = seed_app_candidate(&dispatcher);
    set_wake_setting(&dispatcher, false, true).await;

    dispatcher
        .execute_candidate(candidate_id, 0, ACTION_EXECUTE, "", &[])
        .await
        .expect("开关关闭时确认应成功");

    assert_eq!(*executed.lock(), vec![ACTION_EXECUTE.to_string()]);
}

/// 显式选择非默认动作（Alt+Enter 管理员启动）不被改写。
#[tokio::test]
async fn wake_existing_first_does_not_rewrite_non_default_action() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let executed = Arc::new(Mutex::new(Vec::new()));
    dispatcher.register_executor(Arc::new(RecordingExecutor::new(executed.clone(), false)));
    let candidate_id = seed_app_candidate(&dispatcher);
    set_wake_setting(&dispatcher, true, true).await;

    dispatcher
        .execute_candidate(candidate_id, 0, ACTION_EXECUTE_ADMIN, "", &[])
        .await
        .expect("非默认动作确认应成功");

    assert_eq!(*executed.lock(), vec![ACTION_EXECUTE_ADMIN.to_string()]);
}

/// 唤醒失败且回退关闭：只尝试唤醒，不执行回退动作（与 Shift+Enter 一致）。
#[tokio::test]
async fn wake_failure_without_fallback_does_not_launch() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let executed = Arc::new(Mutex::new(Vec::new()));
    dispatcher.register_executor(Arc::new(RecordingExecutor::new(executed.clone(), true)));
    let candidate_id = seed_app_candidate(&dispatcher);
    set_wake_setting(&dispatcher, true, false).await;

    dispatcher
        .execute_candidate(candidate_id, 0, ACTION_EXECUTE, "", &[])
        .await
        .expect("回退关闭时确认仍应成功");

    assert_eq!(*executed.lock(), vec![ACTION_ACTIVATE_WINDOW.to_string()]);
}

/// 唤醒失败且回退开启：按 launch_new_on_failure 执行默认动作。
#[tokio::test]
async fn wake_failure_with_fallback_launches_default_action() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let executed = Arc::new(Mutex::new(Vec::new()));
    dispatcher.register_executor(Arc::new(RecordingExecutor::new(executed.clone(), true)));
    let candidate_id = seed_app_candidate(&dispatcher);
    set_wake_setting(&dispatcher, true, true).await;

    dispatcher
        .execute_candidate(candidate_id, 0, ACTION_EXECUTE, "", &[])
        .await
        .expect("回退开启时确认应成功");

    assert_eq!(
        *executed.lock(),
        vec![
            ACTION_ACTIVATE_WINDOW.to_string(),
            ACTION_EXECUTE.to_string()
        ]
    );
}

/// 触发词 + 空格分隔内容的插件查询（路由命中 "=" 桩插件）。
fn plugin_query() -> Query {
    Query {
        id: "trace".to_string(),
        raw_query: "= 1+1".to_string(),
        search_term: "= 1+1".to_string(),
        confirm: false,
        is_paste: false,
    }
}

/// 空查询（清空输入 / 退出面板路径发出的查询）。
fn empty_query() -> Query {
    Query {
        id: "trace".to_string(),
        raw_query: String::new(),
        search_term: String::new(),
        confirm: false,
        is_paste: false,
    }
}

/// 捕获会话事件的 emitter 与事件容器（测试共用）。
fn capture_session_events(dispatcher: &SessionDispatcher) -> Arc<Mutex<Vec<SessionStateEvent>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let capture = events.clone();
    dispatcher.set_session_emitter(Arc::new(move |event| capture.lock().push(event)));
    events
}

/// 事件形态词（宿主/插件两种形态统一到 snake_case 词表）。
fn event_view_str(event: &SessionStateEvent) -> &'static str {
    match event {
        SessionStateEvent::Host { view, .. } => view.as_str(),
        SessionStateEvent::Plugin { identity, .. } => identity.view.as_str(),
    }
}

/// 事件的插件归属 id（宿主事件为 None）。
fn event_plugin_id(event: &SessionStateEvent) -> Option<&str> {
    match event {
        SessionStateEvent::Host { .. } => None,
        SessionStateEvent::Plugin { identity, .. } => Some(identity.plugin_id.as_str()),
    }
}

/// 事件的交互契约（宿主事件无此事实，为 None）。
fn event_interaction(event: &SessionStateEvent) -> Option<&PanelInteraction> {
    match event {
        SessionStateEvent::Host { .. } => None,
        SessionStateEvent::Plugin { interaction, .. } => Some(interaction),
    }
}

/// 事件携带的面板渲染载荷（宿主事件与关键词查询投递均为 None）。
fn event_panel_content(event: &SessionStateEvent) -> Option<&PluginPanelContent> {
    match event {
        SessionStateEvent::Host { .. } => None,
        SessionStateEvent::Plugin { panel_content, .. } => panel_content.as_deref(),
    }
}

/// 事件的关键词镜像触发词（宿主事件与非关键词模型为空）。
fn event_trigger_keywords(event: &SessionStateEvent) -> &[String] {
    match event {
        SessionStateEvent::Host { .. } => &[],
        SessionStateEvent::Plugin { identity, .. } => match &identity.input_match {
            Some(InputMatch::Keywords { trigger_keywords }) => trigger_keywords,
            _ => &[],
        },
    }
}

/// 活动会话的插件归属 id（宿主会话为 None）。
fn active_plugin_id(dispatcher: &SessionDispatcher) -> Option<String> {
    match dispatcher.current_session().owner {
        SessionOwner::Plugin(identity) => Some(identity.plugin_id),
        SessionOwner::Host(_) => None,
    }
}

/// 投递不变式：UI 查询每次命中同一插件都必须投递会话投影。
///
/// 前端渲染插件面板所需的归属/交互契约/触发词只随 session-state 下发，而前端可在
/// 不发任何 IPC 的情况下本地退出面板（后端无从观测）→ 后端不得按"投影未变"裁剪投递。
/// 回归：曾按投影变化裁剪，导致同面板重入丢失交互契约（Escape 等按键失效）。
#[tokio::test]
async fn ui_plugin_hit_delivers_session_on_every_hit() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    let events = capture_session_events(&dispatcher);
    let plugin = Arc::new(RecordingStubPlugin::new(
        "=",
        Arc::new(Mutex::new(Vec::new())),
    ));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    dispatcher
        .route_query_ui("trace-1", &plugin_query())
        .await
        .expect("首次命中应成功");
    dispatcher
        .route_query_ui("trace-2", &plugin_query())
        .await
        .expect("再次命中应成功");

    let events = events.lock();
    assert_eq!(events.len(), 2, "每次命中都必须投递会话投影");
    for event in events.iter() {
        assert_eq!(
            event_plugin_id(event),
            Some("test.="),
            "投递须携带会话归属（面板动作回传 pluginId 依赖）"
        );
        let interaction = event_interaction(event).expect("投递须携带交互契约");
        assert!(
            interaction.bindings.iter().any(|b| b.key == "Escape"),
            "投递须携带按键声明（否则面板无法退出）"
        );
        assert!(
            event_trigger_keywords(event).contains(&"=".to_string()),
            "投递须携带触发词（前端退出判定镜像参数）"
        );
    }
    assert_eq!(
        event_generation(&events[0]),
        event_generation(&events[1]),
        "投影未变：重复投递不递增代际"
    );
}

/// 事件代际（两类会话共有字段）。
fn event_generation(event: &SessionStateEvent) -> u64 {
    match event {
        SessionStateEvent::Host { generation, .. } => *generation,
        SessionStateEvent::Plugin { generation, .. } => *generation,
    }
}

/// 变更通知语义：默认搜索查询只在投影变化时推送（载荷随 bridge_query 响应下发）。
/// 与插件命中路径的无条件投递构成有意的不对称，防止有人统一改成"每次必推"。
#[tokio::test]
async fn default_search_query_notifies_only_on_projection_change() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    let events = capture_session_events(&dispatcher);

    let query = Query {
        id: "trace".to_string(),
        raw_query: "hello".to_string(),
        search_term: "hello".to_string(),
        confirm: false,
        is_paste: false,
    };
    for trace in ["trace-1", "trace-2"] {
        dispatcher
            .route_query_ui(trace, &query)
            .await
            .expect("默认搜索应成功");
    }

    assert_eq!(events.lock().len(), 1, "投影未变的搜索查询不重复推送");
}

/// 只读入口（面板/CLI）命中插件不写投影、不投递（结构上无会话副作用）。
#[tokio::test]
async fn readonly_query_entries_do_not_deliver_session() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    let events = capture_session_events(&dispatcher);
    let plugin = Arc::new(RecordingStubPlugin::new(
        "=",
        Arc::new(Mutex::new(Vec::new())),
    ));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    dispatcher
        .route_query_panel("trace-1", &plugin_query(), "test.=")
        .await
        .expect("面板直调应成功");
    dispatcher
        .route_query_cli("trace-2", &plugin_query())
        .await
        .expect("CLI 查询应成功");

    assert!(events.lock().is_empty(), "只读入口不得投递会话事件");
    assert_eq!(
        dispatcher.current_view_str(),
        "none",
        "只读入口不得改写会话投影"
    );
}

/// 空查询 + 关闭常驻结果框 → 结束会话（后端裁决，前端无需显式声明会话结束）。
#[tokio::test]
async fn empty_ui_query_ends_session_when_home_disabled() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    set_home_setting(&dispatcher, false).await;
    let events = capture_session_events(&dispatcher);
    let plugin = Arc::new(RecordingStubPlugin::new(
        "=",
        Arc::new(Mutex::new(Vec::new())),
    ));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    dispatcher
        .route_query_ui("trace-1", &plugin_query())
        .await
        .expect("插件命中应成功");
    assert_eq!(
        dispatcher.current_view_str(),
        "plugin_panel",
        "前置：已进入插件会话"
    );

    let routed = dispatcher
        .route_query_ui("trace-2", &empty_query())
        .await
        .expect("空查询应成功");

    assert!(
        matches!(routed.response, QueryResponse::Empty),
        "空查询应返回空响应"
    );
    assert_eq!(active_plugin_id(&dispatcher), None, "空查询应结束插件会话");
    assert_eq!(
        dispatcher.current_view_str(),
        "none",
        "空查询应复位会话投影"
    );
    assert_eq!(
        events
            .lock()
            .last()
            .map(event_view_str)
            .expect("应推送会话结束投影"),
        "none",
        "会话结束经 session-state 投递（前端据此复位本地状态）"
    );
}

/// `snapshot_current_session_event()` 始终返回权威会话快照事件：
/// 已结束（`HostView::None`）时返回 `Host { view: HostView::None }`（而 `reemit_current_session()` 保持静默），
/// 处于插件会话时返回 `Plugin { .. }`。
#[tokio::test]
async fn snapshot_current_session_event_returns_none_when_ended_and_plugin_when_active() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    let events = capture_session_events(&dispatcher);
    let plugin = Arc::new(RecordingStubPlugin::new(
        "=",
        Arc::new(Mutex::new(Vec::new())),
    ));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    dispatcher.reemit_current_session();
    assert!(events.lock().is_empty(), "初始结束态 reemit 不应发射事件");
    let initial = dispatcher.snapshot_current_session_event();
    assert!(
        matches!(
            initial,
            SessionStateEvent::Host {
                generation: 0,
                view: HostView::None
            }
        ),
        "初始结束态快照应为 HostView::None: {initial:?}"
    );

    dispatcher
        .route_query_ui("trace-1", &plugin_query())
        .await
        .expect("插件命中应成功");
    let active_snapshot = dispatcher.snapshot_current_session_event();
    match &active_snapshot {
        SessionStateEvent::Plugin {
            generation,
            identity,
            interaction,
            panel_content,
        } => {
            assert_eq!(*generation, 1);
            assert_eq!(identity.plugin_id, "test.=");
            assert_eq!(identity.view, PluginView::Panel);
            assert!(
                interaction.bindings.iter().any(|b| b.key == "Escape"),
                "插件快照应解析交互契约"
            );
            assert!(panel_content.is_none());
        }
        other => panic!("插件会话激活时快照应为 Plugin，实际: {other:?}"),
    }

    // 模拟插件注销导致会话结束且广播事件在 Lagged 中被丢弃：
    // reemit_current_session 不发事件，snapshot_current_session_event 返回最新代际的 HostView::None
    dispatcher.unregister_plugin("test.=");
    events.lock().clear();
    dispatcher.reemit_current_session();
    assert!(
        events.lock().is_empty(),
        "会话已结束时 reemit_current_session 不应发射事件"
    );
    let ended_snapshot = dispatcher.snapshot_current_session_event();
    assert!(
        matches!(
            ended_snapshot,
            SessionStateEvent::Host {
                generation: 2,
                view: HostView::None
            }
        ),
        "插件注销结束会话后快照应为 generation=2 的 HostView::None: {ended_snapshot:?}"
    );
}

/// 空查询 + 开启常驻结果框 → 走主页搜索（投影为搜索形态，不结束会话）。
#[tokio::test]
async fn empty_ui_query_loads_home_when_enabled() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    set_home_setting(&dispatcher, true).await;
    let plugin = Arc::new(RecordingStubPlugin::new(
        "=",
        Arc::new(Mutex::new(Vec::new())),
    ));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    dispatcher
        .route_query_ui("trace-1", &plugin_query())
        .await
        .expect("插件命中应成功");

    dispatcher
        .route_query_ui("trace-2", &empty_query())
        .await
        .expect("空查询应成功");

    assert_eq!(
        dispatcher.current_view_str(),
        "search",
        "常驻结果框开启时空查询进入搜索形态（主页）"
    );
    assert_eq!(active_plugin_id(&dispatcher), None);
}

/// 首次刷新经闸门放行后确实写入缓存（世代递增），而不是被合并逻辑跳过。
#[tokio::test]
async fn refresh_candidates_runs_through_gate_on_first_call() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let before = dispatcher.get_candidates_generation();
    assert!(!dispatcher.candidates_ready(), "初始应为未就绪");

    dispatcher.refresh_candidates().await;

    assert_eq!(
        dispatcher.get_candidates_generation(),
        before + 1,
        "首个请求必须真正执行采集并写入缓存"
    );
    assert!(dispatcher.candidates_ready(), "采集完成后应就绪");
}

/// 生命周期测试桩：记录 `on_enabled_changed` / `shutdown` 调用与可选运行态快照。
struct LifecycleStubPlugin {
    metadata: PluginMetadata,
    core: ComponentCore,
    enabled_state: Arc<std::sync::atomic::AtomicBool>,
    enabled_notify: Arc<tokio::sync::Notify>,
    shutdown_called: Arc<std::sync::atomic::AtomicBool>,
    shutdown_delay: Option<Duration>,
    runtime_state_value: Option<serde_json::Value>,
}

impl LifecycleStubPlugin {
    /// 构造指定插件 ID 的生命周期测试桩（默认启用且触发词为 `=`）。
    fn new(
        id: &str,
        enabled_state: Arc<std::sync::atomic::AtomicBool>,
        enabled_notify: Arc<tokio::sync::Notify>,
        shutdown_called: Arc<std::sync::atomic::AtomicBool>,
        runtime_state_value: Option<serde_json::Value>,
    ) -> Self {
        Self {
            metadata: PluginMetadata {
                id: id.to_string(),
                name: format!("lifecycle-{id}"),
                version: "0.1.0".to_string(),
                description: "生命周期测试桩".to_string(),
                author: "test".to_string(),
                trigger_keywords: vec!["=".to_string()],
                trigger_description: None,
                supported_os: Vec::new(),
                priority: 0,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            },
            core: ComponentCore::new(
                id.to_string(),
                "生命周期测试桩".to_string(),
                "生命周期钩子与运行态落盘测试".to_string(),
                ComponentType::Plugin,
                0,
            ),
            enabled_state,
            enabled_notify,
            shutdown_called,
            shutdown_delay: None,
            runtime_state_value,
        }
    }

    /// 配置 `shutdown` 模拟阻塞时长（用于关停超时保护测试）。
    fn with_shutdown_delay(mut self, delay: Duration) -> Self {
        self.shutdown_delay = Some(delay);
        self
    }

    fn metadata_arc(&self) -> Arc<PluginMetadata> {
        Arc::new(self.metadata.clone())
    }
}

#[async_trait]
impl Configurable for LifecycleStubPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }

    fn runtime_state(&self) -> Option<serde_json::Value> {
        self.runtime_state_value.clone()
    }

    async fn on_enabled_changed(&self, enabled: bool) {
        self.enabled_state.store(enabled, Ordering::SeqCst);
        self.enabled_notify.notify_one();
    }

    async fn shutdown(&self) {
        if let Some(delay) = self.shutdown_delay {
            tokio::time::sleep(delay).await;
        }
        self.shutdown_called.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl Plugin for LifecycleStubPlugin {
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

/// 禁用插件会异步通知 `on_enabled_changed`，`shutdown_all_plugins` 会在超时内调用 `shutdown`。
#[tokio::test]
async fn set_plugin_enabled_false_invokes_on_enabled_changed_and_shutdown_all_runs_within_timeout()
{
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let enabled_notified = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let enabled_notify = Arc::new(tokio::sync::Notify::new());
    let shutdown_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let plugin = Arc::new(LifecycleStubPlugin::new(
        "stub.lifecycle",
        enabled_notified.clone(),
        enabled_notify.clone(),
        shutdown_called.clone(),
        None,
    ));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    dispatcher.set_plugin_enabled("stub.lifecycle", false);
    tokio::time::timeout(Duration::from_secs(2), enabled_notify.notified())
        .await
        .expect("on_enabled_changed 应在超时内触发");
    assert!(
        !enabled_notified.load(Ordering::SeqCst),
        "禁用插件应通知 on_enabled_changed(false)"
    );

    dispatcher
        .shutdown_all_plugins(Duration::from_secs(1))
        .await;
    assert!(
        shutdown_called.load(Ordering::SeqCst),
        "shutdown_all_plugins 应触发插件 shutdown"
    );
}

/// 插件 `shutdown` 超时时，`shutdown_all_plugins` 应按时限返回且不影响快速插件完成。
#[tokio::test]
async fn shutdown_all_plugins_returns_promptly_when_plugin_times_out() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let fast_shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let slow_shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fast_plugin = Arc::new(LifecycleStubPlugin::new(
        "stub.fast",
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        Arc::new(tokio::sync::Notify::new()),
        fast_shutdown.clone(),
        None,
    ));
    let slow_plugin = Arc::new(
        LifecycleStubPlugin::new(
            "stub.slow",
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            Arc::new(tokio::sync::Notify::new()),
            slow_shutdown.clone(),
            None,
        )
        .with_shutdown_delay(Duration::from_secs(5)),
    );
    dispatcher.register_plugin(fast_plugin.clone(), fast_plugin.metadata_arc(), true);
    dispatcher.register_plugin(slow_plugin.clone(), slow_plugin.metadata_arc(), true);

    tokio::time::timeout(
        Duration::from_secs(1),
        dispatcher.shutdown_all_plugins(Duration::from_millis(25)),
    )
    .await
    .expect("shutdown_all_plugins 应在超时阈值后及时返回，不被慢插件卡死");
    assert!(
        fast_shutdown.load(Ordering::SeqCst),
        "并发关停时快插件应已完成 shutdown"
    );
    assert!(
        !slow_shutdown.load(Ordering::SeqCst),
        "慢插件应在超时后被中止等待"
    );
}

/// 插件候选确认执行成功后应异步刷新并持久化组件运行态。
#[tokio::test]
async fn route_confirm_plugin_candidate_flushes_runtime_state() {
    let dir = tempfile::tempdir().unwrap();
    let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let enabled_state = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let enabled_notify = Arc::new(tokio::sync::Notify::new());
    let shutdown_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let plugin = Arc::new(LifecycleStubPlugin::new(
        "stub.runtime",
        enabled_state,
        enabled_notify,
        shutdown_called,
        Some(serde_json::json!({"hits": 1})),
    ));
    cm.register(plugin.clone() as Arc<dyn Configurable>)
        .await
        .unwrap();
    dispatcher.set_config_reader(cm.clone());
    let cm_for_flush = cm;
    dispatcher.set_runtime_state_flusher(Arc::new(move || {
        cm_for_flush.flush_runtime_state();
    }));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    let routed = dispatcher
        .route_query_ui("trace-1", &plugin_query())
        .await
        .expect("插件查询应成功");
    assert_eq!(routed.plugin_id.as_deref(), Some("stub.runtime"));

    dispatcher
        .route_confirm(
            "trace-2",
            ConfirmRequest::Candidate {
                candidate_id: 1,
                action_id: ACTION_EXECUTE.to_string(),
                query_text: "= 1+1".to_string(),
                user_args: Vec::new(),
                generation: routed.generation,
                candidate_generation: 0,
            },
        )
        .await
        .expect("插件候选确认应成功");

    let runtime_state_path = dir.path().join("runtime_state.json");
    let content = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&runtime_state_path) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("插件确认后应在超时内落盘 runtime_state.json");

    let parsed: serde_json::Value =
        serde_json::from_str(&content).expect("runtime_state.json 应为合法 JSON");
    assert_eq!(parsed["stub.runtime"]["hits"], serde_json::json!(1));
}

// ==================== Task 5: 零 IPC 路由 / 两阶段锁入 / 动态触发确认 ====================

/// 带调用计数与精判/动作记录的动态第一候选项测试桩。
///
/// 仅限本测试模块使用。
struct SmartTriggerStubPlugin {
    /// 插件级静态元数据（含 `trigger_keywords` 与 `match_rules`）。
    metadata: PluginMetadata,
    /// 组件基础元数据。
    core: ComponentCore,
    /// `match_query` 调用计数（验证零 IPC 短路）。
    match_query_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// `query` 调用记录 `(channel, raw_query, search_term, confirm)`。
    query_calls: Arc<Mutex<Vec<RecordedCall>>>,
    /// `execute_action` 调用记录 `(action_id, payload)`。
    action_calls: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    /// `match_query` 自定义返回值（仅无触发词且无规则的旧式检测器使用）。
    custom_match_verdict: bool,
    /// `match_candidate` 自定义精判结果。
    refine_outcome: CandidateMatchOutcome,
    /// `query` 返回的响应（`Panel` 唤醒路径返回 `CustomPanel`，`Inline` 路径可返回 `List`/`Empty`）。
    query_response: QueryResponse,
    /// 可选 `query` 延迟（验证慢查询被 `QueryRevisionGate` 过期丢弃）。
    query_delay: Option<Duration>,
    /// 为 `true` 时 `execute_action` 返回 `Err(PluginError)`（验证失败确认不写入反馈）。
    fail_execute_action: bool,
}

impl SmartTriggerStubPlugin {
    fn new(id: &str, name: &str, mode: PluginMode) -> Self {
        Self {
            metadata: PluginMetadata {
                id: id.to_string(),
                name: name.to_string(),
                version: "0.1.0".to_string(),
                description: "智能触发测试桩".to_string(),
                author: "test".to_string(),
                trigger_keywords: Vec::new(),
                trigger_description: None,
                supported_os: Vec::new(),
                priority: 10,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode,
                match_rules: Vec::new(),
            },
            core: ComponentCore::new(
                id.to_string(),
                name.to_string(),
                "智能触发测试桩".to_string(),
                ComponentType::Plugin,
                10,
            ),
            match_query_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            query_calls: Arc::new(Mutex::new(Vec::new())),
            action_calls: Arc::new(Mutex::new(Vec::new())),
            custom_match_verdict: false,
            refine_outcome: CandidateMatchOutcome::Unavailable,
            query_response: QueryResponse::Empty,
            query_delay: None,
            fail_execute_action: false,
        }
    }

    fn metadata_arc(&self) -> Arc<PluginMetadata> {
        Arc::new(self.metadata.clone())
    }
}

impl Configurable for SmartTriggerStubPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }
}

#[async_trait]
impl Plugin for SmartTriggerStubPlugin {
    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        if let Some(delay) = self.query_delay {
            tokio::time::sleep(delay).await;
        }
        self.query_calls.lock().push((
            ctx.query_channel,
            query.search_term.clone(),
            query.raw_query.clone(),
            query.confirm,
        ));
        Ok(self.query_response.clone())
    }

    async fn match_query(&self, _raw_query: &str, _keywords: &[String]) -> bool {
        self.match_query_calls.fetch_add(1, Ordering::SeqCst);
        self.custom_match_verdict
    }

    async fn match_candidate(
        &self,
        _ctx: &PluginContext,
        _request: &CandidateMatchRequest,
    ) -> CandidateMatchOutcome {
        self.refine_outcome.clone()
    }

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: serde_json::Value,
    ) -> Result<(), PluginError> {
        self.action_calls
            .lock()
            .push((action_id.to_string(), payload));
        if self.fail_execute_action {
            return Err(PluginError::ActionFailed("模拟动作执行失败".to_string()));
        }
        Ok(())
    }
}

/// Review Focus #1：声明了 `trigger_keywords` 或 `match_rules` 的 Inline 插件走进程内短路，
/// 绝不调用 `match_query`（零 IPC）；仅 `trigger_keywords.is_empty() && match_rules.is_empty()`
/// 的旧式自定义检测器才会调用 `match_query`。
#[tokio::test]
async fn locate_plugin_short_circuits_keyword_plugins_without_rpc() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));

    let mut kw_plugin = SmartTriggerStubPlugin::new("kw.fy", "翻译", PluginMode::Inline);
    kw_plugin.metadata.trigger_keywords = vec!["fy".to_string()];
    let kw_calls = kw_plugin.match_query_calls.clone();
    let kw_plugin = Arc::new(kw_plugin);
    dispatcher.register_plugin(kw_plugin.clone(), kw_plugin.metadata_arc(), true);

    let mut rule_only_plugin =
        SmartTriggerStubPlugin::new("rule.only", "规则插件", PluginMode::Inline);
    rule_only_plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "expr".to_string(),
        label: "计算 {input}".to_string(),
        description: None,
        pattern: r"^\d+\+\d+$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let rule_only_calls = rule_only_plugin.match_query_calls.clone();
    let rule_only_plugin = Arc::new(rule_only_plugin);
    dispatcher.register_plugin(
        rule_only_plugin.clone(),
        rule_only_plugin.metadata_arc(),
        true,
    );

    let mut legacy_custom =
        SmartTriggerStubPlugin::new("legacy.detector", "旧检测器", PluginMode::Inline);
    legacy_custom.custom_match_verdict = false;
    let legacy_calls = legacy_custom.match_query_calls.clone();
    let legacy_plugin = Arc::new(legacy_custom);
    dispatcher.register_plugin(legacy_plugin.clone(), legacy_plugin.metadata_arc(), true);

    // 含空格普通查询："visual studio code" —— 关键词插件零 RPC 返回 None；规则插件也不调用 match_query；
    // 仅旧式检测器被调用 1 次。
    assert!(
        dispatcher
            .locate_plugin("visual studio code")
            .await
            .is_none()
    );
    assert_eq!(
        kw_calls.load(Ordering::SeqCst),
        0,
        "关键词插件不得调用 match_query"
    );
    assert_eq!(
        rule_only_calls.load(Ordering::SeqCst),
        0,
        "声明 match_rules 的插件不得调用 match_query"
    );
    assert_eq!(
        legacy_calls.load(Ordering::SeqCst),
        1,
        "仅无触发词且无规则的旧式插件调用 match_query"
    );

    // 触发词命中："fy hello" —— 进程内直判命中并剥离 "hello"，同样零 match_query 调用
    let hit = dispatcher
        .locate_plugin("fy hello")
        .await
        .expect("fy + 空格应命中关键词插件");
    assert_eq!(hit.plugin_id, "kw.fy");
    assert_eq!(hit.search_term, "hello");
    assert_eq!(
        hit.match_model,
        Some(InputMatch::Keywords {
            trigger_keywords: vec!["fy".to_string()]
        })
    );
    assert_eq!(kw_calls.load(Ordering::SeqCst), 0, "命中路径同样零 RPC");
    assert_eq!(rule_only_calls.load(Ordering::SeqCst), 0);
}

/// Review Focus #5：进入 `Inline` 两阶段 `Locked` 会话后，无空格与空串均直达锁入插件 `query()`；
/// `reset_session(true)` 恢复默认搜索；慢查询在 `reset_session` 后返回因 `QueryRevisionGate` 过期被丢弃。
#[tokio::test]
async fn locked_session_routes_empty_and_no_space_queries_and_resets_cleanly() {
    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    set_home_setting(&dispatcher, false).await;
    let events = capture_session_events(&dispatcher);

    let mut locked_plugin =
        SmartTriggerStubPlugin::new("inline.translator", "翻译", PluginMode::Inline);
    locked_plugin.metadata.trigger_keywords = vec!["fy".to_string()];
    locked_plugin.metadata.match_rules = vec![MatchRule::Over {
        id: "translate".to_string(),
        label: "翻译 {input}".to_string(),
        description: None,
        min_length: 2,
        max_length: 2048,
        exclude: None,
        refine: RefineMode::None,
    }];
    locked_plugin.query_response = QueryResponse::List {
        results: Vec::new(),
    };
    let locked_calls = locked_plugin.query_calls.clone();
    let locked_plugin = Arc::new(locked_plugin);
    dispatcher.register_plugin(locked_plugin.clone(), locked_plugin.metadata_arc(), true);

    // 另一个显式触发词插件：在锁入会话期间不得抢占输入
    let calc_calls = Arc::new(Mutex::new(Vec::new()));
    let calc = Arc::new(RecordingStubPlugin::new("=", calc_calls.clone()));
    dispatcher.register_plugin(calc.clone(), calc.metadata_arc(), true);

    // 1. 先经默认搜索触发动态第一候选并确认进入两阶段 Locked 会话
    let q1 = Query {
        id: "t1".to_string(),
        raw_query: "hello".to_string(),
        search_term: "hello".to_string(),
        confirm: false,
        is_paste: false,
    };
    let r1 = dispatcher.route_query_ui("t1", &q1).await.unwrap();
    let confirmed = dispatcher
        .route_confirm(
            "t2",
            ConfirmRequest::PluginTrigger {
                plugin_id: "inline.translator".to_string(),
                rule_id: "translate".to_string(),
                action_id: "enter_session".to_string(),
                raw_query: "hello".to_string(),
                generation: r1.generation,
            },
        )
        .await
        .expect("进入两阶段锁入应成功");
    assert!(matches!(
        confirmed.outcome,
        ConfirmOutcome::EnteredPluginSession {
            dispatch_initial_query: true,
            ..
        }
    ));
    assert_eq!(locked_calls.lock().len(), 0, "两阶段锁入阶段不阻塞调 query");

    // 2. 锁入后无空格查询 "hello" 与显式前缀 "= 1+1" 均直达锁入插件
    let q_no_space = Query {
        id: "t3".to_string(),
        raw_query: "hello".to_string(),
        search_term: "hello".to_string(),
        confirm: true,
        is_paste: false,
    };
    let r2 = dispatcher.route_query_ui("t3", &q_no_space).await.unwrap();
    assert_eq!(r2.plugin_id.as_deref(), Some("inline.translator"));
    assert_eq!(locked_calls.lock().last().unwrap().1, "hello");

    let q_other_kw = Query {
        id: "t3b".to_string(),
        raw_query: "= 1+1".to_string(),
        search_term: "= 1+1".to_string(),
        confirm: false,
        is_paste: false,
    };
    let r2b = dispatcher.route_query_ui("t3b", &q_other_kw).await.unwrap();
    assert_eq!(r2b.plugin_id.as_deref(), Some("inline.translator"));
    assert!(calc_calls.lock().is_empty(), "锁入期间不得触发其他插件");

    // 3. 锁入后空串查询（即便关闭常驻结果框）不得 reset_session，直达锁入插件
    let r_empty = dispatcher
        .route_query_ui("t4", &empty_query())
        .await
        .unwrap();
    assert_eq!(r_empty.plugin_id.as_deref(), Some("inline.translator"));
    assert_eq!(locked_calls.lock().last().unwrap().1, "");
    assert_eq!(
        active_plugin_id(&dispatcher).as_deref(),
        Some("inline.translator"),
        "空串查询后仍应处于 Locked 会话"
    );

    // 4. 调用 reset_session(true) 恢复默认搜索
    assert!(dispatcher.reset_session(true));
    assert_eq!(active_plugin_id(&dispatcher), None);
    let r_default = dispatcher.route_query_ui("t5", &q_no_space).await.unwrap();
    assert_eq!(r_default.plugin_id, None);
    assert!(matches!(r_default.response, QueryResponse::List { .. }));

    // 5. 模拟慢查询在锁入态发出，期间 reset_session(true) 后返回应被 QueryRevisionGate 丢弃
    let mut slow_plugin = SmartTriggerStubPlugin::new("inline.slow", "慢插件", PluginMode::Inline);
    slow_plugin.metadata.match_rules = vec![MatchRule::Over {
        id: "slow".to_string(),
        label: "慢 {input}".to_string(),
        description: None,
        min_length: 2,
        max_length: 2048,
        exclude: None,
        refine: RefineMode::None,
    }];
    slow_plugin.query_delay = Some(Duration::from_millis(120));
    slow_plugin.query_response = QueryResponse::List {
        results: Vec::new(),
    };
    let slow_plugin = Arc::new(slow_plugin);
    dispatcher.register_plugin(slow_plugin.clone(), slow_plugin.metadata_arc(), true);

    let r_slow_search = dispatcher
        .route_query_ui(
            "t6",
            &Query {
                id: "t6".to_string(),
                raw_query: "world".to_string(),
                search_term: "world".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    dispatcher
        .route_confirm(
            "t7",
            ConfirmRequest::PluginTrigger {
                plugin_id: "inline.slow".to_string(),
                rule_id: "slow".to_string(),
                action_id: "enter_session".to_string(),
                raw_query: "world".to_string(),
                generation: r_slow_search.generation,
            },
        )
        .await
        .unwrap();

    let spawned = dispatcher.clone();
    let slow_fut = crate::runtime::spawn(async move {
        spawned
            .route_query_ui(
                "t8",
                &Query {
                    id: "t8".to_string(),
                    raw_query: "world".to_string(),
                    search_term: "world".to_string(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(dispatcher.reset_session(true));
    let event_count_at_reset = events.lock().len();

    let slow_res = slow_fut.await.unwrap().unwrap();
    assert!(
        matches!(slow_res.response, QueryResponse::Empty),
        "reset 后慢查询响应应被过期门控丢弃"
    );
    assert_eq!(active_plugin_id(&dispatcher), None, "慢查询不得复活面板");
    assert_eq!(dispatcher.current_view_str(), "none");
    assert_eq!(
        events.lock().len(),
        event_count_at_reset,
        "过期丢弃不得再推送插件会话事件"
    );
}

/// 覆盖动态触发确认的三种执行路径：`Direct` 直执行、`Inline` 两阶段锁入、`Panel` 带载唤醒。
#[tokio::test]
async fn plugin_trigger_confirm_direct_and_inline_two_phase_and_panel_wake() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    let events = capture_session_events(&dispatcher);

    // 1. Direct 动作插件
    let mut direct_plugin =
        SmartTriggerStubPlugin::new("calc.direct", "计算器", PluginMode::Inline);
    direct_plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "expr".to_string(),
        label: "计算 {input}".to_string(),
        description: None,
        pattern: r"^1\+2$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::Preview,
    }];
    direct_plugin.refine_outcome = CandidateMatchOutcome::Matched(CandidateMatchPreview {
        title: "= 3".to_string(),
        subtitle: "按回车复制".to_string(),
        icon: None,
        tier_override: None,
        actions: vec![TriggerAction {
            id: "copy_result".to_string(),
            label: "复制结果".to_string(),
            icon: None,
            is_default: true,
            shortcut_key: String::new(),
            behavior: TriggerActionBehavior::Direct { hide_window: false },
        }],
    });
    let direct_actions = direct_plugin.action_calls.clone();
    let direct_plugin = Arc::new(direct_plugin);
    dispatcher.register_plugin(direct_plugin.clone(), direct_plugin.metadata_arc(), true);

    let r1 = dispatcher
        .route_query_ui(
            "td-1",
            &Query {
                id: "td-1".to_string(),
                raw_query: "1+2".to_string(),
                search_term: "1+2".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r1.response else {
        panic!("应返回列表");
    };
    let first = &results[0];
    assert_eq!(first.source_badge.as_deref(), Some("计算器"));
    assert_eq!(
        first.plugin_trigger,
        Some(PluginTriggerRef {
            plugin_id: "calc.direct".to_string(),
            rule_id: "expr".to_string(),
        })
    );
    assert!(!first.actions[0].enters_session);
    assert!(first.actions[0].keep_window_open);

    let c1 = dispatcher
        .route_confirm(
            "td-2",
            ConfirmRequest::PluginTrigger {
                plugin_id: "calc.direct".to_string(),
                rule_id: "expr".to_string(),
                action_id: "copy_result".to_string(),
                raw_query: "1+2".to_string(),
                generation: r1.generation,
            },
        )
        .await
        .unwrap();
    assert_eq!(c1.outcome, ConfirmOutcome::Executed);
    let recorded = direct_actions.lock().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "copy_result");
    assert_eq!(
        recorded[0].1,
        serde_json::json!({
            "rule_id": "expr",
            "raw_query": "1+2",
            "action_id": "copy_result",
        })
    );
    assert!(
        dispatcher
            .feedback_store()
            .affinity_score("calc.direct", "expr")
            > 0.5,
        "Direct 确认应记录正反馈"
    );

    // 2. Inline 两阶段锁入插件
    let mut inline_plugin = SmartTriggerStubPlugin::new("fy.inline", "翻译", PluginMode::Inline);
    inline_plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "en".to_string(),
        label: "翻译 {input}".to_string(),
        description: None,
        pattern: r"^translate_me$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::Preview,
    }];
    inline_plugin.refine_outcome = CandidateMatchOutcome::Matched(CandidateMatchPreview {
        title: "翻译 translate_me".to_string(),
        subtitle: String::new(),
        icon: None,
        tier_override: None,
        actions: vec![TriggerAction {
            id: "enter_session".to_string(),
            label: "进入翻译".to_string(),
            icon: None,
            is_default: true,
            shortcut_key: String::new(),
            behavior: TriggerActionBehavior::EnterSession {
                initial_query: Some("pure_text".to_string()),
                auto_confirm: true,
            },
        }],
    });
    let inline_queries = inline_plugin.query_calls.clone();
    let inline_plugin = Arc::new(inline_plugin);
    dispatcher.register_plugin(inline_plugin.clone(), inline_plugin.metadata_arc(), true);

    let r2 = dispatcher
        .route_query_ui(
            "ti-1",
            &Query {
                id: "ti-1".to_string(),
                raw_query: "translate_me".to_string(),
                search_term: "translate_me".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r2.response else {
        panic!("应返回列表");
    };
    assert!(results[0].actions[0].enters_session);
    assert!(!results[0].actions[0].keep_window_open);

    let c2 = dispatcher
        .route_confirm(
            "ti-2",
            ConfirmRequest::PluginTrigger {
                plugin_id: "fy.inline".to_string(),
                rule_id: "en".to_string(),
                action_id: "enter_session".to_string(),
                raw_query: "translate_me".to_string(),
                generation: r2.generation,
            },
        )
        .await
        .unwrap();
    assert!(
        inline_queries.lock().is_empty(),
        "Inline EnterSession 不得等待调用 plugin.query"
    );
    assert_eq!(
        c2.outcome,
        ConfirmOutcome::EnteredPluginSession {
            plugin_id: "fy.inline".to_string(),
            plugin_name: "翻译".to_string(),
            dispatch_initial_query: true,
            initial_input: "pure_text".to_string(),
            auto_confirm: true,
            panel_type: "fy.inline".to_string(),
            interaction: Box::new(PanelInteraction::default()),
            input_match: Some(InputMatch::Locked {
                plugin_name: "翻译".to_string()
            }),
            initial_panel_data: None,
            refresh_on_hotkey_change: false,
        }
    );
    assert_eq!(
        dispatcher.current_session().owner,
        SessionOwner::Plugin(PluginIdentity {
            plugin_id: "fy.inline".to_string(),
            view: PluginView::Panel,
            input_match: Some(InputMatch::Locked {
                plugin_name: "翻译".to_string()
            }),
        })
    );
    assert!(event_panel_content(events.lock().last().unwrap()).is_none());

    // 复位回默认搜索以测试 Panel 唤醒
    dispatcher.reset_session(true);

    // 3. Panel 插件带载唤醒
    let mut panel_plugin = SmartTriggerStubPlugin::new("panel.note", "便签", PluginMode::Panel);
    panel_plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "note".to_string(),
        label: "记录 {input}".to_string(),
        description: None,
        pattern: r"^note_me$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::Preview,
    }];
    panel_plugin.refine_outcome = CandidateMatchOutcome::Matched(CandidateMatchPreview {
        title: "记录 note_me".to_string(),
        subtitle: String::new(),
        icon: None,
        tier_override: None,
        actions: vec![TriggerAction {
            id: "open_note".to_string(),
            label: "打开便签".to_string(),
            icon: None,
            is_default: true,
            shortcut_key: String::new(),
            behavior: TriggerActionBehavior::EnterSession {
                initial_query: Some("note_seed".to_string()),
                auto_confirm: true,
            },
        }],
    });
    panel_plugin.query_response = QueryResponse::CustomPanel {
        panel_type: "note-panel".to_string(),
        data: serde_json::json!({ "ok": true }),
        actions: Vec::new(),
        keep_search_bar: false,
    };
    let panel_queries = panel_plugin.query_calls.clone();
    let panel_plugin = Arc::new(panel_plugin);
    dispatcher.register_plugin(panel_plugin.clone(), panel_plugin.metadata_arc(), true);

    let r3 = dispatcher
        .route_query_ui(
            "tp-1",
            &Query {
                id: "tp-1".to_string(),
                raw_query: "note_me".to_string(),
                search_term: "note_me".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let c3 = dispatcher
        .route_confirm(
            "tp-2",
            ConfirmRequest::PluginTrigger {
                plugin_id: "panel.note".to_string(),
                rule_id: "note".to_string(),
                action_id: "open_note".to_string(),
                raw_query: "note_me".to_string(),
                generation: r3.generation,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        c3.outcome,
        ConfirmOutcome::EnteredPluginSession {
            plugin_id: "panel.note".to_string(),
            plugin_name: "便签".to_string(),
            dispatch_initial_query: false,
            initial_input: "note_seed".to_string(),
            auto_confirm: true,
            panel_type: "note-panel".to_string(),
            interaction: Box::new(PanelInteraction::default()),
            input_match: None,
            initial_panel_data: None,
            refresh_on_hotkey_change: false,
        }
    );
    let pq = panel_queries.lock().clone();
    assert_eq!(pq.len(), 1);
    assert_eq!(pq[0].1, "note_seed");
    assert_eq!(pq[0].2, "note_seed");
    assert!(pq[0].3, "auto_confirm=true 应透传为 confirm=true");
    assert_eq!(dispatcher.current_view_str(), "plugin_immersive");
    assert!(
        event_panel_content(events.lock().last().unwrap()).is_some(),
        "Panel 唤醒事件应携带 panelContent"
    );
}

/// Review Focus #2：动态触发项刷新或 `raw_query` / `generation` 失配时 `route_confirm` 返回
/// `Err(InvalidState)` 且不执行任何动作。
#[tokio::test]
async fn plugin_trigger_confirm_rejects_stale_query_or_generation() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));

    let mut plugin = SmartTriggerStubPlugin::new("stale.test", "测试", PluginMode::Inline);
    plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "r1".to_string(),
        label: "命中 {input}".to_string(),
        description: None,
        pattern: r"^alpha$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::Preview,
    }];
    plugin.refine_outcome = CandidateMatchOutcome::Matched(CandidateMatchPreview {
        title: "alpha".to_string(),
        subtitle: String::new(),
        icon: None,
        tier_override: None,
        actions: vec![TriggerAction {
            id: "act".to_string(),
            label: "执行".to_string(),
            icon: None,
            is_default: true,
            shortcut_key: String::new(),
            behavior: TriggerActionBehavior::Direct { hide_window: true },
        }],
    });
    let action_calls = plugin.action_calls.clone();
    let plugin = Arc::new(plugin);
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    let r1 = dispatcher
        .route_query_ui(
            "ts-1",
            &Query {
                id: "ts-1".to_string(),
                raw_query: "alpha".to_string(),
                search_term: "alpha".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();

    // 1. generation 失配
    let err_gen = dispatcher
        .route_confirm(
            "ts-2",
            ConfirmRequest::PluginTrigger {
                plugin_id: "stale.test".to_string(),
                rule_id: "r1".to_string(),
                action_id: "act".to_string(),
                raw_query: "alpha".to_string(),
                generation: r1.generation + 99,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err_gen, SessionDispatcherError::InvalidState(_)));

    // 2. raw_query 失配
    let err_raw = dispatcher
        .route_confirm(
            "ts-3",
            ConfirmRequest::PluginTrigger {
                plugin_id: "stale.test".to_string(),
                rule_id: "r1".to_string(),
                action_id: "act".to_string(),
                raw_query: "beta".to_string(),
                generation: r1.generation,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err_raw, SessionDispatcherError::InvalidState(_)));

    // 3. 未知 action_id
    let err_act = dispatcher
        .route_confirm(
            "ts-4",
            ConfirmRequest::PluginTrigger {
                plugin_id: "stale.test".to_string(),
                rule_id: "r1".to_string(),
                action_id: "missing_act".to_string(),
                raw_query: "alpha".to_string(),
                generation: r1.generation,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err_act, SessionDispatcherError::InvalidState(_)));

    // 4. 新 UI 查询刷新后旧动态触发项应失效
    let r2 = dispatcher
        .route_query_ui(
            "ts-5",
            &Query {
                id: "ts-5".to_string(),
                raw_query: "other".to_string(),
                search_term: "other".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let err_refreshed = dispatcher
        .route_confirm(
            "ts-6",
            ConfirmRequest::PluginTrigger {
                plugin_id: "stale.test".to_string(),
                rule_id: "r1".to_string(),
                action_id: "act".to_string(),
                raw_query: "alpha".to_string(),
                generation: r2.generation,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_refreshed,
        SessionDispatcherError::InvalidState(_)
    ));
    assert!(action_calls.lock().is_empty(), "过期或失配确认不得执行动作");
}

/// 首位为动态插件 P、用户确认下方普通候选后，记录跳过负反馈，下次同查询 P 降位至 AfterStrong。
#[tokio::test]
async fn skipping_top_dynamic_trigger_records_negative_feedback_and_demotes_next_query() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    let executed = Arc::new(Mutex::new(Vec::new()));
    dispatcher.register_executor(Arc::new(RecordingExecutor::new(executed.clone(), false)));

    // 静态候选："calc"（精确关键词匹配 -> Strong）
    let mut cache = CachedCandidateData::new();
    cache.add_candidate(SearchCandidate {
        id: 0,
        name: "Calc App".to_string(),
        icon: IconRequest::Path(String::new()),
        target: ExecutionTarget::App("calc.exe".to_string()),
        keywords: vec!["calc".to_string()],
        bias: 0.0,
        trigger_keywords: Vec::new(),
    });
    let static_id = cache.get_candidates()[0].id;
    dispatcher.set_cached_candidates(cache);

    // Strict 动态触发插件
    let mut plugin = SmartTriggerStubPlugin::new("dyn.calc", "动态计算", PluginMode::Inline);
    plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "r_calc".to_string(),
        label: "计算 {input}".to_string(),
        description: None,
        pattern: r"^calc$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let plugin = Arc::new(plugin);
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    // 1. 首次查询：Strict 在 Strong 下位于首位
    let r1 = dispatcher
        .route_query_ui(
            "skip-1",
            &Query {
                id: "skip-1".to_string(),
                raw_query: "calc".to_string(),
                search_term: "calc".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r1.response else {
        panic!("应返回列表");
    };
    assert_eq!(results.len(), 2);
    assert_eq!(
        results[0]
            .plugin_trigger
            .as_ref()
            .map(|t| t.plugin_id.as_str()),
        Some("dyn.calc")
    );
    assert_eq!(results[1].id, static_id);

    // 2. 用户跳过动态首位，确认普通候选
    dispatcher
        .route_confirm(
            "skip-2",
            ConfirmRequest::Candidate {
                candidate_id: static_id,
                action_id: ACTION_EXECUTE.to_string(),
                query_text: "calc".to_string(),
                user_args: Vec::new(),
                generation: r1.generation,
                candidate_generation: 0,
            },
        )
        .await
        .unwrap();

    // 3. 再次同一查询：静态首位、动态插件降位至 AfterStrong
    let r2 = dispatcher
        .route_query_ui(
            "skip-3",
            &Query {
                id: "skip-3".to_string(),
                raw_query: "calc".to_string(),
                search_term: "calc".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r2.response else {
        panic!("应返回列表");
    };
    assert_eq!(results[0].id, static_id, "跳过后普通强命中候选应升至首位");
    assert_eq!(
        results[1]
            .plugin_trigger
            .as_ref()
            .map(|t| t.plugin_id.as_str()),
        Some("dyn.calc"),
        "动态插件应降位至 AfterStrong"
    );
}

/// 关闭插件智能触发开关后不再出现第一候选，但显式 `= 1+1` 仍独占接管。
#[tokio::test]
async fn smart_trigger_toggle_disables_first_candidate_but_keeps_short_keyword() {
    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));

    let mut plugin = SmartTriggerStubPlugin::new("calc.toggle", "计算器", PluginMode::Inline);
    plugin.metadata.trigger_keywords = vec!["=".to_string()];
    plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "expr".to_string(),
        label: "计算 {input}".to_string(),
        description: None,
        pattern: r"^1\+1$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let query_calls = plugin.query_calls.clone();
    let plugin = Arc::new(plugin);
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    // 开启态：输入 "1+1" 出现动态第一候选
    let r1 = dispatcher
        .route_query_ui(
            "tg-1",
            &Query {
                id: "tg-1".to_string(),
                raw_query: "1+1".to_string(),
                search_term: "1+1".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r1.response else {
        panic!("应返回列表");
    };
    assert!(results.iter().any(|item| item.plugin_trigger.is_some()));

    // 关闭该插件的智能触发开关
    dispatcher.set_smart_trigger_enabled("calc.toggle", false);
    assert!(!dispatcher.is_smart_trigger_enabled("calc.toggle"));

    let r2 = dispatcher
        .route_query_ui(
            "tg-2",
            &Query {
                id: "tg-2".to_string(),
                raw_query: "1+1".to_string(),
                search_term: "1+1".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r2.response else {
        panic!("应返回列表");
    };
    assert!(
        results.iter().all(|item| item.plugin_trigger.is_none()),
        "关闭智能触发后不得生成第一候选"
    );

    // 显式 `= 1+1` 仍独占接管
    let r3 = dispatcher
        .route_query_ui(
            "tg-3",
            &Query {
                id: "tg-3".to_string(),
                raw_query: "= 1+1".to_string(),
                search_term: "= 1+1".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r3.plugin_id.as_deref(), Some("calc.toggle"));
    assert_eq!(query_calls.lock().last().unwrap().1, "1+1");

    /// 通过 SMART_TRIGGER_CONFIG_ID 配置变更事件重新恢复智能触发
    ///
    /// 仅限本测试函数内使用，用于验证 `handle_config_event` 读取 `smart-trigger-config`。
    struct SmartTriggerStub {
        /// 组件身份元数据（`component_id == SMART_TRIGGER_CONFIG_ID`）。
        core: ComponentCore,
        /// 受测试锁保护的模拟配置载荷。
        settings: RwLock<serde_json::Value>,
    }
    #[async_trait]
    impl Configurable for SmartTriggerStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            vec![
                SchemaBuilder::array("disabled_plugins", "禁用", "禁用列表")
                    .primitive_item(PrimitiveType::Text)
                    .default(serde_json::json!([]))
                    .build(),
            ]
        }
        fn get_settings(&self) -> serde_json::Value {
            self.settings.read().clone()
        }
        async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
            *self.settings.write() = settings;
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
    cm.register(Arc::new(SmartTriggerStub {
        core: ComponentCore::new(
            SMART_TRIGGER_CONFIG_ID.to_string(),
            "智能触发".to_string(),
            String::new(),
            ComponentType::Core,
            0,
        ),
        settings: RwLock::new(serde_json::json!({ "disabled_plugins": [] })),
    }))
    .await
    .unwrap();
    dispatcher.set_config_reader(cm.clone());
    // 先经配置中心再恢复：确认 handle_config_event(SMART_TRIGGER_CONFIG_ID) 双向同步
    cm.apply_settings(
        SMART_TRIGGER_CONFIG_ID,
        serde_json::json!({ "disabled_plugins": ["calc.toggle"] }),
    )
    .await
    .unwrap();
    dispatcher
        .handle_config_event(&ConfigEvent::SettingsChanged {
            component_type: ComponentType::Core,
            component_id: SMART_TRIGGER_CONFIG_ID.to_string(),
        })
        .await;
    assert!(!dispatcher.is_smart_trigger_enabled("calc.toggle"));

    cm.apply_settings(
        SMART_TRIGGER_CONFIG_ID,
        serde_json::json!({ "disabled_plugins": [] }),
    )
    .await
    .unwrap();
    dispatcher
        .handle_config_event(&ConfigEvent::SettingsChanged {
            component_type: ComponentType::Core,
            component_id: SMART_TRIGGER_CONFIG_ID.to_string(),
        })
        .await;
    assert!(
        dispatcher.is_smart_trigger_enabled("calc.toggle"),
        "配置变更事件应同步恢复智能触发开关"
    );
}

/// CLI 只读通道隔离：可观测到动态触发第一候选项，但不写会话投影、动态触发缓存或反馈存储。
#[tokio::test]
async fn cli_query_sees_dynamic_trigger_without_writing_session_or_feedback() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    dispatcher.refresh_candidates().await;
    let events = capture_session_events(&dispatcher);

    let mut plugin = SmartTriggerStubPlugin::new("cli.dyn", "计算器", PluginMode::Inline);
    plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "expr".to_string(),
        label: "计算 {input}".to_string(),
        description: None,
        pattern: r"^2\+3$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let plugin = Arc::new(plugin);
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    let routed = dispatcher
        .route_query_cli(
            "cli-1",
            &Query {
                id: "cli-1".to_string(),
                raw_query: "2+3".to_string(),
                search_term: "2+3".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = routed.response else {
        panic!("CLI 查询应返回包含动态候选的列表");
    };
    assert_eq!(
        results[0]
            .plugin_trigger
            .as_ref()
            .map(|t| t.plugin_id.as_str()),
        Some("cli.dyn")
    );
    assert!(events.lock().is_empty(), "CLI 不得推送会话事件");
    assert_eq!(dispatcher.current_view_str(), "none", "CLI 不得写会话状态");
    assert_eq!(dispatcher.current_generation(), 0);
    let snap = dispatcher.feedback_store().snapshot();
    assert!(snap.rule_affinity.is_empty());
    assert!(snap.query_overrides.is_empty());
    assert!(
        dispatcher.active_dynamic_triggers.read().entries.is_empty(),
        "CLI 不得写入 UI 动态触发路由表"
    );
}

/// 独立面板唤醒（`wake_plugin` 与 `Panel` `EnterSession`）进入 `PluginView::Immersive` 时
/// 不得写入 `InputMatch::Locked`，且不得劫持后续 `route_query_ui`（保持默认搜索语义）。
#[tokio::test]
async fn panel_wake_does_not_hijack_route_query_ui_as_locked_session() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));

    // 1. 无触发词的 Panel 插件经热键唤醒：input_match 为 None，不劫持 route_query_ui
    let mut panel_no_kw = SmartTriggerStubPlugin::new("panel.plain", "普通面板", PluginMode::Panel);
    panel_no_kw.query_response = QueryResponse::CustomPanel {
        panel_type: "plain-panel".to_string(),
        data: serde_json::json!({}),
        actions: Vec::new(),
        keep_search_bar: false,
    };
    let panel_no_kw_calls = panel_no_kw.query_calls.clone();
    let panel_no_kw = Arc::new(panel_no_kw);
    dispatcher.register_plugin(panel_no_kw.clone(), panel_no_kw.metadata_arc(), true);

    dispatcher
        .wake_plugin("panel.plain")
        .await
        .expect("热键唤醒应成功");
    assert_eq!(
        dispatcher.current_session().owner,
        SessionOwner::Plugin(PluginIdentity {
            plugin_id: "panel.plain".to_string(),
            view: PluginView::Immersive,
            input_match: None,
        })
    );
    assert!(
        !dispatcher.is_locked_session(),
        "沉浸式面板不得被视为行内锁入会话"
    );

    let ui_after_wake = dispatcher
        .route_query_ui(
            "pw-1",
            &Query {
                id: "pw-1".to_string(),
                raw_query: "hello".to_string(),
                search_term: "hello".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        ui_after_wake.plugin_id, None,
        "热键唤醒后的沉浸式面板不得劫持 route_query_ui"
    );
    assert_eq!(
        panel_no_kw_calls.lock().len(),
        1,
        "route_query_ui 不得误投递给沉浸式面板"
    );

    // 2. 带 trigger_keywords 的 Panel 插件经动态触发 EnterSession 唤醒：
    // input_match 保留 Keywords，且同样不劫持 route_query_ui
    let mut panel_with_kw = SmartTriggerStubPlugin::new("panel.ev", "文件搜索", PluginMode::Panel);
    panel_with_kw.metadata.trigger_keywords = vec!["ev".to_string()];
    panel_with_kw.metadata.match_rules = vec![MatchRule::Regex {
        id: "r_ev".to_string(),
        label: "搜索 {input}".to_string(),
        description: None,
        pattern: r"^findme$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    panel_with_kw.query_response = QueryResponse::CustomPanel {
        panel_type: "ev-panel".to_string(),
        data: serde_json::json!({}),
        actions: Vec::new(),
        keep_search_bar: false,
    };
    let panel_with_kw_calls = panel_with_kw.query_calls.clone();
    let panel_with_kw = Arc::new(panel_with_kw);
    dispatcher.register_plugin(panel_with_kw.clone(), panel_with_kw.metadata_arc(), true);

    let r_search = dispatcher
        .route_query_ui(
            "pw-2",
            &Query {
                id: "pw-2".to_string(),
                raw_query: "findme".to_string(),
                search_term: "findme".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    dispatcher
        .route_confirm(
            "pw-3",
            ConfirmRequest::PluginTrigger {
                plugin_id: "panel.ev".to_string(),
                rule_id: "r_ev".to_string(),
                action_id: "enter_session".to_string(),
                raw_query: "findme".to_string(),
                generation: r_search.generation,
            },
        )
        .await
        .expect("Panel EnterSession 应成功");
    assert_eq!(
        dispatcher.current_session().owner,
        SessionOwner::Plugin(PluginIdentity {
            plugin_id: "panel.ev".to_string(),
            view: PluginView::Immersive,
            input_match: Some(InputMatch::Keywords {
                trigger_keywords: vec!["ev".to_string()],
            }),
        })
    );
    assert!(!dispatcher.is_locked_session());

    let ui_after_panel_enter = dispatcher
        .route_query_ui(
            "pw-4",
            &Query {
                id: "pw-4".to_string(),
                raw_query: "other".to_string(),
                search_term: "other".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(ui_after_panel_enter.plugin_id, None);
    assert_eq!(panel_with_kw_calls.lock().len(), 1);
}

/// 慢速 `Panel` 插件在 `EnterSession` 唤醒期间被更新的 `route_query_ui` 取代时：
/// `route_confirm` 应返回 `Err(InvalidState)`，不得清空新查询的动态触发缓存，也不得记录正反馈。
#[tokio::test]
async fn stale_panel_trigger_confirm_returns_invalid_state_without_clearing_newer_triggers_or_recording_feedback()
 {
    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));

    let mut slow_panel = SmartTriggerStubPlugin::new("panel.slow", "慢面板", PluginMode::Panel);
    slow_panel.metadata.match_rules = vec![MatchRule::Regex {
        id: "r_note".to_string(),
        label: "打开 {input}".to_string(),
        description: None,
        pattern: r"^note_a$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    slow_panel.query_delay = Some(Duration::from_millis(120));
    slow_panel.query_response = QueryResponse::CustomPanel {
        panel_type: "slow-panel".to_string(),
        data: serde_json::json!({}),
        actions: Vec::new(),
        keep_search_bar: false,
    };
    let slow_panel = Arc::new(slow_panel);
    dispatcher.register_plugin(slow_panel.clone(), slow_panel.metadata_arc(), true);

    let mut newer_plugin = SmartTriggerStubPlugin::new("dyn.newer", "新动态", PluginMode::Inline);
    newer_plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "r_calc".to_string(),
        label: "计算 {input}".to_string(),
        description: None,
        pattern: r"^calc_b$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let newer_plugin = Arc::new(newer_plugin);
    dispatcher.register_plugin(newer_plugin.clone(), newer_plugin.metadata_arc(), true);

    let r1 = dispatcher
        .route_query_ui(
            "sp-1",
            &Query {
                id: "sp-1".to_string(),
                raw_query: "note_a".to_string(),
                search_term: "note_a".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();

    let confirm_dispatcher = dispatcher.clone();
    let confirm_fut = crate::runtime::spawn(async move {
        confirm_dispatcher
            .route_confirm(
                "sp-2",
                ConfirmRequest::PluginTrigger {
                    plugin_id: "panel.slow".to_string(),
                    rule_id: "r_note".to_string(),
                    action_id: "enter_session".to_string(),
                    raw_query: "note_a".to_string(),
                    generation: r1.generation,
                },
            )
            .await
    });

    // 在慢面板 query 执行期间发起新的默认搜索查询，使唤醒 gate 过期并刷新动态触发缓存
    tokio::time::sleep(Duration::from_millis(25)).await;
    dispatcher
        .route_query_ui(
            "sp-3",
            &Query {
                id: "sp-3".to_string(),
                raw_query: "calc_b".to_string(),
                search_term: "calc_b".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();

    let err = confirm_fut
        .await
        .unwrap()
        .expect_err("被取代的 Panel EnterSession 必须返回 InvalidState");
    assert!(matches!(err, SessionDispatcherError::InvalidState(_)));
    assert_eq!(dispatcher.current_view_str(), "search");
    assert_eq!(active_plugin_id(&dispatcher), None);
    {
        let table = dispatcher.active_dynamic_triggers.read();
        assert_eq!(
            table.raw_query, "calc_b",
            "过期唤醒不得清空更新查询的动态触发路由表"
        );
        assert!(
            table
                .entries
                .contains_key(&("dyn.newer".to_string(), "r_calc".to_string()))
        );
    }
    assert!(
        dispatcher
            .feedback_store()
            .snapshot()
            .rule_affinity
            .is_empty(),
        "被取代的 Panel EnterSession 不得写入正反馈"
    );
}

/// 失败或过期的动态触发确认不得记录正反馈，且 `Inline` 锁入在 `capture_parameter_snapshot`
/// 期间若遇到同代际连续默认搜索（`raw_query` 变更）必须拒绝提交且保留新查询的动态触发缓存。
#[tokio::test]
async fn failed_or_stale_plugin_trigger_confirm_does_not_record_feedback() {
    use hare_plugin_api::services::parameter::provider::{ProviderError, SystemParameterProvider};

    /// 阻塞式剪贴板提供器：供确定性验证 `capture_parameter_snapshot` 跨 await 期间的竞态。
    struct BlockingClipboardProvider {
        /// 进入 `get_value` 后通知测试协程。
        entered: Arc<tokio::sync::Notify>,
        /// 等待测试协程放行后再返回。
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl SystemParameterProvider for BlockingClipboardProvider {
        async fn get_value(&self) -> Result<String, ProviderError> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(String::new())
        }
    }

    // 子场景 A：Direct 动作执行失败 → 返回 PluginError，不记录正反馈
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));

    let mut failing_direct =
        SmartTriggerStubPlugin::new("direct.fail", "失败动作", PluginMode::Inline);
    failing_direct.fail_execute_action = true;
    failing_direct.metadata.match_rules = vec![MatchRule::Regex {
        id: "r_fail".to_string(),
        label: "执行 {input}".to_string(),
        description: None,
        pattern: r"^boom$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::Preview,
    }];
    failing_direct.refine_outcome = CandidateMatchOutcome::Matched(CandidateMatchPreview {
        title: "boom".to_string(),
        subtitle: String::new(),
        icon: None,
        tier_override: None,
        actions: vec![TriggerAction {
            id: "run_fail".to_string(),
            label: "执行".to_string(),
            icon: None,
            is_default: true,
            shortcut_key: String::new(),
            behavior: TriggerActionBehavior::Direct { hide_window: true },
        }],
    });
    let failing_direct = Arc::new(failing_direct);
    dispatcher.register_plugin(failing_direct.clone(), failing_direct.metadata_arc(), true);

    let r_direct = dispatcher
        .route_query_ui(
            "ff-1",
            &Query {
                id: "ff-1".to_string(),
                raw_query: "boom".to_string(),
                search_term: "boom".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let err_direct = dispatcher
        .route_confirm(
            "ff-2",
            ConfirmRequest::PluginTrigger {
                plugin_id: "direct.fail".to_string(),
                rule_id: "r_fail".to_string(),
                action_id: "run_fail".to_string(),
                raw_query: "boom".to_string(),
                generation: r_direct.generation,
            },
        )
        .await
        .expect_err("Direct 动作失败应返回 PluginError");
    assert!(matches!(err_direct, SessionDispatcherError::PluginError(_)));
    assert!(
        dispatcher
            .feedback_store()
            .snapshot()
            .rule_affinity
            .is_empty(),
        "Direct 执行失败不得写入正反馈"
    );

    // 子场景 B：Inline EnterSession 在 capture_parameter_snapshot 期间被同代际连续默认搜索取代
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut platform = mock_platform_services();
    platform.theme_provider = Arc::new(StubThemeProvider);
    platform.clipboard_provider = Arc::new(BlockingClipboardProvider {
        entered: entered.clone(),
        release: release.clone(),
    });
    let blocking_api = Arc::new(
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
            .expect("构建阻塞测试 HostApi 失败"),
    );

    let dispatcher2 = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher2.set_host_api(blocking_api);
    dispatcher2.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));

    let mut inline_a = SmartTriggerStubPlugin::new("inline.a", "插件A", PluginMode::Inline);
    inline_a.metadata.match_rules = vec![MatchRule::Regex {
        id: "r_a".to_string(),
        label: "处理 {input}".to_string(),
        description: None,
        pattern: r"^first_q$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let inline_a = Arc::new(inline_a);
    dispatcher2.register_plugin(inline_a.clone(), inline_a.metadata_arc(), true);

    let mut inline_b = SmartTriggerStubPlugin::new("inline.b", "插件B", PluginMode::Inline);
    inline_b.metadata.match_rules = vec![MatchRule::Regex {
        id: "r_b".to_string(),
        label: "处理 {input}".to_string(),
        description: None,
        pattern: r"^second_q$".to_string(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let inline_b = Arc::new(inline_b);
    dispatcher2.register_plugin(inline_b.clone(), inline_b.metadata_arc(), true);

    let r_first = dispatcher2
        .route_query_ui(
            "ff-3",
            &Query {
                id: "ff-3".to_string(),
                raw_query: "first_q".to_string(),
                search_term: "first_q".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();

    let d2_clone = dispatcher2.clone();
    let confirm_task = crate::runtime::spawn(async move {
        d2_clone
            .route_confirm(
                "ff-4",
                ConfirmRequest::PluginTrigger {
                    plugin_id: "inline.a".to_string(),
                    rule_id: "r_a".to_string(),
                    action_id: "enter_session".to_string(),
                    raw_query: "first_q".to_string(),
                    generation: r_first.generation,
                },
            )
            .await
    });

    // 等待确认链路进入 capture_parameter_snapshot()
    entered.notified().await;
    // 连续发起同代际默认搜索查询 "second_q"（Host(Search) -> Host(Search)，generation 不变！）
    let r_second = dispatcher2
        .route_query_ui(
            "ff-5",
            &Query {
                id: "ff-5".to_string(),
                raw_query: "second_q".to_string(),
                search_term: "second_q".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        r_second.generation, r_first.generation,
        "前置验证：连续默认搜索保持相同 session generation"
    );
    // 放行 capture_parameter_snapshot()
    release.notify_one();

    let err_inline = confirm_task
        .await
        .unwrap()
        .expect_err("同代际连续查询变更 raw_query 后，过期 Inline 锁入必须返回 InvalidState");
    assert!(matches!(
        err_inline,
        SessionDispatcherError::InvalidState(_)
    ));
    assert_eq!(dispatcher2.current_view_str(), "search");
    assert_eq!(active_plugin_id(&dispatcher2), None);
    {
        let table = dispatcher2.active_dynamic_triggers.read();
        assert_eq!(
            table.raw_query, "second_q",
            "过期 Inline 锁入失败不得清空新查询的动态触发路由表"
        );
        assert!(
            table
                .entries
                .contains_key(&("inline.b".to_string(), "r_b".to_string()))
        );
    }
    assert!(
        dispatcher2
            .feedback_store()
            .snapshot()
            .rule_affinity
            .is_empty(),
        "过期 Inline 锁入失败不得写入正反馈"
    );
}

#[tokio::test]
async fn evaluate_query_overrides_builtin_action_hotkeys_and_isolates_third_party() {
    /// 测试用快捷键配置桩：仅提供 `hotkey-config` 设置值供出口投影读取。
    struct HotkeyConfigStub {
        /// 组件身份元数据（`component_id` 固定为 `HOTKEY_CONFIG_ID`）。
        core: ComponentCore,
        /// 受测试注入的 JSON 配置载荷。
        settings: serde_json::Value,
    }

    impl Configurable for HotkeyConfigStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            vec![
                SchemaBuilder::hotkey("open_folder_key", "打开文件夹", "")
                    .default("Ctrl+Enter")
                    .build(),
                SchemaBuilder::hotkey("activate_window_key", "唤醒窗口", "")
                    .default("Shift+Enter")
                    .build(),
                SchemaBuilder::hotkey("run_as_admin_key", "管理员运行", "")
                    .default("Alt+Enter")
                    .build(),
                SchemaBuilder::hotkey("copy_path_key", "复制路径", "")
                    .default("Ctrl+Shift+C")
                    .build(),
            ]
        }

        fn get_settings(&self) -> serde_json::Value {
            self.settings.clone()
        }
    }

    /// 普通候选动作执行器桩：覆盖 `TargetType::Path` 的全部内置动作 ID。
    struct PathActionsExecutorStub {
        /// 组件身份元数据。
        core: ComponentCore,
    }

    #[async_trait]
    impl Configurable for PathActionsExecutorStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl ActionExecutor for PathActionsExecutorStub {
        fn supported_target_types(&self) -> Vec<TargetType> {
            vec![TargetType::Path]
        }

        fn supported_actions(&self) -> Vec<ResultAction> {
            vec![
                ResultAction {
                    id: ACTION_EXECUTE.to_string(),
                    label: "打开".to_string(),
                    icon: IconRequest::Path(String::new()),
                    is_default: true,
                    shortcut_key: String::new(),
                    enters_session: false,
                    keep_window_open: false,
                },
                ResultAction {
                    id: ACTION_OPEN_FOLDER.to_string(),
                    label: "打开所在文件夹".to_string(),
                    icon: IconRequest::Path(String::new()),
                    is_default: false,
                    shortcut_key: "Ctrl+Enter".to_string(),
                    enters_session: false,
                    keep_window_open: false,
                },
                ResultAction {
                    id: ACTION_ACTIVATE_WINDOW.to_string(),
                    label: "唤醒窗口".to_string(),
                    icon: IconRequest::Path(String::new()),
                    is_default: false,
                    shortcut_key: "Shift+Enter".to_string(),
                    enters_session: false,
                    keep_window_open: false,
                },
                ResultAction {
                    id: ACTION_EXECUTE_ADMIN.to_string(),
                    label: "以管理员身份运行".to_string(),
                    icon: IconRequest::Path(String::new()),
                    is_default: false,
                    shortcut_key: "Alt+Enter".to_string(),
                    enters_session: false,
                    keep_window_open: false,
                },
            ]
        }

        async fn execute(
            &self,
            _ctx: &ExecutionContext,
            _action_id: &str,
        ) -> Result<(), ExecutionError> {
            Ok(())
        }
    }

    /// 动态第一候选项测试桩（用于模拟 `path-detect` / `calculator` / `translator`）。
    struct DynamicTriggerPluginStub {
        /// 组件元数据。
        core: ComponentCore,
        /// 插件元数据（含 `match_rules`）。
        metadata: PluginMetadata,
        /// 匹配前缀（`raw_query` 命中该前缀时返回预览）。
        match_prefix: &'static str,
        /// 返回的动作列表。
        actions: Vec<TriggerAction>,
    }

    impl DynamicTriggerPluginStub {
        /// 构造动态第一候选项测试桩。
        fn new(
            id: &str,
            rule_id: &str,
            pattern: &str,
            match_prefix: &'static str,
            actions: Vec<TriggerAction>,
        ) -> Self {
            Self {
                core: ComponentCore::new(
                    id.to_string(),
                    id.to_string(),
                    String::new(),
                    ComponentType::Plugin,
                    0,
                ),
                metadata: PluginMetadata {
                    id: id.to_string(),
                    name: id.to_string(),
                    version: String::new(),
                    description: String::new(),
                    author: String::new(),
                    trigger_keywords: Vec::new(),
                    trigger_description: None,
                    supported_os: Vec::new(),
                    priority: 10,
                    kind: PluginKind::Builtin,
                    hotkey: None,
                    icon: None,
                    mode: PluginMode::Inline,
                    match_rules: vec![MatchRule::Regex {
                        id: rule_id.to_string(),
                        label: id.to_string(),
                        description: None,
                        pattern: pattern.to_string(),
                        ambiguous: false,
                        min_length: 1,
                        max_length: 256,
                        refine: RefineMode::Required,
                    }],
                },
                match_prefix,
                actions,
            }
        }

        /// 返回插件元数据的共享句柄，供注册到 `SessionDispatcher`。
        fn metadata_arc(&self) -> Arc<PluginMetadata> {
            Arc::new(self.metadata.clone())
        }
    }

    impl Configurable for DynamicTriggerPluginStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for DynamicTriggerPluginStub {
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

        async fn match_candidate(
            &self,
            _ctx: &PluginContext,
            req: &CandidateMatchRequest,
        ) -> CandidateMatchOutcome {
            if req.raw_query.starts_with(self.match_prefix) {
                CandidateMatchOutcome::Matched(CandidateMatchPreview {
                    title: req.raw_query.clone(),
                    subtitle: self.metadata.id.clone(),
                    icon: None,
                    actions: self.actions.clone(),
                    tier_override: None,
                })
            } else {
                CandidateMatchOutcome::Rejected
            }
        }
    }

    /// 列表型触发词插件桩（用于模拟 `file-search` 与第三方插件）。
    struct ListPluginStub {
        /// 组件元数据。
        core: ComponentCore,
        /// 插件元数据。
        metadata: PluginMetadata,
        /// 固定返回的列表动作。
        actions: Vec<ResultAction>,
    }

    impl ListPluginStub {
        /// 构造列表型触发词插件测试桩。
        fn new(id: &str, trigger: &str, kind: PluginKind, actions: Vec<ResultAction>) -> Self {
            Self {
                core: ComponentCore::new(
                    id.to_string(),
                    id.to_string(),
                    String::new(),
                    ComponentType::Plugin,
                    0,
                ),
                metadata: PluginMetadata {
                    id: id.to_string(),
                    name: id.to_string(),
                    version: "0.1.0".to_string(),
                    description: String::new(),
                    author: String::new(),
                    trigger_keywords: vec![trigger.to_string()],
                    trigger_description: None,
                    supported_os: Vec::new(),
                    priority: 10,
                    kind,
                    hotkey: None,
                    icon: None,
                    mode: PluginMode::Inline,
                    match_rules: Vec::new(),
                },
                actions,
            }
        }

        /// 返回插件元数据的共享句柄，供注册到 `SessionDispatcher`。
        fn metadata_arc(&self) -> Arc<PluginMetadata> {
            Arc::new(self.metadata.clone())
        }
    }

    impl Configurable for ListPluginStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for ListPluginStub {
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
            query: &Query,
        ) -> Result<QueryResponse, PluginError> {
            Ok(QueryResponse::List {
                results: vec![ListItem {
                    id: 1,
                    title: query.search_term.clone(),
                    subtitle: "item".to_string(),
                    icon: IconRequest::Path(String::new()),
                    score: 1.0,
                    actions: self.actions.clone(),
                    target_type: TargetType::File.as_str().to_string(),
                    user_arg_count: 0,
                    has_system_params: false,
                    trigger_keywords: Vec::new(),
                    source_badge: None,
                    plugin_trigger: None,
                    title_highlights: Vec::new(),
                    subtitle_highlights: Vec::new(),
                }],
            })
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
    cm.register(Arc::new(HotkeyConfigStub {
        core: ComponentCore::new(
            HOTKEY_CONFIG_ID.to_string(),
            "快捷键".to_string(),
            String::new(),
            ComponentType::Core,
            0,
        ),
        settings: serde_json::json!({
            "open_folder_key": "Ctrl+O",
            "activate_window_key": "",
            "run_as_admin_key": "Ctrl+Alt+Enter",
            "copy_path_key": "Ctrl+Alt+C",
        }),
    }))
    .await
    .unwrap();

    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_config_reader(cm);
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    dispatcher.register_executor(Arc::new(PathActionsExecutorStub {
        core: ComponentCore::new(
            "test-path-actions".to_string(),
            "路径动作桩".to_string(),
            String::new(),
            ComponentType::ActionExecutor,
            0,
        ),
    }));

    // 静态普通候选（TargetType::Path）
    let mut cache = CachedCandidateData::new();
    cache.add_candidate(SearchCandidate {
        id: 0,
        name: "MyTool".to_string(),
        icon: IconRequest::Path(String::new()),
        target: ExecutionTarget::Path("C:\\Tools\\mytool.exe".to_string()),
        keywords: vec!["mytool".to_string()],
        bias: 0.0,
        trigger_keywords: Vec::new(),
    });
    dispatcher.set_cached_candidates(cache);

    // 动态第一候选项：path-detect / calculator / translator
    let path_detect = Arc::new(DynamicTriggerPluginStub::new(
        "path-detect",
        "path",
        r"^C:\\",
        "C:\\",
        vec![
            TriggerAction {
                id: ACTION_EXECUTE.to_string(),
                label: "打开".to_string(),
                icon: None,
                is_default: true,
                shortcut_key: String::new(),
                behavior: TriggerActionBehavior::Direct { hide_window: true },
            },
            TriggerAction {
                id: ACTION_OPEN_FOLDER.to_string(),
                label: "打开所在文件夹".to_string(),
                icon: None,
                is_default: false,
                shortcut_key: "Ctrl+Enter".to_string(),
                behavior: TriggerActionBehavior::Direct { hide_window: true },
            },
        ],
    ));
    dispatcher.register_plugin(path_detect.clone(), path_detect.metadata_arc(), true);

    let calc = Arc::new(DynamicTriggerPluginStub::new(
        "calculator",
        "expr",
        r"^calc:",
        "calc:",
        vec![TriggerAction {
            id: "enter_session".to_string(),
            label: "进入计算器".to_string(),
            icon: None,
            is_default: false,
            shortcut_key: "Ctrl+Enter".to_string(),
            behavior: TriggerActionBehavior::Direct { hide_window: false },
        }],
    ));
    dispatcher.register_plugin(calc.clone(), calc.metadata_arc(), true);

    let translator = Arc::new(DynamicTriggerPluginStub::new(
        "translator",
        "translate",
        r"^tr:",
        "tr:",
        vec![TriggerAction {
            id: "enter_session".to_string(),
            label: "翻译".to_string(),
            icon: None,
            is_default: true,
            shortcut_key: "Ctrl+Enter".to_string(),
            behavior: TriggerActionBehavior::Direct { hide_window: false },
        }],
    ));
    dispatcher.register_plugin(translator.clone(), translator.metadata_arc(), true);

    // 内置 file-search 列表插件
    let file_search = Arc::new(ListPluginStub::new(
        "file-search",
        "f",
        PluginKind::Builtin,
        vec![
            ResultAction {
                id: "open".to_string(),
                label: "打开".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: true,
                shortcut_key: "Enter".to_string(),
                enters_session: false,
                keep_window_open: false,
            },
            ResultAction {
                id: ACTION_FILE_SEARCH_REVEAL.to_string(),
                label: "打开所在文件夹".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: false,
                shortcut_key: "Ctrl+Enter".to_string(),
                enters_session: false,
                keep_window_open: false,
            },
            ResultAction {
                id: ACTION_FILE_SEARCH_COPY_PATH.to_string(),
                label: "复制路径".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: false,
                shortcut_key: "Ctrl+Shift+C".to_string(),
                enters_session: false,
                keep_window_open: false,
            },
            ResultAction {
                id: ACTION_FILE_SEARCH_RUN_AS_ADMIN.to_string(),
                label: "以管理员身份运行".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: false,
                shortcut_key: "Alt+Enter".to_string(),
                enters_session: false,
                keep_window_open: false,
            },
        ],
    ));
    dispatcher.register_plugin(file_search.clone(), file_search.metadata_arc(), true);

    // 第三方列表插件（即使声明了同名动作 ID 或 Ctrl+Enter，也不得被宿主覆写）
    let third_party = Arc::new(ListPluginStub::new(
        "third-party.demo",
        "tp",
        PluginKind::ThirdParty,
        vec![
            ResultAction {
                id: ACTION_OPEN_FOLDER.to_string(),
                label: "第三方打开目录".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: false,
                shortcut_key: "Ctrl+Enter".to_string(),
                enters_session: false,
                keep_window_open: false,
            },
            ResultAction {
                id: ACTION_FILE_SEARCH_COPY_PATH.to_string(),
                label: "第三方复制".to_string(),
                icon: IconRequest::Path(String::new()),
                is_default: false,
                shortcut_key: "Shift+Enter".to_string(),
                enters_session: false,
                keep_window_open: false,
            },
        ],
    ));
    dispatcher.register_plugin(third_party.clone(), third_party.metadata_arc(), true);

    // 1. 默认搜索普通候选
    let r_normal = dispatcher
        .route_query_ui(
            "hk-1",
            &Query {
                id: "hk-1".to_string(),
                raw_query: "mytool".to_string(),
                search_term: "mytool".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r_normal.response else {
        panic!("默认搜索普通候选应返回 List");
    };
    let item = &results[0];
    assert_eq!(
        item.actions
            .iter()
            .find(|a| a.id == ACTION_OPEN_FOLDER)
            .unwrap()
            .shortcut_key,
        "Ctrl+O"
    );
    assert_eq!(
        item.actions
            .iter()
            .find(|a| a.id == ACTION_ACTIVATE_WINDOW)
            .unwrap()
            .shortcut_key,
        ""
    );
    assert_eq!(
        item.actions
            .iter()
            .find(|a| a.id == ACTION_EXECUTE_ADMIN)
            .unwrap()
            .shortcut_key,
        "Ctrl+Alt+Enter"
    );
    assert_eq!(
        item.actions
            .iter()
            .find(|a| a.id == ACTION_EXECUTE)
            .unwrap()
            .shortcut_key,
        ""
    );

    // 2. path-detect 第一候选
    let r_path = dispatcher
        .route_query_ui(
            "hk-2",
            &Query {
                id: "hk-2".to_string(),
                raw_query: "C:\\Windows".to_string(),
                search_term: "C:\\Windows".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r_path.response else {
        panic!("path-detect 应返回 List");
    };
    assert_eq!(
        results[0]
            .plugin_trigger
            .as_ref()
            .map(|t| t.plugin_id.as_str()),
        Some("path-detect")
    );
    assert_eq!(
        results[0]
            .actions
            .iter()
            .find(|a| a.id == ACTION_OPEN_FOLDER)
            .unwrap()
            .shortcut_key,
        "Ctrl+O"
    );

    // 3. file-search 列表项
    let r_fs = dispatcher
        .route_query_ui(
            "hk-3",
            &Query {
                id: "hk-3".to_string(),
                raw_query: "f readme".to_string(),
                search_term: "f readme".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r_fs.response else {
        panic!("file-search 应返回 List");
    };
    assert_eq!(
        results[0]
            .actions
            .iter()
            .find(|a| a.id == ACTION_FILE_SEARCH_REVEAL)
            .unwrap()
            .shortcut_key,
        "Ctrl+O"
    );
    assert_eq!(
        results[0]
            .actions
            .iter()
            .find(|a| a.id == ACTION_FILE_SEARCH_COPY_PATH)
            .unwrap()
            .shortcut_key,
        "Ctrl+Alt+C"
    );
    assert_eq!(
        results[0]
            .actions
            .iter()
            .find(|a| a.id == ACTION_FILE_SEARCH_RUN_AS_ADMIN)
            .unwrap()
            .shortcut_key,
        "Ctrl+Alt+Enter"
    );

    // 4. calculator / translator 与第三方插件保持原始声明不被覆写
    let r_calc = dispatcher
        .route_query_ui(
            "hk-4",
            &Query {
                id: "hk-4".to_string(),
                raw_query: "calc:1+1".to_string(),
                search_term: "calc:1+1".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r_calc.response else {
        panic!("calculator 应返回 List");
    };
    assert_eq!(results[0].actions[0].shortcut_key, "Ctrl+Enter");

    let r_tr = dispatcher
        .route_query_ui(
            "hk-5",
            &Query {
                id: "hk-5".to_string(),
                raw_query: "tr:hello".to_string(),
                search_term: "tr:hello".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r_tr.response else {
        panic!("translator 应返回 List");
    };
    assert_eq!(results[0].actions[0].shortcut_key, "Ctrl+Enter");

    let r_tp = dispatcher
        .route_query_ui(
            "hk-6",
            &Query {
                id: "hk-6".to_string(),
                raw_query: "tp demo".to_string(),
                search_term: "tp demo".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .unwrap();
    let QueryResponse::List { results } = r_tp.response else {
        panic!("third-party 应返回 List");
    };
    assert_eq!(results[0].actions[0].shortcut_key, "Ctrl+Enter");
    assert_eq!(results[0].actions[1].shortcut_key, "Shift+Enter");
}

/// 内置短指令默认优先于第三方 priority=0 插件；禁用内置后第三方无缝接管。
#[tokio::test]
async fn builtin_trigger_keyword_wins_over_third_party_priority_zero() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));

    let mut builtin_calc = TriggerStubPlugin::with_trigger_and_id("=", "calculator");
    builtin_calc.metadata.kind = PluginKind::Builtin;
    builtin_calc.metadata.priority = 100;
    let builtin_calc = Arc::new(builtin_calc);

    let mut third_party_calc = TriggerStubPlugin::with_trigger_and_id("=", "com.ext.calc");
    third_party_calc.metadata.kind = PluginKind::ThirdParty;
    third_party_calc.metadata.priority = 0;
    let third_party_calc = Arc::new(third_party_calc);

    // 故意先注册第三方 priority=0，再注册内置 priority=100
    dispatcher.register_plugin(
        third_party_calc.clone(),
        third_party_calc.metadata_arc(),
        true,
    );
    dispatcher.register_plugin(builtin_calc.clone(), builtin_calc.metadata_arc(), true);

    let hit = dispatcher
        .locate_plugin("= 1+1")
        .await
        .expect("内置 calculator 应命中");
    assert_eq!(
        hit.plugin_id, "calculator",
        "即使第三方 priority=0，同名短指令仍应由内置优先接管"
    );

    dispatcher.set_plugin_enabled("calculator", false);
    let takeover = dispatcher
        .locate_plugin("= 1+1")
        .await
        .expect("禁用内置后第三方应接管");
    assert_eq!(takeover.plugin_id, "com.ext.calc");
}

/// 已存在启用的内置搜索引擎时，注册第三方 default_enabled=true, priority=0 的 SearchEngine
/// 不得抢占 SearchPipeline，必须被自动置为 disabled 以维持单引擎不变式。
#[tokio::test]
async fn third_party_search_engine_does_not_hijack_active_builtin_engine() {
    use crate::core::config::event::{PluginLoadAck, PluginRuntimeEvent};
    use hare_plugin_api::{CandidateIndex, ScoredCandidate, SearchEngine};
    use hare_plugin_host::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
    use hare_plugin_host::client::JsonRpcClient;
    use hare_plugin_host::manager::PluginRegistration;
    use hare_plugin_protocol::manifest::{Manifest, PluginSection};

    struct BuiltinEngineStub {
        core: ComponentCore,
    }
    impl Configurable for BuiltinEngineStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }
    #[async_trait]
    impl SearchEngine for BuiltinEngineStub {
        async fn calculate_scores(
            &self,
            _index: &CandidateIndex,
            _query: &str,
        ) -> Vec<ScoredCandidate> {
            Vec::new()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
    let builtin_engine = Arc::new(BuiltinEngineStub {
        core: ComponentCore::new(
            "standard-search-model".into(),
            "Standard".into(),
            String::new(),
            ComponentType::SearchEngine,
            10,
        ),
    });
    cm.register(builtin_engine.clone() as Arc<dyn Configurable>)
        .await
        .unwrap();

    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_config_reader(cm.clone());
    dispatcher
        .components()
        .register_search_engine(builtin_engine);
    dispatcher.rebuild_search_pipeline();

    // 构造第三方 SearchEngine（default_enabled=true, priority=0）
    let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
    let (p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
    let (req_tx, _req_rx) = tokio::sync::mpsc::channel(16);
    let (notif_tx, _notif_rx) = tokio::sync::mpsc::channel(16);
    let client = JsonRpcClient::new(tokio::io::BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);
    crate::runtime::spawn(async move {
        use hare_plugin_host::transport::codec::{read_frame, write_frame};
        use hare_plugin_protocol::jsonrpc::{Message, Response};
        use tokio::io::{AsyncWriteExt, BufReader};
        let mut plugin_rx = BufReader::new(h2p_r);
        let mut plugin_tx = p2h_w;
        while let Ok(frame) = read_frame(&mut plugin_rx).await {
            if let Ok(Message::Request(r)) = serde_json::from_slice::<Message>(&frame) {
                let resp = serde_json::to_vec(
                    &Response::with_result(r.id, &serde_json::json!({})).unwrap(),
                )
                .expect("serialize response");
                if write_frame(&mut plugin_tx, &resp).await.is_err() {
                    break;
                }
                let _ = plugin_tx.flush().await;
            }
        }
    });

    let metadata = Arc::new(PluginMetadata {
        id: "com.ext.engine".into(),
        name: "Ext Engine".into(),
        version: "1.0.0".into(),
        description: String::new(),
        author: String::new(),
        trigger_keywords: Vec::new(),
        trigger_description: None,
        supported_os: vec!["windows".into()],
        priority: 0,
        kind: PluginKind::ThirdParty,
        hotkey: None,
        icon: None,
        mode: PluginMode::Inline,
        match_rules: Vec::new(),
    });
    let remote_engine = Arc::new(RemoteComponent::new(
        "ext.search_engine".into(),
        "Ext Search Engine".into(),
        String::new(),
        ComponentType::SearchEngine,
        0,
        client,
        Vec::new(),
        serde_json::json!({}),
        Vec::new(),
        true,
        RemoteComponentKind::SearchEngine,
    ));
    let registration = PluginRegistration {
        plugin_id: "com.ext.engine".into(),
        manifest: Manifest {
            plugin: PluginSection {
                id: "com.ext.engine".into(),
                name: "Ext Engine".into(),
                version: "1.0.0".into(),
                protocol_version: None,
                description: String::new(),
                author: String::new(),
                mode: None,
                hotkey: None,
                trigger_keywords: None,
                trigger_description: None,
                supported_os: vec!["windows".into()],
                priority: None,
                homepage: None,
                license: None,
                match_rules: Vec::new(),
            },
            runtime: Default::default(),
            components: Default::default(),
            ui: None,
            icon: None,
            permissions: Default::default(),
        },
        plugin_dir: dir.path().join("com.ext.engine"),
        metadata,
        components: vec![remote_engine],
    };

    // 模拟 CM -> SD 事件链路
    let mut rx = cm.event_sender().subscribe();
    let (ack, ack_rx) = PluginLoadAck::pair();
    let bundle =
        crate::plugin_framework::plugin_manager::plugin_registration_to_bundle(&registration);
    cm.handle_plugin_event(&PluginRuntimeEvent::PluginLoaded {
        bundle,
        ack: Some(ack),
    })
    .await;
    while let Ok(ev) = rx.try_recv() {
        dispatcher.handle_config_event(&ev).await;
    }
    ack_rx
        .await
        .expect("ack 不得丢失")
        .expect("单引擎保护后整体加载仍应返回 Ok(())");

    assert!(
        !cm.is_enabled("ext.search_engine"),
        "已有启用内置引擎时，第三方搜索引擎必须被自动置为 disabled"
    );
    assert!(
        cm.is_enabled("standard-search-model"),
        "原内置搜索引擎必须保持启用"
    );
    let active_engine_id = dispatcher
        .search_pipeline
        .read()
        .as_ref()
        .and_then(|p| p.engine())
        .map(|e| e.component_id().to_string());
    assert_eq!(
        active_engine_id.as_deref(),
        Some("standard-search-model"),
        "SearchPipeline 必须维持原内置引擎，不得被 priority=0 的第三方引擎劫持"
    );
}

/// 事务化 `plugin/init` 失败或超时时：`ack` 回发 `Err`，路由与 `ConfigManager` 全部回滚，不开放路由。
#[tokio::test]
async fn transactional_init_failure_rejects_routing_and_rolls_back_config() {
    use crate::core::config::event::{PluginLoadAck, PluginRuntimeEvent};
    use hare_plugin_host::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
    use hare_plugin_host::client::JsonRpcClient;
    use hare_plugin_host::manager::PluginRegistration;
    use hare_plugin_protocol::error::JsonRpcError;
    use hare_plugin_protocol::manifest::{Manifest, PluginSection};
    use hare_plugin_protocol::methods::plugin as plugin_methods;

    let dir = tempfile::tempdir().unwrap();
    let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_config_reader(cm.clone());

    let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
    let (p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
    let (req_tx, _req_rx) = tokio::sync::mpsc::channel(16);
    let (notif_tx, _notif_rx) = tokio::sync::mpsc::channel(16);
    let client = JsonRpcClient::new(tokio::io::BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);
    crate::runtime::spawn(async move {
        use hare_plugin_host::transport::codec::{read_frame, write_frame};
        use hare_plugin_protocol::jsonrpc::{Message, Response};
        use tokio::io::{AsyncWriteExt, BufReader};
        let mut plugin_rx = BufReader::new(h2p_r);
        let mut plugin_tx = p2h_w;
        while let Ok(frame) = read_frame(&mut plugin_rx).await {
            if let Ok(Message::Request(r)) = serde_json::from_slice::<Message>(&frame) {
                let msg = if r.method == plugin_methods::INIT {
                    Response::err(r.id, JsonRpcError::new(-32000, "simulated init failure"))
                } else {
                    Response::with_result(r.id, &serde_json::json!({})).unwrap()
                };
                let bytes = serde_json::to_vec(&msg).expect("serialize response");
                if write_frame(&mut plugin_tx, &bytes).await.is_err() {
                    break;
                }
                let _ = plugin_tx.flush().await;
            }
        }
    });

    let metadata = Arc::new(PluginMetadata {
        id: "com.ext.initfail".into(),
        name: "Init Fail".into(),
        version: "1.0.0".into(),
        description: String::new(),
        author: String::new(),
        trigger_keywords: vec!["ifail".into()],
        trigger_description: None,
        supported_os: vec!["windows".into()],
        priority: 10,
        kind: PluginKind::ThirdParty,
        hotkey: None,
        icon: None,
        mode: PluginMode::Inline,
        match_rules: Vec::new(),
    });
    let plugin_comp = Arc::new(RemoteComponent::new(
        "ext.initfail.plugin".into(),
        "Init Fail".into(),
        String::new(),
        ComponentType::Plugin,
        10,
        client.clone(),
        Vec::new(),
        serde_json::json!({}),
        Vec::new(),
        true,
        RemoteComponentKind::Plugin {
            metadata: metadata.clone(),
            interaction_policy: parking_lot::RwLock::new(PanelInteraction::default()),
        },
    ));
    let ds_comp = Arc::new(RemoteComponent::new(
        "ext.initfail.ds".into(),
        "Init Fail DS".into(),
        String::new(),
        ComponentType::DataSource,
        10,
        client,
        Vec::new(),
        serde_json::json!({}),
        Vec::new(),
        true,
        RemoteComponentKind::DataSource,
    ));
    let registration = PluginRegistration {
        plugin_id: "com.ext.initfail".into(),
        manifest: Manifest {
            plugin: PluginSection {
                id: "com.ext.initfail".into(),
                name: "Init Fail".into(),
                version: "1.0.0".into(),
                protocol_version: None,
                description: String::new(),
                author: String::new(),
                mode: Some(PluginMode::Inline),
                hotkey: None,
                trigger_keywords: Some(vec!["ifail".into()]),
                trigger_description: None,
                supported_os: vec!["windows".into()],
                priority: Some(10),
                homepage: None,
                license: None,
                match_rules: Vec::new(),
            },
            runtime: Default::default(),
            components: Default::default(),
            ui: None,
            icon: None,
            permissions: Default::default(),
        },
        plugin_dir: dir.path().join("com.ext.initfail"),
        metadata,
        components: vec![plugin_comp, ds_comp],
    };

    let mut rx = cm.event_sender().subscribe();
    let (ack, ack_rx) = PluginLoadAck::pair();
    let bundle =
        crate::plugin_framework::plugin_manager::plugin_registration_to_bundle(&registration);
    cm.handle_plugin_event(&PluginRuntimeEvent::PluginLoaded {
        bundle: bundle.clone(),
        ack: Some(ack),
    })
    .await;
    while let Ok(ev) = rx.try_recv() {
        dispatcher.handle_config_event(&ev).await;
    }

    let ack_res = ack_rx.await.expect("ack 不应被静默丢弃");
    assert!(
        ack_res.is_err(),
        "init 失败时 ack 必须返回 Err: {ack_res:?}"
    );
    assert!(
        dispatcher
            .plugin_registry()
            .get("com.ext.initfail")
            .is_none(),
        "init 失败不得开放插件路由"
    );
    assert!(
        !dispatcher.is_plugin_enabled("com.ext.initfail"),
        "init 失败不得写入启用状态"
    );
    assert!(
        cm.find_configurable("ext.initfail.plugin").is_some()
            && cm.find_configurable("ext.initfail.ds").is_some(),
        "SessionDispatcher 不得直接写/注销 ConfigManager"
    );
    cm.handle_plugin_event(&PluginRuntimeEvent::PluginUnloaded { bundle, ack: None })
        .await;
    while let Ok(ev) = rx.try_recv() {
        dispatcher.handle_config_event(&ev).await;
    }
    assert!(
        cm.find_configurable("ext.initfail.plugin").is_none()
            && cm.find_configurable("ext.initfail.ds").is_none(),
        "PluginUnloaded 必须完成 ConfigManager 组件回滚"
    );
}

/// 事务化 `plugin/init` 超时时：`ack` 回发超时 `Err`，不开放路由且不越域写 CM，
/// 随后经 `PluginUnloaded` 回滚 `ConfigManager`。
#[tokio::test]
async fn transactional_init_timeout_rejects_routing_and_rolls_back_config() {
    use crate::core::config::event::{PluginLoadAck, PluginRuntimeEvent};
    use hare_plugin_host::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
    use hare_plugin_host::client::JsonRpcClient;
    use hare_plugin_host::manager::PluginRegistration;
    use hare_plugin_protocol::manifest::{Manifest, PluginSection};
    use hare_plugin_protocol::methods::plugin as plugin_methods;

    let dir = tempfile::tempdir().unwrap();
    let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_config_reader(cm.clone());

    let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
    let (p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
    let (req_tx, _req_rx) = tokio::sync::mpsc::channel(16);
    let (notif_tx, _notif_rx) = tokio::sync::mpsc::channel(16);
    let client = JsonRpcClient::new(tokio::io::BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);
    crate::runtime::spawn(async move {
        use hare_plugin_host::transport::codec::{read_frame, write_frame};
        use hare_plugin_protocol::jsonrpc::{Message, Response};
        use tokio::io::{AsyncWriteExt, BufReader};
        let mut plugin_rx = BufReader::new(h2p_r);
        let mut plugin_tx = p2h_w;
        while let Ok(frame) = read_frame(&mut plugin_rx).await {
            if let Ok(Message::Request(r)) = serde_json::from_slice::<Message>(&frame) {
                if r.method == plugin_methods::INIT {
                    // 故意挂起 init 请求以触发超时
                    continue;
                }
                let resp = Response::with_result(r.id, &serde_json::json!({})).unwrap();
                let bytes = serde_json::to_vec(&resp).expect("serialize response");
                if write_frame(&mut plugin_tx, &bytes).await.is_err() {
                    break;
                }
                let _ = plugin_tx.flush().await;
            }
        }
    });

    let metadata = Arc::new(PluginMetadata {
        id: "com.ext.inittimeout".into(),
        name: "Init Timeout".into(),
        version: "1.0.0".into(),
        description: String::new(),
        author: String::new(),
        trigger_keywords: vec!["itimeout".into()],
        trigger_description: None,
        supported_os: vec!["windows".into()],
        priority: 10,
        kind: PluginKind::ThirdParty,
        hotkey: None,
        icon: None,
        mode: PluginMode::Inline,
        match_rules: Vec::new(),
    });
    let plugin_comp = Arc::new(RemoteComponent::new(
        "ext.inittimeout.plugin".into(),
        "Init Timeout".into(),
        String::new(),
        ComponentType::Plugin,
        10,
        client,
        Vec::new(),
        serde_json::json!({}),
        Vec::new(),
        true,
        RemoteComponentKind::Plugin {
            metadata: metadata.clone(),
            interaction_policy: parking_lot::RwLock::new(PanelInteraction::default()),
        },
    ));
    let registration = PluginRegistration {
        plugin_id: "com.ext.inittimeout".into(),
        manifest: Manifest {
            plugin: PluginSection {
                id: "com.ext.inittimeout".into(),
                name: "Init Timeout".into(),
                version: "1.0.0".into(),
                protocol_version: None,
                description: String::new(),
                author: String::new(),
                mode: Some(PluginMode::Inline),
                hotkey: None,
                trigger_keywords: Some(vec!["itimeout".into()]),
                trigger_description: None,
                supported_os: vec!["windows".into()],
                priority: Some(10),
                homepage: None,
                license: None,
                match_rules: Vec::new(),
            },
            runtime: Default::default(),
            components: Default::default(),
            ui: None,
            icon: None,
            permissions: Default::default(),
        },
        plugin_dir: dir.path().join("com.ext.inittimeout"),
        metadata,
        components: vec![plugin_comp],
    };

    let mut rx = cm.event_sender().subscribe();
    let (ack, ack_rx) = PluginLoadAck::pair();
    let bundle =
        crate::plugin_framework::plugin_manager::plugin_registration_to_bundle(&registration);
    cm.handle_plugin_event(&PluginRuntimeEvent::PluginLoaded {
        bundle: bundle.clone(),
        ack: Some(ack),
    })
    .await;
    while let Ok(ev) = rx.try_recv() {
        if let ConfigEvent::PluginRegistered { bundle, ack } = ev {
            dispatcher
                .handle_plugin_registered_with_timeout(
                    &bundle,
                    ack.as_ref(),
                    Duration::from_millis(80),
                )
                .await;
        }
    }

    let ack_res = ack_rx.await.expect("ack 不应丢失");
    let err = ack_res.expect_err("init 超时时 ack 必须返回 Err");
    assert!(err.contains("超时"), "错误消息应说明 init 超时: {err}");
    assert!(
        dispatcher
            .plugin_registry()
            .get("com.ext.inittimeout")
            .is_none()
    );
    assert!(cm.find_configurable("ext.inittimeout.plugin").is_some());
    cm.handle_plugin_event(&PluginRuntimeEvent::PluginUnloaded { bundle, ack: None })
        .await;
    while let Ok(ev) = rx.try_recv() {
        dispatcher.handle_config_event(&ev).await;
    }
    assert!(cm.find_configurable("ext.inittimeout.plugin").is_none());
}

/// Task 5：locate_plugin 单插件 100ms 超时 + join_all（慢自定义路由不拖累快插件命中）并触发熔断。
#[tokio::test]
async fn locate_plugin_per_plugin_timeout_isolates_slow_plugin_and_trips_circuit_breaker() {
    /// 自定义路由匹配测试桩：可注入固定延迟与匹配结论，用于验证单插件超时与熔断隔离。
    ///
    /// 仅限本测试函数内使用。
    struct CustomMatchStub {
        /// 组件身份元数据。
        core: ComponentCore,
        /// 可选模拟延迟；`None` 表示立即返回。
        delay: Option<Duration>,
        /// `match_query` 返回的接管结论。
        verdict: bool,
        /// 统计 `match_query` 实际被调用次数的原子计数器。
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Configurable for CustomMatchStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for CustomMatchStub {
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

        async fn match_query(&self, _raw_query: &str, _keywords: &[String]) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            self.verdict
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

    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let slow_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fast_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let slow_plugin: Arc<dyn Plugin> = Arc::new(CustomMatchStub {
        core: ComponentCore::new(
            "slow.custom".to_string(),
            "Slow".to_string(),
            String::new(),
            ComponentType::Plugin,
            1,
        ),
        delay: Some(Duration::from_millis(250)),
        verdict: false,
        calls: slow_calls.clone(),
    });
    let slow_meta = Arc::new(PluginMetadata {
        id: "slow.custom".to_string(),
        name: "Slow".to_string(),
        version: "0.1.0".to_string(),
        description: String::new(),
        author: "test".to_string(),
        trigger_keywords: Vec::new(),
        trigger_description: None,
        supported_os: Vec::new(),
        priority: 1,
        kind: PluginKind::ThirdParty,
        hotkey: None,
        icon: None,
        mode: PluginMode::Inline,
        match_rules: Vec::new(),
    });

    let fast_plugin: Arc<dyn Plugin> = Arc::new(CustomMatchStub {
        core: ComponentCore::new(
            "fast.custom".to_string(),
            "Fast".to_string(),
            String::new(),
            ComponentType::Plugin,
            20,
        ),
        delay: None,
        verdict: true,
        calls: fast_calls.clone(),
    });
    let fast_meta = Arc::new(PluginMetadata {
        id: "fast.custom".to_string(),
        name: "Fast".to_string(),
        version: "0.1.0".to_string(),
        description: String::new(),
        author: "test".to_string(),
        trigger_keywords: Vec::new(),
        trigger_description: None,
        supported_os: Vec::new(),
        priority: 20,
        kind: PluginKind::ThirdParty,
        hotkey: None,
        icon: None,
        mode: PluginMode::Inline,
        match_rules: Vec::new(),
    });

    dispatcher.register_plugin(slow_plugin, slow_meta, true);
    dispatcher.register_plugin(fast_plugin, fast_meta, true);

    // 前 3 次慢插件单插件 100ms 超时被隔离，fast.custom 仍稳定命中
    for round in 1..=3 {
        let hit = dispatcher
            .locate_plugin("hello world")
            .await
            .expect("单插件超时不应丢弃快插件命中");
        assert_eq!(hit.plugin_id, "fast.custom");
        assert_eq!(slow_calls.load(Ordering::SeqCst), round);
        assert_eq!(fast_calls.load(Ordering::SeqCst), round);
    }

    assert!(dispatcher.trigger_circuit_breaker.is_open("slow.custom"));

    // 第 4 次 slow.custom 已熔断跳过，几乎零等待即命中 fast.custom
    let start = Instant::now();
    let hit_4th = dispatcher
        .locate_plugin("hello world")
        .await
        .expect("熔断后第 4 次应快速命中 fast.custom");
    let elapsed = start.elapsed();

    assert_eq!(hit_4th.plugin_id, "fast.custom");
    assert_eq!(
        slow_calls.load(Ordering::SeqCst),
        3,
        "慢插件熔断后不应继续调用 match_query"
    );
    assert_eq!(fast_calls.load(Ordering::SeqCst), 4);
    assert!(
        elapsed < Duration::from_millis(15),
        "熔断跳过慢插件后应在 < 15ms 返回，实际: {:?}",
        elapsed
    );
}

/// Task 5：缓存的窗口行为与动作快捷键随 SettingsChanged 更新，且数据源刷新异步化不阻塞 ConfigEvent 循环。
#[tokio::test]
async fn cached_settings_update_and_config_event_refresh_is_nonblocking() {
    use hare_plugin_api::DataSource;

    /// 可变配置测试桩：用于验证 `SettingsChanged` 后 `SessionDispatcher` 缓存即时刷新。
    ///
    /// 仅限本测试函数内使用。
    struct MutableConfigStub {
        /// 组件身份元数据。
        core: ComponentCore,
        /// 声明的设置项 schema。
        schema: Vec<SettingDefinition>,
        /// 内部可变配置值（仅在 `apply_settings` 时经 `RwLock` 写入）。
        settings: RwLock<serde_json::Value>,
    }

    #[async_trait]
    impl Configurable for MutableConfigStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            self.schema.clone()
        }

        fn get_settings(&self) -> serde_json::Value {
            self.settings.read().clone()
        }

        async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
            *self.settings.write() = settings;
            Ok(())
        }
    }

    /// 慢数据源测试桩：模拟耗时扫描，用于验证 `ConfigEvent` 循环不内联阻塞采集。
    ///
    /// 仅限本测试函数内使用。
    struct SlowDataSourceStub {
        /// 组件身份元数据。
        core: ComponentCore,
        /// 模拟采集耗时时长。
        delay: Duration,
    }

    #[async_trait]
    impl Configurable for SlowDataSourceStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl DataSource for SlowDataSourceStub {
        async fn fetch_candidates(&self) -> CachedCandidateData {
            tokio::time::sleep(self.delay).await;
            let mut cache = CachedCandidateData::new();
            cache.add_candidate(SearchCandidate {
                id: 0,
                name: "SlowApp".to_string(),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::App("slow.exe".to_string()),
                keywords: vec!["slowapp".to_string()],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            });
            cache
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
    cm.register(Arc::new(MutableConfigStub {
        core: ComponentCore::new(
            WINDOW_BEHAVIOR_CONFIG_ID.to_string(),
            "窗口行为".to_string(),
            String::new(),
            ComponentType::Core,
            0,
        ),
        schema: vec![SchemaBuilder::boolean("is_show_home_on_empty_query", "主页", "").build()],
        settings: RwLock::new(serde_json::json!({ "is_show_home_on_empty_query": false })),
    }))
    .await
    .unwrap();
    cm.register(Arc::new(MutableConfigStub {
        core: ComponentCore::new(
            HOTKEY_CONFIG_ID.to_string(),
            "快捷键".to_string(),
            String::new(),
            ComponentType::Core,
            0,
        ),
        schema: vec![
            SchemaBuilder::hotkey("open_folder_key", "打开目录", "")
                .default("Ctrl+Enter")
                .build(),
            SchemaBuilder::hotkey("activate_window_key", "唤醒", "")
                .default("Shift+Enter")
                .build(),
            SchemaBuilder::hotkey("run_as_admin_key", "管理员", "")
                .default("Alt+Enter")
                .build(),
            SchemaBuilder::hotkey("copy_path_key", "复制路径", "")
                .default("Ctrl+Shift+C")
                .build(),
        ],
        settings: RwLock::new(serde_json::json!({
            "open_folder_key": "Ctrl+1",
            "activate_window_key": "Shift+1",
            "run_as_admin_key": "Alt+1",
            "copy_path_key": "Ctrl+Shift+1",
        })),
    }))
    .await
    .unwrap();

    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_config_reader(cm.clone());
    assert!(!dispatcher.is_home_enabled());
    // register 期间 ConfigManager 会下发 schema 默认值
    assert_eq!(dispatcher.load_action_hotkeys().open_folder, "Ctrl+Enter");

    // 更新配置并通过 SettingsChanged 刷新内存缓存
    cm.apply_settings(
        WINDOW_BEHAVIOR_CONFIG_ID,
        serde_json::json!({ "is_show_home_on_empty_query": true }),
    )
    .await
    .unwrap();
    dispatcher
        .handle_config_event(&ConfigEvent::SettingsChanged {
            component_id: WINDOW_BEHAVIOR_CONFIG_ID.to_string(),
            component_type: ComponentType::Core,
        })
        .await;
    assert!(dispatcher.is_home_enabled());

    cm.apply_settings(
        HOTKEY_CONFIG_ID,
        serde_json::json!({
            "open_folder_key": "Ctrl+O",
            "activate_window_key": "Shift+Enter",
            "run_as_admin_key": "Alt+Enter",
            "copy_path_key": "Ctrl+Shift+C",
        }),
    )
    .await
    .unwrap();
    dispatcher
        .handle_config_event(&ConfigEvent::SettingsChanged {
            component_id: HOTKEY_CONFIG_ID.to_string(),
            component_type: ComponentType::Core,
        })
        .await;
    assert_eq!(dispatcher.load_action_hotkeys().open_folder, "Ctrl+O");

    // DataSource 耗时 150ms：handle_config_event 必须立即返回（非阻塞），后台 CoalescingRefresh 随后完成采集
    let mut pipeline = CandidatePipeline::new();
    pipeline.add_source(Arc::new(SlowDataSourceStub {
        core: ComponentCore::new(
            "slow.ds".to_string(),
            "Slow DS".to_string(),
            String::new(),
            ComponentType::DataSource,
            1,
        ),
        delay: Duration::from_millis(150),
    }));
    dispatcher.set_candidate_pipeline(pipeline);

    let start = Instant::now();
    dispatcher
        .handle_config_event(&ConfigEvent::SettingsChanged {
            component_id: "slow.ds".to_string(),
            component_type: ComponentType::DataSource,
        })
        .await;
    let event_elapsed = start.elapsed();
    assert!(
        event_elapsed < Duration::from_millis(50),
        "ConfigEvent 循环不得被慢 DataSource 采集阻塞，实际耗时: {:?}",
        event_elapsed
    );

    assert!(
        dispatcher
            .wait_candidates_ready(Duration::from_secs(2))
            .await,
        "后台 CoalescingRefresh 应在超时前完成候选项采集"
    );
    assert_eq!(dispatcher.get_cached_candidates_count(), 1);
}

/// 端到端远端组件测试：真实 `RemoteComponent` 经慢 `JsonRpcClient` 管道在 `locate_plugin`
/// 的 100ms 单插件超时处确定性胜出（早于 150ms 内层超时）、发送 `$/cancelRequest`，并在 3 次超时后熔断。
#[tokio::test]
async fn slow_remote_component_locate_plugin_trips_circuit_breaker_and_cancels_rpc() {
    use hare_plugin_host::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
    use hare_plugin_host::client::JsonRpcClient;
    use hare_plugin_host::transport::codec::read_frame;
    use hare_plugin_protocol::jsonrpc::Message;
    use hare_plugin_protocol::methods::{cancel as cancel_methods, plugin as plugin_methods};
    use std::sync::atomic::AtomicUsize;
    use tokio::io::BufReader;

    /// 立即返回命中的快自定义路由测试桩（用于验证慢远端插件被隔离）。
    ///
    /// 仅限本测试函数内使用。
    struct FastCustomPlugin {
        /// 组件身份元数据。
        core: ComponentCore,
    }

    impl Configurable for FastCustomPlugin {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for FastCustomPlugin {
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

        async fn match_query(&self, _raw_query: &str, _keywords: &[String]) -> bool {
            true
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

    let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
    let (_p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
    let (req_tx, _req_rx) = tokio::sync::mpsc::channel(8);
    let (notif_tx, _notif_rx) = tokio::sync::mpsc::channel(8);
    let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

    let rpc_calls = Arc::new(AtomicUsize::new(0));
    let cancel_count = Arc::new(AtomicUsize::new(0));
    let rpc_calls_s = Arc::clone(&rpc_calls);
    let cancel_count_s = Arc::clone(&cancel_count);

    let server = crate::runtime::spawn(async move {
        let mut rx = BufReader::new(h2p_r);
        while let Ok(frame) = read_frame(&mut rx).await {
            match serde_json::from_slice::<Message>(&frame) {
                Ok(Message::Request(r)) if r.method == plugin_methods::MATCH_QUERY => {
                    rpc_calls_s.fetch_add(1, Ordering::SeqCst);
                }
                Ok(Message::Notification(n)) if n.method == cancel_methods::CANCEL_REQUEST => {
                    cancel_count_s.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
        }
    });

    let slow_meta = Arc::new(PluginMetadata {
        id: "com.example.slow_route".to_string(),
        name: "Slow Route".to_string(),
        version: "0.1.0".to_string(),
        description: String::new(),
        author: "test".to_string(),
        trigger_keywords: Vec::new(),
        trigger_description: None,
        supported_os: vec!["windows".to_string()],
        priority: 1,
        kind: PluginKind::ThirdParty,
        hotkey: None,
        icon: None,
        mode: PluginMode::Inline,
        match_rules: Vec::new(),
    });
    let slow_comp = Arc::new(RemoteComponent::new(
        "com.example.slow_route".to_string(),
        "Slow Route".to_string(),
        String::new(),
        ComponentType::Plugin,
        1,
        client.clone(),
        Vec::new(),
        serde_json::Value::Null,
        Vec::new(),
        true,
        RemoteComponentKind::Plugin {
            metadata: Arc::clone(&slow_meta),
            interaction_policy: RwLock::new(PanelInteraction::default()),
        },
    ));

    let fast_meta = Arc::new(PluginMetadata {
        id: "fast.sibling".to_string(),
        name: "Fast Sibling".to_string(),
        version: "0.1.0".to_string(),
        description: String::new(),
        author: "test".to_string(),
        trigger_keywords: Vec::new(),
        trigger_description: None,
        supported_os: vec!["windows".to_string()],
        priority: 20,
        kind: PluginKind::ThirdParty,
        hotkey: None,
        icon: None,
        mode: PluginMode::Inline,
        match_rules: Vec::new(),
    });
    let fast_plugin: Arc<dyn Plugin> = Arc::new(FastCustomPlugin {
        core: ComponentCore::new(
            "fast.sibling".to_string(),
            "Fast Sibling".to_string(),
            String::new(),
            ComponentType::Plugin,
            20,
        ),
    });

    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.register_plugin(slow_comp as Arc<dyn Plugin>, slow_meta, true);
    dispatcher.register_plugin(fast_plugin, fast_meta, true);

    for round in 1..=3 {
        let hit = dispatcher
            .locate_plugin("hello world")
            .await
            .expect("快插件应在慢远端插件超时时稳定命中");
        assert_eq!(hit.plugin_id, "fast.sibling");
        tokio::time::timeout(Duration::from_millis(200), async {
            while rpc_calls.load(Ordering::SeqCst) < round
                || cancel_count.load(Ordering::SeqCst) < round
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("每轮超时必须发出 match_query 与 $/cancelRequest");
    }

    assert!(
        dispatcher
            .trigger_circuit_breaker
            .is_open("com.example.slow_route"),
        "真实 RemoteComponent 连续 3 次 match_query 超时后必须触发熔断"
    );

    let start = Instant::now();
    let hit_4th = dispatcher
        .locate_plugin("hello world")
        .await
        .expect("熔断后第 4 次应跳过慢远端插件并命中快插件");
    let elapsed = start.elapsed();
    assert_eq!(hit_4th.plugin_id, "fast.sibling");
    assert!(
        elapsed < Duration::from_millis(15),
        "熔断跳过后应在 < 15ms 返回，实际: {:?}",
        elapsed
    );
    assert_eq!(
        rpc_calls.load(Ordering::SeqCst),
        3,
        "熔断后不应发起第 4 次 RPC"
    );

    client.close_transport();
    let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
}

/// 验证 `refresh_candidates()` 完成后自动向已启用的远端 `SearchEngine` / `ScoreBooster` 预同步 `CandidateIndex`，
/// 且随后搜索热路径不再触发额外 `plugin/sync_candidates`（仅传 `cacheVersion`）。
#[tokio::test]
async fn refresh_candidates_presyncs_remote_engine_and_booster() {
    use hare_plugin_api::{DataSource, ScoreBooster, ScoredCandidate, SearchEngine};
    use hare_plugin_host::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
    use hare_plugin_host::client::JsonRpcClient;
    use hare_plugin_host::transport::codec::{read_frame, write_frame};
    use hare_plugin_protocol::jsonrpc::{Message, Response};
    use hare_plugin_protocol::messages::{
        BoosterBoostParams, CalculateScoresParams, SyncCandidatesParams,
    };
    use hare_plugin_protocol::methods::plugin as plugin_methods;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncWriteExt, BufReader};

    struct TwoItemsDataSource {
        core: ComponentCore,
    }
    impl Configurable for TwoItemsDataSource {
        fn core(&self) -> &ComponentCore {
            &self.core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }
    #[async_trait]
    impl DataSource for TwoItemsDataSource {
        async fn fetch_candidates(&self) -> CachedCandidateData {
            let mut cache = CachedCandidateData::new();
            cache.add_candidate(SearchCandidate {
                id: 0,
                name: "AlphaApp".into(),
                icon: IconRequest::Data("data:image/png;base64,BIG".into()),
                target: ExecutionTarget::Path("C:\\alpha.exe".into()),
                keywords: vec!["alpha".into()],
                bias: 0.0,
                trigger_keywords: vec!["al".into()],
            });
            cache.add_candidate(SearchCandidate {
                id: 0,
                name: "BetaApp".into(),
                icon: IconRequest::Data("data:image/png;base64,BIG2".into()),
                target: ExecutionTarget::Path("C:\\beta.exe".into()),
                keywords: vec!["beta".into()],
                bias: 0.0,
                trigger_keywords: vec![],
            });
            cache
        }
    }

    let mut candidate_pipeline = CandidatePipeline::new();
    candidate_pipeline.add_source(Arc::new(TwoItemsDataSource {
        core: ComponentCore::new(
            "ds.two".into(),
            "Two".into(),
            String::new(),
            ComponentType::DataSource,
            0,
        ),
    }));

    // 远端 Engine 连接
    let (e_h2p_w, e_h2p_r) = tokio::io::duplex(16 * 1024);
    let (e_p2h_w, e_p2h_r) = tokio::io::duplex(16 * 1024);
    let (e_req_tx, _e_req_rx) = tokio::sync::mpsc::channel(8);
    let (e_notif_tx, _e_notif_rx) = tokio::sync::mpsc::channel(8);
    let engine_client = JsonRpcClient::new(BufReader::new(e_p2h_r), e_h2p_w, e_req_tx, e_notif_tx);

    // 远端 Booster 连接
    let (b_h2p_w, b_h2p_r) = tokio::io::duplex(16 * 1024);
    let (b_p2h_w_stream, b_p2h_r_stream) = tokio::io::duplex(16 * 1024);
    let (b_req_tx, _b_req_rx) = tokio::sync::mpsc::channel(8);
    let (b_notif_tx, _b_notif_rx) = tokio::sync::mpsc::channel(8);
    let booster_client = JsonRpcClient::new(
        BufReader::new(b_p2h_r_stream),
        b_h2p_w,
        b_req_tx,
        b_notif_tx,
    );

    let engine_sync_count = Arc::new(AtomicUsize::new(0));
    let booster_sync_count = Arc::new(AtomicUsize::new(0));
    let engine_sync_count_s = Arc::clone(&engine_sync_count);
    let booster_sync_count_s = Arc::clone(&booster_sync_count);

    let engine_server = crate::runtime::spawn(async move {
        let mut rx = BufReader::new(e_h2p_r);
        let mut tx = e_p2h_w;
        let mut synced_ver = 0u64;
        while let Ok(frame) = read_frame(&mut rx).await {
            let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            match req.method.as_str() {
                plugin_methods::SYNC_CANDIDATES => {
                    engine_sync_count_s.fetch_add(1, Ordering::SeqCst);
                    let p: SyncCandidatesParams =
                        hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                    assert_eq!(p.entries.len(), 2);
                    synced_ver = p.version;
                    write_frame(
                        &mut tx,
                        &serde_json::to_vec(&Response::ok(req.id, None)).unwrap(),
                    )
                    .await
                    .unwrap();
                    tx.flush().await.unwrap();
                }
                plugin_methods::CALCULATE_SCORES => {
                    let p: CalculateScoresParams =
                        hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                    assert_eq!(p.cache_version, synced_ver);
                    assert_eq!(p.query, "alpha");
                    let scored = vec![ScoredCandidate {
                        candidate_id: 1,
                        score: 30.0,
                        detailed_score: Vec::new(),
                    }];
                    write_frame(
                        &mut tx,
                        &serde_json::to_vec(&Response::with_result(req.id, &scored).unwrap())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                    tx.flush().await.unwrap();
                }
                other => panic!("unexpected engine RPC: {other}"),
            }
        }
    });

    let booster_server = crate::runtime::spawn(async move {
        let mut rx = BufReader::new(b_h2p_r);
        let mut tx = b_p2h_w_stream;
        let mut synced_ver = 0u64;
        while let Ok(frame) = read_frame(&mut rx).await {
            let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected Request, got {other:?}"),
            };
            match req.method.as_str() {
                plugin_methods::SYNC_CANDIDATES => {
                    booster_sync_count_s.fetch_add(1, Ordering::SeqCst);
                    let p: SyncCandidatesParams =
                        hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                    assert_eq!(p.entries.len(), 2);
                    synced_ver = p.version;
                    write_frame(
                        &mut tx,
                        &serde_json::to_vec(&Response::ok(req.id, None)).unwrap(),
                    )
                    .await
                    .unwrap();
                    tx.flush().await.unwrap();
                }
                plugin_methods::BOOSTER_BOOST => {
                    let p: BoosterBoostParams =
                        hare_plugin_protocol::parse_raw(req.params.as_deref()).unwrap();
                    assert_eq!(p.cache_version, synced_ver);
                    let mut boosted = p.scored;
                    for s in &mut boosted {
                        s.score += 5.0;
                    }
                    write_frame(
                        &mut tx,
                        &serde_json::to_vec(&Response::with_result(req.id, &boosted).unwrap())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                    tx.flush().await.unwrap();
                }
                other => panic!("unexpected booster RPC: {other}"),
            }
        }
    });

    let remote_engine = Arc::new(RemoteComponent::new(
        "remote.engine".into(),
        "Remote Engine".into(),
        String::new(),
        ComponentType::SearchEngine,
        0,
        Arc::clone(&engine_client),
        Vec::new(),
        serde_json::Value::Null,
        Vec::new(),
        true,
        RemoteComponentKind::SearchEngine,
    ));
    let remote_booster = Arc::new(RemoteComponent::new(
        "remote.booster".into(),
        "Remote Booster".into(),
        String::new(),
        ComponentType::ScoreBooster,
        0,
        Arc::clone(&booster_client),
        Vec::new(),
        serde_json::Value::Null,
        Vec::new(),
        true,
        RemoteComponentKind::ScoreBooster,
    ));

    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_candidate_pipeline(candidate_pipeline);
    dispatcher.set_search_pipeline(SearchPipeline::new(
        remote_engine as Arc<dyn SearchEngine>,
        vec![remote_booster as Arc<dyn ScoreBooster>],
        10,
    ));

    dispatcher.refresh_candidates().await;
    assert_eq!(engine_sync_count.load(Ordering::SeqCst), 1);
    assert_eq!(booster_sync_count.load(Ordering::SeqCst), 1);

    let scored = dispatcher.debug_search("alpha").await;
    assert_eq!(scored.len(), 1);
    assert_eq!(scored[0].candidate_id, 1);
    assert_eq!(scored[0].score, 35.0);
    assert_eq!(engine_sync_count.load(Ordering::SeqCst), 1);
    assert_eq!(booster_sync_count.load(Ordering::SeqCst), 1);

    engine_client.close_transport();
    booster_client.close_transport();
    let _ = tokio::time::timeout(Duration::from_secs(1), engine_server).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), booster_server).await;
}

/// 隐藏确认后置条件复位：
/// 1. 确认执行完成后代际与查询版本均未变化 → 正确复位至 `HostView::None` 并推送会话事件；
/// 2. 期间产生同代际新查询或新一轮唤醒（`on_search_bar_wake`） → 拒绝复位，保留新会话与新快照；
/// 3. 锁入插件会话确认完成后条件复位 → 解除 `Locked` 状态，后续查询恢复默认搜索。
#[tokio::test]
async fn reset_session_if_unchanged_resets_after_confirm_and_preserves_newer_wake_or_query() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    let executed = Arc::new(Mutex::new(Vec::new()));
    dispatcher.register_executor(Arc::new(RecordingExecutor::new(executed.clone(), false)));
    let candidate_id = seed_app_candidate(&dispatcher);
    let emitted = Arc::new(Mutex::new(Vec::<SessionStateEvent>::new()));
    let emitted_cb = emitted.clone();
    dispatcher.set_session_emitter(Arc::new(move |event| {
        emitted_cb.lock().push(event);
    }));

    // 1. 常规搜索 → 确认执行 → 条件复位成功
    let routed = dispatcher
        .route_query_ui(
            "rsu-1",
            &Query {
                id: "rsu-1".to_string(),
                raw_query: "app".to_string(),
                search_term: "app".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .expect("初始搜索成功");
    let pre_rev = dispatcher.current_query_revision();
    let candidate_gen = dispatcher.get_candidates_generation();
    let confirmed = dispatcher
        .route_confirm(
            "rsu-confirm-1",
            ConfirmRequest::Candidate {
                candidate_id,
                action_id: ACTION_EXECUTE.to_string(),
                query_text: "app".to_string(),
                user_args: Vec::new(),
                generation: routed.generation,
                candidate_generation: candidate_gen,
            },
        )
        .await
        .expect("隐藏确认必须命中活跃会话并执行成功");
    assert_eq!(confirmed.outcome, ConfirmOutcome::Executed);
    assert_eq!(*executed.lock(), vec![ACTION_EXECUTE.to_string()]);
    assert!(dispatcher.reset_session_if_unchanged(routed.generation, pre_rev));
    assert!(dispatcher.current_session().owner.is_ended());
    assert!(
        !dispatcher.reset_session_if_unchanged(routed.generation, pre_rev),
        "已结束会话再次条件复位必须幂等返回 false"
    );
    assert!(matches!(
        emitted.lock().last(),
        Some(SessionStateEvent::Host {
            generation,
            view: HostView::None,
        }) if *generation == routed.generation + 1
    ));

    // 2. 同代际并发新查询：generation 相同但 query_revision 已推进，旧确认收尾不得复位新会话
    let r_first = dispatcher
        .route_query_ui(
            "rsu-2",
            &Query {
                id: "rsu-2".to_string(),
                raw_query: "first".to_string(),
                search_term: "first".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .expect("首次查询成功");
    let rev_first = dispatcher.current_query_revision();
    let r_second = dispatcher
        .route_query_ui(
            "rsu-3",
            &Query {
                id: "rsu-3".to_string(),
                raw_query: "second".to_string(),
                search_term: "second".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .expect("第二次查询成功");
    assert_eq!(r_second.generation, r_first.generation);
    assert!(
        !dispatcher.reset_session_if_unchanged(r_first.generation, rev_first),
        "新查询已推进 query_revision，旧确认不得复位当前会话"
    );
    assert_eq!(dispatcher.current_view_str(), "search");

    // 3. 并发重新唤起（on_search_bar_wake）：推进 query_revision，阻止旧确认清空新会话与新参数快照
    let rev_before_wake = dispatcher.current_query_revision();
    dispatcher
        .on_search_bar_wake()
        .await
        .expect("搜索栏唤醒成功");
    assert!(
        dispatcher.current_query_revision() > rev_before_wake,
        "on_search_bar_wake 必须推进 query_revision"
    );
    assert!(
        !dispatcher.reset_session_if_unchanged(r_second.generation, rev_before_wake),
        "新唤醒后旧确认收尾不得复位会话"
    );
    assert_eq!(dispatcher.current_view_str(), "search");

    // 4. 锁入插件会话确认后条件复位：彻底退出 Locked 归属
    let locked_plugin = Arc::new(TriggerStubPlugin::with_trigger_and_id("lk", "test.locked"));
    dispatcher.register_plugin(locked_plugin.clone(), locked_plugin.metadata_arc(), true);
    dispatcher.deliver_plugin_session(
        PluginIdentity {
            plugin_id: "test.locked".to_string(),
            view: PluginView::Panel,
            input_match: Some(InputMatch::Locked {
                plugin_name: "Locked".to_string(),
            }),
        },
        None,
    );
    assert!(dispatcher.is_locked_session());
    let locked_gen = dispatcher.current_generation();
    let locked_rev = dispatcher.current_query_revision();
    assert!(dispatcher.reset_session_if_unchanged(locked_gen, locked_rev));
    assert!(!dispatcher.is_locked_session());
    assert!(dispatcher.current_session().owner.is_ended());
}

/// 确认带模板参数的候选项进入 `ParamPanel` 时必须推进 `query_revision`，
/// 使此前已分配门控的在途 UI 查询作废，不得在迟到返回时覆写参数面板会话投影。
#[tokio::test]
async fn enter_param_panel_advances_query_revision_to_invalidate_stale_queries() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));

    let mut cache = CachedCandidateData::new();
    cache.add_candidate(SearchCandidate {
        id: 0,
        name: "参数命令".to_string(),
        icon: IconRequest::Path(String::new()),
        target: ExecutionTarget::Command("cmd /c echo {} {}".to_string()),
        keywords: Vec::new(),
        bias: 0.0,
        trigger_keywords: Vec::new(),
    });
    let candidate_id = cache.get_candidates()[0].id;
    dispatcher.set_cached_candidates(cache);

    let routed = dispatcher
        .route_query_ui(
            "epp-1",
            &Query {
                id: "epp-1".to_string(),
                raw_query: "echo".to_string(),
                search_term: "echo".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .expect("初始搜索成功");

    // 模拟在用户按下确认前已有一条尚未返回的在途查询持有门控。
    let inflight_gate = dispatcher.next_gate();
    let rev_before = dispatcher.current_query_revision();
    let candidate_gen = dispatcher.get_candidates_generation();

    let confirmed = dispatcher
        .route_confirm(
            "epp-confirm",
            ConfirmRequest::Candidate {
                candidate_id,
                action_id: ACTION_EXECUTE.to_string(),
                query_text: "echo".to_string(),
                user_args: Vec::new(),
                generation: routed.generation,
                candidate_generation: candidate_gen,
            },
        )
        .await
        .expect("带参候选确认应引导进入参数面板");

    assert_eq!(
        confirmed.outcome,
        ConfirmOutcome::EnterParamPanel {
            candidate_id,
            user_arg_count: 2,
        }
    );
    assert_eq!(dispatcher.current_view_str(), "param_panel");
    assert!(
        dispatcher.current_query_revision() > rev_before,
        "进入 ParamPanel 必须推进 query_revision"
    );
    assert!(
        !inflight_gate.is_current(),
        "进入 ParamPanel 之前分配的在途查询门控必须立即失效"
    );
}

/// 候选项缓存刷新后携带旧 `candidate_generation` 确认带参候选项，必须在进入 `ParamPanel` 前立即拒绝，
/// 不得因未校验世代而进入错误候选项的参数面板。
#[tokio::test]
async fn route_confirm_rejects_stale_candidate_generation_before_entering_param_panel() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    dispatcher.set_host_api(test_host_api());
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));

    let mut cache = CachedCandidateData::new();
    cache.add_candidate(SearchCandidate {
        id: 0,
        name: "参数命令".to_string(),
        icon: IconRequest::Path(String::new()),
        target: ExecutionTarget::Command("cmd /c echo {} {}".to_string()),
        keywords: Vec::new(),
        bias: 0.0,
        trigger_keywords: Vec::new(),
    });
    let candidate_id = cache.get_candidates()[0].id;
    // `candidate_generation == 0` 表示未指定世代（跳过校验），因此先推进到有效非零世代再模拟过期刷新。
    cache.bump_generation();
    let stale_candidate_gen = cache.generation();
    cache.bump_generation();
    dispatcher.set_cached_candidates(cache);

    let routed = dispatcher
        .route_query_ui(
            "stale-gen-1",
            &Query {
                id: "stale-gen-1".to_string(),
                raw_query: "echo".to_string(),
                search_term: "echo".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .expect("初始搜索成功");

    let err = dispatcher
        .route_confirm(
            "stale-gen-confirm",
            ConfirmRequest::Candidate {
                candidate_id,
                action_id: ACTION_EXECUTE.to_string(),
                query_text: "echo".to_string(),
                user_args: Vec::new(),
                generation: routed.generation,
                candidate_generation: stale_candidate_gen,
            },
        )
        .await
        .expect_err("过期 candidate_generation 必须在进入 ParamPanel 前被拒绝");

    assert!(
        matches!(err, SessionDispatcherError::ExecutionError(ref msg) if msg.contains("候选缓存已刷新")),
        "期望候选缓存刷新错误，实际: {err:?}"
    );
    assert_eq!(
        dispatcher.current_view_str(),
        "search",
        "被拒绝的过期确认绝不可把会话切入 param_panel"
    );
}

/// 禁用或注销插件必须推进 `query_revision`，且 `deliver_plugin_session_gated` 在锁内复核门控与启用态，
/// 阻止在途查询或热键唤醒为已禁用/注销的插件复活会话。
#[tokio::test]
async fn disable_or_unregister_plugin_invalidates_query_revision_and_blocks_gated_session_entry() {
    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let plugin = Arc::new(TriggerStubPlugin::with_trigger_and_id("tp", "test.gated"));
    dispatcher.register_plugin(plugin.clone(), plugin.metadata_arc(), true);

    // 1. 禁用插件推进 query_revision 并令在途门控失效
    let gate_before_disable = dispatcher.next_gate();
    let rev_before_disable = dispatcher.current_query_revision();
    dispatcher.set_plugin_enabled("test.gated", false);
    assert!(dispatcher.current_query_revision() > rev_before_disable);
    assert!(!gate_before_disable.is_current());

    // 即使重新拿到新门控，禁用状态下 deliver_plugin_session_gated 也必须返回 None 且不改会话
    let fresh_gate = dispatcher.next_gate();
    let denied = dispatcher.deliver_plugin_session_gated(
        PluginIdentity {
            plugin_id: "test.gated".to_string(),
            view: PluginView::Panel,
            input_match: None,
        },
        None,
        &fresh_gate,
        None,
    );
    assert!(denied.is_none(), "已禁用插件不得通过锁内门控进入插件会话");
    assert!(dispatcher.current_session().owner.is_ended());

    // 2. 重新启用后，用已过期的 gate 仍会被拒绝；当前 gate 成功提交并返回权威代际
    dispatcher.set_plugin_enabled("test.gated", true);
    let stale_gate = dispatcher.next_gate();
    let current_gate = dispatcher.next_gate();
    assert!(
        dispatcher
            .deliver_plugin_session_gated(
                PluginIdentity {
                    plugin_id: "test.gated".to_string(),
                    view: PluginView::Panel,
                    input_match: None,
                },
                None,
                &stale_gate,
                None,
            )
            .is_none(),
        "过期门控必须被锁内拒绝"
    );
    let committed = dispatcher
        .deliver_plugin_session_gated(
            PluginIdentity {
                plugin_id: "test.gated".to_string(),
                view: PluginView::Panel,
                input_match: None,
            },
            None,
            &current_gate,
            None,
        )
        .expect("启用且门控最新时应成功进入插件会话");
    assert_eq!(committed, dispatcher.current_generation());

    // 3. 注销插件推进 query_revision 并结束归属会话
    let gate_before_unreg = dispatcher.next_gate();
    let rev_before_unreg = dispatcher.current_query_revision();
    dispatcher.unregister_plugin("test.gated");
    assert!(dispatcher.current_query_revision() > rev_before_unreg);
    assert!(!gate_before_unreg.is_current());
    assert!(dispatcher.current_session().owner.is_ended());
}

/// Review Focus #5：`{selection}` 消费者门控必须在无静态 `{selection}` 候选且无启用态
/// `PluginPermission::Clipboard` 第三方插件时跳过 `selection_provider`（调用次数为 0），
/// 并在存在任一消费者时准确放行（调用次数为 1）。
#[tokio::test]
async fn capture_parameter_snapshot_skips_selection_provider_when_no_consumer_and_enables_for_clipboard_plugin()
 {
    use crate::core::config::event::PluginBundle;
    use hare_plugin_api::services::parameter::provider::{ProviderError, SystemParameterProvider};
    use hare_plugin_protocol::PluginPermission;
    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;

    /// 计数型参数提供器：统计 `get_value` 被宿主实际调用的次数并返回固定值。
    struct CountingProvider {
        /// 累计调用次数。
        calls: Arc<AtomicUsize>,
        /// 返回的固定字符串值。
        value: String,
    }

    #[async_trait]
    impl SystemParameterProvider for CountingProvider {
        async fn get_value(&self) -> Result<String, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.value.clone())
        }
    }

    let sel_calls = Arc::new(AtomicUsize::new(0));
    let clip_calls = Arc::new(AtomicUsize::new(0));
    let mut platform = mock_platform_services();
    platform.theme_provider = Arc::new(StubThemeProvider);
    platform.selection_provider = Arc::new(CountingProvider {
        calls: Arc::clone(&sel_calls),
        value: "selected-text".to_string(),
    });
    platform.clipboard_provider = Arc::new(CountingProvider {
        calls: Arc::clone(&clip_calls),
        value: "clipboard-text".to_string(),
    });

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
            .expect("构建测试 HostApi 失败"),
    );

    let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
    dispatcher.set_host_api(Arc::clone(&host_api));

    // 1. 既无含 `{selection}` 的静态候选，也无带 Clipboard 权限的第三方插件 → 跳过 selection_provider
    let mut plain_cache = CachedCandidateData::new();
    plain_cache.add_candidate(SearchCandidate {
        id: 0,
        name: "Notepad".into(),
        icon: IconRequest::Data(String::new()),
        target: ExecutionTarget::Command("notepad.exe {clip}".into()),
        keywords: vec!["notepad".into()],
        bias: 0.0,
        trigger_keywords: vec![],
    });
    dispatcher.set_cached_candidates(plain_cache);
    dispatcher
        .on_search_bar_wake()
        .await
        .expect("on_search_bar_wake 应成功");
    assert_eq!(
        sel_calls.load(Ordering::SeqCst),
        0,
        "无 selection 消费者时必须跳过 selection_provider"
    );
    assert_eq!(clip_calls.load(Ordering::SeqCst), 1);

    // 2. 引入静态 `{selection}` 候选后 → 放行 selection_provider（调用次数 +1）
    let mut sel_cache = CachedCandidateData::new();
    sel_cache.add_candidate(SearchCandidate {
        id: 0,
        name: "Translate Selection".into(),
        icon: IconRequest::Data(String::new()),
        target: ExecutionTarget::Command("translate {selection}".into()),
        keywords: vec!["translate".into()],
        bias: 0.0,
        trigger_keywords: vec![],
    });
    dispatcher.set_cached_candidates(sel_cache);
    dispatcher
        .on_search_bar_wake()
        .await
        .expect("on_search_bar_wake 应成功");
    assert_eq!(
        sel_calls.load(Ordering::SeqCst),
        1,
        "存在含 {{selection}} 的静态候选时必须采集 selection"
    );

    // 移除静态 `{selection}` 候选后再次跳过
    dispatcher.set_cached_candidates(CachedCandidateData::new());
    dispatcher
        .on_search_bar_wake()
        .await
        .expect("on_search_bar_wake 应成功");
    assert_eq!(sel_calls.load(Ordering::SeqCst), 1);

    // 3. 注册具备 `PluginPermission::Clipboard` 权限的第三方插件 → 放行 selection_provider
    let mut clip_plugin = PanelStubPlugin::new();
    clip_plugin.metadata.id = "com.example.clip-panel".into();
    clip_plugin.metadata.kind = PluginKind::ThirdParty;
    clip_plugin.core = ComponentCore::new(
        "com.example.clip-panel".into(),
        "Clip Panel".into(),
        String::new(),
        ComponentType::Plugin,
        0,
    );
    let clip_plugin = Arc::new(clip_plugin);
    let bundle = PluginBundle {
        plugin_id: "com.example.clip-panel".into(),
        metadata: clip_plugin.metadata_arc(),
        configurables: vec![clip_plugin.clone()],
        data_sources: vec![],
        action_executors: vec![],
        search_engines: vec![],
        score_boosters: vec![],
        keyword_optimizers: vec![],
        keyword_injectors: vec![],
        plugins: vec![clip_plugin.clone()],
        permissions: HashSet::from([PluginPermission::Clipboard]),
    };
    dispatcher
        .handle_config_event(&ConfigEvent::PluginRegistered {
            bundle: bundle.clone(),
            ack: None,
        })
        .await;

    dispatcher
        .on_search_bar_wake()
        .await
        .expect("存在带 Clipboard 权限的第三方插件时唤醒应采集 selection");
    assert_eq!(sel_calls.load(Ordering::SeqCst), 2);

    // 热键唤醒带 Clipboard 权限的第三方插件应采集 selection（+1 → 3）
    dispatcher
        .wake_plugin("com.example.clip-panel")
        .await
        .expect("唤醒带 Clipboard 权限的第三方插件应成功");
    assert_eq!(sel_calls.load(Ordering::SeqCst), 3);

    // 禁用该插件后，on_search_bar_wake 必须恢复跳过 selection_provider（保持 3）
    dispatcher.set_plugin_enabled("com.example.clip-panel", false);
    dispatcher
        .on_search_bar_wake()
        .await
        .expect("禁用插件后唤醒应成功");
    assert_eq!(
        sel_calls.load(Ordering::SeqCst),
        3,
        "禁用带 Clipboard 权限的第三方插件后必须重新关闭 selection 采集"
    );

    // 卸载该插件并注册不带 Clipboard 权限的第三方插件：始终跳过 selection_provider（保持 3）
    dispatcher
        .handle_config_event(&ConfigEvent::PluginUnregistered(bundle))
        .await;
    let mut no_clip_plugin = PanelStubPlugin::new();
    no_clip_plugin.metadata.id = "com.example.noclip-panel".into();
    no_clip_plugin.metadata.kind = PluginKind::ThirdParty;
    no_clip_plugin.core = ComponentCore::new(
        "com.example.noclip-panel".into(),
        "NoClip Panel".into(),
        String::new(),
        ComponentType::Plugin,
        0,
    );
    let no_clip_plugin = Arc::new(no_clip_plugin);
    let no_clip_bundle = PluginBundle {
        plugin_id: "com.example.noclip-panel".into(),
        metadata: no_clip_plugin.metadata_arc(),
        configurables: vec![no_clip_plugin.clone()],
        data_sources: vec![],
        action_executors: vec![],
        search_engines: vec![],
        score_boosters: vec![],
        keyword_optimizers: vec![],
        keyword_injectors: vec![],
        plugins: vec![no_clip_plugin],
        permissions: HashSet::new(),
    };
    dispatcher
        .handle_config_event(&ConfigEvent::PluginRegistered {
            bundle: no_clip_bundle,
            ack: None,
        })
        .await;
    dispatcher
        .on_search_bar_wake()
        .await
        .expect("无 Clipboard 权限第三方插件唤醒应跳过 selection");
    assert_eq!(sel_calls.load(Ordering::SeqCst), 3);
    dispatcher
        .wake_plugin("com.example.noclip-panel")
        .await
        .expect("唤醒无 Clipboard 权限的第三方插件应跳过 selection");
    assert_eq!(sel_calls.load(Ordering::SeqCst), 3);

    // 4. Inline 动态触发确认（EnterSession）：仅当目标插件是持 Clipboard 权限的第三方插件时才采集 selection
    dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
    let mut inline_noclip = SmartTriggerStubPlugin::new(
        "com.example.inline-noclip",
        "无权限行内",
        PluginMode::Inline,
    );
    inline_noclip.metadata.kind = PluginKind::ThirdParty;
    inline_noclip.metadata.match_rules = vec![MatchRule::Regex {
        id: "r1".into(),
        label: "无权限 {input}".into(),
        description: None,
        pattern: r"^noclip$".into(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let inline_noclip = Arc::new(inline_noclip);
    let inline_noclip_bundle = PluginBundle {
        plugin_id: "com.example.inline-noclip".into(),
        metadata: inline_noclip.metadata_arc(),
        configurables: vec![inline_noclip.clone()],
        data_sources: vec![],
        action_executors: vec![],
        search_engines: vec![],
        score_boosters: vec![],
        keyword_optimizers: vec![],
        keyword_injectors: vec![],
        plugins: vec![inline_noclip],
        permissions: HashSet::new(),
    };
    dispatcher
        .handle_config_event(&ConfigEvent::PluginRegistered {
            bundle: inline_noclip_bundle,
            ack: None,
        })
        .await;
    let routed_noclip = dispatcher
        .route_query_ui(
            "t-noclip",
            &Query {
                id: "t-noclip".into(),
                raw_query: "noclip".into(),
                search_term: "noclip".into(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .expect("路由应命中无权限行内插件");
    dispatcher
        .route_confirm(
            "c-noclip",
            ConfirmRequest::PluginTrigger {
                plugin_id: "com.example.inline-noclip".into(),
                rule_id: "r1".into(),
                action_id: "enter_session".into(),
                raw_query: "noclip".into(),
                generation: routed_noclip.generation,
            },
        )
        .await
        .expect("确认进入无权限行内插件会话应成功");
    assert_eq!(
        sel_calls.load(Ordering::SeqCst),
        3,
        "无 Clipboard 权限第三方插件锁入会话必须跳过 selection_provider"
    );
    dispatcher.reset_session(true);

    let mut inline_clip =
        SmartTriggerStubPlugin::new("com.example.inline-clip", "有权限行内", PluginMode::Inline);
    inline_clip.metadata.kind = PluginKind::ThirdParty;
    inline_clip.metadata.match_rules = vec![MatchRule::Regex {
        id: "r1".into(),
        label: "有权限 {input}".into(),
        description: None,
        pattern: r"^withclip$".into(),
        ambiguous: false,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let inline_clip = Arc::new(inline_clip);
    let inline_clip_bundle = PluginBundle {
        plugin_id: "com.example.inline-clip".into(),
        metadata: inline_clip.metadata_arc(),
        configurables: vec![inline_clip.clone()],
        data_sources: vec![],
        action_executors: vec![],
        search_engines: vec![],
        score_boosters: vec![],
        keyword_optimizers: vec![],
        keyword_injectors: vec![],
        plugins: vec![inline_clip],
        permissions: HashSet::from([PluginPermission::Clipboard]),
    };
    dispatcher
        .handle_config_event(&ConfigEvent::PluginRegistered {
            bundle: inline_clip_bundle.clone(),
            ack: None,
        })
        .await;
    let routed_clip = dispatcher
        .route_query_ui(
            "t-withclip",
            &Query {
                id: "t-withclip".into(),
                raw_query: "withclip".into(),
                search_term: "withclip".into(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .expect("路由应命中有权限行内插件");
    dispatcher
        .route_confirm(
            "c-withclip",
            ConfirmRequest::PluginTrigger {
                plugin_id: "com.example.inline-clip".into(),
                rule_id: "r1".into(),
                action_id: "enter_session".into(),
                raw_query: "withclip".into(),
                generation: routed_clip.generation,
            },
        )
        .await
        .expect("确认进入带 Clipboard 权限行内插件会话应成功");
    assert_eq!(
        sel_calls.load(Ordering::SeqCst),
        4,
        "带 Clipboard 权限的第三方行内插件锁入会话必须采集 selection"
    );
    dispatcher.reset_session(true);
    dispatcher
        .handle_config_event(&ConfigEvent::PluginUnregistered(inline_clip_bundle))
        .await;

    // 5. 当 selection_provider 声明 shares_clipboard_source() == true（模拟 Linux 剪贴板回退）时，
    //    HostApi::capture_parameter_snapshot_with(true) 仅调用一次 clipboard_provider，0 次 selection_provider，
    //    并同时填充 "clipboard" 与 "selection" 字段。
    /// 模拟 Linux 剪贴板复用型 `{selection}` 提供器（仅限本测试函数内使用）。
    struct SharedClipboardSelectionStub {
        /// 累计 `get_value` 调用次数（应保持 0）。
        calls: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl SystemParameterProvider for SharedClipboardSelectionStub {
        async fn get_value(&self) -> Result<String, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("should-not-be-called".to_string())
        }
        fn shares_clipboard_source(&self) -> bool {
            true
        }
    }

    let linux_clip_calls = Arc::new(AtomicUsize::new(0));
    let linux_sel_calls = Arc::new(AtomicUsize::new(0));
    let mut linux_platform = mock_platform_services();
    linux_platform.theme_provider = Arc::new(StubThemeProvider);
    linux_platform.clipboard_provider = Arc::new(CountingProvider {
        calls: Arc::clone(&linux_clip_calls),
        value: "shared-clip-value".to_string(),
    });
    linux_platform.selection_provider = Arc::new(SharedClipboardSelectionStub {
        calls: Arc::clone(&linux_sel_calls),
    });
    let linux_host_api = HostApi::builder("mock_icons".to_string())
        .platform(linux_platform)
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
        .expect("构建 Linux 模拟 HostApi 失败");

    let snap = linux_host_api.capture_parameter_snapshot_with(true).await;
    assert_eq!(linux_clip_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        linux_sel_calls.load(Ordering::SeqCst),
        0,
        "shares_clipboard_source == true 时不得二次读取剪贴板"
    );
    assert_eq!(snap.get("clipboard"), "shared-clip-value");
    assert_eq!(snap.get("selection"), "shared-clip-value");
}

/// Phase-2 Top-K 高亮接线测试：匹配的静态候选返回非空 `title_highlights`，
/// 仅靠偏置浮出的未匹配静态候选与动态触发项均不会 panic 且不生成脏高亮。
#[tokio::test]
async fn default_search_populates_title_highlights_for_top_k_static_items_only() {
    use crate::plugin_framework::highlight::highlight_folded_or_pinyin;
    use hare_plugin_api::{HighlightSpan, ScoredCandidate, SearchEngine};

    /// 模拟带高亮能力的搜索引擎桩（仅限本测试函数内使用，遵守分层规范不引入 `builtin_plugin`）。
    struct HighlightStubEngine {
        /// 组件身份核心。
        core: ComponentCore,
    }

    impl Configurable for HighlightStubEngine {
        fn core(&self) -> &ComponentCore {
            &self.core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl SearchEngine for HighlightStubEngine {
        async fn calculate_scores(
            &self,
            index: &hare_plugin_api::CandidateIndex,
            query: &str,
        ) -> Vec<ScoredCandidate> {
            index
                .entries
                .iter()
                .map(|entry| {
                    let matched = entry
                        .keywords
                        .iter()
                        .any(|kw| kw.to_lowercase().contains(&query.to_lowercase()));
                    ScoredCandidate {
                        candidate_id: entry.id,
                        score: if matched {
                            100.0 + entry.bias
                        } else {
                            entry.bias
                        },
                        detailed_score: Vec::new(),
                    }
                })
                .collect()
        }

        fn highlight_title(&self, title: &str, query: &str) -> Vec<HighlightSpan> {
            highlight_folded_or_pinyin(title, query)
        }
    }

    let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
    let mut cache = CachedCandidateData::new();
    cache.add_candidate(SearchCandidate {
        id: 0,
        name: "Visual Studio Code".to_string(),
        icon: IconRequest::Path(String::new()),
        target: ExecutionTarget::Path("C:\\vscode.exe".to_string()),
        keywords: vec!["visual studio code".to_string()],
        bias: 0.0,
        trigger_keywords: Vec::new(),
    });
    cache.add_candidate(SearchCandidate {
        id: 0,
        name: "Unrelated High Bias".to_string(),
        icon: IconRequest::Path(String::new()),
        target: ExecutionTarget::Path("C:\\bias.exe".to_string()),
        keywords: vec!["unrelated".to_string()],
        bias: 50.0,
        trigger_keywords: Vec::new(),
    });
    *dispatcher.cached_candidates.write() = Arc::new(cache);

    let engine: Arc<dyn SearchEngine> = Arc::new(HighlightStubEngine {
        core: ComponentCore::new(
            "highlight-stub-engine".to_string(),
            "HighlightStub".to_string(),
            String::new(),
            ComponentType::SearchEngine,
            0,
        ),
    });
    dispatcher.set_search_pipeline(SearchPipeline::new(engine, Vec::new(), 10));

    let mut dynamic_plugin =
        SmartTriggerStubPlugin::new("test.dynamic-hl", "DynamicHL", PluginMode::Inline);
    dynamic_plugin.metadata.match_rules = vec![MatchRule::Regex {
        id: "rule".to_string(),
        label: "Dynamic Result".to_string(),
        description: Some("dynamic".to_string()),
        pattern: "^studio$".to_string(),
        ambiguous: true,
        min_length: 1,
        max_length: 64,
        refine: RefineMode::None,
    }];
    let dynamic_plugin = Arc::new(dynamic_plugin);
    dispatcher.register_plugin(dynamic_plugin.clone(), dynamic_plugin.metadata_arc(), true);

    let routed = dispatcher
        .route_query_ui(
            "trace-hl",
            &Query {
                id: "q-hl".to_string(),
                raw_query: "studio".to_string(),
                search_term: "studio".to_string(),
                confirm: false,
                is_paste: false,
            },
        )
        .await
        .expect("查询应成功");

    let QueryResponse::List { results } = routed.response else {
        panic!("预期返回列表响应");
    };
    let vscode = results
        .iter()
        .find(|item| item.title == "Visual Studio Code")
        .expect("应包含 Visual Studio Code");
    assert_eq!(vscode.title_highlights.len(), 1);
    let span = vscode.title_highlights[0];
    assert_eq!(
        &vscode.title[span.start as usize..span.end as usize],
        "Studio"
    );
    assert!(vscode.subtitle_highlights.is_empty());

    let unmatched = results
        .iter()
        .find(|item| item.title == "Unrelated High Bias")
        .expect("应包含未匹配的高偏置静态候选 Unrelated High Bias");
    assert!(unmatched.title_highlights.is_empty());
    assert!(unmatched.subtitle_highlights.is_empty());

    let dynamic = results
        .iter()
        .find(|item| item.plugin_trigger.is_some())
        .expect("应包含动态触发结果行");
    assert!(dynamic.title_highlights.is_empty());
    assert!(dynamic.subtitle_highlights.is_empty());
}
