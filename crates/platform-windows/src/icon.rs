use crate::com_guard::ComGuard;
use crate::utils::get_u16_vec;
use async_trait::async_trait;
use base64::prelude::*;
use core::mem::MaybeUninit;
use hare_plugin_api::common::image_utils::ImageUtils;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::icon::{ExtractedIcon, IconExtractor};
use image::RgbaImage;
use parking_lot::RwLock;
use scraper::{Html, Selector};
use std::ffi::c_void;
use std::mem;
use std::sync::OnceLock;
use std::time::Duration;
use tracing::{debug, warn};
use url::Url;
use windows::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, GetLastError};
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

/// 网页 favicon HTML 响应体的最大读取字节数（128 KiB），超限或遇 `</head>` 时立即截断停止读取。
const MAX_FAVICON_HTML_BYTES: usize = 128 * 1024;
/// 网页 favicon 图片字节流的最大允许大小（4 MiB），超限时拒绝加载以防内存膨胀。
const MAX_FAVICON_ICON_BYTES: usize = 4 * 1024 * 1024;
/// HTML 头部结束标签字节序列（用于 ASCII 大小写无关早停）。
const HEAD_END_TAG: &[u8] = b"</head>";
/// 网页 favicon HTTP 请求默认 User-Agent。
const FAVICON_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// 判断 Win32 图标提取错误码是否属于瞬态共享/锁定冲突（仅此类错误允许短退避重试）。
///
/// 参数：`code` - Win32 错误码（来自 `GetLastError().0` 或还原后的 `HRESULT_FROM_WIN32`）。
/// 返回：仅当错误码为 `ERROR_SHARING_VIOLATION` (32) 或 `ERROR_LOCK_VIOLATION` (33) 时返回 `true`。
fn is_retryable_win32_icon_error(code: u32) -> bool {
    code == ERROR_SHARING_VIOLATION.0 || code == ERROR_LOCK_VIOLATION.0
}

/// 从 `windows_core::Error` 中提取 Win32 错误码（仅解包 `FACILITY_WIN32` 对应的 HRESULT）。
///
/// 参数：`err` - Win32 API 返回的错误。
/// 返回：对应的 Win32 错误码；非 `FACILITY_WIN32` 时返回原始 HRESULT 位模式以免误判。
fn win32_error_code_from_error(err: &windows_core::Error) -> u32 {
    let hr = err.code().0 as u32;
    if (hr & 0xFFFF_0000) == 0x8007_0000 {
        hr & 0x0000_FFFF
    } else {
        hr
    }
}

/// 快速校验字节载荷是否可能是有效图标（非空、非 HTML，且匹配已知位图魔数或前缀含 `<svg`）。
///
/// 参数：`data` - 原始图像字节。
/// 返回：疑似合法图标返回 `true`（完整解码与光栅化留给 `process_extracted_icon_to_webp` 单趟执行）。
fn looks_like_favicon_image(data: &[u8]) -> bool {
    if data.is_empty() || ImageUtils::is_html_content(data) {
        return false;
    }
    if image::guess_format(data).is_ok() {
        return true;
    }
    std::str::from_utf8(data).is_ok_and(|text| {
        let head = text.trim_start();
        let end = head.floor_char_boundary(head.len().min(512));
        head[..end].to_ascii_lowercase().contains("<svg")
    })
}

/// 在 HTML 字节缓冲中以 ASCII 大小写无关方式查找 `</head>` 结束位置。
///
/// 参数：`buf` - 已读取的 HTML 字节切片。
/// 返回：命中时返回紧随 `>` 之后的字节偏移，用于丢弃正文；未命中返回 `None`。
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(HEAD_END_TAG.len())
        .position(|window| window.eq_ignore_ascii_case(HEAD_END_TAG))
        .map(|pos| pos + HEAD_END_TAG.len())
}

