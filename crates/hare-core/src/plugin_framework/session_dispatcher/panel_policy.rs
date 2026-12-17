//! 面板策略与热路径设置缓存子模块：内置面板策略、面板热键裁决、面板类型规范化、动作快捷键覆写及配置缓存刷新。

use hare_plugin_api::{
    keyword_trigger_match, PluginInfo, PluginKind, PluginRuntimeState, QueryResponse,
};
use serde_json::Value;
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing::warn;

use super::super::panel_hotkey::{canonicalize_window_hotkey, resolve_window_local_panel_hotkey};
use super::SessionDispatcher;
use crate::core::action_ids::{
    ACTION_ACTIVATE_WINDOW, ACTION_EXECUTE_ADMIN, ACTION_FILE_SEARCH_COPY_PATH,
    ACTION_FILE_SEARCH_REVEAL, ACTION_FILE_SEARCH_RUN_AS_ADMIN, ACTION_OPEN_FOLDER,
};
use crate::core::config::{
    settings_to_action_hotkeys, ActionHotkeys, GeneralSettings, HotkeySettings,
    WindowBehaviorSettings, GENERAL_CONFIG_ID, HOTKEY_CONFIG_ID, WINDOW_BEHAVIOR_CONFIG_ID,
};
use crate::core::session_state::{InputMatch, PluginIdentity, PluginView, SessionOwner};

/// 内置面板初始占位载荷回调函数类型。
///
/// 接收进入会话时的初始输入文本，返回两阶段锁入 0ms 占位面板 JSON 数据。
pub type InitialPlaceholderFn = Arc<dyn Fn(&str) -> Value + Send + Sync>;

/// 内置面板加载态判定谓词类型。
///
/// 接收剥离触发词后的有效查询文本，返回当前输入是否允许显示加载指示器。
pub type LoadingPredicateFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// 内置插件面板策略 —— 由 L4 内置插件自声明并随 `BuiltinPluginSpec` 注入 L3 `SessionDispatcher`。
///
/// 使用范围：定义于 `hare_core::plugin_framework::session_dispatcher::panel_policy`，
/// 仅限内置插件工厂构建、经 `register_builtin_plugin` 登记到 `SessionDispatcher` 并在路由/确认/加载查询中消费；
/// 绝不进入公共 `hare-plugin-api` crate，也不在 L3 或视图层硬编码插件 ID。
#[derive(Clone, Default)]
pub struct BuiltinPanelPolicy {
    /// 两阶段行内锁入时生成 0ms 占位面板数据的回调；`None` 表示无预设占位数据（`Value::Null`）。
    pub initial_placeholder: Option<InitialPlaceholderFn>,
    /// 行内面板异步加载态判定谓词；`None` 表示不展示加载指示器（恒返回 `false`）。
    pub loading_predicate: Option<LoadingPredicateFn>,
    /// 动作快捷键配置变更后是否立即重查刷新行内列表（如 `file-search`）。
    pub refresh_on_hotkey_change: bool,
}

impl fmt::Debug for BuiltinPanelPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuiltinPanelPolicy")
            .field(
                "has_initial_placeholder",
                &self.initial_placeholder.is_some(),
            )
            .field("has_loading_predicate", &self.loading_predicate.is_some())
            .field("refresh_on_hotkey_change", &self.refresh_on_hotkey_change)
            .finish()
    }
}

impl SessionDispatcher {
    /// 在当前已注册且启用的 `Panel` 插件中，按确定性冲突裁决规则解析命中的面板热键。
    ///
    /// 规则与 `panel_hotkey::resolve_window_local_panel_hotkey` 同源：
    /// 仅启用态且运行中的 `Panel` 插件参与；同热键冲突按 `(Builtin 优先, priority ASC, plugin_id ASC)` 选出唯一赢家。
    /// 参数：`canonical_hotkey` - 规范化或原始热键规格串。
    /// 返回：赢家插件 ID；无匹配、热键格式非法或属核心编辑键时返回 `None`。
    pub fn resolve_panel_hotkey(&self, canonical_hotkey: &str) -> Option<String> {
        let target_key = canonicalize_window_hotkey(canonical_hotkey)?;
        let plugins: Vec<PluginInfo> = self
            .plugin_registry
            .get_all_metadata()
            .into_iter()
            .map(|meta| {
                let enabled = self.is_plugin_enabled(&meta.id);
                PluginInfo::from_metadata(
                    &meta,
                    PluginRuntimeState::Running,
                    vec![meta.id.clone()],
                    enabled,
                )
            })
            .collect();
        resolve_window_local_panel_hotkey(&plugins, &target_key)
    }

