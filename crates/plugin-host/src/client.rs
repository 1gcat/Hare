use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use dashmap::DashMap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, warn};

use hare_plugin_protocol::codec::MAX_FRAME_SIZE;
use hare_plugin_protocol::messages::CancelRequestParams;
use hare_plugin_protocol::methods::{cancel as cancel_methods, plugin as plugin_methods};
use hare_plugin_protocol::{
    JsonRpcError, Message, Notification, ProtocolError, RawValue, Request, RequestId, Response,
    codes, parse_raw, to_raw,
};

use crate::transport::codec;

/// 来自插件子进程的入站 JSON-RPC 请求。
///
/// 使用范围：`JsonRpcClient` 读循环捕获后经通道交给 `process.rs` 分发处理，
/// 应答通过 `JsonRpcClient::respond_ok` / `respond_err` 回写至出站通道。
#[derive(Debug)]
pub struct IncomingRequest {
    /// 插件请求携带的 JSON-RPC ID（支持数字与字符串）。
    pub id: RequestId,
    /// 调用的 `host/*` 方法名。
    pub method: String,
    /// 请求参数原始 JSON 载荷。
    pub params: Option<Box<RawValue>>,
}

/// 在途请求守卫：Future 被取消（drop）或提前错误返回时自动从 `pending` 移除对应条目；
/// 当 `cancel_on_drop` 已武装且尚未 disarm 时，同步触发非阻塞 `$/cancelRequest` 通知。
///
/// 仅限本文件内 `JsonRpcClient::call_inner` 使用。
struct PendingGuard<'a> {
    /// 所属客户端实例（用于移除 `pending` 与发送 `$/cancelRequest`）。
    client: &'a JsonRpcClient,
    /// 本次出站请求分配的唯一数字 ID。
    id: u64,
    /// 收到正常/RPC 错误响应或确认对端已关闭后置为 `true`。
    disarmed: bool,
    /// 是否在未 disarm 的 Drop 时向对端发送 `$/cancelRequest`（仅在请求成功入队后武装）。
    cancel_on_drop: bool,
}

impl<'a> PendingGuard<'a> {
    /// 构造与指定请求 ID 绑定的清理守卫（默认未武装取消通知）。
    fn new(client: &'a JsonRpcClient, id: u64) -> Self {
        Self {
            client,
            id,
            disarmed: false,
            cancel_on_drop: false,
        }
    }

    /// 请求成功入队后武装取消通知（供 `call_cancellable` 在超时或 Future 被 drop 时通知插件中止）。
    fn arm_cancel(&mut self) {
        self.cancel_on_drop = true;
    }

    /// 标记本次请求已完成或无需发送取消通知，Drop 时不再移除或发通知。
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.client.pending.remove(&self.id);
            if self.cancel_on_drop {
                self.client.cancel_request(self.id);
            }
        }
    }
}

/// 与 `JsonRpcClient::pending` 共享的在途请求映射表类型。
type PendingResponseMap =
    DashMap<u64, oneshot::Sender<Result<Option<Box<RawValue>>, JsonRpcError>>>;

/// 清空并立即以 `transport closed` 失败指定在途请求映射表中的所有等待者。
///
/// 参数：`pending` - 在途出站请求映射表。
fn fail_pending_map(pending: &PendingResponseMap) {
    let keys: Vec<u64> = pending.iter().map(|e| *e.key()).collect();
    for key in keys {
        if let Some((_, tx)) = pending.remove(&key) {
            let _ = tx.send(Err(JsonRpcError::new(
                codes::PLUGIN_CRASHED,
                "transport closed",
            )));
        }
    }
}

/// 在入队前序列化出站 JSON-RPC 消息并校验不超过协议单帧上限（`MAX_FRAME_SIZE`）。
///
/// 参数：`msg` - 待发送的 JSON-RPC 消息信封。
/// 返回：校验通过的 JSON 字节；序列化失败返回 `ProtocolError::Serde`，
///       超长返回 `ProtocolError::InvalidFrame`，避免污染出站管道或杀掉健康写循环。
fn serialize_outbound_checked(msg: &Message) -> Result<Vec<u8>, ProtocolError> {
    if tracing::enabled!(tracing::Level::DEBUG) {
        debug!(
            "发送给插件的消息: {:?}",
            hare_plugin_protocol::codec::summarize_message(msg)
        );
    }
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_FRAME_SIZE {
        return Err(ProtocolError::InvalidFrame(format!(
            "outbound JSON-RPC frame too large: {} > {} bytes",
            payload.len(),
            MAX_FRAME_SIZE
        )));
    }
    Ok(payload)
}

/// 读循环退出清理守卫：无论 `read_loop` 因 EOF、帧错误还是 panic 退出，
/// 均置位 `closed`、清空并失败全部在途请求，同时中止 `write_loop`。
///
/// 仅限本文件内 `JsonRpcClient::new` 的读循环任务使用。
struct ReadLoopGuard {
    /// 与 `JsonRpcClient::closed` 共享的传输关闭标志。
    closed: Arc<AtomicBool>,
    /// 与 `JsonRpcClient::pending` 共享的在途请求映射表。
    pending: Arc<PendingResponseMap>,
    /// 写循环任务的中止句柄，确保读端退出时同步释放子进程 stdin。
    write_abort: tokio::task::AbortHandle,
}

impl Drop for ReadLoopGuard {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        fail_pending_map(&self.pending);
        self.write_abort.abort();
    }
}

/// 写循环退出清理守卫：写循环因 I/O 错误或异常退出时置位 `closed` 并失败全部在途请求。
///
/// 仅限本文件内 `JsonRpcClient::new` 的写循环任务使用。
struct WriteLoopGuard {
    /// 与 `JsonRpcClient::closed` 共享的传输关闭标志。
    closed: Arc<AtomicBool>,
    /// 与 `JsonRpcClient::pending` 共享的在途请求映射表。
    pending: Arc<PendingResponseMap>,
}

impl Drop for WriteLoopGuard {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        fail_pending_map(&self.pending);
    }
}

