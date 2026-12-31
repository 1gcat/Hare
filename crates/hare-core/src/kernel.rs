//! 应用内核装配。
//!
//! 不依赖 UI 框架：宿主通过 `Host` 端口提供窗口、托盘与事件出口，
//! GPUI 宿主调用本模块完成初始化。
//! - `init` — 创建 HostApi、ConfigManager、PluginManager 并编排初始化顺序

use crate::builtin_plugin::config::auto_refresh_config::AutoRefreshSettings;
use hare_plugin_api::PluginContext;
use hare_plugin_api::host::PluginSdkConfig;
use hare_plugin_api::platform::PlatformServices;
use hare_plugin_api::services::AppResourceService;
use hare_plugin_api::services::hotkey::types::HotkeyEventFilter;
use hare_plugin_api::services::icon::icon_cache::MAX_PREHEAT_KEYS;
use hare_plugin_api::services::parameter::DefaultParameterResolver;
use hare_plugin_api::services::parameter::types::ParameterSnapshot;
use hare_plugin_api::services::storage::local_storage::LocalStorageService;
use hare_plugin_api::services::storage::storage_service::StorageService;
use hare_plugin_api::services::timer::TokioTimerManager;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info, warn};

use crate::cli_server::server::apply_enabled_with as apply_cli_server_enabled_with;
use crate::core::agent::AgentHistoryStore;
use crate::core::app_command;
use crate::core::config::bias_settings::{BiasSettings, bias_settings_to_rules};
use crate::core::config::event::{ConfigEventReceiver, create_plugin_event_bus};
use crate::core::config::{
    APPEARANCE_CONFIG_ID, AppearanceSettings, ConfigEvent, ConfigManager, GENERAL_CONFIG_ID,
    GeneralSettings, HOTKEY_CONFIG_ID, HotkeySettings, SMART_TRIGGER_CONFIG_ID,
    SmartTriggerSettings, settings_to_hotkey_config,
};
use crate::core::i18n::I18nManager;
use crate::plugin_framework::inspector::Inspector;
use crate::plugin_framework::plugin_manager::PluginManager;
use crate::plugin_framework::plugin_wake_executor::PluginWakeExecutor;
use crate::runtime;
use crate::sdk::HostApi;
use crate::state::app_state::AppState;
use crate::updater::{STARTUP_AUTO_CHECK_DELAY, handle_check_for_updates_command};
use crate::utils::trace_id::generate_trace_id;
use crate::window::{
    prepare_window_position, save_window_position_if_drag, save_window_position_value_if_drag,
};

/// 内核装配所需的目录。
pub struct KernelPaths {
    /// 应用数据目录（配置、插件、CLI token）。
    pub app_data_dir: String,
    /// 图标缓存目录。
    pub icon_cache_dir: String,
    /// 配置目录。
    pub config_dir: String,
    /// 资源目录（与 exe 同级，含 icons/ 与 locales/）。
    pub resource_dir: PathBuf,
}

/// 内核启动选项（测试与无窗口宿主可关闭后台任务）。
#[derive(Debug, Clone, Copy)]
pub struct KernelOptions {
    /// 是否启动定时自动刷新等后台任务；CLI 服务仍按配置启停。
    pub start_background_tasks: bool,
}

impl Default for KernelOptions {
    fn default() -> Self {
        Self {
            start_background_tasks: true,
        }
    }
}

/// 退出前清理：关闭插件、保存配置与运行态、注销全局快捷键、记录关闭日志。
/// 参数：`state` - 应用全局状态。
/// 返回：无。
pub async fn do_cleanup_before_exit(state: Arc<AppState>) {
    info!("执行退出前清理工作...");
    state
        .get_session_dispatcher()
        .shutdown_all_plugins(std::time::Duration::from_secs(2))
        .await;
    if let Some(plugin_manager) = state.try_get_plugin_manager() {
        plugin_manager
            .shutdown_all_third_party(std::time::Duration::from_secs(3))
            .await;
    }
    let config_manager = state.get_config_manager();
    if let Err(e) = config_manager.save_to_storage() {
        warn!("退出前配置保存失败: {}", e);
    }
    // 运行态（启动历史/查询亲和）落在独立文件，与用户配置分开保存
    config_manager.flush_runtime_state_async().await;
    // 注销全局快捷键和双击 Ctrl 监听器
    let host_api = state.get_host_api();
    if let Err(e) = host_api.unregister_all_hotkeys().await {
        warn!("退出前注销快捷键失败: {:?}", e);
    }
    crate::logging::log_application_shutdown();
    info!("退出前清理工作完成");
}

/// 启动宽延迟后执行一次后台版本更新检查。
///
/// 延迟 `STARTUP_AUTO_CHECK_DELAY`（20 秒）后再由 `UpdateManager::maybe_auto_check` 统一判定
/// 自动检查开关、游戏模式与墙钟冷却，避开冷启动网络/代理初始化与候选项预热高峰。
fn spawn_startup_update_check_task(state: Arc<AppState>) {
    runtime::spawn(async move {
        tokio::time::sleep(STARTUP_AUTO_CHECK_DELAY).await;
        if !state.is_auto_check_updates() {
            info!("通用设置已关闭自动检查更新，跳过启动版本检测");
            return;
        }
        state.updater().maybe_auto_check(&state);
    });
}

/// 定时自动刷新配置组件 ID。
const AUTO_REFRESH_CONFIG_ID: &str = "auto-refresh-config";

/// 计算距离下次自动刷新的剩余等待时长。
///
/// 参数：
/// - `interval_mins`：配置的刷新间隔（分钟；非有限值、`<= 0` 或折算后为 0 时视为禁用）。
/// - `elapsed`：距上次候选项刷新的已过去时长。
///
/// 返回：`None` 表示禁用定时刷新；`Some(Duration::ZERO)` 表示已到期；
/// 否则返回精确的剩余等待时长。
fn remaining_auto_refresh_wait(interval_mins: f64, elapsed: Duration) -> Option<Duration> {
    if !interval_mins.is_finite() || interval_mins <= 0.0 {
        return None;
    }
    let interval = Duration::try_from_secs_f64(interval_mins * 60.0).ok()?;
    if interval.is_zero() {
        return None;
    }
    Some(interval.saturating_sub(elapsed))
}

