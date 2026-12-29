//! 平台无关的卷索引磁盘原子快照持久化与完整性校验加载模块（v2 双向流式格式）。
//!
//! 物理文件格式（`FORMAT_VERSION = 2`，不保留 v1 兼容分支，遇到 v1 返回 `UnsupportedVersion(1)`）：
//! ```text
//! [magic: "ZLFS" (4B)]
//! [format_version: u32 LE = 2 (4B)]
//! [header_len: u32 LE (4B)]                  // 固定前置头共 12B，header_len <= 1 MiB
//! [bincode SnapshotHeaderV2 (header_len B)]  // 含 cursor, entry_count, mount_prefix, root_entry_id
//! [zstd compressed VolumeIndex flat arrays (compressed_len B)]
//! [compressed_len: u64 LE (8B)]              // 固定尾部共 48B
//! [uncompressed_len: u64 LE (8B)]
//! [file_blake3: 32B]                         // 覆盖偏移 0..(file_len - 32) 的全部字节
//! ```
//!
//! - 写侧拆分两条流式管线：
//!   - [`write_encoded_atomic`]：供在线后台与 `filesearch-local` 使用，在极短读锁 [`encode_snapshot`]
//!     释放后无锁流式分块压缩直写 `.tmp`，消除中间 `compressed Vec` 且绝不拉长读锁阻塞查询；
//!   - [`save_streaming_atomic`] / [`save_atomic`]：供停机无并发读写或单次保存场景使用，
//!     直接从 `&VolumeIndex` 经 `bincode_next::encode_into_std_write` 全链路零缓冲流式写入；
//! - 读侧 [`load_verified_with_limits`] 采用两遍流式读取（Pass 1 64 KiB 复用缓冲算 BLAKE3 + 头尾校验，
//!   Pass 2 `seek` 压缩体流式解压并直解 `VolumeSnapshotOwned`），全程零整文件 `Vec` 与零整解压 `Vec`。

use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bincode_next::{Decode, Encode};

use crate::index::VolumeIndex;
use crate::index::volume::{VolumeSnapshotOwned, VolumeSnapshotRef};
use crate::source::{EntryId, SyncCursor};

/// 快照文件魔数（`"ZLFS"`）。
pub const SNAPSHOT_MAGIC: [u8; 4] = *b"ZLFS";
/// 当前支持的快照二进制格式版本号（v2 尾部校验流式格式）。
pub const FORMAT_VERSION: u32 = 2;
/// 默认 `zstd` 压缩级别（后台异步保存）。
pub const DEFAULT_COMPRESSION_LEVEL: i32 = 3;
/// 快速 `zstd` 压缩级别（关机预算受限落盘）。
pub const FAST_COMPRESSION_LEVEL: i32 = 1;

/// 固定前置头长度：`magic (4B) + format_version (4B) + header_len (4B)`。
const FIXED_HEADER_LEN: usize = 4 + 4 + 4;
/// 固定尾部长度元数据字节数：`compressed_len (8B) + uncompressed_len (8B)`。
const TRAILER_META_LEN: usize = 8 + 8;
/// 固定尾部 BLAKE3 摘要字节数。
const TRAILER_HASH_LEN: usize = 32;
/// 固定尾部总字节数：`compressed_len (8B) + uncompressed_len (8B) + file_blake3 (32B)`。
const TRAILER_LEN: usize = TRAILER_META_LEN + TRAILER_HASH_LEN;
/// 变长 `bincode` 头部最大允许字节数（1 MiB）。
const MAX_HEADER_BYTES: usize = 1024 * 1024;
/// 流式分块压缩与取消检测步长（256 KiB），便于关机取消令牌及时介入。
const COMPRESS_CHUNK_BYTES: usize = 256 * 1024;
/// 流式读写复用缓冲尺寸（64 KiB）。
const STREAM_IO_BUF_BYTES: usize = 64 * 1024;
/// RFC 8878 标准 Zstandard 帧魔数（小端 `0xFD2FB528`）。
const ZSTD_FRAME_MAGIC: u32 = 0xFD2F_B528;
/// RFC 8878 规定的单个 zstd 块最大尺寸（128 KiB）。
const ZSTD_MAX_BLOCK_SIZE: u64 = 128 * 1024;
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

/// 快照 v2 变长头部元数据（紧跟 12 字节固定头存放并纳入文件级 `file_blake3` 完整性保护）。
///
/// 仅限本文件 (`snapshot.rs`) 内使用。压缩/解压长度已迁至固定 48 字节尾部以支持单遍流式写入。
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct SnapshotHeaderV2 {
    /// 持久化时对应的卷增量游标。
    cursor: SyncCursor,
    /// 卷内有效条目计数（不含卷根与 `$LostFound`）。
    entry_count: u64,
    /// 卷挂载路径前缀（如 `C:\` 或 `/home/user`）。
    mount_prefix: String,
    /// 卷根节点稳定标识。
    root_entry_id: EntryId,
}

/// 锁外后台流式压缩与写入使用的未压缩快照中间载荷。
///
/// 由 [`encode_snapshot`] 在极短只读锁下捕获并释放读锁，随后交由 [`write_encoded_atomic`]
/// 在无锁状态下直接流式压缩、哈希并原子写盘（不再分配完整 `compressed Vec`）。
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

/// 流式边写边算 BLAKE3 摘要并统计已写入字节数的写入适配器。
///
/// 仅限本文件 (`snapshot.rs`) 内使用，包裹 `BufWriter<File>` 承接 v2 固定头、变长头、
/// `zstd` 压缩流与 16 字节尾部长度元数据。
struct HashingWriter<W> {
    /// 底层目标写入器（通常为 `BufWriter<File>`）。
    inner: W,
    /// 增量计算的 BLAKE3 哈希器（覆盖偏移 `0..(file_len - 32)` 的全部字节）。
    hasher: blake3::Hasher,
    /// 已成功写入底层写入器的累计字节总数。
    bytes_written: u64,
}

impl<W> HashingWriter<W> {
    /// 构造包裹 `inner` 的流式哈希写入器。
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            bytes_written: 0,
        }
    }

    /// 返回迄今已写入的累计字节数。
    #[inline]
    fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// 结束 BLAKE3 计算并返回摘要及底层写入器。
    fn finish(self) -> (blake3::Hash, W) {
        (self.hasher.finalize(), self.inner)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.bytes_written = self.bytes_written.saturating_add(n as u64);
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// 具备周期性协作取消检查、未压缩上限防护与精确字节计数的流式写入适配器。
///
/// 仅限本文件 (`snapshot.rs`) 内使用，包裹 `zstd::stream::write::Encoder`，
/// 即使上游一次性写入超大字节切片也会按 [`COMPRESS_CHUNK_BYTES`] 切片检查取消令牌。
struct CancelCountingWriter<'a, W> {
    /// 底层压缩写入器。
    inner: W,
    /// 可选协作式取消标志；`None` 表示不可取消。
    cancel: Option<&'a AtomicBool>,
    /// 累计已写入的未压缩字节数（最终写入 v2 尾部的 `uncompressed_len`）。
    bytes_written: u64,
    /// 距上次检查 `cancel` 以来新写入的字节数（满 [`COMPRESS_CHUNK_BYTES`] 触发一次检查）。
    bytes_since_check: usize,
    /// 未压缩载荷允许的最大字节数（上限 [`MAX_BINCODE_PAYLOAD_BYTES`]）。
    max_bytes: u64,
    /// 是否因协作取消而中止写入。
    cancelled: bool,
    /// 是否因超出 `max_bytes` 上限而中止写入。
    limit_exceeded: bool,
}

