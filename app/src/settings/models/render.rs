//! 模型管理专属页主从工作台视图渲染（方案 A 修正版）。
//!
//! 纯模型池双栏工作台（零全局默认栏）：
//! - 空配置预设引导页（6 家高频厂商快捷入口 + 更多/自定义）；
//! - 左侧 14rem 紧凑导航栏：条件筛选框 + 「全部模型」总览入口 + 细分隔线 + 单行提供商项（状态圆点 + 名称 + 套餐短徽标 + 启用计数）+ 底部 `+ 添加提供商…`；
//! - 右侧详情工作区：
//!   - 顶栏：名称 + 套餐徽标 + 协议轻标 + 等宽 ID | 右侧显式「已启用/已停用」文字伴随 `Switch`（彻底消除裸开关歧义）+ `⋯` 菜单；
//!   - 可折叠连接摘要卡片：单行摘要 + `[测试连接]` + `[编辑连接 ▾]`，展开态展示 2 列紧凑表单（协议/鉴权切换、Base URL 含恢复预设按钮、掩码 API Key）；
//!   - 单行模型工具栏（搜索 + 全部/对话/向量分段 + `获取模型…` + `+` 手动添加图标按钮）；
//!   - 清爽模型行：名称 + 可选原始 ID + 种类/能力轻标 + 右侧仅 1 个 `Switch`，点击行滑出右侧模型配置 Sheet，保留右键菜单。

use gpui_kit::base::{Button as BaseButton, Disableable as _, StyledExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, ThemeStyled as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, Context, FocusHandle, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, WeakEntity, Window, div, relative, rems,
};
use hare_core::core::model::{
    AnthropicAuthMode, ConnectionTestOutcome, ModelEntryConfig, ProviderConfig, ProviderProtocol,
    find_vendor,
};
use hare_plugin_api::services::model::{ChatCapability, EmbeddingCapability, ModelSimilarity};

use super::super::assistant::{PENCIL_SVG, TRASH_SVG};
use super::super::shell::SettingsShell;
use super::{
    ConnectionTestStatus, ModelKindFilter, ModelsSelection, PROVIDER_FILTER_MIN_COUNT,
    SaveIndicator, find_plan_for_provider, find_preset_endpoint_for_provider,
    provider_requires_api_key,
};

/// 空配置状态页展示的高频厂商预设快捷入口顺序。
const EMPTY_STATE_VENDORS: [&str; 6] = [
    "opencode",
    "dashscope",
    "deepseek",
    "anthropic",
    "openai",
    "ollama",
];

/// 模型列表角色筛选页签顺序，与 `TabBar` 选中下标一一对应。
pub(super) const MODEL_KIND_FILTERS: [ModelKindFilter; 3] = [
    ModelKindFilter::All,
    ModelKindFilter::Chat,
    ModelKindFilter::Embedding,
];

/// 连接区协议分段切换顺序。
const CONNECTION_PROTOCOLS: [ProviderProtocol; 3] = [
    ProviderProtocol::OpenAiCompatible,
    ProviderProtocol::Anthropic,
    ProviderProtocol::Ollama,
];

/// Anthropic 鉴权模式分段切换顺序。
const ANTHROPIC_AUTH_MODES: [AnthropicAuthMode; 2] =
    [AnthropicAuthMode::XApiKey, AnthropicAuthMode::Bearer];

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

/// 单条模型行右键菜单的本地化文案集合。
#[derive(Clone)]
struct ModelRowMenuLabels {
    /// 「编辑模型…」文案。
    edit: SharedString,
    /// 「移除模型」文案。
    remove: SharedString,
}

