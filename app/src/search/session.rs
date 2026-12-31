//! 搜索查询提交、确认分发、结果应用状态机与 `AbortOnDrop` 后台任务管理。

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{self, StreamExt as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{AppContext as _, Context, Entity, Image, Window};
use hare_core::core::app_command::BuiltinCommandTarget;
use hare_core::core::host::Host as _;
use hare_core::core::session_state::{
    HostView, PluginView as SessionPluginView, SessionStateEvent,
};
use hare_core::plugin_framework::{ConfirmOutcome, ConfirmRequest, RoutedConfirm};
use hare_core::runtime;
use hare_core::state::app_state::AppState;
use hare_core::utils::trace_id::generate_trace_id;
use hare_plugin_api::host::{CacheLevel, PluginHandle};
use hare_plugin_api::plugin::ListItem;
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    PanelInteraction, PanelQueryTrigger, PluginHost as _, Query, QueryResponse, TargetType,
};
use tokio::sync::{mpsc, oneshot};

use super::model::{
    ActionInfo, InlineState, Mode, PanelInputMatch, PanelState, ParamField, ParamState,
    QueryOutcome, SearchItem, SearchItemIcon, decode_image_bytes, first_actionable_index,
    parse_inline_args, resolve_builtin_command_icon, resolve_builtin_plugin_icon,
    resolve_file_search_icon,
};
use super::view::{SearchView, tr};
use crate::image_cache::BoundedImageRegistry;

/// 单次查询后台异步补图的最大并发数。
const ICON_FETCH_CONCURRENCY: usize = 8;

/// 异步补图结果合并推送到 UI 的最大单批条数。
const ICON_BATCH_MAX_SIZE: usize = 8;

/// 异步补图结果合并推送的时间窗口（约一帧 16ms）。
const ICON_BATCH_WINDOW: Duration = Duration::from_millis(16);

/// 行内插件输入变化后的查询调度方式（仅本模块与单元测试使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelInputDispatch {
    /// 立即向后端发起查询（不标记 `panel_query_dirty`）。
    Immediate,
    /// 按指定防抖毫秒数延迟发起查询（期间 `panel_query_dirty` 为 true）。
    Debounce(u64),
    /// 仅记录本地查询并标脏，等待用户按下 Enter 确认后再发起查询。
    WaitForEnter,
}

/// Tokio 后台任务中止守卫：Drop 时自动中止尚未完成的内核心态任务。
///
/// 仅限 `BackendTask` 使用，用于在 GPUI `Task<()>` 被新输入覆盖或丢弃时取消后端协程。
struct AbortOnDrop(
    /// 可选 Tokio 任务中止句柄；已完成时置为 `None` 以避免多余中止。
    Option<tokio::task::AbortHandle>,
);

