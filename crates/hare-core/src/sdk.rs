use crate::runtime;
use dashmap::DashMap;
use hare_plugin_api::platform::{PlatformCapabilities, PlatformServices};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::services::app::AppInfo;
use hare_plugin_api::services::focus_monitor::FocusCallback;
use hare_plugin_api::services::hotkey::types::{
    Hotkey, HotkeyCallback, HotkeyConfig, HotkeyEventFilter,
};
use hare_plugin_api::services::icon::icon_cache::IconCacheService;
use hare_plugin_api::services::installation_monitor::types::InstallationCallback;
use hare_plugin_api::services::model::{
    ModelChatRequest, ModelChatResponse, ModelEmbeddingRequest, ModelEmbeddingResponse, ModelError,
    ModelInfo, ModelService, ModelSimilarityRequest, ModelSimilarityResponse, ModelStreamChunk,
};
use hare_plugin_api::services::parameter::resolver::ParameterResolver;
use hare_plugin_api::services::parameter::types::ParameterSnapshot;
use hare_plugin_api::services::path::path_resolver::KnownPath;
use hare_plugin_api::services::resource::AppResourceService;
use hare_plugin_api::services::shell::{CommandRunMode, InstallerLaunchResult};
use hare_plugin_api::services::storage::storage_service::StorageService;
use hare_plugin_api::services::theme::Theme;
use hare_plugin_api::services::timer::{TimerCallback, TimerId, TimerManager, TimerMode};
use hare_plugin_api::services::window::{PositionRequest, WindowPosition};
use parking_lot::RwLock;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::AsyncReadExt;

/// `host/resource.upload` 未指定 `maxSize` 时的默认单文件上限（16 MiB）。
pub const DEFAULT_RESOURCE_UPLOAD_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// `host/resource.upload` 允许的绝对单文件硬上限（64 MiB，不可被插件传参抬高）。
pub const HARD_RESOURCE_UPLOAD_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// 单插件持久化资源目录与本地缓存目录合计磁盘配额上限（256 MiB）。
pub const DEFAULT_PLUGIN_DISK_QUOTA_BYTES: u64 = 256 * 1024 * 1024;

// Re-export from plugin-api
pub use hare_plugin_api::host::{
    CacheLevel, HostApiBuildError, HostApiError, OpenTarget, PluginHandle, PluginHost,
    PluginSdkConfig, build_cache_domain_dir, build_cache_path, build_resource_path,
    validate_safe_segment,
};

/// 宿主（进程内唯一执行节点）。
/// 持有平台端口（PlatformServices，由平台 crate 统一工厂注入）与宿主级服务
/// （storage/model/timer/parameter_resolver/app_resource/icon_cache/主题策略/窗口回调）。
/// 插件经 `register()` 获得只含身份/配置/能力集的 PluginHandle，句柄将全部操作
/// 委托回宿主（本类型实现的 PluginHost 契约）；宿主再决定直接处理或转发平台实现。
/// 全局管理操作（窗口控制、通知、热键配置、存储重配置等）保留在 HostApi 上。
pub struct HostApi {
    /// 已注册插件句柄表（键为 plugin_id）。
    ///
    /// 生命周期契约：句柄内部持有本宿主的强引用（Arc 环：宿主 → 句柄表 →
    /// 句柄 → 宿主）。注册后宿主不可被释放，`unregister`（配对调用，见
    /// register 文档）移除表项后环断开，宿主随最后外部引用释放。
    handles: DashMap<String, Arc<PluginHandle>>,
    /// 平台实现统一集合（平台端口），含能力集。
    platform: PlatformServices,
    /// 共享的图标缓存服务（宿主级，平台无关）
    icon_cache: Arc<IconCacheService>,
    /// 参数解析器（宿主级默认实现）
    parameter_resolver: Arc<dyn ParameterResolver>,
    /// 定时器管理器（宿主级 tokio 实现）
    timer_manager: Arc<dyn TimerManager>,
    /// 定时器归属表（TimerId → plugin_id），使定时器具备插件作用域。
    /// 一次性定时器在触发时由回调包装移除归属条目；重复定时器在取消时移除。
    timer_owners: Arc<DashMap<TimerId, String>>,
    /// 存储服务（宿主级，插件与组件资源存储）
    storage: Arc<dyn StorageService>,
    /// 应用资源服务（宿主级）
    app_resource: Arc<AppResourceService>,
    /// 模型服务（聚合所有模型提供方并按 model_id 路由）
    model_service: Arc<dyn ModelService>,
    /// 宿主当前主题配置模式（system/light/dark）
    theme_mode: Arc<RwLock<String>>,
    /// 通知回调（宿主级）
    notify_callback: RwLock<Arc<dyn Fn(String, String) + Send + Sync + 'static>>,
    /// 隐藏窗口回调（宿主级）
    hide_window_callback: RwLock<Arc<dyn Fn() + Send + Sync + 'static>>,
    /// 显示窗口回调（宿主级）
    show_window_callback: RwLock<Arc<dyn Fn() + Send + Sync + 'static>>,
    /// 查询窗口可见性回调（宿主级）
    is_window_visible_callback: RwLock<Arc<dyn Fn() -> bool + Send + Sync + 'static>>,
    /// 设置窗口位置回调（宿主级）
    set_window_position_callback: RwLock<Arc<dyn Fn(i32, i32) + Send + Sync + 'static>>,
    /// 单插件 `resources + plugin-cache` 合计磁盘配额上限（字节，默认 256 MiB）。
    plugin_disk_quota_bytes: AtomicU64,
    /// 按 `plugin_id` 串行化磁盘配额校验与写入，防止并发写入突破配额。
    disk_quota_locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// 按 `plugin_id` 缓存 `resources/<plugin_id>` 与 `plugin-cache/<plugin_id>` 合计磁盘占用（字节），
    /// 仅在持有对应 `disk_quota_locks` 期间懒加载与增量更新，避免每次写入全量扫描目录。
    /// 失效点：`purge_plugin_storage` 与 `unregister` 时移除条目，下次写入时重新扫描初始化。
    disk_usage_bytes: DashMap<String, u64>,
}

impl HostApi {
    /// 创建 HostApiBuilder，用于构建 HostApi 实例。
    /// 参数：icon_cache_dir - 图标缓存目录。
    /// 返回：HostApiBuilder 实例。
    pub fn builder(icon_cache_dir: String) -> HostApiBuilder {
        HostApiBuilder::new(icon_cache_dir)
    }

    /// 注册插件并返回绑定了插件身份与配置的服务句柄。
    /// 参数：plugin_id - 插件唯一标识；config - 插件的 SDK 配置。
    /// 返回：绑定该插件身份的接口层句柄。
    /// 特性：同一 plugin_id 重复注册将覆盖原有句柄；句柄不持有任何服务实现，
    /// 全部操作经 PluginHost 契约委托回宿主执行。
    /// 生命周期：句柄与本宿主经 Arc 互持（引用环）。释放宿主前必须对每个已
    /// 注册 plugin_id 调用 `unregister` 断开环，否则宿主与句柄均不释放。
    pub fn register(
        self: &Arc<Self>,
        plugin_id: &str,
        config: PluginSdkConfig,
    ) -> Arc<PluginHandle> {
        let handle = Arc::new(PluginHandle::new(
            plugin_id.to_string(),
            config,
            self.platform.capabilities.clone(),
            self.clone() as Arc<dyn PluginHost>,
        ));
        self.handles.insert(plugin_id.to_string(), handle.clone());
        handle
    }

    /// 获取已注册插件的句柄。
    pub fn get_plugin_handle(&self, plugin_id: &str) -> Option<Arc<PluginHandle>> {
        self.handles
            .get(plugin_id)
            .map(|entry| entry.value().clone())
    }

    /// 注销插件句柄（断开 register 建立的宿主↔句柄引用环）。
    pub fn unregister(&self, plugin_id: &str) {
        self.handles.remove(plugin_id);
        self.disk_quota_locks.remove(plugin_id);
        self.disk_usage_bytes.remove(plugin_id);
    }

