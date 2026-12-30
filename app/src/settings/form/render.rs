//! 通用 Schema 表单编辑器与搜索管道主从面板渲染。
//!
//! 统一遵循「纯墨灰阶 × 朱砂红」与 GPUI Kit 桌面规范：
//! - 全部间距、尺寸与字阶基于 `rem` 与主题语义 token；
//! - 零卡片套娃与彩色糖果胶囊，用 1px 细线与清晰字阶建立层次；
//! - 应用内动作使用 `Button`，选中态纯中性灰。

use std::collections::HashMap;

use gpui_kit::base::{Disableable as _, StyledExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::color_picker::ColorPicker;
use gpui_kit::component::input::{Input, NumberInput};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::Select;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, Context, Hsla, ImageSource, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement, SharedString, StatefulInteractiveElement as _, Styled,
    TestSupportExt as _, Window, div, img, rems, rgb,
};
use hare_core::core::config::APPEARANCE_CONFIG_ID;
use hare_plugin_api::config::{
    ComponentType, DataActionBinding, DetailActionDef, FieldAction, FieldUiMetadata,
    ModelPickerFilter, PathMode, SchemaKind, SchemaNode, WidgetHint,
};
use serde_json::Value;

use crate::corner::border_inner_radius;
use crate::theme;

use super::super::appearance_preview;
use super::super::chrome;
use super::super::model_picker::ModelSelectionHealth;
use super::super::schema::{self, Segment};
use super::super::shell::{Category, SettingsShell};
use super::{
    ActionFeedback, ActionMode, DetailOverrideDialogInput, DetailOverrideTarget,
    NumericControlKind, SearchTarget, array_item_path_mode, build_detail_override_index,
    classify_numeric_control, format_slider_readout, is_inline_row_widget,
    is_transient_effect_button_only, normalize_detail_match_key, path_id, pipeline_type_key,
    slider_unit_suffix, split_hotkey_tokens, text_kind, value_text,
};

/// 模型选择器在水平行中的下拉框宽度（`rem`），相对常规 `w_64`（16rem）更宽以容纳「提供商 · 模型名」。
const MODEL_PICKER_INLINE_WIDTH_REMS: f32 = 22.;
/// 模型选择器在非内联堆叠布局中的最大宽度（`rem`）。
const MODEL_PICKER_STACKED_MAX_WIDTH_REMS: f32 = 28.;

/// 渲染时使用的字段副本，避免在可变借用视图时继续借用 schema（仅限 `settings::form::render` 使用）。
#[derive(Clone)]
struct OwnedField {
    /// 字段键名。
    key: String,
    /// 字段 JSON Schema 描述节点。
    schema: SchemaNode,
    /// 字段 UI 渲染与可见性元数据。
    ui: FieldUiMetadata,
}

impl SettingsShell {
    /// 搜索管道：顶栏说明 Popover + 带启用计数的分组页签 + 精简主从面板。
    ///
    /// 参数：`window`/`cx` - GPUI 窗口与 `SettingsShell` 视图上下文。
    /// 返回：搜索管道设置页元素。
    pub(in crate::settings) fn render_pipeline(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const GROUPS: [(&str, &str); 8] = [
            ("DataSource", "settings.dataSource"),
            ("KeywordOptimizer", "settings.contentProcessor"),
            ("KeywordInjector", "settings.keywordInjector"),
            ("BiasRule", "settings.biasRule"),
            ("ExclusionRule", "settings.exclusionRule"),
            ("SearchEngine", "settings.searchEngine"),
            ("ScoreBooster", "settings.scoreBooster"),
            ("ActionExecutor", "settings.actionExecutor"),
        ];
        const STEPS: [(&str, &str); 8] = [
            (
                "settings.dataSource",
                "settings.pipelineFlow.steps.dataSource",
            ),
            (
                "settings.contentProcessor",
                "settings.pipelineFlow.steps.contentProcessor",
            ),
            (
                "settings.keywordInjector",
                "settings.pipelineFlow.steps.keywordInjector",
            ),
            ("settings.biasRule", "settings.pipelineFlow.steps.biasRule"),
            (
                "settings.exclusionRule",
                "settings.pipelineFlow.steps.exclusionRule",
            ),
            (
                "settings.searchEngine",
                "settings.pipelineFlow.steps.searchEngine",
            ),
            (
                "settings.scoreBooster",
                "settings.pipelineFlow.steps.scoreBooster",
            ),
            (
                "settings.actionExecutor",
                "settings.pipelineFlow.steps.actionExecutor",
            ),
        ];

        let active = self.pipeline_group().to_string();
        let all_pipeline_items = self.category_components(Category::Pipeline);
        let items = all_pipeline_items
            .iter()
            .filter(|item| pipeline_type_key(&item.component_type) == active)
            .cloned()
            .collect::<Vec<_>>();
        let selected_in_group = self
            .selected_component()
            .is_some_and(|id| items.iter().any(|item| item.component_id == id));
        let show_component_id = self.debug_enabled();
        let groups = GROUPS
            .into_iter()
            .map(|(key, label)| {
                let enabled_count = all_pipeline_items
                    .iter()
                    .filter(|item| pipeline_type_key(&item.component_type) == key && item.enabled)
                    .count();
                (key, self.tr(label), enabled_count)
            })
            .collect::<Vec<_>>();
        let steps = STEPS
            .into_iter()
            .map(|(label, desc)| (self.tr(label), self.tr(desc)))
            .collect::<Vec<_>>();
        let title = self.tr("settings.sidebar.pipeline");
        let flow_button = self.tr("settings.pipelineFlow.button");
        let flow_title = self.tr("settings.pipelineFlow.title");
        let single_engine_hint =
            (active == "SearchEngine").then(|| self.tr("settings.pipelineSingleEngineHint"));
        let empty_text = self.tr("settings.selectComponent");
        let group_label = groups
            .iter()
            .find(|(key, _, _)| *key == active)
            .map(|(_, label, _)| label.clone())
            .unwrap_or_default();

        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let secondary = cx.theme().secondary;
        let list_hover = cx.theme().list_hover;
        let sidebar_accent = cx.theme().sidebar_accent;
        let radius = cx.theme().radius;
        let radius_lg = cx.theme().radius_lg;
        let mono = cx.theme().mono_font_family.clone();

        let detail_children = if selected_in_group {
            self.render_component_scroll_children(window, cx, false)
        } else {
            vec![
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .child(div().text_sm().text_color(muted).child(empty_text))
                    .into_any_element(),
            ]
        };

        let inner_radius_lg = border_inner_radius(radius_lg);
        let flow_mono = mono.clone();
        let flow_popover = Popover::new("pipeline-flow-popover")
            .anchor(Anchor::TopRight)
            .trigger(
                Button::new("pipeline-flow-trigger")
                    .icon(IconName::Info)
                    .label(flow_button)
                    .ghost()
                    .small(),
            )
            .content(move |_, _, cx| {
                let pop_muted = cx.theme().muted_foreground;
                let pop_border = cx.theme().border;
                let pop_fg = cx.theme().foreground;
                v_flex()
                    .w(rems(30.))
                    .gap_3()
                    .child(
                        div()
                            .pb_2()
                            .border_b_1()
                            .border_color(pop_border)
                            .text_sm()
                            .font_semibold()
                            .text_color(pop_fg)
                            .child(flow_title.clone()),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_start()
                            .gap_x_4()
                            .gap_y_3()
                            .children(steps.iter().enumerate().map(|(index, (label, desc))| {
                                v_flex()
                                    .w(rems(13.5))
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_baseline()
                                            .child(
                                                div()
                                                    .font_family(flow_mono.clone())
                                                    .text_xs()
                                                    .text_color(pop_muted)
                                                    .child(format!("{:02}", index + 1)),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_medium()
                                                    .text_color(pop_fg)
                                                    .child(label.clone()),
                                            ),
                                    )
                                    .child(
                                        div().text_xs().text_color(pop_muted).child(desc.clone()),
                                    )
                                    .into_any_element()
                            })),
                    )
            })
            .into_any_element();

        let group_keys: Vec<&'static str> = groups.iter().map(|(key, _, _)| *key).collect();
        let active_ix = group_keys
            .iter()
            .position(|key| *key == active)
            .unwrap_or(0);
        let tabs = TabBar::new("pipeline-group-tabs")
            .underline()
            .menu(true)
            .w_full()
            .selected_index(active_ix)
            .children(groups.into_iter().map(|(_, label, enabled_count)| {
                let aria = format!("{label} {enabled_count}");
                Tab::new().aria_label(aria).child(
                    h_flex().items_center().gap_1().child(label).child(
                        div()
                            .font_family(mono.clone())
                            .text_xs()
                            .text_color(muted)
                            .child(enabled_count.to_string()),
                    ),
                )
            }))
            .on_click(cx.listener(move |this, ix: &usize, window, cx| {
                if let Some(key) = group_keys.get(*ix) {
                    this.set_pipeline_group(key, window, cx);
                }
            }));

