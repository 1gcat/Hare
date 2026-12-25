//! 已安装插件的解析、内存快照与投影。
//!
//! 安装事实的唯一权威是 plugins 目录下的清单：目录定位、清单与元数据在扫描时
//! 各解析一次，供列表、详情、重载、卸载与覆盖安装共用。未加载（启动/重载失败）
//! 的插件同样可解析，从其投影出 error 态条目，界面不会因加载失败而丢条目。
//!
//! 解析结果落在 [`InstalledCache`]（内存读模型），刷新点只有三处：启动扫描、
//! 插件目录监听线程、安装/卸载/重载动作完成后的显式刷新。读接口一律只读内存，
//! 不再在每次查询时扫盘。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hare_plugin_api::plugin::{
    PluginInfo, PluginKind, PluginMetadata, PluginMode, PluginRuntimeState,
};
use hare_plugin_protocol::Manifest;
use hare_plugin_protocol::package::validate_relative_package_path;
use notify::{RecursiveMode, Watcher};
use parking_lot::RwLock;
use tracing::{info, warn};

use crate::icon::{MAX_ICON_BYTES, mime_from_extension, to_data_url};
use crate::manager::PluginHostManager;

/// 已安装插件 —— 安装事实的唯一解析结果。
///
/// 目录名可异于清单 id，所有目录操作以 `dir` 为准；`metadata` 在解析时一次算好
/// （读取图标文件等代价不重复支付）。
pub struct InstalledPlugin {
    /// 真实安装目录。
    pub dir: PathBuf,
    /// 已解析的清单。
    pub manifest: Manifest,
    /// 由清单派生的插件级元数据。
    pub metadata: PluginMetadata,
}

impl InstalledPlugin {
    /// 从安装目录解析插件：读取 manifest.toml 并派生元数据。
    /// 参数：dir - 安装目录。
    /// 返回：解析成功返回记录；清单缺失或非法返回 None（调用方告警跳过）。
    pub fn from_dir(dir: &Path) -> Option<Self> {
        let manifest_path = dir.join("manifest.toml");
        let text = std::fs::read_to_string(&manifest_path).ok()?;
        let manifest: Manifest = match toml::from_str(&text) {
            Ok(manifest) => manifest,
            Err(e) => {
                warn!("插件清单解析失败，跳过 {}: {}", manifest_path.display(), e);
                return None;
            }
        };
        let metadata = metadata_from_manifest(dir, &manifest);
        Some(Self {
            dir: dir.to_path_buf(),
            manifest,
            metadata,
        })
    }
}

/// 已安装插件快照 —— plugins 目录清单（唯一权威）的内存读模型。
///
/// 仅由本文件与 `manager.rs` 使用；外部（crates/hare-core）经 `PluginHostManager` 的
/// `installed` / `installed_snapshot` 读接口访问，不得自行扫描磁盘或另存一份。
/// 内部可变性用 `RwLock`：读（每次列表/详情）远多于写（启动一次 + 目录变更）。
pub struct InstalledCache {
    /// 插件安装根目录（扫描对象）。
    plugins_dir: PathBuf,
    /// 已解析的安装记录；读方只做 Arc 克隆，不触发磁盘 IO。
    snapshot: RwLock<Vec<Arc<InstalledPlugin>>>,
}

impl InstalledCache {
    /// 构造并执行首次全量扫描。
    /// 参数：plugins_dir - 插件安装根目录（不存在时快照为空）。
    pub(crate) fn load(plugins_dir: PathBuf) -> Self {
        let cache = Self {
            plugins_dir,
            snapshot: RwLock::new(Vec::new()),
        };
        cache.refresh();
        cache
    }

    /// 重扫安装目录并原子替换快照。
    fn refresh(&self) {
        let snapshot = scan_installed(&self.plugins_dir);
        *self.snapshot.write() = snapshot;
    }

    /// 读取快照（Arc 克隆，无磁盘 IO）。
    fn list(&self) -> Vec<Arc<InstalledPlugin>> {
        self.snapshot.read().clone()
    }

    /// 按清单 id 在快照中定位安装记录。
    /// 参数：plugin_id - 清单 id。
    /// 返回：命中返回记录，未安装返回 None。
    fn get(&self, plugin_id: &str) -> Option<Arc<InstalledPlugin>> {
        self.snapshot
            .read()
            .iter()
            .find(|plugin| plugin.metadata.id == plugin_id)
            .cloned()
    }
}

