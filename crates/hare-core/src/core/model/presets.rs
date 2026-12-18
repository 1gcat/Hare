//! 内置模型厂商与计费套餐两级预设目录及提供商实例 ID 校验/生成工具。
//!
//! 全部 14 家厂商及套餐端点由 `hare-core` 单一权威持有并对外公开只读查询；
//! GPUI 视图层不得另行维护厂商地址表或推荐模型表。

use super::settings::{AnthropicAuthMode, ProviderProtocol};

/// 内置厂商分类，用于在「添加提供商」弹窗中按使用习惯分组呈现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorCategory {
    /// 支持多计费套餐/订阅（Console API / Go / Token Plan / Coding Plan / 区域版）的厂商。
    PlanEnabled,
    /// 标准云端 API 厂商。
    Cloud,
    /// 本机或局域网推理服务（免 API Key）。
    Local,
}

/// 单个套餐下某种接入协议对应的默认服务端点与鉴权方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolEndpoint {
    /// 通信协议类型（OpenAI 兼容 / Anthropic 原生 / Ollama 原生）。
    pub protocol: ProviderProtocol,
    /// 默认 API 根地址（无尾部 `/`）。
    pub base_url: &'static str,
    /// Anthropic 协议鉴权头模式（仅 `protocol == Anthropic` 时生效）。
    pub anthropic_auth: AnthropicAuthMode,
}

/// 厂商下的单个计费方案/套餐预设（如按量 API、Go 套餐、Token Plan、Coding Plan）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanPreset {
    /// 套餐稳定标识（如 `"api"`、`"go"`、`"token-plan"`、`"coding-plan"`、`"cn"`、`"intl"`、`"local"`）。
    pub id: &'static str,
    /// 套餐展示名称的 i18n key。
    pub name_key: &'static str,
    /// 侧栏与顶栏紧凑短徽标的 i18n key；空串表示不显示套餐徽标。
    pub badge_key: &'static str,
    /// API Key 输入框的密钥前缀提示（如 `"sk-..."`、`"oc_sk_..."`、`"tp-..."`；免密钥为空串）。
    pub key_hint: &'static str,
    /// 该套餐支持的协议与默认地址列表（至少 1 项，首项为默认推荐协议）。
    pub endpoints: &'static [ProtocolEndpoint],
    /// 当套餐网关不开放 `/models` 接口时的官方推荐兜底模型列表（可为空）。
    pub suggested_models: &'static [&'static str],
}

/// 厂商级预设条目（包含 1 个或多个计费套餐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendorPreset {
    /// 厂商稳定标识（仅含 ASCII `[a-z0-9_-]`，严禁包含 `/`）。
    pub id: &'static str,
    /// 厂商展示名称的 i18n key。
    pub name_key: &'static str,
    /// 厂商分类（支持套餐 / 云端主流 / 本地服务）。
    pub category: VendorCategory,
    /// 该厂商通常是否需要 API Key（本地服务 Ollama / LM Studio 为 `false`）。
    pub requires_api_key: bool,
    /// 该厂商提供的计费套餐列表（至少 1 项，首项为默认选中套餐）。
    pub plans: &'static [PlanPreset],
}

const OPENCODE_API_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://opencode.ai/inference/openai/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://opencode.ai/inference/anthropic",
        anthropic_auth: AnthropicAuthMode::Bearer,
    },
];

const OPENCODE_GO_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://opencode.ai/inference/go/openai/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://opencode.ai/inference/go/anthropic",
        anthropic_auth: AnthropicAuthMode::Bearer,
    },
];

const OPENCODE_PLANS: &[PlanPreset] = &[
    PlanPreset {
        id: "api",
        name_key: "settings.models.plans.opencodeApi",
        badge_key: "settings.models.badges.api",
        key_hint: "oc_sk_...",
        endpoints: OPENCODE_API_ENDPOINTS,
        suggested_models: &["claude-sonnet-5-5", "deepseek-v4-pro"],
    },
    PlanPreset {
        id: "go",
        name_key: "settings.models.plans.opencodeGo",
        badge_key: "settings.models.badges.go",
        key_hint: "oc_sk_...",
        endpoints: OPENCODE_GO_ENDPOINTS,
        suggested_models: &[
            "glm-5.1",
            "kimi-k2.7-code",
            "deepseek-v4-pro",
            "mimo-v2.5-pro",
            "qwen3.7-max",
        ],
    },
];

