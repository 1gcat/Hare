//! 共享模型池选择器：面向通用设置表单（`WidgetHint::Model`）与「问 AI」等专属页面的统一选模组件。
//!
//! 直接消费 `ModelManager::list_models()` 产出的实时模型池，按 `ModelPickerFilter` 过滤并稳定排序，
//! 为已停用/已删除的失效引用生成保底回显项并输出健康状态（`EmptyPool` / `Unset` / `Valid` / `Unavailable`）。

use gpui_kit::base::{StyledExt as _, TestSupportExt as _};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::h_flex;
use gpui_kit::component::select::SelectItem;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ElementId, InteractiveElement as _, IntoElement, ParentElement as _,
    RenderOnce, SharedString, StatefulInteractiveElement as _, StyleRefinement, Styled, StyledText,
    Window, div, rems,
};
use hare_core::core::model::format_model_option_label;
use hare_core::state::app_state::AppState;
use hare_plugin_api::config::ModelPickerFilter;
use hare_plugin_api::services::model::{ChatCapability, EmbeddingCapability, ModelInfo, ModelKind};

use super::shell::tr;

/// 模型名称省略态悬浮气泡的最大宽度（`rem`），防止超长模型名溢出窗口边界。
const MODEL_TOOLTIP_MAX_WIDTH_REMS: f32 = 36.;
/// 带自定义别名时下拉项右侧等宽原始模型 ID 的最大宽度（`rem`）。
const MODEL_DETAIL_MAX_WIDTH_REMS: f32 = 10.;

/// 单行截断提示文本：仅当 GPUI 实际排版发生省略（`layout.text() != 原始文本`）时，
/// 才在指针悬浮时挂载完整内容气泡，避免对完整显示的短名称造成冗余干扰。
#[derive(IntoElement)]
struct TruncatedTooltipText {
    /// 稳定的领域节点标识（用于 `ElementId` 与 keyed state 隔离）。
    id: SharedString,
    /// 单行展示的原始文本。
    text: SharedString,
    /// 文本实际省略时悬浮气泡展示的完整内容。
    tooltip: SharedString,
    /// 外层容器的可选样式细化（如颜色、字体、flex 占比与最大宽度）。
    style: StyleRefinement,
}

impl TruncatedTooltipText {
    /// 构造单行截断提示文本元素。
    ///
    /// 参数：`id` - 稳定领域节点标识；`text` - 单行展示文本；`tooltip` - 省略时悬浮气泡完整文案。
    /// 返回：`TruncatedTooltipText`。
    fn new(
        id: impl Into<SharedString>,
        text: impl Into<SharedString>,
        tooltip: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            tooltip: tooltip.into(),
            style: StyleRefinement::default(),
        }
    }
}

impl Styled for TruncatedTooltipText {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl RenderOnce for TruncatedTooltipText {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state_id = ElementId::Name(format!("{}-truncated-state", self.id).into());
        let truncated_state = window.use_keyed_state(state_id, cx, |_, _| false);
        let is_truncated = *truncated_state.read(cx);

        let styled = StyledText::new(self.text.clone());
        let text_layout = styled.layout().clone();
        let original_text = self.text;
        let state_for_prepaint = truncated_state.clone();
        let tooltip_text = self.tooltip;

        div()
            .min_w_0()
            .truncate()
            .refine_style(&self.style)
            .on_children_prepainted(move |_, window, cx| {
                let now_truncated = text_layout.text() != original_text.as_ref();
                if *state_for_prepaint.read(cx) != now_truncated {
                    let state = state_for_prepaint.clone();
                    window.defer(cx, move |_, cx| {
                        state.update(cx, |flag, cx| {
                            if *flag != now_truncated {
                                *flag = now_truncated;
                                cx.notify();
                            }
                        });
                    });
                }
            })
            .id(ElementId::Name(self.id))
            .test_support()
            .when(is_truncated, |this| {
                this.tooltip(move |window, cx| {
                    let tip = tooltip_text.clone();
                    Tooltip::element(move |_, _| {
                        div()
                            .id("model-picker-tooltip-content")
                            .min_w_0()
                            .aria_label(tip.clone())
                            .test_support()
                            .child(tip.clone())
                    })
                    .max_w(rems(MODEL_TOOLTIP_MAX_WIDTH_REMS))
                    .build(window, cx)
                })
            })
            .child(styled)
    }
}

