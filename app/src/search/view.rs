//! 搜索主视图核心骨架：窗口生命周期、`on_host_event`、`sync_appearance` 与 `gpui-shell` 面板桥接。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::{
    AppContext as _, Context, Entity, FocusHandle, Image, Subscription, Task,
    UniformListScrollHandle, Window, px, size,
};
use hare_core::core::config::appearance_settings::{APPEARANCE_CONFIG_ID, AppearanceSettings};
use hare_core::core::config::{
    ConfigManager, GENERAL_CONFIG_ID, HOTKEY_CONFIG_ID, HotkeySettings, WINDOW_BEHAVIOR_CONFIG_ID,
    WindowBehaviorSettings,
};
use hare_core::core::host::Host as _;
use hare_core::kernel;
use hare_core::runtime;
use hare_core::state::app_state::AppState;
use hare_core::updater::{UpdateFailureStage, UpdateState};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{PanelInteraction, PanelQueryTrigger, PluginRuntimeState};
use tokio::sync::broadcast;
use tokio::sync::oneshot;

use crate::host::{GpuiHost, HostEvent};
use crate::image_cache::BoundedImageRegistry;
use crate::platform;
use crate::shell::{PluginUiHost, PluginView, Surface, session_snapshot};
use crate::theme::{self, SearchPalette};

use super::drag::{
    DeactivateDragAction, X11DragState, evaluate_deactivate_on_drag,
    hide_main_window_and_persist_with,
};
use super::metrics::{Metrics, compute_window_height};
use super::model::{
    ExcludeState, InlineState, Mode, PanelInputMatch, PanelState, ParamState, SearchItem,
    SearchItemIcon, decode_icon, decode_image_bytes,
};
use super::render::{SearchUpdateBadge, should_show_inline_update_strip};

/// 上一次观测到的后端更新阶段（仅用于视图层边沿转换检测：UAC 取消回退提示与失败自动展开）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ObservedUpdateStage {
    /// 空闲、检查中或已是最新。
    Other,
    /// 发现可用新版本。
    Available,
    /// 正在下载安装包。
    Downloading,
    /// 正在启动安装程序并等待权限确认。
    Installing,
    /// 下载或安装失败（持有版本信息）。
    Failed,
    /// 刚升级重启核验成功。
    JustUpdated,
}

/// 将后端 `UpdateState` 映射为视图边沿检测阶段。
///
/// 参数：`state` - 后端更新状态快照。
/// 返回：对应的 `ObservedUpdateStage`。
pub(super) fn classify_update_stage(state: &UpdateState) -> ObservedUpdateStage {
    match state {
        UpdateState::Available(_) => ObservedUpdateStage::Available,
        UpdateState::Downloading { .. } => ObservedUpdateStage::Downloading,
        UpdateState::Installing { .. } => ObservedUpdateStage::Installing,
        UpdateState::Failed {
            stage: UpdateFailureStage::Download | UpdateFailureStage::Install,
            release: Some(_),
            ..
        } => ObservedUpdateStage::Failed,
        UpdateState::JustUpdated { .. } => ObservedUpdateStage::JustUpdated,
        _ => ObservedUpdateStage::Other,
    }
}

