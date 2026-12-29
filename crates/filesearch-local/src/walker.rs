//! 基于 `jwalk` 的无特权并行目录遍历采集器与 `BootstrapStream` 实现。
//!
//! 关键安全与稳定性约束：
//! - 强制 `follow_links(false)` 与 `skip_hidden(false)`：绝不跟随符号链接或 Windows 目录联接（防环路挂起），
//!   并交由 [`ExcludeMatcher`] 显式剪枝排除目录（Windows 下忽略大小写）；
//! - 缺失目录或不可读子目录优雅跳过，不阻断其余根目录建库；
//! - 元数据仅通过不跟随链接的 `symlink_metadata` 提取大小与修改时间（FILETIME 100ns tick）；
//! - 冷启动期间仅维护临时的**仅目录**路径映射并在遍历结束立即释放，同时跳过 `seen_ids` 全量集合分配；
//!   对账模式通过 `VolumeIndex::find_child` 复用既有条目的稳定 [`EntryId`]。

use std::ffi::OsStr;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use filesearch_core::filetime::FILETIME_UNIX_EPOCH;
use filesearch_core::types::Frn;
use filesearch_core::{
    BootstrapBatch, BootstrapStream, CompactName, EntryId, EntryRecord, IndexStore, SourceError,
    SyncCursor, VolumeIndex, VolumeKey,
};
use jwalk::{ClientState, DirEntryIter, Parallelism, WalkDirGeneric};
use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::debug;

use crate::id_map::{
    ROOT_ENTRY_ID, VolumeTracker, fold_key_component, fold_os_component, os_str_to_compact_name,
};

/// 单批全量引导流产出条目上限（控制单次写锁持有时间）。
pub const DEFAULT_BOOTSTRAP_BATCH_SIZE: usize = 4096;
/// 单次对账或子树补扫期间，临时缓存含既有子项父目录的最大数量上限（按 LRU 淘汰，结束即释放归零）。
const MAX_PREEXISTING_PARENT_CACHE: usize = 64;

/// 单个含既有子项父目录的临时缓存槽位（携带最近访问时钟与按平台规则折叠的直接子项表）。
///
/// 仅限 `walker` 模块的 [`ParentChildLookupCache`] 内部使用。
#[derive(Debug)]
struct CachedParentChildren {
    /// 最近一次命中或构建时的访问时钟，用于 LRU 淘汰。
    last_used: u64,
    /// 该父目录既有非合成子项映射：`folded_name -> child EntryId`。
    children: FxHashMap<Box<[u8]>, EntryId>,
}

/// 单次目录对账或新建子树补扫期间的临时父目录子项 O(1) 查找缓存。
///
/// 仅在 `filesearch-local` 内部由 [`LocalBootstrapStream`]（对账模式）与 `EventTranslator`（新建子树补扫）
/// 在单次操作局部作用域内持有，操作结束即随对象析构释放（稳态内存开销为 0 字节）。
///
/// 失效点与触发者：
/// - 生命周期严格绑定于单次对账流或单次 `walk_created_subtree` 调用，调用结束即整体失效释放；
/// - 协调线程为单写者，操作期间无外部并发写入；当活跃含既有子项父目录数超过
///   [`MAX_PREEXISTING_PARENT_CACHE`] 时，按最近访问时钟自动淘汰最久未用父目录。
#[derive(Debug, Default)]
pub(crate) struct ParentChildLookupCache {
    /// 首次访问时在 `VolumeIndex` 中无任何非合成既有子项的目录集合（命中即可 O(1) 判定无既有子项）。
    fresh_empty_dirs: FxHashSet<EntryId>,
    /// 含既有子项的活跃父目录有界 LRU 缓存：`parent_id -> CachedParentChildren`。
    preexisting_parents: FxHashMap<EntryId, CachedParentChildren>,
    /// 单调递增访问时钟，用于缓存满时定位最久未用父目录。
    tick: u64,
    /// 仅限测试统计：实际扫描 `VolumeIndex::children` 构建父目录子表的次数。
    #[cfg(test)]
    children_scan_count: u64,
}

impl ParentChildLookupCache {
    /// 创建空的单次遍历父目录子项查找缓存。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 将本次遍历中新创建的空目录标记为无既有子项，使该目录下全部后续文件均 O(1) 跳过索引查找。
    ///
    /// 入参：`dir_id` 为新分配的目录合成标识。
    pub(crate) fn mark_fresh_empty(&mut self, dir_id: EntryId) {
        self.fresh_empty_dirs.insert(dir_id);
    }

