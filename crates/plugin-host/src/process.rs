//! PluginProcess — subprocess lifecycle management.

use parking_lot::RwLock;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use hare_plugin_api::config::{ConfigActionDef, SettingDefinition};
use hare_plugin_api::{PanelInteraction, ResultAction};
use hare_plugin_protocol::manifest::Manifest;
use hare_plugin_protocol::messages::*;
use hare_plugin_protocol::methods::plugin as plugin_methods;
use hare_plugin_protocol::{
    PROTOCOL_VERSION, ProtocolError, RawValue, protocol_version_compatible,
};

use crate::client::{IncomingRequest, JsonRpcClient};
use crate::host_dispatch::{HostCallHandler, PluginEventSink};
use crate::job::ProcessJob;
use crate::transport::stdio::StdioTransport;

/// 全局单调进程实例计数器（区分同 `plugin_id` 重载/重启后的不同进程代际）。
static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// 看门狗检测到插件子进程非优雅退出后发往管理器的事件。
#[derive(Debug, Clone)]
pub struct ProcessExitEvent {
    /// 退出的插件 ID。
    pub plugin_id: String,
    /// 对应 `PluginProcess.instance_id`，用于核对代际、防并发卸载/重载竞态。
    pub instance_id: u64,
    /// 该插件清单中声明的 `auto_restart` 开关。
    pub auto_restart: bool,
    /// 子进程非预期退出原因摘要（含系统退出码）。
    pub exit_reason: String,
}

/// Tracks the lifecycle state of a plugin subprocess.
#[derive(Debug, Clone)]
pub enum ProcessState {
    Starting,
    Running,
    Crashed { restarts: u32, last_error: String },
    Stopped,
    Error(String),
}

/// Result of the initialization handshake with a plugin subprocess.
pub struct InitResult {
    pub plugin_id: String,
    pub components: Vec<ComponentDescriptor>,
    pub settings_schemas: Vec<(String, Vec<SettingDefinition>)>,
    pub settings_values: Vec<(String, serde_json::Value)>,
    pub config_actions_map: Vec<(String, Vec<ConfigActionDef>)>,
    /// 每个 ActionExecutor 组件的 supported_actions 结果，按 component_id 索引。
    /// 在 discover_components 期间通过 plugin/supported_actions 获取，
    /// 供 build_adapters 直接使用，避免 ConfigActionDef → ResultAction 语义错配。
    pub executor_actions_map: Vec<(String, Vec<ResultAction>)>,
    /// 每个组件的默认启用状态（plugin/get_default_enabled），按 component_id 索引。
    pub default_enabled_map: Vec<(String, bool)>,
    /// Plugin 组件的交互策略（plugin/interaction_policy）初始值，按 component_id 索引。
    /// 策略为插件级语义（仅 Plugin 组件有），只对 Plugin 种类拉取；
    /// 查询/设置变更期间由 RemoteComponent 刷新（策略可随设置动态变化）。
    pub interaction_policy_map: Vec<(String, PanelInteraction)>,
    /// KeywordOptimizer 组件的声明属性（plugin/keyword_optimizer_info），按
    /// component_id 索引。input_source / priority 只对 KeywordOptimizer 种类拉取；
    /// 设置变更期间由 RemoteComponent 刷新。
    pub keyword_optimizer_info_map: Vec<(String, KeywordOptimizerInfo)>,
}

/// Manages a single plugin subprocess instance.
pub struct PluginProcess {
    pub plugin_id: String,
    pub manifest: Manifest,
    pub state: Arc<RwLock<ProcessState>>,
    pub client: Arc<JsonRpcClient>,
    pub data_dir: PathBuf,
    /// 单调递增的进程实例 ID，供崩溃处理器与重启上下文校验代际。
    pub instance_id: u64,
    /// 子进程完成握手进入 Running 态的时间戳（用于 5 分钟健康窗口清零重启计数）。
    pub started_at: Instant,
    /// Handle to the child process for health monitoring.
    child_handle: Arc<parking_lot::Mutex<Option<tokio::process::Child>>>,
    /// Channel to notify PluginHostManager when the process exits unexpectedly.
    crash_tx: mpsc::Sender<ProcessExitEvent>,
    /// 该插件已重启的次数（0 = 初次启动）。
    /// 仅用于观测；权威的重启计数器在 PluginRestartContext 中。
    pub restart_count: u32,
    /// 子进程的 PID，用于强制终止（当持有句柄不可用时的兜底）。
    pub pid: Option<u32>,
    /// OS 级进程树兜底句柄（Windows Job Object / Unix setsid 进程组）。
    job: Option<Arc<ProcessJob>>,
    /// 标记子进程是否已被 `wait()` 回收，防止回收后再向可能复用的 PID 发起强杀。
    reaped: Arc<AtomicBool>,
    /// 入站 `host/*` 分发器取消令牌：进程退出或卸载时取消，立即中止慢速在途调用（如 `host/model.*`）。
    dispatch_cancel: CancellationToken,
    /// Windows 下复制的进程句柄（用于优先通过句柄 TerminateProcess，避免 PID 复用 TOCTOU）。
    #[cfg(windows)]
    os_process_handle: Option<std::os::windows::io::OwnedHandle>,
    /// watchdog 任务句柄：进程退出时该任务完成，shutdown 据此等待退出。
    watchdog_handle: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for PluginProcess {
    fn drop(&mut self) {
        self.dispatch_cancel.cancel();
        self.client.close_and_abort();
    }
}

impl PluginProcess {
    /// 启动插件子进程并完成握手与协议版本兼容性校验。
    ///
    /// 参数：`manifest`/`plugin_dir`/`data_dir`/`log_dir` - 插件目录与运行配置；
    ///       `host_call_handler` - `host/*` 处理器；`crash_tx` - 非优雅退出上报通道；
    ///       `restart_count` - 已重启次数；`locale` - 宿主界面语言；
    ///       `cancel_token` - 可选取消令牌，用于在握手阶段响应卸载/关停。
    /// 返回：已进入 Running 态的 `PluginProcess`；握手失败或取消时立即回滚清理进程并返回错误。
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        manifest: &Manifest,
        plugin_dir: &Path,
        data_dir: &Path,
        log_dir: &Path,
        host_call_handler: Arc<dyn HostCallHandler>,
        crash_tx: mpsc::Sender<ProcessExitEvent>,
        restart_count: u32,
        locale: &str,
        cancel_token: Option<&CancellationToken>,
    ) -> Result<Self, ProtocolError> {
        Self::spawn_with_policy_hook(
            manifest,
            plugin_dir,
            data_dir,
            log_dir,
            host_call_handler,
            crash_tx,
            restart_count,
            locale,
            cancel_token,
            None,
        )
        .await
    }

