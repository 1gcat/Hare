//! 宿主模型管理核心：聚合模型提供方，按 model_id 前缀路由调用。
//!
//! 内置提供方（OpenAI 兼容 / Anthropic / Ollama）由连接配置构建；未来第三方插件提供方
//! 仍通过公共 `ModelProvider` SPI 接入。调用方经 `ModelService` 使用聚合模型池。

mod anthropic_provider;
mod compose;
mod discovery;
mod embedding_cache;
pub(crate) mod model_profiles;
mod ollama_provider;
mod openai_compatible_provider;
mod presets;
mod settings;

pub use discovery::{
    ConnectionTestOutcome, ConnectionTestResult, DiscoveredModel, DiscoveredModelKind,
    FetchModelsError, fetch_remote_models, is_embedding_model_id, test_provider_connection,
};
pub use embedding_cache::EmbeddingCache;
pub use presets::{
    PlanPreset, ProtocolEndpoint, VendorCategory, VendorPreset, builtin_vendors,
    default_provider_id_base, find_endpoint, find_plan, find_vendor, generate_provider_id,
    is_valid_provider_id,
};
pub use settings::{
    AnthropicAuthMode, ChatModelConfig, EmbeddingModelConfig, MODEL_CONFIG_ID, ModelConfigSettings,
    ModelEntryConfig, ProviderConfig, ProviderProtocol, validate_model_config_settings,
};

use self::compose::require_embedding_capability;
use crate::core::config::{ConfigEvent, ConfigManager};
use async_trait::async_trait;
use hare_plugin_api::services::model::{
    EmbeddingCapability, EmbeddingTemplateArgs, ModelChatRequest, ModelChatResponse,
    ModelEmbeddingRequest, ModelEmbeddingResponse, ModelError, ModelInfo, ModelKind, ModelProvider,
    ModelService, ModelSimilarity, ModelSimilarityRequest, ModelSimilarityResponse,
    ModelStreamChunk,
};
use parking_lot::RwLock;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// 宿主对外调用远端模型服务时声明的应用级 HTTP `User-Agent`。
pub(super) const MODEL_HTTP_USER_AGENT: &str = concat!("Hare/", env!("CARGO_PKG_VERSION"));
/// OpenCode Console / Go 对话路由与提示词缓存亲和性请求头名。
pub(super) const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";
/// 模型 HTTP 客户端建立连接的超时上限（15 秒）。
pub(super) const MODEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 模型流式响应单个数据块的空闲超时上限（90 秒）。
pub(super) const STREAM_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// 非流式模型与模型发现 HTTP 响应体的最大允许字节数（8 MiB）。
pub(super) const MAX_MODEL_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// 有界 HTTP 响应体读取错误（仅限 `core::model` 内部提供方与模型发现复用）。
pub(super) enum BoundedBodyError {
    /// 底层网络传输读取失败。
    Transport(reqwest::Error),
    /// 响应体体积超出允许的最大字节上限。
    TooLarge {
        /// 允许的最大字节数上限。
        limit: usize,
    },
}

