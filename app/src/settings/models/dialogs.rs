//! 模型管理页聚焦弹窗流程：添加提供商、拉取远端模型、手动添加模型、编辑模型、重命名提供商与删除确认。

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use futures::channel::oneshot;
use gpui_kit::base::{Disableable as _, StyledExt as _};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{Cancel, Confirm, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Selectable as _, Sizable as _, WindowExt as _,
};
use gpui_kit::{
    div, Action, AnyElement, App, AppContext as _, Context, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, WeakEntity,
    Window,
};
use hare_core::core::model::{
    builtin_presets, find_preset, ChatModelConfig, DiscoveredModel, DiscoveredModelKind,
    EmbeddingModelConfig, ModelEntryConfig, ProviderPreset, ProviderProtocol,
};
use hare_core::runtime;
use hare_core::state::app_state::AppState;
use hare_plugin_api::services::model::{ChatCapability, EmbeddingCapability, ModelSimilarity};
use url::Url;

use super::super::shell::SettingsShell;
use super::{affected_defaults_by_provider, tr, AffectedDefaultSlots, ModelKindFilter};

/// 「添加提供商」弹窗中所选来源：内置厂商预设或自定义协议服务。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddProviderSource {
    /// 选中了内置 9 家厂商预设之一，协议类型随预设锁定不可更改。
    Preset(&'static ProviderPreset),
    /// 选中了自定义 OpenAI 兼容端点，允许自由切换协议。
    CustomOpenAi,
    /// 选中了自定义 Ollama 端点，允许自由切换协议。
    CustomOllama,
}

impl AddProviderSource {
    /// 返回预设 ID（仅内置预设返回 `Some(id)`，自定义选项返回 `None`）。
    fn preset_id(self) -> Option<&'static str> {
        match self {
            Self::Preset(preset) => Some(preset.id),
            Self::CustomOpenAi | Self::CustomOllama => None,
        }
    }

    /// 该来源是否要求锁定通信协议下拉/分段切换（内置预设锁定，自定义可切换）。
    fn locks_protocol(self) -> bool {
        matches!(self, Self::Preset(_))
    }

    /// 该来源在新增提交完成后是否聚焦主详情区的 `API Key` 输入框；否则聚焦 `Base URL`。
    fn focuses_api_key_on_commit(self, committed_protocol: ProviderProtocol) -> bool {
        match self {
            Self::Preset(preset) => preset.requires_api_key,
            Self::CustomOpenAi | Self::CustomOllama => {
                committed_protocol == ProviderProtocol::OpenAiCompatible
            }
        }
    }
}

/// 远端模型拉取弹窗的加载阶段状态。
#[derive(Debug, Clone, PartialEq, Eq)]
enum FetchModelsPhase {
    /// 正在请求服务端模型清单。
    Loading,
    /// 请求失败，携带可展示的错误说明。
    Failed(String),
    /// 拉取完成，`FetchModelsDialogModel::discovered` 已就绪。
    Loaded,
}

/// 弹窗初始化时已纳管模型的元数据快照，用于判断 Ollama 拉取是否带来可同步的元数据更新。
///
/// 仅限本文件（`dialogs.rs`）内 `FetchModelsDialogModel` 使用，不导出到模块外部。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExistingModelMeta {
    /// 已存储的模型条目是否为 Embedding（仅 Embedding 条目支持同步 `dimensions`）。
    is_embedding: bool,
    /// 已存储的最大上下文长度（`0` 表示尚未获取）。
    context_length: u32,
    /// 已存储的向量维度（仅 `is_embedding == true` 时有效；`None` 表示未声明）。
    dimensions: Option<u32>,
}

impl ExistingModelMeta {
    /// 从持久化 `ModelEntryConfig` 提取用于元数据差异比对的最小只读快照。
    fn from_entry(entry: &ModelEntryConfig) -> Self {
        match entry {
            ModelEntryConfig::Chat { config, .. } => Self {
                is_embedding: false,
                context_length: config.context_length,
                dimensions: None,
            },
            ModelEntryConfig::Embedding { config, .. } => Self {
                is_embedding: true,
                context_length: config.context_length,
                dimensions: config.dimensions,
            },
        }
    }
}

/// 「获取模型」弹窗的可单测纯状态模型：负责搜索/角色筛选、已有模型保护、勾选收集与 Ollama 元数据同步判断。
#[derive(Debug, Clone)]
struct FetchModelsDialogModel {
    /// 当前异步加载阶段。
    phase: FetchModelsPhase,
    /// 提供商接入协议（仅 `ProviderProtocol::Ollama` 支持将 `/api/show` 元数据同步回已有模型）。
    protocol: ProviderProtocol,
    /// 提供商配置中已纳管的模型原始 ID 及其元数据快照（弹窗中只读保护，不可反选删除）。
    existing_models: HashMap<String, ExistingModelMeta>,
    /// 远端探测返回的模型列表（按名称排序去重）。
    discovered: Vec<DiscoveredModel>,
    /// 用户本次新勾选待添加的模型名称集合（严格与 `existing_models` 互斥）。
    selected_names: HashSet<String>,
    /// 弹窗内搜索关键词。
    query: String,
    /// 弹窗内模型角色筛选页签。
    kind_filter: ModelKindFilter,
}

impl FetchModelsDialogModel {
    /// 构造处于加载中初始态的弹窗状态模型。
    ///
    /// 参数：`protocol` - 目标提供商协议；`existing` - 当前提供商已保存的模型条目切片。
    fn new(protocol: ProviderProtocol, existing: &[ModelEntryConfig]) -> Self {
        let existing_models = existing
            .iter()
            .map(|entry| {
                (
                    entry.name().to_string(),
                    ExistingModelMeta::from_entry(entry),
                )
            })
            .collect();
        Self {
            phase: FetchModelsPhase::Loading,
            protocol,
            existing_models,
            discovered: Vec::new(),
            selected_names: HashSet::new(),
            query: String::new(),
            kind_filter: ModelKindFilter::All,
        }
    }

    /// 将状态切换为加载中并清空旧结果与临时勾选项，准备发起新一轮探测。
    fn set_loading(&mut self) {
        self.phase = FetchModelsPhase::Loading;
        self.discovered.clear();
        self.selected_names.clear();
    }

    /// 记录拉取失败状态及错误信息。
    fn set_failed(&mut self, error: String) {
        self.phase = FetchModelsPhase::Failed(error);
    }

    /// 写入拉取成功的远端模型列表，并清除不再出现在列表中的陈旧勾选项。
    fn set_loaded(&mut self, items: Vec<DiscoveredModel>) {
        self.phase = FetchModelsPhase::Loaded;
        self.discovered = items;
        let present: HashSet<&str> = self.discovered.iter().map(|m| m.name.as_str()).collect();
        self.selected_names.retain(|name| {
            present.contains(name.as_str()) && !self.existing_models.contains_key(name)
        });
    }

    /// 更新搜索关键词。
    fn set_query(&mut self, query: impl Into<String>) {
        self.query = query.into();
    }

    /// 更新角色筛选条件。
    fn set_kind_filter(&mut self, filter: ModelKindFilter) {
        self.kind_filter = filter;
    }

    /// 判断指定模型是否已存在于当前提供商配置中（受保护只读状态）。
    fn is_existing(&self, name: &str) -> bool {
        self.existing_models.contains_key(name)
    }

    /// 判断指定模型是否处于本次待新增勾选集合中。
    fn is_selected(&self, name: &str) -> bool {
        self.selected_names.contains(name)
    }

    /// 切换指定远端模型的待新增勾选状态；已存在模型受保护并忽略任何修改。
    fn toggle_model(&mut self, name: &str, checked: bool) {
        if self.existing_models.contains_key(name) {
            return;
        }
        if checked {
            self.selected_names.insert(name.to_string());
        } else {
            self.selected_names.remove(name);
        }
    }

    /// 按当前搜索词与角色筛选返回可见的远端模型引用列表。
    fn filtered_items(&self) -> Vec<&DiscoveredModel> {
        let needle = self.query.trim().to_lowercase();
        self.discovered
            .iter()
            .filter(|item| {
                let kind_ok = match self.kind_filter {
                    ModelKindFilter::All => true,
                    ModelKindFilter::Chat => item.suggested_kind == DiscoveredModelKind::Chat,
                    ModelKindFilter::Embedding => {
                        item.suggested_kind == DiscoveredModelKind::Embedding
                    }
                };
                kind_ok && (needle.is_empty() || item.name.to_lowercase().contains(&needle))
            })
            .collect()
    }

    /// 全选当前筛选结果中尚未添加的新模型（不影响已有模型与未命中筛选的勾选项）。
    fn select_all_filtered(&mut self) {
        let to_add: Vec<String> = self
            .filtered_items()
            .into_iter()
            .filter(|item| !self.existing_models.contains_key(&item.name))
            .map(|item| item.name.clone())
            .collect();
        self.selected_names.extend(to_add);
    }

    /// 取消全选当前筛选结果中的待新增模型（保留未命中筛选的已勾选项与全部已有模型）。
    fn clear_selection_filtered(&mut self) {
        let to_remove: HashSet<String> = self
            .filtered_items()
            .into_iter()
            .filter(|item| !self.existing_models.contains_key(&item.name))
            .map(|item| item.name.clone())
            .collect();
        self.selected_names
            .retain(|name| !to_remove.contains(name.as_str()));
    }

    /// 返回当前筛选结果中可新勾选的条目总数与其中已勾选数，供工具栏按钮禁用判断使用。
    fn filtered_new_counts(&self) -> (usize, usize) {
        let mut total_new = 0usize;
        let mut selected_new = 0usize;
        for item in self.filtered_items() {
            if !self.existing_models.contains_key(&item.name) {
                total_new += 1;
                if self.selected_names.contains(&item.name) {
                    selected_new += 1;
                }
            }
        }
        (total_new, selected_new)
    }

    /// 返回用户本次新勾选待添加的模型总数（不含受保护的已有模型）。
    fn selected_count(&self) -> usize {
        self.selected_names.len()
    }

    /// 判断是否存在可写回已有 Ollama 模型的 `/api/show` 元数据更新。
    ///
    /// 仅在 `ProviderProtocol::Ollama` 且拉取完成时为真：当任一已存在模型探测到非零 `context_length`
    /// 与现存值不同，或已有 `Embedding` 模型探测到非零 `dimensions` 与现存值不同时返回 `true`。
    fn has_metadata_updates(&self) -> bool {
        if self.phase != FetchModelsPhase::Loaded || self.protocol != ProviderProtocol::Ollama {
            return false;
        }
        self.discovered.iter().any(|item| {
            let Some(existing) = self.existing_models.get(&item.name) else {
                return false;
            };
            let ctx_changed = item
                .context_length
                .filter(|&v| v > 0)
                .is_some_and(|ctx| ctx != existing.context_length);
            let dim_changed = existing.is_embedding
                && item
                    .dimensions
                    .filter(|&v| v > 0)
                    .is_some_and(|dim| existing.dimensions != Some(dim));
            ctx_changed || dim_changed
        })
    }

    /// 是否处于「未新增勾选模型、仅同步已有 Ollama 模型元数据」的确认模式。
    fn is_sync_metadata_only(&self) -> bool {
        self.phase == FetchModelsPhase::Loaded
            && self.selected_names.is_empty()
            && self.has_metadata_updates()
    }

    /// 当前是否允许提交：当拉取完成且至少选中 1 个新模型，或存在可同步的 Ollama 元数据更新时返回 `true`。
    fn can_confirm(&self) -> bool {
        self.phase == FetchModelsPhase::Loaded
            && (!self.selected_names.is_empty() || self.has_metadata_updates())
    }

    /// 生成提交到 `models_upsert_models` 的新增模型条目与已有模型的 Ollama 元数据更新摘要。
    fn build_commit_payload(&self) -> (Vec<ModelEntryConfig>, Vec<DiscoveredModel>) {
        let mut added = Vec::new();
        let mut meta_updates = Vec::new();
        for item in &self.discovered {
            if self.existing_models.contains_key(&item.name) {
                meta_updates.push(item.clone());
                continue;
            }
            if !self.selected_names.contains(&item.name) {
                continue;
            }
            let entry = match item.suggested_kind {
                DiscoveredModelKind::Chat => ModelEntryConfig::Chat {
                    name: item.name.clone(),
                    display_name: String::new(),
                    enabled: true,
                    config: ChatModelConfig {
                        context_length: item.context_length.unwrap_or(0),
                        capabilities: item.chat_capabilities.clone(),
                        ..ChatModelConfig::default()
                    },
                },
                DiscoveredModelKind::Embedding => ModelEntryConfig::Embedding {
                    name: item.name.clone(),
                    display_name: String::new(),
                    enabled: true,
                    config: EmbeddingModelConfig {
                        dimensions: item.dimensions,
                        context_length: item.context_length.unwrap_or(0),
                        ..EmbeddingModelConfig::default()
                    },
                },
            };
            added.push(entry);
        }
        (added, meta_updates)
    }
}

/// 弹窗内部复用的泛型静态单选下拉条目。
#[derive(Debug, Clone, PartialEq, Eq)]
struct StaticSelectOption<T: Clone + PartialEq + 'static> {
    /// 选项绑定的强类型值。
    value: T,
    /// 本地化显示标签。
    label: SharedString,
}

impl<T: Clone + PartialEq + 'static> SelectItem for StaticSelectOption<T> {
    type Value = T;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// 模型编辑角色草稿标识（用于在 Chat 与 Embedding 参数之间无损切换）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogModelKind {
    /// 对话生成模型分支。
    Chat,
    /// 向量嵌入模型分支。
    Embedding,
}

/// 「添加提供商」弹窗内容视图实体，持有源选择状态、输入框实体与行内校验错误。
struct AddProviderDialogView {
    /// 应用内核状态（读取翻译文本）。
    state: Arc<AppState>,
    /// 当前选中的厂商预设或自定义类型。
    source: AddProviderSource,
    /// 当前通信协议（内置预设下随预设锁定，自定义模式下可切换）。
    protocol: ProviderProtocol,
    /// 显示名称输入框实体。
    name_input: Entity<InputState>,
    /// 服务根地址输入框实体。
    base_url_input: Entity<InputState>,
    /// 提交校验失败时的行内错误文案。
    error_message: Option<String>,
    /// 首次绘制后聚焦名称输入框的持久焦点句柄。
    _subscriptions: Vec<Subscription>,
}

