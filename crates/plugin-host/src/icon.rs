//! 插件图标载荷：图标字节 → data URL 的唯一实现。
//!
//! 供插件目录图标读取（`read_plugin_icon`）及其他插件元数据消费方共享，
//! MIME 推断与大小上限在此单点定义。

use base64::Engine;
use std::path::Path;
use tracing::warn;

/// 图标载荷大小上限（1MB）：复用协议层 `package::MAX_ICON_BYTES` 单一权威常量。
pub use hare_plugin_protocol::package::MAX_ICON_BYTES;

/// 根据图标文件扩展名推断 MIME 类型（大小写不敏感），未知扩展名回退 `image/png`。
pub fn mime_from_extension(path: &Path) -> &'static str {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return "image/png";
    };
    if ext.eq_ignore_ascii_case("svg") {
        "image/svg+xml"
    } else if ext.eq_ignore_ascii_case("ico") {
        "image/x-icon"
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        "image/jpeg"
    } else if ext.eq_ignore_ascii_case("webp") {
        "image/webp"
    } else if ext.eq_ignore_ascii_case("gif") {
        "image/gif"
    } else {
        "image/png"
    }
}

/// 图标字节 → data URL；超过 [`MAX_ICON_BYTES`] 返回 None（只告警，不阻断调用方）。
pub fn to_data_url(mime: &str, bytes: &[u8]) -> Option<String> {
    if bytes.len() as u64 > MAX_ICON_BYTES {
        warn!("图标超过 {} 字节上限，忽略", MAX_ICON_BYTES);
        return None;
    }
    Some(format!(
        "data:{};base64,{}",
        mime,
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_from_extension_covers_known_and_unknown() {
        assert_eq!(
            mime_from_extension(Path::new("a/b/icon.svg")),
            "image/svg+xml"
        );
        assert_eq!(mime_from_extension(Path::new("icon.ico")), "image/x-icon");
        assert_eq!(mime_from_extension(Path::new("icon.jpeg")), "image/jpeg");
        assert_eq!(mime_from_extension(Path::new("icon.webp")), "image/webp");
        assert_eq!(mime_from_extension(Path::new("icon.gif")), "image/gif");
        // 未知扩展名与无扩展名都回退 png
        assert_eq!(mime_from_extension(Path::new("icon.bmp")), "image/png");
        assert_eq!(mime_from_extension(Path::new("icon")), "image/png");
    }

    #[test]
    fn to_data_url_encodes_bytes_and_rejects_oversize() {
        assert_eq!(
            to_data_url("image/svg+xml", b"<svg/>").as_deref(),
            Some("data:image/svg+xml;base64,PHN2Zy8+")
        );
        // 超限返回 None（不产出载荷）
        let oversize = vec![0u8; MAX_ICON_BYTES as usize + 1];
        assert!(to_data_url("image/png", &oversize).is_none());
    }

    #[test]
    fn icon_mime_matches_uppercase_extensions_case_insensitively() {
        assert_eq!(mime_from_extension(Path::new("ICON.SVG")), "image/svg+xml");
        assert_eq!(mime_from_extension(Path::new("Logo.WEBP")), "image/webp");
        assert_eq!(mime_from_extension(Path::new("Fav.ICO")), "image/x-icon");
        assert_eq!(mime_from_extension(Path::new("Pic.JPEG")), "image/jpeg");
        assert_eq!(mime_from_extension(Path::new("Anim.GIF")), "image/gif");
    }
}
