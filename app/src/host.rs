//! GPUI 宿主实现：把内核的窗口、通知与事件出口接到 GPUI/Win32 外壳。

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use gpui_kit::SendForegroundExecutor;
use hare_core::core::host::{Host, SettingsNavigationTarget};
use hare_core::core::i18n::I18nManager;
use hare_core::core::session_state::SessionStateEvent;
use hare_core::runtime;
use hare_plugin_api::services::window::MonitorInfo;
use hare_plugin_api::{CandidateId, PluginRuntimeState};
use tokio::sync::broadcast;
use tokio::sync::mpsc;

use crate::platform;
use crate::shell::Surface;
use crate::tray::{Tray, TrayLabels};

/// 系统通知使用的 AppUserModelID；与安装程序注册的应用标识一致。
#[cfg(windows)]
const APP_ID: &str = "com.hare.app";

/// 视图/应用线程需要执行的宿主命令。
#[derive(Debug)]
pub enum HostCommand {
    /// 退出应用事件循环。
    Exit,
    /// Wayland：重建并显示搜索主窗口（xdg_toplevel 无 unset_minimized，只能销毁后新建）。
    OpenMainWindow,
    /// 按需惰性创建设置窗口（首次打开或 Wayland 关闭后重建）。
    OpenSettingsWindow,
}

/// 内核推给 GPUI 视图的宿主事件。
#[derive(Debug, Clone)]
pub enum HostEvent {
    /// 会话投影变化（强类型事件载荷）。
    SessionState(SessionStateEvent),
    /// 候选项缓存预热完成。
    CandidatesReady,
    /// 搜索主窗口即将显示：通知视图先在 `ShowWindow` 前恢复输入框焦点与光标，再完成系统窗口显示。
    PrepareMainWindowShow {
        /// 本次显示请求的显隐代际号（用于丢弃已被后续隐藏取消的过时请求）。
        expected_gen: u64,
    },
    /// 搜索主窗口已显示，视图应恢复输入焦点。
    MainWindowShown,
    /// 配置组件变更。
    ConfigChanged {
        /// 组件 id。
        component_id: String,
        /// 组件类型（DataSource / ExclusionRule 等）。
        component_type: String,
    },
    /// 查询结果图标异步回填。
    IconUpdated {
        /// 图标所属候选缓存世代。
        candidate_generation: u64,
        /// 候选 id。
        id: CandidateId,
        /// 图标 data URL。
        icon: String,
    },
    /// 插件安装完成。
    PluginInstalled {
        /// 插件 id。
        plugin_id: String,
        /// 插件显示名。
        name: String,
        /// 插件版本。
        version: String,
    },
    /// 插件卸载完成。
    PluginUninstalled {
        /// 插件 id。
        plugin_id: String,
    },
    /// 插件运行态或启用态变化（崩溃、重启、启停、加载失败）。
    PluginStateChanged {
        /// 插件 id。
        plugin_id: String,
        /// 最新运行状态。
        state: PluginRuntimeState,
        /// 最新启用状态。
        enabled: bool,
    },
    /// 插件脚本请求在当前窗口展示受控轻提示。
    PluginToast {
        /// 触发轻提示的脚本界面（面板或设置页）。
        surface: Surface,
        /// 插件 id。
        plugin_id: String,
        /// 轻提示文案。
        message: String,
    },
    /// 检查器状态变化。
    InspectorStateUpdated,
    /// 版本更新状态变化（视图直读 `AppState::updater().snapshot()`）。
    UpdateStateChanged,
    /// 请求设置窗口按外部目标跳转（关于 / 问 AI / 插件配置或插件定位）。
    NavigateSettings(SettingsNavigationTarget),
    /// Windows 系统深浅色主题变化。
    SystemThemeChanged,
    /// Wayland 下请求销毁搜索窗（false）或在仍存活时激活（true）。
    /// 真正的显示靠重建 toplevel（HostCommand::OpenMainWindow），因
    /// xdg_toplevel.set_minimized 没有对应的 unset，activate 也需要用户交互 serial。
    ApplyMainWindowVisibility(bool),
    /// 请求销毁设置窗（`false`，全平台统一）或在仍存活时激活（`true`，Wayland 复用窗口）。
    ApplySettingsWindowVisibility(bool),
}

/// 设置窗关闭裁决结果（由 `GpuiHost::try_begin_close_settings` 在状态锁内原子产生）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsCloseDecision {
    /// 已原子将设置窗标记为关闭并清空句柄，调用方应释放脚本视图、`blur` 并 `remove_window`。
    Close,
    /// 关闭前已有新的 `show_settings_window` 将期望可见状态置回 `true`，调用方应中止销毁并激活窗口。
    KeepVisible,
    /// 实例令牌已过期或窗口已关闭，调用方应直接忽略本次关闭事件。
    IgnoreStale,
}

/// 设置窗受单把互斥锁保护的生命周期状态，消除 `visible`、`alive` 与实例令牌之间的跨线程 TOCTOU。
#[derive(Debug, Default)]
struct SettingsWindowState {
    /// 最近一次期望的可见状态（用于销毁前 ABA 守卫及初始显隐对照）。
    visible: bool,
    /// 当前是否存在活跃且已绑定的设置窗实例。
    alive: bool,
    /// 单调递增的设置窗显隐切换代际；每次显示、隐藏或关闭递增，用于取消过时前台任务。
    visibility_gen: u64,
    /// 单调递增的设置窗实例令牌计数；绑定新设置窗时分配非零新值，防旧 `Drop` 误清新窗状态。
    next_instance_token: u64,
    /// 当前活跃设置窗的实例令牌（未存活时为 `0`）。
    active_token: u64,
    /// 当前活跃设置窗是否为原生 Wayland 后端。
    wayland: bool,
    /// 下次创建或重同步设置窗时的待消费外部跳转目标（与 `alive`/`visible` 共锁，消除跨锁 TOCTOU）。
    pending_target: Option<SettingsNavigationTarget>,
}

/// GPUI 宿主：窗口操作经 GPUI 前台执行器延迟到主线程执行，跨线程事件走广播通道。
pub struct GpuiHost {
    /// 交给 GPUI 前台任务执行的命令通道。
    commands: mpsc::UnboundedSender<HostCommand>,
    /// 线程安全的 GPUI 主线程执行器；用于把 Win32 窗口调用排到当前 App 借用结束之后执行。
    foreground: SendForegroundExecutor,
    /// 推送给视图的宿主事件广播。
    events: broadcast::Sender<HostEvent>,
    /// 顶层窗口句柄；未绑定前为 0。
    hwnd: Arc<AtomicIsize>,
    /// 设置窗口句柄；未绑定前为 0（所有写入均在 `settings_state` 锁内完成）。
    settings_hwnd: Arc<AtomicIsize>,
    /// 设置窗口标题；窗口绑定前暂存，绑定后立即应用。
    settings_title: Mutex<Option<String>>,
    /// 最近一次显示的可见状态。
    visible: Arc<AtomicBool>,
    /// 搜索主窗口显隐切换代际；每次显示或隐藏递增，用于取消过时前台任务与防 ABA 竞态。
    main_visibility_gen: Arc<AtomicU64>,
    /// 设置窗口原子生命周期状态（`visible`、`alive`、代际与实例令牌）。
    settings_state: Arc<Mutex<SettingsWindowState>>,
    /// 设置窗口显隐切换代际的锁外镜像（仅在持有 `settings_state` 锁时同步更新，供 Linux 异步重试读取）。
    settings_visibility_gen: Arc<AtomicU64>,
    /// 显示后短暂忽略失焦隐藏（单调时钟毫秒值，0 表示未抑制）。
    ignore_deactivate_until_ms: AtomicU64,
    /// 搜索主窗口是否为原生 Wayland（无 X11 hwnd）。
    wayland_main: AtomicBool,
    /// 搜索主窗口的 GPUI 窗口是否仍存在（Wayland 隐藏会 remove_window）。
    main_alive: AtomicBool,
    /// 搜索主视图是否已订阅宿主事件（为 `true` 时显示窗口前先经视图预聚焦输入框）。
    main_view_ready: AtomicBool,
    /// 当前是否处于深色模式（新窗口绑定时自动同步 DWM 深色属性）。
    dark_mode: Arc<AtomicBool>,
    /// 系统托盘；初始化前或图标创建失败时为 None。
    tray: Mutex<Option<Tray>>,
    /// 托盘图标路径；托盘按需重建时复用。
    tray_icon: Mutex<String>,
    /// 当前游戏模式状态；托盘按需重建时复用。
    game_mode: AtomicBool,
    /// 后端翻译服务；用于托盘菜单文案。
    i18n: Mutex<Option<Arc<I18nManager>>>,
    /// 托盘当前记忆的新版本版本号（语言切换时据此重译托盘菜单项）。
    update_available_version: Mutex<Option<String>>,
}

