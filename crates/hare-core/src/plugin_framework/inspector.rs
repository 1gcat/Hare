use crate::core::config::ConfigManager;
use hare_plugin_api::plugin::{PluginInfo, PluginKind, PluginRuntimeState};
/// Plugin Inspector — 运行时调试面板。
/// 维护一个 ring buffer 记录最近的查询和执行事件。
/// 录制与否由调用方通过 AppState::is_debug_mode() 控制，Inspector 自身不判断。
/// 前端通过 `inspector_get_state` IPC 命令查询组件清单与查询日志。
use parking_lot::RwLock;
use serde::Serialize;
use std::collections::VecDeque;

/// 单次查询日志。
#[derive(Debug, Clone, Serialize)]
pub struct InspectedQueryEvent {
    #[serde(rename = "timestamp")]
    pub timestamp: String,
    #[serde(rename = "traceId")]
    pub trace_id: String,
    #[serde(rename = "rawQuery")]
    pub raw_query: String,
    #[serde(rename = "mode")]
    pub mode: String,
    #[serde(rename = "resultCount")]
    pub result_count: usize,
    #[serde(rename = "durationMs")]
    pub duration_ms: u64,
    /// 处理后端会话归属标识（"default-search" | plugin_id），调试字段不进展示契约。
    #[serde(rename = "ownerId")]
    pub owner_id: String,
    /// 默认搜索意图置信度（`"strong"` / `"weak"` / `"miss"`）；非默认搜索或未裁决时为 `None`。
    #[serde(rename = "searchConfidence", default)]
    pub search_confidence: Option<String>,
    /// 本次查询命中的动态触发规则列表（格式 `<plugin_id>:<rule_id>`）；未命中时为空列表。
    #[serde(rename = "matchedTriggers", default)]
    pub matched_triggers: Vec<String>,
}

/// 完整的 Inspector 状态，由 inspector_get_state 返回。
#[derive(Debug, Clone, Serialize)]
pub struct InspectorState {
    #[serde(rename = "registeredPlugins")]
    pub registered_plugins: Vec<PluginInspectorInfo>,
    #[serde(rename = "recentQueries")]
    pub recent_queries: Vec<InspectedQueryEvent>,
    #[serde(rename = "totalQueriesLogged")]
    pub total_queries_logged: u64,
}

/// 单个已注册组件的基本信息。
#[derive(Debug, Clone, Serialize)]
pub struct PluginInspectorInfo {
    #[serde(rename = "componentId")]
    pub component_id: String,
    #[serde(rename = "componentName")]
    pub component_name: String,
    #[serde(rename = "componentType")]
    pub component_type: String,
    #[serde(rename = "enabled")]
    pub enabled: bool,
    /// 所属插件类型（内置 / 第三方）。
    #[serde(rename = "kind")]
    pub kind: PluginKind,
    /// 当前运行态（第三方插件取进程/加载状态，内置组件按启用态映射 Running/Disabled）。
    #[serde(rename = "state")]
    pub state: PluginRuntimeState,
    /// 子进程 PID（仅运行中的第三方插件存在）。
    #[serde(rename = "pid", default)]
    pub pid: Option<u32>,
    /// 累计崩溃自动重启次数。
    #[serde(rename = "restartCount", default)]
    pub restart_count: u32,
}

/// Ring-buffer 记录器。容量在构造时指定。
/// 录制与否由调用方控制，Inspector 自身不判断。
pub struct Inspector {
    events: RwLock<VecDeque<InspectedQueryEvent>>,
    total_count: parking_lot::Mutex<u64>,
    /// 缓存的组件清单。
    ///
    /// 插件加载、卸载、崩溃、重启或重载时由 `PluginManager` 调用 `invalidate_cache()`
    /// 清除缓存，下次读取 snapshot 时从 `ConfigManager` 全量重建。
    cached_plugins: parking_lot::Mutex<Option<Vec<PluginInspectorInfo>>>,
    capacity: usize,
}

/// 记录已路由查询事件的参数集合。
pub struct RoutedQueryRecord<'a> {
    /// 请求追踪 ID。
    pub trace_id: &'a str,
    /// 原始输入查询文本。
    pub raw_query: &'a str,
    /// 查询响应模式标签（如 `"list"` / `"panel"` / `"empty"`）。
    pub mode: &'a str,
    /// 返回结果条数。
    pub result_count: usize,
    /// 路由耗时（毫秒）。
    pub duration_ms: u64,
    /// 会话归属插件 ID；缺省时记为 `"default-search"`。
    pub owner_id: Option<&'a str>,
    /// 默认搜索意图置信度（`"strong"` / `"weak"` / `"miss"`）。
    pub search_confidence: Option<&'a str>,
    /// 命中的动态触发规则列表。
    pub matched_triggers: &'a [String],
}

