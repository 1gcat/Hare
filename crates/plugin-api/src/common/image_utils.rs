use image::DynamicImage;
use image::GenericImageView;
use image::ImageBuffer;
use image::ImageEncoder;
use image::ImageFormat;
use image::Limits;
use image::Rgba;
use image::RgbaImage;
use kmeans_colors::get_kmeans;
use palette::{IntoColor, Lab, Srgb};
use rand::RngExt;
use rayon::prelude::*;
use std::io::Cursor;
use std::sync::Arc;
use tracing::info;

/// SVG 光栅化单边最大像素上限，防止恶意小体积 SVG 声明超大宽高触发 OOM。
const MAX_SVG_DIM: u32 = 512;
/// 光栅图像解码最大宽度/高度上限（像素）。
const MAX_RASTER_DIM: u32 = 4096;
/// 光栅图像解码最大内存分配上限（64 MiB）。
const MAX_RASTER_ALLOC: u64 = 64 * 1024 * 1024;

/// 跨平台图片处理工具的错误类型。
/// 不依赖 crate::error，SDK 内部自足。
#[derive(Debug, thiserror::Error)]
pub enum ImageUtilsError {
    #[error("图片处理错误: {0}")]
    ProcessingError(String),

    #[error("任务执行错误: {0}")]
    TaskJoinError(String),
}

/// 跨平台图片处理工具函数集合。
/// 从 core::image_processor 中提取的平台无关逻辑，不依赖任何 Windows API。
pub struct ImageUtils;

