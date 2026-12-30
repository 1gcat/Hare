//! HostProxy — 第三方插件调用 host/* API 的强类型代理。
//!
//! 每个方法经抽象传输层 `HostTransport` 发送 JSON-RPC 请求或单向通知：
//! - 生产路径通过 `ChannelHostTransport` 经共享出站通道与 `pending` 异步收发，
//!   避免同步 stdin 锁导致的死锁；
//! - 测试路径通过 `HostProxy::from_transport(...)` 与 `MockHostProxy`（`mock` feature）
//!   注入本地桩，支持第三方插件编写无全局状态冲突的并行单元测试。

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use dashmap::DashMap;
use hare_plugin_api::host::{OpenTarget, PluginSdkConfig};
use hare_plugin_api::platform::PlatformCapability;
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::services::app::AppInfo;
use hare_plugin_api::services::focus_monitor::FocusEvent;
use hare_plugin_api::services::hotkey::types::{HotkeyEvent, HotkeyEventFilter};
use hare_plugin_api::services::installation_monitor::types::InstallationEvent;
use hare_plugin_api::services::model::{
    ModelChatRequest, ModelChatResponse, ModelEmbeddingRequest, ModelEmbeddingResponse, ModelInfo,
    ModelSimilarityRequest, ModelSimilarityResponse, ModelStreamChunk,
};
use hare_plugin_api::services::parameter::types::ParameterSnapshot;
use hare_plugin_api::services::path::KnownPath;
use hare_plugin_api::services::shell::CommandRunMode;
use hare_plugin_api::services::theme::Theme;
use hare_plugin_protocol::codec::MAX_FRAME_SIZE;
use hare_plugin_protocol::jsonrpc::{Message, Notification, Request, parse_raw, to_raw};
use hare_plugin_protocol::messages::{
    AppIconPathParams, AppLaunchParams, CacheCleanupParams, CacheDeleteParams, CacheGetParams,
    CachePutParams, ClipboardSetTextParams, FocusSubscribeParams, FocusUnsubscribeParams,
    HotkeySubscribeParams, HotkeyUnsubscribeParams, IconRequestParams, InstallationSubscribeParams,
    InstallationUnsubscribeParams, LogParams, ModelInfoParams, ModelStreamCancelParams,
    ModelStreamChatParams, NotifyParams, ParameterResolveParams, ParameterTemplateParams,
    PathLocalizedNamesParams, PathResolveLnkParams, PathResolveParams, ResourceDeleteParams,
    ResourceGetParams, ResourceListParams, ResourcePutParams, ResourceUploadParams,
    SdkConfigUpdateParams, ShellExecuteCommandParams, ShellExecuteElevationParams,
    ShellOpenFolderParams, ShellOpenParams, TimerCancelAllParams, TimerCancelParams,
    TimerSetIntervalParams, TimerSetTimeoutParams, WindowActivateByProcessParams,
    WindowActivateByTitleParams, WindowActivateParams,
};
use hare_plugin_protocol::methods::{host, notify as notify_methods};
use hare_plugin_protocol::{JsonRpcError, RawValue, codes};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

use crate::events;

/// SDK 侧在途 `host/*` 请求映射表类型别名（请求 ID → 原始响应通道）。
pub type PendingHostCalls =
    DashMap<u64, oneshot::Sender<Result<Option<Box<RawValue>>, JsonRpcError>>>;

/// 调用 `host/*` API 的结构化错误类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    /// 宿主返回的未专门分类的 JSON-RPC 错误。
    Rpc { code: i32, message: String },
    /// 插件未在 `manifest.toml` `[permissions]` 中声明所需高危权限（`-32004`）。
    PermissionDenied(String),
    /// 单插件资源或调用频率超过宿主配额（`-32005`）。
    QuotaExceeded(String),
    /// 宿主未知或已下线的 `host/*` 方法（`-32601`）。
    MethodNotFound(String),
    /// 宿主调用超时（含出站队列背压与等待响应）。
    Timeout,
    /// 传输管道已关闭（宿主退出或 stdin/stdout 断开）。
    TransportClosed,
    /// 请求参数序列化或参数转换溢出失败。
    Encode(String),
    /// 宿主响应 JSON / Base64 / 枚举载荷解码失败。
    Decode(String),
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc { code, message } => write!(f, "host RPC error (code {code}): {message}"),
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Self::QuotaExceeded(msg) => write!(f, "quota exceeded: {msg}"),
            Self::MethodNotFound(msg) => write!(f, "method not found: {msg}"),
            Self::Timeout => write!(f, "host call timed out"),
            Self::TransportClosed => write!(f, "transport closed"),
            Self::Encode(msg) => write!(f, "encode error: {msg}"),
            Self::Decode(msg) => write!(f, "decode error: {msg}"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<JsonRpcError> for HostError {
    fn from(err: JsonRpcError) -> Self {
        match err.code {
            codes::PERMISSION_DENIED => Self::PermissionDenied(err.message),
            codes::QUOTA_EXCEEDED => Self::QuotaExceeded(err.message),
            codes::METHOD_NOT_FOUND => Self::MethodNotFound(err.message),
            codes::PLUGIN_CRASHED if err.message == "transport closed" => Self::TransportClosed,
            code => Self::Rpc {
                code,
                message: err.message,
            },
        }
    }
}

/// 宿主调用传输层抽象：生产环境走 stdio JSON-RPC 通道，单测可注入 `MockHostProxy` 或自定义桩。
#[async_trait::async_trait]
pub trait HostTransport: Send + Sync {
    /// 发送一个 `host/*` JSON-RPC 请求并等待原始 JSON 响应。
    async fn send_request(
        &self,
        method: &str,
        params: Option<Box<RawValue>>,
        timeout: Duration,
    ) -> Result<Option<Box<RawValue>>, HostError>;

    /// 发送一条无需宿主响应的单向 JSON-RPC 通知（等待出站通道接收）。
    async fn send_notification(
        &self,
        _method: &str,
        _params: Option<Box<RawValue>>,
    ) -> Result<(), HostError> {
        Ok(())
    }

    /// 非阻塞发送一条单向 JSON-RPC 通知（通道满或关闭时静默丢弃）。
    fn send_notification_no_wait(&self, _method: &str, _params: Option<Box<RawValue>>) {}

    /// 标记底层传输已关闭，使后续出站请求立即返回 `HostError::TransportClosed`。
    fn mark_closed(&self) {}

    /// 返回底层传输是否已关闭。
    fn is_closed(&self) -> bool {
        false
    }
}

/// SDK 侧在途请求守卫：Future 被取消（drop）或提前退出时从 `pending` 移除对应条目。
///
/// 仅限 `ChannelHostTransport::send_request` 内部使用，防止超时或任务被中止时泄漏条目。
struct HostPendingGuard<'a> {
    /// 所属 `ChannelHostTransport` 的在途请求表。
    pending: &'a PendingHostCalls,
    /// 本次请求 ID。
    id: u64,
    /// 正常摘除响应后置为 `true`，避免 Drop 阶段重复移除。
    disarmed: bool,
}

impl<'a> HostPendingGuard<'a> {
    fn new(pending: &'a PendingHostCalls, id: u64) -> Self {
        Self {
            pending,
            id,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for HostPendingGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.pending.remove(&self.id);
        }
    }
}

/// 模型流式对话单调递增流 ID 分配器（跨实例全局唯一，避免并发冲突）。
static NEXT_MODEL_STREAM_ID: AtomicU64 = AtomicU64::new(1);

/// 流式对话注册守卫：`host/model.stream_chat` RPC 失败时自动回滚本地通道登记，
/// 若 Future 在请求途中被取消则顺带向宿主异步发送 `host/model.stream_cancel` 释放并发许可。
struct ModelStreamRegGuard {
    stream_id: Option<String>,
    transport: Arc<dyn HostTransport>,
    notify_remote_cancel: bool,
}

impl ModelStreamRegGuard {
    /// 构造绑定 `stream_id` 与传输句柄的注册回滚守卫。
    fn new(stream_id: String, transport: Arc<dyn HostTransport>) -> Self {
        Self {
            stream_id: Some(stream_id),
            transport,
            notify_remote_cancel: true,
        }
    }

    /// 解除回滚守卫（RPC 成功启动流并移交给 `ModelChatStream` 后调用）。
    fn disarm(&mut self) {
        self.stream_id = None;
        self.notify_remote_cancel = false;
    }

    /// 标记 RPC 已明确失败返回：仅在 Drop 时注销本地表，不发送多余的远端取消请求。
    fn mark_rpc_failed(&mut self) {
        self.notify_remote_cancel = false;
    }
}

/// 后台异步向宿主发送 `host/model.stream_cancel` 请求以释放上游 LLM 资源。
///
/// 参数：`transport` - 宿主传输层句柄；`stream_id` - 待取消的流标识。
fn spawn_remote_stream_cancel(transport: Arc<dyn HostTransport>, stream_id: String) {
    let Ok(params) = to_raw(&ModelStreamCancelParams { stream_id }) else {
        return;
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let _ = transport
                .send_request(
                    host::MODEL_STREAM_CANCEL,
                    Some(params),
                    Duration::from_secs(5),
                )
                .await;
        });
    }
}

impl Drop for ModelStreamRegGuard {
    fn drop(&mut self) {
        if let Some(id) = self.stream_id.take() {
            events::unregister_model_stream(&id);
            if self.notify_remote_cancel {
                spawn_remote_stream_cancel(Arc::clone(&self.transport), id);
            }
        }
    }
}

/// 跨进程流式对话句柄：按序接收宿主通过 `plugin/model.stream_chunk` 推送的分片（有界缓冲 256），并支持显式或 Drop 取消。
pub struct ModelChatStream {
    stream_id: String,
    rx: mpsc::Receiver<ModelStreamChunk>,
    transport: Arc<dyn HostTransport>,
    /// 标记是否已向宿主发出取消请求（与溢出回调共享，避免溢出后 Drop 重复发送）。
    cancel_sent: Arc<AtomicBool>,
    terminated: bool,
}

impl fmt::Debug for ModelChatStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelChatStream")
            .field("stream_id", &self.stream_id)
            .field("terminated", &self.terminated)
            .finish()
    }
}

impl ModelChatStream {
    /// 返回本次流式对话的唯一标识（与宿主侧 `streamId` 对应）。
    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    /// 异步读取下一条流式分片；收到 `Done`/`Error` 或流结束返回 `None` 后自动标记为已终结。
    /// 返回：有新分片返回 `Some(ModelStreamChunk)`，流结束或通道关闭返回 `None`。
    pub async fn recv(&mut self) -> Option<ModelStreamChunk> {
        let item = self.rx.recv().await;
        match &item {
            None => {
                self.terminated = true;
                events::unregister_model_stream(&self.stream_id);
            }
            Some(ModelStreamChunk::Done { .. } | ModelStreamChunk::Error(_)) => {
                self.terminated = true;
            }
            Some(_) => {}
        }
        item
    }

    /// 主动取消进行中的流式对话：清理本地接收表并向宿主发送 `host/model.stream_cancel`。
    /// 返回：已终结或宿主受理取消返回 `Ok(())`，传输异常返回 `HostError`。
    pub async fn cancel(&mut self) -> Result<(), HostError> {
        if self.terminated {
            return Ok(());
        }
        self.terminated = true;
        events::unregister_model_stream(&self.stream_id);
        self.rx.close();
        if self.cancel_sent.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let params = to_raw(&ModelStreamCancelParams {
            stream_id: self.stream_id.clone(),
        })
        .map_err(|e| HostError::Encode(e.to_string()))?;
        self.transport
            .send_request(
                host::MODEL_STREAM_CANCEL,
                Some(params),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }
}

impl Drop for ModelChatStream {
    fn drop(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        events::unregister_model_stream(&self.stream_id);
        if self.cancel_sent.swap(true, Ordering::SeqCst) {
            return;
        }
        spawn_remote_stream_cancel(Arc::clone(&self.transport), self.stream_id.clone());
    }
}

/// 订阅注册守卫：在 `send_request` 出错或 Future 中途被取消/丢弃时自动回滚本地回调。
struct SubscriptionGuard<'a, H> {
    id: &'a str,
    prev: Option<H>,
    register: fn(String, H) -> Option<H>,
    unregister: fn(&str),
    disarmed: bool,
}