impl Inspector {
    /// 创建指定容量的 ring-buffer 记录器。
    pub fn new(capacity: usize) -> Self {
        Self {
            events: RwLock::new(VecDeque::with_capacity(capacity)),
            total_count: parking_lot::Mutex::new(0),
            cached_plugins: parking_lot::Mutex::new(None),
            capacity,
        }
    }

    /// 记录一条查询事件。始终写入，不判断调试模式（由调用方控制）。
    /// 若 buffer 已满，从头部弹出最早的事件。
    pub fn record(&self, event: InspectedQueryEvent) {
        let mut events = self.events.write();
        if events.len() >= self.capacity {
            events.pop_front();
        }
        events.push_back(event);
        *self.total_count.lock() += 1;
    }

    /// 记录一次已路由查询事件（自动生成时间戳并填充归属与触发详情）。
    ///
    /// 参数：`entry` - 本次查询的路由轨迹参数集合。
    /// 返回：无。
    pub fn record_routed_query(&self, entry: RoutedQueryRecord<'_>) {
        self.record(InspectedQueryEvent {
            timestamp: chrono::Utc::now().format("%H:%M:%S%.3f").to_string(),
            trace_id: entry.trace_id.to_string(),
            raw_query: entry.raw_query.to_string(),
            mode: entry.mode.to_string(),
            result_count: entry.result_count,
            duration_ms: entry.duration_ms,
            owner_id: entry.owner_id.unwrap_or("default-search").to_string(),
            search_confidence: entry.search_confidence.map(str::to_string),
            matched_triggers: entry.matched_triggers.to_vec(),
        });
    }

    /// 清除缓存的组件清单，强制下次 `snapshot()` 从 ConfigManager 重建。
    /// 在运行时加载/卸载/崩溃/重载插件后调用。
    pub fn invalidate_cache(&self) {
        *self.cached_plugins.lock() = None;
    }

    /// 生成当前快照，包含所有已注册组件和最近事件日志（无运行时插件列表时回退仅从配置读取）。
    pub fn snapshot(&self, config_manager: &ConfigManager) -> InspectorState {
        self.snapshot_with_plugins(config_manager, &[])
    }

    /// 生成当前快照，并结合运行时 `PluginInfo` 列表补充组件归属种类、运行态、PID 与重启次数。
    ///
    /// 组件清单在缓存有效时直接刷新 `enabled` 及运行时诊断字段；调用 `invalidate_cache()` 后
    /// 下次读取将从 `ConfigManager` 全量重建。
    /// 参数：`config_manager` - 配置管理器；`plugins` - 当前插件列表（来自 `PluginManager::list_plugins`）。
    /// 返回：完整 `InspectorState` 快照。
    pub fn snapshot_with_plugins(
        &self,
        config_manager: &ConfigManager,
        plugins: &[PluginInfo],
    ) -> InspectorState {
        let mut cached = self.cached_plugins.lock();
        let registered_plugins = match cached.as_mut() {
            Some(cached_list) => {
                // 刷新启用状态与运行态诊断字段（PID / 重启次数或独立内置组件启用态可能变化）
                for entry in cached_list.iter_mut() {
                    let enabled = config_manager.is_enabled(&entry.component_id);
                    let (kind, state, pid, restart_count) =
                        resolve_runtime_meta(&entry.component_id, enabled, plugins);
                    entry.enabled = enabled;
                    entry.kind = kind;
                    entry.state = state;
                    entry.pid = pid;
                    entry.restart_count = restart_count;
                }
                cached_list.clone()
            }
            None => {
                let components = config_manager.get_all_components();
                let list: Vec<PluginInspectorInfo> = components
                    .into_iter()
                    .map(|info| {
                        let (kind, state, pid, restart_count) =
                            resolve_runtime_meta(&info.component_id, info.enabled, plugins);
                        PluginInspectorInfo {
                            component_id: info.component_id,
                            component_name: info.component_name,
                            component_type: format!("{:?}", info.component_type),
                            enabled: info.enabled,
                            kind,
                            state,
                            pid,
                            restart_count,
                        }
                    })
                    .collect();
                *cached = Some(list.clone());
                list
            }
        };

        let recent_queries = self.events.read().iter().cloned().collect();
        let total_queries_logged = *self.total_count.lock();

        InspectorState {
            registered_plugins,
            recent_queries,
            total_queries_logged,
        }
    }
}

