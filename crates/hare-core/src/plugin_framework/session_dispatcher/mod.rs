//! SessionDispatcher —— 会话调度器（取代 SessionRouter）。
//!
//! 直接内嵌默认搜索与触发式插件的查询/确认逻辑（SessionRouter 式，无流程抽象层）：
//! 触发词路由、默认搜索（行内参数检测、ListItem 构造、参数面板引导）、候选项执行
//! （含 ActivationFailed fallback）、插件 execute_action 转发。
//! 会话系统层保留：代际、session-state 事件、面板动作通道、管道重建。
//!
//! 查询入口按能力拆分：`evaluate_query` 为无副作用的求值，仅 `route_query_ui`
//! 具备会话写入能力；CLI（`route_query_cli`）与插件面板（`route_query_panel`）为
//! 只读辅助路径，结构上不具备改写活动会话、推送事件的能力。
//!
//! 模块按职责拆分：`query`（查询路由与求值）、`confirm`（确认分发与执行）、
//! `pipeline`（管道重建、缓存刷新与配置事件）、`panel_policy`（热键覆写与面板策略缓存）。

mod confirm;
pub mod panel_policy;
mod pipeline;
mod query;
#[cfg(test)]
mod tests;

pub use confirm::{ConfirmError, ConfirmOutcome, ConfirmRequest, RoutedConfirm};
pub use panel_policy::BuiltinPanelPolicy;
pub use pipeline::{CandidateExcludeOptions, build_exclusion_settings_with_candidate};
pub use query::RoutedQuery;

use dashmap::{DashMap, DashSet};
use hare_plugin_api::services::ParameterSnapshot;
use hare_plugin_api::services::parameter::template_parser::TemplateParser;
use hare_plugin_api::{
    CachedCandidateData, CandidateId, PanelInteraction, Plugin, PluginContext, PluginKind,
    PluginMetadata, PluginMode, Query, QueryResponse, QueryRevisionGate,
};
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use super::candidate_pipeline::CandidatePipeline;
use super::circuit_breaker::TriggerCircuitBreaker;
use super::component_registry::PluginComponentRegistry;
use super::executor_registry::ExecutorRegistry;
use super::inspector::Inspector;
use super::registry::PluginRegistry;
use super::search_pipeline::SearchPipeline;
use super::trigger_feedback::TriggerFeedbackStore;
use super::trigger_matcher::ResolvedTriggerCandidate;
use crate::core::config::{
    ActionHotkeys, ConfigReader, RuntimeStateFlusher, WindowBehaviorSettings,
};
use crate::core::host::Host;
use crate::core::i18n::I18nManager;
use crate::core::session_state::{
    ActiveSession, HostView, InputMatch, PluginIdentity, PluginPanelContent, PluginView,
    ResultActionDto, SessionOwner, SessionStateEmitter, SessionStateEvent,
};
use crate::runtime;
use crate::sdk::HostApi;
use crate::utils::coalescing_refresh::CoalescingRefresh;

/// 调度器内部错误类型。
/// 仅在 plugin_framework 层内部使用，不跨进程暴露。
#[derive(Debug)]
pub enum SessionDispatcherError {
    /// 服务未初始化
    NotInitialized(String),
    /// 候选项未找到
    CandidateNotFound(u64),
    /// 请求负载无效
    InvalidPayload(String),
    /// 会话状态无效（含会话代际过期）
    InvalidState(String),
    /// 插件服务执行错误
    PluginError(String),
    /// 执行器错误
    ExecutionError(String),
    /// 常规内部错误
    Internal(String),
}

impl fmt::Display for SessionDispatcherError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionDispatcherError::NotInitialized(msg) => {
                write!(f, "SessionDispatcher 未初始化: {}", msg)
            }
            SessionDispatcherError::CandidateNotFound(id) => {
                write!(f, "候选项未找到: id={}", id)
            }
            SessionDispatcherError::InvalidPayload(msg) => {
                write!(f, "请求负载无效: {}", msg)
            }
            SessionDispatcherError::InvalidState(msg) => {
                write!(f, "会话状态无效: {}", msg)
            }
            SessionDispatcherError::PluginError(msg) => {
                write!(f, "插件执行错误: {}", msg)
            }
            SessionDispatcherError::ExecutionError(msg) => {
                write!(f, "执行器错误: {}", msg)
            }
            SessionDispatcherError::Internal(msg) => write!(f, "内部错误: {}", msg),
        }
    }
}

impl std::error::Error for SessionDispatcherError {}

/// 动态触发项解析缓存条目 —— 保存单条规则解析结果及是否处于 `AfterStrong` 槽位。
///
/// 仅限 `session_dispatcher` 模块内使用。
#[derive(Debug, Clone)]
pub(super) struct CachedDynamicTriggerEntry {
    /// 经粗筛与可选精判收齐后的动态候选项（含全部可用动作行为）。
    pub(super) candidate: ResolvedTriggerCandidate,
    /// 本轮列表组装时是否排在静态首位候选之后（`AfterStrong` 槽位，用于正反馈晋升判定）。
    pub(super) was_after_strong: bool,
}

/// 最近一次 UI 默认搜索产出的动态触发项快照（供确认路由与跳过负反馈采集）。
///
/// 仅限 `session_dispatcher` 模块内使用；由 `route_query_ui` 原子替换，
/// 随 `generation` 与 `raw_query` 一起校验防止过期误触。
#[derive(Debug, Clone, Default)]
pub(super) struct DynamicTriggerTable {
    /// 本轮查询对应的会话代际。
    pub(super) generation: u64,
    /// 本轮查询原始输入文本（精确比对防止列表变更后误触）。
    pub(super) raw_query: String,
    /// 本轮最终列表首位若为动态插件则记录其插件 ID；用于确认普通候选时记录跳过负反馈。
    pub(super) top_dynamic_plugin_id: Option<String>,
    /// 按 `(plugin_id, rule_id)` 索引的本轮动态候选项集合。
    pub(super) entries: HashMap<(String, String), CachedDynamicTriggerEntry>,
}

/// `evaluate_query` 产出的待提交动态触发快照（未写入会话代际前的无副作用载体）。
///
/// 仅限 `session_dispatcher` 模块内使用；由 `route_query_ui` 在 `apply_session_projection`
/// 之后补齐权威 `generation` 并写入 `active_dynamic_triggers`。
#[derive(Debug)]
pub(super) struct DynamicTriggerSnapshot {
    /// 原始查询输入。
    pub(super) raw_query: String,
    /// 列表首位动态插件 ID（若存在）。
    pub(super) top_dynamic_plugin_id: Option<String>,
    /// 按 `(plugin_id, rule_id)` 索引的动态候选项表。
    pub(super) entries: HashMap<(String, String), CachedDynamicTriggerEntry>,
}