impl ImageUtils {
    /// 构造带尺寸与内存分配上限的 `image::Limits`，防范解压炸弹与超大光栅图触发 OOM。
    ///
    /// 返回：配置好宽高（4096×4096）与内存分配上限（64 MiB）的解码限制。
    fn decode_limits() -> Limits {
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_RASTER_DIM);
        limits.max_image_height = Some(MAX_RASTER_DIM);
        limits.max_alloc = Some(MAX_RASTER_ALLOC);
        limits
    }

    /// 使用安全尺寸与内存上限从字节切片解码光栅图像。
    ///
    /// 参数：`data` - 原始光栅图片字节。
    /// 返回：解码后的 `(DynamicImage, ImageFormat)`；格式无法识别或超限时返回 `ImageUtilsError`。
    fn decode_raster_image(data: &[u8]) -> Result<(DynamicImage, ImageFormat), ImageUtilsError> {
        let mut img_reader = image::ImageReader::new(Cursor::new(data))
            .with_guessed_format()
            .map_err(|e| {
                ImageUtilsError::ProcessingError(format!("Failed to create image reader: {}", e))
            })?;

        let format = img_reader.format().ok_or_else(|| {
            ImageUtilsError::ProcessingError("Unable to detect image format".to_string())
        })?;

        img_reader.limits(Self::decode_limits());
        let img = img_reader.decode().map_err(|e| {
            ImageUtilsError::ProcessingError(format!("Failed to decode image: {}", e))
        })?;
        Ok((img, format))
    }

    /// 将已解析的 SVG 树安全光栅化为 `tiny_skia::Pixmap`，单边超过 `MAX_SVG_DIM` 时等比缩放。
    ///
    /// 参数：`tree` - 已解析的 `usvg::Tree`。
    /// 返回：光栅化后的 `Pixmap`；宽高非法或分配失败返回 `ImageUtilsError`。
    fn render_svg_to_pixmap(tree: &usvg::Tree) -> Result<tiny_skia::Pixmap, ImageUtilsError> {
        let size = tree.size();
        let raw_w = size.width();
        let raw_h = size.height();
        if !raw_w.is_finite() || !raw_h.is_finite() || raw_w <= 0.0 || raw_h <= 0.0 {
            return Err(ImageUtilsError::ProcessingError(format!(
                "Invalid SVG dimensions (width: {}px, height: {}px)",
                raw_w, raw_h
            )));
        }

        let max_dim = MAX_SVG_DIM as f32;
        let (scaled_w, scaled_h, transform) = if raw_w > max_dim || raw_h > max_dim {
            let scale = (max_dim / raw_w).min(max_dim / raw_h);
            let w = ((raw_w * scale).round() as u32).clamp(1, MAX_SVG_DIM);
            let h = ((raw_h * scale).round() as u32).clamp(1, MAX_SVG_DIM);
            (w, h, tiny_skia::Transform::from_scale(scale, scale))
        } else {
            let pixmap_size = size.to_int_size();
            if pixmap_size.width() == 0 || pixmap_size.height() == 0 {
                return Err(ImageUtilsError::ProcessingError(format!(
                    "Invalid SVG dimensions (width: {}px, height: {}px)",
                    pixmap_size.width(),
                    pixmap_size.height()
                )));
            }
            (
                pixmap_size.width(),
                pixmap_size.height(),
                tiny_skia::Transform::default(),
            )
        };

        let mut pixmap = tiny_skia::Pixmap::new(scaled_w, scaled_h).ok_or_else(|| {
            ImageUtilsError::ProcessingError(
                "Failed to create Pixmap for SVG rendering".to_string(),
            )
        })?;

        resvg::render(tree, transform, &mut pixmap.as_mut());
        Ok(pixmap)
    }

    /// 将 `tiny_skia::Pixmap`（预乘 RGBA）反预乘并转换为直通 RGBA `DynamicImage`。
    ///
    /// 参数：`pixmap` - 光栅化完成的 `Pixmap`。
    /// 返回：`DynamicImage::ImageRgba8`；像素缓冲尺寸异常时返回 `ImageUtilsError`。
    fn pixmap_to_dynamic_image(
        pixmap: &tiny_skia::Pixmap,
    ) -> Result<DynamicImage, ImageUtilsError> {
        let mut rgba = Vec::with_capacity(pixmap.pixels().len() * 4);
        for px in pixmap.pixels() {
            let c = px.demultiply();
            rgba.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
        }
        let img = RgbaImage::from_raw(pixmap.width(), pixmap.height(), rgba).ok_or_else(|| {
            ImageUtilsError::ProcessingError(
                "Failed to construct RgbaImage from SVG pixmap".to_string(),
            )
        })?;
        Ok(DynamicImage::ImageRgba8(img))
    }

    /// 将 `DynamicImage` 编码为无损 WebP（VP8L），非 8 位 RGB/RGBA 格式自动转为 RGBA8。
    ///
    /// 参数：`img` - 待编码的内存图像。
    /// 返回：WebP 字节数据，失败返回 `ImageUtilsError`。
    fn encode_dynamic_image_to_webp(img: &DynamicImage) -> Result<Vec<u8>, ImageUtilsError> {
        let mut webp_data = Vec::new();
        let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut webp_data);
        match img {
            DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgba8(_) => {
                img.write_with_encoder(encoder)
            }
            _ => DynamicImage::ImageRgba8(img.to_rgba8()).write_with_encoder(encoder),
        }
        .map_err(|e| {
            ImageUtilsError::ProcessingError(format!("Failed to encode image as WebP: {}", e))
        })?;
        Ok(webp_data)
    }

    /// 计算正方形图像外围连续白色或透明边框的像素宽度。
    ///
    /// 参数：`img` - 正方形内存图像（调用方需先确认宽高相等）。
    /// 返回：可安全裁掉的外圈层数（全白/全透明或无需裁剪时返回 0）。
    fn compute_square_border_width(img: &DynamicImage) -> u32 {
        let size = img.width();
        let mut border_width = 0;

        'outer: for layer in 0..size / 2 {
            for x in layer..size - layer {
                if !Self::is_white_or_transparent(img.get_pixel(x, layer)) {
                    break 'outer;
                }
            }
            for y in layer..size - layer {
                if !Self::is_white_or_transparent(img.get_pixel(size - 1 - layer, y)) {
                    break 'outer;
                }
            }
            for x in layer..size - layer {
                if !Self::is_white_or_transparent(img.get_pixel(x, size - 1 - layer)) {
                    break 'outer;
                }
            }
            for y in layer..size - layer {
                if !Self::is_white_or_transparent(img.get_pixel(layer, y)) {
                    break 'outer;
                }
            }
            border_width = layer + 1;
        }

        if border_width >= size / 2 {
            0
        } else {
            border_width
        }
    }

    /// 对内存中的正方形 `DynamicImage` 原地裁剪白色/透明边框；非正方形或全白/全透明图像原样返回。
    ///
    /// 参数：`img` - 待裁剪图像。
    /// 返回：裁剪后的 `DynamicImage`。
    fn trim_square_border_in_memory(img: DynamicImage) -> DynamicImage {
        let width = img.width();
        let height = img.height();
        if width != height {
            return img;
        }
        let border_width = Self::compute_square_border_width(&img);
        if border_width == 0 {
            return img;
        }
        let new_size = width - 2 * border_width;
        img.crop_imm(border_width, border_width, new_size, new_size)
    }

    /// 单趟完成图标后处理：在单次 `spawn_blocking` 中解码（SVG 或光栅）→ 裁剪正方形白/透明边 →
    /// 等比缩放到 `max_size × max_size` 上限 → 无损 WebP（VP8L）编码。
    ///
    /// 参数：`image_data` - 原始图标字节数据（支持 SVG/PNG/JPEG/GIF/WebP/BMP/ICO）；
    ///       `max_size` - 输出最大宽高像素上限（为 0 时不缩放）。
    /// 返回：处理后的 WebP 字节数据；输入为空、HTML、超限或解码/编码失败时返回 `ImageUtilsError`。
    pub async fn process_icon_to_webp(
        image_data: Vec<u8>,
        max_size: u32,
    ) -> Result<Vec<u8>, ImageUtilsError> {
        if image_data.is_empty() {
            return Err(ImageUtilsError::ProcessingError(
                "Input image data is empty".to_string(),
            ));
        }

        if Self::is_html_content(&image_data) {
            return Err(ImageUtilsError::ProcessingError(
                "Downloaded content appears to be HTML, not an image".to_string(),
            ));
        }

        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ImageUtilsError> {
            let mut img = if image::guess_format(&image_data).is_ok() {
                Self::decode_raster_image(&image_data)?.0
            } else {
                let tree = usvg::Tree::from_data(
                    &image_data,
                    &usvg::Options::default(),
                    &usvg::Resolvers::default(),
                )
                .map_err(|e| {
                    ImageUtilsError::ProcessingError(format!(
                        "Failed to decode image as raster or SVG: {}",
                        e
                    ))
                })?;
                let pixmap = Self::render_svg_to_pixmap(&tree)?;
                Self::pixmap_to_dynamic_image(&pixmap)?
            };

            img = Self::trim_square_border_in_memory(img);

            if max_size > 0 && (img.width() > max_size || img.height() > max_size) {
                img = img.thumbnail(max_size, max_size);
            }

            Self::encode_dynamic_image_to_webp(&img)
        })
        .await
        .map_err(|e| ImageUtilsError::TaskJoinError(format!("Task join error: {}", e)))?
    }

    /// 将图片数据转换为 PNG 格式。
    /// 支持 SVG、BMP、JPEG、GIF、WebP 等格式自动检测并转换。
    /// 参数：image_data - 原始图片字节数据。
    /// 返回：PNG 格式字节数据，失败返回 ImageUtilsError。
    pub async fn convert_image_to_png(image_data: Vec<u8>) -> Result<Vec<u8>, ImageUtilsError> {
        if image_data.is_empty() {
            return Err(ImageUtilsError::ProcessingError(
                "Input image data is empty".to_string(),
            ));
        }

        if Self::is_html_content(&image_data) {
            return Err(ImageUtilsError::ProcessingError(
                "Downloaded content appears to be HTML, not an image".to_string(),
            ));
        }

        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ImageUtilsError> {
            match usvg::Tree::from_data(
                &image_data,
                &usvg::Options::default(),
                &usvg::Resolvers::default(),
            ) {
                Ok(tree) => {
                    let pixmap = Self::render_svg_to_pixmap(&tree)?;
                    let png_data = pixmap.encode_png().map_err(|e| {
                        ImageUtilsError::ProcessingError(format!(
                            "Failed to encode SVG as PNG: {}",
                            e
                        ))
                    })?;
                    Ok(png_data)
                }
                Err(_) => {
                    let (mut img, format) = Self::decode_raster_image(&image_data)?;

                    if format != ImageFormat::Png {
                        img = DynamicImage::ImageRgba8(img.to_rgba8());
                    }

                    let mut png_data = Vec::new();
                    let encoder = image::codecs::png::PngEncoder::new(&mut png_data);
                    img.write_with_encoder(encoder).map_err(|e| {
                        ImageUtilsError::ProcessingError(format!(
                            "Failed to encode image as PNG: {}",
                            e
                        ))
                    })?;
                    Ok(png_data)
                }
            }
        })
        .await
        .map_err(|e| ImageUtilsError::TaskJoinError(format!("Task join error: {}", e)))?
    }

    /// 将图片字节切片编码为 WebP 格式（无损 VP8L，受安全解码尺寸与内存上限保护）。
    ///
    /// 参数：`image_bytes` - 原始光栅图片字节切片。
    /// 返回：WebP 格式字节数据，失败返回 `ImageUtilsError`。
    pub(crate) fn to_webp_from_slice(image_bytes: &[u8]) -> Result<Vec<u8>, ImageUtilsError> {
        let (img, _) = Self::decode_raster_image(image_bytes)?;
        Self::encode_dynamic_image_to_webp(&img)
    }

    /// 将 PNG 图片数据编码为 WebP 格式（无损 VP8L）。
    /// 用 image crate 内置的纯 Rust 无损编码器（image-webp），不依赖 libwebp C 库。
    /// 参数：png_data - PNG 格式图片字节数据。
    /// 返回：WebP 格式字节数据，失败返回 ImageUtilsError。
    pub fn to_webp(png_data: Vec<u8>) -> Result<Vec<u8>, ImageUtilsError> {
        Self::to_webp_from_slice(&png_data)
    }

    /// 将图片字节数据转换为 base64 data URL（MIME 由 image crate 的字节头嗅探决定）。
    /// 参数：data - 图片字节数据。
    /// 返回：data URL 字符串；空数据返回空字符串；无法识别格式时按 PNG 标注。
    pub fn to_data_url(data: &[u8]) -> String {
        if data.is_empty() {
            return String::new();
        }
        use base64::Engine;
        let mime = image::guess_format(data)
            .map(|format| format.to_mime_type())
            .unwrap_or("image/png");
        format!(
            "data:{};base64,{}",
            mime,
            base64::engine::general_purpose::STANDARD.encode(data)
        )
    }

    /// 判断数据是否像是 HTML 内容。
    /// 参数：data - 待检测的字节数据。
    /// 返回：true 表示是 HTML 内容。
    pub fn is_html_content(data: &[u8]) -> bool {
        if let Ok(s) = std::str::from_utf8(data) {
            let s_trimmed = s.trim_start();
            if s_trimmed.eq_ignore_ascii_case("<!DOCTYPE html")
                || s_trimmed.starts_with("<!DOCTYPE html")
                || s_trimmed.starts_with("<html")
                || s_trimmed.starts_with("<HTML")
            {
                return true;
            }
        }
        false
    }

    /// 调整图片大小，如果超过指定尺寸则等比缩放。
    /// 参数：data - PNG 图片字节数据；max_width - 最大宽度；max_height - 最大高度。
    /// 返回：调整大小后的 PNG 字节数据，失败返回 ImageUtilsError。
    pub async fn resize_image(
        data: Vec<u8>,
        max_width: u32,
        max_height: u32,
    ) -> Result<Vec<u8>, ImageUtilsError> {
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ImageUtilsError> {
            let (img, _) = Self::decode_raster_image(&data)?;

            if img.width() <= max_width && img.height() <= max_height {
                return Ok(data);
            }

            let resized = img.thumbnail(max_width, max_height);

            let mut png_data = Vec::new();
            let encoder = image::codecs::png::PngEncoder::new(&mut png_data);
            resized.write_with_encoder(encoder).map_err(|e| {
                ImageUtilsError::ProcessingError(format!("Failed to encode resized image: {}", e))
            })?;

            Ok(png_data)
        })
        .await
        .map_err(|e| ImageUtilsError::TaskJoinError(format!("Task join error: {}", e)))?
    }

    /// 从 PNG 图像数据中裁剪掉外围的白色或透明像素。
    /// 参数：png_data - PNG 格式图片字节数据（须为正方形）。
    /// 返回：裁剪后的 PNG 字节数据，失败返回 ImageUtilsError。
    pub fn trim_transparent_white_border(png_data: Vec<u8>) -> Result<Vec<u8>, ImageUtilsError> {
        let (img, _) = Self::decode_raster_image(&png_data)?;

        let width = img.width();
        let height = img.height();

        if width != height {
            return Err(ImageUtilsError::ProcessingError(format!(
                "Input image is not square: {}x{}",
                width, height
            )));
        }

        let border_width = Self::compute_square_border_width(&img);
        if border_width == 0 {
            return Ok(png_data);
        }

        let new_size = width - 2 * border_width;
        let mut new_img = ImageBuffer::new(new_size, new_size);

        for y in 0..new_size {
            for x in 0..new_size {
                let pixel = img.get_pixel(x + border_width, y + border_width);
                new_img.put_pixel(x, y, pixel);
            }
        }

        let mut output = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut output);
        encoder
            .write_image(
                &new_img.into_raw(),
                new_size,
                new_size,
                image::ColorType::Rgba8.into(),
            )
            .map_err(|e| {
                ImageUtilsError::ProcessingError(format!("Failed to encode trimmed image: {}", e))
            })?;

        Ok(output)
    }

    /// 判断像素是否为白色或透明。
    fn is_white_or_transparent(pixel: Rgba<u8>) -> bool {
        pixel[3] < 10 || (pixel[0] > 245 && pixel[1] > 245 && pixel[2] > 245)
    }

    /// 将 RGBA 图像数据编码为 PNG 格式。
    /// 参数：rgba_image - RGBA 格式图像缓冲区。
    /// 返回：PNG 字节数据，失败返回 ImageUtilsError。
    pub fn rgba_image_to_png(rgba_image: &RgbaImage) -> Result<Vec<u8>, ImageUtilsError> {
        let mut buffer = Vec::new();
        let mut cursor = Cursor::new(&mut buffer);
        rgba_image
            .write_to(&mut cursor, ImageFormat::Png)
            .map_err(|e| {
                ImageUtilsError::ProcessingError(format!(
                    "Failed to encode RGBA image as PNG: {}",
                    e
                ))
            })?;
        Ok(buffer)
    }

    /// 获取图片的主色调。
    /// 使用 K-Means 聚类算法分析图片中非透明像素的颜色分布。
    /// 参数：image_data - PNG 格式图片字节数据。
    /// 返回：(R, G, B) 主色调元组，失败返回 ImageUtilsError。
    pub async fn get_dominant_color(image_data: Vec<u8>) -> Result<(u8, u8, u8), ImageUtilsError> {
        tokio::task::spawn_blocking(move || -> Result<(u8, u8, u8), ImageUtilsError> {
            let (img, _) = Self::decode_raster_image(&image_data)?;
            let rgba_img = img.to_rgba8();

            let pixels: Vec<[u8; 3]> = rgba_img
                .pixels()
                .par_bridge()
                .filter_map(|pixel| {
                    if pixel[3] != 0 {
                        Some([pixel[0], pixel[1], pixel[2]])
                    } else {
                        None
                    }
                })
                .collect();

            if pixels.is_empty() {
                return Err(ImageUtilsError::ProcessingError(
                    "No visible pixels found in image for color analysis".to_string(),
                ));
            }

            let lab_samples: Vec<Lab> = pixels
                .par_iter()
                .map(|&rgb| Srgb::from(rgb).into_format::<f32>().into_color())
                .collect();

            let cluster_count = 5;
            let max_iterations = 20;
            let tolerance = 1.0;
            let runs = 3;
            let verbose = false;

            let lab_samples_arc = Arc::new(lab_samples);
            let best_result = (0..runs)
                .into_par_iter()
                .map(|_| {
                    let seed = rand::rng().random::<u64>();
                    let samples = Arc::clone(&lab_samples_arc);
                    get_kmeans(
                        cluster_count,
                        max_iterations,
                        tolerance,
                        verbose,
                        &samples,
                        seed,
                    )
                })
                .min_by(|a, b| a.score.total_cmp(&b.score))
                .expect("Should have at least one clustering result");

            let mut cluster_counts = vec![0usize; cluster_count];
            for &idx in &best_result.indices {
                if let Some(slot) = cluster_counts.get_mut(idx as usize) {
                    *slot += 1;
                }
            }

            let (dominant_idx, _) = cluster_counts
                .iter()
                .enumerate()
                .max_by_key(|&(_, count)| count)
                .expect("Should have at least one cluster count");

            let dominant_lab = best_result.centroids[dominant_idx];
            let srgb: Srgb = dominant_lab.into_color();
            let rgb = srgb.into_format::<u8>();
            let (r, g, b) = rgb.into_components();

            info!("Dominant color analysis complete: RGB({}, {}, {})", r, g, b);
            Ok((r, g, b))
        })
        .await
        .map_err(|e| ImageUtilsError::TaskJoinError(format!("Task join error: {}", e)))?
    }
}