    /// 判断当前活动会话是否已通过胶囊锁入指定插件。
    ///
    /// 参数：`plugin_id` - 目标插件 ID。
    /// 返回：活动会话为该插件的 `PluginView::Panel` + `InputMatch::Locked` 时返回 `true`。
    fn is_locked_for_plugin(&self, plugin_id: &str) -> bool {
        let session = self.active_session.read();
        matches!(
            &session.owner,
            SessionOwner::Plugin(PluginIdentity {
                plugin_id: active_id,
                view: PluginView::Panel,
                input_match: Some(InputMatch::Locked { .. }),
            }) if active_id == plugin_id
        )
    }

    /// 查询指定插件当前是否允许显示面板异步加载指示器（由插件自声明的 `loading_predicate` 驱动）。
    ///
    /// 非锁入态下若输入包含该插件触发词前缀（或仅含裸触发词），先剥离触发词再传入谓词。
    /// 参数：`plugin_id` - 插件 ID；`raw_query` - 当前搜索框原文。
    /// 返回：策略声明了 `loading_predicate` 且谓词返回 `true` 时为 `true`，否则为 `false`。
    pub fn should_show_panel_loading(&self, plugin_id: &str, raw_query: &str) -> bool {
        let Some(policy) = self.panel_policies.get(plugin_id) else {
            return false;
        };
        let Some(predicate) = policy.loading_predicate.as_ref() else {
            return false;
        };
        if self.is_locked_for_plugin(plugin_id) {
            return predicate(raw_query);
        }
        let trigger_keywords = self
            .plugin_registry
            .get_metadata(plugin_id)
            .map(|meta| meta.trigger_keywords.clone())
            .unwrap_or_default();
        let effective = if let Some(rest) = keyword_trigger_match(&trigger_keywords, raw_query) {
            rest
        } else if trigger_keywords
            .iter()
            .any(|kw| kw.eq_ignore_ascii_case(raw_query.trim()))
        {
            ""
        } else {
            raw_query
        };
        predicate(effective)
    }

    /// 按插件面板策略生成两阶段锁入时的 0ms 初始占位面板数据。
    ///
    /// 参数：`plugin_id` - 插件 ID；`initial_input` - 初始查询输入。
    /// 返回：策略声明了 `initial_placeholder` 时返回 `Some(Value)`，否则返回 `None`。
    pub(crate) fn initial_placeholder_for(
        &self,
        plugin_id: &str,
        initial_input: &str,
    ) -> Option<Value> {
        let policy = self.panel_policies.get(plugin_id)?;
        policy
            .initial_placeholder
            .as_ref()
            .map(|builder| builder(initial_input))
    }

    /// 查询指定插件是否声明在动作快捷键变更后立即重查刷新行内列表。
    ///
    /// 参数：`plugin_id` - 插件 ID。
    /// 返回：策略设置 `refresh_on_hotkey_change = true` 时返回 `true`，否则返回 `false`。
    pub(crate) fn refresh_on_hotkey_change_for(&self, plugin_id: &str) -> bool {
        self.panel_policies
            .get(plugin_id)
            .is_some_and(|policy| policy.refresh_on_hotkey_change)
    }

    /// 规范化前端面板类型：第三方插件统一为 `third-party:<plugin_id>`
    /// （前端按插件 id 注册 provider）；内置插件保留自定义 panel_type。
    pub fn normalize_panel_type(
        plugin_id: &Option<String>,
        kind: PluginKind,
        panel_type: &str,
    ) -> String {
        match kind {
            PluginKind::ThirdParty => {
                format!("third-party:{}", plugin_id.as_deref().unwrap_or_default())
            }
            PluginKind::Builtin => panel_type.to_string(),
        }
    }

    /// 同步刷新缓存的热路径配置快照（窗口行为、动作快捷键与调试开关），供持久化配置加载后调用。
    pub fn sync_cached_settings(&self) {
        self.refresh_cached_window_behavior();
        self.refresh_cached_action_hotkeys();
        self.refresh_cached_debug_mode();
    }

    /// 从配置只读端口重新解析并更新调试模式开关缓存。
    pub(super) fn refresh_cached_debug_mode(&self) {
        let enabled = self
            .config_reader()
            .and_then(|reader| reader.get_settings(GENERAL_CONFIG_ID))
            .and_then(|v| match serde_json::from_value::<GeneralSettings>(v) {
                Ok(settings) => Some(settings.is_debug_mode),
                Err(e) => {
                    warn!(error = %e, "反序列化 general-config 失败，调试模式按关闭处理");
                    None
                }
            })
            .unwrap_or(false);
        self.cached_debug_mode.store(enabled, Ordering::Relaxed);
    }