    /// 在 `vol` 中按当前平台文件名规则 O(1) 查找 `parent_id` 下的既有非合成子项 [`EntryId`]。
    ///
    /// - 若 `parent_id` 在首次触达时没有任何既有子项，将其记录至 `fresh_empty_dirs`，后续全量零分配 O(1) 返回 `None`；
    /// - 若 `parent_id` 含既有子项，仅扫描其直接子链一次并构建有界 LRU 子表（Windows 按保留重音的 `fold_exact`、
    ///   Unix 按原始字节），彻底避免扁平大目录插入/对账退化为 $O(N^2)$。
    ///
    /// 入参：`vol` 为当前卷索引只读视图，`parent_id` 为父目录合成标识，`raw_name` 为待查子项原始字节。
    /// 返回：命中既有非合成子项时返回 `Some(EntryId)`，否则返回 `None`。
    pub(crate) fn lookup_existing(
        &mut self,
        vol: &VolumeIndex,
        parent_id: EntryId,
        raw_name: &[u8],
    ) -> Option<EntryId> {
        if raw_name.is_empty() || self.fresh_empty_dirs.contains(&parent_id) {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        let now_tick = self.tick;
        let folded = fold_key_component(raw_name);

        if let Some(cached) = self.preexisting_parents.get_mut(&parent_id) {
            cached.last_used = now_tick;
            return cached.children.get(folded.as_ref()).copied();
        }

        let Some(parent_idx) = vol.head_of(Frn(parent_id.0)) else {
            self.fresh_empty_dirs.insert(parent_id);
            return None;
        };
        let mut iter = vol.children(parent_idx).filter(|&c| !vol.is_synthetic(c));
        let Some(first_child) = iter.next() else {
            self.fresh_empty_dirs.insert(parent_id);
            return None;
        };

        #[cfg(test)]
        {
            self.children_scan_count += 1;
        }

        let mut children_map: FxHashMap<Box<[u8]>, EntryId> = FxHashMap::default();
        let insert_child = |map: &mut FxHashMap<Box<[u8]>, EntryId>, child_idx: u32| {
            let view = vol.entry(child_idx);
            let raw = view.name();
            if !raw.is_empty() {
                map.entry(fold_key_component(raw))
                    .or_insert(EntryId(view.frn().0));
            }
        };
        insert_child(&mut children_map, first_child);
        for child_idx in iter {
            insert_child(&mut children_map, child_idx);
        }

        let found = children_map.get(folded.as_ref()).copied();
        if self.preexisting_parents.len() >= MAX_PREEXISTING_PARENT_CACHE
            && let Some(&evict_key) = self
                .preexisting_parents
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k)
        {
            self.preexisting_parents.remove(&evict_key);
        }
        self.preexisting_parents.insert(
            parent_id,
            CachedParentChildren {
                last_used: now_tick,
                children: children_map,
            },
        );
        found
    }

    /// 仅限测试：返回本次操作期间扫描 `VolumeIndex::children` 的总次数。
    #[cfg(test)]
    pub(crate) fn children_scan_count(&self) -> u64 {
        self.children_scan_count
    }
}

/// `jwalk` 工作线程在 `process_read_dir` 回调中并行采集的单条目元数据负载。
///
/// 仅限 `walker` 模块内部通过 [`WalkClientState`] 挂载至 [`jwalk::DirEntry`]，
/// 避免消费者线程串行执行 `symlink_metadata`。
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct WalkEntryMeta {
    /// 文件逻辑大小（字节）；目录、符号链接或读取失败时为 `None`。
    pub(crate) size: Option<u64>,
    /// 最近修改时间（Windows FILETIME 100 ns 刻）；读取失败时为 `None`。
    pub(crate) modified_ft: Option<i64>,
}

/// [`WalkDirGeneric`] 客户端状态标记类型，仅限 `walker` 模块内部使用。
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct WalkClientState;

impl ClientState for WalkClientState {
    type ReadDirState = ();
    type DirEntryState = WalkEntryMeta;
}

/// 新建目录递归补扫阶段在锁外采集的单条原始条目信息。
///
/// 仅限 `filesearch-local` 内部在 `walker` 与 `watcher` 之间传递，
/// 保证磁盘遍历完全在无锁状态下执行，随后由 `watcher` 分块持有短写锁提交到 [`VolumeIndex`]。
pub(crate) struct WalkedSubtreeEntry {
    /// 相对于卷根目录的各段原始文件名组件（非空）。
    pub(crate) components: Vec<CompactName>,
    /// 是否为真实目录（不含符号链接与 Windows 目录联接）。
    pub(crate) is_dir: bool,
    /// 文件逻辑字节大小；目录或符号链接为 `None`。
    pub(crate) size: Option<u64>,
    /// 最近修改时间（Windows FILETIME 100 ns 刻）；读取失败时为 `None`。
    pub(crate) modified_ft: Option<i64>,
}

/// 排除目录名匹配器（按规范化折叠键进行 $O(1)$ 判断）。
#[derive(Debug, Clone, Default)]
pub struct ExcludeMatcher {
    /// 已规范化的排除目录名称集合。
    names: FxHashSet<Box<[u8]>>,
}

impl ExcludeMatcher {
    /// 基于配置字符串切片构建排除目录匹配器（自动裁剪空白与首尾分隔符）。
    ///
    /// - `excludes`：配置中的排除目录名列表（如 `[".git", "node_modules"]`）。
    pub fn new(excludes: &[String]) -> Self {
        let mut names = FxHashSet::default();
        for raw in excludes {
            let trimmed = raw.trim().trim_matches(['\\', '/']);
            if trimmed.is_empty() {
                continue;
            }
            names.insert(fold_key_component(trimmed.as_bytes()));
        }
        Self { names }
    }

    /// 判断单个目录名是否命中排除列表（Windows 下忽略大小写）。
    pub fn is_excluded_name(&self, name: &OsStr) -> bool {
        if self.names.is_empty() {
            return false;
        }
        self.names.contains(fold_os_component(name).as_ref())
    }

