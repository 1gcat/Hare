//! 外观设置页「主题」卡片内嵌实时搜索窗预览、浅/深色配色联动与高级尺寸字体折叠辅助。

use std::sync::Arc;

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, FontWeight, Image, ImageSource, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Pixels, SharedString, Styled as _, StyledImage as _, Window, div, img, px,
};
use hare_core::core::config::appearance_settings::DEFAULT_SEARCH_BAR_PLACEHOLDER;
use serde_json::Value;

use crate::corner::{border_inner_radius, concentric_radius, launcher_row_radius};
use crate::search::Metrics;
use crate::theme::{self, SearchPalette};

/// 主题分组在 Schema 与 i18n 中的唯一键名。
pub(super) const THEME_GROUP_KEY: &str = "components.appearance-config.groups.theme";
/// 浅色配色分组在 Schema 与 i18n 中的唯一键名。
pub(super) const LIGHT_COLORS_GROUP_KEY: &str = "components.appearance-config.groups.colorsLight";
/// 深色配色分组在 Schema 与 i18n 中的唯一键名。
pub(super) const DARK_COLORS_GROUP_KEY: &str = "components.appearance-config.groups.colorsDark";
/// 配色分组统一展示标题键名（右侧通过浅/深切换控件区分当前编辑的色板）。
pub(super) const COLORS_GROUP_TITLE_KEY: &str = "components.appearance-config.groups.colors";

/// 归入底部可折叠「尺寸与字体」区域的三组高级外观分组键。
const ADVANCED_TYPOGRAPHY_GROUP_KEYS: [&str; 3] = [
    "components.appearance-config.groups.searchBar",
    "components.appearance-config.groups.resultList",
    "components.appearance-config.groups.footer",
];

/// 归入「尺寸与字体」折叠区域的字段键集合（供全局搜索/AI 跳转自动展开）。
const ADVANCED_TYPOGRAPHY_FIELD_KEYS: [&str; 12] = [
    "search_bar_height",
    "search_bar_font_ratio",
    "search_bar_font_family",
    "search_bar_placeholder",
    "result_item_height",
    "result_item_font_ratio",
    "result_item_subtitle_font_ratio",
    "result_item_icon_ratio",
    "result_item_font_family",
    "footer_height",
    "footer_font_ratio",
    "footer_font_family",
];

/// 浅色配色字段键集合（与 `appearance_config.rs` 中 `groups.colorsLight` 一一对应）。
const LIGHT_COLOR_KEYS: [&str; 7] = [
    "bg_primary",
    "bg_secondary",
    "text_primary",
    "text_secondary",
    "border_color",
    "accent_color",
    "hover_color",
];

/// 深色配色字段键集合（与 `appearance_config.rs` 中 `groups.colorsDark` 一一对应）。
const DARK_COLOR_KEYS: [&str; 7] = [
    "dark_bg_primary",
    "dark_bg_secondary",
    "dark_text_primary",
    "dark_text_secondary",
    "dark_border_color",
    "dark_accent_color",
    "dark_hover_color",
];

/// 实时预览相对于真实搜索窗的等比缩放系数。
const PREVIEW_SCALE: f32 = 0.62;
/// 切换为紧凑预览（单条候选且隐藏底栏）的视口高度阈值（单位：`rem`）。
const COMPACT_VIEWPORT_HEIGHT_REMS: f32 = 38.0;
/// 预览候选列表行相对卡片外沿的内缩间距，用于同心派生行圆角。
const PREVIEW_ROW_INSET: Pixels = px(6.0);

