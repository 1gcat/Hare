//! 「问 AI」双栏页面：纯 UI 状态管理、相对时间格式化、流式事件桥接与 GPUI 渲染。
//!
//! 负责维护设置视图层的会话列表缓存、按 `conversation_id` 索引的多会话在途流、
//! 工具提示映射、滚底容差判断、会话交互及双栏渲染；
//! 历史持久化、取消落盘策略与阻塞写盘完全由 `hare_core::core::agent::AgentService` 负责。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::channel::oneshot;
use gpui_kit::base::{Disableable as _, StyledExt as _};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled, Subscription, Task, TestSupportExt as _,
    WeakEntity, Window, div, point, px, rems,
};
use hare_core::core::agent::{
    AgentActionProposal, AgentAppAction, AgentReference, AgentService, AgentStreamEvent,
    AgentTurnEvent, AgentTurnRequest, AgentUiAction, AssistantConversation,
    AssistantConversationSummary, AssistantHistoryMessage, AssistantHistorySnapshot,
    AssistantMessageRole, ComponentNavigation, HELP_AGENT_CONFIG_ID, ManualHit,
    TerminalPersistOutcome, unsaved_message_from_terminal_event,
};
use hare_core::core::config::SMART_TRIGGER_CONFIG_ID;
use hare_core::runtime;
use hare_core::state::app_state::AppState;
use hare_plugin_api::config::ModelPickerFilter;
use hare_plugin_api::services::model::ModelService as _;
use std::sync::Arc;
use tokio::sync::watch;

use super::chrome;
use super::form::pipeline_type_label_key;
use super::model_picker::{
    ModelPickerItem, ModelPickerLabels, ModelSelectionHealth, build_model_picker_items,
    filter_pool_models,
};
use super::shell::{
    Category, FlushTarget, Page, SettingsShell, SettingsSubView, SubViewEscapeEffect,
    SubViewGuardState, is_internal_core_component, tr,
};

/// 滚底自动跟随判定容差（物理像素）；超过该距离说明用户主动上滚查看历史。
pub(super) const BOTTOM_FOLLOW_TOLERANCE_PX: f32 = 24.0;

/// 流式 `TextDelta` 节流合批窗口：前缘增量立即推送，窗口内后续增量合并后到期刷新。
pub(super) const TEXT_DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(25);

/// 单次提问构造模型多轮上下文时保留的最大历史有效消息条数。
pub(super) const MAX_CONTEXT_MESSAGES: usize = 20;

/// Lucide 置顶图标 SVG（`gpui-kit-assets` 默认图标子集未内置 `pin`，直接内嵌保持轻量与主题染色）。
pub(super) const PIN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/></svg>"#;

/// Lucide 取消置顶图标 SVG。
pub(super) const PIN_OFF_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 17v5"/><path d="M15 9.34V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H7.89"/><path d="m2 2 20 20"/><path d="M9 9v1.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h11"/></svg>"#;

/// Lucide 重命名图标 SVG。
pub(super) const PENCIL_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z"/><path d="m15 5 4 4"/></svg>"#;

/// Lucide 删除图标 SVG（默认图标集中的 `IconName::Delete` 实为退格键，此处使用垃圾桶避免语义歧义）。
pub(super) const TRASH_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10 11v6"/><path d="M14 11v6"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/><path d="M3 6h18"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/></svg>"#;

/// 侧栏行内重命名「问 AI」会话的临时编辑状态（仅限 `AssistantPage` 持有）。
///
/// 完成提交或取消时立即释放连带订阅，避免失焦重入。
pub(super) struct RenameConversationState {
    /// 正在重命名的会话 id。
    pub(super) conv_id: String,
    /// 行内标题编辑输入框实体。
    pub(super) input: Entity<InputState>,
    /// 输入框回车与失焦事件订阅句柄。
    pub(super) _subscription: Subscription,
}

/// 「问 AI」子视图完整状态（含 GPUI 输入句柄、滚动状态与纯 UI 状态缓存，仅限 `settings` 模块使用）。
pub(super) struct AssistantPage {
    /// 纯 UI 状态（侧栏摘要、当前会话详情与并发在途流索引）。
    pub(super) ui: AssistantUiState,
    /// 助手提问多行输入框（`Enter` 发送，`Shift+Enter` 换行）。
    pub(super) input: Entity<TextareaState>,
    /// 左侧历史搜索框。
    pub(super) search_input: Entity<InputState>,
    /// 正在行内重命名的会话状态；`None` 表示未进入重命名。
    pub(super) renaming: Option<RenameConversationState>,
    /// 顶栏快速切换对话模型下拉选择器状态。
    pub(super) model_select: Entity<SelectState<SearchableVec<ModelPickerItem>>>,
    /// 「问 AI 设置」抽屉专用的对话模型下拉选择器状态（与顶栏实例分离，避免同帧双挂载冲突）。
    pub(super) sheet_model_select: Entity<SelectState<SearchableVec<ModelPickerItem>>>,
    /// 当前所选模型相对模型池的健康状态。
    pub(super) model_health: ModelSelectionHealth,
    /// 当前持久化的对话模型全局 ID（空串表示未选择）。
    pub(super) model_id: String,
    /// 当前持久化的思考深度覆盖值（`None` 表示跟随模型默认）。
    pub(super) reasoning_effort: Option<String>,
    /// 是否有「问 AI」设置持久化任务正在执行（串行化写入，避免快连点竞态覆盖）。
    pub(super) settings_saving: bool,
    /// 当前写入未完成时合并暂存的最新待持久化 `(model_id, reasoning_effort)` 快照。
    pub(super) pending_settings_save: Option<(String, Option<String>)>,
    /// 消息区垂直滚动句柄（支持底部容差智能滚底）。
    pub(super) scroll_handle: ScrollHandle,
}

impl AssistantPage {
    /// 构造「问 AI」子视图状态，创建输入框与共享模型选择器句柄并同步最新历史与配置。
    ///
    /// 参数：`state` - 应用内核状态；`service` - 问 AI 后端服务；
    /// `input` - 提问输入框实体；`search_input` - 历史搜索框实体；`window`/`cx` - GPUI 上下文。
    /// 返回：初始化完成的 `AssistantPage`。
    pub(super) fn new(
        state: &Arc<AppState>,
        service: &AgentService,
        input: Entity<TextareaState>,
        search_input: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> Self {
        let mut ui = AssistantUiState::new();
        ui.reload_from_service(service, true);
        let scroll_handle = ScrollHandle::new();
        if ui.active.is_some() {
            scroll_handle.scroll_to_bottom();
        }
        let configured = service.configured_settings();
        let models = state.get_model_manager().list_models();
        let labels = ModelPickerLabels::from_state(state);
        let (items, model_health) = build_model_picker_items(
            &models,
            &configured.model_id,
            &ModelPickerFilter::chat(),
            &labels,
        );
        let sheet_items = items.clone();
        let model_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(items), None, window, cx).searchable(true)
        });
        let sheet_model_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(sheet_items), None, window, cx).searchable(true)
        });
        let trimmed_model_id = configured.model_id.trim().to_string();
        if !trimmed_model_id.is_empty() {
            model_select.update(cx, |select, cx| {
                select.set_selected_value(&trimmed_model_id, window, cx);
            });
            sheet_model_select.update(cx, |select, cx| {
                select.set_selected_value(&trimmed_model_id, window, cx);
            });
        }
        Self {
            ui,
            input,
            search_input,
            renaming: None,
            model_select,
            sheet_model_select,
            model_health,
            model_id: trimmed_model_id,
            reasoning_effort: configured.reasoning_effort,
            settings_saving: false,
            pending_settings_save: None,
            scroll_handle,
        }
    }
}

impl SettingsSubView for AssistantPage {
    fn guard_state(&self) -> SubViewGuardState {
        SubViewGuardState {
            inline_editing: self.renaming.is_some(),
            ..SubViewGuardState::default()
        }
    }

    fn has_pending_edits(&self) -> bool {
        false
    }

    fn has_open_overlay(&self, _cx: &App) -> bool {
        false
    }

    fn has_composing_input(&self, window: &Window, cx: &App) -> bool {
        let input_composing =
            self.input.focus_handle(cx).is_focused(window) && self.input.read(cx).is_composing();
        let search_composing = self.search_input.focus_handle(cx).is_focused(window)
            && self.search_input.read(cx).is_composing();
        let rename_composing = self.renaming.as_ref().is_some_and(|state| {
            state.input.focus_handle(cx).is_focused(window) && state.input.read(cx).is_composing()
        });
        input_composing || search_composing || rename_composing
    }

    fn try_handle_escape(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> SubViewEscapeEffect {
        if self.renaming.take().is_some() {
            cx.notify();
            return SubViewEscapeEffect::ConsumedFocusShell;
        }
        SubViewEscapeEffect::Unhandled
    }

    fn flush_and_close(
        &mut self,
        _target: FlushTarget,
        _window: &mut Window,
        _cx: &mut Context<SettingsShell>,
    ) -> bool {
        false
    }

    fn discard(&mut self, _window: &mut Window, _cx: &mut Context<SettingsShell>) {}
}

/// 单个「问 AI」会话的在途流式请求状态。
///
/// 仅在设置视图的 `assistant` 模块及 `SettingsShell` 内按 `conversation_id` 索引持有；
/// 允许用户在会话 A 生成期间切到会话 B 浏览或继续提问。
pub(super) struct ActiveAssistantStream {
    /// 取消信号发送端；点击「停止生成」或删除/清空会话时发送 `true` 中止后端流。
    pub(super) cancel_tx: watch::Sender<bool>,
    /// 是否已触发停止并正在等待取消事件落盘；用于停止按钮反馈与防重复触发。
    pub(super) cancelling: bool,
    /// 当前轮次尚未提交为过渡语或终稿的实时正文缓冲。
    pub(super) streaming_text: String,
    /// 本次提问中已因工具调用而定格的过渡正文列表。
    pub(super) streaming_intermediates: Vec<String>,
    /// 当前正在执行的工具名称（如 `get_settings`）；未执行工具时为 `None`。
    pub(super) running_tool: Option<String>,
    /// GPUI 前台事件泵任务；移除流状态时随之释放并结束 UI 监听，不影响后端落盘。
    pub(super) _ui_task: Option<Task<()>>,
}

/// 相对时间分桶结果。
///
/// 仅用于侧栏会话条目更新时间展示与单元测试验证，由 `relative_time_bucket` 产出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RelativeTimeBucket {
    /// 1 分钟内（含时钟微偏未来时间）。
    JustNow,
    /// 不足 1 小时的分钟数（1..=59）。
    Minutes(i64),
    /// 不足 24 小时的小时数（1..=23）。
    Hours(i64),
    /// 24 小时以上、48 小时以内（昨天）。
    Yesterday,
    /// 更早历史日期（UTC 月/日）。
    Date {
        /// 公历月份（1..=12）。
        month: u32,
        /// 公历日期（1..=31）。
        day: u32,
    },
}

/// 流式事件应用到 UI 状态后的视图更新指令。
///
/// 仅在 `SettingsShell` 与本模块内使用，用于解耦「侧栏/视图重绘」、「活动对话区滚底」与「落盘失败提示」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StreamApplyOutcome {
    /// 是否需要触发 `cx.notify()` 重绘设置页（包含后台流终结导致侧栏摘要更新）。
    pub(super) notify_view: bool,
    /// 当前选中会话的消息列表是否产生增量或终态变化，需要检查底部容差决定是否滚底。
    pub(super) scroll_active: bool,
    /// 终态事件写入历史存储失败时的错误详情；成功或非终态事件为 `None`。
    pub(super) persist_error: Option<String>,
}

/// 「问 AI」双栏页面 UI 状态容器（不含 GPUI 实体句柄，便于纯逻辑单元测试）。
///
/// 持久化权威归 `hare_core::core::agent::AgentService`；本结构仅缓存侧栏摘要、
/// 当前打开会话详情、多会话并发在途流状态以及纯前端展示标记。
#[derive(Default)]
pub(super) struct AssistantUiState {
    /// 当前选中的会话 id；`None` 表示尚未发出首条提问的新对话草稿态。
    pub(super) active_conversation_id: Option<String>,
    /// 按当前搜索词过滤后的侧栏会话摘要列表。
    pub(super) summaries: Vec<AssistantConversationSummary>,
    /// 历史存储中存在的会话总条数（不受搜索词影响，用于控制「清空历史」按钮显隐）。
    pub(super) total_count: usize,
    /// 当前打开会话的完整历史细节；`None` 表示新对话草稿态或会话已不存在。
    pub(super) active: Option<AssistantConversation>,
    /// 左侧历史搜索框当前查询关键词。
    pub(super) search_query: String,
    /// 左侧历史栏是否展开。
    pub(super) sidebar_open: bool,
    /// 按 `conversation_id` 索引的在途流集合。
    pub(super) streams: HashMap<String, ActiveAssistantStream>,
    /// 是否正在异步提交用户提问（防止重复点击连发）。
    pub(super) submitting: bool,
    /// 是否随流式输出自动滚动到底部。
    pub(super) follow_bottom: bool,
    /// 已展开思考过程（`intermediates`）的历史消息 id 集合。
    pub(super) expanded_intermediates: HashSet<String>,
    /// 最近一次点击复制并触发成功态高亮的消息 id；`None` 表示无复制反馈。
    pub(super) copied_message_id: Option<String>,
    /// 提问输入框当前是否包含非空白内容（仅在空↔非空边界刷新发送按钮禁用态）。
    pub(super) input_has_text: bool,
    /// 根据提问输入框当前关键词实时检索到的「直接跳转」设置项命中列表。
    pub(super) direct_jump_hits: Vec<ManualHit>,
}

impl AssistantUiState {
    /// 构造默认展开左侧历史栏且启用自动滚底的初始 UI 状态。
    pub(super) fn new() -> Self {
        Self {
            sidebar_open: true,
            follow_bottom: true,
            ..Self::default()
        }
    }

    /// 从后端 `AgentService` 同步侧栏摘要与当前激活会话快照。
    ///
    /// 参数：`service` - 问 AI 后端服务；`select_latest_if_empty` - 未选中会话且历史非空时是否默认定位最新一条。
    pub(super) fn reload_from_service(
        &mut self,
        service: &AgentService,
        select_latest_if_empty: bool,
    ) {
        let snapshot = service.history_snapshot(
            self.active_conversation_id.as_deref(),
            &self.search_query,
            select_latest_if_empty,
        );
        self.apply_history_snapshot(snapshot);
    }

    /// 将后端返回的历史快照同步到 UI 缓存。
    ///
    /// 参数：`snapshot` - 由 `AgentService::history_snapshot` 产出的只读视图快照。
    pub(super) fn apply_history_snapshot(&mut self, snapshot: AssistantHistorySnapshot) {
        self.summaries = snapshot.summaries;
        self.total_count = snapshot.total_count;
        self.active_conversation_id = snapshot.active_conversation_id;
        self.active = snapshot.active;
    }

    /// 仅按当前 `search_query` 从 `AgentService` 重新加载侧栏摘要列表与历史总条数。
    ///
    /// 参数：`service` - 问 AI 后端服务。
    pub(super) fn reload_summaries_from_service(&mut self, service: &AgentService) {
        let (summaries, total_count) = service.list_summaries_with_total(&self.search_query);
        self.apply_summaries_snapshot(summaries, total_count);
    }

    /// 更新侧栏摘要列表与总会话条数缓存。
    ///
    /// 参数：`summaries` - 过滤后的摘要列表；`total_count` - 存储中的会话总数。
    pub(super) fn apply_summaries_snapshot(
        &mut self,
        summaries: Vec<AssistantConversationSummary>,
        total_count: usize,
    ) {
        self.summaries = summaries;
        self.total_count = total_count;
    }

    /// 切换到指定历史会话，并恢复默认自动滚底与清除上一会话复制高亮。
    ///
    /// 参数：`service` - 问 AI 后端服务；`conv_id` - 目标会话 id。
    /// 返回：目标会话存在并成功切换返回 `true`；已处于该会话或会话不存在返回 `false`。
    pub(super) fn select_conversation(&mut self, service: &AgentService, conv_id: &str) -> bool {
        if self.active_conversation_id.as_deref() == Some(conv_id) {
            return false;
        }
        let Some(conv) = service.get_conversation(conv_id) else {
            return false;
        };
        self.active_conversation_id = Some(conv_id.to_string());
        self.active = Some(conv);
        self.follow_bottom = true;
        self.copied_message_id = None;
        true
    }

    /// 进入新建对话草稿态（不影响其它正在流式生成中的后台会话）。
    pub(super) fn start_new_chat(&mut self) {
        self.active_conversation_id = None;
        self.active = None;
        self.follow_bottom = true;
        self.copied_message_id = None;
    }

    /// 读取当前激活会话对应的在途流状态。
    pub(super) fn active_stream(&self) -> Option<&ActiveAssistantStream> {
        self.active_conversation_id
            .as_deref()
            .and_then(|id| self.streams.get(id))
    }

    /// 判断当前激活会话是否正处于生成中。
    pub(super) fn is_streaming_active(&self) -> bool {
        self.active_stream().is_some()
    }