impl GpuiHost {
    /// 创建宿主。
    /// 参数：commands - 交给视图线程执行的宿主命令通道；foreground - GPUI 主线程执行器。
    /// 返回：可安装到 AppState 的宿主实例。
    pub fn new(
        commands: mpsc::UnboundedSender<HostCommand>,
        foreground: SendForegroundExecutor,
    ) -> Self {
        let (events, _) = broadcast::channel(512);
        Self {
            commands,
            foreground,
            events,
            hwnd: Arc::new(AtomicIsize::new(0)),
            settings_hwnd: Arc::new(AtomicIsize::new(0)),
            settings_title: Mutex::new(None),
            visible: Arc::new(AtomicBool::new(false)),
            main_visibility_gen: Arc::new(AtomicU64::new(0)),
            settings_state: Arc::new(Mutex::new(SettingsWindowState::default())),
            settings_visibility_gen: Arc::new(AtomicU64::new(0)),
            ignore_deactivate_until_ms: AtomicU64::new(0),
            wayland_main: AtomicBool::new(false),
            main_alive: AtomicBool::new(false),
            main_view_ready: AtomicBool::new(false),
            dark_mode: Arc::new(AtomicBool::new(false)),
            tray: Mutex::new(None),
            tray_icon: Mutex::new(String::new()),
            game_mode: AtomicBool::new(false),
            i18n: Mutex::new(None),
            update_available_version: Mutex::new(None),
        }
    }

    /// 把 Win32 窗口操作投递到 GPUI 主线程队列。
    /// 参数：task - 需在无 App 可变借用时执行的窗口操作。
    /// 返回：无；保证按投递顺序在主线程执行，避免同步重入 WndProc 触发 RefCell 冲突。
    fn run_on_foreground(&self, task: impl FnOnce() + Send + 'static) {
        self.foreground
            .spawn(async move {
                task();
            })
            .detach();
    }

    /// 搜索主窗口 GPUI 实体是否仍存活。
    pub fn is_main_window_alive(&self) -> bool {
        self.main_alive.load(Ordering::Acquire)
    }

    /// 标记搜索主视图是否已挂载并订阅宿主事件。
    ///
    /// 参数：`ready` - `SearchView::new` 订阅完成后传 `true`，析构时传 `false`。
    /// 返回：无。
    pub fn set_main_view_ready(&self, ready: bool) {
        self.main_view_ready.store(ready, Ordering::Release);
    }

    /// 读取当前搜索主窗口的显隐切换代际号。
    /// 返回：单调递增的显隐代际号。
    pub fn current_main_visibility_gen(&self) -> u64 {
        self.main_visibility_gen.load(Ordering::Acquire)
    }

    /// 检查给定显隐代际号是否仍与当前搜索主窗口最新代际一致。
    ///
    /// 参数：`expected_gen` - 待校验的显隐代际号。
    /// 返回：尚未被后续显隐切换覆盖时返回 `true`。
    pub fn is_main_visibility_gen(&self, expected_gen: u64) -> bool {
        self.main_visibility_gen.load(Ordering::Acquire) == expected_gen
    }

    /// 在视图完成预聚焦后，经前景队列执行非 Wayland 搜索主窗口的实际系统显示与激活。
    ///
    /// 参数：`expected_gen` - 本次显示请求绑定的显隐代际号；若期间已被隐藏则自动跳过。
    /// 返回：无。
    pub fn complete_show_main_window(&self, expected_gen: u64) {
        let hwnd = self.hwnd.clone();
        let visibility_gen = self.main_visibility_gen.clone();
        let events = self.events.clone();
        self.run_on_foreground(move || {
            if visibility_gen.load(Ordering::Acquire) == expected_gen {
                let h = hwnd.load(Ordering::Acquire);
                tracing::info!(h, "show_main_window(X11)");
                platform::show_window(h);
                let _ = events.send(HostEvent::MainWindowShown);
            }
        });
        // PopUp 可能被失焦回调立刻 Unmap；短时间异步补 Map+Focus。
        #[cfg(target_os = "linux")]
        self.spawn_linux_visibility_retries(
            self.hwnd.clone(),
            self.main_visibility_gen.clone(),
            expected_gen,
            &[30, 80, 200, 500],
            true,
        );
    }

    /// 设置窗口 GPUI 实体是否仍存活。
    pub fn is_settings_window_alive(&self) -> bool {
        self.settings_state
            .lock()
            .expect("settings state lock poisoned")
            .alive
    }

    /// 取出并复位设置窗的一次性待处理外部跳转目标。
    /// 返回：若存在待消费的外部跳转目标返回 `Some(target)`，否则返回 `None`。
    pub fn take_pending_settings_target(&self) -> Option<SettingsNavigationTarget> {
        self.settings_state
            .lock()
            .expect("settings state lock poisoned")
            .pending_target
            .take()
    }

    /// 仅当待处理外部跳转目标与已消费的 `target` 一致时才清空，避免处理旧事件时误清更新的并发跳转目标。
    /// 参数：`target` - 本次已由设置窗消费的外部跳转目标。
    /// 返回：无。
    pub fn clear_pending_settings_target_if(&self, target: &SettingsNavigationTarget) {
        let mut state = self
            .settings_state
            .lock()
            .expect("settings state lock poisoned");
        if state.pending_target.as_ref() == Some(target) {
            state.pending_target = None;
        }
    }

    /// 标记搜索主窗口已销毁（Wayland remove_window 前调用）。
    pub fn mark_main_window_closed(&self) {
        self.main_alive.store(false, Ordering::Release);
        self.hwnd.store(0, Ordering::Release);
    }

    /// 在状态锁内原子裁决是否允许关闭指定令牌对应的设置窗实例。
    ///
    /// 仅当 `state.alive && state.active_token == token && !state.visible` 时才原子置为未存活、
    /// 清空 `active_token` 与 `settings_hwnd` 并递增显隐代际以作废过时前台显示任务。
    ///
    /// 参数：`token` - 调用方 `SettingsShell` 绑定的实例令牌。
    /// 返回：`SettingsCloseDecision` 指示立即销毁、中止销毁并激活，或忽略过期令牌。
    pub fn try_begin_close_settings(&self, token: u64) -> SettingsCloseDecision {
        let mut state = self
            .settings_state
            .lock()
            .expect("settings state lock poisoned");
        if !state.alive || state.active_token != token {
            return SettingsCloseDecision::IgnoreStale;
        }
        if state.visible {
            return SettingsCloseDecision::KeepVisible;
        }
        state.alive = false;
        state.active_token = 0;
        state.pending_target = None;
        state.visibility_gen = state.visibility_gen.wrapping_add(1);
        self.settings_visibility_gen
            .store(state.visibility_gen, Ordering::Release);
        self.settings_hwnd.store(0, Ordering::Release);
        SettingsCloseDecision::Close
    }

    /// 仅当 `token` 仍为当前活跃设置窗实例令牌时将其标记为已销毁（供 `SettingsShell::drop` 兜底）。
    ///
    /// 参数：`token` - 正在析构的 `SettingsShell` 实例令牌。
    /// 返回：若确实清理了当前活跃实例则返回 `true`；若已被新窗口接管或此前已关闭则返回 `false`。
    pub fn mark_settings_window_closed_if_token(&self, token: u64) -> bool {
        let mut state = self
            .settings_state
            .lock()
            .expect("settings state lock poisoned");
        if !state.alive || state.active_token != token {
            return false;
        }
        state.alive = false;
        state.active_token = 0;
        state.pending_target = None;
        state.visibility_gen = state.visibility_gen.wrapping_add(1);
        self.settings_visibility_gen
            .store(state.visibility_gen, Ordering::Release);
        self.settings_hwnd.store(0, Ordering::Release);
        true
    }

    /// 搜索窗是否已校准为原生 Wayland（以 RawWindowHandle 为准；销毁后标志仍保留）。
    pub fn is_wayland_main(&self) -> bool {
        self.wayland_main.load(Ordering::Acquire)
    }

    /// 设置窗是否已校准为原生 Wayland。
    pub fn is_wayland_settings(&self) -> bool {
        self.settings_state
            .lock()
            .expect("settings state lock poisoned")
            .wayland
    }