impl AbortOnDrop {
    /// 解除守卫：后端任务已完成并返回结果时调用，避免多余 abort。
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// 包装全局 Tokio runtime 上运行的内核调用结果，持有 [`AbortOnDrop`] 守卫。
///
/// 当调用方（如 `self.query_task`）丢弃该 future 时，底层 Tokio 任务被立即中止，
/// 从而自动取消下游 `RemoteComponent` RPC 并向插件发送 `$/cancelRequest`。
pub(super) struct BackendTask<T> {
    /// 接收后台任务计算结果的一次性通道。
    receiver: oneshot::Receiver<T>,
    /// 绑定对应 Tokio 任务的 Drop 中止守卫。
    abort_on_drop: AbortOnDrop,
}

impl<T> Future for BackendTask<T> {
    type Output = Result<T, String>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match std::pin::Pin::new(&mut self.receiver).poll(cx) {
            std::task::Poll::Ready(Ok(value)) => {
                self.abort_on_drop.disarm();
                std::task::Poll::Ready(Ok(value))
            }
            std::task::Poll::Ready(Err(_)) => {
                self.abort_on_drop.disarm();
                std::task::Poll::Ready(Err("后台内核任务已终止".to_string()))
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// 强类型 `SessionStateEvent` 到搜索视图状态的映射结果（仅本模块与单元测试使用）。
enum SessionStateProjection {
    /// 宿主结束会话（`HostView::None`）：重置本地视图状态。
    ResetLocal {
        /// 会话代际。
        generation: u64,
    },
    /// 其他宿主会话态：仅更新代际。
    HostUpdate {
        /// 会话代际。
        generation: u64,
    },
    /// 插件会话态：更新交互契约、输入匹配模型以及可选的唤醒面板载荷。
    Plugin {
        /// 会话代际。
        generation: u64,
        /// 插件交互契约。
        interaction: PanelInteraction,
        /// 输入匹配模型（关键字或锁定模式）。
        input_match: Option<PanelInputMatch>,
        /// 目标搜索视图形态。
        mode: Mode,
        /// 可选的唤醒面板内容；`None` 表示仅更新交互契约与匹配模型。
        panel: Option<Box<PanelState>>,
    },
}

impl SearchView {
    /// 输入框文本变化后的查询入口。
    pub(super) fn on_input_changed(
        &mut self,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.mode, Mode::InlineParam | Mode::ParamPanel) {
            return;
        }
        let raw = input.read(cx).value().to_string();
        let collapsed_update_strip = if !raw.is_empty() && self.update_strip_expanded {
            self.update_strip_expanded = false;
            true
        } else {
            false
        };
        let is_paste = detect_paste_input(&self.query, &raw);
        if should_keep_panel_interaction(self.mode, self.list_plugin_id.as_deref())
            && self.input_belongs_to_panel(&raw)
        {
            if collapsed_update_strip {
                self.resize(window);
            }
            match panel_input_dispatch(self.panel_interaction.as_ref()) {
                PanelInputDispatch::WaitForEnter => {
                    self.query = raw;
                    self.query_seq = self.query_seq.wrapping_add(1);
                    self.query_task = None;
                    self.confirm_in_flight = false;
                    self.panel_query_dirty = true;
                    self.panel_debounce_task = None;
                    cx.notify();
                    return;
                }
                PanelInputDispatch::Debounce(debounce_ms) => {
                    self.query = raw.clone();
                    self.query_seq = self.query_seq.wrapping_add(1);
                    self.query_task = None;
                    self.clear_icon_tasks();
                    self.confirm_in_flight = false;
                    self.panel_query_dirty = true;
                    let delay = Duration::from_millis(debounce_ms);
                    self.panel_debounce_task = Some(cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor().timer(delay).await;
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.panel_debounce_task = None;
                            this.submit_query(raw, false, is_paste, window, cx);
                        });
                    }));
                    cx.notify();
                    return;
                }
                PanelInputDispatch::Immediate => {}
            }
        }
        self.panel_debounce_task = None;
        self.panel_query_dirty = false;
        self.submit_query(raw, false, is_paste, window, cx);
    }

    /// 判断输入文本是否仍归属当前插件面板（用于决定是否应用防抖或 OnEnter 拦截）。
    /// 参数：raw - 搜索框当前原文。
    /// 返回：无本地谓词或谓词命中时返回 true；明确脱离面板触发条件时返回 false。
    fn input_belongs_to_panel(&self, raw: &str) -> bool {
        self.panel_input_match
            .as_ref()
            .is_none_or(|matcher| matcher.matches(raw))
    }

    /// 发起一次 UI 查询并丢弃过期响应。
    /// 参数：raw - 原始查询文本；confirm - 是否用户确认发起；is_paste - 是否由整段粘贴触发。
    pub(super) fn submit_query(
        &mut self,
        raw: String,
        confirm: bool,
        is_paste: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.query = raw.clone();
        self.query_seq = self.query_seq.wrapping_add(1);
        let seq = self.query_seq;
        self.clear_icon_tasks();
        self.status = None;
        self.confirm_in_flight = confirm;
        if raw.is_empty()
            && !self.home_enabled
            && !matches!(self.panel_input_match, Some(PanelInputMatch::Locked { .. }))
        {
            self.results.clear();
            self.selected = None;
            self.selected_action = 0;
            self.reset_results_scroll();
        }
        self.resize(window);
        cx.notify();

        let state = self.state.clone();
        let eager_icon_limit = self.metrics.max_visible_results.saturating_add(4);
        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = run_on_backend(query_backend(
                state,
                raw,
                confirm,
                is_paste,
                eager_icon_limit,
            ))
            .await
            .unwrap_or_else(Err);
            let _ = this.update_in(cx, |this, window, cx| {
                this.apply_query_result(seq, outcome, window, cx);
            });
        });
        self.query_task = Some(task);
        // 若当前已挂载第三方脚本面板，同步推送 loading=true 快照并通知脚本重绘。
        if self
            .panel
            .as_ref()
            .is_some_and(|panel| panel.panel_type.starts_with("third-party:"))
        {
            self.sync_plugin_view(window, cx);
        }
    }

    /// 应用后台查询结果。
    pub(super) fn apply_query_result(
        &mut self,
        seq: u64,
        outcome: Result<QueryOutcome, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if seq != self.query_seq {
            return;
        }
        self.query_task = None;
        match outcome {
            Ok(outcome) => {
                if outcome.generation < self.generation {
                    tracing::debug!(
                        outcome_gen = outcome.generation,
                        current_gen = self.generation,
                        "丢弃过期代际的查询结果"
                    );
                    return;
                }
                self.confirm_in_flight = false;
                self.generation = self.generation.max(outcome.generation);
                self.candidate_generation =
                    self.candidate_generation.max(outcome.candidate_generation);
                self.mode = outcome.mode;
                self.results = outcome.results;
                self.inline = outcome.inline;
                self.panel = outcome.panel;
                self.list_plugin_id = outcome.owner_plugin_id;
                self.list_refresh_on_hotkey_change = outcome.refresh_on_hotkey_change;
                self.panel_query_dirty = false;
                if self.list_plugin_id.is_some() {
                    self.panel_interaction = outcome.list_interaction;
                    if !matches!(self.panel_input_match, Some(PanelInputMatch::Locked { .. })) {
                        self.panel_input_match = outcome.list_input_match;
                    }
                } else if matches!(self.mode, Mode::PluginPanel | Mode::PluginImmersive) {
                    if let Some(interaction) = outcome.list_interaction {
                        self.panel_interaction = Some(interaction);
                    }
                    if !matches!(self.panel_input_match, Some(PanelInputMatch::Locked { .. }))
                        && let Some(input_match) = outcome.list_input_match
                    {
                        self.panel_input_match = Some(input_match);
                    }
                } else if !should_keep_panel_interaction(self.mode, self.list_plugin_id.as_deref())
                {
                    self.panel_interaction = None;
                    self.panel_input_match = None;
                    self.panel_debounce_task = None;
                }
                let dropped_sub_focus =
                    self.params.is_some() || self.exclude.is_some() || self.plugin_view.is_some();
                self.params = None;
                self.exclude = None;
                self.selected = first_actionable_index(&self.results);
                self.selected_action = 0;
                self.reset_results_scroll();
                self.sync_plugin_view(window, cx);
                if self.mode == Mode::InlineParam {
                    self.query.clear();
                    self.set_input_text("", window, cx);
                    self.focus_input(window, cx);
                } else if dropped_sub_focus && self.plugin_view.is_none() {
                    self.ensure_valid_focus(window, cx);
                }
                self.clear_icon_tasks();
                for item in &self.results {
                    if let Some(image) = item.icon.as_ref().and_then(SearchItemIcon::raster_image) {
                        BoundedImageRegistry::register_icon(Arc::clone(image), cx);
                    }
                }
                self.deferred_icons = outcome.deferred_icons.into_iter().collect();
                if !outcome.pending_icons.is_empty() {
                    let core = self.state.get_core_handle();
                    let pending_icons = outcome.pending_icons;
                    let (batch_tx, mut batch_rx) = mpsc::unbounded_channel();
                    let handle = runtime::spawn(async move {
                        fetch_icon_batches(core, pending_icons, batch_tx).await;
                    });
                    let abort_handle = handle.abort_handle();
                    self.icon_task = Some(cx.spawn(async move |this, cx| {
                        let _abort_guard = AbortOnDrop(Some(abort_handle));
                        while let Some(batch) = batch_rx.recv().await {
                            if this
                                .update(cx, |this, cx| {
                                    this.apply_query_icon_batch(seq, batch, cx);
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    }));
                }
            }
            Err(error) => {
                self.confirm_in_flight = false;
                tracing::warn!("查询失败: {error}");
                self.status = Some(error);
            }
        }
        self.resize(window);
        cx.notify();
    }

    /// 应用确认结果：进入参数面板则建立字段；执行完成的窗口隐藏由调用方负责。
    pub(super) fn apply_confirm_result(
        &mut self,
        outcome: Result<RoutedConfirm, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            Ok(routed) => {
                self.generation = self.generation.max(routed.generation);
                self.candidate_generation = self.candidate_generation.max(
                    self.state
                        .get_session_dispatcher()
                        .get_candidates_generation(),
                );
                match routed.outcome {
                    ConfirmOutcome::Executed => {}
                    ConfirmOutcome::EnterParamPanel {
                        candidate_id,
                        user_arg_count,
                    } => {
                        let title = self
                            .selected_item()
                            .map(|item| item.title.to_string())
                            .unwrap_or_default();
                        let mut fields = Vec::with_capacity(user_arg_count);
                        let mut subscriptions = Vec::with_capacity(user_arg_count);
                        for index in 0..user_arg_count {
                            let label = tr(&self.state, "search.paramLabel")
                                .replace("{n}", &(index + 1).to_string());
                            let placeholder = tr(&self.state, "search.paramPlaceholder")
                                .replace("{n}", &(index + 1).to_string());
                            let input =
                                cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
                            let sub = cx.subscribe_in(
                                &input,
                                window,
                                move |this, _input, event, _window, cx| {
                                    if matches!(event, InputEvent::Change)
                                        && let Some(params) = this.params.as_mut()
                                        && params.invalid
                                    {
                                        params.invalid = false;
                                        cx.notify();
                                    }
                                },
                            );
                            subscriptions.push(sub);
                            fields.push(ParamField { label, input });
                        }
                        // 进入参数面板后使此前在途查询与面板防抖任务立即失效，防止慢响应覆写参数态。
                        self.query_seq = self.query_seq.wrapping_add(1);
                        self.query_task = None;
                        self.panel_debounce_task = None;
                        self.panel_query_dirty = false;
                        self.mode = Mode::ParamPanel;
                        self.params = Some(ParamState {
                            candidate_id,
                            candidate_title: title,
                            fields,
                            _subscriptions: subscriptions,
                            focused: 0,
                            invalid: false,
                        });
                        self.focus_param_field(window, cx);
                        self.resize(window);
                    }
                    ConfirmOutcome::EnteredPluginSession {
                        plugin_id,
                        plugin_name,
                        dispatch_initial_query,
                        initial_input,
                        auto_confirm,
                        panel_type,
                        interaction,
                        input_match,
                        initial_panel_data,
                        refresh_on_hotkey_change,
                    } => {
                        if dispatch_initial_query {
                            // Inline 两阶段即时锁入：0ms 挂载胶囊与后端策略提供的占位面板并异步派发首次查询。
                            self.panel_interaction = Some(*interaction);
                            self.panel_input_match = input_match
                                .map(PanelInputMatch::from)
                                .or(Some(PanelInputMatch::Locked { plugin_name }));
                            self.mode = Mode::PluginPanel;
                            self.panel = Some(PanelState {
                                panel_type,
                                data: initial_panel_data
                                    .map(|value| *value)
                                    .unwrap_or(serde_json::Value::Null),
                                actions: Vec::new(),
                                plugin_id: Some(plugin_id),
                            });
                            self.list_plugin_id = None;
                            self.list_refresh_on_hotkey_change = refresh_on_hotkey_change;
                            self.panel_query_dirty = false;
                            self.panel_debounce_task = None;
                            self.clear_icon_tasks();
                            self.results.clear();
                            self.selected = None;
                            self.selected_action = 0;
                            self.reset_results_scroll();
                            self.params = None;
                            self.exclude = None;
                            self.query = initial_input.clone();
                            self.set_input_text(&initial_input, window, cx);
                            self.focus_input(window, cx);
                            self.submit_query(initial_input, auto_confirm, false, window, cx);
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!("确认失败: {error}");
                self.status = Some(error.clone());
                self.host.notify("Hare", &format!("执行失败: {error}"));
            }
        }
        cx.notify();
    }

    /// 触发确认执行。
    pub(super) fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirm_in_flight {
            return;
        }
        match self.mode {
            Mode::Search => self.confirm_search(false, window, cx),
            Mode::InlineParam => self.confirm_inline(window, cx),
            Mode::ParamPanel => self.confirm_param(window, cx),
            Mode::PluginPanel | Mode::PluginImmersive => self.confirm_panel(window, cx),
        }
    }

    /// 鼠标显式左键点击可执行候选行时直接执行该行，跳过键盘 Enter 的脏查询刷新拦截；只读信息行点击直接忽略。
    /// 参数：index - 被点击候选的下标；window/cx - GPUI 上下文。
    /// 返回：无。
    pub(super) fn confirm_selected_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.confirm_in_flight
            || !self
                .results
                .get(index)
                .is_some_and(SearchItem::is_actionable)
        {
            return;
        }
        self.selected = Some(index);
        self.selected_action = 0;
        self.confirm_search(true, window, cx);
    }

    /// 普通搜索结果确认；键盘确认且行内插件存在未提交输入时先刷新查询（即使当前已有旧结果）。
    /// 参数：direct_row_click - true 表示显式点击某一行；false 表示键盘确认。
    /// 返回：无。
    fn confirm_search(
        &mut self,
        direct_row_click: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if should_flush_dirty_inline_list_on_enter(
            self.list_plugin_id.as_deref(),
            self.panel_query_dirty,
            direct_row_click,
        ) {
            self.panel_debounce_task = None;
            self.panel_query_dirty = false;
            self.confirm_in_flight = true;
            self.submit_query(self.query.clone(), true, false, window, cx);
            return;
        }
        let Some(item) = self.selected_item() else {
            return;
        };
        let Some(action) = item.selected_action(self.selected_action) else {
            return;
        };
        let action_id = action.id.clone();
        let keep_visible = if item.plugin_trigger.is_some() {
            action.enters_session || action.keep_window_open
        } else {
            item.user_arg_count > 0
                || item.target_type == "Plugin"
                || action.enters_session
                || action.keep_window_open
        };
        let payload = if let Some(trigger) = item.plugin_trigger.as_ref() {
            ConfirmRequest::PluginTrigger {
                plugin_id: trigger.plugin_id.clone(),
                rule_id: trigger.rule_id.clone(),
                action_id,
                raw_query: self.query.clone(),
                generation: self.generation,
            }
        } else {
            ConfirmRequest::Candidate {
                candidate_id: item.id,
                action_id,
                query_text: self.query.clone(),
                user_args: Vec::new(),
                generation: self.generation,
                candidate_generation: self.candidate_generation,
            }
        };

        self.dispatch_confirm(payload, !keep_visible, window, cx);
    }

    /// 作废并中止当前在途确认任务（重置本地态或退出子模式时调用）。
    /// 返回：无。
    pub(super) fn cancel_confirm_task(&mut self) {
        self.confirm_seq = self.confirm_seq.wrapping_add(1);
        self.confirm_task = None;
        self.confirm_in_flight = false;
    }

    /// 派发一次确认请求，按是否立即隐藏窗口走两条独立生命周期路径。
    ///
    /// - `hide_immediately == true`（执行并收起搜索窗）：先置 `self.active = false` 阻止自身隐藏触发的
    ///   `on_deactivated` 抢先重置后端会话，再立即隐藏窗口并清空本地状态，最后通过脱离视图生命周期的
    ///   `runtime::spawn` 在后台完成 `route_confirm` 与条件复位（Wayland 销毁窗口不会中止执行，
    ///   失败时仅发系统通知而不向隐藏搜索框写入残留红字）。
    /// - `hide_immediately == false`（保持窗口可见）：置 `confirm_in_flight = true` 并将结果回传
    ///   `apply_confirm_result` 以更新参数面板、插件会话或可见错误状态。
    ///
    /// 参数：`payload` - 确认请求；`hide_immediately` - 是否先隐藏窗口再执行；`window`/`cx` - GPUI 上下文。
    /// 返回：无。
    fn dispatch_confirm(
        &mut self,
        payload: ConfirmRequest,
        hide_immediately: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_seq = self.confirm_seq.wrapping_add(1);
        let seq = self.confirm_seq;
        if hide_immediately {
            let request_generation = payload.generation();
            let pre_query_revision = self.state.get_session_dispatcher().current_query_revision();
            self.active = false;
            self.hide_and_blur(window, cx);
            self.reset_local(window, cx);
            let state = self.state.clone();
            let host = self.host.clone();
            runtime::spawn(async move {
                let _ = confirm_hidden_backend(
                    state,
                    move || host.is_main_window_visible_flag(),
                    payload,
                    request_generation,
                    pre_query_revision,
                )
                .await;
            });
            return;
        }
        self.confirm_in_flight = true;
        let state = self.state.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = run_on_backend(confirm_backend(state, payload))
                .await
                .unwrap_or_else(Err);
            let _ = this.update_in(cx, |this, window, cx| {
                if seq != this.confirm_seq {
                    return;
                }
                this.confirm_task = None;
                this.confirm_in_flight = false;
                this.apply_confirm_result(outcome, window, cx);
            });
        });
        self.confirm_task = Some(task);
    }

    /// 行内参数确认。
    fn confirm_inline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(inline) = self.inline.clone() else {
            return;
        };
        let args = parse_inline_args(self.input.read(cx).value().as_ref());
        if args.len() < inline.user_arg_count {
            self.status = Some(
                tr(&self.state, "search.paramCountHint")
                    .replace("{n}", &inline.user_arg_count.to_string()),
            );
            cx.notify();
            return;
        }
        let payload = ConfirmRequest::Candidate {
            candidate_id: inline.candidate_id,
            action_id: "execute".to_string(),
            query_text: inline.trigger_keyword,
            user_args: args,
            generation: self.generation,
            candidate_generation: self.candidate_generation,
        };
        self.dispatch_confirm(payload, true, window, cx);
    }

    /// 参数面板确认：末字段提交，否则聚焦下一字段。
    pub(super) fn confirm_param(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(params) = self.params.as_mut() else {
            return;
        };
        if params.focused + 1 < params.fields.len() {
            params.focused += 1;
            self.focus_param_field(window, cx);
            cx.notify();
            return;
        }
        let values: Vec<String> = params
            .fields
            .iter()
            .map(|field| field.input.read(cx).value().to_string())
            .collect();
        let first_empty = values.iter().position(|value| value.trim().is_empty());
        if let Some(index) = first_empty {
            params.focused = index;
            params.invalid = true;
            self.focus_param_field(window, cx);
            cx.notify();
            return;
        }
        let candidate_id = params.candidate_id;
        let payload = ConfirmRequest::Candidate {
            candidate_id,
            action_id: "execute".to_string(),
            query_text: self.query.clone(),
            user_args: values,
            generation: self.generation,
            candidate_generation: self.candidate_generation,
        };
        self.dispatch_confirm(payload, true, window, cx);
    }

    /// 插件面板确认：输入待确认或无动作时发起确认查询，否则执行选中/默认动作。
    pub(super) fn confirm_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.panel.as_ref() else {
            return;
        };
        self.panel_debounce_task = None;
        if self.panel_query_dirty {
            self.panel_query_dirty = false;
            self.confirm_in_flight = true;
            self.submit_query(self.query.clone(), true, false, window, cx);
            return;
        }
        let action = panel
            .actions
            .get(
                self.selected_action
                    .min(panel.actions.len().saturating_sub(1)),
            )
            .or_else(|| panel.actions.iter().find(|action| action.is_default))
            .map(|action| action.id.clone());
        if let Some(action_id) = action {
            self.confirm_panel_action(action_id, window, cx);
        } else {
            self.confirm_in_flight = true;
            self.submit_query(self.query.clone(), true, false, window, cx);
        }
    }

    /// 发送插件自定义面板动作（`ConfirmRequest::PluginAction`），不自动隐藏搜索窗口。
    /// 参数：action - 插件动作 id；args - 自定义参数 JSON；window/cx - GPUI 上下文。
    /// 返回：无。
    pub(super) fn send_plugin_custom_action(
        &mut self,
        action: String,
        args: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(plugin_id) = self
            .panel
            .as_ref()
            .and_then(|panel| panel.plugin_id.clone())
        else {
            return;
        };
        if self.confirm_in_flight {
            return;
        }
        let payload = ConfirmRequest::PluginAction {
            plugin_id,
            action,
            args,
            generation: self.generation,
        };
        self.dispatch_confirm(payload, false, window, cx);
    }

    /// 退出插件面板并复位前后端插件会话。
    /// 参数：window/cx - GPUI 上下文。
    /// 返回：无。
    pub(super) fn exit_plugin_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_confirm_task();
        self.wake_seq = self.wake_seq.wrapping_add(1);
        self.wake_task = None;
        self.release_panel_script_view();
        self.mode = Mode::Search;
        self.panel = None;
        self.list_plugin_id = None;
        self.list_refresh_on_hotkey_change = false;
        self.panel_interaction = None;
        self.panel_input_match = None;
        self.panel_query_dirty = false;
        self.panel_debounce_task = None;
        self.state.get_session_dispatcher().reset_session(true);
        self.query.clear();
        self.set_input_text("", window, cx);
        self.submit_query(String::new(), false, false, window, cx);
        self.focus_input(window, cx);
    }

    /// 退出行内参数模式，恢复到触发词搜索。
    pub(super) fn exit_inline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_confirm_task();
        let trigger = self
            .inline
            .take()
            .map(|inline| inline.trigger_keyword)
            .unwrap_or_default();
        self.mode = Mode::Search;
        self.set_input_text(&trigger, window, cx);
        self.submit_query(trigger, false, false, window, cx);
        self.focus_input(window, cx);
    }

    /// 退出参数面板，回到空查询。
    pub(super) fn exit_param(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_confirm_task();
        self.params = None;
        self.mode = Mode::Search;
        self.set_input_text("", window, cx);
        self.submit_query(String::new(), false, false, window, cx);
        self.focus_input(window, cx);
    }

    /// 通过动作 ID 执行当前插件面板动作。
    pub(super) fn confirm_panel_action(
        &mut self,
        action_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.confirm_in_flight {
            return;
        }
        let Some(panel) = self.panel.as_ref() else {
            return;
        };
        let keep_visible = panel
            .actions
            .iter()
            .find(|action| action.id == action_id)
            .is_some_and(|action| action.enters_session || action.keep_window_open);
        let payload = ConfirmRequest::Candidate {
            candidate_id: 0,
            action_id,
            query_text: self.query.clone(),
            user_args: Vec::new(),
            generation: self.generation,
            candidate_generation: self.candidate_generation,
        };
        self.dispatch_confirm(payload, !keep_visible, window, cx);
        if keep_visible {
            if self
                .panel
                .as_ref()
                .is_some_and(|panel| panel.panel_type.starts_with("third-party:"))
            {
                self.sync_plugin_view(window, cx);
            }
            cx.notify();
        }
    }

    /// 通过动作 ID 执行当前候选；若有确认任务仍在途则直接忽略防止重入。
    /// 参数：action_id - 目标动作 ID；window/cx - GPUI 上下文。
    /// 返回：无。
    pub(super) fn confirm_with_action(
        &mut self,
        action_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.confirm_in_flight {
            return;
        }
        let Some(item) = self.selected_item() else {
            return;
        };
        let action = item.actions.iter().find(|action| action.id == action_id);
        let keep_visible = if item.plugin_trigger.is_some() {
            action.is_some_and(|a| a.enters_session || a.keep_window_open)
        } else {
            item.user_arg_count > 0
                || item.target_type == "Plugin"
                || action.is_some_and(|a| a.enters_session || a.keep_window_open)
        };
        let payload = if let Some(trigger) = item.plugin_trigger.as_ref() {
            ConfirmRequest::PluginTrigger {
                plugin_id: trigger.plugin_id.clone(),
                rule_id: trigger.rule_id.clone(),
                action_id,
                raw_query: self.query.clone(),
                generation: self.generation,
            }
        } else {
            ConfirmRequest::Candidate {
                candidate_id: item.id,
                action_id,
                query_text: self.query.clone(),
                user_args: Vec::new(),
                generation: self.generation,
                candidate_generation: self.candidate_generation,
            }
        };
        self.dispatch_confirm(payload, !keep_visible, window, cx);
    }

    /// 判断当前插件面板是否处于异步加载态（第三方面板按在途状态判定；内置面板由后端策略驱动）。
    /// 返回：存在有效在途查询或确认请求且策略允许显示加载态时返回 `true`。
    pub(super) fn panel_loading(&self) -> bool {
        let Some(panel) = self.panel.as_ref() else {
            return false;
        };
        if panel.panel_type.starts_with("third-party:") {
            return self.query_task.is_some() || self.confirm_in_flight;
        }
        if !is_panel_query_in_flight(
            self.query_task.is_some(),
            self.confirm_in_flight,
            self.panel_interaction.as_ref(),
        ) {
            return false;
        }
        panel.plugin_id.as_deref().is_some_and(|plugin_id| {
            self.state
                .get_session_dispatcher()
                .should_show_panel_loading(plugin_id, &self.query)
        })
    }

    /// 取消在途首屏与滚动延迟补图任务，并清空待补图与在途去重集合。
    pub(super) fn clear_icon_tasks(&mut self) {
        self.icon_task = None;
        self.lazy_icon_task = None;
        self.deferred_icons.clear();
        self.queued_lazy_icons.clear();
        self.lazy_icons_in_flight.clear();
        self.lazy_icon_flush_scheduled = false;
    }

    /// 从延迟补图队列中取出当前可见 `range` 内尚未拉取的图标请求。
    ///
    /// 参数：`range` - `uniform_list` 本帧渲染的行下标区间。
    /// 返回：若需在渲染结束后调度一次 `flush_lazy_icons` 返回 `true`，否则返回 `false`。
    pub(super) fn take_deferred_icons_for_range(&mut self, range: &std::ops::Range<usize>) -> bool {
        if self.deferred_icons.is_empty() {
            return false;
        }
        let mut added = false;
        for index in range.clone() {
            let Some(item) = self.results.get(index) else {
                continue;
            };
            if item.icon.is_some() || self.lazy_icons_in_flight.contains(&item.id) {
                continue;
            }
            if let Some(request) = self.deferred_icons.remove(&item.id) {
                self.queued_lazy_icons.push((item.id, request));
                added = true;
            }
        }
        if added && !self.lazy_icon_flush_scheduled {
            self.lazy_icon_flush_scheduled = true;
            return true;
        }
        false
    }

    /// 消费已入队的延迟补图请求并以单飞任务在后台拉取，完成后自动续拉队列中新增的可见行。
    pub(super) fn flush_lazy_icons(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.lazy_icon_flush_scheduled = false;
        if self.lazy_icon_task.is_some() || self.queued_lazy_icons.is_empty() {
            return;
        }
        let seq = self.query_seq;
        let pending_icons = std::mem::take(&mut self.queued_lazy_icons);
        for &(id, _) in &pending_icons {
            self.lazy_icons_in_flight.insert(id);
        }
        let core = self.state.get_core_handle();
        let (batch_tx, mut batch_rx) = mpsc::unbounded_channel();
        let handle = runtime::spawn(async move {
            fetch_icon_batches(core, pending_icons, batch_tx).await;
        });
        let abort_handle = handle.abort_handle();
        self.lazy_icon_task = Some(cx.spawn_in(window, async move |this, cx| {
            let _abort_guard = AbortOnDrop(Some(abort_handle));
            while let Some(batch) = batch_rx.recv().await {
                if this
                    .update_in(cx, |this, _window, cx| {
                        this.apply_query_icon_batch(seq, batch, cx);
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if this.query_seq != seq {
                    return;
                }
                this.lazy_icon_task = None;
                this.flush_lazy_icons(window, cx);
            });
        }));
    }

    /// 清空所有本地会话状态与输入。
    pub(super) fn reset_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_drag_state();
        self.bounds_save_task = None;
        self.query_seq = self.query_seq.wrapping_add(1);
        self.query_task = None;
        self.clear_icon_tasks();
        self.cancel_confirm_task();
        self.wake_seq = self.wake_seq.wrapping_add(1);
        self.wake_task = None;
        self.query.clear();
        self.results.clear();
        self.selected = None;
        self.selected_action = 0;
        self.reset_results_scroll();
        self.release_panel_script_view();
        self.mode = Mode::Search;
        self.inline = None;
        self.params = None;
        self.panel = None;
        self.list_plugin_id = None;
        self.list_refresh_on_hotkey_change = false;
        self.panel_interaction = None;
        self.panel_input_match = None;
        self.panel_query_dirty = false;
        self.panel_debounce_task = None;
        self.exclude = None;
        self.status = None;
        self.update_strip_expanded = false;
        self.set_input_text("", window, cx);
        if self.host.is_main_window_visible() && window.is_window_active() {
            self.focus_input(window, cx);
        }
        self.resize(window);
        cx.notify();
    }

    /// 应用后端推送的强类型 `SessionStateEvent` 并同步视图状态。
    /// 参数：`event` - 强类型会话状态事件；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn apply_session_state_event(
        &mut self,
        event: SessionStateEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match project_session_state(event, |key| tr(&self.state, key)) {
            SessionStateProjection::ResetLocal { generation } => {
                if generation < self.generation {
                    return;
                }
                self.generation = self.generation.max(generation);
                let has_overlay_or_plugin = self.panel.is_some()
                    || self.params.is_some()
                    || self.inline.is_some()
                    || self.list_plugin_id.is_some()
                    || self.panel_input_match.is_some();
                if should_ignore_host_none_reset_while_typing(
                    self.mode,
                    has_overlay_or_plugin,
                    &self.query,
                ) {
                    return;
                }
                self.reset_local(window, cx);
            }
            SessionStateProjection::HostUpdate { generation } => {
                self.generation = self.generation.max(generation);
            }
            SessionStateProjection::Plugin {
                generation,
                interaction,
                input_match,
                mode,
                panel,
            } => {
                if generation < self.generation {
                    return;
                }
                self.generation = self.generation.max(generation);
                self.panel_interaction = Some(interaction);
                self.panel_input_match = input_match;
                if let Some(panel) = panel {
                    // 切入插件面板时立即作废并中止任何常规在途搜索查询，防止慢响应覆写面板；
                    // `wake_task` 保持独立，避免唤醒过程中推送的 `SessionStateEvent::Plugin` 自取消。
                    self.query_seq = self.query_seq.wrapping_add(1);
                    self.query_task = None;
                    self.clear_icon_tasks();
                    self.mode = mode;
                    self.panel = Some(*panel);
                    self.list_plugin_id = None;
                    self.list_refresh_on_hotkey_change = false;
                    self.panel_query_dirty = false;
                    self.panel_debounce_task = None;
                    self.results.clear();
                    self.query.clear();
                    self.set_input_text("", window, cx);
                    self.selected = None;
                    self.selected_action = 0;
                    self.reset_results_scroll();
                    self.sync_plugin_view(window, cx);
                    if self.mode == Mode::PluginPanel {
                        self.focus_input(window, cx);
                    } else if self.plugin_view.is_none() {
                        self.ensure_valid_focus(window, cx);
                    }
                    self.resize(window);
                }
                cx.notify();
            }
        }
    }
}

