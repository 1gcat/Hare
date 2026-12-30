//! 通用 Schema 表单编辑器状态、字段同步与搜索管道主从外壳状态管理。

mod render;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::channel::oneshot;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::color_picker::{ColorPickerEvent, ColorPickerState};
use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, Hsla, Image, IntoElement, KeyDownEvent,
    ParentElement as _, PathPromptOptions, Render, ScrollHandle, SharedString, Styled as _,
    Subscription, Window, div,
};
use hare_core::core::config::models::{ComponentInfo, ComponentSchema};
use hare_core::core::config::{APPEARANCE_CONFIG_ID, WINDOW_BEHAVIOR_CONFIG_ID};
use hare_core::core::host::Host as _;
use hare_core::runtime;
use hare_core::state::app_state::AppState;
use hare_plugin_api::config::{
    ComponentType, DataActionBinding, DetailActionDef, EffectActionBinding, FieldAction,
    FieldUiMetadata, ModelPickerFilter, PathMode, SchemaKind, SchemaNode, SettingsContribution,
    WidgetHint,
};
use hare_plugin_api::services::model::ModelService as _;
use serde_json::{Value, json};

use crate::hotkey::{RecordedHotkeyOutcome, record_hotkey_keystroke};
use crate::image_cache::BoundedImageRegistry;
use crate::search::{decode_icon, decode_image_bytes};
use crate::theme;

use super::chrome::{SAVED_INDICATOR_TTL_MS, SaveIndicator};
use super::model_picker::{
    ModelPickerItem, ModelPickerLabels, ModelSelectionHealth, build_model_picker_items,
};
use super::schema::{self, FieldPath, Segment};
use super::shell::{
    FlushTarget, Page, PendingNavigation, PostFlushAction, SettingsShell, SettingsSubView,
    SettingsToastTag, SubViewEscapeEffect, SubViewGuardState, resolve_post_flush_action, tr,
};

/// 从插件管理页打开原生 schema 设置页时的归属范围（内置插件或无脚本第三方插件）。
#[derive(Debug, Clone)]
pub(in crate::settings) struct PluginComponentScope {
    /// 所属插件 id。
    pub(in crate::settings) plugin_id: String,
    /// 插件显示名。
    pub(in crate::settings) name: String,
    /// 该插件展示在页签中的组件 id 列表。
    pub(in crate::settings) component_ids: Vec<String>,
}

/// 正在录制的快捷键字段上下文（仅限 `ComponentForm` 内部使用）。
#[derive(Debug, Clone)]
struct HotkeyRecording {
    /// 字段路径。
    path: FieldPath,
    /// 是否要求至少一个修饰键。
    require_modifier: bool,
    /// 用户按下不含修饰键的普通键后，是否在控件下方展示内联修饰键要求提示。
    need_modifier_hint: bool,
}

/// 字段动作执行模式（仅限 `settings::form` 模块使用）。
#[derive(Debug, Clone)]
pub(super) enum ActionMode {
    /// 普通字段动作，结果写回字段。
    Apply,
    /// data action，结果作为 select 选项。
    Options,
    /// 搜索表格，结果作为候选项列表。
    Search(String),
}

/// 主从详情条目覆盖写入目标（仅限 `settings::form` 模块使用）。
#[derive(Debug, Clone)]
pub(super) struct DetailOverrideTarget {
    /// 覆盖数组兄弟字段名（如 `overrides`）。
    pub(super) target_field: String,
    /// 覆盖条目匹配字段名（如 `url`）。
    pub(super) match_key: String,
    /// 条目原始键值（如具体书签 URL）。
    pub(super) item_key: String,
}

/// 主从详情条目「编辑覆盖」弹窗打开参数（仅限 `settings::form` 模块使用）。
#[derive(Debug, Clone)]
pub(super) struct DetailOverrideDialogInput {
    /// 写入目标字段与匹配键定位。
    pub(super) target: DetailOverrideTarget,
    /// 条目原始标题。
    pub(super) original_title: String,
    /// 当前是否已排除。
    pub(super) excluded: bool,
    /// 当前自定义标题（空串表示沿用原始标题）。
    pub(super) custom_title: String,
}

/// 搜索表格条目来源（仅限 `settings::form` 模块使用）。
#[derive(Clone)]
pub(super) struct SearchTarget {
    /// data action 绑定。
    pub(super) binding: DataActionBinding,
    /// 条目 schema。
    pub(super) item_schema: SchemaNode,
    /// 最大条目数。
    pub(super) max_items: Option<usize>,
}

/// 字段动作执行后展示在控件下方的结构化内联诊断反馈。
///
/// 仅在 `ComponentForm` 与 `form/render.rs` 间使用，随组件切换清空，不写入配置草稿。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActionFeedback {
    /// 动作执行是否成功；`false` 时以错误样式展示。
    pub(super) success: bool,
    /// 摘要信息，可为空串（当 `details` 非空时）。
    pub(super) message: String,
    /// 分行展示的诊断明细，无明细时为空列表。
    pub(super) details: Vec<String>,
}

/// 通用下拉选择器的选项条目：承载持久化值、主标签与可选次要标识。
///
/// 仅限设置表单内部使用，供 `SelectState<SearchableVec<SelectOptionItem>>` 渲染与检索。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SelectOptionItem {
    /// 写入设置草稿的实际值（如全局模型 id `openai/Index-Translate-35B-A3B`）。
    value: String,
    /// 面向用户展示的主标签文本。
    label: String,
    /// 可选次要标识（动态模型下拉时用于展示提供方或全局 id，区分同名模型）。
    detail: Option<String>,
}

impl SelectItem for SelectOptionItem {
    type Value = String;

    fn title(&self) -> SharedString {
        match &self.detail {
            Some(detail) => format!("{} ({detail})", self.label).into(),
            None => self.label.clone().into(),
        }
    }

    fn render(&self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(detail) = &self.detail else {
            return div()
                .truncate()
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

/// 单步数组条目删除撤销快照（仅限 `settings::form` 内部与单元测试使用）。
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DeletedArrayItem {
    /// 被删除条目所属组件 ID（切换组件或跨组件时拒绝撤销）。
    pub(super) component_id: String,
    /// 被删除条目所在的数组字段路径。
    pub(super) path: FieldPath,
    /// 删除前条目在数组中的原始下标。
    pub(super) index: usize,
    /// 被删除条目的原始 JSON 值。
    pub(super) value: Value,
}

/// 编辑提交节奏：区分离散控件的零延迟立即写盘与文本输入的防抖写盘。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EditCommitCadence {
    /// 离散控件（开关、下拉、选色、字体、模型、快捷键、路径/图片、动作回写）：立即入队保存。
    Instant,
    /// 文本、数值或颜色手工输入：延迟指定毫秒数防抖保存。
    Debounced(u64),
}

/// 字段输入类型（仅限 `settings::form` 模块使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TextKind {
    /// 普通文本。
    Text,
    /// 浮点数（`nullable` 为 `true` 时允许空输入写回 `Value::Null`）。
    Number {
        /// 是否允许空文本清除为 `Value::Null`。
        nullable: bool,
    },
    /// 整数（`nullable` 为 `true` 时允许空输入写回 `Value::Null`）。
    Integer {
        /// 是否允许空文本清除为 `Value::Null`。
        nullable: bool,
    },
    /// CSS 颜色文本（手工输入与调色盘双向同步）。
    Color,
}

/// 数值字段按 Schema 元数据自动分派的控件形态（仅限 `settings::form` 使用）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum NumericControlKind {
    /// 非空、有界且步数不超过 200 的数值字段，渲染为 `Slider` + 右侧等宽读数。
    Slider {
        /// 最小值。
        min: f64,
        /// 最大值。
        max: f64,
        /// 步长（正有限值）。
        step: f64,
        /// 是否为整数 Schema 字段。
        is_integer: bool,
    },
    /// 无界、可空或跨度过宽的数值字段，渲染为原生 `NumberInput` 步进输入框。
    Stepper {
        /// 可选最小值。
        min: Option<f64>,
        /// 可选最大值。
        max: Option<f64>,
        /// 步长（正有限值）。
        step: f64,
        /// 是否为整数 Schema 字段。
        is_integer: bool,
    },
}

/// 传递给原生 `NumberInput` 底层 `InputState` 的可选数值约束参数。
#[derive(Debug, Clone, Copy)]
struct NumericInputBounds {
    /// 可选最小值。
    min: Option<f64>,
    /// 可选最大值。
    max: Option<f64>,
    /// 步进值。
    step: f64,
}

/// 传递给 `SliderState` 构造与事件对齐的数值约束参数。
#[derive(Debug, Clone, Copy)]
struct SliderBounds {
    /// 最小值。
    min: f64,
    /// 最大值。
    max: f64,
    /// 步长（正有限值）。
    step: f64,
    /// 是否写回 JSON 整数。
    is_integer: bool,
}

/// 单组件启用状态切换串行槽位（单在途写盘 + 最新目标值合并）。
///
/// 仅限 `ComponentEnabledQueue` 内部使用，确保同一组件的快速连点按序落盘并收敛至最终用户操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ComponentEnabledSlot {
    /// 当前正在后台 `set_enabled_async` 执行中的目标启用态。
    in_flight: bool,
    /// 在途期间新到达的最新目标启用态（后写覆写前写）；无排队时为 `None`。
    pending: Option<bool>,
}

/// 单次 `set_enabled_async` 完成后串行队列返回的下一步动作。
///
/// 仅限 `settings::form` 内部与单元测试使用。
#[derive(Debug, PartialEq, Eq)]
enum EnabledFinishAction {
    /// 在途期间仍有新目标值排队：立即串行派发下一条 `set_enabled_async`。
    DispatchNext {
        /// 排队合并后的最新目标启用态。
        next_enabled: bool,
        /// 前序已完成请求若失败则携带其错误信息用于弹错提示（回滚推迟到队列收敛后）。
        prior_error: Option<String>,
    },
    /// 队列已清空且最后一次写盘成功。
    IdleSucceeded,
    /// 队列已清空且最后一次写盘失败，需要按后端权威状态回滚并弹错提示。
    IdleFailed {
        /// 失败原因文本。
        error: String,
    },
}

/// 按组件粒度隔离的启用状态串行持久化队列（每组件最多 1 个在途写盘 + 1 个合并槽）。
///
/// 仅限 `ComponentForm` 内部使用，避免在 UI 线程同步阻塞写盘或后台并发乱序覆盖。
#[derive(Debug, Default)]
struct ComponentEnabledQueue {
    /// 按 `component_id` 索引的在途与排队槽位。
    slots: HashMap<String, ComponentEnabledSlot>,
}

impl ComponentEnabledQueue {
    /// 入队一次启用状态切换；若该组件当前空闲则占槽并返回 `true`（立即派发），否则合并覆写 `pending` 并返回 `false`。
    ///
    /// 参数：`component_id` - 组件 ID；`enabled` - 目标启用状态。
    /// 返回：`true` 表示调用方应立即派发异步写盘，`false` 表示已合并进排队槽。
    fn enqueue(&mut self, component_id: &str, enabled: bool) -> bool {
        if let Some(slot) = self.slots.get_mut(component_id) {
            slot.pending = Some(enabled);
            return false;
        }
        self.slots.insert(
            component_id.to_string(),
            ComponentEnabledSlot {
                in_flight: enabled,
                pending: None,
            },
        );
        true
    }

    /// 在途 `set_enabled_async` 完成后推进该组件队列状态，返回下一步串行派发或收敛/回滚动作。
    ///
    /// 参数：`component_id` - 组件 ID；`result` - 本次异步写盘结果。
    /// 返回：`EnabledFinishAction`。
    fn on_finish(&mut self, component_id: &str, result: Result<(), String>) -> EnabledFinishAction {
        if let Some(slot) = self.slots.get_mut(component_id) {
            if let Some(next_enabled) = slot.pending.take() {
                slot.in_flight = next_enabled;
                return EnabledFinishAction::DispatchNext {
                    next_enabled,
                    prior_error: result.err(),
                };
            }
            self.slots.remove(component_id);
        }
        match result {
            Ok(()) => EnabledFinishAction::IdleSucceeded,
            Err(error) => EnabledFinishAction::IdleFailed { error },
        }
    }

    /// 读取指定组件当前尚未收敛的乐观目标启用态（有排队值优先取排队值，否则取在途值）。
    ///
    /// 参数：`component_id` - 组件 ID。
    /// 返回：组件在队列中时返回 `Some(目标启用态)`，空闲返回 `None`。
    fn desired_enabled(&self, component_id: &str) -> Option<bool> {
        self.slots
            .get(component_id)
            .map(|slot| slot.pending.unwrap_or(slot.in_flight))
    }

    /// 在从 `ConfigManager` 全量刷新组件列表后，重放其余仍在途组件的乐观启用态以防界面闪烁。
    ///
    /// 参数：`components` - 从后端刚读取的可变组件列表。
    fn apply_optimistic(&self, components: &mut [ComponentInfo]) {
        if self.slots.is_empty() {
            return;
        }
        for item in components {
            if let Some(desired) = self.desired_enabled(&item.component_id) {
                item.enabled = desired;
            }
        }
    }
}

/// 组件表单串行持久化队列中的单条写盘请求。
///
/// 仅限 `settings::form` 内部使用，绑定目标组件、剥离瞬态字段后的快照、单调递增修订号及可选冲刷目标。
#[derive(Debug, Clone)]
struct QueuedFormSaveRequest {
    /// 目标组件 ID。
    component_id: String,
    /// 剥离 transient 字段后待写入 `ConfigManager` 的配置快照。
    values: Value,
    /// 组件配置契约快照（供保存完成后重新剥离草稿 transient 字段校验脏态）。
    contribution: SettingsContribution,
    /// 是否属于 `CommitPolicy::ImmediateAllowed` 即时保存组件。
    is_immediate: bool,
    /// 单调递增保存修订号（由 `ComponentForm::save_revision` 分配）。
    save_revision: u64,
    /// 发起本次保存时的表单加载代际（`load_component` / `reset` / `discard` 时递增）。
    load_epoch: u64,
    /// 发起本次保存时对应的最近编辑字段路径（供异步失败回滚时精准归因与局部恢复，避免读取后续可变状态）。
    edited_path: Option<FieldPath>,
    /// 若由关窗/退出子页冲刷发起，携带 `(目标, 发起时 immediate_revision)`；普通保存为 `None`。
    flush: Option<(FlushTarget, u64)>,
}

/// 单组件表单串行保存槽位（单在途请求 + 最新快照合并槽 + 最近成功值追踪）。
///
/// 仅限 `FormPersistQueue` 内部使用。
#[derive(Debug)]
struct FormPersistSlot {
    /// 当前正在后台 `apply_settings` 执行中的请求。
    in_flight: QueuedFormSaveRequest,
    /// 在途期间新到达的最新待写盘请求（后写覆写前写）；空闲时为 `None`。
    pending: Option<QueuedFormSaveRequest>,
    /// 本轮连续串行写盘期间前序已成功落盘的快照（供后续合并请求失败时避免陈旧回滚）。
    last_succeeded_values: Option<Value>,
}

/// 单次后台 `apply_settings` 完成后组件表单串行队列返回的下一步动作。
///
/// 仅限 `settings::form` 内部与单元测试使用。
#[derive(Debug)]
enum FormPersistFinishAction {
    /// 在途期间仍有更新快照排队：立即按顺序发出合并后的下一条写盘请求。
    DispatchNext {
        /// 刚刚完成的前一次请求。
        completed: QueuedFormSaveRequest,
        /// 排队合并后的最新待写盘请求。
        next: QueuedFormSaveRequest,
        /// 前序已完成请求若失败则携带错误信息用于弹错提示。
        prior_error: Option<String>,
    },
    /// 队列已清空且最后一次写盘成功。
    IdleSucceeded {
        /// 本次成功完成的请求快照。
        completed: QueuedFormSaveRequest,
    },
    /// 队列已清空且最后一次写盘失败。
    IdleFailed {
        /// 本次失败的请求快照。
        completed: QueuedFormSaveRequest,
        /// 失败原因文本。
        error: String,
        /// 若同一批次前序写盘曾成功落盘，携带其准确已保存值以免 `saved` 停留在过旧快照。
        last_succeeded_values: Option<Value>,
    },
    /// 队列中无匹配在途记录（防御性兜底）。
    Unexpected,
}

/// 按组件粒度隔离的表单串行持久化队列（每组件单在途 + 最新快照合并槽 + 最新修订号索引）。
///
/// 仅限 `ComponentForm` 内部使用，镜像 `ModelsPersistQueue` 模式：保证任意时刻同一组件最多
/// 只有 1 个 `apply_settings` 任务在后台执行，消除连续即时保存/手动保存竞态乱序。
#[derive(Debug, Default)]
struct FormPersistQueue {
    /// 按 `component_id` 索引的活跃保存槽位。
    slots: HashMap<String, FormPersistSlot>,
    /// 按 `component_id` 记录最近一次入队的单调递增 `save_revision`。
    latest_revisions: HashMap<String, u64>,
}

impl FormPersistQueue {
    /// 指定组件当前是否存在在途或排队待发的写盘请求。
    ///
    /// 参数：`component_id` - 组件 ID。
    /// 返回：存在在途或排队请求返回 `true`，否则返回 `false`。
    fn is_busy(&self, component_id: &str) -> bool {
        self.slots.contains_key(component_id)
    }

    /// 读取指定组件最近一次入队的 `save_revision`。
    ///
    /// 参数：`component_id` - 组件 ID。
    /// 返回：最近入队修订号；从未保存过返回 `None`。
    fn latest_revision(&self, component_id: &str) -> Option<u64> {
        self.latest_revisions.get(component_id).copied()
    }

    /// 丢弃指定组件尚未发出的排队快照（保留已在途请求确保其回调成对收敛）。
    ///
    /// 参数：`component_id` - 组件 ID。
    fn cancel_pending(&mut self, component_id: &str) {
        if let Some(slot) = self.slots.get_mut(component_id) {
            slot.pending = None;
        }
    }

    /// 入队一条写盘请求；该组件空闲时占槽并返回请求用于立即派发，忙碌时覆写 `pending` 槽并返回 `None`。
    ///
    /// 参数：`req` - 待入队的保存请求。
    /// 返回：空闲时返回 `Some(req)` 立即派发；忙碌时返回 `None`。
    fn enqueue(&mut self, req: QueuedFormSaveRequest) -> Option<QueuedFormSaveRequest> {
        let component_id = req.component_id.clone();
        self.latest_revisions
            .insert(component_id.clone(), req.save_revision);
        if let Some(slot) = self.slots.get_mut(&component_id) {
            slot.pending = Some(req);
            return None;
        }
        let to_dispatch = req.clone();
        self.slots.insert(
            component_id,
            FormPersistSlot {
                in_flight: req,
                pending: None,
                last_succeeded_values: None,
            },
        );
        Some(to_dispatch)
    }

    /// 在途写盘任务结束时推进该组件队列状态，返回下一步串行派发、空闲成功或空闲失败动作。
    ///
    /// 参数：`component_id` - 组件 ID；`result` - 本次后台 `apply_settings` 执行结果。
    /// 返回：`FormPersistFinishAction`。
    fn on_finish(
        &mut self,
        component_id: &str,
        result: Result<(), String>,
    ) -> FormPersistFinishAction {
        let Some(slot) = self.slots.get_mut(component_id) else {
            return FormPersistFinishAction::Unexpected;
        };
        if let Some(next) = slot.pending.take() {
            let completed = std::mem::replace(&mut slot.in_flight, next.clone());
            if result.is_ok() {
                slot.last_succeeded_values = Some(completed.values.clone());
            }
            return FormPersistFinishAction::DispatchNext {
                completed,
                next,
                prior_error: result.err(),
            };
        }
        let Some(slot) = self.slots.remove(component_id) else {
            return FormPersistFinishAction::Unexpected;
        };
        match result {
            Ok(()) => FormPersistFinishAction::IdleSucceeded {
                completed: slot.in_flight,
            },
            Err(error) => FormPersistFinishAction::IdleFailed {
                completed: slot.in_flight,
                error,
                last_succeeded_values: slot.last_succeeded_values,
            },
        }
    }
}

/// 字段定位跳转目标解析结果（仅限 `settings` 模块内部使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RevealTarget {
    /// 目标字段当前可见，直接定位并高亮该字段。
    Direct {
        /// 目标字段键（顶层键或 `父key.子key`）。
        field_key: String,
    },
    /// 目标字段当前受 `visible_when` 条件隐藏，改为定位到控制字段并提示原因。
    Controller {
        /// 控制可见性的同级字段键。
        field_key: String,
        /// 被隐藏的目标字段标签（原始 i18n key 或显示文本）。
        hidden_label: String,
    },
}

/// 通用 Schema 表单编辑器状态与搜索管道主从外壳状态（仅限 `settings` 模块使用）。
pub(in crate::settings) struct ComponentForm {
    /// 内核状态引用（供加载配置、动作执行、即时保存落盘与弃稿重载使用）。
    state: Arc<AppState>,
    /// 搜索管道当前选中的分组键（如 `"DataSource"`）。
    pub(in crate::settings) pipeline_group: String,
    /// 当前选中的可配置组件 id。
    pub(in crate::settings) selected_component: Option<String>,
    /// 当前组件的 schema 描述；未选中时为 `None`。
    pub(in crate::settings) schema: Option<ComponentSchema>,
    /// 本地编辑草稿 JSON。
    pub(in crate::settings) draft: Value,
    /// 最近一次已保存或加载的配置快照 JSON。
    pub(in crate::settings) saved: Value,
    /// 当前通过全局搜索或 AI 引用跳转定位高亮的字段键（顶层键或 `父key.子key`）。
    pub(in crate::settings) revealed_field: Option<String>,
    /// 字段定位高光自动消隐定时器修订号（防止旧定时器误清除新一轮高亮）。
    pub(in crate::settings) reveal_revision: u64,
    /// 是否需要在下次渲染时将 `revealed_field` 滚入视口。
    pub(super) pending_reveal_scroll: bool,
    /// 表单滚动容器句柄（用于定位滚动到目标字段）。
    pub(in crate::settings) scroll_handle: ScrollHandle,
    /// 从插件管理页进入原生 schema 设置时的所属插件上下文。
    pub(in crate::settings) plugin_component_scope: Option<PluginComponentScope>,
    /// 字段文本输入框缓存（按字段路径键索引）。
    pub(in crate::settings) inputs: HashMap<String, Entity<InputState>>,
    /// 有界数值字段滑块状态缓存（按字段路径键索引）。
    pub(super) sliders: HashMap<String, Entity<SliderState>>,
    /// 颜色字段调色盘状态缓存。
    pub(super) color_pickers: HashMap<String, Entity<ColorPickerState>>,
    /// 手工输入处于非法格式状态的字段路径键及其内联错误文案 i18n key（覆盖颜色、浮点数与整数）。
    pub(super) invalid_fields: HashMap<String, &'static str>,
    /// 搜索表格查询输入框缓存。
    pub(super) search_inputs: HashMap<String, Entity<InputState>>,
    /// 数据动作拉取的动态下拉选项缓存。
    pub(in crate::settings) data_options: HashMap<String, Vec<(String, String)>>,
    /// 已尝试拉取选项的字段路径键，失败后不自动重试。
    pub(in crate::settings) data_options_attempted: HashSet<String>,
    /// 搜索表格动作结果缓存。
    pub(super) search_results: HashMap<String, Vec<Value>>,
    /// 对象数组主从视图当前选中的条目下标。
    pub(super) array_selected: HashMap<String, usize>,
    /// 主从数组 `detail_action` 预览过滤输入框缓存（按数组路径键索引）。
    pub(super) detail_search_inputs: HashMap<String, Entity<InputState>>,
    /// 主从数组 `detail_action` 拉取的预览条目缓存，键为 `(数组路径键, 参数值)`。
    pub(super) detail_previews: HashMap<(String, String), Vec<Value>>,
    /// 主从数组 `detail_action` 正在加载的键集合，键为 `(数组路径键, 参数值)`。
    pub(super) detail_loading: HashSet<(String, String)>,
    /// 主从数组 `detail_action` 最近一次加载失败的错误文案，键为 `(数组路径键, 参数值)`。
    pub(super) detail_errors: HashMap<(String, String), String>,
    /// 标签数组的新增输入框缓存。
    pub(super) tag_inputs: HashMap<String, Entity<InputState>>,
    /// 正在执行动作的字段路径键集合。
    pub(super) action_loading: HashSet<String>,
    /// 字段动作最近一次执行的结构化内联诊断反馈（切换组件时清空）。
    pub(super) action_feedback: HashMap<String, ActionFeedback>,
    /// 按字体来源 `(component_id, action)` 缓存的系统字体列表。
    pub(super) fonts: HashMap<(String, String), Vec<String>>,
    /// 已尝试加载字体的来源 `(component_id, action)`。
    pub(super) fonts_attempted: HashSet<(String, String)>,
    /// 字体加载失败的来源 `(component_id, action)` 及详细错误文本。
    pub(super) font_errors: HashMap<(String, String), String>,
    /// 字体下拉选择器缓存。
    pub(super) font_selects: HashMap<String, Entity<SelectState<SearchableVec<String>>>>,
    /// 通用下拉选择器（动态选项与长枚举字段复用）。
    pub(super) select_states: HashMap<String, Entity<SelectState<SearchableVec<SelectOptionItem>>>>,
    /// 原生模型池下拉选择器缓存（供 `WidgetHint::Model` 字段使用）。
    pub(super) model_selects: HashMap<String, Entity<SelectState<SearchableVec<ModelPickerItem>>>>,
    /// 原生模型池下拉选择器的字段路径与过滤条件索引（供模型池变更时就地刷新）。
    pub(super) model_select_filters: HashMap<String, (FieldPath, ModelPickerFilter)>,
    /// 原生模型池下拉选择器当前选值的健康状态缓存（与 `model_selects` 同步创建、更新和清理，避免每帧重查模型池）。
    pub(super) model_select_health: HashMap<String, ModelSelectionHealth>,
    /// 已解码的图片预览缓存。
    pub(super) images: HashMap<String, Arc<Image>>,
    /// 正在加载的图片预览路径键集合。
    pub(super) image_loading: HashSet<String>,
    /// 已尝试加载的图片路径键集合。
    pub(super) image_attempted: HashSet<String>,
    /// 图片预览加载失败的字段路径键及详细错误文本。
    pub(super) image_errors: HashMap<String, String>,
    /// 正在录制的快捷键字段上下文。
    hotkey_recording: Option<HotkeyRecording>,
    /// 字段输入框/选择器的订阅句柄（切换组件或重建数组时清理）。
    pub(super) field_subscriptions: Vec<Subscription>,
    /// 是否存在未提交至已保存快照的修改。
    pub(in crate::settings) dirty: bool,
    /// 尚未填入非空内容的空白数组占位项索引（键为 `path_id(path)` -> 草稿中的占位下标）。
    pub(super) pending_new_array_items: HashMap<String, usize>,
    /// 最近一次被删除的数组条目单步撤销快照（切换组件、重置或继续编辑同一数组时清空）。
    pub(super) last_deleted_array_item: Option<DeletedArrayItem>,
    /// 即时保存防抖递增修订号（用于丢弃过时防抖和刷新后校验一致性）。
    pub(in crate::settings) immediate_revision: u64,
    /// 当前组件顶栏静默保存状态指示器。
    pub(super) save_state: SaveIndicator,
    /// 「已保存」轻提示自动消隐定时器修订号（防止旧定时器误清除新一轮保存提示）。
    saved_fade_revision: u64,
    /// 最近一次被用户编辑的字段路径（用于在即时保存失败时把后端错误就近挂回对应字段）。
    pub(super) last_edited_path: Option<FieldPath>,
    /// 最近一次即时保存被后端拒绝时记录的 `(字段路径, 错误文本)`，在下次编辑或重载时清除。
    pub(super) last_backend_error: Option<(FieldPath, String)>,
    /// 表单异步保存单调递增修订号（配合 `persist_queue` 防止陈旧写盘回调覆盖状态）。
    save_revision: u64,
    /// 当前组件表单加载代际（切换组件、弃稿重载或重置时递增，隔离旧组件在途保存回调）。
    load_epoch: u64,
    /// 按组件粒度的表单串行持久化队列（单在途 + 最新快照合并槽）。
    persist_queue: FormPersistQueue,
    /// 按组件粒度的启用状态切换串行队列（单在途 + 最新目标值合并槽）。
    enabled_queue: ComponentEnabledQueue,
    /// 外观设置页实时预览当前是否处于深色模式（与配色分组可见性联动）。
    pub(in crate::settings) appearance_preview_dark: bool,
    /// 外观设置页底部「尺寸与字体」细粒度分组是否处于展开态（默认折叠，搜索跳转自动展开）。
    pub(in crate::settings) appearance_advanced_expanded: bool,
}

impl ComponentForm {
    /// 构造通用 Schema 表单编辑器状态。
    ///
    /// 参数：`state` - 应用内核状态。
    /// 返回：初始化完成的 `ComponentForm`。
    pub(in crate::settings) fn new(state: Arc<AppState>) -> Self {
        Self {
            state,
            pipeline_group: "DataSource".to_string(),
            selected_component: None,
            schema: None,
            draft: json!({}),
            saved: json!({}),
            revealed_field: None,
            reveal_revision: 0,
            pending_reveal_scroll: false,
            scroll_handle: ScrollHandle::new(),
            plugin_component_scope: None,
            inputs: HashMap::new(),
            sliders: HashMap::new(),
            color_pickers: HashMap::new(),
            invalid_fields: HashMap::new(),
            search_inputs: HashMap::new(),
            data_options: HashMap::new(),
            data_options_attempted: HashSet::new(),
            search_results: HashMap::new(),
            array_selected: HashMap::new(),
            detail_search_inputs: HashMap::new(),
            detail_previews: HashMap::new(),
            detail_loading: HashSet::new(),
            detail_errors: HashMap::new(),
            tag_inputs: HashMap::new(),
            action_loading: HashSet::new(),
            action_feedback: HashMap::new(),
            fonts: HashMap::new(),
            fonts_attempted: HashSet::new(),
            font_errors: HashMap::new(),
            font_selects: HashMap::new(),
            select_states: HashMap::new(),
            model_selects: HashMap::new(),
            model_select_filters: HashMap::new(),
            model_select_health: HashMap::new(),
            images: HashMap::new(),
            image_loading: HashSet::new(),
            image_attempted: HashSet::new(),
            image_errors: HashMap::new(),
            hotkey_recording: None,
            field_subscriptions: Vec::new(),
            dirty: false,
            pending_new_array_items: HashMap::new(),
            last_deleted_array_item: None,
            immediate_revision: 0,
            save_state: SaveIndicator::Idle,
            saved_fade_revision: 0,
            last_edited_path: None,
            last_backend_error: None,
            save_revision: 0,
            load_epoch: 0,
            persist_queue: FormPersistQueue::default(),
            enabled_queue: ComponentEnabledQueue::default(),
            appearance_preview_dark: false,
            appearance_advanced_expanded: false,
        }
    }

    /// 静默取消当前快捷键录制；若此前确实处于录制状态返回 `true`。
    pub(in crate::settings) fn cancel_hotkey_recording(&mut self) -> bool {
        self.hotkey_recording.take().is_some()
    }

    /// 当前是否正在录制某个快捷键字段。
    pub(in crate::settings) fn is_hotkey_recording(&self) -> bool {
        self.hotkey_recording.is_some()
    }

    /// 判断当前已加载组件是否声明了 `CommitPolicy::ImmediateAllowed`。
    pub(in crate::settings) fn is_current_component_immediate(&self) -> bool {
        self.schema
            .as_ref()
            .is_some_and(|schema| schema::is_immediate(&schema.contribution))
    }

    /// 判断当前是否有任一颜色选择器弹层处于打开状态。
    pub(super) fn has_open_color_picker(&self, cx: &App) -> bool {
        self.color_pickers
            .values()
            .any(|picker| picker.read(cx).is_open())
    }

    /// 收起所有仍打开的颜色选择器弹层（例如焦点游离出 `PopoverContent` 时兜底关闭）。
    pub(in crate::settings) fn dismiss_open_color_pickers(
        &mut self,
        cx: &mut Context<SettingsShell>,
    ) -> bool {
        let mut dismissed = false;
        for picker in self.color_pickers.values() {
            if picker.read(cx).is_open() {
                picker.update(cx, |state, cx| state.set_open(false, cx));
                dismissed = true;
            }
        }
        if dismissed {
            cx.notify();
        }
        dismissed
    }

    /// 判断指定组件是否存在尚未收敛的在途或排队异步保存任务。
    ///
    /// 参数：`component_id` - 组件 ID。
    /// 返回：存在在途或排队保存任务返回 `true`，否则返回 `false`。
    pub(in crate::settings) fn is_save_in_flight(&self, component_id: &str) -> bool {
        self.persist_queue.is_busy(component_id)
    }

    /// 将当前在途或排队的组件启用状态乐观值重放到刷新后的组件列表，避免外部事件引发开关回弹闪烁。
    ///
    /// 参数：`components` - 刚从 `ConfigManager` 读取的组件列表。
    pub(in crate::settings) fn apply_optimistic_enabled(&self, components: &mut [ComponentInfo]) {
        self.enabled_queue.apply_optimistic(components);
    }

    /// 清空所有持有 `field_subscriptions` 订阅的输入与选择器实体缓存及其订阅句柄。
    ///
    /// 在切换组件、增删数组条目或重置编辑态时统一调用，防止清理订阅后残留失去事件监听的孤儿控件。
    pub(super) fn clear_subscribed_widgets(&mut self) {
        self.inputs.clear();
        self.sliders.clear();
        self.color_pickers.clear();
        self.invalid_fields.clear();
        self.detail_search_inputs.clear();
        self.font_selects.clear();
        self.select_states.clear();
        self.model_selects.clear();
        self.model_select_filters.clear();
        self.model_select_health.clear();
        self.field_subscriptions.clear();
    }

