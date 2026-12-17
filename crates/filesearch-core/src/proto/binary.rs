//! v1 二进制消息编解码入口，封装 `bincode_next` 与分帧协议头校验。
//!
//! 对外提供 [`encode_client_frame`]、[`decode_client_frame`]、[`encode_server_frame`] 与
//! [`decode_server_frame`] 等成对函数，保证跨进程编解码行为完全一致。

use super::frame::{
    MIN_FRAME_BODY_LEN, ProtoError, validate_frame_len, validate_protocol_version, write_frame,
};
use super::types::{ClientMessage, HandshakeReq, MAX_FRAME_SIZE, ServerMessage};
use bincode_next::{Decode, Encode};

/// 单帧最大允许净载荷字节数（不含 4 字节长度头与 4 字节版本头）。
const MAX_PAYLOAD_BYTES: usize = (MAX_FRAME_SIZE - MIN_FRAME_BODY_LEN) as usize;

/// 将任意实现了 `Encode` 的消息编码为裸载荷字节（不含 8 字节 `[len][version]` 帧头）。
///
/// # 错误
/// 若序列化失败或单帧净载荷容量超出上限，返回 [`ProtoError`]。
pub fn encode_payload_bytes<T: Encode>(msg: &T) -> Result<Vec<u8>, ProtoError> {
    let cfg = bincode_next::config::standard().with_limit::<{ MAX_FRAME_SIZE as usize }>();
    let payload =
        bincode_next::encode_to_vec(msg, cfg).map_err(|e| ProtoError::Encode(e.to_string()))?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        let declared = u32::try_from(payload.len().saturating_add(MIN_FRAME_BODY_LEN as usize))
            .unwrap_or(u32::MAX);
        return Err(ProtoError::FrameTooLarge {
            size: declared,
            max: MAX_FRAME_SIZE,
        });
    }
    Ok(payload)
}

/// 从已剥离 8 字节 `[len][version]` 帧头的裸载荷解码消息，供 [`super::frame::FrameDecoder`] 与 [`super::frame::read_frame`] 下游直接调用。
///
/// # 错误
/// 若载荷长度超限、反序列化失败或存在未消费尾部字节，返回 [`ProtoError`]。
pub fn decode_payload_bytes<T: Decode<()>>(payload: &[u8]) -> Result<T, ProtoError> {
    if payload.len() > MAX_PAYLOAD_BYTES {
        let declared = u32::try_from(payload.len().saturating_add(MIN_FRAME_BODY_LEN as usize))
            .unwrap_or(u32::MAX);
        return Err(ProtoError::FrameTooLarge {
            size: declared,
            max: MAX_FRAME_SIZE,
        });
    }
    let cfg = bincode_next::config::standard().with_limit::<{ MAX_FRAME_SIZE as usize }>();
    let (decoded, consumed): (T, usize) = bincode_next::decode_from_slice(payload, cfg)
        .map_err(|e| ProtoError::Decode(e.to_string()))?;
    if consumed != payload.len() {
        return Err(ProtoError::Decode(format!(
            "消息体存在未消费尾部字节: 已解码 {} / 总计 {} 字节",
            consumed,
            payload.len()
        )));
    }
    Ok(decoded)
}

/// 将任意实现了 `Encode` 的线协议消息编码为完整二进制帧（`[u32 LE len][u32 LE version][payload]`）。
///
/// # 错误
/// 若序列化失败或总长度超出 [`MAX_FRAME_SIZE`]，返回 [`ProtoError`]。
pub fn encode_frame_bytes<T: Encode>(msg: &T) -> Result<Vec<u8>, ProtoError> {
    let payload = encode_payload_bytes(msg)?;
    let mut out = Vec::with_capacity(8 + payload.len());
    write_frame(&mut out, &payload)?;
    Ok(out)
}

