//! 模型服务共享类型：模型元数据、请求/响应载荷与统一错误。

use serde::{Deserialize, Serialize};

/// 模型种类：chat（文本生成）/ embedding（文本向量化）。
///
/// 变体携带各自专属的规格配置与能力清单，由类型系统强制按种类归类；
/// 经 `kind` 匹配后只能访问该种类的字段，消除无关字段的认知负担。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ModelKind {
    /// chat（文本生成）——由模型提供方声明，消费者按此路由 chat 请求。
    #[serde(rename = "chat")]
    Chat {
        /// chat：上下文窗口大小（可选；None 表示提供方未声明）。
        #[serde(rename = "contextWindow", default)]
        context_window: Option<u32>,
        /// chat：单次最大输出 token（可选；None 表示提供方未声明）。
        #[serde(rename = "maxOutput", default)]
        max_output: Option<u32>,
        /// 是否支持流式输出（仅 chat 请求有流式概念）。
        #[serde(rename = "supportsStream", default)]
        supports_stream: bool,
        /// 支持的请求级可选能力清单（provider 如实声明，消费者按能力传参）。
        #[serde(rename = "capabilities", default)]
        capabilities: Vec<ChatCapability>,
    },
    /// embedding（文本向量化）——由模型提供方声明，消费者按此路由 embedding 请求。
    #[serde(rename = "embedding")]
    Embedding {
        /// embedding：模型可接受的最大输入上下文长度（可选；None 表示提供方未声明）。
        #[serde(rename = "contextWindow", default)]
        context_window: Option<u32>,
        /// embedding：向量维度（可选；None 表示提供方未声明，用于校验向量一致性）。
        #[serde(rename = "dimensions", default)]
        dimensions: Option<u32>,
        /// embedding 模型推荐的相似度计算方式（默认 Cosine）。
        #[serde(rename = "similarity")]
        #[serde(default)]
        similarity: ModelSimilarity,
        /// 支持的请求级可选能力清单（provider 如实声明，消费者按能力传参）。
        #[serde(rename = "capabilities", default)]
        capabilities: Vec<EmbeddingCapability>,
    },
}

/// chat 模型支持的请求级可选能力——provider 在 list_models 如实声明，
/// 消费者按能力传参；能力不匹配的请求返回 `ModelError::InvalidRequest`，不静默忽略。
///
/// 前向兼容：本枚举随宿主演进新增变体（如 `tools`），旧版消费者反序列化不得整表失败，
/// 故未知取值落到 `Unknown`；消费方把 `Unknown` 当作「未声明该能力」处理（等价于不支持）。
/// 使用范围：`ModelKind::Chat::capabilities` 与模型条目配置（`chat_capabilities`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatCapability {
    /// 支持深度思考档位（`reasoning_effort`: none/low/medium/high）。
    #[serde(rename = "reasoning")]
    Reasoning,
    /// 支持工具调用（请求携带 `tools`，响应返回 `tool_calls`）。
    #[serde(rename = "tools")]
    Tools,
    /// 未知能力（序列化键 `unknown`）——仅由反序列化未知取值产生，
    /// 宿主自身不会声明它；消费方按「未声明」处理。
    #[serde(rename = "unknown")]
    #[serde(other)]
    Unknown,
}

/// embedding 模型支持的请求级可选能力——provider 在 list_models 如实声明，
/// 消费者按能力传参；能力不匹配的请求返回 `ModelError::InvalidRequest`，不静默忽略。
///
/// 前向兼容：同 `ChatCapability`——未知取值落到 `Unknown`，消费方按「未声明」处理。
/// 使用范围：`ModelKind::Embedding::capabilities`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EmbeddingCapability {
    /// 支持输出维度裁剪（`dimensions`，matryoshka 类模型）。
    #[serde(rename = "outputDimensions")]
    OutputDimensions,
    /// 未知能力（序列化键 `unknown`）——仅由反序列化未知取值产生，
    /// 宿主自身不会声明它；消费方按「未声明」处理。
    #[serde(rename = "unknown")]
    #[serde(other)]
    Unknown,
}

