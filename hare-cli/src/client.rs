//! 零依赖 HTTP/1.1 客户端（基于 `std::net::TcpStream`），与 Hare 主进程的 CLI HTTP 服务通信。

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

/// TCP 建立连接超时。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// HTTP 请求写入超时。
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// HTTP 响应读取超时（默认 30 秒）。
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// HTTP 响应体最大允许字节数（16 MiB）。
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// HTTP 响应头（含状态行或 chunk trailer）最大允许字节数（64 KiB）。
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// 单个 chunk 长度行或块尾 CRLF 行最大允许字节数（8 KiB）。
const MAX_CHUNK_LINE_BYTES: usize = 8 * 1024;

/// 服务端返回的非 2xx 结构化 JSON 错误响应（如 `{ "ok": false, "code": ..., "error": ..., "traceId": ... }`）。
#[derive(Debug)]
pub struct StructuredHttpError {
    /// HTTP 状态码。
    pub status: u16,
    /// 服务端返回的 JSON 错误载荷。
    pub payload: Value,
}

impl std::fmt::Display for StructuredHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(err) = self.payload.get("error").and_then(|v| v.as_str()) {
            write!(f, "HTTP {}：{}", self.status, err)
        } else {
            write!(f, "HTTP {}：{}", self.status, self.payload)
        }
    }
}

impl std::error::Error for StructuredHttpError {}

/// 标记 TCP 建连阶段（地址解析或 `connect_timeout`）的 I/O 失败，
/// 以便 `is_connection_error` 将建连超时与建连成功后的响应读取超时区分开。
#[derive(Debug)]
struct ConnectError(std::io::Error);

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "连接 Hare 主程序失败：{}", self.0)
    }
}

impl std::error::Error for ConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// 连接失败时的提示文案：提醒用户保持 Hare 主程序运行。
pub const CONNECTION_HINT: &str = "\
无法连接到 Hare 主程序。

Hare 主程序当前未在运行。请先启动 Hare 并保持其运行，然后再执行本命令。";

/// 判断错误是否属于「无法连接 Hare 主进程」类。
///
/// token 文件缺失或建连失败均返回 `true`（含 `connect_timeout` 超时）；
/// 建连成功后发生的读写超时（`TimedOut` / `WouldBlock`）返回 `false`，避免误报主程序未运行。
///
/// 参数：`err` - 待分类的错误链。
/// 返回：属于未连接/无法连接错误时返回 `true`，否则返回 `false`。
pub fn is_connection_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<ConnectError>().is_some()
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io_err| {
                    !matches!(io_err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
                })
    })
}

/// 连接到 Hare 主进程 HTTP 服务的零依赖客户端。
///
/// 仅在 hare-cli 的 main.rs 中使用：加载 cli-token.json
/// 得到连接信息，再通过本机 loopback `TcpStream` 发送带 Bearer 鉴权的 HTTP/1.1 请求。
pub struct CliClient {
    /// CLI HTTP 服务监听地址（默认 127.0.0.1）。
    host: String,
    /// CLI HTTP 服务端口（默认 51429，实际以 cli-token.json 为准）。
    port: u16,
    /// Bearer 鉴权 token，由主进程启动时生成并写入 cli-token.json。
    token: String,
    /// HTTP 响应读取超时（默认 30 秒，仅测试可注入更短值以加速超时用例）。
    read_timeout: Duration,
}

impl CliClient {
    /// 从 `cli-token.json` 加载连接信息并初始化客户端。
    ///
    /// 参数：无。
    /// 返回：初始化完成的 `CliClient`；token 文件缺失、读取失败或 JSON 非法时返回错误。
    pub fn load() -> Result<Self> {
        let app_data = dirs_data()?;
        let token_path = app_data.join("cli-token.json");
        let content = std::fs::read_to_string(&token_path).with_context(|| {
            format!(
                "无法读取 CLI token 文件 {:?}。Hare 是否正在运行？",
                token_path
            )
        })?;
        let token_data: Value = serde_json::from_str(&content)?;
        Ok(Self {
            host: token_data["host"]
                .as_str()
                .unwrap_or("127.0.0.1")
                .to_string(),
            port: token_data["port"].as_u64().unwrap_or(51429) as u16,
            token: token_data["token"].as_str().unwrap_or("").to_string(),
            read_timeout: READ_TIMEOUT,
        })
    }

