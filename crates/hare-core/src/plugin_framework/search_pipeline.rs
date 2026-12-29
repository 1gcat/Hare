use hare_plugin_api::{
    CandidateArbiterSignals, CandidateId, CandidateIndex, HighlightSpan, QueryRevisionGate,
    ScoreBooster, ScoredCandidate, SearchEngine,
};
use std::sync::Arc;

/// 意图裁决器前导窗口下限：`search_fast` 至少保留该条数候选，保证 Panel 去重与锚点计算有足够缓冲。
const ARBITER_WINDOW: usize = 16;

/// `SearchPipeline::search_fast` 的输出结果：Top-K 部分排序后的候选项及其意图裁决信号。
///
/// 使用范围：仅限 `hare-core` 插件框架内部（`SearchPipeline::search_fast` 产出，
/// `SessionDispatcher::evaluate_query` 与 `IntentArbiter` 消费）。
#[derive(Debug, Clone)]
pub(crate) struct FastSearchOutput {
    /// 按分数降序排列的 Top-K 有限分候选项（内置热路径下 `detailed_score` 为空向量）。
    pub candidates: Vec<ScoredCandidate>,
    /// 与 `candidates` 下标一一对应的意图裁决信号；为空表示上游为第三方组件，消费方回落解析 `detailed_score`。
    pub signals: Vec<CandidateArbiterSignals>,
}

/// 搜索管道：单一引擎打分 + 多个增强器顺序修正（与内置引擎/增强器进程内一致；
/// 第三方组件经 RemoteComponent 走 RPC，管道对组件来源无感知）。
/// 引擎可选：未启用任何搜索引擎时候选原样透传（零分），仅由增强器决定排序。
#[derive(Clone)]
pub struct SearchPipeline {
    engine: Option<Arc<dyn SearchEngine>>,
    boosters: Vec<Arc<dyn ScoreBooster>>,
    top_k: usize,
}

impl SearchPipeline {
    pub fn new(
        engine: Arc<dyn SearchEngine>,
        boosters: Vec<Arc<dyn ScoreBooster>>,
        top_k: usize,
    ) -> Self {
        Self {
            engine: Some(engine),
            boosters,
            top_k,
        }
    }

    /// 无引擎管道：候选透传（零分），排序完全由增强器决定。
    pub fn without_engine(boosters: Vec<Arc<dyn ScoreBooster>>, top_k: usize) -> Self {
        Self {
            engine: None,
            boosters,
            top_k,
        }
    }

    /// 预同步轻量化候选索引至当前启用的引擎与增强器（内置组件为空操作，远端组件经 `plugin/sync_candidates` 推送）。
    /// 参数：index - 宿主最新轻量化不可变候选索引。
    pub async fn sync_candidates(&self, index: &CandidateIndex) {
        let engine_fut = async {
            if let Some(engine) = &self.engine {
                engine.sync_candidates(index).await;
            }
        };
        let boosters_fut =
            futures_util::future::join_all(self.boosters.iter().map(|b| b.sync_candidates(index)));
        tokio::join!(engine_fut, boosters_fut);
    }

    /// 执行搜索并截断到 top_k。
    /// 参数：index - 轻量化候选索引；query - 已预处理的查询词。
    /// 返回：按分数降序排列、截断后的 ScoredCandidate 列表（已过滤 NaN/无穷大异常分数）。
    pub async fn search(&self, index: &CandidateIndex, query: &str) -> Vec<ScoredCandidate> {
        self.search_all(index, query)
            .await
            .into_iter()
            .take(self.top_k)
            .collect()
    }

    /// 执行全量搜索（不截断 top_k），供调试详情等需要观察完整排序的场景使用。
    /// 参数：index - 轻量化候选索引；query - 已预处理的查询词。
    /// 返回：按分数降序排列的完整 ScoredCandidate 列表（已过滤 NaN/无穷大异常分数）。
    pub async fn search_all(&self, index: &CandidateIndex, query: &str) -> Vec<ScoredCandidate> {
        let mut scored = match &self.engine {
            Some(engine) => engine.calculate_scores(index, query).await,
            None => index
                .entries
                .iter()
                .map(|c| ScoredCandidate {
                    candidate_id: c.id,
                    score: 0.0,
                    detailed_score: Vec::new(),
                })
                .collect(),
        };

        for booster in &self.boosters {
            booster.boost(&mut scored, index, query).await;
        }

        // 安全护栏：排序前剔除 `NaN` / 无穷大，防止 `f64::total_cmp` 将异常条目置顶。
        scored.retain(|c| c.score.is_finite());
        scored.sort_by(|a, b| b.score.total_cmp(&a.score));
        scored
    }