    /// 判断指定历史消息的思考过程（`intermediates`）是否已展开。
    ///
    /// 参数：`msg_id` - 消息唯一标识。
    pub(super) fn is_intermediates_expanded(&self, msg_id: &str) -> bool {
        self.expanded_intermediates.contains(msg_id)
    }

    /// 切换指定历史消息思考过程（`intermediates`）的展开/折叠状态。
    ///
    /// 参数：`msg_id` - 消息唯一标识。
    pub(super) fn toggle_intermediates(&mut self, msg_id: &str) {
        if !self.expanded_intermediates.remove(msg_id) {
            self.expanded_intermediates.insert(msg_id.to_string());
        }
    }

    /// 处理一条绑定到指定会话的后端流式事件。
    ///
    /// 参数：`conv_id` - 目标会话 id；`event` - 流式事件；`persist_outcome` - 后端持久化结果；
    /// `load_snapshot` - 终态时用于拉取最新摘要与激活会话详情的只读回调。
    /// 返回：`StreamApplyOutcome`，指明是否重绘、是否滚底及是否存在需要展示的写盘错误。
    pub(super) fn apply_stream_event(
        &mut self,
        conv_id: &str,
        event: &AgentStreamEvent,
        persist_outcome: &TerminalPersistOutcome,
        load_snapshot: impl FnOnce(Option<&str>, &str) -> AssistantHistorySnapshot,
    ) -> StreamApplyOutcome {
        let is_active = self.active_conversation_id.as_deref() == Some(conv_id);
        match event {
            AgentStreamEvent::TextDelta(delta) => {
                if let Some(stream) = self.streams.get_mut(conv_id) {
                    stream.running_tool = None;
                    stream.streaming_text.push_str(delta);
                }
                StreamApplyOutcome {
                    notify_view: is_active,
                    scroll_active: is_active,
                    persist_error: None,
                }
            }
            AgentStreamEvent::IntermediateCommitted(text) => {
                if let Some(stream) = self.streams.get_mut(conv_id) {
                    stream.running_tool = None;
                    stream.streaming_text.clear();
                    if !text.trim().is_empty() {
                        stream.streaming_intermediates.push(text.clone());
                    }
                }
                StreamApplyOutcome {
                    notify_view: is_active,
                    scroll_active: is_active,
                    persist_error: None,
                }
            }
            AgentStreamEvent::ToolRunning { name } => {
                if let Some(stream) = self.streams.get_mut(conv_id) {
                    if stream.streaming_text.trim().is_empty() {
                        stream.streaming_text.clear();
                    }
                    stream.running_tool = Some(name.clone());
                }
                StreamApplyOutcome {
                    notify_view: is_active,
                    scroll_active: is_active,
                    persist_error: None,
                }
            }
            AgentStreamEvent::UiAction(_) => StreamApplyOutcome {
                notify_view: false,
                scroll_active: false,
                persist_error: None,
            },
            AgentStreamEvent::Completed(_)
            | AgentStreamEvent::Cancelled(_)
            | AgentStreamEvent::Error(_) => {
                self.streams.remove(conv_id);
                let snapshot =
                    load_snapshot(self.active_conversation_id.as_deref(), &self.search_query);
                self.apply_history_snapshot(snapshot);
                let persist_error = match persist_outcome {
                    TerminalPersistOutcome::Failed(error) => Some(error.clone()),
                    TerminalPersistOutcome::Skipped
                    | TerminalPersistOutcome::Saved
                    | TerminalPersistOutcome::ConversationDeleted => None,
                };
                if is_active && persist_error.is_some() {
                    // 仅当目标会话仍存在但写盘失败时，在内存视图保留本轮未落盘消息供用户阅读和复制。
                    if let Some(conv) = self.active.as_mut()
                        && let Some(unsaved) = unsaved_message_from_terminal_event(conv_id, event)
                    {
                        conv.messages.push(unsaved);
                    }
                }
                StreamApplyOutcome {
                    notify_view: true,
                    scroll_active: is_active,
                    persist_error,
                }
            }
        }
    }

    /// 在后台流式通道未收到终态事件即意外关闭时，清理残留的在途流状态。
    ///
    /// 参数：`conv_id` - 目标会话 id。
    /// 返回：若该会话此前仍存在未收敛的在途流并已移除则返回 `true`，已正常收尾则返回 `false`。
    pub(super) fn finish_unexpected_disconnect(&mut self, conv_id: &str) -> bool {
        self.streams.remove(conv_id).is_some()
    }

    /// 触发指定会话的停止生成信号，若存在在途流则标记 `cancelling` 并通知取消通道。
    ///
    /// 参数：`conv_id` - 目标会话 id。
    /// 返回：若存在活跃流且发送信号返回 `true`，否则返回 `false`。
    pub(super) fn cancel_stream(&mut self, conv_id: &str) -> bool {
        let Some(stream) = self.streams.get_mut(conv_id) else {
            return false;
        };
        if stream.cancelling {
            return false;
        }
        stream.cancelling = true;
        let _ = stream.cancel_tx.send(true);
        true
    }

    /// 在删除会话前取消并移除该会话对应的在途流。
    ///
    /// 参数：`conv_id` - 待删除会话 id。
    pub(super) fn abort_and_remove_stream(&mut self, conv_id: &str) {
        if let Some(stream) = self.streams.remove(conv_id) {
            let _ = stream.cancel_tx.send(true);
        }
    }

    /// 在清空全部历史前取消并清空所有会话的在途流。
    pub(super) fn abort_all_streams(&mut self) {
        for (_, stream) in self.streams.drain() {
            let _ = stream.cancel_tx.send(true);
        }
    }
}

impl SettingsShell {
    /// 助手提问多行输入框。
    pub(super) fn assistant_input(&self) -> &Entity<TextareaState> {
        &self.assistant.input
    }

    /// 助手左侧历史搜索框。
    pub(super) fn assistant_search_input(&self) -> &Entity<InputState> {
        &self.assistant.search_input
    }

    /// 「问 AI」双栏页面状态视图。
    pub(super) fn assistant(&self) -> &AssistantUiState {
        &self.assistant.ui
    }

    /// 消息区垂直滚动句柄。
    pub(super) fn assistant_scroll_handle(&self) -> &ScrollHandle {
        &self.assistant.scroll_handle
    }

    /// 当前正处于行内重命名中的 `(会话 id, 输入框实体)`。
    pub(super) fn renaming_conversation(&self) -> Option<(&str, &Entity<InputState>)> {
        self.assistant
            .renaming
            .as_ref()
            .map(|state| (state.conv_id.as_str(), &state.input))
    }

    /// 判断当前重命名输入框是否处于输入法组合态（IME 选字期间不得误取消重命名）。
    pub(super) fn is_renaming_composing(&self, cx: &App) -> bool {
        self.assistant
            .renaming
            .as_ref()
            .is_some_and(|state| state.input.read(cx).is_composing())
    }

    /// 生成助手说明书使用的设置页路径（完整包含搜索管道组件类型页签与插件「配置」层级）。
    /// 返回：每个可配置组件一条完整设置页点击路径；仅当前视图消费。
    fn assistant_navigation(&self) -> Vec<ComponentNavigation> {
        let root = self.tr("settings.title");
        let plugin_settings_label = self.tr("settings.thirdPartyPlugins.settings");
        let config = self.state.get_config_manager();
        let plugins = self
            .state
            .get_plugin_manager()
            .list_plugins(config.as_ref(), self.state.get_session_dispatcher());
        self.components
            .iter()
            .filter(|component| !is_internal_core_component(config.as_ref(), component))
            .map(|component| {
                let category_kind = self.category_for_component(&component.component_id);
                let category = self.category_label(category_kind);
                let path = format_navigation_path(
                    &root,
                    category_kind,
                    &category,
                    component,
                    &plugins,
                    &plugin_settings_label,
                    |key| self.tr(key),
                );
                ComponentNavigation {
                    component_id: component.component_id.clone(),
                    path,
                    group_tabs: false,
                }
            })
            .collect()
    }

    /// 立即将消息滚动容器对齐到最底部，并保持 `follow_bottom = true`。
    ///
    /// 同时把 `offset.y` 置为当前 `-max_offset.y` 并请求 `scroll_to_bottom()`，
    /// 避免首帧布局前并发到来的流式增量把未重绘的旧偏移误判为「用户主动上滚」。
    pub(super) fn scroll_assistant_to_bottom(&mut self) {
        let max_y = self.assistant.scroll_handle.max_offset().y;
        self.assistant
            .scroll_handle
            .set_offset(point(px(0.), -max_y));
        self.assistant.scroll_handle.scroll_to_bottom();
        self.assistant.ui.follow_bottom = true;
    }