    /// 按显式主机、端口与鉴权 token 构造客户端（用于离线隔离测试）。
    ///
    /// 参数：`host` - 目标主机；`port` - 目标端口；`token` - Bearer 令牌。
    /// 返回：`Ok(CliClient)`。
    #[cfg(test)]
    pub(crate) fn new_with_endpoint(
        host: impl Into<String>,
        port: u16,
        token: impl Into<String>,
    ) -> Result<Self> {
        Ok(Self {
            host: host.into(),
            port,
            token: token.into(),
            read_timeout: READ_TIMEOUT,
        })
    }

    /// 覆盖测试用响应读取超时，避免超时用例等待默认 30 秒。
    ///
    /// 参数：`timeout` - 响应读取超时时长。
    /// 返回：更新超时配置后的 `CliClient`。
    #[cfg(test)]
    pub(crate) fn with_read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self
    }

    /// 健康检查：`GET /v1/ping`，主程序在线时返回 `{"pong": true}`。
    pub fn ping(&self) -> Result<Value> {
        self.get("/v1/ping")
    }

    /// 发送 GET 请求并解析 JSON 响应。
    pub fn get(&self, path: &str) -> Result<Value> {
        self.request("GET", path, None)
    }

    /// 发送 PUT 请求并解析 JSON 响应。
    pub fn put(&self, path: &str, body: Value) -> Result<Value> {
        self.request("PUT", path, Some(&body))
    }

    /// 发送 POST 请求并解析 JSON 响应。
    pub fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.request("POST", path, Some(&body))
    }

    /// 通过 `std::net::TcpStream` 发送单次 `Connection: close` HTTP/1.1 请求并解析响应。
    ///
    /// 参数：`method` - HTTP 方法名；`path` - 以 `/` 开头的请求路径（可含查询串）；`body` - 可选 JSON 请求体。
    /// 返回：2xx 响应体解析后的 JSON `Value`；建连/读写超时、协议非法、响应超限或非 2xx 时返回错误
    /// （结构化错误 JSON 以 `StructuredHttpError` 返回）。
    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let raw_host = normalize_host(&self.host)?;
        validate_request_path(path)?;
        validate_header_value(&self.token, "Authorization token")?;

        let body_bytes = body
            .map(serde_json::to_vec)
            .transpose()
            .context("序列化 JSON 请求体失败")?;

        let mut stream = connect_with_timeout(raw_host, self.port)?;
        stream
            .set_write_timeout(Some(WRITE_TIMEOUT))
            .context("设置 HTTP 写入超时失败")?;
        stream
            .set_read_timeout(Some(self.read_timeout))
            .context("设置 HTTP 读取超时失败")?;

        let host_header = format_host_header(raw_host, self.port);
        // 合并请求头与请求体后一次写出，避免拆成两个 TCP 包引发延迟确认或对端只读首包就关闭时触发 RST。
        let body_len = body_bytes.as_deref().map_or(0, |bytes| bytes.len());
        let mut req = Vec::with_capacity(
            128 + method.len() + path.len() + host_header.len() + self.token.len() + body_len,
        );
        write!(
            req,
            "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n",
            self.token
        )
        .expect("writing to Vec<u8> cannot fail");
        if let Some(bytes) = body_bytes.as_deref() {
            write!(
                req,
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                bytes.len()
            )
            .expect("writing to Vec<u8> cannot fail");
            req.extend_from_slice(bytes);
        } else {
            req.extend_from_slice(b"\r\n");
        }

        stream.write_all(&req).context("发送 HTTP 请求失败")?;
        stream.flush().context("刷新 HTTP 请求缓冲失败")?;

        let mut reader = BufReader::new(stream);
        let (status, framing) = read_response_head(&mut reader)?;
        let resp_body = if matches!(status, 204 | 304) {
            Vec::new()
        } else {
            read_response_body(&mut reader, framing)?
        };
        parse_response(status, &resp_body)
    }
}

/// 响应体长度与传输分帧方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFraming {
    /// `Transfer-Encoding: chunked` 分块传输编码。
    Chunked,
    /// `Content-Length` 显式声明的字节数。
    ContentLength(u64),
    /// 无分块且无长度头，读取至对端关闭连接。
    ReadToEof,
}

/// 剥离可选 IPv6 方括号并拒绝空主机或控制字符，防止 CRLF 注入。
///
/// 参数：`host` - 原始主机字符串（如 `127.0.0.1`、`::1`、`[::1]`）。
/// 返回：不含方括号的规范主机名；非法时返回错误。
fn normalize_host(host: &str) -> Result<&str> {
    validate_header_value(host, "Host")?;
    let trimmed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if trimmed.is_empty() || trimmed.bytes().any(|b| b == b' ') {
        anyhow::bail!("HTTP Host 非法");
    }
    Ok(trimmed)
}