    /// 热路径快速搜索：内置引擎/增强器零 `detailed_score` 分配、支持 `QueryRevisionGate` 协作取消，
    /// 并以 `select_nth_unstable_by` + 前缀排序替代全量 `O(N log N)` 排序。
    ///
    /// 参数：`index` - 轻量化候选索引；`query` - 已预处理的查询词；`gate` - 可选查询版本门控。
    /// 返回：完整执行返回 `Some(FastSearchOutput)`（保留前 `top_k.max(ARBITER_WINDOW)` 条有限分候选，
    ///       并列分数按原始索引保持与 `search_all` 一致的稳定顺序）；版本门控过期中止时返回 `None`。
    pub(crate) async fn search_fast(
        &self,
        index: &CandidateIndex,
        query: &str,
        gate: Option<&QueryRevisionGate>,
    ) -> Option<FastSearchOutput> {
        if gate.is_some_and(|g| !g.is_current()) {
            return None;
        }

        let (mut scored, mut signals) = match &self.engine {
            Some(engine) => engine.calculate_scores_fast(index, query, gate).await?,
            None => (
                index
                    .entries
                    .iter()
                    .map(|c| ScoredCandidate {
                        candidate_id: c.id,
                        score: 0.0,
                        detailed_score: Vec::new(),
                    })
                    .collect(),
                vec![CandidateArbiterSignals::default(); index.entries.len()],
            ),
        };

        for booster in &self.boosters {
            if gate.is_some_and(|g| !g.is_current()) {
                return None;
            }
            if !booster
                .boost_fast(&mut scored, &mut signals, index, query, gate)
                .await
            {
                return None;
            }
        }

        if gate.is_some_and(|g| !g.is_current()) {
            return None;
        }

        let has_signals = !signals.is_empty() && signals.len() == scored.len();
        let mut paired: Vec<(usize, ScoredCandidate, Option<CandidateArbiterSignals>)> =
            if has_signals {
                scored
                    .into_iter()
                    .zip(signals)
                    .enumerate()
                    .filter(|(_, (c, _))| c.score.is_finite())
                    .map(|(orig_idx, (c, sig))| (orig_idx, c, Some(sig)))
                    .collect()
            } else {
                scored
                    .into_iter()
                    .enumerate()
                    .filter(|(_, c)| c.score.is_finite())
                    .map(|(orig_idx, c)| (orig_idx, c, None))
                    .collect()
            };

        // 严格全序 `(score DESC, orig_idx ASC)` 保证部分排序结果与 `search_all` 的稳定排序前缀完全一致。
        let cmp =
            |a: &(usize, ScoredCandidate, Option<CandidateArbiterSignals>),
             b: &(usize, ScoredCandidate, Option<CandidateArbiterSignals>)| {
                b.1.score.total_cmp(&a.1.score).then_with(|| a.0.cmp(&b.0))
            };

        let k = self.top_k.max(ARBITER_WINDOW);
        if paired.len() > k {
            paired.select_nth_unstable_by(k - 1, cmp);
            paired.truncate(k);
        }
        paired.sort_unstable_by(cmp);

        let mut out_candidates = Vec::with_capacity(paired.len());
        let mut out_signals = if has_signals {
            Vec::with_capacity(paired.len())
        } else {
            Vec::new()
        };
        for (_, cand, sig) in paired {
            out_candidates.push(cand);
            if let Some(sig) = sig {
                out_signals.push(sig);
            }
        }

        Some(FastSearchOutput {
            candidates: out_candidates,
            signals: out_signals,
        })
    }

    /// 获取当前 top_k 值
    pub fn top_k(&self) -> usize {
        self.top_k
    }

    /// 当前管道使用的搜索引擎（诊断/测试用）；无引擎时返回 None。
    pub fn engine(&self) -> Option<&Arc<dyn SearchEngine>> {
        self.engine.as_ref()
    }

    /// 计算候选项标题在当前查询词下的高亮区间（仅 Phase-2 Top-K 投影阶段调用）。
    ///
    /// 未配置搜索引擎时返回空列表。
    /// 参数：`title` - 候选项原始展示标题；`query` - 归一化后的查询词。
    /// 返回：按起始偏移升序且合并重叠后的 [`HighlightSpan`] 列表。
    pub fn highlight_title(&self, title: &str, query: &str) -> Vec<HighlightSpan> {
        match &self.engine {
            Some(engine) => engine.highlight_title(title, query),
            None => Vec::new(),
        }
    }