/// 判断目录名是否为安装器瞬态目录（`.staging-*` / `.backup-*`），扫描与启动加载必须跳过。
fn is_transient_install_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(".staging-") || name.starts_with(".backup-"))
}

/// 全量扫描安装目录：解析每个含 manifest.toml 的子目录（跳过 `.staging-*` / `.backup-*` 瞬态目录）。
/// 仅限本文件使用（`InstalledCache::refresh` 的唯一扫描实现）。
fn scan_installed(root: &Path) -> Vec<Arc<InstalledPlugin>> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            !is_transient_install_dir(path) && path.is_dir() && path.join("manifest.toml").is_file()
        })
        .filter_map(|dir| InstalledPlugin::from_dir(&dir).map(Arc::new))
        .collect()
}

/// 目录监听去抖静默窗口（300ms）：连续文件事件合并为单次快照刷新。
const WATCH_DEBOUNCE_QUIET: Duration = Duration::from_millis(300);

/// 目录监听去抖最大等待上限（2s）：持续高频事件下强制刷新，防止快照永久饥饿。
const WATCH_DEBOUNCE_MAX_WAIT: Duration = Duration::from_secs(2);

/// 将路径规范化为可比对的分段列表，用于监听事件过滤。
///
/// 处理 Windows 常见路径差异：剥离 `\\?\` / `\\?\UNC\` verbatim 前缀，统一盘符与目录/文件名大小写，
/// 并忽略 `.` 分段，保证 `canonicalize()` 根目录与 `notify` 回调路径稳定匹配。
/// 参数：`path` - 待规范化路径。
/// 返回：规范化后的路径分段列表。
fn normalized_path_parts(path: &Path) -> Vec<String> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(prefix) => {
                let raw = match prefix.kind() {
                    std::path::Prefix::VerbatimDisk(drive) | std::path::Prefix::Disk(drive) => {
                        format!("{}:", (drive as char).to_ascii_lowercase())
                    }
                    std::path::Prefix::VerbatimUNC(server, share)
                    | std::path::Prefix::UNC(server, share) => {
                        format!(
                            "\\\\{}\\{}",
                            server.to_string_lossy().to_lowercase(),
                            share.to_string_lossy().to_lowercase()
                        )
                    }
                    std::path::Prefix::Verbatim(rest) => rest.to_string_lossy().to_lowercase(),
                    std::path::Prefix::DeviceNS(dev) => {
                        format!("\\\\.\\{}", dev.to_string_lossy().to_lowercase())
                    }
                };
                parts.push(raw);
            }
            std::path::Component::RootDir => parts.push("/".to_string()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => parts.push("..".to_string()),
            std::path::Component::Normal(seg) => {
                let text = seg.to_string_lossy();
                #[cfg(windows)]
                parts.push(text.to_lowercase());
                #[cfg(not(windows))]
                parts.push(text.into_owned());
            }
        }
    }
    parts
}

/// 消费目录监听信号并按「静默窗口 + 最大等待上限」去抖触发刷新回调。
///
/// 参数：`rx` - 事件信号接收端；`quiet_window` - 静默去抖时长；
///       `max_wait` - 单批最大等待上限；`on_refresh` - 快照刷新回调。
fn run_debounced_refresh_loop<F>(
    rx: std::sync::mpsc::Receiver<()>,
    quiet_window: Duration,
    max_wait: Duration,
    mut on_refresh: F,
) where
    F: FnMut(),
{
    while rx.recv().is_ok() {
        let deadline = Instant::now() + max_wait;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = quiet_window.min(remaining);
            match rx.recv_timeout(wait) {
                Ok(()) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    on_refresh();
                    return;
                }
            }
        }
        on_refresh();
    }
}

/// 事件是否需要触发快照重扫：清单/插件目录变更、`need_rescan`（丢事件）标记，
/// 或监听后端报错（此时无法确定漏掉了哪些变更，只能重扫补齐）。
/// 仅限本文件使用（监听线程的事件过滤条件）。
fn event_triggers_refresh(event: notify::Result<notify::Event>, root: &Path) -> bool {
    match event {
        Ok(event) => {
            event.need_rescan() || event.paths.iter().any(|path| affects_installed(path, root))
        }
        Err(_) => true,
    }
}

