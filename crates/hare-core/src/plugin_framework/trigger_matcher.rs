//! 声明式第一候选项触发规则预编译、安全哨兵与并发精判引擎。
//!
//! 职责：
//! 1. 在插件注册阶段将 `MatchRule` 预编译为线性时间正则（`size_limit(1 MiB)`）与归一化词表，
//!    并通过哨兵词防滥抢校验与 `Over` 最小长度钳位约束权限边界；
//! 2. 在搜索热路径零 IPC 完成进程内粗筛，仅对粗筛通过且声明 `RefineMode != None` 的插件
//!    按单插件独立超时并发调用 `Plugin::match_candidate`，收齐后输出确定性候选项集合。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use super::circuit_breaker::TriggerCircuitBreaker;
use futures_util::future::join_all;
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest, MatchRule, MatchTier,
    Plugin, PluginContext, PluginMetadata, PluginMode, RefineMode, TriggerAction,
    TriggerActionBehavior,
};
use regex::{Regex, RegexBuilder};
use tracing::{debug, warn};

/// 并发精判阶段单个插件及整批收齐的截止超时（40 毫秒，严格小于 `RemoteComponent::MATCH_CANDIDATE_TIMEOUT` = 80ms）。
pub(crate) const TRIGGER_REFINE_DEADLINE: Duration = Duration::from_millis(40);

/// 单个正则规则预编译体积上限（1 MiB），防止恶意/病态正则耗尽内存。
const REGEX_SIZE_LIMIT_BYTES: usize = 1 << 20;

/// 单个插件允许预编译的触发规则总数上限（超出截断）。
const MAX_RULES_PER_PLUGIN: usize = 16;

/// 单条 `Keyword` 触发规则允许保留的归一化关键词数量上限（超出截断）。
const MAX_KEYWORDS_PER_RULE: usize = 64;

/// 单条 `Regex` / `Over` 规则允许的最大输入字符数上限（超出钳位）。
const MAX_MATCH_RULE_LENGTH: usize = 4096;

/// 默认进入插件会话的动作 ID。
const DEFAULT_ENTER_ACTION_ID: &str = "enter_session";

/// 默认进入插件会话的动作展示 key（沿用全局通用打开词条）。
const DEFAULT_ENTER_ACTION_LABEL: &str = "common.open";

/// Tier 1 防滥抢全量哨兵词表（覆盖常见应用名、中文名、数字与短词）。
const FULL_CANARY_WORDS: [&str; 8] = [
    "a",
    "chrome",
    "wechat",
    "notepad",
    "微信",
    "visual studio code",
    "123",
    "7-zip",
];

/// `RefineMode::Required` 正则规则专用的纯 ASCII 字母单词哨兵表。
const ALPHA_CANARY_WORDS: [&str; 4] = ["a", "chrome", "wechat", "notepad"];

/// 单个插件的预编译触发规则集合。
///
/// 仅在 `hare-core` 插件框架内使用：随 `RegistryEntry` 在 `PluginRegistry` 中原子创建和销毁，
/// 供 `SessionDispatcher` / `resolve_trigger_candidates` 进行零热路径 IPC 粗筛。
#[derive(Debug, Clone)]
pub(crate) struct CompiledRuleSet {
    /// 按原始声明顺序保留的合法编译后规则列表。
    rules: Vec<CompiledRule>,
}

/// 单条经过校验、钳位与哨兵降级后的预编译触发规则。
///
/// 仅限 `trigger_matcher` 及同级框架模块读取元数据，内部匹配器不对外暴露。
#[derive(Debug, Clone)]
pub(crate) struct CompiledRule {
    /// 规则唯一标识（在同一插件内非空且唯一）。
    id: String,
    /// 静态展示标题模板（支持 `{input}` 占位符，不含占位符时原样保留以兼容 i18n key）。
    label: String,
    /// 可选静态副标题说明；`None` 表示插件未声明描述。
    description: Option<String>,
    /// 经过宿主哨兵校验与类型约束后的有效声明层级。
    declared_tier: MatchTier,
    /// 第二层精判策略（`None` / `Preview` / `Required`）。
    refine: RefineMode,
    /// 在插件原 `match_rules` 数组中的声明下标，用于同层级确定性决胜。
    declaration_index: usize,
    /// 预编译后的具体匹配策略实现。
    matcher: CompiledMatcher,
}

/// 预编译规则匹配器内部形态。
///
/// 仅限本文件 (`trigger_matcher.rs`) 内使用，由 `compile_plugin_rules` 构造并由
/// `CompiledRuleSet::first_match` 执行同步匹配。
#[derive(Debug, Clone)]
enum CompiledMatcher {
    /// 线性时间正则匹配器：按 Unicode 标量字符数检查 `[min_length, max_length]` 并对原始输入做正则匹配。
    Regex {
        /// 预编译后的 `regex::Regex` 实例（编译体积不超过 1 MiB）。
        regex: Regex,
        /// 最小 Unicode 标量字符数门槛。
        min_length: usize,
        /// 最大 Unicode 标量字符数门槛。
        max_length: usize,
    },
    /// 大小写不敏感精确关键词匹配器：对 `raw_query.trim()` 做小写精确比对。
    Keyword {
        /// 经 `trim().to_lowercase()` 归一化且已剔除空白项的关键词集合（非空，上限 64 词，`O(1)` 查找）。
        normalized_keywords: HashSet<String>,
    },
    /// 泛文本兜底匹配器：按字符数检查 `[min_length, max_length]` 并应用可选排除正则。
    Over {
        /// 最小字符数门槛（宿主强制钳位 `>= 2`）。
        min_length: usize,
        /// 最大字符数门槛。
        max_length: usize,
        /// 可选排除正则；`None` 表示无排除条件，命中时跳过本 `Over` 规则。
        exclude: Option<Regex>,
    },
}

/// 传入 `resolve_trigger_candidates` 的单个已启用插件输入条目。
///
/// 由 `SessionDispatcher` 从 `PluginRegistry::get_all_for_trigger()` 过滤组装后传入。
#[derive(Clone)]
pub(crate) struct TriggerMatchInput {
    /// 插件实例引用（用于在 `refine != None` 时调用 `match_candidate`）。
    pub plugin: Arc<dyn Plugin>,
    /// 插件级静态元数据（提供 `id`/`name`/`mode`/`priority`/`icon` 等信息）。
    pub metadata: Arc<PluginMetadata>,
    /// 与插件同步预编译好的规则集合。
    pub compiled_rules: Arc<CompiledRuleSet>,
}

/// 经粗筛与可选精判收齐后的动态第一候选项。
///
/// 由 `resolve_trigger_candidates` 产出，供 `intent_arbiter` 裁决及 `session_dispatcher`
/// 投影为 `ListItem` 与确认路由表。
#[derive(Debug, Clone)]
pub struct ResolvedTriggerCandidate {
    /// 所属插件唯一 ID。
    pub plugin_id: String,
    /// 所属插件展示名（或 i18n key）。
    pub plugin_name: String,
    /// 所属插件交互形态（`Inline` 两阶段胶囊锁入 / `Panel` 带载唤醒）。
    pub plugin_mode: PluginMode,
    /// 插件清单声明的基础优先级（数值越小优先级越高）。
    pub plugin_priority: u32,
    /// 胜出的 `MatchRule` 唯一 ID。
    pub rule_id: String,
    /// 经过哨兵降级与只降不升 `tier_override` 钳位后的有效置信层级。
    pub effective_tier: MatchTier,
    /// 最终候选主标题（已完成静态 `{input}` 替换或采用精判覆盖值）。
    pub title: String,
    /// 最终候选副标题（无描述时为空串）。
    pub subtitle: String,
    /// 最终候选图标（精判覆盖或复用插件元数据图标）。
    pub icon: IconRequest,
    /// 候选可执行动作列表（非空；缺省补全默认 `EnterSession` 动作）。
    pub actions: Vec<TriggerAction>,
}