#[cfg(test)]
mod tests {
    use super::ImageUtils;

    /// 各格式的字节头（image crate 的 guess_format 只读魔数，不需要完整文件）。
    #[test]
    fn to_data_url_labels_bytes_by_guessed_format() {
        let cases: [(&[u8], &str); 5] = [
            (b"RIFF\x00\x00\x00\x00WEBPVP8L", "data:image/webp;base64,"),
            (
                b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
                "data:image/png;base64,",
            ),
            (
                &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10],
                "data:image/jpeg;base64,",
            ),
            (b"GIF89a\x01\x00", "data:image/gif;base64,"),
            (
                &[0x00, 0x00, 0x01, 0x00, 0x01, 0x00],
                "data:image/x-icon;base64,",
            ),
        ];
        for (bytes, prefix) in cases {
            let url = ImageUtils::to_data_url(bytes);
            assert!(
                url.starts_with(prefix),
                "字节头 {bytes:?} 期望 {prefix}，实际 {url}"
            );
        }
    }

    #[test]
    fn to_data_url_falls_back_to_png_for_unknown_bytes() {
        assert!(ImageUtils::to_data_url(b"not an image").starts_with("data:image/png;base64,"));
        assert_eq!(ImageUtils::to_data_url(b""), "");
    }

    /// 声明 50000×50000 的超小 SVG 必须被等比钳位至 `MAX_SVG_DIM`（512px），不得 OOM。
    #[tokio::test]
    async fn oversized_svg_dimensions_are_clamped_safely() {
        let huge_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="50000" height="50000"><rect width="50000" height="50000" fill="#336699"/></svg>"##;
        let png = ImageUtils::convert_image_to_png(huge_svg.to_vec())
            .await
            .expect("超大 SVG 应按比例钳位后成功光栅化");
        let img = image::load_from_memory(&png).expect("应为合法 PNG");
        assert!(img.width() <= super::MAX_SVG_DIM);
        assert!(img.height() <= super::MAX_SVG_DIM);
        assert_eq!(img.width(), super::MAX_SVG_DIM);
        assert_eq!(img.height(), super::MAX_SVG_DIM);

        let webp = ImageUtils::process_icon_to_webp(huge_svg.to_vec(), 128)
            .await
            .expect("process_icon_to_webp 应安全处理超大 SVG 并缩放到 128");
        assert_eq!(
            image::guess_format(&webp).expect("应为合法 WebP"),
            image::ImageFormat::WebP
        );
        let decoded = image::load_from_memory(&webp).expect("WebP 应可解码");
        assert!(decoded.width() <= 128 && decoded.height() <= 128);
    }

    /// 超过 4096×4096 上限的光栅图头必须被 `image::Limits` 拒绝，防止解压炸弹分配巨量内存。
    #[tokio::test]
    async fn oversized_raster_header_is_rejected_by_limits() {
        // 构造一个合法 PNG IHDR 声明 5000×5000 的最小字节头（无须真实像素即可触发尺寸校验拒绝）
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&5000u32.to_be_bytes());
        ihdr.extend_from_slice(&5000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&0u32.to_be_bytes());

        let err = ImageUtils::process_icon_to_webp(png.clone(), 128)
            .await
            .expect_err("超过 4096px 上限的 PNG 必须被拒绝");
        assert!(matches!(err, super::ImageUtilsError::ProcessingError(_)));

        let err2 = ImageUtils::convert_image_to_png(png)
            .await
            .expect_err("convert_image_to_png 也必须拒绝超限光栅图");
        assert!(matches!(err2, super::ImageUtilsError::ProcessingError(_)));
    }

    /// 单趟 `process_icon_to_webp` 应裁剪白边、缩放至 128 以内并输出无损 WebP，同时 `get_dominant_color` 正常返回主色调。
    #[tokio::test]
    async fn process_icon_to_webp_trims_resizes_and_dominant_color_works() {
        let mut rgba = image::RgbaImage::from_pixel(200, 200, image::Rgba([255, 255, 255, 255]));
        for y in 20..180 {
            for x in 20..180 {
                rgba.put_pixel(x, y, image::Rgba([20, 120, 220, 255]));
            }
        }
        let png = ImageUtils::rgba_image_to_png(&rgba).expect("编码 PNG 失败");
        let webp = ImageUtils::process_icon_to_webp(png, 128)
            .await
            .expect("process_icon_to_webp 应成功");
        assert_eq!(
            image::guess_format(&webp).unwrap(),
            image::ImageFormat::WebP
        );
        let decoded = image::load_from_memory(&webp).unwrap();
        assert_eq!(decoded.width(), 128);
        assert_eq!(decoded.height(), 128);

        let (r, g, b) = ImageUtils::get_dominant_color(webp)
            .await
            .expect("get_dominant_color 应返回主色调");
        assert!(
            b > g && g > r,
            "主色调应接近 RGB(20, 120, 220)，实际: ({r}, {g}, {b})"
        );
    }
}