impl<'a, W> CancelCountingWriter<'a, W> {
    /// 构造带取消检测与上限防护的计数写入器。
    fn new(inner: W, cancel: Option<&'a AtomicBool>, max_bytes: u64) -> Self {
        Self {
            inner,
            cancel,
            bytes_written: 0,
            bytes_since_check: 0,
            max_bytes,
            cancelled: false,
            limit_exceeded: false,
        }
    }

    /// 返回当前是否已收到外部取消信号。
    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancelled || self.cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// 返回是否因超出未压缩体积上限而中止。
    #[inline]
    fn limit_exceeded(&self) -> bool {
        self.limit_exceeded
    }

    /// 拆包返回底层写入器与精确写入的未压缩字节总数。
    fn into_parts(self) -> (W, u64) {
        (self.inner, self.bytes_written)
    }
}

impl<W: Write> Write for CancelCountingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.cancelled {
            return Err(std::io::Error::other("snapshot write cancelled"));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        if self.bytes_written == 0 || self.bytes_since_check >= COMPRESS_CHUNK_BYTES {
            self.bytes_since_check = 0;
            if self.is_cancelled() {
                self.cancelled = true;
                return Err(std::io::Error::other("snapshot write cancelled"));
            }
        }
        // 单次写入钳位在 COMPRESS_CHUNK_BYTES，确保大 `&[u8]` 切片也能及时响应取消。
        let chunk = if buf.len() > COMPRESS_CHUNK_BYTES {
            &buf[..COMPRESS_CHUNK_BYTES]
        } else {
            buf
        };
        if self.bytes_written.saturating_add(chunk.len() as u64) > self.max_bytes {
            self.limit_exceeded = true;
            return Err(std::io::Error::other("snapshot payload limit exceeded"));
        }
        let n = self.inner.write(chunk)?;
        self.bytes_written = self.bytes_written.saturating_add(n as u64);
        self.bytes_since_check = self.bytes_since_check.saturating_add(n);
        if self.bytes_since_check >= COMPRESS_CHUNK_BYTES {
            self.bytes_since_check = 0;
            if self.is_cancelled() {
                self.cancelled = true;
                return Err(std::io::Error::other("snapshot write cancelled"));
            }
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// 限制最大可解压字节数并精确统计已读字节数的流式读取适配器（防 zip-bomb）。
///
/// 仅限本文件 (`snapshot.rs`) 内使用，位于 `zstd::stream::read::Decoder` 与 `BufReader` 之间，
/// 确保 Pass 2 解码绝不会拉取超过 `limit` 字节的解压输出。
struct BoundedCountingReader<R> {
    /// 底层流式解压读取器。
    inner: R,
    /// 已从底层读取器成功拉取的累计字节数。
    bytes_read: u64,
    /// 允许拉取的最大字节上限（由已校验的 `uncompressed_len <= max_decompressed_bytes` 决定）。
    limit: u64,
    /// 是否在触达 `limit` 后探测到多余字节从而触发防 zip-bomb 中止。
    limit_exceeded: bool,
}

impl<R> BoundedCountingReader<R> {
    /// 构造受 `limit` 字节封顶的流式计数读取器。
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            bytes_read: 0,
            limit,
            limit_exceeded: false,
        }
    }

    /// 返回迄今已从底层拉取的字节数。
    #[inline]
    fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// 返回是否因超出上限而触发了防 zip-bomb 中止。
    #[inline]
    fn limit_exceeded(&self) -> bool {
        self.limit_exceeded
    }

    /// 拆包归还底层读取器（供解码后探测尾余字节）。
    fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read> Read for BoundedCountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.bytes_read >= self.limit {
            let mut probe = [0u8; 1];
            match self.inner.read(&mut probe)? {
                0 => return Ok(0),
                _ => {
                    self.limit_exceeded = true;
                    return Err(std::io::Error::other(
                        "decompressed snapshot exceeded limit",
                    ));
                }
            }
        }
        let remaining = self.limit - self.bytes_read;
        let max_read = buf
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..max_read])?;
        self.bytes_read = self.bytes_read.saturating_add(n as u64);
        Ok(n)
    }
}

/// 使用标准变长头配置（上限 1 MiB）编码 v2 快照头。
#[inline]
fn encode_header(header: &SnapshotHeaderV2) -> Result<Vec<u8>, SnapshotError> {
    let cfg = bincode_next::config::standard().with_limit::<MAX_HEADER_BYTES>();
    bincode_next::encode_to_vec(header, cfg)
        .map_err(|e| SnapshotError::Corrupted(format!("快照头序列化失败: {e}")))
}

/// 使用标准变长头配置（上限 1 MiB）解码 v2 快照头。
#[inline]
fn decode_header(
    bytes: &[u8],
) -> Result<(SnapshotHeaderV2, usize), bincode_next::error::DecodeError> {
    let cfg = bincode_next::config::standard().with_limit::<MAX_HEADER_BYTES>();
    bincode_next::decode_from_slice(bytes, cfg)
}

/// 使用定长整数配置将卷索引扁平数组主体编码至内存字节缓冲（供在线短锁捕获使用）。
#[inline]
fn encode_body(view: &VolumeSnapshotRef<'_>) -> Result<Vec<u8>, SnapshotError> {
    let cfg = bincode_next::config::standard()
        .with_fixed_int_encoding()
        .with_limit::<MAX_BINCODE_PAYLOAD_BYTES>();
    bincode_next::encode_to_vec(view, cfg)
        .map_err(|e| SnapshotError::Corrupted(format!("快照主体序列化失败: {e}")))
}

/// 使用定长整数配置将卷索引扁平数组主体直接流式编码至 `writer`。
#[inline]
fn encode_body_streaming<W: Write>(
    view: &VolumeSnapshotRef<'_>,
    writer: &mut W,
) -> Result<(), bincode_next::error::EncodeError> {
    let cfg = bincode_next::config::standard()
        .with_fixed_int_encoding()
        .with_limit::<MAX_BINCODE_PAYLOAD_BYTES>();
    let _ = bincode_next::encode_into_std_write(view, writer, cfg)?;
    Ok(())
}

