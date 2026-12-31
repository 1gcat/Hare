//! PluginManager — 插件生命周期的统一入口。
//!
//! 管理第三方插件的加载/卸载/安装/崩溃恢复（经 PluginHostManager），
//! 内置组件由 builtin_registry 收集后由调用方（kernel）注册。
//! 插件级视图数据（列表/详情/清单）：以 plugins 目录下的清单为安装事实的唯一权威，
//! 按 id 关联运行时注册（未加载时呈现错误态），不经本模块缓存。
//!
//! 注册/解注册通过 PluginRuntimeEvent 广播通道（PM → CM 解耦管道）完成，
//! ConfigManager 处理配置侧（Configurable）+ 转发 ConfigEvent 到 SessionDispatcher。

use dashmap::DashMap;
use parking_lot::RwLock;
use std::collections::HashSet;
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

use crate::core::host::Host;

use hare_plugin_api::config::Configurable;
use hare_plugin_api::host::PluginSdkConfig;
use hare_plugin_api::plugin::{
    PluginInfo, PluginKind, PluginMetadata, PluginMode, PluginRuntimeState,
};
use hare_plugin_host::host_dispatch::HostCallHandler;
use hare_plugin_host::manager::{
    BeforeRestartCallback, CrashCallback, PluginHostManager, PluginLoadError, PluginRegistration,
    RestartCallback,
};
use hare_plugin_protocol::{Manifest, PluginPermission};

use super::host_handler::{PluginHostCallHandler, SnapshotProvider};
use super::inspector::Inspector;
use super::plugin_info::InstallError;
use super::plugin_installer::{BACKUP_DIR_PREFIX, PluginInstaller, validate_plugin_id};
use super::trigger_feedback::TriggerFeedbackStore;
use crate::core::config::event::{
    PluginBundle, PluginConfigOp, PluginEventSender, PluginLoadAck, PluginOpAck, PluginRuntimeEvent,
};
use crate::core::config::{ConfigReader, RuntimeStateFlusher};
use crate::core::i18n::I18nManager;
use crate::plugin_framework::SessionDispatcher;
use crate::plugin_framework::builtin_registry;
use crate::plugin_framework::builtin_registry::{CollectedBuiltins, InventoryContext};
use crate::sdk::HostApi;
/// 校验面板形态插件的 UI 契约：声明热键的 Panel 形态插件须有 [ui].panelEntry，
/// 否则唤醒后无法渲染面板 UI。仅告警，不阻断加载。
fn check_panel_ui_contract(plugin_id: &str, metadata: &PluginMetadata, manifest: &Manifest) {
    let has_panel_entry = manifest
        .ui
        .as_ref()
        .and_then(|ui| ui.panel_entry.as_ref())
        .is_some();
    if metadata.mode == PluginMode::Panel && metadata.hotkey.is_some() && !has_panel_entry {
        warn!(
            "插件 {} 为 Panel 形态并声明了热键 {:?}，但 manifest 缺少 [ui].panelEntry，唤醒后无法渲染面板",
            plugin_id, metadata.hotkey
        );
    }
}

/// 文件系统重试退避阶梯（5 次指数退避：100 / 200 / 400 / 800 / 1500 ms）。
const FS_RETRY_BACKOFF_MS: [u64; 5] = [100, 200, 400, 800, 1500];
/// 事务化加载与崩溃重启等待 `ConfigManager`/`SessionDispatcher` 完成配置注册与 `plugin/init` 的超时上限。
const PLUGIN_TX_LOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// `PluginUnloaded` 事务回滚与卸载清理等待 `ConfigManager`/`SessionDispatcher` 回执的超时上限。
const PLUGIN_UNLOAD_ACK_TIMEOUT: Duration = Duration::from_secs(2);
/// `SyncPluginConfig` 同步持久化操作等待 `ConfigManager` 回执的超时上限。
const PLUGIN_CONFIG_SYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// 在 `runtime::spawn_blocking` 中删除插件目录；刚退出的子进程在 Windows 上会短暂持有 exe 句柄，
/// 首次失败后按 5 次指数退避（100/200/400/800/1500ms）重试，仍失败则返回错误。
/// 参数：`dir` - 待删除目录。
/// 返回：成功（含目录已不存在）返回 `Ok(())`，重试耗尽返回包含首次失败原因的 `io::Error`。
async fn remove_dir_with_retry(dir: &Path) -> std::io::Result<()> {
    let target = dir.to_path_buf();
    let first_err = match crate::runtime::spawn_blocking({
        let target = target.clone();
        move || std::fs::remove_dir_all(&target)
    })
    .await
    {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Ok(Err(e)) => e,
        Err(e) => std::io::Error::other(format!("spawn_blocking join error: {e}")),
    };

    let mut last_err = first_err;
    let first_msg = last_err.to_string();
    for &delay_ms in &FS_RETRY_BACKOFF_MS {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        match crate::runtime::spawn_blocking({
            let target = target.clone();
            move || std::fs::remove_dir_all(&target)
        })
        .await
        {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Ok(Err(e)) => last_err = e,
            Err(e) => {
                last_err = std::io::Error::other(format!("spawn_blocking join error: {e}"));
            }
        }
    }
    Err(std::io::Error::new(
        last_err.kind(),
        format!("{last_err}（首次: {first_msg}）"),
    ))
}

/// 在 `runtime::spawn_blocking` 中原子重命名插件目录（覆盖升级备份/迁入/回滚共用）。
/// Windows 子进程刚退出时句柄可能短暂未释放，首次失败后按 5 次指数退避重试。
/// 参数：`src` - 源目录；`dst` - 目标目录。
/// 返回：成功返回 `Ok(())`，重试耗尽返回包含首次失败原因的 `io::Error`。
async fn rename_dir_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let from = src.to_path_buf();
    let to = dst.to_path_buf();
    let first_err = match crate::runtime::spawn_blocking({
        let from = from.clone();
        let to = to.clone();
        move || std::fs::rename(&from, &to)
    })
    .await
    {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(e)) => e,
        Err(e) => std::io::Error::other(format!("spawn_blocking join error: {e}")),
    };

    let mut last_err = first_err;
    let first_msg = last_err.to_string();
    for &delay_ms in &FS_RETRY_BACKOFF_MS {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        match crate::runtime::spawn_blocking({
            let from = from.clone();
            let to = to.clone();
            move || std::fs::rename(&from, &to)
        })
        .await
        {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) => last_err = e,
            Err(e) => {
                last_err = std::io::Error::other(format!("spawn_blocking join error: {e}"));
            }
        }
    }
    Err(std::io::Error::new(
        last_err.kind(),
        format!("{last_err}（首次: {first_msg}）"),
    ))
}

/// 待安装插件包预检结果。
///
/// 由 `PluginManager::inspect_package` 产出，供设置页安装确认对话框与插件市场预检消费。
#[derive(Debug, Clone)]
pub struct PackageInspection {
    /// 包内解析得到的完整插件清单（含元信息、组件声明、`[permissions]` 与 `[ui]` 入口）。
    pub manifest: Manifest,
    /// 若同 ID 插件已安装，记录当前已安装的版本号；否则为 `None`。
    pub installed_version: Option<String>,
}

/// PluginManager 内部错误类型。
/// 由 GPUI 设置页或 CLI 路由映射为用户可见结果。
#[derive(Debug)]
pub enum PluginManagerError {
    /// 插件未找到
    PluginNotFound(String),
    /// 文件未找到
    FileNotFound(String),
    /// 不支持的文件格式
    UnsupportedFormat(String),
    /// 同名插件已安装
    AlreadyInstalled(String),
    /// 组件 id 与已注册组件冲突（加载被拒，插件未加载）
    ComponentIdCollision(String),
    /// 插件包缺少 `manifest.toml` 清单文件
    MissingManifest(String),
    /// 插件包缺少清单声明的 `runtime.command` 可执行文件
    MissingExecutable {
        /// 清单中声明的 `runtime.command` 原始相对路径
        command: String,
    },
    /// 插件包结构、清单、压缩包格式或安全校验失败（用户可修正的包输入错误）
    InvalidPackage(String),
    /// 常规内部错误
    Internal(String),
}

impl fmt::Display for PluginManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PluginManagerError::PluginNotFound(msg) => write!(f, "插件未找到: {}", msg),
            PluginManagerError::FileNotFound(msg) => write!(f, "文件未找到: {}", msg),
            PluginManagerError::UnsupportedFormat(msg) => write!(f, "不支持的文件格式: {}", msg),
            PluginManagerError::AlreadyInstalled(id) => write!(f, "插件已安装: {}", id),
            PluginManagerError::ComponentIdCollision(id) => {
                write!(f, "组件 id 已被其他已注册组件占用: {}", id)
            }
            PluginManagerError::MissingManifest(src) => {
                write!(f, "缺少插件清单 manifest.toml ({})", src)
            }
            PluginManagerError::MissingExecutable { command } => {
                write!(f, "插件包缺少可执行文件 '{}'", command)
            }
            PluginManagerError::InvalidPackage(msg) => write!(f, "插件包校验失败: {}", msg),
            PluginManagerError::Internal(msg) => write!(f, "插件管理器内部错误: {}", msg),
        }
    }
}

impl std::error::Error for PluginManagerError {}

/// 插件管理器：统一管理内置组件与第三方插件的生命周期与注册编排。
///
/// 所有方法使用 `&self`（内部 RwLock 实现可变性），
/// 与 SessionDispatcher / ConfigManager 的模式一致。
///
/// 组件注册/解注册与配置同步均通过 PluginRuntimeEvent 广播通道（PM → CM 解耦管道）完成，
/// 仅持有 `ConfigReader` 只读端口与 `RuntimeStateFlusher` 回调，不直接改写 `ConfigManager`。
pub struct PluginManager {
    /// PluginRuntimeEvent 通道发送端（PM → CM 解耦管道）
    plugin_event_tx: RwLock<Option<PluginEventSender>>,
    /// HostApi 引用
    host_api: RwLock<Option<Arc<HostApi>>>,
    /// 后端翻译服务（host/i18n.get_locale 与插件翻译目录注册）
    i18n: RwLock<Option<Arc<I18nManager>>>,
    /// PluginHostManager（内部构造，管理子进程生命周期）
    host_manager: RwLock<Option<Arc<PluginHostManager>>>,
    /// 配置只读端口（查询组件/插件启用态与设置快照，禁止越域直写）
    config_reader: RwLock<Option<Arc<dyn ConfigReader>>>,
    /// 运行态快照落盘回调（卸载清理反馈记录时触发）
    runtime_state_flusher: RwLock<Option<RuntimeStateFlusher>>,
    /// 候选项异步刷新回调（安装/卸载/重载/启停变更后通知 `SessionDispatcher` 重建内置命令与插件候选）
    candidates_refresh_callback: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// 当前会话系统参数快照提供器（由 kernel 从 `SessionDispatcher` 注入；未注入时为 `None`）。
    snapshot_provider: RwLock<Option<SnapshotProvider>>,
    /// 共享的第一候选项隐式反馈内存存储（供卸载插件时同步清除反馈记录）。
    feedback_store: RwLock<Option<Arc<TriggerFeedbackStore>>>,
    /// 可选 Plugin Inspector 实例引用（加载/卸载/崩溃/重载后自动失效缓存）。
    inspector: Arc<RwLock<Option<Arc<Inspector>>>>,
    /// 按 `plugin_id` 细粒度串行化安装/重载/卸载/启停生命周期变更的异步互斥锁表，
    /// 防止同一插件并发执行目录切换、备份回滚与进程启停导致状态损坏。
    lifecycle_locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
}

impl PluginManager {
    /// 创建 PluginManager 实例。
    pub fn new() -> Self {
        Self {
            plugin_event_tx: RwLock::new(None),
            host_api: RwLock::new(None),
            i18n: RwLock::new(None),
            host_manager: RwLock::new(None),
            config_reader: RwLock::new(None),
            runtime_state_flusher: RwLock::new(None),
            candidates_refresh_callback: RwLock::new(None),
            snapshot_provider: RwLock::new(None),
            feedback_store: RwLock::new(None),
            inspector: Arc::new(RwLock::new(None)),
            lifecycle_locks: DashMap::new(),
        }
    }

    // ── 依赖注入（在 kernel::init 中各调用一次） ─────────────

    /// 设置 PluginRuntimeEvent 通道发送端。
    pub fn set_plugin_event_tx(&self, tx: PluginEventSender) {
        *self.plugin_event_tx.write() = Some(tx);
    }

    /// 设置 HostApi 引用。
    pub fn set_host_api(&self, api: Arc<HostApi>) {
        *self.host_api.write() = Some(api);
    }

    /// 注入后端翻译服务（kernel 在加载第三方插件前调用）。
    pub fn set_i18n_manager(&self, i18n: Arc<I18nManager>) {
        *self.i18n.write() = Some(i18n);
    }

    /// 注入配置只读端口（供查询插件与组件启用状态，禁止越域写入）。
    /// 参数：`reader` - 实现 [`ConfigReader`] 的配置只读视图。
    /// 返回：无。
    pub fn set_config_reader(&self, reader: Arc<dyn ConfigReader>) {
        *self.config_reader.write() = Some(reader);
    }

    /// 注入运行态快照落盘回调（供卸载插件清理反馈记录后触发 `runtime_state.json` 落盘）。
    /// 参数：`flusher` - 线程安全的运行态刷盘回调。
    /// 返回：无。
    pub fn set_runtime_state_flusher(&self, flusher: RuntimeStateFlusher) {
        *self.runtime_state_flusher.write() = Some(flusher);
    }

    /// 注入候选项异步刷新回调（由装配层弱引用绑定 `SessionDispatcher::schedule_candidates_refresh`）。
    /// 参数：`callback` - 触发异步候选刷新的无参回调。
    pub fn set_candidates_refresh_callback(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self.candidates_refresh_callback.write() = Some(callback);
    }

    /// 触发一次异步候选项刷新（未注入回调时静默跳过）。
    fn trigger_candidates_refresh(&self) {
        let cb = self.candidates_refresh_callback.read().as_ref().cloned();
        if let Some(cb) = cb {
            cb();
        }
    }

    /// 注入会话参数快照提供器（供 `host/parameter.resolve` 在 `snapshot == None` 时读取当前会话快照）。
    /// 参数：`provider` - 读取当前 `SessionDispatcher` 快照的线程安全闭包。
    pub(crate) fn set_snapshot_provider(&self, provider: SnapshotProvider) {
        *self.snapshot_provider.write() = Some(provider);
    }

    /// 注入共享的智能触发隐式反馈存储（供卸载第三方插件时彻底清理反馈记录）。
    /// 参数：`store` - 与 `SessionDispatcher` / `SmartTriggerConfigComponent` 共享的存储实例。
    pub fn set_feedback_store(&self, store: Arc<TriggerFeedbackStore>) {
        *self.feedback_store.write() = Some(store);
    }

    /// 注入 Plugin Inspector 引用（插件加载/卸载/崩溃/重载后使其组件清单缓存失效）。
    /// 参数：`inspector` - 全局 `Inspector` 实例，或 `None` 清除绑定。
    pub fn set_inspector(&self, inspector: Option<Arc<Inspector>>) {
        *self.inspector.write() = inspector;
    }

    /// 使已绑定 Inspector 的组件清单缓存失效，并在提供宿主端口时发出刷新通知。
    fn invalidate_inspector(&self, host: Option<&dyn Host>) {
        if let Some(inspector) = self.inspector.read().as_ref() {
            inspector.invalidate_cache();
        }
        if let Some(host) = host {
            host.emit_inspector_state_updated();
        }
    }

    /// 读取已注入的智能触发隐式反馈存储（未注入时返回 `None`）。
    fn feedback_store(&self) -> Option<Arc<TriggerFeedbackStore>> {
        self.feedback_store.read().as_ref().cloned()
    }

    /// 读取已注入的会话参数快照提供器（未注入时返回 `None`）。
    fn snapshot_provider(&self) -> Option<SnapshotProvider> {
        self.snapshot_provider.read().as_ref().cloned()
    }

    /// 获取配置只读端口（未注入时返回 `None`）。
    /// 返回：已注入的 `Arc<dyn ConfigReader>`，否则 `None`。
    pub(crate) fn config_reader(&self) -> Option<Arc<dyn ConfigReader>> {
        self.config_reader.read().as_ref().cloned()
    }

    /// 在阻塞线程池中异步触发运行态快照刷盘（未注入回调时静默跳过），避免同步文件 I/O 阻塞 Tokio 工作线程。
    ///
    /// 返回：无；阻塞任务异常终止时仅记告警，不阻断卸载流程。
    async fn flush_runtime_state(&self) {
        let flusher = self.runtime_state_flusher.read().as_ref().cloned();
        if let Some(flusher) = flusher
            && let Err(e) = crate::runtime::spawn_blocking(move || flusher()).await
        {
            warn!("运行态快照刷盘任务异常终止: {e}");
        }
    }