impl AddProviderDialogView {
    /// 构建「添加提供商」弹窗交互状态并初始化预设/自定义字段。
    fn new(
        state: Arc<AppState>,
        initial_preset: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_source = initial_preset
            .and_then(find_preset)
            .map(AddProviderSource::Preset)
            .unwrap_or(AddProviderSource::CustomOpenAi);
        let (initial_name, initial_protocol, initial_url) = match initial_source {
            AddProviderSource::Preset(preset) => (
                tr(&state, preset.name_key),
                preset.protocol,
                preset.default_base_url.to_string(),
            ),
            AddProviderSource::CustomOpenAi => (
                String::new(),
                ProviderProtocol::OpenAiCompatible,
                String::new(),
            ),
            AddProviderSource::CustomOllama => {
                (String::new(), ProviderProtocol::Ollama, String::new())
            }
        };

        let name_placeholder = tr(
            &state,
            "settings.models.dialogs.addProvider.namePlaceholder",
        );
        let url_placeholder = add_provider_url_placeholder(&state, initial_protocol);
        let name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(name_placeholder)
                .default_value(initial_name)
        });
        let base_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(url_placeholder)
                .default_value(initial_url)
        });

        let name_sub = cx.subscribe_in(&name_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change) && this.error_message.take().is_some() {
                cx.notify();
            }
        });
        let url_sub = cx.subscribe_in(&base_url_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change) && this.error_message.take().is_some() {
                cx.notify();
            }
        });

        Self {
            state,
            source: initial_source,
            protocol: initial_protocol,
            name_input,
            base_url_input,
            error_message: None,
            _subscriptions: vec![name_sub, url_sub],
        }
    }

    /// 切换选中厂商预设或自定义入口，联动更新协议、预填名称与默认地址。
    fn select_source(
        &mut self,
        next_source: AddProviderSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_preset = matches!(self.source, AddProviderSource::Preset(_));
        self.source = next_source;
        self.error_message = None;

        match next_source {
            AddProviderSource::Preset(preset) => {
                self.protocol = preset.protocol;
                let preset_name = tr(&self.state, preset.name_key);
                let preset_url = preset.default_base_url.to_string();
                self.name_input
                    .update(cx, |input, cx| input.set_value(preset_name, window, cx));
                self.base_url_input
                    .update(cx, |input, cx| input.set_value(preset_url, window, cx));
            }
            AddProviderSource::CustomOpenAi | AddProviderSource::CustomOllama => {
                self.protocol = match next_source {
                    AddProviderSource::CustomOpenAi => ProviderProtocol::OpenAiCompatible,
                    AddProviderSource::CustomOllama => ProviderProtocol::Ollama,
                    AddProviderSource::Preset(_) => unreachable!(),
                };
                if was_preset {
                    self.name_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    self.base_url_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                }
            }
        }
        let placeholder = add_provider_url_placeholder(&self.state, self.protocol);
        self.base_url_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx)
        });
        cx.notify();
        window.refresh();
    }

    /// 仅在自定义协议模式下切换 OpenAI 兼容 / Ollama 协议并联动更新源按钮高亮与地址占位提示。
    fn set_custom_protocol(
        &mut self,
        protocol: ProviderProtocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.source.locks_protocol() || self.protocol == protocol {
            return;
        }
        self.protocol = protocol;
        self.source = match protocol {
            ProviderProtocol::OpenAiCompatible => AddProviderSource::CustomOpenAi,
            ProviderProtocol::Ollama => AddProviderSource::CustomOllama,
        };
        let placeholder = add_provider_url_placeholder(&self.state, protocol);
        self.base_url_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx)
        });
        cx.notify();
    }

    /// 校验当前输入并返回可直接用于创建的提交负载；校验失败时写入行内错误并返回 `None`。
    fn try_validate_submission(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<(Option<&'static str>, String, ProviderProtocol, String, bool)> {
        let name = self.name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.error_message = Some(tr(
                &self.state,
                "settings.models.dialogs.addProvider.nameRequired",
            ));
            cx.notify();
            return None;
        }
        let base_url = self.base_url_input.read(cx).value().trim().to_string();
        if !is_valid_http_url(&base_url) {
            self.error_message = Some(tr(
                &self.state,
                "settings.models.dialogs.addProvider.urlInvalid",
            ));
            cx.notify();
            return None;
        }
        self.error_message = None;
        let focus_api_key = self.source.focuses_api_key_on_commit(self.protocol);
        Some((
            self.source.preset_id(),
            name,
            self.protocol,
            base_url,
            focus_api_key,
        ))
    }
}

impl Render for AddProviderDialogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let presets_label = tr(
            &self.state,
            "settings.models.dialogs.addProvider.presetsLabel",
        );
        let custom_openai_label = tr(
            &self.state,
            "settings.models.dialogs.addProvider.customOpenAi",
        );
        let custom_ollama_label = tr(
            &self.state,
            "settings.models.dialogs.addProvider.customOllama",
        );
        let name_label = tr(&self.state, "settings.models.dialogs.addProvider.nameLabel");
        let protocol_label = tr(
            &self.state,
            "settings.models.dialogs.addProvider.protocolLabel",
        );
        let url_label = match self.protocol {
            ProviderProtocol::OpenAiCompatible => tr(
                &self.state,
                "settings.models.dialogs.addProvider.baseUrlLabel",
            ),
            ProviderProtocol::Ollama => {
                tr(&self.state, "settings.models.connection.ollamaUrlLabel")
            }
        };

        let mut grid = h_flex().w_full().flex_wrap().gap_1p5();
        for preset in builtin_presets() {
            let selected = self.source == AddProviderSource::Preset(preset);
            grid = grid.child(
                Button::new(format!("models-add-provider-preset-{}", preset.id))
                    .label(tr(&self.state, preset.name_key))
                    .outline()
                    .small()
                    .selected(selected)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_source(AddProviderSource::Preset(preset), window, cx);
                    })),
            );
        }
        grid = grid
            .child(
                Button::new("models-add-provider-preset-custom-openai")
                    .label(custom_openai_label)
                    .outline()
                    .small()
                    .selected(self.source == AddProviderSource::CustomOpenAi)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.select_source(AddProviderSource::CustomOpenAi, window, cx);
                    })),
            )
            .child(
                Button::new("models-add-provider-preset-custom-ollama")
                    .label(custom_ollama_label)
                    .outline()
                    .small()
                    .selected(self.source == AddProviderSource::CustomOllama)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.select_source(AddProviderSource::CustomOllama, window, cx);
                    })),
            );

        let locks_protocol = self.source.locks_protocol();
        let protocol_ix = match self.protocol {
            ProviderProtocol::OpenAiCompatible => 0,
            ProviderProtocol::Ollama => 1,
        };
        let protocol_tabs = TabBar::new("models-add-provider-protocol")
            .segmented()
            .small()
            .selected_index(protocol_ix)
            .child(
                Tab::new()
                    .label(tr(
                        &self.state,
                        "settings.models.protocols.openaiCompatible",
                    ))
                    .disabled(locks_protocol),
            )
            .child(
                Tab::new()
                    .label(tr(&self.state, "settings.models.protocols.ollama"))
                    .disabled(locks_protocol),
            )
            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                let next = match *ix {
                    1 => ProviderProtocol::Ollama,
                    _ => ProviderProtocol::OpenAiCompatible,
                };
                this.set_custom_protocol(next, window, cx);
            }));

        v_flex()
            .w_full()
            .gap_3()
            .child(dialog_field_block(
                presets_label.into(),
                grid.into_any_element(),
                None,
                cx,
            ))
            .child(dialog_field_block(
                name_label.into(),
                Input::new(&self.name_input)
                    .id("models-add-provider-name")
                    .small()
                    .into_any_element(),
                None,
                cx,
            ))
            .child(dialog_field_block(
                protocol_label.into(),
                protocol_tabs.into_any_element(),
                None,
                cx,
            ))
            .child(dialog_field_block(
                url_label.into(),
                Input::new(&self.base_url_input)
                    .id("models-add-provider-base-url")
                    .small()
                    .into_any_element(),
                None,
                cx,
            ))
            .children(dialog_error_banner(
                "models-add-provider-error",
                self.error_message.as_deref(),
                cx,
            ))
    }
}

/// 「获取模型」弹窗视图实体，承载远端拉取生命周期、搜索过滤与多选交互。
struct FetchModelsDialogView {
    /// 应用内核状态（读取翻译与 `ModelManager`）。
    state: Arc<AppState>,
    /// 宿主视图弱引用（供「重试」重新读取实时连接凭据）。
    shell: WeakEntity<SettingsShell>,
    /// 目标提供商实例 ID。
    provider_id: String,
    /// 最近一次发起探测使用的凭据快照 `(protocol, base_url, api_key)`。
    last_credentials: (ProviderProtocol, String, String),
    /// 单调递增探测请求序号，丢弃过时异步响应。
    fetch_revision: u64,
    /// 纯弹窗状态模型（过滤、已有保护、勾选统计）。
    model: FetchModelsDialogModel,
    /// 弹窗内模型名称搜索输入框实体。
    search_input: Entity<InputState>,
    /// 输入框事件订阅句柄。
    _subscriptions: Vec<Subscription>,
}

impl FetchModelsDialogView {
    /// 创建「获取模型」弹窗视图实体。
    fn new(
        state: Arc<AppState>,
        shell: WeakEntity<SettingsShell>,
        provider_id: String,
        initial_credentials: (ProviderProtocol, String, String),
        existing_models: &[ModelEntryConfig],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let protocol = initial_credentials.0;
        let search_placeholder = tr(
            &state,
            "settings.models.dialogs.fetchModels.searchPlaceholder",
        );
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder(search_placeholder));
        let search_sub = cx.subscribe_in(&search_input, window, |this, input, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.model.set_query(input.read(cx).value().to_string());
                cx.notify();
            }
        });
        Self {
            state,
            shell,
            provider_id,
            last_credentials: initial_credentials,
            fetch_revision: 0,
            model: FetchModelsDialogModel::new(protocol, existing_models),
            search_input,
            _subscriptions: vec![search_sub],
        }
    }

    /// 发起远端模型列表异步探测（直接使用宿主刚冲刷好的实时凭据，避免重入 `SettingsShell`）。
    fn start_fetch_with_credentials(
        &mut self,
        credentials: (ProviderProtocol, String, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.last_credentials = credentials.clone();
        let (protocol, base_url, api_key) = credentials;
        self.fetch_revision = self.fetch_revision.wrapping_add(1);
        let request_id = self.fetch_revision;
        self.model.set_loading();
        cx.notify();
        window.refresh();

        let model_manager = self.state.get_model_manager();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = model_manager
                .fetch_remote_models(protocol, &base_url, &api_key)
                .await;
            let _ = sender.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.fetch_revision != request_id {
                    return;
                }
                match result {
                    Ok(Ok(items)) => this.model.set_loaded(items),
                    Ok(Err(error)) => this.model.set_failed(error),
                    Err(_) => {
                        let msg = tr(&this.state, "error.internalError");
                        this.model.set_failed(msg);
                    }
                }
                cx.notify();
                window.refresh();
            });
        })
        .detach();
    }

    /// 失败重试时重新向宿主读取并冲刷实时凭据后发起探测。
    fn retry_fetch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let provider_id = self.provider_id.clone();
        let fresh = self
            .shell
            .upgrade()
            .and_then(|shell_entity| {
                shell_entity.update(cx, |shell, cx| {
                    shell.models_live_provider_credentials(&provider_id, window, cx)
                })
            })
            .unwrap_or_else(|| self.last_credentials.clone());
        self.start_fetch_with_credentials(fresh, window, cx);
    }
}

impl Render for FetchModelsDialogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.model.phase {
            FetchModelsPhase::Loading => v_flex()
                .w_full()
                .h_48()
                .items_center()
                .justify_center()
                .gap_3()
                .child(Spinner::new().color(cx.theme().muted_foreground))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(tr(
                            &self.state,
                            "settings.models.dialogs.fetchModels.loading",
                        )),
                )
                .into_any_element(),
            FetchModelsPhase::Failed(error) => {
                let failed_msg = self.state.get_i18n_manager().t_args(
                    &self.state.get_i18n_manager().current_language(),
                    "settings.models.dialogs.fetchModels.failed",
                    &[("error", error)],
                );
                v_flex()
                    .w_full()
                    .h_48()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .px_4()
                    .child(
                        div()
                            .id("models-fetch-error")
                            .test_support()
                            .aria_label(failed_msg.clone())
                            .text_sm()
                            .text_center()
                            .text_color(cx.theme().danger)
                            .child(failed_msg),
                    )
                    .child(
                        Button::new("models-fetch-retry")
                            .label(tr(&self.state, "settings.models.dialogs.fetchModels.retry"))
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.retry_fetch(window, cx);
                            })),
                    )
                    .into_any_element()
            }
            FetchModelsPhase::Loaded => {
                if self.model.discovered.is_empty() {
                    return v_flex()
                        .w_full()
                        .h_48()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(tr(
                                    &self.state,
                                    "settings.models.dialogs.fetchModels.empty",
                                )),
                        )
                        .into_any_element();
                }

                let kind_ix = match self.model.kind_filter {
                    ModelKindFilter::All => 0,
                    ModelKindFilter::Chat => 1,
                    ModelKindFilter::Embedding => 2,
                };
                let kind_tabs = TabBar::new("models-fetch-kind-filter")
                    .segmented()
                    .small()
                    .selected_index(kind_ix)
                    .child(Tab::new().label(tr(&self.state, "settings.models.list.filterAll")))
                    .child(Tab::new().label(tr(&self.state, "settings.models.list.filterChat")))
                    .child(
                        Tab::new().label(tr(&self.state, "settings.models.list.filterEmbedding")),
                    )
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        let next = match *ix {
                            1 => ModelKindFilter::Chat,
                            2 => ModelKindFilter::Embedding,
                            _ => ModelKindFilter::All,
                        };
                        this.model.set_kind_filter(next);
                        cx.notify();
                    }));

                let (total_new, selected_new) = self.model.filtered_new_counts();
                let toolbar = h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(kind_tabs)
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("models-fetch-select-all")
                                    .label(tr(
                                        &self.state,
                                        "settings.models.dialogs.fetchModels.selectAll",
                                    ))
                                    .ghost()
                                    .small()
                                    .disabled(total_new == 0 || selected_new == total_new)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.model.select_all_filtered();
                                        cx.notify();
                                        window.refresh();
                                    })),
                            )
                            .child(
                                Button::new("models-fetch-clear-selection")
                                    .label(tr(
                                        &self.state,
                                        "settings.models.dialogs.fetchModels.clearSelection",
                                    ))
                                    .ghost()
                                    .small()
                                    .disabled(selected_new == 0)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.model.clear_selection_filtered();
                                        cx.notify();
                                        window.refresh();
                                    })),
                            ),
                    );

                let filtered = self.model.filtered_items();
                let chat_kind_label = tr(&self.state, "settings.models.kinds.chat");
                let emb_kind_label = tr(&self.state, "settings.models.kinds.embedding");
                let added_label = tr(&self.state, "settings.models.dialogs.fetchModels.addedTag");
                let list_box = v_flex()
                    .id("models-fetch-list")
                    .w_full()
                    .h_80()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_1p5()
                    .gap_1()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary.opacity(0.35));

                let list_box = if filtered.is_empty() {
                    list_box.items_center().justify_center().child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(tr(
                                &self.state,
                                "settings.models.dialogs.fetchModels.noMatches",
                            )),
                    )
                } else {
                    let i18n = self.state.get_i18n_manager();
                    let lang = i18n.current_language();
                    filtered.into_iter().fold(list_box, |container, item| {
                        let name = item.name.clone();
                        let toggle_name = name.clone();
                        let already_added = self.model.is_existing(&name);
                        let checked = already_added || self.model.is_selected(&name);
                        let kind_label = match item.suggested_kind {
                            DiscoveredModelKind::Chat => chat_kind_label.clone(),
                            DiscoveredModelKind::Embedding => emb_kind_label.clone(),
                        };
                        let dims_label = item.dimensions.filter(|&d| d > 0).map(|d| {
                            i18n.t_args(
                                &lang,
                                "settings.models.list.dimensionsShort",
                                &[("dimensions", &d.to_string())],
                            )
                        });
                        let mut tags = h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1()
                            .child(Tag::secondary().small().child(kind_label));
                        if let Some(dims) = dims_label {
                            tags = tags.child(Tag::secondary().small().outline().child(dims));
                        }
                        if already_added {
                            tags = tags.child(
                                div()
                                    .id(format!("models-fetch-added-{name}"))
                                    .aria_label(added_label.clone())
                                    .test_support()
                                    .child(Tag::secondary().small().child(added_label.clone())),
                            );
                        }
                        container.child(
                            h_flex()
                                .id(format!("models-fetch-item-{name}"))
                                .w_full()
                                .min_w_0()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .px_2()
                                .py_1p5()
                                .rounded(cx.theme().radius)
                                .child(
                                    div().flex_1().min_w_0().child(
                                        Checkbox::new(format!("models-fetch-check-{name}"))
                                            .small()
                                            .checked(checked)
                                            .disabled(already_added)
                                            .label(name)
                                            .on_change(cx.listener(
                                                move |this, next: &bool, window, cx| {
                                                    this.model.toggle_model(&toggle_name, *next);
                                                    cx.notify();
                                                    window.refresh();
                                                },
                                            )),
                                    ),
                                )
                                .child(tags),
                        )
                    })
                };

                v_flex()
                    .w_full()
                    .gap_2p5()
                    .child(
                        Input::new(&self.search_input)
                            .id("models-fetch-search")
                            .small()
                            .cleanable(true),
                    )
                    .child(toolbar)
                    .child(list_box)
                    .into_any_element()
            }
        }
    }
}