/// 模型行渲染所需的共享只读文案快照，避免每行重复查翻译表。
pub(super) struct ModelRowLabels {
    /// 「对话」模型角色标签。
    kind_chat: SharedString,
    /// 「向量」模型角色标签。
    kind_embedding: SharedString,
    /// 「编辑模型…」右键菜单文案。
    edit_action: SharedString,
    /// 「移除模型」右键菜单文案。
    remove_action: SharedString,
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

impl ModelRowLabels {
    /// 从当前设置窗口语言包一次性组装共享只读文案快照。
    pub(super) fn from_shell(shell: &SettingsShell) -> Self {
        Self {
            kind_chat: shell.tr("settings.models.kinds.chat").into(),
            kind_embedding: shell.tr("settings.models.kinds.embedding").into(),
            edit_action: shell.tr("settings.models.list.editAction").into(),
            remove_action: shell.tr("settings.models.list.removeAction").into(),
            enable_toggle: shell.tr("settings.models.list.enableToggle").into(),
            tools_short: shell.tr("settings.models.capabilities.toolsShort").into(),
            reasoning_short: shell
                .tr("settings.models.capabilities.reasoningShort")
                .into(),
            output_dimensions_short: shell
                .tr("settings.models.capabilities.outputDimensionsShort")
                .into(),
            not_available: shell.tr("common.notAvailable").into(),
        }
    }
}

impl SettingsShell {
    /// 渲染「模型管理」专属双栏工作台（无全局默认栏；空配置展示引导页，有提供商时全高左右分栏）。
    pub(in crate::settings) fn render_models(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.models.config.providers.is_empty() {
            return v_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(self.render_models_empty_state(cx))
                .into_any_element();
        }

        let right_pane = match &self.models.selection {
            ModelsSelection::AllModels => self.render_all_models_overview(cx),
            ModelsSelection::Provider(_) => self.render_models_provider_detail(cx),
        };

        h_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .items_stretch()
            .overflow_hidden()
            .child(self.render_models_provider_sidebar(window, cx))
            .child(right_pane)
            .into_any_element()
    }

