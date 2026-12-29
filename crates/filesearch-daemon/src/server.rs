// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 加固版命名管道查询服务端（v1 二进制帧协议、3 秒单卷预算、连接级取消抢占与 60 秒重扫限流）。
//!
//! 本模块使用独立 Tokio 多线程运行时监听 `\\.\pipe\hare-fs-v1`（测试可自定义管道名），
//! 使用 [`filesearch_winfs::create_hardened_pipe_sd`] 限制管道访问权限，并将耗时查询卸载到
//! 阻塞线程池执行，确保异步读写循环可实时响应客户端 [`CancelReq`] 与新查询抢占。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use filesearch_core::filetime::FILETIME_UNIX_EPOCH;
use filesearch_core::proto::{
    ClientMessage, ErrorResp, FrameDecoder, HandshakeResp, PROTOCOL_VERSION, ProtoError,
    ProtoErrorCode, QueryReq, QueryResp, RescanReq, RescanResp, SearchHit, ServerMessage, SortMode,
    StatusResp, VolumeStatusSummary, decode_client_payload, encode_server_frame,
    validate_handshake,
};
use filesearch_core::query::{DateOrder, LocalClock, parse_query_at};
use filesearch_core::ranking::{sort_merged_explicit_hits_with_keys, sort_merged_relevance_hits};
use filesearch_core::types::SortSpec;
use filesearch_core::{QueryExecError, QuerySpec};
use filesearch_winfs::{PIPE_NAME, PipeSecurity, TimeZone, create_hardened_pipe_sd};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};

use crate::volume_state::{VolumeRegistry, VolumeSet};

/// 同时服务的命名管道连接上限，防止本地恶意客户端耗尽任务与缓冲区。
const MAX_CONNECTIONS: usize = 64;
/// 空闲连接读超时，避免已连接但长期静默的客户端占用连接槽位。
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// 管道写操作超时，防止对端停止读取导致服务端句柄长期挂起。
const WRITE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// `connect()` 意外失败后的短暂退避间隔，防止错误紧循环打满 CPU。
const CONNECT_RETRY_PAUSE: Duration = Duration::from_millis(10);
/// 管道监听实例重建失败后的退避下限（50 ms）。
const RECREATE_BACKOFF_MIN: Duration = Duration::from_millis(50);
/// 管道监听实例重建失败后的退避上限（1 s）。
const RECREATE_BACKOFF_MAX: Duration = Duration::from_secs(1);
/// 连接异常与限流拒绝日志的节流周期，抑制日志泛洪。
const WARN_EVERY: Duration = Duration::from_secs(60);
/// 当命名管道名被其它进程临时占用时，重试抢占首个实例的轮询间隔。
const CLAIM_RETRY_EVERY: Duration = Duration::from_secs(2);
/// 单卷检索最大耗时预算（3 秒），超时后停止扫描并将响应标记为 `incomplete = true`。
const PER_VOLUME_BUDGET: Duration = Duration::from_secs(3);
/// 跨多卷单次查询的总时间上限（6 秒，严格低于客户端 10 秒 `RPC_REQUEST_TIMEOUT`，留足序列化与 IPC 余量）。
const TOTAL_QUERY_BUDGET: Duration = Duration::from_secs(6);
/// 服务端强制执行的单次查询命中条目硬上限，防止无界查询撑爆内存或触发超限帧。
const MAX_QUERY_LIMIT: u32 = 10_000;
/// 全量重扫请求（`RescanReq`）之间的最小冷却时间（60 秒）。
const RESCAN_COOLDOWN: Duration = Duration::from_secs(60);
/// 单条管道读取缓冲区大小（16 KiB）。
const READ_BUF_BYTES: usize = 16 * 1024;

/// Win32 错误码：拒绝访问（已被其它进程持有 `FIRST_PIPE_INSTANCE`）。
const ERROR_ACCESS_DENIED: i32 = 5;
/// Win32 错误码：所有管道实例忙。
const ERROR_PIPE_BUSY: i32 = 231;

/// 本地测试用查询启动观察钩子类型（仅限测试构建用于确定性验证在途取消）。
#[cfg(test)]
type QueryHook = Arc<dyn Fn(u64, &AtomicBool) + Send + Sync>;

/// 全量重扫请求的冷却节流器，防止并发客户端连续发起 `RescanReq` 触发磁盘扫描风暴。
///
/// 由 [`PipeServer`] 持有并在全部管道连接间共享；内部通过短临界区 [`Mutex`] 记录上次放行时刻。
pub(crate) struct RescanCooldown {
    /// 两次合法重扫请求之间要求的最短间隔。
    cooldown: Duration,
    /// 最近一次授予重扫许可的单调时钟时刻；`None` 表示尚未执行过重扫。
    last_granted: Mutex<Option<Instant>>,
}

impl RescanCooldown {
    /// 构造指定冷却周期的重扫限流器。
    ///
    /// 参数：`cooldown` 为两次放行之间需要满足的最短持续时间。
    pub(crate) fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_granted: Mutex::new(None),
        }
    }

    /// 尝试在时刻 `now` 获取一次重扫执行许可；处于冷却期内返回 `false`。
    ///
    /// 参数：`now` 为当前单调时钟时刻。
    /// 返回：已过冷却期（或首次请求）返回 `true` 并刷新计数；仍在冷却期内返回 `false`。
    pub(crate) fn try_acquire(&self, now: Instant) -> bool {
        let mut guard = self.last_granted.lock();
        match *guard {
            Some(prev) if now.saturating_duration_since(prev) < self.cooldown => false,
            _ => {
                *guard = Some(now);
                true
            }
        }
    }
}

/// 守护进程侧本地时钟与日历上下文，用于解析查询语句中的 `dm:` 日期字面量。
///
/// 基于 Windows 系统动态时区与区域短日期格式实现 [`LocalClock`]，仅限本模块查询执行使用。
pub(crate) struct MachineClock {
    /// 查询到达时的 UTC FILETIME 时刻（100 ns 刻）。
    now: i64,
    /// 当前系统动态时区快照；读取失败时为 `None`（此时仅支持时长计算而不解析日历日期）。
    zone: Option<TimeZone>,
    /// 本周首日编号（`0` 为周一 .. `6` 为周日）。
    week_start: u8,
    /// 区域设置的短日期书写顺序。
    date_order: DateOrder,
}

impl MachineClock {
    /// 采集当前时刻、系统动态时区及区域日期格式构造 [`MachineClock`]。
    pub(crate) fn read() -> Self {
        let zone = TimeZone::current()
            .inspect_err(|e| tracing::debug!(error = %e, "time zone unreadable; dm: dates refused"))
            .ok();
        Self {
            now: now_filetime(),
            zone,
            week_start: filesearch_winfs::first_day_of_week(),
            date_order: match filesearch_winfs::short_date_order() {
                1 => DateOrder::DayMonthYear,
                2 => DateOrder::YearMonthDay,
                _ => DateOrder::MonthDayYear,
            },
        }
    }
}

impl LocalClock for MachineClock {
    fn now(&self) -> i64 {
        self.now
    }

    fn to_local(&self, utc: i64) -> Option<i64> {
        self.zone?.local_from_utc(utc)
    }

    fn to_utc(&self, local: i64) -> Option<i64> {
        self.zone?.utc_from_local(local)
    }

    fn week_start(&self) -> u8 {
        self.week_start
    }

    fn date_order(&self) -> DateOrder {
        self.date_order
    }
}

/// 读取当前系统时间并换算为 Windows FILETIME 刻数（100 ns）。
fn now_filetime() -> i64 {
    let ticks = |d: Duration| i64::try_from(d.as_nanos() / 100).unwrap_or(i64::MAX);
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => FILETIME_UNIX_EPOCH.saturating_add(ticks(since)),
        Err(before) => FILETIME_UNIX_EPOCH.saturating_sub(ticks(before.duration())),
    }
}

/// 重复警告事件的节流计数器，限制单位时间内仅输出一条汇总日志。
///
/// 仅限 [`PipeServer`] 接收循环内部使用。
struct Throttle {
    /// 两次日志输出的最小间隔。
    period: Duration,
    /// 自上次输出日志以来累计的事件次数。
    since_line: u64,
    /// 上次输出日志的时刻；`None` 表示尚未输出过。
    last_line: Option<Instant>,
}

impl Throttle {
    /// 创建指定周期的节流器。
    fn new(period: Duration) -> Self {
        Self {
            period,
            since_line: 0,
            last_line: None,
        }
    }

    /// 记录一次事件发生；到达输出周期时返回累计次数并清零，否则返回 `None`。
    fn hit(&mut self, now: Instant) -> Option<u64> {
        self.since_line += 1;
        if self
            .last_line
            .is_some_and(|t| now.duration_since(t) < self.period)
        {
            return None;
        }
        self.last_line = Some(now);
        Some(std::mem::take(&mut self.since_line))
    }

