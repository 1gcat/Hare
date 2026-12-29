use async_trait::async_trait;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::icon::icon_extractor::{ExtractedIcon, IconExtractor};
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

/// 主题图标路径缓存最大条目数（含正向命中与负向未命中）。
const MAX_THEME_ICON_CACHE_ENTRIES: usize = 1024;
/// 网站 favicon 抓取建立连接超时时间。
const FAVICON_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 网站 favicon 抓取整次请求超时时间。
const FAVICON_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// 网站 favicon 响应体字节上限（4 MiB），防止恶意或异常超大响应耗尽内存。
const MAX_FAVICON_BYTES: usize = 4 * 1024 * 1024;

/// 主题图标路径有界内存缓存（同时缓存命中路径与未命中结果）。
///
/// 仅限本文件 (`icon.rs`) 内使用，由 `LinuxIconExtractor` 经 `Arc<Mutex<ThemeIconCache>>`
/// 跨 `spawn_blocking` 共享，避免缺失图标反复触发数百次 `stat()` 系统调用。
/// 失效点与触发者：容量达到 `MAX_THEME_ICON_CACHE_ENTRIES` 时按插入顺序 FIFO 淘汰最旧键；
/// 当缓存路径在磁盘读取返回 `NotFound` 时由 `resolve_and_read_theme_icon` 主动驱逐并重新探测；
/// 进程退出后随内存回收清空。
struct ThemeIconCache {
    /// 主题图标名到解析结果的映射；`None` 表示当前主题目录中未找到对应图标。
    entries: HashMap<String, Option<PathBuf>>,
    /// 按插入顺序记录缓存键，用于容量满时执行 FIFO 淘汰。
    order: VecDeque<String>,
}

impl ThemeIconCache {
    /// 创建空的主题图标路径缓存。
    /// 参数：无。
    /// 返回：`ThemeIconCache`。
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// 查询指定图标名的缓存记录。
    /// 参数：`key` - 图标名称。
    /// 返回：命中缓存返回 `Some(缓存值)`（内层 `None` 表示负缓存），未命中返回 `None`。
    fn get(&self, key: &str) -> Option<Option<PathBuf>> {
        self.entries.get(key).cloned()
    }

    /// 写入或更新图标名解析结果，超过容量上限时淘汰最早插入的条目。
    /// 参数：`key` - 图标名称；`value` - 解析出的图标路径或负缓存 `None`。
    /// 返回：无。
    fn insert(&mut self, key: String, value: Option<PathBuf>) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = value;
            return;
        }
        while self.entries.len() >= MAX_THEME_ICON_CACHE_ENTRIES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    /// 主动移除指定图标名的缓存条目（用于命中路径失效时的即时驱逐）。
    /// 参数：`key` - 待移除的图标名称。
    /// 返回：无。
    fn remove(&mut self, key: &str) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|k| k != key);
        }
    }
}

/// Linux 图标提取：读本地图片；主题图标名走 freedesktop 图标主题路径。
///
/// 由 `linux_platform_services()` 装配并经 `PlatformServices` 暴露；
/// 文件系统探测与读取统一卸载到 `tokio::task::spawn_blocking`，网络抓取复用带超时的 HTTP 客户端。
pub struct LinuxIconExtractor {
    /// 默认应用图标文件路径。
    default_app_icon_path: String,
    /// 默认网址图标文件路径。
    default_web_icon_path: String,
    /// 复用连接池并设置连接/请求超时的 HTTP 客户端，用于抓取网站 favicon。
    http_client: reqwest::Client,
    /// 主题图标路径有界缓存（跨阻塞线程池共享，避免高频重复 `stat()`）。
    theme_icon_cache: Arc<Mutex<ThemeIconCache>>,
}

impl LinuxIconExtractor {
    /// 构造 Linux 图标提取器实例，初始化带超时的共享 HTTP 客户端与有界主题图标缓存。
    /// 参数：`default_app_icon_path` - 默认应用图标路径；`default_web_icon_path` - 默认网址图标路径。
    /// 返回：`LinuxIconExtractor`。
    pub fn new(default_app_icon_path: String, default_web_icon_path: String) -> Self {
        // 统一选用纯 Rust ring 后端以避免引入 aws-lc-sys（CMake/NASM），此处忽略 rustls 对无后量子支持的弃用提示。
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http_client = reqwest::Client::builder()
            .connect_timeout(FAVICON_CONNECT_TIMEOUT)
            .timeout(FAVICON_REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|e| {
                warn!("构建图标抓取 HTTP 客户端失败，回退默认客户端: {e}");
                reqwest::Client::new()
            });
        Self {
            default_app_icon_path,
            default_web_icon_path,
            http_client,
            theme_icon_cache: Arc::new(Mutex::new(ThemeIconCache::new())),
        }
    }
}

