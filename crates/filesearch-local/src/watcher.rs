//! 基于 `notify` 的跨平台增量文件系统监听与事件合并器。
//!
//! 职责：
//! - 使用 `notify::recommended_watcher` 对每个存在的根目录开启递归监听；
//! - 短窗口事件合并（含 Windows `RenameMode::From` + `RenameMode::To` 配对与突发写入去重）；
//! - 将 Create / Modify / Rename / Remove 翻译为平台无关 [`VolumeDelta`]；
//! - 遇到队列溢出或内核重扫标志（`Event::need_rescan()`）时发出 [`VolumeDelta::SyncLost`]。

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use filesearch_core::{EntryRecord, SourceError, SyncLostReason, VolumeDelta, VolumeKey};
use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use tracing::{debug, warn};

use crate::id_map::{IdMap, os_str_to_compact_name};
use crate::walker::{
    ExcludeMatcher, strip_relative_components, system_time_to_filetime, walk_created_subtree,
};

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
#[derive(Clone)]
pub(crate) struct WatchedRoot {
    /// 用户配置/规范化后的监控根路径。
    pub root: PathBuf,
    /// `fs::canonicalize` 后的真实物理路径（用于 macOS `/var` -> `/private/var` 等平台路径匹配兜底）。
    pub canonical_root: Option<PathBuf>,
    /// 该根目录在 `IndexStore` 中对应的卷标识。
    pub volume_key: VolumeKey,
    /// 该根目录专用的合成 ID 双向映射。
    pub id_map: Arc<Mutex<IdMap>>,
}

impl WatchedRoot {
    /// 将事件绝对路径剥离根目录前缀并返回相对路径组件。
    fn strip_relative<'a>(&self, path: &'a Path) -> Option<Vec<&'a OsStr>> {
        strip_relative_components(&self.root, self.canonical_root.as_deref(), path)
    }
}

/// 待配对的重命名源路径状态（覆盖 Windows `From` + `To` 拆分事件）。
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

/// 翻译后的单条增量动作（附带目标卷键）。
#[derive(Debug)]
pub(crate) struct RoutedDelta {
    /// 目标卷标识。
    pub volume_key: VolumeKey,
    /// 平台无关增量事件。
    pub delta: VolumeDelta,
}

/// 将 `notify` 原始事件流按短时间窗口合并并翻译为 [`VolumeDelta`] 的有状态转换器。
pub(crate) struct EventTranslator {
    /// 受监控根目录列表。
    roots: Vec<WatchedRoot>,
    /// 排除目录名匹配器。
    excludes: ExcludeMatcher,
    /// 协作中止标志（用于快速中断新建目录递归补全）。
    stop: Arc<AtomicBool>,
    /// 尚未配对的 `RenameMode::From` 源端缓存。
    pending_from: Option<PendingRenameFrom>,
}

