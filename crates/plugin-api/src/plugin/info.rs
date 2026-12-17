//! 插件展示条目与运行态契约 —— 插件管理页、Inspector 与 CLI 共用的插件级视图。
//!
//! 字段权威是 `PluginMetadata`（第三方取自清单，内置由代码声明）；`PluginInfo` 只追加
//! 运行态信息（进程状态、启用态、已注册组件 id、诊断快照）。构造须经 `PluginInfo::from_metadata`，
//! 避免各处自行拼装导致同一行数据出现多份字段来源。

use crate::plugin::{MatchRule, PluginKind, PluginMetadata, PluginMode};
use serde::{Deserialize, Serialize};

/// 插件运行状态（跨 IPC 序列化的运行状态契约）。
///
/// 由宿主从进程生命周期状态映射产出，经 `PluginInfo.state` 下发，
/// 消费方为前端插件管理页、Inspector 与 CLI 的插件列表展示；序列化为 snake_case 小写字符串
/// （`starting` / `running` / `stopped` / `crashed` / `disabled` / `error` / `unknown`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PluginRuntimeState {
    /// 子进程启动中 —— 握手/组件发现阶段产生，前端非运行态展示。
    #[serde(rename = "starting")]
    Starting,
    /// 运行中 —— 握手完成、watchdog 存活期间；内置插件恒为该态。
    #[serde(rename = "running")]
    Running,
    /// 已停止 —— 优雅关闭或 auto_restart 关闭后退出。
    #[serde(rename = "stopped")]
    Stopped,
    /// 已崩溃 —— 进程异常退出且重启失败。
    #[serde(rename = "crashed")]
    Crashed,
    /// 已禁用 —— 用户主动停用，启动跳过拉起或运行中已优雅关停子进程。
    #[serde(rename = "disabled")]
    Disabled,
    /// 启动错误 —— 握手/协议/init 失败（具体错误见日志与 `diagnostics.last_error`）。
    #[serde(rename = "error")]
    Error,
    /// 状态未知 —— 进程条目不存在（如崩溃重启间隙），默认值。
    #[serde(rename = "unknown")]
    #[default]
    Unknown,
}

/// 第三方插件运行诊断信息 —— 由宿主进程管理器单点追踪并投影至 `PluginInfo`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDiagnostics {
    /// 当前子进程 PID（仅进程在管时存在）。
    #[serde(rename = "pid", default)]
    pub pid: Option<u32>,
    /// 累计崩溃自动重启次数。
    #[serde(rename = "restartCount", default)]
    pub restart_count: u32,
    /// 最近一次加载、初始化、崩溃或重启失败的诊断信息。
    #[serde(rename = "lastError", default)]
    pub last_error: Option<String>,
}

/// 插件列表 / 详情共用的插件级条目（跨 IPC 序列化，键名为 camelCase）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginInfo {
    /// 插件 id。序列化键名 `pluginId`。
    #[serde(rename = "pluginId")]
    pub plugin_id: String,
    #[serde(rename = "name")]
    pub name: String,
    #[serde(rename = "version")]
    pub version: String,
    #[serde(rename = "description")]
    pub description: String,
    #[serde(rename = "author")]
    pub author: String,
    /// 运行状态：已加载取进程状态，未加载按持久化启用态映射为 `disabled` 或 `error`。
    #[serde(rename = "state")]
    pub state: PluginRuntimeState,
    /// 是否启用：已加载看组件启用态，未加载恒为 false。
    #[serde(rename = "enabled")]
    pub enabled: bool,
    /// 插件种类：内置或第三方。
    #[serde(rename = "kind", default)]
    pub kind: PluginKind,
    #[serde(rename = "priority")]
    pub priority: u32,
    /// 已注册组件 id（前端据此关联 ConfigManager 中的组件配置；未加载为空）。
    #[serde(rename = "componentIds", default)]
    pub component_ids: Vec<String>,
    /// 搜索窗内唤醒快捷键（如 "Ctrl+E"），可空；仅在主搜索窗获焦且 `mode = panel` 时生效。
    #[serde(rename = "hotkey", default)]
    pub hotkey: Option<String>,
    /// 插件显示图标（data URL），可空表示无图标。
    #[serde(rename = "icon", default)]
    pub icon: Option<String>,
    /// 插件形态：inline = 行内插件；panel = 独立插件（唯一权威依据）。
    #[serde(rename = "mode", default)]
    pub mode: PluginMode,
    /// 声明式第一候选项触发规则列表（由宿主预编译用于零热路径 IPC 粗筛）；缺省为空。
    #[serde(rename = "matchRules", default)]
    pub match_rules: Vec<MatchRule>,
    /// 插件进程运行诊断信息（PID、累计重启次数、最近错误；内置组件通常为 `None`）。
    #[serde(rename = "diagnostics", default)]
    pub diagnostics: Option<PluginDiagnostics>,
}

impl PluginInfo {
    /// 由插件元数据投影为展示条目（默认不附带进程诊断信息，调用方可通过 `with_diagnostics` 追加）。
    ///
    /// 参数：`meta` - 插件级元数据（字段唯一来源）；`state` - 运行状态；
    ///       `component_ids` - 已注册组件 id；`enabled` - 启用态。
    /// 返回：IPC 展示条目。
    pub fn from_metadata(
        meta: &PluginMetadata,
        state: PluginRuntimeState,
        component_ids: Vec<String>,
        enabled: bool,
    ) -> Self {
        Self {
            plugin_id: meta.id.clone(),
            name: meta.name.clone(),
            version: meta.version.clone(),
            description: meta.description.clone(),
            author: meta.author.clone(),
            state,
            enabled,
            kind: meta.kind,
            priority: meta.priority,
            component_ids,
            hotkey: meta.hotkey.clone(),
            icon: meta.icon.clone(),
            mode: meta.mode,
            match_rules: meta.match_rules.clone(),
            diagnostics: None,
        }
    }