/// 使用定长整数配置从流式读取器直接解码卷索引扁平数组主体。
#[inline]
fn decode_body_streaming<R: Read>(
    reader: &mut R,
) -> Result<VolumeSnapshotOwned, bincode_next::error::DecodeError> {
    let cfg = bincode_next::config::standard()
        .with_fixed_int_encoding()
        .with_limit::<MAX_BINCODE_PAYLOAD_BYTES>();
    bincode_next::decode_from_std_read(reader, cfg)
}

/// 仅限测试：从字节切片解码卷索引主体以构造不变量篡改用例。
#[cfg(test)]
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

/// 从 `reader` 最多读取 `buf.len()` 字节，自动忽略 `Interrupted` 并在遇 EOF 时返回实际读取字节数。
fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// 从 `reader` 精确填满 `buf`；若中途遇 EOF 则返回 `Ok(false)`，不将其误判为底层 I/O 错误。
#[inline]
fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<bool> {
    Ok(read_up_to(reader, buf)? == buf.len())
}

/// 流式解析 RFC 8878 单帧 zstd 头部与块边界，判断 `body_start..body_start+body_len`
/// 是否恰好构成一个完整无截断的 zstd 帧（零解压、零大内存分配、免疫 zip-bomb）。
///
/// 仅在 Pass 1 校验和失败且 `trailer_compressed_len != actual_body_len` 时调用，
/// 用于精确区分文件截断（含 48B 尾部截断 1..=47 字节）与 `compressed_len` 字段单字节位翻转。
fn is_complete_zstd_frame_streaming<R: Read + Seek>(
    reader: &mut R,
    body_start: u64,
    body_len: u64,
) -> Result<bool, SnapshotError> {
    // 最小合法 RFC 8878 Zstandard 帧至少为 4B 魔数 + 2B 帧头 + 3B 末块头 = 9 字节。
    if body_len < 9 {
        return Ok(false);
    }
    reader.seek(SeekFrom::Start(body_start))?;

    let mut head = [0u8; 5];
    if !read_exact_or_eof(reader, &mut head)? {
        return Ok(false);
    }
    let magic = u32::from_le_bytes(head[0..4].try_into().expect("4-byte zstd magic"));
    if magic != ZSTD_FRAME_MAGIC {
        return Ok(false);
    }

    let fhd = head[4];
    let fcs_flag = (fhd >> 6) & 0x03;
    let single_segment = ((fhd >> 5) & 0x01) != 0;
    let reserved = (fhd >> 3) & 0x01;
    let content_checksum = ((fhd >> 2) & 0x01) != 0;
    let did_flag = fhd & 0x03;
    if reserved != 0 {
        return Ok(false);
    }

    let window_desc_len: u64 = u64::from(!single_segment);
    let did_len: u64 = match did_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        _ => unreachable!(),
    };
    let fcs_len: u64 = match fcs_flag {
        0 => u64::from(single_segment),
        1 => 2,
        2 => 4,
        3 => 8,
        _ => unreachable!(),
    };

    let extra_header_len = window_desc_len + did_len + fcs_len;
    let mut pos: u64 = 5 + extra_header_len;
    if pos > body_len {
        return Ok(false);
    }
    if extra_header_len > 0 {
        reader.seek(SeekFrom::Current(extra_header_len as i64))?;
    }

    let mut block_hdr = [0u8; 3];
    loop {
        if pos.saturating_add(3) > body_len {
            return Ok(false);
        }
        if !read_exact_or_eof(reader, &mut block_hdr)? {
            return Ok(false);
        }
        let bh = u32::from_le_bytes([block_hdr[0], block_hdr[1], block_hdr[2], 0]);
        let last_block = (bh & 1) != 0;
        let block_type = (bh >> 1) & 0x03;
        let block_size = (bh >> 3) as u64;
        if block_type == 3 || block_size > ZSTD_MAX_BLOCK_SIZE {
            return Ok(false);
        }
        // RFC 8878 §3.1.1.2.2：RLE 块在流中仅占 1 字节，Raw/Compressed 块占 block_size 字节。
        let wire_payload_len = if block_type == 1 { 1 } else { block_size };
        let Some(next_pos) = pos
            .checked_add(3)
            .and_then(|p| p.checked_add(wire_payload_len))
        else {
            return Ok(false);
        };
        if next_pos > body_len {
            return Ok(false);
        }
        pos = next_pos;
        if last_block {
            break;
        }
        if wire_payload_len > 0 {
            reader.seek(SeekFrom::Current(wire_payload_len as i64))?;
        }
    }

    let checksum_len: u64 = if content_checksum { 4 } else { 0 };
    Ok(pos.checked_add(checksum_len) == Some(body_len))
}