/// 格式化 HTTP/1.1 `Host` 头，IPv6 字面量自动包裹方括号。
///
/// 参数：`raw_host` - 不含方括号的主机名或 IP；`port` - 端口号。
/// 返回：形如 `127.0.0.1:51429` 或 `[::1]:51429` 的请求头值。
fn format_host_header(raw_host: &str, port: u16) -> String {
    if raw_host.contains(':') {
        format!("[{raw_host}]:{port}")
    } else {
        format!("{raw_host}:{port}")
    }
}

/// 校验请求目标为以 `/` 开头的 origin-form 路径且不含控制字符或空格，防止 CRLF 注入。
///
/// 参数：`path` - 待发送的请求路径（可含查询参数）。
/// 返回：合法时返回 `Ok(())`；否则返回错误。
fn validate_request_path(path: &str) -> Result<()> {
    if !path.starts_with('/') {
        anyhow::bail!("HTTP 请求路径必须以 '/' 开头");
    }
    if path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b' ') {
        anyhow::bail!("HTTP 请求路径包含非法控制字符或空格");
    }
    Ok(())
}

/// 校验 HTTP 请求头值不含 CR/LF/NUL 等 ASCII 控制字符。
///
/// 参数：`value` - 请求头值片段；`field` - 错误提示字段名。
/// 返回：合法时返回 `Ok(())`；否则返回错误。
fn validate_header_value(value: &str, field: &str) -> Result<()> {
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        anyhow::bail!("HTTP {field} 包含非法控制字符");
    }
    Ok(())
}

/// 解析目标地址并按 `CONNECT_TIMEOUT` 尝试建连（IP 字面量跳过 DNS，多地址依次回退）。
///
/// 参数：`raw_host` - 不含方括号的主机名或 IP；`port` - 目标端口。
/// 返回：已建立的 `TcpStream`；解析失败或所有候选地址均无法连通时返回 `ConnectError`。
fn connect_with_timeout(raw_host: &str, port: u16) -> Result<TcpStream> {
    let addrs: Vec<SocketAddr> = match raw_host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => (raw_host, port)
            .to_socket_addrs()
            .map_err(|e| anyhow::Error::new(ConnectError(e)))?
            .collect(),
    };
    if addrs.is_empty() {
        return Err(anyhow::Error::new(ConnectError(std::io::Error::new(
            ErrorKind::AddrNotAvailable,
            format!("无法解析地址 {raw_host}:{port}"),
        ))));
    }

    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(anyhow::Error::new(ConnectError(last_err.expect(
        "addrs non-empty guarantees at least one connect attempt",
    ))))
}

/// 读取并解析 HTTP/1.x 状态行与响应头，总头字节数受 `MAX_HEADER_BYTES` 限制。
///
/// 参数：`reader` - 包裹 `TcpStream` 的缓冲读取器。
/// 返回：`(状态码, BodyFraming)`；对端提前断开、响应头超限或格式/编码不受支持时返回错误。
fn read_response_head<R: BufRead>(reader: &mut R) -> Result<(u16, BodyFraming)> {
    let mut remaining = MAX_HEADER_BYTES;
    let mut line_buf = Vec::new();

    let n = read_bounded_line(
        reader,
        &mut remaining,
        &mut line_buf,
        MAX_HEADER_BYTES,
        "响应头",
    )?;
    if n == 0 {
        anyhow::bail!("服务端提前关闭连接，未返回 HTTP 状态行");
    }
    let status = parse_status_line(trim_crlf(&line_buf))?;

    let mut is_chunked = false;
    let mut content_length: Option<u64> = None;

    loop {
        let n = read_bounded_line(
            reader,
            &mut remaining,
            &mut line_buf,
            MAX_HEADER_BYTES,
            "响应头",
        )?;
        if n == 0 {
            anyhow::bail!("HTTP 响应头不完整（缺少空行终止符）");
        }
        let line = trim_crlf(&line_buf);
        if line.is_empty() {
            break;
        }
        let line_str = std::str::from_utf8(line).context("HTTP 响应头不是有效 UTF-8")?;
        let (name, value) = line_str.split_once(':').context("HTTP 响应头格式非法")?;
        let name = name.trim();
        let value = value.trim();

        if name.eq_ignore_ascii_case("transfer-encoding") {
            for coding in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if coding.eq_ignore_ascii_case("chunked") {
                    if is_chunked {
                        anyhow::bail!("HTTP Transfer-Encoding 重复包含 chunked");
                    }
                    is_chunked = true;
                } else {
                    anyhow::bail!("不支持的 HTTP Transfer-Encoding：{coding}");
                }
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                anyhow::bail!("HTTP Content-Length 非法：{value}");
            }
            let len: u64 = value
                .parse()
                .map_err(|_| anyhow::anyhow!("HTTP 响应体超过 {} 字节上限", MAX_RESPONSE_BYTES))?;
            if let Some(prev) = content_length
                && prev != len
            {
                anyhow::bail!("HTTP 响应包含冲突的 Content-Length 头");
            }
            if len > MAX_RESPONSE_BYTES as u64 {
                anyhow::bail!("HTTP 响应体超过 {} 字节上限", MAX_RESPONSE_BYTES);
            }
            content_length = Some(len);
        }
    }

    // RFC 9112 §6.3：同时存在时 Transfer-Encoding 优先于 Content-Length。
    let framing = if is_chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        BodyFraming::ContentLength(len)
    } else {
        BodyFraming::ReadToEof
    };
    Ok((status, framing))
}