/// 默认搜索子状态（InlineParam/ParamPanel 属默认搜索的会话状态）。
/// 行内参数的 trigger_keyword 仅存在于响应契约（QueryResponse::InlineParam），
/// 确认路由只依赖 candidate_id，无需保存触发词。
#[derive(Debug, Clone)]
pub(super) enum SearchSubState {
    /// 常规搜索。
    Search,
    /// 行内参数输入中（候选已锁定）。
    InlineParam { candidate_id: CandidateId },
    /// 参数面板收集输入中（候选已锁定）。
    ParamPanel { candidate_id: CandidateId },
}

pub struct SessionDispatcher {
    /// 插件注册中心（插件 init 在 kernel 完成）。
    plugin_registry: Arc<PluginRegistry>,
    /// 插件级启用状态集合（注册/启停时同步；路由与 wake_plugin 启用校验的权威依据——
    /// 禁用插件即使前端热键表残留也不得被唤醒）。DashSet 并发安全，免去外部锁。
    enabled_plugins: DashSet<String>,
    /// 第三方 `Plugin` 组件 ID → 插件 ID 映射（注册/注销时维护），
    /// 确保 `component_id != plugin_id` 时 `EnabledChanged` 仍能准确联动插件级路由开关。
    plugin_component_to_id: DashMap<String, String>,
    /// 活动会话（权威投影，代际随其写入递增）。
    active_session: RwLock<ActiveSession>,

    // ---- 横切：默认搜索服务（Dispatcher 直接持有，管道重建对查询无感）----
    search_pipeline: Arc<RwLock<Option<SearchPipeline>>>,
    /// 候选采集管道快照（`parking_lot::RwLock<Arc<CandidatePipeline>>`，读端仅短锁克隆 `Arc`，不跨 `.await`）。
    candidate_pipeline: RwLock<Arc<CandidatePipeline>>,
    cached_candidates: Arc<RwLock<Arc<CachedCandidateData>>>,
    executor_registry: Arc<RwLock<ExecutorRegistry>>,
    config_reader: Arc<RwLock<Option<Arc<dyn ConfigReader>>>>,
    runtime_state_flusher: RwLock<Option<RuntimeStateFlusher>>,
    host_api: RwLock<Option<Arc<HostApi>>>,
    /// 后端翻译服务（查询上下文填充当前语言用；CLI 场景不注入时为空串）。
    i18n: RwLock<Option<Arc<I18nManager>>>,
    /// 可选 `PluginManager` 弱引用（供内置插件配置候选项投影可读副标题，避免 `Arc` 引用环）。
    plugin_manager: RwLock<std::sync::Weak<super::plugin_manager::PluginManager>>,
    /// 默认搜索子状态（行内参数/参数面板）。
    search_state: RwLock<SearchSubState>,
    /// 当前会话的系统参数快照（唤醒时捕获，执行动作时消费）。
    parameter_snapshot: Arc<Mutex<ParameterSnapshot>>,
    /// 插件运行时组件注册中心（管道重建工厂）。
    components: PluginComponentRegistry,
    /// 上次构建管道时的 top_k 值。
    last_top_k: RwLock<usize>,
    /// 最近一次候选项刷新的时间点（所有触发源共用：定时/监控/手动/配置联动）。
    /// None 表示从未刷新过（定时任务应视为超期立即刷新）；
    /// 每次 refresh_candidates 成功更新，供 auto-refresh 周期任务判断是否到达间隔。
    last_refresh: Mutex<Option<Instant>>,
    /// 候选项采集闸门：并发刷新请求合并为一轮，采集期间到达的请求结束后补一轮。
    refresh_gate: CoalescingRefresh,

    /// 会话状态推送回调（kernel 注入；CLI 无窗口场景不注入）。
    session_emitter: RwLock<Option<SessionStateEmitter>>,
    /// 查询版本计数器 —— 单一版本域：仅会写会话的入口参与（UI 查询与热键唤醒），
    /// 只读入口（CLI/面板）不分配版本号、结果不作废。
    query_revision: Arc<AtomicU64>,
    /// 第一候选项隐式正/负反馈共享内存存储（由 `kernel::init` 绑定到 `SmartTriggerConfigComponent`）。
    feedback_store: RwLock<Arc<TriggerFeedbackStore>>,
    /// 已关闭第一候选项智能触发的插件 ID 集合（仅影响第一候选触发，保留短指令与热键）。
    smart_trigger_disabled: DashSet<String>,
    /// 最近一次 UI 默认搜索产出的动态触发项解析缓存表（供 `PluginTrigger` 确认与跳过负反馈采集）。
    active_dynamic_triggers: RwLock<DynamicTriggerTable>,
    /// 热路径熔断器：隔离反复超时的精判 (`match_candidate`) 与自定义路由 (`match_query`) 插件。
    trigger_circuit_breaker: TriggerCircuitBreaker,
    /// 缓存的窗口行为配置快照（在 `set_config_reader`、持久化加载及 `ConfigEvent::SettingsChanged` 更新）。
    cached_window_behavior: RwLock<Option<WindowBehaviorSettings>>,
    /// 缓存的搜索结果动作快捷键投影快照（在 `set_config_reader`、持久化加载及 `ConfigEvent::SettingsChanged` 更新）。
    cached_action_hotkeys: RwLock<ActionHotkeys>,
    /// 缓存的调试模式开关（由 `general-config` 同步，决定 `route_query_ui` 是否录制 Inspector 遥测）。
    cached_debug_mode: AtomicBool,
    /// 内置插件自声明的面板策略表（按 plugin_id 索引；仅包含声明或注入了策略的插件）。
    panel_policies: DashMap<String, BuiltinPanelPolicy>,
    /// 可选 Plugin Inspector 实例引用（由 `kernel::init` 注入；仅 UI 查询路径在调试模式下写入）。
    inspector: RwLock<Option<Arc<Inspector>>>,
    /// 可选宿主端口引用（用于 UI 查询录制后发射 `emit_inspector_state_updated()` 通知）。
    host: RwLock<Option<Arc<dyn Host>>>,
    /// 静态候选缓存中是否存在含 `{selection}` 占位符的条目（在候选刷新与写入缓存时同步更新）。
    has_static_selection_candidate: AtomicBool,
    /// 已加载且在清单中获授 `PluginPermission::Clipboard` 的第三方插件表（`plugin_id` → 组件 ID 列表）。
    /// 键数量通常仅 0–5 个，使用 `RwLock<HashMap>` 避免 `DashMap` 多分片常驻开销。
    clipboard_third_party_plugins: RwLock<HashMap<String, Vec<String>>>,
    /// 是否存在任意 `{selection}` 消费者（静态候选含 `{selection}` 或存在已启用且持 `Clipboard` 权限的第三方插件）。
    /// 失效点：候选缓存更新、第三方插件注册/注销、插件/组件启停与配置只读端口注入时统一经 `recompute_has_selection_consumer` 刷新。
    has_selection_consumer: AtomicBool,
}

