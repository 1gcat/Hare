use crate::plugin::types::{CandidateId, ExecutionTarget, SearchCandidate};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tracing::{debug, warn};

/// 全局单调递增的候选索引版本号生成器（从 1 起分配，避免与未同步态混淆）。
static NEXT_CANDIDATE_VERSION: AtomicU64 = AtomicU64::new(1);

/// 分配下一个全局单调候选索引版本号。
fn next_candidate_version() -> u64 {
    NEXT_CANDIDATE_VERSION.fetch_add(1, Ordering::Relaxed)
}

/// 轻量化候选项索引条目 —— 仅保留 `SearchEngine` 与 `ScoreBooster` 打分所需字段。
///
/// 使用范围：宿主由 `CachedCandidateData::to_index` 派生、经 `plugin/sync_candidates` 跨进程同步至远端引擎/增强器；
/// 彻底剥离 `IconRequest`（最高 1 MiB）与 `trigger_keywords`，杜绝跨进程大图标字节传输与 SDK 侧伪造空图标。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateIndexEntry {
    /// 候选项在当前缓存中的唯一标识符（1-based 顺序分配）。
    #[serde(rename = "id")]
    pub id: CandidateId,
    /// 候选项展示名称。
    #[serde(rename = "name")]
    pub name: String,
    /// 候选项执行目标（`ScoreBooster` 据此构建持久化统计键）。
    #[serde(rename = "target")]
    pub target: ExecutionTarget,
    /// 经关键词管道优化/注入后的完整检索词列表。
    #[serde(rename = "keywords", default)]
    pub keywords: Vec<String>,
    /// 固定权重偏移（含数据源初始偏置与偏置规则叠加值）。
    #[serde(rename = "bias", default)]
    pub bias: f64,
}

/// 轻量化不可变候选索引快照 —— 服务于 `SearchEngine` 与 `ScoreBooster`。
///
/// 使用范围：宿主侧经 `CachedCandidateData::to_index` / `shared_index` 构造，
/// 插件侧经 `plugin/sync_candidates` 分片重组后常驻内存；热路径仅凭 `version` 校验对齐。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateIndex {
    /// 全局单调递增的索引版本号（每次候选缓存创建或变更自动递增）。
    #[serde(rename = "version")]
    pub version: u64,
    /// 按 1-based `id` 顺序排列的轻量化索引条目列表。
    #[serde(rename = "entries", default)]
    pub entries: Vec<CandidateIndexEntry>,
}

impl CandidateIndex {
    /// 按 `CandidateId` 查找索引条目（1-based 顺序位置 O(1) 快速路径 + 非连续 id 线性兜底）。
    ///
    /// 参数：`id` - 候选项唯一标识符。
    /// 返回：匹配的索引条目引用；不存在时返回 `None`。
    pub fn get(&self, id: CandidateId) -> Option<&CandidateIndexEntry> {
        if let Some(pos) = id.checked_sub(1).and_then(|v| usize::try_from(v).ok())
            && let Some(entry) = self.entries.get(pos)
            && entry.id == id
        {
            return Some(entry);
        }
        self.entries.iter().find(|entry| entry.id == id)
    }
}

#[derive(Clone)]
pub struct CachedCandidateData {
    /// 当前缓存的候选数据
    candidates: Vec<SearchCandidate>,
    /// 候选ID到索引的映射
    index: HashMap<CandidateId, usize>,
    /// 该方法用于去重，只有没有重复的候选项才会被添加到candidates中，重复的候选项会被丢弃掉
    /// 判断的依据：执行目标
    cached_targets: HashSet<ExecutionTarget>,
    /// 该方法用于去重，只有显示名不重复的候选项才会被添加到candidates中
    /// 判断的依据：候选项显示名（忽略大小写）
    cached_display_names: HashSet<String>,
    /// 下一个候选项ID
    next_candidate_id: CandidateId,
    /// 缓存世代：每次全量重建递增。前端确认时回传该世代，
    /// 后端校验不匹配即拒绝——防止缓存刷新后 id 漂移导致确认到错误候选。
    generation: u64,
    /// 全局单调递增的索引版本号（跨实例唯一，供语料缓存与远端索引同步版本比对）。
    version: u64,
    /// 懒构建的轻量化 `CandidateIndex` 缓存；任意写入/世代变更时失效并在下次读取重建。
    cached_index: OnceLock<Arc<CandidateIndex>>,
}

impl Default for CachedCandidateData {
    fn default() -> Self {
        Self::new()
    }
}

impl CachedCandidateData {
    pub fn new() -> Self {
        Self {
            candidates: Vec::new(),
            index: HashMap::new(),
            cached_targets: HashSet::new(),
            cached_display_names: HashSet::new(),
            next_candidate_id: 1,
            generation: 0,
            version: next_candidate_version(),
            cached_index: OnceLock::new(),
        }
    }

