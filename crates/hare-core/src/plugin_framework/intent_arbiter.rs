//! 引擎无关的第一候选项意图置信分类与二维裁决器。
//!
//! 职责：
//! 1. 在屏蔽已命中动态规则的 `Panel` 插件静态候选后，基于关键词结构、查询亲和与引擎基础分
//!    对默认搜索结果逐条判定客观相关性（`Strong` / `Weak` / `Miss`），不依赖特定引擎分数量纲；
//! 2. 结合 `(MatchTier, SearchConfidence, is_paste, TriggerFeedbackStore)` 二维矩阵分配槽位
//!    （`Top` / `AfterStrong` / `AfterRelevant`），并按前导相关锚点与可视深度上限组装最终列表。

use crate::plugin_framework::trigger_feedback::{QueryOverrideKind, TriggerFeedbackStore};
use crate::plugin_framework::trigger_matcher::ResolvedTriggerCandidate;
use crate::utils::collapse_repeated_spaces;
use hare_plugin_api::{
    CachedCandidateData, CandidateArbiterSignals, ExecutionTarget, MatchTier, ScoredCandidate,
    SearchCandidate,
};
use std::collections::HashSet;

/// 无引擎命中时 `StandardSearchModel` / `LaunchySearchModel` / `NucleoSearchModel` 统一输出的明细描述。
const NO_MATCH_DETAIL_DESC: &str = "固定偏移(无匹配)";

/// 有效引擎匹配时固定偏移量的明细描述。
const BIAS_DETAIL_DESC: &str = "固定偏移";

/// `QueryAffinityBooster` 产出的查询亲和明细描述。
const QUERY_AFFINITY_DETAIL_DESC: &str = "查询亲和分数";

/// `HistoryBooster` 产出的基础分抑制因子明细描述。
const HISTORY_SUPPRESSION_DETAIL_DESC: &str = "基础分抑制因子";

/// `HistoryBooster` 产出的三个加法分明细描述。
const HISTORY_ADD_DETAIL_DESCS: [&str; 3] = ["历史启动分数", "近期习惯分数", "短期热度分数"];

/// 判断引擎基础分是否严格大于零的浮点容差（过滤纯零分减去偏移/增强后的浮点舍入误差）。
const ENGINE_BASE_EPSILON: f64 = 1e-9;

/// `Strong` / `Weak` 场景下 `Top` 槽位最多容纳的动态触发项数量。
const STRONG_WEAK_TOP_CAP: usize = 2;

/// `Strong` / `Weak` 场景下 `AfterRelevant` 槽位最多容纳的动态触发项数量。
const STRONG_WEAK_AFTER_RELEVANT_CAP: usize = 2;

/// `Strong` 场景下排在 `AfterRelevant` 之前的头部连续强匹配静态候选上限（保证首屏可见）。
const MAX_STRONG_BEFORE_FALLBACK: usize = 4;

/// `Weak` 场景下排在 `AfterRelevant` 之前的头部连续弱相关静态候选上限（避免被偶然子串淹没）。
const MAX_WEAK_BEFORE_FALLBACK: usize = 2;

/// `Miss` 场景下 `Top` 槽位最多容纳的动态触发项数量。
const MISS_TOP_CAP: usize = 4;

/// 触发粘贴提权信号（`Weak` 下将 `Fallback` 升至 `Top`）所需的最小原始输入字符数。
const PASTE_PROMOTION_MIN_CHARS: usize = 8;

/// 默认搜索结果排第 1 位候选的客观命中质量等级（引擎无关）。
///
/// 由 `classify_search_confidence` 计算产出，供 `arbitrate_results` 与调试检查器消费。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchConfidence {
    /// 强命中：精确匹配、单字符首字保护、>=2 字符前缀命中或存在有效引擎匹配下的强历史亲和。
    Strong,
    /// 弱命中：引擎实际命中且满足子串包含或 >= 50% 词元字符覆盖率，但未达 `Strong`。
    Weak,
    /// 无有效命中：普通候选为空或首位候选缺乏引擎匹配/客观重叠。
    Miss,
}

impl SearchConfidence {
    /// 小写标识字符串（供 `RoutedQuery` 与 `Inspector` 记录观测使用）。
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            SearchConfidence::Strong => "strong",
            SearchConfidence::Weak => "weak",
            SearchConfidence::Miss => "miss",
        }
    }
}

/// 经意图裁决器统一排序装配后的单条列表项。
///
/// 仅在 `hare-core` 插件框架内部（`intent_arbiter` → `session_dispatcher`）流转，
/// 由 `SessionDispatcher` 进一步映射为 `ListItem`。
#[derive(Debug, Clone)]
pub enum ArbitratedEntry {
    /// 来自普通搜索管道的静态候选项。
    Static(ScoredCandidate),
    /// 来自声明式触发匹配器的动态第一候选项。
    Dynamic(ResolvedTriggerCandidate),
}

/// 意图裁决后的完整混合列表与元数据。
///
/// 由 `arbitrate_results` 产出，供 `SessionDispatcher` 组装 `ListItem` 及记录首位跳过负反馈。
#[derive(Debug, Clone)]
pub struct ArbitratedList {
    /// 本次默认搜索的客观置信等级。
    pub confidence: SearchConfidence,
    /// 按展示顺序组装且受 `top_k` 约束的混合结果列表。
    pub entries: Vec<ArbitratedEntry>,
    /// 当最终列表第 1 位为动态触发项时携带其 `plugin_id`；用于跳过负反馈判定，`None` 表示首位非动态项。
    pub top_dynamic_plugin_id: Option<String>,
}

/// 裁决矩阵为单条动态触发项分配的展示槽位。
///
/// 仅限本文件 (`intent_arbiter.rs`) 内使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerSlot {
    /// 插入默认搜索列表最前面。
    Top,
    /// 插入第 1 条普通候选之后、其余前导相关静态候选之前。
    AfterStrong,
    /// 插入头部连续相关静态候选之后、弱相关或低分凑数项之前。
    AfterRelevant,
}

/// 单次查询预计算的归一化查询上下文，避免对多条静态候选重复分词与去空白分配。
///
/// 仅限本文件 (`intent_arbiter.rs`) 内使用，由 `classify_search_confidence` 与 `arbitrate_results` 共享。
struct NormalizedQueryInfo {
    /// 去首尾空白、大小写与变音折叠并折叠连续空格后的归一化查询串。
    q: String,
    /// 去除全部空白字符后的紧凑查询串，用于跨空格前缀匹配。
    q_compact: String,
    /// 归一化查询串的 Unicode 字符数。
    q_char_len: usize,
    /// 按空白拆分的词元及各自字符数，用于弱匹配词元覆盖率判定。
    tokens: Vec<(String, usize)>,
    /// 全部非空白词元的字符总数。
    total_non_ws: usize,
}

impl NormalizedQueryInfo {
    /// 从原始查询文本构建归一化查询上下文。
    ///
    /// 参数：`raw_query` - 用户原始输入。
    /// 返回：供单条候选相关性判定复用的 `NormalizedQueryInfo`。
    fn new(raw_query: &str) -> Self {
        let q = normalize_keyword(raw_query);
        let q_compact = strip_whitespace(&q);
        let q_char_len = q.chars().count();
        let tokens: Vec<(String, usize)> = q
            .split_whitespace()
            .map(|tok| (tok.to_string(), tok.chars().count()))
            .collect();
        let total_non_ws = tokens.iter().map(|(_, len)| *len).sum();
        Self {
            q,
            q_compact,
            q_char_len,
            tokens,
            total_non_ws,
        }
    }

    /// 判断归一化后的查询是否为空。
    fn is_empty(&self) -> bool {
        self.q.is_empty()
    }
}

/// 携带排序所需即时亲和分的待排动态候选项包装。
///
/// 仅限本文件 (`intent_arbiter.rs`) 内使用。
struct RankedTrigger {
    /// 原始解析后的动态第一候选项。
    candidate: ResolvedTriggerCandidate,
    /// 从 `TriggerFeedbackStore` 读取的当前衰减后规则亲和分。
    affinity: f64,
}

