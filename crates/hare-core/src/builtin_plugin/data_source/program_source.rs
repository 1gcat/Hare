use crate::core::config::setting_builders::SchemaBuilder;
use async_trait::async_trait;
use globset::GlobSetBuilder;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, PrimitiveType, SettingDefinition,
};
use hare_plugin_api::host::PluginHandle;
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::services::path::path_resolver::KnownPath;
use hare_plugin_api::{CachedCandidateData, DataSource, ExecutionTarget, SearchCandidate};
use parking_lot::RwLock;
use regex::RegexSet;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tracing::{debug, warn};
use walkdir::WalkDir;

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, Default)]
enum SymlinkMode {
    #[default]
    ExplicitOnly,
    Auto,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
struct DirectoryConfig {
    #[serde(rename = "root_path", default)]
    root_path: String,
    #[serde(rename = "max_depth", default = "default_max_depth")]
    max_depth: u32,
    #[serde(rename = "pattern", default)]
    pattern: Vec<String>,
    #[serde(rename = "pattern_type", default)]
    pattern_type: String,
    #[serde(rename = "excluded_keywords", default)]
    excluded_keywords: Vec<String>,
    #[serde(rename = "forbidden_paths", default)]
    forbidden_paths: Vec<String>,
    #[serde(rename = "symlink_mode", default)]
    symlink_mode: SymlinkMode,
}

fn default_max_depth() -> u32 {
    3
}

/// 程序数据源的强类型配置结构。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ProgramSourceSettings {
    #[serde(rename = "directories", default)]
    directories: Vec<DirectoryConfig>,
}

struct PathChecker {
    glob: Option<globset::GlobSet>,
    regex: Option<RegexSet>,
    excluded_keys: Vec<String>,
    is_glob: bool,
}

impl PathChecker {
    fn new(
        patterns: &[String],
        pattern_type: &str,
        excluded_keys: &[String],
    ) -> Result<PathChecker, String> {
        let excluded_keys = excluded_keys
            .iter()
            .filter(|item| !item.is_empty())
            .map(|item| item.to_lowercase())
            .collect();

        match pattern_type {
            "Wildcard" => {
                let mut builder = GlobSetBuilder::new();
                for pattern in patterns {
                    match globset::Glob::new(pattern) {
                        Ok(glob) => {
                            builder.add(glob);
                        }
                        Err(e) => {
                            warn!("添加通配符失败: {}", e);
                            return Err(format!("添加通配符失败：{:?}", e.to_string()));
                        }
                    }
                }

                match builder.build() {
                    Ok(globset) => Ok(PathChecker {
                        glob: Some(globset),
                        regex: None,
                        excluded_keys,
                        is_glob: true,
                    }),
                    Err(e) => {
                        warn!("编译通配符检查器失败: {}", e);
                        Err(format!("编译通配符检查器失败：{:?}", e.to_string()))
                    }
                }
            }
            "Regex" => match RegexSet::new(patterns) {
                Ok(regex) => Ok(PathChecker {
                    glob: None,
                    regex: Some(regex),
                    excluded_keys,
                    is_glob: false,
                }),
                Err(e) => {
                    warn!("编译正则表达式失败: {}", e);
                    Err(format!("编译正则表达式失败：{:?}", e.to_string()))
                }
            },
            _ => Err(format!("无当前该匹配项：{}", pattern_type)),
        }
    }

    /// 检查已小写化的文件名是否包含任意屏蔽关键字。
    ///
    /// 参数：`file_name_lower` - 已转小写的文件名。
    /// 返回：命中任一屏蔽词返回 `true`，否则返回 `false`。
    fn is_excluded(&self, file_name_lower: &str) -> bool {
        self.excluded_keys
            .iter()
            .any(|item| file_name_lower.contains(item))
    }

    /// 检查已小写化的文件名是否匹配配置的通配符或正则表达式集合。
    ///
    /// 参数：`file_name_lower` - 已转小写的文件名。
    /// 返回：匹配返回 `true`，否则返回 `false`。
    fn matches_pattern(&self, file_name_lower: &str) -> bool {
        if self.is_glob {
            if let Some(ref glob_set) = self.glob {
                return glob_set.is_match(file_name_lower);
            }
        } else if let Some(ref regex_set) = self.regex {
            return regex_set.is_match(file_name_lower);
        }
        false
    }
}