/// 「手动添加模型」弹窗视图实体，承载模型 ID、可选显示名与角色分段切换。
struct ManualAddModelDialogView {
    /// 应用内核状态（读取翻译文案）。
    state: Arc<AppState>,
    /// 宿主视图弱引用（用于验证同提供商下模型 ID 唯一性）。
    shell: WeakEntity<SettingsShell>,
    /// 目标提供商 ID。
    provider_id: String,
    /// 模型原始 ID 输入框（必填，提供商内唯一）。
    id_input: Entity<InputState>,
    /// 可选用户显示名称输入框。
    display_name_input: Entity<InputState>,
    /// 模型角色选择（Chat / Embedding）。
    kind: DialogModelKind,
    /// 行内校验错误信息。
    error_message: Option<String>,
    /// 输入订阅句柄。
    _subscriptions: Vec<Subscription>,
}

impl ManualAddModelDialogView {
    /// 构造「手动添加模型」弹窗交互视图。
    fn new(
        state: Arc<AppState>,
        shell: WeakEntity<SettingsShell>,
        provider_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let id_placeholder = tr(&state, "settings.models.dialogs.manualAdd.idPlaceholder");
        let name_placeholder = tr(
            &state,
            "settings.models.dialogs.manualAdd.displayNamePlaceholder",
        );
        let id_input = cx.new(|cx| InputState::new(window, cx).placeholder(id_placeholder));
        let display_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(name_placeholder));
        let id_sub = cx.subscribe_in(&id_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change) && this.error_message.take().is_some() {
                cx.notify();
            }
        });
        Self {
            state,
            shell,
            provider_id,
            id_input,
            display_name_input,
            kind: DialogModelKind::Chat,
            error_message: None,
            _subscriptions: vec![id_sub],
        }
    }

    /// 校验手动添加表单并构造待写入的 `ModelEntryConfig`；失败时记录行内错误并返回 `None`。
    fn try_validate_submission(&mut self, cx: &mut Context<Self>) -> Option<ModelEntryConfig> {
        let id = self.id_input.read(cx).value().trim().to_string();
        if id.is_empty() {
            self.error_message = Some(tr(
                &self.state,
                "settings.models.dialogs.manualAdd.idRequired",
            ));
            cx.notify();
            return None;
        }
        let is_duplicate = self.shell.upgrade().is_some_and(|shell| {
            shell
                .read(cx)
                .models
                .config
                .providers
                .iter()
                .find(|p| p.id == self.provider_id)
                .is_some_and(|provider| provider.models.iter().any(|m| m.name() == id))
        });
        if is_duplicate {
            self.error_message = Some(tr(
                &self.state,
                "settings.models.dialogs.manualAdd.idDuplicate",
            ));
            cx.notify();
            return None;
        }
        self.error_message = None;
        let display_name = self.display_name_input.read(cx).value().trim().to_string();
        let entry = match self.kind {
            DialogModelKind::Chat => ModelEntryConfig::Chat {
                name: id,
                display_name,
                enabled: true,
                config: ChatModelConfig::default(),
            },
            DialogModelKind::Embedding => ModelEntryConfig::Embedding {
                name: id,
                display_name,
                enabled: true,
                config: EmbeddingModelConfig::default(),
            },
        };
        Some(entry)
    }
}

impl Render for ManualAddModelDialogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let kind_ix = match self.kind {
            DialogModelKind::Chat => 0,
            DialogModelKind::Embedding => 1,
        };
        let kind_tabs = TabBar::new("models-manual-model-kind")
            .segmented()
            .small()
            .selected_index(kind_ix)
            .child(Tab::new().label(tr(&self.state, "settings.models.kinds.chat")))
            .child(Tab::new().label(tr(&self.state, "settings.models.kinds.embedding")))
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.kind = if *ix == 1 {
                    DialogModelKind::Embedding
                } else {
                    DialogModelKind::Chat
                };
                cx.notify();
            }));

        v_flex()
            .w_full()
            .gap_3()
            .child(dialog_field_block(
                tr(&self.state, "settings.models.dialogs.manualAdd.idLabel").into(),
                Input::new(&self.id_input)
                    .id("models-manual-model-id")
                    .small()
                    .into_any_element(),
                None,
                cx,
            ))
            .child(dialog_field_block(
                tr(
                    &self.state,
                    "settings.models.dialogs.manualAdd.displayNameLabel",
                )
                .into(),
                Input::new(&self.display_name_input)
                    .id("models-manual-display-name")
                    .small()
                    .into_any_element(),
                None,
                cx,
            ))
            .child(dialog_field_block(
                tr(&self.state, "settings.models.dialogs.manualAdd.kindLabel").into(),
                kind_tabs.into_any_element(),
                None,
                cx,
            ))
            .children(dialog_error_banner(
                "models-manual-error",
                self.error_message.as_deref(),
                cx,
            ))
    }
}

/// 「编辑模型」弹窗视图实体，按 `(kind, protocol)` 严格隔离展示字段并管理校验与恢复默认参数。
struct EditModelDialogView {
    /// 应用内核状态（读取本地化文案）。
    state: Arc<AppState>,
    /// 所属提供商 ID。
    provider_id: String,
    /// 提供商协议（决定 Ollama 专属 `context_length` 是否可见）。
    protocol: ProviderProtocol,
    /// 模型原始 ID（只读展示，禁止在编辑框修改）。
    model_name: String,
    /// 编辑前原始启用状态（保存时保留）。
    enabled: bool,
    /// 当前编辑中的模型角色。
    kind: DialogModelKind,
    /// 显示别名输入框。
    display_name_input: Entity<InputState>,
    /// Chat 能力：是否支持深度思考 (`reasoning`)。
    cap_reasoning: bool,
    /// Chat 能力：是否支持工具调用 (`tools`)。
    cap_tools: bool,
    /// Embedding 能力：是否支持输出维度裁剪 (`outputDimensions`)。
    cap_output_dimensions: bool,
    /// Chat 采样温度输入框。
    temperature_input: Entity<InputState>,
    /// Chat 最大输出 token 输入框。
    max_tokens_input: Entity<InputState>,
    /// Chat 核采样输入框。
    top_p_input: Entity<InputState>,
    /// Chat 深度思考档位下拉状态。
    reasoning_effort_select: Entity<SelectState<SearchableVec<StaticSelectOption<String>>>>,
    /// 当前选中的深度思考档位字符串。
    reasoning_effort: String,
    /// Chat 分支的未知前向兼容能力标签保留集合。
    preserved_chat_unknown: bool,
    /// Embedding 相似度下拉状态。
    similarity_select: Entity<SelectState<SearchableVec<StaticSelectOption<ModelSimilarity>>>>,
    /// 当前选中的向量相似度计算方式。
    similarity: ModelSimilarity,
    /// Embedding 原生向量维度输入框。
    dimensions_input: Entity<InputState>,
    /// Embedding 分支的未知前向兼容能力标签保留集合。
    preserved_embedding_unknown: bool,
    /// Ollama 探测到的最大上下文长度元数据（恢复默认参数时保留，不清除服务端元数据）。
    context_length: u32,
    /// 校验错误消息。
    error_message: Option<String>,
    /// 输入与选择事件订阅句柄。
    _subscriptions: Vec<Subscription>,
}

impl EditModelDialogView {
    /// 由已有 `ModelEntryConfig` 与提供商协议构建「编辑模型」交互状态。
    fn new(
        state: Arc<AppState>,
        provider_id: String,
        protocol: ProviderProtocol,
        entry: &ModelEntryConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (kind, chat_cfg, emb_cfg) = match entry {
            ModelEntryConfig::Chat { config, .. } => (
                DialogModelKind::Chat,
                config.clone(),
                EmbeddingModelConfig {
                    context_length: config.context_length,
                    ..EmbeddingModelConfig::default()
                },
            ),
            ModelEntryConfig::Embedding { config, .. } => (
                DialogModelKind::Embedding,
                ChatModelConfig {
                    context_length: config.context_length,
                    ..ChatModelConfig::default()
                },
                config.clone(),
            ),
        };
        let context_length = match entry {
            ModelEntryConfig::Chat { config, .. } => config.context_length,
            ModelEntryConfig::Embedding { config, .. } => config.context_length,
        };

        let display_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(
                    &state,
                    "settings.models.dialogs.editModel.displayNamePlaceholder",
                ))
                .default_value(entry.display_name().to_string())
        });
        let temperature_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(
                    &state,
                    "settings.models.dialogs.editModel.temperaturePlaceholder",
                ))
                .default_value(
                    chat_cfg
                        .temperature
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                )
        });
        let max_tokens_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(
                    &state,
                    "settings.models.dialogs.editModel.maxTokensPlaceholder",
                ))
                .default_value(
                    chat_cfg
                        .max_tokens
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                )
        });
        let top_p_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(
                    &state,
                    "settings.models.dialogs.editModel.topPPlaceholder",
                ))
                .default_value(chat_cfg.top_p.map(|v| v.to_string()).unwrap_or_default())
        });
        let dimensions_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(
                    &state,
                    "settings.models.dialogs.editModel.dimensionsPlaceholder",
                ))
                .default_value(
                    emb_cfg
                        .dimensions
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                )
        });

        let effort_options = vec![
            StaticSelectOption {
                value: "none".to_string(),
                label: tr(&state, "settings.models.efforts.none").into(),
            },
            StaticSelectOption {
                value: "low".to_string(),
                label: tr(&state, "settings.models.efforts.low").into(),
            },
            StaticSelectOption {
                value: "medium".to_string(),
                label: tr(&state, "settings.models.efforts.medium").into(),
            },
            StaticSelectOption {
                value: "high".to_string(),
                label: tr(&state, "settings.models.efforts.high").into(),
            },
        ];
        let cap_reasoning = chat_cfg.capabilities.contains(&ChatCapability::Reasoning);
        let initial_effort = if cap_reasoning
            && matches!(
                chat_cfg.reasoning_effort.as_str(),
                "none" | "low" | "medium" | "high"
            ) {
            chat_cfg.reasoning_effort.clone()
        } else {
            "none".to_string()
        };
        let reasoning_effort_select =
            cx.new(|cx| SelectState::new(SearchableVec::new(effort_options), None, window, cx));
        let effort_for_select = initial_effort.clone();
        reasoning_effort_select.update(cx, |select, cx| {
            select.set_selected_value(&effort_for_select, window, cx);
        });

        let similarity_options = vec![
            StaticSelectOption {
                value: ModelSimilarity::Cosine,
                label: tr(&state, "settings.models.similarities.cosine").into(),
            },
            StaticSelectOption {
                value: ModelSimilarity::DotProduct,
                label: tr(&state, "settings.models.similarities.dot_product").into(),
            },
            StaticSelectOption {
                value: ModelSimilarity::Euclidean,
                label: tr(&state, "settings.models.similarities.euclidean").into(),
            },
        ];
        let initial_similarity = if emb_cfg.similarity == ModelSimilarity::Unknown {
            ModelSimilarity::Cosine
        } else {
            emb_cfg.similarity
        };
        let similarity_select =
            cx.new(|cx| SelectState::new(SearchableVec::new(similarity_options), None, window, cx));
        similarity_select.update(cx, |select, cx| {
            select.set_selected_value(&initial_similarity, window, cx);
        });

        let mut subscriptions = Vec::new();
        for input in [
            &temperature_input,
            &max_tokens_input,
            &top_p_input,
            &dimensions_input,
        ] {
            let sub = cx.subscribe_in(input, window, |this, _, event, _, cx| {
                if matches!(event, InputEvent::Change) && this.error_message.take().is_some() {
                    cx.notify();
                }
            });
            subscriptions.push(sub);
        }
        subscriptions.push(cx.subscribe_in(
            &reasoning_effort_select,
            window,
            |this, _, event, _, cx| {
                let SelectEvent::Confirm(val) = event;
                if let Some(next) = val.clone() {
                    this.reasoning_effort = next;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(
            cx.subscribe_in(&similarity_select, window, |this, _, event, _, cx| {
                let SelectEvent::Confirm(val) = event;
                if let Some(next) = *val {
                    this.similarity = next;
                    cx.notify();
                }
            }),
        );

        Self {
            state,
            provider_id,
            protocol,
            model_name: entry.name().to_string(),
            enabled: entry.enabled(),
            kind,
            display_name_input,
            cap_reasoning,
            cap_tools: chat_cfg.capabilities.contains(&ChatCapability::Tools),
            cap_output_dimensions: emb_cfg
                .capabilities
                .contains(&EmbeddingCapability::OutputDimensions),
            temperature_input,
            max_tokens_input,
            top_p_input,
            reasoning_effort_select,
            reasoning_effort: initial_effort,
            preserved_chat_unknown: chat_cfg.capabilities.contains(&ChatCapability::Unknown),
            similarity_select,
            similarity: initial_similarity,
            dimensions_input,
            preserved_embedding_unknown: emb_cfg
                .capabilities
                .contains(&EmbeddingCapability::Unknown),
            context_length,
            error_message: None,
            _subscriptions: subscriptions,
        }
    }

    /// 按当前模型角色恢复默认参数并清空可选数值，保留 Ollama 采集到的 `context_length` 元数据。
    fn reset_defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error_message = None;
        match self.kind {
            DialogModelKind::Chat => {
                let defaults = ChatModelConfig::default();
                self.temperature_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.max_tokens_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.top_p_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.reasoning_effort = defaults.reasoning_effort.clone();
                let reset_effort = defaults.reasoning_effort;
                self.reasoning_effort_select.update(cx, |select, cx| {
                    select.set_selected_value(&reset_effort, window, cx);
                });
                self.cap_reasoning = defaults.capabilities.contains(&ChatCapability::Reasoning);
                self.cap_tools = defaults.capabilities.contains(&ChatCapability::Tools);
            }
            DialogModelKind::Embedding => {
                let defaults = EmbeddingModelConfig::default();
                self.dimensions_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.similarity = defaults.similarity;
                self.similarity_select.update(cx, |select, cx| {
                    select.set_selected_value(&defaults.similarity, window, cx);
                });
                self.cap_output_dimensions = defaults
                    .capabilities
                    .contains(&EmbeddingCapability::OutputDimensions);
            }
        }
        cx.notify();
    }

    /// 校验当前角色下的全部可选字段并组装最终待落盘的 `ModelEntryConfig`。
    fn try_validate_submission(&mut self, cx: &mut Context<Self>) -> Option<ModelEntryConfig> {
        let display_name = self.display_name_input.read(cx).value().trim().to_string();
        match self.kind {
            DialogModelKind::Chat => {
                let temperature = match parse_optional_f64_in_range(
                    self.temperature_input.read(cx).value().as_ref(),
                    0.0,
                    2.0,
                ) {
                    Ok(v) => v,
                    Err(()) => {
                        self.error_message = Some(tr(
                            &self.state,
                            "settings.models.dialogs.editModel.invalidTemperature",
                        ));
                        cx.notify();
                        return None;
                    }
                };
                let max_tokens = match parse_optional_positive_u32(
                    self.max_tokens_input.read(cx).value().as_ref(),
                ) {
                    Ok(v) => v,
                    Err(()) => {
                        self.error_message = Some(tr(
                            &self.state,
                            "settings.models.dialogs.editModel.invalidMaxTokens",
                        ));
                        cx.notify();
                        return None;
                    }
                };
                let top_p = match parse_optional_f64_in_range(
                    self.top_p_input.read(cx).value().as_ref(),
                    0.0,
                    1.0,
                ) {
                    Ok(v) => v,
                    Err(()) => {
                        self.error_message = Some(tr(
                            &self.state,
                            "settings.models.dialogs.editModel.invalidTopP",
                        ));
                        cx.notify();
                        return None;
                    }
                };
                let mut capabilities = Vec::new();
                if self.cap_reasoning {
                    capabilities.push(ChatCapability::Reasoning);
                }
                if self.cap_tools {
                    capabilities.push(ChatCapability::Tools);
                }
                if self.preserved_chat_unknown {
                    capabilities.push(ChatCapability::Unknown);
                }
                let reasoning_effort = if self.cap_reasoning {
                    self.reasoning_effort.clone()
                } else {
                    "none".to_string()
                };
                self.error_message = None;
                Some(ModelEntryConfig::Chat {
                    name: self.model_name.clone(),
                    display_name,
                    enabled: self.enabled,
                    config: ChatModelConfig {
                        temperature,
                        max_tokens,
                        top_p,
                        reasoning_effort,
                        context_length: self.context_length,
                        capabilities,
                    },
                })
            }
            DialogModelKind::Embedding => {
                let dimensions = match parse_optional_positive_u32(
                    self.dimensions_input.read(cx).value().as_ref(),
                ) {
                    Ok(v) => v,
                    Err(()) => {
                        self.error_message = Some(tr(
                            &self.state,
                            "settings.models.dialogs.editModel.invalidDimensions",
                        ));
                        cx.notify();
                        return None;
                    }
                };
                let mut capabilities = Vec::new();
                if self.cap_output_dimensions {
                    capabilities.push(EmbeddingCapability::OutputDimensions);
                }
                if self.preserved_embedding_unknown {
                    capabilities.push(EmbeddingCapability::Unknown);
                }
                self.error_message = None;
                Some(ModelEntryConfig::Embedding {
                    name: self.model_name.clone(),
                    display_name,
                    enabled: self.enabled,
                    config: EmbeddingModelConfig {
                        dimensions,
                        context_length: self.context_length,
                        similarity: self.similarity,
                        capabilities,
                    },
                })
            }
        }
    }

    /// 渲染仅 Ollama 提供商展示的只读最大上下文长度信息块。
    fn render_ollama_context_block(&self, cx: &App) -> Option<AnyElement> {
        if self.protocol != ProviderProtocol::Ollama {
            return None;
        }
        let value_text = if self.context_length > 0 {
            self.context_length.to_string()
        } else {
            tr(
                &self.state,
                "settings.models.dialogs.editModel.contextLengthUnset",
            )
        };
        let label = tr(
            &self.state,
            "settings.models.dialogs.editModel.contextLengthLabel",
        );
        let aria_value = format!("{label}: {value_text}");
        Some(dialog_field_block(
            label.into(),
            div()
                .id("models-edit-model-context-length")
                .test_support()
                .aria_label(aria_value)
                .w_full()
                .px_2p5()
                .py_1p5()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().secondary.opacity(0.45))
                .text_xs()
                .text_color(if self.context_length > 0 {
                    cx.theme().foreground
                } else {
                    cx.theme().muted_foreground
                })
                .child(value_text)
                .into_any_element(),
            None,
            cx,
        ))
    }
}

