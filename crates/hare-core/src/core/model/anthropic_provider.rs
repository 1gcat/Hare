//! Anthropic Messages 原生模型提供方（`/v1/messages`）。
//!
//! 基于 `reqwest` + `futures-util` 原生实现，零新增外部依赖：
//! - 支持非流式与 SSE 流式对话、工具调用（`tool_use` / `tool_result`）与扩展思考块（`thinking` / `redacted_thinking`）多轮透传；
//! - 严格遵循 `AnthropicAuthMode` 互斥鉴权头（`x-api-key` 与 `Authorization: Bearer` 绝不同时发送）；
//! - 兼容带 `/v1` 与不带 `/v1` 的 `base_url`（避免双层 `/v1/v1/messages`）；
//! - `embedding()` 直接返回 `ModelError::NotSupported`。

use super::discovery::{normalize_and_validate_base_url, validate_header_api_key};
use super::list_configured_models;
use super::settings::{AnthropicAuthMode, ChatModelConfig, ModelEntryConfig, ProviderConfig};
use async_trait::async_trait;
use futures_util::StreamExt;
use hare_plugin_api::services::model::{
    ChatCapability, ModelChatMessage, ModelChatRequest, ModelChatResponse, ModelChatRole,
    ModelEmbeddingRequest, ModelEmbeddingResponse, ModelError, ModelInfo, ModelProvider,
    ModelStreamChunk, ModelThinkingBlock, ModelTokenUsage, ModelTool, ModelToolCall,
};
use reqwest::{Client as HttpClient, RequestBuilder};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::mpsc;

/// Anthropic Messages API 版本请求头固定值。
pub(super) const ANTHROPIC_API_VERSION: &str = "2023-06-01";
/// 单次模型调用超时上限（与 OpenAI / Ollama 提供方保持一致）。
const MODEL_CALL_TIMEOUT: Duration = Duration::from_secs(300);
/// Anthropic 必填 `max_tokens` 未配置时的安全默认值。
const DEFAULT_MAX_TOKENS: u32 = 4096;

/// Anthropic Messages 原生提供方实例。
pub struct AnthropicProvider {
    /// 该提供商实例的完整持久化配置快照（构造时确定）。
    config: ProviderConfig,
}

impl AnthropicProvider {
    /// 以指定提供商配置构造 Anthropic 原生模型提供方实例。
    ///
    /// 参数：`config` - 包含协议、地址、密钥、鉴权头模式与模型列表的配置快照。
    /// 返回：就绪的 `AnthropicProvider` 实例。
    pub fn new(config: ProviderConfig) -> Self {
        Self { config }
    }

    /// 构造带超时配置的 HTTP 客户端。
    fn http_client(&self) -> Result<HttpClient, ModelError> {
        HttpClient::builder()
            .timeout(MODEL_CALL_TIMEOUT)
            .build()
            .map_err(|e| ModelError::Internal(format!("创建 Anthropic HTTP 客户端失败: {e}")))
    }

    /// 解析规范化后的 `/v1/messages` 完整请求 URL。
    fn messages_url(&self) -> Result<String, ModelError> {
        let normalized = normalize_and_validate_base_url(&self.config.base_url)
            .map_err(ModelError::InvalidRequest)?;
        Ok(anthropic_endpoint(&normalized, "/messages"))
    }
}

/// 按 Anthropic 端点约定拼接路径：自动兼容末尾已有 `/v1` 与无 `/v1` 的地址，避免 `/v1/v1/...`。
///
/// 参数：`normalized_base_url` - 已裁剪首尾空白与尾部 `/` 的根地址；`suffix` - 以 `/` 开头的子路径（如 `"/messages"`、`"/models"`）。
/// 返回：拼接后的完整端点 URL。
pub(super) fn anthropic_endpoint(normalized_base_url: &str, suffix: &str) -> String {
    let trimmed = normalized_base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}{suffix}")
    } else {
        format!("{trimmed}/v1{suffix}")
    }
}

/// 为 Anthropic 请求写入 `anthropic-version` 及严格互斥的鉴权头（`x-api-key` 或 `Authorization: Bearer`）。
///
/// 参数：`builder` - `reqwest::RequestBuilder`；`api_key` - 原始 API Key（空串不发送鉴权头）；`auth_mode` - 鉴权头模式。
/// 返回：注入请求头后的 `RequestBuilder`；若 Key 含非法请求头字符返回可读错误说明。
pub(super) fn apply_anthropic_auth(
    builder: RequestBuilder,
    api_key: &str,
    auth_mode: AnthropicAuthMode,
) -> Result<RequestBuilder, String> {
    let trimmed_key = api_key.trim();
    validate_header_api_key(trimmed_key)?;
    let mut builder = builder.header("anthropic-version", ANTHROPIC_API_VERSION);
    if !trimmed_key.is_empty() {
        builder = match auth_mode {
            AnthropicAuthMode::XApiKey => builder.header("x-api-key", trimmed_key),
            AnthropicAuthMode::Bearer => builder.bearer_auth(trimmed_key),
        };
    }
    Ok(builder)
}