    /// 获取指定插件的生命周期串行互斥锁；在返回前立即释放 `DashMap` 分片锁，绝不跨 `.await` 持有。
    ///
    /// 参数：`plugin_id` - 目标插件 ID。
    /// 返回：该插件专属的 `Arc<tokio::sync::Mutex<()>>`。
    fn lifecycle_lock(&self, plugin_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        if let Some(lock) = self.lifecycle_locks.get(plugin_id) {
            return Arc::clone(lock.value());
        }
        let lock = self
            .lifecycle_locks
            .entry(plugin_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
        Arc::clone(lock.value())
    }

    /// 读取后端翻译服务引用。
    ///
    /// # Panics
    ///
    /// 未注入时 panic：kernel 顺序不变式保证 `set_i18n_manager` 先于
    /// 内置组件收集及第三方插件加载/卸载路径执行；None 意味着初始化流程被破坏。
    fn i18n_manager(&self) -> Arc<I18nManager> {
        self.i18n
            .read()
            .as_ref()
            .cloned()
            .expect("i18n manager 必须在初始化插件前注入（kernel 顺序不变式）")
    }

    /// 初始化 PluginHostManager（PluginManager 内部构造，不从外部注入）。
    /// 子目录命名（plugins / plugin-data / plugin-logs）是 PluginManager 的内部实现细节，
    /// 调用方只需提供 app_data_dir。
    /// `builtin_component_ids` 为 plugin-host 冲突预检数据源：由调用方在 init_builtins
    /// 完成后从 CollectedBuiltins 提取传入（内置组件集合启动后稳定，注入一次即可）。
    pub fn init_host_manager(&self, app_data_dir: &Path, builtin_component_ids: HashSet<String>) {
        let plugins_dir = app_data_dir.join("plugins");
        let plugin_data_dir = app_data_dir.join("plugin-data");
        let plugin_log_dir = app_data_dir.join("plugin-logs");
        // 启动期先清扫残留 `.staging-*` 孤儿目录，再初始化安装快照。
        PluginInstaller::cleanup_orphaned_staging(&plugins_dir);
        let hm = PluginHostManager::new(plugins_dir, plugin_data_dir, plugin_log_dir);
        hm.set_builtin_component_ids(builtin_component_ids);
        // 启动期全量扫描已在 new() 内完成；此处启动目录监听，之后读接口只读内存快照
        // （监听失败只降级为「动作后刷新」的最终一致，不阻断启动）。
        if let Err(e) = hm.start_installed_watcher() {
            warn!("插件目录监听启动失败，安装事实将只在安装/卸载/重载后刷新: {e}");
        }
        // 为所有已安装第三方插件预先注册 i18n 目录（含禁用与未启动插件），确保插件管理页与搜索候选均能本地化显示。
        if let Some(i18n) = self.i18n.read().as_ref().cloned() {
            for installed in hm.installed_snapshot() {
                i18n.register_plugin_catalog(&installed.metadata.id, &installed.dir);
            }
        }
        *self.host_manager.write() = Some(hm);
    }

    // ── 内部访问器 ──────────────────────────────────────────────

    pub(crate) fn plugin_event_tx(&self) -> PluginEventSender {
        self.plugin_event_tx
            .read()
            .as_ref()
            .cloned()
            .expect("PluginEventSender not set in PluginManager")
    }

    fn host_api(&self) -> Arc<HostApi> {
        self.host_api
            .read()
            .as_ref()
            .cloned()
            .expect("HostApi not set in PluginManager")
    }

    pub(crate) fn host_manager(&self) -> Arc<PluginHostManager> {
        self.host_manager
            .read()
            .as_ref()
            .cloned()
            .expect("PluginHostManager not set in PluginManager")
    }

    // ── 初始化 API ──────────────────────────────────────────────

    /// 收集所有内置组件（inventory 自动发现）。
    ///
    /// 参数 `session_dispatcher` 用于传递给 InventoryContext，供需要 SessionDispatcher 的组件工厂使用。
    /// 返回 `CollectedBuiltins`，调用方负责将各部分注册到 ConfigManager / SessionDispatcher，
    /// 并从中提取内置组件 id 集合传给 init_host_manager（plugin-host 冲突预检数据源）。
    pub(crate) fn init_builtins(
        self: &Arc<Self>,
        session_dispatcher: Arc<SessionDispatcher>,
    ) -> CollectedBuiltins {
        let host_api = self.host_api();
        let i18n_manager = self.i18n_manager();
        let ctx = InventoryContext::new(host_api.clone(), session_dispatcher, i18n_manager)
            .with_plugin_manager(Arc::downgrade(self));
        builtin_registry::collect_all_builtin_entries(&ctx)
    }

    // ── 查询 API ────────────────────────────────────────────────

    /// 内置插件条目：以 PluginMetadata 为插件级数据源（插件管理页实体是插件而非组件），
    /// state 恒为 Running（内置编译在程序内运行），种类由 kind 字段表达，组件 id 即插件 id。
    pub fn builtin_plugin_info(
        &self,
        meta: &PluginMetadata,
        config: &dyn ConfigReader,
    ) -> PluginInfo {
        PluginInfo::from_metadata(
            meta,
            PluginRuntimeState::Running,
            vec![meta.id.clone()],
            config.is_enabled(&meta.id),
        )
    }

    /// 单个插件条目（详情用）：内置直接构造，第三方经已安装解析后关联运行态。
    ///
    /// 调用方已持有 metadata（registry.get），此处不重复查询；
    /// priority 由构造方统一取插件声明优先级（内置 meta.priority / 第三方插件级元数据）。
    pub fn plugin_info(
        &self,
        plugin_id: &str,
        meta: &PluginMetadata,
        config: &dyn ConfigReader,
    ) -> Option<PluginInfo> {
        if meta.kind == PluginKind::Builtin {
            return Some(self.builtin_plugin_info(meta, config));
        }
        let hm = self.host_manager();
        hm.installed(plugin_id).map(|installed| {
            hm.to_info(
                &installed,
                |id| config.is_enabled(id),
                |pid| config.is_plugin_persisted_enabled(pid),
            )
        })
    }

    /// 插件统一列表（IPC / CLI 共用）：内置条目 + 已安装第三方插件。
    ///
    /// 第三方条目的安装事实来自磁盘清单，运行态按 id 关联（未加载时按持久化启用态映射为 `Disabled` 或 `Error`）。
    /// priority 统一为插件声明优先级（PluginMetadata.priority），内置由代码构造为
    /// Builtin，第三方由 plugin-host 加载时强制为 ThirdParty。
    pub fn list_plugins(
        &self,
        config: &dyn ConfigReader,
        dispatcher: &SessionDispatcher,
    ) -> Vec<PluginInfo> {
        // 内置条目先入表：内置 id 由编译期确定，同 id 时优先于磁盘上的第三方目录。
        let mut list: Vec<PluginInfo> = dispatcher
            .plugin_registry()
            .get_all_metadata()
            .into_iter()
            .filter(|meta| meta.kind == PluginKind::Builtin)
            .map(|meta| self.builtin_plugin_info(&meta, config))
            .collect();

        // 第三方：安装事实的唯一权威是磁盘清单（内存快照），运行态按 id 关联；
        // 未加载（启动/重载失败或持久化禁用）的条目照常出现，状态分别为 error 或 disabled。
        // 快照由启动扫描与目录监听维护，此处只读内存，不扫盘；host_manager 尚未初始化时安全跳过。
        if let Some(hm) = self.host_manager.read().as_ref().cloned() {
            for installed in hm.installed_snapshot() {
                if list.iter().any(|i| i.plugin_id == installed.metadata.id) {
                    continue;
                }
                list.push(hm.to_info(
                    &installed,
                    |id| config.is_enabled(id),
                    |pid| config.is_plugin_persisted_enabled(pid),
                ));
            }
        }
        list.sort_by_key(|p| (p.priority, p.plugin_id.clone()));
        list
    }

    /// 按插件 ID 无 panic 单点查询插件投影信息（不扫描全量列表、不克隆无关插件图标，供热路径副标题与外部跳转使用）。
    ///
    /// 内置插件优先按编译期元数据构造；未命中内置时再查询已安装第三方快照，`host_manager` 未初始化时安全返回 `None`。
    ///
    /// 参数：`plugin_id` - 目标插件 ID；`config` - 配置只读端口；`dispatcher` - 会话路由器。
    /// 返回：命中已注册内置插件或已安装第三方插件时返回 `Some(PluginInfo)`，否则返回 `None`。
    pub fn get_plugin_info(
        &self,
        plugin_id: &str,
        config: &dyn ConfigReader,
        dispatcher: &SessionDispatcher,
    ) -> Option<PluginInfo> {
        if let Some(meta) = dispatcher
            .plugin_registry()
            .get_metadata(plugin_id)
            .filter(|meta| meta.kind == PluginKind::Builtin)
        {
            return Some(self.builtin_plugin_info(&meta, config));
        }
        let hm = self.host_manager.read().as_ref().cloned()?;
        let installed = hm.installed(plugin_id)?;
        Some(hm.to_info(
            &installed,
            |id| config.is_enabled(id),
            |pid| config.is_plugin_persisted_enabled(pid),
        ))
    }

    /// 无 panic 读取第三方插件的完整 manifest（`host_manager` 尚未初始化或未安装时返回 `None`）。
    /// 参数：`plugin_id` - 插件 ID。
    /// 返回：命中已安装插件时返回 `Some(Manifest)`，否则返回 `None`。
    pub fn get_manifest_opt(&self, plugin_id: &str) -> Option<Manifest> {
        self.host_manager
            .read()
            .as_ref()?
            .installed(plugin_id)
            .map(|installed| installed.manifest.clone())
    }

    /// 判断插件当前是否具备可打开的配置页（单一权威：供设置页与搜索候选共用）。
    ///
    /// - 第三方插件仅在运行且启用态（`Running && enabled`）下可打开配置页（含 `[ui].settingsEntry` 与可配置 schema）；
    /// - 内置插件只要声明了非空 schema 字段即具备配置页。
    ///
    /// 参数：`plugin` - 插件信息投影；`config` - 配置只读端口。
    /// 返回：具备可打开配置页返回 `true`，否则返回 `false`。
    pub fn has_openable_settings(&self, plugin: &PluginInfo, config: &dyn ConfigReader) -> bool {
        if plugin.kind == PluginKind::ThirdParty {
            if plugin.state != PluginRuntimeState::Running || !plugin.enabled {
                return false;
            }
            let has_settings_entry = self
                .get_manifest_opt(&plugin.plugin_id)
                .and_then(|manifest| manifest.ui)
                .and_then(|ui| ui.settings_entry)
                .is_some_and(|entry| !entry.trim().is_empty());
            if has_settings_entry {
                return true;
            }
        }
        plugin
            .component_ids
            .iter()
            .any(|component_id| config.has_configurable_fields(component_id))
    }

    /// 判断从搜索框确认插件配置入口时，是否可直接进入该插件专属配置页（启用态直达配置页，禁用/未运行态跳插件管理页高亮定位）。
    ///
    /// 参数：`plugin` - 插件信息投影；`config` - 配置只读端口。
    /// 返回：启用且具备可打开配置页时返回 `true`，否则返回 `false`。
    pub fn can_open_settings_directly(
        &self,
        plugin: &PluginInfo,
        config: &dyn ConfigReader,
    ) -> bool {
        plugin.enabled && self.has_openable_settings(plugin, config)
    }

    /// 返回应出现在搜索框中的「打开插件配置」候选项插件列表（单一权威）。
    ///
    /// 纳入口径：
    /// - 内置插件：具备配置页的插件（无论启用或禁用均展示，零配置项的内置插件不生成）；
    /// - 第三方插件：启用且运行中时需具备可打开配置页；禁用或未运行态始终展示，供确认后跳转插件管理页高亮定位。
    ///
    /// 参数：`config` - 配置只读端口；`dispatcher` - 会话路由器。
    /// 返回：按插件优先级与 ID 排序的 `PluginInfo` 列表。
    pub fn list_search_plugin_settings_entries(
        &self,
        config: &dyn ConfigReader,
        dispatcher: &SessionDispatcher,
    ) -> Vec<PluginInfo> {
        self.list_plugins(config, dispatcher)
            .into_iter()
            .filter(|plugin| match plugin.kind {
                PluginKind::Builtin => self.has_openable_settings(plugin, config),
                PluginKind::ThirdParty => {
                    self.has_openable_settings(plugin, config)
                        || !plugin.enabled
                        || plugin.state != PluginRuntimeState::Running
                }
            })
            .collect()
    }

    /// 已安装插件的插件级元数据（已加载取注册快照，未加载由内存安装快照派生）。
    /// 参数：plugin_id - 插件 id。
    /// 返回：元数据；未安装或清单不可解析时返回 None。
    pub fn installed_metadata(&self, plugin_id: &str) -> Option<PluginMetadata> {
        self.host_manager()
            .installed(plugin_id)
            .map(|installed| installed.metadata.clone())
    }

    /// 返回插件安装根目录。
    pub fn plugins_dir(&self) -> PathBuf {
        self.host_manager().plugins_dir().to_path_buf()
    }

    /// 获取第三方插件的安装目录。
    pub fn plugin_dir(&self, plugin_id: &str) -> Option<PathBuf> {
        self.host_manager()
            .installed(plugin_id)
            .map(|installed| installed.dir.clone())
    }

    /// 获取第三方插件的完整 manifest（运行中取注册快照，未加载取内存安装快照）。
    pub fn get_manifest(&self, plugin_id: &str) -> Option<Manifest> {
        self.host_manager()
            .installed(plugin_id)
            .map(|installed| installed.manifest.clone())
    }

    /// 读取第三方插件最近一次加载、发现或事务回滚的诊断错误信息。
    ///
    /// 参数：`plugin_id` - 插件 id。
    /// 返回：错误诊断文本；未发生错误或尚无记录时返回 `None`。
    pub fn last_error(&self, plugin_id: &str) -> Option<String> {
        self.host_manager
            .read()
            .as_ref()
            .and_then(|hm| hm.last_error(plugin_id))
    }

    /// 校验插件 ID 并解析经过目录边界复核的日志文件路径。
    ///
    /// 参数：`plugin_id` - 目标插件 ID。
    /// 返回：位于 `log_dir_root` 内的日志文件路径（文件可能尚未创建）；ID 非法或逃逸返回错误。
    fn validated_log_file_path(&self, plugin_id: &str) -> Result<PathBuf, PluginManagerError> {
        // 入口边界校验：plugin_id 拼接进日志路径，未经校验可读任意 .log 文件。
        validate_plugin_id(plugin_id).map_err(|e| PluginManagerError::Internal(e.to_string()))?;
        let hm = self.host_manager();
        let log_file = hm.log_dir_root.join(format!("{}.log", plugin_id));
        // 日志目录边界复核（canonicalize 防符号链接逃逸）。
        if log_file.exists() {
            let canonical = log_file.canonicalize().map_err(|e| {
                PluginManagerError::Internal(format!("Cannot resolve log file: {}", e))
            })?;
            let log_root = hm.log_dir_root.canonicalize().map_err(|e| {
                PluginManagerError::Internal(format!("Cannot resolve log dir: {}", e))
            })?;
            if !canonical.starts_with(&log_root) {
                return Err(PluginManagerError::Internal(format!(
                    "日志文件超出日志目录，拒绝读取: {}",
                    canonical.display()
                )));
            }
            return Ok(canonical);
        }
        Ok(log_file)
    }

    /// 获取经过目录边界校验的插件诊断日志文件路径（供设置页「打开日志文件」使用）。
    ///
    /// 参数：`plugin_id` - 目标插件 ID。
    /// 返回：若日志文件存在返回规范化路径，不存在则返回 `FileNotFound` 错误。
    pub fn log_file_path(&self, plugin_id: &str) -> Result<PathBuf, PluginManagerError> {
        let path = self.validated_log_file_path(plugin_id)?;
        if !path.is_file() {
            return Err(PluginManagerError::FileNotFound(format!(
                "日志文件不存在: {}",
                path.display()
            )));
        }
        Ok(path)
    }

    /// 获取第三方插件的日志文件最近 N 行。
    pub fn get_logs(
        &self,
        plugin_id: &str,
        tail_lines: usize,
    ) -> Result<Vec<String>, PluginManagerError> {
        let log_file = self.validated_log_file_path(plugin_id)?;

        let mut file = match std::fs::File::open(&log_file) {
            Ok(f) => f,
            Err(_) => return Ok(Vec::new()),
        };

        let file_size = file
            .metadata()
            .map_err(|e| PluginManagerError::Internal(e.to_string()))?
            .len();
        if file_size == 0 {
            return Ok(Vec::new());
        }

        // 从文件末尾读取最多 64KB，提取最后 tail_lines 行
        let tail_size = (64 * 1024).min(file_size);
        let mut buf = vec![0u8; tail_size as usize];
        file.seek(SeekFrom::End(-(tail_size as i64)))
            .map_err(|e| PluginManagerError::Internal(e.to_string()))?;
        file.read_exact(&mut buf)
            .map_err(|e| PluginManagerError::Internal(e.to_string()))?;

        let content = String::from_utf8_lossy(&buf);
        let lines: Vec<&str> = if tail_size < file_size {
            // 未从文件开头读取，跳过第一个不完整的行
            match content.find('\n') {
                Some(pos) => content[pos + 1..].lines().collect(),
                None => return Ok(vec![content.to_string()]),
            }
        } else {
            content.lines().collect()
        };

        let start = if lines.len() > tail_lines {
            lines.len() - tail_lines
        } else {
            0
        };
        Ok(lines[start..].iter().map(|s| s.to_string()).collect())
    }

    // ── 第三方插件生命周期方法 ─────────────────────────────────

    /// 从 `.zip` 文件或本地目录原子安装或覆盖升级插件。
    ///
    /// 安装流程严格遵循「先暂存校验 → 再停旧备份 → 原子切换 → 事务加载（含 `plugin/init` 屏障）→ 失败自动回滚」：
    /// - 任意预检/解压/清单校验失败均在 `.staging-<id>-<uuid>` 阶段中止，绝不触碰已安装的旧版本；
    /// - `overwrite=true` 且已安装时，将旧目录移至 `.backup-<id>-<uuid>`，新包加载或 `init` 失败则
    ///   自动删除失败新目录、还原 `.backup-*` 并重新拉起旧版本（保留既有用户配置）；
    /// - `overwrite=false` 且已安装时直接返回 `AlreadyInstalled`。
    ///
    /// 参数：`source_path` - `.zip` 归档或本地目录路径；`overwrite` - 是否允许覆盖升级；`host` - 宿主能力端口。
    /// 返回：安装成功并运行后的 `PluginInfo`；失败返回 `PluginManagerError`。
    pub async fn install(
        &self,
        source_path: &Path,
        overwrite: bool,
        host: Arc<dyn Host>,
    ) -> Result<PluginInfo, PluginManagerError> {
        if !source_path.exists() {
            return Err(PluginManagerError::FileNotFound(format!(
                "File not found: {}",
                source_path.display()
            )));
        }

        let is_dir = source_path.is_dir();
        let is_zip = !is_dir
            && source_path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
        if !is_dir && !is_zip {
            return Err(PluginManagerError::UnsupportedFormat(
                "Unsupported file format. Use .zip or directory.".to_string(),
            ));
        }

        // 先在阻塞线程池中读取并校验包内 plugin_id，避免非覆盖冲突时做无谓解压。
        let plugins_dir = self.plugins_dir();
        let source_owned = source_path.to_path_buf();
        let plugin_id = crate::runtime::spawn_blocking({
            let plugins_dir = plugins_dir.clone();
            let source_owned = source_owned.clone();
            move || PluginInstaller::new(plugins_dir).plugin_id_of(&source_owned)
        })
        .await
        .map_err(|e| PluginManagerError::Internal(format!("install inspect task failed: {e}")))?
        .map_err(install_error_to_manager)?;

        // 按 plugin_id 串行化该插件的生命周期变更，避免并发安装/重载/卸载/启停破坏目录与回滚态。
        let lifecycle_lock = self.lifecycle_lock(&plugin_id);
        let _lifecycle_guard = lifecycle_lock.lock().await;

        // 安装判定前先刷新安装快照：手动放置/刚拷贝进来的目录不依赖监听线程的延迟。
        self.host_manager().refresh_installed();

        // 目录解析：清单可解析时直接定位原目录；清单损坏时退回默认目录名，保证覆盖仍能清掉残坏目录。
        let (old_dir, is_installed) = match self.host_manager().installed(&plugin_id) {
            Some(installed) => (installed.dir.clone(), true),
            None => {
                let default_dir = plugins_dir.join(&plugin_id);
                let exists = default_dir.exists();
                (default_dir, exists)
            }
        };

        if !overwrite && is_installed {
            return Err(PluginManagerError::AlreadyInstalled(plugin_id));
        }

        // 1. 先完成新包暂存（.staging-<id>-<uuid>）与完整安全/清单校验，此时旧版插件完全不受影响。
        let staged = crate::runtime::spawn_blocking({
            let plugins_dir = plugins_dir.clone();
            move || {
                let installer = PluginInstaller::new(plugins_dir);
                if is_dir {
                    installer.stage_from_dir(&source_owned)
                } else {
                    installer.stage_from_zip(&source_owned)
                }
            }
        })
        .await
        .map_err(|e| PluginManagerError::Internal(format!("install staging task failed: {e}")))?
        .map_err(|e| {
            warn!(path = %source_path.display(), error = %e, "第三方插件安装暂存校验失败");
            install_error_to_manager(e)
        })?;

        if staged.plugin_id != plugin_id {
            let _ = remove_dir_with_retry(&staged.staging_dir).await;
            return Err(PluginManagerError::InvalidPackage(format!(
                "安装包在暂存期间插件 ID 发生变化: {} != {}",
                plugin_id, staged.plugin_id
            )));
        }
        let staging_dir = staged.staging_dir;
        let final_dir = plugins_dir.join(&plugin_id);

        let was_running = self.host_manager().processes.contains_key(&plugin_id)
            || self.host_manager().plugins.contains_key(&plugin_id);
        let prev_persisted_enabled = self
            .config_reader()
            .map(|reader| reader.is_plugin_persisted_enabled(&plugin_id))
            .unwrap_or(true);

        // 2. 覆盖升级：停止旧进程并将旧目录移至 `.backup-<id>-<uuid>`（保留用户配置与诊断日志）。
        let backup_dir = if overwrite && is_installed {
            info!("Overwriting plugin {} (staging verified)", plugin_id);
            self.teardown_and_emit(&plugin_id, false, "overwrite").await;
            self.i18n_manager().unregister_plugin_catalog(&plugin_id);
            self.host_api().unregister(&plugin_id);

            if old_dir.exists() {
                let backup = plugins_dir.join(format!(
                    "{BACKUP_DIR_PREFIX}{plugin_id}-{}",
                    uuid::Uuid::new_v4()
                ));
                if let Err(e) = rename_dir_with_retry(&old_dir, &backup).await {
                    let _ = remove_dir_with_retry(&staging_dir).await;
                    self.i18n_manager()
                        .register_plugin_catalog(&plugin_id, &old_dir);
                    if was_running
                        && let Err(restore_err) =
                            self.load_single_plugin(&old_dir, host.clone()).await
                    {
                        error!(
                            plugin_id = %plugin_id,
                            error = %restore_err,
                            "覆盖备份失败后尝试恢复原插件进程失败"
                        );
                    }
                    return Err(PluginManagerError::Internal(format!(
                        "Cannot move old plugin dir to backup before overwrite: {}",
                        e
                    )));
                }
                Some(backup)
            } else {
                None
            }
        } else {
            None
        };

        // 3. 将暂存目录原子迁入最终安装路径。
        if let Err(e) = rename_dir_with_retry(&staging_dir, &final_dir).await {
            let _ = remove_dir_with_retry(&staging_dir).await;
            if let Some(ref backup) = backup_dir {
                if let Err(restore_err) = rename_dir_with_retry(backup, &old_dir).await {
                    error!(
                        plugin_id = %plugin_id,
                        error = %restore_err,
                        "迁入新目录失败后恢复旧备份目录失败"
                    );
                } else {
                    self.host_manager().refresh_installed();
                    self.i18n_manager()
                        .register_plugin_catalog(&plugin_id, &old_dir);
                    if was_running {
                        let _ = self.load_single_plugin(&old_dir, host.clone()).await;
                    }
                }
            }
            return Err(PluginManagerError::Internal(format!(
                "Cannot move staged plugin dir into place: {}",
                e
            )));
        }

        // 4. 事务化加载新版本（含 ConfigManager::register 与 plugin/init 屏障）；失败则无损回滚。
        if let Err(e) = self.load_single_plugin(&final_dir, host.clone()).await {
            let _ = self.host_manager().stop(&plugin_id).await;
            if let Err(rm_err) = remove_dir_with_retry(&final_dir).await {
                warn!(
                    "安装失败后清理新插件目录失败: {}（目录: {}）",
                    rm_err,
                    final_dir.display()
                );
            }

            if let Some(backup) = backup_dir {
                info!(
                    plugin_id = %plugin_id,
                    "覆盖升级新版本加载失败，正在从备份恢复旧版本"
                );
                match rename_dir_with_retry(&backup, &old_dir).await {
                    Ok(()) => {
                        self.host_manager().refresh_installed();
                        self.i18n_manager()
                            .register_plugin_catalog(&plugin_id, &old_dir);
                        if (was_running || prev_persisted_enabled)
                            && let Err(restore_err) =
                                self.load_single_plugin(&old_dir, host.clone()).await
                        {
                            error!(
                                plugin_id = %plugin_id,
                                error = %restore_err,
                                "覆盖回滚后重新拉起旧版本插件失败"
                            );
                        }
                    }
                    Err(restore_err) => {
                        error!(
                            plugin_id = %plugin_id,
                            backup = %backup.display(),
                            error = %restore_err,
                            "覆盖回滚还原备份目录失败"
                        );
                    }
                }
            } else {
                self.host_manager().refresh_installed();
            }
            return Err(e);
        }

        // 5. 新版本已稳定运行：清理备份目录并确保持久化启用状态一致。
        if let Some(backup) = backup_dir
            && let Err(rm_err) = remove_dir_with_retry(&backup).await
        {
            warn!(
                plugin_id = %plugin_id,
                backup = %backup.display(),
                "覆盖升级成功后清理备份目录失败: {}",
                rm_err
            );
        }
        if overwrite
            && !prev_persisted_enabled
            && let Err(err) = self
                .sync_plugin_config(PluginConfigOp::SetPersistedEnabled {
                    plugin_id: plugin_id.clone(),
                    enabled: true,
                    component_ids: Vec::new(),
                    restore_all_disabled: false,
                })
                .await
        {
            warn!(
                plugin_id = %plugin_id,
                error = %err,
                "覆盖升级禁用插件后更新持久化启用态失败"
            );
        }

        let hm = self.host_manager();
        let (metadata, component_ids, default_any_enabled) = {
            let adapters = hm.plugins.get(&plugin_id).ok_or_else(|| {
                PluginManagerError::PluginNotFound(format!(
                    "Plugin not found after load: {}",
                    plugin_id
                ))
            })?;
            check_panel_ui_contract(&plugin_id, &adapters.metadata, &adapters.manifest);
            let metadata = adapters.metadata.clone();
            let component_ids: Vec<String> = adapters
                .components
                .iter()
                .map(|c| c.component_id().to_string())
                .collect();
            let default_any_enabled = adapters.components.iter().any(|c| c.default_enabled());
            drop(adapters);
            (metadata, component_ids, default_any_enabled)
        };

        info!("Installed plugin {}", plugin_id);
        hm.refresh_installed();
        self.trigger_candidates_refresh();

        let enabled = !component_ids.is_empty()
            && if let Some(reader) = self.config_reader() {
                component_ids.iter().any(|id| reader.is_enabled(id))
            } else {
                default_any_enabled
            };
        Ok(PluginInfo::from_metadata(
            &metadata,
            PluginRuntimeState::Running,
            component_ids,
            enabled,
        )
        .with_diagnostics(hm.diagnostics(&plugin_id)))
    }

    /// 预检待安装插件包（`.zip` 或插件目录）：解析清单、校验 ID，并检测是否已安装同 ID 版本。
    ///
    /// 供设置页安装确认对话框展示元信息、`[permissions]` 风险说明、`[ui]` 脚本提示及覆盖升级对比。
    /// 参数：`source_path` - 待预检的 `.zip` 文件或插件目录路径。
    /// 返回：`PackageInspection`；文件不存在、格式不支持或清单非法返回 `PluginManagerError`。
    pub fn inspect_package(
        &self,
        source_path: &Path,
    ) -> Result<PackageInspection, PluginManagerError> {
        if !source_path.exists() {
            return Err(PluginManagerError::FileNotFound(format!(
                "File not found: {}",
                source_path.display()
            )));
        }
        if !source_path.is_dir()
            && !source_path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        {
            return Err(PluginManagerError::UnsupportedFormat(
                "Unsupported file format. Use .zip or directory.".to_string(),
            ));
        }
        let manifest = self
            .installer()
            .inspect_package_manifest(source_path)
            .map_err(|e| {
                warn!(path = %source_path.display(), error = %e, "第三方插件包预检失败");
                install_error_to_manager(e)
            })?;

        let installed_version = self.host_manager.read().as_ref().and_then(|hm| {
            hm.refresh_installed();
            hm.installed(&manifest.plugin.id)
                .map(|installed| installed.metadata.version.clone())
        });

        Ok(PackageInspection {
            manifest,
            installed_version,
        })
    }

    /// 重载第三方插件。
    ///
    /// 若插件此前处于持久化禁用态（`Disabled`），重载成功时同步将 `plugins[id].enabled` 持久化为 `true`
    /// 并在全部组件此前处于禁用态时恢复非冲突组件，保证冷启动与运行态一致；失败时保留原有持久化禁用态。
    /// 成功时发送 `plugin-installed` 与 `PluginStateChanged(Running, enabled)` 事件。
    pub async fn reload(
        &self,
        plugin_id: &str,
        host: Arc<dyn Host>,
    ) -> Result<(), PluginManagerError> {
        info!("Reloading plugin: {}", plugin_id);
        // 入口边界校验：plugin_id 来自前端命令参数，未经校验的 id 会传入
        // load_single_plugin 的目录拼装。
        validate_plugin_id(plugin_id).map_err(|e| PluginManagerError::Internal(e.to_string()))?;

        let lifecycle_lock = self.lifecycle_lock(plugin_id);
        let _lifecycle_guard = lifecycle_lock.lock().await;

        let hm = self.host_manager();
        // 重载同时是「启动失败后的重试」入口：先刷新快照，避免目录被手动修好后
        // 仍按旧快照报 PluginNotFound。
        hm.refresh_installed();
        let plugin = hm.installed(plugin_id).ok_or_else(|| {
            PluginManagerError::PluginNotFound(format!("Plugin not found: {}", plugin_id))
        })?;

        let was_disabled = self
            .config_reader()
            .is_some_and(|reader| !reader.is_plugin_persisted_enabled(plugin_id));

        // 无论 hm.plugins 是否已被 handle_crash 摘除，均经 hm.unload 串行收口
        // （打断退避与在途握手、等待正在进行的 detach_event_sink/on_crash 或重启退出），
        // 并按 op_lock 内原子返回的移除结果广播 PluginUnloaded，避免锁外窥视竞态导致事件失衡。
        self.unload_and_emit(plugin_id, "reload").await;

        // 预检数据源为 plugin-host 内部（已加载插件 + 内置组件），
        // unload 已移除自身组件，无需豁免集。
        // 先刷新已安装插件目录的 i18n 资源，确保即使重载启动失败也能保留最新本地化名称。
        self.i18n_manager().unregister_plugin_catalog(plugin_id);
        self.i18n_manager()
            .register_plugin_catalog(plugin_id, &plugin.dir);
        // 若此前处于持久化禁用态，推迟 Running 状态事件至持久化启用态与组件恢复完成后统一发送。
        if let Err(e) = self
            .load_single_plugin_inner(&plugin.dir, host.clone(), !was_disabled)
            .await
            .map_err(|e| match e {
                PluginManagerError::ComponentIdCollision(id) => {
                    PluginManagerError::ComponentIdCollision(id)
                }
                other => PluginManagerError::Internal(format!("Reload failed: {}", other)),
            })
        {
            self.invalidate_inspector(Some(host.as_ref()));
            self.trigger_candidates_refresh();
            return Err(e);
        }

        if was_disabled {
            let (component_ids, has_reg) = hm
                .plugins
                .get(plugin_id)
                .map(|reg| {
                    (
                        reg.components
                            .iter()
                            .map(|c| c.component_id().to_string())
                            .collect::<Vec<_>>(),
                        true,
                    )
                })
                .unwrap_or_else(|| (Vec::new(), false));
            let final_enabled = match self
                .sync_plugin_config(PluginConfigOp::SetPersistedEnabled {
                    plugin_id: plugin_id.to_string(),
                    enabled: true,
                    component_ids,
                    restore_all_disabled: has_reg,
                })
                .await
            {
                Ok(enabled) => enabled,
                Err(err) => {
                    warn!(
                        plugin_id = %plugin_id,
                        error = %err,
                        "重载禁用插件后更新持久化启用态失败"
                    );
                    true
                }
            };
            host.emit_plugin_state_changed(plugin_id, PluginRuntimeState::Running, final_enabled);
        }

        self.invalidate_inspector(Some(host.as_ref()));
        self.trigger_candidates_refresh();
        info!("Plugin {} reloaded successfully", plugin_id);
        Ok(())
    }

    /// 卸载第三方插件。
    /// 成功时发送 `plugin-uninstalled` 事件。
    pub async fn uninstall(
        &self,
        plugin_id: &str,
        host: Arc<dyn Host>,
    ) -> Result<(), PluginManagerError> {
        // 入口边界校验：plugin_id 来自前端命令参数，未经校验的 id 会让
        // 下方 join/remove_dir_all 逃出 plugins_dir（任意目录删除）。
        validate_plugin_id(plugin_id).map_err(|e| PluginManagerError::Internal(e.to_string()))?;

        let lifecycle_lock = self.lifecycle_lock(plugin_id);
        let _lifecycle_guard = lifecycle_lock.lock().await;

        let hm = self.host_manager();

        // 安装目录统一由清单解析（运行中取注册快照、未加载取内存安装快照），
        // 不依赖目录名 == plugin_id 的隐式契约，也不盲删同名目录。
        // 先刷新快照：刚手动拷贝进来、监听尚未投递的目录也能直接卸载。
        hm.refresh_installed();
        let plugin = hm.installed(plugin_id).ok_or_else(|| {
            PluginManagerError::PluginNotFound(format!("Plugin not found: {}", plugin_id))
        })?;
        let plugin_dir = plugin.dir.clone();
        // 目录边界复核：canonicalize 后必须位于 plugins_dir 内（覆盖手动放置的
        // 异名目录也在此保护内）。
        if plugin_dir.exists() {
            let canonical = plugin_dir.canonicalize().map_err(|e| {
                PluginManagerError::Internal(format!("Cannot resolve plugin dir: {}", e))
            })?;
            let plugins_root = hm.plugins_dir().canonicalize().map_err(|e| {
                PluginManagerError::Internal(format!("Cannot resolve plugins dir: {}", e))
            })?;
            if !canonical.starts_with(&plugins_root) {
                return Err(PluginManagerError::Internal(format!(
                    "插件目录超出安装根目录，拒绝删除: {}",
                    canonical.display()
                )));
            }
        }

        self.unload_and_emit(plugin_id, "uninstall").await;

        // 补齐清理轮转旧日志（hm.unload 已删除 .log 与 .log.1，此处兜底清理 .log.old）。
        let old_log = hm.log_dir_root.join(format!("{plugin_id}.log.old"));
        if old_log.exists() {
            let _ = std::fs::remove_file(&old_log);
        }

        if plugin_dir.exists() {
            remove_dir_with_retry(&plugin_dir).await.map_err(|e| {
                PluginManagerError::Internal(format!("Cannot remove plugin dir: {}", e))
            })?;
        }

        // 目录已删除：立即刷新快照，插件管理中紧随其后的列表/详情不再出现该条目。
        hm.refresh_installed();

        self.i18n_manager().unregister_plugin_catalog(plugin_id);

        // 清理宿主托管下的持久化资源（resources/<id>）与本地缓存（<AppCacheDir>/<id>），再注销句柄。
        let host_api = self.host_api();
        host_api.purge_plugin_storage(plugin_id).await;
        host_api.unregister(plugin_id);

        // 清理插件运行期数据目录 plugin-data/<id> 与兜底清理同级 plugin-cache/<id>。
        let data_dir = hm.data_dir_root.join(plugin_id);
        if data_dir.exists()
            && let Err(e) = remove_dir_with_retry(&data_dir).await
        {
            warn!("卸载插件 {} 后清理 plugin-data 目录失败: {}", plugin_id, e);
        }
        if let Some(app_data_root) = hm.data_dir_root.parent() {
            let fallback_cache = app_data_root.join("plugin-cache").join(plugin_id);
            if fallback_cache.exists()
                && let Err(e) = remove_dir_with_retry(&fallback_cache).await
            {
                warn!("卸载插件 {} 后清理 plugin-cache 目录失败: {}", plugin_id, e);
            }
        }

        if let Err(e) = self
            .sync_plugin_config(PluginConfigOp::PurgeOnUninstall {
                plugin_id: plugin_id.to_string(),
            })
            .await
        {
            warn!("卸载插件 {} 后清理持久化配置失败: {}", plugin_id, e);
        }

        if let Some(feedback_store) = self.feedback_store()
            && feedback_store.remove_plugin(plugin_id)
        {
            self.flush_runtime_state().await;
        }

        self.invalidate_inspector(Some(host.as_ref()));
        self.trigger_candidates_refresh();
        host.emit_plugin_uninstalled(plugin_id);

        info!("Plugin {} uninstalled successfully", plugin_id);
        Ok(())
    }

    /// 扫描并并发加载所有第三方插件（持久化标记为禁用的插件跳过拉起子进程）。
    ///
    /// 启动期先清理遗留 `.staging-*` 孤儿目录，再通过有界并发信号量（上限 8）与每插件 `plugin_op_locks`
    /// 并发拉起全部启用的第三方插件，避免单插件慢握手串行阻塞其余插件冷启动；
    /// 每个插件的注册经 `PluginRuntimeEvent` 广播通道完成。
    pub async fn load_all_third_party(&self, host: Arc<dyn Host>) {
        /// 启动期并发拉起第三方插件的最大同时在途数（平衡冷启动速度与子进程创建开销）。
        const MAX_CONCURRENT_STARTUP_LOADS: usize = 8;

        PluginInstaller::cleanup_orphaned_staging(&self.plugins_dir());
        let dirs = self.host_manager().scan_dirs();

        if dirs.is_empty() {
            info!(
                "No third-party plugins found in {}",
                self.plugins_dir().display()
            );
            return;
        }

        info!("Found {} third-party plugin(s)", dirs.len());

        let reader = self.config_reader();
        let dirs_to_load: Vec<PathBuf> = dirs
            .into_iter()
            .filter(|dir| {
                if let Some(ref reader) = reader
                    && let Some(plugin_id) = read_manifest_plugin_id(dir)
                    && !reader.is_plugin_persisted_enabled(&plugin_id)
                {
                    info!(
                        plugin_id = %plugin_id,
                        "第三方插件已在持久化配置中禁用，启动跳过拉起子进程"
                    );
                    return false;
                }
                true
            })
            .collect();

        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_STARTUP_LOADS));
        let load_futs = dirs_to_load.into_iter().map(|dir| {
            let host = host.clone();
            let sem = Arc::clone(&sem);
            async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                if let Err(e) = self.load_single_plugin(&dir, host).await {
                    error!("Failed to load plugin from {}: {}", dir.display(), e);
                }
            }
        });
        futures_util::future::join_all(load_futs).await;
    }

    /// 启停第三方插件并维护进程生命周期与持久化状态。
    ///
    /// - `enabled = false`：向已加载组件发送 `on_enabled_changed(false)`，持久化 `plugins[plugin_id].enabled = false`，
    ///   优雅停止子进程并广播 `PluginUnloaded`（保留诊断日志），使列表转为 `Disabled` 态；
    /// - `enabled = true`：持久化 `plugins[plugin_id].enabled = true`，若进程未运行则按需通过 `load_single_plugin` 启动，
    ///   并在全部组件此前被禁用时恢复非冲突组件启用态。
    ///
    /// 参数：`plugin_id` - 插件 ID；`enabled` - 目标启用状态；`host` - 宿主能力端口。
    /// 返回：操作成功返回 `Ok(())`；ID 非法、未安装或按需启动失败返回 `PluginManagerError`。
    pub async fn set_third_party_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
        host: Arc<dyn Host>,
    ) -> Result<(), PluginManagerError> {
        validate_plugin_id(plugin_id).map_err(|e| PluginManagerError::Internal(e.to_string()))?;
        let lifecycle_lock = self.lifecycle_lock(plugin_id);
        let _lifecycle_guard = lifecycle_lock.lock().await;
        let hm = self.host_manager();
        hm.refresh_installed();
        let installed = hm.installed(plugin_id).ok_or_else(|| {
            PluginManagerError::PluginNotFound(format!("Plugin not found: {}", plugin_id))
        })?;
        if self.plugin_event_tx.read().is_none() {
            return Err(PluginManagerError::Internal(
                "PluginEventSender not set in PluginManager".to_string(),
            ));
        }

        if !enabled {
            let loaded_reg = hm.plugins.get(plugin_id).map(|e| e.value().clone());
            if let Some(ref reg) = loaded_reg {
                let notify_futs = reg.components.iter().map(|c| c.on_enabled_changed(false));
                futures_util::future::join_all(notify_futs).await;
            }
            self.sync_plugin_config(PluginConfigOp::SetPersistedEnabled {
                plugin_id: plugin_id.to_string(),
                enabled: false,
                component_ids: Vec::new(),
                restore_all_disabled: false,
            })
            .await?;
            self.teardown_and_emit(plugin_id, false, "disable").await;
            self.host_api().unregister(plugin_id);
            self.invalidate_inspector(Some(host.as_ref()));
            self.trigger_candidates_refresh();
            host.emit_plugin_state_changed(plugin_id, PluginRuntimeState::Disabled, false);
            info!(plugin_id = %plugin_id, "第三方插件已禁用并停止子进程");
            return Ok(());
        }

        let loaded_now = !hm.plugins.contains_key(plugin_id);
        if loaded_now {
            self.sync_plugin_config(PluginConfigOp::SetPersistedEnabled {
                plugin_id: plugin_id.to_string(),
                enabled: true,
                component_ids: Vec::new(),
                restore_all_disabled: false,
            })
            .await?;
            // 推迟 Running 状态事件至下方组件启用态恢复完成后统一发送，避免在全部组件
            // 此前被禁用时先发出一帧过时的 (Running, false) 导致前端误关闭脚本视图。
            self.load_single_plugin_inner(&installed.dir, host.clone(), false)
                .await?;
        }
        // 若所有组件此前处于禁用态（例如在组件页被逐个禁用导致整包停机），经 CM 恢复非冲突组件为启用态
        let (component_ids, has_reg) = hm
            .plugins
            .get(plugin_id)
            .map(|reg| {
                (
                    reg.components
                        .iter()
                        .map(|c| c.component_id().to_string())
                        .collect::<Vec<_>>(),
                    true,
                )
            })
            .unwrap_or_else(|| (Vec::new(), false));
        let final_enabled = self
            .sync_plugin_config(PluginConfigOp::SetPersistedEnabled {
                plugin_id: plugin_id.to_string(),
                enabled: true,
                component_ids,
                restore_all_disabled: has_reg,
            })
            .await?;
        self.invalidate_inspector(Some(host.as_ref()));
        self.trigger_candidates_refresh();
        host.emit_plugin_state_changed(plugin_id, PluginRuntimeState::Running, final_enabled);
        info!(plugin_id = %plugin_id, "第三方插件已启用");
        Ok(())
    }

    /// 当单个组件被禁用后，若所属第三方插件的全部组件均已禁用，则自动停用并关停该插件子进程。
    ///
    /// 若该插件仍有其他启用组件，保持子进程继续运行（仅被禁用的单个组件通过 `on_enabled_changed(false)` 停工）。
    /// 参数：`component_id` - 刚被禁用的组件 ID；`host` - 宿主能力端口。
    /// 返回：无。
    pub async fn stop_if_all_components_disabled(&self, component_id: &str, host: Arc<dyn Host>) {
        let Some(hm) = self.host_manager.read().clone() else {
            return;
        };
        let Some(reader) = self.config_reader() else {
            return;
        };
        // 先释放 DashMap 读锁再执行异步停机，避免锁跨越 .await
        let target_plugin_id = hm.plugins.iter().find_map(|entry| {
            let reg = entry.value();
            let owns_component = reg
                .components
                .iter()
                .any(|c| c.component_id() == component_id);
            if !owns_component {
                return None;
            }
            let all_disabled = !reg.components.is_empty()
                && reg
                    .components
                    .iter()
                    .all(|c| !reader.is_enabled(c.component_id()));
            all_disabled.then(|| reg.plugin_id.clone())
        });
        if let Some(plugin_id) = target_plugin_id
            && let Err(e) = self.set_third_party_enabled(&plugin_id, false, host).await
        {
            warn!(
                plugin_id = %plugin_id,
                error = %e,
                "全部组件禁用后自动关停第三方插件子进程失败"
            );
        }
    }

    /// 退出前优雅关闭全部运行中的第三方插件子进程树，并注销其 `HostApi` 句柄。
    /// 参数：`timeout` - 单个插件优雅关闭的等待上限（超时则强杀进程树）。
    /// 返回：无。
    pub async fn shutdown_all_third_party(&self, timeout: Duration) {
        let Some(hm) = self.host_manager.read().clone() else {
            return;
        };
        let mut third_party_ids: HashSet<String> =
            hm.plugins.iter().map(|e| e.key().clone()).collect();
        for e in hm.processes.iter() {
            third_party_ids.insert(e.key().clone());
        }
        for installed in hm.installed_snapshot() {
            third_party_ids.insert(installed.metadata.id.clone());
        }

        hm.shutdown_all(timeout).await;

        if let Some(api) = self.host_api.read().clone() {
            for id in third_party_ids {
                api.unregister(&id);
            }
        }
    }

    // ── 内部：第三方插件加载 ─────────────────────────────────────

    /// 通过事件总线向 `ConfigManager` 同步第三方插件配置并有界等待回执。
    ///
    /// 参数：`op` - 配置同步操作；返回：成功载荷 `Ok(bool)` 或内部错误。
    async fn sync_plugin_config(&self, op: PluginConfigOp) -> Result<bool, PluginManagerError> {
        let tx = self
            .plugin_event_tx
            .read()
            .as_ref()
            .cloned()
            .ok_or_else(|| {
                PluginManagerError::Internal(
                    "PluginEventSender not set in PluginManager".to_string(),
                )
            })?;
        Self::sync_plugin_config_with_tx(&tx, op)
            .await
            .map_err(PluginManagerError::Internal)
    }

    /// 通过指定发送端发起 `SyncPluginConfig` 事务并等待回执（供实例方法与崩溃重启闭包共用）。
    ///
    /// 参数：`tx` - `PluginRuntimeEvent` 通道发送端；`op` - 配置同步操作。
    /// 返回：成功 `Ok(bool)`；通道未连接、回执关闭、超时或 CM 返回错误时返回 `Err(String)`。
    async fn sync_plugin_config_with_tx(
        tx: &PluginEventSender,
        op: PluginConfigOp,
    ) -> Result<bool, String> {
        let (ack, ack_rx) = PluginOpAck::pair();
        tx.send(PluginRuntimeEvent::SyncPluginConfig { op, ack })
            .map_err(|e| format!("发送 SyncPluginConfig 失败（无 ConfigManager 监听）: {e}"))?;
        match tokio::time::timeout(PLUGIN_CONFIG_SYNC_TIMEOUT, ack_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("配置同步确认通道在回复前关闭".to_string()),
            Err(_) => Err(format!(
                "等待配置同步确认超时 ({:?})",
                PLUGIN_CONFIG_SYNC_TIMEOUT
            )),
        }
    }

    /// 发送 `PluginUnloaded { bundle, ack: Some(..) }` 并有界等待 `ConfigManager`/`SessionDispatcher` 完成清理。
    ///
    /// 参数：`bundle` - 待卸载或回滚的插件组件包；`context` - 调用上下文标签。
    /// 返回：无（通道错误或超时记录告警，不阻断宿主清理）。
    async fn emit_plugin_unloaded_and_wait(&self, bundle: PluginBundle, context: &str) {
        let Some(tx) = self.plugin_event_tx.read().as_ref().cloned() else {
            return;
        };
        Self::send_unloaded_and_wait(&tx, bundle, context).await;
    }

    /// 通过指定发送端发送 `PluginUnloaded { bundle, ack: Some(..) }` 并有界等待 2s 回执。
    ///
    /// 参数：`tx` - `PluginRuntimeEvent` 发送端；`bundle` - 待卸载/回滚包；`context` - 日志上下文。
    /// 返回：无。
    async fn send_unloaded_and_wait(tx: &PluginEventSender, bundle: PluginBundle, context: &str) {
        let plugin_id = bundle.plugin_id.clone();
        let (ack, ack_rx) = PluginOpAck::pair();
        if let Err(e) = tx.send(PluginRuntimeEvent::PluginUnloaded {
            bundle,
            ack: Some(ack),
        }) {
            warn!(
                plugin_id = %plugin_id,
                context = %context,
                "发送 PluginUnloaded 失败（无监听者）: {}",
                e
            );
            return;
        }
        match tokio::time::timeout(PLUGIN_UNLOAD_ACK_TIMEOUT, ack_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(msg))) => {
                warn!(
                    plugin_id = %plugin_id,
                    context = %context,
                    "PluginUnloaded 回执返回错误: {}",
                    msg
                );
            }
            Ok(Err(_)) => {
                warn!(
                    plugin_id = %plugin_id,
                    context = %context,
                    "PluginUnloaded 回执通道关闭"
                );
            }
            Err(_) => {
                warn!(
                    plugin_id = %plugin_id,
                    context = %context,
                    "等待 PluginUnloaded 回执超时 ({:?})",
                    PLUGIN_UNLOAD_ACK_TIMEOUT
                );
            }
        }
    }

    /// 在 `PluginHostManager` 操作锁内停止/卸载插件，并按原子返回的移除结果广播 `PluginUnloaded` 并等待确认。
    ///
    /// 参数：`plugin_id` - 插件 ID；`delete_logs` - 是否删除诊断日志（仅显式卸载时删除）；`context` - 调用上下文标签。
    async fn teardown_and_emit(&self, plugin_id: &str, delete_logs: bool, context: &str) {
        let res = if delete_logs {
            self.host_manager().unload(plugin_id).await
        } else {
            self.host_manager().stop(plugin_id).await
        };
        match res {
            Ok(Some(adapters)) => {
                let bundle = plugin_registration_to_bundle(&adapters);
                self.emit_plugin_unloaded_and_wait(bundle, context).await;
            }
            Ok(None) => {}
            Err(e) => {
                error!("Teardown during {} failed: {}", context, e);
            }
        }
        self.invalidate_inspector(None);
    }

    /// 在 `PluginHostManager` 操作锁内卸载插件，并按原子返回的移除结果广播 `PluginUnloaded`。
    ///
    /// 参数：`plugin_id` - 插件 ID；`context` - 调用上下文标签（用于错误日志）。
    async fn unload_and_emit(&self, plugin_id: &str, context: &str) {
        self.teardown_and_emit(plugin_id, true, context).await;
    }

    /// 将第三方插件完成加载/组件发现后的组件 ID 列表通过 `SyncPluginConfig` 委派记录到配置离线索引。
    /// 参数：`plugin_id` - 插件 ID；`registration` - 加载或重启后得到的注册包。
    /// 返回：无。
    async fn record_loaded_components(&self, plugin_id: &str, registration: &PluginRegistration) {
        let component_ids = registration
            .components
            .iter()
            .map(|c| c.component_id().to_string())
            .collect();
        if let Err(e) = self
            .sync_plugin_config(PluginConfigOp::RecordComponents {
                plugin_id: plugin_id.to_string(),
                component_ids,
            })
            .await
        {
            warn!(
                plugin_id = %plugin_id,
                error = %e,
                "记录插件组件离线索引失败"
            );
        }
    }

    /// 加载单个第三方插件。
    ///
    /// 通过 PluginRuntimeEvent::PluginLoaded 广播通知 CM：
    /// CM 收到后注册 Configurable + 转发 ConfigEvent::PluginRegistered 到 SR。
    /// 崩溃即解注册回调（on_crash）在崩溃发生时以旧注册包解注册 CM/SR 并清理 HostApi。
    /// 成功时经 Host 发送 `plugin-installed` 与 `PluginStateChanged(Running, enabled)` 事件。
    async fn load_single_plugin(
        &self,
        plugin_dir: &Path,
        host: Arc<dyn Host>,
    ) -> Result<(), PluginManagerError> {
        self.load_single_plugin_inner(plugin_dir, host, true).await
    }

    /// 事务化加载单个第三方插件内部实现，可由调用方控制是否立即发出成功后的 `Running` 状态事件。
    /// 参数：`plugin_dir` - 插件目录；`host` - 宿主端口；`emit_running_state` - 加载成功后是否立即广播 `Running` 状态。
    /// 返回：加载结果；失败时始终发出 `(Error, false)` 状态事件并回滚。
    async fn load_single_plugin_inner(
        &self,
        plugin_dir: &Path,
        host: Arc<dyn Host>,
        emit_running_state: bool,
    ) -> Result<(), PluginManagerError> {
        let host_manager = self.host_manager();
        let host_api = self.host_api();

        let manifest_path = plugin_dir.join("manifest.toml");
        let manifest_bytes = std::fs::read_to_string(&manifest_path)
            .map_err(|e| PluginManagerError::Internal(format!("read manifest: {}", e)))?;
        let manifest: Manifest = toml::from_str(&manifest_bytes)
            .map_err(|e| PluginManagerError::Internal(format!("parse manifest: {}", e)))?;
        let plugin_id = manifest.plugin.id.clone();

        if host_manager.processes.contains_key(&plugin_id) {
            return Err(PluginManagerError::Internal(format!(
                "plugin-host load: {}",
                PluginLoadError::AlreadyLoaded(plugin_id)
            )));
        }

        let granted_permissions: HashSet<PluginPermission> =
            manifest.permissions.allow.iter().copied().collect();
        let handler: Arc<dyn HostCallHandler> = Arc::new(PluginHostCallHandler::new(
            host_api.clone(),
            plugin_id.clone(),
            manifest.plugin.name.clone(),
            Some(host.clone()),
            self.i18n_manager(),
            granted_permissions,
            self.snapshot_provider(),
        ));

        let on_restart = self.make_restart_callback(plugin_id.clone(), host.clone());
        let on_crash = self.make_crash_callback(plugin_id.clone(), host.clone());
        let before_restart = self.make_before_restart_callback();

        // HostApi 注册与失败回滚均在 plugin_op_lock 内经 prepare/release_host_handle 执行，
        // 不在锁外提前覆盖或清除 i18n 目录，避免并发崩溃/重载竞态。
        let registered = match host_manager
            .load(
                plugin_dir,
                handler,
                on_restart,
                on_crash,
                before_restart,
                0, // 初次加载，无先前重启记录
                &self.i18n_manager().current_language(),
            )
            .await
        {
            Ok(reg) => reg,
            Err(e) => {
                host.emit_plugin_state_changed(&plugin_id, PluginRuntimeState::Error, false);
                return Err(match e {
                    PluginLoadError::ComponentIdCollision { component_id, .. } => {
                        PluginManagerError::ComponentIdCollision(component_id)
                    }
                    other => PluginManagerError::Internal(format!("plugin-host load: {}", other)),
                });
            }
        };

        let (ack, ack_rx) = PluginLoadAck::pair();
        let bundle = plugin_registration_to_bundle(&registered);
        if let Err(e) = self
            .plugin_event_tx()
            .send(PluginRuntimeEvent::PluginLoaded {
                bundle,
                ack: Some(ack),
            })
        {
            let reason = format!("广播 PluginLoaded 失败（无 ConfigManager 监听）: {}", e);
            error!(plugin_id = %plugin_id, "{reason}");
            host_manager.rollback_failed_load(&plugin_id, &reason).await;
            host_api.unregister(&plugin_id);
            host.emit_plugin_state_changed(&plugin_id, PluginRuntimeState::Error, false);
            return Err(PluginManagerError::Internal(reason));
        }

        let failure_reason = match tokio::time::timeout(PLUGIN_TX_LOAD_TIMEOUT, ack_rx).await {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(msg))) => Some(msg),
            Ok(Err(_)) => Some("事务加载确认通道在回复前关闭".to_string()),
            Err(_) => Some(format!(
                "等待插件 {} 完成配置注册与 init 超时 ({:?})",
                plugin_id, PLUGIN_TX_LOAD_TIMEOUT
            )),
        };

        if let Some(reason) = failure_reason {
            error!(
                plugin_id = %plugin_id,
                reason = %reason,
                "插件事务化加载失败，经 PluginUnloaded 事件回滚配置组件"
            );
            let rollback_bundle = plugin_registration_to_bundle(&registered);
            self.emit_plugin_unloaded_and_wait(rollback_bundle, "load_rollback")
                .await;
            host_manager.rollback_failed_load(&plugin_id, &reason).await;
            host_api.unregister(&plugin_id);
            self.invalidate_inspector(Some(host.as_ref()));
            host.emit_plugin_state_changed(&plugin_id, PluginRuntimeState::Error, false);
            return Err(PluginManagerError::Internal(reason));
        }

        self.record_loaded_components(&plugin_id, &registered).await;

        // 先清除可能存在的旧 catalog 再注册当前插件目录的翻译资源
        self.i18n_manager().unregister_plugin_catalog(&plugin_id);
        self.i18n_manager()
            .register_plugin_catalog(&plugin_id, plugin_dir);

        check_panel_ui_contract(&plugin_id, &registered.metadata, &registered.manifest);

        info!("Loaded third-party plugin: {}", plugin_id);

        let enabled = !registered.components.is_empty()
            && if let Some(reader) = self.config_reader() {
                registered
                    .components
                    .iter()
                    .any(|c| reader.is_enabled(c.component_id()))
            } else {
                registered.components.iter().any(|c| c.default_enabled())
            };
        self.invalidate_inspector(Some(host.as_ref()));
        host.emit_plugin_installed(&plugin_id, &manifest.plugin.name, &manifest.plugin.version);
        if emit_running_state {
            host.emit_plugin_state_changed(&plugin_id, PluginRuntimeState::Running, enabled);
        }

        Ok(())
    }

    // ── 崩溃恢复 ───────────────────────────────────────────────

    /// 为崩溃恢复场景构建 restart 回调。
    ///
    /// 返回的闭包接收重启后的 `PluginRegistration` 并返回一个 future：
    /// 经 `PluginLoadAck` 事务屏障等待 `ConfigManager`/`SessionDispatcher` 完成配置注册与 `plugin/init`，
    /// 成功后再广播 `Running` 状态并返回 `Ok(())`；失败或超时时清理 `ConfigManager`/`i18n`/`HostApi`
    /// 并返回 `Err(reason)`，交由已持操作锁的 `handle_crash` 立即回滚新进程与重启上下文并广播 `Error`。
    /// 旧组件已在崩溃处理第一步经 on_crash 解注册，此处只注册新组件。
    fn make_restart_callback(&self, plugin_id: String, host: Arc<dyn Host>) -> RestartCallback {
        let tx = self.plugin_event_tx();
        let config_reader = self.config_reader();
        let host_api = self.host_api();
        let i18n = self.i18n_manager();
        let inspector_slot = Arc::clone(&self.inspector);

        Arc::new(move |new_adapters: PluginRegistration| {
            let tx = tx.clone();
            let config_reader = config_reader.clone();
            let host_api = host_api.clone();
            let i18n = i18n.clone();
            let inspector_slot = Arc::clone(&inspector_slot);
            let host = host.clone();
            let pid = plugin_id.clone();

            Box::pin(async move {
                let (ack, ack_rx) = PluginLoadAck::pair();
                let bundle = plugin_registration_to_bundle(&new_adapters);
                if let Err(e) = tx.send(PluginRuntimeEvent::PluginLoaded {
                    bundle,
                    ack: Some(ack),
                }) {
                    let reason = format!(
                        "广播崩溃重启 PluginLoaded 失败（无 ConfigManager 监听）: {}",
                        e
                    );
                    error!(plugin_id = %pid, "{reason}");
                    host_api.unregister(&pid);
                    return Err(reason);
                }

                let failure_reason =
                    match tokio::time::timeout(PLUGIN_TX_LOAD_TIMEOUT, ack_rx).await {
                        Ok(Ok(Ok(()))) => None,
                        Ok(Ok(Err(msg))) => Some(msg),
                        Ok(Err(_)) => Some("崩溃重启事务加载确认通道在回复前关闭".to_string()),
                        Err(_) => Some(format!(
                            "等待崩溃重启插件 {} 完成配置注册与 init 超时 ({:?})",
                            pid, PLUGIN_TX_LOAD_TIMEOUT
                        )),
                    };

                if let Some(reason) = failure_reason {
                    error!(
                        plugin_id = %pid,
                        reason = %reason,
                        "崩溃重启事务化加载失败，经 PluginUnloaded 事件回滚组件与宿主状态"
                    );
                    let rollback_bundle = plugin_registration_to_bundle(&new_adapters);
                    Self::send_unloaded_and_wait(&tx, rollback_bundle, "restart_rollback").await;
                    host_api.unregister(&pid);
                    return Err(reason);
                }

                let component_ids: Vec<String> = new_adapters
                    .components
                    .iter()
                    .map(|c| c.component_id().to_string())
                    .collect();
                if let Err(e) = Self::sync_plugin_config_with_tx(
                    &tx,
                    PluginConfigOp::RecordComponents {
                        plugin_id: pid.clone(),
                        component_ids,
                    },
                )
                .await
                {
                    warn!(plugin_id = %pid, error = %e, "崩溃重启后记录组件离线索引失败");
                }
                let enabled = if let Some(ref reader) = config_reader {
                    !new_adapters.components.is_empty()
                        && new_adapters
                            .components
                            .iter()
                            .any(|c| reader.is_enabled(c.component_id()))
                } else {
                    !new_adapters.components.is_empty()
                        && new_adapters.components.iter().any(|c| c.default_enabled())
                };
                i18n.unregister_plugin_catalog(&pid);
                i18n.register_plugin_catalog(&pid, &new_adapters.plugin_dir);
                if let Some(inspector) = inspector_slot.read().as_ref() {
                    inspector.invalidate_cache();
                }
                host.emit_inspector_state_updated();
                host.emit_plugin_state_changed(&pid, PluginRuntimeState::Running, enabled);
                info!(
                    "Restarted third-party plugin: {} (adapters re-registered)",
                    pid
                );
                Ok(())
            })
        })
    }

    /// 为崩溃恢复构建「崩溃即解注册」回调。
    ///
    /// 崩溃处理第一步以旧注册包调用：解注册 CM/SR 组件（PluginUnloaded 事件）
    /// 并清理 HostApi 句柄。无论后续重启成败，组件都不再残留。
    fn make_crash_callback(&self, plugin_id: String, host: Arc<dyn Host>) -> CrashCallback {
        let tx = self.plugin_event_tx();
        let host_api = self.host_api();
        let host_manager = self.host_manager();
        let i18n = self.i18n_manager();
        let inspector_slot = Arc::clone(&self.inspector);

        Arc::new(move |prev: PluginRegistration| {
            let bundle = plugin_registration_to_bundle(&prev);
            tx.send(PluginRuntimeEvent::PluginUnloaded { bundle, ack: None })
                .ok();
            host_api.unregister(&plugin_id);
            // 崩溃时同步最新语言到重启上下文：崩溃重启的 initialize 握手
            // 携带实时 locale（而非首次加载时的快照）。
            host_manager.update_locale(&plugin_id, &i18n.current_language());
            if let Some(inspector) = inspector_slot.read().as_ref() {
                inspector.invalidate_cache();
            }
            host.emit_inspector_state_updated();
            host.emit_plugin_state_changed(&plugin_id, PluginRuntimeState::Crashed, false);
            info!(
                "Plugin {} crashed — stale components unregistered",
                plugin_id
            );
        })
    }

    /// 构建崩溃重启前钩子：在重新拉起子进程前恢复 `HostApi` 注册，
    /// 确保新进程在握手与 `init` 阶段调用 `host/*` 时不再报 `"PluginHandle not found"`。
    fn make_before_restart_callback(&self) -> BeforeRestartCallback {
        let host_api = self.host_api();
        Arc::new(move |plugin_id: &str| {
            host_api.register(plugin_id, PluginSdkConfig::default());
        })
    }

    // ── 安装器（委托至 PluginInstaller） ────────────────────────────

    /// 返回一个临时安装器实例（创建轻量，每次从 PluginManager 的 plugins_dir 新鲜构造）。
    fn installer(&self) -> PluginInstaller {
        PluginInstaller::new(self.plugins_dir())
    }
}