impl Render for EditModelDialogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let route_id = format!("{}/{}", self.provider_id, self.model_name);
        let readonly_meta = v_flex()
            .w_full()
            .gap_1p5()
            .p_2p5()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary.opacity(0.5))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(tr(
                                &self.state,
                                "settings.models.dialogs.editModel.modelIdLabel",
                            )),
                    )
                    .child(
                        div()
                            .id("models-edit-model-id")
                            .test_support()
                            .aria_label(self.model_name.clone())
                            .min_w_0()
                            .truncate()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .font_medium()
                            .text_color(cx.theme().foreground)
                            .child(self.model_name.clone()),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(tr(
                                &self.state,
                                "settings.models.dialogs.editModel.routeIdLabel",
                            )),
                    )
                    .child(
                        div()
                            .id("models-edit-model-route-id")
                            .test_support()
                            .aria_label(route_id.clone())
                            .min_w_0()
                            .truncate()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(route_id),
                    ),
            );

        let kind_ix = match self.kind {
            DialogModelKind::Chat => 0,
            DialogModelKind::Embedding => 1,
        };
        let kind_tabs = TabBar::new("models-edit-model-kind")
            .segmented()
            .small()
            .selected_index(kind_ix)
            .child(Tab::new().label(tr(&self.state, "settings.models.kinds.chat")))
            .child(Tab::new().label(tr(&self.state, "settings.models.kinds.embedding")))
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.error_message = None;
                this.kind = if *ix == 1 {
                    DialogModelKind::Embedding
                } else {
                    DialogModelKind::Chat
                };
                cx.notify();
            }));

        let mut body = v_flex()
            .w_full()
            .gap_3()
            .child(readonly_meta)
            .child(dialog_field_block(
                tr(
                    &self.state,
                    "settings.models.dialogs.editModel.displayNameLabel",
                )
                .into(),
                Input::new(&self.display_name_input)
                    .id("models-edit-model-display-name")
                    .small()
                    .into_any_element(),
                None,
                cx,
            ))
            .child(dialog_field_block(
                tr(&self.state, "settings.models.dialogs.editModel.kindLabel").into(),
                kind_tabs.into_any_element(),
                None,
                cx,
            ));

        match self.kind {
            DialogModelKind::Chat => {
                let cap_group = h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_4()
                    .child(
                        Checkbox::new("models-edit-cap-reasoning")
                            .small()
                            .checked(self.cap_reasoning)
                            .label(tr(
                                &self.state,
                                "settings.models.dialogs.editModel.reasoningCap",
                            ))
                            .on_change(cx.listener(|this, checked: &bool, window, cx| {
                                this.cap_reasoning = *checked;
                                if !*checked {
                                    this.reasoning_effort = "none".to_string();
                                    this.reasoning_effort_select.update(cx, |select, cx| {
                                        select.set_selected_value(&"none".to_string(), window, cx);
                                    });
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("models-edit-cap-tools")
                            .small()
                            .checked(self.cap_tools)
                            .label(tr(
                                &self.state,
                                "settings.models.dialogs.editModel.toolsCap",
                            ))
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                this.cap_tools = *checked;
                                cx.notify();
                            })),
                    );

                let effort_hint = if !self.cap_reasoning {
                    Some(
                        div()
                            .id("models-edit-model-reasoning-hint")
                            .test_support()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(tr(
                                &self.state,
                                "settings.models.dialogs.editModel.reasoningEffortDisabledHint",
                            ))
                            .into_any_element(),
                    )
                } else {
                    None
                };

                body = body
                    .child(dialog_field_block(
                        tr(
                            &self.state,
                            "settings.models.dialogs.editModel.capabilitiesLabel",
                        )
                        .into(),
                        cap_group.into_any_element(),
                        None,
                        cx,
                    ))
                    .child(
                        h_flex()
                            .w_full()
                            .items_start()
                            .gap_2p5()
                            .child(
                                div().flex_1().min_w_0().child(dialog_field_block(
                                    tr(
                                        &self.state,
                                        "settings.models.dialogs.editModel.temperatureLabel",
                                    )
                                    .into(),
                                    Input::new(&self.temperature_input)
                                        .id("models-edit-model-temperature")
                                        .small()
                                        .into_any_element(),
                                    None,
                                    cx,
                                )),
                            )
                            .child(
                                div().flex_1().min_w_0().child(dialog_field_block(
                                    tr(&self.state, "settings.models.dialogs.editModel.topPLabel")
                                        .into(),
                                    Input::new(&self.top_p_input)
                                        .id("models-edit-model-top-p")
                                        .small()
                                        .into_any_element(),
                                    None,
                                    cx,
                                )),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_start()
                            .gap_2p5()
                            .child(
                                div().flex_1().min_w_0().child(dialog_field_block(
                                    tr(
                                        &self.state,
                                        "settings.models.dialogs.editModel.maxTokensLabel",
                                    )
                                    .into(),
                                    Input::new(&self.max_tokens_input)
                                        .id("models-edit-model-max-tokens")
                                        .small()
                                        .into_any_element(),
                                    None,
                                    cx,
                                )),
                            )
                            .child(
                                div().flex_1().min_w_0().child(dialog_field_block(
                                    tr(
                                        &self.state,
                                        "settings.models.dialogs.editModel.reasoningEffortLabel",
                                    )
                                    .into(),
                                    Select::new(&self.reasoning_effort_select)
                                        .id("models-edit-model-reasoning-effort")
                                        .small()
                                        .disabled(!self.cap_reasoning)
                                        .into_any_element(),
                                    effort_hint,
                                    cx,
                                )),
                            ),
                    )
                    .children(self.render_ollama_context_block(cx));
            }
            DialogModelKind::Embedding => {
                let cap_group = Checkbox::new("models-edit-cap-output-dimensions")
                    .small()
                    .checked(self.cap_output_dimensions)
                    .label(tr(
                        &self.state,
                        "settings.models.dialogs.editModel.outputDimensionsCap",
                    ))
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.cap_output_dimensions = *checked;
                        cx.notify();
                    }));

                body = body
                    .child(dialog_field_block(
                        tr(
                            &self.state,
                            "settings.models.dialogs.editModel.capabilitiesLabel",
                        )
                        .into(),
                        cap_group.into_any_element(),
                        None,
                        cx,
                    ))
                    .child(
                        h_flex()
                            .w_full()
                            .items_start()
                            .gap_2p5()
                            .child(
                                div().flex_1().min_w_0().child(dialog_field_block(
                                    tr(
                                        &self.state,
                                        "settings.models.dialogs.editModel.similarityLabel",
                                    )
                                    .into(),
                                    Select::new(&self.similarity_select)
                                        .id("models-edit-model-similarity")
                                        .small()
                                        .into_any_element(),
                                    None,
                                    cx,
                                )),
                            )
                            .child(
                                div().flex_1().min_w_0().child(dialog_field_block(
                                    tr(
                                        &self.state,
                                        "settings.models.dialogs.editModel.dimensionsLabel",
                                    )
                                    .into(),
                                    Input::new(&self.dimensions_input)
                                        .id("models-edit-model-dimensions")
                                        .small()
                                        .into_any_element(),
                                    None,
                                    cx,
                                )),
                            ),
                    )
                    .children(self.render_ollama_context_block(cx));
            }
        }

        body.children(dialog_error_banner(
            "models-edit-model-error",
            self.error_message.as_deref(),
            cx,
        ))
    }
}

/// 「重命名提供商」弹窗视图实体，持有预填名称输入框与非空校验状态。
struct RenameProviderDialogView {
    /// 应用内核状态。
    state: Arc<AppState>,
    /// 显示名称输入框实体。
    name_input: Entity<InputState>,
    /// 行内校验错误。
    error_message: Option<String>,
    /// 输入变更订阅句柄。
    _subscriptions: Vec<Subscription>,
}

impl RenameProviderDialogView {
    /// 构建「重命名提供商」交互视图并预填当前展示名称。
    fn new(
        state: Arc<AppState>,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(
                    &state,
                    "settings.models.dialogs.addProvider.namePlaceholder",
                ))
                .default_value(current_name)
        });
        let sub = cx.subscribe_in(&name_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change) && this.error_message.take().is_some() {
                cx.notify();
            }
        });
        Self {
            state,
            name_input,
            error_message: None,
            _subscriptions: vec![sub],
        }
    }

    /// 校验新名称非空并返回去除首尾空白后的字符串。
    fn try_validate_submission(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let trimmed = self.name_input.read(cx).value().trim().to_string();
        if trimmed.is_empty() {
            self.error_message = Some(tr(
                &self.state,
                "settings.models.dialogs.renameProvider.nameRequired",
            ));
            cx.notify();
            return None;
        }
        self.error_message = None;
        Some(trimmed)
    }
}

impl Render for RenameProviderDialogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w_full()
            .gap_2p5()
            .child(dialog_field_block(
                tr(
                    &self.state,
                    "settings.models.dialogs.renameProvider.nameLabel",
                )
                .into(),
                Input::new(&self.name_input)
                    .id("models-rename-provider-name")
                    .small()
                    .into_any_element(),
                None,
                cx,
            ))
            .children(dialog_error_banner(
                "models-rename-provider-error",
                self.error_message.as_deref(),
                cx,
            ))
    }
}

