//! 设置窗口共享页面 Chrome 组件：顶栏即时保存状态指示器等跨子域通用展示单元。

use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex};
use gpui_kit::{
    AnyElement, App, InteractiveElement as _, IntoElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div,
};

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
