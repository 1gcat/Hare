//! 模型管理专属页主从工作台视图渲染。
//!
//! 实现三段式桌面工作台：顶部全局默认条（对话 / 向量默认选择 + 失效告警与保存态）、
//! 空配置预设引导页、左侧可扩展提供商列表与底部 `+ 添加提供商…` 按钮，
//! 以及右侧详情工作区（提供商头栏、按协议分化的连接区与模型列表）。

use gpui_kit::base::{Button as BaseButton, Disableable as _, StyledExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{SearchableVec, Select, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    div, relative, rems, Anchor, AnyElement, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, WeakEntity, Window,
};
use hare_core::core::model::{
    find_preset, ModelConfigSettings, ModelEntryConfig, ProviderConfig, ProviderProtocol,
};
use hare_plugin_api::services::model::{ChatCapability, EmbeddingCapability, ModelSimilarity};

use super::super::assistant::{PENCIL_SVG, TRASH_SVG};
use super::super::shell::SettingsShell;
use super::{
    find_preset_for_provider, is_default_unavailable, ConnectionTestStatus, DefaultSlot,
    ModelKindFilter, ModelSelectItem, SaveIndicator, PROVIDER_FILTER_MIN_COUNT,
};

/// 空配置状态页展示的常用厂商预设顺序。
const EMPTY_STATE_PRESETS: [&str; 6] = [
    "openai",
    "deepseek",
    "openrouter",
    "siliconflow",
    "ollama",
    "lmstudio",
];

/// 模型列表角色筛选页签顺序，与 `TabBar` 选中下标一一对应。
const MODEL_KIND_FILTERS: [ModelKindFilter; 3] = [
    ModelKindFilter::All,
    ModelKindFilter::Chat,
    ModelKindFilter::Embedding,
];

/// 提供商菜单（侧栏右键菜单与详情头栏 `⋯` 菜单共用）的本地化文案集合。
#[derive(Clone)]
struct ProviderMenuLabels {
    /// 「启用」文案。
    enable: SharedString,
    /// 「停用」文案。
    disable: SharedString,
    /// 「重命名…」文案。
    rename: SharedString,
    /// 「恢复预设地址」文案。
    reset_url: SharedString,
    /// 「删除提供商…」文案。
    delete: SharedString,
}

/// 模型行操作菜单的目标上下文（供行尾 `⋯` 与右键菜单共享）。
#[derive(Clone)]
struct ModelRowMenuContext {
    /// 所属提供商 ID。
    provider_id: String,
    /// 模型原始 ID。
    model_name: String,
    /// 该模型所属全局默认槽位。
    slot: DefaultSlot,
    /// 是否允许设为全局默认（提供商与模型均启用）。
    can_set_default: bool,
    /// 当前是否已为激活的全局默认模型。
    is_current_default: bool,
}

/// 单条模型行菜单（行尾 `⋯` 下拉与行右键菜单共用）的本地化文案集合。
#[derive(Clone)]
struct ModelRowMenuLabels {
    /// 「设为默认对话模型」或「设为默认向量模型」文案。
    set_default: SharedString,
    /// 「编辑模型…」文案。
    edit: SharedString,
    /// 「移除」文案。
    remove: SharedString,
}

/// 模型行渲染所需的共享只读文案快照，避免每行重复查翻译表。
pub(super) struct ModelRowLabels {
    /// 「默认对话」徽标文案。
    default_chat_tag: SharedString,
    /// 「默认向量」徽标文案。
    default_embedding_tag: SharedString,
    /// 「对话」模型角色标签。
    kind_chat: SharedString,
    /// 「向量」模型角色标签。
    kind_embedding: SharedString,
    /// 「设为默认对话模型」菜单文案。
    set_default_chat: SharedString,
    /// 「设为默认向量模型」菜单文案。
    set_default_embedding: SharedString,
    /// 「编辑模型参数」提示文案。
    edit_tooltip: SharedString,
    /// 「编辑模型…」菜单文案。
    edit_action: SharedString,
    /// 「移除」菜单文案。
    remove_action: SharedString,
    /// 「更多操作」按钮提示文案。
    more_actions: SharedString,
    /// 「启用模型」开关无障碍标签。
    enable_toggle: SharedString,
    /// 「工具」能力简标。
    tools_short: SharedString,
    /// 「思考」能力简标。
    reasoning_short: SharedString,
    /// 「可裁剪维度」能力简标。
    output_dimensions_short: SharedString,
    /// 无参数/能力摘要时的占位符（`—`）。
    not_available: SharedString,
}

impl SettingsShell {
    /// 渲染「模型管理」专属主从工作台设置页。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与 `SettingsShell` 视图上下文。
    /// 返回：模型管理页根元素（顶栏固定，下方按是否已有提供商展示空态或左右分栏工作台）。
    pub(in crate::settings) fn render_models(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body = if self.models.config.providers.is_empty() {
            self.render_models_empty_state(cx)
        } else {
            h_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .items_stretch()
                .child(self.render_models_provider_sidebar(window, cx))
                .child(self.render_models_provider_detail(cx))
                .into_any_element()
        };

        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(self.render_models_defaults_bar(window, cx))
            .child(body)
            .into_any_element()
    }

    /// 渲染顶部「全局默认模型」条：标题、静默保存态与两栏对称默认选择器（含失效告警与清除按钮）。
    ///
    /// 参数：`_window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：顶部全局默认条元素。
    pub(super) fn render_models_defaults_bar(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let save_indicator = match self.models.save_state {
            SaveIndicator::Idle => None,
            SaveIndicator::Saving => {
                let label: SharedString = self.tr("settings.models.saving").into();
                Some(
                    h_flex()
                        .id("models-save-indicator")
                        .aria_label(label.clone())
                        .items_center()
                        .gap_1p5()
                        .child(Spinner::new().xsmall())
                        .child(div().text_xs().text_color(muted).child(label))
                        .test_support()
                        .into_any_element(),
                )
            }
            SaveIndicator::Saved => {
                let label: SharedString = self.tr("settings.models.saved").into();
                Some(
                    h_flex()
                        .id("models-save-indicator")
                        .aria_label(label.clone())
                        .items_center()
                        .gap_1p5()
                        .child(
                            Icon::new(IconName::Check)
                                .xsmall()
                                .text_color(cx.theme().success),
                        )
                        .child(div().text_xs().text_color(muted).child(label))
                        .test_support()
                        .into_any_element(),
                )
            }
        };

        let chat_col = self.render_default_slot_column(
            DefaultSlot::Chat,
            &self.models.default_chat_select,
            cx,
        );
        let embedding_col = self.render_default_slot_column(
            DefaultSlot::Embedding,
            &self.models.default_embedding_select,
            cx,
        );

        v_flex()
            .flex_shrink_0()
            .px_6()
            .py_3()
            .gap_2p5()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .min_h_5()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(cx.theme().foreground)
                            .child(self.tr("settings.models.defaults.title")),
                    )
                    .when_some(save_indicator, |this, indicator| this.child(indicator)),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .gap_4()
                    .child(chat_col)
                    .child(embedding_col),
            )
            .into_any_element()
    }

    /// 渲染单个全局默认槽位列（标题、搜索式下拉选择器、失效告警或无可用模型提示）。
    fn render_default_slot_column(
        &self,
        slot: DefaultSlot,
        select_state: &Entity<SelectState<SearchableVec<ModelSelectItem>>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (select_id, warning_id, clear_id, label_key) = match slot {
            DefaultSlot::Chat => (
                "models-default-chat-select",
                "models-default-chat-warning",
                "models-default-chat-clear",
                "settings.models.defaults.chatLabel",
            ),
            DefaultSlot::Embedding => (
                "models-default-embedding-select",
                "models-default-embedding-warning",
                "models-default-embedding-clear",
                "settings.models.defaults.embeddingLabel",
            ),
        };
        let label: SharedString = self.tr(label_key).into();
        let unset_label: SharedString = self.tr("settings.models.defaults.unset").into();
        let stale = is_default_unavailable(&self.models.config, slot);
        let show_no_models_hint = !stale
            && !self.models.config.providers.is_empty()
            && !has_enabled_models_for_slot(&self.models.config, slot);

        v_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .font_medium()
                    .text_color(cx.theme().muted_foreground)
                    .child(label.clone()),
            )
            .child(
                Select::new(select_state)
                    .id(select_id)
                    .accessibility_label(label)
                    .placeholder(unset_label)
                    .small()
                    .w_full(),
            )
            .when(stale, |this| {
                let stale_warning: SharedString =
                    self.tr("settings.models.defaults.staleWarning").into();
                let clear_label: SharedString = self.tr("settings.models.defaults.clear").into();
                this.child(
                    h_flex()
                        .id(warning_id)
                        .aria_label(stale_warning.clone())
                        .items_center()
                        .gap_2()
                        .pt_0p5()
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .flex_shrink_0()
                                .text_color(cx.theme().warning),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(cx.theme().warning)
                                .child(stale_warning),
                        )
                        .child(
                            Button::new(clear_id)
                                .label(clear_label)
                                .outline()
                                .xsmall()
                                .compact()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.models_set_default(slot, String::new(), window, cx);
                                })),
                        )
                        .test_support(),
                )
            })
            .when(show_no_models_hint, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(self.tr("settings.models.defaults.noModelsHint")),
                )
            })
            .into_any_element()
    }

    /// 渲染空状态引导页（无任何模型提供商时展示常用厂商快捷添加按钮与自定义入口）。
    ///
    /// 参数：`cx` - `SettingsShell` 视图上下文。
    /// 返回：居中空状态引导容器。
    pub(super) fn render_models_empty_state(&self, cx: &mut Context<Self>) -> AnyElement {
        let title: SharedString = self.tr("settings.models.empty.title").into();
        let desc: SharedString = self.tr("settings.models.empty.desc").into();
        let mut preset_row = h_flex().pt_1().flex_wrap().justify_center().gap_2();

        for preset_id in EMPTY_STATE_PRESETS {
            let Some(preset) = find_preset(preset_id) else {
                continue;
            };
            preset_row = preset_row.child(
                Button::new(format!("models-empty-preset-{preset_id}"))
                    .label(self.tr(preset.name_key))
                    .outline()
                    .small()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_add_provider_dialog(Some(preset_id), window, cx);
                    })),
            );
        }
        preset_row = preset_row.child(
            Button::new("models-empty-custom")
                .label(self.tr("settings.models.empty.moreCustom"))
                .outline()
                .small()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_add_provider_dialog(None, window, cx);
                })),
        );

        v_flex()
            .id("models-empty-state")
            .aria_label(title.clone())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .items_center()
            .justify_center()
            .px_8()
            .py_8()
            .child(
                v_flex()
                    .w_full()
                    .max_w(rems(34.))
                    .items_center()
                    .gap_3()
                    .child(
                        Icon::new(IconName::Cpu)
                            .size_6()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .text_center()
                            .text_color(cx.theme().foreground)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_center()
                            .text_color(cx.theme().muted_foreground)
                            .child(desc),
                    )
                    .child(preset_row),
            )
            .test_support()
            .into_any_element()
    }

    /// 渲染左侧可扩展提供商列表栏（条件筛选框、支持键盘焦点/方向键的可滚动提供商清单及底部固定添加按钮）。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与 `SettingsShell` 视图上下文。
    /// 返回：左侧提供商栏元素。
    pub(super) fn render_models_provider_sidebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let sidebar_accent = cx.theme().sidebar_accent;
        let sidebar_accent_fg = cx.theme().sidebar_accent_foreground;
        let list_hover = cx.theme().list_hover;
        let ring = cx.theme().ring;
        let transparent = cx.theme().transparent;
        let radius = cx.theme().radius;

        let show_filter = self.models.config.providers.len() >= PROVIDER_FILTER_MIN_COUNT;
        let filter_query = if show_filter {
            self.models.provider_filter.trim().to_lowercase()
        } else {
            String::new()
        };
        let filtered_providers: Vec<&ProviderConfig> = self
            .models
            .config
            .providers
            .iter()
            .filter(|provider| {
                filter_query.is_empty()
                    || provider.name.to_lowercase().contains(&filter_query)
                    || provider.id.to_lowercase().contains(&filter_query)
            })
            .collect();

        let menu_labels = ProviderMenuLabels {
            enable: self.tr("settings.models.providers.enable").into(),
            disable: self.tr("settings.models.providers.disable").into(),
            rename: self.tr("settings.models.providers.rename").into(),
            reset_url: self.tr("settings.models.providers.resetUrl").into(),
            delete: self.tr("settings.models.providers.delete").into(),
        };
        let view_weak = cx.entity().downgrade();

        let mut list = v_flex()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .id("models-provider-list")
            .p_2()
            .gap_1();

        if filtered_providers.is_empty() {
            list = list.child(
                v_flex()
                    .id("models-providers-no-matches")
                    .w_full()
                    .items_center()
                    .px_2p5()
                    .py_6()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_center()
                            .text_color(muted)
                            .child(self.tr("settings.models.providers.noMatches")),
                    )
                    .child(
                        Button::new("models-clear-provider-filter")
                            .label(self.tr("settings.models.defaults.clear"))
                            .outline()
                            .xsmall()
                            .compact()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.models.clear_provider_filter(window, cx);
                                cx.notify();
                            })),
                    ),
            );
        } else {
            let row_handles: Vec<FocusHandle> = filtered_providers
                .iter()
                .map(|provider| {
                    window
                        .use_keyed_state(
                            format!("model-provider-row-focus-{}", provider.id),
                            cx,
                            |_, cx| cx.focus_handle(),
                        )
                        .read(cx)
                        .clone()
                })
                .collect();
            let row_count = row_handles.len();

            for (ix, provider) in filtered_providers.into_iter().enumerate() {
                let provider_id = provider.id.clone();
                let select_id = provider_id.clone();
                let selected =
                    self.models.selected_provider_id.as_deref() == Some(provider_id.as_str());
                let protocol_text = self.tr(protocol_label_key(provider.protocol));
                let subtitle = if provider.enabled {
                    let enabled_models = provider.models.iter().filter(|m| m.enabled()).count();
                    let total_models = provider.models.len();
                    self.tr_args(
                        "settings.models.providers.summary",
                        &[
                            ("protocol", &protocol_text),
                            ("enabled", &enabled_models.to_string()),
                            ("total", &total_models.to_string()),
                        ],
                    )
                } else {
                    self.tr_args(
                        "settings.models.providers.summaryDisabled",
                        &[("protocol", &protocol_text)],
                    )
                };

                let row_aria: SharedString = format!("{} · {}", provider.name, subtitle).into();
                let menu_view = view_weak.clone();
                let menu_provider_id = provider_id.clone();
                let menu_enabled = provider.enabled;
                let row_labels = menu_labels.clone();

                let row_handle = row_handles[ix].clone();
                let prev_handle =
                    (row_count > 1).then(|| row_handles[(ix + row_count - 1) % row_count].clone());
                let next_handle =
                    (row_count > 1).then(|| row_handles[(ix + 1) % row_count].clone());
                let first_handle = (row_count > 1).then(|| row_handles[0].clone());
                let last_handle = (row_count > 1).then(|| row_handles[row_count - 1].clone());

                let row = BaseButton::new(format!("model-provider-row-{provider_id}"))
                    .accessibility_label(row_aria)
                    .selected(selected)
                    .aria_selected(selected)
                    .track_focus(&row_handle)
                    .w_full()
                    .min_w_0()
                    .flex_col()
                    .items_stretch()
                    .justify_start()
                    .line_height(relative(1.25))
                    .px_2p5()
                    .py_2()
                    .gap_0p5()
                    .rounded(radius)
                    .border_1()
                    .border_color(transparent)
                    .styles(move |styles| {
                        styles.selected(move |style| {
                            style.bg(sidebar_accent).text_color(sidebar_accent_fg)
                        })
                    })
                    .hover(move |style| {
                        if selected {
                            style
                        } else {
                            style.bg(list_hover)
                        }
                    })
                    .focus_visible(move |style| style.border_color(ring))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.models_select_provider(&select_id, window, cx);
                    }))
                    .on_key_down(move |event, window, cx| {
                        if event.keystroke.modifiers.number_of_modifiers() != 0 {
                            return;
                        }
                        let target = match event.keystroke.key.as_str() {
                            "down" => next_handle.as_ref(),
                            "up" => prev_handle.as_ref(),
                            "home" => first_handle.as_ref(),
                            "end" => last_handle.as_ref(),
                            _ => None,
                        };
                        if let Some(target) = target {
                            window.focus(target, cx);
                            window.prevent_default();
                            cx.stop_propagation();
                        }
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .when(selected, |this| this.font_semibold())
                            .when(!selected, |this| this.font_medium())
                            .when(!provider.enabled && !selected, |this| {
                                this.text_color(muted)
                            })
                            .child(provider.name.clone()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(subtitle),
                    )
                    .context_menu(move |menu, _, _| {
                        build_provider_menu(
                            menu,
                            menu_view.clone(),
                            menu_provider_id.clone(),
                            menu_enabled,
                            None,
                            row_labels.clone(),
                            true,
                        )
                    });

                list = list.child(row);
            }
        }

        v_flex()
            .id("models-provider-sidebar")
            .w(rems(13.))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .border_r_1()
            .border_color(border)
            .when(show_filter, |this| {
                let placeholder: SharedString = self
                    .tr("settings.models.providers.filterPlaceholder")
                    .into();
                this.child(
                    div()
                        .flex_shrink_0()
                        .p_2()
                        .border_b_1()
                        .border_color(border)
                        .child(
                            Input::new(&self.models.provider_filter_input)
                                .id("models-provider-filter")
                                .aria_label(placeholder)
                                .small()
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).small().text_color(muted))
                                .w_full(),
                        ),
                )
            })
            .child(list)
            .child(
                div()
                    .flex_shrink_0()
                    .p_2()
                    .border_t_1()
                    .border_color(border)
                    .child(
                        h_flex().flex_shrink_0().items_center().gap_2().child(
                            Button::new("models-add-provider")
                                .icon(IconName::Plus)
                                .label(self.tr("settings.models.providers.addButton"))
                                .outline()
                                .small()
                                .w_full()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_add_provider_dialog(None, window, cx);
                                })),
                        ),
                    ),
            )
            .test_support()
            .into_any_element()
    }

    /// 渲染右侧提供商详情工作区（头栏、禁用横幅、连接区与模型列表）。
    ///
    /// 参数：`cx` - `SettingsShell` 视图上下文。
    /// 返回：右侧详情工作区滚动容器。
    pub(super) fn render_models_provider_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(provider) = self
            .models
            .selected_provider_id
            .as_deref()
            .and_then(|id| self.models.config.providers.iter().find(|p| p.id == id))
            .cloned()
        else {
            return div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .px_6()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(self.tr("settings.models.providers.selectPrompt"))
                .into_any_element();
        };

        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let provider_id = provider.id.clone();
        let toggle_id = provider_id.clone();
        let protocol_label = self.tr(protocol_label_key(provider.protocol));
        let more_label: SharedString = self.tr("settings.models.providers.moreActions").into();
        let toggle_label: SharedString = self.tr("settings.models.providers.enableToggle").into();

        let live_base_url = self
            .models
            .base_url_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let reset_url = find_preset_for_provider(&provider).map(|preset| {
            let enabled = live_base_url != preset.default_base_url;
            (preset.default_base_url.to_string(), enabled)
        });

        let menu_labels = ProviderMenuLabels {
            enable: self.tr("settings.models.providers.enable").into(),
            disable: self.tr("settings.models.providers.disable").into(),
            rename: self.tr("settings.models.providers.rename").into(),
            reset_url: self.tr("settings.models.providers.resetUrl").into(),
            delete: self.tr("settings.models.providers.delete").into(),
        };
        let menu_view = cx.entity().downgrade();
        let menu_provider_id = provider_id.clone();
        let menu_enabled = provider.enabled;

        let header = v_flex()
            .flex_shrink_0()
            .px_6()
            .pt_5()
            .pb_4()
            .gap_2p5()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_base()
                                    .font_semibold()
                                    .text_color(cx.theme().foreground)
                                    .child(provider.name.clone()),
                            )
                            .child(Tag::secondary().outline().small().child(protocol_label))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_xs()
                                    .text_color(muted)
                                    .child(provider.id.clone()),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .child(
                                Switch::new(format!("model-provider-switch-{provider_id}"))
                                    .checked(provider.enabled)
                                    .small()
                                    .accessibility_label(toggle_label)
                                    .on_change(cx.listener(
                                        move |this, checked: &bool, window, cx| {
                                            this.models_toggle_provider(
                                                &toggle_id, *checked, window, cx,
                                            );
                                        },
                                    )),
                            )
                            .child(
                                Button::new(format!("model-provider-more-{provider_id}"))
                                    .icon(IconName::Ellipsis)
                                    .ghost()
                                    .small()
                                    .accessibility_label(more_label.clone())
                                    .tooltip(more_label)
                                    .dropdown_menu_with_anchor(
                                        Anchor::TopRight,
                                        move |menu, _, _| {
                                            build_provider_menu(
                                                menu,
                                                menu_view.clone(),
                                                menu_provider_id.clone(),
                                                menu_enabled,
                                                reset_url.clone(),
                                                menu_labels.clone(),
                                                false,
                                            )
                                        },
                                    ),
                            ),
                    ),
            )
            .when(!provider.enabled, |this| {
                let disabled_banner: SharedString =
                    self.tr("settings.models.detail.disabledBanner").into();
                this.child(
                    h_flex()
                        .id("models-provider-disabled-banner")
                        .aria_label(disabled_banner.clone())
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().secondary)
                        .text_color(muted)
                        .child(Icon::new(IconName::Info).small().flex_shrink_0())
                        .child(div().flex_1().min_w_0().text_xs().child(disabled_banner))
                        .test_support(),
                )
            });

        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_y_scrollbar()
            .id(format!("models-provider-detail-{provider_id}"))
            .child(header)
            .child(self.render_models_connection_section(&provider, cx))
            .child(self.render_models_model_list(&provider, cx))
            .into_any_element()
    }

    /// 渲染当前选中提供商的连接配置区（按 `OpenAiCompatible` / `Ollama` 协议分化字段与行内测试连接）。
    ///
    /// 参数：`provider` - 当前选中的提供商配置引用；`cx` - `SettingsShell` 视图上下文。
    /// 返回：连接配置区元素。
    pub(super) fn render_models_connection_section(
        &self,
        provider: &ProviderConfig,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let is_testing = self.models.connection_test.as_ref().is_some_and(|test| {
            test.provider_id == provider.id && matches!(test.status, ConnectionTestStatus::Testing)
        });

        let test_button = Button::new("models-test-connection")
            .label(self.tr("settings.models.connection.test"))
            .outline()
            .small()
            .loading(is_testing)
            .disabled(is_testing)
            .on_click(cx.listener(|this, _, window, cx| {
                this.models_test_connection(window, cx);
            }));

        let url_label_key = match provider.protocol {
            ProviderProtocol::OpenAiCompatible => "settings.models.connection.baseUrlLabel",
            ProviderProtocol::Ollama => "settings.models.connection.ollamaUrlLabel",
        };
        let url_label: SharedString = self.tr(url_label_key).into();
        let base_url_input = Input::new(&self.models.base_url_input)
            .id("models-base-url-input")
            .aria_label(url_label.clone())
            .small()
            .cleanable(true)
            .flex_1()
            .min_w_0();

        let mut fields = v_flex().gap_2p5();
        match provider.protocol {
            ProviderProtocol::OpenAiCompatible => {
                let api_key_label: SharedString =
                    self.tr("settings.models.connection.apiKeyLabel").into();
                fields = fields
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .w_24()
                                    .flex_shrink_0()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(url_label),
                            )
                            .child(base_url_input),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .w_24()
                                    .flex_shrink_0()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(api_key_label.clone()),
                            )
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Input::new(&self.models.api_key_input)
                                            .id("models-api-key-input")
                                            .aria_label(api_key_label)
                                            .small()
                                            .cleanable(true)
                                            .mask_toggle()
                                            .flex_1()
                                            .min_w_0(),
                                    )
                                    .child(test_button),
                            ),
                    );
            }
            ProviderProtocol::Ollama => {
                fields = fields.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .w_24()
                                .flex_shrink_0()
                                .text_sm()
                                .text_color(muted)
                                .child(url_label),
                        )
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(base_url_input)
                                .child(test_button),
                        ),
                );
            }
        }

        let test_result_row = self
            .models
            .connection_test
            .as_ref()
            .filter(|state| state.provider_id == provider.id)
            .map(|state| {
                let (icon_el, text_color, text): (AnyElement, _, String) = match &state.status {
                    ConnectionTestStatus::Testing => (
                        Spinner::new().xsmall().into_any_element(),
                        muted,
                        self.tr("settings.models.connection.testing"),
                    ),
                    ConnectionTestStatus::Success(info) => (
                        Icon::new(IconName::CircleCheck)
                            .small()
                            .text_color(cx.theme().success)
                            .into_any_element(),
                        cx.theme().success,
                        self.tr_args(
                            "settings.models.connection.testSuccess",
                            &[
                                ("count", &info.model_count.to_string()),
                                ("latency", &info.latency_ms.to_string()),
                            ],
                        ),
                    ),
                    ConnectionTestStatus::Failed(error) => (
                        Icon::new(IconName::CircleX)
                            .small()
                            .text_color(cx.theme().danger)
                            .into_any_element(),
                        cx.theme().danger,
                        self.tr_args("settings.models.connection.testFailed", &[("error", error)]),
                    ),
                };
                let aria_text: SharedString = text.clone().into();
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .child(div().w_24().flex_shrink_0())
                    .child(
                        h_flex()
                            .id("models-connection-test-status")
                            .aria_label(aria_text)
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(icon_el)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(text_color)
                                    .child(text),
                            )
                            .test_support(),
                    )
                    .into_any_element()
            });

        v_flex()
            .flex_shrink_0()
            .px_6()
            .py_4()
            .gap_3()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .text_color(cx.theme().foreground)
                    .child(self.tr("settings.models.connection.title")),
            )
            .child(fields)
            .when_some(test_result_row, |this, row| this.child(row))
            .into_any_element()
    }

    /// 渲染当前选中提供商的模型管理区（标题统计、角色分段切换、搜索、获取/手动添加按钮及模型列表）。
    ///
    /// 参数：`provider` - 当前选中的提供商配置引用；`cx` - `SettingsShell` 视图上下文。
    /// 返回：模型列表区元素。
    pub(super) fn render_models_model_list(
        &self,
        provider: &ProviderConfig,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let total_count = provider.models.len();
        let enabled_count = provider.models.iter().filter(|m| m.enabled()).count();
        let list_title = self.tr_args(
            "settings.models.list.title",
            &[
                ("enabled", &enabled_count.to_string()),
                ("total", &total_count.to_string()),
            ],
        );

        let selected_kind_ix = MODEL_KIND_FILTERS
            .iter()
            .position(|kind| *kind == self.models.model_kind_filter)
            .unwrap_or(0);
        let filter_tabs = TabBar::new("models-kind-filter")
            .segmented()
            .small()
            .selected_index(selected_kind_ix)
            .children([
                Tab::new().label(self.tr("settings.models.list.filterAll")),
                Tab::new().label(self.tr("settings.models.list.filterChat")),
                Tab::new().label(self.tr("settings.models.list.filterEmbedding")),
            ])
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                if let Some(filter) = MODEL_KIND_FILTERS.get(*ix) {
                    this.models_set_kind_filter(*filter, cx);
                }
            }));

        let fetch_provider_id = provider.id.clone();
        let manual_provider_id = provider.id.clone();
        let search_placeholder: SharedString =
            self.tr("settings.models.list.searchPlaceholder").into();

        let toolbar = v_flex()
            .flex_shrink_0()
            .px_6()
            .py_4()
            .gap_3()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(cx.theme().foreground)
                            .child(list_title),
                    )
                    .child(filter_tabs),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .when(total_count > 0, |this| {
                        this.child(
                            Input::new(&self.models.model_filter_input)
                                .id("models-model-filter")
                                .aria_label(search_placeholder)
                                .small()
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).small().text_color(muted))
                                .flex_1()
                                .min_w(rems(8.)),
                        )
                    })
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("models-fetch-remote")
                                    .label(self.tr("settings.models.list.fetchButton"))
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_fetch_models_dialog(
                                            fetch_provider_id.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("models-add-manual")
                                    .label(self.tr("settings.models.list.manualAddButton"))
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_manual_add_model_dialog(
                                            manual_provider_id.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            );

        let query = self.models.model_filter.trim().to_lowercase();
        let filtered_models: Vec<&ModelEntryConfig> = provider
            .models
            .iter()
            .filter(|model| {
                let kind_match = match self.models.model_kind_filter {
                    ModelKindFilter::All => true,
                    ModelKindFilter::Chat => matches!(model, ModelEntryConfig::Chat { .. }),
                    ModelKindFilter::Embedding => {
                        matches!(model, ModelEntryConfig::Embedding { .. })
                    }
                };
                if !kind_match {
                    return false;
                }
                if query.is_empty() {
                    return true;
                }
                model.name().to_lowercase().contains(&query)
                    || model
                        .effective_display_name()
                        .to_lowercase()
                        .contains(&query)
            })
            .collect();

        let body = if provider.models.is_empty() {
            div()
                .id("models-list-empty")
                .px_6()
                .py_8()
                .text_sm()
                .text_color(muted)
                .child(self.tr("settings.models.list.empty"))
                .into_any_element()
        } else if filtered_models.is_empty() {
            h_flex()
                .id("models-list-no-matches")
                .px_6()
                .py_8()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child(self.tr("settings.models.list.noMatches")),
                )
                .child(
                    Button::new("models-clear-model-filter")
                        .label(self.tr("settings.models.defaults.clear"))
                        .outline()
                        .xsmall()
                        .compact()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.models.model_filter.clear();
                            this.models.model_kind_filter = ModelKindFilter::All;
                            this.models
                                .model_filter_input
                                .update(cx, |state, cx| state.set_value("", window, cx));
                            cx.notify();
                        })),
                )
                .into_any_element()
        } else {
            let row_labels = ModelRowLabels {
                default_chat_tag: self.tr("settings.models.list.defaultChatTag").into(),
                default_embedding_tag: self.tr("settings.models.list.defaultEmbeddingTag").into(),
                kind_chat: self.tr("settings.models.kinds.chat").into(),
                kind_embedding: self.tr("settings.models.kinds.embedding").into(),
                set_default_chat: self.tr("settings.models.list.setDefaultChat").into(),
                set_default_embedding: self.tr("settings.models.list.setDefaultEmbedding").into(),
                edit_tooltip: self.tr("settings.models.list.editTooltip").into(),
                edit_action: self.tr("settings.models.list.editAction").into(),
                remove_action: self.tr("settings.models.list.removeAction").into(),
                more_actions: self.tr("settings.models.list.moreActions").into(),
                enable_toggle: self.tr("settings.models.list.enableToggle").into(),
                tools_short: self.tr("settings.models.capabilities.toolsShort").into(),
                reasoning_short: self
                    .tr("settings.models.capabilities.reasoningShort")
                    .into(),
                output_dimensions_short: self
                    .tr("settings.models.capabilities.outputDimensionsShort")
                    .into(),
                not_available: self.tr("common.notAvailable").into(),
            };
            let mut rows = v_flex().w_full().min_w_0();
            for model in filtered_models {
                rows = rows.child(self.render_model_row(
                    &provider.id,
                    provider.enabled,
                    model,
                    &row_labels,
                    cx,
                ));
            }
            rows.into_any_element()
        };

        v_flex()
            .flex_1()
            .min_w_0()
            .child(toolbar)
            .child(body)
            .into_any_element()
    }

    /// 渲染单条模型行（名称 + 活跃默认徽标 + 元数据窄列 + 始终可见的编辑/更多/启用开关）。
    ///
    /// 参数：`provider_id` - 所属提供商 ID；`provider_enabled` - 所属提供商是否启用；
    /// `model` - 模型条目配置；`labels` - 共享本地化文案；`cx` - `SettingsShell` 视图上下文。
    /// 返回：单条模型行元素。
    pub(super) fn render_model_row(
        &self,
        provider_id: &str,
        provider_enabled: bool,
        model: &ModelEntryConfig,
        labels: &ModelRowLabels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let list_hover = cx.theme().list_hover;
        let mono = cx.theme().mono_font_family.clone();

        let model_name = model.name().to_string();
        let display_name = model.effective_display_name().to_string();
        let show_raw_subline =
            !model.display_name().trim().is_empty() && display_name != model_name;
        let full_id = format!("{provider_id}/{model_name}");

        let (slot, kind_label, default_tag_label, set_default_label, active_default_ref) =
            match model {
                ModelEntryConfig::Chat { .. } => (
                    DefaultSlot::Chat,
                    labels.kind_chat.clone(),
                    labels.default_chat_tag.clone(),
                    labels.set_default_chat.clone(),
                    self.models.config.defaults.chat_model.trim(),
                ),
                ModelEntryConfig::Embedding { .. } => (
                    DefaultSlot::Embedding,
                    labels.kind_embedding.clone(),
                    labels.default_embedding_tag.clone(),
                    labels.set_default_embedding.clone(),
                    self.models.config.defaults.embedding_model.trim(),
                ),
            };
        let is_active_default =
            provider_enabled && model.enabled() && active_default_ref == full_id;
        let can_set_default = provider_enabled && model.enabled();

        let meta_summary = self.format_model_metadata_summary(model, labels);
        let row_aria: SharedString =
            format!("{display_name} · {kind_label} · {meta_summary}").into();

        let menu_labels = ModelRowMenuLabels {
            set_default: set_default_label,
            edit: labels.edit_action.clone(),
            remove: labels.remove_action.clone(),
        };
        let view_weak = cx.entity().downgrade();

        let edit_provider = provider_id.to_string();
        let edit_model = model_name.clone();
        let menu_target = ModelRowMenuContext {
            provider_id: provider_id.to_string(),
            model_name: model_name.clone(),
            slot,
            can_set_default,
            is_current_default: is_active_default,
        };
        let more_view = view_weak.clone();
        let more_target = menu_target.clone();
        let more_labels = menu_labels.clone();
        let toggle_provider = provider_id.to_string();
        let toggle_model = model_name.clone();

        h_flex()
            .id(format!("model-row-{provider_id}-{model_name}"))
            .aria_label(row_aria)
            .w_full()
            .min_w_0()
            .px_6()
            .py_2p5()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(border)
            .hover(move |style| style.bg(list_hover))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_medium()
                                    .when(!model.enabled(), |this| this.text_color(muted))
                                    .child(display_name),
                            )
                            .when(is_active_default, |this| {
                                this.child(
                                    div().flex_shrink_0().child(
                                        Tag::secondary()
                                            .outline()
                                            .small()
                                            .child(default_tag_label.clone()),
                                    ),
                                )
                            }),
                    )
                    .when(show_raw_subline, |this| {
                        this.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(mono)
                                .text_xs()
                                .text_color(muted)
                                .child(model_name.clone()),
                        )
                    }),
            )
            .child(
                v_flex()
                    .w(rems(8.5))
                    .flex_shrink_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(muted)
                            .child(kind_label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(meta_summary),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(format!("model-edit-{provider_id}-{model_name}"))
                            .icon(IconName::Settings)
                            .ghost()
                            .xsmall()
                            .accessibility_label(labels.edit_tooltip.clone())
                            .tooltip(labels.edit_tooltip.clone())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_edit_model_dialog(
                                    edit_provider.clone(),
                                    edit_model.clone(),
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new(format!("model-more-{provider_id}-{model_name}"))
                            .icon(IconName::Ellipsis)
                            .ghost()
                            .xsmall()
                            .accessibility_label(labels.more_actions.clone())
                            .tooltip(labels.more_actions.clone())
                            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                                build_model_row_menu(
                                    menu,
                                    more_view.clone(),
                                    more_target.clone(),
                                    more_labels.clone(),
                                )
                            }),
                    )
                    .child(
                        Switch::new(format!("model-switch-{provider_id}-{model_name}"))
                            .checked(model.enabled())
                            .small()
                            .accessibility_label(labels.enable_toggle.clone())
                            .on_change(cx.listener(move |this, checked: &bool, window, cx| {
                                this.models_toggle_model(
                                    &toggle_provider,
                                    &toggle_model,
                                    *checked,
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
            .test_support()
            .context_menu(move |menu, _, _| {
                build_model_row_menu(
                    menu,
                    view_weak.clone(),
                    menu_target.clone(),
                    menu_labels.clone(),
                )
            })
            .into_any_element()
    }

    /// 构造模型行元数据窄列的简明能力/规格摘要（如 `"工具 · 思考"` 或 `"1024d · 余弦相似度"`）。
    fn format_model_metadata_summary(
        &self,
        model: &ModelEntryConfig,
        labels: &ModelRowLabels,
    ) -> String {
        let mut parts: Vec<String> = Vec::new();
        match model {
            ModelEntryConfig::Chat { config, .. } => {
                if config.capabilities.contains(&ChatCapability::Tools) {
                    parts.push(labels.tools_short.to_string());
                }
                if config.capabilities.contains(&ChatCapability::Reasoning) {
                    parts.push(labels.reasoning_short.to_string());
                }
            }
            ModelEntryConfig::Embedding { config, .. } => {
                if let Some(dim) = config.dimensions.filter(|&d| d > 0) {
                    parts.push(self.tr_args(
                        "settings.models.list.dimensionsShort",
                        &[("dimensions", &dim.to_string())],
                    ));
                } else if config
                    .capabilities
                    .contains(&EmbeddingCapability::OutputDimensions)
                {
                    parts.push(labels.output_dimensions_short.to_string());
                }
                if let Some(sim_key) = similarity_label_key(config.similarity) {
                    parts.push(self.tr(sim_key));
                }
            }
        }
        if parts.is_empty() {
            labels.not_available.to_string()
        } else {
            parts.join(" · ")
        }
    }
}

/// 组装提供商操作菜单（供侧栏右键菜单与详情头栏 `⋯` 下拉菜单共用）。
fn build_provider_menu(
    mut menu: PopupMenu,
    view: WeakEntity<SettingsShell>,
    provider_id: String,
    enabled: bool,
    reset_url: Option<(String, bool)>,
    labels: ProviderMenuLabels,
    include_toggle: bool,
) -> PopupMenu {
    if include_toggle {
        let toggle_view = view.clone();
        let toggle_id = provider_id.clone();
        let toggle_label = if enabled {
            labels.disable
        } else {
            labels.enable
        };
        menu = menu.item(
            PopupMenuItem::new(toggle_label).on_click(move |_, window, cx| {
                let _ = toggle_view.update(cx, |this, cx| {
                    this.models_toggle_provider(&toggle_id, !enabled, window, cx);
                });
            }),
        );
    }

    let rename_view = view.clone();
    let rename_id = provider_id.clone();
    menu = menu.item(
        PopupMenuItem::new(labels.rename)
            .icon(Icon::empty().data(PENCIL_SVG))
            .on_click(move |_, window, cx| {
                let _ = rename_view.update(cx, |this, cx| {
                    this.open_rename_provider_dialog(rename_id.clone(), window, cx);
                });
            }),
    );

    if let Some((default_url, can_reset)) = reset_url {
        let reset_view = view.clone();
        let reset_id = provider_id.clone();
        menu = menu.item(
            PopupMenuItem::new(labels.reset_url)
                .icon(IconName::RotateCw)
                .disabled(!can_reset)
                .on_click(move |_, window, cx| {
                    let _ = reset_view.update(cx, |this, cx| {
                        this.models_reset_provider_url(&reset_id, &default_url, window, cx);
                    });
                }),
        );
    }

    let delete_view = view;
    let delete_id = provider_id;
    menu.separator().item(
        PopupMenuItem::new(labels.delete)
            .icon(Icon::empty().data(TRASH_SVG))
            .danger()
            .on_click(move |_, window, cx| {
                let _ = delete_view.update(cx, |this, cx| {
                    this.open_delete_provider_dialog(delete_id.clone(), window, cx);
                });
            }),
    )
}

/// 组装单条模型行操作菜单（供行尾 `⋯` 下拉菜单与行右键菜单共用）。
fn build_model_row_menu(
    menu: PopupMenu,
    view: WeakEntity<SettingsShell>,
    target: ModelRowMenuContext,
    labels: ModelRowMenuLabels,
) -> PopupMenu {
    let default_view = view.clone();
    let default_slot = target.slot;
    let default_full_id = format!("{}/{}", target.provider_id, target.model_name);
    let edit_view = view.clone();
    let edit_provider = target.provider_id.clone();
    let edit_model = target.model_name.clone();
    let remove_view = view;
    let remove_provider = target.provider_id;
    let remove_model = target.model_name;

    menu.item(
        PopupMenuItem::new(labels.set_default)
            .icon(IconName::Star)
            .disabled(!target.can_set_default || target.is_current_default)
            .on_click(move |_, window, cx| {
                let _ = default_view.update(cx, |this, cx| {
                    this.models_set_default(default_slot, default_full_id.clone(), window, cx);
                });
            }),
    )
    .item(
        PopupMenuItem::new(labels.edit)
            .icon(Icon::empty().data(PENCIL_SVG))
            .on_click(move |_, window, cx| {
                let _ = edit_view.update(cx, |this, cx| {
                    this.open_edit_model_dialog(
                        edit_provider.clone(),
                        edit_model.clone(),
                        window,
                        cx,
                    );
                });
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new(labels.remove)
            .icon(Icon::empty().data(TRASH_SVG))
            .danger()
            .on_click(move |_, window, cx| {
                let _ = remove_view.update(cx, |this, cx| {
                    this.models_delete_model(&remove_provider, &remove_model, window, cx);
                });
            }),
    )
}

/// 判断配置中是否存在属于指定全局默认槽位且所属提供商与模型均已启用的可用模型。
fn has_enabled_models_for_slot(config: &ModelConfigSettings, slot: DefaultSlot) -> bool {
    config
        .providers
        .iter()
        .filter(|p| p.enabled)
        .flat_map(|p| p.models.iter())
        .filter(|m| m.enabled())
        .any(|m| {
            matches!(
                (slot, m),
                (DefaultSlot::Chat, ModelEntryConfig::Chat { .. })
                    | (DefaultSlot::Embedding, ModelEntryConfig::Embedding { .. })
            )
        })
}

/// 返回通信协议对应的 i18n 键。
fn protocol_label_key(protocol: ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::OpenAiCompatible => "settings.models.protocols.openaiCompatible",
        ProviderProtocol::Ollama => "settings.models.protocols.ollama",
    }
}

/// 返回向量相似度枚举对应的 i18n 键（未知枚举值返回 `None`）。
fn similarity_label_key(similarity: ModelSimilarity) -> Option<&'static str> {
    match similarity {
        ModelSimilarity::Cosine => Some("settings.models.similarities.cosine"),
        ModelSimilarity::DotProduct => Some("settings.models.similarities.dot_product"),
        ModelSimilarity::Euclidean => Some("settings.models.similarities.euclidean"),
        ModelSimilarity::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        px, size, AnyWindowHandle, AppContext as _, Bounds, Entity, Point, Role, TestAppContext,
        WindowBounds, WindowOptions,
    };
    use hare_core::builtin_plugin::config::model_config::ModelConfigComponent;
    use hare_core::core::agent::AgentHistoryStore;
    use hare_core::core::config::ConfigManager;
    use hare_core::core::i18n::I18nManager;
    use hare_core::core::model::{
        ModelConfigSettings, ModelDefaultsSettings, ModelEntryConfig, ProviderConfig,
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

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    /// RAII 临时配置目录守卫，测试结束时自动清理。
    struct TempConfigDir(PathBuf);

    impl TempConfigDir {
        fn new() -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hare-models-render-test-{}-{seq}",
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

    fn open_models_settings_window(
        cx: &mut TestAppContext,
        initial: ModelConfigSettings,
    ) -> (
        TempConfigDir,
        AnyWindowHandle,
        Entity<SettingsShell>,
        Arc<AppState>,
    ) {
        let temp_dir = TempConfigDir::new();
        let state = build_test_app_state(temp_dir.0.clone(), initial);
        // ModelsPage 的写盘在 hare_core::runtime 线程执行并跨线程唤醒 GPUI oneshot；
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
            crate::settings::register_keybindings(cx);
            crate::theme::apply_global_theme(&state_for_init, &host_for_init, cx);
        });

        let state_for_view = state.clone();
        let host_for_view = host;
        let open_task = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(920.), px(580.)),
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

    #[gpui_kit::test]
    fn models_page_empty_state_shows_quick_presets_when_no_providers(cx: &mut TestAppContext) {
        let (_dir, handle, _view, _state) =
            open_models_settings_window(cx, ModelConfigSettings::default());

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);

            let chat_sel = window.find("models-default-chat-select");
            let emb_sel = window.find("models-default-embedding-select");
            assert!(chat_sel.visible());
            assert!(emb_sel.visible());
            assert!(chat_sel.bounds().right() < emb_sel.bounds().left());
            assert!(emb_sel.bounds().right() <= px(920.));
            assert!(window.try_find("models-default-chat-warning").is_none());
            assert!(window
                .try_find("models-default-embedding-warning")
                .is_none());
            assert!(window.try_find("models-provider-sidebar").is_none());

            let empty_state = window.find("models-empty-state");
            assert!(empty_state.visible());
            assert!(empty_state.label().is_some_and(|l| !l.trim().is_empty()));

            for id in [
                "models-empty-preset-openai",
                "models-empty-preset-deepseek",
                "models-empty-preset-openrouter",
                "models-empty-preset-siliconflow",
                "models-empty-preset-ollama",
                "models-empty-preset-lmstudio",
                "models-empty-custom",
            ] {
                let btn = window.find(id);
                assert!(btn.visible(), "{id} 应可见");
                assert!(btn.bounds().size.width > px(0.), "{id} 宽度应大于 0");
                assert!(btn.bounds().right() <= px(920.), "{id} 不应溢出窗口右侧");
            }
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn models_page_displays_provider_detail_hides_api_key_for_ollama_and_flags_stale_default(
        cx: &mut TestAppContext,
    ) {
        let mut deepseek_chat = ModelEntryConfig::chat("deepseek-chat");
        if let ModelEntryConfig::Chat { display_name, .. } = &mut deepseek_chat {
            *display_name = "DeepSeek Chat".to_string();
        }
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings {
                chat_model: "deepseek/deepseek-chat".to_string(),
                embedding_model: String::new(),
            },
            providers: vec![
                ProviderConfig {
                    id: "deepseek".to_string(),
                    name: "DeepSeek".to_string(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "https://api.deepseek.com/v1".to_string(),
                    api_key: "sk-test-secret".to_string(),
                    enabled: false,
                    models: vec![deepseek_chat],
                },
                ProviderConfig {
                    id: "ollama".to_string(),
                    name: "Ollama".to_string(),
                    protocol: ProviderProtocol::Ollama,
                    base_url: "http://localhost:11434".to_string(),
                    api_key: String::new(),
                    enabled: true,
                    models: vec![
                        ModelEntryConfig::chat("qwen3:8b"),
                        ModelEntryConfig::embedding("bge-m3"),
                    ],
                },
            ],
        };

        let (_dir, handle, _view, state) = open_models_settings_window(cx, initial);
        let expected_warning = {
            let i18n = state.get_i18n_manager();
            i18n.t(
                &i18n.current_language(),
                "settings.models.defaults.staleWarning",
            )
        };

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);

            // 1. 失效全局默认告警文本与快捷清除按钮明确呈现
            let warning = window.find("models-default-chat-warning");
            assert!(warning.visible());
            assert_eq!(warning.label(), Some(expected_warning.as_str()));
            assert!(window.find("models-default-chat-clear").visible());
            assert!(window
                .try_find("models-default-embedding-warning")
                .is_none());

            // 仅 2 家提供商时不展示左侧筛选框（>= 4 才显示）
            assert!(window.try_find("models-provider-filter").is_none());

            // 2. 初始选中停用中的 deepseek：展示地址、密钥、停用横幅与稳定领域 ID 模型行
            let sidebar = window.find("models-provider-sidebar");
            assert!(sidebar.visible());
            assert!(window.find("model-provider-row-deepseek").visible());
            assert!(window.find("model-provider-row-ollama").visible());
            assert!(window.find("models-add-provider").visible());
            assert!(window.find("models-provider-disabled-banner").visible());
            let base_url_input = window.find("models-base-url-input");
            assert_eq!(base_url_input.value(), Some("https://api.deepseek.com/v1"));
            assert!(base_url_input.bounds().left() >= sidebar.bounds().right());
            assert!(window.find("models-api-key-input").visible());
            let test_btn = window.find("models-test-connection");
            assert!(test_btn.visible());
            assert!(test_btn.bounds().right() <= px(920.));
            assert!(window.find("model-row-deepseek-deepseek-chat").visible());
            assert!(window.find("model-edit-deepseek-deepseek-chat").visible());
            assert!(window.find("model-more-deepseek-deepseek-chat").visible());
            let switch_snap = window.find("model-switch-deepseek-deepseek-chat");
            assert!(switch_snap.visible());
            assert!(switch_snap.bounds().right() <= px(920.));

            // 3. 点击选中 Ollama：隐藏 API Key，仅保留服务地址与行内测试连接按钮
            window.click("model-provider-row-ollama", cx);
            assert!(window.try_find("models-provider-disabled-banner").is_none());
            assert!(window.try_find("models-api-key-input").is_none());
            let ollama_url = window.find("models-base-url-input");
            assert_eq!(ollama_url.value(), Some("http://localhost:11434"));
            let ollama_test = window.find("models-test-connection");
            assert!(ollama_test.visible());
            assert!(ollama_url.bounds().right() < ollama_test.bounds().left());
            assert!(window.find("model-row-ollama-qwen3:8b").visible());
            assert!(window.find("model-row-ollama-bge-m3").visible());

            // 4. 点击快捷清除失效默认后，告警行立即收敛消失
            window.click("models-default-chat-clear", cx);
            assert!(window.try_find("models-default-chat-warning").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn models_page_conditional_filters_kind_tabs_and_switches_behave_cleanly(
        cx: &mut TestAppContext,
    ) {
        let provider = |id: &str, name: &str, protocol: ProviderProtocol, models| ProviderConfig {
            id: id.to_string(),
            name: name.to_string(),
            protocol,
            base_url: "https://api.example.com/v1".to_string(),
            api_key: String::new(),
            enabled: true,
            models,
        };
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings {
                chat_model: "ollama/qwen3:8b".to_string(),
                embedding_model: "ollama/bge-m3".to_string(),
            },
            providers: vec![
                provider(
                    "ollama",
                    "Ollama",
                    ProviderProtocol::Ollama,
                    vec![
                        ModelEntryConfig::chat("qwen3:8b"),
                        ModelEntryConfig::embedding("bge-m3"),
                    ],
                ),
                provider(
                    "openai",
                    "OpenAI",
                    ProviderProtocol::OpenAiCompatible,
                    vec![ModelEntryConfig::chat("gpt-4o")],
                ),
                provider(
                    "deepseek",
                    "DeepSeek",
                    ProviderProtocol::OpenAiCompatible,
                    vec![ModelEntryConfig::chat("deepseek-chat")],
                ),
                provider(
                    "openrouter",
                    "OpenRouter",
                    ProviderProtocol::OpenAiCompatible,
                    vec![ModelEntryConfig::chat("openai/gpt-4o")],
                ),
            ],
        };

        let (_dir, handle, view, _state) = open_models_settings_window(cx, initial);

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);

            // >= 4 家提供商时展示侧栏筛选框；输入关键词后仅保留匹配提供商
            assert!(window.find("models-provider-filter").visible());
            window.click("models-provider-filter", cx);
            assert_eq!(window.find("models-provider-filter").focused(), Some(true));
            window.input("openr", cx);
            assert_eq!(window.find("models-provider-filter").value(), Some("openr"));
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(view.read(cx).models.provider_filter, "openr");
            assert!(window.try_find("model-provider-row-ollama").is_none());
            assert!(window.find("model-provider-row-openrouter").visible());
            window.click("models-provider-filter", cx);
            for _ in 0..5 {
                window.press("backspace", cx);
            }
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("model-provider-row-ollama").visible());

            // 角色分段筛选：切换到「向量」（下标 2）仅保留 embedding 模型
            window.within("models-kind-filter").click(2usize, cx);
            assert!(window.try_find("model-row-ollama-qwen3:8b").is_none());
            assert!(window.find("model-row-ollama-bge-m3").visible());

            // 搜索词造成无匹配后，点击清除筛选按钮可同时复位角色与搜索条件
            window.click("models-model-filter", cx);
            window.input("nonexistent", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("model-row-ollama-bge-m3").is_none());
            window.click("models-clear-model-filter", cx);
            assert!(window.find("model-row-ollama-qwen3:8b").visible());
            assert!(window.find("model-row-ollama-bge-m3").visible());

            // 关闭活跃默认模型开关：模型保留且顶部立即弹出失效告警
            assert!(window.try_find("models-default-chat-warning").is_none());
            window.click("model-switch-ollama-qwen3:8b", cx);
            assert!(window.find("models-default-chat-warning").visible());
        })
        .unwrap();

        cx.update(|cx| {
            assert!(!view.read(cx).models.config.providers[0].models[0].enabled());
        });
    }

    #[gpui_kit::test]
    fn models_page_clears_stale_provider_filter_when_providers_drop_below_threshold(
        cx: &mut TestAppContext,
    ) {
        let provider = |id: &str, name: &str, protocol: ProviderProtocol| ProviderConfig {
            id: id.to_string(),
            name: name.to_string(),
            protocol,
            base_url: "https://api.example.com/v1".to_string(),
            api_key: String::new(),
            enabled: true,
            models: vec![ModelEntryConfig::chat("model-1")],
        };
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![
                provider("ollama", "Ollama", ProviderProtocol::Ollama),
                provider("openai", "OpenAI", ProviderProtocol::OpenAiCompatible),
                provider("deepseek", "DeepSeek", ProviderProtocol::OpenAiCompatible),
                provider(
                    "openrouter",
                    "OpenRouter",
                    ProviderProtocol::OpenAiCompatible,
                ),
            ],
        };

        let (_dir, handle, view, _state) = open_models_settings_window(cx, initial);

        // 1. >= 4 家时输入无匹配过滤词，可点击侧栏空态 Clear 按钮一键清除
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("models-provider-filter", cx);
            window.input("zzzz", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("model-provider-row-openrouter").is_none());
            window.click("models-clear-provider-filter", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(view.read(cx).models.provider_filter, "");
            assert!(window.find("model-provider-row-ollama").visible());
            assert!(window.find("model-provider-row-openrouter").visible());

            // 2. 输入有效筛选词 "openr" 后删除 1 家提供商使总数降到 3 家（< 4）
            window.click("models-provider-filter", cx);
            window.input("openr", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(view.read(cx).models.provider_filter, "openr");
            assert!(window.try_find("model-provider-row-ollama").is_none());
            assert!(window.find("model-provider-row-openrouter").visible());

            view.update(cx, |shell, cx| {
                shell.models_delete_provider("openai", window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("models-provider-filter").is_none());
            assert_eq!(view.read(cx).models.provider_filter, "");
            assert_eq!(
                view.read(cx).models.provider_filter_input.read(cx).value(),
                ""
            );
            assert!(window.find("model-provider-row-ollama").visible());
            assert!(window.find("model-provider-row-deepseek").visible());
            assert!(window.find("model-provider-row-openrouter").visible());

            // 3. 即使底层 state 残余筛选字符串，< 4 家提供商下也绝不隐藏任何行
            view.update(cx, |shell, cx| {
                shell.models.provider_filter = "openr".to_string();
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.find("model-provider-row-ollama").visible());
            assert!(window.find("model-provider-row-deepseek").visible());
            assert!(window.find("model-provider-row-openrouter").visible());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn models_page_provider_rows_support_keyboard_focus_and_activation(cx: &mut TestAppContext) {
        let initial = ModelConfigSettings {
            defaults: ModelDefaultsSettings::default(),
            providers: vec![
                ProviderConfig {
                    id: "deepseek".to_string(),
                    name: "DeepSeek".to_string(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "https://api.deepseek.com/v1".to_string(),
                    api_key: "sk-ds".to_string(),
                    enabled: true,
                    models: vec![ModelEntryConfig::chat("deepseek-chat")],
                },
                ProviderConfig {
                    id: "ollama".to_string(),
                    name: "Ollama".to_string(),
                    protocol: ProviderProtocol::Ollama,
                    base_url: "http://localhost:11434".to_string(),
                    api_key: String::new(),
                    enabled: true,
                    models: vec![ModelEntryConfig::chat("qwen3:8b")],
                },
                ProviderConfig {
                    id: "openrouter".to_string(),
                    name: "OpenRouter".to_string(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "https://openrouter.ai/api/v1".to_string(),
                    api_key: "sk-or".to_string(),
                    enabled: true,
                    models: vec![ModelEntryConfig::chat("openai/gpt-4o")],
                },
            ],
        };

        let (_dir, handle, view, _state) = open_models_settings_window(cx, initial);

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);

            let deepseek_row = window.find("model-provider-row-deepseek");
            assert_eq!(deepseek_row.role(), Some(Role::Button));
            assert_eq!(deepseek_row.selected(), Some(true));
            assert_eq!(
                window.find("model-provider-row-ollama").selected(),
                Some(false)
            );

            // Tab 焦点遍历必须能到达左侧提供商列表首行
            let mut reached_first_row = false;
            for _ in 0..40 {
                window.press("tab", cx);
                if window.find("model-provider-row-deepseek").focused() == Some(true) {
                    reached_first_row = true;
                    break;
                }
            }
            assert!(reached_first_row, "Tab 遍历应能到达左侧提供商行");

            // 上方向键在首行可回绕到末行；再按 Down 回到首行
            window.press("up", cx);
            assert_eq!(
                window.find("model-provider-row-openrouter").focused(),
                Some(true)
            );
            window.press("down", cx);
            assert_eq!(
                window.find("model-provider-row-deepseek").focused(),
                Some(true)
            );

            // Down 移动到 Ollama 行后按 Enter 激活切换
            window.press("down", cx);
            assert_eq!(
                window.find("model-provider-row-ollama").focused(),
                Some(true)
            );
            assert_eq!(
                view.read(cx).models.selected_provider_id.as_deref(),
                Some("deepseek")
            );
            window.press("enter", cx);
            assert_eq!(
                view.read(cx).models.selected_provider_id.as_deref(),
                Some("ollama")
            );
            assert_eq!(
                window.find("models-base-url-input").value(),
                Some("http://localhost:11434")
            );
            assert!(window.try_find("models-api-key-input").is_none());
            assert_eq!(
                window.find("model-provider-row-ollama").selected(),
                Some(true)
            );

            // Down 移动到 OpenRouter 行后按 Space 激活切换
            window.press("down", cx);
            assert_eq!(
                window.find("model-provider-row-openrouter").focused(),
                Some(true)
            );
            window.press("space", cx);
            assert_eq!(
                view.read(cx).models.selected_provider_id.as_deref(),
                Some("openrouter")
            );
            assert_eq!(
                window.find("models-base-url-input").value(),
                Some("https://openrouter.ai/api/v1")
            );
            assert!(window.find("models-api-key-input").visible());

            // Up 回到 Ollama 行并用 Enter 切回
            window.press("up", cx);
            assert_eq!(
                window.find("model-provider-row-ollama").focused(),
                Some(true)
            );
            window.press("enter", cx);
            assert_eq!(
                view.read(cx).models.selected_provider_id.as_deref(),
                Some("ollama")
            );
        })
        .unwrap();
    }
}