    /// 清空当前组件表单关联的草稿、输入控件缓存、图片槽位与非法颜色标记（不改变页面与导航归属）。
    pub(in crate::settings) fn clear_editor_state(&mut self, cx: &mut App) {
        self.hotkey_recording = None;
        self.draft = json!({});
        self.saved = json!({});
        self.clear_subscribed_widgets();
        self.search_inputs.clear();
        self.tag_inputs.clear();
        self.data_options.clear();
        self.data_options_attempted.clear();
        self.search_results.clear();
        self.detail_previews.clear();
        self.detail_loading.clear();
        self.detail_errors.clear();
        self.action_loading.clear();
        self.action_feedback.clear();
        self.fonts.clear();
        self.fonts_attempted.clear();
        self.font_errors.clear();
        self.images.clear();
        BoundedImageRegistry::release_slots_with_prefix("settings:form:", cx);
        self.image_loading.clear();
        self.image_attempted.clear();
        self.image_errors.clear();
        self.dirty = false;
        self.pending_new_array_items.clear();
        self.last_deleted_array_item = None;
        self.save_state = SaveIndicator::Idle;
        self.saved_fade_revision = self.saved_fade_revision.wrapping_add(1);
        self.last_edited_path = None;
        self.last_backend_error = None;
        self.revealed_field = None;
        self.reveal_revision = self.reveal_revision.wrapping_add(1);
        self.pending_reveal_scroll = false;
    }

    /// 清空插件原生 schema 子页上下文与表单编辑态。
    pub(in crate::settings) fn clear_plugin_subpage_state(&mut self, cx: &mut App) {
        self.load_epoch = self.load_epoch.wrapping_add(1);
        self.plugin_component_scope = None;
        self.selected_component = None;
        self.schema = None;
        self.clear_editor_state(cx);
    }

    /// 选择组件后重新加载 schema、配置值并预创建所有输入控件；切换至不同组件时将滚动位置归零。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与 `SettingsShell` 视图上下文。
    pub(in crate::settings) fn load_component(
        &mut self,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        self.immediate_revision = self.immediate_revision.wrapping_add(1);
        self.load_epoch = self.load_epoch.wrapping_add(1);
        let Some(component_id) = self.selected_component.clone() else {
            return;
        };
        let switching_component = self
            .schema
            .as_ref()
            .map(|schema| schema.component_id.as_str())
            != Some(component_id.as_str());
        if component_id == APPEARANCE_CONFIG_ID {
            let reloading_same_appearance = self
                .schema
                .as_ref()
                .is_some_and(|schema| schema.component_id == APPEARANCE_CONFIG_ID);
            if !reloading_same_appearance {
                self.appearance_preview_dark = cx.theme().mode.is_dark();
                self.appearance_advanced_expanded = false;
            }
        }
        self.clear_editor_state(cx);
        if switching_component {
            self.scroll_handle.set_offset(gpui_kit::Point::default());
        }
        let config = self.state.get_config_manager();
        self.schema = config.get_component_schema(&component_id);
        self.draft = config
            .get_settings(&component_id)
            .unwrap_or_else(|| json!({}));
        self.saved = self.draft.clone();
        self.prepare_inputs(window, cx);
        cx.notify();
    }

    /// 取字段当前值。
    fn value(&self, path: &[Segment]) -> Option<&Value> {
        schema::value_at(&self.draft, path)
    }

    /// 按 schema 预先创建所有输入框，避免渲染期间创建实体。
    pub(super) fn prepare_inputs(&mut self, window: &mut Window, cx: &mut Context<SettingsShell>) {
        let Some(schema) = self.schema.clone() else {
            return;
        };
        self.prepare_object_inputs(
            &schema.contribution.properties,
            &schema.contribution.ui,
            &[],
            window,
            cx,
        );
    }

    /// 为一个对象作用域预先创建输入框。
    fn prepare_object_inputs(
        &mut self,
        properties: &BTreeMap<String, SchemaNode>,
        ui: &[FieldUiMetadata],
        scope: &[Segment],
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        let fields = schema::object_fields(properties, ui)
            .into_iter()
            .map(|field| {
                (
                    field.key.to_string(),
                    field.schema.clone(),
                    field.ui.clone(),
                )
            })
            .collect::<Vec<_>>();
        for (key, node, meta) in fields {
            let mut path = scope.to_vec();
            path.push(Segment::Key(key));
            let widget = schema::widget_of(&node, &meta);
            if is_transient_effect_button_only(&widget, meta.action.as_ref()) {
                continue;
            }
            match &widget {
                WidgetHint::Toggle
                | WidgetHint::Select
                | WidgetHint::Model { .. }
                | WidgetHint::MultiSelect
                | WidgetHint::Image { .. } => {}
                WidgetHint::List
                | WidgetHint::Tags
                | WidgetHint::Table
                | WidgetHint::Cards
                | WidgetHint::MasterDetail
                | WidgetHint::SearchTable => {
                    let SchemaKind::Array {
                        items, item_widget, ..
                    } = &node.kind
                    else {
                        continue;
                    };
                    if matches!(widget, WidgetHint::SearchTable) {
                        self.ensure_search_input(&path, window, cx);
                    }
                    if matches!(widget, WidgetHint::MasterDetail) && meta.detail_action.is_some() {
                        self.ensure_detail_search_input(&path, window, cx);
                    }
                    let values = self
                        .value(&path)
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for (index, item) in values.iter().enumerate() {
                        let mut item_path = path.clone();
                        item_path.push(Segment::Index(index));
                        match &items.kind {
                            SchemaKind::Object { properties, ui, .. } => {
                                self.prepare_object_inputs(properties, ui, &item_path, window, cx)
                            }
                            _ => {
                                let is_color = matches!(item_widget, Some(WidgetHint::Color));
                                let kind = if is_color {
                                    TextKind::Color
                                } else {
                                    text_kind(items)
                                };
                                let text = value_text(item);
                                self.ensure_input(&item_path, &text, kind, window, cx);
                                if is_color {
                                    self.ensure_color_picker(&item_path, &text, window, cx);
                                }
                            }
                        }
                    }
                }
                _ => {
                    let current = self.value(&path).cloned().unwrap_or(Value::Null);
                    let is_color = matches!(widget, WidgetHint::Color);
                    if !is_color && matches!(widget, WidgetHint::Number) {
                        match classify_numeric_control(&node) {
                            NumericControlKind::Slider {
                                min,
                                max,
                                step,
                                is_integer,
                            } => {
                                let numeric = current.as_f64().unwrap_or(min).clamp(min, max);
                                let bounds = SliderBounds {
                                    min,
                                    max,
                                    step,
                                    is_integer,
                                };
                                self.ensure_slider(&path, numeric, bounds, window, cx);
                                continue;
                            }
                            NumericControlKind::Stepper { min, max, step, .. } => {
                                let text = value_text(&current);
                                let kind = text_kind(&node);
                                self.ensure_input_with_bounds(
                                    &path,
                                    &text,
                                    kind,
                                    Some(NumericInputBounds { min, max, step }),
                                    window,
                                    cx,
                                );
                                continue;
                            }
                        }
                    }
                    let text = value_text(&current);
                    let kind = if is_color {
                        TextKind::Color
                    } else {
                        text_kind(&node)
                    };
                    self.ensure_input(&path, &text, kind, window, cx);
                    if is_color {
                        self.ensure_color_picker(&path, &text, window, cx);
                    }
                }
            }
        }
    }

    /// 确保字段输入框存在；只在组件加载与数组结构变化时调用。
    fn ensure_input(
        &mut self,
        path: &[Segment],
        value: &str,
        kind: TextKind,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        self.ensure_input_with_bounds(path, value, kind, None, window, cx);
    }

    /// 确保字段输入框存在，并在给定数值约束时配置 `InputState` 的 `step`/`min`/`max`。
    ///
    /// 参数：`path` - 字段路径；`value` - 初始文本；`kind` - 文本校验种类；
    /// `bounds` - 原生 `NumberInput` 步进与边界约束（非步进数值字段传 `None`）。
    fn ensure_input_with_bounds(
        &mut self,
        path: &[Segment],
        value: &str,
        kind: TextKind,
        bounds: Option<NumericInputBounds>,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        let key = path_id(path);
        if self.inputs.contains_key(&key) {
            return;
        }
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).default_value(value);
            if let Some(bounds) = bounds {
                // 有意不设置 MaskPattern::Number：gpui-base-1.0.0 的失焦自动钳制虽依赖该掩码，
                // 但掩码会干扰 nullable 空值、中间态输入（如 "-" / "1."）与内联 invalid_fields 诊断；
                // 步进、边界禁用与 ARIA 属性仅靠 step/min/max 即已生效，保存时由后端 schema 校验兜底。
                state = state.step(bounds.step);
                if let Some(min) = bounds.min {
                    state = state.min(min);
                }
                if let Some(max) = bounds.max {
                    state = state.max(max);
                }
            }
            state
        });
        let path = path.to_vec();
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |this: &mut SettingsShell, input, event, window, cx| match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    this.apply_text(path.clone(), text, kind, window, cx);
                }
                InputEvent::Blur | InputEvent::PressEnter { .. } => {
                    this.flush_form_immediate_edits(window, cx);
                }
                InputEvent::Focus => {
                    this.form.hotkey_recording = None;
                    cx.notify();
                }
            },
        );
        self.field_subscriptions.push(subscription);
        self.inputs.insert(key, input);
    }

    /// 为有界数值字段创建或复用 `SliderState`，拖拽过程仅更新内存草稿，释放或键盘步进时立即提交。
    ///
    /// 参数：`path` - 字段路径；`current` - 已钳制到 `[min, max]` 的初始数值；
    /// `bounds` - 滑块范围、步长与整数写回标记。
    fn ensure_slider(
        &mut self,
        path: &[Segment],
        current: f64,
        bounds: SliderBounds,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        let key = path_id(path);
        if self.sliders.contains_key(&key) {
            return;
        }
        let slider = cx.new(|_| {
            SliderState::new()
                .min(bounds.min as f32)
                .max(bounds.max as f32)
                .step(bounds.step as f32)
                .default_value(current as f32)
        });
        let path_for_event = path.to_vec();
        let subscription = cx.subscribe_in(
            &slider,
            window,
            move |this: &mut SettingsShell, _slider, event: &SliderEvent, window, cx| match event {
                SliderEvent::Change(val) => {
                    let (_, json_val) = snap_slider_value(
                        val.end() as f64,
                        bounds.min,
                        bounds.max,
                        bounds.step,
                        bounds.is_integer,
                    );
                    schema::set_value(&mut this.form.draft, &path_for_event, json_val);
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    let (_, json_val) = snap_slider_value(
                        val.end() as f64,
                        bounds.min,
                        bounds.max,
                        bounds.step,
                        bounds.is_integer,
                    );
                    this.set_value(&path_for_event, json_val, window, cx);
                }
            },
        );
        self.field_subscriptions.push(subscription);
        self.sliders.insert(key, slider);
    }

    /// 为颜色字段创建或复用 `ColorPickerState`，并订阅调色盘选色事件实现双向同步。
    fn ensure_color_picker(
        &mut self,
        path: &[Segment],
        initial_text: &str,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        let key = path_id(path);
        if self.color_pickers.contains_key(&key) {
            return;
        }
        let parsed = parse_color_edit(initial_text);
        if !initial_text.trim().is_empty() && parsed.is_none() {
            self.invalid_fields
                .insert(key.clone(), "settings.colorInvalid");
        }
        let picker = cx.new(|cx| {
            let state = ColorPickerState::new(window, cx);
            if let Some(color) = parsed {
                state.default_value(color)
            } else {
                state
            }
        });
        let path_for_event = path.to_vec();
        let key_for_event = key.clone();
        let subscription = cx.subscribe_in(
            &picker,
            window,
            move |this: &mut SettingsShell, _picker, event: &ColorPickerEvent, window, cx| {
                let ColorPickerEvent::Change(Some(hsla)) = event else {
                    return;
                };
                let formatted = theme::format_css_color(*hsla);
                this.form.invalid_fields.remove(&key_for_event);
                if let Some(input) = this.form.inputs.get(&key_for_event).cloned() {
                    input.update(cx, |state, cx| {
                        state.set_value(formatted.clone(), window, cx);
                    });
                }
                this.set_value(&path_for_event, Value::String(formatted), window, cx);
            },
        );
        self.field_subscriptions.push(subscription);
        self.color_pickers.insert(key, picker);
    }

    /// 确保搜索表格的查询输入框存在。
    fn ensure_search_input(
        &mut self,
        path: &[Segment],
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        let key = path_id(path);
        if self.search_inputs.contains_key(&key) {
            return;
        }
        let placeholder = tr(&self.state, "search.placeholder");
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        self.search_inputs.insert(key, input);
    }

    /// 确保主从数组 `detail_action` 预览列表的搜索过滤输入框存在，并订阅变更事件触发重绘。
    ///
    /// 参数：`path` - 数组字段路径；`window`/`cx` - GPUI 上下文。
    fn ensure_detail_search_input(
        &mut self,
        path: &[Segment],
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        let key = path_id(path);
        if self.detail_search_inputs.contains_key(&key) {
            return;
        }
        let placeholder = tr(&self.state, "settings.detailSearchPlaceholder");
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |_this: &mut SettingsShell, _input, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        self.field_subscriptions.push(subscription);
        self.detail_search_inputs.insert(key, input);
    }

    /// 语言切换后刷新表单内已创建的搜索与预览过滤输入框占位符。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn sync_language_placeholders(
        &self,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        let search_ph = tr(&self.state, "search.placeholder");
        for input in self.search_inputs.values() {
            let ph = search_ph.clone();
            input.update(cx, |state, cx| state.set_placeholder(ph, window, cx));
        }
        let detail_ph = tr(&self.state, "settings.detailSearchPlaceholder");
        for input in self.detail_search_inputs.values() {
            let ph = detail_ph.clone();
            input.update(cx, |state, cx| state.set_placeholder(ph, window, cx));
        }
    }

    /// 计算剔除未编辑数组占位项与瞬态字段后，当前草稿是否与已保存快照存在差异。
    pub(super) fn compute_dirty(&self) -> bool {
        let stripped_pending =
            strip_pending_empty_stubs(&self.draft, &self.pending_new_array_items);
        let comparable_draft = match self.schema.as_ref() {
            Some(schema) => schema.contribution.strip_transient(stripped_pending),
            None => stripped_pending,
        };
        comparable_draft != self.saved
    }

    /// 发起按组件串行化的异步保存，并在指定即时冲刷目标时等待最新修订落盘成功后通知外壳关闭或退出子页。
    ///
    /// 通过 `FormPersistQueue` 保证同一组件任意时刻最多仅有 1 个 `apply_settings` 在途，
    /// 在途期间的后续保存会合并覆写待发槽位并在前序落盘完成后立即串行排空。
    ///
    /// 参数：`flush` - 若由关窗/退出子页冲刷触发，携带 `(目标, 发起时防抖修订号)`；
    /// `window`/`cx` - GPUI 上下文。
    /// 返回：`Ok(())` 表示已入队或无 schema 可提交；存在非法输入时返回错误 i18n key。
    pub(in crate::settings) fn submit_save_with_flush(
        &mut self,
        flush: Option<(FlushTarget, u64)>,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> Result<(), &'static str> {
        self.hotkey_recording = None;
        validate_can_save(&self.invalid_fields)?;
        let Some(schema) = self.schema.as_ref() else {
            return Ok(());
        };
        let component_id = schema.component_id.clone();
        let contribution = schema.contribution.clone();
        let is_immediate = schema::is_immediate(&contribution);
        let values = contribution.strip_transient(strip_pending_empty_stubs(
            &self.draft,
            &self.pending_new_array_items,
        ));
        self.save_revision = self.save_revision.wrapping_add(1);
        let req = QueuedFormSaveRequest {
            component_id,
            values,
            contribution,
            is_immediate,
            save_revision: self.save_revision,
            load_epoch: self.load_epoch,
            edited_path: self.last_edited_path.clone(),
            flush,
        };
        if is_immediate {
            self.save_state = SaveIndicator::Saving;
            self.saved_fade_revision = self.saved_fade_revision.wrapping_add(1);
        }
        if let Some(to_dispatch) = self.persist_queue.enqueue(req) {
            self.dispatch_save_request(to_dispatch, window, cx);
        }
        if is_immediate {
            cx.notify();
        }
        Ok(())
    }

    /// 立即取消待执行防抖并提交当前脏草稿（仅对无非法输入的即时保存组件生效）。
    ///
    /// 参数：`target` - 可选的冲刷收尾目标（关窗或退出插件子页）；`window`/`cx` - GPUI 上下文。
    /// 返回：已触发冲刷提交返回 `true`；非即时保存、无脏修改或存在非法输入时返回 `false`。
    pub(in crate::settings) fn flush_immediate_edits(
        &mut self,
        target: Option<FlushTarget>,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> bool {
        if !self.dirty || !self.is_current_component_immediate() || !self.invalid_fields.is_empty()
        {
            return false;
        }
        self.immediate_revision = self.immediate_revision.wrapping_add(1);
        let revision = self.immediate_revision;
        let _ = self.submit_save_with_flush(target.map(|t| (t, revision)), window, cx);
        true
    }

    /// 将单条队列保存请求派发到 `hare_core::runtime::spawn` 执行 `ConfigManager::apply_settings`。
    ///
    /// 参数：`req` - 当前占槽的保存请求；`window`/`cx` - GPUI 上下文。
    fn dispatch_save_request(
        &self,
        req: QueuedFormSaveRequest,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        let config = self.state.get_config_manager();
        let component_id = req.component_id.clone();
        let values = req.values;
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = config
                .apply_settings(&component_id, values)
                .await
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        let component_id_for_finish = req.component_id;
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let mapped = match result {
                    Ok(inner) => inner,
                    Err(_) => Err(this.tr("settings.saveFailed")),
                };
                this.handle_form_save_finished(&component_id_for_finish, mapped, window, cx);
            });
        })
        .detach();
    }
}

impl SettingsSubView for ComponentForm {
    fn guard_state(&self) -> SubViewGuardState {
        SubViewGuardState {
            hotkey_recording: self.hotkey_recording.is_some(),
            inline_editing: false,
            in_subpage: self.plugin_component_scope.is_some(),
            dirty: self.dirty,
            is_immediate: self.is_current_component_immediate(),
            has_invalid_input: !self.invalid_fields.is_empty(),
        }
    }

    fn has_pending_edits(&self) -> bool {
        has_pending_component_edits(self.dirty, &self.invalid_fields)
    }

    fn has_open_overlay(&self, cx: &App) -> bool {
        self.has_open_color_picker(cx)
    }

    fn has_composing_input(&self, window: &Window, cx: &App) -> bool {
        let is_focused_composing = |state: &Entity<InputState>| {
            state.focus_handle(cx).is_focused(window) && state.read(cx).is_composing()
        };
        self.inputs.values().any(is_focused_composing)
            || self.search_inputs.values().any(is_focused_composing)
            || self.tag_inputs.values().any(is_focused_composing)
    }

    fn try_handle_escape(
        &mut self,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> SubViewEscapeEffect {
        if self.hotkey_recording.take().is_some() {
            cx.notify();
            return SubViewEscapeEffect::Consumed;
        }
        if self.dismiss_open_color_pickers(cx) {
            return SubViewEscapeEffect::Consumed;
        }
        if self.plugin_component_scope.is_some() {
            if self.flush_and_close(FlushTarget::ExitPluginSubpage, window, cx) {
                return SubViewEscapeEffect::Consumed;
            }
            if !self.has_pending_edits() {
                self.clear_plugin_subpage_state(cx);
                return SubViewEscapeEffect::ExitToPluginsPage;
            }
        }
        SubViewEscapeEffect::Unhandled
    }

    fn flush_and_close(
        &mut self,
        target: FlushTarget,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) -> bool {
        self.flush_immediate_edits(Some(target), window, cx)
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<SettingsShell>) {
        self.hotkey_recording = None;
        self.immediate_revision = self.immediate_revision.wrapping_add(1);
        if let Some(component_id) = self.selected_component.clone() {
            self.persist_queue.cancel_pending(&component_id);
        }
        self.load_component(window, cx);
    }
}

impl SettingsShell {
    /// 当前搜索管道分组。
    pub(super) fn pipeline_group(&self) -> &str {
        &self.form.pipeline_group
    }

    /// 切换搜索管道分组并清空右侧详情。
    /// 参数：`group` - 组件类型键；`window`/`cx` - GPUI 上下文。
    /// 返回：无；存在未保存修改或非法输入时弹出确认框。
    pub(super) fn set_pipeline_group(
        &mut self,
        group: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.form.pipeline_group == group {
            return;
        }
        if !self.confirm_navigation_or_run(
            PendingNavigation::PipelineGroup(group.to_string()),
            window,
            cx,
        ) {
            return;
        }
        self.form.pipeline_group = group.to_string();
        self.form.selected_component = None;
        self.form.schema = None;
        self.form.clear_editor_state(cx);
        cx.notify();
    }

    /// 推送组件表单保存失败的常驻错误通知；按组件去重，并在跨组件后台失败时附带组件显示名。
    ///
    /// 参数：`component_id` - 失败保存所属组件 ID；`same_component` - 当前是否仍停留在该组件；
    /// `error` - 后端错误信息；`window`/`cx` - GPUI 上下文。
    fn push_form_save_error_toast(
        &self,
        component_id: &str,
        same_component: bool,
        error: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let component_name = (!same_component)
            .then(|| {
                self.components
                    .iter()
                    .find(|item| item.component_id == component_id)
                    .map(|item| self.tr(&item.component_name))
            })
            .flatten();
        let (toast_key, detail) = format_form_save_error_notification(
            component_id,
            component_name.as_deref(),
            same_component,
            error,
        );
        let title = self.tr("settings.saveFailed");
        self.push_settings_error_toast(toast_key, &title, &detail, window, cx);
    }

    /// 推进组件表单串行保存队列的完成回调：有排队快照时立即串行派发，空闲且组件与修订号一致时更新 `saved`/`dirty` 并执行冲刷收尾。
    /// 失败通知始终按组件去重弹出（跨组件失败时附带组件显示名），就地状态回滚与控件同步仅在当前组件与修订号一致时执行。
    ///
    /// 参数：`component_id` - 完成保存的组件 ID；`result` - 后台 `apply_settings` 执行结果；`window`/`cx` - GPUI 上下文。
    fn handle_form_save_finished(
        &mut self,
        component_id: &str,
        result: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.form.persist_queue.on_finish(component_id, result) {
            FormPersistFinishAction::DispatchNext {
                completed,
                next,
                prior_error,
            } => {
                let same_component = self.form.selected_component.as_deref()
                    == Some(completed.component_id.as_str());
                let still_active = same_component && self.form.load_epoch == completed.load_epoch;
                if let Some(error) = prior_error {
                    self.push_form_save_error_toast(
                        &completed.component_id,
                        same_component,
                        &error,
                        window,
                        cx,
                    );
                }
                if still_active && next.is_immediate {
                    self.form.save_state = SaveIndicator::Saving;
                }
                self.form.dispatch_save_request(next, window, cx);
                cx.notify();
            }
            FormPersistFinishAction::IdleSucceeded { completed } => {
                let same_component = self.form.selected_component.as_deref()
                    == Some(completed.component_id.as_str());
                let same_epoch = self.form.load_epoch == completed.load_epoch;
                let latest_matches = self
                    .form
                    .persist_queue
                    .latest_revision(&completed.component_id)
                    == Some(completed.save_revision);
                if !same_component || !same_epoch || !latest_matches {
                    return;
                }
                self.form.saved = completed.values;
                self.form.dirty =
                    completed
                        .contribution
                        .strip_transient(strip_pending_empty_stubs(
                            &self.form.draft,
                            &self.form.pending_new_array_items,
                        ))
                        != self.form.saved;
                clear_backend_error_on_save_success(
                    &mut self.form.last_backend_error,
                    completed.edited_path.as_ref(),
                );
                let action = resolve_post_flush_action(
                    true,
                    self.page() == Page::Component && same_component,
                    completed
                        .flush
                        .is_some_and(|(_, revision)| self.form.immediate_revision == revision),
                    !self.form.dirty && self.form.invalid_fields.is_empty(),
                    self.form.plugin_component_scope.is_some(),
                    completed.flush.map(|(target, _)| target),
                );
                match action {
                    PostFlushAction::HideWindow => {
                        self.form.save_state = SaveIndicator::Idle;
                        self.host.hide_settings_window();
                    }
                    PostFlushAction::ExitPluginSubpage => {
                        self.form.save_state = SaveIndicator::Idle;
                        self.exit_plugin_component_subpage_now(window, cx);
                    }
                    PostFlushAction::StayOpen => {
                        if completed.is_immediate {
                            if !self.form.dirty && self.form.invalid_fields.is_empty() {
                                self.form.save_state = SaveIndicator::Saved;
                                self.form.saved_fade_revision =
                                    self.form.saved_fade_revision.wrapping_add(1);
                                let fade_rev = self.form.saved_fade_revision;
                                cx.spawn_in(window, async move |this, cx| {
                                    cx.background_executor()
                                        .timer(Duration::from_millis(SAVED_INDICATOR_TTL_MS))
                                        .await;
                                    let _ = this.update_in(cx, |this, _window, cx| {
                                        if this.form.saved_fade_revision == fade_rev
                                            && this.form.save_state == SaveIndicator::Saved
                                        {
                                            this.form.save_state = SaveIndicator::Idle;
                                            cx.notify();
                                        }
                                    });
                                })
                                .detach();
                            } else {
                                self.form.save_state = SaveIndicator::Idle;
                            }
                        } else {
                            self.push_settings_success_toast(
                                "form-save-ok",
                                None,
                                self.tr("settings.saveSuccess"),
                                window,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            }
            FormPersistFinishAction::IdleFailed {
                completed,
                error,
                last_succeeded_values,
            } => {
                let same_component = self.form.selected_component.as_deref()
                    == Some(completed.component_id.as_str());
                let same_epoch = self.form.load_epoch == completed.load_epoch;
                self.push_form_save_error_toast(
                    &completed.component_id,
                    same_component,
                    &error,
                    window,
                    cx,
                );
                if !same_component || !same_epoch {
                    return;
                }
                if completed.is_immediate {
                    let mut rollback_state = ImmediateRollbackState {
                        draft: &mut self.form.draft,
                        saved: &mut self.form.saved,
                        dirty: &mut self.form.dirty,
                        save_state: &mut self.form.save_state,
                        immediate_revision: &mut self.form.immediate_revision,
                        invalid_fields: &mut self.form.invalid_fields,
                        pending_new_array_items: &mut self.form.pending_new_array_items,
                        last_deleted_array_item: &mut self.form.last_deleted_array_item,
                        last_backend_error: &mut self.form.last_backend_error,
                        last_edited_path: self.form.last_edited_path.as_ref(),
                    };
                    apply_immediate_save_failure(
                        &mut rollback_state,
                        &completed.contribution,
                        completed.edited_path.as_ref(),
                        last_succeeded_values,
                        &error,
                    );
                    self.form.saved_fade_revision = self.form.saved_fade_revision.wrapping_add(1);
                    self.sync_widgets_to_draft_in_place(window, cx);
                } else if let Some(last_saved) = last_succeeded_values {
                    self.form.saved = last_saved;
                    self.form.dirty =
                        completed
                            .contribution
                            .strip_transient(strip_pending_empty_stubs(
                                &self.form.draft,
                                &self.form.pending_new_array_items,
                            ))
                            != self.form.saved;
                }
                cx.notify();
            }
            FormPersistFinishAction::Unexpected => {}
        }
    }

    /// 设置指定组件的启用状态；乐观更新界面并经 `set_enabled_async` 按组件串行落盘，失败时回滚并弹常驻错误通知。
    ///
    /// 参数：`component_id` - 组件 id；`enabled` - 目标状态；`window`/`cx` - GPUI 上下文。
    /// 返回：无。
    pub(super) fn set_component_enabled(
        &mut self,
        component_id: &str,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(item) = self
            .components
            .iter_mut()
            .find(|item| item.component_id == component_id)
        {
            item.enabled = enabled;
        }
        if self.form.enabled_queue.enqueue(component_id, enabled) {
            self.dispatch_component_enabled(component_id.to_string(), enabled, window, cx);
        }
        cx.notify();
    }

    /// 派发单次异步组件启用状态落盘任务，并在完成后推进串行队列、同步互斥状态或在失败时回滚弹错。
    ///
    /// 参数：`component_id` - 目标组件 ID；`enabled` - 本次写盘目标状态；`window`/`cx` - GPUI 上下文。
    fn dispatch_component_enabled(
        &self,
        component_id: String,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let config = self.state.get_config_manager();
        let id_for_task = component_id.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = config
                .set_enabled_async(&id_for_task, enabled)
                .await
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let mapped = match result {
                    Ok(inner) => inner,
                    Err(_) => Err(this.tr("settings.toggleFailed")),
                };
                match this.form.enabled_queue.on_finish(&component_id, mapped) {
                    EnabledFinishAction::DispatchNext {
                        next_enabled,
                        prior_error,
                    } => {
                        if let Some(error) = prior_error {
                            let title = this.tr("settings.toggleFailed");
                            this.push_settings_error_toast(
                                format!("toggle-comp-{component_id}"),
                                &title,
                                &error,
                                window,
                                cx,
                            );
                        }
                        this.dispatch_component_enabled(component_id, next_enabled, window, cx);
                    }
                    EnabledFinishAction::IdleSucceeded => {
                        this.components = this.state.get_config_manager().get_all_components();
                        this.form.apply_optimistic_enabled(&mut this.components);
                    }
                    EnabledFinishAction::IdleFailed { error } => {
                        this.components = this.state.get_config_manager().get_all_components();
                        this.form.apply_optimistic_enabled(&mut this.components);
                        let title = this.tr("settings.toggleFailed");
                        this.push_settings_error_toast(
                            format!("toggle-comp-{component_id}"),
                            &title,
                            &error,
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

    /// 当前组件 id。
    pub(super) fn selected_component(&self) -> Option<&str> {
        self.form.selected_component.as_deref()
    }

    /// 当前组件 schema。
    pub(super) fn component_schema(&self) -> Option<&ComponentSchema> {
        self.form.schema.as_ref()
    }

    /// 插件原生 schema 设置页的归属范围。
    pub(super) fn plugin_component_scope(&self) -> Option<&PluginComponentScope> {
        self.form.plugin_component_scope.as_ref()
    }

    /// 当前组件信息。
    pub(super) fn component_info(&self) -> Option<&ComponentInfo> {
        let id = self.form.selected_component.as_deref()?;
        self.components
            .iter()
            .find(|component| component.component_id == id)
    }

    /// 判断底部「保存/丢弃」操作条是否应当显示。
    pub(super) fn should_show_dirty_bar(&self) -> bool {
        should_show_dirty_bar(
            self.page,
            self.form.dirty,
            &self.form.invalid_fields,
            self.form
                .schema
                .as_ref()
                .map(|schema| schema::is_immediate(&schema.contribution)),
        )
    }

    /// 清空插件原生 schema 子页状态并回到插件管理列表。
    pub(super) fn reset_plugin_component_subpage_state(&mut self, cx: &mut Context<Self>) {
        self.form.clear_plugin_subpage_state(cx);
        self.page = Page::Plugins;
        self.reload_plugins(cx);
    }

    /// 无弹窗拦截地退出插件原生 schema 设置子页并返回插件管理列表。
    pub(super) fn exit_plugin_component_subpage_now(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_plugin_component_subpage_state(cx);
        self.focus_handle.focus(window, cx);
    }

    /// 字段是否应显示。
    pub(super) fn field_visible(&self, ui: &FieldUiMetadata, scope: &[Segment]) -> bool {
        schema::is_visible(ui, &self.form.draft, scope)
    }

    /// 取字段当前值。
    pub(super) fn value(&self, path: &[Segment]) -> Option<&Value> {
        schema::value_at(&self.form.draft, path)
    }

    /// 主从数组当前选中的条目下标。
    pub(super) fn array_selected(&self, path: &str) -> usize {
        self.form.array_selected.get(path).copied().unwrap_or(0)
    }

    /// 记录主从数组选中的条目下标。
    pub(super) fn set_array_selected(&mut self, path: &str, index: usize, cx: &mut Context<Self>) {
        self.form.array_selected.insert(path.to_string(), index);
        cx.notify();
    }

    /// 为数组原语条目创建或复用文本输入框。
    pub(super) fn ensure_array_input(
        &mut self,
        path: &[Segment],
        value: &str,
        kind: TextKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        self.form.ensure_input(path, value, kind, window, cx);
        self.input(path).expect("array input was just created")
    }

    /// 创建或复用标签数组的新增输入框。
    pub(super) fn tag_input(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = self.form.tag_inputs.get(key) {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx));
        self.form.tag_inputs.insert(key.to_string(), input.clone());
        input
    }

    /// 读取标签新增输入框的当前文本。
    pub(super) fn tag_input_value(&self, key: &str, cx: &Context<Self>) -> String {
        self.form
            .tag_inputs
            .get(key)
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    /// 清空标签新增输入框。
    pub(super) fn clear_tag_input(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(input) = self.form.tag_inputs.get(key) {
            input.update(cx, |state, cx| state.set_value("", window, cx));
        }
    }

    /// 移除标签新增输入框缓存。
    pub(super) fn remove_tag_input(&mut self, key: &str) {
        self.form.tag_inputs.remove(key);
    }

    /// 切换组件启用状态；乐观更新界面并异步串行落盘，失败时回滚并弹常驻错误通知。
    pub(super) fn toggle_enabled(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(component) = self.component_info().cloned() else {
            return;
        };
        self.set_component_enabled(&component.component_id, !component.enabled, window, cx);
    }

    /// 在输入框失焦或按下回车时，立即冲刷当前即时保存组件的待落盘修改。
    pub(super) fn flush_form_immediate_edits(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.form.flush_immediate_edits(None, window, cx);
    }

    /// 保存当前组件设置。
    pub(super) fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_with_flush(None, window, cx);
    }

    /// 保存当前组件设置，并在指定即时冲刷目标时等待后端确认成功后再收尾关闭或退出子页。
    pub(super) fn save_with_flush(
        &mut self,
        flush: Option<(FlushTarget, u64)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(key) = self.form.submit_save_with_flush(flush, window, cx) {
            self.push_settings_notice_toast(
                "form-validation-block",
                true,
                self.tr(key),
                window,
                cx,
            );
            cx.notify();
        }
    }

    /// 打开居中的危险态确认框，确认后将当前组件所有设置恢复为默认值。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn confirm_reset_component(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let Some(component) = self.component_info() else {
            return;
        };
        let name = self.tr(&component.component_name);
        self.form.cancel_hotkey_recording();
        let view = cx.entity().downgrade();
        let title = self
            .tr("settings.resetDialogTitle")
            .replace("{name}", &name);
        let description = self.tr("settings.resetDialogBody");
        let cancel_text = self.tr("settings.cancel");
        let ok_text = self.tr("settings.resetDialogConfirm");
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            alert
                .confirm()
                .centered()
                .title(title.clone())
                .description(description.clone())
                .cancel_text(cancel_text.clone())
                .ok_text(ok_text.clone())
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.execute_reset_component(window, cx);
                    });
                    true
                })
        });
    }