        let mut list = v_flex().gap_0p5().p_1p5();
        for item in &items {
            let id = item.component_id.clone();
            let tooltip_id = id.clone();
            let name = self.tr(&item.component_name);
            let enabled = item.enabled;
            let selected = self.selected_component() == Some(id.as_str());
            let switch_id = id.clone();
            list = list.child(
                h_flex()
                    .id(format!("pipeline-item-{id}"))
                    .when(show_component_id, |this| this.min_h_12())
                    .when(!show_component_id, |this| this.min_h_10())
                    .px_2p5()
                    .py_2()
                    .gap_2p5()
                    .items_center()
                    .rounded(radius)
                    .when(selected, |this| this.bg(sidebar_accent))
                    .when(!selected, |this| {
                        this.hover(move |style| style.bg(list_hover))
                    })
                    .when(!enabled, |this| this.opacity(0.55))
                    .tooltip(move |window, cx| Tooltip::new(tooltip_id.clone()).build(window, cx))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.select_component(&id, None, window, cx);
                        }),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .when(selected, |this| this.font_semibold())
                                    .when(!selected, |this| this.font_medium())
                                    .child(name.clone()),
                            )
                            .when(show_component_id, |this| {
                                this.child(
                                    div()
                                        .truncate()
                                        .font_family(mono.clone())
                                        .text_xs()
                                        .text_color(muted)
                                        .child(item.component_id.clone()),
                                )
                            }),
                    )
                    .child(
                        Switch::new(format!("pipeline-switch-{switch_id}"))
                            .checked(enabled)
                            .small()
                            .accessibility_label(name)
                            .on_change(cx.listener(move |this, checked, window, cx| {
                                this.set_component_enabled(&switch_id, *checked, window, cx);
                            })),
                    ),
            );
        }

        let save_indicator = selected_in_group
            .then(|| {
                chrome::render_save_indicator(
                    self.form.save_state,
                    self.tr("settings.saving").into(),
                    self.tr("settings.saved").into(),
                    cx,
                )
            })
            .flatten();

        v_flex()
            .size_full()
            .min_h_0()
            .child(chrome::render_page_header(
                title.into(),
                save_indicator,
                Some(flow_popover),
                cx,
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .px_6()
                    .pt_4()
                    .pb_5()
                    .gap_3()
                    .child(tabs)
                    .when_some(single_engine_hint, |this, hint| {
                        this.child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(muted)
                                .child(Icon::new(IconName::Info).xsmall().text_color(muted))
                                .child(div().min_w_0().child(hint)),
                        )
                    })
                    .child(
                        h_flex()
                            .flex_1()
                            .min_h_0()
                            .items_stretch()
                            .border_1()
                            .border_color(border)
                            .rounded(radius_lg)
                            .overflow_hidden()
                            .child(
                                v_flex()
                                    .w(rems(13.))
                                    .flex_shrink_0()
                                    .h_full()
                                    .min_h_0()
                                    .border_r_1()
                                    .border_color(border)
                                    .child(
                                        h_flex()
                                            .h_9()
                                            .px_3()
                                            .items_center()
                                            .rounded_tl(inner_radius_lg)
                                            .bg(secondary)
                                            .border_b_1()
                                            .border_color(border)
                                            .child(
                                                div().text_xs().font_semibold().child(group_label),
                                            )
                                            .child(div().flex_1())
                                            .child(
                                                div()
                                                    .font_family(mono)
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(items.len().to_string()),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_h_0()
                                            .overflow_y_scrollbar()
                                            .id("pipeline-list")
                                            .child(list),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .h_full()
                                    .id("pipeline-detail-scroll")
                                    .overflow_y_scroll()
                                    .track_scroll(&self.form.scroll_handle)
                                    .vertical_scrollbar(&self.form.scroll_handle)
                                    .children(detail_children),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// 渲染外观设置页「主题」卡片内嵌的实时搜索窗预览舞台。
    fn render_appearance_preview_row(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let compact = appearance_preview::should_use_compact_preview(
            window.viewport_size().height,
            window.rem_size(),
        );
        let has_dark_bg_image = self
            .form
            .draft
            .get("bg_image_dark")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let bg_image = if self.form.appearance_preview_dark && has_dark_bg_image {
            self.form.images.get("bg_image_dark").cloned()
        } else {
            self.form.images.get("bg_image").cloned()
        };
        let props = appearance_preview::AppearancePreviewProps {
            draft: &self.form.draft,
            preview_dark: self.form.appearance_preview_dark,
            compact,
            bg_image,
            labels: appearance_preview::AppearancePreviewLabels {
                title: self.tr("settings.appearancePreview.title").into(),
                light: self.tr("settings.appearancePreview.light").into(),
                dark: self.tr("settings.appearancePreview.dark").into(),
                sample_title_primary: self
                    .tr("settings.appearancePreview.sampleTitlePrimary")
                    .into(),
                sample_subtitle_primary: self
                    .tr("settings.appearancePreview.sampleSubtitlePrimary")
                    .into(),
                sample_title_secondary: self
                    .tr("settings.appearancePreview.sampleTitleSecondary")
                    .into(),
                sample_subtitle_secondary: self
                    .tr("settings.appearancePreview.sampleSubtitleSecondary")
                    .into(),
                sample_footer_open: self.tr("settings.appearancePreview.footerOpen").into(),
                sample_footer_actions: self.tr("settings.appearancePreview.footerActions").into(),
                sample_footer_settings: self.tr("settings.appearancePreview.footerSettings").into(),
            },
        };
        appearance_preview::render_appearance_preview_stage(
            props,
            cx.listener(|this, is_dark: &bool, _window, cx| {
                if this.form.appearance_preview_dark != *is_dark {
                    this.form.appearance_preview_dark = *is_dark;
                    cx.notify();
                }
            }),
            cx,
        )
    }

    /// 组件设置页（带页签、插件返回栏与启用开关外壳）。
    pub(in crate::settings) fn render_component_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(component) = self.component_info().cloned() else {
            return div()
                .p_6()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(self.tr("settings.selectComponent"))
                .into_any_element();
        };
        if self.component_schema().is_none() {
            return div()
                .p_6()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(self.tr("settings.selectComponent"))
                .into_any_element();
        }
        let (plugin_back_bar, header) = self.render_component_page_header(cx, true);
        let scroll_children = self.render_component_scroll_children(window, cx, true);
        v_flex()
            .size_full()
            .min_h_0()
            .when_some(plugin_back_bar, |this, bar| this.child(bar))
            .child(header)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .id(format!(
                        "settings-component-scroll-{}",
                        component.component_id
                    ))
                    .overflow_y_scroll()
                    .track_scroll(&self.form.scroll_handle)
                    .vertical_scrollbar(&self.form.scroll_handle)
                    .children(scroll_children),
            )
            .into_any_element()
    }

    /// 渲染组件设置页顶部栏（可选插件多页签返回条 + 统一顶栏脊柱/页签栏）。
    fn render_component_page_header(
        &mut self,
        cx: &mut Context<Self>,
        with_chrome: bool,
    ) -> (Option<AnyElement>, AnyElement) {
        let Some(component) = self.component_info().cloned() else {
            return (None, div().into_any_element());
        };
        let in_plugin_scope = with_chrome && self.category() == Category::Plugins;
        let plugin_scope = in_plugin_scope
            .then(|| self.plugin_component_scope().cloned())
            .flatten();
        let tabs = if let Some(scope) = &plugin_scope {
            self.components_by_ids(&scope.component_ids)
        } else if in_plugin_scope {
            vec![component.clone()]
        } else {
            self.category_components(self.category())
        };
        let title = self.tr(&component.component_name);
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let mono = cx.theme().mono_font_family.clone();

        let save_indicator = with_chrome
            .then(|| {
                chrome::render_save_indicator(
                    self.form.save_state,
                    self.tr("settings.saving").into(),
                    self.tr("settings.saved").into(),
                    cx,
                )
            })
            .flatten();

        let scope_name = plugin_scope
            .as_ref()
            .map(|scope| scope.name.clone())
            .unwrap_or_else(|| title.clone());
        let scope_id = plugin_scope
            .as_ref()
            .map(|scope| scope.plugin_id.clone())
            .unwrap_or_else(|| component.component_id.clone());

        let build_plugin_header = |this: &mut Self,
                                   save_el: Option<AnyElement>,
                                   bordered: bool,
                                   cx: &Context<Self>|
         -> AnyElement {
            let back_btn = Button::new("plugin-component-settings-back")
                .icon(IconName::ArrowLeft)
                .tooltip(this.tr("common.back"))
                .outline()
                .small()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_plugin_component_settings(window, cx)
                }))
                .into_any_element();
            let scope_title = h_flex()
                .min_w_0()
                .items_baseline()
                .gap_2p5()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_lg()
                        .font_semibold()
                        .text_color(fg)
                        .child(scope_name.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(mono.clone())
                        .text_xs()
                        .text_color(muted)
                        .child(scope_id.clone()),
                )
                .into_any_element();
            chrome::render_page_header_with(
                Some(back_btn),
                scope_title,
                None,
                save_el,
                None,
                bordered,
                cx,
            )
        };

        if with_chrome && tabs.len() > 1 {
            let tab_ids: Vec<String> = tabs.iter().map(|tab| tab.component_id.clone()).collect();
            let selected_ix = self
                .selected_component()
                .and_then(|current| tab_ids.iter().position(|id| id == current))
                .unwrap_or(0);
            let tab_bar = TabBar::new(format!("settings-tabs-{:?}", self.category()))
                .underline()
                .w_full()
                .selected_index(selected_ix)
                .children(
                    tabs.into_iter()
                        .map(|tab| Tab::new().label(self.tr(&tab.component_name))),
                )
                .on_click(cx.listener(move |this, ix: &usize, window, cx| {
                    if let Some(id) = tab_ids.get(*ix) {
                        if in_plugin_scope {
                            this.select_plugin_scope_component(id, window, cx);
                        } else {
                            this.select_component(id, None, window, cx);
                        }
                    }
                }));
            let top_header = if in_plugin_scope {
                build_plugin_header(self, save_indicator, false, cx)
            } else {
                let category_title = self.category_label(self.category());
                chrome::render_page_header_with(
                    None,
                    div()
                        .min_w_0()
                        .truncate()
                        .text_lg()
                        .font_semibold()
                        .text_color(fg)
                        .child(category_title)
                        .into_any_element(),
                    None,
                    save_indicator,
                    None,
                    false,
                    cx,
                )
            };
            let tabs_row = div()
                .flex_shrink_0()
                .w_full()
                .px_6()
                .child(tab_bar)
                .into_any_element();
            (Some(top_header), tabs_row)
        } else if in_plugin_scope {
            let header = build_plugin_header(self, save_indicator, true, cx);
            (None, header)
        } else {
            let header = chrome::render_page_header(title.into(), save_indicator, None, cx);
            (None, header)
        }
    }

    /// 渲染组件设置页滚动容器的扁平直属子元素列表。
    ///
    /// 将各个 `render_setting_group` 分组容器与自带外框的复合控件平铺为
    /// `track_scroll(&self.form.scroll_handle)` 的直接子项，避免复合控件双层边框嵌套，
    /// 同时确保 `ScrollHandle::scroll_to_item` 可定位任意包含目标字段的区块。
    pub(super) fn render_component_scroll_children(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        with_chrome: bool,
    ) -> Vec<AnyElement> {
        let (fields, has_configurable_fields) = {
            let Some(schema) = self.component_schema() else {
                return vec![
                    div()
                        .p_6()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(self.tr("settings.selectComponent"))
                        .into_any_element(),
                ];
            };
            let fields: Vec<OwnedField> =
                schema::object_fields(&schema.contribution.properties, &schema.contribution.ui)
                    .into_iter()
                    .map(|field| OwnedField {
                        key: field.key.to_string(),
                        schema: field.schema.clone(),
                        ui: field.ui.clone(),
                    })
                    .collect();
            (fields, !schema.contribution.properties.is_empty())
        };
        let Some(component) = self.component_info().cloned() else {
            return vec![
                div()
                    .p_6()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.tr("settings.selectComponent"))
                    .into_any_element(),
            ];
        };

        let title = self.tr(&component.component_name);
        let description = self.tr(&component.component_description);
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let show_enable_toggle = with_chrome && component.component_type != ComponentType::Core;
        let wrap_row = |el: AnyElement, top_pad: bool| -> AnyElement {
            div()
                .w_full()
                .max_w(rems(50.))
                .flex_shrink_0()
                .px_6()
                .when(top_pad, |this| this.pt_4())
                .child(el)
                .into_any_element()
        };

        let mut children: Vec<AnyElement> = Vec::new();
        if !with_chrome {
            let (_, header) = self.render_component_page_header(cx, false);
            children.push(header);
        }

        if show_enable_toggle {
            let enable_label = self
                .tr("settings.enableComponent")
                .replace("{name}", &title);
            let status_tag = if component.enabled {
                Tag::success()
                    .outline()
                    .small()
                    .child(self.tr("settings.enabled"))
            } else {
                Tag::secondary()
                    .outline()
                    .small()
                    .child(self.tr("settings.disabled"))
            };
            let hint_text = if !description.is_empty() {
                description.clone()
            } else {
                self.tr("settings.enableComponentHint")
            };
            let bar = h_flex()
                .w_full()
                .px_4()
                .py_3()
                .gap_4()
                .items_center()
                .justify_between()
                .rounded(cx.theme().radius_lg)
                .bg(cx.theme().secondary)
                .border_1()
                .border_color(border)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(div().text_sm().font_medium().child(enable_label.clone()))
                                .child(status_tag),
                        )
                        .child(div().text_xs().text_color(muted).child(hint_text)),
                )
                .child(
                    Switch::new(format!(
                        "settings-component-enabled-{}",
                        component.component_id
                    ))
                    .checked(component.enabled)
                    .accessibility_label(enable_label)
                    .on_change(cx.listener(|this, checked, window, cx| {
                        if *checked != this.component_info().is_some_and(|info| info.enabled) {
                            this.toggle_enabled(window, cx);
                        }
                    })),
                )
                .into_any_element();
            children.push(wrap_row(
                div().w_full().pb_3().child(bar).into_any_element(),
                children.is_empty(),
            ));
        }

        let is_appearance = component.component_id == APPEARANCE_CONFIG_ID;
        let preview_dark = self.form.appearance_preview_dark;
        let mut primary_groups: Vec<(String, Vec<OwnedField>)> = Vec::new();
        let mut advanced_groups: Vec<(String, Vec<OwnedField>)> = Vec::new();
        for field in fields {
            if !self.field_visible(&field.ui, &[]) {
                continue;
            }
            let group = field.ui.group.clone().unwrap_or_default();
            if is_appearance {
                if !preview_dark && group == appearance_preview::DARK_COLORS_GROUP_KEY {
                    continue;
                }
                if preview_dark && group == appearance_preview::LIGHT_COLORS_GROUP_KEY {
                    continue;
                }
            }
            let target_groups =
                if is_appearance && appearance_preview::is_advanced_typography_group(&group) {
                    &mut advanced_groups
                } else {
                    &mut primary_groups
                };
            if let Some((_, items)) = target_groups.iter_mut().find(|(name, _)| *name == group) {
                items.push(field);
            } else {
                target_groups.push((group, vec![field]));
            }
        }

        let reveal_top_key = self
            .form
            .revealed_field
            .as_deref()
            .map(|target| target.split('.').next().unwrap_or(target).to_string());
        let mut reveal_scroll_index: Option<usize> = None;

        if primary_groups.is_empty() && advanced_groups.is_empty() {
            let empty_el = div()
                .py_6()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(self.tr("settings.noConfigurableFields"))
                .into_any_element();
            children.push(wrap_row(empty_el, children.is_empty()));
        } else {
            let render_group_list = |this: &mut Self,
                                     group_list: Vec<(String, Vec<OwnedField>)>,
                                     start_index: usize,
                                     tight_first_gap: bool,
                                     children: &mut Vec<AnyElement>,
                                     reveal_ix: &mut Option<usize>,
                                     window: &mut Window,
                                     cx: &mut Context<Self>| {
                for (offset, (group, group_fields)) in group_list.into_iter().enumerate() {
                    let group_index = start_index + offset;
                    let is_theme_group =
                        is_appearance && group == appearance_preview::THEME_GROUP_KEY;
                    let is_palette_group = is_appearance
                        && (group == appearance_preview::LIGHT_COLORS_GROUP_KEY
                            || group == appearance_preview::DARK_COLORS_GROUP_KEY);
                    let group_title = if is_palette_group {
                        Some(this.tr(appearance_preview::COLORS_GROUP_TITLE_KEY))
                    } else {
                        (!group.is_empty()).then(|| this.tr(&group))
                    };
                    let mut group_title_emitted = false;
                    let mut is_first_block_in_group = true;
                    let mut scalar_buf: Vec<OwnedField> = Vec::new();

                    let flush_scalar_buf =
                        |this: &mut Self,
                         buf: &mut Vec<OwnedField>,
                         children: &mut Vec<AnyElement>,
                         title_emitted: &mut bool,
                         first_block: &mut bool,
                         reveal_ix: &mut Option<usize>,
                         append_preview: bool,
                         window: &mut Window,
                         cx: &mut Context<Self>| {
                            if buf.is_empty() {
                                return;
                            }
                            let drained = std::mem::take(buf);
                            let total = drained.len() + usize::from(append_preview);
                            let mut rows = Vec::with_capacity(total);
                            let mut contains_reveal = false;
                            for (ix, field) in drained.into_iter().enumerate() {
                                if reveal_top_key.as_deref() == Some(field.key.as_str()) {
                                    contains_reveal = true;
                                }
                                let path = vec![Segment::Key(field.key.clone())];
                                let corners = Some((ix == 0, ix + 1 == total));
                                rows.push(this.render_field(
                                    &field,
                                    &path,
                                    &[],
                                    true,
                                    false,
                                    corners,
                                    window,
                                    cx,
                                ));
                            }
                            if append_preview {
                                rows.push(this.render_appearance_preview_row(window, cx));
                            }
                            let (heading, trailing) = if !*title_emitted {
                                *title_emitted = true;
                                let trailing = is_palette_group.then(|| {
                                    appearance_preview::render_palette_mode_tabs(
                                        "appearance-palette-mode",
                                        preview_dark,
                                        this.tr("settings.appearancePreview.light").into(),
                                        this.tr("settings.appearancePreview.dark").into(),
                                        cx.listener(|this, is_dark: &bool, _window, cx| {
                                            if this.form.appearance_preview_dark != *is_dark {
                                                this.form.appearance_preview_dark = *is_dark;
                                                cx.notify();
                                            }
                                        }),
                                    )
                                });
                                (group_title.clone().map(Into::into), trailing)
                            } else {
                                (None, None)
                            };
                            let block = chrome::render_setting_group(heading, trailing, rows, cx);
                            let is_top =
                                children.is_empty() || (!with_chrome && children.len() == 1);
                            let spaced = div()
                                .w_full()
                                .when(!is_top && *first_block && group_index == 0, |this| {
                                    this.pt_2()
                                })
                                .when(
                                    !is_top && *first_block && offset == 0 && tight_first_gap,
                                    |this| this.pt_3(),
                                )
                                .when(
                                    !is_top
                                        && *first_block
                                        && group_index > 0
                                        && !(offset == 0 && tight_first_gap),
                                    |this| this.pt_5(),
                                )
                                .when(!is_top && !*first_block, |this| this.pt_3())
                                .child(block)
                                .into_any_element();
                            if contains_reveal {
                                *reveal_ix = Some(children.len());
                            }
                            children.push(wrap_row(spaced, is_top));
                            *first_block = false;
                        };

                    for field in group_fields {
                        let widget = schema::widget_of(&field.schema, &field.ui);
                        if chrome::is_composite_self_framed_widget(&widget) {
                            flush_scalar_buf(
                                this,
                                &mut scalar_buf,
                                children,
                                &mut group_title_emitted,
                                &mut is_first_block_in_group,
                                reveal_ix,
                                false,
                                window,
                                cx,
                            );
                            let heading = if !group_title_emitted {
                                group_title_emitted = true;
                                group_title.clone()
                            } else {
                                None
                            };
                            let path = vec![Segment::Key(field.key.clone())];
                            let row = this.render_field(
                                &field,
                                &path,
                                &[],
                                true,
                                false,
                                None,
                                window,
                                cx,
                            );
                            let is_top =
                                children.is_empty() || (!with_chrome && children.len() == 1);
                            let composite_block = v_flex()
                                .w_full()
                                .when(
                                    !is_top && is_first_block_in_group && group_index == 0,
                                    |this| this.pt_2(),
                                )
                                .when(
                                    !is_top && is_first_block_in_group && group_index > 0,
                                    |this| this.pt_5(),
                                )
                                .when(!is_top && !is_first_block_in_group, |this| this.pt_3())
                                .when_some(heading, |this, label| {
                                    this.child(
                                        div()
                                            .px_1()
                                            .pb_1p5()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(muted)
                                            .child(label),
                                    )
                                })
                                .child(row)
                                .into_any_element();
                            if reveal_top_key.as_deref() == Some(field.key.as_str()) {
                                *reveal_ix = Some(children.len());
                            }
                            children.push(wrap_row(composite_block, is_top));
                            is_first_block_in_group = false;
                        } else {
                            scalar_buf.push(field);
                        }
                    }

                    flush_scalar_buf(
                        this,
                        &mut scalar_buf,
                        children,
                        &mut group_title_emitted,
                        &mut is_first_block_in_group,
                        reveal_ix,
                        is_theme_group,
                        window,
                        cx,
                    );
                }
            };

            let primary_count = primary_groups.len();
            render_group_list(
                self,
                primary_groups,
                0,
                false,
                &mut children,
                &mut reveal_scroll_index,
                window,
                cx,
            );

            if is_appearance && !advanced_groups.is_empty() {
                let expanded = self.form.appearance_advanced_expanded;
                let fg = cx.theme().foreground;
                let list_hover = cx.theme().list_hover;
                let group_box = cx.theme().group_box;
                let radius_lg = cx.theme().radius_lg;
                let disclosure_title = self.tr("settings.appearanceAdvanced.title");
                let disclosure_summary = self.tr("settings.appearanceAdvanced.summary");
                let toggle_bar = div()
                    .w_full()
                    .pt_5()
                    .child(
                        h_flex()
                            .id("appearance-advanced-typography-toggle")
                            .aria_label(disclosure_title.clone())
                            .cursor_pointer()
                            .w_full()
                            .px_4()
                            .py_3()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .rounded(radius_lg)
                            .border_1()
                            .border_color(border)
                            .bg(group_box)
                            .hover(move |style| style.bg(list_hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form.appearance_advanced_expanded =
                                    !this.form.appearance_advanced_expanded;
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(if expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .small()
                                        .text_color(muted),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_medium()
                                            .text_color(fg)
                                            .child(disclosure_title),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(disclosure_summary),
                            )
                            .test_support(),
                    )
                    .into_any_element();
                children.push(wrap_row(toggle_bar, children.is_empty()));

                if expanded {
                    render_group_list(
                        self,
                        advanced_groups,
                        primary_count + 1,
                        true,
                        &mut children,
                        &mut reveal_scroll_index,
                        window,
                        cx,
                    );
                }
            }
        }

        if self.form.pending_reveal_scroll {
            if let Some(ix) = reveal_scroll_index {
                self.form.scroll_handle.scroll_to_item(ix);
            }
            self.form.pending_reveal_scroll = false;
        }

        if has_configurable_fields {
            let footer = h_flex()
                .w_full()
                .mt_5()
                .pt_4()
                .border_t_1()
                .border_color(border)
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .text_color(muted)
                        .child(self.tr("settings.resetSectionTitle")),
                )
                .child(
                    Button::new("settings-reset")
                        .icon(IconName::RotateCw)
                        .label(self.tr("settings.resetWithEllipsis"))
                        .outline()
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_reset_component(window, cx)
                        })),
                )
                .into_any_element();
            children.push(wrap_row(footer, false));
        }

        if let Some(last) = children.pop() {
            children.push(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .pb_6()
                    .child(last)
                    .into_any_element(),
            );
        }
        children
    }

    /// 渲染一个对象作用域的字段列表。
    fn render_object_fields(
        &mut self,
        fields: Vec<OwnedField>,
        scope: &[Segment],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut list = v_flex().w_full();
        let visible_fields: Vec<OwnedField> = fields
            .into_iter()
            .filter(|field| self.field_visible(&field.ui, scope))
            .collect();
        let total = visible_fields.len();
        for (index, field) in visible_fields.into_iter().enumerate() {
            let mut path = scope.to_vec();
            path.push(Segment::Key(field.key.clone()));
            let draw_divider = scope.is_empty() && index + 1 < total;
            list = list.child(self.render_field(
                &field,
                &path,
                scope,
                true,
                draw_divider,
                None,
                window,
                cx,
            ));
        }
        list.into_any_element()
    }

    /// 渲染单个字段：按控件类型智能分派「左文右控」水平行或「上下宽幅」行。
    ///
    /// 参数：`group_corners` - 当字段位于 `render_setting_group` 容器内时传入
    /// `Some((是否首行, 是否末行))`，用于让高亮背景与左侧指示条贴合容器内壁同心圆角。
    #[allow(clippy::too_many_arguments)]
    fn render_field(
        &mut self,
        field: &OwnedField,
        path: &[Segment],
        scope: &[Segment],
        show_label: bool,
        draw_divider: bool,
        group_corners: Option<(bool, bool)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let widget = schema::widget_of(&field.schema, &field.ui);
        let current = self.value(path).cloned().unwrap_or(Value::Null);
        let label = self.tr(&field.ui.label);
        let description = self.tr(&field.ui.description);
        let note = field
            .ui
            .note
            .as_deref()
            .map(|note| self.tr(note))
            .filter(|note| !note.is_empty());
        let read_only = field.ui.read_only;

        let is_color = matches!(&widget, WidgetHint::Color);
        let is_number = matches!(&widget, WidgetHint::Number);
        let widget_kind = widget.clone();
        let has_data_select_binding = matches!(widget_kind, WidgetHint::Select)
            && matches!(field.ui.action, Some(FieldAction::Data(_)));
        let select_option_count = if matches!(widget_kind, WidgetHint::Select) {
            if has_data_select_binding {
                self.data_options(path).map(|o| o.len()).unwrap_or(0)
            } else {
                string_options(&field.schema).len()
            }
        } else {
            0
        };
        let array_widget = matches!(
            widget_kind,
            WidgetHint::List
                | WidgetHint::Tags
                | WidgetHint::Table
                | WidgetHint::Cards
                | WidgetHint::MasterDetail
                | WidgetHint::SearchTable
        );
        let compact = !show_label;
        let button_only_effect =
            is_transient_effect_button_only(&widget_kind, field.ui.action.as_ref());
        let mut action_button = field.ui.action.clone().and_then(|action| {
            let data_select =
                matches!(widget_kind, WidgetHint::Select) && matches!(action, FieldAction::Data(_));
            let search_table = matches!(widget_kind, WidgetHint::SearchTable);
            if data_select || search_table {
                return None;
            }
            let label = self.action_label(&action);
            Some(self.render_action_button(path, scope, read_only, compact, action, label, cx))
        });

        let inline_row = show_label
            && scope.is_empty()
            && !has_data_select_binding
            && action_button.is_none()
            && is_inline_row_widget(&widget_kind, select_option_count);

        let mut model_status_row: Option<AnyElement> = None;
        let control = (!button_only_effect).then(|| match widget {
            WidgetHint::Toggle => {
                let checked = current.as_bool().unwrap_or(false);
                let path = path.to_vec();
                Switch::new(format!("settings-switch-{}", path_id(path.as_slice())))
                    .checked(checked)
                    .disabled(read_only)
                    .when(compact, |this| this.small())
                    .accessibility_label(label.clone())
                    .on_change(cx.listener(move |this, checked, window, cx| {
                        this.set_bool(&path, *checked, window, cx);
                    }))
                    .into_any_element()
            }
            WidgetHint::Select => self.render_select(
                field, path, &current, read_only, inline_row, compact, window, cx,
            ),
            WidgetHint::Model { filter } => {
                let (control_el, status_el) = self.render_model_picker(
                    field, path, &filter, read_only, inline_row, compact, window, cx,
                );
                model_status_row = status_el;
                control_el
            }
            WidgetHint::MultiSelect => {
                self.render_multi(field, path, &current, read_only, compact, cx)
            }
            WidgetHint::Path { mode } => {
                let path = path.to_vec();
                let value = value_text(&current);
                let input = self
                    .input(&path)
                    .map(|input| {
                        Input::new(&input)
                            .when(compact, |this| this.small())
                            .w_full()
                            .disabled(read_only)
                            .into_any_element()
                    })
                    .unwrap_or_else(|| {
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(value.clone())
                            .into_any_element()
                    });
                let directory = matches!(mode, PathMode::Directory);
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(input))
                    .child(
                        Button::new(format!("settings-path-{}", path_id(&path)))
                            .label(self.tr("settings.selectPath"))
                            .outline()
                            .when(compact, |this| this.small())
                            .disabled(read_only)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pick_path(path.clone(), directory, window, cx);
                            })),
                    )
                    .into_any_element()
            }
            WidgetHint::Image { max_size, .. } => {
                let path = path.to_vec();
                let current_text = value_text(&current);
                let has_value = !current_text.is_empty();
                let resource_id = field.key.clone();
                if has_value {
                    self.ensure_image(&path, &current_text, window, cx);
                }
                let image_error = self.image_error(&path).map(str::to_string);
                let has_image_error = image_error.is_some();
                let danger = cx.theme().danger;
                h_flex()
                    .gap_2()
                    .items_center()
                    .when_some(self.image(&path), |this, image| {
                        this.child(
                            img(ImageSource::Image(image))
                                .size_9()
                                .rounded(cx.theme().radius),
                        )
                    })
                    .when_some(image_error, |this, err_detail| {
                        let path_for_retry = path.clone();
                        this.child(
                            h_flex()
                                .id(format!("settings-image-error-{}", path_id(&path)))
                                .gap_1()
                                .items_center()
                                .tooltip(move |window, cx| {
                                    Tooltip::new(err_detail.clone()).build(window, cx)
                                })
                                .child(Icon::new(IconName::CircleAlert).xsmall().text_color(danger))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(danger)
                                        .child(self.tr("settings.imageLoadFailed")),
                                ),
                        )
                        .child(
                            Button::new(format!("settings-image-retry-{}", path_id(&path)))
                                .label(self.tr("settings.retry"))
                                .outline()
                                .when(compact, |this| this.small())
                                .disabled(read_only)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.clear_image(&path_for_retry, cx);
                                    cx.notify();
                                })),
                        )
                    })
                    .when(has_value && !has_image_error, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(self.tr("settings.imageSet")),
                        )
                    })
                    .child(
                        Button::new(format!("settings-image-{}", path_id(&path)))
                            .label(if has_value {
                                self.tr("settings.imageReselect")
                            } else {
                                self.tr("settings.imageSelect")
                            })
                            .outline()
                            .when(compact, |this| this.small())
                            .disabled(read_only)
                            .on_click(cx.listener({
                                let path = path.clone();
                                move |this, _, window, cx| {
                                    this.pick_image(
                                        path.clone(),
                                        resource_id.clone(),
                                        max_size,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .when(has_value, |this| {
                        let path = path.clone();
                        this.child(
                            Button::new(format!("settings-image-clear-{}", path_id(&path)))
                                .label(self.tr("settings.imageClear"))
                                .outline()
                                .when(compact, |this| this.small())
                                .disabled(read_only)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.clear_image(&path, cx);
                                    this.set_value(&path, Value::String(String::new()), window, cx);
                                })),
                        )
                    })
                    .into_any_element()
            }
            WidgetHint::Font { action, component } => self.render_font(
                path, &action, &component, read_only, inline_row, compact, window, cx,
            ),
            WidgetHint::Hotkey { require_modifier } => self.render_hotkey(
                path,
                &current,
                read_only,
                require_modifier,
                inline_row,
                compact,
                cx,
            ),
            WidgetHint::Text | WidgetHint::Textarea | WidgetHint::Number | WidgetHint::Color => {
                let path = path.to_vec();
                let value = value_text(&current);
                let mono = cx.theme().mono_font_family.clone();
                let field_invalid = self.field_validation_error(&path).is_some();
                let danger = cx.theme().danger;
                if is_number {
                    match classify_numeric_control(&field.schema) {
                        NumericControlKind::Slider {
                            min,
                            max,
                            step,
                            is_integer,
                        } => {
                            let display_val = current.as_f64().unwrap_or(min).clamp(min, max);
                            let unit = slider_unit_suffix(self.selected_component(), &field.key);
                            let readout = format!(
                                "{}{unit}",
                                format_slider_readout(display_val, step, is_integer)
                            );
                            if let Some(slider) = self.slider(&path) {
                                h_flex()
                                    .items_center()
                                    .gap_3()
                                    .when(inline_row, |this| this.w(rems(15.5)))
                                    .when(!inline_row, |this| this.w_full())
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Slider::new(&slider)
                                                .horizontal()
                                                .disabled(read_only)
                                                .accessibility_label(label.clone()),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .w(rems(4.25))
                                            .flex_shrink_0()
                                            .text_right()
                                            .text_xs()
                                            .font_family(mono)
                                            .text_color(cx.theme().muted_foreground)
                                            .child(readout),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .text_xs()
                                    .font_family(mono)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(readout)
                                    .into_any_element()
                            }
                        }
                        NumericControlKind::Stepper { .. } => {
                            let number_control = self
                                .input(&path)
                                .map(|input| {
                                    NumberInput::new(&input)
                                        .when(inline_row || compact, |this| this.small())
                                        .when(field_invalid, |this| this.border_color(danger))
                                        .disabled(read_only)
                                        .accessibility_label(label.clone())
                                        .when(inline_row, |this| this.w(rems(8.5)))
                                        .when(!inline_row, |this| this.w_full())
                                        .into_any_element()
                                })
                                .unwrap_or_else(|| {
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(value.clone())
                                        .into_any_element()
                                });
                            div()
                                .when(!inline_row, |this| this.flex_1().min_w_0())
                                .font_family(mono)
                                .child(number_control)
                                .into_any_element()
                        }
                    }
                } else {
                    let input = self
                        .input(&path)
                        .map(|input| {
                            Input::new(&input)
                                .when(compact, |this| this.small())
                                .when(field_invalid, |this| this.border_color(danger))
                                .w_full()
                                .disabled(read_only)
                                .into_any_element()
                        })
                        .unwrap_or_else(|| {
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(value.clone())
                                .into_any_element()
                        });
                    if is_color {
                        let picker = (!read_only).then(|| self.color_picker(&path)).flatten();
                        let swatch_el = if let Some(picker) = picker {
                            ColorPicker::new(&picker)
                                .anchor(Anchor::TopRight)
                                .featured_colors(hare_featured_colors())
                                .accessibility_label(label.clone())
                                .when(compact, |this| this.small())
                                .into_any_element()
                        } else {
                            let swatch = theme::parse_css_color(&value);
                            div()
                                .when(compact, |this| this.size_6())
                                .when(!compact, |this| this.size_8())
                                .flex_shrink_0()
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(cx.theme().input)
                                .when_some(swatch, |this, color| this.bg(color))
                                .into_any_element()
                        };
                        let input_box = if inline_row {
                            div().w(rems(7.5)).font_family(mono).child(input)
                        } else {
                            div().flex_1().min_w_0().font_family(mono).child(input)
                        };
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(swatch_el)
                            .child(input_box)
                            .into_any_element()
                    } else {
                        let input_box = if inline_row {
                            div().w_64().child(input)
                        } else {
                            div().flex_1().min_w_0().child(input)
                        };
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(input_box)
                            .into_any_element()
                    }
                }
            }
            WidgetHint::List
            | WidgetHint::Tags
            | WidgetHint::Table
            | WidgetHint::Cards
            | WidgetHint::MasterDetail
            | WidgetHint::SearchTable => {
                self.render_array(field, path, scope, read_only, window, cx)
            }
        });

        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let primary = cx.theme().primary;
        let reveal_bg = primary.opacity(0.10);
        let radius = cx.theme().radius;
        let group_inner_radius = border_inner_radius(cx.theme().radius_lg);
        let in_group = group_corners.is_some();
        let is_revealed = scope.is_empty()
            && self.form.revealed_field.as_deref().is_some_and(|target| {
                let top = target.split('.').next().unwrap_or(target);
                top == field.key
            });
        let inline_hint = self
            .field_validation_error(path)
            .map(|key| (self.tr(key), cx.theme().danger))
            .or_else(|| {
                self.field_backend_error(path)
                    .map(|error| (error.to_string(), cx.theme().danger))
            })
            .or_else(|| {
                (matches!(&widget_kind, WidgetHint::Hotkey { .. })
                    && self.hotkey_need_modifier_hint(path))
                .then(|| (self.tr("settings.hotkeyNeedModifier"), cx.theme().warning))
            });
        // 三层渐进披露：desc 为空时呈单行自解释态，desc 非空时仅展示一行高信号决策提示，
        // 边界条件/公式/平台差异等补充 note 统一收敛在标签旁的 ⓘ 换行提示泡中，不平铺正文。
        let has_description = !description.trim().is_empty();
        let tooltip_note = note;
        let build_label_block = || {
            let label_row = h_flex()
                .items_center()
                .gap_1p5()
                .child(div().text_sm().font_medium().child(label.clone()))
                .when_some(tooltip_note.clone(), |this, note_text| {
                    let tip_id = format!("settings-field-note-{}", path_id(path));
                    this.child(
                        div()
                            .id(tip_id)
                            .aria_label(note_text.clone())
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .p_0p5()
                            .rounded(radius)
                            .text_color(muted.opacity(0.75))
                            .hover(move |style| style.text_color(fg))
                            .tooltip(move |window, cx| {
                                Tooltip::new(note_text.clone())
                                    .max_w(rems(22.))
                                    .build(window, cx)
                            })
                            .child(Icon::new(IconName::Info).xsmall()),
                    )
                });
            v_flex()
                .when(has_description, |this| this.gap_0p5())
                .child(label_row)
                .when(has_description, |this| {
                    this.child(div().text_xs().text_color(muted).child(description.clone()))
                })
        };

        if inline_row {
            let meta = build_label_block().flex_1().min_w_0().pr_6();
            let row = h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_4()
                .child(meta)
                .when_some(control, |this, control| {
                    this.child(div().flex_shrink_0().child(control))
                });
            let inner = v_flex()
                .w_full()
                .when(has_description, |this| this.py_3())
                .when(!has_description, |this| this.py_2p5())
                .when(in_group, |this| this.px_4())
                .when(!in_group, |this| this.pl_2().pr_2())
                .gap_1p5()
                .border_l_2()
                .border_color(if is_revealed {
                    primary
                } else {
                    gpui_kit::transparent_black()
                })
                .when(is_revealed, |this| match group_corners {
                    Some((is_first, is_last)) => this
                        .bg(reveal_bg)
                        .when(is_first, |this| {
                            this.rounded_tl(group_inner_radius)
                                .rounded_tr(group_inner_radius)
                        })
                        .when(is_last, |this| {
                            this.rounded_bl(group_inner_radius)
                                .rounded_br(group_inner_radius)
                        }),
                    None => this.bg(reveal_bg).rounded(radius),
                })
                .child(row)
                .when_some(model_status_row, |this, status| this.child(status))
                .when_some(inline_hint, |this, (text, color)| {
                    this.child(render_inline_field_hint(text, color))
                });
            return div()
                .w_full()
                .when(draw_divider && !is_revealed, |this| {
                    this.border_b_1().border_color(border)
                })
                .child(inner)
                .into_any_element();
        }

        let mut body = v_flex()
            .w_full()
            .gap_2()
            .when(show_label, |this| {
                this.py_3p5()
                    .when(in_group, |this| this.px_4())
                    .when(!in_group, |this| this.pl_2().pr_2())
            })
            .when(!show_label, |this| this.py_0p5())
            .when(scope.is_empty(), |this| {
                this.border_l_2()
                    .border_color(if is_revealed {
                        primary
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .when(is_revealed, |this| match group_corners {
                        Some((is_first, is_last)) => this
                            .bg(reveal_bg)
                            .when(is_first, |this| {
                                this.rounded_tl(group_inner_radius)
                                    .rounded_tr(group_inner_radius)
                            })
                            .when(is_last, |this| {
                                this.rounded_bl(group_inner_radius)
                                    .rounded_br(group_inner_radius)
                            }),
                        None => this.bg(reveal_bg).rounded(radius),
                    })
            });
        if show_label {
            body = body.child(build_label_block());
        }
        if array_widget && let Some(button) = action_button.take() {
            body = body.child(h_flex().child(button));
        }
        if let Some(control) = control {
            body = body.child(control);
        }
        if let Some(status) = model_status_row {
            body = body.child(status);
        }
        if let Some((text, color)) = inline_hint {
            body = body.child(render_inline_field_hint(text, color));
        }
        if let Some(button) = action_button {
            body = body.child(h_flex().child(button));
        }
        if let Some(feedback) = self.action_feedback(path) {
            body = body.child(render_action_feedback(feedback, cx));
        }
        div()
            .w_full()
            .when(
                draw_divider && (!scope.is_empty() || !is_revealed),
                |this| this.border_b_1().border_color(border),
            )
            .child(body)
            .into_any_element()
    }

    /// 渲染字段动作按钮（内容自适应宽度，使用内置加载态指示器）。
    #[allow(clippy::too_many_arguments)]
    fn render_action_button(
        &self,
        path: &[Segment],
        scope: &[Segment],
        read_only: bool,
        compact: bool,
        action: FieldAction,
        label: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let loading = self.action_loading(path);
        let path = path.to_vec();
        let scope = scope.to_vec();
        Button::new(format!("settings-action-{}", path_id(&path)))
            .label(label)
            .outline()
            .when(compact, |this| this.small())
            .loading(loading)
            .disabled(read_only)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.run_action(
                    path.clone(),
                    scope.clone(),
                    action.clone(),
                    ActionMode::Apply,
                    window,
                    cx,
                );
            }))
            .into_any_element()
    }

    /// 渲染系统字体选择器。
    #[allow(clippy::too_many_arguments)]
    fn render_font(
        &mut self,
        path: &[Segment],
        action: &str,
        component: &Option<String>,
        read_only: bool,
        inline_row: bool,
        compact: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let source = self.font_source(action, component);
        self.ensure_fonts(&source, window, cx);
        let path = path.to_vec();
        let value = self.value(&path).map(value_text).unwrap_or_default();
        let mut row = h_flex().gap_2().items_center();
        if self.fonts_loaded(&source) {
            let select = self.font_select(&path, &source, &value, read_only, window, cx);
            let placeholder = self.tr("components.appearance-config.options.theme.system");
            let select_el = Select::new(&select)
                .placeholder(placeholder)
                .when(compact, |this| this.small())
                .w_full()
                .disabled(read_only);
            let box_el = if inline_row {
                div().w_64().child(select_el)
            } else {
                div().flex_1().min_w_0().child(select_el)
            };
            row = row.child(box_el);
        } else if let Some(err_detail) = self.font_error(&source).map(str::to_string) {
            let danger = cx.theme().danger;
            row = row.child(
                h_flex()
                    .id(format!("settings-font-error-{}", path_id(&path)))
                    .gap_1()
                    .items_center()
                    .tooltip(move |window, cx| Tooltip::new(err_detail.clone()).build(window, cx))
                    .child(Icon::new(IconName::CircleAlert).xsmall().text_color(danger))
                    .child(
                        div()
                            .text_xs()
                            .text_color(danger)
                            .child(self.tr("settings.fontLoadFailed")),
                    ),
            );
            let source_for_retry = source.clone();
            row = row.child(
                Button::new(format!("settings-font-retry-{}", path_id(&path)))
                    .label(self.tr("settings.retry"))
                    .outline()
                    .when(compact, |this| this.small())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.retry_fonts(&source_for_retry, cx);
                        this.ensure_fonts(&source_for_retry, window, cx);
                    })),
            );
        } else {
            row = row.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Spinner::new().small())
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.tr("settings.loading")),
                    ),
            );
        }
        if !value.is_empty() {
            let path_for_clear = path.clone();
            row = row.child(
                Button::new(format!("settings-font-clear-{}", path_id(&path)))
                    .label(self.tr("settings.fontFollowSystem"))
                    .outline()
                    .when(compact, |this| this.small())
                    .disabled(read_only)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.clear_font(&path_for_clear, window, cx);
                    })),
            );
        }
        row.into_any_element()
    }

    /// 渲染快捷键录制控件（与同行按钮共享高度，已设快捷键以 `Kbd` 键帽展示，录制态朱砂红边框提示）。
    #[allow(clippy::too_many_arguments)]
    fn render_hotkey(
        &mut self,
        path: &[Segment],
        current: &Value,
        read_only: bool,
        require_modifier: bool,
        inline_row: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = path.to_vec();
        let value = value_text(current);
        let recording = self.hotkey_recording(&path);
        let need_modifier_hint = self.hotkey_need_modifier_hint(&path);
        let tokens = (!recording)
            .then(|| split_hotkey_tokens(&value))
            .filter(|items| !items.is_empty());
        let placeholder_text = if recording {
            self.tr("settings.hotkeyPressToRecord")
        } else {
            self.tr("settings.hotkeyPlaceholder")
        };
        let path_for_click = path.clone();
        let border = if need_modifier_hint {
            cx.theme().warning
        } else if recording {
            cx.theme().primary
        } else {
            cx.theme().input
        };
        let fg = if need_modifier_hint {
            cx.theme().warning
        } else if recording {
            cx.theme().primary
        } else if value.is_empty() {
            cx.theme().muted_foreground
        } else {
            cx.theme().foreground
        };
        let recorder_content = if let Some(tokens) = tokens {
            h_flex()
                .items_center()
                .gap_1()
                .children(
                    tokens
                        .into_iter()
                        .map(|token| Kbd::label(token.to_string())),
                )
                .into_any_element()
        } else {
            div().child(placeholder_text).into_any_element()
        };
        let recorder = h_flex()
            .id(format!("settings-hotkey-{}", path_id(&path)))
            .when(compact, |this| this.h_6().px_2().text_xs())
            .when(!compact, |this| this.h_8().px_3().text_sm())
            .when(inline_row, |this| this.min_w_40())
            .when(!inline_row, |this| this.flex_1().min_w_0())
            .items_center()
            .justify_center()
            .rounded(cx.theme().radius)
            .bg(cx.theme().popover)
            .border_1()
            .border_color(border)
            .font_family(cx.theme().mono_font_family.clone())
            .text_color(fg)
            .when(read_only, |this| this.opacity(0.5))
            .on_click(cx.listener(move |this, _, window, cx| {
                if !read_only {
                    this.start_hotkey_recording(
                        path_for_click.clone(),
                        require_modifier,
                        window,
                        cx,
                    );
                }
            }))
            .child(recorder_content);

        let mut row = h_flex().gap_2().items_center().child(recorder);
        if !value.is_empty() && !read_only {
            let path_for_clear = path.clone();
            row = row.child(
                Button::new(format!("settings-hotkey-clear-{}", path_id(&path)))
                    .label(self.tr("settings.clear"))
                    .outline()
                    .when(compact, |this| this.small())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_value(&path_for_clear, Value::String(String::new()), window, cx);
                    })),
            );
        }
        row.into_any_element()
    }

    /// 枚举选择：≤ 4 项静态水平行用 `TabBar::segmented`，动态选项或 > 4 项用 `Select` 下拉框（水平行定宽 `w_64` 对齐右轴），
    /// 其余嵌套窄场景（≤ 4 项静态）用紧凑按钮组。
    #[allow(clippy::too_many_arguments)]
    fn render_select(
        &mut self,
        field: &OwnedField,
        path: &[Segment],
        current: &Value,
        read_only: bool,
        inline_row: bool,
        compact: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let data_binding = field.ui.action.as_ref().and_then(|action| match action {
            FieldAction::Data(binding) => Some(binding.clone()),
            FieldAction::Effect(_) => None,
        });
        let options = if let Some(binding) = &data_binding {
            self.ensure_select_options(path, binding, window, cx);
            self.data_options(path)
                .map(|options| options.to_vec())
                .unwrap_or_default()
        } else {
            string_options(&field.schema)
        };
        if options.is_empty() && data_binding.is_none() {
            let path = path.to_vec();
            let value = value_text(current);
            return self
                .input(&path)
                .map(|input| {
                    Input::new(&input)
                        .when(compact, |this| this.small())
                        .w_full()
                        .disabled(read_only)
                        .into_any_element()
                })
                .unwrap_or_else(|| {
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(value.clone())
                        .into_any_element()
                });
        }

        let selected = current.as_str().unwrap_or_default().to_string();
        let path = path.to_vec();
        let muted = cx.theme().muted_foreground;

        if inline_row && data_binding.is_none() && !options.is_empty() && options.len() <= 4 {
            let values: Vec<String> = options.iter().map(|(value, _)| value.clone()).collect();
            let selected_ix = values.iter().position(|value| value == &selected);
            return TabBar::new(format!("settings-select-{}", path_id(&path)))
                .segmented()
                .when(compact, |this| this.small())
                .when_some(selected_ix, |this, ix| this.selected_index(ix))
                .children(
                    options
                        .into_iter()
                        .map(|(_, label)| Tab::new().label(self.tr(&label)).disabled(read_only)),
                )
                .on_click(cx.listener(move |this, ix: &usize, window, cx| {
                    if !read_only && let Some(value) = values.get(*ix) {
                        this.set_value(&path, Value::String(value.clone()), window, cx);
                    }
                }))
                .into_any_element();
        }

        if data_binding.is_some() || options.len() > 4 {
            let is_data_select = data_binding.is_some();
            let loading = self.action_loading(&path);
            let mut row = h_flex().gap_2().items_center();

            if is_data_select && loading && self.data_options(&path).is_none() {
                row = row.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Spinner::new().small())
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(self.tr("settings.loading")),
                        ),
                );
            } else {
                let resolved_options: Vec<(String, String)> = options
                    .into_iter()
                    .map(|(value, label)| {
                        let label = if is_data_select && !label.is_empty() {
                            label
                        } else {
                            self.tr(&label)
                        };
                        (value, label)
                    })
                    .collect();
                let empty_dynamic = is_data_select && resolved_options.is_empty();
                let select = self.select_state(
                    &path,
                    &resolved_options,
                    is_data_select,
                    read_only,
                    window,
                    cx,
                );
                let placeholder = if empty_dynamic {
                    self.tr("settings.noOptions")
                } else {
                    self.tr("settings.selectPlaceholder")
                };
                let select_el = Select::new(&select)
                    .placeholder(placeholder)
                    .accessibility_label(self.tr(&field.ui.label))
                    .cleanable(is_data_select && !read_only)
                    .when(compact, |this| this.small())
                    .w_full()
                    .disabled(read_only || (empty_dynamic && selected.is_empty()));
                let box_el = if inline_row && !is_data_select {
                    div().w_64().child(select_el)
                } else {
                    div().flex_1().min_w_0().max_w(rems(24.)).child(select_el)
                };
                row = row.child(box_el);
            }

            if let Some(binding) = data_binding {
                let label = field
                    .ui
                    .action
                    .as_ref()
                    .map(|action| self.action_label(action))
                    .unwrap_or_default();
                let path_for_reload = path.clone();
                row = row.child(
                    Button::new(format!("settings-select-refresh-{}", path_id(&path)))
                        .label(label)
                        .outline()
                        .when(compact, |this| this.small())
                        .loading(loading)
                        .disabled(read_only)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.reload_select_options(&path_for_reload, &binding, window, cx);
                        })),
                );
            }
            return row.into_any_element();
        }

        let mut row = h_flex().flex_wrap().gap_2().items_center();
        for (value, label) in options {
            let active = value == selected;
            let label = self.tr(&label);
            let path = path.clone();
            row = row.child(
                Button::new(format!("settings-select-{}-{}", value, path_id(&path)))
                    .label(label)
                    .outline()
                    .when(compact, |this| this.small())
                    .selected(active)
                    .toggled(active)
                    .when(active, |this| this.icon(IconName::Check))
                    .disabled(read_only)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_value(&path, Value::String(value.clone()), window, cx);
                    })),
            );
        }
        row.into_any_element()
    }

    /// 渲染原生模型池选择器（`WidgetHint::Model`）：
    /// - 正常态：`22rem` 宽可搜索下拉（堆叠布局最大 `28rem`），与表单右侧对齐轴线一致，超长省略时悬浮展示完整气泡；
    /// - 空池态：不渲染不可打开的禁用下拉，直接展示「前往模型管理…」按钮并在行下给出一行精炼说明；
    /// - 失效态：保留可清除/可改选的下拉回显，并在行下左右两端对齐展示警示说明与「前往模型管理…」。
    #[allow(clippy::too_many_arguments)]
    fn render_model_picker(
        &mut self,
        field: &OwnedField,
        path: &[Segment],
        filter: &ModelPickerFilter,
        read_only: bool,
        inline_row: bool,
        compact: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<AnyElement>) {
        let (select, health) = self.model_select_state(path, filter, read_only, window, cx);
        let current = self
            .value(path)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let key = path_id(path);
        let muted = cx.theme().muted_foreground;
        let warning = cx.theme().warning;

        if health == ModelSelectionHealth::EmptyPool {
            let goto_button = Button::new(format!("settings-model-goto-{key}"))
                .label(self.tr("settings.models.picker.goToModels"))
                .outline()
                .when(compact || !inline_row, |this| this.small())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.select_category(Category::Models, window, cx);
                }));
            let empty_text = self.tr("settings.models.picker.emptyPool");

            if inline_row {
                let status = h_flex()
                    .id(format!("settings-model-hint-{key}"))
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::Info)
                            .xsmall()
                            .flex_shrink_0()
                            .text_color(muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(muted)
                            .child(empty_text),
                    )
                    .test_support()
                    .into_any_element();
                return (goto_button.into_any_element(), Some(status));
            }

            let compact_row = h_flex()
                .id(format!("settings-model-hint-{key}"))
                .w_full()
                .max_w(rems(MODEL_PICKER_STACKED_MAX_WIDTH_REMS))
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_1p5()
                        .child(
                            Icon::new(IconName::Info)
                                .xsmall()
                                .flex_shrink_0()
                                .text_color(muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(muted)
                                .child(empty_text),
                        ),
                )
                .child(goto_button)
                .test_support()
                .into_any_element();
            return (compact_row, None);
        }

        let select_el = Select::new(&select)
            .id(format!("settings-model-{key}"))
            .placeholder(self.tr("settings.models.picker.placeholder"))
            .accessibility_label(self.tr(&field.ui.label))
            .cleanable(!read_only)
            .when(compact, |this| this.small())
            .w_full()
            .disabled(read_only);

        let control = if inline_row {
            div()
                .w(rems(MODEL_PICKER_INLINE_WIDTH_REMS))
                .child(select_el)
                .into_any_element()
        } else {
            div()
                .w_full()
                .max_w(rems(MODEL_PICKER_STACKED_MAX_WIDTH_REMS))
                .child(select_el)
                .into_any_element()
        };

        let status = (health == ModelSelectionHealth::Unavailable).then(|| {
            let hint_text = self.tr_args("settings.models.picker.unavailable", &[("id", &current)]);
            h_flex()
                .id(format!("settings-model-hint-{key}"))
                .w_full()
                .when(!inline_row, |this| {
                    this.max_w(rems(MODEL_PICKER_STACKED_MAX_WIDTH_REMS))
                })
                .items_center()
                .justify_between()
                .gap_3()
                .pt_0p5()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_1p5()
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .flex_shrink_0()
                                .text_color(warning),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(warning)
                                .child(hint_text),
                        ),
                )
                .child(
                    Button::new(format!("settings-model-goto-{key}"))
                        .label(self.tr("settings.models.picker.goToModels"))
                        .outline()
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.select_category(Category::Models, window, cx);
                        })),
                )
                .test_support()
                .into_any_element()
        });

        (control, status)
    }

    /// 多选字段使用标准 `Checkbox` 复选组呈现。
    fn render_multi(
        &self,
        field: &OwnedField,
        path: &[Segment],
        current: &Value,
        read_only: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let options = string_options(&field.schema);
        let selected: Vec<String> = current
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let path = path.to_vec();
        let mut row = h_flex().flex_wrap().gap_x_4().gap_y_2().items_center();
        for (value, label) in options {
            let active = selected.iter().any(|item| item == &value);
            let label = self.tr(&label);
            let path = path.clone();
            let option = value.clone();
            row = row.child(
                Checkbox::new(format!("settings-multi-{}-{}", value, path_id(&path)))
                    .label(label)
                    .checked(active)
                    .when(compact, |this| this.small())
                    .disabled(read_only)
                    .on_change(cx.listener(move |this, _, window, cx| {
                        this.toggle_multi(&path, &option, window, cx);
                    })),
            );
        }
        row.into_any_element()
    }

    /// 数组字段：对象条目卡片 + 增删。
    fn render_array(
        &mut self,
        field: &OwnedField,
        path: &[Segment],
        _scope: &[Segment],
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (items_schema, min_items, max_items) = match &field.schema.kind {
            SchemaKind::Array {
                items,
                min_items,
                max_items,
                ..
            } => (items.as_ref(), *min_items, *max_items),
            _ => return div().into_any_element(),
        };
        let widget = schema::widget_of(&field.schema, &field.ui);
        let item_object = matches!(&items_schema.kind, SchemaKind::Object { .. });
        if matches!(widget, WidgetHint::Tags) {
            return self.render_array_tags(field, path, read_only, window, cx);
        }
        if item_object && matches!(widget, WidgetHint::Table) {
            return self.render_array_table(field, path, items_schema, read_only, window, cx);
        }
        if item_object && matches!(widget, WidgetHint::MasterDetail) {
            return self.render_array_master_detail(
                field,
                path,
                items_schema,
                read_only,
                window,
                cx,
            );
        }
        if !item_object && matches!(widget, WidgetHint::List) {
            return self.render_array_primitive_rows(
                field,
                path,
                items_schema,
                read_only,
                window,
                cx,
            );
        }
        let search_table = matches!(widget, WidgetHint::SearchTable);
        let search_binding = if search_table {
            field.ui.action.as_ref().and_then(|action| match action {
                FieldAction::Data(binding) => Some(binding.clone()),
                FieldAction::Effect(_) => None,
            })
        } else {
            None
        };
        let values = self
            .value(path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let can_add = !search_table && !read_only && max_items.is_none_or(|max| values.len() < max);

        let mut section = v_flex().gap_2().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(
                            self.tr("settings.itemCount")
                                .replace("{count}", &values.len().to_string()),
                        ),
                )
                .child(div().flex_1())
                .child(
                    Button::new(format!("settings-add-{}", path_id(path)))
                        .label(self.tr("settings.add"))
                        .outline()
                        .small()
                        .disabled(!can_add)
                        .on_click(cx.listener({
                            let path = path.to_vec();
                            let item_schema = items_schema.clone();
                            move |this, _, window, cx| {
                                this.add_array_item(&path, &item_schema, max_items, window, cx);
                            }
                        })),
                ),
        );

        if let Some(binding) = &search_binding {
            section = section.child(self.render_search_action(
                path,
                binding,
                items_schema,
                max_items,
                read_only,
                cx,
            ));
        }

        let mono = cx.theme().mono_font_family.clone();
        for (index, item) in values.iter().enumerate() {
            let item_path = {
                let mut path = path.to_vec();
                path.push(Segment::Index(index));
                path
            };
            let item_fields = match &items_schema.kind {
                SchemaKind::Object { properties, ui, .. } => schema::object_fields(properties, ui)
                    .into_iter()
                    .map(|field| OwnedField {
                        key: field.key.to_string(),
                        schema: field.schema.clone(),
                        ui: field.ui.clone(),
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            let mut card = v_flex()
                .gap_2()
                .p_3()
                .rounded(cx.theme().radius_lg)
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    h_flex()
                        .items_center()
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!("#{}", index + 1)),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new(format!("settings-remove-{}-{index}", path_id(path)))
                                .label(self.tr("settings.delete"))
                                .outline()
                                .small()
                                .disabled(
                                    read_only
                                        || !self.can_remove_array_item(
                                            path,
                                            values.len(),
                                            index,
                                            min_items,
                                        ),
                                )
                                .on_click(cx.listener({
                                    let path = path.to_vec();
                                    move |this, _, window, cx| {
                                        this.remove_array_item(&path, index, min_items, window, cx);
                                    }
                                })),
                        ),
                );
            if item_fields.is_empty() {
                let current = value_text(item);
                let path = item_path.clone();
                let input = self
                    .input(&path)
                    .map(|input| {
                        Input::new(&input)
                            .w_full()
                            .disabled(read_only)
                            .into_any_element()
                    })
                    .unwrap_or_else(|| {
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(current.clone())
                            .into_any_element()
                    });
                card = card.child(input);
            } else {
                card = card.child(self.render_object_fields(item_fields, &item_path, window, cx));
            }
            section = section.child(card);
        }

        if values.is_empty() {
            section = section.child(
                div()
                    .py_2()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.tr("settings.noEntries")),
            );
        }
        section.into_any_element()
    }

    /// 标签数组：标签块 + 新增输入框。
    fn render_array_tags(
        &mut self,
        field: &OwnedField,
        path: &[Segment],
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (min_items, max_items) = match &field.schema.kind {
            SchemaKind::Array {
                min_items,
                max_items,
                ..
            } => (*min_items, *max_items),
            _ => (None, None),
        };
        let values = self
            .value(path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let key = path_id(path);
        let input = self.tag_input(&key, window, cx);
        let can_add = !read_only && max_items.is_none_or(|max| values.len() < max);
        let remove_label = self.tr("settings.delete");
        let mut chips = h_flex().flex_wrap().gap_1p5();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (index, item) in values.iter().enumerate() {
            let text = item.as_str().unwrap_or_default().to_string();
            let dup = *seen
                .entry(text.clone())
                .and_modify(|c| *c += 1)
                .or_insert(0);
            let chip_id = scoped_domain_element_id("tag", &key, &text, dup);
            let remove_id = scoped_domain_element_id("tag-remove", &key, &text, dup);
            let path_for_remove = path.to_vec();
            let key_for_remove = key.clone();
            chips = chips.child(
                h_flex()
                    .id(chip_id)
                    .gap_1()
                    .items_center()
                    .pl_2()
                    .pr_1()
                    .py_0p5()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .text_xs()
                    .child(text)
                    .child(
                        Button::new(remove_id)
                            .icon(IconName::Close)
                            .ghost()
                            .xsmall()
                            .disabled(
                                read_only
                                    || !self.can_remove_array_item(
                                        path,
                                        values.len(),
                                        index,
                                        min_items,
                                    ),
                            )
                            .accessibility_label(remove_label.clone())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_array_item(
                                    &path_for_remove,
                                    index,
                                    min_items,
                                    window,
                                    cx,
                                );
                                this.remove_tag_input(&key_for_remove);
                            })),
                    ),
            );
        }
        let add_path = path.to_vec();
        let key_for_add = key.clone();
        v_flex()
            .gap_2()
            .child(chips)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&input).w_full().disabled(read_only)),
                    )
                    .child(
                        Button::new(format!("tag-add-{key}"))
                            .label(self.tr("settings.add"))
                            .outline()
                            .disabled(!can_add)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let text = this.tag_input_value(&key_for_add, cx);
                                let text = text.trim();
                                if text.is_empty() {
                                    return;
                                }
                                let mut next = this
                                    .value(&add_path)
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();
                                next.push(Value::String(text.to_string()));
                                this.set_value(&add_path, Value::Array(next), window, cx);
                                this.clear_tag_input(&key_for_add, window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// 原语数组：逐行编辑器 + 增删。
    fn render_array_primitive_rows(
        &mut self,
        field: &OwnedField,
        path: &[Segment],
        items_schema: &SchemaNode,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path_mode = array_item_path_mode(&field.schema);
        let (min_items, max_items) = match &field.schema.kind {
            SchemaKind::Array {
                min_items,
                max_items,
                ..
            } => (*min_items, *max_items),
            _ => (None, None),
        };
        let values = self
            .value(path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let can_add = !read_only && max_items.is_none_or(|max| values.len() < max);
        let field_label = self.tr(&field.ui.label);
        let mut rows = v_flex().gap_2();
        for (index, item) in values.iter().enumerate() {
            let mut item_path = path.to_vec();
            item_path.push(Segment::Index(index));
            let is_boolean = matches!(&items_schema.kind, SchemaKind::Boolean);
            let control = if is_boolean {
                let checked = item.as_bool().unwrap_or(false);
                let path_bool = item_path.clone();
                Switch::new(format!("array-bool-{}", path_id(&item_path)))
                    .checked(checked)
                    .disabled(read_only)
                    .accessibility_label(format!("{field_label} #{}", index + 1))
                    .on_change(cx.listener(move |this, checked, window, cx| {
                        this.set_value(&path_bool, Value::Bool(*checked), window, cx);
                    }))
                    .into_any_element()
            } else {
                let text = value_text(item);
                let kind = text_kind(items_schema);
                let input = self.ensure_array_input(&item_path, &text, kind, window, cx);
                let item_error = self
                    .field_validation_error(&item_path)
                    .map(|key| self.tr(key))
                    .or_else(|| self.field_backend_error(&item_path).map(str::to_string));
                let danger = cx.theme().danger;
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        Input::new(&input)
                            .when(item_error.is_some(), |this| this.border_color(danger))
                            .w_full()
                            .disabled(read_only),
                    )
                    .when_some(item_error, |this, err_text| {
                        this.child(render_inline_field_hint(err_text, danger))
                    })
                    .into_any_element()
            };
            let path_for_remove = path.to_vec();
            let mut row = h_flex()
                .gap_2()
                .items_center()
                .child(div().flex_1().min_w_0().child(control));
            if let Some(mode) = path_mode {
                let directory = matches!(mode, PathMode::Directory);
                let item_path_for_pick = item_path.clone();
                row = row.child(
                    Button::new(format!("array-path-{}", path_id(&item_path)))
                        .label(self.tr("settings.selectPath"))
                        .outline()
                        .disabled(read_only)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pick_path(item_path_for_pick.clone(), directory, window, cx);
                        })),
                );
            }
            rows = rows.child(
                row.child(
                    Button::new(format!("array-remove-{}", path_id(&item_path)))
                        .label(self.tr("settings.delete"))
                        .outline()
                        .disabled(
                            read_only
                                || !self.can_remove_array_item(
                                    path,
                                    values.len(),
                                    index,
                                    min_items,
                                ),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.remove_array_item(&path_for_remove, index, min_items, window, cx);
                        })),
                ),
            );
        }
        let add_path = path.to_vec();
        let item_schema = items_schema.clone();
        v_flex()
            .gap_2()
            .child(rows)
            .child(
                h_flex().child(
                    Button::new(format!("array-add-{}", path_id(path)))
                        .label(self.tr("settings.add"))
                        .outline()
                        .small()
                        .disabled(!can_add)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.add_array_item(&add_path, &item_schema, max_items, window, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    /// 对象数组表格：表头 + 紧凑行内字段编辑。
    fn render_array_table(
        &mut self,
        field: &OwnedField,
        path: &[Segment],
        items_schema: &SchemaNode,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (min_items, max_items) = match &field.schema.kind {
            SchemaKind::Array {
                min_items,
                max_items,
                ..
            } => (*min_items, *max_items),
            _ => (None, None),
        };
        let values = self
            .value(path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let fields = array_object_fields(items_schema);
        let can_add = !read_only && max_items.is_none_or(|max| values.len() < max);
        let header_radius = border_inner_radius(cx.theme().radius_lg);
        let mut header = h_flex()
            .h_8()
            .items_center()
            .rounded_tl(header_radius)
            .rounded_tr(header_radius)
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary);
        for field in &fields {
            header = header.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .text_xs()
                    .font_semibold()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.tr(&field.ui.label)),
            );
        }
        header = header.child(div().w_20().flex_shrink_0());
        let mut rows = v_flex();
        for (index, _) in values.iter().enumerate() {
            let mut item_path = path.to_vec();
            item_path.push(Segment::Index(index));
            let mut row = h_flex()
                .border_b_1()
                .border_color(cx.theme().border)
                .items_center();
            for field in &fields {
                let mut field_path = item_path.clone();
                field_path.push(Segment::Key(field.key.clone()));
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px_2()
                        .py_1()
                        .child(self.render_field(
                            field,
                            &field_path,
                            &item_path,
                            false,
                            false,
                            None,
                            window,
                            cx,
                        )),
                );
            }
            let path_for_remove = path.to_vec();
            row = row.child(
                h_flex().w_20().flex_shrink_0().justify_end().px_2().child(
                    Button::new(format!("array-row-remove-{}", path_id(&item_path)))
                        .label(self.tr("settings.delete"))
                        .outline()
                        .small()
                        .disabled(
                            read_only
                                || !self.can_remove_array_item(
                                    path,
                                    values.len(),
                                    index,
                                    min_items,
                                ),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.remove_array_item(&path_for_remove, index, min_items, window, cx);
                        })),
                ),
            );
            rows = rows.child(row);
        }
        let add_path = path.to_vec();
        let item_schema = items_schema.clone();
        v_flex()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius_lg)
            .overflow_hidden()
            .child(header)
            .child(rows)
            .child(
                h_flex().p_2().child(
                    Button::new(format!("array-table-add-{}", path_id(path)))
                        .label(self.tr("settings.add"))
                        .outline()
                        .small()
                        .disabled(!can_add)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.add_array_item(&add_path, &item_schema, max_items, window, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    /// 对象数组主从：左侧条目列表，右侧选中项字段。
    fn render_array_master_detail(
        &mut self,
        field: &OwnedField,
        path: &[Segment],
        items_schema: &SchemaNode,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (min_items, max_items) = match &field.schema.kind {
            SchemaKind::Array {
                min_items,
                max_items,
                ..
            } => (*min_items, *max_items),
            _ => (None, None),
        };
        let values = self
            .value(path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let fields = array_object_fields(items_schema);
        let key = path_id(path);
        let selected = self
            .array_selected(&key)
            .min(values.len().saturating_sub(1));
        let can_add = !read_only && max_items.is_none_or(|max| values.len() < max);
        let mut list = v_flex().gap_1();
        for (index, item) in values.iter().enumerate() {
            let summary = fields
                .first()
                .and_then(|field| item.get(&field.key))
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| format!("#{}", index + 1));
            let key_for_select = key.clone();
            let path_for_remove = path.to_vec();
            list = list.child(
                h_flex()
                    .id(format!("md-item-{key}-{index}"))
                    .gap_2()
                    .items_center()
                    .px_2()
                    .py_1p5()
                    .rounded(cx.theme().radius)
                    .when(index == selected, |this| {
                        this.bg(cx.theme().sidebar_accent).font_medium()
                    })
                    .when(index != selected, |this| {
                        let hover_bg = cx.theme().list_hover;
                        this.hover(move |style| style.bg(hover_bg))
                    })
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(summary))
                    .child(
                        Button::new(format!("md-remove-{key}-{index}"))
                            .label(self.tr("settings.delete"))
                            .ghost()
                            .xsmall()
                            .disabled(
                                read_only
                                    || !self.can_remove_array_item(
                                        path,
                                        values.len(),
                                        index,
                                        min_items,
                                    ),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_array_item(
                                    &path_for_remove,
                                    index,
                                    min_items,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_array_selected(&key_for_select, index, cx);
                    })),
            );
        }
        let add_path = path.to_vec();
        let item_schema = items_schema.clone();
        let detail = if values.is_empty() {
            div()
                .p_4()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(self.tr("settings.noEntries"))
                .into_any_element()
        } else {
            let mut item_path = path.to_vec();
            item_path.push(Segment::Index(selected));
            let mut body = v_flex()
                .gap_3()
                .child(self.render_object_fields(fields, &item_path, window, cx));
            if let Some(detail_def) = field.ui.detail_action.as_ref() {
                body = body.child(self.render_master_detail_action(
                    path,
                    detail_def,
                    &values[selected],
                    read_only,
                    cx,
                ));
            }
            body.into_any_element()
        };
        h_flex()
            .items_stretch()
            .gap_0()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius_lg)
            .overflow_hidden()
            .child(
                v_flex()
                    .w_56()
                    .flex_shrink_0()
                    .border_r_1()
                    .border_color(cx.theme().border)
                    .p_2()
                    .gap_2()
                    .child(list)
                    .child(
                        Button::new(format!("md-add-{key}"))
                            .label(self.tr("settings.add"))
                            .outline()
                            .small()
                            .w_full()
                            .disabled(!can_add)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_array_item(&add_path, &item_schema, max_items, window, cx);
                            })),
                    ),
            )
            .child(v_flex().flex_1().min_w_0().p_4().child(detail))
            .into_any_element()
    }

    /// 渲染 `MasterDetail` 详情区的 `detail_action` 预览与逐条覆盖编辑区（例如读取并管理浏览器书签）。
    ///
    /// 直接借用已缓存预览切片与覆盖数组并预建标准化键哈希索引，将过滤与行渲染查表复杂度收敛为 O(1)。
    ///
    /// 参数：`path` - 数组字段路径；`def` - 详情联动动作定义；`selected_item` - 当前选中条目 JSON；
    /// `read_only` - 是否只读；`cx` - GPUI 上下文。
    /// 返回：详情动作与预览列表元素。
    fn render_master_detail_action(
        &self,
        path: &[Segment],
        def: &DetailActionDef,
        selected_item: &Value,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const DETAIL_PREVIEW_DISPLAY_LIMIT: usize = 200;

        let param_value = selected_item
            .get(&def.param_field)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let key = path_id(path);
        let action_label = self.detail_action_label(&def.action);
        let loading = self.detail_preview_loading(path, &param_value);
        let error = self
            .detail_preview_error(path, &param_value)
            .map(str::to_string);
        let preview_items = self.detail_preview_items(path, &param_value);
        let search_input = self.detail_search_input(path);
        let search_query = search_input
            .as_ref()
            .map(|input| input.read(cx).value().trim().to_lowercase())
            .unwrap_or_default();

        let path_for_run = path.to_vec();
        let def_for_run = def.clone();
        let param_for_run = param_value.clone();
        let mut header = h_flex().items_center().gap_2().child(
            Button::new(format!("md-detail-run-{key}"))
                .label(action_label)
                .outline()
                .small()
                .loading(loading)
                .disabled(read_only || param_value.trim().is_empty())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.run_detail_action(
                        path_for_run.clone(),
                        def_for_run.clone(),
                        param_for_run.clone(),
                        window,
                        cx,
                    );
                })),
        );

        let mut section = v_flex()
            .pt_3()
            .mt_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .gap_2();

        if let Some(items) = preview_items {
            let overrides = self
                .value(&[Segment::Key(def.target_field.clone())])
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let override_index = build_detail_override_index(overrides, &def.target_match_key);
            let filtered: Vec<&Value> = items
                .iter()
                .filter(|item| {
                    if search_query.is_empty() {
                        return true;
                    }
                    let raw_key = item
                        .get(&def.preview_item_key)
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let item_key_lower = raw_key.to_lowercase();
                    let item_label = item
                        .get(&def.preview_item_label)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_lowercase();
                    let custom_match = if override_index.is_empty() {
                        false
                    } else {
                        let norm_key = normalize_detail_match_key(raw_key);
                        override_index
                            .get(&norm_key)
                            .and_then(|(_, custom)| custom.as_deref())
                            .is_some_and(|custom| custom.to_lowercase().contains(&search_query))
                    };
                    item_label.contains(&search_query)
                        || item_key_lower.contains(&search_query)
                        || custom_match
                })
                .collect();

            let count_text = if filtered.len() == items.len() {
                self.tr("settings.itemCount")
                    .replace("{count}", &items.len().to_string())
            } else {
                format!("{} / {}", filtered.len(), items.len())
            };
            header = header.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(count_text),
            );
            section = section.child(header);

            if let Some(err) = error {
                section = section.child(div().text_xs().text_color(cx.theme().danger).child(err));
            }

            if !items.is_empty()
                && let Some(input) = search_input
            {
                section = section.child(Input::new(&input).w_full().small());
            }

            if items.is_empty() {
                section = section.child(
                    div()
                        .py_2()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(self.tr("settings.detailNoData")),
                );
            } else if filtered.is_empty() {
                section = section.child(
                    div()
                        .py_2()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(self.tr("settings.detailNoMatches")),
                );
            } else {
                let mono = cx.theme().mono_font_family.clone();
                let custom_badge_label = self.tr("settings.detailCustomLabel");
                let edit_label = self.tr("settings.detailEditOverride");
                let excluded_label = self.tr("settings.detailExcluded");
                let mut rows = v_flex();
                let mut seen: HashMap<String, usize> = HashMap::new();
                let total_filtered = filtered.len();
                let display_count = total_filtered.min(DETAIL_PREVIEW_DISPLAY_LIMIT);

                for (index, item) in filtered.into_iter().take(display_count).enumerate() {
                    let item_key = item
                        .get(&def.preview_item_key)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let dup = *seen
                        .entry(item_key.clone())
                        .and_modify(|c| *c += 1)
                        .or_insert(0);
                    let row_id = scoped_domain_element_id("md-detail-row", &key, &item_key, dup);
                    let exclude_id =
                        scoped_domain_element_id("md-detail-exclude", &key, &item_key, dup);
                    let edit_id = scoped_domain_element_id("md-detail-edit", &key, &item_key, dup);
                    let original_title = item
                        .get(&def.preview_item_label)
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .unwrap_or(item_key.as_str())
                        .to_string();
                    let (excluded, custom_title) = if override_index.is_empty() {
                        (false, String::new())
                    } else {
                        let norm_key = normalize_detail_match_key(&item_key);
                        override_index
                            .get(&norm_key)
                            .map(|(ex, custom)| (*ex, custom.clone().unwrap_or_default()))
                            .unwrap_or_default()
                    };
                    let has_custom = !custom_title.trim().is_empty();
                    let display_title = if has_custom {
                        custom_title.clone()
                    } else {
                        original_title.clone()
                    };

                    let override_target = DetailOverrideTarget {
                        target_field: def.target_field.clone(),
                        match_key: def.target_match_key.clone(),
                        item_key: item_key.clone(),
                    };
                    let toggle_target = override_target.clone();
                    let toggle_custom_title = custom_title.clone();

                    let dialog_input = DetailOverrideDialogInput {
                        target: override_target,
                        original_title,
                        excluded,
                        custom_title,
                    };

                    let mut title_row = h_flex().items_center().gap_1p5().min_w_0().child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .when(excluded, |this| {
                                this.text_color(cx.theme().muted_foreground).line_through()
                            })
                            .when(!excluded, |this| this.text_color(cx.theme().foreground))
                            .child(display_title),
                    );
                    if has_custom {
                        title_row = title_row
                            .child(Tag::secondary().xsmall().child(custom_badge_label.clone()));
                    }

                    rows = rows.child(
                        h_flex()
                            .id(row_id)
                            .items_center()
                            .gap_2p5()
                            .px_2p5()
                            .py_1p5()
                            .when(index > 0, |this| {
                                this.border_t_1().border_color(cx.theme().border)
                            })
                            .child(
                                Checkbox::new(exclude_id)
                                    .checked(excluded)
                                    .label(excluded_label.clone())
                                    .disabled(read_only)
                                    .on_click(cx.listener(
                                        move |this, next_checked: &bool, window, cx| {
                                            this.apply_detail_override(
                                                &toggle_target,
                                                *next_checked,
                                                &toggle_custom_title,
                                                window,
                                                cx,
                                            );
                                        },
                                    )),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(title_row)
                                    .child(
                                        div()
                                            .font_family(mono.clone())
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .truncate()
                                            .child(item_key),
                                    ),
                            )
                            .child(
                                Button::new(edit_id)
                                    .label(edit_label.clone())
                                    .ghost()
                                    .xsmall()
                                    .disabled(read_only)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_detail_override_dialog(
                                            dialog_input.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    );
                }

                section = section.child(
                    div()
                        .w_full()
                        .max_h(rems(20.0))
                        .overflow_y_scrollbar()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(rows),
                );
                if total_filtered > display_count {
                    section = section.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{display_count} / {total_filtered}")),
                    );
                }
            }
        } else {
            section = section.child(header);
            if let Some(err) = error {
                section = section.child(div().text_xs().text_color(cx.theme().danger).child(err));
            }
        }

        section.into_any_element()
    }

    /// 渲染搜索表格的查询框、结果与添加按钮。
    /// 参数：path - 数组路径；binding - data action；item_schema - 条目 schema；
    ///       max_items - 最大条目数；read_only - 是否只读；cx - GPUI 上下文。
    /// 返回：搜索表格区块。
    fn render_search_action(
        &mut self,
        path: &[Segment],
        binding: &DataActionBinding,
        item_schema: &SchemaNode,
        max_items: Option<usize>,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = path.to_vec();
        let input = self.field_search_input(&path);
        let loading = self.action_loading(&path);
        let mut search_row = h_flex().gap_2().items_center();
        search_row = match input {
            Some(input) => search_row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&input).w_full().disabled(read_only)),
            ),
            None => search_row.child(div().flex_1()),
        };
        let binding_for_search = binding.clone();
        let path_for_search = path.clone();
        search_row = search_row.child(
            Button::new(format!("settings-search-{}", path_id(&path)))
                .label(self.tr("common.search"))
                .outline()
                .loading(loading)
                .disabled(read_only)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let query = this
                        .field_search_input(&path_for_search)
                        .map(|input| input.read(cx).value().to_string())
                        .unwrap_or_default();
                    this.run_action(
                        path_for_search.clone(),
                        Vec::new(),
                        FieldAction::Data(binding_for_search.clone()),
                        ActionMode::Search(query),
                        window,
                        cx,
                    );
                })),
        );
        let mut section = v_flex().gap_1p5().child(search_row);
        let search_results = self.search_results(&path).map(|rows| rows.to_vec());
        if let Some(results) = search_results {
            if results.is_empty() {
                section = section.child(
                    div()
                        .py_1()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(self.tr("settings.detailNoMatches")),
                );
            }
            let mono = cx.theme().mono_font_family.clone();
            let scope_key = path_id(&path);
            let mut seen: HashMap<String, usize> = HashMap::new();
            for row in results.iter() {
                let label = row
                    .get(&binding.label_field)
                    .and_then(Value::as_str)
                    .filter(|label| !label.is_empty())
                    .or_else(|| row.get(&binding.value_field).and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_string();
                let value = row
                    .get(&binding.value_field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let dup = *seen
                    .entry(value.clone())
                    .and_modify(|c| *c += 1)
                    .or_insert(0);
                let add_id =
                    scoped_domain_element_id("settings-search-add", &scope_key, &value, dup);
                let exists = self
                    .value(&path)
                    .and_then(Value::as_array)
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item.get(&binding.value_field).and_then(Value::as_str)
                                == Some(value.as_str())
                        })
                    });
                let binding_for_add = binding.clone();
                let item_schema = item_schema.clone();
                let path_for_add = path.clone();
                let row = row.clone();
                let target = SearchTarget {
                    binding: binding_for_add,
                    item_schema,
                    max_items,
                };
                section = section.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .px_3()
                        .py_2()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(div().flex_1().min_w_0().truncate().text_sm().child(label))
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(value.clone()),
                        )
                        .child(
                            Button::new(add_id)
                                .label(self.tr("settings.add"))
                                .outline()
                                .small()
                                .disabled(read_only || exists || loading)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.add_search_result(
                                        &path_for_add,
                                        target.clone(),
                                        &row,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                );
            }
        }
        section.into_any_element()
    }
}