/// 在全局 Tokio runtime 上执行内核异步调用，再把结果送回 GPUI 前台任务。
///
/// 参数：future - 需要 Tokio reactor 的内核 future。
/// 返回：带 `AbortOnDrop` 守卫的 [`BackendTask<T>`]；被丢弃时自动中止后端任务。
pub(super) fn run_on_backend<F, T>(future: F) -> BackendTask<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (sender, receiver) = oneshot::channel();
    let handle = runtime::spawn(async move {
        let _ = sender.send(future.await);
    });
    BackendTask {
        receiver,
        abort_on_drop: AbortOnDrop(Some(handle.abort_handle())),
    }
}

/// 在后端以受限并发拉取并解码待补图标，按批大小或 16ms 窗口聚合推送给 UI，
/// 避免海量任务扇出、Base64 往返编解码及高频逐条重绘。
/// 参数：`core` - 核心插件句柄；`pending_icons` - 待补图 `(视图项 ID, 图标请求)` 列表；
///       `batch_tx` - 向 GPUI 任务回传已解码位图批次的通道。
/// 返回：无。
async fn fetch_icon_batches(
    core: Arc<PluginHandle>,
    pending_icons: Vec<(u64, IconRequest)>,
    batch_tx: mpsc::UnboundedSender<Vec<(u64, Arc<Image>)>>,
) {
    fetch_icon_batches_with(
        pending_icons,
        move |request| {
            let core = core.clone();
            async move { core.get_icon_or_default(request).await }
        },
        batch_tx,
    )
    .await;
}