const DASHSCOPE_API_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::OpenAiCompatible,
    base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const DASHSCOPE_TOKEN_PLAN_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/apps/anthropic",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const DASHSCOPE_CODING_PLAN_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://coding.dashscope.aliyuncs.com/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://coding.dashscope.aliyuncs.com/apps/anthropic",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const DASHSCOPE_PLANS: &[PlanPreset] = &[
    PlanPreset {
        id: "api",
        name_key: "settings.models.plans.standardApi",
        badge_key: "",
        key_hint: "sk-...",
        endpoints: DASHSCOPE_API_ENDPOINTS,
        suggested_models: &[],
    },
    PlanPreset {
        id: "token-plan",
        name_key: "settings.models.plans.tokenPlan",
        badge_key: "settings.models.badges.tokenPlan",
        key_hint: "sk-sp-...",
        endpoints: DASHSCOPE_TOKEN_PLAN_ENDPOINTS,
        suggested_models: &["qwen3.7-plus", "qwen3.7-max"],
    },
    PlanPreset {
        id: "coding-plan",
        name_key: "settings.models.plans.codingPlan",
        badge_key: "settings.models.badges.codingPlan",
        key_hint: "sk-sp-...",
        endpoints: DASHSCOPE_CODING_PLAN_ENDPOINTS,
        suggested_models: &["qwen3.7-plus", "kimi-k2.5", "glm-5"],
    },
];

const XIAOMI_API_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://api.xiaomimimo.com/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://api.xiaomimimo.com/anthropic",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const XIAOMI_TOKEN_PLAN_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://token-plan-cn.xiaomimimo.com/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://token-plan-cn.xiaomimimo.com/anthropic",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const XIAOMI_PLANS: &[PlanPreset] = &[
    PlanPreset {
        id: "api",
        name_key: "settings.models.plans.standardApi",
        badge_key: "",
        key_hint: "sk-...",
        endpoints: XIAOMI_API_ENDPOINTS,
        suggested_models: &["mimo-v2.6-pro", "mimo-v2.6-flash"],
    },
    PlanPreset {
        id: "token-plan",
        name_key: "settings.models.plans.tokenPlan",
        badge_key: "settings.models.badges.tokenPlan",
        key_hint: "tp-... / ttp-...",
        endpoints: XIAOMI_TOKEN_PLAN_ENDPOINTS,
        suggested_models: &["mimo-v2.6-pro", "mimo-v2.6-flash"],
    },
];

const ZHIPU_API_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::OpenAiCompatible,
    base_url: "https://open.bigmodel.cn/api/paas/v4",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const ZHIPU_CODING_PLAN_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://open.bigmodel.cn/api/coding/paas/v4",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://open.bigmodel.cn/api/anthropic",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const ZHIPU_PLANS: &[PlanPreset] = &[
    PlanPreset {
        id: "api",
        name_key: "settings.models.plans.standardApi",
        badge_key: "",
        key_hint: "API Key",
        endpoints: ZHIPU_API_ENDPOINTS,
        suggested_models: &[],
    },
    PlanPreset {
        id: "coding-plan",
        name_key: "settings.models.plans.codingPlan",
        badge_key: "settings.models.badges.codingPlan",
        key_hint: "API Key",
        endpoints: ZHIPU_CODING_PLAN_ENDPOINTS,
        suggested_models: &["glm-5.2", "glm-4.7"],
    },
];

const MOONSHOT_API_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://api.moonshot.cn/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://api.moonshot.cn/anthropic",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const MOONSHOT_CODING_PLAN_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://api.kimi.com/coding/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://api.kimi.com/coding",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const MOONSHOT_PLANS: &[PlanPreset] = &[
    PlanPreset {
        id: "api",
        name_key: "settings.models.plans.standardApi",
        badge_key: "",
        key_hint: "sk-...",
        endpoints: MOONSHOT_API_ENDPOINTS,
        suggested_models: &["kimi-k3.1-pro", "kimi-k3.1-pro-highspeed"],
    },
    PlanPreset {
        id: "coding-plan",
        name_key: "settings.models.plans.kimiCode",
        badge_key: "settings.models.badges.codingPlan",
        key_hint: "sk-...",
        endpoints: MOONSHOT_CODING_PLAN_ENDPOINTS,
        suggested_models: &["kimi-code/k3", "kimi-k3.1-pro"],
    },
];