/// 从全局 `model_id`（`{provider}/{model}`）剥离首个 `/` 之前的提供方前缀。
fn short_model(model_id: &str) -> &str {
    model_id.split_once('/').map_or(model_id, |(_, m)| m)
}

/// 在提供商配置中按短模型名查找对应的模型条目配置。
fn entry_for<'a>(config: &'a ProviderConfig, model_id: &str) -> Option<&'a ModelEntryConfig> {
    let short = short_model(model_id);
    config.models.iter().find(|entry| entry.name() == short)
}

/// 提取条目中的 chat 配置引用（非 Chat 条目返回 `None`）。
fn chat_config_of(entry: Option<&ModelEntryConfig>) -> Option<&ChatModelConfig> {
    match entry {
        Some(ModelEntryConfig::Chat { config, .. }) => Some(config),
        _ => None,
    }
}

/// 将思考档位映射为 Anthropic `thinking.budget_tokens`；非法档位返回 `InvalidRequest`。
fn thinking_budget_for_effort(effort: &str) -> Result<Option<u32>, ModelError> {
    match effort {
        "" | "none" => Ok(None),
        "low" => Ok(Some(2048)),
        "medium" => Ok(Some(8192)),
        "high" => Ok(Some(16384)),
        other => Err(ModelError::InvalidRequest(format!(
            "无效的 reasoning_effort 档位: {other}（允许 none/low/medium/high）"
        ))),
    }
}

/// 将单条思考块序列化为 Anthropic `content` 数组项；`Unknown` 返回 `None` 自动跳过。
fn serialize_thinking_block(block: &ModelThinkingBlock) -> Option<Value> {
    match block {
        ModelThinkingBlock::Thinking {
            thinking,
            signature,
        } => Some(json!({
            "type": "thinking",
            "thinking": thinking,
            "signature": signature,
        })),
        ModelThinkingBlock::Redacted { data } => Some(json!({
            "type": "redacted_thinking",
            "data": data,
        })),
        ModelThinkingBlock::Unknown => None,
    }
}

/// 解析工具调用参数文本为 JSON 对象；非对象或非法 JSON 时回退空对象 `{}` 以满足 Anthropic schema。
fn parse_tool_input_object(arguments: &str) -> Value {
    match serde_json::from_str::<Value>(arguments) {
        Ok(val @ Value::Object(_)) => val,
        _ => json!({}),
    }
}

/// 将统一消息序列转换为 Anthropic `(system, messages)` 线格式。
///
/// 规则：
/// - 收集全部 `System` 消息内容以 `\n\n` 拼合为顶层 `system`；
/// - 连续多条 `Tool` 消息合并到同一条 `user` 消息的 `tool_result` 内容数组；
/// - `Assistant` 含思考块或工具调用时严格按 `[thinking/redacted_thinking, text?, tool_use...]` 排序。
fn convert_messages(messages: &[ModelChatMessage]) -> (Option<String>, Vec<Value>) {
    let mut system_parts: Vec<&str> = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();

    let flush_tool_results = |pending: &mut Vec<Value>, out: &mut Vec<Value>| {
        if !pending.is_empty() {
            let blocks = std::mem::take(pending);
            out.push(json!({
                "role": "user",
                "content": blocks,
            }));
        }
    };

    for msg in messages {
        match msg.role {
            ModelChatRole::System => {
                if !msg.content.trim().is_empty() {
                    system_parts.push(msg.content.as_str());
                }
            }
            ModelChatRole::Tool => {
                let tool_use_id = msg.tool_call_id.as_deref().unwrap_or_default();
                pending_tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": msg.content,
                }));
            }
            ModelChatRole::User => {
                flush_tool_results(&mut pending_tool_results, &mut out);
                out.push(json!({
                    "role": "user",
                    "content": msg.content,
                }));
            }
            ModelChatRole::Assistant => {
                flush_tool_results(&mut pending_tool_results, &mut out);
                let thinking_values: Vec<Value> = msg
                    .thinking_blocks
                    .iter()
                    .filter_map(serialize_thinking_block)
                    .collect();

                if thinking_values.is_empty() && msg.tool_calls.is_empty() {
                    out.push(json!({
                        "role": "assistant",
                        "content": msg.content,
                    }));
                } else {
                    let mut blocks =
                        Vec::with_capacity(thinking_values.len() + msg.tool_calls.len() + 1);
                    blocks.extend(thinking_values);
                    if !msg.content.is_empty() {
                        blocks.push(json!({
                            "type": "text",
                            "text": msg.content,
                        }));
                    }
                    for call in &msg.tool_calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.name,
                            "input": parse_tool_input_object(&call.arguments),
                        }));
                    }
                    out.push(json!({
                        "role": "assistant",
                        "content": blocks,
                    }));
                }
            }
        }
    }
    flush_tool_results(&mut pending_tool_results, &mut out);

    let system = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };
    (system, out)
}

/// 将统一工具定义列表映射为 Anthropic `tools` 数组。
fn convert_tools(tools: &[ModelTool]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            let input_schema = if tool.parameters.is_object() {
                tool.parameters.clone()
            } else {
                json!({ "type": "object", "properties": {} })
            };
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": input_schema,
            })
        })
        .collect()
}

