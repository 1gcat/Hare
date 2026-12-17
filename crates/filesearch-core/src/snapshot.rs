//! 平台无关的卷索引磁盘原子快照持久化与完整性校验加载模块。
//!
//! 物理文件格式：
//! `[magic: 4B][format_version: u32 LE][payload_blake3: 32B][header_len: u32 LE][bincode header][zstd compressed VolumeIndex flat arrays]`
//!
//! - `payload_blake3` 显式覆盖变长 `bincode header`（含 [`SyncCursor`]、`entry_count`、
//!   `mount_prefix`、`root_entry_id` 及长度边界）与紧随其后的 `zstd` 压缩体（即偏移 `44..` 的全部字节）；
//! - 写入采用同目录唯一 `.tmp` 文件 → `flush()` + `sync_all()` → 原子 `rename` 覆盖目标；
//! - 加载在解析任何索引数据前严格校验文件体积上限、魔数、版本号、BLAKE3 摘要、解压上限与全部内部数组边界。

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Cursor, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bincode_next::{Decode, Encode};

use crate::index::VolumeIndex;
use crate::index::volume::{VolumeSnapshotOwned, VolumeSnapshotRef};
use crate::source::{EntryId, SyncCursor};

/// 快照文件魔数（`"ZLFS"`）。
pub const SNAPSHOT_MAGIC: [u8; 4] = *b"ZLFS";
/// 当前支持的快照二进制格式版本号。
pub const FORMAT_VERSION: u32 = 1;
/// 默认 `zstd` 压缩级别（后台异步保存）。
pub const DEFAULT_COMPRESSION_LEVEL: i32 = 3;
/// 快速 `zstd` 压缩级别（关机预算受限落盘）。
pub const FAST_COMPRESSION_LEVEL: i32 = 1;

/// 固定前置头长度：`magic (4B) + format_version (4B) + payload_blake3 (32B) + header_len (4B)`。
const FIXED_HEADER_LEN: usize = 4 + 4 + 32 + 4;
/// 变长 `bincode` 头部最大允许字节数（1 MiB）。
const MAX_HEADER_BYTES: usize = 1024 * 1024;
/// 流式分块压缩单块大小（256 KiB），便于关机取消令牌及时介入。
const COMPRESS_CHUNK_BYTES: usize = 256 * 1024;
/// 未压缩快照载荷的最大安全上限（防 zip-bomb）。
#[cfg(target_pointer_width = "64")]
const MAX_BINCODE_PAYLOAD_BYTES: usize = 2 * 1024 * 1024 * 1024;
#[cfg(not(target_pointer_width = "64"))]
const MAX_BINCODE_PAYLOAD_BYTES: usize = 512 * 1024 * 1024;

/// 同进程内 `.tmp` 临时文件防冲突单调序号。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 磁盘快照持久化与校验加载可能返回的错误类型。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    /// 快照文件不存在。
    #[error("快照文件不存在: {0}")]
    NotFound(String),
    /// 快照文件大小超过 `max_bytes` 限制。
    #[error("快照文件体积超出允许上限")]
    TooLarge,
    /// 快照格式版本号不受当前版本支持。
    #[error("不支持的快照格式版本: {0}")]
    UnsupportedVersion(u32),
    /// 快照 BLAKE3 校验和不匹配。
    #[error("快照校验和不匹配")]
    ChecksumMismatch,
    /// 快照魔数错误、截断、解压失败、反序列化失败或内部索引不变量越界。
    #[error("快照文件已损坏: {0}")]
    Corrupted(String),
    /// 底层文件系统 I/O 错误。
    #[error("快照 I/O 错误: {0}")]
    Io(String),
}

impl From<std::io::Error> for SnapshotError {
    fn from(err: std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::NotFound {
            Self::NotFound(err.to_string())
        } else {
            Self::Io(err.to_string())
        }
    }
}

/// 快照变长头部元数据（紧跟 44 字节固定头存放并纳入 `payload_blake3` 保护范围）。
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct SnapshotHeader {
    /// 持久化时对应的卷增量游标。
    cursor: SyncCursor,
    /// 卷内有效条目计数（不含卷根与 `$LostFound`）。
    entry_count: u64,
    /// 卷挂载路径前缀（如 `C:\` 或 `/home/user`）。
    mount_prefix: String,
    /// 卷根节点稳定标识。
    root_entry_id: EntryId,
    /// 紧随其后的 `zstd` 压缩体精确字节长度。
    compressed_len: u64,
    /// 压缩前 `bincode` 扁平数组载荷精确字节长度。
    uncompressed_len: u64,
}