/// 解析 HTTP/1.0 或 HTTP/1.1 状态行，提取 3 位状态码。
///
/// 参数：`line` - 已剥离末尾 CR/LF 的状态行字节。
/// 返回：HTTP 状态码（100..=599）；格式非法时返回错误。
fn parse_status_line(line: &[u8]) -> Result<u16> {
    let text = std::str::from_utf8(line).context("HTTP 状态行不是有效 UTF-8")?;
    let mut parts = text.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let code_str = parts.next().unwrap_or("");
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        anyhow::bail!("不支持的 HTTP 协议版本：{version}");
    }
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        anyhow::bail!("HTTP 状态码非法：{code_str}");
    }
    code_str.parse::<u16>().context("解析 HTTP 状态码失败")
}

/// 按 `BodyFraming` 读取响应体，严格执行 `MAX_RESPONSE_BYTES`（16 MiB）上限。
///
/// 参数：`reader` - 响应头之后的缓冲读取器；`framing` - 响应体分帧方式。
/// 返回：完整响应体字节；超限、截断或分块格式错误时返回错误。
fn read_response_body<R: BufRead>(reader: &mut R, framing: BodyFraming) -> Result<Vec<u8>> {
    match framing {
        BodyFraming::Chunked => decode_chunked_body(reader),
        BodyFraming::ContentLength(len) => {
            if len > MAX_RESPONSE_BYTES as u64 {
                anyhow::bail!("HTTP 响应体超过 {} 字节上限", MAX_RESPONSE_BYTES);
            }
            let mut body = Vec::with_capacity(len.min(64 * 1024) as usize);
            reader
                .take(len)
                .read_to_end(&mut body)
                .context("读取 HTTP 响应体失败")?;
            if body.len() as u64 != len {
                anyhow::bail!(
                    "HTTP 响应体不完整（期望 {} 字节，实际 {} 字节）",
                    len,
                    body.len()
                );
            }
            Ok(body)
        }
        BodyFraming::ReadToEof => {
            let mut body = Vec::new();
            let limit = MAX_RESPONSE_BYTES as u64 + 1;
            reader
                .take(limit)
                .read_to_end(&mut body)
                .context("读取 HTTP 响应体失败")?;
            if body.len() > MAX_RESPONSE_BYTES {
                anyhow::bail!("HTTP 响应体超过 {} 字节上限", MAX_RESPONSE_BYTES);
            }
            Ok(body)
        }
    }
}