    /// 附加进程运行诊断信息。
    ///
    /// 参数：`diagnostics` - 宿主聚合出的进程诊断快照。
    /// 返回：附加诊断字段后的 `PluginInfo`。
    pub fn with_diagnostics(mut self, diagnostics: Option<PluginDiagnostics>) -> Self {
        self.diagnostics = diagnostics;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{PluginDiagnostics, PluginInfo, PluginRuntimeState};
    use crate::plugin::{MatchRule, PluginKind, PluginMetadata, PluginMode, RefineMode};
    use serde_json::json;

    /// 验证 `PluginRuntimeState` 全部 7 个变体的 snake_case 序列化/反序列化契约及默认值。
    #[test]
    fn runtime_state_serializes_with_stable_snake_case_variants() {
        assert_eq!(PluginRuntimeState::default(), PluginRuntimeState::Unknown);

        let cases = [
            (PluginRuntimeState::Starting, "starting"),
            (PluginRuntimeState::Running, "running"),
            (PluginRuntimeState::Stopped, "stopped"),
            (PluginRuntimeState::Crashed, "crashed"),
            (PluginRuntimeState::Disabled, "disabled"),
            (PluginRuntimeState::Error, "error"),
            (PluginRuntimeState::Unknown, "unknown"),
        ];

        for (state, expected) in cases {
            let val = serde_json::to_value(state).expect("序列化 PluginRuntimeState 失败");
            assert_eq!(val, json!(expected), "变体 {state:?} 序列化键名漂移");
            let back: PluginRuntimeState =
                serde_json::from_value(val).expect("反序列化 PluginRuntimeState 失败");
            assert_eq!(back, state);
        }
    }

    /// 验证 `PluginDiagnostics` 的 camelCase 键名与空对象默认反序列化行为。
    #[test]
    fn diagnostics_serializes_with_camel_case_keys_and_defaults() {
        let diag = PluginDiagnostics {
            pid: Some(4321),
            restart_count: 2,
            last_error: Some("init timeout".to_string()),
        };
        let val = serde_json::to_value(&diag).expect("序列化 PluginDiagnostics 失败");
        assert_eq!(
            val,
            json!({
                "pid": 4321,
                "restartCount": 2,
                "lastError": "init timeout"
            })
        );

        let empty: PluginDiagnostics =
            serde_json::from_value(json!({})).expect("空对象应按默认值反序列化");
        assert_eq!(empty, PluginDiagnostics::default());
    }

    /// 验证 `PluginInfo::from_metadata` 与 `with_diagnostics` 保留全部 camelCase 序列化键名及字段透传。
    #[test]
    fn plugin_info_preserves_camel_case_keys_and_metadata_projection() {
        let meta = PluginMetadata {
            id: "com.example.demo".to_string(),
            name: "Demo".to_string(),
            version: "1.2.3".to_string(),
            description: "demo plugin".to_string(),
            author: "hare".to_string(),
            trigger_keywords: vec!["dm".to_string()],
            trigger_description: Some("type dm".to_string()),
            supported_os: vec!["windows".to_string()],
            priority: 42,
            kind: PluginKind::ThirdParty,
            hotkey: Some("Ctrl+Shift+D".to_string()),
            icon: Some("data:image/png;base64,AAAA".to_string()),
            mode: PluginMode::Panel,
            match_rules: vec![MatchRule::Regex {
                id: "url".to_string(),
                label: "Open {input}".to_string(),
                description: None,
                pattern: "^https?://.+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::Preview,
            }],
        };

        let info = PluginInfo::from_metadata(
            &meta,
            PluginRuntimeState::Running,
            vec!["comp.main".to_string()],
            true,
        )
        .with_diagnostics(Some(PluginDiagnostics {
            pid: Some(9001),
            restart_count: 1,
            last_error: None,
        }));

        let val = serde_json::to_value(&info).expect("序列化 PluginInfo 失败");
        let obj = val.as_object().expect("PluginInfo 应序列化为 JSON 对象");
        for expected_key in [
            "pluginId",
            "name",
            "version",
            "description",
            "author",
            "state",
            "enabled",
            "kind",
            "priority",
            "componentIds",
            "hotkey",
            "icon",
            "mode",
            "matchRules",
            "diagnostics",
        ] {
            assert!(
                obj.contains_key(expected_key),
                "PluginInfo 缺少 camelCase 键 '{expected_key}': {val}"
            );
        }
        assert_eq!(obj["pluginId"], json!("com.example.demo"));
        assert_eq!(obj["state"], json!("running"));
        assert_eq!(obj["enabled"], json!(true));
        assert_eq!(obj["kind"], json!("third-party"));
        assert_eq!(obj["priority"], json!(42));
        assert_eq!(obj["componentIds"], json!(["comp.main"]));
        assert_eq!(obj["hotkey"], json!("Ctrl+Shift+D"));
        assert_eq!(obj["icon"], json!("data:image/png;base64,AAAA"));
        assert_eq!(obj["mode"], json!("panel"));
        assert_eq!(obj["matchRules"].as_array().unwrap().len(), 1);
        assert_eq!(
            obj["diagnostics"],
            json!({
                "pid": 9001,
                "restartCount": 1,
                "lastError": null
            })
        );

        let roundtrip: PluginInfo =
            serde_json::from_value(val).expect("PluginInfo 应支持 serde 反序列化");
        assert_eq!(roundtrip.plugin_id, "com.example.demo");
        assert_eq!(roundtrip.state, PluginRuntimeState::Running);
        assert_eq!(roundtrip.match_rules, meta.match_rules);
    }
}