/// 构造 Anthropic `/v1/messages` JSON 请求体（校验能力、处理 `thinking` 与 `max_tokens` 约束）。
///
/// 参数：`req` - 统一对话请求；`entry` - 命中的模型条目配置；`stream` - 是否开启 SSE 流式输出。
/// 返回：符合 Anthropic Messages 规范的 JSON 对象；能力缺失或档位非法返回 `ModelError::InvalidRequest`。
fn build_messages_payload(
    req: &ModelChatRequest,
    entry: Option<&ModelEntryConfig>,
    stream: bool,
) -> Result<Value, ModelError> {
    let chat_cfg = chat_config_of(entry);

    if !req.tools.is_empty() {
        if let Some(cfg) = chat_cfg {
            if !cfg.capabilities.contains(&ChatCapability::Tools) {
                return Err(ModelError::InvalidRequest(
                    "模型未声明支持 tools 能力".to_string(),
                ));
            }
        }
    }

    let effective_effort = req
        .reasoning_effort
        .as_deref()
        .or_else(|| chat_cfg.map(|c| c.reasoning_effort.as_str()))
        .unwrap_or("none");
    let mut thinking_budget = thinking_budget_for_effort(effective_effort)?;

    if thinking_budget.is_some() {
        if let Some(cfg) = chat_cfg {
            if !cfg.capabilities.contains(&ChatCapability::Reasoning) {
                return Err(ModelError::InvalidRequest(
                    "模型未声明支持 reasoning 能力".to_string(),
                ));
            }
        }
        // 若历史助手消息含 tool_use 但缺少有效 thinking_blocks（如跨模型续聊），
        // Anthropic 服务端会返回 HTTP 400；此处自动跳过 thinking 保证对话可继续。
        let has_unthought_tool_turn = req.messages.iter().any(|msg| {
            msg.role == ModelChatRole::Assistant
                && !msg.tool_calls.is_empty()
                && !msg
                    .thinking_blocks
                    .iter()
                    .any(|b| !matches!(b, ModelThinkingBlock::Unknown))
        });
        if has_unthought_tool_turn {
            tracing::debug!(
                model_id = %req.model_id,
                "历史工具调用轮次缺少 thinking_blocks，自动跳过 Anthropic thinking 参数以避免 400"
            );
            thinking_budget = None;
        }
    }

    let mut max_tokens = req
        .max_tokens
        .or_else(|| chat_cfg.and_then(|c| c.max_tokens))
        .unwrap_or(DEFAULT_MAX_TOKENS);
    if let Some(budget) = thinking_budget {
        if max_tokens <= budget {
            max_tokens = budget.saturating_add(DEFAULT_MAX_TOKENS);
        }
    }

    let (system, messages) = convert_messages(&req.messages);
    let mut body = Map::new();
    body.insert("model".into(), json!(short_model(&req.model_id)));
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("messages".into(), Value::Array(messages));
    if stream {
        body.insert("stream".into(), json!(true));
    }
    if let Some(sys) = system {
        body.insert("system".into(), json!(sys));
    }
    if !req.tools.is_empty() {
        body.insert("tools".into(), Value::Array(convert_tools(&req.tools)));
    }

    if let Some(budget) = thinking_budget {
        body.insert(
            "thinking".into(),
            json!({
                "type": "enabled",
                "budget_tokens": budget,
            }),
        );
    } else {
        let temperature = req
            .temperature
            .map(f64::from)
            .or_else(|| chat_cfg.and_then(|c| c.temperature));
        if let Some(temp) = temperature {
            body.insert("temperature".into(), json!(temp));
        }
        if let Some(top_p) = chat_cfg.and_then(|c| c.top_p) {
            body.insert("top_p".into(), json!(top_p));
        }
    }

    Ok(Value::Object(body))
}

/// 解析 Anthropic 非流式 `/v1/messages` 响应 JSON 为统一 `ModelChatResponse`。
fn parse_chat_response(model_id: String, body: &Value) -> Result<ModelChatResponse, ModelError> {
    let mut content = String::new();
    let mut thinking_blocks = Vec::new();
    let mut tool_calls = Vec::new();

    if let Some(blocks) = body.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        content.push_str(text);
                    }
                }
                Some("thinking") => {
                    thinking_blocks.push(ModelThinkingBlock::Thinking {
                        thinking: block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        signature: block
                            .get("signature")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                }
                Some("redacted_thinking") => {
                    thinking_blocks.push(ModelThinkingBlock::Redacted {
                        data: block
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                }
                Some("tool_use") => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let arguments = block
                        .get("input")
                        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string()))
                        .unwrap_or_else(|| "{}".to_string());
                    tool_calls.push(ModelToolCall {
                        id,
                        name,
                        arguments,
                    });
                }
                _ => {}
            }
        }
    }

    let finish_reason = body
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    let usage = body.get("usage").map(|u| {
        let input_tokens = u
            .get("input_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let output_tokens = u
            .get("output_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        ModelTokenUsage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens.saturating_add(output_tokens),
        }
    });

    Ok(ModelChatResponse {
        model_id,
        content,
        finish_reason,
        usage,
        tool_calls,
        thinking_blocks,
    })
}

