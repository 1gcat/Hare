//! 搜索窗键盘事件路由、动作快捷键匹配与热键唤醒调度。

use gpui_kit::{
    App, Context, Focusable as _, KeyDownEvent, Keystroke, Modifiers, ScrollStrategy, Window,
};
use hare_core::core::host::Host as _;
use hare_core::runtime;
use hare_core::updater::CheckTrigger;
use hare_plugin_api::host::OpenTarget;
use hare_plugin_api::{PanelInteraction, PanelKeyAction};

use crate::hotkey::{keystroke_to_canonical_hotkey, normalize_key};

use super::model::{Mode, PanelInputMatch, SearchItem, step_actionable_selection};
use super::session::{run_on_backend, should_flush_dirty_inline_list_on_enter};
use super::view::SearchView;

/// 键盘动作快捷键（`Ctrl+1..9` / `Ctrl+Enter` / `Shift+Enter` / `Alt+Enter` 等）触发决策（仅本模块与单元测试使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyboardActionOutcome {
    /// 已有确认任务在途，忽略重复按键。
    IgnoreInFlight,
    /// 行内列表插件存在未提交输入，先刷新脏查询而非对旧候选执行动作。
    FlushDirtyInlineList,
    /// 正常执行指定动作。
    ExecuteAction,
}