    /// 执行当前组件配置重置（在确认框确认后调用），异步结果通过通知气泡反馈。
    fn execute_reset_component(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form.cancel_hotkey_recording();
        self.form.last_deleted_array_item = None;
        self.form.immediate_revision = self.form.immediate_revision.wrapping_add(1);
        let Some(schema) = self.form.schema.as_ref() else {
            return;
        };
        let component_id = schema.component_id.clone();
        self.form.persist_queue.cancel_pending(&component_id);
        self.form.load_epoch = self.form.load_epoch.wrapping_add(1);
        let id_for_view = component_id.clone();
        let config = self.state.get_config_manager();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let _ = sender.send(config.reset_to_default(&component_id).await);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.form.selected_component.as_deref() != Some(id_for_view.as_str()) {
                    return;
                }
                match result {
                    Ok(Ok(())) => {
                        this.form.selected_component = Some(id_for_view);
                        this.load_component(window, cx);
                        this.push_settings_success_toast(
                            "form-reset",
                            None,
                            this.tr("settings.resetSuccess"),
                            window,
                            cx,
                        );
                    }
                    Ok(Err(error)) => {
                        let title = this.tr("settings.resetFailed");
                        this.push_settings_error_toast(
                            "form-reset-err",
                            &title,
                            &error.to_string(),
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let title = this.tr("settings.resetFailed");
                        this.push_settings_error_toast(
                            "form-reset-err",
                            &title,
                            &title,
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

    /// 丢弃未保存修改并通过轻提示气泡反馈。
    pub(super) fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form.discard(window, cx);
        self.push_settings_notice_toast(
            "form-discard",
            false,
            self.tr("settings.discardSuccess"),
            window,
            cx,
        );
        cx.notify();
    }

    /// 切换布尔值。
    pub(super) fn set_bool(
        &mut self,
        path: &[Segment],
        value: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_value(path, Value::Bool(value), window, cx);
    }

    /// 切换多选项。
    pub(super) fn toggle_multi(
        &mut self,
        path: &[Segment],
        option: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut values = self
            .value(path)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if let Some(index) = values.iter().position(|value| value == option) {
            values.remove(index);
        } else {
            values.push(option.to_string());
        }
        let value = Value::Array(values.into_iter().map(Value::String).collect());
        self.set_value(path, value, window, cx);
    }

    /// 字符串输入框变更；文本/数值/颜色按顶层 300ms、数组条目 450ms 防抖提交，
    /// 数值与颜色格式校验结果就地写入 `invalid_fields` 并在字段下方内联呈现。
    pub(super) fn apply_text(
        &mut self,
        path: FieldPath,
        text: String,
        kind: TextKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let in_array_scope = path
            .iter()
            .any(|segment| matches!(segment, Segment::Index(_)));
        let cadence = EditCommitCadence::Debounced(if in_array_scope { 450 } else { 300 });
        match kind {
            TextKind::Text => {
                self.form.invalid_fields.remove(&path_id(&path));
                self.set_value_with_cadence(&path, Value::String(text), cadence, window, cx);
            }
            TextKind::Number { nullable } | TextKind::Integer { nullable } => {
                let is_integer = matches!(kind, TextKind::Integer { .. });
                self.record_field_edited(&path);
                if apply_numeric_edit(
                    &mut self.form.draft,
                    &mut self.form.invalid_fields,
                    &path,
                    &text,
                    is_integer,
                    nullable,
                ) {
                    if let Some(edited_val) = schema::value_at(&self.form.draft, &path).cloned() {
                        clear_pending_stub_for_edit(
                            &mut self.form.pending_new_array_items,
                            &path,
                            &edited_val,
                        );
                    }
                    self.mark_draft_changed(cadence, window, cx);
                } else {
                    self.form.immediate_revision = self.form.immediate_revision.wrapping_add(1);
                    if self.form.save_state == SaveIndicator::Saved {
                        self.form.save_state = SaveIndicator::Idle;
                    }
                    cx.notify();
                }
            }
            TextKind::Color => {
                self.record_field_edited(&path);
                if let Some(hsla) = apply_color_edit(
                    &mut self.form.draft,
                    &mut self.form.invalid_fields,
                    &path,
                    &text,
                ) {
                    if let Some(edited_val) = schema::value_at(&self.form.draft, &path).cloned() {
                        clear_pending_stub_for_edit(
                            &mut self.form.pending_new_array_items,
                            &path,
                            &edited_val,
                        );
                    }
                    let key = path_id(&path);
                    if let Some(picker) = self.form.color_pickers.get(&key).cloned() {
                        picker.update(cx, |state, cx| {
                            state.set_value(hsla, window, cx);
                        });
                    }
                    self.mark_draft_changed(cadence, window, cx);
                } else {
                    self.form.immediate_revision = self.form.immediate_revision.wrapping_add(1);
                    if self.form.save_state == SaveIndicator::Saved {
                        self.form.save_state = SaveIndicator::Idle;
                    }
                    cx.notify();
                }
            }
        }
    }

    /// 添加数组元素：追加默认空白占位条目并仅保留在本地草稿中，待用户填入非空内容后才参与落盘。
    /// 若同一数组已存在未编辑的空白占位项，则直接选中并聚焦该占位项而不重复追加。
    pub(super) fn add_array_item(
        &mut self,
        path: &[Segment],
        item_schema: &SchemaNode,
        max_items: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = path_id(path);
        let existing_pending = self
            .form
            .pending_new_array_items
            .get(&key)
            .copied()
            .filter(|&ix| {
                self.value(path)
                    .and_then(Value::as_array)
                    .is_some_and(|items| ix < items.len())
            });
        let stub_index = if let Some(ix) = existing_pending {
            ix
        } else {
            let current_len = self
                .value(path)
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            if max_items.is_some_and(|max| current_len >= max) {
                return;
            }
            let (new_ix, added) = add_pending_array_stub(
                &mut self.form.draft,
                &mut self.form.pending_new_array_items,
                path,
                schema::default_value(item_schema),
            );
            if added {
                invalidate_deleted_item_if_touched(&mut self.form.last_deleted_array_item, path);
                self.form.clear_subscribed_widgets();
                self.prepare_inputs(window, cx);
            }
            new_ix
        };
        self.form.array_selected.insert(key, stub_index);
        self.focus_array_item_first_input(path, stub_index, item_schema, window, cx);
        cx.notify();
    }

    /// 将焦点移动到指定数组条目的首个已创建文本输入框（若存在）。
    fn focus_array_item_first_input(
        &self,
        array_path: &[Segment],
        index: usize,
        item_schema: &SchemaNode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut item_path = array_path.to_vec();
        item_path.push(Segment::Index(index));
        match &item_schema.kind {
            SchemaKind::Object { properties, ui, .. } => {
                for field in schema::object_fields(properties, ui) {
                    let mut field_path = item_path.clone();
                    field_path.push(Segment::Key(field.key.to_string()));
                    if let Some(input) = self.input(&field_path) {
                        input.focus_handle(cx).focus(window, cx);
                        return;
                    }
                }
            }
            _ => {
                if let Some(input) = self.input(&item_path) {
                    input.focus_handle(cx).focus(window, cx);
                }
            }
        }
    }

    /// 判断指定数组条目是否允许删除（未编辑占位项始终可移除；其余条目按剔除占位项后的有效长度校验 `min_items`）。
    pub(super) fn can_remove_array_item(
        &self,
        path: &[Segment],
        total_len: usize,
        index: usize,
        min_items: Option<usize>,
    ) -> bool {
        can_remove_array_item(
            &self.form.pending_new_array_items,
            &path_id(path),
            total_len,
            index,
            min_items,
        )
    }

    /// 删除数组元素；若移除的是尚未编辑的空白占位项则仅从草稿静默移除，
    /// 否则按剔除占位项后的有效长度校验 `min_items`，立即提交删除并弹出可单步撤销的轻提示。
    pub(super) fn remove_array_item(
        &mut self,
        path: &[Segment],
        index: usize,
        min_items: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut values = self
            .value(path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let key = path_id(path);
        if !can_remove_array_item(
            &self.form.pending_new_array_items,
            &key,
            values.len(),
            index,
            min_items,
        ) {
            return;
        }
        let Some(removed) = values.try_remove(index) else {
            return;
        };
        let removed_pending_stub = self.form.pending_new_array_items.get(&key) == Some(&index);
        adjust_pending_on_array_remove(&mut self.form.pending_new_array_items, path, index);
        self.form.clear_subscribed_widgets();
        if removed_pending_stub {
            schema::set_value(&mut self.form.draft, path, Value::Array(values));
            self.form.dirty = self.form.compute_dirty();
            self.prepare_inputs(window, cx);
            cx.notify();
            return;
        }
        let component_id = self.form.selected_component.clone();
        self.set_value(path, Value::Array(values), window, cx);
        if let Some(component_id) = component_id {
            self.form.last_deleted_array_item = Some(DeletedArrayItem {
                component_id,
                path: path.to_vec(),
                index,
                value: removed,
            });
            self.push_array_delete_undo_toast(window, cx);
        }
        self.prepare_inputs(window, cx);
    }

    /// 撤销最近一次数组条目删除，将条目回插至原下标（越界时夹紧到末尾）并立即提交保存。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    pub(super) fn undo_last_array_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = restore_last_deleted_array_item(
            &mut self.form.last_deleted_array_item,
            self.form.selected_component.as_deref(),
            &mut self.form.draft,
            &mut self.form.pending_new_array_items,
        ) else {
            return;
        };
        self.form.clear_subscribed_widgets();
        self.record_field_edited(&path);
        self.mark_draft_changed(EditCommitCadence::Instant, window, cx);
        self.prepare_inputs(window, cx);
    }

    /// 推送带单步撤销动作的数组条目删除轻提示（按固定 ID 去重并自动收起）。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与视图上下文。
    fn push_array_delete_undo_toast(&self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let message = self.tr("settings.arrayItemDeleted");
        let undo_label = self.tr("settings.undo");
        let notification = Notification::info(message)
            .id1::<SettingsToastTag>("array-delete-undo")
            .autohide(true)
            .action(move |_, _, cx| {
                let view = view.clone();
                Button::new("settings-array-delete-undo")
                    .label(undo_label.clone())
                    .outline()
                    .on_click(cx.listener(move |toast, _, window, cx| {
                        let _ = view.update(cx, |shell, cx| {
                            shell.undo_last_array_delete(window, cx);
                        });
                        toast.dismiss(window, cx);
                    }))
            });
        window.push_notification(notification, cx);
    }

    /// 取已创建的字段输入框。
    pub(super) fn input(&self, path: &[Segment]) -> Option<Entity<InputState>> {
        self.form.inputs.get(&path_id(path)).cloned()
    }

    /// 取已创建的有界数值字段滑块状态。
    pub(super) fn slider(&self, path: &[Segment]) -> Option<Entity<SliderState>> {
        self.form.sliders.get(&path_id(path)).cloned()
    }

    /// 取已创建的颜色字段调色盘状态。
    pub(super) fn color_picker(&self, path: &[Segment]) -> Option<Entity<ColorPickerState>> {
        self.form.color_pickers.get(&path_id(path)).cloned()
    }

    /// 读取指定字段当前的内联格式校验错误 i18n key（覆盖颜色、浮点数与整数输入）。
    pub(super) fn field_validation_error(&self, path: &[Segment]) -> Option<&'static str> {
        self.form.invalid_fields.get(&path_id(path)).copied()
    }

    /// 读取指定字段最近一次即时保存被后端拒绝时挂回的错误信息。
    pub(super) fn field_backend_error(&self, path: &[Segment]) -> Option<&str> {
        self.form
            .last_backend_error
            .as_ref()
            .filter(|(err_path, _)| err_path.as_slice() == path)
            .map(|(_, error)| error.as_str())
    }

    /// 取搜索表格查询输入框。
    pub(super) fn field_search_input(&self, path: &[Segment]) -> Option<Entity<InputState>> {
        self.form.search_inputs.get(&path_id(path)).cloned()
    }

    /// 取字段动作显示名。
    pub(super) fn action_label(&self, action: &FieldAction) -> String {
        let (action_id, component) = match action {
            FieldAction::Data(binding) => (&binding.action, &binding.component),
            FieldAction::Effect(binding) => (&binding.action, &binding.component),
        };
        let component = component
            .clone()
            .or_else(|| self.form.selected_component.clone())
            .unwrap_or_default();
        let label = self
            .state
            .get_config_manager()
            .get_config_actions(&component)
            .into_iter()
            .find(|definition| definition.action == *action_id)
            .map(|definition| self.tr(&definition.label))
            .unwrap_or_default();
        if label.is_empty() {
            action_id.clone()
        } else {
            label
        }
    }

    /// 数据动作拉取的选项。
    pub(super) fn data_options(&self, path: &[Segment]) -> Option<&[(String, String)]> {
        self.form
            .data_options
            .get(&path_id(path))
            .map(Vec::as_slice)
    }

    /// 字段动作是否正在执行。
    pub(super) fn action_loading(&self, path: &[Segment]) -> bool {
        self.form.action_loading.contains(&path_id(path))
    }

    /// 取指定字段路径最近一次动作的结构化诊断反馈。
    pub(super) fn action_feedback(&self, path: &[Segment]) -> Option<&ActionFeedback> {
        self.form.action_feedback.get(&path_id(path))
    }

    /// 搜索表格的最近结果；尚未执行过搜索时返回 `None`，执行后返回结果切片（可能为空）。
    pub(super) fn search_results(&self, path: &[Segment]) -> Option<&[Value]> {
        self.form
            .search_results
            .get(&path_id(path))
            .map(Vec::as_slice)
    }

    /// 取当前组件指定动作 ID 的本地化显示名（供 `MasterDetail` 的 `detail_action` 按钮复用）。
    ///
    /// 参数：`action_id` - 动作标识。
    /// 返回：本地化标签文本；未在 `config_actions` 中声明时回退原 `action_id`。
    pub(super) fn detail_action_label(&self, action_id: &str) -> String {
        let component = self.form.selected_component.as_deref().unwrap_or_default();
        let label = self
            .state
            .get_config_manager()
            .get_config_actions(component)
            .into_iter()
            .find(|definition| definition.action == action_id)
            .map(|definition| self.tr(&definition.label))
            .unwrap_or_default();
        if label.is_empty() {
            action_id.to_string()
        } else {
            label
        }
    }

    /// 取主从数组 `detail_action` 预览过滤输入框。
    pub(super) fn detail_search_input(&self, path: &[Segment]) -> Option<Entity<InputState>> {
        self.form.detail_search_inputs.get(&path_id(path)).cloned()
    }

    /// 取主从数组 `detail_action` 已缓存的预览条目切片。
    pub(super) fn detail_preview_items(
        &self,
        path: &[Segment],
        param_value: &str,
    ) -> Option<&[Value]> {
        self.form
            .detail_previews
            .get(&(path_id(path), param_value.to_string()))
            .map(Vec::as_slice)
    }

    /// 判断指定主从条目的 `detail_action` 是否正在加载中。
    pub(super) fn detail_preview_loading(&self, path: &[Segment], param_value: &str) -> bool {
        self.form
            .detail_loading
            .contains(&(path_id(path), param_value.to_string()))
    }

    /// 取指定主从条目的 `detail_action` 最近一次失败错误信息。
    pub(super) fn detail_preview_error(&self, path: &[Segment], param_value: &str) -> Option<&str> {
        self.form
            .detail_errors
            .get(&(path_id(path), param_value.to_string()))
            .map(String::as_str)
    }

    /// 执行主从数组的 `detail_action`（如读取浏览器书签），并将返回列表写入预览缓存。
    ///
    /// 参数：`path` - 数组字段路径；`def` - 详情联动动作定义；`param_value` - 从当前选中项提取的参数值；
    /// `window`/`cx` - GPUI 上下文。
    pub(super) fn run_detail_action(
        &mut self,
        path: FieldPath,
        def: DetailActionDef,
        param_value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if param_value.trim().is_empty() {
            return;
        }
        let cache_key = (path_id(&path), param_value.clone());
        if self.form.detail_loading.contains(&cache_key) {
            return;
        }
        let Some(component_id) = self.form.selected_component.clone() else {
            return;
        };
        self.form.detail_loading.insert(cache_key.clone());
        self.form.detail_errors.remove(&cache_key);

        let params = json!({ def.param_key.clone(): param_value });
        let config = self.state.get_config_manager();
        let action_id = def.action.clone();
        let label = self.detail_action_label(&action_id);
        let component_for_view = Some(component_id.clone());
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = config
                .execute_config_action(&component_id, &action_id, &params)
                .await
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.form.selected_component != component_for_view {
                    return;
                }
                this.form.detail_loading.remove(&cache_key);
                match result {
                    Ok(Ok(value)) => {
                        let items = extract_detail_preview_items(value);
                        this.form.detail_previews.insert(cache_key, items);
                    }
                    Ok(Err(error)) => {
                        this.form
                            .detail_errors
                            .insert(cache_key.clone(), error.clone());
                        let title = this
                            .tr("settings.actionFailedTitle")
                            .replace("{label}", &label);
                        this.push_settings_error_toast(
                            format!("detail-action-err-{}", cache_key.0),
                            &title,
                            &error,
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let title = this
                            .tr("settings.actionFailedTitle")
                            .replace("{label}", &label);
                        this.form
                            .detail_errors
                            .insert(cache_key.clone(), title.clone());
                        this.push_settings_error_toast(
                            format!("detail-action-err-{}", cache_key.0),
                            &title,
                            &title,
                            window,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 更新 `detail_action` 目标覆盖数组字段中的单条记录（通过 `set_value` 接入脏态与提交管线）。
    ///
    /// 参数：`target` - 目标覆盖字段与匹配键值；`excluded` - 是否排除；
    /// `custom_title` - 自定义标题（空串表示使用原始标题）；`window`/`cx` - GPUI 上下文。
    pub(super) fn apply_detail_override(
        &mut self,
        target: &DetailOverrideTarget,
        excluded: bool,
        custom_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_path = vec![Segment::Key(target.target_field.clone())];
        let mut overrides = self
            .value(&target_path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        upsert_detail_override(
            &mut overrides,
            &target.match_key,
            &target.item_key,
            excluded,
            custom_title,
        );
        self.set_value(&target_path, Value::Array(overrides), window, cx);
    }

    /// 打开主从详情预览条目的「编辑覆盖」弹窗，允许修改自定义标题与排除状态。
    ///
    /// 参数：`input` - 弹窗展示与写回所需参数；`window`/`cx` - GPUI 上下文。
    pub(super) fn open_detail_override_dialog(
        &mut self,
        input: DetailOverrideDialogInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let dialog_view = cx.new(|cx| {
            DetailOverrideDialogView::new(
                self.state.clone(),
                input.target.item_key.clone(),
                input.original_title,
                input.excluded,
                input.custom_title,
                window,
                cx,
            )
        });
        let title = self.tr("settings.detailEditOverride");
        let cancel_label = self.tr("common.cancel");
        let save_label = self.tr("common.save");
        let shell = cx.entity().downgrade();
        let target = input.target;
        let initial_focus = std::rc::Rc::new(std::cell::Cell::new(true));

        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                dialog_view
                    .read(cx)
                    .custom_title_input
                    .focus_handle(cx)
                    .focus(window, cx);
            }
            let body = dialog_view.clone();
            let save_dialog = dialog_view.clone();
            let save_shell = shell.clone();
            let save_target = target.clone();

            let ok_dialog = dialog_view.clone();
            let ok_shell = shell.clone();
            let ok_target = target.clone();

            dialog
                .width(window.rem_size() * 28.)
                .centered()
                .overlay_closable(false)
                .title(title.clone())
                .child(body)
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .child(
                            DialogClose::new()
                                .trigger(|button| button.label(cancel_label.clone()).outline()),
                        )
                        .child(
                            Button::new("detail-override-save")
                                .label(save_label.clone())
                                .primary()
                                .on_click(move |_, window, cx| {
                                    let (excluded, custom_title) = {
                                        let view = save_dialog.read(cx);
                                        (
                                            view.excluded,
                                            view.custom_title_input.read(cx).value().to_string(),
                                        )
                                    };
                                    window.close_dialog(cx);
                                    let _ = save_shell.update(cx, |this, cx| {
                                        this.apply_detail_override(
                                            &save_target,
                                            excluded,
                                            &custom_title,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let (excluded, custom_title) = {
                        let view = ok_dialog.read(cx);
                        (
                            view.excluded,
                            view.custom_title_input.read(cx).value().to_string(),
                        )
                    };
                    let _ = ok_shell.update(cx, |this, cx| {
                        this.apply_detail_override(&ok_target, excluded, &custom_title, window, cx);
                    });
                    true
                })
        });
    }

    /// 确保 select 字段的动态选项已开始加载。
    pub(super) fn ensure_select_options(
        &mut self,
        path: &[Segment],
        binding: &DataActionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = path_id(path);
        if self.form.data_options_attempted.contains(&key) {
            return;
        }
        self.form.data_options_attempted.insert(key);
        self.run_action(
            path.to_vec(),
            Vec::new(),
            FieldAction::Data(binding.clone()),
            ActionMode::Options,
            window,
            cx,
        );
    }

    /// 重新拉取 select 字段选项。
    pub(super) fn reload_select_options(
        &mut self,
        path: &[Segment],
        binding: &DataActionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = path_id(path);
        self.form.data_options.remove(&key);
        self.form.data_options_attempted.remove(&key);
        self.ensure_select_options(path, binding, window, cx);
    }

    /// 执行字段动作。
    pub(super) fn run_action(
        &mut self,
        path: FieldPath,
        scope: FieldPath,
        action: FieldAction,
        mode: ActionMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = path_id(&path);
        if self.form.action_loading.contains(&key) {
            return;
        }
        let (action_id, component) = match &action {
            FieldAction::Data(binding) => (&binding.action, &binding.component),
            FieldAction::Effect(binding) => (&binding.action, &binding.component),
        };
        let component_id = component
            .clone()
            .or_else(|| self.form.selected_component.clone())
            .unwrap_or_default();
        let params = match (&action, &mode) {
            (FieldAction::Data(_), ActionMode::Search(query)) => json!({ "query": query }),
            (FieldAction::Data(_), _) => Value::Null,
            (FieldAction::Effect(binding), _) => {
                if binding.field_mapping.is_empty() {
                    self.scope_value(&scope)
                } else {
                    let source = self.scope_value(&scope);
                    let mut params = serde_json::Map::new();
                    for (source_field, target_field) in &binding.field_mapping {
                        if let Some(value) = source.get(source_field) {
                            params.insert(target_field.clone(), value.clone());
                        }
                    }
                    Value::Object(params)
                }
            }
        };
        self.form.action_loading.insert(key.clone());

        let config = self.state.get_config_manager();
        let action_id = action_id.clone();
        let component_for_view = self.form.selected_component.clone();
        let action_for_result = action.clone();
        let mode_for_result = mode.clone();
        let label = self.action_label(&action);
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = config
                .execute_config_action(&component_id, &action_id, &params)
                .await
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.form.selected_component != component_for_view {
                    return;
                }
                this.form.action_loading.remove(&key);
                match result {
                    Ok(Ok(value)) => {
                        this.apply_action_result(
                            &path,
                            &action_for_result,
                            value,
                            mode_for_result,
                            window,
                            cx,
                        );
                    }
                    Ok(Err(error)) => {
                        if matches!(action_for_result, FieldAction::Effect(_)) {
                            this.form.action_feedback.insert(
                                key.clone(),
                                ActionFeedback {
                                    success: false,
                                    message: error.clone(),
                                    details: Vec::new(),
                                },
                            );
                        }
                        let title = this
                            .tr("settings.actionFailedTitle")
                            .replace("{label}", &label);
                        this.push_settings_error_toast(
                            format!("action-err-{key}"),
                            &title,
                            &error,
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        if matches!(action_for_result, FieldAction::Effect(_)) {
                            this.form.action_feedback.remove(&key);
                        }
                        let title = this
                            .tr("settings.actionFailedTitle")
                            .replace("{label}", &label);
                        let detail = this.tr("settings.cancel");
                        this.push_settings_error_toast(
                            format!("action-err-{key}"),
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

    /// 把动作结果写回字段并通过内联诊断卡片或通知气泡反馈。
    fn apply_action_result(
        &mut self,
        path: &[Segment],
        action: &FieldAction,
        value: Value,
        mode: ActionMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = path_id(path);
        let label = self.action_label(action);
        if matches!(mode, ActionMode::Search(_)) {
            if let Some(rows) = value.as_array().cloned() {
                self.form.search_results.insert(key, rows);
            } else {
                let title = self
                    .tr("settings.actionFailedTitle")
                    .replace("{label}", &label);
                let detail = self.tr("settings.searchActionInvalid");
                self.push_settings_error_toast(
                    format!("action-err-{key}"),
                    &title,
                    &detail,
                    window,
                    cx,
                );
            }
            return;
        }

        if matches!(mode, ActionMode::Options) {
            if let Some(items) = value.as_array() {
                let options = match action {
                    FieldAction::Data(binding) => items
                        .iter()
                        .filter_map(|item| {
                            let item = item.as_object()?;
                            let label = item
                                .get(&binding.label_field)
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let value = item
                                .get(&binding.value_field)
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            (!value.is_empty()).then_some((value, label))
                        })
                        .collect(),
                    FieldAction::Effect(_) => Vec::new(),
                };
                self.sync_select_state(&key, path, &options, true, window, cx);
                self.form.data_options.insert(key, options);
            }
            return;
        }

        match action {
            FieldAction::Data(binding) => {
                if let Some(object) = value.as_object() {
                    if !binding.value_field.is_empty()
                        && let Some(field_value) = object.get(&binding.value_field)
                    {
                        let next = self.merge_action_value(
                            path,
                            field_value,
                            binding.merge_key.as_deref(),
                        );
                        let is_array = next.is_array();
                        self.write_action_value(path, next, window, cx);
                        if is_array {
                            self.prepare_action_inputs(window, cx);
                        }
                    }
                    for (source_field, target_field) in &binding.field_mapping {
                        if let Some(mapped) = object.get(source_field) {
                            self.write_action_value(
                                &[Segment::Key(target_field.clone())],
                                mapped.clone(),
                                window,
                                cx,
                            );
                        }
                    }
                } else if value.is_array() {
                    self.write_action_value(path, value, window, cx);
                    self.prepare_action_inputs(window, cx);
                }
                self.push_settings_success_toast(
                    format!("action-ok-{key}"),
                    None,
                    self.tr("settings.actionSuccess").replace("{label}", &label),
                    window,
                    cx,
                );
            }
            FieldAction::Effect(binding) => {
                let parsed_feedback = parse_action_feedback(&value);
                let is_failed = value
                    .as_object()
                    .and_then(|obj| obj.get("success"))
                    .and_then(Value::as_bool)
                    == Some(false);
                if is_failed {
                    let message = value
                        .as_object()
                        .and_then(|obj| obj.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let fallback = self.tr("settings.actionFailedDefault");
                    let detail = if message.is_empty() {
                        fallback
                    } else {
                        message.to_string()
                    };
                    let inline_fb = parsed_feedback.unwrap_or_else(|| ActionFeedback {
                        success: false,
                        message: detail.clone(),
                        details: Vec::new(),
                    });
                    self.form.action_feedback.insert(key.clone(), inline_fb);
                    let title = self
                        .tr("settings.actionFailedTitle")
                        .replace("{label}", &label);
                    self.push_settings_error_toast(
                        format!("action-err-{key}"),
                        &title,
                        &detail,
                        window,
                        cx,
                    );
                    return;
                }

                let has_inline_feedback = if let Some(feedback) = parsed_feedback {
                    self.form.action_feedback.insert(key.clone(), feedback);
                    true
                } else {
                    self.form.action_feedback.remove(&key);
                    false
                };
                if let Some(object) = value.as_object()
                    && let Some(field_key) = path.last().and_then(|segment| match segment {
                        Segment::Key(key) => Some(key.clone()),
                        Segment::Index(_) => None,
                    })
                    && should_write_effect_field(binding, &field_key)
                    && let Some(field_value) = object.get(&field_key)
                {
                    self.write_action_value(path, field_value.clone(), window, cx);
                }
                if !has_inline_feedback {
                    self.push_settings_success_toast(
                        format!("action-ok-{key}"),
                        None,
                        self.tr("settings.actionSuccess").replace("{label}", &label),
                        window,
                        cx,
                    );
                }
            }
        }
    }

    /// 合并 data action 的数组结果。
    fn merge_action_value(
        &self,
        path: &[Segment],
        value: &Value,
        merge_key: Option<&str>,
    ) -> Value {
        let Some(incoming) = value.as_array() else {
            return value.clone();
        };
        let current = self.value(path).and_then(Value::as_array);
        let Some(current) = current else {
            return value.clone();
        };
        let Some(merge_key) = merge_key else {
            return value.clone();
        };
        let mut merged = current.clone();
        let mut seen: HashSet<String> = current
            .iter()
            .filter_map(|item| item.get(merge_key))
            .map(|key| key.to_string())
            .collect();
        for item in incoming {
            let Some(key) = item.get(merge_key) else {
                merged.push(item.clone());
                continue;
            };
            let key = key.to_string();
            if seen.insert(key) {
                merged.push(item.clone());
            }
        }
        Value::Array(merged)
    }

    /// 取字段作用域的对象值，effect 动作参数从这里派生。
    fn scope_value(&self, scope: &[Segment]) -> Value {
        if scope.is_empty() {
            return self.form.draft.clone();
        }
        self.value(scope)
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}))
    }

    /// 解析字体列表来源键 `(component_id, action)`。
    pub(super) fn font_source(&self, action: &str, component: &Option<String>) -> (String, String) {
        font_source_key(
            component.as_deref(),
            self.form.selected_component.as_deref(),
            action,
        )
    }

    /// 确保字体列表已开始加载；同 `(component_id, action)` 的多个字段共享一次请求。
    pub(super) fn ensure_fonts(
        &mut self,
        source: &(String, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.form.fonts_attempted.contains(source) {
            return;
        }
        let source = source.clone();
        self.form.fonts_attempted.insert(source.clone());
        self.form.font_errors.remove(&source);
        let (component_id, action) = source.clone();
        let config = self.state.get_config_manager();
        let component_for_view = self.form.selected_component.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = config
                .execute_config_action(&component_id, &action, &Value::Null)
                .await
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.form.selected_component != component_for_view {
                    return;
                }
                match result {
                    Ok(Ok(value)) => {
                        let mut fonts = value
                            .get("fonts")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        fonts.sort();
                        fonts.dedup();
                        this.form.fonts.insert(source, fonts);
                    }
                    Ok(Err(error)) => {
                        this.form.font_errors.insert(source, error);
                    }
                    Err(_) => {
                        this.form
                            .font_errors
                            .insert(source, this.tr("settings.fontLoadFailed"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 重试字体加载。
    pub(super) fn retry_fonts(&mut self, source: &(String, String), cx: &mut Context<Self>) {
        self.form.fonts_attempted.remove(source);
        self.form.font_errors.remove(source);
        cx.notify();
    }

    /// 字体加载失败时的错误详情（用于控件旁内联提示与 Tooltip）。
    pub(super) fn font_error(&self, source: &(String, String)) -> Option<&str> {
        self.form.font_errors.get(source).map(String::as_str)
    }

    /// 字体列表是否已加载。
    pub(super) fn fonts_loaded(&self, source: &(String, String)) -> bool {
        self.form.fonts.contains_key(source)
    }

    /// 取或创建字体下拉选择器。
    pub(super) fn font_select(
        &mut self,
        path: &[Segment],
        source: &(String, String),
        current: &str,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SelectState<SearchableVec<String>>> {
        let key = path_id(path);
        if let Some(state) = self.form.font_selects.get(&key) {
            return state.clone();
        }
        let mut items = self.form.fonts.get(source).cloned().unwrap_or_default();
        if !current.is_empty() && !items.iter().any(|font| font == current) {
            items.push(current.to_string());
        }
        let state = cx.new(|cx| {
            let state = SelectState::new(SearchableVec::new(items), None, window, cx);
            if read_only {
                state
            } else {
                state.searchable(true)
            }
        });
        let path_for_event = path.to_vec();
        let subscription = cx.subscribe_in(&state, window, move |this, _, event, window, cx| {
            if let SelectEvent::Confirm(Some(value)) = event {
                this.set_value(&path_for_event, Value::String(value.clone()), window, cx);
            }
        });
        self.form.field_subscriptions.push(subscription);
        if !current.is_empty() {
            let value = current.to_string();
            state.update(cx, |state, cx| {
                state.set_selected_value(&value, window, cx);
            });
        }
        self.form.font_selects.insert(key, state.clone());
        state
    }

    /// 清除字体值并同步下拉选择器。
    pub(super) fn clear_font(
        &mut self,
        path: &[Segment],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = path_id(path);
        self.set_value(path, Value::String(String::new()), window, cx);
        if let Some(select) = self.form.font_selects.get(&key).cloned() {
            select.update(cx, |state, cx| {
                state.set_selected_index(None, window, cx);
            });
        }
    }

    /// 取或创建字段下拉选择器（动态数据动作下拉与长静态枚举共用）。
    pub(super) fn select_state(
        &mut self,
        path: &[Segment],
        options: &[(String, String)],
        show_detail: bool,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SelectState<SearchableVec<SelectOptionItem>>> {
        let key = path_id(path);
        if let Some(state) = self.form.select_states.get(&key) {
            return state.clone();
        }
        let current = self
            .value(path)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let items = build_select_items(options, &current, show_detail);
        let searchable = !read_only && (show_detail || items.len() > 6);
        let state = cx.new(|cx| {
            let state = SelectState::new(SearchableVec::new(items), None, window, cx);
            if searchable {
                state.searchable(true)
            } else {
                state
            }
        });
        let path_for_event = path.to_vec();
        let subscription = cx.subscribe_in(&state, window, move |this, _, event, window, cx| {
            let SelectEvent::Confirm(selected) = event;
            let next = selected.clone().unwrap_or_default();
            this.set_value(&path_for_event, Value::String(next), window, cx);
        });
        self.form.field_subscriptions.push(subscription);
        if !current.is_empty() {
            state.update(cx, |state, cx| {
                state.set_selected_value(&current, window, cx);
            });
        }
        self.form.select_states.insert(key, state.clone());
        state
    }

    /// 当动态选项刷新完成时，就地同步已有下拉选择器的选项与选中态，避免重建实体与泄露订阅。
    fn sync_select_state(
        &self,
        key: &str,
        path: &[Segment],
        options: &[(String, String)],
        show_detail: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(select) = self.form.select_states.get(key).cloned() else {
            return;
        };
        let current = self
            .value(path)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let items = build_select_items(options, &current, show_detail);
        select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(items), window, cx);
            if current.is_empty() {
                state.set_selected_index(None, window, cx);
            } else {
                state.set_selected_value(&current, window, cx);
            }
        });
    }

    /// 取或创建原生模型池下拉选择器，并返回缓存的健康状态（命中缓存时零模型池查询与重算）。
    ///
    /// 参数：`path` - 字段路径；`filter` - 字段声明的模型过滤条件；`read_only` - 是否只读；`window`/`cx` - GPUI 上下文。
    /// 返回：`(SelectState 实体句柄, 当前健康状态)`。
    pub(super) fn model_select_state(
        &mut self,
        path: &[Segment],
        filter: &ModelPickerFilter,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        Entity<SelectState<SearchableVec<ModelPickerItem>>>,
        ModelSelectionHealth,
    ) {
        let key = path_id(path);
        if let Some(state) = self.form.model_selects.get(&key) {
            let cached_health = self
                .form
                .model_select_health
                .get(&key)
                .copied()
                .unwrap_or(ModelSelectionHealth::Unset);
            return (state.clone(), cached_health);
        }
        let models = self.state.get_model_manager().list_models();
        let current = self
            .value(path)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let labels = ModelPickerLabels::from_state(&self.state);
        let (items, health) = build_model_picker_items(&models, &current, filter, &labels);
        let searchable = !read_only;
        let state = cx.new(|cx| {
            let state = SelectState::new(SearchableVec::new(items), None, window, cx);
            if searchable {
                state.searchable(true)
            } else {
                state
            }
        });
        let path_for_event = path.to_vec();
        let key_for_event = key.clone();
        let subscription = cx.subscribe_in(&state, window, move |this, _, event, window, cx| {
            let SelectEvent::Confirm(selected) = event;
            let next = selected.clone().unwrap_or_default();
            this.set_value(&path_for_event, Value::String(next), window, cx);
            this.sync_single_model_select(&key_for_event, window, cx);
        });
        self.form.field_subscriptions.push(subscription);
        if !current.trim().is_empty() {
            let trimmed = current.trim().to_string();
            state.update(cx, |state, cx| {
                state.set_selected_value(&trimmed, window, cx);
            });
        }
        self.form.model_selects.insert(key.clone(), state.clone());
        self.form
            .model_select_filters
            .insert(key.clone(), (path.to_vec(), filter.clone()));
        self.form.model_select_health.insert(key, health);
        (state, health)
    }

    /// 响应模型池变更事件（`MODEL_CONFIG_ID`），就地刷新当前表单中全部 `WidgetHint::Model` 选择器及其健康状态缓存。
    ///
    /// 参数：`window`/`cx` - GPUI 上下文。
    pub(in crate::settings) fn refresh_form_model_pickers(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keys: Vec<String> = self.form.model_select_filters.keys().cloned().collect();
        for key in keys {
            self.sync_single_model_select(&key, window, cx);
        }
    }

    /// 就地同步单个 `WidgetHint::Model` 选择器的实时模型池选项、选中值与健康状态缓存。
    fn sync_single_model_select(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(select) = self.form.model_selects.get(key).cloned() else {
            return;
        };
        let Some((path, filter)) = self.form.model_select_filters.get(key).cloned() else {
            return;
        };
        let models = self.state.get_model_manager().list_models();
        let current = self
            .value(&path)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let labels = ModelPickerLabels::from_state(&self.state);
        let (items, health) = build_model_picker_items(&models, &current, &filter, &labels);
        self.form
            .model_select_health
            .insert(key.to_string(), health);
        select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(items), window, cx);
            if current.is_empty() {
                state.set_selected_index(None, window, cx);
            } else {
                state.set_selected_value(&current, window, cx);
            }
        });
    }

    /// 确保图片预览已开始异步加载：
    /// - `data:` URL 经 `runtime::spawn_blocking` 解码，避免大图阻塞 UI 线程；
    /// - 宿主资源 ID 在后台直接调用 `decode_image_bytes` 解码原始字节（零 Base64 往返）；
    /// - 回填缓存前校验当前选中组件与目标字段值未变化，丢弃陈旧回调。
    pub(super) fn ensure_image(
        &mut self,
        path: &[Segment],
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = path_id(path);
        if value.is_empty()
            || self.form.images.contains_key(&key)
            || self.form.image_loading.contains(&key)
            || self.form.image_attempted.contains(&key)
        {
            return;
        }
        let Some(expected_component_id) = self.form.selected_component.clone() else {
            return;
        };
        self.form.image_attempted.insert(key.clone());
        if value.starts_with("http://") || value.starts_with("https://") {
            return;
        }
        let path_owned = path.to_vec();
        let expected_value = value.to_string();
        self.form.image_loading.insert(key.clone());

        if value.starts_with("data:") {
            let data_url = expected_value.clone();
            let (sender, receiver) = oneshot::channel();
            runtime::spawn_blocking(move || {
                let _ = sender.send(decode_icon(&data_url));
            });
            cx.spawn_in(window, async move |this, cx| {
                let result = receiver.await;
                let _ = this.update_in(cx, |this, _window, cx| {
                    if !should_apply_loaded_image(
                        this.form.selected_component.as_deref(),
                        &expected_component_id,
                        this.value(&path_owned),
                        &expected_value,
                    ) {
                        return;
                    }
                    this.form.image_loading.remove(&key);
                    if let Ok(Some(image)) = result {
                        this.form.image_errors.remove(&key);
                        BoundedImageRegistry::retain_slot(
                            format!("settings:form:{key}"),
                            Arc::clone(&image),
                            cx,
                        );
                        this.form.images.insert(key, image);
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }

        let handle = self.state.get_core_handle();
        let resource_id = expected_value.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = handle
                .resource_get(&resource_id)
                .await
                .map(decode_image_bytes)
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if !should_apply_loaded_image(
                    this.form.selected_component.as_deref(),
                    &expected_component_id,
                    this.value(&path_owned),
                    &expected_value,
                ) {
                    return;
                }
                this.form.image_loading.remove(&key);
                match result {
                    Ok(Ok(Some(image))) => {
                        this.form.image_errors.remove(&key);
                        BoundedImageRegistry::retain_slot(
                            format!("settings:form:{key}"),
                            Arc::clone(&image),
                            cx,
                        );
                        this.form.images.insert(key, image);
                    }
                    Ok(Ok(None)) => {
                        this.form.image_errors.remove(&key);
                        BoundedImageRegistry::release_slot(&format!("settings:form:{key}"), cx);
                    }
                    Ok(Err(error)) => {
                        this.form.image_errors.insert(key, error);
                    }
                    Err(_) => {
                        this.form
                            .image_errors
                            .insert(key, this.tr("settings.imageLoadFailed"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 取已加载的图片预览。
    pub(super) fn image(&self, path: &[Segment]) -> Option<Arc<Image>> {
        self.form.images.get(&path_id(path)).cloned()
    }

    /// 取图片预览加载失败的错误详情（用于图片控件旁内联错误提示）。
    pub(super) fn image_error(&self, path: &[Segment]) -> Option<&str> {
        self.form
            .image_errors
            .get(&path_id(path))
            .map(String::as_str)
    }

    /// 清除图片预览缓存、对应注册表槽位与失败态，供重新上传、重试加载或清空字段使用。
    pub(super) fn clear_image(&mut self, path: &[Segment], cx: &mut App) {
        let key = path_id(path);
        self.form.images.remove(&key);
        BoundedImageRegistry::release_slot(&format!("settings:form:{key}"), cx);
        self.form.image_loading.remove(&key);
        self.form.image_attempted.remove(&key);
        self.form.image_errors.remove(&key);
    }

    /// 开始录制快捷键并把焦点切到设置根视图，确保录制期间按键不被先前输入控件抢占。
    pub(super) fn start_hotkey_recording(
        &mut self,
        path: FieldPath,
        require_modifier: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.form.hotkey_recording = Some(HotkeyRecording {
            path,
            require_modifier,
            need_modifier_hint: false,
        });
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 当前是否正在录制该字段。
    pub(super) fn hotkey_recording(&self, path: &[Segment]) -> bool {
        self.form
            .hotkey_recording
            .as_ref()
            .is_some_and(|recording| recording.path == path)
    }

    /// 当前正在录制的该字段是否需要展示「须包含修饰键」行内提醒。
    pub(super) fn hotkey_need_modifier_hint(&self, path: &[Segment]) -> bool {
        self.form
            .hotkey_recording
            .as_ref()
            .is_some_and(|recording| recording.path == path && recording.need_modifier_hint)
    }

    /// 处理快捷键录制按键。
    pub(super) fn handle_hotkey_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(recording) = self.form.hotkey_recording.clone() else {
            return;
        };
        match record_hotkey_keystroke(&event.keystroke, recording.require_modifier) {
            RecordedHotkeyOutcome::Cancel => {
                self.form.hotkey_recording = None;
                cx.stop_propagation();
                cx.notify();
            }
            RecordedHotkeyOutcome::Clear => {
                self.set_value(&recording.path, Value::String(String::new()), window, cx);
                self.form.hotkey_recording = None;
                cx.stop_propagation();
            }
            RecordedHotkeyOutcome::NeedModifier => {
                if let Some(active) = self.form.hotkey_recording.as_mut() {
                    active.need_modifier_hint = true;
                }
                cx.stop_propagation();
                cx.notify();
            }
            RecordedHotkeyOutcome::ModifierOnly => {
                if let Some(active) = self.form.hotkey_recording.as_mut() {
                    active.need_modifier_hint = false;
                }
                cx.stop_propagation();
                cx.notify();
            }
            RecordedHotkeyOutcome::Ignore => {
                cx.stop_propagation();
            }
            RecordedHotkeyOutcome::Recorded(combo) => {
                self.set_value(&recording.path, Value::String(combo), window, cx);
                self.form.hotkey_recording = None;
                cx.stop_propagation();
            }
        }
    }

    /// 把搜索结果加入数组条目。
    pub(super) fn add_search_result(
        &mut self,
        path: &[Segment],
        target: SearchTarget,
        row: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SearchTarget {
            binding,
            item_schema,
            max_items,
        } = target;
        let Some(row) = row.as_object() else {
            return;
        };
        let value = row
            .get(&binding.value_field)
            .and_then(Value::as_str)
            .unwrap_or_default();
        if value.is_empty() {
            return;
        }
        let mut values = self
            .value(path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if values
            .iter()
            .any(|item| item.get(&binding.value_field).and_then(Value::as_str) == Some(value))
        {
            self.push_settings_notice_toast(
                "search-entry-exists",
                true,
                self.tr("settings.entryExists"),
                window,
                cx,
            );
            return;
        }
        if max_items.is_some_and(|max| values.len() >= max) {
            return;
        }
        let mut entry = schema::default_value(&item_schema);
        if let Value::Object(entry) = &mut entry {
            entry.insert(
                binding.value_field.clone(),
                Value::String(value.to_string()),
            );
            for (source, target) in &binding.field_mapping {
                if let Some(mapped) = row.get(source) {
                    entry.insert(target.clone(), mapped.clone());
                }
            }
        }
        values.push(entry);
        self.set_value(path, Value::Array(values), window, cx);
        self.prepare_action_inputs(window, cx);
    }

    /// 选择路径并写入字段。
    pub(super) fn pick_path(
        &mut self,
        path: FieldPath,
        directory: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = if directory {
            self.tr("settings.pathSelectDirectory")
        } else {
            self.tr("settings.selectPath")
        };
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: !directory,
            directories: directory,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        let field_path = path;
        let input_key = path_id(&field_path);
        let component_id = self.form.selected_component.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let selected = match result {
                Ok(Ok(Some(mut paths))) => paths.pop(),
                _ => None,
            };
            if let Some(selected_path) = selected {
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.form.selected_component != component_id {
                        return;
                    }
                    let text = selected_path.to_string_lossy().into_owned();
                    if let Some(input) = this.form.inputs.get(&input_key) {
                        input.update(cx, |state, cx| {
                            state.set_value(text.clone(), window, cx);
                        });
                    }
                    this.set_value(&field_path, Value::String(text), window, cx);
                });
            }
        })
        .detach();
    }

    /// 选择图片并上传为资源 id。
    pub(super) fn pick_image(
        &mut self,
        path: FieldPath,
        resource_id: String,
        max_size: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(self.tr("settings.imageSelect").into()),
        });
        let handle = self.state.get_core_handle();
        let component_id = self.form.selected_component.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let selected = match result {
                Ok(Ok(Some(mut paths))) => paths.pop(),
                _ => None,
            };
            let Some(selected) = selected else {
                return;
            };
            let (sender, uploaded) = oneshot::channel();
            runtime::spawn(async move {
                let file = selected.to_string_lossy().to_string();
                let _ = sender.send(
                    handle
                        .resource_upload(&resource_id, &file, max_size)
                        .await
                        .map_err(|error| error.to_string()),
                );
            });
            let result = uploaded.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.form.selected_component != component_id {
                    return;
                }
                match result {
                    Ok(Ok(id)) => {
                        this.clear_image(&path, cx);
                        this.set_value(&path, Value::String(id), window, cx);
                        this.push_settings_success_toast(
                            format!("image-upload-{}", path_id(&path)),
                            None,
                            this.tr("settings.imageUploadSuccess"),
                            window,
                            cx,
                        );
                    }
                    Ok(Err(error)) => {
                        let title = this.tr("settings.imageUploadFailed");
                        this.push_settings_error_toast(
                            format!("image-upload-err-{}", path_id(&path)),
                            &title,
                            &error,
                            window,
                            cx,
                        );
                    }
                    Err(_) => {
                        let title = this.tr("settings.imageUploadFailed");
                        this.push_settings_error_toast(
                            format!("image-upload-err-{}", path_id(&path)),
                            &title,
                            &title,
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

    /// 按 schema 预先创建所有输入框，避免渲染期间创建实体。
    pub(in crate::settings) fn prepare_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.form.prepare_inputs(window, cx);
    }

    /// 选择组件后加载 schema 与设置。
    pub(super) fn load_component(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form.load_component(window, cx);
    }

    /// 写入离散字段值并立即提交保存（即时保存策略下零延迟入队）。
    pub(super) fn set_value(
        &mut self,
        path: &[Segment],
        value: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_value_with_cadence(path, value, EditCommitCadence::Instant, window, cx);
    }

    /// 按指定提交节奏写入字段值，记录最近编辑路径、解除非空占位标记并清除旧后端错误提示。
    fn set_value_with_cadence(
        &mut self,
        path: &[Segment],
        value: Value,
        cadence: EditCommitCadence,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.record_field_edited(path);
        clear_pending_stub_for_edit(&mut self.form.pending_new_array_items, path, &value);
        if self.form.selected_component.as_deref() == Some(APPEARANCE_CONFIG_ID)
            && matches!(path, [Segment::Key(key)] if key == "theme")
            && let Some(mode) = value.as_str()
        {
            let host_api = self.state.get_host_api();
            self.form.appearance_preview_dark = theme::resolve_mode_is_dark(mode, &host_api);
        }
        schema::set_value(&mut self.form.draft, path, value);
        self.mark_draft_changed(cadence, window, cx);
    }

    /// 记录最近编辑的字段路径，清除上一轮即时保存失败的内联错误提示，并在触及已删数组时作废单步撤销槽。
    fn record_field_edited(&mut self, path: &[Segment]) {
        self.form.last_edited_path = Some(path.to_vec());
        self.form.last_backend_error = None;
        invalidate_deleted_item_if_touched(&mut self.form.last_deleted_array_item, path);
    }

    /// 刷新草稿脏态（剔除未编辑占位项与瞬态字段）、按节奏触发即时保存并通知重绘。
    fn mark_draft_changed(
        &mut self,
        cadence: EditCommitCadence,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.form.dirty = self.form.compute_dirty();
        self.schedule_immediate_save(cadence, window, cx);
        cx.notify();
    }

    /// 在即时保存失败回滚后，就地把现存输入/滑块/颜色/下拉/字体/模型控件同步回 `self.form.draft`，
    /// 不重建实体以保留当前输入焦点与事件订阅。
    ///
    /// 若某个可选字段在回滚后的 `draft` 中已不存在，则将对应输入框置空、清空颜色选择器或取消下拉选中；
    /// 仍保留在 `invalid_fields` 中的无关非法编辑字段会被跳过，避免破坏用户尚未提交的输入提示。
    fn sync_widgets_to_draft_in_place(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let inputs: Vec<(String, Entity<InputState>)> = self
            .form
            .inputs
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, input) in inputs {
            if self.form.invalid_fields.contains_key(&key) {
                continue;
            }
            let text = resolve_value_at_path_id(&self.form.draft, &key)
                .map(value_text)
                .unwrap_or_default();
            if input.read(cx).value().as_ref() != text {
                input.update(cx, |state, cx| {
                    state.set_value(text, window, cx);
                });
            }
        }
        let sliders: Vec<(String, Entity<SliderState>)> = self
            .form
            .sliders
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, slider) in sliders {
            if self.form.invalid_fields.contains_key(&key) {
                continue;
            }
            let next_val = resolve_value_at_path_id(&self.form.draft, &key)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite());
            slider.update(cx, |state, cx| {
                let target = next_val
                    .map(|num| num.clamp(state.min_value() as f64, state.max_value() as f64) as f32)
                    .unwrap_or_else(|| state.min_value());
                if (state.value().end() - target).abs() > f32::EPSILON {
                    state.set_value(target, window, cx);
                }
            });
        }
        let pickers: Vec<(String, Entity<ColorPickerState>)> = self
            .form
            .color_pickers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, picker) in pickers {
            if self.form.invalid_fields.contains_key(&key) {
                continue;
            }
            let text = resolve_value_at_path_id(&self.form.draft, &key)
                .map(value_text)
                .unwrap_or_default();
            if let Some(hsla) = parse_color_edit(&text) {
                picker.update(cx, |state, cx| {
                    state.set_value(hsla, window, cx);
                });
            } else {
                picker.update(cx, |state, cx| {
                    state.clear_value(window, cx);
                });
            }
        }
        let selects: Vec<(String, Entity<SelectState<SearchableVec<SelectOptionItem>>>)> = self
            .form
            .select_states
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, select) in selects {
            if self.form.invalid_fields.contains_key(&key) {
                continue;
            }
            let current = resolve_value_at_path_id(&self.form.draft, &key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            select.update(cx, |state, cx| {
                if current.is_empty() {
                    state.set_selected_index(None, window, cx);
                } else {
                    state.set_selected_value(&current, window, cx);
                }
            });
        }
        let font_selects: Vec<(String, Entity<SelectState<SearchableVec<String>>>)> = self
            .form
            .font_selects
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, select) in font_selects {
            if self.form.invalid_fields.contains_key(&key) {
                continue;
            }
            let current = resolve_value_at_path_id(&self.form.draft, &key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            select.update(cx, |state, cx| {
                if current.is_empty() {
                    state.set_selected_index(None, window, cx);
                } else {
                    state.set_selected_value(&current, window, cx);
                }
            });
        }
        self.refresh_form_model_pickers(window, cx);
    }

    /// 写入动作结果并同步已创建的文本输入框、滑块、颜色选择器与模型下拉控件。
    fn write_action_value(
        &mut self,
        path: &[Segment],
        value: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = match &value {
            Value::Null | Value::String(_) | Value::Number(_) | Value::Bool(_) => {
                Some(value_text(&value))
            }
            Value::Array(_) | Value::Object(_) => None,
        };
        if let (Some(text), Some(input)) = (text, self.input(path)) {
            input.update(cx, |state, cx| {
                state.set_value(text.clone(), window, cx);
            });
            let key = path_id(path);
            if let Some(picker) = self.form.color_pickers.get(&key).cloned() {
                if let Some(hsla) = parse_color_edit(&text) {
                    self.form.invalid_fields.remove(&key);
                    picker.update(cx, |state, cx| {
                        state.set_value(hsla, window, cx);
                    });
                } else {
                    self.form
                        .invalid_fields
                        .insert(key, "settings.colorInvalid");
                }
            } else {
                self.form.invalid_fields.remove(&key);
            }
        }
        let key = path_id(path);
        if let Some(slider) = self.form.sliders.get(&key).cloned() {
            let num = value.as_f64().filter(|n| n.is_finite());
            slider.update(cx, |state, cx| {
                let target = num
                    .map(|n| n.clamp(state.min_value() as f64, state.max_value() as f64) as f32)
                    .unwrap_or_else(|| state.min_value());
                state.set_value(target, window, cx);
            });
        }
        self.set_value(path, value, window, cx);
        if self.form.model_selects.contains_key(&key) {
            self.sync_single_model_select(&key, window, cx);
        }
    }

    /// 为动作追加的数组条目创建输入框。
    fn prepare_action_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prepare_inputs(window, cx);
    }

    /// 即时保存策略下，按 `cadence` 零延迟直接提交或防抖提交当前 draft；
    /// 存在非法格式输入或已回退到干净且无在途写盘状态时取消在途防抖并暂缓保存。
    fn schedule_immediate_save(
        &mut self,
        cadence: EditCommitCadence,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(schema) = self.form.schema.as_ref() else {
            return;
        };
        self.form.immediate_revision = self.form.immediate_revision.wrapping_add(1);
        if !should_schedule_immediate_save(
            schema::is_immediate(&schema.contribution),
            &self.form.invalid_fields,
        ) {
            return;
        }
        if !self.form.dirty && !self.form.is_save_in_flight(&schema.component_id) {
            if self.form.save_state == SaveIndicator::Saved {
                self.form.save_state = SaveIndicator::Idle;
            }
            return;
        }
        match cadence {
            EditCommitCadence::Instant => {
                let _ = self.form.submit_save_with_flush(None, window, cx);
            }
            EditCommitCadence::Debounced(delay_ms) => {
                if self.form.save_state == SaveIndicator::Saved {
                    self.form.save_state = SaveIndicator::Idle;
                }
                let revision = self.form.immediate_revision;
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(delay_ms))
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.form.immediate_revision == revision && this.form.dirty {
                            this.save(window, cx);
                        }
                    });
                })
                .detach();
            }
        }
    }
}

/// 计算组件表单保存失败通知的去重键与正文；跨组件后台失败时附带组件显示名。
///
/// 参数：`component_id` - 失败保存所属组件 ID；`component_name` - 跨组件时解析出的本地化显示名；
/// `same_component` - 当前视图是否仍停留在同一组件；`error` - 后端错误信息。
/// 返回：`(toast_key, detail)` 二元组，其中 `toast_key` 按组件 ID 唯一去重。
fn format_form_save_error_notification(
    component_id: &str,
    component_name: Option<&str>,
    same_component: bool,
    error: &str,
) -> (String, String) {
    let key = format!("form-save-{component_id}");
    let detail = if same_component {
        error.to_string()
    } else {
        let label = component_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(component_id);
        if error.is_empty() {
            label.to_string()
        } else {
            format!("{label}: {error}")
        }
    };
    (key, detail)
}

/// 将 `(value, label)` 候选列表构造成下拉选项条目，并在当前已保存值缺失时保留保底条目。
///
/// 参数：options - 候选 `(value, label)` 列表；current - 当前草稿值；
///       show_detail - 是否提取次要标识（如 `{provider}/{name}` 中的提供方前缀）。
/// 返回：供 `SearchableVec<SelectOptionItem>` 使用的条目列表。
pub(super) fn build_select_items(
    options: &[(String, String)],
    current: &str,
    show_detail: bool,
) -> Vec<SelectOptionItem> {
    let mut items: Vec<SelectOptionItem> = options
        .iter()
        .map(|(value, raw_label)| {
            let label = if raw_label.is_empty() {
                value.clone()
            } else {
                raw_label.clone()
            };
            let detail = if show_detail && !value.is_empty() && value != &label {
                if let Some((_, model_label)) = label.split_once(" · ") {
                    // 消费方下拉标签已含「提供商 · 模型名」，仅当自定义显示别名与模型 ID 不同时展示裸模型 ID，避免重复提供方前缀。
                    let model_segment = value
                        .split_once('/')
                        .map(|(_, rest)| rest)
                        .unwrap_or(value.as_str());
                    if model_label == model_segment {
                        None
                    } else {
                        Some(model_segment.to_string())
                    }
                } else {
                    // `provider/name` 形式只展示提供方前缀，避免在窄下拉框里重复冗长模型名。
                    let suffix = format!("/{label}");
                    let secondary = value
                        .strip_suffix(&suffix)
                        .filter(|prefix| !prefix.is_empty())
                        .unwrap_or(value.as_str());
                    Some(secondary.to_string())
                }
            } else {
                None
            };
            SelectOptionItem {
                value: value.clone(),
                label,
                detail,
            }
        })
        .collect();
    if !current.is_empty() && !items.iter().any(|item| item.value == current) {
        items.push(SelectOptionItem {
            value: current.to_string(),
            label: current.to_string(),
            detail: None,
        });
    }
    items
}

/// 主从详情预览条目「编辑覆盖」弹窗视图（仅限 `settings::form` 内部使用）。
struct DetailOverrideDialogView {
    /// 内核状态引用（供本地化译文读取）。
    state: Arc<AppState>,
    /// 条目匹配键只读展示值（如书签 URL）。
    item_key: String,
    /// 条目原始标题只读展示值。
    original_title: String,
    /// 自定义标题输入框实体。
    custom_title_input: Entity<InputState>,
    /// 是否排除该条目。
    excluded: bool,
}

impl DetailOverrideDialogView {
    /// 构造主从详情条目覆盖编辑弹窗视图。
    ///
    /// 参数：`state` - 内核状态；`item_key` - 匹配键值；`original_title` - 原始标题；
    /// `excluded` - 初始排除态；`custom_title` - 初始自定义标题；`window`/`cx` - GPUI 上下文。
    fn new(
        state: Arc<AppState>,
        item_key: String,
        original_title: String,
        excluded: bool,
        custom_title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder = tr(&state, "settings.detailCustomTitlePlaceholder");
        let custom_title_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(custom_title)
        });
        Self {
            state,
            item_key,
            original_title,
            custom_title_input,
            excluded,
        }
    }
}

impl Render for DetailOverrideDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let url_label = tr(&self.state, "settings.detailUrl");
        let orig_label = tr(&self.state, "settings.detailOriginalTitle");
        let custom_label = tr(&self.state, "settings.detailCustomTitle");
        let excluded_label = tr(&self.state, "settings.detailExcluded");
        let mono = cx.theme().mono_font_family.clone();

        v_flex()
            .gap_3()
            .w_full()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(url_label),
                    )
                    .child(
                        div()
                            .px_2p5()
                            .py_1p5()
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().muted)
                            .font_family(mono)
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .overflow_hidden()
                            .truncate()
                            .child(self.item_key.clone()),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(orig_label),
                    )
                    .child(
                        div()
                            .px_2p5()
                            .py_1p5()
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().muted)
                            .text_sm()
                            .text_color(cx.theme().foreground)
                            .overflow_hidden()
                            .truncate()
                            .child(self.original_title.clone()),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(custom_label),
                    )
                    .child(Input::new(&self.custom_title_input).w_full()),
            )
            .child(
                Checkbox::new("detail-override-excluded")
                    .checked(self.excluded)
                    .label(excluded_label)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.excluded = *checked;
                        cx.notify();
                    })),
            )
    }
}

/// 校验异步图片加载回调返回时，视图是否仍停留在发起请求时的组件且目标字段值未发生变更。
///
/// 参数：`current_component` - 当前选中组件 ID；`expected_component` - 发起加载时的组件 ID；
/// `current_value` - 当前表单草稿中该路径的字段 JSON 值；`expected_value` - 发起加载时的字段文本值。
/// 返回：组件与字段值均一致时返回 `true`，否则返回 `false`（丢弃陈旧回调结果）。
fn should_apply_loaded_image(
    current_component: Option<&str>,
    expected_component: &str,
    current_value: Option<&Value>,
    expected_value: &str,
) -> bool {
    current_component == Some(expected_component)
        && current_value.map(value_text).as_deref() == Some(expected_value)
}

/// 标准化 `detail_action` 覆盖匹配键：去首尾空白、移除非协议末尾 `/`，并转小写（与 `BookmarkSource::normalize_url` 一致）。
///
/// 参数：`raw` - 原始键值字符串。
/// 返回：标准化后的小写匹配键。
pub(super) fn normalize_detail_match_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let trimmed = if trimmed.ends_with('/') && !trimmed.ends_with("://") {
        &trimmed[..trimmed.len() - 1]
    } else {
        trimmed
    };
    trimmed.to_lowercase()
}