/// 预览区域所需的本地化文案集合（由调用方从 i18n 统一读取传入）。
pub(super) struct AppearancePreviewLabels {
    /// 预览区标题。
    pub(super) title: SharedString,
    /// 浅色页签文案。
    pub(super) light: SharedString,
    /// 深色页签文案。
    pub(super) dark: SharedString,
    /// 示例主候选标题。
    pub(super) sample_title_primary: SharedString,
    /// 示例主候选副标题。
    pub(super) sample_subtitle_primary: SharedString,
    /// 示例次候选标题。
    pub(super) sample_title_secondary: SharedString,
    /// 示例次候选副标题。
    pub(super) sample_subtitle_secondary: SharedString,
    /// 底栏示例动作：打开。
    pub(super) sample_footer_open: SharedString,
    /// 底栏示例动作：更多操作。
    pub(super) sample_footer_actions: SharedString,
    /// 底栏示例入口：设置。
    pub(super) sample_footer_settings: SharedString,
}

/// 实时预览渲染输入快照（集中封装数据参数，避免超长参数列表）。
pub(super) struct AppearancePreviewProps<'a> {
    /// 当前 `appearance-config` 内存草稿（随滑块拖拽实时更新）。
    pub(super) draft: &'a Value,
    /// 当前是否预览深色配色。
    pub(super) preview_dark: bool,
    /// 是否使用紧凑高度（单行示例且隐藏底栏）。
    pub(super) compact: bool,
    /// 已加载的背景图片缓存（复用 `ComponentForm::images`，不重复发起文件 I/O）。
    pub(super) bg_image: Option<Arc<Image>>,
    /// 本地化文案集合。
    pub(super) labels: AppearancePreviewLabels,
}

/// 判断分组键是否归属外观页底部默认折叠的「尺寸与字体」细粒度分组。
///
/// 参数：`group_key` - `appearance-config` 字段的分组键名。
/// 返回：属于搜索栏、结果列表或底栏细粒度分组时返回 `true`。
pub(super) fn is_advanced_typography_group(group_key: &str) -> bool {
    ADVANCED_TYPOGRAPHY_GROUP_KEYS.contains(&group_key)
}

/// 判断字段键是否归属外观页底部默认折叠的「尺寸与字体」区域，供跨页搜索跳转自动展开。
///
/// 参数：`field_key` - `appearance-config` 中的字段键名。
/// 返回：字段位于高级尺寸与字体折叠区时返回 `true`。
pub(super) fn is_advanced_typography_field(field_key: &str) -> bool {
    ADVANCED_TYPOGRAPHY_FIELD_KEYS.contains(&field_key)
}

/// 判断外观配色字段属于深色还是浅色预览模式。
///
/// 参数：`field_key` - `appearance-config` 中的字段键名。
/// 返回：7 项深色配色键返回 `Some(true)`，7 项浅色配色键返回 `Some(false)`，其余字段返回 `None`。
pub(super) fn color_field_preview_mode(field_key: &str) -> Option<bool> {
    if DARK_COLOR_KEYS.contains(&field_key) {
        Some(true)
    } else if LIGHT_COLOR_KEYS.contains(&field_key) {
        Some(false)
    } else {
        None
    }
}

/// 按跳转目标字段切换外观预览的浅/深模式，非配色字段保持原状态不变。
///
/// 参数：`preview_dark` - 当前外观预览是否处于深色模式的可变引用；`field_key` - 目标字段键名。
/// 返回：模式实际发生变更时返回 `true`，否则返回 `false`。
pub(super) fn sync_appearance_preview_mode_for_field(
    preview_dark: &mut bool,
    field_key: &str,
) -> bool {
    let Some(target_dark) = color_field_preview_mode(field_key) else {
        return false;
    };
    let changed = *preview_dark != target_dark;
    *preview_dark = target_dark;
    changed
}

/// 判断当前视口高度是否应使用紧凑型预览高度（视口高度低于 `38rem`）。
///
/// 参数：`viewport_height` - 当前窗口视口高度；`rem_size` - 当前根字号基准 `rem` 尺寸。
/// 返回：紧凑模式下返回 `true`，常规模式下返回 `false`。
pub(super) fn should_use_compact_preview(viewport_height: Pixels, rem_size: Pixels) -> bool {
    viewport_height < rem_size * COMPACT_VIEWPORT_HEIGHT_REMS
}