impl SettingsShell {
    /// 打开「添加模型提供商」对话框（可选预选厂商预设 ID）。
    ///
    /// 参数：`initial_preset` - 可选初始预设标识；`window`/`cx` - GPUI 上下文。
    pub(in crate::settings) fn open_add_provider_dialog(
        &mut self,
        initial_preset: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let dialog_view =
            cx.new(|cx| AddProviderDialogView::new(self.state.clone(), initial_preset, window, cx));
        let title = self.tr("settings.models.dialogs.addProvider.title");
        let cancel_label = self.tr("settings.models.dialogs.cancel");
        let add_label = self.tr("settings.models.dialogs.add");
        let shell = cx.entity().downgrade();
        let initial_focus = Rc::new(Cell::new(true));

        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                dialog_view
                    .read(cx)
                    .name_input
                    .focus_handle(cx)
                    .focus(window, cx);
            }
            let body = dialog_view.clone();
            let ok_dialog = dialog_view.clone();
            let ok_shell = shell.clone();
            dialog
                .width(window.rem_size() * 32.)
                .centered()
                .overlay_closable(false)
                .title(title.clone())
                .child(body)
                .footer(dialog_modal_footer(
                    "models-add-provider-cancel",
                    cancel_label.clone().into(),
                    ModalConfirmSpec {
                        id: "models-add-provider-ok",
                        label: add_label.clone().into(),
                        variant: ButtonVariant::Primary,
                        disabled: false,
                    },
                    window,
                    cx,
                ))
                .on_ok(move |_, window, cx| {
                    let Some((preset_id, name, protocol, base_url, focus_api_key)) =
                        ok_dialog.update(cx, |view, cx| view.try_validate_submission(cx))
                    else {
                        return false;
                    };
                    let _ = ok_shell.update(cx, |this, cx| {
                        this.models_add_provider(preset_id, name, protocol, base_url, window, cx);
                        cx.defer_in(window, move |this, window, cx| {
                            if focus_api_key {
                                this.models
                                    .api_key_input
                                    .update(cx, |input, cx| input.focus(window, cx));
                            } else {
                                this.models
                                    .base_url_input
                                    .update(cx, |input, cx| input.focus(window, cx));
                            }
                            cx.notify();
                        });
                    });
                    true
                })
        });
    }

    /// 打开指定提供商的「获取模型」多选对话框。
    ///
    /// 参数：`provider_id` - 目标提供商实例 ID；`window`/`cx` - GPUI 上下文。
    pub(in crate::settings) fn open_fetch_models_dialog(
        &mut self,
        provider_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let Some(credentials) = self.models_live_provider_credentials(&provider_id, window, cx)
        else {
            return;
        };
        let Some(provider) = self
            .models
            .config
            .providers
            .iter()
            .find(|p| p.id == provider_id)
        else {
            return;
        };
        let provider_display = if provider.name.trim().is_empty() {
            provider.id.clone()
        } else {
            provider.name.trim().to_string()
        };
        let existing_models = provider.models.clone();

        let title = self.tr_args(
            "settings.models.dialogs.fetchModels.title",
            &[("name", &provider_display)],
        );
        let cancel_label = self.tr("settings.models.dialogs.cancel");
        let shell = cx.entity().downgrade();
        let initial_credentials = credentials.clone();
        let dialog_view = cx.new(|cx| {
            FetchModelsDialogView::new(
                self.state.clone(),
                shell.clone(),
                provider_id.clone(),
                credentials,
                &existing_models,
                window,
                cx,
            )
        });
        dialog_view.update(cx, |view, cx| {
            view.start_fetch_with_credentials(initial_credentials, window, cx);
        });

        let state = self.state.clone();
        window.open_dialog(cx, move |dialog, window, cx| {
            let view_ref = dialog_view.read(cx);
            let can_confirm = view_ref.model.can_confirm();
            let i18n = state.get_i18n_manager();
            let lang = i18n.current_language();
            let confirm_label = if view_ref.model.is_sync_metadata_only() {
                i18n.t(&lang, "settings.models.dialogs.fetchModels.syncMetadata")
            } else {
                let count = view_ref.model.selected_count().to_string();
                i18n.t_args(
                    &lang,
                    "settings.models.dialogs.fetchModels.confirm",
                    &[("count", &count)],
                )
            };

            let body = dialog_view.clone();
            let ok_dialog = dialog_view.clone();
            let ok_shell = shell.clone();
            let target_provider = provider_id.clone();

            dialog
                .width(window.rem_size() * 34.)
                .centered()
                .overlay_closable(false)
                .title(title.clone())
                .child(body)
                .footer(dialog_modal_footer(
                    "models-fetch-cancel",
                    cancel_label.clone().into(),
                    ModalConfirmSpec {
                        id: "models-fetch-ok",
                        label: confirm_label.into(),
                        variant: ButtonVariant::Primary,
                        disabled: !can_confirm,
                    },
                    window,
                    cx,
                ))
                .on_ok(move |_, window, cx| {
                    let payload = ok_dialog.read(cx);
                    if !payload.model.can_confirm() {
                        return false;
                    }
                    let (added, meta_updates) = payload.model.build_commit_payload();
                    let _ = ok_shell.update(cx, |this, cx| {
                        this.models_upsert_models(
                            &target_provider,
                            added,
                            meta_updates,
                            window,
                            cx,
                        );
                    });
                    true
                })
        });
    }

    /// 打开指定提供商的「手动添加模型」对话框。
    ///
    /// 参数：`provider_id` - 目标提供商实例 ID；`window`/`cx` - GPUI 上下文。
    pub(in crate::settings) fn open_manual_add_model_dialog(
        &mut self,
        provider_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        if !self
            .models
            .config
            .providers
            .iter()
            .any(|p| p.id == provider_id)
        {
            return;
        }

        let shell = cx.entity().downgrade();
        let dialog_view = cx.new(|cx| {
            ManualAddModelDialogView::new(
                self.state.clone(),
                shell.clone(),
                provider_id.clone(),
                window,
                cx,
            )
        });
        let title = self.tr("settings.models.dialogs.manualAdd.title");
        let cancel_label = self.tr("settings.models.dialogs.cancel");
        let add_label = self.tr("settings.models.dialogs.add");
        let initial_focus = Rc::new(Cell::new(true));

        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                dialog_view
                    .read(cx)
                    .id_input
                    .focus_handle(cx)
                    .focus(window, cx);
            }
            let body = dialog_view.clone();
            let ok_dialog = dialog_view.clone();
            let ok_shell = shell.clone();
            let target_provider = provider_id.clone();

            dialog
                .width(window.rem_size() * 26.)
                .centered()
                .overlay_closable(false)
                .title(title.clone())
                .child(body)
                .footer(dialog_modal_footer(
                    "models-manual-cancel",
                    cancel_label.clone().into(),
                    ModalConfirmSpec {
                        id: "models-manual-ok",
                        label: add_label.clone().into(),
                        variant: ButtonVariant::Primary,
                        disabled: false,
                    },
                    window,
                    cx,
                ))
                .on_ok(move |_, window, cx| {
                    let Some(entry) =
                        ok_dialog.update(cx, |view, cx| view.try_validate_submission(cx))
                    else {
                        return false;
                    };
                    let _ = ok_shell.update(cx, |this, cx| {
                        this.models_upsert_models(
                            &target_provider,
                            vec![entry],
                            Vec::new(),
                            window,
                            cx,
                        );
                    });
                    true
                })
        });
    }

    /// 打开指定提供商下某个模型的「编辑模型」参数与能力配置对话框。
    ///
    /// 参数：`provider_id` - 提供商实例 ID；`model_name` - 模型原始 ID；`window`/`cx` - GPUI 上下文。
    pub(in crate::settings) fn open_edit_model_dialog(
        &mut self,
        provider_id: String,
        model_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let Some(provider) = self
            .models
            .config
            .providers
            .iter()
            .find(|p| p.id == provider_id)
        else {
            return;
        };
        let Some(entry) = provider.models.iter().find(|m| m.name() == model_name) else {
            return;
        };
        let protocol = provider.protocol;
        let entry_snapshot = entry.clone();

        let dialog_view = cx.new(|cx| {
            EditModelDialogView::new(
                self.state.clone(),
                provider_id.clone(),
                protocol,
                &entry_snapshot,
                window,
                cx,
            )
        });
        let title = self.tr("settings.models.dialogs.editModel.title");
        let reset_label = self.tr("settings.models.dialogs.editModel.resetDefaults");
        let cancel_label = self.tr("settings.models.dialogs.cancel");
        let save_label = self.tr("settings.models.dialogs.save");
        let shell = cx.entity().downgrade();
        let initial_focus = Rc::new(Cell::new(true));

        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                dialog_view
                    .read(cx)
                    .display_name_input
                    .focus_handle(cx)
                    .focus(window, cx);
            }
            let body = dialog_view.clone();
            let reset_dialog = dialog_view.clone();
            let ok_dialog = dialog_view.clone();
            let ok_shell = shell.clone();
            let target_provider = provider_id.clone();
            let target_model = model_name.clone();

            let reset_button = Button::new("models-edit-model-reset")
                .label(reset_label.clone())
                .ghost()
                .on_click(move |_, window, cx| {
                    reset_dialog.update(cx, |view, cx| view.reset_defaults(window, cx));
                });

            dialog
                .width(window.rem_size() * 28.)
                .centered()
                .overlay_closable(false)
                .title(title.clone())
                .child(body)
                .footer(dialog_left_action_footer(
                    reset_button.into_any_element(),
                    "models-edit-model-cancel",
                    cancel_label.clone().into(),
                    "models-edit-model-ok",
                    save_label.clone().into(),
                    window,
                    cx,
                ))
                .on_ok(move |_, window, cx| {
                    let Some(updated) =
                        ok_dialog.update(cx, |view, cx| view.try_validate_submission(cx))
                    else {
                        return false;
                    };
                    let _ = ok_shell.update(cx, |this, cx| {
                        this.models_update_model(
                            &target_provider,
                            &target_model,
                            updated,
                            window,
                            cx,
                        );
                    });
                    true
                })
        });
    }

    /// 打开指定提供商的「重命名提供商」对话框。
    ///
    /// 参数：`provider_id` - 目标提供商实例 ID；`window`/`cx` - GPUI 上下文。
    pub(in crate::settings) fn open_rename_provider_dialog(
        &mut self,
        provider_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let Some(provider) = self
            .models
            .config
            .providers
            .iter()
            .find(|p| p.id == provider_id)
        else {
            return;
        };
        let current_name = provider.name.clone();
        let dialog_view = cx
            .new(|cx| RenameProviderDialogView::new(self.state.clone(), current_name, window, cx));

        let title = self.tr("settings.models.dialogs.renameProvider.title");
        let cancel_label = self.tr("settings.models.dialogs.cancel");
        let save_label = self.tr("settings.models.dialogs.save");
        let shell = cx.entity().downgrade();
        let initial_focus = Rc::new(Cell::new(true));

        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                dialog_view
                    .read(cx)
                    .name_input
                    .focus_handle(cx)
                    .focus(window, cx);
            }
            let body = dialog_view.clone();
            let ok_dialog = dialog_view.clone();
            let ok_shell = shell.clone();
            let target_provider = provider_id.clone();

            dialog
                .width(window.rem_size() * 24.)
                .centered()
                .overlay_closable(false)
                .title(title.clone())
                .child(body)
                .footer(dialog_modal_footer(
                    "models-rename-provider-cancel",
                    cancel_label.clone().into(),
                    ModalConfirmSpec {
                        id: "models-rename-provider-ok",
                        label: save_label.clone().into(),
                        variant: ButtonVariant::Primary,
                        disabled: false,
                    },
                    window,
                    cx,
                ))
                .on_ok(move |_, window, cx| {
                    let Some(new_name) =
                        ok_dialog.update(cx, |view, cx| view.try_validate_submission(cx))
                    else {
                        return false;
                    };
                    let _ = ok_shell.update(cx, |this, cx| {
                        this.models_rename_provider(&target_provider, &new_name, window, cx);
                    });
                    true
                })
        });
    }

    /// 打开指定提供商的「删除提供商」危险操作确认弹窗。
    ///
    /// 参数：`provider_id` - 目标提供商实例 ID；`window`/`cx` - GPUI 上下文。
    pub(in crate::settings) fn open_delete_provider_dialog(
        &mut self,
        provider_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let Some(provider) = self
            .models
            .config
            .providers
            .iter()
            .find(|p| p.id == provider_id)
        else {
            return;
        };
        let provider_display = if provider.name.trim().is_empty() {
            provider.id.clone()
        } else {
            provider.name.trim().to_string()
        };
        let model_count = provider.models.len();
        let affected = affected_defaults_by_provider(&self.models.config, &provider_id);

        let title = self.tr_args(
            "settings.models.dialogs.deleteProvider.title",
            &[("name", &provider_display)],
        );
        let description = build_delete_provider_description(&self.state, model_count, affected);
        let cancel_label = self.tr("settings.models.dialogs.cancel");
        let confirm_label = self.tr("settings.models.dialogs.deleteProvider.confirm");
        let ok_shell = cx.entity().downgrade();

        window.open_alert_dialog(cx, move |alert, _, _| {
            let ok_view = ok_shell.clone();
            let target_provider = provider_id.clone();
            alert
                .confirm()
                .centered()
                .title(title.clone())
                .description(description.clone())
                .cancel_text(cancel_label.clone())
                .ok_text(confirm_label.clone())
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let _ = ok_view.update(cx, |this, cx| {
                        this.models_delete_provider(&target_provider, window, cx);
                    });
                    true
                })
        });
    }
}

/// 根据协议类型返回「添加提供商」弹窗的地址占位提示文案。
fn add_provider_url_placeholder(state: &AppState, protocol: ProviderProtocol) -> String {
    match protocol {
        ProviderProtocol::OpenAiCompatible => tr(
            state,
            "settings.models.dialogs.addProvider.baseUrlPlaceholder",
        ),
        ProviderProtocol::Ollama => tr(state, "settings.models.connection.ollamaUrlPlaceholder"),
    }
}

/// 校验服务端点地址是否为包含有效主机名的 `http://` 或 `https://` URL。
fn is_valid_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some_and(|h| !h.is_empty())
}

/// 解析闭区间 `[min, max]` 内的可选有限浮点数（空串解析为 `Ok(None)`）。
fn parse_optional_f64_in_range(raw: &str, min: f64, max: f64) -> Result<Option<f64>, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = trimmed.parse::<f64>().map_err(|_| ())?;
    if !parsed.is_finite() || !(min..=max).contains(&parsed) {
        return Err(());
    }
    Ok(Some(parsed))
}

/// 解析正整数可选参数 `>= 1`（空串解析为 `Ok(None)`）。
fn parse_optional_positive_u32(raw: &str) -> Result<Option<u32>, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = trimmed.parse::<u32>().map_err(|_| ())?;
    if parsed == 0 {
        return Err(());
    }
    Ok(Some(parsed))
}

/// 组装「删除提供商」确认弹窗正文：显式告知将被移除的模型数量及受影响的全局默认槽位。
fn build_delete_provider_description(
    state: &AppState,
    model_count: usize,
    affected: AffectedDefaultSlots,
) -> String {
    let count_str = model_count.to_string();
    let i18n = state.get_i18n_manager();
    let lang = i18n.current_language();
    let mut slots = Vec::new();
    if affected.chat {
        slots.push(i18n.t(&lang, "settings.models.defaults.chatLabel"));
    }
    if affected.embedding {
        slots.push(i18n.t(&lang, "settings.models.defaults.embeddingLabel"));
    }
    if slots.is_empty() {
        i18n.t_args(
            &lang,
            "settings.models.dialogs.deleteProvider.bodyBase",
            &[("count", &count_str)],
        )
    } else {
        let joined = slots.join(" / ");
        i18n.t_args(
            &lang,
            "settings.models.dialogs.deleteProvider.bodyWithDefaults",
            &[("count", &count_str), ("slots", &joined)],
        )
    }
}

