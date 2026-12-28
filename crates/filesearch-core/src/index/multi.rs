//! 多卷聚合索引管理模块，统一调度跨卷引导、增量事件路由与汇总检索。

use crate::index::VolumeIndex;
use crate::proto::{PROTOCOL_VERSION, SearchHit, SortMode, StatusResp, VolumeStatusSummary};
use crate::query::budget::Budget;
use crate::query::engine::{execute_volume_query, parse_spec_at};
use crate::query::{LocalClock, QueryExecError, QueryOutput, QuerySpec, UtcClock};
use crate::ranking::{sort_merged_explicit_hits_with_keys, sort_merged_relevance_hits};
use crate::source::{EntryId, EntryRecord, SyncCursor, VolumeDelta, VolumeKey};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// 多卷聚合内存索引容器。
///
/// 按 [`VolumeKey`] 维护多个相互隔离的 [`VolumeIndex`] 实例，对外提供统一的引导、
/// 增量路由、状态摘要收集与跨卷合并检索接口，供后台守护进程及本地目录引擎共享使用。
#[derive(Default)]
pub struct IndexStore {
    /// 已挂载或注册的卷索引表（按 [`VolumeKey`] 确定性有序存储）。
    volumes: BTreeMap<VolumeKey, VolumeIndex>,
}

impl IndexStore {
    /// 创建一个空的多卷聚合索引容器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册或替换一个卷索引实例，返回被替换的旧索引（若有）。
    ///
    /// - `key`：卷全局唯一标识；
    /// - `index`：已构建或初始化的卷索引实例。
    pub fn insert_volume(&mut self, key: VolumeKey, index: VolumeIndex) -> Option<VolumeIndex> {
        self.volumes.insert(key, index)
    }

    /// 移除并返回指定 [`VolumeKey`] 对应的卷索引。
    pub fn remove_volume(&mut self, key: &VolumeKey) -> Option<VolumeIndex> {
        self.volumes.remove(key)
    }

    /// 按 [`VolumeKey`] 获取只读卷索引引用。
    pub fn get(&self, key: &VolumeKey) -> Option<&VolumeIndex> {
        self.volumes.get(key)
    }

    /// 按 [`VolumeKey`] 获取可变卷索引引用。
    pub fn get_mut(&mut self, key: &VolumeKey) -> Option<&mut VolumeIndex> {
        self.volumes.get_mut(key)
    }

    /// 返回当前容器内的卷数量。
    pub fn volume_count(&self) -> usize {
        self.volumes.len()
    }

    /// 返回全部受管理卷的实时有效条目总数（不含系统保留根与孤儿占位）。
    pub fn total_entries(&self) -> u64 {
        self.volumes
            .values()
            .map(VolumeIndex::entry_count)
            .fold(0u64, u64::saturating_add)
    }

    /// 迭代所有 `(VolumeKey, &VolumeIndex)` 键值对。
    pub fn volumes(&self) -> impl Iterator<Item = (VolumeKey, &VolumeIndex)> {
        self.volumes.iter().map(|(&k, v)| (k, v))
    }

    /// 可变迭代所有 `(VolumeKey, &mut VolumeIndex)` 键值对。
    pub fn volumes_mut(&mut self) -> impl Iterator<Item = (VolumeKey, &mut VolumeIndex)> {
        self.volumes.iter_mut().map(|(&k, v)| (k, v))
    }

    /// 生成全部卷的 [`VolumeStatusSummary`] 状态摘要列表。
    pub fn volume_summaries(&self) -> Vec<VolumeStatusSummary> {
        self.volumes
            .iter()
            .map(|(&volume_key, idx)| VolumeStatusSummary {
                volume_key,
                mount_prefix: idx.mount_prefix().to_string(),
                status: idx.status().clone(),
                entry_count: idx.entry_count(),
                generation: idx.generation(),
                cursor: idx.cursor(),
            })
            .collect()
    }

    /// 生成完整的线协议 [`StatusResp`] 状态响应结构。
    pub fn status_resp(&self) -> StatusResp {
        StatusResp {
            protocol_version: PROTOCOL_VERSION,
            volumes: self.volume_summaries(),
            total_entries: self.total_entries(),
        }
    }