/// 判断静态候选是否包含 `"固定偏移(无匹配)"` 哨兵明细。
fn has_no_match_detail(scored: &ScoredCandidate) -> bool {
    scored
        .detailed_score
        .iter()
        .any(|detail| detail.description == NO_MATCH_DETAIL_DESC)
}

/// 从 `ScoredCandidate` 反推剔除固定偏移与内置增强器后的引擎基础分。
///
/// 若候选含 `"固定偏移(无匹配)"` 或总分非有限值，直接返回 `0.0`。
fn engine_base_score(scored: &ScoredCandidate) -> f64 {
    if has_no_match_detail(scored) || !scored.score.is_finite() {
        return 0.0;
    }

    let mut bias_sum = 0.0;
    let mut affinity_sum = 0.0;
    let mut history_raw = 0.0;
    let mut history_suppression = 1.0;

    for detail in &scored.detailed_score {
        let weighted = detail.score * detail.weight;
        if detail.description == BIAS_DETAIL_DESC {
            bias_sum += weighted;
        } else if detail.description == QUERY_AFFINITY_DETAIL_DESC {
            affinity_sum += weighted;
        } else if HISTORY_ADD_DETAIL_DESCS.contains(&detail.description.as_ref()) {
            history_raw += weighted;
        } else if detail.description == HISTORY_SUPPRESSION_DETAIL_DESC {
            history_suppression = detail.score;
        }
    }

    scored.score - bias_sum - affinity_sum - history_raw * history_suppression
}

/// 判断候选是否获得了真实有效的搜索引擎匹配（非无匹配哨兵且引擎基础分 `> 0`）。
fn has_valid_engine_match(scored: &ScoredCandidate) -> bool {
    !has_no_match_detail(scored) && engine_base_score(scored) > ENGINE_BASE_EPSILON
}

/// 判断候选在 `QueryAffinityBooster` 中是否具备正向查询亲和分（`> 0.0`）。
fn has_positive_query_affinity(scored: &ScoredCandidate) -> bool {
    scored
        .detailed_score
        .iter()
        .any(|detail| detail.description == QUERY_AFFINITY_DETAIL_DESC && detail.score > 0.0)
}

/// 结合可选热路径信号判断候选是否具备有效搜索引擎匹配：有信号时直读零遍历，缺省回落 `detailed_score` 解析。
fn candidate_has_valid_engine_match(
    scored: &ScoredCandidate,
    signal: Option<CandidateArbiterSignals>,
) -> bool {
    match signal {
        Some(sig) => sig.has_valid_engine_match,
        None => has_valid_engine_match(scored),
    }
}

/// 结合可选热路径信号判断候选是否具备正向查询亲和分：有信号时直读零遍历，缺省回落 `detailed_score` 解析。
fn candidate_has_positive_query_affinity(
    scored: &ScoredCandidate,
    signal: Option<CandidateArbiterSignals>,
) -> bool {
    match signal {
        Some(sig) => sig.has_positive_query_affinity,
        None => has_positive_query_affinity(scored),
    }
}

/// 判断静态候选是否属于本轮已命中动态规则的 `Panel` 插件（防止同一插件自己挡自己）。
fn is_excluded_panel_static(
    candidate: &SearchCandidate,
    matched_dynamic_plugin_ids: &HashSet<&str>,
) -> bool {
    matches!(
        &candidate.target,
        ExecutionTarget::Plugin(plugin_id)
            if matched_dynamic_plugin_ids.contains(plugin_id.as_str())
    )
}

/// 归一化用于客观关键词比对的字符串（去首尾空白 + 大小写与变音折叠 + 折叠连续空格）。
///
/// 直接复用 `filesearch_core::fold::fold`，与内置搜索引擎保持单一折叠权威且遵守 `plugin_framework` 分层约束。
/// 参数：`input` - 原始查询或关键词文本。
/// 返回：折叠后的归一化字符串。
pub(crate) fn normalize_keyword(input: &str) -> String {
    let folded = filesearch_core::fold::fold(input.trim().as_bytes());
    let folded = String::from_utf8(folded).expect("valid UTF-8 input must fold to valid UTF-8");
    collapse_repeated_spaces(&folded)
}

