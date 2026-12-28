use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
};
use hare_plugin_api::host::{OpenTarget, PluginHandle};
use hare_plugin_api::{
    CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest, MatchRule, MatchTier,
    Plugin, PluginContext, PluginError, PluginKind, PluginMetadata, PluginMode, Query,
    QueryResponse, RefineMode, TriggerAction, TriggerActionBehavior,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::normalize_detector_input;
use crate::core::config::setting_builders::SchemaBuilder;
use crate::plugin_framework::builtin_registry::{BuiltinPluginSpec, InventoryContext, PluginEntry};

/// 内置网址检测插件唯一 ID（组件、元数据与前端图标映射共用）。
pub const URL_DETECT_PLUGIN_ID: &str = "url-detect";

/// 第一候选项匹配规则 ID：网址检测。
const RULE_ID_URL: &str = "url";

/// 网址形态粗筛正则：命中带 scheme URL（大小写不敏感）或形如 `host.tld` 的裸域名。
///
/// 满足宿主哨兵护栏：不匹配纯字母单词（`a`/`chrome`/`wechat`/`notepad`），从而保持 `MatchTier::Strict`。
const URL_RULE_PATTERN: &str = r#"(?i)^\s*"?(?:(?:https?|ftp|file)://\S+|[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)+(?::\d+)?(?:[/?#]\S*)?)"?\s*$"#;

/// 网址形态检测插件的配置结构。
///
/// 数据来源：`ConfigManager` 中组件 `url-detect` 的 settings 段（键名 snake_case）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UrlDetectSettings {
    /// 裸域名（无 scheme，如 `github.com`）是否视为网址。
    /// true（默认）= 裸域名也识别为 `Ambiguous` 候选；false = 仅带 scheme 的输入命中。
    #[serde(
        rename = "bare_domain_enabled",
        default = "default_bare_domain_enabled"
    )]
    pub bare_domain_enabled: bool,
}

/// 裸域名判定的默认值：开启（用户输入 `github.com` 即视为网址）。
fn default_bare_domain_enabled() -> bool {
    true
}

impl Default for UrlDetectSettings {
    fn default() -> Self {
        Self {
            bare_domain_enabled: default_bare_domain_enabled(),
        }
    }
}

/// 网址形态检测插件 —— 输入形态像网址时提供第一候选项，确认后无状态用默认浏览器打开。
///
/// 使用范围：内置插件（经 `PluginEntry` 由 builtin_registry 注册），通过 `MatchRule::Regex` 粗筛
/// 与 `Plugin::match_candidate` 精判产出动态候选项。**不补全 scheme**：裸域名按原样交给系统 shell
/// （与"运行"对话框行为一致），由用户为自己的输入负责。
pub struct UrlDetectPlugin {
    /// 组件身份（id、名称、描述、类型、优先级）。
    core: ComponentCore,
    /// 插件级元数据（无显式触发词，仅通过 `match_rules` 参与第一候选项匹配）。
    metadata: PluginMetadata,
    /// PluginHandle（init 时发放），供 shell 能力访问。
    handle: RwLock<Option<Arc<PluginHandle>>>,
    /// 设置（内部可变性：apply_settings 时写入，match_candidate/execute_action 时读取）。
    settings: RwLock<UrlDetectSettings>,
}