impl SessionDispatcher {
    /// 创建调度器。
    /// 参数：plugin_registry - 插件注册中心（注册/注销/枚举）。
    pub fn new(plugin_registry: Arc<PluginRegistry>) -> Self {
        Self {
            plugin_registry,
            enabled_plugins: DashSet::new(),
            plugin_component_to_id: DashMap::new(),

            active_session: RwLock::new(ActiveSession {
                generation: 0,
                owner: SessionOwner::Host(HostView::None),
            }),
            search_pipeline: Arc::new(RwLock::new(None)),
            candidate_pipeline: RwLock::new(Arc::new(CandidatePipeline::new())),
            cached_candidates: Arc::new(RwLock::new(Arc::new(CachedCandidateData::new()))),
            executor_registry: Arc::new(RwLock::new(ExecutorRegistry::new())),
            config_reader: Arc::new(RwLock::new(None)),
            runtime_state_flusher: RwLock::new(None),
            host_api: RwLock::new(None),
            i18n: RwLock::new(None),
            plugin_manager: RwLock::new(std::sync::Weak::new()),
            search_state: RwLock::new(SearchSubState::Search),
            parameter_snapshot: Arc::new(Mutex::new(ParameterSnapshot::empty())),
            components: PluginComponentRegistry::new(),
            last_top_k: RwLock::new(10),
            last_refresh: Mutex::new(None),
            refresh_gate: CoalescingRefresh::new(),
            session_emitter: RwLock::new(None),
            query_revision: Arc::new(AtomicU64::new(0)),
            feedback_store: RwLock::new(Arc::new(TriggerFeedbackStore::new())),
            smart_trigger_disabled: DashSet::new(),
            active_dynamic_triggers: RwLock::new(DynamicTriggerTable::default()),
            trigger_circuit_breaker: TriggerCircuitBreaker::new(),
            cached_window_behavior: RwLock::new(None),
            cached_action_hotkeys: RwLock::new(ActionHotkeys::default()),
            cached_debug_mode: AtomicBool::new(false),
            panel_policies: DashMap::new(),
            inspector: RwLock::new(None),
            host: RwLock::new(None),
            has_static_selection_candidate: AtomicBool::new(false),
            clipboard_third_party_plugins: RwLock::new(HashMap::new()),
            has_selection_consumer: AtomicBool::new(false),
        }
    }

    // ==================== 注册与装配 ====================

    /// 注册一个执行器；注册冲突（目标类型/动作被占用）时拒绝并记录错误，不 panic。
    pub fn register_executor(&self, executor: Arc<dyn hare_plugin_api::ActionExecutor>) {
        if let Err(e) = self.executor_registry.write().register(executor) {
            error!("执行器注册被拒绝（目标类型/动作冲突）: {}", e);
        }
    }

    /// 注销一个执行器（按 component_id）。
    pub fn unregister_executor(&self, component_id: &str) {
        self.executor_registry.write().unregister(component_id);
    }

    /// 同步执行器的启用状态（用于启动加载配置后对齐初始禁用态或事件驱动更新）。
    ///
    /// 参数：`component_id` - 执行器组件 ID；`enabled` - 目标启用状态。
    /// 返回：无。
    pub fn set_executor_enabled(&self, component_id: &str, enabled: bool) {
        self.executor_registry
            .write()
            .set_enabled(component_id, enabled);
    }

    /// 注册一个插件（内置/第三方统一入口）。
    ///
    /// 不再建立触发词索引：路由在每次查询时按注册表元数据判定（权威来源即 `PluginMetadata`），
    /// 因此同名触发词可以并存——多个插件同时命中时按 `(kind != Builtin, priority, plugin_id)` 确定性裁决。
    /// `enabled` 为当前持久化启用状态：禁用插件仅登记不参与路由（启用恢复即改回该状态位）。
    pub fn register_plugin(
        &self,
        plugin: Arc<dyn Plugin>,
        metadata: Arc<PluginMetadata>,
        enabled: bool,
    ) {
        debug!(
            plugin_id = metadata.id.as_str(),
            mode = ?metadata.mode,
            enabled,
            "插件注册完成"
        );
        self.plugin_registry.register(plugin, metadata.clone());
        self.set_plugin_enabled_state(&metadata.id, enabled);
        self.recompute_has_selection_consumer();
    }

    /// 注册内置插件及其自声明的 `BuiltinPanelPolicy`（统一入口）。
    ///
    /// 参数：`plugin` - 插件实例；`metadata` - 插件级元数据；`enabled` - 持久化启用态；
    ///       `panel_policy` - 插件自声明的面板策略。
    /// 返回：无。
    pub fn register_builtin_plugin(
        &self,
        plugin: Arc<dyn Plugin>,
        metadata: Arc<PluginMetadata>,
        enabled: bool,
        panel_policy: BuiltinPanelPolicy,
    ) {
        let plugin_id = metadata.id.clone();
        self.register_plugin(plugin, metadata, enabled);
        self.panel_policies.insert(plugin_id, panel_policy);
    }

    /// 注入 Plugin Inspector 与宿主事件端口（仅 `route_query_ui` 在调试模式开启时录制并通知）。
    ///
    /// 参数：`inspector` - 调试面板记录器；`host` - 宿主事件端口。
    /// 返回：无。
    pub fn set_inspector_and_host(&self, inspector: Arc<Inspector>, host: Arc<dyn Host>) {
        *self.inspector.write() = Some(inspector);
        *self.host.write() = Some(host);
    }

    /// 会话归属该插件时结束会话（注销与禁用共用：两者语义都是「该插件不再可路由」）。
    fn drop_owned_session(&self, plugin_id: &str) {
        let owned = {
            let session = self.active_session.read();
            matches!(&session.owner, SessionOwner::Plugin(identity) if identity.plugin_id == plugin_id)
        };
        if owned {
            self.reset_session(true);
        }
    }

    /// 注销一个插件：移除注册、面板策略与启用状态；重置其热路径熔断状态并推进查询版本使在途提交门控失效；
    /// 活动会话属于该插件时执行会话重置。
    pub fn unregister_plugin(&self, plugin_id: &str) {
        self.plugin_registry.unregister(plugin_id);
        self.panel_policies.remove(plugin_id);
        self.enabled_plugins.remove(plugin_id);
        self.clipboard_third_party_plugins.write().remove(plugin_id);
        self.recompute_has_selection_consumer();
        self.trigger_circuit_breaker.reset(plugin_id);
        self.query_revision.fetch_add(1, Ordering::AcqRel);

        self.drop_owned_session(plugin_id);
    }

