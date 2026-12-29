//! Ollama 模型提供方：经 ollama-rs 调用本地 Ollama 服务
//! （原生 /api/chat、/api/embeddings、本地模型枚举）。

use super::compose::{compose_embedding_texts, require_embedding_capability};
use super::discovery::build_ollama_client;
use super::settings::{ChatModelConfig, ModelEntryConfig, ProviderConfig};
use super::{
    MODEL_CONNECT_TIMEOUT, MODEL_HTTP_USER_AGENT, STREAM_CHUNK_IDLE_TIMEOUT, list_configured_models,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use hare_plugin_api::services::model::{
    ChatCapability, EmbeddingCapability, ModelChatRequest, ModelChatResponse, ModelChatRole,
    ModelEmbeddingRequest, ModelEmbeddingResponse, ModelError, ModelInfo, ModelProvider,
    ModelStreamChunk, ModelTool, ModelToolCall,
};
use ollama_rs::Ollama;
use ollama_rs::generation::chat::ChatMessage;
use ollama_rs::generation::chat::request::ChatMessageRequest;
use ollama_rs::generation::embeddings::request::{EmbeddingsInput, GenerateEmbeddingsRequest};
use ollama_rs::generation::parameters::ThinkType;
use ollama_rs::generation::tools::{ToolCall, ToolCallFunction, ToolInfo};
use ollama_rs::models::ModelOptions;
use std::pin::pin;
use tokio::sync::mpsc;

/// 总超时：模型生成/embedding 单次调用上限（reqwest 无默认总超时，
/// 误配 base_url 或服务挂起时会永久阻塞；外层 timeout 兜底）。
const MODEL_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// 未配置 `max_tokens` 时用于计算 Ollama 动态上下文窗口 `num_ctx` 的默认输出预算（token）。
const DEFAULT_CONTEXT_OUTPUT_BUDGET: u32 = 2048;

/// 截取 `model_id` 的提供方内部模型名部分（去掉首个 `{provider}/` 前缀）。
fn short_model(model_id: &str) -> &str {
    model_id.split_once('/').map(|(_, m)| m).unwrap_or(model_id)
}

/// 按模型名查找已启用的配置条目。
///
/// 参数：`config` - Ollama 提供商实例配置；`model_id` - 全局模型标识。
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

/// 按消息内容和最终输出预算计算本次 Ollama 请求的上下文窗口。
fn dynamic_num_ctx(req: &ModelChatRequest, max_tokens: u32, context_length: u32) -> u64 {
    const CONTEXT_MARGIN_TOKENS: u64 = 256;
    const MIN_CONTEXT_TOKENS: u64 = 512;
    let input_bytes = req
        .messages
        .iter()
        .map(|message| message.content.len() as u64)
        .sum::<u64>();
    let requested = input_bytes
        .saturating_add(max_tokens as u64)
        .saturating_add(CONTEXT_MARGIN_TOKENS)
        .max(MIN_CONTEXT_TOKENS);
    if context_length > 0 {
        requested.min(context_length as u64)
    } else {
        requested
    }
}

/// 将 Ollama 返回的 `ToolCall` 列表映射为宿主统一的 `ModelToolCall` 列表。
///
/// 参数：`tool_calls` - Ollama 原始工具调用列表。
/// 返回：转换后的 `ModelToolCall`（若 Ollama 未返回 id 则置为空串）。
fn map_tool_calls(tool_calls: Vec<ToolCall>) -> Vec<ModelToolCall> {
    tool_calls
        .into_iter()
        .map(|call| ModelToolCall {
            id: call.id.unwrap_or_default(),
            name: call.function.name,
            arguments: call.function.arguments.to_string(),
        })
        .collect()
}

/// 消费 Ollama 流式响应并向 `tx` 推送非空文本增量、聚合工具调用及结束信号。
///
/// 参数：`stream` - Ollama 响应块流；`tx` - 下游分块通道（关闭时立即中止并返回错误）。
/// 返回：流正常结束返回 `Ok(())`；流读取失败或通道关闭返回 `ModelError::Transport`。
async fn forward_ollama_stream<S>(
    stream: S,
    tx: &mpsc::Sender<ModelStreamChunk>,
) -> Result<(), ModelError>
where
    S: futures_util::Stream<
            Item = Result<
                ollama_rs::generation::chat::ChatMessageResponse,
                ollama_rs::error::OllamaError,
            >,
        >,
{
    let mut stream = pin!(stream);
    let mut collected_tools: Vec<ModelToolCall> = Vec::new();
    loop {
        let chunk = match tokio::time::timeout(STREAM_CHUNK_IDLE_TIMEOUT, stream.next()).await {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(_) => {
                let message = "模型流式响应超时".to_string();
                let _ = tx.send(ModelStreamChunk::Error(message.clone())).await;
                return Err(ModelError::Transport(message));
            }
        };
        match chunk {
            Ok(chunk) => {
                if !chunk.message.content.is_empty() {
                    tx.send(ModelStreamChunk::Delta(chunk.message.content))
                        .await
                        .map_err(|_| ModelError::Transport("流通道已关闭".to_string()))?;
                }
                if !chunk.message.tool_calls.is_empty() {
                    collected_tools.extend(map_tool_calls(chunk.message.tool_calls));
                }
            }
            Err(err) => {
                let message = format!("Ollama 流式输出传输失败: {err}");
                let _ = tx.send(ModelStreamChunk::Error(message.clone())).await;
                return Err(ModelError::Transport(message));
            }
        }
    }
    if !collected_tools.is_empty() {
        tx.send(ModelStreamChunk::ToolCalls(collected_tools))
            .await
            .map_err(|_| ModelError::Transport("流通道已关闭".to_string()))?;
    }
    let _ = tx
        .send(ModelStreamChunk::Done {
            finish_reason: None,
        })
        .await;
    Ok(())
}

/// 工具参数文本转 JSON 值：优先按 JSON 解析，非法时原样包成字符串交给模型自纠。
fn arguments_to_value(arguments: &str) -> serde_json::Value {
    serde_json::from_str(arguments)
        .unwrap_or_else(|_| serde_json::Value::String(arguments.to_string()))
}

/// 将统一工具定义转换为 Ollama 工具描述。
///
/// 经 serde 构造 `ToolInfo`：其 `parameters` 为 schemars 的 `Schema`（未由 ollama-rs
/// 重导出），走 JSON 同时也锁定了与该 crate 一致的线格式。
fn to_ollama_tools(tools: &[ModelTool]) -> Result<Vec<ToolInfo>, ModelError> {
    tools
        .iter()
        .map(|tool| {
            serde_json::from_value(serde_json::json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                },
            }))
            .map_err(|e| ModelError::InvalidRequest(format!("工具 {} 定义非法: {e}", tool.name)))
        })
        .collect()
}