/// 共享模型池下拉选择器的单条选项。
///
/// 仅限 `app::settings` 内部用于 `SelectState<SearchableVec<ModelPickerItem>>`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelPickerItem {
    /// 写入配置的全局模型 ID（`{provider_id}/{model_name}`）。
    pub(super) value: String,
    /// 面向用户展示的主标签（如 `"DeepSeek · deepseek-chat"` 或失效保底提示）。
    pub(super) label: String,
    /// 可选次要等宽标识（当模型设置了自定义显示别名时展示原始 `model_name`）。
    pub(super) detail: Option<String>,
    /// 该条目是否为已停用/已删除模型的失效保底回显项。
    pub(super) unavailable: bool,
}

impl ModelPickerItem {
    /// 构造省略态悬浮气泡展示的完整文案：带自定义别名时同时附带原始模型 ID。
    ///
    /// 返回：完整模型展示文本。
    fn tooltip_text(&self) -> SharedString {
        match &self.detail {
            Some(detail) => format!("{} ({detail})", self.label).into(),
            None => self.label.clone().into(),
        }
    }
}

impl SelectItem for ModelPickerItem {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone().into()
    }

    fn display_title(&self) -> Option<AnyElement> {
        Some(
            TruncatedTooltipText::new(
                format!("model-picker-trigger-{}", self.value),
                self.label.clone(),
                self.tooltip_text(),
            )
            .w_full()
            .into_any_element(),
        )
    }

    fn render(&self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let label_color = if self.unavailable {
            cx.theme().warning
        } else {
            cx.theme().foreground
        };
        let tooltip = self.tooltip_text();
        let Some(detail) = &self.detail else {
            return TruncatedTooltipText::new(
                format!("model-picker-row-{}", self.value),
                self.label.clone(),
                tooltip,
            )
            .w_full()
            .text_color(label_color)
            .into_any_element();
        };
        h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                TruncatedTooltipText::new(
                    format!("model-picker-row-label-{}", self.value),
                    self.label.clone(),
                    tooltip.clone(),
                )
                .flex_1()
                .text_color(label_color),
            )
            .child(
                TruncatedTooltipText::new(
                    format!("model-picker-row-detail-{}", self.value),
                    detail.clone(),
                    tooltip,
                )
                .flex_shrink_0()
                .max_w(rems(MODEL_DETAIL_MAX_WIDTH_REMS))
                .font_family(cx.theme().mono_font_family.clone())
                .text_xs()
                .text_color(cx.theme().muted_foreground),
            )
            .into_any_element()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }

    fn matches(&self, query: &str) -> bool {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return true;
        }
        self.label.to_lowercase().contains(&needle)
            || self.value.to_lowercase().contains(&needle)
            || self
                .detail
                .as_deref()
                .is_some_and(|detail| detail.to_lowercase().contains(&needle))
    }
}

/// 当前模型字段相对于模型池的健康状态。
///
/// 供设置表单与「问 AI」决定是否展示空池引导、失效警示条与「前往模型管理…」跳转入口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModelSelectionHealth {
    /// 模型池中无任何满足过滤条件的已启用模型，且当前未选值。
    EmptyPool,
    /// 模型池存在可选模型，当前尚未选择。
    Unset,
    /// 当前值指向模型池中处于启用态且满足过滤条件的有效模型。
    Valid,
    /// 当前值非空，但在满足过滤条件的已启用模型池中找不到（已停用、已删除或不再满足能力要求）。
    Unavailable,
}

/// 构造模型选择器选项时所需的本地化文案集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelPickerLabels {
    /// 未选择时的占位提示文本（如 `"选择模型…"`）。
    pub(super) placeholder: String,
    /// 失效模型的回显模板（支持 `{id}` 占位符，如 `"当前模型不可用（{id}）"`）。
    pub(super) unavailable_template: String,
}

