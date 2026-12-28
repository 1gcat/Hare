//! 设置助手 agent：最小「模型 ↔ 工具」循环。
//!
//! 循环形状（对齐 CoreCoder 的教学型骨架）：
//! 用户问题 → 模型（带工具清单）→ 有 tool_calls 就执行并回填成 tool 消息 → 再问，
//! 直到模型给出纯文本答复；轮数上限兜底，超限后再补一次无工具请求强制收尾。
//!
//! 工具面：读设置（`get_settings`）、读内置手册（`read_wiki`）、设置页主动跳转（`navigate_settings`）、
//! 配置修改提案（`propose_update_settings`，须经弹窗确认）、受控应用操作提案（`propose_app_action`，须经弹窗确认）
//! 与预填 issue 草稿（`open_issue_draft`）。
//! 说明书由 schema + 译文现场生成，无文件系统访问。
//! 契约：本模块工具绝不静默写配置或执行状态变更；所有写入与控制操作必须先弹出确认框，
//! 由用户显式批准后再经 `AppState` / `ConfigManager` 公开写接口执行。
//! issue 工具的外部副作用（开浏览器、写剪贴板）一律经 `PluginHandle` 转交宿主。

mod actions;
mod history;
mod manual;
mod prompt;
mod service;
mod settings;
mod tools;
mod wiki;

pub use actions::{
    AgentActionProposal, AgentAppAction, AgentPluginSummary, AgentSettingChange, AgentUiAction,
    apply_settings_patch, read_setting_path,
};
pub use history::{
    AgentHistoryStore, AssistantConversation, AssistantConversationSummary, AssistantHistoryFile,
    AssistantHistoryMessage, AssistantMessageRole,
};
pub use manual::{ComponentNavigation, ManualHit, SettingsManual};
pub(crate) use service::AgentManualCache;
pub use service::{
    AgentService, AgentTurnEvent, AgentTurnHandle, AgentTurnRequest, AssistantHistorySnapshot,
    TerminalPersistOutcome, should_persist_cancelled_answer, unsaved_message_from_terminal_event,
};
pub use settings::{HELP_AGENT_CONFIG_ID, HelpAgentSettings};
pub use tools::AgentTool;
pub use tools::MASK;

use crate::core::config::ConfigManager;
use crate::core::i18n::I18nManager;
use hare_plugin_api::host::PluginHandle;
use hare_plugin_api::services::model::{
    ChatCapability, ModelChatMessage, ModelChatRequest, ModelChatResponse, ModelChatRole,
    ModelError, ModelKind, ModelService, ModelStreamChunk, ModelThinkingBlock, ModelTool,
    ModelToolCall,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use tools::{
    GetSettingsTool, NavigateSettingsTool, OpenIssueTool, ProposeAppActionTool,
    ProposeUpdateSettingsTool, ReadWikiTool,
};

/// 单次提问允许的最大工具轮数。
const MAX_ROUNDS: usize = 12;

/// 答复中「相关设置」引用条目的数量上限。
const MAX_REFERENCES: usize = 12;

/// 一次提问的答复与可跳转引用（`help_ask` 直接下发，跨 IPC 序列化）。
#[derive(Debug, Clone, Serialize)]
pub struct AgentAnswer {
    /// 面向用户的最终答复文本（已剔除引用行）。序列化键名 `answer`。
    #[serde(rename = "answer")]
    pub answer: String,
    /// 工具调用轮里模型写下的过渡正文（按发生顺序，每条单独成一条对话消息）。
    /// 序列化键名 `intermediates`。
    #[serde(rename = "intermediates")]
    pub intermediates: Vec<String>,
    /// 有效引用（已按说明书校验，臆造项被丢弃）。序列化键名 `references`。
    #[serde(rename = "references")]
    pub references: Vec<AgentReference>,
}

/// 答复中引用到的设置位置（前端渲染为可跳转链接，跨 IPC 序列化及会话历史落盘）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentReference {
    /// 组件 id。序列化键名 `componentId`。
    #[serde(rename = "componentId", default)]
    pub component_id: String,
    /// 组件显示名（已翻译）。序列化键名 `componentName`。
    #[serde(rename = "componentName", default)]
    pub component_name: String,
    /// 字段 key；空串表示只引用到组件。序列化键名 `fieldKey`。
    #[serde(rename = "fieldKey", default)]
    pub field_key: String,
    /// 字段标签（已翻译）；组件级引用时为空串。序列化键名 `fieldLabel`。
    #[serde(rename = "fieldLabel", default)]
    pub field_label: String,
}

/// 设置助手流式响应事件 —— `SettingsAgent::ask_stream` 与 `ask_from_config_stream`
/// 向调用方推送的实时状态与内容增量。
///
/// 仅在宿主进程内通过 `mpsc::Sender<AgentStreamEvent>` 传递给 GPUI 设置页或测试消费方，
/// 不跨插件 JSON-RPC 序列化。
#[derive(Debug, Clone)]
pub enum AgentStreamEvent {
    /// 当前轮次新增的可见正文增量（已经过引用行防闪烁过滤）。
    TextDelta(String),
    /// 模型在本轮发起工具调用，当前轮已输出的过渡正文定格为一条 intermediate。
    IntermediateCommitted(String),
    /// 正在执行工具（用于展示轻量状态提示，如 `get_settings` / `read_wiki` / `navigate_settings`）。
    ToolRunning {
        /// 当前执行的工具名称（与 `AgentTool::name` 一致）。
        name: String,
    },
    /// 工具请求设置窗立即执行界面导航或弹出敏感操作确认对话框（不落盘历史）。
    UiAction(AgentUiAction),
    /// 全部轮次正常完成（携带经 `split_references` 权威清洗后的最终 `AgentAnswer`）。
    Completed(AgentAnswer),
    /// 用户主动取消中止（携带已输出并清洗的部分正文、已定格的 `intermediates` 与 `references`；
    /// 若皆为空则视图不落空气泡）。
    Cancelled(AgentAnswer),
    /// 模型配置缺失、未知模型或调用错误。
    Error(String),
}

/// 引用行流式过滤器的行内状态机。
///
/// 仅限本文件内 `StreamReferenceFilter` 按行判定是否为 `相关设置:` 引用行。
enum LineState {
    /// 行首缓冲状态：已缓冲字符串仍可能是 `[空白*]相关设置[空白*]:` 的前缀。
    PendingPrefix {
        /// 当前行首尚未确定类型的缓冲内容。
        buf: String,
    },
    /// 普通正文直通状态：当前行已确定不是引用行，后续字符零延迟输出直至 `\n`。
    PassThrough,
    /// 引用行吞噬状态：已匹配 `相关设置:` / `相关设置：`，丢弃直至 `\n`。
    SuppressedRefLine,
}

/// 行首缓冲前缀判定结果。
///
/// 仅限本文件内 `StreamReferenceFilter` 状态转换使用。
enum PrefixDecision {
    /// 仍可能是引用行前缀，继续缓冲。
    StillPending,
    /// 已匹配 `相关设置:` 或 `相关设置：`，切入引用行吞噬态。
    MatchedRefColon,
    /// 已偏离引用行前缀，应立即吐出缓冲并切入直通态。
    Deviated,
}

/// 判定当前行首缓冲是否匹配 `[空白*]相关设置[空白*]:` 前缀。
fn classify_prefix(buf: &str) -> PrefixDecision {
    let trimmed = buf.trim_start();
    if trimmed.is_empty() || prompt::REFERENCES_MARKER.starts_with(trimmed) {
        return PrefixDecision::StillPending;
    }
    let Some(after_marker) = trimmed.strip_prefix(prompt::REFERENCES_MARKER) else {
        return PrefixDecision::Deviated;
    };
    let Some(first_non_ws) = after_marker.chars().find(|c| !c.is_whitespace()) else {
        return PrefixDecision::StillPending;
    };
    if matches!(first_non_ws, ':' | '：') {
        PrefixDecision::MatchedRefColon
    } else {
        PrefixDecision::Deviated
    }
}

/// 判断行缓冲在取消中止时是否属于未闭合疑似引用残行。
fn is_suspected_ref_prefix(buf: &str) -> bool {
    matches!(
        classify_prefix(buf),
        PrefixDecision::StillPending | PrefixDecision::MatchedRefColon
    )
}

/// 流式引用行防闪烁缓冲器：在模型逐字流式输出时按行识别并拦截 `相关设置:` / `相关设置：` 行。
///
/// 在 `core::agent` 流式驱动与单元测试中使用；终局引用列表仍由权威 `split_references` 解析校验。
pub struct StreamReferenceFilter {
    /// 当前行的过滤状态机。
    state: LineState,
}

impl Default for StreamReferenceFilter {
    /// 创建初始处于行首缓冲态的流式引用过滤器。
    fn default() -> Self {
        Self::new()
    }
}

impl StreamReferenceFilter {
    /// 创建新的流式引用行过滤器。
    pub fn new() -> Self {
        Self {
            state: LineState::PendingPrefix { buf: String::new() },
        }
    }

