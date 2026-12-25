//! 模型管理页聚焦弹窗流程：两级添加提供商、远端模型拉取（含推荐模型兜底）、手动添加模型、重命名与删除确认。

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
use gpui_kit::component::select::SelectItem;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, AnyElement, App, AppContext as _, Context, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, WeakEntity,
    Window, div, rems,
};
use hare_core::core::model::{
    AnthropicAuthMode, ChatModelConfig, DiscoveredModel, DiscoveredModelKind, EmbeddingModelConfig,
    FetchModelsError, ModelEntryConfig, PlanPreset, ProviderProtocol, VendorPreset,
    builtin_vendors, find_vendor, is_embedding_model_id,
};
use hare_core::runtime;
use hare_core::state::app_state::AppState;
use url::Url;

use super::super::shell::SettingsShell;
use super::render::protocol_label_key;
use super::{AddProviderSubmission, ModelKindFilter, find_plan_for_provider, tr};

/// 「添加提供商」弹窗中所选来源：内置 14 家厂商预设或 3 种自定义协议服务。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddProviderSource {
    /// 选中内置厂商预设之一。
    Vendor(&'static VendorPreset),
    /// 自定义 OpenAI 兼容端点。
    CustomOpenAi,
    /// 自定义 Anthropic 原生端点。
    CustomAnthropic,
    /// 自定义 Ollama 端点。
    CustomOllama,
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
    /// 服务端点不开放 `/models`（HTTP 404/405），降级展示官方推荐模型或引导手动添加。
    SuggestedFallback,
}

/// 弹窗初始化时已纳管模型的元数据快照，用于判断 Ollama 拉取是否带来可同步的元数据更新。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExistingModelMeta {
    /// 已存储的模型条目是否为 Embedding。
    is_embedding: bool,
    /// 已存储的最大上下文长度（`0` 表示尚未获取）。
    context_length: u32,
    /// 已存储的向量维度。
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

/// 「获取模型」弹窗的可单测纯状态模型：负责搜索/角色筛选、已有模型保护、推荐兜底与 Ollama 元数据同步判断。
#[derive(Debug, Clone)]
struct FetchModelsDialogModel {
    /// 当前异步加载阶段。
    phase: FetchModelsPhase,
    /// 提供商接入协议（仅 `ProviderProtocol::Ollama` 支持将 `/api/show` 元数据同步回已有模型）。
    protocol: ProviderProtocol,
    /// 提供商配置中已纳管的模型原始 ID 及其元数据快照（只读保护，不可反选删除）。
    existing_models: HashMap<String, ExistingModelMeta>,
    /// 远端探测或官方推荐模型列表。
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

    /// 将状态切换为加载中并清空旧结果与临时勾选项。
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

    /// 命中 `FetchModelsError::ListingUnsupported` 时切换为官方推荐模型兜底列表（不覆写已存在模型）。
    fn set_listing_unsupported(&mut self, suggested_models: &[&str]) {
        self.phase = FetchModelsPhase::SuggestedFallback;
        let mut seen = HashSet::new();
        self.discovered = suggested_models
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && seen.insert(*s))
            .map(|name| DiscoveredModel {
                name: name.to_string(),
                suggested_kind: if is_embedding_model_id(name) {
                    DiscoveredModelKind::Embedding
                } else {
                    DiscoveredModelKind::Chat
                },
                context_length: None,
                dimensions: None,
                chat_capabilities: Vec::new(),
            })
            .collect();
        self.selected_names.clear();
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

    /// 切换指定模型的待新增勾选状态；已存在模型受保护并忽略任何修改。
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

    /// 按当前搜索词与角色筛选返回可见的模型引用列表。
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

    /// 全选当前筛选结果中尚未添加的新模型。
    fn select_all_filtered(&mut self) {
        let to_add: Vec<String> = self
            .filtered_items()
            .into_iter()
            .filter(|item| !self.existing_models.contains_key(&item.name))
            .map(|item| item.name.clone())
            .collect();
        self.selected_names.extend(to_add);
    }

    /// 取消全选当前筛选结果中的待新增模型。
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

    /// 返回当前筛选结果中可新勾选的条目总数与其中已勾选数。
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

    /// 返回用户本次新勾选待添加的模型总数。
    fn selected_count(&self) -> usize {
        self.selected_names.len()
    }

    /// 判断是否存在可写回已有 Ollama 模型的 `/api/show` 元数据更新。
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

    /// 当前是否允许提交：在 `Loaded` 或 `SuggestedFallback` 阶段且有勾选项，或存在可同步 Ollama 元数据时返回 `true`。
    fn can_confirm(&self) -> bool {
        match self.phase {
            FetchModelsPhase::Loaded => {
                !self.selected_names.is_empty() || self.has_metadata_updates()
            }
            FetchModelsPhase::SuggestedFallback => !self.selected_names.is_empty(),
            FetchModelsPhase::Loading | FetchModelsPhase::Failed(_) => false,
        }
    }

