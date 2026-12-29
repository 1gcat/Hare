use hare_plugin_api::config::{ComponentType, Configurable};
use hare_plugin_api::{
    ActionExecutor, DataSource, KeywordInjector, KeywordOptimizer, Plugin, PluginMetadata,
    ScoreBooster, SearchEngine,
};
use hare_plugin_protocol::PluginPermission;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::Arc;

/// 第三方插件运行期组件包 —— 在 `PluginManager → ConfigManager → SessionDispatcher` 间流转的纯 trait 对象集合。
///
/// 仅持有 `hare_plugin_api` 抽象 trait 对象与插件级元数据，与具体进程宿主实现解耦。
#[derive(Clone)]
pub struct PluginBundle {
    /// 插件唯一标识，对应 `manifest.toml` 中的 `plugin.id`。
    pub plugin_id: String,
    /// 插件级静态元数据快照（供 `SessionDispatcher` 写入插件注册表）。
    pub metadata: Arc<PluginMetadata>,
    /// 全部可配置组件句柄（供 `ConfigManager` 统一注册、注销与回滚）。
    pub configurables: Vec<Arc<dyn Configurable>>,
    /// 数据源组件集合。
    pub data_sources: Vec<Arc<dyn DataSource>>,
    /// 动作执行器组件集合。
    pub action_executors: Vec<Arc<dyn ActionExecutor>>,
    /// 搜索引擎组件集合。
    pub search_engines: Vec<Arc<dyn SearchEngine>>,
    /// 分数增强器组件集合。
    pub score_boosters: Vec<Arc<dyn ScoreBooster>>,
    /// 关键词优化器组件集合。
    pub keyword_optimizers: Vec<Arc<dyn KeywordOptimizer>>,
    /// 关键词注入器组件集合。
    pub keyword_injectors: Vec<Arc<dyn KeywordInjector>>,
    /// 交互式插件组件集合。
    pub plugins: Vec<Arc<dyn Plugin>>,
    /// 加载期从 `manifest.toml` `[permissions].allow` 冻结的高危权限集合。
    pub permissions: HashSet<PluginPermission>,
}

impl std::fmt::Debug for PluginBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginBundle")
            .field("plugin_id", &self.plugin_id)
            .field("configurables", &self.configurables.len())
            .field("data_sources", &self.data_sources.len())
            .field("action_executors", &self.action_executors.len())
            .field("search_engines", &self.search_engines.len())
            .field("score_boosters", &self.score_boosters.len())
            .field("keyword_optimizers", &self.keyword_optimizers.len())
            .field("keyword_injectors", &self.keyword_injectors.len())
            .field("plugins", &self.plugins.len())
            .field("permissions", &self.permissions)
            .finish()
    }
}

/// 事务确认发送端包装类型（满足事件总线 `Clone` 约束与至多一次回复）。
type OpAckSender<T> = Arc<Mutex<Option<tokio::sync::oneshot::Sender<Result<T, String>>>>>;

/// 跨职责域事务操作确认回执 —— 贯穿 `PluginManager → ConfigManager → SessionDispatcher`。
///
/// 封装一次性 `oneshot::Sender<Result<T, String>>`，允许在广播事件通道中安全克隆，
/// 并保证至多回复一次。仅在 `PluginManager`、`ConfigManager`、`SessionDispatcher` 间流转。
#[derive(Clone, Debug)]
pub struct PluginOpAck<T = ()> {
    /// 一次性确认通道发送端；首次调用 [`PluginOpAck::reply`] 时取出消费，避免重复发送。
    sender: OpAckSender<T>,
}

impl<T> PluginOpAck<T> {
    /// 创建配对的确认回执与接收端。
    ///
    /// 参数：无。
    /// 返回：`(PluginOpAck<T>, oneshot::Receiver<Result<T, String>>)`。
    pub fn pair() -> (Self, tokio::sync::oneshot::Receiver<Result<T, String>>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (
            Self {
                sender: Arc::new(Mutex::new(Some(tx))),
            },
            rx,
        )
    }

    /// 回复事务操作结果；若已被其他消费方回复则静默忽略。
    ///
    /// 参数：`result` - 成功载荷 `Ok(T)` 或失败原因 `Err(msg)`。
    /// 返回：无。
    pub fn reply(&self, result: Result<T, String>) {
        if let Some(tx) = self.sender.lock().take() {
            let _ = tx.send(result);
        }
    }
}

/// 第三方插件事务化加载确认回执（`PluginOpAck<()>` 的兼容别名）。
pub type PluginLoadAck = PluginOpAck<()>;