/// 构造 Ollama chat 请求：请求显式值优先，其余使用模型或通用默认值。
fn build_chat_request(
    req: &ModelChatRequest,
    entry: Option<&ModelEntryConfig>,
) -> Result<ChatMessageRequest, ModelError> {
    let messages: Vec<ChatMessage> = req
        .messages
        .iter()
        .map(|m| match m.role {
            ModelChatRole::System => ChatMessage::system(m.content.clone()),
            ModelChatRole::User => ChatMessage::user(m.content.clone()),
            ModelChatRole::Assistant => {
                let mut message = ChatMessage::assistant(m.content.clone());
                message.tool_calls = m
                    .tool_calls
                    .iter()
                    .map(|call| ToolCall {
                        id: (!call.id.is_empty()).then(|| call.id.clone()),
                        function: ToolCallFunction {
                            name: call.name.clone(),
                            index: None,
                            arguments: arguments_to_value(&call.arguments),
                        },
                    })
                    .collect();
                message
            }
            ModelChatRole::Tool => ChatMessage::tool(m.content.clone()),
        })
        .collect();
    let defaults = chat_config(entry).cloned().unwrap_or_default();
    let temperature = req
        .temperature
        .or_else(|| defaults.temperature.map(|v| v as f32));
    let max_tokens = req.max_tokens.or(defaults.max_tokens);
    let top_p = defaults.top_p.map(|v| v as f32);
    let num_ctx = dynamic_num_ctx(
        req,
        max_tokens.unwrap_or(DEFAULT_CONTEXT_OUTPUT_BUDGET),
        defaults.context_length,
    );
    let mut options = ModelOptions::default().num_ctx(num_ctx);
    if let Some(temperature) = temperature {
        options = options.temperature(temperature);
    }
    if let Some(top_p) = top_p {
        options = options.top_p(top_p);
    }
    if let Some(max_tokens) = max_tokens {
        options = options.num_predict(max_tokens.min(i32::MAX as u32) as i32);
    }
    let mut request =
        ChatMessageRequest::new(short_model(&req.model_id).to_string(), messages).options(options);
    let reasoning_effort = req
        .reasoning_effort
        .clone()
        .unwrap_or(defaults.reasoning_effort);
    if reasoning_effort != "none"
        && let Some(config) = chat_config(entry)
        && !config.capabilities.contains(&ChatCapability::Reasoning)
    {
        return Err(ModelError::InvalidRequest(
            "模型未声明支持 reasoning 能力".to_string(),
        ));
    }
    let think = match reasoning_effort.as_str() {
        "none" => ThinkType::False,
        "low" => ThinkType::Low,
        "medium" => ThinkType::Medium,
        "high" => ThinkType::High,
        other => {
            return Err(ModelError::InvalidRequest(format!(
                "无效的 reasoning_effort: {other}"
            )));
        }
    };
    request = request.think(think);
    if !req.tools.is_empty() {
        if let Some(config) = chat_config(entry)
            && !config.capabilities.contains(&ChatCapability::Tools)
        {
            return Err(ModelError::InvalidRequest(
                "模型未声明支持 tools 能力".to_string(),
            ));
        }
        request = request.tools(to_ollama_tools(&req.tools)?);
    }
    Ok(request)
}

