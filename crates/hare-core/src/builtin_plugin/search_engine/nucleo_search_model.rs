use async_trait::async_trait;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::{
    CandidateArbiterSignals, CandidateIndex, CandidateIndexEntry, HighlightSpan, QueryRevisionGate,
    ScoreDetail, ScoreDetailKind, ScoredCandidate, SearchEngine,
};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use std::borrow::Cow;
use std::sync::Arc;

use crate::plugin_framework::builtin_registry::SearchEngineEntry;

/// `nucleo-matcher 0.3.1` 的 `MAX_PREFIX_BONUS`（单字符快路径会跳过 `prefer_prefix`，需在此补齐）。
const SINGLE_CHAR_PREFIX_BONUS: u32 = 8;

/// 构造面向桌面启动器场景的局部无锁 `Matcher`（开启 `prefer_prefix` 以优先前缀命中）。
fn launcher_matcher() -> Matcher {
    let mut config = Config::DEFAULT;
    config.prefer_prefix = true;
    Matcher::new(config)
}

/// Nucleo 搜索引擎
///
/// 基于 `nucleo-matcher` Smith-Waterman 模糊匹配算法的评分策略，支持智能大小写、
/// Unicode 归一化、多词空白分词以及驼峰/分隔符词边界加权。
/// 每次查询在栈/局部作用域内构造无锁 `Matcher` 与复用缓冲，并发查询零锁争用。
pub struct NucleoSearchModel {
    core: ComponentCore,
}

impl NucleoSearchModel {
    /// 创建 `NucleoSearchModel` 实例（默认禁用，优先级 20）。
    pub fn new() -> Self {
        Self {
            core: ComponentCore::new(
                "nucleo-search-model".to_string(),
                t_key!("nucleo-search-model", "name").to_string(),
                t_key!("nucleo-search-model", "description").to_string(),
                ComponentType::SearchEngine,
                20,
            ),
        }
    }
}

impl Default for NucleoSearchModel {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Configurable for NucleoSearchModel {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![]
    }

    fn default_enabled(&self) -> bool {
        false
    }
}

#[async_trait]
impl SearchEngine for NucleoSearchModel {
    /// 批量计算候选项与查询的匹配分数及调试明细。
    ///
    /// 参数：`index` - 轻量化候选索引快照；`query` - 用户查询字符串。
    /// 返回：按原始候选顺序排列的 `ScoredCandidate` 列表。
    async fn calculate_scores(&self, index: &CandidateIndex, query: &str) -> Vec<ScoredCandidate> {
        if query.trim().is_empty() {
            return index
                .entries
                .iter()
                .map(unmatched_scored_candidate)
                .collect();
        }
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let single_char_query = query_single_folded_char(query);
        let mut matcher = launcher_matcher();
        let mut char_buf = Vec::new();
        let mut fold_buf = Vec::new();
        let mut scored = Vec::with_capacity(index.entries.len());
        for (idx, candidate) in index.entries.iter().enumerate() {
            scored.push(calculate_nucleo_score(
                &pattern,
                single_char_query.as_deref(),
                &mut matcher,
                &mut char_buf,
                &mut fold_buf,
                candidate,
            ));
            // 每处理 256 个候选项让出合作式预算，防止大索引打分长时间独占 Tokio 工作线程。
            if (idx + 1) & 255 == 0 {
                tokio::task::consume_budget().await;
            }
        }
        scored
    }

    /// 热路径快速打分：零 `detailed_score` 分配、产出 `CandidateArbiterSignals`，
    /// 无锁局部 `Matcher` 并每 256 条检查 `QueryRevisionGate` 协作取消。
    ///
    /// 参数：`index` - 候选索引快照；`query` - 用户查询词；`gate` - 可选世代取消闸门。
    /// 返回：未取消时返回 `(得分列表, 裁决信号列表)`，已被新查询取代时返回 `None`。
    async fn calculate_scores_fast(
        &self,
        index: &CandidateIndex,
        query: &str,
        gate: Option<&QueryRevisionGate>,
    ) -> Option<(Vec<ScoredCandidate>, Vec<CandidateArbiterSignals>)> {
        if gate.is_some_and(|g| !g.is_current()) {
            return None;
        }
        if query.trim().is_empty() {
            let scored = index
                .entries
                .iter()
                .map(|c| ScoredCandidate {
                    candidate_id: c.id,
                    score: c.bias,
                    detailed_score: Vec::new(),
                })
                .collect();
            let signals = vec![CandidateArbiterSignals::default(); index.entries.len()];
            return Some((scored, signals));
        }

        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let single_char_query = query_single_folded_char(query);
        let mut matcher = launcher_matcher();
        let mut char_buf = Vec::new();
        let mut fold_buf = Vec::new();
        let mut scored = Vec::with_capacity(index.entries.len());
        let mut signals = Vec::with_capacity(index.entries.len());

        for (idx, candidate) in index.entries.iter().enumerate() {
            let (item, signal) = calculate_nucleo_score_fast(
                &pattern,
                single_char_query.as_deref(),
                &mut matcher,
                &mut char_buf,
                &mut fold_buf,
                candidate,
            );
            scored.push(item);
            signals.push(signal);
            if (idx + 1) & 255 == 0 {
                if gate.is_some_and(|g| !g.is_current()) {
                    return None;
                }
                tokio::task::consume_budget().await;
                if gate.is_some_and(|g| !g.is_current()) {
                    return None;
                }
            }
        }
        Some((scored, signals))
    }

