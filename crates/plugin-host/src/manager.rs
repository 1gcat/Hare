//! PluginHostManager — 第三方插件的顶层编排管理器。

use dashmap::DashMap;
use futures_util::future::join_all;
use parking_lot::{Mutex as SyncMutex, RwLock};
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use hare_plugin_api::config::Configurable;
use hare_plugin_api::plugin::{PluginDiagnostics, PluginInfo, PluginMetadata, PluginRuntimeState};
use hare_plugin_protocol::ProtocolError;
use hare_plugin_protocol::manifest::Manifest;
use hare_plugin_protocol::messages::{ComponentDescriptor, ComponentKind, KeywordOptimizerInfo};
use hare_plugin_protocol::package::validate_relative_package_path;
use hare_plugin_protocol::validate::{
    MAX_RESTART_LIMIT, MAX_STARTUP_TIMEOUT_SECS, MIN_STARTUP_TIMEOUT_SECS,
    ManifestValidationOptions, validate_manifest_structure,
};

use crate::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
use crate::host_dispatch::HostCallHandler;
use crate::installed::{InstalledCache, metadata_from_manifest};
use crate::process::{PluginProcess, ProcessExitEvent, ProcessState};

/// 单个插件默认优雅关停超时。
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// 连续健康运行超过该窗口后，下一次崩溃将重启计数清零（5 分钟）。
const HEALTH_RESET_WINDOW: Duration = Duration::from_secs(5 * 60);
/// 指数退避最大等待上限（30 秒）。
const MAX_RESTART_BACKOFF_SECS: u64 = 30;

/// 重启回调类型别名：接收重新注册的适配器，
/// 返回一个 future 用于把它们重新注册进 ConfigManager / SessionRouter（含 `plugin/init` 事务屏障）；
/// 返回 `Err(reason)` 时由崩溃处理流程在当前操作锁内回滚新进程与重启上下文并记录错误诊断。
pub type RestartCallback = Arc<
    dyn Fn(PluginRegistration) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// 崩溃即解注册回调：接收崩溃插件的旧注册包，通知 crates/hare-core 立即解注册
/// CM/SR 中的组件并清理 HostApi 句柄。在崩溃处理的第一步调用，
/// 与后续重启成败无关——放弃重启时不需要任何额外清理。
pub type CrashCallback = Arc<dyn Fn(PluginRegistration) + Send + Sync>;

/// 崩溃重启前钩子：在管理器调用 `load` 拉起新子进程之前同步触发，
/// 供宿主重新向 `HostApi` 注册插件句柄，确保新进程在握手与 `init` 期即可调用 `host/*`。
pub type BeforeRestartCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// 单个第三方插件的完整注册包。
///
/// 一个插件可以在 manifest 中声明提供多个组件（例如同时提供 DataSource 和 ActionExecutor），
/// 所有组件统一存放在 `components` 中，由消费者按 `RemoteComponent::kind` 过滤后注册到
/// 对应的子系统（Configurable / DataSource / ActionExecutor / Plugin）。
#[derive(Clone, Debug)]
pub struct PluginRegistration {
    /// 插件唯一标识，对应 manifest.toml 中的 plugin.id
    pub plugin_id: String,
    /// 原始 manifest 全文快照
    pub manifest: Manifest,
    /// 插件实际安装目录（load 时的真实路径，不依赖目录名 == plugin_id 的隐式契约）。
    /// 卸载/重载/覆盖安装按此路径定位，而非 plugins_dir.join(plugin_id) 反查。
    pub plugin_dir: PathBuf,
    /// 插件级元数据（宿主从清单构造，与各 Plugin 组件共享同一 Arc）。
    /// 供 `get_plugin_info` 与已安装条目投影取插件级字段。
    pub metadata: Arc<PluginMetadata>,

    /// 该插件的所有远程组件。
    /// 每个组件都是一个 `RemoteComponent`，同时实现多个 trait；
    /// 消费者通过 `as_data_source()` / `as_action_executor()` / `as_plugin()` 按需转换。
    pub components: Vec<Arc<RemoteComponent>>,
}

/// 将子进程内部运行状态映射为跨 IPC 序列化的 `PluginRuntimeState`（避开孤儿规则）。
///
/// 参数：`state` - 子进程内部生命周期状态引用。
/// 返回：对应的 `PluginRuntimeState` 枚举值。
pub(crate) fn process_state_to_runtime_state(state: &ProcessState) -> PluginRuntimeState {
    match state {
        ProcessState::Starting => PluginRuntimeState::Starting,
        ProcessState::Running => PluginRuntimeState::Running,
        ProcessState::Stopped => PluginRuntimeState::Stopped,
        ProcessState::Crashed { .. } => PluginRuntimeState::Crashed,
        ProcessState::Error(_) => PluginRuntimeState::Error,
    }
}

/// 重启崩溃插件所需的上下文。
struct PluginRestartContext {
    manifest: Manifest,
    plugin_dir: PathBuf,
    host_call_handler: Arc<dyn HostCallHandler>,
    /// 崩溃通知通道发送端副本：供上下文存活期保活及诊断。
    #[allow(dead_code)]
    crash_tx: mpsc::Sender<ProcessExitEvent>,
    /// 重启成功后调用：供 crates/hare-core 用新适配器重新注册
    /// ConfigManager 与 SessionRouter。
    on_restart: RestartCallback,
    /// 崩溃即解注册回调：崩溃处理第一步调用（旧注册包交还 crates/hare-core 清理 CM/SR）。
    on_crash: CrashCallback,
    /// 重启前钩子：在拉起新子进程前由管理器触发（重新注册 HostApi 句柄）。
    before_restart: BeforeRestartCallback,
    /// 本上下文绑定的进程实例 ID，用于防范并发卸载/重载导致的过期崩溃事件误操作。
    instance_id: u64,
    /// 退避与加载期取消令牌（`unload` / `shutdown_all` 时触发）。
    cancel_token: CancellationToken,
    /// 持久化的重启计数器。每次重新生成前原子递增；
    /// 当达到 manifest.runtime.max_restart 时不再尝试重启。
    restart_count: AtomicU32,
    /// 加载时的宿主界面语言，重启沿用；崩溃时宿主经 update_locale 更新为实时语言。
    locale: RwLock<String>,
}

impl std::fmt::Debug for PluginRestartContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRestartContext")
            .field("manifest", &self.manifest)
            .field("plugin_dir", &self.plugin_dir)
            .field("host_call_handler", &self.host_call_handler)
            .field("instance_id", &self.instance_id)
            .field("on_restart", &"<RestartCallback>")
            .field("before_restart", &"<BeforeRestartCallback>")
            .field("restart_count", &self.restart_count)
            .finish()
    }
}

/// 第三方插件子进程的顶层管理器。
pub struct PluginHostManager {
    /// 已加载插件的子进程映射。
    pub processes: Arc<DashMap<String, Arc<PluginProcess>>>,
    /// 已加载插件的组件注册包（含 DataSource / Executor / Plugin 适配器）。
    pub plugins: Arc<DashMap<String, PluginRegistration>>,
    /// 插件数据的根目录。
    pub data_dir_root: PathBuf,
    /// 插件 stderr 日志的根目录。
    pub log_dir_root: PathBuf,
    /// 插件安装目录。
    pub(crate) plugins_dir: PathBuf,
    /// 已安装插件的内存快照（磁盘清单的读模型；刷新点见 `InstalledCache` 文档）。
    pub(crate) installed_cache: Arc<InstalledCache>,
    /// 插件目录监听器；存活期即管理器存活期，drop 后监听线程随之退出。
    /// 仅在启动期装配（`start_installed_watcher`）写入一次，之后只读。
    pub(crate) installed_watcher: parking_lot::Mutex<Option<notify::RecommendedWatcher>>,
    /// 每次加载插件时保存重启上下文，崩溃后可重新拉起。
    restart_contexts: Arc<DashMap<String, Arc<PluginRestartContext>>>,
    /// 在途加载/握手取消令牌表：在 `spawn_with_policy_hook` 之前登记、退出时经 RAII 守卫移除，
    /// 使 `unload`/`stop`/`rollback_failed_load`/`shutdown_all` 能立即打断阻塞中的 `plugin/initialize`。
    active_cancel_tokens: DashMap<String, CancellationToken>,
    /// 按 `plugin_id` 粒度的异步操作锁：串行化同一插件的 load/unload/handle_crash，
    /// 允许不同插件并发加载、卸载与恢复。
    plugin_op_locks: DashMap<String, Arc<AsyncMutex<()>>>,
    /// 组件注册表原子提交锁（短临界区同步锁，严禁跨 `.await`）：
    /// 序列化组件 ID 全局冲突校验与写入 `self.plugins`。
    registry_commit_lock: SyncMutex<()>,
    /// 管理器全局退出取消令牌（`shutdown_all` 置位，派生各插件 `cancel_token`）。
    shutdown_token: CancellationToken,
    /// 内置组件 id 集合（冲突预检数据源之一）。
    builtin_component_ids: RwLock<HashSet<String>>,
    /// 未加载或加载失败插件的最近一次诊断错误原因（按 `plugin_id` 索引）。
    last_errors: DashMap<String, String>,
    /// 第三方插件累计自动重启次数（按 `plugin_id` 索引；崩溃超出上限后仍保留供诊断展示）。
    restart_counts: DashMap<String, u32>,
    /// 自引用 Weak：供后台 `crash_loop` 在需要时临时升级为 `Arc<Self>`，
    /// 避免强引用环阻止 `PluginHostManager` 被释放。
    self_arc: OnceLock<Weak<Self>>,
}

