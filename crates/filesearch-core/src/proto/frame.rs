//! 线协议二进制分帧器与防拒绝服务（DoS）边界校验模块。
//!
//! 帧物理格式：`[4 字节小端帧体长度][4 字节小端协议版本][bincode_next 消息字节流]`。
//! 其中 `帧体长度` 不含自身 4 字节头部，且必须满足 `4 <= frame_len <= MAX_FRAME_SIZE`。

use super::types::{MAX_FRAME_SIZE, PROTOCOL_VERSION};
use std::io::{self, Read, Write};

/// 最小合法帧体长度（仅含 4 字节协议版本号）。
pub const MIN_FRAME_BODY_LEN: u32 = 4;

/// 线协议编解码与分帧校验错误类型。
///
/// 在帧头长度越界、主版本号不兼容或 `bincode_next` 反序列化失败时返回。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtoError {
    /// 帧长度为零或不足最小版本头长度（< 4 字节）。
    #[error("无效空帧或帧头不完整（期望至少 {min} 字节，实际 {actual} 字节）")]
    MalformedHeader {
        /// 协议规定的最小合法帧体长度（4 字节）。
        min: u32,
        /// 实际接收到的帧长度字段值。
        actual: u32,
    },
    /// 单帧体积超过 [`MAX_FRAME_SIZE`]（16 MiB）上限，在分配缓冲区前直接拒绝。
    #[error("协议帧体积超限: {size} 字节（上限 {max} 字节）")]
    FrameTooLarge {
        /// 帧头声明的字节数。
        size: u32,
        /// 本协议允许的最大单帧字节数。
        max: u32,
    },
    /// 帧头部或握手请求中的协议版本与 [`PROTOCOL_VERSION`] 不匹配。
    #[error("不支持的协议版本: 收到 v{got}，期望 v{expected}")]
    UnsupportedVersion {
        /// 对端声明的协议版本号。
        got: u32,
        /// 当前实现支持的版本号。
        expected: u32,
    },
    /// `bincode_next` 序列化失败。
    #[error("线协议二进制编码失败: {0}")]
    Encode(String),
    /// `bincode_next` 反序列化失败、帧被截断或包含未消费尾部字节。
    #[error("线协议二进制解码失败: {0}")]
    Decode(String),
    /// 流解码器因收到非法帧进入中毒状态，拒绝继续处理同一连接。
    #[error("线协议帧流已因前序协议错误终止")]
    StreamPoisoned,
    /// 底层流读取或写入 I/O 失败。
    #[error("线协议流 I/O 错误: {0}")]
    Io(String),
}

impl From<io::Error> for ProtoError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// 校验帧体长度字段是否在 `[MIN_FRAME_BODY_LEN, MAX_FRAME_SIZE]` 合法区间内。
pub(crate) fn validate_frame_len(frame_len: u32) -> Result<usize, ProtoError> {
    if frame_len < MIN_FRAME_BODY_LEN {
        return Err(ProtoError::MalformedHeader {
            min: MIN_FRAME_BODY_LEN,
            actual: frame_len,
        });
    }
    if frame_len > MAX_FRAME_SIZE {
        return Err(ProtoError::FrameTooLarge {
            size: frame_len,
            max: MAX_FRAME_SIZE,
        });
    }
    Ok(frame_len as usize)
}

/// 校验协议版本头是否等于 [`PROTOCOL_VERSION`]。
pub(crate) fn validate_protocol_version(version: u32) -> Result<(), ProtoError> {
    if version != PROTOCOL_VERSION {
        return Err(ProtoError::UnsupportedVersion {
            got: version,
            expected: PROTOCOL_VERSION,
        });
    }
    Ok(())
}

/// 流式增量二进制帧解码器，用于从非对齐字节流（如命名管道、Unix Socket、TCP）提取完整帧载荷。
///
/// 内部在凑齐 4 字节长度头后立即校验 `MAX_FRAME_SIZE`，避免为超大恶意帧分配大内存；
/// 若校验失败则进入不可恢复的中毒状态。
#[derive(Debug, Default)]
pub struct FrameDecoder {
    /// 尚未切分出完整帧的累积输入缓冲区。
    buf: Vec<u8>,
    /// 是否已遇到超限或损坏帧头（中毒后拒绝继续解码）。
    poisoned: bool,
}

