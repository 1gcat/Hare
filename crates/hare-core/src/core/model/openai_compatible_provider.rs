//! 内置 OpenAI 兼容模型提供方：经 async-openai 调用任何 OpenAI 协议服务
//! （OpenAI / DeepSeek / Ollama /v1 等）。文本与向量模型清单由配置声明。

use super::compose::{compose_embedding_texts, require_embedding_capability};
use super::discovery::validate_bearer_api_key;
use super::settings::{ChatModelConfig, ModelEntryConfig, ProviderConfig};
use super::{
    MODEL_CONNECT_TIMEOUT, MODEL_HTTP_USER_AGENT, OPENCODE_SESSION_HEADER,
    STREAM_CHUNK_IDLE_TIMEOUT, list_configured_models, resolve_opencode_session_header,
};
use async_openai::Client;
use async_openai::config::OpenAIConfig;
use async_openai::types::chat::{
    ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls,
    ChatCompletionRequestAssistantMessageArgs, ChatCompletionRequestAssistantMessageContent,
    ChatCompletionRequestMessage, ChatCompletionRequestSystemMessageArgs,
    ChatCompletionRequestSystemMessageContent, ChatCompletionRequestToolMessageArgs,
    ChatCompletionRequestToolMessageContent, ChatCompletionRequestUserMessageArgs,
    ChatCompletionRequestUserMessageContent, ChatCompletionTool, ChatCompletionTools,
    CreateChatCompletionRequestArgs, FinishReason, FunctionCall, FunctionObject, ReasoningEffort,
};
use async_openai::types::embeddings::{CreateEmbeddingRequestArgs, EmbeddingInput};
use async_trait::async_trait;
use futures_util::StreamExt;
use hare_plugin_api::services::model::{
    ChatCapability, EmbeddingCapability, ModelChatMessage, ModelChatRequest, ModelChatResponse,
    ModelChatRole, ModelEmbeddingRequest, ModelEmbeddingResponse, ModelError, ModelInfo,
    ModelProvider, ModelStreamChunk, ModelToolCall,
};
use std::collections::BTreeMap;
use std::pin::pin;
use tokio::sync::mpsc;

/// 截取 `model_id` 的提供方内部模型名部分（去掉首个 `{provider}/` 前缀，保留后续内嵌 `/`）。
///
/// 参数：`model_id` - 全局模型标识（如 `"openrouter/anthropic/claude-3.5-sonnet"`）。
/// 返回：首个 `/` 之后的完整模型名；无 `/` 时原样返回。
fn short_model(model_id: &str) -> &str {
    model_id.split_once('/').map(|(_, m)| m).unwrap_or(model_id)
}

/// 按模型名查找已启用的配置条目。
///
/// 参数：`config` - 提供商实例配置；`model_id` - 全局模型标识。
/// 返回：匹配且处于启用状态的条目引用；未配置或已禁用返回 `None`。
fn entry_for<'a>(config: &'a ProviderConfig, model_id: &str) -> Option<&'a ModelEntryConfig> {
    let name = short_model(model_id);
    config
        .models
        .iter()
        .find(|entry| entry.enabled() && entry.name() == name)
}

/// 提取 chat 配置，缺少 chat 条目时返回 None。
fn chat_config(entry: Option<&ModelEntryConfig>) -> Option<&ChatModelConfig> {
    match entry {
        Some(ModelEntryConfig::Chat { config, .. }) => Some(config),
        _ => None,
    }
}

/// 校验 reasoning 参数与模型声明能力一致。
fn ensure_reasoning_supported(
    entry: Option<&ModelEntryConfig>,
    reasoning_effort: &str,
) -> Result<(), ModelError> {
    if reasoning_effort != "none"
        && let Some(config) = chat_config(entry)
        && !config.capabilities.contains(&ChatCapability::Reasoning)
    {
        return Err(ModelError::InvalidRequest(
            "模型未声明支持 reasoning 能力".to_string(),
        ));
    }
    Ok(())
}

/// 解析 chat 请求的最终可选参数：请求显式值优先，未设置时读取模型条目配置（均为 `None` 时不下发）。
///
/// 参数：`req` - 对话请求；`entry` - 命中的模型条目配置（可选）。
/// 返回：`(temperature, max_tokens, top_p, reasoning_effort)` 四元组。
fn effective_chat_params(
    req: &ModelChatRequest,
    entry: Option<&ModelEntryConfig>,
) -> (Option<f32>, Option<u32>, Option<f32>, String) {
    let defaults = chat_config(entry).cloned().unwrap_or_default();
    (
        req.temperature
            .or_else(|| defaults.temperature.map(|v| v as f32)),
        req.max_tokens.or(defaults.max_tokens),
        defaults.top_p.map(|v| v as f32),
        req.reasoning_effort
            .clone()
            .unwrap_or(defaults.reasoning_effort),
    )
}

/// 将模型与请求的 chat 参数写入 OpenAI 请求构造器（仅下发非 `None` 采样参数，`"none"` 档位不下发 `reasoning_effort`）。
///
/// 参数：`args` - OpenAI 请求构造器；`req` - 对话请求；`entry` - 模型配置条目。
/// 返回：校验并写入成功返回 `Ok(())`；能力不匹配或档位非法返回 `ModelError::InvalidRequest`。
fn apply_chat_params(
    args: &mut CreateChatCompletionRequestArgs,
    req: &ModelChatRequest,
    entry: Option<&ModelEntryConfig>,
) -> Result<(), ModelError> {
    let (temperature, max_tokens, top_p, reasoning_effort) = effective_chat_params(req, entry);
    ensure_reasoning_supported(entry, &reasoning_effort)?;
    if !req.tools.is_empty() {
        if let Some(config) = chat_config(entry)
            && !config.capabilities.contains(&ChatCapability::Tools)
        {
            return Err(ModelError::InvalidRequest(
                "模型未声明支持 tools 能力".to_string(),
            ));
        }
        args.tools(
            req.tools
                .iter()
                .map(|tool| {
                    ChatCompletionTools::Function(ChatCompletionTool {
                        function: FunctionObject {
                            name: tool.name.clone(),
                            description: Some(tool.description.clone()),
                            parameters: Some(tool.parameters.clone()),
                            strict: None,
                        },
                    })
                })
                .collect::<Vec<_>>(),
        );
    }
    if let Some(temperature) = temperature {
        args.temperature(temperature);
    }
    if let Some(max_tokens) = max_tokens {
        args.max_completion_tokens(max_tokens);
    }
    if let Some(top_p) = top_p {
        args.top_p(top_p);
    }
    match reasoning_effort.as_str() {
        "none" => {}
        "low" => {
            args.reasoning_effort(ReasoningEffort::Low);
        }
        "medium" => {
            args.reasoning_effort(ReasoningEffort::Medium);
        }
        "high" => {
            args.reasoning_effort(ReasoningEffort::High);
        }
        other => {
            return Err(ModelError::InvalidRequest(format!(
                "无效的 reasoning_effort: {other}"
            )));
        }
    }
    Ok(())
}