    /// 启动插件子进程并注入交互策略变更通知回调。
    // 内部子进程装配入口聚合了目录路径、通信通道、回调与取消令牌，拆分为参数结构体会增加无复用价值的样板代码。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_with_policy_hook(
        manifest: &Manifest,
        plugin_dir: &Path,
        data_dir: &Path,
        log_dir: &Path,
        host_call_handler: Arc<dyn HostCallHandler>,
        crash_tx: mpsc::Sender<ProcessExitEvent>,
        restart_count: u32,
        locale: &str,
        cancel_token: Option<&CancellationToken>,
        on_policy_changed: Option<PolicyChangedCallback>,
    ) -> Result<Self, ProtocolError> {
        let plugin_id = manifest.plugin.id.clone();

        // 复用统一命令解析实现，规范化并复核可执行文件位于插件目录内且为常规文件，消除 TOCTOU
        let canonical_cmd =
            crate::manager::resolve_plugin_command(plugin_dir, &manifest.runtime.command)
                .map_err(|e| ProtocolError::InvalidFrame(e.to_string()))?;

        // Build environment: pass data_dir and log_dir
        let env = vec![
            ("HARE_PLUGIN_ID".to_string(), plugin_id.clone()),
            (
                "HARE_DATA_DIR".to_string(),
                data_dir.to_string_lossy().to_string(),
            ),
            (
                "HARE_LOG_DIR".to_string(),
                log_dir.to_string_lossy().to_string(),
            ),
        ];

        info!("Spawning plugin {}: {:?}", plugin_id, canonical_cmd);

        let transport =
            StdioTransport::spawn(&canonical_cmd, &manifest.runtime.args, plugin_dir, &env).await?;

        let pid = transport.pid();
        #[cfg(windows)]
        let os_process_handle = duplicate_process_handle(&transport.child);

        // Split transport so we can keep the child handle for health monitoring
        let StdioTransport {
            child,
            stdin: child_stdin,
            stdout: child_stdout,
            stderr: child_stderr,
            job,
        } = transport;
        let job = job.map(Arc::new);
        let child_handle = Arc::new(parking_lot::Mutex::new(Some(child)));

        // Start stderr logger task (persistent BufWriter<File>, raw bytes, 10 MiB rotation)
        let log_file = log_dir.join(format!("{}.log", plugin_id));
        let stderr_pid = plugin_id.clone();
        tokio::spawn(async move {
            pump_stderr_to_log(child_stderr, log_file, MAX_LOG_SIZE, &stderr_pid).await;
        });

        // Set up incoming request/notification channels
        let (incoming_request_tx, incoming_request_rx) = mpsc::channel::<IncomingRequest>(64);
        let (incoming_notification_tx, incoming_notification_rx) =
            mpsc::channel::<(String, Option<Box<RawValue>>)>(64);

        let client = JsonRpcClient::new(
            child_stdout,
            child_stdin,
            incoming_request_tx,
            incoming_notification_tx,
        );

        // 注入宿主 → 插件事件推送通道（重启 spawn 覆盖为新通道）。
        host_call_handler.attach_event_sink(spawn_event_forwarder(client.clone()));

        let dispatch_cancel = CancellationToken::new();
        let _ = spawn_incoming_dispatchers_with_policy(
            client.clone(),
            host_call_handler.clone(),
            incoming_request_rx,
            incoming_notification_rx,
            on_policy_changed,
            dispatch_cancel.clone(),
        );

        let host_version = env!("CARGO_PKG_VERSION").to_string();
        let protocol_version = hare_plugin_protocol::PROTOCOL_VERSION.to_string();

        // Step 1: plugin/initialize
        let init_params = InitializeParams {
            host_version: host_version.clone(),
            protocol_version: protocol_version.clone(),
            data_dir: data_dir.to_string_lossy().to_string(),
            log_dir: log_dir.to_string_lossy().to_string(),
            plugin_id: plugin_id.clone(),
            locale: locale.to_string(),
        };

        let init_future = client.call::<_, InitializeResult>(
            plugin_methods::INITIALIZE,
            init_params,
            Duration::from_secs(manifest.runtime.startup_timeout),
        );
        let init_res = match cancel_token {
            Some(token) => tokio::select! {
                res = init_future => res,
                _ = token.cancelled() => Err(ProtocolError::TransportClosed),
            },
            None => init_future.await,
        };

        let init_result = match init_res {
            Ok(res) => res,
            Err(e) => {
                cleanup_failed_spawn(
                    &host_call_handler,
                    &client,
                    &dispatch_cancel,
                    &child_handle,
                    job.as_deref(),
                    #[cfg(windows)]
                    os_process_handle.as_ref(),
                    pid,
                )
                .await;
                return Err(e);
            }
        };

        info!(
            "Plugin {} initialized (pid={:?}), result: {:?}",
            plugin_id, pid, init_result
        );

        // 协议版本兼容性闸门：major 相同即兼容。
        if !protocol_version_compatible(&init_result.protocol_version, PROTOCOL_VERSION) {
            cleanup_failed_spawn(
                &host_call_handler,
                &client,
                &dispatch_cancel,
                &child_handle,
                job.as_deref(),
                #[cfg(windows)]
                os_process_handle.as_ref(),
                pid,
            )
            .await;
            return Err(ProtocolError::ProtocolVersionIncompatible {
                plugin: plugin_id.clone(),
                expected: PROTOCOL_VERSION.to_string(),
                got: init_result.protocol_version,
            });
        }

        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let process = Self {
            plugin_id: plugin_id.clone(),
            manifest: manifest.clone(),
            state: Arc::new(RwLock::new(ProcessState::Running)),
            client,
            data_dir: data_dir.to_path_buf(),
            instance_id,
            started_at: Instant::now(),
            child_handle,
            crash_tx,
            restart_count,
            pid,
            job,
            reaped: Arc::new(AtomicBool::new(false)),
            dispatch_cancel,
            #[cfg(windows)]
            os_process_handle,
            watchdog_handle: parking_lot::Mutex::new(None),
        };

        // Start health monitoring
        *process.watchdog_handle.lock() = Some(process.spawn_watchdog());

        Ok(process)
    }

    /// Run the post-initialization discovery sequence:
    /// plugin/get_components, and for each component:
    /// plugin/get_settings_schema, plugin/get_settings, plugin/config_actions.
    /// 对 ActionExecutor 组件还会额外调用 plugin/supported_target_types
    /// 和 plugin/supported_actions，收集真实的 ResultAction 列表。
    /// 插件级元数据由宿主从清单构造，不在本序列。
    pub async fn discover_components(&self) -> Result<InitResult, ProtocolError> {
        let plugin_id = self.plugin_id.clone();

        // plugin/get_components
        let components: Vec<ComponentDescriptor> = self
            .client
            .call(
                plugin_methods::GET_COMPONENTS,
                serde_json::Value::Null,
                Duration::from_secs(5),
            )
            .await?;

        // 为每个组件拉取 schema、settings、config_actions。
        // 对 ActionExecutor 组件额外拉取 supported_actions。
        let mut settings_schemas = Vec::new();
        let mut settings_values = Vec::new();
        let mut config_actions_map = Vec::new();
        let mut executor_actions_map: Vec<(String, Vec<hare_plugin_api::ResultAction>)> =
            Vec::new();
        let mut default_enabled_map = Vec::new();
        let mut interaction_policy_map = Vec::new();
        let mut keyword_optimizer_info_map = Vec::new();

        for comp in &components {
            let schema: Vec<hare_plugin_api::config::SettingDefinition> = self
                .client
                .call(
                    plugin_methods::GET_SETTINGS_SCHEMA,
                    GetSettingsSchemaParams {
                        component_id: comp.component_id.clone(),
                    },
                    Duration::from_secs(5),
                )
                .await?;
            settings_schemas.push((comp.component_id.clone(), schema));

            let settings: serde_json::Value = self
                .client
                .call(
                    plugin_methods::GET_SETTINGS,
                    GetSettingsParams {
                        component_id: comp.component_id.clone(),
                    },
                    Duration::from_secs(5),
                )
                .await?;
            settings_values.push((comp.component_id.clone(), settings));

            let actions: Vec<hare_plugin_api::config::ConfigActionDef> = self
                .client
                .call(
                    plugin_methods::CONFIG_ACTIONS,
                    ConfigActionsParams {
                        component_id: comp.component_id.clone(),
                    },
                    Duration::from_secs(5),
                )
                .await?;
            config_actions_map.push((comp.component_id.clone(), actions));

            // 默认启用状态：新协议方法（老 SDK 返回 METHOD_NOT_FOUND 时回退默认 true）。
            let default_enabled: bool = self
                .client
                .call(
                    plugin_methods::GET_DEFAULT_ENABLED,
                    GetDefaultEnabledParams {
                        component_id: comp.component_id.clone(),
                    },
                    Duration::from_secs(5),
                )
                .await
                .unwrap_or(true);
            default_enabled_map.push((comp.component_id.clone(), default_enabled));

            // 交互策略为插件级语义（PanelInteraction 属于 Plugin trait，DataSource/
            // Executor 组件无策略）：仅对 Plugin 种类拉取一次，避免多组件插件 N 次冗余 RPC。
            // 初始值供构造缓存，查询/设置变更期间由 RemoteComponent 刷新。
            if matches!(comp.kind, ComponentKind::Plugin) {
                let policy: PanelInteraction = self
                    .client
                    .call(
                        plugin_methods::INTERACTION_POLICY,
                        InteractionPolicyParams {
                            component_id: comp.component_id.clone(),
                        },
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap_or_default();
                interaction_policy_map.push((comp.component_id.clone(), policy));
            }
            // KeywordOptimizer 优化属性（input_source / priority 为声明字段，
            // 仅对 KeywordOptimizer 种类拉取一次并在设置变更期间由 RemoteComponent 刷新）。
            if matches!(comp.kind, ComponentKind::KeywordOptimizer) {
                let info: KeywordOptimizerInfo = self
                    .client
                    .call(
                        plugin_methods::KEYWORD_OPTIMIZER_INFO,
                        KeywordOptimizerInfoParams {
                            component_id: comp.component_id.clone(),
                        },
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap_or_else(|_| KeywordOptimizerInfo::fallback(comp.priority));
                keyword_optimizer_info_map.push((comp.component_id.clone(), info));
            }

            // 对 ActionExecutor 组件，遍历每种支持的 target_type 拉取
            // supported_actions，按 (id, label) 去重后合并。
            if matches!(comp.kind, ComponentKind::ActionExecutor { .. }) {
                let target_types: Vec<hare_plugin_api::TargetType> = self
                    .client
                    .call(
                        plugin_methods::SUPPORTED_TARGET_TYPES,
                        SupportedTargetTypesParams {
                            component_id: comp.component_id.clone(),
                        },
                        Duration::from_secs(5),
                    )
                    .await?;

                let mut all_actions: Vec<hare_plugin_api::ResultAction> = Vec::new();
                let mut seen = std::collections::HashSet::new();
                for tt in &target_types {
                    let actions: Vec<hare_plugin_api::ResultAction> = self
                        .client
                        .call(
                            plugin_methods::SUPPORTED_ACTIONS,
                            SupportedActionsParams {
                                component_id: comp.component_id.clone(),
                                target_type: *tt,
                            },
                            Duration::from_secs(5),
                        )
                        .await?;
                    for a in actions {
                        // 按 (id, label) 去重 — 同一动作可能被多个 target_type 返回
                        if seen.insert((a.id.clone(), a.label.clone())) {
                            all_actions.push(a);
                        }
                    }
                }
                executor_actions_map.push((comp.component_id.clone(), all_actions));
            }
        }

        Ok(InitResult {
            plugin_id,
            components,
            settings_schemas,
            settings_values,
            config_actions_map,
            executor_actions_map,
            default_enabled_map,
            interaction_policy_map,
            keyword_optimizer_info_map,
        })
    }

    /// 生成一个看门狗任务，监控子进程的生命周期。
    /// 使用事件驱动的等待（`child.wait().await`）——**没有轮询循环**。
    ///
    /// 当进程退出时：
    /// - 如果状态已经是 `Stopped`（优雅关闭），静默返回。
    /// - 否则（无论 `auto_restart` 为真或假），先更新状态再将 `ProcessExitEvent`
    ///   发往 `crash_tx`，由 `PluginHostManager` 统一执行解注册、`detach_event_sink`
    ///   与按需重启。
    ///
    /// 任务完成即进程已退出；返回的 JoinHandle 供 shutdown 等待。
    pub fn spawn_watchdog(&self) -> tokio::task::JoinHandle<()> {
        let plugin_id = self.plugin_id.clone();
        let instance_id = self.instance_id;
        let state = self.state.clone();
        let child_handle = self.child_handle.clone();
        let auto_restart = self.manifest.runtime.auto_restart;
        let restart_count = self.restart_count;
        let crash_tx = self.crash_tx.clone();
        let job = self.job.clone();
        let pid = self.pid;
        let reaped = self.reaped.clone();
        let dispatch_cancel = self.dispatch_cancel.clone();
        let client = self.client.clone();

        tokio::spawn(async move {
            // 从 Mutex 中取出子进程句柄，然后立即释放锁。
            // 关键：parking_lot::Mutex 绝对不能在 .await 期间持有。
            let mut child = {
                let mut guard = child_handle.lock();
                match guard.take() {
                    Some(c) => c,
                    None => return, // 已被取走（例如被先前的 shutdown 取走）
                }
            };

            // 事件驱动等待：tokio 挂起此任务，直到进程退出。
            // 零轮询——运行时只在 OS 通知进程终止时唤醒我们。
            let status = match child.wait().await {
                Ok(s) => s,
                Err(e) => {
                    warn!("Plugin {} wait error: {}", plugin_id, e);
                    return;
                }
            };

            // 子进程已由 wait() 回收：
            // 1. 立即标记 reaped，阻止后续再对已回收的裸 PID 发起强杀；
            // 2. Unix 下在子进程刚退出时立即向独立进程组 `-pgid` 执行一次 `job.terminate()`，
            //    级联清理可能残留的孤儿孙进程（只要孙进程存活，POSIX 保证该 PGID 不可被复用），
            //    并立刻排空 `pgids`，杜绝后续延迟的 shutdown/handle_crash/Drop 误杀复用 PGID。
            reaped.store(true, Ordering::Release);
            #[cfg(unix)]
            if let Some(ref job) = job {
                let _ = job.terminate();
            }
            if let (Some(job), Some(pid)) = (&job, pid) {
                job.disarm_reaped(pid);
            }
            // 子进程已退出，立即取消在途 host/* 分发任务并中止可能因孙进程继承 stdout 滞留的读循环。
            dispatch_cancel.cancel();
            client.close_and_abort();

            info!(
                "Plugin {} (instance={}) process exited with status: {:?}",
                plugin_id, instance_id, status
            );

            // 如果是优雅关闭（PluginProcess::shutdown 已将状态设为 Stopped），不重启不上报。
            if matches!(*state.read(), ProcessState::Stopped) {
                debug!(
                    "Plugin {} was gracefully stopped, not restarting",
                    plugin_id
                );
                return;
            }

            let exit_reason = format!("process exited unexpectedly (status: {status})");
            if !auto_restart {
                *state.write() = ProcessState::Stopped;
                info!(
                    "Plugin {} (instance={}) auto-restart disabled, reporting exit for cleanup",
                    plugin_id, instance_id
                );
            } else {
                // 记录崩溃（仅用于观测）并通知管理者。
                // crash_loop 通过 PluginRestartContext 追踪持久化计数
                // 并强制 max_restart 上限——看门狗只负责检测。
                *state.write() = ProcessState::Crashed {
                    restarts: restart_count + 1,
                    last_error: exit_reason.clone(),
                };
                info!(
                    "Plugin {} (instance={}) crashed (restart #{} so far), notifying manager",
                    plugin_id,
                    instance_id,
                    restart_count + 1
                );
            }

            if crash_tx
                .send(ProcessExitEvent {
                    plugin_id: plugin_id.clone(),
                    instance_id,
                    auto_restart,
                    exit_reason,
                })
                .await
                .is_err()
            {
                debug!("Plugin {} crash notification channel closed", plugin_id);
            }
        })
    }

    /// 优雅关闭：先发送 `plugin/shutdown` RPC（1.5s 上限）→ 关闭 stdin（触发 SDK 进程 EOF 退出）→
    /// 等待进程退出（watchdog 完成即进程退出）→ 超时则优先通过持有句柄/Job 强杀并等待回收 →
    /// 最后终止进程树以清理可能存活的孙进程。
    pub async fn shutdown(&self, timeout: Duration) {
        let plugin_id = &self.plugin_id;
        let start = Instant::now();
        info!("Shutting down plugin {}", plugin_id);

        // Step 1: 先标记 Stopped，让 watchdog 检测到后不触发重启。
        // 必须早于任何终止动作，消除进程退出到状态更新之间的 TOCTOU 窗口。
        *self.state.write() = ProcessState::Stopped;

        // Step 2: 在关闭 stdin EOF 前先发 plugin/shutdown RPC（最长等待 1.5s 且不超过总预算）。
        let rpc_timeout = timeout.min(Duration::from_millis(1500));
        self.client.shutdown_plugin_once(rpc_timeout).await;

        // Step 3: 关闭 stdin → SDK 读任务 EOF → 进程自行退出；同时取消慢速在途 host/* 调用。
        self.dispatch_cancel.cancel();
        self.client.close_transport();

        // Step 4: 等待进程退出（watchdog 独占 Child 并 wait，完成即退出），
        // 超时则强杀并再等待 watchdog 完成以释放 Windows .exe 锁。
        let remaining = timeout.saturating_sub(start.elapsed());
        let watchdog = self.watchdog_handle.lock().take();
        if let Some(mut watchdog) = watchdog {
            if tokio::time::timeout(remaining, &mut watchdog)
                .await
                .is_err()
            {
                warn!(
                    "Plugin {} did not exit within {:?} on stdin EOF; forcing kill",
                    plugin_id, timeout
                );
                self.force_kill().await;
                let _ = tokio::time::timeout(Duration::from_secs(2), watchdog).await;
            }
        } else {
            self.force_kill().await;
        }

        // Step 5: 收口中止 read_loop/write_loop 与入站分发器（防止孙进程继承 stdout 导致任务泄漏），
        // 并终止进程树清理孤儿孙进程（Unix 已回收 PID 已在 watchdog 中 disarm，不会误杀复用 PID）。
        self.dispatch_cancel.cancel();
        self.client.close_and_abort();
        self.terminate_job();

        info!("Plugin {} shut down", plugin_id);
    }

    /// 优先通过持有句柄与 Job Object 强杀进程及进程树；若未能绑定进程树控制句柄且子进程尚未回收，
    /// 走阻塞线程池 `force_kill_process`（Windows `taskkill /F /T /PID`）回收整棵进程树，
    /// 再使用持有进程句柄确保直接子进程退出。
    pub(crate) async fn force_kill(&self) {
        if self.reaped.load(Ordering::Acquire) {
            return;
        }
        let tree_killed = self.job.as_deref().is_some_and(ProcessJob::terminate);
        if !tree_killed
            && !self.reaped.load(Ordering::Acquire)
            && let Some(pid) = self.pid
        {
            force_kill_process(pid).await;
        }
        if let Some(mut child) = self.child_handle.lock().take() {
            let _ = child.start_kill();
        }
        #[cfg(windows)]
        if let Some(ref handle) = self.os_process_handle {
            let _ = terminate_os_handle(handle);
        }
    }

    /// 终止本进程关联的 OS 进程树控制句柄（用于崩溃或卸载清理派生孙进程）。
    pub(crate) fn terminate_job(&self) {
        if let Some(ref job) = self.job {
            let _ = job.terminate();
        }
    }
}

/// 收到 `host/plugin.policy_changed` 通知时由宿主上层按源客户端代际异步刷新策略缓存的回调。
pub(crate) type PolicyChangedCallback = Arc<dyn Fn(&Arc<JsonRpcClient>) + Send + Sync>;

/// 单插件 `host/*` 反向调用的最大并发数。
pub const MAX_CONCURRENT_HOST_CALLS: usize = 16;

/// 启动宿主侧入站 `host/*` 并发请求分发任务与通知消费任务（受每插件信号量 16 限制）。
///
/// 参数：`client` - 双向 JSON-RPC 客户端；`host_call_handler` - `host/*` 处理器；
///       `incoming_request_rx` - 入站请求接收端；`incoming_notification_rx` - 入站通知接收端。
/// 返回：请求分发任务与通知消费任务句柄元组。
pub fn spawn_incoming_dispatchers(
    client: Arc<JsonRpcClient>,
    host_call_handler: Arc<dyn HostCallHandler>,
    incoming_request_rx: mpsc::Receiver<IncomingRequest>,
    incoming_notification_rx: mpsc::Receiver<(String, Option<Box<RawValue>>)>,
) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
    spawn_incoming_dispatchers_with_policy(
        client,
        host_call_handler,
        incoming_request_rx,
        incoming_notification_rx,
        None,
        CancellationToken::new(),
    )
}