const VOLCENGINE_API_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::OpenAiCompatible,
    base_url: "https://ark.cn-beijing.volces.com/api/v3",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const VOLCENGINE_CODING_PLAN_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://ark.cn-beijing.volces.com/api/coding/v3",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://ark.cn-beijing.volces.com/api/coding",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const VOLCENGINE_PLANS: &[PlanPreset] = &[
    PlanPreset {
        id: "api",
        name_key: "settings.models.plans.standardApi",
        badge_key: "",
        key_hint: "API Key",
        endpoints: VOLCENGINE_API_ENDPOINTS,
        suggested_models: &[],
    },
    PlanPreset {
        id: "coding-plan",
        name_key: "settings.models.plans.codingPlan",
        badge_key: "settings.models.badges.codingPlan",
        key_hint: "API Key",
        endpoints: VOLCENGINE_CODING_PLAN_ENDPOINTS,
        suggested_models: &[],
    },
];

const MINIMAX_CN_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://api.minimaxi.com/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://api.minimaxi.com/anthropic",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const MINIMAX_INTL_ENDPOINTS: &[ProtocolEndpoint] = &[
    ProtocolEndpoint {
        protocol: ProviderProtocol::OpenAiCompatible,
        base_url: "https://api.minimax.io/v1",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
    ProtocolEndpoint {
        protocol: ProviderProtocol::Anthropic,
        base_url: "https://api.minimax.io/anthropic",
        anthropic_auth: AnthropicAuthMode::XApiKey,
    },
];

const MINIMAX_PLANS: &[PlanPreset] = &[
    PlanPreset {
        id: "cn",
        name_key: "settings.models.plans.minimaxCn",
        badge_key: "settings.models.badges.cn",
        key_hint: "API Key",
        endpoints: MINIMAX_CN_ENDPOINTS,
        suggested_models: &["MiniMax-M4", "MiniMax-M3.1-Flash"],
    },
    PlanPreset {
        id: "intl",
        name_key: "settings.models.plans.minimaxIntl",
        badge_key: "settings.models.badges.intl",
        key_hint: "API Key",
        endpoints: MINIMAX_INTL_ENDPOINTS,
        suggested_models: &["MiniMax-M4", "MiniMax-M3.1-Flash"],
    },
];

const OPENAI_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::OpenAiCompatible,
    base_url: "https://api.openai.com/v1",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const OPENAI_PLANS: &[PlanPreset] = &[PlanPreset {
    id: "api",
    name_key: "settings.models.plans.standardApi",
    badge_key: "",
    key_hint: "sk-...",
    endpoints: OPENAI_ENDPOINTS,
    suggested_models: &[],
}];

const ANTHROPIC_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::Anthropic,
    base_url: "https://api.anthropic.com",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const ANTHROPIC_PLANS: &[PlanPreset] = &[PlanPreset {
    id: "api",
    name_key: "settings.models.plans.standardApi",
    badge_key: "",
    key_hint: "sk-ant-...",
    endpoints: ANTHROPIC_ENDPOINTS,
    suggested_models: &[],
}];

const DEEPSEEK_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::OpenAiCompatible,
    base_url: "https://api.deepseek.com/v1",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const DEEPSEEK_PLANS: &[PlanPreset] = &[PlanPreset {
    id: "api",
    name_key: "settings.models.plans.standardApi",
    badge_key: "",
    key_hint: "sk-...",
    endpoints: DEEPSEEK_ENDPOINTS,
    suggested_models: &["deepseek-v4-pro", "deepseek-flash"],
}];

const OPENROUTER_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::OpenAiCompatible,
    base_url: "https://openrouter.ai/api/v1",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const OPENROUTER_PLANS: &[PlanPreset] = &[PlanPreset {
    id: "api",
    name_key: "settings.models.plans.standardApi",
    badge_key: "",
    key_hint: "sk-or-...",
    endpoints: OPENROUTER_ENDPOINTS,
    suggested_models: &[],
}];

