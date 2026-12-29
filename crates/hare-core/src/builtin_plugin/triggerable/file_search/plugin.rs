//! 内置 `file-search` 行内文件搜索插件定义与 `inventory` 自动注册入口。
//!
//! 通过触发词 `f` 接入搜索窗口行内列表，连接特权 NTFS 索引守护进程与可插拔回退引擎，
//! 并提供双代候选路径缓存、快捷操作与设置页运维动作。

use async_trait::async_trait;
use chrono::{DateTime, Local};
use filesearch_core::VolumeStatus;
use filesearch_core::filetime::{filetime_to_unix_ms, format_filetime_utc};
use filesearch_core::highlight::{ByteSpan, compute_file_hit_highlights};
use filesearch_core::proto::{SearchHit, SortMode, StatusResp};
use filesearch_core::query::{UtcClock, parse_query_at};
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigActionDef, ConfigError, Configurable, EffectActionBinding,
    PathMode, PrimitiveType, SettingDefinition,
};
use hare_plugin_api::host::{OpenTarget, PluginHandle};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::services::path::KnownPath;
use hare_plugin_api::{
    CandidateId, HighlightSpan, ListItem, PanelInteraction, PanelQueryTrigger, Plugin,
    PluginContext, PluginError, PluginKind, PluginMetadata, PluginMode, Query, QueryChannel,
    QueryResponse, ResultAction, TargetType,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::backend::{
    BackendQueryOutcome, BackendTrack, CLIENT_VERSION, FallbackStatusSummary, FileSearchBackend,
};
use super::icon::icon_for_entry;
use super::ranking::{DEFAULT_MAX_FRECENCY_ENTRIES, FrecencyStore};
use super::service_ops::{self, ActionFeedbackPayload};
use crate::core::action_ids::{
    ACTION_FILE_SEARCH_COPY_PATH, ACTION_FILE_SEARCH_REVEAL, ACTION_FILE_SEARCH_RUN_AS_ADMIN,
};
use crate::core::config::hotkey_settings::{
    DEFAULT_COPY_PATH_KEY, DEFAULT_OPEN_FOLDER_KEY, DEFAULT_RUN_AS_ADMIN_KEY,
};
use crate::core::config::setting_builders::SchemaBuilder;
use crate::core::i18n::I18nManager;
use crate::plugin_framework::builtin_registry::{BuiltinPluginSpec, InventoryContext, PluginEntry};
use crate::plugin_framework::session_dispatcher::panel_policy::BuiltinPanelPolicy;
use crate::utils::locale::get_default_app_language;

/// 文件搜索插件 ID（内置注册与 UI 图标映射共享同一权威常量）。
pub const FILE_SEARCH_PLUGIN_ID: &str = "file-search";

/// 文件搜索非文件状态行目标类型：索引就绪、同步中或本地回退就绪等正常状态行。
pub const FILE_SEARCH_TARGET_STATUS: &str = "FileSearchStatus";

/// 文件搜索非文件提示行目标类型：搜索语法提示行。
pub const FILE_SEARCH_TARGET_SYNTAX: &str = "FileSearchSyntax";

/// 文件搜索非文件告警行目标类型：离线、协议不兼容、管道不受信任、索引未完成或语法错误行。
pub const FILE_SEARCH_TARGET_WARNING: &str = "FileSearchWarning";

/// 触发词常量：声明（`metadata.trigger_keywords`）共享同一权威值 `"f"`。
pub const TRIGGER: &str = "f";

/// 打开目标动作标识（默认动作，Enter）。
const ACTION_OPEN: &str = "open";

/// 设置页配置动作标识：检查索引服务与管道连通性状态。
const CONFIG_ACTION_CHECK_STATUS: &str = "check_status";
/// 设置页配置动作标识：通过 UAC 安装/升级 NTFS 索引服务。
const CONFIG_ACTION_INSTALL_SERVICE: &str = "install_service";
/// 设置页配置动作标识：通过 UAC 停止并卸载 NTFS 索引服务。
const CONFIG_ACTION_UNINSTALL_SERVICE: &str = "uninstall_service";
/// 设置页配置动作标识：手动触发全量重扫。
const CONFIG_ACTION_REBUILD_INDEX: &str = "rebuild_index";

/// Windows 平台支持 `run_as_admin` 提权启动的原生可执行扩展名（小写匹配）。
#[cfg(windows)]
const RUNAS_EXTENSIONS: &[&str] = &["exe", "bat", "cmd", "com"];

/// 双代候选路径缓存 —— 仅保留当前代与上一代 `candidate_id -> 完整路径` 映射，
/// 防止用户在搜索结果快速刷新瞬间按下回车或点击旧结果时失配。
#[derive(Debug, Default)]
pub(crate) struct DualGenPathCache {
    /// 当前最新一代查询结果的候选映射。
    current: HashMap<CandidateId, PathBuf>,
    /// 上一代查询结果的候选映射（仅留一代缓冲，防点击竞争）。
    previous: HashMap<CandidateId, PathBuf>,
}

impl DualGenPathCache {
    /// 推进一代并写入本轮查询结果映射，同时丢弃更早的历史代。
    pub(crate) fn insert_generation(
        &mut self,
        entries: impl IntoIterator<Item = (CandidateId, PathBuf)>,
    ) {
        self.previous = std::mem::take(&mut self.current);
        self.current = entries.into_iter().collect();
    }

    /// 查找候选 ID 对应的完整路径（优先当前代，其次上一代）。
    pub(crate) fn resolve(&self, candidate_id: CandidateId) -> Option<PathBuf> {
        self.current
            .get(&candidate_id)
            .or_else(|| self.previous.get(&candidate_id))
            .cloned()
    }
}

/// `file-search` 插件持久化配置结构。
///
/// 数据来源：`ConfigManager` 中组件 `file-search` 的 settings 段（JSON 键名 snake_case）。
/// 仅由 `apply_settings` 写入，`query` 与 `interaction_policy` 读取。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSearchSettings {
    /// 单次检索最多返回条目数（`10..=200`，默认 `50`）。
    #[serde(rename = "max_results", default = "default_max_results")]
    pub max_results: u32,
    /// 输入后防抖等待时间（毫秒，`0..=300`，默认 `40`）。
    #[serde(rename = "debounce_ms", default = "default_debounce_ms")]
    pub debounce_ms: u64,
    /// 是否启用中文文件名拼音（全拼与首字母）检索（默认 `true`）。
    #[serde(rename = "enable_pinyin", default = "default_enable_pinyin")]
    pub enable_pinyin: bool,
    /// 回退模式本地索引目录列表（由构造期经 `PluginHandle` 解析桌面、文档与下载目录作为默认）。
    #[serde(rename = "fallback_directories", default)]
    pub fallback_directories: Vec<String>,
    /// 回退模式排除目录名列表。
    #[serde(
        rename = "fallback_exclude_dirs",
        default = "default_fallback_exclude_dirs"
    )]
    pub fallback_exclude_dirs: Vec<String>,
}

/// 返回默认单次查询最大返回条数（50 条）。
fn default_max_results() -> u32 {
    50
}

/// 返回默认输入防抖延迟（40 毫秒）。
fn default_debounce_ms() -> u64 {
    40
}

/// 返回默认是否启用中文文件名拼音搜索（默认开启）。
fn default_enable_pinyin() -> bool {
    true
}