    /// 生成提交到 `models_upsert_models` 的新增模型条目与已有模型的 Ollama 元数据更新摘要。
    fn build_commit_payload(&self) -> (Vec<ModelEntryConfig>, Vec<DiscoveredModel>) {
        let mut added = Vec::new();
        let mut meta_updates = Vec::new();
        for item in &self.discovered {
            if self.existing_models.contains_key(&item.name) {
                if self.phase == FetchModelsPhase::Loaded {
                    meta_updates.push(item.clone());
                }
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

/// 弹窗与抽屉复用的泛型静态单选下拉条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StaticSelectOption<T: Clone + PartialEq + 'static> {
    /// 选项绑定的强类型值。
    pub(super) value: T,
    /// 本地化显示标签。
    pub(super) label: SharedString,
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
pub(super) enum DialogModelKind {
    /// 对话生成模型分支。
    Chat,
    /// 向量嵌入模型分支。
    Embedding,
}

/// 自定义模式可选通信协议顺序。
const CUSTOM_PROTOCOLS: [ProviderProtocol; 3] = [
    ProviderProtocol::OpenAiCompatible,
    ProviderProtocol::Anthropic,
    ProviderProtocol::Ollama,
];

/// Anthropic 鉴权模式顺序。
const DIALOG_ANTHROPIC_AUTHS: [AnthropicAuthMode; 2] =
    [AnthropicAuthMode::XApiKey, AnthropicAuthMode::Bearer];

/// 两级「添加提供商」弹窗内容视图实体：厂商芯片 → 套餐卡片 → 协议与鉴权 → 实例名 / Base URL / 选填 API Key。
struct AddProviderDialogView {
    /// 应用内核状态（读取翻译文本）。
    state: Arc<AppState>,
    /// 当前选中的厂商预设或自定义协议。
    source: AddProviderSource,
    /// 当 `source` 为 `Vendor` 时当前选中的套餐预设；自定义模式为 `None`。
    plan: Option<&'static PlanPreset>,
    /// 当前通信协议。
    protocol: ProviderProtocol,
    /// 当前 Anthropic 鉴权头模式（`protocol == Anthropic` 时生效）。
    anthropic_auth: AnthropicAuthMode,
    /// 显示名称输入框实体。
    name_input: Entity<InputState>,
    /// 服务根地址输入框实体。
    base_url_input: Entity<InputState>,
    /// 可选 API Key 输入框实体（默认掩码，Ollama 隐藏）。
    api_key_input: Entity<InputState>,
    /// 提交校验失败时的行内错误文案。
    error_message: Option<String>,
    /// 输入事件订阅句柄。
    _subscriptions: Vec<Subscription>,
}

impl AddProviderDialogView {
    /// 构建两级「添加提供商」弹窗交互状态并初始化预设/自定义字段。
    fn new(
        state: Arc<AppState>,
        initial_vendor: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_source = initial_vendor
            .and_then(find_vendor)
            .map(AddProviderSource::Vendor)
            .unwrap_or(AddProviderSource::CustomOpenAi);
        let (initial_plan, initial_name, initial_protocol, initial_auth, initial_url, key_hint) =
            match initial_source {
                AddProviderSource::Vendor(vendor) => {
                    let plan = &vendor.plans[0];
                    let ep = &plan.endpoints[0];
                    (
                        Some(plan),
                        default_instance_name(&state, vendor, plan),
                        ep.protocol,
                        ep.anthropic_auth,
                        ep.base_url.to_string(),
                        plan.key_hint,
                    )
                }
                AddProviderSource::CustomOpenAi => (
                    None,
                    String::new(),
                    ProviderProtocol::OpenAiCompatible,
                    AnthropicAuthMode::XApiKey,
                    String::new(),
                    "",
                ),
                AddProviderSource::CustomAnthropic => (
                    None,
                    String::new(),
                    ProviderProtocol::Anthropic,
                    AnthropicAuthMode::XApiKey,
                    String::new(),
                    "",
                ),
                AddProviderSource::CustomOllama => (
                    None,
                    String::new(),
                    ProviderProtocol::Ollama,
                    AnthropicAuthMode::XApiKey,
                    String::new(),
                    "",
                ),
            };

        let name_placeholder = tr(
            &state,
            "settings.models.dialogs.addProvider.namePlaceholder",
        );
        let url_placeholder = add_provider_url_placeholder(&state, initial_protocol);
        let api_key_placeholder = resolve_api_key_placeholder(&state, key_hint);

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
        let api_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(api_key_placeholder)
                .masked(true)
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
            plan: initial_plan,
            protocol: initial_protocol,
            anthropic_auth: initial_auth,
            name_input,
            base_url_input,
            api_key_input,
            error_message: None,
            _subscriptions: vec![name_sub, url_sub],
        }
    }

    /// 切换顶层厂商预设或自定义入口，联动更新套餐、默认协议/鉴权、名称、地址与 Key 提示。
    fn select_source(
        &mut self,
        next_source: AddProviderSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_vendor = matches!(self.source, AddProviderSource::Vendor(_));
        let source_changed = self.source != next_source;
        self.source = next_source;
        self.error_message = None;
        if source_changed {
            self.api_key_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }

        match next_source {
            AddProviderSource::Vendor(vendor) => {
                let plan = &vendor.plans[0];
                self.apply_vendor_plan(vendor, plan, window, cx);
            }
            AddProviderSource::CustomOpenAi
            | AddProviderSource::CustomAnthropic
            | AddProviderSource::CustomOllama => {
                self.plan = None;
                self.protocol = match next_source {
                    AddProviderSource::CustomOpenAi => ProviderProtocol::OpenAiCompatible,
                    AddProviderSource::CustomAnthropic => ProviderProtocol::Anthropic,
                    AddProviderSource::CustomOllama => ProviderProtocol::Ollama,
                    AddProviderSource::Vendor(_) => unreachable!(),
                };
                self.anthropic_auth = AnthropicAuthMode::XApiKey;
                if was_vendor {
                    self.name_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    self.base_url_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                }
                let url_ph = add_provider_url_placeholder(&self.state, self.protocol);
                let key_ph = resolve_api_key_placeholder(&self.state, "");
                self.base_url_input
                    .update(cx, |input, cx| input.set_placeholder(url_ph, window, cx));
                self.api_key_input
                    .update(cx, |input, cx| input.set_placeholder(key_ph, window, cx));
            }
        }
        cx.notify();
        window.refresh();
    }

    /// 在当前多套餐厂商内切换套餐卡片，同步实例名、默认端点协议、鉴权模式、Base URL 与 Key 提示。
    fn select_plan(
        &mut self,
        vendor: &'static VendorPreset,
        plan: &'static PlanPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error_message = None;
        self.apply_vendor_plan(vendor, plan, window, cx);
        cx.notify();
        window.refresh();
    }

    /// 内部公共联动：将指定 `(vendor, plan)` 的默认端点写入各控件状态。
    fn apply_vendor_plan(
        &mut self,
        vendor: &'static VendorPreset,
        plan: &'static PlanPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.plan = Some(plan);
        let ep = &plan.endpoints[0];
        self.protocol = ep.protocol;
        self.anthropic_auth = ep.anthropic_auth;
        let instance_name = default_instance_name(&self.state, vendor, plan);
        let default_url = ep.base_url.to_string();
        let url_ph = ep.base_url.to_string();
        let key_ph = resolve_api_key_placeholder(&self.state, plan.key_hint);
        self.name_input
            .update(cx, |input, cx| input.set_value(instance_name, window, cx));
        self.base_url_input
            .update(cx, |input, cx| input.set_value(default_url, window, cx));
        self.base_url_input
            .update(cx, |input, cx| input.set_placeholder(url_ph, window, cx));
        self.api_key_input
            .update(cx, |input, cx| input.set_placeholder(key_ph, window, cx));
    }

    /// 切换通信协议：在厂商套餐下切至对应 `ProtocolEndpoint` 并联动 URL 与 `anthropic_auth`；自定义下自由切换。
    fn select_protocol(
        &mut self,
        protocol: ProviderProtocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.protocol == protocol {
            return;
        }
        match self.source {
            AddProviderSource::Vendor(_) => {
                let Some(ep) = self
                    .plan
                    .and_then(|plan| plan.endpoints.iter().find(|ep| ep.protocol == protocol))
                else {
                    return;
                };
                self.protocol = ep.protocol;
                self.anthropic_auth = ep.anthropic_auth;
                let url = ep.base_url.to_string();
                self.base_url_input
                    .update(cx, |input, cx| input.set_value(url.clone(), window, cx));
                self.base_url_input
                    .update(cx, |input, cx| input.set_placeholder(url, window, cx));
            }
            AddProviderSource::CustomOpenAi
            | AddProviderSource::CustomAnthropic
            | AddProviderSource::CustomOllama => {
                self.protocol = protocol;
                self.source = match protocol {
                    ProviderProtocol::OpenAiCompatible => AddProviderSource::CustomOpenAi,
                    ProviderProtocol::Anthropic => AddProviderSource::CustomAnthropic,
                    ProviderProtocol::Ollama => AddProviderSource::CustomOllama,
                };
                let url_ph = add_provider_url_placeholder(&self.state, protocol);
                self.base_url_input
                    .update(cx, |input, cx| input.set_placeholder(url_ph, window, cx));
            }
        }
        cx.notify();
    }

    /// 校验当前输入并返回可直接用于创建的 `AddProviderSubmission`；校验失败时写入行内错误并返回 `None`。
    fn try_validate_submission(&mut self, cx: &mut Context<Self>) -> Option<AddProviderSubmission> {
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
        let api_key = if self.protocol == ProviderProtocol::Ollama {
            String::new()
        } else {
            self.api_key_input.read(cx).value().trim().to_string()
        };
        let preset_id = match self.source {
            AddProviderSource::Vendor(vendor) => Some(vendor.id.to_string()),
            _ => None,
        };
        let plan_id = self.plan.map(|p| p.id.to_string());
        Some(AddProviderSubmission {
            preset_id,
            plan_id,
            name,
            protocol: self.protocol,
            base_url,
            api_key,
            anthropic_auth: self.anthropic_auth,
        })
    }
}

impl Render for AddProviderDialogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let radius = cx.theme().radius;
        let mono = cx.theme().mono_font_family.clone();

        // 1. 厂商芯片网格（14 家内置厂商 + 3 个自定义入口）
        let mut vendor_grid = h_flex().w_full().flex_wrap().gap_1p5();
        for vendor in builtin_vendors() {
            let selected = self.source == AddProviderSource::Vendor(vendor);
            vendor_grid = vendor_grid.child(
                Button::new(format!("models-add-vendor-{}", vendor.id))
                    .label(tr(&self.state, vendor.name_key))
                    .outline()
                    .xsmall()
                    .selected(selected)
                    .toggled(selected)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_source(AddProviderSource::Vendor(vendor), window, cx);
                    })),
            );
        }
        for (id, source, label_key) in [
            (
                "models-add-custom-openai",
                AddProviderSource::CustomOpenAi,
                "settings.models.dialogs.addProvider.customOpenAi",
            ),
            (
                "models-add-custom-anthropic",
                AddProviderSource::CustomAnthropic,
                "settings.models.dialogs.addProvider.customAnthropic",
            ),
            (
                "models-add-custom-ollama",
                AddProviderSource::CustomOllama,
                "settings.models.dialogs.addProvider.customOllama",
            ),
        ] {
            let selected = self.source == source;
            vendor_grid = vendor_grid.child(
                Button::new(id)
                    .label(tr(&self.state, label_key))
                    .outline()
                    .xsmall()
                    .selected(selected)
                    .toggled(selected)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_source(source, window, cx);
                    })),
            );
        }

        // 2. 多套餐厂商的套餐卡片区
        let plan_section = match self.source {
            AddProviderSource::Vendor(vendor) if vendor.plans.len() > 1 => {
                let mut cards = h_flex().w_full().flex_wrap().gap_2();
                for plan in vendor.plans {
                    let is_active = self.plan.is_some_and(|cur| cur.id == plan.id);
                    let plan_name = tr(&self.state, plan.name_key);
                    let badge =
                        (!plan.badge_key.is_empty()).then(|| tr(&self.state, plan.badge_key));
                    let key_hint = (!plan.key_hint.is_empty()).then_some(plan.key_hint);
                    let card_border = if is_active {
                        cx.theme().primary
                    } else {
                        border
                    };
                    let card_bg = if is_active {
                        cx.theme().secondary
                    } else {
                        cx.theme().transparent
                    };
                    cards = cards.child(
                        v_flex()
                            .id(format!("models-add-plan-{}", plan.id))
                            .aria_label(plan_name.clone())
                            .flex_1()
                            .min_w(rems(9.))
                            .px_3()
                            .py_2()
                            .gap_1()
                            .rounded(radius)
                            .border_1()
                            .border_color(card_border)
                            .bg(card_bg)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_plan(vendor, plan, window, cx);
                            }))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(cx.theme().foreground)
                                            .child(plan_name),
                                    )
                                    .when_some(badge, |this, b| {
                                        this.child(Tag::secondary().outline().xsmall().child(b))
                                    }),
                            )
                            .when_some(key_hint, |this, hint| {
                                this.child(
                                    div()
                                        .font_family(mono.clone())
                                        .text_xs()
                                        .text_color(muted)
                                        .child(hint),
                                )
                            })
                            .test_support(),
                    );
                }
                Some(dialog_field_block(
                    tr(&self.state, "settings.models.dialogs.addProvider.planLabel").into(),
                    cards.into_any_element(),
                    None,
                    cx,
                ))
            }
            _ => None,
        };

        // 3. 协议分段切换 + Anthropic 鉴权模式
        let supported_protocols: Vec<ProviderProtocol> = match (self.source, self.plan) {
            (AddProviderSource::Vendor(_), Some(plan)) => {
                plan.endpoints.iter().map(|ep| ep.protocol).collect()
            }
            _ => CUSTOM_PROTOCOLS.to_vec(),
        };
        let protocol_control: AnyElement = if supported_protocols.len() > 1 {
            let selected_ix = supported_protocols
                .iter()
                .position(|p| *p == self.protocol)
                .unwrap_or(0);
            let protocols_for_click = supported_protocols.clone();
            TabBar::new("models-add-protocol")
                .segmented()
                .small()
                .selected_index(selected_ix)
                .children(
                    supported_protocols
                        .iter()
                        .map(|p| Tab::new().label(tr(&self.state, protocol_label_key(*p)))),
                )
                .on_click(cx.listener(move |this, ix: &usize, window, cx| {
                    if let Some(&protocol) = protocols_for_click.get(*ix) {
                        this.select_protocol(protocol, window, cx);
                    }
                }))
                .into_any_element()
        } else {
            h_flex()
                .items_center()
                .child(
                    Tag::secondary()
                        .outline()
                        .small()
                        .child(tr(&self.state, protocol_label_key(self.protocol))),
                )
                .into_any_element()
        };

        let anthropic_auth_block = (self.protocol == ProviderProtocol::Anthropic).then(|| {
            let auth_ix = DIALOG_ANTHROPIC_AUTHS
                .iter()
                .position(|m| *m == self.anthropic_auth)
                .unwrap_or(0);
            let auth_tabs = TabBar::new("models-add-anthropic-auth")
                .segmented()
                .small()
                .selected_index(auth_ix)
                .children([
                    Tab::new().label(tr(&self.state, "settings.models.anthropicAuth.xApiKey")),
                    Tab::new().label(tr(&self.state, "settings.models.anthropicAuth.bearer")),
                ])
                .on_click(cx.listener(|this, ix: &usize, _, cx| {
                    if let Some(&auth) = DIALOG_ANTHROPIC_AUTHS.get(*ix) {
                        this.anthropic_auth = auth;
                        cx.notify();
                    }
                }));
            dialog_field_block(
                tr(&self.state, "settings.models.anthropicAuth.label").into(),
                auth_tabs.into_any_element(),
                None,
                cx,
            )
        });

        let url_label = match self.protocol {
            ProviderProtocol::Ollama => {
                tr(&self.state, "settings.models.connection.ollamaUrlLabel")
            }
            _ => tr(
                &self.state,
                "settings.models.dialogs.addProvider.baseUrlLabel",
            ),
        };
        let api_key_block = (self.protocol != ProviderProtocol::Ollama).then(|| {
            dialog_field_block(
                tr(
                    &self.state,
                    "settings.models.dialogs.addProvider.apiKeyLabel",
                )
                .into(),
                Input::new(&self.api_key_input)
                    .id("models-add-provider-api-key")
                    .small()
                    .cleanable(true)
                    .mask_toggle()
                    .into_any_element(),
                None,
                cx,
            )
        });

        v_flex()
            .w_full()
            .gap_3()
            .child(dialog_field_block(
                tr(
                    &self.state,
                    "settings.models.dialogs.addProvider.presetsLabel",
                )
                .into(),
                vendor_grid.into_any_element(),
                None,
                cx,
            ))
            .children(plan_section)
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .items_start()
                    .gap_3()
                    .child(dialog_field_block(
                        tr(
                            &self.state,
                            "settings.models.dialogs.addProvider.protocolLabel",
                        )
                        .into(),
                        protocol_control,
                        None,
                        cx,
                    ))
                    .children(anthropic_auth_block),
            )
            .child(dialog_field_block(
                tr(&self.state, "settings.models.dialogs.addProvider.nameLabel").into(),
                Input::new(&self.name_input)
                    .id("models-add-provider-name")
                    .small()
                    .into_any_element(),
                None,
                cx,
            ))
            .child(dialog_field_block(
                url_label.into(),
                Input::new(&self.base_url_input)
                    .id("models-add-provider-url")
                    .small()
                    .into_any_element(),
                None,
                cx,
            ))
            .children(api_key_block)
            .children(dialog_error_banner(
                "models-add-provider-error",
                self.error_message.as_deref(),
                cx,
            ))
    }
}

