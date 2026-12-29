//! 合成条目标识工具与轻量级单卷运行时追踪器。
//!
//! - 卷根目录固定使用 [`ROOT_ENTRY_ID`]（`EntryId(1)`）；
//! - 其余条目由 [`VolumeTracker`] 单调分配低 48 位唯一的 [`EntryId`]，以适配 `filesearch-core` 的 `Frn` 记录号索引；
//! - Windows 下按大小写折叠键判等（保留重音符号区分），非 Windows 平台保留原始字节大小写语义；
//! - 路径与父子层级唯一权威为 `filesearch-core` 的 [`VolumeIndex`]，本模块不再维护双重路径树。

#[cfg(windows)]
use filesearch_core::fold::fold_exact;
#[cfg(windows)]
use filesearch_core::wtf8;
use filesearch_core::{CompactName, EntryId, VolumeIndex};
use rustc_hash::FxHashSet;
use std::ffi::OsStr;

/// 本地目录卷根节点的固定合成 [`EntryId`]。
pub const ROOT_ENTRY_ID: EntryId = EntryId(1);

/// 低 48 位最大允许合成序号上限（保留 `u64::MAX` 给 `$LostFound`）。
pub const MAX_LOW48_ID: u64 = 0x0000_FFFF_FFFF_FFFE;
/// 低 48 位记录号掩码。
pub const LOW48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// 当前平台本地路径组件查找是否区分大小写（Windows 为 `false`，Unix 为 `true`）。
pub(crate) const PATH_CASE_SENSITIVE: bool = cfg!(not(windows));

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

/// 将单个 OS 文件名转换并折叠为路径映射表键值。
pub fn fold_os_component(os: &OsStr) -> Box<[u8]> {
    let compact = os_str_to_compact_name(os);
    fold_key_component(compact.as_bytes())
}

/// 单卷轻量级运行时合成标识分配器与未扫描目录追踪器。
///
/// 仅在 `filesearch-local` crate 内由协调线程、遍历器与监听事件翻译器共享持有。
/// 稳态下 `unwalked_dirs` 为空，每卷常驻内存开销趋近于零，路径查询直接复用唯一权威 [`VolumeIndex`]。
#[derive(Debug)]
pub struct VolumeTracker {
    /// 下一个待分配的低 48 位唯一合成序号（始终满足 `2 <= next_id <= MAX_LOW48_ID`）。
    next_id: u64,
    /// 由乱序子事件或 `Modify` 隐式创建、尚未完成完整子树递归扫描的目录 [`EntryId`] 集合。
    unwalked_dirs: FxHashSet<EntryId>,
}

impl Default for VolumeTracker {
    fn default() -> Self {
        Self::new(ROOT_ENTRY_ID)
    }
}

impl VolumeTracker {
    /// 为空卷构造合成标识追踪器，下一可用 ID 从 `root_id + 1`（下界为 `2`）起递增。
    ///
    /// 入参：`root_id` 为卷根合成标识（通常为 [`ROOT_ENTRY_ID`]）。
    /// 返回：初始化完成的 [`VolumeTracker`]。
    pub fn new(root_id: EntryId) -> Self {
        let next_id = (root_id.as_raw() & LOW48_MASK).saturating_add(1).max(2);
        Self {
            next_id,
            unwalked_dirs: FxHashSet::default(),
        }
    }

    /// 从已校验加载的磁盘快照 [`VolumeIndex`] 恢复单调起始序号（`max_entry_id_low48() + 1`）。
    ///
    /// 快照内既有目录均视为已完成扫描，因此 `unwalked_dirs` 初始为空。
    ///
    /// 入参：`index` 为已还原的卷索引。
    /// 返回：起始序号严格大于全部非合成存活条目低 48 位记录号的 [`VolumeTracker`]。
    pub fn from_volume_index(index: &VolumeIndex) -> Self {
        let next_id = index.max_entry_id_low48().saturating_add(1).max(2);
        Self {
            next_id,
            unwalked_dirs: FxHashSet::default(),
        }
    }

    /// 分配下一个低 48 位唯一的合成 [`EntryId`]。
    ///
    /// 耗尽 48 位记录空间（超 281 万亿次分配）时触发 panic。
    pub fn alloc_id(&mut self) -> EntryId {
        let id = self.next_id;
        assert!(
            id <= MAX_LOW48_ID,
            "filesearch-local EntryId exhausted 48-bit record space"
        );
        self.next_id = id + 1;
        EntryId(id)
    }

    /// 标记目录 `dir_id` 尚未完成完整子树扫描（用于乱序子事件或 `Modify` 隐式补建目录）。
    ///
    /// 入参：`dir_id` 为目录合成标识。
    pub fn mark_unwalked(&mut self, dir_id: EntryId) {
        self.unwalked_dirs.insert(dir_id);
    }

    /// 尝试消费目录 `dir_id` 的未扫描标记；若此前处于未扫描状态则移除并返回 `true`。
    ///
    /// 入参：`dir_id` 为目标目录合成标识。
    /// 返回：原存在于 `unwalked_dirs` 中返回 `true`，否则返回 `false`。
    pub fn take_unwalked(&mut self, dir_id: EntryId) -> bool {
        self.unwalked_dirs.remove(&dir_id)
    }

    /// 批量清理已删除条目的未扫描标记，防止 `unwalked_dirs` 泄漏失效 ID。
    ///
    /// 入参：`ids` 为待移除的条目合成标识切片。
    pub fn remove_unwalked_ids(&mut self, ids: &[EntryId]) {
        if self.unwalked_dirs.is_empty() {
            return;
        }
        for id in ids {
            self.unwalked_dirs.remove(id);
        }
    }

    /// 清空全部未扫描目录标记（在全卷对账或根目录移除后调用）。
    pub fn clear_unwalked(&mut self) {
        self.unwalked_dirs.clear();
    }

    /// 查询指定目录当前是否仍等待子树补扫。
    ///
    /// 入参：`dir_id` 为目标目录合成标识。
    /// 返回：位于 `unwalked_dirs` 集合内时返回 `true`。
    #[cfg(test)]
    pub(crate) fn is_unwalked(&self, dir_id: EntryId) -> bool {
        self.unwalked_dirs.contains(&dir_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filesearch_core::EntryRecord;

    #[test]
    fn volume_tracker_recovers_next_id_from_snapshot_skipping_lost_found_and_tracks_unwalked_dirs()
    {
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
                // 指向不存在父目录 999：VolumeIndex 将其挂入 lost_found 占位子树；
                // max_entry_id_low48 仍须高于非合成孤儿条目 51 且跳过 u64::MAX 的 $LostFound。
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

        let mut tracker = VolumeTracker::from_volume_index(&idx);
        assert_eq!(tracker.alloc_id(), EntryId(52));
        assert_eq!(tracker.alloc_id(), EntryId(53));

        let dir_id = EntryId(52);
        assert!(!tracker.is_unwalked(dir_id));
        tracker.mark_unwalked(dir_id);
        assert!(tracker.is_unwalked(dir_id));
        assert!(tracker.take_unwalked(dir_id));
        assert!(!tracker.is_unwalked(dir_id));
        assert!(!tracker.take_unwalked(dir_id));

        tracker.mark_unwalked(EntryId(52));
        tracker.mark_unwalked(EntryId(53));
        tracker.remove_unwalked_ids(&[EntryId(52)]);
        assert!(!tracker.is_unwalked(EntryId(52)));
        assert!(tracker.is_unwalked(EntryId(53)));
        tracker.clear_unwalked();
        assert!(!tracker.is_unwalked(EntryId(53)));
    }
}
