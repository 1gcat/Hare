use async_trait::async_trait;
use freedesktop_desktop_entry::{DesktopEntry, Iter as DesktopIter, default_paths};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::services::app::{AppEnumerator, AppInfo};
use std::collections::HashSet;
use tracing::{debug, warn};

/// 通过 XDG .desktop 文件枚举已安装应用。
pub struct LinuxAppEnumerator;

impl Default for LinuxAppEnumerator {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxAppEnumerator {
    pub fn new() -> Self {
        Self
    }
}

/// 在阻塞线程池中同步扫描并解析标准 XDG `.desktop` 目录下的应用条目。
/// 参数：无。
/// 返回：去重后的可见应用信息列表。
fn enumerate_apps_blocking() -> Vec<AppInfo> {
    let mut apps = Vec::new();
    let mut seen = HashSet::new();
    let locales = freedesktop_desktop_entry::get_languages_from_env();

    for path in DesktopIter::new(default_paths()) {
        let Ok(entry) = DesktopEntry::from_path(path, Some(locales.as_slice())) else {
            continue;
        };
        if entry.no_display() || entry.hidden() {
            continue;
        }
        if entry.type_() != Some("Application") {
            continue;
        }
        let id = entry.id().to_string();
        if !seen.insert(id.clone()) {
            continue;
        }
        let name = entry
            .name(&locales)
            .map(|s| s.into_owned())
            .unwrap_or_else(|| id.clone());
        let icon = entry.icon().unwrap_or_default().to_string();
        let icon_req = IconRequest::Path(icon);
        let exec = entry.exec().unwrap_or_default().to_string();
        let mut keywords = Vec::new();
        if let Some(kw) = entry.keywords(&locales) {
            keywords.extend(kw.into_iter().map(|s| s.into_owned()));
        }
        if !exec.is_empty() {
            keywords.push(exec.clone());
        }
        let fallback_path = (!exec.is_empty()).then_some(exec);
        apps.push(AppInfo {
            app_id: id,
            display_name: name,
            icon: icon_req,
            install_path: entry.path().map(|s| s.to_string()).or(fallback_path),
            search_keywords: keywords,
        });
    }
    debug!("Linux 枚举到 {} 个应用", apps.len());
    apps
}

#[async_trait]
impl AppEnumerator for LinuxAppEnumerator {
    async fn enumerate_apps(&self) -> Vec<AppInfo> {
        match tokio::task::spawn_blocking(enumerate_apps_blocking).await {
            Ok(apps) => apps,
            Err(err) => {
                warn!("Linux 枚举应用后台任务异常退出: {err}");
                Vec::new()
            }
        }
    }
}
