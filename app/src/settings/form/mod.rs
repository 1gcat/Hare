//! 通用 Schema 表单编辑器状态、字段同步与搜索管道主从外壳状态管理。

mod render;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::channel::oneshot;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::color_picker::{ColorPickerEvent, ColorPickerState};
use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::{
    div, App, AppContext as _, Context, Entity, Focusable as _, Hsla, Image, IntoElement,
    KeyDownEvent, ParentElement as _, PathPromptOptions, Render, SharedString, Styled as _,
    Subscription, Window,
};
use hare_core::core::config::models::{ComponentInfo, ComponentSchema};
use hare_core::core::config::WINDOW_BEHAVIOR_CONFIG_ID;
use hare_core::core::host::Host as _;
use hare_core::runtime;
use hare_core::state::app_state::AppState;
use hare_plugin_api::common::ImageUtils;
use hare_plugin_api::config::{
    ComponentType, DataActionBinding, DetailActionDef, EffectActionBinding, FieldAction,
    FieldUiMetadata, ModelPickerFilter, PathMode, SchemaKind, SchemaNode, WidgetHint,
};
use hare_plugin_api::services::model::ModelService as _;
use serde_json::{json, Value};

use crate::hotkey::{record_hotkey_keystroke, RecordedHotkeyOutcome};
use crate::search::decode_icon;
use crate::theme;