    /// 当前缓存世代（前端确认回传比对用）。
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 当前全局单调索引版本号（供 `CandidateIndex` 与远端同步版本对齐）。
    pub fn version(&self) -> u64 {
        self.version
    }

    /// 全量重建完成后递增世代与索引版本：旧确认载荷被 `route_confirm` 拒绝，并使索引缓存失效。
    pub fn bump_generation(&mut self) {
        self.generation += 1;
        self.version = next_candidate_version();
        self.cached_index.take();
    }

    /// 按当前候选列表与版本号构建无损轻量化 `CandidateIndex`（剥离图标与触发词）。
    fn build_index(&self) -> CandidateIndex {
        CandidateIndex {
            version: self.version,
            entries: self
                .candidates
                .iter()
                .map(|c| CandidateIndexEntry {
                    id: c.id,
                    name: c.name.clone(),
                    target: c.target.clone(),
                    keywords: c.keywords.clone(),
                    bias: c.bias,
                })
                .collect(),
        }
    }

    /// 导出无损轻量化候选索引快照（剥离 `IconRequest` 与 `trigger_keywords`）。
    ///
    /// 返回：与当前 `version()` 对齐的 owned `CandidateIndex`。
    pub fn to_index(&self) -> CandidateIndex {
        (*self.shared_index()).clone()
    }

    /// 获取或懒构建共享的不可变 `Arc<CandidateIndex>`（同一快照内多次按键零拷贝复用）。
    pub fn shared_index(&self) -> Arc<CandidateIndex> {
        Arc::clone(
            self.cached_index
                .get_or_init(|| Arc::new(self.build_index())),
        )
    }

    /// 添加一个候选人
    pub fn add_candidate(&mut self, mut candidate: SearchCandidate) {
        if self.has_target(&candidate.target) || self.has_display_name(&candidate.name) {
            debug!(
                "候选项已存在，丢弃重复的候选项: target = {:?}, name = {}",
                candidate.target, candidate.name
            );
            return;
        }
        let candidate_id = self.next_candidate_id;
        candidate.id = candidate_id;
        self.cached_targets.insert(candidate.target.clone());
        self.cached_display_names
            .insert(candidate.name.to_lowercase());
        self.candidates.push(candidate);
        self.index.insert(candidate_id, self.candidates.len() - 1);
        self.next_candidate_id += 1;
        self.version = next_candidate_version();
        self.cached_index.take();
    }

    /// 添加宿主插件候选（沉浸式插件唤醒项）。
    /// 仅按执行目标去重（target 为 ExecutionTarget::Plugin(id)，注册表保证唯一）；
    /// 不按展示名去重——插件候选与数据源候选可能同名，互不丢弃。
    pub fn add_plugin_candidate(&mut self, mut candidate: SearchCandidate) {
        if self.has_target(&candidate.target) {
            warn!(
                "插件候选项已存在，丢弃重复项: target = {:?}",
                candidate.target
            );
            return;
        }
        let candidate_id: u64 = self.next_candidate_id;
        candidate.id = candidate_id;
        self.cached_targets.insert(candidate.target.clone());
        self.candidates.push(candidate);
        self.index.insert(candidate_id, self.candidates.len() - 1);
        self.next_candidate_id += 1;
        self.version = next_candidate_version();
        self.cached_index.take();
    }

    /// 根据候选项 ID 查询对应候选项引用（无锁只读查找）。
    ///
    /// 参数：`id` - 候选项唯一标识符。
    /// 返回：命中返回 `Some(&SearchCandidate)`，不存在返回 `None`。
    pub fn get_candidate(&self, id: CandidateId) -> Option<&SearchCandidate> {
        self.index
            .get(&id)
            .and_then(|&idx| self.candidates.get(idx))
    }

    /// 添加多个候选人
    pub fn add_candidates(&mut self, candidates: CachedCandidateData) {
        for candidate in candidates.candidates.iter() {
            self.add_candidate(candidate.clone());
        }
    }

    /// 获得原始的数据
    pub fn get_candidates(&self) -> &Vec<SearchCandidate> {
        &self.candidates
    }

    /// 获得原始的数据的可变引用（同时递增索引版本号并失效缓存）。
    pub fn get_candidates_mut(&mut self) -> &mut Vec<SearchCandidate> {
        self.version = next_candidate_version();
        self.cached_index.take();
        &mut self.candidates
    }

    /// 判断是否已经缓存了某个执行目标的候选项了
    fn has_target(&self, target: &ExecutionTarget) -> bool {
        self.cached_targets.contains(target)
    }