    /// 推入一段流式文本分片（支持单字符或任意合法 UTF-8 切片），返回可立即透出的正文文本。
    ///
    /// 参数：`chunk` - 模型输出增量分片。
    /// 返回：过滤后的可见文本（行首疑似或已匹配 `相关设置:` 的行不会提前泄漏）。
    pub fn push(&mut self, chunk: &str) -> String {
        let mut out = String::new();
        for ch in chunk.chars() {
            if ch == '\n' {
                let prev = std::mem::replace(
                    &mut self.state,
                    LineState::PendingPrefix { buf: String::new() },
                );
                match prev {
                    LineState::PendingPrefix { buf } => {
                        out.push_str(&buf);
                        out.push('\n');
                    }
                    LineState::PassThrough => out.push('\n'),
                    LineState::SuppressedRefLine => {}
                }
                continue;
            }
            match &mut self.state {
                LineState::PassThrough => out.push(ch),
                LineState::SuppressedRefLine => {}
                LineState::PendingPrefix { buf } => {
                    buf.push(ch);
                    match classify_prefix(buf) {
                        PrefixDecision::StillPending => {}
                        PrefixDecision::MatchedRefColon => {
                            self.state = LineState::SuppressedRefLine;
                        }
                        PrefixDecision::Deviated => {
                            let flushed =
                                match std::mem::replace(&mut self.state, LineState::PassThrough) {
                                    LineState::PendingPrefix { buf } => buf,
                                    _ => unreachable!("当前状态必为 PendingPrefix"),
                                };
                            out.push_str(&flushed);
                        }
                    }
                }
            }
        }
        out
    }

    /// 流结束或取消中止时收尾，处理当前行剩余缓冲并复位状态机。
    ///
    /// 参数：`for_cancel` - `true` 时丢弃未闭合疑似引用残行；`false` 时原样吐出正常未换行余文。
    /// 返回：收尾阶段应追加输出的文本。
    pub fn finish(&mut self, for_cancel: bool) -> String {
        let prev = std::mem::replace(
            &mut self.state,
            LineState::PendingPrefix { buf: String::new() },
        );
        match prev {
            LineState::PendingPrefix { buf } => {
                if for_cancel && is_suspected_ref_prefix(&buf) {
                    String::new()
                } else {
                    buf
                }
            }
            LineState::PassThrough | LineState::SuppressedRefLine => String::new(),
        }
    }

    /// 判断当前未闭合尾部行在取消时是否应从原始累积文本中裁去。
    fn should_strip_unclosed_tail_on_cancel(&self) -> bool {
        match &self.state {
            LineState::PassThrough => false,
            LineState::SuppressedRefLine => true,
            LineState::PendingPrefix { buf } => is_suspected_ref_prefix(buf),
        }
    }
}

/// 助手调用错误。
#[derive(Debug)]
pub enum AgentError {
    /// 问题为空。
    QuestionEmpty,
    /// 未配置助手模型（`help-agent-config` 的 model_id 为空）。
    ModelNotConfigured,
    /// 配置的模型不在当前模型清单中。
    ModelUnknown(String),
    /// 模型调用失败。
    Model(ModelError),
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::QuestionEmpty => write!(f, "问题不能为空"),
            Self::ModelNotConfigured => write!(f, "AI 助手未配置模型"),
            Self::ModelUnknown(model_id) => write!(
                f,
                "模型 {model_id} 不在当前模型清单中，请在模型管理里检查并刷新模型后重试"
            ),
            Self::Model(error) => write!(f, "AI 助手调用失败: {error}"),
        }
    }
}

/// 一次提问的全部输入：服务、配置来源与本次会话上下文。
///
/// 由 GPUI 设置页或 CLI 装配后交给 `ask_from_config_stream`；
/// `history` 已按角色白名单与长度裁剪，这里不再校验。
pub struct AskRequest<'a> {
    /// 模型服务（按 model_id 路由到提供方）。
    pub service: Arc<dyn ModelService>,
    /// 配置管理器：助手配置与说明书 schema 的来源。
    pub config: Arc<ConfigManager>,
    /// 后端翻译服务：说明书文案的来源。
    pub i18n: Arc<I18nManager>,
    /// 宿主句柄：issue 工具打开浏览器、写剪贴板。
    pub handle: Arc<PluginHandle>,
    /// 用户本次提问（处理时去除首尾空白）。
    pub question: &'a str,
    /// 各组件的设置页完整点击链与字段分组形态（前端按当前语言拼好，用于给出逐步导航）。
    pub navigation: &'a [ComponentNavigation],
    /// 组件 id → 触发方式文本（触发词与触发说明，来自插件元数据，写入说明书）。
    pub triggers: &'a HashMap<String, String>,
    /// 本轮提问前采集的已安装插件只读摘要（供 `propose_app_action` 校验插件 ID 与状态）。
    pub plugins: &'a [AgentPluginSummary],
    /// 本次提问之前的对话（时间正序，角色仅 user/assistant）。
    pub history: Vec<ModelChatMessage>,
    /// 可选会话标识（如历史会话 UUID）；提供时跨轮次透传给模型服务，缺失时由单次问答生成临时会话标识。
    pub session_id: Option<&'a str>,
}

/// 读取并归一化当前 AI 助手配置（反序列化失败时记录告警并回退默认值）。
///
/// 参数：`config` - 配置管理器。
/// 返回：已剔除首尾空白的 `HelpAgentSettings`（空串 `reasoning_effort` 统一归一化为 `None`）。
pub(super) fn configured_agent_settings(config: &ConfigManager) -> HelpAgentSettings {
    let mut settings = match config.get_settings(HELP_AGENT_CONFIG_ID) {
        Some(value) => match serde_json::from_value::<HelpAgentSettings>(value) {
            Ok(settings) => settings,
            Err(error) => {
                tracing::warn!(
                    component_id = HELP_AGENT_CONFIG_ID,
                    error = %error,
                    "AI 助手配置反序列化失败，回退默认配置"
                );
                HelpAgentSettings::default()
            }
        },
        None => HelpAgentSettings::default(),
    };
    settings.model_id = settings.model_id.trim().to_string();
    settings.reasoning_effort = settings
        .reasoning_effort
        .map(|effort| effort.trim().to_string())
        .filter(|effort| !effort.is_empty());
    settings
}

/// 解析当前助手配置的有效模型 ID：仅检查 `help-agent-config.model_id` 非空，
/// 且在模型池中存在对应已启用 `ModelKind::Chat` 模型（不再回退全局默认）。
///
/// 参数：`config` - 配置管理器；`service` - 模型服务。
/// 返回：模型池中当前可用的对话模型 ID；未选择或模型已停用/删除时返回 `None`。
pub(super) fn configured_agent_model_id(
    config: &ConfigManager,
    service: &dyn ModelService,
) -> Option<String> {
    let settings = configured_agent_settings(config);
    if settings.model_id.is_empty() {
        return None;
    }
    let is_enabled_chat = matches!(
        service.model_info(&settings.model_id).map(|info| info.kind),
        Some(ModelKind::Chat { .. })
    );
    is_enabled_chat.then_some(settings.model_id)
}

/// 校验提问内容与助手模型配置，解析可用于本轮提问的问题文本、`model_id` 与生效思考深度。
///
/// 参数：`question` - 原始提问；`config` - 配置管理器；`service` - 模型服务。
/// 返回：`(去首尾空白问题, 已注册聊天模型 id, 受模型 Reasoning 能力守卫的思考深度覆盖)`；
/// 问题为空返回 `AgentError::QuestionEmpty`，未选择模型或模型已停用/不可用返回 `AgentError::ModelNotConfigured`。
fn resolve_agent_model_id<'a>(
    question: &'a str,
    config: &ConfigManager,
    service: &dyn ModelService,
) -> Result<(&'a str, String, Option<String>), AgentError> {
    let question = question.trim();
    if question.is_empty() {
        return Err(AgentError::QuestionEmpty);
    }
    let settings = configured_agent_settings(config);
    if settings.model_id.is_empty() {
        return Err(AgentError::ModelNotConfigured);
    }
    let Some(info) = service.model_info(&settings.model_id) else {
        return Err(AgentError::ModelNotConfigured);
    };
    let ModelKind::Chat { capabilities, .. } = info.kind else {
        return Err(AgentError::ModelNotConfigured);
    };
    let supports_reasoning = capabilities.contains(&ChatCapability::Reasoning);
    let effective_reasoning_effort = settings
        .reasoning_effort
        .filter(|effort| effort == "none" || supports_reasoning);
    Ok((question, settings.model_id, effective_reasoning_effort))
}

/// 按当前配置以流式事件驱动回答一个问题，支持工具调用过渡语、非流式降级与中途取消。
///
/// 参数：`request` - 一次提问输入；`tx` - 流式事件发送端；`cancel` - 取消信号接收端（置 `true` 时中止）。
/// 返回：无；所有流式增量、工具进度、终局结果及入口错误均通过 `tx` 发出。
pub async fn ask_from_config_stream(
    request: AskRequest<'_>,
    tx: mpsc::Sender<AgentStreamEvent>,
    cancel: watch::Receiver<bool>,
) {
    let (question, model_id, reasoning_effort) =
        match resolve_agent_model_id(request.question, &request.config, request.service.as_ref()) {
            Ok(parsed) => parsed,
            Err(error) => {
                let _ = tx.send(AgentStreamEvent::Error(error.to_string())).await;
                return;
            }
        };
    SettingsAgent::new(
        request.service,
        model_id,
        request.config,
        request.i18n,
        request.handle,
    )
    .with_reasoning_effort(reasoning_effort)
    .with_session_id(request.session_id.map(str::to_string))
    .ask_stream(
        question,
        request.navigation,
        request.triggers,
        request.plugins,
        request.history,
        tx,
        cancel,
    )
    .await;
}

/// 设置助手：绑定模型服务、模型 id、思考深度覆盖、配置/翻译来源与宿主句柄。
pub struct SettingsAgent {
    /// 模型服务（按 model_id 路由到提供方）。
    service: Arc<dyn ModelService>,
    /// 使用的模型 id（全局 id，含 provider 前缀）。
    model_id: String,
    /// 可选思考深度覆盖（`None` 表示跟随模型默认设置）。
    reasoning_effort: Option<String>,
    /// 可选会话标识（`None` 表示在单次 `ask_stream` 内自动生成临时会话 ID 供各工具轮复用）。
    session_id: Option<String>,
    /// 配置管理器：说明书 schema 与设置取值的来源。
    config: Arc<ConfigManager>,
    /// 后端翻译服务：说明书文案的来源。
    i18n: Arc<I18nManager>,
    /// 宿主句柄：issue 工具的外部副作用出口（开浏览器、写剪贴板）。
    handle: Arc<PluginHandle>,
}

