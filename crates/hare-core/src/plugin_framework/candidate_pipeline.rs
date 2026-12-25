use crate::core::bias_rule::BiasRule;
use crate::utils::{collapse_repeated_spaces, remove_version_number};
use hare_plugin_api::config::Configurable;
use hare_plugin_api::{
    CachedCandidateData, DataSource, KeywordInjector, KeywordInputSource, KeywordOptimizer,
    SearchCandidate,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 关键词优化器与注入器单次批量调用的条数上限（与远端批量 RPC 分片大小对齐）。
const KEYWORD_BATCH_SIZE: usize = 256;

pub struct CandidatePipeline {
    data_sources: Vec<Arc<dyn DataSource>>,
    keyword_optimizers: Vec<Arc<dyn KeywordOptimizer>>,
    keyword_injectors: Vec<Arc<dyn KeywordInjector>>,
    bias_rules: HashMap<String, f64>,
}

impl CandidatePipeline {
    pub fn new() -> Self {
        Self {
            data_sources: Vec::new(),
            keyword_optimizers: Vec::new(),
            keyword_injectors: Vec::new(),
            bias_rules: HashMap::new(),
        }
    }

    /// 设置固定偏移量规则列表，内部转换为 HashMap 以支持 O(1) 查找。
    /// 规则按 target 精确匹配（target 已预归一化为 lowercase）。
    pub fn set_bias_rules(&mut self, rules: Vec<BiasRule>) {
        self.bias_rules = rules.into_iter().map(|r| (r.target, r.bias)).collect();
    }

    pub fn add_source(&mut self, source: Arc<dyn DataSource>) {
        self.data_sources.push(source);
    }

    pub fn remove_source(&mut self, component_id: &str) {
        self.data_sources
            .retain(|s| s.component_id() != component_id);
    }

    pub fn add_keyword_optimizer(&mut self, optimizer: Arc<dyn KeywordOptimizer>) {
        self.keyword_optimizers.push(optimizer);
    }

    pub fn remove_keyword_optimizer(&mut self, component_id: &str) {
        self.keyword_optimizers
            .retain(|op| op.component_id() != component_id);
    }

    pub fn add_keyword_injector(&mut self, injector: Arc<dyn KeywordInjector>) {
        self.keyword_injectors.push(injector);
    }

    pub fn remove_keyword_injector(&mut self, component_id: &str) {
        self.keyword_injectors
            .retain(|inj| inj.component_id() != component_id);
    }

    /// 收集数据源候选项并统一过关键字处理流水线（优化器只排序一次、候选只遍历一次）。
    /// 沉浸式插件候选不在此收集，由调用方经 CachedCandidateData::add_plugin_candidate
    /// 单独并入缓存。
    pub async fn collect(&self) -> CachedCandidateData {
        // 并发拉取所有数据源，消除慢数据源对总采集耗时的串行累加。
        let fetched = futures_util::future::join_all(
            self.data_sources
                .iter()
                .map(|source| source.fetch_candidates()),
        )
        .await;
        let total: usize = fetched.iter().map(|c| c.get_candidates().len()).sum();
        let mut raw: Vec<SearchCandidate> = Vec::with_capacity(total);
        for cache in fetched {
            raw.extend(cache.get_candidates().iter().cloned());
        }

        // 优化器按 priority 升序（一次构建，供全部候选复用）
        let mut sorted: Vec<&dyn KeywordOptimizer> =
            self.keyword_optimizers.iter().map(|a| a.as_ref()).collect();
        sorted.sort_by_key(|op| op.get_priority());

        // 注入器无需排序
        let injectors: Vec<&dyn KeywordInjector> =
            self.keyword_injectors.iter().map(|a| a.as_ref()).collect();

        let processed = self
            .process_candidates_batch(raw, &sorted, &injectors)
            .await;

        // 统一去重 + 分配 id（重建索引）
        let mut candidates = CachedCandidateData::new();
        for c in processed {
            candidates.add_candidate(c);
        }
        candidates
    }

    /// 对单个候选运行完整关键字处理流水线（纯函数，值进值出）：
    /// 保留候选自带 keywords → 名称派生（优化器链）→ 注入器 → 去重 → 固定偏置。
    /// `sorted` / `injectors` 由调用方一次性构建传入。
    pub async fn process_candidate(
        &self,
        candidate: SearchCandidate,
        sorted: &[&dyn KeywordOptimizer],
        injectors: &[&dyn KeywordInjector],
    ) -> SearchCandidate {
        self.process_candidates_batch(vec![candidate], sorted, injectors)
            .await
            .into_iter()
            .next()
            .expect("单候选批量处理必返回单个候选项")
    }

    /// 批量对一组候选执行关键词管道：按 DAG 层对优化器分批（256 条）调用 `optimize_batch`，
    /// 再按 256 条分批调用注入器 `inject_keywords_batch`，最后回填去重与固定偏置。
    async fn process_candidates_batch(
        &self,
        mut candidates: Vec<SearchCandidate>,
        sorted: &[&dyn KeywordOptimizer],
        injectors: &[&dyn KeywordInjector],
    ) -> Vec<SearchCandidate> {
        if candidates.is_empty() {
            return candidates;
        }

        let derived_keywords = {
            let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
            Self::apply_keyword_optimizers_batch(&names, sorted).await
        };

        let mut injected_per_cand: Vec<Vec<String>> = vec![Vec::new(); candidates.len()];
        for injector in injectors {
            for (chunk_idx, chunk) in candidates.chunks(KEYWORD_BATCH_SIZE).enumerate() {
                let offset = chunk_idx * KEYWORD_BATCH_SIZE;
                let batch_out = injector.inject_keywords_batch(chunk).await;
                if batch_out.len() == chunk.len() {
                    for (local_idx, kws) in batch_out.into_iter().enumerate() {
                        injected_per_cand[offset + local_idx].extend(kws);
                    }
                } else {
                    tracing::warn!(
                        component_id = injector.component_id(),
                        expected = chunk.len(),
                        actual = batch_out.len(),
                        "keyword injector inject_keywords_batch 返回长度与输入不匹配，本批降级为空集合"
                    );
                }
            }
        }

        for ((candidate, opt_kws), inj_kws) in candidates
            .iter_mut()
            .zip(derived_keywords)
            .zip(injected_per_cand)
        {
            let mut keywords = std::mem::take(&mut candidate.keywords);
            keywords.extend(
                candidate
                    .trigger_keywords
                    .iter()
                    .map(|k| k.trim().to_lowercase())
                    .filter(|k| !k.is_empty()),
            );
            keywords.extend(opt_kws);
            keywords.extend(inj_kws);
            candidate.keywords = Self::deduplicate_keywords(keywords);
            let target = candidate.target.payload().to_ascii_lowercase();
            if let Some(bias) = self.bias_rules.get(&target) {
                candidate.bias += bias;
            }
        }

        candidates
    }

    // 对单个名称运行受控 DAG 关键词优化流水线（DAG-lite），返回去重后的关键词列表。
    //
    // 参数 `sorted` 必须已按 `get_priority()` 升序排列（调用方负责排序一次复用）。
    async fn apply_keyword_optimizers(name: &str, sorted: &[&dyn KeywordOptimizer]) -> Vec<String> {
        Self::apply_keyword_optimizers_batch(&[name], sorted)
            .await
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    // 对一批名称按 DAG 层（OriginalName / NormalizedBase / OptimizerOutput / Refined）批量运行关键词优化流水线：
    //
    // 1. 归一化小写基 = 去版本 + 折叠空格的展示名小写，恒进最终关键词池
    //    （对齐 legacy convert_search_keywords 的 original_lower 公共起点）；
    //    完整展示名（含版本、折叠空格、小写）作为增强关键词一并进池，
    //    保证「输含版本完整名」仍可命中（legacy 无此召回，属超集增强）。
    //    原始大小写名不进池。
    // 2. 逐优化器按 `get_priority()` 升序执行：收集所有候选在本层的输入词条，
    //    去重展平后按 `KEYWORD_BATCH_SIZE`（256）分批调用 `optimize_batch`，
    //    再按候选映射精确回填各候选的 `final_pool` 与 `outputs`（producer 注册表）。
    // 3. 依赖执行序约束：producer 的 priority 必须小于消费者（升序遍历保证
    //    producer 先运行）；违反该约束（producer 未注册/未产出/priority 逆序）
    //    时消费者静默空输入并记 warn 日志，依赖配置方保证约束。
    // 参数 `sorted` 必须已按 `get_priority()` 升序排列（调用方负责排序一次复用）。
    async fn apply_keyword_optimizers_batch(
        names: &[&str],
        sorted: &[&dyn KeywordOptimizer],
    ) -> Vec<Vec<String>> {
        if names.is_empty() {
            return Vec::new();
        }

        // 归一化小写基与初始去重池（保持首见顺序，与最终 deduplicate_keywords 严格等价）。
        let mut bases: Vec<String> = Vec::with_capacity(names.len());
        let mut final_pools: Vec<Vec<String>> = Vec::with_capacity(names.len());
        let mut seen_pools: Vec<HashSet<String>> = Vec::with_capacity(names.len());
        for &name in names {
            let base = collapse_repeated_spaces(&remove_version_number(name).to_lowercase());
            let full_lower = collapse_repeated_spaces(&name.to_lowercase());
            let mut pool = Vec::with_capacity(8);
            let mut seen = HashSet::new();
            if seen.insert(base.clone()) {
                pool.push(base.clone());
            }
            if seen.insert(full_lower.clone()) {
                pool.push(full_lower);
            }
            bases.push(base);
            final_pools.push(pool);
            seen_pools.push(seen);
        }

        // 各候选的优化器登记输出：component_id -> 该优化器产出的关键词。
        let mut outputs: Vec<HashMap<String, Vec<String>>> = vec![HashMap::new(); names.len()];

        for optimizer in sorted {
            let comp_id = optimizer.component_id();
            let source = optimizer.input_source();

            let mut unique_inputs: Vec<String> = Vec::new();
            let mut input_to_idx: HashMap<String, usize> = HashMap::new();
            let mut per_cand_indices: Vec<Vec<usize>> = Vec::with_capacity(names.len());

            let mut intern = |kw: &str| -> usize {
                if let Some(&idx) = input_to_idx.get(kw) {
                    return idx;
                }
                let idx = unique_inputs.len();
                let owned = kw.to_string();
                input_to_idx.insert(owned.clone(), idx);
                unique_inputs.push(owned);
                idx
            };

            match &source {
                KeywordInputSource::OriginalName => {
                    for &name in names {
                        per_cand_indices.push(vec![intern(name)]);
                    }
                }
                KeywordInputSource::NormalizedBase => {
                    for base in &bases {
                        per_cand_indices.push(vec![intern(base)]);
                    }
                }
                KeywordInputSource::Refined => {
                    for pool in &final_pools {
                        let indices = pool.iter().map(|kw| intern(kw)).collect();
                        per_cand_indices.push(indices);
                    }
                }
                KeywordInputSource::OptimizerOutput { producer_id } => {
                    let missing_producer = outputs
                        .first()
                        .is_some_and(|map| !map.contains_key(producer_id));
                    if missing_producer {
                        tracing::warn!(
                            "keyword optimizer '{}' 引用 producer '{}' 无登记产物（producer 未注册/未产出/priority 逆序），本次为空输入",
                            comp_id,
                            producer_id
                        );
                    }
                    for cand_outputs in &outputs {
                        let indices = match cand_outputs.get(producer_id) {
                            Some(srcs) => srcs.iter().map(|kw| intern(kw)).collect(),
                            None => Vec::new(),
                        };
                        per_cand_indices.push(indices);
                    }
                }
            }

            let mut unique_outputs: Vec<Vec<String>> = Vec::with_capacity(unique_inputs.len());
            for chunk in unique_inputs.chunks(KEYWORD_BATCH_SIZE) {
                let batch_out = optimizer.optimize_batch(chunk).await;
                if batch_out.len() == chunk.len() {
                    unique_outputs.extend(batch_out);
                } else {
                    tracing::warn!(
                        component_id = comp_id,
                        expected = chunk.len(),
                        actual = batch_out.len(),
                        "keyword optimizer optimize_batch 返回长度与输入不匹配，本批降级为空集合"
                    );
                    unique_outputs.resize_with(unique_outputs.len() + chunk.len(), Vec::new);
                }
            }

            for (cand_idx, indices) in per_cand_indices.into_iter().enumerate() {
                let mut produced = Vec::new();
                for idx in indices {
                    let kws = &unique_outputs[idx];
                    produced.extend(kws.iter().cloned());
                    for kw in kws {
                        if seen_pools[cand_idx].insert(kw.clone()) {
                            final_pools[cand_idx].push(kw.clone());
                        }
                    }
                }
                outputs[cand_idx].insert(comp_id.to_string(), produced);
            }
        }

        final_pools
    }

    fn deduplicate_keywords(keywords: Vec<String>) -> Vec<String> {
        let mut seen = HashSet::new();
        keywords
            .into_iter()
            .filter(|k| seen.insert(k.clone()))
            .collect()
    }

    /// 调试用：对单个名称运行关键字优化器链，返回所有生成的关键字。
    /// 不修改候选项缓存。内部自行排序后调用共享逻辑。
    pub async fn generate_keywords_for_name(&self, name: &str) -> Vec<String> {
        let mut sorted: Vec<&dyn KeywordOptimizer> =
            self.keyword_optimizers.iter().map(|a| a.as_ref()).collect();
        sorted.sort_by_key(|op| op.get_priority());
        Self::apply_keyword_optimizers(name, &sorted).await
    }

    /// 根据 component_id 查找已注册的 Configurable 组件。
    /// 参数：component_id - 组件标识符。
    /// 返回：找到则返回组件引用，否则返回 None。
    pub fn find_configurable(&self, component_id: &str) -> Option<Arc<dyn Configurable>> {
        // 先从数据源中查找
        if let Some(found) = self
            .data_sources
            .iter()
            .find(|s| s.component_id() == component_id)
            .map(|s| s.clone() as Arc<dyn Configurable>)
        {
            return Some(found);
        }
        // 再从关键词优化器中查找
        if let Some(found) = self
            .keyword_optimizers
            .iter()
            .find(|op| op.component_id() == component_id)
            .map(|op| op.clone() as Arc<dyn Configurable>)
        {
            return Some(found);
        }
        // 最后从关键词注入器中查找
        self.keyword_injectors
            .iter()
            .find(|inj| inj.component_id() == component_id)
            .map(|inj| inj.clone() as Arc<dyn Configurable>)
    }
}

impl Default for CandidatePipeline {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hare_plugin_api::KeywordInputSource;
    use hare_plugin_api::config::{ComponentCore, ComponentType, SettingDefinition};

    #[async_trait]
    impl Configurable for MarkerOptimizer {
        fn core(&self) -> &ComponentCore {
            // 组件 ID 经 core() 读取（登记输出以 component_id 为 key），
            // 桩必须提供真实 core 而非 panic。
            &self.component_id_core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            vec![]
        }
    }

    struct MarkerOptimizer {
        component_id_core: ComponentCore,
        priority: u32,
        source: KeywordInputSource,
        marker: &'static str,
    }

    fn marker(
        id: &'static str,
        priority: u32,
        source: KeywordInputSource,
        marker: &'static str,
    ) -> MarkerOptimizer {
        MarkerOptimizer {
            component_id_core: ComponentCore::new(
                id.to_string(),
                id.to_string(),
                String::new(),
                ComponentType::KeywordOptimizer,
                priority,
            ),
            priority,
            source,
            marker,
        }
    }

    fn marker_output(
        id: &'static str,
        priority: u32,
        producer_id: &'static str,
        marker: &'static str,
    ) -> MarkerOptimizer {
        MarkerOptimizer {
            component_id_core: ComponentCore::new(
                id.to_string(),
                id.to_string(),
                String::new(),
                ComponentType::KeywordOptimizer,
                priority,
            ),
            priority,
            source: KeywordInputSource::OptimizerOutput {
                producer_id: producer_id.to_string(),
            },
            marker,
        }
    }

    #[async_trait]
    impl KeywordOptimizer for MarkerOptimizer {
        async fn optimize(&self, keyword: &str) -> Vec<String> {
            let out = format!("{keyword}{}", self.marker);
            if out == keyword {
                Vec::new()
            } else {
                vec![out]
            }
        }
        fn input_source(&self) -> KeywordInputSource {
            self.source.clone()
        }
        fn get_priority(&self) -> u32 {
            self.priority
        }
    }

    /// 产物登记 + 跨优化器引用正确性：
    /// - `NormalizedBase` 优化器（生产者 b）的输出以自身 component_id 登记；
    /// - `OptimizerOutput` 消费者（c）只吃 b 的登记产物，不吃归一化基或原始名
    ///   派生词（杜绝 QQ yin le→QQ→qq 式跨层污染）。
    #[tokio::test]
    async fn optimizer_output_consumes_only_producer_output() {
        let opts: Vec<MarkerOptimizer> = vec![
            marker("a-orig", 10, KeywordInputSource::OriginalName, "-orig"),
            marker("b-prod", 20, KeywordInputSource::NormalizedBase, "-prod"),
            marker_output("c-cons", 30, "b-prod", "-cons"),
            marker("d-refined", 40, KeywordInputSource::Refined, "-ref"),
        ];
        let sorted: Vec<&dyn KeywordOptimizer> =
            opts.iter().map(|o| o as &dyn KeywordOptimizer).collect();
        let out = CandidatePipeline::apply_keyword_optimizers("QQ音乐", &sorted).await;

        // 归一化基恒在：qq音乐
        assert!(out.contains(&"qq音乐".to_string()), "缺归一化基: {out:?}");
        // OriginalName 层：只吃原始名一次 → QQ音乐-orig
        assert!(
            out.contains(&"QQ音乐-orig".to_string()),
            "OriginalName 应作用于原始名: {out:?}"
        );
        // 生产者 b 吃归一化基 → qq音乐-prod
        assert!(
            out.contains(&"qq音乐-prod".to_string()),
            "NormalizedBase 生产者应作用于归一化基: {out:?}"
        );
        // 消费者 c 只吃 b 的产物 → qq音乐-prod-cons
        assert!(
            out.contains(&"qq音乐-prod-cons".to_string()),
            "OptimizerOutput 应消费生产者输出: {out:?}"
        );
        // 防污染断言：消费者只应吃生产者输出（-cons 只能出现在 -prod-cons 中，
        // 不允许 -orig-cons / 单独 -cons 挂在基或其他产物上）。
        assert!(
            !out.iter()
                .filter(|k| k.ends_with("-cons"))
                .any(|k| !k.ends_with("-prod-cons")),
            "消费者只应消费生产者输出: {out:?}"
        );
        // Refined 层吃最终池全体 → 应有各 -ref 变体；但 Refined 在 c 之后跑，见 refined 测试。
        assert!(
            out.iter().any(|k| k.ends_with("-ref")),
            "Refined 应消费最终池: {out:?}"
        );
    }

    /// Refined 层消费当前最终池全体（幂等精化器语义），输出进入后续精化输入。
    #[tokio::test]
    async fn refined_consumes_full_pool_in_priority_order() {
        let opts: Vec<MarkerOptimizer> = vec![
            marker("x", 10, KeywordInputSource::Refined, "-x"),
            marker("y", 20, KeywordInputSource::Refined, "-y"),
        ];
        let sorted: Vec<&dyn KeywordOptimizer> =
            opts.iter().map(|o| o as &dyn KeywordOptimizer).collect();
        let out = CandidatePipeline::apply_keyword_optimizers("abc", &sorted).await;
        // x 吃 [abc] → abc-x；y 吃 [abc, abc-x]（快照含 x 产物）→ abc-y, abc-x-y。
        assert!(out.contains(&"abc-x".to_string()), "缺 x 产物: {out:?}");
        assert!(out.contains(&"abc-y".to_string()), "缺 y 产物: {out:?}");
        assert!(
            out.contains(&"abc-x-y".to_string()),
            "Refined 应按优先级吃到前序精化产物: {out:?}"
        );
        // 自身输出不回流到自身（x 不会产出 abc-x-x）。
        assert!(
            !out.iter().any(|k| k.contains("-x-x")),
            "Refined 产物不应回流给自身: {out:?}"
        );
    }

    /// 归一化小写基对齐 legacy：base 去版本号（clean name），完整含版本名作增强进池。
    /// 带版本号名称（PowerPoint 2024）的 NormalizedBase 消费者应作用于
    /// 去版本 clean 名（powerpoint），而非含版本的 powerpoint 2024——
    /// 与 legacy convert_search_keywords 的 original_lower 语义一致。
    #[tokio::test]
    async fn normalized_base_strips_version_like_legacy() {
        let opts: Vec<MarkerOptimizer> = vec![
            marker("base-cons", 10, KeywordInputSource::NormalizedBase, "-nb"),
            marker("full-cons", 20, KeywordInputSource::Refined, "-ref"),
        ];
        let sorted: Vec<&dyn KeywordOptimizer> =
            opts.iter().map(|o| o as &dyn KeywordOptimizer).collect();
        let out = CandidatePipeline::apply_keyword_optimizers("PowerPoint 2024", &sorted).await;

        // 归一化基 = 去版本 clean 名（legacy original_lower 语义）
        assert!(
            out.contains(&"powerpoint".to_string()),
            "缺 clean base: {out:?}"
        );
        // NormalizedBase 消费者吃 clean 名，不携带版本号
        assert!(
            out.contains(&"powerpoint-nb".to_string()),
            "NormalizedBase 应作用于去版本名: {out:?}"
        );
        // 完整含版本名作为增强关键词保留（全名精确召回）
        assert!(
            out.contains(&"powerpoint 2024".to_string()),
            "缺完整含版本名增强关键词: {out:?}"
        );
        // Refined 吃全池（含 clean base 与完整名）
        assert!(
            out.iter().any(|k| k.ends_with("-ref")),
            "Refined 应消费全池: {out:?}"
        );
        // 防回归：版本号不得混入派生词（legacy 不会产出 p2，此处断言 clean 派生无数字尾缀）
        assert!(
            !out.iter().any(|k| k.ends_with("2024-nb")),
            "NormalizedBase 产物不应携带版本号: {out:?}"
        );
    }

    /// 3 个各耗时 100ms 的 DataSource 并发采集，总耗时应 < 220ms（证明 join_all 并发而非 300ms 串行）。
    #[tokio::test]
    async fn collect_fetches_data_sources_concurrently() {
        use hare_plugin_api::ExecutionTarget;
        use hare_plugin_api::services::IconRequest;

        /// 模拟耗时数据源测试桩：等待固定延迟后产出单个候选项，用于验证 `collect` 并发拉取。
        ///
        /// 仅限本测试函数内使用。
        struct DelayedDataSource {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 模拟采集延迟时长。
            delay: std::time::Duration,
            /// 产出的候选项显示名。
            candidate_name: String,
        }

        #[async_trait]
        impl Configurable for DelayedDataSource {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl DataSource for DelayedDataSource {
            async fn fetch_candidates(&self) -> CachedCandidateData {
                tokio::time::sleep(self.delay).await;
                let mut cache = CachedCandidateData::new();
                cache.add_candidate(SearchCandidate {
                    id: 0,
                    name: self.candidate_name.clone(),
                    icon: IconRequest::Path(String::new()),
                    target: ExecutionTarget::App(self.candidate_name.clone()),
                    keywords: Vec::new(),
                    bias: 0.0,
                    trigger_keywords: Vec::new(),
                });
                cache
            }
        }

        let mut pipeline = CandidatePipeline::new();
        for idx in 1..=3 {
            pipeline.add_source(Arc::new(DelayedDataSource {
                core: ComponentCore::new(
                    format!("ds-{idx}"),
                    format!("DS {idx}"),
                    String::new(),
                    ComponentType::DataSource,
                    idx,
                ),
                delay: std::time::Duration::from_millis(100),
                candidate_name: format!("app-{idx}"),
            }));
        }

        let start = std::time::Instant::now();
        let data = pipeline.collect().await;
        let elapsed = start.elapsed();

        assert_eq!(data.get_candidates().len(), 3);
        assert!(
            elapsed < std::time::Duration::from_millis(220),
            "3 个 100ms DataSource 应并发在 < 220ms 完成，实际耗时: {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn batched_keyword_pipeline_preserves_dag_semantics_and_caps_rpc_count() {
        use hare_plugin_api::ExecutionTarget;
        use hare_plugin_api::services::IconRequest;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// 静态测试数据源：直接产出预构造候选项列表。
        ///
        /// 仅限本测试函数内使用。
        struct VecDataSource {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 待输出的候选项集合。
            items: Vec<SearchCandidate>,
        }

        #[async_trait]
        impl Configurable for VecDataSource {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl DataSource for VecDataSource {
            async fn fetch_candidates(&self) -> CachedCandidateData {
                let mut cache = CachedCandidateData::new();
                for item in &self.items {
                    cache.add_candidate(item.clone());
                }
                cache
            }
        }

        /// 计次批量关键词优化器测试桩：记录逐条与批量调用次数，校验单批不超过 256 条。
        ///
        /// 仅限本测试函数内使用。
        struct CountingBatchOptimizer {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 优化器优先顺序。
            priority: u32,
            /// 声明的 DAG 输入来源层。
            source: KeywordInputSource,
            /// 单条 `optimize` 调用计数（批处理路径下应保持为 0）。
            single_calls: AtomicUsize,
            /// 批量 `optimize_batch` 调用计数。
            batch_calls: AtomicUsize,
            /// 单批观测到的最大输入条数。
            max_batch_len: AtomicUsize,
            /// 输出附加后缀标识。
            tag: &'static str,
        }

        impl CountingBatchOptimizer {
            fn new(id: &str, priority: u32, source: KeywordInputSource, tag: &'static str) -> Self {
                Self {
                    core: ComponentCore::new(
                        id.to_string(),
                        id.to_string(),
                        String::new(),
                        ComponentType::KeywordOptimizer,
                        priority,
                    ),
                    priority,
                    source,
                    single_calls: AtomicUsize::new(0),
                    batch_calls: AtomicUsize::new(0),
                    max_batch_len: AtomicUsize::new(0),
                    tag,
                }
            }
        }

        #[async_trait]
        impl Configurable for CountingBatchOptimizer {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl KeywordOptimizer for CountingBatchOptimizer {
            async fn optimize(&self, keyword: &str) -> Vec<String> {
                self.single_calls.fetch_add(1, Ordering::SeqCst);
                if keyword.is_empty() {
                    Vec::new()
                } else {
                    vec![format!("{keyword}{}", self.tag), "shared-dup".to_string()]
                }
            }

            async fn optimize_batch(&self, keywords: &[String]) -> Vec<Vec<String>> {
                self.batch_calls.fetch_add(1, Ordering::SeqCst);
                self.max_batch_len
                    .fetch_max(keywords.len(), Ordering::SeqCst);
                keywords
                    .iter()
                    .map(|k| {
                        if k.is_empty() {
                            Vec::new()
                        } else {
                            vec![format!("{k}{}", self.tag), "shared-dup".to_string()]
                        }
                    })
                    .collect()
            }

            fn get_priority(&self) -> u32 {
                self.priority
            }

            fn input_source(&self) -> KeywordInputSource {
                self.source.clone()
            }
        }

        /// 计次批量关键词注入器测试桩：记录逐条与批量调用次数，校验单批不超过 256 条。
        ///
        /// 仅限本测试函数内使用。
        struct CountingBatchInjector {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 单条 `inject_keywords` 调用计数（批处理路径下应保持为 0）。
            single_calls: AtomicUsize,
            /// 批量 `inject_keywords_batch` 调用计数。
            batch_calls: AtomicUsize,
            /// 单批观测到的最大候选条数。
            max_batch_len: AtomicUsize,
        }

        impl CountingBatchInjector {
            fn new(id: &str) -> Self {
                Self {
                    core: ComponentCore::new(
                        id.to_string(),
                        id.to_string(),
                        String::new(),
                        ComponentType::KeywordInjector,
                        50,
                    ),
                    single_calls: AtomicUsize::new(0),
                    batch_calls: AtomicUsize::new(0),
                    max_batch_len: AtomicUsize::new(0),
                }
            }
        }

        #[async_trait]
        impl Configurable for CountingBatchInjector {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl KeywordInjector for CountingBatchInjector {
            async fn inject_keywords(&self, candidate: &SearchCandidate) -> Vec<String> {
                self.single_calls.fetch_add(1, Ordering::SeqCst);
                vec![
                    format!("inj:{}", candidate.target.payload()),
                    "shared-dup".to_string(),
                ]
            }

            async fn inject_keywords_batch(
                &self,
                candidates: &[SearchCandidate],
            ) -> Vec<Vec<String>> {
                self.batch_calls.fetch_add(1, Ordering::SeqCst);
                self.max_batch_len
                    .fetch_max(candidates.len(), Ordering::SeqCst);
                candidates
                    .iter()
                    .map(|c| {
                        vec![
                            format!("inj:{}", c.target.payload()),
                            "shared-dup".to_string(),
                        ]
                    })
                    .collect()
            }
        }

        // 1) 1,000 个唯一候选：校验 NormalizedBase 优化器与注入器各仅调 4 次批量接口（合计 8 <= 16）
        let items_1000: Vec<SearchCandidate> = (0..1_000)
            .map(|idx| SearchCandidate {
                id: 0,
                name: format!("App-{idx:04}"),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::Path(format!("C:\\apps\\app-{idx:04}.exe")),
                keywords: vec![format!("src-{idx:04}")],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            })
            .collect();

        let opt_1000 = Arc::new(CountingBatchOptimizer::new(
            "opt-nb",
            10,
            KeywordInputSource::NormalizedBase,
            "-nb",
        ));
        let inj_1000 = Arc::new(CountingBatchInjector::new("inj-1"));

        let mut pipeline_1000 = CandidatePipeline::new();
        pipeline_1000.add_source(Arc::new(VecDataSource {
            core: ComponentCore::new(
                "ds-1000".into(),
                "DS 1000".into(),
                String::new(),
                ComponentType::DataSource,
                1,
            ),
            items: items_1000.clone(),
        }));
        pipeline_1000.add_keyword_optimizer(opt_1000.clone());
        pipeline_1000.add_keyword_injector(inj_1000.clone());

        let collected_1000 = pipeline_1000.collect().await;
        assert_eq!(collected_1000.get_candidates().len(), 1_000);
        assert_eq!(opt_1000.single_calls.load(Ordering::SeqCst), 0);
        assert_eq!(inj_1000.single_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            opt_1000.batch_calls.load(Ordering::SeqCst),
            4,
            "1,000 个唯一候选的 optimize_batch 应分 4 批 (ceil(1000/256))"
        );
        assert_eq!(
            inj_1000.batch_calls.load(Ordering::SeqCst),
            4,
            "1,000 个候选的 inject_keywords_batch 应分 4 批 (ceil(1000/256))"
        );
        assert!(opt_1000.max_batch_len.load(Ordering::SeqCst) <= 256);
        assert!(inj_1000.max_batch_len.load(Ordering::SeqCst) <= 256);
        assert!(
            opt_1000.batch_calls.load(Ordering::SeqCst)
                + inj_1000.batch_calls.load(Ordering::SeqCst)
                <= 16
        );

        for (idx, cand) in collected_1000.get_candidates().iter().enumerate() {
            assert_eq!(
                cand.keywords,
                vec![
                    format!("src-{idx:04}"),
                    format!("app-{idx:04}"),
                    format!("app-{idx:04}-nb"),
                    "shared-dup".to_string(),
                    format!("inj:C:\\apps\\app-{idx:04}.exe"),
                ]
            );
        }

        // 2) 全 4 层 DAG 语义等价验证：OriginalName -> NormalizedBase -> OptimizerOutput -> Refined + Injector + 重复名称去重
        let dag_items = vec![
            SearchCandidate {
                id: 0,
                name: "QQMusic 2024".into(),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::Path("C:\\QQMusic.exe".into()),
                keywords: vec!["qq-init".into(), "shared-dup".into()],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            },
            SearchCandidate {
                id: 0,
                name: "Chrome".into(),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::Path("C:\\Chrome1.exe".into()),
                keywords: vec![],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            },
            SearchCandidate {
                id: 0,
                name: "Chrome 2025".into(),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::Path("C:\\Chrome2.exe".into()),
                keywords: vec!["chrome-init".into()],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            },
            SearchCandidate {
                id: 0,
                name: "PowerPoint 2024".into(),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::Path("C:\\PPT.exe".into()),
                keywords: vec![],
                bias: 0.0,
                trigger_keywords: Vec::new(),
            },
        ];

        let dag_orig = Arc::new(CountingBatchOptimizer::new(
            "dag-orig",
            10,
            KeywordInputSource::OriginalName,
            "-orig",
        ));
        let dag_prod = Arc::new(CountingBatchOptimizer::new(
            "dag-prod",
            20,
            KeywordInputSource::NormalizedBase,
            "-prod",
        ));
        let dag_cons = Arc::new(CountingBatchOptimizer::new(
            "dag-cons",
            30,
            KeywordInputSource::OptimizerOutput {
                producer_id: "dag-prod".to_string(),
            },
            "-cons",
        ));
        let dag_cons2 = Arc::new(CountingBatchOptimizer::new(
            "dag-cons2",
            35,
            KeywordInputSource::OptimizerOutput {
                producer_id: "dag-cons".to_string(),
            },
            "-cons2",
        ));
        let dag_missing_prod = Arc::new(CountingBatchOptimizer::new(
            "dag-missing",
            38,
            KeywordInputSource::OptimizerOutput {
                producer_id: "non-existent-producer".to_string(),
            },
            "-missing",
        ));
        let dag_ref = Arc::new(CountingBatchOptimizer::new(
            "dag-ref",
            40,
            KeywordInputSource::Refined,
            "-ref",
        ));
        let dag_inj = Arc::new(CountingBatchInjector::new("dag-inj"));

        let mut dag_pipeline = CandidatePipeline::new();
        dag_pipeline.add_source(Arc::new(VecDataSource {
            core: ComponentCore::new(
                "ds-dag".into(),
                "DS DAG".into(),
                String::new(),
                ComponentType::DataSource,
                1,
            ),
            items: dag_items.clone(),
        }));
        // 故意乱序注册，验证按 priority 升序执行（含多跳 OptimizerOutput 依赖与缺失 producer 降级）
        dag_pipeline.add_keyword_optimizer(dag_ref.clone());
        dag_pipeline.add_keyword_optimizer(dag_missing_prod.clone());
        dag_pipeline.add_keyword_optimizer(dag_cons2.clone());
        dag_pipeline.add_keyword_optimizer(dag_cons.clone());
        dag_pipeline.add_keyword_optimizer(dag_orig.clone());
        dag_pipeline.add_keyword_optimizer(dag_prod.clone());
        dag_pipeline.add_keyword_injector(dag_inj.clone());

        let dag_collected = dag_pipeline.collect().await;
        assert_eq!(
            dag_missing_prod.batch_calls.load(Ordering::SeqCst),
            0,
            "缺失 producer 的 OptimizerOutput 空输入不应发起批量调用"
        );

        // 构造与原逐条语义严格等价的参照输出
        let serial_opts: Vec<&dyn KeywordOptimizer> = vec![
            dag_orig.as_ref(),
            dag_prod.as_ref(),
            dag_cons.as_ref(),
            dag_cons2.as_ref(),
            dag_missing_prod.as_ref(),
            dag_ref.as_ref(),
        ];
        for (idx, item) in dag_items.iter().enumerate() {
            let mut expected_kw = item.keywords.clone();
            let base = collapse_repeated_spaces(&remove_version_number(&item.name).to_lowercase());
            let full_lower = collapse_repeated_spaces(&item.name.to_lowercase());
            let mut pool = vec![base.clone(), full_lower];
            let mut outputs: HashMap<String, Vec<String>> = HashMap::new();
            for op in &serial_opts {
                let produced = match op.input_source() {
                    KeywordInputSource::OriginalName => op.optimize(&item.name).await,
                    KeywordInputSource::NormalizedBase => op.optimize(&base).await,
                    KeywordInputSource::Refined => {
                        let snap = pool.clone();
                        let mut out = Vec::new();
                        for s in snap {
                            out.extend(op.optimize(&s).await);
                        }
                        out
                    }
                    KeywordInputSource::OptimizerOutput { producer_id } => {
                        let srcs = outputs.get(&producer_id).cloned().unwrap_or_default();
                        let mut out = Vec::new();
                        for s in srcs {
                            out.extend(op.optimize(&s).await);
                        }
                        out
                    }
                };
                pool.extend(produced.iter().cloned());
                outputs.insert(op.component_id().to_string(), produced);
            }
            expected_kw.extend(CandidatePipeline::deduplicate_keywords(pool));
            expected_kw.extend(dag_inj.inject_keywords(item).await);
            let expected_kw = CandidatePipeline::deduplicate_keywords(expected_kw);

            assert_eq!(
                dag_collected.get_candidates()[idx].keywords,
                expected_kw,
                "第 {idx} 个候选的批量 DAG 产出必须与逐条模式完全一致"
            );
        }
    }

    /// 验证单批异常（返回长度不匹配/空集合降级）仅影响对应批与对应组件，不中断其余批、优化器及注入器。
    #[tokio::test]
    async fn batched_keyword_pipeline_degrades_gracefully_on_batch_mismatch() {
        use hare_plugin_api::ExecutionTarget;
        use hare_plugin_api::services::IconRequest;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// 静态测试数据源：输出指定候选列表。
        ///
        /// 仅限本测试函数内使用。
        struct StaticSource {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 待返回的候选项列表。
            items: Vec<SearchCandidate>,
        }

        #[async_trait]
        impl Configurable for StaticSource {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl DataSource for StaticSource {
            async fn fetch_candidates(&self) -> CachedCandidateData {
                let mut cache = CachedCandidateData::new();
                for item in &self.items {
                    cache.add_candidate(item.clone());
                }
                cache
            }
        }

        /// 按批号故障的优化器桩：在指定批号故意返回长度不匹配的数组，模拟异常降级。
        ///
        /// 仅限本测试函数内使用。
        struct FlakyBatchOptimizer {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 优化器优先级。
            priority: u32,
            /// 第几批（0-based）返回错误长度；None 表示全批正常。
            fail_batch_idx: Option<usize>,
            /// 当前批计数器。
            call_idx: AtomicUsize,
            /// 正常批次添加的后缀。
            suffix: &'static str,
        }

        #[async_trait]
        impl Configurable for FlakyBatchOptimizer {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl KeywordOptimizer for FlakyBatchOptimizer {
            async fn optimize(&self, keyword: &str) -> Vec<String> {
                vec![format!("{keyword}{}", self.suffix)]
            }

            async fn optimize_batch(&self, keywords: &[String]) -> Vec<Vec<String>> {
                let idx = self.call_idx.fetch_add(1, Ordering::SeqCst);
                if self.fail_batch_idx == Some(idx) {
                    // 故意返回错误长度，验证 CandidatePipeline 只跳过本批
                    return vec![vec!["should-be-ignored".to_string()]];
                }
                keywords
                    .iter()
                    .map(|k| vec![format!("{k}{}", self.suffix)])
                    .collect()
            }

            fn get_priority(&self) -> u32 {
                self.priority
            }

            fn input_source(&self) -> KeywordInputSource {
                KeywordInputSource::NormalizedBase
            }
        }

        /// 按批号故障的注入器桩：在指定批号故意返回长度不匹配的数组，模拟异常降级。
        ///
        /// 仅限本测试函数内使用。
        struct FlakyBatchInjector {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 第几批（0-based）返回错误长度；None 表示全批正常。
            fail_batch_idx: Option<usize>,
            /// 当前批计数器。
            call_idx: AtomicUsize,
            /// 正常批次添加的前缀。
            prefix: &'static str,
        }

        #[async_trait]
        impl Configurable for FlakyBatchInjector {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl KeywordInjector for FlakyBatchInjector {
            async fn inject_keywords(&self, candidate: &SearchCandidate) -> Vec<String> {
                vec![format!("{}:{}", self.prefix, candidate.name)]
            }

            async fn inject_keywords_batch(
                &self,
                candidates: &[SearchCandidate],
            ) -> Vec<Vec<String>> {
                let idx = self.call_idx.fetch_add(1, Ordering::SeqCst);
                if self.fail_batch_idx == Some(idx) {
                    return Vec::new();
                }
                candidates
                    .iter()
                    .map(|c| vec![format!("{}:{}", self.prefix, c.name)])
                    .collect()
            }
        }

        // 700 个候选 = 3 批 (256, 256, 188)
        let items: Vec<SearchCandidate> = (0..700)
            .map(|idx| SearchCandidate {
                id: 0,
                name: format!("Item-{idx:03}"),
                icon: IconRequest::Path(String::new()),
                target: ExecutionTarget::Path(format!("C:\\items\\item-{idx:03}.exe")),
                keywords: Vec::new(),
                bias: 0.0,
                trigger_keywords: Vec::new(),
            })
            .collect();

        let mut pipeline = CandidatePipeline::new();
        pipeline.add_source(Arc::new(StaticSource {
            core: ComponentCore::new(
                "ds-flaky".into(),
                "DS Flaky".into(),
                String::new(),
                ComponentType::DataSource,
                1,
            ),
            items,
        }));
        pipeline.add_keyword_optimizer(Arc::new(FlakyBatchOptimizer {
            core: ComponentCore::new(
                "opt-flaky".into(),
                "Flaky Opt".into(),
                String::new(),
                ComponentType::KeywordOptimizer,
                10,
            ),
            priority: 10,
            fail_batch_idx: Some(1),
            call_idx: AtomicUsize::new(0),
            suffix: "-flaky",
        }));
        pipeline.add_keyword_optimizer(Arc::new(FlakyBatchOptimizer {
            core: ComponentCore::new(
                "opt-healthy".into(),
                "Healthy Opt".into(),
                String::new(),
                ComponentType::KeywordOptimizer,
                20,
            ),
            priority: 20,
            fail_batch_idx: None,
            call_idx: AtomicUsize::new(0),
            suffix: "-healthy",
        }));
        pipeline.add_keyword_injector(Arc::new(FlakyBatchInjector {
            core: ComponentCore::new(
                "inj-flaky".into(),
                "Flaky Inj".into(),
                String::new(),
                ComponentType::KeywordInjector,
                50,
            ),
            fail_batch_idx: Some(0),
            call_idx: AtomicUsize::new(0),
            prefix: "flaky-inj",
        }));
        pipeline.add_keyword_injector(Arc::new(FlakyBatchInjector {
            core: ComponentCore::new(
                "inj-healthy".into(),
                "Healthy Inj".into(),
                String::new(),
                ComponentType::KeywordInjector,
                50,
            ),
            fail_batch_idx: None,
            call_idx: AtomicUsize::new(0),
            prefix: "ok-inj",
        }));

        let collected = pipeline.collect().await;
        let cands = collected.get_candidates();
        assert_eq!(cands.len(), 700);

        for (idx, cand) in cands.iter().enumerate() {
            let base = format!("item-{idx:03}");
            let opt_flaky_present = cand.keywords.contains(&format!("{base}-flaky"));
            let opt_healthy_present = cand.keywords.contains(&format!("{base}-healthy"));
            let inj_flaky_present = cand.keywords.contains(&format!("flaky-inj:{}", cand.name));
            let inj_healthy_present = cand.keywords.contains(&format!("ok-inj:{}", cand.name));

            // opt-flaky 第 2 批 (256..512) 降级为空，第 1、3 批正常
            assert_eq!(
                opt_flaky_present,
                !(256..512).contains(&idx),
                "opt-flaky 在候选 {idx} 处状态异常: {:?}",
                cand.keywords
            );
            assert!(opt_healthy_present, "opt-healthy 在候选 {idx} 不应受影响");
            // inj-flaky 第 1 批 (0..256) 降级为空，第 2、3 批正常
            assert_eq!(
                inj_flaky_present,
                idx >= 256,
                "inj-flaky 在候选 {idx} 处状态异常: {:?}",
                cand.keywords
            );
            assert!(inj_healthy_present, "inj-healthy 在候选 {idx} 不应受影响");
            assert!(
                !cand.keywords.iter().any(|k| k == "should-be-ignored"),
                "错误长度批次的返回值不得写入候选 {idx}"
            );
        }
    }

    #[tokio::test]
    async fn process_candidates_merges_trigger_keywords_into_searchable_keywords() {
        use hare_plugin_api::ExecutionTarget;
        use hare_plugin_api::config::ConfigError;
        use hare_plugin_api::services::icon_request::IconRequest;

        struct TriggerSource {
            core: ComponentCore,
            items: Vec<SearchCandidate>,
        }
        #[async_trait]
        impl Configurable for TriggerSource {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
            fn get_settings(&self) -> serde_json::Value {
                serde_json::json!({})
            }
            async fn apply_settings(&self, _s: serde_json::Value) -> Result<(), ConfigError> {
                Ok(())
            }
        }
        #[async_trait]
        impl DataSource for TriggerSource {
            async fn fetch_candidates(&self) -> CachedCandidateData {
                let mut data = CachedCandidateData::new();
                for item in &self.items {
                    data.add_candidate(item.clone());
                }
                data
            }
        }

        let mut pipeline = CandidatePipeline::new();
        pipeline.add_source(Arc::new(TriggerSource {
            core: ComponentCore::new(
                "ds-triggers".into(),
                "DS Triggers".into(),
                String::new(),
                ComponentType::DataSource,
                1,
            ),
            items: vec![
                SearchCandidate {
                    id: 0,
                    name: "打开设置".into(),
                    icon: IconRequest::Path(String::new()),
                    target: ExecutionTarget::BuiltinCommand("ShowSettings".into()),
                    keywords: Vec::new(),
                    bias: 0.0,
                    trigger_keywords: vec![
                        "设置".into(),
                        " Settings ".into(),
                        "".into(),
                        "settings".into(),
                    ],
                },
                SearchCandidate {
                    id: 0,
                    name: "百度搜索".into(),
                    icon: IconRequest::Url("https://www.baidu.com/s?wd={}".into()),
                    target: ExecutionTarget::Url("https://www.baidu.com/s?wd={}".into()),
                    keywords: Vec::new(),
                    bias: 0.0,
                    trigger_keywords: vec!["bd".into(), "baidu".into()],
                },
            ],
        }));

        let collected = pipeline.collect().await;
        let index = collected.to_index();
        assert_eq!(index.entries.len(), 2);

        let settings_entry = index
            .entries
            .iter()
            .find(|e| e.name == "打开设置")
            .expect("打开设置候选必须存在");
        assert!(settings_entry.keywords.contains(&"设置".to_string()));
        assert_eq!(
            settings_entry
                .keywords
                .iter()
                .filter(|k| k.as_str() == "settings")
                .count(),
            1,
            "触发词应小写化并去重: {:?}",
            settings_entry.keywords
        );

        let url_entry = index
            .entries
            .iter()
            .find(|e| e.name == "百度搜索")
            .expect("百度搜索候选必须存在");
        assert!(url_entry.keywords.contains(&"bd".to_string()));
        assert!(url_entry.keywords.contains(&"baidu".to_string()));
    }
}
