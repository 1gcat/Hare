//! 内置模型服务的统一配置模型与领域校验规则。
//!
//! 多实例提供商及纳管模型配置由 `model-config` 组件（`MODEL_CONFIG_ID`）单一权威持久化，
//! 供 `ModelManager`、内置模型提供方（OpenAI 兼容 / Anthropic / Ollama）与 GPUI 模型管理页共用。

use super::presets::is_valid_provider_id;
use hare_plugin_api::services::model::{ChatCapability, EmbeddingCapability, ModelSimilarity};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::HashSet;

/// 统一模型配置组件 ID（全局唯一权威常量）。
pub const MODEL_CONFIG_ID: &str = "model-config";

/// Serde 布尔字段默认值辅助函数（返回 `true`）。
fn default_true() -> bool {
    true
}

/// 返回 reasoning 档位默认值（`"none"`）。
fn default_reasoning_effort() -> String {
    "none".to_string()
}

/// 返回未获取模型元数据时的上下文长度默认值（`0`）。
fn default_context_length() -> u32 {
    0
}

/// chat 条目的默认能力声明。
///
/// 默认声明 `tools` 与 `reasoning`：主流 chat 模型均已支持工具调用，默认勾选免去逐条配置；
/// 能力清单仍是 provider 校验请求的依据，模型不支持时用户需在条目里取消勾选。
pub(super) fn default_chat_capabilities() -> Vec<ChatCapability> {
    vec![ChatCapability::Reasoning, ChatCapability::Tools]
}

/// embedding 条目的默认能力声明。
fn default_embedding_capabilities() -> Vec<EmbeddingCapability> {
    vec![EmbeddingCapability::OutputDimensions]
}

/// chat 模型的通用生成参数与模型元数据。
///
/// 仅由 `ModelEntryConfig::Chat` 使用；`temperature`、`max_tokens` 与 `top_p` 为 `None`
/// 时不向远端服务发送对应采样参数，由服务端默认值决定。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatModelConfig {
    /// 采样温度（0.0-2.0）；`None` 表示不主动下发，跟随模型服务端默认。
    #[serde(rename = "temperature", default)]
    pub temperature: Option<f64>,
    /// 单次最大输出 token（≥ 1）；`None` 表示不主动限制输出上限。
    #[serde(rename = "max_tokens", default)]
    pub max_tokens: Option<u32>,
    /// 核采样阈值（0.0-1.0）；`None` 表示不主动下发，跟随模型服务端默认。
    #[serde(rename = "top_p", default)]
    pub top_p: Option<f64>,
    /// 深度思考档位（`"none"` / `"low"` / `"medium"` / `"high"`）；默认 `"none"`。
    #[serde(rename = "reasoning_effort", default = "default_reasoning_effort")]
    pub reasoning_effort: String,
    /// provider 声明的最大上下文长度（仅 Ollama 元数据采集写入）；`0` 表示尚未获取。
    #[serde(rename = "context_length", default = "default_context_length")]
    pub context_length: u32,
    /// 模型声明支持的 chat 能力清单（`reasoning` / `tools`）。
    #[serde(default = "default_chat_capabilities", rename = "chat_capabilities")]
    pub capabilities: Vec<ChatCapability>,
}

impl Default for ChatModelConfig {
    /// 构造全部可选采样参数为 `None`、推理档位为 `"none"`、默认支持 `reasoning + tools` 的 chat 配置。
    fn default() -> Self {
        Self {
            temperature: None,
            max_tokens: None,
            top_p: None,
            reasoning_effort: default_reasoning_effort(),
            context_length: default_context_length(),
            capabilities: default_chat_capabilities(),
        }
    }
}

