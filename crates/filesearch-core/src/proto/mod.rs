//! 精简版 v1 二进制线协议模块。
//!
//! 包含协议载荷类型（[`types`]）、流式分帧校验（[`frame`]）与编解码入口（[`binary`]）。

pub mod binary;
pub mod frame;
pub mod types;

pub use binary::{
    decode_client_frame, decode_client_payload, decode_frame_bytes, decode_payload_bytes,
    decode_server_frame, decode_server_payload, encode_client_frame, encode_frame_bytes,
    encode_payload_bytes, encode_server_frame, validate_handshake,
};
pub use frame::{FrameDecoder, ProtoError, read_frame, write_frame};
pub use types::{
    CancelReq, ClientMessage, ErrorResp, HandshakeReq, HandshakeResp, MAX_FRAME_SIZE,
    PROTOCOL_VERSION, ProtoErrorCode, QueryReq, QueryResp, RescanReq, RescanResp, SearchHit,
    ServerMessage, SortMode, StatusReq, StatusResp, VolumeStatusSummary,
};