/// 启动入站请求/通知分发任务，支持按 `cancel_token` 在卸载/崩溃时及时中止慢速 `handle_host_call` 任务，
/// 并在收到 `host/plugin.policy_changed` 时触发策略刷新回调。
pub(crate) fn spawn_incoming_dispatchers_with_policy(
    client: Arc<JsonRpcClient>,
    host_call_handler: Arc<dyn HostCallHandler>,
    mut incoming_request_rx: mpsc::Receiver<IncomingRequest>,
    mut incoming_notification_rx: mpsc::Receiver<(String, Option<Box<RawValue>>)>,
    on_policy_changed: Option<PolicyChangedCallback>,
    cancel_token: CancellationToken,
) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_HOST_CALLS));
    let req_handler = host_call_handler.clone();
    let req_client = client.clone();
    let cancel_req = cancel_token.clone();
    let req_handle = tokio::spawn(async move {
        loop {
            let incoming = tokio::select! {
                biased;
                _ = cancel_req.cancelled() => break,
                maybe = incoming_request_rx.recv() => match maybe {
                    Some(req) => req,
                    None => break,
                },
            };
            let permit = tokio::select! {
                biased;
                _ = cancel_req.cancelled() => break,
                res = sem.clone().acquire_owned() => match res {
                    Ok(p) => p,
                    Err(_) => break,
                },
            };
            let hc = req_handler.clone();
            let cl = req_client.clone();
            let cancel_task = cancel_req.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if cancel_task.is_cancelled() {
                    return;
                }
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(
                        "处理插件请求: method={} params={}",
                        incoming.method,
                        hare_plugin_protocol::codec::summarize_raw(incoming.params.as_deref())
                    );
                }
                let result = tokio::select! {
                    biased;
                    _ = cancel_task.cancelled() => {
                        debug!(
                            method = %incoming.method,
                            id = %incoming.id,
                            "插件已退出或卸载，立即中止在途 host/* 调用"
                        );
                        return;
                    }
                    res = hc.handle_host_call(&incoming.method, incoming.params) => res,
                };
                match result {
                    Ok(val) => {
                        if let Err(e) = cl.respond_ok(incoming.id, val).await {
                            error!("Failed to send response for {}: {}", incoming.method, e);
                        }
                    }
                    Err(err) => {
                        if let Err(e) = cl.respond_err(incoming.id, err).await {
                            error!(
                                "Failed to send error response for {}: {}",
                                incoming.method, e
                            );
                        }
                    }
                }
            });
        }
    });
    let cancel_notif = cancel_token;
    let notif_handle = tokio::spawn(async move {
        use hare_plugin_protocol::methods::{host as host_methods, notify as notify_methods};
        loop {
            let (method, params) = tokio::select! {
                biased;
                _ = cancel_notif.cancelled() => break,
                maybe = incoming_notification_rx.recv() => match maybe {
                    Some(item) => item,
                    None => break,
                },
            };
            if method != host_methods::LOG && method != notify_methods::POLICY_CHANGED {
                warn!(
                    method = %method,
                    "忽略非通知协议方法（禁止以 JSON-RPC Notification 调用 request-response 方法）"
                );
                continue;
            }
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!(
                    "收到插件通知: method={} params={}",
                    method,
                    hare_plugin_protocol::codec::summarize_raw(params.as_deref())
                );
            }
            if method == notify_methods::POLICY_CHANGED
                && let Some(ref cb) = on_policy_changed
            {
                cb(&client);
                continue;
            }
            host_call_handler
                .handle_host_notification(&method, params)
                .await;
        }
    });
    (req_handle, notif_handle)
}