/// 搜索主视图（负责搜索窗生命周期、状态持有、宿主事件与第三方脚本桥接）。
///
/// 仅供 `search` 子模块内部与 `app/src/main.rs` 构造挂载使用；渲染、拖拽、按键、会话与排除
/// 分支分别委托给同级子模块实现。
pub struct SearchView {
    /// 内核状态。
    pub(super) state: Arc<AppState>,
    /// 宿主实现。
    pub(super) host: Arc<GpuiHost>,
    /// 主输入框。
    pub(super) input: Entity<InputState>,
    /// 搜索窗根容器焦点句柄（用于失焦兜底与非文本浮层接收键盘导航）。
    pub(super) focus_handle: FocusHandle,
    /// 当前查询文本。
    pub(super) query: String,
    /// 当前候选列表。
    pub(super) results: Vec<SearchItem>,
    /// 当前选中的可执行候选下标；列表为空或全为只读提示行时为 `None`。
    pub(super) selected: Option<usize>,
    /// 选中动作下标。
    pub(super) selected_action: usize,
    /// 当前会话形态。
    pub(super) mode: Mode,
    /// 行内参数状态。
    pub(super) inline: Option<InlineState>,
    /// 参数面板状态。
    pub(super) params: Option<ParamState>,
    /// 插件面板状态。
    pub(super) panel: Option<PanelState>,
    /// 行内插件返回 `QueryResponse::List` / `Empty` 时的归属插件 id（`None` 表示宿主默认搜索）。
    pub(super) list_plugin_id: Option<String>,
    /// 行内列表归属插件是否声明在快捷键配置变更后立即重查刷新。
    pub(super) list_refresh_on_hotkey_change: bool,
    /// 当前插件面板的交互契约（由 `SessionStateEvent::Plugin` 下发）。
    pub(super) panel_interaction: Option<PanelInteraction>,
    /// 当前插件面板的本地输入匹配模型（由 `SessionStateEvent::Plugin` 下发）。
    pub(super) panel_input_match: Option<PanelInputMatch>,
    /// `OnEnter` 模式下输入已变更、尚未发起确认查询的标记。
    pub(super) panel_query_dirty: bool,
    /// 插件面板输入防抖任务（新输入替换并取消旧任务）。
    pub(super) panel_debounce_task: Option<Task<()>>,
    /// 第三方插件脚本视图。
    pub(super) plugin_view: Option<PluginView>,
    /// 插件脚本加载错误。
    pub(super) plugin_view_error: Option<String>,
    /// 插件脚本宿主。
    plugin_ui: Option<Rc<RefCell<PluginUiHost>>>,
    /// 隐藏方式选择面板状态。
    pub(super) exclude: Option<ExcludeState>,
    /// 最近会话代际。
    pub(super) generation: u64,
    /// 最近候选缓存世代。
    pub(super) candidate_generation: u64,
    /// 查询序号（丢弃过期响应）。
    pub(super) query_seq: u64,
    /// 确认序号（重置或退出子模式时递增以丢弃过期确认结果）。
    pub(super) confirm_seq: u64,
    /// 窗口内热键唤醒插件的序号（独立于 `query_seq`，防止会话事件自取消唤醒任务）。
    pub(super) wake_seq: u64,
    /// 确认请求是否在途。
    pub(super) confirm_in_flight: bool,
    /// 最近错误提示。
    pub(super) status: Option<String>,
    /// 用户在本次运行会话中点击忽略的新版本号（不含 `v` 前缀）；`None` 表示未忽略，检测到更高版本时自动失效。
    pub(super) dismissed_update_version: Option<String>,
    /// 搜索栏下方紧凑内联更新条（失败错误/非自动安装引导）是否展开。
    pub(super) update_strip_expanded: bool,
    /// 用户取消系统 UAC 权限确认后回退至 `Available` 的短时温和提示标记（2.5 秒后自动清除）。
    pub(super) update_uac_cancelled_notice: bool,
    /// 最近一次观测到的后端更新阶段（用于边沿触发自动展开与 UAC 取消提示）。
    pub(super) last_update_stage: ObservedUpdateStage,
    /// UAC 取消短时提示自动清除定时任务。
    pub(super) update_notice_task: Option<Task<()>>,
    /// 首次可见激活展示 `JustUpdated` 成功胶囊后的 10 秒自动收敛单飞任务。
    pub(super) just_updated_ack_task: Option<Task<()>>,
    /// 空查询是否加载主页。
    pub(super) home_enabled: bool,
    /// 空格是否等同 Enter。
    pub(super) space_is_enter: bool,
    /// Esc 是否优先隐藏而非清空。
    pub(super) esc_hide_priority: bool,
    /// 是否启用搜索窗拖动并记忆位置。
    pub(super) drag_enabled: bool,
    /// 输入槽空白态按下左键后待判定 4px 拖动阈值的窗口坐标原点；None 表示未在等待判定。
    pub(super) pending_drag_origin: Option<(f32, f32)>,
    /// Linux X11 客户端增量拖动进行中状态；None 表示未进行 X11 拖动。
    pub(super) x11_drag: Option<X11DragState>,
    /// 窗口边界变更后延迟 250ms 持久化位置的去抖任务；None 表示无待执行保存。
    pub(super) bounds_save_task: Option<Task<()>>,
    /// Windows 原生模态拖动循环监视任务；None 表示当前未监视模态移动结束。
    pub(super) os_drag_task: Option<Task<()>>,
    /// 当前是否正处于 OS 托管拖窗过程中（Windows 模态移动 / Wayland 合成器拖动）。
    pub(super) dragging: bool,
    /// 向上选择键配置。
    pub(super) move_up_key: String,
    /// 向下选择键配置。
    pub(super) move_down_key: String,
    /// 当前尺寸参数。
    pub(super) metrics: Metrics,
    /// 上一次已下发给 `window.resize` 的 `(outer_w, outer_h, scale_factor)` 热路径缓存。
    ///
    /// 失效点与触发者：`SearchView::new` 初始化为 `None`；每次 `SearchView::resize` 计算出的
    /// 外框尺寸或 `window.scale_factor()` 变化时更新并重发。窗口重建会创建新 `SearchView` 实例。
    last_outer_size: Option<(f32, f32, f32)>,
    /// 搜索窗独立色板（消费 `appearance-config` 14 项自定义配色）。
    pub(super) palette: SearchPalette,
    /// 当前生效的深浅模式。
    pub(super) is_dark: bool,
    /// 当前窗口后端是否具备逐像素 Alpha 透明合成能力的热路径缓存。
    ///
    /// 失效点与触发者：`SearchView::new` 初始化，并在每次 `HostEvent::MainWindowShown`、
    /// `HostEvent::ApplyMainWindowVisibility(true)` 与 `sync_appearance` 时重探测刷新，
    /// 避免在每帧 `render()` 触发 X11 往返查询。
    pub(super) supports_alpha_compositing: bool,
    /// 已解码的背景图片。
    pub(super) bg_image: Option<Arc<Image>>,
    /// 当前背景图片对应的资源键，用于变更去重。
    bg_image_source: String,
    /// 背景图片异步加载序号，丢弃过期结果。
    bg_image_seq: u64,
    /// 候选列表虚拟滚动状态。
    pub(super) scroll: UniformListScrollHandle,
    /// 窗口是否处于用户可见激活态。
    pub(super) active: bool,
    /// 当前查询任务（新查询取消旧任务）。
    pub(super) query_task: Option<Task<()>>,
    /// 当前查询列表的受限并发异步补图与分批回填任务（新查询、重置或切换面板时丢弃并中止）。
    pub(super) icon_task: Option<Task<()>>,
    /// 超出首屏预留边距（`max_visible_results + 4`）的延迟补图映射表，仅在滚动进入视口后按需拉取。
    pub(super) deferred_icons: HashMap<u64, IconRequest>,
    /// 已从 `deferred_icons` 移出、等待后台单飞延迟补图任务消费的请求队列。
    pub(super) queued_lazy_icons: Vec<(u64, IconRequest)>,
    /// 正在或已尝试通过延迟补图拉取的视图项 ID 集合（防止失败图标在滚动渲染中无限重试）。
    pub(super) lazy_icons_in_flight: HashSet<u64>,
    /// 本轮事件循环是否已调度 `flush_lazy_icons`。
    pub(super) lazy_icon_flush_scheduled: bool,
    /// 当前滚动延迟补图的单飞后台任务。
    pub(super) lazy_icon_task: Option<Task<()>>,
    /// 当前确认任务。
    pub(super) confirm_task: Option<Task<()>>,
    /// 窗口内热键唤醒插件的异步任务（与 `query_task` 隔离）。
    pub(super) wake_task: Option<Task<()>>,
    /// 输入与窗口激活订阅。
    _subscriptions: Vec<Subscription>,
    /// 宿主事件/命令消费任务。
    _task: Task<()>,
}