/// embedding 模型的通用输出配置与模型元数据。
///
/// 仅由 `ModelEntryConfig::Embedding` 使用；`dimensions` 为 `None` 时使用模型原生输出维度。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingModelConfig {
    /// 模型原生向量输出维度（≥ 1）；`None` 表示未声明或跟随服务端原生维度。
    #[serde(rename = "dimensions", default)]
    pub dimensions: Option<u32>,
    /// provider 声明的最大输入上下文长度；`0` 表示尚未获取。
    #[serde(rename = "context_length", default = "default_context_length")]
    pub context_length: u32,
    /// 模型推荐的向量相似度计算方式（默认 `Cosine`）。
    #[serde(rename = "similarity", default)]
    pub similarity: ModelSimilarity,
    /// 模型声明支持的 embedding 能力清单（如 `outputDimensions`）。
    #[serde(
        default = "default_embedding_capabilities",
        rename = "embedding_capabilities"
    )]
    pub capabilities: Vec<EmbeddingCapability>,
}

impl Default for EmbeddingModelConfig {
    /// 构造默认 embedding 配置（原生维度未声明、余弦相似度、支持 `outputDimensions`）。
    fn default() -> Self {
        Self {
            dimensions: None,
            context_length: default_context_length(),
            similarity: ModelSimilarity::default(),
            capabilities: default_embedding_capabilities(),
        }
    }
}

/// 单个模型条目：按模型种类隔离宿主配置字段与启停状态。
///
/// 由 `model-config` 组件持久化并由 `OpenAiCompatibleProvider` / `OllamaProvider` 消费；
/// Chat 与 Embedding 分支通过 `ModelEntryConfigRepr` 序列化为带 `kind` 标签的平铺 JSON 对象。
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEntryConfig {
    /// chat 模型条目；由文本生成 provider 清单与 chat 调用消费。
    Chat {
        /// provider 内部模型原始 ID（如 `"deepseek-chat"`、`"anthropic/claude-3.5-sonnet"`）；禁止为空。
        name: String,
        /// 用户可见的模型显示别名；空串表示展示时回退到 `name`。
        display_name: String,
        /// 是否启用该模型条目；`false` 时从 `ModelService::list_models()` 排除。
        enabled: bool,
        /// chat 模型生成参数与能力声明。
        config: ChatModelConfig,
    },
    /// embedding 模型条目；由向量 provider 清单与 embedding 调用消费。
    Embedding {
        /// provider 内部模型原始 ID；禁止为空。
        name: String,
        /// 用户可见的模型显示别名；空串表示展示时回退到 `name`。
        display_name: String,
        /// 是否启用该模型条目；`false` 时从 `ModelService::list_models()` 排除。
        enabled: bool,
        /// embedding 输出配置与能力声明。
        config: EmbeddingModelConfig,
    },
}

/// 模型条目的内部平铺序列化表示。
///
/// 仅限本文件内使用，用于保持设置 JSON 的 `kind` 标签与显式 `snake_case` 字段。
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind")]
enum ModelEntryConfigRepr {
    /// chat 平铺配置，缺失字段使用 `ChatModelConfig` 默认值。
    #[serde(rename = "chat")]
    Chat {
        /// provider 内部模型名。
        #[serde(rename = "name", default)]
        name: String,
        /// 模型显示别名；空串表示回退到 `name`。
        #[serde(rename = "display_name", default)]
        display_name: String,
        /// 是否启用该模型；缺省时视为启用（兼容历史持久化 JSON）。
        #[serde(rename = "enabled", default = "default_true")]
        enabled: bool,
        /// chat 配置字段，平铺到条目对象。
        #[serde(flatten)]
        config: ChatModelConfig,
    },
    /// embedding 平铺配置，缺失字段使用 `EmbeddingModelConfig` 默认值。
    #[serde(rename = "embedding")]
    Embedding {
        /// provider 内部模型名。
        #[serde(rename = "name", default)]
        name: String,
        /// 模型显示别名；空串表示回退到 `name`。
        #[serde(rename = "display_name", default)]
        display_name: String,
        /// 是否启用该模型；缺省时视为启用（兼容历史持久化 JSON）。
        #[serde(rename = "enabled", default = "default_true")]
        enabled: bool,
        /// embedding 配置字段，平铺到条目对象。
        #[serde(flatten)]
        config: EmbeddingModelConfig,
    },
}