/// 将 `detail_action` 覆盖数组按标准化 `match_key` 预建 O(1) 哈希索引（保留同键首次出现记录）。
///
/// 参数：`overrides` - 覆盖条目 JSON 切片；`match_key` - 匹配字段名（如 `"url"`）。
/// 返回：`标准化键 -> (excluded, 非空 custom_title)` 映射表。
pub(super) fn build_detail_override_index(
    overrides: &[Value],
    match_key: &str,
) -> HashMap<String, (bool, Option<String>)> {
    let mut index = HashMap::with_capacity(overrides.len());
    for entry in overrides {
        let Some(entry_key) = entry.get(match_key).and_then(Value::as_str) else {
            continue;
        };
        let normalized = normalize_detail_match_key(entry_key);
        index.entry(normalized).or_insert_with(|| {
            let excluded = entry
                .get("excluded")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let custom_title = entry
                .get("custom_title")
                .and_then(Value::as_str)
                .filter(|title| !title.is_empty())
                .map(str::to_string);
            (excluded, custom_title)
        });
    }
    index
}

/// 在覆盖数组中按标准化 `match_key` 查找匹配项。
///
/// 参数：`overrides` - 覆盖条目 JSON 切片；`match_key` - 匹配字段名；`item_key` - 目标条目键值。
/// 返回：命中时返回 `Some((下标, excluded, custom_title))`，未命中返回 `None`。
pub(super) fn find_detail_override(
    overrides: &[Value],
    match_key: &str,
    item_key: &str,
) -> Option<(usize, bool, String)> {
    let needle = normalize_detail_match_key(item_key);
    overrides.iter().enumerate().find_map(|(index, entry)| {
        let entry_key = entry.get(match_key).and_then(Value::as_str)?;
        if normalize_detail_match_key(entry_key) != needle {
            return None;
        }
        let excluded = entry
            .get("excluded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let custom_title = entry
            .get("custom_title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Some((index, excluded, custom_title))
    })
}

/// 向覆盖数组写入或更新单条覆盖记录；当既不排除且自定义标题为空时自动移除冗余条目。
///
/// 参数：`overrides` - 可变覆盖条目列表；`match_key` - 匹配字段名；`item_key` - 条目原始键值；
/// `excluded` - 是否排除；`custom_title` - 自定义标题。
pub(super) fn upsert_detail_override(
    overrides: &mut Vec<Value>,
    match_key: &str,
    item_key: &str,
    excluded: bool,
    custom_title: &str,
) {
    let normalized_title = custom_title.trim();
    let existing = find_detail_override(overrides, match_key, item_key).map(|(idx, _, _)| idx);
    if !excluded && normalized_title.is_empty() {
        if let Some(index) = existing {
            overrides.remove(index);
        }
        return;
    }
    let mut entry = existing
        .and_then(|index| overrides.get(index))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    entry.insert(match_key.to_string(), Value::String(item_key.to_string()));
    entry.insert("excluded".to_string(), Value::Bool(excluded));
    entry.insert(
        "custom_title".to_string(),
        Value::String(normalized_title.to_string()),
    );
    if let Some(index) = existing {
        overrides[index] = Value::Object(entry);
    } else {
        overrides.push(Value::Object(entry));
    }
}

/// 从 `detail_action` 返回值中提取预览条目数组（兼容直接数组或包含数组字段的对象）。
///
/// 参数：`value` - `execute_config_action` 返回的 JSON 值。
/// 返回：提取出的预览条目列表。
pub(super) fn extract_detail_preview_items(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        Value::Object(map) => map
            .into_values()
            .find_map(|val| match val {
                Value::Array(items) => Some(items),
                _ => None,
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// 从 `execute_config_action` 返回的 JSON 对象解析结构化诊断反馈。
/// 参数：value - 动作返回值。
/// 返回：`message` 或 `details` 至少一项非空时返回 `Some(ActionFeedback)`；否则返回 None。
pub(super) fn parse_action_feedback(value: &Value) -> Option<ActionFeedback> {
    let obj = value.as_object()?;
    let success = obj.get("success").and_then(Value::as_bool).unwrap_or(true);
    let message = obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let details: Vec<String> = obj
        .get("details")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if message.trim().is_empty() && details.is_empty() {
        return None;
    }
    Some(ActionFeedback {
        success,
        message,
        details,
    })
}

/// 判断字段是否应渲染为纯动作按钮行（省略占位空文本框）。
/// 参数：widget - 解析后的控件提示；action - 字段动作绑定。
/// 返回：控件为 `WidgetHint::Text` 且绑定了 `transient: true` 的副作用动作时返回 true。
pub(super) fn is_transient_effect_button_only(
    widget: &WidgetHint,
    action: Option<&FieldAction>,
) -> bool {
    matches!(widget, WidgetHint::Text)
        && matches!(action, Some(FieldAction::Effect(binding)) if binding.transient)
}

/// 判断 `FieldAction::Effect` 的返回对象是否应回写对应字段的草稿值。
/// 参数：binding - 副作用动作绑定；field_key - 当前字段键名。
/// 返回：非瞬态字段，或带非空输入映射且字段键非诊断保留键时返回 true；纯诊断动作返回 false。
pub(super) fn should_write_effect_field(binding: &EffectActionBinding, field_key: &str) -> bool {
    !binding.transient
        || (!binding.field_mapping.is_empty()
            && !matches!(field_key, "success" | "message" | "details"))
}

/// 提取原语数组条目的路径选择模式。
/// 参数：schema - 数组字段 schema。
/// 返回：元素为字符串且 `item_widget` 为 `WidgetHint::Path { mode }` 时返回 `Some(mode)`，否则返回 None。
pub(super) fn array_item_path_mode(schema: &SchemaNode) -> Option<PathMode> {
    let SchemaKind::Array {
        items, item_widget, ..
    } = &schema.kind
    else {
        return None;
    };
    if !matches!(items.kind, SchemaKind::String { .. }) {
        return None;
    }
    match item_widget {
        Some(WidgetHint::Path { mode }) => Some(*mode),
        _ => None,
    }
}

/// 对分类下的组件页签进行稳定排序：按 `(priority, component_id)` 升序。
///
/// 参数：components - 待排序的组件列表切片。
pub(in crate::settings) fn sort_category_components(components: &mut [ComponentInfo]) {
    components.sort_by(|a, b| {
        (a.priority, a.component_id.as_str()).cmp(&(b.priority, b.component_id.as_str()))
    });
}

/// 解析颜色字段手工输入文本（支持 `#RGB`、`#RRGGBB`、`#RRGGBBAA`、`rgb(...)`、`rgba(...)`）。
///
/// 参数：text - 用户输入的颜色字符串。
/// 返回：格式合法返回 `Some(Hsla)`；不完整或非法输入返回 `None`。
pub(super) fn parse_color_edit(text: &str) -> Option<Hsla> {
    theme::parse_css_color(text)
}

/// 处理颜色字段手工编辑：合法时更新草稿并清除非法标记，非法时保留最后一次合法草稿并写入内联错误 key。
///
/// 参数：`draft` - 当前组件草稿 JSON；`invalid_fields` - 非法字段映射表；
/// `path` - 字段路径；`text` - 当前输入文本。
/// 返回：格式合法时返回 `Some(Hsla)`；非法时返回 `None`。
pub(super) fn apply_color_edit(
    draft: &mut Value,
    invalid_fields: &mut HashMap<String, &'static str>,
    path: &[Segment],
    text: &str,
) -> Option<Hsla> {
    let key = path_id(path);
    match parse_color_edit(text) {
        Some(hsla) => {
            invalid_fields.remove(&key);
            schema::set_value(draft, path, Value::String(text.to_string()));
            Some(hsla)
        }
        None => {
            invalid_fields.insert(key, "settings.colorInvalid");
            None
        }
    }
}

/// 处理浮点数或整数字段手工编辑：合法时更新草稿并清除非法标记，非法时保留最后一次合法草稿并写入内联错误 key。
///
/// 参数：`draft` - 当前组件草稿 JSON；`invalid_fields` - 非法字段映射表；
/// `path` - 字段路径；`text` - 当前输入文本；`integer` - 为 `true` 时按 `i64` 校验，否则按有限 `f64` 校验；
/// `nullable` - 为 `true` 时空白输入写回 `Value::Null` 并清除错误标记。
/// 返回：格式合法时返回 `true`，否则返回 `false`。
pub(super) fn apply_numeric_edit(
    draft: &mut Value,
    invalid_fields: &mut HashMap<String, &'static str>,
    path: &[Segment],
    text: &str,
    integer: bool,
    nullable: bool,
) -> bool {
    let key = path_id(path);
    if nullable && text.trim().is_empty() {
        invalid_fields.remove(&key);
        schema::set_value(draft, path, Value::Null);
        return true;
    }
    if integer {
        match text.trim().parse::<i64>() {
            Ok(number) => {
                invalid_fields.remove(&key);
                schema::set_value(draft, path, json!(number));
                true
            }
            Err(_) => {
                invalid_fields.insert(key, "settings.invalidInteger");
                false
            }
        }
    } else {
        match text.trim().parse::<f64>() {
            Ok(number) if number.is_finite() => {
                invalid_fields.remove(&key);
                schema::set_value(draft, path, json!(number));
                true
            }
            _ => {
                invalid_fields.insert(key, "settings.invalidNumber");
                false
            }
        }
    }
}

/// 校验当前表单是否允许保存：存在任意处于非法编辑态的字段（颜色/浮点数/整数）时拒绝保存，
/// 避免静默丢弃可见输入或覆盖有效配置。
///
/// 参数：`invalid_fields` - 非法字段路径键与错误文案 key 映射。
/// 返回：允许保存返回 `Ok(())`；被阻止时按字典序首字段返回对应的错误 i18n key。
pub(super) fn validate_can_save(
    invalid_fields: &HashMap<String, &'static str>,
) -> Result<(), &'static str> {
    match invalid_fields
        .iter()
        .min_by_key(|(key, _)| key.as_str())
        .map(|(_, err_key)| *err_key)
    {
        Some(err_key) => Err(err_key),
        None => Ok(()),
    }
}

/// 判断即时保存组件是否可以安排防抖写盘：仅在启用即时保存且无非法格式字段时返回 `true`。
///
/// 参数：`is_immediate` - 当前组件是否采用即时保存策略；`invalid_fields` - 非法字段映射表。
/// 返回：可安排防抖保存返回 `true`，否则返回 `false`。
pub(super) fn should_schedule_immediate_save(
    is_immediate: bool,
    invalid_fields: &HashMap<String, &'static str>,
) -> bool {
    is_immediate && validate_can_save(invalid_fields).is_ok()
}

/// 判断组件设置当前是否存在未保存草稿或未修正的非法格式输入。
///
/// 参数：`dirty` - 草稿是否偏离已保存值；`invalid_fields` - 非法字段映射表。
/// 返回：存在任意待处理编辑态时返回 `true`。
pub(in crate::settings) fn has_pending_component_edits(
    dirty: bool,
    invalid_fields: &HashMap<String, &'static str>,
) -> bool {
    dirty || !invalid_fields.is_empty()
}

/// 判断设置内容区底部「保存/丢弃」操作条是否应当显示。
///
/// 参数：`page` - 当前激活页面；`dirty` - 草稿是否偏离已保存值；
/// `invalid_fields` - 非法字段映射表；`is_immediate` - 当前组件是否为即时保存策略。
/// 返回：在组件设置页且存在未保存修改（非即时保存）或非法格式输入时返回 `true`。
pub(super) fn should_show_dirty_bar(
    page: Page,
    dirty: bool,
    invalid_fields: &HashMap<String, &'static str>,
    is_immediate: Option<bool>,
) -> bool {
    if page != Page::Component {
        return false;
    }
    let Some(is_immediate) = is_immediate else {
        return false;
    };
    !invalid_fields.is_empty() || (dirty && !is_immediate)
}

/// 按 `path_id` 键（`/` 分隔的对象键或数组下标）在 JSON 配置树中定位字段值。
///
/// 参数：`root` - 草稿 JSON 根节点；`id` - `path_id` 生成的稳定路径键。
/// 返回：命中时返回字段值引用，结构不匹配或缺失时返回 `None`。
fn resolve_value_at_path_id<'a>(root: &'a Value, id: &str) -> Option<&'a Value> {
    if id.is_empty() {
        return Some(root);
    }
    let mut current = root;
    for segment in id.split('/') {
        current = match current {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// 即时保存失败回滚时需更新的表单状态引用集合（仅限 `settings::form` 内部与单元测试使用）。
struct ImmediateRollbackState<'a> {
    /// 当前本地编辑草稿 JSON。
    draft: &'a mut Value,
    /// 最近一次已确认落盘的配置快照 JSON。
    saved: &'a mut Value,
    /// 表单是否存在尚未落盘的修改。
    dirty: &'a mut bool,
    /// 当前顶栏保存状态指示器。
    save_state: &'a mut SaveIndicator,
    /// 防抖递增修订号（失败时递增以作废已排队的旧防抖回调）。
    immediate_revision: &'a mut u64,
    /// 非法格式字段映射表（局部回滚时仅移除被回滚字段自身及其子路径条目）。
    invalid_fields: &'a mut HashMap<String, &'static str>,
    /// 尚未填入非空内容的空白数组占位项索引（回滚时同步清理失效占位）。
    pending_new_array_items: &'a mut HashMap<String, usize>,
    /// 最近一次被删除的数组条目单步撤销快照（全量回滚时清空，局部回滚仅在触及回滚路径时清空）。
    last_deleted_array_item: &'a mut Option<DeletedArrayItem>,
    /// 最近一次即时保存失败时挂回对应字段的错误信息。
    last_backend_error: &'a mut Option<(FieldPath, String)>,
    /// 当前表单记录的最近一次用户编辑字段路径。
    last_edited_path: Option<&'a FieldPath>,
}

/// 将 `draft` 中指定路径的字段值恢复为 `saved` 中对应的值；
/// 若 `saved` 中缺失该键则移除 `draft` 中的对应键（涉及缺失数组下标时回退恢复顶层字段，避免下标错位）。
///
/// 参数：`draft` - 待修改的草稿 JSON；`saved` - 已确认落盘的基准快照；`path` - 待回滚字段路径。
/// 返回：实际完成回滚的字段路径（供清理匹配的 `invalid_fields` 条目）。
fn restore_field_from_saved<'a>(
    draft: &mut Value,
    saved: &Value,
    path: &'a [Segment],
) -> &'a [Segment] {
    if let Some(saved_value) = schema::value_at(saved, path) {
        schema::set_value(draft, path, saved_value.clone());
        return path;
    }
    if path.is_empty() {
        *draft = saved.clone();
        return path;
    }
    if path.iter().any(|seg| matches!(seg, Segment::Index(_))) {
        let top = &path[..1];
        if let Some(saved_top) = schema::value_at(saved, top) {
            schema::set_value(draft, top, saved_top.clone());
        } else if let (Some(Segment::Key(key)), Some(map)) = (top.first(), draft.as_object_mut()) {
            map.remove(key);
        }
        return top;
    }
    let parent = &path[..path.len() - 1];
    if let (Some(Segment::Key(leaf)), Some(parent_val)) = (path.last(), value_at_mut(draft, parent))
        && let Some(map) = parent_val.as_object_mut()
    {
        map.remove(leaf);
    }
    path
}

/// 在 JSON 树中按 `path` 获取可变引用（缺失时不创建容器）。
///
/// 参数：`root` - JSON 根节点；`path` - 字段路径。
/// 返回：命中时返回可变引用，否则返回 `None`。
fn value_at_mut<'a>(root: &'a mut Value, path: &[Segment]) -> Option<&'a mut Value> {
    let mut current = root;
    for segment in path {
        current = match segment {
            Segment::Key(key) => current.get_mut(key)?,
            Segment::Index(index) => current.get_mut(*index)?,
        };
    }
    Some(current)
}