/// 将 `PluginRegistration`（`hare-plugin-host` 远端适配器包）投影为脱离宿主适配器实现的 `PluginBundle`。
///
/// 参数：`reg` - 插件宿主管理器产出的组件注册包。
/// 返回：仅持有 `hare_plugin_api` trait 对象的 `PluginBundle`。
pub fn plugin_registration_to_bundle(reg: &PluginRegistration) -> PluginBundle {
    let mut configurables: Vec<Arc<dyn Configurable>> = Vec::with_capacity(reg.components.len());
    let mut data_sources = Vec::new();
    let mut action_executors = Vec::new();
    let mut search_engines = Vec::new();
    let mut score_boosters = Vec::new();
    let mut keyword_optimizers = Vec::new();
    let mut keyword_injectors = Vec::new();
    let mut plugins = Vec::new();

    for comp in &reg.components {
        configurables.push(comp.clone() as Arc<dyn Configurable>);
        if let Some(ds) = comp.clone().as_data_source() {
            data_sources.push(ds);
        }
        if let Some(ex) = comp.clone().as_action_executor() {
            action_executors.push(ex);
        }
        if let Some(engine) = comp.clone().as_search_engine() {
            search_engines.push(engine);
        }
        if let Some(booster) = comp.clone().as_score_booster() {
            score_boosters.push(booster);
        }
        if let Some(optimizer) = comp.clone().as_keyword_optimizer() {
            keyword_optimizers.push(optimizer);
        }
        if let Some(injector) = comp.clone().as_keyword_injector() {
            keyword_injectors.push(injector);
        }
        if let Some(plugin) = comp.clone().as_plugin() {
            plugins.push(plugin);
        }
    }

    PluginBundle {
        plugin_id: reg.plugin_id.clone(),
        metadata: reg.metadata.clone(),
        configurables,
        data_sources,
        action_executors,
        search_engines,
        score_boosters,
        keyword_optimizers,
        keyword_injectors,
        plugins,
        permissions: reg.manifest.permissions.allow.iter().copied().collect(),
    }
}

