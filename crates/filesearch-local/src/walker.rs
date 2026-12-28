//! 基于 `jwalk` 的无特权并行目录遍历采集器与 `BootstrapStream` 实现。
//!
//! 关键安全与稳定性约束：
//! - 强制 `follow_links(false)` 与 `skip_hidden(false)`：绝不跟随符号链接或 Windows 目录联接（防环路挂起），
//!   并交由 [`ExcludeMatcher`] 显式剪枝排除目录（Windows 下忽略大小写）；
//! - 缺失目录或不可读子目录优雅跳过，不阻断其余根目录建库；
//! - 元数据仅通过不跟随链接的 `symlink_metadata` 提取大小与修改时间（FILETIME 100ns tick）。

use std::ffi::OsStr;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use filesearch_core::filetime::FILETIME_UNIX_EPOCH;
use filesearch_core::{
    BootstrapBatch, BootstrapStream, CompactName, EntryId, EntryRecord, SourceError, SyncCursor,
};
use jwalk::{ClientState, DirEntryIter, Parallelism, WalkDirGeneric};
use parking_lot::Mutex;
use rustc_hash::FxHashSet;
use tracing::debug;

use crate::id_map::{
    IdMap, ROOT_ENTRY_ID, fold_key_component, fold_os_component, os_str_to_compact_name,
};

/// 单批全量引导流产出条目上限（控制单次写锁持有时间）。
pub const DEFAULT_BOOTSTRAP_BATCH_SIZE: usize = 4096;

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
/// 直接复用工作线程在 `process_read_dir` 中并行采集的 [`WalkEntryMeta`]，不在消费者线程执行文件元数据系统调用。
fn append_jwalk_entry_records(
    entry: &jwalk::DirEntry<WalkClientState>,
    components: &[&OsStr],
    id_map: &Mutex<IdMap>,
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

    let Some(ensured) = ({
        let mut guard = id_map.lock();
        let ensured = guard.ensure_rel_path(components);
        if is_dir && let Some(ref e) = ensured {
            guard.mark_children_walked(e.entry_id);
        }
        ensured
    }) else {
        return;
    };

    for (anc_parent, anc_id, anc_name) in ensured.new_ancestors {
        if let Some(seen) = seen_ids.as_deref_mut() {
            seen.insert(anc_id);
        }
        out.push(EntryRecord {
            entry_id: anc_id,
            parent_id: anc_parent,
            name: anc_name,
            is_dir: true,
            size: None,
            modified_ft: None,
            attributes: None,
        });
    }

    if let Some(seen) = seen_ids {
        seen.insert(ensured.entry_id);
    }
    out.push(EntryRecord {
        entry_id: ensured.entry_id,
        parent_id: ensured.parent_id,
        name: os_str_to_compact_name(entry.file_name()),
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

/// 基于 `jwalk` 的流式 [`BootstrapStream`] 实现，供 `LocalIndexEngine` 全量引导遍历使用。
pub struct LocalBootstrapStream {
    /// 待索引根目录路径。
    root: PathBuf,
    /// 所属多根配置联合哈希。
    roots_hash: [u8; 32],
    /// 共享条目标识双向映射。
    id_map: Arc<Mutex<IdMap>>,
    /// 协作式中止标志。
    stop: Arc<AtomicBool>,
    /// 单次 [`BootstrapStream::next_batch`] 上限。
    batch_size: usize,
    /// 是否已发出根目录首记录。
    emitted_root: bool,
    /// 当前遍历状态（完成后置 `None`）。
    iter: Option<DirEntryIter<WalkClientState>>,
    /// 本次引导遍历实际访问到的全量 [`EntryId`]（供对账清理失效条目复用）。
    seen_ids: FxHashSet<EntryId>,
}

impl LocalBootstrapStream {
    /// 为指定根目录创建流式 `jwalk` 引导采集流。
    ///
    /// - `root`：待扫描目录路径；
    /// - `excludes`：排除目录匹配器；
    /// - `roots_hash`：配置指纹；
    /// - `id_map`：共享双向标识映射；
    /// - `stop`：可选协作取消令牌。
    pub fn new(
        root: PathBuf,
        excludes: &ExcludeMatcher,
        roots_hash: [u8; 32],
        id_map: Arc<Mutex<IdMap>>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, SourceError> {
        if !is_existing_dir(&root) {
            return Err(SourceError::Unavailable(format!(
                "local root directory does not exist: {}",
                root.display()
            )));
        }
        let iter = build_jwalk_iter(&root, excludes, &stop, 1);
        let mut seen_ids = FxHashSet::default();
        seen_ids.insert(ROOT_ENTRY_ID);
        Ok(Self {
            root,
            roots_hash,
            id_map,
            stop,
            batch_size: DEFAULT_BOOTSTRAP_BATCH_SIZE,
            emitted_root: false,
            iter: Some(iter),
            seen_ids,
        })
    }

    /// 消费并返回本次遍历所见全部 [`EntryId`] 集合（供快照启动对账剔除磁盘已删除条目）。
    pub fn into_seen_ids(self) -> FxHashSet<EntryId> {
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

        while records.len() < self.batch_size {
            if self.stop.load(Ordering::Acquire) {
                self.iter = None;
                break;
            }
            let Some(entry_res) = iter.next() else {
                self.iter = None;
                break;
            };
            let entry = match entry_res {
                Ok(e) => e,
                Err(err) => {
                    debug!(root = %self.root.display(), error = %err, "skipping jwalk entry error");
                    continue;
                }
            };

            let full_path = entry.path();
            let Some(components) = strip_relative_components(&self.root, None, &full_path) else {
                continue;
            };
            if components.is_empty() {
                continue;
            }
            append_jwalk_entry_records(
                &entry,
                &components,
                &self.id_map,
                Some(&mut self.seen_ids),
                &mut records,
            );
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

/// 使用 `jwalk` 递归采集给定子目录内的全部条目（供实时目录新建/移入事件补全子节点使用）。
pub(crate) fn walk_created_subtree(
    root: &Path,
    canonical_root: Option<&Path>,
    subtree_dir: &Path,
    excludes: &ExcludeMatcher,
    id_map: &Arc<Mutex<IdMap>>,
    stop: &Arc<AtomicBool>,
) -> Vec<EntryRecord> {
    let mut records = Vec::new();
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
        let is_dir = entry.file_type.is_dir() && !entry.file_type.is_symlink();
        if excludes.has_excluded_rel_component(&components, is_dir) {
            continue;
        }
        append_jwalk_entry_records(&entry, &components, id_map, None, &mut records);
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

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