/// 将统一消息转换为 OpenAI 协议消息。
fn to_openai_messages(
    messages: &[ModelChatMessage],
) -> Result<Vec<ChatCompletionRequestMessage>, ModelError> {
    messages
        .iter()
        .map(|m| match m.role {
            ModelChatRole::System => Ok(ChatCompletionRequestMessage::System(
                ChatCompletionRequestSystemMessageArgs::default()
                    .content(ChatCompletionRequestSystemMessageContent::Text(
                        m.content.clone(),
                    ))
                    .build()
                    .map_err(|e| ModelError::InvalidRequest(e.to_string()))?,
            )),
            ModelChatRole::User => Ok(ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessageArgs::default()
                    .content(ChatCompletionRequestUserMessageContent::Text(
                        m.content.clone(),
                    ))
                    .build()
                    .map_err(|e| ModelError::InvalidRequest(e.to_string()))?,
            )),
            ModelChatRole::Assistant => {
                let mut args = ChatCompletionRequestAssistantMessageArgs::default();
                // 带工具调用的助手消息 content 允许为空，此时不下发 content 字段
                if !m.content.is_empty() {
                    args.content(ChatCompletionRequestAssistantMessageContent::Text(
                        m.content.clone(),
                    ));
                }
                if !m.tool_calls.is_empty() {
                    args.tool_calls(
                        m.tool_calls
                            .iter()
                            .map(|call| {
                                ChatCompletionMessageToolCalls::Function(
                                    ChatCompletionMessageToolCall {
                                        id: call.id.clone(),
                                        function: FunctionCall {
                                            name: call.name.clone(),
                                            arguments: call.arguments.clone(),
                                        },
                                    },
                                )
                            })
                            .collect::<Vec<_>>(),
                    );
                }
                Ok(ChatCompletionRequestMessage::Assistant(
                    args.build()
                        .map_err(|e| ModelError::InvalidRequest(e.to_string()))?,
                ))
            }
            ModelChatRole::Tool => Ok(ChatCompletionRequestMessage::Tool(
                ChatCompletionRequestToolMessageArgs::default()
                    .content(ChatCompletionRequestToolMessageContent::Text(
                        m.content.clone(),
                    ))
                    .tool_call_id(m.tool_call_id.clone().unwrap_or_default())
                    .build()
                    .map_err(|e| ModelError::InvalidRequest(e.to_string()))?,
            )),
        })
        .collect()
}

/// OpenAI 流式 `tool_calls` 增量分片聚合器：按 `index` 顺序拼合 `id`、`name` 与 `arguments`。
///
/// 仅限 `openai_compatible_provider` 流式响应消费与单元测试使用。
#[derive(Default)]
struct StreamToolCallAccumulator {
    /// 按 OpenAI 增量索引有序存储的工具调用，确保最终按 `index` 升序产出。
    calls: BTreeMap<u32, ModelToolCall>,
}

impl StreamToolCallAccumulator {
    /// 合并单条流式工具调用增量分片。
    ///
    /// 参数：`index` - 工具调用索引；`id` - 调用 id（非空且不重复时拼接，兼容分片与重复下发）；
    /// `name` - 工具名称分片；`arguments` - JSON 参数文本分片。
    fn push_delta(
        &mut self,
        index: u32,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
    ) {
        let entry = self.calls.entry(index).or_default();
        if let Some(id) = id.filter(|s| !s.is_empty())
            && entry.id != id
        {
            entry.id.push_str(id);
        }
        if let Some(name) = name.filter(|s| !s.is_empty()) {
            entry.name.push_str(name);
        }
        if let Some(arguments) = arguments.filter(|s| !s.is_empty()) {
            entry.arguments.push_str(arguments);
        }
    }

    /// 消费聚合器并按 `index` 升序产出非空工具调用列表。
    fn into_calls(self) -> Vec<ModelToolCall> {
        self.calls
            .into_values()
            .filter(|call| {
                !call.id.is_empty() || !call.name.is_empty() || !call.arguments.is_empty()
            })
            .collect()
    }
}