/// 按扩展名归类扫描到的文件的执行目标。
///
/// 快捷方式与可执行文件（lnk / exe / url）都是磁盘上的路径，一律按路径类目标处理：
/// 目录规则、打开所在文件夹、路径归一化比较等路径语义只对路径类目标生效；
/// URL 目标仅承载真正的网络地址（书签与网址数据源）。其余扩展名按文件目标处理。
/// 参数：path - 扫描到的文件路径（扩展名大小写不敏感）。
/// 返回：对应的执行目标（Path 或 File）。
fn target_for_path(path: &Path) -> ExecutionTarget {
    let is_shortcut_or_executable = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            ["lnk", "exe", "url"]
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
        .unwrap_or(false);
    if is_shortcut_or_executable {
        ExecutionTarget::Path(path.to_string_lossy().to_string())
    } else {
        ExecutionTarget::File(path.to_string_lossy().to_string())
    }
}

pub struct ProgramSource {
    core: ComponentCore,
    settings: RwLock<ProgramSourceSettings>,
    handle: Arc<PluginHandle>,
}

impl ProgramSource {
    pub fn new(handle: Arc<PluginHandle>) -> Self {
        ProgramSource {
            core: ComponentCore::new(
                "program-source".to_string(),
                t_key!("program-source", "name").to_string(),
                t_key!("program-source", "description").to_string(),
                ComponentType::DataSource,
                0,
            ),
            settings: RwLock::new(ProgramSourceSettings::default()),
            handle,
        }
    }

    fn parse_directory_configs(&self) -> Vec<DirectoryConfig> {
        self.settings.read().directories.clone()
    }
}

/// 判断路径是否落入任一非空禁止目录前缀。
///
/// 参数：`path` - 待检查路径；`forbidden_paths` - 禁止遍历的路径前缀列表。
/// 返回：命中禁止前缀返回 `true`，否则返回 `false`。
fn is_forbidden_path(path: &Path, forbidden_paths: &[String]) -> bool {
    forbidden_paths
        .iter()
        .filter(|forbidden| !forbidden.is_empty())
        .any(|forbidden| path.starts_with(Path::new(forbidden)))
}

/// 判断目录项是否应按符号链接处理（`Auto` 模式直接复用 `DirEntry::path_is_symlink` 避免额外系统调用）。
///
/// 参数：`entry` - `WalkDir` 遍历项；`file_name` - 文件名；`symlink_mode` - 符号链接策略。
/// 返回：需要作为符号链接处理返回 `true`。
fn should_process_symlink(
    entry: &walkdir::DirEntry,
    file_name: &str,
    symlink_mode: &SymlinkMode,
) -> bool {
    let is_explicit_symlink = file_name.ends_with(".symlink");
    match symlink_mode {
        SymlinkMode::ExplicitOnly => is_explicit_symlink,
        SymlinkMode::Auto => is_explicit_symlink || entry.path_is_symlink(),
    }
}

/// 判断遍历到的目录项是否为待收录目标文件（单次小写化完成排除词与模式判定，直接复用 `entry.file_type()` 避免额外 `stat`）。
///
/// 参数：`entry` - `WalkDir` 遍历项；`checker` - 路径匹配器；`symlink_mode` - 符号链接处理模式。
/// 返回：符合匹配规则且未命中屏蔽词时返回 `true`。
fn is_target_file(
    entry: &walkdir::DirEntry,
    checker: &PathChecker,
    symlink_mode: &SymlinkMode,
) -> bool {
    let Some(file_name) = entry.file_name().to_str() else {
        warn!("无法获取文件名: {:?}", entry.path());
        return false;
    };

    let file_name_lower = file_name.to_lowercase();
    if checker.is_excluded(&file_name_lower) {
        debug!("文件名包含屏蔽字，跳过: {:?}", entry.path());
        return false;
    }

    let is_symlink = should_process_symlink(entry, file_name, symlink_mode);
    if is_symlink && matches!(symlink_mode, SymlinkMode::Auto) {
        return true;
    }

    if !checker.matches_pattern(&file_name_lower) {
        return false;
    }

    is_symlink || entry.file_type().is_file()
}

/// 递归遍历单个配置目录并收集命中的目标文件路径（仅对根路径检查一次存在性，子项复用 `DirEntry` 元数据）。
///
/// 参数：`dir` - 根目录；`depth` - 最大遍历深度；`checker` - 路径检查器；
///       `symlink_mode` - 符号链接模式；`forbidden_paths` - 禁止遍历目录前缀列表。
/// 返回：符合条件的文件路径集合。
fn recursive_visit_dir(
    dir: &Path,
    depth: usize,
    checker: &PathChecker,
    symlink_mode: &SymlinkMode,
    forbidden_paths: &[String],
) -> Vec<std::path::PathBuf> {
    if is_forbidden_path(dir, forbidden_paths) || !dir.exists() {
        return Vec::new();
    }

    WalkDir::new(dir)
        .max_depth(depth)
        .follow_links(true)
        .into_iter()
        .filter_entry(|e| !is_forbidden_path(e.path(), forbidden_paths))
        .filter_map(|entry_result| match entry_result {
            Ok(entry) => Some(entry),
            Err(e) => {
                debug!("Error reading directory entry: {}", e);
                None
            }
        })
        .filter(|entry| is_target_file(entry, checker, symlink_mode))
        .map(walkdir::DirEntry::into_path)
        .collect()
}