    /// 写入插件级启用状态（路由与 wake_plugin 启用校验共用同一状态源）。
    fn set_plugin_enabled_state(&self, plugin_id: &str, enabled: bool) {
        if enabled {
            self.enabled_plugins.insert(plugin_id.to_string());
        } else {
            self.enabled_plugins.remove(plugin_id);
        }
    }

    /// 查询插件级启用状态（wake_plugin 启用校验；禁用插件不可被热键唤醒）。
    pub fn is_plugin_enabled(&self, plugin_id: &str) -> bool {
        self.enabled_plugins.contains(plugin_id)
    }

    /// 插件启用状态变更：禁用 → 该插件立即退出路由（搜索不再路由到它）并结束其会话；
    /// 启用 → 恢复路由资格；并异步通知插件 `on_enabled_changed` 钩子。插件实例仍保留在 registry 中，不销毁。
    /// 参数：`plugin_id` - 目标插件 ID；`enabled` - 最新启用状态。
    /// 返回：无。
    pub fn set_plugin_enabled(&self, plugin_id: &str, enabled: bool) {
        self.set_plugin_enabled_state(plugin_id, enabled);
        self.recompute_has_selection_consumer();
        if !enabled {
            self.query_revision.fetch_add(1, Ordering::AcqRel);
            self.drop_owned_session(plugin_id);
        }
        if let Some(plugin) = self.plugin_registry.get(plugin_id) {
            crate::runtime::spawn(async move {
                plugin.on_enabled_changed(enabled).await;
            });
        }
    }

    /// 退出前并发调用全部已注册插件的 `shutdown` 钩子，超时后记录告警并返回。
    /// 参数：`timeout` - 全部插件关停的最大等待时长。
    /// 返回：无。
    pub async fn shutdown_all_plugins(&self, timeout: Duration) {
        let plugins = self.plugin_registry.get_all();
        if plugins.is_empty() {
            return;
        }
        let pending = plugins.into_iter().map(|plugin| {
            Box::pin(async move {
                plugin.shutdown().await;
            })
        });
        if tokio::time::timeout(timeout, futures_util::future::join_all(pending))
            .await
            .is_err()
        {
            warn!(
                timeout_ms = timeout.as_millis() as u64,
                "部分插件未在超时内完成 shutdown，跳过剩余等待"
            );
        }
    }

    /// 设置 HostApi 引用。
    pub fn set_host_api(&self, host_api: Arc<HostApi>) {
        *self.host_api.write() = Some(host_api);
    }

    /// 设置候选管道快照（同步原子替换 `Arc<CandidatePipeline>`）。
    pub fn set_candidate_pipeline(&self, pipeline: CandidatePipeline) {
        *self.candidate_pipeline.write() = Arc::new(pipeline);
    }

    /// 设置搜索管道。
    pub fn set_search_pipeline(&self, pipeline: SearchPipeline) {
        *self.last_top_k.write() = pipeline.top_k();
        *self.search_pipeline.write() = Some(pipeline);
    }

    /// 设置缓存的候选项，并同步更新 `{selection}` 静态消费者门控标志。
    pub fn set_cached_candidates(&self, candidates: CachedCandidateData) {
        let arc_candidates = Arc::new(candidates);
        self.update_static_selection_flag(&arc_candidates);
        *self.cached_candidates.write() = arc_candidates;
    }

    /// 设置配置只读端口并立即同步缓存的热路径配置（窗口行为、动作快捷键与 `{selection}` 消费者门控）。
    ///
    /// 参数：`config_reader` - 实现 [`ConfigReader`] 的配置只读端口。
    /// 返回：无。
    pub fn set_config_reader(&self, config_reader: Arc<dyn ConfigReader>) {
        *self.config_reader.write() = Some(config_reader);
        self.sync_cached_settings();
        self.recompute_has_selection_consumer();
    }

    /// 当前是否存在任意 `{selection}` 系统参数消费者（静态候选含 `{selection}` 或已启用带 `Clipboard` 权限的第三方插件）。
    pub fn has_selection_consumer(&self) -> bool {
        self.has_selection_consumer.load(Ordering::Acquire)
    }

    /// 判断目标插件在被单独唤醒或触发锁入时是否需要采集 `{selection}`（仅拥有 `Clipboard` 权限的第三方插件为 `true`）。
    ///
    /// 参数：`plugin_id` - 目标插件 ID。
    /// 返回：目标为第三方插件且获授 `PluginPermission::Clipboard` 时返回 `true`，否则返回 `false`。
    pub(super) fn plugin_needs_selection(&self, plugin_id: &str) -> bool {
        self.plugin_registry
            .get_metadata(plugin_id)
            .is_some_and(|meta| meta.kind == PluginKind::ThirdParty)
            && self
                .clipboard_third_party_plugins
                .read()
                .contains_key(plugin_id)
    }

    /// 扫描静态候选缓存更新 `has_static_selection_candidate` 并刷新聚合门控标志。
    ///
    /// 参数：`candidates` - 最新候选缓存快照。
    pub(super) fn update_static_selection_flag(&self, candidates: &CachedCandidateData) {
        let has_static = candidates
            .get_candidates()
            .iter()
            .any(|candidate| TemplateParser::has_selection_param(candidate.target.payload()));
        self.has_static_selection_candidate
            .store(has_static, Ordering::Release);
        self.recompute_has_selection_consumer();
    }

    /// 记录或移除第三方插件的 `PluginPermission::Clipboard` 权限并刷新 `{selection}` 消费者门控标志。
    ///
    /// 参数：`plugin_id` - 第三方插件 ID；`component_ids` - 该插件暴露的组件 ID 列表；`has_clipboard` - 是否拥有 `Clipboard` 权限。
    pub(super) fn record_third_party_clipboard_permission(
        &self,
        plugin_id: &str,
        component_ids: Vec<String>,
        has_clipboard: bool,
    ) {
        if has_clipboard {
            self.clipboard_third_party_plugins
                .write()
                .insert(plugin_id.to_string(), component_ids);
        } else {
            self.clipboard_third_party_plugins.write().remove(plugin_id);
        }
        self.recompute_has_selection_consumer();
    }