/// 在途加载取消令牌 RAII 清理守卫：确保 `load_under_lock` 无论成功、失败还是被取消，
/// 退出作用域时均从 `active_cancel_tokens` 移除登记，避免过期令牌滞留。
///
/// 使用范围：仅限 `PluginHostManager::load_under_lock`。
struct ActiveCancelTokenGuard<'a> {
    /// 指向管理器 `active_cancel_tokens` 的引用。
    map: &'a DashMap<String, CancellationToken>,
    /// 对应的插件 ID。
    plugin_id: String,
}

impl Drop for ActiveCancelTokenGuard<'_> {
    fn drop(&mut self) {
        self.map.remove(&self.plugin_id);
    }
}

/// 插件加载操作错误类型。
#[derive(Debug, thiserror::Error)]
pub enum PluginLoadError {
    #[error("manifest error: {0}")]
    Manifest(String),
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("plugin already loaded: {0}")]
    AlreadyLoaded(String),
    #[error("plugin not found: {0}")]
    NotFound(String),
    /// 组件 id 与已注册组件（内置或其他插件）冲突，插件加载被拒。
    #[error(
        "component id collision for plugin {plugin_id}: '{component_id}' is already registered"
    )]
    ComponentIdCollision {
        /// 被拒绝加载的插件 id。
        plugin_id: String,
        /// 与已注册组件冲突的组件 id。
        component_id: String,
    },
}

impl PluginHostManager {
    pub fn new(plugins_dir: PathBuf, data_dir_root: PathBuf, log_dir_root: PathBuf) -> Arc<Self> {
        // 启动时全量扫描一次安装目录，之后一律读内存快照（监听/操作链路负责刷新）。
        let installed_cache = Arc::new(InstalledCache::load(plugins_dir.clone()));
        let mgr = Arc::new(Self {
            processes: Arc::new(DashMap::new()),
            plugins: Arc::new(DashMap::new()),
            data_dir_root,
            log_dir_root,
            plugins_dir,
            installed_cache,
            installed_watcher: parking_lot::Mutex::new(None),
            restart_contexts: Arc::new(DashMap::new()),
            active_cancel_tokens: DashMap::new(),
            plugin_op_locks: DashMap::new(),
            registry_commit_lock: SyncMutex::new(()),
            shutdown_token: CancellationToken::new(),
            builtin_component_ids: RwLock::new(HashSet::new()),
            last_errors: DashMap::new(),
            restart_counts: DashMap::new(),
            self_arc: OnceLock::new(),
        });
        if mgr.self_arc.set(Arc::downgrade(&mgr)).is_err() {
            panic!("PluginHostManager self arc already set");
        }
        mgr
    }

    /// 获取或创建指定插件的操作串行锁；DashMap 守卫不跨 `.await`。
    fn op_lock_for(&self, plugin_id: &str) -> Arc<AsyncMutex<()>> {
        self.plugin_op_locks
            .entry(plugin_id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// 若指定插件当前正在崩溃退避等待中，取消其退避令牌以尽快释放操作锁。
    fn cancel_pending_backoff_if_idle(&self, plugin_id: &str) {
        if !self.processes.contains_key(plugin_id)
            && let Some(ctx) = self.restart_contexts.get(plugin_id)
        {
            ctx.cancel_token.cancel();
        }
    }

    /// 取消指定插件的在途加载握手令牌与已登记的重启上下文令牌。
    ///
    /// 参数：`plugin_id` - 目标插件 ID。
    fn cancel_plugin_tokens(&self, plugin_id: &str) {
        if let Some(token) = self.active_cancel_tokens.get(plugin_id) {
            token.cancel();
        }
        if let Some(ctx) = self.restart_contexts.get(plugin_id) {
            ctx.cancel_token.cancel();
        }
    }

    /// 注入内置组件 id 集合（冲突预检数据源）。
    ///
    /// 由 crates/hare-core 在内置组件注册完毕后调用一次；此后内置组件集合
    /// 启动期稳定，不再更新。预检据此识别「与内置组件撞 id」。
    pub fn set_builtin_component_ids(&self, ids: HashSet<String>) {
        *self.builtin_component_ids.write() = ids;
    }

    /// 启动崩溃处理任务（仅持有 `Weak<Self>`，不阻断 `PluginHostManager` 析构）。
    fn spawn_crash_loop(&self, crash_rx: mpsc::Receiver<ProcessExitEvent>) {
        let mgr_weak = Weak::clone(self.self_arc.get().expect("self arc set in new"));
        tokio::spawn(async move {
            crash_loop(mgr_weak, crash_rx).await;
        });
    }

    /// 从包含 manifest.toml 的目录加载一个插件。
    ///
    /// 参数：`plugin_dir` - 插件目录；`host_call_handler` - 反向 `host/*` 处理器；
    ///       `on_restart` - 重启成功后回调；`on_crash` - 崩溃解注册回调；
    ///       `before_restart` - 崩溃重启前重新注册宿主句柄钩子；
    ///       `restart_count` - 已发生的重启次数（初次加载传 0）；`locale` - 宿主当前界面语言。
    #[allow(clippy::too_many_arguments)]
    pub async fn load(
        &self,
        plugin_dir: &Path,
        host_call_handler: Arc<dyn HostCallHandler>,
        on_restart: RestartCallback,
        on_crash: CrashCallback,
        before_restart: BeforeRestartCallback,
        restart_count: u32,
        locale: &str,
    ) -> Result<PluginRegistration, PluginLoadError> {
        let manifest = match read_and_validate_manifest(plugin_dir) {
            Ok(m) => m,
            Err(e) => {
                if let Ok(raw) = std::fs::read_to_string(plugin_dir.join("manifest.toml"))
                    && let Ok(parsed) = toml::from_str::<Manifest>(&raw)
                {
                    self.last_errors.insert(parsed.plugin.id, e.to_string());
                }
                return Err(e);
            }
        };
        let plugin_id = manifest.plugin.id.clone();

        // 若正处于崩溃退避等待，先打断退避以防止 reload 干等 30s。
        self.cancel_pending_backoff_if_idle(&plugin_id);

        let op_lock = self.op_lock_for(&plugin_id);
        let _op_guard = op_lock.lock().await;
        self.load_under_lock(
            plugin_dir,
            &manifest,
            host_call_handler,
            on_restart,
            on_crash,
            before_restart,
            restart_count,
            locale,
            None,
        )
        .await
    }

    /// 在已持有 `plugin_op_locks[plugin_id]` 的前提下执行加载、发现、原子提交与失败回滚。
    ///
    /// 参数：`parent_cancel_token` - 可选父级取消令牌（崩溃重启传入原 `ctx.cancel_token`，
    ///       确保并发 `unload` / `reload` 能立即中止正在握手的子进程启动）。
    #[allow(clippy::too_many_arguments)]
    async fn load_under_lock(
        &self,
        plugin_dir: &Path,
        manifest: &Manifest,
        host_call_handler: Arc<dyn HostCallHandler>,
        on_restart: RestartCallback,
        on_crash: CrashCallback,
        before_restart: BeforeRestartCallback,
        restart_count: u32,
        locale: &str,
        parent_cancel_token: Option<&CancellationToken>,
    ) -> Result<PluginRegistration, PluginLoadError> {
        let plugin_id = manifest.plugin.id.clone();

        if self.shutdown_token.is_cancelled()
            || parent_cancel_token.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(PluginLoadError::Protocol(ProtocolError::TransportClosed));
        }

        // 查重：已加载则拒绝
        if self.processes.contains_key(&plugin_id) {
            return Err(PluginLoadError::AlreadyLoaded(plugin_id));
        }

        self.restart_counts.insert(plugin_id.clone(), restart_count);

        let data_dir = self.data_dir_root.join(&plugin_id);
        let log_dir = self.log_dir_root.clone();

        // 确保数据目录存在
        if let Err(e) = std::fs::create_dir_all(&data_dir) {
            warn!(
                "Failed to create plugin data dir {}: {}",
                data_dir.display(),
                e
            );
        }
        if let Err(e) = std::fs::create_dir_all(&log_dir) {
            warn!(
                "Failed to create plugin log dir {}: {}",
                log_dir.display(),
                e
            );
        }

        info!("Loading plugin {} from {}", plugin_id, plugin_dir.display());

        // 创建崩溃通知通道并派生该插件的取消令牌（崩溃重启时继承旧上下文令牌以便并发 unload 立即取消）
        let (crash_tx, crash_rx) = mpsc::channel::<ProcessExitEvent>(4);
        let cancel_token = parent_cancel_token
            .unwrap_or(&self.shutdown_token)
            .child_token();

        // 在 spawn_with_policy_hook 之前登记活跃取消令牌，确保并发 unload/stop/shutdown_all
        // 可立即打断 30s 超时的 plugin/initialize 握手；RAII 守卫在退出时自动移除。
        self.active_cancel_tokens
            .insert(plugin_id.clone(), cancel_token.clone());
        let _active_cancel_guard = ActiveCancelTokenGuard {
            map: &self.active_cancel_tokens,
            plugin_id: plugin_id.clone(),
        };
        if self.shutdown_token.is_cancelled() || cancel_token.is_cancelled() {
            return Err(PluginLoadError::Protocol(ProtocolError::TransportClosed));
        }

        // 在操作锁内注册宿主句柄，避免与并发崩溃回调注销句柄发生竞态。
        host_call_handler.prepare_host_handle();

        // 注入 host/plugin.policy_changed 回调：收到插件主动变更通知后按客户端代际触发单飞合并刷新。
        let mgr_weak = Weak::clone(self.self_arc.get().expect("self arc set in new"));
        let policy_plugin_id = plugin_id.clone();
        let on_policy_changed: crate::process::PolicyChangedCallback =
            Arc::new(move |source_client| {
                let Some(mgr) = mgr_weak.upgrade() else {
                    return;
                };
                let Some(reg) = mgr.plugins.get(&policy_plugin_id) else {
                    return;
                };
                let plugin_comps: Vec<Arc<RemoteComponent>> = reg
                    .components
                    .iter()
                    .filter(|c| c.is_plugin() && c.same_client(source_client))
                    .cloned()
                    .collect();
                drop(reg);
                for comp in plugin_comps {
                    comp.schedule_interaction_policy_refresh();
                }
            });

        // 启动子进程并完成握手；失败时 spawn 内部已清理进程与 event sink，此处同步释放宿主句柄
        let process = match PluginProcess::spawn_with_policy_hook(
            manifest,
            plugin_dir,
            &data_dir,
            &log_dir,
            host_call_handler.clone(),
            crash_tx.clone(),
            restart_count,
            locale,
            Some(&cancel_token),
            Some(on_policy_changed),
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                host_call_handler.release_host_handle();
                let err = PluginLoadError::from(e);
                self.last_errors.insert(plugin_id, err.to_string());
                return Err(err);
            }
        };

        let client = process.client.clone();
        let instance_id = process.instance_id;

        // 保存重启上下文，供崩溃恢复使用
        self.restart_contexts.insert(
            plugin_id.clone(),
            Arc::new(PluginRestartContext {
                manifest: manifest.clone(),
                plugin_dir: plugin_dir.to_path_buf(),
                host_call_handler,
                crash_tx,
                on_restart,
                on_crash,
                before_restart,
                instance_id,
                cancel_token: cancel_token.clone(),
                restart_count: AtomicU32::new(restart_count),
                locale: RwLock::new(locale.to_string()),
            }),
        );

        // 启动崩溃监听任务（仅持 Weak）
        self.spawn_crash_loop(crash_rx);

        // 在发现组件之前先登记进程，闭合重启窗口
        let process = Arc::new(process);
        self.processes.insert(plugin_id.clone(), process.clone());

        // 发现组件（允许在卸载/关停时立即取消）
        let init_result = tokio::select! {
            res = process.discover_components() => res,
            _ = cancel_token.cancelled() => Err(ProtocolError::TransportClosed),
        };
        let init_result = match init_result {
            Ok(result) => result,
            Err(e) => {
                let err = PluginLoadError::Protocol(e);
                self.last_errors.insert(plugin_id.clone(), err.to_string());
                let _ = self
                    .teardown_under_lock(&plugin_id, DEFAULT_SHUTDOWN_TIMEOUT)
                    .await;
                return Err(err);
            }
        };

        // 交叉校验运行期上报的组件清单是否符合 manifest [components].provides 声明
        if let Err(e) = validate_discovered_components(manifest, &init_result.components) {
            error!("拒绝加载插件 {}：运行期组件清单校验失败: {}", plugin_id, e);
            self.last_errors.insert(plugin_id.clone(), e.to_string());
            let _ = self
                .teardown_under_lock(&plugin_id, DEFAULT_SHUTDOWN_TIMEOUT)
                .await;
            return Err(e);
        }

        // 从发现的组件构建适配器
        let adapters = build_components(&plugin_id, plugin_dir, manifest, client, &init_result);
        let component_ids = adapters
            .components
            .iter()
            .map(|c| c.component_id().to_string())
            .collect::<Vec<_>>();

        // 原子冲突预检与提交（短同步锁，不跨 .await）
        let commit_result = {
            let _commit_guard = self.registry_commit_lock.lock();
            if let Some(collision) =
                find_component_id_collision(&component_ids, |id| self.component_id_is_taken(id))
            {
                Err(collision)
            } else {
                let registered = adapters.clone();
                self.plugins.insert(plugin_id.clone(), adapters);
                Ok(registered)
            }
        };

        let registered = match commit_result {
            Ok(reg) => reg,
            Err(collision) => {
                error!(
                    "拒绝加载插件 {}：组件 id '{}' 已被其他已注册组件占用，清理进程并放弃加载",
                    plugin_id, collision
                );
                let err = PluginLoadError::ComponentIdCollision {
                    plugin_id: plugin_id.clone(),
                    component_id: collision,
                };
                self.last_errors.insert(plugin_id.clone(), err.to_string());
                let _ = self
                    .teardown_under_lock(&plugin_id, DEFAULT_SHUTDOWN_TIMEOUT)
                    .await;
                return Err(err);
            }
        };

        if cancel_token.is_cancelled() {
            let err = PluginLoadError::Protocol(ProtocolError::TransportClosed);
            self.last_errors.insert(plugin_id.clone(), err.to_string());
            let _ = self
                .teardown_under_lock(&plugin_id, DEFAULT_SHUTDOWN_TIMEOUT)
                .await;
            return Err(err);
        }

        self.last_errors.remove(&plugin_id);
        Ok(registered)
    }