/// 可靠推送队列容量（专用于模型流式分片等不可静默丢失的事件）。
const RELIABLE_EVENT_QUEUE_CAPACITY: usize = 256;
/// 可靠推送单次入队等待超时（消费端卡死满队超过此时长即中止流并释放宿主并发许可）。
const DEFAULT_RELIABLE_EVENT_TIMEOUT: Duration = Duration::from_secs(30);

/// 基于 JSON-RPC 客户端的宿主事件推送实现。
/// 仅本文件内使用：每次 spawn 为一个子进程构造，注入给 HostCallHandler。
///
/// `notify` 只做非阻塞投递：宿主回调可能运行在无 tokio 运行时的线程上
/// （如 global-hotkey 的 Win32 窗口过程）；`notify_reliable` 走独立有界背压队列，
/// 保障模型流式分片有序不丢并在消费端停滞超时时返回错误。
struct ClientEventSink {
    /// 有损通知队列（热键/焦点/定时器等）；接收端由转发任务持有。
    /// 容量有界：插件进程不读 stdin 时通过 try_send 丢事件，避免反压宿主回调线程。
    tx: mpsc::Sender<(String, Option<Box<RawValue>>)>,
    /// 独立可靠推送队列（模型流式分片专用）；与有损队列物理隔离，按 FIFO 顺序写出。
    reliable_tx: mpsc::Sender<(String, Option<Box<RawValue>>)>,
    /// 单次可靠推送入队背压超时上限（默认 30 秒）。
    reliable_timeout: Duration,
}

