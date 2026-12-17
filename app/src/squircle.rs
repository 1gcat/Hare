//! G2 曲率连续圆角矩形（Squircle）矢量路径生成。
//!
//! 标准圆角矩形在直线边与四分之一圆弧衔接处存在曲率阶跃（`0 -> 1/r`，仅 G1 切线连续）；
//! 本模块采用「直线 → G2 过渡三次贝塞尔 → 中央圆弧 → 镜像 G2 过渡三次贝塞尔 → 直线」构造：
//! - 直线衔接点处前三个控制点严格共线，曲率恒为 `0`（与直线 G2 连续）；
//! - 圆弧衔接点处按精确闭式解 `d0 = 1.5 * d1^2 / (r * sin θ)` 设定曲率恒为 `1/r`（与圆弧 G2 连续）；
//! - 半径为 0 或接近短边一半时自动平滑退化，永不自交。

use gpui_kit::{point, px, Bounds, Path, PathBuilder, Pixels, Point};

/// 默认圆角平滑系数（Apple / Figma 连续圆角标准值 `0.6`）。
pub const DEFAULT_SMOOTHING: f32 = 0.6;

/// 单角局部坐标下的 G2 连续贝塞尔段参数（顶点位于 `(0, 0)`，沿 `(0, p) -> (p, 0)` 顺时针过渡）。
#[derive(Debug, Clone, Copy)]
struct G2Corner {
    /// 圆角在直边上的延伸长度。
    p: f32,
    /// 实际生效的圆角半径（已按矩形短边一半钳位，供测试校验）。
    #[cfg(test)]
    radius: f32,
    /// 入段三次贝塞尔：`p0 -> p1 -> p2 -> p3`。
    in_ctrl1: (f32, f32),
    in_ctrl2: (f32, f32),
    arc_start: (f32, f32),
    /// 中央圆弧三次贝塞尔：`arc_start -> arc_ctrl1 -> arc_ctrl2 -> arc_end`。
    arc_ctrl1: (f32, f32),
    arc_ctrl2: (f32, f32),
    arc_end: (f32, f32),
    /// 出段三次贝塞尔：`arc_end -> out_ctrl1 -> out_ctrl2 -> (p, 0)`。
    out_ctrl1: (f32, f32),
    out_ctrl2: (f32, f32),
}

/// 计算单角的 G2 连续过渡参数。
/// 参数：width/height - 矩形宽高；radius - 期望圆角半径；smoothing - 平滑系数 `[0, 1]`。
/// 返回：半径过小时返回 `None`（按直角绘制）。
#[cfg(test)]
fn compute_g2_corner(width: f32, height: f32, radius: f32, smoothing: f32) -> Option<G2Corner> {
    compute_g2_corner_with_budget(width * 0.5, height * 0.5, radius, smoothing)
}

fn compute_g2_corner_with_budget(
    max_x: f32,
    max_y: f32,
    radius: f32,
    smoothing: f32,
) -> Option<G2Corner> {
    if !max_x.is_finite() || !max_y.is_finite() || !radius.is_finite() {
        return None;
    }
    let max_half = max_x.min(max_y).max(0.0);
    let r = radius.clamp(0.0, max_half);
    if r <= 0.01 {
        return None;
    }

    let s = smoothing.clamp(0.0, 1.0);
    let p_target = r * (1.0 + s);
    let p = p_target.min(max_half);

    // 有效平滑度：当矩形过扁导致无法容纳延伸段时平滑退化到标准圆弧
    let s_eff = if p <= r * 1.001 || s <= 1e-4 {
        0.0
    } else {
        (((p / r) - 1.0) / s).clamp(0.0, 1.0) * s
    };

    if s_eff <= 1e-4 {
        // 纯四分之一圆弧（短边不足以延伸时安全退化）
        let k = (4.0 / 3.0) * (std::f32::consts::FRAC_PI_8).tan() * r;
        return Some(G2Corner {
            p: r,
            #[cfg(test)]
            radius: r,
            in_ctrl1: (0.0, r),
            in_ctrl2: (0.0, r),
            arc_start: (0.0, r),
            arc_ctrl1: (0.0, r - k),
            arc_ctrl2: (r - k, 0.0),
            arc_end: (r, 0.0),
            out_ctrl1: (r, 0.0),
            out_ctrl2: (r, 0.0),
        });
    }

    // 过渡段占用角 θ ∈ (0, 33.75°]，保证中央圆弧与两端 G2 过渡段严格单调不自交
    let theta = std::f32::consts::FRAC_PI_4 * (0.75 * (s_eff / 0.6).min(1.0));
    let sin_t = theta.sin();
    let cos_t = theta.cos();
    let d1 = r * (theta * 0.5).tan();
    let p3_x = r * (1.0 - cos_t);
    let p3_y = r * (1.0 - sin_t);
    let y2 = p3_y + d1 * cos_t;
    // 精确 G2 曲率连续解：κ(1) = (2/3) * (d0 * sin θ) / d1^2 = 1/r
    let d0 = 1.5 * (d1 * d1) / (r * sin_t);
    let y1 = (y2 + d0).min(p);

    // 中央圆弧从 arc_start 顺时针扫过 φ = π/2 - 2θ 到镜像点 arc_end
    let phi = std::f32::consts::FRAC_PI_2 - 2.0 * theta;
    let k = (4.0 / 3.0) * (phi * 0.25).tan() * r;
    let arc_start = (p3_x, p3_y);
    let arc_end = (p3_y, p3_x);
    let arc_ctrl1 = (arc_start.0 + k * sin_t, arc_start.1 - k * cos_t);
    let arc_ctrl2 = (arc_end.0 - k * cos_t, arc_end.1 + k * sin_t);

    Some(G2Corner {
        p,
        #[cfg(test)]
        radius: r,
        in_ctrl1: (0.0, y1),
        in_ctrl2: (0.0, y2),
        arc_start,
        arc_ctrl1,
        arc_ctrl2,
        arc_end,
        out_ctrl1: (y2, 0.0),
        out_ctrl2: (y1, 0.0),
    })
}