impl ModelPickerLabels {
    /// 从当前界面语言包读取模型选择器文案。
    ///
    /// 参数：`state` - 应用内核状态。
    /// 返回：当前语言的 `ModelPickerLabels`。
    pub(super) fn from_state(state: &AppState) -> Self {
        Self {
            placeholder: tr(state, "settings.models.picker.placeholder"),
            unavailable_template: tr(state, "settings.models.picker.unavailable"),
        }
    }
}

/// 按 `ModelPickerFilter` 过滤模型池，并按「提供商显示名 → 模型显示名 → 全局模型 ID」稳定排序。
///
/// 未知能力枚举值（`ChatCapability::Unknown` / `EmbeddingCapability::Unknown`）在过滤时静默忽略，
/// 保持前向兼容且不会误杀有效模型。
///
/// 参数：`models` - 模型池当前全部已启用模型快照；`filter` - 字段声明的过滤条件。
/// 返回：符合条件且完成稳定排序的 `ModelInfo` 列表。
pub(super) fn filter_pool_models(
    models: &[ModelInfo],
    filter: &ModelPickerFilter,
) -> Vec<ModelInfo> {
    let mut matched: Vec<ModelInfo> = models
        .iter()
        .filter(|info| model_matches_filter(info, filter))
        .cloned()
        .collect();
    matched.sort_by(|a, b| {
        let a_provider = provider_sort_key(a).to_lowercase();
        let b_provider = provider_sort_key(b).to_lowercase();
        a_provider
            .cmp(&b_provider)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.model_id.cmp(&b.model_id))
    });
    matched
}

/// 构造模型下拉选择器的全部选项与当前选值健康状态。
///
/// 若 `current_value` 非空且不在满足 `filter` 的已启用模型中，会在列表首部插入一条
/// `unavailable = true` 的保底回显项，避免界面静默清空用户原本配置的值。
///
/// 参数：`models` - 模型池快照；`current_value` - 当前配置值；`filter` - 模型过滤条件；`labels` - 本地化文案。
/// 返回：`(下拉选项列表, 健康状态)`。
pub(super) fn build_model_picker_items(
    models: &[ModelInfo],
    current_value: &str,
    filter: &ModelPickerFilter,
    labels: &ModelPickerLabels,
) -> (Vec<ModelPickerItem>, ModelSelectionHealth) {
    let filtered = filter_pool_models(models, filter);
    let current = current_value.trim();

    let mut items: Vec<ModelPickerItem> = Vec::with_capacity(filtered.len() + 1);
    let mut found_current = false;

    for info in &filtered {
        if !current.is_empty() && info.model_id == current {
            found_current = true;
        }
        let raw_name = info
            .model_id
            .split_once('/')
            .map(|(_, name)| name)
            .unwrap_or(info.model_id.as_str());
        let detail = (info.name.trim() != raw_name).then(|| raw_name.to_string());
        items.push(ModelPickerItem {
            value: info.model_id.clone(),
            label: format_model_option_label(info),
            detail,
            unavailable: false,
        });
    }

    let health = if current.is_empty() {
        if filtered.is_empty() {
            ModelSelectionHealth::EmptyPool
        } else {
            ModelSelectionHealth::Unset
        }
    } else if found_current {
        ModelSelectionHealth::Valid
    } else {
        items.insert(
            0,
            ModelPickerItem {
                value: current.to_string(),
                label: format_unavailable_label(&labels.unavailable_template, current),
                detail: None,
                unavailable: true,
            },
        );
        ModelSelectionHealth::Unavailable
    };

    (items, health)
}