impl SearchView {
    /// 创建搜索视图并启动会话事件订阅。
    /// 参数：state - 内核状态；host - 宿主；window/cx - GPUI 上下文。
    /// 返回：已聚焦输入框的视图。
    pub fn new(
        state: Arc<AppState>,
        host: Arc<GpuiHost>,
        plugin_ui: Option<Rc<RefCell<PluginUiHost>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = state.get_config_manager();
        let appearance = theme::load_appearance_settings(&config);
        let metrics = Metrics::from_settings(&appearance);
        let host_api = state.get_host_api();
        let is_dark = theme::resolve_current_is_dark(&config, &host_api);
        let supports_alpha_compositing = platform::supports_transparent_compositing(window);
        let palette = SearchPalette::from_settings(&appearance, is_dark);
        let placeholder = search_placeholder(&state, &appearance);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let focus_handle = cx.focus_handle();

        let input_subscription =
            cx.subscribe_in(&input, window, |this, input, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_input_changed(input, window, cx);
                }
            });

        let focus_lost = cx.on_focus_lost(window, |this, window, cx| {
            this.restore_lost_focus(window, cx);
        });

        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.on_activated(window, cx);
            } else {
                this.on_deactivated(window, cx);
            }
        });

        let bounds_observer = cx.observe_window_bounds(window, |this, window, cx| {
            this.on_window_bounds_changed(window, cx);
        });

        let event_receiver = host.subscribe();
        host.set_main_view_ready(true);
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut receiver = event_receiver;
            loop {
                match receiver.recv().await {
                    Ok(event) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.on_host_event(event, window, cx);
                        });
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!("宿主事件积压，跳过 {skipped} 条，触发完整重同步");
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.resync_after_lag(window, cx);
                        });
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let state_close = state.clone();
        window.on_window_should_close(cx, {
            let host = host.clone();
            move |window, cx| {
                let drag_enabled = load_window_behavior_settings(&state_close.get_config_manager())
                    .is_enable_drag_window;
                hide_then_blur(
                    || hide_main_window_and_persist_with(&state_close, &host, drag_enabled),
                    || window.blur(cx),
                );
                state_close.get_session_dispatcher().reset_session(true);
                false
            }
        });

        let initial_update_stage = classify_update_stage(&state.updater().snapshot());
        let mut view = Self {
            state,
            host,
            input,
            focus_handle,
            query: String::new(),
            results: Vec::new(),
            selected: None,
            selected_action: 0,
            mode: Mode::Search,
            inline: None,
            params: None,
            panel: None,
            list_plugin_id: None,
            list_refresh_on_hotkey_change: false,
            panel_interaction: None,
            panel_input_match: None,
            panel_query_dirty: false,
            panel_debounce_task: None,
            plugin_view: None,
            plugin_view_error: None,
            plugin_ui,
            exclude: None,
            generation: 0,
            candidate_generation: 0,
            query_seq: 0,
            confirm_seq: 0,
            wake_seq: 0,
            confirm_in_flight: false,
            status: None,
            dismissed_update_version: None,
            update_strip_expanded: initial_update_stage == ObservedUpdateStage::Failed,
            update_uac_cancelled_notice: false,
            last_update_stage: initial_update_stage,
            update_notice_task: None,
            just_updated_ack_task: None,
            home_enabled: false,
            space_is_enter: false,
            esc_hide_priority: false,
            drag_enabled: false,
            pending_drag_origin: None,
            x11_drag: None,
            bounds_save_task: None,
            os_drag_task: None,
            dragging: false,
            move_up_key: String::new(),
            move_down_key: String::new(),
            metrics,
            last_outer_size: None,
            palette,
            is_dark,
            supports_alpha_compositing,
            bg_image: None,
            bg_image_source: String::new(),
            bg_image_seq: 0,
            scroll: UniformListScrollHandle::new(),
            active: false,
            query_task: None,
            icon_task: None,
            deferred_icons: HashMap::new(),
            queued_lazy_icons: Vec::new(),
            lazy_icons_in_flight: HashSet::new(),
            lazy_icon_flush_scheduled: false,
            lazy_icon_task: None,
            confirm_task: None,
            wake_task: None,
            _subscriptions: vec![input_subscription, focus_lost, activation, bounds_observer],
            _task: task,
        };
        view.reload_settings();
        view.sync_bg_image(window, cx);
        view.focus_input(window, cx);
        view.resize(window);
        cx.defer_in(window, |this, window, cx| {
            this.submit_query(String::new(), false, false, window, cx);
        });
        view
    }

    /// 读取窗口行为与快捷键设置（上下选择键从 `hotkey-config` 读取）。
    fn reload_settings(&mut self) {
        let config = self.state.get_config_manager();
        let behavior = load_window_behavior_settings(&config);
        self.home_enabled = behavior.is_show_home_on_empty_query;
        self.space_is_enter = behavior.space_is_enter;
        self.esc_hide_priority = behavior.is_esc_hide_window_priority;
        self.drag_enabled = behavior.is_enable_drag_window;
        if !self.drag_enabled {
            self.cancel_drag_state();
        }
        let hotkey_settings = load_hotkey_settings(&config);
        self.move_up_key = hotkey_settings.move_up_key;
        self.move_down_key = hotkey_settings.move_down_key;
    }

    /// 统一隐藏搜索主窗口（先同步将宿主可见标志置为 `false` 并按需采集坐标落盘），
    /// 再立即调用 `window.blur(cx)` 解除输入焦点以停止光标闪烁定时器。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn hide_and_blur(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        hide_then_blur(
            || self.hide_main_window_and_persist_position(),
            || window.blur(cx),
        );
    }

    /// 窗口失焦：隐藏并复位会话。
    pub(super) fn on_deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        match evaluate_deactivate_on_drag(
            self.x11_drag.is_some(),
            self.dragging,
            platform::os_drag_active(window),
            self.host.should_ignore_deactivate(),
        ) {
            DeactivateDragAction::Ignore => {
                tracing::debug!("忽略拖窗或短暂显示保护期内的失焦事件");
                return;
            }
            DeactivateDragAction::Hide { disarm_drag_guard } => {
                if disarm_drag_guard {
                    self.host.disarm_deactivate_guard();
                }
            }
        }
        self.active = false;
        self.cancel_drag_state();
        if self.update_strip_expanded {
            self.update_strip_expanded = false;
            self.resize(window);
            cx.notify();
        }
        let already_clean = is_search_state_clean(
            self.mode,
            &self.query,
            self.results.is_empty(),
            self.list_plugin_id.is_some()
                || self.panel_input_match.is_some()
                || self.panel.is_some()
                || self.params.is_some()
                || self.inline.is_some(),
            self.status.is_some(),
        );
        self.hide_and_blur(window, cx);
        kernel::reset_search_session_on_focus_lost(&self.state);
        if already_clean {
            return;
        }
        self.reset_local(window, cx);
    }

    /// 窗口重新激活：恢复输入焦点并按配置加载常驻结果框。
    fn on_activated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.x11_drag.is_none()
            && self.dragging
            && platform::os_drag_active(window) != Some(true)
        {
            self.dragging = false;
            self.os_drag_task = None;
            self.host.disarm_deactivate_guard();
        }
        let was_active = self.active;
        self.active = true;
        self.arm_just_updated_timer_if_visible(window, cx);
        self.ensure_valid_focus(window, cx);
        cx.defer_in(window, |this, window, cx| {
            if window.is_window_active() {
                this.ensure_valid_focus(window, cx);
            }
        });
        if !was_active
            && should_submit_empty_query_on_wake(
                self.mode,
                &self.query,
                self.home_enabled,
                self.panel_input_match.as_ref(),
            )
        {
            self.submit_query(String::new(), false, false, window, cx);
        }
    }

    /// 释放当前搜索窗持有的第三方插件面板脚本视图、面板桥接状态及 `Surface::Panel` 运行时。
    /// 不影响设置窗中同插件的 `Surface::Settings` 视图与运行时。
    pub(super) fn release_panel_script_view(&mut self) {
        let prev_plugin = self
            .plugin_view
            .take()
            .map(|view| view.plugin_id)
            .or_else(|| {
                self.panel
                    .as_ref()
                    .filter(|panel| panel.panel_type.starts_with("third-party:"))
                    .and_then(|panel| panel.plugin_id.clone())
            });
        self.plugin_view_error = None;
        if let Some(plugin_ui) = &self.plugin_ui
            && let Ok(mut ui) = plugin_ui.try_borrow_mut()
        {
            if let Some(prev_id) = prev_plugin.or_else(|| ui.bridge().session_plugin()) {
                ui.unload_surface(&prev_id, Surface::Panel);
            }
            ui.bridge().set_session(None, None);
        }
    }

    /// 按当前插件面板同步脚本视图与脚本可见会话。
    /// 参数：window/cx - GPUI 上下文。
    /// 返回：无；非第三方面板清空脚本视图。
    pub(super) fn sync_plugin_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(plugin_ui) = self.plugin_ui.clone() else {
            return;
        };
        let Some(panel) = self.panel.as_ref() else {
            self.release_panel_script_view();
            return;
        };
        let Some(plugin_id) = panel.plugin_id.clone() else {
            self.release_panel_script_view();
            return;
        };
        if !panel.panel_type.starts_with("third-party:") {
            self.release_panel_script_view();
            return;
        }
        let mode = match self.mode {
            Mode::PluginImmersive => "plugin_immersive",
            _ => "plugin_panel",
        };
        let loading = self.panel_loading();
        let actions: Vec<serde_json::Value> = panel
            .actions
            .iter()
            .map(|action| {
                serde_json::json!({
                    "id": action.id,
                    "label": action.label,
                    "isDefault": action.is_default,
                    "shortcutKey": action.shortcut_key,
                })
            })
            .collect();
        let panel_json = serde_json::json!({
            "panelType": panel.panel_type,
            "data": panel.data,
            "actions": actions,
        });
        plugin_ui.borrow().bridge().set_session(
            Some(&plugin_id),
            Some(session_snapshot(
                &plugin_id,
                mode,
                &self.query,
                &panel_json,
                loading,
            )),
        );
        if self
            .plugin_view
            .as_ref()
            .is_some_and(|view| view.plugin_id == plugin_id)
        {
            if let Some(view) = &self.plugin_view {
                view.refresh(cx);
            }
            return;
        }
        // 切换到另一个第三方插件前先卸载旧插件的 Panel 运行时，不干扰设置窗中的同插件视图。
        if let Some(prev_view) = self.plugin_view.take() {
            plugin_ui
                .borrow_mut()
                .unload_surface(&prev_view.plugin_id, Surface::Panel);
        }
        let loaded = plugin_ui
            .borrow_mut()
            .load_view(&plugin_id, Surface::Panel, window, cx);
        match loaded {
            Ok(view) => {
                self.plugin_view = Some(PluginView { plugin_id, view });
                self.plugin_view_error = None;
                cx.notify();
            }
            Err(error) => {
                self.plugin_view = None;
                self.plugin_view_error = Some(error);
                cx.notify();
            }
        }
    }

    /// 批量回填指定查询序号对应的已解码位图图标，注册到 `BoundedImageRegistry` 并每批仅触发一次重绘；
    /// 丢弃过期查询并保护语义矢量图标不被覆写。
    /// 参数：`seq` - 发起补图时的查询序号；`batch` - `(视图项 ID, 已解码位图)` 批次；`cx` - 视图上下文。
    /// 返回：无。
    pub(super) fn apply_query_icon_batch(
        &mut self,
        seq: u64,
        batch: Vec<(u64, Arc<Image>)>,
        cx: &mut Context<Self>,
    ) {
        if seq != self.query_seq || batch.is_empty() {
            return;
        }
        let mut changed = false;
        for (id, image) in batch {
            self.lazy_icons_in_flight.remove(&id);
            if let Some(item) = self.results.iter_mut().find(|item| item.id == id)
                && !item
                    .icon
                    .as_ref()
                    .is_some_and(SearchItemIcon::is_theme_adaptive)
            {
                BoundedImageRegistry::register_icon(Arc::clone(&image), cx);
                item.icon = Some(SearchItemIcon::Raster(image));
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    /// 将解码后的位图图标写入指定列表项并注册到 `BoundedImageRegistry`；命中主题自适应语义矢量图标时保持原样避免覆写。
    /// 参数：`id` - 列表项 ID；`icon` - 图标 data URL；`cx` - 视图上下文。
    fn apply_raster_icon_to_item(&mut self, id: u64, icon: &str, cx: &mut Context<Self>) {
        self.deferred_icons.remove(&id);
        self.lazy_icons_in_flight.remove(&id);
        if let Some(item) = self.results.iter_mut().find(|item| item.id == id)
            && !item
                .icon
                .as_ref()
                .is_some_and(SearchItemIcon::is_theme_adaptive)
        {
            let decoded = decode_icon(icon);
            if let Some(ref image) = decoded {
                BoundedImageRegistry::register_icon(Arc::clone(image), cx);
            }
            item.icon = decoded.map(SearchItemIcon::Raster);
            cx.notify();
        }
    }

    /// 处理宿主事件。
    pub(super) fn on_host_event(
        &mut self,
        event: HostEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            HostEvent::IconUpdated {
                candidate_generation,
                id,
                icon,
            } => {
                if candidate_generation != self.candidate_generation
                    || self.list_plugin_id.is_some()
                {
                    return;
                }
                self.apply_raster_icon_to_item(id, &icon, cx);
            }
            HostEvent::CandidatesReady => {
                if self.mode == Mode::Search {
                    self.submit_query(self.query.clone(), false, false, window, cx);
                }
            }
            HostEvent::PrepareMainWindowShow { expected_gen } => {
                if !self.host.is_main_visibility_gen(expected_gen) {
                    return;
                }
                if self.x11_drag.is_none() {
                    self.dragging = false;
                    self.os_drag_task = None;
                }
                self.ensure_valid_focus(window, cx);
                self.host.complete_show_main_window(expected_gen);
            }
            HostEvent::MainWindowShown => {
                if self.x11_drag.is_none() {
                    self.dragging = false;
                    self.os_drag_task = None;
                }
                self.supports_alpha_compositing =
                    platform::supports_transparent_compositing(window);
                self.active = window.is_window_active();
                self.arm_just_updated_timer_if_visible(window, cx);
                self.ensure_valid_focus(window, cx);
                cx.defer_in(window, |this, window, cx| {
                    this.ensure_valid_focus(window, cx);
                });
                if should_submit_empty_query_on_wake(
                    self.mode,
                    &self.query,
                    self.home_enabled,
                    self.panel_input_match.as_ref(),
                ) {
                    self.submit_query(String::new(), false, false, window, cx);
                }
            }
            HostEvent::ApplyMainWindowVisibility(show) => {
                // 与 X11 前景队列同样按最新 visible 标志丢弃过时请求。
                if show != self.host.is_main_window_visible() {
                    return;
                }
                if show {
                    if self.x11_drag.is_none() {
                        self.dragging = false;
                        self.os_drag_task = None;
                    }
                    self.supports_alpha_compositing =
                        platform::supports_transparent_compositing(window);
                    window.activate_window();
                    self.active = true;
                    self.arm_just_updated_timer_if_visible(window, cx);
                    self.ensure_valid_focus(window, cx);
                    cx.defer_in(window, |this, window, cx| {
                        this.ensure_valid_focus(window, cx);
                    });
                    if should_submit_empty_query_on_wake(
                        self.mode,
                        &self.query,
                        self.home_enabled,
                        self.panel_input_match.as_ref(),
                    ) {
                        self.submit_query(String::new(), false, false, window, cx);
                    }
                } else {
                    // Wayland：xdg_toplevel.set_minimized 无法恢复，销毁后由 OpenMainWindow 重建。
                    tracing::info!("ApplyMainWindowVisibility(false): remove_window");
                    self.bg_image = None;
                    BoundedImageRegistry::release_slot("search:bg", cx);
                    self.release_panel_script_view();
                    self.host.mark_main_window_closed();
                    window.remove_window();
                }
            }
            HostEvent::ApplySettingsWindowVisibility(_) => {}
            HostEvent::ConfigChanged {
                component_id,
                component_type,
            } => {
                if component_id == WINDOW_BEHAVIOR_CONFIG_ID {
                    self.reload_settings();
                    cx.notify();
                }
                if component_id == HOTKEY_CONFIG_ID {
                    self.reload_settings();
                    if should_refresh_on_hotkey_change(
                        self.mode,
                        !self.results.is_empty(),
                        self.list_refresh_on_hotkey_change,
                    ) {
                        self.submit_query(self.query.clone(), false, false, window, cx);
                    }
                }
                if component_id == APPEARANCE_CONFIG_ID {
                    self.sync_appearance(window, cx);
                }
                if component_id == GENERAL_CONFIG_ID {
                    let config = self.state.get_config_manager();
                    let appearance = theme::load_appearance_settings(&config);
                    let placeholder = search_placeholder(&self.state, &appearance);
                    self.input.update(cx, |state, cx| {
                        state.set_placeholder(placeholder, window, cx)
                    });
                    cx.notify();
                }
                if component_type == "ExclusionRule" && self.mode == Mode::Search {
                    self.submit_query(self.query.clone(), false, false, window, cx);
                }
            }
            HostEvent::SessionState(event) => {
                self.apply_session_state_event(event, window, cx);
            }
            HostEvent::PluginInstalled {
                plugin_id,
                name,
                version,
            } => {
                tracing::debug!("插件已安装: {plugin_id} {name} {version}");
                let matches_current = self
                    .plugin_view
                    .as_ref()
                    .is_some_and(|view| view.plugin_id == plugin_id)
                    || self
                        .panel
                        .as_ref()
                        .and_then(|panel| panel.plugin_id.as_deref())
                        == Some(plugin_id.as_str());
                if matches_current {
                    self.plugin_view = None;
                    self.plugin_view_error = None;
                    if let Some(plugin_ui) = &self.plugin_ui {
                        plugin_ui
                            .borrow_mut()
                            .unload_surface(&plugin_id, Surface::Panel);
                    }
                    self.sync_plugin_view(window, cx);
                }
            }
            HostEvent::PluginUninstalled { plugin_id } => {
                tracing::debug!("插件已卸载: {plugin_id}");
                let matches_current = self
                    .plugin_view
                    .as_ref()
                    .is_some_and(|view| view.plugin_id == plugin_id)
                    || self
                        .panel
                        .as_ref()
                        .and_then(|panel| panel.plugin_id.as_deref())
                        == Some(plugin_id.as_str());
                if matches_current {
                    self.plugin_view = None;
                    self.plugin_view_error = Some(tr(&self.state, "search.pluginUninstalled"));
                    self.ensure_valid_focus(window, cx);
                    cx.notify();
                }
                if let Some(plugin_ui) = &self.plugin_ui {
                    plugin_ui.borrow_mut().unload_plugin(&plugin_id);
                }
            }
            HostEvent::PluginStateChanged {
                plugin_id,
                state,
                enabled,
            } => {
                if state != PluginRuntimeState::Running || !enabled {
                    let matches_current = self
                        .plugin_view
                        .as_ref()
                        .is_some_and(|view| view.plugin_id == plugin_id)
                        || self
                            .panel
                            .as_ref()
                            .and_then(|panel| panel.plugin_id.as_deref())
                            == Some(plugin_id.as_str());
                    if matches_current {
                        self.plugin_view = None;
                        self.plugin_view_error = Some(tr(&self.state, "search.pluginUnavailable"));
                        self.ensure_valid_focus(window, cx);
                        cx.notify();
                    }
                    if let Some(plugin_ui) = &self.plugin_ui {
                        plugin_ui.borrow_mut().unload_plugin(&plugin_id);
                    }
                }
            }
            HostEvent::PluginToast {
                surface: Surface::Panel,
                plugin_id,
                message,
            } => {
                if self
                    .panel
                    .as_ref()
                    .and_then(|panel| panel.plugin_id.as_deref())
                    == Some(plugin_id.as_str())
                {
                    window.push_notification(Notification::info(message), cx);
                }
            }
            HostEvent::PluginToast { .. } => {}
            HostEvent::UpdateStateChanged => {
                self.sync_update_state_transition(window, cx);
            }
            HostEvent::InspectorStateUpdated | HostEvent::NavigateSettingsAbout => {}
            HostEvent::SystemThemeChanged => {
                self.sync_appearance(window, cx);
            }
        }
    }

    /// 宿主广播通道发生 `Lagged` 丢包后执行全量重同步：
    /// 重载窗口与快捷键设置、重同步外观主题、按权威会话快照同步面板态（若会话已结束则复位本地插件面板），
    /// 并在仍处于可刷新搜索态时重提当前查询以恢复可能丢失的 `CandidatesReady` 或数据源刷新。
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    fn resync_after_lag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_settings();
        self.sync_appearance(window, cx);
        let snapshot = self
            .state
            .get_session_dispatcher()
            .snapshot_current_session_event();
        self.apply_session_state_event(snapshot, window, cx);
        if self.host.is_main_window_visible() && window.is_window_active() {
            self.active = true;
            self.ensure_valid_focus(window, cx);
        } else if self.host.is_main_window_visible_flag() && !self.host.is_wayland_main() {
            // 若广播积压丢失了 `PrepareMainWindowShow`，补执行预聚焦与系统显示以免窗口滞留隐藏态。
            let expected_gen = self.host.current_main_visibility_gen();
            self.ensure_valid_focus(window, cx);
            self.host.complete_show_main_window(expected_gen);
        }
        self.sync_update_state_transition(window, cx);
        if should_resubmit_query_after_lag(
            self.mode,
            self.panel_query_dirty,
            self.panel_interaction.as_ref(),
        ) {
            self.panel_debounce_task = None;
            self.panel_query_dirty = false;
            self.submit_query(self.query.clone(), false, false, window, cx);
        }
    }

    /// 同步全局主题、搜索窗独立配色、尺寸、占位符与背景图片缓存。
    fn sync_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.supports_alpha_compositing = platform::supports_transparent_compositing(window);
        self.is_dark = theme::apply_global_theme(&self.state, &self.host, cx);
        let config = self.state.get_config_manager();
        let appearance = theme::load_appearance_settings(&config);
        self.metrics = Metrics::from_settings(&appearance);
        self.palette = SearchPalette::from_settings(&appearance, self.is_dark);
        let placeholder = search_placeholder(&self.state, &appearance);
        self.input.update(cx, |state, cx| {
            state.set_placeholder(placeholder, window, cx)
        });
        self.sync_bg_image(window, cx);
        self.resize(window);
        cx.notify();
    }

    /// 按当前明暗模式同步加载搜索窗背景图；为空时清空，路径未变时跳过重复解码。
    fn sync_bg_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.metrics.active_bg_image(self.is_dark).to_string();
        if source == self.bg_image_source {
            return;
        }
        self.bg_image_source = source.clone();
        self.bg_image_seq = self.bg_image_seq.wrapping_add(1);
        let seq = self.bg_image_seq;
        if source.is_empty() {
            self.bg_image = None;
            BoundedImageRegistry::release_slot("search:bg", cx);
            return;
        }
        if source.starts_with("http://") || source.starts_with("https://") {
            self.bg_image = None;
            BoundedImageRegistry::release_slot("search:bg", cx);
            return;
        }
        let (sender, receiver) = oneshot::channel();
        if source.starts_with("data:") {
            runtime::spawn_blocking(move || {
                let _ = sender.send(decode_icon(&source));
            });
        } else {
            let handle = self.state.get_core_handle();
            runtime::spawn(async move {
                let image = handle
                    .resource_get(&source)
                    .await
                    .ok()
                    .and_then(decode_image_bytes);
                let _ = sender.send(image);
            });
        }
        cx.spawn_in(window, async move |this, cx| {
            let image = receiver.await.ok().flatten();
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.bg_image_seq != seq {
                    return;
                }
                if let Some(ref img) = image {
                    BoundedImageRegistry::retain_slot("search:bg", Arc::clone(img), cx);
                } else {
                    BoundedImageRegistry::release_slot("search:bg", cx);
                }
                this.bg_image = image;
                cx.notify();
            });
        })
        .detach();
    }

    /// 同步清理已过期的会话忽略版本号（当后端清空可用更新、进入下载/安装态或出现更高版本时失效）。
    ///
    /// 参数：无。
    /// 返回：无。
    pub(super) fn reconcile_dismissed_update_version(&mut self) {
        let Some(dismissed) = self.dismissed_update_version.as_deref() else {
            return;
        };
        let snapshot = self.state.updater().snapshot();
        let still_same_release = match &snapshot {
            UpdateState::Available(release)
            | UpdateState::Failed {
                release: Some(release),
                ..
            } => release.version == dismissed,
            _ => false,
        };
        if !still_same_release {
            self.dismissed_update_version = None;
        }
    }

    /// 同步后端 `UpdateState` 边沿转换：清理过期忽略版本、处理失败自动展开与 UAC 取消回退提示，并重算窗口高度。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn sync_update_state_transition(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reconcile_dismissed_update_version();
        let snapshot = self.state.updater().snapshot();
        let prev_stage = self.last_update_stage;
        let next_stage = classify_update_stage(&snapshot);
        self.last_update_stage = next_stage;

        if prev_stage == ObservedUpdateStage::Installing
            && next_stage == ObservedUpdateStage::Available
        {
            self.update_uac_cancelled_notice = true;
            self.update_notice_task = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(2500))
                    .await;
                let _ = this.update_in(cx, |this, _window, cx| {
                    this.update_uac_cancelled_notice = false;
                    this.update_notice_task = None;
                    cx.notify();
                });
            }));
        } else if next_stage != ObservedUpdateStage::Available {
            self.update_uac_cancelled_notice = false;
            self.update_notice_task = None;
        }

        if next_stage == ObservedUpdateStage::Failed && prev_stage != ObservedUpdateStage::Failed {
            self.update_strip_expanded = true;
        } else if !matches!(
            next_stage,
            ObservedUpdateStage::Failed | ObservedUpdateStage::Available
        ) || matches!(
            self.current_update_badge(),
            Some(SearchUpdateBadge::Available {
                can_auto_install: true,
                ..
            })
        ) {
            self.update_strip_expanded = false;
        }

        if next_stage != ObservedUpdateStage::JustUpdated {
            self.just_updated_ack_task = None;
        } else {
            self.arm_just_updated_timer_if_visible(window, cx);
        }

        self.resize(window);
        cx.notify();
    }

    /// 仅在搜索窗已实际可见激活且处于 `JustUpdated` 态时启动一次 10 秒自动收敛倒计时。
    ///
    /// 静默重启后窗口尚处隐藏态时不会提前倒计时，确保用户首次唤起搜索窗一定能看到更新成功反馈。
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn arm_just_updated_timer_if_visible(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.active || self.just_updated_ack_task.is_some() {
            return;
        }
        if !matches!(
            self.state.updater().snapshot(),
            UpdateState::JustUpdated { .. }
        ) {
            return;
        }
        self.just_updated_ack_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(10))
                .await;
            let _ = this.update_in(cx, |this, _window, cx| {
                this.just_updated_ack_task = None;
                this.state.updater().acknowledge_just_updated(&this.state);
                cx.notify();
            });
        }));
    }

    /// 当前搜索栏下方紧凑内联更新条是否实际处于可见渲染态（驱动高度计算与 `Escape` 优先收起）。
    pub(super) fn is_inline_update_strip_visible(&self) -> bool {
        let badge = self.current_update_badge();
        should_show_inline_update_strip(
            self.update_strip_expanded,
            badge.as_ref(),
            self.mode,
            self.exclude.is_some(),
            self.query.is_empty(),
        )
    }

    /// 返回当前选中的可执行候选项；无选中项、下标越界或对应条目无动作时返回 `None`。
    ///
    /// 参数：无。
    /// 返回：当前可执行选中项引用，或 `None`。
    pub(super) fn selected_item(&self) -> Option<&SearchItem> {
        self.selected
            .and_then(|index| self.results.get(index))
            .filter(|item| item.is_actionable())
    }

    /// 当前是否处于无内容折叠态（空查询、未开主页且无结果/排除面板）。
    pub(super) fn is_collapsed(&self) -> bool {
        self.mode == Mode::Search
            && self.exclude.is_none()
            && self.results.is_empty()
            && self.query.is_empty()
            && !self.home_enabled
    }

    /// 当前是否应渲染底栏（与 G2 底部色带共享唯一判定）。
    pub(super) fn should_show_footer(&self) -> bool {
        self.mode == Mode::Search
            && self.exclude.is_none()
            && self.metrics.footer_height > 0.0
            && !(self.query.is_empty() && !self.home_enabled && self.results.is_empty())
    }

    /// 重置候选列表虚拟滚动状态，同步清零滚动偏移与可能越界滞留的待滚动子项请求。
    pub(super) fn reset_results_scroll(&mut self) {
        self.scroll = UniformListScrollHandle::new();
    }

    /// 按内容计算窗口高度并下发尺寸（与上次外框尺寸及缩放因子完全一致时跳过系统调用）。
    /// Linux Client CSD 阴影边需外扩，否则矮窗内容区会被压扁。
    pub(super) fn resize(&mut self, window: &mut Window) {
        let param_fields = self
            .params
            .as_ref()
            .map(|params| params.fields.len())
            .unwrap_or(0);
        let height = compute_window_height(
            self.mode,
            &self.metrics,
            self.results.len(),
            self.query.is_empty(),
            self.home_enabled,
            self.exclude.is_some(),
            param_fields,
            self.is_inline_update_strip_visible(),
        );
        let (outer_w, outer_h) = platform::csd_outer_size(window, self.metrics.width, height);
        let next = (outer_w, outer_h, window.scale_factor());
        if !should_resize_window(self.last_outer_size, next) {
            return;
        }
        self.last_outer_size = Some(next);
        window.resize(size(px(outer_w), px(outer_h)));
    }

    /// 返回最近一次通过 `window.resize` 下发的外框高度（用于无头窗口测试校验尺寸变更）。
    #[cfg(test)]
    pub(super) fn last_requested_height(&self) -> Option<f32> {
        self.last_outer_size.map(|(_, h, _)| h)
    }
}