    /// 计算候选项标题在当前查询词下的高亮区间（仅 Phase-2 Top-K 投影阶段调用）。
    ///
    /// 优先使用 `nucleo_matcher::Pattern::indices` 提取原文字符下标并转换为 UTF-8 字节区间；
    /// 当原文未命中（例如 CJK 标题经拼音查询命中）时，回落 `filesearch_core::highlight::highlight_pinyin_spans`。
    fn highlight_title(&self, title: &str, query: &str) -> Vec<HighlightSpan> {
        let trimmed = query.trim();
        if title.is_empty() || trimmed.is_empty() {
            return Vec::new();
        }
        let pattern = Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart);
        let mut matcher = launcher_matcher();
        let mut char_buf = Vec::new();
        let haystack = Utf32Str::new(title, &mut char_buf);
        let mut indices = Vec::new();
        if pattern
            .indices(haystack, &mut matcher, &mut indices)
            .is_some()
            && !indices.is_empty()
        {
            let spans =
                crate::plugin_framework::highlight::indices_to_highlight_spans(title, &indices);
            if !spans.is_empty() {
                return spans;
            }
        }
        filesearch_core::highlight::highlight_pinyin_spans(title, trimmed)
            .into_iter()
            .map(|s| HighlightSpan {
                start: s.start,
                end: s.end,
            })
            .collect()
    }
}

/// 构造无匹配候选项的调试得分结果（仅保留 `bias` 并标记 `"固定偏移(无匹配)"`）。
fn unmatched_scored_candidate(candidate: &CandidateIndexEntry) -> ScoredCandidate {
    ScoredCandidate {
        candidate_id: candidate.id,
        score: candidate.bias,
        detailed_score: vec![ScoreDetail {
            score: candidate.bias,
            weight: 1.0,
            description: Cow::Borrowed("固定偏移(无匹配)"),
            kind: ScoreDetailKind::Add,
        }],
    }
}

/// 若查询仅含 1 个非空白字符，返回其 `fold` 折叠结果，用于补齐 `nucleo-matcher 0.3.1` 单字符快路径漏加的前缀奖励。
fn query_single_folded_char(query: &str) -> Option<String> {
    let trimmed = query.trim();
    let mut chars = trimmed.chars();
    let _first = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(super::fold_owned(trimmed))
}

/// 评估候选在 `nucleo-matcher` 下的最高正原始匹配分（不含 `bias`）；无匹配或分值为 0 时返回 `None`。
fn evaluate_nucleo_best_match(
    pattern: &Pattern,
    single_char_query: Option<&str>,
    matcher: &mut Matcher,
    char_buf: &mut Vec<char>,
    fold_buf: &mut Vec<u8>,
    candidate: &CandidateIndexEntry,
) -> Option<u32> {
    let mut best_score: Option<u32> = None;
    for keyword in &candidate.keywords {
        char_buf.clear();
        let haystack = Utf32Str::new(keyword, char_buf);
        if let Some(mut raw_score) = pattern.score(haystack, matcher)
            && raw_score > 0
        {
            // `nucleo-matcher 0.3.1` 单字符快路径绕过 `prefer_prefix`；此处仅对单字符前缀命中补齐等价奖励。
            if let Some(q_folded) = single_char_query
                && super::fold_to_str(keyword, fold_buf).starts_with(q_folded)
            {
                raw_score = raw_score.saturating_add(SINGLE_CHAR_PREFIX_BONUS);
            }
            best_score = Some(best_score.map_or(raw_score, |prev| prev.max(raw_score)));
        }
    }
    best_score
}