/// embedding 模型推荐的 相似度计算方式（消费者按此选择公式；仅 embedding 模型有意义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ModelSimilarity {
    /// 余弦相似度；稠密 embedding 惯例。
    #[default]
    #[serde(rename = "cosine")]
    Cosine,
    /// 点积；未归一化向量或稀疏向量的常见选择。
    #[serde(rename = "dotProduct")]
    DotProduct,
    /// 欧氏距离；以负距离作为相似度。
    #[serde(rename = "euclidean")]
    Euclidean,
    /// 未知相似度算法（序列化键 `unknown`）——仅由反序列化未知取值产生，
    /// 宿主自身不会声明它；调用 `similarity` 时返回 `InvalidRequest`。
    #[serde(rename = "unknown")]
    #[serde(other)]
    Unknown,
}

/// 模型元数据——提供方模型清单中的一条。
///
/// 由提供方 list_models 产出，经 host/model.list 下发消费者；
/// 种类专属配置收拢在 `kind` 变体内，序列化时平铺到顶层。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    /// 全局唯一模型 id：`{provider}/{model}`，如 `openai/gpt-4o-mini`、`ollama/qwen3:8b`。
    /// 消费者按此 id 调用，宿主按前缀路由到提供方。
    #[serde(rename = "modelId")]
    pub model_id: String,
    /// 显示名（如 "Qwen3 8B"）。
    #[serde(rename = "name")]
    pub name: String,
    /// 模型种类及种类专属规格配置。
    #[serde(flatten)]
    pub kind: ModelKind,
    /// 提供方标识（"openai" / "ollama" / 插件 id，与 model_id 前缀一致）。
    #[serde(rename = "provider")]
    pub provider: String,
    /// 提供方显示名（用户配置的别名，如 "DeepSeek"；空串时由消费方回退到 `provider`）。
    #[serde(rename = "providerName", default)]
    pub provider_name: String,
}

/// 模型深度思考块：用于在多轮工具调用之间原样透传推理过程（如 Anthropic extended thinking）。
///
/// 前向兼容：未知思考块类型反序列化落入 `Unknown`，消费方按忽略/透传处理。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ModelThinkingBlock {
    /// 明文思考块及其签名（Anthropic 多轮工具回传要求 `signature` 原样返回）。
    #[serde(rename = "thinking")]
    Thinking {
        /// 思考正文文本。
        #[serde(rename = "thinking", default)]
        thinking: String,
        /// 提供方颁发的签名，用于多轮回传校验。
        #[serde(rename = "signature", default)]
        signature: String,
    },
    /// 加密脱敏思考块（`redacted_thinking`）。
    #[serde(rename = "redactedThinking")]
    Redacted {
        /// 提供方返回的不透明加密载荷，多轮回传时原样携带。
        #[serde(rename = "data", default)]
        data: String,
    },
    /// 未知思考块类型（序列化键 `unknown`；前向兼容兜底）。
    #[serde(rename = "unknown")]
    #[serde(other)]
    Unknown,
}

/// 模型调用统一错误。
#[derive(Debug, Clone, thiserror::Error)]
pub enum ModelError {
    /// 提供方不支持该操作（如 ONNX 后端无 chat 能力）。
    #[error("模型提供方不支持该操作")]
    NotSupported,
    /// model_id 不存在于任何提供方。
    #[error("模型不存在: {0}")]
    ModelNotFound(String),
    /// 提供方不可达或未就绪（如 Ollama 未启动、模型未下载）。
    #[error("模型提供方不可用: {0}")]
    ProviderUnavailable(String),
    /// 请求载荷非法。
    #[error("请求参数非法: {0}")]
    InvalidRequest(String),
    /// 网络/传输失败。
    #[error("模型传输失败: {0}")]
    Transport(String),
    /// 内部错误：宿主执行模型任务时发生未归类故障（如并发任务 join 失败）。
    #[error("模型内部错误: {0}")]
    Internal(String),
}

/// 对话消息角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelChatRole {
    /// 系统提示消息，由 provider 作为 system 角色发送。
    #[serde(rename = "system")]
    System,
    /// 用户消息，由 provider 作为 user 角色发送。
    #[serde(rename = "user")]
    User,
    /// 助手历史消息，由 provider 作为 assistant 角色发送。
    #[serde(rename = "assistant")]
    Assistant,
    /// 工具执行结果消息，由 provider 作为 tool 角色发送；
    /// 携带 `tool_call_id` 关联对应的助手工具调用。
    #[serde(rename = "tool")]
    Tool,
}