use super::model_picker::{
    build_model_picker_items, ModelPickerItem, ModelPickerLabels, ModelSelectionHealth,
};
use super::schema::{self, FieldPath, Segment};
use super::shell::{
    resolve_post_flush_action, tr, FlushTarget, Page, PendingNavigation, PostFlushAction,
    SettingsShell, SettingsSubView, SubViewEscapeEffect, SubViewGuardState,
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

/// 通用 Schema 表单编辑器状态与搜索管道主从外壳状态（仅限 `settings` 模块使用）。
pub(in crate::settings) struct ComponentForm {
    /// 内核状态引用（供加载配置、动作执行、即时保存落盘与弃稿重载使用）。
    state: Arc<AppState>,
    /// 搜索管道当前选中的分组键（如 `"DataSource"`）。
    pub(in crate::settings) pipeline_group: String,
    /// 搜索管道流程图是否展开。
    pub(in crate::settings) pipeline_flow_expanded: bool,
    /// 当前选中的可配置组件 id。
    pub(in crate::settings) selected_component: Option<String>,
    /// 当前组件的 schema 描述；未选中时为 `None`。
    pub(in crate::settings) schema: Option<ComponentSchema>,
    /// 本地编辑草稿 JSON。
    pub(in crate::settings) draft: Value,
    /// 最近一次已保存或加载的配置快照 JSON。
    pub(in crate::settings) saved: Value,
    /// 字段 key 精确过滤（来自 AI 助手引用跳转）。
    pub(in crate::settings) field_filter: Option<String>,
    /// 从插件管理页进入原生 schema 设置时的所属插件上下文。
    pub(in crate::settings) plugin_component_scope: Option<PluginComponentScope>,
    /// 字段文本输入框缓存（按字段路径键索引）。
    pub(in crate::settings) inputs: HashMap<String, Entity<InputState>>,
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
    /// 重置按钮是否处于二次确认状态。
    pub(super) reset_armed: bool,
    /// 即时保存防抖递增修订号（用于丢弃过时防抖和刷新后校验一致性）。
    pub(in crate::settings) immediate_revision: u64,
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
            pipeline_flow_expanded: false,
            selected_component: None,
            schema: None,
            draft: json!({}),
            saved: json!({}),
            field_filter: None,
            plugin_component_scope: None,
            inputs: HashMap::new(),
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
            images: HashMap::new(),
            image_loading: HashSet::new(),
            image_attempted: HashSet::new(),
            image_errors: HashMap::new(),
            hotkey_recording: None,
            field_subscriptions: Vec::new(),
            dirty: false,
            reset_armed: false,
            immediate_revision: 0,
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

    /// 清空当前组件表单关联的草稿、输入控件缓存与非法颜色标记（不改变页面与导航归属）。
    pub(in crate::settings) fn clear_editor_state(&mut self) {
        self.hotkey_recording = None;
        self.draft = json!({});
        self.saved = json!({});
        self.inputs.clear();
        self.color_pickers.clear();
        self.invalid_fields.clear();
        self.search_inputs.clear();
        self.tag_inputs.clear();
        self.data_options.clear();
        self.data_options_attempted.clear();
        self.search_results.clear();
        self.detail_search_inputs.clear();
        self.detail_previews.clear();
        self.detail_loading.clear();
        self.detail_errors.clear();
        self.action_loading.clear();
        self.action_feedback.clear();
        self.fonts.clear();
        self.fonts_attempted.clear();
        self.font_errors.clear();
        self.font_selects.clear();
        self.select_states.clear();
        self.model_selects.clear();
        self.model_select_filters.clear();
        self.images.clear();
        self.image_loading.clear();
        self.image_attempted.clear();
        self.image_errors.clear();
        self.field_subscriptions.clear();
        self.dirty = false;
        self.reset_armed = false;
    }

    /// 清空插件原生 schema 子页上下文与表单编辑态。
    pub(in crate::settings) fn clear_plugin_subpage_state(&mut self) {
        self.plugin_component_scope = None;
        self.selected_component = None;
        self.schema = None;
        self.clear_editor_state();
    }

    /// 选择组件后重新加载 schema、配置值并预创建所有输入控件。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与 `SettingsShell` 视图上下文。
    pub(in crate::settings) fn load_component(
        &mut self,
        window: &mut Window,
        cx: &mut Context<SettingsShell>,
    ) {
        self.immediate_revision = self.immediate_revision.wrapping_add(1);
        let Some(component_id) = self.selected_component.clone() else {
            return;
        };
        self.clear_editor_state();
        let config = self.state.get_config_manager();
        self.schema = config.get_component_schema(&component_id);
        self.draft = config
            .get_settings(&component_id)
            .unwrap_or_else(|| json!({}));
        self.saved = self.draft.clone();
        self.field_filter = None;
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
                    let text = value_text(&current);
                    let is_color = matches!(widget, WidgetHint::Color);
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
        let key = path_id(path);
        if self.inputs.contains_key(&key) {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
        let path = path.to_vec();
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |this: &mut SettingsShell, input, event, window, cx| match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    this.apply_text(path.clone(), text, kind, window, cx);
                }
                InputEvent::Focus => {
                    this.form.hotkey_recording = None;
                    cx.notify();
                }
                _ => {}
            },
        );
        self.field_subscriptions.push(subscription);
        self.inputs.insert(key, input);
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

    /// 发起异步保存并在指定即时冲刷目标时等待落盘成功后通知外壳关闭或退出子页。
    ///
    /// 参数：`flush` - 若由关窗/退出子页冲刷触发，携带 `(目标, 发起时防抖修订号)`；
    /// `window`/`cx` - GPUI 上下文。
    /// 返回：`Ok(())` 表示已提交或无 schema 可提交；存在非法颜色输入时返回错误 i18n key。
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
        let id_for_view = component_id.clone();
        let config = self.state.get_config_manager();
        let contribution = schema.contribution.clone();
        let is_immediate = schema::is_immediate(&contribution);
        let values = contribution.strip_transient(self.draft.clone());
        let saved_values = values.clone();
        let contribution_for_done = contribution.clone();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let _ = sender.send(config.apply_settings(&component_id, values).await);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let same_component =
                    this.form.selected_component.as_deref() == Some(id_for_view.as_str());
                if !same_component {
                    return;
                }
                let save_succeeded = match result {
                    Ok(Ok(())) => {
                        this.form.saved = saved_values;
                        this.form.dirty = contribution_for_done
                            .strip_transient(this.form.draft.clone())
                            != this.form.saved;
                        true
                    }
                    Ok(Err(error)) => {
                        let title = this.tr("settings.saveFailed");
                        this.push_settings_error_toast(
                            "form-save",
                            &title,
                            &error.to_string(),
                            window,
                            cx,
                        );
                        false
                    }
                    Err(_) => {
                        let title = this.tr("settings.saveFailed");
                        this.push_settings_error_toast("form-save", &title, &title, window, cx);
                        false
                    }
                };
                let action = resolve_post_flush_action(
                    save_succeeded,
                    this.page() == Page::Component && same_component,
                    flush.is_some_and(|(_, revision)| this.form.immediate_revision == revision),
                    !this.form.dirty && this.form.invalid_fields.is_empty(),
                    this.form.plugin_component_scope.is_some(),
                    flush.map(|(target, _)| target),
                );
                match action {
                    PostFlushAction::HideWindow => {
                        this.host.hide_settings_window();
                    }
                    PostFlushAction::ExitPluginSubpage => {
                        this.exit_plugin_component_subpage_now(window, cx);
                    }
                    PostFlushAction::StayOpen => {
                        if save_succeeded && !is_immediate {
                            this.push_settings_success_toast(
                                "form-save-ok",
                                None,
                                this.tr("settings.saveSuccess"),
                                window,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }
}

impl SettingsSubView for ComponentForm {
    fn guard_state(&self) -> SubViewGuardState {
        SubViewGuardState {
            hotkey_recording: self.hotkey_recording.is_some(),
            inline_editing: false,
            auxiliary_panel_open: false,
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
                self.clear_plugin_subpage_state();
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
        if !self.dirty || !self.is_current_component_immediate() || !self.invalid_fields.is_empty()
        {
            return false;
        }
        self.immediate_revision = self.immediate_revision.wrapping_add(1);
        let revision = self.immediate_revision;
        let _ = self.submit_save_with_flush(Some((target, revision)), window, cx);
        true
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<SettingsShell>) {
        self.hotkey_recording = None;
        self.immediate_revision = self.immediate_revision.wrapping_add(1);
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
        self.form.clear_editor_state();
        cx.notify();
    }

    /// 展开或折叠搜索管道流程图。
    pub(super) fn toggle_pipeline_flow(&mut self, cx: &mut Context<Self>) {
        self.form.pipeline_flow_expanded = !self.form.pipeline_flow_expanded;
        cx.notify();
    }

    /// 搜索管道流程图是否展开。
    pub(super) fn pipeline_flow_expanded(&self) -> bool {
        self.form.pipeline_flow_expanded
    }

    /// 设置指定组件的启用状态；成功时开关与列表项实时反馈，失败时弹常驻错误通知。
    /// 参数：`component_id` - 组件 id；`enabled` - 目标状态；`window`/`cx` - GPUI 上下文。
    /// 返回：无。
    pub(super) fn set_component_enabled(
        &mut self,
        component_id: &str,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let config = self.state.get_config_manager();
        if let Err(error) = config.set_enabled(component_id, enabled) {
            let title = self.tr("settings.toggleFailed");
            self.push_settings_error_toast(
                format!("toggle-comp-{component_id}"),
                &title,
                &error.to_string(),
                window,
                cx,
            );
        } else if let Some(item) = self
            .components
            .iter_mut()
            .find(|item| item.component_id == component_id)
        {
            item.enabled = enabled;
        }
        cx.notify();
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

    /// 重置按钮是否处于确认态。
    pub(super) fn reset_armed(&self) -> bool {
        self.form.reset_armed
    }

    /// 清空插件原生 schema 子页状态并回到插件管理列表。
    pub(super) fn reset_plugin_component_subpage_state(&mut self, cx: &mut Context<Self>) {
        self.form.clear_plugin_subpage_state();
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
        if scope.is_empty() {
            let key = ui.pointer.rsplit('/').next().unwrap_or(&ui.pointer);
            if let Some(filter) = &self.form.field_filter {
                if !matches_top_level_field_filter(key, filter) {
                    return false;
                }
            }
            if !self.filter_query.trim().is_empty() {
                let label = self.tr(&ui.label);
                let description = self.tr(&ui.description);
                if !matches_field_filter(&self.filter_query, key, &label, &description) {
                    return false;
                }
            }
        }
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

    /// 切换组件启用状态；成功时由开关与状态标签直接呈现，失败时弹常驻错误通知。
    pub(super) fn toggle_enabled(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(component) = self.component_info().cloned() else {
            return;
        };
        let enabled = !component.enabled;
        let config = self.state.get_config_manager();
        if let Err(error) = config.set_enabled(&component.component_id, enabled) {
            let title = self.tr("settings.toggleFailed");
            self.push_settings_error_toast(
                format!("toggle-comp-{}", component.component_id),
                &title,
                &error.to_string(),
                window,
                cx,
            );
        } else if let Some(item) = self
            .components
            .iter_mut()
            .find(|item| item.component_id == component.component_id)
        {
            item.enabled = enabled;
        }
        cx.notify();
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

    /// 取消重置确认态。
    pub(super) fn cancel_reset(&mut self, cx: &mut Context<Self>) {
        if self.form.reset_armed {
            self.form.reset_armed = false;
            cx.notify();
        }
    }

    /// 重置当前组件设置；首次点击进入确认态，异步结果通过通知气泡反馈。
    pub(super) fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form.cancel_hotkey_recording();
        if !self.form.reset_armed {
            self.form.reset_armed = true;
            cx.notify();
            return;
        }
        self.form.reset_armed = false;
        self.form.immediate_revision = self.form.immediate_revision.wrapping_add(1);
        let Some(schema) = self.form.schema.as_ref() else {
            return;
        };
        let component_id = schema.component_id.clone();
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

    /// 字符串输入框变更；数值与颜色格式校验结果就地写入 `invalid_fields` 并在字段下方内联呈现。
    pub(super) fn apply_text(
        &mut self,
        path: FieldPath,
        text: String,
        kind: TextKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match kind {
            TextKind::Text => {
                self.form.invalid_fields.remove(&path_id(&path));
                self.set_value(&path, Value::String(text), window, cx);
            }
            TextKind::Number { nullable } | TextKind::Integer { nullable } => {
                let is_integer = matches!(kind, TextKind::Integer { .. });
                if apply_numeric_edit(
                    &mut self.form.draft,
                    &mut self.form.invalid_fields,
                    &path,
                    &text,
                    is_integer,
                    nullable,
                ) {
                    self.mark_draft_changed(window, cx);
                } else {
                    self.form.immediate_revision = self.form.immediate_revision.wrapping_add(1);
                    cx.notify();
                }
            }
            TextKind::Color => {
                if let Some(hsla) = apply_color_edit(
                    &mut self.form.draft,
                    &mut self.form.invalid_fields,
                    &path,
                    &text,
                ) {
                    let key = path_id(&path);
                    if let Some(picker) = self.form.color_pickers.get(&key).cloned() {
                        picker.update(cx, |state, cx| {
                            state.set_value(hsla, window, cx);
                        });
                    }
                    self.mark_draft_changed(window, cx);
                } else {
                    self.form.immediate_revision = self.form.immediate_revision.wrapping_add(1);
                    cx.notify();
                }
            }
        }
    }

    /// 添加数组元素。
    pub(super) fn add_array_item(
        &mut self,
        path: &[Segment],
        item_schema: &SchemaNode,
        max_items: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut values = self
            .value(path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if max_items.is_some_and(|max| values.len() >= max) {
            return;
        }
        values.push(schema::default_value(item_schema));
        self.form.inputs.clear();
        self.form.color_pickers.clear();
        self.form.invalid_fields.clear();
        self.form.select_states.clear();
        self.form.model_selects.clear();
        self.form.model_select_filters.clear();
        self.form.field_subscriptions.clear();
        self.set_value(path, Value::Array(values), window, cx);
        self.prepare_inputs(window, cx);
    }

    /// 删除数组元素。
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
        if min_items.is_some_and(|min| values.len() <= min) {
            return;
        }
        if values.try_remove(index).is_none() {
            return;
        }
        self.form.inputs.clear();
        self.form.color_pickers.clear();
        self.form.invalid_fields.clear();
        self.form.select_states.clear();
        self.form.model_selects.clear();
        self.form.model_select_filters.clear();
        self.form.field_subscriptions.clear();
        self.set_value(path, Value::Array(values), window, cx);
        self.prepare_inputs(window, cx);
    }

    /// 取已创建的字段输入框。
    pub(super) fn input(&self, path: &[Segment]) -> Option<Entity<InputState>> {
        self.form.inputs.get(&path_id(path)).cloned()
    }

    /// 取已创建的颜色字段调色盘状态。
    pub(super) fn color_picker(&self, path: &[Segment]) -> Option<Entity<ColorPickerState>> {
        self.form.color_pickers.get(&path_id(path)).cloned()
    }

    /// 读取指定字段当前的内联格式校验错误 i18n key（覆盖颜色、浮点数与整数输入）。
    pub(super) fn field_validation_error(&self, path: &[Segment]) -> Option<&'static str> {
        self.form.invalid_fields.get(&path_id(path)).copied()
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
                    if !binding.value_field.is_empty() {
                        if let Some(field_value) = object.get(&binding.value_field) {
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
                if let Some(object) = value.as_object() {
                    if let Some(field_key) = path.last().and_then(|segment| match segment {
                        Segment::Key(key) => Some(key.clone()),
                        Segment::Index(_) => None,
                    }) {
                        if should_write_effect_field(binding, &field_key) {
                            if let Some(field_value) = object.get(&field_key) {
                                self.write_action_value(path, field_value.clone(), window, cx);
                            }
                        }
                    }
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

    /// 取或创建原生模型池下拉选择器，并返回当前选值相对于实时模型池的健康状态。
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
        let models = self.state.get_model_manager().list_models();
        let current = self
            .value(path)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let labels = ModelPickerLabels::from_state(&self.state);
        let (items, health) = build_model_picker_items(&models, &current, filter, &labels);
        if let Some(state) = self.form.model_selects.get(&key) {
            return (state.clone(), health);
        }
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
            .insert(key, (path.to_vec(), filter.clone()));
        (state, health)
    }

    /// 响应模型池变更事件（`MODEL_CONFIG_ID`），就地刷新当前表单中全部 `WidgetHint::Model` 选择器。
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

    /// 就地同步单个 `WidgetHint::Model` 选择器的实时模型池选项与选中值。
    fn sync_single_model_select(&self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(select) = self.form.model_selects.get(key).cloned() else {
            return;
        };
        let Some((path, filter)) = self.form.model_select_filters.get(key) else {
            return;
        };
        let models = self.state.get_model_manager().list_models();
        let current = self
            .value(path)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let labels = ModelPickerLabels::from_state(&self.state);
        let (items, _) = build_model_picker_items(&models, &current, filter, &labels);
        select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(items), window, cx);
            if current.is_empty() {
                state.set_selected_index(None, window, cx);
            } else {
                state.set_selected_value(&current, window, cx);
            }
        });
    }

    /// 确保图片预览已开始加载。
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
        self.form.image_attempted.insert(key.clone());
        if value.starts_with("data:") {
            if let Some(image) = decode_icon(value) {
                self.form.images.insert(key, image);
            }
            return;
        }
        if value.starts_with("http://") || value.starts_with("https://") {
            return;
        }
        self.form.image_loading.insert(key.clone());
        let handle = self.state.get_core_handle();
        let resource_id = value.to_string();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = handle
                .resource_get(&resource_id)
                .await
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                this.form.image_loading.remove(&key);
                match result {
                    Ok(Ok(bytes)) => {
                        this.form.image_errors.remove(&key);
                        let data_url = ImageUtils::to_data_url(&bytes);
                        if let Some(image) = decode_icon(&data_url) {
                            this.form.images.insert(key, image);
                        }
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

    /// 清除图片预览缓存与失败态，供重新上传、重试加载或清空字段使用。
    pub(super) fn clear_image(&mut self, path: &[Segment]) {
        let key = path_id(path);
        self.form.images.remove(&key);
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
                        this.clear_image(&path);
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

    /// 写入字段值并处理脏状态与即时保存。
    pub(super) fn set_value(
        &mut self,
        path: &[Segment],
        value: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        schema::set_value(&mut self.form.draft, path, value);
        self.mark_draft_changed(window, cx);
    }

    /// 刷新草稿脏态、重置确认态、触发即时保存防抖并通知重绘。
    fn mark_draft_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form.dirty = self.form.draft != self.form.saved;
        self.form.reset_armed = false;
        self.schedule_immediate_save(window, cx);
        cx.notify();
    }

    /// 写入动作结果并同步已创建的文本输入框。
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
        self.set_value(path, value, window, cx);
    }

    /// 为动作追加的数组条目创建输入框。
    fn prepare_action_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prepare_inputs(window, cx);
    }

    /// 即时保存策略下，防抖提交当前 draft；存在非法格式输入时取消在途防抖并暂缓保存。
    fn schedule_immediate_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        let revision = self.form.immediate_revision;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.form.immediate_revision == revision {
                    this.save(window, cx);
                }
            });
        })
        .detach();
    }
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

/// 候选项注册表组件 ID（与后端 `hare_core::builtin_plugin::config::candidate_registry_config::CANDIDATE_REGISTRY_CONFIG_ID` 保持一致）。
const CANDIDATE_REGISTRY_CONFIG_ID: &str = "candidate-registry-config";

/// 对分类下的组件页签进行稳定排序：常规组件按 `(priority, component_id)` 升序，
/// `candidate-registry-config` 固定排在末尾（即便存在更高 priority 的组件）。
///
/// 参数：components - 待排序的组件列表切片。
pub(in crate::settings) fn sort_category_components(components: &mut [ComponentInfo]) {
    components.sort_by(|a, b| {
        (
            a.component_id == CANDIDATE_REGISTRY_CONFIG_ID,
            a.priority,
            a.component_id.as_str(),
        )
            .cmp(&(
                b.component_id == CANDIDATE_REGISTRY_CONFIG_ID,
                b.priority,
                b.component_id.as_str(),
            ))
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

/// 判断顶层字段键是否匹配单字段定位过滤条件（支持 `父key.子key` 嵌套路径落位到其顶层父字段）。
///
/// 参数：`top_key` - 当前表单顶层字段键；`filter` - 跳转传入的字段过滤键。
/// 返回：完全相等或 `filter` 的首段等于 `top_key` 时返回 `true`。
pub(in crate::settings) fn matches_top_level_field_filter(top_key: &str, filter: &str) -> bool {
    let target_top = filter.split('.').next().unwrap_or(filter);
    top_key == filter || top_key == target_top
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

/// 字段过滤匹配：按字段 key、本地化标签、说明做大小写不敏感子串匹配。
pub(super) fn matches_field_filter(query: &str, key: &str, label: &str, description: &str) -> bool {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    key.to_lowercase().contains(&needle)
        || label.to_lowercase().contains(&needle)
        || description.to_lowercase().contains(&needle)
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
        hotkey_main_key, record_hotkey_keystroke, shifted_symbol_key, RecordedHotkeyOutcome,
    };

    use super::{
        apply_color_edit, apply_numeric_edit, array_item_path_mode, build_select_items,
        font_source_key, has_pending_component_edits, is_inline_row_widget,
        is_transient_effect_button_only, matches_field_filter, parse_action_feedback,
        parse_color_edit, should_schedule_immediate_save, should_show_dirty_bar,
        should_write_effect_field, sort_category_components, sync_window_position_in_buffers,
        validate_can_save, Page, Segment, CANDIDATE_REGISTRY_CONFIG_ID,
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
    fn matches_field_filter_matches_key_label_and_description_case_insensitively() {
        assert!(matches_field_filter("", "theme", "主题", "选择浅色或深色"));
        assert!(matches_field_filter(
            "THEME",
            "theme",
            "主题",
            "选择浅色或深色"
        ));
        assert!(matches_field_filter(
            "外观",
            "bg_primary",
            "外观背景",
            "窗口主色"
        ));
        assert!(matches_field_filter(
            "windows",
            "theme",
            "主题",
            "跟随 Windows 系统主题"
        ));
        assert!(!matches_field_filter("hotkey", "theme", "主题", "颜色"));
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
    fn core_category_places_general_first_and_candidate_registry_last() {
        let mut comps = vec![
            mock_core_component(CANDIDATE_REGISTRY_CONFIG_ID, 5),
            mock_core_component("future-z-config", 1200),
            mock_core_component("general-config", 10),
            mock_core_component("hotkey-config", 40),
        ];
        sort_category_components(&mut comps);
        assert_eq!(comps.first().unwrap().component_id, "general-config");
        assert_eq!(
            comps.last().unwrap().component_id,
            CANDIDATE_REGISTRY_CONFIG_ID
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
    fn top_level_field_filter_matches_exact_and_nested_dot_paths() {
        use super::matches_top_level_field_filter;

        assert!(matches_top_level_field_filter("theme", "theme"));
        assert!(matches_top_level_field_filter(
            "models",
            "models.chat_capabilities"
        ));
        assert!(matches_top_level_field_filter("rules", "rules.target"));
        assert!(!matches_top_level_field_filter(
            "theme",
            "models.chat_capabilities"
        ));
        assert!(!matches_top_level_field_filter("model", "models.name"));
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
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size, AppContext as _, Bounds, Point, WindowBounds, WindowOptions};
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
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size, AppContext as _, Bounds, Point, WindowBounds, WindowOptions};
        use hare_core::builtin_plugin::config::model_config::ModelConfigComponent;
        use hare_core::builtin_plugin::triggerable::translator::TranslatorPlugin;
        use hare_core::core::agent::AgentHistoryStore;
        use hare_core::core::config::ConfigManager;
        use hare_core::core::i18n::I18nManager;
        use hare_core::core::model::{
            ChatModelConfig, ModelConfigSettings, ModelEntryConfig, ProviderConfig,
            ProviderProtocol, MODEL_CONFIG_ID,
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
            assert!(
                window.try_find("settings-model-hint-model_id").is_some(),
                "指向已删除模型时应显示失效警示条"
            );
            assert!(
                window.try_find("settings-model-goto-model_id").is_some(),
                "应展示「前往模型管理…」跳转按钮"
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
}