/// 通用受限并发异步补图与分批聚合执行器（供生产路径与并发上限单测共用）。
/// 参数：`pending_icons` - 待补图列表；`fetch` - 拉取原始图像字节的异步回调；
///       `batch_tx` - 已解码位图批次输出通道。
/// 返回：无。
async fn fetch_icon_batches_with<F, Fut>(
    pending_icons: Vec<(u64, IconRequest)>,
    fetch: F,
    batch_tx: mpsc::UnboundedSender<Vec<(u64, Arc<Image>)>>,
) where
    F: Fn(IconRequest) -> Fut + Clone,
    Fut: Future<Output = Vec<u8>>,
{
    let mut stream = stream::iter(pending_icons.into_iter().map(move |(id, request)| {
        let fetch = fetch.clone();
        async move {
            let data = fetch(request).await;
            decode_image_bytes(data).map(|image| (id, image))
        }
    }))
    .buffer_unordered(ICON_FETCH_CONCURRENCY);

    let mut batch = Vec::with_capacity(ICON_BATCH_MAX_SIZE);
    let mut flush_deadline: Option<tokio::time::Instant> = None;
    loop {
        let event = if let Some(deadline) = flush_deadline {
            tokio::select! {
                biased;
                item = stream.next() => Some(item),
                _ = tokio::time::sleep_until(deadline) => None,
            }
        } else {
            Some(stream.next().await)
        };
        match event {
            Some(Some(Some(entry))) => {
                if batch.is_empty() {
                    flush_deadline = Some(tokio::time::Instant::now() + ICON_BATCH_WINDOW);
                }
                batch.push(entry);
                if batch.len() >= ICON_BATCH_MAX_SIZE {
                    let to_send =
                        std::mem::replace(&mut batch, Vec::with_capacity(ICON_BATCH_MAX_SIZE));
                    flush_deadline = None;
                    if batch_tx.send(to_send).is_err() {
                        break;
                    }
                }
            }
            Some(Some(None)) => {}
            Some(None) => {
                if !batch.is_empty() {
                    let _ = batch_tx.send(batch);
                }
                break;
            }
            None => {
                flush_deadline = None;
                if !batch.is_empty() {
                    let to_send =
                        std::mem::replace(&mut batch, Vec::with_capacity(ICON_BATCH_MAX_SIZE));
                    if batch_tx.send(to_send).is_err() {
                        break;
                    }
                }
            }
        }
    }
}

