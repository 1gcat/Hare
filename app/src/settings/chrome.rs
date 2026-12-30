//! 设置窗口共享页面 Chrome 组件：统一顶栏脊柱、浅底细线分组容器、即时保存指示器等跨子域通用展示单元。

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, InteractiveElement as _, IntoElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div,
};
use hare_plugin_api::config::WidgetHint;

use crate::corner::border_inner_radius;

/// 保存成功状态轻提示自动消隐延迟（毫秒）。
pub(super) const SAVED_INDICATOR_TTL_MS: u64 = 1600;

/// 即时保存页面顶部的静默保存状态指示器（仅限 `settings` 内部跨子域共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum SaveIndicator {
    /// 空闲态：无在途保存且无需展示刚保存提示。
    #[default]
    Idle,
    /// 保存中：正在将修改写入 `ConfigManager`。
    Saving,
    /// 已保存：最近一次即时保存已成功落盘。
    Saved,
}

/// 渲染设置页顶栏右侧的静默即时保存状态指示器；空闲态返回 `None` 以避免占位抖动。
///
/// 参数：`state` - 当前保存指示器状态；`saving_label` - 保存中文案；
/// `saved_label` - 已保存文案；`cx` - GPUI 应用上下文。
/// 返回：处于 `Saving` 或 `Saved` 时返回对应状态元素；`Idle` 返回 `None`。
pub(super) fn render_save_indicator(
    state: SaveIndicator,
    saving_label: SharedString,
    saved_label: SharedString,
    cx: &App,
) -> Option<AnyElement> {
    let muted = cx.theme().muted_foreground;
    match state {
        SaveIndicator::Idle => None,
        SaveIndicator::Saving => Some(
            h_flex()
                .id("settings-save-indicator")
                .aria_label(saving_label.clone())
                .flex_shrink_0()
                .items_center()
                .gap_1p5()
                .child(Spinner::new().xsmall())
                .child(div().text_xs().text_color(muted).child(saving_label))
                .into_any_element(),
        ),
        SaveIndicator::Saved => Some(
            h_flex()
                .id("settings-save-indicator")
                .aria_label(saved_label.clone())
                .flex_shrink_0()
                .items_center()
                .gap_1p5()
                .child(
                    Icon::new(IconName::Check)
                        .xsmall()
                        .text_color(cx.theme().success),
                )
                .child(div().text_xs().text_color(muted).child(saved_label))
                .into_any_element(),
        ),
    }
}

/// 渲染设置页统一顶栏脊柱（固定字阶、垂直留白、底部分隔线与右侧状态/操作槽）。
///
/// 参数：`title` - 页面主标题；`save_indicator` - 可选即时保存状态指示器；
/// `trailing` - 可选右侧操作按钮组；`cx` - GPUI 应用上下文。
/// 返回：跨子域对齐的顶栏元素。
pub(super) fn render_page_header(
    title: SharedString,
    save_indicator: Option<AnyElement>,
    trailing: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    render_page_header_with(
        None,
        div()
            .min_w_0()
            .truncate()
            .text_lg()
            .font_semibold()
            .text_color(cx.theme().foreground)
            .child(title)
            .into_any_element(),
        None,
        save_indicator,
        trailing,
        true,
        cx,
    )
}

/// 渲染带可选前置控件、自定义标题区或副标题的统一顶栏脊柱，复用同一套留白与对齐规范。
///
/// 参数：`leading` - 标题前控件（如返回或侧栏折叠按钮）；`title_content` - 标题区域元素；
/// `subtitle` - 标题行下方副标题；`save_indicator` - 保存状态指示器；
/// `trailing` - 右侧操作区；`bordered` - 是否绘制底部 1px 分隔线（紧接底线 `TabBar` 时传 `false`）；
/// `cx` - GPUI 应用上下文。
/// 返回：跨子域对齐的顶栏元素。
pub(super) fn render_page_header_with(
    leading: Option<AnyElement>,
    title_content: AnyElement,
    subtitle: Option<AnyElement>,
    save_indicator: Option<AnyElement>,
    trailing: Option<AnyElement>,
    bordered: bool,
    cx: &App,
) -> AnyElement {
    let has_right = save_indicator.is_some() || trailing.is_some();
    let top_row = h_flex()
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
                .gap_2p5()
                .when_some(leading, |this, el| this.child(el))
                .child(title_content),
        )
        .when(has_right, |this| {
            this.child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_2()
                    .when_some(save_indicator, |this, el| this.child(el))
                    .when_some(trailing, |this, el| this.child(el)),
            )
        });

    let has_subtitle = subtitle.is_some();
    v_flex()
        .flex_shrink_0()
        .w_full()
        .px_6()
        .pt_5()
        .when(bordered, |this| {
            this.pb_3p5().border_b_1().border_color(cx.theme().border)
        })
        .when(!bordered, |this| this.pb_2())
        .when(has_subtitle, |this| this.gap_1p5())
        .child(top_row)
        .when_some(subtitle, |this, sub| this.child(sub))
        .into_any_element()
}

