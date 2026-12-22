//! 模型管理专属页状态机、纯变更函数、即时防抖持久化与连接测试。
//!
//! 负责维护 `model-config` 的纯模型池本地编辑态快照、左侧「全部模型 / 单提供商」导航、
//! 可折叠连接表单的 500ms 防抖与切页/收起/切换提供商/切往「全部模型」/关窗前冲刷落盘；
//! 持久化真相归 `ConfigManager`，网络探测委托 `ModelManager`。

mod all_models;
mod dialogs;
mod render;
mod sheet;

use std::sync::Arc;
use std::time::Duration;

use futures::channel::oneshot;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{App, AppContext as _, Context, Entity, Focusable as _, Subscription, Task, Window};
use hare_core::core::config::ConfigManager;
use hare_core::core::host::Host as _;
use hare_core::core::model::{
    default_provider_id_base, find_endpoint, find_plan, find_vendor, generate_provider_id,
    AnthropicAuthMode, ConnectionTestResult, DiscoveredModel, ModelConfigSettings,
    ModelEntryConfig, PlanPreset, ProtocolEndpoint, ProviderConfig, ProviderProtocol, VendorPreset,
    MODEL_CONFIG_ID,
};
use hare_core::runtime;
use hare_core::state::app_state::AppState;

use super::shell::{
    resolve_post_flush_action, tr, FlushTarget, Page, PostFlushAction, SettingsShell,
    SettingsSubView, SubViewEscapeEffect, SubViewGuardState,
};

/// 连接输入框（`base_url` / `api_key`）自动防抖保存延迟（毫秒）。
const CONNECTION_DEBOUNCE_MS: u64 = 500;

/// 保存成功状态轻提示自动消隐延迟（毫秒）。
const SAVED_INDICATOR_TTL_MS: u64 = 1600;

/// 左侧提供商列表达到该数量及以上时展示筛选输入框。
pub(super) const PROVIDER_FILTER_MIN_COUNT: usize = 4;

/// 模型管理左侧导航当前选中目标（总览池或单个提供商详情）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ModelsSelection {
    /// 跨厂商「全部模型」模型池总览。
    AllModels,
    /// 指定提供商实例的详情工作区。
    Provider(String),
}

impl ModelsSelection {
    /// 返回当前选中的提供商 ID；处于「全部模型」总览时返回 `None`。
    pub(super) fn provider_id(&self) -> Option<&str> {
        match self {
            Self::AllModels => None,
            Self::Provider(id) => Some(id.as_str()),
        }
    }
}

/// 模型列表的角色筛选页签状态。
///
/// 仅限 `settings::models` 内部用于过滤「全部模型」或单提供商下的模型条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ModelKindFilter {
    /// 显示全部模型（对话与向量）。
    #[default]
    All,
    /// 仅显示对话（chat）模型。
    Chat,
    /// 仅显示向量（embedding）模型。
    Embedding,
}

/// 模型管理页顶部的即时保存状态指示器。
///
/// 仅限 `settings::models` 内部使用，反映防抖写盘与落盘确认进度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum SaveIndicator {
    /// 空闲态：无在途保存且无需展示刚保存提示。
    #[default]
    Idle,
    /// 保存中：正在将修改写入 `ConfigManager`（展示 `settings.models.saving`）。
    Saving,
    /// 已保存：最近一次即时保存已成功落盘（展示 `settings.models.saved`）。
    Saved,
}

/// 提供商连通性探测的运行状态枚举。
///
/// 仅限 `settings::models` 内部使用，驱动连接测试按钮与行内结果提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ConnectionTestStatus {
    /// 正在请求远端 `/models` 或 `/api/tags` 探测连通性。
    Testing,
    /// 探测成功（区分「已列出模型」与「端点可达但不开放列表」）。
    Success(ConnectionTestResult),
    /// 探测失败，携带可读中文错误说明。
    Failed(String),
}

/// 绑定到具体提供商实例的连接测试状态快照。
///
/// 仅限 `settings::models` 内部持有，通过 `provider_id` 与递增 `request_id`
/// 隔离跨提供商切换与并发重复点击导致的陈旧结果污染。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProviderConnectionTestState {
    /// 本次测试归属的提供商实例 ID。
    pub(super) provider_id: String,
    /// 单调递增请求序号，防止旧异步探测结果覆盖新测试状态。
    pub(super) request_id: u64,
    /// 当前测试阶段与结果。
    pub(super) status: ConnectionTestStatus,
}

/// 添加提供商时的一组表单输入参数。
#[derive(Debug, Clone)]
pub(super) struct AddProviderSubmission {
    /// 选中的厂商预设 ID（自定义来源为 `None`）。
    pub(super) preset_id: Option<String>,
    /// 选中的套餐 ID（自定义来源为 `None`）。
    pub(super) plan_id: Option<String>,
    /// 提供商展示名称。
    pub(super) name: String,
    /// 通信协议。
    pub(super) protocol: ProviderProtocol,
    /// 服务根地址。
    pub(super) base_url: String,
    /// 可选初始 API Key（Ollama 下为空串）。
    pub(super) api_key: String,
    /// Anthropic 协议鉴权头模式。
    pub(super) anthropic_auth: AnthropicAuthMode,
}

/// 模型配置串行持久化队列中的单条写盘请求。
///
/// 仅限 `settings::models` 内部使用，绑定配置快照、`save_revision` 与可选关窗冲刷目标。
#[derive(Debug, Clone)]
pub(super) struct QueuedPersistRequest {
    /// 待写入 `ConfigManager` 的强类型配置快照。
    pub(super) snapshot: ModelConfigSettings,
    /// 发起本条请求时的 `ModelsPage::save_revision` 修订号。
    pub(super) revision: u64,
    /// 若本条请求由关窗保护冲刷发起，携带对应收尾目标；普通即时保存为 `None`。
    pub(super) flush_target: Option<FlushTarget>,
}

/// 单次后台 `apply_settings` 完成后串行持久化队列返回的下一步调度动作。
#[derive(Debug)]
pub(super) enum PersistFinishAction {
    /// 在途期间仍有更新快照排队：立即按顺序发出合并后的下一条写盘请求。
    DispatchNext {
        /// 排队中合并后的最新待写盘请求。
        next: QueuedPersistRequest,
        /// 刚刚完成的前一次请求若失败，则携带其错误信息用于提示（回滚推迟到队列收敛后）。
        prior_error: Option<String>,
    },
    /// 队列已清空且最后一次写盘成功：更新保存指示器、处理延迟外部同步与可选关窗。
    IdleSaved {
        /// 本次成功完成请求的修订号。
        completed_revision: u64,
        /// 本次成功完成请求携带的可选关窗冲刷目标。
        flush_target: Option<FlushTarget>,
    },
    /// 队列已清空且最后一次写盘失败：回滚 `ModelsPage` 到 `ConfigManager` 当前已持久化快照。
    FailedRollback {
        /// 失败原因文本。
        error: String,
    },
}

/// 模型配置串行持久化队列（单在途请求 + 最新待发快照合并槽）。
///
/// 仅限 `ModelsPage` 内部使用：保证任意时刻最多只有 1 个 `apply_settings` 任务在后台执行，
/// 防止连续操作派出的多个 `runtime::spawn` 任务在异步互斥锁外乱序写盘覆盖新配置。
#[derive(Debug, Default)]
pub(super) struct ModelsPersistQueue {
    /// 当前正在后台 `apply_settings` 执行中的请求；`None` 表示当前无在途写盘。
    in_flight: Option<QueuedPersistRequest>,
    /// 在途期间积累的最新待写盘快照（后写覆盖前写，保证只发最新快照）；空闲时为 `None`。
    pending: Option<QueuedPersistRequest>,
}

impl ModelsPersistQueue {
    /// 是否有写盘请求正在后台执行中。
    pub(super) fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// 队列是否忙碌（存在在途写盘或尚有排队待发快照）。
    pub(super) fn is_busy(&self) -> bool {
        self.in_flight.is_some() || self.pending.is_some()
    }

    /// 丢弃尚未发出的排队快照（保留已发出在途任务，确保其完成回调仍能成对收敛）。
    pub(super) fn cancel_pending(&mut self) {
        self.pending = None;
    }

    /// 入队一条写盘请求；空闲时占槽并返回请求用于立即派发，忙碌时合并覆写 `pending` 槽并返回 `None`。
    pub(super) fn enqueue(
        &mut self,
        snapshot: ModelConfigSettings,
        revision: u64,
        flush_target: Option<FlushTarget>,
    ) -> Option<QueuedPersistRequest> {
        let req = QueuedPersistRequest {
            snapshot,
            revision,
            flush_target,
        };
        if self.in_flight.is_none() {
            self.in_flight = Some(req.clone());
            Some(req)
        } else {
            self.pending = Some(req);
            None
        }
    }

    /// 在途写盘任务结束时推进队列状态，返回下一步串行调度、收敛或回滚指令。
    pub(super) fn on_finish(&mut self, result: Result<(), String>) -> PersistFinishAction {
        let completed = self.in_flight.take();
        if let Some(next) = self.pending.take() {
            self.in_flight = Some(next.clone());
            return PersistFinishAction::DispatchNext {
                next,
                prior_error: result.err(),
            };
        }
        match result {
            Ok(()) => PersistFinishAction::IdleSaved {
                completed_revision: completed.as_ref().map(|req| req.revision).unwrap_or(0),
                flush_target: completed.and_then(|req| req.flush_target),
            },
            Err(error) => PersistFinishAction::FailedRollback { error },
        }
    }
}

