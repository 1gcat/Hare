use crate::core::config::setting_builders::SchemaBuilder;
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigActionDef, ConfigError, Configurable, DataActionBinding,
    DetailActionDef, SettingDefinition,
};
use hare_plugin_api::host::PluginHandle;
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::services::path::KnownPath;
use hare_plugin_api::{CachedCandidateData, DataSource, ExecutionTarget, SearchCandidate};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{debug, warn};

// ============ Chrome 书签解析相关结构 ============

/// Chrome 书签 JSON 中的节点结构
#[derive(Debug, Deserialize)]
struct ChromeBookmarkNode {
    name: Option<String>,
    url: Option<String>,
    #[serde(rename = "type")]
    node_type: String,
    children: Option<Vec<ChromeBookmarkNode>>,
}

/// Chrome 书签 JSON 根结构
#[derive(Debug, Deserialize)]
struct ChromeBookmarksRoot {
    roots: HashMap<String, ChromeBookmarkNode>,
}

// ============ 配置相关结构 ============

/// 单个书签源的配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookmarkSourceConfig {
    /// 浏览器名称
    #[serde(rename = "name", default)]
    pub name: String,
    /// 书签文件路径
    #[serde(rename = "bookmarks_path", default)]
    pub bookmarks_path: String,
    /// 是否启用
    #[serde(rename = "enabled", default = "default_enabled_true")]
    pub enabled: bool,
}

fn default_enabled_true() -> bool {
    true
}

/// 单个书签的覆盖配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookmarkOverride {
    /// 匹配 URL
    #[serde(rename = "url", default)]
    pub url: String,
    /// 是否排除
    #[serde(rename = "excluded", default)]
    pub excluded: bool,
    /// 自定义标题
    #[serde(rename = "custom_title", default)]
    pub custom_title: Option<String>,
}

/// 浏览器信息（自动检测结果）
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct BrowserInfo {
    #[serde(rename = "name")]
    pub name: String,
    #[serde(rename = "bookmarks_path")]
    pub bookmarks_path: String,
}

/// 单个书签数据
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Bookmark {
    #[serde(rename = "title")]
    pub title: String,
    #[serde(rename = "url")]
    pub url: String,
}

/// 书签数据源的强类型配置结构。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BookmarkSourceSettings {
    #[serde(rename = "sources", default)]
    pub sources: Vec<BookmarkSourceConfig>,
    #[serde(rename = "overrides", default)]
    pub overrides: Vec<BookmarkOverride>,
}

// ============ URL 规范化 ============

/// 规范化 URL 以支持宽松匹配。
/// 移除末尾的 `/`（除了 `://` 后的），转换为小写。
fn normalize_url(url: &str) -> String {
    let url = url.trim();
    let url = if url.ends_with('/') && !url.ends_with("://") {
        &url[..url.len() - 1]
    } else {
        url
    };
    url.to_lowercase()
}

// ============ BookmarkSource 实现 ============

pub struct BookmarkSource {
    core: ComponentCore,
    settings: RwLock<BookmarkSourceSettings>,
    handle: Arc<PluginHandle>,
}

impl BookmarkSource {
    pub fn new(handle: Arc<PluginHandle>) -> Self {
        BookmarkSource {
            core: ComponentCore::new(
                "bookmark-source".to_string(),
                t_key!("bookmark-source", "name").to_string(),
                t_key!("bookmark-source", "description").to_string(),
                ComponentType::DataSource,
                30,
            ),
            settings: RwLock::new(BookmarkSourceSettings::default()),
            handle,
        }
    }

    /// 从指定路径读取书签文件并解析。
    /// 若文件被占用，则复制到临时文件再读取。
    fn read_bookmarks_from_path(bookmarks_path: &str) -> Result<Vec<Bookmark>, String> {
        let path = PathBuf::from(bookmarks_path);
        if !path.exists() {
            return Err("Bookmarks file not found".to_string());
        }

        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => {
                let temp_dir = std::env::temp_dir();
                let temp_path =
                    temp_dir.join(format!("hare_bookmarks_{}.tmp", uuid::Uuid::new_v4()));

                match fs::copy(&path, &temp_path) {
                    Ok(_) => {
                        let c = fs::read_to_string(&temp_path);
                        let _ = fs::remove_file(&temp_path);
                        c.map_err(|e| format!("读取临时书签副本失败: {}", e))?
                    }
                    Err(e) => return Err(format!("读取书签失败(文件可能被占用且无法复制): {}", e)),
                }
            }
        };

        if content.trim().is_empty() {
            return Ok(Vec::new());
        }

