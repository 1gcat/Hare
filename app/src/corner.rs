//! Hare 全局圆角几何与窗口外廓能力派生模块（单一权威纯函数层）。
//!
//! 承载：
//! 1. 同心圆角与 1px 边框内壁圆角计算；
//! 2. 搜索窗（`SearchWindow`）跨平台外廓圆角与单框裁决（Windows / Linux Wayland CSD / Linux X11 有无合成器）；
//! 3. 搜索窗内部列表行与窗口外廓的同心联动派生。
//!
//! 视图层不得再裸写 `px(...)` / `rems(...)` 圆角；所有嵌套贴边与同心计算均应经由本模块导出函数完成。

use gpui_kit::component::window_corner_radii;
use gpui_kit::{App, Corners, Decorations, Pixels, Window, px};

/// 搜索窗在当前帧的权威外廓与内壁圆角几何快照。
///
/// 仅在 `app/src/search/` 渲染链路中使用，由 `resolve_launcher_frame` 按平台装饰模式、
/// Alpha 透明合成能力与外观配置唯一派生，避免在多处重复裁决双边框或降级逻辑。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LauncherFrameGeometry {
    /// 是否由 `SearchView` 自行绘制外层 1px 边框。
    ///
    /// - `true`：`Decorations::Server`（Windows、Linux X11 override-redirect、未来 macOS）下由搜索窗自绘单层边框；
    /// - `false`：`Decorations::Client`（Linux Wayland CSD）下外框已由 `gpui-component` 的 `WindowBorder` 托管，禁止重复画第二层边框。
    pub draws_own_border: bool,
    /// 搜索窗根容器四角半径（px，非负）。
    pub outer_radii: Corners<Pixels>,
    /// 搜索窗内部紧贴边界子表面（背景图、底栏、沉浸顶栏、插件操作栏）的四角半径（px，非负）。
    pub inner_radii: Corners<Pixels>,
    /// 供内部列表行同心派生消费的代表性窗口外圆角半径（px，非负；无透明合成或贴边全直角时为 `0px`）。
    pub effective_radius: Pixels,
}

/// 按同心几何公式计算内嵌表面圆角半径：`max(0, outer - inset)`。
///
/// 参数：`outer` - 外层容器圆角半径；`inset` - 外层边界到内层边界的物理间距（含边框厚度与内边距）。
/// 返回：非负内层圆角半径（px）。
#[inline]
pub fn concentric_radius(outer: Pixels, inset: Pixels) -> Pixels {
    (outer - inset).max(px(0.0))
}

/// 计算 1px 边框容器内部紧贴边缘子表面（表头、底栏、折叠头、背景图）的内壁圆角半径。
///
/// 参数：`outer` - 外层带 1px 边框容器的圆角半径。
/// 返回：内缩 1px 后的非负圆角半径（px）。
#[inline]
pub fn border_inner_radius(outer: Pixels) -> Pixels {
    concentric_radius(outer, px(1.0))
}

/// 对四角半径整体内缩指定间距，用于嵌套贴边容器或边框内壁的四角同步闭合。
///
/// 参数：`radii` - 外层四角半径；`inset` - 各边统一内缩间距。
/// 返回：四角均已按 `max(0, r - inset)` 钳位后的内层四角半径。
#[inline]
pub fn corners_inner(radii: Corners<Pixels>, inset: Pixels) -> Corners<Pixels> {
    Corners {
        top_left: concentric_radius(radii.top_left, inset),
        top_right: concentric_radius(radii.top_right, inset),
        bottom_left: concentric_radius(radii.bottom_left, inset),
        bottom_right: concentric_radius(radii.bottom_right, inset),
    }
}