#[async_trait::async_trait]
impl PluginEventSink for ClientEventSink {
    fn notify(&self, method: &str, params: Option<Box<RawValue>>) {
        // 队列满（插件进程读得太慢）或通道关闭（进程已退出）时丢弃：
        // 事件推送是尽力而为，不得反压宿主回调线程。
        if self.tx.try_send((method.to_string(), params)).is_err() {
            tracing::debug!("插件事件队列已满或已关闭，丢弃事件: {}", method);
        }
    }

    async fn notify_reliable(
        &self,
        method: &str,
        params: Option<Box<RawValue>>,
    ) -> Result<(), String> {
        match tokio::time::timeout(
            self.reliable_timeout,
            self.reliable_tx.send((method.to_string(), params)),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(format!("plugin reliable event channel closed ({method})")),
            Err(_) => Err(format!(
                "plugin reliable event sink timed out after {:?} ({method})",
                self.reliable_timeout
            )),
        }
    }
}

/// 启动事件转发任务：同时维护有损通知队列与独立可靠流式推送队列，依次编码成帧写往插件进程 stdin。
/// 参数：client - 出站 JSON-RPC 客户端（宿主 → 插件方向）。
/// 返回：注入给 HostCallHandler 的事件推送通道。
///
/// 投递与写出分离：宿主回调线程无运行时上下文，`notify` 只做非阻塞投递，写出固定在带运行时的任务里；
/// 可靠队列由独立转发任务顺序消费，传输断开后立即退出以关闭通道并唤醒阻塞中的 `notify_reliable`。
fn spawn_event_forwarder(client: Arc<JsonRpcClient>) -> Arc<dyn PluginEventSink> {
    let (event_tx, mut event_rx) = mpsc::channel::<(String, Option<Box<RawValue>>)>(64);
    let lossy_client = client.clone();
    tokio::spawn(async move {
        while let Some((method, params)) = event_rx.recv().await {
            let res = match params {
                Some(raw) => lossy_client.notify(&method, raw).await,
                None => lossy_client.notify(&method, ()).await,
            };
            if let Err(e) = res {
                warn!("推送插件事件失败 ({}): {}", method, e);
            }
        }
    });

    let (reliable_tx, mut reliable_rx) =
        mpsc::channel::<(String, Option<Box<RawValue>>)>(RELIABLE_EVENT_QUEUE_CAPACITY);
    tokio::spawn(async move {
        while let Some((method, params)) = reliable_rx.recv().await {
            let res = match params {
                Some(raw) => client.notify_reliable(&method, raw).await,
                None => client.notify_reliable(&method, ()).await,
            };
            if let Err(e) = res {
                if matches!(e, hare_plugin_protocol::ProtocolError::TransportClosed)
                    || client.is_closed()
                {
                    warn!("可靠推送通道已关闭 ({}), 退出可靠转发任务: {}", method, e);
                    break;
                }
                warn!("可靠推送插件事件编码失败 ({}): {}", method, e);
            }
        }
    });

    Arc::new(ClientEventSink {
        tx: event_tx,
        reliable_tx,
        reliable_timeout: DEFAULT_RELIABLE_EVENT_TIMEOUT,
    })
}

/// 复制子进程 Windows 内核句柄，供无 PID 复用风险的直接终止使用。
#[cfg(windows)]
fn duplicate_process_handle(
    child: &tokio::process::Child,
) -> Option<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let raw = child.raw_handle()? as HANDLE;
    let mut dup: HANDLE = std::ptr::null_mut();
    // SAFETY: 在当前进程内复制子进程句柄，bInheritHandle=0 避免再被孙进程继承。
    let ok = unsafe {
        let current = GetCurrentProcess();
        DuplicateHandle(current, raw, current, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS)
    };
    if ok == 0 || dup.is_null() {
        return None;
    }
    // SAFETY: dup 是 DuplicateHandle 刚创建的唯一有效句柄。
    Some(unsafe { OwnedHandle::from_raw_handle(dup as RawHandle) })
}

/// 通过持有进程句柄直接终止进程（若已退出返回 `true`）。
#[cfg(windows)]
fn terminate_os_handle(handle: &std::os::windows::io::OwnedHandle) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

    let raw = handle.as_raw_handle() as HANDLE;
    // SAFETY: raw 为有效进程句柄；先非阻塞探测退出状态，未退出再调用 TerminateProcess。
    unsafe {
        if WaitForSingleObject(raw, 0) == WAIT_OBJECT_0 {
            return true;
        }
        if TerminateProcess(raw, 1) != 0 {
            return true;
        }
        WaitForSingleObject(raw, 0) == WAIT_OBJECT_0
    }
}

/// `PluginProcess::spawn` 在握手超时/失败/版本不兼容/取消时的统一回滚清理。
async fn cleanup_failed_spawn(
    host_call_handler: &Arc<dyn HostCallHandler>,
    client: &Arc<JsonRpcClient>,
    dispatch_cancel: &CancellationToken,
    child_handle: &Arc<parking_lot::Mutex<Option<tokio::process::Child>>>,
    job: Option<&ProcessJob>,
    #[cfg(windows)] os_process_handle: Option<&std::os::windows::io::OwnedHandle>,
    pid: Option<u32>,
) {
    dispatch_cancel.cancel();
    host_call_handler.detach_event_sink().await;
    client.close_and_abort();

    // 在 wait() 回收子进程前先终止整棵进程树（Unix 上避免回收后 PID 复用 TOCTOU）。
    let tree_killed = job.is_some_and(ProcessJob::terminate);
    if !tree_killed && let Some(pid) = pid {
        force_kill_process(pid).await;
    }

    let taken_child = child_handle.lock().take();
    if let Some(mut child) = taken_child {
        let _ = child.start_kill();
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(1), child.wait()).await
            && let (Some(job), Some(pid)) = (job, pid)
        {
            job.disarm_reaped(pid);
        }
    }
    #[cfg(windows)]
    if let Some(handle) = os_process_handle {
        let _ = terminate_os_handle(handle);
    }
}

/// 强制终止指定 PID 的进程树（在 `spawn_blocking` 阻塞线程池执行，绝不阻塞异步 worker）。
/// Windows 下附带 `CREATE_NO_WINDOW` 避免闪出控制台窗口；Unix 仅向尚未回收的独立进程组 `-pgid` 发送 `SIGKILL`。
pub(crate) async fn force_kill_process(pid: u32) {
    let _ = tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
        #[cfg(unix)]
        {
            if let Ok(raw_pid) = libc::pid_t::try_from(pid)
                && raw_pid > 0
            {
                // SAFETY: 仅在子进程未回收时调用；向独立进程组 (-pgid) 发送 SIGKILL 回收整棵进程树。
                unsafe {
                    let _ = libc::kill(-raw_pid, libc::SIGKILL);
                }
            }
        }
        #[cfg(not(any(target_os = "windows", unix)))]
        {
            let _ = pid;
        }
    })
    .await;
}

/// 插件 stderr 单日志文件轮转上限（10 MiB）。
const MAX_LOG_SIZE: u64 = 10 * 1024 * 1024;
/// 插件 stderr 缓冲区空闲合并刷盘延迟（200ms 无新输出时刷盘，兼顾批量吞吐与实时可见性）。
const STDERR_FLUSH_IDLE_TIMEOUT: Duration = Duration::from_millis(200);