/// 以分块方式有界读取 HTTP 响应体文本，防止超大响应导致内存耗尽。
///
/// 参数：`response` - HTTP 响应句柄；`max_bytes` - 允许的最大响应体字节数。
/// 返回：成功返回 UTF-8 文本（非法字节以替换符兜底）；读取失败或超限返回 `BoundedBodyError`。
pub(super) async fn read_bounded_response_text(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<String, BoundedBodyError> {
    if let Some(content_len) = response.content_length()
        && content_len > max_bytes as u64
    {
        return Err(BoundedBodyError::TooLarge { limit: max_bytes });
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(BoundedBodyError::Transport)?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BoundedBodyError::TooLarge { limit: max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// 判断提供商配置是否指向 OpenCode 网关（命中内置 `opencode` 预设或 `base_url` 域名为 `opencode.ai` 及其子域）。
///
/// 参数：`config` - 提供商实例配置。
/// 返回：面向 OpenCode Console / Go 端点时返回 `true`，其余提供商返回 `false`。
pub(super) fn is_opencode_provider(config: &ProviderConfig) -> bool {
    if config.preset_id.trim().eq_ignore_ascii_case("opencode") {
        return true;
    }
    url::Url::parse(config.base_url.trim())
        .ok()
        .and_then(|parsed| {
            parsed.host_str().map(|host| {
                let lowered = host.to_ascii_lowercase();
                lowered == "opencode.ai" || lowered.ends_with(".opencode.ai")
            })
        })
        .unwrap_or(false)
}

/// 解析发往 OpenCode 网关的 `x-opencode-session` 请求头值。
///
/// 非 OpenCode 提供商直接返回 `Ok(None)`，避免向无关网关泄漏专有头；
/// OpenCode 提供商优先使用裁剪并校验过可见 ASCII 合法性的 `request_session_id`，
/// 缺失或为空时自动生成单次兜底标识（`ses_<uuid>`）。
/// 参数：`config` - 提供商实例配置；`request_session_id` - 请求携带的可选会话标识。
/// 返回：需要注入的会话头值或 `None`；显式传入的 `session_id` 含非法请求头字符时返回 `ModelError::InvalidRequest`。
pub(super) fn resolve_opencode_session_header(
    config: &ProviderConfig,
    request_session_id: Option<&str>,
) -> Result<Option<String>, ModelError> {
    if !is_opencode_provider(config) {
        return Ok(None);
    }
    if let Some(trimmed) = request_session_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let valid = reqwest::header::HeaderValue::from_str(trimmed)
            .ok()
            .is_some_and(|value| value.to_str().is_ok());
        if !valid {
            return Err(ModelError::InvalidRequest(
                "session_id 包含非法请求头字符（仅允许可见 ASCII）".to_string(),
            ));
        }
        return Ok(Some(trimmed.to_string()));
    }
    Ok(Some(format!("ses_{}", uuid::Uuid::new_v4().simple())))
}

/// 将模型元数据格式化为消费方下拉选项的展示文本：`"{provider_display} · {name}"`。
///
/// 优先使用非空白 `provider_name`（用户配置的提供商显示名），为空时回退到 `provider` 标识；
/// 两者均为空时直接返回模型显示名 `name`。
/// 参数：`info` - 宿主模型清单条目。
/// 返回：可直接用于下拉选项展示的标签字符串。
pub fn format_model_option_label(info: &ModelInfo) -> String {
    let provider_display = if info.provider_name.trim().is_empty() {
        info.provider.trim()
    } else {
        info.provider_name.trim()
    };
    if provider_display.is_empty() {
        info.name.clone()
    } else {
        format!("{provider_display} · {}", info.name)
    }
}

/// 将单个提供商配置中已启用的模型条目投影为统一 `ModelInfo` 清单。
///
/// 供 `OpenAiCompatibleProvider`、`AnthropicProvider` 与 `OllamaProvider` 复用：
/// 跳过禁用条目与空白模型 ID，按 `{provider_id}/{model_name}` 组装全局标识（保留模型名内嵌 `/`）。
/// 参数：`config` - 提供商实例配置。
/// 返回：该提供商下处于启用状态的 `ModelInfo` 列表。
pub(super) fn list_configured_models(config: &ProviderConfig) -> Vec<ModelInfo> {
    let mut models = Vec::new();
    for entry in &config.models {
        if !entry.enabled() || entry.name().trim().is_empty() {
            continue;
        }
        let model_id = format!("{}/{}", config.id, entry.name());
        let display_name = entry.effective_display_name().to_string();
        let kind = match entry {
            ModelEntryConfig::Chat { config: chat, .. } => ModelKind::Chat {
                context_window: (chat.context_length > 0).then_some(chat.context_length),
                max_output: chat.max_tokens.filter(|&v| v > 0),
                supports_stream: true,
                capabilities: chat.capabilities.clone(),
            },
            ModelEntryConfig::Embedding { config: emb, .. } => ModelKind::Embedding {
                context_window: (emb.context_length > 0).then_some(emb.context_length),
                dimensions: emb.dimensions.filter(|&d| d > 0),
                similarity: emb.similarity,
                capabilities: emb.capabilities.clone(),
            },
        };
        models.push(ModelInfo {
            model_id,
            name: display_name,
            kind,
            provider: config.id.clone(),
            provider_name: config.name.clone(),
        });
    }
    models
}

/// 模型目录不可变快照：保证同一代次的提供方集合与模型清单始终匹配。
///
/// 仅限本文件内 `ModelManager` 使用；刷新拉取完成后整块替换，
/// 读取与请求路由单次获取 `Arc` 句柄即可避免刷新期跨代撕裂。
#[derive(Default)]
struct ModelCatalogSnapshot {
    /// 当前代次内生效的模型提供方映射（键为 `provider_id`）。
    providers: HashMap<String, Arc<dyn ModelProvider>>,
    /// 当前代次内从上述提供方聚合得到的模型元数据列表。
    models: Vec<ModelInfo>,
}

impl ModelCatalogSnapshot {
    /// 按 `model_id` 的 `{provider}/` 前缀在当前快照中路由到提供方。
    fn route(&self, model_id: &str) -> Result<Arc<dyn ModelProvider>, ModelError> {
        let (provider_id, _) = model_id.split_once('/').ok_or_else(|| {
            ModelError::InvalidRequest(format!("模型 id 缺少提供方前缀: {model_id}"))
        })?;
        self.providers
            .get(provider_id)
            .cloned()
            .ok_or_else(|| ModelError::ModelNotFound(model_id.to_string()))
    }

    /// 在当前快照中按 `model_id` 查找模型元数据。
    fn model_info(&self, model_id: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|m| m.model_id == model_id)
    }

    /// 在同一代快照内同时解析提供方与模型元数据，防止路由与能力校验跨越快照边界。
    fn resolve(&self, model_id: &str) -> Result<(Arc<dyn ModelProvider>, ModelInfo), ModelError> {
        let provider = self.route(model_id)?;
        let info = self
            .model_info(model_id)
            .cloned()
            .ok_or_else(|| ModelError::ModelNotFound(model_id.to_string()))?;
        Ok((provider, info))
    }
}

/// 模型管理器：聚合多实例内置提供方与插件提供方，按 model_id 前缀路由调用。
pub struct ModelManager {
    /// 已注册提供方的待生效映射（由注册/解注册/内置提供方重建写入，刷新提交时切入 `catalog`）。
    registered_providers: RwLock<HashMap<String, Arc<dyn ModelProvider>>>,
    /// 上一次由 `model-config` 写入的内置提供商 ID 集合（用于重载时清除已禁用或已删除的内置提供方，不误删第三方插件）。
    builtin_provider_ids: RwLock<HashSet<String>>,
    /// 对外读路径使用的不可变目录快照（经短写锁整块替换，保证提供方与模型清单同代一致）。
    catalog: RwLock<Arc<ModelCatalogSnapshot>>,
    /// 串行化异步刷新周期，防止并发配置变更导致的旧刷新覆盖新快照。
    refresh_lock: tokio::sync::Mutex<()>,
    /// embedding 结果缓存（可选；bootstrap 在 core handle 就绪后注入）。
    cache: RwLock<Option<Arc<EmbeddingCache>>>,
}

impl Default for ModelManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelManager {
    /// 创建空注册表（启动后经 `reload_builtin_providers_and_refresh` 填充）。
    pub fn new() -> Self {
        Self {
            registered_providers: RwLock::new(HashMap::new()),
            builtin_provider_ids: RwLock::new(HashSet::new()),
            catalog: RwLock::new(Arc::new(ModelCatalogSnapshot::default())),
            refresh_lock: tokio::sync::Mutex::new(()),
            cache: RwLock::new(None),
        }
    }

    /// 获取当前不可变目录快照句柄。
    fn snapshot(&self) -> Arc<ModelCatalogSnapshot> {
        Arc::clone(&self.catalog.read())
    }

    /// 注册提供方（同 id 覆盖，在下一次刷新提交时随最新模型清单原子生效）。
    pub fn register_provider(&self, provider: Arc<dyn ModelProvider>) {
        self.registered_providers
            .write()
            .insert(provider.provider_id(), provider);
    }

    /// 解注册提供方（插件卸载时调用，在下一次刷新提交时随最新模型清单原子生效）。
    pub fn unregister_provider(&self, provider_id: &str) {
        self.registered_providers.write().remove(provider_id);
    }

    /// 注入 embedding 缓存（启动序列中 core handle 就绪后调用）。
    pub fn set_cache(&self, cache: Arc<EmbeddingCache>) {
        *self.cache.write() = Some(cache);
    }

    /// 探测指定模型服务配置端点的连通性与可用模型数量（委托给 `discovery` 模块）。
    ///
    /// 参数：`protocol` - 接入协议类型；`base_url` - 服务根地址；`api_key` - 认证密钥（Ollama 忽略）；
    ///       `anthropic_auth` - Anthropic 协议鉴权头模式。
    /// 返回：成功返回 `ConnectionTestResult`；网络/鉴权/格式异常返回可读中文错误说明。
    pub async fn test_provider_connection(
        &self,
        protocol: ProviderProtocol,
        base_url: &str,
        api_key: &str,
        anthropic_auth: AnthropicAuthMode,
    ) -> Result<ConnectionTestResult, String> {
        discovery::test_provider_connection(protocol, base_url, api_key, anthropic_auth).await
    }

    /// 从远端模型服务拉取可选模型清单并补全建议类型与元数据（委托给 `discovery` 模块）。
    ///
    /// 参数：`protocol` - 接入协议类型；`base_url` - 服务根地址；`api_key` - 认证密钥（Ollama 忽略）；
    ///       `anthropic_auth` - Anthropic 协议鉴权头模式。
    /// 返回：去重升序排列的 `Vec<DiscoveredModel>`；端点不开放 `/models` 返回 `ListingUnsupported`，其余异常返回 `Failed`。
    pub async fn fetch_remote_models(
        &self,
        protocol: ProviderProtocol,
        base_url: &str,
        api_key: &str,
        anthropic_auth: AnthropicAuthMode,
    ) -> Result<Vec<DiscoveredModel>, FetchModelsError> {
        discovery::fetch_remote_models(protocol, base_url, api_key, anthropic_auth).await
    }

    /// 按 ConfigManager 当前 `model-config` 配置重建全部启用的内置提供方。
    ///
    /// 参数：`cm` - 配置管理器。
    /// 返回：无；先摘除上一代不再启用或已删除的内置提供方 ID（保留第三方插件提供方），再注册当前启用的内置提供方。
    pub fn register_builtin_providers(&self, cm: &ConfigManager) {
        let settings = parse_model_config_settings(cm);
        let builtin_providers = build_builtin_providers(&settings.providers);
        let new_builtin_ids: HashSet<String> =
            builtin_providers.iter().map(|p| p.provider_id()).collect();

        let prev_builtin_ids = {
            let mut ids = self.builtin_provider_ids.write();
            std::mem::replace(&mut *ids, new_builtin_ids)
        };
        {
            let mut guard = self.registered_providers.write();
            for stale_id in &prev_builtin_ids {
                guard.remove(stale_id);
            }
            for provider in builtin_providers {
                guard.insert(provider.provider_id(), provider);
            }
        }
    }

    /// 并发拉取指定提供方映射的全部模型清单（单提供方 30s 超时）并构造新快照。
    ///
    /// 参数：`providers` - 待查询的提供方快照映射。
    /// 返回：包含同一批提供方与模型清单的 `ModelCatalogSnapshot`。
    async fn fetch_snapshot(
        providers: HashMap<String, Arc<dyn ModelProvider>>,
    ) -> ModelCatalogSnapshot {
        let provider_list: Vec<Arc<dyn ModelProvider>> = providers.values().cloned().collect();
        let all: Vec<Vec<ModelInfo>> =
            futures_util::future::join_all(provider_list.into_iter().map(|provider| async move {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    provider.list_models(),
                )
                .await
                {
                    Ok(Ok(models)) => models,
                    Ok(Err(e)) => {
                        tracing::warn!("模型提供方 {} 清单获取失败: {}", provider.provider_id(), e);
                        Vec::new()
                    }
                    Err(_) => {
                        tracing::warn!("模型提供方 {} 清单获取超时", provider.provider_id());
                        Vec::new()
                    }
                }
            }))
            .await;
        let models: Vec<ModelInfo> = all.into_iter().flatten().collect();
        ModelCatalogSnapshot { providers, models }
    }

    /// 持 `refresh_lock` 期间读取待生效提供方映射、并发拉取清单并原子替换目录快照。
    async fn refresh_locked(&self) {
        let providers = self.registered_providers.read().clone();
        let snapshot = Self::fetch_snapshot(providers).await;
        *self.catalog.write() = Arc::new(snapshot);
    }

    /// 并发拉取全部已注册提供方清单并原子替换目录快照（单提供方 30s 超时避免单点挂起阻塞）。
    pub async fn refresh_models(&self) {
        let _refresh_guard = self.refresh_lock.lock().await;
        self.refresh_locked().await;
    }

    /// 重建内置模型提供方并原子刷新目录快照（启动初始化与配置变更事件共用）。
    ///
    /// 参数：`cm` - 配置管理器，用于读取 `model-config`。
    /// 返回：无；持 `refresh_lock` 串行化刷新，在写锁外构造提供方并并发拉取模型清单后单次短写锁切换快照。
    pub async fn reload_builtin_providers_and_refresh(&self, cm: &ConfigManager) {
        let _refresh_guard = self.refresh_lock.lock().await;
        self.register_builtin_providers(cm);
        self.refresh_locked().await;
    }

    /// 内置模型配置变更时重建提供方并刷新清单。
    pub async fn handle_config_event(&self, cm: &ConfigManager, event: &ConfigEvent) {
        let ConfigEvent::SettingsChanged { component_id, .. } = event else {
            return;
        };
        if component_id == MODEL_CONFIG_ID {
            self.reload_builtin_providers_and_refresh(cm).await;
        }
    }
}

/// 从配置管理器解析强类型统一模型配置；反序列化失败时记告警并回退默认值。
///
/// 参数：`cm` - 配置管理器。
/// 返回：反序列化得到的 `ModelConfigSettings`；未注册或 JSON 异常时返回默认值。
fn parse_model_config_settings(cm: &ConfigManager) -> ModelConfigSettings {
    let Some(value) = cm.get_settings(MODEL_CONFIG_ID) else {
        return ModelConfigSettings::default();
    };
    match serde_json::from_value::<ModelConfigSettings>(value) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::warn!(
                component_id = MODEL_CONFIG_ID,
                error = %error,
                "模型配置反序列化失败，回退默认配置"
            );
            ModelConfigSettings::default()
        }
    }
}