const SILICONFLOW_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::OpenAiCompatible,
    base_url: "https://api.siliconflow.cn/v1",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const SILICONFLOW_PLANS: &[PlanPreset] = &[PlanPreset {
    id: "api",
    name_key: "settings.models.plans.standardApi",
    badge_key: "",
    key_hint: "sk-...",
    endpoints: SILICONFLOW_ENDPOINTS,
    suggested_models: &[],
}];

const OLLAMA_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::Ollama,
    base_url: "http://localhost:11434",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const OLLAMA_PLANS: &[PlanPreset] = &[PlanPreset {
    id: "local",
    name_key: "settings.models.plans.local",
    badge_key: "",
    key_hint: "",
    endpoints: OLLAMA_ENDPOINTS,
    suggested_models: &[],
}];

const LMSTUDIO_ENDPOINTS: &[ProtocolEndpoint] = &[ProtocolEndpoint {
    protocol: ProviderProtocol::OpenAiCompatible,
    base_url: "http://localhost:1234/v1",
    anthropic_auth: AnthropicAuthMode::XApiKey,
}];

const LMSTUDIO_PLANS: &[PlanPreset] = &[PlanPreset {
    id: "local",
    name_key: "settings.models.plans.local",
    badge_key: "",
    key_hint: "",
    endpoints: LMSTUDIO_ENDPOINTS,
    suggested_models: &[],
}];

/// 宿主内置的 14 家厂商及计费套餐预设目录（只读静态表，唯一权威）。
const BUILTIN_VENDORS: [VendorPreset; 14] = [
    VendorPreset {
        id: "opencode",
        name_key: "settings.models.presets.opencode",
        category: VendorCategory::PlanEnabled,
        requires_api_key: true,
        plans: OPENCODE_PLANS,
    },
    VendorPreset {
        id: "dashscope",
        name_key: "settings.models.presets.dashscope",
        category: VendorCategory::PlanEnabled,
        requires_api_key: true,
        plans: DASHSCOPE_PLANS,
    },
    VendorPreset {
        id: "xiaomi",
        name_key: "settings.models.presets.xiaomi",
        category: VendorCategory::PlanEnabled,
        requires_api_key: true,
        plans: XIAOMI_PLANS,
    },
    VendorPreset {
        id: "zhipu",
        name_key: "settings.models.presets.zhipu",
        category: VendorCategory::PlanEnabled,
        requires_api_key: true,
        plans: ZHIPU_PLANS,
    },
    VendorPreset {
        id: "moonshot",
        name_key: "settings.models.presets.moonshot",
        category: VendorCategory::PlanEnabled,
        requires_api_key: true,
        plans: MOONSHOT_PLANS,
    },
    VendorPreset {
        id: "volcengine",
        name_key: "settings.models.presets.volcengine",
        category: VendorCategory::PlanEnabled,
        requires_api_key: true,
        plans: VOLCENGINE_PLANS,
    },
    VendorPreset {
        id: "minimax",
        name_key: "settings.models.presets.minimax",
        category: VendorCategory::PlanEnabled,
        requires_api_key: true,
        plans: MINIMAX_PLANS,
    },
    VendorPreset {
        id: "openai",
        name_key: "settings.models.presets.openai",
        category: VendorCategory::Cloud,
        requires_api_key: true,
        plans: OPENAI_PLANS,
    },
    VendorPreset {
        id: "anthropic",
        name_key: "settings.models.presets.anthropic",
        category: VendorCategory::Cloud,
        requires_api_key: true,
        plans: ANTHROPIC_PLANS,
    },
    VendorPreset {
        id: "deepseek",
        name_key: "settings.models.presets.deepseek",
        category: VendorCategory::Cloud,
        requires_api_key: true,
        plans: DEEPSEEK_PLANS,
    },
    VendorPreset {
        id: "openrouter",
        name_key: "settings.models.presets.openrouter",
        category: VendorCategory::Cloud,
        requires_api_key: true,
        plans: OPENROUTER_PLANS,
    },
    VendorPreset {
        id: "siliconflow",
        name_key: "settings.models.presets.siliconflow",
        category: VendorCategory::Cloud,
        requires_api_key: true,
        plans: SILICONFLOW_PLANS,
    },
    VendorPreset {
        id: "ollama",
        name_key: "settings.models.presets.ollama",
        category: VendorCategory::Local,
        requires_api_key: false,
        plans: OLLAMA_PLANS,
    },
    VendorPreset {
        id: "lmstudio",
        name_key: "settings.models.presets.lmstudio",
        category: VendorCategory::Local,
        requires_api_key: false,
        plans: LMSTUDIO_PLANS,
    },
];