/// 将一段 HTML 响应分块追加到 `buf`，在遇到 ASCII 大小写无关 `</head>`（含跨块拆分）
/// 或达到 `max_bytes` 上限时立即截断并通知调用方停止继续读取响应体。
///
/// 参数：`buf` - 累积缓冲区；`chunk` - 新到达的字节分块；`max_bytes` - 最大读取字节上限。
/// 返回：已遇到 `</head>` 或达到字节上限应停止读取时返回 `true`，否则返回 `false`。
fn append_head_chunk(buf: &mut Vec<u8>, chunk: &[u8], max_bytes: usize) -> bool {
    let prev_len = buf.len();
    let remaining = max_bytes.saturating_sub(prev_len);
    let hit_limit = chunk.len() > remaining;
    let take = if hit_limit { remaining } else { chunk.len() };
    buf.extend_from_slice(&chunk[..take]);
    let search_start = prev_len.saturating_sub(HEAD_END_TAG.len() - 1);
    if let Some(rel_end) = find_head_end(&buf[search_start..]) {
        buf.truncate(search_start + rel_end);
        return true;
    }
    hit_limit || buf.len() >= max_bytes
}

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
        if truncate_on_limit {
            if append_head_chunk(&mut buf, &chunk, max_bytes) {
                break;
            }
            continue;
        }
        let remaining = max_bytes.saturating_sub(buf.len());
        if chunk.len() > remaining {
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

    // ===== Windows API 图标提取 =====

    /// 从路径加载图标载荷（位图原语直出 `Rgba`，图像文件直出 `Encoded` 以免 PNG 往返编解码）。
    async fn load_image_from_path(&self, icon_path: &str) -> Result<ExtractedIcon, HostApiError> {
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
                Ok(ExtractedIcon::Rgba(rgba_image))
            }
            FileType::Image => {
                debug!("Detected image file, loading directly: {}", icon_path);
                let file_content = tokio::fs::read(icon_path).await.map_err(|e| {
                    HostApiError::IconExtractionFailed {
                        request: icon_path.to_string(),
                        reason: format!("Failed to read image file: {}", e),
                    }
                })?;
                Ok(ExtractedIcon::Encoded(file_content))
            }
            FileType::UrlShortcut => {
                debug!(
                    "Detected URL shortcut file, parsing icon info: {}",
                    icon_path
                );
                Self::extract_icon_from_url_file(icon_path)
                    .await
                    .ok_or_else(|| HostApiError::IconExtractionFailed {
                        request: icon_path.to_string(),
                        reason: format!(
                            "Failed to extract icon from URL shortcut file: {}",
                            icon_path
                        ),
                    })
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
                Ok(ExtractedIcon::Rgba(rgba_image))
            }
        }
    }

    /// 从 ICO 文件中提取最大尺寸的图标（仅在共享/锁定冲突时短退避重试 1 次）。
    async fn extract_largest_icon_from_ico_file(file_path: &str) -> Option<RgbaImage> {
        const MAX_RETRIES: u32 = 1;
        let file_path = file_path.to_string();
        for attempt in 0..=MAX_RETRIES {
            let result = tokio::task::spawn_blocking({
                let file_path = file_path.clone();
                move || -> Result<RgbaImage, bool> {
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
                            let code = win32_error_code_from_error(&e);
                            warn!(
                                "LoadImageW failed for ICO file: {}, error: {:?} (code {}, attempt {})",
                                file_path, e, code, attempt + 1
                            );
                            return Err(is_retryable_win32_icon_error(code));
                        }
                    };

                    if hicon_handle.is_invalid() {
                        let last_error = unsafe { GetLastError() };
                        warn!(
                            "LoadImageW returned invalid handle for ICO file: {}, error: {:?} (attempt {})",
                            file_path, last_error, attempt + 1
                        );
                        return Err(is_retryable_win32_icon_error(last_error.0));
                    }

                    let hicon = HICON(hicon_handle.0);

                    unsafe {
                        let image_result = Self::convert_icon_to_image(hicon);
                        if let Err(e) = DestroyIcon(hicon) {
                            warn!("Failed to destroy icon: {:?}", e);
                        }
                        image_result.map_err(|_| false)
                    }
                }
            })
            .await
            .ok()?;

            match result {
                Ok(img) => return Some(img),
                Err(true) if attempt < MAX_RETRIES => {
                    use rand::{RngExt, rng};
                    let delay_ms = rng().random_range(50..=100);
                    tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
                    debug!(
                        "Retrying largest icon extraction for ICO file: {} (attempt {}/{})",
                        file_path,
                        attempt + 1,
                        MAX_RETRIES + 1
                    );
                }
                Err(_) => return None,
            }
        }

        warn!(
            "All {} attempts to extract largest icon failed for ICO file: {}",
            MAX_RETRIES + 1,
            file_path
        );
        None
    }

    /// 从文件提取 HICON 并转换为 `RgbaImage`（仅在共享/锁定冲突时短退避重试 1 次）。
    async fn extract_icon_from_file(file_path: &str) -> Option<RgbaImage> {
        const MAX_RETRIES: u32 = 1;
        let file_path = file_path.to_string();
        for attempt in 0..=MAX_RETRIES {
            let result = tokio::task::spawn_blocking({
                let file_path = file_path.clone();
                move || -> Result<RgbaImage, bool> {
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
                        return Err(is_retryable_win32_icon_error(last_error.0));
                    }

                    if sh_file_info.hIcon.is_invalid() {
                        let last_error = unsafe { GetLastError() };
                        warn!(
                            "Invalid icon handle for: {}, error: {:?} (attempt {})",
                            file_path,
                            last_error,
                            attempt + 1
                        );
                        return Err(is_retryable_win32_icon_error(last_error.0));
                    }

                    let hicon = sh_file_info.hIcon;

                    unsafe {
                        let image_result = Self::convert_icon_to_image(hicon);
                        if let Err(e) = DestroyIcon(hicon) {
                            warn!("Failed to destroy icon: {:?}", e);
                        }
                        image_result.map_err(|_| false)
                    }
                }
            })
            .await
            .ok()?;

            match result {
                Ok(img) => return Some(img),
                Err(true) if attempt < MAX_RETRIES => {
                    use rand::{RngExt, rng};
                    let delay_ms = rng().random_range(50..=100);
                    tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
                    debug!(
                        "Retrying icon extraction for: {} (attempt {}/{})",
                        file_path,
                        attempt + 1,
                        MAX_RETRIES + 1
                    );
                }
                Err(_) => return None,
            }
        }

        warn!(
            "All {} attempts to extract icon failed for: {}",
            MAX_RETRIES + 1,
            file_path
        );
        None
    }

    /// 从 .url 文件提取图标载荷（位图直出 `Rgba`，图像文件直出 `Encoded`）。
    async fn extract_icon_from_url_file(file_path: &str) -> Option<ExtractedIcon> {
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
                return Self::extract_icon_from_file(&file_path)
                    .await
                    .map(ExtractedIcon::Rgba);
            }

            let icon_path_lower = icon_path.to_lowercase();

            if icon_path_lower.ends_with(".ico") {
                return Self::extract_largest_icon_from_ico_file(&icon_path)
                    .await
                    .map(ExtractedIcon::Rgba);
            } else if icon_path_lower.ends_with(".exe")
                || icon_path_lower.ends_with(".dll")
                || icon_path_lower.ends_with(".icl")
            {
                return Self::extract_icon_by_index(&icon_path, icon_index)
                    .await
                    .map(ExtractedIcon::Rgba);
            } else if let Ok(data) = tokio::fs::read(&icon_path).await
                && looks_like_favicon_image(&data)
            {
                return Some(ExtractedIcon::Encoded(data));
            }
        }

        debug!(
            "No IconFile found in .url file or extraction failed, falling back to SHGetFileInfoW: {}",
            file_path
        );
        Self::extract_icon_from_file(&file_path)
            .await
            .map(ExtractedIcon::Rgba)
    }

    /// 从 exe/dll 文件中提取指定索引的图标（仅在共享/锁定冲突时短退避重试 1 次）。
    async fn extract_icon_by_index(file_path: &str, icon_index: i32) -> Option<RgbaImage> {
        const MAX_RETRIES: u32 = 1;
        let file_path = file_path.to_string();

        for attempt in 0..=MAX_RETRIES {
            let result = tokio::task::spawn_blocking({
                let file_path = file_path.clone();
                move || -> Result<RgbaImage, bool> {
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
                        let last_error = unsafe { GetLastError() };
                        warn!(
                            "ExtractIconExW failed for: {}, index: {}, error: {:?} (attempt {})",
                            file_path,
                            icon_index,
                            last_error,
                            attempt + 1
                        );
                        return Err(is_retryable_win32_icon_error(last_error.0));
                    }

                    unsafe {
                        let image_result = Self::convert_icon_to_image(large_icon);
                        if let Err(e) = DestroyIcon(large_icon) {
                            warn!("Failed to destroy icon: {:?}", e);
                        }
                        image_result.map_err(|_| false)
                    }
                }
            })
            .await
            .ok()?;

            match result {
                Ok(img) => return Some(img),
                Err(true) if attempt < MAX_RETRIES => {
                    use rand::{RngExt, rng};
                    let delay_ms = rng().random_range(50..=100);
                    tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
                    debug!(
                        "Retrying icon extraction by index for: {} (attempt {}/{})",
                        file_path,
                        attempt + 1,
                        MAX_RETRIES + 1
                    );
                }
                Err(_) => return None,
            }
        }

        warn!(
            "All {} attempts to extract icon by index failed for: {}",
            MAX_RETRIES + 1,
            file_path
        );
        None
    }

    /// 从扩展名提取系统关联图标（直出 `Rgba`，失败显式报错而不吞为空图）。
    async fn extract_icon_from_extension(ext: &str) -> Result<ExtractedIcon, HostApiError> {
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
        .map_err(|e| HostApiError::IconExtractionFailed {
            request: ext_for_error.clone(),
            reason: format!("Extension icon extraction task failed: {e}"),
        })?
        .ok_or_else(|| HostApiError::IconExtractionFailed {
            request: ext_for_error,
            reason: "Failed to extract system icon for extension".to_string(),
        })?;

        Ok(ExtractedIcon::Rgba(image_buffer))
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

    /// 获取网站的原始 favicon 图标载荷（免 PNG 往返编解码）。
    async fn fetch_website_favicon_data(&self, url: &str) -> Result<ExtractedIcon, HostApiError> {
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
                Ok(data) if looks_like_favicon_image(&data) => {
                    if index > 0 {
                        debug!(
                            "Successfully fetched favicon from fallback URL: {}",
                            candidate_url
                        );
                    }
                    return Ok(ExtractedIcon::Encoded(data));
                }
                Ok(_) => {
                    warn!(
                        "Favicon found at {} but payload does not look like a valid image",
                        candidate_url
                    );
                }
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
        let base_url = Url::parse(url).map_err(|e| HostApiError::IconExtractionFailed {
            request: url.to_string(),
            reason: format!("Invalid URL format: {}", e),
        })?;
        // 将 HTML 解码与 DOM 解析卸载到阻塞线程池，避免占用 Tokio worker。
        let icon_url = tokio::task::spawn_blocking(move || {
            let html_content = String::from_utf8_lossy(&html_bytes);
            let document = Html::parse_document(&html_content);
            Self::select_best_icon_url(&document, &base_url)
        })
        .await
        .map_err(|e| HostApiError::IconExtractionFailed {
            request: url.to_string(),
            reason: format!("HTML parsing task failed: {e}"),
        })?;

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

    /// 从已解析的 HTML 文档中按优先级与尺寸挑选最佳 favicon URL，缺失时回退 `/favicon.ico`。
    /// 参数：`document` - 已解析的 HTML DOM；`base_url` - 页面基地址。
    /// 返回：解析后的绝对图标 URL 或 `data:` URI。
    fn select_best_icon_url(document: &Html, base_url: &Url) -> String {
        /// 网页 HTML `<link>` 图标候选条目。
        ///
        /// 仅限 `select_best_icon_url` 内部排序选取最优 favicon。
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
    async fn extract_from_path(&self, path: &str) -> Result<ExtractedIcon, HostApiError> {
        self.load_image_from_path(path).await
    }

    async fn extract_from_url(&self, url: &str) -> Result<ExtractedIcon, HostApiError> {
        let enable_online = *self.enable_online.read();
        if !enable_online {
            return Err(HostApiError::IconExtractionFailed {
                request: url.to_string(),
                reason: "Online icon fetching is disabled".to_string(),
            });
        }
        self.fetch_website_favicon_data(url).await
    }

    async fn extract_from_extension(&self, ext: &str) -> Result<ExtractedIcon, HostApiError> {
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

    /// 瞬态共享/锁定冲突允许重试，确定性 Win32 错误（不存在、拒绝访问等）必须直接失败。
    #[test]
    fn win32_icon_retry_skips_deterministic_errors_and_allows_sharing_violation() {
        assert!(!is_retryable_win32_icon_error(2 /* FILE_NOT_FOUND */));
        assert!(!is_retryable_win32_icon_error(5 /* ACCESS_DENIED */));
        assert!(is_retryable_win32_icon_error(
            32 /* SHARING_VIOLATION */
        ));
        assert!(is_retryable_win32_icon_error(33 /* LOCK_VIOLATION */));
    }

    /// `find_head_end` 与 `append_head_chunk` 应对 `</head>` / `</HEAD>` 及跨分块边界立即截断并丢弃正文。
    #[test]
    fn find_head_end_stops_case_insensitively() {
        let upper = b"<html><HEAD><link rel=\"icon\"></HEAD><body>huge</body></html>";
        let upper_end = find_head_end(upper).expect("应识别大写 </HEAD>");
        assert_eq!(
            &upper[..upper_end],
            b"<html><HEAD><link rel=\"icon\"></HEAD>"
        );

        let lower = b"<html><head></head><body>ignored</body></html>";
        let lower_end = find_head_end(lower).expect("应识别小写 </head>");
        assert_eq!(&lower[..lower_end], b"<html><head></head>");

        let mut buf = Vec::new();
        assert!(!append_head_chunk(&mut buf, b"<html><head></he", 128));
        assert!(append_head_chunk(&mut buf, b"Ad><body>tail", 128));
        assert_eq!(buf, b"<html><head></heAd>");
    }
}