/// 消费 OpenAI 流式响应并向 `tx` 转发非空文本增量、聚合工具调用及结束信号。
///
/// 参数：`stream` - OpenAI 响应块流；`tx` - 下游分块通道（关闭时立即停止读取并返回错误）。
/// 返回：流正常结束返回 `Ok(())`；上游出错或下游关闭通道返回 `ModelError::Transport`。
async fn forward_openai_stream<S, E>(
    stream: S,
    tx: &mpsc::Sender<ModelStreamChunk>,
) -> Result<(), ModelError>
where
    S: futures_util::Stream<
            Item = Result<async_openai::types::chat::CreateChatCompletionStreamResponse, E>,
        >,
    E: std::fmt::Display,
{
    let mut stream = pin!(stream);
    let mut finish_reason = None;
    let mut tool_acc = StreamToolCallAccumulator::default();
    loop {
        let chunk = match tokio::time::timeout(STREAM_CHUNK_IDLE_TIMEOUT, stream.next()).await {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(_) => {
                let msg = "模型流式响应超时".to_string();
                let _ = tx.send(ModelStreamChunk::Error(msg.clone())).await;
                return Err(ModelError::Transport(msg));
            }
        };
        match chunk {
            Ok(chunk) => {
                if let Some(choice) = chunk.choices.first() {
                    if let Some(delta) = choice.delta.content.as_deref()
                        && !delta.is_empty()
                    {
                        tx.send(ModelStreamChunk::Delta(delta.to_string()))
                            .await
                            .map_err(|_| ModelError::Transport("流通道已关闭".to_string()))?;
                    }
                    if let Some(tool_calls) = &choice.delta.tool_calls {
                        for tc in tool_calls {
                            let (name, arguments) = match &tc.function {
                                Some(func) => (func.name.as_deref(), func.arguments.as_deref()),
                                None => (None, None),
                            };
                            tool_acc.push_delta(tc.index, tc.id.as_deref(), name, arguments);
                        }
                    }
                    finish_reason = choice
                        .finish_reason
                        .map(finish_reason_str)
                        .or(finish_reason);
                }
            }
            Err(e) => {
                let _ = tx.send(ModelStreamChunk::Error(e.to_string())).await;
                return Err(ModelError::Transport(e.to_string()));
            }
        }
    }
    let calls = tool_acc.into_calls();
    if !calls.is_empty() {
        tx.send(ModelStreamChunk::ToolCalls(calls))
            .await
            .map_err(|_| ModelError::Transport("流通道已关闭".to_string()))?;
    }
    let _ = tx.send(ModelStreamChunk::Done { finish_reason }).await;
    Ok(())
}

/// 将 OpenAI 完成原因转换为统一字符串。
fn finish_reason_str(reason: FinishReason) -> String {
    match reason {
        FinishReason::Stop => "stop".to_string(),
        FinishReason::Length => "length".to_string(),
        FinishReason::ToolCalls => "tool_calls".to_string(),
        FinishReason::ContentFilter => "content_filter".to_string(),
        FinishReason::FunctionCall => "function_call".to_string(),
    }
}

/// OpenAI 兼容多实例模型提供方：按 `ProviderConfig` 构建可复用 HTTP 客户端与路由清单。
///
/// 每个实例由唯一 `config.id` 标识（如 `"openai"`、`"deepseek"`、`"openrouter"`），
/// 在 `core::model::ModelManager` 中注册并按 `{id}/` 前缀路由请求。
pub struct OpenAiCompatibleProvider {
    /// 提供商实例完整配置（连接地址、密钥、显示名与模型列表）。
    config: ProviderConfig,
    /// 实例级复用的底层 HTTP 客户端（共享连接池与 TLS 会话，已配置连接超时与单块读超时）。
    http_client: Result<reqwest::Client, String>,
}

impl OpenAiCompatibleProvider {
    /// 使用提供商实例配置创建 OpenAI 兼容提供方，并预先构造复用的底层 HTTP 客户端。
    ///
    /// 参数：`config` - 提供商实例配置。
    /// 返回：构造完成的提供方实例。
    pub fn new(config: ProviderConfig) -> Self {
        crate::ensure_rustls_ring_provider();
        let http_client = reqwest::Client::builder()
            .user_agent(MODEL_HTTP_USER_AGENT)
            .connect_timeout(MODEL_CONNECT_TIMEOUT)
            .read_timeout(STREAM_CHUNK_IDLE_TIMEOUT)
            .build()
            .map_err(|e| format!("创建 OpenAI HTTP 客户端失败: {e}"));
        Self {
            config,
            http_client,
        }
    }

    /// 复用实例 HTTP 客户端组装 OpenAI 兼容客户端：按需注入 `x-opencode-session`，
    /// 并规范化地址与校验 Bearer 密钥合法性。
    ///
    /// 参数：`opencode_session` - 已解析的 OpenCode 会话头值；`None` 时不发送该请求头（非 OpenCode 提供商或 embedding 请求）。
    /// 返回：构建完成的 `Client<OpenAIConfig>`；密钥/请求头非法返回 `InvalidRequest`，底层客户端不可用返回 `Internal`。
    fn client(&self, opencode_session: Option<&str>) -> Result<Client<OpenAIConfig>, ModelError> {
        let base_url = self.config.base_url.trim().trim_end_matches('/');
        let api_key = self.config.api_key.trim();
        validate_bearer_api_key(api_key).map_err(ModelError::InvalidRequest)?;
        let mut config = OpenAIConfig::default()
            .with_api_base(base_url)
            .with_api_key(api_key);
        if let Some(session_id) = opencode_session {
            config = config
                .with_header(OPENCODE_SESSION_HEADER, session_id)
                .map_err(|e| ModelError::InvalidRequest(e.to_string()))?;
        }
        let http_client = self
            .http_client
            .as_ref()
            .map_err(|e| ModelError::Internal(e.clone()))?
            .clone();
        Ok(Client::build(http_client, config))
    }
}

/// 总超时：模型生成/embedding 单次调用上限（reqwest 无默认总超时，
/// 误配 base_url 或服务挂起时会永久阻塞；外层 timeout 兜底）。
const MODEL_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