    /// 卸载插件时彻底清理其在宿主托管下的持久化资源与本地缓存目录：
    /// 1. 经 `StorageService` 删除 `resources/<plugin_id>` 下全部对象，并移除本地空目录；
    /// 2. 经 `KnownPath::AppCacheDir` 删除 `<AppCacheDir>/<plugin_id>` 本地缓存目录。
    ///
    /// 参数：`plugin_id` - 已通过格式校验的目标插件 ID。
    /// 返回：无（单项清理失败仅记录告警，不阻断卸载主流程）。
    pub(crate) async fn purge_plugin_storage(&self, plugin_id: &str) {
        if let Err(err) = validate_safe_segment(plugin_id) {
            tracing::warn!(
                plugin_id = %plugin_id,
                error = %err,
                "拒绝清理非法插件 ID 的存储与缓存目录"
            );
            return;
        }

        let quota_lock = self.disk_quota_lock(plugin_id);
        let _quota_guard = quota_lock.lock().await;

        if let Ok(prefix) = build_resource_path(plugin_id, None) {
            match self.storage.list(&prefix).await {
                Ok(keys) => {
                    for key in keys {
                        let Ok(scoped) = build_resource_path(plugin_id, Some(&key)) else {
                            tracing::warn!(
                                plugin_id = %plugin_id,
                                key = %key,
                                "卸载清理跳过非法插件资源键名"
                            );
                            continue;
                        };
                        if let Err(e) = self.storage.delete(&scoped).await {
                            tracing::warn!(
                                plugin_id = %plugin_id,
                                key = %scoped,
                                "卸载清理插件资源对象失败: {}",
                                e
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        plugin_id = %plugin_id,
                        "卸载列举插件资源对象失败: {}",
                        e
                    );
                }
            }
        }

        let storage_root = self.storage.target_dir_path();
        let resource_dir = (!storage_root.trim().is_empty())
            .then(|| Path::new(&storage_root).join("resources").join(plugin_id));
        let cache_dir = self
            .resolve_cache_root()
            .ok()
            .map(|root| Path::new(&root).join(plugin_id));

        let pid = plugin_id.to_string();
        let _ = runtime::spawn_blocking(move || {
            for (label, dir_opt) in [("resources", resource_dir), ("plugin-cache", cache_dir)] {
                if let Some(dir) = dir_opt
                    && dir.exists()
                    && let Err(e) = std::fs::remove_dir_all(&dir)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(
                        plugin_id = %pid,
                        dir = %dir.display(),
                        "卸载清理插件 {} 目录失败: {}",
                        label,
                        e
                    );
                }
            }
        })
        .await;

        self.disk_usage_bytes.remove(plugin_id);
    }

    /// 仅供单元测试覆盖单插件磁盘配额上限，避免测试在临时目录写入 256 MiB 大文件。
    #[cfg(test)]
    pub(crate) fn set_plugin_disk_quota_for_test(&self, limit_bytes: u64) {
        self.plugin_disk_quota_bytes
            .store(limit_bytes, Ordering::SeqCst);
    }

    /// 获取或创建指定插件的磁盘写配额异步互斥锁（绝不在持锁前跨越 `.await`）。
    fn disk_quota_lock(&self, plugin_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.disk_quota_locks
            .entry(plugin_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .value()
            .clone()
    }

    /// 在已持有 `disk_quota_lock(plugin_id)` 的前提下读取插件当前磁盘占用字节数；
    /// 命中内存缓存时直接返回，未命中时执行一次目录汇总并回填缓存。
    /// 参数：`plugin_id` - 插件标识；`cache_root` - 可选本地缓存根目录。
    /// 返回：当前总占用字节数；统计任务异常中止返回 `HostApiError::StorageOperationFailed`。
    async fn current_plugin_disk_usage_locked(
        &self,
        plugin_id: &str,
        cache_root: Option<String>,
    ) -> Result<u64, HostApiError> {
        if let Some(cached) = self.disk_usage_bytes.get(plugin_id) {
            return Ok(*cached.value());
        }

        let storage_root = self.storage.target_dir_path();
        let resource_dir = (!storage_root.trim().is_empty())
            .then(|| Path::new(&storage_root).join("resources").join(plugin_id));
        let cache_dir = cache_root.map(|root| Path::new(&root).join(plugin_id));

        let current_usage = runtime::spawn_blocking(move || {
            let res_bytes = resource_dir.as_deref().map(sum_dir_bytes).unwrap_or(0);
            let cache_bytes = cache_dir.as_deref().map(sum_dir_bytes).unwrap_or(0);
            res_bytes.saturating_add(cache_bytes)
        })
        .await
        .map_err(|e| HostApiError::StorageOperationFailed {
            file: plugin_id.to_string(),
            reason: format!("统计插件磁盘占用失败: {e}"),
        })?;

        self.disk_usage_bytes
            .insert(plugin_id.to_string(), current_usage);
        Ok(current_usage)
    }

    /// 在持有 `disk_quota_lock(plugin_id)` 期间从缓存占用中扣减已删除字节数（尚未缓存时不做扫描初始化）。
    /// 参数：`plugin_id` - 插件标识；`removed_bytes` - 本次实际释放的字节数。
    /// 返回：无。
    fn subtract_cached_disk_usage(&self, plugin_id: &str, removed_bytes: u64) {
        if removed_bytes == 0 {
            return;
        }
        if let Some(mut entry) = self.disk_usage_bytes.get_mut(plugin_id) {
            *entry = entry.saturating_sub(removed_bytes);
        }
    }

    /// 校验单插件 `resources/<plugin_id>` 与 `plugin-cache/<plugin_id>` 合计磁盘占用是否在配额内。
    /// 参数：`plugin_id` - 插件标识；`cache_root` - 可选本地缓存根目录；
    ///       `existing_target_bytes` - 即将被同路径覆盖的既有文件字节数；`new_bytes` - 本次待写入字节数。
    /// 返回：未超限返回写入后的预计总占用字节数 `Ok(projected)`；超限返回 `HostApiError::QuotaExceeded`。
    async fn ensure_plugin_disk_quota(
        &self,
        plugin_id: &str,
        cache_root: Option<String>,
        existing_target_bytes: u64,
        new_bytes: u64,
    ) -> Result<u64, HostApiError> {
        let quota = self.plugin_disk_quota_bytes.load(Ordering::Relaxed);
        let current_usage = self
            .current_plugin_disk_usage_locked(plugin_id, cache_root)
            .await?;

        let projected = current_usage
            .saturating_sub(existing_target_bytes)
            .saturating_add(new_bytes);
        if projected > quota {
            return Err(HostApiError::QuotaExceeded {
                reason: format!(
                    "插件 {plugin_id} 磁盘占用预计 {projected} 字节，超过配额上限 {quota} 字节"
                ),
            });
        }
        Ok(projected)
    }

    /// 校验定时器注册期间归属是否仍存在；若在途被并发取消（`cancel_all` / `cancel_timer`），
    /// 立即向底层 `timer_manager` 补发取消并返回错误，防止在途定时器在取消后继续存活。
    ///
    /// 参数：`id` - 定时器 ID；`fired` - 一次性定时器的触发完成标记（重复定时器传 `None`）。
    /// 返回：仍有效或一次性定时器已自然触发返回 `Ok(id)`；被并发取消返回 `HostApiError::ExecutionFailed`。
    async fn finish_timer_registration(
        &self,
        id: TimerId,
        fired: Option<&AtomicBool>,
    ) -> Result<TimerId, HostApiError> {
        // 必须先检查 timer_owners 是否已缺失，再以 Acquire 语义检查 fired：
        // 回调中 `fired.store(true, Release)` 严格先于 `owners.remove(&id)`，
        // 若缺失源自自然触发，此处 Acquire 读取必然观察到 `true`，消除 `Duration::ZERO` 竞态误判。
        if !self.timer_owners.contains_key(&id)
            && !fired.is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            let _ = self.timer_manager.cancel_timer(id).await;
            return Err(HostApiError::ExecutionFailed {
                service: "timer".to_string(),
                reason: format!("定时器 {id:?} 创建期间被并发取消"),
            });
        }
        Ok(id)
    }

    /// 更新图标缓存目录路径（宿主级操作，不暴露给插件）。
    /// 参数：new_icon_cache_dir - 新的图标文件缓存目录路径。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    /// 特性：切换文件缓存的存储位置，同时清空内存缓存以保持一致性。
    pub fn update_icon_cache_dir(&self, new_icon_cache_dir: &str) -> Result<(), HostApiError> {
        self.icon_cache.update_cache_dir(new_icon_cache_dir);
        Ok(())
    }

    /// 预热指定热点图标键到 L1 内存缓存（数量与总字节数均受 `IconCacheService` 上限约束）。
    ///
    /// 参数：`keys` - 按使用频次/最近访问排序的缓存键列表（如 `"<blake3>.webp"`）。
    /// 返回：无。
    pub async fn preheat_icon_cache(&self, keys: Vec<String>) {
        self.icon_cache.preheat_l1_keys(keys).await;
    }

    /// 惰性执行 L2 磁盘图标缓存超限清理（单飞保护，仅删除超预算的最旧 `.webp` 文件）。
    ///
    /// 参数：无。
    /// 返回：无。
    pub async fn cleanup_icon_cache_l2_if_needed(&self) {
        self.icon_cache.cleanup_l2_if_needed().await;
    }

    /// 查询当前平台支持的能力集合。
    /// 参数：无。
    /// 返回：平台能力的不可变引用。
    pub fn capabilities(&self) -> &PlatformCapabilities {
        &self.platform.capabilities
    }

    // ===== 宿主专用窗口与系统信息查询（不暴露给 PluginHost / PluginHandle） =====

    /// 检测当前前台窗口是否处于全屏状态。
    /// 参数：无。
    /// 返回：前台窗口占据显示器全屏区域时返回 `true`，否则返回 `false`。
    pub fn is_foreground_fullscreen(&self) -> bool {
        self.platform.window_manager.is_foreground_fullscreen()
    }

    /// 枚举当前系统已安装的字体家族名称。
    /// 参数：无。
    /// 返回：系统可用字体家族名称列表（去重、无空项）。
    pub fn list_system_fonts(&self) -> Vec<String> {
        self.platform.system_info.list_system_fonts()
    }

    /// 获取当前操作系统的可读版本描述字符串。
    /// 参数：无。
    /// 返回：版本描述；无法获取时返回 `None`。
    pub fn os_version(&self) -> Option<String> {
        self.platform.system_info.os_version()
    }

    /// 查询当前操作系统的系统主题（浅色或深色）。
    /// 参数：无。
    /// 返回：系统当前主题 `Theme::Light` 或 `Theme::Dark`；查询失败时返回 `HostApiError`。
    pub fn system_theme(&self) -> Result<Theme, HostApiError> {
        self.platform.theme_provider.current_system_theme()
    }

    /// 将纯文本写入系统剪贴板（宿主 UI 专用，不通过 `PluginHandle` 暴露）。
    /// 参数：`text` - 待写入剪贴板的纯文本内容。
    /// 返回：写入成功返回 `Ok(())`；底层平台剪贴板操作失败时返回 `HostApiError`。
    pub fn write_clipboard_text(&self, text: &str) -> Result<(), HostApiError> {
        self.platform.clipboard_manager.set_text(text)
    }

    /// 以非提权方式启动外部安装程序并等待权限确认交接（宿主更新引擎专用，不向插件暴露）。
    /// 参数：`path` - 安装程序路径；`args` - 命令行参数列表；`ready_signal_path` - 握手文件路径。
    /// 返回：安装程序进入准备阶段返回 `ReadyForHostExit`；用户取消返回 `Cancelled`；启动或异常退出返回错误。
    pub async fn launch_installer(
        &self,
        path: &str,
        args: &[String],
        ready_signal_path: &Path,
    ) -> Result<InstallerLaunchResult, HostApiError> {
        self.platform
            .shell_executor
            .launch_installer(path, args, ready_signal_path)
            .await
    }

    // ===== 应用资源服务 =====

    /// 根据名称获取内置图标资源的文件系统路径。
    /// 参数：name - 图标名称（如 "tray_icon", "web_pages" 等）。
    /// 返回：图标路径，未注册则返回 None。
    pub fn get_app_icon_path(&self, name: &str) -> Option<String> {
        self.app_resource.get_icon_path(name)
    }

    // ===== 通知服务 =====

    /// 发送桌面通知。
    /// 参数：title - 通知标题；message - 通知内容。
    pub async fn notify(&self, title: &str, message: &str) {
        self.notify_callback.read()(title.to_string(), message.to_string());
    }

    // ===== 窗口控制 =====

    /// 隐藏搜索栏窗口。
    pub async fn hide_window(&self) {
        self.hide_window_callback.read()();
    }

    /// 显示搜索栏窗口。
    pub async fn show_window(&self) {
        self.show_window_callback.read()();
    }

    /// 更新宿主主题配置模式。
    /// 参数：mode - `system`、`light` 或 `dark`；非法值回退为 `system`。
    pub fn set_theme_mode(&self, mode: &str) {
        let normalized = match mode {
            "light" | "dark" | "system" => mode,
            _ => "system",
        };
        *self.theme_mode.write() = normalized.to_string();
    }

    /// 查询搜索栏窗口是否可见。
    /// 直接查询窗口真实状态，不依赖缓存变量。
    pub fn is_window_visible(&self) -> bool {
        self.is_window_visible_callback.read()()
    }

    /// 计算窗口最优显示位置。
    /// 委托给平台 WindowPositioner 实现，根据配置和系统状态返回物理像素坐标。
    pub async fn compute_window_position(
        &self,
        request: PositionRequest,
    ) -> Result<WindowPosition, HostApiError> {
        self.platform
            .window_positioner
            .compute_position(request)
            .await
    }

    /// 设置搜索栏窗口位置（物理像素坐标）。
    pub fn set_window_position(&self, position: WindowPosition) {
        self.set_window_position_callback.read()(position.x, position.y);
    }

    /// 按需捕获当前系统参数快照。
    ///
    /// 调用时机：唤醒搜索栏或进入插件会话时，由宿主调用（非插件调用）。
    /// - `include_selection == false`：并发读取剪贴板与前台窗口句柄，完全跳过 `selection_provider`；
    /// - `include_selection == true`：若 `selection_provider.shares_clipboard_source()` 为 `true`
    ///   （如 Linux 剪贴板回退），单次并发读取剪贴板与窗口句柄并将剪贴板值复用到 `"selection"`，
    ///   避免连续两次连接 X11/Wayland 剪贴板；否则并发 `tokio::join!` 读取全部三个提供者。
    ///
    /// 参数：`include_selection` - 是否需要采集 `{selection}` 选中文本参数。
    /// 返回：`ParameterSnapshot` 不透明句柄。
    pub async fn capture_parameter_snapshot_with(
        &self,
        include_selection: bool,
    ) -> ParameterSnapshot {
        let mut snapshot = ParameterSnapshot::empty();

        if !include_selection {
            let (clip_res, hwnd_res) = tokio::join!(
                self.platform.clipboard_provider.get_value(),
                self.platform.window_handle_provider.get_value(),
            );
            if let Ok(value) = clip_res {
                snapshot.insert("clipboard".to_string(), value);
            }
            if let Ok(value) = hwnd_res {
                snapshot.insert("hwnd".to_string(), value);
            }
            return snapshot;
        }

        if self.platform.selection_provider.shares_clipboard_source() {
            let (clip_res, hwnd_res) = tokio::join!(
                self.platform.clipboard_provider.get_value(),
                self.platform.window_handle_provider.get_value(),
            );
            if let Ok(value) = clip_res {
                snapshot.insert("selection".to_string(), value.clone());
                snapshot.insert("clipboard".to_string(), value);
            }
            if let Ok(value) = hwnd_res {
                snapshot.insert("hwnd".to_string(), value);
            }
            return snapshot;
        }

        let (clip_res, hwnd_res, sel_res) = tokio::join!(
            self.platform.clipboard_provider.get_value(),
            self.platform.window_handle_provider.get_value(),
            self.platform.selection_provider.get_value(),
        );
        if let Ok(value) = clip_res {
            snapshot.insert("clipboard".to_string(), value);
        }
        if let Ok(value) = hwnd_res {
            snapshot.insert("hwnd".to_string(), value);
        }
        if let Ok(value) = sel_res {
            snapshot.insert("selection".to_string(), value);
        }

        snapshot
    }

    /// 捕获当前系统参数快照（默认采集全部系统参数，含 `{selection}`）。
    ///
    /// 调用时机：兼容无消费者门控的测试与全量采集入口，内部委托 [`Self::capture_parameter_snapshot_with`]。
    /// 返回：`ParameterSnapshot` 不透明句柄。
    pub async fn capture_parameter_snapshot(&self) -> ParameterSnapshot {
        self.capture_parameter_snapshot_with(true).await
    }

    // ===== 自启动服务 =====

    /// 应用自启动设置。根据 enabled 启用或禁用自启动。
    ///
    /// 参数：enabled - 是否启用自启动
    /// 返回：成功返回 Ok(())，失败返回 HostApiError
    pub async fn apply_autostart_setting(&self, enabled: bool) -> Result<(), HostApiError> {
        let task_name = self.platform.autostart_manager.default_task_name();
        if enabled {
            let exe_path = std::env::current_exe()
                .map_err(|e| HostApiError::AutoStartFailed {
                    reason: format!("获取可执行文件路径失败: {}", e),
                })?
                .to_str()
                .ok_or_else(|| HostApiError::AutoStartFailed {
                    reason: "无效的可执行文件路径".to_string(),
                })?
                .to_string();
            self.platform
                .autostart_manager
                .enable(&task_name, &exe_path)
                .await
        } else if self
            .platform
            .autostart_manager
            .is_enabled(&task_name)
            .await?
        {
            self.platform.autostart_manager.disable(&task_name).await
        } else {
            Ok(())
        }
    }

    /// 检查自启动是否已启用
    ///
    /// 参数：无
    /// 返回：已启用返回 Ok(true)，否则返回 Ok(false)，失败返回 HostApiError
    pub async fn is_autostart_enabled(&self) -> Result<bool, HostApiError> {
        let task_name = self.platform.autostart_manager.default_task_name();
        self.platform.autostart_manager.is_enabled(&task_name).await
    }

    // ===== 按键监听服务 =====

    /// 应用按键配置。
    /// 先校验全部新快捷键，再以新集合替换现有注册（注册失败时恢复旧注册），设置双击 Ctrl 状态。
    /// 参数：config - 按键配置。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    pub async fn apply_hotkey_config(&self, config: &HotkeyConfig) -> Result<(), HostApiError> {
        for registration in &config.hotkeys {
            self.platform
                .hotkey_manager
                .validate_hotkey(&registration.hotkey)
                .await?;
        }
        let hotkeys: Vec<Hotkey> = config
            .hotkeys
            .iter()
            .map(|registration| registration.hotkey.clone())
            .collect();
        self.platform
            .hotkey_manager
            .replace_all_hotkeys(&hotkeys)
            .await?;
        self.platform
            .hotkey_manager
            .set_double_ctrl_enabled(config.double_ctrl_enabled)
            .await?;
        Ok(())
    }