    /// 返回插件安装目录（显式存储，非派生）。
    pub fn plugins_dir(&self) -> &Path {
        &self.plugins_dir
    }

    /// 组件 id 占用查询：已加载第三方插件的组件 或 内置组件集合命中即视为占用。
    ///
    /// 仅在持 `registry_commit_lock` 的短临界区内调用，不跨 .await。
    fn component_id_is_taken(&self, id: &str) -> bool {
        let taken_by_plugin = self
            .plugins
            .iter()
            .any(|e| e.value().components.iter().any(|c| c.component_id() == id));
        taken_by_plugin || self.builtin_component_ids.read().contains(id)
    }

    /// 卸载插件：取消重启退避与在途握手、在操作锁内关闭子进程、移除全部登记并删除诊断日志（含轮转 .log.1）。
    ///
    /// 返回：若卸载前存在已提交的组件注册包，原子移出并返回 `Some(PluginRegistration)`，否则返回 `None`。
    pub async fn unload(
        &self,
        plugin_id: &str,
    ) -> Result<Option<PluginRegistration>, PluginLoadError> {
        info!("Unloading plugin {}", plugin_id);
        // 先打断可能正在休眠的崩溃退避或在途 plugin/initialize 握手，再获取操作锁
        self.cancel_plugin_tokens(plugin_id);
        let op_lock = self.op_lock_for(plugin_id);
        let _op_guard = op_lock.lock().await;
        let removed = self
            .teardown_under_lock(plugin_id, DEFAULT_SHUTDOWN_TIMEOUT)
            .await;

        // 显式卸载才删日志：失败清理与禁用停机路径保留诊断日志，便于故障溯源
        for suffix in ["", ".1"] {
            let log_file = self
                .log_dir_root
                .join(format!("{}.log{}", plugin_id, suffix));
            let _ = std::fs::remove_file(&log_file);
        }
        self.last_errors.remove(plugin_id);
        self.restart_counts.remove(plugin_id);
        Ok(removed)
    }

    /// 停止插件子进程并移除运行时登记（用于禁用停机，保留诊断日志与磁盘安装目录）。
    ///
    /// 参数：`plugin_id` - 目标插件 ID。
    /// 返回：若停止前存在已提交的组件注册包，原子移出并返回 `Some(PluginRegistration)`，否则 `None`。
    pub async fn stop(
        &self,
        plugin_id: &str,
    ) -> Result<Option<PluginRegistration>, PluginLoadError> {
        info!("Stopping plugin {}", plugin_id);
        self.cancel_plugin_tokens(plugin_id);
        let op_lock = self.op_lock_for(plugin_id);
        let _op_guard = op_lock.lock().await;
        let removed = self
            .teardown_under_lock(plugin_id, DEFAULT_SHUTDOWN_TIMEOUT)
            .await;
        self.last_errors.remove(plugin_id);
        self.restart_counts.remove(plugin_id);
        Ok(removed)
    }

    /// 事务化加载失败（如 `ConfigManager::register` 或 `plugin/init` 失败/超时）后的立即回滚：
    /// 取消并清除 `restart_contexts`（绝不进入崩溃自动重启循环）、关停子进程、释放宿主句柄、
    /// 移除组件注册包并记录诊断原因（保留日志文件便于排障）。
    ///
    /// 参数：`plugin_id` - 加载失败的插件 ID；`reason` - 诊断失败原因。
    /// 返回：若回滚前已写入 `plugins`，移出并返回原注册包；否则返回 `None`。
    pub async fn rollback_failed_load(
        &self,
        plugin_id: &str,
        reason: &str,
    ) -> Option<PluginRegistration> {
        error!(
            plugin_id = %plugin_id,
            reason = %reason,
            "事务化加载失败，立即关停子进程并清理重启上下文"
        );
        self.cancel_plugin_tokens(plugin_id);
        let op_lock = self.op_lock_for(plugin_id);
        let _op_guard = op_lock.lock().await;
        let removed = self
            .teardown_under_lock(plugin_id, DEFAULT_SHUTDOWN_TIMEOUT)
            .await;
        self.last_errors
            .insert(plugin_id.to_string(), reason.to_string());
        removed
    }

    /// 读取指定插件最近一次加载/初始化失败的诊断原因（运行中或正常停止后返回 `None`）。
    ///
    /// 参数：`plugin_id` - 插件 ID。
    /// 返回：错误原因文本或 `None`。
    pub fn last_error(&self, plugin_id: &str) -> Option<String> {
        self.last_errors.get(plugin_id).map(|e| e.value().clone())
    }

    /// 聚合指定插件的运行诊断快照（进程 PID、累计重启次数、最近错误信息）。
    ///
    /// 参数：`plugin_id` - 目标插件 ID。
    /// 返回：存在运行登记或诊断记录时返回 `Some(PluginDiagnostics)`，否则返回 `None`。
    pub fn diagnostics(&self, plugin_id: &str) -> Option<PluginDiagnostics> {
        let proc_ref = self.processes.get(plugin_id);
        let pid = proc_ref.as_ref().and_then(|p| p.pid);
        let restart_count = proc_ref
            .as_ref()
            .map(|p| p.restart_count)
            .or_else(|| self.restart_counts.get(plugin_id).map(|v| *v.value()))
            .unwrap_or(0);
        drop(proc_ref);
        let last_error = self.last_error(plugin_id);
        if pid.is_none()
            && restart_count == 0
            && last_error.is_none()
            && !self.plugins.contains_key(plugin_id)
        {
            return None;
        }
        Some(PluginDiagnostics {
            pid,
            restart_count,
            last_error,
        })
    }