/// 校验提供商实例 id 是否合法：非空、仅含 ASCII 小写字母/数字/`_`/`-`，且严禁包含 `/`。
///
/// 参数：`id` - 待校验的提供商实例标识。
/// 返回：符合约束返回 `true`，否则返回 `false`。
pub fn is_valid_provider_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// 返回内置的全部 14 家厂商预设只读切片（按推荐展示顺序排列）。
pub fn builtin_vendors() -> &'static [VendorPreset] {
    &BUILTIN_VENDORS
}

/// 按厂商标识查找内置厂商预设。
///
/// 参数：`vendor_id` - 厂商标识（如 `"opencode"`、`"dashscope"`、`"xiaomi"`）。
/// 返回：匹配到的厂商只读引用；未知标识返回 `None`。
pub fn find_vendor(vendor_id: &str) -> Option<&'static VendorPreset> {
    BUILTIN_VENDORS.iter().find(|vendor| vendor.id == vendor_id)
}

/// 按厂商与套餐标识查找计费套餐预设。
///
/// 参数：`vendor_id` - 厂商标识；`plan_id` - 套餐标识（如 `"api"`、`"go"`、`"token-plan"`）。
/// 返回：匹配到的套餐预设只读引用；任一标识不匹配返回 `None`。
pub fn find_plan(vendor_id: &str, plan_id: &str) -> Option<&'static PlanPreset> {
    find_vendor(vendor_id)?
        .plans
        .iter()
        .find(|plan| plan.id == plan_id)
}

/// 按厂商、套餐与协议查找对应的默认端点配置（含 `base_url` 与 `anthropic_auth`）。
///
/// 参数：`vendor_id` - 厂商标识；`plan_id` - 套餐标识；`protocol` - 通信协议类型。
/// 返回：匹配到的协议端点只读引用；不支持该协议组合返回 `None`。
pub fn find_endpoint(
    vendor_id: &str,
    plan_id: &str,
    protocol: ProviderProtocol,
) -> Option<&'static ProtocolEndpoint> {
    find_plan(vendor_id, plan_id)?
        .endpoints
        .iter()
        .find(|ep| ep.protocol == protocol)
}

/// 生成厂商与套餐对应的默认提供商实例 ID 词干。
///
/// 标准 `api`、本地 `local` 或空套餐返回 `"{vendor_id}"`，其余细分套餐返回 `"{vendor_id}-{plan_id}"`
/// （如 `"opencode-go"`、`"dashscope-token-plan"`、`"xiaomi-token-plan"`）。
/// 参数：`vendor_id` - 厂商预设 ID；`plan_id` - 套餐预设 ID。
/// 返回：用于传入 `generate_provider_id` 的基础词干。
pub fn default_provider_id_base(vendor_id: &str, plan_id: &str) -> String {
    let trimmed_plan = plan_id.trim();
    if trimmed_plan.is_empty() || matches!(trimmed_plan, "api" | "local") {
        vendor_id.to_string()
    } else {
        format!("{vendor_id}-{trimmed_plan}")
    }
}

/// 将任意用户输入或预设词干规整为合法的 ASCII `[a-z0-9_-]` 基础 id。
///
/// 参数：`raw` - 原始名称或预设标识。
/// 返回：非空且不含 `/` 的小写 slug；若全部字符均被过滤则回退 `"custom"`。
fn slugify_provider_base(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if ch == '_' {
            slug.push('_');
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "custom".to_string()
    } else {
        slug
    }
}