/// 共享的 v2 流式原子落盘内核：单遍写入固定头、变长头、流式 zstd 压缩体与 48B 尾部校验帧。
///
/// 写入路径：同目录唯一 `.tmp` → `BufWriter` → `HashingWriter` → `zstd::Encoder` → `flush()` + `sync_all()` → 原子 `rename`。
/// 任意取消或错误均自动清理 `.tmp` 且绝不破坏已有目标文件。
fn write_v2_atomic_with<F>(
    path: &Path,
    header: &SnapshotHeaderV2,
    compression_level: i32,
    cancel: Option<&AtomicBool>,
    write_body: F,
) -> Result<bool, SnapshotError>
where
    F: FnOnce(
        &mut CancelCountingWriter<
            '_,
            zstd::stream::write::Encoder<'_, HashingWriter<BufWriter<File>>>,
        >,
    ) -> Result<(), SnapshotError>,
{
    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if is_cancelled() {
        return Ok(false);
    }

    let header_bytes = encode_header(header)?;
    let header_len = u32::try_from(header_bytes.len())
        .map_err(|_| SnapshotError::Corrupted("快照头长度超过 u32 上限".into()))?;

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
        let buf_writer = BufWriter::with_capacity(STREAM_IO_BUF_BYTES, file);
        let mut hashing_writer = HashingWriter::new(buf_writer);

        hashing_writer.write_all(&SNAPSHOT_MAGIC)?;
        hashing_writer.write_all(&FORMAT_VERSION.to_le_bytes())?;
        hashing_writer.write_all(&header_len.to_le_bytes())?;
        hashing_writer.write_all(&header_bytes)?;

        let body_start = hashing_writer.bytes_written();
        let encoder = zstd::stream::write::Encoder::new(hashing_writer, compression_level)
            .map_err(|e| SnapshotError::Io(format!("初始化 zstd 编码器失败: {e}")))?;
        let mut cancel_writer =
            CancelCountingWriter::new(encoder, cancel, MAX_BINCODE_PAYLOAD_BYTES as u64);

        let body_res = write_body(&mut cancel_writer);
        if cancel_writer.is_cancelled() || is_cancelled() {
            return Ok(false);
        }
        if cancel_writer.limit_exceeded() {
            return Err(SnapshotError::Corrupted(
                "快照未压缩载荷超出允许上限".into(),
            ));
        }
        body_res?;

        let (encoder, uncompressed_len) = cancel_writer.into_parts();
        if is_cancelled() {
            return Ok(false);
        }
        let mut hashing_writer = encoder
            .finish()
            .map_err(|e| SnapshotError::Io(format!("结束 zstd 压缩帧失败: {e}")))?;
        if is_cancelled() {
            return Ok(false);
        }

        let compressed_len = hashing_writer.bytes_written().saturating_sub(body_start);
        hashing_writer.write_all(&compressed_len.to_le_bytes())?;
        hashing_writer.write_all(&uncompressed_len.to_le_bytes())?;

        let (digest, mut buf_writer) = hashing_writer.finish();
        buf_writer.write_all(digest.as_bytes())?;
        buf_writer.flush()?;
        let file = buf_writer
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

/// 在只读借用期间把 [`SyncCursor`] 与 [`VolumeIndex`] 编码为锁外可写出的 [`EncodedSnapshot`]。
///
/// 本函数不执行 `zstd` 压缩与任何磁盘 I/O，调用方可在返回后立即释放索引读锁，
/// 避免在线后台快照在 `parking_lot::RwLock` 写者优先策略下阻塞实时文件搜索查询。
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

/// 将 [`EncodedSnapshot`] 以指定 `zstd` 压缩级别按 256 KiB 分块流式压缩并原子落盘至 `path`。
///
/// 在锁外直接将 `encoded.payload` 喂给 `zstd -> HashingWriter -> BufWriter<File>`，
/// 不分配中间 `compressed Vec`；若在压缩或落盘完成前检测到 `cancel == true`，
/// 将清理临时文件并安全返回 `Ok(false)`，绝不破坏已有快照。
///
/// # 错误
/// 当压缩、路径解析、文件写入或原子替换失败时返回 [`SnapshotError`]。
pub fn write_encoded_atomic(
    path: &Path,
    encoded: &EncodedSnapshot,
    compression_level: i32,
    cancel: Option<&AtomicBool>,
) -> Result<bool, SnapshotError> {
    let header = SnapshotHeaderV2 {
        cursor: encoded.cursor,
        entry_count: encoded.entry_count,
        mount_prefix: encoded.mount_prefix.clone(),
        root_entry_id: encoded.root_entry_id,
    };
    write_v2_atomic_with(path, &header, compression_level, cancel, |writer| {
        for chunk in encoded.payload.chunks(COMPRESS_CHUNK_BYTES) {
            if writer.is_cancelled() {
                return Ok(());
            }
            writer
                .write_all(chunk)
                .map_err(|e| SnapshotError::Io(format!("zstd 流式压缩写入失败: {e}")))?;
        }
        Ok(())
    })
}

/// 无中间缓冲地将 [`SyncCursor`] 与 [`VolumeIndex`] 全链路流式编码、压缩并原子落盘至 `path`。
///
/// 仅适用于停机无并发读写场景（如守护进程关机刷盘）或独立单次落盘：直接通过
/// `bincode_next::encode_into_std_write` 写入 `zstd -> HashingWriter -> BufWriter<File>`，
/// 同时消除未压缩 `payload Vec` 与压缩后 `compressed Vec`。
/// **在线后台保存请勿直接持读锁调用本函数**，而应使用 [`encode_snapshot`] + [`write_encoded_atomic`]。
///
/// 入参：
/// - `path`：目标快照文件路径；
/// - `cursor`：卷增量游标；
/// - `index`：只读借用的卷索引；
/// - `compression_level`：`zstd` 压缩级别；
/// - `cancel`：可选协作取消令牌。
///
/// 返回：`Ok(true)` 表示已完成原子替换；`Ok(false)` 表示中途收到取消信号并已清理 `.tmp`。
///
/// # 错误
/// 当编码、压缩、路径校验或磁盘原子替换失败时返回 [`SnapshotError`]。
pub fn save_streaming_atomic(
    path: &Path,
    cursor: &SyncCursor,
    index: &VolumeIndex,
    compression_level: i32,
    cancel: Option<&AtomicBool>,
) -> Result<bool, SnapshotError> {
    let header = SnapshotHeaderV2 {
        cursor: *cursor,
        entry_count: index.entry_count(),
        mount_prefix: index.mount_prefix().to_string(),
        root_entry_id: index.root_entry_id(),
    };
    let view: VolumeSnapshotRef<'_> = index.as_snapshot();
    write_v2_atomic_with(path, &header, compression_level, cancel, |writer| {
        encode_body_streaming(&view, writer).map_err(|e| match e {
            bincode_next::error::EncodeError::Io { inner, .. } => {
                SnapshotError::Io(format!("流式编码写入失败: {inner}"))
            }
            other => SnapshotError::Corrupted(format!("快照主体流式序列化失败: {other}")),
        })
    })
}

/// 将 [`SyncCursor`] 与 [`VolumeIndex`] 原子持久化至磁盘路径 `path`（默认 `zstd` 级别 3，全链路零缓冲流式写入）。
///
/// 采用「同目录唯一 `.tmp` 流式写入 → `flush()` + `sync_all()` → 原子 `rename` 覆盖」流程，
/// 保证在覆盖既有快照时崩溃也不会破坏原有快照。
///
/// # 错误
/// 序列化、压缩或磁盘原子写入失败时返回 [`SnapshotError`]。
pub fn save_atomic(
    path: &Path,
    cursor: &SyncCursor,
    index: &VolumeIndex,
) -> Result<(), SnapshotError> {
    let _ = save_streaming_atomic(path, cursor, index, DEFAULT_COMPRESSION_LEVEL, None)?;
    Ok(())
}

/// 从磁盘加载并完整校验 v2 快照文件，直接流式还原 [`SyncCursor`] 与 [`VolumeIndex`]（无逐条重插/折叠）。
///
/// - `path`：快照文件路径；
/// - `max_bytes`：允许读取的压缩文件体积上限，超出返回 [`SnapshotError::TooLarge`]。
///
/// # 错误
/// 文件缺失返回 [`SnapshotError::NotFound`]，超限返回 [`SnapshotError::TooLarge`]，
/// 版本不匹配（含旧版 v1）返回 [`SnapshotError::UnsupportedVersion`]，校验失败返回 [`SnapshotError::ChecksumMismatch`]，
/// 魔数/截断/解压/解码/内部边界异常返回 [`SnapshotError::Corrupted`]。
pub fn load_verified(
    path: &Path,
    max_bytes: u64,
) -> Result<(SyncCursor, VolumeIndex), SnapshotError> {
    load_verified_with_limits(path, max_bytes, default_max_decompressed(max_bytes))
}

/// 带显式解压上限的两遍流式快照验证加载入口，用于防止恶意构造的 zip-bomb 耗尽内存。
///
/// - Pass 1：以 64 KiB 复用缓冲流式校验固定头、变长头、尾部元数据与文件级 `file_blake3`；
/// - Pass 2：`seek` 至压缩体起始偏移，通过 `zstd::Decoder -> BoundedCountingReader -> BufReader`
///   直接流式解码 [`VolumeSnapshotOwned`]，全程零整文件缓冲、零整解压缓冲。
///
/// # 错误
/// 除遵循 [`load_verified`] 的全部校验规则外，当声明或实际解压字节数超过 `max_decompressed_bytes`
/// 时返回 [`SnapshotError::Corrupted`]。
pub fn load_verified_with_limits(
    path: &Path,
    max_bytes: u64,
    max_decompressed_bytes: u64,
) -> Result<(SyncCursor, VolumeIndex), SnapshotError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    load_verified_from_reader(&mut file, file_len, max_bytes, max_decompressed_bytes)
}

