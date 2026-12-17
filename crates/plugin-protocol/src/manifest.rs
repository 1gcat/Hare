use hare_plugin_api::{MatchRule, PluginMode};
use serde::{Deserialize, Serialize};

/// 插件可申请的高危宿主能力权限枚举（`manifest.toml` `[permissions].allow`）。
///
/// 使用范围：清单反序列化、安装确认弹窗风险提示、`PluginHostCallHandler` 权限门控；
/// 按 Spec §5.1.1 约定使用 snake_case 序列化键名，缺失时默认全拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PluginPermission {
    /// Shell 能力：`host/shell.open`、`host/shell.open_folder`、`host/shell.execute_command`（序列化为 `"shell"`）。
    #[serde(rename = "shell")]
    Shell,
    /// UAC 管理员提权能力：`host/shell.execute_elevation`（序列化为 `"elevation"`）。
    #[serde(rename = "elevation")]
    Elevation,
    /// 宿主模型能力：`host/model.list`、`chat`、`embedding`、`similarity`（序列化为 `"model"`）。
    #[serde(rename = "model")]
    Model,
    /// 剪贴板与系统参数上下文：`host/clipboard.set_text`、`host/parameter.resolve`（序列化为 `"clipboard"`）。
    #[serde(rename = "clipboard")]
    Clipboard,
    /// 窗口激活能力：`host/window.activate_by_process`、`activate_by_pid`、`activate_by_title`（序列化为 `"window"`）。
    #[serde(rename = "window")]
    Window,
    /// 已安装应用枚举与启动：`host/app.enumerate`、`host/app.launch`（序列化为 `"apps"`）。
    #[serde(rename = "apps")]
    Apps,
    /// 全局输入与系统事件订阅：`host/hotkey.subscribe`、`focus.subscribe`、`installation.subscribe`（序列化为 `"events"`）。
    #[serde(rename = "events")]
    Events,
    /// 外部用户目录解析与快捷方式/本地化名称读取：`host/path.resolve`（非 `App*`）、`resolve_lnk`、`localized_names`（序列化为 `"path_external"`）。
    #[serde(rename = "path_external")]
    PathExternal,
}

/// 插件权限声明段（反序列化自 `manifest.toml` 中的 `[permissions]`）。
///
/// 使用范围：`Manifest.permissions`、安装预检确认与宿主权限门控表；
/// 缺失该段或省略 `allow` 时默认为空集（拒绝全部 8 类高危权限）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionsSection {
    /// 允许调用的高危宿主能力列表（默认为空，拒绝一切高危宿主调用）。
    #[serde(default, rename = "allow")]
    pub allow: Vec<PluginPermission>,
}

/// 顶层插件 manifest，从 `manifest.toml` 反序列化，也可序列化为 JSON 返回给前端。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    /// 插件元信息（ID、名称、版本、作者等）
    #[serde(rename = "plugin")]
    pub plugin: PluginSection,
    /// 运行时配置（启动命令、超时、自动重启策略）
    #[serde(default, rename = "runtime")]
    pub runtime: RuntimeSection,
    /// 组件声明（插件对外提供哪些能力）
    #[serde(default, rename = "components")]
    pub components: ComponentsSection,
    /// 插件 UI 入口（第三方插件可选的 gpui-shell 脚本界面）
    #[serde(default, rename = "ui")]
    pub ui: Option<UiSection>,
    /// 插件图标文件路径
    #[serde(default, rename = "icon")]
    pub icon: Option<IconSection>,
    /// 高危宿主能力权限声明（缺失时默认为空集，拒绝全部高危权限）
    #[serde(default, rename = "permissions")]
    pub permissions: PermissionsSection,
}

