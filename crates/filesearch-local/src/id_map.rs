//! 合成条目标识双向映射模块（`(parent_id, folded_name) <-> EntryId`）。
//!
//! - 卷根目录固定使用 [`ROOT_ENTRY_ID`]（`EntryId(1)`）；
//! - 其余条目单调分配低 48 位唯一的 [`EntryId`]，以适配 `filesearch-core` 的 `Frn` 记录号索引；
//! - Windows 下按大小写折叠键判等（保留重音符号区分），非 Windows 平台保留原始字节大小写语义；
//! - 支持从已加载磁盘快照 [`VolumeIndex`] 线性重建映射，以及 $O(1)$ 子树重命名与级联删除（无孤儿残留）。

#[cfg(windows)]
use filesearch_core::fold::fold_exact;
#[cfg(windows)]
use filesearch_core::wtf8;
use filesearch_core::{CompactName, EntryId, VolumeIndex};
use rustc_hash::{FxHashMap, FxHashSet};
use std::ffi::OsStr;
use std::sync::Arc;

/// 本地目录卷根节点的固定合成 [`EntryId`]。
pub const ROOT_ENTRY_ID: EntryId = EntryId(1);

/// 低 48 位最大允许合成序号上限（保留 `u64::MAX` 给 `$LostFound`）。
const MAX_LOW48_ID: u64 = 0x0000_FFFF_FFFF_FFFE;
/// 低 48 位记录号掩码。
const LOW48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// 将原始 OS 文件名转换为跨平台 [`CompactName`]（Windows 下无损保留 WTF-8 代理项）。
///
/// - `os`：单个文件或目录名（不含父路径分隔符）。
pub fn os_str_to_compact_name(os: &OsStr) -> CompactName {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let units: Vec<u16> = os.encode_wide().collect();
        let mut bytes = Vec::with_capacity(units.len());
        let lossy = wtf8::from_utf16(&units, &mut bytes);
        CompactName::from_bytes(bytes, lossy)
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let raw = os.as_bytes();
        let lossy = std::str::from_utf8(raw).is_err();
        CompactName::from_bytes(raw.to_vec(), lossy)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = wtf8::to_string_lossy;
        CompactName::from_utf8(os.to_string_lossy().into_owned())
    }
}

/// 将原始名字节序列规范化为当前平台用于路径去重的比较键。
///
/// - `raw`：UTF-8 / WTF-8 原始文件名字节；
/// - 返回值：Windows 下采用大小写折叠字节（保留重音区分），非 Windows 保留原始字节。
pub fn fold_key_component(raw: &[u8]) -> Box<[u8]> {
    #[cfg(windows)]
    {
        fold_exact(raw).into_boxed_slice()
    }
    #[cfg(not(windows))]
    {
        raw.to_vec().into_boxed_slice()
    }
}

/// 将原始名字节序列折叠为共享引用计数键，供 [`IdMap`] 在节点本体与父目录子表之间零拷贝共用。
///
/// 入参：`raw` 为原始文件名字节切片。
/// 返回：按平台规则规范化后的 `Arc<[u8]>` 共享键。
fn fold_key_arc(raw: &[u8]) -> Arc<[u8]> {
    #[cfg(windows)]
    {
        Arc::from(fold_exact(raw))
    }
    #[cfg(not(windows))]
    {
        Arc::from(raw)
    }
}

/// 将单个 OS 文件名转换并折叠为路径映射表键值。
pub fn fold_os_component(os: &OsStr) -> Box<[u8]> {
    let compact = os_str_to_compact_name(os);
    fold_key_component(compact.as_bytes())
}

/// 单个目录或文件在双向映射中的节点元数据。
///
/// 仅限本文件（`id_map.rs`）内使用；采用共享 `Arc<[u8]>` 与按需盒装子表降低大量文件场景的内存开销。
#[derive(Debug)]
struct EntryNode {
    /// 父目录合成标识；根目录为 `EntryId(0)`。
    parent_id: EntryId,
    /// 当前节点自身已按平台规则折叠后的共享名字键（与父目录子表键共用同一份引用计数内存）。
    folded_name: Arc<[u8]>,
    /// 直接子节点映射表（`folded_name -> child EntryId`）；仅当目录存在子节点时按需堆分配，文件节点保持 `None`。
    children: Option<Box<FxHashMap<Arc<[u8]>, EntryId>>>,
    /// 标记该目录是否已完成完整子项遍历；仅由乱序子事件或 Modify 隐式补建的目录为 `false`。
    children_walked: bool,
}