/// 后台执行一次查询并仅对首屏 `eager_icon_limit` 条结果预取/解码图标。
async fn query_backend(
    state: Arc<AppState>,
    raw_query: String,
    confirm: bool,
    is_paste: bool,
    eager_icon_limit: usize,
) -> Result<QueryOutcome, String> {
    let dispatcher = state.get_session_dispatcher().clone();
    let host_api = state.get_host_api();
    let trace_id = generate_trace_id();
    let query = Query {
        id: trace_id.clone(),
        raw_query: raw_query.clone(),
        search_term: raw_query.to_lowercase(),
        confirm,
        is_paste,
    };
    let routed = dispatcher
        .route_query_ui(&trace_id, &query)
        .await
        .map_err(|error| error.to_string())?;
    let generation = routed.generation;
    let routed_candidate_version = routed.candidate_version;
    let candidate_generation = dispatcher.get_candidates_generation();
    let list_owner = routed.plugin_id.clone();
    let list_interaction = routed.interaction;
    let list_input_match = routed.input_match.map(PanelInputMatch::from);
    let refresh_on_hotkey_change = routed.refresh_on_hotkey_change;
    let routed_panel_type = routed.panel_type;

    match routed.response {
        QueryResponse::List { results } => {
            let mut items = Vec::with_capacity(results.len());
            let mut pending = Vec::new();
            let mut deferred = Vec::new();
            for (index, mut item) in results.into_iter().enumerate() {
                let view_id = resolve_view_item_id(item.id, item.plugin_trigger.is_some(), index);
                let icon = if let Some(kind) = resolve_file_search_icon(&item.target_type) {
                    Some(SearchItemIcon::FileSearch(kind))
                } else if item.target_type == TargetType::BuiltinCommand.as_str()
                    && let Some(candidate_version) = routed_candidate_version
                    && let Some(payload) =
                        dispatcher.builtin_command_target(item.id, candidate_version)
                    && let Some(target) = BuiltinCommandTarget::parse(&payload)
                {
                    Some(resolve_builtin_command_icon(&target, &item.icon))
                } else if let Some(builtin) = resolve_builtin_plugin_icon(
                    item.plugin_trigger.as_ref(),
                    list_owner.as_deref(),
                    &item.icon,
                ) {
                    Some(SearchItemIcon::BuiltinPlugin(builtin))
                } else if index < eager_icon_limit {
                    match host_api.get_icon(&item.icon, CacheLevel::CacheOnly).await {
                        Ok(data) => decode_image_bytes(data).map(SearchItemIcon::Raster),
                        Err(_) => {
                            pending.push((view_id, item.icon.clone()));
                            None
                        }
                    }
                } else {
                    deferred.push((view_id, item.icon.clone()));
                    None
                };
                // 先在原始 i18n 键上完成翻译并清理失效高亮，再由 from_list_item 统一净化译文与区间。
                localize_list_item(&state, &mut item);
                let mut mapped = SearchItem::from_list_item(item, icon);
                mapped.id = view_id;
                items.push(mapped);
            }
            Ok(QueryOutcome {
                generation,
                candidate_generation,
                mode: Mode::Search,
                results: items,
                inline: None,
                panel: None,
                pending_icons: pending,
                deferred_icons: deferred,
                owner_plugin_id: list_owner,
                list_interaction,
                list_input_match,
                refresh_on_hotkey_change,
            })
        }
        QueryResponse::Empty => Ok(QueryOutcome {
            generation,
            candidate_generation,
            mode: Mode::Search,
            results: Vec::new(),
            inline: None,
            panel: None,
            pending_icons: Vec::new(),
            deferred_icons: Vec::new(),
            owner_plugin_id: list_owner,
            list_interaction,
            list_input_match,
            refresh_on_hotkey_change,
        }),
        QueryResponse::CustomPanel {
            panel_type,
            data,
            actions,
            keep_search_bar,
        } => Ok(QueryOutcome {
            generation,
            candidate_generation,
            mode: if keep_search_bar {
                Mode::PluginPanel
            } else {
                Mode::PluginImmersive
            },
            results: Vec::new(),
            inline: None,
            panel: Some(PanelState {
                panel_type: routed_panel_type.unwrap_or(panel_type),
                data,
                actions: actions
                    .into_iter()
                    .map(|mut action| {
                        action.label = tr(&state, &action.label);
                        ActionInfo::from(action)
                    })
                    .collect(),
                plugin_id: routed.plugin_id,
            }),
            pending_icons: Vec::new(),
            deferred_icons: Vec::new(),
            owner_plugin_id: None,
            list_interaction,
            list_input_match,
            refresh_on_hotkey_change,
        }),
        QueryResponse::InlineParam {
            candidate_id,
            trigger_keyword,
            user_arg_count,
        } => Ok(QueryOutcome {
            generation,
            candidate_generation,
            mode: Mode::InlineParam,
            results: Vec::new(),
            inline: Some(InlineState {
                candidate_id,
                trigger_keyword,
                user_arg_count,
            }),
            panel: None,
            pending_icons: Vec::new(),
            deferred_icons: Vec::new(),
            owner_plugin_id: None,
            list_interaction: None,
            list_input_match: None,
            refresh_on_hotkey_change: false,
        }),
    }
}

/// 在 `SearchItem::from_list_item` 净化前翻译列表项的标题、副标题、来源徽章与动作标签。
///
/// 规则：
/// - `source_badge` 与所有 `actions[*].label` 始终走 i18n 翻译；
/// - `plugin_trigger.is_some()`（第一候选项智能触发）的 `title`/`subtitle` 走全量翻译；
/// - 其余条目若 `title`/`subtitle` 为 `plugin.` 命名空间键（如关键词进入第三方插件列表会话时
///   由 `ctx.t_key(...)` 生成的键），同样翻译为当前语言文案，同时避免误译普通文件名或应用名；
/// - 若翻译实际替换了 `title` 或 `subtitle`，同步清空针对原键生成的失效高亮区间。
///
/// 参数：`state` - 应用状态；`item` - 待就地翻译的后端 `ListItem`。
/// 返回：无。
fn localize_list_item(state: &AppState, item: &mut ListItem) {
    item.source_badge = item.source_badge.take().map(|badge| tr(state, &badge));
    let translate_any = item.plugin_trigger.is_some();
    if translate_any || item.title.starts_with("plugin.") {
        let translated = tr(state, &item.title);
        if translated != item.title {
            item.title = translated;
            item.title_highlights.clear();
        }
    }
    if !item.subtitle.is_empty() && (translate_any || item.subtitle.starts_with("plugin.")) {
        let translated = tr(state, &item.subtitle);
        if translated != item.subtitle {
            item.subtitle = translated;
            item.subtitle_highlights.clear();
        }
    }
    for action in &mut item.actions {
        action.label = tr(state, &action.label);
    }
}

/// 后台执行一次确认。
async fn confirm_backend(
    state: Arc<AppState>,
    request: ConfirmRequest,
) -> Result<RoutedConfirm, String> {
    let trace_id = generate_trace_id();
    state
        .get_session_dispatcher()
        .route_confirm(&trace_id, request)
        .await
        .map_err(|error| error.to_string())
}

/// 在后台 Tokio 运行时执行「已隐藏搜索窗」的确认请求并在收尾时条件复位后端会话。
///
/// 仅在执行完成后窗口仍未重新唤起（`is_window_visible() == false`）且会话代际与查询版本均未推进时
/// 复位后端会话，避免误伤并发重新唤起的新会话与新参数快照；执行失败时记录告警并发送系统通知。
/// 参数：`state` - 应用状态；`is_window_visible` - 查询搜索主窗口是否已重新可见的回调；
///       `request` - 确认请求；`request_generation` - 发起确认时的会话代际；
///       `pre_query_revision` - 发起确认前观测到的查询版本。
/// 返回：后端确认路由的原始结果。
async fn confirm_hidden_backend<F>(
    state: Arc<AppState>,
    is_window_visible: F,
    request: ConfirmRequest,
    request_generation: u64,
    pre_query_revision: u64,
) -> Result<RoutedConfirm, String>
where
    F: Fn() -> bool,
{
    let dispatcher = state.get_session_dispatcher().clone();
    let outcome = confirm_backend(state.clone(), request).await;
    if !is_window_visible() {
        dispatcher.reset_session_if_unchanged(request_generation, pre_query_revision);
    }
    if let Err(ref error) = outcome {
        tracing::warn!("确认失败: {error}");
        state
            .get_host()
            .notify("Hare", &format!("执行失败: {error}"));
    }
    outcome
}

/// 判断在收到 `HostView::None` 会话重置事件时是否应保留当前默认搜索键入态而不执行 `reset_local`。
///
/// 当视图正处于纯默认搜索且已有非空查询（未挂载插件面板、行内插件列表、锁入态或参数面板）时，
/// 延迟到达的旧 `HostView::None` 仅推进代际，不得清空用户刚键入的搜索文本。
/// 参数：`mode` - 当前搜索视图模式；`has_overlay_or_plugin` - 是否存在插件面板/行内插件/锁入/参数态；
///       `query` - 当前搜索框文本。
/// 返回：应跳过 `reset_local` 保留用户输入时返回 `true`。
fn should_ignore_host_none_reset_while_typing(
    mode: Mode,
    has_overlay_or_plugin: bool,
    query: &str,
) -> bool {
    mode == Mode::Search && !has_overlay_or_plugin && !query.is_empty()
}

/// 将内核推送的强类型 `SessionStateEvent` 直接投影为搜索视图状态，无 JSON 往返。
///
/// 参数：`event` - 强类型会话状态事件；`translate` - 动作文案本地化函数。
/// 返回：对应的 `SessionStateProjection`。
fn project_session_state(
    event: SessionStateEvent,
    translate: impl Fn(&str) -> String,
) -> SessionStateProjection {
    match event {
        SessionStateEvent::Host { generation, view } => match view {
            HostView::None => SessionStateProjection::ResetLocal { generation },
            HostView::Search | HostView::InlineParam | HostView::ParamPanel => {
                SessionStateProjection::HostUpdate { generation }
            }
        },
        SessionStateEvent::Plugin {
            generation,
            identity,
            interaction,
            panel_content,
        } => {
            let mode = match identity.view {
                SessionPluginView::Immersive => Mode::PluginImmersive,
                SessionPluginView::Panel => Mode::PluginPanel,
            };
            let input_match = identity.input_match.map(PanelInputMatch::from);
            let plugin_id = identity.plugin_id;
            let panel = panel_content.map(|content| {
                Box::new(PanelState {
                    panel_type: content.panel_type,
                    data: content.data,
                    actions: content
                        .actions
                        .into_iter()
                        .map(|mut action| {
                            action.label = translate(&action.label);
                            ActionInfo::from(action)
                        })
                        .collect(),
                    plugin_id: Some(plugin_id),
                })
            });
            SessionStateProjection::Plugin {
                generation,
                interaction,
                input_match,
                mode,
                panel,
            }
        }
    }
}