/// 从插件目录的 `manifest.toml` 读取合法清单中的 `plugin.id`（用于启动期跳过禁用插件判定）。
///
/// 参数：`plugin_dir` - 插件目录。
/// 返回：解析成功返回插件 ID，读取或解析失败返回 `None`（交由正常加载链路报错）。
fn read_manifest_plugin_id(plugin_dir: &Path) -> Option<String> {
    let manifest_bytes = std::fs::read_to_string(plugin_dir.join("manifest.toml")).ok()?;
    let manifest: Manifest = toml::from_str(&manifest_bytes).ok()?;
    Some(manifest.plugin.id)
}

/// 将安装器错误转换为 `PluginManagerError`，保留「已安装 / 缺清单 / 缺可执行文件 / 包校验失败」结构化语义供 UI 与 CLI 消费。
fn install_error_to_manager(e: InstallError) -> PluginManagerError {
    match e {
        InstallError::AlreadyInstalled(id) => PluginManagerError::AlreadyInstalled(id),
        InstallError::MissingManifest { source_kind } => {
            PluginManagerError::MissingManifest(source_kind)
        }
        InstallError::MissingExecutable { command } => {
            PluginManagerError::MissingExecutable { command }
        }
        InstallError::Manifest(msg) => PluginManagerError::InvalidPackage(msg),
        InstallError::Zip(err) => PluginManagerError::InvalidPackage(err.to_string()),
        InstallError::Io(err) => PluginManagerError::Internal(err.to_string()),
    }
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::ConfigManager;

    /// 测试用最小合法清单（[plugin] 必填字段 + components.provides）。
    const SAMPLE_MANIFEST: &str = r#"
[plugin]
id = "com.example.sample"
name = "Sample Plugin"
version = "1.2.3"
description = "未加载插件的列表测试"
author = "tester"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows"]
priority = 100

[components]
provides = ["data_source"]
"#;

    /// 准备一个 plugins 目录，内含「目录名异于插件 id」的已安装插件。
    fn manager_with_installed_plugin() -> (PluginManager, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let pm = PluginManager::new();
        pm.init_host_manager(dir.path(), HashSet::new());
        let plugin_dir = dir.path().join("plugins").join("manually-placed-dir");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("manifest.toml"), SAMPLE_MANIFEST).unwrap();
        (pm, dir)
    }

    /// 已安装但未加载的插件必须以 error 态出现在列表：安装事实来自磁盘清单，
    /// 若列表只取运行时注册，加载失败的插件就会从 UI 消失且无卸载入口。
    #[test]
    fn lists_installed_plugin_that_is_not_loaded() {
        let (pm, dir) = manager_with_installed_plugin();
        let cm = ConfigManager::new(dir.path().join("config"));

        let hm = pm.host_manager();
        // 快照在启动时扫描一次；测试在 init 之后才落盘目录，故显式刷新（与安装链路口径一致）。
        hm.refresh_installed();
        let installed = hm.installed_snapshot();
        assert_eq!(installed.len(), 1);
        let info = hm.to_info(
            &installed[0],
            |id| cm.is_enabled(id),
            |pid| cm.is_plugin_persisted_enabled(pid),
        );

        assert_eq!(info.plugin_id, "com.example.sample");
        assert_eq!(info.name, "Sample Plugin");
        assert_eq!(info.state, PluginRuntimeState::Error);
        assert!(info.component_ids.is_empty());
        assert!(!info.enabled);
    }

    /// 单插件解析以清单 id 为准（目录名可异于 id）；未安装返回 None。
    #[test]
    fn resolves_installed_plugin_by_manifest_id() {
        let (pm, _dir) = manager_with_installed_plugin();

        let hm = pm.host_manager();
        // 读接口不扫盘：先刷新安装快照（启动扫描发生在目录落盘之前）。
        hm.refresh_installed();
        let plugin = hm.installed("com.example.sample").unwrap();
        assert_eq!(plugin.metadata.id, "com.example.sample");
        assert_eq!(plugin.dir.file_name().unwrap(), "manually-placed-dir");
        assert!(hm.installed("com.example.other").is_none());
    }

    fn build_test_host_api() -> Arc<HostApi> {
        use hare_plugin_api::HostApiError;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::theme::{Theme, ThemeProvider};
        use hare_plugin_api::services::timer::TokioTimerManager;

        struct TestThemeProvider;
        impl ThemeProvider for TestThemeProvider {
            fn current_system_theme(&self) -> Result<Theme, HostApiError> {
                Ok(Theme::Light)
            }
        }

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        Arc::new(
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
                .expect("构建测试 HostApi 失败"),
        )
    }

    /// 卸载已停止/未加载的第三方插件时，必须同时彻底清理其在 hare_config.json 中的离线索引与组件配置。
    #[tokio::test]
    async fn uninstall_purges_stopped_plugin_config_from_storage() {
        use crate::core::config::store::ConfigStore;
        use crate::core::host::NoopHost;

        let (pm, dir) = manager_with_installed_plugin();
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("hare_config.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "version": "3",
                "components": {
                    "sample-comp": {
                        "enabled": false,
                        "settings": { "secret": "keep-until-uninstall" }
                    },
                    "builtin-keep": {
                        "enabled": true,
                        "settings": { "k": "v" }
                    }
                },
                "plugins": {
                    "com.example.sample": {
                        "enabled": false,
                        "componentIds": ["sample-comp"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let cm = Arc::new(ConfigManager::new(config_dir.clone()));
        cm.load_from_storage().await.unwrap();

        let (tx, bus_task) = cm.spawn_test_plugin_event_bus();
        pm.set_plugin_event_tx(tx);
        pm.set_host_api(build_test_host_api());
        pm.set_i18n_manager(I18nManager::load(dir.path().join("nonexistent-locales")));
        pm.set_config_reader(cm.clone());

        let host: Arc<dyn Host> = Arc::new(NoopHost::default());
        pm.uninstall("com.example.sample", host).await.unwrap();
        bus_task.abort();
        let _ = bus_task.await;

        assert!(
            !dir.path()
                .join("plugins")
                .join("manually-placed-dir")
                .exists(),
            "插件目录应被删除"
        );
        let disk = ConfigStore::new(config_dir).load().unwrap();
        assert!(
            !disk.plugins.contains_key("com.example.sample"),
            "卸载后 plugins 索引必须清理"
        );
        assert!(
            !disk.components.contains_key("sample-comp"),
            "卸载后停机插件的组件配置必须清理"
        );
        assert!(
            disk.components.contains_key("builtin-keep"),
            "其他组件配置不得受影响"
        );
    }

    fn build_test_registration(
        root: &Path,
        plugin_id: &str,
        component_id: &str,
    ) -> PluginRegistration {
        use hare_plugin_api::config::ComponentType;
        use hare_plugin_host::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
        use hare_plugin_host::client::JsonRpcClient;
        use hare_plugin_protocol::manifest::{Manifest, PluginSection};

        let (req_tx, _req_rx) = tokio::sync::mpsc::channel(4);
        let (notif_tx, _notif_rx) = tokio::sync::mpsc::channel(4);
        let (reader, writer) = tokio::io::duplex(64);
        let client =
            JsonRpcClient::new(tokio::io::BufReader::new(reader), writer, req_tx, notif_tx);
        let metadata = Arc::new(PluginMetadata {
            id: plugin_id.into(),
            name: "Loaded".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: vec![],
            trigger_description: None,
            supported_os: vec![],
            priority: 100,
            kind: PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: vec![],
        });
        let component = Arc::new(RemoteComponent::new(
            component_id.into(),
            "Loaded Comp".into(),
            String::new(),
            ComponentType::DataSource,
            50,
            client,
            vec![],
            serde_json::json!({}),
            vec![],
            true,
            RemoteComponentKind::DataSource,
        ));
        PluginRegistration {
            plugin_id: plugin_id.into(),
            plugin_dir: root.join("plugins").join(plugin_id),
            metadata,
            manifest: Manifest {
                plugin: PluginSection {
                    id: plugin_id.into(),
                    name: "Loaded".into(),
                    version: "1.0.0".into(),
                    protocol_version: None,
                    description: String::new(),
                    author: String::new(),
                    mode: Some(PluginMode::Inline),
                    hotkey: None,
                    trigger_keywords: Some(vec![]),
                    trigger_description: None,
                    supported_os: vec!["windows".into()],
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
            components: vec![component],
        }
    }

    /// 第三方插件完成加载/组件发现后，必须在 ConfigManager 中落盘记录离线 componentIds。
    #[tokio::test]
    async fn record_loaded_components_populates_offline_index() {
        use crate::core::config::store::ConfigStore;

        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let cm = Arc::new(ConfigManager::new(config_dir.clone()));
        cm.load_from_storage().await.unwrap();

        let (tx, bus_task) = cm.spawn_test_plugin_event_bus();
        let pm = PluginManager::new();
        pm.set_plugin_event_tx(tx);
        pm.set_config_reader(cm.clone());

        let registration =
            build_test_registration(dir.path(), "com.example.loaded", "loaded-comp-1");

        pm.record_loaded_components("com.example.loaded", &registration)
            .await;
        bus_task.abort();
        let _ = bus_task.await;

        let disk = ConfigStore::new(config_dir).load().unwrap();
        let entry = &disk.plugins["com.example.loaded"];
        assert!(entry.enabled);
        assert_eq!(entry.component_ids, vec!["loaded-comp-1"]);
    }

    /// `unload_and_emit` 仅当 `PluginHostManager::unload` 在 `op_lock` 内实际摘除已提交注册包时才广播 `PluginUnloaded`。
    #[tokio::test]
    async fn unload_and_emit_only_broadcasts_when_registration_removed() {
        use crate::core::config::event::create_plugin_event_bus;

        let dir = tempfile::tempdir().unwrap();
        let pm = PluginManager::new();
        let (tx, mut raw_rx) = create_plugin_event_bus(8);
        let (fwd_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let fwd_task = crate::runtime::spawn(async move {
            loop {
                match raw_rx.recv().await {
                    Ok(ev) => {
                        if let PluginRuntimeEvent::PluginUnloaded { ack: Some(ack), .. } = &ev {
                            ack.reply(Ok(()));
                        }
                        if fwd_tx.send(ev).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        pm.set_plugin_event_tx(tx);
        pm.init_host_manager(dir.path(), HashSet::new());

        let plugin_id = "com.example.atomic-unload";
        // 未提交任何注册包时，unload_and_emit 不得发出虚假的 PluginUnloaded
        pm.unload_and_emit(plugin_id, "test-empty").await;
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());

        // 模拟 op_lock 内已提交注册包（如刚执行完 on_restart），再调用 unload_and_emit 必须广播一次
        let registration = build_test_registration(dir.path(), plugin_id, "atomic-comp-1");
        pm.host_manager()
            .plugins
            .insert(plugin_id.to_string(), registration);

        pm.unload_and_emit(plugin_id, "test-present").await;
        match tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("应立即广播 PluginUnloaded")
            .expect("bus open")
        {
            PluginRuntimeEvent::PluginUnloaded { bundle, .. } => {
                assert_eq!(bundle.plugin_id, plugin_id)
            }
            other => panic!("期望 PluginUnloaded，实际: {:?}", other),
        }
        assert!(rx.try_recv().is_err(), "不得重复广播");
        fwd_task.abort();
        let _ = fwd_task.await;
    }

    /// 持久化禁用的第三方插件启动时跳过拉起子进程且列表呈现 Disabled 态；
    /// 禁用第三方 ActionExecutor 后立即从 get_actions 与 resolve/resolve_fallback 退场。
    #[tokio::test]
    async fn disabled_plugin_skips_boot_spawn_and_disabled_executor_is_unroutable() {
        use crate::core::config::event::{ConfigEvent, create_plugin_event_bus};
        use crate::core::host::NoopHost;
        use crate::plugin_framework::{ExecutorRegistry, PluginRegistry};
        use hare_plugin_api::config::{ComponentCore, ComponentType, SettingDefinition};
        use hare_plugin_api::services::IconRequest;
        use hare_plugin_api::services::parameter::types::ParameterSnapshot;
        use hare_plugin_api::{
            ActionExecutor, ExecutionContext, ExecutionError, ExecutionTarget, ResultAction,
            TargetType,
        };

        struct StubExecutor {
            core: ComponentCore,
        }
        impl Configurable for StubExecutor {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait::async_trait]
        impl ActionExecutor for StubExecutor {
            fn supported_target_types(&self) -> Vec<TargetType> {
                vec![TargetType::Path]
            }
            fn supported_actions(&self) -> Vec<ResultAction> {
                vec![ResultAction {
                    id: "ext_open".into(),
                    label: "Ext Open".into(),
                    icon: IconRequest::Path(String::new()),
                    is_default: false,
                    shortcut_key: String::new(),
                    enters_session: false,
                    keep_window_open: false,
                }]
            }
            async fn execute(
                &self,
                _ctx: &ExecutionContext,
                _action_id: &str,
            ) -> Result<(), ExecutionError> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        let plugin_dir = app_data.join("plugins").join("com.ext.disabled");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        // 故意指向不存在的可执行文件：若启动未跳过 spawn 将报错；跳过则无错误且进程表为空
        std::fs::write(
            plugin_dir.join("manifest.toml"),
            r#"
[plugin]
id = "com.ext.disabled"
name = "Disabled Ext"
version = "1.0.0"
description = "disabled boot skip"
author = "tester"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux", "macos"]
priority = 100

[runtime]
command = "./bin/never-spawned.exe"

[components]
provides = ["action_executor"]
"#,
        )
        .unwrap();

        let config_dir = app_data.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("hare_config.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "version": "3",
                "components": {},
                "plugins": {
                    "com.ext.disabled": {
                        "enabled": false,
                        "componentIds": ["ext.exec"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let cm = Arc::new(ConfigManager::new(config_dir));
        cm.load_from_storage().await.unwrap();

        let pm = PluginManager::new();
        let (tx, _rx) = create_plugin_event_bus(16);
        pm.set_plugin_event_tx(tx);
        pm.set_host_api(build_test_host_api());
        pm.set_i18n_manager(I18nManager::load(dir.path().join("nonexistent-locales")));
        pm.set_config_reader(cm.clone());
        pm.init_host_manager(&app_data, HashSet::new());

        let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
        dispatcher.set_config_reader(cm.clone());

        let host: Arc<dyn Host> = Arc::new(NoopHost::default());
        pm.load_all_third_party(host).await;

        assert!(
            !pm.host_manager().processes.contains_key("com.ext.disabled"),
            "已禁用插件在启动时不得拉起子进程"
        );
        let list = pm.list_plugins(&cm, &dispatcher);
        let entry = list
            .iter()
            .find(|p| p.plugin_id == "com.ext.disabled")
            .expect("已安装但禁用的插件必须出现在列表中");
        assert_eq!(entry.state, PluginRuntimeState::Disabled);
        assert!(!entry.enabled);

        // 2. ExecutorRegistry + SessionDispatcher::handle_config_event 禁控验证
        let exec = Arc::new(StubExecutor {
            core: ComponentCore::new(
                "ext.exec".into(),
                "Ext Exec".into(),
                String::new(),
                ComponentType::ActionExecutor,
                0,
            ),
        });
        let exec_ctx = ExecutionContext {
            target: ExecutionTarget::Path("C:\\tmp\\a.txt".into()),
            display_name: "a.txt".into(),
            user_args: Vec::new(),
            parameter_snapshot: ParameterSnapshot::empty(),
            locale: "en".into(),
        };

        let mut registry = ExecutorRegistry::new();
        registry.register(exec.clone()).unwrap();
        assert!(registry.resolve(&exec_ctx, "ext_open").is_ok());
        assert!(registry.resolve_fallback(&exec_ctx, "ext_open").is_ok());
        assert!(
            registry
                .get_actions(TargetType::Path)
                .iter()
                .any(|a| a.id == "ext_open")
        );

        registry.set_enabled("ext.exec", false);
        assert!(matches!(
            registry.resolve(&exec_ctx, "ext_open"),
            Err(ExecutionError::UnsupportedAction(TargetType::Path, ref id)) if id == "ext_open"
        ));
        assert!(matches!(
            registry.resolve_fallback(&exec_ctx, "ext_open"),
            Err(ExecutionError::UnsupportedAction(TargetType::Path, ref id)) if id == "ext_open"
        ));
        assert!(
            !registry
                .get_actions(TargetType::Path)
                .iter()
                .any(|a| a.id == "ext_open")
        );

        registry.set_enabled("ext.exec", true);
        assert!(registry.resolve(&exec_ctx, "ext_open").is_ok());

        // 经 SessionDispatcher::handle_config_event 传播 ActionExecutor 的 EnabledChanged
        use crate::plugin_framework::{ConfirmRequest, SearchPipeline, SessionDispatcherError};
        use hare_plugin_api::{CachedCandidateData, Query, QueryResponse, SearchCandidate};

        dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
        let mut cache = CachedCandidateData::new();
        cache.add_candidate(SearchCandidate {
            id: 0,
            name: "a.txt".into(),
            icon: IconRequest::Path(String::new()),
            target: ExecutionTarget::Path("C:\\tmp\\a.txt".into()),
            keywords: vec!["a.txt".into()],
            bias: 0.0,
            trigger_keywords: Vec::new(),
        });
        dispatcher.set_cached_candidates(cache);
        dispatcher.register_executor(exec);

        let q = Query {
            id: "q1".into(),
            raw_query: "a.txt".into(),
            search_term: "a.txt".into(),
            confirm: false,
            is_paste: false,
        };
        let routed_before = dispatcher.route_query_ui("q1", &q).await.unwrap();
        let QueryResponse::List { results } = &routed_before.response else {
            panic!("预期返回候选列表");
        };
        assert!(results[0].actions.iter().any(|a| a.id == "ext_open"));
        dispatcher
            .route_confirm(
                "c1",
                ConfirmRequest::Candidate {
                    candidate_id: results[0].id,
                    action_id: "ext_open".into(),
                    query_text: "a.txt".into(),
                    user_args: Vec::new(),
                    generation: routed_before.generation,
                    candidate_generation: 0,
                },
            )
            .await
            .expect("启用时确认应路由到执行器");

        dispatcher
            .handle_config_event(&ConfigEvent::EnabledChanged {
                component_id: "ext.exec".into(),
                component_type: ComponentType::ActionExecutor,
                enabled: false,
            })
            .await;

        let routed_after = dispatcher.route_query_ui("q2", &q).await.unwrap();
        let QueryResponse::List {
            results: after_results,
        } = &routed_after.response
        else {
            panic!("预期返回候选列表");
        };
        assert!(!after_results[0].actions.iter().any(|a| a.id == "ext_open"));
        let err = dispatcher
            .route_confirm(
                "c2",
                ConfirmRequest::Candidate {
                    candidate_id: after_results[0].id,
                    action_id: "ext_open".into(),
                    query_text: "a.txt".into(),
                    user_args: Vec::new(),
                    generation: routed_after.generation,
                    candidate_generation: 0,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, SessionDispatcherError::ExecutionError(ref msg) if msg.contains("Unsupported action")),
            "禁用 ActionExecutor 后确认执行应返回 UnsupportedAction: {err}"
        );
    }

    /// 验证 `set_third_party_enabled` 在禁用、按需启用失败与空组件占位路径下均准确发出权威状态事件，
    /// 不泄漏过时的 `(Running, false)` 事件。
    #[tokio::test]
    async fn set_third_party_enabled_emits_state_events_accurately() {
        use crate::core::host::NoopHost;
        use parking_lot::Mutex;

        struct RecordingStateHost {
            inner: NoopHost,
            states: Mutex<Vec<(String, PluginRuntimeState, bool)>>,
        }

        impl RecordingStateHost {
            fn new() -> Self {
                Self {
                    inner: NoopHost::default(),
                    states: Mutex::new(Vec::new()),
                }
            }

            fn take_states(&self) -> Vec<(String, PluginRuntimeState, bool)> {
                std::mem::take(&mut *self.states.lock())
            }
        }

        impl Host for RecordingStateHost {
            fn hide_main_window(&self) {
                self.inner.hide_main_window();
            }
            fn show_main_window(&self) {
                self.inner.show_main_window();
            }
            fn is_main_window_visible(&self) -> bool {
                self.inner.is_main_window_visible()
            }
            fn set_main_window_position(&self, x: i32, y: i32) {
                self.inner.set_main_window_position(x, y);
            }
            fn main_window_position(&self) -> Option<(i32, i32)> {
                self.inner.main_window_position()
            }
            fn monitor_info(&self) -> Vec<hare_plugin_api::services::window::MonitorInfo> {
                self.inner.monitor_info()
            }
            fn show_settings_target(&self, target: crate::core::host::SettingsNavigationTarget) {
                self.inner.show_settings_target(target);
            }
            fn hide_settings_window(&self) {
                self.inner.hide_settings_window();
            }
            fn set_settings_window_title(&self, title: &str) {
                self.inner.set_settings_window_title(title);
            }
            fn notify(&self, title: &str, body: &str) {
                self.inner.notify(title, body);
            }
            fn exit(&self) {
                self.inner.exit();
            }
            fn emit_session_state(&self, event: crate::core::session_state::SessionStateEvent) {
                self.inner.emit_session_state(event);
            }
            fn emit_candidates_ready(&self) {
                self.inner.emit_candidates_ready();
            }
            fn emit_config_changed(&self, config_component_id: &str, component_type: &str) {
                self.inner
                    .emit_config_changed(config_component_id, component_type);
            }
            fn emit_inspector_state_updated(&self) {
                self.inner.emit_inspector_state_updated();
            }
            fn emit_icon_updated(
                &self,
                candidate_generation: u64,
                id: hare_plugin_api::CandidateId,
                icon: &str,
            ) {
                self.inner.emit_icon_updated(candidate_generation, id, icon);
            }
            fn emit_plugin_installed(&self, plugin_id: &str, name: &str, version: &str) {
                self.inner.emit_plugin_installed(plugin_id, name, version);
            }
            fn emit_plugin_uninstalled(&self, plugin_id: &str) {
                self.inner.emit_plugin_uninstalled(plugin_id);
            }
            fn emit_plugin_state_changed(
                &self,
                plugin_id: &str,
                state: PluginRuntimeState,
                enabled: bool,
            ) {
                self.states
                    .lock()
                    .push((plugin_id.to_string(), state, enabled));
            }
            fn emit_update_state_changed(&self) {
                self.inner.emit_update_state_changed();
            }
            fn tray_set_visible(&self, visible: bool) {
                self.inner.tray_set_visible(visible);
            }
            fn tray_update_language(&self) {
                self.inner.tray_update_language();
            }
            fn tray_set_game_mode(&self, checked: bool) {
                self.inner.tray_set_game_mode(checked);
            }
            fn tray_set_update_available(&self, version: Option<&str>) {
                self.inner.tray_set_update_available(version);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        let plugin_id = "com.example.state-events";
        let plugin_dir = app_data.join("plugins").join(plugin_id);
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("manifest.toml"),
            format!(
                r#"
[plugin]
id = "{plugin_id}"
name = "State Events Probe"
version = "1.0.0"
description = "state event probe"
author = "tester"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux", "macos"]
priority = 100

[runtime]
command = "./bin/nonexistent.exe"

[components]
provides = ["plugin"]
"#
            ),
        )
        .unwrap();

        let cm = Arc::new(ConfigManager::new(app_data.join("config")));
        cm.load_from_storage().await.unwrap();

        let pm = PluginManager::new();
        let (tx, bus_task) = cm.spawn_test_plugin_event_bus();
        pm.set_plugin_event_tx(tx);
        pm.set_host_api(build_test_host_api());
        pm.set_i18n_manager(I18nManager::load(dir.path().join("nonexistent-locales")));
        pm.set_config_reader(cm.clone());
        pm.init_host_manager(&app_data, HashSet::new());

        let host = Arc::new(RecordingStateHost::new());

        // 1. 禁用发出权威 (Disabled, false) 事件
        pm.set_third_party_enabled(plugin_id, false, host.clone())
            .await
            .expect("disable should succeed");
        assert_eq!(
            host.take_states(),
            vec![(plugin_id.to_string(), PluginRuntimeState::Disabled, false)]
        );

        // 2. 启用且按需启动失败时，仅发出 (Error, false)，不发出 Running 事件
        let err = pm
            .set_third_party_enabled(plugin_id, true, host.clone())
            .await;
        assert!(err.is_err(), "可执行文件缺失时按需启用必须失败");
        assert_eq!(
            host.take_states(),
            vec![(plugin_id.to_string(), PluginRuntimeState::Error, false)]
        );

        // 3. 全部组件此前处于禁用态时，重新启用必须恢复组件并仅发出权威 (Running, true) 事件
        struct ProbeConfigurable {
            core: hare_plugin_api::config::ComponentCore,
        }

        #[async_trait::async_trait]
        impl hare_plugin_api::config::Configurable for ProbeConfigurable {
            fn core(&self) -> &hare_plugin_api::config::ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<hare_plugin_api::config::SettingDefinition> {
                Vec::new()
            }
        }

        let comp_id = "state-events-probe-ds";
        cm.register(Arc::new(ProbeConfigurable {
            core: hare_plugin_api::config::ComponentCore::new(
                comp_id.to_string(),
                "Probe Component".to_string(),
                "state event restore probe".to_string(),
                hare_plugin_api::config::ComponentType::DataSource,
                100,
            ),
        }))
        .await
        .expect("register probe component");
        cm.set_enabled(comp_id, false)
            .expect("disable probe component");
        assert!(!cm.is_enabled(comp_id));

        let manifest: Manifest =
            toml::from_str(&std::fs::read_to_string(plugin_dir.join("manifest.toml")).unwrap())
                .unwrap();
        let (duplex_a, _duplex_b) = tokio::io::duplex(64);
        let (read_half, write_half) = tokio::io::split(duplex_a);
        let (req_tx, _req_rx) = tokio::sync::mpsc::channel(4);
        let (notif_tx, _notif_rx) = tokio::sync::mpsc::channel(4);
        let client = hare_plugin_host::client::JsonRpcClient::new(
            tokio::io::BufReader::new(read_half),
            write_half,
            req_tx,
            notif_tx,
        );
        let remote_comp = Arc::new(
            hare_plugin_host::adapter::remote_component::RemoteComponent::new(
                comp_id.to_string(),
                "Probe Component".to_string(),
                "state event restore probe".to_string(),
                hare_plugin_api::config::ComponentType::DataSource,
                100,
                client,
                Vec::new(),
                serde_json::json!({}),
                Vec::new(),
                true,
                hare_plugin_host::adapter::remote_component::RemoteComponentKind::DataSource,
            ),
        );
        let metadata = Arc::new(hare_plugin_api::PluginMetadata {
            id: plugin_id.to_string(),
            name: manifest.plugin.name.clone(),
            version: manifest.plugin.version.clone(),
            description: manifest.plugin.description.clone(),
            author: manifest.plugin.author.clone(),
            trigger_keywords: manifest.plugin.trigger_keywords.clone().unwrap_or_default(),
            trigger_description: manifest.plugin.trigger_description.clone(),
            supported_os: manifest.plugin.supported_os.clone(),
            priority: manifest.plugin.priority.unwrap_or(100),
            kind: hare_plugin_api::PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: manifest.plugin.mode.unwrap_or_default(),
            match_rules: Vec::new(),
        });
        pm.host_manager().plugins.insert(
            plugin_id.to_string(),
            hare_plugin_host::manager::PluginRegistration {
                plugin_id: plugin_id.to_string(),
                manifest,
                plugin_dir: plugin_dir.clone(),
                metadata,
                components: vec![remote_comp],
            },
        );

        pm.set_third_party_enabled(plugin_id, true, host.clone())
            .await
            .expect("re-enable with all-disabled components should succeed");
        assert!(
            cm.is_enabled(comp_id),
            "重新启用整包时必须恢复此前全部禁用的非冲突组件"
        );
        assert_eq!(
            host.take_states(),
            vec![(plugin_id.to_string(), PluginRuntimeState::Running, true)]
        );
        bus_task.abort();
        let _ = bus_task.await;
    }

    /// 验证 `reload` 在目标插件处于持久化 `Disabled` 态且重载加载失败时：
    /// 保留原有持久化禁用态（不发生 `enabled = true` 漂移），记录错误诊断并向宿主报告 `Error` 态事件。
    #[tokio::test]
    async fn reload_on_disabled_plugin_preserves_disabled_state_on_load_failure() {
        use crate::core::config::store::ConfigStore;
        use crate::core::host::NoopHost;

        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        let config_dir = app_data.join("config");
        let plugin_id = "com.example.reload-disabled";
        let plugin_dir = app_data.join("plugins").join(plugin_id);
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("manifest.toml"),
            format!(
                r#"
[plugin]
id = "{plugin_id}"
name = "Reload Disabled Probe"
version = "1.0.0"
description = "reload disabled consistency test"
author = "tester"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux", "macos"]
priority = 100

[runtime]
command = "./bin/nonexistent.exe"

[components]
provides = ["plugin"]
"#
            ),
        )
        .unwrap();

        let cm = Arc::new(ConfigManager::new(config_dir.clone()));
        cm.load_from_storage().await.unwrap();

        let pm = PluginManager::new();
        let (tx, bus_task) = cm.spawn_test_plugin_event_bus();
        pm.set_plugin_event_tx(tx);
        pm.set_host_api(build_test_host_api());
        pm.set_i18n_manager(I18nManager::load(dir.path().join("nonexistent-locales")));
        pm.set_config_reader(cm.clone());
        pm.init_host_manager(&app_data, HashSet::new());

        let host: Arc<dyn Host> = Arc::new(NoopHost::default());
        pm.set_third_party_enabled(plugin_id, false, host.clone())
            .await
            .expect("disable should succeed");
        assert!(!cm.is_plugin_persisted_enabled(plugin_id));

        let err = pm.reload(plugin_id, host).await;
        assert!(err.is_err(), "可执行文件缺失时 reload 必须返回 Err");
        assert!(
            !cm.is_plugin_persisted_enabled(plugin_id),
            "禁用插件重载失败时不得把持久化启用态改写为 true"
        );
        let disk = ConfigStore::new(config_dir).load().unwrap();
        assert!(
            !disk.plugins[plugin_id].enabled,
            "磁盘上的 plugins[id].enabled 必须保持 false"
        );
        let hm = pm.host_manager();
        let installed = hm.installed(plugin_id).unwrap();
        let info = hm.to_info(
            &installed,
            |id| cm.is_enabled(id),
            |pid| cm.is_plugin_persisted_enabled(pid),
        );
        assert_eq!(info.state, PluginRuntimeState::Disabled);
        assert!(pm.last_error(plugin_id).is_some(), "应记录加载失败诊断原因");
        bus_task.abort();
        let _ = bus_task.await;
    }

    /// 验证 `PluginManager` 在崩溃回调与卸载/重载链路中自动触发已绑定 `Inspector::invalidate_cache()`。
    #[tokio::test]
    async fn plugin_manager_lifecycle_events_invalidate_attached_inspector() {
        use crate::core::config::event::create_plugin_event_bus;
        use crate::core::host::NoopHost;

        let dir = tempfile::tempdir().unwrap();
        let cm = Arc::new(ConfigManager::new(dir.path().join("config")));
        let pm = PluginManager::new();
        let (tx, _rx) = create_plugin_event_bus(8);
        pm.set_plugin_event_tx(tx);
        pm.set_host_api(build_test_host_api());
        pm.set_i18n_manager(I18nManager::load(dir.path().join("locales")));
        pm.set_config_reader(cm.clone());
        pm.init_host_manager(dir.path(), HashSet::new());

        let inspector = Arc::new(Inspector::new(16));
        pm.set_inspector(Some(inspector.clone()));

        let initial = inspector.snapshot(&cm);
        assert!(initial.registered_plugins.is_empty());

        // 模拟动态新组件注册到 ConfigManager（未失效前命中缓存仍为空）
        struct DummyComp(hare_plugin_api::config::ComponentCore);
        #[async_trait::async_trait]
        impl Configurable for DummyComp {
            fn core(&self) -> &hare_plugin_api::config::ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<hare_plugin_api::config::SettingDefinition> {
                Vec::new()
            }
        }
        cm.register(Arc::new(DummyComp(
            hare_plugin_api::config::ComponentCore::new(
                "com.example.dynamic".into(),
                "Dynamic".into(),
                String::new(),
                hare_plugin_api::config::ComponentType::Plugin,
                100,
            ),
        )))
        .await
        .unwrap();
        assert!(inspector.snapshot(&cm).registered_plugins.is_empty());

        // 触发卸载收敛逻辑，应主动失效缓存使新快照立即可见
        let host: Arc<dyn Host> = Arc::new(NoopHost::default());
        pm.teardown_and_emit("com.example.dynamic", false, "test")
            .await;
        let after_teardown = inspector.snapshot(&cm);
        assert_eq!(after_teardown.registered_plugins.len(), 1);

        // 再次注册新组件，通过崩溃回调触发失效
        cm.register(Arc::new(DummyComp(
            hare_plugin_api::config::ComponentCore::new(
                "com.example.crashed".into(),
                "Crashed".into(),
                String::new(),
                hare_plugin_api::config::ComponentType::Plugin,
                101,
            ),
        )))
        .await
        .unwrap();
        assert_eq!(inspector.snapshot(&cm).registered_plugins.len(), 1);

        let crash_cb = pm.make_crash_callback("com.example.crashed".into(), host);
        let reg = PluginRegistration {
            plugin_id: "com.example.crashed".into(),
            metadata: Arc::new(PluginMetadata {
                id: "com.example.crashed".into(),
                name: "Crashed".into(),
                version: "1.0.0".into(),
                description: String::new(),
                author: String::new(),
                trigger_keywords: Vec::new(),
                trigger_description: None,
                supported_os: vec!["windows".into()],
                priority: 100,
                kind: PluginKind::ThirdParty,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            }),
            manifest: toml::from_str(
                r#"
[plugin]
id = "com.example.crashed"
name = "Crashed"
version = "1.0.0"
description = ""
author = ""
mode = "inline"
triggerKeywords = []
supportedOs = ["windows"]
priority = 100
[runtime]
command = "./bin/c.exe"
[components]
provides = ["plugin"]
"#,
            )
            .unwrap(),
            plugin_dir: dir.path().to_path_buf(),
            components: Vec::new(),
        };
        crash_cb(reg);
        let after_crash = inspector.snapshot(&cm);
        assert_eq!(after_crash.registered_plugins.len(), 2);
    }

    /// 验证 `plugin_registration_to_bundle` 将 7 类 `RemoteComponent` 精确投影到对应 trait 集合，
    /// 同时完整保留 `plugin_id`、`metadata` 与 `configurables`。
    #[tokio::test]
    async fn plugin_registration_to_bundle_projects_all_component_kinds() {
        use hare_plugin_api::PanelInteraction;
        use hare_plugin_api::config::ComponentType;
        use hare_plugin_host::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
        use hare_plugin_host::client::JsonRpcClient;
        use hare_plugin_protocol::manifest::{Manifest, PluginSection};
        use hare_plugin_protocol::messages::KeywordOptimizerInfo;

        let (req_tx, _req_rx) = tokio::sync::mpsc::channel(4);
        let (notif_tx, _notif_rx) = tokio::sync::mpsc::channel(4);
        let (reader, writer) = tokio::io::duplex(64);
        let client =
            JsonRpcClient::new(tokio::io::BufReader::new(reader), writer, req_tx, notif_tx);

        let metadata = Arc::new(PluginMetadata {
            id: "com.example.all-kinds".into(),
            name: "All Kinds".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: vec![],
            trigger_description: None,
            supported_os: vec!["windows".into()],
            priority: 100,
            kind: PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: vec![],
        });

        let make_comp = |id: &str, ctype: ComponentType, kind: RemoteComponentKind| {
            Arc::new(RemoteComponent::new(
                id.into(),
                id.into(),
                String::new(),
                ctype,
                10,
                client.clone(),
                vec![],
                serde_json::json!({}),
                vec![],
                true,
                kind,
            ))
        };

        let reg = PluginRegistration {
            plugin_id: "com.example.all-kinds".into(),
            plugin_dir: PathBuf::from("com.example.all-kinds"),
            metadata: metadata.clone(),
            manifest: Manifest {
                plugin: PluginSection {
                    id: "com.example.all-kinds".into(),
                    name: "All Kinds".into(),
                    version: "1.0.0".into(),
                    protocol_version: None,
                    description: String::new(),
                    author: String::new(),
                    mode: Some(PluginMode::Inline),
                    hotkey: None,
                    trigger_keywords: Some(vec![]),
                    trigger_description: None,
                    supported_os: vec!["windows".into()],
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
            components: vec![
                make_comp(
                    "c.ds",
                    ComponentType::DataSource,
                    RemoteComponentKind::DataSource,
                ),
                make_comp(
                    "c.exec",
                    ComponentType::ActionExecutor,
                    RemoteComponentKind::ActionExecutor {
                        target_types: vec![],
                        result_actions: vec![],
                    },
                ),
                make_comp(
                    "c.eng",
                    ComponentType::SearchEngine,
                    RemoteComponentKind::SearchEngine,
                ),
                make_comp(
                    "c.boost",
                    ComponentType::ScoreBooster,
                    RemoteComponentKind::ScoreBooster,
                ),
                make_comp(
                    "c.opt",
                    ComponentType::KeywordOptimizer,
                    RemoteComponentKind::KeywordOptimizer {
                        info: parking_lot::RwLock::new(KeywordOptimizerInfo::fallback(10)),
                    },
                ),
                make_comp(
                    "c.inj",
                    ComponentType::KeywordInjector,
                    RemoteComponentKind::KeywordInjector,
                ),
                make_comp(
                    "c.plug",
                    ComponentType::Plugin,
                    RemoteComponentKind::Plugin {
                        metadata: metadata.clone(),
                        interaction_policy: parking_lot::RwLock::new(PanelInteraction::default()),
                    },
                ),
            ],
        };

        let bundle = plugin_registration_to_bundle(&reg);
        assert_eq!(bundle.plugin_id, "com.example.all-kinds");
        assert!(Arc::ptr_eq(&bundle.metadata, &metadata));
        assert_eq!(bundle.configurables.len(), 7);
        assert_eq!(bundle.data_sources.len(), 1);
        assert_eq!(bundle.data_sources[0].component_id(), "c.ds");
        assert_eq!(bundle.action_executors.len(), 1);
        assert_eq!(bundle.action_executors[0].component_id(), "c.exec");
        assert_eq!(bundle.search_engines.len(), 1);
        assert_eq!(bundle.search_engines[0].component_id(), "c.eng");
        assert_eq!(bundle.score_boosters.len(), 1);
        assert_eq!(bundle.score_boosters[0].component_id(), "c.boost");
        assert_eq!(bundle.keyword_optimizers.len(), 1);
        assert_eq!(bundle.keyword_optimizers[0].component_id(), "c.opt");
        assert_eq!(bundle.keyword_injectors.len(), 1);
        assert_eq!(bundle.keyword_injectors[0].component_id(), "c.inj");
        assert_eq!(bundle.plugins.len(), 1);
        assert_eq!(bundle.plugins[0].component_id(), "c.plug");
    }

    /// 模拟 `Plugin::init` 返回 `Err` 时：`SessionDispatcher` 在 `ConfigEvent` 循环内仅回复
    /// `ack.reply(Err)`，不直接写 `ConfigManager`；随后 `PluginManager` 向独立的 `PluginRuntimeEvent`
    /// 循环发送 `PluginUnloaded { bundle, ack: Some(op_ack) }` 并在 2s 内完成 CM 与 SD 双端组件清空，
    /// 零死锁、零残留。
    #[tokio::test]
    async fn plugin_init_failure_rolls_back_cm_and_sd_without_deadlock_or_direct_cm_write() {
        use crate::core::config::ConfigReader;
        use crate::core::config::event::{PluginOpAck, create_plugin_event_bus};
        use crate::plugin_framework::PluginRegistry;
        use hare_plugin_api::PanelInteraction;
        use hare_plugin_api::config::ComponentType;
        use hare_plugin_host::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
        use hare_plugin_host::client::JsonRpcClient;
        use hare_plugin_protocol::error::JsonRpcError;
        use hare_plugin_protocol::manifest::{Manifest, PluginSection};
        use hare_plugin_protocol::methods::plugin as plugin_methods;

        let dir = tempfile::tempdir().unwrap();
        let cm = Arc::new(ConfigManager::new(dir.path().join("config")));
        let sd = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
        sd.set_config_reader(cm.clone());

        let (plugin_tx, mut plugin_rx) = create_plugin_event_bus(32);

        // 两个分离的事件消费循环（与 kernel::init 一致，保证事务回执零死锁）
        let cm_task = crate::runtime::spawn({
            let cm = cm.clone();
            async move {
                loop {
                    match plugin_rx.recv().await {
                        Ok(ev) => cm.handle_plugin_event(&ev).await,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        });
        let sd_task = crate::runtime::spawn({
            let sd = sd.clone();
            let mut cfg_rx = cm.event_sender().subscribe();
            async move {
                loop {
                    match cfg_rx.recv().await {
                        Ok(ev) => sd.handle_config_event(&ev).await,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        });

        // 模拟远端进程：plugin/init 返回 Err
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

        let plugin_id = "com.ext.p4rollback";
        let metadata = Arc::new(PluginMetadata {
            id: plugin_id.into(),
            name: "P4 Rollback".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: vec!["p4rb".into()],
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
            "ext.p4rb.plugin".into(),
            "P4 RB Plugin".into(),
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
            "ext.p4rb.ds".into(),
            "P4 RB DS".into(),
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
        let reg = PluginRegistration {
            plugin_id: plugin_id.into(),
            manifest: Manifest {
                plugin: PluginSection {
                    id: plugin_id.into(),
                    name: "P4 Rollback".into(),
                    version: "1.0.0".into(),
                    protocol_version: None,
                    description: String::new(),
                    author: String::new(),
                    mode: Some(PluginMode::Inline),
                    hotkey: None,
                    trigger_keywords: Some(vec!["p4rb".into()]),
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
            plugin_dir: dir.path().join(plugin_id),
            metadata,
            components: vec![plugin_comp, ds_comp],
        };

        let bundle = plugin_registration_to_bundle(&reg);
        let (load_ack, load_ack_rx) = PluginLoadAck::pair();
        plugin_tx
            .send(PluginRuntimeEvent::PluginLoaded {
                bundle: bundle.clone(),
                ack: Some(load_ack),
            })
            .unwrap();

        let load_res = tokio::time::timeout(Duration::from_secs(2), load_ack_rx)
            .await
            .expect("等待 PluginLoaded 回执不得超时")
            .expect("ack 通道不得关闭");
        assert!(load_res.is_err(), "init 失败时 PluginLoaded 必须回执 Err");

        // 关键不变量：SessionDispatcher 在 ConfigEvent 循环内不得直接写/注销 ConfigManager
        assert!(
            cm.find_configurable("ext.p4rb.plugin").is_some()
                && cm.find_configurable("ext.p4rb.ds").is_some(),
            "SD 回复 Err 时不得直接写入/注销 ConfigManager"
        );
        assert!(sd.plugin_registry().get(plugin_id).is_none());
        assert!(!sd.is_plugin_enabled(plugin_id));

        // PluginManager 发送 PluginUnloaded { bundle, ack: Some(op_ack) } 到独立 PluginRuntimeEvent 循环并在 2s 内完成双端回滚
        let (op_ack, op_ack_rx) = PluginOpAck::pair();
        plugin_tx
            .send(PluginRuntimeEvent::PluginUnloaded {
                bundle,
                ack: Some(op_ack),
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), op_ack_rx)
            .await
            .expect("PluginUnloaded 事务回滚必须在 2s 内完成，不得死锁")
            .expect("op_ack 通道不得关闭")
            .expect("PluginUnloaded 回执应返回 Ok(())");

        // 等待 ConfigEvent 循环消费 PluginUnregistered（最多 1s）
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let reader: &dyn ConfigReader = &*cm;
                let has_cm = reader.find_configurable("ext.p4rb.plugin").is_some()
                    || reader.find_configurable("ext.p4rb.ds").is_some();
                let has_sd = sd.plugin_registry().get(plugin_id).is_some()
                    || sd.is_plugin_enabled(plugin_id);
                if !has_cm && !has_sd {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("CM 与 SD 双端组件必须在超时内全部清空，零残留");

        cm_task.abort();
        sd_task.abort();
        let _ = cm_task.await;
        let _ = sd_task.await;
    }

    #[test]
    fn inspect_package_preserves_structured_package_error_variants() {
        use std::io::Write as _;

        let (pm, dir) = manager_with_installed_plugin();

        // 1. 缺 manifest.toml 的目录 → MissingManifest（而非 Internal）
        let empty_dir = dir.path().join("no-manifest-dir");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let err = pm.inspect_package(&empty_dir).unwrap_err();
        assert!(
            matches!(err, PluginManagerError::MissingManifest(_)),
            "expected MissingManifest, got: {err:?}"
        );

        // 2. 缺可执行文件的 zip → MissingExecutable（而非 Internal）
        let zip_path = dir.path().join("missing-bin.zip");
        {
            let f = std::fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("manifest.toml", opts).unwrap();
            zw.write_all(
                br#"
[plugin]
id = "com.example.nobin"
name = "No Bin"
version = "0.1.0"
protocolVersion = "3.0"
description = "missing exe"
author = "tester"
supportedOs = ["windows", "linux", "macos"]

[runtime]
command = "./bin/no-bin.exe"

[components]
provides = ["data_source"]
"#,
            )
            .unwrap();
            zw.finish().unwrap();
        }
        let err = pm.inspect_package(&zip_path).unwrap_err();
        assert!(
            matches!(
                &err,
                PluginManagerError::MissingExecutable { command } if command == "./bin/no-bin.exe"
            ),
            "expected MissingExecutable, got: {err:?}"
        );

        // 3. 损坏 zip 文件 → InvalidPackage（而非 Internal）
        let bad_zip = dir.path().join("corrupt.zip");
        std::fs::write(&bad_zip, b"not-a-zip").unwrap();
        let err = pm.inspect_package(&bad_zip).unwrap_err();
        assert!(
            matches!(err, PluginManagerError::InvalidPackage(_)),
            "expected InvalidPackage, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn lifecycle_lock_serializes_same_plugin_and_allows_distinct_plugins() {
        let pm = PluginManager::new();
        let lock_a1 = pm.lifecycle_lock("com.example.a");
        let lock_a2 = pm.lifecycle_lock("com.example.a");
        let lock_b = pm.lifecycle_lock("com.example.b");

        assert!(Arc::ptr_eq(&lock_a1, &lock_a2));
        assert!(!Arc::ptr_eq(&lock_a1, &lock_b));

        let guard_a = lock_a1.lock().await;
        assert!(
            lock_a2.try_lock().is_err(),
            "同 plugin_id 的并发操作必须被 lifecycle_lock 串行化"
        );
        assert!(
            lock_b.try_lock().is_ok(),
            "不同 plugin_id 应持有独立锁互不阻塞"
        );
        drop(guard_a);
        assert!(lock_a2.try_lock().is_ok());
    }

    #[tokio::test]
    async fn uninstall_offloads_runtime_state_flusher_to_blocking_pool() {
        use crate::core::host::NoopHost;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (pm, dir) = manager_with_installed_plugin();
        let config_dir = dir.path().join("config");
        let cm = Arc::new(ConfigManager::new(config_dir));
        cm.load_from_storage().await.unwrap();

        let (tx, bus_task) = cm.spawn_test_plugin_event_bus();
        pm.set_plugin_event_tx(tx);
        pm.set_host_api(build_test_host_api());
        pm.set_i18n_manager(I18nManager::load(dir.path().join("nonexistent-locales")));
        pm.set_config_reader(cm.clone());

        let feedback_store = Arc::new(TriggerFeedbackStore::new());
        feedback_store.record_confirm("com.example.sample", "rule1", "foo", false);
        pm.set_feedback_store(feedback_store);

        let caller_thread = std::thread::current().id();
        let flushed = Arc::new(AtomicBool::new(false));
        let ran_on_different_thread = Arc::new(AtomicBool::new(false));
        let flushed_cb = Arc::clone(&flushed);
        let diff_cb = Arc::clone(&ran_on_different_thread);
        pm.set_runtime_state_flusher(Arc::new(move || {
            flushed_cb.store(true, Ordering::SeqCst);
            if std::thread::current().id() != caller_thread {
                diff_cb.store(true, Ordering::SeqCst);
            }
        }));

        let host: Arc<dyn Host> = Arc::new(NoopHost::default());
        pm.uninstall("com.example.sample", host).await.unwrap();
        bus_task.abort();
        let _ = bus_task.await;

        assert!(
            flushed.load(Ordering::SeqCst),
            "清理反馈后必须触发运行态刷盘"
        );
        assert!(
            ran_on_different_thread.load(Ordering::SeqCst),
            "刷盘回调必须卸载至 blocking 线程池，不得在当前 async worker 线程同步执行"
        );
    }

    #[tokio::test]
    async fn openable_settings_and_search_entries_follow_unified_enabled_disabled_rules() {
        use crate::core::config::setting_builders::SchemaBuilder;
        use crate::plugin_framework::{PluginRegistry, SessionDispatcher};
        use hare_plugin_api::config::{ComponentCore, ComponentType, SettingDefinition};
        use hare_plugin_api::{
            Plugin, PluginContext, PluginError, PluginKind, PluginMetadata, PluginMode, Query,
            QueryResponse,
        };

        struct FakeBuiltinPlugin {
            core: ComponentCore,
            has_schema: bool,
        }

        #[async_trait::async_trait]
        impl Configurable for FakeBuiltinPlugin {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                if self.has_schema {
                    vec![
                        SchemaBuilder::boolean("enabled_opt", "开关", "")
                            .default(true)
                            .build(),
                    ]
                } else {
                    Vec::new()
                }
            }
        }

        #[async_trait::async_trait]
        impl Plugin for FakeBuiltinPlugin {
            async fn init(
                &self,
                _ctx: &PluginContext,
                _handle: Option<Arc<hare_plugin_api::host::PluginHandle>>,
            ) -> Result<(), PluginError> {
                Ok(())
            }

            async fn query(
                &self,
                _ctx: &PluginContext,
                _query: &Query,
            ) -> Result<QueryResponse, PluginError> {
                Ok(QueryResponse::List {
                    results: Vec::new(),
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
        let cm = Arc::new(ConfigManager::new(dir.path().join("config")));
        let registry = Arc::new(PluginRegistry::new());
        let dispatcher = Arc::new(SessionDispatcher::new(registry));

        let configurable_builtin = Arc::new(FakeBuiltinPlugin {
            core: ComponentCore::new(
                "file-search".to_string(),
                "文件搜索".to_string(),
                "".to_string(),
                ComponentType::Plugin,
                10,
            ),
            has_schema: true,
        });
        let zero_schema_builtin = Arc::new(FakeBuiltinPlugin {
            core: ComponentCore::new(
                "calculator".to_string(),
                "计算器".to_string(),
                "".to_string(),
                ComponentType::Plugin,
                20,
            ),
            has_schema: false,
        });

        cm.register(configurable_builtin.clone()).await.unwrap();
        cm.register(zero_schema_builtin.clone()).await.unwrap();

        let fs_meta = PluginMetadata {
            id: "file-search".to_string(),
            name: "文件搜索".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: "Hare".to_string(),
            kind: PluginKind::Builtin,
            mode: PluginMode::Inline,
            hotkey: None,
            icon: None,
            trigger_keywords: vec!["f".to_string()],
            trigger_description: None,
            priority: 10,
            supported_os: Vec::new(),
            match_rules: Vec::new(),
        };
        let calc_meta = PluginMetadata {
            id: "calculator".to_string(),
            name: "计算器".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: "Hare".to_string(),
            kind: PluginKind::Builtin,
            mode: PluginMode::Inline,
            hotkey: None,
            icon: None,
            trigger_keywords: vec!["=".to_string()],
            trigger_description: None,
            priority: 20,
            supported_os: Vec::new(),
            match_rules: Vec::new(),
        };
        dispatcher.register_plugin(configurable_builtin, Arc::new(fs_meta.clone()), true);
        dispatcher.register_plugin(zero_schema_builtin, Arc::new(calc_meta.clone()), true);

        let pm = PluginManager::new();
        // host_manager 尚未初始化时不得 panic，仅返回内置可配置插件。
        let before_hm = pm.list_search_plugin_settings_entries(cm.as_ref(), &dispatcher);
        assert_eq!(
            before_hm
                .iter()
                .map(|p| p.plugin_id.as_str())
                .collect::<Vec<_>>(),
            vec!["file-search"]
        );

        // 内置可配置插件启用与禁用态检查。
        let fs_enabled = pm.builtin_plugin_info(&fs_meta, cm.as_ref());
        assert!(pm.has_openable_settings(&fs_enabled, cm.as_ref()));
        assert!(pm.can_open_settings_directly(&fs_enabled, cm.as_ref()));

        cm.set_enabled("file-search", false).unwrap();
        let fs_disabled = pm.builtin_plugin_info(&fs_meta, cm.as_ref());
        assert!(pm.has_openable_settings(&fs_disabled, cm.as_ref()));
        assert!(!pm.can_open_settings_directly(&fs_disabled, cm.as_ref()));
        let after_disable = pm.list_search_plugin_settings_entries(cm.as_ref(), &dispatcher);
        assert!(
            after_disable.iter().any(|p| p.plugin_id == "file-search"),
            "禁用的内置可配置插件仍应出现在搜索框候选中"
        );
        assert!(
            !after_disable.iter().any(|p| p.plugin_id == "calculator"),
            "无配置项的内置插件不应出现"
        );

        // 初始化第三方插件目录：写入一个带 [ui].settingsEntry 的已安装未运行插件。
        let ui_plugin_dir = dir.path().join("plugins").join("com.ext.with-ui");
        std::fs::create_dir_all(&ui_plugin_dir).unwrap();
        std::fs::write(
            ui_plugin_dir.join("manifest.toml"),
            r#"
[plugin]
id = "com.ext.with-ui"
name = "UI Plugin"
version = "1.0.0"
description = "desc"
author = "tester"
mode = "panel"
triggerKeywords = ["ui"]
supportedOs = ["windows", "linux"]
priority = 100

[runtime]
command = "./bin/demo"

[components]
provides = ["plugin"]

[ui]
settingsEntry = "ui/settings.js"
"#,
        )
        .unwrap();
        pm.init_host_manager(dir.path(), HashSet::new());

        let tp_running = PluginInfo {
            plugin_id: "com.ext.with-ui".to_string(),
            name: "UI Plugin".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: "tester".to_string(),
            state: PluginRuntimeState::Running,
            enabled: true,
            kind: PluginKind::ThirdParty,
            priority: 100,
            component_ids: Vec::new(),
            hotkey: None,
            icon: None,
            mode: PluginMode::Panel,
            match_rules: Vec::new(),
            diagnostics: None,
        };
        assert!(pm.has_openable_settings(&tp_running, cm.as_ref()));
        assert!(pm.can_open_settings_directly(&tp_running, cm.as_ref()));

        let mut tp_disabled = tp_running.clone();
        tp_disabled.state = PluginRuntimeState::Disabled;
        tp_disabled.enabled = false;
        assert!(!pm.has_openable_settings(&tp_disabled, cm.as_ref()));
        assert!(!pm.can_open_settings_directly(&tp_disabled, cm.as_ref()));

        let mut tp_error = tp_running.clone();
        tp_error.state = PluginRuntimeState::Error;
        tp_error.enabled = false;
        assert!(!pm.has_openable_settings(&tp_error, cm.as_ref()));
        assert!(!pm.can_open_settings_directly(&tp_error, cm.as_ref()));

        // 未运行的第三方插件（Error/Disabled）仍纳入搜索列表，供点击跳转插件管理页高亮定位。
        let search_entries = pm.list_search_plugin_settings_entries(cm.as_ref(), &dispatcher);
        assert!(
            search_entries
                .iter()
                .any(|p| p.plugin_id == "com.ext.with-ui"),
            "未运行或禁用的第三方插件应纳入搜索候选以定位到插件管理页"
        );
    }

    #[tokio::test]
    async fn installed_third_party_i18n_catalog_persists_when_disabled_and_clears_on_uninstall() {
        use crate::core::host::NoopHost;

        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("com.ext.i18n-stay");
        std::fs::create_dir_all(plugin_dir.join("i18n")).unwrap();
        std::fs::write(
            plugin_dir.join("manifest.toml"),
            r#"
[plugin]
id = "com.ext.i18n-stay"
name = "plugin.com.ext.i18n-stay.meta.name"
version = "1.0.0"
description = "desc"
author = "tester"
mode = "panel"
triggerKeywords = ["demo"]
supportedOs = ["windows", "linux"]
priority = 100

[runtime]
command = "./bin/demo"

[components]
provides = ["plugin"]
"#,
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("i18n").join("zh-Hans.json"),
            r#"{"meta":{"name":"示例插件"}}"#,
        )
        .unwrap();

        let cm = Arc::new(ConfigManager::new(dir.path().join("config")));
        cm.load_from_storage().await.unwrap();
        let (tx, bus_task) = cm.spawn_test_plugin_event_bus();
        let i18n = I18nManager::load(dir.path().join("nonexistent-locales"));

        let pm = PluginManager::new();
        pm.set_plugin_event_tx(tx);
        pm.set_host_api(build_test_host_api());
        pm.set_i18n_manager(i18n.clone());
        pm.set_config_reader(cm.clone());
        pm.init_host_manager(dir.path(), HashSet::new());

        assert_eq!(
            i18n.t("zh-Hans", "plugin.com.ext.i18n-stay.meta.name"),
            "示例插件",
            "init_host_manager 扫描后无需启动子进程即可翻译已安装第三方插件名"
        );

        let host: Arc<dyn Host> = Arc::new(NoopHost::default());
        pm.set_third_party_enabled("com.ext.i18n-stay", false, host.clone())
            .await
            .unwrap();
        assert_eq!(
            i18n.t("zh-Hans", "plugin.com.ext.i18n-stay.meta.name"),
            "示例插件",
            "禁用第三方插件后必须保留其已安装翻译目录"
        );

        pm.uninstall("com.ext.i18n-stay", host).await.unwrap();
        assert_eq!(
            i18n.t("zh-Hans", "plugin.com.ext.i18n-stay.meta.name"),
            "plugin.com.ext.i18n-stay.meta.name",
            "卸载插件后必须移除其翻译目录"
        );

        bus_task.abort();
        let _ = bus_task.await;
    }

    #[tokio::test]
    async fn uninstalling_disabled_third_party_plugin_triggers_candidates_refresh() {
        use crate::core::host::NoopHost;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (pm, dir) = manager_with_installed_plugin();
        let config_dir = dir.path().join("config");
        let cm = Arc::new(ConfigManager::new(config_dir));
        cm.load_from_storage().await.unwrap();

        let (tx, bus_task) = cm.spawn_test_plugin_event_bus();
        pm.set_plugin_event_tx(tx);
        pm.set_host_api(build_test_host_api());
        pm.set_i18n_manager(I18nManager::load(dir.path().join("nonexistent-locales")));
        pm.set_config_reader(cm.clone());

        let refresh_count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&refresh_count);
        pm.set_candidates_refresh_callback(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));

        let host: Arc<dyn Host> = Arc::new(NoopHost::default());
        pm.set_third_party_enabled("com.example.sample", false, host.clone())
            .await
            .unwrap();
        assert!(
            refresh_count.load(Ordering::SeqCst) >= 1,
            "禁用第三方插件后应触发候选项刷新"
        );

        refresh_count.store(0, Ordering::SeqCst);
        pm.uninstall("com.example.sample", host).await.unwrap();
        assert!(
            refresh_count.load(Ordering::SeqCst) >= 1,
            "卸载已禁用的第三方插件后必须触发候选项刷新以移除残留入口"
        );

        bus_task.abort();
        let _ = bus_task.await;
    }

    #[tokio::test]
    async fn get_plugin_info_matches_single_builtin_and_third_party_without_full_list() {
        use crate::plugin_framework::PluginRegistry;
        use hare_plugin_api::config::{ComponentCore, ComponentType, SettingDefinition};
        use hare_plugin_api::{
            Plugin, PluginContext, PluginError, PluginMode, Query, QueryResponse,
        };

        struct DummyBuiltin(ComponentCore);
        #[async_trait::async_trait]
        impl Configurable for DummyBuiltin {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait::async_trait]
        impl Plugin for DummyBuiltin {
            async fn init(
                &self,
                _ctx: &PluginContext,
                _handle: Option<Arc<hare_plugin_api::host::PluginHandle>>,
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
        let cm = Arc::new(ConfigManager::new(dir.path().join("config")));
        cm.load_from_storage().await.unwrap();
        let registry = Arc::new(PluginRegistry::new());
        let dispatcher = SessionDispatcher::new(registry);
        dispatcher.register_plugin(
            Arc::new(DummyBuiltin(ComponentCore::new(
                "file-search".to_string(),
                "plugins.file-search.name".to_string(),
                String::new(),
                ComponentType::Plugin,
                10,
            ))),
            Arc::new(PluginMetadata {
                id: "file-search".to_string(),
                name: "plugins.file-search.name".to_string(),
                description: String::new(),
                icon: None,
                author: "Hare".to_string(),
                version: "1.0.0".to_string(),
                priority: 10,
                kind: PluginKind::Builtin,
                mode: PluginMode::Inline,
                hotkey: None,
                trigger_keywords: Vec::new(),
                trigger_description: None,
                supported_os: Vec::new(),
                match_rules: Vec::new(),
            }),
            true,
        );

        // 1. host_manager 未初始化时：内置插件可精确命中，未知/第三方 ID 安全返回 None（不 panic）。
        let pm_no_host = PluginManager::new();
        let builtin = pm_no_host
            .get_plugin_info("file-search", cm.as_ref(), &dispatcher)
            .expect("内置插件应由单点查询命中");
        assert_eq!(builtin.plugin_id, "file-search");
        assert_eq!(builtin.kind, PluginKind::Builtin);
        assert!(
            pm_no_host
                .get_plugin_info("com.example.missing", cm.as_ref(), &dispatcher)
                .is_none()
        );

        // 2. host_manager 已初始化时：第三方与内置插件单点查询结果均与 list_plugins 投影一致。
        let (pm, _tp_dir) = manager_with_installed_plugin();
        pm.host_manager().refresh_installed();
        let tp = pm
            .get_plugin_info("com.example.sample", cm.as_ref(), &dispatcher)
            .expect("已安装第三方插件应由单点查询命中");
        let via_list = pm
            .list_plugins(cm.as_ref(), &dispatcher)
            .into_iter()
            .find(|p| p.plugin_id == "com.example.sample")
            .expect("list_plugins 应包含第三方插件");
        assert_eq!(tp.plugin_id, via_list.plugin_id);
        assert_eq!(tp.kind, via_list.kind);
        assert_eq!(tp.state, via_list.state);
        assert_eq!(tp.enabled, via_list.enabled);
        assert!(
            pm.get_plugin_info("com.example.does-not-exist", cm.as_ref(), &dispatcher)
                .is_none()
        );
    }
}