/// 模型管理子视图完整状态（仅限 `settings` 模块内部使用）。
pub(super) struct ModelsPage {
    /// 应用内核状态引用（供读配置、异步持久化与模型连接测试调用）。
    state: Arc<AppState>,
    /// 当前页面持有的模型配置快照（草稿与即时落盘同步源）。
    pub(super) config: ModelConfigSettings,
    /// 左侧导航当前选中的页面（全部模型总览或具体提供商详情）。
    pub(super) selection: ModelsSelection,
    /// 当前选中提供商的连接配置卡片是否处于展开编辑态。
    pub(super) connection_expanded: bool,
    /// 左侧提供商列表实时筛选关键词。
    pub(super) provider_filter: String,
    /// 单提供商详情页的模型实时筛选关键词。
    pub(super) model_filter: String,
    /// 单提供商详情页的模型角色筛选页签。
    pub(super) model_kind_filter: ModelKindFilter,
    /// 「全部模型」总览页的模型实时筛选关键词。
    pub(super) all_models_filter: String,
    /// 「全部模型」总览页的模型角色筛选页签。
    pub(super) all_models_kind_filter: ModelKindFilter,
    /// 左侧提供商筛选输入框实体。
    pub(super) provider_filter_input: Entity<InputState>,
    /// 单提供商详情页模型搜索输入框实体。
    pub(super) model_filter_input: Entity<InputState>,
    /// 「全部模型」总览页模型搜索输入框实体。
    pub(super) all_models_filter_input: Entity<InputState>,
    /// 当前选中提供商的服务根地址输入框实体。
    pub(super) base_url_input: Entity<InputState>,
    /// 当前选中提供商的认证密钥输入框实体（默认掩码）。
    pub(super) api_key_input: Entity<InputState>,
    /// 存在尚未冲刷落盘的连接文本编辑时记录其所属提供商 ID；干净态为 `None`。
    pub(super) connection_dirty_provider: Option<String>,
    /// 即时保存递增修订号（用于校验异步写盘与关窗冲刷结果一致性）。
    pub(super) save_revision: u64,
    /// 连接字段防抖定时器独立修订号，防止在途写盘回滚误取消活跃防抖。
    pub(super) debounce_revision: u64,
    /// 顶部保存状态轻提示状态。
    pub(super) save_state: SaveIndicator,
    /// 串行持久化队列（单在途 + 最新快照合并槽），避免多写并发乱序。
    pub(super) persist_queue: ModelsPersistQueue,
    /// 写盘在途期间若收到外部 `ConfigChanged` / `Lagged` 事件，置为 `true` 待队列收敛后再同步。
    pub(super) deferred_external_sync: bool,
    /// 连接字段 500ms 防抖异步任务句柄；被替换或置 `None` 时自动取消前序定时器。
    pub(super) debounce_task: Option<Task<()>>,
    /// 当前选中提供商最近一次连接探测状态；未测试或切换/编辑后为 `None`。
    pub(super) connection_test: Option<ProviderConnectionTestState>,
    /// 单调递增的连接探测请求序号（防止过时异步探测写回状态）。
    pub(super) test_revision: u64,
    /// 输入框事件订阅句柄（随视图销毁释放）。
    subscriptions: Vec<Subscription>,
}