/// 「获取模型」弹窗视图实体，承载远端拉取生命周期、`ListingUnsupported` 推荐兜底与多选交互。
struct FetchModelsDialogView {
    /// 应用内核状态（读取翻译与 `ModelManager`）。
    state: Arc<AppState>,
    /// 宿主视图弱引用（供重试与「改为手动添加…」切换）。
    shell: WeakEntity<SettingsShell>,
    /// 目标提供商实例 ID。
    provider_id: String,
    /// 最近一次发起探测使用的凭据快照 `(protocol, base_url, api_key, anthropic_auth)`。
    last_credentials: (ProviderProtocol, String, String, AnthropicAuthMode),
    /// 关联套餐预设的官方推荐兜底模型列表（命中 `ListingUnsupported` 时展示）。
    suggested_models: &'static [&'static str],
    /// 单调递增探测请求序号，丢弃过时异步响应。
    fetch_revision: u64,
    /// 纯弹窗状态模型（过滤、已有保护、推荐兜底、勾选统计）。
    model: FetchModelsDialogModel,
    /// 弹窗内模型名称搜索输入框实体。
    search_input: Entity<InputState>,
    /// 输入框事件订阅句柄。
    _subscriptions: Vec<Subscription>,
}

impl FetchModelsDialogView {
    /// 创建「获取模型」弹窗视图实体。
    #[allow(clippy::too_many_arguments)]
    fn new(
        state: Arc<AppState>,
        shell: WeakEntity<SettingsShell>,
        provider_id: String,
        initial_credentials: (ProviderProtocol, String, String, AnthropicAuthMode),
        suggested_models: &'static [&'static str],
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
            suggested_models,
            fetch_revision: 0,
            model: FetchModelsDialogModel::new(protocol, existing_models),
            search_input,
            _subscriptions: vec![search_sub],
        }
    }

    /// 发起远端模型列表异步探测。
    fn start_fetch_with_credentials(
        &mut self,
        credentials: (ProviderProtocol, String, String, AnthropicAuthMode),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.last_credentials = credentials.clone();
        let (protocol, base_url, api_key, anthropic_auth) = credentials;
        self.fetch_revision = self.fetch_revision.wrapping_add(1);
        let request_id = self.fetch_revision;
        self.model.set_loading();
        cx.notify();
        window.refresh();

        let model_manager = self.state.get_model_manager();
        let (sender, receiver) = oneshot::channel();
        runtime::spawn(async move {
            let result = model_manager
                .fetch_remote_models(protocol, &base_url, &api_key, anthropic_auth)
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
                    Ok(Err(FetchModelsError::ListingUnsupported)) => {
                        let suggested = this.suggested_models;
                        this.model.set_listing_unsupported(suggested);
                    }
                    Ok(Err(FetchModelsError::Failed(error))) => this.model.set_failed(error),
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

    /// 渲染模型勾选列表（`Loaded` 与 `SuggestedFallback` 共用）。
    fn render_selectable_list(&self, is_recommended: bool, cx: &mut Context<Self>) -> AnyElement {
        let filtered = self.model.filtered_items();
        let chat_kind_label = tr(&self.state, "settings.models.kinds.chat");
        let emb_kind_label = tr(&self.state, "settings.models.kinds.embedding");
        let added_label = tr(&self.state, "settings.models.dialogs.fetchModels.addedTag");
        let rec_label = tr(
            &self.state,
            "settings.models.dialogs.fetchModels.recommendedBadge",
        );

        let list_box = v_flex()
            .id("models-fetch-list")
            .w_full()
            .h_72()
            .min_h_0()
            .overflow_y_scrollbar()
            .p_1p5()
            .gap_1()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary.opacity(0.35));

        if filtered.is_empty() {
            return list_box
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(tr(
                            &self.state,
                            "settings.models.dialogs.fetchModels.noMatches",
                        )),
                )
                .into_any_element();
        }

        let i18n = self.state.get_i18n_manager();
        let lang = i18n.current_language();
        filtered
            .into_iter()
            .fold(list_box, |container, item| {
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
                if is_recommended {
                    tags = tags.child(Tag::secondary().outline().small().child(rec_label.clone()));
                }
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
            .into_any_element()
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
            FetchModelsPhase::SuggestedFallback => {
                let has_suggestions = !self.model.discovered.is_empty();
                let banner_title = tr(
                    &self.state,
                    "settings.models.dialogs.fetchModels.listingUnsupportedTitle",
                );
                let banner_desc = tr(
                    &self.state,
                    if has_suggestions {
                        "settings.models.dialogs.fetchModels.listingUnsupportedDesc"
                    } else {
                        "settings.models.dialogs.fetchModels.listingUnsupportedNoSuggestions"
                    },
                );
                let manual_btn_label = tr(
                    &self.state,
                    "settings.models.dialogs.fetchModels.switchToManual",
                );
                let shell = self.shell.clone();
                let provider_id = self.provider_id.clone();

                let info_banner = h_flex()
                    .id("models-fetch-listing-unsupported")
                    .aria_label(banner_title.clone())
                    .w_full()
                    .p_3()
                    .gap_2p5()
                    .items_start()
                    .justify_between()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary.opacity(0.5))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Info)
                                    .small()
                                    .flex_shrink_0()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(cx.theme().foreground)
                                            .child(banner_title),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(banner_desc),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("models-fetch-switch-manual")
                            .label(manual_btn_label)
                            .outline()
                            .xsmall()
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                let shell = shell.clone();
                                let pid = provider_id.clone();
                                let window_handle = window.window_handle();
                                cx.defer(move |cx| {
                                    let _ = window_handle.update(cx, |_, window, cx| {
                                        let _ = shell.update(cx, |this, cx| {
                                            this.open_manual_add_model_dialog(pid, window, cx);
                                        });
                                    });
                                });
                            }),
                    )
                    .test_support();

                let mut body = v_flex().w_full().gap_2p5().child(info_banner);
                if has_suggestions {
                    let (total_new, selected_new) = self.model.filtered_new_counts();
                    body = body
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_end()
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
                        )
                        .child(self.render_selectable_list(true, cx));
                }
                body.into_any_element()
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
                    .child(self.render_selectable_list(false, cx))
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