    /// 切换左侧历史栏折叠/展开状态。
    pub(super) fn assistant_toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.assistant.ui.sidebar_open = !self.assistant.ui.sidebar_open;
        cx.notify();
    }

    /// 切换指定助手历史消息的思考过程（`intermediates`）展开状态。
    ///
    /// 参数：`msg_id` - 消息唯一标识。
    pub(super) fn assistant_toggle_intermediates(&mut self, msg_id: &str, cx: &mut Context<Self>) {
        self.assistant.ui.toggle_intermediates(msg_id);
        cx.notify();
    }

    /// 模型池无可用对话模型时跳转到「模型管理」工作台；
    /// 否则直接打开「问 AI 设置」右侧抽屉供用户就地选模。
    pub(super) fn assistant_open_model_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat_pool_empty = filter_pool_models(
            &self.state.get_model_manager().list_models(),
            &ModelPickerFilter::chat(),
        )
        .is_empty();
        if should_open_models_category_from_assistant(chat_pool_empty) {
            self.select_category(Category::Models, window, cx);
        } else {
            self.open_assistant_settings_sheet(window, cx);
        }
    }

    /// 注册「问 AI」顶栏与设置抽屉两个独立模型选择器的变更订阅（仅在 `SettingsShell::new` 调用一次）。
    pub(super) fn init_assistant_subscriptions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let model_sub = cx.subscribe_in(
            &self.assistant.model_select,
            window,
            |this, _select, event, window, cx| {
                let SelectEvent::Confirm(selected) = event;
                let next_model = selected.clone().unwrap_or_default().trim().to_string();
                if next_model == this.assistant.model_id {
                    return;
                }
                let effort = this.assistant.reasoning_effort.clone();
                this.assistant_apply_settings(next_model, effort, window, cx);
            },
        );
        let sheet_model_sub = cx.subscribe_in(
            &self.assistant.sheet_model_select,
            window,
            |this, _select, event, window, cx| {
                let SelectEvent::Confirm(selected) = event;
                let next_model = selected.clone().unwrap_or_default().trim().to_string();
                if next_model == this.assistant.model_id {
                    return;
                }
                let effort = this.assistant.reasoning_effort.clone();
                this.assistant_apply_settings(next_model, effort, window, cx);
            },
        );
        self.subscriptions.push(model_sub);
        self.subscriptions.push(sheet_model_sub);
    }

    /// 从后端 `AgentService` 与 `ModelManager` 同步「问 AI」顶栏与抽屉模型选择器及思考深度状态。
    pub(super) fn assistant_sync_model_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let configured = self.state.agent_service().configured_settings();
        let models = self.state.get_model_manager().list_models();
        let labels = ModelPickerLabels::from_state(&self.state);
        let trimmed_id = configured.model_id.trim().to_string();
        let (items, health) =
            build_model_picker_items(&models, &trimmed_id, &ModelPickerFilter::chat(), &labels);
        let sheet_items = items.clone();
        self.assistant.model_id = trimmed_id.clone();
        self.assistant.reasoning_effort = configured.reasoning_effort;
        self.assistant.model_health = health;
        for (select_entity, picker_items) in [
            (&self.assistant.model_select, items),
            (&self.assistant.sheet_model_select, sheet_items),
        ] {
            select_entity.update(cx, |select, cx| {
                select.set_items(SearchableVec::new(picker_items), window, cx);
                if trimmed_id.is_empty() {
                    select.set_selected_index(None, window, cx);
                } else {
                    select.set_selected_value(&trimmed_id, window, cx);
                }
            });
        }
        cx.notify();
    }

    /// 异步串行将「问 AI」对话模型与思考深度配置持久化至 `help-agent-config`，快速连续操作自动合并为最新快照。
    pub(super) fn assistant_apply_settings(
        &mut self,
        model_id: String,
        reasoning_effort: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed_model = model_id.trim().to_string();
        let normalized_effort = reasoning_effort
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        self.assistant.model_id = trimmed_model.clone();
        self.assistant.reasoning_effort = normalized_effort.clone();
        let models = self.state.get_model_manager().list_models();
        let labels = ModelPickerLabels::from_state(&self.state);
        let (items, health) =
            build_model_picker_items(&models, &trimmed_model, &ModelPickerFilter::chat(), &labels);
        let sheet_items = items.clone();
        self.assistant.model_health = health;
        for (select_entity, picker_items) in [
            (&self.assistant.model_select, items),
            (&self.assistant.sheet_model_select, sheet_items),
        ] {
            select_entity.update(cx, |select, cx| {
                select.set_items(SearchableVec::new(picker_items), window, cx);
                if trimmed_model.is_empty() {
                    select.set_selected_index(None, window, cx);
                } else {
                    select.set_selected_value(&trimmed_model, window, cx);
                }
            });
        }
        cx.notify();

        if self.assistant.settings_saving {
            self.assistant.pending_settings_save = Some((trimmed_model, normalized_effort));
            return;
        }
        self.assistant.settings_saving = true;
        self.dispatch_assistant_settings_save(trimmed_model, normalized_effort, window, cx);
    }

    /// 内部派发单次「问 AI」设置落盘任务；完成后若存在排队中的最新快照则继续串行写入。
    fn dispatch_assistant_settings_save(
        &mut self,
        trimmed_model: String,
        normalized_effort: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let payload = serde_json::json!({
            "model_id": trimmed_model,
            "reasoning_effort": normalized_effort.as_deref().unwrap_or(""),
        });
        let config_mgr = self.state.get_config_manager();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = config_mgr
                .apply_settings(HELP_AGENT_CONFIG_ID, payload)
                .await
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let title = this.tr("settings.saveFailed");
                        this.push_settings_error_toast(
                            "assistant-settings-save",
                            &title,
                            &error,
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let title = this.tr("settings.saveFailed");
                        let detail = this.tr("error.internalError");
                        this.push_settings_error_toast(
                            "assistant-settings-save",
                            &title,
                            &detail,
                            window,
                            cx,
                        );
                    }
                }
                if let Some((next_model, next_effort)) = this.assistant.pending_settings_save.take()
                {
                    this.dispatch_assistant_settings_save(next_model, next_effort, window, cx);
                } else {
                    this.assistant.settings_saving = false;
                    this.assistant_sync_model_picker(window, cx);
                }
            });
        })
        .detach();
    }

    /// 打开「问 AI 设置」右侧抽屉：就地选择对话模型、调节思考深度并提供直达「模型管理」的快捷入口。
    pub(super) fn open_assistant_settings_sheet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        self.assistant_sync_model_picker(window, cx);
        let shell = cx.entity().downgrade();
        let state = self.state.clone();
        let title = self.tr("settings.assistant.settingsTitle");

        window.open_sheet(cx, move |sheet, _window, cx| {
            let Some(shell_entity) = shell.upgrade() else {
                return sheet.title(title.clone());
            };
            let (sheet_model_select, health, current_model_id, current_effort) = {
                let guard = shell_entity.read(cx);
                (
                    guard.assistant.sheet_model_select.clone(),
                    guard.assistant.model_health,
                    guard.assistant.model_id.clone(),
                    guard.assistant.reasoning_effort.clone(),
                )
            };

            const EFFORT_OPTIONS: [(Option<&str>, &str); 5] = [
                (
                    None,
                    "components.help-agent-config.options.reasoning_effort.follow",
                ),
                (
                    Some("none"),
                    "components.help-agent-config.options.reasoning_effort.none",
                ),
                (
                    Some("low"),
                    "components.help-agent-config.options.reasoning_effort.low",
                ),
                (
                    Some("medium"),
                    "components.help-agent-config.options.reasoning_effort.medium",
                ),
                (
                    Some("high"),
                    "components.help-agent-config.options.reasoning_effort.high",
                ),
            ];
            let effort_ix = EFFORT_OPTIONS
                .iter()
                .position(|(val, _)| *val == current_effort.as_deref())
                .unwrap_or(0);

            let model_label = tr(&state, "settings.assistant.modelLabel");
            let model_placeholder = if health == ModelSelectionHealth::EmptyPool {
                tr(&state, "settings.models.picker.emptyPool")
            } else {
                tr(&state, "settings.assistant.modelUnset")
            };
            let effort_label = tr(&state, "settings.assistant.reasoningEffortLabel");
            let effort_hint = tr(&state, "settings.assistant.reasoningEffortHint");
            let open_models_label = tr(&state, "settings.assistant.openModelManagement");

            let muted = cx.theme().muted_foreground;
            let warning = cx.theme().warning;

            let health_hint = match health {
                ModelSelectionHealth::Unavailable => {
                    let i18n = state.get_i18n_manager();
                    let msg = i18n.t_args(
                        &i18n.current_language(),
                        "settings.models.picker.unavailable",
                        &[("id", &current_model_id)],
                    );
                    Some((IconName::TriangleAlert, warning, msg))
                }
                ModelSelectionHealth::EmptyPool => Some((
                    IconName::Info,
                    muted,
                    tr(&state, "settings.assistant.noModelPoolHint"),
                )),
                ModelSelectionHealth::Valid | ModelSelectionHealth::Unset => None,
            };

            let shell_for_effort = shell.clone();
            let effort_tabs = TabBar::new("assistant-sheet-reasoning-effort")
                .segmented()
                .small()
                .selected_index(effort_ix)
                .children(
                    EFFORT_OPTIONS
                        .iter()
                        .map(|(_, label_key)| Tab::new().label(tr(&state, label_key))),
                )
                .on_click(move |ix: &usize, window, cx| {
                    let Some((next_effort, _)) = EFFORT_OPTIONS.get(*ix) else {
                        return;
                    };
                    let next_effort = next_effort.map(str::to_string);
                    let _ = shell_for_effort.update(cx, |this, cx| {
                        let model_id = this.assistant.model_id.clone();
                        if this.assistant.reasoning_effort != next_effort {
                            this.assistant_apply_settings(model_id, next_effort, window, cx);
                        }
                    });
                });

            let shell_for_models = shell.clone();
            let footer = h_flex().w_full().justify_end().items_center().child(
                Button::new("assistant-sheet-open-models")
                    .label(open_models_label)
                    .outline()
                    .small()
                    .on_click(move |_, window, cx| {
                        window.close_sheet(cx);
                        let _ = shell_for_models.update(cx, |this, cx| {
                            this.select_category(Category::Models, window, cx);
                        });
                    }),
            );

            sheet
                .title(title.clone())
                .size(rems(26.))
                .child(
                    v_flex()
                        .w_full()
                        .gap_5()
                        .child(
                            v_flex()
                                .w_full()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .text_color(muted)
                                        .child(model_label.clone()),
                                )
                                .child(
                                    Select::new(&sheet_model_select)
                                        .id("assistant-sheet-model-select")
                                        .placeholder(model_placeholder)
                                        .accessibility_label(model_label)
                                        .cleanable(true)
                                        .w_full()
                                        .disabled(health == ModelSelectionHealth::EmptyPool),
                                )
                                .when_some(health_hint, |this, (icon, color, text)| {
                                    this.child(
                                        h_flex()
                                            .id("assistant-sheet-model-hint")
                                            .items_center()
                                            .gap_1p5()
                                            .pt_0p5()
                                            .child(
                                                Icon::new(icon)
                                                    .xsmall()
                                                    .flex_shrink_0()
                                                    .text_color(color),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .text_color(color)
                                                    .child(text),
                                            ),
                                    )
                                }),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .text_color(muted)
                                        .child(effort_label),
                                )
                                .child(effort_tabs)
                                .child(div().text_xs().text_color(muted).child(effort_hint)),
                        ),
                )
                .footer(footer)
        });
    }

    /// 新建空白对话（保留其他会话正在后台生成的在途流），并聚焦提问输入框。
    pub(super) fn assistant_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.assistant.renaming = None;
        self.assistant.ui.start_new_chat();
        self.assistant
            .input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// 切换到指定历史会话，并将消息滚动条重置到底部。
    ///
    /// 参数：`conv_id` - 目标会话 id。
    pub(super) fn assistant_select_conversation(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        if self
            .assistant
            .renaming
            .as_ref()
            .is_some_and(|state| state.conv_id != conv_id)
        {
            self.assistant.renaming = None;
        }
        let service = self.state.agent_service();
        if self.assistant.ui.select_conversation(&service, conv_id) {
            self.assistant
                .scroll_handle
                .set_offset(point(px(0.), px(0.)));
            self.scroll_assistant_to_bottom();
            cx.notify();
        }
    }

    /// 进入指定会话的行内重命名编辑态并全选既有标题。
    ///
    /// 参数：`conv_id` - 目标会话 id；`window`/`cx` - GPUI 上下文。
    pub(super) fn assistant_start_rename(
        &mut self,
        conv_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let service = self.state.agent_service();
        let current_title = self
            .assistant
            .ui
            .summaries
            .iter()
            .find(|item| item.id == conv_id)
            .map(|item| item.title.clone())
            .or_else(|| service.get_conversation(conv_id).map(|conv| conv.title));
        let Some(current_title) = current_title else {
            return;
        };

        // 若是从顶栏触发重命名而历史栏当前收起，自动展开历史栏以显示行内输入框。
        self.assistant.ui.sidebar_open = true;
        let input = cx.new(|cx| InputState::new(window, cx).default_value(current_title));
        input.update(cx, |state, cx| {
            state.focus(window, cx);
            state.select_all(window, cx);
        });
        let target_id = conv_id.to_string();
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |this, _input, event, window, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur
                    if this
                        .assistant
                        .renaming
                        .as_ref()
                        .is_some_and(|state| state.conv_id == target_id) =>
                {
                    this.assistant_commit_rename(window, cx);
                }
                _ => {}
            },
        );
        self.assistant.renaming = Some(RenameConversationState {
            conv_id: conv_id.to_string(),
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// 在后台 Tokio runtime 执行一次异步历史写入并在完成后回到视图线程刷新 UI 状态；
    /// 写入失败时通过常驻错误通知气泡反馈。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文；`op` - 待投递到后台 runtime 的历史写操作 future；
    /// `on_ok` - 写入成功后在视图线程执行的刷新回调。
    fn run_assistant_history_op<T, Fut, OnOk>(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        op: Fut,
        on_ok: OnOk,
    ) where
        T: Send + 'static,
        Fut: std::future::Future<Output = Result<T, String>> + Send + 'static,
        OnOk: FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let _ = sender.send(op.await);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Ok(value)) => on_ok(this, value, cx),
                    Ok(Err(error)) => {
                        let title = this.tr("settings.assistant.historySaveFailedTitle");
                        this.push_settings_error_toast(
                            "assistant-history-save",
                            &title,
                            &error,
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let title = this.tr("settings.assistant.historySaveFailedTitle");
                        let detail = this.tr("settings.assistant.failed");
                        this.push_settings_error_toast(
                            "assistant-history-save",
                            &title,
                            &detail,
                            window,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 提交当前行内重命名输入；若输入去空白后为空则取消重命名保持原标题。
    pub(super) fn assistant_commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rename) = self.assistant.renaming.take() else {
            return;
        };
        let next_title = rename.input.read(cx).value().trim().to_string();
        cx.notify();
        if next_title.is_empty() {
            return;
        }
        let service = self.state.agent_service();
        let conv_id = rename.conv_id;
        self.run_assistant_history_op(
            window,
            cx,
            async move { service.rename_conversation(&conv_id, &next_title).await },
            |this, _, _| {
                let service = this.state.agent_service();
                this.assistant.ui.reload_from_service(&service, false);
            },
        );
    }

    /// 取消当前行内重命名并恢复原标题展示。
    pub(super) fn assistant_cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.assistant.renaming.take().is_some() {
            cx.notify();
        }
    }

    /// 切换指定会话的置顶状态并按 `pinned DESC, updated_at DESC` 重排侧栏。
    ///
    /// 参数：`conv_id` - 目标会话 id；`window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn assistant_toggle_pin(
        &mut self,
        conv_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let service = self.state.agent_service();
        let conv_id = conv_id.to_string();
        self.run_assistant_history_op(
            window,
            cx,
            async move { service.toggle_pin_conversation(&conv_id).await },
            |this, _, _| {
                let service = this.state.agent_service();
                this.assistant.ui.reload_from_service(&service, false);
            },
        );
    }

    /// 删除指定会话：先取消并移除其在途流，再经 `AgentService` 异步删除并刷新视图。
    ///
    /// 参数：`conv_id` - 待删除会话 id；`window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn assistant_delete_conversation(
        &mut self,
        conv_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .assistant
            .renaming
            .as_ref()
            .is_some_and(|state| state.conv_id == conv_id)
        {
            self.assistant.renaming = None;
        }
        self.assistant.ui.abort_and_remove_stream(conv_id);
        cx.notify();
        let service = self.state.agent_service();
        let target_id = conv_id.to_string();
        let target_id_for_ui = target_id.clone();
        self.run_assistant_history_op(
            window,
            cx,
            async move { service.delete_conversation(&target_id).await },
            move |this, _, _| {
                let service = this.state.agent_service();
                if this.assistant.ui.active_conversation_id.as_deref()
                    == Some(target_id_for_ui.as_str())
                {
                    this.assistant.ui.active_conversation_id = None;
                    this.assistant.ui.active = None;
                    this.assistant.ui.reload_from_service(&service, true);
                    if this.assistant.ui.active.is_some() {
                        this.scroll_assistant_to_bottom();
                    }
                } else {
                    this.assistant.ui.reload_from_service(&service, false);
                }
            },
        );
    }

    /// 弹出二次确认对话框，确认后中止全部在途流并清空所有历史会话。
    pub(super) fn assistant_confirm_clear_all(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.entity().downgrade();
        let title = self.tr("settings.assistant.clearAllConfirmTitle");
        let description = self.tr("settings.assistant.clearAllConfirmDesc");
        let cancel_text = self.tr("common.cancel");
        let ok_text = self.tr("settings.assistant.clearAllConfirmOk");
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            alert
                .confirm()
                .title(title.clone())
                .description(description.clone())
                .cancel_text(cancel_text.clone())
                .ok_text(ok_text.clone())
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.assistant_execute_clear_all(window, cx);
                    });
                    true
                })
        });
    }

    /// 执行清空全部历史会话（在关闭弹窗确认后调用）。
    fn assistant_execute_clear_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.assistant.renaming = None;
        self.assistant.ui.abort_all_streams();
        cx.notify();
        let service = self.state.agent_service();
        self.run_assistant_history_op(
            window,
            cx,
            async move { service.clear_all_conversations().await },
            |this, _, _| {
                let service = this.state.agent_service();
                this.assistant.ui.start_new_chat();
                this.assistant.ui.expanded_intermediates.clear();
                this.assistant.ui.reload_from_service(&service, false);
            },
        );
    }

    /// 停止当前激活会话的在途流式生成。
    pub(super) fn assistant_stop_generation(&mut self, cx: &mut Context<Self>) {
        let Some(conv_id) = self.assistant.ui.active_conversation_id.clone() else {
            return;
        };
        if self.assistant.ui.cancel_stream(&conv_id) {
            cx.notify();
        }
    }

    /// 点击空态示例问题按钮，直接以该示例发起提问。
    ///
    /// 参数：`sample_key` - 示例问题对应的 i18n key。
    pub(super) fn assistant_send_sample(
        &mut self,
        sample_key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let question = self.tr(sample_key);
        self.submit_assistant_question(question, false, window, cx);
    }

    /// 复制单条助手消息的纯文本正文到剪贴板，并在该消息按钮上展示短暂行内成功态反馈；
    /// 写入剪贴板失败时通过错误通知气泡提示。
    ///
    /// 参数：`msg_id` - 消息唯一标识；`content` - 纯文本正文；`window`/`cx` - GPUI 上下文。
    pub(super) fn assistant_copy_message(
        &mut self,
        msg_id: &str,
        content: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_id = msg_id.to_string();
        self.assistant.ui.copied_message_id = Some(target_id.clone());
        self.copy_text_quiet(content, window, cx);
        cx.notify();

        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |this, cx| {
                if this.assistant.ui.copied_message_id.as_deref() == Some(target_id.as_str()) {
                    this.assistant.ui.copied_message_id = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 发送提问框中的当前问题（仅在用户消息成功持久化后再清空输入框）。
    pub(super) fn ask_assistant(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let question = self.assistant.input.read(cx).value().trim().to_string();
        if question.is_empty()
            || self.assistant.ui.submitting
            || self.assistant.ui.is_streaming_active()
        {
            return;
        }
        self.submit_assistant_question(question, true, window, cx);
    }

    /// 将一条提问异步持久化到目标会话，并启动绑定到该 `conversation_id` 的流式生成任务。
    fn submit_assistant_question(
        &mut self,
        question: String,
        clear_input: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let question = question.trim().to_string();
        if question.is_empty()
            || self.assistant.ui.submitting
            || self.assistant.ui.is_streaming_active()
        {
            return;
        }
        let service = self.state.agent_service();
        let target_conv_id_req = self.assistant.ui.active_conversation_id.clone();
        // 先读取既有有效历史作为多轮上下文，避免当前新提问在 history 与 question 中重复出现。
        let history = target_conv_id_req
            .as_deref()
            .map(|id| service.build_model_history(id, MAX_CONTEXT_MESSAGES))
            .unwrap_or_default();
        let model_ready = service.is_model_configured();
        let no_model_notice = (!model_ready).then(|| self.tr("settings.assistant.noModel"));
        let navigation = if model_ready {
            self.assistant_navigation()
        } else {
            Vec::new()
        };
        let triggers = if model_ready {
            self.state.collect_triggers()
        } else {
            HashMap::new()
        };
        let plugins = if model_ready {
            self.state.collect_agent_plugins()
        } else {
            Vec::new()
        };

        self.assistant.ui.submitting = true;
        cx.notify();

        let (sender, receiver) = oneshot::channel();
        let service_bg = service.clone();
        let question_bg = question.clone();
        let target_conv_id_bg = target_conv_id_req.clone();
        runtime::spawn(async move {
            let user_res = service_bg
                .append_user_message(target_conv_id_bg.as_deref(), &question_bg)
                .await;
            let result = match (user_res, no_model_notice) {
                (Ok((conv, target_conv_id)), Some(notice)) => {
                    let assistant_res = service_bg
                        .append_assistant_message(
                            &target_conv_id,
                            notice,
                            Vec::new(),
                            Vec::new(),
                            true,
                            false,
                        )
                        .await;
                    Ok((conv, target_conv_id, Some(assistant_res)))
                }
                (Ok((conv, target_conv_id)), None) => Ok((conv, target_conv_id, None)),
                (Err(error), _) => Err(error),
            };
            let _ = sender.send(result);
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.assistant.ui.submitting = false;
                let (conv, target_conv_id, no_model_res) = match result {
                    Ok(Ok(payload)) => payload,
                    Ok(Err(error)) => {
                        let title = this.tr("settings.assistant.historySaveFailedTitle");
                        this.push_settings_error_toast(
                            "assistant-submit",
                            &title,
                            &error,
                            window,
                            cx,
                        );
                        cx.notify();
                        return;
                    }
                    Err(_) => {
                        let title = this.tr("settings.assistant.historySaveFailedTitle");
                        let detail = this.tr("settings.assistant.failed");
                        this.push_settings_error_toast(
                            "assistant-submit",
                            &title,
                            &detail,
                            window,
                            cx,
                        );
                        cx.notify();
                        return;
                    }
                };

                if clear_input {
                    this.assistant
                        .input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    this.assistant.ui.input_has_text = false;
                    this.assistant_manual_search_task = None;
                    this.assistant.ui.direct_jump_hits.clear();
                }

                let still_on_target =
                    this.assistant.ui.active_conversation_id == target_conv_id_req;
                if still_on_target {
                    this.assistant.ui.active_conversation_id = Some(target_conv_id.clone());
                    this.assistant.ui.active = Some(conv);
                }
                this.assistant.ui.reload_summaries_from_service(&service);
                if still_on_target {
                    this.scroll_assistant_to_bottom();
                }

                if let Some(assistant_res) = no_model_res {
                    match assistant_res {
                        Ok(_) => this.assistant.ui.reload_from_service(&service, false),
                        Err(error) => {
                            let title = this.tr("settings.assistant.historySaveFailedTitle");
                            this.push_settings_error_toast(
                                "assistant-submit",
                                &title,
                                &error,
                                window,
                                cx,
                            );
                        }
                    }
                    if still_on_target {
                        this.scroll_assistant_to_bottom();
                    }
                    cx.notify();
                    return;
                }

                let stream = spawn_assistant_stream(
                    &service,
                    AgentTurnRequest {
                        conv_id: target_conv_id.clone(),
                        question,
                        navigation,
                        triggers,
                        plugins,
                        history,
                    },
                    window,
                    cx,
                );
                this.assistant.ui.streams.insert(target_conv_id, stream);
                cx.notify();
            });
        })
        .detach();
    }

    /// 接收前台流式事件泵回传的事件，隔离非活动会话并在底部容差内智能滚底；
    /// 收到工具发出的 `UiAction` 时执行即时页面导航或弹出受控操作确认对话框。
    pub(super) fn on_assistant_stream_event(
        &mut self,
        conv_id: &str,
        message: &AgentTurnEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let AgentStreamEvent::UiAction(action) = &message.event {
            if self.assistant.ui.active_conversation_id.as_deref() == Some(conv_id) {
                match action {
                    AgentUiAction::NavigateComponent {
                        component_id,
                        field_key,
                    } => {
                        self.select_component(component_id, field_key.clone(), window, cx);
                    }
                    AgentUiAction::NavigatePage { page } => {
                        self.navigate_to_page_id(page, window, cx);
                    }
                    AgentUiAction::RequestActionConfirm { proposal } => {
                        self.open_agent_action_confirm_dialog(proposal.clone(), window, cx);
                    }
                }
            }
            return;
        }

        let was_near_bottom = if self.page == Page::Assistant
            && self.assistant.ui.active_conversation_id.as_deref() == Some(conv_id)
        {
            let offset_y = f32::from(self.assistant.scroll_handle.offset().y);
            let max_y = f32::from(self.assistant.scroll_handle.max_offset().y);
            is_near_bottom(offset_y, max_y, BOTTOM_FOLLOW_TOLERANCE_PX)
        } else {
            false
        };

        let service = self.state.agent_service();
        let outcome = self.assistant.ui.apply_stream_event(
            conv_id,
            &message.event,
            &message.persist_outcome,
            |active_id, query| service.history_snapshot(active_id, query, false),
        );
        if let Some(error) = outcome.persist_error {
            let title = self.tr("settings.assistant.historySaveFailedTitle");
            self.push_settings_error_toast("assistant-stream-persist", &title, &error, window, cx);
        }
        if outcome.scroll_active && self.page == Page::Assistant {
            self.assistant.ui.follow_bottom = was_near_bottom;
            if was_near_bottom {
                self.assistant.scroll_handle.scroll_to_bottom();
            }
        }
        if outcome.notify_view {
            cx.notify();
        }
    }

    /// 弹出 AI 提议修改配置或执行应用控制的确认对话框，仅在用户点击确认后才交由后端执行。
    ///
    /// 参数：`proposal` - 待用户确认的提案载荷；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    fn open_agent_action_confirm_dialog(
        &mut self,
        proposal: AgentActionProposal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (title, confirm_label, confirm_variant, reason, summary_lines) = match &proposal {
            AgentActionProposal::UpdateSettings {
                component_name,
                items,
                reason,
                ..
            } => {
                let title = self.tr("settings.assistant.confirmDialogTitleSettings");
                let confirm_label = self.tr("settings.assistant.confirmDialogApply");
                let mut lines = vec![(
                    self.tr("settings.assistant.confirmDialogComponent"),
                    component_name.clone(),
                )];
                for item in items {
                    let old_text = format_setting_preview_value(&item.old_value);
                    let new_text = format_setting_preview_value(&item.new_value);
                    lines.push((
                        format!("{} ({})", item.field_label, item.field_key),
                        format!("{old_text} → {new_text}"),
                    ));
                }
                (
                    title,
                    confirm_label,
                    ButtonVariant::Primary,
                    reason.clone(),
                    lines,
                )
            }
            AgentActionProposal::AppAction { action, reason } => {
                let title = self.tr("settings.assistant.confirmDialogTitleAction");
                let (action_desc, confirm_label, confirm_variant) = match action {
                    AgentAppAction::TogglePlugin {
                        plugin_name,
                        enabled,
                        ..
                    } => {
                        let key = if *enabled {
                            "settings.assistant.confirmActionEnablePlugin"
                        } else {
                            "settings.assistant.confirmActionDisablePlugin"
                        };
                        (
                            self.tr(key).replace("{name}", plugin_name),
                            self.tr("settings.assistant.confirmDialogExecute"),
                            ButtonVariant::Primary,
                        )
                    }
                    AgentAppAction::SetComponentEnabled {
                        component_name,
                        enabled,
                        ..
                    } => {
                        let key = if *enabled {
                            "settings.assistant.confirmActionEnableComponent"
                        } else {
                            "settings.assistant.confirmActionDisableComponent"
                        };
                        (
                            self.tr(key).replace("{name}", component_name),
                            self.tr("settings.assistant.confirmDialogExecute"),
                            ButtonVariant::Primary,
                        )
                    }
                    AgentAppAction::ResetComponentSettings { component_name, .. } => (
                        self.tr("settings.assistant.confirmActionResetComponent")
                            .replace("{name}", component_name),
                        self.tr("settings.assistant.confirmDialogReset"),
                        ButtonVariant::Danger,
                    ),
                    AgentAppAction::RefreshCandidates => (
                        self.tr("settings.assistant.confirmActionRefreshCandidates"),
                        self.tr("settings.assistant.confirmDialogExecute"),
                        ButtonVariant::Primary,
                    ),
                    AgentAppAction::ShowSearchWindow => (
                        self.tr("settings.assistant.confirmActionShowSearch"),
                        self.tr("settings.assistant.confirmDialogExecute"),
                        ButtonVariant::Primary,
                    ),
                };
                (
                    title,
                    confirm_label,
                    confirm_variant,
                    reason.clone(),
                    vec![(
                        self.tr("settings.assistant.confirmDialogChanges"),
                        action_desc,
                    )],
                )
            }
        };

        let cancel_label = self.tr("settings.assistant.confirmDialogCancel");
        let reason_label = self.tr("settings.assistant.confirmDialogReason");
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            let ok_view = view.clone();
            let proposal = proposal.clone();
            let cancel_text = cancel_label.clone();
            let ok_text = confirm_label.clone();
            let border = cx.theme().border;
            let muted = cx.theme().muted_foreground;
            let secondary = cx.theme().secondary;
            let radius = cx.theme().radius;

            let mut body = v_flex().w_full().gap_3().child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(reason_label.clone()),
                    )
                    .child(div().text_sm().child(reason.clone())),
            );
            let mut details = v_flex()
                .w_full()
                .gap_1p5()
                .p_3()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(secondary);
            for (label, value) in &summary_lines {
                details = details.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_start()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(muted)
                                .child(label.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_medium()
                                .child(value.clone()),
                        ),
                );
            }
            body = body.child(details);

            dialog
                .width(window.rem_size() * 31.)
                .centered()
                .overlay_closable(false)
                .title(title.clone())
                .child(body)
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .child(
                            DialogClose::new()
                                .trigger(|button| button.label(cancel_text).outline()),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("assistant-action-confirm-ok")
                                    .label(ok_text)
                                    .with_variant(confirm_variant),
                            ),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let _ = ok_view.update(cx, |this, cx| {
                        this.execute_confirmed_agent_proposal(proposal.clone(), window, cx);
                    });
                    true
                })
        });
    }

    /// 异步执行用户已确认的 AI 控制提案，并在完成后同步刷新相关设置页视图与状态反馈。
    ///
    /// 参数：`proposal` - 用户批准的提案；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    fn execute_confirmed_agent_proposal(
        &mut self,
        proposal: AgentActionProposal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        let target_component = match &proposal {
            AgentActionProposal::UpdateSettings { component_id, .. } => Some(component_id.clone()),
            AgentActionProposal::AppAction {
                action:
                    AgentAppAction::ResetComponentSettings { component_id, .. }
                    | AgentAppAction::SetComponentEnabled { component_id, .. },
                ..
            } => Some(component_id.clone()),
            _ => None,
        };
        let touches_plugins = matches!(
            &proposal,
            AgentActionProposal::AppAction {
                action: AgentAppAction::TogglePlugin { .. },
                ..
            }
        );
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let _ = sender.send(state.execute_agent_action_proposal(&proposal).await);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Ok(())) => {
                    this.components = this.state.get_config_manager().get_all_components();
                    if let Some(cid) = target_component.as_deref()
                        && this.page == Page::Component
                        && this.form.selected_component.as_deref() == Some(cid)
                        && !this.form.dirty
                    {
                        this.load_component(window, cx);
                    }
                    if touches_plugins {
                        this.reload_plugins(cx);
                    }
                    let msg = this.tr("settings.assistant.actionApplied");
                    this.push_settings_success_toast("assistant-action", None, msg, window, cx);
                    cx.notify();
                }
                Ok(Err(error)) => {
                    let title = this.tr("settings.assistant.actionFailedTitle");
                    this.push_settings_error_toast(
                        "assistant-action-err",
                        &title,
                        &error,
                        window,
                        cx,
                    );
                    cx.notify();
                }
                Err(_) => {
                    let title = this.tr("settings.assistant.actionFailedTitle");
                    let detail = this.tr("settings.assistant.failed");
                    this.push_settings_error_toast(
                        "assistant-action-err",
                        &title,
                        &detail,
                        window,
                        cx,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 后台流式通道在未收到终态事件前意外关闭时的兜底清理，防止界面卡死在「停止生成」，
    /// 并通过常驻错误通知气泡告知用户回复中断。
    pub(super) fn on_assistant_stream_disconnected(
        &mut self,
        conv_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.assistant.ui.finish_unexpected_disconnect(conv_id) {
            let title = self.tr("settings.assistant.streamDisconnectedTitle");
            let detail = self.tr("settings.assistant.failed");
            self.push_settings_error_toast(
                "assistant-stream-disconnect",
                &title,
                &detail,
                window,
                cx,
            );
            cx.notify();
        }
    }

    /// AI 助手页：可折叠左右双栏历史管理 + 实时流式消息区 + 停止生成。
    pub(super) fn render_assistant(&self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let secondary = cx.theme().secondary;
        let list_hover = cx.theme().list_hover;
        let radius = cx.theme().radius;

        let assistant = self.assistant();
        let sidebar_open = assistant.sidebar_open;
        let active_conv = assistant.active.as_ref();
        let active_stream = assistant.active_stream();
        let model_ready = self.assistant.model_health == ModelSelectionHealth::Valid;

        let header_title: String = active_conv
            .map(|conv| conv.title.clone())
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| self.tr("settings.assistant.title"));
        let active_conv_id = active_conv.map(|conv| conv.id.clone());

        let mut messages_inner = v_flex()
            .id("assistant-messages-scroll")
            .size_full()
            .min_w_0()
            .overflow_y_scroll()
            .track_scroll(self.assistant_scroll_handle())
            .px_6()
            .py_5()
            .gap_3p5();

        let is_empty_chat =
            active_conv.is_none_or(|conv| conv.messages.is_empty()) && active_stream.is_none();
        if is_empty_chat {
            messages_inner = messages_inner.child(self.render_assistant_empty_state(cx));
        } else {
            if let Some(conv) = active_conv {
                for message in &conv.messages {
                    messages_inner =
                        messages_inner.child(self.render_assistant_history_message(message, cx));
                }
            }
            if let Some(stream) = active_stream {
                messages_inner =
                    messages_inner.child(self.render_assistant_streaming_bubble(stream, cx));
            }
        }

        let input_empty = !assistant.input_has_text;
        let send_or_stop = if let Some(stream) = active_stream {
            Button::new("assistant-stop")
                .icon(IconName::Square)
                .label(self.tr(if stream.cancelling {
                    "settings.assistant.stopping"
                } else {
                    "settings.assistant.stop"
                }))
                .danger()
                .outline()
                .disabled(stream.cancelling)
                .loading(stream.cancelling)
                .on_click(cx.listener(|this, _, _, cx| this.assistant_stop_generation(cx)))
        } else {
            Button::new("assistant-send")
                .label(self.tr("settings.assistant.send"))
                .primary()
                .disabled(input_empty || assistant.submitting)
                .on_click(cx.listener(|this, _, window, cx| this.ask_assistant(window, cx)))
        };

        let title_widget: AnyElement = if let Some(conv_id) = active_conv_id {
            let rename_tooltip = self.tr("settings.assistant.rename");
            div()
                .id("assistant-active-title")
                .min_w_0()
                .px_2()
                .py_0p5()
                .rounded(radius)
                .hover(move |style| style.bg(list_hover))
                .tooltip(move |window, cx| Tooltip::new(rename_tooltip.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.assistant_start_rename(&conv_id, window, cx);
                }))
                .child(
                    div()
                        .truncate()
                        .text_lg()
                        .font_semibold()
                        .text_color(cx.theme().foreground)
                        .child(header_title),
                )
                .into_any_element()
        } else {
            div()
                .min_w_0()
                .truncate()
                .text_lg()
                .font_semibold()
                .text_color(cx.theme().foreground)
                .child(header_title)
                .into_any_element()
        };

        let sidebar_toggle = Button::new("assistant-toggle-sidebar")
            .icon(if sidebar_open {
                IconName::PanelLeftClose
            } else {
                IconName::PanelLeftOpen
            })
            .ghost()
            .small()
            .tooltip(self.tr(if sidebar_open {
                "settings.assistant.collapseSidebar"
            } else {
                "settings.assistant.expandSidebar"
            }))
            .on_click(cx.listener(|this, _, _, cx| {
                this.assistant_toggle_sidebar(cx);
            }))
            .into_any_element();

        let header_trailing = h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_1p5()
            .child(
                div().w(rems(14.)).child(
                    Select::new(&self.assistant.model_select)
                        .id("assistant-quick-model-select")
                        .placeholder(self.tr(
                            if self.assistant.model_health == ModelSelectionHealth::EmptyPool {
                                "settings.models.picker.emptyPool"
                            } else {
                                "settings.assistant.modelUnset"
                            },
                        ))
                        .accessibility_label(self.tr("settings.assistant.modelLabel"))
                        .small()
                        .cleanable(true)
                        .w_full()
                        .disabled(self.assistant.model_health == ModelSelectionHealth::EmptyPool),
                ),
            )
            .child(
                Button::new("assistant-open-settings")
                    .icon(IconName::Settings)
                    .ghost()
                    .small()
                    .accessibility_label(self.tr("settings.assistant.settingsButton"))
                    .tooltip(self.tr("settings.assistant.settingsButton"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_assistant_settings_sheet(window, cx);
                    })),
            )
            .child(
                Button::new("assistant-top-new-chat")
                    .icon(IconName::Plus)
                    .label(self.tr("settings.assistant.newChat"))
                    .outline()
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.assistant_new_chat(window, cx);
                    })),
            )
            .into_any_element();

        let right_pane = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .child(chrome::render_page_header_with(
                Some(sidebar_toggle),
                title_widget,
                None,
                None,
                Some(header_trailing),
                true,
                cx,
            ))
            .when(!model_ready, |this| {
                let (banner_icon, banner_color, banner_text) = match self.assistant.model_health {
                    ModelSelectionHealth::Unavailable => (
                        IconName::TriangleAlert,
                        cx.theme().warning,
                        self.tr_args(
                            "settings.models.picker.unavailable",
                            &[("id", &self.assistant.model_id)],
                        ),
                    ),
                    ModelSelectionHealth::EmptyPool => (
                        IconName::Info,
                        muted,
                        self.tr("settings.assistant.noModelPoolHint"),
                    ),
                    _ => (IconName::Info, muted, self.tr("settings.assistant.noModel")),
                };
                this.child(
                    h_flex()
                        .id("assistant-no-model-banner")
                        .flex_shrink_0()
                        .px_5()
                        .py_2()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .bg(secondary)
                        .border_b_1()
                        .border_color(border)
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(Icon::new(banner_icon).small().text_color(banner_color))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(banner_color)
                                        .child(banner_text),
                                ),
                        )
                        .child(
                            Button::new("assistant-configure-model")
                                .label(self.tr(
                                    if self.assistant.model_health
                                        == ModelSelectionHealth::EmptyPool
                                    {
                                        "settings.models.picker.goToModels"
                                    } else {
                                        "settings.assistant.modelUnset"
                                    },
                                ))
                                .outline()
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.assistant_open_model_settings(window, cx);
                                })),
                        )
                        .test_support(),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(messages_inner)
                    .vertical_scrollbar(self.assistant_scroll_handle()),
            )
            .child(
                v_flex()
                    .flex_shrink_0()
                    .px_5()
                    .py_3()
                    .gap_1p5()
                    .bg(secondary)
                    .border_t_1()
                    .border_color(border)
                    .when(!self.assistant().direct_jump_hits.is_empty(), |this| {
                        let hits = self.assistant().direct_jump_hits.clone();
                        let label = self.tr("settings.assistant.directJump");
                        let mut strip = h_flex()
                            .w_full()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(div().text_xs().text_color(muted).child(label));
                        for hit in hits {
                            let chip_label = if hit.component_name.is_empty() {
                                hit.label.clone()
                            } else {
                                format!("{} · {}", hit.component_name, hit.label)
                            };
                            let comp_id = hit.component_id.clone();
                            let field_key = hit.field_key.clone();
                            strip = strip.child(
                                Button::new(format!(
                                    "assistant-direct-jump-{}-{}",
                                    hit.component_id, hit.field_key
                                ))
                                .label(chip_label)
                                .outline()
                                .xsmall()
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.reveal_component_field(
                                            &comp_id,
                                            Some(field_key.clone()),
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            );
                        }
                        this.child(strip)
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2p5()
                            .items_end()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Textarea::new(self.assistant_input()).w_full()),
                            )
                            .child(div().flex_shrink_0().child(send_or_stop)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(self.tr("settings.assistant.enterHint")),
                    ),
            );

        h_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .items_stretch()
            .when(sidebar_open, |this| {
                this.child(self.render_assistant_history_sidebar(cx))
            })
            .child(right_pane)
            .into_any_element()
    }

    /// 渲染「问 AI」左侧历史会话管理栏。
    fn render_assistant_history_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let primary = cx.theme().primary;
        let list_hover = cx.theme().list_hover;
        let sidebar_accent = cx.theme().sidebar_accent;
        let radius = cx.theme().radius;

        let assistant = self.assistant();
        let now_ms = now_millis();
        let view_weak = cx.entity().downgrade();
        let labels = ConversationMenuLabels {
            rename: self.tr("settings.assistant.rename").into(),
            pin: self.tr("settings.assistant.pin").into(),
            unpin: self.tr("settings.assistant.unpin").into(),
            delete: self.tr("settings.assistant.delete").into(),
        };
        let more_tooltip: SharedString = self.tr("settings.assistant.moreActions").into();

        let mut list = v_flex()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .id("assistant-history-list")
            .px_2()
            .py_1p5()
            .gap_1();

        if assistant.summaries.is_empty() {
            let empty_key = if assistant.search_query.trim().is_empty() {
                "settings.assistant.historyEmpty"
            } else {
                "settings.assistant.searchNoMatches"
            };
            list = list.child(
                div()
                    .px_2p5()
                    .py_6()
                    .text_xs()
                    .text_color(muted)
                    .child(self.tr(empty_key)),
            );
        } else {
            for summary in &assistant.summaries {
                let conv_id = summary.id.clone();
                let selected =
                    assistant.active_conversation_id.as_deref() == Some(conv_id.as_str());
                let is_streaming = assistant.streams.contains_key(conv_id.as_str());
                let is_renaming = self
                    .renaming_conversation()
                    .is_some_and(|(id, _)| id == conv_id.as_str());
                let relative_time =
                    format_relative_time(now_ms, summary.updated_at, |k| self.tr(k));

                let menu_view_ctx = view_weak.clone();
                let menu_id_ctx = conv_id.clone();
                let pinned = summary.pinned;
                let labels_ctx = labels.clone();

                let body: AnyElement = if let Some((_, rename_input)) = self
                    .renaming_conversation()
                    .filter(|(id, _)| *id == conv_id.as_str())
                {
                    div()
                        .flex_1()
                        .min_w_0()
                        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            if event.keystroke.key.eq_ignore_ascii_case("escape")
                                && !this.is_renaming_composing(cx)
                            {
                                this.assistant_cancel_rename(cx);
                                cx.stop_propagation();
                            }
                        }))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(Input::new(rename_input).small().w_full())
                        .into_any_element()
                } else {
                    let select_id = conv_id.clone();
                    v_flex()
                        .id(format!("assistant-conv-select-{conv_id}"))
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.assistant_select_conversation(&select_id, cx);
                        }))
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_1()
                                .when(pinned, |this| {
                                    this.child(
                                        Icon::empty().data(PIN_SVG).xsmall().text_color(primary),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .when(selected, |this| this.font_semibold())
                                        .when(!selected, |this| this.font_medium())
                                        .child(summary.title.clone()),
                                ),
                        )
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_1p5()
                                .when(is_streaming, |this| this.child(Spinner::new().xsmall()))
                                .child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(relative_time),
                                ),
                        )
                        .into_any_element()
                };

                let menu_view_btn = view_weak.clone();
                let menu_id_btn = conv_id.clone();
                let labels_btn = labels.clone();

                let row = h_flex()
                    .id(format!("assistant-conv-row-{conv_id}"))
                    .w_full()
                    .min_w_0()
                    .px_2()
                    .py_1p5()
                    .gap_1()
                    .items_center()
                    .rounded(radius)
                    .when(selected, |this| this.bg(sidebar_accent))
                    .when(!selected, |this| {
                        this.hover(move |style| style.bg(list_hover))
                    })
                    .child(body)
                    .when(!is_renaming, |this| {
                        this.child(
                            Button::new(format!("assistant-conv-more-{conv_id}"))
                                .icon(IconName::Ellipsis)
                                .ghost()
                                .xsmall()
                                .tooltip(more_tooltip.clone())
                                .dropdown_menu_with_anchor(
                                    Anchor::TopRight,
                                    move |menu, _window, _cx| {
                                        build_conversation_menu(
                                            menu,
                                            menu_view_btn.clone(),
                                            menu_id_btn.clone(),
                                            pinned,
                                            labels_btn.clone(),
                                        )
                                    },
                                ),
                        )
                    })
                    .context_menu(move |menu, _window, _cx| {
                        build_conversation_menu(
                            menu,
                            menu_view_ctx.clone(),
                            menu_id_ctx.clone(),
                            pinned,
                            labels_ctx.clone(),
                        )
                    });

                list = list.child(row);
            }
        }

        v_flex()
            .w_56()
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .border_r_1()
            .border_color(border)
            .child(
                v_flex()
                    .flex_shrink_0()
                    .p_2p5()
                    .gap_2()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        Button::new("assistant-sidebar-new-chat")
                            .icon(IconName::Plus)
                            .label(self.tr("settings.assistant.newChat"))
                            .outline()
                            .small()
                            .w_full()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.assistant_new_chat(window, cx);
                            })),
                    )
                    .child(
                        Input::new(self.assistant_search_input())
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small().text_color(muted))
                            .w_full(),
                    ),
            )
            .child(list)
            .when(assistant.total_count > 0, |this| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .p_2()
                        .border_t_1()
                        .border_color(border)
                        .child(
                            Button::new("assistant-clear-all")
                                .icon(Icon::empty().data(TRASH_SVG))
                                .label(self.tr("settings.assistant.clearAll"))
                                .danger()
                                .ghost()
                                .small()
                                .w_full()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.assistant_confirm_clear_all(window, cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    /// 渲染空对话欢迎区与三个可一键发送的示例提问按钮。
    fn render_assistant_empty_state(&self, cx: &mut Context<Self>) -> AnyElement {
        const SAMPLES: [&str; 3] = [
            "settings.assistant.sample1",
            "settings.assistant.sample2",
            "settings.assistant.sample3",
        ];
        let muted = cx.theme().muted_foreground;

        let mut samples = v_flex().items_start().gap_2().pt_2();
        for &sample_key in &SAMPLES {
            samples = samples.child(
                Button::new(assistant_sample_element_id(sample_key))
                    .label(self.tr(sample_key))
                    .outline()
                    .small()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.assistant_send_sample(sample_key, window, cx);
                    })),
            );
        }

        v_flex()
            .w_full()
            .max_w(rems(38.))
            .py_6()
            .gap_2()
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .child(self.tr("settings.assistant.title")),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(self.tr("settings.assistant.subtitle")),
            )
            .child(
                div()
                    .pt_1()
                    .text_xs()
                    .text_color(muted)
                    .child(self.tr("settings.assistant.empty")),
            )
            .child(samples)
            .into_any_element()
    }

    /// 渲染一条已持久化的历史消息气泡（含过渡过程折叠、设置引用、纯文本复制与停止底注）。
    fn render_assistant_history_message(
        &self,
        message: &AssistantHistoryMessage,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let secondary = cx.theme().secondary;
        let background = cx.theme().background;
        let danger = cx.theme().danger;
        let radius_lg = cx.theme().radius_lg;

        if message.role == AssistantMessageRole::User {
            return h_flex()
                .w_full()
                .min_w_0()
                .justify_end()
                .child(
                    div()
                        .min_w_0()
                        .max_w(rems(40.))
                        .px_4()
                        .py_2p5()
                        .rounded(radius_lg)
                        .bg(secondary)
                        .text_sm()
                        .child(message.content.clone()),
                )
                .into_any_element();
        }

        let msg_id = message.id.clone();
        let has_intermediates = !message.intermediates.is_empty();
        let expanded = self.assistant().is_intermediates_expanded(&msg_id);
        let copy_content = message.content.clone();
        let show_copy = !message.is_error && !copy_content.trim().is_empty();
        let copied = self.assistant().copied_message_id.as_deref() == Some(msg_id.as_str());

        let mut bubble = v_flex()
            .min_w_0()
            .max_w(rems(42.))
            .gap_2()
            .px_4()
            .py_3()
            .rounded(radius_lg)
            .bg(background)
            .border_1()
            .border_color(if message.is_error { danger } else { border });

        if has_intermediates {
            let toggle_id = msg_id.clone();
            let toggle_label = self
                .tr("settings.assistant.intermediatesToggle")
                .replace("{count}", &message.intermediates.len().to_string());
            bubble = bubble.child(
                v_flex()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .id(format!("assistant-inter-toggle-{msg_id}"))
                            .items_center()
                            .gap_1()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.assistant_toggle_intermediates(&toggle_id, cx);
                            }))
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall()
                                .text_color(muted),
                            )
                            .child(div().text_xs().text_color(muted).child(toggle_label)),
                    )
                    .when(expanded, |this| {
                        this.child(
                            v_flex()
                                .min_w_0()
                                .pl_3()
                                .gap_1()
                                .border_l_2()
                                .border_color(border)
                                .children(message.intermediates.iter().map(|step| {
                                    div()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(step.clone())
                                })),
                        )
                    }),
            );
        }

        if !message.content.trim().is_empty() {
            bubble = bubble.child(
                div()
                    .min_w_0()
                    .text_sm()
                    .when(message.is_error, |this| this.text_color(danger))
                    .child(message.content.clone()),
            );
        }

        if !message.references.is_empty() {
            let mut refs = h_flex().flex_wrap().gap_1p5();
            for (index, reference) in message.references.iter().enumerate() {
                let label = if reference.field_label.is_empty() {
                    reference.component_name.clone()
                } else {
                    format!("{} · {}", reference.component_name, reference.field_label)
                };
                let ref_id = assistant_reference_element_id(&msg_id, &message.references, index);
                let reference = reference.clone();
                refs = refs.child(
                    Button::new(ref_id)
                        .label(label)
                        .outline()
                        .xsmall()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.jump_to_reference(&reference, window, cx)
                        })),
                );
            }
            bubble = bubble.child(refs);
        }

        if message.stopped || show_copy {
            let copy_id = msg_id.clone();
            bubble = bubble.child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .pt_0p5()
                    .child(div().when(message.stopped, |this| {
                        this.text_xs()
                            .text_color(muted)
                            .child(self.tr("settings.assistant.stoppedNote"))
                    }))
                    .when(show_copy, |this| {
                        this.child(
                            Button::new(format!("assistant-copy-{copy_id}"))
                                .icon(if copied {
                                    IconName::Check
                                } else {
                                    IconName::Copy
                                })
                                .label(self.tr(if copied {
                                    "settings.assistant.copied"
                                } else {
                                    "settings.assistant.copy"
                                }))
                                .ghost()
                                .xsmall()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.assistant_copy_message(
                                        &copy_id,
                                        &copy_content,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    }),
            );
        }

        h_flex()
            .w_full()
            .min_w_0()
            .justify_start()
            .child(bubble)
            .into_any_element()
    }

    /// 渲染当前会话正在生成中的流式助手气泡（实时过渡语、非空白流式正文与工具状态）。
    fn render_assistant_streaming_bubble(
        &self,
        stream: &ActiveAssistantStream,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let background = cx.theme().background;
        let radius_lg = cx.theme().radius_lg;

        let has_intermediates = !stream.streaming_intermediates.is_empty();
        let has_text = !stream.streaming_text.trim().is_empty();
        let status_label = if let Some(tool_name) = stream.running_tool.as_deref() {
            Some(self.tr(tool_running_i18n_key(tool_name)))
        } else if stream.cancelling {
            Some(self.tr("settings.assistant.stopping"))
        } else if !has_text && !has_intermediates {
            Some(self.tr("settings.assistant.thinking"))
        } else {
            None
        };

        let mut bubble = v_flex()
            .min_w_0()
            .max_w(rems(42.))
            .gap_2()
            .px_4()
            .py_3()
            .rounded(radius_lg)
            .bg(background)
            .border_1()
            .border_color(border);

        if has_intermediates {
            bubble = bubble.child(
                v_flex()
                    .min_w_0()
                    .pl_3()
                    .gap_1()
                    .border_l_2()
                    .border_color(border)
                    .children(stream.streaming_intermediates.iter().map(|step| {
                        div()
                            .min_w_0()
                            .text_xs()
                            .text_color(muted)
                            .child(step.clone())
                    })),
            );
        }

        if has_text {
            bubble = bubble.child(
                div()
                    .min_w_0()
                    .text_sm()
                    .child(stream.streaming_text.clone()),
            );
        }

        if let Some(label) = status_label {
            bubble = bubble.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Spinner::new().small())
                    .child(div().text_xs().text_color(muted).child(label)),
            );
        }

        h_flex()
            .w_full()
            .min_w_0()
            .justify_start()
            .child(bubble)
            .into_any_element()
    }
}