/// 从 Anthropic 非 2xx 响应体中提取可读错误摘要。
fn extract_anthropic_error_message(status: u16, body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
        {
            return format!("Anthropic HTTP {status}: {msg}");
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        format!("Anthropic HTTP {status}")
    } else {
        format!("Anthropic HTTP {status}: {trimmed}")
    }
}

/// SSE 流中按 `content_block` 索引维护的聚合状态。
enum SseBlockState {
    Thinking {
        thinking: String,
        signature: String,
    },
    Redacted {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        arguments: String,
    },
}

/// 在原始字节缓冲中定位最早出现的 SSE 事件分隔符（`\n\n` 或 `\r\n\r\n`）。
///
/// 返回：`(事件体结束偏移, 分隔符字节长度)`；缓冲中尚无完整事件返回 `None`。
fn find_sse_event_delimiter(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < buf.len() {
        if i + 1 < buf.len() && buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some((i, 2));
        }
        if i + 3 < buf.len()
            && buf[i] == b'\r'
            && buf[i + 1] == b'\n'
            && buf[i + 2] == b'\r'
            && buf[i + 3] == b'\n'
        {
            return Some((i, 4));
        }
        i += 1;
    }
    None
}

/// 从单个完整 SSE 事件文本中提取拼接后的 `data:` JSON 载荷。
fn extract_sse_data(event_text: &str) -> Option<String> {
    let mut data_lines: Vec<&str> = Vec::new();
    for raw_line in event_text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data_lines.is_empty() {
        None
    } else {
        Some(data_lines.join("\n"))
    }
}