/// 按 RFC 9112 §7.1 解码 `Transfer-Encoding: chunked` 响应体并消费可选 trailer。
///
/// 参数：`reader` - 指向首个 chunk-size 行的缓冲读取器。
/// 返回：拼接后的原始响应体字节；分块格式非法、提前 EOF、行超限或总长度超过 16 MiB 时返回错误。
fn decode_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut line_buf = Vec::new();

    loop {
        let mut size_remaining = MAX_CHUNK_LINE_BYTES;
        let n = read_bounded_line(
            reader,
            &mut size_remaining,
            &mut line_buf,
            MAX_CHUNK_LINE_BYTES,
            "chunk 长度行",
        )?;
        if n == 0 {
            anyhow::bail!("chunked 响应意外结束（缺少分块长度）");
        }
        let chunk_size = parse_chunk_size(trim_crlf(&line_buf))?;

        if chunk_size == 0 {
            let mut trailer_remaining = MAX_HEADER_BYTES;
            loop {
                let tn = read_bounded_line(
                    reader,
                    &mut trailer_remaining,
                    &mut line_buf,
                    MAX_HEADER_BYTES,
                    "chunk trailer",
                )?;
                if tn == 0 {
                    anyhow::bail!("chunked 响应尾部不完整");
                }
                if trim_crlf(&line_buf).is_empty() {
                    break;
                }
            }
            return Ok(body);
        }

        if chunk_size > MAX_RESPONSE_BYTES.saturating_sub(body.len()) {
            anyhow::bail!("HTTP 响应体超过 {} 字节上限", MAX_RESPONSE_BYTES);
        }
        let expected_len = body.len() + chunk_size;
        reader
            .by_ref()
            .take(chunk_size as u64)
            .read_to_end(&mut body)
            .context("读取 chunked 响应体失败")?;
        if body.len() != expected_len {
            anyhow::bail!("chunked 响应体意外结束（分块数据不完整）");
        }

        let mut crlf_remaining = MAX_CHUNK_LINE_BYTES;
        let cn = read_bounded_line(
            reader,
            &mut crlf_remaining,
            &mut line_buf,
            MAX_CHUNK_LINE_BYTES,
            "chunk 结束符",
        )?;
        if cn == 0 || line_buf.as_slice() != b"\r\n" {
            anyhow::bail!("chunked 响应分块缺少 CRLF 结束符");
        }
    }
}

/// 解析 chunk 长度行（忽略 `;` 后的可选 chunk extension）。
///
/// 参数：`line` - 已剥离末尾 CR/LF 的 chunk 长度行。
/// 返回：解析后的分块字节长度；非法十六进制或溢出时返回错误。
fn parse_chunk_size(line: &[u8]) -> Result<usize> {
    let text = std::str::from_utf8(line).context("chunk 长度行不是有效 UTF-8")?;
    let size_part = text
        .split(';')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '\t']);
    if size_part.is_empty() || !size_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!("chunk 长度非法：{size_part}");
    }
    usize::from_str_radix(size_part, 16)
        .map_err(|_| anyhow::anyhow!("HTTP 响应体超过 {} 字节上限", MAX_RESPONSE_BYTES))
}

/// 从缓冲读取器读取最多 `remaining` 字节的单行（含 `\n`），避免对端缺少换行导致内存无限增长。
///
/// 参数：`reader` - 缓冲读取器；`remaining` - 剩余字节配额（按实际读取量扣减）；
///       `buf` - 复用输出缓冲区（调用前会被清空）；`limit` - 用于报错提示的总上限；`label` - 错误上下文名。
/// 返回：读取到的字节数（`0` 表示已到 EOF）；超限或底层 I/O 失败时返回错误（保留原始 `io::Error`）。
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    remaining: &mut usize,
    buf: &mut Vec<u8>,
    limit: usize,
    label: &str,
) -> Result<usize> {
    buf.clear();
    let mut total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).with_context(|| format!("读取 HTTP {label}失败")),
        };
        if available.is_empty() {
            return Ok(total);
        }
        let nl_pos = available.iter().position(|&b| b == b'\n');
        let take = nl_pos.map_or(available.len(), |pos| pos + 1);
        if take > *remaining {
            anyhow::bail!("HTTP {label}超过 {limit} 字节上限");
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        *remaining -= take;
        total += take;
        if nl_pos.is_some() {
            return Ok(total);
        }
    }
}

