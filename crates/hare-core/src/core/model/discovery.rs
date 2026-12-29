//! 远端模型服务连接探测与模型清单发现服务。
//!
//! 网络探测全部收敛在 `hare-core`，经 `ModelManager` 暴露给宿主设置页使用；
//! GPUI 视图层禁止直接发起 `reqwest` / `ollama-rs` 请求。

use super::anthropic_provider::{anthropic_endpoint, apply_anthropic_auth};
use super::settings::{AnthropicAuthMode, ProviderProtocol, default_chat_capabilities};
use super::{
    BoundedBodyError, MAX_MODEL_RESPONSE_BYTES, MODEL_CONNECT_TIMEOUT, MODEL_HTTP_USER_AGENT,
    read_bounded_response_text,
};
use futures_util::stream::{self, StreamExt};
use hare_plugin_api::services::model::ChatCapability;
use ollama_rs::Ollama;
use ollama_rs::error::OllamaError;
use ollama_rs::models::ModelInfo as OllamaModelInfo;
use reqwest::Client as HttpClient;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// 连通性测试及列表拉取的总请求超时上限（8 秒）。
const DISCOVERY_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// 单个 Ollama `/api/show` 详情探测的超时上限（5 秒）。
const OLLAMA_SHOW_TIMEOUT: Duration = Duration::from_secs(5);
/// Ollama `/api/show` 有界并发上限（避免多模型时瞬时打满本地服务）。
const OLLAMA_SHOW_CONCURRENCY: usize = 4;

/// 模型发现与连接探测复用的共享 HTTP 客户端（全局单实例共享连接池与超时配置）。
static DISCOVERY_HTTP_CLIENT: LazyLock<Result<HttpClient, String>> = LazyLock::new(|| {
    crate::ensure_rustls_ring_provider();
    HttpClient::builder()
        .user_agent(MODEL_HTTP_USER_AGENT)
        .connect_timeout(MODEL_CONNECT_TIMEOUT)
        .timeout(DISCOVERY_REQUEST_TIMEOUT)
        .build()
        .map_err(|e| format!("创建模型发现 HTTP 客户端失败: {e}"))
});

/// 获取进程内共享的模型发现 HTTP 客户端引用。
/// 返回：复用连接池的 `reqwest::Client` 引用；底层初始化失败时返回可读中文错误。
fn shared_discovery_http_client() -> Result<&'static HttpClient, String> {
    DISCOVERY_HTTP_CLIENT.as_ref().map_err(Clone::clone)
}

/// 提供商连接测试结果语义：区分「成功拉取模型清单」与「端点可达但不提供 `/models` 列表」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionTestOutcome {
    /// 成功拉取到远端可用模型清单。
    ModelsListed {
        /// 远端服务返回的可用去重模型数量。
        count: usize,
    },
    /// 端点可达且未被 401/403 拒绝，但服务端未开放 `/models` 列表接口（HTTP 404/405）。
    ListingUnsupported,
}

/// 提供商连接测试结果（未持久化状态，仅供 UI 实时展示反馈）。
///
/// 由 `test_provider_connection` 返回，用于告知用户端点可达性、模型数量或列表不支持提示及探测耗时。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionTestResult {
    /// 探测请求总往返耗时（毫秒）。
    pub latency_ms: u64,
    /// 探测结果语义（成功列出模型或端点不开放列表）。
    pub outcome: ConnectionTestOutcome,
}

/// 从远端拉取模型清单的结构化错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FetchModelsError {
    /// 服务端点未开放 `/models` 列表接口（HTTP 404/405），消费方可降级为推荐模型或手动添加。
    #[error("该服务端点不提供自动获取模型列表接口（HTTP 404/405）")]
    ListingUnsupported,
    /// 地址非法、超时、鉴权失败或网络/解析异常。
    #[error("{0}")]
    Failed(String),
}

/// 远端发现模型的建议种类 —— 用于「获取模型」弹窗初始归类。
///
/// 由 `fetch_remote_models` 依据服务端能力元数据或模型 ID 启发式推断，
/// 供 UI 勾选添加到配置时初始化 `Chat` 或 `Embedding` 条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveredModelKind {
    /// 对话 / 文本生成模型（默认归类）。
    Chat,
    /// 向量 / 嵌入模型（Embedding）。
    Embedding,
}

/// 远端探测到的单个模型元数据摘要。
///
/// 由 `fetch_remote_models` 产出，供 `ModelManager` 与 GPUI「获取模型」弹窗展示、筛选与同步元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    /// 远端模型原始标识（如 `"deepseek-chat"`、`"anthropic/claude-3.5-sonnet"`、`"qwen3:8b"`），非空。
    pub name: String,
    /// 建议的模型种类（Chat 或 Embedding）。
    pub suggested_kind: DiscoveredModelKind,
    /// 探测到的最大上下文长度（仅 Ollama `/api/show` 声明且大于 0 时有值；`None` 表示服务未声明）。
    pub context_length: Option<u32>,
    /// 探测到的原生向量维度（仅 Ollama embedding 模型声明且大于 0 时有值；`None` 表示未声明）。
    pub dimensions: Option<u32>,
    /// 建议的 chat 能力清单（仅对 Chat 模型有意义；Embedding 模型返回空列表）。
    pub chat_capabilities: Vec<ChatCapability>,
}