impl EventTranslator {
    /// 构造基于多根目录上下文的增量事件翻译器。
    pub(crate) fn new(
        roots: Vec<WatchedRoot>,
        excludes: ExcludeMatcher,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            roots,
            excludes,
            stop,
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

    /// 如果 `pending_from` 已超过配对窗口则将其冲刷为 `VolumeDelta::Remove`。
    pub(crate) fn flush_expired_rename(&mut self, out: &mut Vec<RoutedDelta>) {
        let expired = self
            .pending_from
            .as_ref()
            .is_some_and(|p| p.received_at.elapsed() >= RENAME_PAIR_TIMEOUT);
        if expired && let Some(pending) = self.pending_from.take() {
            self.emit_remove(pending.root_idx, &pending.path, out);
        }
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

    /// 处理一批已从 `notify` 通道收集的原始结果并追加翻译后的 [`RoutedDelta`]。
    pub(crate) fn process_batch(
        &mut self,
        raw_events: Vec<notify::Result<Event>>,
        out: &mut Vec<RoutedDelta>,
    ) {
        if raw_events.len() > MAX_BUFFERED_RAW_EVENTS {
            self.pending_from = None;
            self.emit_sync_lost(SyncLostReason::EventOverflow, out);
            return;
        }

        // 在保留因果顺序的前提下合并连续重复的同路径 Create/Modify 事件。
        let mut coalesced: Vec<Event> = Vec::with_capacity(raw_events.len());
        for item in raw_events {
            match item {
                Ok(ev) => {
                    if ev.need_rescan() {
                        self.pending_from = None;
                        self.emit_sync_lost(SyncLostReason::EventOverflow, out);
                        return;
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
                    self.emit_sync_lost(SyncLostReason::Other(err.to_string()), out);
                    return;
                }
            }
        }

        for ev in coalesced {
            self.process_single_event(ev, out);
        }
    }

    /// 翻译单个 `notify::Event`。
    fn process_single_event(&mut self, ev: Event, out: &mut Vec<RoutedDelta>) {
        match ev.kind {
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                if ev.paths.len() >= 2 {
                    self.flush_pending_from_as_remove(out);
                    self.handle_rename_pair(&ev.paths[0], &ev.paths[1], out);
                }
            }
            EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                self.flush_pending_from_as_remove(out);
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
                    return;
                };
                if let Some(pending) = self.pending_from.take() {
                    let tracker_ok = match (pending.tracker, to_tracker) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    };
                    if tracker_ok {
                        self.handle_rename_pair(&pending.path, &to_path, out);
                        return;
                    }
                    self.emit_remove(pending.root_idx, &pending.path, out);
                }
                if let Some(root_idx) = self.locate_root(&to_path) {
                    self.emit_upsert(root_idx, &to_path, true, out);
                }
            }
            EventKind::Modify(ModifyKind::Name(_)) => {
                self.flush_pending_from_as_remove(out);
                for path in ev.paths {
                    let Some(root_idx) = self.locate_root(&path) else {
                        continue;
                    };
                    if fs::symlink_metadata(&path).is_ok() {
                        self.emit_upsert(root_idx, &path, true, out);
                    } else {
                        self.emit_remove(root_idx, &path, out);
                    }
                }
            }
            EventKind::Create(_) => {
                self.flush_pending_from_as_remove(out);
                for path in ev.paths {
                    if let Some(root_idx) = self.locate_root(&path) {
                        self.emit_upsert(root_idx, &path, true, out);
                    }
                }
            }
            EventKind::Modify(_) => {
                // 不主动冲刷 pending_from：Windows 重命名期间偶发夹带原路径或父目录的 Modify 事件。
                for path in ev.paths {
                    if let Some(root_idx) = self.locate_root(&path) {
                        self.emit_upsert(root_idx, &path, false, out);
                    }
                }
            }
            EventKind::Remove(_) => {
                self.flush_pending_from_as_remove(out);
                for path in ev.paths {
                    if let Some(root_idx) = self.locate_root(&path) {
                        self.emit_remove(root_idx, &path, out);
                    }
                }
            }
            EventKind::Access(_) | EventKind::Any | EventKind::Other => {}
        }
    }

    /// 将尚在缓存中的 `pending_from` 冲刷为移除事件。
    fn flush_pending_from_as_remove(&mut self, out: &mut Vec<RoutedDelta>) {
        if let Some(pending) = self.pending_from.take() {
            self.emit_remove(pending.root_idx, &pending.path, out);
        }
    }

    /// 处理已配对的跨路径或同目录重命名/移动。
    fn handle_rename_pair(&self, from: &Path, to: &Path, out: &mut Vec<RoutedDelta>) {
        let from_root = self.locate_root(from);
        let to_root = self.locate_root(to);

        match (from_root, to_root) {
            (Some(ri_from), Some(ri_to)) if ri_from == ri_to => {
                let root_ctx = &self.roots[ri_from];
                let Some(old_comps) = root_ctx.strip_relative(from) else {
                    return;
                };
                let Some(new_comps) = root_ctx.strip_relative(to) else {
                    return;
                };
                if old_comps.is_empty() || new_comps.is_empty() {
                    return;
                }

                let meta_opt = fs::symlink_metadata(to).ok();
                let target_is_dir = meta_opt.as_ref().is_some_and(|m| m.file_type().is_dir());

                // 若目标路径命中排除规则（例如把文件夹重命名为 node_modules 或移入 .git），从索引移除原子树。
                if self
                    .excludes
                    .has_excluded_rel_component(&new_comps, target_is_dir)
                {
                    self.emit_remove(ri_from, from, out);
                    return;
                }

                let old_id_opt = root_ctx.id_map.lock().get_rel(&old_comps);
                if let Some(old_id) = old_id_opt {
                    let parent_comps = &new_comps[..new_comps.len() - 1];
                    let new_leaf = *new_comps.last().expect("checked non-empty");
                    let new_compact = os_str_to_compact_name(new_leaf);

                    let (new_parent_id, new_ancestors, overwritten) = {
                        let mut guard = root_ctx.id_map.lock();
                        let Some(ensured) = guard.ensure_rel_path(parent_comps) else {
                            return;
                        };
                        let Some(overwritten) =
                            guard.rename(old_id, ensured.entry_id, new_compact.as_bytes())
                        else {
                            return;
                        };
                        (ensured.entry_id, ensured.new_ancestors, overwritten)
                    };

                    for (anc_parent, anc_id, anc_name) in new_ancestors {
                        out.push(RoutedDelta {
                            volume_key: root_ctx.volume_key,
                            delta: VolumeDelta::Upsert(EntryRecord {
                                entry_id: anc_id,
                                parent_id: anc_parent,
                                name: anc_name,
                                is_dir: true,
                                size: None,
                                modified_ft: None,
                                attributes: None,
                            }),
                        });
                    }
                    for ov_id in overwritten {
                        out.push(RoutedDelta {
                            volume_key: root_ctx.volume_key,
                            delta: VolumeDelta::Remove { entry_id: ov_id },
                        });
                    }
                    out.push(RoutedDelta {
                        volume_key: root_ctx.volume_key,
                        delta: VolumeDelta::Rename {
                            entry_id: old_id,
                            new_parent_id,
                            new_name: new_compact,
                        },
                    });
                } else {
                    // 原路径未入库（例如从排除目录外移入），按新建处理并在目录时递归补扫。
                    self.emit_upsert(ri_to, to, true, out);
                }
            }
            (Some(ri_from), Some(ri_to)) => {
                self.emit_remove(ri_from, from, out);
                self.emit_upsert(ri_to, to, true, out);
            }
            (Some(ri_from), None) => {
                self.emit_remove(ri_from, from, out);
            }
            (None, Some(ri_to)) => {
                self.emit_upsert(ri_to, to, true, out);
            }
            (None, None) => {}
        }
    }

    /// 针对新建或修改事件向指定卷生成 `VolumeDelta::Upsert`；新目录在 `walk_new_dir == true` 时顺带补全子项。
    fn emit_upsert(
        &self,
        root_idx: usize,
        path: &Path,
        walk_new_dir: bool,
        out: &mut Vec<RoutedDelta>,
    ) {
        let root_ctx = &self.roots[root_idx];
        let Some(components) = root_ctx.strip_relative(path) else {
            return;
        };
        if components.is_empty() {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            // 文件可能已被迅速删除或重命名，忽略以避免写入幻影条目。
            return;
        };
        let is_symlink = meta.file_type().is_symlink();
        let is_dir = meta.file_type().is_dir() && !is_symlink;
        if self
            .excludes
            .has_excluded_rel_component(&components, is_dir)
        {
            return;
        }

        let (ensured, needs_walk) = {
            let mut guard = root_ctx.id_map.lock();
            let Some(ensured) = guard.ensure_rel_path(&components) else {
                return;
            };
            // 仅凭 `was_new` 会在子事件或 Modify 先到达时漏扫目录子项；改以 `children_walked`
            // 追踪该目录是否已完成完整子树扫描。
            let needs_walk = is_dir && walk_new_dir && !guard.is_children_walked(ensured.entry_id);
            if needs_walk {
                guard.mark_children_walked(ensured.entry_id);
            }
            (ensured, needs_walk)
        };

        for (anc_parent, anc_id, anc_name) in ensured.new_ancestors {
            out.push(RoutedDelta {
                volume_key: root_ctx.volume_key,
                delta: VolumeDelta::Upsert(EntryRecord {
                    entry_id: anc_id,
                    parent_id: anc_parent,
                    name: anc_name,
                    is_dir: true,
                    size: None,
                    modified_ft: None,
                    attributes: None,
                }),
            });
        }

        let size = if !is_dir && !is_symlink {
            Some(meta.len())
        } else {
            None
        };
        let modified_ft = meta.modified().ok().map(system_time_to_filetime);
        let leaf_name = os_str_to_compact_name(components.last().expect("checked non-empty"));
        out.push(RoutedDelta {
            volume_key: root_ctx.volume_key,
            delta: VolumeDelta::Upsert(EntryRecord {
                entry_id: ensured.entry_id,
                parent_id: ensured.parent_id,
                name: leaf_name,
                is_dir,
                size,
                modified_ft,
                attributes: None,
            }),
        });

        if needs_walk {
            let children = walk_created_subtree(
                &root_ctx.root,
                root_ctx.canonical_root.as_deref(),
                path,
                &self.excludes,
                &root_ctx.id_map,
                &self.stop,
            );
            for rec in children {
                out.push(RoutedDelta {
                    volume_key: root_ctx.volume_key,
                    delta: VolumeDelta::Upsert(rec),
                });
            }
        }
    }

    /// 针对移除事件从 `IdMap` 级联移除子树并为每个条目发出 `VolumeDelta::Remove`。
    fn emit_remove(&self, root_idx: usize, path: &Path, out: &mut Vec<RoutedDelta>) {
        let root_ctx = &self.roots[root_idx];
        let Some(components) = root_ctx.strip_relative(path) else {
            return;
        };
        if components.is_empty() {
            return;
        }
        // 只检查父祖先目录名是否被排除，避免被移除文件自身同名时误跳。
        if self.excludes.has_excluded_rel_component(&components, false) {
            return;
        }
        let removed_ids = root_ctx.id_map.lock().remove_rel(&components);
        for eid in removed_ids {
            out.push(RoutedDelta {
                volume_key: root_ctx.volume_key,
                delta: VolumeDelta::Remove { entry_id: eid },
            });
        }
    }

    /// 向所有受管卷广播 [`VolumeDelta::SyncLost`]。
    fn emit_sync_lost(&self, reason: SyncLostReason, out: &mut Vec<RoutedDelta>) {
        for r in &self.roots {
            out.push(RoutedDelta {
                volume_key: r.volume_key,
                delta: VolumeDelta::SyncLost {
                    reason: reason.clone(),
                },
            });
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
    use notify::event::{CreateKind, DataChange};
    use tempfile::TempDir;

    #[test]
    fn process_batch_upgrades_modify_followed_by_create_to_walk_new_directory() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let new_dir = root.join("fresh_dir");
        let child_file = new_dir.join("inside.txt");
        fs::create_dir_all(&new_dir).unwrap();
        fs::write(&child_file, b"hello").unwrap();

        let id_map = Arc::new(Mutex::new(IdMap::new(ROOT_ENTRY_ID)));
        let watched = WatchedRoot {
            volume_key: VolumeKey::from_bytes([1u8; 16]),
            root: root.clone(),
            canonical_root: fs::canonicalize(&root).ok(),
            id_map,
        };
        let mut translator = EventTranslator::new(
            vec![watched],
            ExcludeMatcher::default(),
            Arc::new(AtomicBool::new(false)),
        );

        let batch = vec![
            Ok(Event {
                kind: EventKind::Modify(ModifyKind::Data(DataChange::Any)),
                paths: vec![new_dir.clone()],
                attrs: Default::default(),
            }),
            Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![new_dir.clone()],
                attrs: Default::default(),
            }),
        ];

        let mut out = Vec::new();
        translator.process_batch(batch, &mut out);

        let names: Vec<String> = out
            .iter()
            .filter_map(|r| match &r.delta {
                VolumeDelta::Upsert(rec) => {
                    Some(String::from_utf8_lossy(rec.name.as_bytes()).into_owned())
                }
                _ => None,
            })
            .collect();
        assert!(
            names.iter().any(|n| n == "fresh_dir"),
            "must emit upsert for newly created dir, got {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "inside.txt"),
            "upgrading Modify->Create must walk newly created directory children, got {names:?}"
        );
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

        let id_map = Arc::new(Mutex::new(IdMap::new(ROOT_ENTRY_ID)));
        let watched = WatchedRoot {
            volume_key: VolumeKey::from_bytes([2u8; 16]),
            root: root.clone(),
            canonical_root: fs::canonicalize(&root).ok(),
            id_map,
        };
        let mut translator = EventTranslator::new(
            vec![watched],
            ExcludeMatcher::default(),
            Arc::new(AtomicBool::new(false)),
        );

        // 批次 1：子文件 Create 先于父目录到达，隐式在 IdMap 中创建 ooo_dir（children_walked == false）。
        let mut out1 = Vec::new();
        translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::File),
                paths: vec![child_a.clone()],
                attrs: Default::default(),
            })],
            &mut out1,
        );

        // 批次 2：随后父目录 Create（或 RenameMode::To）到达，必须仍补扫整个子树找到 child_b 与 sub/deep.txt。
        let mut out2 = Vec::new();
        translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![new_dir.clone()],
                attrs: Default::default(),
            })],
            &mut out2,
        );
        let names2: Vec<String> = out2
            .iter()
            .filter_map(|r| match &r.delta {
                VolumeDelta::Upsert(rec) => {
                    Some(String::from_utf8_lossy(rec.name.as_bytes()).into_owned())
                }
                _ => None,
            })
            .collect();
        assert!(
            names2.iter().any(|n| n == "child_b.txt"),
            "delayed dir Create must discover sibling child_b.txt, got {names2:?}"
        );
        assert!(
            names2.iter().any(|n| n == "deep.txt"),
            "delayed dir Create must discover nested sub/deep.txt, got {names2:?}"
        );

        // 批次 3：再次收到同一目录的 Create 时，因 children_walked 已为 true，不再重复递归补扫。
        let mut out3 = Vec::new();
        translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Create(CreateKind::Folder),
                paths: vec![new_dir],
                attrs: Default::default(),
            })],
            &mut out3,
        );
        assert_eq!(
            out3.len(),
            1,
            "already-walked dir must not redundantly re-walk subtree"
        );
    }

    #[test]
    fn clear_pending_rename_discards_stale_from_before_rescan() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let file = root.join("keep.txt");
        fs::write(&file, b"keep").unwrap();

        let id_map = Arc::new(Mutex::new(IdMap::new(ROOT_ENTRY_ID)));
        id_map
            .lock()
            .get_or_insert_child(ROOT_ENTRY_ID, b"keep.txt");
        let watched = WatchedRoot {
            volume_key: VolumeKey::from_bytes([3u8; 16]),
            root: root.clone(),
            canonical_root: fs::canonicalize(&root).ok(),
            id_map,
        };
        let mut translator = EventTranslator::new(
            vec![watched],
            ExcludeMatcher::default(),
            Arc::new(AtomicBool::new(false)),
        );

        let mut out = Vec::new();
        translator.process_batch(
            vec![Ok(Event {
                kind: EventKind::Modify(ModifyKind::Name(RenameMode::From)),
                paths: vec![file],
                attrs: Default::default(),
            })],
            &mut out,
        );
        assert!(translator.next_deadline().is_some());

        translator.clear_pending_rename();
        assert!(translator.next_deadline().is_none());
        translator.flush_expired_rename(&mut out);
        assert!(out.is_empty(), "cleared pending rename must emit no Remove");
    }
}