/// 目录事件是否影响安装事实：插件目录本身的增删改名，或任意层级的清单写入。
/// Windows 上自动剥离 `\\?\` verbatim 前缀并执行大小写不敏感匹配。
/// 仅限本文件使用（监听线程的过滤条件）。
fn affects_installed(path: &Path, root: &Path) -> bool {
    let path_parts = normalized_path_parts(path);
    let root_parts = normalized_path_parts(root);
    if path_parts.len() < root_parts.len() || path_parts[..root_parts.len()] != root_parts[..] {
        return false;
    }
    let relative = &path_parts[root_parts.len()..];
    let is_manifest = relative.last().is_some_and(|name| {
        #[cfg(windows)]
        {
            name.eq_ignore_ascii_case("manifest.toml")
        }
        #[cfg(not(windows))]
        {
            name == "manifest.toml"
        }
    });
    relative.len() <= 1 || is_manifest
}

impl PluginHostManager {
    /// 枚举包含 manifest.toml 的插件目录（不解析清单）。
    /// 返回：目录列表；安装根目录不存在时为空。
    ///
    /// 仅用于启动期加载（`load_all_third_party`）；列表/详情一律读内存快照。
    pub fn scan_dirs(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        if let Ok(entries) = std::fs::read_dir(self.plugins_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !is_transient_install_dir(&path)
                    && path.is_dir()
                    && path.join("manifest.toml").exists()
                {
                    found.push(path);
                }
            }
        }
        found
    }

    /// 已安装插件的内存快照（Arc 克隆，无磁盘 IO）。
    pub fn installed_snapshot(&self) -> Vec<Arc<InstalledPlugin>> {
        self.installed_cache.list()
    }

    /// 立即重扫安装目录并替换快照。
    ///
    /// 安装/卸载/重载链路在动作完成后调用，保证紧随其后的 IPC 读到新事实；
    /// 监听线程同样只调用本方法，刷新逻辑唯一。
    pub fn refresh_installed(&self) {
        self.installed_cache.refresh();
    }

    /// 按清单 id 定位安装记录：已加载取注册包快照，否则读内存安装快照。
    /// 参数：plugin_id - 插件 id。
    /// 返回：安装记录；未安装（或快照尚未刷新到）返回 None。
    pub fn installed(&self, plugin_id: &str) -> Option<Arc<InstalledPlugin>> {
        if let Some(registration) = self.plugins.get(plugin_id) {
            return Some(Arc::new(InstalledPlugin {
                dir: registration.plugin_dir.clone(),
                manifest: registration.manifest.clone(),
                metadata: (*registration.metadata).clone(),
            }));
        }
        self.installed_cache.get(plugin_id)
    }

    /// 启动插件目录监听：目录变更后异步重扫安装快照。
    ///
    /// 幂等：已启动直接返回 Ok。最终一致（事件合并窗口约 300ms），覆盖用户手动
    /// 拷贝/删除插件目录的场景；监听失败只降级为「只在动作后刷新」，不阻断启动。
    /// 返回：启动成功 Ok(())，创建目录或监听失败返回错误。
    pub fn start_installed_watcher(&self) -> Result<()> {
        let mut slot = self.installed_watcher.lock();
        if slot.is_some() {
            return Ok(());
        }

        let root = self.plugins_dir.clone();
        // 监听要求目录存在；插件根目录的创建是幂等的。
        std::fs::create_dir_all(&root)
            .with_context(|| format!("无法创建插件目录: {}", root.display()))?;

        let (tx, rx) = std::sync::mpsc::channel::<()>();
        // 规范化监听根目录（解析符号链接/盘符大小写），并在事件过滤中兼容 \\?\ 前缀。
        let filter_root = root.canonicalize().unwrap_or_else(|_| root.clone());
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                // 报错或 need_rescan（递归监听缓冲溢出等）意味着无法确定漏掉了哪些变更：
                // 只能重扫补齐，否则快照会永久停在旧事实、直到下一次有事件进来。
                if event_triggers_refresh(event, &filter_root) {
                    let _ = tx.send(());
                }
            })
            .with_context(|| format!("无法监听插件目录: {}", root.display()))?;
        watcher
            .watch(&root, RecursiveMode::Recursive)
            .with_context(|| format!("无法监听插件目录: {}", root.display()))?;

        // 事件合并：连续事件静默 300ms 或累计满 2s 上限后重扫，避免整包安装逐文件重扫且防止持续事件饥饿。
        // 线程只持有快照缓存（不持有管理器），监听器 drop 后发送端关闭，线程退出。
        let cache = Arc::clone(&self.installed_cache);
        std::thread::Builder::new()
            .name("plugin-install-watch".to_string())
            .spawn(move || {
                run_debounced_refresh_loop(
                    rx,
                    WATCH_DEBOUNCE_QUIET,
                    WATCH_DEBOUNCE_MAX_WAIT,
                    || cache.refresh(),
                );
            })
            .with_context(|| "无法启动插件目录监听线程")?;

        *slot = Some(watcher);
        info!("插件目录监听已启动: {}", root.display());
        Ok(())
    }

    /// 安装记录 → 展示条目：已加载取运行时注册，未加载按持久化启用态映射为 `Disabled` 或 `Error`。
    /// 参数：`installed` - 安装记录；`is_component_enabled` - 组件启用态谓词（由调用方提供）；
    ///       `is_plugin_enabled` - 插件级持久化启用态谓词（未加载且为 `false` 时映射 `Disabled`）。
    /// 返回：IPC 展示条目（未加载时组件为空、enabled 为 false）。
    pub fn to_info(
        &self,
        installed: &InstalledPlugin,
        is_component_enabled: impl Fn(&str) -> bool,
        is_plugin_enabled: impl Fn(&str) -> bool,
    ) -> PluginInfo {
        self.get_plugin_info(&installed.metadata.id, is_component_enabled)
            .unwrap_or_else(|| {
                let state = if is_plugin_enabled(&installed.metadata.id) {
                    PluginRuntimeState::Error
                } else {
                    PluginRuntimeState::Disabled
                };
                PluginInfo::from_metadata(&installed.metadata, state, Vec::new(), false)
                    .with_diagnostics(self.diagnostics(&installed.metadata.id))
            })
    }
}