    /// 校验快捷键能否注册为全局快捷键（无注册副作用）。
    /// 参数：hotkey - 待校验的按键组合。
    /// 返回：可注册返回 Ok(())，否则返回 HostApiError。
    pub async fn validate_hotkey(&self, hotkey: &Hotkey) -> Result<(), HostApiError> {
        self.platform.hotkey_manager.validate_hotkey(hotkey).await
    }

    /// 注销所有已注册的快捷键并禁用双击 Ctrl。
    /// 用于游戏模式等场景，临时禁用所有全局快捷键。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    pub async fn unregister_all_hotkeys(&self) -> Result<(), HostApiError> {
        self.platform.hotkey_manager.unregister_all().await?;
        self.platform
            .hotkey_manager
            .set_double_ctrl_enabled(false)
            .await?;
        Ok(())
    }

    /// 初始化按键监听。
    /// 将已注册的回调注入到 HotkeyManager，开始接收按键事件。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    pub async fn init_hotkey_listening(&self) -> Result<(), HostApiError> {
        self.platform.hotkey_manager.start_listening().await
    }

    /// 检查快捷键是否正在监听。
    /// 参数：无。
    /// 返回：正在监听返回 true。
    pub fn is_hotkey_listening(&self) -> bool {
        self.platform.hotkey_manager.is_listening()
    }

    // ===== 安装监控服务 =====

    /// 启动安装监控。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    pub async fn start_installation_monitor(&self) -> Result<(), HostApiError> {
        self.platform.installation_monitor.start_watching().await
    }

    /// 停止安装监控。
    /// 返回：成功返回 Ok(())，失败返回 HostApiError。
    pub async fn stop_installation_monitor(&self) -> Result<(), HostApiError> {
        self.platform.installation_monitor.stop_watching().await
    }

    /// 检查安装监控是否正在运行。
    pub fn is_installation_monitor_running(&self) -> bool {
        self.platform.installation_monitor.is_watching()
    }

    /// 更新安装监控路径。
    /// 参数：paths - 要监控的目录路径列表（为空时平台层回退默认开始菜单路径）。
    pub fn update_installation_monitor_paths(&self, paths: Vec<String>) {
        self.platform.installation_monitor.update_watch_paths(paths);
    }

    /// 更新安装监控去抖时间。
    /// 参数：secs - 事件静默满该秒数后才触发回调（配置组件 monitor_debounce_secs，范围 1-60）。
    pub fn update_installation_monitor_debounce(&self, secs: f64) {
        self.platform
            .installation_monitor
            .update_debounce_secs(secs);
    }

    // ===== 存储服务（宿主级） =====

    /// 获取存储服务的引用。
    /// 参数：无。
    /// 返回：存储服务的 Arc 引用。
    pub fn storage(&self) -> Arc<dyn StorageService> {
        self.storage.clone()
    }

    /// 解析并校验插件本地缓存根目录。
    /// 参数：无。
    /// 返回：非空缓存根目录路径；解析失败或返回空串时返回 HostApiError。
    fn resolve_cache_root(&self) -> Result<String, HostApiError> {
        let cache_root = self
            .platform
            .path_resolver
            .resolve_path(KnownPath::AppCacheDir)?;
        if cache_root.trim().is_empty() {
            return Err(HostApiError::PathResolutionFailed {
                path: "AppCacheDir".to_string(),
                reason: "缓存根目录为空".to_string(),
            });
        }
        Ok(cache_root)
    }
}

/// 宿主实现 PluginHost 契约：插件全部可调用操作在此处理。
/// 平台面操作（shell/窗口/图标/路径/剪贴板/应用/lnk/主题查询）转发到平台端口；
/// 宿主面操作（模型/存储/定时器/参数/资源与缓存规约/回调注册）直接处理。
#[async_trait::async_trait]
impl PluginHost for HostApi {
    // ===== 图标服务 =====

    async fn get_icon(
        &self,
        request: &IconRequest,
        level: CacheLevel,
    ) -> Result<Vec<u8>, HostApiError> {
        self.platform
            .icon_extractor
            .get_icon(&self.icon_cache, request, level)
            .await
    }

    async fn get_icon_or_default(&self, request: &IconRequest, level: CacheLevel) -> Vec<u8> {
        match self
            .platform
            .icon_extractor
            .get_icon(&self.icon_cache, request, level)
            .await
        {
            Ok(data) if !data.is_empty() => data,
            _ => {
                tracing::warn!("图标提取失败，使用默认图标: {:?}", request);
                self.platform
                    .icon_extractor
                    .load_default_icon(request)
                    .await
            }
        }
    }

    async fn get_icon_and_update_cache(
        &self,
        request: &IconRequest,
        level: CacheLevel,
    ) -> Result<Vec<u8>, HostApiError> {
        self.platform
            .icon_extractor
            .get_icon_and_update_cache(&self.icon_cache, request, level)
            .await
    }

    async fn override_icon_cache(
        &self,
        original_request: &IconRequest,
        custom_icon_path: &str,
    ) -> Result<(), HostApiError> {
        // 缓存键后缀与提取/查询链路一致（.webp）
        let hash_key = original_request.get_hash_string() + ".webp";

        // 从自定义文件提取并处理图标
        let custom_request = IconRequest::Path(custom_icon_path.to_string());
        let data = self
            .platform
            .icon_extractor
            .extract_and_process(&custom_request)
            .await?;

        // 覆盖写入 L1 + L2 缓存
        self.icon_cache.set_l1(&hash_key, data.clone());
        self.icon_cache.set_l2(&hash_key, data).await;

        Ok(())
    }

    // ===== Shell 服务 =====

    async fn shell_open(&self, target: OpenTarget) -> Result<(), HostApiError> {
        self.platform.shell_executor.shell_open(&target).await
    }

    async fn shell_open_folder(&self, path: &str) -> Result<(), HostApiError> {
        self.platform.shell_executor.shell_open_folder(path).await
    }

    async fn shell_execute_elevation(&self, path: &str) -> Result<(), HostApiError> {
        self.platform
            .shell_executor
            .shell_execute_elevation(path)
            .await
    }

    async fn shell_execute_command(
        &self,
        command: &str,
        mode: CommandRunMode,
    ) -> Result<(), HostApiError> {
        self.platform
            .shell_executor
            .shell_execute_command(command, mode)
            .await
    }

    // ===== 窗口服务 =====

    async fn activate_window_by_process(&self, process_name: &str) -> Result<bool, HostApiError> {
        self.platform
            .window_manager
            .activate_window_by_process(process_name)
            .await
    }

    async fn activate_window_by_title(&self, title: &str) -> Result<bool, HostApiError> {
        self.platform
            .window_manager
            .activate_window_by_title(title)
            .await
    }

    async fn activate_window_by_pid(&self, pid: u32) -> Result<bool, HostApiError> {
        self.platform
            .window_manager
            .activate_window_by_pid(pid)
            .await
    }

    // ===== 路径服务 =====

    fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError> {
        self.platform.path_resolver.resolve_path(path)
    }

    // ===== 剪贴板服务 =====

    fn set_clipboard_text(&self, text: &str) -> Result<(), HostApiError> {
        self.platform.clipboard_manager.set_text(text)
    }

    // ===== 应用服务 =====

    async fn enumerate_apps(&self) -> Vec<AppInfo> {
        self.platform.app_enumerator.enumerate_apps().await
    }

