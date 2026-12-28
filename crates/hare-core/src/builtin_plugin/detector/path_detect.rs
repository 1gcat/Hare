use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
};
use hare_plugin_api::host::{OpenTarget, PluginHandle};
use hare_plugin_api::services::path::KnownPath;
use hare_plugin_api::{
    CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest, MatchRule, Plugin,
    PluginContext, PluginError, PluginKind, PluginMetadata, PluginMode, Query, QueryResponse,
    RefineMode, TriggerAction, TriggerActionBehavior,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::normalize_detector_input;
use crate::core::action_ids::{ACTION_EXECUTE, ACTION_OPEN_FOLDER};
use crate::core::config::hotkey_settings::DEFAULT_OPEN_FOLDER_KEY;
use crate::plugin_framework::builtin_registry::{BuiltinPluginSpec, InventoryContext, PluginEntry};

/// 内置路径检测插件唯一 ID（组件、元数据与前端图标映射共用）。
pub const PATH_DETECT_PLUGIN_ID: &str = "path-detect";

/// 第一候选项匹配规则 ID：路径检测。
const RULE_ID_PATH: &str = "path";

/// 路径形态粗筛正则：兼容 Windows 盘符/UNC/`%VAR%` 与 Linux `/...`/`~`/`~/...`/`$VAR`/`${VAR}`。
///
/// 满足宿主哨兵护栏：不匹配纯字母单词（`a`/`chrome`/`wechat`/`notepad`），从而保持 `MatchTier::Strict`。
const PATH_RULE_PATTERN: &str = r#"^\s*"?([a-zA-Z]:[\\/]|\\\\|/|~(/|"|\s|$)|\.\.?[\\/]|%[a-zA-Z_][a-zA-Z0-9_]*%|\$(\{[a-zA-Z_][a-zA-Z0-9_]*\}|[a-zA-Z_][a-zA-Z0-9_]*))"#;

/// 路径形态检测插件的配置结构（当前无用户可配置项，仅用于占位与持久化兼容）。
///
/// 数据来源：`ConfigManager` 中组件 `path-detect` 的 settings 段（无字段）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PathDetectSettings {}

/// 路径形态检测插件 —— 输入形态像本地路径时提供第一候选项，无状态执行"打开/打开所在文件夹"。
///
/// 使用范围：内置插件（经 `PluginEntry` 由 builtin_registry 注册），通过 `MatchRule::Regex` 粗筛
/// 与 `Plugin::match_candidate` 精判产出动态候选项。判定为纯形态判定：**不校验路径是否存在**，
/// 不存在的路径仍命中，失败由执行器在打开时报错。
pub struct PathDetectPlugin {
    /// 组件身份（id、名称、描述、类型、优先级）。
    core: ComponentCore,
    /// 插件级元数据（无显式触发词，仅通过 `match_rules` 参与第一候选项匹配）。
    metadata: PluginMetadata,
    /// PluginHandle（init 时发放），供 shell 能力访问。
    handle: RwLock<Option<Arc<PluginHandle>>>,
    /// 设置（内部可变性：apply_settings 时写入）。
    settings: RwLock<PathDetectSettings>,
}

impl Default for PathDetectPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl PathDetectPlugin {
    /// 创建插件实例（无宿主句柄，仅用于独立单元测试）。
    pub fn new() -> Self {
        Self::with_handle_opt(None)
    }

    /// 创建并注入宿主 `PluginHandle` 的插件实例（供 `InventoryContext` 与测试使用）。
    ///
    /// 参数：`handle` - 已注册的插件服务句柄，用于解析 `KnownPath::UserHome` 及执行 shell 动作。
    pub fn with_handle(handle: Arc<PluginHandle>) -> Self {
        Self::with_handle_opt(Some(handle))
    }

    /// 内部共享构造器：元数据与组件身份均使用 i18n key，前端按 key-or-literal 渲染。
    fn with_handle_opt(handle: Option<Arc<PluginHandle>>) -> Self {
        Self {
            core: ComponentCore::new(
                PATH_DETECT_PLUGIN_ID.to_string(),
                t_key!("path-detect", "name").to_string(),
                t_key!("path-detect", "description").to_string(),
                ComponentType::Plugin,
                10,
            ),
            metadata: PluginMetadata {
                id: PATH_DETECT_PLUGIN_ID.to_string(),
                name: t_key!("path-detect", "name").to_string(),
                // 内置插件无独立版本/作者（随应用分发），UI 按内置标识展示
                version: String::new(),
                description: t_key!("path-detect", "description").to_string(),
                author: String::new(),
                trigger_keywords: Vec::new(),
                trigger_description: Some(t_key!("path-detect", "triggerDescription").to_string()),
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                // 路由优先级：数值小者优先（与搜索管道/组件排序约定一致）
                priority: 10,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: vec![MatchRule::Regex {
                    id: RULE_ID_PATH.to_string(),
                    label: t_key!("path-detect", "trigger.label").to_string(),
                    description: Some(t_key!("path-detect", "trigger.desc").to_string()),
                    pattern: PATH_RULE_PATTERN.to_string(),
                    ambiguous: false,
                    min_length: 1,
                    max_length: 2048,
                    refine: RefineMode::Required,
                }],
            },
            handle: RwLock::new(handle),
            settings: RwLock::new(PathDetectSettings::default()),
        }
    }

    /// 使用当前注入的 `PluginHandle` 展开路径中的 `~`/`~/` 与环境变量占位符。
    fn expand_target(&self, content: &str) -> String {
        let handle = self.handle.read().clone();
        expand_env_vars(content, handle.as_deref())
    }
}

/// 路径形态判定（纯语法，无 IO）。
///
/// 命中任一形态即视为路径（允许无引号含空格路径如 `C:\Program Files`、`/home/box/My Docs`，
/// 拒绝根斜杠/双斜杠后紧跟空白如 `"/ foo"`、`"// comment"`）：
/// - 盘符绝对路径 `X:\` / `X:/`；UNC `\\server\share` 或 `//server/share`；
/// - Unix/Linux 绝对路径 `/` 或 `/<非空白>...`；家目录 `~` / `~/...`；
/// - 相对路径 `.\` / `..\` / `./` / `../`；
/// - 环境变量前缀 `%VAR%` 或 `%VAR%\...`（变量名仅允许字母数字与下划线）；
/// - POSIX `$VAR` / `${VAR}` 前缀（可选后续路径分隔符）。
pub(crate) fn looks_like_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    let mut chars = trimmed.chars();
    let (first, second) = (chars.next(), chars.next());
    if first.is_none() {
        return false;
    }
    // 盘符绝对路径：字母 + ':' + 分隔符
    if let (Some(drive), Some(':')) = (first, second)
        && drive.is_ascii_alphabetic()
        && matches!(chars.next(), Some('\\') | Some('/'))
    {
        return true;
    }
    // Unix 绝对路径与双斜杠 UNC：允许根 `/` 或 `/<非空白>...`，拒绝 `/ foo` 与 `// foo`
    if trimmed == "/" {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        return !rest.is_empty() && !rest.starts_with(char::is_whitespace);
    }
    if let Some(rest) = trimmed.strip_prefix('/') {
        return !rest.starts_with(char::is_whitespace);
    }
    // Windows UNC `\\server\share`：要求前缀后紧跟非空白字符
    if let Some(rest) = trimmed.strip_prefix("\\\\") {
        return !rest.is_empty() && !rest.starts_with(char::is_whitespace);
    }
    if trimmed == "~"
        || trimmed.starts_with("~/")
        || trimmed.starts_with(".\\")
        || trimmed.starts_with("./")
        || trimmed.starts_with("..\\")
        || trimmed.starts_with("../")
    {
        return true;
    }
    env_var_prefix(trimmed) || posix_env_prefix(trimmed)
}