/// OpenAI 兼容 `/models` 响应的最小解析结构。
///
/// 仅限 `core::model::discovery` 解析远端模型列表使用，避免将服务端可选元数据字段绑定到 SDK 类型。
#[derive(Debug, Deserialize)]
struct ModelsResponse {
    /// 服务端返回的模型条目列表；字段缺失时视为空列表。
    #[serde(rename = "data", default)]
    data: Vec<ModelItem>,
}

/// OpenAI 兼容 `/models` 响应中的单条模型记录。
///
/// 仅限 `core::model::discovery` 使用；`id` 为空或全空白的条目会被过滤。
#[derive(Debug, Deserialize)]
struct ModelItem {
    /// provider 内部模型名称（如 `"deepseek-chat"`、`"anthropic/claude-3.5-sonnet"`）。
    #[serde(rename = "id", default)]
    id: String,
}

/// 依据模型 id 启发式判定是否为 embedding 模型。
///
/// OpenAI 兼容 `/models` 不返回能力标签，只能按命名约定启发式归类；用户可在添加或编辑时手动修改。
/// 参数：`id` - 模型原始标识（允许含大小写、命名空间前缀或 `:tag` 后缀）。
/// 返回：匹配主流 embedding / rerank / retrieval 命名特征时返回 `true`，否则返回 `false`。
pub fn is_embedding_model_id(id: &str) -> bool {
    let lowered = id.to_ascii_lowercase();
    lowered.contains("embedding")
        || lowered.contains("text-embed")
        || lowered.contains("-embed-")
        || lowered.ends_with("-embed")
        || lowered.starts_with("embed-")
        || lowered.contains("bge-")
        || lowered.contains("m3e")
        || lowered == "ada"
        || lowered.starts_with("ada-")
        || lowered.ends_with("-ada")
        || lowered.contains("similarity")
        || lowered.contains("rerank")
        || lowered.contains("retrieval")
}

/// 使用调用方传入的实时连接参数探测模型服务连通性（总超时 8 秒）。
///
/// 对 OpenAI 兼容与 Anthropic 协议，若 `/models` 返回 HTTP 404/405（部分套餐端点不开放列表接口），
/// 返回 `Ok(ConnectionTestResult { outcome: ListingUnsupported, .. })` 而非连接错误。
/// 参数：`protocol` - 接入协议类型；`base_url` - 服务根地址；`api_key` - 认证密钥（Ollama 忽略）；
///       `anthropic_auth` - Anthropic 协议鉴权头模式（非 Anthropic 协议忽略）。
/// 返回：成功返回 `ConnectionTestResult`；参数非法、超时、鉴权失败或网络/解析异常返回可读中文错误。
pub async fn test_provider_connection(
    protocol: ProviderProtocol,
    base_url: &str,
    api_key: &str,
    anthropic_auth: AnthropicAuthMode,
) -> Result<ConnectionTestResult, String> {
    let started_at = Instant::now();
    let outcome = match protocol {
        ProviderProtocol::OpenAiCompatible => {
            match request_openai_model_ids(base_url, api_key).await {
                Ok(names) => ConnectionTestOutcome::ModelsListed { count: names.len() },
                Err(FetchModelsError::ListingUnsupported) => {
                    ConnectionTestOutcome::ListingUnsupported
                }
                Err(FetchModelsError::Failed(msg)) => return Err(msg),
            }
        }
        ProviderProtocol::Anthropic => {
            match request_anthropic_model_ids(base_url, api_key, anthropic_auth).await {
                Ok(names) => ConnectionTestOutcome::ModelsListed { count: names.len() },
                Err(FetchModelsError::ListingUnsupported) => {
                    ConnectionTestOutcome::ListingUnsupported
                }
                Err(FetchModelsError::Failed(msg)) => return Err(msg),
            }
        }
        ProviderProtocol::Ollama => ConnectionTestOutcome::ModelsListed {
            count: request_ollama_model_names(base_url).await?.1.len(),
        },
    };
    let latency_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(ConnectionTestResult {
        latency_ms,
        outcome,
    })
}

/// 从远端模型服务拉取可选模型清单并补全建议种类、能力与上下文/维度元数据。
///
/// 参数：`protocol` - 接入协议类型；`base_url` - 服务根地址；`api_key` - 认证密钥；
///       `anthropic_auth` - Anthropic 协议鉴权头模式。
/// 返回：按模型 `name` 升序排列且去重后的 `Vec<DiscoveredModel>`；
/// 端点不开放 `/models`（404/405）返回 `FetchModelsError::ListingUnsupported`，其余异常返回 `FetchModelsError::Failed`。
pub async fn fetch_remote_models(
    protocol: ProviderProtocol,
    base_url: &str,
    api_key: &str,
    anthropic_auth: AnthropicAuthMode,
) -> Result<Vec<DiscoveredModel>, FetchModelsError> {
    match protocol {
        ProviderProtocol::OpenAiCompatible => {
            let names = request_openai_model_ids(base_url, api_key).await?;
            Ok(names
                .into_iter()
                .map(|name| {
                    let (suggested_kind, chat_capabilities) =
                        heuristic_kind_and_capabilities(&name);
                    DiscoveredModel {
                        name,
                        suggested_kind,
                        context_length: None,
                        dimensions: None,
                        chat_capabilities,
                    }
                })
                .collect())
        }
        ProviderProtocol::Anthropic => {
            let names = request_anthropic_model_ids(base_url, api_key, anthropic_auth).await?;
            Ok(names
                .into_iter()
                .map(|name| DiscoveredModel {
                    name,
                    suggested_kind: DiscoveredModelKind::Chat,
                    context_length: None,
                    dimensions: None,
                    chat_capabilities: default_chat_capabilities(),
                })
                .collect())
        }
        ProviderProtocol::Ollama => {
            let (client, names) = request_ollama_model_names(base_url)
                .await
                .map_err(FetchModelsError::Failed)?;
            let mut discovered: Vec<DiscoveredModel> = stream::iter(names)
                .map(|name| {
                    let client = client.clone();
                    async move {
                        let info = tokio::time::timeout(
                            OLLAMA_SHOW_TIMEOUT,
                            client.show_model_info(name.clone()),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok);
                        build_ollama_discovered_model(name, info)
                    }
                })
                .buffer_unordered(OLLAMA_SHOW_CONCURRENCY)
                .collect()
                .await;
            discovered.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(discovered)
        }
    }
}