impl Default for UrlDetectPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl UrlDetectPlugin {
    /// 创建插件实例（元数据与组件身份均使用 i18n key，前端按 key-or-literal 渲染）。
    pub fn new() -> Self {
        Self {
            core: ComponentCore::new(
                URL_DETECT_PLUGIN_ID.to_string(),
                t_key!("url-detect", "name").to_string(),
                t_key!("url-detect", "description").to_string(),
                ComponentType::Plugin,
                11,
            ),
            metadata: PluginMetadata {
                id: URL_DETECT_PLUGIN_ID.to_string(),
                name: t_key!("url-detect", "name").to_string(),
                // 内置插件无独立版本/作者（随应用分发），UI 按内置标识展示
                version: String::new(),
                description: t_key!("url-detect", "description").to_string(),
                author: String::new(),
                trigger_keywords: Vec::new(),
                trigger_description: Some(t_key!("url-detect", "triggerDescription").to_string()),
                // 网址形态判定与平台无关
                supported_os: vec![
                    "windows".to_string(),
                    "macos".to_string(),
                    "linux".to_string(),
                ],
                // 路由优先级：数值小者优先；排在 path-detect(10) 之后
                priority: 11,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: vec![MatchRule::Regex {
                    id: RULE_ID_URL.to_string(),
                    label: t_key!("url-detect", "trigger.label").to_string(),
                    description: Some(t_key!("url-detect", "trigger.desc").to_string()),
                    pattern: URL_RULE_PATTERN.to_string(),
                    ambiguous: false,
                    min_length: 4,
                    max_length: 2048,
                    refine: RefineMode::Required,
                }],
            },
            handle: RwLock::new(None),
            settings: RwLock::new(UrlDetectSettings::default()),
        }
    }
}

/// 带 scheme 的网址前缀（大小写不敏感）。
const URL_SCHEMES: [&str; 4] = ["http://", "https://", "ftp://", "file://"];

/// 常见文件扩展名 —— 用于排除"看起来像域名"的文件名（`snipaste.exe`、`node.js`）。
/// 命中即不视为裸域名（这类输入应交给搜索/路径检测）。
const FILE_EXTENSION_DENY: [&str; 34] = [
    "exe", "lnk", "bat", "cmd", "ps1", "msi", "dll", "sys", "ini", "log", "cfg", "txt", "md",
    "json", "toml", "yaml", "yml", "rs", "ts", "js", "tsx", "jsx", "py", "java", "c", "cpp", "h",
    "go", "rb", "php", "html", "css", "zip", "rar",
];

/// 常见顶级域 —— 单点域名（两段标签）只有命中此表才视为网址；
/// 三段及以上标签（如 `www.foo.bar`）不要求命中，以覆盖新顶级域。
const COMMON_TLDS: [&str; 40] = [
    "com", "org", "net", "edu", "gov", "mil", "int", "io", "dev", "app", "ai", "cn", "uk", "jp",
    "de", "fr", "ru", "br", "in", "au", "ca", "kr", "tw", "hk", "sg", "us", "me", "co", "info",
    "biz", "tv", "cc", "xyz", "top", "site", "online", "store", "tech", "cloud", "sh",
];

/// 判断文本是否带合法网址 scheme 前缀（大小写不敏感，且 scheme 后至少含 1 个非空白字符）。
fn has_url_scheme(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    URL_SCHEMES
        .iter()
        .any(|scheme| lower.starts_with(scheme) && text.len() > scheme.len())
}

/// 网址形态判定（纯语法，无 IO）。
///
/// 命中任一形态即视为网址：
/// - 带 scheme（`http://` / `https://` / `ftp://` / `file://`，大小写不敏感）；
/// - 裸域名（仅当 `bare_domain_enabled`）：无空格、不含反斜杠、形如 `host.tld[:port][/path]`，
///   末段为字母且不在文件扩展名黑名单；两段标签时顶级域须命中常见表，三段及以上放宽。
pub(crate) fn looks_like_url(raw: &str, bare_domain_enabled: bool) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return false;
    }
    if has_url_scheme(trimmed) {
        return true;
    }
    if !bare_domain_enabled {
        return false;
    }
    is_bare_domain(trimmed)
}