/// 锁外后台压缩与写入使用的未压缩快照中间载荷。
///
/// 由 [`encode_snapshot`] 在极短只读锁下捕获并释放读锁，随后交由 [`write_encoded_atomic`]
/// 在无锁状态下完成 `zstd` 压缩、哈希与原子写盘。
#[derive(Debug)]
pub struct EncodedSnapshot {
    /// 关联的增量同步游标。
    cursor: SyncCursor,
    /// 卷内有效条目总数。
    entry_count: u64,
    /// 卷挂载前缀。
    mount_prefix: String,
    /// 卷根节点标识。
    root_entry_id: EntryId,
    /// 由 `bincode_next`（定长整数模式）编码后的扁平卷索引字节流。
    payload: Vec<u8>,
}

/// 使用标准变长头配置（上限 1 MiB）编码快照头。
#[inline]
fn encode_header(header: &SnapshotHeader) -> Result<Vec<u8>, SnapshotError> {
    let cfg = bincode_next::config::standard().with_limit::<MAX_HEADER_BYTES>();
    bincode_next::encode_to_vec(header, cfg)
        .map_err(|e| SnapshotError::Corrupted(format!("快照头序列化失败: {e}")))
}

/// 使用标准变长头配置（上限 1 MiB）解码快照头。
#[inline]
fn decode_header(
    bytes: &[u8],
) -> Result<(SnapshotHeader, usize), bincode_next::error::DecodeError> {
    let cfg = bincode_next::config::standard().with_limit::<MAX_HEADER_BYTES>();
    bincode_next::decode_from_slice(bytes, cfg)
}

/// 使用定长整数配置编码卷索引扁平数组主体。
#[inline]
fn encode_body(view: &VolumeSnapshotRef<'_>) -> Result<Vec<u8>, SnapshotError> {
    let cfg = bincode_next::config::standard()
        .with_fixed_int_encoding()
        .with_limit::<MAX_BINCODE_PAYLOAD_BYTES>();
    bincode_next::encode_to_vec(view, cfg)
        .map_err(|e| SnapshotError::Corrupted(format!("快照主体序列化失败: {e}")))
}

/// 使用定长整数配置解码卷索引扁平数组主体。
#[inline]
fn decode_body(bytes: &[u8]) -> Result<(VolumeSnapshotOwned, usize), SnapshotError> {
    let cfg = bincode_next::config::standard()
        .with_fixed_int_encoding()
        .with_limit::<MAX_BINCODE_PAYLOAD_BYTES>();
    bincode_next::decode_from_slice(bytes, cfg)
        .map_err(|e| SnapshotError::Corrupted(format!("快照主体解码失败: {e}")))
}

/// 根据文件上限推导默认的解压输出字节上限，兼顾高压缩比小快照与超大卷防 zip-bomb 保护。
fn default_max_decompressed(max_bytes: u64) -> u64 {
    max_bytes
        .saturating_mul(32)
        .max(64 * 1024 * 1024)
        .min(MAX_BINCODE_PAYLOAD_BYTES as u64)
}

/// 检查 `body` 是否构成至少一个完整无截断的 `zstd` 帧，用于区分中途截断与单字节位翻转。
fn is_complete_zstd_frame(body: &[u8]) -> bool {
    matches!(
        zstd::zstd_safe::find_frame_compressed_size(body),
        Ok(frame_len) if frame_len == body.len()
    )
}

/// 在只读借用期间把 [`SyncCursor`] 与 [`VolumeIndex`] 编码为锁外可写出的 [`EncodedSnapshot`]。
///
/// 本函数不执行 `zstd` 压缩与任何磁盘 I/O，调用方可在返回后立即释放索引读锁。
///
/// # 错误
/// 当 `bincode_next` 序列化失败或未压缩体积超过允许上限时返回 [`SnapshotError`]。
pub fn encode_snapshot(
    cursor: &SyncCursor,
    index: &VolumeIndex,
) -> Result<EncodedSnapshot, SnapshotError> {
    let view: VolumeSnapshotRef<'_> = index.as_snapshot();
    let payload = encode_body(&view)?;
    Ok(EncodedSnapshot {
        cursor: *cursor,
        entry_count: index.entry_count(),
        mount_prefix: index.mount_prefix().to_string(),
        root_entry_id: index.root_entry_id(),
        payload,
    })
}

