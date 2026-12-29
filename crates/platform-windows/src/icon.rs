use crate::com_guard::ComGuard;
use crate::utils::get_u16_vec;
use async_trait::async_trait;
use base64::prelude::*;
use core::mem::MaybeUninit;
use hare_plugin_api::common::image_utils::ImageUtils;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::icon::IconExtractor;
use image::RgbaImage;
use parking_lot::RwLock;
use scraper::{Html, Selector};
use std::ffi::c_void;
use std::mem;
use std::sync::OnceLock;
use std::time::Duration;
use tracing::{debug, warn};
use url::Url;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, HDC, HGDIOBJ, RGBQUAD, ReleaseDC,
};
use windows::Win32::Networking::WinInet::{INTERNET_CONNECTION, InternetGetConnectedState};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::Shell::SHFILEINFOW;
use windows::Win32::UI::Shell::{SHGFI_ADDOVERLAYS, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW};
use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;
use windows::Win32::UI::WindowsAndMessaging::HICON;
use windows::Win32::UI::WindowsAndMessaging::{GetIconInfo, ICONINFO};
use windows::Win32::UI::WindowsAndMessaging::{IMAGE_ICON, LR_LOADFROMFILE, LoadImageW};
use windows_core::BOOL;
use windows_core::PCWSTR;

/// 网页 favicon HTML 响应体的最大读取字节数（2 MiB），超限时仅保留前缀解析 `<head>`。
const MAX_FAVICON_HTML_BYTES: usize = 2 * 1024 * 1024;
/// 网页 favicon 图片字节流的最大允许大小（4 MiB），超限时拒绝加载以防内存膨胀。
const MAX_FAVICON_ICON_BYTES: usize = 4 * 1024 * 1024;
/// 网页 favicon HTTP 请求默认 User-Agent。
const FAVICON_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// GDI `HBITMAP` RAII 守卫 — 析构时调用 `DeleteObject` 释放位图句柄。
///
/// 仅限本文件内使用，确保 `GetIconInfo` 返回的 `hbmMask` / `hbmColor` 在任意错误路径下都不会泄漏。
struct HBitmapGuard(
    /// 由 Win32 分配的位图句柄；空指针表示无关联位图，析构时跳过释放。
    HBITMAP,
);

impl Drop for HBitmapGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: 句柄由 GetIconInfo 创建并由本守卫独占所有权，仅在此释放一次。
            if !unsafe { DeleteObject(HGDIOBJ(self.0.0)) }.as_bool() {
                warn!("DeleteObject 释放 HBITMAP 失败");
            }
        }
    }
}

/// 屏幕设备上下文 `HDC` RAII 守卫 — 析构时调用 `ReleaseDC(None, hdc)`。
///
/// 仅限本文件内使用，确保 `GetDC(None)` 获取的屏幕 DC 在任意提前返回路径下都被配对释放。
struct ScreenDcGuard(
    /// 由 `GetDC(None)` 返回的屏幕设备上下文句柄；空指针表示无效句柄。
    HDC,
);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: 句柄由 GetDC(None) 获取并由本守卫独占释放权。
            if unsafe { ReleaseDC(None, self.0) } != 1 {
                warn!("ReleaseDC 释放屏幕设备上下文失败");
            }
        }
    }
}

/// 网页图标 CSS 选择器规格 — 封装预编译选择器、优先级与默认尺寸。
///
/// 仅限本文件内通过 `OnceLock` 缓存复用，避免每次抓取 favicon 重复解析 CSS 选择器。
struct IconSelectorSpec {
    /// 预编译的 `<link>` CSS 选择器。
    selector: Selector,
    /// 优先级（数值越大越优先）。
    priority: u8,
    /// 未声明 `sizes` 属性时的默认图标尺寸（像素）。
    default_size: u32,
}