    /// 渲染右侧详情顶栏与「全部模型」顶栏共用的静默保存指示器（空闲时返回 `None`）。
    pub(super) fn render_models_save_indicator(&self, cx: &App) -> Option<AnyElement> {
        let muted = cx.theme().muted_foreground;
        match self.models.save_state {
            SaveIndicator::Idle => None,
            SaveIndicator::Saving => {
                let label: SharedString = self.tr("settings.models.saving").into();
                Some(
                    h_flex()
                        .id("models-save-indicator")
                        .aria_label(label.clone())
                        .flex_shrink_0()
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
                        .flex_shrink_0()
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
        }
    }

    /// 渲染空状态引导页（无任何模型提供商时展示常用厂商快捷添加按钮与自定义入口）。
    pub(super) fn render_models_empty_state(&self, cx: &mut Context<Self>) -> AnyElement {
        let title: SharedString = self.tr("settings.models.empty.title").into();
        let desc: SharedString = self.tr("settings.models.empty.desc").into();
        let mut preset_row = h_flex().pt_1().flex_wrap().justify_center().gap_2();

        for vendor_id in EMPTY_STATE_VENDORS {
            let Some(vendor) = find_vendor(vendor_id) else {
                continue;
            };
            preset_row = preset_row.child(
                Button::new(format!("models-empty-preset-{vendor_id}"))
                    .label(self.tr(vendor.name_key))
                    .outline()
                    .small()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_add_provider_dialog(Some(vendor_id), window, cx);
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

    /// 渲染左侧 14rem 紧凑导航栏（条件筛选 + 「全部模型」入口 + 细分隔线 + 单行提供商项 + 底部添加按钮）。
    pub(super) fn render_models_provider_sidebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let success = cx.theme().success;
        let sidebar_accent = cx.theme().sidebar_accent;
        let sidebar_accent_fg = cx.theme().sidebar_accent_foreground;
        let list_hover = cx.theme().list_hover;
        let ring = cx.theme().ring;
        let transparent = cx.theme().transparent;
        let radius = cx.theme().radius;
        let mono = cx.theme().mono_font_family.clone();

        let total_enabled_models: usize = self
            .models
            .config
            .providers
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.models.iter())
            .filter(|m| m.enabled())
            .count();

        let all_selected = self.models.selection == ModelsSelection::AllModels;
        let all_title: SharedString = self.tr("settings.models.allModels.title").into();
        let all_nav_button = BaseButton::new("models-nav-all")
            .accessibility_label(all_title.clone())
            .selected(all_selected)
            .aria_selected(all_selected)
            .w_full()
            .min_w_0()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .px_2p5()
            .py_2()
            .rounded(radius)
            .border_1()
            .border_color(transparent)
            .styles(move |styles| {
                styles.selected(move |style| style.bg(sidebar_accent).text_color(sidebar_accent_fg))
            })
            .hover(move |style| {
                if all_selected {
                    style
                } else {
                    style.bg(list_hover)
                }
            })
            .focus_visible(move |style| style.border_color(ring))
            .on_click(cx.listener(|this, _, window, cx| {
                this.models_select_all_models(window, cx);
            }))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::LayoutDashboard)
                            .xsmall()
                            .flex_shrink_0()
                            .text_color(if all_selected {
                                sidebar_accent_fg
                            } else {
                                muted
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .when(all_selected, |this| this.font_semibold())
                            .when(!all_selected, |this| this.font_medium())
                            .child(all_title),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(mono.clone())
                    .text_xs()
                    .text_color(muted)
                    .child(total_enabled_models.to_string()),
            );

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
            .gap_0p5();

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
                            .label(self.tr("settings.models.picker.clear"))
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
                let selected = self.models.selection.provider_id() == Some(provider_id.as_str());
                let enabled_models = provider.models.iter().filter(|m| m.enabled()).count();
                let total_models = provider.models.len();
                let count_text = format!("{enabled_models}/{total_models}");
                let plan_badge = find_plan_for_provider(provider)
                    .map(|plan| plan.badge_key)
                    .filter(|key| !key.is_empty())
                    .map(|key| self.tr(key));

                let dot_color = if provider.enabled {
                    success
                } else {
                    muted.opacity(0.4)
                };
                let row_aria: SharedString = format!("{} · {count_text}", provider.name).into();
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
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .line_height(relative(1.25))
                    .px_2p5()
                    .py_2()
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
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .size_2()
                                    .flex_shrink_0()
                                    .rounded_full_style(cx)
                                    .bg(dot_color),
                            )
                            .child(
                                div()
                                    .flex_1()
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
                            .when_some(plan_badge, |this, badge| {
                                this.child(
                                    div()
                                        .flex_shrink_0()
                                        .child(Tag::secondary().outline().xsmall().child(badge)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono.clone())
                            .text_xs()
                            .text_color(muted)
                            .child(count_text),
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
            .w(rems(14.))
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
            .child(
                div()
                    .flex_shrink_0()
                    .p_2()
                    .border_b_1()
                    .border_color(border)
                    .child(all_nav_button),
            )
            .child(list)
            .child(
                div()
                    .flex_shrink_0()
                    .p_2()
                    .border_t_1()
                    .border_color(border)
                    .child(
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
            )
            .test_support()
            .into_any_element()
    }

    /// 渲染右侧单提供商详情工作区（无歧义顶栏、可折叠连接摘要卡片、单行模型工具栏与清爽模型行）。
    pub(super) fn render_models_provider_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(provider) = self
            .models
            .selection
            .provider_id()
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
        let secondary = cx.theme().secondary;
        let radius = cx.theme().radius;
        let provider_id = provider.id.clone();
        let toggle_id = provider_id.clone();
        let protocol_label = self.tr(protocol_label_key(provider.protocol));
        let plan_badge = find_plan_for_provider(&provider)
            .map(|plan| plan.badge_key)
            .filter(|key| !key.is_empty())
            .map(|key| self.tr(key));
        let more_label: SharedString = self.tr("settings.models.providers.moreActions").into();
        let toggle_label: SharedString = self.tr("settings.models.providers.enableToggle").into();
        let status_label: SharedString = self
            .tr(if provider.enabled {
                "settings.models.providers.enabledTag"
            } else {
                "settings.models.providers.disabledTag"
            })
            .into();

        let live_base_url = self
            .models
            .base_url_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let reset_url = find_preset_endpoint_for_provider(&provider).map(|ep| {
            let enabled = live_base_url != ep.base_url;
            (ep.base_url.to_string(), enabled)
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
            .id("models-provider-header")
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
                            .when_some(plan_badge, |this, badge| {
                                this.child(Tag::secondary().outline().xsmall().child(badge))
                            })
                            .child(Tag::secondary().outline().xsmall().child(protocol_label))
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
                            .when_some(self.render_models_save_indicator(cx), |this, indicator| {
                                this.child(indicator)
                            })
                            .child(
                                h_flex()
                                    .id("models-provider-status-group")
                                    .aria_label(status_label.clone())
                                    .items_center()
                                    .gap_2()
                                    .px_2p5()
                                    .py_1()
                                    .rounded(radius)
                                    .bg(secondary.opacity(0.6))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_medium()
                                            .text_color(if provider.enabled {
                                                cx.theme().foreground
                                            } else {
                                                muted
                                            })
                                            .child(status_label),
                                    )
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
                                    .test_support(),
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
                        .rounded(radius)
                        .bg(secondary)
                        .text_color(muted)
                        .child(Icon::new(IconName::Info).small().flex_shrink_0())
                        .child(div().flex_1().min_w_0().text_xs().child(disabled_banner))
                        .test_support(),
                )
            })
            .test_support();

        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_y_scrollbar()
            .id(format!("models-provider-detail-{provider_id}"))
            .child(header)
            .child(self.render_models_connection_strip(&provider, cx))
            .child(self.render_models_model_list(&provider, cx))
            .into_any_element()
    }

    /// 渲染可折叠连接摘要卡片：收起态为单行摘要 + `[测试连接]` + `[编辑连接 ▾]`；展开态展示 2 列紧凑表单。
    pub(super) fn render_models_connection_strip(
        &self,
        provider: &ProviderConfig,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let secondary = cx.theme().secondary;
        let radius_lg = cx.theme().radius_lg;
        let mono = cx.theme().mono_font_family.clone();

        let expanded = self.models.connection_expanded;
        let is_testing = self.models.connection_test.as_ref().is_some_and(|test| {
            test.provider_id == provider.id && matches!(test.status, ConnectionTestStatus::Testing)
        });

        let live_url = self
            .models
            .base_url_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let live_key = self
            .models
            .api_key_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let summary_url = if live_url.is_empty() {
            self.tr("settings.models.connection.baseUrlPlaceholder")
        } else {
            live_url.clone()
        };

        let key_status = if provider.protocol == ProviderProtocol::Ollama {
            None
        } else if !live_key.is_empty() {
            Some((
                cx.theme().success,
                self.tr("settings.models.connection.keyConfigured"),
            ))
        } else {
            let color = if provider_requires_api_key(provider) {
                cx.theme().warning
            } else {
                muted
            };
            Some((color, self.tr("settings.models.connection.keyNotSet")))
        };

        let test_button = Button::new("models-test-connection")
            .label(self.tr("settings.models.connection.test"))
            .outline()
            .xsmall()
            .loading(is_testing)
            .disabled(is_testing)
            .on_click(cx.listener(|this, _, window, cx| {
                this.models_test_connection(window, cx);
            }));

        let toggle_expand_button = Button::new("models-toggle-connection")
            .icon(if expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .label(self.tr(if expanded {
                "settings.models.connection.collapse"
            } else {
                "settings.models.connection.edit"
            }))
            .ghost()
            .xsmall()
            .on_click(cx.listener(|this, _, window, cx| {
                this.models_toggle_connection_expanded(window, cx);
            }));

        let summary_row = h_flex()
            .w_full()
            .min_w_0()
            .px_3p5()
            .py_2p5()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(mono)
                            .text_xs()
                            .text_color(if live_url.is_empty() {
                                muted
                            } else {
                                cx.theme().foreground
                            })
                            .child(summary_url),
                    )
                    .when_some(key_status, |this, (color, text)| {
                        this.child(div().flex_shrink_0().text_xs().text_color(muted).child("·"))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(color)
                                    .child(text),
                            )
                    }),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1p5()
                    .child(test_button)
                    .child(toggle_expand_button),
            );

        let test_result_strip = self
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
                    ConnectionTestStatus::Success(info) => match info.outcome {
                        ConnectionTestOutcome::ModelsListed { count } => (
                            Icon::new(IconName::CircleCheck)
                                .xsmall()
                                .text_color(cx.theme().success)
                                .into_any_element(),
                            cx.theme().success,
                            self.tr_args(
                                "settings.models.connection.testSuccess",
                                &[
                                    ("count", &count.to_string()),
                                    ("latency", &info.latency_ms.to_string()),
                                ],
                            ),
                        ),
                        ConnectionTestOutcome::ListingUnsupported => (
                            Icon::new(IconName::Info)
                                .xsmall()
                                .text_color(muted)
                                .into_any_element(),
                            muted,
                            self.tr_args(
                                "settings.models.connection.testListingUnsupported",
                                &[("latency", &info.latency_ms.to_string())],
                            ),
                        ),
                    },
                    ConnectionTestStatus::Failed(error) => (
                        Icon::new(IconName::CircleX)
                            .xsmall()
                            .text_color(cx.theme().danger)
                            .into_any_element(),
                        cx.theme().danger,
                        self.tr_args("settings.models.connection.testFailed", &[("error", error)]),
                    ),
                };
                let aria_text: SharedString = text.clone().into();
                h_flex()
                    .id("models-connection-test-status")
                    .aria_label(aria_text)
                    .w_full()
                    .min_w_0()
                    .px_3p5()
                    .py_2()
                    .items_center()
                    .gap_1p5()
                    .border_t_1()
                    .border_color(border)
                    .child(icon_el)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(text_color)
                            .child(text),
                    )
                    .test_support()
                    .into_any_element()
            });