impl SettingsAgent {
    /// 创建设置助手。
    /// 参数：service - 模型服务；model_id - 模型全局 id；config - 配置管理器；
    /// i18n - 翻译服务；handle - 宿主句柄（供 issue 工具使用）。
    pub fn new(
        service: Arc<dyn ModelService>,
        model_id: String,
        config: Arc<ConfigManager>,
        i18n: Arc<I18nManager>,
        handle: Arc<PluginHandle>,
    ) -> Self {
        Self {
            service,
            model_id,
            reasoning_effort: None,
            session_id: None,
            config,
            i18n,
            handle,
        }
    }

    /// 设置本轮问答的思考深度覆盖（仅在模型支持 `Reasoning` 或值为 `"none"` 时传入）。
    ///
    /// 参数：`reasoning_effort` - 可选思考深度覆盖（`None` 表示跟随模型默认）。
    /// 返回：带思考深度配置的 `SettingsAgent`。
    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<String>) -> Self {
        self.reasoning_effort = reasoning_effort
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty());
        self
    }

    /// 设置本轮问答绑定的稳定会话标识，供需要会话路由/缓存亲和性的提供方跨轮次复用。
    ///
    /// 参数：`session_id` - 可选会话标识（裁剪首尾空白，空串归一为 `None`）。
    /// 返回：带会话标识配置的 `SettingsAgent`。
    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty());
        self
    }

    /// 以流式事件方式回答一个问题，支持工具调用过渡语、非流式降级与取消中止。
    ///
    /// 参数：`question` - 用户提问文本；`navigation` - 组件导航链；`triggers` - 触发方式映射；
    /// `plugins` - 当前已安装插件只读摘要；`history` - 对话历史；`tx` - 流式事件发送端；`cancel` - 取消信号接收端。
    /// 返回：无；终态事件（`Completed`/`Cancelled`/`Error`）通过 `tx` 发出。
    // 保持平铺借用切片签名，避免在 AskRequest 之外再造一层内部请求结构体
    #[allow(clippy::too_many_arguments)]
    pub async fn ask_stream(
        &self,
        question: &str,
        navigation: &[ComponentNavigation],
        triggers: &HashMap<String, String>,
        plugins: &[AgentPluginSummary],
        history: Vec<ModelChatMessage>,
        tx: mpsc::Sender<AgentStreamEvent>,
        mut cancel: watch::Receiver<bool>,
    ) {
        let (manual, tools, mut messages) =
            self.prepare_session(question, navigation, triggers, plugins, history, tx.clone());
        let specs = tool_specs(&tools);
        let session_id = self
            .session_id
            .clone()
            .unwrap_or_else(|| format!("ses_{}", uuid::Uuid::new_v4().simple()));
        let mut intermediates: Vec<String> = Vec::new();

        for _ in 0..MAX_ROUNDS {
            let (raw_text, tool_calls, thinking_blocks) = match self
                .run_round_stream(&messages, &specs, &session_id, &tx, &mut cancel)
                .await
            {
                Ok(StreamRoundOutcome::Finished {
                    raw_text,
                    tool_calls,
                    thinking_blocks,
                }) => (raw_text, tool_calls, thinking_blocks),
                Ok(StreamRoundOutcome::Cancelled { cancel_raw_text }) => {
                    let answer = Self::finish(&cancel_raw_text, &manual, intermediates);
                    let _ = tx.send(AgentStreamEvent::Cancelled(answer)).await;
                    return;
                }
                Ok(StreamRoundOutcome::ChannelClosed) => return,
                Err(error) => {
                    let _ = tx
                        .send(AgentStreamEvent::Error(
                            AgentError::Model(error).to_string(),
                        ))
                        .await;
                    return;
                }
            };

            if tool_calls.is_empty() {
                let final_text = if raw_text.trim().is_empty() {
                    ""
                } else {
                    raw_text.as_str()
                };
                let answer = Self::finish(final_text, &manual, intermediates);
                let _ = tx.send(AgentStreamEvent::Completed(answer)).await;
                return;
            }

            if !raw_text.trim().is_empty() {
                let trimmed = raw_text.trim().to_string();
                if tx
                    .send(AgentStreamEvent::IntermediateCommitted(trimmed.clone()))
                    .await
                    .is_err()
                {
                    return;
                }
                intermediates.push(trimmed);
            }

            messages.push(ModelChatMessage {
                role: ModelChatRole::Assistant,
                content: raw_text,
                tool_calls: tool_calls.clone(),
                tool_call_id: None,
                thinking_blocks,
            });

            for call in &tool_calls {
                if *cancel.borrow_and_update() {
                    let answer = Self::finish("", &manual, intermediates);
                    let _ = tx.send(AgentStreamEvent::Cancelled(answer)).await;
                    return;
                }
                if tx
                    .send(AgentStreamEvent::ToolRunning {
                        name: call.name.clone(),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                let output = tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel) => {
                        let answer = Self::finish("", &manual, intermediates);
                        let _ = tx.send(AgentStreamEvent::Cancelled(answer)).await;
                        return;
                    }
                    output = run_tool(&tools, call) => output,
                };
                messages.push(ModelChatMessage {
                    role: ModelChatRole::Tool,
                    content: output,
                    tool_calls: Vec::new(),
                    tool_call_id: Some(call.id.clone()),
                    thinking_blocks: Vec::new(),
                });
            }
        }

        // 轮数用尽仍在调工具：去掉工具再问一次，强制收尾为文本答复
        match self
            .run_round_stream(&messages, &[], &session_id, &tx, &mut cancel)
            .await
        {
            Ok(StreamRoundOutcome::Finished { raw_text, .. }) => {
                let final_text = if raw_text.trim().is_empty() {
                    ""
                } else {
                    raw_text.as_str()
                };
                let answer = Self::finish(final_text, &manual, intermediates);
                let _ = tx.send(AgentStreamEvent::Completed(answer)).await;
            }
            Ok(StreamRoundOutcome::Cancelled { cancel_raw_text }) => {
                let answer = Self::finish(&cancel_raw_text, &manual, intermediates);
                let _ = tx.send(AgentStreamEvent::Cancelled(answer)).await;
            }
            Ok(StreamRoundOutcome::ChannelClosed) => {}
            Err(error) => {
                let _ = tx
                    .send(AgentStreamEvent::Error(
                        AgentError::Model(error).to_string(),
                    ))
                    .await;
            }
        }
    }

    /// 构造本轮提问所需的说明书、工具实例集合与初始消息序列（system + history + user）。
    fn prepare_session(
        &self,
        question: &str,
        navigation: &[ComponentNavigation],
        triggers: &HashMap<String, String>,
        plugins: &[AgentPluginSummary],
        history: Vec<ModelChatMessage>,
        ui_tx: mpsc::Sender<AgentStreamEvent>,
    ) -> (
        Arc<SettingsManual>,
        Vec<Box<dyn AgentTool>>,
        Vec<ModelChatMessage>,
    ) {
        let manual = Arc::new(SettingsManual::build(&self.config, &self.i18n));
        let tools: Vec<Box<dyn AgentTool>> = vec![
            Box::new(GetSettingsTool::new(
                self.config.clone(),
                manual
                    .sensitive_keys()
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            )),
            Box::new(NavigateSettingsTool::new(manual.clone(), ui_tx.clone())),
            Box::new(ProposeUpdateSettingsTool::new(
                self.config.clone(),
                manual.clone(),
                ui_tx.clone(),
            )),
            Box::new(ProposeAppActionTool::new(
                manual.clone(),
                plugins.to_vec(),
                ui_tx,
            )),
            Box::new(OpenIssueTool::new(
                self.handle.clone(),
                self.model_id.clone(),
            )),
            Box::new(ReadWikiTool),
        ];
        let mut messages = vec![ModelChatMessage::text(
            ModelChatRole::System,
            prompt::system_prompt(&manual.render(navigation, triggers), &wiki::index_text()),
        )];
        // 历史插在系统消息之后、当前问题之前：模型据此接着上一轮澄清继续谈需求
        messages.extend(history);
        messages.push(ModelChatMessage::text(ModelChatRole::User, question));
        (manual, tools, messages)
    }

    /// 判断绑定模型是否声明支持流式输出。
    fn supports_stream(&self) -> bool {
        matches!(
            self.service
                .model_info(&self.model_id)
                .map(|info| info.kind),
            Some(ModelKind::Chat {
                supports_stream: true,
                ..
            })
        )
    }

    /// 执行单轮模型调用（优先流式，不支持或零分片遇到 `NotSupported` 时自动降级非流式 `chat`）。
    async fn run_round_stream(
        &self,
        messages: &[ModelChatMessage],
        tools: &[ModelTool],
        session_id: &str,
        tx: &mpsc::Sender<AgentStreamEvent>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<StreamRoundOutcome, ModelError> {
        if *cancel.borrow_and_update() {
            return Ok(StreamRoundOutcome::Cancelled {
                cancel_raw_text: String::new(),
            });
        }

        if self.supports_stream() {
            let (chunk_tx, mut chunk_rx) = mpsc::channel::<ModelStreamChunk>(64);
            let req = ModelChatRequest {
                model_id: self.model_id.clone(),
                messages: messages.to_vec(),
                temperature: None,
                max_tokens: None,
                reasoning_effort: self.reasoning_effort.clone(),
                tools: tools.to_vec(),
                session_id: Some(session_id.to_string()),
            };
            let mut stream_fut = Some(self.service.stream_chat(req, chunk_tx));
            let mut stream_res: Option<Result<(), ModelError>> = None;
            let mut rx_closed = false;
            let mut raw_text = String::new();
            let mut tool_calls = Vec::new();
            let mut thinking_blocks = Vec::new();
            let mut filter = StreamReferenceFilter::new();
            let mut received_any_chunk = false;

            loop {
                tokio::select! {
                    biased;
                    _ = wait_for_cancel(cancel) => {
                        // 先立即丢弃流 future，关闭上游 HTTP 流连接再计算裁切文本
                        drop(stream_fut);
                        let cancel_raw_text = cancel_raw_text_for_round(&raw_text, &mut filter);
                        return Ok(StreamRoundOutcome::Cancelled { cancel_raw_text });
                    }
                    maybe_chunk = chunk_rx.recv(), if !rx_closed => {
                        match maybe_chunk {
                            Some(ModelStreamChunk::Delta(delta)) => {
                                received_any_chunk = true;
                                if !delta.is_empty() {
                                    raw_text.push_str(&delta);
                                    let visible = filter.push(&delta);
                                    if !visible.is_empty()
                                        && tx.send(AgentStreamEvent::TextDelta(visible)).await.is_err()
                                    {
                                        return Ok(StreamRoundOutcome::ChannelClosed);
                                    }
                                }
                            }
                            Some(ModelStreamChunk::ToolCalls(calls)) => {
                                received_any_chunk = true;
                                tool_calls.extend(calls);
                            }
                            Some(ModelStreamChunk::ThinkingBlocks(blocks)) => {
                                received_any_chunk = true;
                                thinking_blocks.extend(blocks);
                            }
                            Some(ModelStreamChunk::Done { .. }) => {
                                received_any_chunk = true;
                            }
                            Some(ModelStreamChunk::Error(msg)) => {
                                return Err(ModelError::Transport(msg));
                            }
                            None => {
                                rx_closed = true;
                            }
                        }
                    }
                    res = async {
                        stream_fut
                            .as_mut()
                            .expect("stream_fut 存在时才会进入分支")
                            .await
                    }, if stream_fut.is_some() => {
                        stream_fut = None;
                        stream_res = Some(res);
                    }
                }
                if rx_closed && stream_fut.is_none() {
                    break;
                }
            }

            match stream_res {
                Some(Err(ModelError::NotSupported)) if !received_any_chunk => {}
                Some(Err(err)) => return Err(err),
                Some(Ok(())) | None => {
                    let tail = filter.finish(false);
                    if !tail.is_empty()
                        && (tool_calls.is_empty() || !tail.trim().is_empty())
                        && tx.send(AgentStreamEvent::TextDelta(tail)).await.is_err()
                    {
                        return Ok(StreamRoundOutcome::ChannelClosed);
                    }
                    return Ok(StreamRoundOutcome::Finished {
                        raw_text,
                        tool_calls,
                        thinking_blocks,
                    });
                }
            }
        }

        // 降级路径：非流式 chat()，同样受 cancel 信号抢占。
        let response = tokio::select! {
            biased;
            _ = wait_for_cancel(cancel) => {
                return Ok(StreamRoundOutcome::Cancelled {
                    cancel_raw_text: String::new(),
                });
            }
            res = self.chat(messages.to_vec(), tools.to_vec(), session_id) => res?,
        };
        if response.tool_calls.is_empty() && !response.content.trim().is_empty() {
            let mut filter = StreamReferenceFilter::new();
            let mut visible = filter.push(&response.content);
            visible.push_str(&filter.finish(false));
            if !visible.is_empty() && tx.send(AgentStreamEvent::TextDelta(visible)).await.is_err() {
                return Ok(StreamRoundOutcome::ChannelClosed);
            }
        }
        Ok(StreamRoundOutcome::Finished {
            raw_text: response.content,
            tool_calls: response.tool_calls,
            thinking_blocks: response.thinking_blocks,
        })
    }

    /// 发起一次 chat 请求（非流式：工具调用需要完整载荷，不做分片重组）。
    async fn chat(
        &self,
        messages: Vec<ModelChatMessage>,
        tools: Vec<ModelTool>,
        session_id: &str,
    ) -> Result<ModelChatResponse, ModelError> {
        self.service
            .chat(ModelChatRequest {
                model_id: self.model_id.clone(),
                messages,
                temperature: None,
                max_tokens: None,
                reasoning_effort: self.reasoning_effort.clone(),
                tools,
                session_id: Some(session_id.to_string()),
            })
            .await
    }

    /// 收尾：解析「相关设置」引用并构造答复。
    fn finish(content: &str, manual: &SettingsManual, intermediates: Vec<String>) -> AgentAnswer {
        let (answer, references) = split_references(content, manual);
        AgentAnswer {
            answer,
            intermediates,
            references,
        }
    }
}