/// 「重命名提供商」弹窗视图实体。
struct RenameProviderDialogView {
    /// 应用内核状态。
    state: Arc<AppState>,
    /// 显示名称输入框实体。
    name_input: Entity<InputState>,
    /// 行内校验错误文案。
    error_message: Option<String>,
    /// 输入订阅句柄。
    _subscriptions: Vec<Subscription>,
}

impl RenameProviderDialogView {
    /// 构造「重命名提供商」弹窗交互视图。
    fn new(
        state: Arc<AppState>,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name_input = cx.new(|cx| InputState::new(window, cx).default_value(current_name));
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

    /// 校验非空并返回修剪后的新名称。
    fn try_validate_submission(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let next = self.name_input.read(cx).value().trim().to_string();
        if next.is_empty() {
            self.error_message = Some(tr(
                &self.state,
                "settings.models.dialogs.renameProvider.nameRequired",
            ));
            cx.notify();
            return None;
        }
        self.error_message = None;
        Some(next)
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
    /// 打开两级「添加模型提供商」对话框（支持「仅创建」与「创建并拉取模型…」双路径）。
    pub(in crate::settings) fn open_add_provider_dialog(
        &mut self,
        initial_vendor: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) || window.has_active_sheet(cx) {
            return;
        }
        let dialog_view =
            cx.new(|cx| AddProviderDialogView::new(self.state.clone(), initial_vendor, window, cx));
        let title = self.tr("settings.models.dialogs.addProvider.title");
        let cancel_label = self.tr("settings.models.dialogs.cancel");
        let create_only_label = self.tr("settings.models.dialogs.addProvider.createOnly");
        let create_and_fetch_label = self.tr("settings.models.dialogs.addProvider.createAndFetch");
        let shell = cx.entity().downgrade();
        let initial_focus = Rc::new(Cell::new(true));
        let create_and_fetch_flag = Rc::new(Cell::new(false));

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
            let flag_only = create_and_fetch_flag.clone();
            let flag_fetch = create_and_fetch_flag.clone();
            let flag_ok = create_and_fetch_flag.clone();

            let cancel_btn = dialog_dispatch_button(
                DispatchButtonSpec {
                    id: "models-add-provider-cancel",
                    label: cancel_label.clone().into(),
                    variant: ButtonVariant::Default,
                    outline: true,
                    disabled: false,
                },
                Box::new(Cancel),
                None,
                window,
                cx,
            );
            let create_only_btn = dialog_dispatch_button(
                DispatchButtonSpec {
                    id: "models-add-provider-create-only",
                    label: create_only_label.clone().into(),
                    variant: ButtonVariant::Default,
                    outline: true,
                    disabled: false,
                },
                Box::new(Confirm { secondary: false }),
                Some(Rc::new(move || flag_only.set(false))),
                window,
                cx,
            );
            let create_fetch_btn = dialog_dispatch_button(
                DispatchButtonSpec {
                    id: "models-add-provider-create-and-fetch",
                    label: create_and_fetch_label.clone().into(),
                    variant: ButtonVariant::Primary,
                    outline: false,
                    disabled: false,
                },
                Box::new(Confirm { secondary: false }),
                Some(Rc::new(move || flag_fetch.set(true))),
                window,
                cx,
            );

            let footer = DialogFooter::new()
                .gap_2()
                .child(cancel_btn)
                .child(create_only_btn)
                .child(create_fetch_btn)
                .into_any_element();

            dialog
                .width(window.rem_size() * 34.)
                .centered()
                .overlay_closable(false)
                .title(title.clone())
                .child(body)
                .footer(footer)
                .on_ok(move |_, window, cx| {
                    let Some(submission) =
                        ok_dialog.update(cx, |view, cx| view.try_validate_submission(cx))
                    else {
                        return false;
                    };
                    let should_fetch = flag_ok.replace(false);
                    let _ = ok_shell.update(cx, |this, cx| {
                        let new_id = this.models_add_provider(submission, window, cx);
                        if should_fetch {
                            cx.defer_in(window, move |this, window, cx| {
                                this.open_fetch_models_dialog(new_id, window, cx);
                            });
                        }
                    });
                    true
                })
        });
    }

    /// 打开指定提供商的「获取模型」多选对话框（遇 `ListingUnsupported` 自动回退至官方推荐模型）。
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
        let suggested_models: &'static [&'static str] = find_plan_for_provider(provider)
            .map(|plan| plan.suggested_models)
            .unwrap_or(&[]);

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
                suggested_models,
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

    /// 打开指定提供商的「重命名提供商」对话框。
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
        let model_count = provider.models.len().to_string();

        let title = self.tr_args(
            "settings.models.dialogs.deleteProvider.title",
            &[("name", &provider_display)],
        );
        let description = self.tr_args(
            "settings.models.dialogs.deleteProvider.bodyBase",
            &[("count", &model_count)],
        );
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