/// 插件元信息段。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSection {
    /// 插件唯一标识，反向域名格式，如 `com.example.my-plugin`
    #[serde(rename = "id")]
    pub id: String,
    /// 显示名称
    #[serde(rename = "name")]
    pub name: String,
    /// 语义版本号
    #[serde(rename = "version")]
    pub version: String,
    /// 声明的目标协议版本（可选，如 `"3.0"`）；若显式填写，须与宿主 `PROTOCOL_VERSION` 主版本兼容
    #[serde(default, rename = "protocolVersion")]
    pub protocol_version: Option<String>,
    /// 简短描述
    #[serde(rename = "description")]
    pub description: String,
    /// 作者名
    #[serde(rename = "author")]
    pub author: String,
    /// 插件形态：`inline`（行内，触发词路由）或 `panel`（独立插件，候选项/热键唤醒）。
    /// 当 `components.provides` 不含 `"plugin"` 时可省略（默认视为 `PluginMode::Inline`）；
    /// 包含 `"plugin"` 时由 `validate_manifest` 强制要求显式填写。
    #[serde(default, rename = "mode")]
    pub mode: Option<PluginMode>,
    /// 搜索窗内唤醒快捷键（如 `Ctrl+E`）。可空；仅在 Hare 主搜索窗获焦且 `mode = panel` 时生效
    #[serde(default, rename = "hotkey")]
    pub hotkey: Option<String>,
    /// 触发关键词；`panel` 形态下作为默认候选项的匹配关键字。
    /// 行内插件默认按"触发词 + 空格"路由；插件可在代码中覆盖 `Plugin::match_query` 自定义判定。
    /// 当 `components.provides` 不含 `"plugin"` 时可省略（默认视为空列表 `[]`）；
    /// 包含 `"plugin"` 时由 `validate_manifest` 强制要求显式填写。
    #[serde(default, rename = "triggerKeywords")]
    pub trigger_keywords: Option<Vec<String>>,
    /// 动态触发说明（可选）：无触发词、由 `Plugin::match_query` 自定义判定的行内插件，
    /// 用一句自然语言说明满足什么形态的输入会被命中（如"输入形如网址时"）。
    /// 用于设置页展示与 AI 助手的设置说明书（解释该插件为何没有触发词），不参与路由判定。
    #[serde(default, rename = "triggerDescription")]
    pub trigger_description: Option<String>,
    /// 支持的操作系统标识（如 `["windows"]`）
    #[serde(rename = "supportedOs")]
    pub supported_os: Vec<String>,
    /// 默认搜索候选项优先级。
    /// 当 `components.provides` 不含 `"plugin"` 时可省略（默认视为 `100`）；
    /// 包含 `"plugin"` 时由 `validate_manifest` 强制要求显式填写。
    #[serde(default, rename = "priority")]
    pub priority: Option<u32>,
    /// 项目主页 URL（可选）
    #[serde(default, rename = "homepage")]
    pub homepage: Option<String>,
    /// 开源许可证标识（可选），如 `MIT`、`GPL-3.0`
    #[serde(default, rename = "license")]
    pub license: Option<String>,
    /// 声明式第一候选项触发规则列表（可选），用于宿主预编译零热路径 IPC 粗筛
    #[serde(default, rename = "matchRules")]
    pub match_rules: Vec<MatchRule>,
}

impl PluginSection {
    /// 返回生效的插件形态（清单省略时默认 `PluginMode::Inline`）。
    pub fn effective_mode(&self) -> PluginMode {
        self.mode.unwrap_or(PluginMode::Inline)
    }

    /// 返回生效的触发关键词切片（清单省略时为空切片）。
    pub fn effective_trigger_keywords(&self) -> &[String] {
        self.trigger_keywords.as_deref().unwrap_or(&[])
    }

    /// 返回生效的默认优先级（清单省略时默认 `100`）。
    pub fn effective_priority(&self) -> u32 {
        self.priority.unwrap_or(100)
    }
}

/// 运行时配置段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeSection {
    /// 可执行文件路径（相对于插件目录），如 `./bin/my-plugin`
    #[serde(rename = "command")]
    pub command: String,
    /// 启动参数列表
    #[serde(default, rename = "args")]
    pub args: Vec<String>,
    /// 启动超时秒数，默认 10 秒
    #[serde(default = "default_startup_timeout", rename = "startupTimeout")]
    pub startup_timeout: u64,
    /// 崩溃后是否自动重启，默认 true
    #[serde(default = "default_true", rename = "autoRestart")]
    pub auto_restart: bool,
    /// 最大重启次数，超过后不再自动拉起，默认 3
    #[serde(default = "default_max_restart", rename = "maxRestart")]
    pub max_restart: u32,
}