/// 返回进程级缓存的网页图标 CSS 选择器列表。
/// 参数：无。
/// 返回：按优先级从高到低预编译的选择器切片。
fn cached_icon_selectors() -> &'static [IconSelectorSpec] {
    static SELECTORS: OnceLock<Vec<IconSelectorSpec>> = OnceLock::new();
    SELECTORS.get_or_init(|| {
        [
            (r#"link[rel="apple-touch-icon"]"#, 4, 180),
            (r#"link[rel="apple-touch-icon-precomposed"]"#, 3, 180),
            (r#"link[rel="icon"]"#, 2, 32),
            (r#"link[rel="shortcut icon"]"#, 1, 32),
        ]
        .into_iter()
        .filter_map(|(raw, priority, default_size)| {
            Selector::parse(raw).ok().map(|selector| IconSelectorSpec {
                selector,
                priority,
                default_size,
            })
        })
        .collect()
    })
}

/// 将单色图标（`hbmColor` 为空）的 32bpp 顶向下掩码缓冲合成为 RGBA 像素缓冲。
///
/// Win32 单色图标的 `hbmMask` 高度为图标高度的 2 倍：上半区为 AND 掩码，下半区为 XOR 掩码。
/// 参数：`width` - 图标宽度；`height` - 图标逻辑高度；`mask_bgra` - 含 `width * height * 2` 个 4 字节像素的顶向下掩码数据。
/// 返回：长度匹配的 RGBA 像素向量；输入尺寸不匹配时返回 `None`。
fn compose_monochrome_icon_rgba(width: usize, height: usize, mask_bgra: &[u8]) -> Option<Vec<u8>> {
    let plane_bytes = width.checked_mul(height)?.checked_mul(4)?;
    let expected_len = plane_bytes.checked_mul(2)?;
    if mask_bgra.len() < expected_len {
        return None;
    }

    let and_plane = &mask_bgra[..plane_bytes];
    let xor_plane = &mask_bgra[plane_bytes..expected_len];
    let mut rgba = vec![0u8; plane_bytes];

    for ((dst, and_px), xor_px) in rgba
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(and_plane.as_chunks::<4>().0.iter())
        .zip(xor_plane.as_chunks::<4>().0.iter())
    {
        let and_bit = (and_px[0] | and_px[1] | and_px[2]) != 0;
        let xor_bit = (xor_px[0] | xor_px[1] | xor_px[2]) != 0;
        *dst = match (and_bit, xor_bit) {
            (false, false) => [0, 0, 0, 255],
            (false, true) => [255, 255, 255, 255],
            (true, false) => [0, 0, 0, 0],
            (true, true) => [255, 255, 255, 255],
        };
    }

    Some(rgba)
}

/// 按上限分块读取 HTTP 响应体，防止超大响应导致内存无界增长。
/// 参数：`response` - 待读取的 HTTP 响应；`max_bytes` - 最大允许读取字节数；
///       `request_label` - 错误上下文 URL；`truncate_on_limit` - `true` 时超限截断返回前缀，`false` 时超限返回错误。
/// 返回：读取到的字节缓冲；网络失败或不可截断超限时返回 `HostApiError::IconExtractionFailed`。
async fn read_response_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
    request_label: &str,
    truncate_on_limit: bool,
) -> Result<Vec<u8>, HostApiError> {
    if !truncate_on_limit
        && let Some(content_len) = response.content_length()
        && content_len > max_bytes as u64
    {
        return Err(HostApiError::IconExtractionFailed {
            request: request_label.to_string(),
            reason: format!(
                "Response body too large: {} bytes (limit {} bytes)",
                content_len, max_bytes
            ),
        });
    }

    let initial_cap = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map(|len| len.min(max_bytes))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);

    while let Some(chunk) =
        response
            .chunk()
            .await
            .map_err(|e| HostApiError::IconExtractionFailed {
                request: request_label.to_string(),
                reason: format!("Failed to read response chunk: {}", e),
            })?
    {
        let remaining = max_bytes.saturating_sub(buf.len());
        if chunk.len() > remaining {
            if truncate_on_limit {
                buf.extend_from_slice(&chunk[..remaining]);
                break;
            }
            return Err(HostApiError::IconExtractionFailed {
                request: request_label.to_string(),
                reason: format!("Response body exceeded limit of {} bytes", max_bytes),
            });
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

/// 文件类型枚举
#[derive(Debug, PartialEq)]
enum FileType {
    Program,
    UrlShortcut,
    Ico,
    Image,
    Other,
}

fn get_file_type(path: &str) -> FileType {
    let path_lower = path.to_lowercase();
    if path_lower.ends_with(".url") {
        return FileType::UrlShortcut;
    }
    if path_lower.ends_with(".exe") || path_lower.ends_with(".lnk") {
        return FileType::Program;
    }
    if path_lower.ends_with(".ico") {
        return FileType::Ico;
    }
    if path_lower.ends_with(".png")
        || path_lower.ends_with(".jpg")
        || path_lower.ends_with(".jpeg")
        || path_lower.ends_with(".gif")
        || path_lower.ends_with(".bmp")
        || path_lower.ends_with(".webp")
        || path_lower.ends_with(".tiff")
        || path_lower.ends_with(".tif")
        || path_lower.ends_with(".svg")
    {
        return FileType::Image;
    }
    FileType::Other
}

/// Windows 平台图标提取器。
/// 实现了 IconExtractor trait 的 6 个平台原语方法。
/// 图标提取逻辑从 core::image_processor 搬迁而来，直接使用 IconRequest（不再有 ImageIdentity 转换）。
pub struct WindowsIconExtractor {
    /// 默认应用图标路径
    default_app_icon_path: String,
    /// 默认网址图标路径
    default_web_icon_path: String,
    /// 是否启用在线图标获取
    enable_online: RwLock<bool>,
    /// 复用的 HTTP 客户端（带连接与请求超时），避免每次拉取网站 favicon 重建连接池。
    http_client: reqwest::Client,
}

impl WindowsIconExtractor {
    /// 创建 Windows 平台图标提取器。
    /// 参数：default_app_icon_path - 默认应用图标路径；default_web_icon_path - 默认网址图标路径。
    /// 返回：初始化后的 WindowsIconExtractor。
    pub fn new(default_app_icon_path: String, default_web_icon_path: String) -> Self {
        // 统一选用纯 Rust ring 后端以避免引入 aws-lc-sys（CMake/NASM），此处忽略 rustls 对无后量子支持的弃用提示。
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http_client = reqwest::Client::builder()
            .user_agent(FAVICON_USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|e| {
                warn!("构建图标抓取 HTTP 客户端失败，回退默认客户端: {}", e);
                reqwest::Client::new()
            });
        Self {
            default_app_icon_path,
            default_web_icon_path,
            enable_online: RwLock::new(true),
            http_client,
        }
    }

    /// 更新在线图标获取配置。
    /// 参数：enable_online - 是否启用在线图标获取。
    pub fn set_enable_online(&self, enable_online: bool) {
        *self.enable_online.write() = enable_online;
    }

    /// 将 CPU 密集型 RGBA → PNG 编码卸载到 blocking 线程池，避免阻塞异步运行时。
    /// 参数：`rgba_image` - 待编码 RGBA 图像；`request_label` - 错误上下文标识。
    /// 返回：PNG 编码字节；任务取消或编码失败返回 `HostApiError::IconExtractionFailed`。
    async fn encode_rgba_to_png(
        rgba_image: RgbaImage,
        request_label: &str,
    ) -> Result<Vec<u8>, HostApiError> {
        let label = request_label.to_string();
        tokio::task::spawn_blocking(move || ImageUtils::rgba_image_to_png(&rgba_image))
            .await
            .map_err(|e| HostApiError::IconExtractionFailed {
                request: label.clone(),
                reason: format!("PNG encoding task failed: {e}"),
            })?
            .map_err(|e| HostApiError::IconExtractionFailed {
                request: label,
                reason: e.to_string(),
            })
    }

    // ===== Windows API 图标提取 =====

    /// 从路径加载图标 PNG 数据。
    async fn load_image_from_path(&self, icon_path: &str) -> Result<Vec<u8>, HostApiError> {
        let file_type = get_file_type(icon_path);
        match file_type {
            FileType::Ico => {
                debug!("Detected ICO file, extracting largest icon: {}", icon_path);
                let rgba_image = Self::extract_largest_icon_from_ico_file(icon_path)
                    .await
                    .ok_or_else(|| HostApiError::IconExtractionFailed {
                        request: icon_path.to_string(),
                        reason: format!(
                            "Failed to extract largest icon from ICO file: {}",
                            icon_path
                        ),
                    })?;
                Self::encode_rgba_to_png(rgba_image, icon_path).await
            }
            FileType::Image => {
                debug!("Detected image file, loading directly: {}", icon_path);
                let file_content = tokio::fs::read(icon_path).await.map_err(|e| {
                    HostApiError::IconExtractionFailed {
                        request: icon_path.to_string(),
                        reason: format!("Failed to read image file: {}", e),
                    }
                })?;
                ImageUtils::convert_image_to_png(file_content)
                    .await
                    .map_err(|e| HostApiError::IconExtractionFailed {
                        request: icon_path.to_string(),
                        reason: e.to_string(),
                    })
            }
            FileType::UrlShortcut => {
                debug!(
                    "Detected URL shortcut file, parsing icon info: {}",
                    icon_path
                );
                let rgba_image = Self::extract_icon_from_url_file(icon_path)
                    .await
                    .ok_or_else(|| HostApiError::IconExtractionFailed {
                        request: icon_path.to_string(),
                        reason: format!(
                            "Failed to extract icon from URL shortcut file: {}",
                            icon_path
                        ),
                    })?;
                Self::encode_rgba_to_png(rgba_image, icon_path).await
            }
            FileType::Program | FileType::Other => {
                debug!(
                    "Detected {} file, extracting system icon: {}",
                    if matches!(file_type, FileType::Program) {
                        "program"
                    } else {
                        "non-image"
                    },
                    icon_path
                );
                let rgba_image =
                    Self::extract_icon_from_file(icon_path)
                        .await
                        .ok_or_else(|| HostApiError::IconExtractionFailed {
                            request: icon_path.to_string(),
                            reason: format!(
                                "Failed to extract system icon from file: {}",
                                icon_path
                            ),
                        })?;
                Self::encode_rgba_to_png(rgba_image, icon_path).await
            }
        }
    }

    /// 从 ICO 文件中提取最大尺寸的图标。
    async fn extract_largest_icon_from_ico_file(file_path: &str) -> Option<RgbaImage> {
        const MAX_RETRIES: u32 = 3;
        let file_path = file_path.to_string();
        for attempt in 0..=MAX_RETRIES {
            let result = tokio::task::spawn_blocking({
                let file_path = file_path.clone();
                move || {
                    let _com_guard = unsafe { ComGuard::init() };

                    let wide_file_path = get_u16_vec(file_path.clone());

                    let hicon_result = unsafe {
                        LoadImageW(
                            None,
                            PCWSTR::from_raw(wide_file_path.as_ptr()),
                            IMAGE_ICON,
                            256,
                            256,
                            LR_LOADFROMFILE,
                        )
                    };

                    let hicon_handle = match hicon_result {
                        Ok(handle) => handle,
                        Err(e) => {
                            warn!(
                                "LoadImageW failed for ICO file: {}, error: {:?} (attempt {})",
                                file_path, e, attempt + 1
                            );
                            return None;
                        }
                    };

                    if hicon_handle.is_invalid() {
                        let last_error = unsafe { GetLastError() };
                        warn!(
                            "LoadImageW returned invalid handle for ICO file: {}, error: {:?} (attempt {})",
                            file_path, last_error, attempt + 1
                        );
                        return None;
                    }

                    let hicon = HICON(hicon_handle.0);

                    unsafe {
                        let image_result = Self::convert_icon_to_image(hicon);
                        if let Err(e) = DestroyIcon(hicon) {
                            warn!("Failed to destroy icon: {:?}", e);
                        }
                        image_result.ok()
                    }
                }
            })
            .await
            .ok()?;

            if result.is_some() {
                return result;
            }

            if attempt < MAX_RETRIES {
                use rand::{RngExt, rng};
                let delay_ms = rng().random_range(50..=250);
                tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
                debug!(
                    "Retrying largest icon extraction for ICO file: {} (attempt {}/{})",
                    file_path,
                    attempt + 1,
                    MAX_RETRIES + 1
                );
            }
        }

        warn!(
            "All {} attempts to extract largest icon failed for ICO file: {}",
            MAX_RETRIES + 1,
            file_path
        );
        None
    }

    /// 从文件提取 HICON。
    async fn extract_icon_from_file(file_path: &str) -> Option<RgbaImage> {
        const MAX_RETRIES: u32 = 3;
        let file_path = file_path.to_string();
        for attempt in 0..=MAX_RETRIES {
            let result = tokio::task::spawn_blocking({
                let file_path = file_path.clone();
                move || {
                    let _com_guard = unsafe { ComGuard::init() };

                    let wide_file_path = get_u16_vec(file_path.clone());
                    let mut sh_file_info: SHFILEINFOW = unsafe { std::mem::zeroed() };
                    let result = unsafe {
                        SHGetFileInfoW(
                            PCWSTR::from_raw(wide_file_path.as_ptr()),
                            FILE_ATTRIBUTE_NORMAL,
                            Some(&mut sh_file_info),
                            std::mem::size_of::<SHFILEINFOW>() as u32,
                            SHGFI_ICON | SHGFI_LARGEICON | SHGFI_ADDOVERLAYS,
                        )
                    };

                    if result == 0 {
                        let last_error = unsafe { GetLastError() };
                        warn!(
                            "SHGetFileInfoW failed for: {}, error: {:?}",
                            file_path, last_error
                        );
                        return None;
                    }

                    if sh_file_info.hIcon.is_invalid() {
                        warn!(
                            "Invalid icon handle for: {} (attempt {})",
                            file_path,
                            attempt + 1
                        );
                        return None;
                    }

                    let hicon = sh_file_info.hIcon;

                    unsafe {
                        let image_result = Self::convert_icon_to_image(hicon);
                        if let Err(e) = DestroyIcon(hicon) {
                            warn!("Failed to destroy icon: {:?}", e);
                        }
                        image_result.ok()
                    }
                }
            })
            .await
            .ok()?;

            if result.is_some() {
                return result;
            }

            if attempt < MAX_RETRIES {
                use rand::{RngExt, rng};
                let delay_ms = rng().random_range(50..=250);
                tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
                debug!(
                    "Retrying icon extraction for: {} (attempt {}/{})",
                    file_path,
                    attempt + 1,
                    MAX_RETRIES + 1
                );
            }
        }

        warn!(
            "All {} attempts to extract icon failed for: {}",
            MAX_RETRIES + 1,
            file_path
        );
        None
    }

    /// 从 .url 文件提取图标。
    async fn extract_icon_from_url_file(file_path: &str) -> Option<RgbaImage> {
        let file_path = file_path.to_string();
        let content = tokio::fs::read_to_string(&file_path).await.ok()?;

        let mut icon_file: Option<String> = None;
        let mut icon_index: i32 = 0;

        for line in content.lines() {
            let line = line.trim();
            if let Some(value) = line.strip_prefix("IconFile=") {
                icon_file = Some(value.to_string());
            } else if let Some(value) = line.strip_prefix("IconIndex=") {
                icon_index = value.parse().unwrap_or(0);
            }
        }

        if let Some(icon_path) = icon_file {
            debug!(
                "Found icon info in .url file: IconFile={}, IconIndex={}",
                icon_path, icon_index
            );

            if !tokio::fs::try_exists(&icon_path).await.unwrap_or(false) {
                warn!("Icon file does not exist: {}", icon_path);
                return Self::extract_icon_from_file(&file_path).await;
            }

            let icon_path_lower = icon_path.to_lowercase();

            if icon_path_lower.ends_with(".ico") {
                return Self::extract_largest_icon_from_ico_file(&icon_path).await;
            } else if icon_path_lower.ends_with(".exe")
                || icon_path_lower.ends_with(".dll")
                || icon_path_lower.ends_with(".icl")
            {
                return Self::extract_icon_by_index(&icon_path, icon_index).await;
            } else if let Ok(data) = tokio::fs::read(&icon_path).await
                && let Ok(png_data) = ImageUtils::convert_image_to_png(data).await
                && let Ok(img) = image::load_from_memory(&png_data)
            {
                return Some(img.to_rgba8());
            }
        }

        debug!(
            "No IconFile found in .url file or extraction failed, falling back to SHGetFileInfoW: {}",
            file_path
        );
        Self::extract_icon_from_file(&file_path).await
    }

    /// 从 exe/dll 文件中提取指定索引的图标。
    async fn extract_icon_by_index(file_path: &str, icon_index: i32) -> Option<RgbaImage> {
        const MAX_RETRIES: u32 = 3;
        let file_path = file_path.to_string();

        for attempt in 0..=MAX_RETRIES {
            let result = tokio::task::spawn_blocking({
                let file_path = file_path.clone();
                move || {
                    let _com_guard = unsafe { ComGuard::init() };

                    let wide_file_path = get_u16_vec(file_path.clone());
                    let mut large_icon: HICON = HICON::default();

                    let extracted_count = unsafe {
                        ExtractIconExW(
                            PCWSTR::from_raw(wide_file_path.as_ptr()),
                            icon_index,
                            Some(&mut large_icon),
                            None,
                            1,
                        )
                    };

                    if extracted_count == 0 || large_icon.is_invalid() {
                        warn!(
                            "ExtractIconExW failed for: {}, index: {} (attempt {})",
                            file_path,
                            icon_index,
                            attempt + 1
                        );
                        return None;
                    }

                    unsafe {
                        let image_result = Self::convert_icon_to_image(large_icon);
                        if let Err(e) = DestroyIcon(large_icon) {
                            warn!("Failed to destroy icon: {:?}", e);
                        }
                        image_result.ok()
                    }
                }
            })
            .await
            .ok()?;

            if result.is_some() {
                return result;
            }

            if attempt < MAX_RETRIES {
                use rand::{RngExt, rng};
                let delay_ms = rng().random_range(50..=250);
                tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
                debug!(
                    "Retrying icon extraction by index for: {} (attempt {}/{})",
                    file_path,
                    attempt + 1,
                    MAX_RETRIES + 1
                );
            }
        }

        warn!(
            "All {} attempts to extract icon by index failed for: {}",
            MAX_RETRIES + 1,
            file_path
        );
        None
    }

    /// 从扩展名提取系统关联图标。
    async fn extract_icon_from_extension(ext: &str) -> Result<Vec<u8>, HostApiError> {
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        use windows::Win32::UI::Shell::SHGFI_USEFILEATTRIBUTES;

        let ext = ext.to_string();
        let ext_for_error = ext.clone();
        let image_buffer = tokio::task::spawn_blocking(move || {
            let _com_guard = unsafe { ComGuard::init() };

            let mut sh_file_info: SHFILEINFOW = unsafe { std::mem::zeroed() };
            let flags = SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES;
            let mut file_attributes = FILE_ATTRIBUTE_NORMAL;

            let wide_path;
            if ext == "folder" {
                file_attributes = FILE_ATTRIBUTE_DIRECTORY;
                wide_path = get_u16_vec("dummy_folder");
            } else {
                wide_path = get_u16_vec(ext.clone());
            }
            let path_ptr = wide_path.as_ptr();

            let result = unsafe {
                SHGetFileInfoW(
                    PCWSTR::from_raw(path_ptr),
                    file_attributes,
                    Some(&mut sh_file_info),
                    std::mem::size_of::<SHFILEINFOW>() as u32,
                    flags,
                )
            };

            if result == 0 || sh_file_info.hIcon.is_invalid() {
                return None;
            }

            let hicon = sh_file_info.hIcon;

            unsafe {
                let res = Self::convert_icon_to_image(hicon);
                let _ = DestroyIcon(hicon);
                res.ok()
            }
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

        Self::encode_rgba_to_png(image_buffer, &ext_for_error).await
    }

    /// 构造请求 32bpp 顶向下 `BI_RGB` DIB 的 `BITMAPINFO`。
    /// 参数：`biheader_size` - `BITMAPINFOHEADER` 字节长度；`width` - 图像宽度；`height` - 图像高度（正值，内部取负以请求顶向下扫描行）。
    /// 返回：用于传给 `GetDIBits` 的 `BITMAPINFO`。
    fn make_top_down_32bpp_bmi(biheader_size: u32, width: i32, height: i32) -> BITMAPINFO {
        BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: biheader_size,
                biWidth: width,
                biHeight: -height.abs(),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD::default()],
        }
    }

    /// 将 `HICON` 转换为 `RgbaImage`（支持彩色图标与单色图标，并经 RAII 守卫确保零 GDI 句柄泄漏）。
    /// 参数：`icon` - 有效的 Win32 `HICON` 句柄。
    /// 返回：解码后的 `RgbaImage`；GDI 查询失败或尺寸非法时返回 `HostApiError::IconExtractionFailed`。
    unsafe fn convert_icon_to_image(icon: HICON) -> Result<RgbaImage, HostApiError> {
        let bitmap_size_i32 = i32::try_from(mem::size_of::<BITMAP>()).map_err(|_| {
            HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: "BITMAP size conversion failed".to_string(),
            }
        })?;
        let biheader_size_u32 =
            u32::try_from(mem::size_of::<BITMAPINFOHEADER>()).map_err(|_| {
                HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: "BITMAPINFOHEADER size conversion failed".to_string(),
                }
            })?;

        // SAFETY: HBITMAP 为空指针包装类型，全零位表示空句柄，随后由 GetIconInfo 填充并交由 HBitmapGuard 释放。
        let mut info = unsafe {
            ICONINFO {
                fIcon: BOOL(0),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: std::mem::zeroed::<HBITMAP>(),
                hbmColor: std::mem::zeroed::<HBITMAP>(),
            }
        };
        // SAFETY: icon 由调用方保证为有效 HICON，info 为有效可写栈内存。
        unsafe { GetIconInfo(icon, &mut info) }.map_err(|_| {
            HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: "Failed to get icon information".to_string(),
            }
        })?;
        let _mask_guard = HBitmapGuard(info.hbmMask);
        let _color_guard = HBitmapGuard(info.hbmColor);

        // SAFETY: 获取屏幕 DC 并交由 ScreenDcGuard 在函数退出时配对 ReleaseDC。
        let raw_dc = unsafe { GetDC(None) };
        if raw_dc.0.is_null() {
            return Err(HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: "Failed to get device context".to_string(),
            });
        }
        let dc = ScreenDcGuard(raw_dc);

        // 单色图标：hbmColor 为空，hbmMask 垂直拼接 AND（上半）与 XOR（下半）掩码。
        if info.hbmColor.0.is_null() {
            if info.hbmMask.0.is_null() {
                return Err(HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: "Icon contains neither color nor mask bitmap".to_string(),
                });
            }

            let mut mask_bitmap: MaybeUninit<BITMAP> = MaybeUninit::uninit();
            // SAFETY: mask_bitmap 指向有效 BITMAP 内存，仅在返回值等于 bitmap_size_i32 时读取。
            let obj_result = unsafe {
                GetObjectW(
                    HGDIOBJ(info.hbmMask.0),
                    bitmap_size_i32,
                    Some(mask_bitmap.as_mut_ptr() as *mut c_void),
                )
            };
            if obj_result != bitmap_size_i32 {
                return Err(HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: "Failed to get monochrome mask bitmap information".to_string(),
                });
            }
            // SAFETY: GetObjectW 已完整写入 BITMAP 结构。
            let mask_bitmap = unsafe { mask_bitmap.assume_init_ref() };

            let full_height_i32 = mask_bitmap.bmHeight.abs();
            if mask_bitmap.bmWidth <= 0 || full_height_i32 < 2 || full_height_i32 % 2 != 0 {
                return Err(HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: format!(
                        "Invalid monochrome mask dimensions: {}x{}",
                        mask_bitmap.bmWidth, mask_bitmap.bmHeight
                    ),
                });
            }

            let height_i32 = full_height_i32 / 2;
            let width_u32 = u32::try_from(mask_bitmap.bmWidth).map_err(|_| {
                HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: format!("Invalid monochrome bitmap width: {}", mask_bitmap.bmWidth),
                }
            })?;
            let height_u32 =
                u32::try_from(height_i32).map_err(|_| HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: format!("Invalid monochrome bitmap height: {}", height_i32),
                })?;
            let full_height_u32 =
                u32::try_from(full_height_i32).map_err(|_| HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: format!("Invalid monochrome mask height: {}", full_height_i32),
                })?;
            let width_usize = width_u32 as usize;
            let height_usize = height_u32 as usize;
            let mask_buf_size = width_usize
                .checked_mul(full_height_u32 as usize)
                .and_then(|size| size.checked_mul(4))
                .ok_or_else(|| HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: format!(
                        "Integer overflow calculating monochrome buffer size: {}x{}x4",
                        width_usize, full_height_u32
                    ),
                })?;
            let _ =
                i32::try_from(mask_buf_size).map_err(|_| HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: format!("Monochrome buffer size exceeds i32::MAX: {mask_buf_size}"),
                })?;

            let mut bmi = Self::make_top_down_32bpp_bmi(
                biheader_size_u32,
                mask_bitmap.bmWidth,
                full_height_i32,
            );
            let mut mask_buf = vec![0u8; mask_buf_size];
            // SAFETY: mask_buf 长度严格匹配 width * full_height * 4 字节，bmi 为有效 32bpp BITMAPINFO。
            let scan_lines = unsafe {
                GetDIBits(
                    dc.0,
                    info.hbmMask,
                    0,
                    full_height_u32,
                    Some(mask_buf.as_mut_ptr() as *mut c_void),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            };
            if scan_lines == 0 {
                return Err(HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: "GetDIBits failed for monochrome icon mask".to_string(),
                });
            }

            let rgba = compose_monochrome_icon_rgba(width_usize, height_usize, &mask_buf)
                .ok_or_else(|| HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: "Failed to compose monochrome icon pixels".to_string(),
                })?;
            return RgbaImage::from_vec(width_u32, height_u32, rgba).ok_or_else(|| {
                HostApiError::IconExtractionFailed {
                    request: "convert_icon_to_image".to_string(),
                    reason: "Failed to create RgbaImage from monochrome pixel data".to_string(),
                }
            });
        }

        // 彩色图标：经 GetDIBits 请求 32bpp 顶向下 DIB。
        let mut bitmap: MaybeUninit<BITMAP> = MaybeUninit::uninit();
        // SAFETY: bitmap 指向有效 BITMAP 大小的未初始化内存，仅在返回值等于 bitmap_size_i32 时读取。
        let result = unsafe {
            GetObjectW(
                HGDIOBJ(info.hbmColor.0),
                bitmap_size_i32,
                Some(bitmap.as_mut_ptr() as *mut c_void),
            )
        };
        if result != bitmap_size_i32 {
            return Err(HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: "Failed to get bitmap object information".to_string(),
            });
        }
        // SAFETY: GetObjectW 已完整写入 bitmap_size_i32 字节到 bitmap。
        let bitmap = unsafe { bitmap.assume_init_ref() };

        let height_i32 = bitmap.bmHeight.abs();
        if bitmap.bmWidth <= 0 || height_i32 <= 0 {
            return Err(HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: format!(
                    "Invalid bitmap dimensions: {}x{}",
                    bitmap.bmWidth, bitmap.bmHeight
                ),
            });
        }

        let width_u32 =
            u32::try_from(bitmap.bmWidth).map_err(|_| HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: format!("Invalid bitmap width: {}", bitmap.bmWidth),
            })?;
        let height_u32 =
            u32::try_from(height_i32).map_err(|_| HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: format!("Invalid bitmap height: {}", bitmap.bmHeight),
            })?;
        let width_usize = width_u32 as usize;
        let height_usize = height_u32 as usize;
        let buf_size = width_usize
            .checked_mul(height_usize)
            .and_then(|size| size.checked_mul(4))
            .ok_or_else(|| HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: format!(
                    "Integer overflow calculating buffer size: {}x{}x4",
                    width_usize, height_usize
                ),
            })?;
        let _ = i32::try_from(buf_size).map_err(|_| HostApiError::IconExtractionFailed {
            request: "convert_icon_to_image".to_string(),
            reason: format!("Bitmap buffer size exceeds i32::MAX: {buf_size}"),
        })?;

        let mut bmi = Self::make_top_down_32bpp_bmi(biheader_size_u32, bitmap.bmWidth, height_i32);
        let mut bmp: Vec<u8> = vec![0; buf_size];
        // SAFETY: bmp 长度恰为 width * height * 4 字节，GetDIBits 按 32bpp 顶向下格式填充像素。
        let scan_lines = unsafe {
            GetDIBits(
                dc.0,
                info.hbmColor,
                0,
                height_u32,
                Some(bmp.as_mut_ptr() as *mut c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if scan_lines == 0 {
            return Err(HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: "GetDIBits failed for color icon".to_string(),
            });
        }

        // 旧式无 Alpha 通道彩色图标（全部像素 alpha=0）：用 hbmMask 补全不透明度。
        if !info.hbmMask.0.is_null() && bmp.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
            let mut mask_bmi =
                Self::make_top_down_32bpp_bmi(biheader_size_u32, bitmap.bmWidth, height_i32);
            let mut mask_buf = vec![0u8; buf_size];
            // SAFETY: mask_buf 长度匹配 width * height * 4，仅在 GetDIBits 成功时回填 alpha。
            let mask_lines = unsafe {
                GetDIBits(
                    dc.0,
                    info.hbmMask,
                    0,
                    height_u32,
                    Some(mask_buf.as_mut_ptr() as *mut c_void),
                    &mut mask_bmi,
                    DIB_RGB_COLORS,
                )
            };
            if mask_lines != 0 {
                for (px, mask_px) in bmp
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(mask_buf.as_chunks::<4>().0.iter())
                {
                    let is_transparent = (mask_px[0] | mask_px[1] | mask_px[2]) != 0;
                    px[3] = if is_transparent { 0 } else { 255 };
                }
            }
        }

        // BGR → RGB：as_chunks_mut 保证每块恰为 4 字节，解构不可反驳（无残缺块）。
        for [b, _, r, _] in bmp.as_chunks_mut::<4>().0 {
            mem::swap(b, r);
        }

        RgbaImage::from_vec(width_u32, height_u32, bmp).ok_or_else(|| {
            HostApiError::IconExtractionFailed {
                request: "convert_icon_to_image".to_string(),
                reason: "Failed to create RgbaImage from pixel data".to_string(),
            }
        })
    }

    // ===== 网站图标获取（favicon）=====

    /// 单次网站图标解析的总预算：覆盖「原始 URL + 各级父域根」整条候选链。
    /// 故障站点原本每个候选最多耗 10s，长期占用提取并发名额；总预算把单条上限压到 8s。
    const FAVICON_FETCH_BUDGET: Duration = Duration::from_secs(8);

    /// 获取网站的 PNG 格式图标 (favicon)。
    async fn fetch_website_favicon_data(&self, url: &str) -> Result<Vec<u8>, HostApiError> {
        if !self.is_network_available() {
            debug!("No network connection available");
            return Err(HostApiError::IconExtractionFailed {
                request: url.to_string(),
                reason: "No network connection available".to_string(),
            });
        }

        // 定义候选 URL列表：首先尝试原始 URL
        // 然后尝试根域名及逐级向上的父域名
        // 例如输入: https://sub.example.com/foo/bar
        // 候选列表将包含:
        // 1. https://sub.example.com/foo/bar (原始)
        // 2. https://sub.example.com/ (当前域名根)
        // 3. https://example.com/ (父域名根)
        let mut candidate_urls = vec![url.to_string()];

        if let Ok(parsed_url) = Url::parse(url)
            && let Some(host) = parsed_url.host_str()
        {
            let segments: Vec<&str> = host.split('.').collect();
            let scheme = parsed_url.scheme();

            for i in 0..(segments.len().saturating_sub(1)) {
                let current_host = segments[i..].join(".");
                let root_url = format!("{}://{}/", scheme, current_host);

                let is_duplicate = candidate_urls
                    .iter()
                    .any(|c| c.trim_end_matches('/') == root_url.trim_end_matches('/'));

                if !is_duplicate {
                    candidate_urls.push(root_url);
                }
            }
        }

        let deadline = tokio::time::Instant::now() + Self::FAVICON_FETCH_BUDGET;
        for (index, candidate_url) in candidate_urls.iter().enumerate() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                debug!("Favicon fetch budget exhausted: {}", url);
                break;
            }
            debug!(
                "Attempting favicon fetch from candidate {}/{}: {}",
                index + 1,
                candidate_urls.len(),
                candidate_url
            );

            let primary = match tokio::time::timeout(
                remaining,
                Self::fetch_favicon_primary(&self.http_client, candidate_url),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    debug!("Favicon fetch timed out: {}", candidate_url);
                    break;
                }
            };

            match primary {
                Ok(data) => match ImageUtils::convert_image_to_png(data).await {
                    Ok(png_data) => {
                        if index > 0 {
                            debug!(
                                "Successfully fetched favicon from fallback URL: {}",
                                candidate_url
                            );
                        }
                        return Ok(png_data);
                    }
                    Err(e) => {
                        warn!(
                            "Favicon found at {} but validation failed. Error: {}",
                            candidate_url, e
                        );
                    }
                },
                Err(e) => {
                    debug!("Fetch failed for candidate {}: {}", candidate_url, e);
                }
            }
        }

        Err(HostApiError::IconExtractionFailed {
            request: url.to_string(),
            reason: format!("Failed to fetch valid favicon for {}", url),
        })
    }

    /// 获取网站的主图标。
    async fn fetch_favicon_primary(
        client: &reqwest::Client,
        url: &str,
    ) -> Result<Vec<u8>, HostApiError> {
        let response =
            client
                .get(url)
                .send()
                .await
                .map_err(|e| HostApiError::IconExtractionFailed {
                    request: url.to_string(),
                    reason: format!("Failed to fetch website: {}", e),
                })?;

        if let Some(ct) = response.headers().get(reqwest::header::CONTENT_TYPE)
            && ct.to_str().unwrap_or("").starts_with("image/")
        {
            return read_response_bounded(response, MAX_FAVICON_ICON_BYTES, url, false).await;
        }

        let html_bytes = read_response_bounded(response, MAX_FAVICON_HTML_BYTES, url, true).await?;
        let html_content = String::from_utf8_lossy(&html_bytes);

        let icon_url = {
            let document = Html::parse_document(&html_content);
            let base_url = Url::parse(url).map_err(|e| HostApiError::IconExtractionFailed {
                request: url.to_string(),
                reason: format!("Invalid URL format: {}", e),
            })?;

            /// 网页 HTML `<link>` 图标候选条目。
            ///
            /// 仅限 `fetch_favicon_primary` 内部排序选取最优 favicon。
            #[derive(Debug)]
            struct IconCandidate {
                /// 解析后的绝对图标 URL（或 `data:` URI）。
                url: String,
                /// 估算像素边长，用于同优先级择大。
                size: u32,
                /// 按 rel 类型划分的优先级（数值越大越优先）。
                priority: u8,
            }

            let mut candidates = Vec::new();

            for spec in cached_icon_selectors() {
                for element in document.select(&spec.selector) {
                    if let Some(href) = element.value().attr("href")
                        && let Ok(icon_url) = base_url.join(href)
                    {
                        let size = element
                            .value()
                            .attr("sizes")
                            .map(Self::parse_icon_size)
                            .unwrap_or(spec.default_size);

                        candidates.push(IconCandidate {
                            url: icon_url.to_string(),
                            size,
                            priority: spec.priority,
                        });
                    }
                }
            }

            if let Some(best_candidate) =
                candidates
                    .iter()
                    .max_by(|a, b| match a.priority.cmp(&b.priority) {
                        std::cmp::Ordering::Equal => a.size.cmp(&b.size),
                        other => other,
                    })
            {
                debug!(
                    "Selected best icon: {} (size: {}x{})",
                    best_candidate.url, best_candidate.size, best_candidate.size
                );
                best_candidate.url.clone()
            } else {
                let default_url = base_url
                    .join("/favicon.ico")
                    .expect("/favicon.ico should always be joinable");
                debug!("No icon found in HTML, falling back to: {}", default_url);
                default_url.to_string()
            }
        };

        debug!("Downloading favicon from: {}", icon_url);

        if icon_url.starts_with("data:")
            && let Some(comma_pos) = icon_url.find(',')
        {
            let meta = &icon_url[5..comma_pos];
            let data = &icon_url[comma_pos + 1..];

            if meta.ends_with(";base64") {
                // Base64 膨胀约 4/3，先做编码长度初筛，再校验解码后上限
                if data.len() > MAX_FAVICON_ICON_BYTES / 3 * 4 + 4 {
                    return Err(HostApiError::IconExtractionFailed {
                        request: url.to_string(),
                        reason: format!(
                            "Base64 data URI exceeds icon size limit ({MAX_FAVICON_ICON_BYTES} bytes)"
                        ),
                    });
                }
                let decoded = BASE64_STANDARD.decode(data).map_err(|e| {
                    HostApiError::IconExtractionFailed {
                        request: url.to_string(),
                        reason: format!("Failed to decode base64 data URI: {}", e),
                    }
                })?;
                if decoded.len() > MAX_FAVICON_ICON_BYTES {
                    return Err(HostApiError::IconExtractionFailed {
                        request: url.to_string(),
                        reason: format!(
                            "Decoded data URI exceeds icon size limit ({MAX_FAVICON_ICON_BYTES} bytes)"
                        ),
                    });
                }
                return Ok(decoded);
            } else {
                if data.len() > MAX_FAVICON_ICON_BYTES {
                    return Err(HostApiError::IconExtractionFailed {
                        request: url.to_string(),
                        reason: format!(
                            "Data URI exceeds icon size limit ({MAX_FAVICON_ICON_BYTES} bytes)"
                        ),
                    });
                }
                return Ok(data.as_bytes().to_vec());
            }
        }

        let icon_response =
            client
                .get(&icon_url)
                .send()
                .await
                .map_err(|e| HostApiError::IconExtractionFailed {
                    request: url.to_string(),
                    reason: format!("Failed to fetch favicon from: {}: {}", icon_url, e),
                })?;

        read_response_bounded(icon_response, MAX_FAVICON_ICON_BYTES, url, false).await
    }

    /// 解析图标尺寸字符串。
    fn parse_icon_size(sizes: &str) -> u32 {
        if sizes.eq_ignore_ascii_case("any") {
            return 512;
        }

        sizes
            .split_whitespace()
            .filter_map(|size_str| {
                let parts: Vec<&str> = size_str.split('x').collect();
                if parts.len() == 2 {
                    let width = parts[0].parse::<u32>().ok()?;
                    let height = parts[1].parse::<u32>().ok()?;
                    Some(width.max(height))
                } else {
                    None
                }
            })
            .max()
            .unwrap_or(32)
    }
}