/// 组装弹窗内标准的单字段垂直标签与控件容器。
fn dialog_field_block(
    label: SharedString,
    control: AnyElement,
    hint: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    v_flex()
        .w_full()
        .gap_1()
        .child(
            div()
                .text_xs()
                .font_medium()
                .text_color(cx.theme().foreground)
                .child(label),
        )
        .child(control)
        .children(hint)
        .into_any_element()
}

/// 渲染弹窗行内表单校验错误信息（无错误时返回 `None`）。
fn dialog_error_banner(id: &'static str, error: Option<&str>, cx: &App) -> Option<AnyElement> {
    let msg = error?.to_string();
    Some(
        div()
            .id(id)
            .test_support()
            .aria_label(msg.clone())
            .w_full()
            .text_xs()
            .text_color(cx.theme().danger)
            .child(msg)
            .into_any_element(),
    )
}

/// 模态框底部提交按钮的静态描述参数。
struct ModalConfirmSpec {
    /// 按钮元素 ID。
    id: &'static str,
    /// 按钮显示文案。
    label: SharedString,
    /// 按钮语义变体（如 `Primary` / `Danger`）。
    variant: ButtonVariant,
    /// 是否处于禁用状态。
    disabled: bool,
}

/// 绑定弹窗动作分发锚点的通用底部按钮描述。
struct DispatchButtonSpec {
    /// 按钮元素 ID。
    id: &'static str,
    /// 按钮显示文案。
    label: SharedString,
    /// 按钮语义变体。
    variant: ButtonVariant,
    /// 是否启用描边样式。
    outline: bool,
    /// 是否禁用点击触发。
    disabled: bool,
}

/// 构造绑定到所属弹窗动作分发锚点的按钮，避免 `DialogAction`/`DialogClose` 外层 `size_full` 容器撑变形布局。
fn dialog_dispatch_button(
    spec: DispatchButtonSpec,
    action: Box<dyn Action>,
    window: &mut Window,
    cx: &mut App,
) -> Button {
    let anchor = window
        .use_keyed_state(format!("{}-anchor", spec.id), cx, |_, cx| cx.focus_handle())
        .read(cx)
        .clone();
    let mut btn = Button::new(spec.id)
        .label(spec.label)
        .with_variant(spec.variant)
        .disabled(spec.disabled)
        .child(div().absolute().size_0().track_focus(&anchor));
    if spec.outline {
        btn = btn.outline();
    }
    if !spec.disabled {
        btn = btn.on_click(move |_, window, cx| {
            if anchor.is_focused(window) || anchor.is_rendered(window) {
                anchor.dispatch_action(action.as_ref(), window, cx);
            } else {
                window.dispatch_action(action.boxed_clone(), cx);
            }
        });
    }
    btn
}

/// 组装右对齐的「取消 + 提交」标准弹窗底部操作区。
fn dialog_modal_footer(
    cancel_id: &'static str,
    cancel_label: SharedString,
    ok: ModalConfirmSpec,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let cancel_btn = dialog_dispatch_button(
        DispatchButtonSpec {
            id: cancel_id,
            label: cancel_label,
            variant: ButtonVariant::Default,
            outline: true,
            disabled: false,
        },
        Box::new(Cancel),
        window,
        cx,
    );
    let ok_btn = dialog_dispatch_button(
        DispatchButtonSpec {
            id: ok.id,
            label: ok.label,
            variant: ok.variant,
            outline: false,
            disabled: ok.disabled,
        },
        Box::new(Confirm { secondary: false }),
        window,
        cx,
    );
    DialogFooter::new()
        .gap_2()
        .child(cancel_btn)
        .child(ok_btn)
        .into_any_element()
}