/// 组件声明段。
/// 插件在此声明对外提供哪些能力。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ComponentsSection {
    /// 能力列表，可选值见 `REQUIRED_PROVIDES_VALUES`。
    /// 插件可以声明多个能力（如同时提供 `data_source` 和 `action_executor`），
    /// 每个能力在构建期对应一个 `RemoteConfigurableAdapter`。
    #[serde(default = "default_provides", rename = "provides")]
    pub provides: Vec<String>,
}

/// 插件 UI 入口段（可选）。
/// 第三方插件用 gpui-shell 脚本提供面板/设置页；路径相对插件目录。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UiSection {
    /// 插件面板脚本入口（`None` 表示未提供自定义面板脚本）
    #[serde(default, rename = "panelEntry")]
    pub panel_entry: Option<String>,
    /// 插件设置页脚本入口（`None` 表示使用自动生成的设置表单）
    #[serde(default, rename = "settingsEntry")]
    pub settings_entry: Option<String>,
}

/// 图标配置段（可选）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IconSection {
    /// 图标文件路径（相对于插件目录），建议使用 PNG 或 SVG
    #[serde(rename = "path")]
    pub path: String,
}

fn default_startup_timeout() -> u64 {
    10
}
fn default_true() -> bool {
    true
}
fn default_max_restart() -> u32 {
    3
}
fn default_provides() -> Vec<String> {
    vec![]
}

/// 必须存在的 manifest 字段。
pub const REQUIRED_PROVIDES_VALUES: &[&str] = &[
    "plugin",
    "data_source",
    "action_executor",
    "search_engine",
    "score_booster",
    "keyword_optimizer",
    "keyword_injector",
];

/// 反向域名格式插件 ID 的正则表达式。
pub const PLUGIN_ID_RE: &str = r"\A[a-z][a-z0-9]*(\.[a-z][a-z0-9_-]*)+\z";

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::{MatchRule, RefineMode};

    /// 验证可选 `[[plugin.matchRules]]` 的解析以及对不含该字段旧清单的兼容性。
    #[test]
    fn manifest_parses_optional_match_rules_and_keeps_legacy_compat() {
        let legacy_toml = r#"
[plugin]
id = "com.example.legacy"
name = "Legacy"
version = "0.1.0"
description = "legacy"
author = "test"
mode = "inline"
triggerKeywords = ["lg"]
supportedOs = ["windows"]
priority = 100
"#;
        let legacy: Manifest = toml::from_str(legacy_toml).expect("旧版 manifest 应可正常解析");
        assert!(legacy.plugin.match_rules.is_empty());

        let rules_toml = r#"
[plugin]
id = "com.example.matcher"
name = "Matcher"
version = "0.2.0"
description = "with rules"
author = "test"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows"]
priority = 50

[[plugin.matchRules]]
kind = "regex"
id = "calc"
label = "计算 {input}"
description = "数学表达式"
pattern = "^[0-9+*/() .-]+$"
ambiguous = false
minLength = 2
maxLength = 128
refine = "preview"

[[plugin.matchRules]]
kind = "keyword"
id = "dict"
label = "查词 {input}"
keywords = ["dict", "word"]
refine = "required"

[[plugin.matchRules]]
kind = "over"
id = "translate"
label = "翻译 {input}"
minLength = 3
maxLength = 512
exclude = "^[0-9]+$"
refine = "none"
"#;
        let parsed: Manifest =
            toml::from_str(rules_toml).expect("含 matchRules 的 manifest 应可解析");
        assert_eq!(
            parsed.plugin.match_rules,
            vec![
                MatchRule::Regex {
                    id: "calc".into(),
                    label: "计算 {input}".into(),
                    description: Some("数学表达式".into()),
                    pattern: "^[0-9+*/() .-]+$".into(),
                    ambiguous: false,
                    min_length: 2,
                    max_length: 128,
                    refine: RefineMode::Preview,
                },
                MatchRule::Keyword {
                    id: "dict".into(),
                    label: "查词 {input}".into(),
                    description: None,
                    keywords: vec!["dict".into(), "word".into()],
                    refine: RefineMode::Required,
                },
                MatchRule::Over {
                    id: "translate".into(),
                    label: "翻译 {input}".into(),
                    description: None,
                    min_length: 3,
                    max_length: 512,
                    exclude: Some("^[0-9]+$".into()),
                    refine: RefineMode::None,
                },
            ]
        );
    }
}
