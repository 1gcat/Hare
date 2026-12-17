//! LSP Content-Length 帧的编解码工具。
//!
//! 本模块提供纯同步函数与状态机，不依赖 tokio。异步 I/O 由各 crate 自行处理。

use std::io::Write;

use serde_json::value::RawValue;

use crate::error::{JsonRpcError, ProtocolError};
use crate::jsonrpc::{Message, RequestId};

/// 单帧的最大字节数（16 MB）。
/// 超过此大小的帧视为无效，防止内存溢出。
pub const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

/// LSP 帧头部的最大字节数限制（512 字节）。
/// 防止恶意或损坏的发送方发送无限长的头部行。
pub const MAX_HEADER_SIZE: usize = 512;

/// 帧头解析状态机的内部阶段。
///
/// 仅限 `FrameHeaderParser` 内部使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    /// 正在逐字节读取帧头行。
    Reading,
    /// 已遇到空行并解析出合法 `Content-Length`，本帧头解析完成。
    Done,
    /// 帧头格式非法或超出长度上限，已进入终结失败态。
    Failed,
}

/// 纯同步 LSP `Content-Length` 帧头状态机（零堆分配、不依赖 `tokio`）。
///
/// 供 `plugin-host` 与 `plugin-sdk-rust` 的帧读取路径逐字节扫描帧头：
/// 累计头部字节超过 `MAX_HEADER_SIZE`（512 字节）、重复出现 `Content-Length`、
/// 空白或格式非法的头行、缺失 `Content-Length` 或帧体超过 `MAX_FRAME_SIZE` 时立即报错。
pub struct FrameHeaderParser {
    /// 当前正在累积的单行字节缓冲（不含 `\n`，受 `MAX_HEADER_SIZE` 约束无须堆分配）。
    line_buf: [u8; MAX_HEADER_SIZE],
    /// 当前行在 `line_buf` 中已写入的字节数。
    line_len: usize,
    /// 本帧头累计已接收字节数（含 `\r`、`\n` 与空行）。
    total_bytes: usize,
    /// 已解析出的 `Content-Length` 值；`None` 表示尚未遇到该头。
    content_length: Option<usize>,
    /// 状态机当前所处阶段。
    state: ParserState,
}

impl Default for FrameHeaderParser {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameHeaderParser {
    /// 创建一个新的有界帧头解析状态机，准备解析下一帧的头部。
    pub fn new() -> Self {
        Self {
            line_buf: [0u8; MAX_HEADER_SIZE],
            line_len: 0,
            total_bytes: 0,
            content_length: None,
            state: ParserState::Reading,
        }
    }