/// 热路径计算单个候选项的 Nucleo 模糊匹配分数与裁决信号（零 `detailed_score` 堆分配）。
///
/// 参数：`pattern` - 已解析模式；`single_char_query` - 单字符折叠查询（若适用）；`matcher` - 局部无锁匹配器；
///       `char_buf` - 复用字符缓冲；`fold_buf` - 复用折叠缓冲；`candidate` - 候选索引条目。
/// 返回：`(ScoredCandidate, CandidateArbiterSignals)`，分数与 `calculate_nucleo_score` 等价。
fn calculate_nucleo_score_fast(
    pattern: &Pattern,
    single_char_query: Option<&str>,
    matcher: &mut Matcher,
    char_buf: &mut Vec<char>,
    fold_buf: &mut Vec<u8>,
    candidate: &CandidateIndexEntry,
) -> (ScoredCandidate, CandidateArbiterSignals) {
    let Some(raw_score) = evaluate_nucleo_best_match(
        pattern,
        single_char_query,
        matcher,
        char_buf,
        fold_buf,
        candidate,
    ) else {
        return (
            ScoredCandidate {
                candidate_id: candidate.id,
                score: candidate.bias,
                detailed_score: Vec::new(),
            },
            CandidateArbiterSignals::default(),
        );
    };

    let raw_score_f = f64::from(raw_score);
    let final_score = if candidate.bias.abs() > f64::EPSILON {
        raw_score_f + candidate.bias
    } else {
        raw_score_f
    };
    (
        ScoredCandidate {
            candidate_id: candidate.id,
            score: final_score,
            detailed_score: Vec::new(),
        },
        CandidateArbiterSignals {
            has_valid_engine_match: final_score.is_finite() && raw_score > 0,
            has_positive_query_affinity: false,
        },
    )
}

/// 计算单个候选项的 Nucleo 模糊匹配分数与明细。
///
/// 参数：`pattern` - 已解析模式；`single_char_query` - 单字符折叠查询（若适用）；`matcher` - 局部无锁匹配器；
///       `char_buf` - 复用字符缓冲；`fold_buf` - 复用折叠缓冲；`candidate` - 候选索引条目。
/// 返回：含评分明细的 `ScoredCandidate`。
fn calculate_nucleo_score(
    pattern: &Pattern,
    single_char_query: Option<&str>,
    matcher: &mut Matcher,
    char_buf: &mut Vec<char>,
    fold_buf: &mut Vec<u8>,
    candidate: &CandidateIndexEntry,
) -> ScoredCandidate {
    let Some(raw_score) = evaluate_nucleo_best_match(
        pattern,
        single_char_query,
        matcher,
        char_buf,
        fold_buf,
        candidate,
    ) else {
        return unmatched_scored_candidate(candidate);
    };

    let raw_score_f = f64::from(raw_score);
    let mut final_score = raw_score_f;
    let mut details = Vec::with_capacity(2);
    details.push(ScoreDetail {
        score: raw_score_f,
        weight: 1.0,
        description: Cow::Borrowed("Nucleo 模糊匹配分"),
        kind: ScoreDetailKind::Add,
    });

    if candidate.bias.abs() > f64::EPSILON {
        details.push(ScoreDetail {
            score: candidate.bias,
            weight: 1.0,
            description: Cow::Borrowed("固定偏移"),
            kind: ScoreDetailKind::Add,
        });
        final_score += candidate.bias;
    }

    ScoredCandidate {
        candidate_id: candidate.id,
        score: final_score,
        detailed_score: details,
    }
}

/// 构造 `NucleoSearchModel` 供内置组件注册表装配。
pub(crate) fn build_nucleo_search_model() -> (Arc<dyn Configurable>, Arc<dyn SearchEngine>) {
    let engine: Arc<dyn SearchEngine> = Arc::new(NucleoSearchModel::new());
    let configurable: Arc<dyn Configurable> = engine.clone();
    (configurable, engine)
}