    /// 并发关闭所有第三方插件进程树：取消全部退避任务，并发关闭所有运行中插件 stdin EOF
    /// 并等待 watchdog 退出（单插件上限 `timeout`），超时后强杀进程树。
    ///
    /// 参数：`timeout` - 单个插件等待优雅退出的最大时长。
    /// 返回：无（所有插件及其子孙进程均已退出或被强杀后返回）。
    pub async fn shutdown_all(&self, timeout: Duration) {
        info!(
            "Shutting down all third-party plugins (timeout={:?})",
            timeout
        );
        self.shutdown_token.cancel();
        let active_tokens: Vec<CancellationToken> = self
            .active_cancel_tokens
            .iter()
            .map(|e| e.value().clone())
            .collect();
        for token in active_tokens {
            token.cancel();
        }
        let ctxs: Vec<Arc<PluginRestartContext>> = self
            .restart_contexts
            .iter()
            .map(|e| Arc::clone(e.value()))
            .collect();
        for ctx in ctxs {
            ctx.cancel_token.cancel();
        }

        let mut ids: HashSet<String> = self.processes.iter().map(|e| e.key().clone()).collect();
        for e in self.plugins.iter() {
            ids.insert(e.key().clone());
        }
        for e in self.restart_contexts.iter() {
            ids.insert(e.key().clone());
        }
        for e in self.active_cancel_tokens.iter() {
            ids.insert(e.key().clone());
        }
        for e in self.plugin_op_locks.iter() {
            ids.insert(e.key().clone());
        }

        let tasks = ids.into_iter().map(|plugin_id| async move {
            let op_lock = self.op_lock_for(&plugin_id);
            let _op_guard = op_lock.lock().await;
            let _ = self.teardown_under_lock(&plugin_id, timeout).await;
        });
        join_all(tasks).await;
        info!("All third-party plugins shut down");
    }

    /// 在持操作锁前提下清理单个插件：取消令牌 → 移除上下文与 detach_event_sink → 关闭进程 →
    /// 释放宿主句柄 → 原子移出并返回原 `plugins` 注册包。
    async fn teardown_under_lock(
        &self,
        plugin_id: &str,
        timeout: Duration,
    ) -> Option<PluginRegistration> {
        let handler = if let Some((_, ctx)) = self.restart_contexts.remove(plugin_id) {
            ctx.cancel_token.cancel();
            ctx.host_call_handler.detach_event_sink().await;
            Some(Arc::clone(&ctx.host_call_handler))
        } else {
            None
        };
        self.shutdown_loaded_process(plugin_id, timeout).await;
        if let Some(handler) = handler {
            handler.release_host_handle();
        }
        self.plugins.remove(plugin_id).map(|(_, reg)| reg)
    }

    /// 关闭已加载插件的子进程并移除进程登记。
    async fn shutdown_loaded_process(&self, plugin_id: &str, timeout: Duration) {
        if let Some((_, proc)) = self.processes.remove(plugin_id) {
            let count = Arc::strong_count(&proc);
            if count > 1 {
                warn!(
                    "Plugin {} process Arc has {} strong references during shutdown",
                    plugin_id, count
                );
            }
            proc.shutdown(timeout).await;
        }
    }

    /// 更新插件重启上下文中的语言快照。
    ///
    /// 宿主在崩溃回调中调用（崩溃时刻取最新语言），保证崩溃重启的
    /// initialize 握手携带最新 locale，而非首次加载时的快照。
    /// 插件不存在（正常卸载等）时静默。
    pub fn update_locale(&self, plugin_id: &str, locale: &str) {
        if let Some(ctx) = self.restart_contexts.get_mut(plugin_id) {
            *ctx.locale.write() = locale.to_string();
        }
    }

    /// 单个插件的运行时条目（按 id 直查，不遍历全量列表）。
    ///
    /// 返回 None 表示该插件当前未加载；调用方据此区分运行态与「已安装未加载」。
    /// 启用态 = 存在至少一个已启用组件（无组件时视为启用）。
    pub fn get_plugin_info(
        &self,
        plugin_id: &str,
        is_component_enabled: impl Fn(&str) -> bool,
    ) -> Option<PluginInfo> {
        let entry = self.plugins.get(plugin_id)?;
        let registration = entry.value();
        let process_state = self
            .processes
            .get(plugin_id)
            .map(|p| process_state_to_runtime_state(&p.state.read()))
            .unwrap_or_default();
        let component_ids: Vec<String> = registration
            .components
            .iter()
            .map(|c| c.component_id().to_string())
            .collect();
        let enabled =
            component_ids.is_empty() || component_ids.iter().any(|id| is_component_enabled(id));
        Some(
            PluginInfo::from_metadata(
                &registration.metadata,
                process_state,
                component_ids,
                enabled,
            )
            .with_diagnostics(self.diagnostics(plugin_id)),
        )
    }
}

// ─── 辅助函数 ─────────────────────────────────────────────────────

/// 读取并校验插件目录下的 `manifest.toml`。
fn read_and_validate_manifest(plugin_dir: &Path) -> Result<Manifest, PluginLoadError> {
    let manifest_path = plugin_dir.join("manifest.toml");
    let manifest_bytes = std::fs::read_to_string(&manifest_path)
        .map_err(|e| PluginLoadError::Manifest(format!("cannot read manifest.toml: {}", e)))?;

    let mut manifest: Manifest = toml::from_str(&manifest_bytes)
        .map_err(|e| PluginLoadError::Manifest(format!("invalid manifest: {}", e)))?;

    validate_manifest(&mut manifest, plugin_dir)?;
    Ok(manifest)
}

/// 将清单声明的 `runtime.command` 安全解析为位于 `plugin_dir` 内的常规文件规范绝对路径。
///
/// 先经 `validate_relative_package_path` 去除 `./` 并统一平台路径分隔符，避免 Windows
/// `\\?\` 逐字路径拼接 `./` 时误报 `ERROR_PATH_NOT_FOUND`（`os error 3`）；
/// 在 Windows 平台，若无扩展名命令不存在，自动回退尝试 `<command>.exe` 以兼容跨平台清单。
/// 参数：`plugin_dir` - 插件根目录；`raw_command` - 清单中声明的 `runtime.command` 原始字符串。
/// 返回：位于插件目录内且为常规文件的规范绝对路径；缺失、逃逸或非文件时返回带具体路径的 `PluginLoadError::Manifest`。
pub fn resolve_plugin_command(
    plugin_dir: &Path,
    raw_command: &str,
) -> Result<PathBuf, PluginLoadError> {
    let safe_rel =
        validate_relative_package_path(raw_command).map_err(PluginLoadError::Manifest)?;
    let canonical_plugin_dir = plugin_dir
        .canonicalize()
        .map_err(|e| PluginLoadError::Manifest(format!("plugin dir canonicalize: {e}")))?;
    let cmd_path = plugin_dir.join(&safe_rel);
    let canonical_cmd = match cmd_path.canonicalize() {
        Ok(path) => path,
        Err(first_err) => {
            #[cfg(windows)]
            let fallback = if safe_rel.extension().is_none() {
                let mut with_exe = safe_rel.as_os_str().to_os_string();
                with_exe.push(".exe");
                plugin_dir.join(PathBuf::from(with_exe)).canonicalize().ok()
            } else {
                None
            };
            #[cfg(not(windows))]
            let fallback: Option<PathBuf> = None;

            match fallback {
                Some(path) => path,
                None => {
                    return Err(PluginLoadError::Manifest(format!(
                        "runtime.command '{raw_command}' not found: {first_err}"
                    )));
                }
            }
        }
    };
    if canonical_cmd == canonical_plugin_dir || !canonical_cmd.starts_with(&canonical_plugin_dir) {
        return Err(PluginLoadError::Manifest(
            "command path escapes plugin directory".into(),
        ));
    }
    if !canonical_cmd.is_file() {
        return Err(PluginLoadError::Manifest(format!(
            "runtime.command '{raw_command}' is not a regular file"
        )));
    }
    Ok(canonical_cmd)
}

/// 校验插件 manifest 结构/协议兼容性，并对运行时超时/重启上限执行安全钳位及宿主机磁盘路径逃逸检查。
///
/// 参数：`manifest` - 待校验并原地钳位的清单；`plugin_dir` - 插件安装目录。
/// 返回：合法返回 `Ok(())`；结构/协议版本非法、不支持当前 OS、`runtime.command` 非常规文件或路径逃逸时返回 `PluginLoadError::Manifest`。
pub fn validate_manifest(
    manifest: &mut Manifest,
    plugin_dir: &Path,
) -> Result<(), PluginLoadError> {
    let report = validate_manifest_structure(
        manifest,
        ManifestValidationOptions {
            require_current_os: true,
        },
    );
    if let Some(first_err) = report.errors.into_iter().next() {
        return Err(PluginLoadError::Manifest(first_err));
    }
    let id = manifest.plugin.id.clone();
    for warning in report.warnings {
        warn!(plugin_id = %id, "{warning}");
    }

    // 钳位 startupTimeout (1..=30) 与 maxRestart (0..=10)
    manifest.runtime.startup_timeout = manifest
        .runtime
        .startup_timeout
        .clamp(MIN_STARTUP_TIMEOUT_SECS, MAX_STARTUP_TIMEOUT_SECS);
    manifest.runtime.max_restart = manifest.runtime.max_restart.clamp(0, MAX_RESTART_LIMIT);

    // 宿主机真实磁盘目录隔离与常规文件属性检查（与进程拉起共享同一解析实现）
    let _ = resolve_plugin_command(plugin_dir, &manifest.runtime.command)?;

    // 若图标文件或符号链接条目存在，canonicalize 复核不逃逸插件目录
    if let Some(icon) = &manifest.icon {
        let canonical_plugin_dir = plugin_dir
            .canonicalize()
            .map_err(|e| PluginLoadError::Manifest(format!("plugin dir canonicalize: {e}")))?;
        let safe_icon_rel =
            validate_relative_package_path(&icon.path).map_err(PluginLoadError::Manifest)?;
        let icon_abs = plugin_dir.join(&safe_icon_rel);
        if std::fs::symlink_metadata(&icon_abs).is_ok() {
            let canonical_icon = icon_abs.canonicalize().map_err(|e| {
                PluginLoadError::Manifest(format!("icon path canonicalize failed: {}", e))
            })?;
            if canonical_icon == canonical_plugin_dir
                || !canonical_icon.starts_with(&canonical_plugin_dir)
            {
                return Err(PluginLoadError::Manifest(
                    "icon path escapes plugin directory".into(),
                ));
            }
        }
    }

    Ok(())
}