/// 在阻塞线程池中执行全部配置目录遍历与本地化名称解析，构造程序候选项集合。
///
/// 参数：`directory_configs` - 已快照的目录扫描配置列表；`handle` - 宿主插件服务句柄。
/// 返回：采集得到的 `CachedCandidateData`。
fn scan_program_candidates(
    directory_configs: Vec<DirectoryConfig>,
    handle: &PluginHandle,
) -> CachedCandidateData {
    let mut result = CachedCandidateData::new();

    for directory in directory_configs {
        let checker = match PathChecker::new(
            &directory.pattern,
            &directory.pattern_type,
            &directory.excluded_keywords,
        ) {
            Ok(c) => c,
            Err(message) => {
                warn!("创建路径检查器失败: {}", message);
                continue;
            }
        };

        let paths = recursive_visit_dir(
            Path::new(&directory.root_path),
            directory.max_depth as usize,
            &checker,
            &directory.symlink_mode,
            &directory.forbidden_paths,
        );

        debug!(
            "成功扫描目录: {}, 找到 {} 个程序",
            directory.root_path,
            paths.len()
        );

        let mut grouped_paths: HashMap<std::path::PathBuf, Vec<std::path::PathBuf>> =
            HashMap::new();
        for path in paths {
            if let Some(parent) = path.parent() {
                grouped_paths
                    .entry(parent.to_path_buf())
                    .or_default()
                    .push(path);
            }
        }

        for (dir_path, files_in_dir) in grouped_paths {
            let localized_names = handle.parse_localized_names_from_dir(&dir_path);

            for actual_path in files_in_dir {
                let actual_path_str = actual_path.to_string_lossy().to_string();

                // 从实际的路径中提取文件名与显示名
                // 这里为什么把链接与真实的文件都放在一起处理？
                // 因为链接的文件名通常更具有可读性，且用户更习惯于看到链接的名字而非实际文件的名字
                // 而且很有可能这个链接是用户自己创建名字，用于当成别名来处理
                let file_name_lower = actual_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default();

                let show_name = actual_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(String::from)
                    .unwrap_or_default();

                let target = target_for_path(&actual_path);

                let localized_name = localized_names.get(&file_name_lower);

                // 本地化名（desktop.ini 把 "Task Manager" 译成「任务管理器」）用作展示名；
                // 原始文件名仍是用户可见的叫法，转小写后一并作为关键词，保证中英文两种名称都能检索到。
                let (final_show_name, keywords) = match localized_name {
                    Some(name) if !show_name.is_empty() && name != &show_name => {
                        (name.clone(), vec![show_name.to_lowercase()])
                    }
                    Some(name) => (name.clone(), Vec::new()),
                    None => (show_name, Vec::new()),
                };

                let icon = IconRequest::Path(actual_path_str);

                let candidate = SearchCandidate {
                    id: 0, // 这个值由 CachedCandidateData 负责分配
                    name: final_show_name,
                    icon,
                    target,
                    // 原始文件名关键词；其余关键词由 KeywordOptimizer 从展示名派生
                    keywords,
                    bias: 0.0,
                    trigger_keywords: Vec::new(),
                };

                result.add_candidate(candidate);
            }
        }
    }

    result
}

#[async_trait]
impl Configurable for ProgramSource {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        // 通过 PathResolver 动态解析用户目录路径
        let common_start_menu = self
            .handle
            .resolve_path(KnownPath::CommonStartMenu)
            .unwrap_or_else(|e| {
                warn!("解析公共开始菜单路径失败: {}", e);
                "C:\\ProgramData\\Microsoft\\Windows\\Start Menu".to_string()
            });
        let user_start_menu = self
            .handle
            .resolve_path(KnownPath::UserStartMenu)
            .unwrap_or_else(|e| {
                warn!("解析用户开始菜单路径失败: {}", e);
                String::new()
            });
        let user_desktop = self
            .handle
            .resolve_path(KnownPath::UserDesktop)
            .unwrap_or_else(|e| {
                warn!("解析用户桌面路径失败: {}", e);
                String::new()
            });
        let common_desktop = self
            .handle
            .resolve_path(KnownPath::CommonDesktop)
            .unwrap_or_else(|e| {
                warn!("解析公共桌面路径失败: {}", e);
                "C:\\Users\\Public\\Desktop".to_string()
            });