    /// 判断相对路径组件中是否包含被排除的目录。
    ///
    /// - `components`：相对于根目录的路径组件切片（不含根目录自身）；
    /// - `target_is_dir`：目标条目自身是否为目录；为 `true` 时会连同最后一级组件一起检测，
    ///   为 `false` 时仅检测父目录祖先组件。
    pub fn has_excluded_rel_component(&self, components: &[&OsStr], target_is_dir: bool) -> bool {
        if self.names.is_empty() || components.is_empty() {
            return false;
        }
        let check_len = if target_is_dir {
            components.len()
        } else {
            components.len().saturating_sub(1)
        };
        components[..check_len]
            .iter()
            .any(|c| self.is_excluded_name(c))
    }

    /// 返回按稳定字节序排列的规范化排除键（供计算确定性配置哈希使用）。
    pub fn sorted_keys(&self) -> Vec<Vec<u8>> {
        let mut keys: Vec<Vec<u8>> = self.names.iter().map(|b| b.to_vec()).collect();
        keys.sort_unstable();
        keys
    }
}

/// 将标准库 [`SystemTime`] 转换为 Windows FILETIME（1601-01-01 起算 100ns tick）。
///
/// 全域不 panic，极端越界值饱和处理。
pub fn system_time_to_filetime(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => {
            let ticks = i64::try_from(since.as_nanos() / 100).unwrap_or(i64::MAX);
            FILETIME_UNIX_EPOCH.saturating_add(ticks)
        }
        Err(before) => {
            let ticks = i64::try_from(before.duration().as_nanos() / 100).unwrap_or(i64::MAX);
            FILETIME_UNIX_EPOCH.saturating_sub(ticks)
        }
    }
}

/// 从相对根目录的路径中提取普通路径组件切片（过滤 `.` 等非正常组件）。
pub(crate) fn relative_normal_components(rel: &Path) -> Vec<&OsStr> {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect()
}

/// 将绝对路径剥离根目录（或其 `canonicalize` 真实路径 / Windows 忽略大小写前缀）并返回相对组件列表。
pub(crate) fn strip_relative_components<'a>(
    root: &Path,
    canonical_root: Option<&Path>,
    path: &'a Path,
) -> Option<Vec<&'a OsStr>> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(relative_normal_components(rel));
    }
    if let Some(canon) = canonical_root
        && let Ok(rel) = path.strip_prefix(canon)
    {
        return Some(relative_normal_components(rel));
    }
    // Windows 大小写不敏感路径兜底比对：按组件逐段做忽略大小写比较。
    #[cfg(windows)]
    {
        let root_comps: Vec<_> = root.components().collect();
        let path_comps: Vec<_> = path.components().collect();
        if path_comps.len() >= root_comps.len() {
            let prefix_matches = root_comps.iter().zip(&path_comps).all(|(rc, pc)| {
                fold_os_component(rc.as_os_str()) == fold_os_component(pc.as_os_str())
            });
            if prefix_matches {
                let rel_parts = path_comps[root_comps.len()..]
                    .iter()
                    .filter_map(|c| match c {
                        Component::Normal(part) => Some(*part),
                        _ => None,
                    })
                    .collect();
                return Some(rel_parts);
            }
        }
    }
    None
}