        let expanded_form = expanded.then(|| {
            let protocol_ix = CONNECTION_PROTOCOLS
                .iter()
                .position(|p| *p == provider.protocol)
                .unwrap_or(0);
            let proto_provider_id = provider.id.clone();
            let protocol_tabs = TabBar::new("models-connection-protocol")
                .segmented()
                .small()
                .selected_index(protocol_ix)
                .children([
                    Tab::new().label(self.tr("settings.models.protocols.openaiCompatible")),
                    Tab::new().label(self.tr("settings.models.protocols.anthropic")),
                    Tab::new().label(self.tr("settings.models.protocols.ollama")),
                ])
                .on_click(cx.listener(move |this, ix: &usize, window, cx| {
                    if let Some(&protocol) = CONNECTION_PROTOCOLS.get(*ix) {
                        this.models_set_protocol(&proto_provider_id, protocol, window, cx);
                    }
                }));

            let anthropic_auth_col =
                (provider.protocol == ProviderProtocol::Anthropic).then(|| {
                    let auth_ix = ANTHROPIC_AUTH_MODES
                        .iter()
                        .position(|mode| *mode == provider.anthropic_auth)
                        .unwrap_or(0);
                    let auth_provider_id = provider.id.clone();
                    let auth_tabs = TabBar::new("models-connection-anthropic-auth")
                        .segmented()
                        .small()
                        .selected_index(auth_ix)
                        .children([
                            Tab::new().label(self.tr("settings.models.anthropicAuth.xApiKey")),
                            Tab::new().label(self.tr("settings.models.anthropicAuth.bearer")),
                        ])
                        .on_click(cx.listener(move |this, ix: &usize, window, cx| {
                            if let Some(&auth) = ANTHROPIC_AUTH_MODES.get(*ix) {
                                this.models_set_anthropic_auth(&auth_provider_id, auth, window, cx);
                            }
                        }));
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .text_color(muted)
                                .child(self.tr("settings.models.anthropicAuth.label")),
                        )
                        .child(auth_tabs)
                });

            let url_label: SharedString = self
                .tr(match provider.protocol {
                    ProviderProtocol::Ollama => "settings.models.connection.ollamaUrlLabel",
                    _ => "settings.models.connection.baseUrlLabel",
                })
                .into();
            let preset_reset = find_preset_endpoint_for_provider(provider)
                .filter(|ep| live_url != ep.base_url)
                .map(|ep| (provider.id.clone(), ep.base_url.to_string()));
            let url_col = v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(muted)
                        .child(url_label.clone()),
                )
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap_1p5()
                        .child(
                            Input::new(&self.models.base_url_input)
                                .id("models-base-url-input")
                                .aria_label(url_label)
                                .small()
                                .cleanable(true)
                                .flex_1()
                                .min_w_0(),
                        )
                        .when_some(preset_reset, |this, (pid, default_url)| {
                            let tip = self.tr("settings.models.providers.resetUrl");
                            this.child(
                                Button::new("models-reset-url-inline")
                                    .icon(IconName::RotateCw)
                                    .ghost()
                                    .small()
                                    .accessibility_label(tip.clone())
                                    .tooltip(tip)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.models_reset_provider_url(
                                            &pid,
                                            &default_url,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        }),
                );

            let api_key_col = (provider.protocol != ProviderProtocol::Ollama).then(|| {
                let api_key_label: SharedString =
                    self.tr("settings.models.connection.apiKeyLabel").into();
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(muted)
                            .child(api_key_label.clone()),
                    )
                    .child(
                        Input::new(&self.models.api_key_input)
                            .id("models-api-key-input")
                            .aria_label(api_key_label)
                            .small()
                            .cleanable(true)
                            .mask_toggle()
                            .w_full(),
                    )
            });