/// 按给定矩形边界构建 G2 连续圆角填充路径。
/// 参数：bounds - 矩形区域；radius - 圆角半径；smoothing - 平滑度；round_top/round_bottom - 上下角是否圆角。
/// 返回：GPUI 填充 `Path`。
pub fn build_g2_fill_path(
    bounds: Bounds<Pixels>,
    radius: f32,
    smoothing: f32,
    round_top: bool,
    round_bottom: bool,
) -> Option<Path> {
    let builder = PathBuilder::fill();
    build_g2_rect_path(builder, bounds, radius, smoothing, round_top, round_bottom)
}

/// 按给定矩形边界构建 G2 连续圆角描边路径（向内缩进半线宽，避免 1px 描边被窗口边缘半像素裁切）。
/// 参数：bounds - 矩形区域；radius - 外轮廓圆角半径；smoothing - 平滑度；stroke_width - 线宽。
/// 返回：GPUI 描边 `Path`。
pub fn build_g2_stroke_path(
    bounds: Bounds<Pixels>,
    radius: f32,
    smoothing: f32,
    stroke_width: f32,
) -> Option<Path> {
    let inset = stroke_width * 0.5;
    let w = f32::from(bounds.size.width) - stroke_width;
    let h = f32::from(bounds.size.height) - stroke_width;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let inset_bounds = Bounds::new(
        point(
            px(f32::from(bounds.origin.x) + inset),
            px(f32::from(bounds.origin.y) + inset),
        ),
        gpui_kit::size(px(w), px(h)),
    );
    let inner_radius = (radius - inset).max(0.0);
    let builder = PathBuilder::stroke(px(stroke_width));
    build_g2_rect_path(builder, inset_bounds, inner_radius, smoothing, true, true)
}

fn build_g2_rect_path(
    mut builder: PathBuilder,
    bounds: Bounds<Pixels>,
    radius: f32,
    smoothing: f32,
    round_top: bool,
    round_bottom: bool,
) -> Option<Path> {
    let x0 = f32::from(bounds.origin.x);
    let y0 = f32::from(bounds.origin.y);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let x1 = x0 + w;
    let y1 = y0 + h;

    let corner = if round_top || round_bottom {
        let max_y = if round_top && round_bottom {
            h * 0.5
        } else {
            h
        };
        compute_g2_corner_with_budget(w * 0.5, max_y, radius, smoothing)
    } else {
        None
    };

    let Some(c) = corner else {
        builder.move_to(point(px(x0), px(y0)));
        builder.line_to(point(px(x1), px(y0)));
        builder.line_to(point(px(x1), px(y1)));
        builder.line_to(point(px(x0), px(y1)));
        builder.close();
        return builder.build().ok();
    };

    let tl = |u: f32, v: f32| -> Point<Pixels> { point(px(x0 + u), px(y0 + v)) };
    let tr = |u: f32, v: f32| -> Point<Pixels> { point(px(x1 - v), px(y0 + u)) };
    let br = |u: f32, v: f32| -> Point<Pixels> { point(px(x1 - u), px(y1 - v)) };
    let bl = |u: f32, v: f32| -> Point<Pixels> { point(px(x0 + v), px(y1 - u)) };

    // 起点：左上角入边端
    if round_top {
        builder.move_to(tl(0.0, c.p));
        emit_corner(&mut builder, &c, tl);
        builder.line_to(tr(0.0, c.p));
        emit_corner(&mut builder, &c, tr);
    } else {
        builder.move_to(point(px(x0), px(y0)));
        builder.line_to(point(px(x1), px(y0)));
    }

    if round_bottom {
        builder.line_to(br(0.0, c.p));
        emit_corner(&mut builder, &c, br);
        builder.line_to(bl(0.0, c.p));
        emit_corner(&mut builder, &c, bl);
    } else {
        builder.line_to(point(px(x1), px(y1)));
        builder.line_to(point(px(x0), px(y1)));
    }

    builder.close();
    builder.build().ok()
}