    /// 判断是否已经缓存了某个显示名的候选项（忽略大小写）
    fn has_display_name(&self, display_name: &str) -> bool {
        self.cached_display_names
            .contains(&display_name.to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::IconRequest;

    fn sample_candidate(i: u64) -> SearchCandidate {
        SearchCandidate {
            id: i,
            name: format!("候选{}", i),
            icon: IconRequest::Data("data:image/png;base64,AAAA".into()),
            target: ExecutionTarget::Path(format!("C:\\item{}.exe", i)),
            keywords: vec!["kw".into(), format!("k{i}")],
            bias: i as f64 * 0.5,
            trigger_keywords: vec![format!("trig{i}")],
        }
    }

    /// 验证 `version()` 单调递增、`to_index()` 保真剥离大图标并保留检索/打分字段。
    #[test]
    fn to_index_preserves_scoring_fields_and_monotonic_version() {
        let mut cache = CachedCandidateData::new();
        let v0 = cache.version();
        for i in 1..=5u64 {
            cache.add_candidate(sample_candidate(i));
        }
        let v1 = cache.version();
        assert!(v1 > v0, "新增候选后 version 必须严格递增");

        let index = cache.to_index();
        assert_eq!(index.version, v1);
        assert_eq!(index.entries.len(), 5);
        for i in 1..=5u64 {
            let entry = index.get(i).expect("O(1) 查找 1-based id 应命中");
            assert_eq!(entry.name, format!("候选{}", i));
            assert_eq!(
                entry.target,
                ExecutionTarget::Path(format!("C:\\item{}.exe", i))
            );
            assert_eq!(entry.keywords, vec!["kw".to_string(), format!("k{i}")]);
            assert_eq!(entry.bias, i as f64 * 0.5);
        }
        assert!(index.get(0).is_none());
        assert!(index.get(99).is_none());

        // 克隆快照保留旧版本；原对象继续变更后版本严格大于快照
        let stale = cache.clone();
        cache.bump_generation();
        assert!(cache.version() > stale.version());
        assert_eq!(stale.to_index().version, v1);
        assert_eq!(cache.to_index().version, cache.version());
    }

    /// 验证 `CandidateIndex` JSON 往返保真，且序列化产物不含图标/触发词字段。
    #[test]
    fn candidate_index_json_roundtrip_strips_icon_and_triggers() {
        let mut cache = CachedCandidateData::new();
        for i in 1..=3u64 {
            cache.add_candidate(sample_candidate(i));
        }
        let json = serde_json::to_value(cache.to_index()).unwrap();
        let first_entry = &json["entries"][0];
        assert!(first_entry.get("icon").is_none());
        assert!(first_entry.get("triggerKeywords").is_none());

        let round: CandidateIndex = serde_json::from_value(json).unwrap();
        assert_eq!(round.version, cache.version());
        assert_eq!(round.entries.len(), 3);
        assert_eq!(round.get(2).unwrap().name, "候选2");
    }

    /// 验证非连续/乱序手建 `CandidateIndex` 仍可通过兜底分支准确查找。
    #[test]
    fn candidate_index_get_handles_sparse_entries() {
        let index = CandidateIndex {
            version: 9,
            entries: vec![
                CandidateIndexEntry {
                    id: 10,
                    name: "Ten".into(),
                    target: ExecutionTarget::Path("C:\\ten.exe".into()),
                    keywords: vec!["ten".into()],
                    bias: 0.0,
                },
                CandidateIndexEntry {
                    id: 2,
                    name: "Two".into(),
                    target: ExecutionTarget::Path("C:\\two.exe".into()),
                    keywords: vec!["two".into()],
                    bias: 1.0,
                },
            ],
        };
        assert_eq!(index.get(10).unwrap().name, "Ten");
        assert_eq!(index.get(2).unwrap().name, "Two");
        assert!(index.get(1).is_none());
    }

    /// 验证 `get_candidate` 使用只读 `HashMap` 查找准确命中、缺失返回 `None` 且克隆后保持一致。
    #[test]
    fn get_candidate_reads_without_locking_and_handles_missing_ids() {
        let mut cache = CachedCandidateData::new();
        cache.add_candidate(sample_candidate(1));
        cache.add_candidate(sample_candidate(2));

        assert_eq!(cache.get_candidate(1).unwrap().name, "候选1");
        assert_eq!(cache.get_candidate(2).unwrap().name, "候选2");
        assert!(cache.get_candidate(0).is_none());
        assert!(cache.get_candidate(999).is_none());

        let cloned = cache.clone();
        assert_eq!(cloned.get_candidate(1).unwrap().name, "候选1");
        assert!(cloned.get_candidate(3).is_none());
    }
}