/// 在即时保存失败后执行纯状态回滚，并按需作废挂起的旧防抖定时器。
///
/// 当在途写盘失败期间用户尚未编辑其他字段（或无单一失败字段路径）时，完整回滚 `draft` 至最新已确认 `saved`，
/// 清空 `invalid_fields`、`pending_new_array_items` 与 `last_deleted_array_item`，并递增 `immediate_revision`
/// 以作废旧防抖；若用户已在途期间编辑了其他字段 `B`，则仅局部回滚失败请求记录的 `failed_edited_path`，
/// 保留 `B` 的未提交编辑与无关 `invalid_fields`，仅清理与实际回滚路径 `reverted` 匹配的
/// `invalid_fields`、`pending_new_array_items` 及触及该路径的 `last_deleted_array_item`，并将后端错误准确归因给
/// `failed_edited_path`。当局部回滚后仍有有效未提交修改（`dirty && invalid_fields.is_empty()`）时，
/// 保留 `immediate_revision` 不变以免打断字段 `B` 已排队的防抖保存定时器；否则递增以作废陈旧回调。
///
/// 参数：
/// - `state`：需更新的表单可变状态引用集合；
/// - `contribution`：组件配置契约（用于剥离瞬态字段后重算 `dirty`）；
/// - `failed_edited_path`：失败请求入队时快照的编辑字段路径；
/// - `last_succeeded_values`：同批次前序写盘已成功落盘的快照（存在时同步推进 `saved`）；
/// - `error`：后端返回的错误描述文本。
///
/// 返回：无。
fn apply_immediate_save_failure(
    state: &mut ImmediateRollbackState<'_>,
    contribution: &SettingsContribution,
    failed_edited_path: Option<&FieldPath>,
    last_succeeded_values: Option<Value>,
    error: &str,
) {
    if let Some(last_saved) = last_succeeded_values {
        *state.saved = last_saved;
    }
    *state.save_state = SaveIndicator::Idle;

    let preserved_newer_edit =
        failed_edited_path.is_some() && failed_edited_path != state.last_edited_path;
    if preserved_newer_edit {
        let failed_path = failed_edited_path.expect("checked is_some above");
        let reverted = restore_field_from_saved(state.draft, state.saved, failed_path);
        let reverted_id = path_id(reverted);
        let reverted_prefix = format!("{reverted_id}/");
        state
            .invalid_fields
            .retain(|key, _| key != &reverted_id && !key.starts_with(&reverted_prefix));
        state
            .pending_new_array_items
            .retain(|key, _| key != &reverted_id && !key.starts_with(&reverted_prefix));
        invalidate_deleted_item_if_touched(state.last_deleted_array_item, reverted);
        *state.dirty = contribution.strip_transient(strip_pending_empty_stubs(
            state.draft,
            state.pending_new_array_items,
        )) != *state.saved;
    } else {
        *state.draft = state.saved.clone();
        *state.dirty = false;
        state.invalid_fields.clear();
        state.pending_new_array_items.clear();
        *state.last_deleted_array_item = None;
    }

    if !(preserved_newer_edit && *state.dirty && state.invalid_fields.is_empty()) {
        *state.immediate_revision = state.immediate_revision.wrapping_add(1);
    }

    *state.last_backend_error = failed_edited_path
        .or(state.last_edited_path)
        .cloned()
        .map(|path| (path, error.to_string()));
}

/// 在异步保存成功后，仅当本次成功保存覆盖了出错字段（或为无单一字段路径的整表单提交）时清除 `last_backend_error`。
///
/// 参数：`last_backend_error` - 当前挂在某个字段上的后端错误；
/// `succeeded_edited_path` - 本次成功保存请求入队时快照的编辑字段路径（`None` 表示整表单提交）。
/// 返回：无。
fn clear_backend_error_on_save_success(
    last_backend_error: &mut Option<(FieldPath, String)>,
    succeeded_edited_path: Option<&FieldPath>,
) {
    let should_clear = match (last_backend_error.as_ref(), succeeded_edited_path) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some((err_path, _)), Some(saved_path)) => err_path == saved_path,
    };
    if should_clear {
        *last_backend_error = None;
    }
}

/// 判断是否允许删除数组指定下标元素：未编辑占位项始终允许直接移除；
/// 其余条目按剔除未编辑占位项后的有效长度校验 `min_items`。
///
/// 参数：`pending` - 未编辑占位项映射表；`array_key` - 数组 `path_id` 键；
/// `total_len` - 草稿数组当前总长度；`index` - 待删除元素下标；`min_items` - schema 最小条目数约束。
/// 返回：允许删除返回 `true`，受 `min_items` 限制禁止删除返回 `false`。
pub(super) fn can_remove_array_item(
    pending: &HashMap<String, usize>,
    array_key: &str,
    total_len: usize,
    index: usize,
    min_items: Option<usize>,
) -> bool {
    let pending_ix = pending.get(array_key).copied().filter(|&ix| ix < total_len);
    if pending_ix == Some(index) {
        return true;
    }
    let Some(min) = min_items else {
        return true;
    };
    let effective_len = total_len - usize::from(pending_ix.is_some());
    effective_len > min
}

/// 按 `path_id` 键（`/` 分隔的对象键或数组下标）在可变 JSON 配置树中定位目标节点。
///
/// 参数：`root` - 可变草稿 JSON 根节点；`id` - `path_id` 生成的稳定路径键。
/// 返回：命中时返回可变引用，结构不匹配或缺失时返回 `None`。
fn value_at_path_id_mut<'a>(root: &'a mut Value, id: &str) -> Option<&'a mut Value> {
    if id.is_empty() {
        return Some(root);
    }
    let mut current = root;
    for segment in id.split('/') {
        current = match current {
            Value::Object(map) => map.get_mut(segment)?,
            Value::Array(items) => items.get_mut(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// 从待比较或待落盘的草稿快照中剔除所有尚未编辑的空白数组占位条目。
///
/// 按路径深度降序、下标降序移除，确保嵌套数组场景下各占位下标互不干扰。
///
/// 参数：`draft` - 当前本地编辑草稿 JSON；`pending` - `数组路径键 -> 未编辑占位下标` 映射。
/// 返回：剔除未编辑占位项后的快照副本。
fn strip_pending_empty_stubs(draft: &Value, pending: &HashMap<String, usize>) -> Value {
    if pending.is_empty() {
        return draft.clone();
    }
    let mut stripped = draft.clone();
    let mut entries: Vec<(&str, usize)> = pending
        .iter()
        .map(|(key, &index)| (key.as_str(), index))
        .collect();
    entries.sort_by(|(a_key, a_ix), (b_key, b_ix)| {
        let a_depth = a_key.split('/').count();
        let b_depth = b_key.split('/').count();
        b_depth.cmp(&a_depth).then_with(|| b_ix.cmp(a_ix))
    });
    for (array_key, index) in entries {
        if let Some(Value::Array(items)) = value_at_path_id_mut(&mut stripped, array_key)
            && index < items.len()
        {
            items.remove(index);
        }
    }
    stripped
}

/// 向草稿数组追加一条默认空白占位项并登记到 `pending`；若同数组已有未编辑占位项则直接复用其下标。
///
/// 参数：`draft` - 可变草稿 JSON；`pending` - 未编辑占位项映射表；
/// `path` - 数组字段路径；`default_item` - schema 生成的默认条目值。
/// 返回：`(占位项下标, 是否实际追加了新条目)`。
fn add_pending_array_stub(
    draft: &mut Value,
    pending: &mut HashMap<String, usize>,
    path: &[Segment],
    default_item: Value,
) -> (usize, bool) {
    let key = path_id(path);
    let mut values = schema::value_at(draft, path)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(&existing_ix) = pending.get(&key)
        && existing_ix < values.len()
    {
        return (existing_ix, false);
    }
    let new_index = values.len();
    values.push(default_item);
    schema::set_value(draft, path, Value::Array(values));
    pending.insert(key, new_index);
    (new_index, true)
}

/// 判断写入占位数组条目的编辑值是否包含非空有效内容。
///
/// 参数：`value` - 用户编辑写入的 JSON 值。
/// 返回：非空字符串、非空容器、布尔或数值返回 `true`；`null` 与空白字符串返回 `false`。
fn is_non_empty_stub_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => map.values().any(is_non_empty_stub_value),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

/// 当非空编辑命中某个未编辑占位项（自身或其子字段）时，移除该占位标记使其参与正常持久化。
///
/// 参数：`pending` - 未编辑占位项映射表；`path` - 本次编辑字段路径；`value` - 写入的值。
fn clear_pending_stub_for_edit(
    pending: &mut HashMap<String, usize>,
    path: &[Segment],
    value: &Value,
) {
    if pending.is_empty() || !is_non_empty_stub_value(value) {
        return;
    }
    let mut matched_keys = Vec::new();
    for (idx, segment) in path.iter().enumerate() {
        let Segment::Index(seg_ix) = segment else {
            continue;
        };
        let array_key = path_id(&path[..idx]);
        if pending.get(&array_key) == Some(seg_ix) {
            matched_keys.push(array_key);
        }
    }
    for key in matched_keys {
        pending.remove(&key);
    }
}

/// 数组移除指定下标元素后，同步移除或前移 `pending` 中受影响的同层及嵌套占位下标。
///
/// 参数：`pending` - 未编辑占位项映射表；`array_path` - 发生删除的数组路径；`removed_index` - 被删下标。
fn adjust_pending_on_array_remove(
    pending: &mut HashMap<String, usize>,
    array_path: &[Segment],
    removed_index: usize,
) {
    if pending.is_empty() {
        return;
    }
    let array_key = path_id(array_path);
    let prefix = format!("{array_key}/");
    let old_entries = std::mem::take(pending);
    for (key, stub_ix) in old_entries {
        if key == array_key {
            if removed_index == stub_ix {
                continue;
            }
            let next_ix = if removed_index < stub_ix {
                stub_ix - 1
            } else {
                stub_ix
            };
            pending.insert(key, next_ix);
        } else if let Some(rest) = key.strip_prefix(&prefix) {
            let (first, tail) = match rest.split_once('/') {
                Some((f, t)) => (f, Some(t)),
                None => (rest, None),
            };
            if let Ok(item_ix) = first.parse::<usize>() {
                if item_ix == removed_index {
                    continue;
                }
                let next_item_ix = if item_ix > removed_index {
                    item_ix - 1
                } else {
                    item_ix
                };
                let next_key = match tail {
                    Some(t) => format!("{array_key}/{next_item_ix}/{t}"),
                    None => format!("{array_key}/{next_item_ix}"),
                };
                pending.insert(next_key, stub_ix);
            } else {
                pending.insert(key, stub_ix);
            }
        } else {
            pending.insert(key, stub_ix);
        }
    }
}

/// 数组在指定下标回插元素后，同步后移 `pending` 中受影响的同层及嵌套占位下标。
///
/// 参数：`pending` - 未编辑占位项映射表；`array_path` - 发生回插的数组路径；`insert_index` - 回插下标。
fn adjust_pending_on_array_insert(
    pending: &mut HashMap<String, usize>,
    array_path: &[Segment],
    insert_index: usize,
) {
    if pending.is_empty() {
        return;
    }
    let array_key = path_id(array_path);
    let prefix = format!("{array_key}/");
    let old_entries = std::mem::take(pending);
    for (key, stub_ix) in old_entries {
        if key == array_key {
            let next_ix = if insert_index <= stub_ix {
                stub_ix + 1
            } else {
                stub_ix
            };
            pending.insert(key, next_ix);
        } else if let Some(rest) = key.strip_prefix(&prefix) {
            let (first, tail) = match rest.split_once('/') {
                Some((f, t)) => (f, Some(t)),
                None => (rest, None),
            };
            if let Ok(item_ix) = first.parse::<usize>() {
                let next_item_ix = if item_ix >= insert_index {
                    item_ix + 1
                } else {
                    item_ix
                };
                let next_key = match tail {
                    Some(t) => format!("{array_key}/{next_item_ix}/{t}"),
                    None => format!("{array_key}/{next_item_ix}"),
                };
                pending.insert(next_key, stub_ix);
            } else {
                pending.insert(key, stub_ix);
            }
        } else {
            pending.insert(key, stub_ix);
        }
    }
}

/// 判断某次编辑路径是否触及目标数组路径（包含父路径整体替换与子字段编辑）。
///
/// 参数：`edited_path` - 当前编辑路径；`array_path` - 目标数组路径。
/// 返回：两条路径互为前缀时返回 `true`。
fn path_touches_array(edited_path: &[Segment], array_path: &[Segment]) -> bool {
    edited_path.starts_with(array_path) || array_path.starts_with(edited_path)
}

/// 若编辑路径触及最近删除记录所在的数组，则作废该单步撤销快照。
///
/// 参数：`last_deleted` - 可变单步删除撤销槽；`edited_path` - 当前发生编辑的字段路径。
fn invalidate_deleted_item_if_touched(
    last_deleted: &mut Option<DeletedArrayItem>,
    edited_path: &[Segment],
) {
    if last_deleted
        .as_ref()
        .is_some_and(|item| path_touches_array(edited_path, &item.path))
    {
        *last_deleted = None;
    }
}

/// 从单步删除快照中尝试恢复数组条目；仅当当前组件 ID 匹配时回插至 `index.min(len)` 并清空撤销槽。
///
/// 参数：`last_deleted` - 可变单步删除撤销槽；`current_component` - 当前选中组件 ID；
/// `draft` - 可变表单草稿 JSON；`pending` - 未编辑占位项映射表（回插时同步后移下标）。
/// 返回：成功回插时返回 `Some(数组路径)`，组件不匹配或无撤销记录时返回 `None`。
fn restore_last_deleted_array_item(
    last_deleted: &mut Option<DeletedArrayItem>,
    current_component: Option<&str>,
    draft: &mut Value,
    pending: &mut HashMap<String, usize>,
) -> Option<FieldPath> {
    let item = last_deleted.take()?;
    if current_component != Some(item.component_id.as_str()) {
        return None;
    }
    let mut values = schema::value_at(draft, &item.path)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let insert_index = item.index.min(values.len());
    values.insert(insert_index, item.value);
    adjust_pending_on_array_insert(pending, &item.path, insert_index);
    schema::set_value(draft, &item.path, Value::Array(values));
    Some(item.path)
}

/// 路径转稳定字符串。
/// 参数：path - 字段路径。
/// 返回：以 `/` 分隔的缓存键。
pub(super) fn path_id(path: &[Segment]) -> String {
    let mut id = String::new();
    for segment in path {
        match segment {
            Segment::Key(key) => {
                if !id.is_empty() {
                    id.push('/');
                }
                id.push_str(key);
            }
            Segment::Index(index) => {
                id.push('/');
                id.push_str(&index.to_string());
            }
        }
    }
    id
}

/// 解析字段定位跳转目标；若目标顶层字段受 `visible_when` 隐藏，则回溯至其可见控制字段。
///
/// 参数：`schema` - 目标组件 schema；`draft` - 当前草稿 JSON；`field_key` - 顶层键或 `父key.子key`。
/// 返回：字段存在且未永久隐藏时返回 `Some(RevealTarget)`，否则返回 `None`。
pub(super) fn resolve_reveal_target_field(
    schema: &ComponentSchema,
    draft: &Value,
    field_key: &str,
) -> Option<RevealTarget> {
    let top_key = field_key.split('.').next().unwrap_or(field_key);
    let find_entry = |key: &str| {
        if !schema.contribution.properties.contains_key(key) {
            return None;
        }
        schema
            .contribution
            .ui
            .iter()
            .find(|entry| schema::key_from_pointer(&entry.pointer) == key)
    };
    let target_entry = find_entry(top_key)?;
    if !target_entry.visible {
        return None;
    }
    if schema::is_visible(target_entry, draft, &[]) {
        return Some(RevealTarget::Direct {
            field_key: field_key.to_string(),
        });
    }
    let hidden_label = target_entry.label.clone();
    let mut visited = HashSet::new();
    visited.insert(top_key.to_string());
    let mut current = target_entry;
    while let Some(condition) = current.visible_when.as_ref() {
        let controller_key = condition.field.as_str();
        if !visited.insert(controller_key.to_string()) {
            break;
        }
        let Some(controller_entry) = find_entry(controller_key) else {
            break;
        };
        if !controller_entry.visible {
            break;
        }
        if schema::is_visible(controller_entry, draft, &[]) {
            return Some(RevealTarget::Controller {
                field_key: controller_key.to_string(),
                hidden_label,
            });
        }
        current = controller_entry;
    }
    None
}

/// 搜索管道分组使用的组件类型键。
/// 参数：component_type - 组件类型。
/// 返回：与旧版 pipelineGroups 一致的字符串。
pub(in crate::settings) fn pipeline_type_key(component_type: &ComponentType) -> &'static str {
    match component_type {
        ComponentType::DataSource => "DataSource",
        ComponentType::KeywordOptimizer => "KeywordOptimizer",
        ComponentType::KeywordInjector => "KeywordInjector",
        ComponentType::SearchEngine => "SearchEngine",
        ComponentType::ScoreBooster => "ScoreBooster",
        ComponentType::ActionExecutor => "ActionExecutor",
        ComponentType::BiasRule => "BiasRule",
        ComponentType::ExclusionRule => "ExclusionRule",
        ComponentType::Plugin => "Plugin",
        ComponentType::Core => "Core",
    }
}

/// 搜索管道分组页签对应的本地化文案键（供管道页与 AI 导航路径共享）。
/// 参数：`component_type` - 组件类型。
/// 返回：对应搜索管道分类页签的 i18n key；非管道类型返回 `None`。
pub(in crate::settings) fn pipeline_type_label_key(
    component_type: &ComponentType,
) -> Option<&'static str> {
    match component_type {
        ComponentType::DataSource => Some("settings.dataSource"),
        ComponentType::KeywordOptimizer => Some("settings.contentProcessor"),
        ComponentType::KeywordInjector => Some("settings.keywordInjector"),
        ComponentType::BiasRule => Some("settings.biasRule"),
        ComponentType::ExclusionRule => Some("settings.exclusionRule"),
        ComponentType::SearchEngine => Some("settings.searchEngine"),
        ComponentType::ScoreBooster => Some("settings.scoreBooster"),
        ComponentType::ActionExecutor => Some("settings.actionExecutor"),
        ComponentType::Plugin | ComponentType::Core => None,
    }
}

/// 字段值转文本。
/// 参数：value - JSON 值。
/// 返回：字符串；非字符串按 JSON 文本展示。
pub(in crate::settings) fn value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// 按 schema 类型选择文本输入种类。
/// 参数：schema - 字段 schema。
/// 返回：普通文本、浮点数或整数。
pub(super) fn text_kind(schema: &SchemaNode) -> TextKind {
    match &schema.kind {
        SchemaKind::Number { .. } => TextKind::Number {
            nullable: schema.nullable,
        },
        SchemaKind::Integer { .. } => TextKind::Integer {
            nullable: schema.nullable,
        },
        _ => TextKind::Text,
    }
}

/// 纯粹依据 `SchemaNode` 元数据判断数值字段应渲染为 `Slider` 还是原生 `NumberInput`。
///
/// 非空、上下界齐全且 `(max - min) / step <= 200` 时选择 `Slider`，其余情况选择 `Stepper`。
/// 参数：`node` - 字段 JSON Schema 节点。
/// 返回：对应的 `NumericControlKind`。
pub(super) fn classify_numeric_control(node: &SchemaNode) -> NumericControlKind {
    let (min, max, multiple_of, is_integer) = match &node.kind {
        SchemaKind::Integer {
            minimum,
            maximum,
            multiple_of,
        } => (
            minimum.map(|v| v as f64),
            maximum.map(|v| v as f64),
            multiple_of.map(|v| v as f64),
            true,
        ),
        SchemaKind::Number {
            minimum,
            maximum,
            multiple_of,
        } => (*minimum, *maximum, *multiple_of, false),
        _ => (None, None, None, false),
    };
    let step = multiple_of
        .filter(|s| *s > 0.0 && s.is_finite())
        .unwrap_or(1.0);
    if !node.nullable
        && let (Some(min), Some(max)) = (min, max)
        && min.is_finite()
        && max.is_finite()
        && max > min
        && ((max - min) / step) <= 200.0
    {
        return NumericControlKind::Slider {
            min,
            max,
            step,
            is_integer,
        };
    }
    NumericControlKind::Stepper {
        min,
        max,
        step,
        is_integer,
    }
}

/// 计算有限正数在十进制表示下的有效小数位数（最多保留 6 位）。
///
/// 参数：`value` - 待分析的步长或下界数值。
/// 返回：去除尾随零后的小数位数。
fn decimal_places(value: f64) -> usize {
    if !value.is_finite() {
        return 0;
    }
    let formatted = format!("{value:.6}");
    let trimmed = formatted.trim_end_matches('0');
    trimmed
        .split_once('.')
        .map(|(_, frac)| frac.len())
        .unwrap_or(0)
}

/// 将滑块 `f32` 回传的原始值按 `min` 与 `step` 网格对齐并消除浮点尾差，生成规范 JSON 数值。
///
/// 参数：`raw` - 滑块当前原始值；`min`/`max`/`step` - 范围与步长；`is_integer` - 是否写回整数 JSON。
/// 返回：`(对齐后的 f64 数值, 对应 JSON Value)`。
fn snap_slider_value(raw: f64, min: f64, max: f64, step: f64, is_integer: bool) -> (f64, Value) {
    let clamped = if raw.is_finite() {
        raw.clamp(min, max)
    } else {
        min
    };
    let steps = ((clamped - min) / step).round();
    let grid = (min + steps * step).clamp(min, max);
    if is_integer {
        let rounded = grid.round() as i64;
        return (rounded as f64, json!(rounded));
    }
    let decimals = decimal_places(step).max(decimal_places(min));
    let mut snapped = if decimals == 0 {
        grid.round()
    } else {
        let factor = 10_f64.powi(decimals as i32);
        (grid * factor).round() / factor
    };
    if snapped == 0.0 {
        snapped = 0.0;
    }
    (snapped, json!(snapped))
}

/// 按步长小数精度格式化滑块右侧等宽数值读数（消除 `-0` 负零显示）。
///
/// 参数：`value` - 当前数值；`step` - 滑块步长；`is_integer` - 是否为整数字段。
/// 返回：适合右对齐等宽列展示的格式化字符串。
pub(super) fn format_slider_readout(value: f64, step: f64, is_integer: bool) -> String {
    let normalized = if value == 0.0 { 0.0 } else { value };
    if is_integer {
        return format!("{}", normalized.round() as i64);
    }
    let decimals = decimal_places(step);
    if decimals == 0 {
        if (normalized - normalized.round()).abs() > 1e-6 {
            let value_decimals = decimal_places(normalized);
            return format!("{normalized:.value_decimals$}");
        }
        let rounded = normalized.round();
        let clean = if rounded == 0.0 { 0.0 } else { rounded };
        format!("{}", clean as i64)
    } else {
        format!("{normalized:.decimals$}")
    }
}

/// 返回滑块右侧等宽读数的展示单位后缀（仅对标签未自带单位的像素尺寸字段追加 ` px`）。
///
/// 参数：`component_id` - 当前选中组件 ID；`field_key` - 字段键名。
/// 返回：需要展示的单位后缀字符串；无需追加时返回空串。
pub(super) fn slider_unit_suffix(component_id: Option<&str>, field_key: &str) -> &'static str {
    if component_id == Some(APPEARANCE_CONFIG_ID)
        && matches!(
            field_key,
            "window_width"
                | "window_corner_radius"
                | "search_bar_height"
                | "result_item_height"
                | "footer_height"
        )
    {
        " px"
    } else {
        ""
    }
}

