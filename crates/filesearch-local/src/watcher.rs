//! 基于 `notify` 的跨平台增量文件系统监听与事件合并器。
//!
//! 职责：
//! - 使用 `notify::recommended_watcher` 对每个存在的根目录开启递归监听；
//! - 短窗口事件合并（含 Windows `RenameMode::From` + `RenameMode::To` 配对与突发写入去重）；
//! - 将 Create / Modify / Rename / Remove 直接按因果顺序施加至唯一权威 [`VolumeIndex`]，
//!   同时保证新建目录的磁盘遍历严格在无锁状态下执行并按 `WRITE_BATCH_CHUNK` 分块提交；
//! - 遇到队列溢出或内核重扫标志（`Event::need_rescan()`）时发出 [`VolumeDelta::SyncLost`]。

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use filesearch_core::types::{EntryIdx, Frn};
use filesearch_core::{
    CompactName, EntryId, EntryRecord, IndexStore, SourceError, SyncLostReason, VolumeDelta,
    VolumeIndex, VolumeKey,
};
use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use tracing::{debug, warn};

use crate::id_map::{
    PATH_CASE_SENSITIVE, VolumeTracker, fold_key_component, os_str_to_compact_name,
};
use crate::walker::{
    ExcludeMatcher, ParentChildLookupCache, strip_relative_components, system_time_to_filetime,
    walk_created_subtree,
};
use crate::{WRITE_BATCH_CHUNK, bump_mutation_gen};

/// 突发事件短合并等待窗口（兼顾瞬时写聚合与低延迟响应）。
pub(crate) const COALESCE_WINDOW: Duration = Duration::from_millis(25);
/// Windows `RenameMode::From` 等待配对 `RenameMode::To` 的最长宽限。
const RENAME_PAIR_TIMEOUT: Duration = Duration::from_millis(80);
/// 内部待翻译队列上限，超出即视为溢出并触发全量重扫。
const MAX_BUFFERED_RAW_EVENTS: usize = 32_768;

/// `notify` 原始事件与 watcher 句柄包装。
///
/// 在全量扫描启动之前创建，确保扫盘期间的变更在内核/通道缓冲内不丢失；
/// 释放（Drop）时自动关闭全部平台目录监听句柄。
pub(crate) struct RawWatchHandle {
    /// 底层推荐平台监听实现。
    _watcher: RecommendedWatcher,
}

impl RawWatchHandle {
    /// 为一组已存在根目录启动 `notify::recommended_watcher` 监听，并将原始事件投递给回调 `on_event`。
    ///
    /// 参数：`roots` 为待监听根目录切片；`on_event` 为线程安全的事件投递闭包（通常转发至统一协调通道）。
    /// 返回：成功返回持有底层监听句柄的 [`RawWatchHandle`]；初始化失败返回 [`SourceError::Io`]。
    pub(crate) fn start(
        roots: &[PathBuf],
        on_event: impl FnMut(notify::Result<Event>) + Send + 'static,
    ) -> Result<Self, SourceError> {
        let mut watcher = notify::recommended_watcher(on_event)
            .map_err(|e| SourceError::Io(format!("初始化文件系统监听器失败: {e}")))?;

        for root in roots {
            if !root.is_dir() {
                continue;
            }
            if let Err(err) = watcher.watch(root, RecursiveMode::Recursive) {
                let msg = err.to_string();
                if msg.to_ascii_lowercase().contains("permission denied") {
                    debug!(
                        root = %root.display(),
                        error = %err,
                        "skip watching inaccessible directory"
                    );
                } else {
                    warn!(root = %root.display(), error = %err, "failed to watch fallback directory");
                }
            }
        }

        Ok(Self { _watcher: watcher })
    }
}

/// 单个受监控根目录在事件翻译器中的静态上下文。
///
/// 仅在 `filesearch-local` 的监听翻译器与协调循环中使用。
#[derive(Clone)]
pub(crate) struct WatchedRoot {
    /// 用户配置/规范化后的监控根路径。
    pub root: PathBuf,
    /// `fs::canonicalize` 后的真实物理路径（用于辅助剥离 OS 事件前缀）。
    pub canonical_root: Option<PathBuf>,
    /// 该根目录在 `IndexStore` 中对应的卷标识。
    pub volume_key: VolumeKey,
    /// 该根目录专用的轻量级合成 ID 分配器与未扫描目录追踪器。
    pub tracker: Arc<Mutex<VolumeTracker>>,
}

impl WatchedRoot {
    /// 将事件绝对路径剥离根目录前缀并返回相对路径组件。
    fn strip_relative<'a>(&self, path: &'a Path) -> Option<Vec<&'a OsStr>> {
        strip_relative_components(&self.root, self.canonical_root.as_deref(), path)
    }
}

/// 待配对的重命名源路径状态（覆盖 Windows `From` + `To` 拆分事件）。
///
/// 仅限本文件（`watcher.rs`）内使用。
struct PendingRenameFrom {
    /// 所属根目录索引。
    root_idx: usize,
    /// 原始路径。
    path: PathBuf,
    /// 可选 `notify` 事件追踪号。
    tracker: Option<usize>,
    /// 收到 `From` 事件的时间戳。
    received_at: Instant,
}

/// 单次监听事件批处理或重命名超时冲刷作用于 [`IndexStore`] 后的汇总结果。
///
/// 仅在 `filesearch-local` 内部由 [`EventTranslator`] 返回给协调主循环，
/// 用于更新刷盘/紧缩计时器并在同步断链时触发全量对账。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BatchApplyOutcome {
    /// 本次处理是否向任意卷的 [`VolumeIndex`] 施加了至少一次变更。
    pub mutated: bool,
    /// 本次处理是否触发了 [`VolumeDelta::SyncLost`]（事件溢出、内核要求重扫或监听错误）。
    pub sync_lost: bool,
}

impl BatchApplyOutcome {
    /// 合并另一次事件处理结果的脏变与同步丢失标志。
    #[inline]
    pub(crate) fn merge(&mut self, other: Self) {
        self.mutated |= other.mutated;
        self.sync_lost |= other.sync_lost;
    }
}

/// 在 [`VolumeIndex`] 中按相对路径组件逐段解析条目槽位索引。
///
/// 入参：`vol` 为目标卷只读引用，`components` 为相对根目录的路径组件切片。
/// 返回：完整命中的条目 [`EntryIdx`]；任一段不存在或含空组件时返回 `None`。
fn resolve_rel_path(vol: &VolumeIndex, components: &[&OsStr]) -> Option<EntryIdx> {
    let mut cur = vol.root();
    for comp in components {
        let compact = os_str_to_compact_name(comp);
        if compact.as_bytes().is_empty() {
            return None;
        }
        cur = vol.find_child(cur, compact.as_bytes(), PATH_CASE_SENSITIVE)?;
    }
    Some(cur)
}

/// 子树补扫临时目录映射的键类型 `(parent_id, folded_component)`。
type DirPathKey = (EntryId, Box<[u8]>);
/// 子树补扫预热目录链项 `(DirPathKey, dir_entry_id)` 列表。
type ResolvedDirSeed = Vec<(DirPathKey, EntryId)>;