impl Default for ModelChatRole {
    /// 返回缺失消息角色时使用的用户角色。
    fn default() -> Self {
        Self::User
    }
}

/// 单次工具调用：由模型产出，调用方解析参数并执行同名工具。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelToolCall {
    /// 调用 id，用于把工具结果与调用配对；Ollama 不返回 id 时为空串。
    #[serde(rename = "id", default)]
    pub id: String,
    /// 工具名，与 `ModelTool.name` 匹配。
    #[serde(rename = "name", default)]
    pub name: String,
    /// 工具参数的 JSON 文本；允许不完整或非法，由执行方负责解析失败处理。
    #[serde(rename = "arguments", default)]
    pub arguments: String,
}

/// 可调用工具定义（扁平结构，provider 负责包装成各自的线格式）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelTool {
    /// 工具名。
    #[serde(rename = "name", default)]
    pub name: String,
    /// 工具用途说明，供模型判断何时调用。
    #[serde(rename = "description", default)]
    pub description: String,
    /// 参数的 JSON Schema。
    #[serde(rename = "parameters", default)]
    pub parameters: serde_json::Value,
}

/// 对话消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelChatMessage {
    /// 消息角色，必须是 system、user、assistant 或 tool。
    #[serde(rename = "role", default)]
    pub role: ModelChatRole,
    /// 消息文本；允许为空（如仅携带工具调用的助手消息），由 provider 负责转换。
    #[serde(rename = "content", default)]
    pub content: String,
    /// 助手消息发起的工具调用；仅 assistant 角色的工具调用轮次非空。
    #[serde(rename = "toolCalls", default)]
    pub tool_calls: Vec<ModelToolCall>,
    /// 工具结果消息对应的调用 id；仅 tool 角色使用。
    #[serde(rename = "toolCallId", default)]
    pub tool_call_id: Option<String>,
    /// 助手消息携带的深度思考块（用于多轮工具调用原样回传，如 Anthropic thinking/redacted_thinking）。
    #[serde(rename = "thinkingBlocks", default)]
    pub thinking_blocks: Vec<ModelThinkingBlock>,
}

impl ModelChatMessage {
    /// 构造纯文本消息（无工具与思考块字段）。
    pub fn text(role: ModelChatRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            thinking_blocks: Vec::new(),
        }
    }
}

/// chat 请求：model_id 指定模型，宿主按前缀路由到提供方。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelChatRequest {
    /// 当前模型清单中的全局 model id；缺失或空值由宿主入口拒绝。
    #[serde(rename = "modelId", default)]
    pub model_id: String,
    /// 按顺序排列的对话消息；缺失时使用空列表并由 provider 处理。
    #[serde(rename = "messages", default)]
    pub messages: Vec<ModelChatMessage>,
    /// 请求级温度覆盖值；None 表示使用模型配置默认值。
    #[serde(rename = "temperature", default)]
    pub temperature: Option<f32>,
    /// 请求级最大输出 token 覆盖值；None 表示使用模型配置默认值。
    #[serde(rename = "maxTokens", default)]
    pub max_tokens: Option<u32>,
    /// 深度思考档位；None 表示使用模型配置默认值。
    #[serde(rename = "reasoningEffort", default)]
    pub reasoning_effort: Option<String>,
    /// 本次请求开放给模型的工具清单；空表示纯文本对话。
    /// 模型须声明 `ChatCapability::Tools`，否则 provider 返回 InvalidRequest。
    #[serde(rename = "tools", default)]
    pub tools: Vec<ModelTool>,
    /// 可选会话标识：多轮对话消费方传入稳定 ID（如 Ask AI 的会话 UUID），
    /// 供需要会话亲和性与提示词缓存路由的提供方（如 OpenCode Console / Go）透传；
    /// 缺失或为空时由需要该头的提供方按单次请求兜底生成。
    #[serde(rename = "sessionId", default)]
    pub session_id: Option<String>,
}