/// 由清单构造插件级元数据。
///
/// 加载期（构建注册包）与磁盘条目（未加载插件）共用本函数，保证图标、热键、
/// 形态与优先级只在同一处从 manifest 派生。
/// 参数：plugin_dir - 安装目录（读取 [icon] 文件用）；manifest - 已解析清单。
/// 返回：插件级元数据，kind 恒为 ThirdParty。
pub(crate) fn metadata_from_manifest(plugin_dir: &Path, manifest: &Manifest) -> PluginMetadata {
    let metadata = PluginMetadata {
        id: manifest.plugin.id.clone(),
        name: manifest.plugin.name.clone(),
        version: manifest.plugin.version.clone(),
        description: manifest.plugin.description.clone(),
        author: manifest.plugin.author.clone(),
        trigger_keywords: manifest.plugin.effective_trigger_keywords().to_vec(),
        trigger_description: manifest.plugin.trigger_description.clone(),
        supported_os: manifest.plugin.supported_os.clone(),
        priority: manifest.plugin.effective_priority(),
        // 第三方插件由宿主强制标注
        kind: PluginKind::ThirdParty,
        hotkey: manifest.plugin.hotkey.clone(),
        icon: manifest
            .icon
            .as_ref()
            .and_then(|icon| read_plugin_icon(plugin_dir, &icon.path)),
        mode: manifest.plugin.effective_mode(),
        match_rules: manifest.plugin.match_rules.clone(),
    };
    // 热键仅对 panel 形态生效（前端热键表与 wake_plugin 均按 mode 过滤）
    if metadata.hotkey.is_some() && metadata.mode != PluginMode::Panel {
        warn!(
            plugin_id = %metadata.id,
            declared = ?metadata.mode,
            "插件清单声明热键但形态非 panel：热键仅对 panel 形态生效，该热键将不注册"
        );
    }
    metadata
}