    /// 刷新尚未输出的累计事件计数；无待输出事件时返回 `None`。
    fn flush(&mut self, now: Instant) -> Option<u64> {
        if self.since_line == 0 {
            return None;
        }
        self.last_line = Some(now);
        Some(std::mem::take(&mut self.since_line))
    }
}

/// 单连接共享给各个客户端任务的服务端运行时依赖包。
///
/// 仅限 `server.rs` 内部在连接任务间传递 `Arc<ServerShared>` 使用。
struct ServerShared {
    /// 共享受管卷注册表。
    volumes: Arc<VolumeRegistry>,
    /// 全局共享的 `RescanReq` 60 秒冷却节流器。
    rescan_cooldown: RescanCooldown,
    /// 测试钩子：阻塞查询任务开始前执行（仅测试构建存在）。
    #[cfg(test)]
    query_hook: Option<QueryHook>,
}

/// 单个连接当前正在阻塞线程池执行中的检索任务句柄。
///
/// 仅限 [`handle_connection`] 内部跟踪并执行 [`CancelReq`] 或新查询抢占；
/// 实现 [`Drop`] 以保证连接提前报错退出或任务中止时立即置位取消令牌。
struct ActiveQuery {
    /// 当前在途查询的客户端关联 ID。
    query_id: u64,
    /// 共享原子取消令牌，置 `true` 后阻塞检索逻辑将在最近检查点立即中止。
    cancel: Arc<AtomicBool>,
    /// 标记是否已因收到客户端显式 [`CancelReq`] 而请求取消（用于保证响应确定性）。
    cancelled_by_client: bool,
    /// 接收阻塞检索结果消息的一次性通道接收端。
    rx: oneshot::Receiver<ServerMessage>,
}

/// 在 [`ActiveQuery`] 离开作用域（含提前 `?` 返回或连接中断）时自动撤销在途阻塞检索。
impl Drop for ActiveQuery {
    fn drop(&mut self) {
        self.cancel.store(true, AtomicOrdering::Release);
    }
}

/// 加固版命名管道查询服务端入口门面。
///
/// 在生产环境通过 [`PipeServer::run`] 监听 [`PIPE_NAME`]；在测试环境通过
/// [`PipeServer::serve_store_for_test`] 绑定隔离命名管道并服务内存索引。
pub(crate) struct PipeServer;

impl PipeServer {
    /// 在生产管道 [`PIPE_NAME`] 上建立多线程 Tokio 运行时并持续提供检索服务，直到触发停止信号。
    ///
    /// 参数：
    /// - `volumes`：共享受管卷注册表；
    /// - `shutdown`：停机信号接收端（置 `true` 或所有发送端释放时优雅退出）；
    /// - `listen_ctrl_c`：是否监听控制台 `Ctrl+C` 信号（前台控制台模式传 `true`，Windows SCM 服务模式传 `false`）；
    /// - `ready`：管道监听就绪（或开始等待占用释放）时调用一次的回调，用于向 Windows SCM 上报 `Running`。
    ///
    /// 失败时返回底层运行时构建、安全描述符构建或管道实例创建错误。
    pub(crate) fn run(
        volumes: Arc<VolumeRegistry>,
        shutdown: watch::Receiver<bool>,
        listen_ctrl_c: bool,
        ready: impl FnOnce(),
    ) -> Result<()> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(16)
            .enable_all()
            .build()
            .context("building tokio runtime")?;
        rt.block_on(Self::serve_on_inner(
            PIPE_NAME,
            volumes,
            shutdown,
            ready,
            listen_ctrl_c,
            #[cfg(test)]
            None,
        ))
    }

    /// 基于内存 [`filesearch_core::IndexStore`] 在指定管道名上启动服务（用于隔离集成测试）。
    ///
    /// 参数：
    /// - `pipe_name`：隔离命名管道全路径（如 `\\.\pipe\hare-fs-daemon-test-...`）；
    /// - `store`：预填充好数据的多卷内存索引；
    /// - `ready_tx`：首个管道实例创建成功后触发的就绪通知；
    /// - `shutdown`：测试停机观察通道。
    #[cfg(test)]
    pub(crate) async fn serve_store_for_test(
        pipe_name: String,
        store: filesearch_core::IndexStore,
        ready_tx: oneshot::Sender<()>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        let volumes = Arc::new(VolumeRegistry::from_index_store(store));
        Self::serve_on_inner(
            &pipe_name,
            volumes,
            shutdown,
            move || {
                let _ = ready_tx.send(());
            },
            false,
            None,
        )
        .await
    }

    /// 带测试查询钩子的内存索引管道服务启动入口，用于确定性测试 `CancelReq` 抢占。
    #[cfg(test)]
    pub(crate) async fn serve_store_with_hook_for_test(
        pipe_name: String,
        store: filesearch_core::IndexStore,
        ready_tx: oneshot::Sender<()>,
        shutdown: watch::Receiver<bool>,
        query_hook: QueryHook,
    ) -> Result<()> {
        let volumes = Arc::new(VolumeRegistry::from_index_store(store));
        Self::serve_on_inner(
            &pipe_name,
            volumes,
            shutdown,
            move || {
                let _ = ready_tx.send(());
            },
            false,
            Some(query_hook),
        )
        .await
    }

    /// 内部通用管道监听启动流程，构建加固安全描述符并进入接收循环。
    async fn serve_on_inner(
        pipe_name: &str,
        volumes: Arc<VolumeRegistry>,
        shutdown: watch::Receiver<bool>,
        ready: impl FnOnce(),
        listen_ctrl_c: bool,
        #[cfg(test)] query_hook: Option<QueryHook>,
    ) -> Result<()> {
        let security = create_hardened_pipe_sd().context("building hardened pipe security")?;
        let shared = Arc::new(ServerShared {
            volumes,
            rescan_cooldown: RescanCooldown::new(RESCAN_COOLDOWN),
            #[cfg(test)]
            query_hook,
        });
        accept_loop(pipe_name, shared, security, shutdown, ready, listen_ctrl_c).await
    }
}

/// 在指定管道名上创建首个并续接后续命名管道实例，派发并发客户端处理任务直至收到停止信号。
async fn accept_loop(
    pipe_name: &str,
    shared: Arc<ServerShared>,
    security: PipeSecurity,
    mut shutdown: watch::Receiver<bool>,
    ready: impl FnOnce(),
    listen_ctrl_c: bool,
) -> Result<()> {
    let mut ready = Some(ready);
    let Some((mut server, mut security)) = claim_first_instance(
        pipe_name,
        security,
        &mut shutdown,
        &mut ready,
        listen_ctrl_c,
    )
    .await?
    else {
        return Ok(());
    };
    if let Some(ready) = ready.take() {
        ready();
    }

    let conn_limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connect_failures = Throttle::new(WARN_EVERY);
    let mut dropped_clients = Throttle::new(WARN_EVERY);
    let mut recreate_failures = Throttle::new(WARN_EVERY);
    let mut flush = tokio::time::interval(WARN_EVERY);
    flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tracing::info!(pipe = pipe_name, "filesearch pipe server listening");

    loop {
        tokio::select! {
            r = server.connect() => {
                if let Err(e) = r {
                    if let Some(failures) = connect_failures.hit(Instant::now()) {
                        tracing::warn!(error = %e, failures, "pipe connect failed; still listening");
                    }
                    drop(server);
                    let Some((next, next_security)) = recreate_instance_with_backoff(
                        pipe_name,
                        security,
                        &mut shutdown,
                        listen_ctrl_c,
                        &mut recreate_failures,
                    )
                    .await?
                    else {
                        log_counted(
                            &mut connect_failures,
                            &mut dropped_clients,
                            &mut recreate_failures,
                        );
                        return Ok(());
                    };
                    server = next;
                    security = next_security;
                    tokio::select! {
                        () = tokio::time::sleep(CONNECT_RETRY_PAUSE) => {}
                        _ = tokio::signal::ctrl_c(), if listen_ctrl_c => {
                            log_counted(
                                &mut connect_failures,
                                &mut dropped_clients,
                                &mut recreate_failures,
                            );
                            tracing::info!("Ctrl+C received; shutting down pipe server");
                            return Ok(());
                        }
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                log_counted(
                                    &mut connect_failures,
                                    &mut dropped_clients,
                                    &mut recreate_failures,
                                );
                                tracing::info!("stop signal received; shutting down pipe server");
                                return Ok(());
                            }
                        }
                    }
                    continue;
                }
                let connected = server;
                // 先派发已建立连接的客户端任务，再重建下一个监听实例，避免瞬时重建退避阻塞当前活跃连接。
                match Arc::clone(&conn_limit).try_acquire_owned() {
                    Ok(permit) => {
                        let shared = Arc::clone(&shared);
                        tokio::spawn(async move {
                            let mut connected = connected;
                            if let Err(e) = handle_connection(&mut connected, shared, permit).await {
                                tracing::debug!(error = %e, "pipe connection ended with error");
                            }
                            let _ = connected.disconnect();
                        });
                    }
                    Err(_) => {
                        if let Some(dropped) = dropped_clients.hit(Instant::now()) {
                            tracing::warn!(
                                max = MAX_CONNECTIONS,
                                dropped,
                                "connection limit reached; dropping client"
                            );
                        }
                        drop(connected);
                    }
                }
                let Some((next, next_security)) = recreate_instance_with_backoff(
                    pipe_name,
                    security,
                    &mut shutdown,
                    listen_ctrl_c,
                    &mut recreate_failures,
                )
                .await?
                else {
                    log_counted(
                        &mut connect_failures,
                        &mut dropped_clients,
                        &mut recreate_failures,
                    );
                    return Ok(());
                };
                server = next;
                security = next_security;
            }
            _ = flush.tick() => {
                log_counted(
                    &mut connect_failures,
                    &mut dropped_clients,
                    &mut recreate_failures,
                );
            }
            _ = tokio::signal::ctrl_c(), if listen_ctrl_c => {
                log_counted(
                    &mut connect_failures,
                    &mut dropped_clients,
                    &mut recreate_failures,
                );
                tracing::info!("Ctrl+C received; shutting down pipe server");
                return Ok(());
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    log_counted(
                        &mut connect_failures,
                        &mut dropped_clients,
                        &mut recreate_failures,
                    );
                    tracing::info!("stop signal received; shutting down pipe server");
                    return Ok(());
                }
            }
        }
    }
}

