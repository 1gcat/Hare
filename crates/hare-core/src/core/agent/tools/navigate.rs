//! 主动跳转设置页工具：让 AI 助手直接把设置窗切换到指定组件、字段或顶层页面。
//!
//! 属于纯界面只读导航，不修改任何配置或磁盘状态；目标组件与字段均经 `SettingsManual` 校验，
//! 防止模型编造不存在的页面或键名。

use super::AgentTool;
use crate::core::agent::AgentStreamEvent;
use crate::core::agent::actions::AgentUiAction;
use crate::core::agent::manual::SettingsManual;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::mpsc;

/// 允许通过 `page` 参数直接跳转的非组件类设置顶层页面白名单。
const ALLOWED_TOP_PAGES: [&str; 4] = ["models", "plugins", "about", "debug"];

/// 设置页主动导航工具：按校验后的目标向设置窗发送 `AgentUiAction::NavigateComponent` 或 `NavigatePage`。
///
/// 仅在 `core::agent` 工具循环内构造与调用。
pub struct NavigateSettingsTool {
    /// 本轮会话的设置说明书（唯一权威校验来源）。
    manual: Arc<SettingsManual>,
    /// 流式事件通道发送端，用于实时通知设置窗切换页面。
    ui_tx: mpsc::Sender<AgentStreamEvent>,
}

impl NavigateSettingsTool {
    /// 创建主动导航工具。
    ///
    /// 参数：`manual` - 本轮设置说明书；`ui_tx` - 流式事件通道发送端。
    /// 返回：初始化完成的 `NavigateSettingsTool`。
    pub fn new(manual: Arc<SettingsManual>, ui_tx: mpsc::Sender<AgentStreamEvent>) -> Self {
        Self { manual, ui_tx }
    }
}

#[async_trait]
impl AgentTool for NavigateSettingsTool {
    fn name(&self) -> &'static str {
        "navigate_settings"
    }

    fn description(&self) -> &'static str {
        "将设置窗口直接跳转到指定的设置组件（可选定位到某个字段）或顶层页面（models/plugins/about/debug）。\
当用户说「带我去…」「打开…设置」「跳到…页」时调用；纯界面跳转，无需确认。"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "page": {
                    "type": "string",
                    "enum": ["models", "plugins", "about", "debug"],
                    "description": "非组件类顶层页面标识：models（模型管理页）、plugins（插件页）、about（关于页）、debug（调试工具页）；与 component_id 二选一"
                },
                "component_id": {
                    "type": "string",
                    "description": "目标组件 id（取说明书组件标题括号中的 id，如 appearance-config、hotkey-config）；与 page 二选一"
                },
                "field_key": {
                    "type": "string",
                    "description": "可选：目标组件内要定位的字段 key（仅与 component_id 搭配使用）"
                }
            }
        })
    }

    async fn execute(&self, arguments: &Value) -> String {
        let page = arguments
            .get("page")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let component_id = arguments
            .get("component_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let field_key = arguments
            .get("field_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(page) = page {
            if !ALLOWED_TOP_PAGES.contains(&page) {
                return format!(
                    "参数错误：不支持的顶层页面 '{page}'；可用值：{}",
                    ALLOWED_TOP_PAGES.join(", ")
                );
            }
            if self
                .ui_tx
                .send(AgentStreamEvent::UiAction(AgentUiAction::NavigatePage {
                    page: page.to_string(),
                }))
                .await
                .is_err()
            {
                return "跳转失败：设置窗口事件通道已关闭".to_string();
            }
            return format!("已将设置窗口跳转到页面 {page}。");
        }

        let Some(component_id) = component_id else {
            return "参数错误：必须提供 component_id 或 page 其中之一".to_string();
        };
        if !self.manual.has_component(component_id) {
            return format!("未找到组件 '{component_id}'；请只使用说明书中存在的组件 id");
        }

        let validated_field = if let Some(key) = field_key {
            if !self.manual.has_field(component_id, key) {
                return format!(
                    "组件 '{component_id}' 中不存在字段 '{key}'；请使用说明书中的真实字段 key 或省略 field_key"
                );
            }
            Some(key.to_string())
        } else {
            None
        };

        if self
            .ui_tx
            .send(AgentStreamEvent::UiAction(
                AgentUiAction::NavigateComponent {
                    component_id: component_id.to_string(),
                    field_key: validated_field.clone(),
                },
            ))
            .await
            .is_err()
        {
            return "跳转失败：设置窗口事件通道已关闭".to_string();
        }

        let comp_name = self
            .manual
            .component_name(component_id)
            .unwrap_or(component_id);
        match validated_field {
            Some(key) => {
                let label = self.manual.field_label(component_id, &key).unwrap_or(&key);
                format!(
                    "已将设置窗口跳转到「{comp_name} ({component_id})」并定位到字段「{label} ({key})」。"
                )
            }
            None => format!("已将设置窗口跳转到「{comp_name} ({component_id})」。"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent::manual::{ManualComponent, ManualField};

    fn sample_manual() -> Arc<SettingsManual> {
        Arc::new(SettingsManual::from_parts(
            vec![ManualComponent {
                id: "appearance-config".to_string(),
                name: "外观".to_string(),
                description: String::new(),
            }],
            vec![ManualField {
                component_id: "appearance-config".to_string(),
                component_name: "外观".to_string(),
                key: "theme".to_string(),
                label: "主题".to_string(),
                description: String::new(),
                note: String::new(),
                group: String::new(),
                read_only: false,
                hidden_in_settings: false,
                condition: String::new(),
                value_hint: String::new(),
                sensitive: false,
            }],
        ))
    }

    #[tokio::test]
    async fn navigate_settings_emits_validated_component_and_page_actions() {
        let (tx, mut rx) = mpsc::channel(8);
        let tool = NavigateSettingsTool::new(sample_manual(), tx);

        let reply = tool
            .execute(&serde_json::json!({
                "component_id": "appearance-config",
                "field_key": "theme"
            }))
            .await;
        assert!(reply.contains("外观"));
        assert!(matches!(
            rx.recv().await,
            Some(AgentStreamEvent::UiAction(AgentUiAction::NavigateComponent {
                component_id,
                field_key: Some(field),
            })) if component_id == "appearance-config" && field == "theme"
        ));

        let page_reply = tool
            .execute(&serde_json::json!({ "page": "plugins" }))
            .await;
        assert!(page_reply.contains("plugins"));
        assert!(matches!(
            rx.recv().await,
            Some(AgentStreamEvent::UiAction(AgentUiAction::NavigatePage { page }))
                if page == "plugins"
        ));

        let bad_reply = tool
            .execute(&serde_json::json!({ "component_id": "non-existent" }))
            .await;
        assert!(bad_reply.contains("未找到组件"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn navigate_settings_accepts_models_top_page() {
        let (tx, mut rx) = mpsc::channel(4);
        let tool = NavigateSettingsTool::new(sample_manual(), tx);

        let reply = tool.execute(&serde_json::json!({ "page": "models" })).await;
        assert!(
            reply.contains("models") && !reply.contains("不支持"),
            "{reply}"
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(AgentStreamEvent::UiAction(AgentUiAction::NavigatePage { page }))
                if page == "models"
        ));
    }
}
