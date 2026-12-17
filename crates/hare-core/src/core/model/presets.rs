//! 内置模型厂商预设目录与提供商实例 ID 校验/生成工具。
//!
//! 预设表由 `hare-core` 单一持有并对外公开只读查询；GPUI 视图层不得另行维护厂商地址表。

use super::settings::ProviderProtocol;

/// 内置模型厂商预设元数据（只读静态条目）。
///
/// 仅限 `core::model::presets` 定义并对外只读暴露，供配置初始化与 GPUI「添加提供商」弹窗预填使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    /// 预设稳定标识（如 `"openai"`、`"deepseek"`）；非空、仅含 ASCII `[a-z0-9_-]`，同时用作生成实例 id 的基础词干。
    pub id: &'static str,
    /// 界面展示名称的 i18n key（如 `"settings.models.presets.openai"`）。
    pub name_key: &'static str,
    /// 该厂商预设使用的通信协议类型。
    pub protocol: ProviderProtocol,
    /// 默认 API 根地址（OpenAI 兼容含版本路径，Ollama 为根地址，无尾部 `/`）。
    pub default_base_url: &'static str,
    /// 该厂商通常是否要求填写 API Key（本地服务如 LM Studio / Ollama 为 `false`）。
    pub requires_api_key: bool,
}

/// 宿主内置的 9 家常用模型厂商预设（只读静态表，唯一权威）。
const BUILTIN_PRESETS: [ProviderPreset; 9] = [
    ProviderPreset {
        id: "openai",
        name_key: "settings.models.presets.openai",
        protocol: ProviderProtocol::OpenAiCompatible,
        default_base_url: "https://api.openai.com/v1",
        requires_api_key: true,
    },
    ProviderPreset {
        id: "deepseek",
        name_key: "settings.models.presets.deepseek",
        protocol: ProviderProtocol::OpenAiCompatible,
        default_base_url: "https://api.deepseek.com/v1",
        requires_api_key: true,
    },
    ProviderPreset {
        id: "openrouter",
        name_key: "settings.models.presets.openrouter",
        protocol: ProviderProtocol::OpenAiCompatible,
        default_base_url: "https://openrouter.ai/api/v1",
        requires_api_key: true,
    },
    ProviderPreset {
        id: "siliconflow",
        name_key: "settings.models.presets.siliconflow",
        protocol: ProviderProtocol::OpenAiCompatible,
        default_base_url: "https://api.siliconflow.cn/v1",
        requires_api_key: true,
    },
    ProviderPreset {
        id: "zhipu",
        name_key: "settings.models.presets.zhipu",
        protocol: ProviderProtocol::OpenAiCompatible,
        default_base_url: "https://open.bigmodel.cn/api/paas/v4",
        requires_api_key: true,
    },
    ProviderPreset {
        id: "dashscope",
        name_key: "settings.models.presets.dashscope",
        protocol: ProviderProtocol::OpenAiCompatible,
        default_base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        requires_api_key: true,
    },
    ProviderPreset {
        id: "moonshot",
        name_key: "settings.models.presets.moonshot",
        protocol: ProviderProtocol::OpenAiCompatible,
        default_base_url: "https://api.moonshot.cn/v1",
        requires_api_key: true,
    },
    ProviderPreset {
        id: "lmstudio",
        name_key: "settings.models.presets.lmstudio",
        protocol: ProviderProtocol::OpenAiCompatible,
        default_base_url: "http://localhost:1234/v1",
        requires_api_key: false,
    },
    ProviderPreset {
        id: "ollama",
        name_key: "settings.models.presets.ollama",
        protocol: ProviderProtocol::Ollama,
        default_base_url: "http://localhost:11434",
        requires_api_key: false,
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

/// 返回内置的全部 9 个模型厂商预设只读切片。
///
/// 参数：无。
/// 返回：静态预设条目列表（按推荐展示顺序排列）。
pub fn builtin_presets() -> &'static [ProviderPreset] {
    &BUILTIN_PRESETS
}

/// 按预设标识查找内置厂商预设。
///
/// 参数：`id` - 预设标识（如 `"deepseek"`、`"ollama"`）。
/// 返回：匹配到的预设只读引用；未知预设标识返回 `None`。
pub fn find_preset(id: &str) -> Option<&'static ProviderPreset> {
    BUILTIN_PRESETS.iter().find(|preset| preset.id == id)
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

    /// 验证内置预设包含全部 9 家预期厂商、合法 URL、唯一且不含 `/` 的 ID，以及本地服务免密钥标记。
    #[test]
    fn builtin_presets_contains_all_9_expected_vendors_with_valid_urls() {
        let presets = builtin_presets();
        let expected_ids = [
            "openai",
            "deepseek",
            "openrouter",
            "siliconflow",
            "zhipu",
            "dashscope",
            "moonshot",
            "lmstudio",
            "ollama",
        ];
        assert_eq!(presets.len(), expected_ids.len());

        let actual_ids: Vec<&str> = presets.iter().map(|p| p.id).collect();
        assert_eq!(actual_ids, expected_ids);

        let unique_ids: HashSet<&str> = actual_ids.iter().copied().collect();
        assert_eq!(unique_ids.len(), expected_ids.len());

        for preset in presets {
            assert!(
                is_valid_provider_id(preset.id),
                "非法预设 id: {}",
                preset.id
            );
            assert!(!preset.id.contains('/'));
            assert!(
                preset.default_base_url.starts_with("http://")
                    || preset.default_base_url.starts_with("https://"),
                "预设 {} 地址无效: {}",
                preset.id,
                preset.default_base_url
            );
            assert!(!preset.name_key.is_empty());
            assert_eq!(find_preset(preset.id), Some(preset));
        }

        assert!(find_preset("unknown-vendor").is_none());
        assert!(!find_preset("lmstudio").unwrap().requires_api_key);
        assert!(!find_preset("ollama").unwrap().requires_api_key);
        assert!(find_preset("openai").unwrap().requires_api_key);
        assert!(find_preset("deepseek").unwrap().requires_api_key);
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