/// 刷新并打印接收循环积累的节流警告计数。
fn log_counted(
    connect_failures: &mut Throttle,
    dropped_clients: &mut Throttle,
    recreate_failures: &mut Throttle,
) {
    let now = Instant::now();
    if let Some(failures) = connect_failures.flush(now) {
        tracing::warn!(failures, "pipe connect failed; still listening");
    }
    if let Some(dropped) = dropped_clients.flush(now) {
        tracing::warn!(
            max = MAX_CONNECTIONS,
            dropped,
            "connection limit reached; dropping clients"
        );
    }
    if let Some(failures) = recreate_failures.flush(now) {
        tracing::warn!(failures, "pipe recreate failed; retried with backoff");
    }
}

/// 在单次监听实例消费或失败后，以有界指数退避（50 ms .. 1 s）重建下一个命名管道服务端实例。
///
/// 期间持续响应 `shutdown` 与可选 `Ctrl+C` 信号，确保瞬时 `CreateNamedPipeW` 失败永不终止接收循环。
/// 参数：
/// - `pipe_name`：命名管道全路径；
/// - `security`：加固安全描述符封装；
/// - `shutdown`：停机信号接收端；
/// - `listen_ctrl_c`：是否监听控制台 `Ctrl+C`；
/// - `failures`：节流日志计数器，抑制高频重建失败日志泛洪。
///
/// 返回：成功重建返回 `Ok(Some((server, security)))`；收到停机或 `Ctrl+C` 信号返回 `Ok(None)`。
async fn recreate_instance_with_backoff(
    pipe_name: &str,
    security: PipeSecurity,
    shutdown: &mut watch::Receiver<bool>,
    listen_ctrl_c: bool,
    failures: &mut Throttle,
) -> Result<Option<(NamedPipeServer, PipeSecurity)>> {
    let mut backoff = RECREATE_BACKOFF_MIN;
    loop {
        if *shutdown.borrow() {
            return Ok(None);
        }
        match create_instance(pipe_name, &security, false) {
            Ok(server) => return Ok(Some((server, security))),
            Err(e) => {
                if let Some(count) = failures.hit(Instant::now()) {
                    tracing::warn!(
                        pipe = pipe_name,
                        error = %e,
                        failures = count,
                        backoff_ms = backoff.as_millis() as u64,
                        "recreating pipe instance failed; retrying with backoff"
                    );
                }
            }
        }
        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            _ = tokio::signal::ctrl_c(), if listen_ctrl_c => {
                tracing::info!("Ctrl+C received while recreating pipe instance; shutting down");
                return Ok(None);
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    tracing::info!("stop signal received while recreating pipe instance; shutting down");
                    return Ok(None);
                }
            }
        }
        backoff = (backoff * 2).min(RECREATE_BACKOFF_MAX);
    }
}

/// 同步创建一个绑定了加固安全描述符且拒绝远程客户端的命名管道服务端实例。
///
/// 注意：`&PipeSecurity` 仅在本同步函数内解引用指针，不跨越任何 `.await` 边界。
fn create_instance(
    pipe_name: &str,
    security: &PipeSecurity,
    first: bool,
) -> Result<NamedPipeServer> {
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first);
    opts.reject_remote_clients(true);
    // SAFETY: `security.attributes_ptr()` 指向本调用存活期间有效的 Win32 `SECURITY_ATTRIBUTES`。
    let server =
        unsafe { opts.create_with_security_attributes_raw(pipe_name, security.attributes_ptr()) }
            .with_context(|| format!("creating pipe instance {pipe_name}"))?;
    Ok(server)
}

/// 尝试抢占首个命名管道实例；若管道名被其它进程临时持有则持续轮询等待并触发 `ready`。
///
/// 当服务在等待期间收到停机或 Ctrl+C 信号时返回 `Ok(None)`。
async fn claim_first_instance(
    pipe_name: &str,
    security: PipeSecurity,
    shutdown: &mut watch::Receiver<bool>,
    ready: &mut Option<impl FnOnce()>,
    listen_ctrl_c: bool,
) -> Result<Option<(NamedPipeServer, PipeSecurity)>> {
    let mut waiting = false;
    loop {
        match create_instance(pipe_name, &security, true) {
            Ok(server) => {
                if waiting {
                    tracing::info!(pipe = pipe_name, "pipe name became available");
                }
                return Ok(Some((server, security)));
            }
            Err(e) if name_taken(&e) => {
                if !waiting {
                    tracing::warn!(
                        pipe = pipe_name,
                        error = %e,
                        "another process holds the pipe name; waiting for release"
                    );
                    waiting = true;
                    if let Some(cb) = ready.take() {
                        cb();
                    }
                }
            }
            Err(e) => return Err(e),
        }
        tokio::select! {
            () = tokio::time::sleep(CLAIM_RETRY_EVERY) => {}
            _ = tokio::signal::ctrl_c(), if listen_ctrl_c => return Ok(None),
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Ok(None);
                }
            }
        }
    }
}

/// 判断创建管道失败是否源于管道名已被其它实例占用。
fn name_taken(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::raw_os_error)
        .is_some_and(|code| code == ERROR_ACCESS_DENIED || code == ERROR_PIPE_BUSY)
}

/// 服务单个客户端连接的双向分帧协议主循环。
///
/// 职责：
/// - 增量解析 v1 二进制帧（自动拦截超限长度与版本不匹配帧）；
/// - 将 `QueryReq` 派发至阻塞线程池，并在异步循环中持续监听同一连接上的 `CancelReq` 或新 `QueryReq` 实现即时抢占；
/// - 释放连接前确保撤销在途检索的取消令牌，避免孤儿查询长期持有卷索引读锁。
async fn handle_connection(
    server: &mut NamedPipeServer,
    shared: Arc<ServerShared>,
    permit: OwnedSemaphorePermit,
) -> Result<()> {
    let _permit = permit;
    let mut decoder = FrameDecoder::new();
    let mut read_buf = vec![0u8; READ_BUF_BYTES];
    let mut active: Option<ActiveQuery> = None;
    let mut queued_query: Option<QueryReq> = None;
    let mut handshake_rejected = false;
    let mut wait = IDLE_TIMEOUT;

    loop {
        if let Some(cur) = active.as_mut() {
            tokio::select! {
                read_res = server.read(&mut read_buf) => {
                    let n = match read_res {
                        Ok(n) => n,
                        Err(e) => {
                            cur.cancel.store(true, AtomicOrdering::Release);
                            return Err(e.into());
                        }
                    };
                    if n == 0 {
                        cur.cancel.store(true, AtomicOrdering::Release);
                        return Ok(());
                    }
                    let stop_conn = process_incoming_chunk(
                        server,
                        &shared,
                        &mut decoder,
                        &read_buf[..n],
                        &mut active,
                        &mut queued_query,
                        &mut handshake_rejected,
                    ).await?;
                    if stop_conn {
                        if let Some(a) = active.take() {
                            a.cancel.store(true, AtomicOrdering::Release);
                        }
                        return Ok(());
                    }
                    if handshake_rejected {
                        if let Some(a) = active.take() {
                            a.cancel.store(true, AtomicOrdering::Release);
                        }
                        return Ok(());
                    }
                    wait = WRITE_TIMEOUT;
                }
                done = &mut cur.rx => {
                    let finished = active.take().expect("active query exists");
                    let reply = match done {
                        Ok(_msg) if finished.cancelled_by_client => ServerMessage::Error(ErrorResp {
                            code: ProtoErrorCode::Cancelled,
                            query_id: Some(finished.query_id),
                            message: "query cancelled".to_string(),
                        }),
                        Ok(msg) => msg,
                        Err(_) => ServerMessage::Error(ErrorResp {
                            code: ProtoErrorCode::Internal,
                            query_id: Some(finished.query_id),
                            message: "query worker panicked".to_string(),
                        }),
                    };
                    write_server_message(server, &reply).await?;
                    wait = WRITE_TIMEOUT;
                    if let Some(next_q) = queued_query.take() {
                        active = Some(spawn_query(Arc::clone(&shared), next_q));
                    }
                }
            }
        } else {
            let n = match tokio::time::timeout(wait, server.read(&mut read_buf)).await {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => return Ok(()),
            };
            if n == 0 {
                return Ok(());
            }
            let stop_conn = process_incoming_chunk(
                server,
                &shared,
                &mut decoder,
                &read_buf[..n],
                &mut active,
                &mut queued_query,
                &mut handshake_rejected,
            )
            .await?;
            if stop_conn || handshake_rejected {
                return Ok(());
            }
            wait = WRITE_TIMEOUT;
        }
    }
}