/// 判断单个模型信息是否满足 `ModelPickerFilter`。
fn model_matches_filter(info: &ModelInfo, filter: &ModelPickerFilter) -> bool {
    match filter {
        ModelPickerFilter::Any => true,
        ModelPickerFilter::Chat {
            required_capabilities,
        } => match &info.kind {
            ModelKind::Chat { capabilities, .. } => required_capabilities
                .iter()
                .filter(|cap| !matches!(cap, ChatCapability::Unknown))
                .all(|cap| capabilities.contains(cap)),
            ModelKind::Embedding { .. } => false,
        },
        ModelPickerFilter::Embedding {
            required_capabilities,
        } => match &info.kind {
            ModelKind::Embedding { capabilities, .. } => required_capabilities
                .iter()
                .filter(|cap| !matches!(cap, EmbeddingCapability::Unknown))
                .all(|cap| capabilities.contains(cap)),
            ModelKind::Chat { .. } => false,
        },
    }
}

/// 取模型所属提供商的排序键（优先用户自定义显示名，空串回退到稳定 `provider` ID）。
fn provider_sort_key(info: &ModelInfo) -> &str {
    let display = info.provider_name.trim();
    if display.is_empty() {
        info.provider.trim()
    } else {
        display
    }
}

/// 格式化失效模型保底回显文案。
fn format_unavailable_label(template: &str, model_id: &str) -> String {
    if template.contains("{id}") {
        template.replace("{id}", model_id)
    } else if template.trim().is_empty() {
        model_id.to_string()
    } else {
        format!("{model_id} ({template})")
    }
}

#[cfg(test)]
mod tests {
    use hare_plugin_api::config::ModelPickerFilter;
    use hare_plugin_api::services::model::{
        ChatCapability, EmbeddingCapability, ModelInfo, ModelKind, ModelSimilarity,
    };

    use super::{
        ModelPickerLabels, ModelSelectionHealth, build_model_picker_items, filter_pool_models,
    };

    fn chat_model(
        provider: &str,
        provider_name: &str,
        raw_name: &str,
        display_name: &str,
        capabilities: Vec<ChatCapability>,
    ) -> ModelInfo {
        ModelInfo {
            model_id: format!("{provider}/{raw_name}"),
            name: display_name.to_string(),
            kind: ModelKind::Chat {
                context_window: None,
                max_output: None,
                supports_stream: true,
                capabilities,
            },
            provider: provider.to_string(),
            provider_name: provider_name.to_string(),
        }
    }

    fn embedding_model(
        provider: &str,
        provider_name: &str,
        raw_name: &str,
        capabilities: Vec<EmbeddingCapability>,
    ) -> ModelInfo {
        ModelInfo {
            model_id: format!("{provider}/{raw_name}"),
            name: raw_name.to_string(),
            kind: ModelKind::Embedding {
                context_window: None,
                dimensions: Some(1536),
                similarity: ModelSimilarity::Cosine,
                capabilities,
            },
            provider: provider.to_string(),
            provider_name: provider_name.to_string(),
        }
    }

    fn test_labels() -> ModelPickerLabels {
        ModelPickerLabels {
            placeholder: "选择模型…".to_string(),
            unavailable_template: "当前模型不可用（{id}）".to_string(),
        }
    }

