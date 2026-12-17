//! 平台无关的数据源与增量变更契约模块。
//!
//! 定义 [`VolumeKey`]、[`EntryId`]、[`EntryRecord`]、[`SyncCursor`]、[`VolumeDelta`]、
//! [`VolumeStatus`] 与 [`BootstrapStream`] 等契约，统一 NTFS MFT/USN 源与跨平台本地目录监听源的数据格式，
//! 供 [`crate::VolumeIndex`] 与 [`crate::IndexStore`] 消费。

use bincode_next::{Decode, Encode};
use serde::{Deserialize, Serialize};
use std::fmt;

/// 索引卷全局唯一标识键（16 字节 UUID/体积指纹）。
///
/// 由具体数据源在创建时稳定生成并用于跨进程状态、磁盘快照命名及 [`crate::IndexStore`] 多卷路由。
#[derive(
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Encode,
    Decode,
    Serialize,
    Deserialize,
)]
pub struct VolumeKey(
    /// 16 字节卷唯一标识载荷（NTFS 来源于卷序列号与 GUID 摘要，本地目录源来源于规范化根列表摘要）。
    pub [u8; 16],
);

impl VolumeKey {
    /// 从固定 16 字节数组构造 [`VolumeKey`]。
    ///
    /// - `bytes`：16 字节稳定卷指纹。
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// 返回底层 16 字节只读引用。
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// 编码为 32 位小写十六进制字符串（常用于快照文件名与诊断日志）。
    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(32);
        for b in self.0 {
            use fmt::Write as _;
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    /// 从 32 位十六进制字符串解析 [`VolumeKey`]；格式或长度不合法时返回 `None`。
    ///
    /// - `hex`：待解析的 32 字符十六进制文本。
    pub fn from_hex(hex: &str) -> Option<Self> {
        if hex.len() != 32 || !hex.is_ascii() {
            return None;
        }
        let mut bytes = [0u8; 16];
        let (chunks, _) = hex.as_bytes().as_chunks::<2>();
        for (i, chunk) in chunks.iter().enumerate() {
            let s = std::str::from_utf8(chunk).ok()?;
            bytes[i] = u8::from_str_radix(s, 16).ok()?;
        }
        Some(Self(bytes))
    }
}

impl fmt::Debug for VolumeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VolumeKey({})", self.to_hex())
    }
}

impl fmt::Display for VolumeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// 卷内条目稳定唯一标识（64 位无符号整数）。
///
/// - 在 NTFS 源中直接对应 64 位 FRN（低 48 位为 MFT 记录号，高 16 位为序列号）。
/// - 在本地目录监听源中由采集器单调分配，并保证低 48 位在卷内唯一以适配索引映射表。
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Encode,
    Decode,
    Serialize,
    Deserialize,
)]
pub struct EntryId(
    /// 原始 64 位条目标识值。
    pub u64,
);

impl EntryId {
    /// 从原始 64 位整数构造 [`EntryId`]。
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// 返回底层 64 位整数值。
    pub const fn as_raw(self) -> u64 {
        self.0
    }
}

/// 紧凑文件名表示（UTF-8 / WTF-8 原始字节，不含父路径或分隔符）。
///
/// 用于 [`EntryRecord`] 与 [`VolumeDelta`] 在数据源抽象边界间传递文件名，
/// 供 `filesearch-core` 索引去重名池（`NamePool`）直接内化存储。
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Encode, Decode, Serialize, Deserialize)]
pub struct CompactName {
    /// 原始文件名字节序列（正常为 UTF-8，含孤立代理项时以 WTF-8 编码并标记 `lossy = true`）。
    #[serde(default)]
    pub bytes: Vec<u8>,
    /// 原始 OS 文件名是否无法无损转为严格 UTF-8（保留 WTF-8 有损标记）。
    #[serde(default)]
    pub lossy: bool,
}

impl CompactName {
    /// 从严格 UTF-8 字符串构造 [`CompactName`]（`lossy = false`）。
    ///
    /// - `name`：单个文件名或目录名文本。
    pub fn from_utf8(name: impl Into<String>) -> Self {
        Self {
            bytes: name.into().into_bytes(),
            lossy: false,
        }
    }