/// 确保相对路径就绪后返回的新建祖先目录条目记录 `(parent_id, entry_id, name)`。
pub type AncestorDirEntry = (EntryId, EntryId, CompactName);

/// [`IdMap::ensure_rel_path`] 的结构化返回结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredRelPath {
    /// 目标条目的直接父目录标识。
    pub parent_id: EntryId,
    /// 目标条目的稳定合成标识。
    pub entry_id: EntryId,
    /// 本次新分配的中间祖先目录清单（按自顶向下顺序）。
    pub new_ancestors: Vec<AncestorDirEntry>,
}

/// 维护 `(parent_id, folded_name) <-> EntryId` 的双向合成标识映射。
///
/// 由单卷采集器或本地索引协调线程持有，负责稳定分配低 48 位唯一 [`EntryId`]、
/// 追踪目录父子层级并支持基于快照重建及子树移动/删除。
#[derive(Debug)]
pub struct IdMap {
    /// 根目录标识（固定为 [`ROOT_ENTRY_ID`] 或由快照头指定）。
    root_id: EntryId,
    /// 下一个待分配的单调序号（始终严格小于等于 [`MAX_LOW48_ID`]）。
    next_id: u64,
    /// `EntryId -> EntryNode` 正向节点表。
    nodes: FxHashMap<EntryId, EntryNode>,
}

impl Default for IdMap {
    fn default() -> Self {
        Self::new(ROOT_ENTRY_ID)
    }
}

impl IdMap {
    /// 创建仅包含根目录节点的空 [`IdMap`]。
    ///
    /// - `root_id`：卷根合成标识（通常为 [`ROOT_ENTRY_ID`]）。
    pub fn new(root_id: EntryId) -> Self {
        let mut nodes = FxHashMap::default();
        nodes.insert(
            root_id,
            EntryNode {
                parent_id: EntryId(0),
                folded_name: Arc::from([] as [u8; 0]),
                children: None,
                children_walked: true,
            },
        );
        let next_id = root_id.as_raw().saturating_add(1).max(2);
        Self {
            root_id,
            next_id,
            nodes,
        }
    }

    /// 从已完成校验加载的磁盘快照 [`VolumeIndex`] 自顶向下重建根节点可达条目的 [`IdMap`]。
    ///
    /// 仅遍历从卷根 `index.root()` 沿父子链可达的非合成条目，自动跳过 `lost_found` 及孤儿/不可达子树。
    ///
    /// - `index`：已从快照还原的卷内存索引。
    pub fn from_volume_index(index: &VolumeIndex) -> Self {
        let root_idx = index.root();
        let root_id = index.root_entry_id();
        let mut map = Self::new(root_id);

        let mut max_raw = root_id.as_raw().max(1);
        // 扫描全部 live 条目的低 48 位序号，确保后续新分配 ID 不与任何残留 FRN 碰撞。
        for idx in index.live_entries() {
            if !index.is_synthetic(idx) {
                let raw = index.entry(idx).frn().0 & LOW48_MASK;
                max_raw = max_raw.max(raw);
            }
        }

        let mut stack: Vec<(u32, EntryId)> = vec![(root_idx, root_id)];
        let mut visited: FxHashSet<u32> = FxHashSet::default();
        visited.insert(root_idx);

        while let Some((parent_idx, parent_id)) = stack.pop() {
            for child_idx in index.children(parent_idx) {
                if !visited.insert(child_idx) || index.is_synthetic(child_idx) {
                    continue;
                }
                let view = index.entry(child_idx);
                let eid = EntryId(view.frn().0);
                let folded = fold_key_arc(view.name());
                if folded.is_empty() {
                    continue;
                }
                max_raw = max_raw.max(eid.as_raw() & LOW48_MASK);
                map.nodes.insert(
                    eid,
                    EntryNode {
                        parent_id,
                        folded_name: Arc::clone(&folded),
                        children: None,
                        children_walked: true,
                    },
                );
                if let Some(parent_node) = map.nodes.get_mut(&parent_id) {
                    parent_node
                        .children
                        .get_or_insert_with(|| Box::new(FxHashMap::default()))
                        .insert(folded, eid);
                }
                stack.push((child_idx, eid));
            }
        }

        map.next_id = max_raw.saturating_add(1).max(2);
        map
    }