/// 判断搜索窗是否需要向窗口系统下发新的 `window.resize` 调用。
///
/// 参数：`last` - 上一次已下发的 `(outer_w, outer_h, scale_factor)` 缓存；
/// `next` - 本次计算得到的 `(outer_w, outer_h, scale_factor)`。
/// 返回：首次下发、外框宽高变更或缩放因子变更时返回 `true`，完全一致时返回 `false`。
pub(super) fn should_resize_window(last: Option<(f32, f32, f32)>, next: (f32, f32, f32)) -> bool {
    last != Some(next)
}

impl Drop for SearchView {
    fn drop(&mut self) {
        self.host.set_main_view_ready(false);
        self.release_panel_script_view();
    }
}

/// 从 `ConfigManager` 反序列化 `window-behavior-config`（缺失或损坏时回退默认配置）。
/// 参数：config - 配置管理器。
/// 返回：当前生效的 `WindowBehaviorSettings`。
fn load_window_behavior_settings(config: &ConfigManager) -> WindowBehaviorSettings {
    config
        .get_settings(WINDOW_BEHAVIOR_CONFIG_ID)
        .and_then(
            |value| match serde_json::from_value::<WindowBehaviorSettings>(value) {
                Ok(settings) => Some(settings),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "反序列化 window-behavior-config 失败，回退默认值"
                    );
                    None
                }
            },
        )
        .unwrap_or_default()
}