/// 将运行期 `ComponentKind` 映射为清单 `[components].provides` 键名。
fn component_kind_provides_key(kind: &ComponentKind) -> &'static str {
    match kind {
        ComponentKind::Plugin => "plugin",
        ComponentKind::DataSource => "data_source",
        ComponentKind::ActionExecutor { .. } => "action_executor",
        ComponentKind::SearchEngine => "search_engine",
        ComponentKind::ScoreBooster => "score_booster",
        ComponentKind::KeywordOptimizer => "keyword_optimizer",
        ComponentKind::KeywordInjector => "keyword_injector",
    }
}

/// 交叉校验运行期 `plugin/get_components` 上报的组件列表与清单 `[components].provides` 声明。
///
/// 参数：`manifest` - 已通过静态校验的插件清单；`components` - 插件进程上报的组件描述符列表。
/// 返回：上报列表非空、全部组件均已在 `provides` 声明、ID 插件内唯一、`provides` 中每个声明能力
///       至少对应一个上报组件且主 `Plugin` 组件 ≤ 1 时返回 `Ok(())`；否则返回 `PluginLoadError::Manifest`。
pub(crate) fn validate_discovered_components(
    manifest: &Manifest,
    components: &[ComponentDescriptor],
) -> Result<(), PluginLoadError> {
    if components.is_empty() {
        return Err(PluginLoadError::Manifest(format!(
            "plugin '{}' reported no components",
            manifest.plugin.id
        )));
    }

    let mut seen_ids = HashSet::with_capacity(components.len());
    let mut reported_kinds = HashSet::with_capacity(components.len());
    let mut plugin_count = 0usize;

    for comp in components {
        if comp.component_id.trim().is_empty() {
            return Err(PluginLoadError::Manifest(
                "plugin reported empty componentId".into(),
            ));
        }
        if !seen_ids.insert(comp.component_id.as_str()) {
            return Err(PluginLoadError::Manifest(format!(
                "duplicate componentId '{}' reported by plugin '{}'",
                comp.component_id, manifest.plugin.id
            )));
        }
        let kind_key = component_kind_provides_key(&comp.kind);
        if !manifest.components.provides.iter().any(|p| p == kind_key) {
            return Err(PluginLoadError::Manifest(format!(
                "component '{}' kind '{}' is not declared in components.provides",
                comp.component_id, kind_key
            )));
        }
        reported_kinds.insert(kind_key);
        if matches!(comp.kind, ComponentKind::Plugin) {
            plugin_count += 1;
            if plugin_count > 1 {
                return Err(PluginLoadError::Manifest(format!(
                    "plugin '{}' reported multiple 'plugin' components",
                    manifest.plugin.id
                )));
            }
        }
    }

    for declared in &manifest.components.provides {
        if !reported_kinds.contains(declared.as_str()) {
            return Err(PluginLoadError::Manifest(format!(
                "plugin '{}' declared '{}' in components.provides but did not report it in get_components",
                manifest.plugin.id, declared
            )));
        }
    }

    Ok(())
}

// ─── 辅助函数：按 component_id 从 Vec<(String, T)> 中查找值 ───