/// 解析组件对应的运行时元数据；未归属任何 `PluginInfo` 条目（独立内置组件等）按启用态回退。
fn resolve_runtime_meta(
    component_id: &str,
    enabled: bool,
    plugins: &[PluginInfo],
) -> (PluginKind, PluginRuntimeState, Option<u32>, u32) {
    let Some(plugin) = plugins.iter().find(|p| {
        p.component_ids.iter().any(|id| id == component_id) || p.plugin_id == component_id
    }) else {
        return (
            PluginKind::Builtin,
            default_state_for_enabled(enabled),
            None,
            0,
        );
    };
    let state = if plugin.kind == PluginKind::Builtin {
        default_state_for_enabled(enabled)
    } else {
        plugin.state
    };
    let pid = plugin.diagnostics.as_ref().and_then(|d| d.pid);
    let restart_count = plugin.diagnostics.as_ref().map_or(0, |d| d.restart_count);
    (plugin.kind, state, pid, restart_count)
}

/// 内置组件无独立子进程，按启用状态映射 Inspector 运行态。
fn default_state_for_enabled(enabled: bool) -> PluginRuntimeState {
    if enabled {
        PluginRuntimeState::Running
    } else {
        PluginRuntimeState::Disabled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
    use std::sync::Arc;

    struct StubComponent {
        core: ComponentCore,
    }

    impl StubComponent {
        fn new(id: &str, name: &str) -> Arc<Self> {
            Self::with_type(id, name, ComponentType::Plugin)
        }

        fn with_type(id: &str, name: &str, component_type: ComponentType) -> Arc<Self> {
            Arc::new(Self {
                core: ComponentCore::new(
                    id.to_string(),
                    name.to_string(),
                    String::new(),
                    component_type,
                    100,
                ),
            })
        }
    }

    #[async_trait]
    impl Configurable for StubComponent {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[test]
    fn inspector_invalidates_cached_components_on_plugin_lifecycle_change() {
        crate::runtime::block_on(async {
            let dir = tempfile::tempdir().expect("create tempdir");
            let cm = ConfigManager::new(dir.path().to_path_buf());
            cm.register(StubComponent::new("comp.initial", "Initial"))
                .await
                .expect("register initial");

            let inspector = Inspector::new(16);
            let snap1 = inspector.snapshot(&cm);
            assert_eq!(snap1.registered_plugins.len(), 1);
            assert_eq!(snap1.registered_plugins[0].component_id, "comp.initial");

            // 序列化后应包含 kind / state / pid / restartCount 字段
            let snap1_json = serde_json::to_value(&snap1).expect("serialize inspector state");
            let first = &snap1_json["registeredPlugins"][0];
            assert!(
                first.get("kind").is_some()
                    && first.get("state").is_some()
                    && first.get("restartCount").is_some(),
                "PluginInspectorInfo 应包含 kind / state / restartCount 字段: {first}"
            );

            // 新注册组件：在调用 invalidate_cache() 之前受缓存保护，之后立即出现在 snapshot 中
            cm.register(StubComponent::new("comp.added", "Added"))
                .await
                .expect("register added");
            let cached_snap = inspector.snapshot(&cm);
            assert_eq!(cached_snap.registered_plugins.len(), 1);

            inspector.invalidate_cache();
            let refreshed = inspector.snapshot(&cm);
            assert_eq!(refreshed.registered_plugins.len(), 2);
            assert!(
                refreshed
                    .registered_plugins
                    .iter()
                    .any(|c| c.component_id == "comp.added")
            );
        });
    }

    #[test]
    fn snapshot_with_plugins_and_record_routed_query_populate_runtime_fields() {
        crate::runtime::block_on(async {
            let dir = tempfile::tempdir().expect("create tempdir");
            let cm = ConfigManager::new(dir.path().to_path_buf());
            cm.register(StubComponent::new("comp.third.ds", "Third DS"))
                .await
                .expect("register component");

            let inspector = Inspector::new(8);
            let meta = hare_plugin_api::plugin::PluginMetadata {
                id: "com.example.third".into(),
                name: "Third".into(),
                version: "1.0.0".into(),
                description: String::new(),
                author: "tester".into(),
                trigger_keywords: Vec::new(),
                trigger_description: None,
                supported_os: vec!["windows".into()],
                priority: 100,
                kind: PluginKind::ThirdParty,
                hotkey: None,
                icon: None,
                mode: hare_plugin_api::plugin::PluginMode::Inline,
                match_rules: Vec::new(),
            };
            let info = PluginInfo::from_metadata(
                &meta,
                PluginRuntimeState::Running,
                vec!["comp.third.ds".into()],
                true,
            )
            .with_diagnostics(Some(hare_plugin_api::PluginDiagnostics {
                pid: Some(4242),
                restart_count: 3,
                last_error: None,
            }));

            let state = inspector.snapshot_with_plugins(&cm, &[info]);
            assert_eq!(state.registered_plugins.len(), 1);
            let item = &state.registered_plugins[0];
            assert_eq!(item.kind, PluginKind::ThirdParty);
            assert_eq!(item.state, PluginRuntimeState::Running);
            assert_eq!(item.pid, Some(4242));
            assert_eq!(item.restart_count, 3);

            inspector.record_routed_query(RoutedQueryRecord {
                trace_id: "trace-abc",
                raw_query: "https://hare.rs",
                mode: "list",
                result_count: 1,
                duration_ms: 12,
                owner_id: Some("com.example.third"),
                search_confidence: Some("strong"),
                matched_triggers: &["com.example.third:url".to_string()],
            });
            let after_query = inspector.snapshot_with_plugins(&cm, &[]);
            assert_eq!(after_query.total_queries_logged, 1);
            let logged = &after_query.recent_queries[0];
            assert_eq!(logged.trace_id, "trace-abc");
            assert_eq!(logged.owner_id, "com.example.third");
            assert_eq!(logged.mode, "list");
            assert_eq!(logged.search_confidence.as_deref(), Some("strong"));
            assert_eq!(logged.matched_triggers, vec!["com.example.third:url"]);
        });
    }

    #[test]
    fn inspector_refreshes_cached_standalone_builtin_state_with_non_empty_plugins() {
        crate::runtime::block_on(async {
            let dir = tempfile::tempdir().expect("create tempdir");
            let cm = ConfigManager::new(dir.path().to_path_buf());
            cm.register(StubComponent::with_type(
                "builtin.files",
                "Files DataSource",
                ComponentType::DataSource,
            ))
            .await
            .expect("register standalone datasource");
            cm.register(StubComponent::new("comp.third.ds", "Third DS"))
                .await
                .expect("register third party component");

            let meta = hare_plugin_api::plugin::PluginMetadata {
                id: "com.example.third".into(),
                name: "Third".into(),
                version: "1.0.0".into(),
                description: String::new(),
                author: "tester".into(),
                trigger_keywords: Vec::new(),
                trigger_description: None,
                supported_os: vec!["windows".into()],
                priority: 100,
                kind: PluginKind::ThirdParty,
                hotkey: None,
                icon: None,
                mode: hare_plugin_api::plugin::PluginMode::Inline,
                match_rules: Vec::new(),
            };
            let plugins = vec![PluginInfo::from_metadata(
                &meta,
                PluginRuntimeState::Running,
                vec!["comp.third.ds".into()],
                true,
            )];

            let inspector = Inspector::new(8);
            // 首次快照建缓存：独立内置 DataSource 应为 Running
            let snap1 = inspector.snapshot_with_plugins(&cm, &plugins);
            let ds1 = snap1
                .registered_plugins
                .iter()
                .find(|p| p.component_id == "builtin.files")
                .expect("builtin.files present");
            assert_eq!(ds1.kind, PluginKind::Builtin);
            assert_eq!(ds1.state, PluginRuntimeState::Running);

            // 禁用该独立内置组件并在未 invalidate_cache 且 plugins 非空的情况下再次快照
            cm.set_enabled("builtin.files", false)
                .expect("disable builtin.files");
            let snap2 = inspector.snapshot_with_plugins(&cm, &plugins);
            let ds2 = snap2
                .registered_plugins
                .iter()
                .find(|p| p.component_id == "builtin.files")
                .expect("builtin.files still present");
            assert!(!ds2.enabled);
            assert_eq!(
                ds2.state,
                PluginRuntimeState::Disabled,
                "禁用独立内置组件后，缓存刷新应同步更新 state 为 Disabled"
            );

            // 重新启用该独立内置组件，state 应恢复为 Running
            cm.set_enabled("builtin.files", true)
                .expect("enable builtin.files");
            let snap3 = inspector.snapshot_with_plugins(&cm, &plugins);
            let ds3 = snap3
                .registered_plugins
                .iter()
                .find(|p| p.component_id == "builtin.files")
                .expect("builtin.files still present");
            assert!(ds3.enabled);
            assert_eq!(
                ds3.state,
                PluginRuntimeState::Running,
                "重新启用独立内置组件后，缓存刷新应同步恢复 state 为 Running"
            );
        });
    }
}