/// 根据提供商配置列表构造全部处于启用状态的内置模型提供方实例（不持有管理器锁）。
///
/// 参数：`providers` - 持久化配置中的提供商条目切片。
/// 返回：已启用的内置 OpenAI 兼容与 Ollama 提供方实例列表（非法 ID 会记告警并跳过）。
fn build_builtin_providers(providers: &[ProviderConfig]) -> Vec<Arc<dyn ModelProvider>> {
    let mut out: Vec<Arc<dyn ModelProvider>> = Vec::new();
    for provider in providers {
        if !provider.enabled {
            continue;
        }
        if !is_valid_provider_id(&provider.id) {
            tracing::warn!(
                provider_id = %provider.id,
                "跳过非法 ID 的内置模型提供商配置"
            );
            continue;
        }
        let cloned = provider.clone();
        let instance: Arc<dyn ModelProvider> = match cloned.protocol {
            ProviderProtocol::OpenAiCompatible => Arc::new(
                openai_compatible_provider::OpenAiCompatibleProvider::new(cloned),
            ),
            ProviderProtocol::Anthropic => {
                Arc::new(anthropic_provider::AnthropicProvider::new(cloned))
            }
            ProviderProtocol::Ollama => Arc::new(ollama_provider::OllamaProvider::new(cloned)),
        };
        out.push(instance);
    }
    out
}

#[async_trait]
impl ModelService for ModelManager {
    fn list_models(&self) -> Vec<ModelInfo> {
        self.snapshot().models.clone()
    }

    fn model_info(&self, model_id: &str) -> Option<ModelInfo> {
        self.snapshot().model_info(model_id).cloned()
    }

    async fn chat(&self, req: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
        let (provider, info) = self.snapshot().resolve(&req.model_id)?;
        match info.kind {
            ModelKind::Chat { .. } => provider.chat(req).await,
            ModelKind::Embedding { .. } => Err(ModelError::NotSupported),
        }
    }

    async fn stream_chat(
        &self,
        req: ModelChatRequest,
        tx: mpsc::Sender<ModelStreamChunk>,
    ) -> Result<(), ModelError> {
        let (provider, info) = self.snapshot().resolve(&req.model_id)?;
        match info.kind {
            ModelKind::Chat {
                supports_stream: true,
                ..
            } => provider.stream_chat(req, tx).await,
            ModelKind::Chat { .. } | ModelKind::Embedding { .. } => Err(ModelError::NotSupported),
        }
    }

    async fn embedding(
        &self,
        req: ModelEmbeddingRequest,
    ) -> Result<ModelEmbeddingResponse, ModelError> {
        let (provider, model_info) = self.snapshot().resolve(&req.model_id)?;
        let ModelKind::Embedding {
            capabilities,
            dimensions: expected_dimensions,
            ..
        } = &model_info.kind
        else {
            return Err(ModelError::NotSupported);
        };
        if req.dimensions.is_some() {
            require_embedding_capability(
                capabilities,
                EmbeddingCapability::OutputDimensions,
                "outputDimensions",
            )?;
        }
        let expected_dimensions = req.dimensions.or(*expected_dimensions);
        let cache = self.cache.read().clone();
        // 单文本粒度拆分：命中的直接取用，未命中的合并为一次 provider 批量调用。
        let cache_namespace = provider.cache_namespace();
        struct Miss {
            idx: usize,
            text: String,
            args: Option<EmbeddingTemplateArgs>,
            key: [u8; 32],
        }
        let mut cached: Vec<(usize, Arc<Vec<f32>>)> = Vec::new();
        let mut misses: Vec<Miss> = Vec::new();
        if let Some(cache) = &cache {
            for (idx, text) in req.input.iter().enumerate() {
                let args = req
                    .template_args
                    .as_ref()
                    .and_then(|args| args.get(idx).cloned());
                let key = embedding_cache::compute_key(
                    &cache_namespace,
                    &ModelEmbeddingRequest {
                        model_id: req.model_id.clone(),
                        input: vec![text.clone()],
                        template_args: args.clone().map(|a| vec![a]),
                        task_type: req.task_type,
                        dimensions: req.dimensions,
                    },
                );
                match cache.get(&key).await {
                    Some(vec) => {
                        if expected_dimensions
                            .is_some_and(|dimensions| vec.len() as u32 != dimensions)
                        {
                            return Err(ModelError::Transport(
                                "缓存向量维度与模型元数据不匹配".to_string(),
                            ));
                        }
                        cached.push((idx, vec));
                    }
                    None => misses.push(Miss {
                        idx,
                        text: text.clone(),
                        args,
                        key,
                    }),
                }
            }
        } else {
            misses = req
                .input
                .iter()
                .enumerate()
                .map(|(idx, text)| Miss {
                    idx,
                    text: text.clone(),
                    args: req
                        .template_args
                        .as_ref()
                        .and_then(|args| args.get(idx).cloned()),
                    key: [0; 32],
                })
                .collect();
        }

        let mut ordered: Vec<Vec<f32>> = vec![Vec::new(); req.input.len()];
        for (idx, vec) in &cached {
            ordered[*idx] = vec.as_ref().clone();
        }
        if !misses.is_empty() {
            let sub = ModelEmbeddingRequest {
                model_id: req.model_id.clone(),
                input: misses.iter().map(|m| m.text.clone()).collect(),
                template_args: Some(
                    misses
                        .iter()
                        .map(|m| m.args.clone().unwrap_or_default())
                        .collect(),
                ),
                task_type: req.task_type,
                dimensions: req.dimensions,
            };
            let resp = provider.embedding(sub).await?;
            if resp.vectors.len() != misses.len() {
                return Err(ModelError::Transport("provider 向量数量不匹配".to_string()));
            }
            let actual_dimensions = resp.vectors.first().map(Vec::len).unwrap_or_default();
            if expected_dimensions.is_some_and(|dimensions| actual_dimensions as u32 != dimensions)
            {
                return Err(ModelError::Transport(
                    "provider 向量维度与模型元数据不匹配".to_string(),
                ));
            }
            if resp
                .vectors
                .iter()
                .any(|vector| vector.len() != actual_dimensions)
            {
                return Err(ModelError::Transport("provider 向量维度不一致".to_string()));
            }
            for (i, miss) in misses.iter().enumerate() {
                let vec = resp.vectors[i].clone();
                ordered[miss.idx] = vec.clone();
                if let Some(cache) = &cache {
                    cache.put(&miss.key, vec.len() as u32, vec).await;
                }
            }
        }

        let dimensions = ordered
            .first()
            .map(|vector| vector.len())
            .unwrap_or_default();
        if ordered.iter().any(|vector| vector.len() != dimensions) {
            return Err(ModelError::Transport("缓存向量维度不一致".to_string()));
        }
        Ok(ModelEmbeddingResponse {
            model_id: req.model_id,
            dimensions: dimensions as u32,
            vectors: ordered,
        })
    }