/// 裸域形态判定：标签结构与顶级域双重校验，排除文件名与含空格输入。
fn is_bare_domain(text: &str) -> bool {
    if text.contains(char::is_whitespace) || text.contains('\\') {
        return false;
    }
    // 去掉路径/查询/锚点后缀后只看主机段
    let host = text.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() {
        return false;
    }
    // 可选端口：仅允许数字端口
    let host = match host.rsplit_once(':') {
        Some((head, port)) => {
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            head
        }
        None => host,
    };
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let valid_label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if !labels.iter().all(|label| valid_label(label)) {
        return false;
    }
    let tld = labels[labels.len() - 1].to_ascii_lowercase();
    if tld.len() < 2 || tld.len() > 24 || !tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    // 文件扩展名黑名单优先于域名判定：`main.rs` / `snipaste.exe` / `foo.bar.exe` 这类
    // 输入与"裸域名"在语法上不可区分，一律不视为网址（`https://docs.rs` 之类的显式
    // scheme 写法不受影响）。
    if FILE_EXTENSION_DENY.contains(&tld.as_str()) {
        return false;
    }
    // 两段标签（`github.com`）要求顶级域常见；三段及以上（`www.foo.xyz`）放宽，
    // 以覆盖新顶级域与多级子域。
    labels.len() > 2 || COMMON_TLDS.contains(&tld.as_str())
}