/// 启发式检测本次输入变更是否为整段粘贴（而非逐字键入或删字）。
///
/// 按 Unicode 字符数（非字节数）计算净增，避免中文字符被字节长度误放大。
/// 参数：prev - 变更前的查询文本；next - 变更后的查询文本。
/// 返回：新串不少于 8 个字符且单次净增不少于 6 个字符时返回 true。
fn detect_paste_input(prev: &str, next: &str) -> bool {
    let prev_len = prev.chars().count();
    let next_len = next.chars().count();
    next_len >= 8 && next_len.saturating_sub(prev_len) >= 6
}

/// 为搜索列表项解析视图内唯一标识：普通候选沿用后端 `candidate_id`，
/// 多个后端 `id == 0` 的动态第一候选项按列表下标分配高位合成 ID（`u64::MAX - index`），
/// 避免异步补图（`pending_icons` / `HostEvent::IconUpdated`）按 `item.id` 查找时相互覆盖。
/// 参数：raw_id - 后端返回的候选 ID；is_dynamic_trigger - 是否为动态第一候选项；index - 当前列表下标。
/// 返回：本轮列表内唯一的视图项 ID。
fn resolve_view_item_id(raw_id: u64, is_dynamic_trigger: bool, index: usize) -> u64 {
    if is_dynamic_trigger && raw_id == 0 {
        u64::MAX - index as u64
    } else {
        raw_id
    }
}

/// 判断当前搜索会话是否需要保留插件交互策略与防抖状态。
/// 参数：mode - 搜索视图模式；list_plugin_id - 行内列表/空响应的归属插件 id。
/// 返回：处于插件面板模式，或默认列表模式承载行内插件结果时返回 true。
fn should_keep_panel_interaction(mode: Mode, list_plugin_id: Option<&str>) -> bool {
    matches!(mode, Mode::PluginPanel | Mode::PluginImmersive)
        || (mode == Mode::Search && list_plugin_id.is_some())
}

/// 根据插件交互策略解析输入变化后的查询调度动作。
/// 参数：interaction - 当前插件交互策略；None 时回落为立即查询。
/// 返回：对应的 `PanelInputDispatch` 变体。
fn panel_input_dispatch(interaction: Option<&PanelInteraction>) -> PanelInputDispatch {
    match interaction {
        Some(policy) => match policy.query_trigger {
            PanelQueryTrigger::OnEnter => PanelInputDispatch::WaitForEnter,
            PanelQueryTrigger::OnInput if policy.query_debounce_ms > 0 => {
                PanelInputDispatch::Debounce(policy.query_debounce_ms)
            }
            PanelQueryTrigger::OnInput => PanelInputDispatch::Immediate,
        },
        None => PanelInputDispatch::Immediate,
    }
}

/// 判断搜索确认时是否应优先刷新脏行内列表查询而非执行当前选中旧项。
/// 参数：list_plugin_id - 行内列表/空响应的归属插件 id；panel_query_dirty - 输入是否已变更且未提交；
///       direct_row_click - true 表示鼠标显式点击了结果行，false 表示键盘 Enter/Space/动作快捷键确认。
/// 返回：键盘确认、归属行内插件且存在未提交输入时返回 true（即使当前仍展示旧列表）。
pub(super) fn should_flush_dirty_inline_list_on_enter(
    list_plugin_id: Option<&str>,
    panel_query_dirty: bool,
    direct_row_click: bool,
) -> bool {
    !direct_row_click && list_plugin_id.is_some() && panel_query_dirty
}

/// 判断面板当前是否存在需要呈现给用户的异步请求（`OnEnter` 模式仅在确认发起期间返回 `true`）。
///
/// 参数：`query_in_flight` - 查询任务是否在途；`confirm_in_flight` - 确认请求是否在途；`interaction` - 面板交互契约。
/// 返回：存在有效在途请求时返回 `true`。
fn is_panel_query_in_flight(
    query_in_flight: bool,
    confirm_in_flight: bool,
    interaction: Option<&PanelInteraction>,
) -> bool {
    match interaction.map(|policy| policy.query_trigger) {
        Some(PanelQueryTrigger::OnEnter) => confirm_in_flight && query_in_flight,
        _ => query_in_flight,
    }
}

#[cfg(test)]
mod tests {
    use hare_core::core::session_state::{
        HostView, InputMatch, PluginIdentity, PluginPanelContent, PluginView as SessionPluginView,
        ResultActionDto, SessionStateEvent,
    };
    use hare_plugin_api::{PanelKeyAction, PanelKeyBinding};

    use crate::host::HostEvent;

    use super::*;

    #[test]
    fn inline_list_plugin_keeps_panel_interaction_and_blocks_host_exclude() {
        assert!(should_keep_panel_interaction(
            Mode::Search,
            Some("inline-list-plugin")
        ));
        assert!(should_keep_panel_interaction(Mode::PluginPanel, None));
        assert!(should_keep_panel_interaction(Mode::PluginImmersive, None));
        assert!(!should_keep_panel_interaction(Mode::Search, None));
        assert!(!should_keep_panel_interaction(Mode::InlineParam, None));
        assert!(!should_keep_panel_interaction(Mode::ParamPanel, None));
    }

    #[test]
    fn dirty_inline_list_flushes_on_keyboard_enter_even_with_stale_results_but_allows_row_click() {
        let on_enter_policy = PanelInteraction {
            query_trigger: PanelQueryTrigger::OnEnter,
            query_debounce_ms: 0,
            bindings: Vec::new(),
        };
        let debounce_policy = PanelInteraction {
            query_trigger: PanelQueryTrigger::OnInput,
            query_debounce_ms: 150,
            bindings: Vec::new(),
        };

        // Both OnEnter and pending OnInput debounce leave panel_query_dirty = true while stale results may remain visible.
        assert_eq!(
            panel_input_dispatch(Some(&on_enter_policy)),
            PanelInputDispatch::WaitForEnter
        );
        assert_eq!(
            panel_input_dispatch(Some(&debounce_policy)),
            PanelInputDispatch::Debounce(150)
        );
        assert_eq!(
            panel_input_dispatch(Some(&PanelInteraction::default())),
            PanelInputDispatch::Immediate
        );

        let stale_non_empty_results = ["old-result-1", "old-result-2"];
        assert!(!stale_non_empty_results.is_empty());

        // Keyboard Enter (direct_row_click = false) must flush the dirty query even when stale results are present.
        assert!(should_flush_dirty_inline_list_on_enter(
            Some("inline-list-plugin"),
            true,
            false
        ));
        // Direct row left-click (direct_row_click = true) must confirm the clicked row instead of re-querying.
        assert!(!should_flush_dirty_inline_list_on_enter(
            Some("inline-list-plugin"),
            true,
            true
        ));
        // Clean query (panel_query_dirty = false) or host default search (list_plugin_id = None) confirms normally.
        assert!(!should_flush_dirty_inline_list_on_enter(
            Some("inline-list-plugin"),
            false,
            false
        ));
        assert!(!should_flush_dirty_inline_list_on_enter(None, true, false));
    }

    #[test]
    fn panel_query_in_flight_respects_on_enter_and_on_input_modes() {
        let on_enter = PanelInteraction {
            query_trigger: PanelQueryTrigger::OnEnter,
            query_debounce_ms: 0,
            bindings: Vec::new(),
        };
        let on_input = PanelInteraction {
            query_trigger: PanelQueryTrigger::OnInput,
            query_debounce_ms: 500,
            bindings: Vec::new(),
        };

        // OnEnter 模式仅在按回车确认查询且请求未返时视为加载中（输入预览与纯动作确认均为 false）
        assert!(!is_panel_query_in_flight(true, false, Some(&on_enter)));
        assert!(!is_panel_query_in_flight(false, true, Some(&on_enter)));
        assert!(is_panel_query_in_flight(true, true, Some(&on_enter)));

        // OnInput 模式在查询任务在途时视为加载中
        assert!(!is_panel_query_in_flight(false, false, Some(&on_input)));
        assert!(is_panel_query_in_flight(true, false, Some(&on_input)));
        assert!(is_panel_query_in_flight(true, false, None));
    }

    #[test]
    fn paste_heuristic_detects_bulk_insert_and_ignores_typing() {
        assert!(detect_paste_input("", "how to parse json"));
        assert!(!detect_paste_input("how", "how "));
        assert!(!detect_paste_input("how to", "how t"));
        assert!(!detect_paste_input("", "hello"));
        assert!(!detect_paste_input("", "你好世界"));
        assert!(detect_paste_input("", "这是一段很长的中文粘贴"));
        assert!(!detect_paste_input("abcdefgh", "abcdefghi"));
    }

    #[test]
    fn dynamic_trigger_items_receive_distinct_synthetic_view_ids_for_async_icons() {
        let first = resolve_view_item_id(0, true, 0);
        let second = resolve_view_item_id(0, true, 1);
        let static_item = resolve_view_item_id(42, false, 2);
        let static_zero = resolve_view_item_id(0, false, 3);

        assert_ne!(first, second);
        assert_ne!(first, 0);
        assert_ne!(second, 0);
        assert_eq!(first, u64::MAX);
        assert_eq!(second, u64::MAX - 1);
        assert_eq!(static_item, 42);
        assert_eq!(static_zero, 0);
    }