/// 判断字符串是否以 `%VAR%` 环境变量形式开头（`%` 内为合法变量名，后续须为空或路径分隔符）。
fn env_var_prefix(text: &str) -> bool {
    if !text.starts_with('%') {
        return false;
    }
    let mut parts = text.splitn(3, '%');
    let _leading = parts.next();
    match (parts.next(), parts.next()) {
        (Some(name), Some(rest)) => {
            // 首字符须为字母或下划线：排除 `%1%`/`%2BAD%` 这类占位符与序号写法
            let valid_name = name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            valid_name && (rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/'))
        }
        _ => false,
    }
}

/// 判断是否以 POSIX `$VAR` / `${VAR}` 环境变量形式开头（后续须为空或路径分隔符）。
fn posix_env_prefix(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('$') else {
        return false;
    };
    if let Some(inner) = rest.strip_prefix('{') {
        let Some(end) = inner.find('}') else {
            return false;
        };
        let name = &inner[..end];
        let after = &inner[end + 1..];
        let valid_name = !name.is_empty()
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        return valid_name
            && (after.is_empty() || after.starts_with('/') || after.starts_with('\\'));
    }
    let name_len: usize = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .map(char::len_utf8)
        .sum();
    let name = &rest[..name_len];
    let after = &rest[name_len..];
    let valid_name = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    valid_name && (after.is_empty() || after.starts_with('/') || after.starts_with('\\'))
}

/// 校验 POSIX 环境变量名合法性（首字符须为 ASCII 字母或 `_`，其余为字母/数字/`_`）。
fn is_valid_posix_env_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 展开输入前导 `~` / `~/` 为宿主 `KnownPath::UserHome` 解析结果。
///
/// 参数：`input` - 原始路径；`handle` - 可选插件服务句柄。
/// 返回：`(展开后的家目录前缀, 待继续做环境变量展开的剩余后缀, 是否为 Windows 反斜杠风格家目录)`。
fn expand_leading_tilde<'a>(
    input: &'a str,
    handle: Option<&PluginHandle>,
) -> (String, &'a str, bool) {
    if input != "~" && !input.starts_with("~/") {
        return (String::new(), input, false);
    }
    let Some(home_raw) = handle
        .and_then(|h| h.resolve_path(KnownPath::UserHome).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return (String::new(), input, false);
    };

    let is_windows_home =
        home_raw.contains('\\') || home_raw.as_bytes().get(1).copied() == Some(b':');
    let Some(sub) = input.strip_prefix("~/") else {
        return (home_raw, "", is_windows_home);
    };

    if home_raw == "/" {
        return ("/".to_string(), sub, false);
    }
    if is_windows_home {
        let base = home_raw.trim_end_matches(['/', '\\']);
        let prefix = if base.is_empty() {
            home_raw
        } else {
            format!("{base}\\")
        };
        return (prefix, sub, true);
    }
    let base = home_raw.trim_end_matches('/');
    let prefix = if base.is_empty() {
        "/".to_string()
    } else {
        format!("{base}/")
    };
    (prefix, sub, false)
}