    /// 搜索主窗口期望可见标志（同步读取宿主标志位，不探测原生窗口是否 mapped）。
    ///
    /// 返回：宿主当前期望搜索主窗口处于可见态时返回 `true`。
    pub fn is_main_window_visible_flag(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    /// 设置窗期望可见标志（不探测原生是否 mapped）。
    pub fn is_settings_window_visible_flag(&self) -> bool {
        self.settings_state
            .lock()
            .expect("settings state lock poisoned")
            .visible
    }

    /// 在状态锁内原子更新设置窗期望可见态与待跳转目标，按当前存活态决定按需新建或复用并通知切页。
    ///
    /// 参数：`target` - 外部请求打开设置窗的目标路由。
    /// 返回：无。
    fn show_settings_window_with_target(&self, target: SettingsNavigationTarget) {
        // 打开设置窗时主动收起仍可见的浮动搜索窗，避免 X11 override-redirect 弹窗滞留在设置窗上方遮挡交互。
        if self.visible.load(Ordering::Acquire) {
            self.hide_main_window();
        }
        let (expected_gen, alive, wayland, publish_target) = {
            let mut state = self
                .settings_state
                .lock()
                .expect("settings state lock poisoned");
            state.visibility_gen = state.visibility_gen.wrapping_add(1);
            let expected_gen = state.visibility_gen;
            self.settings_visibility_gen
                .store(expected_gen, Ordering::Release);
            state.visible = true;
            let publish_target = match target {
                SettingsNavigationTarget::Default => {
                    // 窗口未存活时 Default 清空残留具名目标（最新请求胜出）；窗口已存活时保持当前页。
                    if !state.alive {
                        state.pending_target = None;
                    }
                    None
                }
                named => {
                    state.pending_target = Some(named.clone());
                    state.alive.then_some(named)
                }
            };
            (expected_gen, state.alive, state.wayland, publish_target)
        };
        if !alive {
            tracing::info!("show_settings_window: 按需创建设置窗");
            let _ = self.commands.send(HostCommand::OpenSettingsWindow);
            return;
        }
        if wayland {
            tracing::info!("show_settings_window: Wayland 窗口仍存活，请求 activate");
            self.publish(HostEvent::ApplySettingsWindowVisibility(true));
        } else {
            let hwnd = self.settings_hwnd.clone();
            let settings_state = self.settings_state.clone();
            self.run_on_foreground(move || {
                let h = {
                    let state = settings_state.lock().expect("settings state lock poisoned");
                    if state.visibility_gen != expected_gen || !state.alive {
                        return;
                    }
                    hwnd.load(Ordering::Acquire)
                };
                if !platform::is_window_visible(h) {
                    platform::center_window_on_active_monitor(h);
                }
                platform::show_window(h);
            });
        }
        if let Some(target) = publish_target {
            self.publish(HostEvent::NavigateSettings(target));
        }
    }

    /// 通知搜索视图主窗口已显示（重建后补焦点）。
    pub fn publish_main_window_shown(&self) {
        self.publish(HostEvent::MainWindowShown);
    }

    /// 绑定已创建的 GPUI 窗口。
    /// 参数：hwnd - 顶层 X11/Win32 窗口句柄（Wayland 为 0）；
    ///       wayland - 是否为原生 Wayland 窗口（以 RawWindowHandle 为准）。
    /// 返回：无。
    pub fn attach(&self, hwnd: isize, wayland: bool) {
        self.hwnd.store(hwnd, Ordering::Release);
        self.wayland_main.store(wayland, Ordering::Release);
        self.main_alive.store(true, Ordering::Release);
        if wayland {
            tracing::info!("搜索窗绑定为 Wayland 后端：显隐将销毁/重建 toplevel");
            return;
        }
        self.run_on_foreground(move || {
            platform::configure_launcher(hwnd);
            platform::center_window_on_active_monitor(hwnd);
        });
    }

    /// 在非 Wayland 搜索窗完成 `attach` 绑定后，通过前景队列延迟应用初始显隐，
    /// 避免在 `AppCell` 借用期内同步重入 `WndProc`，并保证执行晚于 `attach` 的样式与居中配置。
    /// 参数：hwnd - 顶层窗口句柄；want_visible - 绑定瞬间期望的初始可见状态。
    /// 返回：无。
    pub fn finish_initial_main_window_visibility(&self, hwnd: isize, want_visible: bool) {
        let expected_gen = self.main_visibility_gen.load(Ordering::Acquire);
        let current_visible = self.visible.load(Ordering::Acquire);
        let effective_visible = if expected_gen == 0 {
            want_visible
        } else {
            current_visible
        };
        if effective_visible {
            self.arm_deactivate_guard(600);
        }
        let visible = self.visible.clone();
        let visibility_gen = self.main_visibility_gen.clone();
        let events = self.events.clone();
        self.run_on_foreground(move || {
            if visibility_gen.load(Ordering::Acquire) != expected_gen {
                return;
            }
            if effective_visible && (expected_gen == 0 || visible.load(Ordering::Acquire)) {
                platform::show_window(hwnd);
                let _ = events.send(HostEvent::MainWindowShown);
            } else if !effective_visible && !visible.load(Ordering::Acquire) {
                platform::hide_window(hwnd);
            }
        });
        #[cfg(target_os = "linux")]
        self.spawn_linux_visibility_retries(
            self.hwnd.clone(),
            self.main_visibility_gen.clone(),
            expected_gen,
            if effective_visible {
                &[30, 80, 200, 500]
            } else {
                &[50, 150, 400, 1000, 2500]
            },
            effective_visible,
        );
    }

    /// 在非 Wayland 设置窗完成 `attach_settings` 绑定后，通过前景队列延迟应用初始显隐，
    /// 避免在 `AppCell` 借用期内同步重入 `WndProc`，并保证执行晚于深色属性、居中、图标与标题配置。
    /// 参数：hwnd - 设置窗口句柄；want_visible - 绑定瞬间期望的初始可见状态。
    /// 返回：无。
    pub fn finish_initial_settings_window_visibility(&self, hwnd: isize, want_visible: bool) {
        let (expected_gen, effective_visible) = {
            let state = self
                .settings_state
                .lock()
                .expect("settings state lock poisoned");
            let effective = if state.visibility_gen == 0 {
                want_visible
            } else {
                state.visible
            };
            (state.visibility_gen, effective)
        };
        let settings_state = self.settings_state.clone();
        self.run_on_foreground(move || {
            let should_show = {
                let state = settings_state.lock().expect("settings state lock poisoned");
                if state.visibility_gen != expected_gen {
                    return;
                }
                if effective_visible && (expected_gen == 0 || state.visible) {
                    Some(true)
                } else if !effective_visible && !state.visible {
                    Some(false)
                } else {
                    None
                }
            };
            match should_show {
                Some(true) => platform::show_window(hwnd),
                Some(false) => platform::hide_window(hwnd),
                None => {}
            }
        });
        #[cfg(target_os = "linux")]
        if !effective_visible {
            self.spawn_linux_visibility_retries(
                self.settings_hwnd.clone(),
                self.settings_visibility_gen.clone(),
                expected_gen,
                &[50, 150, 400, 1000],
                false,
            );
        }
    }

    /// Linux X11 下按时间点异步重试窗口显隐操作，受代际号门控防止 ABA 竞态与 OS 线程风暴。
    /// 参数：hwnd - 目标窗口句柄；visibility_gen - 显隐切换代际；expected_gen - 本次显隐代际；
    ///       schedule_ms - 相对起始时刻的重试毫秒点；show - `true` 补发显示，`false` 补发隐藏。
    /// 返回：无。
    #[cfg(target_os = "linux")]
    fn spawn_linux_visibility_retries(
        &self,
        hwnd: Arc<AtomicIsize>,
        visibility_gen: Arc<AtomicU64>,
        expected_gen: u64,
        schedule_ms: &'static [u64],
        show: bool,
    ) {
        let foreground = self.foreground.clone();
        runtime::spawn(async move {
            let start = Instant::now();
            for &at_ms in schedule_ms {
                let elapsed = start.elapsed().as_millis() as u64;
                if elapsed < at_ms {
                    tokio::time::sleep(std::time::Duration::from_millis(at_ms - elapsed)).await;
                }
                if visibility_gen.load(Ordering::Acquire) != expected_gen {
                    return;
                }
                let h = hwnd.load(Ordering::Acquire);
                let visibility_gen = visibility_gen.clone();
                foreground
                    .spawn(async move {
                        if visibility_gen.load(Ordering::Acquire) == expected_gen {
                            if show {
                                platform::show_window(h);
                            } else {
                                platform::hide_window(h);
                            }
                        }
                    })
                    .detach();
            }
        });
    }

    /// 原子检查期望可见状态并绑定新创建的设置窗口句柄。
    ///
    /// 若在异步建窗期间 `hide_settings_window` 已将期望状态置为 `false`，则保持 `alive = false`、
    /// `settings_hwnd = 0` 并返回 `None`，避免产生隐藏僵尸窗口。
    ///
    /// 参数：`hwnd` - 设置窗口顶层 X11/Win32 句柄（Wayland 为 `0`）；`wayland` - 是否为原生 Wayland 窗口。
    /// 返回：仍期望可见时返回新分配的非零实例令牌 `Some(token)`；若建窗期间已被隐藏则返回 `None`。
    pub fn attach_settings(&self, hwnd: isize, wayland: bool) -> Option<u64> {
        let (token, late_target) = {
            let mut state = self
                .settings_state
                .lock()
                .expect("settings state lock poisoned");
            state.wayland = wayland;
            if !state.visible {
                state.alive = false;
                state.active_token = 0;
                state.pending_target = None;
                self.settings_hwnd.store(0, Ordering::Release);
                tracing::info!(hwnd, wayland, "绑定设置窗前已被隐藏：放弃绑定并销毁");
                return None;
            }
            state.next_instance_token = state.next_instance_token.wrapping_add(1).max(1);
            let token = state.next_instance_token;
            state.alive = true;
            state.active_token = token;
            self.settings_hwnd.store(hwnd, Ordering::Release);
            // 若在 SettingsShell::new 消费完冷启动目标后、attach 完成前又到达新的外部跳转目标，
            // 在此处补发 NavigateSettings，避免被主循环去重丢弃。
            (token, state.pending_target.clone())
        };
        if let Some(target) = late_target {
            self.publish(HostEvent::NavigateSettings(target));
        }
        tracing::info!(hwnd, wayland, token, "绑定设置窗");
        if wayland {
            tracing::info!("设置窗绑定为 Wayland 后端：显隐将销毁/重建 toplevel");
            return Some(token);
        }
        let title = self
            .settings_title
            .lock()
            .expect("settings title lock poisoned")
            .clone();
        let icon_path = self
            .tray_icon
            .lock()
            .expect("host tray icon lock poisoned")
            .clone();
        let dark = self.dark_mode.load(Ordering::Acquire);
        self.run_on_foreground(move || {
            platform::set_window_dark_mode(hwnd, dark);
            platform::center_window_on_active_monitor(hwnd);
            if !icon_path.is_empty() {
                platform::set_window_icon(hwnd, &icon_path);
            }
            if let Some(title) = title {
                platform::set_window_title(hwnd, &title);
            }
        });
        Some(token)
    }

    /// 广播系统深浅色主题变化事件。
    pub fn notify_system_theme_changed(&self) {
        self.publish(HostEvent::SystemThemeChanged);
    }

    /// 异步同步进程级 Win32 原生菜单深浅色主题（含托盘右键菜单）及设置窗的 DWM 深色模式属性
    /// （搜索窗已禁用 DWM 非客户区渲染）。
    /// 参数：dark - 当前是否处于深色模式。
    /// 返回：无；所有 Win32 调用均投递至前景队列以避免 WndProc 重入。
    pub fn sync_window_dark_mode(&self, dark: bool) {
        self.dark_mode.store(dark, Ordering::Release);
        let settings_hwnd = self.settings_hwnd.clone();
        let dark_state = self.dark_mode.clone();
        self.run_on_foreground(move || {
            let is_dark = dark_state.load(Ordering::Acquire);
            platform::set_app_dark_mode(is_dark);
            platform::set_window_dark_mode(settings_hwnd.load(Ordering::Acquire), is_dark);
        });
    }

    /// 读取搜索主窗口所在显示器。
    /// 返回：显示器信息；主窗口尚未绑定时 None。
    pub fn main_window_monitor(&self) -> Option<MonitorInfo> {
        platform::window_monitor_info(self.hwnd())
    }

    /// 订阅宿主事件。
    /// 返回：广播接收端；视图在生命周期内持续消费。
    pub fn subscribe(&self) -> broadcast::Receiver<HostEvent> {
        self.events.subscribe()
    }

    fn hwnd(&self) -> isize {
        self.hwnd.load(Ordering::Acquire)
    }

    /// 发布插件脚本受控轻提示事件。
    /// 参数：surface - 面板/设置页；plugin_id - 插件 id；message - 轻提示文案。
    /// 返回：无。
    pub fn plugin_toast(&self, surface: Surface, plugin_id: &str, message: String) {
        self.publish(HostEvent::PluginToast {
            surface,
            plugin_id: plugin_id.to_string(),
            message,
        });
    }

    /// 安装后端翻译服务；托盘文案随语言变化时使用。
    /// 参数：i18n - 内核的翻译管理器。
    /// 返回：无。
    pub fn set_i18n(&self, i18n: Arc<I18nManager>) {
        *self.i18n.lock().expect("host i18n lock poisoned") = Some(i18n);
    }

    /// 创建系统托盘。
    /// 参数：icon_path - 托盘图标路径；visible - 是否显示；game - 游戏模式初始状态。
    /// 返回：无；创建失败只记录日志，不影响搜索窗口。
    pub fn init_tray(&self, icon_path: String, visible: bool, game: bool) {
        *self.tray_icon.lock().expect("host tray icon lock poisoned") = icon_path.clone();
        self.game_mode.store(game, Ordering::Release);
        let labels = self.tray_labels();
        match Tray::new(icon_path, labels, visible, game) {
            Ok(tray) => *self.tray.lock().expect("host tray lock poisoned") = Some(tray),
            Err(error) => tracing::warn!("启动系统托盘线程失败: {error}"),
        }
    }

    /// 优雅关闭系统托盘线程并移除原生托盘图标（应用退出前调用，可幂等重复调用）。
    /// 返回：无；先释放托盘锁再汇合线程，避免持锁阻塞。
    pub fn shutdown_tray(&self) {
        let tray = self.tray.lock().expect("host tray lock poisoned").take();
        if let Some(mut tray) = tray {
            tray.shutdown();
        }
    }

    /// 当前语言对应的托盘文案。
    /// 返回：完整菜单文案；翻译服务尚未安装时回退为 i18n key。
    fn tray_labels(&self) -> TrayLabels {
        let update_version = self
            .update_available_version
            .lock()
            .expect("host update version lock poisoned")
            .clone();
        let check_update = match update_version {
            Some(version) => self
                .tray_text("tray.updateAvailable")
                .replace("{version}", &version),
            None => self.tray_text("tray.checkUpdate"),
        };
        TrayLabels {
            show_settings: self.tray_text("tray.showSettings"),
            check_update,
            refresh: self.tray_text("tray.refreshDatabase"),
            reregister: self.tray_text("tray.reregisterHotkeys"),
            game_mode: self.tray_text("tray.gameMode"),
            exit: self.tray_text("tray.exitProgram"),
        }
    }

    /// 读取一条托盘译文。
    /// 参数：key - i18n key。
    /// 返回：当前语言译文；无翻译服务时返回 key。
    fn tray_text(&self, key: &str) -> String {
        let i18n = self.i18n.lock().expect("host i18n lock poisoned").clone();
        match i18n {
            Some(i18n) => {
                let language = i18n.current_language();
                i18n.t(&language, key)
            }
            None => key.to_string(),
        }
    }

    /// 刷新托盘菜单文案。
    /// 返回：无；托盘尚未创建时忽略。
    fn refresh_tray_labels(&self) {
        let labels = self.tray_labels();
        if let Some(tray) = self.tray.lock().expect("host tray lock poisoned").as_ref() {
            tray.set_labels(labels);
        }
    }

    /// 显示或拖窗启动后的短暂失焦抑制，避免 Map 或 OS 接管瞬间被 on_deactivated 立刻隐藏；
    /// 仅延长截止时间，不会缩短既有的更晚保护窗口。
    /// 参数：ms - 自当前时刻起需要继续抑制失焦隐藏的毫秒数。
    /// 返回：无。
    pub fn arm_deactivate_guard(&self, ms: u64) {
        let target = monotonic_now_ms().saturating_add(ms);
        self.ignore_deactivate_until_ms
            .fetch_max(target, Ordering::AcqRel);
    }

    /// 立即解除失焦隐藏抑制（例如拖窗完成后恢复正常失焦关闭）。
    /// 返回：无。
    pub fn disarm_deactivate_guard(&self) {
        self.ignore_deactivate_until_ms.store(0, Ordering::Release);
    }

    /// 失焦隐藏是否处于抑制窗口内。
    pub fn should_ignore_deactivate(&self) -> bool {
        let until = self.ignore_deactivate_until_ms.load(Ordering::Acquire);
        if until == 0 {
            return false;
        }
        monotonic_now_ms() < until
    }

    /// 广播一条宿主事件。
    /// 参数：event - 推送给视图的事件。
    /// 返回：无；无订阅者时忽略。
    fn publish(&self, event: HostEvent) {
        let _ = self.events.send(event);
    }
}

impl Host for GpuiHost {
    fn hide_main_window(&self) {
        let expected_gen = self.main_visibility_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.visible.store(false, Ordering::Release);
        self.disarm_deactivate_guard();
        if self.wayland_main.load(Ordering::Acquire) {
            if self.main_alive.load(Ordering::Acquire) {
                tracing::info!("hide_main_window: Wayland remove_window");
                self.publish(HostEvent::ApplyMainWindowVisibility(false));
            }
            return;
        }
        let hwnd = self.hwnd.clone();
        let visibility_gen = self.main_visibility_gen.clone();
        self.run_on_foreground(move || {
            if visibility_gen.load(Ordering::Acquire) == expected_gen {
                let h = hwnd.load(Ordering::Acquire);
                platform::hide_window(h);
            }
        });
        // GPUI 可能在首帧/MapNotify 之后再次 map override-redirect PopUp，按递增时间点异步补隐藏。
        #[cfg(target_os = "linux")]
        self.spawn_linux_visibility_retries(
            self.hwnd.clone(),
            self.main_visibility_gen.clone(),
            expected_gen,
            &[50, 150, 400, 1000, 2500],
            false,
        );
    }

