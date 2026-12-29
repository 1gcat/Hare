use async_trait::async_trait;
use fuzzy_matcher::FuzzyMatcher;
use fuzzy_matcher::skim::SkimMatcherV2;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::{
    CandidateArbiterSignals, CandidateIndex, CandidateIndexEntry, QueryRevisionGate, ScoreDetail,
    ScoreDetailKind, ScoredCandidate, SearchEngine,
};
use parking_lot::RwLock;
use std::borrow::Cow;

/// 判定有效引擎基础分严格大于零的浮点容差（与 `intent_arbiter` 保持一致）。
const ENGINE_BASE_EPSILON: f64 = 1e-9;

/// Skim 搜索引擎
///
/// 基于 Skim 模糊匹配算法的评分策略，使用 SkimMatcherV2 进行模糊匹配。
/// 适用于需要灵活模糊匹配的场景。
pub struct SkimSearchModel {
    core: ComponentCore,
    matcher: RwLock<SkimMatcherV2>,
}

impl SkimSearchModel {
    pub fn new() -> Self {
        SkimSearchModel {
            core: ComponentCore::new(
                "skim-search-model".to_string(),
                "Skim 搜索引擎".to_string(),
                "基于 Skim 的高性能模糊匹配引擎".to_string(),
                ComponentType::SearchEngine,
                20,
            ),
            matcher: RwLock::new(SkimMatcherV2::default()),
        }
    }
}

impl Default for SkimSearchModel {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Configurable for SkimSearchModel {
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
impl SearchEngine for SkimSearchModel {
    /// 批量计算候选项与查询的匹配分数
    ///
    /// # Arguments
    /// * `index` - 轻量化候选索引快照
    /// * `query` - 用户输入的搜索字符串
    ///
    /// # Returns
    /// * 按原始数据排列的 `ScoredCandidate` 列表
    async fn calculate_scores(&self, index: &CandidateIndex, query: &str) -> Vec<ScoredCandidate> {
        let input_len = query.chars().count();
        let matcher = self.matcher.read();
        index
            .entries
            .iter()
            .map(|candidate| calculate_skim_score(&matcher, candidate, query, input_len))
            .collect()
    }

    /// 热路径快速打分：零 `detailed_score` 分配、产出 `CandidateArbiterSignals`，
    /// 按 256 条分块释放读锁并检查 `QueryRevisionGate` 协作取消。
    async fn calculate_scores_fast(
        &self,
        index: &CandidateIndex,
        query: &str,
        gate: Option<&QueryRevisionGate>,
    ) -> Option<(Vec<ScoredCandidate>, Vec<CandidateArbiterSignals>)> {
        if gate.is_some_and(|g| !g.is_current()) {
            return None;
        }
        let input_len = query.chars().count();
        let mut scored = Vec::with_capacity(index.entries.len());
        let mut signals = Vec::with_capacity(index.entries.len());

        let mut chunks = index.entries.chunks(256).peekable();
        while let Some(chunk) = chunks.next() {
            {
                let matcher = self.matcher.read();
                for candidate in chunk {
                    let (item, signal) =
                        calculate_skim_score_fast(&matcher, candidate, query, input_len);
                    scored.push(item);
                    signals.push(signal);
                }
            }
            if chunks.peek().is_some() {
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
}

/// 评估候选在 Skim 算法下的最高原始匹配分（不含 `bias`）；无匹配或分值 `<= -10000` 返回 `None`。
fn evaluate_skim_best_match(
    matcher: &SkimMatcherV2,
    candidate: &CandidateIndexEntry,
    user_input: &str,
    input_len: usize,
) -> Option<f64> {
    let mut best_score: f64 = -10000.0;
    let mut matched = false;

    for keyword in &candidate.keywords {
        if keyword.chars().count() < input_len {
            continue;
        }
        if let Some(s) = matcher.fuzzy_match(keyword, user_input) {
            let fuzzy_score = s as f64;
            if fuzzy_score > best_score {
                best_score = fuzzy_score;
                matched = true;
            }
        }
    }

    matched.then_some(best_score)
}

/// 热路径计算单个候选项的 Skim 模糊匹配分数与裁决信号（零 `detailed_score` 堆分配）。
///
/// 参数：`matcher` - Skim 匹配器引用；`candidate` - 候选索引条目；`user_input` - 查询词；`input_len` - 查询字符数。
/// 返回：`(ScoredCandidate, CandidateArbiterSignals)`，分数与 `calculate_skim_score` 等价。
fn calculate_skim_score_fast(
    matcher: &SkimMatcherV2,
    candidate: &CandidateIndexEntry,
    user_input: &str,
    input_len: usize,
) -> (ScoredCandidate, CandidateArbiterSignals) {
    let Some(raw_score) = evaluate_skim_best_match(matcher, candidate, user_input, input_len)
    else {
        return (
            ScoredCandidate {
                candidate_id: candidate.id,
                score: candidate.bias,
                detailed_score: Vec::new(),
            },
            CandidateArbiterSignals::default(),
        );
    };

    let final_score = if candidate.bias.abs() > f64::EPSILON {
        raw_score + candidate.bias
    } else {
        raw_score
    };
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

/// 计算单个候选项的 Skim 模糊匹配分数
///
/// # Arguments
/// * `matcher` - Skim 模糊匹配器
/// * `candidate` - 轻量化候选索引条目
/// * `user_input` - 用户输入的搜索字符串
/// * `input_len` - 查询字符数
fn calculate_skim_score(
    matcher: &SkimMatcherV2,
    candidate: &CandidateIndexEntry,
    user_input: &str,
    input_len: usize,
) -> ScoredCandidate {
    let Some(raw_score) = evaluate_skim_best_match(matcher, candidate, user_input, input_len)
    else {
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

    let mut best_score = raw_score;
    let mut best_details = Vec::with_capacity(2);
    best_details.push(ScoreDetail {
        score: raw_score,
        weight: 1.0,
        description: Cow::Borrowed("Skim 模糊匹配分"),
        kind: ScoreDetailKind::Add,
    });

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

pub(crate) fn build_skim_search_model() -> (Arc<dyn Configurable>, Arc<dyn SearchEngine>) {
    let engine: Arc<dyn SearchEngine> = Arc::new(SkimSearchModel::new());
    let configurable: Arc<dyn Configurable> = engine.clone();
    (configurable, engine)
}

::inventory::submit! {
    SearchEngineEntry {
        component_id: "skim-search-model",
        priority: 20,
        factory: build_skim_search_model,
    }
}