/// Ollama 多实例模型提供方：实例构造时预建可复用 `Ollama` 客户端（含复用连接池与超时），模型清单直读显式启用条目。
///
/// 由 `core::model::ModelManager` 按 `ProviderConfig.id` 注册并路由，不通过阻塞 `/api/tags` 枚举模型。
pub struct OllamaProvider {
    /// 提供商实例完整配置（连接地址、显示名与显式纳管的模型列表）。
    config: ProviderConfig,
    /// 实例级复用的 Ollama 客户端（保留配置校验失败信息，调用时延迟报错以保持 `new` 不可失败）。
    client: Result<Ollama, String>,
}

impl OllamaProvider {
    /// 使用提供商实例配置创建 Ollama 提供方并初始化可复用客户端。
    ///
    /// 参数：`config` - 提供商实例配置。
    /// 返回：构造完成的 Ollama 提供方实例。
    pub fn new(config: ProviderConfig) -> Self {
        crate::ensure_rustls_ring_provider();
        let client = reqwest::Client::builder()
            .user_agent(MODEL_HTTP_USER_AGENT)
            .connect_timeout(MODEL_CONNECT_TIMEOUT)
            .read_timeout(STREAM_CHUNK_IDLE_TIMEOUT)
            .build()
            .map_err(|e| format!("创建 Ollama HTTP 客户端失败: {e}"))
            .and_then(|http_client| build_ollama_client(&config.base_url, http_client));
        Self { config, client }
    }

    /// 获取已预构建的 Ollama 客户端引用；地址或底层客户端构造失败时返回 `ProviderUnavailable`。
    fn client(&self) -> Result<&Ollama, ModelError> {
        self.client
            .as_ref()
            .map_err(|e| ModelError::ProviderUnavailable(e.clone()))
    }
}

#[async_trait]
impl ModelProvider for OllamaProvider {
    fn provider_id(&self) -> String {
        self.config.id.clone()
    }
    /// 返回 endpoint 与模型配置组成的 embedding 缓存命名空间。
    fn cache_namespace(&self) -> String {
        // 仅含 provider + base_url：请求参数已参与 compute_key，全量 models JSON 掺入
        // 会让无关配置改动清空整个 embedding 缓存。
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
        let request = build_chat_request(&req, entry)?;
        let resp = tokio::time::timeout(
            MODEL_CALL_TIMEOUT,
            self.client()?.send_chat_messages(request),
        )
        .await
        .map_err(|_| ModelError::Transport("模型调用超时".to_string()))?
        .map_err(|e| ModelError::Transport(e.to_string()))?;
        Ok(ModelChatResponse {
            model_id: req.model_id,
            content: resp.message.content,
            finish_reason: None,
            usage: None,
            tool_calls: map_tool_calls(resp.message.tool_calls),
            thinking_blocks: Vec::new(),
        })
    }