impl ModelsPage {
    /// 构造模型管理子视图状态，从 `ConfigManager` 加载初始配置并初始化输入实体。
    ///
    /// 参数：`state` - 应用内核状态；`window`/`cx` - GPUI 窗口与 `SettingsShell` 上下文。
    /// 返回：初始化完成的 `ModelsPage`。
    pub(super) fn new(
        state: Arc<AppState>,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> Self {
        let config = load_model_config_settings(&state.get_config_manager());
        let selection = if let Some(first) = config.providers.first() {
            ModelsSelection::Provider(first.id.clone())
        } else {
            ModelsSelection::AllModels
        };
        let initial_provider = selection
            .provider_id()
            .and_then(|id| config.providers.iter().find(|p| p.id == id));
        let connection_expanded = initial_provider
            .is_some_and(|provider| should_expand_connection_by_default(provider, None));
        let initial_base_url = initial_provider
            .map(|p| p.base_url.clone())
            .unwrap_or_default();
        let initial_api_key = initial_provider
            .map(|p| p.api_key.clone())
            .unwrap_or_default();

        let provider_filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(&state, "settings.models.providers.filterPlaceholder"))
        });
        let model_filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(&state, "settings.models.list.searchPlaceholder"))
        });
        let all_models_filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(&state, "settings.models.list.searchPlaceholder"))
        });
        let (base_placeholder, api_placeholder) =
            connection_input_placeholders(&state, initial_provider);
        let base_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(base_placeholder)
                .default_value(initial_base_url)
        });
        let api_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(api_placeholder)
                .masked(true)
                .default_value(initial_api_key)
        });

        Self {
            state,
            config,
            selection,
            connection_expanded,
            provider_filter: String::new(),
            model_filter: String::new(),
            model_kind_filter: ModelKindFilter::default(),
            all_models_filter: String::new(),
            all_models_kind_filter: ModelKindFilter::default(),
            provider_filter_input,
            model_filter_input,
            all_models_filter_input,
            base_url_input,
            api_key_input,
            connection_dirty_provider: None,
            save_revision: 0,
            debounce_revision: 0,
            save_state: SaveIndicator::default(),
            persist_queue: ModelsPersistQueue::default(),
            deferred_external_sync: false,
            debounce_task: None,
            connection_test: None,
            test_revision: 0,
            subscriptions: Vec::new(),
        }
    }

    /// 取消待执行的连接字段防抖定时器并递增防抖修订号，避免已就绪旧回调误冲刷。
    fn cancel_debounce(&mut self) {
        self.debounce_task = None;
        cancel_debounce_revision(&mut self.debounce_revision);
    }

    /// 取消防抖定时器，将输入框当前 `base_url`/`api_key` 合并到目标提供商并串行持久化。
    fn flush_connection_edits_inner(
        &mut self,
        target: Option<FlushTarget>,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> bool {
        if self.connection_dirty_provider.is_none() {
            return false;
        }
        self.cancel_debounce();
        let live_base_url = self.base_url_input.read(cx).value().to_string();
        let live_api_key = self.api_key_input.read(cx).value().to_string();
        let changed = merge_live_connection_inputs_into_provider(
            &mut self.config,
            &mut self.connection_dirty_provider,
            self.selection.provider_id(),
            &live_base_url,
            &live_api_key,
        );
        if !changed {
            if target == Some(FlushTarget::CloseWindow) {
                if self.persist_queue.is_busy() {
                    self.enqueue_persist_snapshot(target, window, cx);
                } else {
                    cx.defer_in(window, |this, _, _| {
                        this.host.hide_settings_window();
                    });
                }
            }
            return true;
        }
        self.enqueue_persist_snapshot(target, window, cx);
        true
    }

    /// 将当前 `self.config` 快照入队到串行持久化队列；若当前无在途写盘则立即派发后台写入。
    fn enqueue_persist_snapshot(
        &mut self,
        flush: Option<FlushTarget>,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        self.save_revision = self.save_revision.wrapping_add(1);
        let revision = self.save_revision;
        let snapshot = self.config.clone();
        if let Err(error) = serde_json::to_value(&snapshot) {
            let title = tr(&self.state, "settings.models.saveFailedTitle");
            let detail = error.to_string();
            tracing::warn!(error = %detail, "序列化 ModelConfigSettings 失败");
            cx.defer_in(window, move |this, window, cx| {
                let should_rollback_now = apply_pre_enqueue_serialization_error(
                    this.models.persist_queue.is_in_flight(),
                    this.models.persist_queue.is_busy(),
                    &mut this.models.save_state,
                    &mut this.models.deferred_external_sync,
                );
                if should_rollback_now {
                    this.apply_config_manager_snapshot(window, cx);
                }
                this.push_settings_error_toast("models-save", &title, &detail, window, cx);
                cx.notify();
            });
            return;
        }
        self.save_state = SaveIndicator::Saving;
        if let Some(req) = self.persist_queue.enqueue(snapshot, revision, flush) {
            self.dispatch_persist_request(req, window, cx);
        }
        cx.notify();
    }

    /// 将单条队列请求派发到 `hare_core::runtime::spawn` 执行 `ConfigManager::apply_settings`。
    fn dispatch_persist_request(
        &self,
        req: QueuedPersistRequest,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        let config_mgr = self.state.get_config_manager();
        let payload = match serde_json::to_value(&req.snapshot) {
            Ok(value) => value,
            Err(error) => {
                let err_msg = error.to_string();
                cx.defer_in(window, move |this, window, cx| {
                    this.models_handle_persist_finished(Err(err_msg), window, cx);
                });
                return;
            }
        };
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = config_mgr
                .apply_settings(MODEL_CONFIG_ID, payload)
                .await
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let mapped = match result {
                    Ok(inner) => inner,
                    Err(_) => Err(this.tr("error.internalError")),
                };
                this.models_handle_persist_finished(mapped, window, cx);
            });
        })
        .detach();
    }

    /// 将 `base_url_input` 与 `api_key_input` 对齐到当前选中提供商，并更新动态占位提示。
    fn models_sync_connection_inputs_target(
        &self,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        sync_connection_inputs_to_selection(
            &self.state,
            &self.config,
            self.selection.provider_id(),
            &self.base_url_input,
            &self.api_key_input,
            window,
            cx,
        );
    }

    /// 清空单提供商详情页模型列表的搜索关键词、角色筛选页签及对应输入框状态。
    pub(super) fn clear_model_filters(&mut self, window: &mut Window, cx: &mut App) {
        self.model_filter.clear();
        self.model_kind_filter = ModelKindFilter::All;
        if !self.model_filter_input.read(cx).value().is_empty() {
            self.model_filter_input
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
    }

    /// 清空「全部模型」总览页的搜索关键词、角色筛选页签及对应输入框状态。
    pub(super) fn clear_all_models_filters(&mut self, window: &mut Window, cx: &mut App) {
        self.all_models_filter.clear();
        self.all_models_kind_filter = ModelKindFilter::All;
        if !self.all_models_filter_input.read(cx).value().is_empty() {
            self.all_models_filter_input
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
    }

    /// 清空左侧提供商列表的筛选关键词及输入框状态。
    pub(super) fn clear_provider_filter(&mut self, window: &mut Window, cx: &mut App) {
        self.provider_filter.clear();
        if !self.provider_filter_input.read(cx).value().is_empty() {
            self.provider_filter_input
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
    }

    /// 当提供商数量低于筛选阈值时清空侧栏筛选词与输入框状态。
    pub(super) fn clear_provider_filter_if_hidden(&mut self, window: &mut Window, cx: &mut App) {
        if self.config.providers.len() < PROVIDER_FILTER_MIN_COUNT {
            self.clear_provider_filter(window, cx);
        }
    }
}

impl SettingsSubView for ModelsPage {
    fn guard_state(&self) -> SubViewGuardState {
        SubViewGuardState {
            dirty: self.connection_dirty_provider.is_some(),
            is_immediate: true,
            ..SubViewGuardState::default()
        }
    }

    fn has_pending_edits(&self) -> bool {
        self.connection_dirty_provider.is_some()
    }

    fn has_open_overlay(&self, _cx: &App) -> bool {
        false
    }

    fn has_composing_input(&self, window: &Window, cx: &App) -> bool {
        let is_focused_composing = |state: &Entity<InputState>| {
            state.focus_handle(cx).is_focused(window) && state.read(cx).is_composing()
        };
        is_focused_composing(&self.provider_filter_input)
            || is_focused_composing(&self.model_filter_input)
            || is_focused_composing(&self.all_models_filter_input)
            || is_focused_composing(&self.base_url_input)
            || is_focused_composing(&self.api_key_input)
    }

    fn try_handle_escape(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<SettingsShell>,
    ) -> SubViewEscapeEffect {
        SubViewEscapeEffect::Unhandled
    }

    fn flush_and_close(
        &mut self,
        target: FlushTarget,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> bool {
        self.flush_connection_edits_inner(Some(target), window, cx)
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<SettingsShell>) {
        self.cancel_debounce();
        self.connection_dirty_provider = None;
        self.save_revision = self.save_revision.wrapping_add(1);
        self.persist_queue.cancel_pending();
        self.deferred_external_sync = false;
        self.save_state = if self.persist_queue.is_in_flight() {
            SaveIndicator::Saving
        } else {
            SaveIndicator::Idle
        };
        self.connection_test = None;
        self.config = load_model_config_settings(&self.state.get_config_manager());
        self.clear_provider_filter_if_hidden(window, cx);
        let prev_selection = self.selection.clone();
        self.selection = resolve_models_selection(&self.config, &self.selection);
        if prev_selection != self.selection {
            self.clear_model_filters(window, cx);
            self.connection_expanded = self
                .selection
                .provider_id()
                .and_then(|id| self.config.providers.iter().find(|p| p.id == id))
                .is_some_and(|p| should_expand_connection_by_default(p, None));
        }
        self.models_sync_connection_inputs_target(window, cx);
        cx.notify();
    }
}

impl SettingsShell {
    /// 初始化模型管理页全部输入框的事件订阅（仅在 `SettingsShell::new` 调用一次）。
    pub(super) fn init_models_subscriptions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let provider_filter_sub = cx.subscribe_in(
            &self.models.provider_filter_input,
            window,
            |this, input, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.models.provider_filter = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let model_filter_sub = cx.subscribe_in(
            &self.models.model_filter_input,
            window,
            |this, input, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.models.model_filter = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let all_models_filter_sub = cx.subscribe_in(
            &self.models.all_models_filter_input,
            window,
            |this, input, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.models.all_models_filter = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let base_url_sub = cx.subscribe_in(
            &self.models.base_url_input,
            window,
            |this, _input, event, window, cx| match event {
                InputEvent::Change => this.models_on_connection_input_changed(window, cx),
                InputEvent::Blur => {
                    this.models_flush_connection_edits(None, window, cx);
                }
                _ => {}
            },
        );
        let api_key_sub = cx.subscribe_in(
            &self.models.api_key_input,
            window,
            |this, _input, event, window, cx| match event {
                InputEvent::Change => this.models_on_connection_input_changed(window, cx),
                InputEvent::Blur => {
                    this.models_flush_connection_edits(None, window, cx);
                }
                _ => {}
            },
        );
        self.models.subscriptions.extend([
            provider_filter_sub,
            model_filter_sub,
            all_models_filter_sub,
            base_url_sub,
            api_key_sub,
        ]);
    }

    /// 切入 `Category::Models` 时在空闲态刷新本地配置快照。
    pub(super) fn models_sync_if_idle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.models.connection_dirty_provider.is_some()
            || self.models.persist_queue.is_busy()
            || self.models.save_state == SaveIndicator::Saving
        {
            return;
        }
        self.models_on_external_config_changed(window, cx);
    }

    /// 语言切换或事件重同步后，刷新模型管理页全部持久化输入框的占位提示文本。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn models_sync_language_placeholders(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let provider_ph = tr(&self.state, "settings.models.providers.filterPlaceholder");
        self.models.provider_filter_input.update(cx, |state, cx| {
            state.set_placeholder(provider_ph, window, cx)
        });

        let model_search_ph = tr(&self.state, "settings.models.list.searchPlaceholder");
        self.models.model_filter_input.update(cx, |state, cx| {
            state.set_placeholder(model_search_ph.clone(), window, cx)
        });
        self.models.all_models_filter_input.update(cx, |state, cx| {
            state.set_placeholder(model_search_ph, window, cx)
        });

        let selected_provider = self
            .models
            .selection
            .provider_id()
            .and_then(|id| self.models.config.providers.iter().find(|p| p.id == id));
        let (base_ph, api_ph) = connection_input_placeholders(&self.state, selected_provider);
        self.models
            .base_url_input
            .update(cx, |state, cx| state.set_placeholder(base_ph, window, cx));
        self.models
            .api_key_input
            .update(cx, |state, cx| state.set_placeholder(api_ph, window, cx));
    }

    /// 响应外部 `HostEvent::ConfigChanged { component_id: MODEL_CONFIG_ID }` 或事件积压重同步。
    pub(super) fn models_on_external_config_changed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if should_defer_external_config_sync(self.models.persist_queue.is_busy()) {
            self.models.deferred_external_sync = true;
            return;
        }
        self.models.deferred_external_sync = false;
        self.apply_config_manager_snapshot(window, cx);
    }

    /// 从 `ConfigManager` 读取最新 `model-config` 快照并同步导航选中项与连接输入。
    fn apply_config_manager_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let latest = load_model_config_settings(&self.state.get_config_manager());
        let prev_selection = self.models.selection.clone();
        let next_selection = resolve_models_selection(&latest, &prev_selection);
        self.models.config = latest;
        self.models.clear_provider_filter_if_hidden(window, cx);
        self.models.selection = next_selection;

        if prev_selection != self.models.selection {
            self.models.cancel_debounce();
            self.models.connection_dirty_provider = None;
            self.models.connection_test = None;
            self.models.clear_model_filters(window, cx);
            self.models.connection_expanded = self
                .models
                .selection
                .provider_id()
                .and_then(|id| self.models.config.providers.iter().find(|p| p.id == id))
                .is_some_and(|p| should_expand_connection_by_default(p, None));
        }

        if !should_skip_external_connection_input_sync(
            self.models.connection_dirty_provider.as_deref(),
            self.models.selection.provider_id(),
        ) {
            self.models_sync_connection_inputs(window, cx);
        }
        cx.notify();
    }

    /// 推进串行持久化队列的完成回调：依次派发排队快照、收敛 `Saved` / 关窗 / 延迟同步，或在最终失败时回滚。
    fn models_handle_persist_finished(
        &mut self,
        result: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.models.persist_queue.on_finish(result) {
            PersistFinishAction::DispatchNext { next, prior_error } => {
                if let Some(error) = prior_error {
                    let title = self.tr("settings.models.saveFailedTitle");
                    self.push_settings_error_toast("models-save", &title, &error, window, cx);
                }
                self.models.save_state = SaveIndicator::Saving;
                self.models.dispatch_persist_request(next, window, cx);
            }
            PersistFinishAction::IdleSaved {
                completed_revision,
                flush_target,
            } => {
                let page_is_models = self.page() == Page::Models;
                let no_pending_connection_edits = self.models.connection_dirty_provider.is_none();
                let (schedule_saved_fadeout, should_apply_deferred, post_action) =
                    resolve_idle_saved_transition(
                        self.models.save_revision,
                        completed_revision,
                        &mut self.models.save_state,
                        &mut self.models.deferred_external_sync,
                        page_is_models,
                        no_pending_connection_edits,
                        flush_target,
                    );
                if schedule_saved_fadeout {
                    cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(SAVED_INDICATOR_TTL_MS))
                            .await;
                        let _ = this.update_in(cx, |this, _window, cx| {
                            if this.models.save_revision == completed_revision
                                && this.models.save_state == SaveIndicator::Saved
                            {
                                this.models.save_state = SaveIndicator::Idle;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
                if should_apply_deferred {
                    self.apply_config_manager_snapshot(window, cx);
                }
                if post_action == PostFlushAction::HideWindow {
                    self.host.hide_settings_window();
                }
            }
            PersistFinishAction::FailedRollback { error } => {
                apply_failed_rollback_state(
                    &mut self.models.save_state,
                    &mut self.models.deferred_external_sync,
                );
                self.apply_config_manager_snapshot(window, cx);
                let title = self.tr("settings.models.saveFailedTitle");
                self.push_settings_error_toast("models-save", &title, &error, window, cx);
            }
        }
        cx.notify();
    }

    /// 就地同步 `base_url_input` 与 `api_key_input` 到当前选中提供商的连接配置。
    fn models_sync_connection_inputs(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.models.models_sync_connection_inputs_target(window, cx);
    }

    /// 读取带占位符插值的当前语言译文（供 `settings` 渲染层复用）。
    ///
    /// 参数：`key` - i18n key；`args` - 占位符名称与替换文本切片。
    /// 返回：完成单遍插值后的本地化文本。
    pub(super) fn tr_args(&self, key: &str, args: &[(&str, &str)]) -> String {
        let i18n = self.state.get_i18n_manager();
        i18n.t_args(&i18n.current_language(), key, args)
    }

    /// 在执行离散配置变更前，先静默把在途连接编辑合并进 `self.models.config`（不单独发一次多余写盘）。
    fn models_absorb_pending_connection_edits(&mut self, cx: &App) -> bool {
        if self.models.connection_dirty_provider.is_none() {
            return false;
        }
        self.models.cancel_debounce();
        let live_base_url = self.models.base_url_input.read(cx).value().to_string();
        let live_api_key = self.models.api_key_input.read(cx).value().to_string();
        merge_live_connection_inputs_into_provider(
            &mut self.models.config,
            &mut self.models.connection_dirty_provider,
            self.models.selection.provider_id(),
            &live_base_url,
            &live_api_key,
        )
    }

    /// 吸收在途连接编辑并执行离散变更；只要两者任一实际修改了 `self.models.config` 即触发持久化。
    fn models_mutate_and_persist(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        mutate: impl FnOnce(&mut ModelConfigSettings) -> bool,
    ) {
        let had_dirty = self.models.connection_dirty_provider.is_some();
        if had_dirty {
            self.models.cancel_debounce();
        }
        let live_base_url = if had_dirty {
            self.models.base_url_input.read(cx).value().to_string()
        } else {
            String::new()
        };
        let live_api_key = if had_dirty {
            self.models.api_key_input.read(cx).value().to_string()
        } else {
            String::new()
        };
        let should_persist = apply_discrete_action_with_pending_connection(
            &mut self.models.config,
            &mut self.models.connection_dirty_provider,
            self.models.selection.provider_id(),
            &live_base_url,
            &live_api_key,
            mutate,
        );
        if should_persist {
            self.models_persist_now(None, window, cx);
        }
    }

    /// 当连接输入框发生文本改动时，更新脏状态标记、清除旧连接测试结果并安排 500ms 防抖保存。
    fn models_on_connection_input_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider_id) = self.models.selection.provider_id().map(str::to_string) else {
            return;
        };
        if self
            .models
            .connection_test
            .as_ref()
            .is_some_and(|test| test.provider_id == provider_id)
        {
            self.models.connection_test = None;
        }
        let live_base_url = self.models.base_url_input.read(cx).value().to_string();
        let live_api_key = self.models.api_key_input.read(cx).value().to_string();
        let has_diff = self
            .models
            .config
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .is_some_and(|provider| {
                let base_diff = provider.base_url != live_base_url.trim().trim_end_matches('/');
                let key_diff = match provider.protocol {
                    ProviderProtocol::OpenAiCompatible | ProviderProtocol::Anthropic => {
                        provider.api_key != live_api_key.trim()
                    }
                    ProviderProtocol::Ollama => false,
                };
                base_diff || key_diff
            });
        if has_diff {
            self.models.connection_dirty_provider = Some(provider_id);
            self.models_schedule_connection_save(window, cx);
        } else {
            self.models.connection_dirty_provider = None;
            self.models.cancel_debounce();
            self.models.save_revision = self.models.save_revision.wrapping_add(1);
        }
        cx.notify();
    }

    /// 安排 500ms 防抖保存任务；替代前序定时任务并绑定独立 `debounce_revision`。
    pub(in crate::settings) fn models_schedule_connection_save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let debounce_rev = schedule_debounce_revisions(
            &mut self.models.save_revision,
            &mut self.models.debounce_revision,
            &mut self.models.save_state,
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(CONNECTION_DEBOUNCE_MS))
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.models.debounce_revision == debounce_rev {
                    this.models_flush_connection_edits(None, window, cx);
                }
            });
        });
        self.models.debounce_task = Some(task);
    }

    /// 立即取消防抖并将待落盘的连接文本合并写入 `self.models.config` 后持久化。
    pub(in crate::settings) fn models_flush_connection_edits(
        &mut self,
        target: Option<FlushTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.models.flush_connection_edits_inner(target, window, cx)
    }

    /// 立即持久化当前 `self.models.config`（通过串行队列排期）并更新保存提示态。
    pub(in crate::settings) fn models_persist_now(
        &mut self,
        flush: Option<FlushTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models.enqueue_persist_snapshot(flush, window, cx);
    }

    /// 切换到「全部模型」模型池总览：若当前提供商存在未冲刷连接编辑，先立即冲刷落盘。
    pub(in crate::settings) fn models_select_all_models(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.models.selection == ModelsSelection::AllModels {
            return;
        }
        let _ = self.models_flush_connection_edits(None, window, cx);
        self.models.selection = ModelsSelection::AllModels;
        self.models.connection_test = None;
        self.models.connection_expanded = false;
        cx.notify();
    }

    /// 切换左侧提供商选择：先将待落盘连接编辑冲刷回旧提供商，再切换到新提供商并加载其输入框。
    pub(in crate::settings) fn models_select_provider(
        &mut self,
        provider_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.models.selection.provider_id() == Some(provider_id) {
            return;
        }
        let live_base_url = self.models.base_url_input.read(cx).value().to_string();
        let live_api_key = self.models.api_key_input.read(cx).value().to_string();
        let mut selected_opt = self.models.selection.provider_id().map(str::to_string);
        let (flushed, switched) = switch_provider_and_flush_connection(
            &mut self.models.config,
            &mut selected_opt,
            &mut self.models.connection_dirty_provider,
            provider_id,
            &live_base_url,
            &live_api_key,
        );
        if !switched {
            return;
        }
        self.models.selection = ModelsSelection::Provider(provider_id.to_string());
        self.models.cancel_debounce();
        self.models.connection_test = None;
        self.models.clear_model_filters(window, cx);
        self.models.connection_expanded = self
            .models
            .config
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .is_some_and(|p| should_expand_connection_by_default(p, None));
        self.models_sync_connection_inputs(window, cx);
        if flushed {
            self.models_persist_now(None, window, cx);
        } else {
            cx.notify();
        }
    }

    /// 展开或收起当前选中提供商的连接配置卡片；收起前立即冲刷未保存连接编辑。
    pub(in crate::settings) fn models_toggle_connection_expanded(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.models.connection_expanded {
            let _ = self.models_flush_connection_edits(None, window, cx);
            self.models.connection_expanded = false;
        } else {
            self.models.connection_expanded = true;
        }
        cx.notify();
    }

    /// 切换指定提供商的通信协议并立即持久化（若关联预设支持目标协议端点则同步默认地址与鉴权方式）。
    pub(in crate::settings) fn models_set_protocol(
        &mut self,
        provider_id: &str,
        protocol: ProviderProtocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_id = provider_id.to_string();
        let is_selected = self.models.selection.provider_id() == Some(provider_id);
        let mut url_updated = false;
        self.models_mutate_and_persist(window, cx, |cfg| {
            let Some(provider) = cfg.providers.iter_mut().find(|p| p.id == target_id) else {
                return false;
            };
            if provider.protocol == protocol {
                return false;
            }
            let prev_default_url =
                find_preset_endpoint_for_provider(provider).map(|ep| ep.base_url);
            provider.protocol = protocol;
            if let Some(ep) = find_preset_endpoint_for_provider(provider) {
                if prev_default_url.is_some_and(|old| provider.base_url == old)
                    || provider.base_url.trim().is_empty()
                {
                    provider.base_url = ep.base_url.to_string();
                    url_updated = true;
                }
                if protocol == ProviderProtocol::Anthropic {
                    provider.anthropic_auth = ep.anthropic_auth;
                }
            }
            true
        });
        if is_selected {
            self.models.connection_test = None;
            if url_updated {
                self.models_sync_connection_inputs(window, cx);
            } else {
                let (base_ph, api_ph) = connection_input_placeholders(
                    &self.state,
                    self.models
                        .config
                        .providers
                        .iter()
                        .find(|p| p.id == provider_id),
                );
                self.models
                    .base_url_input
                    .update(cx, |s, cx| s.set_placeholder(base_ph, window, cx));
                self.models
                    .api_key_input
                    .update(cx, |s, cx| s.set_placeholder(api_ph, window, cx));
            }
            cx.notify();
        }
    }

    /// 切换指定提供商的 Anthropic 鉴权头模式（`x-api-key` / `Bearer`）并立即持久化。
    pub(in crate::settings) fn models_set_anthropic_auth(
        &mut self,
        provider_id: &str,
        auth: AnthropicAuthMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_id = provider_id.to_string();
        let is_selected = self.models.selection.provider_id() == Some(provider_id);
        self.models_mutate_and_persist(window, cx, |cfg| {
            let Some(provider) = cfg.providers.iter_mut().find(|p| p.id == target_id) else {
                return false;
            };
            if provider.anthropic_auth == auth {
                return false;
            }
            provider.anthropic_auth = auth;
            true
        });
        if is_selected {
            self.models.connection_test = None;
            cx.notify();
        }
    }

    /// 使用当前实时连接输入（未落盘亦可）测试选中提供商连通性，并同步冲刷待保存连接编辑。
    ///
    /// 探测失败时自动展开连接配置区方便修改地址或 Key；`ListingUnsupported` 视为非失败态保持原展开状态。
    pub(in crate::settings) fn models_test_connection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(provider_id) = self.models.selection.provider_id().map(str::to_string) else {
            return;
        };
        let live_base_url = self
            .models
            .base_url_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let live_api_key = self
            .models
            .api_key_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        self.models_flush_connection_edits(None, window, cx);
        let Some((protocol, anthropic_auth)) = self
            .models
            .config
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .map(|p| (p.protocol, p.anthropic_auth))
        else {
            return;
        };
        self.models.test_revision = self.models.test_revision.wrapping_add(1);
        let request_id = self.models.test_revision;
        self.models.connection_test = Some(ProviderConnectionTestState {
            provider_id: provider_id.clone(),
            request_id,
            status: ConnectionTestStatus::Testing,
        });
        cx.notify();

        let model_manager = self.state.get_model_manager();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = model_manager
                .test_provider_connection(protocol, &live_base_url, &live_api_key, anthropic_auth)
                .await;
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                let is_current = this.models.connection_test.as_ref().is_some_and(|state| {
                    state.provider_id == provider_id && state.request_id == request_id
                }) && this.models.selection.provider_id()
                    == Some(provider_id.as_str());
                if !is_current {
                    return;
                }
                let status = match result {
                    Ok(Ok(info)) => ConnectionTestStatus::Success(info),
                    Ok(Err(error)) => ConnectionTestStatus::Failed(error),
                    Err(_) => ConnectionTestStatus::Failed(this.tr("error.internalError")),
                };
                if matches!(status, ConnectionTestStatus::Failed(_)) {
                    this.models.connection_expanded = true;
                }
                if let Some(state) = &mut this.models.connection_test {
                    state.status = status;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 读取指定提供商的实时连接凭据 `(protocol, base_url, api_key, anthropic_auth)`。
    pub(in crate::settings) fn models_live_provider_credentials(
        &mut self,
        provider_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(ProviderProtocol, String, String, AnthropicAuthMode)> {
        if self.models.selection.provider_id() == Some(provider_id) {
            let live_base_url = self
                .models
                .base_url_input
                .read(cx)
                .value()
                .trim()
                .to_string();
            let live_api_key = self
                .models
                .api_key_input
                .read(cx)
                .value()
                .trim()
                .to_string();
            self.models_flush_connection_edits(None, window, cx);
            let provider = self
                .models
                .config
                .providers
                .iter()
                .find(|p| p.id == provider_id)?;
            Some((
                provider.protocol,
                live_base_url,
                live_api_key,
                provider.anthropic_auth,
            ))
        } else {
            self.models
                .config
                .providers
                .iter()
                .find(|p| p.id == provider_id)
                .map(|p| {
                    (
                        p.protocol,
                        p.base_url.clone(),
                        p.api_key.clone(),
                        p.anthropic_auth,
                    )
                })
        }
    }

    /// 添加新提供商并自动选中、更新连接区展开态、同步输入框与立即持久化。
    ///
    /// 返回：新生成的稳定提供商 `id`。
    pub(in crate::settings) fn models_add_provider(
        &mut self,
        submission: AddProviderSubmission,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let _ = self.models_absorb_pending_connection_edits(cx);
        let new_id = apply_add_provider(&mut self.models.config, submission);
        self.models.clear_provider_filter(window, cx);
        self.models.selection = ModelsSelection::Provider(new_id.clone());
        self.models.connection_test = None;
        self.models.clear_model_filters(window, cx);
        self.models.connection_expanded = self
            .models
            .config
            .providers
            .iter()
            .find(|p| p.id == new_id)
            .is_some_and(|p| should_expand_connection_by_default(p, None));
        self.models_sync_connection_inputs(window, cx);
        self.models_persist_now(None, window, cx);
        new_id
    }

    /// 重命名指定提供商（保持 `id` 不变）并立即持久化。
    pub(in crate::settings) fn models_rename_provider(
        &mut self,
        provider_id: &str,
        new_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models_mutate_and_persist(window, cx, |cfg| {
            apply_rename_provider(cfg, provider_id, new_name)
        });
    }

    /// 删除指定提供商并刷新导航选中项与持久化。
    pub(in crate::settings) fn models_delete_provider(
        &mut self,
        provider_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let absorbed = if self.models.connection_dirty_provider.as_deref() == Some(provider_id) {
            self.models.cancel_debounce();
            self.models.connection_dirty_provider = None;
            false
        } else {
            self.models_absorb_pending_connection_edits(cx)
        };
        let before_len = self.models.config.providers.len();
        let prev_selection = self.models.selection.clone();
        apply_delete_provider(&mut self.models.config, provider_id);
        let deleted = self.models.config.providers.len() != before_len;
        if deleted {
            if self
                .models
                .connection_test
                .as_ref()
                .is_some_and(|test| test.provider_id == provider_id)
            {
                self.models.connection_test = None;
            }
            self.models.selection =
                resolve_models_selection(&self.models.config, &self.models.selection);
            if prev_selection != self.models.selection {
                self.models.clear_model_filters(window, cx);
                self.models.connection_expanded = self
                    .models
                    .selection
                    .provider_id()
                    .and_then(|id| self.models.config.providers.iter().find(|p| p.id == id))
                    .is_some_and(|p| should_expand_connection_by_default(p, None));
            }
            self.models.clear_provider_filter_if_hidden(window, cx);
            self.models_sync_connection_inputs(window, cx);
        }
        if absorbed || deleted {
            self.models_persist_now(None, window, cx);
        }
    }

    /// 切换指定提供商的启用/停用状态并立即持久化。
    pub(in crate::settings) fn models_toggle_provider(
        &mut self,
        provider_id: &str,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models_mutate_and_persist(window, cx, |cfg| {
            apply_toggle_provider(cfg, provider_id, enabled)
        });
    }

    /// 将指定提供商的服务地址重置为预设默认地址，保留同提供商未保存的 `api_key` 编辑。
    pub(in crate::settings) fn models_reset_provider_url(
        &mut self,
        provider_id: &str,
        default_url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models.cancel_debounce();
        let live_base_url = self.models.base_url_input.read(cx).value().to_string();
        let live_api_key = self.models.api_key_input.read(cx).value().to_string();
        let (should_persist, should_sync_inputs) = apply_reset_provider_url_with_pending_edits(
            &mut self.models.config,
            &mut self.models.connection_dirty_provider,
            self.models.selection.provider_id(),
            provider_id,
            default_url,
            &live_base_url,
            &live_api_key,
        );
        if should_sync_inputs {
            if self
                .models
                .connection_test
                .as_ref()
                .is_some_and(|test| test.provider_id == provider_id)
            {
                self.models.connection_test = None;
            }
            self.models_sync_connection_inputs(window, cx);
        }
        if should_persist {
            self.models_persist_now(None, window, cx);
        } else if should_sync_inputs {
            cx.notify();
        }
    }

    /// 向指定提供商合并新增模型条目及 Ollama 探测元数据并立即持久化。
    pub(in crate::settings) fn models_upsert_models(
        &mut self,
        provider_id: &str,
        added: Vec<ModelEntryConfig>,
        ollama_meta_updates: Vec<DiscoveredModel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models_mutate_and_persist(window, cx, |cfg| {
            apply_upsert_models(cfg, provider_id, added, ollama_meta_updates)
        });
    }

    /// 更新指定提供商下的单个模型条目参数或角色并立即持久化。
    pub(in crate::settings) fn models_update_model(
        &mut self,
        provider_id: &str,
        original_name: &str,
        updated: ModelEntryConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models_mutate_and_persist(window, cx, |cfg| {
            apply_update_model(cfg, provider_id, original_name, updated)
        });
    }

    /// 移除指定提供商下的单个模型后立即持久化。
    pub(in crate::settings) fn models_delete_model(
        &mut self,
        provider_id: &str,
        model_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models_mutate_and_persist(window, cx, |cfg| {
            apply_delete_model(cfg, provider_id, model_name)
        });
    }

    /// 切换指定提供商下单个模型的启用状态并立即持久化。
    pub(in crate::settings) fn models_toggle_model(
        &mut self,
        provider_id: &str,
        model_name: &str,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models_mutate_and_persist(window, cx, |cfg| {
            apply_toggle_model(cfg, provider_id, model_name, enabled)
        });
    }

    /// 切换单提供商详情页模型列表角色筛选页签。
    pub(in crate::settings) fn models_set_kind_filter(
        &mut self,
        filter: ModelKindFilter,
        cx: &mut Context<Self>,
    ) {
        if self.models.model_kind_filter != filter {
            self.models.model_kind_filter = filter;
            cx.notify();
        }
    }

    /// 切换「全部模型」总览页角色筛选页签。
    pub(in crate::settings) fn models_set_all_kind_filter(
        &mut self,
        filter: ModelKindFilter,
        cx: &mut Context<Self>,
    ) {
        if self.models.all_models_kind_filter != filter {
            self.models.all_models_kind_filter = filter;
            cx.notify();
        }
    }
}

/// 从 `ConfigManager` 解析强类型 `ModelConfigSettings`，缺失或格式错误时记告警并回退默认值。
fn load_model_config_settings(config: &ConfigManager) -> ModelConfigSettings {
    config
        .get_settings(MODEL_CONFIG_ID)
        .and_then(
            |value| match serde_json::from_value::<ModelConfigSettings>(value) {
                Ok(parsed) => Some(parsed),
                Err(error) => {
                    tracing::warn!(error = %error, "反序列化 model-config 失败，回退默认配置");
                    None
                }
            },
        )
        .unwrap_or_default()
}

/// 查找提供商关联的内置厂商预设（严格读取显式 `preset_id`，不做启发式反推）。
pub(super) fn find_vendor_for_provider(provider: &ProviderConfig) -> Option<&'static VendorPreset> {
    let vendor_id = provider.preset_id.trim();
    if vendor_id.is_empty() {
        return None;
    }
    find_vendor(vendor_id)
}