    /// 从原始字节与有损标记构造 [`CompactName`]。
    ///
    /// - `bytes`：UTF-8 或 WTF-8 原始名字节；
    /// - `lossy`：是否存在孤立代理项等有损表示。
    pub fn from_bytes(bytes: Vec<u8>, lossy: bool) -> Self {
        Self { bytes, lossy }
    }

    /// 返回原始名字节切片。
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// 有损解码为展示用 [`String`]。
    pub fn to_string_lossy(&self) -> String {
        crate::wtf8::to_string_lossy(&self.bytes)
    }
}

impl From<&str> for CompactName {
    fn from(value: &str) -> Self {
        Self::from_utf8(value)
    }
}

impl From<String> for CompactName {
    fn from(value: String) -> Self {
        Self::from_utf8(value)
    }
}

/// 平台无关的卷内条目快照记录。
///
/// 由 [`BootstrapStream`] 或 [`VolumeDelta::Upsert`] 产出并写入 [`crate::VolumeIndex`]，
/// 统一描述文件与目录的基础元数据，不暴露任何操作系统特定句柄或结构体。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct EntryRecord {
    /// 条目在当前卷内的唯一标识。
    #[serde(default)]
    pub entry_id: EntryId,
    /// 父目录 [`EntryId`]；卷根目录记录的 `parent_id` 可等于自身或 `EntryId(0)`。
    #[serde(default)]
    pub parent_id: EntryId,
    /// 条目自身的文件名或目录名（不含父路径）。
    #[serde(default)]
    pub name: CompactName,
    /// 是否为目录；目录自身不直接写入文件大小。
    #[serde(default)]
    pub is_dir: bool,
    /// 文件逻辑字节大小；`None` 表示未知或条目为目录。
    #[serde(default)]
    pub size: Option<u64>,
    /// 最近修改时间戳（Windows FILETIME 100ns tick）；`None` 表示未知。
    #[serde(default)]
    pub modified_ft: Option<i64>,
    /// 可选属性位掩码（兼容 `FILE_ATTRIBUTE_*` 位定义，纯整数位标不依赖系统库）；`None` 表示源未提供。
    #[serde(default)]
    pub attributes: Option<u32>,
}

/// 增量同步恢复游标，标识数据源当前已消费到的持久点位。
///
/// 由 [`BootstrapStream::into_cursor`] 产出并交由 [`crate::VolumeIndex`] 与快照系统保存，
/// 用于进程重启后判断是否可以直接增量追平，无需重新全量扫盘。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub enum SyncCursor {
    /// NTFS USN 日志增量游标，由后台卷监听线程维护。
    NtfsUsn {
        /// 目标 NTFS 卷序列号，用于校验磁盘卷身份未发生替换。
        #[serde(default)]
        volume_serial: u64,
        /// 当前 USN Journal 实例 ID，若发生重建则必须触发全量重扫。
        #[serde(default)]
        journal_id: u64,
        /// 下一条待读取的 USN 偏移量（单调递增，通常非负）。
        #[serde(default)]
        next_usn: i64,
    },
    /// 跨平台本地目录监听游标，由 `filesearch-local` 数据源维护。
    LocalWatch {
        /// 监听根目录集合规范化后的 BLAKE3 32 字节指纹，根目录增删时变更。
        #[serde(default)]
        roots_hash: [u8; 32],
        /// 本次基准扫描或最近完整状态对应的 Unix 秒级时间戳。
        #[serde(default)]
        snapshot_unix_secs: u64,
    },
}

/// 增量同步链路断裂或游标失效原因。
///
/// 嵌入 [`VolumeDelta::SyncLost`] 与 [`SourceError::CursorInvalid`]，向状态界面与日志暴露诊断依据。
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub enum SyncLostReason {
    /// USN 日志空间覆盖（Wrapped），起始 USN 已被系统回收。
    JournalWrapped,
    /// USN Journal 实例 ID 改变或被重建。
    JournalIdChanged,
    /// 文件系统监听事件队列溢出导致事件丢失。
    EventOverflow,
    /// 索引内部检测到结构环路或严重一致性漂移。
    StructuralCorruption,
    /// 游标不匹配或其它数据源特定断链原因说明。
    Other(String),
}