    /// 查询向量与多个目标向量的相似度：按模型元数据 similarity 公式计算。
    ///
    /// 向量必须同维度（与 query 一致）；计算公式由模型元数据指定，
    /// 目标向量两两独立，当总元素数达到 `100_000` 时用 rayon 并行加速，否则顺序计算。
    /// 非 embedding 模型返回 NotSupported。
    async fn similarity(
        &self,
        req: ModelSimilarityRequest,
    ) -> Result<ModelSimilarityResponse, ModelError> {
        const SIMILARITY_PARALLEL_THRESHOLD: usize = 100_000;

        let model_info = self
            .model_info(&req.model_id)
            .ok_or_else(|| ModelError::ModelNotFound(req.model_id.clone()))?;
        let ModelKind::Embedding { similarity, .. } = &model_info.kind else {
            return Err(ModelError::NotSupported);
        };
        let similarity = *similarity;
        let query = req.query;
        let dim = query.len();
        if dim == 0 {
            return Err(ModelError::InvalidRequest("查询向量为空".to_string()));
        }
        let targets = req.targets;
        if targets.iter().any(|t| t.len() != dim) {
            return Err(ModelError::InvalidRequest(
                "目标向量维度与查询向量不一致".to_string(),
            ));
        }
        let metric: fn(&[f32], &[f32]) -> f32 = match similarity {
            ModelSimilarity::Cosine => cosine_similarity,
            ModelSimilarity::DotProduct => dot_product,
            ModelSimilarity::Euclidean => |q, t| -euclidean_distance(q, t),
            ModelSimilarity::Unknown => {
                return Err(ModelError::InvalidRequest(
                    "unsupported similarity metric".into(),
                ));
            }
        };
        // 相似度计算是 CPU 密集纯函数：移出 async 上下文（spawn_blocking），
        // 避免阻塞 tokio worker 线程；仅大批量才派发 Rayon 并行，小批量直接顺序迭代。
        let similarities: Vec<f32> = crate::runtime::spawn_blocking(move || {
            if targets.len().saturating_mul(dim) >= SIMILARITY_PARALLEL_THRESHOLD {
                targets
                    .par_iter()
                    .map(|target| metric(&query, target))
                    .collect()
            } else {
                targets
                    .iter()
                    .map(|target| metric(&query, target))
                    .collect()
            }
        })
        .await
        .map_err(|e| ModelError::Internal(format!("相似度计算任务失败: {}", e)))?;
        Ok(ModelSimilarityResponse {
            model_id: req.model_id,
            similarities,
        })
    }
}

/// 余弦相似度（真余弦，不要求向量归一化；维度不一致视为不相似 0）。
fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let (dot, na, nb) = a
        .iter()
        .zip(b)
        .fold((0f32, 0f32, 0f32), |(d, x, y), (u, v)| {
            (d + u * v, x + u * u, y + v * v)
        });
    let denom = na.sqrt() * nb.sqrt();
    if denom <= f32::EPSILON || !denom.is_finite() {
        return 0.0;
    }
    dot / denom
}

/// 点积（未归一化向量的相似度）。
fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