    /// 为指定卷执行全量引导灌入；若卷不存在则自动按 `root_id` 创建后完成引导。
    ///
    /// - `key`：卷唯一标识；
    /// - `mount_prefix`：展示挂载前缀；
    /// - `root_id`：卷根节点标识；
    /// - `records`：全量引导条目切片；
    /// - `cursor`：引导完成后的增量衔接游标。
    pub fn apply_bootstrap(
        &mut self,
        key: VolumeKey,
        mount_prefix: impl Into<String>,
        root_id: EntryId,
        records: &[EntryRecord],
        cursor: Option<SyncCursor>,
    ) {
        let prefix = mount_prefix.into();
        let entry = self
            .volumes
            .entry(key)
            .or_insert_with(|| VolumeIndex::with_root(root_id));
        entry.set_mount_prefix(prefix);
        entry.apply_bootstrap(records, cursor);
    }

    /// 将增量变更事件路由到指定卷；若该卷存在则返回 `true`，否则返回 `false`。
    pub fn apply_delta(&mut self, key: &VolumeKey, delta: VolumeDelta) -> bool {
        let Some(vol) = self.volumes.get_mut(key) else {
            return false;
        };
        vol.apply_delta(delta);
        true
    }

    /// 跨所有已加载卷执行检索并汇总合并结果，始终返回 [`QueryOutput`]。
    ///
    /// 若某个卷处于引导/重扫等非同步状态或触发时间预算上限，返回结果的 `incomplete` 为 `true`。
    pub fn query(&self, req: &QuerySpec, cancel: &AtomicBool, budget: Duration) -> QueryOutput {
        self.try_query(req, cancel, budget)
            .unwrap_or_else(|_| QueryOutput {
                hits: Vec::new(),
                total_matched: 0,
                incomplete: true,
                elapsed_us: 0,
                sort_keys: Vec::new(),
            })
    }

    /// 使用默认 UTC 时钟执行可出错跨卷检索。
    ///
    /// # 错误
    /// 查询语法非法返回 [`QueryExecError::Parse`]；被外部取消令牌中止返回 [`QueryExecError::Cancelled`]。
    pub fn try_query(
        &self,
        req: &QuerySpec,
        cancel: &AtomicBool,
        budget: Duration,
    ) -> Result<QueryOutput, QueryExecError> {
        self.try_query_with_clock(req, &UtcClock, cancel, budget)
    }