    /// 根据静态候选标志与已启用且持 `Clipboard` 权限的第三方插件表，重算并发布 `has_selection_consumer`。
    pub(super) fn recompute_has_selection_consumer(&self) {
        if self.has_static_selection_candidate.load(Ordering::Acquire) {
            self.has_selection_consumer.store(true, Ordering::Release);
            return;
        }
        let reader = self.config_reader();
        let has_enabled_clipboard_plugin =
            self.clipboard_third_party_plugins
                .read()
                .iter()
                .any(|(plugin_id, comp_ids)| {
                    if comp_ids.is_empty() {
                        return self.is_plugin_enabled(plugin_id);
                    }
                    comp_ids.iter().any(|cid| {
                        if let Some(mapped_pid) = self.plugin_component_to_id.get(cid) {
                            self.is_plugin_enabled(mapped_pid.value())
                        } else {
                            reader.as_ref().is_none_or(|r| r.is_enabled(cid))
                        }
                    })
                });
        self.has_selection_consumer
            .store(has_enabled_clipboard_plugin, Ordering::Release);
    }

    /// 注入运行态快照落盘回调（供记录反馈或确认后异步触发 `runtime_state.json` 持久化）。
    ///
    /// 参数：`flusher` - 线程安全的运行态刷盘回调。
    /// 返回：无。
    pub fn set_runtime_state_flusher(&self, flusher: RuntimeStateFlusher) {
        *self.runtime_state_flusher.write() = Some(flusher);
    }

    /// 读取配置只读端口（未注入时为 None——CLI 场景不注入，相关逻辑直接降级）。
    pub(super) fn config_reader(&self) -> Option<Arc<dyn ConfigReader>> {
        self.config_reader.read().as_ref().cloned()
    }

    /// 注入后端翻译服务（kernel 注入；CLI 场景不注入，locale 降级为空串）。
    pub fn set_i18n_manager(&self, i18n: Arc<I18nManager>) {
        *self.i18n.write() = Some(i18n);
    }

    /// 注入 `PluginManager` 弱引用（供投影内置插件配置候选项的可读副标题）。
    /// 参数：`plugin_manager` - 插件管理器弱引用。
    pub fn set_plugin_manager(
        &self,
        plugin_manager: std::sync::Weak<super::plugin_manager::PluginManager>,
    ) {
        *self.plugin_manager.write() = plugin_manager;
    }

    /// 按候选 ID 与全局单调缓存版本号只读查询内置命令原始载荷（供搜索窗精确映射主题自适应图标，不污染 `plugin-api`）。
    ///
    /// 使用 `CachedCandidateData::version()`（进程级单调递增）而非实例局部 `generation()`，
    /// 确保每次全量刷新重建缓存后版本号严格递增，杜绝旧列表 ID 错配新候选图标。
    ///
    /// 参数：`id` - 候选项 ID；`candidate_version` - `RoutedQuery::candidate_version` 携带的缓存快照版本号。
    /// 返回：版本号匹配且目标为 `ExecutionTarget::BuiltinCommand` 时返回载荷字符串，否则返回 `None`。
    pub fn builtin_command_target(
        &self,
        id: CandidateId,
        candidate_version: u64,
    ) -> Option<String> {
        let cached = self.cached_candidates.read();
        if cached.version() != candidate_version {
            return None;
        }
        match &cached.get_candidate(id)?.target {
            hare_plugin_api::ExecutionTarget::BuiltinCommand(payload) => Some(payload.clone()),
            _ => None,
        }
    }

    /// 当前界面语言；未注入翻译服务时返回空串（远端插件兼容空串）。
    pub(super) fn current_locale(&self) -> String {
        self.i18n
            .read()
            .as_ref()
            .map(|i| i.current_language())
            .unwrap_or_default()
    }

    /// 注入会话状态推送回调（宿主安装 `Host` 后调用；无窗口场景使用 NoopHost）。
    pub fn set_session_emitter(&self, emitter: SessionStateEmitter) {
        *self.session_emitter.write() = Some(emitter);
    }

    /// 返回调度器持有的共享隐式反馈存储（供 `SmartTriggerConfigComponent` 挂载同一权威实例）。
    pub fn feedback_store(&self) -> Arc<TriggerFeedbackStore> {
        Arc::clone(&*self.feedback_store.read())
    }

    /// 注入或替换隐式反馈存储实例（用于测试或内核装配阶段统一实例）。
    pub fn set_feedback_store(&self, store: Arc<TriggerFeedbackStore>) {
        *self.feedback_store.write() = store;
    }

    /// 查询指定插件是否启用第一候选项智能触发（禁用仅影响第一候选触发，不影响短指令与热键）。
    pub fn is_smart_trigger_enabled(&self, plugin_id: &str) -> bool {
        !self.smart_trigger_disabled.contains(plugin_id)
    }

    /// 运行时切换指定插件的第一候选项智能触发开关（true = 启用，false = 禁用）。
    pub fn set_smart_trigger_enabled(&self, plugin_id: &str, enabled: bool) {
        if enabled {
            self.smart_trigger_disabled.remove(plugin_id);
        } else {
            self.smart_trigger_disabled.insert(plugin_id.to_string());
        }
    }

    /// 批量替换智能触发禁用插件集合（由 `kernel::init` 与 `smart-trigger-config` 变更事件同步调用）。
    pub fn apply_smart_trigger_disabled(&self, disabled_plugins: &[String]) {
        let next: HashSet<&str> = disabled_plugins
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .collect();
        self.smart_trigger_disabled
            .retain(|id| next.contains(id.as_str()));
        for id in next {
            self.smart_trigger_disabled.insert(id.to_string());
        }
    }

    /// 组件注册中心引用（管道重建）。
    pub fn components(&self) -> &PluginComponentRegistry {
        &self.components
    }

    /// 插件注册中心引用。
    pub fn plugin_registry(&self) -> &Arc<PluginRegistry> {
        &self.plugin_registry
    }

    /// 清空最近一次 UI 查询的动态触发解析表。
    pub(super) fn clear_active_dynamic_triggers(&self) {
        *self.active_dynamic_triggers.write() = DynamicTriggerTable::default();
    }

    /// 触发已注入的运行态落盘回调（生产装配层注入 5s 防抖调度；经阻塞线程池调用以兼容同步刷盘回调）。
    /// 未注入回调（CLI/单测）时静默跳过。
    pub(super) fn schedule_runtime_state_flush(&self) {
        if let Some(flusher) = self.runtime_state_flusher.read().clone() {
            drop(runtime::spawn_blocking(move || {
                flusher();
            }));
        }
    }

    // ==================== 会话维护 ====================

    /// 原子进入宿主会话投影并更新默认搜索子状态（确认路径使用，无查询版本门控）。
    ///
    /// 参数：`view` - 目标宿主形态；`sub_state` - 默认搜索子状态。
    /// 返回：本次提交对应的权威会话代际。
    pub(super) fn enter_host_session_with_sub_state(
        &self,
        view: HostView,
        sub_state: SearchSubState,
    ) -> u64 {
        self.enter_session_inner(
            SessionOwner::Host(view),
            None,
            false,
            None,
            Some(sub_state),
            None,
        )
        .expect("无门控宿主会话提交不可失败")
    }