/// token 用量统计（可选返回）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelTokenUsage {
    /// 输入 token 数量；未知时为 0。
    #[serde(rename = "inputTokens", default)]
    pub input_tokens: u32,
    /// 输出 token 数量；未知时为 0。
    #[serde(rename = "outputTokens", default)]
    pub output_tokens: u32,
    /// 输入与输出 token 总数；未知时为 0。
    #[serde(rename = "totalTokens", default)]
    pub total_tokens: u32,
}

/// chat 响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelChatResponse {
    /// 实际响应对应的全局 model id。
    #[serde(rename = "modelId", default)]
    pub model_id: String,
    /// 模型生成的文本内容；无文本时为空字符串。
    #[serde(rename = "content", default)]
    pub content: String,
    /// provider 返回的结束原因；None 表示未提供。
    #[serde(rename = "finishReason", default)]
    pub finish_reason: Option<String>,
    /// provider 返回的 token 用量；None 表示未提供。
    #[serde(rename = "usage", default)]
    pub usage: Option<ModelTokenUsage>,
    /// 模型请求的工具调用；空表示模型直接给出了文本答复。
    #[serde(rename = "toolCalls", default)]
    pub tool_calls: Vec<ModelToolCall>,
    /// 模型返回的深度思考块（非思考模型或不支持的提供方为空列表）。
    #[serde(rename = "thinkingBlocks", default)]
    pub thinking_blocks: Vec<ModelThinkingBlock>,
}

/// 单条 input 的模板填充参数——命名语义字段，字段名即模板占位符名。
///
/// 调用方只声明这条文本有什么元数据（如标题），不感知宿主如何拼模板；
/// 模型档案模板通过命名占位符引用字段（如 gemma 文档侧 `title: {title:none} | text: {0}`），
/// 未提供的字段按占位符默认值回退。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingTemplateArgs {
    /// 文档标题（模板占位符 `{title}`）；None = 无标题。
    #[serde(rename = "title", default)]
    pub title: Option<String>,
}

/// 语义任务类型：跨模型统一的任务抽象，嵌入模型按此选择输入模板。
///
/// 序列化名为 IPC 契约中的 `taskType` 字符串（`ModelEmbeddingRequest.task_type`），
/// 由类型系统强制只能传合法值——未知字符串在反序列化时直接失败，不进入宿主。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SemanticTask {
    /// 检索文档（候选侧；多数模型裸传或加标题模板）。
    #[serde(rename = "retrieval_document")]
    RetrievalDocument,
    /// 检索查询（查询侧；多数模型加任务前缀）。
    #[serde(rename = "retrieval_query")]
    RetrievalQuery,
    /// 句子/文档语义相似度。
    #[serde(rename = "semantic_similarity")]
    SemanticSimilarity,
    /// 文本分类。
    #[serde(rename = "classification")]
    Classification,
    /// 文本聚类。
    #[serde(rename = "clustering")]
    Clustering,
    /// 裸文本直传（无任务模板）：输入原样透传，不套任何前缀。
    ///
    /// 用于模板反而干扰语义的模型（如部分 qwen3-embedding 对泛化查询
    /// 裸文本语义分更准）；等效于无模板裸传，但以显式任务声明通过契约校验。
    #[serde(rename = "plain_text")]
    PlainText,
}

impl SemanticTask {
    /// 语义任务的序列化名（与 serde rename 一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            SemanticTask::RetrievalDocument => "retrieval_document",
            SemanticTask::RetrievalQuery => "retrieval_query",
            SemanticTask::SemanticSimilarity => "semantic_similarity",
            SemanticTask::Classification => "classification",
            SemanticTask::Clustering => "clustering",
            SemanticTask::PlainText => "plain_text",
        }
    }
}

/// embedding 请求：批量向量化（输入列表，一一对应返回）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEmbeddingRequest {
    /// 当前模型清单中的 embedding model id；缺失或空值由宿主入口拒绝。
    #[serde(rename = "modelId", default)]
    pub model_id: String,
    /// 待向量化文本列表；缺失时使用空列表。
    #[serde(rename = "input", default)]
    pub input: Vec<String>,
    /// 与 input 一一对应的模板填充参数；长度不足的项视为无额外参数（多余项忽略）。
    #[serde(rename = "templateArgs", default)]
    pub template_args: Option<Vec<EmbeddingTemplateArgs>>,
    /// 语义任务类型（枚举强制合法值）；宿主按模型档案翻译为输入模板。
    #[serde(rename = "taskType")]
    pub task_type: SemanticTask,
    /// 输出维度裁剪；None 表示使用模型原生维度。
    #[serde(rename = "dimensions", default)]
    pub dimensions: Option<u32>,
}