/// 解码刚到达的一段字节流，并逐帧分发至握手、查询、取消、状态或重扫处理器。
///
/// 返回 `Ok(true)` 表示需要主动结束当前连接；发生帧协议错误时先尽力回写错误帧再返回 `Err`。
async fn process_incoming_chunk(
    server: &mut NamedPipeServer,
    shared: &Arc<ServerShared>,
    decoder: &mut FrameDecoder,
    chunk: &[u8],
    active: &mut Option<ActiveQuery>,
    queued_query: &mut Option<QueryReq>,
    handshake_rejected: &mut bool,
) -> Result<bool> {
    let payloads = match decoder.push_and_drain(chunk) {
        Ok(frames) => frames,
        Err(e) => {
            let err_msg = ServerMessage::Error(ErrorResp {
                code: map_proto_error_code(&e),
                query_id: None,
                message: e.to_string(),
            });
            let _ = write_server_message(server, &err_msg).await;
            return Err(anyhow::anyhow!("frame decode error: {e}"));
        }
    };

    for payload in payloads {
        let msg = match decode_client_payload(&payload) {
            Ok(m) => m,
            Err(e) => {
                let err_msg = ServerMessage::Error(ErrorResp {
                    code: ProtoErrorCode::Internal,
                    query_id: None,
                    message: format!("malformed request payload: {e}"),
                });
                write_server_message(server, &err_msg).await?;
                continue;
            }
        };

        if *handshake_rejected {
            let err_msg = ServerMessage::Error(ErrorResp {
                code: ProtoErrorCode::UnsupportedVersion,
                query_id: None,
                message: "handshake rejected due to unsupported protocol version".to_string(),
            });
            write_server_message(server, &err_msg).await?;
            return Ok(true);
        }

        match msg {
            ClientMessage::Handshake(req) => {
                let accepted = validate_handshake(&req).is_ok();
                if !accepted {
                    *handshake_rejected = true;
                }
                let resp = ServerMessage::Handshake(HandshakeResp {
                    server_version: PROTOCOL_VERSION,
                    accepted,
                    server_name: format!("hare-fs-daemon {}", env!("CARGO_PKG_VERSION")),
                });
                write_server_message(server, &resp).await?;
                if !accepted {
                    return Ok(true);
                }
            }
            ClientMessage::Query(req) => {
                if let Some(cur) = active.as_mut() {
                    cur.cancel.store(true, AtomicOrdering::Release);
                    if let Some(replaced) = queued_query.replace(req) {
                        write_server_message(server, &cancelled_error(replaced.query_id)).await?;
                    }
                } else {
                    *active = Some(spawn_query(Arc::clone(shared), req));
                }
            }
            ClientMessage::Cancel(req) => {
                if let Some(cur) = active.as_mut()
                    && cur.query_id == req.query_id
                {
                    cur.cancel.store(true, AtomicOrdering::Release);
                    cur.cancelled_by_client = true;
                }
                // 若存在尚未调度的排队查询且恰好匹配，立即移除并回发 Cancelled，避免客户端空等至 RPC 超时。
                if queued_query
                    .as_ref()
                    .is_some_and(|q| q.query_id == req.query_id)
                {
                    *queued_query = None;
                    write_server_message(server, &cancelled_error(req.query_id)).await?;
                }
            }
            ClientMessage::Status(_) => {
                let resp = build_status_resp(&shared.volumes.current());
                write_server_message(server, &resp).await?;
            }
            ClientMessage::Rescan(req) => {
                let resp = handle_rescan(shared, req);
                write_server_message(server, &resp).await?;
            }
        }
    }

    Ok(false)
}

/// 将底层 [`ProtoError`] 映射为标准线协议错误码 [`ProtoErrorCode`]。
fn map_proto_error_code(err: &ProtoError) -> ProtoErrorCode {
    match err {
        ProtoError::UnsupportedVersion { .. } => ProtoErrorCode::UnsupportedVersion,
        ProtoError::FrameTooLarge { .. } => ProtoErrorCode::FrameTooLarge,
        _ => ProtoErrorCode::Internal,
    }
}

/// 从服务端待发消息中提取关联的 `query_id`（仅查询响应或错误响应携带）。
///
/// 参数：`msg` 为待编码的服务端消息。
/// 返回：对应的客户端 `query_id`；非查询类消息返回 `None`。
fn server_message_query_id(msg: &ServerMessage) -> Option<u64> {
    match msg {
        ServerMessage::Query(resp) => Some(resp.query_id),
        ServerMessage::Error(err) => err.query_id,
        ServerMessage::Handshake(_) | ServerMessage::Status(_) | ServerMessage::Rescan(_) => None,
    }
}

/// 将 [`ServerMessage`] 编码为线协议字节帧；若帧体超过 [`filesearch_core::proto::MAX_FRAME_SIZE`]，
/// 自动改写为紧凑的 [`ProtoErrorCode::FrameTooLarge`] 错误响应帧，避免断开健康客户端连接。
///
/// 参数：`msg` 为待发送的服务端消息。
/// 返回：可直接写入管道的完整二进制帧；仅在非超限序列化失败时返回错误。
fn encode_server_message_or_too_large(msg: &ServerMessage) -> Result<Vec<u8>> {
    match encode_server_frame(msg) {
        Ok(bytes) => Ok(bytes),
        Err(ProtoError::FrameTooLarge { size, max }) => {
            let fallback = ServerMessage::Error(ErrorResp {
                code: ProtoErrorCode::FrameTooLarge,
                query_id: server_message_query_id(msg),
                message: format!(
                    "response frame size {size} bytes exceeds protocol limit {max} bytes"
                ),
            });
            encode_server_frame(&fallback).context("encoding FrameTooLarge fallback error frame")
        }
        Err(e) => Err(e).context("encoding ServerMessage frame"),
    }
}

/// 编码单条 [`ServerMessage`] 并按 [`WRITE_TIMEOUT`] 写回命名管道客户端。
///
/// 若响应体超限则自动回写 [`ProtoErrorCode::FrameTooLarge`] 错误帧并保持连接存活。
async fn write_server_message(server: &mut NamedPipeServer, msg: &ServerMessage) -> Result<()> {
    let bytes = encode_server_message_or_too_large(msg)?;
    tokio::time::timeout(WRITE_TIMEOUT, server.write_all(&bytes))
        .await
        .map_err(|_| anyhow::anyhow!("client stopped reading pipe within write timeout"))??;
    Ok(())
}

/// 收集当前全部受管卷的状态摘要，构建 [`ServerMessage::Status`]。
fn build_status_resp(volumes: &VolumeSet) -> ServerMessage {
    let mut summaries = Vec::with_capacity(volumes.len());
    let mut total_entries = 0u64;
    for vol in volumes.iter() {
        // 一次性读锁采集该卷一致的摘要视图后立即释放，绝不跨调用持锁。
        let summary = {
            let idx = vol.index.read();
            VolumeStatusSummary {
                volume_key: vol.volume_key,
                mount_prefix: idx.mount_prefix().to_string(),
                status: idx.status().clone(),
                entry_count: idx.entry_count(),
                generation: idx.generation(),
                cursor: idx.cursor(),
            }
        };
        total_entries = total_entries.saturating_add(summary.entry_count);
        summaries.push(summary);
    }
    ServerMessage::Status(StatusResp {
        protocol_version: PROTOCOL_VERSION,
        volumes: summaries,
        total_entries,
    })
}