    /// 返回当前缓存的调试模式开关状态。
    pub(super) fn is_debug_mode(&self) -> bool {
        self.cached_debug_mode.load(Ordering::Relaxed)
    }

    /// 从配置只读端口重新解析并更新窗口行为配置缓存。
    pub(super) fn refresh_cached_window_behavior(&self) {
        let parsed = self
            .config_reader()
            .and_then(|reader| reader.get_settings(WINDOW_BEHAVIOR_CONFIG_ID))
            .and_then(|v| match serde_json::from_value::<WindowBehaviorSettings>(v) {
                Ok(settings) => Some(settings),
                Err(e) => {
                    tracing::warn!(error = %e, "反序列化 window-behavior-config 失败，按缺失处理");
                    None
                }
            });
        *self.cached_window_behavior.write() = parsed;
    }

    /// 从配置只读端口重新解析并更新动作快捷键投影缓存。
    pub(super) fn refresh_cached_action_hotkeys(&self) {
        let parsed = self
            .config_reader()
            .and_then(|reader| reader.get_settings(HOTKEY_CONFIG_ID))
            .and_then(|v| match serde_json::from_value::<HotkeySettings>(v) {
                Ok(settings) => Some(settings_to_action_hotkeys(&settings)),
                Err(e) => {
                    warn!(error = %e, "反序列化 hotkey-config 失败，回退默认动作快捷键");
                    None
                }
            })
            .unwrap_or_default();
        *self.cached_action_hotkeys.write() = parsed;
    }

    /// 常驻结果框（空查询主页）是否开启 —— 决定空查询是"加载主页"还是"无会话请求"。
    /// 组件未注册或配置不可读时按开启处理：配置不可读不改变查询语义。
    pub(super) fn is_home_enabled(&self) -> bool {
        self.window_behavior_settings()
            .map(|s| s.is_show_home_on_empty_query)
            .unwrap_or(true)
    }

    /// 读取缓存的窗口行为配置快照（在 `SettingsChanged` 时更新，避免查询热路径重复 JSON 解析）。
    /// 返回：组件未注册或配置无法解析时为 None，由调用方决定降级方向。
    pub(super) fn window_behavior_settings(&self) -> Option<WindowBehaviorSettings> {
        self.cached_window_behavior.read().clone()
    }

    /// 读取缓存的搜索结果动作快捷键投影配置（在 `SettingsChanged` 时更新，避免查询热路径重复 JSON 解析）。
    /// 返回：当前生效的 `ActionHotkeys`；未注入 `ConfigManager` 或解析失败时回退默认值。
    pub(super) fn load_action_hotkeys(&self) -> ActionHotkeys {
        self.cached_action_hotkeys.read().clone()
    }