/// 等待 `auto-refresh-config` 相关配置变更或事件滞后通知（忽略无关组件事件）。
///
/// 参数：`rx` - `ConfigEvent` 广播接收端。
/// 返回：`true` 表示应重新读取配置并重算等待时长；`false` 表示广播通道已关闭，任务应退出。
async fn wait_auto_refresh_config_change(rx: &mut ConfigEventReceiver) -> bool {
    loop {
        match rx.recv().await {
            Ok(ConfigEvent::SettingsChanged { component_id, .. })
            | Ok(ConfigEvent::EnabledChanged { component_id, .. })
            | Ok(ConfigEvent::Registered { component_id, .. })
            | Ok(ConfigEvent::Unregistered { component_id })
                if component_id == AUTO_REFRESH_CONFIG_ID =>
            {
                return true;
            }
            Ok(_) => continue,
            Err(RecvError::Lagged(_)) => return true,
            Err(RecvError::Closed) => return false,
        }
    }
}

/// 启动事件驱动的定时自动刷新任务。
///
/// 依据 `auto-refresh-config` 的间隔配置（分钟，0=禁用）与 `SessionDispatcher.last_refresh`
/// 精确休眠剩余等待时长；禁用期间仅阻塞在配置变更事件上（零定时器唤醒），
/// 配置变更、广播滞后或休眠到期时重新核对时间基准并按需触发 `refresh_candidates`。
fn spawn_auto_refresh_task(state: Arc<AppState>) {
    let config_manager = state.get_config_manager();
    let mut event_rx = config_manager.event_sender().subscribe();
    runtime::spawn(async move {
        loop {
            let interval_mins = config_manager
                .get_settings(AUTO_REFRESH_CONFIG_ID)
                .and_then(|v| serde_json::from_value::<AutoRefreshSettings>(v).ok())
                .map(|s| s.auto_refresh_interval_mins)
                .unwrap_or(0.0);
            let dispatcher = state.get_session_dispatcher();
            let wait =
                remaining_auto_refresh_wait(interval_mins, dispatcher.last_refresh_elapsed());

            match wait {
                // 禁用定时刷新：纯事件等待，零定时器唤醒。
                None => {
                    if !wait_auto_refresh_config_change(&mut event_rx).await {
                        break;
                    }
                }
                // 启动预热未完成时等待预热就绪或配置变更，避免提前刷新或忙等。
                Some(_) if !dispatcher.candidates_ready() => {
                    tokio::select! {
                        _ = dispatcher.wait_candidates_ready(Duration::from_secs(60)) => {}
                        alive = wait_auto_refresh_config_change(&mut event_rx) => {
                            if !alive {
                                break;
                            }
                        }
                    }
                }
                Some(remaining) if remaining.is_zero() => {
                    dispatcher.refresh_candidates().await;
                    info!(
                        "定时刷新完成，共 {} 个候选项",
                        dispatcher.get_cached_candidates_count()
                    );
                }
                Some(remaining) => {
                    tokio::select! {
                        _ = tokio::time::sleep(remaining) => {
                            // 回到循环顶部重新读取配置并复核 last_refresh_elapsed（期间可能已由监控/手动刷新过）。
                        }
                        alive = wait_auto_refresh_config_change(&mut event_rx) => {
                            if !alive {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });
}

/// 初始化应用内核（HostApi、ConfigManager、PluginManager）。
///
/// 调用方负责先安装 `Host` 实现；本函数不读取窗口句柄。
pub async fn init(
    state: &Arc<AppState>,
    platform: PlatformServices,
    paths: KernelPaths,
    options: KernelOptions,
) {
    let state = state.clone();
    let KernelPaths {
        app_data_dir,
        icon_cache_dir,
        config_dir,
        resource_dir,
    } = paths;
    debug!("开始初始化应用状态");

    // 初始化应用资源服务（图标等内置资源）
    // 资源目录直接用 exe 所在目录：便携包（exe + icons/ + locales/ 同层）与安装包皆如此。
    // 避免依赖库缓存的安装目录解析，部分卷上规范化失败会永久返回 UnknownPath（见 #92）。
    let icons_dir = resource_dir.join("icons");
    let app_resource = Arc::new(AppResourceService::new(
        icons_dir.to_string_lossy().to_string(),
    ));

    info!("=== Phase 1: SDK 初始化 - 创建 HostApi ===");

    let default_storage: Arc<dyn StorageService> =
        Arc::new(LocalStorageService::new(&app_data_dir));

    let host = state.get_host();
    let host_for_notify = host.clone();
    let host_for_hide = host.clone();
    let host_for_show = host.clone();
    let host_for_is_visible = host.clone();
    let host_for_set_pos = host.clone();
    let host_for_third_party_plugins = host.clone();

    // ModelManager 由 AppState 持有，HostApi 与 core handle 共享同一实例。
    let model_manager = state.get_model_manager();

    let host_api = Arc::new(
        HostApi::builder(icon_cache_dir)
            .platform(platform)
            .parameter_resolver(Arc::new(DefaultParameterResolver::new()))
            .timer_manager(Arc::new(TokioTimerManager::new()))
            .storage_service(default_storage)
            .app_resource(app_resource)
            .model_service(model_manager.clone())
            .set_window_position_callback(move |x, y| {
                host_for_set_pos.set_main_window_position(x, y);
            })
            .notify_callback(move |title: String, message: String| {
                host_for_notify.notify(&title, &message);
            })
            .hide_window_callback(move || {
                host_for_hide.hide_main_window();
            })
            .show_window_callback(move || {
                host_for_show.show_main_window();
            })
            .is_window_visible_callback(move || host_for_is_visible.is_main_window_visible())
            .build()
            .expect("Failed to build HostApi"),
    );
    state.set_host_api(host_api.clone());
    info!("HostApi 初始化完成");

    // 后台惰性校验并按预算清理超限 L2 磁盘图标缓存（不预载全量目录到 L1 内存）。
    let host_api_for_cleanup = host_api.clone();
    runtime::spawn(async move {
        host_api_for_cleanup.cleanup_icon_cache_l2_if_needed().await;
    });

    // 将核心程序对于平台的操作也视为是一个插件，共用同一套pluginhandle
    let core_handle = host_api.register("core", Default::default());
    state.set_core_handle(core_handle.clone());
    info!("Core PluginHandle 注册完成");

    // embedding 缓存经 core PluginHandle 的本地缓存空间挂载：
    // 路径 <app_data>/plugin-cache/core/model-embedding/，不经 StorageService，
    // 仅落在本地缓存目录。
    let embedding_cache = Arc::new(crate::core::model::EmbeddingCache::new(core_handle.clone()));
    model_manager.set_cache(embedding_cache);

    // 注册安装监控刷新回调：开始菜单变化（平台层去抖合并后）自动刷新候选项缓存。
    // 必须在 init_plugin_system 加载持久化配置（可能触发监控启动）之前注册，
    // 否则监控启动后的事件窗口期内回调缺失，事件到达无人处理。
    let state_for_install_callback = state.clone();
    core_handle.register_installation_callback(
        "host:refresh_candidates",
        Arc::new(move |event| {
            let state = state_for_install_callback.clone();
            runtime::spawn(async move {
                let dispatcher = state.get_session_dispatcher();
                dispatcher.refresh_candidates().await;
                info!(
                    "安装监控事件（{:?}，{} 个路径）触发自动刷新，共 {} 个候选项",
                    event.kind,
                    event.changed_paths.len(),
                    dispatcher.get_cached_candidates_count()
                );
            });
        }),
    );
    info!("安装监控刷新回调已注册");

    state.set_inspector(Arc::new(Inspector::new(200)));
    info!("Plugin Inspector 已创建 (容量: 200，录制默认关闭)");

    // 创建 AppCommand 通道并初始化全局发送端。
    // 命令通道是应用基础设施（有且仅有一个消费者），使用全局 OnceLock 而非依赖注入——
    // 避免将通道穿过 PluginManager、InventoryContext 等不消费它的中间结构体。
    // 详见 core/app_command.rs 顶部注释。
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<app_command::AppCommand>(32);
    app_command::init_command_channel(cmd_tx);

    // 后端翻译服务：读取打包进资源的语言包（构建时从 crates/hare-core/locales 复制）。
    let i18n_manager = I18nManager::load(resource_dir.join("locales"));
    state.set_i18n_manager(i18n_manager);
    info!("I18nManager 初始化完成");

    // 问 AI 多会话历史单文件存储（独立于 hare_config.json，天然兼容便携模式）。
    let history_path = Path::new(&app_data_dir).join("assistant_history.json");
    let agent_history_store = Arc::new(AgentHistoryStore::open(history_path));
    state.set_agent_history_store(agent_history_store);
    info!("AgentHistoryStore 初始化完成");

    info!("=== Phase 2: Core 初始化 - 创建 ConfigManager ===");

    let config_manager = Arc::new(ConfigManager::new(PathBuf::from(&config_dir)));
    info!("ConfigManager 初始化完成");

    info!("=== Phase 3: PluginManager 初始化 ===");

    // 创建 PluginRuntimeEvent 通道（PM → CM 解耦管道）。
    // 接收端在 init_plugin_system 中通过 subscribe() 创建，与 ConfigEvent 模式一致。
    let (plugin_event_tx, _plugin_event_rx) = create_plugin_event_bus(256);

    // 创建 PluginManager（通过 PluginRuntimeEvent 与 CM 通信，仅持有 ConfigReader 与 RuntimeStateFlusher）
    let plugin_manager = Arc::new(PluginManager::new());
    plugin_manager.set_plugin_event_tx(plugin_event_tx);
    plugin_manager.set_host_api(host_api.clone());
    plugin_manager.set_i18n_manager(state.get_i18n_manager());
    plugin_manager.set_config_reader(config_manager.clone());
    let cm_for_pm_flush = config_manager.clone();
    plugin_manager.set_runtime_state_flusher(Arc::new(move || {
        cm_for_pm_flush.flush_runtime_state();
    }));
    plugin_manager.set_inspector(state.get_inspector());
    plugin_manager.set_feedback_store(state.get_session_dispatcher().feedback_store());
    let weak_dispatcher = Arc::downgrade(state.get_session_dispatcher());
    let weak_dispatcher_for_refresh = weak_dispatcher.clone();
    plugin_manager.set_snapshot_provider(Arc::new(move || {
        weak_dispatcher
            .upgrade()
            .map(|dispatcher| dispatcher.current_parameter_snapshot())
            .unwrap_or_else(ParameterSnapshot::empty)
    }));
    plugin_manager.set_candidates_refresh_callback(Arc::new(move || {
        if let Some(dispatcher) = weak_dispatcher_for_refresh.upgrade() {
            dispatcher.schedule_candidates_refresh();
        }
    }));
    state
        .get_session_dispatcher()
        .set_plugin_manager(Arc::downgrade(&plugin_manager));
    state.set_plugin_manager(plugin_manager.clone());

    // 将 config_manager 保存到 AppState（必须在 PluginManager 之后，因为 clone 语义）
    state.set_config_manager(config_manager);
    // 初始化内置 + 第三方插件（返回内置组件 id 集合，供 init_host_manager 注入冲突预检）
    let builtin_component_ids = init_plugin_system(
        &state,
        Path::new(&app_data_dir),
        options.start_background_tasks,
    )
    .await;
    info!("Phase 3 完成: 插件系统初始化就绪");

    info!("=== Phase 4: 第三方插件异步加载与候选项后台预热 ===");

    plugin_manager.init_host_manager(Path::new(&app_data_dir), builtin_component_ids);

    // 候选项采集与第三方插件加载均移出启动串行链：窗口与托盘在 init 返回后立即就绪。
    // 1. 内置候选项先行后台预热并推送 candidates-ready，保证用户可即刻搜索本地应用；
    // 2. 第三方插件在后台并发拉起（遵循 plugin_op_locks），全部完成后经 CoalescingRefresh
    //    合并触发一次候选项刷新并再次推送 candidates-ready。
    let dispatcher_for_warmup = state.get_session_dispatcher().clone();
    let host_for_warmup = state.get_host();
    let host_api_for_preheat = host_api.clone();
    runtime::spawn(async move {
        dispatcher_for_warmup.refresh_candidates().await;
        let count = dispatcher_for_warmup.get_cached_candidates_count();
        info!("候选项预热完成，共 {} 个", count);
        host_for_warmup.emit_candidates_ready();

        // 仅按高频/最近顺序预热至多 MAX_PREHEAT_KEYS（100）个候选图标，受 L1 字节预算约束。
        let top_keys = dispatcher_for_warmup
            .top_candidate_icon_keys(MAX_PREHEAT_KEYS)
            .await;
        host_api_for_preheat.preheat_icon_cache(top_keys).await;
    });

    let pm_for_third_party = plugin_manager.clone();
    let dispatcher_for_third_party = state.get_session_dispatcher().clone();
    runtime::spawn(async move {
        let has_third_party = !pm_for_third_party.host_manager().scan_dirs().is_empty();
        pm_for_third_party
            .load_all_third_party(host_for_third_party_plugins.clone())
            .await;
        if has_third_party {
            dispatcher_for_third_party.refresh_candidates().await;
            let count = dispatcher_for_third_party.get_cached_candidates_count();
            info!(
                "第三方插件后台并发加载完成，候选项已合并刷新，共 {} 个",
                count
            );
            host_for_third_party_plugins.emit_candidates_ready();
        } else {
            info!("第三方插件后台加载完成（无已安装第三方插件）");
        }
    });
    info!("Phase 4 完成: 第三方插件加载与候选项采集均已转入后台异步执行");

    // Start CLI HTTP server（通用设置「本机 CLI 服务」控制启停）
    info!("=== Phase 5: 启动 CLI HTTP 服务器... ===");
    if let Err(e) = sync_cli_server_enabled(state.clone(), Path::new(&app_data_dir)).await {
        warn!("CLI HTTP 服务器启动失败: {}", e);
    } else if !cli_server_enabled(&state.get_config_manager()) {
        info!("通用设置未启用本机 CLI 服务，跳过启动");
    }

    // 启动 AppCommand 消费者 task
    info!("=== Phase 6: 启动 AppCommand 消费者 ===");
    spawn_app_command_consumer(cmd_rx, state.clone());
    info!("Phase 6 完成: AppCommand 消费者已启动");

    // 启动定时自动刷新任务（兜底：安装监控关闭或漏掉的变化时，索引仍会定期更新）
    if options.start_background_tasks {
        spawn_auto_refresh_task(state.clone());
        info!("定时自动刷新任务已启动");
        state.updater().reconcile_pending_update(&state);
        spawn_startup_update_check_task(state.clone());
        info!("启动版本更新检查任务已挂载");
    }

    info!(
        "应用状态初始化完成 (HostApi, ConfigManager, {} 个已注册组件)",
        state.get_config_manager().get_all_components().len()
    );
}

/// 从 ConfigManager 读取并解析指定组件的强类型配置。
/// 参数：`config_manager` - 配置管理器；`component_id` - 目标组件 ID。
/// 返回：组件已注册时返回解析结果，反序列化失败时记录 `tracing::warn!` 并回退默认值；组件未注册返回 `None`。
fn load_settings_or_default<T: serde::de::DeserializeOwned + Default>(
    config_manager: &ConfigManager,
    component_id: &str,
) -> Option<T> {
    let raw = config_manager.get_settings(component_id)?;
    Some(match serde_json::from_value::<T>(raw) {
        Ok(settings) => settings,
        Err(error) => {
            warn!(
                component_id,
                error = %error,
                "反序列化配置失败，回退默认值"
            );
            T::default()
        }
    })
}

/// 将 general-config 的持久化语言同步到 I18nManager 并重建托盘菜单。
/// 调用点：持久化配置加载完成后、general-config 语言变更事件处理时。
fn sync_backend_language(state: &Arc<AppState>, config_manager: &ConfigManager) {
    let i18n = state.get_i18n_manager();
    let Some(settings) =
        load_settings_or_default::<GeneralSettings>(config_manager, GENERAL_CONFIG_ID)
    else {
        return;
    };
    let lang = settings.language;
    // 语言未变化时不重建托盘菜单：general-config 的任意设置变更
    // （自动启动、日志级别等，与语言无关）都会触发本函数，
    // 全量原生菜单重建仅在语言真正切换时执行。
    if lang != i18n.current_language() {
        i18n.set_language(&lang);
        state.get_host().tray_update_language();
        // 设置窗口标题是后端生成的原生标题，与托盘菜单同一时刻跟随语言
        apply_setting_window_title(state);
        // 内置命令标题与动态插件配置候选项依赖当前界面语言，语言切换后经合并闸门异步重建。
        state.get_session_dispatcher().schedule_candidates_refresh();
    }
}

/// 当前界面语言下的设置窗口完整标题（统一带 `"Hare · "` 品牌前缀）。
/// 参数：state - 应用状态（内含 I18nManager）。
/// 返回：形如 `"Hare · 设置"` / `"Hare · Settings"` 的完整标题；语言包缺失时回落为 key 原文。
pub fn setting_window_title(state: &Arc<AppState>) -> String {
    let i18n = state.get_i18n_manager();
    format!(
        "Hare · {}",
        i18n.t(&i18n.current_language(), "settings.title")
    )
}

/// 把当前界面语言的标题写入设置窗口；窗口尚未创建时跳过。
fn apply_setting_window_title(state: &Arc<AppState>) {
    state
        .get_host()
        .set_settings_window_title(&setting_window_title(state));
}

/// 将 general-config 的托盘图标显示设置同步到 TrayManager（即时生效）。
/// 调用点：general-config 配置变更事件处理时。
fn sync_tray_visibility(state: &Arc<AppState>) {
    state.get_host().tray_set_visible(state.is_show_tray_icon());
}

/// 读取通用设置的 CLI 服务开关；缺失或解析失败按默认（启用）。
fn cli_server_enabled(config_manager: &ConfigManager) -> bool {
    load_settings_or_default::<GeneralSettings>(config_manager, GENERAL_CONFIG_ID)
        .map(|s| s.enable_cli_server)
        .unwrap_or(true)
}

/// 获取 CLI 服务运行锁后再读取最新通用设置并收敛本机 CLI HTTP 服务启停状态。
/// 参数：`state` - 应用全局状态；`data_dir` - CLI token 落盘目录。
/// 返回：启停应用结果；失败时返回底层错误。
async fn sync_cli_server_enabled(
    state: Arc<AppState>,
    data_dir: &Path,
) -> Result<(), anyhow::Error> {
    apply_cli_server_enabled_with(state, data_dir, |app_state| {
        cli_server_enabled(&app_state.get_config_manager())
    })
    .await
}

/// 将外观配置中的主题模式同步到 HostApi，供插件查询实际主题。
fn sync_backend_theme(host_api: &HostApi, config_manager: &ConfigManager) {
    if let Some(settings) =
        load_settings_or_default::<AppearanceSettings>(config_manager, APPEARANCE_CONFIG_ID)
    {
        host_api.set_theme_mode(&settings.theme);
    }
}

/// 初始化插件系统。
///
/// 参数：`app_data_dir` — 插件数据目录，也是 CLI token 文件目录。
///
/// 核心流程：
/// - Phase A: inventory 自动发现并注册所有内置组件 + 快捷键回调
/// - Phase B: 加载持久化配置
/// - Phase C: 构建候选项管道和搜索管道
pub(crate) async fn init_plugin_system(
    state: &Arc<AppState>,
    app_data_dir: &Path,
    start_background_tasks: bool,
) -> HashSet<String> {
    let session_dispatcher = state.get_session_dispatcher();
    let config_manager = state.get_config_manager();
    let plugin_manager = state.get_plugin_manager();
    let data_dir_for_events = app_data_dir.to_path_buf();

    session_dispatcher.set_config_reader(config_manager.clone());
    // 常规确认/跳过/触发反馈走 5s 防抖合并落盘；退出前与插件卸载仍走立即刷盘。
    let cm_for_sd_flush = config_manager.clone();
    session_dispatcher.set_runtime_state_flusher(Arc::new(move || {
        cm_for_sd_flush.schedule_runtime_state_flush();
    }));
    session_dispatcher.set_i18n_manager(state.get_i18n_manager());

    // 注入会话状态推送回调：路由确定插件后立即推送，不等慢查询响应，
    // 保证慢查询期间的新输入也能正确应用防抖（原 panel-interaction 无条件推送不变式，
    // 事件统一为 session-state）。
    let host_for_policy = state.get_host();
    if let Some(inspector) = state.get_inspector() {
        session_dispatcher.set_inspector_and_host(inspector, host_for_policy.clone());
    }
    let policy_emitter = Arc::new(move |event| {
        host_for_policy.emit_session_state(event);
    });
    session_dispatcher.set_session_emitter(policy_emitter);

    // 订阅配置事件
    let event_router = session_dispatcher.clone();
    let host_for_events = state.get_host();
    let cm_for_events = config_manager.clone();
    let host_api_for_events = state.get_host_api();
    let state_for_events = state.clone();
    let model_manager_for_events = state.get_model_manager();
    let mut event_receiver = config_manager.event_sender().subscribe();
    runtime::spawn(async move {
        loop {
            match event_receiver.recv().await {
                Ok(event) => {
                    event_router.handle_config_event(&event).await;
                    // 内置模型配置变更时重建提供方并刷新模型清单
                    model_manager_for_events
                        .handle_config_event(&cm_for_events, &event)
                        .await;
                    // 当第三方插件的非 SearchEngine 组件被禁用且导致全部组件均停用时，自动停止其子进程；
                    // 跳过 SearchEngine：切换活跃搜索引擎时互斥逻辑会关闭另一引擎，保留进程使其仍在设置选择器中可见。
                    // 派发到独立异步任务执行停机，避免慢插件响应（最长 10s）阻塞 ConfigEvent 广播消费循环。
                    if let ConfigEvent::EnabledChanged {
                        component_id,
                        component_type,
                        enabled: false,
                    } = &event
                        && *component_type != hare_plugin_api::config::ComponentType::SearchEngine
                        && let Some(pm) = state_for_events.try_get_plugin_manager()
                    {
                        let component_id = component_id.clone();
                        let host_for_stop = host_for_events.clone();
                        runtime::spawn(async move {
                            pm.stop_if_all_components_disabled(&component_id, host_for_stop)
                                .await;
                        });
                    }
                    // 将 SettingsChanged 事件桥接到宿主窗口层，实现跨窗口同步。
                    // 注：Registered/Unregistered 仅启动时触发（前端窗口未创建），
                    // EnabledChanged 暂无前端消费者，故暂不转发。
                    if let ConfigEvent::SettingsChanged {
                        component_id,
                        component_type,
                    } = &event
                    {
                        // 先完成后端状态（主题/语言/托盘）同步，再广播 ConfigChanged，
                        // 确保前端视图收到事件并立即读取 I18nManager / 主题时拿到的是最新值。
                        if component_id == APPEARANCE_CONFIG_ID {
                            sync_backend_theme(&host_api_for_events, &cm_for_events);
                        }
                        if component_id == GENERAL_CONFIG_ID {
                            sync_backend_language(&state_for_events, &cm_for_events);
                            sync_tray_visibility(&state_for_events);
                            state_for_events.updater().on_channel_changed(
                                &state_for_events,
                                state_for_events.update_channel(),
                            );
                            if start_background_tasks {
                                state_for_events.updater().on_auto_check_setting_changed(
                                    &state_for_events,
                                    state_for_events.is_auto_check_updates(),
                                );
                            }
                            let state_for_cli = state_for_events.clone();
                            let data_dir = data_dir_for_events.clone();
                            runtime::spawn(async move {
                                if let Err(e) =
                                    sync_cli_server_enabled(state_for_cli, &data_dir).await
                                {
                                    warn!("应用本机 CLI 服务开关失败: {}", e);
                                }
                            });
                        }
                        host_for_events
                            .emit_config_changed(component_id, &format!("{:?}", component_type));
                        // 会话投影随配置变更重新推送（如面板内调整防抖延迟）
                        event_router.reemit_current_session();
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                    warn!("配置事件接收器落后 {} 条消息", count);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    info!("配置事件通道已关闭，退出监听");
                    break;
                }
            }
        }
    });

    // 订阅 PluginRuntimeEvent（PM → CM 解耦管道）
    let cm_listener = config_manager.clone();
    let inspector_listener = state.get_inspector();
    let host_listener = state.get_host();
    let mut plugin_event_rx = plugin_manager.plugin_event_tx().subscribe();
    runtime::spawn(async move {
        loop {
            match plugin_event_rx.recv().await {
                Ok(event) => {
                    cm_listener.handle_plugin_event(&event).await;
                    if let Some(ref inspector) = inspector_listener {
                        inspector.invalidate_cache();
                    }
                    host_listener.emit_inspector_state_updated();
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                    warn!("PluginRuntimeEvent 接收器落后 {} 条消息", count);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    info!("PluginRuntimeEvent 通道已关闭，退出监听");
                    break;
                }
            }
        }
    });

    let host_api = state.get_host_api();
    session_dispatcher.set_host_api(host_api.clone());
    info!("事件订阅循环已启动（ConfigEvent + PluginRuntimeEvent）");

    // ========================================================================
    // Phase A: inventory 自动发现并注册所有内置组件
    // ========================================================================
    info!("=== Phase A: inventory 自动发现并注册所有内置组件 ===");

    let collected = plugin_manager.init_builtins(session_dispatcher.clone());

    for c in collected.configurables() {
        if let Err(e) = config_manager.register(c.clone()).await {
            tracing::error!("注册内置组件 {} 失败: {}", c.component_id(), e);
        }
    }

    // 注册内置运行时组件到 PluginComponentRegistry 和 SessionDispatcher
    for (c, ex) in &collected.executors {
        if config_manager.find_configurable(c.component_id()).is_some() {
            session_dispatcher.register_executor(ex.clone());
        } else {
            warn!(
                "组件 {} 的 Configurable 注册失败，跳过 Executor 注册",
                c.component_id()
            );
        }
    }
    // 宿主内置执行器（不随 inventory 注册）：沉浸式插件候选项唤醒 → wake_plugin。
    session_dispatcher.register_executor(Arc::new(PluginWakeExecutor::new(Arc::downgrade(
        session_dispatcher,
    ))));
    for (c, se) in &collected.search_engines {
        if config_manager.find_configurable(c.component_id()).is_some() {
            session_dispatcher
                .components()
                .register_search_engine(se.clone());
        } else {
            warn!(
                "组件 {} 的 Configurable 注册失败，跳过 SearchEngine 注册",
                c.component_id()
            );
        }
    }
    for (c, sb) in &collected.score_boosters {
        if config_manager.find_configurable(c.component_id()).is_some() {
            session_dispatcher
                .components()
                .register_score_booster(sb.clone());
        } else {
            warn!(
                "组件 {} 的 Configurable 注册失败，跳过 ScoreBooster 注册",
                c.component_id()
            );
        }
    }
    for (c, ds) in &collected.data_sources {
        if config_manager.find_configurable(c.component_id()).is_some() {
            session_dispatcher
                .components()
                .register_data_source(ds.clone());
        } else {
            warn!(
                "组件 {} 的 Configurable 注册失败，跳过 DataSource 注册",
                c.component_id()
            );
        }
    }
    for (c, ko) in &collected.keyword_optimizers {
        if config_manager.find_configurable(c.component_id()).is_some() {
            session_dispatcher
                .components()
                .register_keyword_optimizer(ko.clone());
        } else {
            warn!(
                "组件 {} 的 Configurable 注册失败，跳过 KeywordOptimizer 注册",
                c.component_id()
            );
        }
    }
    for (c, ki) in &collected.keyword_injectors {
        if config_manager.find_configurable(c.component_id()).is_some() {
            session_dispatcher
                .components()
                .register_keyword_injector(ki.clone());
        } else {
            warn!(
                "组件 {} 的 Configurable 注册失败，跳过 KeywordInjector 注册",
                c.component_id()
            );
        }
    }
    // 内置插件 init 循环已下移至 Phase B（持久化语言同步之后）：
    // init_ctx.locale 必须携带持久化语言（Phase A 时 I18nManager.current 还是系统默认语言）。

    info!(
        "Phase A 完成: 共注册 {} 个组件",
        config_manager.get_all_components().len(),
    );

    // 注册快捷键回调：按下全局快捷键时切换搜索栏显示/隐藏
    info!("正在注册快捷键回调（search_bar_toggle）...");
    let core_handle_for_hotkey = state.get_core_handle();
    let state_for_hotkey = state.clone();
    core_handle_for_hotkey.register_hotkey_callback(
        "search_bar_toggle",
        HotkeyEventFilter::All,
        Arc::new(move |event| {
            debug!("收到快捷键事件: {:?}", event);
            let state = state_for_hotkey.clone();
            runtime::spawn(async move {
                toggle_search_bar(&state).await;
            });
        }),
    );

    // ========================================================================
    // Phase B: 加载持久化配置
    // ========================================================================
    info!("=== Phase B: 加载持久化配置 ===");
    if let Err(e) = config_manager.load_from_storage().await {
        warn!("加载持久化配置失败: {}", e);
    }
    sync_backend_theme(&state.get_host_api(), &config_manager);
    // 持久化语言在配置加载后才可知：同步后端翻译服务并重建托盘菜单
    sync_backend_language(state, &config_manager);
    // 记录持久化更新通道与自动检查开关，避免后续修改无关通用配置项时误触发状态重置或提前检查
    state.updater().sync_initial_channel(state.update_channel());
    state
        .updater()
        .sync_initial_auto_check_enabled(state.is_auto_check_updates());
    // 同步持久化窗口行为与动作快捷键快照到 SessionDispatcher 内存缓存
    session_dispatcher.sync_cached_settings();
    // 同步持久化智能触发禁用列表到 SessionDispatcher（与 SmartTriggerConfigComponent 同源）
    if let Some(raw_settings) = config_manager.get_settings(SMART_TRIGGER_CONFIG_ID) {
        match serde_json::from_value::<SmartTriggerSettings>(raw_settings) {
            Ok(settings) => {
                session_dispatcher.apply_smart_trigger_disabled(&settings.disabled_plugins);
            }
            Err(err) => {
                warn!(
                    "解析持久化 smart-trigger-config 失败，保持全部开启: {}",
                    err
                );
            }
        }
    }
    // 内置触发式插件（translator/calculator/检测器）在持久化启用状态加载后注册：
    // 按 is_enabled 决定是否参与查询路由（用户禁用过的插件重启后不路由，
    // 与运行时开关语义一致）。放在 Phase B 之后，is_enabled 才能读到持久化结果。
    for spec in &collected.plugins {
        let component_id = spec.configurable.component_id();
        if config_manager.find_configurable(component_id).is_some() {
            // 必须走 register_builtin_plugin（统一入口）：仅调用 plugin_registry().register
            // 不会写入插件级启用状态与面板策略，路由、热键唤醒与加载态都会失效。
            let enabled = config_manager.is_enabled(component_id);
            session_dispatcher.register_builtin_plugin(
                spec.plugin.clone(),
                Arc::new(spec.metadata.clone()),
                enabled,
                spec.panel_policy.clone(),
            );
        } else {
            warn!(
                "组件 {} 的 Configurable 注册失败，跳过 Plugin 注册",
                component_id
            );
        }
    }
    // 同步内置执行器的持久化启用态到 ExecutorRegistry（Phase A 注册在 load_from_storage 之前）
    for (c, _) in &collected.executors {
        let id = c.component_id();
        if config_manager.find_configurable(id).is_some() {
            session_dispatcher.set_executor_enabled(id, config_manager.is_enabled(id));
        }
    }

    // 内置插件全部注册后统一执行 init：向插件发放绑定身份的 PluginHandle
    // （插件在 init 中保存句柄，供 query/execute_action 访问平台能力）。
    // 此处循环仅覆盖 Phase A 已注册的内置组件；远端插件 init 由
    // SessionDispatcher 在 ConfigEvent::PluginRegistered 处理器经 plugin/init RPC
    // 调用（注册完成后触发，不重复初始化）。
    // 放在持久化语言同步之后：init_ctx.locale 需携带用户持久化语言，
    // 而非 Phase A 时的系统默认语言。
    let trace_id = generate_trace_id();
    let mut init_ctx = PluginContext::new(&trace_id);
    init_ctx.locale = state.get_i18n_manager().current_language();
    for (plugin, metadata) in session_dispatcher.plugin_registry().get_all_with_metadata() {
        let plugin_id = metadata.id.clone();
        // todo!: 这里是直接使用的默认的权限来注册的。之后可以优化成，让插件支持自己设置需要的权限
        let handle = host_api.register(&plugin_id, PluginSdkConfig::default());
        plugin
            .init(&init_ctx, Some(handle))
            .await
            .expect("内置插件初始化失败");
    }
    info!("内置插件 init 完成（PluginHandle 已发放）");

    info!("构建候选管道...");
    let mut candidate_pipeline = session_dispatcher
        .components()
        .build_candidate_pipeline(&*config_manager);

    // 从 BiasConfig 组件加载固定偏移量规则并注入到候选管道
    let rules = config_manager
        .get_settings("bias-config")
        .and_then(|v| serde_json::from_value::<BiasSettings>(v).ok())
        .map(|settings| bias_settings_to_rules(&settings))
        .unwrap_or_default();
    if !rules.is_empty() {
        info!("从持久化配置加载 {} 条偏置偏移量规则", rules.len());
    }
    candidate_pipeline.set_bias_rules(rules);

    // 候选项采集不在启动串行链上执行：采集耗时（冷启动首次全盘扫描可达数秒）
    // 会推迟窗口/托盘创建。此处只交给 dispatcher 管道，由 init 在第三方
    // 插件加载后启动后台预热（refresh_candidates），完成后推送 candidates-ready。
    info!("候选管道已就绪，候选项采集转入后台预热");

    info!("根据已注册且启用的搜索引擎与增强器重建搜索管道...");
    session_dispatcher.rebuild_search_pipeline();

    // 内置模型提供方按当前配置构建并原子刷新目录快照（配置组件已在 Phase A 注册）
    let model_manager = state.get_model_manager();
    model_manager
        .reload_builtin_providers_and_refresh(&config_manager)
        .await;

    info!("更新 SessionDispatcher 状态...");
    session_dispatcher.set_candidate_pipeline(candidate_pipeline);

    // 收集内置组件 id 集合：plugin-host 冲突预检数据源（第三方组件不得与内置撞 id）。
    // 由调用方（kernel::init）传给 PluginManager::init_host_manager 注入。
    let builtin_component_ids: HashSet<String> = collected
        .configurables()
        .iter()
        .map(|c| c.component_id().to_string())
        .collect();

    info!(
        "插件系统初始化完成，已注册 {} 个组件（候选项待后台预热）",
        config_manager.get_all_components().len()
    );
    builtin_component_ids
}

/// 切换搜索栏显示/隐藏（全局快捷键与托盘双击共用）。
///
/// 窗口可见时保存拖拽位置后隐藏；不可见时先准备窗口位置（全屏拦截 + 定位），
/// 捕获系统参数快照，显示窗口后再非阻塞评估后台自动检查更新节流。
pub async fn toggle_search_bar(state: &Arc<AppState>) {
    let host_api = state.get_host_api();
    let config_manager = state.get_config_manager();
    let host = state.get_host();

    if host_api.is_window_visible() {
        save_window_position_if_drag(&config_manager, &host).await;
        host_api.hide_window().await;
    } else {
        if !prepare_window_position(&config_manager, &host_api, &host).await {
            return;
        }
        if tokio::time::timeout(
            std::time::Duration::from_millis(200),
            state.get_session_dispatcher().on_search_bar_wake(),
        )
        .await
        .is_err()
        {
            warn!("唤起前捕获系统参数快照超时（>200ms），先继续显示搜索窗");
        }
        host_api.show_window().await;
        state.updater().maybe_auto_check(state);
    }
}

/// 将已捕获的搜索主窗口物理坐标按拖拽策略去重持久化。
/// 参数：state - 应用全局状态；pos - 拖动结束或隐藏前采集的窗口左上角物理坐标 `(x, y)`。
/// 返回：无。
pub async fn persist_search_window_position(state: &AppState, pos: (i32, i32)) {
    let config_manager = state.get_config_manager();
    save_window_position_value_if_drag(&config_manager, pos).await;
}

/// 搜索窗失焦后按通用设置复位会话状态（不重复隐藏窗口或重读坐标）。
/// 参数：state - 应用全局状态。
/// 返回：无；复位插件归属由 `general-config` 的 `reset_session_on_wake` 决定。
pub fn reset_search_session_on_focus_lost(state: &AppState) {
    let config_manager = state.get_config_manager();
    let reset_plugins =
        load_settings_or_default::<GeneralSettings>(&config_manager, GENERAL_CONFIG_ID)
            .map(|s| s.reset_session_on_wake)
            .unwrap_or(true);
    state.get_session_dispatcher().reset_session(reset_plugins);
}

/// 搜索窗失焦：保存拖拽位置、隐藏窗口并复位会话。
///
/// 参数：state - 应用状态。
/// 返回：无；复位插件归属由 general-config 的 reset_session_on_wake 决定。
pub async fn on_search_bar_focus_lost(state: &AppState) {
    let host = state.get_host();
    let config_manager = state.get_config_manager();
    save_window_position_if_drag(&config_manager, &host).await;
    host.hide_main_window();
    reset_search_session_on_focus_lost(state);
}

/// 启动 AppCommand 消费者 task。
///
/// 该 task 从 channel 中接收 BuiltinCommandExecutor / TrayManager 发出的应用级命令，
/// 持有 AppState 访问所有必需的服务（SessionDispatcher、HostApi、ConfigManager 等）。
fn spawn_app_command_consumer(
    mut rx: tokio::sync::mpsc::Receiver<app_command::AppCommand>,
    state: Arc<AppState>,
) {
    runtime::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            debug!("AppCommand 消费者: 收到命令 {:?}", cmd);
            match cmd {
                app_command::AppCommand::ToggleSearchBar => {
                    toggle_search_bar(&state).await;
                }
                app_command::AppCommand::ShowSettings => {
                    state
                        .get_host()
                        .show_settings_target(crate::core::host::SettingsNavigationTarget::Default);
                }
                app_command::AppCommand::ShowAssistant => {
                    state.get_host().show_settings_target(
                        crate::core::host::SettingsNavigationTarget::Assistant,
                    );
                }
                app_command::AppCommand::ShowPluginSettings(plugin_id) => {
                    state.get_host().show_settings_target(
                        crate::core::host::SettingsNavigationTarget::PluginSettings(plugin_id),
                    );
                }
                app_command::AppCommand::CheckForUpdates => {
                    handle_check_for_updates_command(&state);
                }
                app_command::AppCommand::RefreshCandidates => {
                    let session_dispatcher = state.get_session_dispatcher().clone();
                    runtime::spawn(async move {
                        session_dispatcher.refresh_candidates().await;
                        let count = session_dispatcher.get_cached_candidates_count();
                        info!("AppCommand: 候选项刷新完成，共 {} 个", count);
                    });
                }
                app_command::AppCommand::ReregisterHotkeys => {
                    let config_manager = state.get_config_manager();
                    let host_api = state.get_host_api();
                    // 从配置管理器读取快捷键配置并重新注册
                    let hotkey_config = load_settings_or_default::<HotkeySettings>(
                        &config_manager,
                        HOTKEY_CONFIG_ID,
                    )
                    .map(|settings| settings_to_hotkey_config(&settings));
                    if let Some(config) = hotkey_config {
                        if let Err(e) = host_api.apply_hotkey_config(&config).await {
                            warn!("重新注册快捷键失败: {:?}", e);
                        } else {
                            info!("AppCommand: 快捷键重新注册成功");
                        }
                    } else {
                        warn!("AppCommand: 无法读取快捷键配置 (hotkey-config)");
                    }
                }
                app_command::AppCommand::ToggleGameMode => {
                    let new_state = !state.get_game_mode();
                    state.set_game_mode(new_state);
                    // 更新托盘菜单复选框状态
                    state.get_host().tray_set_game_mode(new_state);

                    let host_api = state.get_host_api();
                    if new_state {
                        // 游戏模式启用：注销所有快捷键，避免游戏中被弹出干扰
                        if let Err(e) = host_api.unregister_all_hotkeys().await {
                            warn!("AppCommand: 游戏模式启用时注销快捷键失败: {:?}", e);
                        } else {
                            info!("AppCommand: 游戏模式已启用，快捷键已注销");
                        }
                    } else {
                        // 游戏模式关闭：从配置读取快捷键并重新注册
                        let config_manager = state.get_config_manager();
                        let hotkey_config = load_settings_or_default::<HotkeySettings>(
                            &config_manager,
                            HOTKEY_CONFIG_ID,
                        )
                        .map(|settings| settings_to_hotkey_config(&settings));
                        if let Some(config) = hotkey_config {
                            if let Err(e) = host_api.apply_hotkey_config(&config).await {
                                warn!("AppCommand: 游戏模式关闭时重新注册快捷键失败: {:?}", e);
                            } else {
                                info!("AppCommand: 游戏模式已关闭，快捷键已恢复");
                            }
                        } else {
                            warn!("AppCommand: 游戏模式关闭: 无法读取快捷键配置 (hotkey-config)");
                        }
                    }
                }
                app_command::AppCommand::ExitProgram => {
                    info!("AppCommand: 退出程序");
                    state.get_host().exit();
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_window_title_includes_brand_prefix_across_languages() {
        let state = Arc::new(AppState::new());
        let locales_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
        let i18n = I18nManager::load(locales_dir);
        state.set_i18n_manager(i18n.clone());

        i18n.set_language("zh-Hans");
        assert_eq!(setting_window_title(&state), "Hare · 设置");

        i18n.set_language("zh-Hant");
        assert_eq!(setting_window_title(&state), "Hare · 設定");

        i18n.set_language("en");
        assert_eq!(setting_window_title(&state), "Hare · Settings");
    }

    #[test]
    fn remaining_auto_refresh_wait_handles_disabled_elapsed_and_remaining() {
        assert_eq!(
            remaining_auto_refresh_wait(0.0, std::time::Duration::ZERO),
            None
        );
        assert_eq!(
            remaining_auto_refresh_wait(-5.0, std::time::Duration::ZERO),
            None
        );
        assert_eq!(
            remaining_auto_refresh_wait(f64::NAN, std::time::Duration::ZERO),
            None
        );
        assert_eq!(
            remaining_auto_refresh_wait(f64::INFINITY, std::time::Duration::ZERO),
            None
        );
        assert_eq!(
            remaining_auto_refresh_wait(1e-12, std::time::Duration::ZERO),
            None
        );
        assert_eq!(
            remaining_auto_refresh_wait(1.0, std::time::Duration::from_secs(20)),
            Some(std::time::Duration::from_secs(40))
        );
        assert_eq!(
            remaining_auto_refresh_wait(1.0, std::time::Duration::from_secs(60)),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(
            remaining_auto_refresh_wait(1.0, std::time::Duration::from_secs(90)),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(
            remaining_auto_refresh_wait(30.0, std::time::Duration::MAX),
            Some(std::time::Duration::ZERO)
        );
    }
}
