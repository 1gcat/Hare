use hare_plugin_protocol::codec::{format_frame_header, FrameHeaderParser, MAX_FRAME_SIZE};
use hare_plugin_protocol::ProtocolError;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 从带缓冲的异步读取器读取下一条 LSP 风格 Content-Length 帧。
///
/// 参数：`reader` - 实现了 `AsyncBufRead + Unpin` 的读取端（如 `BufReader<ChildStdout>`）。
/// 返回：不含帧头的原始 JSON 字节；流在帧边界、头部中途或帧体中途 EOF 时返回 `ProtocolError::TransportClosed`。
/// 错误：头部超过 `MAX_HEADER_SIZE`、重复/非法 `Content-Length` 或帧长超过 `MAX_FRAME_SIZE` 时返回 `ProtocolError::InvalidFrame`，
///       其他 I/O 异常返回 `ProtocolError::Io`。
pub async fn read_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, ProtocolError> {
    let mut parser = FrameHeaderParser::new();
    let len = loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Err(ProtocolError::TransportClosed);
        }

        let mut consumed = 0usize;
        let mut outcome = Ok(None);
        for &b in available {
            consumed += 1;
            match parser.push_byte(b) {
                Ok(Some(len)) => {
                    outcome = Ok(Some(len));
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        reader.consume(consumed);
        if let Some(len) = outcome? {
            break len;
        }
    };

    let mut body = vec![0u8; len];
    if let Err(err) = reader.read_exact(&mut body).await {
        return Err(if err.kind() == std::io::ErrorKind::UnexpectedEof {
            ProtocolError::TransportClosed
        } else {
            ProtocolError::Io(err)
        });
    }
    Ok(body)
}

/// 向 writer 写入一条 LSP Content-Length 帧（零 payload 拷贝）。
///
/// 参数：`writer` - 实现了 `AsyncWrite + Unpin` 的写入端（生产环境为 `BufWriter<ChildStdin>`）；
///       `payload` - 待发送的 JSON 字节切片。
/// 返回：写入并刷新成功返回 `Ok(())`。
/// 错误：当 `payload.len() > MAX_FRAME_SIZE` 时返回 `ProtocolError::InvalidFrame`，写入失败返回 `ProtocolError::Io`。
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), ProtocolError> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err(ProtocolError::InvalidFrame(format!(
            "frame payload too large: {} > {}",
            payload.len(),
            MAX_FRAME_SIZE
        )));
    }

    // 栈缓冲区格式化头部后分两次写入（头 + payload）并单次 flush，避免拷贝整份 payload。
    let mut header_buf = [0u8; 64];
    let header_len = format_frame_header(payload.len(), &mut header_buf);

    writer.write_all(&header_buf[..header_len]).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_read_write_frame() {
        let payload = br#"{"jsonrpc":"2.0","id":1,"result":"ok"}"#.to_vec();
        let mut buf = Vec::new();
        write_frame(&mut buf, &payload).await.unwrap();

        let expected_header = format!("Content-Length: {}\r\n\r\n", payload.len());
        assert!(buf.starts_with(expected_header.as_bytes()));

        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(buf));
        let read_back = read_frame(&mut reader).await.unwrap();
        assert_eq!(read_back, payload);
    }

    #[tokio::test]
    async fn read_frame_maps_mid_body_unexpected_eof_to_transport_closed() {
        let truncated = b"Content-Length: 10\r\n\r\n{\"a\"";
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(truncated.to_vec()));
        let err = read_frame(&mut reader)
            .await
            .expect_err("mid-body EOF 应报错");
        assert!(
            matches!(err, ProtocolError::TransportClosed),
            "mid-body UnexpectedEof 必须映射为 TransportClosed，实际: {:?}",
            err
        );
    }

    #[tokio::test]
    async fn read_frame_rejects_oversized_header_and_duplicate_content_length() {
        let oversized = vec![b'a'; 600];
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(oversized));
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(ProtocolError::InvalidFrame(_))
        ));

        let dup = b"Content-Length: 2\r\ncontent-length: 2\r\n\r\n{}";
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(dup.to_vec()));
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(ProtocolError::InvalidFrame(_))
        ));
    }

    #[tokio::test]
    async fn write_frame_rejects_oversized_payload() {
        let mut buf = Vec::new();
        let big = vec![0u8; MAX_FRAME_SIZE + 1];
        let err = write_frame(&mut buf, &big)
            .await
            .expect_err("超长帧写入必须报错");
        assert!(matches!(err, ProtocolError::InvalidFrame(_)));
        assert!(buf.is_empty(), "被拒绝的帧不得向输出缓冲写入任何字节");
    }
}