    async fn stream_chat(
        &self,
        req: ModelChatRequest,
        tx: mpsc::Sender<ModelStreamChunk>,
    ) -> Result<(), ModelError> {
        let entry = entry_for(&self.config, &req.model_id);
        let request = build_chat_request(&req, entry)?;
        let stream = tokio::time::timeout(
            MODEL_CALL_TIMEOUT,
            self.client()?.send_chat_messages_stream(request),
        )
        .await
        .map_err(|_| ModelError::Transport("模型调用超时".to_string()))?
        .map_err(|e| ModelError::Transport(e.to_string()))?;
        forward_ollama_stream(stream, &tx).await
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
        let mut request = GenerateEmbeddingsRequest::new(
            short_model(&req.model_id).to_string(),
            EmbeddingsInput::Multiple(texts),
        );
        if let Some(dimensions) = req.dimensions {
            if let Some(config) = embedding_config {
                require_embedding_capability(
                    &config.capabilities,
                    EmbeddingCapability::OutputDimensions,
                    "outputDimensions",
                )?;
            }
            request.dimensions = Some(dimensions);
        }
        let resp = tokio::time::timeout(
            MODEL_CALL_TIMEOUT,
            self.client()?.generate_embeddings(request),
        )
        .await
        .map_err(|_| ModelError::Transport("模型调用超时".to_string()))?
        .map_err(|e| ModelError::Transport(e.to_string()))?;
        let dimensions = resp.embeddings.first().map(|v| v.len()).unwrap_or(0);
        Ok(ModelEmbeddingResponse {
            model_id: req.model_id,
            dimensions: dimensions as u32,
            vectors: resp.embeddings,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::super::settings::{EmbeddingModelConfig, ProviderConfig, ProviderProtocol};
    use super::*;
    use hare_plugin_api::services::model::{ModelChatMessage, ModelKind};

    /// 工具定义转换为 Ollama 线格式：参数 schema 经 schemars 往返后保留 properties/required。
    #[test]
    fn to_ollama_tools_preserves_parameters_schema() {
        let tools = vec![ModelTool {
            name: "get_settings".to_string(),
            description: "读取设置".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "component_id": { "type": "string", "description": "组件 id" } },
                "required": ["component_id"],
            }),
        }];
        let converted = to_ollama_tools(&tools).unwrap();
        let json = serde_json::to_value(&converted[0]).unwrap();
        assert_eq!(json["type"], "function");
        assert_eq!(json["function"]["name"], "get_settings");
        assert_eq!(json["function"]["description"], "读取设置");
        assert_eq!(json["function"]["parameters"]["type"], "object");
        assert_eq!(
            json["function"]["parameters"]["properties"]["component_id"]["type"],
            "string"
        );
        assert_eq!(
            json["function"]["parameters"]["required"][0],
            "component_id"
        );
    }

    /// 非法参数 schema 直接拒绝，不静默降级为无参工具。
    #[test]
    fn to_ollama_tools_rejects_invalid_parameters() {
        let tools = vec![ModelTool {
            name: "broken".to_string(),
            description: String::new(),
            parameters: serde_json::json!("not-a-schema"),
        }];
        assert!(to_ollama_tools(&tools).is_err());
    }

    /// 助手工具调用与工具结果映射为 Ollama 的 tool_calls 与 tool 角色。
    #[test]
    fn build_chat_request_maps_tool_messages() {
        let request = ModelChatRequest {
            model_id: "ollama/test".to_string(),
            messages: vec![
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
            ],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            tools: Vec::new(),
            session_id: None,
        };
        let built = build_chat_request(&request, None).unwrap();
        assert_eq!(
            serde_json::to_value(&built.messages[0].role).unwrap(),
            serde_json::json!("assistant")
        );
        assert_eq!(
            built.messages[0].tool_calls[0].function.name,
            "get_settings"
        );
        assert_eq!(
            built.messages[0].tool_calls[0].function.arguments,
            serde_json::json!({ "component_id": "demo" })
        );
        assert_eq!(
            serde_json::to_value(&built.messages[1].role).unwrap(),
            serde_json::json!("tool")
        );
        assert_eq!(built.messages[1].content, "结果");
    }