/// 将单条 `jwalk` 目录条目转化为一个或多个 [`EntryRecord`]（含按需补齐的中间祖先目录）。
///
/// - 仅将目录条目写入临时 `dir_ids` 映射，文件条目永不进入 `dir_ids`；
/// - 对账模式（`existing == Some((vol, lookup_cache))`）经 [`ParentChildLookupCache`] 以 $O(1)$ 复用既有 `EntryId`，
///   既保证跨对账条目 ID 稳定，又避免扁平大目录插入时退化为 $O(N^2)$；
/// - 直接复用工作线程在 `process_read_dir` 中并行采集的 [`WalkEntryMeta`]，不在消费者线程执行元数据系统调用。
fn append_jwalk_entry_records(
    entry: &jwalk::DirEntry<WalkClientState>,
    components: &[&OsStr],
    mut existing: Option<(&VolumeIndex, &mut ParentChildLookupCache)>,
    dir_ids: &mut FxHashMap<(EntryId, Box<[u8]>), EntryId>,
    tracker: &mut VolumeTracker,
    mut seen_ids: Option<&mut FxHashSet<EntryId>>,
    out: &mut Vec<EntryRecord>,
) {
    let is_symlink = entry.file_type.is_symlink();
    let is_dir = entry.file_type.is_dir() && !is_symlink;
    let size = if !is_dir && !is_symlink {
        entry.client_state.size
    } else {
        None
    };
    let modified_ft = entry.client_state.modified_ft;

    let last_idx = components.len() - 1;
    let mut parent_id = ROOT_ENTRY_ID;

    // 1. 解析或补建所有中间祖先目录（仅目录进入 `dir_ids` 临时映射）。
    for &comp in &components[..last_idx] {
        let compact = os_str_to_compact_name(comp);
        if compact.as_bytes().is_empty() {
            return;
        }
        let key = (parent_id, fold_key_component(compact.as_bytes()));
        if let Some(&cached_id) = dir_ids.get(&key) {
            if let Some(seen) = seen_ids.as_deref_mut() {
                seen.insert(cached_id);
            }
            parent_id = cached_id;
            continue;
        }

        if let Some(existing_id) = existing
            .as_mut()
            .and_then(|(vol, cache)| cache.lookup_existing(vol, parent_id, compact.as_bytes()))
        {
            dir_ids.insert(key, existing_id);
            if let Some(seen) = seen_ids.as_deref_mut() {
                seen.insert(existing_id);
            }
            parent_id = existing_id;
        } else {
            let anc_id = tracker.alloc_id();
            dir_ids.insert(key, anc_id);
            if let Some((_, cache)) = existing.as_mut() {
                cache.mark_fresh_empty(anc_id);
            }
            if let Some(seen) = seen_ids.as_deref_mut() {
                seen.insert(anc_id);
            }
            out.push(EntryRecord {
                entry_id: anc_id,
                parent_id,
                name: compact,
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            });
            parent_id = anc_id;
        }
    }

    // 2. 解析/分配叶子条目；仅当叶子是目录时才缓存到 `dir_ids`。
    let leaf_name = os_str_to_compact_name(entry.file_name());
    if leaf_name.as_bytes().is_empty() {
        return;
    }

    let entry_id = if is_dir {
        let key = (parent_id, fold_key_component(leaf_name.as_bytes()));
        if let Some(&cached_id) = dir_ids.get(&key) {
            cached_id
        } else if let Some(existing_id) = existing
            .as_mut()
            .and_then(|(vol, cache)| cache.lookup_existing(vol, parent_id, leaf_name.as_bytes()))
        {
            dir_ids.insert(key, existing_id);
            existing_id
        } else {
            let new_id = tracker.alloc_id();
            dir_ids.insert(key, new_id);
            if let Some((_, cache)) = existing.as_mut() {
                cache.mark_fresh_empty(new_id);
            }
            new_id
        }
    } else {
        existing
            .as_mut()
            .and_then(|(vol, cache)| cache.lookup_existing(vol, parent_id, leaf_name.as_bytes()))
            .unwrap_or_else(|| tracker.alloc_id())
    };

    if is_dir {
        tracker.take_unwalked(entry_id);
    }
    if let Some(seen) = seen_ids {
        seen.insert(entry_id);
    }
    out.push(EntryRecord {
        entry_id,
        parent_id,
        name: leaf_name,
        is_dir,
        size,
        modified_ft,
        attributes: None,
    });
}

/// 判断路径是否指向真实存在的目录（允许根路径本身解析到目录）。
pub(crate) fn is_existing_dir(root: &Path) -> bool {
    fs::metadata(root).is_ok_and(|m| m.is_dir())
}

/// 计算本地目录遍历器专用有界线程池的线程数（限制在 `2..=4`，避免磁盘 I/O 争抢全局 Rayon 查询排序池）。
fn walker_pool_threads() -> usize {
    thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(2)
        .clamp(2, 4)
}

/// 构造配置好 `follow_links(false)`、`skip_hidden(false)`、`excludes` 剪枝与并行元数据采集的 `jwalk` 迭代器。
///
/// 使用独立有界 [`Parallelism::RayonNewPool`]，防止目录遍历 I/O 阻塞 `filesearch-core` 全局查询排序池。
pub(crate) fn build_jwalk_iter(
    root: &Path,
    excludes: &ExcludeMatcher,
    stop: &Arc<AtomicBool>,
    min_depth: usize,
) -> DirEntryIter<WalkClientState> {
    let make_walk = |parallelism: Parallelism| {
        let excludes = excludes.clone();
        let stop_flag = Arc::clone(stop);
        WalkDirGeneric::<WalkClientState>::new(root)
            .follow_links(false)
            .skip_hidden(false)
            .min_depth(min_depth)
            .parallelism(parallelism)
            .process_read_dir(move |depth, _path, _state, children| {
                if stop_flag.load(Ordering::Relaxed) {
                    children.clear();
                    return;
                }
                if depth.is_none() {
                    // 根目录条目本身（depth == 0）始终保留；若其由其它路径已通过 min_depth 过滤也不会被误剪。
                    return;
                }
                children.retain_mut(|entry_res| match entry_res {
                    Ok(dir_entry) => {
                        let is_symlink = dir_entry.file_type.is_symlink();
                        if is_symlink {
                            // 绝不跟随符号链接或 Windows 目录联接。
                            dir_entry.read_children = None;
                        }
                        if dir_entry.file_type.is_dir()
                            && excludes.is_excluded_name(&dir_entry.file_name)
                        {
                            dir_entry.read_children = None;
                            return false;
                        }
                        let is_dir = dir_entry.file_type.is_dir() && !is_symlink;
                        if let Ok(meta) = dir_entry.metadata() {
                            dir_entry.client_state = WalkEntryMeta {
                                size: (!is_dir && !is_symlink).then_some(meta.len()),
                                modified_ft: meta.modified().ok().map(system_time_to_filetime),
                            };
                        }
                        true
                    }
                    Err(err) => {
                        debug!(error = %err, "skipping unreadable directory entry during local walk");
                        false
                    }
                });
            })
    };

    match make_walk(Parallelism::RayonNewPool(walker_pool_threads())).try_into_iter() {
        Ok(iter) => iter,
        Err(_) => make_walk(Parallelism::Serial).into_iter(),
    }
}