    fn show_main_window(&self) {
        let expected_gen = self.main_visibility_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.visible.store(true, Ordering::Release);
        self.arm_deactivate_guard(600);
        if self.wayland_main.load(Ordering::Acquire) {
            if self.main_alive.load(Ordering::Acquire) {
                tracing::info!("show_main_window: Wayland 窗口仍存活，请求 activate");
                self.publish(HostEvent::ApplyMainWindowVisibility(true));
            } else {
                tracing::info!("show_main_window: Wayland 重建搜索窗");
                let _ = self.commands.send(HostCommand::OpenMainWindow);
            }
            return;
        }
        if self.main_view_ready.load(Ordering::Acquire) {
            self.publish(HostEvent::PrepareMainWindowShow { expected_gen });
            return;
        }
        self.complete_show_main_window(expected_gen);
    }

    fn is_main_window_visible(&self) -> bool {
        let flag = self.visible.load(Ordering::Acquire);
        if self.wayland_main.load(Ordering::Acquire) {
            return flag;
        }
        flag && platform::is_window_visible(self.hwnd())
    }

    fn set_main_window_position(&self, x: i32, y: i32) {
        // Wayland xdg_toplevel 位置由合成器决定，客户端不能随意 move。
        if self.wayland_main.load(Ordering::Acquire) {
            tracing::debug!(
                x,
                y,
                "忽略 set_main_window_position：Wayland toplevel 不可客户端定位"
            );
            return;
        }
        let hwnd = self.hwnd.clone();
        self.run_on_foreground(move || {
            platform::set_window_position(hwnd.load(Ordering::Acquire), x, y);
        });
    }

