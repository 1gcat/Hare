//! 引擎无关的第一候选项意图置信分类与二维裁决器。
//!
//! 职责：
//! 1. 在屏蔽已命中动态规则的 `Panel` 插件静态候选后，基于关键词结构、查询亲和与引擎基础分
//!    对默认搜索结果判定客观置信度（`Strong` / `Weak` / `Miss`），不依赖特定引擎分数量纲；
//! 2. 结合 `(MatchTier, SearchConfidence, is_paste, TriggerFeedbackStore)` 二维矩阵分配槽位
//!    （`Top` / `AfterStrong` / `Bottom` / `Hidden`），应用确定性排序与槽位名额上限后输出最终列表。

use crate::plugin_framework::trigger_feedback::{QueryOverrideKind, TriggerFeedbackStore};
use crate::plugin_framework::trigger_matcher::ResolvedTriggerCandidate;
use crate::utils::collapse_repeated_spaces;
use hare_plugin_api::{
    CachedCandidateData, ExecutionTarget, MatchTier, ScoredCandidate, SearchCandidate,
};
use std::collections::HashSet;

/// 无引擎命中时 `StandardSearchModel` / `LaunchySearchModel` / `SkimSearchModel` 统一输出的明细描述。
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

/// `Strong` / `Weak` 场景下 `Bottom` 槽位最多容纳的动态触发项数量。
const STRONG_WEAK_BOTTOM_CAP: usize = 2;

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
    /// 插入第 1 条普通候选之后、第 2 条普通候选之前。
    AfterStrong,
    /// 置于默认搜索列表尾部。
    Bottom,
    /// 彻底隐藏，不展示给用户。
    Hidden,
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
        } else if HISTORY_ADD_DETAIL_DESCS.contains(&detail.description.as_str()) {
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

/// 归一化用于客观关键词比对的字符串（去首尾空白 + 小写 + 折叠连续空格）。
pub(crate) fn normalize_keyword(input: &str) -> String {
    collapse_repeated_spaces(&input.trim().to_lowercase())
}

/// 去除字符串中的所有空白字符，用于连续前缀比较（如 `"visual studio code"` 与 `"visualstudiocode"`）。
fn strip_whitespace(input: &str) -> String {
    input.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 按 spec §5.2 对默认搜索结果判定引擎无关的客观置信度（`Strong` / `Weak` / `Miss`）。
///
/// 去重语义：仅剔除 `target` 为 `ExecutionTarget::Plugin(id)` 且 `id` 在 `matched_dynamic_plugin_ids`
/// 中的静态候选；未命中动态规则的其他 `Panel` 插件静态候选照常参与 `top1` 选拔与置信度判定。
pub(crate) fn classify_search_confidence(
    raw_query: &str,
    scored: &[ScoredCandidate],
    cached: &CachedCandidateData,
    matched_dynamic_plugin_ids: &HashSet<&str>,
) -> SearchConfidence {
    let q = normalize_keyword(raw_query);
    if q.is_empty() {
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

    let keywords_norm: Vec<String> = top1_candidate
        .keywords
        .iter()
        .map(|kw| normalize_keyword(kw))
        .filter(|kw| !kw.is_empty())
        .collect();

    // 1. Strong：精确匹配 / 单字符保护 / >=2 字符前缀匹配 / 强历史亲和（且存在有效引擎匹配）
    if keywords_norm.iter().any(|kw| kw == &q) {
        return SearchConfidence::Strong;
    }

    let q_char_len = q.chars().count();
    if q_char_len == 1 {
        if keywords_norm.iter().any(|kw| kw.starts_with(&q)) {
            return SearchConfidence::Strong;
        }
    } else {
        let q_compact = strip_whitespace(&q);
        if keywords_norm
            .iter()
            .any(|kw| kw.starts_with(&q) || strip_whitespace(kw).starts_with(&q_compact))
        {
            return SearchConfidence::Strong;
        }
    }

    if has_positive_query_affinity(top1_scored) && has_valid_engine_match(top1_scored) {
        return SearchConfidence::Strong;
    }

    // 2. Weak：引擎实际产出了匹配，且满足子串包含或 >= 50% 词元字符覆盖率
    if !has_valid_engine_match(top1_scored) {
        return SearchConfidence::Miss;
    }

    if keywords_norm.iter().any(|kw| kw.contains(&q)) {
        return SearchConfidence::Weak;
    }

    let tokens: Vec<&str> = q.split_whitespace().collect();
    let total_non_ws: usize = tokens.iter().map(|tok| tok.chars().count()).sum();
    let matched_chars: usize = tokens
        .iter()
        .filter(|tok| keywords_norm.iter().any(|kw| kw.contains(**tok)))
        .map(|tok| tok.chars().count())
        .sum();
    if total_non_ws > 0 && matched_chars * 2 >= total_non_ws {
        return SearchConfidence::Weak;
    }

    // 3. Miss
    SearchConfidence::Miss
}

/// 根据 spec §5.4 二维裁决表计算单条动态触发项应放置的槽位。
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

        (MatchTier::Fallback, SearchConfidence::Strong) => TriggerSlot::Hidden,
        (MatchTier::Fallback, SearchConfidence::Weak) => {
            if is_paste && raw_char_len >= PASTE_PROMOTION_MIN_CHARS {
                TriggerSlot::Top
            } else {
                TriggerSlot::Bottom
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
/// 约束：
/// - 仅剔除命中动态规则的 `Panel` 插件静态项（`ExecutionTarget::Plugin`）；
/// - `Strong` / `Weak` 保留普通高分可见性：`Top`（<=2）→ 首位普通候选 → `AfterStrong` → 其余普通候选 → `Bottom`（<=2）；
/// - `Miss` 且至少命中 1 条动态触发项时，`Top` 最多保留 4 条并过滤引擎零分无匹配静态候选；无动态命中则保持原有列表不变。
pub fn arbitrate_results(
    raw_query: &str,
    is_paste: bool,
    scored: Vec<ScoredCandidate>,
    cached: &CachedCandidateData,
    dynamic_triggers: Vec<ResolvedTriggerCandidate>,
    feedback: &TriggerFeedbackStore,
    top_k: usize,
) -> ArbitratedList {
    let matched_dynamic_plugin_ids: HashSet<&str> = dynamic_triggers
        .iter()
        .map(|trigger| trigger.plugin_id.as_str())
        .collect();

    let mut static_candidates: Vec<ScoredCandidate> = scored
        .into_iter()
        .filter(|s| {
            cached
                .get_candidate(s.candidate_id)
                .is_some_and(|cand| !is_excluded_panel_static(cand, &matched_dynamic_plugin_ids))
        })
        .collect();

    let confidence = classify_search_confidence(
        raw_query,
        &static_candidates,
        cached,
        &matched_dynamic_plugin_ids,
    );

    if dynamic_triggers.is_empty() {
        static_candidates.truncate(top_k);
        return ArbitratedList {
            confidence,
            entries: static_candidates
                .into_iter()
                .map(ArbitratedEntry::Static)
                .collect(),
            top_dynamic_plugin_id: None,
        };
    }

    let normalized_query = normalize_keyword(raw_query);
    let raw_char_len = raw_query.chars().count();

    let mut top = Vec::new();
    let mut after_strong = Vec::new();
    let mut bottom = Vec::new();

    for trigger in dynamic_triggers {
        let override_kind = feedback.query_override(&normalized_query, &trigger.plugin_id);
        let slot = assign_slot(
            trigger.effective_tier,
            confidence,
            is_paste,
            raw_char_len,
            override_kind,
        );
        if slot == TriggerSlot::Hidden {
            continue;
        }
        let affinity = feedback.affinity_score(&trigger.plugin_id, &trigger.rule_id);
        let ranked = RankedTrigger {
            candidate: trigger,
            affinity,
        };
        match slot {
            TriggerSlot::Top => top.push(ranked),
            TriggerSlot::AfterStrong => after_strong.push(ranked),
            TriggerSlot::Bottom => bottom.push(ranked),
            TriggerSlot::Hidden => unreachable!("Hidden 槽位已在上方过滤"),
        }
    }

    top.sort_by(compare_ranked_trigger);
    after_strong.sort_by(compare_ranked_trigger);
    bottom.sort_by(compare_ranked_trigger);

    let mut entries = Vec::new();
    if top_k > 0 {
        if confidence == SearchConfidence::Miss {
            top.truncate(MISS_TOP_CAP.min(top_k));
            if !top.is_empty() {
                static_candidates.retain(has_valid_engine_match);
            }
            for item in top {
                entries.push(ArbitratedEntry::Dynamic(item.candidate));
            }
            let remaining = top_k.saturating_sub(entries.len());
            for item in static_candidates.into_iter().take(remaining) {
                entries.push(ArbitratedEntry::Static(item));
            }
        } else {
            if top.len() > STRONG_WEAK_TOP_CAP {
                for overflow in top.drain(STRONG_WEAK_TOP_CAP..) {
                    if overflow.candidate.effective_tier == MatchTier::Fallback {
                        bottom.push(overflow);
                    } else {
                        after_strong.push(overflow);
                    }
                }
                after_strong.sort_by(compare_ranked_trigger);
                bottom.sort_by(compare_ranked_trigger);
            }
            bottom.truncate(STRONG_WEAK_BOTTOM_CAP);

            let top_take = top.len().min(top_k);
            let mut remaining = top_k.saturating_sub(top_take);
            let first_static_take = usize::from(!static_candidates.is_empty() && remaining > 0);
            remaining = remaining.saturating_sub(first_static_take);
            let after_take = after_strong.len().min(remaining);
            remaining = remaining.saturating_sub(after_take);
            let bottom_take = bottom.len().min(remaining);
            remaining = remaining.saturating_sub(bottom_take);
            let rest_static_take = static_candidates
                .len()
                .saturating_sub(first_static_take)
                .min(remaining);

            let mut static_iter = static_candidates.into_iter();
            for item in top.into_iter().take(top_take) {
                entries.push(ArbitratedEntry::Dynamic(item.candidate));
            }
            if first_static_take > 0 {
                if let Some(first_static) = static_iter.next() {
                    entries.push(ArbitratedEntry::Static(first_static));
                }
            }
            for item in after_strong.into_iter().take(after_take) {
                entries.push(ArbitratedEntry::Dynamic(item.candidate));
            }
            for item in static_iter.take(rest_static_take) {
                entries.push(ArbitratedEntry::Static(item));
            }
            for item in bottom.into_iter().take(bottom_take) {
                entries.push(ArbitratedEntry::Dynamic(item.candidate));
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
    use super::{arbitrate_results, classify_search_confidence, ArbitratedEntry, SearchConfidence};
    use crate::plugin_framework::trigger_feedback::TriggerFeedbackStore;
    use crate::plugin_framework::trigger_matcher::ResolvedTriggerCandidate;
    use hare_plugin_api::services::IconRequest;
    use hare_plugin_api::{
        CachedCandidateData, ExecutionTarget, MatchTier, PluginMode, ScoreDetail, ScoreDetailKind,
        ScoredCandidate, SearchCandidate, TriggerAction, TriggerActionBehavior,
    };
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
                description: "测试引擎分".to_string(),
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
                description: "固定偏移(无匹配)".to_string(),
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

        // (Strict, Strong) -> Top; (Ambiguous, Strong) -> AfterStrong; (Fallback, Strong) -> Hidden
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
            vec!["D:p.strict", "S:1", "D:p.ambig", "S:2"],
            "Strong 下 Strict 进 Top，Ambiguous 紧随 S:1 后进 AfterStrong，Fallback 彻底隐藏"
        );

        // (Fallback, Strong) 即使在 is_paste && len >= 8 时也绝不打破隐藏规则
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
            vec!["S:1", "S:2"],
            "Strong 下即使粘贴长文本也必须隐藏 Fallback"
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
                    description: "测试引擎分".to_string(),
                    kind: ScoreDetailKind::Add,
                },
                ScoreDetail {
                    score: 6.9,
                    weight: 3.0,
                    description: "查询亲和分数".to_string(),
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
                    description: "固定偏移(无匹配)".to_string(),
                    kind: ScoreDetailKind::Add,
                },
                ScoreDetail {
                    score: 6.9,
                    weight: 3.0,
                    description: "查询亲和分数".to_string(),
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

        // 非粘贴：(Strict, Weak)->Top, (Ambiguous, Weak)->Top, (Fallback, Weak)->Bottom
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
            vec!["D:p.strict", "D:p.ambig", "S:1", "S:2", "D:p.fallback"],
            "Weak 非粘贴下 Strict/Ambiguous 进 Top，Fallback 进 Bottom"
        );

        // 粘贴短串（len < 8）：Fallback 仍在 Bottom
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
        assert_eq!(tags, vec!["S:1", "S:2", "D:p.fallback"]);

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

        // Strong/Weak 名额上限：Top <= 2（溢出顺延至 AfterStrong/Bottom）、Bottom <= 2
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
            vec!["D:p.s1", "D:p.s2", "S:1", "D:p.a3", "S:2", "D:p.f1", "D:p.f2",],
            "Top 最多 2 条，第 3 条 Ambiguous 顺延至 AfterStrong；Bottom 最多 2 条"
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

        // 1. 用户搜 "clipboard"：未命中动态规则的 Panel 插件 com.ex.clipboard 必须计入 Strong，translator (Fallback) 隐藏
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
        assert_eq!(result.entries.len(), 2);
        match &result.entries[0] {
            ArbitratedEntry::Static(s) => assert_eq!(s.candidate_id, 1, "clipboard 应稳居首位"),
            ArbitratedEntry::Dynamic(d) => panic!("translator 不得抢占首位: {}", d.plugin_id),
        }
        assert!(
            !result.entries.iter().any(
                |e| matches!(e, ArbitratedEntry::Dynamic(d) if d.plugin_id == "com.ex.translator")
            ),
            "Strong 下 Fallback 必须彻底隐藏"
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
}