/// 第三方插件关联配置同步操作 —— 由 `PluginManager` 经 `PluginRuntimeEvent::SyncPluginConfig`
/// 委派给 `ConfigManager` 执行，禁止 `PluginManager` 直接修改配置。
#[derive(Clone, Debug)]
pub enum PluginConfigOp {
    /// 记录第三方插件已发现的组件 ID 离线索引。
    RecordComponents {
        /// 插件唯一标识。
        plugin_id: String,
        /// 该插件暴露的组件 ID 列表。
        component_ids: Vec<String>,
    },
    /// 设置第三方插件持久化启用状态，并在全组件禁用恢复时启用非冲突组件。
    SetPersistedEnabled {
        /// 插件唯一标识。
        plugin_id: String,
        /// 目标插件级持久化启用状态。
        enabled: bool,
        /// 该插件当前已加载的组件 ID 列表（`restore_all_disabled == true` 时用于恢复判定）。
        component_ids: Vec<String>,
        /// 当 `enabled == true` 且全部组件此前禁用时，是否恢复非冲突组件启用态。
        restore_all_disabled: bool,
    },
    /// 卸载插件时原子清理 `smart-trigger-config` 残留与插件/组件持久化配置。
    PurgeOnUninstall {
        /// 待清理的第三方插件唯一标识。
        plugin_id: String,
    },
}

/// 配置变更事件。也承载第三方插件的运行时组件注册/解注册事件，
/// 通过 broadcast 通道传递给 SessionRouter。
#[derive(Clone, Debug)]
pub enum ConfigEvent {
    /// 组件配置变更
    SettingsChanged {
        component_id: String,
        component_type: ComponentType,
    },
    /// 组件启用状态变更
    EnabledChanged {
        component_id: String,
        component_type: ComponentType,
        enabled: bool,
    },
    /// 组件注册
    Registered {
        component_id: String,
        component_type: ComponentType,
    },
    /// 组件注销
    Unregistered { component_id: String },
    /// 第三方插件运行时组件已注册（携带完整 `PluginBundle` 与可选事务确认回执）
    PluginRegistered {
        /// 已在 ConfigManager 注册完成的插件组件包。
        bundle: PluginBundle,
        /// 来自 `PluginRuntimeEvent::PluginLoaded` 的确认回执；由 `SessionDispatcher` 完成 `plugin/init` 后回复。
        ack: Option<PluginLoadAck>,
    },
    /// 第三方插件运行时组件已解注册（携带被解注册的完整 `PluginBundle`）
    PluginUnregistered(PluginBundle),
}

// ── ConfigEvent 通道 ─────────────────────────────────────────────────

/// ConfigEvent 广播通道发送端
pub type ConfigEventSender = tokio::sync::broadcast::Sender<ConfigEvent>;
/// ConfigEvent 广播通道接收端
pub type ConfigEventReceiver = tokio::sync::broadcast::Receiver<ConfigEvent>;

/// 创建 ConfigEvent 广播通道
pub fn create_event_bus(capacity: usize) -> (ConfigEventSender, ConfigEventReceiver) {
    tokio::sync::broadcast::channel(capacity)
}

// ── PluginRuntimeEvent 通道（PluginManager → ConfigManager 解耦管道）──

/// PluginManager 发给 ConfigManager 的运行时事件。
///
/// CM 监听此通道：注册/解注册 Configurable，并转发为 ConfigEvent 通知 SessionRouter。
/// 这使得 PluginManager 不再直接依赖 ConfigManager。
#[derive(Clone, Debug)]
pub enum PluginRuntimeEvent {
    /// 插件组件已加载：CM 应注册所有 Configurable，然后转发 PluginRegistered 到 SR
    PluginLoaded {
        /// 已加载并完成组件发现的插件组件包。
        bundle: PluginBundle,
        /// 事务化加载确认回执（初始加载/按需启用/重载时为 `Some`，崩溃异步重启时为 `None`）。
        ack: Option<PluginLoadAck>,
    },
    /// 插件组件已卸载：CM 应解注册所有 Configurable，转发 PluginUnregistered 到 SR 并回复可选回执
    PluginUnloaded {
        /// 待卸载或回滚的插件组件包。
        bundle: PluginBundle,
        /// 事务确认回执（主动停机/卸载/加载失败回滚为 `Some`，崩溃同步回调为 `None`）。
        ack: Option<PluginOpAck>,
    },
    /// 第三方插件关联配置同步事务：由 CM 执行记录索引/启停持久化/卸载清理并回复回执
    SyncPluginConfig {
        /// 具体配置同步操作。
        op: PluginConfigOp,
        /// 操作完成回执（`SetPersistedEnabled` 返回当前插件是否至少有一个启用组件）。
        ack: PluginOpAck<bool>,
    },
}

/// PluginRuntimeEvent 广播通道发送端
pub type PluginEventSender = tokio::sync::broadcast::Sender<PluginRuntimeEvent>;
/// PluginRuntimeEvent 广播通道接收端
pub type PluginEventReceiver = tokio::sync::broadcast::Receiver<PluginRuntimeEvent>;

/// 创建 PluginRuntimeEvent 广播通道
pub fn create_plugin_event_bus(capacity: usize) -> (PluginEventSender, PluginEventReceiver) {
    tokio::sync::broadcast::channel(capacity)
}
