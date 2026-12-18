//! 共享模型池选择器：面向通用设置表单（`WidgetHint::Model`）与「问 AI」等专属页面的统一选模组件。
//!
//! 直接消费 `ModelManager::list_models()` 产出的实时模型池，按 `ModelPickerFilter` 过滤并稳定排序，
//! 为已停用/已删除的失效引用生成保底回显项并输出健康状态（`EmptyPool` / `Unset` / `Valid` / `Unavailable`）。

use gpui_kit::component::h_flex;
use gpui_kit::component::select::SelectItem;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{div, App, IntoElement, ParentElement as _, SharedString, Styled as _, Window};
use hare_core::core::model::format_model_option_label;
use hare_core::state::app_state::AppState;
use hare_plugin_api::config::ModelPickerFilter;
use hare_plugin_api::services::model::{ChatCapability, EmbeddingCapability, ModelInfo, ModelKind};

use super::shell::tr;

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

impl SelectItem for ModelPickerItem {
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
        build_model_picker_items, filter_pool_models, ModelPickerLabels, ModelSelectionHealth,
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
        let (items, health) = build_model_picker_items(&[], "", &ModelPickerFilter::chat(), &labels);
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

        let (items, health) = build_model_picker_items(
            &pool,
            "openai/gpt-4o",
            &ModelPickerFilter::chat(),
            &labels,
        );
        assert_eq!(health, ModelSelectionHealth::Unavailable);
        assert_eq!(items.len(), 2);
        assert!(items[0].unavailable);
        assert_eq!(items[0].value, "openai/gpt-4o");
        assert!(!items[1].unavailable);
        assert_eq!(items[1].value, "deepseek/deepseek-chat");
    }
}