impl SearchView {
    /// 隐藏搜索主窗（按拖拽策略持久化坐标并立即 `blur`）并打开设置窗口。
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.update_strip_expanded {
            self.update_strip_expanded = false;
            self.resize(window);
        }
        self.hide_and_blur(window, cx);
        self.cancel_drag_state();
        self.host.show_settings_window();
    }

    /// 隐藏搜索主窗（按拖拽策略持久化坐标并立即 `blur`）并打开设置窗口直达「关于」页。
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn open_settings_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.update_strip_expanded {
            self.update_strip_expanded = false;
            self.resize(window);
        }
        self.hide_and_blur(window, cx);
        self.cancel_drag_state();
        self.host
            .show_settings_target(hare_core::core::host::SettingsNavigationTarget::About);
    }

    /// 在本次运行会话中忽略指定版本的搜索框更新提示，并保持输入框焦点不中断键入。
    /// 参数：`version` - 要忽略的规范化版本号（不含 `v` 前缀）；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn dismiss_update_prompt(
        &mut self,
        version: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismissed_update_version = Some(version);
        self.update_strip_expanded = false;
        self.update_uac_cancelled_notice = false;
        self.update_notice_task = None;
        self.resize(window);
        self.focus_input(window, cx);
        cx.notify();
    }

    /// 在搜索窗内就地发起 Windows 安装版的下载、校验与静默安装（不隐藏窗口、不跳转设置页）。
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn start_update_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.update_strip_expanded = false;
        self.update_uac_cancelled_notice = false;
        self.update_notice_task = None;
        self.state.updater().download_and_install(&self.state);
        self.resize(window);
        self.focus_input(window, cx);
        cx.notify();
    }

    /// 在搜索窗内就地取消正在进行的安装包下载，并保持输入框焦点。
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn cancel_update_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.updater().cancel_download();
        self.focus_input(window, cx);
        cx.notify();
    }

    /// 切换搜索栏下方紧凑内联更新条（失败详情或便携/Linux 引导）的展开与收起。
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn toggle_update_strip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.update_strip_expanded = !self.update_strip_expanded;
        self.resize(window);
        self.focus_input(window, cx);
        cx.notify();
    }

    /// 在搜索窗内重试失败的更新：持有安装包资产时直接就地重新下载安装，否则打开关于页并立即发起手动重查。
    /// 参数：`can_retry_install` - 当前是否支持直接就地下载安装；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn retry_failed_update(
        &mut self,
        can_retry_install: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if can_retry_install {
            self.start_update_install(window, cx);
        } else {
            self.open_settings_about(window, cx);
            self.state
                .updater()
                .check_for_updates(&self.state, CheckTrigger::Manual);
        }
    }

    /// 通过后端 `core_handle` 用系统浏览器打开更新发布页链接，并收起内联条。
    /// 参数：`url` - 经清单或待核验标记白名单校验后的发布页链接；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn open_update_release_url(
        &mut self,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_strip_expanded = false;
        self.resize(window);
        let handle = self.state.get_core_handle();
        runtime::spawn(async move {
            if let Err(error) = handle.shell_open(OpenTarget::Url(url)).await {
                tracing::warn!("打开更新下载页失败: {error}");
            }
        });
        self.focus_input(window, cx);
        cx.notify();
    }

    /// 确认并收起「已更新至 vX.Y.Z」成功胶囊；可选同时前往设置「关于」页查看详情。
    /// 参数：`open_about` - 是否同时打开设置「关于」页；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn acknowledge_just_updated(
        &mut self,
        open_about: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.just_updated_ack_task = None;
        self.state.updater().acknowledge_just_updated(&self.state);
        if open_about {
            self.open_settings_about(window, cx);
        } else {
            self.focus_input(window, cx);
            cx.notify();
        }
    }

    /// 键盘入口：搜索/参数/面板/排除面板共用。
    /// 参数：event - 键盘按下事件；window/cx - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn handle_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.to_lowercase();
        let mods = event.keystroke.modifiers;

        if is_open_settings_shortcut(&event.keystroke) {
            self.open_settings(window, cx);
            cx.stop_propagation();
            return;
        }

        if self.exclude.is_some() {
            match key.as_str() {
                "up" | "down" => {
                    self.move_exclude_kind(if key == "up" { -1 } else { 1 }, window, cx);
                    cx.stop_propagation();
                }
                "enter" => {
                    self.apply_exclude(window, cx);
                    cx.stop_propagation();
                }
                "escape" => {
                    self.exclude = None;
                    self.focus_input(window, cx);
                    cx.notify();
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        if matches!(self.mode, Mode::PluginPanel | Mode::PluginImmersive) {
            self.handle_plugin_key(event, window, cx);
            return;
        }

        if key == "escape" {
            self.on_escape(window, cx);
            cx.stop_propagation();
            return;
        }
        if is_plain_enter(&key, mods) {
            self.confirm(window, cx);
            cx.stop_propagation();
            return;
        }
        if key == "space"
            && !mods.modified()
            && should_space_trigger_enter(self.space_is_enter, self.mode, self.selected_item())
        {
            self.confirm(window, cx);
            cx.stop_propagation();
            return;
        }
        if key == "backspace"
            && !mods.modified()
            && should_backspace_exit_locked(
                self.mode,
                self.panel_input_match.as_ref(),
                self.input.read(cx).value().is_empty(),
            )
        {
            self.exit_plugin_panel(window, cx);
            cx.stop_propagation();
            return;
        }
        if key == "backspace"
            && self.mode == Mode::InlineParam
            && self.input.read(cx).value().is_empty()
        {
            self.exit_inline(window, cx);
            cx.stop_propagation();
            return;
        }
        if key == "tab" {
            if self.mode == Mode::ParamPanel {
                self.move_param_focus(if mods.shift { -1 } else { 1 }, window, cx);
            } else {
                self.cycle_action(if mods.shift { -1 } else { 1 }, cx);
            }
            cx.stop_propagation();
            return;
        }

        match self.mode {
            Mode::Search => {
                if (key == "down" && !mods.modified())
                    || self.matches_spec(&self.move_down_key, event)
                {
                    self.select_next(cx);
                    cx.stop_propagation();
                } else if (key == "up" && !mods.modified())
                    || self.matches_spec(&self.move_up_key, event)
                {
                    self.select_prev(cx);
                    cx.stop_propagation();
                } else if let Some(action_id) = self.quick_action(&event.keystroke.key, mods) {
                    self.confirm_keyboard_action(action_id, window, cx);
                    cx.stop_propagation();
                } else if let Some(action_id) = self.action_shortcut(event) {
                    self.confirm_keyboard_action(action_id, window, cx);
                    cx.stop_propagation();
                } else if let Some(plugin_id) =
                    self.match_window_local_panel_hotkey(&event.keystroke)
                {
                    if should_wake_plugin_on_key_event(event.is_held) {
                        self.wake_plugin_by_hotkey(plugin_id, window, cx);
                    }
                    cx.stop_propagation();
                }
            }
            Mode::ParamPanel => {
                if (key == "down" && !mods.modified())
                    || self.matches_spec(&self.move_down_key, event)
                {
                    self.move_param_focus(1, window, cx);
                    cx.stop_propagation();
                } else if (key == "up" && !mods.modified())
                    || self.matches_spec(&self.move_up_key, event)
                {
                    self.move_param_focus(-1, window, cx);
                    cx.stop_propagation();
                }
            }
            Mode::InlineParam => {
                if self.matches_spec(&self.move_down_key, event) {
                    self.select_next(cx);
                    cx.stop_propagation();
                } else if self.matches_spec(&self.move_up_key, event) {
                    self.select_prev(cx);
                    cx.stop_propagation();
                }
            }
            Mode::PluginPanel | Mode::PluginImmersive => {}
        }
    }

    /// 插件面板按键分派：按 `PanelInteraction.bindings` 声明即接管，未声明按键放行给子视图（含 `gpui-shell`）。
    /// 参数：event - 键盘事件；window/cx - GPUI 上下文。
    /// 返回：无；仅命中已声明绑定或兜底条件时调用 `stop_propagation`。
    fn handle_plugin_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.to_lowercase();
        let mods = event.keystroke.modifiers;
        let host_input_focused = self.input.read(cx).focus_handle(cx).is_focused(window);

        if key == "backspace"
            && !mods.modified()
            && (self.plugin_view.is_none() || host_input_focused)
            && should_backspace_exit_locked(
                self.mode,
                self.panel_input_match.as_ref(),
                self.input.read(cx).value().is_empty(),
            )
        {
            self.exit_plugin_panel(window, cx);
            cx.stop_propagation();
            return;
        }

        if let Some(action) = self
            .panel_interaction
            .as_ref()
            .and_then(|interaction| find_panel_key_action(interaction, &event.keystroke).cloned())
        {
            self.execute_panel_key_action(action, window, cx);
            cx.stop_propagation();
            return;
        }

        // 第三方脚本加载失败时允许 Escape 兜底退出，避免沉浸式错误页无法离开。
        if self.plugin_view_error.is_some() && key == "escape" {
            self.exit_plugin_panel(window, cx);
            cx.stop_propagation();
            return;
        }

        // 胶囊锁入态下的 Escape 兜底退出（涵盖内置面板与宿主搜索框聚焦时的第三方 Inline 脚本面板）。
        if key == "escape"
            && !mods.modified()
            && should_escape_exit_locked_panel(
                self.mode,
                self.panel_input_match.as_ref(),
                self.plugin_view.is_some(),
                host_input_focused,
            )
        {
            self.exit_plugin_panel(window, cx);
            cx.stop_propagation();
            return;
        }

        // 内置非脚本面板：多动作栏允许 Tab 切换；尚无交互策略到达时的短暂窗口期兜底 Escape/Enter。
        if self.plugin_view.is_none() {
            if key == "tab" && self.panel.as_ref().is_some_and(|p| p.actions.len() > 1) {
                self.cycle_action(if mods.shift { -1 } else { 1 }, cx);
                cx.stop_propagation();
                return;
            }
            if self.panel_interaction.is_none() {
                if key == "escape" {
                    self.exit_plugin_panel(window, cx);
                    cx.stop_propagation();
                } else if is_plain_enter(&key, mods) {
                    self.confirm_panel(window, cx);
                    cx.stop_propagation();
                }
            }
        }
    }

    /// 执行命中的插件面板声明式按键动作。
    /// 参数：action - 命中的按键语义；window/cx - GPUI 上下文。
    /// 返回：无。
    fn execute_panel_key_action(
        &mut self,
        action: PanelKeyAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PanelKeyAction::Confirm => self.confirm_panel(window, cx),
            PanelKeyAction::ExecuteAction { action_id } => {
                let resolved = action_id.or_else(|| {
                    self.panel.as_ref().and_then(|panel| {
                        panel
                            .actions
                            .get(
                                self.selected_action
                                    .min(panel.actions.len().saturating_sub(1)),
                            )
                            .or_else(|| panel.actions.iter().find(|item| item.is_default))
                            .map(|item| item.id.clone())
                    })
                });
                if let Some(id) = resolved {
                    self.confirm_panel_action(id, window, cx);
                }
            }
            PanelKeyAction::GoBack => self.exit_plugin_panel(window, cx),
            PanelKeyAction::GotoPanel { panel_id } => {
                self.send_plugin_custom_action(
                    "goto_panel".to_string(),
                    serde_json::json!({ "panelId": panel_id }),
                    window,
                    cx,
                );
            }
            PanelKeyAction::Custom { action, args } => {
                self.send_plugin_custom_action(action, args, window, cx);
            }
        }
    }

    /// Escape 语义：面板/参数/锁入态退出，搜索有输入则清空，否则隐藏窗口。
    fn on_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            Mode::InlineParam => self.exit_inline(window, cx),
            Mode::ParamPanel => self.exit_param(window, cx),
            Mode::PluginPanel | Mode::PluginImmersive => {
                self.exit_plugin_panel(window, cx);
            }
            Mode::Search => {
                if matches!(self.panel_input_match, Some(PanelInputMatch::Locked { .. })) {
                    self.exit_plugin_panel(window, cx);
                    return;
                }
                if self.is_inline_update_strip_visible() {
                    self.update_strip_expanded = false;
                    self.resize(window);
                    self.focus_input(window, cx);
                    cx.notify();
                    return;
                }
                if self.esc_hide_priority || self.query.is_empty() {
                    self.hide_and_blur(window, cx);
                    self.reset_local(window, cx);
                } else {
                    self.query.clear();
                    self.set_input_text("", window, cx);
                    self.submit_query(String::new(), false, false, window, cx);
                    self.focus_input(window, cx);
                }
            }
        }
    }

    /// 向下选择下一条可执行候选（自动跳过只读信息行）并滚动到可见区域。
    pub(super) fn select_next(&mut self, cx: &mut Context<Self>) {
        let next = step_actionable_selection(&self.results, self.selected, true);
        if next == self.selected {
            return;
        }
        self.selected = next;
        self.selected_action = 0;
        self.scroll_selected_into_view();
        cx.notify();
    }

    /// 向上选择上一条可执行候选（自动跳过只读信息行）并滚动到可见区域。
    pub(super) fn select_prev(&mut self, cx: &mut Context<Self>) {
        let prev = step_actionable_selection(&self.results, self.selected, false);
        if prev == self.selected {
            return;
        }
        self.selected = prev;
        self.selected_action = 0;
        self.scroll_selected_into_view();
        cx.notify();
    }

    /// 将当前选中候选滚动至可见区域；首项与末项对齐容器真顶/真底以完整保留 6px 上下内边距。
    fn scroll_selected_into_view(&mut self) {
        let Some(selected) = self.selected else {
            return;
        };
        if selected == 0 {
            self.reset_results_scroll();
        } else if selected + 1 == self.results.len() {
            self.scroll.scroll_to_item(selected, ScrollStrategy::Bottom);
        } else {
            self.scroll
                .scroll_to_item(selected, ScrollStrategy::Nearest);
        }
    }

    /// 循环切换选中项的动作。
    pub(super) fn cycle_action(&mut self, delta: i32, cx: &mut Context<Self>) {
        let actions = self
            .selected_item()
            .map(|item| item.actions.len())
            .unwrap_or_else(|| {
                self.panel
                    .as_ref()
                    .map(|panel| panel.actions.len())
                    .unwrap_or(0)
            });
        if actions == 0 {
            return;
        }
        let current = self.selected_action as i32;
        self.selected_action = (current + delta).rem_euclid(actions as i32) as usize;
        cx.notify();
    }

    /// 键盘动作快捷键入口（`Ctrl+1..9` / `Ctrl+Enter` / `Shift+Enter` / `Alt+Enter`）：
    /// 复用在途防重入守卫与行内脏查询刷新规则，避免对过期候选误执行动作。
    /// 参数：action_id - 目标动作 ID；window/cx - GPUI 上下文。
    /// 返回：无。
    fn confirm_keyboard_action(
        &mut self,
        action_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match decide_keyboard_action_shortcut(
            self.confirm_in_flight,
            self.list_plugin_id.as_deref(),
            self.panel_query_dirty,
        ) {
            KeyboardActionOutcome::IgnoreInFlight => {}
            KeyboardActionOutcome::FlushDirtyInlineList => {
                self.panel_debounce_task = None;
                self.panel_query_dirty = false;
                self.confirm_in_flight = true;
                self.submit_query(self.query.clone(), true, false, window, cx);
            }
            KeyboardActionOutcome::ExecuteAction => {
                self.confirm_with_action(action_id, window, cx);
            }
        }
    }

    /// 读取选中项的快捷动作。
    fn action_shortcut(&self, event: &KeyDownEvent) -> Option<String> {
        self.selected_item().and_then(|item| {
            item.actions
                .iter()
                .find(|action| {
                    !action.shortcut_key.is_empty()
                        && self.matches_spec(&action.shortcut_key, event)
                })
                .map(|action| action.id.clone())
        })
    }

    /// 匹配当前启用态 `Panel` 插件声明的搜索窗内唤醒快捷键（交由后端 `SessionDispatcher` 裁决）。
    ///
    /// 参数：keystroke - GPUI 按键载荷。
    /// 返回：按后端单一权威裁决出的赢家插件 ID；无匹配或被编辑键屏蔽返回 `None`。
    fn match_window_local_panel_hotkey(&self, keystroke: &Keystroke) -> Option<String> {
        let canonical = keystroke_to_canonical_hotkey(keystroke)?;
        self.state
            .get_session_dispatcher()
            .resolve_panel_hotkey(&canonical)
    }

    /// 通过搜索窗内快捷键异步唤醒指定 `Panel` 插件。
    /// 参数：plugin_id - 赢家插件 ID；window/cx - GPUI 上下文。
    /// 返回：无；后端唤醒完成后将经 `HostEvent::SessionState` 自动切入面板，失败时展示错误提示。
    fn wake_plugin_by_hotkey(
        &mut self,
        plugin_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.panel_debounce_task = None;
        self.panel_query_dirty = false;
        self.query_seq = self.query_seq.wrapping_add(1);
        self.query_task = None;
        self.icon_task = None;
        self.wake_seq = self.wake_seq.wrapping_add(1);
        let seq = self.wake_seq;
        self.status = None;
        let state = self.state.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = run_on_backend(async move {
                state
                    .get_session_dispatcher()
                    .wake_plugin(&plugin_id)
                    .await
                    .map_err(|error| error.to_string())
            })
            .await
            .unwrap_or_else(Err);
            let _ = this.update_in(cx, |this, window, cx| {
                if seq != this.wake_seq {
                    return;
                }
                this.wake_task = None;
                match outcome {
                    Ok(()) => {
                        if this
                            .panel
                            .as_ref()
                            .is_some_and(|panel| panel.panel_type.starts_with("third-party:"))
                        {
                            this.sync_plugin_view(window, cx);
                        }
                    }
                    Err(error) => {
                        tracing::warn!("搜索窗热键唤醒插件失败: {error}");
                        this.status = Some(error);
                    }
                }
                cx.notify();
            });
        });
        self.wake_task = Some(task);
        cx.notify();
    }

    /// 纯 Ctrl/Meta + 1..9 快捷动作（排除 Shift/Alt 组合）。
    /// 参数：key - 按键名；mods - 当前修饰键状态。
    /// 返回：命中合法槽位且选中项存在对应下标动作时返回该动作 ID。
    fn quick_action(&self, key: &str, mods: Modifiers) -> Option<String> {
        let index = quick_action_index(key, mods)?;
        let item = self.selected_item()?;
        item.actions.get(index).map(|action| action.id.clone())
    }

    /// 按键说明符匹配（Ctrl/Shift/Alt/Meta + 主键）。
    fn matches_spec(&self, spec: &str, event: &KeyDownEvent) -> bool {
        key_matches_spec(spec, &event.keystroke)
    }

    /// 设置主输入框文本。
    pub(super) fn set_input_text(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input
            .update(cx, |state, cx| state.set_value(value, window, cx));
    }

    /// 聚焦主输入框并同步启动光标闪烁（避免首帧绘制时尚未启动 `BlinkCursor` 导致光标延迟出现）。
    pub(super) fn focus_input(&self, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |state, cx| state.focus(window, cx));
    }

    /// 根据当前搜索窗形态将焦点落到唯一有效的交互控件上，避免悬空 `FocusId` 导致无法输入或按键失灵。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与应用上下文。
    /// 返回：无。
    pub(super) fn ensure_valid_focus(&self, window: &mut Window, cx: &mut App) {
        if let Some(exclude) = &self.exclude {
            if exclude.kind == hare_core::core::config::exclusion_settings::ExclusionKind::Contains
            {
                exclude
                    .keyword
                    .update(cx, |state, cx| state.focus(window, cx));
            } else {
                window.focus(&self.focus_handle, cx);
            }
            return;
        }
        match self.mode {
            Mode::ParamPanel => {
                if self
                    .params
                    .as_ref()
                    .is_some_and(|params| !params.fields.is_empty())
                {
                    self.focus_param_field(window, cx);
                } else {
                    self.focus_input(window, cx);
                }
            }
            Mode::PluginImmersive => {
                if self.plugin_view.is_none() || window.focused(cx).is_none() {
                    window.focus(&self.focus_handle, cx);
                }
            }
            Mode::Search | Mode::InlineParam | Mode::PluginPanel => {
                self.focus_input(window, cx);
            }
        }
    }

    /// 响应 GPUI `on_focus_lost`（当前聚焦节点被卸载出渲染树），立即恢复至有效焦点目标。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与应用上下文。
    /// 返回：无。
    pub(super) fn restore_lost_focus(&self, window: &mut Window, cx: &mut App) {
        if !self.host.is_main_window_visible() {
            return;
        }
        if self.mode == Mode::PluginImmersive && self.plugin_view.is_some() {
            let target = window
                .focus_lost_restore_target(cx)
                .unwrap_or_else(|| self.focus_handle.clone());
            window.focus(&target, cx);
            return;
        }
        self.ensure_valid_focus(window, cx);
    }

    /// 聚焦参数面板当前字段并同步启动光标闪烁。
    pub(super) fn focus_param_field(&self, window: &mut Window, cx: &mut App) {
        if let Some(params) = &self.params
            && let Some(field) = params.fields.get(params.focused)
        {
            field.input.update(cx, |state, cx| state.focus(window, cx));
        }
    }

    /// 参数面板上下/前后移动焦点。
    fn move_param_focus(&mut self, delta: i32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(params) = self.params.as_mut() else {
            return;
        };
        if params.fields.is_empty() {
            return;
        }
        let next = (params.focused as i32 + delta).rem_euclid(params.fields.len() as i32) as usize;
        params.focused = next;
        self.focus_param_field(window, cx);
        cx.notify();
    }
}