/// 查找提供商关联的内置套餐预设（依据 `preset_id` + `plan_id`）。
pub(super) fn find_plan_for_provider(provider: &ProviderConfig) -> Option<&'static PlanPreset> {
    let vendor_id = provider.preset_id.trim();
    let plan_id = provider.plan_id.trim();
    if vendor_id.is_empty() || plan_id.is_empty() {
        return None;
    }
    find_plan(vendor_id, plan_id)
}

/// 查找提供商在当前协议下对应的内置预设端点（用于恢复预设地址与占位提示）。
pub(super) fn find_preset_endpoint_for_provider(
    provider: &ProviderConfig,
) -> Option<&'static ProtocolEndpoint> {
    let vendor_id = provider.preset_id.trim();
    let plan_id = provider.plan_id.trim();
    if vendor_id.is_empty() || plan_id.is_empty() {
        return None;
    }
    find_endpoint(vendor_id, plan_id, provider.protocol)
}

/// 判断提供商通常是否需要填写 API Key（Ollama 与本地免密预设如 LM Studio 为 `false`）。
pub(super) fn provider_requires_api_key(provider: &ProviderConfig) -> bool {
    if provider.protocol == ProviderProtocol::Ollama {
        return false;
    }
    if let Some(vendor) = find_vendor_for_provider(provider) {
        return vendor.requires_api_key;
    }
    true
}