        let root: ChromeBookmarksRoot = match serde_json::from_str(&content) {
            Ok(r) => r,
            Err(e) => return Err(format!("Failed to parse bookmarks: {}", e)),
        };

        let mut bookmarks = Vec::new();
        for (_, node) in root.roots {
            Self::traverse_bookmark_node(&node, &mut bookmarks);
        }
        Ok(bookmarks)
    }

    /// 递归遍历书签树，提取所有 URL 节点
    fn traverse_bookmark_node(node: &ChromeBookmarkNode, list: &mut Vec<Bookmark>) {
        if node.node_type == "url" {
            if let (Some(title), Some(url)) = (&node.name, &node.url) {
                list.push(Bookmark {
                    title: title.clone(),
                    url: url.clone(),
                });
            }
        } else if let Some(children) = &node.children {
            for child in children {
                Self::traverse_bookmark_node(child, list);
            }
        }
    }

    /// 扫描单个用户配置目录下的 Chromium 配置文件并收集 `Bookmarks` 文件。
    ///
    /// 参数：`browsers` - 检测结果集合；`seen_paths` - 书签文件路径去重集合；
    ///       `browser_name` - 展示给用户的浏览器名称；`user_data_path` - 包含各 profile 子目录的数据根路径。
    fn collect_profiles_from_user_data(
        browsers: &mut Vec<BrowserInfo>,
        seen_paths: &mut HashSet<PathBuf>,
        browser_name: &str,
        user_data_path: &Path,
    ) {
        let Ok(entries) = fs::read_dir(user_data_path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let bookmarks = path.join("Bookmarks");
            if bookmarks.is_file() && seen_paths.insert(bookmarks.clone()) {
                let profile_name = entry.file_name().to_string_lossy().to_string();
                let display_name = format!("{} ({})", browser_name, profile_name);
                browsers.push(BrowserInfo {
                    name: display_name,
                    bookmarks_path: bookmarks.to_string_lossy().to_string(),
                });
            }
        }
    }

    /// 扫描浏览器数据根目录下深度 1 与深度 2 的 Chromium 书签文件。
    ///
    /// 参数：`browsers` - 检测结果集合；`seen_paths` - 路径去重集合；`base_path` - 由宿主解析的平台根目录；
    ///       `allow_direct_profile` - 为 `true` 时同时探测 `<Browser>/<Profile>/Bookmarks`（Linux `~/.config` 布局）。
    fn scan_browser_root(
        browsers: &mut Vec<BrowserInfo>,
        seen_paths: &mut HashSet<PathBuf>,
        base_path: &Path,
        allow_direct_profile: bool,
    ) {
        let Ok(entries) = fs::read_dir(base_path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();

            // Depth 1: <base>/<Browser>/User Data 或 Linux <base>/<Browser>/<Profile>
            let user_data = path.join("User Data");
            if user_data.is_dir() {
                Self::collect_profiles_from_user_data(browsers, seen_paths, &name, &user_data);
            } else if allow_direct_profile {
                Self::collect_profiles_from_user_data(browsers, seen_paths, &name, &path);
            }

            // Depth 2: <base>/<Vendor>/<Browser>/User Data 或 Linux <base>/<Vendor>/<Browser>/<Profile>
            if let Ok(sub_entries) = fs::read_dir(&path) {
                for sub_entry in sub_entries.flatten() {
                    let sub_path = sub_entry.path();
                    if !sub_path.is_dir() {
                        continue;
                    }
                    let sub_name = sub_entry.file_name().to_string_lossy().to_string();
                    let full_name = format!("{} {}", name, sub_name);
                    let sub_user_data = sub_path.join("User Data");
                    if sub_user_data.is_dir() {
                        Self::collect_profiles_from_user_data(
                            browsers,
                            seen_paths,
                            &full_name,
                            &sub_user_data,
                        );
                    } else if allow_direct_profile {
                        Self::collect_profiles_from_user_data(
                            browsers, seen_paths, &full_name, &sub_path,
                        );
                    }
                }
            }
        }
    }

    /// 经由 `PluginHandle` 解析平台浏览器根目录并扫描已安装的浏览器书签路径。
    ///
    /// 参数：`handle` - 当前数据源持有的插件服务句柄。
    /// 返回：去重后的浏览器书签源列表（解析失败的目录跳过，不中断其余目录扫描）。
    fn detect_installed_browsers_with(handle: &PluginHandle) -> Vec<BrowserInfo> {
        let mut browsers = Vec::new();
        let mut seen_paths = HashSet::new();

        if let Ok(local_app_data) = handle.resolve_path(KnownPath::UserAppDataLocal) {
            let trimmed = local_app_data.trim();
            if !trimmed.is_empty() {
                Self::scan_browser_root(&mut browsers, &mut seen_paths, Path::new(trimmed), false);
            }
        }

        #[cfg(target_os = "linux")]
        if let Ok(roaming_config) = handle.resolve_path(KnownPath::UserAppDataRoaming) {
            let trimmed = roaming_config.trim();
            if !trimmed.is_empty() {
                Self::scan_browser_root(&mut browsers, &mut seen_paths, Path::new(trimmed), true);
            }
        }

        browsers
    }

    /// 自动检测系统已安装的浏览器书签路径（经 `PluginHandle` 解析用户应用数据目录）。
    pub fn detect_installed_browsers(&self) -> Vec<BrowserInfo> {
        Self::detect_installed_browsers_with(&self.handle)
    }
}