/// 基于 `jwalk` 的流式 [`BootstrapStream`] 实现，供 `LocalIndexEngine` 冷启动与增量对账遍历使用。
///
/// 仅在 `filesearch-local` 内部由 `bootstrap_volumes` 与 `reconcile_volumes` 驱动：
/// - 冷启动（`reconcile_source == None`）跳过 `seen_ids` 集合分配，并仅维护临时目录映射 `dir_ids`；
/// - 对账模式（`reconcile_source == Some(...)`）通过 `VolumeIndex::find_child` 保持既有 `EntryId` 稳定，
///   并记录 `seen_ids` 供结束后差集删旧。
pub struct LocalBootstrapStream {
    /// 待索引根目录路径。
    root: PathBuf,
    /// 所属多根配置联合哈希。
    roots_hash: [u8; 32],
    /// 单卷轻量级合成 ID 分配器与未扫描目录追踪器。
    tracker: Arc<Mutex<VolumeTracker>>,
    /// 对账只读查询源 `(store, volume_key)`：`None` 表示冷启动建库，`Some` 表示复用既有 `EntryId` 对账。
    reconcile_source: Option<(Arc<RwLock<IndexStore>>, VolumeKey)>,
    /// 遍历期间临时的**仅目录**路径映射 `(parent_id, folded_name) -> dir_entry_id`（流释放即归零）。
    dir_ids: FxHashMap<(EntryId, Box<[u8]>), EntryId>,
    /// 对账期间临时的父目录子项 O(1) 查找缓存（冷启动不占用内存，流释放即归零）。
    lookup_cache: ParentChildLookupCache,
    /// 协作式中止标志。
    stop: Arc<AtomicBool>,
    /// 单次 [`BootstrapStream::next_batch`] 上限。
    batch_size: usize,
    /// 是否已发出根目录首记录。
    emitted_root: bool,
    /// 当前遍历状态（完成后置 `None`）。
    iter: Option<DirEntryIter<WalkClientState>>,
    /// 对账遍历实际访问到的全量 [`EntryId`]；冷启动保持 `None` 以避免无用集合内存开销。
    seen_ids: Option<FxHashSet<EntryId>>,
}

