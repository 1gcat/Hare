//! v1 二进制线协议消息与载荷类型定义。
//!
//! 供守护进程 IPC 服务端、客户端及核心查询结果投影共享。
//! 本模块保持 100% 平台无关与固定字段契约，避免跨阶段协议漂移。

use crate::source::{SyncCursor, VolumeKey, VolumeStatus};
use bincode_next::{Decode, Encode};
use serde::{Deserialize, Serialize};

/// 线协议版本号（当前为 v1，任何主版本不匹配帧均在帧解码闸门被拒绝）。
pub const PROTOCOL_VERSION: u32 = 1;

/// 单个线协议帧允许的最大字节长度（16 MiB，防拒绝服务攻击与恶意内存分配）。
pub const MAX_FRAME_SIZE: u32 = 16 * 1024 * 1024;

/// 搜索结果排序模式。
///
/// 由 [`QueryReq`] 与 [`crate::QuerySpec`] 携带，用于区分启动器相关性排序与显式字段排序。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub enum SortMode {
    /// 启动器相关性排序：按五层相关性模型（精确文件名/词干 > 前缀 > 词边界 > 子串 > 拼音）
    /// 与同层路径深度、修改时间近因及名称长度排序；若 query 中带有显式 `sort:` 指令则优先服从该指令。
    #[default]
    LauncherRelevance,
    /// 显式排序模式：严格服从查询字符串内的 `sort:` 指令或请求回退排序字段，不施加相关性重排。
    Explicit,
}

/// 单条文件/目录检索命中结果（跨进程传输契约）。
///
/// 由引擎求值与排序阶段构造并写入 [`QueryResp::hits`]；
/// 预先保留 [`SearchHit::matched_via_pinyin`] 字段以确保整个演进阶段线协议 v1 字节格式稳定。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct SearchHit {
    /// 完整路径（包含卷挂载前缀，非严谨 UTF-8 名称经 WTF-8 有损解码呈现）。
    #[serde(default)]
    pub path: String,
    /// 文件或目录自身名称（不含父路径）。
    #[serde(default)]
    pub name: String,
    /// 是否为目录。
    #[serde(default)]
    pub is_dir: bool,
    /// 文件大小（字节），若为未开启目录汇总的目录或大小未知则为 `None`。
    #[serde(default)]
    pub size: Option<u64>,
    /// 最近修改时间戳（Windows FILETIME 100ns tick）；未知时为 `None`。
    #[serde(default)]
    pub modified_ft: Option<i64>,
    /// 相关性匹配分数（分数越高越靠前；显式排序模式下通常为 `0`）。
    #[serde(default)]
    pub match_score: u32,
    /// 是否通过拼音侧表扩展匹配命中（启用拼音且字面未命中时由核心引擎置 `true`）。
    #[serde(default)]
    pub matched_via_pinyin: bool,
}

/// 单个受管理卷的状态摘要信息。
///
/// 嵌入 [`StatusResp::volumes`]，供前端状态页、CLI 诊断及就绪探针消费。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct VolumeStatusSummary {
    /// 卷稳定唯一标识。
    #[serde(default)]
    pub volume_key: VolumeKey,
    /// 卷展示路径前缀（例如 `r"C:\"` 或 `"/Users/demo"`）。
    #[serde(default)]
    pub mount_prefix: String,
    /// 卷当前同步生命周期状态。
    #[serde(default)]
    pub status: VolumeStatus,
    /// 卷当前已索引实时条目总数（不含系统占位与已删除墓碑）。
    #[serde(default)]
    pub entry_count: u64,
    /// 卷单调递增变更代数。
    #[serde(default)]
    pub generation: u64,
    /// 当前记录的增量恢复游标；尚未形成有效游标时为 `None`。
    #[serde(default)]
    pub cursor: Option<SyncCursor>,
}

/// 线协议握手请求（由客户端在连接建立时发送）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct HandshakeReq {
    /// 客户端支持的协议版本，必须等于 [`PROTOCOL_VERSION`]。
    #[serde(default)]
    pub client_version: u32,
    /// 客户端标识名称（仅用于诊断日志）。
    #[serde(default)]
    pub client_name: String,
}

/// 线协议握手响应（由服务端返回）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct HandshakeResp {
    /// 服务端协议版本（等于 [`PROTOCOL_VERSION`]）。
    #[serde(default)]
    pub server_version: u32,
    /// 服务端是否接受本次会话连接。
    #[serde(default)]
    pub accepted: bool,
    /// 服务端实例名称或版本说明。
    #[serde(default)]
    pub server_name: String,
}