/// 欧氏距离（用于 euclidean 相似度取负）。
fn euclidean_distance(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return f32::MAX;
    }
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| {
            let d = x - y;
            d * d
        })
        .sum::<f32>()
        .sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin_plugin::config::model_config::ModelConfigComponent;
    use hare_plugin_api::services::model::{
        ChatCapability, EmbeddingCapability, ModelChatMessage, ModelChatRole, ModelKind,
        ModelSimilarity, ModelTokenUsage, SemanticTask,
    };

    /// 记录型桩提供方：按构造参数返回固定模型清单与调用结果。
    struct StubProvider {
        id: &'static str,
        models: Vec<ModelInfo>,
        chat_result: Result<ModelChatResponse, ModelError>,
        embedding_result: Result<ModelEmbeddingResponse, ModelError>,
        chat_calls: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait]
    impl ModelProvider for StubProvider {
        fn provider_id(&self) -> String {
            self.id.to_string()
        }
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ModelError> {
            Ok(self.models.clone())
        }
        async fn chat(&self, req: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
            self.chat_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.chat_result.clone().map(|mut r| {
                r.model_id = req.model_id;
                r
            })
        }
        async fn stream_chat(
            &self,
            _req: ModelChatRequest,
            _tx: mpsc::Sender<ModelStreamChunk>,
        ) -> Result<(), ModelError> {
            Err(ModelError::NotSupported)
        }
        async fn embedding(
            &self,
            req: ModelEmbeddingRequest,
        ) -> Result<ModelEmbeddingResponse, ModelError> {
            self.embedding_result.clone().map(|mut r| {
                r.model_id = req.model_id;
                r
            })
        }
    }

    fn model(id: &str, kind: ModelKind) -> ModelInfo {
        ModelInfo {
            model_id: id.to_string(),
            name: id.to_string(),
            kind,
            provider: id.split('/').next().unwrap().to_string(),
            provider_name: String::new(),
        }
    }

    #[tokio::test]
    async fn list_models_aggregates_all_providers() {
        let registry = ModelManager::new();
        registry.register_provider(Arc::new(StubProvider {
            id: "chat-pro",
            models: vec![model(
                "chat-pro/m1",
                ModelKind::Chat {
                    context_window: None,
                    max_output: None,
                    supports_stream: false,
                    capabilities: vec![ChatCapability::Reasoning],
                },
            )],
            chat_result: Err(ModelError::NotSupported),
            embedding_result: Err(ModelError::NotSupported),
            chat_calls: Arc::new(Default::default()),
        }));
        registry.register_provider(Arc::new(StubProvider {
            id: "emb-pro",
            models: vec![model(
                "emb-pro/e1",
                ModelKind::Embedding {
                    context_window: None,
                    dimensions: None,
                    similarity: ModelSimilarity::Cosine,
                    capabilities: vec![EmbeddingCapability::OutputDimensions],
                },
            )],
            chat_result: Err(ModelError::NotSupported),
            embedding_result: Err(ModelError::NotSupported),
            chat_calls: Arc::new(Default::default()),
        }));
        registry.refresh_models().await;
        assert_eq!(registry.list_models().len(), 2);
        assert!(registry.model_info("emb-pro/e1").is_some());
    }

    #[tokio::test]
    async fn chat_routes_to_correct_provider() {
        let registry = ModelManager::new();
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        registry.register_provider(Arc::new(StubProvider {
            id: "chat-pro",
            models: vec![model(
                "chat-pro/m1",
                ModelKind::Chat {
                    context_window: None,
                    max_output: None,
                    supports_stream: true,
                    capabilities: vec![],
                },
            )],
            chat_result: Ok(ModelChatResponse {
                model_id: String::new(),
                content: "ok".to_string(),
                finish_reason: Some("stop".to_string()),
                usage: Some(ModelTokenUsage {
                    input_tokens: 1,
                    output_tokens: 2,
                    total_tokens: 3,
                }),
                tool_calls: Vec::new(),
                thinking_blocks: Vec::new(),
            }),
            embedding_result: Err(ModelError::NotSupported),
            chat_calls: calls.clone(),
        }));
        registry.refresh_models().await;
        let resp = registry
            .chat(ModelChatRequest {
                model_id: "chat-pro/m1".to_string(),
                messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
                tools: Vec::new(),
                session_id: None,
            })
            .await
            .unwrap();
        assert_eq!(resp.content, "ok");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// 验证 chat 请求不会路由到 embedding 模型。
    #[tokio::test]
    async fn chat_rejects_embedding_model() {
        let registry = ModelManager::new();
        registry.register_provider(Arc::new(StubProvider {
            id: "embedding-pro",
            models: vec![model(
                "embedding-pro/m1",
                ModelKind::Embedding {
                    context_window: None,
                    dimensions: Some(3),
                    similarity: ModelSimilarity::Cosine,
                    capabilities: vec![],
                },
            )],
            chat_result: Ok(ModelChatResponse {
                model_id: String::new(),
                content: "must not be called".to_string(),
                finish_reason: None,
                usage: None,
                tool_calls: Vec::new(),
                thinking_blocks: Vec::new(),
            }),
            embedding_result: Err(ModelError::NotSupported),
            chat_calls: Arc::new(Default::default()),
        }));
        registry.refresh_models().await;
        let err = registry
            .chat(ModelChatRequest {
                model_id: "embedding-pro/m1".to_string(),
                messages: vec![],
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
                tools: Vec::new(),
                session_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, ModelError::NotSupported));
    }

    /// 验证 provider 返回额外向量时不会静默丢弃。
    #[tokio::test]
    async fn embedding_rejects_mismatched_vector_count() {
        let registry = ModelManager::new();
        registry.register_provider(Arc::new(StubProvider {
            id: "embedding-pro",
            models: vec![model(
                "embedding-pro/m1",
                ModelKind::Embedding {
                    context_window: None,
                    dimensions: Some(2),
                    similarity: ModelSimilarity::Cosine,
                    capabilities: vec![],
                },
            )],
            chat_result: Err(ModelError::NotSupported),
            embedding_result: Ok(ModelEmbeddingResponse {
                model_id: String::new(),
                dimensions: 2,
                vectors: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
            }),
            chat_calls: Arc::new(Default::default()),
        }));
        registry.refresh_models().await;
        let err = registry
            .embedding(ModelEmbeddingRequest {
                model_id: "embedding-pro/m1".to_string(),
                input: vec!["text".to_string()],
                template_args: None,
                task_type: SemanticTask::RetrievalDocument,
                dimensions: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, ModelError::Transport(_)));
    }

    /// 验证 similarity 按模型元数据公式计算：cosine 对单位向量等于点积。
    #[tokio::test]
    async fn similarity_computes_cosine_for_embedding_model() {
        let registry = ModelManager::new();
        registry.register_provider(Arc::new(StubProvider {
            id: "embedding-pro",
            models: vec![model(
                "embedding-pro/m1",
                ModelKind::Embedding {
                    context_window: None,
                    dimensions: Some(3),
                    similarity: ModelSimilarity::Cosine,
                    capabilities: vec![],
                },
            )],
            chat_result: Err(ModelError::NotSupported),
            embedding_result: Err(ModelError::NotSupported),
            chat_calls: Arc::new(Default::default()),
        }));
        registry.refresh_models().await;
        let resp = registry
            .similarity(ModelSimilarityRequest {
                model_id: "embedding-pro/m1".to_string(),
                query: vec![1.0, 0.0, 0.0],
                targets: vec![
                    vec![1.0, 0.0, 0.0],
                    vec![0.0, 1.0, 0.0],
                    vec![0.0, 0.0, -1.0],
                ],
            })
            .await
            .unwrap();
        assert_eq!(resp.model_id, "embedding-pro/m1");
        assert_eq!(resp.similarities.len(), 3);
        assert!((resp.similarities[0] - 1.0).abs() < 1e-6);
        assert!((resp.similarities[1]).abs() < 1e-6);
        assert!((resp.similarities[2]).abs() < 1e-6);
    }

    /// 验证 similarity 拒绝 chat 模型与维度不一致向量。
    #[tokio::test]
    async fn similarity_rejects_non_embedding_and_mismatched_dims() {
        let registry = ModelManager::new();
        registry.register_provider(Arc::new(StubProvider {
            id: "chat-pro",
            models: vec![model(
                "chat-pro/m1",
                ModelKind::Chat {
                    context_window: None,
                    max_output: None,
                    supports_stream: false,
                    capabilities: vec![],
                },
            )],
            chat_result: Err(ModelError::NotSupported),
            embedding_result: Err(ModelError::NotSupported),
            chat_calls: Arc::new(Default::default()),
        }));
        registry.refresh_models().await;
        assert!(matches!(
            registry
                .similarity(ModelSimilarityRequest {
                    model_id: "chat-pro/m1".to_string(),
                    query: vec![1.0],
                    targets: vec![vec![1.0]],
                })
                .await,
            Err(ModelError::NotSupported)
        ));
        // embedding 模型但维度不一致
        registry.register_provider(Arc::new(StubProvider {
            id: "embedding-pro",
            models: vec![model(
                "embedding-pro/m1",
                ModelKind::Embedding {
                    context_window: None,
                    dimensions: Some(2),
                    similarity: ModelSimilarity::Cosine,
                    capabilities: vec![],
                },
            )],
            chat_result: Err(ModelError::NotSupported),
            embedding_result: Err(ModelError::NotSupported),
            chat_calls: Arc::new(Default::default()),
        }));
        registry.refresh_models().await;
        assert!(matches!(
            registry
                .similarity(ModelSimilarityRequest {
                    model_id: "embedding-pro/m1".to_string(),
                    query: vec![1.0, 0.0],
                    targets: vec![vec![1.0]],
                })
                .await,
            Err(ModelError::InvalidRequest(_))
        ));
    }

    /// 验证 similarity 拒绝未知相似度算法（ModelSimilarity::Unknown）。
    #[tokio::test]
    async fn similarity_rejects_unknown_metric() {
        let registry = ModelManager::new();
        registry.register_provider(Arc::new(StubProvider {
            id: "embedding-pro",
            models: vec![model(
                "embedding-pro/m1",
                ModelKind::Embedding {
                    context_window: None,
                    dimensions: Some(2),
                    similarity: ModelSimilarity::Unknown,
                    capabilities: vec![],
                },
            )],
            chat_result: Err(ModelError::NotSupported),
            embedding_result: Err(ModelError::NotSupported),
            chat_calls: Arc::new(Default::default()),
        }));
        registry.refresh_models().await;
        assert!(matches!(
            registry
                .similarity(ModelSimilarityRequest {
                    model_id: "embedding-pro/m1".to_string(),
                    query: vec![1.0, 0.0],
                    targets: vec![vec![1.0, 0.0]],
                })
                .await,
            Err(ModelError::InvalidRequest(msg)) if msg.contains("unsupported similarity metric")
        ));
    }

    /// 真余弦：非单位向量按模长归一化后计算（[3,4]·[4,3] = 24/25）。
    #[test]
    fn cosine_similarity_handles_non_unit_vectors() {
        let sim = cosine_similarity(&[3.0, 4.0], &[4.0, 3.0]);
        assert!((sim - 24.0 / 25.0).abs() < 1e-6);
        // 零向量视为不相似。
        assert_eq!(cosine_similarity(&[0.0, 0.0], &[1.0, 0.0]), 0.0);
        // 维度不一致视为不相似。
        assert_eq!(cosine_similarity(&[1.0], &[1.0, 0.0]), 0.0);
    }

    /// 验证 `ModelManager::similarity` 在小批量（`< 100_000` 顺序迭代）与大批量（`>= 100_000` 并行迭代）下产生完全一致的相似度结果。
    #[tokio::test]
    async fn similarity_small_and_large_batches_produce_identical_results() {
        let dim = 100usize;
        let query: Vec<f32> = (0..dim).map(|i| ((i % 7) as f32 + 1.0) * 0.1).collect();
        let make_target = |idx: usize| -> Vec<f32> {
            (0..dim)
                .map(|j| (((idx * 13 + j * 5) % 19) as f32 - 9.0) * 0.05)
                .collect()
        };

        let small_len = 999usize; // 99_900 < 100_000（顺序分支）
        let large_len = 1_000usize; // 100_000 >= 100_000（并行分支）
        let small_targets: Vec<Vec<f32>> = (0..small_len).map(make_target).collect();
        let large_targets: Vec<Vec<f32>> = (0..large_len).map(make_target).collect();

        for (model_id, metric_kind, metric_fn) in [
            (
                "emb-parity/cosine",
                ModelSimilarity::Cosine,
                cosine_similarity as fn(&[f32], &[f32]) -> f32,
            ),
            (
                "emb-parity/dot",
                ModelSimilarity::DotProduct,
                dot_product as fn(&[f32], &[f32]) -> f32,
            ),
            (
                "emb-parity/euclid",
                ModelSimilarity::Euclidean,
                (|q, t| -euclidean_distance(q, t)) as fn(&[f32], &[f32]) -> f32,
            ),
        ] {
            let registry = ModelManager::new();
            registry.register_provider(Arc::new(StubProvider {
                id: "emb-parity",
                models: vec![model(
                    model_id,
                    ModelKind::Embedding {
                        context_window: None,
                        dimensions: Some(dim as u32),
                        similarity: metric_kind,
                        capabilities: vec![],
                    },
                )],
                chat_result: Err(ModelError::NotSupported),
                embedding_result: Err(ModelError::NotSupported),
                chat_calls: Arc::new(Default::default()),
            }));
            registry.refresh_models().await;

            let small_resp = registry
                .similarity(ModelSimilarityRequest {
                    model_id: model_id.to_string(),
                    query: query.clone(),
                    targets: small_targets.clone(),
                })
                .await
                .unwrap();
            let large_resp = registry
                .similarity(ModelSimilarityRequest {
                    model_id: model_id.to_string(),
                    query: query.clone(),
                    targets: large_targets.clone(),
                })
                .await
                .unwrap();

            assert_eq!(small_resp.similarities.len(), small_len);
            assert_eq!(large_resp.similarities.len(), large_len);
            for i in 0..small_len {
                let expected = metric_fn(&query, &small_targets[i]);
                assert!(
                    (small_resp.similarities[i] - expected).abs() < 1e-6,
                    "small mismatch at {i} for {model_id}"
                );
                assert!(
                    (large_resp.similarities[i] - small_resp.similarities[i]).abs() < 1e-6,
                    "large/small parity mismatch at {i} for {model_id}"
                );
            }
            let expected_last = metric_fn(&query, &large_targets[large_len - 1]);
            assert!(
                (large_resp.similarities[large_len - 1] - expected_last).abs() < 1e-6,
                "large tail mismatch for {model_id}"
            );
        }
    }

    /// 带列表延迟与握手信号的可替换测试提供方：仅限本测试模块验证慢刷新期间快照一致性。
    struct SlowListProvider {
        /// 提供方标识（多个实例可共享同一 id 以模拟配置热更新替换）。
        id: &'static str,
        /// `list_models` 返回的模型清单。
        models: Vec<ModelInfo>,
        /// `chat` 响应正文标签（用于断言请求实际落到哪一代提供方实例）。
        reply: &'static str,
        /// 记录 `chat` 被调用次数的原子计数器。
        chat_calls: Arc<std::sync::atomic::AtomicU32>,
        /// 进入 `list_models` 后触发的握手通知（可选）。
        list_started: Option<Arc<tokio::sync::Notify>>,
        /// 放行 `list_models` 完成的闸门通知（可选）。
        list_release: Option<Arc<tokio::sync::Notify>>,
        /// `list_models` 人为附加的异步延迟时长。
        list_delay: std::time::Duration,
    }

    #[async_trait]
    impl ModelProvider for SlowListProvider {
        fn provider_id(&self) -> String {
            self.id.to_string()
        }

        async fn list_models(&self) -> Result<Vec<ModelInfo>, ModelError> {
            if let Some(started) = &self.list_started {
                started.notify_one();
            }
            if !self.list_delay.is_zero() {
                tokio::time::sleep(self.list_delay).await;
            }
            if let Some(release) = &self.list_release {
                release.notified().await;
            }
            Ok(self.models.clone())
        }

        async fn chat(&self, req: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
            self.chat_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ModelChatResponse {
                model_id: req.model_id,
                content: self.reply.to_string(),
                finish_reason: Some("stop".to_string()),
                usage: None,
                tool_calls: Vec::new(),
                thinking_blocks: Vec::new(),
            })
        }

        async fn stream_chat(
            &self,
            _req: ModelChatRequest,
            _tx: mpsc::Sender<ModelStreamChunk>,
        ) -> Result<(), ModelError> {
            Err(ModelError::NotSupported)
        }

        async fn embedding(
            &self,
            _req: ModelEmbeddingRequest,
        ) -> Result<ModelEmbeddingResponse, ModelError> {
            Err(ModelError::NotSupported)
        }
    }

    /// 验证慢刷新期间旧请求与路由始终命中同一代快照（绝不出现 P2 + p1:m1 错配）。
    #[tokio::test]
    async fn model_catalog_snapshot_remains_consistent_during_slow_refresh() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let registry = ModelManager::new();
        let p1_calls = Arc::new(AtomicU32::new(0));
        let p2_calls = Arc::new(AtomicU32::new(0));

        let chat_kind = || ModelKind::Chat {
            context_window: None,
            max_output: None,
            supports_stream: false,
            capabilities: vec![],
        };

        registry.register_provider(Arc::new(SlowListProvider {
            id: "shared",
            models: vec![model("shared/p1:m1", chat_kind())],
            reply: "from-p1",
            chat_calls: p1_calls.clone(),
            list_started: None,
            list_release: None,
            list_delay: std::time::Duration::ZERO,
        }));
        registry.refresh_models().await;

        assert_eq!(registry.list_models().len(), 1);
        assert_eq!(registry.list_models()[0].model_id, "shared/p1:m1");

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        registry.register_provider(Arc::new(SlowListProvider {
            id: "shared",
            models: vec![model("shared/p2:m2", chat_kind())],
            reply: "from-p2",
            chat_calls: p2_calls.clone(),
            list_started: Some(started.clone()),
            list_release: Some(release.clone()),
            list_delay: std::time::Duration::from_millis(100),
        }));

        let chat_req = |model_id: &str| ModelChatRequest {
            model_id: model_id.to_string(),
            messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            tools: Vec::new(),
            session_id: None,
        };

        let refresh_fut = registry.refresh_models();
        let check_fut = async {
            started.notified().await;
            // 慢刷新尚未返回：list_models 与路由必须同时停留在 P1 + shared/p1:m1
            let mid_models = registry.list_models();
            assert_eq!(mid_models.len(), 1);
            assert_eq!(mid_models[0].model_id, "shared/p1:m1");

            let mid_resp = registry.chat(chat_req("shared/p1:m1")).await.unwrap();
            assert_eq!(mid_resp.content, "from-p1");
            assert_eq!(p1_calls.load(Ordering::SeqCst), 1);
            assert_eq!(p2_calls.load(Ordering::SeqCst), 0);

            release.notify_one();
        };

        tokio::join!(refresh_fut, check_fut);

        // 刷新完成后：list_models 与路由同时切换为 P2 + shared/p2:m2
        let after_models = registry.list_models();
        assert_eq!(after_models.len(), 1);
        assert_eq!(after_models[0].model_id, "shared/p2:m2");
        assert!(registry.model_info("shared/p1:m1").is_none());

        let after_resp = registry.chat(chat_req("shared/p2:m2")).await.unwrap();
        assert_eq!(after_resp.content, "from-p2");
        assert_eq!(p2_calls.load(Ordering::SeqCst), 1);
    }

    /// 内存日志收集 writer 工厂：仅限本测试模块断言反序列化异常触发 `tracing::warn!`。
    #[derive(Clone)]
    struct CaptureMakeWriter {
        /// 多线程共享的日志输出字节缓冲区。
        buf: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    /// 内存日志单次写入句柄：仅限本测试模块使用。
    struct CaptureWriter {
        /// 指向所属 `CaptureMakeWriter` 的缓冲区。
        buf: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureMakeWriter {
        type Writer = CaptureWriter;

        fn make_writer(&'a self) -> Self::Writer {
            CaptureWriter {
                buf: Arc::clone(&self.buf),
            }
        }
    }

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// 可切换返回异常 JSON 的测试配置桩：仅限本测试模块验证配置反序列化容错与告警。
    struct StubModelConfigComponent {
        /// 组件元数据核心。
        core: hare_plugin_api::config::ComponentCore,
        /// 测试用配置字段 schema（用于通过注册校验）。
        schema: Vec<hare_plugin_api::config::SettingDefinition>,
        /// 控制 `get_settings` 返回的载荷（含异常类型字段测试用）。
        payload: std::sync::Mutex<serde_json::Value>,
    }

    #[async_trait]
    impl hare_plugin_api::config::Configurable for StubModelConfigComponent {
        fn core(&self) -> &hare_plugin_api::config::ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<hare_plugin_api::config::SettingDefinition> {
            self.schema.clone()
        }

        fn get_settings(&self) -> serde_json::Value {
            self.payload.lock().unwrap().clone()
        }

        async fn apply_settings(
            &self,
            _settings: serde_json::Value,
        ) -> Result<(), hare_plugin_api::config::ConfigError> {
            Ok(())
        }
    }

    /// 验证内置模型配置反序列化失败时记录 `tracing::warn!` 并回退默认配置，且不中断提供方重建与刷新。
    #[tokio::test]
    async fn reload_builtin_providers_logs_warn_and_falls_back_on_invalid_config() {
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        let model_cfg = Arc::new(StubModelConfigComponent {
            core: hare_plugin_api::config::ComponentCore::new(
                MODEL_CONFIG_ID.to_string(),
                "Models".to_string(),
                String::new(),
                hare_plugin_api::config::ComponentType::Core,
                1,
            ),
            schema: Vec::new(),
            payload: std::sync::Mutex::new(serde_json::json!({})),
        });
        cm.register(model_cfg.clone()).await.unwrap();

        // 注册通过后注入类型错误的序列化载荷，模拟损坏持久化或异常组件输出
        *model_cfg.payload.lock().unwrap() = serde_json::json!({ "providers": "not-an-array" });

        let registry = ModelManager::new();
        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CaptureMakeWriter {
                buf: Arc::clone(&buf),
            })
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            registry.register_builtin_providers(&cm);
        });

        let logged = String::from_utf8_lossy(&buf.lock().unwrap()).to_string();
        assert!(
            logged.contains(MODEL_CONFIG_ID),
            "应记录模型配置反序列化告警，实际日志: {logged}"
        );
    }

    /// 验证 `reload_builtin_providers_and_refresh` 在慢提供方刷新完成前不替换快照且保留自定义提供方。
    #[tokio::test]
    async fn reload_builtin_providers_and_refresh_swaps_snapshot_atomically() {
        use crate::core::config::setting_builders::SchemaBuilder;

        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        cm.register(Arc::new(StubModelConfigComponent {
            core: hare_plugin_api::config::ComponentCore::new(
                MODEL_CONFIG_ID.to_string(),
                "Models".to_string(),
                String::new(),
                hare_plugin_api::config::ComponentType::Core,
                1,
            ),
            schema: vec![
                SchemaBuilder::array("providers", "Providers", "")
                    .object_items(vec![
                        SchemaBuilder::text("id", "ID", "").build(),
                        SchemaBuilder::text("name", "Name", "").build(),
                        SchemaBuilder::text("protocol", "Protocol", "").build(),
                        SchemaBuilder::text("base_url", "URL", "").build(),
                        SchemaBuilder::text("api_key", "Key", "").build(),
                        SchemaBuilder::boolean("enabled", "Enabled", "").build(),
                        SchemaBuilder::array("models", "Models", "")
                            .object_items(vec![
                                SchemaBuilder::text("name", "Name", "").build(),
                                SchemaBuilder::text("kind", "Kind", "").build(),
                            ])
                            .build(),
                    ])
                    .build(),
            ],
            payload: std::sync::Mutex::new(serde_json::json!({
                "providers": [
                    {
                        "id": "openai",
                        "name": "OpenAI",
                        "protocol": "openai_compatible",
                        "base_url": "https://example.invalid/v1",
                        "api_key": "",
                        "enabled": true,
                        "models": [{ "name": "gpt-test", "kind": "chat" }]
                    },
                    {
                        "id": "ollama",
                        "name": "Ollama",
                        "protocol": "ollama",
                        "base_url": "://invalid-url",
                        "api_key": "",
                        "enabled": true,
                        "models": []
                    }
                ]
            })),
        }))
        .await
        .unwrap();

        let registry = ModelManager::new();
        let chat_kind = ModelKind::Chat {
            context_window: None,
            max_output: None,
            supports_stream: false,
            capabilities: vec![],
        };

        let p1_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        registry.register_provider(Arc::new(SlowListProvider {
            id: "custom",
            models: vec![model("custom/p1:m1", chat_kind.clone())],
            reply: "from-p1",
            chat_calls: p1_calls,
            list_started: None,
            list_release: None,
            list_delay: std::time::Duration::ZERO,
        }));
        registry.refresh_models().await;

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let p2_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        registry.register_provider(Arc::new(SlowListProvider {
            id: "custom",
            models: vec![model("custom/p2:m2", chat_kind)],
            reply: "from-p2",
            chat_calls: p2_calls,
            list_started: Some(started.clone()),
            list_release: Some(release.clone()),
            list_delay: std::time::Duration::from_millis(50),
        }));

        let reload_fut = registry.reload_builtin_providers_and_refresh(&cm);
        let check_fut = async {
            started.notified().await;
            let mid_models = registry.list_models();
            assert_eq!(mid_models.len(), 1);
            assert_eq!(mid_models[0].model_id, "custom/p1:m1");
            assert!(registry.model_info("openai/gpt-test").is_none());
            let resp = registry
                .chat(ModelChatRequest {
                    model_id: "custom/p1:m1".to_string(),
                    messages: vec![ModelChatMessage::text(ModelChatRole::User, "hi")],
                    temperature: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    tools: Vec::new(),
                    session_id: None,
                })
                .await
                .unwrap();
            assert_eq!(resp.content, "from-p1");
            release.notify_one();
        };
        tokio::join!(reload_fut, check_fut);

        assert!(registry.model_info("custom/p2:m2").is_some());
        assert!(registry.model_info("openai/gpt-test").is_some());
        assert!(registry.model_info("custom/p1:m1").is_none());
    }

    /// 验证 OpenCode 网关识别边界（内置预设、opencode.ai 及其子域、非 OpenCode 域名）及会话头解析/兜底/非法字符拦截。
    #[test]
    fn opencode_provider_detection_and_session_header_resolution() {
        let preset_proxy = ProviderConfig {
            preset_id: "opencode".to_string(),
            base_url: "https://proxy.example.com/go/openai/v1".to_string(),
            ..Default::default()
        };
        assert!(is_opencode_provider(&preset_proxy));

        let custom_opencode_root = ProviderConfig {
            preset_id: String::new(),
            base_url: "https://opencode.ai/inference/go/openai/v1".to_string(),
            ..Default::default()
        };
        assert!(is_opencode_provider(&custom_opencode_root));

        let custom_opencode_sub = ProviderConfig {
            preset_id: String::new(),
            base_url: "https://API.OpenCode.AI/inference/go/anthropic".to_string(),
            ..Default::default()
        };
        assert!(is_opencode_provider(&custom_opencode_sub));

        let lookalike = ProviderConfig {
            preset_id: String::new(),
            base_url: "https://not-opencode.ai/v1".to_string(),
            ..Default::default()
        };
        assert!(!is_opencode_provider(&lookalike));

        let openai = ProviderConfig {
            preset_id: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            ..Default::default()
        };
        assert!(!is_opencode_provider(&openai));
        assert_eq!(
            resolve_opencode_session_header(&openai, Some("conv-1")).unwrap(),
            None
        );

        assert_eq!(
            resolve_opencode_session_header(&custom_opencode_root, Some("  conv-99  "))
                .unwrap()
                .as_deref(),
            Some("conv-99")
        );
        let fallback = resolve_opencode_session_header(&custom_opencode_root, Some("   "))
            .unwrap()
            .expect("OpenCode 缺失或空白 session_id 应自动生成兜底 ID");
        assert!(fallback.starts_with("ses_") && fallback.len() > 4);

        for bad in ["conv\nbad", "conv\rbad", "会话-中文"] {
            let err = resolve_opencode_session_header(&custom_opencode_root, Some(bad))
                .expect_err("非法请求头字符应被拦截");
            assert!(matches!(err, ModelError::InvalidRequest(_)));
        }
    }

    /// 验证内置提供方重载清理失效内置实例（含 Anthropic 协议）、并保留第三方插件提供方。
    #[tokio::test]
    async fn reload_builtin_providers_replaces_stale_builtins_and_preserves_third_party() {
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        let component = Arc::new(ModelConfigComponent::new());
        cm.register(component).await.unwrap();

        let registry = ModelManager::new();
        registry.register_provider(Arc::new(StubProvider {
            id: "custom-plugin",
            models: vec![model(
                "custom-plugin/ext-chat",
                ModelKind::Chat {
                    context_window: None,
                    max_output: None,
                    supports_stream: false,
                    capabilities: vec![],
                },
            )],
            chat_result: Err(ModelError::NotSupported),
            embedding_result: Err(ModelError::NotSupported),
            chat_calls: Arc::new(Default::default()),
        }));

        let initial_settings = ModelConfigSettings {
            providers: vec![
                ProviderConfig {
                    id: "deepseek".to_string(),
                    name: "DeepSeek".to_string(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "https://api.deepseek.com/v1".to_string(),
                    api_key: "sk-1".to_string(),
                    enabled: true,
                    models: vec![ModelEntryConfig::chat("deepseek-chat")],
                    ..Default::default()
                },
                ProviderConfig {
                    id: "opencode-go".to_string(),
                    name: "OpenCode Go".to_string(),
                    protocol: ProviderProtocol::Anthropic,
                    base_url: "https://opencode.ai/inference/go/anthropic".to_string(),
                    api_key: "oc_sk_1".to_string(),
                    preset_id: "opencode".to_string(),
                    plan_id: "go".to_string(),
                    anthropic_auth: AnthropicAuthMode::Bearer,
                    enabled: true,
                    models: vec![ModelEntryConfig::chat("glm-5.1")],
                },
            ],
        };
        cm.apply_settings(
            MODEL_CONFIG_ID,
            serde_json::to_value(&initial_settings).unwrap(),
        )
        .await
        .unwrap();
        registry.reload_builtin_providers_and_refresh(&cm).await;

        assert!(registry.model_info("custom-plugin/ext-chat").is_some());
        assert!(registry.model_info("deepseek/deepseek-chat").is_some());
        assert!(registry.model_info("opencode-go/glm-5.1").is_some());

        // 禁用 deepseek 后：从 providers 移除，其余内置与第三方提供方仍保留
        let mut disabled_settings = initial_settings.clone();
        disabled_settings.providers[0].enabled = false;
        cm.apply_settings(
            MODEL_CONFIG_ID,
            serde_json::to_value(&disabled_settings).unwrap(),
        )
        .await
        .unwrap();
        registry.reload_builtin_providers_and_refresh(&cm).await;

        assert!(registry.model_info("deepseek/deepseek-chat").is_none());
        assert!(!registry.snapshot().providers.contains_key("deepseek"));
        assert!(registry.model_info("opencode-go/glm-5.1").is_some());
        assert!(registry.model_info("custom-plugin/ext-chat").is_some());
    }

    /// 验证 `ModelManager` 对外探测与模型拉取入口正确委托给 `discovery` 模块并在非法地址时返回可读错误。
    #[tokio::test]
    async fn model_manager_discovery_entrypoints_delegate_validation() {
        let manager = ModelManager::new();
        assert!(
            manager
                .test_provider_connection(
                    ProviderProtocol::OpenAiCompatible,
                    "   ",
                    "",
                    AnthropicAuthMode::XApiKey,
                )
                .await
                .is_err()
        );
        assert!(matches!(
            manager
                .fetch_remote_models(
                    ProviderProtocol::Ollama,
                    "ftp://localhost:11434",
                    "",
                    AnthropicAuthMode::XApiKey,
                )
                .await,
            Err(FetchModelsError::Failed(_))
        ));
    }

    /// 验证 embedding 校验维度优先采信请求覆盖的 `req.dimensions`，仅在未指定时回退模型原生维度。
    #[tokio::test]
    async fn embedding_validates_against_requested_dimensions_override() {
        struct DynamicDimProvider;

        #[async_trait]
        impl ModelProvider for DynamicDimProvider {
            fn provider_id(&self) -> String {
                "emb-dyn".to_string()
            }

            async fn list_models(&self) -> Result<Vec<ModelInfo>, ModelError> {
                Ok(vec![model(
                    "emb-dyn/m1",
                    ModelKind::Embedding {
                        context_window: Some(8192),
                        dimensions: Some(1024),
                        similarity: ModelSimilarity::Cosine,
                        capabilities: vec![EmbeddingCapability::OutputDimensions],
                    },
                )])
            }

            async fn chat(&self, _req: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
                Err(ModelError::NotSupported)
            }

            async fn stream_chat(
                &self,
                _req: ModelChatRequest,
                _tx: mpsc::Sender<ModelStreamChunk>,
            ) -> Result<(), ModelError> {
                Err(ModelError::NotSupported)
            }

            async fn embedding(
                &self,
                req: ModelEmbeddingRequest,
            ) -> Result<ModelEmbeddingResponse, ModelError> {
                let dims = match req.dimensions {
                    Some(256) => 256,
                    None if req.input.first().map(String::as_str) == Some("native") => 1024,
                    None => 512,
                    Some(other) => other,
                };
                Ok(ModelEmbeddingResponse {
                    model_id: req.model_id,
                    dimensions: dims,
                    vectors: vec![vec![0.1; dims as usize]],
                })
            }
        }

        let registry = ModelManager::new();
        registry.register_provider(Arc::new(DynamicDimProvider));
        registry.refresh_models().await;

        let override_resp = registry
            .embedding(ModelEmbeddingRequest {
                model_id: "emb-dyn/m1".to_string(),
                input: vec!["cropped".to_string()],
                template_args: None,
                task_type: SemanticTask::RetrievalDocument,
                dimensions: Some(256),
            })
            .await
            .expect("指定 req.dimensions=256 且返回 256 维向量应通过校验");
        assert_eq!(override_resp.dimensions, 256);

        let native_resp = registry
            .embedding(ModelEmbeddingRequest {
                model_id: "emb-dyn/m1".to_string(),
                input: vec!["native".to_string()],
                template_args: None,
                task_type: SemanticTask::RetrievalDocument,
                dimensions: None,
            })
            .await
            .expect("未指定 req.dimensions 且返回原生 1024 维向量应通过校验");
        assert_eq!(native_resp.dimensions, 1024);

        let bad_native = registry
            .embedding(ModelEmbeddingRequest {
                model_id: "emb-dyn/m1".to_string(),
                input: vec!["wrong-dim".to_string()],
                template_args: None,
                task_type: SemanticTask::RetrievalDocument,
                dimensions: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(bad_native, ModelError::Transport(_)));
    }

    #[test]
    fn format_model_option_label_uses_provider_display_or_id_fallback() {
        let chat_kind = ModelKind::Chat {
            context_window: None,
            max_output: None,
            supports_stream: true,
            capabilities: Vec::new(),
        };
        let named = ModelInfo {
            model_id: "deepseek/deepseek-chat".to_string(),
            name: "DeepSeek Chat".to_string(),
            kind: chat_kind.clone(),
            provider: "deepseek".to_string(),
            provider_name: "DeepSeek".to_string(),
        };
        let unnamed_provider = ModelInfo {
            model_id: "ollama/qwen3:8b".to_string(),
            name: "qwen3:8b".to_string(),
            kind: chat_kind,
            provider: "ollama".to_string(),
            provider_name: "   ".to_string(),
        };
        assert_eq!(
            format_model_option_label(&named),
            "DeepSeek · DeepSeek Chat"
        );
        assert_eq!(
            format_model_option_label(&unnamed_provider),
            "ollama · qwen3:8b"
        );
    }
}
