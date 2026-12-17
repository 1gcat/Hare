//! 模型管理专属页状态机、纯变更函数、即时防抖持久化与连接测试。
//!
//! 负责维护 `model-config` 的本地编辑态快照、提供商/模型筛选状态、连接输入 500ms 防抖与
//! 切页/切换提供商/关窗前冲刷落盘，以及全局默认对话/向量模型选择器同步；
//! 持久化真相归 `ConfigManager`，网络探测委托 `ModelManager`。

mod dialogs;
mod render;

use std::sync::Arc;
use std::time::Duration;

use futures::channel::oneshot;
use gpui_kit::component::h_flex;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    div, App, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement as _,
    SharedString, Styled, Subscription, Task, Window,
};
use hare_core::core::config::ConfigManager;
use hare_core::core::host::Host as _;
use hare_core::core::model::{
    find_preset, generate_provider_id, ConnectionTestResult, DiscoveredModel, ModelConfigSettings,
    ModelEntryConfig, ProviderConfig, ProviderPreset, ProviderProtocol, MODEL_CONFIG_ID,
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

/// 全局默认模型槽位类型 —— 区分对话默认模型与向量默认模型。
///
/// 仅限 `settings::models` 内部用于全局默认槽位变更与可用性检查。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DefaultSlot {
    /// 全局默认对话（chat）模型槽位，对应 `ModelDefaultsSettings::chat_model`。
    Chat,
    /// 全局默认向量（embedding）模型槽位，对应 `ModelDefaultsSettings::embedding_model`。
    Embedding,
}

/// 模型列表的角色筛选页签状态。
///
/// 仅限 `settings::models` 内部用于过滤当前选中提供商下的模型条目。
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
    /// 探测成功，携带远端模型数量与往返毫秒耗时。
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

/// 删除提供商时受影响的全局默认模型槽位标记。
///
/// 仅限 `settings::models` 内部使用，供删除确认弹窗文案与删除结果复用。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct AffectedDefaultSlots {
    /// 是否影响了全局默认对话模型（`defaults.chat_model`）。
    pub(super) chat: bool,
    /// 是否影响了全局默认向量模型（`defaults.embedding_model`）。
    pub(super) embedding: bool,
}

/// 全局默认模型下拉选择器的选项条目。
///
/// 仅限 `settings::models` 内部使用，供 `SelectState<SearchableVec<ModelSelectItem>>`
/// 渲染展示名、可选原始模型标识及不可用状态标记。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelSelectItem {
    /// 持久化到 `ModelDefaultsSettings` 的全局模型 ID（`""` 表示未设置，否则为 `{provider_id}/{model_name}`）。
    pub(super) value: String,
    /// 面向用户展示的主标签文本（如 `"DeepSeek · deepseek-chat"` 或 `"未设置"`）。
    pub(super) label: String,
    /// 可选次要等宽标识（当自定义显示别名与原始模型 ID 不同时展示原始 `model_name`；`None` 表示不展示）。
    pub(super) detail: Option<String>,
    /// 该项是否为当前不可用（已停用/已删除）的保底回显条目。
    pub(super) unavailable: bool,
}

impl SelectItem for ModelSelectItem {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone().into()
    }

    fn render(&self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let label_color = if self.unavailable {
            cx.theme().warning
        } else {
            cx.theme().foreground
        };
        let Some(detail) = &self.detail else {
            return div()
                .truncate()
                .text_color(label_color)
                .child(self.label.clone())
                .into_any_element();
        };
        h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(label_color)
                    .child(self.label.clone()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(detail.clone()),
            )
            .into_any_element()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }

    fn matches(&self, query: &str) -> bool {
        let needle = query.to_lowercase();
        self.label.to_lowercase().contains(&needle) || self.value.to_lowercase().contains(&needle)
    }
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
///
/// 仅限 `settings::models` 内部使用，确保任意时刻至多一个写盘任务在途，
/// 并在队列清空时统一处理延迟外部同步、关窗收尾或失败回滚。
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
///
/// 持有 `model-config` 的本地缓存视图、主从选中提供商、筛选输入与下拉控件实体、
/// 连接字段防抖/冲刷状态、串行持久化队列以及单提供商连通性探测状态；持久化权威归 `ConfigManager`。
pub(super) struct ModelsPage {
    /// 应用内核状态引用（供读配置、异步持久化与模型连接测试调用）。
    state: Arc<AppState>,
    /// 当前页面持有的模型配置快照（草稿与即时落盘同步源）。
    pub(super) config: ModelConfigSettings,
    /// 右侧详情区当前选中的提供商 ID；无提供商时为 `None`。
    pub(super) selected_provider_id: Option<String>,
    /// 左侧提供商列表实时筛选关键词。
    pub(super) provider_filter: String,
    /// 右侧模型列表实时筛选关键词。
    pub(super) model_filter: String,
    /// 右侧模型列表角色筛选页签。
    pub(super) model_kind_filter: ModelKindFilter,
    /// 左侧提供商筛选输入框实体。
    pub(super) provider_filter_input: Entity<InputState>,
    /// 右侧模型搜索输入框实体。
    pub(super) model_filter_input: Entity<InputState>,
    /// 当前选中提供商的服务根地址输入框实体。
    pub(super) base_url_input: Entity<InputState>,
    /// 当前选中提供商的认证密钥输入框实体（默认掩码）。
    pub(super) api_key_input: Entity<InputState>,
    /// 顶部全局默认对话模型搜索下拉选择器实体。
    pub(super) default_chat_select: Entity<SelectState<SearchableVec<ModelSelectItem>>>,
    /// 顶部全局默认向量模型搜索下拉选择器实体。
    pub(super) default_embedding_select: Entity<SelectState<SearchableVec<ModelSelectItem>>>,
    /// 存在尚未冲刷落盘的连接文本编辑时记录其所属提供商 ID；干净态为 `None`。
    pub(super) connection_dirty_provider: Option<String>,
    /// 即时保存递增修订号（用于校验异步写盘与关窗冲刷结果一致性，防抖自身由 `debounce_revision` 隔离）。
    pub(super) save_revision: u64,
    /// 连接字段防抖定时器独立修订号，防止在途写盘回滚等状态迁移误取消活跃防抖。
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
    /// 输入框与选择器事件订阅句柄（随视图销毁释放）。
    subscriptions: Vec<Subscription>,
}

impl ModelsPage {
    /// 构造模型管理子视图状态，从 `ConfigManager` 加载初始配置并初始化输入与默认下拉实体。
    ///
    /// 参数：`state` - 应用内核状态；`window`/`cx` - GPUI 窗口与 `SettingsShell` 上下文。
    /// 返回：初始化完成的 `ModelsPage`。
    pub(super) fn new(
        state: Arc<AppState>,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> Self {
        let config = load_model_config_settings(&state.get_config_manager());
        let selected_provider_id = config.providers.first().map(|p| p.id.clone());
        let initial_provider = selected_provider_id
            .as_deref()
            .and_then(|id| config.providers.iter().find(|p| p.id == id));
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

        let unset_label = tr(&state, "settings.models.defaults.unset");
        let unavailable_suffix = tr(&state, "settings.models.defaults.unavailableSuffix");
        let chat_items = build_default_select_items(
            &config,
            DefaultSlot::Chat,
            &unset_label,
            &unavailable_suffix,
        );
        let embedding_items = build_default_select_items(
            &config,
            DefaultSlot::Embedding,
            &unset_label,
            &unavailable_suffix,
        );

        let default_chat_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(chat_items), None, window, cx).searchable(true)
        });
        let default_embedding_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(embedding_items), None, window, cx).searchable(true)
        });

        let chat_default = config.defaults.chat_model.clone();
        default_chat_select.update(cx, |select, cx| {
            select.set_selected_value(&chat_default, window, cx);
        });
        let embedding_default = config.defaults.embedding_model.clone();
        default_embedding_select.update(cx, |select, cx| {
            select.set_selected_value(&embedding_default, window, cx);
        });

        Self {
            state,
            config,
            selected_provider_id,
            provider_filter: String::new(),
            model_filter: String::new(),
            model_kind_filter: ModelKindFilter::default(),
            provider_filter_input,
            model_filter_input,
            base_url_input,
            api_key_input,
            default_chat_select,
            default_embedding_select,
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
    ///
    /// 若实际发生配置改动（或已有在途写盘需等待收敛），则入队串行写盘并在指定
    /// `FlushTarget::CloseWindow` 且状态未漂移时关闭设置窗。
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
            self.selected_provider_id.as_deref(),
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
            self.selected_provider_id.as_deref(),
            &self.base_url_input,
            &self.api_key_input,
            window,
            cx,
        );
    }

    /// 清空右侧模型列表的搜索关键词、角色筛选页签及对应输入框状态。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与上下文。
    pub(super) fn clear_model_filters(&mut self, window: &mut Window, cx: &mut App) {
        self.model_filter.clear();
        self.model_kind_filter = ModelKindFilter::All;
        if !self.model_filter_input.read(cx).value().is_empty() {
            self.model_filter_input
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
    }

    /// 清空左侧提供商列表的筛选关键词及输入框状态。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与上下文。
    pub(super) fn clear_provider_filter(&mut self, window: &mut Window, cx: &mut App) {
        self.provider_filter.clear();
        if !self.provider_filter_input.read(cx).value().is_empty() {
            self.provider_filter_input
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
    }

    /// 当提供商数量低于筛选阈值时清空侧栏筛选词与输入框状态，防止隐藏筛选条后仍过滤提供商。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与上下文。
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
        let prev_selected = self.selected_provider_id.clone();
        self.selected_provider_id =
            resolve_selected_provider_id(&self.config, self.selected_provider_id.as_deref());
        if prev_selected != self.selected_provider_id {
            self.clear_model_filters(window, cx);
        }
        self.models_sync_connection_inputs_target(window, cx);
        sync_default_selects_to_config(
            &self.state,
            &self.config,
            &self.default_chat_select,
            &self.default_embedding_select,
            window,
            cx,
        );
        cx.notify();
    }
}