    /// 喂入单个字节并推进帧头解析。
    ///
    /// 参数：`b` - 输入流中的下一个字节。
    /// 返回：`Ok(None)` 表示头部尚未结束；`Ok(Some(len))` 表示遇到空行（仅 `\r\n` 或 `\n`）且头部合法，返回帧体长度 `len`。
    /// 错误：累计头部超过 `MAX_HEADER_SIZE`、重复 `Content-Length`、缺失 `Content-Length`、空白/非法头行或 `len > MAX_FRAME_SIZE` 时返回 `ProtocolError::InvalidFrame`。
    pub fn push_byte(&mut self, b: u8) -> Result<Option<usize>, ProtocolError> {
        match self.state {
            ParserState::Done => {
                return Err(ProtocolError::InvalidFrame(
                    "frame header parser already completed".into(),
                ));
            }
            ParserState::Failed => {
                return Err(ProtocolError::InvalidFrame(
                    "frame header parser in failed state".into(),
                ));
            }
            ParserState::Reading => {}
        }

        self.total_bytes += 1;
        if self.total_bytes > MAX_HEADER_SIZE {
            self.state = ParserState::Failed;
            return Err(ProtocolError::InvalidFrame(format!(
                "header exceeds {} bytes",
                MAX_HEADER_SIZE
            )));
        }

        if b == b'\n' {
            let raw_line = &self.line_buf[..self.line_len];
            // 仅接受 CRLF 或 LF 结束：最多剥离行尾单个 '\r'，保留其余内容以拒绝 "\r\r\n" 或纯空格行。
            let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if line.is_empty() {
                self.line_len = 0;
                return match self.content_length {
                    Some(len) => {
                        self.state = ParserState::Done;
                        Ok(Some(len))
                    }
                    None => {
                        self.state = ParserState::Failed;
                        Err(ProtocolError::InvalidFrame("missing Content-Length".into()))
                    }
                };
            }

            if let Err(e) = parse_header_line(line, &mut self.content_length) {
                self.state = ParserState::Failed;
                return Err(e);
            }
            self.line_len = 0;
            return Ok(None);
        }

        debug_assert!(self.line_len < MAX_HEADER_SIZE);
        self.line_buf[self.line_len] = b;
        self.line_len += 1;
        Ok(None)
    }
}

/// 校验并解析单条非空头部字段行（`Name: Value`），将合法 `Content-Length` 写入 `content_length`。
///
/// 参数：`line` - 已剥离换行符的非空头行字节切片；`content_length` - 累计的帧长度槽位。
/// 返回：合法返回 `Ok(())`；重复或格式非法时返回 `ProtocolError::InvalidFrame`。
fn parse_header_line(line: &[u8], content_length: &mut Option<usize>) -> Result<(), ProtocolError> {
    let Some(colon_pos) = line.iter().position(|&b| b == b':') else {
        return Err(ProtocolError::InvalidFrame(
            "malformed header line: missing ':'".into(),
        ));
    };
    let name = &line[..colon_pos];
    let value = &line[colon_pos + 1..];

    if name.is_empty() || !name.iter().all(|&b| is_header_name_byte(b)) {
        return Err(ProtocolError::InvalidFrame("malformed header name".into()));
    }

    if value.iter().any(|&b| b.is_ascii_control() && b != b'\t') {
        return Err(ProtocolError::InvalidFrame(
            "invalid control character in header value".into(),
        ));
    }

    if name.eq_ignore_ascii_case(b"Content-Length") {
        if content_length.is_some() {
            return Err(ProtocolError::InvalidFrame(
                "duplicate Content-Length header".into(),
            ));
        }
        let trimmed = trim_ows(value);
        if trimmed.is_empty() || !trimmed.iter().all(|b| b.is_ascii_digit()) {
            return Err(ProtocolError::InvalidFrame("bad Content-Length".into()));
        }
        let len_str = std::str::from_utf8(trimmed)
            .map_err(|_| ProtocolError::InvalidFrame("bad Content-Length".into()))?;
        let len = len_str
            .parse::<usize>()
            .map_err(|_| ProtocolError::InvalidFrame("bad Content-Length".into()))?;
        if len > MAX_FRAME_SIZE {
            return Err(ProtocolError::InvalidFrame(format!(
                "Content-Length too large: {}",
                len
            )));
        }
        *content_length = Some(len);
    }

    Ok(())
}

/// 判断字节是否为合法 HTTP/LSP 头部字段名字符（RFC 7230 tchar）。
fn is_header_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// 剥离头部字段值首尾的可选线性空白（ASCII 空格 `' '` 与水平制表符 `'\t'`）。
fn trim_ows(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first == b' ' || first == b'\t' {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = s.split_last() {
        if last == b' ' || last == b'\t' {
            s = rest;
        } else {
            break;
        }
    }
    s
}

/// 将 LSP `Content-Length` 帧头写入调用方栈缓冲区并返回写入长度。
///
/// 参数：`payload_len` - 帧体字节长度；`buf` - 至少 64 字节的栈上缓冲区。
/// 返回：写入 `buf` 前缀的帧头字节数。
pub fn format_frame_header(payload_len: usize, buf: &mut [u8; 64]) -> usize {
    let mut cursor = std::io::Cursor::new(&mut buf[..]);
    write!(cursor, "Content-Length: {}\r\n\r\n", payload_len)
        .expect("64 字节栈缓冲足够容纳 Content-Length 帧头");
    cursor.position() as usize
}

/// 将 payload 编码为完整的 LSP Content-Length 帧格式。
///
/// 返回 `Content-Length: N\r\n\r\n{payload}` 格式的字节序列，
/// 可直接写入任意 `AsyncWrite` 或 `Write`。
///
pub fn encode_frame(payload: &[u8]) -> Vec<u8> {
    let mut header_buf = [0u8; 64];
    let header_len = format_frame_header(payload.len(), &mut header_buf);
    let mut frame = Vec::with_capacity(header_len + payload.len());
    frame.extend_from_slice(&header_buf[..header_len]);
    frame.extend_from_slice(payload);
    frame
}

/// 带帧长上限预检的 LSP 帧编码函数。
///
/// 参数：`payload` - 待编码的 JSON 字节切片。
/// 返回：编码后的完整帧字节序列。
/// 错误：当 `payload.len() > MAX_FRAME_SIZE` 时返回 `ProtocolError::InvalidFrame`。
pub fn encode_frame_checked(payload: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err(ProtocolError::InvalidFrame(format!(
            "frame payload too large: {} > {}",
            payload.len(),
            MAX_FRAME_SIZE
        )));
    }
    Ok(encode_frame(payload))
}

/// 判断字符串是否为“疑似二进制数据”（如 base64 编码的图标/资源字节）。
///
/// 启发式规则：
/// - 长度超过阈值（64 字符）；
/// - base64 字母表（A-Za-z0-9+/=）字符占比超过 98%——
///   普通文本/JSON 含空格、标点与非 ASCII 字符，占比会显著更低。
fn looks_like_base64(s: &str) -> bool {
    if s.len() <= 64 {
        return false;
    }
    // base64 字母表（A-Za-z0-9+/=）覆盖绝大多数字符即判定为疑似二进制。
    // 普通文本含空格、标点与非 ASCII 字符，占比会被显著拉低。
    let total = s.chars().count() as f64;
    let base64_chars = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        .count() as f64;
    base64_chars / total > 0.98
}

/// 将 JSON 值转换为适合 debug 日志展示的形式：
/// 文本结构完整保留，疑似二进制的长 base64 字符串替换为
/// `"<base64 len=... prefix=...>"` 摘要，避免日志被二进制数据刷屏。
pub fn summarize_value(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::String(s) if looks_like_base64(s) => {
            let prefix: String = s.chars().take(64).collect();
            serde_json::Value::String(format!("<base64 len={} prefix={}>", s.len(), prefix))
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(summarize_value).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, val)| (k.clone(), summarize_value(val)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// 用于 debug 日志展示的轻量消息摘要（避免改写 `RawValue` 或暴露大段 base64 数据）。
#[derive(Debug)]
pub enum SummarizedMessage {
    /// 请求摘要。
    Request {
        /// JSON-RPC 版本。
        jsonrpc: String,
        /// 请求标识。
        id: RequestId,
        /// 方法名。
        method: String,
        /// 摘要化后的参数值。
        params: serde_json::Value,
    },
    /// 响应摘要。
    Response {
        /// JSON-RPC 版本。
        jsonrpc: String,
        /// 对应请求标识。
        id: RequestId,
        /// 摘要化后的成功返回值。
        result: Option<serde_json::Value>,
        /// 错误对象。
        error: Option<JsonRpcError>,
    },
    /// 通知摘要。
    Notification {
        /// JSON-RPC 版本。
        jsonrpc: String,
        /// 通知方法名。
        method: String,
        /// 摘要化后的通知参数。
        params: serde_json::Value,
    },
}

/// 将可选 `RawValue` 转换为适合 debug 日志展示的值（仅在开启 DEBUG 时调用）。
///
/// 参数：`raw` - 可选原始 JSON 切片。
/// 返回：摘要化后的 `serde_json::Value`。
pub fn summarize_raw(raw: Option<&RawValue>) -> serde_json::Value {
    let Some(raw) = raw else {
        return serde_json::Value::Null;
    };
    match serde_json::from_str::<serde_json::Value>(raw.get()) {
        Ok(val) => summarize_value(&val),
        Err(_) => serde_json::Value::String(format!("<raw len={}>", raw.get().len())),
    }
}

/// 将 JSON-RPC 消息转换为适合 debug 日志完整展示的格式
/// （二进制数据字段被摘要，其余原样；仅在开启 DEBUG 时调用）。
pub fn summarize_message(msg: &Message) -> SummarizedMessage {
    match msg {
        Message::Request(req) => SummarizedMessage::Request {
            jsonrpc: req.jsonrpc.clone(),
            id: req.id.clone(),
            method: req.method.clone(),
            params: summarize_raw(req.params.as_deref()),
        },
        Message::Response(resp) => SummarizedMessage::Response {
            jsonrpc: resp.jsonrpc.clone(),
            id: resp.id.clone(),
            result: resp.result.as_ref().map(|r| summarize_raw(Some(r))),
            error: resp.error.clone(),
        },
        Message::Notification(notif) => SummarizedMessage::Notification {
            jsonrpc: notif.jsonrpc.clone(),
            method: notif.method.clone(),
            params: summarize_raw(notif.params.as_deref()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 普通文本结构必须完整保留（含嵌套数组/对象）。
    #[test]
    fn summarize_keeps_text_structure() {
        let v = json!({
            "name": "hello",
            "list": [1, 2, {"deep": "world"}],
        });
        assert_eq!(summarize_value(&v), v);
    }

    /// 短 base64 字符串（< 64 字符）不算二进制，原样展示。
    #[test]
    fn summarize_keeps_short_base64() {
        let s = "aGVsbG8=";
        assert_eq!(summarize_value(&json!(s)), json!("aGVsbG8="));
    }

    /// 长 base64 字符串（如图标/资源字节）替换为摘要。
    #[test]
    fn summarize_masks_long_base64() {
        // 手工构造的 base64 样例："Hare" 重复 20 次的 base64 编码
        // （WmVyb0xhdW5jaA== 是 "Hare" 的 base64）。
        let unit = "WmVyb0xhdW5jaA==";
        let b64 = unit.repeat(20);
        let summarized = summarize_value(&json!(b64));
        let s = summarized.as_str().expect("仍是字符串");
        assert!(s.starts_with("<base64 len="), "应被摘要: {}", s);
        assert!(s.contains(&b64[..16]), "摘要应包含前缀");
    }

    /// 普通长文本（如模型回复）即使很长也不应被误判为二进制。
    #[test]
    fn summarize_keeps_long_text() {
        let text = "这是普通的模型回复文本，".repeat(50);
        assert_eq!(summarize_value(&json!(text)), json!(text));
    }

    /// 纯小写字母长串（无空格）是合法 base64 形态，应被摘要。
    #[test]
    fn summarize_masks_pure_lowercase_long_string() {
        let s = "a".repeat(80);
        let summarized = summarize_value(&json!(s));
        let out = summarized.as_str().expect("仍是字符串");
        assert!(
            out.starts_with("<base64 len="),
            "纯小写长串应被摘要: {}",
            out
        );
    }

    /// 带空格的英文长文本不算 base64，原样保留。
    #[test]
    fn summarize_keeps_long_english_with_spaces() {
        let text = "the quick brown fox jumps over the lazy dog ".repeat(10);
        assert_eq!(summarize_value(&json!(text)), json!(text));
    }

    /// 有界帧头解析器必须拒绝超长未终止头、重复 Content-Length、空白行，并校验发送帧长上限。
    #[test]
    fn bounded_header_rejects_unterminated_stream_and_duplicate_length() {
        // 1. 推送 513 字节 'a'（无 '\n'）→ 在第 513 字节立即返回 Err(InvalidFrame)
        let mut p = FrameHeaderParser::new();
        for _ in 0..MAX_HEADER_SIZE {
            assert!(matches!(p.push_byte(b'a'), Ok(None)));
        }
        assert!(matches!(
            p.push_byte(b'a'),
            Err(crate::error::ProtocolError::InvalidFrame(_))
        ));

        // 2. 推送重复 Content-Length 头 → 返回 Err(InvalidFrame)
        let mut p = FrameHeaderParser::new();
        let dup = b"Content-Length: 2\r\ncontent-length: 2\r\n\r\n";
        let mut got_err = false;
        for &b in dup {
            if matches!(
                p.push_byte(b),
                Err(crate::error::ProtocolError::InvalidFrame(_))
            ) {
                got_err = true;
                break;
            }
        }
        assert!(got_err, "重复 Content-Length 头必须返回 InvalidFrame");

        // 3. ASCII 大小写不敏感解析 Content-Length
        let mut p = FrameHeaderParser::new();
        let valid = b"content-length: 4\r\n\r\n";
        let mut parsed = None;
        for &b in valid {
            if let Some(len) = p.push_byte(b).expect("合法帧头不应失败") {
                parsed = Some(len);
                break;
            }
        }
        assert_eq!(parsed, Some(4));

        // 4. 仅含空格的空白行不是合法结束行，必须被拒绝
        let mut p = FrameHeaderParser::new();
        let spaces_line = b"Content-Length: 4\r\n   \r\n";
        let mut got_err = false;
        for &b in spaces_line {
            if matches!(
                p.push_byte(b),
                Err(crate::error::ProtocolError::InvalidFrame(_))
            ) {
                got_err = true;
                break;
            }
        }
        assert!(got_err, "纯空格行必须被拒绝");

        // 5. 发送预检拒绝超过 MAX_FRAME_SIZE 的载荷
        assert!(matches!(
            encode_frame_checked(&vec![0u8; MAX_FRAME_SIZE + 1]),
            Err(crate::error::ProtocolError::InvalidFrame(_))
        ));
        assert!(encode_frame_checked(b"{}").is_ok());
    }

    /// 覆盖 LF 换行、Content-Type 共存、缺失/非法/超大 Content-Length 与 512 字节边界。
    #[test]
    fn header_parser_edge_cases() {
        let parse = |bytes: &[u8]| -> Result<Option<usize>, ProtocolError> {
            let mut p = FrameHeaderParser::new();
            for &b in bytes {
                if let Some(len) = p.push_byte(b)? {
                    return Ok(Some(len));
                }
            }
            Ok(None)
        };

        // 仅 LF 空行结束头
        assert_eq!(parse(b"Content-Length: 12\n\n").unwrap(), Some(12));
        // 带 Content-Type 的标准 LSP 头
        assert_eq!(
            parse(b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: 8\r\n\r\n")
                .unwrap(),
            Some(8)
        );
        // 缺失 Content-Length 的空头行
        assert!(matches!(
            parse(b"\r\n"),
            Err(ProtocolError::InvalidFrame(_))
        ));
        assert!(matches!(parse(b"\n"), Err(ProtocolError::InvalidFrame(_))));
        // 双 '\r' 空行与纯制表符行均非法
        assert!(matches!(
            parse(b"Content-Length: 4\r\n\r\r\n"),
            Err(ProtocolError::InvalidFrame(_))
        ));
        assert!(matches!(
            parse(b"Content-Length: 4\r\n\t\n"),
            Err(ProtocolError::InvalidFrame(_))
        ));
        // 带 '+' 号或非数字或超上限长度均拒绝
        assert!(matches!(
            parse(b"Content-Length: +4\r\n\r\n"),
            Err(ProtocolError::InvalidFrame(_))
        ));
        assert!(matches!(
            parse(format!("Content-Length: {}\r\n\r\n", MAX_FRAME_SIZE + 1).as_bytes()),
            Err(ProtocolError::InvalidFrame(_))
        ));
        // 恰好 MAX_FRAME_SIZE 合法
        assert_eq!(
            parse(format!("Content-Length: {}\r\n\r\n", MAX_FRAME_SIZE).as_bytes()).unwrap(),
            Some(MAX_FRAME_SIZE)
        );

        // 恰好 512 字节合法头成功
        let prefix = b"Content-Length: 4\r\nX-Pad: ";
        let suffix = b"\r\n\r\n";
        let pad_len = MAX_HEADER_SIZE - prefix.len() - suffix.len();
        let mut exact_512 = Vec::with_capacity(MAX_HEADER_SIZE);
        exact_512.extend_from_slice(prefix);
        exact_512.resize(prefix.len() + pad_len, b'x');
        exact_512.extend_from_slice(suffix);
        assert_eq!(exact_512.len(), MAX_HEADER_SIZE);
        assert_eq!(parse(&exact_512).unwrap(), Some(4));
    }
}