/// 会话列表操作菜单的本地化标签集合（供行尾 `···` 与右键 `ContextMenu` 共享）。
///
/// 仅限 `assistant.rs` 内构造并传入 `build_conversation_menu`。
#[derive(Clone)]
struct ConversationMenuLabels {
    /// 「重命名」菜单项文案。
    rename: SharedString,
    /// 「置顶」菜单项文案。
    pin: SharedString,
    /// 「取消置顶」菜单项文案。
    unpin: SharedString,
    /// 「删除」危险菜单项文案。
    delete: SharedString,
}

/// 组装历史会话行的通用弹出菜单（行尾 `···` 下拉与右键上下文菜单共享实现）。
///
/// 参数：`menu` - 待填充的 `PopupMenu`；`view` - `SettingsShell` 弱引用；
/// `conv_id` - 目标会话 id；`pinned` - 当前置顶状态；`labels` - 本地化操作文案。
/// 返回：追加重命名、置顶/取消置顶与删除操作项后的 `PopupMenu`。
fn build_conversation_menu(
    menu: PopupMenu,
    view: WeakEntity<SettingsShell>,
    conv_id: String,
    pinned: bool,
    labels: ConversationMenuLabels,
) -> PopupMenu {
    let rename_id = conv_id.clone();
    let rename_view = view.clone();
    let pin_id = conv_id.clone();
    let pin_view = view.clone();
    let delete_id = conv_id;
    let delete_view = view;
    menu.item(
        PopupMenuItem::new(labels.rename)
            .icon(Icon::empty().data(PENCIL_SVG))
            .on_click(move |_, window, cx| {
                let _ = rename_view.update(cx, |this, cx| {
                    this.assistant_start_rename(&rename_id, window, cx);
                });
            }),
    )
    .item(
        PopupMenuItem::new(if pinned { labels.unpin } else { labels.pin })
            .icon(Icon::empty().data(if pinned { PIN_OFF_SVG } else { PIN_SVG }))
            .on_click(move |_, window, cx| {
                let _ = pin_view.update(cx, |this, cx| {
                    this.assistant_toggle_pin(&pin_id, window, cx);
                });
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new(labels.delete)
            .icon(Icon::empty().data(TRASH_SVG))
            .danger()
            .on_click(move |_, window, cx| {
                let _ = delete_view.update(cx, |this, cx| {
                    this.assistant_delete_conversation(&delete_id, window, cx);
                });
            }),
    )
}

/// 计算给定时间点相对当前时间的展示分桶。
///
/// 参数：`now_ms` - 当前 Unix 毫秒时间戳；`updated_at_ms` - 会话更新时间毫秒时间戳。
/// 返回：对应的 `RelativeTimeBucket` 分桶。
pub(super) fn relative_time_bucket(now_ms: i64, updated_at_ms: i64) -> RelativeTimeBucket {
    let diff = now_ms.saturating_sub(updated_at_ms).max(0);
    if diff < 60_000 {
        RelativeTimeBucket::JustNow
    } else if diff < 3_600_000 {
        RelativeTimeBucket::Minutes((diff / 60_000).max(1))
    } else if diff < 86_400_000 {
        RelativeTimeBucket::Hours((diff / 3_600_000).max(1))
    } else if diff < 172_800_000 {
        RelativeTimeBucket::Yesterday
    } else {
        let days_since_epoch = updated_at_ms.div_euclid(86_400_000);
        let (month, day) = civil_month_day_from_days(days_since_epoch);
        RelativeTimeBucket::Date { month, day }
    }
}

/// 将相对时间分桶格式化为面向用户的多语言文本。
///
/// 参数：`now_ms` - 当前 Unix 毫秒时间戳；`updated_at_ms` - 会话更新时间毫秒时间戳；
/// `tr_fn` - 译文查询闭包。
/// 返回：格式化后的短相对时间字符串。
pub(super) fn format_relative_time(
    now_ms: i64,
    updated_at_ms: i64,
    tr_fn: impl Fn(&str) -> String,
) -> String {
    match relative_time_bucket(now_ms, updated_at_ms) {
        RelativeTimeBucket::JustNow => tr_fn("settings.assistant.timeJustNow"),
        RelativeTimeBucket::Minutes(n) => {
            tr_fn("settings.assistant.timeMinutesAgo").replace("{n}", &n.to_string())
        }
        RelativeTimeBucket::Hours(n) => {
            tr_fn("settings.assistant.timeHoursAgo").replace("{n}", &n.to_string())
        }
        RelativeTimeBucket::Yesterday => tr_fn("settings.assistant.timeYesterday"),
        RelativeTimeBucket::Date { month, day } => tr_fn("settings.assistant.timeDate")
            .replace("{month}", &format!("{month:02}"))
            .replace("{day}", &format!("{day:02}")),
    }
}

/// 读取当前 Unix 毫秒时间戳。
pub(super) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 根据工具名返回轻量化状态提示对应的 i18n key。
///
/// 将配置预览 JSON 值格式化为适合确认弹窗展示的简短文本（超长时按字符截断）。
///
/// 参数：`value` - 待展示的 JSON 值。
/// 返回：单行可读字符串。
fn format_setting_preview_value(value: &serde_json::Value) -> String {
    let raw = match value {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    const MAX_CHARS: usize = 64;
    if raw.chars().count() <= MAX_CHARS {
        raw
    } else {
        let truncated: String = raw.chars().take(MAX_CHARS).collect();
        format!("{truncated}…")
    }
}

/// 将运行中工具名映射为本地化状态文案 key。
///
/// 参数：`name` - 后端工具调用名。
/// 返回：已知工具映射到对应提示 key，未知工具兜底返回 `"settings.assistant.thinking"`。
pub(super) fn tool_running_i18n_key(name: &str) -> &'static str {
    match name {
        "get_settings" => "settings.assistant.toolRunningGetSettings",
        "read_wiki" => "settings.assistant.toolRunningReadWiki",
        "open_issue_draft" => "settings.assistant.toolRunningOpenIssue",
        "navigate_settings" => "settings.assistant.toolRunningNavigate",
        "propose_update_settings" => "settings.assistant.toolRunningProposeSettings",
        "propose_app_action" => "settings.assistant.toolRunningProposeAction",
        _ => "settings.assistant.thinking",
    }
}

/// 判断消息滚动容器当前是否处于底部容差范围内。
///
/// 参数：`offset_y` - 当前 `ScrollHandle::offset().y`（通常 `<= 0`）；
/// `max_offset_y` - 当前 `ScrollHandle::max_offset().y`（通常 `>= 0`）；`tolerance` - 容差像素值。
/// 返回：内容未超出视口或距底部不超过 `tolerance` 时返回 `true`。
pub(super) fn is_near_bottom(offset_y: f32, max_offset_y: f32, tolerance: f32) -> bool {
    if max_offset_y <= 0.0 {
        return true;
    }
    let distance = (max_offset_y + offset_y).max(0.0);
    distance <= tolerance
}

/// 流式 `TextDelta` 节流合批状态机。
///
/// 首条增量或距上次刷新已满 `interval` 时立即放行（leading edge），窗口内后续增量缓冲至
/// `pending` 等待到期合并刷新；任意控制事件到达或通道关闭前必须先调用 `flush` 保证严格保序。
struct TextDeltaCoalescer {
    /// 窗口内暂存但尚未推送到 UI 的增量文本。
    pending: String,
    /// 上一次向 UI 刷新 `TextDelta` 的时刻；`None` 表示尚未刷新过。
    last_flush: Option<Instant>,
    /// 合并刷新最小时间间隔。
    interval: Duration,
}

impl TextDeltaCoalescer {
    /// 构造指定刷新间隔的合批状态机。
    ///
    /// 参数：`interval` - 合并刷新窗口时长。
    /// 返回：缓冲为空、未触发过刷新的 `TextDeltaCoalescer`。
    fn new(interval: Duration) -> Self {
        Self {
            pending: String::new(),
            last_flush: None,
            interval,
        }
    }

    /// 吸收一条 `TextDelta` 增量文本。
    ///
    /// 参数：`delta` - 本次到达的增量文本；`now` - 当前时间戳。
    /// 返回：处于前缘（无历史刷新或距上次刷新已达 `interval`）时立即返回合并后的待推送文本，
    /// 否则追加到内部缓冲并返回 `None`。
    fn push_delta(&mut self, delta: &str, now: Instant) -> Option<String> {
        let can_flush_now = self
            .last_flush
            .is_none_or(|last| now.saturating_duration_since(last) >= self.interval);
        if can_flush_now {
            self.last_flush = Some(now);
            if self.pending.is_empty() {
                return Some(delta.to_string());
            }
            let mut merged = std::mem::take(&mut self.pending);
            merged.push_str(delta);
            return Some(merged);
        }
        self.pending.push_str(delta);
        None
    }

    /// 立即冲刷内部缓冲中的全部待推送增量文本。
    ///
    /// 参数：`now` - 当前时间戳。
    /// 返回：缓冲非空时返回清空后的合并文本并更新 `last_flush`；缓冲为空时返回 `None`。
    fn flush(&mut self, now: Instant) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        self.last_flush = Some(now);
        Some(std::mem::take(&mut self.pending))
    }

    /// 计算当前待冲刷缓冲距下一次允许刷新的剩余等待时长。
    ///
    /// 参数：`now` - 当前时间戳。
    /// 返回：缓冲非空时返回距窗口到期的剩余时长；缓冲为空时返回 `None`。
    fn next_flush_delay(&self, now: Instant) -> Option<Duration> {
        if self.pending.is_empty() {
            return None;
        }
        let elapsed = self
            .last_flush
            .map(|last| now.saturating_duration_since(last))
            .unwrap_or(self.interval);
        Some(self.interval.saturating_sub(elapsed))
    }
}

/// 驱动单路流式事件接收端并按 `interval` 对 `TextDelta` 做前缘立即 + 窗口合批泵送。
///
/// 使用调用方提供的异步定时器（生产路径为 GPUI `BackgroundExecutor::timer`，避免依赖 Tokio 定时器），
/// 在定时器到期、任意非 `TextDelta` 事件到达或通道关闭前先冲刷缓冲，保持事件严格保序。
///
/// 参数：`turn_rx` - 后端流式事件接收端；`interval` - 合批刷新间隔；
/// `make_timer` - 创建一次性延迟 future 的回调；`on_event` - 向下游投递事件的回调。
async fn pump_turn_events<F, Fut>(
    mut turn_rx: tokio::sync::mpsc::Receiver<AgentTurnEvent>,
    interval: Duration,
    mut make_timer: F,
    mut on_event: impl FnMut(AgentTurnEvent),
) where
    F: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = ()> + 'static,
{
    use futures::FutureExt as _;

    let wrap_delta = |text: String| AgentTurnEvent {
        event: AgentStreamEvent::TextDelta(text),
        persist_outcome: TerminalPersistOutcome::Skipped,
    };
    let mut coalescer = TextDeltaCoalescer::new(interval);
    let mut flush_timer: Option<std::pin::Pin<Box<Fut>>> = None;

    loop {
        let next = match flush_timer.as_mut() {
            Some(timer) => {
                let recv = turn_rx.recv().fuse();
                futures::pin_mut!(recv);
                futures::select_biased! {
                    msg = recv => Some(msg),
                    _ = timer.as_mut().fuse() => None,
                }
            }
            None => Some(turn_rx.recv().await),
        };

        match next {
            Some(Some(message)) => match message.event {
                AgentStreamEvent::TextDelta(delta) => {
                    let now = Instant::now();
                    if let Some(merged) = coalescer.push_delta(&delta, now) {
                        flush_timer = None;
                        on_event(wrap_delta(merged));
                    } else if flush_timer.is_none()
                        && let Some(delay) = coalescer.next_flush_delay(now)
                    {
                        flush_timer = Some(Box::pin(make_timer(delay)));
                    }
                }
                _ => {
                    flush_timer = None;
                    if let Some(merged) = coalescer.flush(Instant::now()) {
                        on_event(wrap_delta(merged));
                    }
                    on_event(message);
                }
            },
            Some(None) => {
                if let Some(merged) = coalescer.flush(Instant::now()) {
                    on_event(wrap_delta(merged));
                }
                break;
            }
            None => {
                flush_timer = None;
                if let Some(merged) = coalescer.flush(Instant::now()) {
                    on_event(wrap_delta(merged));
                }
            }
        }
    }
}

/// 委托后端 `AgentService::start_stream_turn` 启动流式回答，并挂载 GPUI 前台事件泵刷新 `SettingsShell`。
///
/// 参数：`service` - 问 AI 后端服务；`request` - 提问上下文与目标会话 id；`window`/`cx` - GPUI 窗口与视图上下文。
/// 返回：用于追踪并取消该会话在途流的 `ActiveAssistantStream`。
pub(super) fn spawn_assistant_stream(
    service: &AgentService,
    request: AgentTurnRequest,
    window: &mut Window,
    cx: &mut Context<SettingsShell>,
) -> ActiveAssistantStream {
    let pump_conv_id = request.conv_id.clone();
    let (cancel_tx, turn_rx) = service.start_stream_turn(request).split();

    let ui_task = cx.spawn_in(window, async move |this, cx| {
        let executor = cx.background_executor().clone();
        pump_turn_events(
            turn_rx,
            TEXT_DELTA_FLUSH_INTERVAL,
            move |delay| executor.timer(delay),
            |message| {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.on_assistant_stream_event(&pump_conv_id, &message, window, cx);
                });
            },
        )
        .await;
        // 若后端任务在发出终态事件前意外退出或 panic 导致通道关闭，兜底清理残留流状态。
        let _ = this.update_in(cx, |this, window, cx| {
            this.on_assistant_stream_disconnected(&pump_conv_id, window, cx);
        });
    });

    ActiveAssistantStream {
        cancel_tx,
        cancelling: false,
        streaming_text: String::new(),
        streaming_intermediates: Vec::new(),
        running_tool: None,
        _ui_task: Some(ui_task),
    }
}