impl LocalBootstrapStream {
    /// 为冷启动建库创建流式 `jwalk` 引导采集流（`seen_ids = None`，仅缓存临时目录路径映射）。
    ///
    /// - `root`：待扫描根目录路径；
    /// - `excludes`：排除目录匹配器；
    /// - `roots_hash`：配置指纹；
    /// - `tracker`：单卷合成标识追踪器；
    /// - `stop`：协作取消令牌。
    ///
    /// # 错误
    /// 当 `root` 不存在或不是目录时返回 [`SourceError::Unavailable`]。
    pub fn new_cold(
        root: PathBuf,
        excludes: &ExcludeMatcher,
        roots_hash: [u8; 32],
        tracker: Arc<Mutex<VolumeTracker>>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, SourceError> {
        Self::build(root, excludes, roots_hash, tracker, None, stop)
    }

    /// 为快照恢复对账或手动重扫创建流式 `jwalk` 采集流（通过 `VolumeIndex::find_child` 复用既有 ID 并记录 `seen_ids`）。
    ///
    /// - `root`：待扫描根目录路径；
    /// - `excludes`：排除目录匹配器；
    /// - `roots_hash`：配置指纹；
    /// - `tracker`：单卷合成标识追踪器；
    /// - `store`：共享多卷索引容器（仅在每批解析阶段持短读锁）；
    /// - `volume_key`：目标卷标识；
    /// - `stop`：协作取消令牌。
    ///
    /// # 错误
    /// 当 `root` 不存在或不是目录时返回 [`SourceError::Unavailable`]。
    pub fn new_reconcile(
        root: PathBuf,
        excludes: &ExcludeMatcher,
        roots_hash: [u8; 32],
        tracker: Arc<Mutex<VolumeTracker>>,
        store: Arc<RwLock<IndexStore>>,
        volume_key: VolumeKey,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, SourceError> {
        Self::build(
            root,
            excludes,
            roots_hash,
            tracker,
            Some((store, volume_key)),
            stop,
        )
    }

    /// 内部统一构造入口：按 `reconcile_source` 区分冷启动（`seen_ids = None`）与对账（`seen_ids = Some`）。
    fn build(
        root: PathBuf,
        excludes: &ExcludeMatcher,
        roots_hash: [u8; 32],
        tracker: Arc<Mutex<VolumeTracker>>,
        reconcile_source: Option<(Arc<RwLock<IndexStore>>, VolumeKey)>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, SourceError> {
        if !is_existing_dir(&root) {
            return Err(SourceError::Unavailable(format!(
                "local root directory does not exist: {}",
                root.display()
            )));
        }
        let iter = build_jwalk_iter(&root, excludes, &stop, 1);
        let seen_ids = reconcile_source.as_ref().map(|_| {
            let mut set = FxHashSet::default();
            set.insert(ROOT_ENTRY_ID);
            set
        });
        Ok(Self {
            root,
            roots_hash,
            tracker,
            reconcile_source,
            dir_ids: FxHashMap::default(),
            lookup_cache: ParentChildLookupCache::new(),
            stop,
            batch_size: DEFAULT_BOOTSTRAP_BATCH_SIZE,
            emitted_root: false,
            iter: Some(iter),
            seen_ids,
        })
    }

    /// 消费并返回本次遍历所见全部 [`EntryId`] 集合（冷启动模式下返回 `None`）。
    pub fn into_seen_ids(self) -> Option<FxHashSet<EntryId>> {
        self.seen_ids
    }
}

impl BootstrapStream for LocalBootstrapStream {
    fn next_batch(&mut self) -> Result<Option<BootstrapBatch>, SourceError> {
        if self.stop.load(Ordering::Acquire) {
            self.iter = None;
            return Ok(None);
        }

        let mut records = Vec::new();
        if !self.emitted_root {
            self.emitted_root = true;
            let root_mtime = fs::metadata(&self.root)
                .ok()
                .and_then(|m| m.modified().ok())
                .map(system_time_to_filetime);
            records.push(EntryRecord {
                entry_id: ROOT_ENTRY_ID,
                parent_id: EntryId(0),
                name: CompactName::from_utf8(""),
                is_dir: true,
                size: None,
                modified_ft: root_mtime,
                attributes: None,
            });
        }

        let Some(iter) = self.iter.as_mut() else {
            return if records.is_empty() {
                Ok(None)
            } else {
                Ok(Some(BootstrapBatch {
                    records,
                    estimated_total: None,
                }))
            };
        };

        // 先在完全无锁状态下从 jwalk 拉取本批原始目录项，避免持锁等待磁盘 I/O。
        let remaining = self.batch_size.saturating_sub(records.len());
        let mut raw_entries = Vec::with_capacity(remaining);
        while raw_entries.len() < remaining {
            if self.stop.load(Ordering::Acquire) {
                self.iter = None;
                break;
            }
            let Some(entry_res) = iter.next() else {
                self.iter = None;
                break;
            };
            match entry_res {
                Ok(entry) => raw_entries.push(entry),
                Err(err) => {
                    debug!(root = %self.root.display(), error = %err, "skipping jwalk entry error");
                }
            }
        }

        if !raw_entries.is_empty() {
            // 严格遵守先 `store.read()` 后 `tracker.lock()` 的加锁顺序；冷启动全程不触碰 `store`。
            let store_guard = self
                .reconcile_source
                .as_ref()
                .map(|(store, _)| store.read());
            let existing_vol = store_guard
                .as_deref()
                .zip(self.reconcile_source.as_ref())
                .and_then(|(guard, (_, key))| guard.get(key));
            let mut tracker = self.tracker.lock();

            for entry in &raw_entries {
                let full_path = entry.path();
                let Some(components) = strip_relative_components(&self.root, None, &full_path)
                else {
                    continue;
                };
                if components.is_empty() {
                    continue;
                }
                append_jwalk_entry_records(
                    entry,
                    &components,
                    existing_vol.map(|vol| (vol, &mut self.lookup_cache)),
                    &mut self.dir_ids,
                    &mut tracker,
                    self.seen_ids.as_mut(),
                    &mut records,
                );
            }
        }

        if records.is_empty() {
            Ok(None)
        } else {
            Ok(Some(BootstrapBatch {
                records,
                estimated_total: None,
            }))
        }
    }

    fn into_cursor(self: Box<Self>) -> Result<(EntryId, SyncCursor), SourceError> {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Ok((
            ROOT_ENTRY_ID,
            SyncCursor::LocalWatch {
                roots_hash: self.roots_hash,
                snapshot_unix_secs: now_unix,
            },
        ))
    }
}

/// 在无锁状态下使用 `jwalk` 递归采集给定新建子目录的全部条目，并按 `chunk_size` 分块回调给调用方提交。
///
/// 磁盘遍历与元数据提取全程在 `on_chunk` 之外执行，调用方仅在 `on_chunk` 回调内短暂获取写锁分块写入 `VolumeIndex`。
///
/// 入参：
/// - `root` / `canonical_root`：所属监控根目录及其规范物理路径；
/// - `subtree_dir`：待递归补扫的新建目录路径；
/// - `excludes`：排除目录匹配器；
/// - `stop`：协作式停止标记；
/// - `chunk_size`：单次回调提交的分块条目上限（至少为 `1`）；
/// - `on_chunk`：消费每块 [`WalkedSubtreeEntry`] 切片的提交闭包。
pub(crate) fn walk_created_subtree(
    root: &Path,
    canonical_root: Option<&Path>,
    subtree_dir: &Path,
    excludes: &ExcludeMatcher,
    stop: &Arc<AtomicBool>,
    chunk_size: usize,
    mut on_chunk: impl FnMut(&[WalkedSubtreeEntry]),
) {
    let chunk_cap = chunk_size.max(1);
    let mut chunk = Vec::with_capacity(chunk_cap.min(DEFAULT_BOOTSTRAP_BATCH_SIZE));
    let iter = build_jwalk_iter(subtree_dir, excludes, stop, 1);

    for entry_res in iter {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        let full_path = entry.path();
        let Some(components) = strip_relative_components(root, canonical_root, &full_path) else {
            continue;
        };
        if components.is_empty() {
            continue;
        }
        let is_symlink = entry.file_type.is_symlink();
        let is_dir = entry.file_type.is_dir() && !is_symlink;
        if excludes.has_excluded_rel_component(&components, is_dir) {
            continue;
        }
        let compact_components: Vec<CompactName> =
            components.into_iter().map(os_str_to_compact_name).collect();
        if compact_components.iter().any(|c| c.as_bytes().is_empty()) {
            continue;
        }
        let size = if !is_dir && !is_symlink {
            entry.client_state.size
        } else {
            None
        };
        chunk.push(WalkedSubtreeEntry {
            components: compact_components,
            is_dir,
            size,
            modified_ft: entry.client_state.modified_ft,
        });
        if chunk.len() >= chunk_cap {
            on_chunk(&chunk);
            chunk.clear();
        }
    }

    if !chunk.is_empty() && !stop.load(Ordering::Acquire) {
        on_chunk(&chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id_map::PATH_CASE_SENSITIVE;
    use tempfile::TempDir;

    #[test]
    fn parent_child_lookup_cache_classifies_empty_dirs_caches_preexisting_once_and_evicts_lru() {
        let mut vol = VolumeIndex::with_root(ROOT_ENTRY_ID);
        vol.set_mount_prefix(r"C:\Test\");
        let mut records = vec![
            EntryRecord {
                entry_id: ROOT_ENTRY_ID,
                parent_id: EntryId(0),
                name: CompactName::from_utf8(""),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(2),
                parent_id: ROOT_ENTRY_ID,
                name: CompactName::from_utf8("empty_dir"),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(3),
                parent_id: ROOT_ENTRY_ID,
                name: CompactName::from_utf8("flat_dir"),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(4),
                parent_id: EntryId(3),
                name: CompactName::from_utf8("cafe.txt"),
                is_dir: false,
                size: Some(1),
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(5),
                parent_id: EntryId(3),
                name: CompactName::from_utf8("caf\u{00E9}.txt"),
                is_dir: false,
                size: Some(2),
                modified_ft: None,
                attributes: None,
            },
        ];
        // 额外构造超过缓存上限的父目录以验证 LRU 淘汰不越界。
        let mut next_id = 10u64;
        let mut extra_parents = Vec::new();
        for i in 0..(MAX_PREEXISTING_PARENT_CACHE + 5) {
            let dir_id = EntryId(next_id);
            let child_id = EntryId(next_id + 1);
            next_id += 2;
            extra_parents.push((dir_id, child_id));
            records.push(EntryRecord {
                entry_id: dir_id,
                parent_id: ROOT_ENTRY_ID,
                name: CompactName::from_utf8(format!("p_{i}")),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            });
            records.push(EntryRecord {
                entry_id: child_id,
                parent_id: dir_id,
                name: CompactName::from_utf8("item.txt"),
                is_dir: false,
                size: Some(1),
                modified_ft: None,
                attributes: None,
            });
        }
        vol.apply_bootstrap(&records, None);

        let mut cache = ParentChildLookupCache::new();
        // 1. 空目录连续查找 1,000 次新文件，不触发任何子链构建扫描。
        for i in 0..1000 {
            assert_eq!(
                cache.lookup_existing(&vol, EntryId(2), format!("new_{i}.txt").as_bytes()),
                None
            );
        }
        assert_eq!(cache.children_scan_count(), 0);
        assert!(cache.fresh_empty_dirs.contains(&EntryId(2)));

        // 2. 含既有子项的扁平目录连续查找 1,000 次仅扫描子链 1 次，且严格区分重音符号。
        assert_eq!(
            cache.lookup_existing(&vol, EntryId(3), b"cafe.txt"),
            Some(EntryId(4))
        );
        #[cfg(windows)]
        {
            assert_eq!(
                cache.lookup_existing(&vol, EntryId(3), b"CAFE.TXT"),
                Some(EntryId(4))
            );
            assert_eq!(
                cache.lookup_existing(&vol, EntryId(3), "CAF\u{00C9}.TXT".as_bytes()),
                Some(EntryId(5))
            );
        }
        for i in 0..1000 {
            assert_eq!(
                cache.lookup_existing(&vol, EntryId(3), format!("miss_{i}.txt").as_bytes()),
                None
            );
        }
        assert_eq!(cache.children_scan_count(), 1);

        // 3. 超过 MAX_PREEXISTING_PARENT_CACHE 个活跃父目录时缓存长度保持有界。
        for &(dir_id, child_id) in &extra_parents {
            assert_eq!(
                cache.lookup_existing(&vol, dir_id, b"item.txt"),
                Some(child_id)
            );
        }
        assert!(cache.preexisting_parents.len() <= MAX_PREEXISTING_PARENT_CACHE);
    }

    #[test]
    fn jwalk_worker_threads_collect_metadata_into_client_state() {
        let temp = TempDir::new().expect("create tempdir");
        let sub = temp.path().join("sub");
        let excluded = temp.path().join(".git");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&excluded).unwrap();
        fs::write(sub.join("payload.bin"), vec![42u8; 1234]).unwrap();
        fs::write(excluded.join("ignored.txt"), b"skip").unwrap();

        let excludes = ExcludeMatcher::new(&[".git".to_string()]);
        let stop = Arc::new(AtomicBool::new(false));
        let entries: Vec<_> = build_jwalk_iter(temp.path(), &excludes, &stop, 1)
            .filter_map(Result::ok)
            .collect();

        let file = entries
            .iter()
            .find(|e| e.file_name == OsStr::new("payload.bin"))
            .expect("payload.bin must be visited");
        assert_eq!(file.client_state.size, Some(1234));
        assert!(file.client_state.modified_ft.is_some());

        let dir = entries
            .iter()
            .find(|e| e.file_name == OsStr::new("sub"))
            .expect("sub dir must be visited");
        assert_eq!(dir.client_state.size, None);
        assert!(dir.client_state.modified_ft.is_some());

        assert!(
            entries
                .iter()
                .all(|e| e.file_name != OsStr::new("ignored.txt")),
            "excluded directory children must not be visited"
        );
    }

    #[test]
    fn bootstrap_stream_cold_boot_skips_seen_ids_and_caches_dirs_only_while_reconcile_preserves_ids()
     {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let sub = root.join("docs").join("nested");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("top.txt"), b"top").unwrap();
        fs::write(root.join("docs").join("a.txt"), b"a").unwrap();
        fs::write(sub.join("b.txt"), b"b").unwrap();

        let excludes = ExcludeMatcher::default();
        let stop = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(VolumeTracker::new(ROOT_ENTRY_ID)));

        // 1. 冷启动：seen_ids 必须为 None，且 dir_ids 仅包含 2 个目录（docs 与 nested），不含任何文件。
        let mut cold_stream = LocalBootstrapStream::new_cold(
            root.clone(),
            &excludes,
            [1u8; 32],
            Arc::clone(&tracker),
            Arc::clone(&stop),
        )
        .unwrap();
        assert!(cold_stream.seen_ids.is_none());

        let vol_key = VolumeKey::from_bytes([9u8; 16]);
        let mut vol = VolumeIndex::with_root(ROOT_ENTRY_ID);
        vol.set_mount_prefix(format!("{}\\", root.display()));
        while let Some(batch) = cold_stream.next_batch().unwrap() {
            vol.apply_bootstrap_batch(&batch.records);
        }
        assert_eq!(
            cold_stream.dir_ids.len(),
            2,
            "cold boot dir_ids must only store directories, never files"
        );
        assert!(cold_stream.into_seen_ids().is_none());
        vol.finish_bootstrap(None);

        let docs_idx = vol
            .find_child(vol.root(), b"docs", PATH_CASE_SENSITIVE)
            .unwrap();
        let a_idx = vol
            .find_child(docs_idx, b"a.txt", PATH_CASE_SENSITIVE)
            .unwrap();
        let orig_docs_id = EntryId(vol.entry(docs_idx).frn().0);
        let orig_a_id = EntryId(vol.entry(a_idx).frn().0);

        // 离线新增一个文件，准备对账。
        fs::write(sub.join("offline_new.txt"), b"new").unwrap();

        let mut store_inner = IndexStore::new();
        store_inner.insert_volume(vol_key, vol);
        let store = Arc::new(RwLock::new(store_inner));
        let tracker2 = Arc::new(Mutex::new(VolumeTracker::from_volume_index(
            store.read().get(&vol_key).unwrap(),
        )));

        // 2. 对账模式：seen_ids 为 Some，既有条目复用原 EntryId，新条目分配新 ID。
        let mut rec_stream = LocalBootstrapStream::new_reconcile(
            root,
            &excludes,
            [1u8; 32],
            tracker2,
            Arc::clone(&store),
            vol_key,
            stop,
        )
        .unwrap();
        let mut collected = Vec::new();
        while let Some(batch) = rec_stream.next_batch().unwrap() {
            collected.extend(batch.records);
        }
        let seen = rec_stream
            .into_seen_ids()
            .expect("reconcile stream must collect seen_ids");

        let docs_rec = collected
            .iter()
            .find(|r| r.name.as_bytes() == b"docs")
            .unwrap();
        let a_rec = collected
            .iter()
            .find(|r| r.name.as_bytes() == b"a.txt")
            .unwrap();
        let new_rec = collected
            .iter()
            .find(|r| r.name.as_bytes() == b"offline_new.txt")
            .unwrap();
        assert_eq!(docs_rec.entry_id, orig_docs_id);
        assert_eq!(a_rec.entry_id, orig_a_id);
        assert!(seen.contains(&orig_docs_id));
        assert!(seen.contains(&orig_a_id));
        assert!(seen.contains(&new_rec.entry_id));
        assert_ne!(new_rec.entry_id, orig_docs_id);
        assert_ne!(new_rec.entry_id, orig_a_id);
    }

    #[cfg(windows)]
    #[test]
    fn strip_relative_components_folds_non_ascii_windows_root_prefix() {
        let root = Path::new(r"C:\Übung\Docs");
        let path = Path::new(r"c:\übung\docs\sub\note.txt");
        let rel = strip_relative_components(root, None, path)
            .expect("non-ASCII case-folded Windows root prefix must match");
        assert_eq!(rel, vec![OsStr::new("sub"), OsStr::new("note.txt")]);
    }
}