/// embedding 响应：与 input 一一对应的向量（是否归一化取决于 provider）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEmbeddingResponse {
    /// 实际响应对应的 embedding model id。
    #[serde(rename = "modelId", default)]
    pub model_id: String,
    /// 每个向量的维度；无向量时为 0。
    #[serde(rename = "dimensions", default)]
    pub dimensions: u32,
    /// 与请求 input 一一对应的向量列表；缺失时使用空列表。
    #[serde(rename = "vectors", default)]
    pub vectors: Vec<Vec<f32>>,
}

/// embedding 相似度请求：一个查询向量与多个目标向量两两计算相似度。
///
/// 向量必须同维度（由宿主校验）；维度不一致返回 InvalidRequest。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSimilarityRequest {
    /// 用于计算相似度的 embedding model id（仅用于取模型相似度公式）。
    #[serde(rename = "modelId", default)]
    pub model_id: String,
    /// 查询向量（单个）。
    #[serde(rename = "query", default)]
    pub query: Vec<f32>,
    /// 目标向量列表（与 query 两两计算，结果一一对应）。
    #[serde(rename = "targets", default)]
    pub targets: Vec<Vec<f32>>,
}

/// embedding 相似度响应：查询向量与每个目标向量的相似度（顺序与 targets 一致）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSimilarityResponse {
    /// 实际响应对应的 embedding model id。
    #[serde(rename = "modelId", default)]
    pub model_id: String,
    /// 与 targets 一一对应的相似度列表。
    #[serde(rename = "similarities", default)]
    pub similarities: Vec<f32>,
}