/// 经由宿主 `PluginHandle` 解析默认本地回退监控目录（Desktop / Documents / Downloads，去重并跳过解析失败项）。
///
/// 参数：`handle` - 已注册的插件服务句柄。
/// 返回：解析到的本地目录路径列表。
fn default_fallback_directories_from_handle(handle: &PluginHandle) -> Vec<String> {
    let candidates = [
        KnownPath::UserDesktop,
        KnownPath::UserDocuments,
        KnownPath::UserDownloads,
    ];
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(candidates.len());
    for known in candidates {
        if let Ok(path) = handle.resolve_path(known) {
            let trimmed = path.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

/// 返回回退模式下默认忽略的高噪目录名列表。
fn default_fallback_exclude_dirs() -> Vec<String> {
    vec![
        ".git".to_string(),
        "node_modules".to_string(),
        "target".to_string(),
        "$RECYCLE.BIN".to_string(),
        "AppData".to_string(),
    ]
}

impl Default for FileSearchSettings {
    fn default() -> Self {
        Self {
            max_results: default_max_results(),
            debounce_ms: default_debounce_ms(),
            enable_pinyin: default_enable_pinyin(),
            fallback_directories: Vec::new(),
            fallback_exclude_dirs: default_fallback_exclude_dirs(),
        }
    }
}

/// 判断给定条目是否允许附加 `run_as_admin`。
///
/// Windows 要求非目录且扩展名为 `.exe`/`.bat`/`.cmd`/`.com`；
/// Linux 要求非目录且文件具备至少一个 Unix 可执行权限位（`0o111`）；
/// macOS 暂不提供管理员运行动作，固定返回 `false`。
/// 参数：path - 目标路径；is_dir - 目录标志。
/// 返回：支持提权启动返回 `true`，否则返回 `false`。
fn is_runas_supported(path: &Path, is_dir: bool) -> bool {
    if is_dir {
        return false;
    }
    #[cfg(windows)]
    {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|ext| RUNAS_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
            .unwrap_or(false)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| !m.is_dir() && (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = path;
        false
    }
}

/// 基于已读取的元数据判断给定条目是否允许附加 `run_as_admin`（避免重复同步 stat）。
///
/// 参数：`path` - 目标路径；`meta` - 目标文件元数据。
/// 返回：支持提权启动返回 `true`，目录或不支持类型返回 `false`。
fn is_runas_supported_with_meta(path: &Path, meta: &std::fs::Metadata) -> bool {
    if meta.is_dir() {
        return false;
    }
    #[cfg(windows)]
    {
        is_runas_supported(path, false)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = path;
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (path, meta);
        false
    }
}

/// 异步批量计算查询命中条目的 `run_as_admin` 支持标志。
///
/// Windows 仅做纯内存扩展名检查；Linux 将 `std::fs::metadata` 批量迁入
/// `crate::runtime::spawn_blocking`，避免阻塞 Tokio 异步工作线程。
/// 参数：`entries` - `(完整路径, 是否目录)` 切片。
/// 返回：与 `entries` 等长的布尔向量。
async fn resolve_runas_flags_batch(entries: &[(PathBuf, bool)]) -> Vec<bool> {
    #[cfg(target_os = "linux")]
    {
        let items: Vec<(PathBuf, bool)> = entries.to_vec();
        let len = items.len();
        crate::runtime::spawn_blocking(move || {
            items
                .iter()
                .map(|(path, is_dir)| is_runas_supported(path, *is_dir))
                .collect()
        })
        .await
        .unwrap_or_else(|_| vec![false; len])
    }
    #[cfg(not(target_os = "linux"))]
    {
        entries
            .iter()
            .map(|(path, is_dir)| is_runas_supported(path, *is_dir))
            .collect()
    }
}

/// 按是否支持提权启动组装文件条目结果动作列表。
///
/// 参数：`runas_supported` - 是否附加 `run_as_admin` 动作。
/// 返回：与 SearchView 快捷键契约一致的 [`ResultAction`] 列表（唯一默认动作为 `open` / `Enter`）。
fn build_actions_for_entry(runas_supported: bool) -> Vec<ResultAction> {
    let mut actions = vec![
        ResultAction {
            id: ACTION_OPEN.to_string(),
            label: t_key!("file-search", "row.open").to_string(),
            icon: IconRequest::Path(String::new()),
            is_default: true,
            shortcut_key: "Enter".to_string(),
            enters_session: false,
            keep_window_open: false,
        },
        ResultAction {
            id: ACTION_FILE_SEARCH_REVEAL.to_string(),
            label: t_key!("file-search", "row.reveal").to_string(),
            icon: IconRequest::Path(String::new()),
            is_default: false,
            shortcut_key: DEFAULT_OPEN_FOLDER_KEY.to_string(),
            enters_session: false,
            keep_window_open: false,
        },
        ResultAction {
            id: ACTION_FILE_SEARCH_COPY_PATH.to_string(),
            label: t_key!("file-search", "row.copy_path").to_string(),
            icon: IconRequest::Path(String::new()),
            is_default: false,
            shortcut_key: DEFAULT_COPY_PATH_KEY.to_string(),
            enters_session: false,
            keep_window_open: false,
        },
    ];

    if runas_supported {
        actions.push(ResultAction {
            id: ACTION_FILE_SEARCH_RUN_AS_ADMIN.to_string(),
            label: t_key!("file-search", "row.run_as_admin").to_string(),
            icon: IconRequest::Path(String::new()),
            is_default: false,
            shortcut_key: DEFAULT_RUN_AS_ADMIN_KEY.to_string(),
            enters_session: false,
            keep_window_open: false,
        });
    }

    actions
}

/// 根据文件条目路径与目录属性构造可用动作列表（所有条目支持打开/定位/复制路径，可执行程序额外支持管理员运行）。
///
/// 参数：`path` 为完整路径；`is_dir` 为目录标志。
/// 返回：与 SearchView 快捷键契约一致的 [`ResultAction`] 列表（唯一默认动作为 `open` / `Enter`）。
pub fn actions_for_entry(path: &Path, is_dir: bool) -> Vec<ResultAction> {
    build_actions_for_entry(is_runas_supported(path, is_dir))
}

/// 将字节大小格式化为人类可读紧凑文本（`B` / `KB` / `MB` / `GB` / `TB`）。
fn format_human_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MB", b / MIB)
    } else if b < TIB {
        format!("{:.1} GB", b / GIB)
    } else {
        format!("{:.1} TB", b / TIB)
    }
}

/// 将 Windows FILETIME 转换为本地日历日期 `yyyy-MM-dd`；超范围时退回纯整数 UTC 日期格式。
fn format_modified_date(ft: i64) -> String {
    let unix_ms = filetime_to_unix_ms(ft);
    if let Some(dt_utc) = DateTime::from_timestamp_millis(unix_ms) {
        return dt_utc.with_timezone(&Local).format("%Y-%m-%d").to_string();
    }
    let utc = format_filetime_utc(ft);
    utc.split('T').next().unwrap_or(&utc).to_string()
}

/// 将 `filesearch_core::highlight::ByteSpan` 列表转换为 SDK `HighlightSpan` 列表。
fn byte_spans_to_highlights(spans: Vec<ByteSpan>) -> Vec<HighlightSpan> {
    spans
        .into_iter()
        .map(|s| HighlightSpan {
            start: s.start,
            end: s.end,
        })
        .collect()
}

/// 按规范 `父目录 · 人类可读大小 · yyyy-MM-dd` 格式化搜索结果副标题（目录省略大小），并返回与副标题开头字节严格对齐的父目录前缀。
fn format_hit_subtitle_parts(hit: &SearchHit) -> (String, String) {
    let parent_dir = Path::new(&hit.path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut parts = Vec::with_capacity(3);
    if !parent_dir.is_empty() {
        parts.push(parent_dir.as_str());
    }
    let size_text = (!hit.is_dir)
        .then_some(hit.size)
        .flatten()
        .map(format_human_size);
    if let Some(ref size) = size_text {
        parts.push(size.as_str());
    }
    let date_text = hit.modified_ft.map(format_modified_date);
    if let Some(ref date) = date_text {
        parts.push(date.as_str());
    }
    (parts.join(" · "), parent_dir)
}

/// 内置 `file-search` 行内文件检索插件。
///
/// 通过触发词 `f` 由 `SessionDispatcher` 路由接管行内列表展示；
/// 通过 [`FileSearchBackend`] 访问守护进程或回退引擎，动作确认统一经 `PluginHandle` 委托宿主执行。
pub struct FileSearchPlugin {
    /// 组件基础元数据（id / 名称 / 描述 / 类型 / 注册优先级）。
    core: ComponentCore,
    /// 插件级元数据（触发词 `f`、行内模式、支持系统等）。
    metadata: PluginMetadata,
    /// 插件配置（`apply_settings` 写入，`query` / `interaction_policy` 读取）。
    settings: RwLock<FileSearchSettings>,
    /// 宿主服务句柄（构造期可注入，`init` 时可补充或更新）。
    handle: RwLock<Option<Arc<PluginHandle>>>,
    /// 宿主翻译服务（构造期经 `InventoryContext` 注入）。
    i18n: Arc<I18nManager>,
    /// 构造期经 `PluginHandle` 解析生成的默认回退目录（供 schema 默认与缺省键补齐）。
    default_fallback_dirs: Vec<String>,
    /// 文件检索后端协调器（连接管理、协议检查、抢占取消与回退槽位）。
    backend: Arc<FileSearchBackend>,
    /// 双代候选路径缓存（防结果刷新与点击竞争）。
    cache: RwLock<DualGenPathCache>,
    /// 本地 Top-1,000 Frecency 使用记忆表（经 `Configurable::runtime_state` 持久化）。
    frecency: RwLock<FrecencyStore>,
    /// 列表行单调唯一 ID 发号器，保证单帧与跨帧 `ListItem::id` 零碰撞。
    next_item_id: AtomicU64,
    /// 最近一次观测到的宿主界面语言，供无 `PluginContext` 的设置配置动作输出本地化反馈。
    last_locale: RwLock<String>,
    /// 异步回退配置同步序号，防止连续调用 `on_settings_changed` 时旧任务乱序覆盖新配置。
    fallback_sync_seq: Arc<AtomicU64>,
    /// 已完成生效的回退配置同步序号（在 `update_fallback_config().await` 返回后推进）。
    fallback_sync_done: Arc<AtomicU64>,
    /// 异步回退配置同步串行锁，保证 `init` 与 `on_settings_changed` 按序更新后端配置。
    fallback_sync_lock: Arc<tokio::sync::Mutex<()>>,
}

impl FileSearchPlugin {
    /// 创建默认生产后端配置的插件实例（无宿主句柄，仅供独立测试）。
    pub fn new() -> Self {
        Self::with_backend(Arc::new(FileSearchBackend::new()))
    }

    /// 通过宿主注入的 `PluginHandle` 与 `I18nManager` 构造插件实例（生产装配唯一入口）。
    ///
    /// 参数：`handle` - 已绑定的插件服务句柄，用于构造期解析默认回退目录；
    ///       `i18n` - 宿主统一翻译服务，用于渲染本地化状态与诊断文案。
    pub fn with_context(handle: Arc<PluginHandle>, i18n: Arc<I18nManager>) -> Self {
        let backend = Arc::new(FileSearchBackend::with_i18n(Arc::clone(&i18n)));
        Self::with_dependencies(backend, Some(handle), i18n)
    }

    /// 使用注入后端构造插件实例（供单元/集成测试装配使用，沿用后端携带的翻译服务）。
    pub fn with_backend(backend: Arc<FileSearchBackend>) -> Self {
        let i18n = Arc::clone(backend.i18n());
        Self::with_dependencies(backend, None, i18n)
    }

    /// 内部统一构造器：初始化元数据、默认回退目录快照与运行状态。
    fn with_dependencies(
        backend: Arc<FileSearchBackend>,
        handle: Option<Arc<PluginHandle>>,
        i18n: Arc<I18nManager>,
    ) -> Self {
        let default_fallback_dirs = handle
            .as_deref()
            .map(default_fallback_directories_from_handle)
            .unwrap_or_default();
        let initial_settings = FileSearchSettings {
            fallback_directories: default_fallback_dirs.clone(),
            ..FileSearchSettings::default()
        };
        Self {
            core: ComponentCore::new(
                FILE_SEARCH_PLUGIN_ID.to_string(),
                t_key!("file-search", "name").to_string(),
                t_key!("file-search", "description").to_string(),
                ComponentType::Plugin,
                40,
            ),
            metadata: PluginMetadata {
                id: FILE_SEARCH_PLUGIN_ID.to_string(),
                name: t_key!("file-search", "name").to_string(),
                version: String::new(),
                description: t_key!("file-search", "description").to_string(),
                author: String::new(),
                trigger_keywords: vec![TRIGGER.to_string()],
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority: 40,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            },
            settings: RwLock::new(initial_settings),
            handle: RwLock::new(handle),
            i18n,
            default_fallback_dirs,
            backend,
            cache: RwLock::new(DualGenPathCache::default()),
            frecency: RwLock::new(FrecencyStore::new(DEFAULT_MAX_FRECENCY_ENTRIES)),
            next_item_id: AtomicU64::new(1),
            last_locale: RwLock::new(get_default_app_language()),
            fallback_sync_seq: Arc::new(AtomicU64::new(0)),
            fallback_sync_done: Arc::new(AtomicU64::new(0)),
            fallback_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// 获取已注入后端协调器的共享引用（供第 2 阶段扩展与测试校验）。
    pub fn backend(&self) -> &Arc<FileSearchBackend> {
        &self.backend
    }

    /// 分配下一个单调递增列表行 ID。
    fn alloc_item_id(&self) -> CandidateId {
        self.next_item_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 获取供非上下文调用（如 `execute_config_action`）使用的本地化语言码。
    fn effective_locale(&self) -> String {
        let lang = self.last_locale.read().clone();
        if lang.is_empty() {
            get_default_app_language()
        } else {
            lang
        }
    }

    /// 构造不可确认的非文件提示行（`actions: vec![]`），通过语义 `target_type` 交由视图层渲染主题自适应矢量图标。
    ///
    /// 参数：`target_type` - 语义目标类型（状态 / 语法提示 / 告警）；`title` - 主标题；
    ///       `subtitle` - 副标题说明；`score` - 展示排序分值。
    /// 返回：不含静态位图请求、动作列表为空的 [`ListItem`]。
    fn make_info_row(
        &self,
        target_type: &str,
        title: String,
        subtitle: String,
        score: f64,
    ) -> ListItem {
        ListItem {
            id: self.alloc_item_id(),
            title,
            subtitle,
            icon: IconRequest::Path(String::new()),
            score,
            actions: Vec::new(),
            target_type: target_type.to_string(),
            user_arg_count: 0,
            has_system_params: false,
            trigger_keywords: vec![TRIGGER.to_string()],
            source_badge: None,
            plugin_trigger: None,
            title_highlights: Vec::new(),
            subtitle_highlights: Vec::new(),
        }
    }

    /// 生成守护进程与宿主版本不一致时的本地化升级提示文案（协议仍兼容时供引导行与设置诊断复用）。
    fn daemon_upgrade_hint(
        &self,
        lang: &str,
        daemon_version: Option<&str>,
        version_mismatch: bool,
    ) -> Option<String> {
        if !version_mismatch {
            return None;
        }
        let daemon_ver = daemon_version.unwrap_or("unknown");
        Some(self.i18n.t_args(
            lang,
            "file-search.daemon.upgradeHint",
            &[
                ("daemon_version", daemon_ver),
                ("host_version", CLIENT_VERSION),
            ],
        ))
    }

    /// 根据轨道状态与守护进程/本地回退摘要生成空查询时的引导与语法提示列表（不触发懒加载）。
    fn build_empty_guidance(
        &self,
        lang: &str,
        track: &BackendTrack,
        status: Option<&StatusResp>,
        fallback_status: &FallbackStatusSummary,
    ) -> Vec<ListItem> {
        let (status_target, status_title, status_sub) = match (track, status) {
            (
                BackendTrack::Daemon {
                    daemon_version,
                    version_mismatch,
                    ..
                },
                Some(resp),
            ) => {
                let any_incomplete = resp
                    .volumes
                    .iter()
                    .any(|v| !matches!(v.status, VolumeStatus::InSync));
                let upgrade_hint =
                    self.daemon_upgrade_hint(lang, daemon_version.as_deref(), *version_mismatch);
                let entries_str = format_grouped_count(resp.total_entries);
                if any_incomplete {
                    (
                        FILE_SEARCH_TARGET_STATUS,
                        self.i18n.t_args(
                            lang,
                            "file-search.guidance.daemonSyncingTitle",
                            &[("entries", entries_str.as_str())],
                        ),
                        upgrade_hint.unwrap_or_else(|| {
                            self.i18n
                                .t(lang, "file-search.guidance.daemonSyncingSubtitle")
                        }),
                    )
                } else {
                    let volumes_str = resp.volumes.len().to_string();
                    (
                        FILE_SEARCH_TARGET_STATUS,
                        self.i18n.t_args(
                            lang,
                            "file-search.guidance.daemonReadyTitle",
                            &[
                                ("volumes", volumes_str.as_str()),
                                ("entries", entries_str.as_str()),
                            ],
                        ),
                        upgrade_hint.unwrap_or_else(|| {
                            self.i18n
                                .t(lang, "file-search.guidance.daemonReadySubtitle")
                        }),
                    )
                }
            }
            (
                BackendTrack::Daemon {
                    server_name,
                    daemon_version,
                    version_mismatch,
                },
                None,
            ) => (
                FILE_SEARCH_TARGET_STATUS,
                self.i18n.t_args(
                    lang,
                    "file-search.guidance.daemonConnectedTitle",
                    &[("server", server_name.as_str())],
                ),
                self.daemon_upgrade_hint(lang, daemon_version.as_deref(), *version_mismatch)
                    .unwrap_or_else(|| {
                        self.i18n
                            .t(lang, "file-search.guidance.daemonConnectedSubtitle")
                    }),
            ),
            (
                BackendTrack::Fallback {
                    incompatible_reason: Some(reason),
                    ..
                },
                _,
            ) => (
                FILE_SEARCH_TARGET_WARNING,
                self.i18n
                    .t(lang, "file-search.guidance.protocolMismatchTitle"),
                reason.clone(),
            ),
            (
                BackendTrack::Fallback {
                    untrusted_reason: Some(reason),
                    ..
                },
                _,
            ) => (
                FILE_SEARCH_TARGET_WARNING,
                self.i18n.t(lang, "file-search.guidance.untrustedPipeTitle"),
                reason.clone(),
            ),
            (
                BackendTrack::Fallback {
                    incompatible_reason: None,
                    untrusted_reason: None,
                },
                _,
            )
            | (BackendTrack::Unprobed, _)
                if fallback_status.active =>
            {
                let dirs_str = fallback_status.watched_dirs.to_string();
                let entries_str = format_grouped_count(fallback_status.total_entries);
                if fallback_status.incomplete {
                    (
                        FILE_SEARCH_TARGET_STATUS,
                        self.i18n.t_args(
                            lang,
                            "file-search.guidance.fallbackSyncingTitle",
                            &[
                                ("dirs", dirs_str.as_str()),
                                ("entries", entries_str.as_str()),
                            ],
                        ),
                        self.i18n
                            .t(lang, "file-search.guidance.fallbackSyncingSubtitle"),
                    )
                } else {
                    (
                        FILE_SEARCH_TARGET_STATUS,
                        self.i18n.t_args(
                            lang,
                            "file-search.guidance.fallbackReadyTitle",
                            &[
                                ("dirs", dirs_str.as_str()),
                                ("entries", entries_str.as_str()),
                            ],
                        ),
                        self.i18n
                            .t(lang, "file-search.guidance.fallbackReadySubtitle"),
                    )
                }
            }
            _ => (
                FILE_SEARCH_TARGET_WARNING,
                self.i18n.t(lang, "file-search.guidance.offlineTitle"),
                self.i18n.t(lang, "file-search.guidance.offlineSubtitle"),
            ),
        };

        let syntax_title = self.i18n.t(lang, "file-search.guidance.syntaxTitle");
        let syntax_sub =
            "*.rs  ·  ext:pdf  ·  size:>10mb  ·  dm:today  ·  path:src  ·  file:  ·  folder:"
                .to_string();

        vec![
            self.make_info_row(status_target, status_title, status_sub, 100.0),
            self.make_info_row(FILE_SEARCH_TARGET_SYNTAX, syntax_title, syntax_sub, 90.0),
        ]
    }

    /// 当非空查询因降级而无结果可用时，返回对用户透明的安全引导提示行（不报错）。
    fn build_unavailable_row(&self, lang: &str, track: &BackendTrack) -> ListItem {
        let (title, subtitle) = match track {
            BackendTrack::Fallback {
                incompatible_reason: Some(reason),
                ..
            } => (
                self.i18n
                    .t(lang, "file-search.unavailable.protocolMismatchTitle"),
                reason.clone(),
            ),
            BackendTrack::Fallback {
                untrusted_reason: Some(reason),
                ..
            } => (
                self.i18n
                    .t(lang, "file-search.unavailable.untrustedPipeTitle"),
                reason.clone(),
            ),
            _ => (
                self.i18n.t(lang, "file-search.unavailable.offlineTitle"),
                self.i18n.t(lang, "file-search.unavailable.offlineSubtitle"),
            ),
        };
        self.make_info_row(FILE_SEARCH_TARGET_WARNING, title, subtitle, 100.0)
    }

    /// 当守护进程响应 `incomplete = true` 时构造醒目但不夺焦点的警告行。
    fn build_incomplete_warning_row(&self, lang: &str, total_matched: u64) -> ListItem {
        let title = self.i18n.t(lang, "file-search.incomplete.title");
        let matched_str = format_grouped_count(total_matched);
        let subtitle = self.i18n.t_args(
            lang,
            "file-search.incomplete.subtitle",
            &[("matched", matched_str.as_str())],
        );
        self.make_info_row(FILE_SEARCH_TARGET_WARNING, title, subtitle, 0.0)
    }

    /// 收集设置页「检查索引状态」的结构化诊断结果（SCM 状态 + Daemon 管道 + 卷摘要/Fallback）。
    async fn handle_check_status(&self, lang: &str) -> ActionFeedbackPayload {
        #[cfg(windows)]
        let scm_summary = match service_ops::query_scm_status(lang, &self.i18n).await {
            Ok(st) => service_ops::format_service_state(st, lang, &self.i18n),
            Err(e) => {
                let err_str = e.to_string();
                self.i18n.t_args(
                    lang,
                    "file-search.status.scmQueryFailed",
                    &[("error", err_str.as_str())],
                )
            }
        };
        #[cfg(not(windows))]
        let scm_summary = self.i18n.t(lang, "file-search.status.nonWindowsScm");

        let (track, status_opt) = self.backend.check_status().await;
        let fallback_summary = self.backend.fallback_status().await;
        let mut details = vec![format!(
            "{}: {}",
            self.i18n.t(lang, "file-search.status.scmLabel"),
            scm_summary
        )];

        match (track, status_opt) {
            (
                BackendTrack::Daemon {
                    server_name,
                    daemon_version,
                    version_mismatch,
                },
                Some(resp),
            ) => {
                details.push(format!(
                    "{}: {} (protocol v{})",
                    self.i18n.t(lang, "file-search.status.daemonLabel"),
                    server_name,
                    resp.protocol_version
                ));
                if let Some(hint) =
                    self.daemon_upgrade_hint(lang, daemon_version.as_deref(), version_mismatch)
                {
                    details.push(hint);
                }
                details.push(format!(
                    "{}: {}",
                    self.i18n.t(lang, "file-search.status.totalEntriesLabel"),
                    resp.total_entries
                ));
                for vol in &resp.volumes {
                    details.push(format!(
                        "  {} -> {:?} ({} entries, gen {})",
                        vol.mount_prefix, vol.status, vol.entry_count, vol.generation
                    ));
                }
                let incomplete = resp
                    .volumes
                    .iter()
                    .any(|v| !matches!(v.status, VolumeStatus::InSync));
                let entries_str = format_grouped_count(resp.total_entries);
                let msg = if version_mismatch {
                    let ver = daemon_version.as_deref().unwrap_or("unknown");
                    self.i18n.t_args(
                        lang,
                        "file-search.status.daemonUpgradeAvailable",
                        &[
                            ("daemon_version", ver),
                            ("host_version", CLIENT_VERSION),
                            ("entries", entries_str.as_str()),
                        ],
                    )
                } else if incomplete {
                    self.i18n.t_args(
                        lang,
                        "file-search.status.daemonSyncing",
                        &[("entries", entries_str.as_str())],
                    )
                } else {
                    let volumes_str = resp.volumes.len().to_string();
                    self.i18n.t_args(
                        lang,
                        "file-search.status.daemonHealthy",
                        &[
                            ("volumes", volumes_str.as_str()),
                            ("entries", entries_str.as_str()),
                        ],
                    )
                };
                ActionFeedbackPayload::ok(msg, details)
            }
            (
                BackendTrack::Daemon {
                    server_name,
                    daemon_version,
                    version_mismatch,
                },
                None,
            ) => {
                details.push(format!("Daemon: {server_name}"));
                if let Some(hint) =
                    self.daemon_upgrade_hint(lang, daemon_version.as_deref(), version_mismatch)
                {
                    details.push(hint);
                }
                ActionFeedbackPayload::ok(
                    self.i18n.t(lang, "file-search.status.daemonNoSnapshot"),
                    details,
                )
            }
            (
                BackendTrack::Fallback {
                    incompatible_reason: Some(reason),
                    ..
                },
                _,
            ) => {
                details.push(reason);
                ActionFeedbackPayload::err(
                    self.i18n.t(lang, "file-search.status.protocolMismatch"),
                    details,
                )
            }
            (
                BackendTrack::Fallback {
                    untrusted_reason: Some(reason),
                    ..
                },
                _,
            ) => {
                details.push(reason);
                ActionFeedbackPayload::err(
                    self.i18n.t(lang, "file-search.status.pipeUntrusted"),
                    details,
                )
            }
            (BackendTrack::Fallback { .. }, _) | (BackendTrack::Unprobed, _) => {
                if fallback_summary.active {
                    details.push(format!(
                        "{}: {} dirs, {} entries",
                        self.i18n.t(lang, "file-search.fallback.label"),
                        fallback_summary.watched_dirs,
                        fallback_summary.total_entries
                    ));
                    if !fallback_summary.note.is_empty() {
                        details.push(fallback_summary.note);
                    }
                } else {
                    details.push(self.i18n.t(lang, "file-search.status.pipeOfflineDetail"));
                }
                ActionFeedbackPayload::ok(
                    self.i18n.t_args(
                        lang,
                        "file-search.status.daemonOffline",
                        &[("scm", scm_summary.as_str())],
                    ),
                    details,
                )
            }
        }
    }
}

impl Default for FileSearchPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Configurable for FileSearchPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::integer(
                "max_results",
                t_key!("file-search", "fields.max_results.label"),
                t_key!("file-search", "fields.max_results.desc"),
            )
            .group(t_key!("file-search", "groups.search"))
            .order(0)
            .min(10.0)
            .max(200.0)
            .step(1.0)
            .default(50)
            .build(),
            SchemaBuilder::integer(
                "debounce_ms",
                t_key!("file-search", "fields.debounce_ms.label"),
                t_key!("file-search", "fields.debounce_ms.desc"),
            )
            .group(t_key!("file-search", "groups.search"))
            .order(1)
            .min(0.0)
            .max(300.0)
            .step(1.0)
            .default(40)
            .build(),
            SchemaBuilder::boolean(
                "enable_pinyin",
                t_key!("file-search", "fields.enable_pinyin.label"),
                t_key!("file-search", "fields.enable_pinyin.desc"),
            )
            .group(t_key!("file-search", "groups.search"))
            .order(2)
            .default(default_enable_pinyin())
            .build(),
            SchemaBuilder::text(
                "action_check_status",
                t_key!("file-search", "fields.action_check_status.label"),
                t_key!("file-search", "fields.action_check_status.desc"),
            )
            .group(t_key!("file-search", "groups.service"))
            .order(0)
            .effect_action(EffectActionBinding {
                action: CONFIG_ACTION_CHECK_STATUS.to_string(),
                component: None,
                field_mapping: Vec::new(),
                transient: true,
            })
            .build(),
            SchemaBuilder::text(
                "action_install_service",
                t_key!("file-search", "fields.action_install_service.label"),
                t_key!("file-search", "fields.action_install_service.desc"),
            )
            .note(t_key!("file-search", "fields.action_install_service.note"))
            .group(t_key!("file-search", "groups.service"))
            .order(1)
            .effect_action(EffectActionBinding {
                action: CONFIG_ACTION_INSTALL_SERVICE.to_string(),
                component: None,
                field_mapping: Vec::new(),
                transient: true,
            })
            .build(),
            SchemaBuilder::text(
                "action_uninstall_service",
                t_key!("file-search", "fields.action_uninstall_service.label"),
                t_key!("file-search", "fields.action_uninstall_service.desc"),
            )
            .group(t_key!("file-search", "groups.service"))
            .order(2)
            .effect_action(EffectActionBinding {
                action: CONFIG_ACTION_UNINSTALL_SERVICE.to_string(),
                component: None,
                field_mapping: Vec::new(),
                transient: true,
            })
            .build(),
            SchemaBuilder::text(
                "action_rebuild_index",
                t_key!("file-search", "fields.action_rebuild_index.label"),
                t_key!("file-search", "fields.action_rebuild_index.desc"),
            )
            .group(t_key!("file-search", "groups.service"))
            .order(3)
            .effect_action(EffectActionBinding {
                action: CONFIG_ACTION_REBUILD_INDEX.to_string(),
                component: None,
                field_mapping: Vec::new(),
                transient: true,
            })
            .build(),
            SchemaBuilder::array(
                "fallback_directories",
                t_key!("file-search", "fields.fallback_directories.label"),
                t_key!("file-search", "fields.fallback_directories.desc"),
            )
            .note(t_key!("file-search", "fields.fallback_directories.note"))
            .group(t_key!("file-search", "groups.fallback"))
            .order(0)
            .primitive_item(PrimitiveType::Path {
                mode: PathMode::Directory,
            })
            .min_items(0)
            .default(json!(self.default_fallback_dirs))
            .build(),
            SchemaBuilder::array(
                "fallback_exclude_dirs",
                t_key!("file-search", "fields.fallback_exclude_dirs.label"),
                t_key!("file-search", "fields.fallback_exclude_dirs.desc"),
            )
            .group(t_key!("file-search", "groups.fallback"))
            .order(1)
            .primitive_item(PrimitiveType::Text)
            .tags_ui()
            .min_items(0)
            .default(json!(default_fallback_exclude_dirs()))
            .build(),
        ]
    }

    fn get_settings(&self) -> Value {
        serde_json::to_value(&*self.settings.read()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: Value) -> Result<(), ConfigError> {
        let has_fallback_dirs_key = settings
            .as_object()
            .is_some_and(|obj| obj.contains_key("fallback_directories"));
        let mut parsed = serde_json::from_value::<FileSearchSettings>(settings)
            .map_err(|e| ConfigError::ValidationFailed(format!("文件搜索配置解析失败: {e}")))?;
        // 仅当持久化对象完全未声明 fallback_directories 键（如旧版配置）时回填默认目录；
        // 用户显式保存的空数组 `[]` 必须严格保留。
        if !has_fallback_dirs_key {
            parsed.fallback_directories = self.default_fallback_dirs.clone();
        }
        *self.settings.write() = parsed;
        Ok(())
    }

    /// 持久化配置生效后异步同步回退目录与排除目录到后端（按序号串行防乱序覆盖）。
    fn on_settings_changed(&self) {
        let (dirs, excludes) = {
            let s = self.settings.read();
            (
                s.fallback_directories.clone(),
                s.fallback_exclude_dirs.clone(),
            )
        };
        let seq = self.fallback_sync_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let sync_seq = Arc::clone(&self.fallback_sync_seq);
        let sync_done = Arc::clone(&self.fallback_sync_done);
        let sync_lock = Arc::clone(&self.fallback_sync_lock);
        let backend = Arc::clone(&self.backend);
        crate::runtime::spawn(async move {
            let _guard = sync_lock.lock().await;
            if sync_seq.load(Ordering::SeqCst) == seq {
                backend.update_fallback_config(dirs, excludes).await;
                sync_done.fetch_max(seq, Ordering::SeqCst);
            }
        });
    }

    fn get_default_settings(&self) -> Value {
        let defaults = FileSearchSettings {
            fallback_directories: self.default_fallback_dirs.clone(),
            ..FileSearchSettings::default()
        };
        serde_json::to_value(defaults).unwrap_or_default()
    }

    fn runtime_state(&self) -> Option<Value> {
        let store = self.frecency.read();
        if store.is_empty() {
            None
        } else {
            Some(store.to_runtime_state())
        }
    }

    fn restore_runtime_state(&self, state: Value) {
        *self.frecency.write() =
            FrecencyStore::from_runtime_state(state, DEFAULT_MAX_FRECENCY_ENTRIES);
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn config_actions(&self) -> Vec<ConfigActionDef> {
        vec![
            ConfigActionDef {
                action: CONFIG_ACTION_CHECK_STATUS.to_string(),
                label: t_key!("file-search", "actions.check_status.label").to_string(),
                description: t_key!("file-search", "actions.check_status.desc").to_string(),
            },
            ConfigActionDef {
                action: CONFIG_ACTION_INSTALL_SERVICE.to_string(),
                label: t_key!("file-search", "actions.install_service.label").to_string(),
                description: t_key!("file-search", "actions.install_service.desc").to_string(),
            },
            ConfigActionDef {
                action: CONFIG_ACTION_UNINSTALL_SERVICE.to_string(),
                label: t_key!("file-search", "actions.uninstall_service.label").to_string(),
                description: t_key!("file-search", "actions.uninstall_service.desc").to_string(),
            },
            ConfigActionDef {
                action: CONFIG_ACTION_REBUILD_INDEX.to_string(),
                label: t_key!("file-search", "actions.rebuild_index.label").to_string(),
                description: t_key!("file-search", "actions.rebuild_index.desc").to_string(),
            },
        ]
    }

    async fn execute_config_action(&self, action: &str, _params: &Value) -> Result<Value, String> {
        let lang = self.effective_locale();
        match action {
            CONFIG_ACTION_CHECK_STATUS => Ok(self.handle_check_status(&lang).await.into_json()),
            CONFIG_ACTION_INSTALL_SERVICE => {
                let feedback = service_ops::install_service(&lang, &self.i18n).await;
                self.backend.invalidate_daemon().await;
                if feedback.success {
                    let _ = self.backend.check_status().await;
                }
                Ok(feedback.into_json())
            }
            CONFIG_ACTION_UNINSTALL_SERVICE => {
                let feedback = service_ops::uninstall_service(&lang, &self.i18n).await;
                self.backend.invalidate_daemon().await;
                Ok(feedback.into_json())
            }
            CONFIG_ACTION_REBUILD_INDEX => Ok(self.backend.rebuild_index(&lang).await.into_json()),
            _ => Err(format!("Unknown config action: {action}")),
        }
    }

    /// 响应插件启用状态变化（幂等）：禁用时立即释放本地回退引擎与缓存会话，启用时保持懒加载。
    async fn on_enabled_changed(&self, enabled: bool) {
        self.backend.on_enabled_changed(enabled).await;
    }

    /// 应用退出前在 1.5 秒快照预算内刷新本地回退快照，为 2 秒总停机预算预留 500ms 停用监听线程。
    async fn shutdown(&self) {
        self.backend
            .shutdown(std::time::Duration::from_millis(1500))
            .await;
    }
}

#[async_trait]
impl Plugin for FileSearchPlugin {
    fn interaction_policy(&self) -> PanelInteraction {
        let debounce_ms = self.settings.read().debounce_ms.min(300);
        PanelInteraction {
            query_trigger: PanelQueryTrigger::OnInput,
            query_debounce_ms: debounce_ms,
            bindings: Vec::new(),
        }
    }

    /// 保存宿主服务句柄、记录界面语言与 `<AppCacheDir>/file-search/local.zlfs.zst` 路径
    /// 并同步内存回退配置（严禁同步 Pipe IO、提前扫盘或覆写已保存的回退目录）。
    async fn init(
        &self,
        ctx: &PluginContext,
        handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        let effective_handle = match handle {
            Some(h) => {
                *self.handle.write() = Some(Arc::clone(&h));
                Some(h)
            }
            None => self.handle.read().clone(),
        };
        if let Some(h) = effective_handle.as_ref()
            && let Ok(cache_root) = h.resolve_path(KnownPath::AppCacheDir)
        {
            let trimmed = cache_root.trim();
            if !trimmed.is_empty() {
                let snapshot_path = PathBuf::from(trimmed)
                    .join("file-search")
                    .join("local.zlfs.zst");
                self.backend.set_fallback_snapshot_path(snapshot_path);
            }
        }
        if !ctx.locale.is_empty() {
            *self.last_locale.write() = ctx.locale.clone();
        }
        let seq = self.fallback_sync_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _sync_guard = self.fallback_sync_lock.lock().await;
        if self.fallback_sync_seq.load(Ordering::SeqCst) == seq {
            let (dirs, excludes) = {
                let s = self.settings.read();
                (
                    s.fallback_directories.clone(),
                    s.fallback_exclude_dirs.clone(),
                )
            };
            self.backend.update_fallback_config(dirs, excludes).await;
            self.fallback_sync_done.fetch_max(seq, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        if !ctx.locale.is_empty() {
            *self.last_locale.write() = ctx.locale.clone();
        }
        let lang = if ctx.locale.is_empty() {
            self.effective_locale()
        } else {
            ctx.locale.clone()
        };
        let (max_results, enable_pinyin) = {
            let s = self.settings.read();
            (s.max_results.clamp(10, 200), s.enable_pinyin)
        };
        let term = query.search_term.trim();

        if term.is_empty() {
            let (track, status) = self.backend.status_for_empty_query().await;
            let fallback_status = self.backend.fallback_status().await;
            return Ok(QueryResponse::List {
                results: self.build_empty_guidance(
                    &lang,
                    &track,
                    status.as_ref(),
                    &fallback_status,
                ),
            });
        }

        let has_explicit_sort = filesearch_core::ranking::has_explicit_sort_directive(term);
        let (sort_mode, fetch_limit) = if has_explicit_sort {
            (SortMode::Explicit, max_results)
        } else {
            (
                SortMode::LauncherRelevance,
                max_results.saturating_mul(2).max(100),
            )
        };

        let preempt = ctx.query_channel == QueryChannel::Ui;
        match self
            .backend
            .query(term, fetch_limit, sort_mode, enable_pinyin, preempt)
            .await
        {
            BackendQueryOutcome::Results {
                cancelled: true, ..
            } => Ok(QueryResponse::Empty),
            BackendQueryOutcome::Results {
                mut resp,
                cancelled: false,
            } => {
                let item_scores: Vec<f64> = if has_explicit_sort {
                    // 显式 `sort:` 指令：严格保持引擎原始排序，禁止 Frecency 重排，仅按 max_results 截断。
                    resp.hits.truncate(max_results as usize);
                    resp.hits
                        .iter()
                        .enumerate()
                        .map(|(idx, _)| 1000.0 - (idx as f64) * 0.001)
                        .collect()
                } else {
                    let now_secs = now_unix_secs();
                    let frecency = self.frecency.read();
                    let mut fused: Vec<(f64, SearchHit)> = resp
                        .hits
                        .into_iter()
                        .map(|hit| {
                            let boost = frecency.boost_for(&hit.path, now_secs);
                            (f64::from(hit.match_score) + boost, hit)
                        })
                        .collect();
                    drop(frecency);

                    fused.sort_by(|(sa, ha), (sb, hb)| {
                        sb.total_cmp(sa)
                            .then_with(|| filesearch_core::ranking::compare_relevance_hits(ha, hb))
                    });
                    fused.truncate(max_results as usize);

                    resp.hits = Vec::with_capacity(fused.len());
                    let mut scores = Vec::with_capacity(fused.len());
                    for (idx, (total, hit)) in fused.into_iter().enumerate() {
                        scores.push(1000.0 + total - (idx as f64) * 0.001);
                        resp.hits.push(hit);
                    }
                    scores
                };

                let total = resp.hits.len();
                let parsed_query = parse_query_at(term, false, &UtcClock).ok();
                let entry_targets: Vec<(PathBuf, bool)> = resp
                    .hits
                    .iter()
                    .map(|hit| (PathBuf::from(&hit.path), hit.is_dir))
                    .collect();
                let runas_flags = resolve_runas_flags_batch(&entry_targets).await;
                let mut items = Vec::with_capacity(total + usize::from(resp.incomplete));
                let mut cache_entries = Vec::with_capacity(total);

                for (idx, (hit, (full_path, _is_dir))) in
                    resp.hits.iter().zip(entry_targets).enumerate()
                {
                    let id = self.alloc_item_id();
                    let title = if hit.name.is_empty() {
                        hit.path.clone()
                    } else {
                        hit.name.clone()
                    };
                    let (subtitle, parent_dir) = format_hit_subtitle_parts(hit);
                    let (title_highlights, subtitle_highlights) = if let Some(ref parsed) =
                        parsed_query
                        && !hit.name.is_empty()
                    {
                        let (title_spans, sub_spans) = compute_file_hit_highlights(
                            parsed,
                            enable_pinyin,
                            &title,
                            &parent_dir,
                            hit.matched_via_pinyin,
                        );
                        (
                            byte_spans_to_highlights(title_spans),
                            byte_spans_to_highlights(sub_spans),
                        )
                    } else {
                        (Vec::new(), Vec::new())
                    };
                    let icon = icon_for_entry(&full_path, hit.is_dir);
                    let actions = build_actions_for_entry(runas_flags[idx]);
                    let target_type = if hit.is_dir {
                        TargetType::Path.as_str()
                    } else {
                        TargetType::File.as_str()
                    };
                    let score = item_scores[idx];

                    items.push(ListItem {
                        id,
                        title,
                        subtitle,
                        icon,
                        score,
                        actions,
                        target_type: target_type.to_string(),
                        user_arg_count: 0,
                        has_system_params: false,
                        trigger_keywords: vec![TRIGGER.to_string()],
                        source_badge: None,
                        plugin_trigger: None,
                        title_highlights,
                        subtitle_highlights,
                    });
                    cache_entries.push((id, full_path));
                }

                // 仅 GUI 当前最新查询才更新双代路径缓存，CLI 只读辅助请求不得污染 GUI 候选项。
                if ctx.is_query_current() && ctx.query_channel == QueryChannel::Ui {
                    self.cache.write().insert_generation(cache_entries);
                }

                if resp.incomplete {
                    items.push(self.build_incomplete_warning_row(&lang, resp.total_matched));
                }

                Ok(QueryResponse::List { results: items })
            }
            BackendQueryOutcome::InvalidQuery { message } => Ok(QueryResponse::List {
                results: vec![self.make_info_row(
                    FILE_SEARCH_TARGET_WARNING,
                    self.i18n.t(&lang, "file-search.query.invalidSyntaxTitle"),
                    message,
                    100.0,
                )],
            }),
            BackendQueryOutcome::Unavailable { track } => Ok(QueryResponse::List {
                results: vec![self.build_unavailable_row(&lang, &track)],
            }),
        }
    }

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: Value,
    ) -> Result<(), PluginError> {
        let candidate_id = payload
            .get("candidate_id")
            .and_then(|value| value.as_u64())
            .ok_or_else(|| PluginError::ActionFailed("缺少候选项标识 candidate_id".to_string()))?;

        let path = self.cache.read().resolve(candidate_id).ok_or_else(|| {
            PluginError::ActionFailed(format!("文件候选项已过期或不存在: id={candidate_id}"))
        })?;
        let handle = self
            .handle
            .read()
            .clone()
            .ok_or_else(|| PluginError::ActionFailed("插件服务句柄不可用".to_string()))?;

        let path_str = path.to_string_lossy().into_owned();
        match action_id {
            ACTION_FILE_SEARCH_COPY_PATH => handle
                .set_clipboard_text(&path_str)
                .map_err(|e| PluginError::ActionFailed(format!("复制路径失败: {e}"))),
            ACTION_OPEN => {
                let meta = stat_existing_target(&path).await?;
                let target = if meta.is_dir() {
                    OpenTarget::Folder(path_str.clone())
                } else {
                    OpenTarget::File(path_str.clone())
                };
                handle
                    .shell_open(target)
                    .await
                    .map_err(|e| PluginError::ActionFailed(format!("打开目标失败: {e}")))?;
                self.frecency.write().record(&path_str, now_unix_secs());
                Ok(())
            }
            ACTION_FILE_SEARCH_REVEAL => {
                let _ = stat_existing_target(&path).await?;
                handle
                    .shell_open_folder(&path_str)
                    .await
                    .map_err(|e| PluginError::ActionFailed(format!("打开所在文件夹失败: {e}")))?;
                self.frecency.write().record(&path_str, now_unix_secs());
                Ok(())
            }
            ACTION_FILE_SEARCH_RUN_AS_ADMIN => {
                let meta = stat_existing_target(&path).await?;
                if !is_runas_supported_with_meta(&path, &meta) {
                    return Err(PluginError::ActionFailed(format!(
                        "该文件类型不支持以管理员身份运行: {path_str}"
                    )));
                }
                handle
                    .shell_execute_elevation(&path_str)
                    .await
                    .map_err(|e| PluginError::ActionFailed(format!("管理员提权运行失败: {e}")))
            }
            _ => Err(PluginError::ActionFailed(format!(
                "Unknown action: {action_id}"
            ))),
        }
    }
}

/// 将非负整数格式化为千分位逗号分组字符串（如 `797212` → `"797,212"`），提升大数扫读清晰度。
///
/// 参数：`value` - 待格式化的条数或命中计数。
/// 返回：千分位分隔后的十进制字符串。
fn format_grouped_count(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// 获取当前系统 Unix 时间戳（秒），用于 Frecency 记录与时间衰减计算。
fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 异步探测目标文件或文件夹元数据，避免在 Tokio 异步工作线程上同步阻塞 `exists()` / `is_dir()`。
async fn stat_existing_target(path: &Path) -> Result<std::fs::Metadata, PluginError> {
    tokio::fs::metadata(path).await.map_err(|_| {
        PluginError::ActionFailed(format!(
            "目标文件或文件夹不存在: {}",
            path.to_string_lossy()
        ))
    })
}

/// 构造文件搜索插件的面板策略（动作快捷键变更后立即重查刷新列表）。
///
/// 返回：供 `file-search` `BuiltinPluginSpec` 注入的 `BuiltinPanelPolicy`。
fn file_search_panel_policy() -> BuiltinPanelPolicy {
    BuiltinPanelPolicy {
        initial_placeholder: None,
        loading_predicate: None,
        refresh_on_hotkey_change: true,
    }
}

/// 内置插件工厂函数：构造 `FileSearchPlugin` 并返回带面板策略的 `BuiltinPluginSpec` 供 `inventory` 自动注册。
fn build_file_search_plugin(ctx: &InventoryContext) -> BuiltinPluginSpec {
    let plugin = Arc::new(FileSearchPlugin::with_context(
        ctx.get_handle("file-search"),
        ctx.i18n_manager(),
    ));
    let metadata = plugin.metadata.clone();
    let configurable: Arc<dyn Configurable> = plugin.clone();
    let plugin: Arc<dyn Plugin> = plugin;
    BuiltinPluginSpec::new(configurable, plugin, metadata)
        .with_panel_policy(file_search_panel_policy())
}

::inventory::submit! {
    PluginEntry {
        component_id: "file-search",
        priority: 40,
        factory: build_file_search_plugin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin_plugin::triggerable::file_search::backend::{
        AsyncPipeStream, ConnectFailure, PipeConnector,
    };
    use crate::builtin_plugin::triggerable::file_search::icon::icon_for_entry;
    use filesearch_core::filetime::FILETIME_UNIX_EPOCH;
    use filesearch_core::proto::{
        ClientMessage, FrameDecoder, HandshakeResp, PROTOCOL_VERSION, QueryResp, ServerMessage,
        decode_client_payload, encode_server_frame,
    };
    use hare_plugin_api::host::OpenTarget;
    use hare_plugin_api::mock::helpers::mock_plugin_handle_recording;
    use hare_plugin_api::services::IconRequest;
    use hare_plugin_api::{QueryChannel, QueryRevisionGate};
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicU64;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// 测试桩：返回不兼容协议版本握手响应，用于验证降级分支（仅限本文件测试）。
    struct IncompatibleHandshakeConnector;

    #[async_trait]
    impl PipeConnector for IncompatibleHandshakeConnector {
        async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
            let (client, mut server) = tokio::io::duplex(4096);
            crate::runtime::spawn(async move {
                let mut decoder = FrameDecoder::new();
                let mut buf = [0u8; 1024];
                if let Ok(n) = server.read(&mut buf).await
                    && let Ok(frames) = decoder.push_and_drain(&buf[..n])
                    && let Some(payload) = frames.first()
                    && let Ok(ClientMessage::Handshake(_)) = decode_client_payload(payload)
                {
                    let resp = ServerMessage::Handshake(HandshakeResp {
                        server_version: PROTOCOL_VERSION + 1,
                        accepted: false,
                        server_name: "hare-fs-daemon-future".to_string(),
                    });
                    if let Ok(frame) = encode_server_frame(&resp) {
                        let _ = server.write_all(&frame).await;
                    }
                }
            });
            Ok(Box::new(client))
        }
    }

    /// 测试桩：返回预设命中结果与 `incomplete` 标记的内存守护进程连接器（仅限本文件测试）。
    struct ReadyMockDaemonConnector {
        /// 模拟守护进程每次查询返回的文件/目录命中集合。
        hits: Vec<SearchHit>,
        /// 是否携带索引未完成警告标记。
        incomplete: bool,
    }

    #[async_trait]
    impl PipeConnector for ReadyMockDaemonConnector {
        async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
            let (client, mut server) = tokio::io::duplex(8192);
            let hits = self.hits.clone();
            let incomplete = self.incomplete;
            crate::runtime::spawn(async move {
                let mut decoder = FrameDecoder::new();
                let mut buf = [0u8; 2048];
                while let Ok(n) = server.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                        break;
                    };
                    for payload in frames {
                        match decode_client_payload(&payload) {
                            Ok(ClientMessage::Handshake(_)) => {
                                let frame =
                                    encode_server_frame(&ServerMessage::Handshake(HandshakeResp {
                                        server_version: PROTOCOL_VERSION,
                                        accepted: true,
                                        server_name: "mock-daemon-v1".to_string(),
                                    }))
                                    .unwrap();
                                let _ = server.write_all(&frame).await;
                            }
                            Ok(ClientMessage::Query(req)) => {
                                let frame = encode_server_frame(&ServerMessage::Query(QueryResp {
                                    query_id: req.query_id,
                                    total_matched: hits.len() as u64,
                                    hits: hits.clone(),
                                    incomplete,
                                    elapsed_us: 42,
                                }))
                                .unwrap();
                                let _ = server.write_all(&frame).await;
                            }
                            Ok(ClientMessage::Status(_)) => {
                                let frame =
                                    encode_server_frame(&ServerMessage::Status(StatusResp {
                                        protocol_version: PROTOCOL_VERSION,
                                        volumes: Vec::new(),
                                        total_entries: hits.len() as u64,
                                    }))
                                    .unwrap();
                                let _ = server.write_all(&frame).await;
                            }
                            Ok(ClientMessage::Rescan(_)) => {
                                let frame = encode_server_frame(&ServerMessage::Rescan(
                                    filesearch_core::proto::RescanResp {
                                        accepted: true,
                                        message: Some("rescan started".to_string()),
                                    },
                                ))
                                .unwrap();
                                let _ = server.write_all(&frame).await;
                            }
                            _ => {}
                        }
                    }
                }
            });
            Ok(Box::new(client))
        }
    }

    #[test]
    fn icon_strategy_uses_extension_for_regular_files_and_folders_and_path_only_for_executables() {
        assert_eq!(
            icon_for_entry(Path::new(r"C:\Work"), true),
            IconRequest::Extension("folder".into())
        );
        assert_eq!(
            icon_for_entry(Path::new(r"C:\Work\dir.exe"), true),
            IconRequest::Extension("folder".into())
        );
        assert_eq!(
            icon_for_entry(Path::new(r"C:\Work\report.PDF"), false),
            IconRequest::Extension(".pdf".into())
        );
        assert_eq!(
            icon_for_entry(Path::new(r"C:\Work\README"), false),
            IconRequest::Extension("".into())
        );
        assert_eq!(
            icon_for_entry(Path::new(r"C:\Work\trailing."), false),
            IconRequest::Extension("".into())
        );
        for ext_path in [
            r"C:\App\tool.exe",
            r"C:\App\a.lnk",
            r"C:\App\icon.ICO",
            r"C:\App\site.url",
            r"C:\App\setup.msi",
            r"C:\App\app.appref-ms",
        ] {
            assert_eq!(
                icon_for_entry(Path::new(ext_path), false),
                IconRequest::Path(ext_path.into()),
                "failed for {ext_path}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn run_as_admin_action_attached_only_to_native_runas_extensions() {
        for runas_path in [
            r"C:\App\tool.exe",
            r"C:\App\script.BAT",
            r"C:\App\run.cmd",
            r"C:\App\dos.COM",
        ] {
            let actions = actions_for_entry(Path::new(runas_path), false);
            let ids: Vec<_> = actions.iter().map(|a| a.id.as_str()).collect();
            assert_eq!(
                ids,
                vec!["open", "reveal", "copy_path", "run_as_admin"],
                "unexpected actions for {runas_path}"
            );
            assert!(actions[0].is_default && actions[0].shortcut_key == "Enter");
            assert_eq!(actions[1].shortcut_key, "Ctrl+Enter");
            assert_eq!(actions[2].shortcut_key, "Ctrl+Shift+C");
            assert_eq!(actions[3].shortcut_key, "Alt+Enter");
            assert!(!actions[3].is_default);
        }

        for (non_runas, is_dir) in [
            (r"C:\Docs\report.pdf", false),
            (r"C:\Scripts\check.ps1", false),
            (r"C:\Install\pkg.msi", false),
            (r"C:\Folder.exe", true),
        ] {
            let actions = actions_for_entry(Path::new(non_runas), is_dir);
            let ids: Vec<_> = actions.iter().map(|a| a.id.as_str()).collect();
            assert_eq!(
                ids,
                vec!["open", "reveal", "copy_path"],
                "run_as_admin must not be attached to {non_runas}"
            );
        }
    }

    /// 写入测试用可执行文件（在 Unix 下同步赋予 `0o755` 执行权限）。
    fn write_test_executable(path: &Path) {
        std::fs::write(path, b"MZ").expect("write dummy exe");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn file_search_actions_align_copy_path_to_ctrl_shift_c() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let exec_file = temp.path().join("tool.exe");
        write_test_executable(&exec_file);

        let actions = actions_for_entry(&exec_file, false);
        let reveal = actions
            .iter()
            .find(|a| a.id == ACTION_FILE_SEARCH_REVEAL)
            .unwrap();
        let copy_path = actions
            .iter()
            .find(|a| a.id == ACTION_FILE_SEARCH_COPY_PATH)
            .unwrap();
        assert_eq!(reveal.shortcut_key, "Ctrl+Enter");
        assert_eq!(copy_path.shortcut_key, "Ctrl+Shift+C");
        #[cfg(not(target_os = "macos"))]
        {
            let run_as_admin = actions
                .iter()
                .find(|a| a.id == ACTION_FILE_SEARCH_RUN_AS_ADMIN)
                .expect("run_as_admin must exist on Windows/Linux");
            assert_eq!(run_as_admin.shortcut_key, "Alt+Enter");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn is_runas_supported_checks_unix_exec_bit() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("create tempdir");
        let file = temp.path().join("script.sh");
        std::fs::write(&file, b"#!/bin/sh\n").unwrap();
        assert!(!is_runas_supported(&file, false));

        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&file, perms).unwrap();
        assert!(is_runas_supported(&file, false));

        let dir = temp.path().join("subdir");
        std::fs::create_dir(&dir).unwrap();
        assert!(!is_runas_supported(&dir, true));
    }

    #[tokio::test]
    async fn execute_action_resolves_previous_generation_candidate_and_fails_cleanly_on_missing_path()
     {
        let temp = tempfile::tempdir().expect("create tempdir");
        let vanished = temp.path().join("vanished.txt");
        let live_file = temp.path().join("present.txt");
        std::fs::write(&live_file, b"ok").expect("write temp file");

        let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(IncompatibleHandshakeConnector),
        ));
        let plugin = FileSearchPlugin::with_backend(backend);
        let (handle, shell, clipboard) = mock_plugin_handle_recording();
        let mut ctx = PluginContext::new("trace-1");
        ctx.locale = "en".to_string();
        plugin.init(&ctx, Some(handle)).await.expect("init ok");

        // Seed dual-gen cache: gen 1 id=10 -> vanished; gen 2 id=20 -> live_file.
        {
            let mut cache = plugin.cache.write();
            cache.insert_generation([(10, vanished.clone())]);
            cache.insert_generation([(20, live_file.clone())]);
        }

        let err = plugin
            .execute_action(&ctx, ACTION_OPEN, json!({ "candidate_id": 10 }))
            .await
            .expect_err("missing path in gen 1 must fail cleanly");
        assert!(matches!(err, PluginError::ActionFailed(_)));

        // copy_path works even when file has disappeared since cached path string is sufficient.
        plugin
            .execute_action(
                &ctx,
                ACTION_FILE_SEARCH_COPY_PATH,
                json!({ "candidate_id": 10 }),
            )
            .await
            .expect("copy_path succeeds for prev generation");
        assert_eq!(
            clipboard.writes.lock().as_slice(),
            &[vanished.to_string_lossy().into_owned()]
        );

        // open on gen 2 existing file delegates to PluginHandle::shell_open.
        plugin
            .execute_action(&ctx, ACTION_OPEN, json!({ "candidate_id": 20 }))
            .await
            .expect("open succeeds for current generation live file");
        {
            let opens = shell.opens.lock();
            assert_eq!(opens.len(), 1);
            assert!(matches!(
                &opens[0],
                OpenTarget::File(p) if p == &live_file.to_string_lossy()
            ));
        }

        // open on directory delegates to OpenTarget::Folder, reveal and run_as_admin succeed on valid targets.
        let sub_dir = temp.path().join("folder");
        std::fs::create_dir(&sub_dir).expect("create dir");
        let exe_file = temp.path().join("tool.exe");
        write_test_executable(&exe_file);
        {
            let mut cache = plugin.cache.write();
            cache.insert_generation([(21, sub_dir.clone()), (22, exe_file.clone())]);
        }
        plugin
            .execute_action(&ctx, ACTION_OPEN, json!({ "candidate_id": 21 }))
            .await
            .expect("open dir succeeds");
        {
            let opens = shell.opens.lock();
            assert_eq!(opens.len(), 2);
            assert!(matches!(
                &opens[1],
                OpenTarget::Folder(p) if p == &sub_dir.to_string_lossy()
            ));
        }
        plugin
            .execute_action(
                &ctx,
                ACTION_FILE_SEARCH_REVEAL,
                json!({ "candidate_id": 22 }),
            )
            .await
            .expect("reveal succeeds on existing file");
        #[cfg(not(target_os = "macos"))]
        plugin
            .execute_action(
                &ctx,
                ACTION_FILE_SEARCH_RUN_AS_ADMIN,
                json!({ "candidate_id": 22 }),
            )
            .await
            .expect("run_as_admin succeeds on .exe");

        // Re-seed vanished + live_file for missing/non-runas checks and gen-3 eviction test.
        {
            let mut cache = plugin.cache.write();
            cache.insert_generation([(10, vanished.clone())]);
            cache.insert_generation([(20, live_file.clone())]);
        }

        let reveal_missing = plugin
            .execute_action(
                &ctx,
                ACTION_FILE_SEARCH_REVEAL,
                json!({ "candidate_id": 10 }),
            )
            .await
            .expect_err("reveal must fail cleanly when target vanished");
        assert!(matches!(reveal_missing, PluginError::ActionFailed(_)));

        // run_as_admin on non-executable .txt fails cleanly.
        let runas_err = plugin
            .execute_action(
                &ctx,
                ACTION_FILE_SEARCH_RUN_AS_ADMIN,
                json!({ "candidate_id": 20 }),
            )
            .await
            .expect_err("run_as_admin must reject .txt");
        assert!(matches!(runas_err, PluginError::ActionFailed(_)));

        // Advancing gen 3 evicts gen 1.
        {
            let mut cache = plugin.cache.write();
            cache.insert_generation([(30, live_file.clone())]);
        }
        let evicted = plugin
            .execute_action(&ctx, ACTION_OPEN, json!({ "candidate_id": 10 }))
            .await
            .expect_err("gen 3 must evict gen 1");
        assert!(matches!(evicted, PluginError::ActionFailed(_)));
    }

    #[tokio::test]
    async fn empty_query_returns_status_guidance_and_incompatible_protocol_degrades_safely() {
        let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(IncompatibleHandshakeConnector),
        ));
        let plugin = FileSearchPlugin::with_backend(backend);
        let (handle, _, _) = mock_plugin_handle_recording();
        let mut ctx = PluginContext::new("trace-empty");
        ctx.locale = "en".to_string();
        plugin.init(&ctx, Some(handle)).await.expect("init ok");

        let empty_resp = plugin
            .query(
                &ctx,
                &Query {
                    id: "q1".into(),
                    raw_query: "f ".into(),
                    search_term: String::new(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("empty query must succeed");
        match empty_resp {
            QueryResponse::List { results } => {
                assert!(
                    !results.is_empty(),
                    "empty query should return status guidance"
                );
                assert!(results.iter().all(|r| r.actions.is_empty()));
            }
            other => panic!("expected QueryResponse::List, got {other:?}"),
        }

        // Now issue a real query when handshake fails with unsupported protocol version:
        // must degrade safely to Ok(QueryResponse::List { .. }) rather than returning Err.
        let query_resp = plugin
            .query(
                &ctx,
                &Query {
                    id: "q2".into(),
                    raw_query: "f report".into(),
                    search_term: "report".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("incompatible protocol must not error out queries");
        match query_resp {
            QueryResponse::List { results } => {
                assert!(!results.is_empty());
                assert!(results.iter().all(|r| r.actions.is_empty()));
            }
            other => panic!("expected degraded List response, got {other:?}"),
        }
        assert!(matches!(
            plugin.backend().track_snapshot(),
            BackendTrack::Fallback {
                incompatible_reason: Some(_),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn query_formats_subtitles_incomplete_warning_and_gates_cache_to_current_ui() {
        let modified = FILETIME_UNIX_EPOCH + 1_700_000_000 * 10_000_000;
        let expected_date = format_modified_date(modified);
        #[cfg(windows)]
        let work_dir = PathBuf::from(r"C:\Work");
        #[cfg(not(windows))]
        let work_dir = PathBuf::from("/Work");
        let work_dir_text = work_dir.to_string_lossy().into_owned();
        let notes_path = work_dir.join("notes.pdf");
        let subdir_path = work_dir.join("SubDir");

        let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(ReadyMockDaemonConnector {
                hits: vec![
                    SearchHit {
                        path: notes_path.to_string_lossy().into_owned(),
                        name: "notes.pdf".into(),
                        is_dir: false,
                        size: Some(1536),
                        modified_ft: Some(modified),
                        match_score: 10,
                        matched_via_pinyin: false,
                    },
                    SearchHit {
                        path: subdir_path.to_string_lossy().into_owned(),
                        name: "SubDir".into(),
                        is_dir: true,
                        size: Some(4096),
                        modified_ft: Some(modified),
                        match_score: 5,
                        matched_via_pinyin: false,
                    },
                ],
                incomplete: true,
            }),
        ));
        let plugin = FileSearchPlugin::with_backend(backend);
        let (handle, _, _) = mock_plugin_handle_recording();

        let mut ui_ctx = PluginContext::new("ui-trace");
        ui_ctx.locale = "en".to_string();
        ui_ctx.query_channel = QueryChannel::Ui;
        plugin.init(&ui_ctx, Some(handle)).await.unwrap();

        // First seed cache with a UI query.
        let resp = plugin
            .query(
                &ui_ctx,
                &Query {
                    id: "1".into(),
                    raw_query: "f notes".into(),
                    search_term: "notes".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();

        let (file_id, dir_id) = match resp {
            QueryResponse::List { results } => {
                // 2 hits + 1 incomplete warning row at the bottom.
                assert_eq!(results.len(), 3);
                assert_eq!(results[0].title, "notes.pdf");
                assert!(results[0].subtitle.contains(&work_dir_text));
                assert!(results[0].subtitle.contains("1.5 KB"));
                assert!(results[0].subtitle.contains(&expected_date));
                assert_eq!(results[0].icon, IconRequest::Extension(".pdf".into()));

                assert_eq!(results[1].title, "SubDir");
                assert!(!results[1].subtitle.contains("KB"));
                assert!(results[1].subtitle.contains(&expected_date));
                assert_eq!(results[1].icon, IconRequest::Extension("folder".into()));

                assert!(results[2].actions.is_empty());
                assert!(results[2].title.to_lowercase().contains("incomplete"));
                (results[0].id, results[1].id)
            }
            other => panic!("expected List, got {other:?}"),
        };
        assert_ne!(file_id, dir_id);

        // CLI query must NOT overwrite UI DualGenPathCache.
        let mut cli_ctx = PluginContext::new("cli-trace");
        cli_ctx.query_channel = QueryChannel::Cli;
        let _ = plugin
            .query(
                &cli_ctx,
                &Query {
                    id: "2".into(),
                    raw_query: "f notes".into(),
                    search_term: "notes".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            plugin.cache.read().resolve(file_id),
            Some(notes_path.clone())
        );

        // Stale UI query revision must NOT overwrite cache either.
        let latest = Arc::new(AtomicU64::new(5));
        ui_ctx.set_query_revision_gate(QueryRevisionGate::new(4, latest));
        let _ = plugin
            .query(
                &ui_ctx,
                &Query {
                    id: "3".into(),
                    raw_query: "f notes".into(),
                    search_term: "notes".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(plugin.cache.read().resolve(file_id), Some(notes_path));
    }

    #[tokio::test]
    async fn query_computes_phase2_title_and_scoped_subtitle_highlights() {
        let modified = FILETIME_UNIX_EPOCH + 1_700_000_000 * 10_000_000;
        #[cfg(windows)]
        let parent_dir = r"C:\dev\core";
        #[cfg(not(windows))]
        let parent_dir = "/dev/core";
        let full_path = PathBuf::from(parent_dir).join("main.rs");

        let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(ReadyMockDaemonConnector {
                hits: vec![SearchHit {
                    path: full_path.to_string_lossy().into_owned(),
                    name: "main.rs".into(),
                    is_dir: false,
                    size: Some(1228),
                    modified_ft: Some(modified),
                    match_score: 100,
                    matched_via_pinyin: false,
                }],
                incomplete: true,
            }),
        ));
        let plugin = FileSearchPlugin::with_backend(backend);
        let (handle, _, _) = mock_plugin_handle_recording();

        let mut ctx = PluginContext::new("hl-trace");
        ctx.locale = "en".to_string();
        ctx.query_channel = QueryChannel::Ui;
        plugin.init(&ctx, Some(handle)).await.unwrap();

        let resp = plugin
            .query(
                &ctx,
                &Query {
                    id: "hl-1".into(),
                    raw_query: "f path:core main".into(),
                    search_term: "path:core main".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();

        let QueryResponse::List { results } = resp else {
            panic!("expected List response");
        };
        assert_eq!(results.len(), 2);
        let hit_item = &results[0];
        assert_eq!(hit_item.title_highlights.len(), 1);
        let ts = hit_item.title_highlights[0];
        assert_eq!(&hit_item.title[ts.start as usize..ts.end as usize], "main");
        assert_eq!(hit_item.subtitle_highlights.len(), 1);
        let ss = hit_item.subtitle_highlights[0];
        assert!(ss.end as usize <= parent_dir.len());
        assert_eq!(
            &hit_item.subtitle[ss.start as usize..ss.end as usize],
            "core"
        );
        assert!(results[1].title_highlights.is_empty());
        assert!(results[1].subtitle_highlights.is_empty());
    }

    #[tokio::test]
    async fn settings_actions_emit_feedback_without_mutating_settings_and_debounce_updates_policy()
    {
        let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(ReadyMockDaemonConnector {
                hits: Vec::new(),
                incomplete: false,
            }),
        ));
        let plugin = FileSearchPlugin::with_backend(backend);
        let mut ctx = PluginContext::new("cfg-trace");
        ctx.locale = "en".to_string();
        plugin
            .init(&ctx, Some(mock_plugin_handle_recording().0))
            .await
            .unwrap();

        let before = plugin.get_settings();
        plugin
            .apply_settings(json!({
                "max_results": 80,
                "debounce_ms": 120,
                "fallback_directories": [r"C:\Docs"],
                "fallback_exclude_dirs": [".git", "target"],
            }))
            .await
            .expect("apply_settings succeeds");
        let after_apply = plugin.get_settings();
        assert_eq!(after_apply["max_results"], 80);
        assert_eq!(after_apply["debounce_ms"], 120);
        assert_eq!(
            plugin.interaction_policy(),
            PanelInteraction {
                query_trigger: PanelQueryTrigger::OnInput,
                query_debounce_ms: 120,
                bindings: Vec::new(),
            }
        );
        assert_eq!(before.get("debounce_ms"), Some(&json!(40)));

        let action_ids: Vec<_> = plugin
            .config_actions()
            .into_iter()
            .map(|a| a.action)
            .collect();
        assert_eq!(
            action_ids,
            vec![
                "check_status",
                "install_service",
                "uninstall_service",
                "rebuild_index",
            ]
        );

        let status_val = plugin
            .execute_config_action("check_status", &Value::Null)
            .await
            .expect("check_status ok");
        assert_eq!(status_val["success"], json!(true));
        assert!(
            status_val["message"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert!(status_val["details"].is_array());

        let rebuild_val = plugin
            .execute_config_action("rebuild_index", &Value::Null)
            .await
            .expect("rebuild_index ok");
        assert_eq!(rebuild_val["success"], json!(true));

        // Config actions must never mutate self.settings.
        assert_eq!(plugin.get_settings(), after_apply);
    }

    #[tokio::test]
    async fn compatible_handshake_with_older_daemon_version_keeps_daemon_active_and_surfaces_upgrade_hint()
     {
        /// 测试桩：返回较旧语义版本 `hare-fs-daemon 1.0.0` 但协议仍兼容的守护进程连接器。
        struct OlderVersionDaemonConnector;

        #[async_trait]
        impl PipeConnector for OlderVersionDaemonConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                let (client, mut server) = tokio::io::duplex(8192);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 2048];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: "hare-fs-daemon 1.0.0".to_string(),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Status(_)) => {
                                    let frame =
                                        encode_server_frame(&ServerMessage::Status(StatusResp {
                                            protocol_version: PROTOCOL_VERSION,
                                            volumes: Vec::new(),
                                            total_entries: 42,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Query(req)) => {
                                    let frame =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            hits: vec![SearchHit {
                                                path: r"C:\Work\keep-serving.txt".into(),
                                                name: "keep-serving.txt".into(),
                                                ..Default::default()
                                            }],
                                            total_matched: 1,
                                            incomplete: false,
                                            elapsed_us: 12,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(OlderVersionDaemonConnector),
        ));
        let plugin = FileSearchPlugin::with_backend(backend);
        let (handle, _, _) = mock_plugin_handle_recording();
        let mut ctx = PluginContext::new("ver-trace");
        ctx.locale = "en".to_string();
        plugin.init(&ctx, Some(handle)).await.expect("init ok");

        // Empty query surfaces upgrade hint while daemon stays connected.
        let empty_resp = plugin
            .query(
                &ctx,
                &Query {
                    id: "e1".into(),
                    raw_query: "f ".into(),
                    search_term: String::new(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("empty query ok");
        match empty_resp {
            QueryResponse::List { results } => {
                let joined = results
                    .iter()
                    .map(|r| format!("{} {}", r.title, r.subtitle))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .to_lowercase();
                assert!(
                    joined.contains("1.0.0") && joined.contains("upgrade"),
                    "empty guidance must surface older daemon version & upgrade hint, got: {joined}"
                );
            }
            other => panic!("expected List, got {other:?}"),
        }

        // Settings check_status surfaces upgrade hint with success=true.
        let status_val = plugin
            .execute_config_action(CONFIG_ACTION_CHECK_STATUS, &Value::Null)
            .await
            .expect("check_status ok");
        assert_eq!(status_val["success"], json!(true));
        let combined = format!(
            "{} {}",
            status_val["message"].as_str().unwrap_or_default(),
            status_val["details"]
                .as_array()
                .map(|a| a
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "))
                .unwrap_or_default()
        )
        .to_lowercase();
        assert!(
            combined.contains("1.0.0") && combined.contains("upgrade"),
            "check_status must report daemon version & upgrade hint, got: {combined}"
        );

        // Queries continue working normally against Daemon track.
        let q_resp = plugin
            .query(
                &ctx,
                &Query {
                    id: "q1".into(),
                    raw_query: "f keep".into(),
                    search_term: "keep".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("query continues serving");
        match q_resp {
            QueryResponse::List { results } => {
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].title, "keep-serving.txt");
            }
            other => panic!("expected hit List, got {other:?}"),
        }
    }

    fn collect_leaf_keys(value: &Value, prefix: &str, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    let next = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };
                    collect_leaf_keys(v, &next, out);
                }
            }
            Value::String(s) => {
                assert!(
                    !s.trim().is_empty(),
                    "locale key {prefix} must not be empty"
                );
                out.insert(prefix.to_string());
            }
            other => panic!("unexpected JSON value type at {prefix}: {other:?}"),
        }
    }

    #[test]
    fn file_search_locale_keys_exist_in_all_three_languages() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
        let langs = ["zh-Hans", "zh-Hant", "en"];
        let mut sets: Vec<(String, BTreeSet<String>)> = Vec::with_capacity(3);
        for lang in langs {
            let text = std::fs::read_to_string(root.join(format!("{lang}.json")))
                .unwrap_or_else(|e| panic!("failed reading {lang}.json: {e}"));
            let parsed: Value = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("failed parsing {lang}.json: {e}"));
            let section = parsed
                .pointer("/components/file-search")
                .unwrap_or_else(|| panic!("missing components.file-search in {lang}.json"));
            let mut keys = BTreeSet::new();
            collect_leaf_keys(section, "components.file-search", &mut keys);
            assert!(
                !keys.is_empty(),
                "components.file-search must have keys in {lang}.json"
            );
            let runtime_section = parsed
                .pointer("/file-search")
                .unwrap_or_else(|| panic!("missing file-search in {lang}.json"));
            let runtime_before = keys.len();
            collect_leaf_keys(runtime_section, "file-search", &mut keys);
            assert!(
                keys.len() > runtime_before,
                "file-search runtime section must have keys in {lang}.json"
            );
            sets.push((lang.to_string(), keys));
        }
        let baseline = &sets[0].1;
        for (lang, keys) in &sets[1..] {
            assert_eq!(
                keys, baseline,
                "locale keys mismatch between {} and {}",
                sets[0].0, lang
            );
        }
    }

    #[tokio::test]
    async fn plugin_lifecycle_init_apply_settings_idempotent_enable_and_shutdown_flushes_app_cache_snapshot()
     {
        use crate::sdk::{HostApi, PluginSdkConfig};
        use hare_plugin_api::HostApiError;
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
        use hare_plugin_api::services::path::PathResolver;
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::theme::{Theme, ThemeProvider};
        use hare_plugin_api::services::timer::TokioTimerManager;

        /// 测试桩：始终返回离线错误，驱动插件进入本地回退轨道（仅限本测试）。
        struct OfflinePipeConnector;

        #[async_trait]
        impl PipeConnector for OfflinePipeConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                Err(ConnectFailure::NotAvailable("offline".to_string()))
            }
        }

        /// 测试桩：为 `KnownPath::AppCacheDir` 返回独立临时缓存根目录。
        struct TempCachePathResolver(PathBuf);

        impl PathResolver for TempCachePathResolver {
            fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError> {
                match path {
                    KnownPath::AppCacheDir => Ok(self.0.to_string_lossy().into_owned()),
                    _ => Ok(String::new()),
                }
            }
        }

        /// 测试桩：固定返回浅色主题以构建完整 `HostApi`。
        struct LightThemeProvider;

        impl ThemeProvider for LightThemeProvider {
            fn current_system_theme(&self) -> Result<Theme, HostApiError> {
                Ok(Theme::Light)
            }
        }

        let temp = tempfile::tempdir().expect("create tempdir");
        let app_cache_dir = temp.path().join("app_cache");
        let root_a = temp.path().join("root_a");
        let root_b = temp.path().join("root_b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::write(root_a.join("quarterly.pdf"), b"pdf").unwrap();
        std::fs::write(root_b.join("roadmap.pdf"), b"pdf2").unwrap();

        let storage: Arc<dyn StorageService> = Arc::new(StubStorageService);
        let mut platform = mock_platform_services();
        platform.path_resolver = Arc::new(TempCachePathResolver(app_cache_dir.clone()));
        platform.theme_provider = Arc::new(LightThemeProvider);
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
        let handle = host_api.register("file-search", PluginSdkConfig::default());

        let backend = Arc::new(FileSearchBackend::with_local_fallback_for_test(
            Arc::new(OfflinePipeConnector),
            PathBuf::new(),
        ));
        let plugin = FileSearchPlugin::with_backend(backend);

        let mut ctx = PluginContext::new("trace-local-lifecycle");
        ctx.locale = "en".to_string();
        ctx.query_channel = QueryChannel::Ui;
        plugin.init(&ctx, Some(handle)).await.expect("init ok");

        // 1. init 与 apply_settings 必须严格懒加载，绝不提前启动扫盘/监听。
        assert!(!plugin.backend().has_local_engine());
        plugin
            .apply_settings(json!({
                "max_results": 50,
                "debounce_ms": 40,
                "fallback_directories": [root_a.to_string_lossy()],
                "fallback_exclude_dirs": [".git"],
            }))
            .await
            .expect("apply_settings ok");
        trigger_and_wait_fallback_sync(&plugin, &[root_a.to_string_lossy().into_owned()]).await;
        assert!(!plugin.backend().has_local_engine());

        // 空查询亦保持懒加载。
        let _ = plugin
            .query(
                &ctx,
                &Query {
                    id: "q0".into(),
                    raw_query: "f ".into(),
                    search_term: String::new(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("empty query ok");
        assert!(!plugin.backend().has_local_engine());

        // 2. 首次非空查询激活本地回退引擎并返回命中结果，同时更新空查询摘要。
        let _ = plugin
            .query(
                &ctx,
                &Query {
                    id: "q1".into(),
                    raw_query: "f quarterly".into(),
                    search_term: "quarterly".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("q1 ok");
        assert!(plugin.backend().has_local_engine());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline
            && plugin.backend().fallback_status().await.incomplete
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let q1_ready = plugin
            .query(
                &ctx,
                &Query {
                    id: "q2".into(),
                    raw_query: "f ext:pdf".into(),
                    search_term: "ext:pdf".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("q2 ok");
        match q1_ready {
            QueryResponse::List { results } => {
                assert!(results.iter().any(|item| item.title == "quarterly.pdf"));
            }
            other => panic!("expected hit list, got {other:?}"),
        }

        // 空查询此时反馈本地回退引擎已就绪（无提前唤醒副作用）。
        match plugin
            .query(
                &ctx,
                &Query {
                    id: "q-empty-active".into(),
                    raw_query: "f ".into(),
                    search_term: String::new(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("empty active query ok")
        {
            QueryResponse::List { results } => {
                assert!(results[0].title.to_lowercase().contains("local fallback"));
            }
            other => panic!("expected guidance list, got {other:?}"),
        }

        // 3. 在激活期间更新设置，经 on_settings_changed 自动以新配置目录重建本地回退引擎。
        plugin
            .apply_settings(json!({
                "max_results": 50,
                "debounce_ms": 40,
                "fallback_directories": [root_a.to_string_lossy(), root_b.to_string_lossy()],
                "fallback_exclude_dirs": [".git"],
            }))
            .await
            .expect("apply_settings rebuild ok");
        trigger_and_wait_fallback_sync(
            &plugin,
            &[
                root_a.to_string_lossy().into_owned(),
                root_b.to_string_lossy().into_owned(),
            ],
        )
        .await;
        assert!(plugin.backend().has_local_engine());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline
            && plugin.backend().fallback_status().await.incomplete
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        match plugin
            .query(
                &ctx,
                &Query {
                    id: "q3".into(),
                    raw_query: "f roadmap".into(),
                    search_term: "roadmap".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("q3 ok")
        {
            QueryResponse::List { results } => {
                assert!(results.iter().any(|item| item.title == "roadmap.pdf"));
            }
            other => panic!("expected roadmap.pdf after rebuild, got {other:?}"),
        }

        // 4. on_enabled_changed(false) 幂等立即销毁；on_enabled_changed(true) 幂等且保持懒加载。
        plugin.on_enabled_changed(false).await;
        plugin.on_enabled_changed(false).await;
        assert!(!plugin.backend().has_local_engine());
        plugin.on_enabled_changed(true).await;
        plugin.on_enabled_changed(true).await;
        assert!(
            !plugin.backend().has_local_engine(),
            "re-enabling plugin must preserve lazy init"
        );

        // 5. 再次查询激活后调用 shutdown()，应在 2 秒预算内将快照刷盘至 <AppCacheDir>/file-search/local.zlfs.zst。
        let _ = plugin
            .query(
                &ctx,
                &Query {
                    id: "q4".into(),
                    raw_query: "f quarterly".into(),
                    search_term: "quarterly".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("q4 ok");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline
            && plugin.backend().fallback_status().await.incomplete
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        plugin.shutdown().await;
        assert!(!plugin.backend().has_local_engine());

        let expected_snapshot = app_cache_dir.join("file-search").join("local.zlfs.zst");
        assert!(
            expected_snapshot.is_file(),
            "shutdown must flush primary local snapshot to {}",
            expected_snapshot.display()
        );
        let (_, verified_vol) =
            filesearch_core::snapshot::load_verified(&expected_snapshot, 64 * 1024 * 1024)
                .expect("flushed snapshot must pass ZLFS verification");
        assert!(verified_vol.entry_count() >= 1);

        host_api.unregister("file-search");
    }

    #[tokio::test]
    async fn file_search_enable_pinyin_setting_schema_and_dual_track_propagation() {
        use std::sync::Mutex as StdMutex;

        /// 测试桩：记录每次 `QueryReq.enable_pinyin` 布尔值，验证设置动态透传到 Daemon。
        struct PinyinCaptureDaemonConnector {
            seen_enable_pinyin: Arc<StdMutex<Vec<bool>>>,
        }

        #[async_trait]
        impl PipeConnector for PinyinCaptureDaemonConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                let (client, mut server) = tokio::io::duplex(8192);
                let seen = Arc::clone(&self.seen_enable_pinyin);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 2048];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: format!("hare-fs-daemon {CLIENT_VERSION}"),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Query(req)) => {
                                    seen.lock().unwrap().push(req.enable_pinyin);
                                    let frame =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            hits: Vec::new(),
                                            total_matched: 0,
                                            incomplete: false,
                                            elapsed_us: 1,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        /// 测试桩：离线连接器驱动 LocalFallback。
        struct OfflineConnector;
        #[async_trait]
        impl PipeConnector for OfflineConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                Err(ConnectFailure::NotAvailable("offline".to_string()))
            }
        }

        // 1. 默认值与 schema 检查，以及老配置缺失字段兼容性检查
        let seen_daemon = Arc::new(StdMutex::new(Vec::new()));
        let daemon_backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(PinyinCaptureDaemonConnector {
                seen_enable_pinyin: Arc::clone(&seen_daemon),
            }),
        ));
        let daemon_plugin = FileSearchPlugin::with_backend(daemon_backend);
        let mut ctx = PluginContext::new("trace-pinyin-daemon");
        ctx.locale = "en".to_string();
        daemon_plugin
            .init(&ctx, Some(mock_plugin_handle_recording().0))
            .await
            .unwrap();

        assert_eq!(daemon_plugin.get_settings()["enable_pinyin"], json!(true));
        let schema = daemon_plugin.setting_schema();
        let pinyin_def = schema
            .iter()
            .find(|s| s.key == "enable_pinyin")
            .expect("setting_schema must expose enable_pinyin");
        assert_eq!(pinyin_def.schema.default, Some(json!(true)));

        // 老配置缺少 enable_pinyin 时应安全回退为 true
        daemon_plugin
            .apply_settings(json!({
                "max_results": 50,
                "debounce_ms": 40,
            }))
            .await
            .expect("legacy settings without enable_pinyin must deserialize");
        assert_eq!(daemon_plugin.get_settings()["enable_pinyin"], json!(true));

        // 2. Daemon 轨道：enable_pinyin=true 与 false 均动态透传至 QueryReq
        let _ = daemon_plugin
            .query(
                &ctx,
                &Query {
                    id: "d1".into(),
                    raw_query: "f baogao".into(),
                    search_term: "baogao".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();

        daemon_plugin
            .apply_settings(json!({
                "max_results": 50,
                "debounce_ms": 40,
                "enable_pinyin": false,
            }))
            .await
            .unwrap();
        assert_eq!(daemon_plugin.get_settings()["enable_pinyin"], json!(false));

        let _ = daemon_plugin
            .query(
                &ctx,
                &Query {
                    id: "d2".into(),
                    raw_query: "f baogao".into(),
                    search_term: "baogao".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();

        assert_eq!(seen_daemon.lock().unwrap().as_slice(), &[true, false]);

        // 3. LocalFallback 轨道：enable_pinyin=true 命中中文报告，false 不再通过拼音命中
        let temp = tempfile::tempdir().expect("create tempdir");
        let root = temp.path().join("docs");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("2026年度报告.pdf"), b"pdf").unwrap();
        std::fs::write(root.join("bg.txt"), b"txt").unwrap();

        let fallback_backend = Arc::new(FileSearchBackend::with_local_fallback_for_test(
            Arc::new(OfflineConnector),
            PathBuf::new(),
        ));
        let fallback_plugin = FileSearchPlugin::with_backend(fallback_backend);
        let mut fb_ctx = PluginContext::new("trace-pinyin-fallback");
        fb_ctx.locale = "en".to_string();
        fallback_plugin
            .init(&fb_ctx, Some(mock_plugin_handle_recording().0))
            .await
            .unwrap();
        fallback_plugin
            .apply_settings(json!({
                "max_results": 50,
                "debounce_ms": 40,
                "enable_pinyin": true,
                "fallback_directories": [root.to_string_lossy()],
                "fallback_exclude_dirs": [],
            }))
            .await
            .unwrap();
        trigger_and_wait_fallback_sync(&fallback_plugin, &[root.to_string_lossy().into_owned()])
            .await;

        let _ = fallback_plugin
            .query(
                &fb_ctx,
                &Query {
                    id: "f0".into(),
                    raw_query: "f bg".into(),
                    search_term: "bg".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline
            && fallback_plugin.backend().fallback_status().await.incomplete
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let resp_on = fallback_plugin
            .query(
                &fb_ctx,
                &Query {
                    id: "f1".into(),
                    raw_query: "f baogao".into(),
                    search_term: "baogao".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        match resp_on {
            QueryResponse::List { results } => {
                assert!(
                    results.iter().any(|r| r.title == "2026年度报告.pdf"),
                    "LocalFallback with enable_pinyin=true must hit 2026年度报告.pdf, got: {results:?}"
                );
            }
            other => panic!("expected hit list, got {other:?}"),
        }

        fallback_plugin
            .apply_settings(json!({
                "max_results": 50,
                "debounce_ms": 40,
                "enable_pinyin": false,
                "fallback_directories": [root.to_string_lossy()],
                "fallback_exclude_dirs": [],
            }))
            .await
            .unwrap();

        let resp_off = fallback_plugin
            .query(
                &fb_ctx,
                &Query {
                    id: "f2".into(),
                    raw_query: "f baogao".into(),
                    search_term: "baogao".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        match resp_off {
            QueryResponse::List { results } => {
                assert!(
                    results.iter().all(|r| r.title != "2026年度报告.pdf"),
                    "LocalFallback with enable_pinyin=false must NOT match via pinyin, got: {results:?}"
                );
            }
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn frecency_fuses_with_launcher_relevance_persists_runtime_state_and_bypasses_explicit_sort()
     {
        use crate::core::config::ConfigManager;
        use std::sync::Mutex as StdMutex;

        type CapturedQueryRequests = Arc<StdMutex<Vec<(String, Option<u32>, SortMode)>>>;

        /// 测试桩：记录每次发送至守护进程的 `(raw_query, limit, sort_mode)` 并返回预设排序结果。
        struct SortCaptureDaemonConnector {
            seen_requests: CapturedQueryRequests,
            hits_relevance: Vec<SearchHit>,
            hits_explicit: Vec<SearchHit>,
        }

        #[async_trait]
        impl PipeConnector for SortCaptureDaemonConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                let (client, mut server) = tokio::io::duplex(8192);
                let seen = Arc::clone(&self.seen_requests);
                let hits_rel = self.hits_relevance.clone();
                let hits_exp = self.hits_explicit.clone();
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 2048];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: format!("hare-fs-daemon {CLIENT_VERSION}"),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Query(req)) => {
                                    seen.lock().unwrap().push((
                                        req.raw_query.clone(),
                                        req.limit,
                                        req.sort_mode,
                                    ));
                                    let hits = if req.sort_mode == SortMode::Explicit {
                                        hits_exp.clone()
                                    } else {
                                        hits_rel.clone()
                                    };
                                    let frame =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            total_matched: hits.len() as u64,
                                            hits,
                                            incomplete: false,
                                            elapsed_us: 3,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let temp = tempfile::tempdir().expect("create tempdir");
        let file_a = temp.path().join("alpha_report.pdf");
        let file_b = temp.path().join("sub").join("beta_report.pdf");
        std::fs::create_dir_all(file_b.parent().unwrap()).unwrap();
        std::fs::write(&file_a, b"a").unwrap();
        std::fs::write(&file_b, b"b").unwrap();

        let hit_a = SearchHit {
            path: file_a.to_string_lossy().into_owned(),
            name: "alpha_report.pdf".into(),
            is_dir: false,
            size: Some(100),
            modified_ft: None,
            match_score: 4_060_000,
            matched_via_pinyin: false,
        };
        let hit_b = SearchHit {
            path: file_b.to_string_lossy().into_owned(),
            name: "beta_report.pdf".into(),
            is_dir: false,
            size: Some(500),
            modified_ft: None,
            match_score: 4_050_000,
            matched_via_pinyin: false,
        };

        let seen: CapturedQueryRequests = Arc::new(StdMutex::new(Vec::new()));
        let make_plugin = |seen_ref: CapturedQueryRequests| {
            let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
                Arc::new(SortCaptureDaemonConnector {
                    seen_requests: seen_ref,
                    hits_relevance: vec![hit_a.clone(), hit_b.clone()],
                    hits_explicit: vec![hit_b.clone(), hit_a.clone()],
                }),
            ));
            Arc::new(FileSearchPlugin::with_backend(backend))
        };

        let plugin1 = make_plugin(Arc::clone(&seen));
        let cm1 = ConfigManager::new(temp.path().join("cfg"));
        cm1.register(plugin1.clone() as Arc<dyn Configurable>)
            .await
            .unwrap();

        let (handle, _, _) = mock_plugin_handle_recording();
        let mut ctx = PluginContext::new("trace-frecency");
        ctx.locale = "en".to_string();
        ctx.query_channel = QueryChannel::Ui;
        plugin1.init(&ctx, Some(handle)).await.unwrap();

        // max_results = 25 -> 无显式 sort: 应放大取样上限至 max(25*2, 100) = 100 且使用 LauncherRelevance。
        plugin1
            .apply_settings(json!({ "max_results": 25, "debounce_ms": 40 }))
            .await
            .unwrap();
        let before = plugin1
            .query(
                &ctx,
                &Query {
                    id: "q1".into(),
                    raw_query: "f report".into(),
                    search_term: "report".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        let b_candidate_id = match before {
            QueryResponse::List { results } => {
                assert_eq!(results[0].title, "alpha_report.pdf");
                assert_eq!(results[1].title, "beta_report.pdf");
                results[1].id
            }
            other => panic!("expected List, got {other:?}"),
        };

        // 模拟用户打开排名第 2 的 beta_report.pdf，随后落盘 runtime_state。
        plugin1
            .execute_action(&ctx, ACTION_OPEN, json!({ "candidate_id": b_candidate_id }))
            .await
            .expect("open beta succeeds");
        cm1.flush_runtime_state();

        // 重启会话：从 ConfigManager 恢复运行态，beta_report.pdf 必须直接跃升至首位。
        let plugin2 = make_plugin(Arc::clone(&seen));
        let cm2 = ConfigManager::new(temp.path().join("cfg"));
        cm2.register(plugin2.clone() as Arc<dyn Configurable>)
            .await
            .unwrap();
        cm2.load_from_storage().await.unwrap();
        plugin2
            .init(&ctx, Some(mock_plugin_handle_recording().0))
            .await
            .unwrap();
        plugin2
            .apply_settings(json!({ "max_results": 25, "debounce_ms": 40 }))
            .await
            .unwrap();

        let after_restart = plugin2
            .query(
                &ctx,
                &Query {
                    id: "q2".into(),
                    raw_query: "f report".into(),
                    search_term: "report".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        match after_restart {
            QueryResponse::List { results } => {
                assert_eq!(results[0].title, "beta_report.pdf");
                assert_eq!(results[1].title, "alpha_report.pdf");
            }
            other => panic!("expected List, got {other:?}"),
        }

        // 显式 `sort:` 查询必须下发 SortMode::Explicit 与 limit = max_results，且严禁被 Frecency 重排。
        let explicit_resp = plugin2
            .query(
                &ctx,
                &Query {
                    id: "q3".into(),
                    raw_query: "f sort:size-asc report".into(),
                    search_term: "sort:size-asc report".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        match explicit_resp {
            QueryResponse::List { results } => {
                assert_eq!(results[0].title, "beta_report.pdf");
                assert_eq!(results[1].title, "alpha_report.pdf");
                assert!(
                    results[0].score > results[1].score,
                    "explicit sort must assign strictly monotonic descending scores"
                );
            }
            other => panic!("expected List, got {other:?}"),
        }

        // 反向测试：把显式引擎顺序换回 [alpha, beta]，即使 beta 有 Frecency 也不得覆盖引擎顺序。
        let explicit_backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(SortCaptureDaemonConnector {
                seen_requests: Arc::clone(&seen),
                hits_relevance: vec![hit_a.clone(), hit_b.clone()],
                hits_explicit: vec![hit_a.clone(), hit_b.clone()],
            }),
        ));
        let plugin3 = Arc::new(FileSearchPlugin::with_backend(explicit_backend));
        let cm3 = ConfigManager::new(temp.path().join("cfg"));
        cm3.register(plugin3.clone() as Arc<dyn Configurable>)
            .await
            .unwrap();
        cm3.load_from_storage().await.unwrap();
        plugin3
            .init(&ctx, Some(mock_plugin_handle_recording().0))
            .await
            .unwrap();
        plugin3
            .apply_settings(json!({ "max_results": 25, "debounce_ms": 40 }))
            .await
            .unwrap();

        let explicit_kept = plugin3
            .query(
                &ctx,
                &Query {
                    id: "q4".into(),
                    raw_query: "f sort:size-asc report".into(),
                    search_term: "sort:size-asc report".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        match explicit_kept {
            QueryResponse::List { results } => {
                assert_eq!(
                    results[0].title, "alpha_report.pdf",
                    "explicit sort must preserve engine order verbatim without frecency reordering"
                );
                assert_eq!(results[1].title, "beta_report.pdf");
                assert!(
                    results[0].score > results[1].score,
                    "explicit sort must keep strictly descending scores regardless of hit.match_score"
                );
            }
            other => panic!("expected List, got {other:?}"),
        }

        // 校验 ACTION_FILE_SEARCH_REVEAL 同样会记录 Frecency，并在 fetch_limit 返回超过 max_results 时
        // 先融合排序再截断至 max_results，确保第 12 名高频定位文件能跃升入 Top-10。
        let mut many_hits = Vec::new();
        for i in 0..15usize {
            let p = temp.path().join(format!("item_{i:02}.txt"));
            std::fs::write(&p, b"x").unwrap();
            many_hits.push(SearchHit {
                path: p.to_string_lossy().into_owned(),
                name: format!("item_{i:02}.txt"),
                is_dir: false,
                size: Some(10),
                modified_ft: None,
                match_score: 4_050_000 - (i as u32) * 1_000,
                matched_via_pinyin: false,
            });
        }
        let trunc_seen: CapturedQueryRequests = Arc::new(StdMutex::new(Vec::new()));
        let trunc_backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(SortCaptureDaemonConnector {
                seen_requests: Arc::clone(&trunc_seen),
                hits_relevance: many_hits.clone(),
                hits_explicit: many_hits.clone(),
            }),
        ));
        let plugin4 = Arc::new(FileSearchPlugin::with_backend(trunc_backend));
        plugin4
            .init(&ctx, Some(mock_plugin_handle_recording().0))
            .await
            .unwrap();
        // 先用 max_results = 20 拿到第 13 项（item_12.txt）的 candidate_id 并执行 ACTION_FILE_SEARCH_REVEAL。
        plugin4
            .apply_settings(json!({ "max_results": 20, "debounce_ms": 999 }))
            .await
            .unwrap();
        assert_eq!(
            plugin4.interaction_policy().query_debounce_ms,
            300,
            "interaction_policy must clamp debounce_ms to 300ms"
        );
        let initial_15 = plugin4
            .query(
                &ctx,
                &Query {
                    id: "q-reveal-init".into(),
                    raw_query: "f item".into(),
                    search_term: "item".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        let item12_id = match initial_15 {
            QueryResponse::List { results } => {
                assert_eq!(results.len(), 15);
                results[12].id
            }
            other => panic!("expected List, got {other:?}"),
        };
        plugin4
            .execute_action(
                &ctx,
                ACTION_FILE_SEARCH_REVEAL,
                json!({ "candidate_id": item12_id }),
            )
            .await
            .expect("reveal item_12 succeeds");

        // 切回 max_results = 10：后端返回全部 15 项（fetch_limit >= 100），融合排序后再截断为 10 项，
        // 被 ACTION_FILE_SEARCH_REVEAL 加成的 item_12.txt 必须跃升至首位并被保留在最终 10 项中。
        plugin4
            .apply_settings(json!({ "max_results": 10, "debounce_ms": 40 }))
            .await
            .unwrap();
        let truncated_after_reveal = plugin4
            .query(
                &ctx,
                &Query {
                    id: "q-reveal-trunc".into(),
                    raw_query: "f item".into(),
                    search_term: "item".into(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        match truncated_after_reveal {
            QueryResponse::List { results } => {
                assert_eq!(
                    results.len(),
                    10,
                    "must truncate fused results to max_results"
                );
                assert_eq!(
                    results[0].title, "item_12.txt",
                    "ACTION_FILE_SEARCH_REVEAL frecency boost must promote item_12 into top-10 before truncation"
                );
            }
            other => panic!("expected List, got {other:?}"),
        }

        let captured = seen.lock().unwrap().clone();
        assert_eq!(
            captured[0],
            ("report".to_string(), Some(100), SortMode::LauncherRelevance)
        );
        assert_eq!(
            captured[2],
            (
                "sort:size-asc report".to_string(),
                Some(25),
                SortMode::Explicit
            )
        );
        assert_eq!(
            captured[3],
            (
                "sort:size-asc report".to_string(),
                Some(25),
                SortMode::Explicit
            )
        );
    }

    /// 测试辅助：触发 `on_settings_changed` 并轮询等待异步配置同步完全结束（含回退引擎重建）。
    async fn trigger_and_wait_fallback_sync(plugin: &FileSearchPlugin, expected_dirs: &[String]) {
        plugin.on_settings_changed();
        let target_seq = plugin.fallback_sync_seq.load(Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline
            && plugin.fallback_sync_done.load(Ordering::SeqCst) < target_seq
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            plugin.fallback_sync_done.load(Ordering::SeqCst) >= target_seq,
            "on_settings_changed 应在超时内完成回退配置同步"
        );
        assert_eq!(
            plugin.backend().current_fallback_config().0.as_slice(),
            expected_dirs,
            "on_settings_changed 应在超时内同步回退目录到后端"
        );
    }

    #[tokio::test]
    async fn apply_settings_does_not_restart_fallback_until_on_settings_changed() {
        /// 测试桩：始终返回离线连接失败，避免尝试连接真实守护进程。
        struct OfflineConnector;

        #[async_trait]
        impl PipeConnector for OfflineConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                Err(ConnectFailure::NotAvailable("offline".to_string()))
            }
        }

        let temp = tempfile::tempdir().expect("create tempdir");
        let updated_dir = temp.path().join("updated_fallback");
        std::fs::create_dir_all(&updated_dir).unwrap();
        let updated_dir_str = updated_dir.to_string_lossy().into_owned();

        let backend = Arc::new(FileSearchBackend::with_local_fallback_for_test(
            Arc::new(OfflineConnector),
            PathBuf::new(),
        ));
        let plugin = FileSearchPlugin::with_backend(backend);

        let ctx = PluginContext::new("trace-apply-vs-changed");
        plugin.init(&ctx, None).await.expect("init ok");

        let initial_dirs: Vec<String> =
            serde_json::from_value(plugin.get_settings()["fallback_directories"].clone())
                .expect("fallback_directories must deserialize as Vec<String>");
        assert_eq!(
            plugin.backend().current_fallback_config().0,
            initial_dirs,
            "init 后后端应同步初始默认回退目录"
        );

        // 仅调用 apply_settings：应只更新内存 settings，不得越界触发后端回退配置更新。
        plugin
            .apply_settings(json!({
                "max_results": 50,
                "debounce_ms": 40,
                "fallback_directories": [updated_dir_str.clone()],
                "fallback_exclude_dirs": [".git", "custom_ignore"],
            }))
            .await
            .expect("apply_settings ok");

        assert_eq!(
            plugin.get_settings()["fallback_directories"],
            json!([updated_dir_str])
        );
        assert_eq!(
            plugin.backend().current_fallback_config().0,
            initial_dirs,
            "apply_settings 不得直接修改后端生效的回退目录"
        );

        // 持久化完成后由 ConfigManager 调用 on_settings_changed，此时才同步新目录到后端。
        plugin.on_settings_changed();
        let expected = (
            vec![updated_dir_str],
            vec![".git".to_string(), "custom_ignore".to_string()],
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline
            && plugin.backend().current_fallback_config() != expected
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            plugin.backend().current_fallback_config(),
            expected,
            "on_settings_changed 调用后后端生效配置应同步为新目录与排除项"
        );
    }

    #[tokio::test]
    async fn file_search_preserves_explicit_empty_fallback_dirs() {
        use crate::core::i18n::I18nManager;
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

        /// 测试桩：按 KnownPath 返回独立临时目录，验证构造期通过 PluginHandle 解析默认回退目录。
        struct KnownDirsPathResolver {
            desktop: PathBuf,
            documents: PathBuf,
            downloads: PathBuf,
            cache: PathBuf,
        }

        impl PathResolver for KnownDirsPathResolver {
            fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError> {
                match path {
                    KnownPath::UserDesktop => Ok(self.desktop.to_string_lossy().into_owned()),
                    KnownPath::UserDocuments => Ok(self.documents.to_string_lossy().into_owned()),
                    KnownPath::UserDownloads => Ok(self.downloads.to_string_lossy().into_owned()),
                    KnownPath::AppCacheDir => Ok(self.cache.to_string_lossy().into_owned()),
                    _ => Ok(String::new()),
                }
            }
        }

        let temp = tempfile::tempdir().expect("create tempdir");
        let desktop = temp.path().join("Desktop");
        let documents = temp.path().join("Documents");
        let downloads = temp.path().join("Downloads");
        let cache = temp.path().join("cache");

        let storage: Arc<dyn StorageService> = Arc::new(StubStorageService);
        let mut platform = mock_platform_services();
        platform.path_resolver = Arc::new(KnownDirsPathResolver {
            desktop: desktop.clone(),
            documents: documents.clone(),
            downloads: downloads.clone(),
            cache,
        });
        platform.theme_provider = Arc::new(StubThemeProvider);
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
        let handle = host_api.register("file-search", PluginSdkConfig::default());
        let i18n = I18nManager::load(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales"));
        let plugin = FileSearchPlugin::with_context(handle.clone(), i18n);

        assert!(
            plugin
                .metadata
                .supported_os
                .contains(&"windows".to_string())
        );
        assert!(plugin.metadata.supported_os.contains(&"linux".to_string()));

        let expected_dirs = json!([
            desktop.to_string_lossy().into_owned(),
            documents.to_string_lossy().into_owned(),
            downloads.to_string_lossy().into_owned(),
        ]);
        assert_eq!(
            plugin.get_default_settings()["fallback_directories"],
            expected_dirs
        );
        assert_eq!(plugin.get_settings()["fallback_directories"], expected_dirs);
        let schema = plugin.setting_schema();
        let fallback_def = schema
            .iter()
            .find(|s| s.key == "fallback_directories")
            .expect("setting_schema must expose fallback_directories");
        assert_eq!(fallback_def.schema.default, Some(expected_dirs));

        // 显式应用空列表后调用 init，不得回填默认目录。
        plugin
            .apply_settings(json!({
                "max_results": 50,
                "debounce_ms": 40,
                "fallback_directories": [],
            }))
            .await
            .expect("apply_settings with empty fallback_directories succeeds");
        let ctx = PluginContext::new("trace-empty-fallback");
        plugin.init(&ctx, Some(handle)).await.expect("init ok");

        assert_eq!(
            plugin.get_settings()["fallback_directories"],
            json!([]),
            "显式保存的空 fallback_directories 不得在 init 后被回填"
        );
        assert!(
            plugin.backend().current_fallback_config().0.is_empty(),
            "init 同步到后端的回退目录也应保持为空"
        );

        host_api.unregister("file-search");
    }

    #[test]
    fn info_rows_emit_semantic_target_types_without_tips_bitmap_request() {
        let plugin = FileSearchPlugin::new();
        let fallback_inactive = FallbackStatusSummary::default();
        let fallback_ready = FallbackStatusSummary {
            active: true,
            watched_dirs: 2,
            total_entries: 120,
            incomplete: false,
            note: String::new(),
        };

        // 守护进程已连接时：第 1 行为正常状态语义，第 2 行为语法提示语义，且均不请求 tips 位图。
        let daemon_track = BackendTrack::Daemon {
            server_name: "hare-fs-daemon".to_string(),
            daemon_version: Some(CLIENT_VERSION.to_string()),
            version_mismatch: false,
        };
        let ready_rows = plugin.build_empty_guidance("en", &daemon_track, None, &fallback_inactive);
        assert_eq!(ready_rows.len(), 2);
        assert_eq!(ready_rows[0].target_type, FILE_SEARCH_TARGET_STATUS);
        assert_eq!(ready_rows[0].icon, IconRequest::Path(String::new()));
        assert_eq!(ready_rows[1].target_type, FILE_SEARCH_TARGET_SYNTAX);
        assert_eq!(ready_rows[1].icon, IconRequest::Path(String::new()));

        // 本地回退激活时同样为正常状态语义。
        let fallback_rows =
            plugin.build_empty_guidance("en", &BackendTrack::Unprobed, None, &fallback_ready);
        assert_eq!(fallback_rows[0].target_type, FILE_SEARCH_TARGET_STATUS);
        assert_eq!(fallback_rows[1].target_type, FILE_SEARCH_TARGET_SYNTAX);

        // 离线 / 不可用 / 索引未完成均标记为告警语义，避免误显示普通状态或黑色灯泡图标。
        let offline_rows =
            plugin.build_empty_guidance("en", &BackendTrack::Unprobed, None, &fallback_inactive);
        assert_eq!(offline_rows[0].target_type, FILE_SEARCH_TARGET_WARNING);
        assert_eq!(offline_rows[1].target_type, FILE_SEARCH_TARGET_SYNTAX);

        let unavailable = plugin.build_unavailable_row("en", &BackendTrack::Unprobed);
        assert_eq!(unavailable.target_type, FILE_SEARCH_TARGET_WARNING);
        assert_eq!(unavailable.icon, IconRequest::Path(String::new()));

        let incomplete = plugin.build_incomplete_warning_row("en", 12_345);
        assert_eq!(incomplete.target_type, FILE_SEARCH_TARGET_WARNING);
        assert_eq!(incomplete.icon, IconRequest::Path(String::new()));
        assert!(incomplete.subtitle.contains("12,345"));
    }

    #[test]
    fn grouped_count_and_guidance_syntax_formatting_are_clean() {
        assert_eq!(format_grouped_count(0), "0");
        assert_eq!(format_grouped_count(42), "42");
        assert_eq!(format_grouped_count(999), "999");
        assert_eq!(format_grouped_count(1_000), "1,000");
        assert_eq!(format_grouped_count(797_212), "797,212");
        assert_eq!(format_grouped_count(1_234_567), "1,234,567");

        let plugin = FileSearchPlugin::new();
        let fallback_inactive = FallbackStatusSummary::default();
        let daemon_track = BackendTrack::Daemon {
            server_name: "hare-fs-daemon".to_string(),
            daemon_version: Some(CLIENT_VERSION.to_string()),
            version_mismatch: false,
        };
        let status = StatusResp {
            protocol_version: PROTOCOL_VERSION,
            volumes: vec![
                filesearch_core::proto::VolumeStatusSummary {
                    mount_prefix: "C:\\".to_string(),
                    status: VolumeStatus::InSync,
                    entry_count: 500_000,
                    generation: 1,
                    ..Default::default()
                },
                filesearch_core::proto::VolumeStatusSummary {
                    mount_prefix: "D:\\".to_string(),
                    status: VolumeStatus::InSync,
                    entry_count: 297_212,
                    generation: 1,
                    ..Default::default()
                },
            ],
            total_entries: 797_212,
        };
        let rows = plugin.build_empty_guidance(
            "zh-Hans",
            &daemon_track,
            Some(&status),
            &fallback_inactive,
        );
        assert_eq!(rows.len(), 2);
        assert!(rows[0].title.contains("797,212"));
        assert!(!rows[0].title.contains("极速"));
        assert!(!rows[0].subtitle.contains("极速"));
        assert_eq!(rows[1].title, "常用搜索语法");
        assert_eq!(
            rows[1].subtitle,
            "*.rs  ·  ext:pdf  ·  size:>10mb  ·  dm:today  ·  path:src  ·  file:  ·  folder:"
        );
    }
}