impl From<ModelEntryConfig> for ModelEntryConfigRepr {
    fn from(value: ModelEntryConfig) -> Self {
        match value {
            ModelEntryConfig::Chat {
                name,
                display_name,
                enabled,
                config,
            } => Self::Chat {
                name,
                display_name,
                enabled,
                config,
            },
            ModelEntryConfig::Embedding {
                name,
                display_name,
                enabled,
                config,
            } => Self::Embedding {
                name,
                display_name,
                enabled,
                config,
            },
        }
    }
}

impl From<ModelEntryConfigRepr> for ModelEntryConfig {
    fn from(value: ModelEntryConfigRepr) -> Self {
        match value {
            ModelEntryConfigRepr::Chat {
                name,
                display_name,
                enabled,
                config,
            } => Self::Chat {
                name,
                display_name,
                enabled,
                config,
            },
            ModelEntryConfigRepr::Embedding {
                name,
                display_name,
                enabled,
                config,
            } => Self::Embedding {
                name,
                display_name,
                enabled,
                config,
            },
        }
    }
}

impl Serialize for ModelEntryConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // 下发形状的唯一构造是 ModelEntryConfigRepr 的 From 实现，此处只做转接。
        ModelEntryConfigRepr::from(self.clone()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ModelEntryConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let mut value = Value::deserialize(deserializer)?;
        if let Value::Object(object) = &mut value {
            object
                .entry("kind".to_string())
                .or_insert_with(|| Value::String("chat".to_string()));
        }
        ModelEntryConfigRepr::deserialize(value)
            .map(Into::into)
            .map_err(serde::de::Error::custom)
    }
}

impl ModelEntryConfig {
    /// 创建默认启用的 chat 模型条目（显示名为空，表示回退到模型名）。
    ///
    /// 参数：`name` - provider 内部模型 ID。
    /// 返回：默认参数且启用的 `ModelEntryConfig::Chat`。
    pub fn chat(name: &str) -> Self {
        Self::Chat {
            name: name.to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig::default(),
        }
    }

    /// 创建默认启用的 embedding 模型条目（显示名为空，表示回退到模型名）。
    ///
    /// 参数：`name` - provider 内部模型 ID。
    /// 返回：默认参数且启用的 `ModelEntryConfig::Embedding`。
    pub fn embedding(name: &str) -> Self {
        Self::Embedding {
            name: name.to_string(),
            display_name: String::new(),
            enabled: true,
            config: EmbeddingModelConfig::default(),
        }
    }

    /// 返回 provider 内部模型原始 ID，供清单与调用路由匹配。
    pub fn name(&self) -> &str {
        match self {
            Self::Chat { name, .. } | Self::Embedding { name, .. } => name,
        }
    }

    /// 返回配置的显示别名原始字符串（空串表示未自定义别名）。
    pub fn display_name(&self) -> &str {
        match self {
            Self::Chat { display_name, .. } | Self::Embedding { display_name, .. } => display_name,
        }
    }

    /// 返回实际用于展示的模型名称：非空显示别名优先，否则回退到原始模型 `name`。
    pub fn effective_display_name(&self) -> &str {
        let trimmed = self.display_name().trim();
        if trimmed.is_empty() {
            self.name()
        } else {
            trimmed
        }
    }

    /// 返回该模型条目是否处于启用状态。
    pub fn enabled(&self) -> bool {
        match self {
            Self::Chat { enabled, .. } | Self::Embedding { enabled, .. } => *enabled,
        }
    }
}