/// 判断选中提供商详情页时，连接配置卡片是否应默认展开。
///
/// 规则：
/// - 若该提供商最近一次连接测试为 `Failed` → 展开（方便用户修正地址或密钥）；
/// - 若服务地址为空，或需要 API Key 且尚未填写 → 展开（引导完成首次接入）；
/// - 免 Key（如 Ollama / LM Studio）、已配置 Key，或连接测试为 `Success`（含 `ListingUnsupported`）→ 收起。
pub(super) fn should_expand_connection_by_default(
    provider: &ProviderConfig,
    test: Option<&ProviderConnectionTestState>,
) -> bool {
    if let Some(state) = test.filter(|t| t.provider_id == provider.id) {
        if matches!(state.status, ConnectionTestStatus::Failed(_)) {
            return true;
        }
    }
    if provider.base_url.trim().is_empty() {
        return true;
    }
    provider_requires_api_key(provider) && provider.api_key.trim().is_empty()
}

/// 推导连接区 `base_url` 与 `api_key` 输入框的动态占位提示文本。
fn connection_input_placeholders(
    state: &AppState,
    provider: Option<&ProviderConfig>,
) -> (String, String) {
    let base_placeholder = match provider {
        Some(provider) => match find_preset_endpoint_for_provider(provider) {
            Some(ep) => ep.base_url.to_string(),
            None => match provider.protocol {
                ProviderProtocol::Ollama => {
                    tr(state, "settings.models.connection.ollamaUrlPlaceholder")
                }
                ProviderProtocol::Anthropic => "https://api.anthropic.com".to_string(),
                ProviderProtocol::OpenAiCompatible => {
                    tr(state, "settings.models.connection.baseUrlPlaceholder")
                }
            },
        },
        None => tr(state, "settings.models.connection.baseUrlPlaceholder"),
    };
    let api_placeholder = provider
        .and_then(find_plan_for_provider)
        .map(|plan| plan.key_hint)
        .filter(|hint| !hint.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| tr(state, "settings.models.connection.apiKeyPlaceholder"));
    (base_placeholder, api_placeholder)
}