/// 根据距离 Unix 纪元（1970-01-01）的天数计算 UTC 公历月和日（Howard Hinnant 算法）。
fn civil_month_day_from_days(days_since_epoch: i64) -> (u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (m as u32, d as u32)
}

/// 构造「问 AI」说明书中单个可配置组件在设置窗内的层级面包屑路径。
///
/// 对 `Category::Models`、`Category::Assistant`、`Category::Hotkeys` 与 `smart-trigger-config`
/// 返回两级路径 `"{root} › {category}"`（分别对应模型管理工作台、问 AI、快捷键与插件列表页），
/// 对搜索管道与插件子页补齐分组页签与插件「配置」层级。
fn format_navigation_path(
    root: &str,
    category_kind: Category,
    category: &str,
    component: &hare_core::core::config::models::ComponentInfo,
    plugins: &[hare_plugin_api::plugin::PluginInfo],
    plugin_settings_label: &str,
    tr_fn: impl Fn(&str) -> String,
) -> String {
    let name = tr_fn(&component.component_name);
    match category_kind {
        Category::Models | Category::Assistant | Category::Hotkeys => {
            format!("{root} › {category}")
        }
        Category::Plugins if component.component_id == SMART_TRIGGER_CONFIG_ID => {
            format!("{root} › {category}")
        }
        Category::Pipeline => {
            if let Some(group_key) = pipeline_type_label_key(&component.component_type) {
                let group_label = tr_fn(group_key);
                format!("{root} › {category} › {group_label} › {name}")
            } else {
                format!("{root} › {category} › {name}")
            }
        }
        Category::Plugins => {
            let plugin_name = plugins
                .iter()
                .find(|plugin| {
                    plugin.plugin_id == component.component_id
                        || plugin
                            .component_ids
                            .iter()
                            .any(|cid| cid == &component.component_id)
                })
                .map(|plugin| tr_fn(&plugin.name))
                .unwrap_or_else(|| name.clone());
            if plugin_name == name {
                format!("{root} › {category} › {plugin_name} › {plugin_settings_label}")
            } else {
                format!("{root} › {category} › {plugin_name} › {plugin_settings_label} › {name}")
            }
        }
        _ => format!("{root} › {category} › {name}"),
    }
}