/// 计算搜索窗内部列表行（候选结果行 / 排除选项行）的同心圆角半径。
///
/// 遵循 `min(max_radius, max(0, effective_outer - inset))`：
/// - 外窗调大时封顶在主题控件圆角 `max_radius`（默认 `theme.radius = 6px`），避免列表行过度胶囊化；
/// - 外窗调小或归零（含无合成器降级为 `0px`）时平滑收敛并同步方化。
///
/// 参数：`effective_outer` - 当前生效的搜索窗外圆角半径；`inset` - 窗口外沿到行边界间距；`max_radius` - 主题控件圆角上限。
/// 返回：列表行应使用的非负圆角半径（px）。
#[inline]
pub fn launcher_row_radius(effective_outer: Pixels, inset: Pixels, max_radius: Pixels) -> Pixels {
    concentric_radius(effective_outer, inset).min(max_radius.max(px(0.0)))
}

/// 按窗口装饰模式、平台 Alpha 合成能力与配置圆角，唯一裁决搜索窗外廓与内壁几何。
///
/// 参数：
/// - `decorations` - 当前窗口装饰模式（来自 `window.window_decorations()`）；
/// - `supports_alpha_compositing` - 当前后端是否具备逐像素透明合成能力；
/// - `configured_radius` - 用户配置的 `window_corner_radius`（逻辑像素）；
/// - `csd_radii` - `gpui_kit::component::window_corner_radii(window, cx)` 计算的 CSD 四角半径。
///
/// 返回：搜索窗渲染链路直接消费的 `LauncherFrameGeometry`。
pub fn resolve_launcher_frame(
    decorations: Decorations,
    supports_alpha_compositing: bool,
    configured_radius: f32,
    csd_radii: Corners<Pixels>,
) -> LauncherFrameGeometry {
    match decorations {
        Decorations::Client { .. } => {
            // Linux Wayland CSD：外框、1px 边框、阴影与平铺归零由 WindowBorder 唯一托管；
            // SearchView 贴合 WindowBorder 1px 边框内壁绘制，杜绝双层边框与黑角。
            let inner = corners_inner(csd_radii, px(1.0));
            let effective = csd_radii
                .top_left
                .max(csd_radii.top_right)
                .max(csd_radii.bottom_left)
                .max(csd_radii.bottom_right)
                .max(px(0.0));
            LauncherFrameGeometry {
                draws_own_border: false,
                outer_radii: inner,
                inner_radii: inner,
                effective_radius: effective,
            }
        }
        Decorations::Server => {
            let effective = if supports_alpha_compositing && configured_radius.is_finite() {
                px(configured_radius.max(0.0))
            } else {
                px(0.0)
            };
            let outer = Corners::all(effective);
            LauncherFrameGeometry {
                draws_own_border: true,
                outer_radii: outer,
                inner_radii: corners_inner(outer, px(1.0)),
                effective_radius: effective,
            }
        }
    }
}