/// 文件检索请求（客户端 → 服务端）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct QueryReq {
    /// 客户端分配的请求相关性 ID，可用于通过 [`CancelReq`] 取消在途查询。
    #[serde(default)]
    pub query_id: u64,
    /// 原始 Everything 1.5 查询语句。
    #[serde(default)]
    pub raw_query: String,
    /// 最多返回条目数；`None` 表示不限制条数。
    #[serde(default)]
    pub limit: Option<u32>,
    /// 结果排序模式。
    #[serde(default)]
    pub sort_mode: SortMode,
    /// 是否启用中文文件名拼音（全拼与首字母）懒加载匹配。
    #[serde(default)]
    pub enable_pinyin: bool,
}

/// 文件检索响应（服务端 → 客户端）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct QueryResp {
    /// 对应的请求 [`QueryReq::query_id`]。
    #[serde(default)]
    pub query_id: u64,
    /// 排序并按请求限制截断后的命中条目列表。
    #[serde(default)]
    pub hits: Vec<SearchHit>,
    /// 本次查询匹配到的总条目数（截断前）。
    #[serde(default)]
    pub total_matched: u64,
    /// 索引是否尚处于未完成状态（引导/快照恢复/重扫/失败/超时预算中断）。
    #[serde(default)]
    pub incomplete: bool,
    /// 本次查询内部执行耗时（微秒）。
    #[serde(default)]
    pub elapsed_us: u64,
}

/// 取消指定在途查询的请求（客户端 → 服务端）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct CancelReq {
    /// 需要取消的 [`QueryReq::query_id`]。
    #[serde(default)]
    pub query_id: u64,
}

/// 获取所有受管理卷状态摘要的请求（客户端 → 服务端）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct StatusReq;

/// 系统状态摘要响应（服务端 → 客户端）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct StatusResp {
    /// 服务端当前线协议版本（等于 [`PROTOCOL_VERSION`]）。
    #[serde(default)]
    pub protocol_version: u32,
    /// 全部已挂载或正在同步的卷状态列表。
    #[serde(default)]
    pub volumes: Vec<VolumeStatusSummary>,
    /// 所有卷累计实时条目总数。
    #[serde(default)]
    pub total_entries: u64,
}

/// 触发卷全量重扫的请求（客户端 → 服务端）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct RescanReq {
    /// 目标卷唯一标识；`None` 表示触发全部受管理卷重扫。
    #[serde(default)]
    pub volume_key: Option<VolumeKey>,
}

/// 触发重扫确认响应（服务端 → 客户端）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct RescanResp {
    /// 重扫请求是否已被接收调度。
    #[serde(default)]
    pub accepted: bool,
    /// 可选说明信息（如被拒绝时的原因）；无附加信息时为 `None`。
    #[serde(default)]
    pub message: Option<String>,
}

/// 线协议标准化错误分类枚举。
///
/// 由 [`ErrorResp::code`] 携带，帮助消费方区分语法错误、协议不兼容与查询取消等场景。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub enum ProtoErrorCode {
    /// 查询语法解析失败或参数非法。
    InvalidQuery,
    /// 协议主版本号不受支持。
    UnsupportedVersion,
    /// 单帧体积超过 [`MAX_FRAME_SIZE`] 限制。
    FrameTooLarge,
    /// 请求在完成前已被客户端取消。
    Cancelled,
    /// 指定的目标卷未找到。
    VolumeNotFound,
    /// 服务端内部执行错误或状态不可用。
    #[default]
    Internal,
}

/// 服务端返回的错误响应消息（服务端 → 客户端）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub struct ErrorResp {
    /// 标准错误类别。
    #[serde(default)]
    pub code: ProtoErrorCode,
    /// 若错误关联某次查询请求则为对应的 `query_id`，否则为 `None`。
    #[serde(default)]
    pub query_id: Option<u64>,
    /// 错误详细说明文本。
    #[serde(default)]
    pub message: String,
}

/// 客户端发往服务端的统一线协议消息枚举。
///
/// 经 [`super::binary`] 与 [`super::frame`] 编码为 v1 带长度与版本校验的二进制帧。
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub enum ClientMessage {
    /// 握手请求。
    Handshake(HandshakeReq),
    /// 发起检索查询。
    Query(QueryReq),
    /// 取消在途查询。
    Cancel(CancelReq),
    /// 查询全量卷状态摘要。
    Status(StatusReq),
    /// 请求重新扫描指定或全部卷。
    Rescan(RescanReq),
}

/// 服务端返回给客户端的统一线协议消息枚举。
///
/// 经 [`super::binary`] 与 [`super::frame`] 编码为 v1 带长度与版本校验的二进制帧。
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode, Serialize, Deserialize)]
pub enum ServerMessage {
    /// 握手结果响应。
    Handshake(HandshakeResp),
    /// 检索结果响应。
    Query(QueryResp),
    /// 卷状态摘要响应。
    Status(StatusResp),
    /// 重扫请求受理响应。
    Rescan(RescanResp),
    /// 标准化错误响应。
    Error(ErrorResp),
}