    /// 带查询版本门控的宿主会话投影写入：在持有 `active_session` 写锁期间复核 `gate.is_current()`。
    ///
    /// 参数：`view` - 目标宿主形态；`sub_state` - 默认搜索子状态；`gate` - UI 查询版本门控。
    /// 返回：提交成功返回该次写入对应的权威代际 `Some(generation)`；若已被新请求取代返回 `None`。
    pub(super) fn enter_host_session_gated(
        &self,
        view: HostView,
        sub_state: SearchSubState,
        gate: &QueryRevisionGate,
    ) -> Option<u64> {
        self.enter_session_inner(
            SessionOwner::Host(view),
            None,
            false,
            Some(gate),
            Some(sub_state),
            None,
        )
    }

    /// 投递插件会话投影（投递语义）：无条件推送，不按投影变化裁剪。
    ///
    /// 不变式：插件的归属/交互契约/输入匹配模型**只能**经事件送达前端（查询响应不含这些字段），
    /// 而前端可在不发任何 IPC 的情况下本地退出面板（后端无从观测），故"投影未变"
    /// 不能作为"前端已持有交互契约"的依据——命中路径必须每次投递，否则同面板重入会
    /// 丢失交互契约（Escape 等按键失效）。此处不得按投影变化"优化"为变更通知。
    ///
    /// 参数：`identity` - 插件会话身份；`content` - 唤醒路径的面板渲染载荷。
    /// 返回：插件仍处于启用态并成功提交时返回权威代际 `Some(generation)`；若期间已禁用/注销返回 `None`。
    pub(super) fn deliver_plugin_session(
        &self,
        identity: PluginIdentity,
        content: Option<PluginPanelContent>,
    ) -> Option<u64> {
        self.enter_session_inner(
            SessionOwner::Plugin(identity),
            content,
            true,
            None,
            None,
            None,
        )
    }

    /// 带查询版本门控的插件会话投递：在持有 `active_session` 写锁期间同时复核 `gate.is_current()` 与插件启用态。
    ///
    /// 参数：`identity` - 插件会话身份；`content` - 可选面板载荷；`gate` - 查询/唤醒版本门控；
    ///       `snapshot` - 可选系统参数快照（热键唤醒路径在锁内原子写入，避免过期唤醒污染快照）。
    /// 返回：成功提交返回权威代际 `Some(generation)`；已过期或插件已禁用/注销返回 `None`。
    pub(super) fn deliver_plugin_session_gated(
        &self,
        identity: PluginIdentity,
        content: Option<PluginPanelContent>,
        gate: &QueryRevisionGate,
        snapshot: Option<ParameterSnapshot>,
    ) -> Option<u64> {
        self.enter_session_inner(
            SessionOwner::Plugin(identity),
            content,
            true,
            Some(gate),
            None,
            snapshot,
        )
    }

    /// 会话投影写入内部实现：`content` 为唤醒路径的面板渲染载荷，`deliver` 为投递语义
    /// （无条件推送，语义见 `deliver_plugin_session`）。
    ///
    /// 在持有 `active_session` 写锁期间复核可选版本门控与插件启用状态，保证状态写入与代际计算原子一致；
    /// 锁顺序遵循 `active_session` → `search_state` → `parameter_snapshot`（与 `apply_session_reset_locked` 一致）。
    /// 返回：成功提交（含投影未变）时返回当前权威代际 `Some(generation)`；被门控或禁用拦截时返回 `None`。
    fn enter_session_inner(
        &self,
        owner: SessionOwner,
        content: Option<PluginPanelContent>,
        deliver: bool,
        gate: Option<&QueryRevisionGate>,
        search_sub_state: Option<SearchSubState>,
        snapshot: Option<ParameterSnapshot>,
    ) -> Option<u64> {
        debug_assert!(
            content.is_none() || matches!(owner, SessionOwner::Plugin(_)),
            "面板渲染载荷只属于插件会话"
        );
        let mut session = self.active_session.write();
        if let Some(gate) = gate
            && !gate.is_current()
        {
            return None;
        }
        if let SessionOwner::Plugin(ref identity) = owner
            && !self.is_plugin_enabled(&identity.plugin_id)
        {
            return None;
        }
        if let Some(sub_state) = search_sub_state {
            *self.search_state.write() = sub_state;
        }
        if let Some(snap) = snapshot {
            *self.parameter_snapshot.lock() = snap;
        }
        let changed = session.owner != owner;
        // 代际随会话投影写入递增（单一数据源：ActiveSession.generation）。
        let generation = if changed {
            let next = session.generation + 1;
            *session = ActiveSession {
                generation: next,
                owner: owner.clone(),
            };
            next
        } else {
            session.generation
        };
        let should_push = changed || deliver;
        drop(session);
        if should_push {
            self.push_session_state(generation, &owner, content);
        }
        Some(generation)
    }

    /// 按会话代际、归属与可选面板载荷构造强类型 `SessionStateEvent`。
    fn build_session_state_event(
        &self,
        generation: u64,
        owner: &SessionOwner,
        content: Option<PluginPanelContent>,
    ) -> SessionStateEvent {
        match owner {
            SessionOwner::Host(view) => SessionStateEvent::Host {
                generation,
                view: *view,
            },
            SessionOwner::Plugin(identity) => SessionStateEvent::Plugin {
                generation,
                identity: identity.clone(),
                interaction: self.resolve_interaction(identity),
                panel_content: content.map(Box::new),
            },
        }
    }

    /// 推送会话状态事件（无 emitter 的 CLI 场景直接跳过）。
    ///
    /// 事件载荷按 `owner` 分派：宿主会话不带插件字段；插件会话在投递时解析交互契约
    /// （不入会话身份：配置变更需即时生效，且不参与代际比较）。
    fn push_session_state(
        &self,
        generation: u64,
        owner: &SessionOwner,
        content: Option<PluginPanelContent>,
    ) {
        let Some(emitter) = self.session_emitter.read().clone() else {
            return;
        };
        let event = self.build_session_state_event(generation, owner, content);
        emitter(event);
    }

    /// 解析插件交互契约 —— 注册中心查不到时按宿主默认键降级并告警。
    ///
    /// 该状态可由用户操作稳定到达（卸载/禁用与在途查询并发：查询返回后写入投影时插件已注销），
    /// 故只降级不 panic。
    fn resolve_interaction(&self, identity: &PluginIdentity) -> PanelInteraction {
        match self.plugin_registry.get(&identity.plugin_id) {
            Some(plugin) => plugin.interaction_policy(),
            None => {
                warn!(
                    plugin_id = identity.plugin_id.as_str(),
                    "会话归属的插件不在注册中心，交互契约按宿主默认降级"
                );
                PanelInteraction::default()
            }
        }
    }