    async fn launch_app(&self, app_id: &str, args: Option<&[String]>) -> Result<u32, HostApiError> {
        self.platform.app_launcher.launch_app(app_id, args).await
    }

    // ===== 应用资源服务 =====

    fn get_app_icon_path(&self, name: &str) -> Option<String> {
        self.app_resource.get_icon_path(name)
    }

    // ===== 快捷方式解析 =====

    fn resolve_lnk_target(&self, lnk_path: &str) -> Option<String> {
        self.platform.lnk_resolver.resolve_lnk_target(lnk_path)
    }

    fn parse_localized_names_from_dir(
        &self,
        dir_path: &std::path::Path,
    ) -> std::collections::HashMap<String, String> {
        self.platform
            .resource_loader
            .parse_localized_names_from_dir(dir_path)
    }

    // ===== 主题服务 =====

    fn get_theme(&self) -> Result<Theme, HostApiError> {
        match self.theme_mode.read().as_str() {
            "light" => Ok(Theme::Light),
            "dark" => Ok(Theme::Dark),
            _ => self.platform.theme_provider.current_system_theme(),
        }
    }

    fn get_system_theme(&self) -> Result<Theme, HostApiError> {
        self.platform.theme_provider.current_system_theme()
    }

    // ===== 模型服务 =====

    fn model_list(&self) -> Vec<ModelInfo> {
        self.model_service.list_models()
    }

    fn model_info(&self, model_id: &str) -> Option<ModelInfo> {
        self.model_service.model_info(model_id)
    }

    async fn model_chat(&self, req: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
        self.model_service.chat(req).await
    }

    async fn model_stream_chat(
        &self,
        req: ModelChatRequest,
        tx: tokio::sync::mpsc::Sender<ModelStreamChunk>,
    ) -> Result<(), ModelError> {
        self.model_service.stream_chat(req, tx).await
    }

    async fn model_embedding(
        &self,
        req: ModelEmbeddingRequest,
    ) -> Result<ModelEmbeddingResponse, ModelError> {
        self.model_service.embedding(req).await
    }

    async fn model_similarity(
        &self,
        req: ModelSimilarityRequest,
    ) -> Result<ModelSimilarityResponse, ModelError> {
        self.model_service.similarity(req).await
    }

    // ===== 参数解析服务 =====

    async fn resolve_parameters(
        &self,
        template: &str,
        user_args: &[String],
        snapshot: &ParameterSnapshot,
    ) -> Result<String, HostApiError> {
        self.parameter_resolver
            .resolve(template, user_args, snapshot)
            .await
            .map_err(|e| HostApiError::ParameterResolutionFailed {
                reason: e.to_string(),
            })
    }

    fn count_user_parameters(&self, template: &str) -> usize {
        self.parameter_resolver.count_user_parameters(template)
    }

    fn has_system_parameters(&self, template: &str) -> bool {
        self.parameter_resolver.has_system_parameters(template)
    }

    // ===== 定时器服务 =====

    async fn set_timeout(
        &self,
        plugin_id: &str,
        delay: std::time::Duration,
        callback: TimerCallback,
    ) -> Result<TimerId, HostApiError> {
        let id = self.timer_manager.allocate_id();
        let owners = self.timer_owners.clone();
        let fired = Arc::new(AtomicBool::new(false));
        // 先于定时任务启动预插入归属，避免极短延迟在 insert 完成前触发导致条目泄漏。
        owners.insert(id, plugin_id.to_string());
        // 一次性定时器触发后归属即失效，由回调包装先标记已触发再移除条目。
        let wrapped: TimerCallback = {
            let owners = owners.clone();
            let fired = fired.clone();
            Arc::new(move |fired_id: TimerId| {
                fired.store(true, Ordering::Release);
                owners.remove(&fired_id);
                callback(fired_id);
            })
        };
        if let Err(e) = self
            .timer_manager
            .set_timer_with_id(id, delay, TimerMode::OneShot, wrapped)
            .await
        {
            owners.remove(&id);
            return Err(e);
        }
        self.finish_timer_registration(id, Some(fired.as_ref()))
            .await
    }

    async fn set_interval(
        &self,
        plugin_id: &str,
        interval: std::time::Duration,
        callback: TimerCallback,
    ) -> Result<TimerId, HostApiError> {
        let id = self.timer_manager.allocate_id();
        // 先于定时任务启动预插入归属，失败时回滚；避免任务启动瞬间的归属空窗。
        self.timer_owners.insert(id, plugin_id.to_string());
        if let Err(e) = self
            .timer_manager
            .set_timer_with_id(id, interval, TimerMode::Interval, callback)
            .await
        {
            self.timer_owners.remove(&id);
            return Err(e);
        }
        self.finish_timer_registration(id, None).await
    }

    /// 取消指定插件的指定定时器。
    /// 未知 ID（从未创建 / 已触发移除）幂等成功；仅归属明确属于他插件时返回错误。
    /// 参数：plugin_id - 请求取消的插件；id - 定时器 ID。
    async fn cancel_timer(&self, plugin_id: &str, id: TimerId) -> Result<(), HostApiError> {
        match self
            .timer_owners
            .get(&id)
            .map(|entry| entry.value().clone())
        {
            // 未知 ID：幂等成功（防御性重复取消 / 已触发移除后取消）。
            None => Ok(()),
            Some(owner) if owner == plugin_id => {
                self.timer_owners.remove(&id);
                self.timer_manager.cancel_timer(id).await
            }
            Some(owner) => Err(HostApiError::ExecutionFailed {
                service: "timer".to_string(),
                reason: format!("定时器 {id:?} 属于插件 {owner}，插件 {plugin_id} 无权取消"),
            }),
        }
    }