/// 按当前界面语言取文案。
pub(super) fn tr(state: &AppState, key: &str) -> String {
    let i18n = state.get_i18n_manager();
    i18n.t(&i18n.current_language(), key)
}

/// 读取搜索栏占位符文案，为空时回退至默认多语言提示。
/// 参数：`state` - 内核状态；`appearance` - 强类型外观配置。
/// 返回：非空搜索栏占位文本。
fn search_placeholder(state: &AppState, appearance: &AppearanceSettings) -> String {
    if appearance.search_bar_placeholder.is_empty() {
        tr(state, "search.placeholder")
    } else {
        appearance.search_bar_placeholder.clone()
    }
}

/// 从 `ConfigManager` 反序列化 `hotkey-config`（缺失或损坏时回退默认配置）。
/// 参数：config - 配置管理器。
/// 返回：当前生效的 `HotkeySettings`。
fn load_hotkey_settings(config: &ConfigManager) -> HotkeySettings {
    config
        .get_settings(HOTKEY_CONFIG_ID)
        .and_then(
            |value| match serde_json::from_value::<HotkeySettings>(value) {
                Ok(settings) => Some(settings),
                Err(err) => {
                    tracing::warn!(error = %err, "反序列化 hotkey-config 失败，回退默认值");
                    None
                }
            },
        )
        .unwrap_or_default()
}