/// 待发起异步精判的中间条目快照。
///
/// 仅限本文件 (`trigger_matcher.rs`) 内使用，避免跨越 `.await` 借用 `CompiledRuleSet`。
struct PendingRefineItem {
    /// 插件实例引用。
    plugin: Arc<dyn Plugin>,
    /// 插件元数据引用。
    metadata: Arc<PluginMetadata>,
    /// 胜出规则 ID。
    rule_id: String,
    /// 胜出规则静态标题模板。
    label: String,
    /// 胜出规则静态副标题；`None` 表示未提供描述。
    description: Option<String>,
    /// 经过哨兵校验后的声明层级。
    declared_tier: MatchTier,
    /// 精判策略（仅 `Preview` 或 `Required`）。
    refine: RefineMode,
}

impl CompiledRule {
    /// 返回规则唯一标识。
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// 返回规则静态展示标题模板。
    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    /// 返回规则可选静态描述；`None` 表示未提供描述。
    pub(crate) fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// 返回经过宿主哨兵校验后的有效声明层级。
    pub(crate) fn declared_tier(&self) -> MatchTier {
        self.declared_tier
    }

    /// 返回第二层精判策略。
    pub(crate) fn refine(&self) -> RefineMode {
        self.refine
    }
}

impl CompiledRuleSet {
    /// 判断规则集合是否为空（无任何合法编译规则）。
    pub(crate) fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 返回合法编译规则数量。
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.rules.len()
    }

    /// 按声明顺序返回全部已编译规则切片。
    #[cfg(test)]
    pub(crate) fn rules(&self) -> &[CompiledRule] {
        &self.rules
    }

    /// 对用户原始输入执行零 IPC 进程内粗筛，返回唯一胜出规则。
    ///
    /// 约束：
    /// - `raw_query.trim().is_empty()` 恒返回 `None`；
    /// - 下界 `min_length` 按 `raw_query.trim().chars().count()` 校验，上界 `max_length` 按 `raw_query.chars().count()` 校验（限制超长输入扫描成本）；
    /// - 同一插件多条规则同时命中时，按 `(declared_tier ASC, declaration_index ASC)` 选唯一胜出者。
    pub(crate) fn first_match(&self, raw_query: &str) -> Option<&CompiledRule> {
        let trimmed = raw_query.trim();
        if trimmed.is_empty() || self.rules.is_empty() {
            return None;
        }

        let char_len = raw_query.chars().count();
        let trimmed_char_len = trimmed.chars().count();
        let mut trimmed_lower: Option<String> = None;
        let mut best: Option<&CompiledRule> = None;

        for rule in &self.rules {
            let matched = match &rule.matcher {
                CompiledMatcher::Regex {
                    regex,
                    min_length,
                    max_length,
                } => {
                    trimmed_char_len >= *min_length
                        && char_len <= *max_length
                        && regex.is_match(raw_query)
                }
                CompiledMatcher::Keyword {
                    normalized_keywords,
                } => {
                    let query_lower = trimmed_lower.get_or_insert_with(|| trimmed.to_lowercase());
                    normalized_keywords.contains(query_lower.as_str())
                }
                CompiledMatcher::Over {
                    min_length,
                    max_length,
                    exclude,
                } => {
                    trimmed_char_len >= *min_length
                        && char_len <= *max_length
                        && !exclude.as_ref().is_some_and(|re| re.is_match(raw_query))
                }
            };

            if matched {
                let is_better = match best {
                    None => true,
                    Some(prev) => {
                        (rule.declared_tier, rule.declaration_index)
                            < (prev.declared_tier, prev.declaration_index)
                    }
                };
                if is_better {
                    best = Some(rule);
                }
            }
        }

        best
    }
}

/// 从 `MatchRule` 变体中提取规则 `id`。
fn match_rule_id(rule: &MatchRule) -> &str {
    match rule {
        MatchRule::Regex { id, .. }
        | MatchRule::Keyword { id, .. }
        | MatchRule::Over { id, .. } => id,
    }
}

/// 编译单个正则字符串并施加 1 MiB 体积限制。
fn compile_bounded_regex(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .build()
}

/// 对未标记 `ambiguous` 的 `MatchRule::Regex` 执行哨兵词防滥抢校验，必要时自动降级。
fn evaluate_regex_canary_tier(
    plugin_id: &str,
    rule_id: &str,
    regex: &Regex,
    ambiguous: bool,
    refine: RefineMode,
) -> MatchTier {
    if ambiguous {
        return MatchTier::Ambiguous;
    }

    if refine != RefineMode::Required {
        let hits = FULL_CANARY_WORDS
            .iter()
            .filter(|word| regex.is_match(word))
            .count();
        if hits >= 3 {
            warn!(
                plugin_id,
                rule_id,
                canary_hits = hits,
                "Regex 触发规则命中 >= 3 个哨兵词，已自动降级为 Fallback"
            );
            return MatchTier::Fallback;
        }
        if hits >= 1 {
            warn!(
                plugin_id,
                rule_id,
                canary_hits = hits,
                "Regex 触发规则命中哨兵词，已自动降级为 Ambiguous"
            );
            return MatchTier::Ambiguous;
        }
        return MatchTier::Strict;
    }

    let alpha_hits = ALPHA_CANARY_WORDS
        .iter()
        .filter(|word| regex.is_match(word))
        .count();
    if alpha_hits >= 1 {
        warn!(
            plugin_id,
            rule_id,
            alpha_canary_hits = alpha_hits,
            "Required 精判 Regex 规则命中纯字母单词哨兵，已自动降级为 Ambiguous"
        );
        return MatchTier::Ambiguous;
    }

    MatchTier::Strict
}

