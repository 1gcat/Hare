//! agent 可调用的工具：读取设置当前值（敏感字段脱敏）、读取内置使用手册、
//! 主动跳转设置页、提议修改设置或执行受控应用操作（强制弹窗确认）、以及打开预填 issue 草稿。
//!
//! 工具本身不直接写配置、不直接执行破坏性操作：导航指令经 `AgentUiAction` 通知设置窗切换页面；
//! 配置修改与控制操作只经 schema 预检后弹出确认框，由用户批准后再通过宿主公开接口执行；
//! issue 工具的外部副作用一律经 `PluginHandle` 转交宿主能力。

mod get_settings;
mod navigate;
mod open_issue;
mod propose_action;
mod propose_settings;
mod read_wiki;

pub use get_settings::{GetSettingsTool, MASK};
pub use navigate::NavigateSettingsTool;
pub use open_issue::OpenIssueTool;
pub use propose_action::ProposeAppActionTool;
pub use propose_settings::ProposeUpdateSettingsTool;
pub use read_wiki::ReadWikiTool;

use async_trait::async_trait;
use hare_plugin_api::services::model::ModelTool;
use serde_json::Value;

/// 工具契约：名称 / 说明 / 参数 schema / 执行。
#[async_trait]
pub trait AgentTool: Send + Sync {
    /// 工具名（模型按此名调用）。
    fn name(&self) -> &'static str;

    /// 工具用途说明，供模型判断何时调用。
    fn description(&self) -> &'static str;

    /// 参数的 JSON Schema。
    fn parameters(&self) -> Value;

    /// 执行工具；返回给模型的文本结果（失败也以文本返回，由模型自行调整）。
    async fn execute(&self, arguments: &Value) -> String;

    /// 工具的模型侧声明。
    fn spec(&self) -> ModelTool {
        ModelTool {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters(),
        }
    }
}