#[async_trait]
impl Configurable for BookmarkSource {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::array(
                "sources",
                t_key!("bookmark-source", "fields.sources.label"),
                t_key!("bookmark-source", "fields.sources.desc"),
            )
            .note(t_key!("bookmark-source", "fields.sources.note"))
            .group(t_key!("bookmark-source", "groups.bookmarkSource"))
            .data_action(DataActionBinding {
                action: "detect_browsers".into(),
                component: None,
                label_field: "name".into(),
                label_field_label: t_key!("bookmark-source", "fields.name.label").into(),
                value_field: "sources".into(),
                merge_key: Some("bookmarks_path".into()),
                field_mapping: vec![],
            })
            .detail_action(DetailActionDef {
                action: "read_bookmarks".to_string(),
                param_field: "bookmarks_path".to_string(),
                param_key: "bookmarks_path".to_string(),
                preview_item_key: "url".to_string(),
                preview_item_label: "title".to_string(),
                target_field: "overrides".to_string(),
                target_match_key: "url".to_string(),
            })
            .object_items(vec![
                SchemaBuilder::text(
                    "name",
                    t_key!("bookmark-source", "fields.name.label"),
                    t_key!("bookmark-source", "fields.name.desc"),
                )
                .default("")
                .editable(false)
                .build_field(),
                SchemaBuilder::path(
                    "bookmarks_path",
                    t_key!("bookmark-source", "fields.bookmarks_path.label"),
                    t_key!("bookmark-source", "fields.bookmarks_path.desc"),
                )
                .note(t_key!("bookmark-source", "fields.bookmarks_path.note"))
                .file()
                .default("")
                .editable(false)
                .build_field(),
                SchemaBuilder::boolean(
                    "enabled",
                    t_key!("bookmark-source", "fields.enabled.label"),
                    t_key!("bookmark-source", "fields.enabled.desc"),
                )
                .default(true)
                .build_field(),
            ])
            .master_detail_ui()
            .default(serde_json::json!([]))
            .build(),
            SchemaBuilder::array(
                "overrides",
                t_key!("bookmark-source", "fields.overrides.label"),
                t_key!("bookmark-source", "fields.overrides.desc"),
            )
            .note(t_key!("bookmark-source", "fields.overrides.note"))
            .group(t_key!("bookmark-source", "groups.bookmarkSource"))
            .order(2)
            .visible(false)
            .object_items(vec![
                SchemaBuilder::text(
                    "url",
                    t_key!("bookmark-source", "fields.url.label"),
                    t_key!("bookmark-source", "fields.url.desc"),
                )
                .note(t_key!("bookmark-source", "fields.url.note"))
                .default("")
                .editable(false)
                .build_field(),
                SchemaBuilder::boolean(
                    "excluded",
                    t_key!("bookmark-source", "fields.excluded.label"),
                    t_key!("bookmark-source", "fields.excluded.desc"),
                )
                .default(false)
                .build_field(),
                SchemaBuilder::text(
                    "custom_title",
                    t_key!("bookmark-source", "fields.custom_title.label"),
                    t_key!("bookmark-source", "fields.custom_title.desc"),
                )
                .default("")
                .build_field(),
            ])
            .table_ui()
            .default(serde_json::json!([]))
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: BookmarkSourceSettings = serde_json::from_value(settings).unwrap_or_default();
        *self.settings.write() = parsed;
        Ok(())
    }

    fn config_actions(&self) -> Vec<ConfigActionDef> {
        vec![
            ConfigActionDef {
                action: "detect_browsers".to_string(),
                label: t_key!("bookmark-source", "actions.detectBrowsers.label").to_string(),
                description: t_key!("bookmark-source", "actions.detectBrowsers.desc").to_string(),
            },
            ConfigActionDef {
                action: "read_bookmarks".to_string(),
                label: t_key!("bookmark-source", "actions.readBookmarks.label").to_string(),
                description: t_key!("bookmark-source", "actions.readBookmarks.desc").to_string(),
            },
        ]
    }

    async fn execute_config_action(
        &self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match action {
            "detect_browsers" => {
                // 检测结果是 BrowserInfo；下发形状复用配置项自身类型（enabled 新检测默认关闭）。
                let handle = Arc::clone(&self.handle);
                let detected = crate::runtime::spawn_blocking(move || {
                    Self::detect_installed_browsers_with(&handle)
                })
                .await
                .map_err(|error| format!("检测已安装浏览器任务异常: {error}"))?;
                let sources: Vec<BookmarkSourceConfig> = detected
                    .into_iter()
                    .map(|browser| BookmarkSourceConfig {
                        name: browser.name,
                        bookmarks_path: browser.bookmarks_path,
                        enabled: false,
                    })
                    .collect();
                Ok(serde_json::json!({ "sources": sources }))
            }
            "read_bookmarks" => {
                let path = params
                    .get("bookmarks_path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "缺少参数 bookmarks_path".to_string())?
                    .to_string();
                let bookmarks =
                    crate::runtime::spawn_blocking(move || Self::read_bookmarks_from_path(&path))
                        .await
                        .map_err(|error| format!("读取书签任务异常: {error}"))??;
                serde_json::to_value(bookmarks).map_err(|e| e.to_string())
            }
            _ => Err(format!("Unknown config action: {}", action)),
        }
    }
}