    #[test]
    fn filter_pool_models_filters_by_kind_and_required_capabilities_ignoring_unknown() {
        let pool = vec![
            chat_model(
                "zhipu",
                "智谱",
                "glm-5",
                "GLM 5",
                vec![ChatCapability::Tools, ChatCapability::Reasoning],
            ),
            chat_model(
                "deepseek",
                "DeepSeek",
                "deepseek-chat",
                "deepseek-chat",
                vec![ChatCapability::Tools],
            ),
            chat_model("ollama", "Ollama", "llama3", "llama3", vec![]),
            embedding_model(
                "openai",
                "OpenAI",
                "text-embedding-3-small",
                vec![EmbeddingCapability::OutputDimensions],
            ),
            embedding_model("ollama", "Ollama", "nomic-embed-text", vec![]),
        ];

        // Any 保留全部并按提供商显示名 → 模型名稳定排序
        let all = filter_pool_models(&pool, &ModelPickerFilter::Any);
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].model_id, "deepseek/deepseek-chat");
        assert_eq!(all[1].model_id, "ollama/llama3");
        assert_eq!(all[2].model_id, "ollama/nomic-embed-text");
        assert_eq!(all[3].model_id, "openai/text-embedding-3-small");
        assert_eq!(all[4].model_id, "zhipu/glm-5");

        // Chat + Tools + Unknown：忽略 Unknown，命中 deepseek 与 zhipu
        let chat_tools = filter_pool_models(
            &pool,
            &ModelPickerFilter::Chat {
                required_capabilities: vec![ChatCapability::Tools, ChatCapability::Unknown],
            },
        );
        let ids: Vec<&str> = chat_tools.iter().map(|m| m.model_id.as_str()).collect();
        assert_eq!(ids, vec!["deepseek/deepseek-chat", "zhipu/glm-5"]);

        // Embedding + OutputDimensions + Unknown：仅命中 OpenAI embedding
        let embed_dim = filter_pool_models(
            &pool,
            &ModelPickerFilter::Embedding {
                required_capabilities: vec![
                    EmbeddingCapability::OutputDimensions,
                    EmbeddingCapability::Unknown,
                ],
            },
        );
        assert_eq!(embed_dim.len(), 1);
        assert_eq!(embed_dim[0].model_id, "openai/text-embedding-3-small");
    }

    #[test]
    fn build_model_picker_items_marks_disabled_or_missing_model_unavailable_and_detects_empty_pool()
    {
        let labels = test_labels();

        // 1. 空模型池且未选值 -> EmptyPool
        let (items, health) =
            build_model_picker_items(&[], "", &ModelPickerFilter::chat(), &labels);
        assert!(items.is_empty());
        assert_eq!(health, ModelSelectionHealth::EmptyPool);

        // 2. 空模型池但已有旧值 -> Unavailable + 保底回显项
        let (items, health) = build_model_picker_items(
            &[],
            "deepseek/deepseek-chat",
            &ModelPickerFilter::chat(),
            &labels,
        );
        assert_eq!(health, ModelSelectionHealth::Unavailable);
        assert_eq!(items.len(), 1);
        assert!(items[0].unavailable);
        assert_eq!(items[0].value, "deepseek/deepseek-chat");
        assert!(items[0].label.contains("deepseek/deepseek-chat"));

        let pool = vec![chat_model(
            "deepseek",
            "DeepSeek",
            "deepseek-chat",
            "DeepSeek V3",
            vec![ChatCapability::Tools],
        )];

        // 3. 池非空但未选 -> Unset，带自定义别名时 detail 展示原始 ID
        let (items, health) =
            build_model_picker_items(&pool, "", &ModelPickerFilter::chat(), &labels);
        assert_eq!(health, ModelSelectionHealth::Unset);
        assert_eq!(items.len(), 1);
        assert!(!items[0].unavailable);
        assert_eq!(items[0].label, "DeepSeek · DeepSeek V3");
        assert_eq!(items[0].detail.as_deref(), Some("deepseek-chat"));

        // 4. 选中池中有效模型 -> Valid
        let (items, health) = build_model_picker_items(
            &pool,
            "deepseek/deepseek-chat",
            &ModelPickerFilter::chat(),
            &labels,
        );
        assert_eq!(health, ModelSelectionHealth::Valid);
        assert_eq!(items.len(), 1);

        // 5. 模型已停用/删除或不满足能力要求 -> Unavailable 且在首部插入保底项
        let (items, health) = build_model_picker_items(
            &pool,
            "deepseek/deepseek-chat",
            &ModelPickerFilter::Chat {
                required_capabilities: vec![ChatCapability::Reasoning],
            },
            &labels,
        );
        assert_eq!(health, ModelSelectionHealth::Unavailable);
        assert_eq!(items.len(), 1);
        assert!(items[0].unavailable);

        let (items, health) =
            build_model_picker_items(&pool, "openai/gpt-4o", &ModelPickerFilter::chat(), &labels);
        assert_eq!(health, ModelSelectionHealth::Unavailable);
        assert_eq!(items.len(), 2);
        assert!(items[0].unavailable);
        assert_eq!(items[0].value, "openai/gpt-4o");
        assert!(!items[1].unavailable);
        assert_eq!(items[1].value, "deepseek/deepseek-chat");
    }

    #[gpui_kit::test]
    fn model_picker_truncation_tooltip_only_shows_for_overflowed_trigger_and_rows(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::time::Duration;

        use gpui_kit::component::select::{SearchableVec, Select, SelectState};
        use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
        use gpui_kit::{
            AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _, Point,
            Render, Styled as _, Window, WindowBounds, WindowOptions, div, point, px, rems, size,
        };

        use super::ModelPickerItem;

        struct PickerHost {
            select: Entity<SelectState<SearchableVec<ModelPickerItem>>>,
        }

        impl Render for PickerHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().p_4().child(
                    div().w(rems(22.)).child(
                        Select::new(&self.select)
                            .id("test-model-picker")
                            .cleanable(true)
                            .w_full(),
                    ),
                )
            }
        }

        let short_id = "openai/gpt-4o";
        let short_label = "OpenAI · gpt-4o";
        let long_id = "bilibili-index/Index-Translate-1.5B-Instruct-Preview-Long-Model-Name-2026";
        let long_label =
            "bilibili-index · Index-Translate-1.5B-Instruct-Preview-Long-Model-Name-2026";
        let alias_id = "openrouter/anthropic/claude-3.7-sonnet-20250219-thinking";
        let alias_label = "OpenRouter · 超长自定义翻译模型显示名称用于验证省略与悬浮气泡完整展示";
        let alias_detail = "anthropic/claude-3.7-sonnet-20250219-thinking";
        let alias_tooltip = format!("{alias_label} ({alias_detail})");

        let items = vec![
            ModelPickerItem {
                value: short_id.to_string(),
                label: short_label.to_string(),
                detail: None,
                unavailable: false,
            },
            ModelPickerItem {
                value: long_id.to_string(),
                label: long_label.to_string(),
                detail: None,
                unavailable: false,
            },
            ModelPickerItem {
                value: alias_id.to_string(),
                label: alias_label.to_string(),
                detail: Some(alias_detail.to_string()),
                unavailable: false,
            },
        ];

        cx.update(gpui_kit::init);
        let open_task = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(800.), px(600.)),
                    ))),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let select = cx.new(|cx| {
                        SelectState::new(SearchableVec::new(items), None, window, cx)
                            .searchable(true)
                    });
                    select.update(cx, |s, cx| {
                        s.set_selected_value(&short_id.to_string(), window, cx);
                    });
                    cx.new(|_| PickerHost { select })
                },
            )
        });
        let (window, view) = cx
            .foreground_executor()
            .block_test(open_task)
            .expect("open picker test window");
        let select = view.read_with(cx, |v, _| v.select.clone());

        let settle_frames = |cx: &mut gpui_kit::TestAppContext| {
            for _ in 0..3 {
                cx.update_window(window, |_, window, cx| window.render_frame(cx))
                    .expect("render frame");
                cx.run_until_parked();
            }
        };
        let wait_tooltip = |cx: &mut gpui_kit::TestAppContext| {
            cx.executor().advance_clock(Duration::from_millis(650));
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .expect("render tooltip frame");
        };

        // 1. 短模型名未发生截断：悬浮触发框不应出现气泡
        settle_frames(cx);
        cx.update_window(window, |_, window, cx| {
            window.hover(format!("model-picker-trigger-{short_id}"), cx);
        })
        .expect("hover short trigger");
        wait_tooltip(cx);
        cx.update_window(window, |_, window, _| {
            assert!(
                window.try_find("model-picker-tooltip-content").is_none(),
                "短模型名完整显示时不应弹出冗余气泡"
            );
        })
        .expect("assert no tooltip for short trigger");

        // 2. 切换为超长模型名：触发框发生截断，悬浮后应展示完整名称气泡
        cx.update_window(window, |_, window, cx| {
            select.update(cx, |s, cx| {
                s.set_selected_value(&long_id.to_string(), window, cx);
            });
        })
        .expect("select long model");
        settle_frames(cx);
        cx.update_window(window, |_, window, cx| {
            // 先移出再移入以触发新节点的悬浮计时器
            window.pointer_move(point(px(700.), px(500.)), None, cx);
            window.hover(format!("model-picker-trigger-{long_id}"), cx);
        })
        .expect("hover long trigger");
        wait_tooltip(cx);
        cx.update_window(window, |_, window, _| {
            let tip = window
                .try_find("model-picker-tooltip-content")
                .expect("超长模型名在触发框省略时悬浮应展示完整气泡");
            assert_eq!(tip.label(), Some(long_label));
            assert!(tip.bounds().size.width > px(0.));
        })
        .expect("assert full tooltip for truncated trigger");

        // 3. 点击触发框打开下拉列表：气泡关闭且列表项可见
        cx.update_window(window, |_, window, cx| {
            window.click(format!("model-picker-trigger-{long_id}"), cx);
        })
        .expect("open dropdown by clicking trigger text");
        settle_frames(cx);
        cx.update_window(window, |_, window, _| {
            assert!(
                window
                    .try_find(format!("model-picker-row-{long_id}"))
                    .is_some(),
                "点击省略态触发框文本区域应正常展开下拉列表"
            );
            assert!(
                window.try_find("model-picker-tooltip-content").is_none(),
                "点击展开下拉列表后原触发框气泡应立即消失"
            );
        })
        .expect("assert dropdown opened and trigger tooltip dismissed");

        // 4. 下拉列表项：短项悬浮无气泡，超长项与别名项悬浮显示完整气泡
        cx.update_window(window, |_, window, cx| {
            window.hover(format!("model-picker-row-{short_id}"), cx);
        })
        .expect("hover short dropdown row");
        wait_tooltip(cx);
        cx.update_window(window, |_, window, _| {
            assert!(
                window.try_find("model-picker-tooltip-content").is_none(),
                "下拉列表中未省略的短模型名不应弹出气泡"
            );
        })
        .expect("assert no tooltip for short row");

        cx.update_window(window, |_, window, cx| {
            window.hover(format!("model-picker-row-{long_id}"), cx);
        })
        .expect("hover long dropdown row");
        wait_tooltip(cx);
        cx.update_window(window, |_, window, _| {
            let tip = window
                .try_find("model-picker-tooltip-content")
                .expect("下拉列表中超长模型名省略时悬浮应展示完整气泡");
            assert_eq!(tip.label(), Some(long_label));
        })
        .expect("assert tooltip for long row");

        cx.update_window(window, |_, window, cx| {
            window.hover(format!("model-picker-row-label-{alias_id}"), cx);
        })
        .expect("hover aliased long dropdown row");
        wait_tooltip(cx);
        cx.update_window(window, |_, window, _| {
            let tip = window
                .try_find("model-picker-tooltip-content")
                .expect("带自定义别名的超长模型名省略时悬浮应展示完整别名与原始模型 ID");
            assert_eq!(tip.label(), Some(alias_tooltip.as_str()));
        })
        .expect("assert tooltip for aliased row");

        cx.update_window(window, |_, window, cx| {
            window.hover(format!("model-picker-row-detail-{alias_id}"), cx);
        })
        .expect("hover aliased long detail");
        wait_tooltip(cx);
        cx.update_window(window, |_, window, _| {
            let tip = window
                .try_find("model-picker-tooltip-content")
                .expect("带自定义别名的超长原始模型 ID 省略时悬浮应展示完整内容");
            assert_eq!(tip.label(), Some(alias_tooltip.as_str()));
        })
        .expect("assert tooltip for aliased detail");

        // 5. 点击列表项确认选择：确保截断提示包装不拦截选项点击
        cx.update_window(window, |_, window, cx| {
            window.click(format!("model-picker-row-{short_id}"), cx);
        })
        .expect("click short row to select");
        settle_frames(cx);
        cx.update(|cx| {
            assert_eq!(
                select.read(cx).selected_value().map(String::as_str),
                Some(short_id),
                "点击带截断提示包装的选项应正常提交选择"
            );
        });
    }
}