/// 从完整二进制帧字节切片解码实现了 `Decode` 的消息（校验长度上限、协议版本与尾部余量）。
///
/// # 错误
/// 当帧被截断、声明超限、协议版本不等于 [`PROTOCOL_VERSION`] 或载荷损坏时返回 [`ProtoError`]。
pub fn decode_frame_bytes<T: Decode<()>>(frame: &[u8]) -> Result<T, ProtoError> {
    if frame.len() < 4 {
        return Err(ProtoError::Decode(format!(
            "帧长度头不完整: 仅 {} 字节",
            frame.len()
        )));
    }
    let len_hdr: [u8; 4] = frame[..4].try_into().expect("checked 4-byte slice");
    let frame_len = u32::from_le_bytes(len_hdr);
    let body_len = validate_frame_len(frame_len)?;

    let total_len = 4usize + body_len;
    if frame.len() < total_len {
        return Err(ProtoError::Decode(format!(
            "帧体被截断: 期望 {} 字节，实际 {} 字节",
            total_len,
            frame.len()
        )));
    }
    if frame.len() > total_len {
        return Err(ProtoError::Decode(format!(
            "帧尾部存在多余 {} 字节未消费",
            frame.len() - total_len
        )));
    }

    let ver_hdr: [u8; 4] = frame[4..8].try_into().expect("checked 4-byte slice");
    let version = u32::from_le_bytes(ver_hdr);
    validate_protocol_version(version)?;

    let body = &frame[4 + MIN_FRAME_BODY_LEN as usize..total_len];
    decode_payload_bytes(body)
}

/// 将 [`ClientMessage`] 编码为完整二进制帧字节向量。
pub fn encode_client_frame(msg: &ClientMessage) -> Result<Vec<u8>, ProtoError> {
    encode_frame_bytes(msg)
}

/// 将完整二进制帧字节切片解码为 [`ClientMessage`]。
pub fn decode_client_frame(frame: &[u8]) -> Result<ClientMessage, ProtoError> {
    decode_frame_bytes(frame)
}

/// 从已剥离帧头的裸载荷解码 [`ClientMessage`]。
pub fn decode_client_payload(payload: &[u8]) -> Result<ClientMessage, ProtoError> {
    decode_payload_bytes(payload)
}

/// 将 [`ServerMessage`] 编码为完整二进制帧字节向量。
pub fn encode_server_frame(msg: &ServerMessage) -> Result<Vec<u8>, ProtoError> {
    encode_frame_bytes(msg)
}

/// 将完整二进制帧字节切片解码为 [`ServerMessage`]。
pub fn decode_server_frame(frame: &[u8]) -> Result<ServerMessage, ProtoError> {
    decode_frame_bytes(frame)
}

/// 从已剥离帧头的裸载荷解码 [`ServerMessage`]。
pub fn decode_server_payload(payload: &[u8]) -> Result<ServerMessage, ProtoError> {
    decode_payload_bytes(payload)
}