impl<'a, H> SubscriptionGuard<'a, H> {
    fn new(
        id: &'a str,
        prev: Option<H>,
        register: fn(String, H) -> Option<H>,
        unregister: fn(&str),
    ) -> Self {
        Self {
            id,
            prev,
            register,
            unregister,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl<H> Drop for SubscriptionGuard<'_, H> {
    fn drop(&mut self) {
        if !self.disarmed {
            match self.prev.take() {
                Some(old) => {
                    (self.register)(self.id.to_string(), old);
                }
                None => (self.unregister)(self.id),
            }
        }
    }
}

/// 生产传输实现：经共享出站通道发送无帧头 JSON，并通过 `pending` 接收响应。
struct ChannelHostTransport {
    /// 请求 id 分配器（单调递增，从 1 开始）。
    next_id: AtomicU64,
    /// 在途请求表：id → 响应通道。read_task 完成响应后移除条目。
    pending: Arc<PendingHostCalls>,
    /// 出站帧通道：write_task 独占消费并写 stdout。
    outbound_tx: mpsc::Sender<Vec<u8>>,
    /// 传输层是否已关闭（stdin EOF 或运行时退出时置位，阻止新请求滞留 pending）。
    closed: Arc<AtomicBool>,
}

impl ChannelHostTransport {
    fn new(pending: Arc<PendingHostCalls>, outbound_tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            next_id: AtomicU64::new(1),
            pending,
            outbound_tx,
            closed: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait::async_trait]
impl HostTransport for ChannelHostTransport {
    async fn send_request(
        &self,
        method: &str,
        params: Option<Box<RawValue>>,
        timeout: Duration,
    ) -> Result<Option<Box<RawValue>>, HostError> {
        if self.is_closed() {
            return Err(HostError::TransportClosed);
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let request = Message::Request(Request::new(id, method, params));
        let payload = serde_json::to_vec(&request).map_err(|e| HostError::Encode(e.to_string()))?;
        if payload.len() > MAX_FRAME_SIZE {
            return Err(HostError::Encode(format!(
                "host request payload exceeds max frame size: {} > {} bytes",
                payload.len(),
                MAX_FRAME_SIZE
            )));
        }

        // 登记在途响应并用守卫兜底清理，防止 Future 被取消或超时后泄漏 pending 条目。
        let (tx, rx) = oneshot::channel();
        let mut guard = HostPendingGuard::new(&self.pending, id);
        self.pending.insert(id, tx);

        // 闭合 insert 与读任务退出清理之间的竞态窗口。
        if self.is_closed() {
            return Err(HostError::TransportClosed);
        }

        // 只投递干净 JSON，分帧统一由 write_task 完成；发送入队与等待响应共享同一 deadline。
        match tokio::time::timeout_at(deadline, self.outbound_tx.send(payload)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(HostError::TransportClosed),
            Err(_) => return Err(HostError::Timeout),
        }

        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(Ok(raw))) => {
                guard.disarm();
                Ok(raw)
            }
            Ok(Ok(Err(err))) => {
                guard.disarm();
                Err(HostError::from(err))
            }
            Ok(Err(_)) => Err(HostError::TransportClosed),
            Err(_) => Err(HostError::Timeout),
        }
    }

    async fn send_notification(
        &self,
        method: &str,
        params: Option<Box<RawValue>>,
    ) -> Result<(), HostError> {
        if self.is_closed() {
            return Err(HostError::TransportClosed);
        }
        let payload = serde_json::to_vec(&Message::Notification(Notification::new(method, params)))
            .map_err(|e| HostError::Encode(e.to_string()))?;
        if payload.len() > MAX_FRAME_SIZE {
            return Err(HostError::Encode(format!(
                "host notification payload exceeds max frame size: {} > {} bytes",
                payload.len(),
                MAX_FRAME_SIZE
            )));
        }
        let timeout = Duration::from_secs(30);
        match tokio::time::timeout(timeout, self.outbound_tx.send(payload)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(HostError::TransportClosed),
            Err(_) => Err(HostError::Timeout),
        }
    }

    fn send_notification_no_wait(&self, method: &str, params: Option<Box<RawValue>>) {
        if self.is_closed() {
            return;
        }
        let Ok(payload) =
            serde_json::to_vec(&Message::Notification(Notification::new(method, params)))
        else {
            return;
        };
        if payload.len() > MAX_FRAME_SIZE {
            tracing::warn!(
                method = %method,
                bytes = payload.len(),
                limit = MAX_FRAME_SIZE,
                "非阻塞 host 通知超过单帧长度上限，已丢弃"
            );
            return;
        }
        // 同 send_request：只投递干净 JSON，分帧由 write_task 统一完成；Notification 不写 pending。
        let _ = self.outbound_tx.try_send(payload);
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

/// Proxy for calling host-side APIs from a plugin subprocess.
/// Does NOT access stdin/stdout directly — delegates to a `HostTransport`.
pub struct HostProxy {
    transport: Arc<dyn HostTransport>,
}

impl HostProxy {
    /// 使用生产级 stdio 通道构造 `HostProxy`。
    pub fn new(pending: Arc<PendingHostCalls>, outbound_tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self::from_transport(Arc::new(ChannelHostTransport::new(pending, outbound_tx)))
    }

    /// 以自定义 `HostTransport` 构造 `HostProxy`（供单测注入 `MockHostProxy` 或自定义桩）。
    pub fn from_transport(transport: Arc<dyn HostTransport>) -> Self {
        Self { transport }
    }

    /// 标记底层传输已关闭，使后续出站请求立即失败而不进入 `pending`。
    pub(crate) fn mark_closed(&self) {
        self.transport.mark_closed();
    }

    /// 返回底层传输是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    fn encode_params<P: Serialize + ?Sized>(params: &P) -> Result<Box<RawValue>, HostError> {
        to_raw(params).map_err(|e| HostError::Encode(e.to_string()))
    }

    fn decode_raw<T: DeserializeOwned>(raw: Option<Box<RawValue>>) -> Result<T, HostError> {
        parse_raw(raw.as_deref()).map_err(|e| HostError::Decode(e.to_string()))
    }

    fn decode_base64_bytes(raw: Option<Box<RawValue>>) -> Result<Vec<u8>, HostError> {
        let b64: String = Self::decode_raw(raw)?;
        STANDARD
            .decode(&b64)
            .map_err(|e| HostError::Decode(format!("base64 decode failed: {e}")))
    }

    fn decode_base64_opt(raw: Option<Box<RawValue>>) -> Result<Option<Vec<u8>>, HostError> {
        let Some(b64) = Self::decode_raw::<Option<String>>(raw)? else {
            return Ok(None);
        };
        STANDARD
            .decode(&b64)
            .map(Some)
            .map_err(|e| HostError::Decode(format!("base64 decode failed: {e}")))
    }

    fn decode_theme(raw: Option<Box<RawValue>>) -> Result<Theme, HostError> {
        let label: String = Self::decode_raw(raw)?;
        match label.as_str() {
            "light" => Ok(Theme::Light),
            "dark" => Ok(Theme::Dark),
            other => Err(HostError::Decode(format!(
                "invalid host theme value: {other:?}"
            ))),
        }
    }

    fn duration_to_ms_u64(duration: Duration, field: &str) -> Result<u64, HostError> {
        u64::try_from(duration.as_millis())
            .map_err(|_| HostError::Encode(format!("{field} overflows u64 milliseconds")))
    }

    /// Send a host/* request via the configured `HostTransport`.
    async fn send_request<P: Serialize + ?Sized>(
        &self,
        method: &str,
        params: Option<&P>,
    ) -> Result<Option<Box<RawValue>>, HostError> {
        // 模型类方法耗时可能远超普通 host/*（LLM 生成 / 大批量 embedding），
        // 单独放宽超时；其余方法维持 30s。
        let timeout = if method.starts_with("host/model.") {
            Duration::from_secs(300)
        } else {
            Duration::from_secs(30)
        };
        self.send_request_inner(method, params, timeout).await
    }

    /// 发送无参 `host/*` 请求并等待原始 JSON 响应。
    async fn send_request_empty(&self, method: &str) -> Result<Option<Box<RawValue>>, HostError> {
        self.send_request::<()>(method, None).await
    }

    /// 发送请求并等待响应；入队与等待共享同一超时期限，传输关闭或超时立即清理 `pending`。
    async fn send_request_inner<P: Serialize + ?Sized>(
        &self,
        method: &str,
        params: Option<&P>,
        timeout: Duration,
    ) -> Result<Option<Box<RawValue>>, HostError> {
        let raw_params = match params {
            Some(p) => Some(Self::encode_params(p)?),
            None => None,
        };
        self.transport
            .send_request(method, raw_params, timeout)
            .await
    }

    /// 发送无需宿主响应的单向 JSON-RPC Notification。
    async fn send_notification<P: Serialize + ?Sized>(
        &self,
        method: &str,
        params: Option<&P>,
    ) -> Result<(), HostError> {
        let raw_params = match params {
            Some(p) => Some(Self::encode_params(p)?),
            None => None,
        };
        self.transport.send_notification(method, raw_params).await
    }

    /// 主动通知宿主当前插件的 `PanelInteraction` 交互策略已变化，请求按需刷新缓存。
    pub async fn notify_policy_changed(&self) -> Result<(), HostError> {
        self.send_notification::<()>(notify_methods::POLICY_CHANGED, None)
            .await
    }

    /// 发送 `host/log` 单向日志通知（协议 3.0 起无需等待宿主应答）。
    pub async fn log(&self, level: &str, message: &str) -> Result<(), HostError> {
        let params = LogParams {
            level: level.to_string(),
            message: message.to_string(),
        };
        self.send_notification(host::LOG, Some(&params)).await
    }

    /// 非阻塞发送 `host/log` 单向通知（fire-and-forget，不写入 `pending`）。
    /// 若 outbound 通道已满或传输已关闭，日志被静默丢弃，
    /// 避免阻塞调用者（通常来自 tracing subscriber 的回调）。
    pub fn log_no_wait(&self, level: &str, message: &str) {
        let Ok(raw_params) = Self::encode_params(&LogParams {
            level: level.to_string(),
            message: message.to_string(),
        }) else {
            return;
        };
        self.transport
            .send_notification_no_wait(host::LOG, Some(raw_params));
    }

    /// 打开目标（文件 / URL / 文件夹）。
    pub async fn shell_open(&self, target: OpenTarget) -> Result<(), HostError> {
        let params = ShellOpenParams { target };
        self.send_request(host::SHELL_OPEN, Some(&params)).await?;
        Ok(())
    }

    /// 获取图标字节（WebP，回退可能为 PNG）。
    /// 提取失败时由宿主回退默认图标；需要严格失败语义用 `extract_icon`。
    pub async fn get_icon(&self, request: &IconRequest) -> Result<Vec<u8>, HostError> {
        let params = IconRequestParams {
            request: request.clone(),
        };
        let raw = self.send_request(host::ICON_GET, Some(&params)).await?;
        Self::decode_base64_bytes(raw)
    }

    /// 执行命令字符串。
    /// 参数：cmd - 命令字符串；mode - 执行方式（后台静默 / 可见控制台窗口）。
    pub async fn shell_execute_command(
        &self,
        cmd: &str,
        mode: CommandRunMode,
    ) -> Result<(), HostError> {
        let params = ShellExecuteCommandParams {
            cmd: cmd.to_string(),
            mode,
        };
        self.send_request(host::SHELL_EXECUTE_COMMAND, Some(&params))
            .await?;
        Ok(())
    }

    /// 在文件资源管理器中打开指定路径所在目录并选中该文件。
    pub async fn shell_open_folder(&self, path: &str) -> Result<(), HostError> {
        let params = ShellOpenFolderParams {
            path: path.to_string(),
        };
        self.send_request(host::SHELL_OPEN_FOLDER, Some(&params))
            .await?;
        Ok(())
    }

    /// 以管理员权限启动程序。
    pub async fn shell_execute_elevation(&self, path: &str) -> Result<(), HostError> {
        let params = ShellExecuteElevationParams {
            path: path.to_string(),
        };
        self.send_request(host::SHELL_EXECUTE_ELEVATION, Some(&params))
            .await?;
        Ok(())
    }

    /// 发送宿主桌面通知（受速率配额限制）。
    pub async fn notify(&self, title: &str, message: &str) -> Result<(), HostError> {
        let params = NotifyParams {
            title: title.to_string(),
            message: message.to_string(),
        };
        self.send_request(host::NOTIFY, Some(&params)).await?;
        Ok(())
    }

    /// 获取宿主当前界面语言（如 "zh-Hans"），供插件生成本地化文本。
    pub async fn get_locale(&self) -> Result<String, HostError> {
        let raw = self.send_request_empty(host::GET_LOCALE).await?;
        Self::decode_raw(raw)
    }

    /// 查询宿主当前实际生效主题（`Theme::Light` 或 `Theme::Dark`）。
    pub async fn get_theme(&self) -> Result<Theme, HostError> {
        let raw = self.send_request_empty(host::GET_THEME).await?;
        Self::decode_theme(raw)
    }

    /// 全网模型清单（聚合所有提供方）。
    pub async fn model_list(&self) -> Result<Vec<ModelInfo>, HostError> {
        let raw = self.send_request_empty(host::MODEL_LIST).await?;
        Self::decode_raw(raw)
    }

    /// 按全局 `model_id` 查询单个已启用模型的元数据；不存在或已停用返回 `Ok(None)`。
    /// 参数：`model_id` - 全局模型标识（`{provider}/{model}`）。
    /// 返回：命中返回 `Ok(Some(ModelInfo))`，未命中返回 `Ok(None)`，权限/传输异常返回 `HostError`。
    pub async fn model_info(&self, model_id: &str) -> Result<Option<ModelInfo>, HostError> {
        let params = ModelInfoParams {
            model_id: model_id.to_string(),
        };
        let raw = self.send_request(host::MODEL_INFO, Some(&params)).await?;
        Self::decode_raw(raw)
    }

    /// 按 model_id 调用文本生成。
    pub async fn model_chat(&self, req: ModelChatRequest) -> Result<ModelChatResponse, HostError> {
        let raw = self.send_request(host::MODEL_CHAT, Some(&req)).await?;
        Self::decode_raw(raw)
    }

    /// 按 model_id 启动跨进程流式文本生成：先登记本地通道再发 RPC，确保不丢首片且失败自动回滚。
    /// 参数：`req` - 对话请求（须显式指定 `model_id`）。
    /// 返回：流式消费句柄 `ModelChatStream`；权限拒绝、配额满或模型不可用返回 `HostError`。
    pub async fn model_stream_chat(
        &self,
        req: ModelChatRequest,
    ) -> Result<ModelChatStream, HostError> {
        let stream_id = format!(
            "ms-{}",
            NEXT_MODEL_STREAM_ID.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, rx) = mpsc::channel(events::MODEL_STREAM_BUFFER_CAPACITY);
        let cancel_sent = Arc::new(AtomicBool::new(false));
        let cancel_sent_cb = Arc::clone(&cancel_sent);
        let cancel_transport = Arc::clone(&self.transport);
        let cancel_stream_id = stream_id.clone();
        let on_overflow_cancel: events::ModelStreamCancelCallback = Arc::new(move || {
            if cancel_sent_cb.swap(true, Ordering::SeqCst) {
                return;
            }
            spawn_remote_stream_cancel(Arc::clone(&cancel_transport), cancel_stream_id.clone());
        });
        events::register_model_stream(stream_id.clone(), tx, on_overflow_cancel);
        let mut guard = ModelStreamRegGuard::new(stream_id.clone(), Arc::clone(&self.transport));

        let params = ModelStreamChatParams {
            stream_id: stream_id.clone(),
            request: req,
        };
        if let Err(err) = self
            .send_request(host::MODEL_STREAM_CHAT, Some(&params))
            .await
        {
            guard.mark_rpc_failed();
            return Err(err);
        }
        guard.disarm();

        Ok(ModelChatStream {
            stream_id,
            rx,
            transport: Arc::clone(&self.transport),
            cancel_sent,
            terminated: false,
        })
    }

    /// 按 model_id 调用文本向量化（task_type 必填，宿主对缺失/未知值返回错误）。
    pub async fn model_embedding(
        &self,
        req: ModelEmbeddingRequest,
    ) -> Result<ModelEmbeddingResponse, HostError> {
        let raw = self.send_request(host::MODEL_EMBEDDING, Some(&req)).await?;
        Self::decode_raw(raw)
    }

    /// 按 model_id 计算查询向量与多个目标向量的相似度。
    pub async fn model_similarity(
        &self,
        req: ModelSimilarityRequest,
    ) -> Result<ModelSimilarityResponse, HostError> {
        let raw = self
            .send_request(host::MODEL_SIMILARITY, Some(&req))
            .await?;
        Self::decode_raw(raw)
    }

    /// 枚举当前平台已安装的应用列表。
    pub async fn enumerate_apps(&self) -> Result<Vec<AppInfo>, HostError> {
        let raw = self.send_request_empty(host::APP_ENUMERATE).await?;
        Self::decode_raw(raw)
    }

    /// 解析预定义已知路径（环境变量/应用目录/系统特殊目录）。
    pub async fn resolve_path(&self, kind: KnownPath) -> Result<String, HostError> {
        let params = PathResolveParams { kind };
        let raw = self.send_request(host::PATH_RESOLVE, Some(&params)).await?;
        Self::decode_raw(raw)
    }

    /// 上传插件本地文件到宿主资源空间。
    /// 直接传递文件路径，由宿主负责读取。
    pub async fn resource_upload(
        &self,
        resource_id: &str,
        file_path: &str,
        max_size: Option<u64>,
    ) -> Result<String, HostError> {
        let params = ResourceUploadParams {
            resource_id: resource_id.to_string(),
            file_path: file_path.to_string(),
            max_size,
        };
        let raw = self
            .send_request(host::RESOURCE_UPLOAD, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    /// 读取插件资源字节数据。
    pub async fn resource_get(&self, resource_id: &str) -> Result<Vec<u8>, HostError> {
        let params = ResourceGetParams {
            resource_id: resource_id.to_string(),
        };
        let raw = self.send_request(host::RESOURCE_GET, Some(&params)).await?;
        Self::decode_base64_bytes(raw)
    }

    /// 直接写入资源字节数据（无需临时文件），base64 编解码由 SDK 内部处理。
    pub async fn resource_put(&self, resource_id: &str, data: &[u8]) -> Result<(), HostError> {
        let params = ResourcePutParams {
            resource_id: resource_id.to_string(),
            bytes_b64: STANDARD.encode(data),
        };
        self.send_request(host::RESOURCE_PUT, Some(&params)).await?;
        Ok(())
    }

    /// 删除资源文件。
    pub async fn resource_delete(&self, resource_id: &str) -> Result<(), HostError> {
        let params = ResourceDeleteParams {
            resource_id: resource_id.to_string(),
        };
        self.send_request(host::RESOURCE_DELETE, Some(&params))
            .await?;
        Ok(())
    }

    /// 列出本插件的所有资源标识符。
    pub async fn resource_list(&self) -> Result<Vec<String>, HostError> {
        let params = ResourceListParams {};
        let raw = self
            .send_request(host::RESOURCE_LIST, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    // ===== 平台与 SDK 配置 =====

    /// 查询宿主平台能力集，插件据此降级不可用功能。
    pub async fn capabilities(&self) -> Result<Vec<PlatformCapability>, HostError> {
        let raw = self.send_request_empty(host::PLATFORM_CAPABILITIES).await?;
        Self::decode_raw(raw)
    }

    /// 更新本插件的 SDK 配置（立即生效，影响后续图标缓存等级等行为）。
    pub async fn update_sdk_config(&self, config: PluginSdkConfig) -> Result<(), HostError> {
        let params = SdkConfigUpdateParams { config };
        self.send_request(host::SDK_CONFIG_UPDATE, Some(&params))
            .await?;
        Ok(())
    }

    // ===== 图标（严格变体）=====

    /// 严格提取图标：提取失败返回错误（与 `get_icon` 的默认图标回退不同）。
    /// 返回：解码后的图标字节（WebP，回退路径可能为 PNG）。
    pub async fn extract_icon(&self, request: &IconRequest) -> Result<Vec<u8>, HostError> {
        let params = IconRequestParams {
            request: request.clone(),
        };
        let raw = self.send_request(host::ICON_EXTRACT, Some(&params)).await?;
        Self::decode_base64_bytes(raw)
    }

    /// 强制从磁盘提取图标并写回缓存（跳过缓存读取）。
    /// 返回：解码后的图标字节（WebP，回退路径可能为 PNG）。
    pub async fn refresh_icon(&self, request: &IconRequest) -> Result<Vec<u8>, HostError> {
        let params = IconRequestParams {
            request: request.clone(),
        };
        let raw = self.send_request(host::ICON_REFRESH, Some(&params)).await?;
        Self::decode_base64_bytes(raw)
    }

    // ===== 窗口 =====

    /// 按进程名（如 "chrome.exe"）激活已存在的窗口。
    /// 返回：成功激活 true，未找到窗口 false。
    pub async fn activate_window_by_process(&self, process_name: &str) -> Result<bool, HostError> {
        let params = WindowActivateByProcessParams {
            process_name: process_name.to_string(),
        };
        let raw = self
            .send_request(host::WINDOW_ACTIVATE_BY_PROCESS, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    /// 按进程 PID 激活已存在的窗口。
    /// 返回：成功激活 true，未找到窗口 false。
    pub async fn activate_window_by_pid(&self, pid: u32) -> Result<bool, HostError> {
        let params = WindowActivateParams { pid };
        let raw = self
            .send_request(host::WINDOW_ACTIVATE_BY_PID, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    /// 按窗口标题片段激活已存在的窗口。
    /// 返回：成功激活 true，未找到窗口 false。
    pub async fn activate_window_by_title(&self, title: &str) -> Result<bool, HostError> {
        let params = WindowActivateByTitleParams {
            title: title.to_string(),
        };
        let raw = self
            .send_request(host::WINDOW_ACTIVATE_BY_TITLE, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    // ===== 剪贴板 / 应用 / 路径 / 主题 / 参数 =====

    /// 将文本写入系统剪贴板。
    pub async fn set_clipboard_text(&self, text: &str) -> Result<(), HostError> {
        let params = ClipboardSetTextParams {
            text: text.to_string(),
        };
        self.send_request(host::CLIPBOARD_SET_TEXT, Some(&params))
            .await?;
        Ok(())
    }

    /// 启动已安装应用（args 为 None 表示不传参数）。
    /// 返回：启动进程的 PID。
    pub async fn launch_app(
        &self,
        app_id: &str,
        args: Option<&[String]>,
    ) -> Result<u32, HostError> {
        let params = AppLaunchParams {
            app_id: app_id.to_string(),
            args: args.map(|a| a.to_vec()),
        };
        let raw = self.send_request(host::APP_LAUNCH, Some(&params)).await?;
        Self::decode_raw(raw)
    }

    /// 查询内置应用图标资源的文件系统路径；未注册返回 None。
    pub async fn app_icon_path(&self, name: &str) -> Result<Option<String>, HostError> {
        let params = AppIconPathParams {
            name: name.to_string(),
        };
        let raw = self
            .send_request(host::APP_ICON_PATH, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    /// 解析 .lnk 快捷方式文件的目标路径；失败返回 None。
    pub async fn resolve_lnk_target(&self, lnk_path: &str) -> Result<Option<String>, HostError> {
        let params = PathResolveLnkParams {
            lnk_path: lnk_path.to_string(),
        };
        let raw = self
            .send_request(host::PATH_RESOLVE_LNK, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    /// 解析目录下 desktop.ini 的本地化文件名表。
    pub async fn localized_names_from_dir(
        &self,
        dir_path: &str,
    ) -> Result<HashMap<String, String>, HostError> {
        let params = PathLocalizedNamesParams {
            dir_path: dir_path.to_string(),
        };
        let raw = self
            .send_request(host::PATH_LOCALIZED_NAMES, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    /// 查询系统主题（未应用宿主显式 light/dark 配置）。
    pub async fn get_system_theme(&self) -> Result<Theme, HostError> {
        let raw = self.send_request_empty(host::THEME_GET_SYSTEM).await?;
        Self::decode_theme(raw)
    }

    /// 解析参数模板（由宿主在会话边界注入系统参数快照），返回填充后的字符串。
    pub async fn resolve_parameters(
        &self,
        template: &str,
        user_args: &[String],
    ) -> Result<String, HostError> {
        let params = ParameterResolveParams {
            user_args: user_args.to_vec(),
            template: template.to_string(),
            snapshot: None,
        };
        let raw = self
            .send_request(host::PARAMETER_RESOLVE, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    /// 解析参数模板（使用调用方显式传入的 `ParameterSnapshot` 快照），返回填充后的字符串。
    pub async fn resolve_parameters_with_snapshot(
        &self,
        template: &str,
        user_args: &[String],
        snapshot: ParameterSnapshot,
    ) -> Result<String, HostError> {
        let params = ParameterResolveParams {
            user_args: user_args.to_vec(),
            template: template.to_string(),
            snapshot: Some(snapshot),
        };
        let raw = self
            .send_request(host::PARAMETER_RESOLVE, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    /// 统计模板中需要用户输入的参数数量。
    pub async fn count_user_parameters(&self, template: &str) -> Result<usize, HostError> {
        let params = ParameterTemplateParams {
            template: template.to_string(),
        };
        let raw = self
            .send_request(host::PARAMETER_COUNT_USER, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    /// 判断模板是否包含系统参数。
    pub async fn has_system_parameters(&self, template: &str) -> Result<bool, HostError> {
        let params = ParameterTemplateParams {
            template: template.to_string(),
        };
        let raw = self
            .send_request(host::PARAMETER_HAS_SYSTEM, Some(&params))
            .await?;
        Self::decode_raw(raw)
    }

    // ===== 插件本地缓存（作用域 <AppCacheDir>/<plugin_id>/<domain>/<key>）=====

    /// 写入插件本地缓存（可再生的本地数据，不经存储后端）。
    pub async fn cache_put(&self, domain: &str, key: &str, data: &[u8]) -> Result<(), HostError> {
        let params = CachePutParams {
            domain: domain.to_string(),
            key: key.to_string(),
            bytes_b64: STANDARD.encode(data),
        };
        self.send_request(host::CACHE_PUT, Some(&params)).await?;
        Ok(())
    }

    /// 读取插件本地缓存；不存在返回 None（区别于空字节数据）。
    pub async fn cache_get(&self, domain: &str, key: &str) -> Result<Option<Vec<u8>>, HostError> {
        let params = CacheGetParams {
            domain: domain.to_string(),
            key: key.to_string(),
        };
        let raw = self.send_request(host::CACHE_GET, Some(&params)).await?;
        Self::decode_base64_opt(raw)
    }

    /// 删除插件本地缓存条目；不存在视为成功。
    pub async fn cache_delete(&self, domain: &str, key: &str) -> Result<(), HostError> {
        let params = CacheDeleteParams {
            domain: domain.to_string(),
            key: key.to_string(),
        };
        self.send_request(host::CACHE_DELETE, Some(&params)).await?;
        Ok(())
    }

    /// 容量控制：缓存域条目超过 max_entries 时按修改时间删除最旧条目。
    pub async fn cache_cleanup(&self, domain: &str, max_entries: usize) -> Result<(), HostError> {
        let params = CacheCleanupParams {
            domain: domain.to_string(),
            max_entries,
        };
        self.send_request(host::CACHE_CLEANUP, Some(&params))
            .await?;
        Ok(())
    }

    // ===== 定时器（到期事件由宿主推送，经 events 注册表分发与早到缓冲回放）=====

    /// 创建一次性定时器；到期时调用 handler（入参为定时器 ID）。
    /// 返回：宿主分配的定时器 ID（可用于 cancel_timer）。
    pub async fn set_timeout(
        &self,
        delay: Duration,
        handler: impl Fn(u64) + Send + Sync + 'static,
    ) -> Result<u64, HostError> {
        let params = TimerSetTimeoutParams {
            delay_ms: Self::duration_to_ms_u64(delay, "delay")?,
        };
        let _reg_guard = events::begin_timer_registration();
        let raw = self
            .send_request(host::TIMER_SET_TIMEOUT, Some(&params))
            .await?;
        let id = Self::decode_raw::<u64>(raw)?;
        events::register_timer(id, false, Arc::new(handler));
        Ok(id)
    }

    /// 创建重复定时器；每次到期调用 handler（入参为定时器 ID）。
    /// 返回：宿主分配的定时器 ID（可用于 cancel_timer）。
    pub async fn set_interval(
        &self,
        interval: Duration,
        handler: impl Fn(u64) + Send + Sync + 'static,
    ) -> Result<u64, HostError> {
        let params = TimerSetIntervalParams {
            interval_ms: Self::duration_to_ms_u64(interval, "interval")?,
        };
        let _reg_guard = events::begin_timer_registration();
        let raw = self
            .send_request(host::TIMER_SET_INTERVAL, Some(&params))
            .await?;
        let id = Self::decode_raw::<u64>(raw)?;
        events::register_timer(id, true, Arc::new(handler));
        Ok(id)
    }

    /// 取消指定定时器（本地处理函数登记随取消成功一并移除）。
    pub async fn cancel_timer(&self, id: u64) -> Result<(), HostError> {
        let params = TimerCancelParams { id };
        self.send_request(host::TIMER_CANCEL, Some(&params)).await?;
        events::unregister_timer(id);
        Ok(())
    }

    /// 取消本插件的全部定时器（不影响其他插件）。
    pub async fn cancel_all_timers(&self) -> Result<(), HostError> {
        let params = TimerCancelAllParams {};
        self.send_request(host::TIMER_CANCEL_ALL, Some(&params))
            .await?;
        events::clear_timers();
        Ok(())
    }

    async fn subscribe_with_rollback<H, P>(
        &self,
        id: &str,
        handler: H,
        register: fn(String, H) -> Option<H>,
        unregister: fn(&str),
        method: &str,
        params: &P,
    ) -> Result<(), HostError>
    where
        P: Serialize + ?Sized,
    {
        let prev = register(id.to_string(), handler);
        let mut guard = SubscriptionGuard::new(id, prev, register, unregister);
        self.send_request(method, Some(params)).await?;
        guard.disarm();
        Ok(())
    }

    // ===== 事件订阅（先注册本地回调再发 RPC，失败自动回滚）=====

    /// 订阅按键事件；事件到达时调用 handler。
    /// 参数：id - 插件内订阅 ID（退订时使用同一 ID）；filter - 关注的事件过滤器。
    pub async fn subscribe_hotkey(
        &self,
        id: &str,
        filter: HotkeyEventFilter,
        handler: impl Fn(HotkeyEvent) + Send + Sync + 'static,
    ) -> Result<(), HostError> {
        let params = HotkeySubscribeParams {
            id: id.to_string(),
            filter,
        };
        self.subscribe_with_rollback(
            id,
            Arc::new(handler) as events::HotkeyEventHandler,
            events::register_hotkey,
            events::unregister_hotkey,
            host::HOTKEY_SUBSCRIBE,
            &params,
        )
        .await
    }

    /// 退订按键事件。
    pub async fn unsubscribe_hotkey(&self, id: &str) -> Result<(), HostError> {
        let params = HotkeyUnsubscribeParams { id: id.to_string() };
        self.send_request(host::HOTKEY_UNSUBSCRIBE, Some(&params))
            .await?;
        events::unregister_hotkey(id);
        Ok(())
    }

    /// 订阅安装监控事件（开始菜单等目录变化）；事件到达时调用 handler。
    pub async fn subscribe_installation(
        &self,
        id: &str,
        handler: impl Fn(InstallationEvent) + Send + Sync + 'static,
    ) -> Result<(), HostError> {
        let params = InstallationSubscribeParams { id: id.to_string() };
        self.subscribe_with_rollback(
            id,
            Arc::new(handler) as events::InstallationEventHandler,
            events::register_installation,
            events::unregister_installation,
            host::INSTALLATION_SUBSCRIBE,
            &params,
        )
        .await
    }

    /// 退订安装监控事件。
    pub async fn unsubscribe_installation(&self, id: &str) -> Result<(), HostError> {
        let params = InstallationUnsubscribeParams { id: id.to_string() };
        self.send_request(host::INSTALLATION_UNSUBSCRIBE, Some(&params))
            .await?;
        events::unregister_installation(id);
        Ok(())
    }

    /// 订阅窗口焦点事件；事件到达时调用 handler。
    pub async fn subscribe_focus(
        &self,
        id: &str,
        handler: impl Fn(FocusEvent) + Send + Sync + 'static,
    ) -> Result<(), HostError> {
        let params = FocusSubscribeParams { id: id.to_string() };
        self.subscribe_with_rollback(
            id,
            Arc::new(handler) as events::FocusEventHandler,
            events::register_focus,
            events::unregister_focus,
            host::FOCUS_SUBSCRIBE,
            &params,
        )
        .await
    }

    /// 退订窗口焦点事件。
    pub async fn unsubscribe_focus(&self, id: &str) -> Result<(), HostError> {
        let params = FocusUnsubscribeParams { id: id.to_string() };
        self.send_request(host::FOCUS_UNSUBSCRIBE, Some(&params))
            .await?;
        events::unregister_focus(id);
        Ok(())
    }
}

/// 测试用 `HostTransport` 桩实现（需启用 `mock` feature）。
///
/// 无全局状态：每个测试用例构造独立实例并通过 `mock.host_proxy()` 或
/// `HostProxy::from_transport(Arc::new(mock))` 注入，支持完全并行的单元测试。
#[cfg(feature = "mock")]
pub type MockRequestHandler =
    Arc<dyn Fn(Option<&RawValue>) -> Result<Option<Box<RawValue>>, HostError> + Send + Sync>;

#[cfg(feature = "mock")]
struct MockHostState {
    locale: String,
    theme: Theme,
    system_theme: Theme,
    apps: Vec<AppInfo>,
    icon_bytes: Vec<u8>,
    capabilities: Vec<PlatformCapability>,
    models: Vec<ModelInfo>,
    resolved_paths: HashMap<KnownPath, String>,
    resources: HashMap<String, Vec<u8>>,
    cache: HashMap<(String, String), Vec<u8>>,
    closed: bool,
    error_stubs: HashMap<String, HostError>,
    result_stubs: HashMap<String, Option<Box<RawValue>>>,
    request_handlers: HashMap<String, MockRequestHandler>,
    recorded_calls: Vec<(String, Option<String>)>,
    recorded_notifications: Vec<(String, Option<String>)>,
}

#[cfg(feature = "mock")]
impl Default for MockHostState {
    fn default() -> Self {
        Self {
            locale: "en-US".to_string(),
            theme: Theme::Light,
            system_theme: Theme::Light,
            apps: Vec::new(),
            icon_bytes: Vec::new(),
            capabilities: Vec::new(),
            models: Vec::new(),
            resolved_paths: HashMap::new(),
            resources: HashMap::new(),
            cache: HashMap::new(),
            closed: false,
            error_stubs: HashMap::new(),
            result_stubs: HashMap::new(),
            request_handlers: HashMap::new(),
            recorded_calls: Vec::new(),
            recorded_notifications: Vec::new(),
        }
    }
}

/// 进程级单调递增的 Mock 定时器 ID 分配器，避免并行单元测试中不同 `MockHostProxy` 实例冲突。
#[cfg(feature = "mock")]
static NEXT_MOCK_TIMER_ID: AtomicU64 = AtomicU64::new(1);

/// 内存态 `HostTransport` 模拟桩（需启用 `mock` feature）。
#[cfg(feature = "mock")]
#[derive(Clone, Default)]
pub struct MockHostProxy {
    state: Arc<std::sync::Mutex<MockHostState>>,
}

#[cfg(feature = "mock")]
impl MockHostProxy {
    /// 构造带合理默认值的 `MockHostProxy`（`locale = "en-US"`、`theme = Theme::Light`、空集合、内存缓存与资源表）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造绑定当前桩的 `Arc<HostProxy>`，可直接传给 `with_host(...)` 或 `PluginApp::builder().with_host_proxy(...)`。
    pub fn host_proxy(&self) -> Arc<HostProxy> {
        Arc::new(HostProxy::from_transport(Arc::new(self.clone())))
    }

    /// 配置 `host/i18n.get_locale` 返回值。
    pub fn set_locale(&self, locale: impl Into<String>) {
        self.state.lock().expect("mock lock poisoned").locale = locale.into();
    }

    /// 配置 `host/theme.get` 返回值。
    pub fn set_theme(&self, theme: Theme) {
        self.state.lock().expect("mock lock poisoned").theme = theme;
    }

    /// 配置 `host/theme.get_system` 返回值。
    pub fn set_system_theme(&self, theme: Theme) {
        self.state.lock().expect("mock lock poisoned").system_theme = theme;
    }

    /// 配置 `host/app.enumerate` 返回的应用列表。
    pub fn set_apps(&self, apps: Vec<AppInfo>) {
        self.state.lock().expect("mock lock poisoned").apps = apps;
    }

    /// 配置 `host/icon.{get,extract,refresh}` 返回的原始图标字节。
    pub fn set_icon(&self, bytes: Vec<u8>) {
        self.state.lock().expect("mock lock poisoned").icon_bytes = bytes;
    }

    /// 配置 `host/platform.capabilities` 返回的平台能力列表。
    pub fn set_capabilities(&self, caps: Vec<PlatformCapability>) {
        self.state.lock().expect("mock lock poisoned").capabilities = caps;
    }

    /// 配置 `host/model.list` 返回的模型清单。
    pub fn set_models(&self, models: Vec<ModelInfo>) {
        self.state.lock().expect("mock lock poisoned").models = models;
    }

    /// 配置指定 `KnownPath` 在 `host/path.resolve` 中的返回路径。
    pub fn set_resolved_path(&self, kind: KnownPath, path: impl Into<String>) {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .resolved_paths
            .insert(kind, path.into());
    }

    /// 为指定 `host/*` 方法注入 JSON-RPC 错误码（自动映射为 `HostError::PermissionDenied` 等变体）。
    pub fn stub_error(&self, method: impl Into<String>, code: i32, message: impl Into<String>) {
        let err = HostError::from(JsonRpcError::new(code, message));
        self.stub_host_error(method, err);
    }

    /// 为指定 `host/*` 方法直接注入任意 `HostError`（如 `HostError::Timeout`）。
    pub fn stub_host_error(&self, method: impl Into<String>, err: HostError) {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .error_stubs
            .insert(method.into(), err);
    }

    /// 为指定 `host/*` 方法注入强类型成功返回值。
    pub fn stub_result<T: Serialize + ?Sized>(&self, method: impl Into<String>, value: &T) {
        let raw = to_raw(value).expect("mock stub_result value must serialize");
        self.state
            .lock()
            .expect("mock lock poisoned")
            .result_stubs
            .insert(method.into(), Some(raw));
    }

    /// 清除指定方法上的错误/结果/动态桩。
    pub fn clear_stub(&self, method: &str) {
        let mut guard = self.state.lock().expect("mock lock poisoned");
        guard.error_stubs.remove(method);
        guard.result_stubs.remove(method);
        guard.request_handlers.remove(method);
    }

    /// 为指定 `host/*` 方法注册自定义回调（优先级高于静态桩与默认分支）。
    pub fn on_request(
        &self,
        method: impl Into<String>,
        handler: impl Fn(Option<&RawValue>) -> Result<Option<Box<RawValue>>, HostError>
        + Send
        + Sync
        + 'static,
    ) {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .request_handlers
            .insert(method.into(), Arc::new(handler));
    }

    /// 返回按调用顺序记录的全部 `host/*` 请求 `(method, params_json)`。
    pub fn recorded_calls(&self) -> Vec<(String, Option<String>)> {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .recorded_calls
            .clone()
    }

    /// 返回指定 `host/*` 方法的所有已记录请求参数 JSON。
    pub fn calls_for(&self, method: &str) -> Vec<Option<String>> {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .recorded_calls
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }

    /// 返回按顺序记录的全部单向通知 `(method, params_json)`。
    pub fn recorded_notifications(&self) -> Vec<(String, Option<String>)> {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .recorded_notifications
            .clone()
    }

    /// 清空已记录的请求与通知历史。
    pub fn clear_recorded(&self) {
        let mut guard = self.state.lock().expect("mock lock poisoned");
        guard.recorded_calls.clear();
        guard.recorded_notifications.clear();
    }
}

#[cfg(feature = "mock")]
impl From<MockHostProxy> for HostProxy {
    fn from(mock: MockHostProxy) -> Self {
        Self::from_transport(Arc::new(mock))
    }
}

#[cfg(feature = "mock")]
#[async_trait::async_trait]
impl HostTransport for MockHostProxy {
    async fn send_request(
        &self,
        method: &str,
        params: Option<Box<RawValue>>,
        _timeout: Duration,
    ) -> Result<Option<Box<RawValue>>, HostError> {
        let custom_handler = {
            let mut guard = self.state.lock().expect("mock lock poisoned");
            if guard.closed {
                return Err(HostError::TransportClosed);
            }
            guard.recorded_calls.push((
                method.to_string(),
                params.as_ref().map(|r| r.get().to_string()),
            ));
            guard.request_handlers.get(method).cloned()
        };

        if let Some(handler) = custom_handler {
            return handler(params.as_deref());
        }

        let mut guard = self.state.lock().expect("mock lock poisoned");
        if let Some(err) = guard.error_stubs.get(method).cloned() {
            return Err(err);
        }
        if let Some(raw) = guard.result_stubs.get(method).cloned() {
            return Ok(raw);
        }

        fn mock_encode<T: Serialize + ?Sized>(
            value: &T,
        ) -> Result<Option<Box<RawValue>>, HostError> {
            to_raw(value)
                .map(Some)
                .map_err(|e| HostError::Encode(e.to_string()))
        }

        match method {
            host::GET_LOCALE => mock_encode(&guard.locale),
            host::GET_THEME => mock_encode(guard.theme.as_str()),
            host::THEME_GET_SYSTEM => mock_encode(guard.system_theme.as_str()),
            host::APP_ENUMERATE => mock_encode(&guard.apps),
            host::APP_LAUNCH => mock_encode(&0u32),
            host::APP_ICON_PATH | host::PATH_RESOLVE_LNK => Ok(None),
            host::ICON_GET | host::ICON_EXTRACT | host::ICON_REFRESH => {
                mock_encode(&STANDARD.encode(&guard.icon_bytes))
            }
            host::PATH_RESOLVE => {
                let p: PathResolveParams =
                    parse_raw(params.as_deref()).map_err(|e| HostError::Decode(e.to_string()))?;
                let resolved = guard
                    .resolved_paths
                    .get(&p.kind)
                    .cloned()
                    .unwrap_or_default();
                mock_encode(&resolved)
            }
            host::PATH_LOCALIZED_NAMES => mock_encode(&HashMap::<String, String>::new()),
            host::PLATFORM_CAPABILITIES => mock_encode(&guard.capabilities),
            host::MODEL_LIST => mock_encode(&guard.models),
            host::MODEL_INFO => {
                let p: ModelInfoParams =
                    parse_raw(params.as_deref()).map_err(|e| HostError::Decode(e.to_string()))?;
                let found = guard
                    .models
                    .iter()
                    .find(|m| m.model_id == p.model_id)
                    .cloned();
                mock_encode(&found)
            }
            host::WINDOW_ACTIVATE_BY_PROCESS
            | host::WINDOW_ACTIVATE_BY_PID
            | host::WINDOW_ACTIVATE_BY_TITLE
            | host::PARAMETER_HAS_SYSTEM => mock_encode(&false),
            host::PARAMETER_COUNT_USER => mock_encode(&0usize),
            host::PARAMETER_RESOLVE | host::RESOURCE_UPLOAD => mock_encode(""),
            host::RESOURCE_PUT => {
                let p: ResourcePutParams =
                    parse_raw(params.as_deref()).map_err(|e| HostError::Decode(e.to_string()))?;
                let bytes = STANDARD
                    .decode(&p.bytes_b64)
                    .map_err(|e| HostError::Decode(e.to_string()))?;
                guard.resources.insert(p.resource_id, bytes);
                Ok(None)
            }
            host::RESOURCE_GET => {
                let p: ResourceGetParams =
                    parse_raw(params.as_deref()).map_err(|e| HostError::Decode(e.to_string()))?;
                let bytes = guard
                    .resources
                    .get(&p.resource_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                mock_encode(&STANDARD.encode(bytes))
            }
            host::RESOURCE_DELETE => {
                let p: ResourceDeleteParams =
                    parse_raw(params.as_deref()).map_err(|e| HostError::Decode(e.to_string()))?;
                guard.resources.remove(&p.resource_id);
                Ok(None)
            }
            host::RESOURCE_LIST => {
                let mut keys: Vec<String> = guard.resources.keys().cloned().collect();
                keys.sort();
                mock_encode(&keys)
            }
            host::CACHE_PUT => {
                let p: CachePutParams =
                    parse_raw(params.as_deref()).map_err(|e| HostError::Decode(e.to_string()))?;
                let bytes = STANDARD
                    .decode(&p.bytes_b64)
                    .map_err(|e| HostError::Decode(e.to_string()))?;
                guard.cache.insert((p.domain, p.key), bytes);
                Ok(None)
            }
            host::CACHE_GET => {
                let p: CacheGetParams =
                    parse_raw(params.as_deref()).map_err(|e| HostError::Decode(e.to_string()))?;
                match guard.cache.get(&(p.domain, p.key)) {
                    Some(bytes) => mock_encode(&STANDARD.encode(bytes)),
                    None => Ok(None),
                }
            }
            host::CACHE_DELETE => {
                let p: CacheDeleteParams =
                    parse_raw(params.as_deref()).map_err(|e| HostError::Decode(e.to_string()))?;
                guard.cache.remove(&(p.domain, p.key));
                Ok(None)
            }
            host::CACHE_CLEANUP => Ok(None),
            host::TIMER_SET_TIMEOUT | host::TIMER_SET_INTERVAL => {
                let id = NEXT_MOCK_TIMER_ID.fetch_add(1, Ordering::Relaxed);
                mock_encode(&id)
            }
            host::SHELL_OPEN
            | host::SHELL_OPEN_FOLDER
            | host::SHELL_EXECUTE_ELEVATION
            | host::SHELL_EXECUTE_COMMAND
            | host::NOTIFY
            | host::SDK_CONFIG_UPDATE
            | host::CLIPBOARD_SET_TEXT
            | host::TIMER_CANCEL
            | host::TIMER_CANCEL_ALL
            | host::HOTKEY_SUBSCRIBE
            | host::HOTKEY_UNSUBSCRIBE
            | host::INSTALLATION_SUBSCRIBE
            | host::INSTALLATION_UNSUBSCRIBE
            | host::FOCUS_SUBSCRIBE
            | host::FOCUS_UNSUBSCRIBE
            | host::MODEL_STREAM_CANCEL => Ok(None),
            host::MODEL_CHAT
            | host::MODEL_STREAM_CHAT
            | host::MODEL_EMBEDDING
            | host::MODEL_SIMILARITY => Err(HostError::MethodNotFound(format!(
                "mock stub not configured for {method}"
            ))),
            other => Err(HostError::MethodNotFound(other.to_string())),
        }
    }

    async fn send_notification(
        &self,
        method: &str,
        params: Option<Box<RawValue>>,
    ) -> Result<(), HostError> {
        let mut guard = self.state.lock().expect("mock lock poisoned");
        if guard.closed {
            return Err(HostError::TransportClosed);
        }
        guard.recorded_notifications.push((
            method.to_string(),
            params.as_ref().map(|r| r.get().to_string()),
        ));
        Ok(())
    }

    fn send_notification_no_wait(&self, method: &str, params: Option<Box<RawValue>>) {
        let mut guard = self.state.lock().expect("mock lock poisoned");
        if guard.closed {
            return;
        }
        guard.recorded_notifications.push((
            method.to_string(),
            params.as_ref().map(|r| r.get().to_string()),
        ));
    }

    fn mark_closed(&self) {
        self.state.lock().expect("mock lock poisoned").closed = true;
    }

    fn is_closed(&self) -> bool {
        self.state.lock().expect("mock lock poisoned").closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_proxy() -> (Arc<HostProxy>, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(16);
        let pending: Arc<PendingHostCalls> = Arc::new(DashMap::new());
        (Arc::new(HostProxy::new(pending, tx)), rx)
    }

    /// 回归测试：host/* 请求必须以**干净 JSON** 投递到 outbound 通道，
    /// 分帧由 write_task 统一完成。
    #[tokio::test]
    async fn send_request_posts_clean_json_without_embedded_frame() {
        let (proxy, mut rx) = make_proxy();

        // log_no_wait 是同步 fire-and-forget：直接检查通道里的字节。
        proxy.log_no_wait("warn", "test message");
        let bytes = rx.recv().await.expect("log_no_wait 应投递一条消息");
        let text = String::from_utf8(bytes.clone()).expect("UTF-8");
        assert!(
            !text.contains("Content-Length"),
            "outbound 通道中的消息不得包含帧头（双重分帧）: {:?}",
            text
        );
        // 必须是合法 JSON-RPC Notification（不含 id）
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("干净 JSON 可解析");
        assert!(v.get("id").is_none(), "host/log Notification 不得包含 id");
        assert_eq!(v["method"], host::LOG);
        assert_eq!(v["params"]["message"], "test message");
    }

    /// 验证 3.0 协议载荷在 HostProxy 中的序列化形态（shell_open / resolve_path / get_icon / resolve_parameters）。
    #[tokio::test]
    async fn host_proxy_sends_protocol_3_typed_payloads() {
        let (proxy, mut rx) = make_proxy();

        let p = proxy.clone();
        let t1 = tokio::spawn(async move {
            let _ = p
                .shell_open(OpenTarget::Url("https://example.com".into()))
                .await;
        });
        let b1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let v1: serde_json::Value = serde_json::from_slice(&b1).unwrap();
        assert_eq!(v1["method"], host::SHELL_OPEN);
        assert_eq!(v1["params"]["target"]["type"], "url");
        assert_eq!(v1["params"]["target"]["value"], "https://example.com");
        t1.abort();

        let p = proxy.clone();
        let t2 = tokio::spawn(async move {
            let _ = p.resolve_path(KnownPath::UserDesktop).await;
        });
        let b2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let v2: serde_json::Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(v2["method"], host::PATH_RESOLVE);
        assert_eq!(v2["params"]["kind"], "userDesktop");
        t2.abort();

        let p = proxy.clone();
        let t3 = tokio::spawn(async move {
            let _ = p.get_icon(&IconRequest::Extension(".rs".into())).await;
        });
        let b3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let v3: serde_json::Value = serde_json::from_slice(&b3).unwrap();
        assert_eq!(v3["method"], host::ICON_GET);
        assert_eq!(v3["params"]["request"]["type"], "extension");
        assert_eq!(v3["params"]["request"]["value"], ".rs");
        t3.abort();

        let p = proxy.clone();
        let t4 = tokio::spawn(async move {
            let _ = p.resolve_parameters("{query}", &["abc".to_string()]).await;
        });
        let b4 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let v4: serde_json::Value = serde_json::from_slice(&b4).unwrap();
        assert_eq!(v4["method"], host::PARAMETER_RESOLVE);
        assert_eq!(v4["params"]["template"], "{query}");
        assert_eq!(v4["params"]["userArgs"][0], "abc");
        assert!(v4["params"]["snapshot"].is_null());
        t4.abort();
    }

    /// send_request 投递的也必须是干净 JSON（await 路径）。
    #[tokio::test]
    async fn send_request_await_path_posts_clean_json() {
        let (proxy, mut rx) = make_proxy();
        let task = tokio::spawn(async move {
            let _ = proxy.model_list().await;
        });
        let bytes = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("send_request 应投递一条消息")
            .expect("通道未关闭");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("Content-Length"),
            "outbound 通道中的消息不得包含帧头（双重分帧）: {:?}",
            text
        );
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("干净 JSON 可解析");
        assert_eq!(v["method"], host::MODEL_LIST);
        task.abort();
    }

    #[tokio::test]
    async fn send_request_respects_shared_deadline_under_outbound_backpressure() {
        let (tx, _rx) = mpsc::channel::<Vec<u8>>(1);
        // 预先填满唯一槽位，使 outbound_tx.send 进入背压阻塞
        tx.send(b"full".to_vec()).await.unwrap();
        let pending: Arc<PendingHostCalls> = Arc::new(DashMap::new());
        let proxy = HostProxy::new(pending.clone(), tx);

        let start = std::time::Instant::now();
        let err = tokio::time::timeout(
            Duration::from_millis(250),
            proxy.send_request_inner::<()>(host::GET_LOCALE, None, Duration::from_millis(50)),
        )
        .await
        .expect("outbound 背压下 send_request_inner 必须在共享期限 50ms 内返回，不得挂起")
        .expect_err("背压超时应返回错误");

        assert_eq!(err, HostError::Timeout);
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(pending.len(), 0, "超时后 pending 必须清理");
    }

    #[cfg(feature = "mock")]
    #[tokio::test]
    async fn host_proxy_maps_structured_errors_and_supports_mock_transport() {
        let mock = MockHostProxy::new();
        mock.stub_error(
            host::SHELL_OPEN,
            codes::PERMISSION_DENIED,
            "missing shell permission",
        );
        mock.stub_error(host::NOTIFY, codes::QUOTA_EXCEEDED, "notify rate limited");
        mock.stub_error(host::APP_LAUNCH, codes::METHOD_NOT_FOUND, "missing method");
        mock.set_apps(vec![AppInfo {
            app_id: "app.notepad".into(),
            display_name: "Notepad".into(),
            icon: IconRequest::Path("C:\\notepad.exe".into()),
            install_path: Some("C:\\notepad.exe".into()),
            search_keywords: vec!["note".into()],
        }]);
        mock.set_theme(Theme::Dark);
        mock.set_icon(b"WEBP_ICON_BYTES".to_vec());
        mock.set_models(vec![ModelInfo {
            model_id: "openai/gpt-4o".into(),
            name: "GPT-4o".into(),
            kind: hare_plugin_api::services::model::ModelKind::Chat {
                context_window: Some(128_000),
                max_output: Some(4096),
                supports_stream: true,
                capabilities: Vec::new(),
            },
            provider: "openai".into(),
            provider_name: "OpenAI".into(),
        }]);

        let proxy = HostProxy::from_transport(Arc::new(mock.clone()));

        assert!(matches!(
            proxy
                .shell_open(OpenTarget::Url("https://example.com".into()))
                .await,
            Err(HostError::PermissionDenied(msg)) if msg.contains("shell")
        ));
        assert!(matches!(
            proxy.notify("Title", "Body").await,
            Err(HostError::QuotaExceeded(msg)) if msg.contains("rate")
        ));
        assert!(matches!(
            proxy.launch_app("app.notepad", None).await,
            Err(HostError::MethodNotFound(msg)) if msg.contains("missing")
        ));

        let apps: Vec<AppInfo> = proxy.enumerate_apps().await.expect("enumerate_apps");
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].app_id, "app.notepad");

        let theme: Theme = proxy.get_theme().await.expect("get_theme");
        assert_eq!(theme, Theme::Dark);

        let icon: Vec<u8> = proxy
            .get_icon(&IconRequest::Extension(".rs".into()))
            .await
            .expect("get_icon");
        assert_eq!(icon, b"WEBP_ICON_BYTES");

        let info = proxy
            .model_info("openai/gpt-4o")
            .await
            .expect("model_info")
            .expect("should find seeded model");
        assert_eq!(info.name, "GPT-4o");
        assert!(
            proxy
                .model_info("missing/model")
                .await
                .expect("model_info miss")
                .is_none()
        );
    }

    /// `model_info` 与 `model_stream_chat` 完整覆盖查询、早到首片、全分片顺序投递、
    /// `Done` 自动清理、`cancel()`、启动失败回滚与未终结 `Drop` 尽力取消。
    #[tokio::test]
    async fn model_info_and_stream_chat_deliver_chunks_and_cleanup_on_done_or_cancel() {
        use hare_plugin_api::services::model::{
            ChatCapability, ModelChatMessage, ModelChatRole, ModelKind, ModelStreamChunk,
            ModelThinkingBlock, ModelToolCall,
        };
        use hare_plugin_protocol::messages::{
            ModelInfoParams, ModelStreamCancelParams, ModelStreamChatParams, ModelStreamChunkEvent,
        };
        use hare_plugin_protocol::methods::event;
        use std::sync::Mutex;

        /// 流式对话单测传输桩：模拟 `model.info` / `model.stream_chat` / `model.stream_cancel`，
        /// 仅限本单测函数内使用。
        struct StreamTestTransport {
            /// 下一次 `model.stream_chat` 是否立即返回配额超限错误。
            fail_next_stream: AtomicBool,
            /// 下一次 `model.stream_chat` 是否在通知后永久挂起，用于测试中途取消。
            stall_next_stream: AtomicBool,
            /// 挂起分支已进入时发出通知，供测试唤醒并 drop 在途 Future。
            stalled_started: Arc<tokio::sync::Notify>,
            /// 最近一次发起 `model.stream_chat` 时宿主侧收到的 `stream_id`（`Mutex` 供并发任务写入，None 表示尚未发起）。
            last_stream_id: Mutex<Option<String>>,
            /// 已收到 `model.stream_cancel` 的 `stream_id` 列表（`Mutex` 供异步取消任务追加）。
            cancelled: Mutex<Vec<String>>,
            /// 收到 `model.stream_cancel` 后唤醒等待方。
            cancel_notify: Arc<tokio::sync::Notify>,
            /// 下一次 `model.stream_chat` 是否在返回 RPC 响应前抢先推送首片 Delta。
            emit_early_delta: AtomicBool,
        }

        #[async_trait::async_trait]
        impl HostTransport for StreamTestTransport {
            async fn send_request(
                &self,
                method: &str,
                params: Option<Box<RawValue>>,
                _timeout: Duration,
            ) -> Result<Option<Box<RawValue>>, HostError> {
                match method {
                    host::MODEL_INFO => {
                        let p: ModelInfoParams = parse_raw(params.as_deref()).unwrap();
                        if p.model_id == "anthropic/claude-sonnet" {
                            let info = ModelInfo {
                                model_id: p.model_id,
                                name: "Claude Sonnet".into(),
                                kind: ModelKind::Chat {
                                    context_window: Some(200_000),
                                    max_output: Some(8192),
                                    supports_stream: true,
                                    capabilities: vec![ChatCapability::Tools],
                                },
                                provider: "anthropic".into(),
                                provider_name: "Anthropic".into(),
                            };
                            Ok(Some(to_raw(&Some(info)).unwrap()))
                        } else {
                            Ok(Some(to_raw(&Option::<ModelInfo>::None).unwrap()))
                        }
                    }
                    host::MODEL_STREAM_CHAT => {
                        let p: ModelStreamChatParams = parse_raw(params.as_deref()).unwrap();
                        assert!(
                            events::has_model_stream(&p.stream_id),
                            "发起 host/model.stream_chat RPC 前必须已登记本地流表"
                        );
                        *self.last_stream_id.lock().unwrap() = Some(p.stream_id.clone());
                        if self.fail_next_stream.swap(false, Ordering::SeqCst) {
                            return Err(HostError::QuotaExceeded("too many streams".into()));
                        }
                        if self.stall_next_stream.swap(false, Ordering::SeqCst) {
                            self.stalled_started.notify_waiters();
                            std::future::pending::<()>().await;
                        }
                        if self.emit_early_delta.swap(false, Ordering::SeqCst) {
                            // 模拟宿主在返回 RPC 响应前即抢先推送首片 Delta，校验先登记后发 RPC 不丢首片
                            let ev = to_raw(&ModelStreamChunkEvent {
                                stream_id: p.stream_id.clone(),
                                chunk: ModelStreamChunk::Delta("early-".into()),
                            })
                            .unwrap();
                            assert!(events::dispatch(
                                event::MODEL_STREAM_CHUNK,
                                Some(ev.as_ref())
                            ));
                        }
                        Ok(None)
                    }
                    host::MODEL_STREAM_CANCEL => {
                        let p: ModelStreamCancelParams = parse_raw(params.as_deref()).unwrap();
                        self.cancelled.lock().unwrap().push(p.stream_id);
                        self.cancel_notify.notify_waiters();
                        Ok(None)
                    }
                    other => Err(HostError::MethodNotFound(other.to_string())),
                }
            }
        }

        let transport = Arc::new(StreamTestTransport {
            fail_next_stream: AtomicBool::new(false),
            stall_next_stream: AtomicBool::new(false),
            stalled_started: Arc::new(tokio::sync::Notify::new()),
            last_stream_id: Mutex::new(None),
            cancelled: Mutex::new(Vec::new()),
            cancel_notify: Arc::new(tokio::sync::Notify::new()),
            emit_early_delta: AtomicBool::new(true),
        });
        let proxy = HostProxy::from_transport(transport.clone());

        // 1. model_info: Some / None
        let hit = proxy
            .model_info("anthropic/claude-sonnet")
            .await
            .expect("model_info hit");
        assert_eq!(hit.unwrap().name, "Claude Sonnet");
        let miss = proxy
            .model_info("missing/model")
            .await
            .expect("model_info miss");
        assert!(miss.is_none());

        let make_req = || ModelChatRequest {
            model_id: "anthropic/claude-sonnet".into(),
            messages: vec![ModelChatMessage::text(ModelChatRole::User, "hello")],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            tools: Vec::new(),
            session_id: None,
        };

        // 2 & 3. 早到 Delta + ThinkingBlocks + ToolCalls + Done 自动清理
        let mut stream = proxy
            .model_stream_chat(make_req())
            .await
            .expect("stream start");
        let sid = stream.stream_id().to_string();
        assert!(events::has_model_stream(&sid));

        for chunk in [
            ModelStreamChunk::ThinkingBlocks(vec![ModelThinkingBlock::Thinking {
                thinking: "plan".into(),
                signature: "sig-1".into(),
            }]),
            ModelStreamChunk::ToolCalls(vec![ModelToolCall {
                id: "call_1".into(),
                name: "lookup".into(),
                arguments: "{}".into(),
            }]),
            ModelStreamChunk::Done {
                finish_reason: Some("tool_calls".into()),
            },
        ] {
            let ev = to_raw(&ModelStreamChunkEvent {
                stream_id: sid.clone(),
                chunk,
            })
            .unwrap();
            assert!(events::dispatch(
                event::MODEL_STREAM_CHUNK,
                Some(ev.as_ref())
            ));
        }

        assert!(matches!(stream.recv().await, Some(ModelStreamChunk::Delta(s)) if s == "early-"));
        assert!(matches!(
            stream.recv().await,
            Some(ModelStreamChunk::ThinkingBlocks(b)) if b.len() == 1
        ));
        assert!(matches!(
            stream.recv().await,
            Some(ModelStreamChunk::ToolCalls(t)) if t.len() == 1
        ));
        assert!(matches!(
            stream.recv().await,
            Some(ModelStreamChunk::Done {
                finish_reason: Some(r)
            }) if r == "tool_calls"
        ));
        assert!(stream.recv().await.is_none());
        assert!(!events::has_model_stream(&sid), "Done 后必须清空本地注册表");

        // 4. 显式 cancel()
        let mut s_cancel = proxy
            .model_stream_chat(make_req())
            .await
            .expect("cancelable stream");
        let sid_cancel = s_cancel.stream_id().to_string();
        assert!(events::has_model_stream(&sid_cancel));
        s_cancel.cancel().await.expect("cancel ok");
        assert!(!events::has_model_stream(&sid_cancel));
        assert!(transport.cancelled.lock().unwrap().contains(&sid_cancel));

        // 5. RPC 启动失败自动回滚本地注册表且不发多余 stream_cancel
        let cancels_before_fail = transport.cancelled.lock().unwrap().len();
        transport.fail_next_stream.store(true, Ordering::SeqCst);
        let err = proxy.model_stream_chat(make_req()).await.unwrap_err();
        assert!(matches!(err, HostError::QuotaExceeded(_)));
        let failed_sid = transport
            .last_stream_id
            .lock()
            .unwrap()
            .clone()
            .expect("RPC 发起时应记录 stream_id");
        assert!(
            !events::has_model_stream(&failed_sid),
            "RPC 启动失败后必须从本地注册表回滚该流"
        );
        assert_eq!(
            transport.cancelled.lock().unwrap().len(),
            cancels_before_fail
        );

        // 6. 未终结直接 drop 触发尽力取消
        let s_drop = proxy
            .model_stream_chat(make_req())
            .await
            .expect("droppable stream");
        let sid_drop = s_drop.stream_id().to_string();
        let wait_cancel = transport.cancel_notify.notified();
        drop(s_drop);
        assert!(!events::has_model_stream(&sid_drop));
        tokio::time::timeout(Duration::from_secs(2), wait_cancel)
            .await
            .expect("未终结 drop 应尽力发送 host/model.stream_cancel");
        assert!(transport.cancelled.lock().unwrap().contains(&sid_drop));

        // 7. model_stream_chat Future 在等待 RPC 返回途中被取消时，应注销本地表并尽力发送 stream_cancel
        let cancels_before_abort = transport.cancelled.lock().unwrap().len();
        transport.stall_next_stream.store(true, Ordering::SeqCst);
        let wait_started = transport.stalled_started.notified();
        let wait_abort_cancel = transport.cancel_notify.notified();
        let mut inflight = Box::pin(proxy.model_stream_chat(make_req()));
        tokio::select! {
            _ = &mut inflight => panic!("stalled stream should not resolve"),
            _ = wait_started => {}
        }
        let aborted_sid = transport
            .last_stream_id
            .lock()
            .unwrap()
            .clone()
            .expect("卡住的 RPC 应已记录 stream_id");
        assert!(
            events::has_model_stream(&aborted_sid),
            "Future 取消前该流应仍登记在本地注册表"
        );
        drop(inflight);
        assert!(
            !events::has_model_stream(&aborted_sid),
            "Future 中途取消后必须从本地注册表注销该流"
        );
        tokio::time::timeout(Duration::from_secs(2), wait_abort_cancel)
            .await
            .expect("Future 中途取消应尽力发送 host/model.stream_cancel");
        assert_eq!(
            transport.cancelled.lock().unwrap().len(),
            cancels_before_abort + 1
        );
        assert!(transport.cancelled.lock().unwrap().contains(&aborted_sid));

        // 8. 消费滞后导致 256 槽有界缓冲满时，自动注销流、向宿主发送 stream_cancel，且消费完 256 条后自然结束
        let mut s_overflow = proxy
            .model_stream_chat(make_req())
            .await
            .expect("overflow stream start");
        let sid_overflow = s_overflow.stream_id().to_string();
        let wait_overflow_cancel = transport.cancel_notify.notified();
        for i in 0..=events::MODEL_STREAM_BUFFER_CAPACITY {
            let ev = to_raw(&ModelStreamChunkEvent {
                stream_id: sid_overflow.clone(),
                chunk: ModelStreamChunk::Delta(format!("d-{i}")),
            })
            .unwrap();
            assert!(events::dispatch(
                event::MODEL_STREAM_CHUNK,
                Some(ev.as_ref())
            ));
        }
        assert!(
            !events::has_model_stream(&sid_overflow),
            "溢出后应立即注销本地流表"
        );
        tokio::time::timeout(Duration::from_secs(2), wait_overflow_cancel)
            .await
            .expect("有界缓冲溢出后应自动异步向宿主发送 host/model.stream_cancel");
        assert!(transport.cancelled.lock().unwrap().contains(&sid_overflow));
        let mut drained = 0usize;
        while s_overflow.recv().await.is_some() {
            drained += 1;
        }
        assert_eq!(drained, events::MODEL_STREAM_BUFFER_CAPACITY);
    }

    /// `ChannelHostTransport` 在出站请求或通知超过 `MAX_FRAME_SIZE` 时必须在登记 `pending` 前立即返回 `HostError::Encode`。
    #[tokio::test]
    async fn channel_host_transport_rejects_oversized_outbound_frames_before_pending() {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(8);
        let pending: Arc<PendingHostCalls> = Arc::new(DashMap::new());
        let transport = ChannelHostTransport::new(Arc::clone(&pending), tx);

        let huge_params = to_raw(&"x".repeat(MAX_FRAME_SIZE + 64)).unwrap();
        let req_err = transport
            .send_request(
                host::RESOURCE_PUT,
                Some(huge_params.clone()),
                Duration::from_secs(5),
            )
            .await
            .expect_err("超限 host 请求必须立即返回 Encode 错误");
        assert!(matches!(req_err, HostError::Encode(_)));
        assert_eq!(pending.len(), 0, "超限请求不得写入 pending");
        assert!(rx.try_recv().is_err(), "超限请求不得入队");

        let notif_err = transport
            .send_notification(host::LOG, Some(huge_params))
            .await
            .expect_err("超限 host 通知必须立即返回 Encode 错误");
        assert!(matches!(notif_err, HostError::Encode(_)));
        assert!(rx.try_recv().is_err(), "超限通知不得入队");
    }

    #[tokio::test]
    async fn timer_and_subscription_events_arriving_before_rpc_return_are_delivered() {
        use hare_plugin_api::services::hotkey::types::HotkeyEvent;
        use hare_plugin_protocol::messages::{HotkeyEventParams, TimerFiredParams};
        use hare_plugin_protocol::methods::event;
        use std::sync::atomic::{AtomicU64, Ordering};

        struct EarlyPushTransport;

        #[async_trait::async_trait]
        impl HostTransport for EarlyPushTransport {
            async fn send_request(
                &self,
                method: &str,
                _params: Option<Box<RawValue>>,
                _timeout: Duration,
            ) -> Result<Option<Box<RawValue>>, HostError> {
                match method {
                    host::TIMER_SET_TIMEOUT => {
                        // Simulate early host push arriving BEFORE send_request returns timer id=900_007.
                        let payload = to_raw(&TimerFiredParams { id: 900_007 }).unwrap();
                        assert!(events::dispatch(event::TIMER_FIRED, Some(payload.as_ref())));
                        Ok(Some(to_raw(&900_007u64).unwrap()))
                    }
                    host::HOTKEY_SUBSCRIBE => {
                        // Simulate early hotkey push arriving BEFORE subscribe RPC returns.
                        let payload = to_raw(&HotkeyEventParams {
                            id: "k1".into(),
                            event: HotkeyEvent::DoubleCtrl,
                        })
                        .unwrap();
                        assert!(events::dispatch(
                            event::HOTKEY_EVENT,
                            Some(payload.as_ref())
                        ));
                        Ok(None)
                    }
                    host::HOTKEY_UNSUBSCRIBE => Ok(None),
                    other => Err(HostError::MethodNotFound(other.to_string())),
                }
            }
        }

        let proxy = HostProxy::from_transport(Arc::new(EarlyPushTransport));

        let fired_timer_id = Arc::new(AtomicU64::new(0));
        let fired_timer_ref = Arc::clone(&fired_timer_id);
        let returned_id = proxy
            .set_timeout(Duration::ZERO, move |id| {
                fired_timer_ref.store(id, Ordering::SeqCst);
            })
            .await
            .expect("set_timeout should succeed");
        assert_eq!(returned_id, 900_007);
        assert_eq!(
            fired_timer_id.load(Ordering::SeqCst),
            900_007,
            "early timer.fired arriving before RPC return must be delivered"
        );
        assert!(
            !events::has_timer(900_007),
            "oneshot timer must not leak in events::TIMERS after early delivery"
        );

        let hotkey_hits = Arc::new(AtomicU64::new(0));
        let hotkey_hits_ref = Arc::clone(&hotkey_hits);
        proxy
            .subscribe_hotkey("k1", HotkeyEventFilter::DoubleCtrl, move |ev| {
                if matches!(ev, HotkeyEvent::DoubleCtrl) {
                    hotkey_hits_ref.fetch_add(1, Ordering::SeqCst);
                }
            })
            .await
            .expect("subscribe_hotkey should succeed");
        assert_eq!(
            hotkey_hits.load(Ordering::SeqCst),
            1,
            "early hotkey.event arriving before RPC return must be delivered"
        );

        proxy.unsubscribe_hotkey("k1").await.unwrap();
    }

    #[tokio::test]
    async fn subscribe_rolls_back_on_rpc_failure_and_interval_keeps_repeating_after_early_tick() {
        use hare_plugin_api::services::hotkey::types::HotkeyEvent;
        use hare_plugin_protocol::messages::{HotkeyEventParams, TimerFiredParams};
        use hare_plugin_protocol::methods::event;
        use std::sync::atomic::{AtomicU64, Ordering};

        struct MixedTransport;

        #[async_trait::async_trait]
        impl HostTransport for MixedTransport {
            async fn send_request(
                &self,
                method: &str,
                _params: Option<Box<RawValue>>,
                _timeout: Duration,
            ) -> Result<Option<Box<RawValue>>, HostError> {
                match method {
                    host::HOTKEY_SUBSCRIBE => Err(HostError::PermissionDenied("no events".into())),
                    host::TIMER_SET_INTERVAL => {
                        let payload = to_raw(&TimerFiredParams { id: 900_042 }).unwrap();
                        assert!(events::dispatch(event::TIMER_FIRED, Some(payload.as_ref())));
                        Ok(Some(to_raw(&900_042u64).unwrap()))
                    }
                    host::TIMER_CANCEL => Ok(None),
                    other => Err(HostError::MethodNotFound(other.to_string())),
                }
            }
        }

        let proxy = HostProxy::from_transport(Arc::new(MixedTransport));

        // 1. Failed subscribe must roll back local callback.
        let denied_hits = Arc::new(AtomicU64::new(0));
        let denied_hits_ref = Arc::clone(&denied_hits);
        let err = proxy
            .subscribe_hotkey("k-denied", HotkeyEventFilter::DoubleCtrl, move |_| {
                denied_hits_ref.fetch_add(1, Ordering::SeqCst);
            })
            .await
            .expect_err("subscribe should fail");
        assert!(matches!(err, HostError::PermissionDenied(_)));
        let late = to_raw(&HotkeyEventParams {
            id: "k-denied".into(),
            event: HotkeyEvent::DoubleCtrl,
        })
        .unwrap();
        events::dispatch(event::HOTKEY_EVENT, Some(late.as_ref()));
        assert_eq!(denied_hits.load(Ordering::SeqCst), 0);

        // 2. Interval timer with early tick delivers early tick AND remains registered for subsequent ticks.
        let ticks = Arc::new(AtomicU64::new(0));
        let ticks_ref = Arc::clone(&ticks);
        let tid = proxy
            .set_interval(Duration::from_millis(100), move |_| {
                ticks_ref.fetch_add(1, Ordering::SeqCst);
            })
            .await
            .unwrap();
        assert_eq!(tid, 900_042);
        assert_eq!(ticks.load(Ordering::SeqCst), 1);
        assert!(events::has_timer(900_042));

        let next_tick = to_raw(&TimerFiredParams { id: 900_042 }).unwrap();
        events::dispatch(event::TIMER_FIRED, Some(next_tick.as_ref()));
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
        proxy.cancel_timer(900_042).await.unwrap();
        assert!(!events::has_timer(900_042));

        // 3. Duration overflow is rejected with HostError::Encode instead of silent truncation.
        let overflow_err = proxy
            .set_timeout(Duration::MAX, |_| {})
            .await
            .expect_err("Duration::MAX must fail Encode rather than truncating");
        assert!(matches!(overflow_err, HostError::Encode(_)));
    }

    #[tokio::test]
    async fn subscribe_with_rollback_cleans_up_on_future_cancellation() {
        use hare_plugin_api::services::hotkey::types::HotkeyEvent;
        use hare_plugin_protocol::messages::HotkeyEventParams;
        use hare_plugin_protocol::methods::event;
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::sync::Notify;

        struct HangingSubscribeTransport {
            entered: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl HostTransport for HangingSubscribeTransport {
            async fn send_request(
                &self,
                method: &str,
                _params: Option<Box<RawValue>>,
                _timeout: Duration,
            ) -> Result<Option<Box<RawValue>>, HostError> {
                match method {
                    host::HOTKEY_SUBSCRIBE => {
                        self.entered.notify_waiters();
                        std::future::pending::<()>().await;
                        unreachable!()
                    }
                    other => Err(HostError::MethodNotFound(other.to_string())),
                }
            }
        }

        struct OkSubscribeTransport;

        #[async_trait::async_trait]
        impl HostTransport for OkSubscribeTransport {
            async fn send_request(
                &self,
                method: &str,
                _params: Option<Box<RawValue>>,
                _timeout: Duration,
            ) -> Result<Option<Box<RawValue>>, HostError> {
                match method {
                    host::HOTKEY_SUBSCRIBE | host::HOTKEY_UNSUBSCRIBE => Ok(None),
                    other => Err(HostError::MethodNotFound(other.to_string())),
                }
            }
        }

        // 1. Fresh subscription cancelled mid-.await must be removed on drop.
        let entered = Arc::new(Notify::new());
        let hanging_proxy = HostProxy::from_transport(Arc::new(HangingSubscribeTransport {
            entered: Arc::clone(&entered),
        }));
        let cancelled_hits = Arc::new(AtomicU64::new(0));
        let cancelled_hits_ref = Arc::clone(&cancelled_hits);
        let entered_wait = entered.notified();

        tokio::select! {
            _ = hanging_proxy.subscribe_hotkey("k-cancel", HotkeyEventFilter::DoubleCtrl, move |_| {
                cancelled_hits_ref.fetch_add(1, Ordering::SeqCst);
            }) => panic!("hanging subscribe must not finish"),
            _ = entered_wait => {}
        }

        let payload = to_raw(&HotkeyEventParams {
            id: "k-cancel".into(),
            event: HotkeyEvent::DoubleCtrl,
        })
        .unwrap();
        events::dispatch(event::HOTKEY_EVENT, Some(payload.as_ref()));
        assert_eq!(
            cancelled_hits.load(Ordering::SeqCst),
            0,
            "cancelled subscribe_hotkey future must roll back local callback on drop"
        );

        // 2. Replacing an existing subscription then cancelling mid-.await must restore the old callback.
        let ok_proxy = HostProxy::from_transport(Arc::new(OkSubscribeTransport));
        let old_hits = Arc::new(AtomicU64::new(0));
        let old_hits_ref = Arc::clone(&old_hits);
        ok_proxy
            .subscribe_hotkey("k-restore", HotkeyEventFilter::DoubleCtrl, move |_| {
                old_hits_ref.fetch_add(1, Ordering::SeqCst);
            })
            .await
            .unwrap();

        let entered2 = Arc::new(Notify::new());
        let hanging_proxy2 = HostProxy::from_transport(Arc::new(HangingSubscribeTransport {
            entered: Arc::clone(&entered2),
        }));
        let new_hits = Arc::new(AtomicU64::new(0));
        let new_hits_ref = Arc::clone(&new_hits);
        let entered_wait2 = entered2.notified();

        tokio::select! {
            _ = hanging_proxy2.subscribe_hotkey("k-restore", HotkeyEventFilter::DoubleCtrl, move |_| {
                new_hits_ref.fetch_add(1, Ordering::SeqCst);
            }) => panic!("hanging subscribe must not finish"),
            _ = entered_wait2 => {}
        }

        let restore_payload = to_raw(&HotkeyEventParams {
            id: "k-restore".into(),
            event: HotkeyEvent::DoubleCtrl,
        })
        .unwrap();
        events::dispatch(event::HOTKEY_EVENT, Some(restore_payload.as_ref()));
        assert_eq!(old_hits.load(Ordering::SeqCst), 1);
        assert_eq!(new_hits.load(Ordering::SeqCst), 0);

        ok_proxy.unsubscribe_hotkey("k-restore").await.unwrap();
    }

    #[cfg(feature = "mock")]
    #[tokio::test]
    async fn mock_host_proxy_allocates_globally_distinct_timer_ids() {
        use hare_plugin_protocol::messages::TimerFiredParams;
        use hare_plugin_protocol::methods::event;

        let mock_a = MockHostProxy::new();
        let mock_b = MockHostProxy::new();
        let proxy_a = mock_a.host_proxy();
        let proxy_b = mock_b.host_proxy();

        let hits_a = Arc::new(AtomicU64::new(0));
        let hits_b = Arc::new(AtomicU64::new(0));
        let hits_a_ref = Arc::clone(&hits_a);
        let hits_b_ref = Arc::clone(&hits_b);

        let id_a = proxy_a
            .set_timeout(Duration::from_millis(50), move |id| {
                hits_a_ref.store(id, Ordering::SeqCst);
            })
            .await
            .expect("proxy_a set_timeout");
        let id_b = proxy_b
            .set_timeout(Duration::from_millis(50), move |id| {
                hits_b_ref.store(id, Ordering::SeqCst);
            })
            .await
            .expect("proxy_b set_timeout");

        assert_ne!(
            id_a, id_b,
            "distinct MockHostProxy instances must not allocate colliding timer IDs"
        );
        assert!(events::has_timer(id_a));
        assert!(events::has_timer(id_b));

        let payload_a = to_raw(&TimerFiredParams { id: id_a }).unwrap();
        assert!(events::dispatch(
            event::TIMER_FIRED,
            Some(payload_a.as_ref())
        ));
        assert_eq!(hits_a.load(Ordering::SeqCst), id_a);
        assert_eq!(hits_b.load(Ordering::SeqCst), 0);
        assert!(!events::has_timer(id_a));
        assert!(events::has_timer(id_b));

        let payload_b = to_raw(&TimerFiredParams { id: id_b }).unwrap();
        assert!(events::dispatch(
            event::TIMER_FIRED,
            Some(payload_b.as_ref())
        ));
        assert_eq!(hits_b.load(Ordering::SeqCst), id_b);
        assert!(!events::has_timer(id_b));
    }
}