/// 平台无关的卷级增量变更事件，由监听数据源产出并由 [`crate::VolumeIndex::apply_delta`] 消费。
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub enum VolumeDelta {
    /// 新增或全量更新条目（包含属性、父目录与元数据的最新快照）。
    Upsert(EntryRecord),
    /// 从索引中移除指定 [`EntryId`] 及其硬链接链；若目录尚含子项则安全转入孤儿区。
    Remove {
        /// 被移除条目的稳定标识。
        #[serde(default)]
        entry_id: EntryId,
    },
    /// 重命名条目或将其在同卷内移动到新的父目录下（保持子目录树结构 $O(1)$ 更新）。
    Rename {
        /// 被移动或重命名条目的稳定标识。
        #[serde(default)]
        entry_id: EntryId,
        /// 移动后的新父目录 [`EntryId`]。
        #[serde(default)]
        new_parent_id: EntryId,
        /// 新的文件名或目录名。
        #[serde(default)]
        new_name: CompactName,
    },
    /// 全量对账某个文件的多硬链接名称列表，替换索引中该文件的链接链。
    HardLinkReconcile {
        /// 目标文件的稳定标识。
        #[serde(default)]
        entry_id: EntryId,
        /// 完整 `(父目录ID, 链接名)` 集合；为空表示文件已不存在并从索引移除。
        #[serde(default)]
        links: Vec<(EntryId, CompactName)>,
    },
    /// 增量事件流出现断层或日志失效，指示索引将状态置为 [`VolumeStatus::Rescanning`] 并要求重建。
    SyncLost {
        /// 断链原因。
        reason: SyncLostReason,
    },
}

/// 单个索引卷的生命周期同步状态。
///
/// 由 [`crate::VolumeIndex`] 维护，并被 [`crate::proto::VolumeStatusSummary`] 与查询完整性检查消费。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub enum VolumeStatus {
    /// 首次全量引导扫描进行中；此时查询结果仅覆盖已扫描部分且标记 `incomplete = true`。
    #[default]
    Bootstrapping,
    /// 正在从持久化快照恢复索引结构；恢复结束并追平增量前视为不完整。
    RecoveringSnapshot,
    /// 索引已完成同步并与数据源保持实时增量追平；查询结果完整。
    InSync,
    /// 同步断链或手动触发重扫期间；旧索引仍服务查询但响应标记 `incomplete = true`。
    Rescanning,
    /// 数据源打开或增量同步发生不可恢复失败，附带人类可读错误原因。
    Failed(String),
}

/// 数据源引导扫描与增量监听操作可能返回的错误。
///
/// 由 [`BootstrapStream`] 在引导阶段边界返回。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    /// 目标卷或根目录不存在、卸载或不可访问。
    #[error("数据源路径或卷不可访问: {0}")]
    Unavailable(String),
    /// 缺少访问原始卷或受保护目录的系统权限。
    #[error("权限不足: {0}")]
    PermissionDenied(String),
    /// 增量同步游标失效，必须执行全量引导重建。
    #[error("同步游标已失效: {0:?}")]
    CursorInvalid(SyncLostReason),
    /// 底层 I/O 错误或监听通道意外断开。
    #[error("数据源底层异常: {0}")]
    Io(String),
}

/// 全量引导流的单个批次，包含若干 [`EntryRecord`] 与累计估算总量。
///
/// 由 [`BootstrapStream::next_batch`] 返回以控制单次写入锁定时间与内存峰值。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootstrapBatch {
    /// 本批次扫描到的条目列表。
    pub records: Vec<EntryRecord>,
    /// 数据源估算的总条目数；未知时为 `None`。
    pub estimated_total: Option<u64>,
}

/// 全量引导扫描数据流抽象，按批产出条目并在结束时返回初始 [`SyncCursor`]。
///
/// 由本地或守护进程引导器构造，由索引调度器驱动消费。
pub trait BootstrapStream: Send {
    /// 拉取下一批引导记录；返回 `Ok(None)` 表示枚举结束，此后可调用 [`Self::into_cursor`]。
    ///
    /// # 错误
    /// 当底层卷读取失败或被外部中止时返回 [`SourceError`]。
    fn next_batch(&mut self) -> Result<Option<BootstrapBatch>, SourceError>;