/// 判断按键事件是否应触发窗口内插件热键唤醒（长按自动连发时不重复唤醒）。
///
/// 参数：`is_held` - GPUI `KeyDownEvent::is_held` 标志。
/// 返回：首次按下（`!is_held`）返回 `true`，长按重复返回 `false`。
fn should_wake_plugin_on_key_event(is_held: bool) -> bool {
    !is_held
}

/// 判断按键是否为无修饰键的普通 Enter。
/// 参数：key - 已转小写的主键名；mods - 当前修饰键状态。
/// 返回：主键为 `"enter"` 且未按下 Alt/Shift/Ctrl/Platform 时返回 true。
fn is_plain_enter(key: &str, mods: Modifiers) -> bool {
    key == "enter" && !mods.alt && !mods.shift && !mods.control && !mods.platform
}

/// 判断在当前搜索态下按下 Space 是否应视作 Enter 确认选中项。
///
/// 当选中项为动态第一候选项（`plugin_trigger.is_some()`）或无动作只读信息行（`!is_actionable()`）时恒返回 `false`，
/// 避免用户输入算式、英文短句、触发词后空格或停留在提示行时误吞空格字符。
/// 参数：space_is_enter - 是否开启空格确认；mode - 当前搜索视图模式；
///       selected - 当前选中的候选项。
/// 返回：应触发确认执行时返回 true；应放行输入空格字符时返回 false。
fn should_space_trigger_enter(
    space_is_enter: bool,
    mode: Mode,
    selected: Option<&SearchItem>,
) -> bool {
    space_is_enter
        && mode == Mode::Search
        && selected.is_some_and(|item| item.plugin_trigger.is_none() && item.is_actionable())
}

/// 判断在胶囊锁入态下按下 Backspace 是否应退出插件会话回到默认搜索。
///
/// 参数：mode - 当前搜索视图模式；input_match - 当前插件面板输入匹配模型；
///       input_empty - 主搜索框当前是否为空。
/// 返回：处于保留搜索栏的锁入态（`Mode::PluginPanel` 或承载列表的 `Mode::Search`）且输入框为空时返回 true。
fn should_backspace_exit_locked(
    mode: Mode,
    input_match: Option<&PanelInputMatch>,
    input_empty: bool,
) -> bool {
    input_empty
        && matches!(mode, Mode::PluginPanel | Mode::Search)
        && matches!(input_match, Some(PanelInputMatch::Locked { .. }))
}

/// 判断在插件面板的胶囊锁入态下，未被声明式按键拦截的 Escape 是否应兜底退出会话。
///
/// 内置面板随时允许退出；第三方脚本 `Inline` 面板在宿主搜索框聚焦时允许退出，
/// 避免脚本未声明 Escape 绑定时用户被困在锁入态；脚本子控件聚焦时继续放行给脚本。
/// 参数：mode - 当前搜索视图模式；input_match - 当前插件面板输入匹配模型；
///       has_plugin_view - 是否挂载了第三方脚本视图；host_input_focused - 宿主搜索框是否聚焦。
/// 返回：应由宿主兜底退出锁入会话时返回 true。
fn should_escape_exit_locked_panel(
    mode: Mode,
    input_match: Option<&PanelInputMatch>,
    has_plugin_view: bool,
    host_input_focused: bool,
) -> bool {
    mode == Mode::PluginPanel
        && matches!(input_match, Some(PanelInputMatch::Locked { .. }))
        && (!has_plugin_view || host_input_focused)
}

/// 计算键盘动作快捷键在当前确认与行内脏状态下的执行决策。
/// 参数：confirm_in_flight - 是否有确认请求尚未完成；
///       list_plugin_id - 当前行内列表归属插件 ID；
///       panel_query_dirty - 行内查询输入是否尚未提交。
/// 返回：对应的 [`KeyboardActionOutcome`] 决策。
fn decide_keyboard_action_shortcut(
    confirm_in_flight: bool,
    list_plugin_id: Option<&str>,
    panel_query_dirty: bool,
) -> KeyboardActionOutcome {
    if confirm_in_flight {
        KeyboardActionOutcome::IgnoreInFlight
    } else if should_flush_dirty_inline_list_on_enter(list_plugin_id, panel_query_dirty, false) {
        KeyboardActionOutcome::FlushDirtyInlineList
    } else {
        KeyboardActionOutcome::ExecuteAction
    }
}

/// 按插件交互契约查找首个匹配当前按键的声明式动作。
/// 参数：interaction - 当前插件面板交互策略；keystroke - GPUI 按键事件。
/// 返回：命中的按键动作；未声明时返回 None（由调用方放行给子视图）。
pub(super) fn find_panel_key_action<'a>(
    interaction: &'a PanelInteraction,
    keystroke: &Keystroke,
) -> Option<&'a PanelKeyAction> {
    interaction
        .bindings
        .iter()
        .find(|binding| key_matches_spec(&binding.key, keystroke))
        .map(|binding| &binding.action)
}

/// 解析纯 `Ctrl/Meta + 1..9` 快捷动作槽位下标（0-based）。
///
/// 仅允许 `mods.control || mods.platform` 且未同时按下 `shift`/`alt`，
/// 避免抢占用户自定义的 `Ctrl+Shift+1` / `Ctrl+Alt+1` 等动作快捷键。
/// 参数：key - 按键名；mods - 修饰键状态。
/// 返回：数字 `1..=9` 对应返回 `Some(0..=8)`，否则返回 `None`。
fn quick_action_index(key: &str, mods: Modifiers) -> Option<usize> {
    let secondary = mods.control || mods.platform;
    if !secondary || mods.shift || mods.alt {
        return None;
    }
    let digit = key.parse::<usize>().ok()?;
    if !(1..=9).contains(&digit) {
        return None;
    }
    Some(digit - 1)
}

/// 将快捷键配置串格式化为界面展示文本（Windows/Linux 原样返回，macOS 渲染为符号组合）。
/// 参数：spec - 快捷键组合字符串（如 `"Ctrl+Shift+C"`、`"Alt+Enter"`）。
/// 返回：供底栏与面板动作徽章展示的字符串。
pub(super) fn format_shortcut_for_display(spec: &str) -> String {
    #[cfg(target_os = "macos")]
    {
        if spec.is_empty() {
            return String::new();
        }
        let mut out = String::with_capacity(spec.len());
        let parts: Vec<&str> = spec.split('+').collect();
        for (idx, raw) in parts.iter().enumerate() {
            let part = raw.trim();
            if idx + 1 < parts.len() {
                match part.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" | "meta" | "cmd" | "super" | "win" => out.push('⌘'),
                    "shift" => out.push('⇧'),
                    "alt" => out.push('⌥'),
                    _ => {
                        out.push_str(part);
                        out.push('+');
                    }
                }
            } else {
                match part.to_ascii_lowercase().as_str() {
                    "enter" | "return" => out.push('↵'),
                    _ => out.push_str(part),
                }
            }
        }
        out
    }
    #[cfg(not(target_os = "macos"))]
    {
        spec.to_string()
    }
}

/// 按键说明符匹配（Ctrl/Shift/Alt/Meta + 主键；macOS 下将 `Ctrl` 前瞻映射到 Command 主修饰键）。
/// 参数：spec - 按键规格（如 `"Enter"`、`"Ctrl+Enter"`、`"Escape"`）；keystroke - GPUI 按键。
/// 返回：修饰键与主键完全匹配时返回 true；空串规格返回 false。
pub(super) fn key_matches_spec(spec: &str, keystroke: &Keystroke) -> bool {
    if spec.trim().is_empty() {
        return false;
    }
    let mut parts: Vec<&str> = spec.split('+').collect();
    let Some(main) = parts.pop() else {
        return false;
    };
    #[cfg(not(target_os = "macos"))]
    let mut ctrl = false;
    #[cfg(target_os = "macos")]
    let ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut meta = false;
    for modifier in parts {
        match modifier.trim().to_lowercase().as_str() {
            "ctrl" | "control" => {
                #[cfg(target_os = "macos")]
                {
                    meta = true;
                }
                #[cfg(not(target_os = "macos"))]
                {
                    ctrl = true;
                }
            }
            "shift" => shift = true,
            "alt" => alt = true,
            "meta" | "super" | "cmd" | "win" => meta = true,
            _ => return false,
        }
    }
    let mods = keystroke.modifiers;
    if mods.control != ctrl || mods.shift != shift || mods.alt != alt || mods.platform != meta {
        return false;
    }
    let key = normalize_key(main.trim());
    normalize_key(&keystroke.key) == key
        || keystroke
            .key_char
            .as_deref()
            .map(normalize_key)
            .is_some_and(|typed| typed == key)
}