    /// 记录候选项被选中启动，通知所有 ScoreBooster 学习用户习惯
    /// 参数：candidate_id - 被选中的候选项 ID；index - 轻量化候选索引；query - 用户查询词
    pub async fn record(&self, candidate_id: CandidateId, index: &CandidateIndex, query: &str) {
        for booster in &self.boosters {
            booster.record(candidate_id, index, query).await;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
    use hare_plugin_api::services::icon_request::IconRequest;
    use hare_plugin_api::{
        CachedCandidateData, CandidateArbiterSignals, CandidateIndexEntry, ExecutionTarget,
        QueryRevisionGate, ScoreDetail, ScoreDetailKind, SearchCandidate,
    };
    use parking_lot::Mutex;
    use std::borrow::Cow;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    /// 无引擎管道：候选零分透传，增强器 boost 仍生效并决定排序。
    #[tokio::test]
    async fn without_engine_passes_candidates_through_and_applies_boosters() {
        struct StubBooster {
            core: ComponentCore,
            boost: Mutex<Option<f64>>,
        }
        #[async_trait]
        impl Configurable for StubBooster {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }
        #[async_trait]
        impl ScoreBooster for StubBooster {
            async fn record(
                &self,
                _candidate_id: CandidateId,
                _index: &CandidateIndex,
                _query: &str,
            ) {
            }
            async fn boost(
                &self,
                scored: &mut Vec<ScoredCandidate>,
                _index: &CandidateIndex,
                _query: &str,
            ) {
                let mut guard = self.boost.lock();
                for s in scored.iter_mut() {
                    let add = guard.get_or_insert(0.0);
                    s.score += *add;
                }
            }
        }

        let mut data = CachedCandidateData::new();
        data.add_candidate(SearchCandidate {
            id: 0,
            name: "alpha".to_string(),
            icon: IconRequest::Path("alpha.exe".to_string()),
            target: ExecutionTarget::Path("alpha.exe".to_string()),
            keywords: vec!["alpha".to_string()],
            bias: 0.0,
            trigger_keywords: vec![],
        });
        data.add_candidate(SearchCandidate {
            id: 0,
            name: "beta".to_string(),
            icon: IconRequest::Path("beta.exe".to_string()),
            target: ExecutionTarget::Path("beta.exe".to_string()),
            keywords: vec!["beta".to_string()],
            bias: 0.0,
            trigger_keywords: vec![],
        });

        let booster: Arc<dyn ScoreBooster> = Arc::new(StubBooster {
            core: ComponentCore::new(
                "stub-booster".to_string(),
                "stub".to_string(),
                String::new(),
                ComponentType::ScoreBooster,
                0,
            ),
            boost: Mutex::new(Some(5.0)),
        });
        let pipeline = SearchPipeline::without_engine(vec![booster], 10);
        let result = pipeline.search(&data.to_index(), "query").await;

        assert_eq!(result.len(), 2, "候选应全部透传");
        assert!(
            result.iter().all(|s| (s.score - 5.0).abs() < 1e-9),
            "增强器加分应生效"
        );
        assert!(result.iter().all(|s| s.detailed_score.is_empty()));
    }

    /// 管道直接向引擎与增强器传递 `&CandidateIndex`，且在排序前过滤掉 `NaN` / 无穷大分数，
    /// 防止 `f64::total_cmp` 把异常候选排到首位。
    #[tokio::test]
    async fn search_pipeline_passes_candidate_index_and_filters_non_finite_scores() {
        struct StubNanEngine {
            core: ComponentCore,
        }
        impl Configurable for StubNanEngine {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }
        #[async_trait]
        impl SearchEngine for StubNanEngine {
            async fn calculate_scores(
                &self,
                index: &hare_plugin_api::CandidateIndex,
                _query: &str,
            ) -> Vec<ScoredCandidate> {
                assert_eq!(index.version, 42);
                assert_eq!(index.entries.len(), 3);
                vec![
                    ScoredCandidate {
                        candidate_id: index.entries[0].id,
                        score: f64::NAN,
                        detailed_score: vec![],
                    },
                    ScoredCandidate {
                        candidate_id: index.entries[1].id,
                        score: f64::INFINITY,
                        detailed_score: vec![],
                    },
                    ScoredCandidate {
                        candidate_id: index.entries[2].id,
                        score: 25.0,
                        detailed_score: vec![],
                    },
                ]
            }
        }

        let index = hare_plugin_api::CandidateIndex {
            version: 42,
            entries: vec![
                hare_plugin_api::CandidateIndexEntry {
                    id: 1,
                    name: "nan-cand".into(),
                    target: ExecutionTarget::Path("nan.exe".into()),
                    keywords: vec!["nan".into()],
                    bias: 0.0,
                },
                hare_plugin_api::CandidateIndexEntry {
                    id: 2,
                    name: "inf-cand".into(),
                    target: ExecutionTarget::Path("inf.exe".into()),
                    keywords: vec!["inf".into()],
                    bias: 0.0,
                },
                hare_plugin_api::CandidateIndexEntry {
                    id: 3,
                    name: "valid-cand".into(),
                    target: ExecutionTarget::Path("valid.exe".into()),
                    keywords: vec!["valid".into()],
                    bias: 0.0,
                },
            ],
        };
        let engine: Arc<dyn SearchEngine> = Arc::new(StubNanEngine {
            core: ComponentCore::new(
                "stub-nan-engine".into(),
                "stub".into(),
                String::new(),
                ComponentType::SearchEngine,
                0,
            ),
        });
        let pipeline = SearchPipeline::new(engine, vec![], 10);
        let result = pipeline.search(&index, "valid").await;
        assert_eq!(result.len(), 1, "NaN 与 INFINITY 候选必须被过滤");
        assert_eq!(result[0].candidate_id, 3);
        assert_eq!(result[0].score, 25.0);
    }

    /// 热路径信号与 `search_all` 全量路径在偏置无匹配、正向亲和命中、弱子串与第三方回落场景下
    /// 必须产出完全一致的 Top-K 分数和 `IntentArbiter` 置信等级。
    #[tokio::test]
    async fn fast_path_signals_match_search_all_arbiter_confidence_for_bias_only_and_affinity_hits()
    {
        use crate::plugin_framework::intent_arbiter::{
            SearchConfidence, arbitrate_results, arbitrate_results_with_signals,
        };
        use crate::plugin_framework::trigger_feedback::TriggerFeedbackStore;

        /// 模拟内置快速引擎：同时实现 `calculate_scores`（完整明细）与 `calculate_scores_fast`（零明细+信号）。
        /// 仅限本测试函数内使用。
        struct FastMockEngine {
            /// 组件身份核心。
            core: ComponentCore,
        }

        impl Configurable for FastMockEngine {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }

        #[async_trait]
        impl SearchEngine for FastMockEngine {
            async fn calculate_scores(
                &self,
                index: &CandidateIndex,
                query: &str,
            ) -> Vec<ScoredCandidate> {
                index
                    .entries
                    .iter()
                    .map(|entry| {
                        let matched = entry.keywords.iter().any(|kw| kw.contains(query));
                        if matched {
                            let base = 20.0;
                            let mut details = vec![ScoreDetail {
                                score: base,
                                weight: 1.0,
                                description: Cow::Borrowed("模拟引擎分"),
                                kind: ScoreDetailKind::Add,
                            }];
                            if entry.bias.abs() > f64::EPSILON {
                                details.push(ScoreDetail {
                                    score: entry.bias,
                                    weight: 1.0,
                                    description: Cow::Borrowed("固定偏移"),
                                    kind: ScoreDetailKind::Add,
                                });
                            }
                            ScoredCandidate {
                                candidate_id: entry.id,
                                score: base + entry.bias,
                                detailed_score: details,
                            }
                        } else {
                            ScoredCandidate {
                                candidate_id: entry.id,
                                score: entry.bias,
                                detailed_score: vec![ScoreDetail {
                                    score: entry.bias,
                                    weight: 1.0,
                                    description: Cow::Borrowed("固定偏移(无匹配)"),
                                    kind: ScoreDetailKind::Add,
                                }],
                            }
                        }
                    })
                    .collect()
            }

            async fn calculate_scores_fast(
                &self,
                index: &CandidateIndex,
                query: &str,
                gate: Option<&QueryRevisionGate>,
            ) -> Option<(Vec<ScoredCandidate>, Vec<CandidateArbiterSignals>)> {
                if gate.is_some_and(|g| !g.is_current()) {
                    return None;
                }
                let mut scored = Vec::with_capacity(index.entries.len());
                let mut signals = Vec::with_capacity(index.entries.len());
                for entry in &index.entries {
                    let matched = entry.keywords.iter().any(|kw| kw.contains(query));
                    let score = if matched {
                        20.0 + entry.bias
                    } else {
                        entry.bias
                    };
                    scored.push(ScoredCandidate {
                        candidate_id: entry.id,
                        score,
                        detailed_score: Vec::new(),
                    });
                    signals.push(CandidateArbiterSignals {
                        has_valid_engine_match: matched,
                        has_positive_query_affinity: false,
                    });
                }
                Some((scored, signals))
            }
        }

        /// 模拟第三方引擎：仅实现 `calculate_scores`，继承默认 `calculate_scores_fast`（返回空 signals）。
        /// 仅限本测试函数内使用。
        struct RemoteOnlyEngine {
            /// 组件身份核心。
            core: ComponentCore,
        }

        impl Configurable for RemoteOnlyEngine {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }

        #[async_trait]
        impl SearchEngine for RemoteOnlyEngine {
            async fn calculate_scores(
                &self,
                index: &CandidateIndex,
                query: &str,
            ) -> Vec<ScoredCandidate> {
                FastMockEngine {
                    core: ComponentCore::new(
                        "remote-helper".into(),
                        "remote".into(),
                        String::new(),
                        ComponentType::SearchEngine,
                        0,
                    ),
                }
                .calculate_scores(index, query)
                .await
            }
        }

        /// 模拟内置亲和增强器：对指定目标注入正向查询亲和分，快路径写入信号、回落路径写入明细。
        /// 仅限本测试函数内使用。
        struct FastAffinityMockBooster {
            /// 组件身份核心。
            core: ComponentCore,
            /// 需要注入正向亲和分的目标载荷。
            target_payload: String,
            /// 注入的原始查询亲和分值。
            affinity_score: f64,
        }

        impl Configurable for FastAffinityMockBooster {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }

        #[async_trait]
        impl ScoreBooster for FastAffinityMockBooster {
            async fn record(&self, _id: CandidateId, _index: &CandidateIndex, _query: &str) {}

            async fn boost(
                &self,
                candidates: &mut Vec<ScoredCandidate>,
                index: &CandidateIndex,
                _query: &str,
            ) {
                for cand in candidates.iter_mut() {
                    if index
                        .get(cand.candidate_id)
                        .is_some_and(|e| e.target.payload() == self.target_payload)
                    {
                        cand.score += self.affinity_score * 3.0;
                        cand.detailed_score.push(ScoreDetail {
                            score: self.affinity_score,
                            weight: 3.0,
                            description: Cow::Borrowed("查询亲和分数"),
                            kind: ScoreDetailKind::Add,
                        });
                    }
                }
            }

            async fn boost_fast(
                &self,
                candidates: &mut Vec<ScoredCandidate>,
                signals: &mut Vec<CandidateArbiterSignals>,
                index: &CandidateIndex,
                query: &str,
                gate: Option<&QueryRevisionGate>,
            ) -> bool {
                if gate.is_some_and(|g| !g.is_current()) {
                    return false;
                }
                if signals.len() != candidates.len() {
                    self.boost(candidates, index, query).await;
                    return true;
                }
                for (cand, sig) in candidates.iter_mut().zip(signals.iter_mut()) {
                    if index
                        .get(cand.candidate_id)
                        .is_some_and(|e| e.target.payload() == self.target_payload)
                    {
                        cand.score += self.affinity_score * 3.0;
                        sig.has_positive_query_affinity = true;
                    }
                }
                true
            }
        }

        let mut cache = CachedCandidateData::new();
        cache.add_candidate(SearchCandidate {
            id: 0,
            name: "Visual Studio Code".into(),
            icon: IconRequest::Data(String::new()),
            target: ExecutionTarget::Path("C:\\vscode.exe".into()),
            keywords: vec!["visual studio code".into()],
            bias: 0.0,
            trigger_keywords: vec![],
        });
        cache.add_candidate(SearchCandidate {
            id: 0,
            name: "High Bias Unrelated".into(),
            icon: IconRequest::Data(String::new()),
            target: ExecutionTarget::Path("C:\\bias.exe".into()),
            keywords: vec!["unrelated app".into()],
            bias: 500.0,
            trigger_keywords: vec![],
        });
        let index = cache.to_index();
        let feedback = TriggerFeedbackStore::new();

        let fast_engine: Arc<dyn SearchEngine> = Arc::new(FastMockEngine {
            core: ComponentCore::new(
                "fast-engine".into(),
                "fast".into(),
                String::new(),
                ComponentType::SearchEngine,
                0,
            ),
        });
        let remote_engine: Arc<dyn SearchEngine> = Arc::new(RemoteOnlyEngine {
            core: ComponentCore::new(
                "remote-engine".into(),
                "remote".into(),
                String::new(),
                ComponentType::SearchEngine,
                0,
            ),
        });
        let affinity_booster: Arc<dyn ScoreBooster> = Arc::new(FastAffinityMockBooster {
            core: ComponentCore::new(
                "fast-affinity".into(),
                "affinity".into(),
                String::new(),
                ComponentType::ScoreBooster,
                0,
            ),
            target_payload: "C:\\vscode.exe".into(),
            affinity_score: 6.0,
        });

        let fast_pipeline = SearchPipeline::new(fast_engine, vec![affinity_booster.clone()], 5);
        let remote_pipeline = SearchPipeline::new(remote_engine, vec![affinity_booster], 5);

        // 1. 仅高偏置无匹配查询 "zzzz"：虽然 bias=500 排在首位，但 fast 与 search_all 均判定 Miss
        let all_miss = fast_pipeline.search_all(&index, "zzzz").await;
        let fast_miss = fast_pipeline
            .search_fast(&index, "zzzz", None)
            .await
            .expect("未取消时应返回 Some");
        assert!(
            fast_miss
                .candidates
                .iter()
                .all(|c| c.detailed_score.is_empty()),
            "内置热路径不得分配 detailed_score"
        );
        assert_eq!(fast_miss.candidates.len(), all_miss.len());
        for (f, a) in fast_miss.candidates.iter().zip(all_miss.iter()) {
            assert_eq!(f.candidate_id, a.candidate_id);
            assert!((f.score - a.score).abs() < 1e-9);
        }
        let arb_all_miss = arbitrate_results("zzzz", false, all_miss, &cache, vec![], &feedback, 5);
        let arb_fast_miss = arbitrate_results_with_signals(
            "zzzz",
            false,
            fast_miss.candidates,
            Some(&fast_miss.signals),
            &cache,
            vec![],
            &feedback,
            5,
        );
        assert_eq!(arb_all_miss.confidence, SearchConfidence::Miss);
        assert_eq!(arb_fast_miss.confidence, SearchConfidence::Miss);

        // 2. 子串 "studio code" + 正向亲和命中（去除 bias 干扰项用专属缓存验证 Strong）
        let mut cache_affinity = CachedCandidateData::new();
        cache_affinity.add_candidate(SearchCandidate {
            id: 0,
            name: "Visual Studio Code".into(),
            icon: IconRequest::Data(String::new()),
            target: ExecutionTarget::Path("C:\\vscode.exe".into()),
            keywords: vec!["visual studio code".into()],
            bias: 0.0,
            trigger_keywords: vec![],
        });
        let idx_aff = cache_affinity.to_index();
        let all_aff = fast_pipeline.search_all(&idx_aff, "studio code").await;
        let fast_aff = fast_pipeline
            .search_fast(&idx_aff, "studio code", None)
            .await
            .expect("应返回 Some");
        assert!(fast_aff.candidates[0].detailed_score.is_empty());
        assert!(fast_aff.signals[0].has_valid_engine_match);
        assert!(fast_aff.signals[0].has_positive_query_affinity);
        let arb_all_aff = arbitrate_results(
            "studio code",
            false,
            all_aff,
            &cache_affinity,
            vec![],
            &feedback,
            5,
        );
        let arb_fast_aff = arbitrate_results_with_signals(
            "studio code",
            false,
            fast_aff.candidates,
            Some(&fast_aff.signals),
            &cache_affinity,
            vec![],
            &feedback,
            5,
        );
        assert_eq!(arb_all_aff.confidence, SearchConfidence::Strong);
        assert_eq!(arb_fast_aff.confidence, SearchConfidence::Strong);

        // 3. 第三方引擎回落（signals 为空）：自动回落解析 detailed_score，置信判定与内置一致
        let remote_fast = remote_pipeline
            .search_fast(&idx_aff, "studio code", None)
            .await
            .expect("应返回 Some");
        assert!(
            remote_fast.signals.is_empty(),
            "第三方引擎走默认 calculate_scores_fast 时应返回空 signals"
        );
        let arb_remote = arbitrate_results_with_signals(
            "studio code",
            false,
            remote_fast.candidates,
            None,
            &cache_affinity,
            vec![],
            &feedback,
            5,
        );
        assert_eq!(arb_remote.confidence, SearchConfidence::Strong);
    }

    /// 当 `QueryRevisionGate` 在打分前已过期时，`search_fast` 必须立即返回 `None` 而不执行冗余计算。
    #[tokio::test]
    async fn search_fast_aborts_immediately_when_query_revision_gate_is_stale() {
        /// 统计调用次数的引擎桩，仅限本测试函数内使用。
        struct CountingEngine {
            /// 组件身份核心。
            core: ComponentCore,
            /// 累计打分调用次数。
            calls: Arc<AtomicUsize>,
        }
        impl Configurable for CountingEngine {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }
        #[async_trait]
        impl SearchEngine for CountingEngine {
            async fn calculate_scores(
                &self,
                index: &CandidateIndex,
                _query: &str,
            ) -> Vec<ScoredCandidate> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                index
                    .entries
                    .iter()
                    .map(|e| ScoredCandidate {
                        candidate_id: e.id,
                        score: 1.0,
                        detailed_score: vec![],
                    })
                    .collect()
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let engine: Arc<dyn SearchEngine> = Arc::new(CountingEngine {
            core: ComponentCore::new(
                "counting-engine".into(),
                "counting".into(),
                String::new(),
                ComponentType::SearchEngine,
                0,
            ),
            calls: Arc::clone(&calls),
        });
        let pipeline = SearchPipeline::new(engine, vec![], 10);
        let index = CandidateIndex {
            version: 1,
            entries: vec![CandidateIndexEntry {
                id: 1,
                name: "app".into(),
                target: ExecutionTarget::Path("app.exe".into()),
                keywords: vec!["app".into()],
                bias: 0.0,
            }],
        };

        let latest = Arc::new(AtomicU64::new(1));
        let gate = QueryRevisionGate::new(1, Arc::clone(&latest));
        // 在打分前推进版本号使其过期
        latest.fetch_add(1, Ordering::SeqCst);

        let out = pipeline.search_fast(&index, "app", Some(&gate)).await;
        assert!(out.is_none(), "门控过期时 search_fast 必须立即返回 None");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "门控已过期时不得继续调用引擎打分"
        );
    }

    /// 组合 2（内置快引擎 + 远端重排增强器）与 Top-K 部分排序（含并列分数与非有限分数）：
    /// - 远端增强器重排候选并给无匹配高偏置项加分时，`signals` 仍按 `candidate_id` 精确对齐，
    ///   无匹配项不会因缺少 `detailed_score` 哨兵被误判为有效引擎匹配；
    /// - `search_fast` 在超过 `ARBITER_WINDOW`（16）的大列表下，与 `search_all` 稳定排序前缀完全一致。
    #[tokio::test]
    async fn search_fast_preserves_signals_across_remote_booster_reorder_and_matches_topk_ties() {
        use crate::plugin_framework::intent_arbiter::{
            SearchConfidence, arbitrate_results_with_signals,
        };
        use crate::plugin_framework::trigger_feedback::TriggerFeedbackStore;

        /// 模拟内置快路径引擎（精确匹配得分 10 + bias，未匹配仅返回 bias 且无有效引擎信号）。
        /// 仅限本测试函数内使用。
        struct FastBiasEngine(ComponentCore);
        impl Configurable for FastBiasEngine {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }
        #[async_trait]
        impl SearchEngine for FastBiasEngine {
            async fn calculate_scores(
                &self,
                index: &CandidateIndex,
                query: &str,
            ) -> Vec<ScoredCandidate> {
                index
                    .entries
                    .iter()
                    .map(|e| ScoredCandidate {
                        candidate_id: e.id,
                        score: if e.keywords.iter().any(|k| k == query) {
                            10.0 + e.bias
                        } else {
                            e.bias
                        },
                        detailed_score: vec![],
                    })
                    .collect()
            }

            async fn calculate_scores_fast(
                &self,
                index: &CandidateIndex,
                query: &str,
                _gate: Option<&QueryRevisionGate>,
            ) -> Option<(Vec<ScoredCandidate>, Vec<CandidateArbiterSignals>)> {
                let mut scored = Vec::with_capacity(index.entries.len());
                let mut signals = Vec::with_capacity(index.entries.len());
                for e in &index.entries {
                    let matched = e.keywords.iter().any(|k| k == query);
                    scored.push(ScoredCandidate {
                        candidate_id: e.id,
                        score: if matched { 10.0 + e.bias } else { e.bias },
                        detailed_score: Vec::new(),
                    });
                    signals.push(CandidateArbiterSignals {
                        has_valid_engine_match: matched,
                        has_positive_query_affinity: false,
                    });
                }
                Some((scored, signals))
            }
        }

        /// 模拟远端增强器（仅实现 `boost`，继承默认 `boost_fast`）：反转候选顺序并给首位无匹配项大幅加分。
        struct ReorderingRemoteBooster(ComponentCore);
        impl Configurable for ReorderingRemoteBooster {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }
        #[async_trait]
        impl ScoreBooster for ReorderingRemoteBooster {
            async fn record(&self, _id: CandidateId, _index: &CandidateIndex, _query: &str) {}
            async fn boost(
                &self,
                candidates: &mut Vec<ScoredCandidate>,
                _index: &CandidateIndex,
                _query: &str,
            ) {
                candidates.reverse();
                for c in candidates.iter_mut() {
                    if c.candidate_id == 2 {
                        c.score += 100.0;
                    }
                }
            }
        }

        let mut cache = CachedCandidateData::new();
        cache.add_candidate(SearchCandidate {
            id: 0,
            name: "Matched App".into(),
            icon: IconRequest::Data(String::new()),
            target: ExecutionTarget::Path("a.exe".into()),
            keywords: vec!["target".into()],
            bias: 0.0,
            trigger_keywords: vec![],
        });
        cache.add_candidate(SearchCandidate {
            id: 0,
            name: "NoMatch Boosted".into(),
            icon: IconRequest::Data(String::new()),
            target: ExecutionTarget::Path("b.exe".into()),
            keywords: vec!["other target".into()],
            bias: 5.0,
            trigger_keywords: vec![],
        });
        let index = cache.to_index();
        let engine: Arc<dyn SearchEngine> = Arc::new(FastBiasEngine(ComponentCore::new(
            "fast-bias".into(),
            "fast".into(),
            String::new(),
            ComponentType::SearchEngine,
            0,
        )));
        let remote_booster: Arc<dyn ScoreBooster> =
            Arc::new(ReorderingRemoteBooster(ComponentCore::new(
                "remote-reorder".into(),
                "remote".into(),
                String::new(),
                ComponentType::ScoreBooster,
                0,
            )));
        let pipeline = SearchPipeline::new(engine, vec![remote_booster], 5);

        let fast = pipeline
            .search_fast(&index, "target", None)
            .await
            .expect("应返回 Some");
        // 候选 2 分数最高（105.0）排第一，但其原始引擎未命中，重排后信号必须仍为 false
        assert_eq!(fast.candidates[0].candidate_id, 2);
        assert!(
            !fast.signals[0].has_valid_engine_match,
            "远端增强器重排并加分后，原无匹配候选的 has_valid_engine_match 必须保持 false"
        );
        assert_eq!(fast.candidates[1].candidate_id, 1);
        assert!(fast.signals[1].has_valid_engine_match);

        let feedback = TriggerFeedbackStore::new();
        let arb = arbitrate_results_with_signals(
            "target",
            false,
            fast.candidates,
            Some(&fast.signals),
            &cache,
            vec![],
            &feedback,
            5,
        );
        assert_eq!(
            arb.confidence,
            SearchConfidence::Miss,
            "首位为无有效引擎匹配的子串候选时，裁决必须判定 Miss"
        );

        // 2. 验证 60 条候选（含大量并列分数与 NaN/INFINITY）下部分排序与 search_all 前缀完全一致
        /// 产出并列分数与非有限分数的引擎桩，仅限本测试函数内使用。
        struct TiedAndNanEngine(ComponentCore);
        impl Configurable for TiedAndNanEngine {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }
        #[async_trait]
        impl SearchEngine for TiedAndNanEngine {
            async fn calculate_scores(
                &self,
                index: &CandidateIndex,
                _query: &str,
            ) -> Vec<ScoredCandidate> {
                index
                    .entries
                    .iter()
                    .enumerate()
                    .map(|(i, e)| {
                        let score = if i == 3 {
                            f64::NAN
                        } else if i == 11 {
                            f64::INFINITY
                        } else {
                            ((i % 5) * 10) as f64
                        };
                        ScoredCandidate {
                            candidate_id: e.id,
                            score,
                            detailed_score: Vec::new(),
                        }
                    })
                    .collect()
            }
        }

        let big_index = CandidateIndex {
            version: 7,
            entries: (1..=60u64)
                .map(|id| CandidateIndexEntry {
                    id,
                    name: format!("app-{id}"),
                    target: ExecutionTarget::Path(format!("app-{id}.exe")),
                    keywords: vec![format!("app{id}")],
                    bias: 0.0,
                })
                .collect(),
        };
        let big_pipeline = SearchPipeline::new(
            Arc::new(TiedAndNanEngine(ComponentCore::new(
                "tied-engine".into(),
                "tied".into(),
                String::new(),
                ComponentType::SearchEngine,
                0,
            ))),
            vec![],
            10,
        );
        let all = big_pipeline.search_all(&big_index, "app").await;
        let fast = big_pipeline
            .search_fast(&big_index, "app", None)
            .await
            .expect("应返回 Some");
        assert_eq!(fast.candidates.len(), ARBITER_WINDOW);
        let fast_ids: Vec<u64> = fast.candidates.iter().map(|c| c.candidate_id).collect();
        let all_ids: Vec<u64> = all
            .iter()
            .take(ARBITER_WINDOW)
            .map(|c| c.candidate_id)
            .collect();
        assert_eq!(
            fast_ids, all_ids,
            "含并列分数与非有限分数时，select_nth_unstable_by 部分排序必须与 search_all 稳定排序前缀严格一致"
        );
    }

    /// 组合 4（远端搜索引擎 + 远端分数增强器）：两者均仅实现基础 trait 方法（继承默认 `*_fast`），
    /// 验证 `search_fast` 返回空 `signals` 且经 `IntentArbiter` 回落解析后，在 Strong/Weak/Miss（含偏置无匹配）
    /// 下与 `search_all` 产出完全一致的分数与置信判定。
    #[tokio::test]
    async fn search_fast_remote_engine_and_remote_booster_matches_search_all_arbiter_verdicts() {
        use crate::plugin_framework::intent_arbiter::{
            SearchConfidence, arbitrate_results, arbitrate_results_with_signals,
        };
        use crate::plugin_framework::trigger_feedback::TriggerFeedbackStore;

        /// 模拟远端搜索引擎（仅实现 `calculate_scores`，继承默认 `calculate_scores_fast` 返回空 signals）。
        /// 仅限本测试函数内使用。
        struct RemoteMockEngine(ComponentCore);

        impl Configurable for RemoteMockEngine {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }

        #[async_trait]
        impl SearchEngine for RemoteMockEngine {
            async fn calculate_scores(
                &self,
                index: &CandidateIndex,
                query: &str,
            ) -> Vec<ScoredCandidate> {
                index
                    .entries
                    .iter()
                    .map(|e| {
                        let matched =
                            !query.is_empty() && e.keywords.iter().any(|kw| kw.contains(query));
                        if matched {
                            let mut details = vec![ScoreDetail {
                                score: 25.0,
                                weight: 1.0,
                                description: Cow::Owned("远端引擎分".to_string()),
                                kind: ScoreDetailKind::Add,
                            }];
                            if e.bias.abs() > f64::EPSILON {
                                details.push(ScoreDetail {
                                    score: e.bias,
                                    weight: 1.0,
                                    description: Cow::Owned("固定偏移".to_string()),
                                    kind: ScoreDetailKind::Add,
                                });
                            }
                            ScoredCandidate {
                                candidate_id: e.id,
                                score: 25.0 + e.bias,
                                detailed_score: details,
                            }
                        } else {
                            ScoredCandidate {
                                candidate_id: e.id,
                                score: e.bias,
                                detailed_score: vec![ScoreDetail {
                                    score: e.bias,
                                    weight: 1.0,
                                    description: Cow::Owned("固定偏移(无匹配)".to_string()),
                                    kind: ScoreDetailKind::Add,
                                }],
                            }
                        }
                    })
                    .collect()
            }
        }

        /// 模拟远端分数增强器（仅实现 `boost`，继承默认 `boost_fast`）。
        /// 仅限本测试函数内使用。
        struct RemoteMockBooster(ComponentCore);

        impl Configurable for RemoteMockBooster {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }

        #[async_trait]
        impl ScoreBooster for RemoteMockBooster {
            async fn record(&self, _id: CandidateId, _index: &CandidateIndex, _query: &str) {}
            async fn boost(
                &self,
                candidates: &mut Vec<ScoredCandidate>,
                _index: &CandidateIndex,
                _query: &str,
            ) {
                for cand in candidates.iter_mut() {
                    cand.score += 3.0;
                    cand.detailed_score.push(ScoreDetail {
                        score: 3.0,
                        weight: 1.0,
                        description: Cow::Owned("远端增强分".to_string()),
                        kind: ScoreDetailKind::Add,
                    });
                }
            }
        }

        let mut cache = CachedCandidateData::new();
        cache.add_candidate(SearchCandidate {
            id: 0,
            name: "Visual Studio Code".into(),
            icon: IconRequest::Data(String::new()),
            target: ExecutionTarget::Path("C:\\vscode.exe".into()),
            keywords: vec!["visual studio code".into(), "vsc".into()],
            bias: 0.0,
            trigger_keywords: vec![],
        });
        cache.add_candidate(SearchCandidate {
            id: 0,
            name: "Bias Only Unrelated".into(),
            icon: IconRequest::Data(String::new()),
            target: ExecutionTarget::Path("C:\\bias.exe".into()),
            keywords: vec!["unrelated".into()],
            bias: 500.0,
            trigger_keywords: vec![],
        });
        let index = cache.to_index();
        let feedback = TriggerFeedbackStore::new();

        let pipeline = SearchPipeline::new(
            Arc::new(RemoteMockEngine(ComponentCore::new(
                "remote-engine-c4".into(),
                "remote-engine".into(),
                String::new(),
                ComponentType::SearchEngine,
                0,
            ))),
            vec![Arc::new(RemoteMockBooster(ComponentCore::new(
                "remote-booster-c4".into(),
                "remote-booster".into(),
                String::new(),
                ComponentType::ScoreBooster,
                0,
            )))],
            5,
        );

        for (query, expected_conf) in [
            ("zzzz", SearchConfidence::Miss),
            ("vsc", SearchConfidence::Strong),
            ("studio code", SearchConfidence::Weak),
        ] {
            // 为 Strong/Weak 场景构造不含 500 bias 遮挡项的缓存，同时保留 zzzz 场景验证 500 bias 无匹配 -> Miss
            let (target_cache, target_index) = if query == "zzzz" {
                (cache.clone(), index.clone())
            } else {
                let mut clean = CachedCandidateData::new();
                clean.add_candidate(SearchCandidate {
                    id: 0,
                    name: "Visual Studio Code".into(),
                    icon: IconRequest::Data(String::new()),
                    target: ExecutionTarget::Path("C:\\vscode.exe".into()),
                    keywords: vec!["visual studio code".into(), "vsc".into()],
                    bias: 0.0,
                    trigger_keywords: vec![],
                });
                let idx = clean.to_index();
                (clean, idx)
            };

            let all = pipeline.search_all(&target_index, query).await;
            let fast = pipeline
                .search_fast(&target_index, query, None)
                .await
                .expect("未取消时应返回 Some");
            assert!(
                fast.signals.is_empty(),
                "组合 4（远端引擎 + 远端增强器）应返回空 signals 以走 detailed_score 回落"
            );
            assert_eq!(fast.candidates.len(), all.len());
            for (f, a) in fast.candidates.iter().zip(all.iter()) {
                assert_eq!(f.candidate_id, a.candidate_id);
                assert!((f.score - a.score).abs() < 1e-9);
            }

            let arb_all =
                arbitrate_results(query, false, all, &target_cache, Vec::new(), &feedback, 5);
            let arb_fast = arbitrate_results_with_signals(
                query,
                false,
                fast.candidates,
                None,
                &target_cache,
                Vec::new(),
                &feedback,
                5,
            );
            assert_eq!(arb_all.confidence, expected_conf);
            assert_eq!(arb_fast.confidence, expected_conf);
        }
    }

    /// 阶段间协作取消：当 `QueryRevisionGate` 在引擎打分与增强器之间（或两个增强器之间）过期时，
    /// `search_fast` 必须立即返回 `None` 且绝不调用后续增强器。
    #[tokio::test]
    async fn search_fast_aborts_between_engine_and_booster_stages_without_invoking_next_stage() {
        /// 在打分结束瞬间推进 `latest` 模拟阶段间新查询抵达的引擎桩，仅限本测试函数内使用。
        struct GateFlippingEngine {
            /// 组件身份核心。
            core: ComponentCore,
            /// 与门控共享的最新版本号计数器。
            latest: Arc<AtomicU64>,
            /// 是否在打分结束后翻转版本号。
            flip_after_score: bool,
        }

        impl Configurable for GateFlippingEngine {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }

        #[async_trait]
        impl SearchEngine for GateFlippingEngine {
            async fn calculate_scores(
                &self,
                index: &CandidateIndex,
                _query: &str,
            ) -> Vec<ScoredCandidate> {
                index
                    .entries
                    .iter()
                    .map(|e| ScoredCandidate {
                        candidate_id: e.id,
                        score: 10.0,
                        detailed_score: Vec::new(),
                    })
                    .collect()
            }

            async fn calculate_scores_fast(
                &self,
                index: &CandidateIndex,
                _query: &str,
                gate: Option<&QueryRevisionGate>,
            ) -> Option<(Vec<ScoredCandidate>, Vec<CandidateArbiterSignals>)> {
                if gate.is_some_and(|g| !g.is_current()) {
                    return None;
                }
                let scored: Vec<ScoredCandidate> = index
                    .entries
                    .iter()
                    .map(|e| ScoredCandidate {
                        candidate_id: e.id,
                        score: 10.0,
                        detailed_score: Vec::new(),
                    })
                    .collect();
                let signals = vec![
                    CandidateArbiterSignals {
                        has_valid_engine_match: true,
                        has_positive_query_affinity: false,
                    };
                    scored.len()
                ];
                if self.flip_after_score {
                    self.latest.fetch_add(1, Ordering::SeqCst);
                }
                Some((scored, signals))
            }
        }

        /// 记录调用次数并可选翻转门控的增强器桩，仅限本测试函数内使用。
        struct CountingGateBooster {
            /// 组件身份核心。
            core: ComponentCore,
            /// 累计被调用次数。
            calls: Arc<AtomicUsize>,
            /// 可选在增强结束后翻转的版本号计数器。
            flip_latest: Option<Arc<AtomicU64>>,
        }

        impl Configurable for CountingGateBooster {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                vec![]
            }
        }

        #[async_trait]
        impl ScoreBooster for CountingGateBooster {
            async fn record(&self, _id: CandidateId, _index: &CandidateIndex, _query: &str) {}
            async fn boost(
                &self,
                _candidates: &mut Vec<ScoredCandidate>,
                _index: &CandidateIndex,
                _query: &str,
            ) {
                self.calls.fetch_add(1, Ordering::SeqCst);
            }

            async fn boost_fast(
                &self,
                _candidates: &mut Vec<ScoredCandidate>,
                _signals: &mut Vec<CandidateArbiterSignals>,
                _index: &CandidateIndex,
                _query: &str,
                _gate: Option<&QueryRevisionGate>,
            ) -> bool {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some(latest) = &self.flip_latest {
                    latest.fetch_add(1, Ordering::SeqCst);
                }
                true
            }
        }

        let index = CandidateIndex {
            version: 1,
            entries: vec![CandidateIndexEntry {
                id: 1,
                name: "app".into(),
                target: ExecutionTarget::Path("app.exe".into()),
                keywords: vec!["app".into()],
                bias: 0.0,
            }],
        };

        // 场景 A：引擎完成后翻转 gate → 在引擎与增强器之间立即中止，增强器调用次数为 0
        let latest_a = Arc::new(AtomicU64::new(1));
        let gate_a = QueryRevisionGate::new(1, Arc::clone(&latest_a));
        let booster_calls_a = Arc::new(AtomicUsize::new(0));
        let pipeline_a = SearchPipeline::new(
            Arc::new(GateFlippingEngine {
                core: ComponentCore::new(
                    "flip-engine".into(),
                    "flip".into(),
                    String::new(),
                    ComponentType::SearchEngine,
                    0,
                ),
                latest: Arc::clone(&latest_a),
                flip_after_score: true,
            }),
            vec![Arc::new(CountingGateBooster {
                core: ComponentCore::new(
                    "uncalled-booster".into(),
                    "booster".into(),
                    String::new(),
                    ComponentType::ScoreBooster,
                    0,
                ),
                calls: Arc::clone(&booster_calls_a),
                flip_latest: None,
            })],
            10,
        );
        let res_a = pipeline_a.search_fast(&index, "app", Some(&gate_a)).await;
        assert!(res_a.is_none(), "引擎与增强器之间门控过期必须返回 None");
        assert_eq!(
            booster_calls_a.load(Ordering::SeqCst),
            0,
            "门控已过期时不得继续调用后续增强器"
        );

        // 场景 B：第 1 个增强器完成后翻转 gate → 第 2 个增强器不得被调用且返回 None
        let latest_b = Arc::new(AtomicU64::new(1));
        let gate_b = QueryRevisionGate::new(1, Arc::clone(&latest_b));
        let b1_calls = Arc::new(AtomicUsize::new(0));
        let b2_calls = Arc::new(AtomicUsize::new(0));
        let pipeline_b = SearchPipeline::new(
            Arc::new(GateFlippingEngine {
                core: ComponentCore::new(
                    "pass-engine".into(),
                    "pass".into(),
                    String::new(),
                    ComponentType::SearchEngine,
                    0,
                ),
                latest: Arc::clone(&latest_b),
                flip_after_score: false,
            }),
            vec![
                Arc::new(CountingGateBooster {
                    core: ComponentCore::new(
                        "b1".into(),
                        "b1".into(),
                        String::new(),
                        ComponentType::ScoreBooster,
                        0,
                    ),
                    calls: Arc::clone(&b1_calls),
                    flip_latest: Some(Arc::clone(&latest_b)),
                }),
                Arc::new(CountingGateBooster {
                    core: ComponentCore::new(
                        "b2".into(),
                        "b2".into(),
                        String::new(),
                        ComponentType::ScoreBooster,
                        1,
                    ),
                    calls: Arc::clone(&b2_calls),
                    flip_latest: None,
                }),
            ],
            10,
        );
        let res_b = pipeline_b.search_fast(&index, "app", Some(&gate_b)).await;
        assert!(res_b.is_none(), "增强器之间门控过期必须返回 None");
        assert_eq!(b1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            b2_calls.load(Ordering::SeqCst),
            0,
            "第 1 个增强器后门控已过期，不得调用第 2 个增强器"
        );
    }
}