    /// 使用指定时钟执行可出错跨卷检索并合并排序与分页切片。
    ///
    /// # 错误
    /// 查询语法非法返回 [`QueryExecError::Parse`]；被外部取消令牌中止返回 [`QueryExecError::Cancelled`]。
    pub fn try_query_with_clock(
        &self,
        req: &QuerySpec,
        clock: &dyn LocalClock,
        cancel: &AtomicBool,
        budget: Duration,
    ) -> Result<QueryOutput, QueryExecError> {
        let started = Instant::now();
        let parsed = parse_spec_at(req, clock)?;
        if self.volumes.is_empty() {
            return Ok(QueryOutput {
                hits: Vec::new(),
                total_matched: 0,
                incomplete: false,
                elapsed_us: started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
                sort_keys: Vec::new(),
            });
        }

        let budget_guard = Budget::for_duration(budget, cancel);
        if self.volumes.len() == 1 {
            let vol = self
                .volumes
                .values()
                .next()
                .expect("checked non-empty single volume");
            let slice = execute_volume_query(
                vol,
                &parsed,
                req,
                req.offset,
                req.limit,
                cancel,
                &budget_guard,
            )?;
            return Ok(QueryOutput {
                hits: slice.hits,
                total_matched: slice.total_matched,
                incomplete: vol.is_incomplete() || slice.timed_out,
                elapsed_us: started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
                sort_keys: slice.sort_keys,
            });
        }

        let explicit_sort = parsed
            .explicit_sort
            .or_else(|| (req.sort_mode == SortMode::Explicit).then_some(req.fallback_sort));
        let fetch_limit = req.limit.map(|l| req.offset.saturating_add(l));

        let mut merged_hits: Vec<SearchHit> = Vec::new();
        let mut merged_sort_keys: Vec<u64> = Vec::new();
        let mut total_matched = 0u64;
        let mut incomplete = false;

        for vol in self.volumes.values() {
            let slice =
                execute_volume_query(vol, &parsed, req, 0, fetch_limit, cancel, &budget_guard)?;
            total_matched = total_matched.saturating_add(slice.total_matched);
            incomplete |= vol.is_incomplete() || slice.timed_out;
            merged_hits.extend(slice.hits);
            merged_sort_keys.extend(slice.sort_keys);
        }

        if let Some(sort_spec) = explicit_sort {
            sort_merged_explicit_hits_with_keys(&mut merged_hits, &merged_sort_keys, sort_spec);
        } else {
            sort_merged_relevance_hits(&mut merged_hits);
        }

        let start = (req.offset as usize).min(merged_hits.len());
        let end = req.limit.map_or(merged_hits.len(), |l| {
            start.saturating_add(l as usize).min(merged_hits.len())
        });
        let hits = merged_hits.drain(start..end).collect();

        Ok(QueryOutput {
            hits,
            total_matched,
            incomplete,
            elapsed_us: started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
            sort_keys: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Column;
    use crate::layout::{LayoutFile, LayoutName};
    use crate::types::{Frn, SortDir, SortKey, SortSpec};

    #[test]
    fn multi_volume_merge_preserves_exact_extended_sort_column_order() {
        let root_c = EntryId(0x0005_0000_0000_0005);
        let root_d = EntryId(0x0005_0000_0000_0005);
        let mut vol_c = VolumeIndex::with_root(root_c);
        vol_c.set_mount_prefix(r"C:\");
        vol_c.set_column(Column::DateCreated, true);
        vol_c.set_column(Column::Attributes, true);
        vol_c.insert_layout(&LayoutFile {
            frn: Frn(10),
            attributes: 0x20,
            size: Some(10),
            mtime_ft: Some(100),
            ctime_ft: Some(300_000_000),
            atime_ft: None,
            basic_attributes: Some(0x20),
            names: vec![LayoutName {
                parent_frn: Frn(root_c.0),
                name: b"c_newest.txt".to_vec(),
                name_lossy: false,
                dos_only: false,
            }],
        });
        vol_c.insert_layout(&LayoutFile {
            frn: Frn(11),
            attributes: 0x02,
            size: Some(10),
            mtime_ft: Some(100),
            ctime_ft: Some(100_000_000),
            atime_ft: None,
            basic_attributes: Some(0x02),
            names: vec![LayoutName {
                parent_frn: Frn(root_c.0),
                name: b"c_oldest.txt".to_vec(),
                name_lossy: false,
                dos_only: false,
            }],
        });
        vol_c.settle_column(Column::DateCreated);
        vol_c.settle_column(Column::Attributes);
        vol_c.finish_bootstrap(None);

        let mut vol_d = VolumeIndex::with_root(root_d);
        vol_d.set_mount_prefix(r"D:\");
        vol_d.set_column(Column::DateCreated, true);
        vol_d.set_column(Column::Attributes, true);
        vol_d.insert_layout(&LayoutFile {
            frn: Frn(20),
            attributes: 0x01,
            size: Some(10),
            mtime_ft: Some(100),
            ctime_ft: Some(200_000_000),
            atime_ft: None,
            basic_attributes: Some(0x01),
            names: vec![LayoutName {
                parent_frn: Frn(root_d.0),
                name: b"d_middle.txt".to_vec(),
                name_lossy: false,
                dos_only: false,
            }],
        });
        vol_d.settle_column(Column::DateCreated);
        vol_d.settle_column(Column::Attributes);
        vol_d.finish_bootstrap(None);

        let mut store = IndexStore::new();
        store.insert_volume(VolumeKey::from_bytes([1; 16]), vol_c);
        store.insert_volume(VolumeKey::from_bytes([2; 16]), vol_d);

        let cancel = AtomicBool::new(false);
        for (dir, want) in [
            (
                SortDir::Asc,
                vec!["c_oldest.txt", "d_middle.txt", "c_newest.txt"],
            ),
            (
                SortDir::Desc,
                vec!["c_newest.txt", "d_middle.txt", "c_oldest.txt"],
            ),
        ] {
            let req = QuerySpec {
                raw_query: ".txt".to_string(),
                offset: 0,
                limit: Some(10),
                sort_mode: SortMode::Explicit,
                fallback_sort: SortSpec {
                    key: SortKey::DateCreated,
                    dir,
                },
                match_case: false,
                enable_pinyin: false,
            };
            let out = store
                .try_query(&req, &cancel, Duration::from_secs(2))
                .unwrap();
            let names: Vec<&str> = out.hits.iter().map(|h| h.name.as_str()).collect();
            assert_eq!(names, want, "DateCreated multi-volume {dir:?}");
        }
    }
}