/// 将快捷键规格串拆分为键帽 token 列表，正确保留 `Ctrl++` 与 `+` 等含加号主键的组合。
///
/// 参数：`combo` - 形如 `"Alt+Space"` 或 `"Ctrl++"` 的快捷键字符串。
/// 返回：去除首尾空白后的键名切片列表；空串或纯空白返回空向量。
pub(super) fn split_hotkey_tokens(combo: &str) -> Vec<&str> {
    let trimmed = combo.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut tokens = Vec::new();
    let mut start = 0;
    let bytes = trimmed.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'+' {
            if i > start {
                let piece = trimmed[start..i].trim();
                if !piece.is_empty() {
                    tokens.push(piece);
                }
            } else {
                tokens.push(&trimmed[i..=i]);
            }
            start = i + 1;
        }
    }
    if start < trimmed.len() {
        let piece = trimmed[start..].trim();
        if !piece.is_empty() {
            tokens.push(piece);
        }
    }
    tokens
}

/// 判断字段控件是否适合左右水平对齐行（紧凑控件走左文右控，复杂/宽幅控件走上下堆叠）。
pub(super) fn is_inline_row_widget(widget: &WidgetHint, option_count: usize) -> bool {
    match widget {
        WidgetHint::Toggle
        | WidgetHint::Number
        | WidgetHint::Color
        | WidgetHint::Hotkey { .. }
        | WidgetHint::Font { .. }
        | WidgetHint::Model { .. }
        | WidgetHint::Text => true,
        WidgetHint::Select => option_count > 0,
        WidgetHint::Textarea
        | WidgetHint::Path { .. }
        | WidgetHint::Image { .. }
        | WidgetHint::MultiSelect
        | WidgetHint::List
        | WidgetHint::Tags
        | WidgetHint::Table
        | WidgetHint::Cards
        | WidgetHint::MasterDetail
        | WidgetHint::SearchTable => false,
    }
}

/// 在后台拖动搜索窗持久化 `window-behavior-config` 坐标时，同步只读 `window_position_x`/`y` 到设置缓冲，
/// 避免脏态点击保存时把旧坐标写回覆盖刚记忆的新位置，同时保留用户其余未保存修改且不把干净状态标脏。
/// 参数：selected_component - 当前选中的组件 id；draft/saved - 当前草稿与已保存缓冲；
///       latest_settings - `ConfigManager` 中最新的 `window-behavior-config` 设置对象。
/// 返回：正在编辑 `window-behavior-config` 且至少同步了一项坐标时返回 `Some(draft != saved)`，否则 `None`。
pub(in crate::settings) fn sync_window_position_in_buffers(
    selected_component: Option<&str>,
    draft: &mut Value,
    saved: &mut Value,
    latest_settings: &Value,
) -> Option<bool> {
    if selected_component != Some(WINDOW_BEHAVIOR_CONFIG_ID) {
        return None;
    }
    let mut synced = false;
    for key in ["window_position_x", "window_position_y"] {
        if let Some(value) = latest_settings.get(key) {
            if let Some(map) = draft.as_object_mut() {
                map.insert(key.to_string(), value.clone());
            }
            if let Some(map) = saved.as_object_mut() {
                map.insert(key.to_string(), value.clone());
            }
            synced = true;
        }
    }
    synced.then(|| draft != saved)
}