            v_flex()
                .id("models-connection-form")
                .w_full()
                .min_w_0()
                .p_3p5()
                .gap_3()
                .border_t_1()
                .border_color(border)
                .child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .items_end()
                        .gap_3()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_xs().font_medium().text_color(muted).child(
                                    self.tr("settings.models.dialogs.addProvider.protocolLabel"),
                                ))
                                .child(protocol_tabs),
                        )
                        .when_some(anthropic_auth_col, |this, col| this.child(col)),
                )
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_end()
                        .gap_3()
                        .child(url_col)
                        .when_some(api_key_col, |this, col| this.child(col)),
                )
                .test_support()
        });

        div()
            .flex_shrink_0()
            .px_6()
            .pt_4()
            .pb_2()
            .child(
                v_flex()
                    .id("models-connection-strip")
                    .w_full()
                    .min_w_0()
                    .rounded(radius_lg)
                    .border_1()
                    .border_color(border)
                    .bg(secondary.opacity(0.25))
                    .child(summary_row)
                    .when_some(test_result_strip, |this, row| this.child(row))
                    .when_some(expanded_form, |this, form| this.child(form))
                    .test_support(),
            )
            .into_any_element()
    }

    /// 渲染单提供商详情页的模型管理区（单行工具栏 + 清爽模型行）。
    pub(super) fn render_models_model_list(
        &self,
        provider: &ProviderConfig,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let total_count = provider.models.len();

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
        let manual_tooltip = self.tr("settings.models.list.manualAddButton");

        let toolbar = h_flex()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .px_6()
            .py_3()
            .items_center()
            .justify_between()
            .gap_2()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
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
                    .child(filter_tabs),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1p5()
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
                            .icon(IconName::Plus)
                            .outline()
                            .small()
                            .accessibility_label(manual_tooltip.clone())
                            .tooltip(manual_tooltip)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_manual_add_model_dialog(
                                    manual_provider_id.clone(),
                                    window,
                                    cx,
                                );
                            })),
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
                        .label(self.tr("settings.models.picker.clear"))
                        .outline()
                        .xsmall()
                        .compact()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.models.clear_model_filters(window, cx);
                            cx.notify();
                        })),
                )
                .into_any_element()
        } else {
            let row_labels = ModelRowLabels::from_shell(self);
            let mut rows = v_flex().w_full().min_w_0();
            for model in filtered_models {
                rows = rows.child(self.render_model_row(
                    "provider",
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

    /// 渲染清爽单条模型行（点击主体打开右侧配置 Sheet，行尾仅保留 1 个启用开关，右键菜单支持编辑/移除）。
    pub(super) fn render_model_row(
        &self,
        scope: &str,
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
        let kind_label = match model {
            ModelEntryConfig::Chat { .. } => labels.kind_chat.clone(),
            ModelEntryConfig::Embedding { .. } => labels.kind_embedding.clone(),
        };
        let meta_summary = self.format_model_metadata_summary(model, labels);
        let row_aria: SharedString =
            format!("{display_name} · {kind_label} · {meta_summary}").into();

        let row_id = if scope == "provider" {
            format!("model-row-{provider_id}-{model_name}")
        } else {
            format!("model-row-{scope}-{provider_id}-{model_name}")
        };
        let open_id = if scope == "provider" {
            format!("model-open-{provider_id}-{model_name}")
        } else {
            format!("model-open-{scope}-{provider_id}-{model_name}")
        };
        let switch_id = if scope == "provider" {
            format!("model-switch-{provider_id}-{model_name}")
        } else {
            format!("model-switch-{scope}-{provider_id}-{model_name}")
        };

        let edit_provider = provider_id.to_string();
        let edit_model = model_name.clone();
        let toggle_provider = provider_id.to_string();
        let toggle_model = model_name.clone();
        let menu_view = cx.entity().downgrade();
        let menu_provider = provider_id.to_string();
        let menu_model = model_name.clone();
        let menu_labels = ModelRowMenuLabels {
            edit: labels.edit_action.clone(),
            remove: labels.remove_action.clone(),
        };
        let is_dimmed = !model.enabled() || !provider_enabled;

        h_flex()
            .id(row_id)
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
                h_flex()
                    .id(open_id)
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_edit_model_sheet(
                            edit_provider.clone(),
                            edit_model.clone(),
                            window,
                            cx,
                        );
                    }))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_medium()
                                    .when(is_dimmed, |this| this.text_color(muted))
                                    .child(display_name),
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
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(muted)
                                    .child(kind_label),
                            )
                            .when(meta_summary != labels.not_available.as_ref(), |this| {
                                this.child(div().text_xs().text_color(muted).child("·"))
                                    .child(div().text_xs().text_color(muted).child(meta_summary))
                            }),
                    )
                    .test_support(),
            )
            .child(
                Switch::new(switch_id)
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
            )
            .test_support()
            .context_menu(move |menu, _, _| {
                build_model_row_menu(
                    menu,
                    menu_view.clone(),
                    menu_provider.clone(),
                    menu_model.clone(),
                    menu_labels.clone(),
                )
            })
            .into_any_element()
    }

    /// 构造模型行元数据简明能力/规格摘要（如 `"工具 · 思考"` 或 `"1536d · 余弦相似度"`）。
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