    #[test]
    fn run_on_backend_aborts_backend_task_when_dropped() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
            /// 丢弃时通过通道通知测试的守卫（仅限本测试函数内使用）。
            struct DropSignal(
                /// 待发送丢弃通知的一次性通道发送端。
                Option<tokio::sync::oneshot::Sender<()>>,
            );
            impl Drop for DropSignal {
                fn drop(&mut self) {
                    if let Some(tx) = self.0.take() {
                        let _ = tx.send(());
                    }
                }
            }
            let signal = DropSignal(Some(dropped_tx));
            let fut = run_on_backend(async move {
                let _guard = signal;
                tokio::time::sleep(Duration::from_secs(10)).await;
            });
            tokio::select! {
                _ = fut => panic!("sleep task should not finish"),
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            tokio::time::timeout(Duration::from_millis(100), dropped_rx)
                .await
                .expect("丢弃 run_on_backend future 后，后端任务必须在 100ms 内被中止")
                .expect("DropSignal 应发送信号");
        });
    }

    #[test]
    fn session_state_event_propagates_typed_without_json_roundtrip() {
        let event = SessionStateEvent::Plugin {
            generation: 7,
            identity: PluginIdentity {
                plugin_id: "com.example.panel".to_string(),
                view: SessionPluginView::Immersive,
                input_match: Some(InputMatch::Keywords {
                    trigger_keywords: vec!["tr".to_string(), "fy".to_string()],
                }),
            },
            interaction: PanelInteraction {
                query_trigger: PanelQueryTrigger::OnEnter,
                query_debounce_ms: 250,
                bindings: vec![PanelKeyBinding {
                    key: "Escape".to_string(),
                    action: PanelKeyAction::GoBack,
                }],
            },
            panel_content: Some(Box::new(PluginPanelContent {
                panel_type: "third-party:com.example.panel".to_string(),
                data: serde_json::json!({ "query": "hello" }),
                actions: vec![
                    ResultActionDto {
                        id: "copy".to_string(),
                        label: "action.copy".to_string(),
                        icon: "copy-icon".to_string(),
                        is_default: true,
                        shortcut_key: "Ctrl+C".to_string(),
                    },
                    ResultActionDto {
                        id: "open".to_string(),
                        label: "action.open".to_string(),
                        icon: String::new(),
                        is_default: false,
                        shortcut_key: "Ctrl+Enter".to_string(),
                    },
                ],
            })),
        };

        let host_event = HostEvent::SessionState(event.clone());
        let HostEvent::SessionState(received) = host_event else {
            panic!("应为强类型 HostEvent::SessionState");
        };

        match project_session_state(received, |key| format!("tr:{key}")) {
            SessionStateProjection::Plugin {
                generation,
                interaction,
                input_match,
                mode,
                panel,
            } => {
                assert_eq!(generation, 7);
                assert_eq!(mode, Mode::PluginImmersive);
                assert_eq!(
                    input_match,
                    Some(PanelInputMatch::Keywords(vec![
                        "tr".to_string(),
                        "fy".to_string(),
                    ]))
                );
                assert_eq!(interaction.query_trigger, PanelQueryTrigger::OnEnter);
                assert_eq!(interaction.query_debounce_ms, 250);
                assert_eq!(interaction.bindings.len(), 1);
                let panel = panel.expect("应携带面板载荷");
                assert_eq!(panel.panel_type, "third-party:com.example.panel");
                assert_eq!(panel.plugin_id.as_deref(), Some("com.example.panel"));
                assert_eq!(panel.data, serde_json::json!({ "query": "hello" }));
                assert_eq!(panel.actions.len(), 2);
                assert_eq!(panel.actions[0].id, "copy");
                assert_eq!(panel.actions[0].label, "tr:action.copy");
                assert!(panel.actions[0].is_default);
                assert_eq!(panel.actions[0].shortcut_key, "Ctrl+C");
                assert_eq!(panel.actions[1].id, "open");
                assert_eq!(panel.actions[1].label, "tr:action.open");
                assert!(!panel.actions[1].is_default);
                assert_eq!(panel.actions[1].shortcut_key, "Ctrl+Enter");
            }
            _ => panic!("期望映射为 SessionStateProjection::Plugin"),
        }

        let reset_event = SessionStateEvent::Host {
            generation: 8,
            view: HostView::None,
        };
        assert!(matches!(
            project_session_state(reset_event, str::to_string),
            SessionStateProjection::ResetLocal { generation: 8 }
        ));
    }

    #[test]
    fn project_session_state_resets_plugin_panel_when_snapshot_is_host_none() {
        let enter_panel = SessionStateEvent::Plugin {
            generation: 3,
            identity: PluginIdentity {
                plugin_id: "com.example.panel".to_string(),
                view: SessionPluginView::Panel,
                input_match: Some(InputMatch::Locked {
                    plugin_name: "示例".to_string(),
                }),
            },
            interaction: PanelInteraction::default(),
            panel_content: Some(Box::new(PluginPanelContent {
                panel_type: "third-party:com.example.panel".to_string(),
                data: serde_json::json!({}),
                actions: Vec::new(),
            })),
        };
        assert!(matches!(
            project_session_state(enter_panel, str::to_string),
            SessionStateProjection::Plugin {
                generation: 3,
                mode: Mode::PluginPanel,
                panel: Some(_),
                ..
            }
        ));

        let dispatcher = hare_core::plugin_framework::SessionDispatcher::new(Arc::new(
            hare_core::plugin_framework::PluginRegistry::new(),
        ));
        let ended_snapshot = dispatcher.snapshot_current_session_event();
        assert!(matches!(
            project_session_state(ended_snapshot, str::to_string),
            SessionStateProjection::ResetLocal { generation: 0 }
        ));

        let host_none_after_plugin = SessionStateEvent::Host {
            generation: 4,
            view: HostView::None,
        };
        assert!(matches!(
            project_session_state(host_none_after_plugin, str::to_string),
            SessionStateProjection::ResetLocal { generation: 4 }
        ));
    }

    #[test]
    fn host_none_reset_preserves_plain_search_typing_but_resets_plugin_or_empty() {
        assert!(should_ignore_host_none_reset_while_typing(
            Mode::Search,
            false,
            "notepad"
        ));
        assert!(!should_ignore_host_none_reset_while_typing(
            Mode::Search,
            false,
            ""
        ));
        assert!(!should_ignore_host_none_reset_while_typing(
            Mode::Search,
            true,
            "tr hello"
        ));
        assert!(!should_ignore_host_none_reset_while_typing(
            Mode::PluginPanel,
            false,
            "hello"
        ));
        assert!(!should_ignore_host_none_reset_while_typing(
            Mode::InlineParam,
            false,
            "arg"
        ));
    }

    #[test]
    fn confirm_hidden_backend_executes_resets_when_hidden_and_notifies_on_error() {
        use hare_core::core::host::Host;
        use hare_core::plugin_framework::SearchPipeline;
        use hare_plugin_api::config::{
            ComponentCore, ComponentType, Configurable, SettingDefinition,
        };
        use hare_plugin_api::services::icon_request::IconRequest;
        use hare_plugin_api::services::window::MonitorInfo;
        use hare_plugin_api::{
            ActionExecutor, CachedCandidateData, CandidateId, ExecutionContext, ExecutionError,
            ExecutionTarget, PluginRuntimeState, ResultAction, SearchCandidate, TargetType,
        };
        use std::sync::Mutex;

        /// 仅限本测试函数内使用的宿主桩：记录系统通知调用。
        #[derive(Default)]
        struct RecordingHost {
            /// 已发送的通知列表 `(标题, 正文)`，使用 `Mutex` 以在 `Host` 不可变借用下记录。
            notifications: Mutex<Vec<(String, String)>>,
        }

        impl Host for RecordingHost {
            fn hide_main_window(&self) {}
            fn show_main_window(&self) {}
            fn is_main_window_visible(&self) -> bool {
                false
            }
            fn set_main_window_position(&self, _x: i32, _y: i32) {}
            fn main_window_position(&self) -> Option<(i32, i32)> {
                None
            }
            fn monitor_info(&self) -> Vec<MonitorInfo> {
                Vec::new()
            }
            fn show_settings_target(
                &self,
                _target: hare_core::core::host::SettingsNavigationTarget,
            ) {
            }
            fn hide_settings_window(&self) {}
            fn set_settings_window_title(&self, _title: &str) {}
            fn notify(&self, title: &str, body: &str) {
                self.notifications
                    .lock()
                    .expect("recording host lock poisoned")
                    .push((title.to_string(), body.to_string()));
            }
            fn exit(&self) {}
            fn emit_session_state(&self, _event: SessionStateEvent) {}
            fn emit_candidates_ready(&self) {}
            fn emit_config_changed(&self, _config_component_id: &str, _component_type: &str) {}
            fn emit_inspector_state_updated(&self) {}
            fn emit_icon_updated(&self, _candidate_generation: u64, _id: CandidateId, _icon: &str) {
            }
            fn emit_plugin_installed(&self, _plugin_id: &str, _name: &str, _version: &str) {}
            fn emit_plugin_uninstalled(&self, _plugin_id: &str) {}
            fn emit_plugin_state_changed(
                &self,
                _plugin_id: &str,
                _state: PluginRuntimeState,
                _enabled: bool,
            ) {
            }
            fn emit_update_state_changed(&self) {}
            fn tray_set_visible(&self, _visible: bool) {}
            fn tray_update_language(&self) {}
            fn tray_set_game_mode(&self, _checked: bool) {}
            fn tray_set_update_available(&self, _version: Option<&str>) {}
        }

        /// 仅限本测试函数内使用的记录型动作执行器桩：捕获被执行的动作 ID。
        struct RecordingAppExecutor {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 已执行动作列表，使用 `Mutex` 以在异步 trait 不可变借用中追加记录。
            executed: Arc<Mutex<Vec<String>>>,
        }

        impl Configurable for RecordingAppExecutor {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        impl ActionExecutor for RecordingAppExecutor {
            fn supported_target_types(&self) -> Vec<TargetType> {
                vec![TargetType::App]
            }

            fn supported_actions(&self) -> Vec<ResultAction> {
                vec![ResultAction {
                    id: "execute".to_string(),
                    label: "打开".to_string(),
                    icon: IconRequest::Path(String::new()),
                    is_default: true,
                    shortcut_key: String::new(),
                    enters_session: false,
                    keep_window_open: false,
                }]
            }

            fn execute<'life0, 'life1, 'life2, 'async_trait>(
                &'life0 self,
                _ctx: &'life1 ExecutionContext,
                action_id: &'life2 str,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<(), ExecutionError>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                'life1: 'async_trait,
                'life2: 'async_trait,
                Self: 'async_trait,
            {
                self.executed
                    .lock()
                    .expect("executor lock poisoned")
                    .push(action_id.to_string());
                Box::pin(async { Ok(()) })
            }
        }

        let rt = tokio::runtime::Runtime::new().expect("create runtime");
        rt.block_on(async {
            let state = Arc::new(AppState::new());
            let host = Arc::new(RecordingHost::default());
            state.set_host(host.clone());

            let dispatcher = state.get_session_dispatcher();
            dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
            let executed = Arc::new(Mutex::new(Vec::new()));
            dispatcher.register_executor(Arc::new(RecordingAppExecutor {
                core: ComponentCore::new(
                    "test-hidden-confirm-executor".to_string(),
                    "测试执行器".to_string(),
                    String::new(),
                    ComponentType::ActionExecutor,
                    0,
                ),
                executed: executed.clone(),
            }));
            let mut cache = CachedCandidateData::new();
            cache.add_candidate(SearchCandidate {
                id: 0,
                name: "Notepad".to_string(),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::App("notepad.exe".to_string()),
                keywords: Vec::new(),
                bias: 0.0,
                trigger_keywords: Vec::new(),
            });
            let candidate_id = cache.get_candidates()[0].id;
            dispatcher.set_cached_candidates(cache);
            let candidate_gen = dispatcher.get_candidates_generation();

            // 1. 窗口保持隐藏：执行成功并在收尾后复位后端会话，无错误通知
            let routed = dispatcher
                .route_query_ui(
                    "hc-1",
                    &Query {
                        id: "hc-1".to_string(),
                        raw_query: "note".to_string(),
                        search_term: "note".to_string(),
                        confirm: false,
                        is_paste: false,
                    },
                )
                .await
                .expect("查询成功");
            let rev = dispatcher.current_query_revision();
            let outcome = confirm_hidden_backend(
                state.clone(),
                || false,
                ConfirmRequest::Candidate {
                    candidate_id,
                    action_id: "execute".to_string(),
                    query_text: "note".to_string(),
                    user_args: Vec::new(),
                    generation: routed.generation,
                    candidate_generation: candidate_gen,
                },
                routed.generation,
                rev,
            )
            .await
            .expect("隐藏确认必须成功执行");
            assert_eq!(outcome.outcome, ConfirmOutcome::Executed);
            assert_eq!(
                *executed.lock().expect("executor lock"),
                vec!["execute".to_string()]
            );
            assert!(
                dispatcher.current_session().owner.is_ended(),
                "隐藏确认完成后必须复位后端会话"
            );
            assert!(host.notifications.lock().expect("host lock").is_empty());

            // 2. 执行收尾时窗口已重新唤起：执行成功但不复位当前活跃会话
            let routed2 = dispatcher
                .route_query_ui(
                    "hc-2",
                    &Query {
                        id: "hc-2".to_string(),
                        raw_query: "note".to_string(),
                        search_term: "note".to_string(),
                        confirm: false,
                        is_paste: false,
                    },
                )
                .await
                .expect("二次查询成功");
            let rev2 = dispatcher.current_query_revision();
            confirm_hidden_backend(
                state.clone(),
                || true,
                ConfirmRequest::Candidate {
                    candidate_id,
                    action_id: "execute".to_string(),
                    query_text: "note".to_string(),
                    user_args: Vec::new(),
                    generation: routed2.generation,
                    candidate_generation: candidate_gen,
                },
                routed2.generation,
                rev2,
            )
            .await
            .expect("重新唤起期间的确认也应成功执行");
            assert!(
                !dispatcher.current_session().owner.is_ended(),
                "窗口已重新可见时不得复位新会话"
            );

            // 3. 隐藏确认执行失败：仍复位会话并通过宿主发出系统通知
            let err = confirm_hidden_backend(
                state.clone(),
                || false,
                ConfirmRequest::Candidate {
                    candidate_id: 9999,
                    action_id: "execute".to_string(),
                    query_text: "note".to_string(),
                    user_args: Vec::new(),
                    generation: routed2.generation,
                    candidate_generation: candidate_gen,
                },
                routed2.generation,
                rev2,
            )
            .await
            .expect_err("不存在的候选项必须返回错误");
            assert!(err.contains("候选项未找到"));
            assert!(dispatcher.current_session().owner.is_ended());
            let notes = host.notifications.lock().expect("host lock");
            assert_eq!(notes.len(), 1);
            assert_eq!(notes[0].0, "Hare");
            assert!(notes[0].1.starts_with("执行失败: "));
        });
    }

    #[test]
    fn localize_list_item_translates_plugin_keys_clears_stale_spans_and_sanitizes() {
        use hare_plugin_api::HighlightSpan;
        use hare_plugin_api::plugin::ResultAction;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let plugin_dir = std::env::temp_dir().join(format!(
            "hare-search-session-i18n-{}-{nanos}",
            std::process::id()
        ));
        let i18n_dir = plugin_dir.join("i18n");
        std::fs::create_dir_all(&i18n_dir).expect("create i18n temp dir");
        std::fs::write(
            i18n_dir.join("en.json"),
            serde_json::json!({
                "greeting": "Hello\u{202E}from E2e Demo",
                "subtitle": "Press Enter to run",
                "action": { "ping": "Ping" }
            })
            .to_string(),
        )
        .expect("write en.json");

        let state = AppState::new();
        let locales_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/hare-core/locales");
        let i18n = hare_core::core::i18n::I18nManager::load(locales_dir);
        state.set_i18n_manager(i18n.clone());
        i18n.set_language("en");
        i18n.register_plugin_catalog("com.example.e2e-demo", &plugin_dir);

        // 关键词进入插件会话时 plugin_trigger 为 None，但 title/subtitle 带 plugin.<id>. 前缀必须翻译，
        // 失效的原键高亮应清空，且译文里的 Bidi 字符需在随后 from_list_item 投影时被转义。
        let mut plugin_item = ListItem {
            id: 0,
            title: "plugin.com.example.e2e-demo.greeting".to_string(),
            subtitle: "plugin.com.example.e2e-demo.subtitle".to_string(),
            icon: IconRequest::Data(String::new()),
            score: 1.0,
            actions: vec![ResultAction {
                id: "ping".to_string(),
                label: "plugin.com.example.e2e-demo.action.ping".to_string(),
                icon: IconRequest::Data(String::new()),
                is_default: true,
                shortcut_key: String::new(),
                enters_session: false,
                keep_window_open: false,
            }],
            target_type: "Plugin".to_string(),
            user_arg_count: 0,
            has_system_params: false,
            trigger_keywords: Vec::new(),
            source_badge: None,
            plugin_trigger: None,
            title_highlights: vec![HighlightSpan { start: 0, end: 6 }],
            subtitle_highlights: vec![HighlightSpan { start: 0, end: 6 }],
        };
        localize_list_item(&state, &mut plugin_item);
        assert!(plugin_item.title_highlights.is_empty());
        assert!(plugin_item.subtitle_highlights.is_empty());
        let projected = SearchItem::from_list_item(plugin_item, None);
        assert_eq!(projected.title.as_ref(), "Hello\\u{202E}from E2e Demo");
        assert_eq!(projected.subtitle.as_ref(), "Press Enter to run");
        assert_eq!(projected.actions[0].label, "Ping");

        // 普通候选条目（例如文件名恰好等于内置 i18n key）不得被误译，且高亮保留。
        let mut plain_item = ListItem {
            id: 1,
            title: "settings.title".to_string(),
            subtitle: "footer.settings".to_string(),
            icon: IconRequest::Data(String::new()),
            score: 1.0,
            actions: Vec::new(),
            target_type: "File".to_string(),
            user_arg_count: 0,
            has_system_params: false,
            trigger_keywords: Vec::new(),
            source_badge: None,
            plugin_trigger: None,
            title_highlights: vec![HighlightSpan { start: 0, end: 8 }],
            subtitle_highlights: Vec::new(),
        };
        localize_list_item(&state, &mut plain_item);
        assert_eq!(plain_item.title, "settings.title");
        assert_eq!(plain_item.subtitle, "footer.settings");
        assert_eq!(
            plain_item.title_highlights,
            vec![HighlightSpan { start: 0, end: 8 }]
        );

        let _ = std::fs::remove_dir_all(&plugin_dir);
    }

    #[test]
    fn fetch_icon_batches_bounds_concurrency_and_batches_decoded_images() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let rt = tokio::runtime::Runtime::new().expect("create runtime");
        rt.block_on(async {
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let pending: Vec<(u64, IconRequest)> = (1..=32)
                .map(|id| (id, IconRequest::Path(format!("icon-{id}.png"))))
                .collect();
            let (tx, mut rx) = mpsc::unbounded_channel();

            let active_cb = active.clone();
            let peak_cb = peak.clone();
            fetch_icon_batches_with(
                pending,
                move |_request| {
                    let active = active_cb.clone();
                    let peak = peak_cb.clone();
                    async move {
                        let cur = active.fetch_add(1, Ordering::AcqRel) + 1;
                        peak.fetch_max(cur, Ordering::AcqRel);
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        active.fetch_sub(1, Ordering::AcqRel);
                        b"\x89PNG\r\n\x1a\nrest".to_vec()
                    }
                },
                tx,
            )
            .await;

            let mut total_received = 0usize;
            let mut batch_count = 0usize;
            while let Some(batch) = rx.recv().await {
                assert!(
                    !batch.is_empty() && batch.len() <= ICON_BATCH_MAX_SIZE,
                    "每批图标数量应在 1..={ICON_BATCH_MAX_SIZE} 之间，实际 {}",
                    batch.len()
                );
                total_received += batch.len();
                batch_count += 1;
            }
            assert_eq!(total_received, 32);
            assert!(
                batch_count < 32,
                "32 个图标应聚合为更少批次推送而非逐条重绘，实际 {batch_count} 批"
            );
            assert!(
                peak.load(Ordering::Acquire) <= ICON_FETCH_CONCURRENCY,
                "并发补图峰值不得超过 {ICON_FETCH_CONCURRENCY}，实际 {}",
                peak.load(Ordering::Acquire)
            );
        });
    }
}