/// 读取清单 [icon] 段声明的图标文件（相对插件目录）并转为 data URL。
/// 路径词法非法、逃逸插件目录、文件缺失或超过大小上限返回 None（图标缺失不阻断加载）。
fn read_plugin_icon(plugin_dir: &Path, icon_path: &str) -> Option<String> {
    use std::io::Read;

    let safe_icon_rel = match validate_relative_package_path(icon_path) {
        Ok(rel) => rel,
        Err(reason) => {
            warn!("插件图标路径非法，忽略 ({}): {}", reason, icon_path);
            return None;
        }
    };
    let icon_abs = plugin_dir.join(&safe_icon_rel);
    let canonical_icon = icon_abs.canonicalize().ok()?;
    let canonical_plugin_dir = plugin_dir.canonicalize().ok()?;
    // 防路径遍历：图标必须位于插件目录内且为常规文件
    if canonical_icon == canonical_plugin_dir || !canonical_icon.starts_with(&canonical_plugin_dir)
    {
        warn!("插件图标路径逃逸插件目录，忽略: {}", icon_path);
        return None;
    }
    if !canonical_icon.is_file() {
        warn!("插件图标路径不是常规文件，忽略: {}", icon_path);
        return None;
    }
    // 使用 Read::take 有界读取，消除 metadata 与 read 之间的 TOCTOU 与超大文件 OOM
    let file = std::fs::File::open(&canonical_icon).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_ICON_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_ICON_BYTES {
        warn!("插件图标超过 1MB 上限，忽略: {}", icon_path);
        return None;
    }
    to_data_url(mime_from_extension(&canonical_icon), &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 事件过滤：清单/插件目录变更与 rescan 标记必须重扫（否则快照可能永久陈旧）；
    /// 插件目录深处的普通文件写入不重扫；监听报错也重扫。
    #[test]
    fn filters_install_relevant_events() {
        // 用 PathBuf::join 构造路径，避免硬编码反斜杠在 Linux 上无法 strip_prefix。
        let root = PathBuf::from("data").join("plugins");
        let modify = || notify::EventKind::Modify(notify::event::ModifyKind::Any);

        let dir_event = notify::Event::new(modify()).add_path(root.join("com.x"));
        let manifest_event =
            notify::Event::new(modify()).add_path(root.join("com.x").join("manifest.toml"));
        let deep_event =
            notify::Event::new(modify()).add_path(root.join("com.x").join("bin").join("app.exe"));
        let outside_event =
            notify::Event::new(modify()).add_path(PathBuf::from("data").join("other"));
        let rescan_event =
            notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);

        assert!(event_triggers_refresh(Ok(dir_event), &root));
        assert!(event_triggers_refresh(Ok(manifest_event), &root));
        assert!(!event_triggers_refresh(Ok(deep_event), &root));
        assert!(!event_triggers_refresh(Ok(outside_event), &root));
        // 丢事件（缓冲溢出）后必须无条件重扫
        assert!(event_triggers_refresh(Ok(rescan_event), &root));
        assert!(event_triggers_refresh(
            Err(notify::Error::generic("buffer overflow")),
            &root
        ));
    }

    /// 启动时扫描一次即入内存；未刷新时新增目录不出现在快照里，刷新后立即出现。
    #[test]
    fn snapshot_is_scanned_at_start_and_refreshed_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("manually-placed-dir");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("manifest.toml"), SAMPLE_MANIFEST).unwrap();

        let cache = InstalledCache::load(dir.path().join("plugins"));
        assert_eq!(cache.list().len(), 1);
        assert_eq!(cache.get("com.example.sample").unwrap().dir, plugin_dir);
        assert!(cache.get("com.example.other").is_none());

        let added = dir.path().join("plugins").join("later");
        std::fs::create_dir_all(&added).unwrap();
        std::fs::write(
            added.join("manifest.toml"),
            SAMPLE_MANIFEST.replace("com.example.sample", "com.example.later"),
        )
        .unwrap();
        // 读接口不扫盘：未刷新前看不到新目录
        assert_eq!(cache.list().len(), 1);
        cache.refresh();
        assert_eq!(cache.list().len(), 2);
        assert!(cache.get("com.example.later").is_some());
    }

    const SAMPLE_MANIFEST: &str = r#"
[plugin]
id = "com.example.sample"
name = "Sample Plugin"
version = "0.1.0"
description = "test"
author = "test"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows"]
priority = 100