/// 读取当前窗口状态并解析搜索窗外廓几何。
///
/// 参数：`window` - 当前 GPUI 窗口；`cx` - GPUI 应用上下文；`supports_alpha_compositing` - 缓存的平台透明合成能力；
///       `configured_radius` - 当前外观配置的搜索窗外圆角（px）。
/// 返回：当前帧应使用的 `LauncherFrameGeometry`。
pub fn launcher_frame_for_window(
    window: &Window,
    cx: &App,
    supports_alpha_compositing: bool,
    configured_radius: f32,
) -> LauncherFrameGeometry {
    resolve_launcher_frame(
        window.window_decorations(),
        supports_alpha_compositing,
        configured_radius,
        window_corner_radii(window, cx),
    )
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Corners, Decorations, Tiling, px};

    use super::{
        border_inner_radius, concentric_radius, corners_inner, launcher_row_radius,
        resolve_launcher_frame,
    };

    #[test]
    fn concentric_and_border_inner_radii_clamp_at_zero() {
        assert_eq!(concentric_radius(px(12.0), px(7.0)), px(5.0));
        assert_eq!(concentric_radius(px(6.0), px(7.0)), px(0.0));
        assert_eq!(border_inner_radius(px(8.0)), px(7.0));
        assert_eq!(border_inner_radius(px(0.0)), px(0.0));

        let corners = Corners {
            top_left: px(8.0),
            top_right: px(0.0),
            bottom_left: px(8.0),
            bottom_right: px(1.0),
        };
        assert_eq!(
            corners_inner(corners, px(1.0)),
            Corners {
                top_left: px(7.0),
                top_right: px(0.0),
                bottom_left: px(7.0),
                bottom_right: px(0.0),
            }
        );
    }

    #[test]
    fn launcher_row_radius_is_monotonic_and_bounded_by_theme_radius() {
        let inset = px(7.0);
        let theme_md = px(6.0);
        assert_eq!(launcher_row_radius(px(0.0), inset, theme_md), px(0.0));
        assert_eq!(launcher_row_radius(px(7.0), inset, theme_md), px(0.0));
        assert_eq!(launcher_row_radius(px(8.0), inset, theme_md), px(1.0));
        assert_eq!(launcher_row_radius(px(12.0), inset, theme_md), px(5.0));
        assert_eq!(launcher_row_radius(px(13.0), inset, theme_md), px(6.0));
        assert_eq!(launcher_row_radius(px(24.0), inset, theme_md), px(6.0));
        // 主题方化（radius == 0）时即使外窗为圆角，列表行上限也归零。
        assert_eq!(launcher_row_radius(px(12.0), inset, px(0.0)), px(0.0));
    }

    #[test]
    fn server_decorations_respect_alpha_compositing_and_degrade_to_square() {
        let composited =
            resolve_launcher_frame(Decorations::Server, true, 12.0, Corners::all(px(8.0)));
        assert!(composited.draws_own_border);
        assert_eq!(composited.outer_radii, Corners::all(px(12.0)));
        assert_eq!(composited.inner_radii, Corners::all(px(11.0)));
        assert_eq!(composited.effective_radius, px(12.0));

        // 无合成器环境（如无合成 X11）强制降级 0px 避免黑角。
        let no_compositor =
            resolve_launcher_frame(Decorations::Server, false, 12.0, Corners::all(px(8.0)));
        assert!(no_compositor.draws_own_border);
        assert_eq!(no_compositor.outer_radii, Corners::all(px(0.0)));
        assert_eq!(no_compositor.inner_radii, Corners::all(px(0.0)));
        assert_eq!(no_compositor.effective_radius, px(0.0));

        // 非有限配置值安全兜底为 0px。
        let nan_radius =
            resolve_launcher_frame(Decorations::Server, true, f32::NAN, Corners::all(px(0.0)));
        assert_eq!(nan_radius.effective_radius, px(0.0));
    }

    #[test]
    fn client_csd_delegates_outer_border_and_follows_tiling_corners() {
        let untiled = resolve_launcher_frame(
            Decorations::Client {
                tiling: Tiling::default(),
            },
            true,
            12.0,
            Corners::all(px(8.0)),
        );
        assert!(!untiled.draws_own_border);
        assert_eq!(untiled.outer_radii, Corners::all(px(7.0)));
        assert_eq!(untiled.inner_radii, Corners::all(px(7.0)));
        assert_eq!(untiled.effective_radius, px(8.0));

        // 顶部贴边平铺时顶两角归零，底两角保留内缩后圆角。
        let top_tiled_csd = Corners {
            top_left: px(0.0),
            top_right: px(0.0),
            bottom_left: px(8.0),
            bottom_right: px(8.0),
        };
        let top_tiled = resolve_launcher_frame(
            Decorations::Client {
                tiling: Tiling {
                    top: true,
                    ..Tiling::default()
                },
            },
            true,
            12.0,
            top_tiled_csd,
        );
        assert!(!top_tiled.draws_own_border);
        assert_eq!(top_tiled.outer_radii.top_left, px(0.0));
        assert_eq!(top_tiled.outer_radii.top_right, px(0.0));
        assert_eq!(top_tiled.outer_radii.bottom_left, px(7.0));
        assert_eq!(top_tiled.outer_radii.bottom_right, px(7.0));
        assert_eq!(top_tiled.effective_radius, px(8.0));
    }
}