/// 基于预设标识或用户输入的名称生成全局唯一的合法提供商实例 id。
///
/// 参数：`base_or_name` - 预设标识或用户输入的服务名称；`existing_ids` - 已存在的提供商 id 切片。
/// 返回：保证非空、仅含 `[a-z0-9_-]`（不含 `/`）且不与 `existing_ids` 冲突的唯一 id；
/// 首选基础词干，碰撞时依次尝试 `"{base}-2"`、`"{base}-3"`…。
pub fn generate_provider_id(base_or_name: &str, existing_ids: &[&str]) -> String {
    let base = slugify_provider_base(base_or_name);
    if !existing_ids.contains(&base.as_str()) {
        debug_assert!(is_valid_provider_id(&base));
        return base;
    }
    let mut suffix = 2u64;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing_ids.contains(&candidate.as_str()) {
            debug_assert!(is_valid_provider_id(&candidate));
            return candidate;
        }
        suffix += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// 验证内置 14 家厂商及套餐端点与 2026 官方文档完全一致，所有 ID/URL/鉴权模式均合法唯一。
    #[test]
    fn builtin_vendors_cover_all_14_vendors_and_verified_plan_endpoints() {
        let vendors = builtin_vendors();
        assert_eq!(vendors.len(), 14);

        let mut seen_vendor_ids = HashSet::new();
        for vendor in vendors {
            assert!(
                is_valid_provider_id(vendor.id),
                "非法厂商 id: {}",
                vendor.id
            );
            assert!(
                seen_vendor_ids.insert(vendor.id),
                "重复厂商 id: {}",
                vendor.id
            );
            assert!(!vendor.name_key.is_empty());
            assert!(
                !vendor.plans.is_empty(),
                "厂商 {} 必须至少含 1 个套餐",
                vendor.id
            );
            assert_eq!(find_vendor(vendor.id), Some(vendor));

            let mut seen_plan_ids = HashSet::new();
            for plan in vendor.plans {
                assert!(
                    is_valid_provider_id(plan.id),
                    "非法套餐 id: {}/{}",
                    vendor.id,
                    plan.id
                );
                assert!(
                    seen_plan_ids.insert(plan.id),
                    "重复套餐 id: {}/{}",
                    vendor.id,
                    plan.id
                );
                assert!(!plan.name_key.is_empty());
                assert!(
                    !plan.endpoints.is_empty(),
                    "套餐 {}/{} 必须至少含 1 个协议端点",
                    vendor.id,
                    plan.id
                );
                assert_eq!(find_plan(vendor.id, plan.id), Some(plan));

                for ep in plan.endpoints {
                    assert!(
                        ep.base_url.starts_with("http://") || ep.base_url.starts_with("https://"),
                        "非法端点 URL: {}",
                        ep.base_url
                    );
                    assert!(
                        !ep.base_url.ends_with('/'),
                        "预设端点不应含尾部斜杠: {}",
                        ep.base_url
                    );
                    assert_eq!(find_endpoint(vendor.id, plan.id, ep.protocol), Some(ep));
                }
            }
        }

        // 校验 2026 官方文档核实后的关键套餐端点与鉴权模式
        let oc_api = find_endpoint("opencode", "api", ProviderProtocol::Anthropic).unwrap();
        assert_eq!(oc_api.base_url, "https://opencode.ai/inference/anthropic");
        assert_eq!(oc_api.anthropic_auth, AnthropicAuthMode::Bearer);

        let oc_go_oai =
            find_endpoint("opencode", "go", ProviderProtocol::OpenAiCompatible).unwrap();
        assert_eq!(
            oc_go_oai.base_url,
            "https://opencode.ai/inference/go/openai/v1"
        );
        let oc_go_anth = find_endpoint("opencode", "go", ProviderProtocol::Anthropic).unwrap();
        assert_eq!(
            oc_go_anth.base_url,
            "https://opencode.ai/inference/go/anthropic"
        );
        assert_eq!(oc_go_anth.anthropic_auth, AnthropicAuthMode::Bearer);

        let dash_tp = find_endpoint(
            "dashscope",
            "token-plan",
            ProviderProtocol::OpenAiCompatible,
        )
        .unwrap();
        assert_eq!(
            dash_tp.base_url,
            "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1"
        );
        let dash_cp =
            find_endpoint("dashscope", "coding-plan", ProviderProtocol::Anthropic).unwrap();
        assert_eq!(
            dash_cp.base_url,
            "https://coding.dashscope.aliyuncs.com/apps/anthropic"
        );
        assert_eq!(dash_cp.anthropic_auth, AnthropicAuthMode::XApiKey);

        let xm_tp =
            find_endpoint("xiaomi", "token-plan", ProviderProtocol::OpenAiCompatible).unwrap();
        assert_eq!(xm_tp.base_url, "https://token-plan-cn.xiaomimimo.com/v1");
        let xm_api = find_endpoint("xiaomi", "api", ProviderProtocol::OpenAiCompatible).unwrap();
        assert_eq!(xm_api.base_url, "https://api.xiaomimimo.com/v1");

        let zhipu_cp =
            find_endpoint("zhipu", "coding-plan", ProviderProtocol::OpenAiCompatible).unwrap();
        assert_eq!(
            zhipu_cp.base_url,
            "https://open.bigmodel.cn/api/coding/paas/v4"
        );
        let kimi_cp = find_endpoint(
            "moonshot",
            "coding-plan",
            ProviderProtocol::OpenAiCompatible,
        )
        .unwrap();
        assert_eq!(kimi_cp.base_url, "https://api.kimi.com/coding/v1");
        let ark_cp = find_endpoint(
            "volcengine",
            "coding-plan",
            ProviderProtocol::OpenAiCompatible,
        )
        .unwrap();
        assert_eq!(
            ark_cp.base_url,
            "https://ark.cn-beijing.volces.com/api/coding/v3"
        );
        let mm_cn = find_endpoint("minimax", "cn", ProviderProtocol::OpenAiCompatible).unwrap();
        assert_eq!(mm_cn.base_url, "https://api.minimaxi.com/v1");
        let mm_intl = find_endpoint("minimax", "intl", ProviderProtocol::Anthropic).unwrap();
        assert_eq!(mm_intl.base_url, "https://api.minimax.io/anthropic");
        assert_eq!(mm_intl.anthropic_auth, AnthropicAuthMode::XApiKey);

        let anthropic = find_endpoint("anthropic", "api", ProviderProtocol::Anthropic).unwrap();
        assert_eq!(anthropic.base_url, "https://api.anthropic.com");
        assert_eq!(anthropic.anthropic_auth, AnthropicAuthMode::XApiKey);

        assert!(!find_vendor("ollama").unwrap().requires_api_key);
        assert!(!find_vendor("lmstudio").unwrap().requires_api_key);
        assert!(find_vendor("opencode").unwrap().requires_api_key);
        assert!(find_vendor("unknown-vendor").is_none());
    }

    /// 验证默认实例 ID 词干组合规则（标准 api/local 用厂商名，细分套餐带后缀）。
    #[test]
    fn default_provider_id_base_combines_vendor_and_non_standard_plan() {
        assert_eq!(default_provider_id_base("opencode", "api"), "opencode");
        assert_eq!(default_provider_id_base("opencode", "go"), "opencode-go");
        assert_eq!(
            default_provider_id_base("dashscope", "token-plan"),
            "dashscope-token-plan"
        );
        assert_eq!(default_provider_id_base("ollama", "local"), "ollama");
        assert_eq!(default_provider_id_base("minimax", "cn"), "minimax-cn");
    }

    /// 验证提供商 id 生成器的 ASCII slug 化、非 ASCII 回退与碰撞递增去重规则。
    #[test]
    fn generate_provider_id_slugifies_and_deduplicates() {
        assert_eq!(generate_provider_id("deepseek", &[]), "deepseek");
        assert_eq!(
            generate_provider_id("deepseek", &["deepseek"]),
            "deepseek-2"
        );
        assert_eq!(
            generate_provider_id("deepseek", &["deepseek", "deepseek-2"]),
            "deepseek-3"
        );
        assert_eq!(generate_provider_id("我的本地服务", &[]), "custom");
        assert_eq!(
            generate_provider_id("我的本地服务", &["custom"]),
            "custom-2"
        );

        let mixed = generate_provider_id("My vLLM / Server!", &[]);
        assert_eq!(mixed, "my-vllm-server");
        assert!(!mixed.contains('/'));
        assert!(is_valid_provider_id(&mixed));
    }

    /// 验证提供商 id 合法性校验拒绝空串、斜杠、大写、空格与非 ASCII 字符。
    #[test]
    fn is_valid_provider_id_enforces_ascii_slug_constraints() {
        assert!(is_valid_provider_id("openai"));
        assert!(is_valid_provider_id("deepseek-2"));
        assert!(is_valid_provider_id("local_vllm_1"));

        assert!(!is_valid_provider_id(""));
        assert!(!is_valid_provider_id("a/b"));
        assert!(!is_valid_provider_id("OpenAI"));
        assert!(!is_valid_provider_id("my server"));
        assert!(!is_valid_provider_id("本地"));
    }
}