[components]
provides = ["data_source"]
"#;

    /// 验证 `metadata_from_manifest` 与 `PluginInfo::from_metadata` 保真透传 `match_rules`。
    #[test]
    fn metadata_and_plugin_info_propagate_match_rules() {
        use hare_plugin_api::{MatchRule, RefineMode};

        let manifest_toml = r#"
[plugin]
id = "com.example.rules"
name = "Rules Plugin"
version = "0.1.0"
description = "test"
author = "test"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows"]
priority = 42

[[plugin.matchRules]]
kind = "regex"
id = "url"
label = "打开网址 {input}"
pattern = "^https?://.+$"
refine = "preview"

[[plugin.matchRules]]
kind = "over"
id = "fallback"
label = "翻译 {input}"
minLength = 4
"#;
        let manifest: Manifest = toml::from_str(manifest_toml).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let metadata = metadata_from_manifest(dir.path(), &manifest);
        assert_eq!(
            metadata.match_rules,
            vec![
                MatchRule::Regex {
                    id: "url".into(),
                    label: "打开网址 {input}".into(),
                    description: None,
                    pattern: "^https?://.+$".into(),
                    ambiguous: false,
                    min_length: 1,
                    max_length: 2048,
                    refine: RefineMode::Preview,
                },
                MatchRule::Over {
                    id: "fallback".into(),
                    label: "翻译 {input}".into(),
                    description: None,
                    min_length: 4,
                    max_length: 2048,
                    exclude: None,
                    refine: RefineMode::None,
                },
            ]
        );

        let info = PluginInfo::from_metadata(
            &metadata,
            PluginRuntimeState::Running,
            vec!["com.example.rules".into()],
            true,
        );
        assert_eq!(info.match_rules, metadata.match_rules);
    }

    /// 未加载插件在 `is_plugin_enabled == false` 时映射为 `Disabled`，`true` 时映射为 `Error`。
    #[test]
    fn to_info_maps_unloaded_disabled_and_error_states() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("sample");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("manifest.toml"), SAMPLE_MANIFEST).unwrap();

        let mgr = PluginHostManager::new(
            dir.path().join("plugins"),
            dir.path().join("data"),
            dir.path().join("logs"),
        );
        let installed = mgr.installed("com.example.sample").expect("应已扫描");

        let disabled_info = mgr.to_info(&installed, |_| true, |_| false);
        assert_eq!(disabled_info.state, PluginRuntimeState::Disabled);
        assert!(!disabled_info.enabled);
        assert_eq!(
            serde_json::to_value(disabled_info.state).unwrap(),
            "disabled"
        );

        let error_info = mgr.to_info(&installed, |_| true, |_| true);
        assert_eq!(error_info.state, PluginRuntimeState::Error);
        assert!(!error_info.enabled);
    }

    /// Windows 路径规范化与大小写不敏感匹配：兼容 `\\?\` verbatim 前缀、盘符与目录/清单大小写差异。
    #[cfg(windows)]
    #[test]
    fn affects_installed_normalizes_windows_verbatim_and_case() {
        let canonical_root = PathBuf::from(r"\\?\C:\Users\Alice\AppData\Roaming\Hare\plugins");
        let plain_root = PathBuf::from(r"c:\users\alice\appdata\roaming\hare\plugins");

        let dir_event = PathBuf::from(r"C:\USERS\Alice\AppData\Roaming\Hare\Plugins\com.example.x");
        let manifest_event =
            PathBuf::from(r"\\?\c:\users\alice\appdata\roaming\hare\plugins\com.x\Manifest.TOML");
        let deep_event =
            PathBuf::from(r"C:\Users\Alice\AppData\Roaming\Hare\plugins\com.x\bin\plugin.exe");

        assert!(affects_installed(&dir_event, &canonical_root));
        assert!(affects_installed(&manifest_event, &plain_root));
        assert!(!affects_installed(&deep_event, &canonical_root));
    }

    /// 持续高频事件流下，去抖循环受 `max_wait` 上限保护仍必须定期刷新，不得永久饥饿。
    #[test]
    fn debounced_refresh_loop_respects_max_wait_under_continuous_events() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let refreshes = Arc::new(AtomicUsize::new(0));
        let refreshes_thread = Arc::clone(&refreshes);

        let handle = std::thread::spawn(move || {
            run_debounced_refresh_loop(
                rx,
                Duration::from_millis(60),
                Duration::from_millis(150),
                move || {
                    refreshes_thread.fetch_add(1, Ordering::SeqCst);
                },
            );
        });

        // 持续每 15ms 发送事件共 ~260ms（始终小于 60ms quiet_window），但超出 150ms max_wait
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(260) {
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            refreshes.load(Ordering::SeqCst) >= 1,
            "持续事件流达到 max_wait 上限后必须强制触发至少一次刷新"
        );

        drop(tx);
        handle.join().unwrap();
        assert!(refreshes.load(Ordering::SeqCst) >= 1);
    }
}