    /// 取消指定插件的全部定时器（不影响其他插件的定时器）。
    /// 语义：best-effort——逐个取消，单个失败记录首错并继续，最后统一返回。
    async fn cancel_all_timers(&self, plugin_id: &str) -> Result<(), HostApiError> {
        let ids: Vec<TimerId> = self
            .timer_owners
            .iter()
            .filter(|entry| entry.value() == plugin_id)
            .map(|entry| *entry.key())
            .collect();
        let mut first_err: Option<HostApiError> = None;
        for id in ids {
            self.timer_owners.remove(&id);
            if let Err(e) = self.timer_manager.cancel_timer(id).await {
                first_err.get_or_insert(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // ===== 资源管理（插件作用域） =====

    async fn resource_upload(
        &self,
        plugin_id: &str,
        resource_id: &str,
        file_path: &str,
        max_size: Option<u64>,
    ) -> Result<String, HostApiError> {
        let storage_path = build_resource_path(plugin_id, Some(resource_id))?;
        let effective_max = max_size
            .unwrap_or(DEFAULT_RESOURCE_UPLOAD_MAX_BYTES)
            .min(HARD_RESOURCE_UPLOAD_MAX_BYTES);

        if is_windows_device_or_pipe_path(file_path) {
            return Err(HostApiError::StorageOperationFailed {
                file: file_path.to_string(),
                reason: "拒绝读取设备路径或命名管道".to_string(),
            });
        }

        let path = Path::new(file_path);
        let metadata =
            tokio::fs::metadata(path)
                .await
                .map_err(|e| HostApiError::StorageOperationFailed {
                    file: file_path.to_string(),
                    reason: format!("读取文件元数据失败: {}", e),
                })?;
        if !metadata.is_file() {
            return Err(HostApiError::StorageOperationFailed {
                file: file_path.to_string(),
                reason: "仅允许上传普通文件（拒绝目录、设备路径或命名管道）".to_string(),
            });
        }
        if metadata.len() > effective_max {
            return Err(HostApiError::QuotaExceeded {
                reason: format!(
                    "文件大小 {} 超过上传限制 {} 字节",
                    metadata.len(),
                    effective_max
                ),
            });
        }

        let file = tokio::fs::File::open(path).await.map_err(|e| {
            HostApiError::StorageOperationFailed {
                file: file_path.to_string(),
                reason: format!("打开文件失败: {}", e),
            }
        })?;
        let open_meta =
            file.metadata()
                .await
                .map_err(|e| HostApiError::StorageOperationFailed {
                    file: file_path.to_string(),
                    reason: format!("读取已打开文件元数据失败: {}", e),
                })?;
        if !open_meta.is_file() {
            return Err(HostApiError::StorageOperationFailed {
                file: file_path.to_string(),
                reason: "仅允许上传普通文件（拒绝目录、设备路径或命名管道）".to_string(),
            });
        }
        let std_file = file
            .try_into_std()
            .map_err(|_| HostApiError::StorageOperationFailed {
                file: file_path.to_string(),
                reason: "文件句柄存在未完成异步操作，无法校验文件类型".to_string(),
            })?;
        if !self.platform.system_info.is_regular_disk_file(&std_file) {
            return Err(HostApiError::StorageOperationFailed {
                file: file_path.to_string(),
                reason: "仅允许上传磁盘普通文件（拒绝设备句柄或命名管道）".to_string(),
            });
        }
        let file = tokio::fs::File::from_std(std_file);
        if open_meta.len() > effective_max {
            return Err(HostApiError::QuotaExceeded {
                reason: format!(
                    "文件大小 {} 超过上传限制 {} 字节",
                    open_meta.len(),
                    effective_max
                ),
            });
        }

        let mut limited = file.take(effective_max.saturating_add(1));
        let mut data = Vec::with_capacity(open_meta.len().min(effective_max) as usize);
        limited
            .read_to_end(&mut data)
            .await
            .map_err(|e| HostApiError::StorageOperationFailed {
                file: file_path.to_string(),
                reason: format!("读取文件失败: {}", e),
            })?;
        if (data.len() as u64) > effective_max {
            return Err(HostApiError::QuotaExceeded {
                reason: format!(
                    "文件读取字节数 {} 超过上传限制 {} 字节",
                    data.len(),
                    effective_max
                ),
            });
        }

        let quota_lock = self.disk_quota_lock(plugin_id);
        let _quota_guard = quota_lock.lock().await;
        let existing_bytes = self.existing_resource_file_len(&storage_path).await;
        let cache_root = self.resolve_cache_root().ok();
        let projected = self
            .ensure_plugin_disk_quota(plugin_id, cache_root, existing_bytes, data.len() as u64)
            .await?;

        let storage = self.storage.clone();
        storage.upload(&storage_path, &data).await.map_err(|e| {
            HostApiError::StorageOperationFailed {
                file: storage_path,
                reason: e.to_string(),
            }
        })?;
        self.disk_usage_bytes
            .insert(plugin_id.to_string(), projected);
        Ok(resource_id.to_string())
    }

    async fn resource_put(
        &self,
        plugin_id: &str,
        resource_id: &str,
        data: &[u8],
    ) -> Result<(), HostApiError> {
        let storage_path = build_resource_path(plugin_id, Some(resource_id))?;
        let quota_lock = self.disk_quota_lock(plugin_id);
        let _quota_guard = quota_lock.lock().await;
        let existing_bytes = self.existing_resource_file_len(&storage_path).await;
        let cache_root = self.resolve_cache_root().ok();
        let projected = self
            .ensure_plugin_disk_quota(plugin_id, cache_root, existing_bytes, data.len() as u64)
            .await?;

        let storage: Arc<dyn StorageService> = self.storage.clone();
        storage.upload(&storage_path, data).await.map_err(|e| {
            HostApiError::StorageOperationFailed {
                file: storage_path,
                reason: e.to_string(),
            }
        })?;
        self.disk_usage_bytes
            .insert(plugin_id.to_string(), projected);
        Ok(())
    }

    async fn resource_get(
        &self,
        plugin_id: &str,
        resource_id: &str,
    ) -> Result<Vec<u8>, HostApiError> {
        let path = build_resource_path(plugin_id, Some(resource_id))?;
        let storage = self.storage.clone();
        storage
            .download(&path)
            .await
            .map_err(|e| HostApiError::StorageOperationFailed {
                file: path,
                reason: e.to_string(),
            })?
            .ok_or_else(|| HostApiError::ResourceNotFound {
                id: resource_id.to_string(),
            })
    }

    async fn resource_delete(
        &self,
        plugin_id: &str,
        resource_id: &str,
    ) -> Result<(), HostApiError> {
        let path = build_resource_path(plugin_id, Some(resource_id))?;
        let quota_lock = self.disk_quota_lock(plugin_id);
        let _quota_guard = quota_lock.lock().await;
        let existing_bytes = self.existing_resource_file_len(&path).await;
        let storage = self.storage.clone();
        storage
            .delete(&path)
            .await
            .map_err(|e| HostApiError::StorageOperationFailed {
                file: path,
                reason: e.to_string(),
            })?;
        self.subtract_cached_disk_usage(plugin_id, existing_bytes);
        Ok(())
    }

    async fn resource_list(&self, plugin_id: &str) -> Result<Vec<String>, HostApiError> {
        let prefix = build_resource_path(plugin_id, None)?;
        let storage = self.storage.clone();
        storage
            .list(&prefix)
            .await
            .map_err(|e| HostApiError::StorageOperationFailed {
                file: prefix,
                reason: e.to_string(),
            })
    }

    // ===== 本地缓存（插件作用域） =====

    async fn cache_put(
        &self,
        plugin_id: &str,
        domain: &str,
        key: &str,
        data: &[u8],
    ) -> Result<(), HostApiError> {
        let cache_root = self.resolve_cache_root()?;
        let path = build_cache_path(&cache_root, plugin_id, domain, key)?;
        let quota_lock = self.disk_quota_lock(plugin_id);
        let _quota_guard = quota_lock.lock().await;
        let existing_bytes = regular_file_len(Path::new(&path)).await;
        let projected = self
            .ensure_plugin_disk_quota(
                plugin_id,
                Some(cache_root),
                existing_bytes,
                data.len() as u64,
            )
            .await?;

        if let Some(parent) = std::path::Path::new(&path).parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                HostApiError::StorageOperationFailed {
                    file: path.clone(),
                    reason: format!("创建缓存目录失败: {}", e),
                }
            })?;
        }
        tokio::fs::write(&path, data)
            .await
            .map_err(|e| HostApiError::StorageOperationFailed {
                file: path,
                reason: format!("写入缓存文件失败: {}", e),
            })?;
        self.disk_usage_bytes
            .insert(plugin_id.to_string(), projected);
        Ok(())
    }

    async fn cache_get(
        &self,
        plugin_id: &str,
        domain: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, HostApiError> {
        let cache_root = self.resolve_cache_root()?;
        let path = build_cache_path(&cache_root, plugin_id, domain, key)?;
        match tokio::fs::read(&path).await {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(HostApiError::StorageOperationFailed {
                file: path,
                reason: format!("读取缓存文件失败: {}", e),
            }),
        }
    }

    async fn cache_delete(
        &self,
        plugin_id: &str,
        domain: &str,
        key: &str,
    ) -> Result<(), HostApiError> {
        let cache_root = self.resolve_cache_root()?;
        let path = build_cache_path(&cache_root, plugin_id, domain, key)?;
        let quota_lock = self.disk_quota_lock(plugin_id);
        let _quota_guard = quota_lock.lock().await;
        let existing_bytes = regular_file_len(Path::new(&path)).await;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                self.subtract_cached_disk_usage(plugin_id, existing_bytes);
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(HostApiError::StorageOperationFailed {
                file: path,
                reason: format!("删除缓存文件失败: {}", e),
            }),
        }
    }

    async fn cache_cleanup(
        &self,
        plugin_id: &str,
        domain: &str,
        max_entries: usize,
    ) -> Result<(), HostApiError> {
        let cache_root = self.resolve_cache_root()?;
        let domain_dir = build_cache_domain_dir(&cache_root, plugin_id, domain)?;
        let domain_dir_display = domain_dir.to_string_lossy().to_string();

        let quota_lock = self.disk_quota_lock(plugin_id);
        let _quota_guard = quota_lock.lock().await;

        // 若目录尚未创建或为失效符号链接则无可淘汰条目；若存在则用 canonicalize 复核防软链/联接逃逸。
        let canonical_domain_dir = match tokio::fs::canonicalize(&domain_dir).await {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(cache_dir_error(&domain_dir_display, e)),
        };
        let plugin_root = std::path::Path::new(&cache_root).join(plugin_id);
        let canonical_plugin_root = tokio::fs::canonicalize(&plugin_root)
            .await
            .map_err(|e| cache_dir_error(&plugin_root.to_string_lossy(), e))?;
        if canonical_domain_dir == canonical_plugin_root
            || !canonical_domain_dir.starts_with(&canonical_plugin_root)
        {
            return Err(HostApiError::PathTraversalRejected {
                path: domain.to_string(),
            });
        }

        // 收集全部条目（含两级分片目录）及其修改时间与字节大小
        let mut entries: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = Vec::new();
        let mut shards = match tokio::fs::read_dir(&canonical_domain_dir).await {
            Ok(shards) => shards,
            // 缓存域目录尚未创建：无可淘汰条目
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(cache_dir_error(&domain_dir_display, e)),
        };
        while let Some(shard) = shards
            .next_entry()
            .await
            .map_err(|e| cache_dir_error(&domain_dir_display, e))?
        {
            let file_type = shard
                .file_type()
                .await
                .map_err(|e| cache_dir_error(&domain_dir_display, e))?;
            if !file_type.is_dir() {
                continue;
            }
            let shard_dir = shard.path();
            let shard_dir_display = shard_dir.to_string_lossy().to_string();
            let mut files = tokio::fs::read_dir(&shard_dir)
                .await
                .map_err(|e| cache_dir_error(&shard_dir_display, e))?;
            while let Some(file) = files
                .next_entry()
                .await
                .map_err(|e| cache_dir_error(&shard_dir_display, e))?
            {
                let file_path = file.path();
                let metadata = file
                    .metadata()
                    .await
                    .map_err(|e| cache_dir_error(&file_path.to_string_lossy(), e))?;
                if metadata.is_file() {
                    entries.push((
                        metadata.modified().unwrap_or(std::time::UNIX_EPOCH),
                        metadata.len(),
                        file_path,
                    ));
                }
            }
        }

        if entries.len() <= max_entries {
            return Ok(());
        }
        entries.sort_by_key(|(mtime, _, _)| *mtime);
        let excess = entries.len() - max_entries;
        let mut removed_bytes = 0u64;
        for (_, size, path) in entries.into_iter().take(excess) {
            // 淘汰失败不阻断清理：残留条目由下次清理继续处理
            if tokio::fs::remove_file(&path).await.is_ok() {
                removed_bytes = removed_bytes.saturating_add(size);
            }
        }
        self.subtract_cached_disk_usage(plugin_id, removed_bytes);
        Ok(())
    }

    // ===== 推送式回调注册（插件作用域） =====

    fn register_hotkey_callback(
        &self,
        plugin_id: &str,
        id: &str,
        filter: HotkeyEventFilter,
        callback: HotkeyCallback,
    ) {
        let prefixed = format!("{}:{}", plugin_id, id);
        self.platform
            .hotkey_manager
            .register_callback(&prefixed, filter, callback);
    }

    fn unregister_hotkey_callback(&self, plugin_id: &str, id: &str) {
        let prefixed = format!("{}:{}", plugin_id, id);
        self.platform.hotkey_manager.unregister_callback(&prefixed);
    }

    fn register_installation_callback(
        &self,
        plugin_id: &str,
        id: &str,
        callback: InstallationCallback,
    ) {
        let prefixed = format!("{}:{}", plugin_id, id);
        self.platform
            .installation_monitor
            .register_callback(&prefixed, callback);
    }

    fn unregister_installation_callback(&self, plugin_id: &str, id: &str) {
        let prefixed = format!("{}:{}", plugin_id, id);
        self.platform
            .installation_monitor
            .unregister_callback(&prefixed);
    }

    fn register_focus_callback(&self, plugin_id: &str, id: &str, callback: FocusCallback) {
        let prefixed = format!("{}:{}", plugin_id, id);
        self.platform
            .focus_monitor
            .register_callback(&prefixed, callback);
    }

    fn unregister_focus_callback(&self, plugin_id: &str, id: &str) {
        let prefixed = format!("{}:{}", plugin_id, id);
        self.platform.focus_monitor.unregister_callback(&prefixed);
    }
}

/// HostApi 构建器，用于链式配置平台端口与宿主级服务并构建 HostApi 实例。
pub struct HostApiBuilder {
    icon_cache_dir: String,
    platform: Option<PlatformServices>,
    parameter_resolver: Option<Arc<dyn ParameterResolver>>,
    timer_manager: Option<Arc<dyn TimerManager>>,
    storage_service: Option<Arc<dyn StorageService>>,
    app_resource: Option<Arc<AppResourceService>>,
    model_service: Option<Arc<dyn ModelService>>,
    notify_callback: Option<Arc<dyn Fn(String, String) + Send + Sync + 'static>>,
    hide_window_callback: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    show_window_callback: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    is_window_visible_callback: Option<Arc<dyn Fn() -> bool + Send + Sync + 'static>>,
    set_window_position_callback: Option<Arc<dyn Fn(i32, i32) + Send + Sync + 'static>>,
}

impl HostApiBuilder {
    /// 创建 HostApiBuilder 实例。
    /// 参数：icon_cache_dir - 图标缓存目录。
    /// 返回：HostApiBuilder 实例。
    pub fn new(icon_cache_dir: String) -> Self {
        Self {
            icon_cache_dir,
            platform: None,
            parameter_resolver: None,
            timer_manager: None,
            storage_service: None,
            app_resource: None,
            model_service: None,
            notify_callback: None,
            hide_window_callback: None,
            show_window_callback: None,
            is_window_visible_callback: None,
            set_window_position_callback: None,
        }
    }

    /// 注入平台端口（PlatformServices）。
    /// 由平台 crate 的统一工厂（如 windows_platform_services）或 mock 桩构造。
    /// 参数：services - 平台实现统一集合。
    /// 返回：Self（支持链式调用）。
    pub fn platform(mut self, services: PlatformServices) -> Self {
        self.platform = Some(services);
        self
    }

    /// 设置参数解析器（宿主级默认实现，非平台面）。
    /// 参数：parameter_resolver - 参数解析器实例。
    /// 返回：Self（支持链式调用）。
    pub fn parameter_resolver(mut self, parameter_resolver: Arc<dyn ParameterResolver>) -> Self {
        self.parameter_resolver = Some(parameter_resolver);
        self
    }

    /// 设置定时器管理器（宿主级 tokio 实现，非平台面）。
    /// 参数：timer_manager - 定时器管理器实例。
    /// 返回：Self（支持链式调用）。
    pub fn timer_manager(mut self, timer_manager: Arc<dyn TimerManager>) -> Self {
        self.timer_manager = Some(timer_manager);
        self
    }

    /// 设置存储服务（宿主级，由宿主装配）。
    /// 参数：storage_service - 存储服务实例。
    /// 返回：Self（支持链式调用）。
    pub fn storage_service(mut self, storage_service: Arc<dyn StorageService>) -> Self {
        self.storage_service = Some(storage_service);
        self
    }