#[async_trait]
impl ModelProvider for OpenAiCompatibleProvider {
    fn provider_id(&self) -> String {
        self.config.id.clone()
    }
    /// 返回 endpoint 与模型配置组成的 embedding 缓存命名空间。
    fn cache_namespace(&self) -> String {
        // 仅含 provider + base_url：请求参数（模型/文本/任务/维度）已参与 compute_key，
        // 全量 models JSON 掺入会让无关配置改动（如 temperature）清空整个 embedding 缓存。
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
        let mut args = CreateChatCompletionRequestArgs::default();
        args.model(short_model(&req.model_id).to_string())
            .messages(to_openai_messages(&req.messages)?);
        let entry = entry_for(&self.config, &req.model_id);
        apply_chat_params(&mut args, &req, entry)?;
        let build = args
            .build()
            .map_err(|e| ModelError::InvalidRequest(e.to_string()))?;

        let opencode_session =
            resolve_opencode_session_header(&self.config, req.session_id.as_deref())?;
        let client = self.client(opencode_session.as_deref())?;
        let resp = tokio::time::timeout(MODEL_CALL_TIMEOUT, client.chat().create(build))
            .await
            .map_err(|_| ModelError::Transport("模型调用超时".to_string()))?
            .map_err(|e| ModelError::Transport(e.to_string()))?;

        let content = resp
            .choices
            .first()
            .and_then(|c| c.message.content.clone())
            .unwrap_or_default();
        let usage = resp
            .usage
            .map(|u| hare_plugin_api::services::model::ModelTokenUsage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
                total_tokens: u.total_tokens,
            });
        let tool_calls = resp
            .choices
            .first()
            .and_then(|c| c.message.tool_calls.clone())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|call| match call {
                // 自定义工具不在本宿主的调用范围内，直接忽略
                ChatCompletionMessageToolCalls::Function(call) => Some(ModelToolCall {
                    id: call.id,
                    name: call.function.name,
                    arguments: call.function.arguments,
                }),
                ChatCompletionMessageToolCalls::Custom(_) => None,
            })
            .collect();
        Ok(ModelChatResponse {
            model_id: req.model_id,
            content,
            finish_reason: resp
                .choices
                .first()
                .and_then(|c| c.finish_reason)
                .map(finish_reason_str),
            usage,
            tool_calls,
            thinking_blocks: Vec::new(),
        })
    }

    async fn stream_chat(
        &self,
        req: ModelChatRequest,
        tx: mpsc::Sender<ModelStreamChunk>,
    ) -> Result<(), ModelError> {
        let mut args = CreateChatCompletionRequestArgs::default();
        args.model(short_model(&req.model_id).to_string())
            .messages(to_openai_messages(&req.messages)?);
        let entry = entry_for(&self.config, &req.model_id);
        apply_chat_params(&mut args, &req, entry)?;
        let build = args
            .build()
            .map_err(|e| ModelError::InvalidRequest(e.to_string()))?;
        let opencode_session =
            resolve_opencode_session_header(&self.config, req.session_id.as_deref())?;
        let client = self.client(opencode_session.as_deref())?;
        let stream = tokio::time::timeout(MODEL_CALL_TIMEOUT, client.chat().create_stream(build))
            .await
            .map_err(|_| ModelError::Transport("模型调用超时".to_string()))?
            .map_err(|e| ModelError::Transport(e.to_string()))?;
        forward_openai_stream(stream, &tx).await
    }

    async fn embedding(
        &self,
        req: ModelEmbeddingRequest,
    ) -> Result<ModelEmbeddingResponse, ModelError> {
        let entry = entry_for(&self.config, &req.model_id);
        let embedding_config = entry.and_then(|value| match value {
            ModelEntryConfig::Embedding { config, .. } => Some(config),
            ModelEntryConfig::Chat { .. } => None,
        });
        let texts = compose_embedding_texts(
            &req.input,
            req.task_type,
            &req.model_id,
            req.template_args.as_deref(),
        )?;
        let mut args = CreateEmbeddingRequestArgs::default();
        args.model(short_model(&req.model_id).to_string())
            .input(EmbeddingInput::StringArray(texts));
        if let Some(dimensions) = req.dimensions {
            if let Some(config) = embedding_config {
                require_embedding_capability(
                    &config.capabilities,
                    EmbeddingCapability::OutputDimensions,
                    "outputDimensions",
                )?;
            }
            args.dimensions(dimensions);
        }
        let build = args
            .build()
            .map_err(|e| ModelError::InvalidRequest(e.to_string()))?;
        let client = self.client(None)?;
        let resp = tokio::time::timeout(MODEL_CALL_TIMEOUT, client.embeddings().create(build))
            .await
            .map_err(|_| ModelError::Transport("模型调用超时".to_string()))?
            .map_err(|e| ModelError::Transport(e.to_string()))?;
        let vectors: Vec<Vec<f32>> = resp.data.into_iter().map(|item| item.embedding).collect();
        let dimensions = vectors
            .first()
            .map(|vector| vector.len())
            .unwrap_or_default();
        Ok(ModelEmbeddingResponse {
            model_id: req.model_id,
            dimensions: dimensions as u32,
            vectors,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::settings::{ChatModelConfig, EmbeddingModelConfig, ProviderConfig};
    use super::*;
    use hare_plugin_api::services::model::{ModelKind, ModelSimilarity, SemanticTask};

    /// 助手工具调用与工具结果按 OpenAI 协议映射（tool_calls / tool_call_id / role）。
    #[test]
    fn to_openai_messages_maps_tool_calls_and_results() {
        let messages = vec![
            ModelChatMessage {
                role: ModelChatRole::Assistant,
                content: String::new(),
                tool_calls: vec![ModelToolCall {
                    id: "call-1".to_string(),
                    name: "get_settings".to_string(),
                    arguments: r#"{"component_id":"demo"}"#.to_string(),
                }],
                tool_call_id: None,
                thinking_blocks: Vec::new(),
            },
            ModelChatMessage {
                role: ModelChatRole::Tool,
                content: "结果".to_string(),
                tool_calls: Vec::new(),
                tool_call_id: Some("call-1".to_string()),
                thinking_blocks: Vec::new(),
            },
        ];
        let mapped = to_openai_messages(&messages).unwrap();
        let json = serde_json::to_value(&mapped).unwrap();
        assert_eq!(json[0]["role"], "assistant");
        assert!(
            json[0]["content"].is_null(),
            "带工具调用的助手消息不下发空 content"
        );
        assert_eq!(json[0]["tool_calls"][0]["id"], "call-1");
        assert_eq!(json[0]["tool_calls"][0]["function"]["name"], "get_settings");
        assert_eq!(
            json[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"component_id":"demo"}"#
        );
        assert_eq!(json[1]["role"], "tool");
        assert_eq!(json[1]["tool_call_id"], "call-1");
        assert_eq!(json[1]["content"], "结果");
    }

    /// 验证多实例提供方保留嵌套斜杠模型名路由、display_name 及 provider_name。
    #[tokio::test]
    async fn multi_instance_provider_routes_nested_slash_model_id_and_sets_provider_name() {
        let provider = OpenAiCompatibleProvider::new(ProviderConfig {
            id: "openrouter".to_string(),
            name: "OpenRouter".to_string(),
            models: vec![ModelEntryConfig::Chat {
                name: "anthropic/claude-3.5-sonnet".to_string(),
                display_name: "Claude 3.5 Sonnet".to_string(),
                enabled: true,
                config: Default::default(),
            }],
            ..Default::default()
        });
        assert_eq!(provider.provider_id(), "openrouter");
        assert_eq!(
            short_model("openrouter/anthropic/claude-3.5-sonnet"),
            "anthropic/claude-3.5-sonnet"
        );
        let models = provider.list_models().await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model_id, "openrouter/anthropic/claude-3.5-sonnet");
        assert_eq!(models[0].name, "Claude 3.5 Sonnet");
        assert_eq!(models[0].provider, "openrouter");
        assert_eq!(models[0].provider_name, "OpenRouter");
    }

    /// 验证未配置的可选采样参数与 `reasoning_effort == "none"` 不写入 OpenAI 请求 JSON，非 none 时写入。
    #[test]
    fn apply_chat_params_omits_unset_optionals_and_none_reasoning_effort() {
        let entry_none = ModelEntryConfig::Chat {
            name: "deepseek-chat".to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig {
                temperature: None,
                max_tokens: None,
                top_p: None,
                reasoning_effort: "none".to_string(),
                ..Default::default()
            },
        };
        let req = ModelChatRequest {
            model_id: "deepseek/deepseek-chat".to_string(),
            messages: vec![],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            tools: Vec::new(),
            session_id: None,
        };
        let mut args = CreateChatCompletionRequestArgs::default();
        args.model("deepseek-chat".to_string()).messages(Vec::new());
        apply_chat_params(&mut args, &req, Some(&entry_none)).unwrap();
        let json_none = serde_json::to_value(args.build().unwrap()).unwrap();
        assert!(json_none.get("temperature").is_none());
        assert!(json_none.get("max_completion_tokens").is_none());
        assert!(json_none.get("top_p").is_none());
        assert!(json_none.get("reasoning_effort").is_none());

        let req_medium = ModelChatRequest {
            reasoning_effort: Some("medium".to_string()),
            ..req
        };
        let mut args_medium = CreateChatCompletionRequestArgs::default();
        args_medium
            .model("deepseek-chat".to_string())
            .messages(Vec::new());
        apply_chat_params(&mut args_medium, &req_medium, Some(&entry_none)).unwrap();
        let json_medium = serde_json::to_value(args_medium.build().unwrap()).unwrap();
        assert_eq!(json_medium["reasoning_effort"], "medium");
    }

    /// 验证禁用模型条目被排除在 `list_models()` 输出之外。
    #[tokio::test]
    async fn disabled_models_are_excluded_from_list_models() {
        let provider = OpenAiCompatibleProvider::new(ProviderConfig {
            id: "deepseek".to_string(),
            name: "DeepSeek".to_string(),
            models: vec![
                ModelEntryConfig::Chat {
                    name: "deepseek-chat".to_string(),
                    display_name: String::new(),
                    enabled: true,
                    config: Default::default(),
                },
                ModelEntryConfig::Chat {
                    name: "deepseek-reasoner".to_string(),
                    display_name: String::new(),
                    enabled: false,
                    config: Default::default(),
                },
            ],
            ..Default::default()
        });
        let models = provider.list_models().await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model_id, "deepseek/deepseek-chat");
    }

    /// 工具清单按 OpenAI function 格式写入请求；模型未声明 tools 能力时拒绝。
    #[test]
    fn apply_chat_params_writes_tools_and_requires_capability() {
        use hare_plugin_api::services::model::ModelTool;
        let entry = |capabilities: Vec<ChatCapability>| ModelEntryConfig::Chat {
            name: "m".to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig {
                capabilities,
                ..Default::default()
            },
        };
        let request = ModelChatRequest {
            model_id: "openai/m".to_string(),
            messages: vec![],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            tools: vec![ModelTool {
                name: "get_settings".to_string(),
                description: "读取设置".to_string(),
                parameters: serde_json::json!({ "type": "object" }),
            }],
            session_id: None,
        };

        let declared = entry(vec![ChatCapability::Tools]);
        let mut args = CreateChatCompletionRequestArgs::default();
        args.model("m".to_string()).messages(Vec::new());
        apply_chat_params(&mut args, &request, Some(&declared)).unwrap();
        let json = serde_json::to_value(args.build().unwrap()).unwrap();
        assert_eq!(json["tools"][0]["type"], "function");
        assert_eq!(json["tools"][0]["function"]["name"], "get_settings");
        assert_eq!(json["tools"][0]["function"]["parameters"]["type"], "object");

        let missing = entry(Vec::new());
        let mut args = CreateChatCompletionRequestArgs::default();
        let error = apply_chat_params(&mut args, &request, Some(&missing)).unwrap_err();
        assert!(matches!(error, ModelError::InvalidRequest(_)));
    }

    #[tokio::test]
    async fn chat_rejects_invalid_reasoning_effort() {
        let provider = OpenAiCompatibleProvider::new(Default::default());
        let err = provider
            .chat(ModelChatRequest {
                model_id: "openai/some-model".to_string(),
                messages: vec![],
                temperature: None,
                max_tokens: None,
                reasoning_effort: Some("extreme".to_string()),
                tools: Vec::new(),
                session_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, ModelError::InvalidRequest(_)));
    }

    #[tokio::test]
    async fn list_models_partitions_by_entry_kind_and_skips_empty_name() {
        let settings = ProviderConfig {
            id: "openai".to_string(),
            name: "OpenAI".to_string(),
            models: vec![
                ModelEntryConfig::chat("gpt-4o-mini"),
                ModelEntryConfig::Embedding {
                    name: "text-embedding-3-small".to_string(),
                    display_name: String::new(),
                    enabled: true,
                    config: EmbeddingModelConfig {
                        dimensions: Some(1536),
                        context_length: 8192,
                        similarity: ModelSimilarity::DotProduct,
                        capabilities: vec![EmbeddingCapability::OutputDimensions],
                    },
                },
                ModelEntryConfig::Chat {
                    name: String::new(),
                    display_name: String::new(),
                    enabled: true,
                    config: Default::default(),
                },
            ],
            ..Default::default()
        };
        let models = OpenAiCompatibleProvider::new(settings)
            .list_models()
            .await
            .unwrap();
        assert_eq!(models.len(), 2);
        if let ModelKind::Embedding {
            context_window,
            dimensions,
            similarity,
            capabilities,
        } = &models[1].kind
        {
            assert_eq!(*context_window, Some(8192));
            assert_eq!(*dimensions, Some(1536));
            assert_eq!(*similarity, ModelSimilarity::DotProduct);
            assert_eq!(capabilities.len(), 1);
        } else {
            panic!("expected embedding model");
        }
        assert_eq!(models[0].model_id, "openai/gpt-4o-mini");
        assert!(matches!(models[0].kind, ModelKind::Chat { .. }));
        assert_eq!(models[1].model_id, "openai/text-embedding-3-small");
        assert!(matches!(models[1].kind, ModelKind::Embedding { .. }));
    }

    /// 未声明可选能力时拒绝对应的 chat 与 embedding 请求。
    #[tokio::test]
    async fn reject_requests_for_unlisted_capabilities() {
        let chat_entry = ModelEntryConfig::Chat {
            name: "chat-model".to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig {
                capabilities: Vec::new(),
                ..Default::default()
            },
        };
        let chat_settings = ProviderConfig {
            id: "openai".to_string(),
            models: vec![chat_entry],
            ..Default::default()
        };
        let chat_err = OpenAiCompatibleProvider::new(chat_settings)
            .chat(ModelChatRequest {
                model_id: "openai/chat-model".to_string(),
                messages: vec![],
                temperature: None,
                max_tokens: None,
                reasoning_effort: Some("low".to_string()),
                tools: Vec::new(),
                session_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(chat_err, ModelError::InvalidRequest(_)));

        let embedding_entry = ModelEntryConfig::Embedding {
            name: "embedding-model".to_string(),
            display_name: String::new(),
            enabled: true,
            config: EmbeddingModelConfig {
                capabilities: Vec::new(),
                ..Default::default()
            },
        };
        let embedding_settings = ProviderConfig {
            id: "openai".to_string(),
            models: vec![embedding_entry],
            ..Default::default()
        };
        let embedding_err = OpenAiCompatibleProvider::new(embedding_settings)
            .embedding(ModelEmbeddingRequest {
                model_id: "openai/embedding-model".to_string(),
                input: vec!["text".to_string()],
                template_args: None,
                task_type: SemanticTask::RetrievalQuery,
                dimensions: Some(128),
            })
            .await
            .unwrap_err();
        assert!(matches!(embedding_err, ModelError::InvalidRequest(_)));
    }

    #[test]
    fn effective_chat_params_prefer_request_over_entry() {
        let entry = ModelEntryConfig::Chat {
            name: "m1".to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig {
                temperature: Some(0.2),
                max_tokens: Some(64),
                top_p: Some(0.5),
                ..Default::default()
            },
        };
        let req = ModelChatRequest {
            model_id: "openai/m1".to_string(),
            messages: vec![],
            temperature: Some(0.9),
            max_tokens: None,
            reasoning_effort: None,
            tools: Vec::new(),
            session_id: None,
        };
        let (t, m, p, _e) = effective_chat_params(&req, Some(&entry));
        assert_eq!(t, Some(0.9));
        assert_eq!(m, Some(64));
        assert_eq!(p, Some(0.5));
    }

    /// 乱序/分片增量到达时，按 index 升序合并出完整的 ModelToolCall 列表。
    #[test]
    fn stream_tool_call_aggregator_merges_indexed_deltas_in_order() {
        let mut acc = StreamToolCallAccumulator::default();
        acc.push_delta(
            1,
            Some("call-2"),
            Some("get_settings"),
            Some("{\"component"),
        );
        acc.push_delta(0, Some("call-"), Some("read_"), Some("{\"id\":"));
        acc.push_delta(
            1,
            Some("call-2"),
            None,
            Some("_id\":\"appearance-config\"}"),
        );
        acc.push_delta(0, Some("1"), Some("wiki"), Some("\"Home\"}"));
        acc.push_delta(0, None, Some(""), Some(""));

        let calls = acc.into_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call-1");
        assert_eq!(calls[0].name, "read_wiki");
        assert_eq!(calls[0].arguments, r#"{"id":"Home"}"#);
        assert_eq!(calls[1].id, "call-2");
        assert_eq!(calls[1].name, "get_settings");
        assert_eq!(
            calls[1].arguments,
            r#"{"component_id":"appearance-config"}"#
        );
    }

    /// 验证流式转发过滤空 content、聚合 tool_calls 并在 Done 前发出。
    #[tokio::test]
    async fn openai_stream_filters_empty_delta_and_emits_tool_calls_before_done() {
        use async_openai::types::chat::CreateChatCompletionStreamResponse;

        let c1: CreateChatCompletionStreamResponse = serde_json::from_value(serde_json::json!({
            "id": "1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "m",
            "choices": [{ "index": 0, "delta": { "content": "" }, "finish_reason": null }]
        }))
        .unwrap();
        let c2: CreateChatCompletionStreamResponse = serde_json::from_value(serde_json::json!({
            "id": "1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "m",
            "choices": [{ "index": 0, "delta": { "content": "先查一下" }, "finish_reason": null }]
        }))
        .unwrap();
        let c3: CreateChatCompletionStreamResponse = serde_json::from_value(serde_json::json!({
            "id": "1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "m",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-1",
                        "type": "function",
                        "function": { "name": "read_wiki", "arguments": "{\"id\":" }
                    }]
                },
                "finish_reason": null
            }]
        }))
        .unwrap();
        let c4: CreateChatCompletionStreamResponse = serde_json::from_value(serde_json::json!({
            "id": "1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "m",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": { "arguments": "\"Home\"}" }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .unwrap();

        let chunks: Vec<Result<CreateChatCompletionStreamResponse, String>> =
            vec![Ok(c1), Ok(c2), Ok(c3), Ok(c4)];
        let (tx, mut rx) = mpsc::channel(16);
        forward_openai_stream(futures_util::stream::iter(chunks), &tx)
            .await
            .unwrap();
        drop(tx);

        let mut received = Vec::new();
        while let Some(chunk) = rx.recv().await {
            received.push(chunk);
        }
        assert_eq!(received.len(), 3);
        assert!(matches!(&received[0], ModelStreamChunk::Delta(t) if t == "先查一下"));
        match &received[1] {
            ModelStreamChunk::ToolCalls(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "call-1");
                assert_eq!(calls[0].name, "read_wiki");
                assert_eq!(calls[0].arguments, r#"{"id":"Home"}"#);
            }
            other => panic!("第 2 个分片应为 ToolCalls: {other:?}"),
        }
        assert!(matches!(
            &received[2],
            ModelStreamChunk::Done {
                finish_reason: Some(r)
            } if r == "tool_calls"
        ));
    }

    /// 下游接收端关闭时立即停止读取上游流并返回 Transport 错误。
    #[tokio::test]
    async fn openai_stream_stops_when_receiver_closed() {
        use async_openai::types::chat::CreateChatCompletionStreamResponse;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let c1: CreateChatCompletionStreamResponse = serde_json::from_value(serde_json::json!({
            "id": "1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "m",
            "choices": [{ "index": 0, "delta": { "content": "第1段" }, "finish_reason": null }]
        }))
        .unwrap();
        let c2 = c1.clone();
        let polled = Arc::new(AtomicUsize::new(0));
        let polled_ref = polled.clone();
        let stream = futures_util::stream::iter([Ok::<_, String>(c1), Ok(c2)]).map(move |item| {
            polled_ref.fetch_add(1, Ordering::SeqCst);
            item
        });
        let (tx, rx) = mpsc::channel(1);
        drop(rx);

        let err = forward_openai_stream(stream, &tx).await.unwrap_err();
        assert!(matches!(err, ModelError::Transport(_)));
        assert_eq!(
            polled.load(Ordering::SeqCst),
            1,
            "首次 send 失败后不得继续拉取后续分片"
        );
    }

    /// 验证尾部斜杠 `base_url` 与空白 `api_key` 在客户端配置与 `cache_namespace` 中均正确裁剪，避免双斜杠路径。
    #[test]
    fn openai_provider_strips_trailing_slash_in_client_and_cache_namespace() {
        use async_openai::config::Config as _;

        let provider = OpenAiCompatibleProvider::new(ProviderConfig {
            id: "deepseek".to_string(),
            base_url: "  https://api.deepseek.com/v1/  ".to_string(),
            api_key: "  sk-test-key  ".to_string(),
            ..Default::default()
        });
        assert_eq!(
            provider.cache_namespace(),
            "deepseek:https://api.deepseek.com/v1"
        );
        let client = provider
            .client(None)
            .expect("合法 ASCII key 应成功构建客户端");
        assert_eq!(client.config().api_base(), "https://api.deepseek.com/v1");
        assert_eq!(
            client.config().url("/chat/completions"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            client
                .config()
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer sk-test-key")
        );
    }

    /// 验证尾部空白/换行会被裁剪；而含中间控制字符或非 ASCII 字符的 `api_key` 在运行时调用前返回 `ModelError::InvalidRequest` 而不 panic。
    #[tokio::test]
    async fn openai_provider_rejects_invalid_header_api_key_without_panicking() {
        use async_openai::config::Config as _;

        // 仅含首尾空白/换行的 key 经 trim 后合法，不会触发 async-openai panic
        let trimmed_ok = OpenAiCompatibleProvider::new(ProviderConfig {
            id: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: "sk-trimmed\n".to_string(),
            ..Default::default()
        });
        let ok_client = trimmed_ok.client(None).expect("首尾换行裁剪后应合法");
        assert_eq!(
            ok_client
                .config()
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer sk-trimmed")
        );

        for bad_key in ["sk-abc\ndef", "sk-abc\x00", "sk-密钥"] {
            let provider = OpenAiCompatibleProvider::new(ProviderConfig {
                id: "openai".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
                api_key: bad_key.to_string(),
                models: vec![
                    ModelEntryConfig::chat("gpt-4o"),
                    ModelEntryConfig::embedding("text-embedding-3-small"),
                ],
                ..Default::default()
            });

            assert!(matches!(
                provider.client(None),
                Err(ModelError::InvalidRequest(_))
            ));

            let chat_err = provider
                .chat(ModelChatRequest {
                    model_id: "openai/gpt-4o".to_string(),
                    messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                    temperature: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    tools: Vec::new(),
                    session_id: None,
                })
                .await
                .unwrap_err();
            assert!(matches!(chat_err, ModelError::InvalidRequest(_)));

            let (tx, _rx) = mpsc::channel(4);
            let stream_err = provider
                .stream_chat(
                    ModelChatRequest {
                        model_id: "openai/gpt-4o".to_string(),
                        messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                        temperature: None,
                        max_tokens: None,
                        reasoning_effort: None,
                        tools: Vec::new(),
                        session_id: None,
                    },
                    tx,
                )
                .await
                .unwrap_err();
            assert!(matches!(stream_err, ModelError::InvalidRequest(_)));

            let emb_err = provider
                .embedding(ModelEmbeddingRequest {
                    model_id: "openai/text-embedding-3-small".to_string(),
                    input: vec!["hello".to_string()],
                    template_args: None,
                    task_type: SemanticTask::RetrievalQuery,
                    dimensions: None,
                })
                .await
                .unwrap_err();
            assert!(matches!(emb_err, ModelError::InvalidRequest(_)));
        }
    }

    /// 验证 OpenAI 兼容提供方统一发送应用级 User-Agent，仅对 OpenCode 提供商在 chat/stream_chat 注入 x-opencode-session，并拒绝非法会话头字符。
    #[tokio::test]
    async fn openai_provider_sends_user_agent_and_opencode_session_header_for_chat_and_stream() {
        use axum::body::Body;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use axum::{Json, Router};
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};

        let captured = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
        let app = Router::new().route(
            "/v1/chat/completions",
            post({
                let captured = Arc::clone(&captured);
                move |headers: HeaderMap, Json(body): Json<Value>| {
                    let captured = Arc::clone(&captured);
                    async move {
                        let ua = headers
                            .get(axum::http::header::USER_AGENT)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let session = headers
                            .get("x-opencode-session")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        captured.lock().unwrap().push((ua, session));

                        if body.get("stream").and_then(Value::as_bool) == Some(true) {
                            let sse = concat!(
                                "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"glm-5.1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
                                "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"glm-5.1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                                "data: [DONE]\n\n"
                            );
                            return Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(Body::from(sse))
                                .unwrap();
                        }

                        (
                            StatusCode::OK,
                            Json(json!({
                                "id": "chatcmpl-1",
                                "object": "chat.completion",
                                "created": 0,
                                "model": "glm-5.1",
                                "choices": [{
                                    "index": 0,
                                    "message": { "role": "assistant", "content": "ok" },
                                    "finish_reason": "stop"
                                }]
                            })),
                        )
                            .into_response()
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::select! {
            res = axum::serve(listener, app) => {
                panic!("mock OpenAI server exited early: {res:?}");
            }
            _ = async {
                let opencode = OpenAiCompatibleProvider::new(ProviderConfig {
                    id: "opencode-go".to_string(),
                    name: "OpenCode · Go".to_string(),
                    base_url: format!("http://{addr}/v1"),
                    api_key: "oc_sk_test".to_string(),
                    preset_id: "opencode".to_string(),
                    plan_id: "go".to_string(),
                    models: vec![ModelEntryConfig::chat("glm-5.1")],
                    ..Default::default()
                });

                // 1) OpenCode 非流式 chat：显式传入 session_id 原样裁剪透传
                let resp = opencode
                    .chat(ModelChatRequest {
                        model_id: "opencode-go/glm-5.1".to_string(),
                        messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                        temperature: None,
                        max_tokens: None,
                        reasoning_effort: None,
                        tools: Vec::new(),
                        session_id: Some("  conv-alpha  ".to_string()),
                    })
                    .await
                    .unwrap();
                assert_eq!(resp.content, "ok");

                // 2) OpenCode 流式 stream_chat：缺失 session_id 时自动生成 ses_ 兜底 ID
                let (tx, mut rx) = mpsc::channel(8);
                opencode
                    .stream_chat(
                        ModelChatRequest {
                            model_id: "opencode-go/glm-5.1".to_string(),
                            messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                            temperature: None,
                            max_tokens: None,
                            reasoning_effort: None,
                            tools: Vec::new(),
                            session_id: None,
                        },
                        tx,
                    )
                    .await
                    .unwrap();
                let mut deltas = String::new();
                while let Some(chunk) = rx.recv().await {
                    if let ModelStreamChunk::Delta(text) = chunk {
                        deltas.push_str(&text);
                    }
                }
                assert_eq!(deltas, "你好");

                // 3) 非 OpenCode 提供商：仅发送 User-Agent，不泄漏 x-opencode-session
                let openai = OpenAiCompatibleProvider::new(ProviderConfig {
                    id: "openai".to_string(),
                    name: "OpenAI".to_string(),
                    base_url: format!("http://{addr}/v1"),
                    api_key: "sk-test".to_string(),
                    preset_id: "openai".to_string(),
                    models: vec![ModelEntryConfig::chat("gpt-4o")],
                    ..Default::default()
                });
                openai
                    .chat(ModelChatRequest {
                        model_id: "openai/gpt-4o".to_string(),
                        messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                        temperature: None,
                        max_tokens: None,
                        reasoning_effort: None,
                        tools: Vec::new(),
                        session_id: Some("conv-beta".to_string()),
                    })
                    .await
                    .unwrap();

                // 4) OpenCode 收到含非法请求头字符的 session_id 时直接返回 InvalidRequest
                let bad_err = opencode
                    .chat(ModelChatRequest {
                        model_id: "opencode-go/glm-5.1".to_string(),
                        messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                        temperature: None,
                        max_tokens: None,
                        reasoning_effort: None,
                        tools: Vec::new(),
                        session_id: Some("bad\nsession".to_string()),
                    })
                    .await
                    .unwrap_err();
                assert!(matches!(bad_err, ModelError::InvalidRequest(_)));

                let expected_ua = concat!("Hare/", env!("CARGO_PKG_VERSION"));
                let rows = captured.lock().unwrap().clone();
                assert_eq!(rows.len(), 3);
                assert_eq!(rows[0].0.as_deref(), Some(expected_ua));
                assert_eq!(rows[0].1.as_deref(), Some("conv-alpha"));
                assert_eq!(rows[1].0.as_deref(), Some(expected_ua));
                assert!(
                    rows[1]
                        .1
                        .as_deref()
                        .is_some_and(|s| s.starts_with("ses_") && s.len() > 4),
                    "缺失 session_id 时应自动生成 ses_ 兜底 ID，实际: {:?}",
                    rows[1].1
                );
                assert_eq!(rows[2].0.as_deref(), Some(expected_ua));
                assert_eq!(rows[2].1, None, "非 OpenCode 提供商不得发送 x-opencode-session");
            } => {}
        }
    }
}