/// 校验并规范化服务端点基础 URL：去除首尾空白、拒绝空串、要求 `http` 或 `https` 协议及有效主机名。
///
/// 参数：`base_url` - 用户输入的根地址字符串。
/// 返回：去除尾部 `/` 后的标准 URL 字符串；非法时返回可读中文错误说明。
pub(super) fn normalize_and_validate_base_url(base_url: &str) -> Result<String, String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err("服务地址不能为空，请填写以 http:// 或 https:// 开头的地址".to_string());
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|e| format!("服务地址格式无效（请使用 http:// 或 https:// 开头）: {e}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("服务地址仅支持 http:// 或 https:// 协议".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("服务地址缺少有效主机名".to_string());
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

/// 根据服务根地址与预构建 HTTP 客户端构造 Ollama 客户端，确保路径以 `/` 结尾以兼容反向代理子路径。
///
/// 参数：`base_url` - Ollama 服务根地址（自动裁剪首尾空白并校验 `http`/`https` 与有效主机名）；
///       `http_client` - 已配置连接/读写超时的可复用 `reqwest::Client`。
/// 返回：配置就绪的 `Ollama` 客户端；URL 非法时返回可读错误。
pub(super) fn build_ollama_client(
    base_url: &str,
    http_client: HttpClient,
) -> Result<Ollama, String> {
    let normalized = normalize_and_validate_base_url(base_url)?;
    let mut url =
        url::Url::parse(&normalized).map_err(|e| format!("Ollama 服务地址格式无效: {e}"))?;
    if !url.path().ends_with('/') {
        let with_slash = format!("{}/", url.path());
        url.set_path(&with_slash);
    }
    Ok(Ollama::builder()
        .url(url)
        .reqwest_client(http_client)
        .build())
}

/// 校验已裁剪的 API Key 是否仅含合法 HTTP 请求头可见 ASCII 字符（同时适配 `Bearer` 与 `x-api-key`）。
pub(super) fn validate_header_api_key(api_key: &str) -> Result<(), String> {
    if api_key.is_empty() {
        return Ok(());
    }
    let raw_valid = reqwest::header::HeaderValue::from_str(api_key)
        .ok()
        .is_some_and(|value| value.to_str().is_ok());
    let bearer_valid = reqwest::header::HeaderValue::from_str(&format!("Bearer {api_key}"))
        .ok()
        .is_some_and(|value| value.to_str().is_ok());
    if raw_valid && bearer_valid {
        Ok(())
    } else {
        Err("API Key 包含非法请求头字符（仅允许可见 ASCII）".to_string())
    }
}

/// 校验已裁剪的 OpenAI API Key 是否仅含合法 HTTP 请求头可见 ASCII 字符。
pub(super) fn validate_bearer_api_key(api_key: &str) -> Result<(), String> {
    validate_header_api_key(api_key)
}

/// 请求 OpenAI 兼容 `/models` 接口并返回去重排序后的模型 ID 列表（总超时 8 秒）。
///
/// 参数：`base_url` - 服务根地址；`api_key` - 可选认证密钥（为空或仅空白时不发 Bearer 头）。
/// 返回：去重升序排列的模型名称列表；HTTP 404/405 返回 `FetchModelsError::ListingUnsupported`，其余失败返回 `Failed`。
async fn request_openai_model_ids(
    base_url: &str,
    api_key: &str,
) -> Result<Vec<String>, FetchModelsError> {
    let normalized = normalize_and_validate_base_url(base_url).map_err(FetchModelsError::Failed)?;
    let trimmed_key = api_key.trim();
    validate_bearer_api_key(trimmed_key).map_err(FetchModelsError::Failed)?;
    let url = format!("{normalized}/models");
    let client = shared_discovery_http_client().map_err(FetchModelsError::Failed)?;

    let mut request = client.get(url);
    if !trimmed_key.is_empty() {
        request = request.bearer_auth(trimmed_key);
    }

    let body = tokio::time::timeout(DISCOVERY_REQUEST_TIMEOUT, async {
        let response = request.send().await.map_err(|e| {
            FetchModelsError::Failed(classify_reqwest_error(
                &e,
                ProviderProtocol::OpenAiCompatible,
            ))
        })?;
        let status = response.status().as_u16();
        if matches!(status, 404 | 405) {
            return Err(FetchModelsError::ListingUnsupported);
        }
        if !response.status().is_success() {
            return Err(FetchModelsError::Failed(classify_http_status_error(
                status,
                ProviderProtocol::OpenAiCompatible,
            )));
        }
        read_bounded_response_text(response, MAX_MODEL_RESPONSE_BYTES)
            .await
            .map_err(|e| match e {
                BoundedBodyError::Transport(err) => FetchModelsError::Failed(
                    classify_reqwest_error(&err, ProviderProtocol::OpenAiCompatible),
                ),
                BoundedBodyError::TooLarge { limit } => {
                    FetchModelsError::Failed(format!("模型列表响应体超过大小上限（{limit} 字节）"))
                }
            })
    })
    .await
    .map_err(|_| {
        FetchModelsError::Failed(
            "连接超时（超过 8 秒未响应），请检查服务地址与网络状态".to_string(),
        )
    })??;

    parse_openai_models_response(&body).map_err(FetchModelsError::Failed)
}

/// 请求 Anthropic `/v1/models` 接口并返回去重排序后的模型 ID 列表（总超时 8 秒）。
///
/// 遵循 `/v1` 路径去重规则与严格互斥鉴权头；HTTP 404/405 返回 `FetchModelsError::ListingUnsupported`。
async fn request_anthropic_model_ids(
    base_url: &str,
    api_key: &str,
    anthropic_auth: AnthropicAuthMode,
) -> Result<Vec<String>, FetchModelsError> {
    let normalized = normalize_and_validate_base_url(base_url).map_err(FetchModelsError::Failed)?;
    let url = anthropic_endpoint(&normalized, "/models");
    let client = shared_discovery_http_client().map_err(FetchModelsError::Failed)?;
    let request = apply_anthropic_auth(client.get(url), api_key, anthropic_auth)
        .map_err(FetchModelsError::Failed)?;

    let body = tokio::time::timeout(DISCOVERY_REQUEST_TIMEOUT, async {
        let response = request.send().await.map_err(|e| {
            FetchModelsError::Failed(classify_reqwest_error(&e, ProviderProtocol::Anthropic))
        })?;
        let status = response.status().as_u16();
        if matches!(status, 404 | 405) {
            return Err(FetchModelsError::ListingUnsupported);
        }
        if !response.status().is_success() {
            return Err(FetchModelsError::Failed(classify_http_status_error(
                status,
                ProviderProtocol::Anthropic,
            )));
        }
        read_bounded_response_text(response, MAX_MODEL_RESPONSE_BYTES)
            .await
            .map_err(|e| match e {
                BoundedBodyError::Transport(err) => FetchModelsError::Failed(
                    classify_reqwest_error(&err, ProviderProtocol::Anthropic),
                ),
                BoundedBodyError::TooLarge { limit } => {
                    FetchModelsError::Failed(format!("模型列表响应体超过大小上限（{limit} 字节）"))
                }
            })
    })
    .await
    .map_err(|_| {
        FetchModelsError::Failed(
            "连接超时（超过 8 秒未响应），请检查服务地址与网络状态".to_string(),
        )
    })??;

    parse_openai_models_response(&body).map_err(FetchModelsError::Failed)
}

/// 请求 Ollama `/api/tags` 接口并返回客户端实例与去重排序后的模型名称列表（总超时 8 秒）。
///
/// 参数：`base_url` - Ollama 服务根地址。
/// 返回：`(Ollama 客户端, 升序去重模型名列表)`；地址非法、超时或通信/解析异常返回可读中文错误。
async fn request_ollama_model_names(base_url: &str) -> Result<(Ollama, Vec<String>), String> {
    let http_client = shared_discovery_http_client()?.clone();
    let client = build_ollama_client(base_url, http_client)?;
    let local_models = tokio::time::timeout(DISCOVERY_REQUEST_TIMEOUT, client.list_local_models())
        .await
        .map_err(|_| "连接超时（超过 8 秒未响应），请检查 Ollama 服务状态与网络".to_string())?
        .map_err(classify_ollama_error)?;

    let unique: BTreeSet<String> = local_models
        .into_iter()
        .map(|model| model.name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect();
    Ok((client, unique.into_iter().collect()))
}

/// 解析 OpenAI 兼容 `/models` 响应 JSON，去重、过滤空模型名并按字典序升序排列。
///
/// 参数：`body` - `/models` 端点的原始 JSON 响应文本。
/// 返回：去重升序排列的非空模型 id 列表；JSON 反序列化失败返回可读中文错误。
fn parse_openai_models_response(body: &str) -> Result<Vec<String>, String> {
    let parsed: ModelsResponse = serde_json::from_str(body)
        .map_err(|e| format!("解析模型列表失败（响应格式不符合 OpenAI `/models` 规范）: {e}"))?;
    let unique: BTreeSet<String> = parsed
        .data
        .into_iter()
        .map(|item| item.id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    Ok(unique.into_iter().collect())
}

/// 从 Ollama `/api/show` 的 `model_info` 映射中按后缀提取正整数元数据字段。
///
/// 参数：`model_info` - Ollama 模型元数据键值表；`suffix` - 键名后缀（如 `".context_length"`、 `".embedding_length"`）。
/// 返回：首个匹配且可安全转为非零 `u32` 的数值；缺失或非正整数返回 `None`。
fn extract_model_info_u32(
    model_info: &serde_json::Map<String, serde_json::Value>,
    suffix: &str,
) -> Option<u32> {
    model_info
        .iter()
        .find(|(key, _)| key.ends_with(suffix))
        .and_then(|(_, value)| value.as_u64())
        .and_then(|value| u32::try_from(value).ok())
        .filter(|&value| value > 0)
}

/// 将 Ollama `/api/show` 的 `capabilities` 字符串列表映射为模型种类与 chat 能力清单。
///
/// 参数：`capabilities` - Ollama 服务端返回的模型能力标签切片。
/// 返回：`(建议种类, 建议 chat 能力列表)`；含 `"embedding"` 归类为向量模型并清空 chat 能力，
/// 非空且不含 `"embedding"` 时仅勾选显式声明的 `"thinking"` / `"tools"`，空切片回落为默认 chat 能力 `[Reasoning, Tools]`。
fn map_ollama_capabilities(capabilities: &[String]) -> (DiscoveredModelKind, Vec<ChatCapability>) {
    if capabilities.iter().any(|cap| cap == "embedding") {
        return (DiscoveredModelKind::Embedding, Vec::new());
    }
    if capabilities.is_empty() {
        return (DiscoveredModelKind::Chat, default_chat_capabilities());
    }
    let mut chat_capabilities = Vec::new();
    if capabilities.iter().any(|cap| cap == "thinking") {
        chat_capabilities.push(ChatCapability::Reasoning);
    }
    if capabilities.iter().any(|cap| cap == "tools") {
        chat_capabilities.push(ChatCapability::Tools);
    }
    (DiscoveredModelKind::Chat, chat_capabilities)
}

/// 基于模型 ID 启发式推断模型种类与默认 chat 能力清单。
///
/// 参数：`name` - 远端模型原始标识。
/// 返回：`(建议种类, 建议 chat 能力列表)`；命中 embedding 特征词返回 `(Embedding, [])`，否则返回 `(Chat, 默认 chat 能力)`。
fn heuristic_kind_and_capabilities(name: &str) -> (DiscoveredModelKind, Vec<ChatCapability>) {
    if is_embedding_model_id(name) {
        (DiscoveredModelKind::Embedding, Vec::new())
    } else {
        (DiscoveredModelKind::Chat, default_chat_capabilities())
    }
}

/// 结合 Ollama `/api/show` 响应构造单条 `DiscoveredModel`；详情查询失败时按模型名启发式兜底。
///
/// 参数：`name` - Ollama 模型名称；`info` - `/api/show` 返回的详情（超时或出错时为 `None`）。
/// 返回：填充建议种类、上下文长度、向量维度（仅 Embedding 模型）与能力列表的 `DiscoveredModel`。
fn build_ollama_discovered_model(name: String, info: Option<OllamaModelInfo>) -> DiscoveredModel {
    let Some(info) = info else {
        let (suggested_kind, chat_capabilities) = heuristic_kind_and_capabilities(&name);
        return DiscoveredModel {
            name,
            suggested_kind,
            context_length: None,
            dimensions: None,
            chat_capabilities,
        };
    };
    let (suggested_kind, chat_capabilities) = if info.capabilities.is_empty() {
        heuristic_kind_and_capabilities(&name)
    } else {
        map_ollama_capabilities(&info.capabilities)
    };
    let context_length = extract_model_info_u32(&info.model_info, ".context_length");
    // Chat 模型的 `.embedding_length` 代表内部隐藏层维度而非向量输出维度，仅 Embedding 模型采集。
    let dimensions = match suggested_kind {
        DiscoveredModelKind::Embedding => {
            extract_model_info_u32(&info.model_info, ".embedding_length")
        }
        DiscoveredModelKind::Chat => None,
    };
    DiscoveredModel {
        name,
        suggested_kind,
        context_length,
        dimensions,
        chat_capabilities,
    }
}

/// 将 HTTP 错误状态码分类为面向用户的可读排查提示。
///
/// 参数：`status_code` - 非 2xx HTTP 状态码；`protocol` - 当前探测使用的协议类型。
/// 返回：包含状态码及针对性排查建议的中文错误文本。
fn classify_http_status_error(status_code: u16, protocol: ProviderProtocol) -> String {
    match status_code {
        401 | 403 => format!(
            "鉴权被拒（HTTP {status_code}）：请检查 API Key 是否正确、已启用或具备访问权限"
        ),
        404 => match protocol {
            ProviderProtocol::OpenAiCompatible => {
                "接口返回 HTTP 404：未找到 `/models` 端点，请检查服务地址是否包含版本路径（如 `/v1`）"
                    .to_string()
            }
            ProviderProtocol::Anthropic => {
                "接口返回 HTTP 404：未找到 Anthropic `/v1/models` 端点，请检查服务地址是否正确"
                    .to_string()
            }
            ProviderProtocol::Ollama => {
                "接口返回 HTTP 404：未找到 Ollama `/api/tags` 端点，请检查服务地址是否为根路径（如 `http://localhost:11434`）"
                    .to_string()
            }
        },
        429 => "请求过于频繁（HTTP 429）：已被服务端限流，请稍后重试".to_string(),
        500..=599 => {
            format!("服务端内部错误（HTTP {status_code}）：请检查远端服务日志或稍后重试")
        }
        code => format!("服务端返回异常状态码 HTTP {code}"),
    }
}

/// 将 `reqwest::Error` 分类为面向用户的可读网络/响应错误说明。
///
/// 参数：`err` - `reqwest` 请求错误引用；`protocol` - 当前使用的协议类型。
/// 返回：按超时、连接失败、HTTP 状态码与响应解码细分的中文错误说明。
fn classify_reqwest_error(err: &reqwest::Error, protocol: ProviderProtocol) -> String {
    if err.is_timeout() {
        return "连接超时（超过 8 秒未响应），请检查服务地址与网络状态".to_string();
    }
    if err.is_connect() {
        return format!("无法连接到服务，请确认服务已启动且地址正确: {err}");
    }
    if let Some(status) = err.status() {
        return classify_http_status_error(status.as_u16(), protocol);
    }
    if err.is_decode() {
        return format!("响应解析失败（非预期格式）: {err}");
    }
    format!("请求模型服务失败: {err}")
}

/// 将 `ollama_rs::error::OllamaError` 分类为面向用户的可读中文错误说明。
///
/// 参数：`err` - Ollama 客户端返回的错误实例。
/// 返回：按网络不可达、超时、HTTP 状态码及 JSON 格式不匹配分类的可读中文错误。
fn classify_ollama_error(err: OllamaError) -> String {
    match err {
        OllamaError::ReqwestError(e) => {
            if e.is_timeout() {
                "连接超时（超过 8 秒未响应），请检查 Ollama 服务状态与网络".to_string()
            } else if e.is_connect() {
                format!("无法连接到 Ollama 服务，请确认服务已启动且地址正确: {e}")
            } else if let Some(status) = e.status() {
                classify_http_status_error(status.as_u16(), ProviderProtocol::Ollama)
            } else {
                format!("连接 Ollama 服务失败: {e}")
            }
        }
        OllamaError::JsonError(e) => {
            format!("解析 Ollama 响应失败（请确认目标地址为 Ollama 原生服务而非 `/v1` 端点）: {e}")
        }
        OllamaError::InternalError(e) => format!("Ollama 服务内部错误: {}", e.message),
        OllamaError::Other(msg) => {
            if msg.contains("404") {
                classify_http_status_error(404, ProviderProtocol::Ollama)
            } else {
                format!("Ollama 服务返回错误: {msg}")
            }
        }
        OllamaError::ToolCallError(e) => format!("Ollama 工具调用异常: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    /// 验证常见 embedding 模型命名与 chat 模型命名（含命名空间与 tag）的启发式分类准确性。
    #[test]
    fn is_embedding_model_id_classifies_common_names() {
        for embedding_id in [
            "text-embedding-3-small",
            "bge-m3",
            "nomic-embed-text",
            "qwen3-embedding:0.6b",
        ] {
            assert!(
                is_embedding_model_id(embedding_id),
                "{embedding_id} 应识别为 embedding"
            );
        }
        for chat_id in ["deepseek-chat", "anthropic/claude-3.5-sonnet", "qwen3:8b"] {
            assert!(
                !is_embedding_model_id(chat_id),
                "{chat_id} 不应识别为 embedding"
            );
        }
    }

    /// 验证 OpenAI `/models` 最小响应解析会过滤空 id、去重并按名称升序排列。
    #[test]
    fn parse_openai_models_response_deduplicates_and_sorts() {
        let payload = r#"{ "data": [{ "id": "b" }, { "id": "a" }, { "id": "a" }, { "id": "" }] }"#;
        let parsed = parse_openai_models_response(payload).unwrap();
        assert_eq!(parsed, vec!["a".to_string(), "b".to_string()]);
    }

    /// 验证 Ollama capabilities 映射逻辑：识别 embedding、tools/thinking 组合、显式无能力与空切片默认回退。
    #[test]
    fn map_ollama_capabilities_detects_embedding_tools_and_thinking() {
        assert_eq!(
            map_ollama_capabilities(&["embedding".to_string()]),
            (DiscoveredModelKind::Embedding, Vec::new())
        );
        assert_eq!(
            map_ollama_capabilities(&[
                "completion".to_string(),
                "tools".to_string(),
                "thinking".to_string()
            ]),
            (
                DiscoveredModelKind::Chat,
                vec![ChatCapability::Reasoning, ChatCapability::Tools]
            )
        );
        assert_eq!(
            map_ollama_capabilities(&["completion".to_string()]),
            (DiscoveredModelKind::Chat, Vec::new())
        );
        assert_eq!(
            map_ollama_capabilities(&[]),
            (
                DiscoveredModelKind::Chat,
                vec![ChatCapability::Reasoning, ChatCapability::Tools]
            )
        );
    }

    /// 验证 HTTP 状态码错误分类产生可执行的排查提示（401/403 提示鉴权问题，404 提示检查端点或版本路径）。
    #[test]
    fn classify_http_status_error_produces_actionable_reason() {
        let err_401 = classify_http_status_error(401, ProviderProtocol::OpenAiCompatible);
        assert!(err_401.contains("401") && err_401.contains("API Key"));

        let err_403 = classify_http_status_error(403, ProviderProtocol::OpenAiCompatible);
        assert!(err_403.contains("403") && err_403.contains("API Key"));

        let err_404_openai = classify_http_status_error(404, ProviderProtocol::OpenAiCompatible);
        assert!(err_404_openai.contains("404") && err_404_openai.contains("/v1"));

        let err_404_ollama = classify_http_status_error(404, ProviderProtocol::Ollama);
        assert!(err_404_ollama.contains("404") && err_404_ollama.contains("/api/tags"));
    }

    /// 验证空地址与非法协议地址在发起网络请求前即被拒绝。
    #[tokio::test]
    async fn discovery_rejects_empty_and_invalid_urls() {
        let empty = test_provider_connection(
            ProviderProtocol::OpenAiCompatible,
            "   ",
            "",
            AnthropicAuthMode::XApiKey,
        )
        .await;
        assert!(empty.is_err());

        let bad_scheme = fetch_remote_models(
            ProviderProtocol::Ollama,
            "ftp://localhost:11434",
            "",
            AnthropicAuthMode::XApiKey,
        )
        .await;
        assert!(matches!(bad_scheme, Err(FetchModelsError::Failed(_))));
    }

    /// 验证 OpenAI 兼容端点连通性测试与模型发现（含 Bearer 鉴权、401 分类、去重排序及类型推断）。
    #[tokio::test]
    async fn openai_connection_test_and_fetch_models_work_against_mock_server() {
        let seen_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let app = Router::new().route(
            "/v1/models",
            get({
                let seen_auth = Arc::clone(&seen_auth);
                move |headers: HeaderMap| {
                    let seen_auth = Arc::clone(&seen_auth);
                    async move {
                        let auth = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        assert_eq!(
                            headers
                                .get(axum::http::header::USER_AGENT)
                                .and_then(|v| v.to_str().ok()),
                            Some(crate::core::model::MODEL_HTTP_USER_AGENT)
                        );
                        seen_auth.lock().unwrap().push(auth.clone());
                        if auth.as_deref() == Some("Bearer bad-key") {
                            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "invalid"})));
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "object": "list",
                                "data": [
                                    { "id": "text-embedding-3-small" },
                                    { "id": "deepseek-chat" },
                                    { "id": "deepseek-chat" },
                                    { "id": "" }
                                ]
                            })),
                        )
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/v1/");

        tokio::select! {
            res = axum::serve(listener, app) => {
                panic!("mock OpenAI server exited early: {res:?}");
            }
            _ = async {
                let ok = test_provider_connection(
                    ProviderProtocol::OpenAiCompatible,
                    &base_url,
                    "sk-test",
                    AnthropicAuthMode::XApiKey,
                )
                .await
                .unwrap();
                assert_eq!(ok.outcome, ConnectionTestOutcome::ModelsListed { count: 2 });

                let models = fetch_remote_models(
                    ProviderProtocol::OpenAiCompatible,
                    &base_url,
                    "",
                    AnthropicAuthMode::XApiKey,
                )
                .await
                .unwrap();
                assert_eq!(models.len(), 2);
                assert_eq!(models[0].name, "deepseek-chat");
                assert_eq!(models[0].suggested_kind, DiscoveredModelKind::Chat);
                assert_eq!(
                    models[0].chat_capabilities,
                    vec![ChatCapability::Reasoning, ChatCapability::Tools]
                );
                assert_eq!(models[1].name, "text-embedding-3-small");
                assert_eq!(models[1].suggested_kind, DiscoveredModelKind::Embedding);
                assert!(models[1].chat_capabilities.is_empty());

                let auth_err = test_provider_connection(
                    ProviderProtocol::OpenAiCompatible,
                    &base_url,
                    "bad-key",
                    AnthropicAuthMode::XApiKey,
                )
                .await
                .unwrap_err();
                assert!(auth_err.contains("401"));

                let recorded = seen_auth.lock().unwrap().clone();
                assert_eq!(recorded[0].as_deref(), Some("Bearer sk-test"));
                assert_eq!(recorded[1], None);
            } => {}
        }
    }

    /// 验证 Ollama 端点连通性测试与 `/api/tags` + 并发 `/api/show` 模型详情补全。
    #[tokio::test]
    async fn ollama_connection_test_and_fetch_models_populate_metadata() {
        #[derive(Clone)]
        struct MockState;

        let app = Router::new()
            .route(
                "/api/tags",
                get(|| async {
                    Json(json!({
                        "models": [
                            { "name": "qwen3:8b", "modified_at": "2026-01-01T00:00:00Z", "size": 100 },
                            { "name": "bge-m3:latest", "modified_at": "2026-01-01T00:00:00Z", "size": 50 }
                        ]
                    }))
                }),
            )
            .route(
                "/api/show",
                post(|State(_): State<MockState>, Json(payload): Json<Value>| async move {
                    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
                    match name {
                        "qwen3:8b" => Json(json!({
                            "capabilities": ["completion", "tools", "thinking"],
                            "model_info": {
                                "qwen3.context_length": 40960,
                                "qwen3.embedding_length": 4096
                            }
                        })),
                        "bge-m3:latest" => Json(json!({
                            "capabilities": ["embedding"],
                            "model_info": {
                                "bert.context_length": 8192,
                                "bert.embedding_length": 1024
                            }
                        })),
                        _ => Json(json!({})),
                    }
                }),
            )
            .with_state(MockState);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::select! {
            res = axum::serve(listener, app) => {
                panic!("mock Ollama server exited early: {res:?}");
            }
            _ = async {
                let test_res = test_provider_connection(
                    ProviderProtocol::Ollama,
                    &base_url,
                    "",
                    AnthropicAuthMode::XApiKey,
                )
                .await
                .unwrap();
                assert_eq!(
                    test_res.outcome,
                    ConnectionTestOutcome::ModelsListed { count: 2 }
                );

                let models = fetch_remote_models(
                    ProviderProtocol::Ollama,
                    &base_url,
                    "",
                    AnthropicAuthMode::XApiKey,
                )
                .await
                .unwrap();
                assert_eq!(models.len(), 2);

                assert_eq!(models[0].name, "bge-m3:latest");
                assert_eq!(models[0].suggested_kind, DiscoveredModelKind::Embedding);
                assert_eq!(models[0].context_length, Some(8192));
                assert_eq!(models[0].dimensions, Some(1024));
                assert!(models[0].chat_capabilities.is_empty());

                assert_eq!(models[1].name, "qwen3:8b");
                assert_eq!(models[1].suggested_kind, DiscoveredModelKind::Chat);
                assert_eq!(models[1].context_length, Some(40960));
                // Chat 模型不应采集内部隐藏层维度作为向量 dimensions。
                assert_eq!(models[1].dimensions, None);
                assert_eq!(
                    models[1].chat_capabilities,
                    vec![ChatCapability::Reasoning, ChatCapability::Tools]
                );
            } => {}
        }
    }

    /// 验证 Ollama 反向代理子路径规范化：保留子路径并以 `/` 结尾，避免 `/ollamaapi/tags` 拼接 404。
    #[tokio::test]
    async fn ollama_reverse_proxy_subpath_discovers_under_subpath() {
        let app = Router::new()
            .route(
                "/ollama/api/tags",
                get(|| async {
                    Json(json!({
                        "models": [
                            { "name": "qwen3:8b", "modified_at": "2026-01-01T00:00:00Z", "size": 100 }
                        ]
                    }))
                }),
            )
            .route(
                "/ollama/api/show",
                post(|| async {
                    Json(json!({
                        "capabilities": ["completion", "tools"],
                        "model_info": { "qwen3.context_length": 32768 }
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/ollama");

        tokio::select! {
            res = axum::serve(listener, app) => {
                panic!("mock reverse-proxy Ollama server exited early: {res:?}");
            }
            _ = async {
                let test_res = test_provider_connection(
                    ProviderProtocol::Ollama,
                    &base_url,
                    "",
                    AnthropicAuthMode::XApiKey,
                )
                .await
                .unwrap();
                assert_eq!(
                    test_res.outcome,
                    ConnectionTestOutcome::ModelsListed { count: 1 }
                );

                let models = fetch_remote_models(
                    ProviderProtocol::Ollama,
                    &format!("  {base_url}/  "),
                    "",
                    AnthropicAuthMode::XApiKey,
                )
                .await
                .unwrap();
                assert_eq!(models.len(), 1);
                assert_eq!(models[0].name, "qwen3:8b");
                assert_eq!(models[0].context_length, Some(32768));
            } => {}
        }
    }

    /// Review Focus #4：OpenAI 兼容与 Anthropic 套餐端点返回 HTTP 404/405 时，
    /// `test_provider_connection` 返回 `ListingUnsupported`（非错误），`fetch_remote_models` 返回 `FetchModelsError::ListingUnsupported`；
    /// 401 返回 `Failed`，Anthropic `/v1/models` 正常列表携带互斥鉴权头。
    #[tokio::test]
    async fn discovery_treats_404_and_405_as_listing_unsupported_for_openai_and_anthropic() {
        let app = Router::new()
            .route("/oai-404/models", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/oai-405/models",
                get(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .route(
                "/anth-404/v1/models",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/anth-405/v1/models",
                get(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .route(
                "/anth-ok/v1/models",
                get(|headers: HeaderMap| async move {
                    let has_bearer = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        == Some("Bearer oc_sk_ok");
                    let has_xkey = headers.contains_key("x-api-key");
                    let has_ver = headers
                        .get("anthropic-version")
                        .and_then(|v| v.to_str().ok())
                        == Some("2023-06-01");
                    let has_ua = headers
                        .get(axum::http::header::USER_AGENT)
                        .and_then(|v| v.to_str().ok())
                        == Some(crate::core::model::MODEL_HTTP_USER_AGENT);
                    if !has_bearer || has_xkey || !has_ver || !has_ua {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "auth" })));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({ "data": [{ "id": "claude-sonnet-5-5" }] })),
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::select! {
            res = axum::serve(listener, app) => {
                panic!("mock discovery server exited early: {res:?}");
            }
            _ = async {
                for (proto, path) in [
                    (ProviderProtocol::OpenAiCompatible, "/oai-404"),
                    (ProviderProtocol::OpenAiCompatible, "/oai-405"),
                    (ProviderProtocol::Anthropic, "/anth-404"),
                    (ProviderProtocol::Anthropic, "/anth-405"),
                ] {
                    let url = format!("http://{addr}{path}");
                    let tested = test_provider_connection(proto, &url, "sk-k", AnthropicAuthMode::XApiKey)
                        .await
                        .expect("404/405 对 OpenAI/Anthropic 应视为 ListingUnsupported 非错误");
                    assert_eq!(tested.outcome, ConnectionTestOutcome::ListingUnsupported);

                    let fetched = fetch_remote_models(proto, &url, "sk-k", AnthropicAuthMode::XApiKey)
                        .await
                        .unwrap_err();
                    assert_eq!(fetched, FetchModelsError::ListingUnsupported);
                }

                // Anthropic Bearer 正常拉取 & 错误密钥返回 Failed(401)
                let ok_url = format!("http://{addr}/anth-ok");
                let ok_test = test_provider_connection(
                    ProviderProtocol::Anthropic,
                    &ok_url,
                    "oc_sk_ok",
                    AnthropicAuthMode::Bearer,
                )
                .await
                .unwrap();
                assert_eq!(
                    ok_test.outcome,
                    ConnectionTestOutcome::ModelsListed { count: 1 }
                );
                let ok_models = fetch_remote_models(
                    ProviderProtocol::Anthropic,
                    &ok_url,
                    "oc_sk_ok",
                    AnthropicAuthMode::Bearer,
                )
                .await
                .unwrap();
                assert_eq!(ok_models.len(), 1);
                assert_eq!(ok_models[0].name, "claude-sonnet-5-5");

                let unauth = fetch_remote_models(
                    ProviderProtocol::Anthropic,
                    &ok_url,
                    "oc_sk_ok",
                    AnthropicAuthMode::XApiKey,
                )
                .await
                .unwrap_err();
                assert!(matches!(unauth, FetchModelsError::Failed(msg) if msg.contains("401")));
            } => {}
        }
    }
}