/// 提供商接入协议类型 —— 区分内置模型服务的通信协议。
///
/// 由 `core::model::presets`、`core::model::discovery`、`ProviderConfig`
/// 及 GPUI 模型管理页共用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProviderProtocol {
    /// OpenAI 兼容协议（`/v1/chat/completions`、`/v1/embeddings`、`/v1/models`）；
    /// 默认协议变体，序列化键 `"openai_compatible"`，供各 OpenAI 兼容厂商预设与自定义端点使用。
    #[default]
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
    /// Anthropic Messages 原生协议（`/v1/messages`、`/v1/models`）；
    /// 序列化键 `"anthropic"`，支持扩展思考块透传、工具调用与严格互斥鉴权头。
    #[serde(rename = "anthropic")]
    Anthropic,
    /// Ollama 原生协议（`/api/chat`、`/api/embeddings`、`/api/tags`、`/api/show`）；
    /// 序列化键 `"ollama"`，供本机或局域网 Ollama 服务使用。
    #[serde(rename = "ollama")]
    Ollama,
}

/// Anthropic Messages 协议鉴权请求头模式（仅对 `ProviderProtocol::Anthropic` 生效）。
///
/// `x-api-key` 与 `Authorization: Bearer` 严格互斥二选一，避免部分兼容网关收到双鉴权头返回 HTTP 401。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AnthropicAuthMode {
    /// 标准 Anthropic 请求头：`x-api-key: <key>`（Anthropic 官方、百炼、小米、智谱、Kimi、火山方舟、MiniMax）。
    #[default]
    #[serde(rename = "x_api_key")]
    XApiKey,
    /// Bearer 令牌请求头：`Authorization: Bearer <key>`（OpenCode Console/Go 及兼容代理网关）。
    #[serde(rename = "bearer")]
    Bearer,
}

/// 单个模型提供商实例的持久化配置。
///
/// 由 `ModelConfigSettings::providers` 持有，经 `model-config` 组件读写；
/// `ModelManager` 按 `enabled == true` 的实例构造运行时 `ModelProvider` 并以 `id` 路由调用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// 提供商实例稳定标识（如 `"deepseek"`、`"opencode-go"`、`"openrouter"`）；
    /// 非空且仅含 ASCII `[a-z0-9_-]`（严禁包含 `/`），作为 `model_id` 的 `{provider}/` 前缀。
    #[serde(rename = "id", default)]
    pub id: String,
    /// 用户可见的提供商展示名称（如 `"DeepSeek"`、`"OpenCode Go"`）；允许随时重命名而不改变 `id`。
    #[serde(rename = "name", default)]
    pub name: String,
    /// 提供商通信协议类型（OpenAI 兼容、Anthropic 原生或 Ollama 原生）。
    #[serde(rename = "protocol", default)]
    pub protocol: ProviderProtocol,
    /// API 服务根地址（OpenAI 兼容含版本路径，Anthropic 含或不含 `/v1`，Ollama 为根地址）。
    #[serde(rename = "base_url", default)]
    pub base_url: String,
    /// 认证密钥（Ollama 忽略；其余协议为空时不发送鉴权头；敏感字段）。
    #[serde(rename = "api_key", default)]
    pub api_key: String,
    /// 关联的内置厂商预设 ID（空串表示自定义提供商）。
    #[serde(rename = "preset_id", default)]
    pub preset_id: String,
    /// 关联的内置套餐预设 ID（空串表示无套餐区分或自定义）。
    #[serde(rename = "plan_id", default)]
    pub plan_id: String,
    /// Anthropic 协议鉴权头模式（仅 `protocol == Anthropic` 时生效，默认 `XApiKey`）。
    #[serde(rename = "anthropic_auth", default)]
    pub anthropic_auth: AnthropicAuthMode,
    /// 是否启用该提供商实例；默认 `true`，禁用后从活跃模型目录中移除并保持配置不丢。
    #[serde(rename = "enabled", default = "default_true")]
    pub enabled: bool,
    /// 该提供商下显式纳管的模型条目列表。
    #[serde(rename = "models", default)]
    pub models: Vec<ModelEntryConfig>,
}