/// 从 `Vec<(String, T)>` 中按 component_id 查找值，找不到返回 default。
fn find_by_id<T: Clone + Default>(map: &[(String, T)], component_id: &str) -> T {
    map.iter()
        .find(|(id, _)| id == component_id)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// 从 settings_values 中查找，找不到返回 Null（区别于 default）。
fn find_settings_value(
    values: &[(String, serde_json::Value)],
    component_id: &str,
) -> serde_json::Value {
    values
        .iter()
        .find(|(id, _)| id == component_id)
        .map(|(_, v)| v.clone())
        .unwrap_or(serde_json::Value::Null)
}

// ─── build_components ───────────────────────────────────────────────

/// 从组件 id 列表中找出第一个已被占用（与已加载插件或内置组件冲突）的 id。
///
/// 仅在本模块加载（load）预检中使用；返回 None 表示全部 id 可用。
/// 独立成纯函数便于单测。
fn find_component_id_collision(
    component_ids: &[String],
    component_id_taken: impl Fn(&str) -> bool,
) -> Option<String> {
    component_ids
        .iter()
        .find(|id| component_id_taken(id))
        .cloned()
}

/// 从 InitResult 构建所有 `RemoteComponent`。
///
/// 每个组件统一构造为 `RemoteComponent`；种类专属数据（target_types、result_actions、
/// metadata）根据 `ComponentKind` 放入 `RemoteComponentKind` 对应变体。
fn build_components(
    plugin_id: &str,
    plugin_dir: &Path,
    manifest: &Manifest,
    client: Arc<crate::client::JsonRpcClient>,
    init_result: &crate::process::InitResult,
) -> PluginRegistration {
    // 插件级元数据由宿主从清单构造；包 Arc 后与各 Plugin 组件共享同一份。
    let plugin_metadata = Arc::new(metadata_from_manifest(plugin_dir, manifest));

    let components: Vec<Arc<RemoteComponent>> = init_result
        .components
        .iter()
        .map(|comp| {
            let schema = find_by_id(&init_result.settings_schemas, &comp.component_id);
            let settings = find_settings_value(&init_result.settings_values, &comp.component_id);
            let config_actions = find_by_id(&init_result.config_actions_map, &comp.component_id);
            let default_enabled = find_by_id(&init_result.default_enabled_map, &comp.component_id);

            // 组件优先级为 u32（协议层已统一），无负数可能，无需钳制
            let priority = comp.priority;

            let kind = match &comp.kind {
                ComponentKind::Plugin => {
                    let interaction_policy =
                        find_by_id(&init_result.interaction_policy_map, &comp.component_id);
                    RemoteComponentKind::Plugin {
                        metadata: Arc::clone(&plugin_metadata),
                        interaction_policy: parking_lot::RwLock::new(interaction_policy),
                    }
                }
                ComponentKind::DataSource => RemoteComponentKind::DataSource,
                ComponentKind::ActionExecutor { target_types } => {
                    let result_actions =
                        find_by_id(&init_result.executor_actions_map, &comp.component_id);
                    RemoteComponentKind::ActionExecutor {
                        target_types: target_types.clone(),
                        result_actions,
                    }
                }
                ComponentKind::SearchEngine => RemoteComponentKind::SearchEngine,
                ComponentKind::ScoreBooster => RemoteComponentKind::ScoreBooster,
                ComponentKind::KeywordOptimizer => {
                    // RPC 失败时用协议侧兜底构造（Refined 精化层，priority 取组件自身）。
                    let info = init_result
                        .keyword_optimizer_info_map
                        .iter()
                        .find(|(id, _)| id == &comp.component_id)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_else(|| KeywordOptimizerInfo::fallback(priority));
                    RemoteComponentKind::KeywordOptimizer {
                        info: parking_lot::RwLock::new(info),
                    }
                }
                ComponentKind::KeywordInjector => RemoteComponentKind::KeywordInjector,
            };

            Arc::new(RemoteComponent::new(
                comp.component_id.clone(),
                comp.component_name.clone(),
                comp.component_description.clone(),
                comp.component_type,
                priority,
                client.clone(),
                schema,
                settings,
                config_actions,
                default_enabled,
                kind,
            ))
        })
        .collect();

    let registration = PluginRegistration {
        plugin_id: plugin_id.to_string(),
        manifest: manifest.clone(),
        // 记录真实安装目录：卸载/重载按此定位，不依赖目录名 == plugin_id 契约
        plugin_dir: plugin_dir.to_path_buf(),
        metadata: plugin_metadata,
        components,
    };

    #[cfg(debug_assertions)]
    {
        // 唯一源断言：所有 Plugin 组件必须与 registration.metadata 共享同一 Arc。
        // 若未来某处改为独立 clone，此处立即失败，防止两副本单边漂移。
        for comp in &registration.components {
            if let RemoteComponentKind::Plugin { metadata, .. } = &comp.kind {
                debug_assert!(
                    Arc::ptr_eq(metadata, &registration.metadata),
                    "组件元数据与 PluginRegistration.metadata 必须同源共享（Arc::clone）"
                );
            }
        }
    }

    registration
}

/// 计算第 `attempt` 次重启前的指数退避等待时长（1s → 2s → 4s → 8s → 16s → 上限 30s）。
/// 参数：`attempt` - 从 1 开始的重启序号。
/// 返回：本次退避时长。
fn restart_backoff(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(5);
    let secs = (1u64 << shift).min(MAX_RESTART_BACKOFF_SECS);
    Duration::from_secs(secs)
}

/// 判断单次连续健康运行时长是否满足重置重启计数条件（≥ 5 分钟）。
fn should_reset_restart_count(uptime: Duration) -> bool {
    uptime >= HEALTH_RESET_WINDOW
}

/// 崩溃处理主循环：监听退出事件通道，仅持有 `Weak<PluginHostManager>`，
/// 在需要处理事件时临时升级并在管理者已释放时优雅退出。
async fn crash_loop(
    mgr_weak: Weak<PluginHostManager>,
    mut crash_rx: mpsc::Receiver<ProcessExitEvent>,
) {
    while let Some(event) = crash_rx.recv().await {
        let Some(mgr) = mgr_weak.upgrade() else {
            debug!("PluginHostManager 已释放，crash_loop 优雅退出");
            break;
        };
        handle_crash(&mgr, event).await;
    }
}

/// 判断已完成 `load_under_lock` 的重启是否已被取消（同时核对旧上下文与新替换的活跃上下文令牌）。
fn is_restart_cancelled(
    mgr: &PluginHostManager,
    plugin_id: &str,
    stale_ctx_token: &CancellationToken,
) -> bool {
    stale_ctx_token.is_cancelled()
        || mgr
            .restart_contexts
            .get(plugin_id)
            .is_none_or(|active| active.cancel_token.is_cancelled())
}

/// 处理单个插件非优雅退出：持插件操作锁核对 `instance_id` → 解注册旧组件与事件通道 →
/// 按 `auto_restart` 与 `max_restart` 决策 → 可取消指数退避 → 触发 `before_restart` → 复用 `load_under_lock` 重启。
async fn handle_crash(mgr: &PluginHostManager, event: ProcessExitEvent) {
    let plugin_id = event.plugin_id.clone();
    let op_lock = mgr.op_lock_for(&plugin_id);
    let _op_guard = op_lock.lock().await;

    // 取出 owned Arc：DashMap 读守卫在闭包内释放，绝不跨 .await。
    let Some(ctx) = mgr
        .restart_contexts
        .get(&plugin_id)
        .map(|r| Arc::clone(r.value()))
    else {
        warn!(
            "Exit notification for plugin '{}' (instance={}) ignored — already unloaded",
            plugin_id, event.instance_id
        );
        return;
    };

    // 代际核对：若插件已被并发卸载再重载，ctx.instance_id 与 event.instance_id 不匹配，
    // 绝不干扰或抹除新实例的上下文。
    if ctx.instance_id != event.instance_id {
        warn!(
            "Stale exit notification for plugin '{}' (event instance={}, active instance={}) ignored",
            plugin_id, event.instance_id, ctx.instance_id
        );
        return;
    }

    if mgr
        .processes
        .get(&plugin_id)
        .is_some_and(|p| p.instance_id != event.instance_id)
    {
        warn!(
            "Stale exit notification for plugin '{}' (active process instance changed) ignored",
            plugin_id
        );
        return;
    }

    warn!(
        "Watchdog triggered exit handling for plugin {} (instance={}, auto_restart={})",
        plugin_id, event.instance_id, event.auto_restart
    );

    // 崩溃即解注册：从登记中移除旧进程与旧注册包。
    let prev = mgr.plugins.remove(&plugin_id);
    let old_proc = mgr.processes.remove(&plugin_id);
    let uptime = old_proc
        .as_ref()
        .map(|(_, p)| p.started_at.elapsed())
        .unwrap_or_default();
    if let Some((_, proc)) = old_proc {
        // 清理崩溃进程可能遗留的孙进程树
        proc.terminate_job();
    }

    // 先 detach：on_crash 会注销 HostApi 句柄，之后无从清理。
    ctx.host_call_handler.detach_event_sink().await;

    mgr.last_errors
        .insert(plugin_id.clone(), event.exit_reason.clone());

    if let Some((_, prev)) = prev {
        (ctx.on_crash)(prev);
    }

    if !event.auto_restart {
        info!(
            "Plugin {} auto_restart is disabled; cleaned up without restart",
            plugin_id
        );
        mgr.restart_contexts.remove(&plugin_id);
        return;
    }

    if ctx.cancel_token.is_cancelled() {
        info!(
            "Plugin {} restart cancelled before backoff (unload/shutdown)",
            plugin_id
        );
        mgr.restart_contexts.remove(&plugin_id);
        return;
    }

    // 连续健康运行超过 5 分钟，重置重启计数，避免长驻插件因偶发故障耗尽额度。
    if should_reset_restart_count(uptime) {
        info!(
            "Plugin {} ran healthily for {:?} (>= 5m); resetting restart counter",
            plugin_id, uptime
        );
        ctx.restart_count.store(0, Ordering::SeqCst);
        mgr.restart_counts.insert(plugin_id.clone(), 0);
    }

    let new_count = ctx.restart_count.fetch_add(1, Ordering::SeqCst) + 1;
    let max_restart = ctx.manifest.runtime.max_restart;
    if new_count > max_restart {
        error!(
            "Plugin {} exceeded max restarts ({}/{}) — not restarting",
            plugin_id, new_count, max_restart
        );
        mgr.restart_counts.insert(plugin_id.clone(), max_restart);
        mgr.last_errors.insert(
            plugin_id.clone(),
            format!(
                "exceeded max restarts ({max_restart}): {}",
                event.exit_reason
            ),
        );
        mgr.restart_contexts.remove(&plugin_id);
        return;
    }
    mgr.restart_counts.insert(plugin_id.clone(), new_count);

    let backoff = restart_backoff(new_count);
    info!(
        "Plugin {} restarting in {:?} (attempt {}/{})",
        plugin_id, backoff, new_count, max_restart
    );
    tokio::select! {
        _ = tokio::time::sleep(backoff) => {}
        _ = ctx.cancel_token.cancelled() => {
            info!("Plugin {} restart backoff cancelled", plugin_id);
            mgr.restart_contexts.remove(&plugin_id);
            return;
        }
    }

    if ctx.cancel_token.is_cancelled() {
        mgr.restart_contexts.remove(&plugin_id);
        return;
    }

    // 重启前钩子：重新向 HostApi 注册句柄，确保新进程在握手与 init 期即可调用 host/*。
    (ctx.before_restart)(&plugin_id);

    let locale = ctx.locale.read().clone();
    match mgr
        .load_under_lock(
            &ctx.plugin_dir,
            &ctx.manifest,
            ctx.host_call_handler.clone(),
            ctx.on_restart.clone(),
            ctx.on_crash.clone(),
            ctx.before_restart.clone(),
            new_count,
            &locale,
            Some(&ctx.cancel_token),
        )
        .await
    {
        Ok(registered) => {
            if is_restart_cancelled(mgr, &plugin_id, &ctx.cancel_token) {
                warn!(
                    "Plugin {} cancelled during restart spawn; rolling back new process",
                    plugin_id
                );
                let _ = mgr
                    .teardown_under_lock(&plugin_id, DEFAULT_SHUTDOWN_TIMEOUT)
                    .await;
                ctx.host_call_handler.release_host_handle();
                return;
            }
            if let Err(reason) = (ctx.on_restart)(registered).await {
                error!(
                    "Plugin {} restart registration/init failed: {}; rolling back new process",
                    plugin_id, reason
                );
                let _ = mgr
                    .teardown_under_lock(&plugin_id, DEFAULT_SHUTDOWN_TIMEOUT)
                    .await;
                mgr.last_errors.insert(plugin_id.clone(), reason.clone());
                ctx.host_call_handler.release_host_handle();
                ctx.host_call_handler.on_restart_failed(&reason);
                return;
            }
            info!("Plugin {} successfully restarted", plugin_id);
        }
        Err(e) => {
            let reason = e.to_string();
            error!("Failed to restart plugin {}: {}", plugin_id, reason);
            mgr.restart_contexts.remove(&plugin_id);
            mgr.last_errors.insert(plugin_id.clone(), reason.clone());
            ctx.host_call_handler.release_host_handle();
            ctx.host_call_handler.on_restart_failed(&reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HEALTH_RESET_WINDOW, find_component_id_collision, restart_backoff,
        should_reset_restart_count,
    };
    use std::time::Duration;

    /// 指数退避序列：1s → 2s → 4s → 8s → 16s → 30s 上限封顶。
    #[test]
    fn restart_backoff_grows_exponentially_and_caps_at_30s() {
        assert_eq!(restart_backoff(1), Duration::from_secs(1));
        assert_eq!(restart_backoff(2), Duration::from_secs(2));
        assert_eq!(restart_backoff(3), Duration::from_secs(4));
        assert_eq!(restart_backoff(4), Duration::from_secs(8));
        assert_eq!(restart_backoff(5), Duration::from_secs(16));
        assert_eq!(restart_backoff(6), Duration::from_secs(30));
        assert_eq!(restart_backoff(10), Duration::from_secs(30));
    }

    /// 连续健康运行超过 5 分钟触发重启计数重置。
    #[test]
    fn health_window_resets_restart_count_after_5_minutes() {
        assert!(!should_reset_restart_count(Duration::from_secs(299)));
        assert!(should_reset_restart_count(HEALTH_RESET_WINDOW));
        assert!(should_reset_restart_count(Duration::from_secs(600)));
    }

    /// 冲突预检契约：返回第一个被占用的组件 id；全部可用时返回 None。
    #[test]
    fn collision_check_finds_first_taken_id() {
        let ids = vec!["free".to_string(), "taken".to_string(), "other".to_string()];
        let taken = |id: &str| id == "taken";
        assert_eq!(
            find_component_id_collision(&ids, taken),
            Some("taken".to_string())
        );
    }

    /// 无冲突时返回 None，加载预检可放行。
    #[test]
    fn collision_check_returns_none_when_all_free() {
        let ids = vec!["a".to_string(), "b".to_string()];
        assert_eq!(find_component_id_collision(&ids, |_| false), None);
    }

    /// 即使旧 `ctx.cancel_token` 未被取消，只要 `restart_contexts` 中新替换的活跃上下文令牌
    /// 已被取消或被移除，`is_restart_cancelled` 必须判定为已取消。
    #[test]
    fn is_restart_cancelled_detects_cancelled_or_missing_active_context() {
        use super::{PluginHostManager, PluginRestartContext, is_restart_cancelled};
        use crate::host_dispatch::HostCallHandler;
        use hare_plugin_api::PluginMode;
        use hare_plugin_protocol::error::JsonRpcError;
        use hare_plugin_protocol::manifest::{Manifest, PluginSection};
        use parking_lot::RwLock;
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::AtomicU32;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        struct NoopHandler;
        #[async_trait::async_trait]
        impl HostCallHandler for NoopHandler {
            async fn handle_host_call(
                &self,
                _method: &str,
                _params: Option<Box<hare_plugin_protocol::RawValue>>,
            ) -> Result<Option<Box<hare_plugin_protocol::RawValue>>, JsonRpcError> {
                unreachable!()
            }
        }

        let root = tempfile::tempdir().expect("tempdir");
        let mgr = PluginHostManager::new(
            root.path().join("plugins"),
            root.path().join("data"),
            root.path().join("logs"),
        );
        let plugin_id = "com.example.cancel-check";
        let stale_token = CancellationToken::new();
        let active_token = CancellationToken::new();

        // 无活跃上下文时应判定为已取消
        assert!(is_restart_cancelled(&mgr, plugin_id, &stale_token));

        let (crash_tx, _crash_rx) = mpsc::channel(1);
        let ctx2 = Arc::new(PluginRestartContext {
            manifest: Manifest {
                plugin: PluginSection {
                    id: plugin_id.to_string(),
                    name: "Cancel Check".to_string(),
                    version: "1.0.0".to_string(),
                    protocol_version: None,
                    description: String::new(),
                    author: String::new(),
                    mode: Some(PluginMode::Inline),
                    hotkey: None,
                    trigger_keywords: Some(vec![]),
                    trigger_description: None,
                    supported_os: vec!["windows".to_string()],
                    priority: Some(100),
                    homepage: None,
                    license: None,
                    match_rules: vec![],
                },
                runtime: Default::default(),
                components: Default::default(),
                ui: None,
                icon: None,
                permissions: Default::default(),
            },
            plugin_dir: PathBuf::from("."),
            host_call_handler: Arc::new(NoopHandler),
            crash_tx,
            on_restart: Arc::new(|_| Box::pin(async { Ok(()) })),
            on_crash: Arc::new(|_| {}),
            before_restart: Arc::new(|_| {}),
            instance_id: 2,
            cancel_token: active_token.clone(),
            restart_count: AtomicU32::new(1),
            locale: RwLock::new("zh-CN".to_string()),
        });
        mgr.restart_contexts.insert(plugin_id.to_string(), ctx2);

        assert!(!is_restart_cancelled(&mgr, plugin_id, &stale_token));

        // 仅取消新替换的 ctx2.cancel_token（stale_token 未取消）
        active_token.cancel();
        assert!(is_restart_cancelled(&mgr, plugin_id, &stale_token));

        // 仅取消旧令牌
        mgr.restart_contexts.remove(plugin_id);
        let stale_cancelled = CancellationToken::new();
        stale_cancelled.cancel();
        assert!(is_restart_cancelled(&mgr, plugin_id, &stale_cancelled));
    }

    #[test]
    fn validate_manifest_enforces_command_is_file_os_bounds_and_provides_match() {
        use super::{validate_discovered_components, validate_manifest};
        use hare_plugin_api::config::ComponentType;
        use hare_plugin_protocol::manifest::Manifest;
        use hare_plugin_protocol::messages::{ComponentDescriptor, ComponentKind};

        let dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin dir");
        let exe_path = bin_dir.join("plugin.exe");
        std::fs::write(&exe_path, b"dummy").expect("write dummy exe");
        let current_os = std::env::consts::OS;

        let parse = |toml_str: &str| -> Manifest { toml::from_str(toml_str).expect("parse toml") };

        // 1. 空 command / 指向目录的 command → Err
        let mut empty_cmd = parse(&format!(
            r#"
[plugin]
id = "com.example.emptycmd"
name = "EmptyCmd"
version = "1.0.0"
description = "d"
author = "a"
supportedOs = ["{current_os}"]
[runtime]
command = ""
[components]
provides = ["data_source"]
"#
        ));
        assert!(validate_manifest(&mut empty_cmd, dir.path()).is_err());

        let mut dir_cmd = parse(&format!(
            r#"
[plugin]
id = "com.example.dircmd"
name = "DirCmd"
version = "1.0.0"
description = "d"
author = "a"
supportedOs = ["{current_os}"]
[runtime]
command = "./bin"
[components]
provides = ["data_source"]
"#
        ));
        assert!(validate_manifest(&mut dir_cmd, dir.path()).is_err());

        // 2. plugin_id 超过 128 字符 → Err
        let long_id = format!("com.example.{}", "a".repeat(120));
        assert!(long_id.len() > 128);
        let mut long_id_manifest = parse(&format!(
            r#"
[plugin]
id = "{long_id}"
name = "LongId"
version = "1.0.0"
description = "d"
author = "a"
supportedOs = ["{current_os}"]
[runtime]
command = "./bin/plugin.exe"
[components]
provides = ["data_source"]
"#
        ));
        assert!(validate_manifest(&mut long_id_manifest, dir.path()).is_err());

        // 3. supportedOs 不含当前 OS → Err
        let other_os = if current_os == "windows" {
            "macos"
        } else {
            "windows"
        };
        let mut wrong_os = parse(&format!(
            r#"
[plugin]
id = "com.example.wrongos"
name = "WrongOs"
version = "1.0.0"
description = "d"
author = "a"
supportedOs = ["{other_os}"]
[runtime]
command = "./bin/plugin.exe"
[components]
provides = ["data_source"]
"#
        ));
        assert!(validate_manifest(&mut wrong_os, dir.path()).is_err());

        // 4. provides 含 "plugin" 但缺失显式 mode/priority/triggerKeywords → Err
        let mut missing_mode = parse(&format!(
            r#"
[plugin]
id = "com.example.nomode"
name = "NoMode"
version = "1.0.0"
description = "d"
author = "a"
triggerKeywords = []
supportedOs = ["{current_os}"]
priority = 100
[runtime]
command = "./bin/plugin.exe"
[components]
provides = ["plugin"]
"#
        ));
        assert!(validate_manifest(&mut missing_mode, dir.path()).is_err());

        let mut missing_priority = parse(&format!(
            r#"
[plugin]
id = "com.example.noprio"
name = "NoPrio"
version = "1.0.0"
description = "d"
author = "a"
mode = "inline"
triggerKeywords = []
supportedOs = ["{current_os}"]
[runtime]
command = "./bin/plugin.exe"
[components]
provides = ["plugin"]
"#
        ));
        assert!(validate_manifest(&mut missing_priority, dir.path()).is_err());

        // provides 不匹配 get_components → Err；重复 component_id 或 > 1 Plugin → Err
        let mut declared_ds_only = parse(&format!(
            r#"
[plugin]
id = "com.example.dsonly"
name = "DsOnly"
version = "1.0.0"
description = "d"
author = "a"
supportedOs = ["{current_os}"]
[runtime]
command = "./bin/plugin.exe"
[components]
provides = ["data_source"]
"#
        ));
        validate_manifest(&mut declared_ds_only, dir.path()).expect("纯组件应通过校验");

        let undeclared_plugin_desc = ComponentDescriptor {
            component_id: "comp.main".into(),
            component_name: "Main".into(),
            component_description: String::new(),
            component_type: ComponentType::Plugin,
            kind: ComponentKind::Plugin,
            priority: 50,
        };
        assert!(
            validate_discovered_components(&declared_ds_only, &[undeclared_plugin_desc]).is_err()
        );

        let valid_plugin = parse(&format!(
            r#"
[plugin]
id = "com.example.validp"
name = "ValidP"
version = "1.0.0"
description = "d"
author = "a"
mode = "inline"
triggerKeywords = []
supportedOs = ["{current_os}"]
priority = 50
[runtime]
command = "./bin/plugin.exe"
[components]
provides = ["plugin", "data_source"]
"#
        ));
        let dup_a = ComponentDescriptor {
            component_id: "dup.id".into(),
            component_name: "A".into(),
            component_description: String::new(),
            component_type: ComponentType::DataSource,
            kind: ComponentKind::DataSource,
            priority: 50,
        };
        let dup_b = dup_a.clone();
        assert!(validate_discovered_components(&valid_plugin, &[dup_a.clone(), dup_b]).is_err());

        let p1 = ComponentDescriptor {
            component_id: "p1".into(),
            component_name: "P1".into(),
            component_description: String::new(),
            component_type: ComponentType::Plugin,
            kind: ComponentKind::Plugin,
            priority: 50,
        };
        let p2 = ComponentDescriptor {
            component_id: "p2".into(),
            component_name: "P2".into(),
            component_description: String::new(),
            component_type: ComponentType::Plugin,
            kind: ComponentKind::Plugin,
            priority: 50,
        };
        assert!(validate_discovered_components(&valid_plugin, &[p1.clone(), p2]).is_err());

        // 空组件列表及 provides 中声明的能力未在 get_components 中完整上报 → Err
        assert!(validate_discovered_components(&valid_plugin, &[]).is_err());
        assert!(validate_discovered_components(&valid_plugin, std::slice::from_ref(&p1)).is_err());
        assert!(
            validate_discovered_components(&valid_plugin, std::slice::from_ref(&dup_a)).is_err()
        );
        validate_discovered_components(&valid_plugin, &[p1, dup_a])
            .expect("provides 与 get_components 完全匹配时应通过");

        // 5. startupTimeout 钳位 1..=30，maxRestart 钳位 0..=10
        let mut bounds_low = parse(&format!(
            r#"
[plugin]
id = "com.example.boundslow"
name = "BoundsLow"
version = "1.0.0"
description = "d"
author = "a"
supportedOs = ["{current_os}"]
[runtime]
command = "./bin/plugin.exe"
startupTimeout = 0
maxRestart = 0
[components]
provides = ["data_source"]
"#
        ));
        validate_manifest(&mut bounds_low, dir.path()).expect("bounds low valid");
        assert_eq!(bounds_low.runtime.startup_timeout, 1);
        assert_eq!(bounds_low.runtime.max_restart, 0);

        let mut bounds_high = parse(&format!(
            r#"
[plugin]
id = "com.example.boundshigh"
name = "BoundsHigh"
version = "1.0.0"
description = "d"
author = "a"
supportedOs = ["{current_os}"]
[runtime]
command = "./bin/plugin.exe"
startupTimeout = 120
maxRestart = 50
[components]
provides = ["data_source"]
"#
        ));
        validate_manifest(&mut bounds_high, dir.path()).expect("bounds high valid");
        assert_eq!(bounds_high.runtime.startup_timeout, 30);
        assert_eq!(bounds_high.runtime.max_restart, 10);

        // 6. icon.path 含 "../outside.png"（即使文件不存在）→ Err
        let mut traversal_icon = parse(&format!(
            r#"
[plugin]
id = "com.example.iconesc"
name = "IconEsc"
version = "1.0.0"
description = "d"
author = "a"
supportedOs = ["{current_os}"]
[runtime]
command = "./bin/plugin.exe"
[components]
provides = ["data_source"]
[icon]
path = "../outside.png"
"#
        ));
        assert!(validate_manifest(&mut traversal_icon, dir.path()).is_err());

        // 7. protocolVersion 主版本兼容（"3.1" 通过，"2.0" / "4.0" 拒绝）
        let mut minor_compat = parse(&format!(
            r#"
[plugin]
id = "com.example.pv31"
name = "PV31"
version = "1.0.0"
protocolVersion = "3.1"
description = "d"
author = "a"
supportedOs = ["{current_os}"]
[runtime]
command = "./bin/plugin.exe"
[components]
provides = ["data_source"]
"#
        ));
        validate_manifest(&mut minor_compat, dir.path()).expect("protocolVersion=3.1 应兼容通过");

        for bad_pv in ["2.0", "4.0"] {
            let mut incompatible = parse(&format!(
                r#"
[plugin]
id = "com.example.pvbad"
name = "PVBad"
version = "1.0.0"
protocolVersion = "{bad_pv}"
description = "d"
author = "a"
supportedOs = ["{current_os}"]
[runtime]
command = "./bin/plugin.exe"
[components]
provides = ["data_source"]
"#
            ));
            assert!(
                validate_manifest(&mut incompatible, dir.path()).is_err(),
                "protocolVersion={bad_pv} 必须被 plugin-host 拒绝"
            );
        }
    }

    #[test]
    fn host_manager_projects_diagnostics_for_errors_and_restarts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = super::PluginHostManager::new(
            dir.path().join("plugins"),
            dir.path().join("data"),
            dir.path().join("logs"),
        );

        assert!(mgr.diagnostics("com.example.missing").is_none());

        mgr.last_errors
            .insert("com.example.broken".into(), "handshake timeout".into());
        mgr.restart_counts.insert("com.example.broken".into(), 2);
        let diag = mgr
            .diagnostics("com.example.broken")
            .expect("diagnostics should be present when error or restarts exist");
        assert_eq!(diag.pid, None);
        assert_eq!(diag.restart_count, 2);
        assert_eq!(diag.last_error.as_deref(), Some("handshake timeout"));

        let meta = hare_plugin_api::plugin::PluginMetadata {
            id: "com.example.broken".into(),
            name: "Broken".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: "tester".into(),
            trigger_keywords: Vec::new(),
            trigger_description: None,
            supported_os: vec!["windows".into()],
            priority: 100,
            kind: hare_plugin_api::plugin::PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: hare_plugin_api::plugin::PluginMode::Inline,
            match_rules: Vec::new(),
        };
        let installed = crate::installed::InstalledPlugin {
            dir: dir.path().join("plugins/broken"),
            manifest: toml::from_str(
                r#"
[plugin]
id = "com.example.broken"
name = "Broken"
version = "1.0.0"
description = ""
author = "tester"
supportedOs = ["windows"]
[runtime]
command = "./bin/broken.exe"
[components]
provides = ["data_source"]
"#,
            )
            .expect("parse manifest"),
            metadata: meta,
        };
        let info = mgr.to_info(&installed, |_| true, |_| true);
        let projected = info.diagnostics.expect("to_info must project diagnostics");
        assert_eq!(projected.restart_count, 2);
        assert_eq!(projected.last_error.as_deref(), Some("handshake timeout"));
    }

    /// 验证 `process_state_to_runtime_state` 将全部 5 种 `ProcessState` 精确映射为 `PluginRuntimeState`。
    #[test]
    fn process_state_maps_to_runtime_state_accurately() {
        use super::process_state_to_runtime_state;
        use crate::process::ProcessState;
        use hare_plugin_api::PluginRuntimeState;

        assert_eq!(
            process_state_to_runtime_state(&ProcessState::Starting),
            PluginRuntimeState::Starting
        );
        assert_eq!(
            process_state_to_runtime_state(&ProcessState::Running),
            PluginRuntimeState::Running
        );
        assert_eq!(
            process_state_to_runtime_state(&ProcessState::Stopped),
            PluginRuntimeState::Stopped
        );
        assert_eq!(
            process_state_to_runtime_state(&ProcessState::Crashed {
                restarts: 2,
                last_error: "exit 1".into(),
            }),
            PluginRuntimeState::Crashed
        );
        assert_eq!(
            process_state_to_runtime_state(&ProcessState::Error("init fail".into())),
            PluginRuntimeState::Error
        );
    }

    /// 验证 `resolve_plugin_command` 处理规范化路径（含 Windows `\\?\` 逐字目录与无后缀 `.exe` 回退）并在缺失时回显具体命令名。
    #[test]
    fn resolve_plugin_command_handles_canonical_dir_exe_fallback_and_informative_error() {
        use super::resolve_plugin_command;

        let dir = tempfile::tempdir().expect("create tempdir");
        let canonical_dir = dir.path().canonicalize().expect("canonicalize tempdir");

        let missing_err =
            resolve_plugin_command(&canonical_dir, "./bin/demo.exe").expect_err("缺失命令应报错");
        assert!(
            missing_err.to_string().contains("./bin/demo.exe"),
            "错误应携带具体缺失的 runtime.command: {missing_err}"
        );

        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin");
        let exe_path = bin_dir.join("demo.exe");
        std::fs::write(&exe_path, b"fake-bin").expect("write exe");

        // 传入带 `\\?\` 的 canonical_dir + `./bin/demo.exe` 必须解析成功
        let resolved = resolve_plugin_command(&canonical_dir, "./bin/demo.exe")
            .expect("canonical_dir + ./bin/demo.exe 应成功");
        assert_eq!(resolved, exe_path.canonicalize().unwrap());

        // Windows 下无扩展名命令自动回退到 `.exe`
        #[cfg(windows)]
        {
            let resolved_fallback = resolve_plugin_command(&canonical_dir, "./bin/demo")
                .expect("Windows 无扩展名命令应自动匹配 .exe");
            assert_eq!(resolved_fallback, exe_path.canonicalize().unwrap());
        }
    }

    /// 验证 `active_cancel_tokens` 在握手期即可被 `unload`/`stop`/`rollback_failed_load`/`shutdown_all`
    /// 立即取消，且 RAII 守卫退出作用域后自动清理。
    #[tokio::test]
    async fn active_cancel_tokens_interrupt_inflight_handshake_and_cleanup_on_drop() {
        use super::{ActiveCancelTokenGuard, PluginHostManager};
        use tokio_util::sync::CancellationToken;

        let root = tempfile::tempdir().expect("tempdir");
        let mgr = PluginHostManager::new(
            root.path().join("plugins"),
            root.path().join("data"),
            root.path().join("logs"),
        );

        // 1. 模拟在途 plugin/initialize（持有 op_lock 且尚未写入 restart_contexts）
        let plugin_id = "com.example.slow-init";
        let op_lock = mgr.op_lock_for(plugin_id);
        let guard = op_lock.lock().await;
        let token = CancellationToken::new();
        mgr.active_cancel_tokens
            .insert(plugin_id.to_string(), token.clone());

        let mgr_unload = mgr.clone();
        let unload_task = tokio::spawn(async move { mgr_unload.unload(plugin_id).await });

        // unload 必须在等待 op_lock 前即取消 active_cancel_tokens 中的令牌
        tokio::time::timeout(Duration::from_secs(1), token.cancelled())
            .await
            .expect("unload 必须立即取消在途握手的 active_cancel_tokens");
        mgr.active_cancel_tokens.remove(plugin_id);
        drop(guard);
        unload_task.await.unwrap().unwrap();

        // 2. 验证 stop / rollback_failed_load / shutdown_all 及 RAII 清理守卫
        for (pid, mode) in [
            ("com.example.stop-init", "stop"),
            ("com.example.rollback-init", "rollback"),
            ("com.example.shutdown-init", "shutdown"),
        ] {
            let tok = CancellationToken::new();
            mgr.active_cancel_tokens
                .insert(pid.to_string(), tok.clone());
            let _raii = ActiveCancelTokenGuard {
                map: &mgr.active_cancel_tokens,
                plugin_id: pid.to_string(),
            };
            match mode {
                "stop" => {
                    let _ = mgr.stop(pid).await;
                }
                "rollback" => {
                    let _ = mgr.rollback_failed_load(pid, "init failed").await;
                }
                _ => {
                    mgr.shutdown_all(Duration::from_millis(50)).await;
                }
            }
            assert!(tok.is_cancelled(), "{mode} 必须取消 active_cancel_tokens");
        }
        assert!(
            mgr.active_cancel_tokens.is_empty(),
            "RAII 守卫析构后 active_cancel_tokens 必须清空"
        );
    }
}