/// 渲染共享的浅/深预览模式分段切换条（供「主题」预览区与「配色」分组抬头复用）。
///
/// 参数：
/// - `id` - 稳定的 `TabBar` 元素 ID；
/// - `preview_dark` - 当前是否为深色模式；
/// - `light_label`/`dark_label` - 浅/深色选项本地化短文案；
/// - `on_mode_change` - 切换回调（传入目标 `is_dark`）。
///
/// 返回：紧凑分段 `TabBar` 元素。
pub(super) fn render_palette_mode_tabs(
    id: &'static str,
    preview_dark: bool,
    light_label: SharedString,
    dark_label: SharedString,
    on_mode_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    TabBar::new(id)
        .segmented()
        .xsmall()
        .selected_index(usize::from(preview_dark))
        .child(Tab::new().label(light_label))
        .child(Tab::new().label(dark_label))
        .on_click(move |ix: &usize, window, cx| {
            let is_dark = *ix == 1;
            on_mode_change(&is_dark, window, cx);
        })
        .into_any_element()
}

/// 示例候选行的共享几何与色板快照，避免 `render_sample_row` 参数过长。
struct SampleRowStyle<'a> {
    /// 是否展示副标题（跟随 `settings.show_subtitle`）。
    show_subtitle: bool,
    /// 缩放后的单行高度。
    row_h: f32,
    /// 缩放后的图标边长。
    icon_size: f32,
    /// 缩放后的标题字号。
    title_size: f32,
    /// 缩放后的副标题字号。
    subtitle_size: f32,
    /// 同心派生后的行圆角。
    row_radius: Pixels,
    /// 实时预览色板。
    palette: SearchPalette,
    /// 可选结果栏字体。
    item_font: &'a str,
    /// 等宽字体（用于右侧 `Enter` 键提示）。
    mono_font: &'a SharedString,
    /// 左侧选中指示条语义圆角。
    accent_bar_radius: Pixels,
}