/// 判断热键配置变更后是否应立即重新提交当前查询以刷新动作快捷键与底栏展示。
/// 参数：mode - 当前搜索视图模式；has_results - 当前是否存在列表项；refresh_on_hotkey_change - 后端策略声明的空列表刷新标志。
/// 返回：处于 `Mode::Search` 且有列表项或归属插件策略要求热键变更刷新时返回 true。
fn should_refresh_on_hotkey_change(
    mode: Mode,
    has_results: bool,
    refresh_on_hotkey_change: bool,
) -> bool {
    mode == Mode::Search && (has_results || refresh_on_hotkey_change)
}

/// 判断宿主事件 `Lagged` 重同步在应用会话快照后是否应重提当前查询。
/// 参数：`mode` - 同步后的搜索视图模式；`panel_query_dirty` - 是否存在未提交输入；`interaction` - 当前面板交互契约。
/// 返回：处于 `Mode::Search` 且不处于 `OnEnter` 脏输入等待确认状态时返回 `true`。
fn should_resubmit_query_after_lag(
    mode: Mode,
    panel_query_dirty: bool,
    interaction: Option<&PanelInteraction>,
) -> bool {
    if mode != Mode::Search {
        return false;
    }
    !(panel_query_dirty
        && interaction.is_some_and(|policy| policy.query_trigger == PanelQueryTrigger::OnEnter))
}