impl SettingsShell {
    /// 初始化模型管理页全部输入框与全局默认下拉选择器的事件订阅（仅在 `SettingsShell::new` 调用一次）。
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
        let chat_default_sub = cx.subscribe_in(
            &self.models.default_chat_select,
            window,
            |this, _select, event, window, cx| {
                let SelectEvent::Confirm(selected) = event;
                let next = selected.clone().unwrap_or_default();
                this.models_set_default(DefaultSlot::Chat, next, window, cx);
            },
        );
        let embedding_default_sub = cx.subscribe_in(
            &self.models.default_embedding_select,
            window,
            |this, _select, event, window, cx| {
                let SelectEvent::Confirm(selected) = event;
                let next = selected.clone().unwrap_or_default();
                this.models_set_default(DefaultSlot::Embedding, next, window, cx);
            },
        );
        self.models.subscriptions.extend([
            provider_filter_sub,
            model_filter_sub,
            base_url_sub,
            api_key_sub,
            chat_default_sub,
            embedding_default_sub,
        ]);
    }

    /// 切入 `Category::Models` 时在空闲态刷新本地配置快照，避免覆盖未冲刷编辑或刚发出的在途保存。
    pub(super) fn models_sync_if_idle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.models.connection_dirty_provider.is_some()
            || self.models.persist_queue.is_busy()
            || self.models.save_state == SaveIndicator::Saving
        {
            return;
        }
        self.models_on_external_config_changed(window, cx);
    }

    /// 响应外部 `HostEvent::ConfigChanged { component_id: MODEL_CONFIG_ID }` 或事件积压重同步。
    ///
    /// 若本窗口正有串行持久化在途或排队，则仅记录 `deferred_external_sync` 待全部写盘收敛后再同步，
    /// 防止前一次写盘的广播事件把后续新创建/切换的提供商状态覆盖掉；
    /// 空闲同步期间当 `connection_dirty_provider` 与当前选中提供商一致时保留活跃输入不被覆写。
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

    /// 从 `ConfigManager` 读取最新 `model-config` 快照并同步选中提供商、连接输入与全局默认下拉项。
    fn apply_config_manager_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let latest = load_model_config_settings(&self.state.get_config_manager());
        let prev_selected = self.models.selected_provider_id.clone();
        let next_selected = resolve_selected_provider_id(&latest, prev_selected.as_deref());
        self.models.config = latest;
        self.models.clear_provider_filter_if_hidden(window, cx);
        self.models.selected_provider_id = next_selected;

        if prev_selected != self.models.selected_provider_id {
            self.models.cancel_debounce();
            self.models.connection_dirty_provider = None;
            self.models.connection_test = None;
            self.models.clear_model_filters(window, cx);
        }

        if !should_skip_external_connection_input_sync(
            self.models.connection_dirty_provider.as_deref(),
            self.models.selected_provider_id.as_deref(),
        ) {
            self.models_sync_connection_inputs(window, cx);
        }
        self.models_sync_selects(window, cx);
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

    /// 就地同步顶部两个全局默认模型下拉框的选项清单与当前选中项。
    fn models_sync_selects(&self, window: &mut Window, cx: &mut Context<Self>) {
        sync_default_selects_to_config(
            &self.state,
            &self.models.config,
            &self.models.default_chat_select,
            &self.models.default_embedding_select,
            window,
            cx,
        );
    }

    /// 就地同步 `base_url_input` 与 `api_key_input` 到当前选中提供商的连接配置。
    fn models_sync_connection_inputs(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.models.models_sync_connection_inputs_target(window, cx);
    }

    /// 读取带占位符插值的当前语言译文（供 `settings::models` 渲染层复用）。
    ///
    /// 参数：`key` - i18n key；`args` - 占位符名称与替换文本切片。
    /// 返回：完成单遍插值后的本地化文本。
    pub(super) fn tr_args(&self, key: &str, args: &[(&str, &str)]) -> String {
        let i18n = self.state.get_i18n_manager();
        i18n.t_args(&i18n.current_language(), key, args)
    }

    /// 在执行离散配置变更前，先静默把在途连接编辑合并进 `self.models.config`（不单独发一次多余写盘）。
    ///
    /// 返回：`true` 表示连接字段确有变更合并入内存配置（后续即使离散动作自身无变化也必须落盘）。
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
            self.models.selected_provider_id.as_deref(),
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
            self.models.selected_provider_id.as_deref(),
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
        let Some(provider_id) = self.models.selected_provider_id.clone() else {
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
                    ProviderProtocol::OpenAiCompatible => provider.api_key != live_api_key.trim(),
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
    ///
    /// 参数：`target` - 若来自关窗保护流程则传入 `Some(FlushTarget::CloseWindow)`；普通冲刷传 `None`。
    /// 返回：原本存在脏状态并已处理返回 `true`，干净态返回 `false`。
    pub(in crate::settings) fn models_flush_connection_edits(
        &mut self,
        target: Option<FlushTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.models.flush_connection_edits_inner(target, window, cx)
    }

    /// 立即持久化当前 `self.models.config`（通过串行队列排期）并刷新全局默认下拉列表与保存提示态。
    pub(in crate::settings) fn models_persist_now(
        &mut self,
        flush: Option<FlushTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models_sync_selects(window, cx);
        self.models.enqueue_persist_snapshot(flush, window, cx);
    }

    /// 切换左侧提供商选择：先将待落盘连接编辑冲刷回旧提供商，再切换到新提供商并加载其输入框。
    ///
    /// 参数：`provider_id` - 目标提供商实例 ID；`window`/`cx` - GPUI 上下文。
    pub(in crate::settings) fn models_select_provider(
        &mut self,
        provider_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.models.selected_provider_id.as_deref() == Some(provider_id) {
            return;
        }
        let live_base_url = self.models.base_url_input.read(cx).value().to_string();
        let live_api_key = self.models.api_key_input.read(cx).value().to_string();
        let (flushed, switched) = switch_provider_and_flush_connection(
            &mut self.models.config,
            &mut self.models.selected_provider_id,
            &mut self.models.connection_dirty_provider,
            provider_id,
            &live_base_url,
            &live_api_key,
        );
        if !switched {
            return;
        }
        self.models.cancel_debounce();
        self.models.connection_test = None;
        self.models.clear_model_filters(window, cx);
        self.models_sync_connection_inputs(window, cx);
        if flushed {
            self.models_persist_now(None, window, cx);
        } else {
            cx.notify();
        }
    }

    /// 使用当前实时连接输入（未落盘亦可）测试选中提供商连通性，并同步冲刷待保存连接编辑。
    pub(in crate::settings) fn models_test_connection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(provider_id) = self.models.selected_provider_id.clone() else {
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
        let Some(protocol) = self
            .models
            .config
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .map(|p| p.protocol)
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
                .test_provider_connection(protocol, &live_base_url, &live_api_key)
                .await;
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                let is_current = this.models.connection_test.as_ref().is_some_and(|state| {
                    state.provider_id == provider_id && state.request_id == request_id
                }) && this.models.selected_provider_id.as_deref()
                    == Some(provider_id.as_str());
                if !is_current {
                    return;
                }
                let status = match result {
                    Ok(Ok(info)) => ConnectionTestStatus::Success(info),
                    Ok(Err(error)) => ConnectionTestStatus::Failed(error),
                    Err(_) => ConnectionTestStatus::Failed(this.tr("error.internalError")),
                };
                if let Some(state) = &mut this.models.connection_test {
                    state.status = status;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 读取指定提供商的实时连接凭据 `(protocol, base_url, api_key)`（若为当前选中项优先取实时输入并冲刷）。
    pub(in crate::settings) fn models_live_provider_credentials(
        &mut self,
        provider_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(ProviderProtocol, String, String)> {
        if self.models.selected_provider_id.as_deref() == Some(provider_id) {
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
            let protocol = self
                .models
                .config
                .providers
                .iter()
                .find(|p| p.id == provider_id)?
                .protocol;
            Some((protocol, live_base_url, live_api_key))
        } else {
            self.models
                .config
                .providers
                .iter()
                .find(|p| p.id == provider_id)
                .map(|p| (p.protocol, p.base_url.clone(), p.api_key.clone()))
        }
    }

    /// 添加新提供商并自动选中、同步连接输入框与立即持久化。
    ///
    /// 返回：新生成的稳定提供商 `id`。
    pub(in crate::settings) fn models_add_provider(
        &mut self,
        preset_id: Option<&str>,
        name: String,
        protocol: ProviderProtocol,
        base_url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let _ = self.models_absorb_pending_connection_edits(cx);
        let new_id =
            apply_add_provider(&mut self.models.config, preset_id, name, protocol, base_url);
        self.models.clear_provider_filter(window, cx);
        self.models.selected_provider_id = Some(new_id.clone());
        self.models.connection_test = None;
        self.models.clear_model_filters(window, cx);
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

    /// 删除指定提供商并清理归属它的全局默认引用，随后刷新选中提供商与持久化。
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
        let prev_selected = self.models.selected_provider_id.clone();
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
            self.models.selected_provider_id = resolve_selected_provider_id(
                &self.models.config,
                self.models.selected_provider_id.as_deref(),
            );
            if prev_selected != self.models.selected_provider_id {
                self.models.clear_model_filters(window, cx);
            }
            self.models.clear_provider_filter_if_hidden(window, cx);
            self.models_sync_connection_inputs(window, cx);
        }
        if absorbed || deleted {
            self.models_persist_now(None, window, cx);
        }
    }

    /// 切换指定提供商的启用/停用状态并立即持久化（保留其关联全局默认以便恢复）。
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

    /// 将指定提供商的服务地址重置为预设默认地址，保留同提供商未保存的 `api_key` 编辑，
    /// 始终回填选中提供商输入框并按需持久化。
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
            self.models.selected_provider_id.as_deref(),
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

    /// 移除指定提供商下的单个模型并清理归属该模型的全局默认引用后立即持久化。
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

    /// 切换指定提供商下单个模型的启用状态并立即持久化（保留全局默认以便复原）。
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

    /// 设置或清空全局默认对话/向量模型并立即持久化。
    pub(in crate::settings) fn models_set_default(
        &mut self,
        slot: DefaultSlot,
        model_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models_mutate_and_persist(window, cx, |cfg| apply_set_default(cfg, slot, model_id));
    }

    /// 切换右侧模型列表角色筛选页签。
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

/// 推导连接区 `base_url` 与 `api_key` 输入框的动态占位提示文本。
///
/// 参数：`state` - 应用内核状态；`provider` - 当前选中的提供商（可选）。
/// 返回：`(base_url 占位文本, api_key 占位文本)`。
fn connection_input_placeholders(
    state: &AppState,
    provider: Option<&ProviderConfig>,
) -> (String, String) {
    let base_placeholder = match provider {
        Some(provider) => match find_preset_for_provider(provider) {
            Some(preset) => preset.default_base_url.to_string(),
            None => match provider.protocol {
                ProviderProtocol::Ollama => {
                    tr(state, "settings.models.connection.ollamaUrlPlaceholder")
                }
                ProviderProtocol::OpenAiCompatible => {
                    tr(state, "settings.models.connection.baseUrlPlaceholder")
                }
            },
        },
        None => tr(state, "settings.models.connection.baseUrlPlaceholder"),
    };
    let api_placeholder = tr(state, "settings.models.connection.apiKeyPlaceholder");
    (base_placeholder, api_placeholder)
}

/// 按提供商实例 ID（含 `-{n}` 多实例后缀）及协议类型匹配对应的内置厂商预设。
///
/// 参数：`provider` - 提供商配置引用。
/// 返回：协议一致的内置 `ProviderPreset`；自定义或协议不一致的提供商返回 `None`。
pub(super) fn find_preset_for_provider(
    provider: &ProviderConfig,
) -> Option<&'static ProviderPreset> {
    if let Some(preset) = find_preset(&provider.id).filter(|p| p.protocol == provider.protocol) {
        return Some(preset);
    }
    let (prefix, suffix) = provider.id.rsplit_once('-')?;
    if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
        return find_preset(prefix).filter(|p| p.protocol == provider.protocol);
    }
    None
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

/// 同步顶部两个全局默认模型下拉选择器的数据源和选中值。
fn sync_default_selects_to_config(
    state: &AppState,
    config: &ModelConfigSettings,
    chat_select: &Entity<SelectState<SearchableVec<ModelSelectItem>>>,
    embedding_select: &Entity<SelectState<SearchableVec<ModelSelectItem>>>,
    window: &mut Window,
    cx: &mut Context<SettingsShell>,
) {
    let unset_label = tr(state, "settings.models.defaults.unset");
    let unavailable_suffix = tr(state, "settings.models.defaults.unavailableSuffix");

    let chat_items =
        build_default_select_items(config, DefaultSlot::Chat, &unset_label, &unavailable_suffix);
    let chat_value = config.defaults.chat_model.clone();
    chat_select.update(cx, |select, cx| {
        select.set_items(SearchableVec::new(chat_items), window, cx);
        select.set_selected_value(&chat_value, window, cx);
    });

    let embedding_items = build_default_select_items(
        config,
        DefaultSlot::Embedding,
        &unset_label,
        &unavailable_suffix,
    );
    let embedding_value = config.defaults.embedding_model.clone();
    embedding_select.update(cx, |select, cx| {
        select.set_items(SearchableVec::new(embedding_items), window, cx);
        select.set_selected_value(&embedding_value, window, cx);
    });
}

/// 判断全局模型 ID `{provider_id}/{model_name}` 是否精确归属于 `provider_id`。
///
/// 在首个 `/` 处切分，避免删除 `"deepseek"` 时误伤 `"deepseek-2/..."`。
pub(super) fn provider_belongs_to(model_id: &str, provider_id: &str) -> bool {
    model_id
        .split_once('/')
        .is_some_and(|(pid, _)| pid == provider_id)
}

/// 计算删除指定提供商将会清除的全局默认模型槽位。
pub(super) fn affected_defaults_by_provider(
    settings: &ModelConfigSettings,
    provider_id: &str,
) -> AffectedDefaultSlots {
    AffectedDefaultSlots {
        chat: provider_belongs_to(&settings.defaults.chat_model, provider_id),
        embedding: provider_belongs_to(&settings.defaults.embedding_model, provider_id),
    }
}

/// 向 `ModelConfigSettings` 添加新提供商并生成全局唯一的合法 ASCII `id`。
///
/// 参数：`settings` - 模型配置；`preset_id` - 可选厂商预设标识（决定稳定 ID 词干）；
/// `name` - 用户展示名；`protocol` - 通信协议；`base_url` - 服务端点地址。
/// 返回：生成并写入配置的新提供商 `id`。
pub(super) fn apply_add_provider(
    settings: &mut ModelConfigSettings,
    preset_id: Option<&str>,
    name: String,
    protocol: ProviderProtocol,
    base_url: String,
) -> String {
    let existing_ids: Vec<&str> = settings.providers.iter().map(|p| p.id.as_str()).collect();
    let trimmed_name = name.trim();
    let base_or_name = preset_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or(trimmed_name);
    let id = generate_provider_id(base_or_name, &existing_ids);
    let resolved_name = if trimmed_name.is_empty() {
        id.clone()
    } else {
        trimmed_name.to_string()
    };
    let resolved_url = base_url.trim().trim_end_matches('/').to_string();
    settings.providers.push(ProviderConfig {
        id: id.clone(),
        name: resolved_name,
        protocol,
        base_url: resolved_url,
        api_key: String::new(),
        enabled: true,
        models: Vec::new(),
    });
    id
}

/// 重命名指定提供商的展示名 `name`，同时严格保持稳定实例 `id` 不变。
///
/// 参数：`settings` - 模型配置；`provider_id` - 目标提供商 ID；`new_name` - 新展示名称。
/// 返回：成功修改返回 `true`；名称为空、提供商不存在或名称未变化返回 `false`。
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

/// 删除指定提供商并仅清除归属于该提供商的全局默认模型引用。
///
/// 参数：`settings` - 模型配置；`provider_id` - 待删除的提供商 ID。
/// 返回：本次删除前原本绑定到该提供商的默认槽位标记。
pub(super) fn apply_delete_provider(
    settings: &mut ModelConfigSettings,
    provider_id: &str,
) -> AffectedDefaultSlots {
    let affected = affected_defaults_by_provider(settings, provider_id);
    if affected.chat {
        settings.defaults.chat_model.clear();
    }
    if affected.embedding {
        settings.defaults.embedding_model.clear();
    }
    settings.providers.retain(|p| p.id != provider_id);
    affected
}

/// 切换指定提供商的启用状态，不清除 `defaults` 以便用户重新启用时无损恢复默认选择。
///
/// 参数：`settings` - 模型配置；`provider_id` - 提供商 ID；`enabled` - 目标启用态。
/// 返回：状态发生变化返回 `true`。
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
///
/// 参数：`settings` - 模型配置；`provider_id` - 提供商 ID；`default_url` - 预设默认地址。
/// 返回：发生实际变更返回 `true`。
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
///
/// 保护已有模型的用户精调参数（`display_name`、`enabled`、`temperature`、`max_tokens`、
/// `top_p`、`reasoning_effort`、`capabilities`、`similarity` 等）永不被覆写；
/// 仅在 `ProviderProtocol::Ollama` 下把探测到的非零 `context_length` / `dimensions` 更新到已有同名条目。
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

/// 用编辑弹窗提交的 `updated` 替换指定提供商下原始名称为 `original_name` 的模型条目。
///
/// 参数：`settings` - 模型配置；`provider_id` - 提供商 ID；`original_name` - 原模型名；`updated` - 新模型条目。
/// 返回：找到对应条目且内容变化时返回 `true`。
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

/// 切换指定提供商下单个模型的启用状态，保留全局默认引用以便复原。
///
/// 参数：`settings` - 模型配置；`provider_id` - 提供商 ID；`model_name` - 模型名；`enabled` - 目标启用态。
/// 返回：发生状态变化返回 `true`。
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

/// 从指定提供商删除模型，并在其命中全局默认对话或向量模型时同步清空对应槽位。
///
/// 参数：`settings` - 模型配置；`provider_id` - 提供商 ID；`model_name` - 待移除的模型名。
/// 返回：成功移除返回 `true`。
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
    if provider.models.len() == before {
        return false;
    }
    let target_id = format!("{provider_id}/{model_name}");
    if settings.defaults.chat_model == target_id {
        settings.defaults.chat_model.clear();
    }
    if settings.defaults.embedding_model == target_id {
        settings.defaults.embedding_model.clear();
    }
    true
}

/// 设置或清空指定全局默认模型槽位（空串表示清空）。
///
/// 参数：`settings` - 模型配置；`slot` - 对话或向量默认槽位；`model_id` - 全局模型 ID 或空串。
/// 返回：实际发生变化返回 `true`。
pub(super) fn apply_set_default(
    settings: &mut ModelConfigSettings,
    slot: DefaultSlot,
    model_id: String,
) -> bool {
    let target = match slot {
        DefaultSlot::Chat => &mut settings.defaults.chat_model,
        DefaultSlot::Embedding => &mut settings.defaults.embedding_model,
    };
    if *target == model_id {
        return false;
    }
    *target = model_id;
    true
}

/// 判断已配置的全局默认模型是否处于「非空但当前不可用」状态（对应提供商/模型已停用、删除或类型不匹配）。
///
/// 未配置（空串）返回 `false`；非空且无法命中已启用的匹配种类模型返回 `true`。
pub(super) fn is_default_unavailable(settings: &ModelConfigSettings, slot: DefaultSlot) -> bool {
    let configured = match slot {
        DefaultSlot::Chat => settings.defaults.chat_model.trim(),
        DefaultSlot::Embedding => settings.defaults.embedding_model.trim(),
    };
    if configured.is_empty() {
        return false;
    }
    let Some((provider_id, model_name)) = configured.split_once('/') else {
        return true;
    };
    let Some(provider) = settings.providers.iter().find(|p| p.id == provider_id) else {
        return true;
    };
    if !provider.enabled {
        return true;
    }
    let Some(entry) = provider.models.iter().find(|m| m.name() == model_name) else {
        return true;
    };
    if !entry.enabled() {
        return true;
    }
    match slot {
        DefaultSlot::Chat => !matches!(entry, ModelEntryConfig::Chat { .. }),
        DefaultSlot::Embedding => !matches!(entry, ModelEntryConfig::Embedding { .. }),
    }
}

/// 构造全局默认模型下拉选择器条目列表（首项为「未设置」，随后为全部可用同类型模型，若当前默认值不可用则附加保底回显项）。
pub(super) fn build_default_select_items(
    settings: &ModelConfigSettings,
    slot: DefaultSlot,
    unset_label: &str,
    unavailable_suffix: &str,
) -> Vec<ModelSelectItem> {
    let mut items = vec![ModelSelectItem {
        value: String::new(),
        label: unset_label.to_string(),
        detail: None,
        unavailable: false,
    }];
    for provider in &settings.providers {
        if !provider.enabled {
            continue;
        }
        let provider_display = if provider.name.trim().is_empty() {
            provider.id.as_str()
        } else {
            provider.name.trim()
        };
        for entry in &provider.models {
            if !entry.enabled() {
                continue;
            }
            let kind_matches = match slot {
                DefaultSlot::Chat => matches!(entry, ModelEntryConfig::Chat { .. }),
                DefaultSlot::Embedding => matches!(entry, ModelEntryConfig::Embedding { .. }),
            };
            if !kind_matches {
                continue;
            }
            let display = entry.effective_display_name();
            items.push(ModelSelectItem {
                value: format!("{}/{}", provider.id, entry.name()),
                label: format!("{provider_display} · {display}"),
                detail: (display != entry.name()).then(|| entry.name().to_string()),
                unavailable: false,
            });
        }
    }

    let configured = match slot {
        DefaultSlot::Chat => settings.defaults.chat_model.trim(),
        DefaultSlot::Embedding => settings.defaults.embedding_model.trim(),
    };
    if !configured.is_empty() && !items.iter().any(|item| item.value == configured) {
        let fallback_base = configured
            .split_once('/')
            .and_then(|(pid, mname)| {
                let provider = settings.providers.iter().find(|p| p.id == pid)?;
                let provider_display = if provider.name.trim().is_empty() {
                    provider.id.as_str()
                } else {
                    provider.name.trim()
                };
                let model_display = provider
                    .models
                    .iter()
                    .find(|m| m.name() == mname)
                    .map(|m| m.effective_display_name())
                    .unwrap_or(mname);
                Some(format!("{provider_display} · {model_display}"))
            })
            .unwrap_or_else(|| configured.to_string());
        items.push(ModelSelectItem {
            value: configured.to_string(),
            label: format!("{fallback_base}{unavailable_suffix}"),
            detail: None,
            unavailable: true,
        });
    }
    items
}

/// 根据配置列表解析当前有效选中提供商 ID；原选中项已移除时回退列表首项。
pub(super) fn resolve_selected_provider_id(
    settings: &ModelConfigSettings,
    current: Option<&str>,
) -> Option<String> {
    if let Some(id) = current {
        if settings.providers.iter().any(|p| p.id == id) {
            return Some(id.to_string());
        }
    }
    settings.providers.first().map(|p| p.id.clone())
}

/// 将实时连接输入框中的 `base_url` / `api_key` 文本合并写回脏标记指向的提供商配置。
///
/// 仅当 `dirty_provider` 存在且与当前 `selected_provider_id` 一致时才写回，防止切走后把新提供商文本误写入旧提供商；
/// 无论是否写回都会清空 `dirty_provider`。
/// 返回：`true` 表示目标提供商配置确实发生了变更需要写盘；`false` 表示无需写盘。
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
        ProviderProtocol::OpenAiCompatible => live_api_key.trim().to_string(),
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
///
/// 参数：`settings` - 模型配置；`selected_provider_id` - 当前选中提供商（将被更新）；
/// `dirty_provider` - 脏连接编辑标记（会被清空）；`target_provider_id` - 目标提供商；
/// `live_base_url`/`live_api_key` - 切换瞬间输入框里的实时文本。
/// 返回：`(flushed, switched)`。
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

/// 判断外部 `ConfigChanged` 同步期间是否应跳过覆写 `base_url_input` / `api_key_input`，
/// 以避免打断用户针对当前选中提供商的活跃输入。
pub(super) fn should_skip_external_connection_input_sync(
    dirty_provider: Option<&str>,
    selected_provider_id: Option<&str>,
) -> bool {
    matches!(
        (dirty_provider, selected_provider_id),
        (Some(dirty), Some(selected)) if dirty == selected
    )
}

/// 判断收到外部 `ConfigChanged` 时是否应推迟到串行持久化队列清空后再刷新，
/// 避免前一次写盘的广播把仍在排队的后续乐观状态（如新增提供商及其选中态）覆盖。
pub(super) fn should_defer_external_config_sync(persist_queue_busy: bool) -> bool {
    persist_queue_busy
}

/// 在执行离散模型配置变更前合并待落盘连接编辑，并在任一方实际变更时请求持久化。
///
/// 防止用户编辑 `base_url` / `api_key` 后触发幂等/无变化的离散操作时，
/// 待落盘的连接编辑被合并进内存草稿却因离散操作返回 `false` 而永远丢失写盘。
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

/// 在重置指定提供商服务地址为预设默认地址前先吸收待落盘连接编辑（保护同提供商未保存的 `api_key`），
/// 再强制把该提供商的 `base_url` 恢复为 `default_url`。
///
/// 返回：`(should_persist, should_sync_inputs)`；只要被重置提供商就是当前选中项，
/// 即使最终配置与原持久化值一致也恒返回 `should_sync_inputs = true` 以清理输入框残留文本。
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

/// 推进连接编辑防抖调度修订号：同时递增 `save_revision` 与独立 `debounce_revision`，
/// 若当前展示“已保存”则退回 `Idle`（仍保留 `Saving` 以反映在途写盘），返回新的防抖修订号。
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
///
/// 保持 `save_revision` 与 `debounce_revision` 不变，避免在途写盘失败回滚期间
/// 静默取消仍在计时的连接编辑防抖任务。
pub(super) fn apply_failed_rollback_state(
    save_state: &mut SaveIndicator,
    deferred_external_sync: &mut bool,
) {
    *deferred_external_sync = false;
    *save_state = SaveIndicator::Idle;
}

/// 收敛入队前序列化失败（`serde_json::to_value` 返回错误）时的状态指示器与延迟回滚策略。
///
/// 返回：`true` 表示队列当前空闲，应立即回滚 `ModelsPage`；`false` 表示仍有在途写盘，
/// 已记录 `deferred_external_sync` 待队列排空后回滚，且不二次递增 `save_revision` 或干扰 `debounce_revision`。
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
///
/// 即使 `save_revision != completed_revision`（例如在途写盘期间用户先修改后改回原值、执行 `discard`
/// 或触发入队前序列化失败），只要当前 `save_state` 为 `Saving` 就必须收敛回 `Idle`，避免提示卡死。
/// 返回：`(should_schedule_saved_fadeout, should_apply_deferred_sync, post_flush_action)`。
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
        ChatModelConfig, DiscoveredModel, DiscoveredModelKind, EmbeddingModelConfig,
        ModelConfigSettings, ModelDefaultsSettings, ModelEntryConfig, ProviderConfig,
        ProviderProtocol,
    };
    use hare_plugin_api::services::model::ChatCapability;

    fn sample_provider(id: &str, name: &str, protocol: ProviderProtocol) -> ProviderConfig {
        ProviderConfig {
            id: id.to_string(),
            name: name.to_string(),
            protocol,
            base_url: "https://api.example.com/v1".to_string(),
            api_key: String::new(),
            enabled: true,
            models: Vec::new(),
        }
    }

    #[test]
    fn add_duplicate_preset_generates_unique_id_and_rename_preserves_id() {
        let mut settings = ModelConfigSettings::default();
        let first_id = apply_add_provider(
            &mut settings,
            Some("deepseek"),
            "DeepSeek".to_string(),
            ProviderProtocol::OpenAiCompatible,
            "https://api.deepseek.com/v1".to_string(),
        );
        let second_id = apply_add_provider(
            &mut settings,
            Some("deepseek"),
            "DeepSeek 备用".to_string(),
            ProviderProtocol::OpenAiCompatible,
            "https://proxy.example.com/v1".to_string(),
        );
        assert_eq!(first_id, "deepseek");
        assert_eq!(second_id, "deepseek-2");
        assert_eq!(settings.providers.len(), 2);

        assert!(apply_rename_provider(
            &mut settings,
            "deepseek-2",
            "DeepSeek 企业网关"
        ));
        assert_eq!(settings.providers[1].id, "deepseek-2");
        assert_eq!(settings.providers[1].name, "DeepSeek 企业网关");
    }

    #[test]
    fn delete_provider_clears_only_owned_defaults() {
        let mut deepseek =
            sample_provider("deepseek", "DeepSeek", ProviderProtocol::OpenAiCompatible);
        deepseek
            .models
            .push(ModelEntryConfig::chat("deepseek-chat"));

        let mut deepseek_backup = sample_provider(
            "deepseek-2",
            "DeepSeek 2",
            ProviderProtocol::OpenAiCompatible,
        );
        deepseek_backup
            .models
            .push(ModelEntryConfig::chat("deepseek-chat"));

        let mut ollama = sample_provider("ollama", "Ollama", ProviderProtocol::Ollama);
        ollama
            .models
            .push(ModelEntryConfig::embedding("qwen3-embedding:0.6b"));

        let mut settings = ModelConfigSettings {
            defaults: ModelDefaultsSettings {
                chat_model: "deepseek/deepseek-chat".to_string(),
                embedding_model: "ollama/qwen3-embedding:0.6b".to_string(),
            },
            providers: vec![deepseek, deepseek_backup, ollama],
        };

        let affected = apply_delete_provider(&mut settings, "deepseek");
        assert_eq!(
            affected,
            AffectedDefaultSlots {
                chat: true,
                embedding: false,
            }
        );
        assert_eq!(settings.defaults.chat_model, "");
        assert_eq!(
            settings.defaults.embedding_model,
            "ollama/qwen3-embedding:0.6b"
        );
        assert_eq!(settings.providers.len(), 2);

        // 验证删除前缀相似的提供商时不会误伤 sibling 提供商的默认引用
        settings.defaults.chat_model = "deepseek-2/deepseek-chat".to_string();
        let affected_ollama = apply_delete_provider(&mut settings, "ollama");
        assert_eq!(
            affected_ollama,
            AffectedDefaultSlots {
                chat: false,
                embedding: true,
            }
        );
        assert_eq!(settings.defaults.chat_model, "deepseek-2/deepseek-chat");
        assert_eq!(settings.defaults.embedding_model, "");
    }

    #[test]
    fn default_availability_detects_disabled_provider_or_model_and_recovers_on_reenable() {
        let mut deepseek =
            sample_provider("deepseek", "DeepSeek", ProviderProtocol::OpenAiCompatible);
        deepseek
            .models
            .push(ModelEntryConfig::chat("deepseek-chat"));

        let mut ollama = sample_provider("ollama", "Ollama", ProviderProtocol::Ollama);
        ollama
            .models
            .push(ModelEntryConfig::embedding("qwen3-embedding:0.6b"));

        let mut settings = ModelConfigSettings {
            defaults: ModelDefaultsSettings {
                chat_model: "deepseek/deepseek-chat".to_string(),
                embedding_model: "ollama/qwen3-embedding:0.6b".to_string(),
            },
            providers: vec![deepseek, ollama],
        };

        assert!(!is_default_unavailable(&settings, DefaultSlot::Chat));
        assert!(!is_default_unavailable(&settings, DefaultSlot::Embedding));

        // 停用提供商：保留 defaults 引用，但检测为不可用
        assert!(apply_toggle_provider(&mut settings, "deepseek", false));
        assert_eq!(settings.defaults.chat_model, "deepseek/deepseek-chat");
        assert!(is_default_unavailable(&settings, DefaultSlot::Chat));
        assert!(!is_default_unavailable(&settings, DefaultSlot::Embedding));

        let items =
            build_default_select_items(&settings, DefaultSlot::Chat, "未设置", "（当前不可用）");
        let stale = items
            .iter()
            .find(|item| item.value == "deepseek/deepseek-chat")
            .expect("停用后默认项应保留不可用保底条目");
        assert!(stale.unavailable);
        assert!(stale.label.ends_with("（当前不可用）"));

        // 重新启用提供商后恢复可用
        assert!(apply_toggle_provider(&mut settings, "deepseek", true));
        assert!(!is_default_unavailable(&settings, DefaultSlot::Chat));

        // 停用单个模型：同样检测为不可用并在重新启用后恢复
        assert!(apply_toggle_model(
            &mut settings,
            "deepseek",
            "deepseek-chat",
            false
        ));
        assert!(is_default_unavailable(&settings, DefaultSlot::Chat));
        assert!(apply_toggle_model(
            &mut settings,
            "deepseek",
            "deepseek-chat",
            true
        ));
        assert!(!is_default_unavailable(&settings, DefaultSlot::Chat));
    }

    #[test]
    fn upsert_models_preserves_existing_tuned_params_and_updates_ollama_metadata() {
        let mut ollama = sample_provider("ollama", "Ollama", ProviderProtocol::Ollama);
        ollama.models = vec![
            ModelEntryConfig::Chat {
                name: "qwen3:8b".to_string(),
                display_name: "本地 Qwen3".to_string(),
                enabled: true,
                config: ChatModelConfig {
                    temperature: Some(0.3),
                    max_tokens: Some(2048),
                    top_p: Some(0.85),
                    reasoning_effort: "low".to_string(),
                    context_length: 8192,
                    capabilities: vec![ChatCapability::Tools],
                },
            },
            ModelEntryConfig::Embedding {
                name: "qwen3-embedding:0.6b".to_string(),
                display_name: "我的向量".to_string(),
                enabled: true,
                config: EmbeddingModelConfig {
                    dimensions: None,
                    context_length: 0,
                    ..Default::default()
                },
            },
        ];

        let mut settings = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![ollama],
        };

        let added = vec![
            // 同名 chat 模型尝试以默认参数覆盖，必须被忽略
            ModelEntryConfig::chat("qwen3:8b"),
            // 新模型应被添加
            ModelEntryConfig::chat("llama3.2:3b"),
        ];
        let ollama_meta_updates = vec![
            DiscoveredModel {
                name: "qwen3:8b".to_string(),
                suggested_kind: DiscoveredModelKind::Chat,
                context_length: Some(32768),
                dimensions: None,
                chat_capabilities: vec![ChatCapability::Reasoning, ChatCapability::Tools],
            },
            DiscoveredModel {
                name: "qwen3-embedding:0.6b".to_string(),
                suggested_kind: DiscoveredModelKind::Embedding,
                context_length: Some(32768),
                dimensions: Some(1024),
                chat_capabilities: Vec::new(),
            },
        ];

        assert!(apply_upsert_models(
            &mut settings,
            "ollama",
            added,
            ollama_meta_updates
        ));

        let models = &settings.providers[0].models;
        assert_eq!(models.len(), 3);

        let ModelEntryConfig::Chat {
            display_name,
            config,
            ..
        } = &models[0]
        else {
            panic!("预期 Chat 模型");
        };
        assert_eq!(display_name, "本地 Qwen3");
        assert_eq!(config.temperature, Some(0.3));
        assert_eq!(config.max_tokens, Some(2048));
        assert_eq!(config.top_p, Some(0.85));
        assert_eq!(config.reasoning_effort, "low");
        assert_eq!(config.capabilities, vec![ChatCapability::Tools]);
        assert_eq!(config.context_length, 32768);

        let ModelEntryConfig::Embedding {
            display_name: emb_name,
            config: emb_cfg,
            ..
        } = &models[1]
        else {
            panic!("预期 Embedding 模型");
        };
        assert_eq!(emb_name, "我的向量");
        assert_eq!(emb_cfg.context_length, 32768);
        assert_eq!(emb_cfg.dimensions, Some(1024));

        assert_eq!(models[2].name(), "llama3.2:3b");
    }

    #[test]
    fn flush_connection_edit_targets_previous_provider_before_switching() {
        let mut provider_a = sample_provider("provider-a", "A", ProviderProtocol::OpenAiCompatible);
        provider_a.base_url = "https://a.example.com/v1".to_string();
        provider_a.api_key = "sk-a".to_string();

        let mut provider_b = sample_provider("provider-b", "B", ProviderProtocol::OpenAiCompatible);
        provider_b.base_url = "https://b.example.com/v1".to_string();
        provider_b.api_key = "sk-b".to_string();

        let mut settings = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![provider_a, provider_b],
        };
        let mut selected_provider_id = Some("provider-a".to_string());
        let mut dirty_provider = Some("provider-a".to_string());

        // 在切换到 provider-b 前先将 live 输入框中的编辑冲刷进 provider-a
        let (flushed, switched) = switch_provider_and_flush_connection(
            &mut settings,
            &mut selected_provider_id,
            &mut dirty_provider,
            "provider-b",
            "https://edited-a.example.com/v1",
            "sk-a-edited",
        );

        assert!(flushed);
        assert!(switched);
        assert_eq!(selected_provider_id.as_deref(), Some("provider-b"));
        assert_eq!(dirty_provider, None);
        assert_eq!(
            settings.providers[0].base_url,
            "https://edited-a.example.com/v1"
        );
        assert_eq!(settings.providers[0].api_key, "sk-a-edited");
        assert_eq!(settings.providers[1].base_url, "https://b.example.com/v1");
        assert_eq!(settings.providers[1].api_key, "sk-b");
    }

    #[test]
    fn external_config_changed_skips_clobbering_active_connection_typing() {
        assert!(should_skip_external_connection_input_sync(
            Some("deepseek"),
            Some("deepseek")
        ));
        assert!(!should_skip_external_connection_input_sync(
            None,
            Some("deepseek")
        ));
        assert!(!should_skip_external_connection_input_sync(
            Some("openai"),
            Some("deepseek")
        ));
        assert!(!should_skip_external_connection_input_sync(
            Some("deepseek"),
            None
        ));
    }

    #[test]
    fn delete_and_update_model_manage_defaults_cleanly() {
        let mut deepseek =
            sample_provider("deepseek", "DeepSeek", ProviderProtocol::OpenAiCompatible);
        deepseek
            .models
            .push(ModelEntryConfig::chat("deepseek-chat"));
        deepseek
            .models
            .push(ModelEntryConfig::chat("deepseek-reasoner"));

        let mut settings = ModelConfigSettings {
            defaults: ModelDefaultsSettings {
                chat_model: "deepseek/deepseek-chat".to_string(),
                embedding_model: String::new(),
            },
            providers: vec![deepseek],
        };

        let mut updated = ModelEntryConfig::chat("deepseek-chat");
        if let ModelEntryConfig::Chat { display_name, .. } = &mut updated {
            *display_name = "DeepSeek 对话".to_string();
        }
        assert!(apply_update_model(
            &mut settings,
            "deepseek",
            "deepseek-chat",
            updated
        ));
        assert_eq!(
            settings.providers[0].models[0].effective_display_name(),
            "DeepSeek 对话"
        );

        assert!(!apply_set_default(
            &mut settings,
            DefaultSlot::Chat,
            "deepseek/deepseek-chat".to_string()
        ));

        assert!(apply_delete_model(
            &mut settings,
            "deepseek",
            "deepseek-chat"
        ));
        assert_eq!(settings.defaults.chat_model, "");
        assert_eq!(settings.providers[0].models.len(), 1);
    }

    #[test]
    fn absorb_pending_connection_edits_triggers_persist_even_when_discrete_action_is_noop() {
        let mut deepseek =
            sample_provider("deepseek", "DeepSeek", ProviderProtocol::OpenAiCompatible);
        deepseek.base_url = "https://api.deepseek.com/v1".to_string();
        deepseek
            .models
            .push(ModelEntryConfig::chat("deepseek-chat"));

        let mut settings = ModelConfigSettings {
            defaults: ModelDefaultsSettings {
                chat_model: "deepseek/deepseek-chat".to_string(),
                embedding_model: String::new(),
            },
            providers: vec![deepseek],
        };
        let mut dirty_provider = Some("deepseek".to_string());

        // 用户修改 base_url 后在防抖窗口内触发一个幂等/无变化的离散动作（重复选择同一默认模型）：
        // 待落盘的连接编辑不能被吞掉，必须返回 true 触发持久化。
        let should_persist = apply_discrete_action_with_pending_connection(
            &mut settings,
            &mut dirty_provider,
            Some("deepseek"),
            "https://custom-proxy.example.com/v1",
            "",
            |cfg| apply_set_default(cfg, DefaultSlot::Chat, "deepseek/deepseek-chat".to_string()),
        );
        assert!(should_persist);
        assert_eq!(dirty_provider, None);
        assert_eq!(
            settings.providers[0].base_url,
            "https://custom-proxy.example.com/v1"
        );

        // 负例：无待落盘连接编辑且离散动作无变化时，不应触发多余写盘
        assert!(!apply_discrete_action_with_pending_connection(
            &mut settings,
            &mut dirty_provider,
            Some("deepseek"),
            "https://custom-proxy.example.com/v1",
            "",
            |cfg| apply_rename_provider(cfg, "deepseek", "DeepSeek"),
        ));
    }

    #[test]
    fn merge_live_connection_inputs_strips_trailing_slashes_on_base_url() {
        let mut settings = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![sample_provider(
                "openai",
                "OpenAI",
                ProviderProtocol::OpenAiCompatible,
            )],
        };
        let mut dirty_provider = Some("openai".to_string());
        let changed = merge_live_connection_inputs_into_provider(
            &mut settings,
            &mut dirty_provider,
            Some("openai"),
            "  https://proxy.example.com/v1///  ",
            "  sk-clean  ",
        );
        assert!(changed);
        assert_eq!(dirty_provider, None);
        assert_eq!(
            settings.providers[0].base_url,
            "https://proxy.example.com/v1"
        );
        assert_eq!(settings.providers[0].api_key, "sk-clean");

        // 规范化后若与已保存 URL 完全一致（仅多出尾部 `/`），不触发多余写盘
        let mut dirty_same = Some("openai".to_string());
        let changed_same = merge_live_connection_inputs_into_provider(
            &mut settings,
            &mut dirty_same,
            Some("openai"),
            "https://proxy.example.com/v1/",
            "sk-clean",
        );
        assert!(!changed_same);
        assert_eq!(dirty_same, None);
    }

    #[test]
    fn persist_queue_serializes_in_flight_saves_and_coalesces_pending_snapshots() {
        let mut queue = ModelsPersistQueue::default();
        assert!(!queue.is_busy());

        let snap1 = ModelConfigSettings {
            providers: vec![sample_provider(
                "openai",
                "OpenAI",
                ProviderProtocol::OpenAiCompatible,
            )],
            ..Default::default()
        };
        let mut snap2 = snap1.clone();
        snap2.defaults.chat_model = "openai/gpt-4o".to_string();
        let mut snap3 = snap2.clone();
        snap3.providers.push(sample_provider(
            "deepseek",
            "DeepSeek",
            ProviderProtocol::OpenAiCompatible,
        ));

        // 1. 首条请求立即占槽派发
        let first = queue
            .enqueue(snap1, 1, None)
            .expect("空闲队列应立即派发首条写盘");
        assert_eq!(first.revision, 1);
        assert!(queue.is_in_flight());
        assert!(queue.is_busy());

        // 2. 在途期间连续入队的 snap2 与 snap3 不得并发派发，应合并保留最新 snap3
        assert!(queue.enqueue(snap2, 2, None).is_none());
        assert!(queue
            .enqueue(snap3.clone(), 3, Some(FlushTarget::CloseWindow))
            .is_none());

        // 3. 首条完成后按顺序派发合并后的 snap3（携带 CloseWindow）
        let action1 = queue.on_finish(Ok(()));
        let PersistFinishAction::DispatchNext { next, prior_error } = action1 else {
            panic!("有排队快照时应返回 DispatchNext");
        };
        assert!(prior_error.is_none());
        assert_eq!(next.revision, 3);
        assert_eq!(next.flush_target, Some(FlushTarget::CloseWindow));
        assert_eq!(next.snapshot, snap3);
        assert!(queue.is_busy());

        // 4. snap3 完成后队列收敛到 IdleSaved
        let action2 = queue.on_finish(Ok(()));
        match action2 {
            PersistFinishAction::IdleSaved {
                completed_revision,
                flush_target,
            } => {
                assert_eq!(completed_revision, 3);
                assert_eq!(flush_target, Some(FlushTarget::CloseWindow));
            }
            other => panic!("队列清空成功应返回 IdleSaved，实际为 {other:?}"),
        }
        assert!(!queue.is_busy());
    }

    #[test]
    fn external_config_changed_defers_while_persist_in_flight_and_failed_save_rolls_back() {
        let mut queue = ModelsPersistQueue::default();
        assert!(!should_defer_external_config_sync(queue.is_busy()));

        let snap1 = ModelConfigSettings {
            providers: vec![sample_provider(
                "openai",
                "OpenAI",
                ProviderProtocol::OpenAiCompatible,
            )],
            ..Default::default()
        };
        let mut snap2 = snap1.clone();
        snap2.providers.push(sample_provider(
            "deepseek",
            "DeepSeek",
            ProviderProtocol::OpenAiCompatible,
        ));

        assert!(queue.enqueue(snap1, 1, None).is_some());
        assert!(should_defer_external_config_sync(queue.is_busy()));
        assert!(queue.enqueue(snap2, 2, None).is_none());

        // Save #1 失败但仍有 snap2 排队：上报前一次错误并继续串行尝试 snap2
        let action_mid = queue.on_finish(Err("io error 1".to_string()));
        match action_mid {
            PersistFinishAction::DispatchNext { next, prior_error } => {
                assert_eq!(next.revision, 2);
                assert_eq!(prior_error.as_deref(), Some("io error 1"));
            }
            other => panic!("预期 DispatchNext，实际为 {other:?}"),
        }
        assert!(should_defer_external_config_sync(queue.is_busy()));

        // snap2 也失败且队列清空：触发 FailedRollback 回滚 ModelsPage 到 ConfigManager
        let action_end = queue.on_finish(Err("validation failed".to_string()));
        match action_end {
            PersistFinishAction::FailedRollback { error } => {
                assert_eq!(error, "validation failed");
            }
            other => panic!("预期 FailedRollback，实际为 {other:?}"),
        }
        assert!(!queue.is_busy());
        assert!(!should_defer_external_config_sync(queue.is_busy()));
    }

    #[test]
    fn reset_provider_url_preserves_pending_api_key_and_always_requests_input_resync() {
        let default_url = "https://api.deepseek.com/v1";

        // 场景 A：已持久化 base_url 恰好已是 default_url；用户同时修改了 base_url 与 api_key 后点恢复预设地址
        // 必须保留 api_key、将 base_url 恢复为 default_url、请求回填输入框并持久化
        let mut deepseek =
            sample_provider("deepseek", "DeepSeek", ProviderProtocol::OpenAiCompatible);
        deepseek.base_url = default_url.to_string();
        deepseek.api_key = "sk-old".to_string();
        let mut settings = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![deepseek],
        };
        let mut dirty_provider = Some("deepseek".to_string());

        let (should_persist, should_sync_inputs) = apply_reset_provider_url_with_pending_edits(
            &mut settings,
            &mut dirty_provider,
            Some("deepseek"),
            "deepseek",
            default_url,
            "https://wrong.example.com/v1",
            "sk-new",
        );
        assert!(should_persist);
        assert!(should_sync_inputs);
        assert_eq!(dirty_provider, None);
        assert_eq!(settings.providers[0].base_url, default_url);
        assert_eq!(settings.providers[0].api_key, "sk-new");

        // 场景 B：已持久化 base_url 为自定义地址；用户在输入框已改成 default_url 并同时改了 api_key，
        // 此时 apply_reset_provider_url 自身返回 false，但因吸收了新 api_key 仍必须持久化并同步输入框
        settings.providers[0].base_url = "https://custom.example.com/v1".to_string();
        settings.providers[0].api_key = "sk-old".to_string();
        dirty_provider = Some("deepseek".to_string());

        let (should_persist_b, should_sync_inputs_b) = apply_reset_provider_url_with_pending_edits(
            &mut settings,
            &mut dirty_provider,
            Some("deepseek"),
            "deepseek",
            default_url,
            default_url,
            "sk-new-2",
        );
        assert!(should_persist_b);
        assert!(should_sync_inputs_b);
        assert_eq!(settings.providers[0].base_url, default_url);
        assert_eq!(settings.providers[0].api_key, "sk-new-2");

        // 场景 C：无任何输入修改且已等于 default_url 时，仍应通知选中项同步输入框以防 UI 残留陈旧文本
        dirty_provider = None;
        let (should_persist_c, should_sync_inputs_c) = apply_reset_provider_url_with_pending_edits(
            &mut settings,
            &mut dirty_provider,
            Some("deepseek"),
            "deepseek",
            default_url,
            default_url,
            "sk-new-2",
        );
        assert!(!should_persist_c);
        assert!(should_sync_inputs_c);
    }

    #[test]
    fn failed_rollback_preserves_active_connection_debounce_for_both_divergent_and_reverted_inputs()
    {
        // 场景 A：写盘在途期间用户继续修改连接字段并启动防抖定时器；
        // 随后在途写盘失败触发 FailedRollback（且即使发生预序列化失败分支），
        // 绝不得递增 save_revision / debounce_revision 而静默取消防抖；
        // 定时器到期后若输入仍与回滚后的 ConfigManager 不同，必须正常冲刷落盘。
        let mut save_revision = 1u64;
        let mut debounce_revision = 0u64;
        let mut save_state = SaveIndicator::Saving;
        let mut deferred_external_sync = true;

        let scheduled_debounce_rev = schedule_debounce_revisions(
            &mut save_revision,
            &mut debounce_revision,
            &mut save_state,
        );
        assert_eq!(save_state, SaveIndicator::Saving);

        apply_failed_rollback_state(&mut save_state, &mut deferred_external_sync);
        assert_eq!(save_state, SaveIndicator::Idle);
        assert!(!deferred_external_sync);
        // 防抖修订号未受 FailedRollback 干扰，定时器到期仍匹配
        assert_eq!(debounce_revision, scheduled_debounce_rev);

        // 同样验证预序列化失败在队空与非队空下的状态收敛（且不干扰 debounce_revision）
        let mut sync_after_pre_err = false;
        let rollback_now = apply_pre_enqueue_serialization_error(
            false,
            false,
            &mut save_state,
            &mut sync_after_pre_err,
        );
        assert!(rollback_now);
        assert!(!sync_after_pre_err);
        assert_eq!(save_state, SaveIndicator::Idle);
        assert_eq!(debounce_revision, scheduled_debounce_rev);

        // 定时器醒来执行冲刷：输入与回滚后快照不同 -> 合并并触发保存
        let mut rolled_back_settings = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![sample_provider(
                "deepseek",
                "DeepSeek",
                ProviderProtocol::OpenAiCompatible,
            )],
        };
        let mut dirty_provider = Some("deepseek".to_string());
        let changed_divergent = merge_live_connection_inputs_into_provider(
            &mut rolled_back_settings,
            &mut dirty_provider,
            Some("deepseek"),
            "https://new-typed.example.com/v1",
            "sk-typed",
        );
        assert!(changed_divergent);
        assert_eq!(dirty_provider, None);
        assert_eq!(
            rolled_back_settings.providers[0].base_url,
            "https://new-typed.example.com/v1"
        );

        // 场景 B：用户在失败写盘在途期间恰好把输入框改回与 ConfigManager 原值一致；
        // FailedRollback 后防抖定时器同样不得被静默取消，否则 dirty_provider 会一直卡死为 Some。
        let mut dirty_reverted = Some("deepseek".to_string());
        rolled_back_settings.providers[0].base_url = "https://api.example.com/v1".to_string();
        rolled_back_settings.providers[0].api_key.clear();
        let changed_reverted = merge_live_connection_inputs_into_provider(
            &mut rolled_back_settings,
            &mut dirty_reverted,
            Some("deepseek"),
            "https://api.example.com/v1",
            "",
        );
        assert!(!changed_reverted);
        assert_eq!(dirty_reverted, None);
    }

    #[test]
    fn idle_saved_clears_saving_indicator_when_revision_advanced_without_new_write() {
        // 场景 1：在途写盘（completed_revision = 1）完成前，用户输入连接字段（推进 save_revision = 2），
        // 随后队列排空（IdleSaved），即使 save_revision != completed_revision，save_state 也必须从 Saving 收敛到 Idle，
        // 避免之后用户改回原值（!has_diff）时界面永久卡在「保存中...」。
        let mut save_revision = 1u64;
        let mut debounce_revision = 0u64;
        let mut save_state = SaveIndicator::Saving;
        let mut deferred_external_sync = false;

        let scheduled_debounce = schedule_debounce_revisions(
            &mut save_revision,
            &mut debounce_revision,
            &mut save_state,
        );
        assert_eq!(save_revision, 2);

        let (schedule_fadeout, apply_deferred, post_action) = resolve_idle_saved_transition(
            save_revision,
            1,
            &mut save_state,
            &mut deferred_external_sync,
            true,
            false,
            Some(FlushTarget::CloseWindow),
        );
        assert!(!schedule_fadeout);
        assert!(!apply_deferred);
        assert_eq!(post_action, PostFlushAction::StayOpen);
        assert_eq!(save_state, SaveIndicator::Idle);

        // 若用户此时撤销修改（!has_diff），cancel_debounce_revision 取消定时器，save_state 仍干净处于 Idle
        cancel_debounce_revision(&mut debounce_revision);
        assert_eq!(debounce_revision, scheduled_debounce + 1);
        assert_eq!(save_state, SaveIndicator::Idle);

        // 场景 2：在途写盘（completed_revision = 5）期间发生 pre-enqueue 序列化失败或 discard，
        // save_revision 已提前推进到 6 且 deferred_external_sync = true；
        // 当在途请求随后 IdleSaved(5) 完成时，必须把 Saving 恢复为 Idle 并通知执行延迟同步。
        let mut pre_err_state = SaveIndicator::Saved;
        let mut pre_err_deferred = false;
        let rollback_now_busy = apply_pre_enqueue_serialization_error(
            true,
            true,
            &mut pre_err_state,
            &mut pre_err_deferred,
        );
        assert!(!rollback_now_busy);
        assert_eq!(pre_err_state, SaveIndicator::Saving);
        assert!(pre_err_deferred);

        let (schedule_fadeout_2, apply_deferred_2, post_action_2) = resolve_idle_saved_transition(
            6,
            5,
            &mut pre_err_state,
            &mut pre_err_deferred,
            true,
            true,
            Some(FlushTarget::CloseWindow),
        );
        assert!(!schedule_fadeout_2);
        assert!(apply_deferred_2);
        assert!(!pre_err_deferred);
        assert_eq!(post_action_2, PostFlushAction::StayOpen);
        assert_eq!(pre_err_state, SaveIndicator::Idle);

        // 场景 3（正例对照）：修订号一致且无未保存编辑时，正常进入 Saved 并响应 CloseWindow。
        let mut normal_state = SaveIndicator::Saving;
        let mut normal_deferred = false;
        let (schedule_fadeout_3, apply_deferred_3, post_action_3) = resolve_idle_saved_transition(
            7,
            7,
            &mut normal_state,
            &mut normal_deferred,
            true,
            true,
            Some(FlushTarget::CloseWindow),
        );
        assert!(schedule_fadeout_3);
        assert!(!apply_deferred_3);
        assert_eq!(post_action_3, PostFlushAction::HideWindow);
        assert_eq!(normal_state, SaveIndicator::Saved);
    }
}