/// 展开路径中的前导 `~`/`~/`（经 `PluginHandle::resolve_path(KnownPath::UserHome)`）与
/// `%VAR%`、`$VAR`、`${VAR}` 环境变量；未定义或非法形式原样保留。
///
/// 参数：`input` - 归一化后的路径字符串；`handle` - 可选插件句柄（仅当提供句柄且成功解析家目录时展开 `~`）。
/// 返回：单遍展开后的路径字符串；已注入变量值内部含有的 `$` / `%` 不会被二次展开。
/// 仅在 `match_candidate`/`execute_action` 阶段调用（含环境与路径解析，非正则粗筛期）。
pub(crate) fn expand_env_vars(input: &str, handle: Option<&PluginHandle>) -> String {
    let (mut out, scan_slice, normalize_windows_sep) = expand_leading_tilde(input, handle);
    if !scan_slice.contains('%') && !scan_slice.contains('$') {
        if normalize_windows_sep {
            out.push_str(&scan_slice.replace('/', "\\"));
        } else {
            out.push_str(scan_slice);
        }
        return out;
    }

    let mut suffix = String::with_capacity(scan_slice.len());
    let mut rest = scan_slice;
    while !rest.is_empty() {
        let next_pct = rest.find('%');
        let next_dollar = rest.find('$');
        let (pos, marker) = match (next_pct, next_dollar) {
            (Some(p), Some(d)) => {
                if p <= d {
                    (p, '%')
                } else {
                    (d, '$')
                }
            }
            (Some(p), None) => (p, '%'),
            (None, Some(d)) => (d, '$'),
            (None, None) => break,
        };
        suffix.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        if marker == '%' {
            match after.find('%') {
                Some(end) => {
                    let name = &after[..end];
                    let valid = !name.is_empty()
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                    match (valid, std::env::var(name)) {
                        (true, Ok(value)) => suffix.push_str(&value),
                        _ => {
                            suffix.push('%');
                            suffix.push_str(name);
                            suffix.push('%');
                        }
                    }
                    rest = &after[end + 1..];
                }
                None => {
                    suffix.push('%');
                    rest = after;
                }
            }
        } else if let Some(inner) = after.strip_prefix('{') {
            match inner.find('}') {
                Some(end) => {
                    let name = &inner[..end];
                    match (is_valid_posix_env_name(name), std::env::var(name)) {
                        (true, Ok(value)) => suffix.push_str(&value),
                        _ => {
                            suffix.push_str("${");
                            suffix.push_str(name);
                            suffix.push('}');
                        }
                    }
                    rest = &inner[end + 1..];
                }
                None => {
                    suffix.push_str("${");
                    rest = inner;
                }
            }
        } else {
            let has_valid_start = after
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
            if has_valid_start {
                let name_len: usize = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .map(char::len_utf8)
                    .sum();
                let name = &after[..name_len];
                match std::env::var(name) {
                    Ok(value) => suffix.push_str(&value),
                    Err(_) => {
                        suffix.push('$');
                        suffix.push_str(name);
                    }
                }
                rest = &after[name_len..];
            } else {
                suffix.push('$');
                rest = after;
            }
        }
    }
    suffix.push_str(rest);
    if normalize_windows_sep {
        out.push_str(&suffix.replace('/', "\\"));
    } else {
        out.push_str(&suffix);
    }
    out
}