/// 预编译插件声明的触发规则列表。
///
/// 校验并过滤非法或重复条目（空 `id`、重复 `id`、非法或超 1 MiB 正则、空关键词词表），
/// 强制将 `Over.min_length` 钳位为 `>= 2`，并对声称 `Strict` 的正则执行哨兵词降级。
/// 单条规则失效仅记 `warn!` 跳过，不影响同插件其余合法规则。
pub(crate) fn compile_plugin_rules(plugin_id: &str, rules: &[MatchRule]) -> CompiledRuleSet {
    let cap = rules.len().min(MAX_RULES_PER_PLUGIN);
    let mut compiled = Vec::with_capacity(cap);
    let mut seen_ids = HashSet::with_capacity(cap);

    for (declaration_index, rule) in rules.iter().enumerate() {
        if compiled.len() >= MAX_RULES_PER_PLUGIN {
            warn!(
                plugin_id,
                declared_count = rules.len(),
                max_rules = MAX_RULES_PER_PLUGIN,
                "插件触发规则数量超过上限，已截断保留前 {} 条有效规则",
                MAX_RULES_PER_PLUGIN
            );
            break;
        }
        let id = match_rule_id(rule);
        if id.trim().is_empty() {
            warn!(
                plugin_id,
                declaration_index, "声明式触发规则 id 为空，已跳过"
            );
            continue;
        }
        if !seen_ids.insert(id.to_string()) {
            warn!(
                plugin_id,
                rule_id = id,
                declaration_index,
                "同一插件内存在重复触发规则 id，已跳过后续定义"
            );
            continue;
        }

        match rule {
            MatchRule::Regex {
                id,
                label,
                description,
                pattern,
                ambiguous,
                min_length,
                max_length,
                refine,
            } => {
                let regex = match compile_bounded_regex(pattern) {
                    Ok(re) => re,
                    Err(err) => {
                        warn!(
                            plugin_id,
                            rule_id = id.as_str(),
                            error = %err,
                            "Regex 触发规则编译失败或超过 1 MiB 限制，已跳过"
                        );
                        continue;
                    }
                };
                let clamped_max = (*max_length).min(MAX_MATCH_RULE_LENGTH);
                if *max_length > MAX_MATCH_RULE_LENGTH {
                    warn!(
                        plugin_id,
                        rule_id = id.as_str(),
                        declared_max = *max_length,
                        clamped_max,
                        "Regex 触发规则 max_length 超过上限，已钳位为 {}",
                        MAX_MATCH_RULE_LENGTH
                    );
                }
                let declared_tier =
                    evaluate_regex_canary_tier(plugin_id, id, &regex, *ambiguous, *refine);
                compiled.push(CompiledRule {
                    id: id.clone(),
                    label: label.clone(),
                    description: description.clone(),
                    declared_tier,
                    refine: *refine,
                    declaration_index,
                    matcher: CompiledMatcher::Regex {
                        regex,
                        min_length: *min_length,
                        max_length: clamped_max,
                    },
                });
            }
            MatchRule::Keyword {
                id,
                label,
                description,
                keywords,
                refine,
            } => {
                let mut normalized_keywords =
                    HashSet::with_capacity(keywords.len().min(MAX_KEYWORDS_PER_RULE));
                for kw in keywords {
                    let norm = kw.trim().to_lowercase();
                    if norm.is_empty() || normalized_keywords.contains(&norm) {
                        continue;
                    }
                    if normalized_keywords.len() >= MAX_KEYWORDS_PER_RULE {
                        warn!(
                            plugin_id,
                            rule_id = id.as_str(),
                            declared_keywords = keywords.len(),
                            max_keywords = MAX_KEYWORDS_PER_RULE,
                            "Keyword 触发规则词表数量超过上限，已截断保留前 {} 个关键词",
                            MAX_KEYWORDS_PER_RULE
                        );
                        break;
                    }
                    normalized_keywords.insert(norm);
                }
                if normalized_keywords.is_empty() {
                    warn!(
                        plugin_id,
                        rule_id = id.as_str(),
                        "Keyword 触发规则未包含任何非空关键词，已跳过"
                    );
                    continue;
                }
                compiled.push(CompiledRule {
                    id: id.clone(),
                    label: label.clone(),
                    description: description.clone(),
                    declared_tier: MatchTier::Ambiguous,
                    refine: *refine,
                    declaration_index,
                    matcher: CompiledMatcher::Keyword {
                        normalized_keywords,
                    },
                });
            }
            MatchRule::Over {
                id,
                label,
                description,
                min_length,
                max_length,
                exclude,
                refine,
            } => {
                let clamped_min = (*min_length).max(2);
                if *min_length < 2 {
                    warn!(
                        plugin_id,
                        rule_id = id.as_str(),
                        declared_min = *min_length,
                        clamped_min,
                        "Over 触发规则 min_length 小于 2，已强制钳位为 2"
                    );
                }
                let clamped_max = (*max_length).min(MAX_MATCH_RULE_LENGTH);
                if *max_length > MAX_MATCH_RULE_LENGTH {
                    warn!(
                        plugin_id,
                        rule_id = id.as_str(),
                        declared_max = *max_length,
                        clamped_max,
                        "Over 触发规则 max_length 超过上限，已钳位为 {}",
                        MAX_MATCH_RULE_LENGTH
                    );
                }
                let exclude_regex = match exclude {
                    Some(pattern) => match compile_bounded_regex(pattern) {
                        Ok(re) => Some(re),
                        Err(err) => {
                            warn!(
                                plugin_id,
                                rule_id = id.as_str(),
                                error = %err,
                                "Over 规则 exclude 正则编译失败或超过 1 MiB 限制，已跳过"
                            );
                            continue;
                        }
                    },
                    None => None,
                };
                compiled.push(CompiledRule {
                    id: id.clone(),
                    label: label.clone(),
                    description: description.clone(),
                    declared_tier: MatchTier::Fallback,
                    refine: *refine,
                    declaration_index,
                    matcher: CompiledMatcher::Over {
                        min_length: clamped_min,
                        max_length: clamped_max,
                        exclude: exclude_regex,
                    },
                });
            }
        }
    }

    CompiledRuleSet { rules: compiled }
}

/// 构造静态候选标题：仅当存在 `{input}` 占位符时替换为 `trimmed_query`，否则保留原文（保护 i18n key）。
fn format_static_title(label: &str, trimmed_query: &str) -> String {
    if label.contains("{input}") {
        label.replace("{input}", trimmed_query)
    } else {
        label.to_string()
    }
}

/// 将插件元数据中的可选图标转换为统一的 `IconRequest::Data`。
fn default_icon(metadata: &PluginMetadata) -> IconRequest {
    IconRequest::Data(metadata.icon.clone().unwrap_or_default())
}

/// 构造默认「进入插件会话」触发动作（用于 `RefineMode::None`、降级静态候选与空动作列表补全）。
fn default_enter_session_action() -> TriggerAction {
    TriggerAction {
        id: DEFAULT_ENTER_ACTION_ID.to_string(),
        label: DEFAULT_ENTER_ACTION_LABEL.to_string(),
        icon: None,
        is_default: true,
        shortcut_key: String::new(),
        behavior: TriggerActionBehavior::EnterSession {
            initial_query: None,
            auto_confirm: true,
        },
    }
}

/// 由静态规则声明直接构造 `ResolvedTriggerCandidate`。
fn build_static_candidate(
    metadata: &PluginMetadata,
    rule_id: String,
    declared_tier: MatchTier,
    label: &str,
    description: Option<&str>,
    trimmed_query: &str,
) -> ResolvedTriggerCandidate {
    ResolvedTriggerCandidate {
        plugin_id: metadata.id.clone(),
        plugin_name: metadata.name.clone(),
        plugin_mode: metadata.mode,
        plugin_priority: metadata.priority,
        rule_id,
        effective_tier: declared_tier,
        title: format_static_title(label, trimmed_query),
        subtitle: description.unwrap_or_default().to_string(),
        icon: default_icon(metadata),
        actions: vec![default_enter_session_action()],
    }
}

/// 将精判成功返回的 `CandidateMatchPreview` 合成 `ResolvedTriggerCandidate`，强制 `tier_override` 只降不升。
fn build_preview_candidate(
    metadata: &PluginMetadata,
    rule_id: String,
    declared_tier: MatchTier,
    preview: CandidateMatchPreview,
) -> ResolvedTriggerCandidate {
    let effective_tier = match preview.tier_override {
        Some(override_tier) => {
            if override_tier < declared_tier {
                debug!(
                    plugin_id = metadata.id.as_str(),
                    rule_id = rule_id.as_str(),
                    ?declared_tier,
                    ?override_tier,
                    "插件精判尝试越权提升置信层级，宿主已钳位维持原层级"
                );
            }
            declared_tier.max(override_tier)
        }
        None => declared_tier,
    };

    let actions = if preview.actions.is_empty() {
        vec![default_enter_session_action()]
    } else {
        preview.actions
    };

    ResolvedTriggerCandidate {
        plugin_id: metadata.id.clone(),
        plugin_name: metadata.name.clone(),
        plugin_mode: metadata.mode,
        plugin_priority: metadata.priority,
        rule_id,
        effective_tier,
        title: preview.title,
        subtitle: preview.subtitle,
        icon: preview.icon.unwrap_or_else(|| default_icon(metadata)),
        actions,
    }
}