/// 判断「问 AI」未配置模型横幅点击后是否应直接跳转到「模型管理」顶层分类。
///
/// 当模型池暂无可用对话模型时返回 `true`（引导先到模型管理添加/启用）；
/// 否则返回 `false`（直接展开「问 AI 设置」抽屉就地选模）。
fn should_open_models_category_from_assistant(chat_pool_empty: bool) -> bool {
    chat_pool_empty
}

/// 为「问 AI」空状态示例提问按钮派生基于稳定 i18n 键的元素标识。
/// 参数：`sample_key` - 示例问题对应的本地化键名。
/// 返回：唯一稳定的 `SharedString` 元素标识。
fn assistant_sample_element_id(sample_key: &str) -> SharedString {
    format!("assistant-sample:{sample_key}").into()
}

/// 为「问 AI」消息卡片中的配置引用芯片派生稳定元素标识。
///
/// 按 `(component_id, field_key)` 区分组件级与字段级引用；同一条消息内若出现
/// 相同目标的重复引用，在固定前缀附加 `#{dup}`（`assistant-ref#{dup}:`）消歧。
/// 参数：`msg_id` - 所属消息唯一标识；`references` - 该消息的引用切片；`index` - 目标引用下标（须小于 `references.len()`）。
/// 返回：唯一稳定的 `SharedString` 元素标识。
fn assistant_reference_element_id(
    msg_id: &str,
    references: &[AgentReference],
    index: usize,
) -> SharedString {
    let reference = &references[index];
    let dup = references[..index]
        .iter()
        .filter(|other| {
            other.component_id == reference.component_id && other.field_key == reference.field_key
        })
        .count();
    if dup == 0 {
        format!(
            "assistant-ref:{msg_id}:{}:{}",
            reference.component_id, reference.field_key
        )
        .into()
    } else {
        format!(
            "assistant-ref#{dup}:{msg_id}:{}:{}",
            reference.component_id, reference.field_key
        )
        .into()
    }
}

#[cfg(test)]
mod tests {
    use hare_core::core::agent::{
        AgentAnswer, AgentReference, AssistantHistoryMessage, AssistantMessageRole,
    };

    use super::*;

    fn sample_conv(id: &str, question: &str) -> AssistantConversation {
        AssistantConversation {
            id: id.to_string(),
            title: question.to_string(),
            title_custom: false,
            pinned: false,
            created_at: 100,
            updated_at: 100,
            messages: vec![AssistantHistoryMessage {
                id: format!("msg-{id}-1"),
                role: AssistantMessageRole::User,
                content: question.to_string(),
                intermediates: Vec::new(),
                references: Vec::new(),
                created_at: 100,
                is_error: false,
                stopped: false,
            }],
        }
    }

    fn snapshot_with(
        convs: &[&AssistantConversation],
        active_id: Option<&str>,
    ) -> AssistantHistorySnapshot {
        let summaries = convs
            .iter()
            .map(|c| AssistantConversationSummary {
                id: c.id.clone(),
                title: c.title.clone(),
                pinned: c.pinned,
                updated_at: c.updated_at,
                message_count: c.messages.len(),
            })
            .collect::<Vec<_>>();
        let active =
            active_id.and_then(|id| convs.iter().find(|c| c.id == id).map(|c| (*c).clone()));
        AssistantHistorySnapshot {
            total_count: summaries.len(),
            summaries,
            active_conversation_id: active.as_ref().map(|c| c.id.clone()),
            active,
        }
    }

    #[test]
    fn relative_time_buckets_cover_just_now_minutes_hours_yesterday_and_date() {
        let now = 1_700_000_000_000_i64;
        assert_eq!(
            relative_time_bucket(now, now - 20_000),
            RelativeTimeBucket::JustNow
        );
        assert_eq!(
            relative_time_bucket(now, now + 5_000),
            RelativeTimeBucket::JustNow
        );
        assert_eq!(
            relative_time_bucket(now, now - 5 * 60_000),
            RelativeTimeBucket::Minutes(5)
        );
        assert_eq!(
            relative_time_bucket(now, now - 3 * 3_600_000),
            RelativeTimeBucket::Hours(3)
        );
        assert_eq!(
            relative_time_bucket(now, now - 30 * 3_600_000),
            RelativeTimeBucket::Yesterday
        );
        // 2023-11-14 minus 10 days = 2023-11-04
        assert_eq!(
            relative_time_bucket(now, now - 10 * 86_400_000),
            RelativeTimeBucket::Date { month: 11, day: 4 }
        );
    }

    #[test]
    fn tool_running_clears_whitespace_only_streaming_text_and_maps_known_tools() {
        assert_eq!(
            tool_running_i18n_key("get_settings"),
            "settings.assistant.toolRunningGetSettings"
        );
        assert_eq!(
            tool_running_i18n_key("read_wiki"),
            "settings.assistant.toolRunningReadWiki"
        );
        assert_eq!(
            tool_running_i18n_key("open_issue_draft"),
            "settings.assistant.toolRunningOpenIssue"
        );
        assert_eq!(
            tool_running_i18n_key("navigate_settings"),
            "settings.assistant.toolRunningNavigate"
        );
        assert_eq!(
            tool_running_i18n_key("propose_update_settings"),
            "settings.assistant.toolRunningProposeSettings"
        );
        assert_eq!(
            tool_running_i18n_key("propose_app_action"),
            "settings.assistant.toolRunningProposeAction"
        );
        assert_eq!(
            tool_running_i18n_key("unknown_tool"),
            "settings.assistant.thinking"
        );

        let conv = sample_conv("conv-1", "怎么改主题");
        let conv_id = conv.id.clone();
        let (tx, _rx) = watch::channel(false);
        let mut ui = AssistantUiState::new();
        ui.active_conversation_id = Some(conv_id.clone());
        ui.active = Some(conv.clone());
        ui.streams.insert(
            conv_id.clone(),
            ActiveAssistantStream {
                cancel_tx: tx,
                cancelling: false,
                streaming_text: "  \n\t ".into(),
                streaming_intermediates: vec![],
                running_tool: None,
                _ui_task: None,
            },
        );

        let outcome = ui.apply_stream_event(
            &conv_id,
            &AgentStreamEvent::ToolRunning {
                name: "get_settings".into(),
            },
            &TerminalPersistOutcome::Skipped,
            |_, _| unreachable!("非终态事件不得拉取快照"),
        );
        assert_eq!(
            outcome,
            StreamApplyOutcome {
                notify_view: true,
                scroll_active: true,
                persist_error: None,
            }
        );
        let stream = ui.streams.get(&conv_id).unwrap();
        assert!(stream.streaming_text.is_empty());
        assert_eq!(stream.running_tool.as_deref(), Some("get_settings"));
    }