/// 插件 stderr 持久化原字节日志写入器。
///
/// 职责：持久持有 `BufWriter<tokio::fs::File>` 写入原始字节流，消除每块 open/stat/close 开销
/// 与多字节 UTF-8 跨块截断乱码；累计写入达到 `max_bytes` 时关闭句柄并轮转至 `.log.1`，
/// Windows 上重命名遭遇锁冲突时降级为原地截断。
///
/// 仅限本文件 (`process.rs`) 内使用。
struct StderrLogWriter {
    /// 目标日志文件路径（`<log_dir>/<plugin_id>.log`）。
    log_path: PathBuf,
    /// 单文件轮转阈值（字节）。
    max_bytes: u64,
    /// 持久打开的带缓冲文件写入句柄（按需延迟打开，轮转前先刷新释放）。
    writer: Option<tokio::io::BufWriter<tokio::fs::File>>,
    /// 当前日志文件累计字节数。
    written_bytes: u64,
    /// 缓冲区中是否存在尚未显式刷盘的字节。
    dirty: bool,
}

impl StderrLogWriter {
    /// 构造指定路径与轮转上限的 stderr 日志写入器（延迟打开文件）。
    ///
    /// 参数：`log_path` - 日志文件路径；`max_bytes` - 单文件轮转阈值（至少为 1 字节）。
    fn new(log_path: PathBuf, max_bytes: u64) -> Self {
        Self {
            log_path,
            max_bytes: max_bytes.max(1),
            writer: None,
            written_bytes: 0,
            dirty: false,
        }
    }

    /// 返回当前缓冲中是否存在待刷盘字节。
    fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// 以追加模式打开目标日志文件并初始化累计字节数。
    async fn open_append(&mut self) -> std::io::Result<()> {
        if let Some(parent) = self.log_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)
            .await?;
        let existing_len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
        self.written_bytes = existing_len;
        self.writer = Some(tokio::io::BufWriter::new(file));
        Ok(())
    }

    /// 轮转日志文件：先刷新并关闭当前句柄，再尝试重命名为 `.log.1`；
    /// 若重命名失败（如 Windows 文件被其他句柄锁定），降级为原地截断重开。
    async fn rotate(&mut self) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;

        if let Some(mut writer) = self.writer.take() {
            let _ = writer.flush().await;
            drop(writer);
        }

        let rotated = self.log_path.with_extension("log.1");
        let _ = tokio::fs::remove_file(&rotated).await;

        let file = match tokio::fs::rename(&self.log_path, &rotated).await {
            Ok(()) => {
                tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.log_path)
                    .await?
            }
            Err(rename_err) => {
                debug!(
                    path = %self.log_path.display(),
                    error = %rename_err,
                    "插件 stderr 日志重命名轮转失败（可能存在 Windows 锁冲突），降级为原地截断"
                );
                tokio::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&self.log_path)
                    .await?
            }
        };

        self.written_bytes = 0;
        self.dirty = false;
        self.writer = Some(tokio::io::BufWriter::new(file));
        Ok(())
    }

    /// 写入一块原始 stderr 字节到缓冲（由调用方在空闲/轮转/EOF 时合并刷盘），累计达到上限时执行轮转。
    async fn write_chunk(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;

        if bytes.is_empty() {
            return Ok(());
        }
        if self.writer.is_none() {
            self.open_append().await?;
        }
        if self.written_bytes >= self.max_bytes {
            self.rotate().await?;
        }

        if let Some(ref mut writer) = self.writer {
            writer.write_all(bytes).await?;
            self.written_bytes = self.written_bytes.saturating_add(bytes.len() as u64);
            self.dirty = true;
        }

        if self.written_bytes >= self.max_bytes {
            self.rotate().await?;
        }
        Ok(())
    }

    /// 刷新缓冲中的残留字节并清除脏标记。
    async fn flush(&mut self) {
        use tokio::io::AsyncWriteExt;
        if let Some(ref mut writer) = self.writer {
            let _ = writer.flush().await;
        }
        self.dirty = false;
    }
}

/// 持续从插件 stderr 读取原始字节并写入持久化日志（读到 EOF 或读错时退出）。
///
/// 突发连续输出时由 `BufWriter` 批量合批写入，无新输出超过 `STDERR_FLUSH_IDLE_TIMEOUT`
/// 或流结束时统一刷盘，避免每小块触发一次 `spawn_blocking` flush。
/// 参数：`reader` - 子进程 stderr 异步读取端；`log_path` - 目标日志路径；
///       `max_bytes` - 轮转字节上限；`plugin_id` - 插件 ID（仅用于调试日志）。
async fn pump_stderr_to_log<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    log_path: PathBuf,
    max_bytes: u64,
    plugin_id: &str,
) {
    let mut writer = StderrLogWriter::new(log_path, max_bytes);
    let mut buf = [0u8; 4096];
    loop {
        let read_res = if writer.is_dirty() {
            match tokio::time::timeout(
                STDERR_FLUSH_IDLE_TIMEOUT,
                tokio::io::AsyncReadExt::read(&mut reader, &mut buf),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => {
                    writer.flush().await;
                    continue;
                }
            }
        } else {
            tokio::io::AsyncReadExt::read(&mut reader, &mut buf).await
        };
        match read_res {
            Ok(0) => break,
            Ok(n) => {
                if let Err(e) = writer.write_chunk(&buf[..n]).await {
                    debug!("stderr log write error for {}: {}", plugin_id, e);
                }
            }
            Err(e) => {
                debug!("stderr read error for {}: {}", plugin_id, e);
                break;
            }
        }
    }
    writer.flush().await;
}

#[cfg(test)]
mod tests {
    use super::{IncomingRequest, JsonRpcClient, spawn_event_forwarder};
    use hare_plugin_protocol::jsonrpc::Message;
    use serde_json::json;
    use tokio::io::{BufReader, duplex};
    use tokio::sync::mpsc;

    /// 宿主事件推送在无 tokio 运行时线程上调用不得 panic（覆盖 Win32 窗口过程回调）。
    #[tokio::test]
    async fn event_sink_notify_is_callable_without_runtime() {
        use crate::transport::codec::read_frame;
        use hare_plugin_protocol::{RawValue, parse_raw, to_raw};

        let (client_out, plugin_in) = duplex(64 * 1024);
        // 保持可读端存活而不发送 EOF，避免 read_loop 立即退出并联动中止 write_loop。
        let (_plugin_out, client_in) = duplex(64);
        let (request_tx, _request_rx) = mpsc::channel::<IncomingRequest>(4);
        let (notification_tx, _notification_rx) =
            mpsc::channel::<(String, Option<Box<RawValue>>)>(4);
        let client = JsonRpcClient::new(
            BufReader::new(client_in),
            client_out,
            request_tx,
            notification_tx,
        );
        // 保持 client 存活至读取完帧，避免 JsonRpcClient::Drop 提前中止后台读/写循环。
        let sink = spawn_event_forwarder(client.clone());

        std::thread::spawn(move || {
            let raw = to_raw(&json!({ "id": 7 })).unwrap();
            sink.notify("plugin/timer.fired", Some(raw));
        })
        .join()
        .expect("无 tokio 运行时线程上的 notify 不得 panic");

        let mut reader = BufReader::new(plugin_in);
        let body = read_frame(&mut reader).await.expect("事件应被写成帧");
        match serde_json::from_slice::<Message>(&body).expect("帧体是 JSON-RPC 消息") {
            Message::Notification(n) => {
                assert_eq!(n.method, "plugin/timer.fired");
                let val: serde_json::Value = parse_raw(n.params.as_deref()).unwrap();
                assert_eq!(val["id"], 7);
            }
            other => panic!("期望通知，得到 {other:?}"),
        }
    }