/// 对候选插件集合执行「进程内粗筛 + 按需并发精判收齐」，产出本次查询的动态第一候选项。
///
/// 并发策略：
/// - `raw_query.trim().is_empty()` 直接返回空列表；
/// - `RefineMode::None` 在粗筛后直接同步生成静态候选，零 async/IPC 开销；
/// - `RefineMode::Preview` / `Required` 为每个插件的 `match_candidate` 单独包裹
///   `tokio::time::timeout(deadline, ...)` 并通过 `join_all` 并发执行，确保慢插件超时不会丢弃已完成插件结果。
pub(crate) async fn resolve_trigger_candidates(
    entries: Vec<TriggerMatchInput>,
    ctx: &PluginContext,
    raw_query: &str,
    is_paste: bool,
    deadline: Duration,
    circuit_breaker: &TriggerCircuitBreaker,
) -> Vec<ResolvedTriggerCandidate> {
    let trimmed_query = raw_query.trim();
    if trimmed_query.is_empty() || entries.is_empty() {
        return Vec::new();
    }

    let mut resolved = Vec::new();
    let mut refine_pending = Vec::new();

    for entry in entries {
        let Some(rule) = entry.compiled_rules.first_match(raw_query) else {
            continue;
        };
        if rule.refine() == RefineMode::None {
            resolved.push(build_static_candidate(
                &entry.metadata,
                rule.id().to_string(),
                rule.declared_tier(),
                rule.label(),
                rule.description(),
                trimmed_query,
            ));
        } else if circuit_breaker.is_open(&entry.metadata.id) {
            debug!(
                plugin_id = entry.metadata.id.as_str(),
                rule_id = rule.id(),
                refine = ?rule.refine(),
                "插件精判处于熔断冷却期，跳过 RPC"
            );
            if rule.refine() == RefineMode::Preview {
                resolved.push(build_static_candidate(
                    &entry.metadata,
                    rule.id().to_string(),
                    rule.declared_tier(),
                    rule.label(),
                    rule.description(),
                    trimmed_query,
                ));
            }
        } else {
            refine_pending.push(PendingRefineItem {
                plugin: entry.plugin,
                metadata: entry.metadata,
                rule_id: rule.id().to_string(),
                label: rule.label().to_string(),
                description: rule.description().map(str::to_string),
                declared_tier: rule.declared_tier(),
                refine: rule.refine(),
            });
        }
    }

    if !refine_pending.is_empty() {
        let raw_query_owned = raw_query.to_string();
        let pending_futures = refine_pending.into_iter().map(|item| {
            let mut plugin_ctx = ctx.clone();
            plugin_ctx.with_plugin_id(item.metadata.id.clone());
            let req = CandidateMatchRequest {
                rule_id: item.rule_id.clone(),
                raw_query: raw_query_owned.clone(),
                is_paste,
            };
            async move {
                let (outcome, timed_out) = match tokio::time::timeout(
                    deadline,
                    item.plugin.match_candidate(&plugin_ctx, &req),
                )
                .await
                {
                    Ok(outcome) => (outcome, false),
                    Err(_) => {
                        warn!(
                            plugin_id = item.metadata.id.as_str(),
                            rule_id = item.rule_id.as_str(),
                            deadline_ms = deadline.as_millis() as u64,
                            "插件第一候选项精判超时，按 Unavailable 处理"
                        );
                        (CandidateMatchOutcome::Unavailable, true)
                    }
                };
                (item, outcome, timed_out)
            }
        });

        let outcomes = join_all(pending_futures).await;
        for (item, outcome, timed_out) in outcomes {
            if timed_out {
                circuit_breaker.record_timeout(&item.metadata.id);
            } else {
                circuit_breaker.record_success(&item.metadata.id);
            }
            match outcome {
                CandidateMatchOutcome::Matched(preview) => {
                    resolved.push(build_preview_candidate(
                        &item.metadata,
                        item.rule_id,
                        item.declared_tier,
                        preview,
                    ));
                }
                CandidateMatchOutcome::Rejected => {}
                CandidateMatchOutcome::Unavailable => {
                    if item.refine == RefineMode::Preview {
                        resolved.push(build_static_candidate(
                            &item.metadata,
                            item.rule_id,
                            item.declared_tier,
                            &item.label,
                            item.description.as_deref(),
                            trimmed_query,
                        ));
                    }
                }
            }
        }
    }

    resolved.sort_by(|a, b| {
        a.effective_tier
            .cmp(&b.effective_tier)
            .then_with(|| a.plugin_priority.cmp(&b.plugin_priority))
            .then_with(|| a.plugin_id.cmp(&b.plugin_id))
    });

    resolved
}

#[cfg(test)]
mod tests {
    use super::super::circuit_breaker::TriggerCircuitBreaker;
    use super::{
        TRIGGER_REFINE_DEADLINE, TriggerMatchInput, compile_plugin_rules,
        resolve_trigger_candidates,
    };
    use async_trait::async_trait;
    use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
    use hare_plugin_api::host::PluginHandle;
    use hare_plugin_api::services::IconRequest;
    use hare_plugin_api::{
        CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest, MatchRule, MatchTier,
        Plugin, PluginContext, PluginError, PluginKind, PluginMetadata, PluginMode, Query,
        QueryResponse, RefineMode, TriggerAction, TriggerActionBehavior,
    };
    use std::sync::Arc;
    use std::time::Duration;

    /// 测试用精判行为桩：用于模拟静态声明、精判预览、主动否决、不可用与慢超时场景。
    ///
    /// 仅限 `trigger_matcher.rs` 单元测试使用。
    enum StubRefineBehavior {
        /// 直接返回预设的精判三态结果。
        Immediate(CandidateMatchOutcome),
        /// 休眠指定时长后再返回预设结果，用于验证 60ms 超时预算与慢插件隔离。
        Delayed(Duration, CandidateMatchOutcome),
    }

    /// 声明式触发测试插件桩。
    ///
    /// 仅限 `trigger_matcher.rs` 单元测试使用。
    struct MatcherStubPlugin {
        /// 组件基础元数据。
        core: ComponentCore,
        /// 精判响应策略。
        behavior: StubRefineBehavior,
    }

    impl MatcherStubPlugin {
        /// 构造测试插件桩及其元数据。
        fn build_pair(
            id: &str,
            mode: PluginMode,
            priority: u32,
            icon: Option<&str>,
            match_rules: Vec<MatchRule>,
            behavior: StubRefineBehavior,
        ) -> (Arc<dyn Plugin>, Arc<PluginMetadata>) {
            let plugin: Arc<dyn Plugin> = Arc::new(Self {
                core: ComponentCore::new(
                    id.to_string(),
                    format!("Stub {id}"),
                    "trigger matcher test stub".to_string(),
                    ComponentType::Plugin,
                    priority,
                ),
                behavior,
            });
            let metadata = Arc::new(PluginMetadata {
                id: id.to_string(),
                name: format!("Stub {id}"),
                version: "0.1.0".to_string(),
                description: "test".to_string(),
                author: "test".to_string(),
                trigger_keywords: Vec::new(),
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority,
                kind: PluginKind::ThirdParty,
                hotkey: None,
                icon: icon.map(str::to_string),
                mode,
                match_rules,
            });
            (plugin, metadata)
        }
    }

    #[async_trait]
    impl Configurable for MatcherStubPlugin {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for MatcherStubPlugin {
        async fn init(
            &self,
            _ctx: &PluginContext,
            _handle: Option<Arc<PluginHandle>>,
        ) -> Result<(), PluginError> {
            Ok(())
        }

        async fn query(
            &self,
            _ctx: &PluginContext,
            _query: &Query,
        ) -> Result<QueryResponse, PluginError> {
            Ok(QueryResponse::Empty)
        }

        async fn execute_action(
            &self,
            _ctx: &PluginContext,
            _action_id: &str,
            _payload: serde_json::Value,
        ) -> Result<(), PluginError> {
            Ok(())
        }

        async fn match_candidate(
            &self,
            _ctx: &PluginContext,
            _req: &CandidateMatchRequest,
        ) -> CandidateMatchOutcome {
            match &self.behavior {
                StubRefineBehavior::Immediate(outcome) => outcome.clone(),
                StubRefineBehavior::Delayed(delay, outcome) => {
                    tokio::time::sleep(*delay).await;
                    outcome.clone()
                }
            }
        }
    }