    #[test]
    fn conversation_switch_isolates_streams_and_only_notifies_active_view() {
        let conv_a = sample_conv("conv-a", "问题 A");
        let conv_b = sample_conv("conv-b", "问题 B");
        let (tx_a, _rx_a) = watch::channel(false);
        let (tx_b, _rx_b) = watch::channel(false);

        let mut ui = AssistantUiState::new();
        ui.active_conversation_id = Some(conv_b.id.clone());
        ui.active = Some(conv_b.clone());
        ui.streams.insert(
            conv_a.id.clone(),
            ActiveAssistantStream {
                cancel_tx: tx_a,
                cancelling: false,
                streaming_text: String::new(),
                streaming_intermediates: vec![],
                running_tool: Some("read_wiki".into()),
                _ui_task: None,
            },
        );
        ui.streams.insert(
            conv_b.id.clone(),
            ActiveAssistantStream {
                cancel_tx: tx_b,
                cancelling: false,
                streaming_text: String::new(),
                streaming_intermediates: vec![],
                running_tool: None,
                _ui_task: None,
            },
        );

        let outcome_a = ui.apply_stream_event(
            &conv_a.id,
            &AgentStreamEvent::TextDelta("会话 A 的流式输出".into()),
            &TerminalPersistOutcome::Skipped,
            |_, _| unreachable!("非终态事件不得拉取快照"),
        );
        assert_eq!(
            outcome_a,
            StreamApplyOutcome {
                notify_view: false,
                scroll_active: false,
                persist_error: None,
            }
        );
        assert_eq!(ui.streams[&conv_a.id].streaming_text, "会话 A 的流式输出");
        assert!(ui.streams[&conv_a.id].running_tool.is_none());
        assert!(ui.streams[&conv_b.id].streaming_text.is_empty());

        let outcome_b = ui.apply_stream_event(
            &conv_b.id,
            &AgentStreamEvent::TextDelta("会话 B 的回复".into()),
            &TerminalPersistOutcome::Skipped,
            |_, _| unreachable!("非终态事件不得拉取快照"),
        );
        assert_eq!(
            outcome_b,
            StreamApplyOutcome {
                notify_view: true,
                scroll_active: true,
                persist_error: None,
            }
        );
        assert_eq!(ui.streams[&conv_b.id].streaming_text, "会话 B 的回复");

        let inter_outcome = ui.apply_stream_event(
            &conv_a.id,
            &AgentStreamEvent::IntermediateCommitted("我先查一下设置".into()),
            &TerminalPersistOutcome::Skipped,
            |_, _| unreachable!("非终态事件不得拉取快照"),
        );
        assert!(!inter_outcome.notify_view);
        assert!(!inter_outcome.scroll_active);
        assert!(ui.streams[&conv_a.id].streaming_text.is_empty());
        assert_eq!(
            ui.streams[&conv_a.id].streaming_intermediates,
            vec!["我先查一下设置".to_string()]
        );
    }

    #[test]
    fn delete_and_clear_all_cancel_in_flight_streams_and_block_resurrection() {
        let conv_a = sample_conv("conv-a", "A");
        let conv_b = sample_conv("conv-b", "B");
        let (tx_a, rx_a) = watch::channel(false);
        let (tx_b, rx_b) = watch::channel(false);

        let mut ui = AssistantUiState::new();
        ui.active_conversation_id = Some(conv_b.id.clone());
        ui.streams.insert(
            conv_a.id.clone(),
            ActiveAssistantStream {
                cancel_tx: tx_a,
                cancelling: false,
                streaming_text: "A".into(),
                streaming_intermediates: vec![],
                running_tool: None,
                _ui_task: None,
            },
        );
        ui.streams.insert(
            conv_b.id.clone(),
            ActiveAssistantStream {
                cancel_tx: tx_b,
                cancelling: false,
                streaming_text: "B".into(),
                streaming_intermediates: vec![],
                running_tool: None,
                _ui_task: None,
            },
        );

        ui.abort_and_remove_stream(&conv_a.id);
        assert!(*rx_a.borrow());
        assert!(!ui.streams.contains_key(&conv_a.id));
        assert!(!*rx_b.borrow());

        // 后端对已删会话返回 ConversationDeleted，UI 同步刷新且不得复活该会话。
        let deleted_event = AgentStreamEvent::Completed(AgentAnswer {
            answer: "迟到终稿".into(),
            intermediates: vec![],
            references: vec![],
        });
        ui.active_conversation_id = Some(conv_a.id.clone());
        let deleted_apply = ui.apply_stream_event(
            &conv_a.id,
            &deleted_event,
            &TerminalPersistOutcome::ConversationDeleted,
            |active_id, _| snapshot_with(&[&conv_b], active_id),
        );
        assert!(ui.active.is_none());
        assert!(ui.active_conversation_id.is_none());
        assert!(deleted_apply.persist_error.is_none());

        ui.abort_all_streams();
        assert!(*rx_b.borrow());
        assert!(ui.streams.is_empty());
    }

    #[test]
    fn persist_failure_surfaces_error_and_preserves_unsaved_active_reply() {
        let conv = sample_conv("conv-fail", "如何隐藏副标题？");
        let conv_id = conv.id.clone();

        let event = AgentStreamEvent::Completed(AgentAnswer {
            answer: "可在外观设置中关闭副标题显示。".into(),
            intermediates: vec!["已读取外观设置".into()],
            references: vec![AgentReference {
                component_id: "appearance-config".into(),
                component_name: "外观".into(),
                field_key: "subtitle".into(),
                field_label: "副标题".into(),
            }],
        });

        let (tx, _rx) = watch::channel(false);
        let mut ui = AssistantUiState::new();
        ui.active_conversation_id = Some(conv_id.clone());
        ui.active = Some(conv.clone());
        ui.streams.insert(
            conv_id.clone(),
            ActiveAssistantStream {
                cancel_tx: tx,
                cancelling: false,
                streaming_text: "可在外观设置中关闭副标题显示。".into(),
                streaming_intermediates: vec!["已读取外观设置".into()],
                running_tool: None,
                _ui_task: None,
            },
        );

        let err_msg = "disk write failed".to_string();
        let apply_outcome = ui.apply_stream_event(
            &conv_id,
            &event,
            &TerminalPersistOutcome::Failed(err_msg.clone()),
            |active_id, _| snapshot_with(&[&conv], active_id),
        );
        assert!(!ui.streams.contains_key(&conv_id));
        assert_eq!(
            apply_outcome,
            StreamApplyOutcome {
                notify_view: true,
                scroll_active: true,
                persist_error: Some(err_msg),
            }
        );

        let active_conv = ui
            .active
            .as_ref()
            .expect("写盘失败时当前活跃会话应在内存中保留");
        assert_eq!(active_conv.messages.len(), 2);
        let saved_user = &active_conv.messages[0];
        let unsaved_reply = &active_conv.messages[1];
        assert_eq!(saved_user.role, AssistantMessageRole::User);
        assert_eq!(unsaved_reply.role, AssistantMessageRole::Assistant);
        assert_eq!(unsaved_reply.content, "可在外观设置中关闭副标题显示。");
        assert_eq!(unsaved_reply.intermediates, vec!["已读取外观设置"]);
        assert_eq!(unsaved_reply.references.len(), 1);
        assert!(!unsaved_reply.is_error);
        assert!(!unsaved_reply.stopped);

        // 非激活会话写盘失败时也应向视图报告错误，且不篡改当前激活会话消息。
        let conv_bg = sample_conv("conv-bg", "问题1");
        let conv_fg = sample_conv("conv-fg", "问题2");
        let (tx2, _rx2) = watch::channel(false);
        let mut bg_ui = AssistantUiState::new();
        bg_ui.active_conversation_id = Some(conv_fg.id.clone());
        bg_ui.active = Some(conv_fg.clone());
        bg_ui.streams.insert(
            conv_bg.id.clone(),
            ActiveAssistantStream {
                cancel_tx: tx2,
                cancelling: false,
                streaming_text: "部分回答".into(),
                streaming_intermediates: vec![],
                running_tool: None,
                _ui_task: None,
            },
        );
        let bg_event = AgentStreamEvent::Cancelled(AgentAnswer {
            answer: "部分回答".into(),
            intermediates: vec![],
            references: vec![],
        });
        let bg_outcome = bg_ui.apply_stream_event(
            &conv_bg.id,
            &bg_event,
            &TerminalPersistOutcome::Failed("disk full".into()),
            |active_id, _| snapshot_with(&[&conv_bg, &conv_fg], active_id),
        );
        assert_eq!(bg_outcome.persist_error.as_deref(), Some("disk full"));
        assert!(bg_outcome.notify_view);
        assert!(!bg_outcome.scroll_active);
        assert_eq!(bg_ui.active.as_ref().unwrap().messages.len(), 1);
    }

    #[test]
    fn unexpected_stream_disconnect_cleans_up_active_stream() {
        let (tx_a, _rx_a) = watch::channel(false);
        let (tx_b, _rx_b) = watch::channel(false);
        let mut ui = AssistantUiState::new();
        ui.active_conversation_id = Some("conv-a".into());
        ui.streams.insert(
            "conv-a".into(),
            ActiveAssistantStream {
                cancel_tx: tx_a,
                cancelling: false,
                streaming_text: "半截输出".into(),
                streaming_intermediates: vec![],
                running_tool: Some("read_wiki".into()),
                _ui_task: None,
            },
        );
        ui.streams.insert(
            "conv-b".into(),
            ActiveAssistantStream {
                cancel_tx: tx_b,
                cancelling: false,
                streaming_text: String::new(),
                streaming_intermediates: vec![],
                running_tool: None,
                _ui_task: None,
            },
        );

        assert!(ui.is_streaming_active());
        assert!(ui.finish_unexpected_disconnect("conv-a"));
        assert!(!ui.is_streaming_active());
        assert!(!ui.streams.contains_key("conv-a"));
        assert!(ui.streams.contains_key("conv-b"));

        // 正常终态已清理过的会话再次收到通道关闭时应返回 false，避免误报失败状态。
        assert!(!ui.finish_unexpected_disconnect("conv-a"));
    }

    #[test]
    fn bottom_follow_tolerance_respects_24px_threshold() {
        assert!(is_near_bottom(0.0, 0.0, BOTTOM_FOLLOW_TOLERANCE_PX));
        assert!(is_near_bottom(-200.0, 200.0, BOTTOM_FOLLOW_TOLERANCE_PX));
        assert!(is_near_bottom(-176.0, 200.0, BOTTOM_FOLLOW_TOLERANCE_PX));
        assert!(!is_near_bottom(-175.0, 200.0, BOTTOM_FOLLOW_TOLERANCE_PX));
    }

    #[test]
    fn assistant_model_settings_target_and_navigation_path_for_models() {
        assert!(should_open_models_category_from_assistant(true));
        assert!(!should_open_models_category_from_assistant(false));

        let model_comp = hare_core::core::config::models::ComponentInfo {
            component_id: hare_core::core::model::MODEL_CONFIG_ID.to_string(),
            component_name: "components.model-config.name".to_string(),
            component_description: "components.model-config.description".to_string(),
            component_type: hare_plugin_api::config::ComponentType::Core,
            priority: 40,
            enabled: true,
            default_enabled: true,
        };
        let path = super::format_navigation_path(
            "设置",
            super::Category::Models,
            "模型管理",
            &model_comp,
            &[],
            "配置",
            |k| k.to_string(),
        );
        assert_eq!(path, "设置 › 模型管理");

        let agent_comp = hare_core::core::config::models::ComponentInfo {
            component_id: hare_core::core::agent::HELP_AGENT_CONFIG_ID.to_string(),
            component_name: "components.help-agent-config.name".to_string(),
            component_description: "components.help-agent-config.description".to_string(),
            component_type: hare_plugin_api::config::ComponentType::Core,
            priority: 60,
            enabled: true,
            default_enabled: true,
        };
        let agent_path = super::format_navigation_path(
            "设置",
            super::Category::Assistant,
            "问 AI",
            &agent_comp,
            &[],
            "配置",
            |k| k.to_string(),
        );
        assert_eq!(agent_path, "设置 › 问 AI");

        let smart_trigger_comp = hare_core::core::config::models::ComponentInfo {
            component_id: hare_core::core::config::SMART_TRIGGER_CONFIG_ID.to_string(),
            component_name: "components.smart-trigger-config.name".to_string(),
            component_description: "components.smart-trigger-config.description".to_string(),
            component_type: hare_plugin_api::config::ComponentType::Core,
            priority: 52,
            enabled: true,
            default_enabled: true,
        };
        let smart_trigger_path = super::format_navigation_path(
            "设置",
            super::Category::Plugins,
            "插件",
            &smart_trigger_comp,
            &[],
            "配置",
            |k| k.to_string(),
        );
        assert_eq!(smart_trigger_path, "设置 › 插件");
    }

    #[test]
    fn format_navigation_path_uses_two_levels_for_hotkeys_category() {
        let hotkey_comp = hare_core::core::config::models::ComponentInfo {
            component_id: hare_core::core::config::HOTKEY_CONFIG_ID.to_string(),
            component_name: "components.hotkey-config.name".to_string(),
            component_description: "components.hotkey-config.description".to_string(),
            component_type: hare_plugin_api::config::ComponentType::Core,
            priority: 40,
            enabled: true,
            default_enabled: true,
        };
        let path = super::format_navigation_path(
            "设置",
            super::Category::Hotkeys,
            "快捷键",
            &hotkey_comp,
            &[],
            "配置",
            |k| {
                if k == "components.hotkey-config.name" {
                    "快捷键".to_string()
                } else {
                    k.to_string()
                }
            },
        );
        assert_eq!(path, "设置 › 快捷键");
    }

