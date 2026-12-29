use async_trait::async_trait;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::{
    CandidateArbiterSignals, CandidateIndex, CandidateIndexEntry, HighlightSpan, QueryRevisionGate,
    ScoreDetail, ScoreDetailKind, ScoredCandidate, SearchEngine,
};
use std::borrow::Cow;
use std::collections::HashMap;

/// 判定有效引擎基础分严格大于零的浮点容差（与 `intent_arbiter` 保持一致）。
const ENGINE_BASE_EPSILON: f64 = 1e-9;

/// 这个文件是以LaunchyQT的搜索模型为基础进行的改造
/// 项目地址如下：https://github.com/samsonwang/LaunchyQt
/// 但是launchyqt是基于比较进行搜索的，而不是基于分数的
/// 所以我对这个搜索算法做了一些修改，从而可以适应当前的搜索框架
///
/// Launchy 搜索引擎
///
/// 基于 LaunchyQT 搜索算法的评分策略，将多级比较规则转化为数值分数。
///
/// 评分优先级：
/// 1. 精确匹配：获得最高的基础分
/// 2. 连续子串匹配：获得次高的基础分，匹配位置越靠前分数越高
/// 3. 子集匹配：用户输入的字符是程序名称的子集，获得较低的基础分
/// 4. 名称长度惩罚：作为微小的调整项，用于打破平局
pub struct LaunchySearchModel {
    core: ComponentCore,
}

impl LaunchySearchModel {
    pub fn new() -> Self {
        Self {
            core: ComponentCore::new(
                "launchy-search-model".to_string(),
                "Launchy 搜索引擎".to_string(),
                "兼容 Launchy 风格的搜索算法".to_string(),
                ComponentType::SearchEngine,
                10,
            ),
        }
    }
}

impl Default for LaunchySearchModel {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Configurable for LaunchySearchModel {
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
impl SearchEngine for LaunchySearchModel {
    /// 批量计算候选项与查询的匹配分数
    ///
    /// # Arguments
    /// * `index` - 轻量化候选索引快照
    /// * `query` - 用户输入的搜索字符串
    ///
    /// # Returns
    /// * 按原始数据排列的 `ScoredCandidate` 列表
    async fn calculate_scores(&self, index: &CandidateIndex, query: &str) -> Vec<ScoredCandidate> {
        let mut ctx = LaunchyQueryContext::new(query);
        index
            .entries
            .iter()
            .map(|candidate| calculate_launchy_score(candidate, &mut ctx))
            .collect()
    }