impl BookmarkSource {
    /// 在阻塞线程池中读取已启用书签源、应用覆盖规则并构建候选项快照。
    ///
    /// 参数：`sources` - 书签源配置快照；`overrides` - 书签覆盖规则快照。
    /// 返回：构建完成的 `CachedCandidateData`。
    fn load_bookmark_candidates(
        sources: Vec<BookmarkSourceConfig>,
        overrides: Vec<BookmarkOverride>,
    ) -> CachedCandidateData {
        let mut result = CachedCandidateData::new();

        let override_map: HashMap<String, &BookmarkOverride> = overrides
            .iter()
            .map(|o| (normalize_url(&o.url), o))
            .collect();

        for source in sources.iter().filter(|src| src.enabled) {
            match Self::read_bookmarks_from_path(&source.bookmarks_path) {
                Ok(bookmark_list) => {
                    debug!("从 {} 加载了 {} 个书签", source.name, bookmark_list.len());
                    for bookmark in bookmark_list {
                        if bookmark.title.trim().is_empty() || bookmark.url.trim().is_empty() {
                            continue;
                        }

                        let normalized_url = normalize_url(&bookmark.url);
                        let (title, url) =
                            if let Some(override_config) = override_map.get(&normalized_url) {
                                if override_config.excluded {
                                    continue;
                                }
                                let title = override_config
                                    .custom_title
                                    .as_ref()
                                    .filter(|t| !t.trim().is_empty())
                                    .cloned()
                                    .unwrap_or_else(|| bookmark.title.clone());
                                (title, bookmark.url)
                            } else {
                                (bookmark.title.clone(), bookmark.url)
                            };

                        let candidate = SearchCandidate {
                            id: 0,
                            name: title,
                            icon: IconRequest::Url(url.clone()),
                            target: ExecutionTarget::Url(url),
                            keywords: Vec::new(),
                            bias: 0.0,
                            trigger_keywords: Vec::new(),
                        };

                        result.add_candidate(candidate);
                    }
                }
                Err(e) => {
                    warn!("读取书签失败 ({}): {}", source.name, e);
                }
            }
        }

        result
    }
}

#[async_trait]
impl DataSource for BookmarkSource {
    async fn fetch_candidates(&self) -> CachedCandidateData {
        // Clone data and release the lock guard before offloading blocking I/O.
        let (sources, overrides) = {
            let s = self.settings.read();
            (s.sources.clone(), s.overrides.clone())
        };

        if !sources.iter().any(|src| src.enabled) {
            return CachedCandidateData::new();
        }

        match crate::runtime::spawn_blocking(move || {
            Self::load_bookmark_candidates(sources, overrides)
        })
        .await
        {
            Ok(data) => data,
            Err(e) => {
                warn!("书签数据源后台读取任务异常终止: {e}");
                CachedCandidateData::new()
            }
        }
    }
}

use crate::plugin_framework::builtin_registry::{DataSourceEntry, InventoryContext};