/// 渲染预览区内的单条示例候选行，严格消费 `SearchPalette` 与等比缩放后的 `Metrics`。
///
/// 参数：
/// - `letter` - 图标占位首字母；
/// - `title`/`subtitle` - 候选标题与副标题；
/// - `highlighted` - 是否为当前选中行；
/// - `style` - 缩放后的行几何尺寸、字体与预览色板。
///
/// 返回：单条示例候选行元素。
fn render_sample_row(
    letter: &'static str,
    title: SharedString,
    subtitle: SharedString,
    highlighted: bool,
    style: &SampleRowStyle<'_>,
) -> AnyElement {
    let icon_radius = concentric_radius(style.row_radius, px(2.0));
    let bar_h = (style.row_h * 0.5).clamp(10.0, 22.0);
    let palette = style.palette;
    let icon_bg = if highlighted {
        palette.bg_primary
    } else {
        palette.bg_secondary
    };

    h_flex()
        .w_full()
        .h(px(style.row_h))
        .px_2()
        .gap_2()
        .items_center()
        .rounded(style.row_radius)
        .when(highlighted, |this| this.bg(palette.hover_bg))
        .when(!style.item_font.is_empty(), |this| {
            this.font_family(style.item_font.to_string())
        })
        .child(
            div()
                .w(px(2.5))
                .h(px(bar_h))
                .flex_shrink_0()
                .rounded(style.accent_bar_radius)
                .when(highlighted, |this| this.bg(palette.accent)),
        )
        .child(
            div()
                .size(px(style.icon_size))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(icon_radius)
                .bg(icon_bg)
                .border_1()
                .border_color(palette.border)
                .text_size(px((style.icon_size * 0.46).clamp(8.5, 13.0)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if highlighted {
                    palette.accent
                } else {
                    palette.text_secondary
                })
                .child(letter),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .justify_center()
                .child(
                    div()
                        .truncate()
                        .text_size(px(style.title_size))
                        .line_height(px((style.title_size * 1.25).round()))
                        .font_weight(if highlighted {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(palette.text_primary)
                        .child(title),
                )
                .when(style.show_subtitle, |this| {
                    this.child(
                        div()
                            .truncate()
                            .text_size(px(style.subtitle_size))
                            .line_height(px((style.subtitle_size * 1.25).round()))
                            .text_color(palette.text_secondary)
                            .child(subtitle),
                    )
                }),
        )
        .when(highlighted, |this| {
            this.child(
                div()
                    .flex_shrink_0()
                    .font_family(style.mono_font.clone())
                    .text_size(px(style.subtitle_size.max(8.5)))
                    .text_color(palette.text_secondary)
                    .child("Enter"),
            )
        })
        .into_any_element()
}

/// 渲染嵌于外观页「主题」卡片底部的实时搜索窗预览舞台（随页面自然滚动，不吸顶）。
///
/// 参数：
/// - `props` - 预览数据、显示标志、背景图缓存与本地化文案；
/// - `on_mode_change` - 浅/深预览模式切换回调（传入目标 `is_dark`）；
/// - `cx` - GPUI 应用上下文。
///
/// 返回：与分组容器底部同心贴合的实时预览舞台元素。
pub(super) fn render_appearance_preview_stage(
    props: AppearancePreviewProps<'_>,
    on_mode_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let settings = theme::try_parse_appearance_settings(props.draft.clone()).unwrap_or_default();
    let palette = SearchPalette::from_settings(&settings, props.preview_dark);
    let metrics = Metrics::from_settings(&settings);

    let muted = cx.theme().muted_foreground;
    let stage_bg = cx.theme().secondary.opacity(0.45);
    let stage_bottom_r = border_inner_radius(cx.theme().radius_lg);
    let mono_font = cx.theme().mono_font_family.clone();
    let theme_radius = cx.theme().radius;
    let accent_bar_radius = cx.theme().radius_tokens().sm;

    let card_width = (metrics.width * PREVIEW_SCALE).round();
    // 预览卡片本体如实映射用户配置的搜索窗外圆角（经缩放系数等比映射）。
    let card_radius = px((metrics.corner_radius * PREVIEW_SCALE).max(0.0));
    let inner_radius = border_inner_radius(card_radius);
    let row_radius = launcher_row_radius(card_radius, PREVIEW_ROW_INSET, theme_radius);

    let search_h = (metrics.search_bar_height * PREVIEW_SCALE).max(26.0);
    let search_font = (metrics.search_bar_font_size * PREVIEW_SCALE).max(11.0);
    let row_min_h = if metrics.show_subtitle { 30.0 } else { 24.0 };
    let row_h = (metrics.item_height * PREVIEW_SCALE).max(row_min_h);
    let title_size = (metrics.title_size * PREVIEW_SCALE).max(10.0);
    let subtitle_size = (metrics.subtitle_size * PREVIEW_SCALE).max(8.5);
    let icon_max = (row_h - 8.0).max(12.0);
    let icon_size = (metrics.icon_size * PREVIEW_SCALE).clamp(12.0, icon_max);
    let footer_h = (metrics.footer_height * PREVIEW_SCALE).max(18.0);
    let footer_font = (metrics.footer_font_size * PREVIEW_SCALE).max(8.5);
    let show_footer = !props.compact && metrics.footer_height > 0.0;
    let placeholder = if settings.search_bar_placeholder.trim().is_empty() {
        DEFAULT_SEARCH_BAR_PLACEHOLDER
    } else {
        settings.search_bar_placeholder.as_str()
    };

    let labels = props.labels;
    let mode_tabs = render_palette_mode_tabs(
        "appearance-preview-mode",
        props.preview_dark,
        labels.light,
        labels.dark,
        on_mode_change,
    );

    let controls_row = h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            h_flex()
                .min_w_0()
                .items_baseline()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(muted)
                        .child(labels.title),
                )
                .child(
                    div()
                        .font_family(mono_font.clone())
                        .text_xs()
                        .text_color(muted)
                        .child(format!(
                            "{:.0}px · {:.0}px",
                            metrics.width, metrics.corner_radius
                        )),
                ),
        )
        .child(div().flex_shrink_0().child(mode_tabs));

    let search_row = h_flex()
        .w_full()
        .h(px(search_h))
        .px_3()
        .gap_2()
        .items_center()
        .rounded_tl(inner_radius)
        .rounded_tr(inner_radius)
        .border_b_1()
        .border_color(palette.border)
        .when(!metrics.search_bar_font_family.is_empty(), |this| {
            this.font_family(metrics.search_bar_font_family.clone())
        })
        .child(
            Icon::new(IconName::Search)
                .size(px((search_h * 0.38).clamp(11.0, 15.0)))
                .text_color(palette.accent),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(search_font))
                .text_color(palette.text_secondary)
                .child(placeholder.to_string()),
        );

    let row_style = SampleRowStyle {
        show_subtitle: metrics.show_subtitle,
        row_h,
        icon_size,
        title_size,
        subtitle_size,
        row_radius,
        palette,
        item_font: &metrics.result_item_font_family,
        mono_font: &mono_font,
        accent_bar_radius,
    };
    let rows_container = v_flex()
        .w_full()
        .p_1p5()
        .gap_0p5()
        .when(!show_footer, |this| {
            this.rounded_bl(inner_radius).rounded_br(inner_radius)
        })
        .child(render_sample_row(
            "H",
            labels.sample_title_primary,
            labels.sample_subtitle_primary,
            true,
            &row_style,
        ))
        .when(!props.compact, |this| {
            this.child(render_sample_row(
                "D",
                labels.sample_title_secondary,
                labels.sample_subtitle_secondary,
                false,
                &row_style,
            ))
        });

    let footer_row = show_footer.then(|| {
        h_flex()
            .w_full()
            .h(px(footer_h))
            .px_3()
            .items_center()
            .justify_between()
            .gap_3()
            .bg(palette.bg_secondary)
            .border_t_1()
            .border_color(palette.border)
            .rounded_bl(inner_radius)
            .rounded_br(inner_radius)
            .text_size(px(footer_font))
            .text_color(palette.text_secondary)
            .when(!metrics.footer_font_family.is_empty(), |this| {
                this.font_family(metrics.footer_font_family.clone())
            })
            .child(
                h_flex()
                    .items_center()
                    .gap_3()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(labels.sample_footer_open)
                            .child(
                                div()
                                    .font_family(mono_font.clone())
                                    .text_size(px((footer_font - 0.5).max(8.0)))
                                    .child("Enter"),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(labels.sample_footer_actions)
                            .child(
                                div()
                                    .font_family(mono_font.clone())
                                    .text_size(px((footer_font - 0.5).max(8.0)))
                                    .child("Tab"),
                            ),
                    ),
            )
            .child(labels.sample_footer_settings)
    });

    let card = v_flex()
        .id("appearance-preview-card")
        .relative()
        .w(px(card_width))
        .max_w_full()
        .overflow_hidden()
        .bg(palette.bg_primary)
        .border_1()
        .border_color(palette.border)
        .rounded(card_radius)
        .when_some(props.bg_image, |this, image| {
            this.child(
                img(ImageSource::Image(image))
                    .absolute()
                    .inset_0()
                    .rounded_tl(inner_radius)
                    .rounded_tr(inner_radius)
                    .rounded_bl(inner_radius)
                    .rounded_br(inner_radius)
                    .object_fit(metrics.bg_object_fit())
                    .opacity(metrics.bg_opacity),
            )
        })
        .child(
            v_flex()
                .relative()
                .w_full()
                .child(search_row)
                .child(rows_container)
                .when_some(footer_row, |this, footer| this.child(footer)),
        );

    v_flex()
        .id("appearance-preview-stage")
        .w_full()
        .px_4()
        .py_3p5()
        .gap_3()
        .bg(stage_bg)
        .rounded_bl(stage_bottom_r)
        .rounded_br(stage_bottom_r)
        .child(controls_row)
        .child(h_flex().w_full().justify_center().child(card))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::px;

    use super::{
        color_field_preview_mode, is_advanced_typography_field, is_advanced_typography_group,
        should_use_compact_preview, sync_appearance_preview_mode_for_field,
    };

    #[test]
    fn color_field_preview_mode_identifies_light_and_dark_palette_keys() {
        for dark_key in [
            "dark_bg_primary",
            "dark_bg_secondary",
            "dark_text_primary",
            "dark_text_secondary",
            "dark_border_color",
            "dark_accent_color",
            "dark_hover_color",
        ] {
            assert_eq!(
                color_field_preview_mode(dark_key),
                Some(true),
                "{dark_key} 应映射为深色预览"
            );
        }
        for light_key in [
            "bg_primary",
            "bg_secondary",
            "text_primary",
            "text_secondary",
            "border_color",
            "accent_color",
            "hover_color",
        ] {
            assert_eq!(
                color_field_preview_mode(light_key),
                Some(false),
                "{light_key} 应映射为浅色预览"
            );
        }
        for non_color_key in ["window_width", "theme", "bg_opacity", "bg_image"] {
            assert_eq!(
                color_field_preview_mode(non_color_key),
                None,
                "{non_color_key} 不应改变浅/深预览模式"
            );
        }
    }

    #[test]
    fn appearance_preview_uses_compact_height_under_tight_viewport() {
        assert!(should_use_compact_preview(px(560.0), px(16.0)));
        assert!(!should_use_compact_preview(px(680.0), px(16.0)));
    }

    #[test]
    fn global_search_jump_switches_appearance_preview_mode_for_dark_color() {
        let mut preview_dark = false;
        assert!(sync_appearance_preview_mode_for_field(
            &mut preview_dark,
            "dark_bg_primary"
        ));
        assert!(preview_dark);

        assert!(sync_appearance_preview_mode_for_field(
            &mut preview_dark,
            "bg_primary"
        ));
        assert!(!preview_dark);

        assert!(!sync_appearance_preview_mode_for_field(
            &mut preview_dark,
            "window_width"
        ));
        assert!(!preview_dark);
    }

    #[test]
    fn advanced_typography_predicates_cover_search_result_and_footer_fields() {
        for group in [
            "components.appearance-config.groups.searchBar",
            "components.appearance-config.groups.resultList",
            "components.appearance-config.groups.footer",
        ] {
            assert!(is_advanced_typography_group(group));
        }
        assert!(!is_advanced_typography_group(
            "components.appearance-config.groups.theme"
        ));
        assert!(!is_advanced_typography_group(
            "components.appearance-config.groups.window"
        ));

        for key in [
            "search_bar_height",
            "search_bar_font_ratio",
            "search_bar_font_family",
            "search_bar_placeholder",
            "result_item_height",
            "result_item_font_ratio",
            "result_item_subtitle_font_ratio",
            "result_item_icon_ratio",
            "result_item_font_family",
            "footer_height",
            "footer_font_ratio",
            "footer_font_family",
        ] {
            assert!(
                is_advanced_typography_field(key),
                "{key} 应归属折叠区以便搜索跳转自动展开"
            );
        }
        for top_key in [
            "theme",
            "window_width",
            "window_corner_radius",
            "vertical_position_ratio",
            "max_visible_results",
            "show_subtitle",
            "bg_primary",
            "bg_image",
        ] {
            assert!(
                !is_advanced_typography_field(top_key),
                "{top_key} 应默认直接展示在主视图中"
            );
        }
    }
}