/// 进程级 `CandidateIndex` 同步状态（由 `JsonRpcClient::sync_lock` 串行保护）。
///
/// 仅限 `plugin-host` 内部使用：`version` 单调非递减记录已成功同步的最高候选索引版本，
/// `epoch` 每次完成一次实际推送递增，供并发 `CACHE_VERSION_MISMATCH` 路径去重防止惊群重传。
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SyncedIndexState {
    /// 最近一次完整同步成功的 `CandidateIndex.version`；`None` 表示尚未同步过任何版本。
    pub(crate) version: Option<u64>,
    /// 单调递增的同步代际；每次成功推送 `plugin/sync_candidates` 后加 1。
    pub(crate) epoch: u64,
}

/// 基于 LSP 分帧 stdio 传输的双向 JSON-RPC 2.0 客户端。
#[derive(Debug)]
pub struct JsonRpcClient {
    next_id: AtomicU64,
    pending: Arc<PendingResponseMap>,
    /// 已在入队前完成序列化与长度上限校验的出站 JSON 载荷通道。
    outbound_tx: mpsc::Sender<Vec<u8>>,
    closed: Arc<AtomicBool>,
    /// 进程级 `plugin/shutdown` RPC 异步关停门闩（防止并发调用抢跑跳过在途关停直接关闭传输）。
    shutdown_done: tokio::sync::Mutex<bool>,
    /// 进程级候选索引同步锁与状态（串行分片同步并保证版本单调与惊群去重）。
    sync_lock: tokio::sync::Mutex<SyncedIndexState>,
    /// 无锁可读的同步代际镜像（与 `SyncedIndexState::epoch` 同步更新，用于请求前采样）。
    sync_epoch: AtomicU64,
    /// Handle to the read-loop task.
    _read_handle: tokio::task::JoinHandle<()>,
    /// Handle to the write-loop task.
    _write_handle: tokio::task::JoinHandle<()>,
}

impl Drop for JsonRpcClient {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.fail_all_pending();
        self._read_handle.abort();
        self._write_handle.abort();
    }
}

impl JsonRpcClient {
    /// Creates a new client, spawning background read/write loops.
    ///
    /// - `reader` / `writer`: the stdio handles from the child process.
    /// - `incoming_request_tx`: channel for forwarding plugin→host requests.
    /// - `incoming_notification_tx`: channel for forwarding plugin→host notifications.
    /// - Returns an `Arc<JsonRpcClient>` so it can be shared with host_dispatch.
    pub fn new<R, W>(
        reader: R,
        writer: W,
        incoming_request_tx: mpsc::Sender<IncomingRequest>,
        incoming_notification_tx: mpsc::Sender<(String, Option<Box<RawValue>>)>,
    ) -> Arc<Self>
    where
        R: AsyncBufRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let pending: Arc<PendingResponseMap> = Arc::new(DashMap::new());
        let closed = Arc::new(AtomicBool::new(false));

        // 串行写入：防止多线程并发写入导致 JSON-RPC 帧交错（载荷已在入队前序列化并校验帧长上限）
        let (outbound_tx, outbound_rx) = mpsc::channel::<Vec<u8>>(256);

        // 先启动写循环，以便把 AbortHandle 交给读循环在退出时联动中止写端。
        let closed_w = closed.clone();
        let pending_w = pending.clone();
        let write_handle = tokio::spawn(async move {
            let _guard = WriteLoopGuard {
                closed: closed_w,
                pending: pending_w,
            };
            let mut writer = writer;
            let mut rx = outbound_rx;
            while let Some(payload) = rx.recv().await {
                match codec::write_frame(&mut writer, &payload).await {
                    Ok(()) => {}
                    Err(ProtocolError::InvalidFrame(reason)) => {
                        error!("跳过超限或非法出站帧，保持插件连接存活: {}", reason);
                        continue;
                    }
                    Err(e) => {
                        error!("Failed to write frame: {}", e);
                        break;
                    }
                }
            }
        });