    /// 热路径快速打分：零 `detailed_score` 分配、产出 `CandidateArbiterSignals` 并每 256 条检查 `gate`。
    async fn calculate_scores_fast(
        &self,
        index: &CandidateIndex,
        query: &str,
        gate: Option<&QueryRevisionGate>,
    ) -> Option<(Vec<ScoredCandidate>, Vec<CandidateArbiterSignals>)> {
        if gate.is_some_and(|g| !g.is_current()) {
            return None;
        }
        let mut ctx = LaunchyQueryContext::new(query);
        let mut scored = Vec::with_capacity(index.entries.len());
        let mut signals = Vec::with_capacity(index.entries.len());
        for (idx, candidate) in index.entries.iter().enumerate() {
            let (item, signal) = calculate_launchy_score_fast(candidate, &mut ctx);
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
    fn highlight_title(&self, title: &str, query: &str) -> Vec<HighlightSpan> {
        crate::plugin_framework::highlight::highlight_folded_or_pinyin(title, query)
    }
}

/// Launchy 单次查询的预计算上下文与复用缓冲（仅限本文件内使用）。
///
/// 每次查询通过 `filesearch_core::fold` 折叠并切分字符一次，跨关键词复用字节折叠缓冲与字符计数表，
/// 消除逐关键词重复堆分配，同时按 Unicode 字符数进行位置惩罚与子集匹配，正确支持中文/CJK 与变音输入。
struct LaunchyQueryContext {
    /// 折叠后的用户输入（大小写与重音不敏感）。
    user_folded: String,
    /// 折叠后的用户输入字符列表。
    user_chars: Vec<char>,
    /// 跨关键词复用的字符频次统计缓冲。
    char_counts: HashMap<char, usize>,
    /// 跨关键词复用的字节折叠缓冲。
    keyword_fold_buf: Vec<u8>,
}

impl LaunchyQueryContext {
    /// 预计算单次查询的折叠串与字符切片。
    ///
    /// 参数：`user_input` - 原始用户查询字符串。
    /// 返回：可跨全部候选项复用的 `LaunchyQueryContext`。
    fn new(user_input: &str) -> Self {
        let user_folded = super::fold_owned(user_input);
        let user_chars: Vec<char> = user_folded.chars().collect();
        Self {
            user_folded,
            user_chars,
            char_counts: HashMap::new(),
            keyword_fold_buf: Vec::new(),
        }
    }
}

/// 单个候选项当前最优关键词的 Launchy 匹配档位（仅限本文件内使用）。
#[derive(Clone, Copy)]
enum LaunchyBestMatch {
    /// 精确匹配（大小写不敏感）。
    Exact {
        /// 名称长度加成。
        length_bonus: f64,
    },
    /// 连续子串匹配（携带按字符位置计算的位置惩罚与长度加成）。
    Contiguous {
        /// 字符位置惩罚值（非负）。
        position_penalty: f64,
        /// 名称长度加成。
        length_bonus: f64,
    },
    /// 字符多重集子集匹配（支持中文/CJK 与大小写不敏感）。
    Subset {
        /// 名称长度加成。
        length_bonus: f64,
    },
}

const EXACT_MATCH_BASE_SCORE: f64 = 100_000.0;
const CONTIGUOUS_MATCH_BASE_SCORE: f64 = 10_000.0;
const SUBSET_MATCH_BASE_SCORE: f64 = 1_000.0;

/// 评估候选在 Launchy 算法下的最优匹配分（不含 `bias`）与命中档位。
fn evaluate_launchy_best_match(
    candidate: &CandidateIndexEntry,
    ctx: &mut LaunchyQueryContext,
) -> Option<(f64, LaunchyBestMatch)> {
    let LaunchyQueryContext {
        user_folded,
        user_chars,
        char_counts,
        keyword_fold_buf,
    } = ctx;
    let user_char_count = user_chars.len();
    let mut best_score: f64 = -1.0;
    let mut best_match: Option<LaunchyBestMatch> = None;

    for keyword in &candidate.keywords {
        let keyword_folded = super::fold_to_str(keyword, keyword_fold_buf);
        let keyword_char_len = keyword_folded.chars().count();
        let length_bonus = 10.0 / (keyword_char_len as f64 + 1.0);

        let candidate_match = if keyword_folded == user_folded.as_str() {
            Some((
                EXACT_MATCH_BASE_SCORE + length_bonus,
                LaunchyBestMatch::Exact { length_bonus },
            ))
        } else if let Some(start_byte) = keyword_folded.find(user_folded.as_str()) {
            let char_pos = keyword_folded[..start_byte].chars().count();
            let position_penalty = (char_pos as f64) * 10.0;
            Some((
                CONTIGUOUS_MATCH_BASE_SCORE - position_penalty + length_bonus,
                LaunchyBestMatch::Contiguous {
                    position_penalty,
                    length_bonus,
                },
            ))
        } else {
            char_counts.clear();
            for c in keyword_folded.chars() {
                *char_counts.entry(c).or_insert(0) += 1;
            }

            let mut matched = 0usize;
            for &c in user_chars.iter() {
                if let Some(count) = char_counts.get_mut(&c)
                    && *count > 0
                {
                    matched += 1;
                    *count -= 1;
                }
            }

            if matched == user_char_count {
                Some((
                    SUBSET_MATCH_BASE_SCORE + length_bonus,
                    LaunchyBestMatch::Subset { length_bonus },
                ))
            } else {
                None
            }
        };

        if let Some((current_score, matched_kind)) = candidate_match
            && current_score > best_score
        {
            best_score = current_score;
            best_match = Some(matched_kind);
        }
    }

    best_match.map(|matched_kind| (best_score, matched_kind))
}

/// 热路径计算单个候选项的 Launchy 匹配分数与裁决信号（零 `detailed_score` 堆分配）。
///
/// 参数：`candidate` - 轻量化候选索引条目；`ctx` - 预计算的单次查询上下文与复用缓冲。
/// 返回：`(ScoredCandidate, CandidateArbiterSignals)`，分数与 `calculate_launchy_score` 等价。
fn calculate_launchy_score_fast(
    candidate: &CandidateIndexEntry,
    ctx: &mut LaunchyQueryContext,
) -> (ScoredCandidate, CandidateArbiterSignals) {
    if ctx.user_chars.is_empty() {
        return (
            ScoredCandidate {
                candidate_id: candidate.id,
                score: 0.0,
                detailed_score: Vec::new(),
            },
            CandidateArbiterSignals::default(),
        );
    }

    let Some((raw_score, _)) = evaluate_launchy_best_match(candidate, ctx) else {
        return (
            ScoredCandidate {
                candidate_id: candidate.id,
                score: candidate.bias,
                detailed_score: Vec::new(),
            },
            CandidateArbiterSignals::default(),
        );
    };

    let mut final_score = raw_score;
    if candidate.bias.abs() > f64::EPSILON {
        final_score += candidate.bias;
    }

    (
        ScoredCandidate {
            candidate_id: candidate.id,
            score: final_score,
            detailed_score: Vec::new(),
        },
        CandidateArbiterSignals {
            has_valid_engine_match: final_score.is_finite() && raw_score > ENGINE_BASE_EPSILON,
            has_positive_query_affinity: false,
        },
    )
}

/// 计算单个候选项的 Launchy 匹配分数
///
/// # Arguments
/// * `candidate` - 轻量化候选索引条目
/// * `ctx` - 预计算的单次查询上下文与复用缓冲
fn calculate_launchy_score(
    candidate: &CandidateIndexEntry,
    ctx: &mut LaunchyQueryContext,
) -> ScoredCandidate {
    if ctx.user_chars.is_empty() {
        return ScoredCandidate {
            candidate_id: candidate.id,
            score: 0.0,
            detailed_score: vec![ScoreDetail {
                score: 0.0,
                weight: 1.0,
                description: Cow::Borrowed("空输入"),
                kind: ScoreDetailKind::Add,
            }],
        };
    }

    let Some((mut best_score, best_match)) = evaluate_launchy_best_match(candidate, ctx) else {
        return ScoredCandidate {
            candidate_id: candidate.id,
            score: candidate.bias,
            detailed_score: vec![ScoreDetail {
                score: candidate.bias,
                weight: 1.0,
                description: Cow::Borrowed("固定偏移(无匹配)"),
                kind: ScoreDetailKind::Add,
            }],
        };
    };

    let mut best_details = match best_match {
        LaunchyBestMatch::Exact { length_bonus } => vec![
            ScoreDetail {
                score: EXACT_MATCH_BASE_SCORE,
                weight: 1.0,
                description: Cow::Borrowed("精确匹配"),
                kind: ScoreDetailKind::Add,
            },
            ScoreDetail {
                score: length_bonus,
                weight: 1.0,
                description: Cow::Borrowed("名称长度加成"),
                kind: ScoreDetailKind::Add,
            },
        ],
        LaunchyBestMatch::Contiguous {
            position_penalty,
            length_bonus,
        } => vec![
            ScoreDetail {
                score: CONTIGUOUS_MATCH_BASE_SCORE,
                weight: 1.0,
                description: Cow::Borrowed("连续子串匹配"),
                kind: ScoreDetailKind::Add,
            },
            ScoreDetail {
                score: -position_penalty,
                weight: 1.0,
                description: Cow::Borrowed("位置惩罚"),
                kind: ScoreDetailKind::Add,
            },
            ScoreDetail {
                score: length_bonus,
                weight: 1.0,
                description: Cow::Borrowed("名称长度加成"),
                kind: ScoreDetailKind::Add,
            },
        ],
        LaunchyBestMatch::Subset { length_bonus } => vec![
            ScoreDetail {
                score: SUBSET_MATCH_BASE_SCORE,
                weight: 1.0,
                description: Cow::Borrowed("子集匹配"),
                kind: ScoreDetailKind::Add,
            },
            ScoreDetail {
                score: length_bonus,
                weight: 1.0,
                description: Cow::Borrowed("名称长度加成"),
                kind: ScoreDetailKind::Add,
            },
        ],
    };

    if candidate.bias.abs() > f64::EPSILON {
        best_details.push(ScoreDetail {
            score: candidate.bias,
            weight: 1.0,
            description: Cow::Borrowed("固定偏移"),
            kind: ScoreDetailKind::Add,
        });
        best_score += candidate.bias;
    }

    ScoredCandidate {
        candidate_id: candidate.id,
        score: best_score,
        detailed_score: best_details,
    }
}

use crate::plugin_framework::builtin_registry::SearchEngineEntry;
use std::sync::Arc;

pub(crate) fn build_launchy_search_model() -> (Arc<dyn Configurable>, Arc<dyn SearchEngine>) {
    let engine: Arc<dyn SearchEngine> = Arc::new(LaunchySearchModel::new());
    let configurable: Arc<dyn Configurable> = engine.clone();
    (configurable, engine)
}

::inventory::submit! {
    SearchEngineEntry {
        component_id: "launchy-search-model",
        priority: 10,
        factory: build_launchy_search_model,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::{CandidateIndex, ExecutionTarget};

    fn entry(id: u64, keywords: &[&str]) -> CandidateIndexEntry {
        CandidateIndexEntry {
            id,
            name: keywords.first().copied().unwrap_or_default().to_string(),
            target: ExecutionTarget::Path(format!("app-{id}.exe")),
            keywords: keywords.iter().map(|k| k.to_string()).collect(),
            bias: 0.0,
        }
    }

    #[tokio::test]
    async fn cjk_subset_and_substring_use_char_counts_and_char_offsets() {
        let model = LaunchySearchModel::new();
        let index = CandidateIndex {
            version: 1,
            entries: vec![
                entry(1, &["微信支付"]),
                entry(2, &["系统设置"]),
                entry(3, &["Visual Studio"]),
            ],
        };

        // 1. 中文非连续子集匹配："微付" 必须命中 "微信支付"（旧实现按字节长度 6 != 2 会漏匹配）
        let subset_scores = model.calculate_scores(&index, "微付").await;
        assert!(
            subset_scores[0].score >= 1_000.0,
            "中文子集匹配应命中 1000+ 档位，实际: {}",
            subset_scores[0].score
        );
        assert!(
            subset_scores[0]
                .detailed_score
                .iter()
                .any(|d| d.description == "子集匹配")
        );

        // 2. 中文子串位置惩罚按字符索引计算："设置" 在 "系统设置" 中字符偏移为 2（惩罚 -20.0 而非字节偏移 -60.0）
        let sub_scores = model.calculate_scores(&index, "设置").await;
        let penalty = sub_scores[1]
            .detailed_score
            .iter()
            .find(|d| d.description == "位置惩罚")
            .expect("子串匹配应含位置惩罚明细");
        assert!(
            (penalty.score - (-20.0)).abs() < 1e-6,
            "中文子串位置惩罚应按字符偏移 2 计算为 -20.0，实际: {}",
            penalty.score
        );

        // 3. 大小写不敏感子集匹配："VS" 命中 "Visual Studio"
        let case_scores = model.calculate_scores(&index, "VS").await;
        assert!(
            case_scores[2].score >= 1_000.0,
            "大小写不敏感子集匹配应命中 1000+ 档位，实际: {}",
            case_scores[2].score
        );
    }

    #[tokio::test]
    async fn exact_outranks_substring_which_outranks_subset() {
        let model = LaunchySearchModel::new();
        let index = CandidateIndex {
            version: 1,
            entries: vec![
                entry(1, &["微信"]),
                entry(2, &["打开微信"]),
                entry(3, &["微电脑信息"]),
            ],
        };
        let scores = model.calculate_scores(&index, "微信").await;
        assert!(scores[0].score > scores[1].score);
        assert!(scores[1].score > scores[2].score);
        assert!(scores[2].score >= 1_000.0);
    }

    /// 复用 `filesearch_core::fold::fold` 后，无重音查询词应精确命中含变音符号的候选项。
    #[tokio::test]
    async fn diacritic_folded_query_matches_accented_candidate() {
        let model = LaunchySearchModel::new();
        let index = CandidateIndex {
            version: 1,
            entries: vec![
                entry(1, &["Café"]),
                entry(2, &["Über"]),
                entry(3, &["Notepad"]),
            ],
        };

        let cafe_scores = model.calculate_scores(&index, "cafe").await;
        assert!(
            cafe_scores[0].score >= 100_000.0,
            "\"cafe\" 应精确命中 \"Café\"，实际: {}",
            cafe_scores[0].score
        );

        let uber_scores = model.calculate_scores(&index, "uber").await;
        assert!(
            uber_scores[1].score >= 100_000.0,
            "\"uber\" 应精确命中 \"Über\"，实际: {}",
            uber_scores[1].score
        );
    }
}