#[async_trait]
impl Configurable for UrlDetectPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::boolean(
                "bare_domain_enabled",
                t_key!("url-detect", "fields.bare_domain_enabled.label"),
                t_key!("url-detect", "fields.bare_domain_enabled.desc"),
            )
            .note(t_key!("url-detect", "fields.bare_domain_enabled.note"))
            .order(1)
            .default(true)
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(&*self.settings.read()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: UrlDetectSettings = serde_json::from_value(settings).unwrap_or_default();
        *self.settings.write() = parsed;
        Ok(())
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

#[async_trait]
impl Plugin for UrlDetectPlugin {
    /// 保存服务句柄（execute_action 经句柄访问 shell 能力）。
    async fn init(
        &self,
        _ctx: &PluginContext,
        handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        *self.handle.write() = handle;
        Ok(())
    }

    /// 第一候选项精判：带 scheme 保持 `Strict`，裸域名经 `tier_override` 降为 `Ambiguous`。
    async fn match_candidate(
        &self,
        _ctx: &PluginContext,
        req: &CandidateMatchRequest,
    ) -> CandidateMatchOutcome {
        if req.rule_id != RULE_ID_URL {
            return CandidateMatchOutcome::Rejected;
        }
        let Some(target) = normalize_detector_input(&req.raw_query) else {
            return CandidateMatchOutcome::Rejected;
        };
        if target.contains(char::is_whitespace) {
            return CandidateMatchOutcome::Rejected;
        }
        let tier_override = if has_url_scheme(target) {
            None
        } else if self.settings.read().bare_domain_enabled && is_bare_domain(target) {
            Some(MatchTier::Ambiguous)
        } else {
            return CandidateMatchOutcome::Rejected;
        };

        CandidateMatchOutcome::Matched(CandidateMatchPreview {
            title: t_key!("url-detect", "trigger.label").to_string(),
            subtitle: target.to_string(),
            icon: None,
            tier_override,
            actions: vec![TriggerAction {
                id: "execute".to_string(),
                label: t_key!("url-detect", "trigger.open").to_string(),
                icon: None,
                is_default: true,
                shortcut_key: "Enter".to_string(),
                behavior: TriggerActionBehavior::Direct { hide_window: true },
            }],
        })
    }

    /// 网址检测不再提供独立接管面板，固定返回空响应。
    async fn query(
        &self,
        _ctx: &PluginContext,
        _query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        Ok(QueryResponse::Empty)
    }

    /// 无状态执行动作：直接从 `payload["raw_query"]` 解析目标网址并用系统默认方式打开。
    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: serde_json::Value,
    ) -> Result<(), PluginError> {
        let raw_query = payload
            .get("raw_query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PluginError::ActionFailed("目标网址不可用，请重新输入".to_string()))?;
        let bare_domain_enabled = self.settings.read().bare_domain_enabled;
        let target = normalize_detector_input(raw_query)
            .filter(|s| looks_like_url(s, bare_domain_enabled))
            .ok_or_else(|| PluginError::ActionFailed("目标网址无效，请重新输入".to_string()))?
            .to_string();
        let handle = self
            .handle
            .read()
            .clone()
            .ok_or_else(|| PluginError::ActionFailed("插件服务句柄不可用".to_string()))?;
        match action_id {
            "execute" => handle
                .shell_open(OpenTarget::Url(target))
                .await
                .map_err(|e| PluginError::ActionFailed(format!("打开网址失败: {}", e))),
            _ => Err(PluginError::ActionFailed(format!(
                "Unknown action: {}",
                action_id
            ))),
        }
    }
}

/// 构造 `url-detect` 内置插件装配规格。
///
/// 参数：`_ctx` - 内置组件工厂上下文。
/// 返回：附带默认面板策略的 `BuiltinPluginSpec`。
fn build_url_detect_plugin(_ctx: &InventoryContext) -> BuiltinPluginSpec {
    let plugin = Arc::new(UrlDetectPlugin::new());
    let metadata = plugin.metadata.clone();
    let configurable: Arc<dyn Configurable> = plugin.clone();
    let plugin: Arc<dyn Plugin> = plugin;
    BuiltinPluginSpec::new(configurable, plugin, metadata)
}

::inventory::submit! {
    PluginEntry {
        component_id: URL_DETECT_PLUGIN_ID,
        priority: 11,
        factory: build_url_detect_plugin
    }
}

#[cfg(test)]
mod tests {
    use super::{looks_like_url, normalize_detector_input};

    /// 带 scheme 一律命中（大小写不敏感），与裸域名开关无关。
    #[test]
    fn matches_scheme_urls() {
        for raw in [
            "https://example.com",
            "HTTP://Example.COM/path",
            "http://localhost:8080",
            "ftp://files.example.com",
            "file:///C:/tmp/a.txt",
            "  https://example.com  ",
            "\"https://example.com\"",
        ] {
            let normalized = normalize_detector_input(raw).expect("应能归一化");
            assert!(looks_like_url(normalized, true), "应判定为网址: {raw}");
            assert!(
                looks_like_url(normalized, false),
                "带 scheme 不应受裸域名开关影响: {raw}"
            );
        }
    }

    /// 裸域名：常见顶级域与多段域名命中；文件名、含空格、单段、非法端口不命中。
    #[test]
    fn matches_bare_domains() {
        for raw in [
            "github.com",
            "www.google.com",
            "example.com/path?q=1",
            "npmjs.com:443",
            "a.b.xyz",
            "\"example.com/path?q=1\"",
        ] {
            let normalized = normalize_detector_input(raw).expect("应能归一化");
            assert!(looks_like_url(normalized, true), "应判定为网址: {raw}");
        }
        for raw in [
            "snipaste.exe",
            "node.js",
            "main.rs",
            "docs.rs",
            "foo.bar.exe",
            "visual studio code",
            "localhost",
            "foo.invalidtld",
            "foo.com:abc",
            "foo.com:",
            "-foo.com",
            "foo-.com",
            "example.com\\\\share",
            "C:\\Users",
            "https://",
        ] {
            let matched = normalize_detector_input(raw).is_some_and(|s| looks_like_url(s, true));
            assert!(!matched, "不应判定为网址: {raw}");
        }
    }

    /// 关闭裸域名开关后，仅带 scheme 的输入命中。
    #[test]
    fn bare_domain_toggle_disables_shape_detection() {
        assert!(!looks_like_url("github.com", false));
        assert!(looks_like_url("https://github.com", false));
    }

    #[tokio::test]
    async fn match_candidate_returns_strict_for_scheme_and_ambiguous_for_bare_domain() {
        use hare_plugin_api::{
            CandidateMatchOutcome, CandidateMatchRequest, MatchRule, MatchTier, Plugin,
            PluginContext, RefineMode, TriggerActionBehavior,
        };
        use serde_json::json;

        let plugin = super::UrlDetectPlugin::new();
        // 元数据须声明 Regex 规则且 refine = Required
        assert!(
            matches!(
                plugin.metadata.match_rules.as_slice(),
                [MatchRule::Regex {
                    id,
                    ambiguous: false,
                    refine: RefineMode::Required,
                    ..
                }] if id == "url"
            ),
            "url-detect 应声明 id=url 的 Strict Required Regex 规则，实际: {:?}",
            plugin.metadata.match_rules
        );

        let ctx = PluginContext::new("trace-url-match");
        // 带 scheme 的网址保持 Strict（tier_override == None）且带 Direct execute 动作
        let scheme_out = plugin
            .match_candidate(
                &ctx,
                &CandidateMatchRequest {
                    rule_id: "url".to_string(),
                    raw_query: "https://github.com".to_string(),
                    is_paste: false,
                },
            )
            .await;
        match scheme_out {
            CandidateMatchOutcome::Matched(preview) => {
                assert_eq!(preview.tier_override, None);
                assert_eq!(preview.subtitle, "https://github.com");
                assert_eq!(preview.actions.len(), 1);
                assert_eq!(preview.actions[0].id, "execute");
                assert!(preview.actions[0].is_default);
                assert_eq!(
                    preview.actions[0].behavior,
                    TriggerActionBehavior::Direct { hide_window: true }
                );
            }
            other => panic!("https://github.com 应返回 Matched，实际: {other:?}"),
        }

        // 裸域名经 tier_override 降级为 Ambiguous
        let bare_out = plugin
            .match_candidate(
                &ctx,
                &CandidateMatchRequest {
                    rule_id: "url".to_string(),
                    raw_query: "github.com".to_string(),
                    is_paste: false,
                },
            )
            .await;
        match bare_out {
            CandidateMatchOutcome::Matched(preview) => {
                assert_eq!(preview.tier_override, Some(MatchTier::Ambiguous));
                assert_eq!(preview.subtitle, "github.com");
            }
            other => panic!("github.com 应返回 Matched(Ambiguous)，实际: {other:?}"),
        }

        // 文件扩展名黑名单拒绝 docs.rs / snipaste.exe
        for denied in ["docs.rs", "snipaste.exe"] {
            let out = plugin
                .match_candidate(
                    &ctx,
                    &CandidateMatchRequest {
                        rule_id: "url".to_string(),
                        raw_query: denied.to_string(),
                        is_paste: false,
                    },
                )
                .await;
            assert_eq!(out, CandidateMatchOutcome::Rejected, "{denied} 应被拒绝");
        }

        // 关闭 bare_domain_enabled 后裸域名被拒绝，带 scheme 仍放行
        use hare_plugin_api::config::Configurable;
        plugin
            .apply_settings(json!({ "bare_domain_enabled": false }))
            .await
            .expect("应用设置应成功");
        let disabled_bare = plugin
            .match_candidate(
                &ctx,
                &CandidateMatchRequest {
                    rule_id: "url".to_string(),
                    raw_query: "github.com".to_string(),
                    is_paste: false,
                },
            )
            .await;
        assert_eq!(disabled_bare, CandidateMatchOutcome::Rejected);

        let enabled_scheme = plugin
            .match_candidate(
                &ctx,
                &CandidateMatchRequest {
                    rule_id: "url".to_string(),
                    raw_query: "https://github.com".to_string(),
                    is_paste: false,
                },
            )
            .await;
        assert!(matches!(enabled_scheme, CandidateMatchOutcome::Matched(_)));
    }

    #[tokio::test]
    async fn execute_action_uses_payload_raw_query_directly() {
        use hare_plugin_api::host::OpenTarget;
        use hare_plugin_api::mock::helpers::mock_plugin_handle_recording;
        use hare_plugin_api::{Plugin, PluginContext};
        use serde_json::json;

        let plugin = super::UrlDetectPlugin::new();
        let (handle, shell, _clipboard) = mock_plugin_handle_recording();
        let ctx = PluginContext::new("trace-url-exec");
        plugin.init(&ctx, Some(handle)).await.expect("init ok");

        // 不调用 query()，直接携带 payload["raw_query"] 执行
        plugin
            .execute_action(
                &ctx,
                "execute",
                json!({ "raw_query": "https://example.com" }),
            )
            .await
            .expect("execute_action 应直接解析 payload.raw_query 并打开");

        let opens = shell.opens.lock();
        assert_eq!(opens.len(), 1);
        assert!(
            matches!(&opens[0], OpenTarget::Url(url) if url == "https://example.com"),
            "期望打开 https://example.com，实际: {:?}",
            opens[0]
        );
    }
}