    fn main_window_position(&self) -> Option<(i32, i32)> {
        platform::window_position(self.hwnd())
    }

    fn monitor_info(&self) -> Vec<MonitorInfo> {
        platform::monitor_info()
    }

    fn show_settings_target(&self, target: SettingsNavigationTarget) {
        self.show_settings_window_with_target(target);
    }

    fn hide_settings_window(&self) {
        let should_publish = {
            let mut state = self
                .settings_state
                .lock()
                .expect("settings state lock poisoned");
            state.visibility_gen = state.visibility_gen.wrapping_add(1);
            self.settings_visibility_gen
                .store(state.visibility_gen, Ordering::Release);
            state.visible = false;
            if !state.alive {
                state.pending_target = None;
            }
            state.alive
        };
        if should_publish {
            tracing::info!("hide_settings_window: 请求销毁设置窗");
            self.publish(HostEvent::ApplySettingsWindowVisibility(false));
        }
    }

    fn set_settings_window_title(&self, title: &str) {
        let title = title.to_string();
        *self
            .settings_title
            .lock()
            .expect("settings title lock poisoned") = Some(title.clone());
        let hwnd = self.settings_hwnd.clone();
        self.run_on_foreground(move || {
            platform::set_window_title(hwnd.load(Ordering::Acquire), &title);
        });
    }

    fn notify(&self, title: &str, body: &str) {
        let title = title.to_string();
        let body = body.to_string();
        runtime::spawn_blocking(move || {
            let mut n = notify_rust::Notification::new();
            n.summary(&title).body(&body);
            #[cfg(windows)]
            {
                n.app_id(APP_ID);
            }
            #[cfg(target_os = "linux")]
            {
                n.appname("Hare");
            }
            if let Err(error) = n.show() {
                tracing::warn!("发送系统通知失败: {error}");
            }
        });
    }

    fn exit(&self) {
        let _ = self.commands.send(HostCommand::Exit);
    }

    fn emit_session_state(&self, event: SessionStateEvent) {
        self.publish(HostEvent::SessionState(event));
    }

    fn emit_candidates_ready(&self) {
        self.publish(HostEvent::CandidatesReady);
    }

    fn emit_config_changed(&self, config_component_id: &str, component_type: &str) {
        self.publish(HostEvent::ConfigChanged {
            component_id: config_component_id.to_string(),
            component_type: component_type.to_string(),
        });
    }

    fn emit_inspector_state_updated(&self) {
        self.publish(HostEvent::InspectorStateUpdated);
    }

    fn emit_icon_updated(&self, candidate_generation: u64, id: CandidateId, icon: &str) {
        self.publish(HostEvent::IconUpdated {
            candidate_generation,
            id,
            icon: icon.to_string(),
        });
    }

    fn emit_plugin_installed(&self, plugin_id: &str, name: &str, version: &str) {
        self.publish(HostEvent::PluginInstalled {
            plugin_id: plugin_id.to_string(),
            name: name.to_string(),
            version: version.to_string(),
        });
    }

    fn emit_plugin_uninstalled(&self, plugin_id: &str) {
        self.publish(HostEvent::PluginUninstalled {
            plugin_id: plugin_id.to_string(),
        });
    }

    fn emit_plugin_state_changed(&self, plugin_id: &str, state: PluginRuntimeState, enabled: bool) {
        self.publish(HostEvent::PluginStateChanged {
            plugin_id: plugin_id.to_string(),
            state,
            enabled,
        });
    }

    fn emit_update_state_changed(&self) {
        self.publish(HostEvent::UpdateStateChanged);
    }

    /// 设置托盘图标可见性；若设为可见且托盘尚未创建，则在单把托盘锁内幂等按需创建。
    /// 参数：visible - 目标可见性。
    /// 返回：无；创建失败时仅记录警告日志。
    fn tray_set_visible(&self, visible: bool) {
        let prepared = if visible {
            let icon_path = self
                .tray_icon
                .lock()
                .expect("host tray icon lock poisoned")
                .clone();
            if icon_path.is_empty() {
                None
            } else {
                Some((
                    icon_path,
                    self.tray_labels(),
                    self.game_mode.load(Ordering::Acquire),
                ))
            }
        } else {
            None
        };

        let mut guard = self.tray.lock().expect("host tray lock poisoned");
        if visible
            && guard.is_none()
            && let Some((icon_path, labels, game)) = prepared
        {
            match Tray::new(icon_path, labels, true, game) {
                Ok(tray) => *guard = Some(tray),
                Err(error) => tracing::warn!("重试创建系统托盘失败: {error}"),
            }
        }
        if let Some(tray) = guard.as_ref() {
            tray.set_visible(visible);
        }
    }

    fn tray_update_language(&self) {
        self.refresh_tray_labels();
    }

    fn tray_set_game_mode(&self, checked: bool) {
        self.game_mode.store(checked, Ordering::Release);
        if let Some(tray) = self.tray.lock().expect("host tray lock poisoned").as_ref() {
            tray.set_game(checked);
        }
    }

    fn tray_set_update_available(&self, version: Option<&str>) {
        *self
            .update_available_version
            .lock()
            .expect("host update version lock poisoned") = version.map(str::to_string);
        self.refresh_tray_labels();
    }
}

/// 进程单调时钟基准；保证失焦保护窗口不受系统墙钟校时回拨或跳跃影响。
static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();

/// 读取自进程首次计时以来的单调毫秒数（从 `1` 起计数，保留 `0` 作为未武装哨兵）。
/// 返回：单调递增且恒不为 `0` 的毫秒数。
fn monotonic_now_ms() -> u64 {
    let epoch = MONOTONIC_EPOCH.get_or_init(Instant::now);
    let elapsed = u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
    elapsed.saturating_add(1)
}

#[cfg(test)]
mod common_tests {
    use super::monotonic_now_ms;