        // Read loop
        let pending_r = pending.clone();
        let closed_r = closed.clone();
        let outbound_r = outbound_tx.clone();
        let write_abort = write_handle.abort_handle();
        let read_handle = tokio::spawn(async move {
            let _guard = ReadLoopGuard {
                closed: closed_r,
                pending: pending_r.clone(),
                write_abort,
            };
            let mut reader = reader;
            loop {
                let frame = match codec::read_frame(&mut reader).await {
                    Ok(f) => f,
                    Err(ProtocolError::TransportClosed) => {
                        debug!("Transport closed (read loop)");
                        break;
                    }
                    Err(e) => {
                        error!("Frame read error: {}", e);
                        break;
                    }
                };

                let msg: Message = match serde_json::from_slice(&frame) {
                    Ok(m) => m,
                    Err(e) => {
                        warn!(
                            "Failed to parse JSON-RPC message ({} bytes): {}",
                            frame.len(),
                            e
                        );
                        continue;
                    }
                };
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(
                        "收到插件消息 ({} bytes): {:?}",
                        frame.len(),
                        hare_plugin_protocol::codec::summarize_message(&msg)
                    );
                }

                match msg {
                    Message::Response(resp) => {
                        if let RequestId::Number(id) = resp.id {
                            if let Some((_, tx)) = pending_r.remove(&id) {
                                let result = if let Some(err) = resp.error {
                                    Err(err)
                                } else {
                                    Ok(resp.result)
                                };
                                let _ = tx.send(result);
                            } else {
                                // 正常不应该走到这
                                debug!("Response for unknown id: {}", id);
                            }
                        } else {
                            debug!("Response for non-numeric unknown id: {}", resp.id);
                        }
                    }
                    Message::Request(req) => {
                        let req_id = req.id.clone();
                        let incoming = IncomingRequest {
                            id: req.id,
                            method: req.method,
                            params: req.params,
                        };
                        match incoming_request_tx.try_send(incoming) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                warn!("host/* 入站队列已满，非阻塞回发 busy 错误: id={}", req_id);
                                send_error_nonblocking(
                                    &outbound_r,
                                    req_id,
                                    JsonRpcError::new(
                                        codes::INTERNAL_ERROR,
                                        "host call queue full",
                                    ),
                                );
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                debug!("Incoming request channel closed");
                            }
                        }
                    }
                    Message::Notification(notif) => {
                        match incoming_notification_tx.try_send((notif.method, notif.params)) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                debug!("Incoming notification channel full, dropping notification");
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                debug!("Incoming notification channel closed");
                            }
                        }
                    }
                }
            }
        });

        Arc::new(Self {
            next_id: AtomicU64::new(1),
            pending,
            outbound_tx,
            closed,
            shutdown_done: tokio::sync::Mutex::new(false),
            sync_lock: tokio::sync::Mutex::new(SyncedIndexState::default()),
            sync_epoch: AtomicU64::new(0),
            _read_handle: read_handle,
            _write_handle: write_handle,
        })
    }

    /// 向插件进程发送一次 `plugin/shutdown` RPC 请求（同进程生命周期内幂等，仅首次真正发送）。
    ///
    /// 参数：`timeout` - 等待首次锁获取及关停 RPC 响应的最大时长（协议约定 1.5s）。
    /// 对并发调用方会阻塞等待首次在途 `plugin/shutdown` 完成（或达到 `timeout`），
    /// 避免并发关停路径在 RPC 完成前提前关闭 stdin 传输；
    /// 对不支持该方法的旧插件（`METHOD_NOT_FOUND`）或已关闭传输静默放行。
    pub async fn shutdown_plugin_once(&self, timeout: Duration) {
        let Ok(mut done) = tokio::time::timeout(timeout, self.shutdown_done.lock()).await else {
            return;
        };
        if *done || self.is_closed() {
            return;
        }
        *done = true;
        match self
            .call::<_, serde_json::Value>(
                plugin_methods::SHUTDOWN,
                serde_json::Value::Null,
                timeout,
            )
            .await
        {
            Ok(_) | Err(ProtocolError::TransportClosed) => {}
            Err(ProtocolError::Rpc { code, .. }) if code == codes::METHOD_NOT_FOUND => {}
            Err(e) => {
                debug!("plugin/shutdown RPC 返回非致命错误，继续关停: {}", e);
            }
        }
    }

    /// 读取当前进程级候选索引同步代际（无锁快速路径，用于热路径 RPC 发起前采样）。
    ///
    /// 使用范围：仅供 `RemoteComponent::call_with_cache_resync` 判断等待期间是否有其他并发任务已补发同步。
    pub(crate) fn sync_epoch(&self) -> u64 {
        self.sync_epoch.load(Ordering::SeqCst)
    }

    /// 发布最新候选索引同步代际（仅在持有 `sync_lock` 并成功完成同步后调用）。
    pub(crate) fn publish_sync_epoch(&self, epoch: u64) {
        self.sync_epoch.store(epoch, Ordering::SeqCst);
    }

    /// 获取进程级候选索引同步锁守卫，串行化 `plugin/sync_candidates` 分片推送并维护单调版本与同步代际。
    ///
    /// 使用范围：仅供 `RemoteComponent` 同步 `CandidateIndex`，避免同一插件进程内多个组件并发重复同步或交错分片。
    pub(crate) async fn lock_synced_index(&self) -> tokio::sync::MutexGuard<'_, SyncedIndexState> {
        self.sync_lock.lock().await
    }

    /// 清空并立即以 `transport closed` 失败全部在途出站请求。
    pub(crate) fn fail_all_pending(&self) {
        fail_pending_map(&self.pending);
    }

    /// 关闭传输：标记已关闭、失败全部在途请求并中止写循环，释放子进程 stdin 句柄（EOF 是 SDK 进程的退出信号）。
    /// 由 shutdown 调用，此后不再发送任何消息。
    pub fn close_transport(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.fail_all_pending();
        self._write_handle.abort();
    }

    /// 关闭传输并强制中止读/写循环与失败全部在途请求。
    ///
    /// 供 `PluginProcess::shutdown`（watchdog 完成后）与 `cleanup_failed_spawn` 调用，
    /// 防止孙进程继承 stdout 导致 `read_loop` 与入站分发器泄漏。
    pub fn close_and_abort(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.fail_all_pending();
        self._write_handle.abort();
        self._read_handle.abort();
    }

    /// 返回传输层是否已关闭（读/写循环退出或已调用 `close_transport`）。
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// 返回当前仍在途等待响应的请求数量。
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// 向插件进程发送 `$/cancelRequest` 单向通知（非阻塞尽力投递）。
    ///
    /// 参数：`id` - 待取消的宿主出站请求 ID。
    /// 当传输已关闭或出站队列已满时仅记录 debug 日志并丢弃，不阻塞调用方（可在 `Drop` 中安全调用）。
    pub fn cancel_request(&self, id: u64) {
        if self.is_closed() {
            return;
        }
        let notif = match Notification::with_params(
            cancel_methods::CANCEL_REQUEST,
            &CancelRequestParams {
                id: RequestId::Number(id),
            },
        ) {
            Ok(n) => n,
            Err(e) => {
                warn!("序列化 CancelRequestParams 失败: {}", e);
                return;
            }
        };
        let payload = match serialize_outbound_checked(&Message::Notification(notif)) {
            Ok(p) => p,
            Err(e) => {
                warn!("编码 $/cancelRequest(id={}) 失败: {}", id, e);
                return;
            }
        };
        if let Err(e) = self.outbound_tx.try_send(payload) {
            debug!("发送 $/cancelRequest(id={}) 失败，忽略: {}", id, e);
        }
    }

    /// 发送 JSON-RPC 请求并在单次调用总超时 `timeout` 内等待响应。
    ///
    /// 参数：`method` - 插件方法名；`params` - 可序列化参数；`timeout` - 涵盖出站入队与响应等待的共享期限。
    /// 返回：反序列化后的响应结果 `R`。
    /// 错误：传输已关闭返回 `TransportClosed`，超时返回 `Timeout`，超长帧返回 `InvalidFrame`，
    ///       对端返回错误码返回 `Rpc`，序列化/反序列化失败返回 `Serde`。
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
        timeout: Duration,
    ) -> Result<R, ProtocolError> {
        self.call_inner(method, params, timeout, false).await
    }

    /// 发送可取消的 JSON-RPC 请求：若调用超时或 Future 被提前 drop，自动向插件发送 `$/cancelRequest`。
    ///
    /// 参数：`method` - 插件方法名；`params` - 可序列化参数；`timeout` - 涵盖出站入队与响应等待的共享期限。
    /// 返回：反序列化后的响应结果 `R`。
    /// 错误：同 [`Self::call`]。
    pub async fn call_cancellable<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
        timeout: Duration,
    ) -> Result<R, ProtocolError> {
        self.call_inner(method, params, timeout, true).await
    }

    /// 共享出站请求实现：先完成序列化与帧长校验再登记 `pending`，根据 `cancellable` 决定是否在超时/Future 取消时自动发送 `$/cancelRequest`。
    async fn call_inner<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
        timeout: Duration,
        cancellable: bool,
    ) -> Result<R, ProtocolError> {
        if self.is_closed() {
            return Err(ProtocolError::TransportClosed);
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let raw_params = to_raw(&params)?;
        let request = Request::new(id, method, Some(raw_params));
        let payload = serialize_outbound_checked(&Message::Request(request))?;

        let (tx, rx) = oneshot::channel();
        let mut guard = PendingGuard::new(self, id);
        self.pending.insert(id, tx);

        // 防止 insert 与 read_loop 退出清理之间的竞态窗口导致条目滞留。
        if self.is_closed() {
            return Err(ProtocolError::TransportClosed);
        }

        // 发送入队与响应等待共享同一个 deadline，背压场景下严格遵守调用方超时。
        match tokio::time::timeout_at(deadline, self.outbound_tx.send(payload)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(ProtocolError::TransportClosed),
            Err(_) => return Err(ProtocolError::Timeout),
        }

        // 仅在请求确实入队后武装 $/cancelRequest，避免未发出请求时误发取消通知。
        if cancellable {
            guard.arm_cancel();
        }

        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(Ok(raw))) => {
                guard.disarm();
                let result: R = parse_raw(raw.as_deref())?;
                Ok(result)
            }
            Ok(Ok(Err(err))) => {
                guard.disarm();
                Err(ProtocolError::Rpc {
                    code: err.code,
                    message: err.message,
                })
            }
            Ok(Err(_)) => {
                // read_loop 已退出，无需再发 $/cancelRequest；直接移除条目即可。
                self.pending.remove(&id);
                guard.disarm();
                Err(ProtocolError::TransportClosed)
            }
            Err(_) => Err(ProtocolError::Timeout),
        }
    }

    /// 向出站通道投递已完成序列化与帧长校验的单向消息，带 5s 发送超时与关闭快速失败。
    ///
    /// 参数：`payload` - 校验通过的 JSON 载荷字节。
    /// 错误：传输已关闭或 5s 内无法入队返回 `ProtocolError::TransportClosed`。
    async fn send_outbound_bytes(&self, payload: Vec<u8>) -> Result<(), ProtocolError> {
        if self.is_closed() {
            return Err(ProtocolError::TransportClosed);
        }
        tokio::time::timeout(Duration::from_secs(5), self.outbound_tx.send(payload))
            .await
            .map_err(|_| ProtocolError::TransportClosed)?
            .map_err(|_| ProtocolError::TransportClosed)?;
        Ok(())
    }

    /// Send a notification (fire-and-forget, no response expected).
    pub async fn notify<P: Serialize>(&self, method: &str, params: P) -> Result<(), ProtocolError> {
        let notif = Notification::with_params(method, &params)?;
        let payload = serialize_outbound_checked(&Message::Notification(notif))?;
        self.send_outbound_bytes(payload).await
    }

    /// 可靠发送通知（用于模型流式分片等不可静默丢失的推送）：
    /// 先校验帧长上限，再随 `outbound_tx` 自然背压直至出站可用或传输真实关闭。
    pub async fn notify_reliable<P: Serialize>(
        &self,
        method: &str,
        params: P,
    ) -> Result<(), ProtocolError> {
        if self.is_closed() {
            return Err(ProtocolError::TransportClosed);
        }
        let notif = Notification::with_params(method, &params)?;
        let payload = serialize_outbound_checked(&Message::Notification(notif))?;
        self.outbound_tx
            .send(payload)
            .await
            .map_err(|_| ProtocolError::TransportClosed)?;
        Ok(())
    }

    /// 向插件侧已收到的请求回发成功响应（直接携带原始 JSON，避免双重 DOM）。
    /// 若序列化后超过 `MAX_FRAME_SIZE`，自动改发紧凑 `INTERNAL_ERROR` 响应，防止插件端挂起或打断写循环。
    pub async fn respond_ok(
        &self,
        id: impl Into<RequestId>,
        result: Option<Box<RawValue>>,
    ) -> Result<(), ProtocolError> {
        let id = id.into();
        let response = Response::ok(id.clone(), result);
        let payload = match serialize_outbound_checked(&Message::Response(response)) {
            Ok(bytes) => bytes,
            Err(ProtocolError::InvalidFrame(reason)) => {
                warn!(
                    id = %id,
                    reason = %reason,
                    "host/* 响应超过单帧上限，改发紧凑 INTERNAL_ERROR 响应以保护连接"
                );
                let fallback = Response::err(
                    id,
                    JsonRpcError::new(
                        codes::INTERNAL_ERROR,
                        format!("host response exceeds max frame size: {reason}"),
                    ),
                );
                serialize_outbound_checked(&Message::Response(fallback))?
            }
            Err(e) => return Err(e),
        };
        self.send_outbound_bytes(payload).await
    }

    /// 向插件侧已收到的请求回发错误响应（超长错误信息自动回退紧凑摘要）。
    pub async fn respond_err(
        &self,
        id: impl Into<RequestId>,
        error: JsonRpcError,
    ) -> Result<(), ProtocolError> {
        let id = id.into();
        let code = error.code;
        let response = Response::err(id.clone(), error);
        let payload = match serialize_outbound_checked(&Message::Response(response)) {
            Ok(bytes) => bytes,
            Err(ProtocolError::InvalidFrame(reason)) => {
                warn!(
                    id = %id,
                    reason = %reason,
                    "错误响应超过单帧上限，改发紧凑错误摘要"
                );
                let fallback = Response::err(
                    id,
                    JsonRpcError::new(code, "error response exceeds max frame size"),
                );
                serialize_outbound_checked(&Message::Response(fallback))?
            }
            Err(e) => return Err(e),
        };
        self.send_outbound_bytes(payload).await
    }
}