/// 判断按键是否命中搜索窗内置「打开设置」快捷键（Windows/Linux 为纯 `Ctrl+,`，macOS 为纯 `Cmd+,`）。
///
/// 仅允许主修饰键单独按下，排除 `Shift` / `Alt` 及多余修饰键组合，避免拦截 `Ctrl+Alt+,` 等用户动作快捷键。
/// 参数：keystroke - GPUI 按键载荷。
/// 返回：命中内置打开设置快捷键时返回 `true`。
fn is_open_settings_shortcut(keystroke: &Keystroke) -> bool {
    let mods = keystroke.modifiers;
    #[cfg(target_os = "macos")]
    let primary_only = mods.platform && !mods.control && !mods.shift && !mods.alt;
    #[cfg(not(target_os = "macos"))]
    let primary_only = mods.control && !mods.platform && !mods.shift && !mods.alt;
    primary_only && normalize_key(&keystroke.key) == "comma"
}

#[cfg(test)]
mod tests {
    use hare_plugin_api::{
        PanelInteraction, PanelKeyAction, PanelKeyBinding, PanelQueryTrigger, PluginTriggerRef,
    };

    use super::*;

    #[test]
    fn panel_key_action_matches_bindings_and_propagates_undeclared_keys() {
        let interaction: PanelInteraction = serde_json::from_value(serde_json::json!({
            "queryTrigger": "onEnter",
            "queryDebounceMs": 350,
            "bindings": [
                { "key": "Enter", "action": { "kind": "confirm" } },
                { "key": "Shift+Enter", "action": { "kind": "executeAction", "actionId": "open" } },
                { "key": "Ctrl+Enter", "action": { "kind": "custom", "action": "copy_all", "args": { "format": "text" } } },
                { "key": "Escape", "action": { "kind": "goBack" } },
                { "key": "Alt+P", "action": { "kind": "gotoPanel", "panelId": "detail" } }
            ]
        }))
        .expect("deserialize PanelInteraction");
        assert_eq!(interaction.query_trigger, PanelQueryTrigger::OnEnter);
        assert_eq!(interaction.query_debounce_ms, 350);

        let enter = Keystroke::parse("enter").expect("enter keystroke");
        assert_eq!(
            find_panel_key_action(&interaction, &enter),
            Some(&PanelKeyAction::Confirm)
        );

        let shift_enter = Keystroke::parse("shift-enter").expect("shift-enter keystroke");
        assert_eq!(
            find_panel_key_action(&interaction, &shift_enter),
            Some(&PanelKeyAction::ExecuteAction {
                action_id: Some("open".to_string())
            })
        );

        let ctrl_enter = Keystroke::parse("ctrl-enter").expect("ctrl-enter keystroke");
        assert_eq!(
            find_panel_key_action(&interaction, &ctrl_enter),
            Some(&PanelKeyAction::Custom {
                action: "copy_all".to_string(),
                args: serde_json::json!({ "format": "text" }),
            })
        );

        let escape = Keystroke::parse("escape").expect("escape keystroke");
        assert_eq!(
            find_panel_key_action(&interaction, &escape),
            Some(&PanelKeyAction::GoBack)
        );

        let alt_p = Keystroke::parse("alt-p").expect("alt-p keystroke");
        assert_eq!(
            find_panel_key_action(&interaction, &alt_p),
            Some(&PanelKeyAction::GotoPanel {
                panel_id: "detail".to_string()
            })
        );

        // 未声明的按键返回 None，确保透传给 gpui-shell 脚本视图
        let tab = Keystroke::parse("tab").expect("tab keystroke");
        assert_eq!(find_panel_key_action(&interaction, &tab), None);
        let arrow_down = Keystroke::parse("down").expect("down keystroke");
        assert_eq!(find_panel_key_action(&interaction, &arrow_down), None);

        // 脚本完全接管按键时（空 bindings），Enter/Escape 也不被宿主截获
        let empty = PanelInteraction {
            bindings: Vec::new(),
            ..PanelInteraction::default()
        };
        assert_eq!(find_panel_key_action(&empty, &enter), None);
        assert_eq!(find_panel_key_action(&empty, &escape), None);
        let _ = PanelKeyBinding {
            key: String::new(),
            action: PanelKeyAction::Confirm,
        };
    }

    #[test]
    fn enter_guard_excludes_ctrl_and_platform_modifiers() {
        assert!(is_plain_enter("enter", Modifiers::none()));
        assert!(!is_plain_enter(
            "enter",
            Modifiers {
                control: true,
                ..Default::default()
            }
        ));
        assert!(!is_plain_enter(
            "enter",
            Modifiers {
                shift: true,
                ..Default::default()
            }
        ));
        assert!(!is_plain_enter(
            "enter",
            Modifiers {
                alt: true,
                ..Default::default()
            }
        ));
        assert!(!is_plain_enter(
            "enter",
            Modifiers {
                platform: true,
                ..Default::default()
            }
        ));
        assert!(!is_plain_enter("space", Modifiers::none()));
    }

    #[test]
    fn keyboard_action_shortcuts_flush_dirty_inline_list_and_respect_confirm_in_flight() {
        // 确认请求在途时，无论是否脏输入或行内列表都必须忽略重复快捷动作。
        assert_eq!(
            decide_keyboard_action_shortcut(true, Some("inline-list-plugin"), true),
            KeyboardActionOutcome::IgnoreInFlight
        );
        assert_eq!(
            decide_keyboard_action_shortcut(true, Some("inline-list-plugin"), false),
            KeyboardActionOutcome::IgnoreInFlight
        );
        assert_eq!(
            decide_keyboard_action_shortcut(true, None, false),
            KeyboardActionOutcome::IgnoreInFlight
        );

        // 行内列表存在未提交输入时，Ctrl+Enter / Shift+Enter / Alt+Enter / Ctrl+1..9 必须先刷新查询而非执行旧候选。
        assert_eq!(
            decide_keyboard_action_shortcut(false, Some("inline-list-plugin"), true),
            KeyboardActionOutcome::FlushDirtyInlineList
        );

        // 行内列表已同步或普通宿主搜索时，键盘快捷动作正常执行。
        assert_eq!(
            decide_keyboard_action_shortcut(false, Some("inline-list-plugin"), false),
            KeyboardActionOutcome::ExecuteAction
        );
        assert_eq!(
            decide_keyboard_action_shortcut(false, None, true),
            KeyboardActionOutcome::ExecuteAction
        );
        assert_eq!(
            decide_keyboard_action_shortcut(false, None, false),
            KeyboardActionOutcome::ExecuteAction
        );
    }

    #[test]
    fn space_is_enter_skips_dynamic_plugin_trigger_item() {
        let default_action = || {
            vec![super::super::model::ActionInfo {
                id: "open".to_string(),
                label: "打开".to_string(),
                is_default: true,
                shortcut_key: "Enter".to_string(),
                enters_session: false,
                keep_window_open: false,
            }]
        };
        let dynamic_item = SearchItem {
            id: 0,
            title: "= 7".into(),
            subtitle: "1+2*3".into(),
            title_highlights: Vec::new(),
            subtitle_highlights: Vec::new(),
            icon: None,
            actions: default_action(),
            target_type: "Plugin".to_string(),
            user_arg_count: 0,
            source_badge: Some("计算器".to_string()),
            plugin_trigger: Some(PluginTriggerRef {
                plugin_id: "calculator".to_string(),
                rule_id: "expr".to_string(),
            }),
        };
        let app_item = SearchItem {
            id: 42,
            title: "Notepad".into(),
            subtitle: "C:\\Windows\\notepad.exe".into(),
            title_highlights: Vec::new(),
            subtitle_highlights: Vec::new(),
            icon: None,
            actions: default_action(),
            target_type: "Application".to_string(),
            user_arg_count: 0,
            source_badge: None,
            plugin_trigger: None,
        };
        let readonly_hint_item = SearchItem {
            id: 99,
            title: "NTFS 索引已就绪".into(),
            subtitle: "输入关键词开始全盘搜索".into(),
            title_highlights: Vec::new(),
            subtitle_highlights: Vec::new(),
            icon: None,
            actions: Vec::new(),
            target_type: "FileSearchStatus".to_string(),
            user_arg_count: 0,
            source_badge: None,
            plugin_trigger: None,
        };

        assert!(!should_space_trigger_enter(
            true,
            Mode::Search,
            Some(&dynamic_item)
        ));
        assert!(!should_space_trigger_enter(
            true,
            Mode::Search,
            Some(&readonly_hint_item)
        ));
        assert!(should_space_trigger_enter(
            true,
            Mode::Search,
            Some(&app_item)
        ));
        assert!(!should_space_trigger_enter(
            false,
            Mode::Search,
            Some(&app_item)
        ));
        assert!(!should_space_trigger_enter(
            true,
            Mode::PluginPanel,
            Some(&app_item)
        ));
        assert!(!should_space_trigger_enter(true, Mode::Search, None));
    }

    #[test]
    fn locked_mode_backspace_on_empty_and_esc_exit_cleanly() {
        let locked = PanelInputMatch::Locked {
            plugin_name: "plugin.translator.name".to_string(),
        };
        let keywords = PanelInputMatch::Keywords(vec!["fy".to_string()]);

        assert!(should_backspace_exit_locked(
            Mode::PluginPanel,
            Some(&locked),
            true
        ));
        assert!(!should_backspace_exit_locked(
            Mode::PluginPanel,
            Some(&locked),
            false
        ));
        assert!(should_backspace_exit_locked(
            Mode::Search,
            Some(&locked),
            true
        ));
        assert!(!should_backspace_exit_locked(
            Mode::Search,
            Some(&locked),
            false
        ));
        assert!(!should_backspace_exit_locked(
            Mode::PluginImmersive,
            Some(&locked),
            true
        ));
        assert!(!should_backspace_exit_locked(
            Mode::PluginPanel,
            Some(&keywords),
            true
        ));
        assert!(!should_backspace_exit_locked(Mode::PluginPanel, None, true));

        // 锁入态 Escape 兜底：内置面板直接退出；第三方脚本 Inline 面板在宿主搜索框聚焦时退出，
        // 聚焦脚本子控件时放行给脚本，沉浸式与非锁入态不触发。
        assert!(should_escape_exit_locked_panel(
            Mode::PluginPanel,
            Some(&locked),
            false,
            false
        ));
        assert!(should_escape_exit_locked_panel(
            Mode::PluginPanel,
            Some(&locked),
            true,
            true
        ));
        assert!(!should_escape_exit_locked_panel(
            Mode::PluginPanel,
            Some(&locked),
            true,
            false
        ));
        assert!(!should_escape_exit_locked_panel(
            Mode::PluginImmersive,
            Some(&locked),
            true,
            true
        ));
        assert!(!should_escape_exit_locked_panel(
            Mode::PluginPanel,
            Some(&keywords),
            true,
            true
        ));
        assert!(!should_escape_exit_locked_panel(
            Mode::PluginPanel,
            None,
            true,
            true
        ));
    }