    /// 返回当前映射的根节点 [`EntryId`]。
    pub fn root_id(&self) -> EntryId {
        self.root_id
    }

    /// 返回当前映射中包含的条目总数（含根节点）。
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// 判断映射表是否为空（正常构造后至少含根节点，因此通常为 `false`）。
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// 收集当前除根节点外的全部已分配 [`EntryId`]。
    pub fn all_non_root_ids(&self) -> Vec<EntryId> {
        self.nodes
            .keys()
            .copied()
            .filter(|&id| id != self.root_id)
            .collect()
    }

    /// 收集当前除根节点外全部已分配的 [`EntryId`] 集合。
    pub fn all_non_root_set(&self) -> FxHashSet<EntryId> {
        self.nodes
            .keys()
            .copied()
            .filter(|&id| id != self.root_id)
            .collect()
    }

    /// 分配下一个低 48 位唯一的合成 [`EntryId`]。
    fn alloc_id(&mut self) -> EntryId {
        let id = self.next_id;
        assert!(
            id <= MAX_LOW48_ID,
            "filesearch-local EntryId exhausted 48-bit record space"
        );
        self.next_id = id + 1;
        EntryId(id)
    }

    /// 按 `(parent_id, raw_name)` 查询已有 [`EntryId`]；不存在返回 `None`。
    pub fn get_child(&self, parent_id: EntryId, raw_name: &[u8]) -> Option<EntryId> {
        let folded = fold_key_component(raw_name);
        self.nodes
            .get(&parent_id)
            .and_then(|parent| parent.children.as_ref())
            .and_then(|children| children.get(folded.as_ref()).copied())
    }

    /// 按相对组件切片从根目录逐级查找 [`EntryId`]。
    pub fn get_rel(&self, components: &[&OsStr]) -> Option<EntryId> {
        let mut cur = self.root_id;
        for comp in components {
            let folded = fold_os_component(comp);
            cur = self
                .nodes
                .get(&cur)?
                .children
                .as_ref()?
                .get(folded.as_ref())
                .copied()?;
        }
        Some(cur)
    }

    /// 判断指定目录节点是否已经完成完整子项扫描（用于识别乱序事件隐式创建的未扫描目录）。
    ///
    /// 入参：`entry_id` 为目标条目合成标识。
    /// 返回：节点存在且已标记完成子项扫描时返回 `true`，否则返回 `false`。
    pub fn is_children_walked(&self, entry_id: EntryId) -> bool {
        self.nodes
            .get(&entry_id)
            .is_some_and(|node| node.children_walked)
    }

    /// 将指定节点标记为已完成完整子项扫描，防止后续重复触发子树递归遍历。
    ///
    /// 入参：`entry_id` 为目标目录条目合成标识；若节点不存在则静默忽略。
    pub fn mark_children_walked(&mut self, entry_id: EntryId) {
        if let Some(node) = self.nodes.get_mut(&entry_id) {
            node.children_walked = true;
        }
    }

    /// 按 `(parent_id, raw_name)` 获取或分配 [`EntryId`]，并返回 `(entry_id, newly_inserted)`。
    ///
    /// 若 `parent_id` 不存在或 `raw_name` 为空则返回 `None`。
    pub fn get_or_insert_child(
        &mut self,
        parent_id: EntryId,
        raw_name: &[u8],
    ) -> Option<(EntryId, bool)> {
        if raw_name.is_empty() || !self.nodes.contains_key(&parent_id) {
            return None;
        }
        let folded = fold_key_arc(raw_name);
        if let Some(existing) = self
            .nodes
            .get(&parent_id)
            .and_then(|parent| parent.children.as_ref())
            .and_then(|children| children.get(folded.as_ref()).copied())
        {
            return Some((existing, false));
        }

        let new_id = self.alloc_id();
        self.nodes.insert(
            new_id,
            EntryNode {
                parent_id,
                folded_name: Arc::clone(&folded),
                children: None,
                children_walked: false,
            },
        );
        self.nodes
            .get_mut(&parent_id)
            .expect("checked parent exists")
            .children
            .get_or_insert_with(|| Box::new(FxHashMap::default()))
            .insert(folded, new_id);
        Some((new_id, true))
    }