    #[tokio::test]
    async fn spawn_incoming_dispatchers_forwards_host_log_notification() {
        use crate::host_dispatch::HostCallHandler;
        use hare_plugin_protocol::jsonrpc::Notification;
        use hare_plugin_protocol::methods::host as host_methods;
        use hare_plugin_protocol::{RawValue, parse_raw};
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;

        struct RecordingNotifHandler {
            seen: Arc<parking_lot::Mutex<Vec<(String, String)>>>,
            notified: Arc<tokio::sync::Notify>,
        }

        #[async_trait::async_trait]
        impl HostCallHandler for RecordingNotifHandler {
            async fn handle_host_call(
                &self,
                method: &str,
                params: Option<Box<RawValue>>,
            ) -> Result<Option<Box<RawValue>>, hare_plugin_protocol::JsonRpcError> {
                let v: serde_json::Value = parse_raw(params.as_deref()).unwrap_or_default();
                self.seen.lock().push((
                    method.to_string(),
                    v["message"].as_str().unwrap_or("").into(),
                ));
                self.notified.notify_waiters();
                Ok(None)
            }
        }

        let (p2h_w, p2h_r) = duplex(4096);
        let (h2p_w, _h2p_r) = duplex(4096);
        let (req_tx, req_rx) = mpsc::channel::<IncomingRequest>(8);
        let (notif_tx, notif_rx) = mpsc::channel::<(String, Option<Box<RawValue>>)>(8);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notified = Arc::new(tokio::sync::Notify::new());
        let handler: Arc<dyn HostCallHandler> = Arc::new(RecordingNotifHandler {
            seen: Arc::clone(&seen),
            notified: Arc::clone(&notified),
        });

        let (req_handle, notif_handle) =
            super::spawn_incoming_dispatchers(client.clone(), handler, req_rx, notif_rx);

        // 先发送伪装成 Notification 的 request-response 方法（host/model.chat），必须被忽略而不触发 handle_host_call；
        // 随后发送合法的 host/log Notification，仍须正常送达。
        let disallowed_payload = serde_json::to_vec(&Message::Notification(
            Notification::with_params(
                host_methods::MODEL_CHAT,
                &json!({ "modelId": "x", "messages": [] }),
            )
            .unwrap(),
        ))
        .unwrap();
        let allowed_payload = serde_json::to_vec(&Message::Notification(
            Notification::with_params(
                host_methods::LOG,
                &json!({ "level": "info", "message": "notif-hello" }),
            )
            .unwrap(),
        ))
        .unwrap();
        let mut batch = hare_plugin_protocol::codec::encode_frame(&disallowed_payload);
        batch.extend_from_slice(&hare_plugin_protocol::codec::encode_frame(&allowed_payload));
        let mut p2h_w = p2h_w;
        let notif_wait = notified.notified();
        p2h_w.write_all(&batch).await.unwrap();
        p2h_w.flush().await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), notif_wait)
            .await
            .expect("host/log Notification 应被转发至 HostCallHandler");
        assert_eq!(
            seen.lock().as_slice(),
            &[(host_methods::LOG.to_string(), "notif-hello".to_string())]
        );

        drop(p2h_w);
        client.close_transport();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), req_handle).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), notif_handle).await;
    }

    #[tokio::test]
    async fn policy_changed_notification_refreshes_remote_component_interaction_policy() {
        use crate::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
        use crate::host_dispatch::HostCallHandler;
        use hare_plugin_api::config::ComponentType;
        use hare_plugin_api::{PanelInteraction, Plugin, PluginKind, PluginMetadata, PluginMode};
        use hare_plugin_protocol::jsonrpc::{Notification, Response};
        use hare_plugin_protocol::methods::{notify as notify_methods, plugin as plugin_methods};
        use hare_plugin_protocol::{InteractionPolicyParams, RawValue, parse_raw, to_raw};
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;

        struct NoopHandler;
        #[async_trait::async_trait]
        impl HostCallHandler for NoopHandler {
            async fn handle_host_call(
                &self,
                _method: &str,
                _params: Option<Box<RawValue>>,
            ) -> Result<Option<Box<RawValue>>, hare_plugin_protocol::JsonRpcError> {
                unreachable!()
            }
        }

        let (p2h_w, p2h_r) = duplex(8192);
        let (h2p_w, h2p_r) = duplex(8192);
        let (req_tx, req_rx) = mpsc::channel::<IncomingRequest>(8);
        let (notif_tx, notif_rx) = mpsc::channel::<(String, Option<Box<RawValue>>)>(8);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        let metadata = Arc::new(PluginMetadata {
            id: "com.example.policy".into(),
            name: "Policy".into(),
            version: "0.1.0".into(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: Vec::new(),
            trigger_description: None,
            supported_os: vec!["windows".into()],
            priority: 100,
            kind: PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: PluginMode::Panel,
            match_rules: Vec::new(),
        });
        let comp = Arc::new(RemoteComponent::new(
            "com.example.policy".into(),
            "Policy".into(),
            String::new(),
            ComponentType::Plugin,
            100,
            client.clone(),
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::Plugin {
                metadata,
                interaction_policy: parking_lot::RwLock::new(PanelInteraction::default()),
            },
        ));

        let refreshed = Arc::new(tokio::sync::Notify::new());
        let comp_hook = Arc::clone(&comp);
        let refreshed_hook = Arc::clone(&refreshed);
        let policy_hook: super::PolicyChangedCallback = Arc::new(move |source_client| {
            if comp_hook.same_client(source_client) {
                let comp_task = Arc::clone(&comp_hook);
                let notify = Arc::clone(&refreshed_hook);
                tokio::spawn(async move {
                    comp_task.refresh_interaction_policy().await;
                    notify.notify_waiters();
                });
            }
        });

        let handler: Arc<dyn HostCallHandler> = Arc::new(NoopHandler);
        let (req_handle, notif_handle) = super::spawn_incoming_dispatchers_with_policy(
            client.clone(),
            handler,
            req_rx,
            notif_rx,
            Some(policy_hook),
            tokio_util::sync::CancellationToken::new(),
        );

        let mut p2h_w = p2h_w;
        // 先由插件端发送 host/plugin.policy_changed 单向通知，再由服务端响应宿主下发的 plugin/interaction_policy 请求
        let notif_payload = serde_json::to_vec(&Message::Notification(Notification::new(
            notify_methods::POLICY_CHANGED,
            to_raw(&serde_json::Value::Null).ok(),
        )))
        .unwrap();
        let notif_frame = hare_plugin_protocol::codec::encode_frame(&notif_payload);
        let refreshed_wait = refreshed.notified();
        let server = tokio::spawn(async move {
            use crate::transport::codec::{read_frame, write_frame};
            p2h_w.write_all(&notif_frame).await.unwrap();
            p2h_w.flush().await.unwrap();

            let mut plugin_rx = BufReader::new(h2p_r);
            let frame = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                read_frame(&mut plugin_rx),
            )
            .await
            .unwrap()
            .unwrap();
            let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                Message::Request(r) => r,
                other => panic!("expected INTERACTION_POLICY Request, got {other:?}"),
            };
            assert_eq!(req.method, plugin_methods::INTERACTION_POLICY);
            let p: InteractionPolicyParams = parse_raw(req.params.as_deref()).unwrap();
            assert_eq!(p.component_id, "com.example.policy");

            let new_policy = PanelInteraction {
                query_debounce_ms: 420,
                ..PanelInteraction::default()
            };
            let resp_bytes =
                serde_json::to_vec(&Response::with_result(req.id, &new_policy).unwrap()).unwrap();
            write_frame(&mut p2h_w, &resp_bytes).await.unwrap();
            p2h_w.flush().await.unwrap();
            p2h_w
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), refreshed_wait)
            .await
            .expect("POLICY_CHANGED 通知应触发 refresh_interaction_policy");
        assert_eq!(comp.interaction_policy().query_debounce_ms, 420);

        let p2h_w = server.await.unwrap();
        drop(p2h_w);
        client.close_transport();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), req_handle).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), notif_handle).await;
    }

    /// 验证持久化原字节 stderr 写入：跨块拆分的多字节 UTF-8 字符零乱码，达到上限后正确轮转到 `.log.1`。
    #[tokio::test]
    async fn stderr_log_writer_preserves_split_utf8_and_rotates_at_cap() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("com.example.stderr.log");
        let rotated_path = log_path.with_extension("log.1");

        // 1. 多字节 UTF-8 字符按单字节分块写入，不应出现 U+FFFD 乱码
        let (mut tx, rx) = duplex(64);
        let log_clone = log_path.clone();
        let pump = tokio::spawn(async move {
            super::pump_stderr_to_log(rx, log_clone, 64, "com.example.stderr").await;
        });

        let sample = "中文日志测试\n";
        for byte in sample.as_bytes() {
            tx.write_all(&[*byte]).await.unwrap();
            tx.flush().await.unwrap();
            tokio::task::yield_now().await;
        }
        drop(tx);
        pump.await.unwrap();

        let content = std::fs::read_to_string(&log_path).expect("日志应为合法 UTF-8");
        assert_eq!(content, sample);
        assert!(!content.contains('\u{FFFD}'));
        assert!(!rotated_path.exists());

        // 2. 继续写入超过 64 字节阈值，触发轮转至 .log.1，后续写入进入新 .log
        let mut writer = super::StderrLogWriter::new(log_path.clone(), 64);
        writer.write_chunk(&[b'a'; 60]).await.unwrap();
        assert!(rotated_path.exists(), "达到上限后应轮转生成 .log.1");
        let rotated_content = std::fs::read_to_string(&rotated_path).unwrap();
        assert!(rotated_content.starts_with(sample));
        assert_eq!(rotated_content.len(), sample.len() + 60);

        writer.write_chunk(b"fresh-line\n").await.unwrap();
        writer.flush().await;
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "fresh-line\n");
    }

    /// 验证 `pump_stderr_to_log` 在管道未关闭时经空闲合并窗口自动刷盘，确保实时日志可见。
    #[tokio::test]
    async fn pump_stderr_flushes_buffered_output_after_idle_window_without_eof() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("com.example.idle-flush.log");
        let (mut tx, rx) = duplex(256);
        let log_clone = log_path.clone();
        let pump = tokio::spawn(async move {
            super::pump_stderr_to_log(rx, log_clone, 4096, "com.example.idle-flush").await;
        });

        tx.write_all(b"line-1\n").await.unwrap();
        tx.write_all(b"line-2\n").await.unwrap();
        tx.flush().await.unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if std::fs::read_to_string(&log_path).ok().as_deref() == Some("line-1\nline-2\n") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "空闲刷盘窗口后日志应已落盘，当前内容={:?}",
                std::fs::read_to_string(&log_path).ok()
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        drop(tx);
        pump.await.unwrap();
    }

    /// Windows 锁冲突降级测试：当其他句柄未允许 DELETE 共享导致 rename 失败时，降级原地截断并继续写入。
    #[cfg(windows)]
    #[tokio::test]
    async fn stderr_log_writer_falls_back_to_truncate_when_rename_is_locked() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("com.example.locked.log");
        std::fs::write(&log_path, "seed").unwrap();

        // FILE_SHARE_READ (1) | FILE_SHARE_WRITE (2) = 3，故意不含 FILE_SHARE_DELETE (4) 使 rename 冲突
        let _lock_holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&log_path)
            .unwrap();

        let mut writer = super::StderrLogWriter::new(log_path.clone(), 16);
        writer.write_chunk(b"0123456789abcdef").await.unwrap();
        // 触发轮转：rename 失败后应降级原地截断至 0 字节，不产生 .log.1
        assert!(!log_path.with_extension("log.1").exists());
        assert_eq!(std::fs::metadata(&log_path).unwrap().len(), 0);

        writer.write_chunk(b"after-truncate").await.unwrap();
        writer.flush().await;
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            "after-truncate"
        );
    }

    /// 可靠推送通道在消费端卡死满队时必须在超时后返回 Err，同时不得阻塞或影响有损 `notify()`。
    #[tokio::test]
    async fn reliable_event_sink_returns_timeout_when_consumer_stalls_without_affecting_lossy_notify()
     {
        use crate::host_dispatch::PluginEventSink;
        use hare_plugin_protocol::to_raw;
        use std::time::Duration;

        let (lossy_tx, mut lossy_rx) = mpsc::channel(4);
        let (reliable_tx, _stalled_reliable_rx) = mpsc::channel(1);
        let sink = super::ClientEventSink {
            tx: lossy_tx,
            reliable_tx,
            reliable_timeout: Duration::from_millis(40),
        };

        // 首条可靠事件占满容量 1 的队列
        let p1 = to_raw(&json!({ "streamId": "s1" })).unwrap();
        sink.notify_reliable("plugin/model.stream_chunk", Some(p1))
            .await
            .expect("队列有空位时首条可靠推送应成功");

        // 第二条可靠事件因消费端卡死应在短超时后返回 Err，不能无限挂起
        let p2 = to_raw(&json!({ "streamId": "s1" })).unwrap();
        let err = tokio::time::timeout(
            Duration::from_millis(300),
            sink.notify_reliable("plugin/model.stream_chunk", Some(p2)),
        )
        .await
        .expect("notify_reliable 应在配置的超时内返回而非永久阻塞")
        .expect_err("满队且无消费时应返回超时错误");
        assert!(
            err.contains("timed out"),
            "错误消息应包含超时原因，实际: {err}"
        );

        // 同时有损 notify() 仍立即可投递，不受可靠队列卡死影响
        let p3 = to_raw(&json!({ "id": 99 })).unwrap();
        sink.notify("plugin/timer.fired", Some(p3));
        let (method, _) = lossy_rx.recv().await.expect("有损通知通道应独立可达");
        assert_eq!(method, "plugin/timer.fired");
    }

    /// 取消 `spawn_incoming_dispatchers_with_policy` 的令牌时，慢速在途 `handle_host_call` 必须立即被中止。
    #[tokio::test]
    async fn incoming_dispatcher_cancels_inflight_slow_host_call_promptly() {
        use crate::host_dispatch::HostCallHandler;
        use hare_plugin_protocol::RawValue;
        use hare_plugin_protocol::jsonrpc::RequestId;
        use std::sync::Arc;
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        struct DropNotifyGuard(Arc<Notify>);
        impl Drop for DropNotifyGuard {
            fn drop(&mut self) {
                self.0.notify_waiters();
            }
        }

        struct SlowModelHandler {
            started: Arc<Notify>,
            dropped: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl HostCallHandler for SlowModelHandler {
            async fn handle_host_call(
                &self,
                _method: &str,
                _params: Option<Box<RawValue>>,
            ) -> Result<Option<Box<RawValue>>, hare_plugin_protocol::JsonRpcError> {
                let _guard = DropNotifyGuard(Arc::clone(&self.dropped));
                self.started.notify_waiters();
                std::future::pending::<()>().await;
                unreachable!()
            }
        }

        let (_p2h_w, p2h_r) = duplex(4096);
        let (h2p_w, _h2p_r) = duplex(4096);
        let (req_tx, req_rx) = mpsc::channel::<IncomingRequest>(4);
        let (notif_tx, notif_rx) = mpsc::channel::<(String, Option<Box<RawValue>>)>(4);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx.clone(), notif_tx);

        let started = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let handler: Arc<dyn HostCallHandler> = Arc::new(SlowModelHandler {
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        });

        let cancel_token = CancellationToken::new();
        let (req_handle, notif_handle) = super::spawn_incoming_dispatchers_with_policy(
            client.clone(),
            handler,
            req_rx,
            notif_rx,
            None,
            cancel_token.clone(),
        );

        let started_wait = started.notified();
        let dropped_wait = dropped.notified();
        req_tx
            .send(IncomingRequest {
                id: RequestId::Number(1),
                method: "host/model.chat".into(),
                params: None,
            })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), started_wait)
            .await
            .expect("慢速 host/model.chat 应已进入执行");

        // 触发卸载/退出取消令牌，慢速任务必须在毫秒级被取消并释放资源
        cancel_token.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), dropped_wait)
            .await
            .expect("取消令牌置位后，在途慢速 handle_host_call 必须立即中止");
        tokio::time::timeout(std::time::Duration::from_secs(1), req_handle)
            .await
            .expect("req_handle 应迅速退出")
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), notif_handle)
            .await
            .expect("notif_handle 应迅速退出")
            .unwrap();
    }
}