    /// 工具参数文本按 JSON 解析；非法文本原样包成字符串交给模型自纠。
    #[test]
    fn arguments_to_value_parses_json_and_keeps_invalid_text() {
        assert_eq!(
            arguments_to_value(r#"{"a":1}"#),
            serde_json::json!({ "a": 1 })
        );
        assert_eq!(arguments_to_value("abc"), serde_json::json!("abc"));
    }

    /// 验证 Ollama `list_models` 直接读取显式启用的模型条目且不发起网络请求。
    #[tokio::test]
    async fn list_models_reads_explicit_enabled_entries_without_network() {
        let provider = OllamaProvider::new(ProviderConfig {
            id: "local-ollama".to_string(),
            name: "本机 Ollama".to_string(),
            protocol: ProviderProtocol::Ollama,
            base_url: "http://127.0.0.1:1".to_string(),
            api_key: String::new(),
            enabled: true,
            models: vec![
                ModelEntryConfig::Chat {
                    name: "qwen3:8b".to_string(),
                    display_name: "Qwen3 8B".to_string(),
                    enabled: true,
                    config: ChatModelConfig {
                        context_length: 32768,
                        ..Default::default()
                    },
                },
                ModelEntryConfig::Chat {
                    name: "disabled:1b".to_string(),
                    display_name: String::new(),
                    enabled: false,
                    config: Default::default(),
                },
                ModelEntryConfig::Embedding {
                    name: "bge-m3:latest".to_string(),
                    display_name: String::new(),
                    enabled: true,
                    config: EmbeddingModelConfig {
                        dimensions: Some(1024),
                        context_length: 8192,
                        ..Default::default()
                    },
                },
            ],
            ..Default::default()
        });

        let models = provider.list_models().await.unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model_id, "local-ollama/qwen3:8b");
        assert_eq!(models[0].name, "Qwen3 8B");
        assert_eq!(models[0].provider, "local-ollama");
        assert_eq!(models[0].provider_name, "本机 Ollama");
        assert_eq!(models[1].model_id, "local-ollama/bge-m3:latest");
        assert_eq!(models[1].name, "bge-m3:latest");
        assert!(matches!(
            models[1].kind,
            ModelKind::Embedding {
                dimensions: Some(1024),
                context_window: Some(8192),
                ..
            }
        ));
    }

    /// 验证 `build_chat_request` 在未配置可选参数时保持 `ThinkType::False` 且省略未设置的采样参数。
    #[test]
    fn build_chat_request_preserves_think_false_and_optional_params() {
        let entry_unset = ModelEntryConfig::Chat {
            name: "qwen3:8b".to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig {
                temperature: None,
                max_tokens: None,
                top_p: None,
                reasoning_effort: "none".to_string(),
                context_length: 16384,
                ..Default::default()
            },
        };
        let req_unset = ModelChatRequest {
            model_id: "ollama/qwen3:8b".to_string(),
            messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            tools: Vec::new(),
            session_id: None,
        };
        let built_unset = build_chat_request(&req_unset, Some(&entry_unset)).unwrap();
        let json_unset = serde_json::to_value(&built_unset).unwrap();
        assert_eq!(json_unset["think"], serde_json::json!(false));
        assert!(json_unset["options"].get("temperature").is_none());
        assert!(json_unset["options"].get("top_p").is_none());
        assert!(json_unset["options"].get("num_predict").is_none());
        assert_eq!(json_unset["options"]["num_ctx"], serde_json::json!(2306));

        let entry_set = ModelEntryConfig::Chat {
            name: "qwen3:8b".to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig {
                temperature: Some(0.3),
                max_tokens: Some(512),
                top_p: Some(0.8),
                reasoning_effort: "medium".to_string(),
                context_length: 16384,
                ..Default::default()
            },
        };
        let built_set = build_chat_request(&req_unset, Some(&entry_set)).unwrap();
        let json_set = serde_json::to_value(&built_set).unwrap();
        assert_eq!(json_set["think"], serde_json::json!("medium"));
        assert!(json_set["options"].get("temperature").is_some());
        assert!(json_set["options"].get("top_p").is_some());
        assert_eq!(json_set["options"]["num_predict"], serde_json::json!(512));
    }