/// 将 [`EncodedSnapshot`] 以指定 `zstd` 压缩级别分块压缩并原子落盘至 `path`。
///
/// 写入流程：同目录创建唯一 `.tmp` 文件 → `flush()` + `sync_all()` → 原子 `rename` 覆盖 `path`。
/// 若在压缩或落盘完成前检测到 `cancel == true`，将清理临时文件并安全返回 `Ok(false)`，绝不破坏已有快照。
///
/// # 错误
/// 当压缩、路径解析、文件写入或原子替换失败时返回 [`SnapshotError`]。
pub fn write_encoded_atomic(
    path: &Path,
    encoded: &EncodedSnapshot,
    compression_level: i32,
    cancel: Option<&AtomicBool>,
) -> Result<bool, SnapshotError> {
    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if is_cancelled() {
        return Ok(false);
    }

    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), compression_level)
        .map_err(|e| SnapshotError::Io(format!("初始化 zstd 编码器失败: {e}")))?;
    for chunk in encoded.payload.chunks(COMPRESS_CHUNK_BYTES) {
        if is_cancelled() {
            return Ok(false);
        }
        encoder
            .write_all(chunk)
            .map_err(|e| SnapshotError::Io(format!("zstd 压缩写入失败: {e}")))?;
    }
    if is_cancelled() {
        return Ok(false);
    }
    let compressed = encoder
        .finish()
        .map_err(|e| SnapshotError::Io(format!("结束 zstd 压缩帧失败: {e}")))?;
    if is_cancelled() {
        return Ok(false);
    }

    let header = SnapshotHeader {
        cursor: encoded.cursor,
        entry_count: encoded.entry_count,
        mount_prefix: encoded.mount_prefix.clone(),
        root_entry_id: encoded.root_entry_id,
        compressed_len: compressed.len() as u64,
        uncompressed_len: encoded.payload.len() as u64,
    };
    let header_bytes = encode_header(&header)?;
    let header_len = u32::try_from(header_bytes.len())
        .map_err(|_| SnapshotError::Corrupted("快照头长度超过 u32 上限".into()))?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(&header_bytes);
    hasher.update(&compressed);
    let digest = hasher.finalize();

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let file_name = path
        .file_name()
        .ok_or_else(|| SnapshotError::Corrupted("快照路径缺少文件名".into()))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        "{}.{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id(),
        seq
    );
    let tmp_path = path.with_file_name(tmp_name);

    let write_result = (|| -> Result<bool, SnapshotError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        let mut writer = BufWriter::new(file);
        writer.write_all(&SNAPSHOT_MAGIC)?;
        writer.write_all(&FORMAT_VERSION.to_le_bytes())?;
        writer.write_all(digest.as_bytes())?;
        writer.write_all(&header_len.to_le_bytes())?;
        writer.write_all(&header_bytes)?;
        writer.write_all(&compressed)?;
        writer.flush()?;
        let file = writer
            .into_inner()
            .map_err(|e| SnapshotError::Io(e.into_error().to_string()))?;
        file.sync_all()?;
        drop(file);

        if is_cancelled() {
            return Ok(false);
        }
        std::fs::rename(&tmp_path, path)?;
        Ok(true)
    })();

    match write_result {
        Ok(true) => Ok(true),
        Ok(false) => {
            let _ = std::fs::remove_file(&tmp_path);
            Ok(false)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

/// 将 [`SyncCursor`] 与 [`VolumeIndex`] 原子持久化至磁盘路径 `path`。
///
/// 采用「同目录唯一 `.tmp` 写入 → `flush()` + `sync_all()` → 原子 `rename` 覆盖」流程，
/// 保证在覆盖既有快照时崩溃也不会破坏原有快照。
///
/// # 错误
/// 序列化、压缩或磁盘原子写入失败时返回 [`SnapshotError`]。
pub fn save_atomic(
    path: &Path,
    cursor: &SyncCursor,
    index: &VolumeIndex,
) -> Result<(), SnapshotError> {
    let encoded = encode_snapshot(cursor, index)?;
    let _ = write_encoded_atomic(path, &encoded, DEFAULT_COMPRESSION_LEVEL, None)?;
    Ok(())
}

/// 从磁盘加载并完整校验快照文件，直接还原 [`SyncCursor`] 与 [`VolumeIndex`]（无逐条重插/折叠）。
///
/// - `path`：快照文件路径；
/// - `max_bytes`：允许读取的压缩文件体积上限，超出返回 [`SnapshotError::TooLarge`]。
///
/// # 错误
/// 文件缺失返回 [`SnapshotError::NotFound`]，超限返回 [`SnapshotError::TooLarge`]，
/// 版本不匹配返回 [`SnapshotError::UnsupportedVersion`]，校验失败返回 [`SnapshotError::ChecksumMismatch`]，
/// 魔数/截断/解压/解码/内部边界异常返回 [`SnapshotError::Corrupted`]。
pub fn load_verified(
    path: &Path,
    max_bytes: u64,
) -> Result<(SyncCursor, VolumeIndex), SnapshotError> {
    load_verified_with_limits(path, max_bytes, default_max_decompressed(max_bytes))
}

/// 带显式解压上限的快照验证加载入口，用于防止恶意构造的 zip-bomb 耗尽内存。
///
/// # 错误
/// 除遵循 [`load_verified`] 的全部校验规则外，当解压后字节数超过 `max_decompressed_bytes` 时返回
/// [`SnapshotError::Corrupted`]。
pub fn load_verified_with_limits(
    path: &Path,
    max_bytes: u64,
    max_decompressed_bytes: u64,
) -> Result<(SyncCursor, VolumeIndex), SnapshotError> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len > max_bytes {
        return Err(SnapshotError::TooLarge);
    }

    let cap = usize::try_from(file_len).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if (bytes.len() as u64) > max_bytes {
        return Err(SnapshotError::TooLarge);
    }

    decode_verified_bytes(&bytes, max_decompressed_bytes)
}

/// 对已读入内存的完整快照字节切片执行全量校验、解压与结构化还原。
fn decode_verified_bytes(
    bytes: &[u8],
    max_decompressed_bytes: u64,
) -> Result<(SyncCursor, VolumeIndex), SnapshotError> {
    if bytes.len() >= 4 && bytes[..4] != SNAPSHOT_MAGIC {
        return Err(SnapshotError::Corrupted("无效快照魔数".into()));
    }
    if bytes.len() >= 8 {
        let version = u32::from_le_bytes(bytes[4..8].try_into().expect("4-byte version"));
        if version != FORMAT_VERSION {
            return Err(SnapshotError::UnsupportedVersion(version));
        }
    }
    if bytes.len() < FIXED_HEADER_LEN {
        return Err(SnapshotError::Corrupted("快照固定头被截断".into()));
    }

    let expected_hash: [u8; 32] = bytes[8..40].try_into().expect("32-byte blake3");
    let header_len =
        u32::from_le_bytes(bytes[40..44].try_into().expect("4-byte header_len")) as usize;
    if header_len > MAX_HEADER_BYTES {
        return Err(SnapshotError::Corrupted(format!(
            "快照变长头长度超限: {header_len}"
        )));
    }
    let Some(header_end) = FIXED_HEADER_LEN.checked_add(header_len) else {
        return Err(SnapshotError::Corrupted("快照变长头偏移溢出".into()));
    };
    if header_end > bytes.len() {
        return Err(SnapshotError::Corrupted("快照变长头被截断".into()));
    }

    let actual_hash = blake3::hash(&bytes[FIXED_HEADER_LEN..]);
    if actual_hash.as_bytes() != &expected_hash {
        let header_slice = &bytes[FIXED_HEADER_LEN..header_end];
        let body_slice = &bytes[header_end..];
        if let Ok((hdr, consumed)) = decode_header(header_slice)
            && consumed == header_len
            && (body_slice.len() as u64) < hdr.compressed_len
            && !is_complete_zstd_frame(body_slice)
        {
            return Err(SnapshotError::Corrupted("快照压缩体被截断".into()));
        }
        return Err(SnapshotError::ChecksumMismatch);
    }

    let header_slice = &bytes[FIXED_HEADER_LEN..header_end];
    let body_slice = &bytes[header_end..];
    let (hdr, consumed) = decode_header(header_slice)
        .map_err(|e| SnapshotError::Corrupted(format!("快照头解码失败: {e}")))?;
    if consumed != header_len {
        return Err(SnapshotError::Corrupted("快照头存在未消费尾部字节".into()));
    }
    if (body_slice.len() as u64) != hdr.compressed_len {
        return Err(SnapshotError::Corrupted(
            "快照压缩体长度与头声明不符".into(),
        ));
    }
    if hdr.uncompressed_len > max_decompressed_bytes {
        return Err(SnapshotError::Corrupted(format!(
            "快照声明解压体积超限: {} > {}",
            hdr.uncompressed_len, max_decompressed_bytes
        )));
    }

    let decoder = zstd::stream::read::Decoder::new(Cursor::new(body_slice))
        .map_err(|e| SnapshotError::Corrupted(format!("初始化 zstd 解压器失败: {e}")))?;
    let init_cap = usize::try_from(hdr.uncompressed_len)
        .unwrap_or(0)
        .min(64 * 1024 * 1024);
    let mut decompressed = Vec::with_capacity(init_cap);
    decoder
        .take(max_decompressed_bytes.saturating_add(1))
        .read_to_end(&mut decompressed)
        .map_err(|e| SnapshotError::Corrupted(format!("zstd 解压失败: {e}")))?;
    if (decompressed.len() as u64) > max_decompressed_bytes {
        return Err(SnapshotError::Corrupted(
            "快照实际解压体积超出防 zip-bomb 上限".into(),
        ));
    }
    if (decompressed.len() as u64) != hdr.uncompressed_len {
        return Err(SnapshotError::Corrupted(
            "快照实际解压体积与头声明不一致".into(),
        ));
    }

    let (payload, payload_consumed) = decode_body(&decompressed)?;
    if payload_consumed != decompressed.len() {
        return Err(SnapshotError::Corrupted(
            "快照主体存在未消费尾部字节".into(),
        ));
    }

    let index = VolumeIndex::from_snapshot(payload, hdr.mount_prefix, hdr.cursor)
        .map_err(SnapshotError::Corrupted)?;
    if index.root_entry_id() != hdr.root_entry_id {
        return Err(SnapshotError::Corrupted(
            "快照根 EntryId 与头声明不符".into(),
        ));
    }
    if index.entry_count() != hdr.entry_count {
        return Err(SnapshotError::Corrupted("快照条目数与头声明不符".into()));
    }

    Ok((hdr.cursor, index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Column;
    use crate::proto::SortMode;
    use crate::query::QuerySpec;
    use crate::source::{CompactName, EntryId, EntryRecord, VolumeDelta};
    use std::time::Duration;
    use tempfile::TempDir;

    fn build_sample_index(file_count: usize) -> (SyncCursor, VolumeIndex) {
        let root_id = EntryId(0x0005_0000_0000_0005);
        let mut idx = VolumeIndex::with_root(root_id);
        idx.set_mount_prefix(r"D:\");
        idx.set_column(Column::Attributes, true);
        idx.set_folder_sizes(true);

        let mut records = Vec::with_capacity(file_count + 20);
        records.push(EntryRecord {
            entry_id: root_id,
            parent_id: EntryId(0),
            name: CompactName::from_utf8(""),
            is_dir: true,
            size: None,
            modified_ft: Some(133_500_000_000_000_000),
            attributes: Some(0x10),
        });

        let dirs = 10usize;
        for d in 0..dirs {
            let dir_id = EntryId(0x0001_0000_0000_0000 | (100 + d as u64));
            let parent_id = if d < 5 {
                root_id
            } else {
                EntryId(0x0001_0000_0000_0000 | (100 + (d % 5) as u64))
            };
            records.push(EntryRecord {
                entry_id: dir_id,
                parent_id,
                name: CompactName::from_utf8(format!("Folder_{d}_模块")),
                is_dir: true,
                size: None,
                modified_ft: Some(133_500_000_000_000_000 + d as i64),
                attributes: Some(0x10),
            });
        }

        for i in 0..file_count {
            let parent_d = i % dirs;
            let parent_id = EntryId(0x0001_0000_0000_0000 | (100 + parent_d as u64));
            let ext = match i % 4 {
                0 => "rs",
                1 => "txt",
                2 => "pdf",
                _ => "log",
            };
            records.push(EntryRecord {
                entry_id: EntryId(0x0002_0000_0000_0000 | (1000 + i as u64)),
                parent_id,
                name: CompactName::from_utf8(format!("item_{i:04}_Report.{ext}")),
                is_dir: false,
                size: Some((i as u64 + 1) * 128),
                modified_ft: Some(133_600_000_000_000_000 + i as i64 * 10_000),
                attributes: Some(0x20),
            });
        }

        let cursor = SyncCursor::NtfsUsn {
            volume_serial: 0xDEAD_BEEF_CAFE_BABE,
            journal_id: 4242,
            next_usn: 987_654_321,
        };
        idx.apply_bootstrap(&records, Some(cursor));
        idx.settle_column(Column::Attributes);
        // 额外施加实时增量（重命名 + 删除 + 新增）确保支持包含墓碑槽与未排序名次的运行期索引。
        idx.apply_delta(VolumeDelta::Rename {
            entry_id: EntryId(0x0002_0000_0000_0000 | 1000),
            new_parent_id: EntryId(0x0001_0000_0000_0000 | 101),
            new_name: CompactName::from_utf8("Renamed_Report.pdf"),
        });
        idx.apply_delta(VolumeDelta::Remove {
            entry_id: EntryId(0x0002_0000_0000_0000 | 1001),
        });
        (cursor, idx)
    }

    #[test]
    fn snapshot_roundtrips_volume_index_and_cursor() {
        let tmp = TempDir::new().expect("create tempdir");
        let snap_path = tmp.path().join("vol_test.zlfs.zst");
        let (cursor, index) = build_sample_index(1_000);

        save_atomic(&snap_path, &cursor, &index).expect("save_atomic initial");
        // 验证在目标文件已存在时重复原子覆盖写入在 Windows 上同样正常完成。
        save_atomic(&snap_path, &cursor, &index).expect("save_atomic overwrite");

        let (loaded_cursor, loaded_index) =
            load_verified(&snap_path, 64 * 1024 * 1024).expect("load_verified");

        assert_eq!(loaded_cursor, cursor);
        assert_eq!(loaded_index.cursor(), Some(cursor));
        assert_eq!(loaded_index.mount_prefix(), index.mount_prefix());
        assert_eq!(loaded_index.root_entry_id(), index.root_entry_id());
        assert_eq!(loaded_index.entry_count(), index.entry_count());
        assert!(loaded_index.dir_index_matches_rebuild());
        assert!(loaded_index.child_chains_match_rebuild());
        assert!(loaded_index.name_chains_match_rebuild());
        assert!(loaded_index.name_order_matches_rebuild());
        assert!(loaded_index.name_refcounts_match_chains());

        let cancel = AtomicBool::new(false);
        for query in [
            "ext:pdf",
            "report",
            "folder_3",
            "renamed_report",
            "sort:size item_05",
        ] {
            let req = QuerySpec {
                raw_query: query.to_string(),
                offset: 0,
                limit: Some(25),
                sort_mode: SortMode::Explicit,
                ..QuerySpec::default()
            };
            let orig_out = index.query(&req, &cancel, Duration::from_secs(5));
            let load_out = loaded_index.query(&req, &cancel, Duration::from_secs(5));
            assert_eq!(load_out.incomplete, orig_out.incomplete, "query={query}");
            assert_eq!(
                load_out.total_matched, orig_out.total_matched,
                "query={query}"
            );
            assert_eq!(load_out.hits, orig_out.hits, "query={query}");
        }
    }

    #[test]
    fn snapshot_rejects_bit_flip_truncation_and_wrong_version() {
        let tmp = TempDir::new().expect("create tempdir");
        let snap_path = tmp.path().join("vol_corrupt.zlfs.zst");
        let (cursor, index) = build_sample_index(200);
        save_atomic(&snap_path, &cursor, &index).expect("save baseline snapshot");

        let baseline = std::fs::read(&snap_path).expect("read baseline snapshot");
        assert!(baseline.len() > FIXED_HEADER_LEN);
        assert_eq!(&baseline[..4], &SNAPSHOT_MAGIC);
        let header_len = u32::from_le_bytes(baseline[40..44].try_into().unwrap()) as usize;
        let body_start = FIXED_HEADER_LEN + header_len;
        assert!(body_start < baseline.len());

        // 1. 翻转压缩体与变长头内任意单字节均返回 ChecksumMismatch
        let mut flipped = baseline.clone();
        let mid_body = body_start + (baseline.len() - body_start) / 2;
        flipped[mid_body] ^= 0x01;
        let flip_path = tmp.path().join("flipped.zlfs.zst");
        std::fs::write(&flip_path, &flipped).expect("write flipped");
        assert_eq!(
            load_verified(&flip_path, 64 * 1024 * 1024).err(),
            Some(SnapshotError::ChecksumMismatch)
        );

        // 覆盖检查变长头与压缩体首尾及抽样位置，确保任何单字节篡改都触发 ChecksumMismatch
        for pos in [
            FIXED_HEADER_LEN,
            FIXED_HEADER_LEN + header_len / 2,
            body_start,
            baseline.len() - 1,
        ] {
            let mut probe = baseline.clone();
            probe[pos] ^= 0x80;
            assert_eq!(
                decode_verified_bytes(&probe, 64 * 1024 * 1024).err(),
                Some(SnapshotError::ChecksumMismatch),
                "flip at offset {pos}"
            );
        }

        // 2. 在压缩体中部（以及尾部前 1 字节、变长头中部）截断文件 -> Err(SnapshotError::Corrupted(_))
        for cut in [
            12,
            FIXED_HEADER_LEN + header_len / 2,
            body_start + (baseline.len() - body_start) / 2,
            baseline.len() - 1,
        ] {
            let mut truncated = baseline.clone();
            truncated.truncate(cut);
            let trunc_path = tmp.path().join(format!("truncated_{cut}.zlfs.zst"));
            std::fs::write(&trunc_path, &truncated).expect("write truncated");
            assert!(
                matches!(
                    load_verified(&trunc_path, 64 * 1024 * 1024),
                    Err(SnapshotError::Corrupted(_))
                ),
                "truncate at {cut}"
            );
        }

        // 3. 篡改 FORMAT_VERSION 为 999 -> Err(SnapshotError::UnsupportedVersion(999))
        let mut bad_ver = baseline.clone();
        bad_ver[4..8].copy_from_slice(&999u32.to_le_bytes());
        let ver_path = tmp.path().join("bad_ver.zlfs.zst");
        std::fs::write(&ver_path, &bad_ver).expect("write bad version");
        assert_eq!(
            load_verified(&ver_path, 64 * 1024 * 1024).err(),
            Some(SnapshotError::UnsupportedVersion(999))
        );

        // 4. 文件体积超出 max_bytes -> Err(SnapshotError::TooLarge)
        assert_eq!(
            load_verified(&snap_path, (baseline.len() as u64).saturating_sub(1)).err(),
            Some(SnapshotError::TooLarge)
        );

        // 5. 魔数篡改 -> Err(SnapshotError::Corrupted(_))
        let mut bad_magic = baseline.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            decode_verified_bytes(&bad_magic, 64 * 1024 * 1024),
            Err(SnapshotError::Corrupted(_))
        ));

        // 6. 解压防 zip-bomb 上限拦截
        assert!(matches!(
            load_verified_with_limits(&snap_path, 64 * 1024 * 1024, 64),
            Err(SnapshotError::Corrupted(_))
        ));

        // 7. 穷举校验：对紧凑样本快照的头部+主体每个字节位翻转都返回 ChecksumMismatch，任意位置截断都返回 Corrupted
        let (small_cursor, small_index) = build_sample_index(12);
        let small_path = tmp.path().join("small.zlfs.zst");
        save_atomic(&small_path, &small_cursor, &small_index).expect("save small");
        let small = std::fs::read(&small_path).expect("read small");
        for pos in FIXED_HEADER_LEN..small.len() {
            let mut probe = small.clone();
            probe[pos] ^= 0x01;
            assert_eq!(
                decode_verified_bytes(&probe, 64 * 1024 * 1024).err(),
                Some(SnapshotError::ChecksumMismatch),
                "exhaustive flip at offset {pos}"
            );
        }
        for cut in 0..small.len() {
            let truncated = &small[..cut];
            assert!(
                matches!(
                    decode_verified_bytes(truncated, 64 * 1024 * 1024),
                    Err(SnapshotError::Corrupted(_))
                ),
                "exhaustive truncate at len {cut}"
            );
        }
    }

    #[test]
    fn snapshot_rejects_forged_corrupt_internal_indices_without_panic() {
        let (cursor, index) = build_sample_index(20);
        let encoded = encode_snapshot(&cursor, &index).expect("encode baseline");
        let (mut owned, consumed) = decode_body(&encoded.payload).expect("decode baseline payload");
        assert_eq!(consumed, encoded.payload.len());

        // 篡改内部数组不变量（如越界的 root 索引），验证恢复路径干净报错绝不 panic。
        owned.set_root_for_test(999_999);
        assert!(VolumeIndex::from_snapshot(owned, r"D:\".to_string(), cursor).is_err());

        // 使用 `LocalWatch` 游标验证全字节往返同样不丢失字段。
        let local_cursor = SyncCursor::LocalWatch {
            roots_hash: [0xAB; 32],
            snapshot_unix_secs: 1_765_000_000,
        };
        let tmp = TempDir::new().expect("create tempdir");
        let local_path = tmp.path().join("local.zlfs.zst");
        save_atomic(&local_path, &local_cursor, &index).expect("save local snapshot");
        let (got_cursor, got_idx) = load_verified(&local_path, 64 * 1024 * 1024).expect("load");
        assert_eq!(got_cursor, local_cursor);
        assert_eq!(got_idx.entry_count(), index.entry_count());

        // 构造超过内部解压上限的虚假解压载荷声明（伪造合法 BLAKE3）测试 zip-bomb 拦截
        let forged_body = zstd::stream::encode_all(&vec![0u8; 4096][..], 3).unwrap();
        let forged_hdr = SnapshotHeader {
            cursor,
            entry_count: 0,
            mount_prefix: r"D:\".to_string(),
            root_entry_id: index.root_entry_id(),
            compressed_len: forged_body.len() as u64,
            uncompressed_len: 4096,
        };
        let hdr_bytes = encode_header(&forged_hdr).unwrap();
        let mut hasher = blake3::Hasher::new();
        hasher.update(&hdr_bytes);
        hasher.update(&forged_body);
        let mut forged = Vec::new();
        forged.extend_from_slice(&SNAPSHOT_MAGIC);
        forged.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        forged.extend_from_slice(hasher.finalize().as_bytes());
        forged.extend_from_slice(&(hdr_bytes.len() as u32).to_le_bytes());
        forged.extend_from_slice(&hdr_bytes);
        forged.extend_from_slice(&forged_body);
        assert!(matches!(
            decode_verified_bytes(&forged, 1024),
            Err(SnapshotError::Corrupted(_))
        ));
    }

    #[test]
    fn snapshot_roundtrips_ranked_case_variant_after_first_variant_deleted() {
        let root_id = EntryId(0x0005_0000_0000_0005);
        let mut index = VolumeIndex::with_root(root_id);
        index.set_mount_prefix(r"C:\");
        let records = vec![
            EntryRecord {
                entry_id: root_id,
                parent_id: EntryId(0),
                name: CompactName::from_utf8(""),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(10),
                parent_id: root_id,
                name: CompactName::from_utf8("DirA"),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(11),
                parent_id: root_id,
                name: CompactName::from_utf8("DirB"),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(20),
                parent_id: EntryId(10),
                name: CompactName::from_utf8("SameCase.txt"),
                is_dir: false,
                size: Some(10),
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(21),
                parent_id: EntryId(11),
                name: CompactName::from_utf8("samecase.txt"),
                is_dir: false,
                size: Some(20),
                modified_ft: None,
                attributes: None,
            },
        ];
        let cursor = SyncCursor::NtfsUsn {
            volume_serial: 0xDEAD_BEEF,
            journal_id: 77,
            next_usn: 1234,
        };
        index.apply_bootstrap(&records, Some(cursor));
        // 删除同折叠组内的首个已排名变体，保留第二个大小写变体
        index.apply_delta(VolumeDelta::Remove {
            entry_id: EntryId(20),
        });

        let tmp = TempDir::new().expect("create tempdir");
        let snap_path = tmp.path().join("case_variant.zlfs.zst");
        save_atomic(&snap_path, &cursor, &index).expect("save snapshot");
        let (loaded_cursor, loaded_index) =
            load_verified(&snap_path, 1024 * 1024).expect("load snapshot with dead group head");
        assert_eq!(loaded_cursor, cursor);
        assert_eq!(loaded_index.entry_count(), index.entry_count());
    }

    #[test]
    fn snapshot_rejects_forged_disconnected_parent_cycle_with_empty_cycle_suspects() {
        let root_id = EntryId(0x0005_0000_0000_0005);
        let mut index = VolumeIndex::with_root(root_id);
        index.set_mount_prefix(r"C:\");
        let records = vec![
            EntryRecord {
                entry_id: root_id,
                parent_id: EntryId(0),
                name: CompactName::from_utf8(""),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(100),
                parent_id: root_id,
                name: CompactName::from_utf8("CycleA"),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(101),
                parent_id: root_id,
                name: CompactName::from_utf8("CycleB"),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
        ];
        let cursor = SyncCursor::NtfsUsn {
            volume_serial: 0xCAFE_BABE,
            journal_id: 99,
            next_usn: 555,
        };
        index.apply_bootstrap(&records, Some(cursor));

        let idx_a = index
            .live_entries()
            .find(|&e| index.entry(e).name() == b"CycleA")
            .expect("CycleA exists");
        let idx_b = index
            .live_entries()
            .find(|&e| index.entry(e).name() == b"CycleB")
            .expect("CycleB exists");

        let encoded = encode_snapshot(&cursor, &index).expect("encode baseline");
        let (mut forged, _) = decode_body(&encoded.payload).expect("decode payload");
        forged.forge_disconnected_cycle_for_test(idx_a, idx_b);

        // 未记录在 cycle_suspects 中的孤立父子环必须被拒绝（防止绕过 may_have_unpresentable）。
        let err = VolumeIndex::from_snapshot(forged, r"C:\".to_string(), cursor)
            .err()
            .expect("forged disconnected cycle with empty cycle_suspects must fail");
        assert!(
            err.contains("disconnected parent cycle"),
            "unexpected error: {err}"
        );

        // 当真实 NTFS 环已被正确记录在 cycle_suspects 中时，恢复仍应正常通过并保持 may_have_unpresentable() == true。
        let (mut tracked, _) = decode_body(&encoded.payload).expect("decode payload");
        tracked.forge_disconnected_cycle_for_test(idx_a, idx_b);
        tracked.set_cycle_suspects_for_test(vec![idx_a]);
        let loaded = match VolumeIndex::from_snapshot(tracked, r"C:\".to_string(), cursor) {
            Ok(idx) => idx,
            Err(e) => panic!("legitimate cycle recorded in cycle_suspects must load: {e}"),
        };
        assert!(loaded.may_have_unpresentable());
    }
}