/// 去除字符串中的所有空白字符，用于连续前缀比较（如 `"visual studio code"` 与 `"visualstudiocode"`）。
fn strip_whitespace(input: &str) -> String {
    input.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 判定单条静态候选相对于本次查询的引擎无关客观相关性等级（`Strong` / `Weak` / `Miss`）。
///
/// 参数：`query` - 预计算的归一化查询上下文；`scored` - 搜索引擎与增强器打分结果；
///       `signal` - 内置热路径产出的轻量裁决信号（`None` 时回落解析 `scored.detailed_score`）；`candidate` - 候选元数据。
/// 返回：单条候选的客观匹配质量等级，同时作为 `classify_search_confidence` 与锚点扫描的单一权威。
fn classify_candidate_relevance(
    query: &NormalizedQueryInfo,
    scored: &ScoredCandidate,
    signal: Option<CandidateArbiterSignals>,
    candidate: &SearchCandidate,
) -> SearchConfidence {
    if query.is_empty() {
        return SearchConfidence::Miss;
    }

    let keywords_norm: Vec<String> = candidate
        .keywords
        .iter()
        .map(|kw| normalize_keyword(kw))
        .filter(|kw| !kw.is_empty())
        .collect();

    // 1. Strong：精确匹配 / 单字符保护 / >=2 字符前缀匹配 / 强历史亲和（且存在有效引擎匹配）
    if keywords_norm.iter().any(|kw| kw == &query.q) {
        return SearchConfidence::Strong;
    }

    if query.q_char_len == 1 {
        if keywords_norm.iter().any(|kw| kw.starts_with(&query.q)) {
            return SearchConfidence::Strong;
        }
    } else if keywords_norm
        .iter()
        .any(|kw| kw.starts_with(&query.q) || strip_whitespace(kw).starts_with(&query.q_compact))
    {
        return SearchConfidence::Strong;
    }

    if candidate_has_positive_query_affinity(scored, signal)
        && candidate_has_valid_engine_match(scored, signal)
    {
        return SearchConfidence::Strong;
    }

    // 2. Weak：引擎实际产出了匹配，且满足子串包含或 >= 50% 词元字符覆盖率
    if !candidate_has_valid_engine_match(scored, signal) {
        return SearchConfidence::Miss;
    }

    if keywords_norm.iter().any(|kw| kw.contains(&query.q)) {
        return SearchConfidence::Weak;
    }

    let matched_chars: usize = query
        .tokens
        .iter()
        .filter(|(tok, _)| keywords_norm.iter().any(|kw| kw.contains(tok.as_str())))
        .map(|(_, len)| *len)
        .sum();
    if query.total_non_ws > 0 && matched_chars * 2 >= query.total_non_ws {
        return SearchConfidence::Weak;
    }

    // 3. Miss
    SearchConfidence::Miss
}

/// 按客观关键词结构对默认搜索首位候选判定引擎无关置信度（`Strong` / `Weak` / `Miss`）。
///
/// 去重语义：仅剔除 `target` 为 `ExecutionTarget::Plugin(id)` 且 `id` 在 `matched_dynamic_plugin_ids`
/// 中的静态候选；未命中动态规则的其他 `Panel` 插件静态候选照常参与 `top1` 选拔与置信度判定。
#[cfg(test)]
pub(crate) fn classify_search_confidence(
    raw_query: &str,
    scored: &[ScoredCandidate],
    cached: &CachedCandidateData,
    matched_dynamic_plugin_ids: &HashSet<&str>,
) -> SearchConfidence {
    let query = NormalizedQueryInfo::new(raw_query);
    if query.is_empty() {
        return SearchConfidence::Miss;
    }

    let Some((top1_scored, top1_candidate)) = scored.iter().find_map(|s| {
        let candidate = cached.get_candidate(s.candidate_id)?;
        if is_excluded_panel_static(candidate, matched_dynamic_plugin_ids) {
            return None;
        }
        Some((s, candidate))
    }) else {
        return SearchConfidence::Miss;
    };

    classify_candidate_relevance(&query, top1_scored, None, top1_candidate)
}

/// 计算 `Strong` / `Weak` 场景下应排在 `AfterRelevant` 之前的前导相关静态候选数量（动态锚点）。
///
/// 不重排 `static_candidates` 自身顺序，沿头部在首个 `Miss` 与首屏深度上限内扫描：
/// - `Strong`：在头部前 `MAX_STRONG_BEFORE_FALLBACK`（4）条非 `Miss` 候选中，锚定到最后一条 `Strong` 之后
///   （既不被尾部偶然 `Weak` 子串拖远，也能兼容 `StandardSearchModel` 短子串分数略高于长前缀项时的交错排位）；
/// - `Weak`：在头部前 `MAX_WEAK_BEFORE_FALLBACK`（2）条候选中，锚定到连续非 `Miss` 之后。
///
/// 参数：`query` - 归一化查询上下文；`confidence` - 整轮搜索置信等级；`static_candidates` - 去重后的有序静态候选及可选热路径信号；`cached` - 候选缓存。
/// 返回：应置于 `AfterRelevant` 之前的静态候选条数（非空时至少为 1）。
fn compute_relevant_anchor(
    query: &NormalizedQueryInfo,
    confidence: SearchConfidence,
    static_candidates: &[(ScoredCandidate, Option<CandidateArbiterSignals>)],
    cached: &CachedCandidateData,
) -> usize {
    if static_candidates.is_empty() {
        return 0;
    }
    let max_before_fallback = match confidence {
        SearchConfidence::Strong => MAX_STRONG_BEFORE_FALLBACK,
        SearchConfidence::Weak => MAX_WEAK_BEFORE_FALLBACK,
        SearchConfidence::Miss => return 0,
    };
    let mut anchor = 1usize;
    for (idx, (scored, signal)) in static_candidates
        .iter()
        .take(max_before_fallback)
        .enumerate()
    {
        let Some(candidate) = cached.get_candidate(scored.candidate_id) else {
            break;
        };
        let relevance = classify_candidate_relevance(query, scored, *signal, candidate);
        if relevance == SearchConfidence::Miss {
            break;
        }
        if confidence == SearchConfidence::Weak || relevance == SearchConfidence::Strong {
            anchor = idx + 1;
        }
    }
    anchor.clamp(1, static_candidates.len())
}

/// 根据 `(tier, confidence, is_paste, override_kind)` 二维裁决矩阵计算单条动态触发项的展示槽位。
fn assign_slot(
    tier: MatchTier,
    confidence: SearchConfidence,
    is_paste: bool,
    raw_char_len: usize,
    override_kind: Option<QueryOverrideKind>,
) -> TriggerSlot {
    match (tier, confidence) {
        (MatchTier::Strict, SearchConfidence::Strong) => {
            if override_kind == Some(QueryOverrideKind::Skipped) {
                TriggerSlot::AfterStrong
            } else {
                TriggerSlot::Top
            }
        }
        (MatchTier::Strict, SearchConfidence::Weak | SearchConfidence::Miss) => TriggerSlot::Top,

        (MatchTier::Ambiguous, SearchConfidence::Strong) => {
            if override_kind == Some(QueryOverrideKind::Preferred) {
                TriggerSlot::Top
            } else {
                TriggerSlot::AfterStrong
            }
        }
        (MatchTier::Ambiguous, SearchConfidence::Weak | SearchConfidence::Miss) => TriggerSlot::Top,

        (MatchTier::Fallback, SearchConfidence::Strong) => TriggerSlot::AfterRelevant,
        (MatchTier::Fallback, SearchConfidence::Weak) => {
            if is_paste
                && raw_char_len >= PASTE_PROMOTION_MIN_CHARS
                && override_kind != Some(QueryOverrideKind::Skipped)
            {
                TriggerSlot::Top
            } else {
                TriggerSlot::AfterRelevant
            }
        }
        (MatchTier::Fallback, SearchConfidence::Miss) => TriggerSlot::Top,
    }
}

/// 同槽位内确定性排序：`(effective_tier ASC, affinity DESC, manifest priority ASC, plugin_id ASC)`。
fn compare_ranked_trigger(a: &RankedTrigger, b: &RankedTrigger) -> std::cmp::Ordering {
    a.candidate
        .effective_tier
        .cmp(&b.candidate.effective_tier)
        .then_with(|| b.affinity.total_cmp(&a.affinity))
        .then_with(|| {
            a.candidate
                .plugin_priority
                .cmp(&b.candidate.plugin_priority)
        })
        .then_with(|| a.candidate.plugin_id.cmp(&b.candidate.plugin_id))
}

/// 对普通搜索候选与动态第一候选项执行去重、置信判定、槽位分配、反馈修正与最终装配。
///
/// 无热路径信号时委托 [`arbitrate_results_with_signals`] 回落解析 `detailed_score`（供公开入口、调试与单测使用）。
pub fn arbitrate_results(
    raw_query: &str,
    is_paste: bool,
    scored: Vec<ScoredCandidate>,
    cached: &CachedCandidateData,
    dynamic_triggers: Vec<ResolvedTriggerCandidate>,
    feedback: &TriggerFeedbackStore,
    top_k: usize,
) -> ArbitratedList {
    arbitrate_results_with_signals(
        raw_query,
        is_paste,
        scored,
        None,
        cached,
        dynamic_triggers,
        feedback,
        top_k,
    )
}

/// 带可选热路径裁决信号的意图裁决统一入口。
///
/// 约束：
/// - 优先读取与 `scored` 下标对齐的 `signals`（内置热路径零字符串比较）；`signals` 为 `None` 或长度不匹配时
///   无缝回落至 `detailed_score` 明细解析（第三方 `SearchEngine` / 调试与单测）；
/// - 仅剔除命中动态规则的 `Panel` 插件静态项（`ExecutionTarget::Plugin`）；
/// - `Strong` / `Weak` 按 6 段组装且受 `top_k` 约束：`Top`（<=2）→ 首位普通候选 → `AfterStrong` →
///   其余头部连续相关静态候选（`Strong` 最多前置 4 条、`Weak` 最多前置 2 条）→ `AfterRelevant`（<=2）→ 其余静态候选；
/// - `Miss` 且至少命中 1 条动态触发项时，`Top` 最多保留 4 条并过滤引擎零分无匹配静态候选；无动态命中则保持原有列表不变。
// 裁决入口须一次性接收查询、分数与可选热路径信号、缓存、触发项、反馈与上限，保持与 `arbitrate_results` 对称，避免为单次内部调用额外引入一次性参数结构体。
#[allow(clippy::too_many_arguments)]
pub fn arbitrate_results_with_signals(
    raw_query: &str,
    is_paste: bool,
    scored: Vec<ScoredCandidate>,
    signals: Option<&[CandidateArbiterSignals]>,
    cached: &CachedCandidateData,
    dynamic_triggers: Vec<ResolvedTriggerCandidate>,
    feedback: &TriggerFeedbackStore,
    top_k: usize,
) -> ArbitratedList {
    let matched_dynamic_plugin_ids: HashSet<&str> = dynamic_triggers
        .iter()
        .map(|trigger| trigger.plugin_id.as_str())
        .collect();

    let mut static_candidates: Vec<(ScoredCandidate, Option<CandidateArbiterSignals>)> =
        match signals {
            Some(sigs) if sigs.len() == scored.len() => scored
                .into_iter()
                .zip(sigs.iter().copied().map(Some))
                .filter(|(s, _)| {
                    cached.get_candidate(s.candidate_id).is_some_and(|cand| {
                        !is_excluded_panel_static(cand, &matched_dynamic_plugin_ids)
                    })
                })
                .collect(),
            _ => scored
                .into_iter()
                .filter(|s| {
                    cached.get_candidate(s.candidate_id).is_some_and(|cand| {
                        !is_excluded_panel_static(cand, &matched_dynamic_plugin_ids)
                    })
                })
                .map(|s| (s, None))
                .collect(),
        };

    let query_info = NormalizedQueryInfo::new(raw_query);
    let confidence = static_candidates
        .first()
        .and_then(|(top1, signal)| {
            cached
                .get_candidate(top1.candidate_id)
                .map(|cand| classify_candidate_relevance(&query_info, top1, *signal, cand))
        })
        .unwrap_or(SearchConfidence::Miss);

    if dynamic_triggers.is_empty() {
        static_candidates.truncate(top_k);
        return ArbitratedList {
            confidence,
            entries: static_candidates
                .into_iter()
                .map(|(item, _)| ArbitratedEntry::Static(item))
                .collect(),
            top_dynamic_plugin_id: None,
        };
    }

    let raw_char_len = raw_query.chars().count();

    let mut top = Vec::new();
    let mut after_strong = Vec::new();
    let mut after_relevant = Vec::new();

    for trigger in dynamic_triggers {
        let override_kind = feedback.query_override(&query_info.q, &trigger.plugin_id);
        let slot = assign_slot(
            trigger.effective_tier,
            confidence,
            is_paste,
            raw_char_len,
            override_kind,
        );
        let affinity = feedback.affinity_score(&trigger.plugin_id, &trigger.rule_id);
        let ranked = RankedTrigger {
            candidate: trigger,
            affinity,
        };
        match slot {
            TriggerSlot::Top => top.push(ranked),
            TriggerSlot::AfterStrong => after_strong.push(ranked),
            TriggerSlot::AfterRelevant => after_relevant.push(ranked),
        }
    }

    top.sort_by(compare_ranked_trigger);
    after_strong.sort_by(compare_ranked_trigger);
    after_relevant.sort_by(compare_ranked_trigger);

    let mut entries = Vec::new();
    if top_k > 0 {
        if confidence == SearchConfidence::Miss {
            top.truncate(MISS_TOP_CAP.min(top_k));
            if !top.is_empty() {
                static_candidates.retain(|(s, sig)| candidate_has_valid_engine_match(s, *sig));
            }
            for item in top {
                entries.push(ArbitratedEntry::Dynamic(item.candidate));
            }
            let remaining = top_k.saturating_sub(entries.len());
            for (item, _) in static_candidates.into_iter().take(remaining) {
                entries.push(ArbitratedEntry::Static(item));
            }
        } else {
            if top.len() > STRONG_WEAK_TOP_CAP {
                for overflow in top.drain(STRONG_WEAK_TOP_CAP..) {
                    if overflow.candidate.effective_tier == MatchTier::Fallback {
                        after_relevant.push(overflow);
                    } else {
                        after_strong.push(overflow);
                    }
                }
                after_strong.sort_by(compare_ranked_trigger);
                after_relevant.sort_by(compare_ranked_trigger);
            }
            after_relevant.truncate(STRONG_WEAK_AFTER_RELEVANT_CAP);

            let anchor =
                compute_relevant_anchor(&query_info, confidence, &static_candidates, cached);

            // 预算分配：优先保底 Top、首位静态项与 AfterStrong，再预留 AfterRelevant，随后填充头部相关与尾部静态项。
            let top_take = top.len().min(top_k);
            let mut remaining = top_k.saturating_sub(top_take);
            let first_static_take = usize::from(!static_candidates.is_empty() && remaining > 0);
            remaining = remaining.saturating_sub(first_static_take);
            let after_strong_take = after_strong.len().min(remaining);
            remaining = remaining.saturating_sub(after_strong_take);
            let after_relevant_take = after_relevant.len().min(remaining);
            remaining = remaining.saturating_sub(after_relevant_take);
            let mid_static_take = anchor.saturating_sub(first_static_take).min(remaining);
            remaining = remaining.saturating_sub(mid_static_take);
            let tail_static_take = static_candidates
                .len()
                .saturating_sub(first_static_take + mid_static_take)
                .min(remaining);

            let mut static_iter = static_candidates.into_iter().map(|(item, _)| item);
            for item in top.into_iter().take(top_take) {
                entries.push(ArbitratedEntry::Dynamic(item.candidate));
            }
            if first_static_take > 0
                && let Some(first_static) = static_iter.next()
            {
                entries.push(ArbitratedEntry::Static(first_static));
            }
            for item in after_strong.into_iter().take(after_strong_take) {
                entries.push(ArbitratedEntry::Dynamic(item.candidate));
            }
            for item in static_iter.by_ref().take(mid_static_take) {
                entries.push(ArbitratedEntry::Static(item));
            }
            for item in after_relevant.into_iter().take(after_relevant_take) {
                entries.push(ArbitratedEntry::Dynamic(item.candidate));
            }
            for item in static_iter.take(tail_static_take) {
                entries.push(ArbitratedEntry::Static(item));
            }
        }
    }

    let top_dynamic_plugin_id = match entries.first() {
        Some(ArbitratedEntry::Dynamic(first)) => Some(first.plugin_id.clone()),
        _ => None,
    };

    ArbitratedList {
        confidence,
        entries,
        top_dynamic_plugin_id,
    }
}

#[cfg(test)]
mod tests {
    use super::{ArbitratedEntry, SearchConfidence, arbitrate_results, classify_search_confidence};
    use crate::plugin_framework::trigger_feedback::TriggerFeedbackStore;
    use crate::plugin_framework::trigger_matcher::ResolvedTriggerCandidate;
    use hare_plugin_api::services::IconRequest;
    use hare_plugin_api::{
        CachedCandidateData, ExecutionTarget, MatchTier, PluginMode, ScoreDetail, ScoreDetailKind,
        ScoredCandidate, SearchCandidate, TriggerAction, TriggerActionBehavior,
    };
    use std::borrow::Cow;
    use std::collections::HashSet;

    /// 构造静态搜索候选，供单元与回归测试使用。
    fn make_static_candidate(
        name: &str,
        target: ExecutionTarget,
        keywords: &[&str],
        bias: f64,
    ) -> SearchCandidate {
        SearchCandidate {
            id: 0,
            name: name.to_string(),
            icon: IconRequest::Data(String::new()),
            target,
            keywords: keywords.iter().map(|s| s.to_string()).collect(),
            bias,
            trigger_keywords: Vec::new(),
        }
    }

    /// 构造带有效引擎分的 `ScoredCandidate`。
    fn make_matched_score(candidate_id: u64, engine_score: f64) -> ScoredCandidate {
        ScoredCandidate {
            candidate_id,
            score: engine_score,
            detailed_score: vec![ScoreDetail {
                score: engine_score,
                weight: 1.0,
                description: Cow::Borrowed("测试引擎分"),
                kind: ScoreDetailKind::Add,
            }],
        }
    }

    /// 构造无引擎命中的 `"固定偏移(无匹配)"` `ScoredCandidate`。
    fn make_no_match_score(candidate_id: u64, bias: f64) -> ScoredCandidate {
        ScoredCandidate {
            candidate_id,
            score: bias,
            detailed_score: vec![ScoreDetail {
                score: bias,
                weight: 1.0,
                description: Cow::Borrowed("固定偏移(无匹配)"),
                kind: ScoreDetailKind::Add,
            }],
        }
    }

    /// 构造测试用动态第一候选项触发条目。
    fn make_dynamic(
        plugin_id: &str,
        rule_id: &str,
        tier: MatchTier,
        priority: u32,
        mode: PluginMode,
    ) -> ResolvedTriggerCandidate {
        ResolvedTriggerCandidate {
            plugin_id: plugin_id.to_string(),
            plugin_name: format!("Name {plugin_id}"),
            plugin_mode: mode,
            plugin_priority: priority,
            rule_id: rule_id.to_string(),
            effective_tier: tier,
            title: format!("Trigger {plugin_id}"),
            subtitle: String::new(),
            icon: IconRequest::Data(String::new()),
            actions: vec![TriggerAction {
                id: "enter".to_string(),
                label: "common.open".to_string(),
                icon: None,
                is_default: true,
                shortcut_key: String::new(),
                behavior: TriggerActionBehavior::EnterSession {
                    initial_query: None,
                    auto_confirm: true,
                },
            }],
        }
    }

    /// 提取裁决条目在调试断言中的插件 ID 或静态候选 ID。
    fn entry_tag(entry: &ArbitratedEntry) -> String {
        match entry {
            ArbitratedEntry::Static(s) => format!("S:{}", s.candidate_id),
            ArbitratedEntry::Dynamic(d) => format!("D:{}", d.plugin_id),
        }
    }

    /// 覆盖 `Strong`/`Weak`/`Miss` × `Strict`/`Ambiguous`/`Fallback` 全 9 格、粘贴信号、隐式正负反馈与槽位上限。
    #[test]
    fn arbiter_matrix_all_nine_cells_plus_paste_and_feedback() {
        let mut cache = CachedCandidateData::new();
        cache.add_candidate(make_static_candidate(
            "Visual Studio Code",
            ExecutionTarget::Path("C:\\vscode.exe".into()),
            &["visual studio code", "vsc"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Google Chrome",
            ExecutionTarget::Path("C:\\chrome.exe".into()),
            &["google chrome", "chrome"],
            0.0,
        ));
        let empty_feedback = TriggerFeedbackStore::new();

        // ── 1. Strong 场景（精确命中 "vsc"） ──
        let strong_scores = vec![make_matched_score(1, 50.0), make_matched_score(2, 10.0)];

        // (Strict, Strong) -> Top; (Ambiguous, Strong) -> AfterStrong; (Fallback, Strong) -> AfterRelevant
        let strong_res = arbitrate_results(
            "vsc",
            false,
            strong_scores.clone(),
            &cache,
            vec![
                make_dynamic("p.strict", "r1", MatchTier::Strict, 10, PluginMode::Inline),
                make_dynamic(
                    "p.ambig",
                    "r2",
                    MatchTier::Ambiguous,
                    10,
                    PluginMode::Inline,
                ),
                make_dynamic(
                    "p.fallback",
                    "r3",
                    MatchTier::Fallback,
                    10,
                    PluginMode::Inline,
                ),
            ],
            &empty_feedback,
            10,
        );
        assert_eq!(strong_res.confidence, SearchConfidence::Strong);
        assert_eq!(
            strong_res.top_dynamic_plugin_id.as_deref(),
            Some("p.strict")
        );
        let tags: Vec<String> = strong_res.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["D:p.strict", "S:1", "D:p.ambig", "D:p.fallback", "S:2"],
            "Strong 下 Strict 进 Top，Ambiguous 进 AfterStrong，Fallback 紧随头部强匹配后进 AfterRelevant 且位于无关项 S:2 前"
        );

        // (Fallback, Strong) 即使在 is_paste && len >= 8 时也绝不抢占首位，仅排在强匹配之后
        let strong_paste = arbitrate_results(
            "visual studio code",
            true,
            strong_scores.clone(),
            &cache,
            vec![make_dynamic(
                "p.fallback",
                "r3",
                MatchTier::Fallback,
                10,
                PluginMode::Inline,
            )],
            &empty_feedback,
            10,
        );
        assert_eq!(strong_paste.confidence, SearchConfidence::Strong);
        assert_eq!(strong_paste.top_dynamic_plugin_id, None);
        let tags: Vec<String> = strong_paste.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["S:1", "D:p.fallback", "S:2"],
            "Strong 下即使粘贴长文本也不得抢占首位，Fallback 应排在强匹配 S:1 后、无关项 S:2 前"
        );

        // Skipped 降位（Strict -> AfterStrong）与 Preferred 提权（Ambiguous -> Top）
        let feedback = TriggerFeedbackStore::new();
        feedback.record_skip("vsc", "p.strict");
        feedback.record_confirm("p.ambig", "r2", "vsc", true);
        let feedback_res = arbitrate_results(
            "vsc",
            false,
            strong_scores,
            &cache,
            vec![
                make_dynamic("p.strict", "r1", MatchTier::Strict, 10, PluginMode::Inline),
                make_dynamic(
                    "p.ambig",
                    "r2",
                    MatchTier::Ambiguous,
                    20,
                    PluginMode::Inline,
                ),
            ],
            &feedback,
            10,
        );
        assert_eq!(
            feedback_res.top_dynamic_plugin_id.as_deref(),
            Some("p.ambig")
        );
        let tags: Vec<String> = feedback_res.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["D:p.ambig", "S:1", "D:p.strict", "S:2"],
            "Skipped 应将 Strict 降至 AfterStrong，Preferred 应将 Ambiguous 升至 Top"
        );

        // 强历史亲和 + 有效引擎分 -> Strong；若引擎为无匹配则不算 Strong
        let affinity_only = vec![ScoredCandidate {
            candidate_id: 1,
            score: 25.0,
            detailed_score: vec![
                ScoreDetail {
                    score: 5.0,
                    weight: 1.0,
                    description: Cow::Borrowed("测试引擎分"),
                    kind: ScoreDetailKind::Add,
                },
                ScoreDetail {
                    score: 6.9,
                    weight: 3.0,
                    description: Cow::Borrowed("查询亲和分数"),
                    kind: ScoreDetailKind::Add,
                },
            ],
        }];
        assert_eq!(
            classify_search_confidence("studio code", &affinity_only, &cache, &HashSet::new()),
            SearchConfidence::Strong,
            "查询亲和 > 0 且存在有效引擎匹配应判定为 Strong"
        );

        let affinity_without_engine_match = vec![ScoredCandidate {
            candidate_id: 1,
            score: 20.0,
            detailed_score: vec![
                ScoreDetail {
                    score: 0.0,
                    weight: 1.0,
                    description: Cow::Borrowed("固定偏移(无匹配)"),
                    kind: ScoreDetailKind::Add,
                },
                ScoreDetail {
                    score: 6.9,
                    weight: 3.0,
                    description: Cow::Borrowed("查询亲和分数"),
                    kind: ScoreDetailKind::Add,
                },
            ],
        }];
        assert_eq!(
            classify_search_confidence(
                "studio code",
                &affinity_without_engine_match,
                &cache,
                &HashSet::new()
            ),
            SearchConfidence::Miss,
            "无有效引擎匹配时即使带查询亲和也不得判定为 Strong"
        );

        // ── 2. Weak 场景（子串 "studio code"） ──
        let weak_scores = vec![make_matched_score(1, 30.0), make_matched_score(2, 5.0)];

        // 非粘贴：(Strict, Weak)->Top, (Ambiguous, Weak)->Top, (Fallback, Weak)->AfterRelevant
        let weak_res = arbitrate_results(
            "studio code",
            false,
            weak_scores.clone(),
            &cache,
            vec![
                make_dynamic("p.strict", "r1", MatchTier::Strict, 20, PluginMode::Inline),
                make_dynamic(
                    "p.ambig",
                    "r2",
                    MatchTier::Ambiguous,
                    10,
                    PluginMode::Inline,
                ),
                make_dynamic(
                    "p.fallback",
                    "r3",
                    MatchTier::Fallback,
                    1,
                    PluginMode::Inline,
                ),
            ],
            &empty_feedback,
            10,
        );
        assert_eq!(weak_res.confidence, SearchConfidence::Weak);
        assert_eq!(weak_res.top_dynamic_plugin_id.as_deref(), Some("p.strict"));
        let tags: Vec<String> = weak_res.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["D:p.strict", "D:p.ambig", "S:1", "D:p.fallback", "S:2"],
            "Weak 非粘贴下 Strict/Ambiguous 进 Top，Fallback 排在相关静态项 S:1 后、无关项 S:2 前"
        );

        // 粘贴短串（len < 8）：Fallback 仍在 AfterRelevant（S:1 后、S:2 前）
        let weak_short_paste = arbitrate_results(
            "dio cod",
            true,
            weak_scores.clone(),
            &cache,
            vec![make_dynamic(
                "p.fallback",
                "r3",
                MatchTier::Fallback,
                1,
                PluginMode::Inline,
            )],
            &empty_feedback,
            10,
        );
        assert_eq!(weak_short_paste.confidence, SearchConfidence::Weak);
        assert_eq!(weak_short_paste.top_dynamic_plugin_id, None);
        let tags: Vec<String> = weak_short_paste.entries.iter().map(entry_tag).collect();
        assert_eq!(tags, vec!["S:1", "D:p.fallback", "S:2"]);

        // 粘贴长串（is_paste && len >= 8）：Fallback 在 Weak 提权至 Top
        let weak_long_paste = arbitrate_results(
            "studio code",
            true,
            weak_scores.clone(),
            &cache,
            vec![make_dynamic(
                "p.fallback",
                "r3",
                MatchTier::Fallback,
                1,
                PluginMode::Inline,
            )],
            &empty_feedback,
            10,
        );
        assert_eq!(weak_long_paste.confidence, SearchConfidence::Weak);
        assert_eq!(
            weak_long_paste.top_dynamic_plugin_id.as_deref(),
            Some("p.fallback")
        );
        let tags: Vec<String> = weak_long_paste.entries.iter().map(entry_tag).collect();
        assert_eq!(tags, vec!["D:p.fallback", "S:1", "S:2"]);

        // Strong/Weak 名额上限：Top <= 2（溢出顺延至 AfterStrong/AfterRelevant）、AfterRelevant <= 2
        let capped_weak = arbitrate_results(
            "studio code",
            false,
            weak_scores,
            &cache,
            vec![
                make_dynamic("p.s1", "r", MatchTier::Strict, 10, PluginMode::Inline),
                make_dynamic("p.s2", "r", MatchTier::Strict, 20, PluginMode::Inline),
                make_dynamic("p.a3", "r", MatchTier::Ambiguous, 30, PluginMode::Inline),
                make_dynamic("p.f1", "r", MatchTier::Fallback, 10, PluginMode::Inline),
                make_dynamic("p.f2", "r", MatchTier::Fallback, 20, PluginMode::Inline),
                make_dynamic("p.f3", "r", MatchTier::Fallback, 30, PluginMode::Inline),
            ],
            &empty_feedback,
            10,
        );
        let tags: Vec<String> = capped_weak.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec![
                "D:p.s1", "D:p.s2", "S:1", "D:p.a3", "D:p.f1", "D:p.f2", "S:2"
            ],
            "Top 最多 2 条，第 3 条 Ambiguous 顺延至 AfterStrong；AfterRelevant 最多 2 条且位于无关项 S:2 前"
        );

        // ── 3. Miss 场景 ──
        // (Strict, Miss)->Top, (Ambiguous, Miss)->Top, (Fallback, Miss)->Top
        // Top 最多 4 条，且至少命中 1 条动态项时剔除零分 "固定偏移(无匹配)" 候选
        let miss_scores = vec![
            make_no_match_score(1, 5.0), // 虽带正 bias 但描述为 "固定偏移(无匹配)"，必须剔除
            ScoredCandidate {
                candidate_id: 2,
                score: 0.0,
                detailed_score: Vec::new(),
            },
        ];
        let miss_res = arbitrate_results(
            "unrelated query",
            false,
            miss_scores.clone(),
            &cache,
            vec![
                make_dynamic("p.f1", "r", MatchTier::Fallback, 1, PluginMode::Inline),
                make_dynamic("p.a1", "r", MatchTier::Ambiguous, 5, PluginMode::Inline),
                make_dynamic("p.s1", "r", MatchTier::Strict, 10, PluginMode::Inline),
                make_dynamic("p.f2", "r", MatchTier::Fallback, 2, PluginMode::Inline),
                make_dynamic("p.f3", "r", MatchTier::Fallback, 3, PluginMode::Inline),
            ],
            &empty_feedback,
            10,
        );
        assert_eq!(miss_res.confidence, SearchConfidence::Miss);
        assert_eq!(miss_res.top_dynamic_plugin_id.as_deref(), Some("p.s1"));
        let tags: Vec<String> = miss_res.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["D:p.s1", "D:p.a1", "D:p.f1", "D:p.f2"],
            "Miss 下 Top 按 (tier ASC, priority ASC) 最多 4 条，且剔除零分无匹配静态候选"
        );

        // Miss 下若无任何动态触发项命中，保持原有静态结果不变
        let miss_no_dynamic = arbitrate_results(
            "unrelated query",
            false,
            miss_scores,
            &cache,
            Vec::new(),
            &empty_feedback,
            10,
        );
        assert_eq!(miss_no_dynamic.confidence, SearchConfidence::Miss);
        assert_eq!(miss_no_dynamic.top_dynamic_plugin_id, None);
        let tags: Vec<String> = miss_no_dynamic.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["S:1", "S:2"],
            "Miss 无动态触发时必须保留现有静态候选不变"
        );
    }

    /// Review Focus #3：未命中动态规则的 Panel 插件静态候选照常参与 `SearchConfidence` 判定并防误抢；
    /// 已命中动态规则的 Panel 插件静态候选必须去重，不得干扰 `SearchConfidence` 或重复占位。
    #[test]
    fn unmatched_panel_plugin_counts_as_strong_hit_against_fallback() {
        let mut cache = CachedCandidateData::new();
        cache.add_plugin_candidate(make_static_candidate(
            "Clipboard History",
            ExecutionTarget::Plugin("com.ex.clipboard".into()),
            &["clipboard", "剪贴板"],
            0.0,
        ));
        cache.add_plugin_candidate(make_static_candidate(
            "Translator",
            ExecutionTarget::Plugin("com.ex.translator".into()),
            &["translator", "翻译"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Visual Studio Code",
            ExecutionTarget::Path("C:\\vscode.exe".into()),
            &["visual studio code", "vsc"],
            0.0,
        ));

        let feedback = TriggerFeedbackStore::new();

        // 1. 用户搜 "clipboard"：未命中动态规则的 Panel 插件 com.ex.clipboard 必须计入 Strong 且稳居首位，
        // translator (Fallback) 排在其后的 AfterRelevant 位置，不抢占首位也不被隐藏
        let scored_clipboard = vec![make_matched_score(1, 100.0), make_no_match_score(3, 0.0)];
        let matched_set: HashSet<&str> = ["com.ex.translator"].into_iter().collect();
        assert_eq!(
            classify_search_confidence("clipboard", &scored_clipboard, &cache, &matched_set),
            SearchConfidence::Strong
        );

        let result = arbitrate_results(
            "clipboard",
            false,
            scored_clipboard,
            &cache,
            vec![make_dynamic(
                "com.ex.translator",
                "translate",
                MatchTier::Fallback,
                50,
                PluginMode::Inline,
            )],
            &feedback,
            10,
        );
        assert_eq!(result.confidence, SearchConfidence::Strong);
        assert_eq!(result.top_dynamic_plugin_id, None);
        let tags: Vec<String> = result.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["S:1", "D:com.ex.translator", "S:3"],
            "clipboard 应稳居首位，translator 应紧随强匹配后且位于无匹配静态项前"
        );

        // 2. 若 Panel 插件自身命中了动态规则，其静态 ExecutionTarget::Plugin 候选必须被去重且不得污染 Strong 判定
        let scored_self_panel = vec![
            make_matched_score(2, 80.0), // com.ex.translator 的静态面板项
            make_no_match_score(3, 0.0),
        ];
        let translator_matched: HashSet<&str> = ["com.ex.translator"].into_iter().collect();
        assert_eq!(
            classify_search_confidence(
                "translator",
                &scored_self_panel,
                &cache,
                &translator_matched
            ),
            SearchConfidence::Miss,
            "已命中动态规则的 Panel 插件静态候选应先去重，不得反向把自身动态项判定为 Strong"
        );

        let deduped = arbitrate_results(
            "translator",
            false,
            scored_self_panel,
            &cache,
            vec![make_dynamic(
                "com.ex.translator",
                "translate",
                MatchTier::Fallback,
                50,
                PluginMode::Panel,
            )],
            &feedback,
            10,
        );
        assert_eq!(deduped.confidence, SearchConfidence::Miss);
        assert_eq!(
            deduped.top_dynamic_plugin_id.as_deref(),
            Some("com.ex.translator")
        );
        assert!(
            !deduped
                .entries
                .iter()
                .any(|e| matches!(e, ArbitratedEntry::Static(s) if s.candidate_id == 2)),
            "已命中动态规则的 Panel 静态项必须被剔除，禁止与自身动态项重复出现"
        );
    }

    /// 强命中混合场景：`Fallback` 排在头部连续强匹配（精确+前缀）之后、弱子串与模糊/无关凑数项之前。
    #[test]
    fn fallback_anchors_after_leading_strong_before_weak_and_noise() {
        let mut cache = CachedCandidateData::new();
        cache.add_candidate(make_static_candidate(
            "Hare",
            ExecutionTarget::Path("C:\\hare.exe".into()),
            &["hare"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Hare Docs",
            ExecutionTarget::Path("C:\\haredocs.exe".into()),
            &["hare docs"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "ShareX",
            ExecutionTarget::Path("C:\\sharex.exe".into()),
            &["sharex"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Harness",
            ExecutionTarget::Path("C:\\harness.exe".into()),
            &["harness"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Google Chrome",
            ExecutionTarget::Path("C:\\chrome.exe".into()),
            &["google chrome", "chrome"],
            0.0,
        ));

        let scored = vec![
            make_matched_score(1, 68.0),
            make_matched_score(2, 48.0),
            make_matched_score(3, 35.0),
            make_matched_score(4, 22.0),
            make_matched_score(5, 3.5),
        ];
        let feedback = TriggerFeedbackStore::new();
        let res = arbitrate_results(
            "Hare",
            false,
            scored,
            &cache,
            vec![make_dynamic(
                "translator",
                "translate",
                MatchTier::Fallback,
                90,
                PluginMode::Inline,
            )],
            &feedback,
            10,
        );

        assert_eq!(res.confidence, SearchConfidence::Strong);
        assert_eq!(res.top_dynamic_plugin_id, None);
        let tags: Vec<String> = res.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["S:1", "S:2", "D:translator", "S:3", "S:4", "S:5"],
            "Fallback 应排在 Hare/Hare Docs 强匹配组之后、弱子串 ShareX 与模糊/凑数项 Harness/Chrome 之前"
        );

        // 当短 Weak 项（ShareX）因引擎长度比得分略高于长 Strong 前缀项（Hare Docs）形成 [Strong, Weak, Strong, Miss] 时，
        // 锚点跨越夹在中间的 Weak 将 Hare Docs 纳入前置，但不被尾部独立 Weak 或 Miss 拖远。
        let interleaved_scores = vec![
            make_matched_score(1, 68.0), // Hare (Strong)
            make_matched_score(3, 49.0), // ShareX (Weak)
            make_matched_score(2, 44.0), // Hare Docs (Strong)
            make_matched_score(4, 22.0), // Harness (Miss)
            make_matched_score(5, 3.5),  // Chrome (Miss)
        ];
        let interleaved = arbitrate_results(
            "Hare",
            false,
            interleaved_scores,
            &cache,
            vec![make_dynamic(
                "translator",
                "translate",
                MatchTier::Fallback,
                90,
                PluginMode::Inline,
            )],
            &feedback,
            10,
        );
        let interleaved_tags: Vec<String> = interleaved.entries.iter().map(entry_tag).collect();
        assert_eq!(
            interleaved_tags,
            vec!["S:1", "S:3", "S:2", "D:translator", "S:4", "S:5"],
            "头部前 4 条非 Miss 中存在交错 Strong 时应将其纳入前置，仍排在 Harness/Chrome 之前"
        );
    }

    /// 可视深度上限：`Strong` 最多前置 4 条静态候选、`Weak` 最多前置 2 条静态候选，保证 Fallback 留在默认首屏。
    #[test]
    fn fallback_respects_strong_and_weak_depth_caps() {
        // 1. 6 条 Strong 前缀候选：最多前置 4 条
        let mut strong_cache = CachedCandidateData::new();
        let mut strong_scores = Vec::new();
        for idx in 1..=6u64 {
            strong_cache.add_candidate(make_static_candidate(
                &format!("Windows Tool {idx}"),
                ExecutionTarget::Path(format!("C:\\win{idx}.exe")),
                &[&format!("windows tool {idx}")],
                0.0,
            ));
            strong_scores.push(make_matched_score(idx, 60.0 - idx as f64));
        }

        let feedback = TriggerFeedbackStore::new();
        let strong_res = arbitrate_results(
            "windows",
            false,
            strong_scores,
            &strong_cache,
            vec![make_dynamic(
                "translator",
                "translate",
                MatchTier::Fallback,
                90,
                PluginMode::Inline,
            )],
            &feedback,
            10,
        );
        assert_eq!(strong_res.confidence, SearchConfidence::Strong);
        let tags: Vec<String> = strong_res.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["S:1", "S:2", "S:3", "S:4", "D:translator", "S:5", "S:6"],
            "Strong 超过 4 条时应截断锚点于第 4 条之后"
        );

        // 2. 4 条 Weak 子串候选：最多前置 2 条
        let mut weak_cache = CachedCandidateData::new();
        let mut weak_scores = Vec::new();
        for idx in 1..=4u64 {
            weak_cache.add_candidate(make_static_candidate(
                &format!("App Manager {idx}"),
                ExecutionTarget::Path(format!("C:\\mgr{idx}.exe")),
                &[&format!("app manager {idx}")],
                0.0,
            ));
            weak_scores.push(make_matched_score(idx, 30.0 - idx as f64));
        }

        let weak_res = arbitrate_results(
            "man",
            false,
            weak_scores,
            &weak_cache,
            vec![make_dynamic(
                "translator",
                "translate",
                MatchTier::Fallback,
                90,
                PluginMode::Inline,
            )],
            &feedback,
            10,
        );
        assert_eq!(weak_res.confidence, SearchConfidence::Weak);
        let tags: Vec<String> = weak_res.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["S:1", "S:2", "D:translator", "S:3", "S:4"],
            "Weak 超过 2 条时应截断锚点于第 2 条之后"
        );
    }

    /// Weak 场景长粘贴置顶的 `Fallback` 一旦被用户跳过（`Skipped`），下次同查询长粘贴应降回 `AfterRelevant`。
    #[test]
    fn fallback_weak_long_paste_respects_skipped_override() {
        let mut cache = CachedCandidateData::new();
        cache.add_candidate(make_static_candidate(
            "Visual Studio Code",
            ExecutionTarget::Path("C:\\vscode.exe".into()),
            &["visual studio code", "vsc"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Google Chrome",
            ExecutionTarget::Path("C:\\chrome.exe".into()),
            &["google chrome", "chrome"],
            0.0,
        ));
        let scores = vec![make_matched_score(1, 30.0), make_matched_score(2, 5.0)];
        let feedback = TriggerFeedbackStore::new();

        // 首次长粘贴：提权至 Top
        let promoted = arbitrate_results(
            "studio code",
            true,
            scores.clone(),
            &cache,
            vec![make_dynamic(
                "p.fallback",
                "r3",
                MatchTier::Fallback,
                10,
                PluginMode::Inline,
            )],
            &feedback,
            10,
        );
        assert_eq!(
            promoted.top_dynamic_plugin_id.as_deref(),
            Some("p.fallback")
        );

        // 记录跳过负反馈后，同查询再次长粘贴不再抢占首位，而是落在 AfterRelevant
        feedback.record_skip("studio code", "p.fallback");
        let demoted = arbitrate_results(
            "studio code",
            true,
            scores,
            &cache,
            vec![make_dynamic(
                "p.fallback",
                "r3",
                MatchTier::Fallback,
                10,
                PluginMode::Inline,
            )],
            &feedback,
            10,
        );
        assert_eq!(demoted.confidence, SearchConfidence::Weak);
        assert_eq!(demoted.top_dynamic_plugin_id, None);
        let tags: Vec<String> = demoted.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["S:1", "D:p.fallback", "S:2"],
            "Skipped 负反馈应将 Weak 长粘贴的 Fallback 降至 AfterRelevant"
        );
    }

    /// 紧凑 `top_k` 预算与多 `Fallback` 插件上限：保底 `S:1`，`AfterRelevant` 最多 2 条且按亲和/优先级排序。
    #[test]
    fn fallback_respects_tight_top_k_budget_and_cap() {
        let mut cache = CachedCandidateData::new();
        let mut scores = Vec::new();
        for idx in 1..=5u64 {
            cache.add_candidate(make_static_candidate(
                &format!("Hare {idx}"),
                ExecutionTarget::Path(format!("C:\\hare{idx}.exe")),
                &[&format!("hare {idx}")],
                0.0,
            ));
            scores.push(make_matched_score(idx, 50.0 - idx as f64));
        }

        let feedback = TriggerFeedbackStore::new();
        // 给优先级数值更大的 p.f3 记录更高亲和分，验证组内按 (affinity DESC, priority ASC) 排序且截断为 2 条
        feedback.record_confirm("p.f3", "r", "hare", false);
        let make_fallbacks = || {
            vec![
                make_dynamic("p.f1", "r", MatchTier::Fallback, 10, PluginMode::Inline),
                make_dynamic("p.f2", "r", MatchTier::Fallback, 20, PluginMode::Inline),
                make_dynamic("p.f3", "r", MatchTier::Fallback, 30, PluginMode::Inline),
            ]
        };

        // top_k = 1：首位静态候选绝不被 Fallback 挤掉
        let k1 = arbitrate_results(
            "hare",
            false,
            scores.clone(),
            &cache,
            make_fallbacks(),
            &feedback,
            1,
        );
        assert_eq!(
            k1.entries.iter().map(entry_tag).collect::<Vec<_>>(),
            vec!["S:1"]
        );

        // top_k = 2：保底 S:1，剩余 1 位给亲和最高的 Fallback
        let k2 = arbitrate_results(
            "hare",
            false,
            scores.clone(),
            &cache,
            make_fallbacks(),
            &feedback,
            2,
        );
        assert_eq!(
            k2.entries.iter().map(entry_tag).collect::<Vec<_>>(),
            vec!["S:1", "D:p.f3"]
        );

        // top_k = 5（anchor = 4，AfterRelevant 上限 2）：保留 3 条强匹配 + 2 条 Fallback
        let k5 = arbitrate_results(
            "hare",
            false,
            scores.clone(),
            &cache,
            make_fallbacks(),
            &feedback,
            5,
        );
        assert_eq!(
            k5.entries.iter().map(entry_tag).collect::<Vec<_>>(),
            vec!["S:1", "S:2", "S:3", "D:p.f3", "D:p.f1"]
        );

        // 同时存在 Ambiguous（AfterStrong）与 Fallback（AfterRelevant）且 anchor = 4：
        // 验证紧凑 top_k 下 AfterStrong 优先于 AfterRelevant，及完整 6 段顺序（含 mid_static 非空）
        let make_ambig_and_fallbacks = || {
            let mut items = make_fallbacks();
            items.push(make_dynamic(
                "p.ambig",
                "r",
                MatchTier::Ambiguous,
                10,
                PluginMode::Inline,
            ));
            items
        };

        let k2_ambig = arbitrate_results(
            "hare",
            false,
            scores.clone(),
            &cache,
            make_ambig_and_fallbacks(),
            &feedback,
            2,
        );
        assert_eq!(
            k2_ambig.entries.iter().map(entry_tag).collect::<Vec<_>>(),
            vec!["S:1", "D:p.ambig"],
            "top_k = 2 时 AfterStrong 必须优先于 AfterRelevant"
        );

        let k3_ambig = arbitrate_results(
            "hare",
            false,
            scores.clone(),
            &cache,
            make_ambig_and_fallbacks(),
            &feedback,
            3,
        );
        assert_eq!(
            k3_ambig.entries.iter().map(entry_tag).collect::<Vec<_>>(),
            vec!["S:1", "D:p.ambig", "D:p.f3"],
            "top_k = 3 时顺序应为 S:1 -> AfterStrong -> 首位 AfterRelevant"
        );

        let k10_ambig = arbitrate_results(
            "hare",
            false,
            scores,
            &cache,
            make_ambig_and_fallbacks(),
            &feedback,
            10,
        );
        assert_eq!(
            k10_ambig.entries.iter().map(entry_tag).collect::<Vec<_>>(),
            vec![
                "S:1",
                "D:p.ambig",
                "S:2",
                "S:3",
                "S:4",
                "D:p.f3",
                "D:p.f1",
                "S:5"
            ],
            "anchor = 4 且 AfterStrong/AfterRelevant 同时非空时应按 6 段顺序精确排位"
        );
    }

    /// Weak 场景长粘贴使多条 `Fallback` 进入 `Top` 并超出 `STRONG_WEAK_TOP_CAP = 2` 时，
    /// 溢出的 `Fallback` 应顺延至 `AfterRelevant` 并按确定性顺序重排、截断至上限 2。
    #[test]
    fn weak_long_paste_fallback_top_overflow_spills_into_after_relevant() {
        let mut cache = CachedCandidateData::new();
        cache.add_candidate(make_static_candidate(
            "Visual Studio Code",
            ExecutionTarget::Path("C:\\vscode.exe".into()),
            &["visual studio code", "vsc"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Google Chrome",
            ExecutionTarget::Path("C:\\chrome.exe".into()),
            &["google chrome", "chrome"],
            0.0,
        ));
        let scores = vec![make_matched_score(1, 30.0), make_matched_score(2, 5.0)];
        let feedback = TriggerFeedbackStore::new();
        // p.f_skip 曾被跳过而直接落入 AfterRelevant，但带有更高亲和分；
        // p.f1/p.f2/p.f3 经长粘贴进入 Top，与 p.s1 竞争 Top(<=2) 后溢出至 AfterRelevant，重排后应截断保留前 2 条。
        feedback.record_skip("studio code", "p.f_skip");
        feedback.record_confirm("p.f_skip", "r", "other", false);

        let res = arbitrate_results(
            "studio code",
            true,
            scores,
            &cache,
            vec![
                make_dynamic("p.s1", "r", MatchTier::Strict, 10, PluginMode::Inline),
                make_dynamic("p.f1", "r", MatchTier::Fallback, 10, PluginMode::Inline),
                make_dynamic("p.f2", "r", MatchTier::Fallback, 20, PluginMode::Inline),
                make_dynamic("p.f3", "r", MatchTier::Fallback, 30, PluginMode::Inline),
                make_dynamic("p.f_skip", "r", MatchTier::Fallback, 40, PluginMode::Inline),
            ],
            &feedback,
            10,
        );

        assert_eq!(res.confidence, SearchConfidence::Weak);
        assert_eq!(res.top_dynamic_plugin_id.as_deref(), Some("p.s1"));
        let tags: Vec<String> = res.entries.iter().map(entry_tag).collect();
        assert_eq!(
            tags,
            vec!["D:p.s1", "D:p.f1", "S:1", "D:p.f_skip", "D:p.f2", "S:2"],
            "Top 满 2 条（p.s1 + p.f1）后溢出的 p.f2/p.f3 应进入 AfterRelevant，与 p.f_skip 合并重排并截断为 2 条"
        );
    }

    /// 回归测试：无变音查询命中含变音符号/德语 `ß` 的关键词且引擎返回正分时，
    /// `normalize_keyword` 应通过 `filesearch_core::fold::fold` 折叠变音并判定为 `Strong`/`Weak`，而非 `Miss`。
    #[test]
    fn diacritic_folded_keywords_classify_as_strong_or_weak_not_miss() {
        let mut cache = CachedCandidateData::new();
        cache.add_candidate(make_static_candidate(
            "Café Menu",
            ExecutionTarget::Path("C:\\cafe.exe".into()),
            &["Café Menu"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Über Eats",
            ExecutionTarget::Path("C:\\uber.exe".into()),
            &["Über Eats"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Straße Maps",
            ExecutionTarget::Path("C:\\strasse.exe".into()),
            &["Straße Maps"],
            0.0,
        ));
        cache.add_candidate(make_static_candidate(
            "Grand Café",
            ExecutionTarget::Path("C:\\grand-cafe.exe".into()),
            &["Grand Café"],
            0.0,
        ));
        let empty = HashSet::new();

        assert_eq!(super::normalize_keyword("  Café  "), "cafe");
        assert_eq!(super::normalize_keyword("  Über  "), "uber");
        assert_eq!(super::normalize_keyword("  Straße  "), "strasse");

        for (query, candidate_id) in [("cafe", 1), ("uber", 2), ("strasse", 3)] {
            let confidence = classify_search_confidence(
                query,
                &[make_matched_score(candidate_id, 42.0)],
                &cache,
                &empty,
            );
            assert_eq!(
                confidence,
                SearchConfidence::Strong,
                "无变音前缀查询 \"{query}\" 命中候选 #{candidate_id} 应为 Strong，而非 Miss"
            );
        }

        let weak_confidence =
            classify_search_confidence("cafe", &[make_matched_score(4, 24.0)], &cache, &empty);
        assert_eq!(
            weak_confidence,
            SearchConfidence::Weak,
            "无变音子串查询 \"cafe\" 命中 \"Grand Café\" 应为 Weak，而非 Miss"
        );
    }
}