/// 非阻塞回发 JSON-RPC 错误响应（用于入站队列饱和时立即拒绝而不阻塞读循环，也不派生无界等待任务）。
fn send_error_nonblocking(outbound_tx: &mpsc::Sender<Vec<u8>>, id: RequestId, error: JsonRpcError) {
    let err_msg = Message::Response(Response::err(id.clone(), error));
    let Ok(payload) = serialize_outbound_checked(&err_msg) else {
        warn!("序列化 host call queue full 错误响应失败: id={}", id);
        return;
    };
    match outbound_tx.try_send(payload) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!(
                "出站通道已满，丢弃 host call queue full 错误响应: id={}",
                id
            );
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            debug!(
                "Outbound channel closed while replying host call queue full: id={}",
                id
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::io::BufReader;

    /// 出站背压（对端停读导致写通道满）下，call() 必须严格遵守调用方 deadline 并在退出前清理 pending。
    #[tokio::test]
    async fn call_respects_caller_deadline_under_outbound_backpressure() {
        // 构造 1 字节小 duplex 管道且不读取对端（保持读端存活制造纯背压）
        let (h2p_w, _p_rx) = tokio::io::duplex(1);
        let (_p_tx, h2p_r) = tokio::io::duplex(64);
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (notif_tx, _notif_rx) = mpsc::channel(8);
        let client = JsonRpcClient::new(BufReader::new(h2p_r), h2p_w, req_tx, notif_tx);

        // 填满 write_loop（阻塞在 1 字节管道）及 outbound_tx（256 槽）
        for _ in 0..300 {
            if tokio::time::timeout(
                Duration::from_millis(10),
                client.notify("ping", serde_json::Value::Null),
            )
            .await
            .is_err()
            {
                break;
            }
        }

        let start = Instant::now();
        let res = client
            .call::<_, serde_json::Value>(
                "plugin/query",
                serde_json::Value::Null,
                Duration::from_millis(40),
            )
            .await;
        let elapsed = start.elapsed();

        assert!(
            matches!(res, Err(ProtocolError::Timeout)),
            "背压超时应返回 ProtocolError::Timeout，实际: {:?}",
            res
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "背压下耗时 {:?} 超过 200ms 预算",
            elapsed
        );
        assert_eq!(client.pending_len(), 0, "超时后 pending 必须清空");
    }

    /// Future 被 select! 取消（drop）时，PendingGuard 必须自动清理 pending 条目。
    #[tokio::test]
    async fn dropped_call_future_cleans_pending_map_via_guard() {
        let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
        let (_p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (notif_tx, _notif_rx) = mpsc::channel(8);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        let (seen_tx, seen_rx) = oneshot::channel();
        tokio::spawn(async move {
            let mut plugin_rx = BufReader::new(h2p_r);
            let _ = codec::read_frame(&mut plugin_rx).await.unwrap();
            let _ = seen_tx.send(());
            // 保持连接不关闭但不回复，模拟在途请求
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        tokio::select! {
            _ = client.call::<_, serde_json::Value>(
                "plugin/query",
                serde_json::Value::Null,
                Duration::from_secs(10),
            ) => {
                panic!("请求不应在无人回复时提前完成");
            }
            _ = seen_rx => {}
        }

        assert_eq!(
            client.pending_len(),
            0,
            "Future 被取消后 PendingGuard 必须立即清理 pending"
        );
    }

    /// 读循环因 EOF 退出时，必须置位 is_closed、清空并失败在途请求，同时中止写循环以释放写端。
    #[tokio::test]
    async fn read_loop_exit_marks_closed_fails_pending_and_aborts_write_loop() {
        let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
        let (p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (notif_tx, _notif_rx) = mpsc::channel(8);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        assert!(!client.is_closed());

        let (seen_tx, seen_rx) = oneshot::channel();
        let peer_reader_task = tokio::spawn(async move {
            let mut plugin_rx = BufReader::new(h2p_r);
            // 先读到调用发出的请求帧
            let _ = codec::read_frame(&mut plugin_rx).await.unwrap();
            let _ = seen_tx.send(());
            // 读循环退出后应中止 write_loop 并释放 h2p_w，此处应快速观察到 TransportClosed
            codec::read_frame(&mut plugin_rx).await
        });

        let client_call = client.clone();
        let call_task = tokio::spawn(async move {
            client_call
                .call::<_, serde_json::Value>(
                    "plugin/query",
                    serde_json::Value::Null,
                    Duration::from_secs(10),
                )
                .await
        });

        seen_rx.await.unwrap();
        // 关闭插件写端，触发 read_loop EOF 退出
        drop(p2h_w);

        let call_res = tokio::time::timeout(Duration::from_secs(1), call_task)
            .await
            .expect("在途请求应在 read_loop 退出后立即失败而非等待 10s 超时")
            .unwrap();
        assert!(call_res.is_err(), "传输关闭后在途 call 必须返回 Err");
        assert!(
            client.is_closed(),
            "read_loop 退出后 is_closed() 必须为 true"
        );
        assert_eq!(client.pending_len(), 0, "read_loop 退出后 pending 必须清空");

        let peer_eof = tokio::time::timeout(Duration::from_secs(1), peer_reader_task)
            .await
            .expect("write_loop 应被中止并关闭写端")
            .unwrap();
        assert!(
            matches!(peer_eof, Err(ProtocolError::TransportClosed)),
            "写端释放后对端应收到 TransportClosed，实际: {:?}",
            peer_eof
        );

        // 传输已关闭后的后续 call 应立即返回 TransportClosed
        let closed_call = client
            .call::<_, serde_json::Value>(
                "plugin/query",
                serde_json::Value::Null,
                Duration::from_secs(10),
            )
            .await;
        assert!(matches!(closed_call, Err(ProtocolError::TransportClosed)));
    }

    /// cancel_request 发送 $/cancelRequest 通知且在队列满或已关闭时不阻塞。
    #[tokio::test]
    async fn cancel_request_emits_cancel_notification() {
        let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
        let (_p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (notif_tx, _notif_rx) = mpsc::channel(8);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        client.cancel_request(42);

        let mut plugin_rx = BufReader::new(h2p_r);
        let frame = codec::read_frame(&mut plugin_rx)
            .await
            .expect("应写出 $/cancelRequest 帧");
        let msg: Message = serde_json::from_slice(&frame).expect("合法 JSON-RPC 消息");
        match msg {
            Message::Notification(n) => {
                assert_eq!(n.method, cancel_methods::CANCEL_REQUEST);
                let val: serde_json::Value = parse_raw(n.params.as_deref()).unwrap();
                assert_eq!(val, serde_json::json!({ "id": 42 }));
            }
            other => panic!("期望 Notification，实际: {:?}", other),
        }

        client.close_transport();
        assert!(client.is_closed());
        // 关闭后调用不得 panic 或阻塞
        client.cancel_request(43);
    }

    /// 入站请求通道满时，read_loop 必须使用 try_send 立即异步回发 host call queue full，
    /// 且不得阻塞后续帧读取。
    #[tokio::test]
    async fn read_loop_try_send_replies_queue_full_without_blocking() {
        use tokio::io::AsyncWriteExt;

        let (h2p_w, h2p_r) = tokio::io::duplex(32 * 1024);
        let (mut p2h_w, p2h_r) = tokio::io::duplex(32 * 1024);
        // 故意使用容量 1 的通道且不消费 req_rx，制造入站队列立即溢满
        let (req_tx, _req_rx) = mpsc::channel(1);
        let (notif_tx, _notif_rx) = mpsc::channel(1);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        for id in 1..=3u64 {
            let payload = serde_json::to_vec(&Message::Request(
                Request::with_params(id, "host/log", &serde_json::json!({})).unwrap(),
            ))
            .unwrap();
            let frame = hare_plugin_protocol::codec::encode_frame(&payload);
            p2h_w.write_all(&frame).await.unwrap();
        }
        p2h_w.flush().await.unwrap();

        let mut plugin_rx = BufReader::new(h2p_r);
        let mut rejected_ids = Vec::new();
        for _ in 0..2 {
            let frame = tokio::time::timeout(
                Duration::from_millis(300),
                codec::read_frame(&mut plugin_rx),
            )
            .await
            .expect("队列满时必须在 300ms 内回发 busy 错误")
            .unwrap();
            match serde_json::from_slice::<Message>(&frame).unwrap() {
                Message::Response(resp) => {
                    let err = resp.error.expect("溢满请求必须回错");
                    assert_eq!(err.code, codes::INTERNAL_ERROR);
                    assert_eq!(err.message, "host call queue full");
                    rejected_ids.push(resp.id);
                }
                other => panic!("期望 Response，实际: {:?}", other),
            }
        }
        assert_eq!(
            rejected_ids,
            vec![RequestId::Number(2), RequestId::Number(3)]
        );
        assert!(!client.is_closed());
    }

    /// 入站请求通道与出站通道同时饱和时，read_loop 必须记录告警并丢弃 busy 响应，
    /// 不阻塞后续帧读取也不派生等待 outbound_tx 的无界后台任务。
    #[tokio::test]
    async fn read_loop_drops_busy_response_without_spawning_when_outbound_full() {
        use tokio::io::AsyncWriteExt;

        let (h2p_w, h2p_r) = tokio::io::duplex(1);
        let (mut p2h_w, p2h_r) = tokio::io::duplex(256 * 1024);
        let (req_tx, mut req_rx) = mpsc::channel(1);
        let (notif_tx, mut notif_rx) = mpsc::channel(1);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        // 先投递 1 条 ping 让 write_loop 取出并阻塞在 1 字节写管道，再填满全部 256 个出站槽位
        let ping =
            || serde_json::to_vec(&Message::Notification(Notification::new("ping", None))).unwrap();
        client.outbound_tx.try_send(ping()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if client.outbound_tx.capacity() == 256 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("write_loop 应在 1s 内取出首条消息并阻塞在满写管道");
        let mut ping_count = 1usize;
        while client.outbound_tx.try_send(ping()).is_ok() {
            ping_count += 1;
        }
        assert_eq!(ping_count, 257);
        assert_eq!(client.outbound_tx.capacity(), 0);

        // 连续写入 500 条 host/log 请求（第 1 条占满 req_tx，其余 499 条触发双重饱和）与 1 条哨兵通知
        let mut batch = Vec::new();
        for id in 1..=500u64 {
            let payload = serde_json::to_vec(&Message::Request(
                Request::with_params(id, "host/log", &serde_json::json!({})).unwrap(),
            ))
            .unwrap();
            batch.extend_from_slice(&hare_plugin_protocol::codec::encode_frame(&payload));
        }
        let sentinel = serde_json::to_vec(&Message::Notification(Notification::new(
            "sentinel/after_flood",
            None,
        )))
        .unwrap();
        batch.extend_from_slice(&hare_plugin_protocol::codec::encode_frame(&sentinel));
        tokio::time::timeout(Duration::from_secs(2), async {
            p2h_w.write_all(&batch).await.unwrap();
            p2h_w.flush().await.unwrap();
        })
        .await
        .expect("写入突发测试帧不应超时");

        // 哨兵通知到达证明 read_loop 已非阻塞消费完 500 条请求
        let (method, _) = tokio::time::timeout(Duration::from_secs(2), notif_rx.recv())
            .await
            .expect("双重饱和下 read_loop 必须在 2s 内处理完所有入站请求并投递哨兵通知")
            .expect("notif_rx 不应关闭");
        assert_eq!(method, "sentinel/after_flood");

        let first_req = req_rx.try_recv().expect("首条请求应成功入队");
        assert_eq!(first_req.id, RequestId::Number(1));
        assert!(req_rx.try_recv().is_err(), "后续溢满请求不应滞留或阻塞");

        // 放行并排空出站管道，确认无任何后台任务在通道释放后补发 busy Response
        let mut plugin_rx = BufReader::new(h2p_r);
        for _ in 0..ping_count {
            let frame =
                tokio::time::timeout(Duration::from_secs(1), codec::read_frame(&mut plugin_rx))
                    .await
                    .expect("排空预填充出站帧不应超时")
                    .unwrap();
            match serde_json::from_slice::<Message>(&frame).unwrap() {
                Message::Notification(n) => assert_eq!(n.method, "ping"),
                other => panic!("双重饱和丢弃响应后不应出现其他出站消息，实际: {:?}", other),
            }
        }

        let extra = tokio::time::timeout(
            Duration::from_millis(100),
            codec::read_frame(&mut plugin_rx),
        )
        .await;
        assert!(
            extra.is_err(),
            "出站队列清空后不应再收到后台任务补发的 busy 错误响应"
        );
        assert_eq!(client.outbound_tx.capacity(), 256);
        assert!(!client.is_closed());
    }

    #[tokio::test]
    async fn shutdown_plugin_once_sends_single_shutdown_rpc_idempotently() {
        use tokio::io::AsyncWriteExt;

        let (p2h_w, p2h_r) = tokio::io::duplex(4096);
        let (h2p_w, h2p_r) = tokio::io::duplex(4096);
        let (req_tx, _req_rx) = mpsc::channel::<IncomingRequest>(4);
        let (notif_tx, _notif_rx) = mpsc::channel::<(String, Option<Box<RawValue>>)>(4);

        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        // 模拟插件侧只响应一次 plugin/shutdown
        let plugin_task = tokio::spawn(async move {
            let mut plugin_rx = BufReader::new(h2p_r);
            let mut plugin_tx = p2h_w;
            let frame =
                tokio::time::timeout(Duration::from_secs(2), codec::read_frame(&mut plugin_rx))
                    .await
                    .expect("should receive plugin/shutdown")
                    .expect("frame ok");
            let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::SHUTDOWN);
                    r
                }
                other => panic!("expected Request, got {other:?}"),
            };
            let resp = serde_json::to_vec(&Response::ok(req.id, None)).unwrap();
            plugin_tx
                .write_all(&hare_plugin_protocol::codec::encode_frame(&resp))
                .await
                .unwrap();
            plugin_tx.flush().await.unwrap();

            // 确认二次调用不再发送重复的 plugin/shutdown
            let extra =
                tokio::time::timeout(Duration::from_millis(80), codec::read_frame(&mut plugin_rx))
                    .await;
            assert!(
                extra.is_err(),
                "shutdown_plugin_once 幂等，不得发送第二次 RPC"
            );
        });

        client.shutdown_plugin_once(Duration::from_secs(1)).await;
        client.shutdown_plugin_once(Duration::from_secs(1)).await;

        plugin_task.await.expect("plugin task succeeds");
        client.close_transport();
    }

    #[tokio::test]
    async fn concurrent_shutdown_plugin_once_waits_for_single_inflight_rpc_before_returning() {
        use tokio::io::AsyncWriteExt;

        let (p2h_w, p2h_r) = tokio::io::duplex(4096);
        let (h2p_w, h2p_r) = tokio::io::duplex(4096);
        let (req_tx, _req_rx) = mpsc::channel::<IncomingRequest>(4);
        let (notif_tx, _notif_rx) = mpsc::channel::<(String, Option<Box<RawValue>>)>(4);

        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);
        let (received_tx, received_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let rpc_count = Arc::new(AtomicU64::new(0));

        let count_c = Arc::clone(&rpc_count);
        let plugin_task = tokio::spawn(async move {
            let mut plugin_rx = BufReader::new(h2p_r);
            let mut plugin_tx = p2h_w;
            let frame =
                tokio::time::timeout(Duration::from_secs(2), codec::read_frame(&mut plugin_rx))
                    .await
                    .expect("should receive plugin/shutdown")
                    .expect("frame ok");
            let req = match serde_json::from_slice::<Message>(&frame).unwrap() {
                Message::Request(r) => {
                    assert_eq!(r.method, plugin_methods::SHUTDOWN);
                    count_c.fetch_add(1, Ordering::SeqCst);
                    r
                }
                other => panic!("expected Request, got {other:?}"),
            };
            let _ = received_tx.send(());
            let _ = release_rx.await;

            let resp = serde_json::to_vec(&Response::ok(req.id, None)).unwrap();
            plugin_tx
                .write_all(&hare_plugin_protocol::codec::encode_frame(&resp))
                .await
                .unwrap();
            plugin_tx.flush().await.unwrap();

            let extra =
                tokio::time::timeout(Duration::from_millis(80), codec::read_frame(&mut plugin_rx))
                    .await;
            assert!(
                extra.is_err(),
                "并发调用 shutdown_plugin_once 不得发送第二次 RPC"
            );
        });

        let c1 = Arc::clone(&client);
        let t1 = tokio::spawn(async move {
            c1.shutdown_plugin_once(Duration::from_secs(2)).await;
        });

        // 等首次 plugin/shutdown RPC 真正抵达插件侧并处于在途挂起态后再发起第二个并发调用
        tokio::time::timeout(Duration::from_secs(2), received_rx)
            .await
            .expect("first shutdown RPC received")
            .unwrap();

        let c2 = Arc::clone(&client);
        let mut t2 = tokio::spawn(async move {
            c2.shutdown_plugin_once(Duration::from_secs(2)).await;
        });

        // 在插件未应答 plugin/shutdown 前，第二个并发调用方必须持续等待而不能提前返回触发 EOF
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut t2)
                .await
                .is_err(),
            "第二个并发 shutdown_plugin_once 不得在首次 RPC 完成前提前返回"
        );

        let _ = release_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), t1)
            .await
            .expect("t1 completes")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), t2)
            .await
            .expect("t2 completes after RPC resolves")
            .unwrap();
        assert_eq!(rpc_count.load(Ordering::SeqCst), 1);

        plugin_task.await.expect("plugin task succeeds");
        client.close_transport();
    }

    /// 可靠通知在出站队列短暂背压后恢复读取时不得丢帧，传输真正关闭时必须立即返回 `TransportClosed`。
    #[tokio::test]
    async fn notify_reliable_preserves_order_under_backpressure_and_errors_on_close() {
        use tokio::io::BufReader;

        let (host_to_plugin_w, host_to_plugin_r) = tokio::io::duplex(256);
        let (_plugin_to_host_w, plugin_to_host_r) = tokio::io::duplex(256);

        let (in_req_tx, _in_req_rx) = mpsc::channel(8);
        let (in_notif_tx, _in_notif_rx) = mpsc::channel(8);

        let client = JsonRpcClient::new(
            BufReader::new(plugin_to_host_r),
            host_to_plugin_w,
            in_req_tx,
            in_notif_tx,
        );

        let mut plugin_rx = BufReader::new(host_to_plugin_r);
        let client_sender = Arc::clone(&client);
        let total: usize = 280;
        let send_task = tokio::spawn(async move {
            for seq in 0..total {
                client_sender
                    .notify_reliable(
                        "plugin/model.stream_chunk",
                        serde_json::json!({ "seq": seq }),
                    )
                    .await
                    .expect("notify_reliable should apply backpressure instead of failing");
            }
        });

        // 故意延迟消费以制造 duplex + outbound_tx 背压
        tokio::time::sleep(Duration::from_millis(60)).await;
        for expected in 0..total {
            let frame =
                tokio::time::timeout(Duration::from_secs(3), codec::read_frame(&mut plugin_rx))
                    .await
                    .expect("should read reliable frame")
                    .expect("frame ok");
            match serde_json::from_slice::<Message>(&frame).unwrap() {
                Message::Notification(n) => {
                    assert_eq!(n.method, "plugin/model.stream_chunk");
                    let v: serde_json::Value =
                        serde_json::from_str(n.params.unwrap().get()).unwrap();
                    assert_eq!(v["seq"].as_u64(), Some(expected as u64));
                }
                other => panic!("expected Notification, got {other:?}"),
            }
        }
        send_task.await.expect("send task succeeds");

        // 关闭传输后 notify_reliable 必须立即返回 TransportClosed
        client.close_transport();
        let err = client
            .notify_reliable(
                "plugin/model.stream_chunk",
                serde_json::json!({ "seq": 999 }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ProtocolError::TransportClosed));
    }

    /// 超限出站请求/通知必须在入队前即返回 `InvalidFrame`（不留 `pending` 且不杀 `write_loop`）；
    /// 超限 `respond_ok` 必须改发紧凑 `INTERNAL_ERROR` 并保持连接存活。
    #[tokio::test]
    async fn oversized_outbound_messages_fail_cleanly_without_breaking_transport() {
        let (h2p_w, h2p_r) = tokio::io::duplex(64 * 1024);
        let (_p2h_w, p2h_r) = tokio::io::duplex(64 * 1024);
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (notif_tx, _notif_rx) = mpsc::channel(8);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        let huge_str = "x".repeat(MAX_FRAME_SIZE + 128);

        // 1. call() 超限：入队前立即报错，不占 pending，不关闭连接
        let call_err = client
            .call::<_, serde_json::Value>("plugin/huge", &huge_str, Duration::from_secs(2))
            .await
            .expect_err("超限 call 应立即失败");
        assert!(matches!(call_err, ProtocolError::InvalidFrame(_)));
        assert_eq!(client.pending_len(), 0);
        assert!(!client.is_closed());

        // 2. notify_reliable() 超限：入队前立即报错，不关闭连接
        let notif_err = client
            .notify_reliable("plugin/huge_notif", &huge_str)
            .await
            .expect_err("超限 notify_reliable 应立即失败");
        assert!(matches!(notif_err, ProtocolError::InvalidFrame(_)));
        assert!(!client.is_closed());

        // 3. respond_ok() 超限：自动降级为紧凑 INTERNAL_ERROR 响应，且后续正常通知仍可达
        let huge_raw = to_raw(&huge_str).unwrap();
        client
            .respond_ok(77u64, Some(huge_raw))
            .await
            .expect("超限 respond_ok 应回退发送紧凑错误响应");
        client
            .notify("plugin/still_alive", serde_json::json!({ "ok": true }))
            .await
            .expect("超限消息后连接必须保持存活");

        let mut plugin_rx = BufReader::new(h2p_r);
        let resp_frame =
            tokio::time::timeout(Duration::from_secs(2), codec::read_frame(&mut plugin_rx))
                .await
                .expect("应收到降级后的错误响应")
                .unwrap();
        match serde_json::from_slice::<Message>(&resp_frame).unwrap() {
            Message::Response(resp) => {
                assert_eq!(resp.id, RequestId::Number(77));
                let err = resp.error.expect("超限 respond_ok 应降级为错误响应");
                assert_eq!(err.code, codes::INTERNAL_ERROR);
            }
            other => panic!("期望 Response，实际: {other:?}"),
        }

        let alive_frame =
            tokio::time::timeout(Duration::from_secs(2), codec::read_frame(&mut plugin_rx))
                .await
                .expect("后续正常消息必须继续正常发送")
                .unwrap();
        match serde_json::from_slice::<Message>(&alive_frame).unwrap() {
            Message::Notification(n) => assert_eq!(n.method, "plugin/still_alive"),
            other => panic!("期望 Notification，实际: {other:?}"),
        }
        assert!(!client.is_closed());
    }

    /// `close_and_abort` 必须在对端仍保持 stdout 打开时立即失败所有在途请求并中止读/写循环。
    #[tokio::test]
    async fn close_and_abort_fails_pending_and_aborts_loops_even_if_stdout_held_open() {
        let (h2p_w, h2p_r) = tokio::io::duplex(16 * 1024);
        // 故意持有 _p2h_w 模拟孙进程继承 stdout 导致永不 EOF
        let (_p2h_w, p2h_r) = tokio::io::duplex(16 * 1024);
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (notif_tx, _notif_rx) = mpsc::channel(8);
        let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

        let (seen_tx, seen_rx) = oneshot::channel();
        tokio::spawn(async move {
            let mut plugin_rx = BufReader::new(h2p_r);
            let _ = codec::read_frame(&mut plugin_rx).await;
            let _ = seen_tx.send(());
        });

        let c_call = Arc::clone(&client);
        let call_task = tokio::spawn(async move {
            c_call
                .call::<_, serde_json::Value>(
                    "plugin/slow",
                    serde_json::Value::Null,
                    Duration::from_secs(30),
                )
                .await
        });

        seen_rx.await.unwrap();
        client.close_and_abort();

        let res = tokio::time::timeout(Duration::from_secs(1), call_task)
            .await
            .expect("close_and_abort 后在途请求必须立即返回而非等待 30s")
            .unwrap();
        assert!(res.is_err());
        assert!(client.is_closed());
        assert_eq!(client.pending_len(), 0);
    }
}