/// 单轮流式/降级模型调用的结果。
///
/// 仅限本文件内 `SettingsAgent::ask_stream` 与 `run_round_stream` 之间传递结果。
enum StreamRoundOutcome {
    /// 本轮正常完成（携带原始正文、思考块与可能存在的工具调用）。
    Finished {
        /// 本轮原始响应正文（未经 `split_references` 剥离，供消息回填或最终引用解析）。
        raw_text: String,
        /// 本轮模型请求执行的工具调用列表；为空代表本轮即最终答复。
        tool_calls: Vec<ModelToolCall>,
        /// 本轮助手消息产出的结构化思考块（用于多轮工具调用原样回传 Anthropic 等协议）。
        thinking_blocks: Vec<ModelThinkingBlock>,
    },
    /// 外部触发取消信号，携带应保留并清洗的本轮截断原始正文。
    Cancelled {
        /// 裁掉未闭合疑似引用残行后的本轮原始文本。
        cancel_raw_text: String,
    },
    /// 下游事件通道接收端已关闭，停止后续调用。
    ChannelClosed,
}

/// 等待取消信号变为 `true`；若发送端已释放则永久挂起，防止误触发取消。
async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow_and_update() {
        return;
    }
    loop {
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        if *cancel.borrow_and_update() {
            return;
        }
    }
}

/// 在取消中止时裁剪本轮原始累积文本：若行状态机处于疑似/匹配引用行，丢弃末个 `\n` 之后的残行。
fn cancel_raw_text_for_round(raw_text: &str, filter: &mut StreamReferenceFilter) -> String {
    let strip_tail = filter.should_strip_unclosed_tail_on_cancel();
    let _ = filter.finish(true);
    if strip_tail {
        match raw_text.rfind('\n') {
            Some(pos) => raw_text[..=pos].to_string(),
            None => String::new(),
        }
    } else {
        raw_text.to_string()
    }
}

/// 工具清单的模型侧声明。
fn tool_specs(tools: &[Box<dyn AgentTool>]) -> Vec<ModelTool> {
    tools.iter().map(|tool| tool.spec()).collect()
}

/// 执行一次工具调用。
///
/// 参数：tools - 本次可用工具；call - 模型给出的调用。
/// 返回：工具结果文本；未知工具、参数非法等失败同样以文本返回，由模型自行调整。
async fn run_tool(tools: &[Box<dyn AgentTool>], call: &ModelToolCall) -> String {
    let Some(tool) = tools.iter().find(|tool| tool.name() == call.name) else {
        let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
        return format!("未知工具 {}；可用工具：{}", call.name, names.join(", "));
    };
    // 部分提供方（如 Ollama）允许模型给出非法或不完整参数，交给工具自己兜底
    match serde_json::from_str::<serde_json::Value>(&call.arguments) {
        Ok(arguments) => tool.execute(&arguments).await,
        Err(_) => tool.execute(&serde_json::Value::Null).await,
    }
}