pub(crate) fn build_bookmark_source(
    ctx: &InventoryContext,
) -> (Arc<dyn Configurable>, Arc<dyn DataSource>) {
    let handle = ctx.get_handle("bookmark-source");
    let source: Arc<dyn DataSource> = Arc::new(BookmarkSource::new(handle));
    let configurable: Arc<dyn Configurable> = source.clone();
    (configurable, source)
}

::inventory::submit! {
    DataSourceEntry {
        component_id: "bookmark-source",
        handle_key: "bookmark-source",
        priority: 30,
        factory: build_bookmark_source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdk::{HostApi, PluginSdkConfig};
    use hare_plugin_api::HostApiError;
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::{
        StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
    };
    use hare_plugin_api::services::path::PathResolver;
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::storage::storage_service::StorageService;
    use hare_plugin_api::services::timer::TokioTimerManager;

    /// 测试桩：将 `UserAppDataLocal` / `UserAppDataRoaming` 映射到临时目录。
    struct MockBrowserPathResolver {
        local_app_data: PathBuf,
        roaming_app_data: PathBuf,
    }

    impl PathResolver for MockBrowserPathResolver {
        fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError> {
            match path {
                KnownPath::UserAppDataLocal => {
                    Ok(self.local_app_data.to_string_lossy().into_owned())
                }
                KnownPath::UserAppDataRoaming => {
                    Ok(self.roaming_app_data.to_string_lossy().into_owned())
                }
                _ => Ok(String::new()),
            }
        }
    }

    #[tokio::test]
    async fn detect_installed_browsers_uses_plugin_handle_known_path() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let local_root = temp.path().join("local");
        let roaming_root = temp.path().join("roaming");

        let chrome_profile = local_root.join("Google/Chrome/User Data/Default");
        std::fs::create_dir_all(&chrome_profile).unwrap();
        std::fs::write(chrome_profile.join("Bookmarks"), "{}").unwrap();

        #[cfg(target_os = "linux")]
        {
            let linux_chrome = roaming_root.join("google-chrome/Default");
            std::fs::create_dir_all(&linux_chrome).unwrap();
            std::fs::write(linux_chrome.join("Bookmarks"), "{}").unwrap();
        }

        let mut platform = mock_platform_services();
        platform.path_resolver = Arc::new(MockBrowserPathResolver {
            local_app_data: local_root,
            roaming_app_data: roaming_root,
        });
        platform.theme_provider = Arc::new(StubThemeProvider);
        let storage: Arc<dyn StorageService> = Arc::new(StubStorageService);
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(storage)
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build HostApi"),
        );
        let handle = host_api.register("bookmark-source", PluginSdkConfig::default());
        let source = BookmarkSource::new(handle);

        let detected = source.detect_installed_browsers();
        assert!(
            detected.iter().any(|b| b.name == "Google Chrome (Default)"),
            "应通过 KnownPath::UserAppDataLocal 检测到浏览器: {detected:?}"
        );

        let action_res = source
            .execute_config_action("detect_browsers", &serde_json::Value::Null)
            .await
            .expect("detect_browsers config action should succeed");
        let sources = action_res["sources"].as_array().unwrap();
        assert!(
            sources
                .iter()
                .any(|s| s["name"] == "Google Chrome (Default)")
        );

        // 验证 fetch_candidates 与 read_bookmarks 在阻塞线程池中正确解析书签并应用覆盖规则
        let bookmarks_file = temp.path().join("sample_bookmarks.json");
        std::fs::write(
            &bookmarks_file,
            serde_json::json!({
                "roots": {
                    "bookmark_bar": {
                        "type": "folder",
                        "name": "Bar",
                        "children": [
                            { "type": "url", "name": "Rust", "url": "https://www.rust-lang.org/" },
                            { "type": "url", "name": "Excluded", "url": "https://example.com/skip" }
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let read_res = source
            .execute_config_action(
                "read_bookmarks",
                &serde_json::json!({ "bookmarks_path": bookmarks_file.to_string_lossy() }),
            )
            .await
            .expect("read_bookmarks should succeed");
        assert_eq!(read_res.as_array().unwrap().len(), 2);

        source
            .apply_settings(serde_json::json!({
                "sources": [{
                    "name": "Sample",
                    "bookmarks_path": bookmarks_file.to_string_lossy(),
                    "enabled": true
                }],
                "overrides": [
                    { "url": "https://www.rust-lang.org", "excluded": false, "custom_title": "Rust Lang" },
                    { "url": "https://example.com/skip/", "excluded": true, "custom_title": null }
                ]
            }))
            .await
            .expect("apply settings");

        let candidates = source.fetch_candidates().await;
        let names: Vec<&str> = candidates
            .get_candidates()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["Rust Lang"]);

        host_api.unregister("bookmark-source");
    }
}
