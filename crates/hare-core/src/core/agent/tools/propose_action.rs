//! 受控应用操作提案工具：提议启停插件/组件、重置组件默认、刷新索引或唤起搜索窗，须经用户确认。
//!
//! 所有动作严格限定在 `AgentAppAction` 白名单内，本工具只负责校验参数并向设置窗发送确认弹窗请求，
//! 不直接执行任何状态变更。

use super::AgentTool;
use crate::core::agent::actions::{
    AgentActionProposal, AgentAppAction, AgentPluginSummary, AgentUiAction,
};
use crate::core::agent::manual::SettingsManual;
use crate::core::agent::AgentStreamEvent;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::mpsc;

/// 提议执行受控应用级操作的工具（始终先弹确认框，经用户批准后才执行）。
///
/// 仅在 `core::agent` 工具循环内构造与调用。
pub struct ProposeAppActionTool {
    /// 本轮会话的设置说明书（校验组件 ID 与显示名）。
    manual: Arc<SettingsManual>,
    /// 本轮提问前采集的插件只读快照（校验插件 ID 与类型）。
    plugins: Vec<AgentPluginSummary>,
    /// 流式事件通道发送端，用于向设置窗请求确认弹窗。
    ui_tx: mpsc::Sender<AgentStreamEvent>,
}

impl ProposeAppActionTool {
    /// 创建受控应用操作提案工具。
    ///
    /// 参数：`manual` - 设置说明书；`plugins` - 当前已安装插件快照；`ui_tx` - 流式事件发送端。
    /// 返回：初始化完成的 `ProposeAppActionTool`。
    pub fn new(
        manual: Arc<SettingsManual>,
        plugins: Vec<AgentPluginSummary>,
        ui_tx: mpsc::Sender<AgentStreamEvent>,
    ) -> Self {
        Self {
            manual,
            plugins,
            ui_tx,
        }
    }
}