/// 校验客户端握手请求携带的协议主版本号。
///
/// # 错误
/// 当 `req.client_version != PROTOCOL_VERSION` 时返回 [`ProtoError::UnsupportedVersion`]。
pub fn validate_handshake(req: &HandshakeReq) -> Result<(), ProtoError> {
    validate_protocol_version(req.client_version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::frame::{read_frame, write_frame};
    use crate::proto::types::{
        CancelReq, ErrorResp, HandshakeResp, PROTOCOL_VERSION, ProtoErrorCode, QueryReq, QueryResp,
        RescanReq, RescanResp, SearchHit, SortMode, StatusReq, StatusResp, VolumeStatusSummary,
    };
    use crate::source::{SyncCursor, VolumeKey, VolumeStatus};
    use std::io::Cursor;

    #[test]
    fn proto_v1_roundtrips_handshake_query_cancel_status_rescan() {
        let vol_key = VolumeKey::from_bytes([0x11; 16]);
        let client_msgs = vec![
            ClientMessage::Handshake(HandshakeReq {
                client_version: PROTOCOL_VERSION,
                client_name: "hare-app".to_string(),
            }),
            ClientMessage::Query(QueryReq {
                query_id: 42,
                raw_query: "ext:pdf report".to_string(),
                limit: Some(50),
                sort_mode: SortMode::LauncherRelevance,
                enable_pinyin: true,
            }),
            ClientMessage::Cancel(CancelReq { query_id: 42 }),
            ClientMessage::Status(StatusReq),
            ClientMessage::Rescan(RescanReq {
                volume_key: Some(vol_key),
            }),
        ];
        for msg in &client_msgs {
            let bytes = encode_client_frame(msg).expect("encode client frame");
            let decoded = decode_client_frame(&bytes).expect("decode client frame");
            assert_eq!(&decoded, msg);
        }

        let server_msgs = vec![
            ServerMessage::Handshake(HandshakeResp {
                server_version: PROTOCOL_VERSION,
                accepted: true,
                server_name: "filesearch-daemon".to_string(),
            }),
            ServerMessage::Query(QueryResp {
                query_id: 42,
                hits: vec![SearchHit {
                    path: r"C:\docs\report.pdf".to_string(),
                    name: "report.pdf".to_string(),
                    is_dir: false,
                    size: Some(4096),
                    modified_ft: Some(133_500_000_000_000_000),
                    match_score: 950,
                    matched_via_pinyin: false,
                }],
                total_matched: 1,
                incomplete: false,
                elapsed_us: 315,
            }),
            ServerMessage::Status(StatusResp {
                protocol_version: PROTOCOL_VERSION,
                volumes: vec![VolumeStatusSummary {
                    volume_key: vol_key,
                    mount_prefix: r"C:\".to_string(),
                    status: VolumeStatus::InSync,
                    entry_count: 100_000,
                    generation: 7,
                    cursor: Some(SyncCursor::NtfsUsn {
                        volume_serial: 0xAA55,
                        journal_id: 99,
                        next_usn: 123_456,
                    }),
                }],
                total_entries: 100_000,
            }),
            ServerMessage::Rescan(RescanResp {
                accepted: true,
                message: None,
            }),
            ServerMessage::Error(ErrorResp {
                code: ProtoErrorCode::InvalidQuery,
                query_id: Some(7),
                message: "bad regex".to_string(),
            }),
        ];
        for msg in &server_msgs {
            let bytes = encode_server_frame(msg).expect("encode server frame");
            let decoded = decode_server_frame(&bytes).expect("decode server frame");
            assert_eq!(&decoded, msg);
        }
    }

    #[test]
    fn proto_rejects_unknown_version_and_oversized_frame() {
        let msg = ClientMessage::Query(QueryReq {
            query_id: 1,
            raw_query: "foo".to_string(),
            limit: Some(10),
            sort_mode: SortMode::Explicit,
            enable_pinyin: false,
        });
        let mut frame = encode_client_frame(&msg).expect("encode baseline frame");
        // 将版本头篡改为未知版本 v2
        frame[4..8].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            decode_client_frame(&frame),
            Err(ProtoError::UnsupportedVersion {
                got: 2,
                expected: PROTOCOL_VERSION,
            })
        );

        // 校验握手请求同样拒绝未知协议主版本
        assert_eq!(
            validate_handshake(&HandshakeReq {
                client_version: 99,
                client_name: "legacy".to_string(),
            }),
            Err(ProtoError::UnsupportedVersion {
                got: 99,
                expected: PROTOCOL_VERSION,
            })
        );

        // 构造声明体积超过 16 MiB 上限的帧头（无实际 16 MiB 分配，直接拒绝）
        let oversized_len = MAX_FRAME_SIZE + 1;
        let mut bad_frame = Vec::with_capacity(8);
        bad_frame.extend_from_slice(&oversized_len.to_le_bytes());
        bad_frame.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        assert_eq!(
            decode_client_frame(&bad_frame),
            Err(ProtoError::FrameTooLarge {
                size: oversized_len,
                max: MAX_FRAME_SIZE,
            })
        );

        // 流式增量解码器与同步 Read 分帧器均必须在分配大缓冲区前拒绝超限长度头
        let mut decoder = crate::proto::FrameDecoder::new();
        assert_eq!(
            decoder.push_and_drain(&bad_frame[..4]),
            Err(ProtoError::FrameTooLarge {
                size: oversized_len,
                max: MAX_FRAME_SIZE,
            })
        );
        assert_eq!(
            decoder.push_and_drain(&[1, 2, 3, 4]),
            Err(ProtoError::StreamPoisoned)
        );
        let mut cursor = Cursor::new(&bad_frame);
        assert_eq!(
            read_frame(&mut cursor),
            Err(ProtoError::FrameTooLarge {
                size: oversized_len,
                max: MAX_FRAME_SIZE,
            })
        );
    }

    #[test]
    fn frame_decoder_handles_fragmented_and_pipelined_frames() {
        let mut stream = Vec::new();
        write_frame(&mut stream, b"alpha").expect("write frame 1");
        write_frame(&mut stream, b"beta-payload").expect("write frame 2");

        let mut decoder = crate::proto::FrameDecoder::new();
        let mut collected = Vec::new();
        for chunk in stream.chunks(3) {
            collected.extend(decoder.push_and_drain(chunk).expect("incremental chunk"));
        }
        assert_eq!(collected, vec![b"alpha".to_vec(), b"beta-payload".to_vec()]);
    }

    #[test]
    fn proto_v1_streams_client_and_server_through_frame_decoder_and_read_frame() {
        let client_msgs = vec![
            ClientMessage::Handshake(HandshakeReq {
                client_version: PROTOCOL_VERSION,
                client_name: "stream-client".to_string(),
            }),
            ClientMessage::Query(QueryReq {
                query_id: 99,
                raw_query: "ext:rs".to_string(),
                limit: Some(25),
                sort_mode: SortMode::LauncherRelevance,
                enable_pinyin: false,
            }),
        ];
        let mut wire = Vec::new();
        for msg in &client_msgs {
            wire.extend_from_slice(&encode_client_frame(msg).expect("encode client frame"));
        }
        let mut decoder = crate::proto::FrameDecoder::new();
        let mut decoded_client = Vec::new();
        for chunk in wire.chunks(5) {
            for payload in decoder.push_and_drain(chunk).expect("drain client frames") {
                decoded_client
                    .push(decode_client_payload(&payload).expect("decode client payload"));
            }
        }
        assert_eq!(decoded_client, client_msgs);

        let server_msgs = vec![
            ServerMessage::Handshake(HandshakeResp {
                server_version: PROTOCOL_VERSION,
                accepted: true,
                server_name: "stream-server".to_string(),
            }),
            ServerMessage::Query(QueryResp {
                query_id: 99,
                hits: vec![SearchHit {
                    path: "/Users/dev/main.rs".to_string(),
                    name: "main.rs".to_string(),
                    is_dir: false,
                    size: Some(128),
                    modified_ft: Some(500),
                    match_score: 800,
                    matched_via_pinyin: false,
                }],
                total_matched: 1,
                incomplete: false,
                elapsed_us: 42,
            }),
        ];
        let mut server_wire = Vec::new();
        for msg in &server_msgs {
            server_wire.extend_from_slice(&encode_server_frame(msg).expect("encode server frame"));
        }
        let mut cursor = Cursor::new(server_wire);
        let mut decoded_server = Vec::new();
        while (cursor.position() as usize) < cursor.get_ref().len() {
            let payload = read_frame(&mut cursor).expect("read server frame");
            decoded_server.push(decode_server_payload(&payload).expect("decode server payload"));
        }
        assert_eq!(decoded_server, server_msgs);
    }
}