/// 剥离行尾可选的 `\n` 与 `\r`。
fn trim_crlf(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// 检查 HTTP 状态码并解析 JSON 响应体；非成功状态码若返回包含 `"ok": false` 或非空 `"error"` 的
/// JSON 对象，则返回 `StructuredHttpError` 供调用方按 `--json` / 人类可读格式渲染并退出非零；
/// 否则给出包含状态码与响应体的明确报错。
///
/// 参数：`status` - HTTP 响应状态码；`body` - 完整响应体字节。
/// 返回：2xx 响应解析后的 JSON `Value`；非 2xx 或 JSON 非法时返回错误。
fn parse_response(status: u16, body: &[u8]) -> Result<Value> {
    if !(200..300).contains(&status) {
        if let Ok(parsed) = serde_json::from_slice::<Value>(body)
            && is_structured_error_json(&parsed)
        {
            return Err(anyhow::Error::new(StructuredHttpError {
                status,
                payload: parsed,
            }));
        }
        let text = String::from_utf8_lossy(body);
        anyhow::bail!("HTTP {}：{}", status, text.trim());
    }
    serde_json::from_slice(body).context("响应不是有效 JSON")
}

/// 判断非 2xx 响应体是否为结构化错误 JSON 对象（含 `"ok": false` 或非空 `"error"` 字段）。
fn is_structured_error_json(value: &Value) -> bool {
    matches!(
        value,
        Value::Object(map)
            if map.get("ok").and_then(|v| v.as_bool()) == Some(false)
                || map.get("error").is_some_and(|v| !v.is_null())
    )
}

/// 解析用户 Home 目录。
///
/// Windows 上与 `dirs::home_dir()` 一样使用用户配置目录，不优先 `$HOME`：
/// Git Bash 等环境会设置 `$HOME`，若优先它，CLI 会找错 `.hare`。
/// 这里用 `%USERPROFILE%`，通常就是该配置目录。
/// Unix 上使用非空的 `$HOME`。
#[cfg(not(feature = "portable"))]
fn home_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))
            .map(std::path::PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
    }
}

/// 解析 Hare 应用数据目录。
///
/// - 标准模式：`$HOME/.hare`（与 platform path_resolver 一致）
/// - 便携模式（`feature = "portable"`）：可执行文件所在目录
fn dirs_data() -> Result<std::path::PathBuf> {
    #[cfg(feature = "portable")]
    {
        let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
        let dir = exe
            .parent()
            .map(|p| p.to_path_buf())
            .context("可执行文件路径没有父目录")?;
        Ok(dir)
    }
    #[cfg(not(feature = "portable"))]
    {
        let home = home_dir().context("无法获取用户 Home 目录")?;
        Ok(home.join(".hare"))
    }
}

#[cfg(test)]
mod dirs_data_tests {
    use super::dirs_data;

    #[test]
    #[cfg(feature = "portable")]
    fn dirs_data_portable_is_exe_dir() {
        let got = dirs_data().expect("portable dirs_data");
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert_eq!(got, exe_dir);
    }

    #[test]
    #[cfg(not(feature = "portable"))]
    fn dirs_data_standard_is_home_dot_hare() {
        let got = dirs_data().expect("standard dirs_data");
        let expected = super::home_dir().unwrap().join(".hare");
        assert_eq!(got, expected);
    }
}