/// 增量解析 Anthropic SSE 字节流并经 `tx` 顺序推送 `ModelStreamChunk`。
///
/// 采用原始字节缓冲直至遇到 `\n\n` / `\r\n\r\n` 事件分隔符后再做 UTF-8 解码，
/// 彻底避免 TCP 分片切断多字节中文 UTF-8 字符或 JSON 行导致乱码或解析失败。
async fn forward_anthropic_sse<S, B, E>(
    mut stream: S,
    tx: &mpsc::Sender<ModelStreamChunk>,
) -> Result<(), ModelError>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut blocks: BTreeMap<usize, SseBlockState> = BTreeMap::new();
    let mut finish_reason: Option<String> = None;
    let mut emitted_done = false;

    let process_event = |event_bytes: &[u8],
                         blocks: &mut BTreeMap<usize, SseBlockState>,
                         finish_reason: &mut Option<String>|
     -> Result<(Option<String>, bool), ModelError> {
        let event_text = std::str::from_utf8(event_bytes)
            .map_err(|e| ModelError::Transport(format!("SSE 事件包含非法 UTF-8 字节: {e}")))?;
        let Some(data) = extract_sse_data(event_text) else {
            return Ok((None, false));
        };
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok((None, false));
        }
        let payload: Value = serde_json::from_str(trimmed)
            .map_err(|e| ModelError::Transport(format!("解析 Anthropic SSE JSON 失败: {e}")))?;

        match payload.get("type").and_then(Value::as_str) {
            Some("content_block_start") => {
                let index = payload
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                if let Some(cb) = payload.get("content_block") {
                    match cb.get("type").and_then(Value::as_str) {
                        Some("thinking") => {
                            blocks.insert(
                                index,
                                SseBlockState::Thinking {
                                    thinking: cb
                                        .get("thinking")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    signature: cb
                                        .get("signature")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                },
                            );
                        }
                        Some("redacted_thinking") => {
                            blocks.insert(
                                index,
                                SseBlockState::Redacted {
                                    data: cb
                                        .get("data")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                },
                            );
                        }
                        Some("tool_use") => {
                            blocks.insert(
                                index,
                                SseBlockState::ToolUse {
                                    id: cb
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    name: cb
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    arguments: String::new(),
                                },
                            );
                        }
                        Some("text") => {
                            if let Some(text) = cb.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    return Ok((Some(text.to_string()), false));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Ok((None, false))
            }
            Some("content_block_delta") => {
                let index = payload
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                if let Some(delta) = payload.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    return Ok((Some(text.to_string()), false));
                                }
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(part) = delta.get("thinking").and_then(Value::as_str) {
                                if let Some(SseBlockState::Thinking { thinking, .. }) =
                                    blocks.get_mut(&index)
                                {
                                    thinking.push_str(part);
                                }
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                                if let Some(SseBlockState::Thinking { signature, .. }) =
                                    blocks.get_mut(&index)
                                {
                                    signature.push_str(sig);
                                }
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(part) = delta.get("partial_json").and_then(Value::as_str) {
                                if let Some(SseBlockState::ToolUse { arguments, .. }) =
                                    blocks.get_mut(&index)
                                {
                                    arguments.push_str(part);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Ok((None, false))
            }
            Some("message_delta") => {
                if let Some(reason) = payload
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    *finish_reason = Some(reason.to_string());
                }
                Ok((None, false))
            }
            Some("message_stop") => Ok((None, true)),
            Some("error") => {
                let msg = payload
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic SSE error")
                    .to_string();
                Err(ModelError::Transport(msg))
            }
            _ => Ok((None, false)),
        }
    };

    let emit_terminal = |blocks: BTreeMap<usize, SseBlockState>,
                         finish_reason: Option<String>|
     -> Vec<ModelStreamChunk> {
        let mut thinking_blocks = Vec::new();
        let mut tool_calls = Vec::new();
        for state in blocks.into_values() {
            match state {
                SseBlockState::Thinking {
                    thinking,
                    signature,
                } => thinking_blocks.push(ModelThinkingBlock::Thinking {
                    thinking,
                    signature,
                }),
                SseBlockState::Redacted { data } => {
                    thinking_blocks.push(ModelThinkingBlock::Redacted { data });
                }
                SseBlockState::ToolUse {
                    id,
                    name,
                    arguments,
                } => {
                    let normalized_args = if arguments.trim().is_empty() {
                        "{}".to_string()
                    } else {
                        arguments
                    };
                    tool_calls.push(ModelToolCall {
                        id,
                        name,
                        arguments: normalized_args,
                    });
                }
            }
        }
        let mut out = Vec::with_capacity(3);
        if !thinking_blocks.is_empty() {
            out.push(ModelStreamChunk::ThinkingBlocks(thinking_blocks));
        }
        if !tool_calls.is_empty() {
            out.push(ModelStreamChunk::ToolCalls(tool_calls));
        }
        out.push(ModelStreamChunk::Done { finish_reason });
        out
    };

    while let Some(item) = stream.next().await {
        let chunk = match item {
            Ok(bytes) => bytes,
            Err(e) => {
                let msg = e.to_string();
                let _ = tx.send(ModelStreamChunk::Error(msg.clone())).await;
                return Err(ModelError::Transport(msg));
            }
        };
        raw_buf.extend_from_slice(chunk.as_ref());

        while let Some((end, delim_len)) = find_sse_event_delimiter(&raw_buf) {
            let event_bytes: Vec<u8> = raw_buf.drain(..end).collect();
            raw_buf.drain(..delim_len);
            match process_event(&event_bytes, &mut blocks, &mut finish_reason) {
                Ok((maybe_delta, is_stop)) => {
                    if let Some(delta) = maybe_delta {
                        if tx.send(ModelStreamChunk::Delta(delta)).await.is_err() {
                            return Err(ModelError::Transport("下游流接收端已关闭".to_string()));
                        }
                    }
                    if is_stop {
                        for terminal_chunk in
                            emit_terminal(std::mem::take(&mut blocks), finish_reason.take())
                        {
                            if tx.send(terminal_chunk).await.is_err() {
                                return Err(ModelError::Transport(
                                    "下游流接收端已关闭".to_string(),
                                ));
                            }
                        }
                        emitted_done = true;
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(ModelStreamChunk::Error(err.to_string())).await;
                    return Err(err);
                }
            }
        }
        if emitted_done {
            break;
        }
    }

    if !emitted_done {
        if !raw_buf.is_empty() {
            if let Ok((Some(delta), _)) = process_event(&raw_buf, &mut blocks, &mut finish_reason) {
                if tx.send(ModelStreamChunk::Delta(delta)).await.is_err() {
                    return Err(ModelError::Transport("下游流接收端已关闭".to_string()));
                }
            }
        }
        for terminal_chunk in emit_terminal(blocks, finish_reason) {
            if tx.send(terminal_chunk).await.is_err() {
                return Err(ModelError::Transport("下游流接收端已关闭".to_string()));
            }
        }
    }

    Ok(())
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    fn provider_id(&self) -> String {
        self.config.id.clone()
    }

    fn cache_namespace(&self) -> String {
        format!(
            "{}:{}",
            self.config.id,
            self.config.base_url.trim().trim_end_matches('/')
        )
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ModelError> {
        Ok(list_configured_models(&self.config))
    }

    async fn chat(&self, req: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
        let entry = entry_for(&self.config, &req.model_id);
        let payload = build_messages_payload(&req, entry, false)?;
        let url = self.messages_url()?;
        let client = self.http_client()?;
        let request = apply_anthropic_auth(
            client.post(url).header("content-type", "application/json"),
            &self.config.api_key,
            self.config.anthropic_auth,
        )
        .map_err(ModelError::InvalidRequest)?
        .json(&payload);

        let response = tokio::time::timeout(MODEL_CALL_TIMEOUT, request.send())
            .await
            .map_err(|_| ModelError::Transport("模型调用超时".to_string()))?
            .map_err(|e| ModelError::Transport(e.to_string()))?;

        let status = response.status();
        let body_text = tokio::time::timeout(MODEL_CALL_TIMEOUT, response.text())
            .await
            .map_err(|_| ModelError::Transport("模型响应读取超时".to_string()))?
            .map_err(|e| ModelError::Transport(e.to_string()))?;

        if !status.is_success() {
            return Err(ModelError::Transport(extract_anthropic_error_message(
                status.as_u16(),
                &body_text,
            )));
        }

        let body_json: Value = serde_json::from_str(&body_text)
            .map_err(|e| ModelError::Transport(format!("解析 Anthropic 响应 JSON 失败: {e}")))?;
        parse_chat_response(req.model_id, &body_json)
    }

    async fn stream_chat(
        &self,
        req: ModelChatRequest,
        tx: mpsc::Sender<ModelStreamChunk>,
    ) -> Result<(), ModelError> {
        let entry = entry_for(&self.config, &req.model_id);
        let payload = build_messages_payload(&req, entry, true)?;
        let url = self.messages_url()?;
        let client = self.http_client()?;
        let request = apply_anthropic_auth(
            client.post(url).header("content-type", "application/json"),
            &self.config.api_key,
            self.config.anthropic_auth,
        )
        .map_err(ModelError::InvalidRequest)?
        .json(&payload);

        let response = tokio::time::timeout(MODEL_CALL_TIMEOUT, request.send())
            .await
            .map_err(|_| ModelError::Transport("模型调用超时".to_string()))?
            .map_err(|e| ModelError::Transport(e.to_string()))?;

        let status = response.status();
        if !status.is_success() {
            let body_text = response.text().await.unwrap_or_default();
            let err_msg = extract_anthropic_error_message(status.as_u16(), &body_text);
            let _ = tx.send(ModelStreamChunk::Error(err_msg.clone())).await;
            return Err(ModelError::Transport(err_msg));
        }

        forward_anthropic_sse(response.bytes_stream(), &tx).await
    }

    async fn embedding(
        &self,
        _req: ModelEmbeddingRequest,
    ) -> Result<ModelEmbeddingResponse, ModelError> {
        Err(ModelError::NotSupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::settings::ProviderProtocol;
    use axum::body::Body;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::Response;
    use axum::routing::post;
    use axum::{Json, Router};
    use hare_plugin_api::services::model::SemanticTask;
    use std::sync::{Arc, Mutex};

    /// 验证系统提示、工具定义、连续工具结果合并、思考块排序、thinking/max_tokens 约束与互斥鉴权头。
    #[tokio::test]
    async fn anthropic_chat_maps_system_tools_adjacent_tool_results_and_exclusive_auth_headers() {
        let captured_headers = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>, Option<String>)>::new()));
        let captured_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));

        let app = Router::new().route(
            "/v1/messages",
            post({
                let captured_headers = Arc::clone(&captured_headers);
                let captured_bodies = Arc::clone(&captured_bodies);
                move |headers: HeaderMap, Json(body): Json<Value>| {
                    let captured_headers = Arc::clone(&captured_headers);
                    let captured_bodies = Arc::clone(&captured_bodies);
                    async move {
                        let x_api = headers
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let auth = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let ver = headers
                            .get("anthropic-version")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        captured_headers.lock().unwrap().push((x_api, auth, ver));
                        captured_bodies.lock().unwrap().push(body);
                        (
                            StatusCode::OK,
                            Json(json!({
                                "id": "msg_1",
                                "type": "message",
                                "role": "assistant",
                                "stop_reason": "end_turn",
                                "content": [
                                    { "type": "thinking", "thinking": "step A", "signature": "sig-1" },
                                    { "type": "redacted_thinking", "data": "cipher" },
                                    { "type": "text", "text": "完成解答" }
                                ],
                                "usage": { "input_tokens": 12, "output_tokens": 34 }
                            })),
                        )
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::select! {
            res = axum::serve(listener, app) => {
                panic!("mock Anthropic server exited early: {res:?}");
            }
            _ = async {
                // 1) XApiKey 模式 + 不带 /v1 的 base_url + 开启 medium thinking + 完整 thinking_blocks 回传 + 连续 2 条 Tool
                let provider_xkey = AnthropicProvider::new(ProviderConfig {
                    id: "anthropic".into(),
                    name: "Anthropic".into(),
                    protocol: ProviderProtocol::Anthropic,
                    base_url: format!("http://{addr}"),
                    api_key: "sk-ant-123".into(),
                    anthropic_auth: AnthropicAuthMode::XApiKey,
                    models: vec![ModelEntryConfig::Chat {
                        name: "claude-sonnet-5-5".into(),
                        display_name: String::new(),
                        enabled: true,
                        config: ChatModelConfig {
                            temperature: Some(0.5),
                            top_p: Some(0.9),
                            max_tokens: Some(1024),
                            ..Default::default()
                        },
                    }],
                    ..Default::default()
                });

                let resp = provider_xkey
                    .chat(ModelChatRequest {
                        model_id: "anthropic/claude-sonnet-5-5".into(),
                        messages: vec![
                            ModelChatMessage::text(ModelChatRole::System, "sys-1"),
                            ModelChatMessage::text(ModelChatRole::System, "sys-2"),
                            ModelChatMessage::text(ModelChatRole::User, "检查配置"),
                            ModelChatMessage {
                                role: ModelChatRole::Assistant,
                                content: "先调用两个工具".into(),
                                tool_calls: vec![
                                    ModelToolCall {
                                        id: "tu_1".into(),
                                        name: "get_settings".into(),
                                        arguments: r#"{"id":"a"}"#.into(),
                                    },
                                    ModelToolCall {
                                        id: "tu_2".into(),
                                        name: "get_settings".into(),
                                        arguments: r#"{"id":"b"}"#.into(),
                                    },
                                ],
                                tool_call_id: None,
                                thinking_blocks: vec![
                                    ModelThinkingBlock::Thinking {
                                        thinking: "prev thought".into(),
                                        signature: "prev-sig".into(),
                                    },
                                    ModelThinkingBlock::Redacted { data: "red".into() },
                                    ModelThinkingBlock::Unknown,
                                ],
                            },
                            ModelChatMessage {
                                role: ModelChatRole::Tool,
                                content: "res-a".into(),
                                tool_calls: Vec::new(),
                                tool_call_id: Some("tu_1".into()),
                                thinking_blocks: Vec::new(),
                            },
                            ModelChatMessage {
                                role: ModelChatRole::Tool,
                                content: "res-b".into(),
                                tool_calls: Vec::new(),
                                tool_call_id: Some("tu_2".into()),
                                thinking_blocks: Vec::new(),
                            },
                        ],
                        temperature: Some(0.7),
                        max_tokens: None,
                        reasoning_effort: Some("medium".into()),
                        tools: vec![ModelTool {
                            name: "get_settings".into(),
                            description: "读取配置".into(),
                            parameters: json!({"type": "object", "properties": {"id": {"type": "string"}}}),
                        }],
                    })
                    .await
                    .unwrap();

                assert_eq!(resp.content, "完成解答");
                assert_eq!(resp.finish_reason.as_deref(), Some("end_turn"));
                assert_eq!(resp.thinking_blocks.len(), 2);
                assert_eq!(resp.usage.as_ref().unwrap().total_tokens, 46);

                // 2) Bearer 模式 + 已带 /v1 的 base_url + 历史 tool_use 缺少 thinking_blocks 自动跳过 thinking
                let provider_bearer = AnthropicProvider::new(ProviderConfig {
                    id: "opencode".into(),
                    name: "OpenCode".into(),
                    protocol: ProviderProtocol::Anthropic,
                    base_url: format!("http://{addr}/v1/"),
                    api_key: "oc_sk_bearer".into(),
                    anthropic_auth: AnthropicAuthMode::Bearer,
                    models: vec![ModelEntryConfig::chat("claude-sonnet-5-5")],
                    ..Default::default()
                });
                provider_bearer
                    .chat(ModelChatRequest {
                        model_id: "opencode/claude-sonnet-5-5".into(),
                        messages: vec![
                            ModelChatMessage::text(ModelChatRole::User, "hi"),
                            ModelChatMessage {
                                role: ModelChatRole::Assistant,
                                content: String::new(),
                                tool_calls: vec![ModelToolCall {
                                    id: "tu_old".into(),
                                    name: "lookup".into(),
                                    arguments: "{}".into(),
                                }],
                                tool_call_id: None,
                                thinking_blocks: Vec::new(),
                            },
                            ModelChatMessage {
                                role: ModelChatRole::Tool,
                                content: "ok".into(),
                                tool_calls: Vec::new(),
                                tool_call_id: Some("tu_old".into()),
                                thinking_blocks: Vec::new(),
                            },
                        ],
                        temperature: Some(0.3),
                        max_tokens: Some(512),
                        reasoning_effort: Some("high".into()),
                        tools: Vec::new(),
                    })
                    .await
                    .unwrap();

                let hdrs = captured_headers.lock().unwrap().clone();
                assert_eq!(hdrs.len(), 2);
                assert_eq!(hdrs[0].0.as_deref(), Some("sk-ant-123"));
                assert_eq!(hdrs[0].1, None, "XApiKey 模式严禁发送 Authorization 头");
                assert_eq!(hdrs[0].2.as_deref(), Some(ANTHROPIC_API_VERSION));

                assert_eq!(hdrs[1].0, None, "Bearer 模式严禁发送 x-api-key 头");
                assert_eq!(hdrs[1].1.as_deref(), Some("Bearer oc_sk_bearer"));
                assert_eq!(hdrs[1].2.as_deref(), Some(ANTHROPIC_API_VERSION));

                let bodies = captured_bodies.lock().unwrap().clone();
                let b0 = &bodies[0];
                assert_eq!(b0["system"], "sys-1\n\nsys-2");
                assert_eq!(b0["thinking"]["type"], "enabled");
                assert_eq!(b0["thinking"]["budget_tokens"], 8192);
                assert!(b0["max_tokens"].as_u64().unwrap() > 8192);
                assert!(b0.get("temperature").is_none(), "启用 thinking 时不得发 temperature");
                assert!(b0.get("top_p").is_none(), "启用 thinking 时不得发 top_p");
                // Assistant content 数组严格按 [thinking, redacted_thinking, text, tool_use...] 排序
                let assist_content = b0["messages"][1]["content"].as_array().unwrap();
                assert_eq!(assist_content.len(), 5);
                assert_eq!(assist_content[0]["type"], "thinking");
                assert_eq!(assist_content[0]["signature"], "prev-sig");
                assert_eq!(assist_content[1]["type"], "redacted_thinking");
                assert_eq!(assist_content[2]["type"], "text");
                assert_eq!(assist_content[3]["type"], "tool_use");
                assert_eq!(assist_content[4]["type"], "tool_use");
                // 连续 2 条 Tool 合并到 1 条 user 消息
                assert_eq!(b0["messages"].as_array().unwrap().len(), 3);
                assert_eq!(b0["messages"][2]["role"], "user");
                let tool_results = b0["messages"][2]["content"].as_array().unwrap();
                assert_eq!(tool_results.len(), 2);
                assert_eq!(tool_results[0]["tool_use_id"], "tu_1");
                assert_eq!(tool_results[1]["tool_use_id"], "tu_2");

                // 第二次请求跳过 thinking，保留 temperature
                let b1 = &bodies[1];
                assert!(b1.get("thinking").is_none());
                assert!(b1.get("temperature").is_some());
                assert_eq!(b1["max_tokens"], 512);
            } => {}
        }
    }

    /// Review Focus #1：刻意在中文多字节 UTF-8 字符和 JSON 行中间拆分 HTTP chunk，
    /// 验证流式解析无乱码，完整累计 `thinking_delta` + `signature_delta` + `redacted_thinking` + `tool_use` + `Done`。
    #[tokio::test]
    async fn anthropic_sse_handles_split_utf8_and_tool_thinking_roundtrip() {
        let sse_payload = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"先分析中文\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-part1-\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"part2\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"enc-xyz\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"你好世界\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_wiki\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"id\\\":\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"Home\\\"}\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );

        let app = Router::new().route(
            "/v1/messages",
            post(move || async move {
                // 按 5 字节固定步长切分，必然在多字节中文 UTF-8 字符与 JSON 行中间断开
                let chunks: Vec<Result<Vec<u8>, std::io::Error>> = sse_payload
                    .as_bytes()
                    .chunks(5)
                    .map(|slice| Ok(slice.to_vec()))
                    .collect();
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(futures_util::stream::iter(chunks)))
                    .unwrap()
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::select! {
            res = axum::serve(listener, app) => {
                panic!("mock Anthropic SSE server exited early: {res:?}");
            }
            _ = async {
                let provider = AnthropicProvider::new(ProviderConfig {
                    id: "anthropic".into(),
                    name: "Anthropic".into(),
                    protocol: ProviderProtocol::Anthropic,
                    base_url: format!("http://{addr}"),
                    api_key: "sk-ant-sse".into(),
                    models: vec![ModelEntryConfig::chat("claude-sonnet-5-5")],
                    ..Default::default()
                });
                let (tx, mut rx) = mpsc::channel(16);
                provider
                    .stream_chat(
                        ModelChatRequest {
                            model_id: "anthropic/claude-sonnet-5-5".into(),
                            messages: vec![ModelChatMessage::text(ModelChatRole::User, "hello")],
                            temperature: None,
                            max_tokens: None,
                            reasoning_effort: Some("low".into()),
                            tools: Vec::new(),
                        },
                        tx,
                    )
                    .await
                    .unwrap();

                let mut received = Vec::new();
                while let Some(chunk) = rx.recv().await {
                    received.push(chunk);
                }
                assert_eq!(received.len(), 4);
                assert!(matches!(&received[0], ModelStreamChunk::Delta(t) if t == "你好世界"));
                match &received[1] {
                    ModelStreamChunk::ThinkingBlocks(blocks) => {
                        assert_eq!(blocks.len(), 2);
                        assert_eq!(
                            blocks[0],
                            ModelThinkingBlock::Thinking {
                                thinking: "先分析中文".into(),
                                signature: "sig-part1-part2".into(),
                            }
                        );
                        assert_eq!(
                            blocks[1],
                            ModelThinkingBlock::Redacted {
                                data: "enc-xyz".into(),
                            }
                        );
                    }
                    other => panic!("第 2 片应为 ThinkingBlocks，实际: {other:?}"),
                }
                match &received[2] {
                    ModelStreamChunk::ToolCalls(calls) => {
                        assert_eq!(calls.len(), 1);
                        assert_eq!(calls[0].id, "toolu_1");
                        assert_eq!(calls[0].name, "read_wiki");
                        assert_eq!(calls[0].arguments, r#"{"id":"Home"}"#);
                    }
                    other => panic!("第 3 片应为 ToolCalls，实际: {other:?}"),
                }
                assert!(matches!(
                    &received[3],
                    ModelStreamChunk::Done {
                        finish_reason: Some(r)
                    } if r == "tool_use"
                ));
            } => {}
        }
    }

    /// Anthropic 提供方不支持向量化，直接返回 `ModelError::NotSupported`。
    #[tokio::test]
    async fn anthropic_embedding_returns_not_supported() {
        let provider = AnthropicProvider::new(ProviderConfig {
            id: "anthropic".into(),
            protocol: ProviderProtocol::Anthropic,
            base_url: "https://api.anthropic.com".into(),
            ..Default::default()
        });
        let err = provider
            .embedding(ModelEmbeddingRequest {
                model_id: "anthropic/claude-sonnet-5-5".into(),
                input: vec!["hello".into()],
                template_args: None,
                task_type: SemanticTask::PlainText,
                dimensions: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, ModelError::NotSupported));
    }
}