    #[test]
    fn quick_action_ignores_shift_or_alt_combos_and_allows_plain_ctrl_digit() {
        assert_eq!(
            quick_action_index(
                "1",
                Modifiers {
                    control: true,
                    ..Default::default()
                }
            ),
            Some(0)
        );
        assert_eq!(
            quick_action_index(
                "1",
                Modifiers {
                    control: true,
                    shift: true,
                    ..Default::default()
                }
            ),
            None
        );
        assert_eq!(
            quick_action_index(
                "1",
                Modifiers {
                    control: true,
                    alt: true,
                    ..Default::default()
                }
            ),
            None
        );
        assert_eq!(
            quick_action_index(
                "9",
                Modifiers {
                    platform: true,
                    ..Default::default()
                }
            ),
            Some(8)
        );
        assert_eq!(quick_action_index("1", Modifiers::default()), None);
        assert_eq!(
            quick_action_index(
                "0",
                Modifiers {
                    control: true,
                    ..Default::default()
                }
            ),
            None
        );
    }

    #[test]
    fn format_shortcut_and_key_matching_handle_empty_and_combos() {
        assert!(!key_matches_spec(
            "",
            &Keystroke {
                modifiers: Modifiers::default(),
                key: String::new(),
                key_char: None,
            }
        ));
        assert!(key_matches_spec(
            "Ctrl+O",
            &Keystroke {
                modifiers: Modifiers {
                    control: true,
                    ..Default::default()
                },
                key: "o".to_string(),
                key_char: None,
            }
        ));
        assert!(key_matches_spec(
            "Ctrl+Alt+Enter",
            &Keystroke {
                modifiers: Modifiers {
                    control: true,
                    alt: true,
                    ..Default::default()
                },
                key: "enter".to_string(),
                key_char: None,
            }
        ));

        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(format_shortcut_for_display("Ctrl+Shift+C"), "Ctrl+Shift+C");
            assert_eq!(format_shortcut_for_display("Alt+Enter"), "Alt+Enter");
            assert_eq!(format_shortcut_for_display(""), "");
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(format_shortcut_for_display("Ctrl+Shift+C"), "⌘⇧C");
            assert_eq!(format_shortcut_for_display("Alt+Enter"), "⌥↵");
            assert_eq!(format_shortcut_for_display(""), "");
        }
    }

    #[test]
    fn hotkey_matching_supports_shifted_digits_and_canonical_punctuation() {
        // Ctrl+Shift+1：GPUI 报告 key == "!" 且 shift == true
        assert!(key_matches_spec(
            "Ctrl+Shift+1",
            &Keystroke {
                modifiers: Modifiers {
                    control: true,
                    shift: true,
                    ..Default::default()
                },
                key: "!".to_string(),
                key_char: Some("!".to_string()),
            }
        ));
        // Ctrl+Shift+/：录制端产出 "Ctrl+Shift+Slash"，GPUI 报告 key == "?"
        assert!(key_matches_spec(
            "Ctrl+Shift+Slash",
            &Keystroke {
                modifiers: Modifiers {
                    control: true,
                    shift: true,
                    ..Default::default()
                },
                key: "?".to_string(),
                key_char: Some("?".to_string()),
            }
        ));
        // Ctrl+Alt+,：录制端产出 "Ctrl+Alt+Comma"，GPUI 报告 key == ","
        assert!(key_matches_spec(
            "Ctrl+Alt+Comma",
            &Keystroke {
                modifiers: Modifiers {
                    control: true,
                    alt: true,
                    ..Default::default()
                },
                key: ",".to_string(),
                key_char: None,
            }
        ));
        // 其余标点符号及 Shift 符号对称归一化
        for (spec, key, shift) in [
            ("Ctrl+Alt+Minus", "-", false),
            ("Ctrl+Shift+Minus", "_", true),
            ("Ctrl+Alt+Equal", "=", false),
            ("Ctrl+Shift+Equal", "+", true),
            ("Ctrl+Alt+BracketLeft", "[", false),
            ("Ctrl+Shift+BracketLeft", "{", true),
            ("Ctrl+Alt+BracketRight", "]", false),
            ("Ctrl+Shift+BracketRight", "}", true),
            ("Ctrl+Alt+Backslash", "\\", false),
            ("Ctrl+Shift+Backslash", "|", true),
            ("Ctrl+Alt+Semicolon", ";", false),
            ("Ctrl+Shift+Semicolon", ":", true),
            ("Ctrl+Alt+Quote", "'", false),
            ("Ctrl+Shift+Quote", "\"", true),
            ("Ctrl+Alt+Period", ".", false),
            ("Ctrl+Shift+Period", ">", true),
            ("Ctrl+Shift+Comma", "<", true),
            ("Ctrl+Alt+Backquote", "`", false),
            ("Ctrl+Shift+Backquote", "~", true),
        ] {
            assert!(
                key_matches_spec(
                    spec,
                    &Keystroke {
                        modifiers: Modifiers {
                            control: true,
                            alt: !shift,
                            shift,
                            ..Default::default()
                        },
                        key: key.to_string(),
                        key_char: None,
                    }
                ),
                "{spec} must match key={key:?}"
            );
        }
    }

    #[test]
    fn open_settings_shortcut_is_scoped_to_primary_modifier_only() {
        let plain_comma = Keystroke {
            modifiers: Modifiers::default(),
            key: ",".to_string(),
            key_char: None,
        };
        assert!(!is_open_settings_shortcut(&plain_comma));

        let ctrl_alt_comma = Keystroke {
            modifiers: Modifiers {
                control: true,
                alt: true,
                ..Default::default()
            },
            key: ",".to_string(),
            key_char: None,
        };
        assert!(!is_open_settings_shortcut(&ctrl_alt_comma));
        assert!(key_matches_spec("Ctrl+Alt+Comma", &ctrl_alt_comma));

        let ctrl_shift_comma = Keystroke {
            modifiers: Modifiers {
                control: true,
                shift: true,
                ..Default::default()
            },
            key: "<".to_string(),
            key_char: None,
        };
        assert!(!is_open_settings_shortcut(&ctrl_shift_comma));
        assert!(key_matches_spec("Ctrl+Shift+Comma", &ctrl_shift_comma));

        let ctrl_comma = Keystroke {
            modifiers: Modifiers {
                control: true,
                ..Default::default()
            },
            key: ",".to_string(),
            key_char: None,
        };
        let cmd_comma = Keystroke {
            modifiers: Modifiers {
                platform: true,
                ..Default::default()
            },
            key: ",".to_string(),
            key_char: None,
        };
        #[cfg(not(target_os = "macos"))]
        {
            assert!(is_open_settings_shortcut(&ctrl_comma));
            assert!(!is_open_settings_shortcut(&cmd_comma));
        }
        #[cfg(target_os = "macos")]
        {
            assert!(is_open_settings_shortcut(&cmd_comma));
            assert!(!is_open_settings_shortcut(&ctrl_comma));
        }
    }

    #[test]
    fn keystroke_to_canonical_hotkey_aligns_with_backend_and_rejects_core_edit_keys() {
        let ctrl_e = Keystroke {
            modifiers: Modifiers {
                control: true,
                ..Default::default()
            },
            key: "e".to_string(),
            key_char: None,
        };
        let shift_ctrl_e = Keystroke {
            modifiers: Modifiers {
                control: true,
                shift: true,
                ..Default::default()
            },
            key: "E".to_string(),
            key_char: None,
        };
        let ctrl_a = Keystroke {
            modifiers: Modifiers {
                control: true,
                ..Default::default()
            },
            key: "a".to_string(),
            key_char: None,
        };
        let bare_e = Keystroke {
            modifiers: Modifiers::none(),
            key: "e".to_string(),
            key_char: None,
        };
        let f4 = Keystroke {
            modifiers: Modifiers::none(),
            key: "F4".to_string(),
            key_char: None,
        };

        assert_eq!(
            keystroke_to_canonical_hotkey(&ctrl_e).as_deref(),
            Some("ctrl+e")
        );
        assert_eq!(
            keystroke_to_canonical_hotkey(&shift_ctrl_e).as_deref(),
            Some("ctrl+shift+e")
        );
        assert_eq!(keystroke_to_canonical_hotkey(&f4).as_deref(), Some("f4"));
        assert_eq!(keystroke_to_canonical_hotkey(&ctrl_a), None);
        assert_eq!(keystroke_to_canonical_hotkey(&bare_e), None);
        assert!(should_wake_plugin_on_key_event(false));
        assert!(!should_wake_plugin_on_key_event(true));
    }

    #[gpui_kit::test]
    async fn param_panel_navigates_with_custom_keys_clears_invalid_and_hotkey_ignores_repeat(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{
            AppContext as _, Bounds, KeyDownEvent, Point, WindowBounds, WindowOptions, px, size,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::plugin_framework::{ConfirmOutcome, RoutedConfirm};
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::GpuiHost;
        use crate::search::model::{Mode, QueryOutcome, SearchItem};
        use crate::search::view::SearchView;
        use crate::theme::apply_global_theme;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-search-input-test-{}-{}",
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
                move |window, cx| {
                    cx.new(|cx| SearchView::new(state.clone(), host.clone(), None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open search window");

        // 1. 模拟存在在途查询时进入 ParamPanel，验证旧查询被作废且迟到响应不得覆写参数面板；
        // 同时验证自定义上下键移动参数焦点（不改变结果列表 selected），且输入变更自动清除 invalid。
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |search, cx| {
                // 先挂起一条在途查询，复现启动空查询或快速键入后确认进入参数面板的竞态窗口。
                search.submit_query("pending".into(), false, false, window, cx);
                let stale_seq = search.query_seq;
                assert!(search.query_task.is_some());

                let default_action = || {
                    vec![super::super::model::ActionInfo {
                        id: "execute".into(),
                        label: "执行".into(),
                        is_default: true,
                        shortcut_key: "Enter".into(),
                        enters_session: false,
                        keep_window_open: false,
                    }]
                };
                search.results = vec![
                    SearchItem {
                        id: 1,
                        title: "Item 1".into(),
                        subtitle: "".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: None,
                        actions: default_action(),
                        target_type: "Command".into(),
                        user_arg_count: 2,
                        source_badge: None,
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 2,
                        title: "Item 2".into(),
                        subtitle: "".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: None,
                        actions: default_action(),
                        target_type: "Command".into(),
                        user_arg_count: 0,
                        source_badge: None,
                        plugin_trigger: None,
                    },
                ];
                search.selected = Some(0);
                search.move_down_key = "Ctrl+J".into();
                search.move_up_key = "Ctrl+K".into();

                // 通过真实生产入口 apply_confirm_result 进入 2 字段参数面板（挂载真实 InputEvent::Change 订阅）
                search.apply_confirm_result(
                    Ok(RoutedConfirm {
                        generation: 1,
                        outcome: ConfirmOutcome::EnterParamPanel {
                            candidate_id: 1,
                            user_arg_count: 2,
                        },
                    }),
                    window,
                    cx,
                );
                assert_eq!(search.mode, Mode::ParamPanel);
                assert!(
                    search.query_seq > stale_seq,
                    "进入参数面板后必须递增 query_seq 以作废在途查询"
                );
                assert!(
                    search.query_task.is_none(),
                    "进入参数面板后必须取消在途查询任务"
                );
                assert_eq!(search.params.as_ref().unwrap().focused, 0);
                assert!(!search.params.as_ref().unwrap().invalid);

                // 模拟进入参数面板前的旧查询迟到返回：必须被 query_seq 拦截，不得切回 Search 或清空 params。
                search.apply_query_result(
                    stale_seq,
                    Ok(QueryOutcome {
                        generation: 1,
                        candidate_generation: 0,
                        mode: Mode::Search,
                        results: Vec::new(),
                        inline: None,
                        panel: None,
                        pending_icons: Vec::new(),
                        deferred_icons: Vec::new(),
                        owner_plugin_id: None,
                        list_interaction: None,
                        list_input_match: None,
                        refresh_on_hotkey_change: false,
                    }),
                    window,
                    cx,
                );
                assert_eq!(search.mode, Mode::ParamPanel);
                assert!(search.params.is_some());

                // 连续确认两次空字段：第 1 次跳至字段 1，第 2 次拦截空参并标记 invalid=true、回到字段 0
                search.confirm_param(window, cx);
                assert_eq!(search.params.as_ref().unwrap().focused, 1);
                search.confirm_param(window, cx);
                assert!(search.params.as_ref().unwrap().invalid);
                assert_eq!(search.params.as_ref().unwrap().focused, 0);

                // Ctrl+J 应将参数焦点从 0 移至 1，而结果列表 selected 保持 0
                let ctrl_j = KeyDownEvent {
                    keystroke: Keystroke {
                        modifiers: Modifiers {
                            control: true,
                            ..Default::default()
                        },
                        key: "j".into(),
                        key_char: None,
                    },
                    is_held: false,
                    prefer_character_input: false,
                };
                search.handle_key(&ctrl_j, window, cx);
                assert_eq!(search.params.as_ref().unwrap().focused, 1);
                assert_eq!(search.selected, Some(0));

                // Ctrl+K 应将参数焦点从 1 移回 0
                let ctrl_k = KeyDownEvent {
                    keystroke: Keystroke {
                        modifiers: Modifiers {
                            control: true,
                            ..Default::default()
                        },
                        key: "k".into(),
                        key_char: None,
                    },
                    is_held: false,
                    prefer_character_input: false,
                };
                search.handle_key(&ctrl_k, window, cx);
                assert_eq!(search.params.as_ref().unwrap().focused, 0);
                assert_eq!(search.selected, Some(0));
            });
            window.render_frame(cx);
            // 模拟真实用户在聚焦的第 0 个参数输入框中键入字符 -> 触发 InputEvent::Change 自动清除 invalid
            window.input("hello", cx);
            window.render_frame(cx);
        })
        .expect("exercise ParamPanel navigation and invalid reset");

        cx.run_until_parked();
        cx.read_entity(&view, |search, _| {
            assert!(
                !search.params.as_ref().unwrap().invalid,
                "填写参数后红色无效标记应自动清除"
            );
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn results_scroll_resets_to_true_top_across_queries_reset_and_wraparound(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{
            AppContext as _, Bounds, Point, WindowBounds, WindowOptions, point, px, size,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::GpuiHost;
        use crate::search::model::{Mode, QueryOutcome, SearchItem};
        use crate::search::view::SearchView;
        use crate::theme::apply_global_theme;

        fn make_items(prefix: &str, count: usize) -> Vec<SearchItem> {
            (0..count)
                .map(|i| SearchItem {
                    id: (i + 1) as u64,
                    title: format!("{prefix}-{i}").into(),
                    subtitle: format!("subtitle-{i}").into(),
                    title_highlights: Vec::new(),
                    subtitle_highlights: Vec::new(),
                    icon: None,
                    actions: vec![super::super::model::ActionInfo {
                        id: "open".into(),
                        label: "打开".into(),
                        is_default: true,
                        shortcut_key: "Enter".into(),
                        enters_session: false,
                        keep_window_open: false,
                    }],
                    target_type: "Command".into(),
                    user_arg_count: 0,
                    source_badge: None,
                    plugin_trigger: None,
                })
                .collect()
        }

        fn make_outcome(results: Vec<SearchItem>) -> QueryOutcome {
            QueryOutcome {
                generation: 1,
                candidate_generation: 1,
                mode: Mode::Search,
                results,
                inline: None,
                panel: None,
                pending_icons: Vec::new(),
                deferred_icons: Vec::new(),
                owner_plugin_id: None,
                list_interaction: None,
                list_input_match: None,
                refresh_on_hotkey_change: false,
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-search-scroll-test-{}-{}",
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
                move |window, cx| {
                    cx.new(|cx| SearchView::new(state.clone(), host.clone(), None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open search window");

        cx.update_window(window, |_, window, cx| {
            // 1. 加载 20 条可滚动结果，向下滚至中下部，再应用新的 20 条结果：必须回到真顶 y == 0。
            view.update(cx, |search, cx| {
                search.query = "a".into();
                let seq = search.query_seq;
                search.apply_query_result(seq, Ok(make_outcome(make_items("a", 20))), window, cx);
            });
            window.render_frame(cx);

            view.update(cx, |search, cx| {
                assert!(
                    search.scroll.0.borrow().base_handle.max_offset().y > px(0.),
                    "20 条候选结果必须产生可滚动溢出"
                );
                search
                    .scroll
                    .0
                    .borrow()
                    .base_handle
                    .set_offset(point(px(0.), px(-240.)));
                cx.notify();
            });
            window.render_frame(cx);
            view.read_with(cx, |search, _| {
                let offset_y = search.scroll.0.borrow().base_handle.offset().y;
                assert!(
                    offset_y < px(-100.),
                    "预期列表已向下滚动，实际 offset.y = {:?}",
                    offset_y
                );
            });

            view.update(cx, |search, cx| {
                search.query = "ab".into();
                let seq = search.query_seq;
                search.apply_query_result(seq, Ok(make_outcome(make_items("ab", 20))), window, cx);
            });
            window.render_frame(cx);
            view.read_with(cx, |search, _| {
                assert_eq!(search.selected, Some(0));
                assert_eq!(
                    search.scroll.0.borrow().base_handle.offset().y,
                    px(0.),
                    "切换为新溢出结果集后候选列表必须置顶"
                );
            });

            // 2. 向下滚动后 reset_local（卸载 results-scroll）再加载新溢出结果集：不得沿用旧偏移。
            view.update(cx, |search, cx| {
                search
                    .scroll
                    .0
                    .borrow()
                    .base_handle
                    .set_offset(point(px(0.), px(-240.)));
                cx.notify();
            });
            window.render_frame(cx);
            view.update(cx, |search, cx| {
                search.reset_local(window, cx);
            });
            window.render_frame(cx);
            view.update(cx, |search, cx| {
                search.query = "reopen".into();
                let seq = search.query_seq;
                search.apply_query_result(
                    seq,
                    Ok(make_outcome(make_items("reopen", 20))),
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            view.read_with(cx, |search, _| {
                assert_eq!(
                    search.scroll.0.borrow().base_handle.offset().y,
                    px(0.),
                    "reset_local 后重新加载溢出结果集必须置顶"
                );
            });

            // 3. 键盘选到末项（滚动到底部）后按 Down 循环回到首项 0：必须回到真顶 y == 0（无 -6px 偏差）。
            view.update(cx, |search, cx| {
                search.select_prev(cx);
                assert_eq!(search.selected, Some(19));
            });
            window.render_frame(cx);
            view.read_with(cx, |search, _| {
                let max_y = search.scroll.0.borrow().base_handle.max_offset().y;
                assert_eq!(
                    search.scroll.0.borrow().base_handle.offset().y,
                    -max_y,
                    "选中末项应完整滚动到底部（含底部内边距）"
                );
            });
            view.update(cx, |search, cx| {
                search.select_next(cx);
                assert_eq!(search.selected, Some(0));
            });
            window.render_frame(cx);
            view.read_with(cx, |search, _| {
                assert_eq!(
                    search.scroll.0.borrow().base_handle.offset().y,
                    px(0.),
                    "循环回到首项后必须回到真顶 0px，不得残留 -6px 内边距偏差"
                );
            });

            // 4. 挂起一个大索引 scroll_to_item(15)，随后切换短列表再切换长列表：不得滞后跳转到第 15 项。
            view.update(cx, |search, cx| {
                search.scroll.scroll_to_item(15, ScrollStrategy::Nearest);
                let seq = search.query_seq;
                search.apply_query_result(
                    seq,
                    Ok(make_outcome(make_items("short", 3))),
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            view.update(cx, |search, cx| {
                let seq = search.query_seq;
                search.apply_query_result(
                    seq,
                    Ok(make_outcome(make_items("long", 20))),
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            view.read_with(cx, |search, _| {
                assert_eq!(
                    search.scroll.0.borrow().base_handle.offset().y,
                    px(0.),
                    "旧列表的越界 active_item 不得滞留并污染新长列表"
                );
            });
        })
        .expect("exercise search results scroll reset");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn search_view_renders_file_search_semantic_icons_in_light_and_dark_palettes(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::triggerable::file_search::{
            FILE_SEARCH_TARGET_STATUS, FILE_SEARCH_TARGET_SYNTAX, FILE_SEARCH_TARGET_WARNING,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::config::appearance_settings::AppearanceSettings;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::builtin_icons::BuiltinPluginIcon;
        use crate::host::GpuiHost;
        use crate::search::model::{FileSearchIcon, Mode, SearchItem, SearchItemIcon};
        use crate::search::view::SearchView;
        use crate::theme::{SearchPalette, apply_global_theme};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-search-semantic-icon-test-{}-{}",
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
        state.set_host(host.clone());

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(640.), px(420.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| SearchView::new(state, host, None, window, cx)),
            )
        });
        let (window, view) = open_task.await.expect("open search window");
        let appearance = AppearanceSettings::default();

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |search, cx| {
                search.mode = Mode::Search;
                search.results = vec![
                    SearchItem {
                        id: 1,
                        title: "索引已就绪".into(),
                        subtitle: "3 卷 · 100,000 个条目".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::FileSearch(FileSearchIcon::Status)),
                        actions: Vec::new(),
                        target_type: FILE_SEARCH_TARGET_STATUS.into(),
                        user_arg_count: 0,
                        source_badge: None,
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 2,
                        title: "常用搜索语法".into(),
                        subtitle: "*.rs  ·  ext:pdf  ·  size:>10mb".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::FileSearch(FileSearchIcon::Syntax)),
                        actions: Vec::new(),
                        target_type: FILE_SEARCH_TARGET_SYNTAX.into(),
                        user_arg_count: 0,
                        source_badge: None,
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 3,
                        title: "索引服务未连接".into(),
                        subtitle: "请先在设置中安装服务".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::FileSearch(FileSearchIcon::Warning)),
                        actions: Vec::new(),
                        target_type: FILE_SEARCH_TARGET_WARNING.into(),
                        user_arg_count: 0,
                        source_badge: None,
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 4,
                        title: "= 2025".into(),
                        subtitle: "1920 * 1080 / 1024".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::BuiltinPlugin(BuiltinPluginIcon::Calculator)),
                        actions: Vec::new(),
                        target_type: "Plugin".into(),
                        user_arg_count: 0,
                        source_badge: Some("计算器".into()),
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 5,
                        title: "翻译文本".into(),
                        subtitle: "将输入文本发送到翻译面板".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::BuiltinPlugin(BuiltinPluginIcon::Translator)),
                        actions: Vec::new(),
                        target_type: "Plugin".into(),
                        user_arg_count: 0,
                        source_badge: Some("翻译".into()),
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 6,
                        title: "打开网址".into(),
                        subtitle: "https://github.com/1gcat/Hare".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::BuiltinPlugin(BuiltinPluginIcon::UrlDetect)),
                        actions: Vec::new(),
                        target_type: "Plugin".into(),
                        user_arg_count: 0,
                        source_badge: Some("网址检测".into()),
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 7,
                        title: "打开路径".into(),
                        subtitle: "C:\\Workspace\\hare".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::BuiltinPlugin(BuiltinPluginIcon::PathDetect)),
                        actions: Vec::new(),
                        target_type: "Plugin".into(),
                        user_arg_count: 0,
                        source_badge: Some("路径检测".into()),
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 8,
                        title: "ipconfig".into(),
                        subtitle: "在命令提示符中运行".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::BuiltinPlugin(BuiltinPluginIcon::CmdRun)),
                        actions: Vec::new(),
                        target_type: "Command".into(),
                        user_arg_count: 0,
                        source_badge: None,
                        plugin_trigger: None,
                    },
                ];
                search.is_dark = false;
                search.palette = SearchPalette::from_settings(&appearance, false);
                cx.notify();
            });
            window.render_frame(cx);

            view.update(cx, |search, cx| {
                search.is_dark = true;
                search.palette = SearchPalette::from_settings(&appearance, true);
                cx.notify();
            });
            window.render_frame(cx);
        })
        .expect("render semantic icons in light and dark search palettes");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn stale_icon_updates_never_overwrite_file_search_semantic_icons_or_newer_queries(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::triggerable::file_search::{
            FILE_SEARCH_PLUGIN_ID, FILE_SEARCH_TARGET_STATUS,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::builtin_icons::BuiltinPluginIcon;
        use crate::host::{GpuiHost, HostEvent};
        use crate::search::model::{FileSearchIcon, Mode, SearchItem, SearchItemIcon};
        use crate::search::view::SearchView;
        use crate::theme::apply_global_theme;

        // 合法 1×1 PNG 的 data URL，确保 decode_icon 返回 Some(Image)。
        const TINY_PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-search-icon-race-test-{}-{}",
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
        state.set_host(host.clone());

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(640.), px(420.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| SearchView::new(state, host, None, window, cx)),
            )
        });
        let (window, view) = open_task.await.expect("open search window");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |search, cx| {
                search.mode = Mode::Search;
                search.candidate_generation = 7;
                search.query_seq = 12;
                search.list_plugin_id = Some(FILE_SEARCH_PLUGIN_ID.to_string());
                search.results = vec![
                    SearchItem {
                        id: 1,
                        title: "索引已就绪".into(),
                        subtitle: "3 卷 · 100,000 个条目".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::FileSearch(FileSearchIcon::Status)),
                        actions: Vec::new(),
                        target_type: FILE_SEARCH_TARGET_STATUS.into(),
                        user_arg_count: 0,
                        source_badge: None,
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 2,
                        title: "report.pdf".into(),
                        subtitle: "C:\\Docs\\report.pdf".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: None,
                        actions: Vec::new(),
                        target_type: "File".into(),
                        user_arg_count: 0,
                        source_badge: None,
                        plugin_trigger: None,
                    },
                    SearchItem {
                        id: 3,
                        title: "= 42".into(),
                        subtitle: "6 * 7".into(),
                        title_highlights: Vec::new(),
                        subtitle_highlights: Vec::new(),
                        icon: Some(SearchItemIcon::BuiltinPlugin(BuiltinPluginIcon::Calculator)),
                        actions: Vec::new(),
                        target_type: "Plugin".into(),
                        user_arg_count: 0,
                        source_badge: Some("计算器".into()),
                        plugin_trigger: None,
                    },
                ];

                // 1. 同 candidate_generation 的宿主静态补图事件在插件列表下必须忽略（避免 id 碰撞覆盖文件搜索行）。
                search.on_host_event(
                    HostEvent::IconUpdated {
                        candidate_generation: 7,
                        id: 1,
                        icon: TINY_PNG_DATA_URL.to_string(),
                    },
                    window,
                    cx,
                );
                search.on_host_event(
                    HostEvent::IconUpdated {
                        candidate_generation: 7,
                        id: 2,
                        icon: TINY_PNG_DATA_URL.to_string(),
                    },
                    window,
                    cx,
                );
                assert!(matches!(
                    search.results[0].icon,
                    Some(SearchItemIcon::FileSearch(FileSearchIcon::Status))
                ));
                assert!(search.results[1].icon.is_none());

                // 2. 过期 query_seq 的异步补图批次必须丢弃，不得写入当前列表。
                let decoded_png =
                    crate::search::model::decode_icon(TINY_PNG_DATA_URL).expect("decode tiny png");
                search.apply_query_icon_batch(11, vec![(2, decoded_png.clone())], cx);
                assert!(search.results[1].icon.is_none());

                // 3. 当前 query_seq 的补图批次可正常回填位图行，但依然不得覆盖语义矢量图标与内置插件矢量图标。
                search.apply_query_icon_batch(
                    12,
                    vec![
                        (1, decoded_png.clone()),
                        (2, decoded_png.clone()),
                        (3, decoded_png),
                    ],
                    cx,
                );
                assert!(matches!(
                    search.results[0].icon,
                    Some(SearchItemIcon::FileSearch(FileSearchIcon::Status))
                ));
                assert!(matches!(
                    search.results[1].icon,
                    Some(SearchItemIcon::Raster(_))
                ));
                assert!(matches!(
                    search.results[2].icon,
                    Some(SearchItemIcon::BuiltinPlugin(BuiltinPluginIcon::Calculator))
                ));

                // 4. 即使处于默认搜索（list_plugin_id == None），HostEvent::IconUpdated 也不得覆盖语义矢量图标与内置插件矢量图标。
                search.list_plugin_id = None;
                search.on_host_event(
                    HostEvent::IconUpdated {
                        candidate_generation: 7,
                        id: 1,
                        icon: TINY_PNG_DATA_URL.to_string(),
                    },
                    window,
                    cx,
                );
                search.on_host_event(
                    HostEvent::IconUpdated {
                        candidate_generation: 7,
                        id: 3,
                        icon: TINY_PNG_DATA_URL.to_string(),
                    },
                    window,
                    cx,
                );
                assert!(matches!(
                    search.results[0].icon,
                    Some(SearchItemIcon::FileSearch(FileSearchIcon::Status))
                ));
                assert!(matches!(
                    search.results[2].icon,
                    Some(SearchItemIcon::BuiltinPlugin(BuiltinPluginIcon::Calculator))
                ));
            });
        })
        .expect("verify icon update isolation");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn stale_query_generation_panel_switch_and_confirm_cancellation(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::core::session_state::{
            PluginIdentity, PluginPanelContent, PluginView as SessionPluginView, SessionStateEvent,
        };
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::PanelInteraction;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::GpuiHost;
        use crate::search::model::{Mode, QueryOutcome};
        use crate::search::view::SearchView;
        use crate::theme::apply_global_theme;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-search-h19-test-{}-{}",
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
        state.set_host(host.clone());

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(640.), px(420.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| SearchView::new(state, host, None, window, cx)),
            )
        });
        let (window, view) = open_task.await.expect("open search window");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |search, cx| {
                // 1. 挂起常规查询与热键唤醒占位任务，推送 SessionStateEvent::Plugin 切入面板。
                search.submit_query("abc".into(), false, false, window, cx);
                let before_seq = search.query_seq;
                assert!(search.query_task.is_some());
                search.wake_task = Some(cx.spawn(async move |_, _| {}));

                search.apply_session_state_event(
                    SessionStateEvent::Plugin {
                        generation: 5,
                        identity: PluginIdentity {
                            plugin_id: "calculator".into(),
                            view: SessionPluginView::Panel,
                            input_match: None,
                        },
                        interaction: PanelInteraction::default(),
                        panel_content: Some(Box::new(PluginPanelContent {
                            panel_type: "calculator".into(),
                            data: serde_json::json!({ "expression": "1+1", "result": "2" }),
                            actions: Vec::new(),
                        })),
                    },
                    window,
                    cx,
                );
                assert_eq!(search.mode, Mode::PluginPanel);
                assert_eq!(search.generation, 5);
                assert!(
                    search.query_seq > before_seq,
                    "切入插件面板必须递增 query_seq"
                );
                assert!(search.query_task.is_none(), "切入面板必须中止常规查询任务");
                assert!(
                    search.wake_task.is_some(),
                    "切入面板不得自取消独立的 wake_task"
                );

                // 2. 即使 seq 匹配当前 query_seq，代际落后（4 < 5）的查询结果也必须被丢弃，不得覆写面板。
                let current_seq = search.query_seq;
                search.apply_query_result(
                    current_seq,
                    Ok(QueryOutcome {
                        generation: 4,
                        candidate_generation: 0,
                        mode: Mode::Search,
                        results: Vec::new(),
                        inline: None,
                        panel: None,
                        pending_icons: Vec::new(),
                        deferred_icons: Vec::new(),
                        owner_plugin_id: None,
                        list_interaction: None,
                        list_input_match: None,
                        refresh_on_hotkey_change: false,
                    }),
                    window,
                    cx,
                );
                assert_eq!(
                    search.mode,
                    Mode::PluginPanel,
                    "过期代际的查询结果不得覆写更新的插件会话"
                );
                assert!(search.panel.is_some());

                // 3. reset_local 必须递增 confirm_seq 并中止在途 confirm_task 与 wake_task。
                let prev_confirm_seq = search.confirm_seq;
                search.confirm_in_flight = true;
                search.confirm_task = Some(cx.spawn(async move |_, _| {}));
                search.reset_local(window, cx);
                assert!(search.confirm_seq > prev_confirm_seq);
                assert!(search.confirm_task.is_none());
                assert!(!search.confirm_in_flight);
                assert!(search.wake_task.is_none());
            });
        })
        .expect("verify H-19 session/confirm isolation");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn readonly_info_rows_are_non_selectable_skipped_and_render_cleanly(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::triggerable::file_search::{
            FILE_SEARCH_PLUGIN_ID, FILE_SEARCH_TARGET_STATUS, FILE_SEARCH_TARGET_SYNTAX,
            FILE_SEARCH_TARGET_WARNING,
        };
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::config::appearance_settings::AppearanceSettings;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::GpuiHost;
        use crate::search::model::{
            ActionInfo, FileSearchIcon, Mode, QueryOutcome, SearchItem, SearchItemIcon,
        };
        use crate::search::view::SearchView;
        use crate::theme::{SearchPalette, apply_global_theme};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-search-readonly-row-test-{}-{}",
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
        state.set_host(host.clone());

        let state_for_init = state.clone();
        let host_for_init = host.clone();
        cx.update(move |cx| {
            gpui_kit::init(cx);
            apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(640.), px(420.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| SearchView::new(state, host, None, window, cx)),
            )
        });
        let (window, view) = open_task.await.expect("open search window");
        let appearance = AppearanceSettings::default();

        let make_outcome = |results: Vec<SearchItem>| QueryOutcome {
            generation: 1,
            candidate_generation: 1,
            mode: Mode::Search,
            results,
            inline: None,
            panel: None,
            pending_icons: Vec::new(),
            deferred_icons: Vec::new(),
            owner_plugin_id: Some(FILE_SEARCH_PLUGIN_ID.to_string()),
            list_interaction: None,
            list_input_match: None,
            refresh_on_hotkey_change: false,
        };

        cx.update_window(window, |_, window, cx| {
            // 1. 全只读引导列表（如输入 `f `）：无默认选中、上下键与点击均不落焦，明暗主题均可稳定渲染。
            view.update(cx, |search, cx| {
                let seq = search.query_seq;
                search.apply_query_result(
                    seq,
                    Ok(make_outcome(vec![
                        SearchItem {
                            id: 1,
                            title: "NTFS 索引已就绪 · 3 个卷 · 797,212 项".into(),
                            subtitle: "输入关键词开始全盘搜索，支持拼音与 Everything 语法".into(),
                            title_highlights: Vec::new(),
                            subtitle_highlights: Vec::new(),
                            icon: Some(SearchItemIcon::FileSearch(FileSearchIcon::Status)),
                            actions: Vec::new(),
                            target_type: FILE_SEARCH_TARGET_STATUS.into(),
                            user_arg_count: 0,
                            source_badge: None,
                            plugin_trigger: None,
                        },
                        SearchItem {
                            id: 2,
                            title: "常用搜索语法".into(),
                            subtitle: "*.rs  ·  ext:pdf  ·  size:>10mb  ·  dm:today  ·  path:src  ·  file:  ·  folder:".into(),
                            title_highlights: Vec::new(),
                            subtitle_highlights: Vec::new(),
                            icon: Some(SearchItemIcon::FileSearch(FileSearchIcon::Syntax)),
                            actions: Vec::new(),
                            target_type: FILE_SEARCH_TARGET_SYNTAX.into(),
                            user_arg_count: 0,
                            source_badge: None,
                            plugin_trigger: None,
                        },
                    ])),
                    window,
                    cx,
                );
                assert_eq!(search.selected, None);
                assert!(search.selected_item().is_none());

                search.select_next(cx);
                assert_eq!(search.selected, None);
                search.select_prev(cx);
                assert_eq!(search.selected, None);

                search.confirm_selected_row(0, window, cx);
                search.confirm_selected_row(1, window, cx);
                assert_eq!(search.selected, None);
            });
            window.render_frame(cx);

            // 2. 混合列表（2 条真实文件 + 末尾 1 条只读告警行）：上下键跳过告警行、点击告警行不抢焦，含浅/深双模分隔线渲染。
            view.update(cx, |search, cx| {
                let open_action = || {
                    vec![ActionInfo {
                        id: "open".into(),
                        label: "打开".into(),
                        is_default: true,
                        shortcut_key: "Enter".into(),
                        enters_session: false,
                        keep_window_open: false,
                    }]
                };
                let seq = search.query_seq;
                search.apply_query_result(
                    seq,
                    Ok(make_outcome(vec![
                        SearchItem {
                            id: 10,
                            title: "README.md".into(),
                            subtitle: "C:\\Work\\README.md".into(),
                            title_highlights: Vec::new(),
                            subtitle_highlights: Vec::new(),
                            icon: None,
                            actions: open_action(),
                            target_type: "File".into(),
                            user_arg_count: 0,
                            source_badge: None,
                            plugin_trigger: None,
                        },
                        SearchItem {
                            id: 11,
                            title: "Cargo.toml".into(),
                            subtitle: "C:\\Work\\Cargo.toml".into(),
                            title_highlights: Vec::new(),
                            subtitle_highlights: Vec::new(),
                            icon: None,
                            actions: open_action(),
                            target_type: "File".into(),
                            user_arg_count: 0,
                            source_badge: None,
                            plugin_trigger: None,
                        },
                        SearchItem {
                            id: 12,
                            title: "索引仍在构建或重扫中（结果可能不完整）".into(),
                            subtitle: "后台扫描完成后将恢复完整命中（当前已匹配 2 项）".into(),
                            title_highlights: Vec::new(),
                            subtitle_highlights: Vec::new(),
                            icon: Some(SearchItemIcon::FileSearch(FileSearchIcon::Warning)),
                            actions: Vec::new(),
                            target_type: FILE_SEARCH_TARGET_WARNING.into(),
                            user_arg_count: 0,
                            source_badge: None,
                            plugin_trigger: None,
                        },
                    ])),
                    window,
                    cx,
                );
                assert_eq!(search.selected, Some(0));

                search.select_next(cx);
                assert_eq!(search.selected, Some(1));
                search.select_next(cx);
                assert_eq!(
                    search.selected,
                    Some(0),
                    "向下导航必须跳过末尾只读告警行并回绕到首项"
                );
                search.select_prev(cx);
                assert_eq!(
                    search.selected,
                    Some(1),
                    "向上导航必须跳过末尾只读告警行并定位到最后一条可执行结果"
                );

                // 点击末尾只读告警行不得改变当前选中项。
                search.confirm_selected_row(2, window, cx);
                assert_eq!(search.selected, Some(1));

                search.is_dark = false;
                search.palette = SearchPalette::from_settings(&appearance, false);
                cx.notify();
            });
            window.render_frame(cx);

            view.update(cx, |search, cx| {
                search.is_dark = true;
                search.palette = SearchPalette::from_settings(&appearance, true);
                cx.notify();
            });
            window.render_frame(cx);
        })
        .expect("verify readonly info row selection, navigation, and rendering");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn search_results_uniform_list_reuses_layout_nodes_on_reorder_and_handles_duplicate_ids(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::GpuiHost;
        use crate::search::model::{ActionInfo, SearchItem};
        use crate::search::view::SearchView;
        use crate::theme::apply_global_theme;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-search-layout-stats-test-{}-{}",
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
                move |window, cx| {
                    cx.new(|cx| SearchView::new(state.clone(), host.clone(), None, window, cx))
                },
            )
        });
        let (window, view) = open_task.await.expect("open search window");

        let make_row = |id: u64, actionable: bool| SearchItem {
            id,
            title: format!("App {id}").into(),
            subtitle: format!("C:\\Apps\\app-{id}.exe").into(),
            title_highlights: Vec::new(),
            subtitle_highlights: Vec::new(),
            icon: None,
            actions: if actionable {
                vec![ActionInfo {
                    id: "open".into(),
                    label: "打开".into(),
                    is_default: true,
                    shortcut_key: String::new(),
                    enters_session: false,
                    keep_window_open: false,
                }]
            } else {
                Vec::new()
            },
            target_type: "Application".into(),
            user_arg_count: 0,
            source_badge: None,
            plugin_trigger: None,
        };

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |search, cx| {
                search.query = "app".into();
                search.results = (101_u64..=106).map(|id| make_row(id, true)).collect();
                search.selected = Some(0);
                cx.notify();
            });
            window.render_frame(cx);
            window.render_frame(cx);

            window.reset_layout_stats();

            view.update(cx, |search, cx| {
                search.results = [200_u64, 103, 101, 102, 104, 105, 106]
                    .into_iter()
                    .map(|id| make_row(id, true))
                    .collect();
                search.selected = Some(0);
                cx.notify();
            });
            window.render_frame(cx);

            let stats = window.layout_stats();
            assert!(
                stats.frames >= 1,
                "重排重绘后应至少完成 1 帧布局，实际 frames = {}",
                stats.frames
            );
            assert!(
                stats.nodes_reused > 0 && stats.nodes_reused > stats.nodes_created,
                "gpui-fast 增量布局在头插重排稳定域 ID 行时应主要复用既有行节点而非重建，实际 stats = {stats:?}"
            );

            // 模拟第三方插件或只读行返回重复 id == 0，确认消歧后稳定渲染不 panic。
            view.update(cx, |search, cx| {
                search.results = vec![
                    make_row(101, true),
                    make_row(0, false),
                    make_row(0, false),
                ];
                search.selected = Some(0);
                cx.notify();
            });
            window.render_frame(cx);
        })
        .expect("verify gpui-fast layout reuse and duplicate id safety");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