fn emit_corner(builder: &mut PathBuilder, c: &G2Corner, map: impl Fn(f32, f32) -> Point<Pixels>) {
    // 1. 入段 G2 过渡（仅当存在延伸段时绘制）
    if (c.arc_start.0).abs() > 1e-4 || (c.arc_start.1 - c.p).abs() > 1e-4 {
        builder.cubic_bezier_to(
            map(c.arc_start.0, c.arc_start.1),
            map(c.in_ctrl1.0, c.in_ctrl1.1),
            map(c.in_ctrl2.0, c.in_ctrl2.1),
        );
    }
    // 2. 中央圆弧段
    builder.cubic_bezier_to(
        map(c.arc_end.0, c.arc_end.1),
        map(c.arc_ctrl1.0, c.arc_ctrl1.1),
        map(c.arc_ctrl2.0, c.arc_ctrl2.1),
    );
    // 3. 出段镜像 G2 过渡
    if (c.arc_end.0 - c.p).abs() > 1e-4 || (c.arc_end.1).abs() > 1e-4 {
        builder.cubic_bezier_to(
            map(c.p, 0.0),
            map(c.out_ctrl1.0, c.out_ctrl1.1),
            map(c.out_ctrl2.0, c.out_ctrl2.1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{build_g2_fill_path, build_g2_stroke_path, compute_g2_corner, DEFAULT_SMOOTHING};
    use gpui_kit::{point, px, size, Bounds};

    fn cubic_curvature_at_0(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32)) -> f32 {
        let v1 = (p1.0 - p0.0, p1.1 - p0.1);
        let v2 = (p2.0 - p1.0, p2.1 - p1.1);
        let cross = (v1.0 * v2.1 - v1.1 * v2.0).abs();
        let len = (v1.0 * v1.0 + v1.1 * v1.1).sqrt();
        (2.0 / 3.0) * cross / (len * len * len)
    }

    fn cubic_curvature_at_1(p1: (f32, f32), p2: (f32, f32), p3: (f32, f32)) -> f32 {
        cubic_curvature_at_0(p3, p2, p1)
    }

    #[test]
    fn g2_corner_matches_zero_curvature_on_edge_and_arc_curvature_at_join() {
        let r = 12.0;
        let corner = compute_g2_corner(680.0, 58.0, r, DEFAULT_SMOOTHING).expect("g2 corner");
        let p0 = (0.0, corner.p);
        let k0 = cubic_curvature_at_0(p0, corner.in_ctrl1, corner.in_ctrl2);
        let k1 = cubic_curvature_at_1(corner.in_ctrl1, corner.in_ctrl2, corner.arc_start);
        assert!(
            k0.abs() < 1e-5,
            "straight-edge join must be G2 (k=0), got {k0}"
        );
        assert!(
            (k1 - 1.0 / r).abs() < 1e-4,
            "arc join must be G2 (k=1/r={}), got {k1}",
            1.0 / r
        );
        // 严格对称与非自交单调性
        assert!(corner.p > corner.in_ctrl1.1);
        assert!(corner.in_ctrl1.1 > corner.in_ctrl2.1);
        assert!(corner.in_ctrl2.1 > corner.arc_start.1);
        assert!((corner.arc_start.0 - corner.arc_end.1).abs() < 1e-5);
        assert!((corner.arc_start.1 - corner.arc_end.0).abs() < 1e-5);
    }

    #[test]
    fn g2_corner_handles_zero_and_oversized_radii_without_panicking() {
        assert!(compute_g2_corner(680.0, 58.0, 0.0, DEFAULT_SMOOTHING).is_none());
        assert!(compute_g2_corner(0.0, 58.0, 12.0, DEFAULT_SMOOTHING).is_none());

        let tight = compute_g2_corner(680.0, 40.0, 32.0, DEFAULT_SMOOTHING).expect("clamped");
        assert!((tight.radius - 20.0).abs() < 1e-4);
        assert!(tight.p <= 20.0 + 1e-4);

        let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(680.0), px(60.0)));
        assert!(build_g2_fill_path(bounds, 12.0, DEFAULT_SMOOTHING, true, true).is_some());
        assert!(build_g2_fill_path(bounds, 12.0, DEFAULT_SMOOTHING, false, true).is_some());
        assert!(build_g2_stroke_path(bounds, 12.0, DEFAULT_SMOOTHING, 1.0).is_some());
    }
}