    /// 设置应用资源服务（宿主级）。
    /// 参数：app_resource - 应用资源服务实例。
    /// 返回：Self（支持链式调用）。
    pub fn app_resource(mut self, app_resource: Arc<AppResourceService>) -> Self {
        self.app_resource = Some(app_resource);
        self
    }

    /// 设置模型服务（宿主级）。
    /// 参数：model_service - 模型服务实例。
    /// 返回：Self（支持链式调用）。
    pub fn model_service(mut self, model_service: Arc<dyn ModelService>) -> Self {
        self.model_service = Some(model_service);
        self
    }

    /// 设置通知回调，宿主层在初始化时注入平台通知实现。
    /// 参数：callback - 接收 (title, message) 的通知回调。
    /// 返回：Self（支持链式调用）。
    pub fn notify_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn(String, String) + Send + Sync + 'static,
    {
        self.notify_callback = Some(Arc::new(callback));
        self
    }

    /// 设置隐藏窗口回调，宿主层在初始化时注入窗口控制实现。
    /// 参数：callback - 隐藏搜索窗口的回调。
    /// 返回：Self（支持链式调用）。
    pub fn hide_window_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.hide_window_callback = Some(Arc::new(callback));
        self
    }

    /// 设置显示窗口回调，宿主层在初始化时注入窗口控制实现。
    /// 参数：callback - 显示搜索窗口的回调。
    /// 返回：Self（支持链式调用）。
    pub fn show_window_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.show_window_callback = Some(Arc::new(callback));
        self
    }

    /// 设置查询窗口可见性回调，宿主层在初始化时注入窗口查询实现。
    /// 参数：callback - 返回窗口是否可见的回调。
    /// 返回：Self（支持链式调用）。
    pub fn is_window_visible_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        self.is_window_visible_callback = Some(Arc::new(callback));
        self
    }

    /// 设置窗口位置回调，宿主层在初始化时注入窗口定位实现。
    /// 参数：callback - 接收 (x, y) 物理像素坐标的回调。
    /// 返回：Self（支持链式调用）。
    pub fn set_window_position_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn(i32, i32) + Send + Sync + 'static,
    {
        self.set_window_position_callback = Some(Arc::new(callback));
        self
    }

    /// 构建 HostApi 实例。
    /// 参数：无。
    /// 返回：构建完成的 HostApi 实例，如果缺少必需组件则返回 HostApiBuildError。
    pub fn build(self) -> Result<HostApi, HostApiBuildError> {
        let icon_cache = Arc::new(IconCacheService::new(self.icon_cache_dir));
        icon_cache.init();
        Ok(HostApi {
            handles: DashMap::new(),
            platform: self
                .platform
                .ok_or(HostApiBuildError::MissingComponent("platform"))?,
            icon_cache,
            parameter_resolver: self
                .parameter_resolver
                .ok_or(HostApiBuildError::MissingComponent("parameter_resolver"))?,
            timer_manager: self
                .timer_manager
                .ok_or(HostApiBuildError::MissingComponent("timer_manager"))?,
            timer_owners: Arc::new(DashMap::new()),
            storage: self
                .storage_service
                .ok_or(HostApiBuildError::MissingComponent("storage_service"))?,
            app_resource: self
                .app_resource
                .ok_or(HostApiBuildError::MissingComponent("app_resource"))?,
            model_service: self
                .model_service
                .ok_or(HostApiBuildError::MissingComponent("model_service"))?,
            theme_mode: Arc::new(RwLock::new("system".to_string())),
            notify_callback: RwLock::new(
                self.notify_callback
                    .ok_or(HostApiBuildError::MissingComponent("notify_callback"))?,
            ),
            hide_window_callback: RwLock::new(
                self.hide_window_callback
                    .ok_or(HostApiBuildError::MissingComponent("hide_window_callback"))?,
            ),
            show_window_callback: RwLock::new(
                self.show_window_callback
                    .ok_or(HostApiBuildError::MissingComponent("show_window_callback"))?,
            ),
            is_window_visible_callback: RwLock::new(self.is_window_visible_callback.ok_or(
                HostApiBuildError::MissingComponent("is_window_visible_callback"),
            )?),
            set_window_position_callback: RwLock::new(self.set_window_position_callback.ok_or(
                HostApiBuildError::MissingComponent("set_window_position_callback"),
            )?),
            plugin_disk_quota_bytes: AtomicU64::new(DEFAULT_PLUGIN_DISK_QUOTA_BYTES),
            disk_quota_locks: DashMap::new(),
            disk_usage_bytes: DashMap::new(),
        })
    }
}

impl HostApi {
    /// 查询存储目录下已有普通资源文件的字节大小（非普通文件或不存在返回 `0`）。
    async fn existing_resource_file_len(&self, storage_rel_path: &str) -> u64 {
        let root = self.storage.target_dir_path();
        if root.trim().is_empty() {
            return 0;
        }
        regular_file_len(&Path::new(&root).join(storage_rel_path)).await
    }
}