/// 根据厂商与套餐生成默认展示实例名（多套餐厂商附带短徽标如 `"OpenCode · Go"`）。
fn default_instance_name(state: &AppState, vendor: &VendorPreset, plan: &PlanPreset) -> String {
    let vendor_name = tr(state, vendor.name_key);
    if vendor.plans.len() <= 1 || plan.badge_key.is_empty() {
        vendor_name
    } else {
        format!("{vendor_name} · {}", tr(state, plan.badge_key))
    }
}

/// 根据套餐 `key_hint` 生成 API Key 输入框占位提示文本。
fn resolve_api_key_placeholder(state: &AppState, key_hint: &str) -> String {
    let hint = key_hint.trim();
    if hint.is_empty() {
        tr(
            state,
            "settings.models.dialogs.addProvider.apiKeyPlaceholder",
        )
    } else {
        hint.to_string()
    }
}

/// 根据协议类型返回「添加提供商」弹窗的地址占位提示文案。
fn add_provider_url_placeholder(state: &AppState, protocol: ProviderProtocol) -> String {
    match protocol {
        ProviderProtocol::OpenAiCompatible => tr(
            state,
            "settings.models.dialogs.addProvider.baseUrlPlaceholder",
        ),
        ProviderProtocol::Anthropic => "https://api.anthropic.com".to_string(),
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
pub(super) fn parse_optional_f64_in_range(
    raw: &str,
    min: f64,
    max: f64,
) -> Result<Option<f64>, ()> {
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
pub(super) fn parse_optional_positive_u32(raw: &str) -> Result<Option<u32>, ()> {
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

/// 组装弹窗或抽屉内标准的单字段垂直标签与控件容器。
pub(super) fn dialog_field_block(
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

/// 渲染弹窗或抽屉行内表单校验错误信息（无错误时返回 `None`）。
pub(super) fn dialog_error_banner(
    id: &'static str,
    error: Option<&str>,
    cx: &App,
) -> Option<AnyElement> {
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

/// 构造绑定到所属弹窗动作分发锚点的按钮。
fn dialog_dispatch_button(
    spec: DispatchButtonSpec,
    action: Box<dyn Action>,
    before_dispatch: Option<Rc<dyn Fn()>>,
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
            if let Some(cb) = &before_dispatch {
                cb();
            }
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
        None,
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
        None,
        window,
        cx,
    );
    DialogFooter::new()
        .gap_2()
        .child(cancel_btn)
        .child(ok_btn)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use gpui_kit::component::WindowExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Bounds, Point, TestAppContext, WindowBounds, WindowOptions, px, size,
    };
    use hare_core::builtin_plugin::config::model_config::ModelConfigComponent;
    use hare_core::core::agent::AgentHistoryStore;
    use hare_core::core::config::ConfigManager;
    use hare_core::core::i18n::I18nManager;
    use hare_core::core::model::{
        AnthropicAuthMode, ChatModelConfig, MODEL_CONFIG_ID, ModelConfigSettings, ModelEntryConfig,
        ProviderConfig, ProviderProtocol,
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

    use super::{AddProviderDialogView, FetchModelsDialogModel, FetchModelsPhase};
    use crate::host::GpuiHost;
    use crate::settings::shell::{Category, SettingsShell};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempConfigDir(PathBuf);

    impl TempConfigDir {
        fn new() -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hare-models-dialogs-test-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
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

        let cm = Arc::new(ConfigManager::new(config_dir));
        runtime::block_on(async {
            cm.register(Arc::new(ModelConfigComponent::new()))
                .await
                .expect("register model-config");
            cm.apply_settings(
                MODEL_CONFIG_ID,
                serde_json::to_value(&initial).expect("serialize models"),
            )
            .await
            .expect("apply models");
        });
        state.set_plugin_manager(Arc::new(PluginManager::new()));
        state.set_config_manager(cm);
        state
    }

    #[test]
    fn fetch_models_dialog_falls_back_to_suggested_models_on_listing_unsupported() {
        let existing = vec![ModelEntryConfig::Chat {
            name: "glm-5.1".to_string(),
            display_name: "我的 GLM".to_string(),
            enabled: false,
            config: ChatModelConfig {
                temperature: Some(0.2),
                ..ChatModelConfig::default()
            },
        }];
        let mut model = FetchModelsDialogModel::new(ProviderProtocol::Anthropic, &existing);
        model.set_listing_unsupported(&["glm-5.1", "kimi-k2.7-code", "deepseek-v4-pro"]);

        assert_eq!(model.phase, FetchModelsPhase::SuggestedFallback);
        assert_eq!(model.discovered.len(), 3);
        assert!(model.is_existing("glm-5.1"));
        assert!(!model.can_confirm());

        // 已存在模型受保护，不可勾选或取消
        model.toggle_model("glm-5.1", true);
        assert!(!model.is_selected("glm-5.1"));

        // 勾选推荐模型后可提交，且不覆写已存在模型
        model.toggle_model("kimi-k2.7-code", true);
        assert!(model.can_confirm());
        let (added, meta_updates) = model.build_commit_payload();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].name(), "kimi-k2.7-code");
        assert!(meta_updates.is_empty());
    }

    #[gpui_kit::test]
    async fn add_provider_dialog_switches_vendor_plan_and_protocol_and_prefills_key_hint(
        cx: &mut TestAppContext,
    ) {
        let dir = TempConfigDir::new();
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let state = build_test_app_state(dir.0.clone(), ModelConfigSettings::default());

        let state_for_win = state.clone();
        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(920.), px(640.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        AddProviderDialogView::new(state_for_win, Some("dashscope"), window, cx)
                    })
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open add provider view");

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            // 1. 阿里云百炼切到 Token Plan + Anthropic 协议，校验 URL / auth / key_hint 同步联动
            let dashscope = hare_core::core::model::find_vendor("dashscope").unwrap();
            let token_plan = dashscope
                .plans
                .iter()
                .find(|p| p.id == "token-plan")
                .unwrap();
            view.update(cx, |v, cx| {
                v.select_plan(dashscope, token_plan, window, cx);
                v.select_protocol(ProviderProtocol::Anthropic, window, cx);
            });
            window.render_frame(cx);
            let sub = view
                .update(cx, |v, cx| v.try_validate_submission(cx))
                .expect("dashscope token plan anthropic should validate");
            assert_eq!(sub.preset_id.as_deref(), Some("dashscope"));
            assert_eq!(sub.plan_id.as_deref(), Some("token-plan"));
            assert_eq!(sub.protocol, ProviderProtocol::Anthropic);
            assert_eq!(
                sub.base_url,
                "https://token-plan.cn-beijing.maas.aliyuncs.com/apps/anthropic"
            );

            // 1b. 阿里云百炼切到 Coding Plan + Anthropic 协议
            let coding_plan = dashscope
                .plans
                .iter()
                .find(|p| p.id == "coding-plan")
                .unwrap();
            view.update(cx, |v, cx| {
                v.select_plan(dashscope, coding_plan, window, cx);
                v.select_protocol(ProviderProtocol::Anthropic, window, cx);
            });
            window.render_frame(cx);
            let sub = view
                .update(cx, |v, cx| v.try_validate_submission(cx))
                .expect("dashscope coding plan anthropic should validate");
            assert_eq!(sub.plan_id.as_deref(), Some("coding-plan"));
            assert_eq!(
                sub.base_url,
                "https://coding.dashscope.aliyuncs.com/apps/anthropic"
            );

            // 2. 切到 OpenCode Go 套餐 + Anthropic 协议，校验 Bearer 鉴权与 Go 端点
            let opencode = hare_core::core::model::find_vendor("opencode").unwrap();
            let go_plan = opencode.plans.iter().find(|p| p.id == "go").unwrap();
            view.update(cx, |v, cx| {
                v.select_source(super::AddProviderSource::Vendor(opencode), window, cx);
                v.select_plan(opencode, go_plan, window, cx);
                v.select_protocol(ProviderProtocol::Anthropic, window, cx);
                v.api_key_input
                    .update(cx, |s, cx| s.set_value("oc_sk_live", window, cx));
            });
            window.render_frame(cx);
            let sub = view
                .update(cx, |v, cx| v.try_validate_submission(cx))
                .expect("opencode go should validate");
            assert_eq!(sub.preset_id.as_deref(), Some("opencode"));
            assert_eq!(sub.plan_id.as_deref(), Some("go"));
            assert_eq!(sub.anthropic_auth, AnthropicAuthMode::Bearer);
            assert_eq!(sub.base_url, "https://opencode.ai/inference/go/anthropic");
            assert_eq!(sub.api_key, "oc_sk_live");

            // 3. 切到自定义端点后，先前为 OpenCode 输入的 API Key 必须被清空，避免跨厂商误带
            view.update(cx, |v, cx| {
                v.select_source(super::AddProviderSource::CustomOpenAi, window, cx);
                v.name_input
                    .update(cx, |s, cx| s.set_value("My Gateway", window, cx));
                v.base_url_input.update(cx, |s, cx| {
                    s.set_value("https://gw.example.com/v1", window, cx)
                });
            });
            window.render_frame(cx);
            let sub = view
                .update(cx, |v, cx| v.try_validate_submission(cx))
                .expect("custom openai should validate");
            assert!(
                sub.api_key.is_empty(),
                "切换提供商来源后不得沿用上一厂商的 API Key"
            );
        })
        .expect("verify vendor/plan/protocol switching");
    }

    #[gpui_kit::test]
    async fn model_config_sheet_edits_params_and_removes_model_restoring_focus(
        cx: &mut TestAppContext,
    ) {
        let dir = TempConfigDir::new();
        cx.executor().allow_parking();
        let initial = ModelConfigSettings {
            providers: vec![ProviderConfig {
                id: "deepseek".to_string(),
                name: "DeepSeek".to_string(),
                protocol: ProviderProtocol::OpenAiCompatible,
                base_url: "https://api.deepseek.com/v1".to_string(),
                api_key: "sk-test".to_string(),
                preset_id: "deepseek".to_string(),
                plan_id: "api".to_string(),
                anthropic_auth: AnthropicAuthMode::XApiKey,
                enabled: true,
                models: vec![ModelEntryConfig::Chat {
                    name: "deepseek-chat".to_string(),
                    display_name: String::new(),
                    enabled: true,
                    config: ChatModelConfig {
                        capabilities: vec![ChatCapability::Tools],
                        ..ChatModelConfig::default()
                    },
                }],
            }],
        };
        let state = build_test_app_state(dir.0.clone(), initial);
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
            .expect("open settings window");

        // 1. 点击模型行主体滑出右侧模型配置 Sheet
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.select_category(Category::Models, window, cx);
            });
            window.render_frame(cx);
            window.click("model-open-deepseek-deepseek-chat", cx);
            window.render_frame(cx);
            assert!(
                window.has_active_sheet(cx),
                "点击模型行应滑出右侧模型配置 Sheet"
            );
            assert!(window.try_find("models-edit-model-id").is_some());
            assert!(window.try_find("models-edit-model-remove").is_some());

            // 2. 点击底部「移除模型」确认后移除条目并关闭 Sheet
            window.click("models-edit-model-remove", cx);
            window.render_frame(cx);
            assert!(!window.has_active_sheet(cx));
            assert!(view.read(cx).models.config.providers[0].models.is_empty());
        })
        .expect("open sheet and remove model");

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            let saved: ModelConfigSettings = serde_json::from_value(
                state
                    .get_config_manager()
                    .get_settings(MODEL_CONFIG_ID)
                    .unwrap(),
            )
            .unwrap();
            if saved.providers[0].models.is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "等待移除模型落盘超时");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