/// 为设置表单中具备领域键的动态列表控件派生稳定元素标识。
///
/// 重复域键时将出现序号附着在固定前缀（`{prefix}#{dup}:{scope}:{domain_key}`），
/// 即使其它条目的 `domain_key` 本身包含 `#1` 也不会产生冲突。
/// 参数：`prefix` - 控件语义前缀；`scope` - 所属表单字段路径键；
///       `domain_key` - 条目稳定领域键；`dup` - 本次渲染中同键前置出现次数（首次为 0）。
/// 返回：唯一稳定的 `SharedString` 元素标识。
fn scoped_domain_element_id(
    prefix: &str,
    scope: &str,
    domain_key: &str,
    dup: usize,
) -> SharedString {
    if dup == 0 {
        format!("{prefix}:{scope}:{domain_key}").into()
    } else {
        format!("{prefix}#{dup}:{scope}:{domain_key}").into()
    }
}

/// 取字符串 schema 的选项。
/// 参数：schema - 字段 schema。
/// 返回：(值, 展示文案) 列表。
fn string_options(schema: &SchemaNode) -> Vec<(String, String)> {
    match &schema.kind {
        SchemaKind::String {
            enum_values,
            enum_labels,
            ..
        } => enum_values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let label = enum_labels
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| value.clone());
                (value.clone(), label)
            })
            .collect(),
        SchemaKind::Array { items, .. } => match &items.kind {
            SchemaKind::String {
                enum_values,
                enum_labels,
                ..
            } => enum_values
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    let label = enum_labels
                        .get(index)
                        .cloned()
                        .unwrap_or_else(|| value.clone());
                    (value.clone(), label)
                })
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// 解析对象数组条目的字段副本。
/// 参数：items_schema - 数组条目 schema。
/// 返回：按 UI 顺序排列的字段。
fn array_object_fields(items_schema: &SchemaNode) -> Vec<OwnedField> {
    let SchemaKind::Object { properties, ui, .. } = &items_schema.kind else {
        return Vec::new();
    };
    schema::object_fields(properties, ui)
        .into_iter()
        .map(|field| OwnedField {
            key: field.key.to_string(),
            schema: field.schema.clone(),
            ui: field.ui.clone(),
        })
        .collect()
}