    #[test]
    fn invalid_and_oversized_regex_rules_are_skipped_without_panicking() {
        let oversized_pattern = format!("a{{{}}}", 100_000);
        let rules = vec![
            MatchRule::Regex {
                id: "invalid".to_string(),
                label: "Invalid".to_string(),
                description: None,
                pattern: "[unclosed".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            },
            MatchRule::Regex {
                id: "oversized".to_string(),
                label: "Oversized".to_string(),
                description: None,
                pattern: oversized_pattern,
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            },
            MatchRule::Regex {
                id: "  ".to_string(),
                label: "Empty ID".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            },
            MatchRule::Keyword {
                id: "empty-kw".to_string(),
                label: "Empty KW".to_string(),
                description: None,
                keywords: vec!["".to_string(), "   ".to_string()],
                refine: RefineMode::None,
            },
            MatchRule::Over {
                id: "bad-exclude".to_string(),
                label: "Bad Exclude".to_string(),
                description: None,
                min_length: 2,
                max_length: 2048,
                exclude: Some("[unclosed".to_string()),
                refine: RefineMode::None,
            },
            MatchRule::Regex {
                id: "dup".to_string(),
                label: "First Valid".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            },
            MatchRule::Regex {
                id: "dup".to_string(),
                label: "Duplicate Should Skip".to_string(),
                description: None,
                pattern: r"^ftp://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            },
        ];

        let compiled = compile_plugin_rules("test.bad", &rules);
        assert!(!compiled.is_empty());
        assert_eq!(compiled.len(), 1);
        assert!(compile_plugin_rules("test.empty", &[]).is_empty());
        let matched = compiled
            .first_match("https://example.com")
            .expect("valid rule should be preserved");
        assert_eq!(matched.id(), "dup");
        assert_eq!(matched.label(), "First Valid");
        assert!(compiled.first_match("ftp://example.com").is_none());
    }

    #[test]
    fn canary_guard_demotes_broad_strict_regex_rules() {
        let rules = vec![
            MatchRule::Regex {
                id: "broad".to_string(),
                label: "Broad".to_string(),
                description: None,
                pattern: ".+".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            },
            MatchRule::Regex {
                id: "single-canary".to_string(),
                label: "Single Canary".to_string(),
                description: None,
                pattern: "^chrome$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            },
            MatchRule::Regex {
                id: "strict-url".to_string(),
                label: "Strict URL".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            },
            MatchRule::Regex {
                id: "alpha-required".to_string(),
                label: "Alpha Required".to_string(),
                description: None,
                pattern: "^[a-z]+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::Required,
            },
            MatchRule::Regex {
                id: "explicit-ambiguous".to_string(),
                label: "Explicit Ambiguous".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: true,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            },
        ];

        let compiled = compile_plugin_rules("test.canary", &rules);
        assert_eq!(compiled.len(), 5);

        let tiers: Vec<(&str, MatchTier)> = compiled
            .rules()
            .iter()
            .map(|r| (r.id(), r.declared_tier()))
            .collect();
        assert_eq!(
            tiers,
            vec![
                ("broad", MatchTier::Fallback),
                ("single-canary", MatchTier::Ambiguous),
                ("strict-url", MatchTier::Strict),
                ("alpha-required", MatchTier::Ambiguous),
                ("explicit-ambiguous", MatchTier::Ambiguous),
            ]
        );
    }

    #[test]
    fn unicode_char_length_whitespace_and_oversized_paste_bounds() {
        let over_only = compile_plugin_rules(
            "test.over",
            &[MatchRule::Over {
                id: "over".to_string(),
                label: "Translate {input}".to_string(),
                description: None,
                min_length: 1, // 宿主必须钳位为 >= 2
                max_length: 2048,
                exclude: Some(r"^\d+$".to_string()),
                refine: RefineMode::None,
            }],
        );
        let url_regex = compile_plugin_rules(
            "test.url",
            &[MatchRule::Regex {
                id: "url".to_string(),
                label: "Open URL".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::None,
            }],
        );
        let kw_rule = compile_plugin_rules(
            "test.kw",
            &[MatchRule::Keyword {
                id: "kw".to_string(),
                label: "Keyword".to_string(),
                description: None,
                keywords: vec!["".to_string(), "  ".to_string(), "calc".to_string()],
                refine: RefineMode::None,
            }],
        );
        assert_eq!(
            kw_rule.first_match("  CALC  ").map(|r| r.declared_tier()),
            Some(MatchTier::Ambiguous)
        );

        // 单中文字符 "你"（3 字节 / 1 字符）不得绕过 min_length >= 2 钳位
        assert!(over_only.first_match("你").is_none());
        // 带首尾空白的单字符 " a " 同样不得绕过 Over 的 min_length >= 2 钳位
        assert!(over_only.first_match(" a ").is_none());
        // 双中文字符 "你好"（2 字符）触发
        assert_eq!(over_only.first_match("你好").map(|r| r.id()), Some("over"));
        // exclude 命中时跳过 Over
        assert!(over_only.first_match("12345").is_none());

        // 纯空白串永不触发任何规则
        for blank in ["", "   ", "\t\r\n", " \n \t "] {
            assert!(over_only.first_match(blank).is_none());
            assert!(url_regex.first_match(blank).is_none());
            assert!(kw_rule.first_match(blank).is_none());
        }

        // 超 max_length（2049 个中文字符）或含 \r\n 的多行文本安全跳过且不 panic
        let oversized_zh = "你".repeat(2049);
        assert!(over_only.first_match(&oversized_zh).is_none());

        let oversized_multiline = format!("你好\r\n{}", "你".repeat(2045));
        assert!(over_only.first_match(&oversized_multiline).is_none());

        assert!(
            url_regex
                .first_match("https://example.com\r\nsecond line")
                .is_none()
        );
        assert_eq!(
            over_only
                .first_match("你好\r\n世界")
                .map(|r| r.declared_tier()),
            Some(MatchTier::Fallback)
        );
    }

    #[tokio::test]
    async fn refine_modes_handle_matched_rejected_unavailable_and_tier_override() {
        let ctx = PluginContext::new("trace-refine");

        let (p_preview_timeout, m_preview_timeout) = MatcherStubPlugin::build_pair(
            "p.preview.timeout",
            PluginMode::Inline,
            10,
            Some("data:image/png;base64,AAA"),
            vec![MatchRule::Regex {
                id: "r1".to_string(),
                label: "Lookup {input}".to_string(),
                description: Some("Static desc".to_string()),
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::Preview,
            }],
            StubRefineBehavior::Delayed(
                Duration::from_millis(120),
                CandidateMatchOutcome::Rejected,
            ),
        );

        let (p_preview_unavail, m_preview_unavail) = MatcherStubPlugin::build_pair(
            "p.preview.unavail",
            PluginMode::Inline,
            15,
            None,
            vec![MatchRule::Regex {
                id: "r1u".to_string(),
                label: "Preview Unavail".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::Preview,
            }],
            StubRefineBehavior::Immediate(CandidateMatchOutcome::Unavailable),
        );

        let (p_preview_rejected, m_preview_rejected) = MatcherStubPlugin::build_pair(
            "p.preview.rejected",
            PluginMode::Inline,
            20,
            None,
            vec![MatchRule::Regex {
                id: "r2".to_string(),
                label: "Preview Rejected".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::Preview,
            }],
            StubRefineBehavior::Immediate(CandidateMatchOutcome::Rejected),
        );

        let (p_required_unavail, m_required_unavail) = MatcherStubPlugin::build_pair(
            "p.required.unavail",
            PluginMode::Inline,
            30,
            None,
            vec![MatchRule::Regex {
                id: "r3".to_string(),
                label: "Required Unavailable".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::Required,
            }],
            StubRefineBehavior::Immediate(CandidateMatchOutcome::Unavailable),
        );

        let (p_required_timeout, m_required_timeout) = MatcherStubPlugin::build_pair(
            "p.required.timeout",
            PluginMode::Inline,
            35,
            None,
            vec![MatchRule::Regex {
                id: "r3t".to_string(),
                label: "Required Timeout".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::Required,
            }],
            StubRefineBehavior::Delayed(
                Duration::from_millis(120),
                CandidateMatchOutcome::Matched(CandidateMatchPreview {
                    title: "Too late".to_string(),
                    subtitle: String::new(),
                    icon: None,
                    tier_override: None,
                    actions: Vec::new(),
                }),
            ),
        );

        let (p_strict_downgrade, m_strict_downgrade) = MatcherStubPlugin::build_pair(
            "p.strict.downgrade",
            PluginMode::Panel,
            40,
            None,
            vec![MatchRule::Regex {
                id: "r4".to_string(),
                label: "Downgrade".to_string(),
                description: None,
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine: RefineMode::Required,
            }],
            StubRefineBehavior::Immediate(CandidateMatchOutcome::Matched(CandidateMatchPreview {
                title: "Bare-ish".to_string(),
                subtitle: "demoted".to_string(),
                icon: None,
                tier_override: Some(MatchTier::Ambiguous),
                actions: vec![TriggerAction {
                    id: "open".to_string(),
                    label: "Open".to_string(),
                    icon: None,
                    is_default: true,
                    shortcut_key: String::new(),
                    behavior: TriggerActionBehavior::Direct { hide_window: true },
                }],
            })),
        );

        let (p_fallback_no_upgrade, m_fallback_no_upgrade) = MatcherStubPlugin::build_pair(
            "p.fallback.clamp",
            PluginMode::Inline,
            50,
            None,
            vec![MatchRule::Over {
                id: "r5".to_string(),
                label: "Fallback".to_string(),
                description: None,
                min_length: 2,
                max_length: 2048,
                exclude: None,
                refine: RefineMode::Required,
            }],
            StubRefineBehavior::Immediate(CandidateMatchOutcome::Matched(CandidateMatchPreview {
                title: "Tried upgrade".to_string(),
                subtitle: String::new(),
                icon: None,
                tier_override: Some(MatchTier::Strict),
                actions: Vec::new(),
            })),
        );

        let entries = vec![
            (p_preview_timeout, m_preview_timeout),
            (p_preview_unavail, m_preview_unavail),
            (p_preview_rejected, m_preview_rejected),
            (p_required_unavail, m_required_unavail),
            (p_required_timeout, m_required_timeout),
            (p_strict_downgrade, m_strict_downgrade),
            (p_fallback_no_upgrade, m_fallback_no_upgrade),
        ]
        .into_iter()
        .map(|(plugin, metadata)| {
            let compiled_rules =
                Arc::new(compile_plugin_rules(&metadata.id, &metadata.match_rules));
            TriggerMatchInput {
                plugin,
                metadata,
                compiled_rules,
            }
        })
        .collect();

        let results = resolve_trigger_candidates(
            entries,
            &ctx,
            "https://example.com",
            false,
            TRIGGER_REFINE_DEADLINE,
            &TriggerCircuitBreaker::new(),
        )
        .await;

        assert_eq!(results.len(), 4);

        let preview_fallback = results
            .iter()
            .find(|c| c.plugin_id == "p.preview.timeout")
            .expect("Preview + timeout should degrade to static candidate");
        assert_eq!(preview_fallback.plugin_name, "Stub p.preview.timeout");
        assert_eq!(preview_fallback.plugin_priority, 10);
        assert_eq!(preview_fallback.rule_id, "r1");
        assert_eq!(preview_fallback.effective_tier, MatchTier::Strict);
        assert_eq!(preview_fallback.title, "Lookup https://example.com");
        assert_eq!(preview_fallback.subtitle, "Static desc");
        assert_eq!(
            preview_fallback.icon,
            IconRequest::Data("data:image/png;base64,AAA".to_string())
        );
        assert_eq!(preview_fallback.actions.len(), 1);
        assert!(preview_fallback.actions[0].is_default);
        assert_eq!(
            preview_fallback.actions[0].behavior,
            TriggerActionBehavior::EnterSession {
                initial_query: None,
                auto_confirm: true
            }
        );

        let preview_unavail = results
            .iter()
            .find(|c| c.plugin_id == "p.preview.unavail")
            .expect("Preview + Unavailable should degrade to static candidate");
        assert_eq!(preview_unavail.effective_tier, MatchTier::Strict);
        assert_eq!(preview_unavail.title, "Preview Unavail");
        assert_eq!(preview_unavail.icon, IconRequest::Data(String::new()));
        assert_eq!(preview_unavail.actions.len(), 1);
        assert!(preview_unavail.actions[0].is_default);
        assert_eq!(
            preview_unavail.actions[0].behavior,
            TriggerActionBehavior::EnterSession {
                initial_query: None,
                auto_confirm: true
            }
        );

        let downgraded = results
            .iter()
            .find(|c| c.plugin_id == "p.strict.downgrade")
            .expect("Strict + tier_override(Ambiguous) should resolve");
        assert_eq!(downgraded.effective_tier, MatchTier::Ambiguous);
        assert_eq!(downgraded.plugin_mode, PluginMode::Panel);

        let clamped = results
            .iter()
            .find(|c| c.plugin_id == "p.fallback.clamp")
            .expect("Fallback + tier_override(Strict) should remain Fallback");
        assert_eq!(clamped.effective_tier, MatchTier::Fallback);
        assert_eq!(clamped.actions.len(), 1);
        assert!(clamped.actions[0].is_default);
        assert_eq!(
            clamped.actions[0].behavior,
            TriggerActionBehavior::EnterSession {
                initial_query: None,
                auto_confirm: true
            }
        );
    }

    #[tokio::test]
    async fn single_plugin_multiple_rules_picks_highest_tier_then_declaration_order() {
        let ctx = PluginContext::new("trace-multi");
        let (plugin, metadata) = MatcherStubPlugin::build_pair(
            "p.multi",
            PluginMode::Inline,
            10,
            None,
            vec![
                MatchRule::Over {
                    id: "fallback-first".to_string(),
                    label: "Fallback".to_string(),
                    description: None,
                    min_length: 2,
                    max_length: 2048,
                    exclude: None,
                    refine: RefineMode::None,
                },
                MatchRule::Keyword {
                    id: "kw-first".to_string(),
                    label: "KW First".to_string(),
                    description: None,
                    keywords: vec!["open".to_string()],
                    refine: RefineMode::None,
                },
                MatchRule::Keyword {
                    id: "kw-second".to_string(),
                    label: "KW Second".to_string(),
                    description: None,
                    keywords: vec!["open".to_string()],
                    refine: RefineMode::None,
                },
                MatchRule::Regex {
                    id: "strict-win".to_string(),
                    label: "plugin.multi.strict".to_string(),
                    description: None,
                    pattern: r"^https?://\S+$".to_string(),
                    ambiguous: false,
                    min_length: 1,
                    max_length: 2048,
                    refine: RefineMode::None,
                },
            ],
            StubRefineBehavior::Immediate(CandidateMatchOutcome::Unavailable),
        );
        let compiled_rules = Arc::new(compile_plugin_rules(&metadata.id, &metadata.match_rules));

        // 同时命中 Over (Fallback) 与 Strict 时只产出 Strict
        let results_strict = resolve_trigger_candidates(
            vec![TriggerMatchInput {
                plugin: plugin.clone(),
                metadata: metadata.clone(),
                compiled_rules: compiled_rules.clone(),
            }],
            &ctx,
            "https://example.com",
            false,
            TRIGGER_REFINE_DEADLINE,
            &TriggerCircuitBreaker::new(),
        )
        .await;
        assert_eq!(results_strict.len(), 1);
        assert_eq!(results_strict[0].rule_id, "strict-win");
        assert_eq!(results_strict[0].effective_tier, MatchTier::Strict);
        assert_eq!(results_strict[0].title, "plugin.multi.strict");

        // 同层级多个命中按声明下标升序选首条
        let results_tie = resolve_trigger_candidates(
            vec![TriggerMatchInput {
                plugin,
                metadata,
                compiled_rules,
            }],
            &ctx,
            "OPEN",
            false,
            TRIGGER_REFINE_DEADLINE,
            &TriggerCircuitBreaker::new(),
        )
        .await;
        assert_eq!(results_tie.len(), 1);
        assert_eq!(results_tie[0].rule_id, "kw-first");
        assert_eq!(results_tie[0].effective_tier, MatchTier::Ambiguous);

        // {input} 占位符替换为 trim 后的查询文本
        let (tr_plugin, tr_meta) = MatcherStubPlugin::build_pair(
            "p.trim",
            PluginMode::Inline,
            20,
            None,
            vec![MatchRule::Over {
                id: "over-trim".to_string(),
                label: "Translate {input}".to_string(),
                description: None,
                min_length: 2,
                max_length: 2048,
                exclude: None,
                refine: RefineMode::None,
            }],
            StubRefineBehavior::Immediate(CandidateMatchOutcome::Unavailable),
        );
        let tr_compiled = Arc::new(compile_plugin_rules(&tr_meta.id, &tr_meta.match_rules));
        let results_trim = resolve_trigger_candidates(
            vec![TriggerMatchInput {
                plugin: tr_plugin,
                metadata: tr_meta,
                compiled_rules: tr_compiled,
            }],
            &ctx,
            "  hello world  ",
            false,
            TRIGGER_REFINE_DEADLINE,
            &TriggerCircuitBreaker::new(),
        )
        .await;
        assert_eq!(results_trim.len(), 1);
        assert_eq!(results_trim[0].title, "Translate hello world");
    }

    #[test]
    fn compile_plugin_rules_caps_rule_count_keyword_count_and_max_length() {
        let mut rules = Vec::new();
        let keywords: Vec<String> = (0..100).map(|i| format!("kw{i:02}")).collect();
        rules.push(MatchRule::Keyword {
            id: "r0-kw".to_string(),
            label: "Keyword Cap".to_string(),
            description: None,
            keywords,
            refine: RefineMode::None,
        });
        rules.push(MatchRule::Regex {
            id: "r1-regex".to_string(),
            label: "Regex Cap".to_string(),
            description: None,
            pattern: r"^x+$".to_string(),
            ambiguous: false,
            min_length: 1,
            max_length: 1_000_000,
            refine: RefineMode::None,
        });
        rules.push(MatchRule::Over {
            id: "r2-over".to_string(),
            label: "Over Cap".to_string(),
            description: None,
            min_length: 2,
            max_length: 1_000_000,
            exclude: None,
            refine: RefineMode::None,
        });
        for idx in 3..32 {
            rules.push(MatchRule::Keyword {
                id: format!("r{idx}-extra"),
                label: format!("Extra {idx}"),
                description: None,
                keywords: vec![format!("extra{idx}")],
                refine: RefineMode::None,
            });
        }

        let compiled = compile_plugin_rules("test.caps", &rules);
        assert_eq!(compiled.len(), 16, "单插件规则总数应截断为 16 条");

        // 第 17~32 条规则被截断忽略（r2-over 兜底存在，因此按命中规则 ID 校验）
        assert_eq!(
            compiled.first_match("extra15").map(|r| r.id()),
            Some("r15-extra")
        );
        assert_eq!(
            compiled.first_match("extra16").map(|r| r.id()),
            Some("r2-over"),
            "第 17 条规则 r16-extra 不应被编译，输入只能落入 Over 兜底"
        );
        assert!(!compiled.rules().iter().any(|r| r.id() == "r16-extra"));

        // Keyword 词表截断为 64 个
        assert_eq!(compiled.first_match("kw00").map(|r| r.id()), Some("r0-kw"));
        assert_eq!(compiled.first_match("kw63").map(|r| r.id()), Some("r0-kw"));
        assert_eq!(
            compiled.first_match("kw64").map(|r| r.id()),
            Some("r2-over"),
            "第 65 个关键词不应被纳入 r0-kw 匹配词表"
        );

        // Regex 与 Over 的 maxLength 均钳位为 <= 4096
        let at_cap_x = "x".repeat(4096);
        let over_cap_x = "x".repeat(4097);
        assert_eq!(
            compiled.first_match(&at_cap_x).map(|r| r.id()),
            Some("r1-regex")
        );
        assert!(
            compiled.first_match(&over_cap_x).is_none(),
            "4097 字符输入应被 Regex/Over maxLength=4096 上限拦截"
        );

        let over_only = compile_plugin_rules(
            "test.over.cap",
            &[MatchRule::Over {
                id: "over".to_string(),
                label: "Over".to_string(),
                description: None,
                min_length: 2,
                max_length: 1_000_000,
                exclude: None,
                refine: RefineMode::None,
            }],
        );
        assert!(over_only.first_match(&"a".repeat(4096)).is_some());
        assert!(
            over_only.first_match(&"a".repeat(4097)).is_none(),
            "Over maxLength 应钳位为 4096"
        );
    }

    #[tokio::test]
    async fn slow_refine_plugin_trips_circuit_breaker_after_three_timeouts() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;

        /// 慢精判测试桩：记录 `match_candidate` 调用次数并模拟超时，用于验证熔断器短路行为。
        ///
        /// 仅限本测试函数内使用。
        struct CountingSlowPlugin {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 模拟精判耗时（大于 `TRIGGER_REFINE_DEADLINE` 以触发超时）。
            delay: Duration,
            /// 统计 `match_candidate` 实际调用次数的原子计数器。
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl Configurable for CountingSlowPlugin {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl Plugin for CountingSlowPlugin {
            async fn init(
                &self,
                _ctx: &PluginContext,
                _handle: Option<Arc<PluginHandle>>,
            ) -> Result<(), PluginError> {
                Ok(())
            }

            async fn query(
                &self,
                _ctx: &PluginContext,
                _query: &Query,
            ) -> Result<QueryResponse, PluginError> {
                Ok(QueryResponse::Empty)
            }

            async fn execute_action(
                &self,
                _ctx: &PluginContext,
                _action_id: &str,
                _payload: serde_json::Value,
            ) -> Result<(), PluginError> {
                Ok(())
            }

            async fn match_candidate(
                &self,
                _ctx: &PluginContext,
                _req: &CandidateMatchRequest,
            ) -> CandidateMatchOutcome {
                self.calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(self.delay).await;
                CandidateMatchOutcome::Matched(CandidateMatchPreview {
                    title: "Too Late".to_string(),
                    subtitle: String::new(),
                    icon: None,
                    tier_override: None,
                    actions: Vec::new(),
                })
            }
        }

        let make_entry = |id: &str, refine: RefineMode, calls: Arc<AtomicUsize>| {
            let plugin: Arc<dyn Plugin> = Arc::new(CountingSlowPlugin {
                core: ComponentCore::new(
                    id.to_string(),
                    id.to_string(),
                    "slow test".to_string(),
                    ComponentType::Plugin,
                    10,
                ),
                delay: Duration::from_millis(80),
                calls,
            });
            let rules = vec![MatchRule::Regex {
                id: "r1".to_string(),
                label: format!("Static {id} {{input}}"),
                description: Some("static fallback".to_string()),
                pattern: r"^https?://\S+$".to_string(),
                ambiguous: false,
                min_length: 1,
                max_length: 2048,
                refine,
            }];
            let metadata = Arc::new(PluginMetadata {
                id: id.to_string(),
                name: id.to_string(),
                version: "0.1.0".to_string(),
                description: "test".to_string(),
                author: "test".to_string(),
                trigger_keywords: Vec::new(),
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority: 10,
                kind: PluginKind::ThirdParty,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: rules.clone(),
            });
            let compiled_rules = Arc::new(compile_plugin_rules(id, &rules));
            TriggerMatchInput {
                plugin,
                metadata,
                compiled_rules,
            }
        };

        let preview_calls = Arc::new(AtomicUsize::new(0));
        let required_calls = Arc::new(AtomicUsize::new(0));
        let preview_entry = make_entry("slow.preview", RefineMode::Preview, preview_calls.clone());
        let required_entry = make_entry(
            "slow.required",
            RefineMode::Required,
            required_calls.clone(),
        );
        let entries = vec![preview_entry, required_entry];

        let breaker = TriggerCircuitBreaker::new();
        let ctx = PluginContext::new("trace-cb");

        // 前 3 次超时（60ms）正常发起调用：Preview 降级静态，Required 被跳过
        for round in 1..=3 {
            let results = resolve_trigger_candidates(
                entries.clone(),
                &ctx,
                "https://example.com",
                false,
                TRIGGER_REFINE_DEADLINE,
                &breaker,
            )
            .await;
            assert_eq!(preview_calls.load(Ordering::SeqCst), round);
            assert_eq!(required_calls.load(Ordering::SeqCst), round);
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].plugin_id, "slow.preview");
            assert_eq!(results[0].title, "Static slow.preview https://example.com");
        }

        assert!(breaker.is_open("slow.preview"));
        assert!(breaker.is_open("slow.required"));

        // 第 4 次进入熔断冷却：跳过 RPC，在 < 5ms 返回（Preview 降静态、Required 跳过）
        let start = Instant::now();
        let results_4th = resolve_trigger_candidates(
            entries,
            &ctx,
            "https://example.com",
            false,
            TRIGGER_REFINE_DEADLINE,
            &breaker,
        )
        .await;
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(5),
            "熔断后第 4 次调用应跳过 RPC 并在 < 5ms 返回，实际: {:?}",
            elapsed
        );
        assert_eq!(
            preview_calls.load(Ordering::SeqCst),
            3,
            "Preview 不应再发 RPC"
        );
        assert_eq!(
            required_calls.load(Ordering::SeqCst),
            3,
            "Required 不应再发 RPC"
        );
        assert_eq!(results_4th.len(), 1);
        assert_eq!(results_4th[0].plugin_id, "slow.preview");
        assert_eq!(
            results_4th[0].title,
            "Static slow.preview https://example.com"
        );
    }