    #[test]
    fn entry_for_matches_short_model_name() {
        let settings = ProviderConfig {
            id: "ollama".to_string(),
            base_url: "http://localhost:11434".to_string(),
            models: vec![ModelEntryConfig::chat("qwen3:8b")],
            ..Default::default()
        };
        assert!(entry_for(&settings, "ollama/qwen3:8b").is_some());
        assert!(entry_for(&settings, "ollama/other").is_none());
    }
    /// 验证动态窗口包含最终输出预算，并受模型最大上下文限制。
    #[test]
    fn dynamic_num_ctx_uses_request_size_and_model_limit() {
        let request = ModelChatRequest {
            model_id: "ollama/test".to_string(),
            messages: vec![ModelChatMessage {
                role: ModelChatRole::User,
                content: "a".repeat(5000),
                tool_calls: Vec::new(),
                tool_call_id: None,
                thinking_blocks: Vec::new(),
            }],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            tools: Vec::new(),
            session_id: None,
        };
        let config = ChatModelConfig {
            context_length: 4096,
            ..Default::default()
        };

        assert_eq!(
            dynamic_num_ctx(
                &request,
                config.max_tokens.unwrap_or(2048),
                config.context_length
            ),
            4096
        );

        let short_request = ModelChatRequest {
            messages: vec![ModelChatMessage {
                role: ModelChatRole::User,
                content: "abc".to_string(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                thinking_blocks: Vec::new(),
            }],
            ..request
        };
        let uncapped_config = ChatModelConfig {
            context_length: 0,
            ..Default::default()
        };
        assert_eq!(
            dynamic_num_ctx(
                &short_request,
                uncapped_config.max_tokens.unwrap_or(2048),
                uncapped_config.context_length,
            ),
            2307
        );

        let explicit_request = ModelChatRequest {
            max_tokens: Some(8192),
            ..short_request
        };
        assert_eq!(dynamic_num_ctx(&explicit_request, 8192, 20000), 8451);
    }

    /// 流式分片应过滤空文本增量、保留非空文本并把 tool_calls 在 Done 前发出。
    #[tokio::test]
    async fn ollama_stream_chunk_filters_empty_text_and_collects_tool_calls() {
        use ollama_rs::generation::chat::{ChatMessageResponse, MessageRole};

        let chunks: Vec<Result<ChatMessageResponse, ollama_rs::error::OllamaError>> = vec![
            Ok(ChatMessageResponse {
                model: "qwen3:8b".to_string(),
                created_at: String::new(),
                message: ChatMessage::new(MessageRole::Assistant, String::new()),
                logprobs: None,
                done: false,
                done_reason: None,
                final_data: None,
            }),
            Ok(ChatMessageResponse {
                model: "qwen3:8b".to_string(),
                created_at: String::new(),
                message: ChatMessage::new(MessageRole::Assistant, "正在查询".to_string()),
                logprobs: None,
                done: false,
                done_reason: None,
                final_data: None,
            }),
            Ok(ChatMessageResponse {
                model: "qwen3:8b".to_string(),
                created_at: String::new(),
                message: {
                    let mut msg = ChatMessage::new(MessageRole::Assistant, String::new());
                    msg.tool_calls = vec![ToolCall {
                        id: None,
                        function: ToolCallFunction {
                            name: "read_wiki".to_string(),
                            index: None,
                            arguments: serde_json::json!({ "id": "Home" }),
                        },
                    }];
                    msg
                },
                logprobs: None,
                done: true,
                done_reason: None,
                final_data: None,
            }),
        ];
        let (tx, mut rx) = mpsc::channel(16);
        forward_ollama_stream(futures_util::stream::iter(chunks), &tx)
            .await
            .unwrap();
        drop(tx);

        let mut received = Vec::new();
        while let Some(chunk) = rx.recv().await {
            received.push(chunk);
        }
        assert_eq!(received.len(), 3, "应产出 Delta + ToolCalls + Done");
        match &received[0] {
            ModelStreamChunk::Delta(text) => assert_eq!(text, "正在查询"),
            other => panic!("第 1 个分片应为 Delta，实际: {other:?}"),
        }
        match &received[1] {
            ModelStreamChunk::ToolCalls(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "");
                assert_eq!(calls[0].name, "read_wiki");
                let args: serde_json::Value = serde_json::from_str(&calls[0].arguments).unwrap();
                assert_eq!(args, serde_json::json!({ "id": "Home" }));
            }
            other => panic!("第 2 个分片应为 ToolCalls，实际: {other:?}"),
        }
        assert!(matches!(
            received[2],
            ModelStreamChunk::Done {
                finish_reason: None
            }
        ));
    }