/// 同步连接输入框到当前选中的提供商（仅在文本确实不同时调用 `set_value` 以免打断选区）。
fn sync_connection_inputs_to_selection(
    state: &AppState,
    config: &ModelConfigSettings,
    selected_provider_id: Option<&str>,
    base_url_input: &Entity<InputState>,
    api_key_input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut Context<SettingsShell>,
) {
    let provider = selected_provider_id.and_then(|id| config.providers.iter().find(|p| p.id == id));
    let target_base = provider.map(|p| p.base_url.as_str()).unwrap_or("");
    let target_key = provider.map(|p| p.api_key.as_str()).unwrap_or("");
    let (base_placeholder, api_placeholder) = connection_input_placeholders(state, provider);

    if base_url_input.read(cx).value().as_ref() != target_base {
        let next = target_base.to_string();
        base_url_input.update(cx, |state, cx| state.set_value(next, window, cx));
    }
    base_url_input.update(cx, |state, cx| {
        state.set_placeholder(base_placeholder, window, cx)
    });
    if api_key_input.read(cx).value().as_ref() != target_key {
        let next = target_key.to_string();
        api_key_input.update(cx, |state, cx| state.set_value(next, window, cx));
    }
    api_key_input.update(cx, |state, cx| {
        state.set_placeholder(api_placeholder, window, cx)
    });
}

/// 向 `ModelConfigSettings` 添加新提供商并生成全局唯一的合法 ASCII `id`。
pub(super) fn apply_add_provider(
    settings: &mut ModelConfigSettings,
    submission: AddProviderSubmission,
) -> String {
    let existing_ids: Vec<&str> = settings.providers.iter().map(|p| p.id.as_str()).collect();
    let trimmed_name = submission.name.trim();
    let preset_id = submission
        .preset_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let plan_id = submission
        .plan_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let base_stem = match (preset_id.as_deref(), plan_id.as_deref()) {
        (Some(vendor), Some(plan)) => default_provider_id_base(vendor, plan),
        (Some(vendor), None) => vendor.to_string(),
        _ => trimmed_name.to_string(),
    };
    let id = generate_provider_id(&base_stem, &existing_ids);
    let resolved_name = if trimmed_name.is_empty() {
        id.clone()
    } else {
        trimmed_name.to_string()
    };
    let resolved_url = submission.base_url.trim().trim_end_matches('/').to_string();
    let resolved_key = match submission.protocol {
        ProviderProtocol::Ollama => String::new(),
        ProviderProtocol::OpenAiCompatible | ProviderProtocol::Anthropic => {
            submission.api_key.trim().to_string()
        }
    };
    settings.providers.push(ProviderConfig {
        id: id.clone(),
        name: resolved_name,
        protocol: submission.protocol,
        base_url: resolved_url,
        api_key: resolved_key,
        preset_id: preset_id.unwrap_or_default(),
        plan_id: plan_id.unwrap_or_default(),
        anthropic_auth: submission.anthropic_auth,
        enabled: true,
        models: Vec::new(),
    });
    id
}

/// 重命名指定提供商的展示名 `name`，同时严格保持稳定实例 `id` 不变。
pub(super) fn apply_rename_provider(
    settings: &mut ModelConfigSettings,
    provider_id: &str,
    new_name: &str,
) -> bool {
    let trimmed = new_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some(provider) = settings.providers.iter_mut().find(|p| p.id == provider_id) else {
        return false;
    };
    if provider.name == trimmed {
        return false;
    }
    provider.name = trimmed.to_string();
    true
}

/// 删除指定提供商。
pub(super) fn apply_delete_provider(settings: &mut ModelConfigSettings, provider_id: &str) -> bool {
    let before = settings.providers.len();
    settings.providers.retain(|p| p.id != provider_id);
    settings.providers.len() != before
}

/// 切换指定提供商的启用状态。
pub(super) fn apply_toggle_provider(
    settings: &mut ModelConfigSettings,
    provider_id: &str,
    enabled: bool,
) -> bool {
    let Some(provider) = settings.providers.iter_mut().find(|p| p.id == provider_id) else {
        return false;
    };
    if provider.enabled == enabled {
        return false;
    }
    provider.enabled = enabled;
    true
}

/// 将指定提供商的服务地址重置为预设默认地址。
pub(super) fn apply_reset_provider_url(
    settings: &mut ModelConfigSettings,
    provider_id: &str,
    default_url: &str,
) -> bool {
    let Some(provider) = settings.providers.iter_mut().find(|p| p.id == provider_id) else {
        return false;
    };
    if provider.base_url == default_url {
        return false;
    }
    provider.base_url = default_url.to_string();
    true
}