/// 生成字体列表来源键 `(component_id, action)`，让同来源字段共享一次字体枚举请求。
/// 参数：component - 字段显式声明的动作所属组件；selected_component - 当前选中的设置组件；action - 动作名。
/// 返回：稳定的 `(component_id, action)` 去重键。
fn font_source_key(
    component: Option<&str>,
    selected_component: Option<&str>,
    action: &str,
) -> (String, String) {
    let component_id = component
        .or(selected_component)
        .unwrap_or_default()
        .to_string();
    (component_id, action.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use gpui_kit::component::select::SelectItem as _;
    use gpui_kit::{Keystroke, Modifiers};
    use hare_core::core::config::models::ComponentInfo;
    use hare_plugin_api::config::{
        ComponentType, EffectActionBinding, FieldAction, ModelPickerFilter, PathMode, SchemaKind,
        SchemaNode, WidgetHint,
    };
    use serde_json::json;

    use crate::hotkey::{
        RecordedHotkeyOutcome, hotkey_main_key, record_hotkey_keystroke, shifted_symbol_key,
    };

    use super::{
        NumericControlKind, Page, Segment, apply_color_edit, apply_numeric_edit,
        array_item_path_mode, build_select_items, classify_numeric_control, font_source_key,
        format_slider_readout, has_pending_component_edits, is_inline_row_widget,
        is_transient_effect_button_only, parse_action_feedback, parse_color_edit,
        should_schedule_immediate_save, should_show_dirty_bar, should_write_effect_field,
        snap_slider_value, sort_category_components, split_hotkey_tokens,
        sync_window_position_in_buffers, validate_can_save,
    };

    /// 同组件多个字体字段未显式指定组件时应落到同一个来源键，避免重复枚举系统字体。
    #[test]
    fn font_source_key_deduplicates_fields_sharing_component_action() {
        let search_bar = font_source_key(None, Some("appearance-config"), "list_fonts");
        let result_item = font_source_key(None, Some("appearance-config"), "list_fonts");
        let explicit_same = font_source_key(
            Some("appearance-config"),
            Some("appearance-config"),
            "list_fonts",
        );
        let other_component = font_source_key(
            Some("plugin-theme"),
            Some("appearance-config"),
            "list_fonts",
        );

        assert_eq!(search_bar, result_item);
        assert_eq!(search_bar, explicit_same);
        assert_ne!(search_bar, other_component);
    }

    #[test]
    fn is_inline_row_widget_splits_compact_and_wide_controls() {
        assert!(is_inline_row_widget(&WidgetHint::Toggle, 0));
        assert!(is_inline_row_widget(&WidgetHint::Number, 0));
        assert!(is_inline_row_widget(&WidgetHint::Color, 0));
        assert!(is_inline_row_widget(
            &WidgetHint::Hotkey {
                require_modifier: true
            },
            0
        ));
        assert!(is_inline_row_widget(
            &WidgetHint::Font {
                action: "list_fonts".into(),
                component: None,
            },
            0
        ));
        assert!(is_inline_row_widget(&WidgetHint::Text, 0));
        assert!(is_inline_row_widget(&WidgetHint::Select, 3));
        assert!(is_inline_row_widget(&WidgetHint::Select, 4));
        assert!(is_inline_row_widget(&WidgetHint::Select, 5));
        assert!(!is_inline_row_widget(&WidgetHint::Select, 0));
        assert!(is_inline_row_widget(
            &WidgetHint::Model {
                filter: ModelPickerFilter::chat(),
            },
            0
        ));
        assert!(!is_inline_row_widget(&WidgetHint::Textarea, 0));
        assert!(!is_inline_row_widget(
            &WidgetHint::Path {
                mode: PathMode::Directory
            },
            0
        ));
        assert!(!is_inline_row_widget(&WidgetHint::MultiSelect, 3));
        assert!(!is_inline_row_widget(&WidgetHint::List, 0));
        assert!(!is_inline_row_widget(&WidgetHint::Tags, 0));
        assert!(!is_inline_row_widget(&WidgetHint::Table, 0));
        assert!(!is_inline_row_widget(&WidgetHint::Cards, 0));
        assert!(!is_inline_row_widget(&WidgetHint::MasterDetail, 0));
        assert!(!is_inline_row_widget(&WidgetHint::SearchTable, 0));
    }

    #[test]
    fn classify_numeric_control_selects_slider_for_bounded_visual_and_ratio_fields() {
        let num_node = |min, max, step, nullable| SchemaNode {
            kind: SchemaKind::Number {
                minimum: min,
                maximum: max,
                multiple_of: step,
            },
            default: None,
            nullable,
        };
        let int_node = |min, max, step, nullable| SchemaNode {
            kind: SchemaKind::Integer {
                minimum: min,
                maximum: max,
                multiple_of: step,
            },
            default: None,
            nullable,
        };

        // 有界比例与视觉尺寸字段（bg_opacity / window_corner_radius / search_bar_height / window_width / max_visible_results）
        assert_eq!(
            classify_numeric_control(&num_node(Some(0.0), Some(1.0), Some(0.01), false)),
            NumericControlKind::Slider {
                min: 0.0,
                max: 1.0,
                step: 0.01,
                is_integer: false,
            }
        );
        assert_eq!(
            classify_numeric_control(&num_node(Some(0.0), Some(24.0), Some(1.0), false)),
            NumericControlKind::Slider {
                min: 0.0,
                max: 24.0,
                step: 1.0,
                is_integer: false,
            }
        );
        assert_eq!(
            classify_numeric_control(&num_node(Some(40.0), Some(120.0), Some(1.0), false)),
            NumericControlKind::Slider {
                min: 40.0,
                max: 120.0,
                step: 1.0,
                is_integer: false,
            }
        );
        assert_eq!(
            classify_numeric_control(&num_node(Some(480.0), Some(1200.0), Some(10.0), false)),
            NumericControlKind::Slider {
                min: 480.0,
                max: 1200.0,
                step: 10.0,
                is_integer: false,
            }
        );
        assert_eq!(
            classify_numeric_control(&int_node(Some(3), Some(15), Some(1), false)),
            NumericControlKind::Slider {
                min: 3.0,
                max: 15.0,
                step: 1.0,
                is_integer: true,
            }
        );

        // 无界、可空或跨度过宽（>200 步）的字段回退到 Stepper（原生 NumberInput）
        assert_eq!(
            classify_numeric_control(&num_node(None, None, None, false)),
            NumericControlKind::Stepper {
                min: None,
                max: None,
                step: 1.0,
                is_integer: false,
            }
        );
        assert_eq!(
            classify_numeric_control(&num_node(Some(0.0), Some(1.0), Some(0.01), true)),
            NumericControlKind::Stepper {
                min: Some(0.0),
                max: Some(1.0),
                step: 0.01,
                is_integer: false,
            }
        );
        assert_eq!(
            classify_numeric_control(&int_node(Some(0), Some(60000), Some(1), false)),
            NumericControlKind::Stepper {
                min: Some(0.0),
                max: Some(60000.0),
                step: 1.0,
                is_integer: true,
            }
        );
        assert_eq!(
            classify_numeric_control(&int_node(Some(1), Some(1440), Some(1), false)),
            NumericControlKind::Stepper {
                min: Some(1.0),
                max: Some(1440.0),
                step: 1.0,
                is_integer: true,
            }
        );
    }

    #[test]
    fn split_hotkey_tokens_handles_standard_and_empty_combos() {
        assert_eq!(split_hotkey_tokens("Alt+Space"), vec!["Alt", "Space"]);
        assert_eq!(
            split_hotkey_tokens("Ctrl+Shift+C"),
            vec!["Ctrl", "Shift", "C"]
        );
        assert_eq!(split_hotkey_tokens("Ctrl++"), vec!["Ctrl", "+"]);
        assert_eq!(
            split_hotkey_tokens("Ctrl+Shift++"),
            vec!["Ctrl", "Shift", "+"]
        );
        assert_eq!(split_hotkey_tokens("+"), vec!["+"]);
        assert_eq!(split_hotkey_tokens(""), Vec::<&str>::new());
        assert_eq!(split_hotkey_tokens("   "), Vec::<&str>::new());
    }

    #[test]
    fn format_slider_readout_respects_step_precision() {
        assert_eq!(format_slider_readout(680.0, 10.0, false), "680");
        assert_eq!(format_slider_readout(680.0, 1.0, false), "680");
        assert_eq!(format_slider_readout(12.0, 1.0, true), "12");
        assert_eq!(format_slider_readout(0.85, 0.01, false), "0.85");
        assert_eq!(format_slider_readout(1.0, 0.01, false), "1.00");
        assert_eq!(format_slider_readout(0.5, 0.1, false), "0.5");
        assert_eq!(format_slider_readout(1.5, 1.0, false), "1.5");
        assert_eq!(format_slider_readout(-0.0, 1.0, false), "0");
        assert_eq!(
            super::slider_unit_suffix(Some("appearance-config"), "window_corner_radius"),
            " px"
        );
        assert_eq!(
            super::slider_unit_suffix(Some("appearance-config"), "vertical_position_ratio"),
            ""
        );
        assert_eq!(
            super::slider_unit_suffix(Some("general-config"), "window_width"),
            ""
        );
    }

    #[test]
    fn snap_slider_value_eliminates_f32_noise_and_respects_grid() {
        let (f_val, f_json) = snap_slider_value(0.85_f32 as f64, 0.0, 1.0, 0.01, false);
        assert_eq!(f_val, 0.85);
        assert_eq!(f_json, serde_json::json!(0.85));

        let (i_val, i_json) = snap_slider_value(12.4_f32 as f64, 3.0, 15.0, 1.0, true);
        assert_eq!(i_val, 12.0);
        assert_eq!(i_json, serde_json::json!(12));
        assert!(i_json.is_i64());

        let (offset_val, offset_json) = snap_slider_value(1.4, 0.5, 5.5, 1.0, false);
        assert_eq!(offset_val, 1.5);
        assert_eq!(offset_json, serde_json::json!(1.5));

        let (clamped_val, clamped_json) = snap_slider_value(f64::NAN, 0.2, 1.0, 0.1, false);
        assert_eq!(clamped_val, 0.2);
        assert_eq!(clamped_json, serde_json::json!(0.2));
    }

    #[test]
    fn parse_effect_action_feedback_extracts_message_and_details_without_mutating_draft() {
        let val = serde_json::json!({
            "success": true,
            "message": "Service running (4 volumes)",
            "details": ["C:\\ - 4.6M entries (InSync)", "D:\\ - 200k entries (InSync)"]
        });
        let fb = parse_action_feedback(&val).expect("should parse structured feedback");
        assert!(fb.success);
        assert_eq!(fb.message, "Service running (4 volumes)");
        assert_eq!(fb.details.len(), 2);

        let err_val = serde_json::json!({
            "success": false,
            "message": "Service not reachable",
            "details": ["Named pipe error"]
        });
        let err_fb = parse_action_feedback(&err_val).expect("should parse error feedback");
        assert!(!err_fb.success);
        assert_eq!(err_fb.message, "Service not reachable");
        assert_eq!(err_fb.details, vec!["Named pipe error".to_string()]);

        let no_feedback = serde_json::json!({
            "success": true,
            "modelCount": 5
        });
        assert!(parse_action_feedback(&no_feedback).is_none());
    }

    #[test]
    fn transient_effect_helpers_preserve_path_inputs_and_skip_dummy_text_inputs() {
        let diagnostic_action = FieldAction::Effect(EffectActionBinding {
            action: "check_status".into(),
            component: None,
            field_mapping: vec![],
            transient: true,
        });
        assert!(is_transient_effect_button_only(
            &WidgetHint::Text,
            Some(&diagnostic_action)
        ));
        assert!(!is_transient_effect_button_only(
            &WidgetHint::Path {
                mode: PathMode::File
            },
            Some(&diagnostic_action)
        ));

        let non_transient_action = FieldAction::Effect(EffectActionBinding {
            action: "test_connection".into(),
            component: None,
            field_mapping: vec![],
            transient: false,
        });
        assert!(!is_transient_effect_button_only(
            &WidgetHint::Text,
            Some(&non_transient_action)
        ));

        let FieldAction::Effect(diag_binding) = &diagnostic_action else {
            unreachable!();
        };
        assert!(!should_write_effect_field(diag_binding, "service_status"));
        assert!(!should_write_effect_field(diag_binding, "message"));

        let mapped_path_binding = EffectActionBinding {
            action: "apply_override".into(),
            component: None,
            field_mapping: vec![("custom_icon_path".into(), "custom_icon_path".into())],
            transient: true,
        };
        assert!(should_write_effect_field(
            &mapped_path_binding,
            "custom_icon_path"
        ));
        assert!(!should_write_effect_field(&mapped_path_binding, "message"));

        let dir_array = SchemaNode {
            kind: SchemaKind::Array {
                items: Box::new(SchemaNode::string()),
                item_widget: Some(WidgetHint::Path {
                    mode: PathMode::Directory,
                }),
                min_items: None,
                max_items: None,
            },
            default: None,
            nullable: false,
        };
        assert_eq!(array_item_path_mode(&dir_array), Some(PathMode::Directory));

        let plain_array = SchemaNode {
            kind: SchemaKind::Array {
                items: Box::new(SchemaNode::string()),
                item_widget: None,
                min_items: None,
                max_items: None,
            },
            default: None,
            nullable: false,
        };
        assert_eq!(array_item_path_mode(&plain_array), None);
    }

    /// 验证模型下拉条目保留带提供方前缀的 value，提取提供方作为副标识并支持双键搜索。
    #[test]
    fn build_select_items_preserves_provider_prefixed_value_and_detail() {
        let options = vec![
            (
                "openai/Index-Translate-35B-A3B".to_string(),
                "Index-Translate-35B-A3B".to_string(),
            ),
            ("ollama/qwen3:8b".to_string(), "qwen3:8b".to_string()),
        ];
        let items = build_select_items(&options, "openai/Index-Translate-35B-A3B", true);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].value(), "openai/Index-Translate-35B-A3B");
        assert_eq!(
            items[0].title().as_ref(),
            "Index-Translate-35B-A3B (openai)"
        );
        assert!(items[0].matches("openai"));
        assert!(items[0].matches("index-translate"));

        // 当前已保存值不在选项列表时追加保底项，避免界面静默丢失已选状态
        let with_stale = build_select_items(&options, "openai/removed-model", true);
        assert_eq!(with_stale.len(), 3);
        assert_eq!(with_stale[2].value(), "openai/removed-model");

        // 静态枚举不附带次要标识
        let langs = build_select_items(&[("zh".to_string(), "简体中文".to_string())], "zh", false);
        assert_eq!(langs.len(), 1);
        assert_eq!(langs[0].value(), "zh");
        assert_eq!(langs[0].title().as_ref(), "简体中文");
    }

    #[test]
    fn build_select_items_empty_value_has_no_detail_suffix() {
        let options = vec![
            (
                String::new(),
                "跟随全局默认（DeepSeek · deepseek-chat）".to_string(),
            ),
            (
                "deepseek/deepseek-chat".to_string(),
                "DeepSeek · deepseek-chat".to_string(),
            ),
            (
                "openrouter/anthropic/claude-3.5-sonnet".to_string(),
                "OpenRouter · Claude 3.5 Sonnet".to_string(),
            ),
        ];
        let items = build_select_items(&options, "", true);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].value(), "");
        assert_eq!(items[0].detail, None);
        assert_eq!(
            items[0].title().as_ref(),
            "跟随全局默认（DeepSeek · deepseek-chat）"
        );
        assert_eq!(items[1].detail, None);
        assert_eq!(items[1].title().as_ref(), "DeepSeek · deepseek-chat");
        assert_eq!(
            items[2].detail.as_deref(),
            Some("anthropic/claude-3.5-sonnet")
        );
        assert_eq!(
            items[2].title().as_ref(),
            "OpenRouter · Claude 3.5 Sonnet (anthropic/claude-3.5-sonnet)"
        );
    }

    #[test]
    fn invalid_color_input_preserves_last_valid_draft_without_mutation() {
        assert!(parse_color_edit("#12").is_none());
        assert!(parse_color_edit("rgba(255,").is_none());
        assert!(parse_color_edit("#27272a").is_some());

        let path = vec![Segment::Key("accent_color".to_string())];
        let mut draft = json!({ "accent_color": "#d94826" });
        let mut invalid = HashMap::new();

        assert!(apply_color_edit(&mut draft, &mut invalid, &path, "#12").is_none());
        assert_eq!(draft["accent_color"], "#d94826");
        assert_eq!(
            invalid.get("accent_color").copied(),
            Some("settings.colorInvalid")
        );

        assert!(apply_color_edit(&mut draft, &mut invalid, &path, "rgba(255,").is_none());
        assert_eq!(draft["accent_color"], "#d94826");
        assert_eq!(
            invalid.get("accent_color").copied(),
            Some("settings.colorInvalid")
        );

        assert!(apply_color_edit(&mut draft, &mut invalid, &path, "#27272a").is_some());
        assert_eq!(draft["accent_color"], "#27272a");
        assert!(!invalid.contains_key("accent_color"));
    }

    #[test]
    fn invalid_numeric_input_preserves_last_valid_draft_and_clears_on_fix() {
        let width_path = vec![Segment::Key("window_width".to_string())];
        let limit_path = vec![Segment::Key("max_results".to_string())];
        let mut draft = json!({ "window_width": 800.0, "max_results": 10 });
        let mut invalid = HashMap::new();

        // 浮点数非法值（非数字、空串、NaN/inf）：保留上次有效草稿并记录内联错误 key
        for bad in ["abc", "", "NaN", "inf"] {
            assert!(!apply_numeric_edit(
                &mut draft,
                &mut invalid,
                &width_path,
                bad,
                false,
                false
            ));
            assert_eq!(draft["window_width"], 800.0);
            assert_eq!(
                invalid.get("window_width").copied(),
                Some("settings.invalidNumber")
            );
        }
        assert!(apply_numeric_edit(
            &mut draft,
            &mut invalid,
            &width_path,
            "960.5",
            false,
            false
        ));
        assert_eq!(draft["window_width"], 960.5);
        assert!(!invalid.contains_key("window_width"));

        // 整数非法值（小数、字母）：保留上次有效草稿并记录内联整数错误 key
        for bad in ["12.5", "xyz", ""] {
            assert!(!apply_numeric_edit(
                &mut draft,
                &mut invalid,
                &limit_path,
                bad,
                true,
                false
            ));
            assert_eq!(draft["max_results"], 10);
            assert_eq!(
                invalid.get("max_results").copied(),
                Some("settings.invalidInteger")
            );
        }
        assert!(apply_numeric_edit(
            &mut draft,
            &mut invalid,
            &limit_path,
            "-42",
            true,
            false
        ));
        assert_eq!(draft["max_results"], -42);
        assert!(!invalid.contains_key("max_results"));
    }

    #[test]
    fn nullable_numeric_input_formats_null_as_empty_and_clears_to_null() {
        use super::value_text;

        assert_eq!(value_text(&serde_json::Value::Null), "");

        let temp_path = vec![Segment::Key("temperature".to_string())];
        let mut draft = json!({ "temperature": 0.7 });
        let mut invalid = HashMap::new();

        assert!(apply_numeric_edit(
            &mut draft,
            &mut invalid,
            &temp_path,
            "  ",
            false,
            true
        ));
        assert_eq!(draft["temperature"], serde_json::Value::Null);
        assert!(!invalid.contains_key("temperature"));

        assert!(!apply_numeric_edit(
            &mut draft,
            &mut invalid,
            &temp_path,
            "not-a-num",
            false,
            true
        ));
        assert_eq!(draft["temperature"], serde_json::Value::Null);
        assert_eq!(
            invalid.get("temperature").copied(),
            Some("settings.invalidNumber")
        );

        assert!(apply_numeric_edit(
            &mut draft,
            &mut invalid,
            &temp_path,
            "1.25",
            false,
            true
        ));
        assert_eq!(draft["temperature"], 1.25);
        assert!(!invalid.contains_key("temperature"));
    }

    fn mock_core_component(id: &str, priority: u32) -> ComponentInfo {
        ComponentInfo {
            component_id: id.to_string(),
            component_name: id.to_string(),
            component_description: String::new(),
            component_type: ComponentType::Core,
            priority,
            enabled: true,
            default_enabled: true,
        }
    }

    #[test]
    fn sort_category_components_orders_by_priority_then_id() {
        let mut comps = vec![
            mock_core_component("window-behavior-config", 20),
            mock_core_component("auto-refresh-config", 40),
            mock_core_component("general-config", 10),
            mock_core_component("hotkey-config", 40),
        ];
        sort_category_components(&mut comps);
        let ids: Vec<&str> = comps.iter().map(|c| c.component_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "general-config",
                "window-behavior-config",
                "auto-refresh-config",
                "hotkey-config",
            ]
        );
    }

    #[test]
    fn save_guard_blocks_while_invalid_fields_non_empty_and_allows_once_cleared() {
        let color_path = vec![Segment::Key("accent_color".to_string())];
        let int_path = vec![Segment::Key("max_results".to_string())];
        let mut draft = json!({ "accent_color": "#d94826", "max_results": 8 });
        let mut invalid = HashMap::new();

        assert_eq!(validate_can_save(&invalid), Ok(()));
        assert!(should_schedule_immediate_save(true, &invalid));
        assert!(!should_schedule_immediate_save(false, &invalid));

        // 局部非法输入（颜色 + 整数）：禁止保存并取消即时保存防抖
        assert!(apply_color_edit(&mut draft, &mut invalid, &color_path, "#12").is_none());
        assert_eq!(validate_can_save(&invalid), Err("settings.colorInvalid"));
        assert!(!should_schedule_immediate_save(true, &invalid));

        assert!(!apply_numeric_edit(
            &mut draft,
            &mut invalid,
            &int_path,
            "8.5",
            true,
            false
        ));
        assert_eq!(validate_can_save(&invalid), Err("settings.colorInvalid"));

        // 仅修好颜色但整数仍非法：继续拦截并返回整数错误 key
        assert!(apply_color_edit(&mut draft, &mut invalid, &color_path, "#27272a").is_some());
        assert_eq!(validate_can_save(&invalid), Err("settings.invalidInteger"));
        assert!(!should_schedule_immediate_save(true, &invalid));

        // 全部恢复合法输入后：重新放行保存与即时保存防抖
        assert!(apply_numeric_edit(
            &mut draft,
            &mut invalid,
            &int_path,
            "12",
            true,
            false
        ));
        assert_eq!(validate_can_save(&invalid), Ok(()));
        assert!(should_schedule_immediate_save(true, &invalid));
    }

    #[test]
    fn pending_edits_guard_protects_dirty_bar_and_multifield_invalid_state() {
        let empty = HashMap::new();
        let one_invalid = HashMap::from([("accent_color".to_string(), "settings.colorInvalid")]);
        let numeric_invalid =
            HashMap::from([("timeout_ms".to_string(), "settings.invalidInteger")]);

        // 1. 存在非法颜色或数字但 dirty == false 时，仍算 pending edits，阻断导航并阻止 ConfigChanged 重载 clobber
        assert!(!has_pending_component_edits(false, &empty));
        assert!(has_pending_component_edits(false, &one_invalid));
        assert!(has_pending_component_edits(false, &numeric_invalid));
        assert!(has_pending_component_edits(true, &empty));

        // 2. render_dirty_bar：Staged 脏态或任意非法格式输入（含 Immediate 页 dirty == false）均需展示操作条以便 Discard
        assert!(!should_show_dirty_bar(
            Page::Component,
            false,
            &empty,
            Some(false)
        ));
        assert!(should_show_dirty_bar(
            Page::Component,
            true,
            &empty,
            Some(false)
        ));
        assert!(should_show_dirty_bar(
            Page::Component,
            false,
            &one_invalid,
            Some(false)
        ));
        assert!(should_show_dirty_bar(
            Page::Component,
            false,
            &numeric_invalid,
            Some(true)
        ));
        assert!(!should_show_dirty_bar(
            Page::Component,
            true,
            &empty,
            Some(true)
        ));
        assert!(should_show_dirty_bar(
            Page::Component,
            false,
            &one_invalid,
            Some(true)
        ));
        assert!(!should_show_dirty_bar(
            Page::Plugins,
            false,
            &one_invalid,
            Some(false)
        ));
        assert!(!should_show_dirty_bar(
            Page::Models,
            true,
            &empty,
            Some(true)
        ));
    }

    #[test]
    fn sync_window_position_updates_dragged_coords_without_losing_dirty_edits() {
        // 干净态：更新坐标后仍保持 clean (Some(false))
        let mut draft = json!({
            "space_is_enter": false,
            "window_position_x": 100,
            "window_position_y": 200
        });
        let mut saved = draft.clone();
        let latest = json!({
            "space_is_enter": false,
            "window_position_x": 640,
            "window_position_y": 360
        });
        assert_eq!(
            sync_window_position_in_buffers(
                Some("window-behavior-config"),
                &mut draft,
                &mut saved,
                &latest
            ),
            Some(false)
        );
        assert_eq!(draft["window_position_x"], 640);
        assert_eq!(draft["window_position_y"], 360);
        assert_eq!(saved["window_position_x"], 640);
        assert_eq!(saved["window_position_y"], 360);

        // 脏态（用户修改了 space_is_enter）：同步新坐标并保留未保存修改，仍保持 dirty (Some(true))
        draft["space_is_enter"] = json!(true);
        let latest_2 = json!({
            "space_is_enter": false,
            "window_position_x": 820,
            "window_position_y": 410
        });
        assert_eq!(
            sync_window_position_in_buffers(
                Some("window-behavior-config"),
                &mut draft,
                &mut saved,
                &latest_2
            ),
            Some(true)
        );
        assert_eq!(draft["space_is_enter"], true);
        assert_eq!(saved["space_is_enter"], false);
        assert_eq!(draft["window_position_x"], 820);
        assert_eq!(draft["window_position_y"], 410);
        assert_eq!(saved["window_position_x"], 820);
        assert_eq!(saved["window_position_y"], 410);

        // 非 window-behavior-config 不受影响
        let mut other_draft = json!({ "window_position_x": 1 });
        let mut other_saved = other_draft.clone();
        assert_eq!(
            sync_window_position_in_buffers(
                Some("general-config"),
                &mut other_draft,
                &mut other_saved,
                &latest_2
            ),
            None
        );
        assert_eq!(other_draft["window_position_x"], 1);
    }

    #[test]
    fn hotkey_main_key_and_shifted_symbol_map_all_punctuation_symmetrically() {
        for (unshifted, shifted, canonical) in [
            ("-", "_", "Minus"),
            ("=", "+", "Equal"),
            ("[", "{", "BracketLeft"),
            ("]", "}", "BracketRight"),
            ("\\", "|", "Backslash"),
            (";", ":", "Semicolon"),
            ("'", "\"", "Quote"),
            (",", "<", "Comma"),
            (".", ">", "Period"),
            ("/", "?", "Slash"),
            ("`", "~", "Backquote"),
        ] {
            assert_eq!(
                hotkey_main_key(unshifted).as_deref(),
                Some(canonical),
                "unshifted {unshifted:?}"
            );
            assert_eq!(
                shifted_symbol_key(shifted),
                Some(canonical),
                "shifted {shifted:?}"
            );
        }
    }

    #[test]
    fn record_hotkey_keystroke_handles_shifted_digits_and_punctuation_roundtrip() {
        assert_eq!(
            record_hotkey_keystroke(
                &Keystroke {
                    modifiers: Modifiers {
                        control: true,
                        shift: true,
                        ..Default::default()
                    },
                    key: "!".to_string(),
                    key_char: Some("!".to_string()),
                },
                true,
            ),
            RecordedHotkeyOutcome::Recorded("Ctrl+Shift+1".to_string())
        );
        assert_eq!(
            record_hotkey_keystroke(
                &Keystroke {
                    modifiers: Modifiers {
                        control: true,
                        shift: true,
                        ..Default::default()
                    },
                    key: "?".to_string(),
                    key_char: Some("?".to_string()),
                },
                true,
            ),
            RecordedHotkeyOutcome::Recorded("Ctrl+Shift+Slash".to_string())
        );
        assert_eq!(
            record_hotkey_keystroke(
                &Keystroke {
                    modifiers: Modifiers {
                        control: true,
                        alt: true,
                        ..Default::default()
                    },
                    key: ",".to_string(),
                    key_char: None,
                },
                true,
            ),
            RecordedHotkeyOutcome::Recorded("Ctrl+Alt+Comma".to_string())
        );
        assert_eq!(
            record_hotkey_keystroke(
                &Keystroke {
                    modifiers: Modifiers::default(),
                    key: ",".to_string(),
                    key_char: None,
                },
                true,
            ),
            RecordedHotkeyOutcome::NeedModifier
        );
    }

    #[test]
    fn global_search_jump_to_hidden_visible_when_field_targets_controller() {
        use super::{RevealTarget, resolve_reveal_target_field};
        use hare_core::core::config::models::ComponentSchema;
        use hare_plugin_api::config::{
            ComponentType, FieldUiMetadata, SchemaNode, SettingsContribution, VisibleWhen,
        };
        use serde_json::json;

        let mut contribution = SettingsContribution::empty();
        contribution
            .properties
            .insert("mode".to_string(), SchemaNode::string());
        contribution
            .properties
            .insert("field_b".to_string(), SchemaNode::string());
        contribution.ui.push(FieldUiMetadata {
            pointer: "/mode".to_string(),
            label: "触发模式".to_string(),
            description: String::new(),
            note: None,
            group: None,
            order: 0,
            visible: true,
            read_only: false,
            sensitive: false,
            visible_when: None,
            widget: None,
            action: None,
            detail_action: None,
            drop: None,
        });
        contribution.ui.push(FieldUiMetadata {
            pointer: "/field_b".to_string(),
            label: "实时选项".to_string(),
            description: String::new(),
            note: None,
            group: None,
            order: 1,
            visible: true,
            read_only: false,
            sensitive: false,
            visible_when: Some(VisibleWhen {
                field: "mode".to_string(),
                value: json!("live"),
            }),
            widget: None,
            action: None,
            detail_action: None,
            drop: None,
        });
        let schema = ComponentSchema {
            component_id: "demo".to_string(),
            component_name: "演示".to_string(),
            component_description: String::new(),
            component_type: ComponentType::Core,
            contribution,
        };

        let hidden_draft = json!({ "mode": "on_enter", "field_b": "" });
        assert_eq!(
            resolve_reveal_target_field(&schema, &hidden_draft, "field_b"),
            Some(RevealTarget::Controller {
                field_key: "mode".to_string(),
                hidden_label: "实时选项".to_string(),
            })
        );

        let visible_draft = json!({ "mode": "live", "field_b": "" });
        assert_eq!(
            resolve_reveal_target_field(&schema, &visible_draft, "field_b"),
            Some(RevealTarget::Direct {
                field_key: "field_b".to_string(),
            })
        );
    }

    #[test]
    fn detail_override_upsert_matches_normalized_url_and_prunes_noop() {
        use super::{extract_detail_preview_items, find_detail_override, upsert_detail_override};
        use serde_json::Value;

        let mut overrides: Vec<Value> = Vec::new();

        // 新增自定义标题覆盖
        upsert_detail_override(
            &mut overrides,
            "url",
            "https://Example.com/Docs/",
            false,
            "  文档首页  ",
        );
        assert_eq!(overrides.len(), 1);
        assert_eq!(
            find_detail_override(&overrides, "url", "https://example.com/docs"),
            Some((0, false, "文档首页".to_string()))
        );

        // 通过等价大小写/无尾斜杠 URL 更新为排除状态（复用原条目而非重复追加）
        upsert_detail_override(
            &mut overrides,
            "url",
            "https://example.com/docs",
            true,
            "文档首页",
        );
        assert_eq!(overrides.len(), 1);
        assert_eq!(
            find_detail_override(&overrides, "url", "https://EXAMPLE.COM/docs/"),
            Some((0, true, "文档首页".to_string()))
        );

        // 取消排除且清空自定义标题后，应自动清理空覆盖条目
        upsert_detail_override(
            &mut overrides,
            "url",
            "https://example.com/docs",
            false,
            "   ",
        );
        assert!(overrides.is_empty());

        // 提取预览数组兼容直接数组与对象包装
        assert_eq!(
            extract_detail_preview_items(json!([{"title": "A", "url": "https://a.test"}])).len(),
            1
        );
        assert_eq!(
            extract_detail_preview_items(
                json!({"items": [{"title": "B", "url": "https://b.test"}]})
            )
            .len(),
            1
        );
    }

    #[gpui_kit::test]
    async fn master_detail_detail_action_loads_previews_and_updates_overrides(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::data_source::bookmark_source::BookmarkSource;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::config::DetailActionDef;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;
        use serde_json::json;

        use super::{DetailOverrideTarget, Segment};
        use crate::host::GpuiHost;
        use crate::settings::shell::{Category, SettingsShell};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-form-detail-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let bookmarks_file = dir.join("Bookmarks");
        std::fs::write(
            &bookmarks_file,
            r#"{
              "roots": {
                "bookmark_bar": {
                  "type": "folder",
                  "name": "Bookmarks Bar",
                  "children": [
                    { "type": "url", "name": "Rust Lang", "url": "https://www.rust-lang.org/" },
                    { "type": "url", "name": "Hare Repo", "url": "https://github.com/1gcat/Hare" }
                  ]
                }
              }
            }"#,
        )
        .expect("write temp Bookmarks json");
        let bookmarks_path = bookmarks_file.to_string_lossy().into_owned();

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
        let bookmark_handle = host_api.register("bookmark-source", Default::default());
        state.set_host_api(host_api);
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        state.set_i18n_manager(I18nManager::load(locales_dir));
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        state.set_plugin_manager(Arc::new(PluginManager::new()));

        let cm = Arc::new(ConfigManager::new(dir.clone()));
        let bookmark_source = Arc::new(BookmarkSource::new(bookmark_handle));
        runtime::block_on(async {
            cm.register(bookmark_source)
                .await
                .expect("register BookmarkSource");
            cm.apply_settings(
                "bookmark-source",
                json!({
                    "sources": [
                        {
                            "name": "Chrome (Default)",
                            "bookmarks_path": bookmarks_path,
                            "enabled": true
                        }
                    ],
                    "overrides": []
                }),
            )
            .await
            .expect("seed bookmark-source settings");
        });
        state.set_config_manager(cm);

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
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(960.), px(640.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| SettingsShell::new(state.clone(), host.clone(), None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        let detail_def = DetailActionDef {
            action: "read_bookmarks".into(),
            param_field: "bookmarks_path".into(),
            param_key: "bookmarks_path".into(),
            preview_item_key: "url".into(),
            preview_item_label: "title".into(),
            target_field: "overrides".into(),
            target_match_key: "url".into(),
        };

        let path_for_run = bookmarks_path.clone();
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.select_category(Category::Pipeline, window, cx);
                shell.form.selected_component = Some("bookmark-source".into());
                shell.load_component(window, cx);
                shell.run_detail_action(
                    vec![Segment::Key("sources".into())],
                    detail_def.clone(),
                    path_for_run.clone(),
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        })
        .expect("load bookmark-source and run detail action");

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            let loaded = cx.read_entity(&view, |shell, _| {
                shell
                    .detail_preview_items(&[Segment::Key("sources".into())], &bookmarks_path)
                    .map(|items| items.len())
            });
            if loaded == Some(2) {
                break;
            }
            assert!(Instant::now() < deadline, "等待 detail_action 预览加载超时");
            std::thread::sleep(Duration::from_millis(10));
        }

        // 渲染预览列表并写入覆盖项，确认草稿与脏态正确更新。
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |shell, cx| {
                shell.apply_detail_override(
                    &DetailOverrideTarget {
                        target_field: "overrides".into(),
                        match_key: "url".into(),
                        item_key: "https://www.rust-lang.org/".into(),
                    },
                    true,
                    "Rust 官网",
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        })
        .expect("render preview and apply detail override");

        cx.read_entity(&view, |shell, _| {
            assert!(shell.form.dirty, "写入覆盖项后表单应进入脏态");
            let overrides = shell.form.draft["overrides"]
                .as_array()
                .expect("overrides 必须为数组");
            assert_eq!(overrides.len(), 1);
            assert_eq!(overrides[0]["url"], "https://www.rust-lang.org/");
            assert_eq!(overrides[0]["excluded"], true);
            assert_eq!(overrides[0]["custom_title"], "Rust 官网");
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn widget_hint_model_renders_pool_shows_unavailable_warning_and_refreshes_on_pool_change(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::model_config::ModelConfigComponent;
        use hare_core::builtin_plugin::triggerable::translator::TranslatorPlugin;
        use hare_core::core::agent::AgentHistoryStore;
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
        use crate::settings::shell::{Category, SettingsShell};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-model-widget-test-{}-{}",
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
        state.set_i18n_manager(I18nManager::load(locales_dir));
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));

        let cm = Arc::new(ConfigManager::new(dir.clone()));
        let translator = Arc::new(TranslatorPlugin::new());
        let initial_models = ModelConfigSettings {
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
            cm.register(Arc::new(ModelConfigComponent::new()))
                .await
                .expect("register model-config");
            cm.register(translator).await.expect("register translator");
            cm.apply_settings(
                MODEL_CONFIG_ID,
                serde_json::to_value(&initial_models).expect("serialize models"),
            )
            .await
            .expect("apply models");
            let mut tr_settings = cm.get_settings("translator").expect("translator settings");
            tr_settings["model_id"] = json!("deepseek/removed-model");
            cm.apply_settings("translator", tr_settings)
                .await
                .expect("apply translator model_id");
            state
                .get_model_manager()
                .reload_builtin_providers_and_refresh(&cm)
                .await;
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
                size: size(px(960.), px(960.)),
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

        // 0. 空池且未选模型时：仅展示状态说明与「前往模型管理…」按钮，不渲染死灰禁用的 Select 下拉
        runtime::block_on(async {
            cm.apply_settings(
                MODEL_CONFIG_ID,
                serde_json::to_value(ModelConfigSettings::default()).expect("serialize empty"),
            )
            .await
            .expect("apply empty models");
            let mut tr_settings = cm.get_settings("translator").expect("translator settings");
            tr_settings["model_id"] = json!("");
            cm.apply_settings("translator", tr_settings)
                .await
                .expect("clear translator model_id");
            state
                .get_model_manager()
                .reload_builtin_providers_and_refresh(&cm)
                .await;
        });

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.form.selected_component = Some("translator".to_string());
                shell.load_component(window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                view.read(cx)
                    .form
                    .model_select_health
                    .get("model_id")
                    .copied(),
                Some(crate::settings::model_picker::ModelSelectionHealth::EmptyPool),
                "空池首次渲染后应缓存 EmptyPool 健康状态"
            );
            assert!(
                window.try_find("settings-model-model_id").is_none(),
                "模型池为空时不应渲染死灰禁用的下拉框"
            );
            assert!(
                window.try_find("settings-model-hint-model_id").is_some(),
                "模型池为空时应展示简洁空池说明"
            );
            assert!(
                window.try_find("settings-model-goto-model_id").is_some(),
                "模型池为空时应展示「前往模型管理…」操作按钮"
            );
        })
        .expect("assert empty pool model widget");

        // 1. 恢复带有效模型池但选中已删除模型：断言展示交互下拉、失效提示与「前往模型管理…」按钮
        runtime::block_on(async {
            cm.apply_settings(
                MODEL_CONFIG_ID,
                serde_json::to_value(&initial_models).expect("serialize models"),
            )
            .await
            .expect("apply models");
            let mut tr_settings = cm.get_settings("translator").expect("translator settings");
            tr_settings["model_id"] = json!("deepseek/removed-model");
            cm.apply_settings("translator", tr_settings)
                .await
                .expect("apply translator model_id");
            state
                .get_model_manager()
                .reload_builtin_providers_and_refresh(&cm)
                .await;
        });

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.load_component(window, cx);
            });
            window.render_frame(cx);
        })
        .expect("render unavailable model widget");

        cx.update_window(window, |_, window, cx| {
            assert_eq!(
                view.read(cx)
                    .form
                    .model_select_health
                    .get("model_id")
                    .copied(),
                Some(crate::settings::model_picker::ModelSelectionHealth::Unavailable),
                "失效模型首次渲染后应缓存 Unavailable 健康状态"
            );
            assert!(
                window.try_find("settings-model-hint-model_id").is_some(),
                "指向已删除模型时应显示失效警示条"
            );
            assert!(
                window.try_find("settings-model-goto-model_id").is_some(),
                "应展示「前往模型管理…」跳转按钮"
            );
            let select_width = window.find("settings-model-model_id").bounds().size.width;
            assert!(
                select_width >= px(350.) && select_width <= px(354.),
                "内联模型选择下拉框宽度应加宽至 22rem（352px），实际为 {select_width:?}"
            );
            let select = view.read(cx).form.model_selects["model_id"].clone();
            assert_eq!(
                select.read(cx).selected_value().map(String::as_str),
                Some("deepseek/removed-model")
            );
            // 尚未加入 deepseek-reasoner 时，选择它不会命中任何选项
            select.update(cx, |s, cx| {
                s.set_selected_value(&"deepseek/deepseek-reasoner".to_string(), window, cx);
            });
            assert_ne!(
                select.read(cx).selected_value().map(String::as_str),
                Some("deepseek/deepseek-reasoner")
            );
        })
        .expect("assert initial model widget");

        // 2. 更新模型池并触发 refresh_form_model_pickers：新增模型立即可被下拉选中
        let updated_models = ModelConfigSettings {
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
                models: vec![
                    ModelEntryConfig::Chat {
                        name: "deepseek-chat".to_string(),
                        display_name: String::new(),
                        enabled: true,
                        config: ChatModelConfig::default(),
                    },
                    ModelEntryConfig::Chat {
                        name: "deepseek-reasoner".to_string(),
                        display_name: String::new(),
                        enabled: true,
                        config: ChatModelConfig::default(),
                    },
                ],
            }],
        };
        runtime::block_on(async {
            cm.apply_settings(
                MODEL_CONFIG_ID,
                serde_json::to_value(&updated_models).expect("serialize updated models"),
            )
            .await
            .expect("apply updated models");
            state
                .get_model_manager()
                .reload_builtin_providers_and_refresh(&cm)
                .await;
        });

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.refresh_form_model_pickers(window, cx);
            });
            window.render_frame(cx);
            let select = view.read(cx).form.model_selects["model_id"].clone();
            select.update(cx, |s, cx| {
                s.set_selected_value(&"deepseek/deepseek-reasoner".to_string(), window, cx);
            });
            assert_eq!(
                select.read(cx).selected_value().map(String::as_str),
                Some("deepseek/deepseek-reasoner"),
                "模型池新增模型后下拉应就地刷新并可选中"
            );
        })
        .expect("assert refreshed model widget");

        // 3. 点击「前往模型管理…」跳转到 Category::Models
        cx.update_window(window, |_, window, cx| {
            window.click("settings-model-goto-model_id", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).category(), Category::Models);
        })
        .expect("click goto models");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn component_enabled_queue_serializes_coalesces_and_preserves_optimistic_state() {
        use super::{ComponentEnabledQueue, EnabledFinishAction};

        let mut queue = ComponentEnabledQueue::default();

        // 组件 A 连续三次快速切换：仅首次立即派发，后两次合并覆写 pending 槽
        assert!(queue.enqueue("comp-a", false));
        assert!(!queue.enqueue("comp-a", true));
        assert!(!queue.enqueue("comp-a", false));
        // 不同组件 B 独立入队，互不阻塞
        assert!(queue.enqueue("comp-b", true));

        let mut list = vec![
            mock_core_component("comp-a", 1),
            mock_core_component("comp-b", 2),
        ];
        list[0].enabled = true;
        list[1].enabled = false;
        queue.apply_optimistic(&mut list);
        assert!(!list[0].enabled, "应保留组件 A 最新排队目标 false");
        assert!(list[1].enabled, "应保留组件 B 在途目标 true");

        // 组件 A 首条完成失败，但有排队目标：立即派发合并后的最新目标并携带前序错误
        assert_eq!(
            queue.on_finish("comp-a", Err("io busy".into())),
            EnabledFinishAction::DispatchNext {
                next_enabled: false,
                prior_error: Some("io busy".into()),
            }
        );
        // 组件 A 第二条成功：队列空闲并释放槽位
        assert_eq!(
            queue.on_finish("comp-a", Ok(())),
            EnabledFinishAction::IdleSucceeded
        );
        assert_eq!(queue.desired_enabled("comp-a"), None);

        // 组件 B 失败且无排队：返回 IdleFailed 并释放槽位供回滚
        assert_eq!(
            queue.on_finish("comp-b", Err("fsync failed".into())),
            EnabledFinishAction::IdleFailed {
                error: "fsync failed".into(),
            }
        );
        assert_eq!(queue.desired_enabled("comp-b"), None);
    }

    #[test]
    fn form_persist_queue_serializes_per_component_coalesces_and_tracks_last_succeeded() {
        use hare_plugin_api::config::SettingsContribution;

        use super::{
            FlushTarget, FormPersistFinishAction, FormPersistQueue, QueuedFormSaveRequest,
        };

        let contrib = SettingsContribution::from_entries(Vec::new()).expect("empty contribution");
        let make_req = |cid: &str, v: i32, rev: u64, flush: Option<(FlushTarget, u64)>| {
            QueuedFormSaveRequest {
                component_id: cid.to_string(),
                values: json!({ "v": v }),
                contribution: contrib.clone(),
                is_immediate: true,
                save_revision: rev,
                load_epoch: 1,
                edited_path: None,
                flush,
            }
        };

        let mut queue = FormPersistQueue::default();
        // 组件 A 首条立即派发，后续两条合并为 rev=3（跳过 rev=2）
        let first = queue
            .enqueue(make_req("comp-a", 1, 1, None))
            .expect("first save should dispatch immediately");
        assert_eq!(first.save_revision, 1);
        assert!(queue.enqueue(make_req("comp-a", 2, 2, None)).is_none());
        assert!(
            queue
                .enqueue(make_req(
                    "comp-a",
                    3,
                    3,
                    Some((FlushTarget::CloseWindow, 9))
                ))
                .is_none()
        );
        assert_eq!(queue.latest_revision("comp-a"), Some(3));
        assert!(queue.is_busy("comp-a"));

        // 组件 B 独立立即派发，不受组件 A 阻塞
        let comp_b = queue
            .enqueue(make_req("comp-b", 10, 4, None))
            .expect("independent component should dispatch immediately");
        assert_eq!(comp_b.save_revision, 4);

        // 组件 A 首条成功 -> 立即串行派发合并后的 rev=3
        match queue.on_finish("comp-a", Ok(())) {
            FormPersistFinishAction::DispatchNext {
                completed,
                next,
                prior_error,
            } => {
                assert_eq!(completed.save_revision, 1);
                assert_eq!(next.save_revision, 3);
                assert_eq!(next.values, json!({ "v": 3 }));
                assert_eq!(next.flush, Some((FlushTarget::CloseWindow, 9)));
                assert!(prior_error.is_none());
            }
            other => panic!("期望 DispatchNext，实际: {other:?}"),
        }

        // 组件 A 的 rev=3 失败 -> 必须携带前序已落盘快照 v=1，避免 saved 陈旧回滚
        match queue.on_finish("comp-a", Err("validation failed".into())) {
            FormPersistFinishAction::IdleFailed {
                completed,
                error,
                last_succeeded_values,
            } => {
                assert_eq!(completed.save_revision, 3);
                assert_eq!(error, "validation failed");
                assert_eq!(last_succeeded_values, Some(json!({ "v": 1 })));
            }
            other => panic!("期望 IdleFailed，实际: {other:?}"),
        }
        assert!(!queue.is_busy("comp-a"));

        // 组件 B 在途期间调用 cancel_pending：丢弃排队快照，保留在途完成收敛
        assert!(queue.enqueue(make_req("comp-b", 11, 5, None)).is_none());
        queue.cancel_pending("comp-b");
        match queue.on_finish("comp-b", Ok(())) {
            FormPersistFinishAction::IdleSucceeded { completed } => {
                assert_eq!(completed.save_revision, 4);
                assert_eq!(queue.latest_revision("comp-b"), Some(5));
            }
            other => panic!("期望 IdleSucceeded，实际: {other:?}"),
        }
        assert!(!queue.is_busy("comp-b"));
    }

    #[test]
    fn should_apply_loaded_image_rejects_component_switch_or_value_change() {
        use super::should_apply_loaded_image;

        let current_val = json!("res-icon-1");
        let changed_val = json!("res-icon-2");
        let empty_val = json!("");

        assert!(should_apply_loaded_image(
            Some("appearance-config"),
            "appearance-config",
            Some(&current_val),
            "res-icon-1"
        ));
        assert!(!should_apply_loaded_image(
            Some("other-config"),
            "appearance-config",
            Some(&current_val),
            "res-icon-1"
        ));
        assert!(!should_apply_loaded_image(
            None,
            "appearance-config",
            Some(&current_val),
            "res-icon-1"
        ));
        assert!(!should_apply_loaded_image(
            Some("appearance-config"),
            "appearance-config",
            Some(&changed_val),
            "res-icon-1"
        ));
        assert!(!should_apply_loaded_image(
            Some("appearance-config"),
            "appearance-config",
            Some(&empty_val),
            "res-icon-1"
        ));
        assert!(!should_apply_loaded_image(
            Some("appearance-config"),
            "appearance-config",
            None,
            "res-icon-1"
        ));
    }

    #[test]
    fn build_detail_override_index_normalizes_keys_and_preserves_first_match() {
        use super::{build_detail_override_index, normalize_detail_match_key};

        let overrides = vec![
            json!({
                "url": "https://Example.COM/Docs/",
                "excluded": true,
                "custom_title": "文档首页"
            }),
            // 同标准化键的重复条目应忽略，保持与 find_detail_override 首次命中一致
            json!({
                "url": "https://example.com/docs",
                "excluded": false,
                "custom_title": "不应覆盖"
            }),
            json!({
                "url": "https://rust-lang.org/",
                "excluded": false,
                "custom_title": ""
            }),
            json!({
                "other_field": "ignored"
            }),
        ];
        let index = build_detail_override_index(&overrides, "url");
        assert_eq!(index.len(), 2);
        assert_eq!(
            index.get(&normalize_detail_match_key("https://example.com/docs")),
            Some(&(true, Some("文档首页".to_string())))
        );
        assert_eq!(
            index.get(&normalize_detail_match_key("https://RUST-LANG.ORG")),
            Some(&(false, None))
        );
    }

    #[gpui_kit::test]
    async fn array_item_add_and_remove_clear_detail_search_inputs_and_font_selects(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::data_source::bookmark_source::BookmarkSource;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::config::SchemaKind;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use super::Segment;
        use crate::host::GpuiHost;
        use crate::settings::shell::{Category, SettingsShell};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-form-array-subs-test-{}-{}",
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
        let bookmark_handle = host_api.register("bookmark-source", Default::default());
        state.set_host_api(host_api);
        state.set_core_handle(core_handle);
        let locales_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/hare-core/locales");
        state.set_i18n_manager(I18nManager::load(locales_dir));
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        state.set_plugin_manager(Arc::new(PluginManager::new()));

        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(BookmarkSource::new(bookmark_handle)))
                .await
                .expect("register BookmarkSource");
            cm.apply_settings(
                "bookmark-source",
                json!({
                    "sources": [
                        {
                            "name": "Chrome",
                            "bookmarks_path": "",
                            "enabled": true
                        }
                    ],
                    "overrides": []
                }),
            )
            .await
            .expect("seed bookmark-source settings");
        });
        state.set_config_manager(cm);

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
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(960.), px(640.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| SettingsShell::new(state.clone(), host.clone(), None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.select_category(Category::Pipeline, window, cx);
                shell.form.selected_component = Some("bookmark-source".into());
                shell.load_component(window, cx);

                let sources_path = vec![Segment::Key("sources".into())];
                let item_schema = match &shell
                    .form
                    .schema
                    .as_ref()
                    .expect("schema loaded")
                    .contribution
                    .properties["sources"]
                    .kind
                {
                    SchemaKind::Array { items, .. } => (**items).clone(),
                    other => panic!("期望 sources 为数组 schema，实际: {other:?}"),
                };

                let detail_id_before_add = shell
                    .form
                    .detail_search_inputs
                    .get("sources")
                    .expect("detail_search_inputs 应在 load_component 时创建")
                    .entity_id();
                let font_source = ("bookmark-source".to_string(), "list_fonts".to_string());
                shell
                    .form
                    .fonts
                    .insert(font_source.clone(), vec!["Inter".to_string()]);
                let _ = shell.font_select(
                    &[Segment::Key("sample_font".into())],
                    &font_source,
                    "",
                    false,
                    window,
                    cx,
                );
                assert!(shell.form.font_selects.contains_key("sample_font"));

                // 添加数组元素时必须清空 font_selects 并重建带有效订阅的新 detail_search_inputs
                shell.add_array_item(&sources_path, &item_schema, None, window, cx);
                assert!(
                    shell.form.font_selects.is_empty(),
                    "add_array_item 清理订阅后必须同步清空 font_selects"
                );
                let detail_id_after_add = shell
                    .form
                    .detail_search_inputs
                    .get("sources")
                    .expect("prepare_inputs 应重建 detail_search_inputs")
                    .entity_id();
                assert_ne!(
                    detail_id_after_add, detail_id_before_add,
                    "add_array_item 必须先清空旧 detail_search_inputs 再以新订阅重建"
                );

                // 删除数组元素时同样必须清空 font_selects 并重建 detail_search_inputs
                let _ = shell.font_select(
                    &[Segment::Key("sample_font".into())],
                    &font_source,
                    "",
                    false,
                    window,
                    cx,
                );
                assert!(shell.form.font_selects.contains_key("sample_font"));

                shell.remove_array_item(&sources_path, 1, None, window, cx);
                assert!(
                    shell.form.font_selects.is_empty(),
                    "remove_array_item 清理订阅后必须同步清空 font_selects"
                );
                let detail_id_after_remove = shell
                    .form
                    .detail_search_inputs
                    .get("sources")
                    .expect("prepare_inputs 应重建 detail_search_inputs")
                    .entity_id();
                assert_ne!(
                    detail_id_after_remove, detail_id_after_add,
                    "remove_array_item 必须先清空旧 detail_search_inputs 再以新订阅重建"
                );
            });
        })
        .expect("verify array add/remove clears detail_search_inputs and font_selects");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_save_error_rolls_back_draft_and_clears_dirty_while_exposing_inline_hint() {
        use hare_plugin_api::config::SettingsContribution;

        use super::super::chrome::SaveIndicator;
        use super::{FieldPath, ImmediateRollbackState, Segment, apply_immediate_save_failure};

        let contrib = SettingsContribution::from_entries(Vec::new()).expect("empty contribution");
        let edited_path: FieldPath = vec![Segment::Key("window_width".to_string())];
        let mut draft = json!({ "window_width": 9999.0 });
        let mut saved = json!({ "window_width": 800.0 });
        let mut dirty = true;
        let mut save_state = SaveIndicator::Saving;
        let mut immediate_revision = 10_u64;
        let mut invalid_fields = HashMap::new();
        let mut pending_new_array_items = HashMap::new();
        let mut last_deleted_array_item = None;
        let mut last_backend_error: Option<(FieldPath, String)> = None;

        let mut rollback = ImmediateRollbackState {
            draft: &mut draft,
            saved: &mut saved,
            dirty: &mut dirty,
            save_state: &mut save_state,
            immediate_revision: &mut immediate_revision,
            invalid_fields: &mut invalid_fields,
            pending_new_array_items: &mut pending_new_array_items,
            last_deleted_array_item: &mut last_deleted_array_item,
            last_backend_error: &mut last_backend_error,
            last_edited_path: Some(&edited_path),
        };
        apply_immediate_save_failure(
            &mut rollback,
            &contrib,
            Some(&edited_path),
            None,
            "width out of range",
        );
        assert_eq!(draft, json!({ "window_width": 800.0 }));
        assert_eq!(saved, json!({ "window_width": 800.0 }));
        assert!(!dirty);
        assert_eq!(save_state, SaveIndicator::Idle);
        assert_eq!(immediate_revision, 11);
        assert_eq!(
            last_backend_error,
            Some((edited_path.clone(), "width out of range".to_string()))
        );

        // 若同批次前序写盘已成功落盘，则回滚到 last_succeeded_values 并同步更新 saved
        draft = json!({ "window_width": 9999.0 });
        dirty = true;
        save_state = SaveIndicator::Saving;
        let mut rollback = ImmediateRollbackState {
            draft: &mut draft,
            saved: &mut saved,
            dirty: &mut dirty,
            save_state: &mut save_state,
            immediate_revision: &mut immediate_revision,
            invalid_fields: &mut invalid_fields,
            pending_new_array_items: &mut pending_new_array_items,
            last_deleted_array_item: &mut last_deleted_array_item,
            last_backend_error: &mut last_backend_error,
            last_edited_path: Some(&edited_path),
        };
        apply_immediate_save_failure(
            &mut rollback,
            &contrib,
            Some(&edited_path),
            Some(json!({ "window_width": 860.0 })),
            "still rejected",
        );
        assert_eq!(draft, json!({ "window_width": 860.0 }));
        assert_eq!(saved, json!({ "window_width": 860.0 }));
        assert!(!dirty);
        assert_eq!(save_state, SaveIndicator::Idle);
        assert_eq!(immediate_revision, 12);
        assert_eq!(
            last_backend_error,
            Some((edited_path, "still rejected".to_string()))
        );
    }

    #[test]
    fn backend_save_error_preserves_newer_edit_invalid_fields_and_attributes_failed_path() {
        use hare_plugin_api::config::SettingsContribution;

        use super::super::chrome::SaveIndicator;
        use super::{FieldPath, ImmediateRollbackState, Segment, apply_immediate_save_failure};

        let contrib = SettingsContribution::from_entries(Vec::new()).expect("empty contribution");
        let path_a: FieldPath = vec![Segment::Key("toggle_a".to_string())];
        let path_b: FieldPath = vec![Segment::Key("note_b".to_string())];
        let path_opt: FieldPath = vec![Segment::Key("optional_flag".to_string())];
        let path_c: FieldPath = vec![Segment::Key("accent_color".to_string())];

        // 场景 1：保存 A 在途期间用户编辑了字段 B（且 C 存在非法输入），A 失败后仅回滚 A、保留 B/C 并准确归因给 A
        let mut draft = json!({ "toggle_a": true, "note_b": "draft-b", "accent_color": "#d94826" });
        let mut saved =
            json!({ "toggle_a": false, "note_b": "saved-b", "accent_color": "#d94826" });
        let mut dirty = true;
        let mut save_state = SaveIndicator::Saving;
        let mut immediate_revision = 4_u64;
        let mut invalid_fields =
            HashMap::from([("accent_color".to_string(), "settings.colorInvalid")]);
        let mut pending_new_array_items = HashMap::new();
        let mut last_deleted_array_item = None;
        let mut last_backend_error: Option<(FieldPath, String)> = None;

        let mut rollback = ImmediateRollbackState {
            draft: &mut draft,
            saved: &mut saved,
            dirty: &mut dirty,
            save_state: &mut save_state,
            immediate_revision: &mut immediate_revision,
            invalid_fields: &mut invalid_fields,
            pending_new_array_items: &mut pending_new_array_items,
            last_deleted_array_item: &mut last_deleted_array_item,
            last_backend_error: &mut last_backend_error,
            last_edited_path: Some(&path_b),
        };
        apply_immediate_save_failure(
            &mut rollback,
            &contrib,
            Some(&path_a),
            None,
            "toggle_a rejected",
        );

        assert_eq!(draft["toggle_a"], false);
        assert_eq!(draft["note_b"], "draft-b");
        assert!(dirty, "保留未提交字段 B 后表单应仍为脏态");
        assert_eq!(save_state, SaveIndicator::Idle);
        assert_eq!(
            immediate_revision, 5,
            "失败必须递增 immediate_revision 以作废挂起的旧防抖定时器"
        );
        assert_eq!(
            invalid_fields.get("accent_color").copied(),
            Some("settings.colorInvalid"),
            "无关字段的非法输入标记不得被清除"
        );
        assert_eq!(
            last_backend_error,
            Some((path_a, "toggle_a rejected".to_string())),
            "错误必须归因给失败请求自身的 edited_path，而不是后续编辑的 B"
        );

        // 场景 2：可选字段在 saved 中原本缺失，局部回滚时应从 draft 中移除该键（使 widget 回退到空值/未选中）
        let mut draft_opt = json!({ "optional_flag": "bad", "note_b": "draft-b" });
        let mut saved_opt = json!({ "note_b": "saved-b" });
        let mut dirty_opt = true;
        let mut save_state_opt = SaveIndicator::Saving;
        let mut rev_opt = 9_u64;
        let mut invalid_opt = HashMap::from([("optional_flag".to_string(), "settings.invalid")]);
        let mut pending_opt = HashMap::new();
        let mut deleted_opt = None;
        let mut err_opt: Option<(FieldPath, String)> = None;

        let mut rollback_opt = ImmediateRollbackState {
            draft: &mut draft_opt,
            saved: &mut saved_opt,
            dirty: &mut dirty_opt,
            save_state: &mut save_state_opt,
            immediate_revision: &mut rev_opt,
            invalid_fields: &mut invalid_opt,
            pending_new_array_items: &mut pending_opt,
            last_deleted_array_item: &mut deleted_opt,
            last_backend_error: &mut err_opt,
            last_edited_path: Some(&path_c),
        };
        apply_immediate_save_failure(
            &mut rollback_opt,
            &contrib,
            Some(&path_opt),
            None,
            "optional_flag rejected",
        );
        assert!(
            draft_opt.get("optional_flag").is_none(),
            "saved 缺失的可选字段回滚后应从 draft 移除"
        );
        assert_eq!(draft_opt["note_b"], "draft-b");
        assert!(!invalid_opt.contains_key("optional_flag"));
        assert_eq!(
            rev_opt, 9,
            "局部回滚后仍有有效脏修改 B 时不得递增 immediate_revision，以免打断 B 的防抖保存"
        );
        assert_eq!(
            err_opt,
            Some((path_opt, "optional_flag rejected".to_string()))
        );
    }

    #[test]
    fn partial_rollback_keeps_valid_debounce_revision_and_success_clears_matching_error_only() {
        use hare_plugin_api::config::SettingsContribution;

        use super::super::chrome::SaveIndicator;
        use super::{
            FieldPath, ImmediateRollbackState, Segment, apply_immediate_save_failure,
            clear_backend_error_on_save_success,
        };

        let contrib = SettingsContribution::from_entries(Vec::new()).expect("empty contribution");
        let path_a: FieldPath = vec![Segment::Key("toggle_a".to_string())];
        let path_b: FieldPath = vec![Segment::Key("text_b".to_string())];

        // (a1) preserved_newer_edit && dirty && invalid_fields.is_empty() -> 不递增 immediate_revision，保留 B 的防抖定时器
        let mut draft = json!({ "toggle_a": true, "text_b": "new-b" });
        let mut saved = json!({ "toggle_a": false, "text_b": "old-b" });
        let mut dirty = true;
        let mut save_state = SaveIndicator::Saving;
        let mut immediate_revision = 7_u64;
        let mut invalid_fields = HashMap::new();
        let mut pending_new_array_items = HashMap::new();
        let mut last_deleted_array_item = None;
        let mut last_backend_error: Option<(FieldPath, String)> = None;

        let mut rollback = ImmediateRollbackState {
            draft: &mut draft,
            saved: &mut saved,
            dirty: &mut dirty,
            save_state: &mut save_state,
            immediate_revision: &mut immediate_revision,
            invalid_fields: &mut invalid_fields,
            pending_new_array_items: &mut pending_new_array_items,
            last_deleted_array_item: &mut last_deleted_array_item,
            last_backend_error: &mut last_backend_error,
            last_edited_path: Some(&path_b),
        };
        apply_immediate_save_failure(
            &mut rollback,
            &contrib,
            Some(&path_a),
            None,
            "toggle_a failed",
        );
        assert!(dirty);
        assert!(invalid_fields.is_empty());
        assert_eq!(immediate_revision, 7);
        assert_eq!(
            last_backend_error,
            Some((path_a.clone(), "toggle_a failed".to_string()))
        );

        // (a2) preserved_newer_edit 但回滚 A 后已无有效脏修改 (!dirty) -> 递增 immediate_revision 作废陈旧防抖
        let mut draft_clean = json!({ "toggle_a": true, "text_b": "old-b" });
        let mut saved_clean = json!({ "toggle_a": false, "text_b": "old-b" });
        let mut dirty_clean = true;
        let mut state_clean = SaveIndicator::Saving;
        let mut rev_clean = 15_u64;
        let mut invalid_clean = HashMap::new();
        let mut pending_clean = HashMap::new();
        let mut deleted_clean = None;
        let mut err_clean: Option<(FieldPath, String)> = None;

        let mut rollback_clean = ImmediateRollbackState {
            draft: &mut draft_clean,
            saved: &mut saved_clean,
            dirty: &mut dirty_clean,
            save_state: &mut state_clean,
            immediate_revision: &mut rev_clean,
            invalid_fields: &mut invalid_clean,
            pending_new_array_items: &mut pending_clean,
            last_deleted_array_item: &mut deleted_clean,
            last_backend_error: &mut err_clean,
            last_edited_path: Some(&path_b),
        };
        apply_immediate_save_failure(
            &mut rollback_clean,
            &contrib,
            Some(&path_a),
            None,
            "toggle_a failed",
        );
        assert!(!dirty_clean);
        assert_eq!(rev_clean, 16);

        // (b) IdleSucceeded 保存 B 不得清除 A 的错误；保存 A 或整表单保存 (None) 应清除 A 的错误
        let mut err = Some((path_a.clone(), "toggle_a failed".to_string()));
        clear_backend_error_on_save_success(&mut err, Some(&path_b));
        assert_eq!(err, Some((path_a.clone(), "toggle_a failed".to_string())));

        clear_backend_error_on_save_success(&mut err, Some(&path_a));
        assert_eq!(err, None);

        let mut err_whole = Some((path_a, "toggle_a failed".to_string()));
        clear_backend_error_on_save_success(&mut err_whole, None);
        assert_eq!(err_whole, None);
    }

    #[gpui_kit::test]
    async fn sync_widgets_to_draft_in_place_reverts_missing_keys_and_skips_invalid_fields(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::component::color_picker::ColorPickerState;
        use gpui_kit::component::input::InputState;
        use gpui_kit::component::select::{SearchableVec, SelectState};
        use gpui_kit::{
            AppContext as _, Bounds, Point, WindowBounds, WindowOptions, hsla, px, size,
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

        use super::SelectOptionItem;
        use crate::host::GpuiHost;
        use crate::settings::shell::SettingsShell;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-form-sync-missing-test-{}-{}",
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
        state.set_core_handle(Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        )));
        state.set_host_api(host_api);
        let locales_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/hare-core/locales");
        state.set_i18n_manager(I18nManager::load(locales_dir));
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(Arc::new(ConfigManager::new(dir.clone())));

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
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(800.), px(600.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| SettingsShell::new(state.clone(), host.clone(), None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                let opt_input =
                    cx.new(|cx| InputState::new(window, cx).default_value("rejected-text"));
                let invalid_input =
                    cx.new(|cx| InputState::new(window, cx).default_value("half-typed-bad"));
                let opt_color = cx.new(|cx| {
                    ColorPickerState::new(window, cx).default_value(hsla(0.1, 0.8, 0.5, 1.0))
                });
                let opt_select = cx.new(|cx| {
                    SelectState::new(
                        SearchableVec::new(vec![SelectOptionItem {
                            value: "a".to_string(),
                            label: "A".to_string(),
                            detail: None,
                        }]),
                        None,
                        window,
                        cx,
                    )
                });
                opt_select.update(cx, |s, cx| {
                    s.set_selected_value(&"a".to_string(), window, cx);
                });
                let opt_font = cx.new(|cx| {
                    SelectState::new(
                        SearchableVec::new(vec!["Inter".to_string()]),
                        None,
                        window,
                        cx,
                    )
                });
                opt_font.update(cx, |s, cx| {
                    s.set_selected_value(&"Inter".to_string(), window, cx);
                });
                let opacity_slider = cx.new(|_| {
                    gpui_kit::component::slider::SliderState::new()
                        .min(0.0)
                        .max(1.0)
                        .step(0.01)
                        .default_value(0.9)
                });
                let missing_slider = cx.new(|_| {
                    gpui_kit::component::slider::SliderState::new()
                        .min(0.2)
                        .max(1.0)
                        .step(0.1)
                        .default_value(0.8)
                });
                let clamped_slider = cx.new(|_| {
                    gpui_kit::component::slider::SliderState::new()
                        .min(0.2)
                        .max(1.0)
                        .step(0.1)
                        .default_value(0.5)
                });

                shell
                    .form
                    .inputs
                    .insert("opt_text".into(), opt_input.clone());
                shell
                    .form
                    .sliders
                    .insert("bg_opacity".into(), opacity_slider.clone());
                shell
                    .form
                    .sliders
                    .insert("opt_slider".into(), missing_slider.clone());
                shell
                    .form
                    .sliders
                    .insert("clamped_slider".into(), clamped_slider.clone());
                shell
                    .form
                    .inputs
                    .insert("invalid_num".into(), invalid_input.clone());
                shell
                    .form
                    .invalid_fields
                    .insert("invalid_num".into(), "settings.invalidNumber");
                shell
                    .form
                    .color_pickers
                    .insert("opt_color".into(), opt_color.clone());
                shell
                    .form
                    .select_states
                    .insert("opt_select".into(), opt_select.clone());
                shell
                    .form
                    .font_selects
                    .insert("opt_font".into(), opt_font.clone());

                // 模拟回滚后可选字段在 draft 中缺失，仅保留合法的 invalid_num 基准值、bg_opacity 回滚值与越界值
                shell.form.draft =
                    json!({ "invalid_num": 42, "bg_opacity": 0.5, "clamped_slider": 1.5 });
                shell.sync_widgets_to_draft_in_place(window, cx);

                assert_eq!(opt_input.read(cx).value().as_ref(), "");
                assert!((opacity_slider.read(cx).value().end() - 0.5).abs() < 1e-5);
                assert!((missing_slider.read(cx).value().end() - 0.2).abs() < 1e-5);
                assert!((clamped_slider.read(cx).value().end() - 1.0).abs() < 1e-5);
                assert_eq!(opt_color.read(cx).value(), None);
                assert_eq!(opt_select.read(cx).selected_value(), None);
                assert_eq!(opt_font.read(cx).selected_value(), None);
                assert_eq!(
                    invalid_input.read(cx).value().as_ref(),
                    "half-typed-bad",
                    "处于 invalid_fields 的无关编辑框应保留用户可见输入"
                );

                // effect action 将滑块字段清空为 Value::Null 时应将滑块回落到 min，避免与读数脱节
                shell.write_action_value(
                    &[Segment::Key("bg_opacity".to_string())],
                    serde_json::Value::Null,
                    window,
                    cx,
                );
                assert!((opacity_slider.read(cx).value().end() - 0.0).abs() < 1e-5);
                // effect action 写入越界值时应钳制到 [min, max]
                shell.write_action_value(
                    &[Segment::Key("clamped_slider".to_string())],
                    serde_json::json!(9.9),
                    window,
                    cx,
                );
                assert!((clamped_slider.read(cx).value().end() - 1.0).abs() < 1e-5);
            });
        })
        .expect("verify sync_widgets_to_draft_in_place clears missing keys");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_bar_hidden_for_immediate_valid_draft_and_shown_for_staged_or_invalid() {
        let empty = HashMap::new();
        let invalid = HashMap::from([("accent_color".to_string(), "settings.colorInvalid")]);

        assert!(!should_show_dirty_bar(
            Page::Component,
            true,
            &empty,
            Some(true)
        ));
        assert!(should_show_dirty_bar(
            Page::Component,
            true,
            &empty,
            Some(false)
        ));
        assert!(should_show_dirty_bar(
            Page::Component,
            false,
            &invalid,
            Some(true)
        ));
        assert!(should_show_dirty_bar(
            Page::Component,
            true,
            &invalid,
            Some(true)
        ));
    }

    #[test]
    fn empty_array_stub_stays_draft_only_until_edited_and_drops_on_navigation() {
        use std::collections::HashMap;

        use super::{
            Segment, add_pending_array_stub, adjust_pending_on_array_insert,
            adjust_pending_on_array_remove, clear_pending_stub_for_edit, strip_pending_empty_stubs,
        };

        let sources_path = vec![Segment::Key("sources".to_string())];
        let mut draft = json!({
            "title": "Demo",
            "sources": [
                { "name": "Chrome", "path": "/chrome" }
            ]
        });
        let saved = draft.clone();
        let mut pending: HashMap<String, usize> = HashMap::new();

        // 新增空白占位条目：仅记入 pending，不改变已剥离快照，也不重复追加第二个空白占位。
        let (stub_ix, added_first) = add_pending_array_stub(
            &mut draft,
            &mut pending,
            &sources_path,
            json!({ "name": "", "path": "" }),
        );
        assert!(added_first);
        assert_eq!(stub_ix, 1);
        assert_eq!(pending.get("sources").copied(), Some(1));
        assert_eq!(draft["sources"].as_array().unwrap().len(), 2);
        assert_eq!(
            strip_pending_empty_stubs(&draft, &pending),
            saved,
            "未编辑的空白占位项不得出现在待比较或待落盘快照中"
        );

        let (reused_ix, added_second) = add_pending_array_stub(
            &mut draft,
            &mut pending,
            &sources_path,
            json!({ "name": "", "path": "" }),
        );
        assert!(!added_second);
        assert_eq!(reused_ix, 1);
        assert_eq!(draft["sources"].as_array().unwrap().len(), 2);

        // 编辑兄弟字段或空/空白内容不得提前落盘占位项。
        draft["title"] = json!("Renamed");
        clear_pending_stub_for_edit(
            &mut pending,
            &[Segment::Key("title".to_string())],
            &json!("Renamed"),
        );
        assert_eq!(pending.get("sources").copied(), Some(1));
        assert_eq!(
            strip_pending_empty_stubs(&draft, &pending),
            json!({
                "title": "Renamed",
                "sources": [{ "name": "Chrome", "path": "/chrome" }]
            })
        );

        let stub_name_path = vec![
            Segment::Key("sources".to_string()),
            Segment::Index(1),
            Segment::Key("name".to_string()),
        ];
        clear_pending_stub_for_edit(&mut pending, &stub_name_path, &json!("   "));
        assert_eq!(
            pending.get("sources").copied(),
            Some(1),
            "纯空白内容不得解除占位标记"
        );

        // 模拟删除更早的真实条目导致占位下标前移，回插后占位下标后移。
        adjust_pending_on_array_remove(&mut pending, &sources_path, 0);
        assert_eq!(pending.get("sources").copied(), Some(0));
        adjust_pending_on_array_insert(&mut pending, &sources_path, 0);
        assert_eq!(pending.get("sources").copied(), Some(1));

        // 填入非空内容后解除占位标记，使其随后续保存管线正常落盘。
        draft["sources"][1]["name"] = json!("Edge");
        clear_pending_stub_for_edit(&mut pending, &stub_name_path, &json!("Edge"));
        assert!(pending.is_empty());
        assert_eq!(strip_pending_empty_stubs(&draft, &pending), draft);

        // 模拟导航离开丢弃：重新添加未编辑占位项，清空 pending 后仅保留已保存条目。
        let (_, added_again) = add_pending_array_stub(
            &mut draft,
            &mut pending,
            &sources_path,
            json!({ "name": "", "path": "" }),
        );
        assert!(added_again);
        assert_eq!(pending.get("sources").copied(), Some(2));
        let dropped = strip_pending_empty_stubs(&draft, &pending);
        pending.clear();
        assert!(pending.is_empty());
        assert_eq!(dropped["sources"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn array_delete_undo_restores_at_original_index_and_invalidates_on_component_switch() {
        use std::collections::HashMap;

        use super::{
            DeletedArrayItem, Segment, invalidate_deleted_item_if_touched,
            restore_last_deleted_array_item,
        };

        let sources_path = vec![Segment::Key("sources".to_string())];
        let mut draft = json!({
            "sources": [
                { "name": "Chrome" },
                { "name": "Firefox" }
            ],
            "other": "keep"
        });
        let mut pending: HashMap<String, usize> = HashMap::from([("sources".to_string(), 1)]);

        // 删除下标 0（真实条目），下标 1 的占位项同步前移至 0。
        let removed = draft["sources"].as_array_mut().unwrap().remove(0);
        let mut last_deleted = Some(DeletedArrayItem {
            component_id: "bookmark-source".to_string(),
            path: sources_path.clone(),
            index: 0,
            value: removed,
        });
        pending.insert("sources".to_string(), 0);

        // 编辑无关字段不会作废撤销槽。
        invalidate_deleted_item_if_touched(&mut last_deleted, &[Segment::Key("other".to_string())]);
        assert!(last_deleted.is_some());

        // 同组件撤销：回插至原下标 0，占位项同步后移回 1，并清空撤销槽。
        let restored = restore_last_deleted_array_item(
            &mut last_deleted,
            Some("bookmark-source"),
            &mut draft,
            &mut pending,
        );
        assert_eq!(restored, Some(sources_path.clone()));
        assert_eq!(draft["sources"][0]["name"], "Chrome");
        assert_eq!(draft["sources"][1]["name"], "Firefox");
        assert_eq!(pending.get("sources").copied(), Some(1));
        assert!(last_deleted.is_none());

        // 若原下标越界（数组已缩短），撤销时夹紧到数组末尾。
        let mut short_draft = json!({ "sources": [] });
        let mut short_pending = HashMap::new();
        let mut oob_deleted = Some(DeletedArrayItem {
            component_id: "bookmark-source".to_string(),
            path: sources_path.clone(),
            index: 5,
            value: json!({ "name": "Safari" }),
        });
        let restored_oob = restore_last_deleted_array_item(
            &mut oob_deleted,
            Some("bookmark-source"),
            &mut short_draft,
            &mut short_pending,
        );
        assert_eq!(restored_oob, Some(sources_path.clone()));
        assert_eq!(short_draft["sources"], json!([{ "name": "Safari" }]));

        // 切换组件后拒绝撤销并清空撤销槽。
        let mut mismatch_deleted = Some(DeletedArrayItem {
            component_id: "bookmark-source".to_string(),
            path: sources_path.clone(),
            index: 0,
            value: json!({ "name": "Brave" }),
        });
        let denied = restore_last_deleted_array_item(
            &mut mismatch_deleted,
            Some("other-component"),
            &mut short_draft,
            &mut short_pending,
        );
        assert_eq!(denied, None);
        assert!(mismatch_deleted.is_none());
        assert_eq!(short_draft["sources"].as_array().unwrap().len(), 1);

        // 编辑同一数组任意字段后作废撤销槽。
        let mut same_array_deleted = Some(DeletedArrayItem {
            component_id: "bookmark-source".to_string(),
            path: sources_path,
            index: 0,
            value: json!({ "name": "Arc" }),
        });
        invalidate_deleted_item_if_touched(
            &mut same_array_deleted,
            &[
                Segment::Key("sources".to_string()),
                Segment::Index(0),
                Segment::Key("name".to_string()),
            ],
        );
        assert!(same_array_deleted.is_none());
    }

    #[test]
    fn rollback_invalidates_deleted_array_item_on_full_and_matching_partial_rollback() {
        use hare_plugin_api::config::SettingsContribution;

        use super::super::chrome::SaveIndicator;
        use super::{
            DeletedArrayItem, FieldPath, ImmediateRollbackState, Segment,
            apply_immediate_save_failure,
        };

        let contrib = SettingsContribution::from_entries(Vec::new()).expect("empty contribution");
        let sources_path: FieldPath = vec![Segment::Key("sources".to_string())];
        let title_path: FieldPath = vec![Segment::Key("title".to_string())];
        let toggle_path: FieldPath = vec![Segment::Key("toggle_a".to_string())];
        let nested_missing_path: FieldPath = vec![
            Segment::Key("sources".to_string()),
            Segment::Index(9),
            Segment::Key("name".to_string()),
        ];
        let deleted_a = || DeletedArrayItem {
            component_id: "bookmark-source".to_string(),
            path: sources_path.clone(),
            index: 0,
            value: json!({ "name": "A" }),
        };

        // 1. 全量回滚（失败路径为无关字段 title）必须清空 last_deleted_array_item，防止撤销重复插入 A。
        let mut draft = json!({ "sources": [{ "name": "B" }], "title": "new" });
        let mut saved = json!({ "sources": [{ "name": "A" }, { "name": "B" }], "title": "old" });
        let mut dirty = true;
        let mut save_state = SaveIndicator::Saving;
        let mut rev = 1_u64;
        let mut invalid = HashMap::new();
        let mut pending = HashMap::from([("sources".to_string(), 1)]);
        let mut last_deleted = Some(deleted_a());
        let mut err: Option<(FieldPath, String)> = None;
        let mut rollback = ImmediateRollbackState {
            draft: &mut draft,
            saved: &mut saved,
            dirty: &mut dirty,
            save_state: &mut save_state,
            immediate_revision: &mut rev,
            invalid_fields: &mut invalid,
            pending_new_array_items: &mut pending,
            last_deleted_array_item: &mut last_deleted,
            last_backend_error: &mut err,
            last_edited_path: Some(&title_path),
        };
        apply_immediate_save_failure(
            &mut rollback,
            &contrib,
            Some(&title_path),
            None,
            "title rejected",
        );
        assert_eq!(draft, saved);
        assert!(pending.is_empty());
        assert!(
            last_deleted.is_none(),
            "全量回滚恢复了 sources，必须同步清空 last_deleted_array_item"
        );

        // 2. 全量回滚（failed_edited_path 为 None）同样必须清空 last_deleted_array_item。
        let mut draft_none = json!({ "sources": [{ "name": "B" }], "title": "old" });
        let mut saved_none =
            json!({ "sources": [{ "name": "A" }, { "name": "B" }], "title": "old" });
        let mut dirty_none = true;
        let mut state_none = SaveIndicator::Saving;
        let mut rev_none = 2_u64;
        let mut invalid_none = HashMap::new();
        let mut pending_none = HashMap::new();
        let mut deleted_none = Some(deleted_a());
        let mut err_none: Option<(FieldPath, String)> = None;
        let mut rollback_none = ImmediateRollbackState {
            draft: &mut draft_none,
            saved: &mut saved_none,
            dirty: &mut dirty_none,
            save_state: &mut state_none,
            immediate_revision: &mut rev_none,
            invalid_fields: &mut invalid_none,
            pending_new_array_items: &mut pending_none,
            last_deleted_array_item: &mut deleted_none,
            last_backend_error: &mut err_none,
            last_edited_path: Some(&title_path),
        };
        apply_immediate_save_failure(&mut rollback_none, &contrib, None, None, "save rejected");
        assert!(deleted_none.is_none());

        // 3. 局部回滚无关字段 toggle_a 时，应保留针对 sources 的 last_deleted_array_item。
        let mut draft_other =
            json!({ "sources": [{ "name": "B" }], "toggle_a": true, "title": "n" });
        let mut saved_other =
            json!({ "sources": [{ "name": "B" }], "toggle_a": false, "title": "o" });
        let mut dirty_other = true;
        let mut state_other = SaveIndicator::Saving;
        let mut rev_other = 3_u64;
        let mut invalid_other = HashMap::new();
        let mut pending_other = HashMap::new();
        let mut deleted_other = Some(deleted_a());
        let mut err_other: Option<(FieldPath, String)> = None;
        let mut rollback_other = ImmediateRollbackState {
            draft: &mut draft_other,
            saved: &mut saved_other,
            dirty: &mut dirty_other,
            save_state: &mut state_other,
            immediate_revision: &mut rev_other,
            invalid_fields: &mut invalid_other,
            pending_new_array_items: &mut pending_other,
            last_deleted_array_item: &mut deleted_other,
            last_backend_error: &mut err_other,
            last_edited_path: Some(&title_path),
        };
        apply_immediate_save_failure(
            &mut rollback_other,
            &contrib,
            Some(&toggle_path),
            None,
            "toggle rejected",
        );
        assert!(
            deleted_other.is_some(),
            "局部回滚未触及 sources 时应保留撤销槽"
        );

        // 4. 局部回滚缺失嵌套下标并上浮至顶层 sources 时，必须按 reverted 清空 last_deleted_array_item。
        let mut draft_esc = json!({ "sources": [{ "name": "B" }], "title": "new" });
        let mut saved_esc = json!({ "sources": [{ "name": "A" }, { "name": "B" }], "title": "o" });
        let mut dirty_esc = true;
        let mut state_esc = SaveIndicator::Saving;
        let mut rev_esc = 4_u64;
        let mut invalid_esc = HashMap::new();
        let mut pending_esc = HashMap::from([("sources".to_string(), 0)]);
        let mut deleted_esc = Some(deleted_a());
        let mut err_esc: Option<(FieldPath, String)> = None;
        let mut rollback_esc = ImmediateRollbackState {
            draft: &mut draft_esc,
            saved: &mut saved_esc,
            dirty: &mut dirty_esc,
            save_state: &mut state_esc,
            immediate_revision: &mut rev_esc,
            invalid_fields: &mut invalid_esc,
            pending_new_array_items: &mut pending_esc,
            last_deleted_array_item: &mut deleted_esc,
            last_backend_error: &mut err_esc,
            last_edited_path: Some(&title_path),
        };
        apply_immediate_save_failure(
            &mut rollback_esc,
            &contrib,
            Some(&nested_missing_path),
            None,
            "nested rejected",
        );
        assert_eq!(draft_esc["sources"], saved_esc["sources"]);
        assert!(pending_esc.is_empty());
        assert!(
            deleted_esc.is_none(),
            "缺失嵌套下标上浮回滚 sources 后必须清空 last_deleted_array_item"
        );
    }

    #[test]
    fn min_items_blocks_deleting_last_persisted_item_when_pending_stub_exists() {
        use super::can_remove_array_item;

        let pending_one = HashMap::from([("sources".to_string(), 1)]);
        // draft = [A, stub]，min_items = 1：禁止删除真实项 A，仍允许移除占位项 stub。
        assert!(!can_remove_array_item(
            &pending_one,
            "sources",
            2,
            0,
            Some(1)
        ));
        assert!(can_remove_array_item(
            &pending_one,
            "sources",
            2,
            1,
            Some(1)
        ));

        // draft = [A, B, stub]，min_items = 1：有效长度 2 > 1，真实项和占位项均可删除。
        let pending_two = HashMap::from([("sources".to_string(), 2)]);
        assert!(can_remove_array_item(
            &pending_two,
            "sources",
            3,
            0,
            Some(1)
        ));
        assert!(can_remove_array_item(
            &pending_two,
            "sources",
            3,
            2,
            Some(1)
        ));

        // 无占位项且长度等于 min_items 时禁止删除；无 min_items 约束或过期越界占位下标不误伤。
        let empty = HashMap::new();
        assert!(!can_remove_array_item(&empty, "sources", 1, 0, Some(1)));
        assert!(can_remove_array_item(&empty, "sources", 1, 0, None));
        let stale_pending = HashMap::from([("sources".to_string(), 5)]);
        assert!(can_remove_array_item(
            &stale_pending,
            "sources",
            2,
            0,
            Some(1)
        ));
    }

    #[test]
    fn format_form_save_error_notification_keys_per_component_and_prefixes_name() {
        use super::format_form_save_error_notification;

        assert_eq!(
            format_form_save_error_notification("comp-a", Some("常规"), true, "disk full"),
            ("form-save-comp-a".to_string(), "disk full".to_string())
        );
        assert_eq!(
            format_form_save_error_notification("comp-a", Some("常规"), false, "disk full"),
            (
                "form-save-comp-a".to_string(),
                "常规: disk full".to_string()
            )
        );
        assert_eq!(
            format_form_save_error_notification("comp-a", None, false, "disk full"),
            (
                "form-save-comp-a".to_string(),
                "comp-a: disk full".to_string()
            )
        );
        assert_eq!(
            format_form_save_error_notification("comp-a", Some("  "), false, "disk full"),
            (
                "form-save-comp-a".to_string(),
                "comp-a: disk full".to_string()
            )
        );
        assert_eq!(
            format_form_save_error_notification("comp-a", Some("常规"), false, ""),
            ("form-save-comp-a".to_string(), "常规".to_string())
        );
    }

    #[gpui_kit::test]
    async fn flushed_on_navigate_save_failure_notifies_without_rolling_back_current_component(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::component::{Root, WindowExt as _};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use hare_core::builtin_plugin::config::appearance_config::AppearanceConfigComponent;
        use hare_core::builtin_plugin::config::general_config::GeneralConfigComponent;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::{APPEARANCE_CONFIG_ID, ConfigManager, GENERAL_CONFIG_ID};
        use hare_core::core::i18n::I18nManager;
        use hare_core::plugin_framework::plugin_manager::PluginManager;
        use hare_core::runtime;
        use hare_core::sdk::HostApi;
        use hare_core::state::app_state::AppState;
        use hare_plugin_api::config::SettingsContribution;
        use hare_plugin_api::host::PluginHandle;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        use super::{QueuedFormSaveRequest, SaveIndicator};
        use crate::host::GpuiHost;
        use crate::settings::shell::SettingsShell;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-form-nav-save-fail-test-{}-{}",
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
        state.set_core_handle(Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        )));
        state.set_host_api(host_api.clone());
        let locales_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(GeneralConfigComponent::new(host_api.clone())))
                .await
                .expect("register general-config");
            cm.register(Arc::new(AppearanceConfigComponent::new(host_api)))
                .await
                .expect("register appearance-config");
        });
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(cm);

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
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let shell_slot: Rc<RefCell<Option<gpui_kit::Entity<SettingsShell>>>> =
            Rc::new(RefCell::new(None));
        let shell_capture = shell_slot.clone();
        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(960.), px(680.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let shell = cx.new(|cx| {
                        SettingsShell::new(state.clone(), host.clone(), None, window, cx)
                    });
                    *shell_capture.borrow_mut() = Some(shell.clone());
                    cx.new(|cx| Root::new(shell, window, cx))
                },
            )
        });
        let (window, _root) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");
        let view = shell_slot.borrow().clone().expect("captured shell view");

        let empty_contrib =
            SettingsContribution::from_entries(Vec::new()).expect("empty contribution");
        cx.update_window(window, |_, window, cx| {
            // (a) IdleFailed 在已切换组件后仍弹常驻错误通知并带组件显示名，且不回滚当前组件状态。
            view.update(cx, |shell, cx| {
                shell.form.selected_component = Some(APPEARANCE_CONFIG_ID.to_string());
                shell.form.load_epoch = 11;
                shell.form.draft = json!({ "window_width": 999 });
                shell.form.saved = json!({ "window_width": 800 });
                shell.form.save_state = SaveIndicator::Saving;
                let dispatched = shell.form.persist_queue.enqueue(QueuedFormSaveRequest {
                    component_id: GENERAL_CONFIG_ID.to_string(),
                    values: json!({ "language": "en-US" }),
                    contribution: empty_contrib.clone(),
                    is_immediate: true,
                    save_revision: 1,
                    load_epoch: 10,
                    edited_path: None,
                    flush: None,
                });
                assert!(dispatched.is_some());
                shell.handle_form_save_finished(
                    GENERAL_CONFIG_ID,
                    Err("boom-idle".to_string()),
                    window,
                    cx,
                );
                assert_eq!(shell.form.draft, json!({ "window_width": 999 }));
                assert_eq!(shell.form.saved, json!({ "window_width": 800 }));
                assert_eq!(shell.form.save_state, SaveIndicator::Saving);
            });
            window.render_frame(cx);
            assert_eq!(window.notifications(cx).len(), 1);
            assert!(
                window
                    .try_find(format!("settings-toast-copy-form-save-{GENERAL_CONFIG_ID}"))
                    .is_some(),
                "expected per-component IdleFailed toast action button"
            );

            // (b) DispatchNext（跨组件/过期修订号）：另一组件失败仍会推送独立通知，且不回滚当前组件状态。
            view.update(cx, |shell, cx| {
                shell.form.selected_component = Some("other-component".to_string());
                shell.form.load_epoch = 12;
                let first = shell.form.persist_queue.enqueue(QueuedFormSaveRequest {
                    component_id: APPEARANCE_CONFIG_ID.to_string(),
                    values: json!({ "window_width": 700 }),
                    contribution: empty_contrib.clone(),
                    is_immediate: true,
                    save_revision: 2,
                    load_epoch: 10,
                    edited_path: None,
                    flush: None,
                });
                let second = shell.form.persist_queue.enqueue(QueuedFormSaveRequest {
                    component_id: APPEARANCE_CONFIG_ID.to_string(),
                    values: json!({ "window_width": 720 }),
                    contribution: empty_contrib.clone(),
                    is_immediate: true,
                    save_revision: 3,
                    load_epoch: 10,
                    edited_path: None,
                    flush: None,
                });
                assert!(first.is_some());
                assert!(second.is_none());
                shell.handle_form_save_finished(
                    APPEARANCE_CONFIG_ID,
                    Err("boom-queued".to_string()),
                    window,
                    cx,
                );
                assert_eq!(shell.form.draft, json!({ "window_width": 999 }));
                assert_eq!(shell.form.saved, json!({ "window_width": 800 }));
                assert_eq!(shell.form.save_state, SaveIndicator::Saving);
            });
            window.render_frame(cx);
            assert_eq!(window.notifications(cx).len(), 2);
            assert!(
                window
                    .try_find(format!(
                        "settings-toast-copy-form-save-{APPEARANCE_CONFIG_ID}"
                    ))
                    .is_some(),
                "expected separate DispatchNext notification keyed by appearance component"
            );

            // (c) 同一组件再次失败按 `form-save-{component_id}` 去重替换，不堆叠重复通知。
            view.update(cx, |shell, cx| {
                let again = shell.form.persist_queue.enqueue(QueuedFormSaveRequest {
                    component_id: GENERAL_CONFIG_ID.to_string(),
                    values: json!({ "language": "zh-Hant" }),
                    contribution: empty_contrib.clone(),
                    is_immediate: true,
                    save_revision: 4,
                    load_epoch: 10,
                    edited_path: None,
                    flush: None,
                });
                assert!(again.is_some());
                shell.handle_form_save_finished(
                    GENERAL_CONFIG_ID,
                    Err("boom-repeat".to_string()),
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert_eq!(window.notifications(cx).len(), 2);
        })
        .expect("verify flushed-on-navigate save failure notifications");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn load_component_resets_scroll_offset_only_on_component_switch(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use gpui_kit::{
            AppContext as _, Bounds, Point, WindowBounds, WindowOptions, point, px, size,
        };
        use hare_core::builtin_plugin::config::appearance_config::AppearanceConfigComponent;
        use hare_core::builtin_plugin::config::general_config::GeneralConfigComponent;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::{APPEARANCE_CONFIG_ID, ConfigManager, GENERAL_CONFIG_ID};
        use hare_core::core::i18n::I18nManager;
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
        use crate::settings::shell::SettingsShell;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hare-form-scroll-reset-test-{}-{}",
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
        state.set_core_handle(Arc::new(PluginHandle::new(
            "__test-core__".to_string(),
            Default::default(),
            caps,
            host_api.clone(),
        )));
        state.set_host_api(host_api.clone());
        let locales_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/hare-core/locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_agent_history_store(Arc::new(AgentHistoryStore::in_memory()));
        let cm = Arc::new(ConfigManager::new(dir.clone()));
        runtime::block_on(async {
            cm.register(Arc::new(GeneralConfigComponent::new(host_api.clone())))
                .await
                .expect("register general-config");
            cm.register(Arc::new(AppearanceConfigComponent::new(host_api)))
                .await
                .expect("register appearance-config");
        });
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(cm);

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
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_init, &host_init, cx);
        });

        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(960.), px(680.)),
                    })),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| SettingsShell::new(state.clone(), host.clone(), None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open settings window");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.form.selected_component = Some(GENERAL_CONFIG_ID.to_string());
                shell.load_component(window, cx);
                shell
                    .form
                    .scroll_handle
                    .set_offset(point(px(0.), px(-240.)));

                // 重载同一组件保留当前滚动偏移。
                shell.load_component(window, cx);
                assert_eq!(shell.form.scroll_handle.offset(), point(px(0.), px(-240.)));

                // 切换到不同组件时重置滚动偏移至顶部。
                shell.form.selected_component = Some(APPEARANCE_CONFIG_ID.to_string());
                shell.load_component(window, cx);
                assert_eq!(shell.form.scroll_handle.offset(), Point::default());

                // 跨组件 reveal 字段后，偏移仍归零且 `pending_reveal_scroll` 被置位以驱动滚动定位。
                shell
                    .form
                    .scroll_handle
                    .set_offset(point(px(0.), px(-180.)));
                shell.reveal_component_field(
                    GENERAL_CONFIG_ID,
                    Some("language".to_string()),
                    window,
                    cx,
                );
                assert_eq!(shell.form.scroll_handle.offset(), Point::default());
                assert!(shell.form.pending_reveal_scroll);
            });
        })
        .expect("verify scroll reset on component switch");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