/// 判断给定路径字符串是否为 Windows 设备命名空间、管道路径或保留 DOS/控制台设备名。
/// 参数：`file_path` - 待检查的原始文件路径。
/// 返回：命中设备路径、命名管道或保留名返回 `true`（合法 `\\?\C:\...` 磁盘路径返回 `false`）。
fn is_windows_device_or_pipe_path(file_path: &str) -> bool {
    #[cfg(windows)]
    {
        let normalized = file_path.trim().replace('/', "\\");
        let lower = normalized.to_ascii_lowercase();

        if lower == r"\\."
            || lower.starts_with(r"\\.\")
            || lower == r"\\?\pipe"
            || lower.starts_with(r"\\?\pipe\")
            || lower == r"\\?\globalroot"
            || lower.starts_with(r"\\?\globalroot\")
            || lower == r"\??"
            || lower.starts_with(r"\??\")
        {
            return true;
        }

        if let Some(unc_rest) = lower.strip_prefix(r"\\?\unc\").or_else(|| {
            (!lower.starts_with(r"\\?\") && !lower.starts_with(r"\\.\"))
                .then(|| lower.strip_prefix(r"\\"))
                .flatten()
        }) {
            let mut segments = unc_rest.split('\\').filter(|s| !s.is_empty());
            if let (Some(_host), Some(share)) = (segments.next(), segments.next())
                && share == "pipe"
            {
                return true;
            }
        }

        if let Some(file_name) = Path::new(&normalized).file_name().and_then(|n| n.to_str()) {
            let stem = file_name
                .split('.')
                .next()
                .unwrap_or(file_name)
                .trim_end_matches([' ', ':']);
            if matches!(
                stem.to_ascii_uppercase().as_str(),
                "CON"
                    | "CONIN$"
                    | "CONOUT$"
                    | "PRN"
                    | "AUX"
                    | "NUL"
                    | "COM1"
                    | "COM2"
                    | "COM3"
                    | "COM4"
                    | "COM5"
                    | "COM6"
                    | "COM7"
                    | "COM8"
                    | "COM9"
                    | "LPT1"
                    | "LPT2"
                    | "LPT3"
                    | "LPT4"
                    | "LPT5"
                    | "LPT6"
                    | "LPT7"
                    | "LPT8"
                    | "LPT9"
            ) {
                return true;
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        let _ = file_path;
        false
    }
}

/// 读取普通文件当前字节大小（不跟随符号链接；不存在或非普通文件返回 `0`）。
async fn regular_file_len(path: &Path) -> u64 {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => 0,
    }
}

/// 统计目录下所有普通文件的总字节数（不跟随符号链接；目录不存在或为符号链接返回 `0`）。
fn sum_dir_bytes(dir: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return 0;
    };
    if !meta.is_dir() {
        return 0;
    }
    walkdir::WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .map(|meta| meta.len())
        .fold(0u64, |acc, len| acc.saturating_add(len))
}

/// 将缓存目录操作失败映射为宿主 API 错误。
/// 参数：file - 用于定位问题的缓存路径；e - 底层 IO 错误。
fn cache_dir_error(file: &str, e: std::io::Error) -> HostApiError {
    HostApiError::StorageOperationFailed {
        file: file.to_string(),
        reason: e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
    use hare_plugin_api::services::path::PathResolver;
    use hare_plugin_api::services::system::SystemInfoProvider;
    use hare_plugin_api::services::theme::{Theme, ThemeProvider};
    use hare_plugin_api::services::timer::TokioTimerManager;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct TestThemeProvider;

    impl ThemeProvider for TestThemeProvider {
        fn current_system_theme(&self) -> Result<Theme, HostApiError> {
            Ok(Theme::Light)
        }
    }

    struct TestCachePathResolver {
        cache_dir: PathBuf,
    }

    impl PathResolver for TestCachePathResolver {
        fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError> {
            match path {
                KnownPath::AppCacheDir => Ok(self.cache_dir.to_string_lossy().to_string()),
                _ => Ok(String::new()),
            }
        }
    }

    fn test_host_api_with_cache(
        cache_dir: PathBuf,
        timer_manager: Arc<dyn TimerManager>,
    ) -> Arc<HostApi> {
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        platform.path_resolver = Arc::new(TestCachePathResolver { cache_dir });
        let api = HostApi::builder("mock_icons".to_string())
            .platform(platform)
            .parameter_resolver(Arc::new(StubParameterResolver))
            .timer_manager(timer_manager)
            .storage_service(Arc::new(StubStorageService))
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

    /// 模拟可观测预插入与失败回滚的定时器管理器（复现立即触发及错误回滚场景）。
    struct ImmediateFireTimerManager {
        next_id: std::sync::atomic::AtomicU64,
        fail: AtomicBool,
        fire_sync: AtomicBool,
        owners_probe: std::sync::OnceLock<Arc<DashMap<TimerId, String>>>,
        observed_pre_inserted: AtomicBool,
    }

    impl ImmediateFireTimerManager {
        fn new(fail: bool, fire_sync: bool) -> Self {
            Self {
                next_id: std::sync::atomic::AtomicU64::new(1),
                fail: AtomicBool::new(fail),
                fire_sync: AtomicBool::new(fire_sync),
                owners_probe: std::sync::OnceLock::new(),
                observed_pre_inserted: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl TimerManager for ImmediateFireTimerManager {
        fn allocate_id(&self) -> TimerId {
            TimerId::new(self.next_id.fetch_add(1, Ordering::SeqCst))
        }

        async fn set_timer_with_id(
            &self,
            id: TimerId,
            _delay: std::time::Duration,
            _mode: TimerMode,
            callback: TimerCallback,
        ) -> Result<(), HostApiError> {
            if let Some(owners) = self.owners_probe.get()
                && owners.contains_key(&id)
            {
                self.observed_pre_inserted.store(true, Ordering::SeqCst);
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err(HostApiError::ExecutionFailed {
                    service: "timer".to_string(),
                    reason: "injected error".to_string(),
                });
            }
            if self.fire_sync.load(Ordering::SeqCst) {
                // 模拟定时器任务在 set_timer_with_id 返回前已调度触发
                callback(id);
            }
            Ok(())
        }

        async fn cancel_timer(&self, _id: TimerId) -> Result<(), HostApiError> {
            Ok(())
        }

        async fn cancel_all(&self) -> Result<(), HostApiError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn cache_path_and_cleanup_reject_domain_traversal_and_drive_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_root = tmp.path().join("plugin-cache");
        let outside_shard = cache_root.join("outside").join("aa");
        std::fs::create_dir_all(&outside_shard).unwrap();
        let sentinel = outside_shard.join("sentinel.bin");
        std::fs::write(&sentinel, b"keep-me").unwrap();

        let api = test_host_api_with_cache(cache_root.clone(), Arc::new(TokioTimerManager::new()));
        let handle = api.register("com.a.p", PluginSdkConfig::default());

        let err = handle.cache_cleanup("../outside", 0).await.unwrap_err();
        assert!(
            matches!(err, HostApiError::PathTraversalRejected { .. }),
            "预期 PathTraversalRejected，实际为 {err:?}"
        );
        assert!(sentinel.exists(), "外层哨兵文件绝不能被 cache_cleanup 删除");

        let drive_err = handle.cache_cleanup("C:/Windows", 0).await.unwrap_err();
        assert!(
            matches!(drive_err, HostApiError::PathTraversalRejected { .. }),
            "预期 PathTraversalRejected，实际为 {drive_err:?}"
        );

        let put_err = handle.cache_put("../outside", "k", b"x").await.unwrap_err();
        assert!(matches!(
            put_err,
            HostApiError::PathTraversalRejected { .. }
        ));

        // 构造合法 plugin 目录下的符号链接/联接指向 outside，验证 canonicalize 复核生效
        let plugin_dir = cache_root.join("com.a.p");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let escaped_domain = plugin_dir.join("linked");
        let outside_domain = cache_root.join("outside");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_domain, &escaped_domain).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let status = std::process::Command::new("cmd")
                .creation_flags(0x08000000)
                .args(["/C", "mklink", "/J"])
                .arg(&escaped_domain)
                .arg(&outside_domain)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("spawn mklink /J");
            assert!(status.success(), "mklink /J failed");
        }
        let link_err = handle.cache_cleanup("linked", 0).await.unwrap_err();
        assert!(
            matches!(link_err, HostApiError::PathTraversalRejected { .. }),
            "指向插件目录外的符号链接/联接应被拒绝: {link_err:?}"
        );
        assert!(sentinel.exists(), "软链逃逸目标的哨兵文件绝不能被删除");

        api.unregister("com.a.p");
    }

    #[tokio::test]
    async fn set_timeout_pre_inserts_timer_owners_without_leak_on_immediate_fire() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = Arc::new(ImmediateFireTimerManager::new(false, true));
        let api = test_host_api_with_cache(tmp.path().to_path_buf(), mgr.clone());
        let _ = mgr.owners_probe.set(api.timer_owners.clone());
        let handle = api.register("com.a.p", PluginSdkConfig::default());

        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = fired.clone();
        let _id = handle
            .set_timeout(
                std::time::Duration::ZERO,
                Arc::new(move |_| {
                    fired_clone.store(true, Ordering::SeqCst);
                }),
            )
            .await
            .unwrap();

        assert!(
            mgr.observed_pre_inserted.load(Ordering::SeqCst),
            "启动定时任务前必须已预插入 timer_owners"
        );
        assert!(fired.load(Ordering::SeqCst), "回调应当已触发");
        assert!(
            api.timer_owners.is_empty(),
            "一次性定时器立即触发后 timer_owners 不应残留归属条目"
        );
        api.unregister("com.a.p");
    }

    #[tokio::test]
    async fn set_timeout_and_set_interval_pre_insert_and_rollback_on_error() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = Arc::new(ImmediateFireTimerManager::new(true, false));
        let api = test_host_api_with_cache(tmp.path().to_path_buf(), mgr.clone());
        let _ = mgr.owners_probe.set(api.timer_owners.clone());
        let handle = api.register("com.a.p", PluginSdkConfig::default());

        assert!(
            handle
                .set_timeout(std::time::Duration::from_millis(10), Arc::new(|_| {}))
                .await
                .is_err()
        );
        assert!(
            mgr.observed_pre_inserted.load(Ordering::SeqCst),
            "set_timeout 调用 set_timer_with_id 前必须已预插入 timer_owners"
        );
        assert!(
            api.timer_owners.is_empty(),
            "set_timeout 失败后必须回滚 timer_owners"
        );

        mgr.observed_pre_inserted.store(false, Ordering::SeqCst);
        assert!(
            handle
                .set_interval(std::time::Duration::from_millis(100), Arc::new(|_| {}))
                .await
                .is_err()
        );
        assert!(
            mgr.observed_pre_inserted.load(Ordering::SeqCst),
            "set_interval 调用 set_timer_with_id 前必须已预插入 timer_owners"
        );
        assert!(
            api.timer_owners.is_empty(),
            "set_interval 失败后必须回滚 timer_owners"
        );

        // 也验证注入真实 TokioTimerManager 时因 <100ms 拒绝后同样回滚 timer_owners
        let real_api =
            test_host_api_with_cache(tmp.path().to_path_buf(), Arc::new(TokioTimerManager::new()));
        let real_handle = real_api.register("com.a.p", PluginSdkConfig::default());
        assert!(
            real_handle
                .set_interval(std::time::Duration::from_millis(50), Arc::new(|_| {}))
                .await
                .is_err()
        );
        assert!(real_api.timer_owners.is_empty());

        api.unregister("com.a.p");
        real_api.unregister("com.a.p");
    }

    #[tokio::test]
    async fn resource_upload_enforces_size_ceilings_and_rejects_non_regular_files() {
        use hare_plugin_api::services::storage::local_storage::LocalStorageService;
        use hare_plugin_api::services::storage::storage_service::StorageService;

        let tmp = tempfile::tempdir().unwrap();
        let cache_root = tmp.path().join("plugin-cache");
        let storage_root = tmp.path().join("storage");
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        platform.path_resolver = Arc::new(TestCachePathResolver {
            cache_dir: cache_root,
        });
        let storage: Arc<dyn StorageService> = Arc::new(LocalStorageService::new(&storage_root));
        let api = Arc::new(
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
        let handle = api.register("com.a.p", PluginSdkConfig::default());

        // 1. 拒绝目录
        let dir_err = handle
            .resource_upload("dir-res", &tmp.path().to_string_lossy(), None)
            .await
            .expect_err("目录不可上传");
        assert!(matches!(
            dir_err,
            HostApiError::StorageOperationFailed { .. }
        ));

        // 2. Windows 下拒绝设备路径（如 \\.\CON / \\.\NUL）
        #[cfg(windows)]
        {
            for dev in [r"\\.\CON", r"\\.\NUL"] {
                let dev_err = handle
                    .resource_upload("dev-res", dev, None)
                    .await
                    .expect_err(&format!("设备路径 {dev} 必须被拒绝"));
                assert!(
                    matches!(dev_err, HostApiError::StorageOperationFailed { .. }),
                    "期望 StorageOperationFailed，实际 {dev_err:?}"
                );
            }
        }

        // 3. maxSize=None 默认 16 MiB 上限
        let over_16mib = tmp.path().join("over-16mib.bin");
        std::fs::File::create(&over_16mib)
            .unwrap()
            .set_len(16 * 1024 * 1024 + 1)
            .unwrap();
        let err_16 = handle
            .resource_upload("over16", &over_16mib.to_string_lossy(), None)
            .await
            .expect_err("超过 16 MiB 默认上限应返回 QuotaExceeded");
        assert!(
            matches!(err_16, HostApiError::QuotaExceeded { .. }),
            "期望 QuotaExceeded，实际 {err_16:?}"
        );

        // 4. maxSize=Some(100 MiB) 仍受 64 MiB 绝对硬上限钳位
        let over_64mib = tmp.path().join("over-64mib.bin");
        std::fs::File::create(&over_64mib)
            .unwrap()
            .set_len(64 * 1024 * 1024 + 1)
            .unwrap();
        let err_64 = handle
            .resource_upload(
                "over64",
                &over_64mib.to_string_lossy(),
                Some(100 * 1024 * 1024),
            )
            .await
            .expect_err("超过 64 MiB 硬上限应返回 QuotaExceeded");
        assert!(
            matches!(err_64, HostApiError::QuotaExceeded { .. }),
            "期望 QuotaExceeded，实际 {err_64:?}"
        );

        // 5. 平台判定非磁盘普通文件（如字符设备/管道句柄）时必须拒绝上传
        /// 测试桩：仅限本测试用，固定判定所有句柄均非普通磁盘文件。
        struct RejectNonDiskSystemInfo;
        impl SystemInfoProvider for RejectNonDiskSystemInfo {
            fn list_system_fonts(&self) -> Vec<String> {
                Vec::new()
            }
            fn os_version(&self) -> Option<String> {
                None
            }
            fn is_regular_disk_file(&self, _file: &std::fs::File) -> bool {
                false
            }
        }

        let mut reject_platform = mock_platform_services();
        reject_platform.theme_provider = Arc::new(TestThemeProvider);
        reject_platform.system_info = Arc::new(RejectNonDiskSystemInfo);
        let reject_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(reject_platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(LocalStorageService::new(&storage_root)))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("构建拒绝非磁盘文件测试 HostApi 失败"),
        );
        let reject_handle = reject_api.register("com.a.p", PluginSdkConfig::default());
        let valid_candidate = tmp.path().join("candidate.bin");
        std::fs::write(&valid_candidate, b"hello").unwrap();
        let disk_err = reject_handle
            .resource_upload("non-disk", &valid_candidate.to_string_lossy(), None)
            .await
            .expect_err("is_regular_disk_file 返回 false 时必须拒绝上传");
        assert!(
            matches!(
                &disk_err,
                HostApiError::StorageOperationFailed { reason, .. }
                    if reason.contains("磁盘普通文件")
            ),
            "期望拒绝非磁盘文件错误，实际: {disk_err:?}"
        );
        reject_api.unregister("com.a.p");

        api.unregister("com.a.p");
    }

    #[tokio::test]
    async fn disk_quota_counts_resources_and_cache_together_and_allows_overwrite() {
        use hare_plugin_api::services::storage::local_storage::LocalStorageService;
        use hare_plugin_api::services::storage::storage_service::StorageService;

        let tmp = tempfile::tempdir().unwrap();
        let cache_root = tmp.path().join("plugin-cache");
        let storage_root = tmp.path().join("storage");
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        platform.path_resolver = Arc::new(TestCachePathResolver {
            cache_dir: cache_root,
        });
        let storage: Arc<dyn StorageService> = Arc::new(LocalStorageService::new(&storage_root));
        let api = Arc::new(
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
        api.set_plugin_disk_quota_for_test(1024);
        let handle = api.register("com.a.p", PluginSdkConfig::default());

        handle.resource_put("a.bin", &[1u8; 600]).await.unwrap();
        handle.cache_put("d", "k1", &[2u8; 300]).await.unwrap();

        let err_cache = handle.cache_put("d", "k2", &[3u8; 200]).await.unwrap_err();
        assert!(matches!(err_cache, HostApiError::QuotaExceeded { .. }));

        let err_res = handle.resource_put("b.bin", &[4u8; 200]).await.unwrap_err();
        assert!(matches!(err_res, HostApiError::QuotaExceeded { .. }));

        let small_file = tmp.path().join("upload-200b.bin");
        std::fs::write(&small_file, [5u8; 200]).unwrap();
        let err_upload = handle
            .resource_upload("c.bin", &small_file.to_string_lossy(), None)
            .await
            .unwrap_err();
        assert!(matches!(err_upload, HostApiError::QuotaExceeded { .. }));

        // 同名覆盖缩小体积（600 → 500，合计 800 <= 1024）应成功
        handle.resource_put("a.bin", &[1u8; 500]).await.unwrap();

        api.unregister("com.a.p");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_device_and_pipe_paths_blocked_upfront_while_verbatim_disk_path_allowed() {
        use hare_plugin_api::services::storage::local_storage::LocalStorageService;
        use hare_plugin_api::services::storage::storage_service::StorageService;

        let blocked = [
            r"\\.\CON",
            r"\\?\pipe\test_pipe",
            r"\\?\PIPE\test_pipe",
            r"//?/pipe/test_pipe",
            r"\\?\GLOBALROOT\Device\Null",
            r"\\?\globalroot\Device\HarddiskVolume1\test.bin",
            r"//?/globalroot/Device/Null",
            r"\??\C:\Windows\win.ini",
            r"/??/pipe/test_pipe",
            r"\\localhost\pipe\test_pipe",
            r"\\127.0.0.1\PIPE\my_pipe",
            r"//server/pipe/my_pipe",
            r"\\?\UNC\localhost\pipe\my_pipe",
            "CONIN$",
            "CONOUT$",
            "conin$",
            r"C:\tmp\CONOUT$.log",
        ];
        for path in blocked {
            assert!(
                is_windows_device_or_pipe_path(path),
                "路径 {path} 必须被前置设备/管道过滤拦截"
            );
        }

        let allowed = [
            r"\\?\C:\temp\valid.bin",
            r"\\?\D:\workspace\data\file.txt",
            r"C:\temp\valid.bin",
            r"C:\temp\console.log",
            r"C:\temp\conin.txt",
        ];
        for path in allowed {
            assert!(
                !is_windows_device_or_pipe_path(path),
                "合法磁盘路径 {path} 不应被误拦截"
            );
        }

        let tmp = tempfile::tempdir().unwrap();
        let storage_root = tmp.path().join("storage");
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        platform.path_resolver = Arc::new(TestCachePathResolver {
            cache_dir: tmp.path().join("plugin-cache"),
        });
        let storage: Arc<dyn StorageService> = Arc::new(LocalStorageService::new(&storage_root));
        let api = Arc::new(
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
        let handle = api.register("com.a.p", PluginSdkConfig::default());

        for path in [
            r"\\?\pipe\hare-nonexistent-pipe",
            r"\\?\GLOBALROOT\Device\Null",
            r"\??\C:\hare-nonexistent.bin",
            r"\\127.0.0.1\pipe\hare-nonexistent-pipe",
            "CONIN$",
            "CONOUT$",
        ] {
            let err = handle
                .resource_upload("blocked", path, None)
                .await
                .expect_err(&format!("路径 {path} 必须被拒绝"));
            assert!(
                matches!(
                    &err,
                    HostApiError::StorageOperationFailed { reason, .. }
                        if reason == "拒绝读取设备路径或命名管道"
                ),
                "路径 {path} 应在打开前被设备/管道前置拦截，实际: {err:?}"
            );
        }

        let valid_file = tmp.path().join("valid.bin");
        std::fs::write(&valid_file, b"hello-verbatim").unwrap();
        let verbatim_path = std::fs::canonicalize(&valid_file)
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(
            verbatim_path.starts_with(r"\\?\"),
            "canonicalize 应生成 \\\\?\\ 盘符路径，实际: {verbatim_path}"
        );
        handle
            .resource_upload("valid.bin", &verbatim_path, None)
            .await
            .expect("合法规范化 \\\\?\\<drive>:\\... 文件应允许上传");

        api.unregister("com.a.p");
    }

    /// 纵深防御：`purge_plugin_storage` 入口必须校验 `plugin_id` 为安全路径段，
    /// 传入含 `..` / 路径分隔符 / 空串的非法 `plugin_id` 时安全 no-op，绝不删除任何目录。
    #[tokio::test]
    async fn purge_plugin_storage_rejects_unsafe_plugin_id_and_deletes_nothing() {
        use hare_plugin_api::services::storage::local_storage::LocalStorageService;

        let tmp = tempfile::tempdir().unwrap();
        let storage_root = tmp.path().join("storage");
        let cache_root = tmp.path().join("plugin-cache");

        // 构造逃逸目标（若未校验，`resources/../escape` 与 `plugin-cache/../escape` 将命中以下目录）
        let storage_victim = storage_root.join("escape").join("victim.txt");
        let cache_victim = tmp.path().join("escape").join("victim.bin");
        let safe_resource = storage_root
            .join("resources")
            .join("com.safe.keep")
            .join("keep.txt");
        let safe_cache = cache_root.join("com.safe.keep").join("keep.bin");

        for (file, content) in [
            (&storage_victim, b"storage-victim".as_slice()),
            (&cache_victim, b"cache-victim".as_slice()),
            (&safe_resource, b"safe-res".as_slice()),
            (&safe_cache, b"safe-cache".as_slice()),
        ] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        platform.path_resolver = Arc::new(TestCachePathResolver {
            cache_dir: cache_root.clone(),
        });
        let storage: Arc<dyn StorageService> = Arc::new(LocalStorageService::new(&storage_root));
        let api = Arc::new(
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

        for unsafe_id in ["../escape", "..", "", "a/b", r"a\b", "C:evil"] {
            api.purge_plugin_storage(unsafe_id).await;
        }

        assert!(
            storage_victim.exists(),
            "非法 plugin_id 不得删除 resources 同级逃逸目录"
        );
        assert!(
            cache_victim.exists(),
            "非法 plugin_id 不得删除 plugin-cache 同级逃逸目录"
        );
        assert!(
            safe_resource.exists() && safe_cache.exists(),
            "非法 plugin_id 不得影响合法插件数据"
        );

        // 合法 plugin_id 正常清理自身目录，不影响逃逸目标
        api.purge_plugin_storage("com.safe.keep").await;
        assert!(!safe_resource.exists(), "合法插件资源目录应被清理");
        assert!(!safe_cache.exists(), "合法插件缓存目录应被清理");
        assert!(
            storage_victim.exists() && cache_victim.exists(),
            "合法清理不得波及外部目录"
        );
    }

    /// 回归测试 [H-27]：`purge_plugin_storage` 必须对 `storage.list` 返回的裸文件名
    /// 拼接作用域路径 `resources/<plugin_id>/<filename>` 后删除，绝不能误删 `<storage_root>/<filename>`。
    #[tokio::test]
    async fn purge_plugin_storage_scopes_listed_keys_and_preserves_storage_root_sentinel() {
        use hare_plugin_api::services::storage::local_storage::LocalStorageService;

        let tmp = tempfile::tempdir().unwrap();
        let storage_root = tmp.path().join("storage");
        let cache_root = tmp.path().join("plugin-cache");
        std::fs::create_dir_all(&storage_root).unwrap();

        let root_sentinel = storage_root.join("shared-name.txt");
        std::fs::write(&root_sentinel, b"must-stay").unwrap();

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        platform.path_resolver = Arc::new(TestCachePathResolver {
            cache_dir: cache_root,
        });
        let storage: Arc<dyn StorageService> = Arc::new(LocalStorageService::new(&storage_root));
        let api = Arc::new(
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

        let handle = api.register("com.a.p", PluginSdkConfig::default());
        handle
            .resource_put("shared-name.txt", b"plugin-data")
            .await
            .unwrap();
        let plugin_resource = storage_root
            .join("resources")
            .join("com.a.p")
            .join("shared-name.txt");
        assert!(plugin_resource.exists());

        api.purge_plugin_storage("com.a.p").await;

        assert!(
            !plugin_resource.exists(),
            "插件作用域内的资源文件必须被删除"
        );
        assert!(
            root_sentinel.exists(),
            "storage_root 根目录下同名哨兵文件绝不能被误删"
        );
        assert_eq!(std::fs::read(&root_sentinel).unwrap(), b"must-stay");
        api.unregister("com.a.p");
    }

    /// 回归测试 [M-17]：`Duration::ZERO` 一次性定时器在真实异步调度下不应因触发先于检查而误报取消错误。
    #[tokio::test]
    async fn zero_delay_set_timeout_never_fails_spuriously() {
        let tmp = tempfile::tempdir().unwrap();
        let api =
            test_host_api_with_cache(tmp.path().to_path_buf(), Arc::new(TokioTimerManager::new()));
        let handle = api.register("com.a.zero", PluginSdkConfig::default());

        let fired_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total = 200usize;
        for _ in 0..total {
            let counter = fired_count.clone();
            handle
                .set_timeout(
                    std::time::Duration::ZERO,
                    Arc::new(move |_| {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }),
                )
                .await
                .expect("Duration::ZERO 一次性定时器绝不应误报并发取消错误");
        }

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while fired_count.load(Ordering::SeqCst) < total {
            assert!(
                tokio::time::Instant::now() < deadline,
                "所有 Duration::ZERO 定时器应在超时前触发完成，当前={}",
                fired_count.load(Ordering::SeqCst)
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(api.timer_owners.is_empty());
        api.unregister("com.a.zero");
    }

    /// 回归测试 [H-21]：磁盘配额缓存随增删与清理准确更新，释放空间后允许继续写入并在卸载时失效。
    #[tokio::test]
    async fn disk_quota_cache_updates_on_delete_cleanup_and_purge() {
        use hare_plugin_api::services::storage::local_storage::LocalStorageService;

        let tmp = tempfile::tempdir().unwrap();
        let cache_root = tmp.path().join("plugin-cache");
        let storage_root = tmp.path().join("storage");
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        platform.path_resolver = Arc::new(TestCachePathResolver {
            cache_dir: cache_root,
        });
        let storage: Arc<dyn StorageService> = Arc::new(LocalStorageService::new(&storage_root));
        let api = Arc::new(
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
        api.set_plugin_disk_quota_for_test(1000);
        let handle = api.register("com.a.quota", PluginSdkConfig::default());

        handle.resource_put("r1.bin", &[1u8; 400]).await.unwrap();
        handle
            .cache_put("d", "aa/k1.bin", &[2u8; 300])
            .await
            .unwrap();
        handle
            .cache_put("d", "aa/k2.bin", &[3u8; 250])
            .await
            .unwrap();
        assert_eq!(
            api.disk_usage_bytes.get("com.a.quota").map(|v| *v),
            Some(950)
        );

        // 超过 1000 字节应被拒绝且缓存值保持 950 不漂移
        let err = handle
            .cache_put("d", "aa/k3.bin", &[4u8; 100])
            .await
            .unwrap_err();
        assert!(matches!(err, HostApiError::QuotaExceeded { .. }));
        assert_eq!(
            api.disk_usage_bytes.get("com.a.quota").map(|v| *v),
            Some(950)
        );

        // 删除资源与单条缓存后配额实时释放
        handle.resource_delete("r1.bin").await.unwrap();
        assert_eq!(
            api.disk_usage_bytes.get("com.a.quota").map(|v| *v),
            Some(550)
        );
        handle.cache_delete("d", "aa/k1.bin").await.unwrap();
        assert_eq!(
            api.disk_usage_bytes.get("com.a.quota").map(|v| *v),
            Some(250)
        );

        // cache_cleanup 淘汰后继续实时扣减
        handle.cache_cleanup("d", 0).await.unwrap();
        assert_eq!(api.disk_usage_bytes.get("com.a.quota").map(|v| *v), Some(0));

        // 释放后可重新写入 900 字节；purge_plugin_storage 后缓存条目被移除
        handle.resource_put("r2.bin", &[5u8; 900]).await.unwrap();
        assert_eq!(
            api.disk_usage_bytes.get("com.a.quota").map(|v| *v),
            Some(900)
        );
        api.purge_plugin_storage("com.a.quota").await;
        assert!(api.disk_usage_bytes.get("com.a.quota").is_none());

        api.unregister("com.a.quota");
    }
}