/// 从磁盘同步读取图标文件字节（仅限在 `spawn_blocking` 线程池中调用）。
/// 参数：`path` - 图标文件路径。
/// 返回：成功返回文件原始字节，失败返回 `HostApiError::IconExtractionFailed`。
fn read_image_bytes(path: &Path) -> Result<Vec<u8>, HostApiError> {
    std::fs::read(path).map_err(|e| HostApiError::IconExtractionFailed {
        request: path.display().to_string(),
        reason: e.to_string(),
    })
}

/// 在 freedesktop 常见图标主题目录中查找主题图标路径（不带缓存，调用方需在阻塞线程执行）。
/// 参数：`name` - 主题图标名（拒绝空字符串与含路径分隔符的输入，防止无效遍历）。
/// 返回：找到对应图标文件返回 `Some(PathBuf)`，否则返回 `None`。
fn resolve_theme_icon(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return None;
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
                    if p.is_file() {
                        return Some(p);
                    }
                    let p2 = base
                        .join(theme)
                        .join(size)
                        .join("mimetypes")
                        .join(format!("{name}.{ext}"));
                    if p2.is_file() {
                        return Some(p2);
                    }
                }
            }
        }
        for ext in &exts {
            let p = base.join(format!("{name}.{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// 经有界缓存解析主题图标并读取字节；若缓存路径已失效（`NotFound`）则驱逐并重探一次。
/// 参数：`name` - 主题图标名；`cache` - 共享主题图标路径缓存。
/// 返回：成功读取返回 `Ok(Some(字节))`；确认不存在返回 `Ok(None)`；非 `NotFound` 的读取错误返回 `Err`。
fn resolve_and_read_theme_icon(
    name: &str,
    cache: &Mutex<ThemeIconCache>,
) -> Result<Option<Vec<u8>>, HostApiError> {
    if name.is_empty() {
        return Ok(None);
    }

    let cached = cache.lock().get(name);
    let resolved = match cached {
        Some(hit) => hit,
        None => {
            let found = resolve_theme_icon(name);
            cache.lock().insert(name.to_string(), found.clone());
            found
        }
    };

    let Some(path) = resolved else {
        return Ok(None);
    };

    match std::fs::read(&path) {
        Ok(bytes) => {
            debug!("主题图标 {name} -> {}", path.display());
            Ok(Some(bytes))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            cache.lock().remove(name);
            let refreshed = resolve_theme_icon(name);
            cache.lock().insert(name.to_string(), refreshed.clone());
            match refreshed {
                Some(fresh_path) => {
                    debug!("主题图标重探 {name} -> {}", fresh_path.display());
                    read_image_bytes(&fresh_path).map(Some)
                }
                None => Ok(None),
            }
        }
        Err(err) => Err(HostApiError::IconExtractionFailed {
            request: path.display().to_string(),
            reason: err.to_string(),
        }),
    }
}

/// 在阻塞线程中按路径或主题图标名读取图标字节。
/// 参数：`path` - 本地文件路径或主题图标名；`cache` - 共享主题图标路径缓存。
/// 返回：图标原始字节，未找到或读取失败返回 `HostApiError::IconExtractionFailed`。
fn extract_from_path_blocking(
    path: &str,
    cache: &Mutex<ThemeIconCache>,
) -> Result<Vec<u8>, HostApiError> {
    let p = Path::new(path);
    if p.is_file() {
        return read_image_bytes(p);
    }
    if let Some(bytes) = resolve_and_read_theme_icon(path, cache)? {
        return Ok(bytes);
    }
    Err(HostApiError::IconExtractionFailed {
        request: path.to_string(),
        reason: "文件不存在且无法解析主题图标".into(),
    })
}

/// 在阻塞线程中按文件扩展名依次解析关联主题图标并读取字节。
/// 参数：`ext` - 文件扩展名（允许带前导 `.`）；`cache` - 共享主题图标路径缓存。
/// 返回：图标原始字节，未找到或读取失败返回 `HostApiError::IconExtractionFailed`。
fn extract_from_extension_blocking(
    ext: &str,
    cache: &Mutex<ThemeIconCache>,
) -> Result<Vec<u8>, HostApiError> {
    let name = ext.trim_start_matches('.');
    let mime_icon = format!("application-x-{name}");
    for candidate in [mime_icon.as_str(), "text-x-generic", "unknown"] {
        if let Some(bytes) = resolve_and_read_theme_icon(candidate, cache)? {
            return Ok(bytes);
        }
    }
    Err(HostApiError::IconExtractionFailed {
        request: ext.to_string(),
        reason: "未找到扩展名关联图标".into(),
    })
}

#[async_trait]
impl IconExtractor for LinuxIconExtractor {
    async fn extract_from_path(&self, path: &str) -> Result<ExtractedIcon, HostApiError> {
        let path_owned = path.to_string();
        let cache = Arc::clone(&self.theme_icon_cache);
        tokio::task::spawn_blocking(move || extract_from_path_blocking(&path_owned, &cache))
            .await
            .map_err(|e| HostApiError::IconExtractionFailed {
                request: path.to_string(),
                reason: format!("图标读取后台任务异常退出: {e}"),
            })?
            .map(ExtractedIcon::Encoded)
    }

    async fn extract_from_url(&self, url: &str) -> Result<ExtractedIcon, HostApiError> {
        // 简易 favicon：尝试 /favicon.ico
        let favicon = if let Ok(u) = url::Url::parse(url) {
            u.join("/favicon.ico")
                .map(|x| x.to_string())
                .unwrap_or_else(|_| url.to_string())
        } else {
            url.to_string()
        };
        let mut resp = self.http_client.get(&favicon).send().await.map_err(|e| {
            HostApiError::IconExtractionFailed {
                request: url.to_string(),
                reason: e.to_string(),
            }
        })?;
        if !resp.status().is_success() {
            return Err(HostApiError::IconExtractionFailed {
                request: url.to_string(),
                reason: format!("HTTP {}", resp.status()),
            });
        }
        if let Some(content_len) = resp.content_length()
            && content_len > MAX_FAVICON_BYTES as u64
        {
            return Err(HostApiError::IconExtractionFailed {
                request: url.to_string(),
                reason: format!("图标响应体超过上限（{content_len} > {MAX_FAVICON_BYTES} 字节）"),
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) =
            resp.chunk()
                .await
                .map_err(|e| HostApiError::IconExtractionFailed {
                    request: url.to_string(),
                    reason: e.to_string(),
                })?
        {
            if body.len().saturating_add(chunk.len()) > MAX_FAVICON_BYTES {
                return Err(HostApiError::IconExtractionFailed {
                    request: url.to_string(),
                    reason: format!("图标响应体超过上限（{MAX_FAVICON_BYTES} 字节）"),
                });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(ExtractedIcon::Encoded(body))
    }

    async fn extract_from_extension(&self, ext: &str) -> Result<ExtractedIcon, HostApiError> {
        let ext_owned = ext.to_string();
        let cache = Arc::clone(&self.theme_icon_cache);
        tokio::task::spawn_blocking(move || extract_from_extension_blocking(&ext_owned, &cache))
            .await
            .map_err(|e| HostApiError::IconExtractionFailed {
                request: ext.to_string(),
                reason: format!("扩展名图标读取后台任务异常退出: {e}"),
            })?
            .map(ExtractedIcon::Encoded)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_icon_cache_evicts_oldest_when_full() {
        let mut cache = ThemeIconCache::new();
        for i in 0..MAX_THEME_ICON_CACHE_ENTRIES {
            cache.insert(format!("icon-{i}"), None);
        }
        assert_eq!(cache.entries.len(), MAX_THEME_ICON_CACHE_ENTRIES);
        assert_eq!(cache.order.len(), MAX_THEME_ICON_CACHE_ENTRIES);

        cache.insert("icon-overflow".to_string(), Some(PathBuf::from("/a.png")));
        assert_eq!(cache.entries.len(), MAX_THEME_ICON_CACHE_ENTRIES);
        assert_eq!(cache.order.len(), MAX_THEME_ICON_CACHE_ENTRIES);
        assert_eq!(cache.get("icon-0"), None);
        assert_eq!(
            cache.get("icon-overflow"),
            Some(Some(PathBuf::from("/a.png")))
        );
    }

    #[test]
    fn theme_icon_cache_update_existing_does_not_grow_order() {
        let mut cache = ThemeIconCache::new();
        cache.insert("firefox".to_string(), None);
        cache.insert("firefox".to_string(), Some(PathBuf::from("/ff.png")));
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.order.len(), 1);
        assert_eq!(cache.get("firefox"), Some(Some(PathBuf::from("/ff.png"))));

        cache.remove("firefox");
        assert!(cache.entries.is_empty());
        assert!(cache.order.is_empty());
    }

    #[test]
    fn resolve_theme_icon_rejects_empty_and_path_like_names() {
        assert_eq!(resolve_theme_icon(""), None);
        assert_eq!(resolve_theme_icon(".."), None);
        assert_eq!(resolve_theme_icon("../secret"), None);
        assert_eq!(resolve_theme_icon("/nonexistent/absolute/icon.png"), None);
    }
}