/// 渲染浅底细线设置分组容器，内部行以弱化 1px 细线分隔，并在首尾行施加同心内壁圆角。
///
/// 参数：`title` - 可选分组小标题；`trailing` - 可选标题行右侧附属控件（如浅/深配色切换）；
/// `rows` - 分组内的子行元素列表；`cx` - GPUI 应用上下文。
/// 返回：分组容器元素；`rows` 为空时返回空占位元素。
pub(super) fn render_setting_group(
    title: Option<SharedString>,
    trailing: Option<AnyElement>,
    rows: Vec<AnyElement>,
    cx: &App,
) -> AnyElement {
    if rows.is_empty() {
        return div().into_any_element();
    }
    let radius_lg = cx.theme().radius_lg;
    let inner_r = border_inner_radius(radius_lg);
    let divider_color = cx.theme().border.opacity(0.65);
    let total = rows.len();

    let mut container = v_flex()
        .w_full()
        .rounded(radius_lg)
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().group_box);
    for (ix, row) in rows.into_iter().enumerate() {
        let is_first = ix == 0;
        let is_last = ix + 1 == total;
        container = container.child(
            div()
                .w_full()
                .when(is_first, |this| {
                    this.rounded_tl(inner_r).rounded_tr(inner_r)
                })
                .when(is_last, |this| this.rounded_bl(inner_r).rounded_br(inner_r))
                .when(!is_last, |this| {
                    this.border_b_1().border_color(divider_color)
                })
                .child(row),
        );
    }

    let has_header = title.is_some() || trailing.is_some();
    v_flex()
        .w_full()
        .when(has_header, |this| {
            this.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .px_1()
                    .pb_1p5()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().min_w_0().when_some(title, |this, label| {
                        this.text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(label)
                    }))
                    .when_some(trailing, |this, el| {
                        this.child(div().flex_shrink_0().child(el))
                    }),
            )
        })
        .child(container)
        .into_any_element()
}

/// 判断控件是否自带外框（表格、主从详情、卡片列表、搜索表格），
/// 为 `true` 时应置于 `render_setting_group` 外侧，避免出现双层边框嵌套。
///
/// 参数：`widget` - 字段对应的控件提示枚举。
/// 返回：自带外框的复合控件返回 `true`，其余标量或轻量行控件返回 `false`。
pub(super) fn is_composite_self_framed_widget(widget: &WidgetHint) -> bool {
    matches!(
        widget,
        WidgetHint::Table | WidgetHint::MasterDetail | WidgetHint::Cards | WidgetHint::SearchTable
    )
}

#[cfg(test)]
mod tests {
    use hare_plugin_api::config::{ModelPickerFilter, PathMode, WidgetHint};

    use super::is_composite_self_framed_widget;

    #[test]
    fn composite_widgets_skip_outer_setting_group_frame() {
        for widget in [
            WidgetHint::Table,
            WidgetHint::MasterDetail,
            WidgetHint::Cards,
            WidgetHint::SearchTable,
        ] {
            assert!(
                is_composite_self_framed_widget(&widget),
                "composite widget {widget:?} should skip outer setting group frame"
            );
        }

        for widget in [
            WidgetHint::Toggle,
            WidgetHint::Select,
            WidgetHint::Number,
            WidgetHint::Text,
            WidgetHint::Color,
            WidgetHint::Hotkey {
                require_modifier: true,
            },
            WidgetHint::MultiSelect,
            WidgetHint::Path {
                mode: PathMode::File,
            },
            WidgetHint::Image {
                accept: vec!["png".to_string()],
                max_size: None,
            },
            WidgetHint::Tags,
            WidgetHint::List,
            WidgetHint::Model {
                filter: ModelPickerFilter::chat(),
            },
            WidgetHint::Font {
                action: "list_fonts".to_string(),
                component: None,
            },
            WidgetHint::Textarea,
        ] {
            assert!(
                !is_composite_self_framed_widget(&widget),
                "non-composite widget {widget:?} should sit inside setting group frame"
            );
        }
    }
}