    #[gpui_kit::test]
    async fn assistant_quick_model_picker_and_settings_sheet_persist_model_and_reasoning_effort(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        use gpui_kit::component::WindowExt as _;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::help_agent_config::HelpAgentConfigComponent;
        use hare_core::builtin_plugin::config::model_config::ModelConfigComponent;
        use hare_core::core::agent::{AgentHistoryStore, HELP_AGENT_CONFIG_ID};
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::core::model::{
            ChatModelConfig, MODEL_CONFIG_ID, ModelConfigSettings, ModelEntryConfig,
            ProviderConfig, ProviderProtocol,
        };
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::GpuiHost;
        use crate::settings::model_picker::ModelSelectionHealth;
        use crate::settings::shell::{Category, SettingsShell};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-assistant-settings-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        cx.executor().allow_parking();

        let state = Arc::new(AppState::new());
        let platform = mock_platform_services();
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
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
                .expect("build host api"),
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
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(ModelConfigComponent::new()))
                .await
                .expect("register model-config");
            cm.register(Arc::new(HelpAgentConfigComponent::new()))
                .await
                .expect("register help-agent-config");
        });
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(cm.clone());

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
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let state_for_win = state.clone();
        let host_for_win = host;
        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(960.), px(640.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| SettingsShell::new(state_for_win, host_for_win, None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        // 1. help-agent-config 彻底移出常规设置（Category::Core），归属 Category::Assistant
        cx.update_window(window, |_, window, cx| {
            let shell = view.read(cx);
            assert_eq!(
                shell.category_for_component(HELP_AGENT_CONFIG_ID),
                Category::Assistant
            );
            assert!(
                !shell
                    .category_components(Category::Core)
                    .iter()
                    .any(|c| c.component_id == HELP_AGENT_CONFIG_ID),
                "常规设置页签不得再出现 help-agent-config"
            );

            // 空模型池时点击未配置模型横幅应跳转 Category::Models
            view.update(cx, |shell, cx| {
                shell.select_category(Category::Assistant, window, cx);
                shell.assistant_open_model_settings(window, cx);
            });
            window.render_frame(cx);
            assert_eq!(view.read(cx).category(), Category::Models);
        })
        .expect("verify routing and empty pool jump");

        // 2. 向模型池加入 1 个 Chat 模型，未选模型时点横幅打开「问 AI 设置」Sheet
        let with_chat = ModelConfigSettings {
            providers: vec![ProviderConfig {
                id: "deepseek".to_string(),
                name: "DeepSeek".to_string(),
                protocol: ProviderProtocol::OpenAiCompatible,
                base_url: "https://api.deepseek.com/v1".to_string(),
                api_key: "sk-test".to_string(),
                preset_id: "deepseek".to_string(),
                plan_id: "api".to_string(),
                anthropic_auth: Default::default(),
                enabled: true,
                models: vec![ModelEntryConfig::Chat {
                    name: "deepseek-chat".to_string(),
                    display_name: String::new(),
                    enabled: true,
                    config: ChatModelConfig::default(),
                }],
            }],
        };
        runtime::block_on(async {
            cm.apply_settings(
                MODEL_CONFIG_ID,
                serde_json::to_value(&with_chat).expect("serialize models"),
            )
            .await
            .expect("apply models");
            state
                .get_model_manager()
                .reload_builtin_providers_and_refresh(&cm)
                .await;
        });

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                assert_ne!(
                    shell.assistant.model_select.entity_id(),
                    shell.assistant.sheet_model_select.entity_id(),
                    "顶栏与设置抽屉必须使用独立的 SelectState 实例以避免同帧双挂载冲突"
                );
                shell.select_category(Category::Assistant, window, cx);
                shell.assistant_sync_model_picker(window, cx);
                shell.assistant_open_model_settings(window, cx);
            });
            window.render_frame(cx);
            assert!(
                window.has_active_sheet(cx),
                "模型池非空时点击配置应直接展开「问 AI 设置」Sheet"
            );
            // 通过抽屉专用 SelectState 选模，顶栏与抽屉同步更新且不串扰
            let sheet_select = view.read(cx).assistant.sheet_model_select.clone();
            sheet_select.update(cx, |select, cx| {
                select.set_selected_value(&"deepseek/deepseek-chat".to_string(), window, cx);
                cx.emit(SelectEvent::Confirm(Some(
                    "deepseek/deepseek-chat".to_string(),
                )));
            });
        })
        .expect("open assistant settings sheet and select model");

        cx.run_until_parked();

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).assistant.model_id,
                "deepseek/deepseek-chat",
                "抽屉内选择模型应同步到 AssistantPage"
            );
            assert_eq!(
                view.read(cx)
                    .assistant
                    .model_select
                    .read(cx)
                    .selected_value()
                    .map(String::as_str),
                Some("deepseek/deepseek-chat"),
                "顶栏快速选择器应同步显示抽屉内选中的模型"
            );
            window.close_sheet(cx);
            window.render_frame(cx);
        })
        .expect("verify sheet selection synced to top bar and close sheet");

        // 3. 连续快速更新 reasoning_effort，验证串行写入最终落盘最新快照
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.assistant_apply_settings(
                    "deepseek/deepseek-chat".to_string(),
                    Some("low".to_string()),
                    window,
                    cx,
                );
                shell.assistant_apply_settings(
                    "deepseek/deepseek-chat".to_string(),
                    Some("high".to_string()),
                    window,
                    cx,
                );
            });
        })
        .expect("apply assistant settings");

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            let configured = state.agent_service().configured_settings();
            if configured.model_id == "deepseek/deepseek-chat"
                && configured.reasoning_effort.as_deref() == Some("high")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "等待 help-agent-config 持久化超时"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // 4. 停用模型池中的模型后，健康状态转为 Unavailable 且横幅恢复显示
        let disabled_chat = ModelConfigSettings {
            providers: vec![ProviderConfig {
                id: "deepseek".to_string(),
                name: "DeepSeek".to_string(),
                protocol: ProviderProtocol::OpenAiCompatible,
                base_url: "https://api.deepseek.com/v1".to_string(),
                api_key: "sk-test".to_string(),
                preset_id: "deepseek".to_string(),
                plan_id: "api".to_string(),
                anthropic_auth: Default::default(),
                enabled: false,
                models: vec![ModelEntryConfig::Chat {
                    name: "deepseek-chat".to_string(),
                    display_name: String::new(),
                    enabled: true,
                    config: ChatModelConfig::default(),
                }],
            }],
        };
        runtime::block_on(async {
            cm.apply_settings(
                MODEL_CONFIG_ID,
                serde_json::to_value(&disabled_chat).expect("serialize disabled models"),
            )
            .await
            .expect("apply disabled models");
            state
                .get_model_manager()
                .reload_builtin_providers_and_refresh(&cm)
                .await;
        });

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.assistant_sync_model_picker(window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).assistant.model_health,
                ModelSelectionHealth::Unavailable
            );
            assert!(!state.agent_service().is_model_configured());
            assert!(
                window.try_find("assistant-no-model-banner").is_some(),
                "所选模型被禁用后应重新显示不可用提示横幅"
            );

            // 5. select_component(HELP_AGENT_CONFIG_ID) 自动切到「问 AI」并打开设置 Sheet
            view.update(cx, |shell, cx| {
                shell.select_category(Category::Models, window, cx);
                shell.select_component(HELP_AGENT_CONFIG_ID, None, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(view.read(cx).category(), Category::Assistant);
            assert!(window.has_active_sheet(cx));
        })
        .expect("verify disabled fallback and select_component routing");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn hidden_internal_core_and_smart_trigger_routing_and_empty_form_reset(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::candidate_registry_config::{
            CANDIDATE_REGISTRY_CONFIG_ID, CandidateRegistryConfig,
        };
        use hare_core::builtin_plugin::config::general_config::GeneralConfigComponent;
        use hare_core::builtin_plugin::config::smart_trigger_config::SmartTriggerConfigComponent;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::{ConfigManager, GENERAL_CONFIG_ID, SMART_TRIGGER_CONFIG_ID};
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::plugin_framework::{PluginRegistry, SessionDispatcher};
        use hare_core::runtime;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::config::{
            ComponentCore, ComponentType, Configurable, SettingDefinition,
        };
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use crate::host::GpuiHost;
        use crate::settings::shell::{Category, Page, SettingsShell};

        /// 无配置字段的管道执行器测试桩：验证空表单不渲染「重置为默认」区域。
        struct EmptyExecutorStub {
            core: ComponentCore,
        }

        impl Configurable for EmptyExecutorStub {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-core-routing-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        cx.executor().allow_parking();

        let state = Arc::new(AppState::new());
        let platform = mock_platform_services();
        let caps = platform.capabilities.clone();
        let host_api = Arc::new(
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
                .expect("build host api"),
        );
        let core_handle = Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        ));
        state.set_host_api(host_api.clone());
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

        let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(CandidateRegistryConfig::new(
                dispatcher.clone(),
                host_api.clone(),
            )))
            .await
            .expect("register candidate-registry-config");
            cm.register(Arc::new(SmartTriggerConfigComponent::new(
                dispatcher.feedback_store(),
            )))
            .await
            .expect("register smart-trigger-config");
            cm.register(Arc::new(GeneralConfigComponent::new(host_api.clone())))
                .await
                .expect("register general-config");
            cm.register(Arc::new(EmptyExecutorStub {
                core: ComponentCore::new(
                    "empty-executor".to_string(),
                    "空执行器".to_string(),
                    "无配置字段".to_string(),
                    ComponentType::ActionExecutor,
                    1,
                ),
            }))
            .await
            .expect("register empty-executor");
        });
        let pm = Arc::new(PluginManager::new());
        pm.init_host_manager(&dir, std::collections::HashSet::new());
        state.set_plugin_manager(pm);
        state.set_config_manager(cm);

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
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let state_for_win = state.clone();
        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(960.), px(640.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| SettingsShell::new(state_for_win, host, None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        cx.update_window(window, |_, window, cx| {
            let shell = view.read(cx);
            // 1. 常规设置页签仅含真正可配置的 Core 组件，排除 candidate-registry-config 与 smart-trigger-config
            let core_ids: Vec<String> = shell
                .category_components(Category::Core)
                .into_iter()
                .map(|c| c.component_id)
                .collect();
            assert_eq!(core_ids, vec![GENERAL_CONFIG_ID.to_string()]);
            assert_eq!(
                shell.category_for_component(SMART_TRIGGER_CONFIG_ID),
                Category::Plugins
            );
            assert_eq!(shell.selected_component(), Some(GENERAL_CONFIG_ID));

            // 2. AI 说明书导航排除 candidate-registry-config，且 smart-trigger-config 指向「设置 › 插件」
            let nav = shell.assistant_navigation();
            assert!(
                !nav.iter()
                    .any(|entry| entry.component_id == CANDIDATE_REGISTRY_CONFIG_ID),
                "AI 说明书导航不得包含内部只读服务组件 candidate-registry-config"
            );
            let smart_nav = nav
                .iter()
                .find(|entry| entry.component_id == SMART_TRIGGER_CONFIG_ID)
                .expect("AI 说明书导航应保留 smart-trigger-config");
            assert_eq!(smart_nav.path, "设置 › 插件");

            // 3. 尝试跳转内部服务组件应静默忽略，保持当前页不变
            view.update(cx, |shell, cx| {
                shell.select_component(CANDIDATE_REGISTRY_CONFIG_ID, None, window, cx);
            });
            assert_eq!(view.read(cx).category(), Category::Core);
            assert_eq!(view.read(cx).selected_component(), Some(GENERAL_CONFIG_ID));

            // 4. 跳转 smart-trigger-config 应直达「插件」列表页而非裸表单
            view.update(cx, |shell, cx| {
                shell.select_component(
                    SMART_TRIGGER_CONFIG_ID,
                    Some("disabled_plugins".to_string()),
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert_eq!(view.read(cx).category(), Category::Plugins);
            assert_eq!(view.read(cx).page(), Page::Plugins);

            // 5. 无可配置字段的组件不渲染「重置为默认」，有字段的组件正常渲染
            view.update(cx, |shell, cx| {
                shell.select_component("empty-executor", None, window, cx);
            });
            window.render_frame(cx);
            assert!(
                window.try_find("settings-reset").is_none(),
                "无可配置字段的组件不得渲染重置为默认按钮"
            );

            view.update(cx, |shell, cx| {
                shell.select_component(GENERAL_CONFIG_ID, None, window, cx);
            });
            window.render_frame(cx);
            assert!(
                window.try_find("settings-reset").is_some(),
                "含可配置字段的组件应渲染重置为默认按钮"
            );
        })
        .expect("verify hidden core, smart-trigger routing, and empty-form reset footer");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn text_delta_coalescer_batches_burst_and_flushes_before_control_event() {
        use std::time::Instant;

        assert_eq!(TEXT_DELTA_FLUSH_INTERVAL, Duration::from_millis(25));
        let base = Instant::now();
        let mut coalescer = TextDeltaCoalescer::new(TEXT_DELTA_FLUSH_INTERVAL);
        let mut events: Vec<String> = Vec::new();
        let mut expected = String::new();

        // 场景 A：5ms 内连续 20 个 TextDelta，随后到达 ToolRunning 控制事件。
        for i in 0..20 {
            let chunk = format!("[{i}]");
            expected.push_str(&chunk);
            let now = base + Duration::from_micros(i * 250);
            if let Some(flushed) = coalescer.push_delta(&chunk, now) {
                events.push(format!("delta:{flushed}"));
            }
        }
        assert!(
            events.len() <= 1,
            "控制事件到达前只应产生首字前缘那一次刷新，实际: {events:?}"
        );
        assert!(
            coalescer
                .next_flush_delay(base + Duration::from_millis(5))
                .is_some()
        );
        if let Some(flushed) = coalescer.flush(base + Duration::from_millis(5)) {
            events.push(format!("delta:{flushed}"));
        }
        events.push("tool:get_settings".to_string());

        let delta_flushes_a: Vec<&str> = events
            .iter()
            .filter_map(|e| e.strip_prefix("delta:"))
            .collect();
        assert!(
            delta_flushes_a.len() <= 2,
            "20 个快速 TextDelta 应合并为不超过 2 次刷新，实际: {}",
            delta_flushes_a.len()
        );
        assert_eq!(delta_flushes_a.concat(), expected);
        assert_eq!(events.last().map(String::as_str), Some("tool:get_settings"));

        // 场景 B：冷却满 25ms 后再发 20 个 TextDelta，待定时器到期后到达 Completed。
        let start_b = base + Duration::from_millis(35);
        let mut events_b: Vec<String> = Vec::new();
        let mut expected_b = String::new();
        for i in 0..20 {
            let chunk = format!("<{i}>");
            expected_b.push_str(&chunk);
            let now = start_b + Duration::from_micros(i * 250);
            if let Some(flushed) = coalescer.push_delta(&chunk, now) {
                events_b.push(format!("delta:{flushed}"));
            }
        }
        let delay = coalescer
            .next_flush_delay(start_b + Duration::from_millis(5))
            .expect("缓冲非空时应返回剩余等待时长");
        assert_eq!(delay, Duration::from_millis(20));
        if let Some(flushed) = coalescer.flush(start_b + TEXT_DELTA_FLUSH_INTERVAL) {
            events_b.push(format!("delta:{flushed}"));
        }
        events_b.push("completed".to_string());

        let delta_flushes_b: Vec<&str> = events_b
            .iter()
            .filter_map(|e| e.strip_prefix("delta:"))
            .collect();
        assert_eq!(delta_flushes_b.len(), 2);
        assert_eq!(delta_flushes_b[0], "<0>");
        assert_eq!(delta_flushes_b.concat(), expected_b);
        assert_eq!(events_b.last().map(String::as_str), Some("completed"));
        assert!(
            coalescer
                .flush(start_b + Duration::from_millis(30))
                .is_none()
        );
    }

    #[gpui_kit::test]
    async fn pump_turn_events_coalesces_deltas_and_flushes_on_timer_and_control(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let (tx, rx) = tokio::sync::mpsc::channel::<AgentTurnEvent>(32);
        let delivered = Rc::new(RefCell::new(Vec::<String>::new()));
        let delivered_out = delivered.clone();
        let executor = cx.background_executor.clone();
        let task = cx.foreground_executor().spawn(pump_turn_events(
            rx,
            TEXT_DELTA_FLUSH_INTERVAL,
            move |delay| executor.timer(delay),
            move |msg| {
                let label = match msg.event {
                    AgentStreamEvent::TextDelta(t) => format!("delta:{t}"),
                    AgentStreamEvent::ToolRunning { name } => format!("tool:{name}"),
                    AgentStreamEvent::Completed(_) => "completed".to_string(),
                    other => format!("other:{other:?}"),
                };
                delivered_out.borrow_mut().push(label);
            },
        ));

        for i in 0..20 {
            tx.try_send(AgentTurnEvent {
                event: AgentStreamEvent::TextDelta(format!("[{i}]")),
                persist_outcome: TerminalPersistOutcome::Skipped,
            })
            .expect("send delta");
        }
        cx.run_until_parked();
        assert_eq!(*delivered.borrow(), vec!["delta:[0]"]);

        // 定时器推进 25ms 后，缓冲中的 1..20 应合并为一次 delta 刷新。
        cx.executor().advance_clock(TEXT_DELTA_FLUSH_INTERVAL);
        cx.run_until_parked();
        let expected_rest: String = (1..20).map(|i| format!("[{i}]")).collect();
        assert_eq!(
            *delivered.borrow(),
            vec!["delta:[0]".to_string(), format!("delta:{expected_rest}")]
        );

        // 再紧接一条 delta 与控制事件 ToolRunning：控制事件前先冲刷缓冲。
        tx.try_send(AgentTurnEvent {
            event: AgentStreamEvent::TextDelta("tail".to_string()),
            persist_outcome: TerminalPersistOutcome::Skipped,
        })
        .expect("send tail delta");
        tx.try_send(AgentTurnEvent {
            event: AgentStreamEvent::ToolRunning {
                name: "read_wiki".to_string(),
            },
            persist_outcome: TerminalPersistOutcome::Skipped,
        })
        .expect("send tool running");
        cx.run_until_parked();
        assert_eq!(
            *delivered.borrow(),
            vec![
                "delta:[0]".to_string(),
                format!("delta:{expected_rest}"),
                "delta:tail".to_string(),
                "tool:read_wiki".to_string(),
            ]
        );

        // 再发一条 delta 后直接关闭通道：退出前须先冲刷残留 delta。
        tx.try_send(AgentTurnEvent {
            event: AgentStreamEvent::TextDelta("eof".to_string()),
            persist_outcome: TerminalPersistOutcome::Skipped,
        })
        .expect("send eof delta");
        drop(tx);
        cx.foreground_executor().block_test(task);
        assert_eq!(
            delivered.borrow().last().map(String::as_str),
            Some("delta:eof")
        );
    }

    #[test]
    fn assistant_sample_and_reference_ids_use_domain_keys_and_disambiguate_duplicates() {
        use std::collections::HashSet;

        use gpui_kit::SharedString;
        use hare_core::core::agent::AgentReference;

        use super::{assistant_reference_element_id, assistant_sample_element_id};

        assert_eq!(
            assistant_sample_element_id("settings.assistant.sample1"),
            SharedString::from("assistant-sample:settings.assistant.sample1")
        );

        let make_ref = |component_id: &str, field_key: &str| AgentReference {
            component_id: component_id.to_string(),
            component_name: component_id.to_string(),
            field_key: field_key.to_string(),
            field_label: field_key.to_string(),
        };

        let refs = vec![
            make_ref("appearance-config", ""),
            make_ref("appearance-config", "theme"),
            make_ref("appearance-config", "theme"),
            make_ref("appearance-config", "theme#1"),
        ];
        let ids: Vec<SharedString> = (0..refs.len())
            .map(|idx| assistant_reference_element_id("msg-42", &refs, idx))
            .collect();
        assert_eq!(
            ids,
            vec![
                SharedString::from("assistant-ref:msg-42:appearance-config:"),
                SharedString::from("assistant-ref:msg-42:appearance-config:theme"),
                SharedString::from("assistant-ref#1:msg-42:appearance-config:theme"),
                SharedString::from("assistant-ref:msg-42:appearance-config:theme#1"),
            ]
        );
        assert_eq!(ids.iter().cloned().collect::<HashSet<_>>().len(), 4);

        // 重排后唯一引用的 ID 保持稳定不变。
        let reordered = vec![
            make_ref("appearance-config", "theme"),
            make_ref("appearance-config", ""),
        ];
        assert_eq!(
            assistant_reference_element_id("msg-42", &reordered, 0),
            ids[1]
        );
        assert_eq!(
            assistant_reference_element_id("msg-42", &reordered, 1),
            ids[0]
        );
    }
}