impl FrameDecoder {
    /// 创建一个空的增量帧解码器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 写入新到达的字节切片，并提取所有已就绪的帧载荷（不含 4 字节长度头与 4 字节版本头）。
    ///
    /// # 错误
    /// 当任一帧声明长度超出 [`MAX_FRAME_SIZE`]、版本头不合法或解码器已中毒时返回 [`ProtoError`]。
    pub fn push_and_drain(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, ProtoError> {
        if self.poisoned {
            return Err(ProtoError::StreamPoisoned);
        }

        // 在把大块后续字节追加进内部缓冲区前，若凑齐了当前首帧的 4 字节长度头，优先执行防 DoS 检查。
        if self.buf.len() < 4 && self.buf.len().saturating_add(chunk.len()) >= 4 {
            let mut hdr = [0u8; 4];
            let have = self.buf.len();
            hdr[..have].copy_from_slice(&self.buf);
            hdr[have..].copy_from_slice(&chunk[..4 - have]);
            let frame_len = u32::from_le_bytes(hdr);
            if let Err(e) = validate_frame_len(frame_len) {
                self.poisoned = true;
                self.buf.clear();
                return Err(e);
            }
        }

        self.buf.extend_from_slice(chunk);

        let mut frames = Vec::new();
        let mut cursor = 0usize;
        while self.buf.len() - cursor >= 4 {
            let hdr: [u8; 4] = self.buf[cursor..cursor + 4]
                .try_into()
                .expect("checked 4-byte slice");
            let frame_len = u32::from_le_bytes(hdr);
            let body_len = match validate_frame_len(frame_len) {
                Ok(n) => n,
                Err(e) => {
                    self.poisoned = true;
                    self.buf.clear();
                    return Err(e);
                }
            };

            let total_len = 4usize + body_len;
            if self.buf.len() - cursor < total_len {
                break;
            }

            let ver_bytes: [u8; 4] = self.buf[cursor + 4..cursor + 8]
                .try_into()
                .expect("checked 4-byte slice");
            let version = u32::from_le_bytes(ver_bytes);
            if let Err(e) = validate_protocol_version(version) {
                self.poisoned = true;
                self.buf.clear();
                return Err(e);
            }

            frames.push(self.buf[cursor + 8..cursor + total_len].to_vec());
            cursor += total_len;
        }

        if cursor > 0 {
            self.buf.drain(..cursor);
        }
        Ok(frames)
    }
}

/// 将已编码消息体封装成标准线协议帧（`[len][version][payload]`）并写入 [`Write`] 目标。
///
/// - `writer`：实现 [`Write`] 的输出流或缓冲区；
/// - `payload`：由 `bincode_next` 编码后的消息字节序列。
///
/// # 错误
/// 当载荷长度加上版本头超过 [`MAX_FRAME_SIZE`] 或底层写入失败时返回 [`ProtoError`]。
pub fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> Result<(), ProtoError> {
    let frame_len_usize = (MIN_FRAME_BODY_LEN as usize)
        .checked_add(payload.len())
        .ok_or(ProtoError::FrameTooLarge {
            size: u32::MAX,
            max: MAX_FRAME_SIZE,
        })?;
    let frame_len = u32::try_from(frame_len_usize).map_err(|_| ProtoError::FrameTooLarge {
        size: u32::MAX,
        max: MAX_FRAME_SIZE,
    })?;
    validate_frame_len(frame_len)?;

    writer.write_all(&frame_len.to_le_bytes())?;
    writer.write_all(&PROTOCOL_VERSION.to_le_bytes())?;
    writer.write_all(payload)?;
    Ok(())
}

/// 从同步 [`Read`] 流中精确读取下一条完整线协议帧并返回其载荷（不含 4 字节版本头）。
///
/// 会在读取 4 字节长度后立即校验上限与协议版本号，确保不会为超限帧分配大块内存。
///
/// # 错误
/// 遇 EOF、超限帧、不支持的协议版本或 I/O 错误时返回 [`ProtoError`]。
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, ProtoError> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let frame_len = u32::from_le_bytes(len_buf);
    let body_len = validate_frame_len(frame_len)?;

    let mut ver_buf = [0u8; 4];
    reader.read_exact(&mut ver_buf)?;
    let version = u32::from_le_bytes(ver_buf);
    validate_protocol_version(version)?;

    let mut payload = vec![0u8; body_len - MIN_FRAME_BODY_LEN as usize];
    reader.read_exact(&mut payload)?;
    Ok(payload)
}