#[async_trait]
impl AgentTool for ProposeAppActionTool {
    fn name(&self) -> &'static str {
        "propose_app_action"
    }

    fn description(&self) -> &'static str {
        "提议执行一项受控的 Hare 应用操作并弹出确认框供用户审批：\
toggle_plugin（启停内置或第三方插件）、set_component_enabled（启停搜索管道/可配置组件）、\
reset_component_settings（重置某组件配置为默认）、refresh_candidates（刷新搜索候选索引）、\
show_search_window（唤起主搜索框）。本工具绝不静默执行，仅在用户明确要求执行时调用。"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "toggle_plugin",
                        "set_component_enabled",
                        "reset_component_settings",
                        "refresh_candidates",
                        "show_search_window"
                    ],
                    "description": "待执行的受控操作类型"
                },
                "target_id": {
                    "type": "string",
                    "description": "目标 ID：toggle_plugin 时填插件 id；set_component_enabled / reset_component_settings 时填组件 id"
                },
                "enabled": {
                    "type": "boolean",
                    "description": "目标启用状态（仅 toggle_plugin 与 set_component_enabled 必填）"
                },
                "reason": {
                    "type": "string",
                    "description": "向用户展示的一句话操作说明"
                }
            },
            "required": ["action", "reason"]
        })
    }

    async fn execute(&self, arguments: &Value) -> String {
        let Some(action_kind) = arguments
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return "参数错误：缺少 action".to_string();
        };
        let target_id = arguments
            .get("target_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let enabled = arguments.get("enabled").and_then(Value::as_bool);
        let reason = arguments
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("按你的要求执行操作")
            .to_string();

        let action = match action_kind {
            "toggle_plugin" => {
                let Some(id) = target_id else {
                    return "参数错误：toggle_plugin 必须提供 target_id（插件 id）".to_string();
                };
                let Some(enabled) = enabled else {
                    return "参数错误：toggle_plugin 必须提供布尔值 enabled".to_string();
                };
                let Some(plugin) = self.plugins.iter().find(|p| p.plugin_id == id) else {
                    let available: Vec<&str> =
                        self.plugins.iter().map(|p| p.plugin_id.as_str()).collect();
                    return format!(
                        "未找到插件 '{id}'；当前已安装插件：{}",
                        if available.is_empty() {
                            "无".to_string()
                        } else {
                            available.join(", ")
                        }
                    );
                };
                if plugin.enabled == enabled {
                    return format!(
                        "插件「{} ({id})」当前已经是{}状态，无需操作。",
                        plugin.name,
                        if enabled { "启用" } else { "停用" }
                    );
                }
                AgentAppAction::TogglePlugin {
                    plugin_id: plugin.plugin_id.clone(),
                    plugin_name: plugin.name.clone(),
                    is_third_party: plugin.is_third_party,
                    enabled,
                }
            }
            "set_component_enabled" => {
                let Some(id) = target_id else {
                    return "参数错误：set_component_enabled 必须提供 target_id（组件 id）"
                        .to_string();
                };
                let Some(enabled) = enabled else {
                    return "参数错误：set_component_enabled 必须提供布尔值 enabled".to_string();
                };
                if !self.manual.has_component(id) {
                    return format!("未找到组件 '{id}'；请使用说明书中存在的组件 id");
                }
                let component_name = self.manual.component_name(id).unwrap_or(id).to_string();
                AgentAppAction::SetComponentEnabled {
                    component_id: id.to_string(),
                    component_name,
                    enabled,
                }
            }
            "reset_component_settings" => {
                let Some(id) = target_id else {
                    return "参数错误：reset_component_settings 必须提供 target_id（组件 id）"
                        .to_string();
                };
                if !self.manual.has_component(id) {
                    return format!("未找到组件 '{id}'；请使用说明书中存在的组件 id");
                }
                let component_name = self.manual.component_name(id).unwrap_or(id).to_string();
                AgentAppAction::ResetComponentSettings {
                    component_id: id.to_string(),
                    component_name,
                }
            }
            "refresh_candidates" => AgentAppAction::RefreshCandidates,
            "show_search_window" => AgentAppAction::ShowSearchWindow,
            other => {
                return format!(
                    "参数错误：不支持的操作 '{other}'；可用值：toggle_plugin, set_component_enabled, reset_component_settings, refresh_candidates, show_search_window"
                );
            }
        };

        let proposal = AgentActionProposal::AppAction { action, reason };
        if self
            .ui_tx
            .send(AgentStreamEvent::UiAction(
                AgentUiAction::RequestActionConfirm { proposal },
            ))
            .await
            .is_err()
        {
            return "弹窗失败：设置窗口事件通道已关闭".to_string();
        }

        "已向用户弹出操作确认框，等待用户点击确认后才会执行；请简短告知用户可在弹窗中确认。"
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent::manual::ManualComponent;
    use serde_json::json;

    #[tokio::test]
    async fn propose_app_action_validates_targets_and_emits_confirm_dialog() {
        let manual = Arc::new(SettingsManual::from_parts(
            vec![ManualComponent {
                id: "general-config".to_string(),
                name: "通用".to_string(),
                description: String::new(),
            }],
            Vec::new(),
        ));
        let plugins = vec![AgentPluginSummary {
            plugin_id: "com.example.demo".to_string(),
            name: "演示插件".to_string(),
            is_third_party: true,
            enabled: true,
        }];
        let (tx, mut rx) = mpsc::channel(8);
        let tool = ProposeAppActionTool::new(manual, plugins, tx);

        // 未知插件被拦截
        let missing = tool
            .execute(&json!({
                "action": "toggle_plugin",
                "target_id": "unknown.plugin",
                "enabled": false,
                "reason": "停用"
            }))
            .await;
        assert!(missing.contains("未找到插件"), "{missing}");
        assert!(rx.try_recv().is_err());

        // 停用已启用插件 -> 发出 TogglePlugin 提案
        let ok = tool
            .execute(&json!({
                "action": "toggle_plugin",
                "target_id": "com.example.demo",
                "enabled": false,
                "reason": "按要求停用演示插件"
            }))
            .await;
        assert!(ok.contains("确认框"), "{ok}");
        assert!(matches!(
            rx.recv().await,
            Some(AgentStreamEvent::UiAction(AgentUiAction::RequestActionConfirm {
                proposal: AgentActionProposal::AppAction {
                    action: AgentAppAction::TogglePlugin {
                        plugin_id,
                        is_third_party: true,
                        enabled: false,
                        ..
                    },
                    ..
                }
            })) if plugin_id == "com.example.demo"
        ));

        // 刷新候选项索引 -> 发出 RefreshCandidates 提案
        let refresh = tool
            .execute(&json!({
                "action": "refresh_candidates",
                "reason": "刷新搜索索引"
            }))
            .await;
        assert!(refresh.contains("确认框"), "{refresh}");
        assert!(matches!(
            rx.recv().await,
            Some(AgentStreamEvent::UiAction(
                AgentUiAction::RequestActionConfirm {
                    proposal: AgentActionProposal::AppAction {
                        action: AgentAppAction::RefreshCandidates,
                        ..
                    }
                }
            ))
        ));
    }
}