#[cfg(test)]
mod http_client_tests {
    use super::*;
    use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    /// 从测试服务器连接读取完整的 HTTP/1.1 请求（方法行、小写键名请求头、可选请求体）。
    fn read_http_request(
        stream: &mut std::net::TcpStream,
    ) -> (String, Vec<(String, String)>, Vec<u8>) {
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader
            .read_line(&mut request_line)
            .expect("read request line");
        let request_line = request_line.trim_end_matches(&['\r', '\n'][..]).to_string();

        let mut headers = Vec::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).expect("read header line");
            assert!(n > 0, "unexpected EOF while reading headers");
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.is_empty() {
                break;
            }
            let (name, value) = trimmed.split_once(':').expect("header must contain ':'");
            let key = name.trim().to_ascii_lowercase();
            let val = value.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().expect("valid content-length");
            }
            headers.push((key, val));
        }

        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body).expect("read request body");
        }
        (request_line, headers, body)
    }

    fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn http_client_handles_get_post_put_and_bearer_header() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();

        let server = std::thread::spawn(move || {
            let mut captured = Vec::new();
            for reply in [
                r#"{"pong":true}"#,
                r#"{"results":["a"]}"#,
                r#"{"updated":true}"#,
            ] {
                let (mut stream, _) = listener.accept().expect("accept");
                captured.push(read_http_request(&mut stream));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                stream.write_all(resp.as_bytes()).expect("write response");
            }
            captured
        });

        let client = CliClient::new_with_endpoint("127.0.0.1", port, "secret-tok").expect("client");
        assert_eq!(
            client.ping().expect("ping"),
            serde_json::json!({"pong": true})
        );
        assert_eq!(
            client
                .post("/v1/query", serde_json::json!({"rawQuery": "野兔"}))
                .expect("post"),
            serde_json::json!({"results": ["a"]})
        );
        assert_eq!(
            client
                .put(
                    "/v1/config/general/settings",
                    serde_json::json!({"debug": true})
                )
                .expect("put"),
            serde_json::json!({"updated": true})
        );

        let captured = server.join().expect("server thread");
        let expected_host = format!("127.0.0.1:{port}");
        assert_eq!(captured[0].0, "GET /v1/ping HTTP/1.1");
        assert_eq!(
            header_value(&captured[0].1, "authorization"),
            Some("Bearer secret-tok")
        );
        assert_eq!(
            header_value(&captured[0].1, "host"),
            Some(expected_host.as_str())
        );
        assert_eq!(header_value(&captured[0].1, "connection"), Some("close"));
        assert!(captured[0].2.is_empty());

        assert_eq!(captured[1].0, "POST /v1/query HTTP/1.1");
        assert_eq!(
            header_value(&captured[1].1, "authorization"),
            Some("Bearer secret-tok")
        );
        assert_eq!(
            header_value(&captured[1].1, "content-type"),
            Some("application/json")
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&captured[1].2).expect("post json"),
            serde_json::json!({"rawQuery": "野兔"})
        );

        assert_eq!(captured[2].0, "PUT /v1/config/general/settings HTTP/1.1");
        assert_eq!(
            header_value(&captured[2].1, "authorization"),
            Some("Bearer secret-tok")
        );
        assert_eq!(
            header_value(&captured[2].1, "content-type"),
            Some("application/json")
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&captured[2].2).expect("put json"),
            serde_json::json!({"debug": true})
        );
    }

    #[test]
    fn http_client_decodes_chunked_transfer_encoding() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_http_request(&mut stream);
            // 将多字节 UTF-8 字符「兔」(E5 85 94) 刻意拆分在两个 chunk 之间，并附带 chunk extension 与 trailer。
            let part1 = b"{\"name\":\"\xe5\x85";
            let part2 = b"\x94\",\"ok\":true}";
            let mut resp = Vec::new();
            resp.extend_from_slice(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ntransfer-encoding: Chunked\r\nConnection: close\r\n\r\n",
            );
            write!(resp, "{:x};ext=val\r\n", part1.len()).expect("chunk1 len");
            resp.extend_from_slice(part1);
            resp.extend_from_slice(b"\r\n");
            write!(resp, "{:x}\r\n", part2.len()).expect("chunk2 len");
            resp.extend_from_slice(part2);
            resp.extend_from_slice(b"\r\n0\r\nX-Trailer: done\r\n\r\n");
            stream.write_all(&resp).expect("write chunked response");
        });

        let client = CliClient::new_with_endpoint("127.0.0.1", port, "tok").expect("client");
        let value = client.get("/v1/plugins").expect("decode chunked");
        assert_eq!(value, serde_json::json!({"name": "兔", "ok": true}));
        server.join().expect("server thread");
    }

    #[test]
    fn http_client_parses_structured_http_error_on_non_2xx() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();

        let server = std::thread::spawn(move || {
            let responses = [
                (
                    "502 Bad Gateway",
                    "application/json",
                    r#"{"ok":false,"code":"ERR","error":"boom","traceId":"t1"}"#,
                ),
                (
                    "400 Bad Request",
                    "application/json",
                    r#"{"error":"bad input"}"#,
                ),
                ("500 Internal Server Error", "text/plain", "oops"),
                (
                    "500 Internal Server Error",
                    "application/json",
                    r#"{"ok":true,"error":null}"#,
                ),
            ];
            for (status, content_type, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_http_request(&mut stream);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).expect("write response");
            }
        });

        let client = CliClient::new_with_endpoint("127.0.0.1", port, "tok").expect("client");

        let err1 = client.get("/v1/a").expect_err("502 structured");
        assert!(!is_connection_error(&err1));
        let http1 = err1
            .downcast_ref::<StructuredHttpError>()
            .expect("must be StructuredHttpError");
        assert_eq!(http1.status, 502);
        assert_eq!(http1.payload["code"], "ERR");

        let err2 = client.get("/v1/b").expect_err("400 structured");
        assert!(!is_connection_error(&err2));
        let http2 = err2
            .downcast_ref::<StructuredHttpError>()
            .expect("must be StructuredHttpError");
        assert_eq!(http2.status, 400);
        assert_eq!(http2.payload["error"], "bad input");

        let err3 = client.get("/v1/c").expect_err("500 plain");
        assert!(!is_connection_error(&err3));
        assert!(err3.downcast_ref::<StructuredHttpError>().is_none());
        assert!(err3.to_string().contains("HTTP 500：oops"));

        let err4 = client.get("/v1/d").expect_err("500 non-structured json");
        assert!(!is_connection_error(&err4));
        assert!(err4.downcast_ref::<StructuredHttpError>().is_none());

        server.join().expect("server thread");
    }

    #[test]
    fn http_client_rejects_response_exceeding_max_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();

        let server = std::thread::spawn(move || {
            // 1) Content-Length 声明超限
            {
                let (mut stream, _) = listener.accept().expect("accept cl");
                let _ = read_http_request(&mut stream);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    16 * 1024 * 1024 + 1
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            // 2) chunked 分块长度声明超限
            {
                let (mut stream, _) = listener.accept().expect("accept chunked");
                let _ = read_http_request(&mut stream);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                    16 * 1024 * 1024 + 1
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            // 3) 无长度头 EOF 流超过 16 MiB
            {
                let (mut stream, _) = listener.accept().expect("accept eof");
                let _ = read_http_request(&mut stream);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let block = vec![b'a'; 64 * 1024];
                let mut sent = 0usize;
                while sent <= 16 * 1024 * 1024 {
                    if stream.write_all(&block).is_err() {
                        break;
                    }
                    sent += block.len();
                }
            }
        });

        let client = CliClient::new_with_endpoint("127.0.0.1", port, "tok").expect("client");
        for label in ["content-length", "chunked", "eof"] {
            let err = client.get("/v1/huge").expect_err(label);
            assert!(
                err.to_string().contains("上限"),
                "{label} unexpected error: {err}"
            );
            assert!(
                !is_connection_error(&err),
                "{label} must not look disconnected"
            );
        }

        server.join().expect("server thread");
    }

    #[test]
    fn http_client_marks_refused_port_as_connection_error() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let client = CliClient::new_with_endpoint("127.0.0.1", port, "tok").expect("client");
        let err = client.ping().expect_err("refused port must fail");
        assert!(
            is_connection_error(&err),
            "expected connection error, got: {err:#}"
        );
    }

    #[test]
    fn http_client_enforces_read_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_http_request(&mut stream);
            // 保持连接打开但不回写响应，直到客户端超时后释放通道。
            let _ = done_rx.recv();
        });

        let client = CliClient::new_with_endpoint("127.0.0.1", port, "tok")
            .expect("client")
            .with_read_timeout(Duration::from_millis(120));
        let err = client.ping().expect_err("stalled server must time out");
        drop(done_tx);
        server.join().expect("server thread");

        let is_timeout = err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock))
        });
        assert!(is_timeout, "expected TimedOut/WouldBlock, got: {err:#}");
        assert!(
            !is_connection_error(&err),
            "read timeout after TCP connect must not report host as stopped: {err:#}"
        );
    }

    #[test]
    fn http_client_rejects_crlf_and_oversized_headers() {
        let bad_path = CliClient::new_with_endpoint("127.0.0.1", 1, "tok").expect("client");
        assert!(bad_path.get("/v1/ping\r\nX-Inject: 1").is_err());
        assert!(bad_path.get("relative/path").is_err());

        let bad_token =
            CliClient::new_with_endpoint("127.0.0.1", 1, "tok\r\nEvil: 1").expect("client");
        assert!(bad_token.get("/v1/ping").is_err());

        let bad_host =
            CliClient::new_with_endpoint("127.0.0.1\r\nEvil: 1", 1, "tok").expect("client");
        assert!(bad_host.get("/v1/ping").is_err());

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_http_request(&mut stream);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nX-Pad: ");
            let block = vec![b'x'; 8 * 1024];
            for _ in 0..10 {
                if stream.write_all(&block).is_err() {
                    break;
                }
            }
        });

        let client = CliClient::new_with_endpoint("127.0.0.1", port, "tok").expect("client");
        let err = client
            .get("/v1/ping")
            .expect_err("oversized header must fail");
        assert!(
            err.to_string().contains("响应头"),
            "unexpected error: {err}"
        );
        server.join().expect("server thread");
    }

    #[test]
    fn http_client_handles_ipv6_loopback_when_available() {
        let Ok(listener) = TcpListener::bind("[::1]:0") else {
            return;
        };
        let port = listener.local_addr().expect("local addr").port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let req = read_http_request(&mut stream);
            let resp =
                "HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"pong\":true}";
            stream.write_all(resp.as_bytes()).expect("write response");
            req
        });

        let client = CliClient::new_with_endpoint("::1", port, "tok").expect("client");
        assert_eq!(
            client.ping().expect("ipv6 ping"),
            serde_json::json!({"pong": true})
        );
        let (_, headers, _) = server.join().expect("server thread");
        let expected_host = format!("[::1]:{port}");
        assert_eq!(header_value(&headers, "host"), Some(expected_host.as_str()));
    }
}