::inventory::submit! {
    SearchEngineEntry {
        component_id: "nucleo-search-model",
        priority: 20,
        factory: build_nucleo_search_model,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_framework::{SearchConfidence, TriggerFeedbackStore, arbitrate_results};
    use hare_plugin_api::services::IconRequest;
    use hare_plugin_api::{
        CachedCandidateData, CandidateIndexEntry, ExecutionTarget, SearchCandidate,
    };

    fn entry(id: u64, name: &str, keywords: &[&str], bias: f64) -> CandidateIndexEntry {
        CandidateIndexEntry {
            id,
            name: name.to_string(),
            target: ExecutionTarget::Path(format!("app-{id}.exe")),
            keywords: keywords.iter().map(|k| k.to_string()).collect(),
            bias,
        }
    }

    fn search_candidate(name: &str, keywords: &[&str], bias: f64) -> SearchCandidate {
        SearchCandidate {
            id: 0,
            name: name.to_string(),
            icon: IconRequest::Path(format!("{name}.exe")),
            target: ExecutionTarget::Path(format!("{name}.exe")),
            keywords: keywords.iter().map(|k| k.to_string()).collect(),
            bias,
            trigger_keywords: Vec::new(),
        }
    }

    /// 验证 `nucleo-matcher` 优先奖励词边界/驼峰缩写，并产出精确的 `'V'`、`'S'`、`'C'` 字节高亮区间。
    #[tokio::test]
    async fn nucleo_prefers_word_and_camelcase_boundaries_and_highlights_indices() {
        let model = NucleoSearchModel::new();
        let index = CandidateIndex {
            version: 1,
            entries: vec![
                entry(1, "avscanner", &["avscanner"], 0.0),
                entry(2, "Visual Studio Code", &["Visual Studio Code"], 0.0),
            ],
        };

        let scores = model.calculate_scores(&index, "vsc").await;
        assert_eq!(scores.len(), 2);
        assert!(
            scores[1].score > scores[0].score,
            "\"vsc\" 应让 \"Visual Studio Code\" ({}) 高于 \"avscanner\" ({})",
            scores[1].score,
            scores[0].score
        );

        let title = "Visual Studio Code";
        let spans = model.highlight_title(title, "vsc");
        let pieces: Vec<&str> = spans
            .iter()
            .map(|s| &title[s.start as usize..s.end as usize])
            .collect();
        assert_eq!(pieces, vec!["V", "S", "C"]);
    }

    /// 验证快速路径与全量路径分数一致，且仅靠 `bias = 500.0` 的未匹配候选在裁决器下判为 `SearchConfidence::Miss`。
    #[tokio::test]
    async fn nucleo_fast_path_matches_calculate_scores_and_arbiter_miss_on_bias_only() {
        let model = NucleoSearchModel::new();
        let mut cache = CachedCandidateData::new();
        cache.add_candidate(search_candidate("Notepad", &["Notepad"], 500.0));
        cache.add_candidate(search_candidate(
            "Visual Studio Code",
            &["Visual Studio Code"],
            0.0,
        ));
        let index = cache.to_index();

        let full = model.calculate_scores(&index, "zzzzzz").await;
        let (fast, signals) = model
            .calculate_scores_fast(&index, "zzzzzz", None)
            .await
            .expect("无取消时 fast path 应返回 Some");

        assert_eq!(full.len(), 2);
        assert_eq!(fast.len(), 2);
        assert_eq!(signals.len(), 2);

        for ((f, fa), sig) in full.iter().zip(fast.iter()).zip(signals.iter()) {
            assert_eq!(f.candidate_id, fa.candidate_id);
            assert!(fa.detailed_score.is_empty());
            assert!((f.score - fa.score).abs() < 1e-9);
            assert!(
                f.detailed_score
                    .iter()
                    .any(|d| d.description == "固定偏移(无匹配)"),
                "未匹配候选应发出 \"固定偏移(无匹配)\"，实际: {:?}",
                f.detailed_score
            );
            assert!(!sig.has_valid_engine_match);
        }
        assert!((full[0].score - 500.0).abs() < 1e-9);

        let feedback = TriggerFeedbackStore::new();
        let arbitrated =
            arbitrate_results("zzzzzz", false, full, &cache, Vec::new(), &feedback, 10);
        assert_eq!(arbitrated.confidence, SearchConfidence::Miss);
    }

    /// 验证 `highlight_title` 在原文未命中但属于中文拼音查询时回落汉字级拼音高亮。
    #[test]
    fn nucleo_highlight_falls_back_to_pinyin_for_cjk_titles() {
        let model = NucleoSearchModel::new();
        let title = "微信";
        let spans = model.highlight_title(title, "wx");
        let pieces: Vec<&str> = spans
            .iter()
            .map(|s| &title[s.start as usize..s.end as usize])
            .collect();
        assert_eq!(pieces, vec!["微信"]);
    }
}