    /// 确保相对路径组件链上的每一级都拥有有效 [`EntryId`]。
    ///
    /// 返回 [`EnsuredRelPath`]，其中 `new_ancestors` 为新建的中间祖先目录列表，
    /// 供监听翻译器在写入子文件前先补全未索引父目录，避免出现孤儿条目。
    pub fn ensure_rel_path(&mut self, components: &[&OsStr]) -> Option<EnsuredRelPath> {
        if components.is_empty() {
            return Some(EnsuredRelPath {
                parent_id: EntryId(0),
                entry_id: self.root_id,
                new_ancestors: Vec::new(),
            });
        }

        let mut cur = self.root_id;
        let mut new_ancestors = Vec::new();
        let last_idx = components.len() - 1;

        for (i, comp) in components.iter().enumerate() {
            let compact = os_str_to_compact_name(comp);
            let (child_id, inserted) = self.get_or_insert_child(cur, compact.as_bytes())?;
            if i == last_idx {
                return Some(EnsuredRelPath {
                    parent_id: cur,
                    entry_id: child_id,
                    new_ancestors,
                });
            }
            if inserted {
                new_ancestors.push((cur, child_id, compact));
            }
            cur = child_id;
        }
        unreachable!("non-empty components returns on last_idx")
    }

    /// 查询指定 [`EntryId`] 对应的 `(parent_id, folded_name)`。
    pub fn get_by_id(&self, entry_id: EntryId) -> Option<(EntryId, &[u8])> {
        self.nodes
            .get(&entry_id)
            .map(|n| (n.parent_id, n.folded_name.as_ref()))
    }

    /// 在映射中执行 $O(1)$ 重命名/移动，并处理同路径覆盖替换。
    ///
    /// 返回 `(entry_id, overwritten_removed_ids)`；若 `entry_id` 或 `new_parent_id` 不存在（或试图移动根节点）则返回 `None`。
    pub fn rename(
        &mut self,
        entry_id: EntryId,
        new_parent_id: EntryId,
        new_raw_name: &[u8],
    ) -> Option<Vec<EntryId>> {
        if entry_id == self.root_id || new_raw_name.is_empty() {
            return None;
        }
        if !self.nodes.contains_key(&entry_id) || !self.nodes.contains_key(&new_parent_id) {
            return None;
        }
        // 防止将目录移动到自身或其子孙节点下方形成环路。
        if self.is_self_or_descendant(new_parent_id, entry_id) {
            return None;
        }

        let new_folded = fold_key_arc(new_raw_name);
        let mut overwritten = Vec::new();
        if let Some(existing_target) = self
            .nodes
            .get(&new_parent_id)
            .and_then(|p| p.children.as_ref())
            .and_then(|children| children.get(new_folded.as_ref()).copied())
            && existing_target != entry_id
        {
            overwritten = self.remove_subtree(existing_target);
        }

        let (old_parent_id, old_folded) = {
            let node = self.nodes.get(&entry_id)?;
            (node.parent_id, Arc::clone(&node.folded_name))
        };

        if let Some(old_parent) = self.nodes.get_mut(&old_parent_id)
            && let Some(children) = old_parent.children.as_mut()
            && children.get(old_folded.as_ref()) == Some(&entry_id)
        {
            children.remove(old_folded.as_ref());
            if children.is_empty() {
                old_parent.children = None;
            }
        }

        if let Some(node) = self.nodes.get_mut(&entry_id) {
            node.parent_id = new_parent_id;
            node.folded_name = Arc::clone(&new_folded);
        }
        if let Some(new_parent) = self.nodes.get_mut(&new_parent_id) {
            new_parent
                .children
                .get_or_insert_with(|| Box::new(FxHashMap::default()))
                .insert(new_folded, entry_id);
        }

        Some(overwritten)
    }

    /// 检查 `candidate` 是否等于 `ancestor` 或为其后代节点（防止目录移动闭环）。
    fn is_self_or_descendant(&self, mut candidate: EntryId, ancestor: EntryId) -> bool {
        let mut hops = 0usize;
        while candidate != self.root_id && candidate != EntryId(0) && hops < 4096 {
            if candidate == ancestor {
                return true;
            }
            let Some(node) = self.nodes.get(&candidate) else {
                break;
            };
            candidate = node.parent_id;
            hops += 1;
        }
        candidate == ancestor
    }