impl Default for ProviderConfig {
    /// 构造默认启用的 `OpenAiCompatible` 空提供商配置。
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            protocol: ProviderProtocol::default(),
            base_url: String::new(),
            api_key: String::new(),
            preset_id: String::new(),
            plan_id: String::new(),
            anthropic_auth: AnthropicAuthMode::default(),
            enabled: default_true(),
            models: Vec::new(),
        }
    }
}

/// 统一模型服务的顶层持久化配置结构（对应组件 `model-config`）。
///
/// 经 `ModelConfigComponent` 持久化为单一 JSON 对象，仅管理模型池内的多实例提供商，
/// 不再持有任何全局默认模型字段；消费方各自声明并保存自己的模型选择。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelConfigSettings {
    /// 多实例模型提供商配置列表；出厂默认为空列表。
    #[serde(rename = "providers", default)]
    pub providers: Vec<ProviderConfig>,
}

/// 校验 `ModelConfigSettings` 的领域不变量：提供商 ID 合法性/唯一性、模型名非空/同提供方唯一性与数值范围。
///
/// 参数：`settings` - 待校验的统一模型配置结构引用。
/// 返回：全部约束满足返回 `Ok(())`；任一约束违反返回可读中文错误说明。
pub fn validate_model_config_settings(settings: &ModelConfigSettings) -> Result<(), String> {
    let mut seen_providers = HashSet::with_capacity(settings.providers.len());
    for provider in &settings.providers {
        if !is_valid_provider_id(&provider.id) {
            return Err(format!(
                "提供商 ID `{}` 非法：必须非空且仅包含小写字母、数字、`_` 或 `-`（禁止包含 `/`）",
                provider.id
            ));
        }
        if !seen_providers.insert(provider.id.as_str()) {
            return Err(format!("存在重复的提供商 ID `{}`", provider.id));
        }

        let mut seen_models = HashSet::with_capacity(provider.models.len());
        for entry in &provider.models {
            let model_name = entry.name();
            if model_name.trim().is_empty() {
                return Err(format!("提供商 `{}` 中存在空的模型 ID", provider.id));
            }
            if !seen_models.insert(model_name) {
                return Err(format!(
                    "提供商 `{}` 下存在重复的模型 ID `{model_name}`",
                    provider.id
                ));
            }

            match entry {
                ModelEntryConfig::Chat { config, .. } => {
                    if let Some(temperature) = config.temperature
                        && (!temperature.is_finite() || !(0.0..=2.0).contains(&temperature))
                    {
                        return Err(format!(
                            "模型 `{}/{model_name}` 的 temperature ({temperature}) 必须在 0.0..=2.0 范围内",
                            provider.id
                        ));
                    }
                    if let Some(max_tokens) = config.max_tokens
                        && max_tokens == 0
                    {
                        return Err(format!(
                            "模型 `{}/{model_name}` 的 max_tokens 必须大于 0",
                            provider.id
                        ));
                    }
                    if let Some(top_p) = config.top_p
                        && (!top_p.is_finite() || !(0.0..=1.0).contains(&top_p))
                    {
                        return Err(format!(
                            "模型 `{}/{model_name}` 的 top_p ({top_p}) 必须在 0.0..=1.0 范围内",
                            provider.id
                        ));
                    }
                    if !matches!(
                        config.reasoning_effort.as_str(),
                        "none" | "low" | "medium" | "high"
                    ) {
                        return Err(format!(
                            "模型 `{}/{model_name}` 的 reasoning_effort `{}` 无效",
                            provider.id, config.reasoning_effort
                        ));
                    }
                }
                ModelEntryConfig::Embedding { config, .. } => {
                    if config.dimensions == Some(0) {
                        return Err(format!(
                            "模型 `{}/{model_name}` 的 dimensions 必须大于 0（或留空使用原生维度）",
                            provider.id
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_config_settings_has_only_providers_and_preserves_anthropic_auth_and_preset_ids() {
        let default_settings = ModelConfigSettings::default();
        assert!(default_settings.providers.is_empty());

        let default_json = serde_json::to_value(&default_settings).unwrap();
        assert_eq!(default_json, serde_json::json!({ "providers": [] }));

        let partial: ModelConfigSettings = serde_json::from_value(serde_json::json!({
            "providers": [
                {
                    "id": "deepseek",
                    "models": [
                        { "name": "deepseek-chat" }
                    ]
                }
            ]
        }))
        .unwrap();
        assert_eq!(partial.providers.len(), 1);
        assert_eq!(
            partial.providers[0].protocol,
            ProviderProtocol::OpenAiCompatible
        );
        assert_eq!(partial.providers[0].preset_id, "");
        assert_eq!(partial.providers[0].plan_id, "");
        assert_eq!(
            partial.providers[0].anthropic_auth,
            AnthropicAuthMode::XApiKey
        );
        assert!(partial.providers[0].enabled);
        assert_eq!(partial.providers[0].models.len(), 1);
        assert!(partial.providers[0].models[0].enabled());
        assert_eq!(partial.providers[0].models[0].display_name(), "");

        let zero_temp_entry = ModelEntryConfig::Chat {
            name: "deepseek-chat".to_string(),
            display_name: "DeepSeek Chat".to_string(),
            enabled: true,
            config: ChatModelConfig {
                temperature: Some(0.0),
                max_tokens: None,
                top_p: None,
                ..Default::default()
            },
        };
        let entry_json = serde_json::to_value(&zero_temp_entry).unwrap();
        assert_eq!(entry_json["temperature"], serde_json::json!(0.0));
        assert!(
            entry_json.get("max_tokens").is_some_and(Value::is_null),
            "None 字段必须序列化为 null，不能跳过: {entry_json}"
        );
        assert!(
            entry_json.get("top_p").is_some_and(Value::is_null),
            "None 字段必须序列化为 null，不能跳过: {entry_json}"
        );

        let roundtrip_entry: ModelEntryConfig = serde_json::from_value(entry_json).unwrap();
        assert_eq!(roundtrip_entry, zero_temp_entry);
        if let ModelEntryConfig::Chat { config, .. } = roundtrip_entry {
            assert_eq!(config.temperature, Some(0.0));
            assert_eq!(config.max_tokens, None);
            assert_eq!(config.top_p, None);
        }

        let emb_default = EmbeddingModelConfig::default();
        let emb_json = serde_json::to_value(&emb_default).unwrap();
        assert!(
            emb_json.get("dimensions").is_some_and(Value::is_null),
            "EmbeddingModelConfig.dimensions 为 None 时必须序列化为 null: {emb_json}"
        );

        let full = ModelConfigSettings {
            providers: vec![ProviderConfig {
                id: "opencode-go".to_string(),
                name: "OpenCode Go".to_string(),
                protocol: ProviderProtocol::Anthropic,
                base_url: "https://opencode.ai/inference/go/anthropic".to_string(),
                api_key: "oc_sk_test".to_string(),
                preset_id: "opencode".to_string(),
                plan_id: "go".to_string(),
                anthropic_auth: AnthropicAuthMode::Bearer,
                enabled: true,
                models: vec![zero_temp_entry],
            }],
        };
        let full_json = serde_json::to_value(&full).unwrap();
        let full_back: ModelConfigSettings = serde_json::from_value(full_json).unwrap();
        assert_eq!(full_back, full);
    }

    #[test]
    fn validate_model_config_rejects_duplicate_or_invalid_provider_ids_and_duplicate_models() {
        let provider_with = |id: &str, models: Vec<ModelEntryConfig>| ProviderConfig {
            id: id.to_string(),
            name: "Test".to_string(),
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://example.com/v1".to_string(),
            api_key: String::new(),
            enabled: true,
            models,
            ..Default::default()
        };

        assert!(validate_model_config_settings(&ModelConfigSettings::default()).is_ok());

        // 非法 provider id：含 `/` 与空串
        assert!(
            validate_model_config_settings(&ModelConfigSettings {
                providers: vec![provider_with("a/b", vec![])],
            })
            .is_err()
        );
        assert!(
            validate_model_config_settings(&ModelConfigSettings {
                providers: vec![provider_with("", vec![])],
            })
            .is_err()
        );

        // 重复 provider id
        assert!(
            validate_model_config_settings(&ModelConfigSettings {
                providers: vec![
                    provider_with("deepseek", vec![]),
                    provider_with("deepseek", vec![]),
                ],
            })
            .is_err()
        );

        // 空模型名
        assert!(
            validate_model_config_settings(&ModelConfigSettings {
                providers: vec![provider_with("deepseek", vec![ModelEntryConfig::chat("")])],
            })
            .is_err()
        );

        // 同一提供方内模型重名
        assert!(
            validate_model_config_settings(&ModelConfigSettings {
                providers: vec![provider_with(
                    "deepseek",
                    vec![
                        ModelEntryConfig::chat("deepseek-chat"),
                        ModelEntryConfig::chat("deepseek-chat"),
                    ],
                )],
            })
            .is_err()
        );

        // temperature 越界 (2.5 > 2.0)
        assert!(
            validate_model_config_settings(&ModelConfigSettings {
                providers: vec![provider_with(
                    "deepseek",
                    vec![ModelEntryConfig::Chat {
                        name: "deepseek-chat".to_string(),
                        display_name: String::new(),
                        enabled: true,
                        config: ChatModelConfig {
                            temperature: Some(2.5),
                            ..Default::default()
                        },
                    }],
                )],
            })
            .is_err()
        );

        // dimensions 为 Some(0) 非法
        assert!(
            validate_model_config_settings(&ModelConfigSettings {
                providers: vec![provider_with(
                    "ollama",
                    vec![ModelEntryConfig::Embedding {
                        name: "bge-m3".to_string(),
                        display_name: String::new(),
                        enabled: true,
                        config: EmbeddingModelConfig {
                            dimensions: Some(0),
                            ..Default::default()
                        },
                    }],
                )],
            })
            .is_err()
        );
    }

    #[test]
    fn entry_without_kind_defaults_to_chat() {
        let entry: ModelEntryConfig =
            serde_json::from_value(serde_json::json!({ "name": "qwen3:8b" })).unwrap();
        assert!(matches!(entry, ModelEntryConfig::Chat { .. }));
        assert!(entry.enabled());
        assert_eq!(entry.display_name(), "");
    }

    #[test]
    fn embedding_entry_uses_only_embedding_configuration() {
        let entry: ModelEntryConfig = serde_json::from_value(serde_json::json!({
            "name": "gemma-embedding",
            "kind": "embedding",
            "context_length": 8192,
            "similarity": "dotProduct",
            "embedding_capabilities": ["outputDimensions"]
        }))
        .unwrap();
        let ModelEntryConfig::Embedding { config, .. } = entry else {
            panic!("expected embedding entry");
        };
        assert_eq!(config.context_length, 8192);
        assert_eq!(config.dimensions, None);
        assert_eq!(config.similarity, ModelSimilarity::DotProduct);
    }

    #[test]
    fn entry_roundtrip_preserves_kind_specific_params() {
        let entry = ModelEntryConfig::Chat {
            name: "gpt-4o-mini".to_string(),
            display_name: "GPT-4o mini".to_string(),
            enabled: true,
            config: ChatModelConfig {
                temperature: Some(0.7),
                max_tokens: Some(1024),
                top_p: Some(0.9),
                reasoning_effort: "medium".to_string(),
                context_length: 128000,
                ..Default::default()
            },
        };
        let json = serde_json::to_value(&entry).unwrap();
        let back: ModelEntryConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back, entry);
    }

    /// 验证 temperature/top_p 序列化保持十进制精度，不因 f32 扩宽产生 0.699999988079071 类漂移。
    #[test]
    fn chat_model_float_params_preserve_decimal_representation_in_json() {
        let entry = ModelEntryConfig::Chat {
            name: "gpt-4o-mini".to_string(),
            display_name: String::new(),
            enabled: true,
            config: ChatModelConfig {
                temperature: Some(0.7),
                top_p: Some(0.9),
                ..Default::default()
            },
        };
        let value = serde_json::to_value(&entry).unwrap();
        assert_eq!(value["temperature"].to_string(), "0.7");
        assert_eq!(value["top_p"].to_string(), "0.9");
    }

    /// 验证四类模型设置结构序列化键名均为显式 snake_case，且与配置 schema 完全一致。
    #[test]
    fn settings_serialize_with_expected_snake_case_keys() {
        let chat_json = serde_json::to_value(ChatModelConfig::default()).unwrap();
        let chat_obj = chat_json.as_object().unwrap();
        for key in [
            "temperature",
            "max_tokens",
            "top_p",
            "reasoning_effort",
            "context_length",
            "chat_capabilities",
        ] {
            assert!(chat_obj.contains_key(key), "ChatModelConfig 缺少键 {key}");
        }

        let emb_json = serde_json::to_value(EmbeddingModelConfig::default()).unwrap();
        let emb_obj = emb_json.as_object().unwrap();
        for key in [
            "dimensions",
            "context_length",
            "similarity",
            "embedding_capabilities",
        ] {
            assert!(
                emb_obj.contains_key(key),
                "EmbeddingModelConfig 缺少键 {key}"
            );
        }

        let cfg_json = serde_json::to_value(ModelConfigSettings::default()).unwrap();
        let cfg_obj = cfg_json.as_object().unwrap();
        assert_eq!(cfg_obj.len(), 1);
        assert!(cfg_obj.contains_key("providers"));
        assert!(!cfg_obj.contains_key("defaults"));

        let provider_json = serde_json::to_value(ProviderConfig::default()).unwrap();
        let provider_obj = provider_json.as_object().unwrap();
        for key in [
            "id",
            "name",
            "protocol",
            "base_url",
            "api_key",
            "preset_id",
            "plan_id",
            "anthropic_auth",
            "enabled",
            "models",
        ] {
            assert!(
                provider_obj.contains_key(key),
                "ProviderConfig 缺少键 {key}"
            );
        }
    }

    /// 验证 ProviderProtocol 与 AnthropicAuthMode 默认值及显式 snake_case 序列化往返。
    #[test]
    fn provider_protocol_and_anthropic_auth_roundtrip_with_explicit_snake_case_names() {
        assert_eq!(
            ProviderProtocol::default(),
            ProviderProtocol::OpenAiCompatible
        );
        for (proto, wire) in [
            (ProviderProtocol::OpenAiCompatible, "openai_compatible"),
            (ProviderProtocol::Anthropic, "anthropic"),
            (ProviderProtocol::Ollama, "ollama"),
        ] {
            assert_eq!(
                serde_json::to_value(proto).unwrap(),
                serde_json::json!(wire)
            );
            let decoded: ProviderProtocol =
                serde_json::from_value(serde_json::json!(wire)).unwrap();
            assert_eq!(decoded, proto);
        }

        assert_eq!(AnthropicAuthMode::default(), AnthropicAuthMode::XApiKey);
        for (auth, wire) in [
            (AnthropicAuthMode::XApiKey, "x_api_key"),
            (AnthropicAuthMode::Bearer, "bearer"),
        ] {
            assert_eq!(serde_json::to_value(auth).unwrap(), serde_json::json!(wire));
            let decoded: AnthropicAuthMode =
                serde_json::from_value(serde_json::json!(wire)).unwrap();
            assert_eq!(decoded, auth);
        }
    }
}