    /// 下游通道关闭时 Ollama 流立即退出，不再消费后续分片。
    #[tokio::test]
    async fn ollama_stream_stops_when_receiver_closed() {
        use ollama_rs::generation::chat::{ChatMessageResponse, MessageRole};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mk = |text: &str| ChatMessageResponse {
            model: "qwen3:8b".to_string(),
            created_at: String::new(),
            message: ChatMessage::new(MessageRole::Assistant, text.to_string()),
            logprobs: None,
            done: false,
            done_reason: None,
            final_data: None,
        };
        let polled = Arc::new(AtomicUsize::new(0));
        let polled_ref = polled.clone();
        let stream = futures_util::stream::iter([
            Ok::<_, ollama_rs::error::OllamaError>(mk("A")),
            Ok(mk("B")),
        ])
        .map(move |item| {
            polled_ref.fetch_add(1, Ordering::SeqCst);
            item
        });
        let (tx, rx) = mpsc::channel(1);
        drop(rx);

        let err = forward_ollama_stream(stream, &tx).await.unwrap_err();
        assert!(matches!(err, ModelError::Transport(_)));
        assert_eq!(polled.load(Ordering::SeqCst), 1);
    }

    /// 验证 Ollama 反向代理子路径与尾部 `/` 规范化：运行时客户端与 `cache_namespace` 行为一致。
    #[tokio::test]
    async fn ollama_provider_normalizes_reverse_proxy_subpath_and_cache_namespace() {
        let provider_no_slash = OllamaProvider::new(ProviderConfig {
            id: "corp-ollama".to_string(),
            protocol: ProviderProtocol::Ollama,
            base_url: "https://ai.corp.com/ollama".to_string(),
            ..Default::default()
        });
        let provider_with_slash = OllamaProvider::new(ProviderConfig {
            id: "corp-ollama".to_string(),
            protocol: ProviderProtocol::Ollama,
            base_url: "  https://ai.corp.com/ollama/  ".to_string(),
            ..Default::default()
        });

        assert_eq!(
            provider_no_slash.client().unwrap().url_str(),
            "https://ai.corp.com/ollama/"
        );
        assert_eq!(
            provider_with_slash.client().unwrap().url_str(),
            "https://ai.corp.com/ollama/"
        );
        assert_eq!(
            provider_no_slash.cache_namespace(),
            "corp-ollama:https://ai.corp.com/ollama"
        );
        assert_eq!(
            provider_with_slash.cache_namespace(),
            "corp-ollama:https://ai.corp.com/ollama"
        );

        let root_provider = OllamaProvider::new(ProviderConfig {
            id: "local".to_string(),
            protocol: ProviderProtocol::Ollama,
            base_url: "http://localhost:11434".to_string(),
            ..Default::default()
        });
        assert_eq!(
            root_provider.client().unwrap().url_str(),
            "http://localhost:11434/"
        );

        // 真实命中反向代理子路径 `/ollama/api/chat`（而非 `/ollamaapi/chat`）
        use axum::{Json, Router, routing::post};
        use serde_json::json;

        let app = Router::new().route(
            "/ollama/api/chat",
            post(|| async {
                Json(json!({
                    "model": "qwen3:8b",
                    "created_at": "2026-12-16T00:00:00Z",
                    "message": { "role": "assistant", "content": "subpath-ok" },
                    "done": true
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = OllamaProvider::new(ProviderConfig {
            id: "corp-ollama".to_string(),
            protocol: ProviderProtocol::Ollama,
            base_url: format!("http://{addr}/ollama"),
            models: vec![ModelEntryConfig::chat("qwen3:8b")],
            ..Default::default()
        });

        tokio::select! {
            res = axum::serve(listener, app) => {
                panic!("mock Ollama subpath server exited early: {res:?}");
            }
            _ = async {
                let resp = provider
                    .chat(ModelChatRequest {
                        model_id: "corp-ollama/qwen3:8b".to_string(),
                        messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                        temperature: None,
                        max_tokens: None,
                        reasoning_effort: None,
                        tools: Vec::new(),
                        session_id: None,
                    })
                    .await
                    .unwrap();
                assert_eq!(resp.content, "subpath-ok");
            } => {}
        }
    }
}