/// 处理 `RescanReq`：先校验指定卷是否存在，再校验全局 60 秒冷却窗口，最终标记异步重扫标志。
fn handle_rescan(shared: &ServerShared, req: RescanReq) -> ServerMessage {
    let volumes = shared.volumes.current();
    if let Some(target_key) = req.volume_key {
        let Some(vol) = volumes.iter().find(|v| v.volume_key == target_key) else {
            return ServerMessage::Error(ErrorResp {
                code: ProtoErrorCode::VolumeNotFound,
                query_id: None,
                message: format!("volume {} is not mounted or indexed", target_key.to_hex()),
            });
        };
        if !shared.rescan_cooldown.try_acquire(Instant::now()) {
            return ServerMessage::Rescan(RescanResp {
                accepted: false,
                message: Some("rescan rate-limited (60s cooldown active)".to_string()),
            });
        }
        vol.request_rescan();
        return ServerMessage::Rescan(RescanResp {
            accepted: true,
            message: Some(format!(
                "rescan scheduled for volume {}",
                vol.mount_prefix()
            )),
        });
    }

    if !shared.rescan_cooldown.try_acquire(Instant::now()) {
        return ServerMessage::Rescan(RescanResp {
            accepted: false,
            message: Some("rescan rate-limited (60s cooldown active)".to_string()),
        });
    }
    for vol in volumes.iter() {
        vol.request_rescan();
    }
    ServerMessage::Rescan(RescanResp {
        accepted: true,
        message: Some(format!("rescan scheduled for {} volume(s)", volumes.len())),
    })
}

/// 将单次 [`QueryReq`] 派发到 Tokio 阻塞线程池执行并返回可取消的 [`ActiveQuery`] 句柄。
fn spawn_query(shared: Arc<ServerShared>, req: QueryReq) -> ActiveQuery {
    let query_id = req.query_id;
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let (tx, rx) = oneshot::channel();
    let volumes = shared.volumes.current();
    #[cfg(test)]
    let query_hook = shared.query_hook.clone();

    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(hook) = query_hook.as_ref() {
            hook(query_id, &cancel_worker);
        }
        let resp = execute_query_blocking(&volumes, req, &cancel_worker);
        let _ = tx.send(resp);
    });

    ActiveQuery {
        query_id,
        cancel,
        cancelled_by_client: false,
        rx,
    }
}

/// 计算当前卷在跨卷总预算与单卷预算双重约束下的可用时间片。
///
/// 返回 `None` 表示跨卷总预算已耗尽，应立即停止扫描剩余卷并标记 `incomplete = true`。
fn compute_volume_budget(
    started: Instant,
    now: Instant,
    per_volume: Duration,
    total: Duration,
) -> Option<Duration> {
    let elapsed = now.saturating_duration_since(started);
    let remaining = total.checked_sub(elapsed)?;
    if remaining.is_zero() {
        return None;
    }
    Some(per_volume.min(remaining))
}

/// 在阻塞线程上执行单次跨卷查询（单卷受限于 3 秒预算；多卷受限于单卷 3 秒与跨卷总计 6 秒预算后再归并排序）。
fn execute_query_blocking(
    volumes: &VolumeSet,
    req: QueryReq,
    cancel: &AtomicBool,
) -> ServerMessage {
    if cancel.load(AtomicOrdering::Acquire) {
        return cancelled_error(req.query_id);
    }

    let started = Instant::now();
    let clock = MachineClock::read();
    let effective_limit = req.limit.unwrap_or(MAX_QUERY_LIMIT).min(MAX_QUERY_LIMIT);
    let spec = QuerySpec {
        raw_query: req.raw_query,
        offset: 0,
        limit: Some(effective_limit),
        sort_mode: req.sort_mode,
        fallback_sort: SortSpec::default(),
        match_case: false,
        enable_pinyin: req.enable_pinyin,
    };

    let parsed = match parse_query_at(&spec.raw_query, spec.match_case, &clock) {
        Ok(p) => p,
        Err(e) => {
            return ServerMessage::Error(ErrorResp {
                code: ProtoErrorCode::InvalidQuery,
                query_id: Some(req.query_id),
                message: e.to_string(),
            });
        }
    };

    if volumes.is_empty() {
        return ServerMessage::Query(QueryResp {
            query_id: req.query_id,
            hits: Vec::new(),
            total_matched: 0,
            incomplete: false,
            elapsed_us: elapsed_us(started),
        });
    }

    if volumes.len() == 1 {
        let res = {
            let idx = volumes[0].index.read();
            idx.try_query_with_clock(&spec, &clock, cancel, PER_VOLUME_BUDGET)
        };
        return match res {
            Ok(out) => ServerMessage::Query(QueryResp {
                query_id: req.query_id,
                hits: out.hits,
                total_matched: out.total_matched,
                incomplete: out.incomplete,
                elapsed_us: elapsed_us(started),
            }),
            Err(QueryExecError::Parse(e)) => ServerMessage::Error(ErrorResp {
                code: ProtoErrorCode::InvalidQuery,
                query_id: Some(req.query_id),
                message: e.to_string(),
            }),
            Err(QueryExecError::Cancelled) => cancelled_error(req.query_id),
        };
    }

    let explicit_sort = parsed
        .explicit_sort
        .or_else(|| (spec.sort_mode == SortMode::Explicit).then_some(spec.fallback_sort));

    let mut merged_hits: Vec<SearchHit> = Vec::new();
    let mut merged_sort_keys: Vec<u64> = Vec::new();
    let mut total_matched = 0u64;
    let mut incomplete = false;

    for vol in volumes.iter() {
        if cancel.load(AtomicOrdering::Acquire) {
            return cancelled_error(req.query_id);
        }
        let Some(vol_budget) = compute_volume_budget(
            started,
            Instant::now(),
            PER_VOLUME_BUDGET,
            TOTAL_QUERY_BUDGET,
        ) else {
            incomplete = true;
            break;
        };
        let res = {
            let idx = vol.index.read();
            idx.try_query_with_clock(&spec, &clock, cancel, vol_budget)
        };
        match res {
            Ok(slice) => {
                total_matched = total_matched.saturating_add(slice.total_matched);
                incomplete |= slice.incomplete;
                if !slice.sort_keys.is_empty() {
                    merged_sort_keys.extend(slice.sort_keys);
                }
                merged_hits.extend(slice.hits);
            }
            Err(QueryExecError::Parse(e)) => {
                return ServerMessage::Error(ErrorResp {
                    code: ProtoErrorCode::InvalidQuery,
                    query_id: Some(req.query_id),
                    message: e.to_string(),
                });
            }
            Err(QueryExecError::Cancelled) => return cancelled_error(req.query_id),
        }
    }

    if cancel.load(AtomicOrdering::Acquire) {
        return cancelled_error(req.query_id);
    }

    if let Some(sort_spec) = explicit_sort {
        sort_merged_explicit_hits_with_keys(&mut merged_hits, &merged_sort_keys, sort_spec);
    } else {
        sort_merged_relevance_hits(&mut merged_hits);
    }

    if let Some(limit) = spec.limit {
        merged_hits.truncate(limit as usize);
    }

    ServerMessage::Query(QueryResp {
        query_id: req.query_id,
        hits: merged_hits,
        total_matched,
        incomplete,
        elapsed_us: elapsed_us(started),
    })
}

/// 构造标准化查询已取消错误响应。
fn cancelled_error(query_id: u64) -> ServerMessage {
    ServerMessage::Error(ErrorResp {
        code: ProtoErrorCode::Cancelled,
        query_id: Some(query_id),
        message: "query cancelled".to_string(),
    })
}