    /// 在 `evaluate_query` 出口统一覆写内置来源结果的动作快捷键（单一权威投影）。
    ///
    /// 仅作用于 `QueryResponse::List`：
    /// - `owner_plugin_id.is_none()`：覆写普通候选（`plugin_trigger.is_none()`）的 `open_folder` /
    ///   `activate_window` / `execute_admin`，以及内置 `path-detect` 的 `open_folder`；
    ///   其他动态第一候选项（如 `calculator` / `translator`）保留其自身声明。
    /// - `owner_plugin_id == Some("file-search")`：覆写 `reveal` / `run_as_admin` / `copy_path`。
    /// - 其他插件结果直接跳过，尊重第三方插件自身的快捷键声明。
    ///
    /// 参数：owner_plugin_id - 查询归属插件 ID（`None` 表示宿主默认搜索）；response - 待投影的查询响应。
    pub(super) fn apply_action_hotkey_overrides(
        &self,
        owner_plugin_id: Option<&str>,
        response: &mut QueryResponse,
    ) {
        let QueryResponse::List { results } = response else {
            return;
        };
        if owner_plugin_id.is_some_and(|id| id != "file-search") {
            return;
        }
        let hotkeys = self.load_action_hotkeys();
        match owner_plugin_id {
            None => {
                for item in results {
                    if item.plugin_trigger.is_none() {
                        for action in &mut item.actions {
                            match action.id.as_str() {
                                ACTION_OPEN_FOLDER => {
                                    action.shortcut_key = hotkeys.open_folder.clone();
                                }
                                ACTION_ACTIVATE_WINDOW => {
                                    action.shortcut_key = hotkeys.activate_window.clone();
                                }
                                ACTION_EXECUTE_ADMIN => {
                                    action.shortcut_key = hotkeys.run_as_admin.clone();
                                }
                                _ => {}
                            }
                        }
                    } else if item
                        .plugin_trigger
                        .as_ref()
                        .is_some_and(|t| t.plugin_id == "path-detect")
                    {
                        for action in &mut item.actions {
                            if action.id == ACTION_OPEN_FOLDER {
                                action.shortcut_key = hotkeys.open_folder.clone();
                            }
                        }
                    }
                }
            }
            Some("file-search") => {
                for item in results {
                    for action in &mut item.actions {
                        match action.id.as_str() {
                            ACTION_FILE_SEARCH_REVEAL => {
                                action.shortcut_key = hotkeys.open_folder.clone();
                            }
                            ACTION_FILE_SEARCH_RUN_AS_ADMIN => {
                                action.shortcut_key = hotkeys.run_as_admin.clone();
                            }
                            ACTION_FILE_SEARCH_COPY_PATH => {
                                action.shortcut_key = hotkeys.copy_path.clone();
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BuiltinPanelPolicy;
    use crate::plugin_framework::{PluginRegistry, SessionDispatcher};
    use async_trait::async_trait;
    use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
    use hare_plugin_api::{
        Plugin, PluginContext, PluginError, PluginHandle, PluginKind, PluginMetadata, PluginMode,
        Query, QueryResponse,
    };
    use serde_json::json;
    use std::sync::Arc;

    struct PolicyStubPlugin {
        core: ComponentCore,
    }

    impl Configurable for PolicyStubPlugin {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for PolicyStubPlugin {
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
    fn builtin_panel_policy_drives_dispatcher_placeholders_loading_and_refresh() {
        let dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
        let plugin = Arc::new(PolicyStubPlugin {
            core: ComponentCore::new(
                "stub.policy".to_string(),
                "Stub".to_string(),
                String::new(),
                ComponentType::Plugin,
                0,
            ),
        });
        let metadata = Arc::new(PluginMetadata {
            id: "stub.policy".to_string(),
            name: "Stub".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: "test".to_string(),
            trigger_keywords: vec!["kw".to_string()],
            trigger_description: None,
            supported_os: vec!["windows".to_string()],
            priority: 10,
            kind: PluginKind::Builtin,
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: Vec::new(),
        });
        let policy = BuiltinPanelPolicy {
            initial_placeholder: Some(Arc::new(|input| json!({ "seed": input }))),
            loading_predicate: Some(Arc::new(|term| {
                !term.trim().is_empty() && !term.starts_with('@')
            })),
            refresh_on_hotkey_change: true,
        };
        dispatcher.register_builtin_plugin(plugin, metadata, true, policy);

        assert_eq!(
            dispatcher.initial_placeholder_for("stub.policy", "abc"),
            Some(json!({ "seed": "abc" }))
        );
        assert!(!dispatcher.should_show_panel_loading("stub.policy", "kw "));
        assert!(!dispatcher.should_show_panel_loading("stub.policy", "@en"));
        assert!(dispatcher.should_show_panel_loading("stub.policy", "kw hello"));
        assert!(dispatcher.refresh_on_hotkey_change_for("stub.policy"));

        // Panel 插件热键解析与禁用排除
        let panel_plugin = Arc::new(PolicyStubPlugin {
            core: ComponentCore::new(
                "stub.panel".to_string(),
                "Panel".to_string(),
                String::new(),
                ComponentType::Plugin,
                0,
            ),
        });
        let panel_meta = Arc::new(PluginMetadata {
            id: "stub.panel".to_string(),
            name: "Panel".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: "test".to_string(),
            trigger_keywords: Vec::new(),
            trigger_description: None,
            supported_os: vec!["windows".to_string()],
            priority: 10,
            kind: PluginKind::Builtin,
            hotkey: Some("Shift+Ctrl+E".to_string()),
            icon: None,
            mode: PluginMode::Panel,
            match_rules: Vec::new(),
        });
        dispatcher.register_plugin(panel_plugin, panel_meta, true);
        assert_eq!(
            dispatcher.resolve_panel_hotkey("ctrl+shift+e").as_deref(),
            Some("stub.panel")
        );
        assert_eq!(dispatcher.resolve_panel_hotkey("Ctrl+A"), None);
        dispatcher.set_plugin_enabled("stub.panel", false);
        assert_eq!(dispatcher.resolve_panel_hotkey("ctrl+shift+e"), None);
    }
}