/// 流式输出分块（宿主内部及跨进程 `plugin/model.stream_chunk` 共享线格式）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum ModelStreamChunk {
    /// 增量文本。
    #[serde(rename = "delta")]
    Delta(String),
    /// 本轮流式响应聚合完成后的深度思考块（通常在工具调用或 Done 之前发出）。
    #[serde(rename = "thinkingBlocks")]
    ThinkingBlocks(Vec<ModelThinkingBlock>),
    /// 本轮流式响应聚合完成后的工具调用列表（通常在 Done 之前发出一次）。
    #[serde(rename = "toolCalls")]
    ToolCalls(Vec<ModelToolCall>),
    /// 流结束（含结束原因）。
    #[serde(rename = "done")]
    Done {
        /// 提供方返回的结束原因；`None` 表示未提供。
        #[serde(rename = "finishReason", default)]
        finish_reason: Option<String>,
    },
    /// 流中途出错。
    #[serde(rename = "error")]
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 未知能力取值不得导致整表反序列化失败（前向兼容契约：新宿主 + 旧 SDK）。
    #[test]
    fn unknown_capabilities_are_tolerated() {
        let chat: Vec<ChatCapability> =
            serde_json::from_str(r#"["reasoning","tools","futureCapability"]"#).unwrap();
        assert_eq!(
            chat,
            vec![
                ChatCapability::Reasoning,
                ChatCapability::Tools,
                ChatCapability::Unknown
            ]
        );
        let embedding: Vec<EmbeddingCapability> =
            serde_json::from_str(r#"["outputDimensions","futureCapability"]"#).unwrap();
        assert_eq!(
            embedding,
            vec![
                EmbeddingCapability::OutputDimensions,
                EmbeddingCapability::Unknown
            ]
        );
    }

    /// host/model.list 载荷含未知能力时，ModelInfo 整体仍可反序列化（旧插件不因此停摆）。
    #[test]
    fn model_info_with_unknown_capability_deserializes() {
        let info: ModelInfo = serde_json::from_str(
            r#"{"modelId":"ollama/qwen3:8b","name":"Qwen3 8B","provider":"ollama",
                "kind":"chat","contextWindow":32768,"supportsStream":true,
                "capabilities":["reasoning","futureCapability"]}"#,
        )
        .unwrap();
        let ModelKind::Chat { capabilities, .. } = &info.kind else {
            panic!("kind 为 chat 时应解析为 ModelKind::Chat");
        };
        assert_eq!(
            capabilities,
            &vec![ChatCapability::Reasoning, ChatCapability::Unknown]
        );
    }

    /// 未知相似度取值不得导致整表反序列化失败（前向兼容契约：新宿主 + 旧 SDK）。
    #[test]
    fn unknown_similarity_is_tolerated() {
        let sim: ModelSimilarity = serde_json::from_str(r#""manhattan""#).unwrap();
        assert_eq!(sim, ModelSimilarity::Unknown);

        let info: ModelInfo = serde_json::from_str(
            r#"{"modelId":"openai/text-embedding-3-small","name":"Embedding 3","provider":"openai",
                "kind":"embedding","dimensions":1536,"similarity":"manhattan"}"#,
        )
        .unwrap();
        let ModelKind::Embedding { similarity, .. } = info.kind else {
            panic!("kind 为 embedding 时应解析为 ModelKind::Embedding");
        };
        assert_eq!(similarity, ModelSimilarity::Unknown);
    }

    /// 缺失 providerName 字段的旧载荷必须能反序列化并将 provider_name 回落为空字符串。
    #[test]
    fn model_info_without_provider_name_deserializes_to_empty_string() {
        let info: ModelInfo = serde_json::from_str(
            r#"{"modelId":"openai/gpt-4o","name":"gpt-4o","provider":"openai","kind":"chat","supportsStream":true,"capabilities":[]}"#,
        )
        .unwrap();
        assert_eq!(info.provider_name, "");
    }

    /// 思考块与流式分片序列化往返，且未知思考块类型前向兼容落入 `Unknown`。
    #[test]
    fn thinking_blocks_and_stream_chunk_roundtrip_and_tolerate_unknown() {
        let chunk = ModelStreamChunk::ThinkingBlocks(vec![
            ModelThinkingBlock::Thinking {
                thinking: "step 1".into(),
                signature: "sig-abc".into(),
            },
            ModelThinkingBlock::Redacted { data: "enc".into() },
        ]);
        let val = serde_json::to_value(&chunk).unwrap();
        assert_eq!(val["type"], "thinkingBlocks");
        let back: ModelStreamChunk = serde_json::from_value(val).unwrap();
        assert!(matches!(back, ModelStreamChunk::ThinkingBlocks(blocks) if blocks.len() == 2));

        let unknown: ModelThinkingBlock =
            serde_json::from_str(r#"{"type":"futureBlock"}"#).unwrap();
        assert_eq!(unknown, ModelThinkingBlock::Unknown);

        let done = ModelStreamChunk::Done {
            finish_reason: Some("stop".into()),
        };
        let done_val = serde_json::to_value(&done).unwrap();
        assert_eq!(
            done_val,
            serde_json::json!({"type": "done", "data": {"finishReason": "stop"}})
        );
    }

    /// 缺失 sessionId 字段的旧版对话请求可正常反序列化回落为 None；序列化时完整输出 sessionId 字段。
    #[test]
    fn model_chat_request_session_id_defaults_and_roundtrips() {
        let legacy: ModelChatRequest = serde_json::from_str(
            r#"{"modelId":"opencode-go/glm-5.1","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .unwrap();
        assert_eq!(legacy.session_id, None);
        let legacy_val = serde_json::to_value(&legacy).unwrap();
        assert!(
            legacy_val
                .get("sessionId")
                .is_some_and(serde_json::Value::is_null),
            "None 时 sessionId 必须序列化为 null 而非跳过: {legacy_val}"
        );

        let with_session = ModelChatRequest {
            session_id: Some("conv-42".to_string()),
            ..legacy
        };
        let with_val = serde_json::to_value(&with_session).unwrap();
        assert_eq!(with_val["sessionId"], "conv-42");
        let decoded: ModelChatRequest = serde_json::from_value(with_val).unwrap();
        assert_eq!(decoded.session_id.as_deref(), Some("conv-42"));
    }
}