/// 将远端新勾选的模型追加到指定提供商，并同步更新已有 Ollama 模型的元数据。
pub(super) fn apply_upsert_models(
    settings: &mut ModelConfigSettings,
    provider_id: &str,
    added: Vec<ModelEntryConfig>,
    ollama_meta_updates: Vec<DiscoveredModel>,
) -> bool {
    let Some(provider) = settings.providers.iter_mut().find(|p| p.id == provider_id) else {
        return false;
    };
    let mut changed = false;
    for entry in added {
        if entry.name().trim().is_empty() {
            continue;
        }
        if provider
            .models
            .iter()
            .any(|existing| existing.name() == entry.name())
        {
            continue;
        }
        provider.models.push(entry);
        changed = true;
    }
    if provider.protocol == ProviderProtocol::Ollama {
        for meta in ollama_meta_updates {
            let Some(existing) = provider.models.iter_mut().find(|m| m.name() == meta.name) else {
                continue;
            };
            match existing {
                ModelEntryConfig::Chat { config, .. } => {
                    if let Some(ctx) = meta.context_length.filter(|&v| v > 0) {
                        if config.context_length != ctx {
                            config.context_length = ctx;
                            changed = true;
                        }
                    }
                }
                ModelEntryConfig::Embedding { config, .. } => {
                    if let Some(ctx) = meta.context_length.filter(|&v| v > 0) {
                        if config.context_length != ctx {
                            config.context_length = ctx;
                            changed = true;
                        }
                    }
                    if let Some(dim) = meta.dimensions.filter(|&v| v > 0) {
                        if config.dimensions != Some(dim) {
                            config.dimensions = Some(dim);
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    changed
}

/// 用模型配置 Sheet 提交的 `updated` 替换指定提供商下原始名称为 `original_name` 的模型条目。
pub(super) fn apply_update_model(
    settings: &mut ModelConfigSettings,
    provider_id: &str,
    original_name: &str,
    updated: ModelEntryConfig,
) -> bool {
    let Some(provider) = settings.providers.iter_mut().find(|p| p.id == provider_id) else {
        return false;
    };
    let Some(entry) = provider
        .models
        .iter_mut()
        .find(|m| m.name() == original_name)
    else {
        return false;
    };
    if *entry == updated {
        return false;
    }
    *entry = updated;
    true
}

/// 切换指定提供商下单个模型的启用状态。
pub(super) fn apply_toggle_model(
    settings: &mut ModelConfigSettings,
    provider_id: &str,
    model_name: &str,
    enabled: bool,
) -> bool {
    let Some(provider) = settings.providers.iter_mut().find(|p| p.id == provider_id) else {
        return false;
    };
    let Some(entry) = provider.models.iter_mut().find(|m| m.name() == model_name) else {
        return false;
    };
    let flag = match entry {
        ModelEntryConfig::Chat { enabled, .. } | ModelEntryConfig::Embedding { enabled, .. } => {
            enabled
        }
    };
    if *flag == enabled {
        return false;
    }
    *flag = enabled;
    true
}

/// 从指定提供商删除模型。
pub(super) fn apply_delete_model(
    settings: &mut ModelConfigSettings,
    provider_id: &str,
    model_name: &str,
) -> bool {
    let Some(provider) = settings.providers.iter_mut().find(|p| p.id == provider_id) else {
        return false;
    };
    let before = provider.models.len();
    provider.models.retain(|m| m.name() != model_name);
    provider.models.len() != before
}

/// 根据当前提供商列表收敛有效导航选中项：保留 `AllModels` 或有效提供商，原选中提供商被删时回退首项或 `AllModels`。
pub(super) fn resolve_models_selection(
    settings: &ModelConfigSettings,
    current: &ModelsSelection,
) -> ModelsSelection {
    match current {
        ModelsSelection::AllModels => ModelsSelection::AllModels,
        ModelsSelection::Provider(id) => {
            if settings.providers.iter().any(|p| p.id == *id) {
                ModelsSelection::Provider(id.clone())
            } else if let Some(first) = settings.providers.first() {
                ModelsSelection::Provider(first.id.clone())
            } else {
                ModelsSelection::AllModels
            }
        }
    }
}

/// 将实时连接输入框中的 `base_url` / `api_key` 文本合并写回脏标记指向的提供商配置。
pub(super) fn merge_live_connection_inputs_into_provider(
    settings: &mut ModelConfigSettings,
    dirty_provider: &mut Option<String>,
    selected_provider_id: Option<&str>,
    live_base_url: &str,
    live_api_key: &str,
) -> bool {
    let Some(target_id) = dirty_provider.take() else {
        return false;
    };
    if selected_provider_id != Some(target_id.as_str()) {
        return false;
    }
    let Some(provider) = settings.providers.iter_mut().find(|p| p.id == target_id) else {
        return false;
    };
    let next_base_url = live_base_url.trim().trim_end_matches('/').to_string();
    let next_api_key = match provider.protocol {
        ProviderProtocol::OpenAiCompatible | ProviderProtocol::Anthropic => {
            live_api_key.trim().to_string()
        }
        ProviderProtocol::Ollama => provider.api_key.clone(),
    };
    if provider.base_url == next_base_url && provider.api_key == next_api_key {
        return false;
    }
    provider.base_url = next_base_url;
    provider.api_key = next_api_key;
    true
}

/// 在切换提供商前将待落盘连接编辑冲刷回旧提供商，然后再把选中项切到目标提供商。
pub(super) fn switch_provider_and_flush_connection(
    settings: &mut ModelConfigSettings,
    selected_provider_id: &mut Option<String>,
    dirty_provider: &mut Option<String>,
    target_provider_id: &str,
    live_base_url: &str,
    live_api_key: &str,
) -> (bool, bool) {
    if selected_provider_id.as_deref() == Some(target_provider_id) {
        return (false, false);
    }
    if !settings
        .providers
        .iter()
        .any(|p| p.id == target_provider_id)
    {
        return (false, false);
    }
    let flushed = merge_live_connection_inputs_into_provider(
        settings,
        dirty_provider,
        selected_provider_id.as_deref(),
        live_base_url,
        live_api_key,
    );
    *selected_provider_id = Some(target_provider_id.to_string());
    (flushed, true)
}

/// 判断外部 `ConfigChanged` 同步期间是否应跳过覆写 `base_url_input` / `api_key_input`。
pub(super) fn should_skip_external_connection_input_sync(
    dirty_provider: Option<&str>,
    selected_provider_id: Option<&str>,
) -> bool {
    matches!(
        (dirty_provider, selected_provider_id),
        (Some(dirty), Some(selected)) if dirty == selected
    )
}

/// 判断收到外部 `ConfigChanged` 时是否应推迟到串行持久化队列清空后再刷新。
pub(super) fn should_defer_external_config_sync(persist_queue_busy: bool) -> bool {
    persist_queue_busy
}

/// 在执行离散模型配置变更前合并待落盘连接编辑，并在任一方实际变更时请求持久化。
pub(super) fn apply_discrete_action_with_pending_connection(
    settings: &mut ModelConfigSettings,
    dirty_provider: &mut Option<String>,
    selected_provider_id: Option<&str>,
    live_base_url: &str,
    live_api_key: &str,
    mutate: impl FnOnce(&mut ModelConfigSettings) -> bool,
) -> bool {
    let absorbed = merge_live_connection_inputs_into_provider(
        settings,
        dirty_provider,
        selected_provider_id,
        live_base_url,
        live_api_key,
    );
    let mutated = mutate(settings);
    absorbed || mutated
}

/// 在重置指定提供商服务地址为预设默认地址前先吸收待落盘连接编辑（保护同提供商未保存的 `api_key`）。
pub(super) fn apply_reset_provider_url_with_pending_edits(
    settings: &mut ModelConfigSettings,
    dirty_provider: &mut Option<String>,
    selected_provider_id: Option<&str>,
    target_provider_id: &str,
    default_url: &str,
    live_base_url: &str,
    live_api_key: &str,
) -> (bool, bool) {
    let absorbed = merge_live_connection_inputs_into_provider(
        settings,
        dirty_provider,
        selected_provider_id,
        live_base_url,
        live_api_key,
    );
    let url_changed = apply_reset_provider_url(settings, target_provider_id, default_url);
    let should_sync_inputs = selected_provider_id == Some(target_provider_id);
    (absorbed || url_changed, should_sync_inputs)
}

/// 推进连接编辑防抖调度修订号。
pub(super) fn schedule_debounce_revisions(
    save_revision: &mut u64,
    debounce_revision: &mut u64,
    save_state: &mut SaveIndicator,
) -> u64 {
    *save_revision = save_revision.wrapping_add(1);
    *debounce_revision = debounce_revision.wrapping_add(1);
    if *save_state == SaveIndicator::Saved {
        *save_state = SaveIndicator::Idle;
    }
    *debounce_revision
}

/// 递增连接编辑防抖修订号以作废已排队但尚未执行的旧防抖回调。
pub(super) fn cancel_debounce_revision(debounce_revision: &mut u64) {
    *debounce_revision = debounce_revision.wrapping_add(1);
}

/// 收敛在途写盘失败触发的 `FailedRollback` 状态。
pub(super) fn apply_failed_rollback_state(
    save_state: &mut SaveIndicator,
    deferred_external_sync: &mut bool,
) {
    *deferred_external_sync = false;
    *save_state = SaveIndicator::Idle;
}

/// 收敛入队前序列化失败时的状态指示器与延迟回滚策略。
pub(super) fn apply_pre_enqueue_serialization_error(
    in_flight: bool,
    queue_busy: bool,
    save_state: &mut SaveIndicator,
    deferred_external_sync: &mut bool,
) -> bool {
    *save_state = if in_flight {
        SaveIndicator::Saving
    } else {
        SaveIndicator::Idle
    };
    if queue_busy {
        *deferred_external_sync = true;
        false
    } else {
        true
    }
}

/// 计算串行持久化队列排空成功（`IdleSaved`）后的保存提示、延迟外部同步与关窗决策。
pub(super) fn resolve_idle_saved_transition(
    save_revision: u64,
    completed_revision: u64,
    save_state: &mut SaveIndicator,
    deferred_external_sync: &mut bool,
    page_is_models: bool,
    no_pending_connection_edits: bool,
    flush_target: Option<FlushTarget>,
) -> (bool, bool, PostFlushAction) {
    let matches_latest_revision = save_revision == completed_revision;
    if matches_latest_revision {
        *save_state = SaveIndicator::Saved;
    } else if *save_state == SaveIndicator::Saving {
        *save_state = SaveIndicator::Idle;
    }
    let post_action = resolve_post_flush_action(
        true,
        page_is_models,
        flush_target.is_some() && matches_latest_revision,
        no_pending_connection_edits,
        false,
        flush_target,
    );
    let should_apply_deferred = std::mem::take(deferred_external_sync);
    (matches_latest_revision, should_apply_deferred, post_action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_core::core::model::{
        ChatModelConfig, ConnectionTestOutcome, DiscoveredModel, DiscoveredModelKind,
        EmbeddingModelConfig, ModelConfigSettings, ModelEntryConfig, ProviderConfig,
        ProviderProtocol,
    };
    use hare_plugin_api::services::model::ChatCapability;

    fn sample_provider(id: &str, name: &str, protocol: ProviderProtocol) -> ProviderConfig {
        ProviderConfig {
            id: id.to_string(),
            name: name.to_string(),
            protocol,
            base_url: match protocol {
                ProviderProtocol::OpenAiCompatible => "https://api.example.com/v1".to_string(),
                ProviderProtocol::Anthropic => "https://api.anthropic.com".to_string(),
                ProviderProtocol::Ollama => "http://localhost:11434".to_string(),
            },
            api_key: match protocol {
                ProviderProtocol::Ollama => String::new(),
                _ => "sk-test".to_string(),
            },
            preset_id: String::new(),
            plan_id: String::new(),
            anthropic_auth: AnthropicAuthMode::XApiKey,
            enabled: true,
            models: vec![
                ModelEntryConfig::Chat {
                    name: "chat-a".to_string(),
                    display_name: "Chat A".to_string(),
                    enabled: true,
                    config: ChatModelConfig::default(),
                },
                ModelEntryConfig::Embedding {
                    name: "embed-a".to_string(),
                    display_name: String::new(),
                    enabled: true,
                    config: EmbeddingModelConfig::default(),
                },
            ],
        }
    }

    #[test]
    fn add_provider_generates_plan_aware_unique_ids_and_preserves_metadata() {
        let mut settings = ModelConfigSettings::default();

        let id1 = apply_add_provider(
            &mut settings,
            AddProviderSubmission {
                preset_id: Some("opencode".into()),
                plan_id: Some("go".into()),
                name: "OpenCode · Go".into(),
                protocol: ProviderProtocol::Anthropic,
                base_url: "https://opencode.ai/inference/go/anthropic/".into(),
                api_key: "oc_sk_123".into(),
                anthropic_auth: AnthropicAuthMode::Bearer,
            },
        );
        assert_eq!(id1, "opencode-go");
        assert_eq!(
            settings.providers[0].base_url,
            "https://opencode.ai/inference/go/anthropic"
        );
        assert_eq!(settings.providers[0].api_key, "oc_sk_123");
        assert_eq!(
            settings.providers[0].anthropic_auth,
            AnthropicAuthMode::Bearer
        );

        let id2 = apply_add_provider(
            &mut settings,
            AddProviderSubmission {
                preset_id: Some("opencode".into()),
                plan_id: Some("go".into()),
                name: "OpenCode · Go 2".into(),
                protocol: ProviderProtocol::OpenAiCompatible,
                base_url: "https://opencode.ai/inference/go/openai/v1".into(),
                api_key: String::new(),
                anthropic_auth: AnthropicAuthMode::XApiKey,
            },
        );
        assert_eq!(id2, "opencode-go-2");
    }

    #[test]
    fn connection_strip_stays_collapsed_on_listing_unsupported_and_expands_on_failure() {
        let mut cloud =
            sample_provider("opencode-go", "OpenCode · Go", ProviderProtocol::Anthropic);
        cloud.preset_id = "opencode".into();
        cloud.plan_id = "go".into();

        // 已配 Key 且无失败测试 -> 默认收起
        assert!(!should_expand_connection_by_default(&cloud, None));

        // ListingUnsupported 视为非失败态 -> 保持收起
        let listing_unsupported = ProviderConnectionTestState {
            provider_id: "opencode-go".into(),
            request_id: 1,
            status: ConnectionTestStatus::Success(ConnectionTestResult {
                latency_ms: 88,
                outcome: ConnectionTestOutcome::ListingUnsupported,
            }),
        };
        assert!(!should_expand_connection_by_default(
            &cloud,
            Some(&listing_unsupported)
        ));

        // 测试失败 -> 自动展开
        let failed = ProviderConnectionTestState {
            provider_id: "opencode-go".into(),
            request_id: 2,
            status: ConnectionTestStatus::Failed("HTTP 401".into()),
        };
        assert!(should_expand_connection_by_default(&cloud, Some(&failed)));

        // 云端缺 Key -> 默认展开
        cloud.api_key.clear();
        assert!(should_expand_connection_by_default(&cloud, None));

        // 免 Key 本地提供商（Ollama / LM Studio）无 Key 也默认收起
        let ollama = sample_provider("ollama", "Ollama", ProviderProtocol::Ollama);
        assert!(!should_expand_connection_by_default(&ollama, None));
    }

    #[test]
    fn upsert_models_preserves_existing_tuning_and_updates_ollama_metadata() {
        let mut settings = ModelConfigSettings {
            providers: vec![ProviderConfig {
                id: "ollama".into(),
                name: "Ollama".into(),
                protocol: ProviderProtocol::Ollama,
                base_url: "http://localhost:11434".into(),
                api_key: String::new(),
                preset_id: "ollama".into(),
                plan_id: "local".into(),
                anthropic_auth: AnthropicAuthMode::XApiKey,
                enabled: true,
                models: vec![ModelEntryConfig::Chat {
                    name: "qwen3:8b".into(),
                    display_name: "本地通义".into(),
                    enabled: false,
                    config: ChatModelConfig {
                        temperature: Some(0.3),
                        capabilities: vec![ChatCapability::Tools],
                        context_length: 0,
                        ..ChatModelConfig::default()
                    },
                }],
            }],
        };

        let changed = apply_upsert_models(
            &mut settings,
            "ollama",
            vec![
                ModelEntryConfig::Chat {
                    name: "qwen3:8b".into(),
                    display_name: String::new(),
                    enabled: true,
                    config: ChatModelConfig::default(),
                },
                ModelEntryConfig::Embedding {
                    name: "nomic-embed-text".into(),
                    display_name: String::new(),
                    enabled: true,
                    config: EmbeddingModelConfig {
                        dimensions: Some(768),
                        ..EmbeddingModelConfig::default()
                    },
                },
            ],
            vec![DiscoveredModel {
                name: "qwen3:8b".into(),
                suggested_kind: DiscoveredModelKind::Chat,
                context_length: Some(32768),
                dimensions: None,
                chat_capabilities: vec![],
            }],
        );

        assert!(changed);
        assert_eq!(settings.providers[0].models.len(), 2);
        match &settings.providers[0].models[0] {
            ModelEntryConfig::Chat {
                display_name,
                enabled,
                config,
                ..
            } => {
                assert_eq!(display_name, "本地通义");
                assert!(!enabled);
                assert_eq!(config.temperature, Some(0.3));
                assert_eq!(config.context_length, 32768);
            }
            _ => panic!("expected chat entry"),
        }
    }

    #[test]
    fn switching_provider_flushes_dirty_connection_edits_without_cross_polluting() {
        let mut settings = ModelConfigSettings {
            providers: vec![
                sample_provider("a", "A", ProviderProtocol::OpenAiCompatible),
                sample_provider("b", "B", ProviderProtocol::Anthropic),
            ],
        };
        let mut selected = Some("a".to_string());
        let mut dirty = Some("a".to_string());

        let (flushed, switched) = switch_provider_and_flush_connection(
            &mut settings,
            &mut selected,
            &mut dirty,
            "b",
            "https://custom-a.example.com/v1/",
            "sk-new-a",
        );

        assert!(flushed);
        assert!(switched);
        assert_eq!(selected.as_deref(), Some("b"));
        assert!(dirty.is_none());
        assert_eq!(
            settings.providers[0].base_url,
            "https://custom-a.example.com/v1"
        );
        assert_eq!(settings.providers[0].api_key, "sk-new-a");
        assert_eq!(settings.providers[1].base_url, "https://api.anthropic.com");
        assert_eq!(settings.providers[1].api_key, "sk-test");
    }

    #[test]
    fn persist_queue_coalesces_pending_snapshots_and_converges_cleanly() {
        let mut queue = ModelsPersistQueue::default();
        let snap1 = ModelConfigSettings::default();
        let snap2 = ModelConfigSettings {
            providers: vec![sample_provider(
                "a",
                "A",
                ProviderProtocol::OpenAiCompatible,
            )],
        };
        let snap3 = ModelConfigSettings {
            providers: vec![sample_provider("b", "B", ProviderProtocol::Anthropic)],
        };

        let first = queue.enqueue(snap1, 1, None);
        assert!(first.is_some());
        assert!(queue.enqueue(snap2, 2, None).is_none());
        assert!(queue
            .enqueue(snap3, 3, Some(FlushTarget::CloseWindow))
            .is_none());

        match queue.on_finish(Ok(())) {
            PersistFinishAction::DispatchNext { next, prior_error } => {
                assert!(prior_error.is_none());
                assert_eq!(next.revision, 3);
                assert_eq!(next.snapshot.providers[0].id, "b");
                assert_eq!(next.flush_target, Some(FlushTarget::CloseWindow));
            }
            other => panic!("expected DispatchNext, got {other:?}"),
        }

        match queue.on_finish(Ok(())) {
            PersistFinishAction::IdleSaved {
                completed_revision,
                flush_target,
            } => {
                assert_eq!(completed_revision, 3);
                assert_eq!(flush_target, Some(FlushTarget::CloseWindow));
            }
            other => panic!("expected IdleSaved, got {other:?}"),
        }
        assert!(!queue.is_busy());
    }
}
