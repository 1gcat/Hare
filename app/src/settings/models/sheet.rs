//! 模型参数与能力配置右侧抽屉（Sheet）：点击任意模型行即从右侧滑出编辑，替代原模态弹窗。
//!
//! 按 `(kind, protocol)` 严格隔离 Chat / Embedding 专属参数，支持 Ollama 只读上下文展示、
//! 恢复默认参数与底部危险操作「移除模型」，`Esc` 自动关闭并回收焦点。

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _,
    Subscription, TestSupportExt as _, Window, div, rems,
};
use hare_core::core::model::{
    ChatModelConfig, EmbeddingModelConfig, ModelEntryConfig, ProviderProtocol,
};
use hare_core::state::app_state::AppState;
use hare_plugin_api::services::model::{ChatCapability, EmbeddingCapability, ModelSimilarity};

use super::super::shell::{SettingsShell, tr};
use super::dialogs::{
    DialogModelKind, StaticSelectOption, dialog_error_banner, dialog_field_block,
    parse_optional_f64_in_range, parse_optional_positive_u32,
};

/// 模型配置右侧抽屉的内容视图实体。
pub(super) struct ModelConfigSheetView {
    /// 应用内核状态（读取本地化文案）。
    state: Arc<AppState>,
    /// 所属提供商 ID。
    provider_id: String,
    /// 提供商协议（决定 Ollama 专属 `context_length` 是否可见）。
    protocol: ProviderProtocol,
    /// 模型原始 ID（只读展示，禁止在编辑抽屉修改）。
    model_name: String,
    /// 编辑前原始启用状态（保存时保留）。
    enabled: bool,
    /// 当前编辑中的模型角色。
    kind: DialogModelKind,
    /// 显示别名输入框。
    pub(super) display_name_input: Entity<InputState>,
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
    /// Chat 分支的未知前向兼容能力标签保留标记。
    preserved_chat_unknown: bool,
    /// Embedding 相似度下拉状态。
    similarity_select: Entity<SelectState<SearchableVec<StaticSelectOption<ModelSimilarity>>>>,
    /// 当前选中的向量相似度计算方式。
    similarity: ModelSimilarity,
    /// Embedding 原生向量维度输入框。
    dimensions_input: Entity<InputState>,
    /// Embedding 分支的未知前向兼容能力标签保留标记。
    preserved_embedding_unknown: bool,
    /// Ollama 探测到的最大上下文长度元数据（恢复默认参数时保留）。
    context_length: u32,
    /// 校验错误消息。
    error_message: Option<String>,
    /// 输入与选择事件订阅句柄。
    _subscriptions: Vec<Subscription>,
}

impl ModelConfigSheetView {
    /// 由已有 `ModelEntryConfig` 与提供商协议构建模型配置抽屉视图状态。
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

impl Render for ModelConfigSheetView {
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

impl SettingsShell {
    /// 打开指定提供商下单个模型的右侧配置抽屉（Sheet）。
    ///
    /// 参数：`provider_id` - 提供商实例 ID；`model_name` - 模型原始 ID；`window`/`cx` - GPUI 上下文。
    pub(in crate::settings) fn open_edit_model_sheet(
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

        let sheet_view = cx.new(|cx| {
            ModelConfigSheetView::new(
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
        let remove_label = self.tr("settings.models.dialogs.editModel.removeModel");
        let cancel_label = self.tr("settings.models.dialogs.cancel");
        let save_label = self.tr("settings.models.dialogs.save");
        let shell = cx.entity().downgrade();
        let initial_focus = Rc::new(Cell::new(true));

        window.open_sheet(cx, move |sheet, window, cx| {
            if initial_focus.replace(false) {
                sheet_view
                    .read(cx)
                    .display_name_input
                    .focus_handle(cx)
                    .focus(window, cx);
            }
            let body = sheet_view.clone();
            let reset_view = sheet_view.clone();
            let save_view = sheet_view.clone();
            let save_shell = shell.clone();
            let remove_shell = shell.clone();
            let save_provider = provider_id.clone();
            let save_model = model_name.clone();
            let remove_provider = provider_id.clone();
            let remove_model = model_name.clone();

            let footer = h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new("models-edit-model-remove")
                                .label(remove_label.clone())
                                .danger()
                                .ghost()
                                .small()
                                .on_click(move |_, window, cx| {
                                    let _ = remove_shell.update(cx, |this, cx| {
                                        this.models_delete_model(
                                            &remove_provider,
                                            &remove_model,
                                            window,
                                            cx,
                                        );
                                    });
                                    window.close_sheet(cx);
                                }),
                        )
                        .child(
                            Button::new("models-edit-model-reset")
                                .label(reset_label.clone())
                                .ghost()
                                .small()
                                .on_click(move |_, window, cx| {
                                    reset_view
                                        .update(cx, |view, cx| view.reset_defaults(window, cx));
                                }),
                        ),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("models-edit-model-cancel")
                                .label(cancel_label.clone())
                                .outline()
                                .small()
                                .on_click(|_, window, cx| {
                                    window.close_sheet(cx);
                                }),
                        )
                        .child(
                            Button::new("models-edit-model-ok")
                                .label(save_label.clone())
                                .primary()
                                .small()
                                .on_click(move |_, window, cx| {
                                    let Some(updated) = save_view
                                        .update(cx, |view, cx| view.try_validate_submission(cx))
                                    else {
                                        return;
                                    };
                                    let _ = save_shell.update(cx, |this, cx| {
                                        this.models_update_model(
                                            &save_provider,
                                            &save_model,
                                            updated,
                                            window,
                                            cx,
                                        );
                                    });
                                    window.close_sheet(cx);
                                }),
                        ),
                );

            sheet
                .title(title.clone())
                .size(rems(28.))
                .child(body)
                .footer(footer)
        });
    }
}