    /// 会话重置：参数面板/行内参数/搜索恒重置；插件模式仅当 `reset_plugins` 为 true 时重置
    /// （支持隐藏/显示间保持插件面板状态）。返回 true 表示实际执行了重置。
    pub fn reset_session(&self, reset_plugins: bool) -> bool {
        let mut session = self.active_session.write();
        let should_reset = match &session.owner {
            SessionOwner::Plugin(_) => reset_plugins,
            SessionOwner::Host(view) => *view != HostView::None,
        };
        if !should_reset {
            return false;
        }
        let changed = self.apply_session_reset_locked(&mut session);
        drop(session);
        self.clear_active_dynamic_triggers();
        // 会话结束投影：唯一事件通道推送（原 session-reset 事件已删除）。
        if let Some(generation) = changed {
            self.push_session_state(generation, &SessionOwner::Host(HostView::None), None);
        }
        true
    }

    /// 仅当当前活动会话仍处于调用方预期代际且期间未产生新查询或唤醒时，将后端会话复位至 `HostView::None`。
    ///
    /// 供「确认后立即隐藏窗口」链路在 `route_confirm` 执行完成后清理后端会话，
    /// 避免并发重新唤起或新查询开始后误清新的会话归属与参数快照。
    /// 参数：`expected_generation` - 发起确认时的会话代际；`expected_query_revision` - 发起确认前观测到的查询版本。
    /// 返回：实际执行了会话复位时返回 `true`；若会话已结束、代际或查询版本已推进则返回 `false`。
    pub fn reset_session_if_unchanged(
        &self,
        expected_generation: u64,
        expected_query_revision: u64,
    ) -> bool {
        let mut session = self.active_session.write();
        if session.owner.is_ended()
            || session.generation != expected_generation
            || self.query_revision.load(Ordering::Acquire) != expected_query_revision
        {
            return false;
        }
        let changed = self.apply_session_reset_locked(&mut session);
        drop(session);
        self.clear_active_dynamic_triggers();
        if let Some(generation) = changed {
            self.push_session_state(generation, &SessionOwner::Host(HostView::None), None);
        }
        true
    }

    /// 在已持有 `active_session` 写锁的前提下执行会话复位状态清理。
    ///
    /// 参数：`session` - 活动会话可变引用。
    /// 返回：会话原本处于活跃态并完成切换时返回递增后的新代际，否则返回 `None`。
    fn apply_session_reset_locked(&self, session: &mut ActiveSession) -> Option<u64> {
        let changed = !session.owner.is_ended();
        let next_generation = if changed {
            let generation = session.generation + 1;
            *session = ActiveSession {
                generation,
                owner: SessionOwner::Host(HostView::None),
            };
            // 会话重置后使在途 UI 查询门控立即失效，防止慢响应在重置后复活面板
            self.query_revision.fetch_add(1, Ordering::AcqRel);
            Some(generation)
        } else {
            None
        };
        // 默认搜索子状态重置（InlineParam/ParamPanel 属本调度器内嵌状态；
        // 插件面板状态由插件自己管理，宿主不感知）。
        *self.search_state.write() = SearchSubState::Search;
        *self.parameter_snapshot.lock() = ParameterSnapshot::empty();
        next_generation
    }

    /// 当前活动会话（克隆）。
    pub fn current_session(&self) -> ActiveSession {
        self.active_session.read().clone()
    }

