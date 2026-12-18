//! 「全部模型」跨提供商模型池总览视图。
//!
//! 展示所有提供商下已纳管的对话与向量模型（按提供商分组呈现），支持全局搜索、角色筛选、
//! 单开关即时启停、点击模型行打开右侧配置 Sheet，以及一键跳转至所属提供商详情。

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    div, rems, AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, TestSupportExt as _,
};
use hare_core::core::model::{ModelEntryConfig, ProviderConfig};

use super::super::shell::SettingsShell;
use super::render::{ModelRowLabels, MODEL_KIND_FILTERS};
use super::{find_plan_for_provider, ModelKindFilter};

impl SettingsShell {
    /// 渲染「全部模型」跨厂商模型池总览页。
    ///
    /// 参数：`cx` - `SettingsShell` 视图上下文。
    /// 返回：右侧主区总览元素。
    pub(super) fn render_all_models_overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let secondary = cx.theme().secondary;
        let mono = cx.theme().mono_font_family.clone();

        let total_models: usize = self
            .models
            .config
            .providers
            .iter()
            .map(|p| p.models.len())
            .sum();
        let enabled_models: usize = self
            .models
            .config
            .providers
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.models.iter())
            .filter(|m| m.enabled())
            .count();

        let title: SharedString = self.tr("settings.models.allModels.title").into();
        let subtitle: SharedString = self.tr("settings.models.allModels.subtitle").into();
        let summary_text = self.tr_args(
            "settings.models.allModels.summary",
            &[("count", &enabled_models.to_string())],
        );

        let header = v_flex()
            .flex_shrink_0()
            .px_6()
            .pt_5()
            .pb_4()
            .gap_1()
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
                            .items_baseline()
                            .gap_2p5()
                            .child(
                                div()
                                    .text_base()
                                    .font_semibold()
                                    .text_color(cx.theme().foreground)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .font_family(mono)
                                    .text_xs()
                                    .text_color(muted)
                                    .child(summary_text),
                            ),
                    )
                    .when_some(self.render_models_save_indicator(cx), |this, indicator| {
                        this.child(indicator)
                    }),
            )
            .child(div().text_xs().text_color(muted).child(subtitle));

        let selected_kind_ix = MODEL_KIND_FILTERS
            .iter()
            .position(|kind| *kind == self.models.all_models_kind_filter)
            .unwrap_or(0);
        let filter_tabs = TabBar::new("models-all-kind-filter")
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
                    this.models_set_all_kind_filter(*filter, cx);
                }
            }));

        let search_placeholder: SharedString =
            self.tr("settings.models.list.searchPlaceholder").into();
        let toolbar = h_flex()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .px_6()
            .py_3()
            .items_center()
            .justify_between()
            .gap_3()
            .border_b_1()
            .border_color(border)
            .child(
                Input::new(&self.models.all_models_filter_input)
                    .id("models-all-filter")
                    .aria_label(search_placeholder)
                    .small()
                    .cleanable(true)
                    .prefix(Icon::new(IconName::Search).small().text_color(muted))
                    .flex_1()
                    .min_w(rems(8.)),
            )
            .child(filter_tabs);

        let query = self.models.all_models_filter.trim().to_lowercase();
        let kind_filter = self.models.all_models_kind_filter;
        let groups: Vec<(&ProviderConfig, Vec<&ModelEntryConfig>)> = self
            .models
            .config
            .providers
            .iter()
            .filter_map(|provider| {
                let provider_matches = query.is_empty()
                    || provider.name.to_lowercase().contains(&query)
                    || provider.id.to_lowercase().contains(&query);
                let matched_models: Vec<&ModelEntryConfig> = provider
                    .models
                    .iter()
                    .filter(|model| {
                        let kind_ok = match kind_filter {
                            ModelKindFilter::All => true,
                            ModelKindFilter::Chat => matches!(model, ModelEntryConfig::Chat { .. }),
                            ModelKindFilter::Embedding => {
                                matches!(model, ModelEntryConfig::Embedding { .. })
                            }
                        };
                        if !kind_ok {
                            return false;
                        }
                        if provider_matches {
                            return true;
                        }
                        model.name().to_lowercase().contains(&query)
                            || model
                                .effective_display_name()
                                .to_lowercase()
                                .contains(&query)
                    })
                    .collect();
                if matched_models.is_empty() {
                    None
                } else {
                    Some((provider, matched_models))
                }
            })
            .collect();

        let body = if total_models == 0 {
            div()
                .id("models-all-empty")
                .px_6()
                .py_8()
                .text_sm()
                .text_color(muted)
                .child(self.tr("settings.models.allModels.empty"))
                .test_support()
                .into_any_element()
        } else if groups.is_empty() {
            h_flex()
                .id("models-all-no-matches")
                .px_6()
                .py_8()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child(self.tr("settings.models.allModels.noMatches")),
                )
                .child(
                    Button::new("models-all-clear-filter")
                        .label(self.tr("settings.models.picker.clear"))
                        .outline()
                        .xsmall()
                        .compact()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.models.clear_all_models_filters(window, cx);
                            cx.notify();
                        })),
                )
                .test_support()
                .into_any_element()
        } else {
            let row_labels = ModelRowLabels::from_shell(self);
            let go_to_provider_label = self.tr("settings.models.allModels.goToProvider");
            let disabled_tag = self.tr("settings.models.providers.disabledTag");

            let mut list = v_flex().w_full().min_w_0();
            for (provider, models) in groups {
                let jump_id = provider.id.clone();
                let plan_badge = find_plan_for_provider(provider)
                    .map(|plan| plan.badge_key)
                    .filter(|key| !key.is_empty())
                    .map(|key| self.tr(key));

                let group_header = h_flex()
                    .w_full()
                    .min_w_0()
                    .px_6()
                    .py_2()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .bg(secondary.opacity(0.45))
                    .border_b_1()
                    .border_color(border)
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
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(if provider.enabled {
                                        cx.theme().foreground
                                    } else {
                                        muted
                                    })
                                    .child(provider.name.clone()),
                            )
                            .when_some(plan_badge, |this, badge| {
                                this.child(Tag::secondary().outline().xsmall().child(badge))
                            })
                            .when(!provider.enabled, |this| {
                                this.child(
                                    Tag::secondary()
                                        .xsmall()
                                        .child(disabled_tag.clone()),
                                )
                            }),
                    )
                    .child(
                        Button::new(format!("models-all-goto-{}", provider.id))
                            .label(go_to_provider_label.clone())
                            .ghost()
                            .xsmall()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.models_select_provider(&jump_id, window, cx);
                            })),
                    );

                list = list.child(group_header);
                for model in models {
                    list = list.child(self.render_model_row(
                        "all",
                        &provider.id,
                        provider.enabled,
                        model,
                        &row_labels,
                        cx,
                    ));
                }
            }
            list.into_any_element()
        };

        v_flex()
            .id("models-all-overview")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .child(
                v_flex()
                    .id("models-all-overview-scroll")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .overflow_y_scrollbar()
                    .child(header)
                    .child(toolbar)
                    .child(body),
            )
            .test_support()
            .into_any_element()
    }
}