#[async_trait]
impl Configurable for PathDetectPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        // 无用户可配置项：是否检测由插件启用状态控制
        Vec::new()
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(&*self.settings.read()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: PathDetectSettings = serde_json::from_value(settings).unwrap_or_default();
        *self.settings.write() = parsed;
        Ok(())
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

#[async_trait]
impl Plugin for PathDetectPlugin {
    /// 保存或更新服务句柄（未传入时保留构造期已注入的句柄）。
    async fn init(
        &self,
        _ctx: &PluginContext,
        handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        if let Some(h) = handle {
            *self.handle.write() = Some(h);
        }
        Ok(())
    }

    /// 第一候选项精判：归一化引号/空白、校验路径形态、展开 `~`/环境变量并提供双 `Direct` 动作。
    async fn match_candidate(
        &self,
        _ctx: &PluginContext,
        req: &CandidateMatchRequest,
    ) -> CandidateMatchOutcome {
        if req.rule_id != RULE_ID_PATH {
            return CandidateMatchOutcome::Rejected;
        }
        let Some(content) = normalize_detector_input(&req.raw_query) else {
            return CandidateMatchOutcome::Rejected;
        };
        if !looks_like_path(content) {
            return CandidateMatchOutcome::Rejected;
        }
        let target = self.expand_target(content);

        CandidateMatchOutcome::Matched(CandidateMatchPreview {
            title: t_key!("path-detect", "trigger.label").to_string(),
            subtitle: target,
            icon: None,
            tier_override: None,
            actions: vec![
                TriggerAction {
                    id: ACTION_EXECUTE.to_string(),
                    label: t_key!("path-detect", "trigger.open").to_string(),
                    icon: None,
                    is_default: true,
                    shortcut_key: "Enter".to_string(),
                    behavior: TriggerActionBehavior::Direct { hide_window: true },
                },
                TriggerAction {
                    id: ACTION_OPEN_FOLDER.to_string(),
                    label: t_key!("path-detect", "trigger.openFolder").to_string(),
                    icon: None,
                    is_default: false,
                    shortcut_key: DEFAULT_OPEN_FOLDER_KEY.to_string(),
                    behavior: TriggerActionBehavior::Direct { hide_window: true },
                },
            ],
        })
    }

    /// 路径检测不再提供独立接管面板，固定返回空响应。
    async fn query(
        &self,
        _ctx: &PluginContext,
        _query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        Ok(QueryResponse::Empty)
    }

    /// 无状态执行动作：直接从 `payload["raw_query"]` 解析并展开路径，打开目标或所在文件夹。
    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: serde_json::Value,
    ) -> Result<(), PluginError> {
        let raw_query = payload
            .get("raw_query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PluginError::ActionFailed("目标路径不可用，请重新输入".to_string()))?;
        let content = normalize_detector_input(raw_query)
            .filter(|s| looks_like_path(s))
            .ok_or_else(|| PluginError::ActionFailed("目标路径无效，请重新输入".to_string()))?;
        let handle = self
            .handle
            .read()
            .clone()
            .ok_or_else(|| PluginError::ActionFailed("插件服务句柄不可用".to_string()))?;
        let target = expand_env_vars(content, Some(&handle));
        match action_id {
            ACTION_EXECUTE => handle
                .shell_open(OpenTarget::File(target))
                .await
                .map_err(|e| PluginError::ActionFailed(format!("打开路径失败: {}", e))),
            ACTION_OPEN_FOLDER => handle
                .shell_open_folder(&target)
                .await
                .map_err(|e| PluginError::ActionFailed(format!("打开所在文件夹失败: {}", e))),
            _ => Err(PluginError::ActionFailed(format!(
                "Unknown action: {}",
                action_id
            ))),
        }
    }
}

/// 构造 `path-detect` 内置插件装配规格。
///
/// 参数：`ctx` - 内置组件工厂上下文。
/// 返回：附带默认面板策略的 `BuiltinPluginSpec`。
fn build_path_detect_plugin(ctx: &InventoryContext) -> BuiltinPluginSpec {
    let plugin = Arc::new(PathDetectPlugin::with_handle(ctx.get_handle("path-detect")));
    let metadata = plugin.metadata.clone();
    let configurable: Arc<dyn Configurable> = plugin.clone();
    let plugin: Arc<dyn Plugin> = plugin;
    BuiltinPluginSpec::new(configurable, plugin, metadata)
}

::inventory::submit! {
    PluginEntry {
        component_id: PATH_DETECT_PLUGIN_ID,
        priority: 10,
        factory: build_path_detect_plugin
    }
}

#[cfg(test)]
mod tests {
    use super::{expand_env_vars, looks_like_path, normalize_detector_input};

    /// 命中形态：盘符、UNC、Unix 绝对/家目录、相对路径、环境变量路径及合法含空格路径。
    #[test]
    fn matches_path_shapes() {
        for raw in [
            "C:\\",
            "C:\\Users\\",
            "C:\\Program Files",
            "d:/projects/foo",
            "\\\\server\\share",
            "//server/share",
            ".\\build",
            "../src",
            "%PATH%",
            "%PATH%\\sub",
            "  C:\\Users  ",
            "/etc/hosts",
            "/",
            "~/Documents",
            "~/My Docs",
            "~",
            "$HOME/Documents",
            "${HOME}/Documents",
            "\"/home/box/My Docs\"",
            "/home/box/My Docs",
            "\"C:\\Program Files\"",
        ] {
            let normalized = normalize_detector_input(raw).expect("应能归一化");
            assert!(looks_like_path(normalized), "应判定为路径: {raw}");
        }
    }

    /// 不命中：空串、未闭合引号、根斜杠紧跟空格、非路径文本、URL。
    #[test]
    fn rejects_non_path_shapes() {
        for raw in [
            "",
            "   ",
            "\"\"",
            "\"C:\\Program Files",
            "/ foo",
            "// comment",
            "\\\\",
            "visual studio code",
            "C:",
            "1:\\foo",
            "https://example.com",
            "example.com/path",
            "%",
            "%%",
            "%1BAD%",
            "$foo bar",
        ] {
            let matched = normalize_detector_input(raw).is_some_and(looks_like_path);
            assert!(!matched, "不应判定为路径: {raw}");
        }
    }

    /// 环境变量展开：已定义变量替换为取值，未定义/非法形式原样保留。
    #[test]
    fn expands_env_vars() {
        let raw = format!("%{0}%\\Desktop", "PATH");
        let expanded = expand_env_vars(&raw, None);
        assert!(!expanded.starts_with('%'), "已定义变量应被展开: {expanded}");
        assert!(expanded.ends_with("\\Desktop"));

        assert_eq!(expand_env_vars("C:\\plain", None), "C:\\plain");
        assert_eq!(
            expand_env_vars("%NOT_DEFINED_XYZ%\\a", None),
            "%NOT_DEFINED_XYZ%\\a"
        );
        assert_eq!(expand_env_vars("%BAD-NAME%", None), "%BAD-NAME%");
        assert_eq!(
            expand_env_vars("$NOT_DEFINED_XYZ/a", None),
            "$NOT_DEFINED_XYZ/a"
        );
        assert_eq!(
            expand_env_vars("${NOT_DEFINED_XYZ}/a", None),
            "${NOT_DEFINED_XYZ}/a"
        );
    }

    #[tokio::test]
    async fn match_candidate_accepts_windows_and_linux_posix_paths_and_dual_actions() {
        use hare_plugin_api::{
            CandidateMatchOutcome, CandidateMatchRequest, MatchRule, Plugin, PluginContext,
            RefineMode, TriggerActionBehavior,
        };

        let plugin = super::PathDetectPlugin::new();
        assert_eq!(
            plugin.metadata.supported_os,
            vec!["windows".to_string(), "linux".to_string()]
        );
        assert!(
            matches!(
                plugin.metadata.match_rules.as_slice(),
                [MatchRule::Regex {
                    id,
                    ambiguous: false,
                    refine: RefineMode::Required,
                    ..
                }] if id == "path"
            ),
            "path-detect 应声明 id=path 的 Strict Required Regex 规则，实际: {:?}",
            plugin.metadata.match_rules
        );

        let ctx = PluginContext::new("trace-path-match");
        let valid_cases = [
            "C:\\Program Files",
            "%PATH%\\sub",
            "\"C:\\Program Files\"",
            "\\\\server\\share",
            "/etc/hosts",
            "/",
            "~",
            "~/Documents",
            "$HOME/Documents",
            "${HOME}/Documents",
            "\"/home/box/My Docs\"",
            "/home/box/My Docs",
        ];

        for raw in valid_cases {
            let outcome = plugin
                .match_candidate(
                    &ctx,
                    &CandidateMatchRequest {
                        rule_id: "path".to_string(),
                        raw_query: raw.to_string(),
                        is_paste: false,
                    },
                )
                .await;
            match outcome {
                CandidateMatchOutcome::Matched(preview) => {
                    assert_eq!(preview.tier_override, None, "路径候选应保持 Strict: {raw}");
                    assert_eq!(preview.actions.len(), 2, "路径候选应有双动作: {raw}");
                    assert_eq!(preview.actions[0].id, "execute");
                    assert!(preview.actions[0].is_default);
                    assert_eq!(
                        preview.actions[0].behavior,
                        TriggerActionBehavior::Direct { hide_window: true }
                    );
                    assert_eq!(preview.actions[1].id, "open_folder");
                    assert!(!preview.actions[1].is_default);
                    assert_eq!(preview.actions[1].shortcut_key, "Ctrl+Enter");
                    assert_eq!(
                        preview.actions[1].behavior,
                        TriggerActionBehavior::Direct { hide_window: true }
                    );
                    if raw == "%PATH%\\sub" {
                        assert!(
                            !preview.subtitle.starts_with('%')
                                && preview.subtitle.ends_with("\\sub"),
                            "副标题应展开跨平台 PATH 环境变量，实际: {}",
                            preview.subtitle
                        );
                    }
                    if raw == "\"C:\\Program Files\"" {
                        assert_eq!(preview.subtitle, "C:\\Program Files");
                    }
                    if raw == "\"/home/box/My Docs\"" {
                        assert_eq!(preview.subtitle, "/home/box/My Docs");
                    }
                }
                other => panic!("合法路径 {raw:?} 应返回 Matched，实际: {other:?}"),
            }
        }

        for invalid in ["C:", "/ foo", "visual studio code"] {
            let outcome = plugin
                .match_candidate(
                    &ctx,
                    &CandidateMatchRequest {
                        rule_id: "path".to_string(),
                        raw_query: invalid.to_string(),
                        is_paste: false,
                    },
                )
                .await;
            assert_eq!(
                outcome,
                CandidateMatchOutcome::Rejected,
                "非法输入 {invalid:?} 应返回 Rejected"
            );
        }
    }

    #[tokio::test]
    async fn execute_action_uses_payload_raw_query_directly() {
        use hare_plugin_api::host::OpenTarget;
        use hare_plugin_api::mock::helpers::mock_plugin_handle_recording;
        use hare_plugin_api::{Plugin, PluginContext};
        use serde_json::json;

        let plugin = super::PathDetectPlugin::new();
        let (handle, shell, _clipboard) = mock_plugin_handle_recording();
        let ctx = PluginContext::new("trace-path-exec");
        plugin.init(&ctx, Some(handle)).await.expect("init ok");

        // 不调用 query()，直接通过 payload["raw_query"] 执行打开与打开所在文件夹
        plugin
            .execute_action(
                &ctx,
                "execute",
                json!({ "raw_query": "\"C:\\Program Files\"" }),
            )
            .await
            .expect("execute 应成功");
        plugin
            .execute_action(&ctx, "open_folder", json!({ "raw_query": "%PATH%\\sub" }))
            .await
            .expect("open_folder 应成功");

        {
            let opens = shell.opens.lock();
            assert_eq!(opens.len(), 1);
            assert!(
                matches!(&opens[0], OpenTarget::File(p) if p == "C:\\Program Files"),
                "期望打开 C:\\Program Files，实际: {:?}",
                opens[0]
            );
        }
    }

    #[tokio::test]
    async fn path_detect_expands_posix_tilde_and_windows_env_vars() {
        use crate::sdk::{HostApi, PluginSdkConfig};
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::path::{KnownPath, PathResolver};
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::storage::storage_service::StorageService;
        use hare_plugin_api::services::timer::TokioTimerManager;
        use hare_plugin_api::{
            CandidateMatchOutcome, CandidateMatchRequest, HostApiError, Plugin, PluginContext,
        };
        use std::sync::Arc;

        /// 测试桩：返回预设用户 Home 目录以验证 `KnownPath::UserHome` 解析与 `~` 展开。
        struct HomePathResolver(String);
        impl PathResolver for HomePathResolver {
            fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError> {
                match path {
                    KnownPath::UserHome => Ok(self.0.clone()),
                    _ => Ok(String::new()),
                }
            }
        }

        // 复用进程启动期已存在的只读路径环境变量，避免并行单元测试中调用 unsafe set_var/remove_var 引发跨线程 UB。
        let (env_key, env_value) = [
            "CARGO_MANIFEST_DIR",
            "HOME",
            "USERPROFILE",
            "TEMP",
            "TMPDIR",
        ]
        .into_iter()
        .find_map(|key| {
            std::env::var(key)
                .ok()
                .filter(|val| !val.is_empty())
                .map(|val| (key, val))
        })
        .expect("test process must have an existing path environment variable");

        let home_dir = "/home/hare-tester";
        let storage: Arc<dyn StorageService> = Arc::new(StubStorageService);
        let mut platform = mock_platform_services();
        platform.path_resolver = Arc::new(HomePathResolver(home_dir.to_string()));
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
        let handle = host_api.register("path-detect", PluginSdkConfig::default());
        let plugin = super::PathDetectPlugin::with_handle(handle.clone());
        let ctx = PluginContext::new("trace-path-expand");

        let cases = [
            (format!("%{env_key}%\\sub"), format!("{env_value}\\sub")),
            (format!("${env_key}/sub"), format!("{env_value}/sub")),
            (format!("${{{env_key}}}/sub"), format!("{env_value}/sub")),
            ("~/sub".to_string(), format!("{home_dir}/sub")),
            ("~".to_string(), home_dir.to_string()),
        ];

        for (raw, expected) in cases {
            assert_eq!(
                expand_env_vars(&raw, Some(&handle)),
                expected,
                "expand_env_vars 展开失败: {raw}"
            );
            let outcome = plugin
                .match_candidate(
                    &ctx,
                    &CandidateMatchRequest {
                        rule_id: "path".to_string(),
                        raw_query: raw.clone(),
                        is_paste: false,
                    },
                )
                .await;
            match outcome {
                CandidateMatchOutcome::Matched(preview) => {
                    assert_eq!(
                        preview.subtitle, expected,
                        "match_candidate 副标题未正确展开路径: {raw}"
                    );
                }
                other => panic!("合法路径 {raw:?} 应命中，实际: {other:?}"),
            }
        }

        host_api.unregister("path-detect");
    }
}