        vec![
            SchemaBuilder::array(
                "directories",
                t_key!("program-source", "fields.directories.label"),
                t_key!("program-source", "fields.directories.desc"),
            )
            .note(t_key!("program-source", "fields.directories.note"))
            .group(t_key!("program-source", "groups.directoryScan"))
            .order(1)
            .object_items(vec![
                SchemaBuilder::path(
                    "root_path",
                    t_key!("program-source", "fields.root_path.label"),
                    t_key!("program-source", "fields.root_path.desc"),
                )
                .note(t_key!("program-source", "fields.root_path.note"))
                .directory()
                .default("")
                .build_field(),
                SchemaBuilder::integer(
                    "max_depth",
                    t_key!("program-source", "fields.max_depth.label"),
                    t_key!("program-source", "fields.max_depth.desc"),
                )
                .note(t_key!("program-source", "fields.max_depth.note"))
                .default(3.0)
                .min(1.0)
                .max(10.0)
                .step(1.0)
                .build_field(),
                SchemaBuilder::array(
                    "pattern",
                    t_key!("program-source", "fields.pattern.label"),
                    t_key!("program-source", "fields.pattern.desc"),
                )
                .note(t_key!("program-source", "fields.pattern.note"))
                .primitive_item(PrimitiveType::Text)
                .tags_ui()
                .min_items(0)
                .default(serde_json::json!(["*.exe", "*.lnk", "*.url"]))
                .build_field(),
                SchemaBuilder::select(
                    "pattern_type",
                    t_key!("program-source", "fields.pattern_type.label"),
                    t_key!("program-source", "fields.pattern_type.desc"),
                )
                .note(t_key!("program-source", "fields.pattern_type.note"))
                .options(&["Wildcard", "Regex"])
                .default("Wildcard")
                .build_field(),
                SchemaBuilder::array(
                    "excluded_keywords",
                    t_key!("program-source", "fields.excluded_keywords.label"),
                    t_key!("program-source", "fields.excluded_keywords.desc"),
                )
                .note(t_key!("program-source", "fields.excluded_keywords.note"))
                .primitive_item(PrimitiveType::Text)
                .tags_ui()
                .min_items(0)
                .default(serde_json::json!(["uninstall", "帮助", "help", "卸载"]))
                .build_field(),
                SchemaBuilder::array(
                    "forbidden_paths",
                    t_key!("program-source", "fields.forbidden_paths.label"),
                    t_key!("program-source", "fields.forbidden_paths.desc"),
                )
                .note(t_key!("program-source", "fields.forbidden_paths.note"))
                .primitive_item(PrimitiveType::Text)
                .tags_ui()
                .min_items(0)
                .default(serde_json::json!([]))
                .build_field(),
                SchemaBuilder::select(
                    "symlink_mode",
                    t_key!("program-source", "fields.symlink_mode.label"),
                    t_key!("program-source", "fields.symlink_mode.desc"),
                )
                .note(t_key!("program-source", "fields.symlink_mode.note"))
                .options(&["ExplicitOnly", "Auto"])
                .default("ExplicitOnly")
                .build_field(),
            ])
            .min_items(0)
            .master_detail_ui()
            .drop_item("root_path", Some("pattern"))
            .default(serde_json::json!([
                {
                    "root_path": common_start_menu,
                    "max_depth": 5,
                    "pattern": ["*.exe", "*.lnk", "*.url"],
                    "pattern_type": "Wildcard",
                    "excluded_keywords": ["uninstall", "帮助", "help", "卸载", "hare-core"],
                    "forbidden_paths": [],
                    "symlink_mode": "ExplicitOnly"
                },
                {
                    "root_path": user_start_menu,
                    "max_depth": 5,
                    "pattern": ["*.exe", "*.lnk", "*.url"],
                    "pattern_type": "Wildcard",
                    "excluded_keywords": ["uninstall", "帮助", "help", "卸载", "hare-core"],
                    "forbidden_paths": [],
                    "symlink_mode": "ExplicitOnly"
                },
                {
                    "root_path": user_desktop,
                    "max_depth": 3,
                    "pattern": ["*.exe", "*.lnk", "*.url"],
                    "pattern_type": "Wildcard",
                    "excluded_keywords": ["uninstall", "帮助", "help", "卸载", "hare-core"],
                    "forbidden_paths": [],
                    "symlink_mode": "ExplicitOnly"
                },
                {
                    "root_path": common_desktop,
                    "max_depth": 3,
                    "pattern": ["*.exe", "*.lnk", "*.url"],
                    "pattern_type": "Wildcard",
                    "excluded_keywords": ["uninstall", "帮助", "help", "卸载", "hare-core"],
                    "forbidden_paths": [],
                    "symlink_mode": "ExplicitOnly"
                }
            ]))
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: ProgramSourceSettings = serde_json::from_value(settings).unwrap_or_default();
        *self.settings.write() = parsed;
        Ok(())
    }