/// 拆出答复中的「相关设置」引用行。
///
/// 约定：行首为 `相关设置` 且其后紧跟 `:` 或 `：`（冒号必需，避免把正文误当引用），
/// 条目以 `,`/`，`/`、` 分隔，形如 `<组件id>/<字段key>` 或 `<组件id>`；
/// 只保留说明书中真实存在的位置，整行无有效位置时按正文保留。
/// 返回：剔除引用行后的答复文本 + 去重后的引用列表。
fn split_references(answer: &str, manual: &SettingsManual) -> (String, Vec<AgentReference>) {
    let mut body_lines: Vec<&str> = Vec::new();
    let mut references: Vec<AgentReference> = Vec::new();
    for line in answer.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(prompt::REFERENCES_MARKER) else {
            body_lines.push(line);
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix([':', '：']) else {
            body_lines.push(line);
            continue;
        };
        let rest = rest.trim();
        let mut recognized = false;
        for token in rest.split([',', '，', '、', ';', '；']) {
            let token = token.trim().trim_matches(['`', '"', '\'']).trim();
            if token.is_empty() {
                continue;
            }
            let (component_id, field_key) = match token.split_once('/') {
                Some((component_id, field_key)) => (component_id.trim(), field_key.trim()),
                None => (token, ""),
            };
            let valid = if field_key.is_empty() {
                manual.has_component(component_id)
            } else {
                manual.has_field(component_id, field_key)
            };
            if !valid {
                continue;
            }
            recognized = true;
            if references.iter().any(|existing| {
                existing.component_id == component_id && existing.field_key == field_key
            }) {
                continue;
            }
            if references.len() >= MAX_REFERENCES {
                continue;
            }
            references.push(AgentReference {
                component_id: component_id.to_string(),
                component_name: manual
                    .component_name(component_id)
                    .unwrap_or_default()
                    .to_string(),
                field_key: field_key.to_string(),
                field_label: manual
                    .field_label(component_id, field_key)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        if !recognized {
            body_lines.push(line);
        }
    }
    (body_lines.join("\n").trim_end().to_string(), references)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use manual::{ManualComponent, ManualField};

    /// 构造含两个组件、三个字段的说明书。
    fn manual() -> SettingsManual {
        SettingsManual::from_parts(
            vec![
                ManualComponent {
                    id: "appearance-config".to_string(),
                    name: "外观".to_string(),
                    description: String::new(),
                },
                ManualComponent {
                    id: "general-config".to_string(),
                    name: "通用".to_string(),
                    description: String::new(),
                },
            ],
            vec![
                ManualField {
                    component_id: "appearance-config".to_string(),
                    component_name: "外观".to_string(),
                    key: "theme".to_string(),
                    label: "主题".to_string(),
                    description: String::new(),
                    note: String::new(),
                    group: "主题".to_string(),
                    read_only: false,
                    hidden_in_settings: false,
                    condition: String::new(),
                    value_hint: String::new(),
                    sensitive: false,
                },
                ManualField {
                    component_id: "general-config".to_string(),
                    component_name: "通用".to_string(),
                    key: "language".to_string(),
                    label: "语言".to_string(),
                    description: String::new(),
                    note: String::new(),
                    group: String::new(),
                    read_only: false,
                    hidden_in_settings: false,
                    condition: String::new(),
                    value_hint: String::new(),
                    sensitive: true,
                },
            ],
        )
    }

    /// 引用行：合法项保留（含组件级引用、全角/半角分隔符与反引号包装），臆造项与重复项丢弃。
    #[test]
    fn split_references_keeps_valid_drops_invented_and_dedups() {
        let answer = "把主题改成深色即可。\n相关设置: appearance-config/theme, fake-config/x\n\
相关设置：`general-config`、appearance-config/theme";
        let (body, references) = split_references(answer, &manual());
        assert_eq!(body, "把主题改成深色即可。");
        assert_eq!(references.len(), 2);
        assert_eq!(references[0].component_id, "appearance-config");
        assert_eq!(references[0].field_key, "theme");
        assert_eq!(references[1].component_id, "general-config");
        assert_eq!(references[1].field_key, "");
    }

    /// 正文里的「相关设置」不成引用格式时原样保留，不被吃掉。
    #[test]
    fn split_references_without_marker_keeps_answer_intact() {
        let answer = "没有任何相关设置。\n相关设置这行没冒号";
        let (body, references) = split_references(answer, &manual());
        assert_eq!(body, answer);
        assert!(references.is_empty());
    }

    /// 工具循环按名称分发到 read_wiki，并返回整页正文。
    #[tokio::test]
    async fn run_tool_dispatches_read_wiki() {
        let tools: Vec<Box<dyn AgentTool>> = vec![Box::new(ReadWikiTool)];
        let output = run_tool(
            &tools,
            &ModelToolCall {
                id: "call-1".to_string(),
                name: "read_wiki".to_string(),
                arguments: r#"{"id":"Home"}"#.to_string(),
            },
        )
        .await;
        assert!(output.starts_with("# "), "应返回手册正文");
    }

    /// 逐字推送到 StreamReferenceFilter 并收集全部输出（含收尾）。
    fn feed_filter_by_char(input: &str, for_cancel: bool) -> String {
        let mut filter = StreamReferenceFilter::new();
        let mut out = String::new();
        for ch in input.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            out.push_str(&filter.push(s));
        }
        out.push_str(&filter.finish(for_cancel));
        out
    }

    /// 验证 StreamReferenceFilter 逐字切片：正常正文不吞字、有效引用行不闪烁、取消丢弃未闭合残行。
    #[test]
    fn stream_reference_filter_handles_char_split_valid_refs_plain_prose_and_cancel_tail() {
        let input = "把主题改成深色。\n相关设置都在外观页。\n相关设置: appearance-config/theme\n";
        let emitted = feed_filter_by_char(input, false);
        assert_eq!(emitted, "把主题改成深色。\n相关设置都在外观页。\n");
        assert!(!emitted.contains("appearance-config/theme"));

        let unclosed_ref = "改一下就行。\n相关设置: appearance";
        let cancelled = feed_filter_by_char(unclosed_ref, true);
        assert_eq!(cancelled.trim_end(), "改一下就行。");
        assert!(!cancelled.contains("相关设置"));

        let unclosed_prose = "改一下就行。\n相关";
        let completed = feed_filter_by_char(unclosed_prose, false);
        assert_eq!(completed, "改一下就行。\n相关");
        let cancelled_prefix = feed_filter_by_char(unclosed_prose, true);
        assert_eq!(cancelled_prefix.trim_end(), "改一下就行。");

        let fullwidth_ref = "  相关设置 ： general-config\n最后一行";
        assert_eq!(feed_filter_by_char(fullwidth_ref, false), "最后一行");
    }

    /// 仅测试用可配置组件桩：向 SettingsManual 暴露 appearance-config/theme。
    struct MockAppearanceComponent;

    #[async_trait::async_trait]
    impl hare_plugin_api::config::Configurable for MockAppearanceComponent {
        fn core(&self) -> &hare_plugin_api::config::ComponentCore {
            static CORE: std::sync::OnceLock<hare_plugin_api::config::ComponentCore> =
                std::sync::OnceLock::new();
            CORE.get_or_init(|| {
                hare_plugin_api::config::ComponentCore::new(
                    "appearance-config".to_string(),
                    "外观".to_string(),
                    "外观设置".to_string(),
                    hare_plugin_api::config::ComponentType::Core,
                    1,
                )
            })
        }

        fn setting_schema(&self) -> Vec<hare_plugin_api::config::SettingDefinition> {
            vec![
                crate::core::config::setting_builders::SchemaBuilder::select(
                    "theme",
                    "主题",
                    "选择主题",
                )
                .default("light")
                .build(),
            ]
        }

        fn get_settings(&self) -> serde_json::Value {
            serde_json::json!({ "theme": "light" })
        }

        async fn apply_settings(
            &self,
            _settings: serde_json::Value,
        ) -> Result<(), hare_plugin_api::config::ConfigError> {
            Ok(())
        }
    }

    /// 仅测试用：模拟模型单轮行为（流式、流式回退或非流式）。
    pub(super) enum MockRoundBehavior {
        /// 返回流式分片序列；可选在首个 Delta 发出后挂起等待取消。
        Stream {
            /// 本轮要发送的流式分片序列。
            chunks: Vec<hare_plugin_api::services::model::ModelStreamChunk>,
            /// 若为 `Some`，发送首个 Delta 后触发通知并挂起，用于确定性测试取消中止。
            pause_after_first_delta: Option<Arc<tokio::sync::Notify>>,
        },
        /// `stream_chat` 零分片返回 `NotSupported`，随后由 `chat` 返回预设响应。
        StreamUnsupportedThenChat(ModelChatResponse),
        /// 直接通过非流式 `chat` 返回预设响应。
        NonStreamChat(ModelChatResponse),
    }

    /// 仅测试用模型服务桩：按轮次队列回放流式或非流式模型响应，支持自定义模型列表与请求录制。
    pub(super) struct MockAgentModelService {
        /// 按请求顺序消费的轮次脚本队列（同步互斥锁，取完即释放不跨 await）。
        rounds: parking_lot::Mutex<std::collections::VecDeque<MockRoundBehavior>>,
        /// 可选模型清单（默认为单条 `mock/model`）。
        models: parking_lot::RwLock<Vec<hare_plugin_api::services::model::ModelInfo>>,
        /// 录制的全部 chat / stream_chat 请求，用于断言多轮消息与 `reasoning_effort` 透传。
        captured_requests: parking_lot::Mutex<Vec<ModelChatRequest>>,
    }

    impl MockAgentModelService {
        pub(super) fn new(supports_stream: bool, rounds: Vec<MockRoundBehavior>) -> Self {
            Self {
                rounds: parking_lot::Mutex::new(rounds.into()),
                models: parking_lot::RwLock::new(vec![
                    hare_plugin_api::services::model::ModelInfo {
                        model_id: "mock/model".to_string(),
                        name: "Mock".to_string(),
                        kind: hare_plugin_api::services::model::ModelKind::Chat {
                            context_window: None,
                            max_output: None,
                            supports_stream,
                            capabilities: vec![
                                hare_plugin_api::services::model::ChatCapability::Tools,
                                hare_plugin_api::services::model::ChatCapability::Reasoning,
                            ],
                        },
                        provider: "mock".to_string(),
                        provider_name: String::new(),
                    },
                ]),
                captured_requests: parking_lot::Mutex::new(Vec::new()),
            }
        }

        /// 配置模型池清单，供模型可用性校验测试使用。
        pub(super) fn with_catalog(
            self,
            models: Vec<hare_plugin_api::services::model::ModelInfo>,
        ) -> Self {
            *self.models.write() = models;
            self
        }

        /// 运行期替换模型池清单（模拟停用或删除模型）。
        pub(super) fn set_models(&self, models: Vec<hare_plugin_api::services::model::ModelInfo>) {
            *self.models.write() = models;
        }

        /// 返回已录制的全部对话请求快照。
        pub(super) fn captured_requests(&self) -> Vec<ModelChatRequest> {
            self.captured_requests.lock().clone()
        }
    }

    #[async_trait::async_trait]
    impl ModelService for MockAgentModelService {
        fn list_models(&self) -> Vec<hare_plugin_api::services::model::ModelInfo> {
            self.models.read().clone()
        }

        fn model_info(
            &self,
            model_id: &str,
        ) -> Option<hare_plugin_api::services::model::ModelInfo> {
            self.models
                .read()
                .iter()
                .find(|m| m.model_id == model_id)
                .cloned()
        }

        async fn chat(&self, req: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
            self.captured_requests.lock().push(req);
            let next = self.rounds.lock().pop_front();
            match next {
                Some(MockRoundBehavior::NonStreamChat(resp))
                | Some(MockRoundBehavior::StreamUnsupportedThenChat(resp)) => Ok(resp),
                other => panic!("意外调用 chat(): {:?}", other.is_some()),
            }
        }

        async fn stream_chat(
            &self,
            req: ModelChatRequest,
            tx: tokio::sync::mpsc::Sender<hare_plugin_api::services::model::ModelStreamChunk>,
        ) -> Result<(), ModelError> {
            self.captured_requests.lock().push(req);
            let next = self.rounds.lock().pop_front();
            match next {
                Some(MockRoundBehavior::Stream {
                    chunks,
                    pause_after_first_delta,
                }) => {
                    let mut first_delta_seen = false;
                    for chunk in chunks {
                        let is_delta = matches!(
                            chunk,
                            hare_plugin_api::services::model::ModelStreamChunk::Delta(_)
                        );
                        if tx.send(chunk).await.is_err() {
                            return Ok(());
                        }
                        if is_delta && !first_delta_seen {
                            first_delta_seen = true;
                            if let Some(notify) = &pause_after_first_delta {
                                notify.notify_one();
                                std::future::pending::<()>().await;
                            }
                        }
                    }
                    Ok(())
                }
                Some(MockRoundBehavior::StreamUnsupportedThenChat(resp)) => {
                    self.rounds
                        .lock()
                        .push_front(MockRoundBehavior::NonStreamChat(resp));
                    Err(ModelError::NotSupported)
                }
                other => panic!("意外调用 stream_chat(): {:?}", other.is_some()),
            }
        }

        async fn embedding(
            &self,
            _req: hare_plugin_api::services::model::ModelEmbeddingRequest,
        ) -> Result<hare_plugin_api::services::model::ModelEmbeddingResponse, ModelError> {
            Err(ModelError::NotSupported)
        }

        async fn similarity(
            &self,
            _req: hare_plugin_api::services::model::ModelSimilarityRequest,
        ) -> Result<hare_plugin_api::services::model::ModelSimilarityResponse, ModelError> {
            Err(ModelError::NotSupported)
        }
    }

    /// 构造测试用配置、译文与宿主句柄环境（注册 `appearance-config` 桩）。
    pub(super) async fn test_agent_env() -> (
        tempfile::TempDir,
        Arc<ConfigManager>,
        Arc<I18nManager>,
        Arc<PluginHandle>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
        config
            .register(Arc::new(MockAppearanceComponent))
            .await
            .unwrap();
        let i18n = I18nManager::load(dir.path().join("locales"));
        i18n.set_language("zh-Hans");
        let handle = hare_plugin_api::mock::helpers::mock_plugin_handle();
        (dir, config, i18n, handle)
    }

    /// 验证流式工具调用过渡语、非流式自动降级与中途取消截断尾行。
    #[tokio::test]
    async fn ask_stream_emits_tool_round_intermediates_and_falls_back_when_non_streaming() {
        use hare_plugin_api::services::model::ModelStreamChunk;

        let (_dir, config, i18n, handle) = test_agent_env().await;
        let triggers = HashMap::new();

        // Case A: supports_stream=true，第 1 轮流式吐过渡语 + ToolCalls(read_wiki)，第 2 轮吐正文 + 引用行
        let service_a = Arc::new(MockAgentModelService::new(
            true,
            vec![
                MockRoundBehavior::Stream {
                    chunks: vec![
                        ModelStreamChunk::Delta("我先查".to_string()),
                        ModelStreamChunk::Delta("一下。".to_string()),
                        ModelStreamChunk::ToolCalls(vec![ModelToolCall {
                            id: "c1".to_string(),
                            name: "read_wiki".to_string(),
                            arguments: r#"{"id":"Home"}"#.to_string(),
                        }]),
                        ModelStreamChunk::Done {
                            finish_reason: Some("tool_calls".to_string()),
                        },
                    ],
                    pause_after_first_delta: None,
                },
                MockRoundBehavior::Stream {
                    chunks: vec![
                        ModelStreamChunk::Delta("把主题改成深色。\n".to_string()),
                        ModelStreamChunk::Delta("相关设置: ".to_string()),
                        ModelStreamChunk::Delta("appearance-config/theme\n".to_string()),
                        ModelStreamChunk::Done {
                            finish_reason: Some("stop".to_string()),
                        },
                    ],
                    pause_after_first_delta: None,
                },
            ],
        ));
        let agent_a = SettingsAgent::new(
            service_a,
            "mock/model".to_string(),
            config.clone(),
            i18n.clone(),
            handle.clone(),
        );
        let (tx_a, mut rx_a) = tokio::sync::mpsc::channel(32);
        let (_cancel_tx_a, cancel_rx_a) = tokio::sync::watch::channel(false);
        agent_a
            .ask_stream(
                "怎么改主题",
                &[],
                &triggers,
                &[],
                Vec::new(),
                tx_a,
                cancel_rx_a,
            )
            .await;

        let mut events_a = Vec::new();
        while let Some(ev) = rx_a.recv().await {
            events_a.push(ev);
        }
        let mut stages = Vec::new();
        let mut streamed_text = String::new();
        let mut completed_a = None;
        for ev in events_a {
            match ev {
                AgentStreamEvent::TextDelta(t) => {
                    assert!(
                        !t.contains("appearance-config/theme"),
                        "引用行不得透出到 TextDelta: {t}"
                    );
                    streamed_text.push_str(&t);
                    if stages.last() != Some(&"delta") {
                        stages.push("delta");
                    }
                }
                AgentStreamEvent::IntermediateCommitted(text) => {
                    assert_eq!(text, "我先查一下。");
                    stages.push("intermediate");
                }
                AgentStreamEvent::ToolRunning { name } => {
                    assert_eq!(name, "read_wiki");
                    stages.push("tool");
                }
                AgentStreamEvent::Completed(ans) => {
                    stages.push("completed");
                    completed_a = Some(ans);
                }
                other => panic!("意外事件: {other:?}"),
            }
        }
        assert_eq!(
            stages,
            vec!["delta", "intermediate", "tool", "delta", "completed"]
        );
        assert_eq!(streamed_text, "我先查一下。把主题改成深色。\n");
        let ans_a = completed_a.expect("应产出 Completed");
        assert_eq!(ans_a.intermediates, vec!["我先查一下。".to_string()]);
        assert_eq!(ans_a.answer, "把主题改成深色。");
        assert_eq!(ans_a.references.len(), 1);
        assert_eq!(ans_a.references[0].component_id, "appearance-config");
        assert_eq!(ans_a.references[0].field_key, "theme");

        // Case B: supports_stream=false，自动回退 chat() 并通过同一事件流产出 TextDelta + Completed
        let service_b = Arc::new(MockAgentModelService::new(
            false,
            vec![MockRoundBehavior::NonStreamChat(ModelChatResponse {
                model_id: "mock/model".to_string(),
                content: "非流式回答。\n相关设置: appearance-config/theme".to_string(),
                finish_reason: Some("stop".to_string()),
                usage: None,
                tool_calls: Vec::new(),
                thinking_blocks: Vec::new(),
            })],
        ));
        let agent_b = SettingsAgent::new(
            service_b,
            "mock/model".to_string(),
            config.clone(),
            i18n.clone(),
            handle.clone(),
        );
        let (tx_b, mut rx_b) = tokio::sync::mpsc::channel(16);
        let (_cancel_tx_b, cancel_rx_b) = tokio::sync::watch::channel(false);
        agent_b
            .ask_stream(
                "怎么改主题",
                &[],
                &triggers,
                &[],
                Vec::new(),
                tx_b,
                cancel_rx_b,
            )
            .await;

        let mut events_b = Vec::new();
        while let Some(ev) = rx_b.recv().await {
            events_b.push(ev);
        }
        assert_eq!(events_b.len(), 2);
        match &events_b[0] {
            AgentStreamEvent::TextDelta(t) => assert_eq!(t, "非流式回答。\n"),
            other => panic!("Case B 首事件应为 TextDelta: {other:?}"),
        }
        match &events_b[1] {
            AgentStreamEvent::Completed(ans) => {
                assert_eq!(ans.answer, "非流式回答。");
                assert_eq!(ans.references.len(), 1);
            }
            other => panic!("Case B 尾事件应为 Completed: {other:?}"),
        }

        // Case C: 首轮吐出半句 + 未闭合疑似引用行后触发 cancel=true，立即中止并产出 Cancelled
        let first_delta_sent = Arc::new(tokio::sync::Notify::new());
        let service_c = Arc::new(MockAgentModelService::new(
            true,
            vec![MockRoundBehavior::Stream {
                chunks: vec![
                    ModelStreamChunk::Delta("半句正文。\n相关设置: appearance".to_string()),
                    ModelStreamChunk::Done {
                        finish_reason: Some("stop".to_string()),
                    },
                ],
                pause_after_first_delta: Some(first_delta_sent.clone()),
            }],
        ));
        let agent_c = SettingsAgent::new(
            service_c,
            "mock/model".to_string(),
            config.clone(),
            i18n.clone(),
            handle.clone(),
        );
        let (tx_c, mut rx_c) = tokio::sync::mpsc::channel(16);
        let (cancel_tx_c, cancel_rx_c) = tokio::sync::watch::channel(false);
        tokio::join!(
            agent_c.ask_stream(
                "怎么改主题",
                &[],
                &triggers,
                &[],
                Vec::new(),
                tx_c,
                cancel_rx_c
            ),
            async {
                first_delta_sent.notified().await;
                let first_ev = rx_c.recv().await.unwrap();
                assert!(
                    matches!(first_ev, AgentStreamEvent::TextDelta(ref s) if s == "半句正文。\n")
                );
                cancel_tx_c.send(true).unwrap();
            }
        );

        let mut remaining = Vec::new();
        while let Some(ev) = rx_c.recv().await {
            remaining.push(ev);
        }
        assert_eq!(remaining.len(), 1);
        match &remaining[0] {
            AgentStreamEvent::Cancelled(ans) => {
                assert_eq!(ans.answer, "半句正文。");
                assert!(ans.references.is_empty());
            }
            other => panic!("Case C 应产出 Cancelled: {other:?}"),
        }

        // Case D: supports_stream=true 但 stream_chat 在零分片下返回 NotSupported，自动回退 chat()
        let service_d = Arc::new(MockAgentModelService::new(
            true,
            vec![MockRoundBehavior::StreamUnsupportedThenChat(
                ModelChatResponse {
                    model_id: "mock/model".to_string(),
                    content: "流式回退成功。".to_string(),
                    finish_reason: Some("stop".to_string()),
                    usage: None,
                    tool_calls: Vec::new(),
                    thinking_blocks: Vec::new(),
                },
            )],
        ));
        let agent_d = SettingsAgent::new(service_d, "mock/model".to_string(), config, i18n, handle);
        let (tx_d, mut rx_d) = tokio::sync::mpsc::channel(16);
        let (_cancel_tx_d, cancel_rx_d) = tokio::sync::watch::channel(false);
        agent_d
            .ask_stream(
                "回退测试",
                &[],
                &triggers,
                &[],
                Vec::new(),
                tx_d,
                cancel_rx_d,
            )
            .await;
        let mut events_d = Vec::new();
        while let Some(ev) = rx_d.recv().await {
            events_d.push(ev);
        }
        assert!(matches!(&events_d[0], AgentStreamEvent::TextDelta(t) if t == "流式回退成功。"));
        assert!(
            matches!(&events_d[1], AgentStreamEvent::Completed(ans) if ans.answer == "流式回退成功。")
        );
    }

    /// 验证 AgentReference 支持缺省字段反序列化，以及 ask_from_config_stream 的入口校验错误分发。
    #[tokio::test]
    async fn ask_from_config_stream_validates_inputs_and_agent_reference_deserializes_with_defaults()
     {
        let deserialized: AgentReference =
            serde_json::from_str(r#"{"componentId":"appearance-config"}"#).unwrap();
        assert_eq!(deserialized.component_id, "appearance-config");
        assert_eq!(deserialized.component_name, "");
        assert_eq!(deserialized.field_key, "");
        assert_eq!(deserialized.field_label, "");

        let (_dir, config, i18n, handle) = test_agent_env().await;
        let service = Arc::new(MockAgentModelService::new(false, Vec::new()));
        let triggers = HashMap::new();

        // 空问题 -> Error
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        ask_from_config_stream(
            AskRequest {
                service: service.clone(),
                config: config.clone(),
                i18n: i18n.clone(),
                handle: handle.clone(),
                question: "   ",
                navigation: &[],
                triggers: &triggers,
                plugins: &[],
                history: Vec::new(),
                session_id: None,
            },
            tx,
            cancel_rx,
        )
        .await;
        assert!(matches!(rx.recv().await, Some(AgentStreamEvent::Error(_))));

        // 未配置模型 -> Error
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        ask_from_config_stream(
            AskRequest {
                service,
                config,
                i18n,
                handle,
                question: "你好",
                navigation: &[],
                triggers: &triggers,
                plugins: &[],
                history: Vec::new(),
                session_id: None,
            },
            tx,
            cancel_rx,
        )
        .await;
        assert!(matches!(rx.recv().await, Some(AgentStreamEvent::Error(_))));
    }

    /// 验证：非法引用行在 Completed 中由权威 split_references 恢复为正文；
    /// 取消时保留已闭合有效引用并剥离末尾未闭合残行；MAX_ROUNDS 用尽后强制无工具收尾；
    /// 以及非流式降级在工具调用轮产出 IntermediateCommitted + ToolRunning + TextDelta + Completed。
    #[tokio::test]
    async fn ask_stream_edge_cases_ref_recovery_cancel_with_closed_ref_and_max_rounds() {
        use hare_plugin_api::services::model::ModelStreamChunk;

        let (_dir, config, i18n, handle) = test_agent_env().await;
        let triggers = HashMap::new();

        // 1. 假引用行：流式期间被拦截防闪烁，Completed 中权威 split_references 保留为正文
        let service_fake_ref = Arc::new(MockAgentModelService::new(
            true,
            vec![MockRoundBehavior::Stream {
                chunks: vec![
                    ModelStreamChunk::Delta("正文说明。\n相关设置: nonexistent/x\n".to_string()),
                    ModelStreamChunk::Done {
                        finish_reason: Some("stop".to_string()),
                    },
                ],
                pause_after_first_delta: None,
            }],
        ));
        let agent = SettingsAgent::new(
            service_fake_ref,
            "mock/model".to_string(),
            config.clone(),
            i18n.clone(),
            handle.clone(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        agent
            .ask_stream("假引用", &[], &triggers, &[], Vec::new(), tx, cancel_rx)
            .await;
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert!(matches!(&events[0], AgentStreamEvent::TextDelta(t) if t == "正文说明。\n"));
        match &events[1] {
            AgentStreamEvent::Completed(ans) => {
                assert_eq!(ans.answer, "正文说明。\n相关设置: nonexistent/x");
                assert!(ans.references.is_empty());
            }
            other => panic!("应产出 Completed: {other:?}"),
        }

        // 2. 取消时已有完整有效引用 + 末尾未闭合 "相关"：保留有效引用并裁掉残行
        let notify = Arc::new(tokio::sync::Notify::new());
        let service_cancel_ref = Arc::new(MockAgentModelService::new(
            true,
            vec![MockRoundBehavior::Stream {
                chunks: vec![
                    ModelStreamChunk::Delta(
                        "第一行。\n相关设置: appearance-config/theme\n相关".to_string(),
                    ),
                    ModelStreamChunk::Done {
                        finish_reason: Some("stop".to_string()),
                    },
                ],
                pause_after_first_delta: Some(notify.clone()),
            }],
        ));
        let agent = SettingsAgent::new(
            service_cancel_ref,
            "mock/model".to_string(),
            config.clone(),
            i18n.clone(),
            handle.clone(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        tokio::join!(
            agent.ask_stream("取消含引用", &[], &triggers, &[], Vec::new(), tx, cancel_rx),
            async {
                notify.notified().await;
                let first = rx.recv().await.unwrap();
                assert!(matches!(first, AgentStreamEvent::TextDelta(ref s) if s == "第一行。\n"));
                cancel_tx.send(true).unwrap();
            }
        );
        match rx.recv().await {
            Some(AgentStreamEvent::Cancelled(ans)) => {
                assert_eq!(ans.answer, "第一行。");
                assert_eq!(ans.references.len(), 1);
                assert_eq!(ans.references[0].component_id, "appearance-config");
            }
            other => panic!("应产出 Cancelled: {other:?}"),
        }

        // 3. 非流式降级含工具轮：IntermediateCommitted -> ToolRunning -> TextDelta -> Completed
        let service_nonstream_tool = Arc::new(MockAgentModelService::new(
            false,
            vec![
                MockRoundBehavior::NonStreamChat(ModelChatResponse {
                    model_id: "mock/model".to_string(),
                    content: "查手册中".to_string(),
                    finish_reason: Some("tool_calls".to_string()),
                    usage: None,
                    tool_calls: vec![ModelToolCall {
                        id: "c1".to_string(),
                        name: "read_wiki".to_string(),
                        arguments: r#"{"id":"Home"}"#.to_string(),
                    }],
                    thinking_blocks: Vec::new(),
                }),
                MockRoundBehavior::NonStreamChat(ModelChatResponse {
                    model_id: "mock/model".to_string(),
                    content: "已查到结果。".to_string(),
                    finish_reason: Some("stop".to_string()),
                    usage: None,
                    tool_calls: Vec::new(),
                    thinking_blocks: Vec::new(),
                }),
            ],
        ));
        let agent = SettingsAgent::new(
            service_nonstream_tool,
            "mock/model".to_string(),
            config.clone(),
            i18n.clone(),
            handle.clone(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        agent
            .ask_stream("降级工具轮", &[], &triggers, &[], Vec::new(), tx, cancel_rx)
            .await;
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert!(
            matches!(&events[0], AgentStreamEvent::IntermediateCommitted(s) if s == "查手册中")
        );
        assert!(
            matches!(&events[1], AgentStreamEvent::ToolRunning { name } if name == "read_wiki")
        );
        assert!(matches!(&events[2], AgentStreamEvent::TextDelta(s) if s == "已查到结果。"));
        assert!(
            matches!(&events[3], AgentStreamEvent::Completed(ans) if ans.answer == "已查到结果。" && ans.intermediates == vec!["查手册中".to_string()])
        );

        // 4. MAX_ROUNDS 耗尽后强制无工具收尾
        let mut rounds: Vec<MockRoundBehavior> = (0..MAX_ROUNDS)
            .map(|_| {
                MockRoundBehavior::NonStreamChat(ModelChatResponse {
                    model_id: "mock/model".to_string(),
                    content: String::new(),
                    finish_reason: Some("tool_calls".to_string()),
                    usage: None,
                    tool_calls: vec![ModelToolCall {
                        id: "c".to_string(),
                        name: "read_wiki".to_string(),
                        arguments: r#"{"id":"Home"}"#.to_string(),
                    }],
                    thinking_blocks: Vec::new(),
                })
            })
            .collect();
        rounds.push(MockRoundBehavior::NonStreamChat(ModelChatResponse {
            model_id: "mock/model".to_string(),
            content: "强制收尾回答。".to_string(),
            finish_reason: Some("stop".to_string()),
            usage: None,
            tool_calls: Vec::new(),
            thinking_blocks: Vec::new(),
        }));
        let service_max = Arc::new(MockAgentModelService::new(false, rounds));
        let agent = SettingsAgent::new(service_max, "mock/model".to_string(), config, i18n, handle);
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        agent
            .ask_stream("上限测试", &[], &triggers, &[], Vec::new(), tx, cancel_rx)
            .await;
        let mut last = None;
        while let Some(ev) = rx.recv().await {
            last = Some(ev);
        }
        assert!(
            matches!(last, Some(AgentStreamEvent::Completed(ans)) if ans.answer == "强制收尾回答。")
        );
    }

    /// 捕获 `tracing` 输出的内存 writer 工厂：仅限本测试模块断言 `warn!` 告警。
    #[derive(Clone)]
    struct AgentCaptureMakeWriter {
        /// 共享日志输出缓冲区。
        buf: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    /// 内存日志单次写入句柄：仅限本测试模块使用。
    struct AgentCaptureWriter {
        /// 指向共享日志输出缓冲区。
        buf: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for AgentCaptureMakeWriter {
        type Writer = AgentCaptureWriter;

        fn make_writer(&'a self) -> Self::Writer {
            AgentCaptureWriter {
                buf: Arc::clone(&self.buf),
            }
        }
    }

    impl std::io::Write for AgentCaptureWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// 返回畸形助手配置的测试组件桩：仅限本测试模块验证反序列化失败告警。
    struct InvalidHelpAgentConfigComponent {
        /// 组件元数据核心。
        core: hare_plugin_api::config::ComponentCore,
        /// 切换是否在 `get_settings` 中返回非法 JSON 载荷（注册时先返回空对象通过 schema 校验）。
        return_invalid: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl hare_plugin_api::config::Configurable for InvalidHelpAgentConfigComponent {
        fn core(&self) -> &hare_plugin_api::config::ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<hare_plugin_api::config::SettingDefinition> {
            Vec::new()
        }

        fn get_settings(&self) -> serde_json::Value {
            if self
                .return_invalid
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                serde_json::json!({ "model_id": 999 })
            } else {
                serde_json::json!({})
            }
        }

        async fn apply_settings(
            &self,
            _settings: serde_json::Value,
        ) -> Result<(), hare_plugin_api::config::ConfigError> {
            Ok(())
        }
    }

    /// 验证助手配置反序列化失败时输出 `tracing::warn!` 并回退默认配置返回 `ModelNotConfigured`。
    #[tokio::test]
    async fn resolve_agent_model_id_logs_warn_and_falls_back_on_invalid_settings() {
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        let cfg = Arc::new(InvalidHelpAgentConfigComponent {
            core: hare_plugin_api::config::ComponentCore::new(
                HELP_AGENT_CONFIG_ID.to_string(),
                "Help Agent".to_string(),
                String::new(),
                hare_plugin_api::config::ComponentType::Core,
                1,
            ),
            return_invalid: std::sync::atomic::AtomicBool::new(false),
        });
        cm.register(cfg.clone()).await.unwrap();
        cfg.return_invalid
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let service = MockAgentModelService::new(false, Vec::new());

        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(AgentCaptureMakeWriter {
                buf: Arc::clone(&buf),
            })
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();

        let result = tracing::subscriber::with_default(subscriber, || {
            resolve_agent_model_id("怎么修改主题", &cm, &service)
        });

        assert!(matches!(result, Err(AgentError::ModelNotConfigured)));
        let logged = String::from_utf8_lossy(&buf.lock().unwrap()).to_string();
        assert!(
            logged.contains(HELP_AGENT_CONFIG_ID),
            "应记录助手配置反序列化告警，实际日志: {logged}"
        );
    }

    /// 验证助手多轮工具调用原样回传 `thinking_blocks` 与受 `Reasoning` 能力守卫的 `reasoning_effort`，
    /// 且空 `model_id` 或模型被停用/移除时均返回 `AgentError::ModelNotConfigured`。
    #[tokio::test]
    async fn agent_tool_loop_preserves_thinking_blocks_and_passes_reasoning_effort() {
        use crate::builtin_plugin::config::help_agent_config::HelpAgentConfigComponent;
        use hare_plugin_api::services::model::ModelInfo;

        let (_dir, config, i18n, handle) = test_agent_env().await;
        config
            .register(Arc::new(HelpAgentConfigComponent::new()))
            .await
            .unwrap();

        let mk_model = |id: &str, caps: Vec<ChatCapability>| ModelInfo {
            model_id: id.to_string(),
            name: id.to_string(),
            kind: ModelKind::Chat {
                context_window: None,
                max_output: None,
                supports_stream: true,
                capabilities: caps,
            },
            provider: id.split('/').next().unwrap().to_string(),
            provider_name: "Demo".to_string(),
        };

        let expected_thinking = vec![
            ModelThinkingBlock::Thinking {
                thinking: "先查阅 wiki".to_string(),
                signature: "sig-xyz".to_string(),
            },
            ModelThinkingBlock::Redacted {
                data: "cipher-1".to_string(),
            },
        ];

        let service = Arc::new(
            MockAgentModelService::new(
                true,
                vec![
                    MockRoundBehavior::Stream {
                        chunks: vec![
                            ModelStreamChunk::Delta("查一下手册".to_string()),
                            ModelStreamChunk::ThinkingBlocks(expected_thinking.clone()),
                            ModelStreamChunk::ToolCalls(vec![ModelToolCall {
                                id: "tu-1".to_string(),
                                name: "read_wiki".to_string(),
                                arguments: r#"{"id":"Home"}"#.to_string(),
                            }]),
                            ModelStreamChunk::Done {
                                finish_reason: Some("tool_use".to_string()),
                            },
                        ],
                        pause_after_first_delta: None,
                    },
                    MockRoundBehavior::Stream {
                        chunks: vec![
                            ModelStreamChunk::Delta("已完成解答。".to_string()),
                            ModelStreamChunk::Done {
                                finish_reason: Some("end_turn".to_string()),
                            },
                        ],
                        pause_after_first_delta: None,
                    },
                ],
            )
            .with_catalog(vec![
                mk_model(
                    "anthropic/claude-sonnet-5-5",
                    vec![ChatCapability::Tools, ChatCapability::Reasoning],
                ),
                mk_model("openai/gpt-4o-mini", vec![ChatCapability::Tools]),
            ]),
        );

        // 1. model_id 为空 -> ModelNotConfigured
        assert!(matches!(
            resolve_agent_model_id("怎么改主题", &config, service.as_ref()),
            Err(AgentError::ModelNotConfigured)
        ));

        // 2. 配置支持 Reasoning 的模型 + reasoning_effort = "medium" -> 透传并在工具循环回填 thinking_blocks
        config
            .apply_settings(
                HELP_AGENT_CONFIG_ID,
                serde_json::json!({
                    "model_id": "anthropic/claude-sonnet-5-5",
                    "reasoning_effort": "medium"
                }),
            )
            .await
            .unwrap();
        let (q, mid, eff) = resolve_agent_model_id("  怎么改主题  ", &config, service.as_ref())
            .expect("已启用推理模型应解析成功");
        assert_eq!(q, "怎么改主题");
        assert_eq!(mid, "anthropic/claude-sonnet-5-5");
        assert_eq!(eff.as_deref(), Some("medium"));

        let triggers = HashMap::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        ask_from_config_stream(
            AskRequest {
                service: service.clone(),
                config: config.clone(),
                i18n: i18n.clone(),
                handle: handle.clone(),
                question: "怎么改主题",
                navigation: &[],
                triggers: &triggers,
                plugins: &[],
                history: Vec::new(),
                session_id: None,
            },
            tx,
            cancel_rx,
        )
        .await;
        let mut completed = None;
        while let Some(ev) = rx.recv().await {
            if let AgentStreamEvent::Completed(ans) = ev {
                completed = Some(ans);
            }
        }
        assert_eq!(completed.expect("应正常完成").answer, "已完成解答。");

        let reqs = service.captured_requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(reqs[1].reasoning_effort.as_deref(), Some("medium"));
        assert!(
            reqs[0]
                .session_id
                .as_deref()
                .is_some_and(|s| s.starts_with("ses_") && s.len() > 4),
            "未显式传 session_id 时应为单次问答生成临时 ses_ 标识，实际: {:?}",
            reqs[0].session_id
        );
        assert_eq!(
            reqs[0].session_id, reqs[1].session_id,
            "单次问答内多轮工具调用必须复用同一个会话标识"
        );
        let assistant_tool_msg = reqs[1]
            .messages
            .iter()
            .find(|m| m.role == ModelChatRole::Assistant && !m.tool_calls.is_empty())
            .expect("第 2 轮请求应包含首轮助手工具调用消息");
        assert_eq!(assistant_tool_msg.thinking_blocks, expected_thinking);

        // 3. 切换到不含 Reasoning 能力的模型 -> 自动省略 "medium" 避免触发 InvalidRequest
        config
            .apply_settings(
                HELP_AGENT_CONFIG_ID,
                serde_json::json!({
                    "model_id": "openai/gpt-4o-mini",
                    "reasoning_effort": "medium"
                }),
            )
            .await
            .unwrap();
        let (_, mid2, eff2) = resolve_agent_model_id("怎么改主题", &config, service.as_ref())
            .expect("不含 Reasoning 能力的模型也应解析成功");
        assert_eq!(mid2, "openai/gpt-4o-mini");
        assert_eq!(eff2, None);

        // 4. 目标模型从模型池停用/移除 -> 返回 ModelNotConfigured
        service.set_models(Vec::new());
        assert!(matches!(
            resolve_agent_model_id("怎么改主题", &config, service.as_ref()),
            Err(AgentError::ModelNotConfigured)
        ));
    }
}