    /// 按相对路径组件移除对应节点及其全部后代节点（返回顺序为后代先于自身）。
    pub fn remove_rel(&mut self, components: &[&OsStr]) -> Vec<EntryId> {
        let Some(id) = self.get_rel(components) else {
            return Vec::new();
        };
        self.remove_subtree(id)
    }

    /// 移除指定 [`EntryId`] 及其全部后代节点（返回顺序为后代先于自身，确保索引无 `$LostFound` 孤儿）。
    pub fn remove_subtree(&mut self, entry_id: EntryId) -> Vec<EntryId> {
        if entry_id == self.root_id {
            return Vec::new();
        }
        let Some(target) = self.nodes.remove(&entry_id) else {
            return Vec::new();
        };
        if let Some(parent) = self.nodes.get_mut(&target.parent_id)
            && let Some(children) = parent.children.as_mut()
            && children.get(target.folded_name.as_ref()) == Some(&entry_id)
        {
            children.remove(target.folded_name.as_ref());
            if children.is_empty() {
                parent.children = None;
            }
        }

        let mut post_order = Vec::new();
        let mut stack: Vec<(EntryId, bool)> = Vec::new();
        if let Some(children) = target.children {
            for child_id in children.into_values() {
                stack.push((child_id, false));
            }
        }

        while let Some((cur_id, visited)) = stack.pop() {
            if visited {
                self.nodes.remove(&cur_id);
                post_order.push(cur_id);
            } else if let Some(node) = self.nodes.get(&cur_id) {
                let children: Vec<EntryId> = node
                    .children
                    .as_ref()
                    .map(|c| c.values().copied().collect())
                    .unwrap_or_default();
                stack.push((cur_id, true));
                for c in children {
                    stack.push((c, false));
                }
            }
        }

        post_order.push(entry_id);
        post_order
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filesearch_core::EntryRecord;

    #[test]
    fn id_map_bimap_rename_and_cascade_remove() {
        let mut map = IdMap::new(ROOT_ENTRY_ID);
        let (docs_id, inserted) = map.get_or_insert_child(ROOT_ENTRY_ID, b"Docs").unwrap();
        assert!(inserted);
        assert_eq!(map.get_child(ROOT_ENTRY_ID, b"Docs"), Some(docs_id));
        #[cfg(windows)]
        assert_eq!(map.get_child(ROOT_ENTRY_ID, b"docs"), Some(docs_id));

        let (sub_id, _) = map.get_or_insert_child(docs_id, b"sub").unwrap();
        let (file_id, _) = map.get_or_insert_child(sub_id, b"report.pdf").unwrap();
        assert_eq!(map.get_by_id(file_id).map(|(p, _)| p), Some(sub_id));

        // 移动目录 docs -> archive/docs 保持 sub_id 与 file_id 恒定且父子结构完整。
        let (archive_id, _) = map.get_or_insert_child(ROOT_ENTRY_ID, b"archive").unwrap();
        let overwritten = map.rename(docs_id, archive_id, b"docs_renamed").unwrap();
        assert!(overwritten.is_empty());
        assert_eq!(
            map.get_rel(&[
                OsStr::new("archive"),
                OsStr::new("docs_renamed"),
                OsStr::new("sub"),
                OsStr::new("report.pdf"),
            ]),
            Some(file_id)
        );
        assert!(
            map.get_rel(&[OsStr::new("Docs"), OsStr::new("sub")])
                .is_none()
        );

        // 级联删除 docs_renamed 时应先返回后代，再返回自身。
        let removed = map.remove_subtree(docs_id);
        assert_eq!(removed.len(), 3);
        assert_eq!(removed.last().copied(), Some(docs_id));
        assert!(removed.contains(&sub_id));
        assert!(removed.contains(&file_id));
        assert!(map.get_by_id(file_id).is_none());
    }

    #[test]
    fn id_map_reconstructs_from_snapshot_volume_index() {
        let mut idx = VolumeIndex::with_root(ROOT_ENTRY_ID);
        idx.set_mount_prefix(r"C:\Test\");
        idx.apply_bootstrap(
            &[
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
                    entry_id: EntryId(5),
                    parent_id: ROOT_ENTRY_ID,
                    name: CompactName::from_utf8("Work"),
                    is_dir: true,
                    size: None,
                    modified_ft: None,
                    attributes: None,
                },
                EntryRecord {
                    entry_id: EntryId(9),
                    parent_id: EntryId(5),
                    name: CompactName::from_utf8("Spec.md"),
                    is_dir: false,
                    size: Some(42),
                    modified_ft: None,
                    attributes: None,
                },
            ],
            None,
        );

        let mut map = IdMap::from_volume_index(&idx);
        assert_eq!(
            map.get_rel(&[OsStr::new("Work"), OsStr::new("Spec.md")]),
            Some(EntryId(9))
        );
        let (new_id, _) = map.get_or_insert_child(EntryId(5), b"New.txt").unwrap();
        assert!(new_id.as_raw() > 9);
    }

    #[test]
    fn id_map_from_volume_index_skips_lost_found_and_orphaned_subtrees() {
        let mut idx = VolumeIndex::with_root(ROOT_ENTRY_ID);
        idx.set_mount_prefix(r"C:\Test\");
        idx.apply_bootstrap(
            &[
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
                    entry_id: EntryId(5),
                    parent_id: ROOT_ENTRY_ID,
                    name: CompactName::from_utf8("Reachable"),
                    is_dir: true,
                    size: None,
                    modified_ft: None,
                    attributes: None,
                },
                // 指向不存在父目录 999：VolumeIndex 会将其及其子文件挂入 lost_found 占位子树。
                EntryRecord {
                    entry_id: EntryId(50),
                    parent_id: EntryId(999),
                    name: CompactName::from_utf8("OrphanDir"),
                    is_dir: true,
                    size: None,
                    modified_ft: None,
                    attributes: None,
                },
                EntryRecord {
                    entry_id: EntryId(51),
                    parent_id: EntryId(50),
                    name: CompactName::from_utf8("OrphanFile.txt"),
                    is_dir: false,
                    size: Some(12),
                    modified_ft: None,
                    attributes: None,
                },
            ],
            None,
        );

        let mut map = IdMap::from_volume_index(&idx);
        assert_eq!(map.get_rel(&[OsStr::new("Reachable")]), Some(EntryId(5)));
        assert!(map.get_by_id(EntryId(50)).is_none());
        assert!(map.get_by_id(EntryId(51)).is_none());
        assert_eq!(map.len(), 2, "only root + Reachable should enter IdMap");
        // 新分配 ID 仍高于孤儿条目最大序号，避免与索引内残留 FRN 碰撞。
        let (fresh_id, _) = map.get_or_insert_child(EntryId(5), b"fresh.txt").unwrap();
        assert!(fresh_id.as_raw() > 51);
    }

    #[test]
    fn id_map_shares_arc_folded_names_allocates_children_lazily_and_tracks_walked_state() {
        let mut map = IdMap::new(ROOT_ENTRY_ID);
        assert!(map.is_children_walked(ROOT_ENTRY_ID));
        assert!(map.nodes[&ROOT_ENTRY_ID].children.is_none());

        let (dir_id, _) = map.get_or_insert_child(ROOT_ENTRY_ID, b"SubDir").unwrap();
        assert!(!map.is_children_walked(dir_id));
        assert!(map.nodes[&dir_id].children.is_none());

        // 父节点子表键与子节点 folded_name 共享同一份 Arc 堆内存。
        let parent_key = map.nodes[&ROOT_ENTRY_ID]
            .children
            .as_ref()
            .unwrap()
            .keys()
            .next()
            .unwrap();
        assert!(Arc::ptr_eq(parent_key, &map.nodes[&dir_id].folded_name));

        let (file_id, _) = map.get_or_insert_child(dir_id, b"leaf.txt").unwrap();
        assert!(map.nodes[&dir_id].children.is_some());
        assert!(map.nodes[&file_id].children.is_none());

        map.mark_children_walked(dir_id);
        assert!(map.is_children_walked(dir_id));

        // 移除最后一个子节点后，父目录自动释放空子节点表。
        let removed = map.remove_subtree(file_id);
        assert_eq!(removed, vec![file_id]);
        assert!(map.nodes[&dir_id].children.is_none());
    }
}