    #[test]
    fn monotonic_now_ms_starts_nonzero_and_never_decreases() {
        let t1 = monotonic_now_ms();
        let t2 = monotonic_now_ms();
        assert!(t1 >= 1, "单调时钟必须从 1 开始以保留 0 哨兵");
        assert!(t2 >= t1, "单调时钟不得回退");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{ThreadId, current};
    use std::time::Duration;

    use gpui_kit::{ForegroundExecutor, PlatformDispatcher, Priority, RunnableVariant};
    use hare_core::core::host::Host as _;
    use hare_core::core::i18n::I18nManager;
    use tokio::sync::mpsc;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW,
        RegisterClassW, SetWindowLongPtrW, WINDOW_EX_STYLE, WM_ACTIVATE, WM_MOVE, WM_SHOWWINDOW,
        WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::PCWSTR;

    use super::{GpuiHost, HostEvent};
    use crate::platform::{is_dark_mode_allowed_for_app, lock_app_dark_mode_for_test};

    /// 测试用前台任务分发器：把主线程任务暂存到 FIFO 队列，待调用方在无借用时统一排空。
    ///
    /// 仅限本测试模块使用，用于模拟 GPUI 主线程事件循环在 `App` 借用释放后执行前台任务。
    struct QueueDispatcher {
        /// 创建该分发器的主线程 ID。
        main_thread: ThreadId,
        /// 待在主线程执行的前台任务队列。
        main_queue: Mutex<VecDeque<RunnableVariant>>,
    }

    impl QueueDispatcher {
        /// 创建绑定到当前线程的测试分发器。
        fn new() -> Arc<Self> {
            Arc::new(Self {
                main_thread: current().id(),
                main_queue: Mutex::new(VecDeque::new()),
            })
        }

        /// 按 FIFO 顺序排空并执行所有已入队的主线程任务。
        fn drain_main_thread(&self) {
            while let Some(runnable) = self
                .main_queue
                .lock()
                .expect("queue lock poisoned")
                .pop_front()
            {
                runnable.run();
            }
        }

        /// 当前主线程队列中等待执行的任务数。
        fn pending_count(&self) -> usize {
            self.main_queue.lock().expect("queue lock poisoned").len()
        }
    }

    impl PlatformDispatcher for QueueDispatcher {
        fn is_main_thread(&self) -> bool {
            current().id() == self.main_thread
        }

        fn dispatch(&self, runnable: RunnableVariant, _priority: Priority) {
            runnable.run();
        }

        fn dispatch_on_main_thread(&self, runnable: RunnableVariant, _priority: Priority) {
            self.main_queue
                .lock()
                .expect("queue lock poisoned")
                .push_back(runnable);
        }

        fn dispatch_after(&self, _duration: Duration, runnable: RunnableVariant) {
            self.dispatch_on_main_thread(runnable, Priority::Medium);
        }

        fn spawn_realtime(&self, f: Box<dyn FnOnce() + Send>) {
            f();
        }
    }

    /// 模拟 GPUI 窗口回调状态：在 WndProc 收到同步消息时尝试可变借用 `app`。
    ///
    /// 仅限本测试模块使用，用于复现“持有 App 可变借用时同步调用 Win32 窗口 API 导致重入”的故障。
    struct ProbeWindowState {
        /// 模拟 GPUI `App` 的 RefCell；外层输入事件处理期间处于可变借用态。
        app: RefCell<()>,
        /// WndProc 重入时发生借用冲突的次数。
        borrow_conflicts: AtomicUsize,
        /// WndProc 在无借用冲突时处理的窗口消息数。
        clean_messages: AtomicUsize,
    }

    unsafe extern "system" fn probe_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: 测试窗口销毁前始终先清空 GWLP_USERDATA，非空时指向调用方栈上存活的 ProbeWindowState。
        let state_ptr =
            unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const ProbeWindowState;
        if !state_ptr.is_null() && matches!(msg, WM_SHOWWINDOW | WM_SIZE | WM_MOVE | WM_ACTIVATE) {
            let state = unsafe { &*state_ptr };
            match state.app.try_borrow_mut() {
                Ok(_guard) => {
                    state.clean_messages.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    state.borrow_conflicts.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// 创建绑定 `ProbeWindowState` 的隐藏测试窗口。
    /// 参数：probe - 挂载到 `GWLP_USERDATA` 的探针状态。
    /// 返回：测试窗口 HWND；销毁前需先清空 `GWLP_USERDATA`。
    fn create_probe_window(probe: &ProbeWindowState) -> HWND {
        let class_name: Vec<u16> = "HareHostReentrancyProbe\0".encode_utf16().collect();
        let wnd_class = WNDCLASSW {
            lpfnWndProc: Some(probe_wndproc),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wnd_class);
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                320,
                200,
                None,
                None,
                None,
                None,
            )
        }
        .expect("failed to create probe window");

        unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (probe as *const ProbeWindowState) as isize,
            );
        }
        hwnd
    }

    /// 持有模拟 App 可变借用期间调用宿主窗口操作，不得同步重入 WndProc；
    /// 借用释放并排空前台队列后，窗口消息应正常投递且零冲突。
    #[test]
    fn show_settings_window_does_not_reenter_wndproc_synchronously() {
        let probe = Box::new(ProbeWindowState {
            app: RefCell::new(()),
            borrow_conflicts: AtomicUsize::new(0),
            clean_messages: AtomicUsize::new(0),
        });
        let hwnd = create_probe_window(&probe);

        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher.clone()).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);
        host.settings_state.lock().unwrap().visible = true;
        assert!(host.attach_settings(hwnd.0 as isize, false).is_some());

        {
            // 模拟 GPUI `on_input` 回调正在可变借用 App。
            let _app_borrow = probe.app.borrow_mut();
            host.show_settings_window();
            host.set_settings_window_title("Hare");
            host.hide_settings_window();
        }

        let conflicts_during_borrow = probe.borrow_conflicts.load(Ordering::Relaxed);
        let messages_before_drain = probe.clean_messages.load(Ordering::Relaxed);

        // App 借用释放后排空前台队列，验证延迟后的 Win32 窗口调用按序生效且零冲突。
        dispatcher.drain_main_thread();