/// 确保相对目录链 `dir_components` 在 [`VolumeIndex`] 中逐级存在；缺失的中间目录按序补建。
///
/// 入参：
/// - `vol`：待更新卷索引；
/// - `tracker`：该卷合成标识追踪器；
/// - `dir_components`：自顶向下的父目录组件名切片；
/// - `mark_missing_unwalked`：新建缺失祖先目录时是否加入 `unwalked_dirs`；
/// - `resolved_chain`：可选输出容器，记录沿途每一段 `(parent_id, folded_name) -> dir_id` 供后续子树补扫预热目录缓存。
///
/// 返回：末尾目录的 `(EntryIdx, EntryId)`；若出现空组件名返回 `None`。
fn ensure_compact_dir_chain(
    vol: &mut VolumeIndex,
    tracker: &mut VolumeTracker,
    dir_components: &[CompactName],
    mark_missing_unwalked: bool,
    mut resolved_chain: Option<&mut ResolvedDirSeed>,
) -> Option<(EntryIdx, EntryId)> {
    let mut cur_idx = vol.root();
    let mut cur_id = vol.root_entry_id();
    for compact in dir_components {
        if compact.as_bytes().is_empty() {
            return None;
        }
        let next = if let Some(child_idx) =
            vol.find_child(cur_idx, compact.as_bytes(), PATH_CASE_SENSITIVE)
        {
            let child_id = EntryId(vol.entry(child_idx).frn().0);
            if !vol.entry(child_idx).is_dir() {
                // 原文件节点已变为子路径的真实祖先目录，立即原位升级为目录。
                if mark_missing_unwalked {
                    tracker.mark_unwalked(child_id);
                }
                vol.apply_delta(VolumeDelta::Upsert(EntryRecord {
                    entry_id: child_id,
                    parent_id: cur_id,
                    name: compact.clone(),
                    is_dir: true,
                    size: None,
                    modified_ft: None,
                    attributes: None,
                }));
            }
            (child_idx, child_id)
        } else {
            let new_id = tracker.alloc_id();
            if mark_missing_unwalked {
                tracker.mark_unwalked(new_id);
            }
            vol.apply_delta(VolumeDelta::Upsert(EntryRecord {
                entry_id: new_id,
                parent_id: cur_id,
                name: compact.clone(),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            }));
            let new_idx = vol
                .head_of(Frn(new_id.0))
                .expect("just upserted ancestor directory must exist in VolumeIndex");
            (new_idx, new_id)
        };
        if let Some(chain) = resolved_chain.as_deref_mut() {
            chain.push(((cur_id, fold_key_component(compact.as_bytes())), next.1));
        }
        cur_idx = next.0;
        cur_id = next.1;
    }
    Some((cur_idx, cur_id))
}

/// 将 `notify` 原始事件流按短时间窗口合并并直接施加到 [`IndexStore`] 的有状态转换器。
///
/// 仅在 `filesearch-local` 的协调线程中使用；批内事件按序落地到 [`VolumeIndex`]，
/// 确保同批 `Create -> Rename -> Remove` 具备完整因果可见性。
pub(crate) struct EventTranslator {
    /// 受监控根目录列表。
    roots: Vec<WatchedRoot>,
    /// 排除目录名匹配器。
    excludes: ExcludeMatcher,
    /// 协作中止标志（用于快速中断新建目录递归补全）。
    stop: Arc<AtomicBool>,
    /// 索引变更单调代数（每次持写锁修改 `IndexStore` 时同步递增）。
    mutation_gen: Arc<AtomicU64>,
    /// 尚未配对的 `RenameMode::From` 源端缓存。
    pending_from: Option<PendingRenameFrom>,
}

impl EventTranslator {
    /// 构造基于多根目录上下文的增量事件翻译器。
    ///
    /// 入参：`roots` 为受监控根目录列表，`excludes` 为排除目录匹配器，
    /// `stop` 为协作停止令牌，`mutation_gen` 为共享索引变更代数计数器。
    pub(crate) fn new(
        roots: Vec<WatchedRoot>,
        excludes: ExcludeMatcher,
        stop: Arc<AtomicBool>,
        mutation_gen: Arc<AtomicU64>,
    ) -> Self {
        Self {
            roots,
            excludes,
            stop,
            mutation_gen,
            pending_from: None,
        }
    }

