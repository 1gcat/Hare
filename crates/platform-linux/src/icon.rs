use async_trait::async_trait;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::icon::icon_extractor::IconExtractor;
use std::path::{Path, PathBuf};
use tracing::debug;

/// Linux 图标提取：读本地图片；主题图标名走 freedesktop 图标主题路径。
pub struct LinuxIconExtractor {
    default_app_icon_path: String,
    default_web_icon_path: String,
}

impl LinuxIconExtractor {
    pub fn new(default_app_icon_path: String, default_web_icon_path: String) -> Self {
        Self {
            default_app_icon_path,
            default_web_icon_path,
        }
    }

    fn read_image_bytes(path: &Path) -> Result<Vec<u8>, HostApiError> {
        std::fs::read(path).map_err(|e| HostApiError::IconExtractionFailed {
            request: path.display().to_string(),
            reason: e.to_string(),
        })
    }

    fn resolve_theme_icon(name: &str) -> Option<PathBuf> {
        if name.is_empty() {
            return None;
        }
        if Path::new(name).exists() {
            return Some(PathBuf::from(name));
        }
        // 常见图标主题搜索路径
        let mut bases: Vec<PathBuf> = Vec::new();
        if let Some(data) = dirs::data_dir() {
            bases.push(data.join("icons"));
        }
        bases.push(PathBuf::from("/usr/share/icons"));
        bases.push(PathBuf::from("/usr/share/pixmaps"));
        let themes = ["hicolor", "Adwaita", "Yaru", "Papirus"];
        let sizes = ["256x256", "128x128", "64x64", "48x48", "32x32", "scalable"];
        let exts = ["png", "svg", "xpm"];
        for base in &bases {
            for theme in &themes {
                for size in &sizes {
                    for ext in &exts {
                        let p = base
                            .join(theme)
                            .join(size)
                            .join("apps")
                            .join(format!("{name}.{ext}"));
                        if p.exists() {
                            return Some(p);
                        }
                        let p2 = base
                            .join(theme)
                            .join(size)
                            .join("mimetypes")
                            .join(format!("{name}.{ext}"));
                        if p2.exists() {
                            return Some(p2);
                        }
                    }
                }
            }
            for ext in &exts {
                let p = base.join(format!("{name}.{ext}"));
                if p.exists() {
                    return Some(p);
                }
            }
        }
        None
    }
}

#[async_trait]
impl IconExtractor for LinuxIconExtractor {
    async fn extract_from_path(&self, path: &str) -> Result<Vec<u8>, HostApiError> {
        let p = Path::new(path);
        if p.exists() {
            return Self::read_image_bytes(p);
        }
        if let Some(resolved) = Self::resolve_theme_icon(path) {
            debug!("主题图标 {path} -> {}", resolved.display());
            return Self::read_image_bytes(&resolved);
        }
        Err(HostApiError::IconExtractionFailed {
            request: path.to_string(),
            reason: "文件不存在且无法解析主题图标".into(),
        })
    }

    async fn extract_from_url(&self, url: &str) -> Result<Vec<u8>, HostApiError> {
        // 简易 favicon：尝试 /favicon.ico
        let favicon = if let Ok(u) = url::Url::parse(url) {
            u.join("/favicon.ico")
                .map(|x| x.to_string())
                .unwrap_or_else(|_| url.to_string())
        } else {
            url.to_string()
        };
        let resp =
            reqwest::get(&favicon)
                .await
                .map_err(|e| HostApiError::IconExtractionFailed {
                    request: url.to_string(),
                    reason: e.to_string(),
                })?;
        if !resp.status().is_success() {
            return Err(HostApiError::IconExtractionFailed {
                request: url.to_string(),
                reason: format!("HTTP {}", resp.status()),
            });
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| HostApiError::IconExtractionFailed {
                request: url.to_string(),
                reason: e.to_string(),
            })
    }

    async fn extract_from_extension(&self, ext: &str) -> Result<Vec<u8>, HostApiError> {
        let name = ext.trim_start_matches('.');
        let mime_icon = format!("application-x-{name}");
        if let Some(p) = Self::resolve_theme_icon(&mime_icon)
            .or_else(|| Self::resolve_theme_icon("text-x-generic"))
            .or_else(|| Self::resolve_theme_icon("unknown"))
        {
            return Self::read_image_bytes(&p);
        }
        Err(HostApiError::IconExtractionFailed {
            request: ext.to_string(),
            reason: "未找到扩展名关联图标".into(),
        })
    }

    fn default_app_icon_path(&self) -> &str {
        &self.default_app_icon_path
    }

    fn default_web_icon_path(&self) -> &str {
        &self.default_web_icon_path
    }

    fn is_network_available(&self) -> bool {
        true
    }
}