#[async_trait]
impl IconExtractor for WindowsIconExtractor {
    async fn extract_from_path(&self, path: &str) -> Result<Vec<u8>, HostApiError> {
        self.load_image_from_path(path).await
    }

    async fn extract_from_url(&self, url: &str) -> Result<Vec<u8>, HostApiError> {
        let enable_online = *self.enable_online.read();
        if !enable_online {
            return Err(HostApiError::IconExtractionFailed {
                request: url.to_string(),
                reason: "Online icon fetching is disabled".to_string(),
            });
        }
        self.fetch_website_favicon_data(url).await
    }

    async fn extract_from_extension(&self, ext: &str) -> Result<Vec<u8>, HostApiError> {
        Self::extract_icon_from_extension(ext).await
    }

    fn default_app_icon_path(&self) -> &str {
        &self.default_app_icon_path
    }

    fn default_web_icon_path(&self) -> &str {
        &self.default_web_icon_path
    }

    fn is_network_available(&self) -> bool {
        unsafe {
            let mut flags = INTERNET_CONNECTION::default();
            InternetGetConnectedState(&mut flags, None).is_ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{CreateIcon, IDI_APPLICATION, LoadIconW};

    /// 单色图标合成函数应准确映射 AND/XOR 真值表（黑、白、透明、反色）。
    #[test]
    fn compose_monochrome_icon_rgba_maps_truth_table() {
        // 2x2 图标：前 4 像素为 AND 平面，后 4 像素为 XOR 平面
        let black = [0u8, 0, 0, 0];
        let white = [255u8, 255, 255, 0];
        let mut mask_bgra = Vec::new();
        // AND plane: (0,0)=0, (1,0)=0, (0,1)=1, (1,1)=1
        mask_bgra.extend_from_slice(&black);
        mask_bgra.extend_from_slice(&black);
        mask_bgra.extend_from_slice(&white);
        mask_bgra.extend_from_slice(&white);
        // XOR plane: (0,0)=0, (1,0)=1, (0,1)=0, (1,1)=1
        mask_bgra.extend_from_slice(&black);
        mask_bgra.extend_from_slice(&white);
        mask_bgra.extend_from_slice(&black);
        mask_bgra.extend_from_slice(&white);

        let rgba = compose_monochrome_icon_rgba(2, 2, &mask_bgra).expect("合成单色像素应成功");
        assert_eq!(
            rgba,
            vec![
                0, 0, 0, 255, // AND=0, XOR=0 -> 不透明黑
                255, 255, 255, 255, // AND=0, XOR=1 -> 不透明白
                0, 0, 0, 0, // AND=1, XOR=0 -> 完全透明
                255, 255, 255, 255, // AND=1, XOR=1 -> 反色回退白
            ]
        );
    }

    /// 缓存的 favicon CSS 选择器应全部预编译成功并保持优先级降序。
    #[test]
    fn cached_icon_selectors_are_populated_in_priority_order() {
        let selectors = cached_icon_selectors();
        assert_eq!(selectors.len(), 4);
        assert!(selectors.windows(2).all(|w| w[0].priority > w[1].priority));
    }

    /// `convert_icon_to_image` 应能通过 `GetDIBits` 无报错提取系统彩色图标。
    #[test]
    fn convert_icon_to_image_extracts_system_color_icon() {
        let hicon = unsafe { LoadIconW(None, IDI_APPLICATION) }.expect("加载系统默认图标应成功");
        let img = unsafe { WindowsIconExtractor::convert_icon_to_image(hicon) }
            .expect("转换系统彩色图标应成功");
        assert!(img.width() > 0 && img.height() > 0);
    }

    /// `convert_icon_to_image` 应能无崩溃处理 `hbmColor == NULL` 的单色图标。
    #[test]
    fn convert_icon_to_image_extracts_monochrome_icon() {
        // 构造 16x16 单色图标（每行恰好 2 字节，满足 WORD 对齐，共 32 字节）：
        // 第 0 行：AND=0x00, XOR=0xFF -> 不透明白
        // 第 1 行：AND=0x00, XOR=0x00 -> 不透明黑
        // 其余行：AND=0xFF, XOR=0x00 -> 完全透明
        let mut and_bits = [0xFFu8; 32];
        let mut xor_bits = [0x00u8; 32];
        and_bits[0] = 0x00;
        and_bits[1] = 0x00;
        and_bits[2] = 0x00;
        and_bits[3] = 0x00;
        xor_bits[0] = 0xFF;
        xor_bits[1] = 0xFF;

        let hicon = unsafe {
            CreateIcon(None, 16, 16, 1, 1, and_bits.as_ptr(), xor_bits.as_ptr())
                .expect("CreateIcon 创建单色图标应成功")
        };
        let img_res = unsafe { WindowsIconExtractor::convert_icon_to_image(hicon) };
        let _ = unsafe { DestroyIcon(hicon) };

        let img = img_res.expect("单色图标转换应成功");
        assert_eq!((img.width(), img.height()), (16, 16));
        assert_eq!(img.get_pixel(0, 0).0, [255, 255, 255, 255]);
        assert_eq!(img.get_pixel(0, 1).0, [0, 0, 0, 255]);
        assert_eq!(img.get_pixel(0, 2).0, [0, 0, 0, 0]);
    }
}