    /// 当前会话形态的 snake_case 词（CLI `/v1/session` 等只读场景）。
    pub fn current_view_str(&self) -> &'static str {
        // 形态词是 'static：单次加锁读数后守卫即释放，无非原子多次读取。
        self.active_session.read().owner.view_str()
    }

    /// 当前会话代际。
    pub fn current_generation(&self) -> u64 {
        self.active_session.read().generation
    }

    /// 当前 UI 查询与唤醒共享版本号。
    ///
    /// 返回：单调递增的查询版本计数，供后台确认收尾校验期间是否产生了新查询或新唤醒。
    pub fn current_query_revision(&self) -> u64 {
        self.query_revision.load(Ordering::Acquire)
    }

    /// 读取当前会话已捕获的系统参数快照副本。
    ///
    /// 供 `PluginHostCallHandler` 在第三方插件调用 `host/parameter.resolve` 且 `snapshot == None`
    /// 时读取唤醒期捕获的真实上下文快照。
    pub fn current_parameter_snapshot(&self) -> ParameterSnapshot {
        self.parameter_snapshot.lock().clone()
    }

    /// 重新推送当前会话投影（配置变更后调用，面板内调整防抖等即时生效）。
    pub fn reemit_current_session(&self) {
        let session = self.active_session.read().clone();
        if session.owner.is_ended() {
            return;
        }
        self.push_session_state(session.generation, &session.owner, None);
    }

    /// 获取当前权威会话状态的强类型快照事件。
    ///
    /// 与 `reemit_current_session` 不同，当会话已结束（`HostView::None`）时仍返回
    /// `SessionStateEvent::Host { generation, view: HostView::None }`，供前端在广播通道
    /// 发生 `Lagged` 丢包后完整复位本地面板与桥接态。
    pub fn snapshot_current_session_event(&self) -> SessionStateEvent {
        let session = self.active_session.read().clone();
        self.build_session_state_event(session.generation, &session.owner, None)
    }

    /// 搜索栏唤醒：推进查询版本并捕获系统参数快照。
    ///
    /// 推进 `query_revision` 使唤醒前残留的在途 UI 查询失效，同时阻止旧隐藏确认任务的后置复位覆盖本次新快照。
    /// 返回：成功返回 `Ok(())`；未注入 `HostApi` 时返回 `NotInitialized`。
    pub async fn on_search_bar_wake(&self) -> Result<(), SessionDispatcherError> {
        let host_api = self.host_api.read().clone().ok_or_else(|| {
            SessionDispatcherError::NotInitialized(
                "HostApi not initialized in SessionDispatcher".to_string(),
            )
        })?;
        self.query_revision.fetch_add(1, Ordering::AcqRel);
        let include_selection = self.has_selection_consumer();
        let snapshot = host_api
            .capture_parameter_snapshot_with(include_selection)
            .await;
        *self.parameter_snapshot.lock() = snapshot;
        debug!(include_selection, "📸 搜索栏唤醒，系统参数快照已捕获");
        Ok(())
    }

    /// 热键唤醒插件（独立插件）：委托 `wake_plugin_with_input(plugin_id, "", false)` 执行空查询唤醒。
    pub async fn wake_plugin(&self, plugin_id: &str) -> Result<(), SessionDispatcherError> {
        self.wake_plugin_with_input(plugin_id, "", false).await
    }

    /// 带初始输入唤醒独立插件（Panel 形态）：捕获参数快照 → 传参查询 → 进入全页面接管会话。
    pub async fn wake_plugin_with_input(
        &self,
        plugin_id: &str,
        initial_input: &str,
        auto_confirm: bool,
    ) -> Result<(), SessionDispatcherError> {
        self.wake_plugin_with_input_checked(plugin_id, initial_input, auto_confirm)
            .await
            .map(|_| ())
    }

    /// 带提交状态返回的独立插件唤醒内部实现：成功提交返回 `Ok(Some(panel_type))`（已规范化），被更新的请求取代已放弃返回 `Ok(None)`。
    pub(super) async fn wake_plugin_with_input_checked(
        &self,
        plugin_id: &str,
        initial_input: &str,
        auto_confirm: bool,
    ) -> Result<Option<String>, SessionDispatcherError> {
        // 启用校验：禁用插件不可被热键唤醒（前端热键表可能残留过期条目，
        // 后端为权威裁决，与触发词路由的「禁用即不路由」语义一致）。
        if !self.is_plugin_enabled(plugin_id) {
            return Err(SessionDispatcherError::InvalidState(format!(
                "热键唤醒的插件未启用: {}",
                plugin_id
            )));
        }
        // 形态校验：仅 panel 形态插件可热键唤醒（后端权威裁决，行内插件即使声明 hotkey 也被拒绝）
        let meta = self.plugin_registry.get_metadata(plugin_id);
        if let Some(ref meta) = meta
            && meta.mode != PluginMode::Panel
        {
            return Err(SessionDispatcherError::InvalidState(format!(
                "热键唤醒的插件 {} 为行内形态（mode=inline），仅 panel 形态插件可热键唤醒",
                plugin_id
            )));
        }
        // 版本门控：唤醒与会写会话的查询共用同一版本域——占用版本号使在途 UI 查询过期，
        // 查询返回后校验自身是否仍为最新，过期则丢弃（不写快照、不进入会话）。
        let gate = self.next_gate();

        let host_api: Arc<HostApi> = self.host_api.read().clone().ok_or_else(|| {
            SessionDispatcherError::NotInitialized(
                "HostApi not initialized in SessionDispatcher".to_string(),
            )
        })?;
        let include_selection = self.plugin_needs_selection(plugin_id);
        let snapshot = host_api
            .capture_parameter_snapshot_with(include_selection)
            .await;

        let plugin = self.plugin_registry.get(plugin_id).ok_or_else(|| {
            SessionDispatcherError::InvalidState(format!("热键唤醒的插件不存在: {}", plugin_id))
        })?;

        let trace_id = crate::utils::trace_id::generate_trace_id();
        let mut ctx = PluginContext::new(&trace_id);
        ctx.with_query(trace_id.clone());
        ctx.with_plugin_id(plugin_id.to_string());
        ctx.locale = self.current_locale();
        ctx.set_query_revision_gate(gate.clone());
        let query = Query {
            id: trace_id,
            raw_query: initial_input.to_string(),
            search_term: initial_input.to_string(),
            confirm: auto_confirm,
            is_paste: false,
        };

        let response = plugin.query(&ctx, &query).await.map_err(|e| {
            error!(
                target = plugin_id,
                error = %e,
                "热键唤醒插件查询失败"
            );
            SessionDispatcherError::PluginError(e.to_string())
        })?;

        // 提交门控：查询期间若有更新的同域请求进入后端或插件已被禁用/注销，
        // 丢弃结果返回 Ok(None)（不写快照、不进入会话、不显示窗口）。
        if self.is_query_stale(Some(&gate)) || !self.is_plugin_enabled(plugin_id) {
            return Ok(None);
        }

        let (view, normalized_panel_type, content) = match response {
            QueryResponse::CustomPanel {
                panel_type,
                data,
                actions,
                keep_search_bar,
            } => {
                debug_assert!(
                    !keep_search_bar,
                    "热键唤醒插件 {} 返回 keep_search_bar=true（行内面板）——热键唤醒仅支持全页面接管（PluginImmersive），插件契约违约",
                    plugin_id
                );
                let view = if keep_search_bar {
                    PluginView::Panel
                } else {
                    PluginView::Immersive
                };
                // 第三方插件 panel_type 统一为 third-party:<id>（前端 provider 匹配契约）
                let normalized = Self::normalize_panel_type(
                    &Some(plugin_id.to_string()),
                    meta.as_ref()
                        .map(|m| m.kind)
                        .unwrap_or(PluginKind::ThirdParty),
                    &panel_type,
                );
                (
                    view,
                    normalized.clone(),
                    Some(PluginPanelContent {
                        panel_type: normalized,
                        data,
                        actions: actions.into_iter().map(ResultActionDto::from).collect(),
                    }),
                )
            }
            _ => {
                warn!(
                    target = plugin_id,
                    "热键唤醒插件未返回 CustomPanel 面板响应"
                );
                return Err(SessionDispatcherError::PluginError(format!(
                    "热键唤醒的插件 {} 未返回 CustomPanel 面板响应",
                    plugin_id
                )));
            }
        };
        // 独立面板（PluginView::Immersive）隐藏搜索栏、使用 route_query_panel 交互，
        // 保留按 trigger_keywords 推导的镜像模型，不写入 InputMatch::Locked 以免劫持 route_query_ui。
        let trigger_keywords = meta
            .as_ref()
            .map(|m| m.trigger_keywords.clone())
            .unwrap_or_default();
        let input_match =
            (!trigger_keywords.is_empty()).then_some(InputMatch::Keywords { trigger_keywords });
        if self
            .deliver_plugin_session_gated(
                PluginIdentity {
                    plugin_id: plugin_id.to_string(),
                    view,
                    input_match,
                },
                content,
                &gate,
                Some(snapshot),
            )
            .is_none()
        {
            return Ok(None);
        }
        info!(
            target = plugin_id,
            presentation = view.as_str(),
            "唤醒插件会话"
        );
        self.clear_active_dynamic_triggers();
        // 显示窗口前再次复核门控与启用态，防止提交瞬间被禁用或新请求抢占后误弹出窗口。
        if !gate.is_current() || !self.is_plugin_enabled(plugin_id) {
            return Ok(None);
        }
        // 成功唤醒后统一确保窗口可见（热键与候选项确认两条唤醒路径共用；
        // show_window 幂等，窗口已可见时无副作用）。
        host_api.show_window().await;
        Ok(Some(normalized_panel_type))
    }
}