    /// 定位 `path` 所属的最匹配（最深前缀）监控根目录索引。
    fn locate_root(&self, path: &Path) -> Option<usize> {
        self.roots
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                r.strip_relative(path)
                    .map(|comps| (i, r.root.as_os_str().len(), comps.len()))
            })
            .max_by_key(|&(_, prefix_len, _)| prefix_len)
            .map(|(i, _, _)| i)
    }

    /// 如果 `pending_from` 已超过配对窗口则将其作为移除事件直接施加到 `store`。
    pub(crate) fn flush_expired_rename(
        &mut self,
        store: &Arc<RwLock<IndexStore>>,
    ) -> BatchApplyOutcome {
        let expired = self
            .pending_from
            .as_ref()
            .is_some_and(|p| p.received_at.elapsed() >= RENAME_PAIR_TIMEOUT);
        let mut outcome = BatchApplyOutcome::default();
        if expired && let Some(pending) = self.pending_from.take() {
            outcome.mutated |= self.apply_remove(pending.root_idx, &pending.path, store);
        }
        outcome
    }

    /// 若当前正等待 `RenameMode::To` 配对，返回距离配对超时的剩余等待时长。
    pub(crate) fn next_deadline(&self) -> Option<Duration> {
        self.pending_from
            .as_ref()
            .map(|p| RENAME_PAIR_TIMEOUT.saturating_sub(p.received_at.elapsed()))
    }

    /// 清除尚未配对的 `RenameMode::From` 挂起状态，避免重扫对账完成后误发出陈旧删除事件。
    pub(crate) fn clear_pending_rename(&mut self) {
        self.pending_from = None;
    }

    /// 处理一批从 `notify` 通道收集的原始事件并按因果顺序直接施加到 `store`。
    ///
    /// 批内每个结构变更立即对后续事件可见；新建目录的子树磁盘遍历全程在无锁状态下执行，
    /// 并按 `WRITE_BATCH_CHUNK` 分块短暂持写锁提交。
    pub(crate) fn process_batch(
        &mut self,
        raw_events: Vec<notify::Result<Event>>,
        store: &Arc<RwLock<IndexStore>>,
    ) -> BatchApplyOutcome {
        if raw_events.len() > MAX_BUFFERED_RAW_EVENTS {
            self.pending_from = None;
            return self.apply_sync_lost(SyncLostReason::EventOverflow, store);
        }

        // 在保留因果顺序的前提下合并连续重复的同路径 Create/Modify 事件。
        let mut coalesced: Vec<Event> = Vec::with_capacity(raw_events.len());
        for item in raw_events {
            match item {
                Ok(ev) => {
                    if ev.need_rescan() {
                        self.pending_from = None;
                        return self.apply_sync_lost(SyncLostReason::EventOverflow, store);
                    }
                    if let Some(prev) = coalesced.last_mut()
                        && is_coalesceable_upsert(&prev.kind)
                        && is_coalesceable_upsert(&ev.kind)
                        && prev.paths == ev.paths
                    {
                        // 合并同路径相邻事件时保留更高的 Create 语义，避免目录新建后的子树补扫被降级跳过。
                        if matches!(ev.kind, EventKind::Create(_)) {
                            prev.kind = ev.kind;
                        }
                        continue;
                    }
                    coalesced.push(ev);
                }
                Err(err) => {
                    debug!(error = %err, "notify watcher reported error; requesting rescan");
                    self.pending_from = None;
                    return self.apply_sync_lost(SyncLostReason::Other(err.to_string()), store);
                }
            }
        }

        let mut outcome = BatchApplyOutcome::default();
        for ev in coalesced {
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            outcome.mutated |= self.process_single_event(ev, store);
        }
        outcome
    }

    /// 翻译并立即施加单个 `notify::Event` 到 `store`。
    fn process_single_event(&mut self, ev: Event, store: &Arc<RwLock<IndexStore>>) -> bool {
        let mut mutated = false;
        match ev.kind {
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                if ev.paths.len() >= 2 {
                    mutated |= self.flush_pending_from_as_remove(store);
                    mutated |= self.apply_rename_pair(&ev.paths[0], &ev.paths[1], store);
                }
            }
            EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                mutated |= self.flush_pending_from_as_remove(store);
                let tracker = ev.tracker();
                if let Some(path) = ev.paths.into_iter().next()
                    && let Some(root_idx) = self.locate_root(&path)
                {
                    self.pending_from = Some(PendingRenameFrom {
                        root_idx,
                        path,
                        tracker,
                        received_at: Instant::now(),
                    });
                }
            }
            EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                let to_tracker = ev.tracker();
                let Some(to_path) = ev.paths.into_iter().next() else {
                    return false;
                };
                if let Some(pending) = self.pending_from.take() {
                    let tracker_ok = match (pending.tracker, to_tracker) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    };
                    if tracker_ok {
                        return self.apply_rename_pair(&pending.path, &to_path, store);
                    }
                    mutated |= self.apply_remove(pending.root_idx, &pending.path, store);
                }
                if let Some(root_idx) = self.locate_root(&to_path) {
                    mutated |= self.apply_upsert(root_idx, &to_path, true, store);
                }
            }
            EventKind::Modify(ModifyKind::Name(_)) => {
                mutated |= self.flush_pending_from_as_remove(store);
                for path in ev.paths {
                    let Some(root_idx) = self.locate_root(&path) else {
                        continue;
                    };
                    if fs::symlink_metadata(&path).is_ok() {
                        mutated |= self.apply_upsert(root_idx, &path, true, store);
                    } else {
                        mutated |= self.apply_remove(root_idx, &path, store);
                    }
                }
            }
            EventKind::Create(_) => {
                mutated |= self.flush_pending_from_as_remove(store);
                for path in ev.paths {
                    if let Some(root_idx) = self.locate_root(&path) {
                        mutated |= self.apply_upsert(root_idx, &path, true, store);
                    }
                }
            }
            EventKind::Modify(_) => {
                // 不主动冲刷 pending_from：Windows 重命名期间偶发夹带原路径或父目录的 Modify 事件。
                for path in ev.paths {
                    if let Some(root_idx) = self.locate_root(&path) {
                        mutated |= self.apply_upsert(root_idx, &path, false, store);
                    }
                }
            }
            EventKind::Remove(_) => {
                mutated |= self.flush_pending_from_as_remove(store);
                for path in ev.paths {
                    if let Some(root_idx) = self.locate_root(&path) {
                        mutated |= self.apply_remove(root_idx, &path, store);
                    }
                }
            }
            EventKind::Access(_) | EventKind::Any | EventKind::Other => {}
        }
        mutated
    }

    /// 将尚在缓存中的 `pending_from` 冲刷为移除操作。
    fn flush_pending_from_as_remove(&mut self, store: &Arc<RwLock<IndexStore>>) -> bool {
        if let Some(pending) = self.pending_from.take() {
            self.apply_remove(pending.root_idx, &pending.path, store)
        } else {
            false
        }
    }

    /// 处理已配对的跨路径或同目录重命名/移动（含排除检测、自后代防环与覆盖目标后序清理）。
    fn apply_rename_pair(&self, from: &Path, to: &Path, store: &Arc<RwLock<IndexStore>>) -> bool {
        let from_root = self.locate_root(from);
        let to_root = self.locate_root(to);

        match (from_root, to_root) {
            (Some(ri_from), Some(ri_to)) if ri_from == ri_to => {
                let root_ctx = &self.roots[ri_from];
                let Some(old_comps) = root_ctx.strip_relative(from) else {
                    return false;
                };
                let Some(new_comps) = root_ctx.strip_relative(to) else {
                    return false;
                };
                if old_comps.is_empty() || new_comps.is_empty() {
                    return false;
                }

                // 锁外读取目标元数据，避免持索引写锁期间执行文件系统 I/O。
                let meta_is_dir = fs::symlink_metadata(to)
                    .ok()
                    .map(|m| m.file_type().is_dir());

                let parent_compact: Vec<CompactName> = new_comps[..new_comps.len() - 1]
                    .iter()
                    .map(|c| os_str_to_compact_name(c))
                    .collect();
                let new_compact =
                    os_str_to_compact_name(new_comps.last().expect("checked non-empty"));
                if new_compact.as_bytes().is_empty()
                    || parent_compact.iter().any(|c| c.as_bytes().is_empty())
                {
                    return false;
                }

                /// 同卷重命名持写锁判定后的后续执行分支。
                ///
                /// 仅限 `apply_rename_pair` 内部使用，用于将锁外磁盘遍历/分块删除与写锁判定解耦。
                enum RenameNext {
                    /// 已在当前写锁内完成处理或安全忽略，携带是否发生索引变更。
                    Done(bool),
                    /// 源路径不在索引中，需在锁外按新建并递归补扫处理。
                    FallbackUpsert,
                    /// 目标路径命中排除规则，需在锁外按子树移除原路径处理。
                    RemoveSource,
                    /// 目标路径被覆盖的子树超过单批上限，需先分块删旧再执行重命名。
                    ChunkedOverwrite {
                        /// 待移动源条目的合成标识。
                        old_id: EntryId,
                        /// 目标父目录合成标识。
                        new_parent_id: EntryId,
                        /// 目标新文件名。
                        new_name: CompactName,
                        /// 被覆盖目标子树的后序待删合成标识列表。
                        overwritten_ids: Vec<EntryId>,
                    },
                }

                let next = (|| {
                    let mut guard = store.write();
                    let Some(vol) = guard.get_mut(&root_ctx.volume_key) else {
                        return RenameNext::Done(false);
                    };
                    let Some(old_idx) = resolve_rel_path(vol, &old_comps) else {
                        return RenameNext::FallbackUpsert;
                    };
                    if old_idx == vol.root() || vol.is_synthetic(old_idx) {
                        return RenameNext::Done(false);
                    }
                    let target_is_dir = meta_is_dir.unwrap_or_else(|| vol.entry(old_idx).is_dir());
                    // 若目标路径命中排除规则（例如重命名为 node_modules 或移入 .git），从索引移除原子树。
                    if self
                        .excludes
                        .has_excluded_rel_component(&new_comps, target_is_dir)
                    {
                        return RenameNext::RemoveSource;
                    }
                    // 预检已有前缀不经过 old_idx 或其后代，防止在拒绝成环重命名前补建幽灵祖先目录。
                    let mut check_idx = vol.root();
                    for comp in &parent_compact {
                        if let Some(next_idx) =
                            vol.find_child(check_idx, comp.as_bytes(), PATH_CASE_SENSITIVE)
                        {
                            if vol.is_ancestor(old_idx, next_idx) {
                                return RenameNext::Done(false);
                            }
                            check_idx = next_idx;
                        } else {
                            break;
                        }
                    }

                    let old_id = EntryId(vol.entry(old_idx).frn().0);
                    let mut tracker = root_ctx.tracker.lock();
                    let Some((new_parent_idx, new_parent_id)) =
                        ensure_compact_dir_chain(vol, &mut tracker, &parent_compact, true, None)
                    else {
                        return RenameNext::Done(false);
                    };
                    if vol.is_ancestor(old_idx, new_parent_idx) {
                        return RenameNext::Done(false);
                    }
                    let overwritten_ids = if let Some(target_idx) =
                        vol.find_child(new_parent_idx, new_compact.as_bytes(), PATH_CASE_SENSITIVE)
                    {
                        if target_idx == old_idx || vol.is_synthetic(target_idx) {
                            Vec::new()
                        } else if vol.is_ancestor(target_idx, old_idx) {
                            // 禁止将子孙节点重命名覆盖其自身祖先（如 a/b -> a），避免先删祖先子树误删源节点。
                            return RenameNext::Done(false);
                        } else {
                            vol.collect_subtree_ids_post_order(target_idx)
                        }
                    } else {
                        Vec::new()
                    };

                    if overwritten_ids.len() <= WRITE_BATCH_CHUNK {
                        if !overwritten_ids.is_empty() {
                            tracker.remove_unwalked_ids(&overwritten_ids);
                            for ov_id in overwritten_ids {
                                vol.apply_delta(VolumeDelta::Remove { entry_id: ov_id });
                            }
                        }
                        vol.apply_delta(VolumeDelta::Rename {
                            entry_id: old_id,
                            new_parent_id,
                            new_name: new_compact,
                        });
                        bump_mutation_gen(&self.mutation_gen);
                        RenameNext::Done(true)
                    } else {
                        tracker.remove_unwalked_ids(&overwritten_ids);
                        RenameNext::ChunkedOverwrite {
                            old_id,
                            new_parent_id,
                            new_name: new_compact,
                            overwritten_ids,
                        }
                    }
                })();

                match next {
                    RenameNext::Done(mutated) => mutated,
                    RenameNext::FallbackUpsert => {
                        // 原路径未入库（例如从排除目录外移入），按新建处理并在目录时锁外递归补扫。
                        self.apply_upsert(ri_to, to, true, store)
                    }
                    RenameNext::RemoveSource => self.apply_remove(ri_from, from, store),
                    RenameNext::ChunkedOverwrite {
                        old_id,
                        new_parent_id,
                        new_name,
                        overwritten_ids,
                    } => {
                        for chunk in overwritten_ids.chunks(WRITE_BATCH_CHUNK) {
                            if self.stop.load(Ordering::Acquire) {
                                return true;
                            }
                            let mut guard = store.write();
                            if let Some(vol) = guard.get_mut(&root_ctx.volume_key) {
                                for &ov_id in chunk {
                                    vol.apply_delta(VolumeDelta::Remove { entry_id: ov_id });
                                }
                                bump_mutation_gen(&self.mutation_gen);
                            }
                        }
                        if !self.stop.load(Ordering::Acquire) {
                            let mut guard = store.write();
                            if let Some(vol) = guard.get_mut(&root_ctx.volume_key) {
                                vol.apply_delta(VolumeDelta::Rename {
                                    entry_id: old_id,
                                    new_parent_id,
                                    new_name,
                                });
                                bump_mutation_gen(&self.mutation_gen);
                            }
                        }
                        true
                    }
                }
            }
            (Some(ri_from), Some(ri_to)) => {
                let m1 = self.apply_remove(ri_from, from, store);
                let m2 = self.apply_upsert(ri_to, to, true, store);
                m1 || m2
            }
            (Some(ri_from), None) => self.apply_remove(ri_from, from, store),
            (None, Some(ri_to)) => self.apply_upsert(ri_to, to, true, store),
            (None, None) => false,
        }
    }

    /// 针对新建或修改事件直接更新 [`VolumeIndex`]；新目录或未扫描目录在 `walk_new_dir == true` 时
    /// 严格在锁外递归遍历子项并按 `WRITE_BATCH_CHUNK` 分块提交。
    fn apply_upsert(
        &self,
        root_idx: usize,
        path: &Path,
        walk_new_dir: bool,
        store: &Arc<RwLock<IndexStore>>,
    ) -> bool {
        let root_ctx = &self.roots[root_idx];
        let Some(components) = root_ctx.strip_relative(path) else {
            return false;
        };
        if components.is_empty() {
            return false;
        }
        // 锁外读取磁盘元数据。
        let Ok(meta) = fs::symlink_metadata(path) else {
            // 文件可能已被迅速删除或重命名，忽略以避免写入幻影条目。
            return false;
        };
        let is_symlink = meta.file_type().is_symlink();
        let is_dir = meta.file_type().is_dir() && !is_symlink;
        if self
            .excludes
            .has_excluded_rel_component(&components, is_dir)
        {
            return false;
        }

        let parent_compact: Vec<CompactName> = components[..components.len() - 1]
            .iter()
            .map(|c| os_str_to_compact_name(c))
            .collect();
        let leaf_name = os_str_to_compact_name(components.last().expect("checked non-empty"));
        if leaf_name.as_bytes().is_empty() || parent_compact.iter().any(|c| c.as_bytes().is_empty())
        {
            return false;
        }
        let size = (!is_dir && !is_symlink).then_some(meta.len());
        let modified_ft = meta.modified().ok().map(system_time_to_filetime);

        let walk_seed = {
            let mut guard = store.write();
            let Some(vol) = guard.get_mut(&root_ctx.volume_key) else {
                return false;
            };
            let mut tracker = root_ctx.tracker.lock();
            let mut seed_dirs =
                (is_dir && walk_new_dir).then(|| Vec::with_capacity(parent_compact.len() + 1));
            let Some((parent_idx, parent_id)) = ensure_compact_dir_chain(
                vol,
                &mut tracker,
                &parent_compact,
                true,
                seed_dirs.as_mut(),
            ) else {
                return false;
            };

            let (entry_id, needs_walk) = if let Some(existing_idx) =
                vol.find_child(parent_idx, leaf_name.as_bytes(), PATH_CASE_SENSITIVE)
            {
                let eid = EntryId(vol.entry(existing_idx).frn().0);
                let was_dir = vol.entry(existing_idx).is_dir();
                if is_dir {
                    let was_unwalked = tracker.take_unwalked(eid);
                    if walk_new_dir {
                        (eid, was_unwalked || !was_dir)
                    } else {
                        if was_unwalked || !was_dir {
                            tracker.mark_unwalked(eid);
                        }
                        (eid, false)
                    }
                } else {
                    tracker.take_unwalked(eid);
                    (eid, false)
                }
            } else {
                let eid = tracker.alloc_id();
                if is_dir {
                    if walk_new_dir {
                        (eid, true)
                    } else {
                        tracker.mark_unwalked(eid);
                        (eid, false)
                    }
                } else {
                    (eid, false)
                }
            };

            let leaf_folded = needs_walk.then(|| fold_key_component(leaf_name.as_bytes()));
            vol.apply_delta(VolumeDelta::Upsert(EntryRecord {
                entry_id,
                parent_id,
                name: leaf_name,
                is_dir,
                size,
                modified_ft,
                attributes: None,
            }));
            bump_mutation_gen(&self.mutation_gen);

            if let (Some(mut chain), Some(folded)) = (seed_dirs, leaf_folded) {
                chain.push(((parent_id, folded), entry_id));
                Some(chain)
            } else {
                None
            }
        };

        // 严格在释放 store.write() 之后执行新建目录磁盘递归扫描，并按 WRITE_BATCH_CHUNK 分块提交；
        // 使用局部目录映射与 ParentChildLookupCache 保证扁平大目录插入严格 O(N) 且结束即归零释放。
        if let Some(seed_chain) = walk_seed {
            let mut dir_ids: FxHashMap<(EntryId, Box<[u8]>), EntryId> =
                seed_chain.into_iter().collect();
            let mut lookup_cache = ParentChildLookupCache::new();

            walk_created_subtree(
                &root_ctx.root,
                root_ctx.canonical_root.as_deref(),
                path,
                &self.excludes,
                &self.stop,
                WRITE_BATCH_CHUNK,
                |chunk| {
                    let mut guard = store.write();
                    let Some(vol) = guard.get_mut(&root_ctx.volume_key) else {
                        return;
                    };
                    let mut tracker = root_ctx.tracker.lock();
                    for item in chunk {
                        if item.components.is_empty() {
                            continue;
                        }
                        let last_idx = item.components.len() - 1;
                        let mut parent_id = vol.root_entry_id();
                        let mut valid_chain = true;

                        for comp in &item.components[..last_idx] {
                            if comp.as_bytes().is_empty() {
                                valid_chain = false;
                                break;
                            }
                            let key = (parent_id, fold_key_component(comp.as_bytes()));
                            if let Some(&cached_id) = dir_ids.get(&key) {
                                parent_id = cached_id;
                                continue;
                            }
                            if let Some(existing_id) =
                                lookup_cache.lookup_existing(vol, parent_id, comp.as_bytes())
                            {
                                if let Some(existing_idx) = vol.head_of(Frn(existing_id.0))
                                    && !vol.entry(existing_idx).is_dir()
                                {
                                    vol.apply_delta(VolumeDelta::Upsert(EntryRecord {
                                        entry_id: existing_id,
                                        parent_id,
                                        name: comp.clone(),
                                        is_dir: true,
                                        size: None,
                                        modified_ft: None,
                                        attributes: None,
                                    }));
                                }
                                dir_ids.insert(key, existing_id);
                                parent_id = existing_id;
                            } else {
                                let new_id = tracker.alloc_id();
                                vol.apply_delta(VolumeDelta::Upsert(EntryRecord {
                                    entry_id: new_id,
                                    parent_id,
                                    name: comp.clone(),
                                    is_dir: true,
                                    size: None,
                                    modified_ft: None,
                                    attributes: None,
                                }));
                                dir_ids.insert(key, new_id);
                                lookup_cache.mark_fresh_empty(new_id);
                                parent_id = new_id;
                            }
                        }
                        if !valid_chain {
                            continue;
                        }

                        let leaf = &item.components[last_idx];
                        let entry_id = if item.is_dir {
                            let key = (parent_id, fold_key_component(leaf.as_bytes()));
                            if let Some(&cached_id) = dir_ids.get(&key) {
                                cached_id
                            } else if let Some(existing_id) =
                                lookup_cache.lookup_existing(vol, parent_id, leaf.as_bytes())
                            {
                                dir_ids.insert(key, existing_id);
                                existing_id
                            } else {
                                let new_id = tracker.alloc_id();
                                dir_ids.insert(key, new_id);
                                lookup_cache.mark_fresh_empty(new_id);
                                new_id
                            }
                        } else {
                            lookup_cache
                                .lookup_existing(vol, parent_id, leaf.as_bytes())
                                .unwrap_or_else(|| tracker.alloc_id())
                        };
                        if item.is_dir {
                            tracker.take_unwalked(entry_id);
                        }
                        vol.apply_delta(VolumeDelta::Upsert(EntryRecord {
                            entry_id,
                            parent_id,
                            name: leaf.clone(),
                            is_dir: item.is_dir,
                            size: item.size,
                            modified_ft: item.modified_ft,
                            attributes: None,
                        }));
                    }
                    bump_mutation_gen(&self.mutation_gen);
                },
            );
        }

        true
    }

    /// 针对移除事件从 [`VolumeIndex`] 按后序收集子树 ID 并按 `WRITE_BATCH_CHUNK` 分块移除。
    fn apply_remove(&self, root_idx: usize, path: &Path, store: &Arc<RwLock<IndexStore>>) -> bool {
        let root_ctx = &self.roots[root_idx];
        let Some(components) = root_ctx.strip_relative(path) else {
            return false;
        };
        if components.is_empty() {
            return false;
        }
        // 只检查父祖先目录名是否被排除，避免被移除文件自身同名时误跳。
        if self.excludes.has_excluded_rel_component(&components, false) {
            return false;
        }

        let removed_ids = {
            let guard = store.read();
            let Some(vol) = guard.get(&root_ctx.volume_key) else {
                return false;
            };
            let Some(target_idx) = resolve_rel_path(vol, &components) else {
                return false;
            };
            if target_idx == vol.root() || vol.is_synthetic(target_idx) {
                return false;
            }
            vol.collect_subtree_ids_post_order(target_idx)
        };
        if removed_ids.is_empty() {
            return false;
        }

        root_ctx.tracker.lock().remove_unwalked_ids(&removed_ids);
        for chunk in removed_ids.chunks(WRITE_BATCH_CHUNK) {
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let mut guard = store.write();
            if let Some(vol) = guard.get_mut(&root_ctx.volume_key) {
                for &entry_id in chunk {
                    vol.apply_delta(VolumeDelta::Remove { entry_id });
                }
                bump_mutation_gen(&self.mutation_gen);
            }
        }
        true
    }

    /// 向所有受管卷施加 [`VolumeDelta::SyncLost`] 并返回同步丢失汇总状态。
    fn apply_sync_lost(
        &self,
        reason: SyncLostReason,
        store: &Arc<RwLock<IndexStore>>,
    ) -> BatchApplyOutcome {
        if !self.roots.is_empty() {
            let mut guard = store.write();
            for r in &self.roots {
                guard.apply_delta(
                    &r.volume_key,
                    VolumeDelta::SyncLost {
                        reason: reason.clone(),
                    },
                );
            }
            bump_mutation_gen(&self.mutation_gen);
        }
        BatchApplyOutcome {
            mutated: !self.roots.is_empty(),
            sync_lost: true,
        }
    }
}