    /// 端到端远端组件测试：真实 `RemoteComponent` 经慢 `JsonRpcClient` 管道在 40ms 外层截止线触发熔断并发送 `$/cancelRequest`。
    #[tokio::test]
    async fn slow_remote_component_match_candidate_trips_circuit_breaker_and_cancels_rpc() {
        use hare_plugin_api::PanelInteraction;
        use hare_plugin_host::adapter::remote_component::{RemoteComponent, RemoteComponentKind};
        use hare_plugin_host::client::JsonRpcClient;
        use hare_plugin_host::transport::codec::read_frame;
        use hare_plugin_protocol::jsonrpc::Message;
        use hare_plugin_protocol::methods::{cancel as cancel_methods, plugin as plugin_methods};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;
        use tokio::io::BufReader;

        let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
        let (_p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
        let (req_tx, _req_rx) = tokio::sync::mpsc::channel(8);
        let (notif_tx, _notif_rx) = tokio::sync::mpsc::channel(8);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        let rpc_calls = Arc::new(AtomicUsize::new(0));
        let cancel_count = Arc::new(AtomicUsize::new(0));
        let rpc_calls_s = Arc::clone(&rpc_calls);
        let cancel_count_s = Arc::clone(&cancel_count);

        // 模拟永不及时回复的慢远端插件：只计数 Request 与 $/cancelRequest，不回发响应
        let server = crate::runtime::spawn(async move {
            let mut rx = BufReader::new(h2p_r);
            while let Ok(frame) = read_frame(&mut rx).await {
                match serde_json::from_slice::<Message>(&frame) {
                    Ok(Message::Request(r)) if r.method == plugin_methods::MATCH_CANDIDATE => {
                        rpc_calls_s.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(Message::Notification(n)) if n.method == cancel_methods::CANCEL_REQUEST => {
                        cancel_count_s.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
        });

        let rules = vec![MatchRule::Regex {
            id: "r1".to_string(),
            label: "Remote Static {input}".to_string(),
            description: Some("fallback".to_string()),
            pattern: r"^https?://\S+$".to_string(),
            ambiguous: false,
            min_length: 1,
            max_length: 2048,
            refine: RefineMode::Preview,
        }];
        let metadata = Arc::new(PluginMetadata {
            id: "com.example.slow_remote".to_string(),
            name: "Slow Remote".to_string(),
            version: "0.1.0".to_string(),
            description: "test".to_string(),
            author: "test".to_string(),
            trigger_keywords: Vec::new(),
            trigger_description: None,
            supported_os: vec!["windows".to_string()],
            priority: 10,
            kind: PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: rules.clone(),
        });
        let comp = Arc::new(RemoteComponent::new(
            "com.example.slow_remote".to_string(),
            "Slow Remote".to_string(),
            String::new(),
            ComponentType::Plugin,
            10,
            client.clone(),
            Vec::new(),
            serde_json::Value::Null,
            Vec::new(),
            true,
            RemoteComponentKind::Plugin {
                metadata: Arc::clone(&metadata),
                interaction_policy: parking_lot::RwLock::new(PanelInteraction::default()),
            },
        ));
        let compiled_rules = Arc::new(compile_plugin_rules(&metadata.id, &rules));
        let entry = TriggerMatchInput {
            plugin: comp as Arc<dyn Plugin>,
            metadata,
            compiled_rules,
        };

        let breaker = TriggerCircuitBreaker::new();
        let ctx = PluginContext::new("trace-remote-cb");

        // 连续 3 次经真实 RemoteComponent 在 40ms 外层截止线超时（早于 80ms 内层兜底），熔断器必须跳闸
        for round in 1..=3 {
            let results = resolve_trigger_candidates(
                vec![entry.clone()],
                &ctx,
                "https://example.com",
                false,
                TRIGGER_REFINE_DEADLINE,
                &breaker,
            )
            .await;
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].title, "Remote Static https://example.com");
            // 给双工管道一点时间消费完本轮帧
            tokio::time::timeout(Duration::from_millis(200), async {
                while rpc_calls.load(Ordering::SeqCst) < round
                    || cancel_count.load(Ordering::SeqCst) < round
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("每轮超时必须发出 match_candidate 与 $/cancelRequest");
        }

        assert!(
            breaker.is_open("com.example.slow_remote"),
            "真实 RemoteComponent 连续 3 次超时后必须触发熔断"
        );

        // 第 4 次跳过 RPC，< 5ms 降级静态返回且不再发送任何新请求
        let start = Instant::now();
        let results_4th = resolve_trigger_candidates(
            vec![entry],
            &ctx,
            "https://example.com",
            false,
            TRIGGER_REFINE_DEADLINE,
            &breaker,
        )
        .await;
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(5),
            "熔断后第 4 次应在 < 5ms 返回，实际: {:?}",
            elapsed
        );
        assert_eq!(results_4th.len(), 1);
        assert_eq!(results_4th[0].title, "Remote Static https://example.com");
        assert_eq!(
            rpc_calls.load(Ordering::SeqCst),
            3,
            "熔断期间不得发起第 4 次 RPC"
        );

        client.close_transport();
        let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
    }
}