/// 渲染字段正下方的紧凑内联校验错误或录制提醒（带语义图标与自然换行）。
///
/// 参数：`text` - 本地化提示文案；`color` - 语义前景色（如 `danger` 或 `warning`）。
/// 返回：内联提示行元素。
fn render_inline_field_hint(text: String, color: Hsla) -> AnyElement {
    h_flex()
        .w_full()
        .min_w_0()
        .gap_1p5()
        .items_start()
        .child(
            div()
                .pt_0p5()
                .flex_shrink_0()
                .child(Icon::new(IconName::CircleAlert).xsmall().text_color(color)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(color)
                .child(text),
        )
        .into_any_element()
}

/// 渲染字段动作执行后的内联诊断反馈盒（纯墨中性信息框与朱砂红错误框）。
/// 参数：feedback - 结构化诊断结果；cx - GPUI 上下文。
/// 返回：位于动作按钮下方的紧凑反馈区域。
fn render_action_feedback(feedback: &ActionFeedback, cx: &Context<SettingsShell>) -> AnyElement {
    let border = if feedback.success {
        cx.theme().border
    } else {
        cx.theme().danger
    };
    let icon = if feedback.success {
        IconName::Info
    } else {
        IconName::Close
    };
    let header_color = if feedback.success {
        cx.theme().foreground
    } else {
        cx.theme().danger
    };
    let icon_color = if feedback.success {
        cx.theme().muted_foreground
    } else {
        cx.theme().danger
    };
    let muted = cx.theme().muted_foreground;
    let mono = cx.theme().mono_font_family.clone();

    let render_details = || {
        let mut lines = v_flex().gap_0p5();
        for line in &feedback.details {
            lines = lines.child(
                div()
                    .font_family(mono.clone())
                    .text_xs()
                    .text_color(muted)
                    .child(line.clone()),
            );
        }
        lines
    };

    let mut box_el = v_flex()
        .w_full()
        .gap_1p5()
        .px_3()
        .py_2p5()
        .rounded(cx.theme().radius)
        .bg(cx.theme().secondary)
        .border_1()
        .border_color(border);

    if !feedback.message.trim().is_empty() {
        box_el = box_el.child(
            h_flex()
                .gap_1p5()
                .items_center()
                .child(Icon::new(icon).small().text_color(icon_color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_medium()
                        .text_color(header_color)
                        .child(feedback.message.clone()),
                ),
        );
        if !feedback.details.is_empty() {
            box_el = box_el.child(render_details());
        }
    } else if !feedback.details.is_empty() {
        box_el = box_el.child(
            h_flex()
                .gap_1p5()
                .items_start()
                .child(Icon::new(icon).small().text_color(icon_color))
                .child(div().flex_1().min_w_0().child(render_details())),
        );
    }

    box_el.into_any_element()
}

/// Hare「纯墨灰阶 × 朱砂红」调色盘精选预设色列表，方便用户一键选回默认主题色。
fn hare_featured_colors() -> Vec<Hsla> {
    [
        0xd94826, // 浅色主色（朱砂红）
        0xe55934, // 深色主色（朱砂红）
        0xc0392b, // 深朱砂红
        0xffffff, // 纯白背景
        0xf4f4f4, // 浅灰次级背景
        0xebebed, // 浅灰悬停
        0xdfdfdf, // 浅灰边框
        0x8a8a8e, // 深色次要文本
        0x6e6e73, // 浅色次要文本
        0x2b2b2b, // 深灰边框
        0x181818, // 深墨主背景
        0x121212, // 深墨次级背景
    ]
    .into_iter()
    .map(|hex| rgb(hex).into())
    .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use gpui_kit::SharedString;

    use super::scoped_domain_element_id;

    #[test]
    fn scoped_domain_element_id_stays_stable_and_disambiguates_duplicates_and_empty_keys() {
        // 首次出现使用基础前缀，重复项在固定前缀附带 `#dup`，与字面量含 `#1` 的键严格不碰撞。
        let first = scoped_domain_element_id("tag", "dirs", "foo", 0);
        let second = scoped_domain_element_id("tag", "dirs", "foo", 1);
        let literal_hash = scoped_domain_element_id("tag", "dirs", "foo#1", 0);
        assert_eq!(first, SharedString::from("tag:dirs:foo"));
        assert_eq!(second, SharedString::from("tag#1:dirs:foo"));
        assert_eq!(literal_hash, SharedString::from("tag:dirs:foo#1"));
        assert_eq!(HashSet::from([first, second, literal_hash]).len(), 3);

        // 空域键重复时仍产出互异标识且不 panic。
        let empty_0 = scoped_domain_element_id("md-detail-row", "apps", "", 0);
        let empty_1 = scoped_domain_element_id("md-detail-row", "apps", "", 1);
        assert_eq!(empty_0, SharedString::from("md-detail-row:apps:"));
        assert_eq!(empty_1, SharedString::from("md-detail-row#1:apps:"));
        assert_ne!(empty_0, empty_1);

        // 模拟单次渲染按出现计数映射分配 ID：筛选删除前置项后，存活行的 ID 保持不变。
        let assign_ids = |keys: &[&str]| -> Vec<SharedString> {
            let mut seen: HashMap<&str, usize> = HashMap::new();
            keys.iter()
                .map(|&k| {
                    let dup = *seen.entry(k).and_modify(|c| *c += 1).or_insert(0);
                    scoped_domain_element_id("md-detail-row", "apps", k, dup)
                })
                .collect()
        };
        let full = assign_ids(&["alpha", "beta", "gamma"]);
        let filtered = assign_ids(&["gamma", "beta"]);
        assert_eq!(filtered[0], full[2]);
        assert_eq!(filtered[1], full[1]);
    }
}