/// 判断事件类型是否为可按路径合并的 Create / Modify 类增量。
fn is_coalesceable_upsert(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_)
            | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Any)
    )
}

/// 单次从统一协调消息通道拉取与聚合事件的结果。
pub(crate) enum RecvOutcome {
    /// 在短聚合窗口内收集到的原始 `notify` 事件批（保证非空）。
    Events(Vec<notify::Result<Event>>),
    /// 在精确截止时间到来前未收到任何新消息。
    Timeout,
    /// 收到外部重扫请求（若发生于聚合窗口内，优先中止聚合以立即执行对账）。
    Rescan,
    /// 收到停止信号或统一消息通道已断开。
    Shutdown,
}

/// 从统一消息通道 `msg_rx` 阻塞等待事件或控制指令，并在收到首条 `Watch` 事件后按 [`COALESCE_WINDOW`] 短窗口聚合。
///
/// 参数：`msg_rx` 为统一 [`crate::CoordinatorMsg`] 接收端；`stop` 为协作者停止标志；
/// `next_deadline` 为最近精确维护截止时间（`None` 时调用 `recv()` 零轮询阻塞）。
/// 返回：聚合后的 [`RecvOutcome`]。
pub(crate) fn recv_coalesced_events(
    msg_rx: &mpsc::Receiver<crate::CoordinatorMsg>,
    stop: &AtomicBool,
    next_deadline: Option<Duration>,
) -> RecvOutcome {
    if stop.load(Ordering::Acquire) {
        return RecvOutcome::Shutdown;
    }

    let first_msg = match next_deadline {
        Some(wait) => match msg_rx.recv_timeout(wait) {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) => return RecvOutcome::Timeout,
            Err(RecvTimeoutError::Disconnected) => return RecvOutcome::Shutdown,
        },
        None => match msg_rx.recv() {
            Ok(msg) => msg,
            Err(_) => return RecvOutcome::Shutdown,
        },
    };
    let first = match first_msg {
        crate::CoordinatorMsg::Watch(ev) => ev,
        crate::CoordinatorMsg::Rescan => return RecvOutcome::Rescan,
        crate::CoordinatorMsg::Shutdown => return RecvOutcome::Shutdown,
    };

    let mut batch = vec![first];
    let window_end = Instant::now() + COALESCE_WINDOW;
    while batch.len() <= MAX_BUFFERED_RAW_EVENTS {
        if stop.load(Ordering::Acquire) {
            return RecvOutcome::Shutdown;
        }
        let Some(remaining) = window_end.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        match msg_rx.recv_timeout(remaining) {
            Ok(crate::CoordinatorMsg::Watch(ev)) => batch.push(ev),
            Ok(crate::CoordinatorMsg::Rescan) => return RecvOutcome::Rescan,
            Ok(crate::CoordinatorMsg::Shutdown) => return RecvOutcome::Shutdown,
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    RecvOutcome::Events(batch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id_map::ROOT_ENTRY_ID;
    use notify::event::{CreateKind, DataChange, RemoveKind};
    use tempfile::TempDir;

    /// 单卷监听测试夹具，封装共享索引容器、追踪器与事件翻译器。
    ///
    /// 仅限 `watcher::tests` 模块内复用。
    struct TestTranslatorFixture {
        /// 共享多卷索引容器。
        store: Arc<RwLock<IndexStore>>,
        /// 测试卷标识。
        vol_key: VolumeKey,
        /// 测试卷合成 ID 与未扫描目录追踪器。
        tracker: Arc<Mutex<VolumeTracker>>,
        /// 测试卷单调变更代数计数器。
        mutation_gen: Arc<AtomicU64>,
        /// 待测增量事件翻译器。
        translator: EventTranslator,
    }

    /// 构造包含单卷空索引的测试夹具。
    fn make_test_translator(root: &Path, key_byte: u8) -> TestTranslatorFixture {
        let vol_key = VolumeKey::from_bytes([key_byte; 16]);
        let mut vol = VolumeIndex::with_root(ROOT_ENTRY_ID);
        vol.set_mount_prefix(format!("{}\\", root.display()));
        vol.finish_bootstrap(None);
        let mut store_inner = IndexStore::new();
        store_inner.insert_volume(vol_key, vol);
        let store = Arc::new(RwLock::new(store_inner));

        let tracker = Arc::new(Mutex::new(VolumeTracker::new(ROOT_ENTRY_ID)));
        let mutation_gen = Arc::new(AtomicU64::new(0));
        let watched = WatchedRoot {
            volume_key: vol_key,
            root: root.to_path_buf(),
            canonical_root: fs::canonicalize(root).ok(),
            tracker: Arc::clone(&tracker),
        };
        let translator = EventTranslator::new(
            vec![watched],
            ExcludeMatcher::default(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&mutation_gen),
        );
        TestTranslatorFixture {
            store,
            vol_key,
            tracker,
            mutation_gen,
            translator,
        }
    }

    #[test]
    fn process_batch_upgrades_modify_followed_by_create_to_walk_new_directory() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let new_dir = root.join("fresh_dir");
        let child_file = new_dir.join("inside.txt");
        fs::create_dir_all(&new_dir).unwrap();
        fs::write(&child_file, b"hello").unwrap();

        let TestTranslatorFixture {
            store,
            vol_key,
            mut translator,
            ..
        } = make_test_translator(&root, 1);

        let batch = vec![
            Ok(Event {
                kind: EventKind::Modify(ModifyKind::Data(DataChange::Any)),
                paths: vec![new_dir.clone()],
                attrs: Default::default(),
            }),
            Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![new_dir],
                attrs: Default::default(),
            }),
        ];

        let outcome = translator.process_batch(batch, &store);
        assert!(outcome.mutated);
        assert!(!outcome.sync_lost);

        let guard = store.read();
        let vol = guard.get(&vol_key).unwrap();
        let dir_idx = vol
            .find_child(vol.root(), b"fresh_dir", PATH_CASE_SENSITIVE)
            .expect("must index newly created dir");
        assert!(
            vol.find_child(dir_idx, b"inside.txt", PATH_CASE_SENSITIVE)
                .is_some(),
            "upgrading Modify->Create must walk newly created directory children"
        );
        assert!(!vol.has_orphans());
    }

    #[test]
    fn out_of_order_child_or_modify_before_dir_create_still_walks_subtree_once() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let new_dir = root.join("ooo_dir");
        let nested_dir = new_dir.join("sub");
        let child_a = new_dir.join("child_a.txt");
        let child_b = new_dir.join("child_b.txt");
        let deep = nested_dir.join("deep.txt");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(&child_a, b"a").unwrap();
        fs::write(&child_b, b"b").unwrap();
        fs::write(&deep, b"deep").unwrap();

        let TestTranslatorFixture {
            store,
            vol_key,
            tracker,
            mutation_gen,
            mut translator,
        } = make_test_translator(&root, 2);

        // 批次 1：子文件 Create 先于父目录到达，隐式在 VolumeIndex 创建 ooo_dir 并记入 unwalked_dirs。
        let out1 = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::File),
                paths: vec![child_a],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(out1.mutated);
        let ooo_dir_id = {
            let guard = store.read();
            let vol = guard.get(&vol_key).unwrap();
            let dir_idx = vol
                .find_child(vol.root(), b"ooo_dir", PATH_CASE_SENSITIVE)
                .unwrap();
            EntryId(vol.entry(dir_idx).frn().0)
        };
        assert!(
            tracker.lock().is_unwalked(ooo_dir_id),
            "implicitly created ancestor dir must be tracked in unwalked_dirs"
        );

        // 批次 2：随后父目录 Create 到达，必须补扫整个子树发现 child_b 与 sub/deep.txt 且不重复 child_a。
        let out2 = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![new_dir.clone()],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(out2.mutated);
        assert!(
            !tracker.lock().is_unwalked(ooo_dir_id),
            "walked dir must be cleared from unwalked_dirs"
        );
        {
            let guard = store.read();
            let vol = guard.get(&vol_key).unwrap();
            let dir_idx = vol
                .find_child(vol.root(), b"ooo_dir", PATH_CASE_SENSITIVE)
                .unwrap();
            let sub_idx = vol
                .find_child(dir_idx, b"sub", PATH_CASE_SENSITIVE)
                .expect("delayed dir Create must discover nested sub dir");
            assert!(
                vol.find_child(dir_idx, b"child_a.txt", PATH_CASE_SENSITIVE)
                    .is_some()
            );
            assert!(
                vol.find_child(dir_idx, b"child_b.txt", PATH_CASE_SENSITIVE)
                    .is_some(),
                "delayed dir Create must discover sibling child_b.txt"
            );
            assert!(
                vol.find_child(sub_idx, b"deep.txt", PATH_CASE_SENSITIVE)
                    .is_some(),
                "delayed dir Create must discover nested sub/deep.txt"
            );
            assert_eq!(vol.entry_count(), 5);
            assert!(!vol.has_orphans());
        }

        // 批次 3：再次收到同一目录的 Create 时，已不在 unwalked_dirs 中，仅刷新目录自身，不再重复补扫子树。
        let gen_before = mutation_gen.load(Ordering::Acquire);
        let out3 = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![new_dir],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(out3.mutated);
        assert_eq!(
            mutation_gen.load(Ordering::Acquire) - gen_before,
            1,
            "already-walked dir must not redundantly re-walk subtree"
        );
        assert_eq!(store.read().get(&vol_key).unwrap().entry_count(), 5);
    }

    #[test]
    fn clear_pending_rename_discards_stale_from_before_rescan() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let file = root.join("keep.txt");
        fs::write(&file, b"keep").unwrap();

        let TestTranslatorFixture {
            store,
            vol_key,
            mut translator,
            ..
        } = make_test_translator(&root, 3);
        let create_out = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::File),
                paths: vec![file.clone()],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(create_out.mutated);

        let from_out = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Modify(ModifyKind::Name(RenameMode::From)),
                paths: vec![file],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(!from_out.mutated);
        assert!(translator.next_deadline().is_some());

        translator.clear_pending_rename();
        assert!(translator.next_deadline().is_none());
        let flush_out = translator.flush_expired_rename(&store);
        assert!(
            !flush_out.mutated,
            "cleared pending rename must emit no Remove"
        );
        assert!(
            store
                .read()
                .get(&vol_key)
                .unwrap()
                .find_child(
                    store.read().get(&vol_key).unwrap().root(),
                    b"keep.txt",
                    PATH_CASE_SENSITIVE
                )
                .is_some(),
            "keep.txt must remain indexed after cleared pending rename"
        );
    }

    #[test]
    fn coalesced_batch_create_rename_remove_maintains_causal_visibility_without_orphans() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let dir_a = root.join("dir_a");
        let nested = dir_a.join("sub");
        let leaf = nested.join("leaf.txt");
        fs::create_dir_all(&nested).unwrap();
        fs::write(&leaf, b"payload").unwrap();
        let dir_b = root.join("dir_b");

        let TestTranslatorFixture {
            store,
            vol_key,
            mut translator,
            ..
        } = make_test_translator(&root, 4);

        let batch = vec![
            Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![dir_a.clone()],
                attrs: Default::default(),
            }),
            Ok(Event {
                kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                paths: vec![dir_a, dir_b.clone()],
                attrs: Default::default(),
            }),
            Ok(Event {
                kind: EventKind::Remove(RemoveKind::Folder),
                paths: vec![dir_b],
                attrs: Default::default(),
            }),
        ];

        let outcome = translator.process_batch(batch, &store);
        assert!(outcome.mutated);
        assert!(!outcome.sync_lost);

        let guard = store.read();
        let vol = guard.get(&vol_key).unwrap();
        assert_eq!(vol.find_child(vol.root(), b"dir_a", false), None);
        assert_eq!(vol.find_child(vol.root(), b"dir_b", false), None);
        assert_eq!(
            vol.entry_count(),
            0,
            "all created/renamed entries must be cleanly removed"
        );
        assert!(!vol.has_orphans(), "must leave zero orphan entries");
    }

    #[test]
    fn rename_overwrite_cleans_target_subtree_and_rejects_cyclic_self_descendant_rename() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let src = root.join("src");
        let src_file = src.join("keep.txt");
        let dst = root.join("dst");
        let dst_nested = dst.join("old_sub");
        let dst_file = dst_nested.join("stale.txt");
        fs::create_dir_all(&src).unwrap();
        fs::write(&src_file, b"keep").unwrap();
        fs::create_dir_all(&dst_nested).unwrap();
        fs::write(&dst_file, b"stale").unwrap();

        let TestTranslatorFixture {
            store,
            vol_key,
            mut translator,
            ..
        } = make_test_translator(&root, 5);

        // 先建立 src 与 dst 两棵子树。
        let init_out = translator.process_batch(
            vec![
                Ok(Event {
                    kind: EventKind::Create(CreateKind::Folder),
                    paths: vec![src.clone()],
                    attrs: Default::default(),
                }),
                Ok(Event {
                    kind: EventKind::Create(CreateKind::Folder),
                    paths: vec![dst.clone()],
                    attrs: Default::default(),
                }),
            ],
            &store,
        );
        assert!(init_out.mutated);

        // 1. 尝试将 src 移动到自身后代（含尚未存在的新中间目录），必须被拒绝且不留幽灵目录或环。
        let cyclic_out = translator.process_batch(
            vec![
                Ok(Event {
                    kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                    paths: vec![src.clone(), src.join("phantom").join("src")],
                    attrs: Default::default(),
                }),
                Ok(Event {
                    kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                    paths: vec![src.clone(), src.join("self_child")],
                    attrs: Default::default(),
                }),
            ],
            &store,
        );
        assert!(!cyclic_out.mutated);
        {
            let guard = store.read();
            let vol = guard.get(&vol_key).unwrap();
            let src_idx = vol
                .find_child(vol.root(), b"src", PATH_CASE_SENSITIVE)
                .unwrap();
            assert_eq!(
                vol.find_child(src_idx, b"phantom", PATH_CASE_SENSITIVE),
                None
            );
            assert!(!vol.has_parent_cycle());
            assert!(!vol.has_orphans());
        }

        // 2. 将 src 重命名覆盖已有目录 dst：dst 及其子孙（old_sub/stale.txt）按后序清理且无孤儿，src/keep.txt 迁移至 dst/keep.txt。
        let overwrite_out = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                paths: vec![src, dst],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(overwrite_out.mutated);
        {
            let guard = store.read();
            let vol = guard.get(&vol_key).unwrap();
            assert_eq!(
                vol.find_child(vol.root(), b"src", PATH_CASE_SENSITIVE),
                None
            );
            let dst_idx = vol
                .find_child(vol.root(), b"dst", PATH_CASE_SENSITIVE)
                .expect("dst must now hold moved src");
            assert!(
                vol.find_child(dst_idx, b"keep.txt", PATH_CASE_SENSITIVE)
                    .is_some(),
                "moved subtree child must follow renamed directory"
            );
            assert_eq!(
                vol.find_child(dst_idx, b"old_sub", PATH_CASE_SENSITIVE),
                None,
                "overwritten target subtree must be removed"
            );
            assert_eq!(
                vol.entry_count(),
                2,
                "only dst and dst/keep.txt should remain"
            );
            assert!(!vol.has_orphans());
            assert!(!vol.has_parent_cycle());
        }
    }

    #[test]
    fn rename_descendant_onto_ancestor_is_rejected_and_preserves_subtree() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let dir_a = root.join("a");
        let dir_b = dir_a.join("b");
        let leaf = dir_b.join("leaf.txt");
        let sibling = dir_a.join("sibling.txt");
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(&leaf, b"leaf").unwrap();
        fs::write(&sibling, b"sib").unwrap();

        let TestTranslatorFixture {
            store,
            vol_key,
            mut translator,
            ..
        } = make_test_translator(&root, 6);

        let init_out = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![dir_a.clone()],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(init_out.mutated);

        // 尝试将直接子目录 a/b 或更深后代 a/b/leaf.txt 重命名覆盖祖先 a，必须全部安全拒绝。
        let out = translator.process_batch(
            vec![
                Ok(Event {
                    kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                    paths: vec![dir_b, dir_a.clone()],
                    attrs: Default::default(),
                }),
                Ok(Event {
                    kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                    paths: vec![leaf, dir_a],
                    attrs: Default::default(),
                }),
            ],
            &store,
        );
        assert!(
            !out.mutated,
            "renaming descendant onto ancestor must be rejected without mutating index"
        );

        let guard = store.read();
        let vol = guard.get(&vol_key).unwrap();
        let a_idx = vol
            .find_child(vol.root(), b"a", PATH_CASE_SENSITIVE)
            .expect("ancestor directory a must remain intact");
        assert!(vol.entry(a_idx).is_dir());
        assert!(
            vol.find_child(a_idx, b"sibling.txt", PATH_CASE_SENSITIVE)
                .is_some(),
            "a/sibling.txt must remain intact"
        );
        let b_idx = vol
            .find_child(a_idx, b"b", PATH_CASE_SENSITIVE)
            .expect("descendant directory a/b must remain intact");
        assert!(vol.entry(b_idx).is_dir());
        assert!(
            vol.find_child(b_idx, b"leaf.txt", PATH_CASE_SENSITIVE)
                .is_some(),
            "a/b/leaf.txt must remain intact"
        );
        assert_eq!(vol.entry_count(), 4);
        assert!(!vol.has_orphans());
        assert!(!vol.has_parent_cycle());
    }

    #[test]
    fn walk_created_subtree_ingests_flat_directory_linearly_without_duplicates_or_orphans() {
        const FILE_COUNT: usize = 2500;

        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let fresh_flat = root.join("fresh_flat");
        let ooo_flat = root.join("ooo_flat");
        fs::create_dir_all(&fresh_flat).unwrap();
        fs::create_dir_all(&ooo_flat).unwrap();
        for i in 0..FILE_COUNT {
            fs::write(fresh_flat.join(format!("f_{i:04}.txt")), b"x").unwrap();
            fs::write(ooo_flat.join(format!("g_{i:04}.txt")), b"y").unwrap();
        }

        let TestTranslatorFixture {
            store,
            vol_key,
            tracker,
            mut translator,
            ..
        } = make_test_translator(&root, 7);

        // 1. 全新扁平大目录（2,500 文件）：空目录快路径 O(N) 写入，无重复、无孤儿。
        let out_fresh = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![fresh_flat],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(out_fresh.mutated);

        // 2. 乱序子文件先到后目录 Create 到达（含 1 个既有子项 + 2,499 个新文件）：
        //    既有子项保持原 EntryId 不重复，全量条目 O(N) 补齐。
        let out_pre = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::File),
                paths: vec![ooo_flat.join("g_0000.txt")],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(out_pre.mutated);
        let (ooo_dir_id, orig_g0_id) = {
            let guard = store.read();
            let vol = guard.get(&vol_key).unwrap();
            let dir_idx = vol
                .find_child(vol.root(), b"ooo_flat", PATH_CASE_SENSITIVE)
                .unwrap();
            let g0_idx = vol
                .find_child(dir_idx, b"g_0000.txt", PATH_CASE_SENSITIVE)
                .unwrap();
            (
                EntryId(vol.entry(dir_idx).frn().0),
                EntryId(vol.entry(g0_idx).frn().0),
            )
        };
        assert!(tracker.lock().is_unwalked(ooo_dir_id));

        let out_ooo = translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![ooo_flat],
                attrs: Default::default(),
            })],
            &store,
        );
        assert!(out_ooo.mutated);
        assert!(!tracker.lock().is_unwalked(ooo_dir_id));

        let guard = store.read();
        let vol = guard.get(&vol_key).unwrap();
        let fresh_idx = vol
            .find_child(vol.root(), b"fresh_flat", PATH_CASE_SENSITIVE)
            .unwrap();
        let ooo_idx = vol
            .find_child(vol.root(), b"ooo_flat", PATH_CASE_SENSITIVE)
            .unwrap();
        assert!(
            vol.find_child(fresh_idx, b"f_2499.txt", PATH_CASE_SENSITIVE)
                .is_some()
        );
        let g0_idx = vol
            .find_child(ooo_idx, b"g_0000.txt", PATH_CASE_SENSITIVE)
            .unwrap();
        assert_eq!(
            EntryId(vol.entry(g0_idx).frn().0),
            orig_g0_id,
            "pre-existing out-of-order child must keep stable EntryId without duplication"
        );
        assert!(
            vol.find_child(ooo_idx, b"g_2499.txt", PATH_CASE_SENSITIVE)
                .is_some()
        );
        assert_eq!(
            vol.entry_count(),
            (2 * (FILE_COUNT + 1)) as u64,
            "expected exactly 2 dirs + 5,000 files with zero duplicates"
        );
        assert!(!vol.has_orphans());
    }
}