/// 组装「左次要重置动作 + 右取消与保存」弹窗底部操作区。
fn dialog_left_action_footer(
    left_button: AnyElement,
    cancel_id: &'static str,
    cancel_label: SharedString,
    ok_id: &'static str,
    ok_label: SharedString,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let cancel_btn = dialog_dispatch_button(
        DispatchButtonSpec {
            id: cancel_id,
            label: cancel_label,
            variant: ButtonVariant::Default,
            outline: true,
            disabled: false,
        },
        Box::new(Cancel),
        window,
        cx,
    );
    let ok_btn = dialog_dispatch_button(
        DispatchButtonSpec {
            id: ok_id,
            label: ok_label,
            variant: ButtonVariant::Primary,
            outline: false,
            disabled: false,
        },
        Box::new(Confirm { secondary: false }),
        window,
        cx,
    );
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .child(div().flex_shrink_0().child(left_button))
        .child(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .child(cancel_btn)
                .child(ok_btn),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{
        px, size, AnyWindowHandle, Bounds, Point, Role, TestAppContext, WindowBounds, WindowOptions,
    };
    use hare_core::builtin_plugin::config::model_config::ModelConfigComponent;
    use hare_core::core::agent::AgentHistoryStore;
    use hare_core::core::config::ConfigManager;
    use hare_core::core::i18n::I18nManager;
    use hare_core::core::model::{
        ChatModelConfig, DiscoveredModel, DiscoveredModelKind, ModelConfigSettings,
        ModelDefaultsSettings, ModelEntryConfig, ProviderConfig, ProviderProtocol, MODEL_CONFIG_ID,
    };
    use hare_core::plugin_framework::plugin_manager::PluginManager;
    use hare_core::runtime;
    use hare_core::sdk::HostApi;
    use hare_core::state::app_state::AppState;
    use hare_plugin_api::host::PluginHandle;
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
    use hare_plugin_api::services::model::ChatCapability;
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::timer::TokioTimerManager;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::host::GpuiHost;
    use crate::settings::models::{apply_upsert_models, ConnectionTestStatus, ModelKindFilter};
    use crate::settings::shell::{Category, SettingsShell};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    /// RAII 临时配置目录守卫，测试结束时自动清理。
    struct TempConfigDir(PathBuf);

    impl TempConfigDir {
        fn new() -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hare-models-dialogs-test-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("创建临时测试配置目录失败");
            Self(dir)
        }
    }

    impl Drop for TempConfigDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn build_test_app_state(config_dir: PathBuf, initial: ModelConfigSettings) -> Arc<AppState> {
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
                .expect("构建测试 HostApi 失败"),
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

        let cm = Arc::new(ConfigManager::new(config_dir));
        runtime::block_on(async {
            cm.register(Arc::new(ModelConfigComponent::new()))
                .await
                .expect("注册 ModelConfigComponent 失败");
            let payload = serde_json::to_value(&initial).expect("序列化初始模型配置失败");
            cm.apply_settings(MODEL_CONFIG_ID, payload)
                .await
                .expect("应用初始模型配置失败");
        });
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(cm);
        state
    }

    fn open_dialogs_test_window(
        cx: &mut TestAppContext,
        initial: ModelConfigSettings,
    ) -> (
        TempConfigDir,
        AnyWindowHandle,
        gpui_kit::Entity<SettingsShell>,
        Arc<AppState>,
    ) {
        let temp_dir = TempConfigDir::new();
        let state = build_test_app_state(temp_dir.0.clone(), initial);
        // ModelsPage 的写盘与远端模型探测在 hare_core::runtime 线程执行并跨线程唤醒 GPUI oneshot；
        // 必须允许 parking，避免 TestScheduler 判定跨线程非确定性并在持锁状态下采集全量回溯。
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
            cx.set_reduce_motion(true);
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let state_for_view = state.clone();
        let host_for_view = host;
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
                    cx.new(|cx| SettingsShell::new(state_for_view, host_for_view, None, window, cx))
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("打开测试设置窗口失败");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.select_category(Category::Models, window, cx);
            });
            window.render_frame(cx);
        })
        .expect("切换到模型管理页失败");

        (temp_dir, window, view, state)
    }

    fn read_persisted_model_config(state: &AppState) -> ModelConfigSettings {
        let raw = state
            .get_config_manager()
            .get_settings(MODEL_CONFIG_ID)
            .expect("model-config 应存在");
        serde_json::from_value(raw).expect("反序列化持久化 model-config 失败")
    }

    /// 轮询等待异步条件成立；超时时按调用点行号 panic。
    #[track_caller]
    fn wait_until(
        cx: &mut TestAppContext,
        max_wait: Duration,
        mut pred: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + max_wait;
        loop {
            cx.run_until_parked();
            if pred(cx) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "等待异步条件超时（超过 {:?}）",
                max_wait
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// 从本地 Mock TCP 连接读取完整 HTTP/1.1 请求（请求头直至 `\r\n\r\n` 及按 `Content-Length` 声明的请求体）。
    ///
    /// 参数：`stream` - 已建立的本地回环 TCP 流。
    /// 返回：解码后的完整请求文本。
    async fn read_http_request(stream: &mut TcpStream) -> String {
        const MAX_BYTES: usize = 64 * 1024;
        let mut data = Vec::with_capacity(1024);
        let mut chunk = [0u8; 1024];
        let mut header_end: Option<usize> = None;
        let mut content_length: usize = 0;

        while data.len() < MAX_BYTES {
            let n = stream.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            data.extend_from_slice(&chunk[..n]);

            if header_end.is_none() {
                if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers = String::from_utf8_lossy(&data[..end]);
                    content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                }
            }

            if let Some(end) = header_end {
                if data.len() >= end + content_length {
                    break;
                }
            }
        }

        String::from_utf8_lossy(&data).into_owned()
    }

    fn clear_focused_input(
        window: &mut gpui_kit::Window,
        id: &'static str,
        cx: &mut gpui_kit::App,
    ) {
        window.click(id, cx);
        window.press("secondary-a", cx);
        window.press("backspace", cx);
    }

    #[gpui_kit::test]
    fn add_provider_dialog_prefills_preset_validates_non_empty_and_creates_provider(
        cx: &mut TestAppContext,
    ) {
        let (_dir, handle, view, state) =
            open_dialogs_test_window(cx, ModelConfigSettings::default());

        // 1. 点击空状态自定义入口打开「添加提供商」弹窗，选中 DeepSeek 预设应预填名称/URL 且锁定协议
        cx.update_window(handle, |_, window, cx| {
            window.click("models-empty-custom", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.has_active_dialog(cx), "应打开添加提供商弹窗");
            window.click("models-add-provider-preset-deepseek", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("models-add-provider-name").value(),
                Some("DeepSeek")
            );
            assert_eq!(
                window.find("models-add-provider-base-url").value(),
                Some("https://api.deepseek.com/v1")
            );
            assert_eq!(
                window
                    .within("models-add-provider-protocol")
                    .find(0usize)
                    .disabled(),
                Some(true)
            );
            assert_eq!(
                window
                    .within("models-add-provider-protocol")
                    .find(1usize)
                    .disabled(),
                Some(true)
            );

            // 2. 清空名称并尝试提交 -> 必须拦截并显示行内错误、不关闭弹窗、不写配置
            clear_focused_input(window, "models-add-provider-name", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.click("models-add-provider-ok", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.has_active_dialog(cx), "名称为空时弹窗不得关闭");
            assert!(window.find("models-add-provider-error").visible());
            assert!(view.read(cx).models.config.providers.is_empty());

            // 3. 填回 DeepSeek 并提交 -> 关闭弹窗、创建并选中、持久化且聚焦到 api_key_input
            window.click("models-add-provider-name", cx);
            window.input("DeepSeek", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.click("models-add-provider-ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            let shell_ready = cx
                .update_window(handle, |_, window, cx| {
                    window.render_frame(cx);
                    !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
                })
                .unwrap_or(false);
            shell_ready
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).models.selected_provider_id.as_deref(),
                Some("deepseek")
            );
            assert!(
                window.find("models-api-key-input").focused() == Some(true),
                "添加云端 OpenAI 兼容提供商后应自动聚焦到 API Key 输入框"
            );
        })
        .unwrap();

        let persisted = read_persisted_model_config(&state);
        assert_eq!(persisted.providers.len(), 1);
        assert_eq!(persisted.providers[0].id, "deepseek");
        assert_eq!(
            persisted.providers[0].base_url,
            "https://api.deepseek.com/v1"
        );

        // 4. 添加 Ollama 预设后，应自动聚焦到 base_url_input（免 API Key）
        cx.update_window(handle, |_, window, cx| {
            window.click("models-add-provider", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("models-add-provider-preset-ollama", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("models-add-provider-base-url").value(),
                Some("http://localhost:11434")
            );
            window.click("models-add-provider-ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).models.selected_provider_id.as_deref(),
                Some("ollama")
            );
            assert_eq!(
                window.find("models-base-url-input").focused(),
                Some(true),
                "添加 Ollama 提供商后应自动聚焦到服务地址输入框"
            );
        })
        .unwrap();
    }

    #[test]
    fn fetch_models_dialog_state_filters_protects_existing_and_collects_selected() {
        let existing_chat = ModelEntryConfig::Chat {
            name: "a".to_string(),
            display_name: "Custom A".to_string(),
            enabled: false,
            config: ChatModelConfig {
                temperature: Some(0.3),
                max_tokens: Some(4096),
                top_p: Some(0.85),
                reasoning_effort: "high".to_string(),
                context_length: 8192,
                capabilities: vec![ChatCapability::Reasoning],
            },
        };
        let mut model = FetchModelsDialogModel::new(
            ProviderProtocol::Ollama,
            std::slice::from_ref(&existing_chat),
        );
        model.set_loaded(vec![
            DiscoveredModel {
                name: "a".to_string(),
                suggested_kind: DiscoveredModelKind::Chat,
                context_length: Some(32768),
                dimensions: None,
                chat_capabilities: vec![ChatCapability::Tools],
            },
            DiscoveredModel {
                name: "b".to_string(),
                suggested_kind: DiscoveredModelKind::Chat,
                context_length: Some(65536),
                dimensions: None,
                chat_capabilities: vec![ChatCapability::Reasoning, ChatCapability::Tools],
            },
            DiscoveredModel {
                name: "c".to_string(),
                suggested_kind: DiscoveredModelKind::Embedding,
                context_length: Some(8192),
                dimensions: Some(1024),
                chat_capabilities: Vec::new(),
            },
        ]);

        // 1. 已存在的 "a" 受保护：不可取消勾选，也不计入新增勾选数
        assert!(model.is_existing("a"));
        model.toggle_model("a", false);
        assert!(model.is_existing("a"));
        assert_eq!(model.selected_count(), 0);

        // 2. 搜索 "b" 仅匹配到 b；全选当前仅选中未添加项 b，不会把 a 视为待添加
        model.set_query("b");
        let visible_names: Vec<&str> = model
            .filtered_items()
            .into_iter()
            .map(|item| item.name.as_str())
            .collect();
        assert_eq!(visible_names, vec!["b"]);

        model.select_all_filtered();
        assert_eq!(model.selected_count(), 1);
        assert!(model.is_selected("b"));
        assert!(!model.is_selected("c"));

        // 3. 角色筛选切换只保留对应模型
        model.set_query("");
        model.set_kind_filter(ModelKindFilter::Embedding);
        let emb_names: Vec<&str> = model
            .filtered_items()
            .into_iter()
            .map(|item| item.name.as_str())
            .collect();
        assert_eq!(emb_names, vec!["c"]);

        // 4. 提交负载仅含新增 b 与已有项 Ollama 元数据更新；应用到配置时不覆盖 a 的用户精调参数
        let (added, meta_updates) = model.build_commit_payload();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].name(), "b");
        assert!(meta_updates.iter().any(|m| m.name == "a"));

        let mut cfg = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![ProviderConfig {
                id: "ollama".to_string(),
                name: "Ollama".to_string(),
                protocol: ProviderProtocol::Ollama,
                base_url: "http://localhost:11434".to_string(),
                api_key: String::new(),
                enabled: true,
                models: vec![existing_chat],
            }],
        };
        assert!(apply_upsert_models(&mut cfg, "ollama", added, meta_updates));
        assert_eq!(cfg.providers[0].models.len(), 2);
        match &cfg.providers[0].models[0] {
            ModelEntryConfig::Chat {
                name,
                display_name,
                enabled,
                config,
            } => {
                assert_eq!(name, "a");
                assert_eq!(display_name, "Custom A");
                assert!(!enabled);
                assert_eq!(config.temperature, Some(0.3));
                assert_eq!(config.max_tokens, Some(4096));
                assert_eq!(config.reasoning_effort, "high");
                assert_eq!(config.context_length, 32768);
                assert_eq!(config.capabilities, vec![ChatCapability::Reasoning]);
            }
            other => panic!("期待已有 Chat 模型保留原类型，实际: {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn edit_model_dialog_hides_ollama_only_fields_for_openai_and_validates_bounds(
        cx: &mut TestAppContext,
    ) {
        let openai_model = ModelEntryConfig::Chat {
            name: "gpt-4o".to_string(),
            display_name: "GPT-4o".to_string(),
            enabled: true,
            config: ChatModelConfig {
                temperature: Some(0.5),
                max_tokens: Some(1024),
                top_p: Some(0.9),
                reasoning_effort: "medium".to_string(),
                context_length: 0,
                capabilities: vec![ChatCapability::Reasoning, ChatCapability::Tools],
            },
        };
        let ollama_model = ModelEntryConfig::Chat {
            name: "qwen3:8b".to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig {
                temperature: None,
                max_tokens: None,
                top_p: None,
                reasoning_effort: "none".to_string(),
                context_length: 32768,
                capabilities: vec![ChatCapability::Reasoning, ChatCapability::Tools],
            },
        };
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![
                ProviderConfig {
                    id: "openai".to_string(),
                    name: "OpenAI".to_string(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "https://api.openai.com/v1".to_string(),
                    api_key: "sk-test".to_string(),
                    enabled: true,
                    models: vec![openai_model],
                },
                ProviderConfig {
                    id: "ollama".to_string(),
                    name: "Ollama".to_string(),
                    protocol: ProviderProtocol::Ollama,
                    base_url: "http://localhost:11434".to_string(),
                    api_key: String::new(),
                    enabled: true,
                    models: vec![ollama_model],
                },
            ],
        };

        let (_dir, handle, view, state) = open_dialogs_test_window(cx, initial);

        // 1. OpenAI 模型打开编辑弹窗：context_length 必须隐藏；输入越界温度 3.0 校验拦截
        cx.update_window(handle, |_, window, cx| {
            window.click("model-edit-openai-gpt-4o", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.has_active_dialog(cx));
            assert!(
                window
                    .try_find("models-edit-model-context-length")
                    .is_none(),
                "OpenAI 兼容模型不得展示 Ollama 专有的 context_length 字段"
            );

            clear_focused_input(window, "models-edit-model-temperature", cx);
            window.input("3.0", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.click("models-edit-model-ok", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.has_active_dialog(cx),
                "temperature=3.0 校验失败时不得关闭弹窗"
            );
            assert!(window.find("models-edit-model-error").visible());

            // 2. 取消勾选 Reasoning 后 reasoning_effort 选择器应立即禁用并显示提示
            window.click("models-edit-cap-reasoning", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("models-edit-model-reasoning-effort").disabled(),
                Some(true)
            );
            assert!(window.find("models-edit-model-reasoning-hint").visible());

            // 3. 验证底部按钮几何布局：左「恢复默认参数」、右「取消」+「保存」且不重叠
            let reset_bounds = window.find("models-edit-model-reset").bounds();
            let cancel_bounds = window.find("models-edit-model-cancel").bounds();
            let save_bounds = window.find("models-edit-model-ok").bounds();
            assert!(reset_bounds.right() < cancel_bounds.left());
            assert!(cancel_bounds.right() < save_bounds.left());
            assert!(save_bounds.right() <= px(960.));

            // 4. 点击「恢复默认参数」清空可选参数并恢复默认能力
            window.click("models-edit-model-reset", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("models-edit-model-temperature").value(),
                Some("")
            );
            assert_eq!(
                window.find("models-edit-model-max-tokens").value(),
                Some("")
            );
            assert_eq!(window.find("models-edit-model-top-p").value(), Some(""));
            assert_ne!(
                window.find("models-edit-model-reasoning-effort").disabled(),
                Some(true)
            );
            assert!(window
                .try_find("models-edit-model-reasoning-hint")
                .is_none());
            assert!(window.try_find("models-edit-model-error").is_none());

            window.click("models-edit-model-ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        let persisted = read_persisted_model_config(&state);
        match &persisted.providers[0].models[0] {
            ModelEntryConfig::Chat { config, .. } => {
                assert_eq!(config.temperature, None);
                assert_eq!(config.max_tokens, None);
                assert_eq!(config.top_p, None);
                assert_eq!(config.reasoning_effort, "none");
            }
            other => panic!("期待保留 Chat 分支，实际: {other:?}"),
        }

        // 5. 切换到 Ollama 提供商并编辑 qwen3:8b：必须可见 context_length（32768），切换角色到向量可编辑 embedding 字段
        cx.update_window(handle, |_, window, cx| {
            window.click("model-provider-row-ollama", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("model-edit-ollama-qwen3:8b", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let ctx_snap = window.find("models-edit-model-context-length");
            assert!(ctx_snap.visible());
            assert!(
                ctx_snap.label().is_some_and(|l| l.contains("32768")),
                "Ollama 模型编辑弹窗应展示 32768 上下文长度，实际: {:?}",
                ctx_snap.label()
            );

            // 切换到向量角色（下标 1）：能力区与字段切换为 Embedding 专属项，context_length 仍可见
            window.within("models-edit-model-kind").click(1usize, cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("models-edit-cap-output-dimensions").visible());
            assert!(window.find("models-edit-model-similarity").visible());
            assert!(window.find("models-edit-model-dimensions").visible());
            assert!(window.find("models-edit-model-context-length").visible());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn delete_provider_dialog_description_mentions_model_count_and_affected_defaults(
        cx: &mut TestAppContext,
    ) {
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings {
                chat_model: "deepseek/deepseek-chat".to_string(),
                embedding_model: "deepseek/deepseek-embed".to_string(),
            },
            providers: vec![ProviderConfig {
                id: "deepseek".to_string(),
                name: "DeepSeek".to_string(),
                protocol: ProviderProtocol::OpenAiCompatible,
                base_url: "https://api.deepseek.com/v1".to_string(),
                api_key: "sk-ds".to_string(),
                enabled: true,
                models: vec![
                    ModelEntryConfig::chat("deepseek-chat"),
                    ModelEntryConfig::embedding("deepseek-embed"),
                ],
            }],
        };

        let (_dir, handle, view, state) = open_dialogs_test_window(cx, initial);

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.open_delete_provider_dialog("deepseek".to_string(), window, cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);

            let alerts = window.find_all_by_role(Role::AlertDialog);
            assert_eq!(alerts.len(), 1, "应弹出唯一删除提供商 AlertDialog");
            let alert = &alerts[0];
            let title = alert.label().unwrap_or("");
            let desc = alert.description().unwrap_or("");
            assert!(
                title.contains("DeepSeek"),
                "弹窗标题应包含提供商名称，实际: {title:?}"
            );
            assert!(
                desc.contains('2'),
                "弹窗说明应明确包含模型数量 2，实际: {desc:?}"
            );
            let expected_chat_slot = tr(&state, "settings.models.defaults.chatLabel");
            let expected_embedding_slot = tr(&state, "settings.models.defaults.embeddingLabel");
            let expected_confirm = tr(&state, "settings.models.dialogs.deleteProvider.confirm");
            assert!(
                desc.contains(&expected_chat_slot) && desc.contains(&expected_embedding_slot),
                "弹窗说明应明确告知受影响的全局默认槽位，实际: {desc:?}"
            );

            assert!(window.find_by_label(&expected_confirm).visible());
            window.click("ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        let persisted = read_persisted_model_config(&state);
        assert!(persisted.providers.is_empty());
        assert_eq!(persisted.defaults.chat_model, "");
        assert_eq!(persisted.defaults.embedding_model, "");
    }

    #[gpui_kit::test]
    fn test_connection_and_fetch_models_use_live_unflushed_input_values(cx: &mut TestAppContext) {
        let recorded_auth_headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let auth_clone = recorded_auth_headers.clone();

        // 启动本地 Mock OpenAI `/v1/models` 服务，校验并记录实时 Bearer 鉴权头
        let port = runtime::block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("绑定本地 Mock HTTP 端口失败");
            let addr = listener.local_addr().unwrap();
            runtime::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let auth_store = auth_clone.clone();
                    runtime::spawn(async move {
                        let req = read_http_request(&mut stream).await;
                        let auth_header = req
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("authorization")
                                    .then(|| v.trim().to_string())
                            })
                            .unwrap_or_default();
                        auth_store.lock().unwrap().push(auth_header.clone());

                        let (status, body) = if auth_header == "Bearer sk-live-test"
                            || auth_header == "Bearer sk-live-fetch"
                        {
                            (
                                "200 OK",
                                r#"{"object":"list","data":[{"id":"live-chat-model"},{"id":"text-embedding-3-small"}]}"#,
                            )
                        } else {
                            ("401 Unauthorized", r#"{"error":"unauthorized"}"#)
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            addr.port()
        });

        let live_base_url = format!("http://127.0.0.1:{port}/v1");
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![ProviderConfig {
                id: "deepseek".to_string(),
                name: "DeepSeek".to_string(),
                protocol: ProviderProtocol::OpenAiCompatible,
                base_url: "http://127.0.0.1:9/v1".to_string(),
                api_key: "sk-stale".to_string(),
                enabled: true,
                models: Vec::new(),
            }],
        };

        let (_dir, handle, view, state) = open_dialogs_test_window(cx, initial);

        // 1. 仅输入连接配置文本而不 blur、不等待 500ms 防抖，直接点「测试连接」
        cx.update_window(handle, |_, window, cx| {
            clear_focused_input(window, "models-base-url-input", cx);
            window.input(&live_base_url, cx);
            assert_eq!(
                window.find("models-base-url-input").value(),
                Some(live_base_url.as_str())
            );
            clear_focused_input(window, "models-api-key-input", cx);
            window.input("sk-live-test", cx);
            assert_eq!(
                view.read(cx).models.api_key_input.read(cx).value().as_ref(),
                "sk-live-test"
            );
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).models.connection_dirty_provider.as_deref(),
                Some("deepseek"),
                "此时应处于未落盘防抖待写状态"
            );
            window.click("models-test-connection", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(10), |cx| {
            cx.update_window(handle, |_, _, cx| {
                let status = view
                    .read(cx)
                    .models
                    .connection_test
                    .as_ref()
                    .map(|t| &t.status);
                if let Some(ConnectionTestStatus::Failed(err)) = status {
                    panic!("测试连接意外失败: {err}");
                }
                matches!(status, Some(ConnectionTestStatus::Success(_)))
                    && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        assert!(
            recorded_auth_headers
                .lock()
                .unwrap()
                .iter()
                .any(|h| h == "Bearer sk-live-test"),
            "测试连接必须携带未落盘的实时 API Key"
        );

        // 2. 再次修改 API Key（仍未 blur、未等防抖），直接点击「获取模型…」
        cx.update_window(handle, |_, window, cx| {
            clear_focused_input(window, "models-api-key-input", cx);
            window.input("sk-live-fetch", cx);
            assert_eq!(
                view.read(cx).models.api_key_input.read(cx).value().as_ref(),
                "sk-live-fetch"
            );
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).models.connection_dirty_provider.as_deref(),
                Some("deepseek")
            );
            window.click("models-fetch-remote", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(10), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                if let Some(err) = window.try_find("models-fetch-error") {
                    panic!("获取远端模型意外失败: {:?}", err.label());
                }
                window
                    .try_find("models-fetch-check-live-chat-model")
                    .is_some()
            })
            .unwrap_or(false)
        });

        assert!(
            recorded_auth_headers
                .lock()
                .unwrap()
                .iter()
                .any(|h| h == "Bearer sk-live-fetch"),
            "获取模型弹窗启动时必须使用并冲刷未落盘的实时 API Key"
        );

        cx.update_window(handle, |_, window, cx| {
            window.click("models-fetch-check-live-chat-model", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("models-fetch-ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        let persisted = read_persisted_model_config(&state);
        assert_eq!(persisted.providers[0].api_key, "sk-live-fetch");
        assert_eq!(persisted.providers[0].base_url, live_base_url);
        assert_eq!(persisted.providers[0].models.len(), 1);
        assert_eq!(persisted.providers[0].models[0].name(), "live-chat-model");

        // 3. 再次打开获取模型弹窗：已添加的模型应展示「已添加」徽章与禁用复选框，且不可取消勾选
        cx.update_window(handle, |_, window, cx| {
            window.click("models-fetch-remote", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(10), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                if let Some(err) = window.try_find("models-fetch-error") {
                    panic!("二次获取远端模型意外失败: {:?}", err.label());
                }
                window
                    .try_find("models-fetch-check-live-chat-model")
                    .is_some()
            })
            .unwrap_or(false)
        });

        cx.update_window(handle, |_, window, cx| {
            assert!(window.find("models-fetch-added-live-chat-model").visible());
            assert_eq!(
                window.find("models-fetch-check-live-chat-model").disabled(),
                Some(true)
            );
            assert_eq!(
                window.find("models-fetch-ok").disabled(),
                Some(true),
                "未勾选新模型前确认按钮必须禁用"
            );
            window.click("models-fetch-cancel", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(!window.has_active_dialog(cx));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn manual_add_and_rename_provider_dialogs_validate_and_persist(cx: &mut TestAppContext) {
        let provider = |id: &str, name: &str| ProviderConfig {
            id: id.to_string(),
            name: name.to_string(),
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.example.com/v1".to_string(),
            api_key: "sk-key".to_string(),
            enabled: true,
            models: Vec::new(),
        };
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![
                ProviderConfig {
                    models: vec![ModelEntryConfig::chat("existing-chat")],
                    ..provider("openai", "OpenAI")
                },
                provider("deepseek", "DeepSeek"),
                provider("openrouter", "OpenRouter"),
                provider("siliconflow", "SiliconFlow"),
            ],
        };

        let (_dir, handle, view, state) = open_dialogs_test_window(cx, initial);

        // 1. 手动添加模型弹窗：校验空白/重复 ID，然后成功添加向量模型
        cx.update_window(handle, |_, window, cx| {
            window.click("models-add-manual", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.has_active_dialog(cx));
            window.click("models-manual-model-id", cx);
            window.input("existing-chat", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.click("models-manual-ok", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.has_active_dialog(cx), "重复模型 ID 不得关闭弹窗");
            assert!(window.find("models-manual-error").visible());

            clear_focused_input(window, "models-manual-model-id", cx);
            window.input("bge-m3-custom", cx);
            window.click("models-manual-display-name", cx);
            window.input("BGE M3 Custom", cx);
            window.within("models-manual-model-kind").click(1usize, cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.click("models-manual-ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        let persisted = read_persisted_model_config(&state);
        assert_eq!(persisted.providers[0].models.len(), 2);
        match &persisted.providers[0].models[1] {
            ModelEntryConfig::Embedding {
                name,
                display_name,
                enabled,
                ..
            } => {
                assert_eq!(name, "bge-m3-custom");
                assert_eq!(display_name, "BGE M3 Custom");
                assert!(*enabled);
            }
            other => panic!("期待手动添加为向量模型，实际: {other:?}"),
        }

        // 2. 重命名提供商弹窗：空名称拦截，Enter 键直接提交后保留原 id "openai"
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.open_rename_provider_dialog("openai".to_string(), window, cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(window.has_active_dialog(cx));
            clear_focused_input(window, "models-rename-provider-name", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.click("models-rename-provider-ok", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.has_active_dialog(cx), "空名称时不得关闭重命名弹窗");
            assert!(window.find("models-rename-provider-error").visible());
            window.click("models-rename-provider-name", cx);
            window.input("OpenAI Enterprise", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.press("enter", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        let persisted = read_persisted_model_config(&state);
        assert_eq!(persisted.providers[0].id, "openai");
        assert_eq!(persisted.providers[0].name, "OpenAI Enterprise");

        // 3. 当 >=4 家提供商且侧栏存在筛选关键词时，添加新提供商应自动清空筛选词使其可见
        cx.update_window(handle, |_, window, cx| {
            window.click("models-provider-filter", cx);
            window.input("zzzz", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(view.read(cx).models.provider_filter, "zzzz");
            window.click("models-add-provider", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("models-add-provider-preset-zhipu", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("models-add-provider-ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(view.read(cx).models.provider_filter, "");
            assert!(window.find("model-provider-row-zhipu").visible());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn edit_model_dialog_unchecking_reasoning_resets_effort_to_none_and_persists(
        cx: &mut TestAppContext,
    ) {
        let chat_model = ModelEntryConfig::Chat {
            name: "deepseek-reasoner".to_string(),
            display_name: "DeepSeek Reasoner".to_string(),
            enabled: true,
            config: ChatModelConfig {
                temperature: Some(0.4),
                max_tokens: Some(2048),
                top_p: None,
                reasoning_effort: "medium".to_string(),
                context_length: 0,
                capabilities: vec![ChatCapability::Reasoning, ChatCapability::Tools],
            },
        };
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![ProviderConfig {
                id: "deepseek".to_string(),
                name: "DeepSeek".to_string(),
                protocol: ProviderProtocol::OpenAiCompatible,
                base_url: "https://api.deepseek.com/v1".to_string(),
                api_key: "sk-ds".to_string(),
                enabled: true,
                models: vec![chat_model],
            }],
        };

        let (_dir, handle, view, state) = open_dialogs_test_window(cx, initial);

        cx.update_window(handle, |_, window, cx| {
            window.click("model-edit-deepseek-deepseek-reasoner", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.has_active_dialog(cx));
            assert_ne!(
                window.find("models-edit-model-reasoning-effort").disabled(),
                Some(true)
            );
            // 取消勾选深度思考：必须立即把思考档位复位为 none 并禁用选择器
            window.click("models-edit-cap-reasoning", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let effort_select = window.find("models-edit-model-reasoning-effort");
            assert_eq!(effort_select.disabled(), Some(true));
            let expected_none = tr(&state, "settings.models.efforts.none");
            assert_eq!(effort_select.value(), Some(expected_none.as_str()));
            assert!(window.find("models-edit-model-reasoning-hint").visible());

            window.click("models-edit-model-ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        let persisted = read_persisted_model_config(&state);
        match &persisted.providers[0].models[0] {
            ModelEntryConfig::Chat { config, .. } => {
                assert_eq!(config.reasoning_effort, "none");
                assert!(!config.capabilities.contains(&ChatCapability::Reasoning));
                assert_eq!(config.capabilities, vec![ChatCapability::Tools]);
            }
            other => panic!("期待保留 Chat 模型条目，实际: {other:?}"),
        }
    }

    #[test]
    fn fetch_models_dialog_ollama_metadata_sync_mode_when_all_existing() {
        let existing_chat = ModelEntryConfig::Chat {
            name: "qwen3:8b".to_string(),
            display_name: "Qwen3 8B".to_string(),
            enabled: false,
            config: ChatModelConfig {
                temperature: Some(0.2),
                reasoning_effort: "low".to_string(),
                context_length: 0,
                capabilities: vec![ChatCapability::Tools],
                ..Default::default()
            },
        };
        let existing_emb = ModelEntryConfig::Embedding {
            name: "bge-m3:latest".to_string(),
            display_name: String::new(),
            enabled: true,
            config: EmbeddingModelConfig {
                context_length: 8192,
                dimensions: None,
                ..Default::default()
            },
        };

        // (a) Ollama 全部模型已添加，但探测到新的 context_length / dimensions -> 允许确认并进入仅同步元数据模式
        let mut ollama_updated = FetchModelsDialogModel::new(
            ProviderProtocol::Ollama,
            &[existing_chat.clone(), existing_emb.clone()],
        );
        ollama_updated.set_loaded(vec![
            DiscoveredModel {
                name: "bge-m3:latest".to_string(),
                suggested_kind: DiscoveredModelKind::Embedding,
                context_length: Some(8192),
                dimensions: Some(1024),
                chat_capabilities: Vec::new(),
            },
            DiscoveredModel {
                name: "qwen3:8b".to_string(),
                suggested_kind: DiscoveredModelKind::Chat,
                context_length: Some(32768),
                dimensions: Some(4096),
                chat_capabilities: vec![ChatCapability::Reasoning, ChatCapability::Tools],
            },
        ]);
        assert!(ollama_updated.has_metadata_updates());
        assert!(ollama_updated.can_confirm());
        assert!(ollama_updated.is_sync_metadata_only());

        let (added, meta_updates) = ollama_updated.build_commit_payload();
        assert!(added.is_empty());
        assert_eq!(meta_updates.len(), 2);

        let mut cfg = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![ProviderConfig {
                id: "ollama".to_string(),
                name: "Ollama".to_string(),
                protocol: ProviderProtocol::Ollama,
                base_url: "http://localhost:11434".to_string(),
                api_key: String::new(),
                enabled: true,
                models: vec![existing_chat.clone(), existing_emb.clone()],
            }],
        };
        assert!(apply_upsert_models(&mut cfg, "ollama", added, meta_updates));
        match &cfg.providers[0].models[0] {
            ModelEntryConfig::Chat {
                display_name,
                enabled,
                config,
                ..
            } => {
                assert_eq!(display_name, "Qwen3 8B");
                assert!(!enabled);
                assert_eq!(config.temperature, Some(0.2));
                assert_eq!(config.reasoning_effort, "low");
                assert_eq!(config.capabilities, vec![ChatCapability::Tools]);
                assert_eq!(config.context_length, 32768);
            }
            other => panic!("期待 Chat 模型，实际: {other:?}"),
        }
        match &cfg.providers[0].models[1] {
            ModelEntryConfig::Embedding { config, .. } => {
                assert_eq!(config.context_length, 8192);
                assert_eq!(config.dimensions, Some(1024));
            }
            other => panic!("期待 Embedding 模型，实际: {other:?}"),
        }

        // (b) Ollama 元数据与现存完全一致（含 Chat 即使探测返回 dimensions 也不触发维度更新）-> can_confirm() == false
        let existing_chat_synced = ModelEntryConfig::Chat {
            name: "qwen3:8b".to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig {
                context_length: 32768,
                ..Default::default()
            },
        };
        let existing_emb_synced = ModelEntryConfig::Embedding {
            name: "bge-m3:latest".to_string(),
            display_name: String::new(),
            enabled: true,
            config: EmbeddingModelConfig {
                context_length: 8192,
                dimensions: Some(1024),
                ..Default::default()
            },
        };
        let mut ollama_same = FetchModelsDialogModel::new(
            ProviderProtocol::Ollama,
            &[existing_chat_synced.clone(), existing_emb_synced.clone()],
        );
        ollama_same.set_loaded(vec![
            DiscoveredModel {
                name: "bge-m3:latest".to_string(),
                suggested_kind: DiscoveredModelKind::Embedding,
                context_length: Some(8192),
                dimensions: Some(1024),
                chat_capabilities: Vec::new(),
            },
            DiscoveredModel {
                name: "qwen3:8b".to_string(),
                suggested_kind: DiscoveredModelKind::Chat,
                context_length: Some(32768),
                dimensions: Some(4096),
                chat_capabilities: Vec::new(),
            },
        ]);
        assert!(!ollama_same.has_metadata_updates());
        assert!(!ollama_same.can_confirm());
        assert!(!ollama_same.is_sync_metadata_only());

        // (c) OpenAI 兼容协议下即使全部已添加且携带元数据字段，也不允许仅同步元数据
        let mut openai_all_added = FetchModelsDialogModel::new(
            ProviderProtocol::OpenAiCompatible,
            &[existing_chat, existing_emb],
        );
        openai_all_added.set_loaded(vec![DiscoveredModel {
            name: "qwen3:8b".to_string(),
            suggested_kind: DiscoveredModelKind::Chat,
            context_length: Some(32768),
            dimensions: None,
            chat_capabilities: vec![ChatCapability::Tools],
        }]);
        assert!(!openai_all_added.has_metadata_updates());
        assert!(!openai_all_added.can_confirm());
        assert!(!openai_all_added.is_sync_metadata_only());
    }

    #[gpui_kit::test]
    fn fetch_models_dialog_ollama_enables_sync_metadata_when_all_models_added(
        cx: &mut TestAppContext,
    ) {
        let port = runtime::block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("绑定本地 Mock Ollama 端口失败");
            let addr = listener.local_addr().unwrap();
            runtime::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    runtime::spawn(async move {
                        let req = read_http_request(&mut stream).await;
                        let first_line = req.lines().next().unwrap_or("");
                        let body = if first_line.starts_with("GET /api/tags") {
                            r#"{"models":[{"name":"qwen3:8b","modified_at":"2026-12-16T00:00:00Z","size":100},{"name":"bge-m3:latest","modified_at":"2026-12-16T00:00:00Z","size":50}]}"#
                        } else if req.contains("bge-m3:latest") {
                            r#"{"capabilities":["embedding"],"model_info":{"bert.context_length":8192,"bert.embedding_length":1024}}"#
                        } else {
                            r#"{"capabilities":["completion","tools","thinking"],"model_info":{"qwen3.context_length":40960}}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            addr.port()
        });

        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![ProviderConfig {
                id: "ollama".to_string(),
                name: "Ollama".to_string(),
                protocol: ProviderProtocol::Ollama,
                base_url: format!("http://127.0.0.1:{port}"),
                api_key: String::new(),
                enabled: true,
                models: vec![
                    ModelEntryConfig::Chat {
                        name: "qwen3:8b".to_string(),
                        display_name: "Qwen3 8B".to_string(),
                        enabled: true,
                        config: ChatModelConfig {
                            context_length: 0,
                            ..Default::default()
                        },
                    },
                    ModelEntryConfig::Embedding {
                        name: "bge-m3:latest".to_string(),
                        display_name: String::new(),
                        enabled: true,
                        config: EmbeddingModelConfig {
                            context_length: 0,
                            dimensions: None,
                            ..Default::default()
                        },
                    },
                ],
            }],
        };

        let (_dir, handle, view, state) = open_dialogs_test_window(cx, initial);

        cx.update_window(handle, |_, window, cx| {
            window.click("models-fetch-remote", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(10), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                if let Some(err) = window.try_find("models-fetch-error") {
                    panic!("拉取 Ollama 远端模型意外失败: {:?}", err.label());
                }
                window.try_find("models-fetch-check-qwen3:8b").is_some()
            })
            .unwrap_or(false)
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let ok_btn = window.find("models-fetch-ok");
            assert_ne!(
                ok_btn.disabled(),
                Some(true),
                "全部模型已添加但有新 Ollama 元数据时确认按钮必须启用"
            );
            let expected_sync = tr(&state, "settings.models.dialogs.fetchModels.syncMetadata");
            assert_eq!(ok_btn.label(), Some(expected_sync.as_str()));
            window.click("models-fetch-ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        let persisted = read_persisted_model_config(&state);
        match &persisted.providers[0].models[0] {
            ModelEntryConfig::Chat { config, .. } => {
                assert_eq!(config.context_length, 40960);
            }
            other => panic!("期待 Chat 模型，实际: {other:?}"),
        }
        match &persisted.providers[0].models[1] {
            ModelEntryConfig::Embedding { config, .. } => {
                assert_eq!(config.context_length, 8192);
                assert_eq!(config.dimensions, Some(1024));
            }
            other => panic!("期待 Embedding 模型，实际: {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn delete_selected_provider_clears_model_filters_on_fallback(cx: &mut TestAppContext) {
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![
                ProviderConfig {
                    id: "openai".to_string(),
                    name: "OpenAI".to_string(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "https://api.openai.com/v1".to_string(),
                    api_key: "sk-openai".to_string(),
                    enabled: true,
                    models: vec![ModelEntryConfig::chat("gpt-4o")],
                },
                ProviderConfig {
                    id: "deepseek".to_string(),
                    name: "DeepSeek".to_string(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "https://api.deepseek.com/v1".to_string(),
                    api_key: "sk-ds".to_string(),
                    enabled: true,
                    models: vec![ModelEntryConfig::embedding("deepseek-embed")],
                },
            ],
        };

        let (_dir, handle, view, _state) = open_dialogs_test_window(cx, initial);

        cx.update_window(handle, |_, window, cx| {
            window.click("models-model-filter", cx);
            window.input("gpt", cx);
            window.within("models-kind-filter").click(1usize, cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(view.read(cx).models.model_filter, "gpt");
            assert_eq!(
                view.read(cx).models.model_kind_filter,
                ModelKindFilter::Chat
            );
            view.update(cx, |shell, cx| {
                shell.open_delete_provider_dialog("openai".to_string(), window, cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
            window.click("ok", cx);
        })
        .unwrap();

        wait_until(cx, Duration::from_secs(3), |cx| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                !window.has_active_dialog(cx) && !view.read(cx).models.persist_queue.is_busy()
            })
            .unwrap_or(false)
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let models = &view.read(cx).models;
            assert_eq!(models.selected_provider_id.as_deref(), Some("deepseek"));
            assert_eq!(models.model_filter, "");
            assert_eq!(models.model_kind_filter, ModelKindFilter::All);
            assert_eq!(window.find("models-model-filter").value(), Some(""));
            assert!(window.find("model-row-deepseek-deepseek-embed").visible());
        })
        .unwrap();
    }
}