/// 先执行隐藏回调使宿主 `visible` 立即置为 `false`，再执行失焦回调以停止光标闪烁，
/// 避免 `cx.on_focus_lost` 触发 `restore_lost_focus` 时误判窗口仍可见而重新聚焦输入框。
///
/// 参数：`hide` - 同步将宿主标记为隐藏并按需采集坐标落盘的回调；`blur` - 解除窗口焦点的回调。
/// 返回：无。
fn hide_then_blur(hide: impl FnOnce(), blur: impl FnOnce()) {
    hide();
    blur();
}

/// 判断失焦隐藏时搜索视图本地状态是否已完全干净（无需再执行 `reset_local`）。
///
/// 除模式、查询文本、结果列表及插件/参数子态外，亦要求无残留状态提示（`has_status == false`），
/// 避免空搜索框上展示的错误提示在失焦后保留至下次唤起。
/// 参数：`mode` - 当前搜索视图模式；`query` - 当前输入文本；`results_empty` - 结果列表是否为空；
///       `has_sub_state` - 是否存在插件面板/行内插件/锁入/参数子态；`has_status` - 是否存在状态提示文本。
/// 返回：本地状态完全干净时返回 `true`。
fn is_search_state_clean(
    mode: Mode,
    query: &str,
    results_empty: bool,
    has_sub_state: bool,
    has_status: bool,
) -> bool {
    mode == Mode::Search && query.is_empty() && results_empty && !has_sub_state && !has_status
}

/// 判断窗口唤起/激活且处于空搜索框时，是否需要向后端发起空查询。
///
/// 仅在启用常驻主页或处于锁入插件会话时发起空查询；否则跳过冗余空查询，
/// 避免后台异步回推 `SessionState(HostView::None)` 与用户首次键入产生竞态。
/// 参数：`mode` - 当前搜索视图模式；`query` - 当前输入文本；`home_enabled` - 是否启用空查询主页；
/// `panel_input_match` - 当前输入匹配状态。
/// 返回：需要发起空查询返回 `true`，否则返回 `false`。
fn should_submit_empty_query_on_wake(
    mode: Mode,
    query: &str,
    home_enabled: bool,
    panel_input_match: Option<&PanelInputMatch>,
) -> bool {
    mode == Mode::Search
        && query.is_empty()
        && (home_enabled || matches!(panel_input_match, Some(PanelInputMatch::Locked { .. })))
}