/// 组装单条模型行右键操作菜单（编辑打开 Sheet、移除模型）。
fn build_model_row_menu(
    menu: PopupMenu,
    view: WeakEntity<SettingsShell>,
    provider_id: String,
    model_name: String,
    labels: ModelRowMenuLabels,
) -> PopupMenu {
    let edit_view = view.clone();
    let edit_provider = provider_id.clone();
    let edit_model = model_name.clone();
    let remove_view = view;

    menu.item(
        PopupMenuItem::new(labels.edit)
            .icon(Icon::empty().data(PENCIL_SVG))
            .on_click(move |_, window, cx| {
                let _ = edit_view.update(cx, |this, cx| {
                    this.open_edit_model_sheet(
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
                    this.models_delete_model(&provider_id, &model_name, window, cx);
                });
            }),
    )
}

/// 将通信协议映射为本地化标签 i18n key。
pub(super) fn protocol_label_key(protocol: ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::OpenAiCompatible => "settings.models.protocols.openaiCompatible",
        ProviderProtocol::Anthropic => "settings.models.protocols.anthropic",
        ProviderProtocol::Ollama => "settings.models.protocols.ollama",
    }
}

/// 将向量相似度计算方式映射为本地化标签 i18n key；未知枚举返回 `None`。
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds,
        WindowOptions, px, size,
    };
    use hare_core::builtin_plugin::config::model_config::ModelConfigComponent;
    use hare_core::core::agent::AgentHistoryStore;
    use hare_core::core::config::ConfigManager;
    use hare_core::core::i18n::I18nManager;
    use hare_core::core::model::{
        AnthropicAuthMode, ChatModelConfig, ConnectionTestOutcome, ConnectionTestResult,
        MODEL_CONFIG_ID, ModelConfigSettings, ModelEntryConfig, ProviderConfig, ProviderProtocol,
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

    use super::super::{ConnectionTestStatus, ModelsSelection, ProviderConnectionTestState};
    use crate::host::GpuiHost;
    use crate::settings::shell::{Category, SettingsShell};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempConfigDir(PathBuf);

    impl TempConfigDir {
        fn new() -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hare-models-render-test-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp config dir");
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
            let payload = serde_json::to_value(&initial).expect("serialize models");
            cm.apply_settings(MODEL_CONFIG_ID, payload)
                .await
                .expect("apply models");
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
        let dir = TempConfigDir::new();
        let state = build_test_app_state(dir.0.clone(), initial);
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

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.select_category(Category::Models, window, cx);
            });
            window.render_frame(cx);
        })
        .expect("select models category");

        (dir, window, view, state)
    }

    fn sample_two_provider_config() -> ModelConfigSettings {
        ModelConfigSettings {
            providers: vec![
                ProviderConfig {
                    id: "deepseek".to_string(),
                    name: "DeepSeek".to_string(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "https://api.deepseek.com/v1".to_string(),
                    api_key: "sk-ds-initial".to_string(),
                    preset_id: "deepseek".to_string(),
                    plan_id: "api".to_string(),
                    anthropic_auth: AnthropicAuthMode::XApiKey,
                    enabled: true,
                    models: vec![ModelEntryConfig::Chat {
                        name: "deepseek-chat".to_string(),
                        display_name: "DeepSeek V3".to_string(),
                        enabled: true,
                        config: ChatModelConfig::default(),
                    }],
                },
                ProviderConfig {
                    id: "opencode-go".to_string(),
                    name: "OpenCode · Go".to_string(),
                    protocol: ProviderProtocol::Anthropic,
                    base_url: "https://opencode.ai/inference/go/anthropic".to_string(),
                    api_key: "oc_sk_initial".to_string(),
                    preset_id: "opencode".to_string(),
                    plan_id: "go".to_string(),
                    anthropic_auth: AnthropicAuthMode::Bearer,
                    enabled: true,
                    models: vec![ModelEntryConfig::Chat {
                        name: "glm-5.1".to_string(),
                        display_name: String::new(),
                        enabled: true,
                        config: ChatModelConfig::default(),
                    }],
                },
            ],
        }
    }

    #[gpui_kit::test]
    async fn models_page_renders_without_defaults_bar_and_shows_all_models_overview(
        cx: &mut TestAppContext,
    ) {
        let (_dir, window, view, _state) =
            open_models_settings_window(cx, sample_two_provider_config());

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);

            // 不再存在全局默认选择器
            assert!(window.try_find("models-default-chat-select").is_none());
            assert!(window.try_find("models-default-embedding-select").is_none());
            // 侧栏存在「全部模型」入口
            assert!(window.try_find("models-nav-all").is_some());

            // 点击「全部模型」切换到跨厂商总览
            window.click("models-nav-all", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).models.selection, ModelsSelection::AllModels);
            assert!(window.try_find("models-all-overview").is_some());
            assert!(
                window
                    .try_find("model-row-all-deepseek-deepseek-chat")
                    .is_some()
            );
            assert!(
                window
                    .try_find("model-row-all-opencode-go-glm-5.1")
                    .is_some()
            );
        })
        .expect("verify all models overview");
    }

    #[gpui_kit::test]
    async fn provider_header_labels_switch_unambiguously_and_places_test_button_in_connection_strip(
        cx: &mut TestAppContext,
    ) {
        let (_dir, window, view, _state) =
            open_models_settings_window(cx, sample_two_provider_config());

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);

            let status_group = window.find("models-provider-status-group");
            assert!(
                status_group
                    .label()
                    .is_some_and(|label| !label.trim().is_empty())
            );
            assert!(window.try_find("models-connection-strip").is_some());
            assert!(window.try_find("models-test-connection").is_some());

            // 模拟 ListingUnsupported：不强制展开连接区，且展示温和状态提示
            view.update(cx, |shell, cx| {
                shell.models.connection_test = Some(ProviderConnectionTestState {
                    provider_id: "deepseek".to_string(),
                    request_id: 1,
                    status: ConnectionTestStatus::Success(ConnectionTestResult {
                        latency_ms: 42,
                        outcome: ConnectionTestOutcome::ListingUnsupported,
                    }),
                });
                cx.notify();
            });
            window.render_frame(cx);
            assert!(!view.read(cx).models.connection_expanded);
            assert!(window.try_find("models-connection-test-status").is_some());
        })
        .expect("verify header and connection strip");
    }

    #[gpui_kit::test]
    async fn collapsing_or_switching_to_all_models_flushes_dirty_connection_edits(
        cx: &mut TestAppContext,
    ) {
        let (_dir, window, view, state) =
            open_models_settings_window(cx, sample_two_provider_config());

        fn clear_focused_input(
            window: &mut gpui_kit::Window,
            id: &'static str,
            cx: &mut gpui_kit::App,
        ) {
            window.click(id, cx);
            window.press("secondary-a", cx);
            window.press("backspace", cx);
        }

        // 1. 展开连接表单，通过真实键鼠输入修改 base_url 与 api_key，不等 500ms 防抖立即点击「收起编辑」
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.models_toggle_connection_expanded(window, cx);
            });
            window.render_frame(cx);
            assert!(view.read(cx).models.connection_expanded);

            clear_focused_input(window, "models-base-url-input", cx);
            window.input("https://proxy.deepseek.local/v1/", cx);
            clear_focused_input(window, "models-api-key-input", cx);
            window.input("sk-flushed-on-collapse", cx);
        })
        .expect("type connection edits");
        cx.run_until_parked();

        cx.update_window(window, |_, window, cx| {
            assert_eq!(
                view.read(cx).models.connection_dirty_provider.as_deref(),
                Some("deepseek")
            );

            // 点击收起按钮立即冲刷
            window.click("models-toggle-connection", cx);
            window.render_frame(cx);
            assert!(!view.read(cx).models.connection_expanded);
            assert!(view.read(cx).models.connection_dirty_provider.is_none());
        })
        .expect("collapse flushes edits");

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
            if saved.providers[0].base_url == "https://proxy.deepseek.local/v1"
                && saved.providers[0].api_key == "sk-flushed-on-collapse"
            {
                assert_eq!(saved.providers[1].api_key, "oc_sk_initial");
                break;
            }
            assert!(Instant::now() < deadline, "等待收起冲刷落盘超时");
            std::thread::sleep(Duration::from_millis(10));
        }

        // 2. 再次展开并修改 api_key，不等防抖直接切到「全部模型」
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |shell, cx| {
                shell.models_toggle_connection_expanded(window, cx);
            });
            window.render_frame(cx);
            clear_focused_input(window, "models-api-key-input", cx);
            window.input("sk-flushed-on-all-models", cx);
        })
        .expect("type second api key edit");
        cx.run_until_parked();

        cx.update_window(window, |_, window, cx| {
            assert_eq!(
                view.read(cx).models.connection_dirty_provider.as_deref(),
                Some("deepseek")
            );
            window.click("models-nav-all", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).models.selection, ModelsSelection::AllModels);
            assert!(view.read(cx).models.connection_dirty_provider.is_none());
        })
        .expect("switching to all models flushes edits");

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
            if saved.providers[0].api_key == "sk-flushed-on-all-models" {
                assert_eq!(saved.providers[1].api_key, "oc_sk_initial");
                break;
            }
            assert!(Instant::now() < deadline, "等待切至全部模型冲刷落盘超时");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