    /// 在引导流结束后消费流对象，产出卷根 [`EntryId`] 与用于衔接增量监听的初始 [`SyncCursor`]。
    ///
    /// # 错误
    /// 若引导未正常完成或游标获取失败则返回 [`SourceError`]。
    fn into_cursor(self: Box<Self>) -> Result<(EntryId, SyncCursor), SourceError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VolumeIndex;
    use crate::proto::SortMode;
    use crate::query::QuerySpec;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    #[test]
    fn volume_key_hex_roundtrip_and_sync_cursor_bincode_roundtrip() {
        let key = VolumeKey::from_bytes([
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ]);
        let hex = key.to_hex();
        assert_eq!(hex, "0123456789abcdeffedcba9876543210");
        assert_eq!(VolumeKey::from_hex(&hex), Some(key));
        assert_eq!(VolumeKey::from_hex("bad"), None);

        let ntfs_cursor = SyncCursor::NtfsUsn {
            volume_serial: 0xDEAD_BEEF,
            journal_id: 42,
            next_usn: 8192,
        };
        let encoded = bincode_next::encode_to_vec(ntfs_cursor, bincode_next::config::standard())
            .expect("encode ntfs cursor");
        let (decoded, _): (SyncCursor, usize) =
            bincode_next::decode_from_slice(&encoded, bincode_next::config::standard())
                .expect("decode ntfs cursor");
        assert_eq!(decoded, ntfs_cursor);

        let local_cursor = SyncCursor::LocalWatch {
            roots_hash: [0x5A; 32],
            snapshot_unix_secs: 1_765_000_000,
        };
        let json = serde_json::to_string(&local_cursor).expect("serialize cursor");
        let back: SyncCursor = serde_json::from_str(&json).expect("deserialize cursor");
        assert_eq!(back, local_cursor);
    }

    #[test]
    fn volume_index_applies_source_agnostic_upsert_rename_remove_and_sync_lost() {
        // 1. 引导 3 条不依赖 NTFS 的合成 EntryRecord（根目录 id=1 + 两个文件 id=2, 3）。
        let mut idx = VolumeIndex::with_root(EntryId(1));
        idx.set_mount_prefix(r"D:\");
        let records = vec![
            EntryRecord {
                entry_id: EntryId(1),
                parent_id: EntryId(0),
                name: CompactName::from_utf8(""),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(2),
                parent_id: EntryId(1),
                name: CompactName::from_utf8("notes.txt"),
                is_dir: false,
                size: Some(512),
                modified_ft: Some(133_500_000_000_000_000),
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(3),
                parent_id: EntryId(1),
                name: CompactName::from_utf8("draft.pdf"),
                is_dir: false,
                size: Some(2048),
                modified_ft: Some(133_500_000_000_000_000),
                attributes: None,
            },
        ];
        idx.apply_bootstrap(&records, None);
        assert_eq!(idx.status(), &VolumeStatus::InSync);

        // 2. 重命名 id=2 为 report.pdf，移除 id=3。
        idx.apply_delta(VolumeDelta::Rename {
            entry_id: EntryId(2),
            new_parent_id: EntryId(1),
            new_name: CompactName::from_utf8("report.pdf"),
        });
        idx.apply_delta(VolumeDelta::Remove {
            entry_id: EntryId(3),
        });

        let cancel = AtomicBool::new(false);
        let req = QuerySpec {
            raw_query: "ext:pdf".to_string(),
            offset: 0,
            limit: Some(10),
            sort_mode: SortMode::LauncherRelevance,
            ..QuerySpec::default()
        };
        let out = idx.query(&req, &cancel, Duration::from_secs(5));
        assert!(!out.incomplete);
        assert_eq!(out.total_matched, 1);
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].path, r"D:\report.pdf");
        assert_eq!(out.hits[0].name, "report.pdf");
        assert!(!out.hits[0].matched_via_pinyin);

        // 3. 注入 SyncLost，确认卷进入 Rescanning 且查询返回 incomplete = true。
        idx.apply_delta(VolumeDelta::SyncLost {
            reason: SyncLostReason::JournalWrapped,
        });
        assert_eq!(idx.status(), &VolumeStatus::Rescanning);
        let out_after_loss = idx.query(&req, &cancel, Duration::from_secs(5));
        assert!(out_after_loss.incomplete);
        assert_eq!(out_after_loss.total_matched, 1);
    }
}