        let conflicts_after_drain = probe.borrow_conflicts.load(Ordering::Relaxed);
        let messages_after_drain = probe.clean_messages.load(Ordering::Relaxed);

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
        }

        assert_eq!(
            conflicts_during_borrow, 0,
            "show_settings_window 在 App 借用期间同步重入 WndProc，导致 {conflicts_during_borrow} 次 RefCell 冲突"
        );
        assert_eq!(
            messages_before_drain, 0,
            "窗口操作应在当前 App 借用结束后再执行，不应在借用期内同步触发 WndProc"
        );
        assert_eq!(
            conflicts_after_drain, 0,
            "排空前台队列后不应发生 RefCell 冲突"
        );
        assert!(
            messages_after_drain > 0,
            "排空前台队列后应实际执行延迟的 Win32 窗口操作"
        );
    }

    /// 连续调用 `show_main_window` 后立即 `hide_main_window`，排空队列时过时的显示请求不应触发。
    #[test]
    fn cancelled_show_main_window_skips_stale_event() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher.clone()).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);
        let mut events = host.subscribe();

        host.show_main_window();
        host.hide_main_window();
        dispatcher.drain_main_thread();

        assert!(!host.is_main_window_visible(), "最终状态应保持隐藏");
        assert!(
            !matches!(events.try_recv(), Ok(HostEvent::MainWindowShown)),
            "已被后续 hide 取消的 show 不应再广播 MainWindowShown"
        );
    }

    /// 视图已挂载时 `show_main_window` 先广播 `PrepareMainWindowShow`，由视图预聚焦后再完成系统显示，
    /// 且期间收到 `hide_main_window` 时过时代际的 `complete_show_main_window` 必须被跳过。
    #[test]
    fn show_main_window_prepares_focus_before_completing_and_honors_cancel() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher.clone()).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);
        let mut events = host.subscribe();
        host.set_main_view_ready(true);

        host.show_main_window();
        assert_eq!(
            dispatcher.pending_count(),
            0,
            "视图已挂载时应先等视图预聚焦，再入队系统 show_window"
        );
        let expected_gen = match events.try_recv() {
            Ok(HostEvent::PrepareMainWindowShow { expected_gen }) => expected_gen,
            other => panic!("应收到 PrepareMainWindowShow，实际为 {other:?}"),
        };
        assert!(host.is_main_visibility_gen(expected_gen));

        host.complete_show_main_window(expected_gen);
        dispatcher.drain_main_thread();
        assert!(
            matches!(events.try_recv(), Ok(HostEvent::MainWindowShown)),
            "完成显示后应广播 MainWindowShown"
        );

        // 再次唤起但在完成显示前被 hide 取消：旧代际完成请求应被跳过。
        host.show_main_window();
        let cancelled_gen = match events.try_recv() {
            Ok(HostEvent::PrepareMainWindowShow { expected_gen }) => expected_gen,
            other => panic!("应收到第二次 PrepareMainWindowShow，实际为 {other:?}"),
        };
        host.hide_main_window();
        assert!(!host.is_main_visibility_gen(cancelled_gen));
        host.complete_show_main_window(cancelled_gen);
        dispatcher.drain_main_thread();
        assert!(
            !matches!(events.try_recv(), Ok(HostEvent::MainWindowShown)),
            "已被后续 hide 取消的旧代际不应广播 MainWindowShown"
        );
    }

    /// 主题变更通知应通过广播通道送达，且深色模式同步必须异步投递避免 WndProc 重入，
    /// 排空前台队列后同时更新进程级 Win32 原生菜单深浅色状态。
    #[test]
    fn sync_window_dark_mode_queues_on_foreground_and_broadcasts_theme_event() {
        let _guard = lock_app_dark_mode_for_test();
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher.clone()).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);
        let mut events = host.subscribe();

        host.notify_system_theme_changed();
        assert!(matches!(
            events.try_recv(),
            Ok(HostEvent::SystemThemeChanged)
        ));

        let probe = Box::new(ProbeWindowState {
            app: RefCell::new(()),
            borrow_conflicts: AtomicUsize::new(0),
            clean_messages: AtomicUsize::new(0),
        });
        let hwnd = create_probe_window(&probe);
        host.settings_state.lock().unwrap().visible = true;
        assert!(host.attach_settings(hwnd.0 as isize, false).is_some());
        dispatcher.drain_main_thread();
        assert_eq!(dispatcher.pending_count(), 0);
        {
            let _app_borrow = probe.app.borrow_mut();
            host.sync_window_dark_mode(true);
            assert!(
                dispatcher.pending_count() > 0,
                "DWM 深色模式同步必须异步入队到前景执行器，不得在 App 借用期内同步执行"
            );
        }
        assert_eq!(probe.borrow_conflicts.load(Ordering::Relaxed), 0);
        dispatcher.drain_main_thread();
        assert_eq!(dispatcher.pending_count(), 0);
        assert_eq!(probe.borrow_conflicts.load(Ordering::Relaxed), 0);
        if let Some(allowed_dark) = is_dark_mode_allowed_for_app() {
            assert!(allowed_dark, "排空队列后进程原生菜单深色模式应启用");
        }

        host.sync_window_dark_mode(false);
        dispatcher.drain_main_thread();
        if let Some(allowed_dark) = is_dark_mode_allowed_for_app() {
            assert!(!allowed_dark, "切回浅色后进程原生菜单深色模式应关闭");
        }

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn deactivate_guard_arms_extends_and_disarms_cleanly() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);

        assert!(!host.should_ignore_deactivate());
        host.arm_deactivate_guard(1500);
        assert!(host.should_ignore_deactivate());
        // 更短的续期不应覆盖更晚的截止时间戳。
        host.arm_deactivate_guard(200);
        assert!(host.should_ignore_deactivate());
        host.disarm_deactivate_guard();
        assert!(!host.should_ignore_deactivate());
    }

    #[test]
    fn show_settings_window_lazily_requests_open_and_hides_visible_search_window() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher).to_send();
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);

        host.show_main_window();
        assert!(host.visible.load(Ordering::Acquire));
        assert!(!host.is_settings_window_alive());

        host.show_settings_window();

        assert!(
            !host.visible.load(Ordering::Acquire),
            "打开设置窗时必须同步隐藏仍可见的搜索主窗，避免覆盖遮挡设置窗"
        );
        assert!(host.is_settings_window_visible_flag());
        assert!(
            matches!(
                command_rx.try_recv(),
                Ok(super::HostCommand::OpenSettingsWindow)
            ),
            "设置窗尚未创建时应发送 OpenSettingsWindow 命令按需建窗"
        );
    }

    #[test]
    fn show_settings_target_handles_cold_start_latest_wins_default_and_live_events() {
        use hare_core::core::host::SettingsNavigationTarget;

        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher).to_send();
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);
        let mut events = host.subscribe();

        // 1. 冷启动连续指定目标：最后一次非默认目标胜出，消费后清空，并按需建窗。
        host.show_settings_target(SettingsNavigationTarget::PluginSettings(
            "file-search".to_string(),
        ));
        host.show_settings_target(SettingsNavigationTarget::Assistant);
        assert_eq!(
            host.take_pending_settings_target(),
            Some(SettingsNavigationTarget::Assistant)
        );
        assert_eq!(
            host.take_pending_settings_target(),
            None,
            "消费后待跳转目标应复位"
        );
        assert!(matches!(
            command_rx.try_recv(),
            Ok(super::HostCommand::OpenSettingsWindow)
        ));

        // 2. 设置窗已存活时：Default 不写入覆盖目标、不广播切页事件；具名目标同时置位并广播 NavigateSettings。
        {
            let mut state = host.settings_state.lock().unwrap();
            state.alive = true;
            state.active_token = 1;
        }
        host.show_settings_target(SettingsNavigationTarget::Default);
        assert_eq!(host.take_pending_settings_target(), None);
        assert!(
            events.try_recv().is_err(),
            "存活设置窗收到 Default 不应广播切页事件"
        );

        host.show_settings_target(SettingsNavigationTarget::PluginSettings(
            "file-search".to_string(),
        ));
        assert_eq!(
            host.take_pending_settings_target(),
            Some(SettingsNavigationTarget::PluginSettings(
                "file-search".to_string()
            ))
        );
        let received = events
            .try_recv()
            .expect("已存活设置窗应收到 NavigateSettings 事件");
        assert!(matches!(
            received,
            HostEvent::NavigateSettings(SettingsNavigationTarget::PluginSettings(ref id))
                if id == "file-search"
        ));

        // 3. 条件清空：收到旧目标回执不得误清已更新的待跳转目标。
        host.show_settings_target(SettingsNavigationTarget::About);
        host.show_settings_target(SettingsNavigationTarget::Assistant);
        host.clear_pending_settings_target_if(&SettingsNavigationTarget::About);
        assert_eq!(
            host.take_pending_settings_target(),
            Some(SettingsNavigationTarget::Assistant)
        );
        // 清空广播队列便于后续断言。
        while events.try_recv().is_ok() {}

        // 4. 存活窗口未消费目标即关闭时，必须清空残留 pending_target，避免劫持下次 Default 打开。
        host.show_settings_target(SettingsNavigationTarget::Assistant);
        let _ = events.try_recv();
        host.hide_settings_window();
        let _ = events.try_recv();
        assert_eq!(
            host.try_begin_close_settings(1),
            super::SettingsCloseDecision::Close
        );
        assert_eq!(
            host.take_pending_settings_target(),
            None,
            "关闭设置窗时必须清空残留的待跳转目标"
        );

        // 5. 冷启动阶段 Default 应覆盖更早的具名目标（最新请求胜出）。
        host.show_settings_target(SettingsNavigationTarget::About);
        host.show_settings_target(SettingsNavigationTarget::Default);
        assert_eq!(
            host.take_pending_settings_target(),
            None,
            "冷启动收到 Default 时应清空之前排队的具名目标"
        );

        // 6. 冷启动消费完初始目标后、attach_settings 前到达的新目标，应在 attach 时补发 NavigateSettings。
        host.show_settings_target(SettingsNavigationTarget::About);
        assert_eq!(
            host.take_pending_settings_target(),
            Some(SettingsNavigationTarget::About)
        );
        host.show_settings_target(SettingsNavigationTarget::PluginSettings(
            "cmd-run".to_string(),
        ));
        assert!(
            events.try_recv().is_err(),
            "attach 完成前不得提前发出存活态事件"
        );
        let _token = host.attach_settings(42, false).expect("attach 应成功");
        let late = events
            .try_recv()
            .expect("attach 完成后应补发建窗期间到达的 NavigateSettings");
        assert!(matches!(
            late,
            HostEvent::NavigateSettings(SettingsNavigationTarget::PluginSettings(ref id))
                if id == "cmd-run"
        ));
    }

    #[test]
    fn tray_update_available_label_persists_across_language_switch() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);

        let dir =
            std::env::temp_dir().join(format!("hare-host-tray-i18n-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("zh-Hans.json"),
            r#"{"tray":{"showSettings":"设置","refreshDatabase":"刷新","reregisterHotkeys":"热键","gameMode":"游戏","exitProgram":"退出","checkUpdate":"检查更新","updateAvailable":"发现新版本 v{version}"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("en.json"),
            r#"{"tray":{"showSettings":"Settings","refreshDatabase":"Refresh","reregisterHotkeys":"Hotkeys","gameMode":"Game","exitProgram":"Exit","checkUpdate":"Check for updates","updateAvailable":"Update available (v{version})"}}"#,
        )
        .unwrap();

        let i18n = I18nManager::load(dir.clone());
        i18n.set_language("zh-Hans");
        host.set_i18n(i18n.clone());

        assert_eq!(host.tray_labels().check_update, "检查更新");
        host.tray_set_update_available(Some("0.2.0"));
        assert_eq!(host.tray_labels().check_update, "发现新版本 v0.2.0");

        i18n.set_language("en");
        host.tray_update_language();
        assert_eq!(host.tray_labels().check_update, "Update available (v0.2.0)");

        host.tray_set_update_available(None);
        assert_eq!(host.tray_labels().check_update, "Check for updates");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 首次绑定窗口后的初始显隐必须经前景队列延后执行，不得在 App 借用期内同步重入 WndProc。
    #[test]
    fn finish_initial_visibility_does_not_reenter_wndproc_synchronously() {
        let main_probe = Box::new(ProbeWindowState {
            app: RefCell::new(()),
            borrow_conflicts: AtomicUsize::new(0),
            clean_messages: AtomicUsize::new(0),
        });
        let settings_probe = Box::new(ProbeWindowState {
            app: RefCell::new(()),
            borrow_conflicts: AtomicUsize::new(0),
            clean_messages: AtomicUsize::new(0),
        });
        let main_hwnd = create_probe_window(&main_probe);
        let settings_hwnd = create_probe_window(&settings_probe);

        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher.clone()).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);
        let mut events = host.subscribe();

        {
            let _main_borrow = main_probe.app.borrow_mut();
            let _settings_borrow = settings_probe.app.borrow_mut();
            host.attach(main_hwnd.0 as isize, false);
            host.finish_initial_main_window_visibility(main_hwnd.0 as isize, true);
            host.settings_state.lock().unwrap().visible = true;
            assert!(
                host.attach_settings(settings_hwnd.0 as isize, false)
                    .is_some()
            );
            host.finish_initial_settings_window_visibility(settings_hwnd.0 as isize, true);
        }

        assert_eq!(main_probe.borrow_conflicts.load(Ordering::Relaxed), 0);
        assert_eq!(settings_probe.borrow_conflicts.load(Ordering::Relaxed), 0);
        assert_eq!(main_probe.clean_messages.load(Ordering::Relaxed), 0);
        assert_eq!(settings_probe.clean_messages.load(Ordering::Relaxed), 0);

        dispatcher.drain_main_thread();

        let main_conflicts = main_probe.borrow_conflicts.load(Ordering::Relaxed);
        let settings_conflicts = settings_probe.borrow_conflicts.load(Ordering::Relaxed);
        let main_messages = main_probe.clean_messages.load(Ordering::Relaxed);
        let settings_messages = settings_probe.clean_messages.load(Ordering::Relaxed);

        unsafe {
            SetWindowLongPtrW(main_hwnd, GWLP_USERDATA, 0);
            SetWindowLongPtrW(settings_hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(main_hwnd);
            let _ = DestroyWindow(settings_hwnd);
        }

        assert_eq!(main_conflicts, 0);
        assert_eq!(settings_conflicts, 0);
        assert!(main_messages > 0);
        assert!(settings_messages > 0);
        assert!(matches!(events.try_recv(), Ok(HostEvent::MainWindowShown)));
    }

    /// 连续 `show -> hide -> show` 的 ABA 切换在排空队列后仅应广播一次最新代际的 `MainWindowShown`。
    #[test]
    fn aba_show_hide_show_only_emits_single_main_window_shown() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher.clone()).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);
        let mut events = host.subscribe();

        host.show_main_window();
        host.hide_main_window();
        host.show_main_window();
        dispatcher.drain_main_thread();

        assert!(matches!(events.try_recv(), Ok(HostEvent::MainWindowShown)));
        assert!(
            events.try_recv().is_err(),
            "过时显隐代际不得重复广播 MainWindowShown"
        );
    }

    /// 非 Wayland 平台调用 `hide_settings_window` 同样应置 `settings_state.visible = false`、
    /// 递增代际号并广播 `ApplySettingsWindowVisibility(false)` 以触发关窗销毁。
    #[test]
    fn hide_settings_window_publishes_close_event_on_non_wayland() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);
        let gen_before = {
            let mut state = host.settings_state.lock().unwrap();
            state.wayland = false;
            state.alive = true;
            state.visible = true;
            state.active_token = 1;
            state.visibility_gen
        };
        let mut events = host.subscribe();

        host.hide_settings_window();

        assert!(!host.is_settings_window_visible_flag());
        assert!(host.settings_state.lock().unwrap().visibility_gen > gen_before);
        assert!(matches!(
            events.try_recv(),
            Ok(HostEvent::ApplySettingsWindowVisibility(false))
        ));
    }

    /// 旧设置窗 `Drop` 携带过期实例令牌调用 `mark_settings_window_closed_if_token` 时，
    /// 不得误清新打开设置窗的 `alive` 与 `settings_hwnd`。
    #[test]
    fn stale_token_mark_settings_window_closed_does_not_clobber_new_window() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);

        host.show_settings_window();
        let token1 = host
            .attach_settings(1001, false)
            .expect("first attach should succeed");
        host.hide_settings_window();
        assert_eq!(
            host.try_begin_close_settings(token1),
            super::SettingsCloseDecision::Close
        );

        host.show_settings_window();
        let token2 = host
            .attach_settings(2002, false)
            .expect("second attach should succeed");
        assert_ne!(token1, token2);

        assert!(
            !host.mark_settings_window_closed_if_token(token1),
            "过期令牌不得清理新窗口状态"
        );
        assert!(host.is_settings_window_alive());
        assert_eq!(host.settings_hwnd.load(Ordering::Acquire), 2002);
        assert_eq!(host.settings_state.lock().unwrap().active_token, token2);

        assert!(host.mark_settings_window_closed_if_token(token2));
        assert!(!host.is_settings_window_alive());
        assert_eq!(host.settings_hwnd.load(Ordering::Acquire), 0);
    }

    /// 在异步建窗完成前调用 `hide_settings_window`，`attach_settings` 应原子返回 `None`
    /// 并保持 `alive == false`、`settings_hwnd == 0`，避免产生隐藏僵尸窗口。
    #[test]
    fn attach_settings_returns_none_when_hidden_before_attach() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher).to_send();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);
        let mut events = host.subscribe();

        // 非 Wayland 后端。
        host.show_settings_window();
        host.hide_settings_window();
        assert_eq!(host.attach_settings(1001, false), None);
        assert!(!host.is_settings_window_alive());
        assert!(!host.is_settings_window_visible_flag());
        assert_eq!(host.settings_hwnd.load(Ordering::Acquire), 0);
        assert!(events.try_recv().is_err());

        // Wayland 后端。
        host.show_settings_window();
        host.hide_settings_window();
        assert_eq!(host.attach_settings(0, true), None);
        assert!(!host.is_settings_window_alive());
        assert!(!host.is_settings_window_visible_flag());
        assert_eq!(host.settings_hwnd.load(Ordering::Acquire), 0);
        assert!(events.try_recv().is_err());
    }

    /// `try_begin_close_settings` 应与 `show_settings_window` 原子互斥：
    /// 恢复可见时中止关闭并保留 `alive == true`；关闭生效后 `show_settings_window` 立即派发 `OpenSettingsWindow`。
    #[test]
    fn try_begin_close_settings_is_atomic_with_show_settings_window() {
        let dispatcher = QueueDispatcher::new();
        let foreground = ForegroundExecutor::new(dispatcher).to_send();
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let host = GpuiHost::new(command_tx, foreground);

        host.show_settings_window();
        assert!(matches!(
            command_rx.try_recv(),
            Ok(super::HostCommand::OpenSettingsWindow)
        ));
        let token = host
            .attach_settings(1001, false)
            .expect("attach should succeed");

        // 1. hide 后在关闭裁决前发生 show：中止销毁并保留窗口存活。
        host.hide_settings_window();
        host.show_settings_window();
        assert_eq!(
            host.try_begin_close_settings(token),
            super::SettingsCloseDecision::KeepVisible
        );
        assert!(host.is_settings_window_alive());
        assert_eq!(host.settings_hwnd.load(Ordering::Acquire), 1001);
        assert!(command_rx.try_recv().is_err());

        // 2. hide 后关闭裁决生效：原子置 alive = false，随后 show 立即触发 OpenSettingsWindow。
        host.hide_settings_window();
        assert_eq!(
            host.try_begin_close_settings(token),
            super::SettingsCloseDecision::Close
        );
        assert!(!host.is_settings_window_alive());
        assert_eq!(host.settings_hwnd.load(Ordering::Acquire), 0);

        host.show_settings_window();
        assert!(matches!(
            command_rx.try_recv(),
            Ok(super::HostCommand::OpenSettingsWindow)
        ));

        // 3. 再次以旧令牌裁决应被判定为过期忽略。
        assert_eq!(
            host.try_begin_close_settings(token),
            super::SettingsCloseDecision::IgnoreStale
        );
    }
}