/// 对任意可随机定位读取器执行两遍流式完整性校验与索引还原。
fn load_verified_from_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    max_bytes: u64,
    max_decompressed_bytes: u64,
) -> Result<(SyncCursor, VolumeIndex), SnapshotError> {
    if file_len > max_bytes {
        return Err(SnapshotError::TooLarge);
    }

    // 1. 读出最多 12B 固定前置头，优先精确报告魔数错误与版本不兼容（含 v1 -> UnsupportedVersion(1)）。
    let mut fixed = [0u8; FIXED_HEADER_LEN];
    let fixed_read = read_up_to(reader, &mut fixed)?;
    if fixed_read >= 4 && fixed[..4] != SNAPSHOT_MAGIC {
        return Err(SnapshotError::Corrupted("无效快照魔数".into()));
    }
    if fixed_read >= 8 {
        let version = u32::from_le_bytes(fixed[4..8].try_into().expect("4-byte version"));
        if version != FORMAT_VERSION {
            return Err(SnapshotError::UnsupportedVersion(version));
        }
    }
    if fixed_read < FIXED_HEADER_LEN {
        return Err(SnapshotError::Corrupted("快照固定头被截断".into()));
    }

    let header_len =
        u32::from_le_bytes(fixed[8..12].try_into().expect("4-byte header_len")) as usize;
    if header_len > MAX_HEADER_BYTES {
        return Err(SnapshotError::Corrupted(format!(
            "快照变长头长度超限: {header_len}"
        )));
    }
    let Some(header_end) = (FIXED_HEADER_LEN as u64).checked_add(header_len as u64) else {
        return Err(SnapshotError::Corrupted("快照变长头偏移溢出".into()));
    };
    let Some(min_file_len) = header_end.checked_add(TRAILER_LEN as u64) else {
        return Err(SnapshotError::Corrupted("快照总长度计算溢出".into()));
    };
    if file_len < min_file_len {
        return Err(SnapshotError::Corrupted("快照文件被截断".into()));
    }

    let body_end = file_len - TRAILER_LEN as u64;
    let actual_body_len = body_end - header_end;

    // 2. Pass 1：流式读取 0..(file_len - 32) 计算 file_blake3，保留变长头与 16B 尾部元数据。
    let mut hasher = blake3::Hasher::new();
    hasher.update(&fixed);

    let mut header_bytes = vec![0u8; header_len];
    if !read_exact_or_eof(reader, &mut header_bytes)? {
        return Err(SnapshotError::Corrupted("快照变长头被截断".into()));
    }
    hasher.update(&header_bytes);

    let mut scratch = vec![0u8; STREAM_IO_BUF_BYTES];
    let mut remaining = actual_body_len;
    while remaining > 0 {
        let want = usize::try_from(remaining.min(scratch.len() as u64))
            .expect("bounded by STREAM_IO_BUF_BYTES");
        let n = read_up_to(reader, &mut scratch[..want])?;
        if n < want {
            return Err(SnapshotError::Corrupted("快照压缩体被截断".into()));
        }
        hasher.update(&scratch[..n]);
        remaining -= n as u64;
    }

    let mut trailer_meta = [0u8; TRAILER_META_LEN];
    if !read_exact_or_eof(reader, &mut trailer_meta)? {
        return Err(SnapshotError::Corrupted("快照尾部元数据被截断".into()));
    }
    hasher.update(&trailer_meta);

    let mut expected_blake3 = [0u8; TRAILER_HASH_LEN];
    if !read_exact_or_eof(reader, &mut expected_blake3)? {
        return Err(SnapshotError::Corrupted("快照尾部校验和被截断".into()));
    }

    let mut extra = [0u8; 1];
    if reader.read(&mut extra)? != 0 {
        if file_len >= max_bytes {
            return Err(SnapshotError::TooLarge);
        }
        return Err(SnapshotError::Corrupted(
            "快照文件在读取期间体积发生变化".into(),
        ));
    }

    let trailer_compressed_len = u64::from_le_bytes(
        trailer_meta[0..8]
            .try_into()
            .expect("8-byte compressed_len"),
    );
    let trailer_uncompressed_len = u64::from_le_bytes(
        trailer_meta[8..16]
            .try_into()
            .expect("8-byte uncompressed_len"),
    );

    let actual_blake3 = hasher.finalize();
    if actual_blake3.as_bytes() != &expected_blake3 {
        // 精确区分截断与单字节翻转：
        // - 单字节翻转落在 header/body/uncompressed_len/file_blake3 时，trailer_compressed_len == actual_body_len；
        // - 单字节翻转落在 compressed_len 本身时，压缩体窗口完好无损仍是完整 zstd 帧；
        // - 任意位置截断（含 48B 尾部被截去 1..=47 字节导致压缩体窗口左移失尾）均表现为
        //   trailer_compressed_len != actual_body_len 且压缩体窗口不再是完整 zstd 帧。
        if trailer_compressed_len != actual_body_len
            && !is_complete_zstd_frame_streaming(reader, header_end, actual_body_len)?
        {
            return Err(SnapshotError::Corrupted("快照文件被截断".into()));
        }
        return Err(SnapshotError::ChecksumMismatch);
    }

    // 3. 校验通过后的元数据一致性与防 zip-bomb 上限检查。
    if trailer_compressed_len != actual_body_len {
        return Err(SnapshotError::Corrupted(
            "快照压缩体长度与尾声明不符".into(),
        ));
    }
    let effective_max_decompressed = max_decompressed_bytes.min(MAX_BINCODE_PAYLOAD_BYTES as u64);
    if trailer_uncompressed_len > effective_max_decompressed {
        return Err(SnapshotError::Corrupted(format!(
            "快照声明解压体积超限: {} > {}",
            trailer_uncompressed_len, effective_max_decompressed
        )));
    }

    let (hdr, consumed) = decode_header(&header_bytes)
        .map_err(|e| SnapshotError::Corrupted(format!("快照头解码失败: {e}")))?;
    if consumed != header_len {
        return Err(SnapshotError::Corrupted("快照头存在未消费尾部字节".into()));
    }

    // 4. Pass 2：seek 至压缩体起点，流式解压并直解 VolumeSnapshotOwned（零整解压 Vec）。
    reader.seek(SeekFrom::Start(header_end))?;
    let compressed_reader = BufReader::with_capacity(
        STREAM_IO_BUF_BYTES,
        reader.by_ref().take(trailer_compressed_len),
    );
    let decoder = zstd::stream::read::Decoder::with_buffer(compressed_reader)
        .map_err(|e| SnapshotError::Corrupted(format!("初始化 zstd 解压器失败: {e}")))?;
    let counting = BoundedCountingReader::new(decoder, trailer_uncompressed_len);
    let mut buffered = BufReader::with_capacity(STREAM_IO_BUF_BYTES, counting);

    let payload = decode_body_streaming(&mut buffered).map_err(|e| {
        if buffered.get_ref().limit_exceeded() {
            SnapshotError::Corrupted("快照实际解压体积超出防 zip-bomb 上限".into())
        } else {
            SnapshotError::Corrupted(format!("快照主体解码失败: {e}"))
        }
    })?;

    let unread_in_buf = buffered.buffer().len();
    let counting = buffered.into_inner();
    if counting.limit_exceeded() {
        return Err(SnapshotError::Corrupted(
            "快照实际解压体积超出防 zip-bomb 上限".into(),
        ));
    }
    if unread_in_buf > 0 {
        return Err(SnapshotError::Corrupted(
            "快照主体存在未消费尾部字节".into(),
        ));
    }
    let bytes_decoded = counting.bytes_read();
    let mut decoder = counting.into_inner();
    let mut trailing = [0u8; 1];
    match decoder.read(&mut trailing) {
        Ok(0) => {}
        Ok(_) => {
            return Err(SnapshotError::Corrupted(
                "快照实际解压体积超出防 zip-bomb 上限或存在未消费尾部字节".into(),
            ));
        }
        Err(e) => {
            return Err(SnapshotError::Corrupted(format!("zstd 解压失败: {e}")));
        }
    }
    if bytes_decoded != trailer_uncompressed_len {
        return Err(SnapshotError::Corrupted(
            "快照实际解压体积与尾声明不一致".into(),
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

/// 仅限测试：通过内存 `Cursor` 复走完整两遍流式校验路径，加速穷举逐字节翻转与截断测试。
#[cfg(test)]
fn decode_verified_bytes(
    bytes: &[u8],
    max_decompressed_bytes: u64,
) -> Result<(SyncCursor, VolumeIndex), SnapshotError> {
    let mut cursor = std::io::Cursor::new(bytes);
    load_verified_from_reader(
        &mut cursor,
        bytes.len() as u64,
        u64::MAX,
        max_decompressed_bytes,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Column;
    use crate::proto::SortMode;
    use crate::query::QuerySpec;
    use crate::source::{CompactName, EntryId, EntryRecord, VolumeDelta};
    use crate::test_rng::Rng;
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
        assert_eq!(FORMAT_VERSION, 2);
        let tmp = TempDir::new().expect("create tempdir");
        let snap_path = tmp.path().join("vol_corrupt.zlfs.zst");
        let (cursor, index) = build_sample_index(200);
        save_atomic(&snap_path, &cursor, &index).expect("save baseline snapshot");

        let baseline = std::fs::read(&snap_path).expect("read baseline snapshot");
        assert!(baseline.len() > 12 + 48);
        assert_eq!(&baseline[..4], &SNAPSHOT_MAGIC);
        assert_eq!(
            u32::from_le_bytes(baseline[4..8].try_into().unwrap()),
            FORMAT_VERSION
        );
        let header_len = u32::from_le_bytes(baseline[8..12].try_into().unwrap()) as usize;
        let body_start = 12 + header_len;
        let trailer_start = baseline.len() - 48;
        assert!(body_start < trailer_start);

        // 1. 翻转变长头、压缩体及 48B 尾部（compressed_len / uncompressed_len / file_blake3）内任意单字节均返回 ChecksumMismatch
        let mut flipped = baseline.clone();
        let mid_body = body_start + (trailer_start - body_start) / 2;
        flipped[mid_body] ^= 0x01;
        let flip_path = tmp.path().join("flipped.zlfs.zst");
        std::fs::write(&flip_path, &flipped).expect("write flipped");
        assert_eq!(
            load_verified(&flip_path, 64 * 1024 * 1024).err(),
            Some(SnapshotError::ChecksumMismatch)
        );

        for pos in [
            12,
            12 + header_len / 2,
            body_start,
            trailer_start - 1,
            trailer_start,      // compressed_len 首字节
            trailer_start + 7,  // compressed_len 尾字节
            trailer_start + 8,  // uncompressed_len 首字节
            trailer_start + 16, // file_blake3 首字节
            baseline.len() - 1, // file_blake3 尾字节
        ] {
            let mut probe = baseline.clone();
            probe[pos] ^= 0x80;
            assert_eq!(
                decode_verified_bytes(&probe, 64 * 1024 * 1024).err(),
                Some(SnapshotError::ChecksumMismatch),
                "flip at offset {pos}"
            );
        }

        // 2. 在固定头、变长头、压缩体中部及 48B 尾部内任意位置截断文件 -> Err(SnapshotError::Corrupted(_))
        for cut in [
            0,
            6,
            12,
            12 + header_len / 2,
            body_start + (trailer_start - body_start) / 2,
            trailer_start,
            baseline.len() - 47,
            baseline.len() - 32,
            baseline.len() - 16,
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

        // 3. v1 旧格式快照必须直接拒绝返回 UnsupportedVersion(1)（不保留兼容夹层）
        let mut v1_file = baseline.clone();
        v1_file[4..8].copy_from_slice(&1u32.to_le_bytes());
        let v1_path = tmp.path().join("legacy_v1.zlfs.zst");
        std::fs::write(&v1_path, &v1_file).expect("write v1 file");
        assert_eq!(
            load_verified(&v1_path, 64 * 1024 * 1024).err(),
            Some(SnapshotError::UnsupportedVersion(1))
        );

        // 4. 篡改 FORMAT_VERSION 为 999 -> Err(SnapshotError::UnsupportedVersion(999))
        let mut bad_ver = baseline.clone();
        bad_ver[4..8].copy_from_slice(&999u32.to_le_bytes());
        let ver_path = tmp.path().join("bad_ver.zlfs.zst");
        std::fs::write(&ver_path, &bad_ver).expect("write bad version");
        assert_eq!(
            load_verified(&ver_path, 64 * 1024 * 1024).err(),
            Some(SnapshotError::UnsupportedVersion(999))
        );

        // 5. 文件体积超出 max_bytes -> Err(SnapshotError::TooLarge)
        assert_eq!(
            load_verified(&snap_path, (baseline.len() as u64).saturating_sub(1)).err(),
            Some(SnapshotError::TooLarge)
        );

        // 6. 魔数篡改 -> Err(SnapshotError::Corrupted(_))
        let mut bad_magic = baseline.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            decode_verified_bytes(&bad_magic, 64 * 1024 * 1024),
            Err(SnapshotError::Corrupted(_))
        ));

        // 7. 解压防 zip-bomb 上限拦截
        assert!(matches!(
            load_verified_with_limits(&snap_path, 64 * 1024 * 1024, 64),
            Err(SnapshotError::Corrupted(_))
        ));

        // 8. 穷举校验：对紧凑样本快照偏移 12..len 的每个字节（含 header、body、compressed_len、
        //    uncompressed_len、file_blake3）位翻转都返回 ChecksumMismatch；
        //    任意位置 0..len（显式覆盖 48B 尾部内截断 1..=47 字节）都返回 Corrupted。
        let (small_cursor, small_index) = build_sample_index(12);
        let small_path = tmp.path().join("small.zlfs.zst");
        save_atomic(&small_path, &small_cursor, &small_index).expect("save small");
        let small = std::fs::read(&small_path).expect("read small");
        assert!(small.len() > 12 + 48);
        for pos in 12..small.len() {
            let mut probe = small.clone();
            probe[pos] ^= 0x01;
            assert_eq!(
                decode_verified_bytes(&probe, 64 * 1024 * 1024).err(),
                Some(SnapshotError::ChecksumMismatch),
                "exhaustive flip at offset {pos} (len={})",
                small.len()
            );
        }
        for cut in 0..small.len() {
            let truncated = &small[..cut];
            assert!(
                matches!(
                    decode_verified_bytes(truncated, 64 * 1024 * 1024),
                    Err(SnapshotError::Corrupted(_))
                ),
                "exhaustive truncate at len {cut} (orig={})",
                small.len()
            );
        }
    }

    #[test]
    fn save_streaming_atomic_roundtrips_and_honors_cancel_without_leaving_tmp() {
        let tmp = TempDir::new().expect("create tempdir");
        let snap_path = tmp.path().join("streamed.zlfs.zst");
        let (cursor, index) = build_sample_index(2_000);

        // 1. 流式写入产出合法 v2 快照，并可被 load_verified 无损还原
        let saved =
            save_streaming_atomic(&snap_path, &cursor, &index, FAST_COMPRESSION_LEVEL, None)
                .expect("save_streaming_atomic");
        assert!(saved);
        let baseline = std::fs::read(&snap_path).expect("read baseline");
        let (loaded_cursor, loaded_index) =
            load_verified(&snap_path, 64 * 1024 * 1024).expect("load streamed snapshot");
        assert_eq!(loaded_cursor, cursor);
        assert_eq!(loaded_index.entry_count(), index.entry_count());
        assert_eq!(loaded_index.root_entry_id(), index.root_entry_id());

        // 2. 与短锁编码 + 锁外流式写盘 (`encode_snapshot` + `write_encoded_atomic`) 产生一致可读的 v2 快照
        let encoded_path = tmp.path().join("encoded_streamed.zlfs.zst");
        let encoded = encode_snapshot(&cursor, &index).expect("encode_snapshot");
        let wrote_encoded =
            write_encoded_atomic(&encoded_path, &encoded, FAST_COMPRESSION_LEVEL, None)
                .expect("write_encoded_atomic");
        assert!(wrote_encoded);
        let (enc_cursor, enc_index) =
            load_verified(&encoded_path, 64 * 1024 * 1024).expect("load write_encoded_atomic");
        assert_eq!(enc_cursor, cursor);
        assert_eq!(enc_index.entry_count(), index.entry_count());

        // 3. 预设取消令牌时立即返回 Ok(false)，不留 .tmp 且绝不破坏既有快照文件
        let pre_cancel = AtomicBool::new(true);
        let res = save_streaming_atomic(
            &snap_path,
            &cursor,
            &index,
            FAST_COMPRESSION_LEVEL,
            Some(&pre_cancel),
        )
        .expect("pre-cancelled save_streaming_atomic");
        assert!(!res);
        assert_eq!(
            std::fs::read(&snap_path).expect("existing snapshot intact"),
            baseline
        );

        // 4. 确定性流中途取消：写入超过 256 KiB 后置位取消令牌，验证 CancelCountingWriter 在大块切片内立即中止、
        //    不留任何 .tmp 且绝不破坏已有目标快照文件。
        let det_cancel = AtomicBool::new(false);
        let det_header = SnapshotHeaderV2 {
            cursor,
            entry_count: index.entry_count(),
            mount_prefix: index.mount_prefix().to_string(),
            root_entry_id: index.root_entry_id(),
        };
        let det_res = write_v2_atomic_with(
            &snap_path,
            &det_header,
            FAST_COMPRESSION_LEVEL,
            Some(&det_cancel),
            |writer| {
                let first_half = vec![0xABu8; COMPRESS_CHUNK_BYTES + 4096];
                writer
                    .write_all(&first_half)
                    .map_err(|e| SnapshotError::Io(e.to_string()))?;
                det_cancel.store(true, Ordering::Release);
                let second_half = vec![0xCDu8; COMPRESS_CHUNK_BYTES * 2];
                writer
                    .write_all(&second_half)
                    .map_err(|e| SnapshotError::Io(e.to_string()))?;
                Ok(())
            },
        )
        .expect("deterministic mid-stream cancel must return Ok(false)");
        assert!(!det_res, "mid-stream cancel must abort before rename");
        assert_eq!(
            std::fs::read(&snap_path).expect("target intact after deterministic cancel"),
            baseline
        );

        // 5. 并发后台线程写入大快照期间触发取消，确认不留任何 .tmp 且原目标完好
        let (big_cursor, big_index) = build_sample_index(25_000);
        let mid_cancel = std::sync::Arc::new(AtomicBool::new(false));
        let cancel_worker = std::sync::Arc::clone(&mid_cancel);
        let target_worker = snap_path.clone();
        let handle = std::thread::spawn(move || {
            save_streaming_atomic(
                &target_worker,
                &big_cursor,
                &big_index,
                DEFAULT_COMPRESSION_LEVEL,
                Some(&cancel_worker),
            )
        });
        mid_cancel.store(true, Ordering::Release);
        let mid_res = handle.join().expect("worker joined").expect("no io error");
        if !mid_res {
            assert_eq!(
                std::fs::read(&snap_path).expect("target intact after mid-stream cancel"),
                baseline
            );
        }
        // 目录内不得残留任何 .tmp 文件
        let leftover_tmps: Vec<_> = std::fs::read_dir(tmp.path())
            .expect("read tempdir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover .tmp files found: {leftover_tmps:?}"
        );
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

        // 构造超过内部解压上限的虚假解压载荷声明（伪造合法 v2 file_blake3）测试 zip-bomb 拦截
        let forged_body = zstd::stream::encode_all(&vec![0u8; 4096][..], 3).unwrap();
        let forged_hdr = SnapshotHeaderV2 {
            cursor,
            entry_count: 0,
            mount_prefix: r"D:\".to_string(),
            root_entry_id: index.root_entry_id(),
        };
        let hdr_bytes = encode_header(&forged_hdr).unwrap();
        let build_forged_v2 = |declared_compressed: u64, declared_uncompressed: u64| {
            let mut buf = Vec::new();
            buf.extend_from_slice(&SNAPSHOT_MAGIC);
            buf.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
            buf.extend_from_slice(&(hdr_bytes.len() as u32).to_le_bytes());
            buf.extend_from_slice(&hdr_bytes);
            buf.extend_from_slice(&forged_body);
            buf.extend_from_slice(&declared_compressed.to_le_bytes());
            buf.extend_from_slice(&declared_uncompressed.to_le_bytes());
            let digest = blake3::hash(&buf);
            buf.extend_from_slice(digest.as_bytes());
            buf
        };
        // 1. 声明的 uncompressed_len 超过 max_decompressed_bytes -> Pass 1 直接拦截
        let forged_over_limit = build_forged_v2(forged_body.len() as u64, 4096);
        assert!(matches!(
            decode_verified_bytes(&forged_over_limit, 1024),
            Err(SnapshotError::Corrupted(_))
        ));
        // 2. 谎报较小的 uncompressed_len 试图绕过 Pass 1 -> Pass 2 BoundedCountingReader 拦截
        let forged_lying_len = build_forged_v2(forged_body.len() as u64, 512);
        assert!(matches!(
            decode_verified_bytes(&forged_lying_len, 1024),
            Err(SnapshotError::Corrupted(_))
        ));

        // 3. 谎报 uncompressed_len 为精确载荷长度，但压缩流尾随额外字节 -> Pass 2 尾字节探测拦截
        let mut payload_plus_garbage = encoded.payload.clone();
        payload_plus_garbage.extend_from_slice(&[0u8; 64]);
        let forged_trailing_body = zstd::stream::encode_all(&payload_plus_garbage[..], 3).unwrap();
        let mut forged_trailing = Vec::new();
        forged_trailing.extend_from_slice(&SNAPSHOT_MAGIC);
        forged_trailing.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        forged_trailing.extend_from_slice(&(hdr_bytes.len() as u32).to_le_bytes());
        forged_trailing.extend_from_slice(&hdr_bytes);
        forged_trailing.extend_from_slice(&forged_trailing_body);
        forged_trailing.extend_from_slice(&(forged_trailing_body.len() as u64).to_le_bytes());
        forged_trailing.extend_from_slice(&(encoded.payload.len() as u64).to_le_bytes());
        let trailing_digest = blake3::hash(&forged_trailing);
        forged_trailing.extend_from_slice(trailing_digest.as_bytes());
        assert!(matches!(
            decode_verified_bytes(&forged_trailing, 64 * 1024 * 1024),
            Err(SnapshotError::Corrupted(_))
        ));
    }

    #[test]
    fn streaming_zstd_frame_detector_matches_libzstd_across_block_types() {
        // 覆盖三种 RFC 8878 块类型：全零输入（RLE 块）、高熵伪随机（Raw 块）与多块大输入（Compressed 块）。
        let rle_input = vec![0x5Au8; 512 * 1024];
        let mut rng = Rng::new(0x1234_5678_9ABC_DEF0);
        let raw_input: Vec<u8> = (0..200_000).map(|_| rng.u8()).collect();
        let compressed_input: Vec<u8> = (0..400_000).map(|i| ((i / 17) ^ (i % 29)) as u8).collect();

        for (label, input, level) in [
            ("rle", &rle_input, 3),
            ("raw", &raw_input, 1),
            ("compressed", &compressed_input, 3),
        ] {
            let frame = zstd::stream::encode_all(&input[..], level).expect("encode frame");
            let libzstd_len = zstd::zstd_safe::find_frame_compressed_size(&frame)
                .expect("libzstd recognizes full frame");
            assert_eq!(libzstd_len, frame.len(), "{label}: full frame size");

            let mut cur = std::io::Cursor::new(&frame);
            assert!(
                is_complete_zstd_frame_streaming(&mut cur, 0, frame.len() as u64)
                    .expect("no io error"),
                "{label}: streaming detector must accept complete frame"
            );

            // 任意尾截断（包含仅截去 1 字节）都必须判定为不完整帧
            for drop_bytes in [1usize, 2, 3, 4, 15, 47, frame.len() / 2, frame.len() - 1] {
                if drop_bytes >= frame.len() {
                    continue;
                }
                let cut_len = (frame.len() - drop_bytes) as u64;
                let mut trunc_cur = std::io::Cursor::new(&frame[..cut_len as usize]);
                assert!(
                    !is_complete_zstd_frame_streaming(&mut trunc_cur, 0, cut_len)
                        .expect("no io error"),
                    "{label}: streaming detector must reject drop_bytes={drop_bytes}"
                );
            }
        }
    }

    #[test]
    fn snapshot_preserves_dense_frn_map_and_guards_forged_sparse_record_number() {
        let tmp = TempDir::new().expect("create tempdir");
        let snap_path = tmp.path().join("dense_frn.zlfs.zst");
        let (cursor, mut index) = build_sample_index(256);
        index.optimize_storage();
        assert_eq!(index.memory().frn_map_kind, "dense");

        save_atomic(&snap_path, &cursor, &index).expect("save dense snapshot");
        let (_, loaded) = load_verified(&snap_path, 64 * 1024 * 1024).expect("load dense snapshot");
        assert_eq!(loaded.memory().frn_map_kind, "dense");
        assert_eq!(loaded.entry_count(), index.entry_count());
        assert!(loaded.dir_index_matches_rebuild());

        // 构造含超大 48 位记录号且伪造 frn_map_dense = true 的快照，验证安全回退 Sparse 且绝不 OOM。
        let root_id = EntryId(0x0005_0000_0000_0005);
        let mut sparse_idx = VolumeIndex::with_root(root_id);
        sparse_idx.set_mount_prefix(r"E:\");
        let huge_rec_id = EntryId(0x0001_0000_0000_0000 | 0x0000_0001_0000_0000);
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
                entry_id: huge_rec_id,
                parent_id: root_id,
                name: CompactName::from_utf8("far_record.txt"),
                is_dir: false,
                size: Some(42),
                modified_ft: None,
                attributes: None,
            },
        ];
        sparse_idx.apply_bootstrap(&records, Some(cursor));
        let encoded = encode_snapshot(&cursor, &sparse_idx).expect("encode sparse");
        let (mut forged_owned, _) = decode_body(&encoded.payload).expect("decode sparse");
        forged_owned.set_frn_map_dense_for_test(true);
        let restored = VolumeIndex::from_snapshot(forged_owned, r"E:\".to_string(), cursor)
            .expect("forged dense flag on huge record number must fall back to sparse");
        assert_eq!(restored.memory().frn_map_kind, "sparse");
        assert_eq!(restored.entry_count(), sparse_idx.entry_count());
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