    fn on_settings_changed(&self) {}
}

#[async_trait]
impl DataSource for ProgramSource {
    async fn fetch_candidates(&self) -> CachedCandidateData {
        let directory_configs = self.parse_directory_configs();
        if directory_configs.is_empty() {
            return CachedCandidateData::new();
        }
        let handle = Arc::clone(&self.handle);
        match crate::runtime::spawn_blocking(move || {
            scan_program_candidates(directory_configs, &handle)
        })
        .await
        {
            Ok(data) => data,
            Err(e) => {
                warn!("程序数据源后台扫描任务异常终止: {e}");
                CachedCandidateData::new()
            }
        }
    }
}

use crate::plugin_framework::builtin_registry::{DataSourceEntry, InventoryContext};

pub(crate) fn build_program_source(
    ctx: &InventoryContext,
) -> (Arc<dyn Configurable>, Arc<dyn DataSource>) {
    let handle = ctx.get_handle("program-source");
    let source: Arc<dyn DataSource> = Arc::new(ProgramSource::new(handle));
    let configurable: Arc<dyn Configurable> = source.clone();
    (configurable, source)
}

::inventory::submit! {
    DataSourceEntry {
        component_id: "program-source",
        handle_key: "program-source",
        priority: 0,
        factory: build_program_source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 扫描到的文件按扩展名归类执行目标。
    /// 快捷方式（lnk / url）与可执行文件（exe）是磁盘路径，必须归为路径类目标：
    /// 结果排除的目录规则、打开所在文件夹、路径归一化比较只对路径类目标生效，
    /// 曾因 .url 被归为 URL 目标而拿不到所在文件夹与目录规则。
    #[test]
    fn target_classification_follows_extension() {
        for name in ["app.lnk", "app.exe", "app.url", "APP.LNK", "APP.URL"] {
            let path = Path::new("C:\\tools").join(name);
            assert!(
                matches!(target_for_path(&path), ExecutionTarget::Path(_)),
                "{} 应归为路径类目标",
                name
            );
        }
        for name in ["notes.txt", "readme"] {
            let path = Path::new("C:\\tools").join(name);
            assert!(
                matches!(target_for_path(&path), ExecutionTarget::File(_)),
                "{} 应归为文件目标",
                name
            );
        }
    }

    #[tokio::test]
    async fn fetch_candidates_filters_excluded_keywords_and_forbidden_paths_off_async_thread() {
        use crate::sdk::{HostApi, PluginSdkConfig};
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::timer::TokioTimerManager;

        let tmp = tempfile::tempdir().expect("create tempdir");
        let allowed_dir = tmp.path().join("apps");
        let forbidden_dir = allowed_dir.join("skip_me");
        std::fs::create_dir_all(&forbidden_dir).unwrap();
        std::fs::write(allowed_dir.join("Notepad.exe"), b"").unwrap();
        std::fs::write(allowed_dir.join("UninstallTool.exe"), b"").unwrap();
        std::fs::write(forbidden_dir.join("Hidden.exe"), b"").unwrap();

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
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
        let handle = host_api.register("program-source", PluginSdkConfig::default());
        let source = ProgramSource::new(handle);
        source
            .apply_settings(serde_json::json!({
                "directories": [{
                    "root_path": allowed_dir.to_string_lossy(),
                    "max_depth": 4,
                    "pattern": ["*.exe"],
                    "pattern_type": "Wildcard",
                    "excluded_keywords": ["", "uninstall"],
                    "forbidden_paths": [forbidden_dir.to_string_lossy()],
                    "symlink_mode": "ExplicitOnly"
                }]
            }))
            .await
            .expect("apply settings");

        let data = source.fetch_candidates().await;
        let names: Vec<&str> = data
            .get_candidates()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["Notepad"]);
        host_api.unregister("program-source");
    }
}