#[cfg(test)]
mod tests {
    use gpui_kit::Focusable;
    use hare_core::core::config::setting_builders::SchemaBuilder;
    use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};

    use super::*;

    #[test]
    fn load_hotkey_settings_and_refresh_guard_behave_as_expected() {
        /// 测试用快捷键配置桩（仅限本测试函数内使用，向 `ConfigManager` 提供 `hotkey-config` 载荷）。
        struct HotkeyStub {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 受测试注入的配置 JSON。
            settings: serde_json::Value,
        }

        impl Configurable for HotkeyStub {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![
                    SchemaBuilder::hotkey("move_up_key", "上移", "").build(),
                    SchemaBuilder::hotkey("move_down_key", "下移", "").build(),
                ]
            }

            fn get_settings(&self) -> serde_json::Value {
                self.settings.clone()
            }
        }

        let dir = std::env::temp_dir().join("hare-search-hotkey-settings-test");
        let cm = ConfigManager::new(dir.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(cm.register(Arc::new(HotkeyStub {
            core: ComponentCore::new(
                HOTKEY_CONFIG_ID.to_string(),
                "快捷键".to_string(),
                String::new(),
                ComponentType::Core,
                0,
            ),
            settings: serde_json::json!({
                "move_up_key": "Ctrl+P",
                "move_down_key": ""
            }),
        })))
        .unwrap();

        let loaded = load_hotkey_settings(&cm);
        assert_eq!(loaded.move_up_key, "Ctrl+P");
        assert_eq!(loaded.move_down_key, "");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(should_refresh_on_hotkey_change(Mode::Search, true, false));
        assert!(should_refresh_on_hotkey_change(Mode::Search, false, true));
        assert!(!should_refresh_on_hotkey_change(Mode::Search, false, false));
        assert!(!should_refresh_on_hotkey_change(
            Mode::PluginPanel,
            true,
            false
        ));
        assert!(!should_refresh_on_hotkey_change(
            Mode::PluginPanel,
            false,
            true
        ));
    }

    #[test]
    fn resync_after_lag_resubmits_search_unless_on_enter_dirty() {
        let on_enter = PanelInteraction {
            query_trigger: PanelQueryTrigger::OnEnter,
            query_debounce_ms: 0,
            bindings: Vec::new(),
        };
        let on_input = PanelInteraction {
            query_trigger: PanelQueryTrigger::OnInput,
            query_debounce_ms: 150,
            bindings: Vec::new(),
        };

        assert!(should_resubmit_query_after_lag(Mode::Search, false, None));
        assert!(should_resubmit_query_after_lag(
            Mode::Search,
            true,
            Some(&on_input)
        ));
        assert!(should_resubmit_query_after_lag(
            Mode::Search,
            false,
            Some(&on_enter)
        ));
        assert!(!should_resubmit_query_after_lag(
            Mode::Search,
            true,
            Some(&on_enter)
        ));
        assert!(!should_resubmit_query_after_lag(
            Mode::PluginPanel,
            false,
            None
        ));
        assert!(!should_resubmit_query_after_lag(
            Mode::PluginImmersive,
            false,
            None
        ));
        assert!(!should_resubmit_query_after_lag(
            Mode::InlineParam,
            false,
            None
        ));
        assert!(!should_resubmit_query_after_lag(
            Mode::ParamPanel,
            false,
            None
        ));
    }

    #[test]
    fn empty_query_on_wake_only_runs_for_home_or_locked_session() {
        let locked = PanelInputMatch::Locked {
            plugin_name: "Test".to_string(),
        };
        assert!(!should_submit_empty_query_on_wake(
            Mode::Search,
            "",
            false,
            None
        ));
        assert!(should_submit_empty_query_on_wake(
            Mode::Search,
            "",
            true,
            None
        ));
        assert!(should_submit_empty_query_on_wake(
            Mode::Search,
            "",
            false,
            Some(&locked)
        ));
        assert!(!should_submit_empty_query_on_wake(
            Mode::Search,
            "abc",
            true,
            Some(&locked)
        ));
        assert!(!should_submit_empty_query_on_wake(
            Mode::PluginPanel,
            "",
            true,
            Some(&locked)
        ));
    }

    #[test]
    fn is_search_state_clean_treats_status_error_as_dirty() {
        assert!(is_search_state_clean(Mode::Search, "", true, false, false));
        assert!(!is_search_state_clean(Mode::Search, "", true, false, true));
        assert!(!is_search_state_clean(
            Mode::Search,
            "abc",
            true,
            false,
            false
        ));
        assert!(!is_search_state_clean(
            Mode::Search,
            "",
            false,
            false,
            false
        ));
        assert!(!is_search_state_clean(Mode::Search, "", true, true, false));
        assert!(!is_search_state_clean(
            Mode::PluginPanel,
            "",
            true,
            false,
            false
        ));
    }

    #[test]
    fn should_resize_window_skips_identical_size_and_scale_and_triggers_on_dpi_change() {
        assert!(should_resize_window(None, (680., 400., 1.5)));
        assert!(!should_resize_window(
            Some((680., 400., 1.5)),
            (680., 400., 1.5)
        ));
        assert!(should_resize_window(
            Some((680., 400., 1.5)),
            (680., 400., 2.0)
        ));
        assert!(should_resize_window(
            Some((680., 400., 1.5)),
            (680., 460., 1.5)
        ));
        assert!(should_resize_window(
            Some((680., 400., 1.5)),
            (720., 400., 1.5)
        ));
    }

    /// 验证失焦时即便本地搜索状态已干净，`on_deactivated` 仍会先将宿主标记为不可见再 `blur`
    /// 解除输入框焦点，从而阻止 `restore_lost_focus` 重新聚焦并重新挂起光标闪烁定时器。
    #[gpui_kit::test]
    async fn hide_and_blur_marks_invisible_before_blur_and_handles_clean_deactivate(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::GpuiHost;
        use crate::theme::apply_global_theme;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-search-view-blur-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let state = Arc::new(AppState::new());
        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService) as Arc<dyn StorageService>)
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build HostApi"),
        );
        let core_handle = Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        ));
        state.set_host_api(host_api);
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        state.set_i18n_manager(I18nManager::load(locales_dir));
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(Arc::new(ConfigManager::new(dir.clone())));

        cx.executor().allow_parking();
        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(GpuiHost::new(
            command_tx,
            cx.foreground_executor().to_send(),
        ));
        // 开启 wayland_main 且保持 main_alive = false，使 is_main_window_visible() 直接反映
        // host.visible 标志位而不探测无 HWND 的测试窗口，也不会广播 remove_window 销毁测试窗。
        host.attach(0, true);
        host.mark_main_window_closed();
        state.set_host(host.clone());

        let state_init = state.clone();
        let host_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            apply_global_theme(&state_init, &host_init, cx);
        });

        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(680.), px(420.)),
                    })),
                    ..Default::default()
                },
                cx,
                {
                    let state = state.clone();
                    let host = host.clone();
                    move |window, cx| cx.new(|cx| SearchView::new(state, host, None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open search window");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |search, cx| {
                // 0. 显式断言 hide 先于 blur 执行，且进入 blur 时宿主可见标志已为 false。
                let steps = std::cell::RefCell::new(Vec::new());
                let mut visible_during_blur = None;
                search.host.show_main_window();
                hide_then_blur(
                    || {
                        steps.borrow_mut().push("hide");
                        search.host.hide_main_window();
                    },
                    || {
                        steps.borrow_mut().push("blur");
                        visible_during_blur = Some(search.host.is_main_window_visible());
                    },
                );
                assert_eq!(*steps.borrow(), vec!["hide", "blur"]);
                assert_eq!(visible_during_blur, Some(false));

                // 构造“窗口可见、输入框聚焦、本地搜索态完全干净”的前置状态。
                search.host.show_main_window();
                search.host.disarm_deactivate_guard();
                search.active = true;
                search.focus_input(window, cx);
                assert!(search.host.is_main_window_visible());
                assert!(window.focused(cx).is_some());
                assert!(is_search_state_clean(
                    search.mode,
                    &search.query,
                    search.results.is_empty(),
                    search.list_plugin_id.is_some()
                        || search.panel_input_match.is_some()
                        || search.panel.is_some()
                        || search.params.is_some()
                        || search.inline.is_some(),
                    search.status.is_some(),
                ));

                // 1. already_clean == true 时，on_deactivated 仍须隐藏并立即 blur。
                search.on_deactivated(window, cx);
                assert!(
                    !search.host.is_main_window_visible(),
                    "on_deactivated 必须在返回前将宿主标记为不可见"
                );
                assert!(
                    window.focused(cx).is_none(),
                    "already_clean == true 时 on_deactivated 仍须调用 window.blur(cx) 解除焦点"
                );

                // 2. 失焦后若触发 restore_lost_focus，因 visible 已为 false 不得重新聚焦输入框。
                search.restore_lost_focus(window, cx);
                assert!(
                    window.focused(cx).is_none(),
                    "隐藏后 restore_lost_focus 不得重新聚焦输入框"
                );

                // 3. 收到过时代际的 PrepareMainWindowShow 时不得提前聚焦输入框。
                let stale_gen = search.host.current_main_visibility_gen().saturating_sub(1);
                search.on_host_event(
                    HostEvent::PrepareMainWindowShow {
                        expected_gen: stale_gen,
                    },
                    window,
                    cx,
                );
                assert!(
                    window.focused(cx).is_none(),
                    "过时代际的 PrepareMainWindowShow 不得恢复输入框焦点"
                );

                // 4. 收到当前代际的 PrepareMainWindowShow 时应在 ShowWindow 前立即恢复主输入框焦点。
                let current_gen = search.host.current_main_visibility_gen();
                let expected_input_focus = search.input.read(cx).focus_handle(cx);
                search.on_host_event(
                    HostEvent::PrepareMainWindowShow {
                        expected_gen: current_gen,
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    window.focused(cx),
                    Some(expected_input_focus),
                    "PrepareMainWindowShow 必须立即聚焦主输入框以便 ShowWindow 首帧装回 input_handler 与 IME"
                );
            });
        })
        .expect("update search window");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