/// 将单调耗时安全饱和换算为微秒。
fn elapsed_us(started: Instant) -> u64 {
    started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use filesearch_core::proto::{
        CancelReq, HandshakeReq, MAX_FRAME_SIZE, StatusReq, decode_server_payload,
        encode_client_frame,
    };
    use filesearch_core::{CompactName, EntryId, EntryRecord, IndexStore, VolumeKey, VolumeStatus};
    use std::os::windows::io::IntoRawHandle;
    use std::sync::atomic::AtomicUsize;
    use tokio::net::windows::named_pipe::NamedPipeClient;

    /// 通过 `open_hardened_pipe_client_raw` + `NamedPipeClient::from_raw_handle` 建立测试管道连接。
    ///
    /// 在非提权测试进程下，前一个连接关闭后 `accept_loop` 会在旧实例释放后以退避重建下一个实例，
    /// 因此对瞬时 `ERROR_FILE_NOT_FOUND` (2) 与 `ERROR_PIPE_BUSY` (231) 执行有界重试。
    async fn open_test_pipe_client(pipe_name: &str) -> NamedPipeClient {
        const ERROR_FILE_NOT_FOUND_WIN: u32 = 2;
        const ERROR_PIPE_BUSY_WIN: u32 = 231;

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match filesearch_winfs::open_hardened_pipe_client_raw(pipe_name) {
                Ok(owned) => {
                    // SAFETY: `owned` 是由 `open_hardened_pipe_client_raw` 以 `FILE_FLAG_OVERLAPPED`
                    // 打开的客户端命名管道有效句柄，此处经 `into_raw_handle()` 完整移交 Tokio 管理。
                    return unsafe { NamedPipeClient::from_raw_handle(owned.into_raw_handle()) }
                        .expect("wrap hardened pipe client handle");
                }
                Err(e)
                    if matches!(
                        e.win32_code(),
                        Some(ERROR_FILE_NOT_FOUND_WIN | ERROR_PIPE_BUSY_WIN)
                    ) && Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("connect test pipe {pipe_name} failed: {e}"),
            }
        }
    }

    async fn read_next_server_msg(
        client: &mut NamedPipeClient,
        decoder: &mut FrameDecoder,
    ) -> ServerMessage {
        let mut buf = [0u8; 8192];
        loop {
            let n = client.read(&mut buf).await.expect("read pipe");
            assert!(n > 0, "pipe closed unexpectedly");
            let frames = decoder.push_and_drain(&buf[..n]).expect("decode frames");
            if let Some(payload) = frames.into_iter().next() {
                return decode_server_payload(&payload).expect("decode ServerMessage");
            }
        }
    }

    fn sample_store() -> (IndexStore, VolumeKey) {
        let mut store = IndexStore::new();
        let key = VolumeKey::from_bytes([0xAB; 16]);
        let records = vec![
            EntryRecord {
                entry_id: EntryId(5),
                parent_id: EntryId(0),
                name: CompactName::from_utf8(""),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(10),
                parent_id: EntryId(5),
                name: CompactName::from_utf8("docs"),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(11),
                parent_id: EntryId(10),
                name: CompactName::from_utf8("report.pdf"),
                is_dir: false,
                size: Some(2048),
                modified_ft: Some(133_500_000_000_000_000),
                attributes: None,
            },
        ];
        store.apply_bootstrap(key, r"C:\", EntryId(5), &records, None);
        (store, key)
    }

    fn unique_test_pipe(tag: &str) -> String {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let id = SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        format!(
            r"\\.\pipe\hare-fs-daemon-test-{tag}-{}-{id}",
            std::process::id()
        )
    }

    #[test]
    fn rescan_rate_limiter_enforces_60s_cooldown() {
        let limiter = RescanCooldown::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(limiter.try_acquire(t0));
        assert!(!limiter.try_acquire(t0 + Duration::from_secs(59)));
        assert!(limiter.try_acquire(t0 + Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn pipe_server_serves_handshake_query_and_handles_cancel() {
        let (store, _key) = sample_store();
        let pipe_name = unique_test_pipe("basic");
        let (ready_tx, ready_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let pipe_for_server = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            PipeServer::serve_store_for_test(pipe_for_server, store, ready_tx, shutdown_rx).await
        });

        ready_rx.await.expect("server failed before ready");

        let mut client = open_test_pipe_client(&pipe_name).await;
        let mut decoder = FrameDecoder::new();

        let handshake_bytes = encode_client_frame(&ClientMessage::Handshake(HandshakeReq {
            client_version: PROTOCOL_VERSION,
            client_name: "daemon-test".to_string(),
        }))
        .expect("encode handshake");
        client
            .write_all(&handshake_bytes)
            .await
            .expect("write handshake");
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Handshake(resp) => {
                assert_eq!(resp.server_version, PROTOCOL_VERSION);
                assert!(resp.accepted);
                assert!(resp.server_name.contains(env!("CARGO_PKG_VERSION")));
            }
            other => panic!("expected Handshake, got {other:?}"),
        }

        let query_bytes = encode_client_frame(&ClientMessage::Query(QueryReq {
            query_id: 1,
            raw_query: "report ext:pdf".to_string(),
            limit: Some(50),
            sort_mode: SortMode::default(),
            enable_pinyin: false,
        }))
        .expect("encode query");
        client.write_all(&query_bytes).await.expect("write query");
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Query(resp) => {
                assert_eq!(resp.query_id, 1);
                assert!(!resp.incomplete);
                assert!(resp.hits.iter().any(|h| h.name == "report.pdf"));
            }
            other => panic!("expected Query, got {other:?}"),
        }

        let cancel_bytes = encode_client_frame(&ClientMessage::Cancel(CancelReq { query_id: 2 }))
            .expect("encode cancel");
        client.write_all(&cancel_bytes).await.expect("write cancel");

        let next_query = encode_client_frame(&ClientMessage::Query(QueryReq {
            query_id: 3,
            raw_query: "report.pdf".to_string(),
            limit: Some(10),
            sort_mode: SortMode::default(),
            enable_pinyin: false,
        }))
        .expect("encode follow-up query");
        client
            .write_all(&next_query)
            .await
            .expect("write follow-up query");
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Query(resp) => {
                assert_eq!(resp.query_id, 3);
                assert_eq!(resp.hits.len(), 1);
            }
            other => panic!("expected follow-up Query, got {other:?}"),
        }

        drop(client);
        let _ = shutdown_tx.send(true);
        server_task
            .await
            .expect("server task panicked")
            .expect("server exited with error");
    }

    #[tokio::test]
    async fn pipe_server_cancel_req_preempts_inflight_query_and_serves_next() {
        let (store, _key) = sample_store();
        let pipe_name = unique_test_pipe("inflight-cancel");
        let (ready_tx, ready_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let (entered_tx, entered_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let observed_cancel = Arc::new(AtomicBool::new(false));
        let hook_observed = Arc::clone(&observed_cancel);

        let hook: QueryHook = Arc::new(move |query_id, cancel| {
            let _ = entered_tx.send(query_id);
            if query_id == 10 {
                let deadline = Instant::now() + Duration::from_secs(3);
                while !cancel.load(AtomicOrdering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                if cancel.load(AtomicOrdering::Acquire) {
                    hook_observed.store(true, AtomicOrdering::Release);
                }
            }
        });

        let pipe_for_server = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            PipeServer::serve_store_with_hook_for_test(
                pipe_for_server,
                store,
                ready_tx,
                shutdown_rx,
                hook,
            )
            .await
        });

        ready_rx.await.expect("server failed before ready");

        let mut client = open_test_pipe_client(&pipe_name).await;
        let mut decoder = FrameDecoder::new();
        let mut entered_rx = entered_rx;

        // 发起会被 hook 阻塞的 query_id = 10
        let slow_query = encode_client_frame(&ClientMessage::Query(QueryReq {
            query_id: 10,
            raw_query: "report.pdf".to_string(),
            limit: Some(10),
            sort_mode: SortMode::default(),
            enable_pinyin: false,
        }))
        .expect("encode query 10");
        client.write_all(&slow_query).await.expect("write query 10");

        let entered = tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
            .await
            .expect("timed out waiting for query 10 entry")
            .expect("channel closed");
        assert_eq!(entered, 10);

        // 发送 CancelReq(10) 抢占正在运行的查询
        let cancel_bytes = encode_client_frame(&ClientMessage::Cancel(CancelReq { query_id: 10 }))
            .expect("encode cancel 10");
        client
            .write_all(&cancel_bytes)
            .await
            .expect("write cancel 10");

        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Error(err) => {
                assert_eq!(err.code, ProtoErrorCode::Cancelled);
                assert_eq!(err.query_id, Some(10));
            }
            other => panic!("expected Cancelled error for query 10, got {other:?}"),
        }
        assert!(observed_cancel.load(AtomicOrdering::Acquire));

        // 验证同连接后续查询仍可正常执行
        let next_query = encode_client_frame(&ClientMessage::Query(QueryReq {
            query_id: 11,
            raw_query: "report.pdf".to_string(),
            limit: Some(10),
            sort_mode: SortMode::default(),
            enable_pinyin: false,
        }))
        .expect("encode query 11");
        client.write_all(&next_query).await.expect("write query 11");
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Query(resp) => {
                assert_eq!(resp.query_id, 11);
                assert_eq!(resp.hits.len(), 1);
            }
            other => panic!("expected Query 11, got {other:?}"),
        }

        drop(client);
        let _ = shutdown_tx.send(true);
        server_task
            .await
            .expect("server task panicked")
            .expect("server exited with error");
    }

    #[tokio::test]
    async fn pipe_server_handles_status_rescan_cooldown_and_version_mismatch() {
        let (store, key) = sample_store();
        let pipe_name = unique_test_pipe("status-rescan");
        let (ready_tx, ready_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let pipe_for_server = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            PipeServer::serve_store_for_test(pipe_for_server, store, ready_tx, shutdown_rx).await
        });

        ready_rx.await.expect("server failed before ready");

        let mut client = open_test_pipe_client(&pipe_name).await;
        let mut decoder = FrameDecoder::new();

        // StatusReq
        let status_bytes =
            encode_client_frame(&ClientMessage::Status(StatusReq)).expect("encode status");
        client.write_all(&status_bytes).await.expect("write status");
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Status(resp) => {
                assert_eq!(resp.protocol_version, PROTOCOL_VERSION);
                assert_eq!(resp.volumes.len(), 1);
                assert_eq!(resp.volumes[0].volume_key, key);
                assert_eq!(resp.volumes[0].status, VolumeStatus::InSync);
                assert_eq!(resp.total_entries, 2);
            }
            other => panic!("expected Status, got {other:?}"),
        }

        // 未知卷 RescanReq -> VolumeNotFound，不消耗冷却期
        let missing_key = VolumeKey::from_bytes([0x01; 16]);
        let missing_rescan = encode_client_frame(&ClientMessage::Rescan(RescanReq {
            volume_key: Some(missing_key),
        }))
        .expect("encode missing rescan");
        client
            .write_all(&missing_rescan)
            .await
            .expect("write missing rescan");
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Error(err) => {
                assert_eq!(err.code, ProtoErrorCode::VolumeNotFound);
            }
            other => panic!("expected VolumeNotFound error, got {other:?}"),
        }

        // 合法卷首次 RescanReq -> accepted = true
        let ok_rescan = encode_client_frame(&ClientMessage::Rescan(RescanReq {
            volume_key: Some(key),
        }))
        .expect("encode valid rescan");
        client.write_all(&ok_rescan).await.expect("write ok rescan");
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Rescan(resp) => assert!(resp.accepted),
            other => panic!("expected accepted RescanResp, got {other:?}"),
        }

        // 60s 内再次触发 RescanReq -> accepted = false
        client
            .write_all(&ok_rescan)
            .await
            .expect("write throttled rescan");
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Rescan(resp) => assert!(!resp.accepted),
            other => panic!("expected rate-limited RescanResp, got {other:?}"),
        }

        drop(client);

        // 第二个连接测试不兼容握手版本 -> accepted = false 并断开
        let mut bad_client = open_test_pipe_client(&pipe_name).await;
        let mut bad_decoder = FrameDecoder::new();
        let bad_hs = encode_client_frame(&ClientMessage::Handshake(HandshakeReq {
            client_version: PROTOCOL_VERSION + 1,
            client_name: "future-client".to_string(),
        }))
        .expect("encode bad handshake");
        bad_client
            .write_all(&bad_hs)
            .await
            .expect("write bad handshake");
        match read_next_server_msg(&mut bad_client, &mut bad_decoder).await {
            ServerMessage::Handshake(resp) => {
                assert_eq!(resp.server_version, PROTOCOL_VERSION);
                assert!(!resp.accepted);
            }
            other => panic!("expected rejected HandshakeResp, got {other:?}"),
        }

        drop(bad_client);
        let _ = shutdown_tx.send(true);
        server_task
            .await
            .expect("server task panicked")
            .expect("server exited with error");
    }

    #[tokio::test]
    async fn pipe_server_respects_enable_pinyin_across_volumes() {
        let mut store = IndexStore::new();
        let key_c = VolumeKey::from_bytes([0x01; 16]);
        let key_d = VolumeKey::from_bytes([0x02; 16]);
        store.apply_bootstrap(
            key_c,
            r"C:\",
            EntryId(5),
            &[
                EntryRecord {
                    entry_id: EntryId(5),
                    parent_id: EntryId(0),
                    name: CompactName::from_utf8(""),
                    is_dir: true,
                    size: None,
                    modified_ft: None,
                    attributes: None,
                },
                EntryRecord {
                    entry_id: EntryId(6),
                    parent_id: EntryId(5),
                    name: CompactName::from_utf8("2026年度报告.pdf"),
                    is_dir: false,
                    size: Some(128),
                    modified_ft: None,
                    attributes: None,
                },
            ],
            None,
        );
        store.apply_bootstrap(
            key_d,
            r"D:\",
            EntryId(5),
            &[
                EntryRecord {
                    entry_id: EntryId(5),
                    parent_id: EntryId(0),
                    name: CompactName::from_utf8(""),
                    is_dir: true,
                    size: None,
                    modified_ft: None,
                    attributes: None,
                },
                EntryRecord {
                    entry_id: EntryId(7),
                    parent_id: EntryId(5),
                    name: CompactName::from_utf8("bg.txt"),
                    is_dir: false,
                    size: Some(64),
                    modified_ft: None,
                    attributes: None,
                },
            ],
            None,
        );

        let pipe_name = unique_test_pipe("pinyin-multivol");
        let (ready_tx, ready_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let pipe_for_server = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            PipeServer::serve_store_for_test(pipe_for_server, store, ready_tx, shutdown_rx).await
        });

        ready_rx.await.expect("server ready");
        let mut client = open_test_pipe_client(&pipe_name).await;
        let mut decoder = FrameDecoder::new();

        let hs = encode_client_frame(&ClientMessage::Handshake(HandshakeReq {
            client_version: PROTOCOL_VERSION,
            client_name: "pinyin-test".to_string(),
        }))
        .unwrap();
        client.write_all(&hs).await.unwrap();
        assert!(matches!(
            read_next_server_msg(&mut client, &mut decoder).await,
            ServerMessage::Handshake(HandshakeResp { accepted: true, .. })
        ));

        let req_off = encode_client_frame(&ClientMessage::Query(QueryReq {
            query_id: 1,
            raw_query: "bg".to_string(),
            limit: Some(10),
            sort_mode: SortMode::LauncherRelevance,
            enable_pinyin: false,
        }))
        .unwrap();
        client.write_all(&req_off).await.unwrap();
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Query(resp) => {
                assert_eq!(resp.hits.len(), 1);
                assert_eq!(resp.hits[0].name, "bg.txt");
                assert!(!resp.hits[0].matched_via_pinyin);
            }
            other => panic!("expected Query resp, got {other:?}"),
        }

        let req_on = encode_client_frame(&ClientMessage::Query(QueryReq {
            query_id: 2,
            raw_query: "bg".to_string(),
            limit: Some(10),
            sort_mode: SortMode::LauncherRelevance,
            enable_pinyin: true,
        }))
        .unwrap();
        client.write_all(&req_on).await.unwrap();
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Query(resp) => {
                assert_eq!(resp.hits.len(), 2);
                assert_eq!(resp.hits[0].name, "bg.txt");
                assert!(!resp.hits[0].matched_via_pinyin);
                assert_eq!(resp.hits[1].name, "2026年度报告.pdf");
                assert!(resp.hits[1].matched_via_pinyin);
            }
            other => panic!("expected Query resp, got {other:?}"),
        }

        drop(client);
        let _ = shutdown_tx.send(true);
        server_task
            .await
            .expect("server task panicked")
            .expect("server exited with error");
    }

    #[test]
    fn active_query_drop_sets_cancel_flag() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = oneshot::channel::<ServerMessage>();
        {
            let _guard = ActiveQuery {
                query_id: 42,
                cancel: Arc::clone(&cancel),
                cancelled_by_client: false,
                rx,
            };
            assert!(!cancel.load(AtomicOrdering::Acquire));
        }
        assert!(
            cancel.load(AtomicOrdering::Acquire),
            "dropping ActiveQuery must immediately set cancel AtomicBool"
        );
    }

    #[test]
    fn multi_volume_total_budget_caps_per_volume_slice_strictly_under_client_timeout() {
        assert!(
            TOTAL_QUERY_BUDGET < Duration::from_secs(10),
            "daemon total query budget must stay strictly below 10s client RPC timeout"
        );
        let started = Instant::now();
        assert_eq!(
            compute_volume_budget(started, started, PER_VOLUME_BUDGET, TOTAL_QUERY_BUDGET),
            Some(PER_VOLUME_BUDGET)
        );
        assert_eq!(
            compute_volume_budget(
                started,
                started + Duration::from_millis(4500),
                PER_VOLUME_BUDGET,
                TOTAL_QUERY_BUDGET
            ),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            compute_volume_budget(
                started,
                started + TOTAL_QUERY_BUDGET,
                PER_VOLUME_BUDGET,
                TOTAL_QUERY_BUDGET
            ),
            None
        );
        assert_eq!(
            compute_volume_budget(
                started,
                started + TOTAL_QUERY_BUDGET + Duration::from_secs(2),
                PER_VOLUME_BUDGET,
                TOTAL_QUERY_BUDGET
            ),
            None
        );
    }

    #[tokio::test]
    async fn pipe_server_replies_cancelled_when_queued_query_is_replaced_or_cancelled() {
        let (store, _key) = sample_store();
        let pipe_name = unique_test_pipe("queued-cancel-reply");
        let (ready_tx, ready_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let release_q1 = Arc::new(AtomicBool::new(false));
        let hook_release = Arc::clone(&release_q1);

        let hook: QueryHook = Arc::new(move |query_id, _cancel| {
            let _ = entered_tx.send(query_id);
            if query_id == 1 {
                let deadline = Instant::now() + Duration::from_secs(3);
                while !hook_release.load(AtomicOrdering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        });

        let pipe_for_server = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            PipeServer::serve_store_with_hook_for_test(
                pipe_for_server,
                store,
                ready_tx,
                shutdown_rx,
                hook,
            )
            .await
        });

        ready_rx.await.expect("server failed before ready");
        let mut client = open_test_pipe_client(&pipe_name).await;
        let mut decoder = FrameDecoder::new();

        // 1. 发起阻塞中的 q1，待其进入阻塞线程后再连续排队 q2 与 q3
        for qid in [1u64] {
            let bytes = encode_client_frame(&ClientMessage::Query(QueryReq {
                query_id: qid,
                raw_query: "report.pdf".to_string(),
                limit: Some(10),
                sort_mode: SortMode::default(),
                enable_pinyin: false,
            }))
            .unwrap();
            client.write_all(&bytes).await.unwrap();
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
                .await
                .expect("wait q1 entry")
                .expect("channel open"),
            1
        );

        // 2. 在 q1 尚未结束时发送 q2（进入 queued_query），随后发送 q3 替换 q2
        for qid in [2u64, 3u64] {
            let bytes = encode_client_frame(&ClientMessage::Query(QueryReq {
                query_id: qid,
                raw_query: "report.pdf".to_string(),
                limit: Some(10),
                sort_mode: SortMode::default(),
                enable_pinyin: false,
            }))
            .unwrap();
            client.write_all(&bytes).await.unwrap();
        }

        // 服务端必须在 q1 释放前就立即为被替换的 q2 回发 Cancelled
        let msg_for_q2 = tokio::time::timeout(
            Duration::from_millis(500),
            read_next_server_msg(&mut client, &mut decoder),
        )
        .await
        .expect("server must reply Cancelled for replaced queued query q2 without stalling");
        match msg_for_q2 {
            ServerMessage::Error(err) => {
                assert_eq!(err.code, ProtoErrorCode::Cancelled);
                assert_eq!(err.query_id, Some(2));
            }
            other => panic!("expected Cancelled for replaced q2, got {other:?}"),
        }

        // 3. 接着显式取消仍在排队的 q3，服务端也必须立即回发 Cancelled
        let cancel_q3 =
            encode_client_frame(&ClientMessage::Cancel(CancelReq { query_id: 3 })).unwrap();
        client.write_all(&cancel_q3).await.unwrap();
        let msg_for_q3 = tokio::time::timeout(
            Duration::from_millis(500),
            read_next_server_msg(&mut client, &mut decoder),
        )
        .await
        .expect("server must reply Cancelled for explicitly cancelled queued query q3");
        match msg_for_q3 {
            ServerMessage::Error(err) => {
                assert_eq!(err.code, ProtoErrorCode::Cancelled);
                assert_eq!(err.query_id, Some(3));
            }
            other => panic!("expected Cancelled for cancelled q3, got {other:?}"),
        }

        // 4. 释放 q1 并验证连接仍健康可完成后续查询 q4
        release_q1.store(true, AtomicOrdering::Release);
        let msg_for_q1 = tokio::time::timeout(
            Duration::from_secs(2),
            read_next_server_msg(&mut client, &mut decoder),
        )
        .await
        .expect("q1 should complete after release");
        match msg_for_q1 {
            ServerMessage::Error(err) => {
                assert_eq!(err.code, ProtoErrorCode::Cancelled);
                assert_eq!(err.query_id, Some(1));
            }
            other => panic!("expected Cancelled for superseded q1, got {other:?}"),
        }

        let q4 = encode_client_frame(&ClientMessage::Query(QueryReq {
            query_id: 4,
            raw_query: "report.pdf".to_string(),
            limit: Some(10),
            sort_mode: SortMode::default(),
            enable_pinyin: false,
        }))
        .unwrap();
        client.write_all(&q4).await.unwrap();
        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Query(resp) => {
                assert_eq!(resp.query_id, 4);
                assert_eq!(resp.hits.len(), 1);
            }
            other => panic!("expected Query 4 result, got {other:?}"),
        }

        drop(client);
        let _ = shutdown_tx.send(true);
        server_task
            .await
            .expect("server task panicked")
            .expect("server exited with error");
    }

    #[test]
    fn execute_query_blocking_clamps_none_and_oversized_limit_to_max_query_limit() {
        let total_files = MAX_QUERY_LIMIT + 5;
        let mut store = IndexStore::new();
        let key = VolumeKey::from_bytes([0xCD; 16]);
        let mut records = Vec::with_capacity(total_files as usize + 1);
        records.push(EntryRecord {
            entry_id: EntryId(5),
            parent_id: EntryId(0),
            name: CompactName::from_utf8(""),
            is_dir: true,
            size: None,
            modified_ft: None,
            attributes: None,
        });
        for i in 0..total_files {
            records.push(EntryRecord {
                entry_id: EntryId(100 + u64::from(i)),
                parent_id: EntryId(5),
                name: CompactName::from_utf8(format!("f{i}.txt")),
                is_dir: false,
                size: Some(1),
                modified_ft: None,
                attributes: None,
            });
        }
        store.apply_bootstrap(key, r"C:\", EntryId(5), &records, None);
        let volumes = VolumeRegistry::from_index_store(store).current();
        let cancel = AtomicBool::new(false);

        // limit = None 必须被钳位到 MAX_QUERY_LIMIT
        let resp_none = execute_query_blocking(
            &volumes,
            QueryReq {
                query_id: 1,
                raw_query: ".txt".to_string(),
                limit: None,
                sort_mode: SortMode::Explicit,
                enable_pinyin: false,
            },
            &cancel,
        );
        match resp_none {
            ServerMessage::Query(q) => {
                assert_eq!(q.hits.len(), MAX_QUERY_LIMIT as usize);
                assert_eq!(q.total_matched, u64::from(total_files));
            }
            other => panic!("expected Query response, got {other:?}"),
        }

        // limit = Some(u32::MAX) 同样必须被钳位到 MAX_QUERY_LIMIT
        let resp_huge = execute_query_blocking(
            &volumes,
            QueryReq {
                query_id: 2,
                raw_query: ".txt".to_string(),
                limit: Some(u32::MAX),
                sort_mode: SortMode::Explicit,
                enable_pinyin: false,
            },
            &cancel,
        );
        match resp_huge {
            ServerMessage::Query(q) => {
                assert_eq!(q.hits.len(), MAX_QUERY_LIMIT as usize);
                assert_eq!(q.total_matched, u64::from(total_files));
            }
            other => panic!("expected Query response, got {other:?}"),
        }

        // 显式小 limit（如 5）保持原值
        let resp_small = execute_query_blocking(
            &volumes,
            QueryReq {
                query_id: 3,
                raw_query: ".txt".to_string(),
                limit: Some(5),
                sort_mode: SortMode::Explicit,
                enable_pinyin: false,
            },
            &cancel,
        );
        match resp_small {
            ServerMessage::Query(q) => {
                assert_eq!(q.hits.len(), 5);
                assert_eq!(q.total_matched, u64::from(total_files));
            }
            other => panic!("expected Query response, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn write_server_message_sends_frame_too_large_error_without_dropping_connection() {
        let pipe_name = unique_test_pipe("frame-too-large");
        let security = create_hardened_pipe_sd().expect("pipe sd");
        let mut server = create_instance(&pipe_name, &security, true).expect("create pipe");

        let connect_task = tokio::spawn(async move {
            server.connect().await.expect("accept client");
            let oversized = ServerMessage::Query(QueryResp {
                query_id: 77,
                hits: vec![SearchHit {
                    path: "A".repeat(MAX_FRAME_SIZE as usize + 1024),
                    name: "huge.bin".to_string(),
                    is_dir: false,
                    size: None,
                    modified_ft: None,
                    match_score: 0,
                    matched_via_pinyin: false,
                }],
                total_matched: 1,
                incomplete: false,
                elapsed_us: 1,
            });
            write_server_message(&mut server, &oversized)
                .await
                .expect("FrameTooLarge must send compact error without dropping connection");

            // 随后在同一连接上继续发送正常消息，验证管道连接仍健康存活。
            let followup = ServerMessage::Status(StatusResp {
                protocol_version: PROTOCOL_VERSION,
                volumes: Vec::new(),
                total_entries: 0,
            });
            write_server_message(&mut server, &followup)
                .await
                .expect("follow-up message on same pipe must succeed");
        });

        let mut client = open_test_pipe_client(&pipe_name).await;
        let mut decoder = FrameDecoder::new();

        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Error(err) => {
                assert_eq!(err.code, ProtoErrorCode::FrameTooLarge);
                assert_eq!(err.query_id, Some(77));
            }
            other => panic!("expected FrameTooLarge ErrorResp, got {other:?}"),
        }

        match read_next_server_msg(&mut client, &mut decoder).await {
            ServerMessage::Status(st) => {
                assert_eq!(st.protocol_version, PROTOCOL_VERSION);
            }
            other => panic!("expected follow-up StatusResp on same connection, got {other:?}"),
        }

        connect_task.await.expect("server task panicked");
    }

    #[tokio::test]
    async fn recreate_instance_with_backoff_exits_cleanly_on_shutdown_when_create_fails() {
        let security = create_hardened_pipe_sd().expect("pipe sd");
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let mut failures = Throttle::new(WARN_EVERY);

        // 非法管道名会持续导致 create_instance 失败，验证不会以 Err 终止而是退避并在 shutdown 时返回 Ok(None)。
        let invalid_pipe_name = "invalid-not-a-pipe-path";
        let killer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = shutdown_tx.send(true);
        });

        let outcome = recreate_instance_with_backoff(
            invalid_pipe_name,
            security,
            &mut shutdown_rx,
            false,
            &mut failures,
        )
        .await
        .expect(
            "recreate_instance_with_backoff must not fail on transient/persistent create errors",
        );
        assert!(outcome.is_none(), "expected Ok(None) on shutdown");
        killer.await.expect("killer task");
    }
}
